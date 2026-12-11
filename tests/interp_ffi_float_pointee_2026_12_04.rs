//! B-2026-12-04-77: a pointer to `f64` or `f32` elements, plain or through
//! a byte view (`xs.as_ptr() as *const u8`), stopped the interpreter with
//! "a pointer to f64 cannot cross to C yet" while the build ran it. The
//! native copy now carries the floats' IEEE-754 bits, and what C writes
//! through a `*mut` one comes back as floats. The expected answers are C's;
//! the compiled lanes lose these writes into a literal `Vec` today
//! (B-2026-12-04-60), so this pins the interpreter alone.

use std::process::Command;

const SRC: &str = r#"
/// # Safety
/// libm's `modf` writes one double through its pointer; libc's `memset`
/// writes `n` bytes and `strlen` reads to the first zero byte.
unsafe extern "C" {
    fn modf(x: f64, iptr: *mut f64) -> f64;
    fn modff(x: f32, iptr: *mut f32) -> f32;
    fn memset(s: *mut u8, c: i32, n: usize) -> *mut u8;
    pure fn strlen(s: *const u8) -> usize;
}

fn main() {
    let mut whole: Vec[f64] = [0.0];
    // Safety: one f64, inside the vector.
    let frac = unsafe { modf(3.75, whole.as_mut_ptr()) };
    println(f"{frac} {whole[0]}");
    let mut w32: Vec[f32] = [0.0];
    // Safety: one f32, inside the vector.
    let f32frac = unsafe { modff(2.5, w32.as_mut_ptr()) };
    println(f"{f32frac} {w32[0]}");
    let mut xs: Vec[f64] = [1.5, 7.0];
    // Safety: the first element's eight bytes, inside the vector.
    let m: *mut u8 = unsafe { xs.as_mut_ptr() as *mut u8 };
    // Safety: as above.
    let _ = unsafe { memset(m, 0, 8) };
    println(f"{xs}");
    let ys: Vec[f64] = [2.0, 0.0];
    // Safety: the last byte of 2.0 is 0x40, and the next element's are 0.
    let p: *const u8 = unsafe { ys.as_ptr() as *const u8 };
    // Safety: as above.
    println(unsafe { strlen(p.offset(7)) });
}
"#;

#[cfg(unix)]
#[test]
fn a_float_pointee_crosses_to_c_on_the_interpreter() {
    let dir = std::env::temp_dir().join(format!("karac-ffi-float-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("main.kara");
    std::fs::write(&file, SRC).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .arg("__mir-run")
        .arg(&file)
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "0.75 3.0\n0.5 2.0\n[0.0, 7.0]\n1\n"
    );
}
