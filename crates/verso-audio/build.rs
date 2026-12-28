//! Builds libopus's decoder (the third_party/opus submodule) and Sonic
//! (`sonic/`) with the `cc` crate: the same sources for the desktop and the
//! Kindle, no autotools. `sonic/` is unmodified from
//! github.com/waywardgeek/sonic at `release-0.2.0` (60eeb064).

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

/// The C files a list in one of Opus's `*.mk` files names.
fn sources(opus: &Path, mk: &str, list: &str) -> Vec<PathBuf> {
    let text = fs::read_to_string(opus.join(mk)).unwrap_or_else(|e| panic!("third_party/opus/{mk}: {e}"));
    let mut lines = text.lines().skip_while(|line| line.split_once('=').is_none_or(|(name, _)| name.trim() != list));
    lines.next().unwrap_or_else(|| panic!("no {list} in {mk}"));
    let mut files = Vec::new();
    for line in lines {
        let file = line.trim_end_matches('\\').trim();
        if !file.is_empty() {
            files.push(opus.join(file));
        }
        if !line.ends_with('\\') {
            break;
        }
    }
    files
}

fn main() {
    let manifest = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let opus = manifest.join("../../third_party/opus").canonicalize().expect("third_party/opus missing");
    let arm = env::var("CARGO_CFG_TARGET_ARCH").unwrap() == "arm";
    println!("cargo:rerun-if-changed=sonic");
    // Rebuild when the submodule moves to another commit.
    println!("cargo:rerun-if-changed={}", opus.join(".git").display());

    let mut build = cc::Build::new();
    build.warnings(false).define("NDEBUG", None);
    if arm {
        build.flag("-mcpu=cortex-a9");
    }

    let mut decoder = build.clone();
    for dir in ["include", "celt", "silk", "silk/float", "src", ""] {
        decoder.include(opus.join(dir));
    }
    decoder.define("OPUS_BUILD", None).define("VAR_ARRAYS", None).define("HAVE_LRINT", None);
    decoder.define("HAVE_LRINTF", None);
    // Opus's lists don't split encoder from decoder; the linker drops what
    // isn't called.
    for (mk, list) in [
        ("opus_sources.mk", "OPUS_SOURCES"),
        ("opus_sources.mk", "OPUS_SOURCES_FLOAT"),
        ("celt_sources.mk", "CELT_SOURCES"),
        ("silk_sources.mk", "SILK_SOURCES"),
        ("silk_sources.mk", "SILK_SOURCES_FLOAT"),
    ] {
        decoder.files(sources(&opus, mk, list));
    }
    decoder.compile("opus");

    build.file(manifest.join("sonic/sonic.c")).compile("sonic");
}
