//! Phase 2: text -> vectors for semantic search, all on this Mac.
//! `Bge`: BAAI/bge-small-en-v1.5 converted to Core ML (scripts/convert_bge.py), run via objc2-core-ml
//! on CPU and GPU, tokenized with the `tokenizers` crate. Nothing here touches the network.

use crate::config::{Config, EmbedderKind, Mode};
use crate::db::{self, KEY_SQL, Query};
use crate::chunk;
use anyhow::{Context, Result, bail, ensure};
use rusqlite::Connection;
use serde::Serialize;
use std::time::Instant;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::AnyThread;
use objc2_core_ml::{
    MLComputeUnits, MLDictionaryFeatureProvider, MLFeatureProvider, MLFeatureValue, MLModel, MLModelConfiguration,
    MLMultiArray, MLMultiArrayDataType,
};
use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSRange, NSString, NSURL};
use objc2_natural_language::{NLContextualEmbedding, NLLanguage, NLLanguageEnglish};
use std::path::{Path, PathBuf};
use tokenizers::{PaddingParams, PaddingStrategy, Tokenizer, TruncationParams};

pub trait Embedder {
    /// Stable name stored in the index; a different id needs `embed --rebuild`.
    fn id(&self) -> &str;
    fn dim(&self) -> usize;
    /// One L2-normalized vector per text.
    fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>>;
    /// Vector for a search query (some models expect a prefix on short queries).
    fn embed_query(&self, text: &str) -> Result<Vec<f32>> {
        Ok(self.embed(&[text.to_string()])?.remove(0))
    }
}

/// The embedder named in the config. Loads local files only.
pub fn load(cfg: &Config) -> Result<Box<dyn Embedder>> {
    Ok(match cfg.semantic.embedder {
        EmbedderKind::Bge => Box::new(Bge::load(&crate::config::expand(&cfg.semantic.model_dir), 32, 256)?),
        EmbedderKind::Nl => Box::new(NlContextual::load()?),
    })
}

/// Semantic/Hybrid: attach the query vector for `text` (Semantic also drops the FTS words).
/// Keyword queries are left alone. The one place every front end turns text into a query vector.
pub fn prepare(q: &mut Query, text: &str, embedder: &dyn Embedder) -> Result<()> {
    if q.mode == Mode::Keyword {
        return Ok(());
    }
    ensure!(!text.trim().is_empty(), "semantic search needs search text");
    q.vector = Some(embedder.embed_query(text)?);
    if q.mode == Mode::Semantic {
        q.fts = None;
    }
    Ok(())
}

#[derive(Debug, Default, Serialize)]
pub struct EmbedStats {
    pub messages: usize,
    pub chunks: usize,
    pub removed: usize,
    pub seconds: f64,
}

/// Messages embedded per write transaction; an interrupted first run keeps finished batches.
const EMBED_BATCH: usize = 64;

/// Make the vectors match the index: drop chunks of messages that are gone, embed messages that
/// have none. One key per message (see `db::KEY_SQL`), so label copies are embedded once.
/// shortcut: a changed file with the same Message-ID keeps its old vectors (Mail rewrites flags,
/// not bodies); re-embed on a content hash if that proves wrong.
pub fn sync(conn: &mut Connection, embedder: &dyn Embedder, rebuild: bool, progress: bool) -> Result<EmbedStats> {
    let t = Instant::now();
    let mut st = EmbedStats::default();
    let tx = conn.transaction()?;
    db::ensure_vectors(&tx, embedder.id(), embedder.dim(), rebuild)?;
    tx.execute_batch(&format!(
        "CREATE TEMP TABLE IF NOT EXISTS live(key TEXT PRIMARY KEY); DELETE FROM live;
         INSERT OR IGNORE INTO live SELECT {KEY_SQL} FROM msgs;"
    ))?;
    st.removed = tx.execute("DELETE FROM vecs WHERE rowid IN (SELECT id FROM chunks WHERE key NOT IN (SELECT key FROM live))", [])?;
    tx.execute("DELETE FROM chunks WHERE key NOT IN (SELECT key FROM live)", [])?;
    let todo: Vec<(String, i64)> = tx
        .prepare(&format!("SELECT {KEY_SQL}, min(rowid) FROM msgs WHERE {KEY_SQL} NOT IN (SELECT key FROM chunks) GROUP BY 1"))?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    tx.commit()?;
    for batch in todo.chunks(EMBED_BATCH) {
        let mut texts = Vec::new();
        let mut owners = Vec::new();
        {
            let mut q = conn.prepare_cached("SELECT subject, body FROM msgs WHERE rowid = ?")?;
            for (key, rowid) in batch {
                let (subject, body): (String, String) = q.query_row([rowid], |r| Ok((r.get(0)?, r.get(1)?)))?;
                for (ord, text) in chunk::chunk(&subject, &body).into_iter().enumerate() {
                    texts.push(text);
                    owners.push((key, ord));
                }
            }
        }
        let vectors = embedder.embed(&texts)?;
        let tx = conn.transaction()?;
        for ((key, ord), v) in owners.iter().zip(&vectors) {
            let id: i64 = tx
                .prepare_cached("INSERT INTO chunks(key, ord) VALUES(?1, ?2) RETURNING id")?
                .query_row(rusqlite::params![key, *ord as i64], |r| r.get(0))?;
            let blob: Vec<u8> = v.iter().flat_map(|x| x.to_le_bytes()).collect();
            tx.prepare_cached("INSERT INTO vecs(rowid, embedding) VALUES(?1, ?2)")?.execute(rusqlite::params![id, blob])?;
        }
        tx.commit()?;
        st.messages += batch.len();
        st.chunks += vectors.len();
        if progress {
            eprint!("\rembedded {}/{} messages", st.messages, todo.len());
        }
    }
    if progress && !todo.is_empty() {
        eprintln!();
    }
    st.seconds = t.elapsed().as_secs_f64();
    Ok(st)
}

pub struct Bge {
    model: Retained<MLModel>,
    tokenizer: Tokenizer,
    batch: usize,
    seq: usize,
}

const BGE_DIM: usize = 384;

impl Bge {
    /// Load `bge-small-b{batch}-s{seq}.mlpackage` and `tokenizer.json` from `dir`. The package is
    /// compiled once to a `.mlmodelc` next to it.
    pub fn load(dir: &Path, batch: usize, seq: usize) -> Result<Self> {
        let pkg = dir.join(format!("bge-small-b{batch}-s{seq}.mlpackage"));
        ensure!(pkg.exists(), "no model at {} (run scripts/convert_bge.py on a connected Mac, then copy the folder)", pkg.display());
        let compiled = compiled_model(&pkg)?;
        let mut tokenizer = Tokenizer::from_file(dir.join("tokenizer.json"))
            .map_err(|e| anyhow::anyhow!("load {}: {e}", dir.join("tokenizer.json").display()))?;
        tokenizer
            .with_truncation(Some(TruncationParams { max_length: seq, ..Default::default() }))
            .map_err(|e| anyhow::anyhow!("tokenizer truncation: {e}"))?;
        tokenizer.with_padding(Some(PaddingParams { strategy: PaddingStrategy::Fixed(seq), ..Default::default() }));
        let url = NSURL::from_directory_path(&compiled).context("model path is not a file URL")?;
        // SAFETY: plain Core ML calls with valid objects; errors come back as Result.
        let model = unsafe {
            let config = MLModelConfiguration::new();
            config.setComputeUnits(compute_units());
            MLModel::modelWithContentsOfURL_configuration_error(&url, &config)
        }
        .map_err(|e| anyhow::anyhow!("load {}: {}", compiled.display(), e.localizedDescription()))?;
        Ok(Self { model, tokenizer, batch, seq })
    }

    /// Token ids per text, padded or truncated to `seq` (as the model sees them).
    pub fn token_ids(&self, texts: &[String]) -> Result<Vec<Vec<u32>>> {
        let enc = self.tokenizer.encode_batch(texts.to_vec(), true).map_err(|e| anyhow::anyhow!("tokenize: {e}"))?;
        Ok(enc.iter().map(|e| e.get_ids().to_vec()).collect())
    }

    fn run_batch(&self, ids: &[Vec<u32>]) -> Result<Vec<Vec<f32>>> {
        let (b, s) = (self.batch, self.seq);
        // Short last batch: repeat the first text; its extra rows are dropped in read_rows.
        let mut ids_buf = vec![0i32; b * s];
        let mut mask_buf = vec![0i32; b * s];
        for row in 0..b {
            let t = ids.get(row).unwrap_or(&ids[0]);
            for (col, &id) in t.iter().enumerate().take(s) {
                ids_buf[row * s + col] = id as i32;
                mask_buf[row * s + col] = i32::from(id != 0);
            }
        }
        let input_ids = int32_array(b, s, &ids_buf)?;
        let mask = int32_array(b, s, &mask_buf)?;
        let out = unsafe {
            let keys = [&*NSString::from_str("input_ids"), &*NSString::from_str("attention_mask")];
            let ids_v = MLFeatureValue::featureValueWithMultiArray(&input_ids);
            let mask_v = MLFeatureValue::featureValueWithMultiArray(&mask);
            let vals: [&AnyObject; 2] = [ids_v.as_ref(), mask_v.as_ref()];
            let dict = NSDictionary::from_slices(&keys, &vals);
            let provider = MLDictionaryFeatureProvider::initWithDictionary_error(MLDictionaryFeatureProvider::alloc(), &dict)
                .map_err(|e| anyhow::anyhow!("model input: {}", e.localizedDescription()))?;
            let result = self
                .model
                .predictionFromFeatures_error(ProtocolObject::from_ref(&*provider))
                .map_err(|e| anyhow::anyhow!("model run: {}", e.localizedDescription()))?;
            result
                .featureValueForName(&NSString::from_str("embedding"))
                .and_then(|v| v.multiArrayValue())
                .context("model has no `embedding` output")?
        };
        read_rows(&out, ids.len())
    }
}

impl Embedder for Bge {
    fn id(&self) -> &str {
        "bge-small-en-v1.5"
    }

    fn dim(&self) -> usize {
        BGE_DIM
    }

    /// bge-small's recommended instruction for short retrieval queries.
    fn embed_query(&self, text: &str) -> Result<Vec<f32>> {
        Ok(self.embed(&[format!("Represent this sentence for searching relevant passages: {text}")])?.remove(0))
    }

    fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        let ids = self.token_ids(texts)?;
        let mut out = Vec::with_capacity(texts.len());
        for batch in ids.chunks(self.batch) {
            out.extend(self.run_batch(batch)?);
        }
        Ok(out)
    }
}

/// Apple's built-in English contextual embedding (NaturalLanguage framework), mean-pooled over
/// tokens and L2-normalized. No conversion step; macOS must already have its assets.
pub struct NlContextual {
    model: Retained<NLContextualEmbedding>,
    language: &'static NLLanguage,
    dim: usize,
}

impl NlContextual {
    pub fn load() -> Result<Self> {
        // SAFETY: reading a framework constant and calling documented class methods.
        unsafe {
            let language = NLLanguageEnglish.context("NaturalLanguage has no English constant")?;
            let model = NLContextualEmbedding::contextualEmbeddingWithLanguage(language)
                .context("macOS has no English contextual embedding")?;
            // Never call requestEmbeddingAssets: that downloads, and mailsearch stays offline.
            ensure!(
                model.hasAvailableAssets(),
                "Apple's English embedding assets are not on this Mac; macOS downloads them on request (mailsearch never does). Use `semantic.embedder: bge` instead"
            );
            model.loadWithError().map_err(|e| anyhow::anyhow!("load Apple embedding: {}", e.localizedDescription()))?;
            Ok(Self { dim: model.dimension(), model, language })
        }
    }

    fn embed_one(&self, text: &str) -> Result<Vec<f32>> {
        let s = NSString::from_str(text);
        // SAFETY: the result object is valid; the block runs synchronously during the call.
        unsafe {
            let r = self
                .model
                .embeddingResultForString_language_error(&s, Some(self.language))
                .map_err(|e| anyhow::anyhow!("Apple embedding: {}", e.localizedDescription()))?;
            let sum = std::cell::RefCell::new(vec![0f32; self.dim]);
            let tokens = std::cell::Cell::new(0usize);
            let add = block2::StackBlock::new(|v: std::ptr::NonNull<NSArray<NSNumber>>, _range, _stop| {
                let mut sum = sum.borrow_mut();
                for (acc, x) in sum.iter_mut().zip(v.as_ref().iter()) {
                    *acc += x.as_f32();
                }
                tokens.set(tokens.get() + 1);
            });
            r.enumerateTokenVectorsInRange_usingBlock(NSRange::new(0, s.length()), &add);
            let mut v = sum.into_inner();
            let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
            if tokens.get() > 0 && norm > 0.0 {
                v.iter_mut().for_each(|x| *x /= norm); // mean then normalize == normalize the sum
            }
            Ok(v)
        }
    }
}

impl Embedder for NlContextual {
    fn id(&self) -> &str {
        "apple-nl-contextual-en"
    }

    fn dim(&self) -> usize {
        self.dim
    }

    fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        texts.iter().map(|t| self.embed_one(t)).collect()
    }
}

/// `x.mlpackage` -> `x.mlmodelc` beside it, compiled once (and again if the package is newer).
/// CPU+GPU measured fastest (spikes/ane/RESULTS.md). Tests pick another with BGE_UNITS for power runs.
fn compute_units() -> MLComputeUnits {
    #[cfg(test)]
    match std::env::var("BGE_UNITS").as_deref() {
        Ok("ne") => return MLComputeUnits::CPUAndNeuralEngine,
        Ok("cpu") => return MLComputeUnits::CPUOnly,
        Ok("all") => return MLComputeUnits::All,
        _ => {}
    }
    MLComputeUnits::CPUAndGPU
}

fn compiled_model(pkg: &Path) -> Result<PathBuf> {
    let out = pkg.with_extension("mlmodelc");
    let mtime = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    if out.exists() && mtime(&out) >= mtime(pkg) {
        return Ok(out);
    }
    let url = NSURL::from_directory_path(pkg).context("model path is not a file URL")?;
    // SAFETY: synchronous compile of a local package; the result is a temporary directory URL.
    #[allow(deprecated)] // the async variant needs a run loop; the CLI is synchronous
    let tmp = unsafe { MLModel::compileModelAtURL_error(&url) }
        .map_err(|e| anyhow::anyhow!("compile {}: {}", pkg.display(), e.localizedDescription()))?;
    let tmp = PathBuf::from(tmp.path().context("compiled model has no path")?.to_string());
    if out.exists() {
        std::fs::remove_dir_all(&out)?;
    }
    if std::fs::rename(&tmp, &out).is_err() {
        return Ok(tmp); // other volume: use the temporary copy this run
    }
    Ok(out)
}

/// A rows x cols Int32 array filled from `data` (row-major).
fn int32_array(rows: usize, cols: usize, data: &[i32]) -> Result<Retained<MLMultiArray>> {
    let shape = NSArray::from_retained_slice(&[NSNumber::new_isize(rows as isize), NSNumber::new_isize(cols as isize)]);
    // SAFETY: allocates a new array; shape and type are valid.
    let a = unsafe { MLMultiArray::initWithShape_dataType_error(MLMultiArray::alloc(), &shape, MLMultiArrayDataType::Int32) }
        .map_err(|e| anyhow::anyhow!("allocate input: {}", e.localizedDescription()))?;
    let strides: Vec<isize> = unsafe { a.strides() }.iter().map(|n| n.as_isize()).collect();
    ensure!(strides == [cols as isize, 1], "unexpected input strides {strides:?}");
    let copied = std::cell::Cell::new(false);
    let fill = block2::StackBlock::new(|ptr: std::ptr::NonNull<std::ffi::c_void>, len: isize, _strides| {
        if len as usize >= std::mem::size_of_val(data) {
            // SAFETY: Core ML hands us its buffer of `len` bytes; we write exactly `data`'s bytes.
            unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), ptr.cast::<i32>().as_ptr(), data.len()) };
            copied.set(true);
        }
    });
    // SAFETY: the block runs synchronously, before this call returns.
    unsafe { a.getMutableBytesWithHandler(&fill) };
    ensure!(copied.get(), "input buffer smaller than {rows} x {cols}");
    Ok(a)
}

/// First `n` rows of a [batch, dim] Float16/Float32 output, honoring its strides.
fn read_rows(a: &MLMultiArray, n: usize) -> Result<Vec<Vec<f32>>> {
    // SAFETY: shape, strides and type are plain property reads.
    let (shape, strides, kind) = unsafe {
        let v = |x: Retained<NSArray<NSNumber>>| x.iter().map(|n| n.as_isize()).collect::<Vec<_>>();
        (v(a.shape()), v(a.strides()), a.dataType())
    };
    ensure!(shape.len() == 2 && shape[1] as usize == BGE_DIM && n <= shape[0] as usize, "unexpected output shape {shape:?}");
    let width = match kind {
        MLMultiArrayDataType::Float32 => 4,
        MLMultiArrayDataType::Float16 => 2,
        t => bail!("unexpected output type {t:?}"),
    };
    let bytes = std::cell::RefCell::new(Vec::new());
    let copy = block2::StackBlock::new(|ptr: std::ptr::NonNull<std::ffi::c_void>, len: isize| {
        // SAFETY: Core ML hands us its buffer of `len` bytes, valid during the call.
        bytes.replace(unsafe { std::slice::from_raw_parts(ptr.cast::<u8>().as_ptr(), len as usize) }.to_vec());
    });
    // SAFETY: the block runs synchronously, before this call returns.
    unsafe { a.getBytesWithHandler(&copy) };
    let bytes = bytes.into_inner();
    let mut rows = Vec::with_capacity(n);
    for r in 0..n {
        let mut row = Vec::with_capacity(BGE_DIM);
        for c in 0..BGE_DIM {
            let i = (r as isize * strides[0] + c as isize * strides[1]) as usize * width;
            let b = bytes.get(i..i + width).context("output buffer too small")?;
            row.push(if width == 4 {
                f32::from_le_bytes([b[0], b[1], b[2], b[3]])
            } else {
                f16_to_f32(u16::from_le_bytes([b[0], b[1]]))
            });
        }
        rows.push(row);
    }
    Ok(rows)
}

/// IEEE 754 half -> single precision.
fn f16_to_f32(h: u16) -> f32 {
    let sign = u32::from(h >> 15) << 31;
    let exp = u32::from((h >> 10) & 0x1f);
    let frac = u32::from(h & 0x3ff);
    let bits = match (exp, frac) {
        (0, 0) => sign,
        (0, f) => {
            // Subnormal: value = f * 2^-24. Shift the top set bit to position 10 (the implicit 1).
            let lead = f.leading_zeros() - 21;
            sign | ((113 - lead) << 23) | (((f << lead) & 0x3ff) << 13)
        }
        (0x1f, f) => sign | 0x7f80_0000 | (f << 13),
        (e, f) => sign | ((e + 127 - 15) << 23) | (f << 13),
    };
    f32::from_bits(bits)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn half_to_single() {
        // 0x0001 is the smallest subnormal (2^-24); 0x03ff the largest (1023 * 2^-24).
        for (h, f) in [(0x3c00, 1.0), (0xc000, -2.0), (0x3555, 0.333_251_95), (0x0000, 0.0), (0x0001, 5.960_464_5e-8),
                       (0x0200, 3.051_757_8e-5), (0x03ff, 6.097_555e-5), (0x7bff, 65504.0)] {
            assert_eq!(f16_to_f32(h), f, "{h:#06x}");
        }
        assert!(f16_to_f32(0x7c00).is_infinite());
        assert!(f16_to_f32(0x7e00).is_nan());
    }

    fn cosine(a: &[f32], b: &[f32]) -> f32 {
        let dot: f32 = a.iter().zip(b).map(|(x, y)| x * y).sum();
        let n = |v: &[f32]| v.iter().map(|x| x * x).sum::<f32>().sqrt();
        dot / (n(a) * n(b))
    }

    /// Rust (tokenizers + Core ML fp16 on GPU) matches the fp32 torch reference from convert_bge.py.
    #[test]
    #[ignore = "needs the converted model: uv run scripts/convert_bge.py, then cargo test --release bge_parity -- --ignored --nocapture"]
    fn bge_parity() {
        let dir = crate::config::expand(&Config::default().semantic.model_dir);
        let r: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.join("reference.json")).unwrap()).unwrap();
        let texts: Vec<String> = serde_json::from_value(r["texts"].clone()).unwrap();
        let want_ids: Vec<Vec<u32>> = serde_json::from_value(r["input_ids"].clone()).unwrap();
        let want: Vec<Vec<f32>> = serde_json::from_value(r["embeddings"].clone()).unwrap();
        let t = std::time::Instant::now();
        let bge = Bge::load(&dir, 32, 256).unwrap();
        assert_eq!((bge.id(), bge.dim()), ("bge-small-en-v1.5", 384));
        println!("load {:.2} s", t.elapsed().as_secs_f64());
        assert_eq!(bge.token_ids(&texts).unwrap(), want_ids, "token ids differ from the Python tokenizer");
        let got = bge.embed(&texts).unwrap();
        let cos: Vec<f32> = got.iter().zip(&want).map(|(g, w)| cosine(g, w)).collect();
        println!("cosine vs fp32 torch: {cos:.6?}");
        assert!(cos.iter().all(|&c| c >= 0.99), "{cos:?}");
        // Different texts must give different vectors (guards against comparing a vector with itself).
        let other = cosine(&got[0], &got[1]);
        println!("cosine invoice vs hotel text: {other:.3}");
        assert!(other < 0.95, "{other}");
        assert!(got.iter().all(|v| (v.iter().map(|x| x * x).sum::<f32>().sqrt() - 1.0).abs() < 0.01));
    }

    /// Throughput on real mail: first chunk of 1,024 messages from the index.
    #[test]
    #[ignore = "reads the real index: [BGE_UNITS=gpu|ne|cpu|all] [BGE_SECS=30] cargo test --release bge_throughput -- --ignored --nocapture"]
    fn bge_throughput() {
        let db = crate::config::Config::default().db_path();
        let conn = crate::db::open_ro(&db).unwrap();
        let texts: Vec<String> = conn
            .prepare("SELECT subject, body FROM msgs LIMIT 1024").unwrap()
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))).unwrap()
            .filter_map(|r| r.ok())
            .filter_map(|(s, b)| crate::chunk::chunk(&s, &b).into_iter().next())
            .collect();
        let bge = Bge::load(&crate::config::expand(&Config::default().semantic.model_dir), 32, 256).unwrap();
        bge.embed(&texts[..32]).unwrap(); // warm up
        // BGE_SECS repeats the pass for that long, so powermetrics gets enough samples.
        let min_secs: f64 = std::env::var("BGE_SECS").ok().and_then(|s| s.parse().ok()).unwrap_or(0.0);
        println!("measuring"); // scripts/sudo_powermetrics.sh starts sampling here
        let (t, mut n) = (std::time::Instant::now(), 0);
        while n == 0 || t.elapsed().as_secs_f64() < min_secs {
            n += bge.embed(&texts).unwrap().len();
        }
        let secs = t.elapsed().as_secs_f64();
        println!("{n} chunks in {secs:.2} s: {:.0} chunks/s", n as f64 / secs);
        let t = std::time::Instant::now();
        let ids = bge.token_ids(&texts).unwrap();
        let tok = t.elapsed().as_secs_f64();
        let t = std::time::Instant::now();
        for b in ids.chunks(32) {
            bge.run_batch(b).unwrap();
        }
        println!("tokenize {tok:.2} s, model {:.2} s", t.elapsed().as_secs_f64());
    }

    /// Apple's built-in embedding: loads offline, gives distinct normalized vectors, and its speed.
    #[test]
    #[ignore = "needs Apple's embedding assets: cargo test --release nl_contextual -- --ignored --nocapture"]
    fn nl_contextual() {
        let t = std::time::Instant::now();
        let nl = NlContextual::load().unwrap();
        println!("load {:.2} s, dim {}, max seq {}", t.elapsed().as_secs_f64(), nl.dim(), unsafe { nl.model.maximumSequenceLength() });
        let texts: Vec<String> = ["Invoice #100234 for $412.50 is due in 14 days.", "Your hotel booking in Chicago starts March 3.", "Payment for the Acme invoice was sent."]
            .map(String::from).to_vec();
        let v = nl.embed(&texts).unwrap();
        assert!(v.iter().all(|x| x.len() == nl.dim() && (x.iter().map(|y| y * y).sum::<f32>().sqrt() - 1.0).abs() < 1e-3));
        let (inv_pay, inv_hotel) = (cosine(&v[0], &v[2]), cosine(&v[0], &v[1]));
        // Printed, not asserted: mean-pooled token vectors are not trained as sentence embeddings,
        // and on this Mac they rank invoice~hotel above invoice~payment. Step 7 measures retrieval.
        println!("invoice~payment {inv_pay:.3}, invoice~hotel {inv_hotel:.3}");
        assert!(inv_pay != inv_hotel);
        let many: Vec<String> = (0..256).map(|i| format!("{} message number {i}", texts[i % 3])).collect();
        let t = std::time::Instant::now();
        nl.embed(&many).unwrap();
        println!("{:.0} texts/s", many.len() as f64 / t.elapsed().as_secs_f64());
    }

    /// Deterministic stand-in for a model: hashed word counts, L2-normalized.
    struct WordHash;
    impl Embedder for WordHash {
        fn id(&self) -> &str {
            "word-hash"
        }
        fn dim(&self) -> usize {
            32
        }
        fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
            Ok(texts
                .iter()
                .map(|t| {
                    let mut v = [0f32; 32];
                    for w in t.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|w| w.len() > 2) {
                        let h = w.bytes().fold(5381u32, |h, b| h.wrapping_mul(33) ^ u32::from(b));
                        v[h as usize % 32] += 1.0;
                    }
                    let n = v.iter().map(|x| x * x).sum::<f32>().sqrt().max(1e-6);
                    v.iter().map(|x| x / n).collect()
                })
                .collect())
        }
    }

    fn mail(conn: &Connection, path: &str, mailbox: &str, msgid: &str, subject: &str, body: &str) {
        let p = crate::emlx::Parsed { msgid: msgid.into(), subject: subject.into(), body: body.into(), date: 1, ..Default::default() };
        db::upsert(conn, path, 1, 1, mailbox, Some(&p)).unwrap();
    }

    fn semantic(conn: &Connection, text: &str, mode: Mode) -> Vec<db::Hit> {
        let mut q = Query { fts: Some(text.into()), mode, ..Query::new(&crate::config::SearchCfg::default()) };
        prepare(&mut q, text, &WordHash).unwrap();
        db::search(conn, &q).unwrap()
    }

    #[test]
    fn vectors_follow_messages() {
        let d = tempfile::tempdir().unwrap();
        let mut c = db::open_rw(&d.path().join("i.db"), &crate::config::IndexCfg::default().tokenizer, false).unwrap();
        mail(&c, "/1", "INBOX", "hotel@x", "Hotel booking", "Your hotel room in Chicago is booked for March.");
        mail(&c, "/1b", "[Gmail]/All Mail", "hotel@x", "Hotel booking", "Your hotel room in Chicago is booked for March.");
        mail(&c, "/2", "INBOX", "inv@x", "Invoice", "Invoice 4711 payment due Friday.");
        mail(&c, "/3", "INBOX", "", "Garden", "Tomatoes and roses need water.");

        let st = sync(&mut c, &WordHash, false, false).unwrap();
        assert_eq!(st.messages, 3, "label copy embedded once");
        assert_eq!(sync(&mut c, &WordHash, false, false).unwrap().messages, 0, "second run is a no-op");

        let hits = semantic(&c, "hotel room chicago", Mode::Semantic);
        assert_eq!(hits[0].msgid, "hotel@x");
        assert_eq!(hits.iter().filter(|h| h.msgid == "hotel@x").count(), 1, "one hit per message");
        assert_eq!(hits[0].chunk, Some(0));

        // Filters apply to semantic results.
        let mut q = Query { mailbox: Some("[Gmail]/All Mail".into()), mode: Mode::Semantic, ..Query::new(&crate::config::SearchCfg::default()) };
        prepare(&mut q, "invoice payment", &WordHash).unwrap();
        assert!(db::search(&c, &q).unwrap().iter().all(|h| h.mailbox == "[Gmail]/All Mail"));

        // Hybrid: the message found by both words and meaning ranks first.
        assert_eq!(semantic(&c, "invoice", Mode::Hybrid)[0].msgid, "inv@x");

        // A deleted message never matches, even before the next sync removes its vectors.
        let id: i64 = c.query_row("SELECT id FROM files WHERE path = '/2'", [], |r| r.get(0)).unwrap();
        db::delete_id(&c, id).unwrap();
        assert!(semantic(&c, "invoice payment", Mode::Semantic).iter().all(|h| h.msgid != "inv@x"));
        let st = sync(&mut c, &WordHash, false, false).unwrap();
        assert!(st.removed > 0);
        let left: i64 = c.query_row("SELECT count(*) FROM chunks WHERE key = 'inv@x'", [], |r| r.get(0)).unwrap();
        assert_eq!(left, 0);

        // Another embedder cannot reuse these vectors without a rebuild.
        assert!(db::ensure_vectors(&c, "other-model", 32, false).is_err());
        assert!(db::ensure_vectors(&c, "other-model", 32, true).is_ok());
    }

    /// Step 7 retrieval eval on real mail, aggregates only (no mail text is printed).
    /// Known-item search: the subject is the query, only the body is indexed, and the score is
    /// where the message's own body ranks among 1,000 messages (best chunk per message).
    /// Optional: `~/.config/mailsearch/eval.tsv` (query<TAB>Message-ID, private, outside the repo)
    /// also scores keyword / semantic / hybrid search on the real index.
    #[test]
    #[ignore = "reads the real index and models: cargo test --release retrieval_eval -- --ignored --nocapture"]
    fn retrieval_eval() {
        let cfg = Config::default();
        let conn = db::open_ro(&cfg.db_path()).unwrap();
        let mut sample: Vec<(String, String)> = Vec::new(); // (subject, body)
        let mut seen = std::collections::HashSet::new();
        let mut st = conn.prepare("SELECT msgid, subject, body FROM msgs WHERE rowid % 37 = 0 ORDER BY rowid").unwrap();
        let mut rows = st.query([]).unwrap();
        while sample.len() < 1000 && let Some(r) = rows.next().unwrap() {
            let (id, subject, body): (String, String, String) = (r.get(0).unwrap(), r.get(1).unwrap(), r.get(2).unwrap());
            // Skip trivial cases: short subjects, short bodies, and bodies that repeat the subject.
            let words = subject.split_whitespace().count();
            if id.is_empty() || words < 4 || body.split_whitespace().count() < 60 || body.to_lowercase().contains(&subject.to_lowercase()) {
                continue;
            }
            if seen.insert(id) {
                sample.push((subject, body));
            }
        }
        println!("sample: {} messages", sample.len());
        let corpus: Vec<(usize, String)> = sample
            .iter()
            .enumerate()
            .flat_map(|(i, (_, b))| chunk::chunk("", b).into_iter().map(move |c| (i, c.trim_start_matches('\n').to_string())))
            .collect();
        type Loader<'a> = Box<dyn Fn() -> Result<Box<dyn Embedder>> + 'a>;
        let models: Vec<(&str, Loader)> = vec![
            ("bge-small seq 256", Box::new(|| Ok(Box::new(Bge::load(&crate::config::expand(&cfg.semantic.model_dir), 32, 256)?) as Box<dyn Embedder>))),
            ("bge-small seq 128", Box::new(|| Ok(Box::new(Bge::load(Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/spikes/ane/models")), 32, 128)?) as Box<dyn Embedder>))),
            ("Apple NLContextualEmbedding", Box::new(|| Ok(Box::new(NlContextual::load()?) as Box<dyn Embedder>))),
        ];
        println!("| model | recall@1 | recall@10 | MRR | embed time |");
        for (name, load) in models {
            let Ok(e) = load() else {
                println!("| {name} | not available | | | |");
                continue;
            };
            let t = Instant::now();
            let texts: Vec<String> = corpus.iter().map(|(_, c)| c.clone()).collect();
            let cv = e.embed(&texts).unwrap();
            let qv: Vec<Vec<f32>> = sample.iter().map(|(s, _)| e.embed_query(s).unwrap()).collect();
            let secs = t.elapsed().as_secs_f64();
            let (mut r1, mut r10, mut mrr) = (0.0, 0.0, 0.0);
            for (qi, q) in qv.iter().enumerate() {
                let mut best = vec![f32::MIN; sample.len()];
                for ((owner, _), v) in corpus.iter().zip(&cv) {
                    let sim: f32 = q.iter().zip(v).map(|(a, b)| a * b).sum();
                    best[*owner] = best[*owner].max(sim);
                }
                let rank = best.iter().filter(|&&x| x > best[qi]).count() + 1;
                r1 += f64::from(rank == 1);
                r10 += f64::from(rank <= 10);
                mrr += 1.0 / rank as f64;
            }
            let n = sample.len() as f64;
            println!("| {name} | {:.3} | {:.3} | {:.3} | {secs:.1} s |", r1 / n, r10 / n, mrr / n);
        }

        let Ok(tsv) = std::fs::read_to_string(crate::config::expand("~/.config/mailsearch/eval.tsv")) else { return };
        let e = load(&cfg).unwrap();
        let pairs: Vec<(&str, &str)> = tsv.lines().filter_map(|l| l.split_once('\t')).collect();
        println!("your queries: {}", pairs.len());
        for mode in [Mode::Keyword, Mode::Semantic, Mode::Hybrid] {
            let mut hits10 = 0;
            for (text, want) in &pairs {
                let mut q = Query { fts: Some(text.to_string()), mode, limit: 10, ..Query::new(&cfg.search) };
                prepare(&mut q, text, &*e).unwrap();
                let found = db::search(&conn, &q).map(|h| h.iter().any(|h| h.msgid == want.trim_matches(['<', '>']))).unwrap_or(false);
                hits10 += usize::from(found);
            }
            println!("{mode:?}: {hits10}/{} found in the top 10", pairs.len());
        }
    }
}
