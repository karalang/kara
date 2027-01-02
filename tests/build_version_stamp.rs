//! The build script must cache warm builds and re-stamp when Git HEAD moves,
//! including in linked worktrees and when a branch's ref is packed.
//!
//! Use a dependency-free miniature crate with the real build.rs so the
//! test exercises Cargo's fingerprinting without rebuilding the compiler.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        loop {
            let path = std::env::temp_dir().join(format!(
                "karac-build-stamp-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("create {}: {e}", path.display()),
            }
        }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run(cmd: &mut Command) -> String {
    let out = cmd.output().unwrap_or_else(|e| panic!("{cmd:?}: {e}"));
    assert!(
        out.status.success(),
        "{cmd:?}: {}\n{}\n{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn git(root: &Path, args: &[&str]) -> String {
    run(Command::new("git")
        .current_dir(root)
        .args([
            "-c",
            "user.name=Kara Test",
            "-c",
            "user.email=kara-test@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.autocrlf=false",
        ])
        .args(args))
}

fn crate_files(root: &Path) {
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"stamp_probe\"\nversion = \"0.0.1\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(root.join("build.rs"), include_str!("../build.rs")).unwrap();
    fs::write(
        root.join("src/main.rs"),
        "fn main() { println!(\"{}\", env!(\"KARAC_VERSION_SUFFIX\")); }\n",
    )
    .unwrap();
}

fn commit(root: &Path) {
    git(root, &["commit", "--allow-empty", "-m", "advance stamp"]);
}

fn build(root: &Path, release: bool) -> (bool, String) {
    let mut cargo = Command::new(env!("CARGO"));
    cargo
        .current_dir(root)
        .args(["build", "--offline", "--message-format=json"])
        .env("CARGO_TARGET_DIR", root.join("target"))
        .env_remove("KARAC_RELEASE_TAG");
    if release {
        cargo.env("KARAC_RELEASE_TAG", "v0.0.1");
    }
    let out = run(&mut cargo);
    let artifact = out
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find(|v| {
            v["reason"] == "compiler-artifact"
                && v["target"]["name"] == "stamp_probe"
                && v["executable"].is_string()
        })
        .unwrap_or_else(|| panic!("no executable in {out}"));
    let stamp = run(&mut Command::new(artifact["executable"].as_str().unwrap()));
    (
        artifact["fresh"].as_bool().unwrap(),
        stamp.trim().to_owned(),
    )
}

fn expected(root: &Path, release: bool) -> String {
    let sha = git(root, &["rev-parse", "--short=9", "HEAD"]);
    let sha = sha.trim();
    let shallow = git(root, &["rev-parse", "--is-shallow-repository"]);
    if shallow.trim() == "true" {
        format!("-dev.shallow+g{sha}")
    } else if release {
        format!("+g{sha}")
    } else {
        let count = git(root, &["rev-list", "--count", "HEAD"]);
        format!("-dev.{}+g{sha}", count.trim())
    }
}

fn check(root: &Path, fresh: bool, release: bool) {
    assert_eq!(
        build(root, release),
        (fresh, expected(root, release)),
        "{}",
        root.display()
    );
}

#[test]
fn version_stamp_tracks_real_git_paths_without_rebuilding_warm_worktrees() {
    let scratch = Scratch::new();
    let ordinary = scratch.0.join("ordinary");
    crate_files(&ordinary);
    git(&ordinary, &["init", "-b", "main"]);
    git(&ordinary, &["add", "Cargo.toml", "build.rs", "src"]);
    commit(&ordinary);
    check(&ordinary, false, false);
    check(&ordinary, true, false);
    commit(&ordinary);
    check(&ordinary, false, false);
    check(&ordinary, true, false);
    check(&ordinary, false, true);
    check(&ordinary, true, true);
    check(&ordinary, false, false);

    // Force a version stamp on a tracked dirty source, then undo that
    // edit and verify the clean stamp. This does not change the existing
    // policy of refreshing the stamp on a build-script rerun.
    let source = ordinary.join("src/main.rs");
    let contents = fs::read_to_string(&source).unwrap();
    fs::write(&source, format!("{contents}\n// dirty\n")).unwrap();
    assert_eq!(
        build(&ordinary, true),
        (false, format!("{}.dirty", expected(&ordinary, true)))
    );
    git(&ordinary, &["restore", "src/main.rs"]);
    check(&ordinary, false, false);
    check(&ordinary, true, false);

    let linked = scratch.0.join("linked");
    git(
        &ordinary,
        &["worktree", "add", "-b", "linked", linked.to_str().unwrap()],
    );
    assert!(linked.join(".git").is_file());
    check(&linked, false, false);
    check(&linked, true, false);
    commit(&linked);
    check(&linked, false, false);
    check(&linked, true, false);

    // The loose branch file disappears, then the next commit creates it.
    git(&ordinary, &["pack-refs", "--all"]);
    check(&linked, false, false);
    check(&linked, true, false);
    commit(&linked);
    check(&linked, false, false);
    check(&linked, true, false);

    git(&linked, &["switch", "--detach", "HEAD~1"]);
    check(&linked, false, false);
    check(&linked, true, false);

    // The shallow marker belongs to the shared Git directory, not the
    // linked checkout's .git file. Even a release-tag build must say so.
    let shallow = scratch.0.join("shallow");
    git(
        &scratch.0,
        &[
            "clone",
            "--depth",
            "1",
            "--no-local",
            ordinary.to_str().unwrap(),
            shallow.to_str().unwrap(),
        ],
    );
    let shallow_linked = scratch.0.join("shallow-linked");
    git(
        &shallow,
        &[
            "worktree",
            "add",
            "-b",
            "shallow-linked",
            shallow_linked.to_str().unwrap(),
        ],
    );
    check(&shallow_linked, false, true);
    check(&shallow_linked, true, true);
    git(&shallow, &["fetch", "--unshallow"]);
    check(&shallow_linked, false, true);
    check(&shallow_linked, true, true);

    let tarball = scratch.0.join("tarball");
    crate_files(&tarball);
    assert_eq!(build(&tarball, false), (false, "-dev.unknown".into()));
    assert_eq!(build(&tarball, false), (true, "-dev.unknown".into()));
}
