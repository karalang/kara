//! `karac doc --std` gives the built-in types (`String`, `Str`, `Array`,
//! `Slice`) a page each, with a row per method (B-2026-12-02-229). Every
//! method a page lists is one the typechecker answers on that type: a call
//! of it is never refused as "no method".

use std::process::Command;

fn karac() -> Command {
    Command::new(env!("CARGO_BIN_EXE_karac"))
}

fn methods_on(page: &str) -> Vec<String> {
    page.split("<tr>")
        .skip(1)
        .filter_map(|row| {
            let cell = row.split("<td><code>").nth(1)?;
            Some(cell.split("</code>").next()?.to_string())
        })
        .filter(|m| m.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
        .collect()
}

#[test]
fn every_listed_builtin_method_exists_on_its_type() {
    let dir = std::env::temp_dir().join(format!("karac-doc-builtin-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let out = karac()
        .args(["doc", "--std", "--out"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let probe = dir.join("probe.kara");
    let receivers = [
        ("String", "let mut r = \"ab\".to_string();"),
        ("Str", "let r: Str = \"ab\";"),
        ("Array", "let mut r: Array[i64, 3] = [3, 1, 2];"),
        (
            "Slice",
            "let mut v = [3, 1, 2]; let r: mut Slice[i64] = mut v[0..3];",
        ),
    ];
    for (ty, init) in receivers {
        let page = std::fs::read_to_string(dir.join(format!("prelude/{ty}.html")))
            .unwrap_or_else(|e| panic!("{ty}: {e}"));
        assert!(page.contains("In the prelude"), "{ty}");
        let methods = methods_on(&page);
        assert!(methods.len() > 15, "{ty}: only {methods:?}");
        for m in methods {
            std::fs::write(&probe, format!("fn main() {{ {init} let _ = r.{m}(); }}\n")).unwrap();
            let out = karac().arg("check").arg(&probe).output().unwrap();
            let text = String::from_utf8_lossy(&out.stderr).into_owned()
                + &String::from_utf8_lossy(&out.stdout);
            assert!(
                !text.contains("no method") && !text.contains("is not callable on"),
                "{ty}'s page lists `{m}`, which the typechecker does not know: {text}"
            );
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}
