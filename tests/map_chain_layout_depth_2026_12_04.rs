//! A value type nested more than 64 levels deep is laid out whole
//! (B-2026-12-05-1). Each adapter of `v.iter().map(..).map(..)` wraps every
//! earlier one, so 63 maps put the `collect`'s `ItemValues` 65 levels down.
//! `mir::layout` gave up past 64 levels, the struct around it was laid out
//! short, and the built program sized that local one level short and called
//! a null closure (a segfault; `karac run` read past the vector). The cap is
//! now 4096 levels, and a struct whose field has no layout has none either,
//! so a deeper type fails to build rather than miscompiling. These pin the
//! built program's answer against the interpreter's at 62, 63 and 100
//! maps (400 also agrees, at over three minutes of a debug build). Bind the
//! chain and put another statement before collecting, so neither the direct
//! nor the adjacent-binding map/collect shortcut removes the adapters this
//! test is meant to lay out.

#![cfg(feature = "llvm")]

mod common;

use std::process::Command;

fn chain(n: usize) -> String {
    let maps: String = (0..n).map(|i| format!(".map(|x| x + {})", i % 2)).collect();
    format!(
        "fn main() {{\n    let v: Vec[i64] = [1, 2, 3];\n    let it = v.iter(){maps};\n    let zero: i64 = 0;\n    let w: Vec[i64] = it.collect();\n    println(w[2] + zero);\n}}\n"
    )
}

fn karac() -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_karac"));
    c.env("KARAC_AUTO_PAR", "0");
    c
}

#[test]
fn map_chains_past_64_levels_build_to_the_interpreters_answer() {
    let d = std::env::temp_dir().join(format!("karac-map-chain-layout-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    for n in [62, 63, 100] {
        let file = d.join(format!("m{n}.kara"));
        std::fs::write(&file, chain(n)).unwrap();
        let file = file.to_str().unwrap();
        let want = format!("{}\n", 3 + n / 2);
        let interp = karac().args(["__mir-run", file]).output().unwrap();
        assert_eq!(
            String::from_utf8_lossy(&interp.stdout),
            want,
            "{}",
            String::from_utf8_lossy(&interp.stderr)
        );
        let exe = d.join(format!("m{n}"));
        let ll = d.join(format!("m{n}.ll"));
        let built = karac()
            .env("KARAC_MIR_LL", &ll)
            .args(["build", file, "-o", exe.to_str().unwrap()])
            .output()
            .unwrap();
        let why = String::from_utf8_lossy(&built.stderr).to_string();
        if common::link_or_skip(if built.status.success() {
            Ok(())
        } else {
            Err(why)
        })
        .is_none()
        {
            return;
        }
        let ir = std::fs::read_to_string(&ll).unwrap();
        assert!(
            ir.lines()
                .any(|l| l.starts_with("define") && l.contains("IterMap")),
            "{n} maps: the adapter chain did not reach codegen"
        );
        let ran = Command::new(&exe).output().unwrap();
        assert!(ran.status.success(), "{n} maps: {:?}", ran.status);
        assert_eq!(String::from_utf8_lossy(&ran.stdout), want, "{n} maps");
    }
    let _ = std::fs::remove_dir_all(&d);
}
