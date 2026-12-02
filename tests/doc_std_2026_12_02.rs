//! `karac doc --std` renders the standard library's pages, each saying how
//! a program brings its item in (B-2026-12-02-213): a library module's item
//! shows its `import` line, a prelude item says it needs none. Every import
//! line a page shows checks, the relative links all land on a page, and the
//! search index files `Duration` under `std.time` before the wasm target's
//! `std.web.time`.

use std::path::{Path, PathBuf};
use std::process::Command;

fn karac() -> Command {
    Command::new(env!("CARGO_BIN_EXE_karac"))
}

fn render(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("karac-doc-std-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let out = karac()
        .args(["doc", "--std", "--out"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "karac doc --std failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    dir
}

fn pages(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            pages(&p, out);
        } else if p.extension().is_some_and(|x| x == "html") {
            out.push(p);
        }
    }
}

fn read(dir: &Path, rel: &str) -> String {
    std::fs::read_to_string(dir.join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"))
}

#[test]
fn std_pages_say_how_a_program_brings_each_item_in() {
    let dir = render("use");
    let mutex = read(&dir, "std/sync/Mutex.html");
    assert!(
        mutex.contains("Import: <code>import std.sync.{Mutex};</code>"),
        "{mutex}"
    );
    let duration = read(&dir, "std/time/Duration.html");
    assert!(duration.contains("<code>import std.time.{Duration};</code>"));
    let web = read(&dir, "std/web/time/Duration.html");
    assert!(web.contains("<code>import std.web.time.{Duration};</code>"));
    let vec = read(&dir, "prelude/Vec.html");
    assert!(
        vec.contains(
            "In the prelude: a program uses <code>Vec</code> with no <code>import</code>."
        ),
        "{vec}"
    );
    assert!(read(&dir, "std/regex/Regex.html").contains("import std.regex.{Regex};"));
    assert!(read(&dir, "builtins/panic.html").contains("In the prelude"));

    // Every page says one or the other, and every import line checks.
    let mut all = Vec::new();
    pages(&dir, &mut all);
    let mut lines = std::collections::BTreeSet::new();
    let mut items = 0;
    for p in &all {
        if p.file_name().is_some_and(|n| n == "index.html") {
            continue;
        }
        items += 1;
        let text = std::fs::read_to_string(p).unwrap();
        let note = text
            .split("<p class=\"use\">")
            .nth(1)
            .unwrap_or_else(|| panic!("{} has no import line or prelude note", p.display()));
        if let Some(rest) = note.strip_prefix("Import: <code>") {
            lines.insert(rest.split("</code>").next().unwrap().to_string());
        }
    }
    assert!(items > 200, "only {items} item pages");
    assert!(lines.len() > 100, "only {} import lines", lines.len());
    let probe = dir.join("probe");
    std::fs::create_dir_all(&probe).unwrap();
    for line in &lines {
        let src = probe.join("main.kara");
        std::fs::write(&src, format!("{line}\nfn main() {{}}\n")).unwrap();
        let out = karac().arg("check").arg(&src).output().unwrap();
        assert!(
            out.status.success(),
            "`{line}` does not check: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn std_links_resolve_and_search_names_the_module() {
    let dir = render("links");
    let mut all = Vec::new();
    pages(&dir, &mut all);
    let mut links = 0;
    for p in &all {
        let text = std::fs::read_to_string(p).unwrap();
        for href in text.split("href=\"").skip(1) {
            let href = href.split(['"', '#']).next().unwrap();
            if href.is_empty() || href.starts_with("http") {
                continue;
            }
            links += 1;
            let target = p.parent().unwrap().join(href);
            assert!(target.exists(), "{}: broken link {href}", p.display());
        }
    }
    assert!(links > 1000, "only {links} links");
    let index = read(&dir, "search-index.json");
    let time = index
        .find("{\"name\":\"Duration\",\"kind\":\"struct\",\"module\":\"std.time\"")
        .expect("Duration under std.time");
    let web = index
        .find("{\"name\":\"Duration\",\"kind\":\"struct\",\"module\":\"std.web.time\"")
        .expect("Duration under std.web.time");
    assert!(time < web, "std.time's Duration is listed first");
    assert!(index.contains("{\"name\":\"Mutex\",\"kind\":\"struct\",\"module\":\"std.sync\""));
    let _ = std::fs::remove_dir_all(&dir);
}
