//! Builds Leptonica (C) and Tesseract (C++, LSTM engine only) for the
//! `wasm32-wasip2` component, plus the small C++ bridge in `src/tess_bridge.cpp`.
//!
//! Sources are the trimmed, pinned archives in `vendor/*/source.tar.zst` (see
//! each `SCRYER_VENDOR_METADATA`); `vendor/tessdata_fast` is embedded by the
//! crate itself. C and C++ are compiled with a wasi-sdk
//! release: `WASI_SDK_PATH` names its root, or `CLANG` and `WASI_SYSROOT` (as
//! the CI workflows set them) name its clang and sysroot. libc++ and libc++abi
//! come from that sysroot, in their no-exceptions build when it has one.
//!
//! Build choices: no exceptions, no OpenMP, no threads, the legacy engine and
//! ScrollView compiled out, and no Leptonica image codecs (the plugin hands
//! Tesseract raw 8-bit pixels).
//!
//! On a non-WASI target (native `cargo test` and `cargo clippy`) nothing is
//! compiled: the plugin's recogniser is a stub there.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

const BUILD_CONFIG_VERSION: &str = "ocr-tesseract-v2";

/// Tesseract sources dropped with `DISABLED_LEGACY_ENGINE`, from the upstream
/// CMakeLists.txt of 5.5.2.
const TESSERACT_LEGACY: &[&str] = &[
    "ccmain/adaptions.cpp",
    "ccmain/docqual.cpp",
    "ccmain/equationdetect.cpp",
    "ccmain/fixspace.cpp",
    "ccmain/fixxht.cpp",
    "ccmain/osdetect.cpp",
    "ccmain/par_control.cpp",
    "ccmain/recogtraining.cpp",
    "ccmain/superscript.cpp",
    "ccmain/tessbox.cpp",
    "ccmain/tfacepp.cpp",
    "ccstruct/fontinfo.cpp",
    "ccstruct/params_training_featdef.cpp",
    "ccutil/ambigs.cpp",
    "ccutil/bitvector.cpp",
    "ccutil/indexmapbidi.cpp",
    "classify/adaptive.cpp",
    "classify/adaptmatch.cpp",
    "classify/blobclass.cpp",
    "classify/cluster.cpp",
    "classify/clusttool.cpp",
    "classify/cutoffs.cpp",
    "classify/featdefs.cpp",
    "classify/float2int.cpp",
    "classify/fpoint.cpp",
    "classify/intfeaturespace.cpp",
    "classify/intfx.cpp",
    "classify/intmatcher.cpp",
    "classify/intproto.cpp",
    "classify/kdtree.cpp",
    "classify/mf.cpp",
    "classify/mfoutline.cpp",
    "classify/mfx.cpp",
    "classify/normfeat.cpp",
    "classify/normmatch.cpp",
    "classify/ocrfeatures.cpp",
    "classify/outfeat.cpp",
    "classify/picofeat.cpp",
    "classify/protos.cpp",
    "classify/shapeclassifier.cpp",
    "classify/shapetable.cpp",
    "classify/tessclassifier.cpp",
    "classify/trainingsample.cpp",
    "dict/permdawg.cpp",
    "dict/hyphen.cpp",
    "wordrec/associate.cpp",
    "wordrec/chop.cpp",
    "wordrec/chopper.cpp",
    "wordrec/drawfx.cpp",
    "wordrec/findseam.cpp",
    "wordrec/gradechop.cpp",
    "wordrec/language_model.cpp",
    "wordrec/lm_consistency.cpp",
    "wordrec/lm_pain_points.cpp",
    "wordrec/lm_state.cpp",
    "wordrec/outlines.cpp",
    "wordrec/params_model.cpp",
    "wordrec/pieces.cpp",
    "wordrec/plotedges.cpp",
    "wordrec/render.cpp",
    "wordrec/segsearch.cpp",
    "wordrec/wordclass.cpp",
];

/// Directories of `src/` whose `.cpp` files make up libtesseract.
const TESSERACT_DIRS: &[&str] = &[
    "api", "ccmain", "ccstruct", "ccutil", "classify", "cutil", "dict", "lstm", "textord",
    "viewer", "wordrec",
];

/// Only the generic kernels: the x86/ARM/RISC-V SIMD files never apply to wasm.
const TESSERACT_ARCH: &[&str] = &[
    "arch/dotproduct.cpp",
    "arch/simddetect.cpp",
    "arch/intsimdmatrix.cpp",
];

/// Renderers the plugin never uses: they pull in PDF/hOCR/ALTO writers.
const TESSERACT_SKIP: &[&str] = &[
    "api/altorenderer.cpp",
    "api/hocrrenderer.cpp",
    "api/lstmboxrenderer.cpp",
    "api/pagerenderer.cpp",
    "api/pdfrenderer.cpp",
    "api/renderer.cpp",
    "api/wordstrboxrenderer.cpp",
];

#[derive(Clone, Copy)]
struct Features {
    simd128: bool,
    relaxed_simd: bool,
}

impl Features {
    fn from_env() -> Self {
        let raw = env::var("SCRYER_WASM_REQUIRED_FEATURES").unwrap_or_default();
        let mut features = Features {
            simd128: false,
            relaxed_simd: false,
        };
        for value in raw.split(',').map(str::trim).filter(|v| !v.is_empty()) {
            match value {
                "simd128" => features.simd128 = true,
                "relaxed-simd" => features.relaxed_simd = true,
                other => panic!("unsupported SCRYER_WASM_REQUIRED_FEATURES entry `{other}`"),
            }
        }
        assert!(
            !features.relaxed_simd || features.simd128,
            "relaxed-simd requires simd128 in SCRYER_WASM_REQUIRED_FEATURES"
        );
        features
    }
}

/// The wasi-sdk tools and sysroot.
struct Toolchain {
    clang: PathBuf,
    clangxx: PathBuf,
    ar: PathBuf,
    sysroot: PathBuf,
}

impl Toolchain {
    fn from_env(target: &str) -> Self {
        let env_path = |name: &str| {
            env::var_os(name)
                .map(PathBuf::from)
                .filter(|p| !p.as_os_str().is_empty())
        };
        let toolchain = if let Some(sdk) = env_path("WASI_SDK_PATH") {
            Toolchain {
                clang: sdk.join("bin/clang"),
                clangxx: sdk.join("bin/clang++"),
                ar: sdk.join("bin/llvm-ar"),
                sysroot: sdk.join("share/wasi-sysroot"),
            }
        } else if let (Some(clang), Some(sysroot)) = (env_path("CLANG"), env_path("WASI_SYSROOT")) {
            let bin = clang.parent().map(Path::to_path_buf).unwrap_or_default();
            Toolchain {
                clangxx: bin.join("clang++"),
                ar: env_path("LLVM_AR").unwrap_or_else(|| bin.join("llvm-ar")),
                clang,
                sysroot,
            }
        } else {
            panic!(
                "no wasi-sdk for {target}: set WASI_SDK_PATH to an unpacked wasi-sdk release, \
                 or CLANG and WASI_SYSROOT to its clang and share/wasi-sysroot"
            )
        };
        for path in [
            &toolchain.clang,
            &toolchain.clangxx,
            &toolchain.ar,
            &toolchain.sysroot,
        ] {
            assert!(
                path.exists(),
                "{} is missing from the wasi-sdk",
                path.display()
            );
        }
        toolchain
    }
}

fn main() {
    let manifest_dir = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let out_dir = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let target = env::var("TARGET").unwrap();
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src/tess_bridge.cpp");
    println!("cargo:rerun-if-changed=vendor");
    for name in [
        "WASI_SDK_PATH",
        "CLANG",
        "WASI_SYSROOT",
        "LLVM_AR",
        "SCRYER_WASM_REQUIRED_FEATURES",
    ] {
        println!("cargo:rerun-if-env-changed={name}");
    }
    if !target.starts_with("wasm32-wasi") {
        return;
    }

    let tools = Toolchain::from_env(&target);
    let features = Features::from_env();
    let stamp = format!(
        "{BUILD_CONFIG_VERSION}\nsimd={}\nrelaxed={}\nclang={}\n",
        features.simd128,
        features.relaxed_simd,
        tools.clang.display()
    );

    let lept = unpack(
        &manifest_dir.join("vendor/leptonica/source.tar.zst"),
        &out_dir.join("leptonica"),
        &stamp,
    );
    let tess = unpack(
        &manifest_dir.join("vendor/tesseract/source.tar.zst"),
        &out_dir.join("tesseract"),
        &stamp,
    );

    // Generated headers.
    let gen_dir = out_dir.join("gen");
    fs::create_dir_all(gen_dir.join("tesseract")).unwrap();
    fs::write(gen_dir.join("endianness.h"), "#define L_LITTLE_ENDIAN\n").unwrap();
    fs::write(
        gen_dir.join("config_auto.h"),
        "/* ocr-tesseract: shared by Leptonica and Tesseract */\n\
         #define HAVE_LIBJPEG 0\n#define HAVE_LIBTIFF 0\n#define HAVE_LIBPNG 0\n\
         #define HAVE_LIBZ 0\n#define HAVE_LIBGIF 0\n#define HAVE_LIBUNGIF 0\n\
         #define HAVE_LIBWEBP 0\n#define HAVE_LIBWEBP_ANIM 0\n#define HAVE_LIBJP2K 0\n\
         #define HAVE_FMEMOPEN 1\n#define HAVE_FSTATAT 0\n#define HAVE_DIRFD 0\n\
         #define HAVE_STDLIB_H 1\n\
         #define FAST_FLOAT 1\n#define DISABLED_LEGACY_ENGINE 1\n#define GRAPHICS_DISABLED 1\n\
         #define PACKAGE_VERSION \"5.5.2\"\n",
    )
    .unwrap();
    let version_in = fs::read_to_string(tess.join("include/tesseract/version.h.in")).unwrap();
    fs::write(
        gen_dir.join("tesseract/version.h"),
        version_in
            .replace("@GENERIC_MAJOR_VERSION@", "5")
            .replace("@GENERIC_MINOR_VERSION@", "5")
            .replace("@GENERIC_MICRO_VERSION@", "2")
            .replace("@PACKAGE_VERSION@", "5.5.2"),
    )
    .unwrap();

    // Baseline keeps -O2 rather than size-first: recognition time dominates.
    let opt = if features.simd128 { "-O3" } else { "-O2" };
    let configure = |build: &mut cc::Build, cxx: bool| {
        build
            .compiler(if cxx { &tools.clangxx } else { &tools.clang })
            .archiver(&tools.ar)
            .flag(format!("--target={target}"))
            .flag(format!("--sysroot={}", tools.sysroot.display()))
            .flag(opt)
            .flag("-fvisibility=hidden")
            .define("HAVE_CONFIG_H", None)
            .define("_WASI_EMULATED_PROCESS_CLOCKS", None)
            .define("_WASI_EMULATED_GETPID", None)
            .define("_WASI_EMULATED_SIGNAL", None)
            .warnings(false)
            .include(&gen_dir);
        if features.simd128 {
            build.flag("-msimd128");
        }
        if features.relaxed_simd {
            build.flag("-mrelaxed-simd");
        }
        if cxx {
            build
                .cpp(true)
                .cpp_link_stdlib(None)
                .std("c++17")
                .flag("-fno-exceptions")
                // simddetect.cpp calls getenv() without including <cstdlib>.
                .flag("-include")
                .flag("stdlib.h");
        }
    };

    // Leptonica: every source file, codecs compiled to stubs by config_auto.h.
    // WASI has no temporary files or shell: Leptonica's mkstemp() and system()
    // callers (debug and gnuplot helpers only) get stubs that always fail.
    fs::write(
        gen_dir.join("scryer_wasi_compat.h"),
        "#ifndef SCRYER_WASI_COMPAT_H\n#define SCRYER_WASI_COMPAT_H\nint mkstemp(char *);\n#endif\n",
    )
    .unwrap();
    fs::write(
        gen_dir.join("scryer_wasi_compat.c"),
        "#include <errno.h>\nint mkstemp(char *pattern) { (void)pattern; errno = ENOTSUP; return -1; }\n\
         int system(const char *command) { (void)command; errno = ENOTSUP; return -1; }\n",
    )
    .unwrap();
    let mut lb = cc::Build::new();
    configure(&mut lb, false);
    lb.include(lept.join("src"))
        .flag("-include")
        .flag(gen_dir.join("scryer_wasi_compat.h").to_str().unwrap())
        .file(gen_dir.join("scryer_wasi_compat.c"));
    for entry in fs::read_dir(lept.join("src")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|e| e == "c") {
            lb.file(path);
        }
    }
    lb.compile("scryer_leptonica");

    // Tesseract.
    let src = tess.join("src");
    let mut tb = cc::Build::new();
    configure(&mut tb, true);
    // Keep line images as pixels: without it Tesseract encodes every line
    // image to PNG (absent here, so it logs an error and falls back to PNM)
    // and decodes it again.
    tb.define("TESSERACT_IMAGEDATA_AS_PIX", None);
    tb.include(tess.join("include")).include(lept.join("src"));
    for dir in TESSERACT_DIRS {
        tb.include(src.join(dir));
    }
    tb.include(src.join("arch"));
    for dir in TESSERACT_DIRS {
        let mut files: Vec<PathBuf> = fs::read_dir(src.join(dir))
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|e| e == "cpp"))
            .collect();
        files.sort();
        for path in files {
            let rel = path
                .strip_prefix(&src)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            if TESSERACT_LEGACY.contains(&rel.as_str()) || TESSERACT_SKIP.contains(&rel.as_str()) {
                continue;
            }
            tb.file(path);
        }
    }
    for rel in TESSERACT_ARCH {
        tb.file(src.join(rel));
    }
    tb.compile("scryer_tesseract");

    let mut bb = cc::Build::new();
    configure(&mut bb, true);
    bb.include(tess.join("include"))
        .include(lept.join("src"))
        .file(manifest_dir.join("src/tess_bridge.cpp"))
        .compile("scryer_tess_bridge");

    // libc++ and libc++abi from the wasi-sdk sysroot, the no-exceptions build.
    let triple_lib = tools.sysroot.join("lib").join(&target);
    let noeh = triple_lib.join("noeh");
    let cxx_lib = if noeh.join("libc++.a").exists() {
        noeh
    } else {
        triple_lib.clone()
    };
    println!("cargo:rustc-link-search=native={}", cxx_lib.display());
    println!("cargo:rustc-link-lib=static=c++");
    println!("cargo:rustc-link-lib=static=c++abi");
    // The emulation shims the defines above ask for (clock(), getpid()).
    // Copied out so that the SDK's own libc.a, which sits in the same
    // directory, can never shadow the Rust toolchain's self-contained libc.
    let shim_dir = out_dir.join("wasi-shims");
    fs::create_dir_all(&shim_dir).unwrap();
    for name in [
        "wasi-emulated-process-clocks",
        "wasi-emulated-getpid",
        "wasi-emulated-signal",
    ] {
        let file = format!("lib{name}.a");
        fs::copy(triple_lib.join(&file), shim_dir.join(&file)).unwrap();
        println!("cargo:rustc-link-lib=static={name}");
    }
    println!("cargo:rustc-link-search=native={}", shim_dir.display());
}

/// Unpack a vendored `.tar.zst` once per build configuration; returns the
/// single top-level directory inside it.
fn unpack(archive: &Path, dest: &Path, stamp: &str) -> PathBuf {
    let stamp_path = dest.join(".scryer-stamp");
    if !fs::read_to_string(&stamp_path).is_ok_and(|s| s == stamp) {
        if dest.exists() {
            fs::remove_dir_all(dest).unwrap();
        }
        fs::create_dir_all(dest).unwrap();
        let file = fs::File::open(archive)
            .unwrap_or_else(|error| panic!("open {}: {error}", archive.display()));
        let decoder = zstd::stream::Decoder::new(file)
            .unwrap_or_else(|error| panic!("decompress {}: {error}", archive.display()));
        tar::Archive::new(decoder)
            .unpack(dest)
            .unwrap_or_else(|error| panic!("unpack {}: {error}", archive.display()));
        fs::write(&stamp_path, stamp).unwrap();
    }
    fs::read_dir(dest)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.is_dir())
        .expect("archive has a top-level directory")
}
