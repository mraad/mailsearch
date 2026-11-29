//! Apple's on-device Foundation Model (swift/fm.swift, linked by build.rs). Text generation only:
//! the framework has no embedding API. Only the CLI and TUI call this; MCP never does.

use anyhow::{Result, bail};
use std::ffi::{CStr, CString, c_char};

#[cfg(fm)]
unsafe extern "C" {
    fn fm_status() -> i32;
    #[cfg(test)]
    fn fm_context_size() -> i64;
    fn fm_answer(instructions: *const c_char, prompt: *const c_char, ok: *mut i32) -> *mut c_char;
    fn fm_free(p: *mut c_char);
}

// Built without the Swift library (build.rs printed why): the model is always unavailable.
#[cfg(not(fm))]
unsafe fn fm_status() -> i32 {
    9
}
#[cfg(all(not(fm), test))]
unsafe fn fm_context_size() -> i64 {
    0
}
#[cfg(not(fm))]
unsafe fn fm_answer(_: *const c_char, _: *const c_char, _: *mut i32) -> *mut c_char {
    std::ptr::null_mut()
}
#[cfg(not(fm))]
unsafe fn fm_free(_: *mut c_char) {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Available,
    DeviceNotEligible,
    AppleIntelligenceOff,
    ModelNotReady,
    Unavailable,
}

impl std::fmt::Display for Status {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(match self {
            Status::Available => "available",
            Status::DeviceNotEligible => "this Mac cannot run Apple Intelligence",
            Status::AppleIntelligenceOff => "Apple Intelligence is off (System Settings > Apple Intelligence & Siri)",
            Status::ModelNotReady => "the on-device model is not ready yet (still downloading or preparing)",
            Status::Unavailable => "the on-device model is unavailable",
        })
    }
}

pub fn status() -> Status {
    // SAFETY: no arguments; the Swift side only reads SystemLanguageModel.default.availability.
    match unsafe { fm_status() } {
        0 => Status::Available,
        1 => Status::DeviceNotEligible,
        2 => Status::AppleIntelligenceOff,
        3 => Status::ModelNotReady,
        _ => Status::Unavailable,
    }
}

/// Context window of the on-device model, in tokens (measured by the `fm_hello` spike).
#[cfg(test)]
pub fn context_size() -> i64 {
    // SAFETY: no arguments; reads a property.
    unsafe { fm_context_size() }
}

/// One answer from a fresh session on the on-device model. Blocks until the model is done.
pub fn answer(instructions: &str, prompt: &str) -> Result<String> {
    let s = status();
    if s != Status::Available {
        bail!("on-device model: {s}");
    }
    let (ins, p) = (CString::new(instructions)?, CString::new(prompt)?);
    let mut ok = 0;
    // SAFETY: both pointers are valid NUL-terminated strings for the call; the result is a
    // malloc'd string that we copy and then release with fm_free.
    let text = unsafe {
        let raw = fm_answer(ins.as_ptr(), p.as_ptr(), &mut ok);
        if raw.is_null() {
            bail!("on-device model returned nothing");
        }
        let text = CStr::from_ptr(raw).to_string_lossy().into_owned();
        fm_free(raw);
        text
    };
    if ok != 1 {
        bail!("on-device model: {text}");
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Mail must stay on this Mac: the Swift side may use only the on-device SystemLanguageModel.
    #[test]
    fn swift_never_uses_private_cloud_compute() {
        let src = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/swift/fm.swift")).unwrap();
        let code: String = src.lines().filter(|l| !l.trim_start().starts_with("//")).collect::<Vec<_>>().join("\n");
        assert!(!code.contains("PrivateCloudCompute"), "swift/fm.swift must not use Private Cloud Compute");
        assert!(code.contains("SystemLanguageModel.default"));
    }

    #[test]
    fn status_is_reported() {
        // Any value is fine; the call must not crash on any Mac that runs the tests.
        let s = status();
        assert!(!s.to_string().is_empty());
    }

    /// Phase 2 step 3 spike: one real answer, its latency, and the context size.
    #[test]
    #[ignore = "needs Apple Intelligence: cargo test --release fm_hello -- --ignored --nocapture"]
    fn fm_hello() {
        println!("status: {}, context size: {} tokens", status(), context_size());
        let t = std::time::Instant::now();
        let a = answer(
            "Answer in one short sentence, using only the sources. Cite a source as [n].",
            "Sources:\n[1] From: Acme Supply. Subject: Invoice #100234. Invoice #100234 for $412.50 is due in 14 days.\n\nQuestion: how much is the Acme invoice?",
        )
        .unwrap();
        println!("answer in {:.2} s: {a}", t.elapsed().as_secs_f64());
        assert!(a.contains("412"), "answer: {a}");
    }
}
