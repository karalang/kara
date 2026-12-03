//! `Json.deserialize` and nesting (json.md: `parse` refuses nesting deeper
//! than 127, and `Json.deserialize` reports text that is not JSON as `parse`
//! reports it). The typed reader had no limit: a value under a key the type
//! does not have was skipped by a recursive walk, which overflowed the stack
//! a million levels down (the interpreter's, and the compiled program's
//! twenty million down), and text nested 130 deep under such a key, or in
//! a recursive type, was accepted though `parse` refuses it
//! (conformance/json_model.py, B-2026-12-03-54).

use std::process::Command;

fn mir_run(name: &str, src: &str) -> (bool, String) {
    let dir = std::env::temp_dir().join(format!("karac-json-depth-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("main.kara");
    std::fs::write(&path, src).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .arg("__mir-run")
        .arg(&path)
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr),
    )
}

/// A struct read from `{"z":` + `n` arrays + `,"a":1}`, for each `n`.
fn skipped_key(ns: &[i64]) -> String {
    let ns: Vec<String> = ns.iter().map(|n| n.to_string()).collect();
    format!(
        "import std.json.{{Json}};
#[derive(Serialize, Deserialize)]
struct A {{ a: i64 }}
fn main() {{
    for n in [{}] {{
        let mut s = \"{{\\\"z\\\":\".to_string();
        let mut i = 0;
        while i < n {{ s.push('['); i += 1; }}
        i = 0;
        while i < n {{ s.push(']'); i += 1; }}
        s.push_str(\",\\\"a\\\":1}}\");
        let r: Result[A, DeserializeError] = Json.deserialize(s);
        match r {{ Ok(v) => println(f\"{{n}} ok {{v.a}}\"), Err(e) => println(f\"{{n}} {{e}}\") }}
    }}
}}
",
        ns.join(", ")
    )
}

#[test]
fn a_value_under_an_unknown_key_is_read_to_127_levels_as_parse_reads_it() {
    let (ok, out) = mir_run("skip", &skipped_key(&[1, 126, 127, 130]));
    assert!(ok, "{out}");
    // The object is the first level; the 127th array opens the 128th, at
    // column 5 + 127.
    assert_eq!(
        out,
        "1 ok 1\n126 ok 1\n\
         127 recursion limit exceeded at line 1 column 132\n\
         130 recursion limit exceeded at line 1 column 132\n"
    );
}

#[test]
fn a_million_levels_under_an_unknown_key_is_refused_not_a_stack_overflow() {
    let (ok, out) = mir_run("skip-deep", &skipped_key(&[1_000_000]));
    assert!(ok, "{out}");
    assert_eq!(
        out,
        "1000000 recursion limit exceeded at line 1 column 132\n"
    );
}

#[test]
fn a_recursive_type_is_read_to_127_levels() {
    let src = "import std.json.{Json};
#[derive(Serialize, Deserialize)]
enum Tree { Leaf, Node(Vec[Tree]) }
fn depth(t: Tree) -> i64 {
    match t {
        Tree.Leaf => 0,
        Tree.Node(v) => {
            let mut m = 0;
            for c in v.iter() { let d = depth(c); if d > m { m = d; } }
            m + 1
        }
    }
}
fn main() {
    for n in [63, 64, 100000] {
        let mut s = String.new();
        let mut i = 0;
        while i < n { s.push_str(\"{\\\"Node\\\":[\"); i += 1; }
        s.push_str(\"\\\"Leaf\\\"\");
        i = 0;
        while i < n { s.push_str(\"]}\"); i += 1; }
        let r: Result[Tree, DeserializeError] = Json.deserialize(s);
        match r { Ok(t) => println(f\"{n} ok {depth(t)}\"), Err(e) => println(f\"{n} {e}\") }
    }
}
";
    let (ok, out) = mir_run("tree", src);
    assert!(ok, "{out}");
    // Each level is a variant object and an array: 63 levels are 126
    // containers, and the 64th level's array is the 128th.
    assert_eq!(
        out,
        "63 ok 63\n\
         64 recursion limit exceeded at line 1 column 576\n\
         100000 recursion limit exceeded at line 1 column 576\n"
    );
}
