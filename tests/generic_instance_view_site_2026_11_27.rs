//! B-2026-11-27-52 — an instance whose generic body stores a view where a
//! view may not go (core semantics §5.7, §5.8) is refused at the
//! instantiation site, the call that makes the instance, with a help line at
//! the generic body's line. Before, E0509 named only the body's line, which
//! tells the reader nothing about which call made the offending instance.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn karac(cwd: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_karac"))
        .current_dir(cwd)
        .args(args)
        .output()
        .unwrap()
}

fn text(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).to_string() + &String::from_utf8_lossy(&o.stderr)
}

fn dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("karac-gview-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

const SLOT: &str = "shared struct Slot[T] { mut items: Vec[T] }\nfn put[T](s: Slot[T], x: own T) { s.items.push(x); }\n";

#[test]
fn a_generic_instance_storing_a_view_is_reported_at_the_call_that_makes_it() {
    let d = dir("single");
    let src = format!(
        "{SLOT}fn main() {{\n    let text = \"abc\".to_string();\n    let s: Slot[Str] = Slot {{ items: Vec.new() }};\n    let t = text.as_str();\n    put(s, t);\n    println(f\"{{s.items.len()}}\");\n}}\n"
    );
    std::fs::write(d.join("main.kara"), src).unwrap();
    let o = karac(&d, &["check", "main.kara"]);
    let out = text(&o);
    assert!(!o.status.success(), "{out}");
    assert!(
        out.contains("main.kara:7:5: the instance put[str] stores a view"),
        "{out}"
    );
    assert!(
        out.contains("help: the instance `put[str]` comes from this call; its generic body stores the view at line 2:35"),
        "{out}"
    );
    assert_eq!(out.matches("error[E0509]").count(), 1, "{out}");
}

#[test]
fn a_generic_instance_reached_through_another_generic_is_reported_at_the_outer_call() {
    let d = dir("chain");
    let src = format!(
        "{SLOT}fn wrap[T](s: Slot[T], x: own T) {{ put(s, x); }}\nfn main() {{\n    let text = \"abc\".to_string();\n    let s: Slot[Str] = Slot {{ items: Vec.new() }};\n    let t = text.as_str();\n    wrap(s, t);\n    let n: Slot[i64] = Slot {{ items: Vec.new() }};\n    put(n, 3);\n    println(f\"{{s.items.len()}}\");\n}}\n"
    );
    std::fs::write(d.join("main.kara"), src).unwrap();
    let o = karac(&d, &["check", "main.kara"]);
    let out = text(&o);
    assert!(!o.status.success(), "{out}");
    // `wrap(s, t)` on line 8 makes the instance; `put(n, 3)` stores an i64, no view.
    assert!(
        out.contains("main.kara:8:5: the instance put[str] stores a view"),
        "{out}"
    );
    assert!(!out.contains("main.kara:10:"), "{out}");
    assert_eq!(out.matches("error[E0509]").count(), 1, "{out}");
}

#[test]
fn a_generic_instance_made_in_another_module_names_both_files() {
    let d = dir("pkg");
    std::fs::write(
        d.join("kara.toml"),
        "[package]\nname = \"gview\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::create_dir_all(d.join("src")).unwrap();
    std::fs::write(
        d.join("src/slot.kara"),
        "pub shared struct Slot[T] { pub mut items: Vec[T] }\npub fn put[T](s: Slot[T], x: own T) { s.items.push(x); }\n",
    )
    .unwrap();
    std::fs::write(
        d.join("src/main.kara"),
        "import slot.{Slot, put};\nfn main() {\n    let text = \"abc\".to_string();\n    let s: Slot[Str] = Slot { items: Vec.new() };\n    let t = text.as_str();\n    put(s, t);\n    println(f\"{s.items.len()}\");\n}\n",
    )
    .unwrap();
    let o = karac(&d, &["check"]);
    let out = text(&o);
    assert!(!o.status.success(), "{out}");
    assert!(
        out.contains("src/main.kara:6:5: the instance put[str] stores a view"),
        "{out}"
    );
    assert!(
        out.contains("its generic body stores the view at src/slot.kara:2:39"),
        "{out}"
    );
}

#[test]
fn the_instantiation_help_rides_the_json_hints() {
    let d = dir("json");
    let src = format!(
        "{SLOT}fn main() {{\n    let text = \"abc\".to_string();\n    let s: Slot[Str] = Slot {{ items: Vec.new() }};\n    let t = text.as_str();\n    put(s, t);\n}}\n"
    );
    std::fs::write(d.join("main.kara"), src).unwrap();
    let o = karac(&d, &["check", "--output=json", "main.kara"]);
    let out = text(&o);
    assert!(out.contains("\"E0509\""), "{out}");
    assert!(
        out.contains("comes from this call; its generic body stores the view at line 2:35"),
        "{out}"
    );
}
