//! Build script declaring Verus's `verus_only` cfg so `unexpected_cfgs` stays clean
//! while keeping `[lints] workspace = true`.

fn main() {
    println!("cargo::rustc-check-cfg=cfg(verus_only)");
}
