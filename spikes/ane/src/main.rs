//! Neural Engine spike: embed the same mail texts with bge-small on CPU and through Core ML,
//! compare throughput and vector parity. Reads the mailsearch index read-only.
//!
//! cargo run --release -- [N=2000] [backends=cpu,ane] [seq=256] [batch=32]
//! backends: cpu | ane (CoreML CPUAndNeuralEngine) | gpu (CoreML CPUAndGPU) | all (CoreML ALL) | cmlcpu (CoreML CPUOnly)

use anyhow::{Result, anyhow};
use ort::ep::coreml::{ComputeUnits, ModelFormat};
use ort::ep::{self, ExecutionProviderDispatch};
use ort::session::Session;
use ort::value::Tensor;
use std::time::Instant;
use tokenizers::{PaddingParams, PaddingStrategy, Tokenizer, TruncationParams};

const DIM: usize = 384;

fn texts(n: usize) -> Result<Vec<String>> {
    let db = format!("{}/Library/Application Support/mailsearch/index.db", std::env::var("HOME")?);
    let conn = rusqlite::Connection::open_with_flags(&db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    // Same text the phase 2 plan embeds: subject + first ~2 KB of body.
    let mut st = conn.prepare("SELECT subject || char(10) || substr(body, 1, 2000) FROM msgs ORDER BY rowid LIMIT ?")?;
    let rows = st.query_map([n as i64], |r| r.get::<_, String>(0))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn session(env: &ort::environment::Environment, backend: &str, model: &str, cache: &str) -> Result<Session> {
    let b = Session::builder(env).map_err(|e| anyhow!("{e}"))?;
    let units = match backend {
        "cpu" => None,
        "ane" => Some(ComputeUnits::CPUAndNeuralEngine),
        "gpu" => Some(ComputeUnits::CPUAndGPU),
        "all" => Some(ComputeUnits::All),
        "cmlcpu" => Some(ComputeUnits::CPUOnly),
        other => return Err(anyhow!("unknown backend {other}")),
    };
    let mut b = match units {
        None => b,
        Some(u) => {
            let ep: ExecutionProviderDispatch = ep::CoreML::default()
                .with_compute_units(u)
                .with_model_format(ModelFormat::MLProgram)
                .with_static_input_shapes(true)
                .with_model_cache_dir(cache)
                .build()
                .error_on_failure();
            b.with_log_level(ort::logging::LogLevel::Info)
                .map_err(|e| anyhow!("{e}"))?
                .with_execution_providers([ep])
                .map_err(|e| anyhow!("{e}"))?
        }
    };
    b.commit_from_file(model).map_err(|e| anyhow!("{e}"))
}

/// CLS pooling + L2 normalize (bge convention). Returns batch x DIM.
fn run_batch(s: &mut Session, ids: &[i64], mask: &[i64], types: &[i64], batch: usize, seq: usize) -> Result<Vec<f32>> {
    let shape = [batch, seq];
    let out = s.run(ort::inputs![
        "input_ids" => Tensor::from_array((shape, ids.to_vec()))?,
        "attention_mask" => Tensor::from_array((shape, mask.to_vec()))?,
        "token_type_ids" => Tensor::from_array((shape, types.to_vec()))?,
    ])?;
    let (_, data) = out[0].try_extract_tensor::<f32>()?;
    let mut v = Vec::with_capacity(batch * DIM);
    for b in 0..batch {
        let cls = &data[b * seq * DIM..b * seq * DIM + DIM];
        let norm = cls.iter().map(|x| x * x).sum::<f32>().sqrt().max(1e-12);
        v.extend(cls.iter().map(|x| x / norm));
    }
    Ok(v)
}

fn cosine(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

fn main() -> Result<()> {
    tracing_subscriber::fmt().with_env_filter(std::env::var("RUST_LOG").unwrap_or_else(|_| "ort=warn".into())).with_writer(std::io::stderr).init();
    let a: Vec<String> = std::env::args().skip(1).collect();
    let n: usize = a.first().map_or(Ok(2000), |s| s.parse())?;
    let backends: Vec<String> = a.get(1).map_or("cpu,ane", |s| s.as_str()).split(',').map(String::from).collect();
    let seq: usize = a.get(2).map_or(Ok(256), |s| s.parse())?;
    let batch: usize = a.get(3).map_or(Ok(32), |s| s.parse())?;
    let dir = env!("CARGO_MANIFEST_DIR");
    let model = format!("{dir}/models/model.onnx");

    let t = Instant::now();
    let docs = texts(n)?;
    let mut tok = Tokenizer::from_file(format!("{dir}/models/tokenizer.json")).map_err(|e| anyhow!("{e}"))?;
    // Static shapes: every batch is exactly batch x seq (the ANE cannot take dynamic shapes).
    tok.with_padding(Some(PaddingParams { strategy: PaddingStrategy::Fixed(seq), ..Default::default() }));
    tok.with_truncation(Some(TruncationParams { max_length: seq, ..Default::default() })).map_err(|e| anyhow!("{e}"))?;
    let enc = tok.encode_batch(docs.iter().map(String::as_str).collect::<Vec<_>>(), true).map_err(|e| anyhow!("{e}"))?;
    let flat = |f: &dyn Fn(&tokenizers::Encoding) -> &[u32]| -> Vec<i64> { enc.iter().flat_map(|e| f(e).iter().map(|&x| x as i64)).collect() };
    let (ids, mask, types) = (flat(&|e| e.get_ids()), flat(&|e| e.get_attention_mask()), flat(&|e| e.get_type_ids()));
    let truncated = enc.iter().filter(|e| !e.get_overflowing().is_empty()).count();
    eprintln!("{} docs, seq {seq}, batch {batch}, {truncated} truncated; load+tokenize {:.2}s", docs.len(), t.elapsed().as_secs_f64());

    let full = docs.len() / batch * batch; // drop the ragged tail so every run has the same static shape
    let env = ort::init().with_name("ane-spike").build().map_err(|e| anyhow!("{e}"))?;
    let mut results: Vec<(String, Vec<f32>)> = vec![];
    for be in &backends {
        let t = Instant::now();
        let mut s = session(&env, be, &model, &format!("{dir}/models/coreml-cache"))?;
        let load = t.elapsed().as_secs_f64();
        let span = batch * seq;
        let t = Instant::now();
        let first = run_batch(&mut s, &ids[..span], &mask[..span], &types[..span], batch, seq)?;
        let warm = t.elapsed().as_secs_f64();
        let mut vecs = first;
        eprintln!("[{be}] start {:?}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs());
        let t = Instant::now();
        for i in (span..full * seq).step_by(span) {
            vecs.extend(run_batch(&mut s, &ids[i..i + span], &mask[i..i + span], &types[i..i + span], batch, seq)?);
        }
        let secs = t.elapsed().as_secs_f64();
        let steady = full - batch;
        eprintln!(
            "{be:7} session {load:6.2}s  first batch {warm:6.2}s  steady {steady} docs in {secs:6.2}s = {:7.1} docs/s",
            steady as f64 / secs
        );
        results.push((be.clone(), vecs));
    }
    if let Some((base, bv)) = results.first() {
        for (be, v) in &results[1..] {
            let cos: Vec<f32> = (0..full).map(|i| cosine(&bv[i * DIM..(i + 1) * DIM], &v[i * DIM..(i + 1) * DIM])).collect();
            let min = cos.iter().cloned().fold(f32::MAX, f32::min);
            let mean = cos.iter().sum::<f32>() / cos.len() as f32;
            let below = cos.iter().filter(|&&c| c < 0.99).count();
            eprintln!("parity {be} vs {base}: mean cosine {mean:.5}, min {min:.5}, {below}/{full} below 0.99");
        }
    }
    Ok(())
}
