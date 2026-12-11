//! B-2026-12-04-15: a pointer made by a pointee cast (`vs.as_ptr() as
//! *const u8` over a `Vec[i64]`) is a byte view in the interpreter, and
//! passing one to an `extern "C"` function stopped the run with
//! "projection into non-aggregate". C now gets a pointer into the native
//! copy of the viewed scalars, at the view's byte, and what C writes
//! through a `*mut` one comes back into them.

use std::process::Command;

fn run(backend: &str, name: &str, src: &str) -> String {
    let dir = std::env::temp_dir().join(format!(
        "karac-ffi-byte-view-{name}-{backend}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("main.kara");
    std::fs::write(&file, src).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .arg(backend)
        .arg(&file)
        .current_dir(&dir)
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        out.status.success(),
        "{name} on {backend}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).to_string()
}

const VIEW: &str = r#"
/// # Safety
/// libc's `strlen` reads to the first zero byte; `memset` writes `n` bytes.
unsafe extern "C" {
    pure fn strlen(s: *const u8) -> usize;
    fn memset(s: *mut u8, c: i32, n: usize) -> *mut u8;
}

fn main() {
    let vs: Vec[i64] = [0x41, 0];
    // Safety: the vector outlives the pointer, and its bytes end in zeros.
    let p: *const u8 = unsafe { vs.as_ptr() as *const u8 };
    println(unsafe { strlen(p) });
    let ws: Vec[i64] = [0x434241, 0];
    // Safety: as above.
    let q: *const u8 = unsafe { ws.as_ptr() as *const u8 };
    // Safety: one byte in, still inside the first element.
    println(unsafe { strlen(q.offset(1)) });
    let mut xs: Vec[i64] = [0, 0, 7];
    // Safety: three bytes of the first element, inside the vector.
    let m: *mut u8 = unsafe { xs.as_mut_ptr() as *mut u8 };
    // Safety: as above.
    let _ = unsafe { memset(m, 0x11, 3) };
    println(f"{xs}");
}
"#;

#[cfg(unix)]
#[test]
fn a_byte_view_crosses_to_c_on_the_interpreter() {
    assert_eq!(run("__mir-run", "view", VIEW), "1\n2\n[1118481, 0, 7]\n");
}
