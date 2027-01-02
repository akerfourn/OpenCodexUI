use std::{env, fs, path::PathBuf};

/// Embeds the packaged Markdown renderer, or the plain reader used by a Cargo-only build.
fn main() {
    const ASSET: &str = "OPENCODEX_RELAY_READER_FORMAT";
    println!("cargo:rerun-if-env-changed={ASSET}");
    let input = env::var_os(ASSET)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("../../apps/remote-web/reader-format.mjs"));
    println!("cargo:rerun-if-changed={}", input.display());
    let output = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo output directory"));
    fs::copy(input, output.join("reader-format.js")).expect("copy remote reader formatter");
}
