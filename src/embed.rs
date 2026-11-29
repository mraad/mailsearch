//! Phase 2: text -> vectors for semantic search, all on this Mac.
//! `Bge`: BAAI/bge-small-en-v1.5 converted to Core ML (scripts/convert_bge.py), run via objc2-core-ml
//! on CPU and GPU, tokenized with the `tokenizers` crate. Nothing here touches the network.

use anyhow::{Context, Result, bail, ensure};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::AnyThread;
use objc2_core_ml::{
    MLComputeUnits, MLDictionaryFeatureProvider, MLFeatureProvider, MLFeatureValue, MLModel, MLModelConfiguration,
    MLMultiArray, MLMultiArrayDataType,
};
use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSString, NSURL};
use std::path::{Path, PathBuf};
use tokenizers::{PaddingParams, PaddingStrategy, Tokenizer, TruncationParams};

pub trait Embedder {
    /// Stable name stored in the index; a different id needs `embed --rebuild`.
    fn id(&self) -> &str;
    fn dim(&self) -> usize;
    /// One L2-normalized vector per text.
    fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>>;
}

pub fn default_model_dir() -> PathBuf {
    crate::config::expand("~/Library/Application Support/mailsearch/models")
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
            config.setComputeUnits(MLComputeUnits::CPUAndGPU);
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

    fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        let ids = self.token_ids(texts)?;
        let mut out = Vec::with_capacity(texts.len());
        for batch in ids.chunks(self.batch) {
            out.extend(self.run_batch(batch)?);
        }
        Ok(out)
    }
}

/// `x.mlpackage` -> `x.mlmodelc` beside it, compiled once (and again if the package is newer).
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
        let dir = default_model_dir();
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
    #[ignore = "reads the real index: cargo test --release bge_throughput -- --ignored --nocapture"]
    fn bge_throughput() {
        let db = crate::config::Config::default().db_path();
        let conn = crate::db::open_ro(&db).unwrap();
        let texts: Vec<String> = conn
            .prepare("SELECT subject, body FROM msgs LIMIT 1024").unwrap()
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))).unwrap()
            .filter_map(|r| r.ok())
            .filter_map(|(s, b)| crate::chunk::chunk(&s, &b).into_iter().next())
            .collect();
        let bge = Bge::load(&default_model_dir(), 32, 256).unwrap();
        bge.embed(&texts[..32]).unwrap(); // warm up
        let t = std::time::Instant::now();
        let v = bge.embed(&texts).unwrap();
        let secs = t.elapsed().as_secs_f64();
        println!("{} chunks in {secs:.2} s: {:.0} chunks/s", v.len(), v.len() as f64 / secs);
        let t = std::time::Instant::now();
        let ids = bge.token_ids(&texts).unwrap();
        let tok = t.elapsed().as_secs_f64();
        let t = std::time::Instant::now();
        for b in ids.chunks(32) {
            bge.run_batch(b).unwrap();
        }
        println!("tokenize {tok:.2} s, model {:.2} s", t.elapsed().as_secs_f64());
    }
}
