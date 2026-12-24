//! Calls from the MIR interpreter into native libraries: the `extern "C"`
//! functions a program declares (design.md § FFI; B-2026-10-22-10). The
//! symbol is found with `dlsym`, in the libraries `kara.toml`'s `[link]`
//! table names and then in the process itself (libc's `malloc`), and called
//! with every argument in an integer register, which is how the C ABI passes
//! the integers, `bool`s and pointers, or, when an `f32` or `f64` crosses
//! too, through [`call_mixed`] (B-2026-10-31-32). The lowering refuses
//! anything else.

use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::sync::Mutex;

extern "C" {
    fn dlopen(filename: *const c_char, flag: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    fn dlerror() -> *mut c_char;
}

const RTLD_NOW: c_int = 2;

/// A library handle, kept for the life of the process.
struct Handle(*mut c_void);

// SAFETY: a `dlopen` handle is a process-wide token that `dlsym` may use
// from any thread.
unsafe impl Send for Handle {}

/// The open libraries, the process's own handle last: opened on the first
/// foreign call, after the `[link]` table is known.
static HANDLES: Mutex<Option<Result<Vec<Handle>, String>>> = Mutex::new(None);

fn last_error() -> String {
    // SAFETY: `dlerror` returns null or a NUL-terminated message.
    let e = unsafe { dlerror() };
    if e.is_null() {
        "unknown error".to_string()
    } else {
        // SAFETY: checked non-null above.
        unsafe { CStr::from_ptr(e) }.to_string_lossy().into_owned()
    }
}

/// The file names a `[link]` library `name` may have, in the search paths
/// first: the development name, then the runtime one a system without the
/// development package still has.
fn candidates(name: &str, search_paths: &[String]) -> Vec<String> {
    let files: Vec<String> = if cfg!(target_os = "macos") {
        vec![format!("lib{name}.dylib")]
    } else {
        vec![format!("lib{name}.so"), format!("lib{name}.so.1")]
    };
    let mut out = Vec::new();
    for dir in search_paths {
        for f in &files {
            out.push(format!("{dir}/{f}"));
        }
    }
    out.extend(files);
    out
}

/// The directories the linker and the loader search when a `[link]` name is
/// bare: the table's search paths, `LD_LIBRARY_PATH`, then the system's
/// library directories, the multiarch ones first (Debian and Ubuntu keep
/// glibc's there).
fn library_dirs(search_paths: &[String]) -> Vec<String> {
    let mut dirs: Vec<String> = search_paths.to_vec();
    if let Ok(v) = std::env::var("LD_LIBRARY_PATH") {
        dirs.extend(v.split(':').filter(|d| !d.is_empty()).map(str::to_string));
    }
    let multiarch = format!("{}-linux-gnu", std::env::consts::ARCH);
    for d in [
        format!("/lib/{multiarch}"),
        format!("/usr/lib/{multiarch}"),
        "/lib64".to_string(),
        "/usr/lib64".to_string(),
        "/lib".to_string(),
        "/usr/lib".to_string(),
        "/usr/local/lib".to_string(),
    ] {
        if !dirs.contains(&d) {
            dirs.push(d);
        }
    }
    dirs
}

/// The shared objects a GNU ld script names (`GROUP ( ... )` or
/// `INPUT ( ... )`), as glibc's `libm.so` and `libc.so` are: the files the
/// linker would take for `-l<name>`, which `dlopen` refuses as not ELF.
/// Static archives and the `AS_NEEDED ( ... )` lists are skipped; a
/// `-l<lib>` entry is left for the caller. `None` when `text` is not a
/// script.
fn ld_script_inputs(text: &str) -> Option<Vec<String>> {
    // Comments are C-style.
    let mut plain = String::new();
    let mut rest = text;
    while let Some(i) = rest.find("/*") {
        plain.push_str(&rest[..i]);
        match rest[i + 2..].find("*/") {
            Some(j) => rest = &rest[i + 2 + j + 2..],
            None => rest = "",
        }
    }
    plain.push_str(rest);
    let mut out = Vec::new();
    let mut found = false;
    for key in ["GROUP", "INPUT"] {
        let mut at = 0;
        while let Some(i) = plain[at..].find(key) {
            let after = plain[at + i + key.len()..].trim_start();
            at += i + key.len();
            let Some(body) = after.strip_prefix('(') else {
                continue;
            };
            found = true;
            // Words at depth 0 are the inputs; a nested list is an
            // `AS_NEEDED ( ... )`, which the program does not need.
            let mut depth = 0usize;
            let mut word = String::new();
            let mut flush = |word: &mut String, depth: usize| {
                let w = std::mem::take(word);
                if depth == 0 && !w.is_empty() && w != "AS_NEEDED" && !w.ends_with(".a") {
                    out.push(w);
                }
            };
            for ch in body.chars() {
                match ch {
                    '(' => {
                        flush(&mut word, depth);
                        depth += 1;
                    }
                    ')' => {
                        flush(&mut word, depth);
                        if depth == 0 {
                            break;
                        }
                        depth -= 1;
                    }
                    c if c.is_whitespace() || c == ',' => flush(&mut word, depth),
                    c => word.push(c),
                }
            }
        }
    }
    found.then_some(out)
}

/// True for a file that starts with the ELF magic.
fn is_elf(path: &str) -> bool {
    use std::io::Read;
    let mut magic = [0u8; 4];
    std::fs::File::open(path)
        .and_then(|mut f| f.read_exact(&mut magic))
        .is_ok_and(|()| &magic == b"\x7fELF")
}

/// The runtime names `lib<name>.so.<version>` in `dir`, the shortest first,
/// which is the soname (`libsqlite3.so.0` before `libsqlite3.so.0.8.6`).
fn versioned(name: &str, dir: &str) -> Vec<String> {
    let prefix = format!("lib{name}.so.");
    let mut found: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|f| {
            f.strip_prefix(&prefix).is_some_and(|v| {
                !v.is_empty()
                    && v.split('.')
                        .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
            })
        })
        .collect();
    found.sort_by(|a, b| a.len().cmp(&b.len()).then_with(|| a.cmp(b)));
    found.into_iter().map(|f| format!("{dir}/{f}")).collect()
}

/// Opens `file` with `dlopen`, or records why not in `why`.
fn try_open(file: &str, flags: c_int, why: &mut Vec<String>) -> Result<Option<Handle>, String> {
    let c = CString::new(file).map_err(|e| e.to_string())?;
    // SAFETY: a NUL-terminated file name.
    let h = unsafe { dlopen(c.as_ptr(), flags) };
    if h.is_null() {
        why.push(last_error());
        Ok(None)
    } else {
        Ok(Some(Handle(h)))
    }
}

/// Opens every shared object the ld script at `path` names, as the linker
/// would take them for the library; `None` when `path` is not a script or
/// none of its objects opens.
fn open_script(
    path: &str,
    flags: c_int,
    dirs: &[String],
    why: &mut Vec<String>,
) -> Result<Option<Vec<Handle>>, String> {
    if is_elf(path) {
        return Ok(None);
    }
    let Ok(text) = std::fs::read_to_string(path) else {
        return Ok(None);
    };
    let Some(inputs) = ld_script_inputs(&text) else {
        return Ok(None);
    };
    let mut opened = Vec::new();
    for input in inputs {
        let files: Vec<String> = match input.strip_prefix("-l") {
            Some(lib) => dirs.iter().map(|d| format!("{d}/lib{lib}.so")).collect(),
            None if input.starts_with('/') => vec![input.clone()],
            None => {
                let here = std::path::Path::new(path)
                    .parent()
                    .map(|p| p.display().to_string());
                here.into_iter().map(|d| format!("{d}/{input}")).collect()
            }
        };
        for f in files.iter().filter(|f| std::path::Path::new(f).exists()) {
            if let Some(h) = try_open(f, flags, why)? {
                opened.push(h);
                break;
            }
        }
    }
    if opened.is_empty() {
        why.push(format!(
            "{path}: a linker script naming no shared object that opens"
        ));
        return Ok(None);
    }
    Ok(Some(opened))
}

/// Opens the library `[link]` names as `lib`: its development name and the
/// `.so.1` runtime name, in the search paths and then on the loader path; on
/// a non-macOS system then the GNU ld script a development `lib<lib>.so` may
/// be (glibc's `libm.so`, B-2026-12-03-90), and the versioned runtime names
/// `lib<lib>.so.<n>`, in the search paths and the system's library
/// directories. Every attempt's reason goes into the error.
fn open_lib(
    lib: &str,
    search_paths: &[String],
    flags: c_int,
) -> Result<Result<Vec<Handle>, Vec<String>>, String> {
    let mut why = Vec::new();
    for file in candidates(lib, search_paths) {
        if file.contains('/') {
            if let Some(hs) = open_script(&file, flags, &library_dirs(search_paths), &mut why)? {
                return Ok(Ok(hs));
            }
        }
        if let Some(h) = try_open(&file, flags, &mut why)? {
            return Ok(Ok(vec![h]));
        }
    }
    if !cfg!(target_os = "macos") {
        let dirs = library_dirs(search_paths);
        for dir in &dirs {
            let dev = format!("{dir}/lib{lib}.so");
            if std::path::Path::new(&dev).exists() {
                if let Some(hs) = open_script(&dev, flags, &dirs, &mut why)? {
                    return Ok(Ok(hs));
                }
            }
        }
        for dir in &dirs {
            for file in versioned(lib, dir) {
                if let Some(h) = try_open(&file, flags, &mut why)? {
                    return Ok(Ok(vec![h]));
                }
            }
        }
    }
    why.dedup();
    Ok(Err(why))
}

fn open_all() -> Result<Vec<Handle>, String> {
    let mut handles = open_libs(RTLD_NOW)?;
    // SAFETY: a null name opens the process itself.
    let own = unsafe { dlopen(std::ptr::null(), RTLD_NOW) };
    if own.is_null() {
        return Err(last_error());
    }
    handles.push(Handle(own));
    Ok(handles)
}

/// `RTLD_GLOBAL`: a library's symbols join the process's own.
const RTLD_GLOBAL: c_int = if cfg!(target_os = "macos") {
    0x8
} else {
    0x100
};

/// Opens the `[link]` table's libraries into the process's own symbols, for
/// `karac_jit_runner`, whose JIT resolves a compiled program's `extern "C"`
/// calls by looking in the process (the mir-llvm backend, B-2026-10-22-10).
pub fn load_link_libraries_globally() -> Result<(), String> {
    open_libs(RTLD_NOW | RTLD_GLOBAL).map(|_| ())
}

fn open_libs(flags: c_int) -> Result<Vec<Handle>, String> {
    let mut handles = Vec::new();
    if let Some(link) = crate::target::native_link_config() {
        for lib in &link.libs {
            match open_lib(lib, &link.search_paths, flags)? {
                Ok(hs) => handles.extend(hs),
                Err(why) => {
                    let whose = match link.origin_of(lib) {
                        Some(package) => format!("the dependency `{package}`'s"),
                        None => "kara.toml's".to_string(),
                    };
                    return Err(format!(
                        "cannot load the library `{lib}` that {whose} [link] table names: {}",
                        why.join("; ")
                    ));
                }
            }
        }
    }
    Ok(handles)
}

/// The address of the C function `name`.
pub fn symbol(name: &str) -> Result<*const c_void, String> {
    // The libm names a Rust link shadows (`compiler_builtins`' `cbrt`): the
    // function a compiled program links, which `dlsym` does not see, so an
    // `extern "C"` call of one answers as `karac build`'s does (FF1; the
    // JIT republishes the same addresses, `PUBLISHED_LIBM_SYMBOLS`).
    let (cbrt, cbrtf) = crate::float_math::cbrt_libm_addrs();
    match name {
        "cbrt" => return Ok(cbrt as *const c_void),
        "cbrtf" => return Ok(cbrtf as *const c_void),
        _ => {}
    }
    let mut held = HANDLES.lock().unwrap_or_else(|p| p.into_inner());
    let handles = held.get_or_insert_with(open_all).as_ref()?;
    let c = CString::new(name).map_err(|e| e.to_string())?;
    for h in handles {
        // SAFETY: a live handle and a NUL-terminated name.
        let f = unsafe { dlsym(h.0, c.as_ptr()) };
        if !f.is_null() {
            return Ok(f);
        }
    }
    Err(format!(
        "the `extern \"C\"` function `{name}` is in no library the program links \
         (kara.toml's [link] table) nor in the C library"
    ))
}

/// Calls the C function at `f` with `args`, each in an integer register,
/// and returns the integer register it answers in.
///
/// # Safety
///
/// `f` must be a C function taking `args.len()` integer, `bool` or pointer
/// arguments, each pointer valid for what the function does with it.
pub unsafe fn call(f: *const c_void, args: &[u64]) -> Result<u64, String> {
    type W = u64;
    let a = |i: usize| args[i];
    // SAFETY (each arm): the caller's contract; `f` is transmuted to the
    // prototype with as many integer parameters as there are arguments.
    Ok(match args.len() {
        0 => std::mem::transmute::<*const c_void, extern "C" fn() -> W>(f)(),
        1 => std::mem::transmute::<*const c_void, extern "C" fn(W) -> W>(f)(a(0)),
        2 => std::mem::transmute::<*const c_void, extern "C" fn(W, W) -> W>(f)(a(0), a(1)),
        3 => std::mem::transmute::<*const c_void, extern "C" fn(W, W, W) -> W>(f)(a(0), a(1), a(2)),
        4 => std::mem::transmute::<*const c_void, extern "C" fn(W, W, W, W) -> W>(f)(
            a(0),
            a(1),
            a(2),
            a(3),
        ),
        5 => std::mem::transmute::<*const c_void, extern "C" fn(W, W, W, W, W) -> W>(f)(
            a(0),
            a(1),
            a(2),
            a(3),
            a(4),
        ),
        6 => std::mem::transmute::<*const c_void, extern "C" fn(W, W, W, W, W, W) -> W>(f)(
            a(0),
            a(1),
            a(2),
            a(3),
            a(4),
            a(5),
        ),
        // Past six, an argument goes on the stack, where some ABIs (Apple's
        // arm64) pack it at its own size rather than a register's.
        n => return Err(format!("{n} arguments (at most six cross to C yet)")),
    })
}

/// The integer argument registers a C function reads: six on x86-64
/// System V, eight (x0 to x7) on AArch64.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
const INT_REGS: usize = if cfg!(target_arch = "aarch64") { 8 } else { 6 };

/// A C function's result register: an integer one, or a float one for an
/// `f32` / `f64` result.
pub enum Ret {
    Int(u64),
    Float(f64),
}

/// Calls the C function at `f` with integer, `bool` and pointer `ints` and
/// floating-point `floats`, each kind in its own register sequence, in
/// order. On x86-64 (System V) and AArch64 a non-variadic function takes
/// its first six (x86-64) or eight integer arguments and its first eight
/// float arguments in two independently numbered register files, whatever
/// their interleaving in the signature, so one prototype with six integer
/// and eight `f64` slots serves every signature of at most that many: the
/// slots the function does not read are ignored. An `f32` travels in the
/// low half of its register, the bits [`f32_slot`] puts there.
///
/// # Safety
///
/// `f` must be a non-variadic C function whose integer-class and
/// float-class parameters are `ints` and `floats` in order, each pointer
/// valid for what the function does with it.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
pub unsafe fn call_mixed(
    f: *const std::ffi::c_void,
    ints: &[u64],
    floats: &[f64],
    float_ret: bool,
) -> Result<Ret, String> {
    type W = u64;
    type F = f64;
    if ints.len() > INT_REGS || floats.len() > 8 {
        return Err(format!(
            "{} integer and {} float arguments (at most {INT_REGS} and eight cross to C yet)",
            ints.len(),
            floats.len()
        ));
    }
    let mut i = [0u64; 8];
    i[..ints.len()].copy_from_slice(ints);
    let mut x = [0f64; 8];
    x[..floats.len()].copy_from_slice(floats);
    // SAFETY: the caller's contract; the extra slots are registers the
    // function does not read.
    Ok(if float_ret {
        Ret::Float(regs_call::<F>(f, &i, &x))
    } else {
        Ret::Int(regs_call::<W>(f, &i, &x))
    })
}

/// Calls `f` with every integer and float argument register loaded from
/// `i` and `x`, the result read as a `T`: six integer registers on x86-64
/// System V, eight (x0 to x7) on AArch64, and eight float ones on both.
///
/// # Safety
///
/// As for [`call_mixed`].
#[cfg(target_arch = "aarch64")]
unsafe fn regs_call<T>(f: *const std::ffi::c_void, i: &[u64; 8], x: &[f64; 8]) -> T {
    type W = u64;
    type F = f64;
    let g = std::mem::transmute::<
        *const std::ffi::c_void,
        extern "C" fn(W, W, W, W, W, W, W, W, F, F, F, F, F, F, F, F) -> T,
    >(f);
    g(
        i[0], i[1], i[2], i[3], i[4], i[5], i[6], i[7], x[0], x[1], x[2], x[3], x[4], x[5], x[6],
        x[7],
    )
}

/// [`regs_call`] on x86-64.
///
/// # Safety
///
/// As for [`call_mixed`].
#[cfg(target_arch = "x86_64")]
unsafe fn regs_call<T>(f: *const std::ffi::c_void, i: &[u64; 8], x: &[f64; 8]) -> T {
    type W = u64;
    type F = f64;
    let g = std::mem::transmute::<
        *const std::ffi::c_void,
        extern "C" fn(W, W, W, W, W, W, F, F, F, F, F, F, F, F) -> T,
    >(f);
    g(
        i[0], i[1], i[2], i[3], i[4], i[5], x[0], x[1], x[2], x[3], x[4], x[5], x[6], x[7],
    )
}

/// AArch64 passes a large aggregate indirectly, unlike System V's stack
/// blob. Use one overflow scalar per word to copy the stack image verbatim
/// instead, including the packed arguments on Apple arm64. The surrogate
/// return type still puts an indirect result pointer in x8.
#[cfg(target_arch = "aarch64")]
unsafe fn stack_call<T>(f: *const c_void, i: &[u64; 8], x: &[f64; 8], stack: &[u64]) -> T {
    let mut s = [0; STACK_WORDS_MAX];
    s[..stack.len()].copy_from_slice(stack);
    macro_rules! call {
        ($($slot:expr),*) => {{
            let g = std::mem::transmute::<
                *const c_void,
                extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u64,
                              f64, f64, f64, f64, f64, f64, f64, f64,
                              $(call!(@word $slot)),*) -> T,
            >(f);
            g(i[0], i[1], i[2], i[3], i[4], i[5], i[6], i[7],
              x[0], x[1], x[2], x[3], x[4], x[5], x[6], x[7],
              $(s[$slot]),*)
        }};
        (@word $slot:expr) => { u64 };
    }
    call!(
        0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24,
        25, 26, 27, 28, 29, 30, 31
    )
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
const STACK_WORDS_MAX: usize = 32;

/// The registers a C function's result comes back in, for
/// [`call_shaped`]: what [`super::c_abi`] makes of the result type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetShape {
    /// One integer register.
    Word,
    /// One float register, its 64 bits.
    Float,
    /// Two registers, each a float one when its flag is set (x86-64: `rax`
    /// / `rdx` / `xmm0` / `xmm1` by eightbyte; AArch64: `x0`, `x1`).
    Pair(bool, bool),
    /// `n` float registers (an AArch64 HFA), `f32` or `f64` each.
    Hfa { n: usize, f32: bool },
    /// Through the hidden pointer (`sret`) to a slot of this many bytes.
    Memory(usize),
}

/// The bytes of the result slot [`RetShape::Memory`] reads back into: as
/// large as a struct may be that crosses by value on the interpreter.
pub const MEMORY_RESULT_MAX: usize = 512;

/// [`call_mixed`] for any [`RetShape`]: the result's register images in
/// order, each 8 bytes (4 for an `f32` HFA member), or the `Memory` slot's
/// bytes. `stack` is the outgoing stack image in native-endian words.
///
/// # Safety
///
/// The argument register and stack images must match the C function's ABI,
/// all pointers must be valid for the call, and the result must be the C
/// type `shape` was classified from.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
pub unsafe fn call_shaped(
    f: *const std::ffi::c_void,
    ints: &[u64],
    floats: &[f64],
    stack: &[u64],
    shape: RetShape,
) -> Result<Vec<u8>, String> {
    type W = u64;
    type F = f64;
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct P2<A, B>(A, B);
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct P3<A>(A, A, A);
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct P4<A>(A, A, A, A);
    /// The result slot, at the largest alignment a C struct crossing by
    /// value takes (`__int128`, `max_align_t`): C writes a 16-aligned
    /// struct's result with aligned stores (`movaps`), so a slot at `u64`'s
    /// 8 faulted whenever the caller's frame left it off a 16-byte boundary
    /// (B-2026-11-27-53).
    #[repr(C, align(16))]
    #[derive(Clone, Copy)]
    struct Mem([u64; MEMORY_RESULT_MAX / 8]);
    /// The stack arguments, in order: on x86-64 System V every one takes
    /// whole eightbytes, so their words laid end to end are the stack.
    #[cfg(target_arch = "x86_64")]
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Blob<const N: usize>([u64; N]);
    if ints.len() > INT_REGS || floats.len() > 8 {
        return Err(format!(
            "{} integer and {} float arguments (at most {INT_REGS} and eight cross to C yet)",
            ints.len(),
            floats.len()
        ));
    }
    if stack.len() > STACK_WORDS_MAX {
        return Err(format!(
            "{} words of stack arguments (the interpreter passes up to {STACK_WORDS_MAX})",
            stack.len()
        ));
    }
    let mut i = [0u64; 8];
    i[..ints.len()].copy_from_slice(ints);
    let mut x = [0f64; 8];
    x[..floats.len()].copy_from_slice(floats);
    // With a hidden result pointer, x86-64 passes it in the first integer
    // register, so five are left for the arguments before the stack ones.
    let five = matches!(shape, RetShape::Memory(_)) && cfg!(target_arch = "x86_64");
    // SAFETY (both): the caller's contract, as for `call_mixed`; every
    // integer register is taken, so the blob goes on the stack.
    #[cfg(target_arch = "x86_64")]
    unsafe fn go_n<T, const N: usize>(
        f: *const std::ffi::c_void,
        i: &[u64; 8],
        x: &[f64; 8],
        s: &[u64],
        five: bool,
    ) -> T {
        let mut b = [0u64; N];
        b.copy_from_slice(s);
        let b = Blob(b);
        if five {
            let g = std::mem::transmute::<
                *const std::ffi::c_void,
                extern "C" fn(W, W, W, W, W, F, F, F, F, F, F, F, F, Blob<N>) -> T,
            >(f);
            g(
                i[0], i[1], i[2], i[3], i[4], x[0], x[1], x[2], x[3], x[4], x[5], x[6], x[7], b,
            )
        } else {
            let g = std::mem::transmute::<
                *const std::ffi::c_void,
                extern "C" fn(W, W, W, W, W, W, F, F, F, F, F, F, F, F, Blob<N>) -> T,
            >(f);
            g(
                i[0], i[1], i[2], i[3], i[4], i[5], x[0], x[1], x[2], x[3], x[4], x[5], x[6], x[7],
                b,
            )
        }
    }
    unsafe fn go<T>(
        f: *const std::ffi::c_void,
        i: &[u64; 8],
        x: &[f64; 8],
        s: &[u64],
        #[cfg_attr(target_arch = "aarch64", allow(unused_variables))] five: bool,
    ) -> T {
        #[cfg(target_arch = "x86_64")]
        macro_rules! blob {
            ($($n:literal)*) => {
                match s.len() {
                    $($n => return go_n::<T, $n>(f, i, x, s, five),)*
                    _ => {}
                }
            };
        }
        #[cfg(target_arch = "x86_64")]
        blob!(1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25 26 27 28 29 30 31 32);
        #[cfg(target_arch = "aarch64")]
        if !s.is_empty() {
            return stack_call(f, i, x, s);
        }
        regs_call::<T>(f, i, x)
    }
    let w = |v: u64| v.to_ne_bytes().to_vec();
    let d = |v: f64| v.to_bits().to_ne_bytes().to_vec();
    let s = |v: f32| v.to_bits().to_ne_bytes().to_vec();
    Ok(match shape {
        RetShape::Word => w(go::<W>(f, &i, &x, stack, five)),
        RetShape::Float => d(go::<F>(f, &i, &x, stack, five)),
        RetShape::Pair(false, false) => {
            let r = go::<P2<W, W>>(f, &i, &x, stack, five);
            [w(r.0), w(r.1)].concat()
        }
        RetShape::Pair(false, true) => {
            let r = go::<P2<W, F>>(f, &i, &x, stack, five);
            [w(r.0), d(r.1)].concat()
        }
        RetShape::Pair(true, false) => {
            let r = go::<P2<F, W>>(f, &i, &x, stack, five);
            [d(r.0), w(r.1)].concat()
        }
        RetShape::Pair(true, true) => {
            let r = go::<P2<F, F>>(f, &i, &x, stack, five);
            [d(r.0), d(r.1)].concat()
        }
        RetShape::Hfa { n: 1, f32: false } => d(go::<F>(f, &i, &x, stack, five)),
        RetShape::Hfa { n: 1, f32: true } => s(go::<f32>(f, &i, &x, stack, five)),
        RetShape::Hfa { n: 2, f32: true } => {
            let r = go::<P2<f32, f32>>(f, &i, &x, stack, five);
            [s(r.0), s(r.1)].concat()
        }
        RetShape::Hfa { n: 3, f32: false } => {
            let r = go::<P3<F>>(f, &i, &x, stack, five);
            [d(r.0), d(r.1), d(r.2)].concat()
        }
        RetShape::Hfa { n: 3, f32: true } => {
            let r = go::<P3<f32>>(f, &i, &x, stack, five);
            [s(r.0), s(r.1), s(r.2)].concat()
        }
        RetShape::Hfa { n: 4, f32: false } => {
            let r = go::<P4<F>>(f, &i, &x, stack, five);
            [d(r.0), d(r.1), d(r.2), d(r.3)].concat()
        }
        RetShape::Hfa { n: 4, f32: true } => {
            let r = go::<P4<f32>>(f, &i, &x, stack, five);
            [s(r.0), s(r.1), s(r.2), s(r.3)].concat()
        }
        RetShape::Hfa { n: 2, f32: false } => {
            let r = go::<P2<F, F>>(f, &i, &x, stack, five);
            [d(r.0), d(r.1)].concat()
        }
        RetShape::Hfa { n, .. } => return Err(format!("a result of {n} float registers")),
        RetShape::Memory(n) if n <= MEMORY_RESULT_MAX => {
            let r = go::<Mem>(f, &i, &x, stack, five);
            r.0.iter().flat_map(|v| v.to_ne_bytes()).take(n).collect()
        }
        RetShape::Memory(n) => {
            return Err(format!(
                "a result of {n} bytes (at most {MEMORY_RESULT_MAX} cross back from C here)"
            ))
        }
    })
}

/// [`call_shaped`] elsewhere: refused.
///
/// # Safety
///
/// None needed; it calls nothing.
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
pub unsafe fn call_shaped(
    _f: *const std::ffi::c_void,
    _ints: &[u64],
    _floats: &[f64],
    _stack: &[u64],
    _shape: RetShape,
) -> Result<Vec<u8>, String> {
    Err("a struct crosses to C on the interpreter only on x86-64 and AArch64; compile it".into())
}

/// [`call_mixed`] elsewhere: refused.
///
/// # Safety
///
/// None needed; it calls nothing.
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
pub unsafe fn call_mixed(
    _f: *const std::ffi::c_void,
    _ints: &[u64],
    _floats: &[f64],
    _float_ret: bool,
) -> Result<Ret, String> {
    Err("a float crosses to C on the interpreter only on x86-64 and AArch64; compile it".into())
}

/// The `f64` register image of an `f32` argument: its bits in the low half,
/// where the C callee reads a `float`.
pub fn f32_slot(v: f32) -> f64 {
    f64::from_bits(u64::from(v.to_bits()))
}

/// The `f32` a C function returned in the low half of its float register.
pub fn f32_of(r: f64) -> f32 {
    f32::from_bits(r.to_bits() as u32)
}

#[cfg(test)]
mod ld_script_tests {
    use super::ld_script_inputs;

    #[test]
    fn glibc_libm_script_names_libm_so_6_only() {
        let text = "/* GNU ld script\n*/\nOUTPUT_FORMAT(elf64-x86-64)\nGROUP ( /lib/x86_64-linux-gnu/libm.so.6  AS_NEEDED ( /lib/x86_64-linux-gnu/libmvec.so.1 ) )\n";
        assert_eq!(
            ld_script_inputs(text),
            Some(vec!["/lib/x86_64-linux-gnu/libm.so.6".to_string()])
        );
    }

    #[test]
    fn glibc_libc_script_skips_the_static_archive() {
        let text = "/* GNU ld script\n   Use the shared library, but some functions are only in\n   the static library, so try that secondarily.  */\nOUTPUT_FORMAT(elf64-x86-64)\nGROUP ( /lib/x86_64-linux-gnu/libc.so.6 /usr/lib/x86_64-linux-gnu/libc_nonshared.a  AS_NEEDED ( /lib64/ld-linux-x86-64.so.2 ) )\n";
        assert_eq!(
            ld_script_inputs(text),
            Some(vec!["/lib/x86_64-linux-gnu/libc.so.6".to_string()])
        );
    }

    #[test]
    fn input_with_a_dash_l_entry_and_commas() {
        assert_eq!(
            ld_script_inputs("INPUT(libncursesw.so.6, -ltinfo)"),
            Some(vec!["libncursesw.so.6".to_string(), "-ltinfo".to_string()])
        );
    }

    #[test]
    fn a_file_with_no_group_or_input_is_not_a_script() {
        assert_eq!(ld_script_inputs("\u{7f}ELF garbage"), None);
    }
}
