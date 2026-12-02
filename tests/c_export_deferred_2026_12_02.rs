//! B-2026-12-02-16: v1 has no C-callable Kāra entry point (docs/deferred.md
//! § Exported C ABI, review ruling 2026-12-02). A bodied `extern "C" fn` is a
//! C export whether or not it is `pub`, and no symbol is emitted for one, so
//! it is refused as deferred, with a `karac fix` that drops `extern "C"`. A
//! raw pointer to a function value or closure, the only shape a C callback
//! could take, is refused too: a C caller of it is undefined behaviour. Each
//! case is a `conformance/deferred/*_refused` cell.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn karac(args: &[&str], path: &Path) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(args)
        .arg(path)
        .stdin(Stdio::null())
        .output()
        .expect("karac");
    (
        out.status.success(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    )
}

fn cell(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("conformance/deferred")
        .join(format!("{name}.kara"))
}

fn scratch(name: &str, src: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("c-export-{name}-{}.kara", std::process::id()));
    std::fs::write(&path, src).unwrap();
    path
}

/// The cell is refused with every line of its `.refused` file, and, with a
/// `.fixed` file, `karac fix` writes exactly that program, which checks clean.
fn refused(name: &str) {
    let src = cell(name);
    let (ok, diag) = karac(&["check"], &src);
    assert!(!ok, "{name} must be refused");
    for line in std::fs::read_to_string(src.with_extension("refused"))
        .unwrap()
        .lines()
        .filter(|l| !l.trim().is_empty())
    {
        assert!(diag.contains(line), "{name}: want {line:?}: {diag}");
    }
    let fixed = src.with_extension("fixed");
    if fixed.exists() {
        let tmp = scratch(name, &std::fs::read_to_string(&src).unwrap());
        let _ = karac(&["fix"], &tmp);
        let got = std::fs::read_to_string(&tmp).unwrap();
        assert_eq!(got, std::fs::read_to_string(&fixed).unwrap(), "{name}: fix");
        let (ok, diag) = karac(&["check"], &tmp);
        let _ = std::fs::remove_file(&tmp);
        assert!(ok, "{name}: the fixed program is refused: {diag}");
        assert!(
            !diag.contains("warning"),
            "{name}: the fixed program warns: {diag}"
        );
    }
}

fn accepted(name: &str, src: &str) {
    let path = scratch(name, src);
    let (ok, diag) = karac(&["check"], &path);
    let _ = std::fs::remove_file(&path);
    assert!(ok, "{name} must be accepted: {diag}");
}

#[test]
fn c_export_private_extern_fn_is_refused_with_a_fix() {
    refused("c_export_private_refused");
}

#[test]
fn c_export_pub_extern_fn_is_still_refused() {
    refused("exported_c_abi_refused");
}

#[test]
fn c_callback_pointer_to_a_function_is_refused() {
    refused("c_callback_pointer_refused");
}

#[test]
fn c_callback_pointer_mut_to_a_closure_is_refused() {
    let path = scratch(
        "ptr_mut_closure",
        "fn main() {\n    let mut f = || println(\"hi\");\n    let p = ptr.mut(f);\n}\n",
    );
    let (ok, diag) = karac(&["check"], &path);
    let _ = std::fs::remove_file(&path);
    assert!(!ok, "ptr.mut of a closure must be refused");
    assert!(
        diag.contains("`ptr.mut` of a function value is not available")
            && diag.contains("docs/deferred.md § Exported C ABI"),
        "{diag}"
    );
}

#[test]
fn c_callback_pointer_to_data_is_still_accepted() {
    accepted(
        "ptr_const_data",
        "fn main() {\n    let x: i64 = 1;\n    let p = ptr.const(x);\n    let _ = p;\n}\n",
    );
}

#[test]
fn c_import_block_is_still_accepted() {
    accepted(
        "import_block",
        "unsafe extern \"C\" {\n    fn abs(x: i32) -> i32;\n}\nfn main() {\n    let n = unsafe { abs(-3) };\n    println(f\"{n}\");\n}\n",
    );
}
