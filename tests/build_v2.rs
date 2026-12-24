//! `karac build` on v2 (M3 item 4, CLI half, B-2026-10-22-14): a single file,
//! a package built from one of its files or from its directory, `install`,
//! the flags v2 refuses by name, and the refused `--legacy`.
//!
//! Without the llvm feature there is no code generator, so the build is the
//! check alone: each test asserts the executable only where one is made.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const LLVM: bool = cfg!(feature = "llvm");

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("karac-build-v2-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn package(tag: &str, util: &str) -> PathBuf {
    let dir = scratch(tag);
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(
        dir.join("kara.toml"),
        "[package]\nname = \"pkg\"\nversion = \"0.1.0\"\nauthors = []\nedition = \"2026\"\n\n[dependencies]\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("src/main.kara"),
        "import util.{double};\n\nfn main() {\n    println(f\"{double(21)}\");\n}\n",
    )
    .unwrap();
    std::fs::write(dir.join("src/util.kara"), util).unwrap();
    dir
}

const UTIL: &str = "pub fn double(x: i64) -> i64 {\n    x * 2\n}\n";

fn karac(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_karac"))
        .env_remove("KARAC_LEGACY")
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap()
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// The executable's stdout, after asserting it ran cleanly.
fn ran(exe: &Path) -> String {
    let out = Command::new(exe).output().unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    text(&out.stdout)
}

/// A build that succeeded: `Built: <exe>` with the llvm feature (after a
/// package's summary), the check-only note without it.
fn built(out: &Output) {
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    if LLVM {
        assert!(
            text(&out.stdout)
                .lines()
                .last()
                .is_some_and(|l| l.starts_with("Built: ")),
            "{}",
            text(&out.stdout)
        );
    } else {
        assert!(
            text(&out.stderr).contains("karac build requires the llvm feature"),
            "{}",
            text(&out.stderr)
        );
    }
}

#[test]
fn build_v2_builds_a_file() {
    let dir = scratch("file");
    std::fs::write(
        dir.join("hello.kara"),
        "fn main() {\n    let x = 9223372036854775807;\n    println(f\"hi {x}\");\n}\n",
    )
    .unwrap();
    let out = karac(&dir, &["build", "hello.kara"]);
    built(&out);
    let named = karac(
        &dir,
        &["build", "hello.kara", "-o", "other", "--output=json"],
    );
    assert_eq!(named.status.code(), Some(0), "{}", text(&named.stderr));
    if LLVM {
        assert_eq!(ran(&dir.join("hello")), "hi 9223372036854775807\n");
        // The batch document's fields ride the success object
        // (B-2026-11-16-46).
        let doc: serde_json::Value = serde_json::from_slice(&named.stdout).unwrap();
        assert_eq!(doc["status"], "ok", "{doc}");
        assert_eq!(doc["output"], "other", "{doc}");
        assert_eq!(doc["diagnostics"], serde_json::json!([]), "{doc}");
        assert!(
            doc["program_effects"]
                .as_array()
                .is_some_and(|e| e.contains(&serde_json::json!("writes(Stdout)"))),
            "{doc}"
        );
        assert_eq!(ran(&dir.join("other")), "hi 9223372036854775807\n");
    }
}

/// A package builds from its directory into `<root>/dist/native/<name>`
/// (B-2026-10-30-31, B-2026-11-05-12), and from one of its files into that
/// file's stem; an error names the file it is in.
#[test]
fn build_v2_builds_a_package() {
    let dir = package("pkg", UTIL);
    let out = karac(&dir, &["build"]);
    built(&out);
    // Text mode prints no package summary, which `--output=json` carries
    // (B-2026-10-31-22).
    assert!(
        !text(&out.stdout).contains("project:") && !text(&out.stdout).contains("modules:"),
        "{}",
        text(&out.stdout)
    );
    let member = karac(&dir, &["build", "src/main.kara", "-o", "m"]);
    built(&member);
    if LLVM {
        assert_eq!(ran(&dir.join("dist/native/pkg")), "42\n");
        assert!(!dir.join("pkg").exists());
        assert_eq!(ran(&dir.join("m")), "42\n");
    }
    let bad = package(
        "pkg-bad",
        &format!("{UTIL}\npub fn keep(v: Vec[i64]) -> Vec[i64] {{\n    v\n}}\n"),
    );
    let out = karac(&bad, &["build"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        // The package's own path for the file: `src\util.kara` on Windows.
        text(&out.stderr)
            .replace('\\', "/")
            .contains("src/util.kara:6:5:"),
        "{}",
        text(&out.stderr)
    );
    let json = karac(&bad, &["build", "--output=json"]);
    assert!(
        text(&json.stdout)
            .replace("\\\\", "/")
            .contains("\"file\":\"src/util.kara\",\"line\":6"),
        "{}",
        text(&json.stdout)
    );
}

/// `karac install path=<dir>` builds the package on v2 and copies it.
#[test]
fn build_v2_install_builds_on_v2() {
    let dir = package("install", UTIL);
    let root = scratch("install-root");
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .env_remove("KARAC_LEGACY")
        .env("KARAC_INSTALL_ROOT", &root)
        .current_dir(&dir)
        .args(["install", "path=."])
        .output()
        .unwrap();
    if LLVM {
        assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
        assert_eq!(ran(&root.join("pkg")), "42\n");
    }
}

/// A flag `karac build` does not support in 0.8 is refused by name, in
/// words that name no internal milestone (B-2026-10-31-22).
#[test]
fn build_v2_refuses_legacy_only_flags_by_name() {
    let dir = scratch("flags");
    std::fs::write(dir.join("a.kara"), "fn main() {\n    println(\"a\");\n}\n").unwrap();
    let out = karac(
        &dir,
        &["build", "a.kara", "--simd-report", "--target=wasm_browser"],
    );
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        text(&out.stderr),
        "error: `karac build` does not support `--simd-report` in 0.8\n\
         error: `--target=wasm_browser` builds the browser wasm bindings, which is not in 0.8\n"
    );
    let json = karac(
        &dir,
        &["build", "a.kara", "--crate-type=staticlib", "--output=json"],
    );
    assert_eq!(json.status.code(), Some(1));
    assert!(
        // The diagnostics document, its one record coded (B-2026-11-25-60).
        text(&json.stdout).starts_with("{\"status\":\"error\",\"diagnostics\":[{\"severity\":\"error\",\"phase\":\"build\",\"concept\":\"compilation/pipeline\",\"code\":\"build\",\"message\":\"error: `--crate-type` builds the exported C ABI, which is not in 0.8"),
        "{}",
        text(&json.stdout)
    );
    // The host's own name for itself is not a cross target.
    let native = karac(&dir, &["build", "a.kara", "--target=native"]);
    built(&native);
}

/// The v2 build honours `KARAC_AUTO_PAR=1` (M4 item 14), so it no longer
/// warns that it ignores it (which B-2026-10-22-21 added while the flag
/// built a sequential binary).
#[test]
fn build_v2_honours_auto_par_without_a_warning() {
    let dir = scratch("autopar");
    std::fs::write(dir.join("a.kara"), "fn main() {\n    println(\"a\");\n}\n").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .env_remove("KARAC_LEGACY")
        .env("KARAC_AUTO_PAR", "1")
        .current_dir(&dir)
        .args(["build", "a.kara"])
        .output()
        .unwrap();
    built(&out);
    assert!(
        !text(&out.stderr).contains("KARAC_AUTO_PAR"),
        "{}",
        text(&out.stderr)
    );
}

/// `--legacy` named the build M3 deleted and is refused; `KARAC_LEGACY=1`
/// changes nothing, so the package builds on v2.
#[test]
fn build_v2_legacy_flag_is_refused_and_env_is_ignored() {
    let dir = package("legacy", UTIL);
    let flag = karac(&dir, &["build", "--legacy"]);
    assert_eq!(flag.status.code(), Some(2), "{}", text(&flag.stderr));
    assert!(
        text(&flag.stderr).contains("--legacy is gone"),
        "{}",
        text(&flag.stderr)
    );
    let env = Command::new(env!("CARGO_BIN_EXE_karac"))
        .env("KARAC_LEGACY", "1")
        .current_dir(&dir)
        .arg("build")
        .output()
        .unwrap();
    built(&env);
}

/// A package's dependencies are resolved as the legacy build resolved them
/// (kara.lock written), and their modules are part of the program.
#[test]
fn build_v2_builds_a_package_with_a_path_dependency() {
    let dir = scratch("deps");
    let manifest = |name: &str, deps: &str| {
        format!(
            "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nauthors = []\nedition = \"2026\"\n\n[dependencies]\n{deps}"
        )
    };
    std::fs::create_dir_all(dir.join("dep/src")).unwrap();
    std::fs::create_dir_all(dir.join("app/src")).unwrap();
    std::fs::write(dir.join("dep/kara.toml"), manifest("dep", "")).unwrap();
    std::fs::write(
        dir.join("dep/src/lib.kara"),
        "pub fn answer() -> i64 {\n    42\n}\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("app/kara.toml"),
        manifest("app", "dep = { path = \"../dep\" }\n"),
    )
    .unwrap();
    std::fs::write(
        dir.join("app/src/main.kara"),
        "import dep.answer;\n\nfn main() {\n    println(f\"{answer()}\");\n}\n",
    )
    .unwrap();
    let app = dir.join("app");
    let out = karac(&app, &["build"]);
    built(&out);
    assert!(app.join("kara.lock").is_file());
    if LLVM {
        assert_eq!(ran(&app.join("dist/native/app")), "42\n");
    }
}

/// `--release` strips `dbg()`'s printing (its value stays) and the contracts.
#[test]
fn build_v2_release_strips_dbg_and_contracts() {
    let dir = scratch("release");
    std::fs::write(
        dir.join("r.kara"),
        "fn half(x: i64) -> i64\n    requires x > 0\n{\n    x / 2\n}\n\n\
         fn main() {\n    let x = dbg(1 + 2);\n    println(f\"{x} {half(-4)}\");\n}\n",
    )
    .unwrap();
    let debug = karac(&dir, &["build", "r.kara", "-o", "debug"]);
    built(&debug);
    let release = karac(&dir, &["build", "--release", "r.kara", "-o", "release"]);
    built(&release);
    if LLVM {
        let out = Command::new(dir.join("debug")).output().unwrap();
        assert_eq!(out.status.code(), Some(101), "{}", text(&out.stderr));
        assert!(
            text(&out.stderr).contains("[r.kara:8] 1 + 2 = 3"),
            "{}",
            text(&out.stderr)
        );
        let out = Command::new(dir.join("release")).output().unwrap();
        assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
        assert_eq!(text(&out.stdout), "3 -2\n");
        assert_eq!(text(&out.stderr), "");
    }
}

/// B-2026-12-04-26: a native -O2 build of a long remainder recurrence.
#[test]
fn build_v2_runs_large_branchy_arithmetic_at_o2() {
    use std::fmt::Write as _;

    let dir = scratch("branchy-arithmetic");
    let mut src = String::from(
        "fn main() {\n    let mut s: i64 = 0;\n    let a = env.args().len() as i64;\n",
    );
    let mut expected: i64 = 0;
    for i in 0..400 {
        writeln!(
            src,
            "    if a + {i} > {} {{ s = (s * 7 + {i}) % 1000003; }} else {{ s += 1; }}",
            i % 7,
        )
        .unwrap();
        expected = (expected * 7 + i) % 1000003;
    }
    src.push_str("    println(s);\n}\n");
    std::fs::write(dir.join("main.kara"), src).unwrap();
    let ir = dir.join("main.ll");
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .current_dir(&dir)
        .env("KARAC_MIR_LL", &ir)
        .env("KARAC_MIR_LEN_RANGE", "1")
        .env_remove("KARAC_MIR_SIZED_VEC_LEN")
        .args(["build", "--release", "-O2", "main.kara"])
        .output()
        .unwrap();
    built(&out);
    if LLVM {
        let exe = dir.join(format!("main{}", std::env::consts::EXE_SUFFIX));
        assert_eq!(ran(&exe), format!("{expected}\n"));
        // The default profitability gate must still recognize the target
        // workload: Vec[String]'s 24-byte layout bounds the length.
        let ir = std::fs::read_to_string(ir).unwrap();
        assert!(ir.contains("!{i64 0, i64 384307168202282326}"));
        // The narrower length fact and the second propagation stage may
        // both be switched off; neither changes the result.
        let baseline = Command::new(env!("CARGO_BIN_EXE_karac"))
            .current_dir(&dir)
            .env("KARAC_MIR_SIZED_VEC_LEN", "0")
            .env("KARAC_MIR_LARGE_REMAINDER_SCCP", "0")
            .args(["build", "--release", "-O2", "main.kara", "-o", "baseline"])
            .output()
            .unwrap();
        built(&baseline);
        let exe = dir.join(format!("baseline{}", std::env::consts::EXE_SUFFIX));
        assert_eq!(ran(&exe), format!("{expected}\n"));
    }
    let _ = std::fs::remove_dir_all(&dir);
}
