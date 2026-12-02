//! B-2026-11-27-99: `File.metadata()` answers for the open handle, as
//! `fs.metadata(path)` does for a path (docs/library/io.md § Files): the
//! same fields with the same meaning, read by fstat, so a file renamed or
//! removed since it was opened still answers. A file a `FileSystem`
//! provider opened has none: `Unsupported` while the provider runs, like
//! `seek` and `set_len`, and `ProviderUnavailable` after. Both backends
//! print the same, byte for byte.
#![cfg(feature = "llvm")]

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;

/// A scratch directory removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Scratch {
        let dir =
            std::env::temp_dir().join(format!("karac-file-metadata-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        Scratch(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Runs `src` (with `DIR` the scratch directory) on the interpreter and,
/// when the runtime archive links, built; each run starts from an empty
/// directory. Returns both stdouts.
fn interp_and_build(dir: &Path, src: &str) -> (String, Option<String>) {
    let file = dir.join("main.kara");
    let work = dir.join("work");
    let src = src.replace("DIR", &work.to_string_lossy());
    std::fs::write(&file, src).unwrap();
    let fresh = || {
        let _ = std::fs::remove_dir_all(&work);
        std::fs::create_dir_all(&work).unwrap();
    };
    let karac = env!("CARGO_BIN_EXE_karac");
    fresh();
    let interp = Command::new(karac)
        .args(["__mir-run", file.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        interp.status.success(),
        "interpreter: {}",
        String::from_utf8_lossy(&interp.stderr)
    );
    let interp = String::from_utf8(interp.stdout).unwrap();
    let exe = dir.join("main");
    let built = Command::new(karac)
        .args([
            "build",
            "--mir",
            file.to_str().unwrap(),
            "-o",
            exe.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    let linked = common::link_or_skip(if built.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&built.stderr).to_string())
    });
    if linked.is_none() {
        return (interp, None);
    }
    fresh();
    let run = Command::new(&exe).output().unwrap();
    assert!(
        run.status.success(),
        "binary: {}",
        String::from_utf8_lossy(&run.stderr)
    );
    (interp, Some(String::from_utf8(run.stdout).unwrap()))
}

/// A log sized through the handle that holds it: its length as it grows
/// and is cut, every field against `fs.metadata`'s for the same file, and
/// the answer after the path is renamed and then removed.
const OPEN_FILE: &str = r#"import std.io.{File};
fn show(e: IoError) -> String {
    match e {
        IoError.NotFound => "not found",
        IoError.Unsupported => "unsupported",
        _ => "else",
    }
}
fn size(f: ref File) -> String {
    match f.metadata() {
        Ok(m) => f"{m.len}",
        Err(e) => show(e),
    }
}
fn main() {
    let f = File.create("DIR/wal.log").unwrap();
    println(f"empty {size(f)}");
    let _ = f.write("hello".bytes());
    println(f"wrote {size(f)}");
    let m = f.metadata().unwrap();
    let p = fs.metadata("DIR/wal.log").unwrap();
    println(f"file {m.is_file} dir {m.is_dir} link {m.is_symlink}");
    println(f"same mode {m.mode == p.mode} same time {m.modified_ms == p.modified_ms} same len {m.len == p.len}");
    let _ = f.set_len(9);
    println(f"extended {size(f)}");
    let _ = fs.symlink("DIR/wal.log", "DIR/link.log");
    let l = File.open("DIR/link.log").unwrap();
    let lm = l.metadata().unwrap();
    println(f"through a link: len {lm.len} link {lm.is_symlink} file {lm.is_file}");
    let _ = fs.rename("DIR/wal.log", "DIR/wal.old");
    match fs.metadata("DIR/wal.log") { Ok(_) => println("path still there?"), Err(e) => println(f"path {show(e)}") }
    println(f"renamed {size(f)}");
    let _ = fs.remove_file("DIR/wal.old");
    let _ = f.set_len(3);
    println(f"removed {size(f)}");
}
"#;

#[test]
fn file_metadata_answers_for_the_open_handle_on_both_backends() {
    let dir = Scratch::new("open");
    let (interp, built) = interp_and_build(dir.path(), OPEN_FILE);
    assert_eq!(
        interp,
        "empty 0\nwrote 5\nfile true dir false link false\n\
         same mode true same time true same len true\nextended 9\n\
         through a link: len 9 link false file true\npath not found\n\
         renamed 9\nremoved 3\n"
    );
    if let Some(built) = built {
        assert_eq!(built, interp);
    }
}

/// A file a fake opened: `metadata` is `Unsupported` while the override
/// runs and `ProviderUnavailable` once it has returned.
const PROVIDED: &str = r#"
import std.io.{File, FileSystemProvider, OpenOptions};
struct MemFs { opened: i64 }

impl FileSystemProvider for MemFs {
    fn open(mut ref self, path: Str, opts: ref OpenOptions) -> Result[i64, IoError] {
        self.opened = self.opened + 1;
        Ok(self.opened)
    }

    fn read_handle(mut ref self, h: i64, buf: mut Slice[u8]) -> Result[i64, IoError] {
        Ok(0)
    }

    fn write_handle(mut ref self, h: i64, buf: Slice[u8]) -> Result[i64, IoError] {
        Ok(buf.len())
    }

    fn close(mut ref self, h: i64) {}
}

fn main() {
    let mut kept: Vec[File] = Vec.new();
    let _ = with_provider[FileSystem](MemFs { opened: 0 }, || {
        let f = File.create("notes.txt")?;
        match f.metadata() {
            Ok(m) => println(f"inside len {m.len}"),
            Err(e) => println(f"inside {e}"),
        }
        kept.push(f);
        Ok(0)
    });
    match kept.pop() {
        Some(f) => match f.metadata() {
            Ok(m) => println(f"after len {m.len}"),
            Err(e) => println(f"after {e}"),
        },
        None => println("none"),
    }
}
"#;

#[test]
fn file_metadata_of_a_providers_file_is_unsupported_on_both_backends() {
    let dir = Scratch::new("provided");
    let (interp, built) = interp_and_build(dir.path(), PROVIDED);
    assert_eq!(interp, "inside unsupported\nafter provider unavailable\n");
    if let Some(built) = built {
        assert_eq!(built, interp);
    }
}
