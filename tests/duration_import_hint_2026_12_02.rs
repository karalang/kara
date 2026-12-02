//! `Duration` named without its import is refused with the module to import
//! it from, and `karac fix` adds the import (B-2026-12-02-209). `std.time`
//! and `std.web.time` both define `Duration`, and the lookup used to name
//! neither: the error said only "undefined name 'Duration'", with no fix.

use std::process::Command;

fn karac(dir: &std::path::Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap()
}

#[test]
fn duration_without_its_import_names_std_time_and_is_fixed() {
    let dir = std::env::temp_dir().join(format!("karac-duration-hint-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let src = "fn main() {\n    let d = Duration.ms(5);\n    println(f\"{d.as_ms()}\");\n}\n";
    std::fs::write(dir.join("main.kara"), src).unwrap();
    let out = karac(&dir, &["check", "main.kara"]);
    let err =
        String::from_utf8_lossy(&out.stderr).into_owned() + &String::from_utf8_lossy(&out.stdout);
    assert!(!out.status.success(), "check must refuse: {err}");
    assert!(
        err.contains("`Duration` is in the library module `std.time`")
            && err.contains("import std.time.{Duration};"),
        "{err}"
    );
    karac(&dir, &["fix", "main.kara"]);
    let fixed = std::fs::read_to_string(dir.join("main.kara")).unwrap();
    assert!(
        fixed.starts_with("import std.time.{Duration};\n"),
        "{fixed}"
    );
    let out = karac(&dir, &["check", "main.kara"]);
    assert!(
        out.status.success(),
        "the fixed program checks: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let _ = std::fs::remove_dir_all(&dir);
}
