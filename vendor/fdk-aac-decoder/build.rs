//! Builds the decoder of the FDK AAC library from the source in `fdk/`.
//!
//! The library is C++ that uses none of the C++ runtime, so none is
//! linked: nothing has to be shipped beside the engine for it.

use std::path::Path;

/// The parts of the library the decoder is made of.
const PARTS: [&str; 9] = [
    "libAACdec",
    "libArithCoding",
    "libDRCdec",
    "libFDK",
    "libMpegTPDec",
    "libPCMutils",
    "libSACdec",
    "libSBRdec",
    "libSYS",
];

fn main() {
    let mut build = cc::Build::new();
    build.cpp(true).cpp_link_stdlib(None).warnings(false).define("FDK_FALLTHROUGH", "");
    for flag in [
        "-fno-exceptions",
        "-fno-rtti",
        "-fno-threadsafe-statics",
        // The library puts the time of the build in its version text;
        // without it the same source gives the same bytes every time.
        "-Wno-builtin-macro-redefined",
        "-D__DATE__=\"\"",
        "-D__TIME__=\"\"",
    ] {
        build.flag_if_supported(flag);
    }
    for part in PARTS {
        build.include(Path::new("fdk").join(part).join("include"));
        let sources = Path::new("fdk").join(part).join("src");
        println!("cargo:rerun-if-changed={}", sources.display());
        let mut files: Vec<_> = std::fs::read_dir(&sources)
            .unwrap_or_else(|e| panic!("{}: {e}", sources.display()))
            .filter_map(|entry| entry.ok().map(|e| e.path()))
            .filter(|path| path.extension().is_some_and(|e| e == "cpp"))
            .collect();
        files.sort();
        build.files(files);
    }
    build.compile("rustyamp_fdk_aac");
}
