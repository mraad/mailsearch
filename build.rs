//! Compile swift/fm.swift (Apple's on-device Foundation Model) into a static library and link it.
//! Needs Xcode with the macOS 26 SDK on Apple silicon. Without that, the build still succeeds:
//! it prints a warning and leaves out the `fm` cfg, so `fm::status()` reports the model unavailable.
//! shortcut: the Swift code targets macOS 26.0; weak-link FoundationModels if older macOS must run it.

use std::process::Command;

fn main() {
    println!("cargo::rustc-check-cfg=cfg(fm)");
    let src = "swift/fm.swift";
    println!("cargo:rerun-if-changed={src}");
    let target = (std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default(), std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default());
    if target != ("macos".into(), "aarch64".into()) {
        println!("cargo:warning=on-device model left out: needs macOS on Apple silicon (target is {}-{})", target.1, target.0);
        return;
    }
    let out = std::env::var("OUT_DIR").unwrap();
    let Some(sdk) = output(Command::new("xcrun").args(["--show-sdk-path"])) else {
        println!("cargo:warning=on-device model left out: xcrun not found (install Xcode)");
        return;
    };
    let swiftc = Command::new("xcrun")
        .args(["swiftc", "-O", "-parse-as-library", "-emit-library", "-static"])
        .args(["-module-name", "MailsearchFM", "-target", "arm64-apple-macos26.0", "-sdk", &sdk])
        .args(["-o", &format!("{out}/libmailsearch_fm.a"), src])
        .output();
    match swiftc {
        Ok(o) if o.status.success() => {}
        Ok(o) => {
            let why = String::from_utf8_lossy(&o.stderr);
            let first = why.lines().find(|l| l.contains("error")).unwrap_or("swiftc failed");
            println!("cargo:warning=on-device model left out (needs Xcode with the macOS 26 SDK): {first}");
            return;
        }
        Err(e) => {
            println!("cargo:warning=on-device model left out: cannot run swiftc: {e}");
            return;
        }
    }
    println!("cargo:rustc-cfg=fm");
    println!("cargo:rustc-link-search=native={out}");
    println!("cargo:rustc-link-lib=static=mailsearch_fm");
    // Swift objects auto-link libswiftCore etc. and FoundationModels; these paths let ld find them.
    println!("cargo:rustc-link-search=native={sdk}/usr/lib/swift");
    println!("cargo:rustc-link-search=framework={sdk}/System/Library/Frameworks");
    println!("cargo:rustc-link-arg=-Wl,-rpath,/usr/lib/swift");
}

fn output(cmd: &mut Command) -> Option<String> {
    let o = cmd.output().ok().filter(|o| o.status.success())?;
    Some(String::from_utf8(o.stdout).ok()?.trim().to_string())
}
