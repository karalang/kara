//! B-2026-12-04-70: stdin readers and stream flush as function values.
use std::process::{Command, Stdio};
fn karac(args: &[&str], input: &str) -> std::process::Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("karac");
    use std::io::Write;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}
#[test]
fn stdin_and_flush_are_values() {
    let dir = std::env::temp_dir().join(format!("karac-s70-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("main.kara");
    std::fs::write(&path, "struct Stdout { n: i64 }\nfn main() {\n let f = stdin.read_line;\n let g = stdout.flush;\n let s = Stdout { n: 4 };\n print(f\"{s.n} {f().unwrap()}\");\n g();\n}\n").unwrap();
    let out = karac(&["run", path.to_str().unwrap()], "hello\n");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "4 hello\n");
    // Provider override: flush value routes to the fake.
    std::fs::write(&path, "import std.io.{StdoutProvider};\nstruct Fake { n: i64 }\nimpl StdoutProvider for Fake {\n fn write(mut ref self, s: Str) { eprint(f\"[{s}]\"); }\n fn flush(mut ref self) { eprintln(\"FLUSHED\"); }\n}\nfn main() { let g = stdout.flush; with_provider[Stdout](Fake { n: 0 }, || { print(\"hi\"); g(); }); }\n").unwrap();
    let out = karac(&["run", path.to_str().unwrap()], "");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stderr), "[hi]FLUSHED\n");
    let _ = std::fs::remove_dir_all(&dir);
}
