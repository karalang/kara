//! Diagnostics: prelude types share the Primitive symbol kind, and the
//! undefined-type suggestion filter dropped every Primitive candidate
//! for a capitalised name (the B-2026-11-16-191 guard against
//! `Pool[Conn]` becoming `bool[Conn]`). That also dropped `String`,
//! `Vec` and friends, so `Stirng`/`Vek` got no did-you-mean. Capitalised
//! Primitive candidates are prelude types/traits and stay; lowercase
//! primitives keep the guard.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn karac(dir: &Path, args: &[&str]) -> (bool, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()
        .expect("karac");
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

struct Mended {
    diags: Vec<serde_json::Value>,
    text: String,
    clean: bool,
    after: String,
    out: String,
}

fn mend(name: &str, src: &str) -> Mended {
    let dir: PathBuf =
        std::env::temp_dir().join(format!("karac-prelude-typo-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("cell.kara");
    std::fs::write(&file, src).unwrap();
    let (_, first, _) = karac(&dir, &["check", "--output=json", "cell.kara"]);
    let json: serde_json::Value = serde_json::from_str(&first).expect("one JSON document");
    let diags = json["diagnostics"].as_array().unwrap().clone();
    karac(&dir, &["fix", "cell.kara"]);
    let text = std::fs::read_to_string(&file).unwrap();
    let (_, after, after_err) = karac(&dir, &["check", "--output=json", "cell.kara"]);
    let clean = serde_json::from_str::<serde_json::Value>(&after)
        .ok()
        .and_then(|j| j["diagnostics"].as_array().map(|d| d.is_empty()))
        .unwrap_or(false);
    let (_, out, _) = karac(&dir, &["__mir-run", "cell.kara"]);
    let _ = std::fs::remove_dir_all(&dir);
    Mended {
        diags,
        text,
        clean,
        after: format!("{after}{after_err}"),
        out,
    }
}

#[test]
fn a_mistyped_string_is_renamed() {
    let m = mend(
        "string",
        "fn main() { let s: Stirng = \"x\"; println(s); }\n",
    );
    assert_eq!(m.diags.len(), 1, "diags: {:?}", m.diags);
    assert_eq!(m.text, "fn main() { let s: String = \"x\"; println(s); }\n");
    assert!(m.clean, "after: {}", m.after);
    assert_eq!(m.out, "x\n");
}

#[test]
fn a_mistyped_vec_is_renamed() {
    let m = mend(
        "vec",
        "fn main() { let v: Vek[i64] = Vec.new(); println(1); }\n",
    );
    assert_eq!(m.diags.len(), 1, "diags: {:?}", m.diags);
    assert_eq!(
        m.text,
        "fn main() { let v: Vec[i64] = Vec.new(); println(1); }\n"
    );
    assert!(m.clean, "after: {}", m.after);
    assert_eq!(m.out, "1\n");
}

#[test]
fn a_capitalised_name_is_not_renamed_to_a_lowercase_primitive() {
    // B-2026-11-16-191 guard: `Conn` must not become `bool`.
    let src =
        "struct Pool[T] { x: T }\nfn main() { let p: Pool[Conn] = Pool { x: 1 }; println(1); }\n";
    let m = mend("guard", src);
    assert!(
        m.diags.iter().all(|d| !d["message"]
            .as_str()
            .unwrap_or_default()
            .contains("did you mean 'bool'")),
        "diags: {:?}",
        m.diags
    );
    assert_eq!(m.text, src);
}
