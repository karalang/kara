//! B-2026-12-02-228: a non-`mut` field of a `shared struct` written by a
//! compound assignment (`n.count += 1`) or by a method that writes its
//! receiver (`n.children.push(1)`) checked clean, though design.md § Shared
//! types fixes such a field at construction ("Assigning a non-`mut` field is
//! an error"; "A method changes the object through its `mut` fields"). The
//! field gate saw a plain assignment and a `mut` argument only. Found writing
//! kata 1993's shared arm.

use std::process::{Command, Stdio};

fn karac(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("karac")
}

fn text(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned() + &String::from_utf8_lossy(&out.stdout)
}

fn with_file<R>(tag: &str, src: &str, f: impl FnOnce(&str) -> R) -> R {
    let path = std::env::temp_dir().join(format!("karac-k228-{tag}-{}.kara", std::process::id()));
    std::fs::write(&path, src).unwrap();
    let r = f(path.to_str().unwrap());
    let _ = std::fs::remove_file(&path);
    r
}

const NODE: &str = "struct Inner {
    count: i64,
}

shared struct Node {
    count: i64,
    children: Vec[i64],
    inner: Inner,
    mut ok: i64,
    mut list: Vec[i64],
}

shared struct Holder {
    node: Node,
}
";

#[test]
fn compound_assignment_and_receiver_writes_into_fixed_shared_fields_are_refused() {
    let src = format!(
        "{NODE}
impl Node {{
    fn bump(self) {{
        self.count += 1;
    }}
}}

fn main() {{
    let n = Node {{ count: 0, children: Vec.new(), inner: Inner {{ count: 0 }}, ok: 0, list: Vec.new() }};
    n.count += 1;
    n.children.push(1);
    n.inner.count += 2;
    n.bump();
}}
"
    );
    let out = with_file("refused", &src, |f| karac(&["check", f]));
    let t = text(&out);
    assert!(!out.status.success(), "{t}");
    for (line, field) in [
        (19, "count"),
        (25, "count"),
        (26, "children"),
        (27, "inner"),
    ] {
        assert!(
            t.contains(&format!(".kara:{line}:")),
            "no error at line {line}: {t}"
        );
        assert!(
            t.contains(&format!(
                "shared struct field 'Node.{field}' is not declared mut"
            )),
            "{t}"
        );
    }
    assert_eq!(t.matches("error[E0269]").count(), 4, "{t}");
}

#[test]
fn writes_into_mut_fields_and_through_a_field_holding_a_handle_still_check() {
    let src = format!(
        "{NODE}
fn main() {{
    let n = Node {{ count: 0, children: Vec.new(), inner: Inner {{ count: 0 }}, ok: 0, list: Vec.new() }};
    n.ok += 1;
    n.list.push(2);
    let h = Holder {{ node: n }};
    h.node.ok += 1;
    h.node.list.push(4);
    println(f\"{{h.node.ok}} {{h.node.list.len()}} {{n.children.len()}}\");
}}
"
    );
    let (check, run) = with_file("accepted", &src, |f| {
        (karac(&["check", f]), karac(&["__mir-run", f]))
    });
    assert!(check.status.success(), "{}", text(&check));
    assert_eq!(
        String::from_utf8_lossy(&run.stdout),
        "2 2 0\n",
        "{}",
        text(&run)
    );
}

#[test]
fn karac_fix_declares_each_written_field_mut_once() {
    let src = format!(
        "{NODE}
fn main() {{
    let n = Node {{ count: 0, children: Vec.new(), inner: Inner {{ count: 0 }}, ok: 0, list: Vec.new() }};
    n.count += 1;
    n.count += 1;
    n.children.push(1);
    println(f\"{{n.count}} {{n.children.len()}}\");
}}
"
    );
    with_file("fix", &src, |f| {
        let fix = karac(&["fix", f]);
        assert!(fix.status.success(), "{}", text(&fix));
        let fixed = std::fs::read_to_string(f).unwrap();
        assert!(fixed.contains("    mut count: i64,\n"), "{fixed}");
        assert!(fixed.contains("    mut children: Vec[i64],\n"), "{fixed}");
        assert!(!fixed.contains("mut mut"), "{fixed}");
        assert!(fixed.contains("    inner: Inner,\n"), "{fixed}");
        let check = karac(&["check", f]);
        assert!(check.status.success(), "{}", text(&check));
        let run = karac(&["__mir-run", f]);
        assert_eq!(
            String::from_utf8_lossy(&run.stdout),
            "2 1\n",
            "{}",
            text(&run)
        );
    });
}
