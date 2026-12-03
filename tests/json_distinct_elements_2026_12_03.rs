//! A `#[derive(Serialize, Deserialize)] distinct type` inside a library
//! container. `Json.serialize(v)` with `v: Vec[Id]` was refused by the
//! bound check after the derives expand (`Vec[Id]` does not implement
//! `Serialize`), though `karac check` took it and `Id` alone was taken: the
//! impl-bound gate counted a struct's or enum's derive as the impl to come,
//! and not a distinct type's (conformance/json_model.py, B-2026-12-03-55).

use std::process::Command;

fn mir_run(name: &str, src: &str) -> (bool, String) {
    let dir =
        std::env::temp_dir().join(format!("karac-json-distinct-{name}-{}", std::process::id()));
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

#[test]
fn a_derived_distinct_type_in_a_container_serializes_and_reads_back() {
    let src = "import std.json.{Json};
#[derive(Serialize, Deserialize)]
distinct type Id = i64;
fn main() {
    let v: Vec[Id] = [Id(1), Id(2)];
    let t = Json.serialize(v);
    println(t);
    let r: Result[Vec[Id], DeserializeError] = Json.deserialize(t);
    match r { Ok(w) => println(f\"{w.len()}\"), Err(e) => println(f\"{e}\") }
    let a: Result[Array[Map[String, Id], 2], DeserializeError] = Json.deserialize(\"[{\\\"k\\\":3},{}]\");
    match a { Ok(w) => println(Json.serialize(w)), Err(e) => println(f\"{e}\") }
    let o: Result[Option[Id], DeserializeError] = Json.deserialize(\"null\");
    match o { Ok(w) => println(Json.serialize(w)), Err(e) => println(f\"{e}\") }
}
";
    let (ok, out) = mir_run("vec", src);
    assert!(ok, "{out}");
    assert_eq!(out, "[1,2]\n2\n[{\"k\":3},{}]\nnull\n");
}

#[test]
fn an_underived_distinct_type_in_a_container_is_still_refused() {
    let src = "import std.json.{Json};
distinct type Id = i64;
fn main() {
    let v: Vec[Id] = [Id(1)];
    println(Json.serialize(v));
}
";
    let (ok, out) = mir_run("underived", src);
    assert!(!ok, "{out}");
    assert!(
        out.contains("`Vec[Id]` does not implement `Serialize`"),
        "{out}"
    );
}
