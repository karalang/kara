//! Fallible / panicking allocation wrappers (phase-8-stdlib-floor item 8).
//!
//! Two entry points sit in front of the system allocator so the compiler can
//! dispatch a single allocation routine to the appropriate failure behaviour:
//!
//! * [`karac_alloc_fallible`] returns a non-null pointer on success and **null**
//!   on failure. The fallible-allocation `try_*` collection companions
//!   (`Vec.try_push`, …) call this and branch on null to build
//!   `Result.Err(AllocError)`.
//! * [`karac_alloc_or_panic`] is the infallible counterpart: it calls the
//!   fallible variant and, on null (OOM), prints a diagnostic and aborts —
//!   replacing the historical behaviour where the panicking collection methods
//!   (`Vec.push`, `Vec.with_capacity`, …) `malloc`'d without a null check and
//!   then dereferenced null (a segfault). It is the symbol those panicking
//!   methods route through.
//!
//! Both use the platform `malloc`'s natural alignment (suitable for any Kāra
//! value), matching the existing collection codegen which allocated via raw
//! `malloc` directly. The `malloc` signature mirrors the other in-crate
//! declarations (`-> *mut u8`) so the redeclaration is consistent.

extern "C" {
    fn malloc(size: usize) -> *mut u8;
    fn realloc(ptr: *mut u8, size: usize) -> *mut u8;
    fn calloc(nmemb: usize, size: usize) -> *mut u8;
}

extern "C" {
    /// POSIX aligned allocation. Returns 0 on success and writes the
    /// pointer through `memptr`; returns an errno value (EINVAL / ENOMEM)
    /// on failure WITHOUT setting `errno`. Memory it returns is freed with
    /// plain `free`, which is why the aligned path below needs no free-side
    /// counterpart (POSIX.1-2008 posix_memalign, and C11 7.22.3.1 for
    /// `aligned_alloc`, both make `free` the correct deallocator).
    ///
    /// **Not declared on Windows** (B-2026-09-01-45). The MSVC CRT has no
    /// `free`-compatible aligned allocator at all, so this is not a spelling
    /// difference that a rename would paper over: `posix_memalign` does not
    /// exist there, `_aligned_malloc` demands `_aligned_free` (plain `free` on
    /// its memory is undefined), and C11 `aligned_alloc` is deliberately
    /// unimplemented for exactly that incompatibility. Declaring the symbol
    /// unconditionally is what left `karac-runtime` unlinkable on Windows
    /// (`LNK2019: unresolved external symbol posix_memalign`); see
    /// [`karac_alloc_aligned_or_panic`]'s Windows arm for the consequence.
    #[cfg(not(windows))]
    fn posix_memalign(memptr: *mut *mut u8, alignment: usize, size: usize) -> i32;
}

/// Hard ceiling on any single runtime allocation: `2^61 - 1` bytes (~2.3 EB).
///
/// This can never fire on a satisfiable request — current hardware tops out
/// at 2^57 bytes of virtual address space (x86-64 5-level paging) — so it is
/// not a resource limit but a **provable compile-time invariant**: with every
/// Vec/String buffer capped here, `len <= cap <= cap * elem_size <= 2^61 - 1`
/// holds for every live collection (elements are >= 1 byte; codegen rejects
/// the zero-sized-element case separately), which lets codegen annotate
/// `len` loads with `!range [0, 2^61)` so LLVM can fold len-derived overflow
/// checks (`n + 1`, `l + 1` under a dominating bounds check) that otherwise
/// survive into hot loops (B-2026-07-10-5). Same posture as Rust's
/// `Layout`-size <= `isize::MAX` allocator contract, two powers of two
/// stricter. `u64` (not `usize`) so the wasm32 build — where `usize` is
/// 32-bit and the guard is trivially unreachable — still compiles.
pub const KARAC_MAX_ALLOC_BYTES: u64 = (1u64 << 61) - 1;

/// Fallible allocation — non-null on success, null on failure (OOM).
///
/// A zero-byte request is normalised to one byte so a successful allocation is
/// always a unique non-null pointer; the collection codegen treats a non-null
/// result as success, so a `malloc(0)`-returns-null platform must not be
/// mistaken for OOM. A request beyond [`KARAC_MAX_ALLOC_BYTES`] fails as OOM
/// (null) without touching the allocator — see the const's invariant note.
#[no_mangle]
pub extern "C" fn karac_alloc_fallible(size: usize) -> *mut u8 {
    if size as u64 > KARAC_MAX_ALLOC_BYTES {
        return std::ptr::null_mut();
    }
    let n = if size == 0 { 1 } else { size };
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    if n >= BUF_CACHE_MIN_BYTES && buf_cache::enabled() {
        let p = buf_cache::take(n);
        if !p.is_null() {
            return p;
        }
    }
    #[cfg(any(all(target_os = "linux", target_env = "gnu"), target_os = "macos"))]
    {
        let p = small::take(n);
        if !p.is_null() {
            return p;
        }
    }
    unsafe { malloc(n) }
}

/// Per-thread free lists of small chunks, in front of `malloc` and `free`
/// (B-2026-10-28-15): on Linux from the start of `main`, on macOS once the
/// program runs more than one thread.
///
/// On Linux they started with the worker pool until B-2026-11-11-42: a
/// sequential program frees in the same bursts, and the seven-deep tcache
/// sends the rest of a burst to the fast bins, where a later free that
/// merges into the top chunk runs `malloc_consolidate` over them. Over 120
/// random benches (callgrind) the lists from the start cost 0.993x the
/// instructions in geomean, 0.795x the best (kata 57) and 1.022x the worst.
///
/// Once a second thread exists, glibc's `free` takes its arena's lock (an
/// atomic, for a fast bin) for every chunk its seven-deep per-thread cache
/// cannot take, and a Kāra program frees in bursts: a collection of
/// strings at the end of a scope. The lists hold glibc's own chunks, so a
/// chunk taken from one may be freed by libc `free`, and one freed here may
/// come from any allocation path. A thread keeps at most [`KEEP`] chunks a
/// size, under 600 KiB in all. `KARAC_ALLOC_CACHE=0` leaves them off.
///
/// On macOS the default allocator (xzone malloc) contends at two and three
/// threads: katas 71 and 125 spent most of a two-worker run in
/// `_xzm_xzone_malloc_tiny`, `_xzm_free` and the clock reads under them,
/// and ran slower than on one worker, until a fourth thread let it spread
/// its slots (B-2026-11-01-17). The same lists serve it there, keyed by
/// `malloc_size`.
#[cfg(any(all(target_os = "linux", target_env = "gnu"), target_os = "macos"))]
pub(crate) mod small {
    use std::cell::Cell;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// One list per 16-byte chunk size, up to [`MAX`]-byte requests.
    const CLASSES: usize = 33;
    /// The largest request a list serves: a 512-byte chunk.
    #[cfg(target_os = "linux")]
    pub(crate) const MAX: usize = CLASSES * 16 - 24;
    /// The largest request a list serves: 512 usable bytes.
    #[cfg(target_os = "macos")]
    pub(crate) const MAX: usize = (CLASSES - 1) * 16;
    /// Chunks each list keeps before `free` takes the rest.
    const KEEP: u32 = 64;

    static ON: AtomicBool = AtomicBool::new(false);

    struct Lists {
        head: [Cell<*mut u8>; CLASSES],
        len: [Cell<u32>; CLASSES],
    }

    thread_local! {
        static LISTS: Lists = const {
            Lists {
                head: [const { Cell::new(std::ptr::null_mut()) }; CLASSES],
                len: [const { Cell::new(0) }; CLASSES],
            }
        };
    }

    extern "C" {
        fn dlsym(handle: *mut u8, name: *const std::ffi::c_char) -> *mut u8;
    }

    /// Turns the lists on, when no sanitizer watches the heap: a chunk kept
    /// here is one it would see freed.
    pub(crate) fn start() {
        extern "C" {
            fn getenv(name: *const u8) -> *const u8;
        }
        // libc `getenv`, not `std::env`: this runs in every program on
        // Linux, before `main`, and links no panic path.
        // SAFETY: a NUL-terminated name; a non-null result is a C string.
        let v = unsafe { getenv(c"KARAC_ALLOC_CACHE".as_ptr().cast()) };
        if !v.is_null() && unsafe { *v == b'0' && *v.add(1) == 0 } {
            return;
        }
        for name in [
            c"__asan_init",
            c"__tsan_init",
            c"__msan_init",
            c"__hwasan_init",
        ] {
            // `RTLD_DEFAULT`: null on glibc, -2 on Apple platforms.
            #[cfg(target_os = "linux")]
            let any = std::ptr::null_mut();
            #[cfg(target_os = "macos")]
            let any = -2isize as *mut u8;
            // SAFETY: RTLD_DEFAULT and a NUL-terminated name.
            if !unsafe { dlsym(any, name.as_ptr()) }.is_null() {
                return;
            }
        }
        ON.store(true, Ordering::Relaxed);
    }

    /// Turns the lists on whatever the environment says, for the tests that
    /// measure them: a shell with `KARAC_ALLOC_CACHE=0` exported leaves
    /// [`start`] a no-op, and those tests then read glibc's behaviour.
    #[cfg(test)]
    pub(crate) fn start_for_tests() {
        ON.store(true, Ordering::Relaxed);
    }

    /// A kept chunk for an `n`-byte request, or null.
    #[inline]
    pub(crate) fn take(n: usize) -> *mut u8 {
        if n > MAX || !ON.load(Ordering::Relaxed) {
            return std::ptr::null_mut();
        }
        // glibc's chunk for `n` bytes: a header word, 16-byte steps, 32 at
        // least.
        #[cfg(target_os = "linux")]
        let c = ((n + 23) >> 4).max(2);
        // A list `c` chunk has at least `16 * c` usable bytes (`put`).
        #[cfg(target_os = "macos")]
        let c = ((n + 15) >> 4).max(1);
        LISTS
            .try_with(|l| {
                let p = l.head[c].get();
                if !p.is_null() {
                    // SAFETY: a kept chunk holds the next one's address.
                    l.head[c].set(unsafe { *(p as *mut *mut u8) });
                    l.len[c].set(l.len[c].get() - 1);
                }
                p
            })
            .unwrap_or(std::ptr::null_mut())
    }

    /// Keeps the live chunk `p` for a later [`take`]; false when `free`
    /// should have it.
    #[inline]
    pub(crate) fn put(p: *mut u8) -> bool {
        if !ON.load(Ordering::Relaxed) {
            return false;
        }
        // SAFETY: `p` is a live chunk of the allocator.
        put_sized(p, unsafe { super::buf_cache::usable_size(p) })
    }

    /// [`put`] of a chunk whose usable size the caller has read already.
    #[inline]
    pub(crate) fn put_sized(p: *mut u8, usable: usize) -> bool {
        if !ON.load(Ordering::Relaxed) {
            return false;
        }
        #[cfg(target_os = "linux")]
        let c = (usable + 8) >> 4;
        // Rounded down, so every chunk on list `c` serves `16 * c` bytes;
        // 0 (a pointer no zone owns, or a chunk too small for the link)
        // goes to `free`.
        #[cfg(target_os = "macos")]
        let c = usable >> 4;
        if c >= CLASSES || c == 0 {
            return false;
        }
        LISTS
            .try_with(|l| {
                if l.len[c].get() >= KEEP {
                    return false;
                }
                // SAFETY: the chunk is dead and holds a pointer (at least
                // 24 bytes from glibc, 16 from a macOS zone).
                unsafe { *(p as *mut *mut u8) = l.head[c].get() };
                l.head[c].set(p);
                l.len[c].set(l.len[c].get() + 1);
                true
            })
            .unwrap_or(false)
    }
}

/// `malloc` as compiled code calls it.
#[no_mangle]
pub extern "C" fn karac_malloc(size: usize) -> *mut u8 {
    #[cfg(any(all(target_os = "linux", target_env = "gnu"), target_os = "macos"))]
    {
        let p = small::take(size);
        if !p.is_null() {
            return p;
        }
    }
    unsafe { malloc(size) }
}

/// `free` as compiled code calls it.
#[no_mangle]
pub extern "C" fn karac_free(ptr: *mut u8) {
    if ptr.is_null() {
        return;
    }
    #[cfg(any(all(target_os = "linux", target_env = "gnu"), target_os = "macos"))]
    if small::put(ptr) {
        return;
    }
    extern "C" {
        fn free(ptr: *mut core::ffi::c_void);
    }
    unsafe { free(ptr as *mut core::ffi::c_void) }
}

/// Panicking allocation — the infallible counterpart of
/// [`karac_alloc_fallible`]. On OOM it writes a diagnostic to stderr and
/// aborts rather than returning null for the caller to dereference. The write
/// uses a `'static` byte slice (no heap allocation on the OOM path, which is
/// exactly what just failed).
#[no_mangle]
pub extern "C" fn karac_alloc_or_panic(size: usize) -> *mut u8 {
    let p = karac_alloc_fallible(size);
    if p.is_null() {
        // Lean raw-`write(2)` diagnostic (see `fatal` / B-2026-06-11-8) — NOT
        // `std::io::stderr()`, which would anchor ~250 KB of std-IO onto every
        // Vec-using binary through this force-kept, hot-path symbol.
        crate::mir::alloc_failure("out of memory")
    }
    p
}

/// The alignment every supported platform's `malloc` already guarantees.
/// `posix_memalign` rejects an alignment below `sizeof(void*)` and the aligned
/// path is pointless at or under this, so requests up to it fall through to the
/// ordinary allocator — which keeps the recycling buffer cache on the hot path
/// for every ordinary element type.
pub const KARAC_MALLOC_GUARANTEED_ALIGN: usize = 16;

/// Panicking **over-aligned** allocation — the entry point for a buffer whose
/// ELEMENT type wants more alignment than `malloc` guarantees
/// (B-2026-08-31-24).
///
/// A `Vector[i64, 4]` is `<4 x i64>`: 32 bytes wanted, 16 delivered. Codegen
/// emits every element access at the type's natural alignment, so x86-64
/// selects `vmovaps`, which FAULTS on a merely-16-aligned address — and whether
/// a given `malloc` chunk happens to be 32-aligned depends on the heap's
/// history, so the same program crashed or not according to what allocated
/// before it.
///
/// Fixing it at the ALLOCATION rather than at each access is what makes it one
/// change instead of ~230: there are ~10 buffer-allocation sites in codegen and
/// 229 element load/store sites. It also keeps the aligned-move selection that
/// is the point of a SIMD element type.
///
/// **Deliberately bypasses the recycling buffer cache.** `karac_alloc_fallible`
/// may serve a request from a parked buffer, and a parked buffer carries only
/// `malloc`'s alignment — reusing one here would reintroduce the fault
/// intermittently, with exactly the heap-history-dependent signature that made
/// this defect so hard to see. Parking an over-aligned buffer on the way OUT is
/// harmless (over-alignment satisfies any weaker request), so only `take` is
/// skipped and `karac_free_buf` needs no change.
#[no_mangle]
pub extern "C" fn karac_alloc_aligned_or_panic(size: usize, align: usize) -> *mut u8 {
    if align <= KARAC_MALLOC_GUARANTEED_ALIGN {
        return karac_alloc_or_panic(size);
    }
    if size as u64 > KARAC_MAX_ALLOC_BYTES {
        crate::mir::alloc_failure("out of memory")
    }
    // `posix_memalign` requires a power-of-two multiple of `sizeof(void*)`, and
    // that the SIZE be a multiple of the alignment is NOT required by POSIX
    // (unlike C11 `aligned_alloc`) — but rounding up costs nothing and keeps
    // the buffer usable by either allocator if this is ever retargeted.
    let n = if size == 0 {
        align
    } else {
        size.next_multiple_of(align)
    };
    over_aligned_from_system_allocator(n, align)
}

/// The platform half of [`karac_alloc_aligned_or_panic`]: hand back `n` bytes
/// at `align`, where `align` is already known to exceed
/// [`KARAC_MALLOC_GUARANTEED_ALIGN`] and `n` is already rounded up to a
/// multiple of it.
///
/// Split out per-platform because the two arms are not the same operation.
#[cfg(not(windows))]
fn over_aligned_from_system_allocator(n: usize, align: usize) -> *mut u8 {
    let mut out: *mut u8 = std::ptr::null_mut();
    let rc = unsafe { posix_memalign(&mut out as *mut *mut u8, align, n) };
    if rc != 0 || out.is_null() {
        crate::mir::alloc_failure("out of memory")
    }
    out
}

/// Windows arm — a **diagnosed abort, not a fallback** (B-2026-09-01-45).
///
/// The whole aligned path rests on one property of `posix_memalign`: its
/// memory is released with plain `free`. That is what lets every existing
/// release path — `karac_free_buf`, the buffer-parking cache, the internal
/// `free` in [`karac_realloc_aligned_or_panic`], and codegen's own emitted
/// `free` calls — stay untouched. No Windows allocator has that property (see
/// the extern block above), so an over-aligned buffer there would have to be
/// paired with an aligned-aware free at every one of those sites.
///
/// Until that pairing exists, the two available behaviours are:
///
/// * return a merely 16-aligned buffer and let codegen's `vmovaps` fault on
///   it — which is precisely the heap-history-dependent crash B-2026-08-31-24
///   was opened to remove, reintroduced silently; or
/// * refuse, with a message naming the limitation.
///
/// The second is the honest one, so that is what this does. Nothing reaches it
/// today: `Test (windows-latest)` runs the non-LLVM workspace suite and Windows
/// codegen E2E is still deferred (ci.yml "STAGE 4"), so no Kāra program is
/// compiled on Windows at all and no caller can request an over-aligned buffer.
/// It exists to keep the crate linkable and to make the gap loud the moment
/// Windows codegen does land. The real fix is tracked separately.
#[cfg(windows)]
fn over_aligned_from_system_allocator(n: usize, align: usize) -> *mut u8 {
    let _ = (n, align);
    crate::fatal::write_stderr(
        b"panic: over-aligned allocation is not supported on Windows \
          (no free-compatible aligned allocator in the MSVC CRT)\n",
    );
    std::process::abort();
}

/// Panicking **over-aligned** reallocation — the grow-path twin of
/// [`karac_alloc_aligned_or_panic`] (B-2026-08-31-24).
///
/// There is no aligned `realloc` in POSIX or C11, and plain `realloc` on
/// `posix_memalign` memory may return a chunk carrying only `malloc`'s
/// alignment — which would put the fault back one grow later.
///
/// So: `realloc` FIRST. That preserves the contents (the allocator knows the
/// old size; the caller does not have to) and extends in place when it can.
/// Then check the result: if it is already aligned — which it often is, since
/// the previous buffer was — keep it and no copy happens at all. Only a
/// misaligned result costs an aligned allocation plus one copy, and that copy
/// reads `new_size` bytes from a buffer that is now exactly `new_size` big, so
/// it is in bounds by construction.
///
/// Taking `(ptr, new_size, align)` rather than also an old size is what keeps
/// the codegen call sites a mechanical one-argument change from the ordinary
/// realloc they replace.
#[no_mangle]
pub extern "C" fn karac_realloc_aligned_or_panic(
    ptr: *mut u8,
    new_size: usize,
    align: usize,
) -> *mut u8 {
    if align <= KARAC_MALLOC_GUARANTEED_ALIGN {
        return karac_realloc_or_panic(ptr, new_size);
    }
    realloc_over_aligned(ptr, new_size, align)
}

/// The platform half of [`karac_realloc_aligned_or_panic`], with `align`
/// already known to exceed [`KARAC_MALLOC_GUARANTEED_ALIGN`].
#[cfg(not(windows))]
fn realloc_over_aligned(ptr: *mut u8, new_size: usize, align: usize) -> *mut u8 {
    // Declared locally rather than at file scope: this is the ONLY user of
    // libc `free` outside the macos/linux-gated helpers (which each declare
    // their own, the same way), so a file-scope declaration would be dead code
    // on the Windows leg — where `windows-lint` runs clippy with `-D warnings`
    // and would reject it (B-2026-09-01-45).
    extern "C" {
        fn free(ptr: *mut core::ffi::c_void);
    }
    let grown = karac_realloc_or_panic(ptr, new_size);
    if (grown as usize).is_multiple_of(align) {
        return grown;
    }
    let fresh = karac_alloc_aligned_or_panic(new_size, align);
    unsafe {
        std::ptr::copy_nonoverlapping(grown, fresh, new_size);
        free(grown as *mut core::ffi::c_void);
    }
    fresh
}

/// Windows arm — refuse BEFORE the `realloc`, not after (B-2026-09-01-45).
///
/// Letting the POSIX body run and only failing at its
/// [`karac_alloc_aligned_or_panic`] call would be worse than it reads: `grown`
/// comes back correctly aligned by luck a good fraction of the time, so the
/// unsupported case would abort on some runs and silently return an
/// under-aligned buffer on others. One deterministic refusal instead.
#[cfg(windows)]
fn realloc_over_aligned(ptr: *mut u8, new_size: usize, align: usize) -> *mut u8 {
    let _ = ptr;
    over_aligned_from_system_allocator(new_size, align)
}

/// Panicking reallocation — the grow-path counterpart of
/// [`karac_alloc_or_panic`]. Resizes a buffer to `size` bytes, letting the
/// system allocator extend it in place where it can (avoiding the
/// malloc-new + memcpy + free-old churn — and the transient old+new 2× peak —
/// the collection grow paths used to emit). `ptr` may be null, in which case
/// this is exactly `karac_alloc_or_panic(size)` (C guarantees
/// `realloc(NULL, n) == malloc(n)`); the grow codegen relies on that for the
/// first growth of an empty buffer. On OOM the original buffer is left intact
/// (per C), but since the panicking contract aborts there is no recovery path
/// to observe it — the same lean raw-`write(2)` diagnostic + abort as
/// `karac_alloc_or_panic`. **Never** call this on a non-heap pointer (a string
/// literal's rodata view); the String grow path guards that with a `cap > 0`
/// check and takes a fresh malloc+copy for the `cap == 0` static/null case.
#[no_mangle]
pub extern "C" fn karac_realloc_or_panic(ptr: *mut u8, size: usize) -> *mut u8 {
    // `realloc(NULL, n) == malloc(n)` (C11 7.22.3.5) — delegate the null case
    // to the malloc wrapper so a first-growth / exact-reserve allocation is
    // eligible for the recycling cache below. Same ceiling check, same
    // OOM-abort, so behaviour is unchanged; only the allocation source can
    // differ (parked buffer instead of fresh pages).
    if ptr.is_null() {
        return karac_alloc_or_panic(size);
    }
    // Same `KARAC_MAX_ALLOC_BYTES` ceiling as the malloc wrappers — the grow
    // path must uphold the identical `cap * elem_size` bound or the codegen
    // `!range` len-load invariant breaks on the first oversized grow.
    if size as u64 > KARAC_MAX_ALLOC_BYTES {
        crate::mir::alloc_failure("out of memory")
    }
    let n = if size == 0 { 1 } else { size };
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    if n <= SMALL_REALLOC_MAX {
        let old = unsafe { buf_cache::usable_size(ptr) };
        if old <= SMALL_REALLOC_MAX {
            return small_realloc(ptr, old, n);
        }
    }
    let p = unsafe { realloc(ptr, n) };
    if p.is_null() {
        crate::mir::alloc_failure("out of memory")
    }
    p
}

/// Buffers at or below this size take the [`small_realloc`] path instead of
/// libc `realloc`. Sized to glibc's default `tcache_max` (1032 bytes, i.e. the
/// largest chunk the per-thread cache serves) rounded down to a power of two:
/// the whole point is that BOTH the new allocation and the old release land in
/// tcache, so neither touches the arena.
#[cfg(any(target_os = "macos", target_os = "linux"))]
const SMALL_REALLOC_MAX: usize = 1024;

/// A small resize served as `malloc` + copy + `free` rather than `realloc`.
///
/// **This is a concurrency fix, not a micro-optimisation** (B-2026-08-20-9).
/// glibc's `malloc`/`free` short-circuit into the per-thread tcache for chunks
/// up to `tcache_max` and never touch an arena mutex. `realloc` has NO tcache
/// path: `__libc_realloc` locks `arena_for_chunk(ptr)` unconditionally. So an
/// auto-par loop whose body grows a fresh Vec/String per iteration — the
/// `Vec.new()` + push chain, cap 1 → 2 → 4 → … — puts every worker thread on
/// the same arena mutex, while the identical sequential program takes no lock
/// at all. Measured on a 4-core Linux box, a 1M-iteration reduction whose body
/// pushes ~15 elements into a fresh `Vec[char]`: 0.11 s sequential vs 0.55 s
/// auto-par (a 5× PESSIMIZATION, system time 0.00 s → 0.57 s, ~99 % of it futex
/// waits in `__lll_lock_wait_private` under `realloc`). With this path: 0.035 s
/// auto-par — 3.1× FASTER than sequential, system time back to 0.00 s.
///
/// The copy is bounded by `min(old, new)`, which is within both blocks, so a
/// shrink is as safe as a grow. Sequential cost is a wash (measured 0.11 s →
/// 0.11–0.12 s on the same probe): for a chunk this small glibc's `realloc`
/// usually cannot extend in place either, so it was already doing this copy
/// internally — just behind the lock.
///
/// Uses plain libc `free`, not [`karac_free_buf`]: `realloc`'s internal release
/// never fed the cache's small-churn bookkeeping either, so this keeps the
/// `malloc_trim` compensation decision exactly where it was.
///
/// Both halves go through the per-thread lists ([`small`]) when they are
/// on. On macOS xzone malloc contends at two and three threads, and a Vec
/// grown from empty passes through here several times a build
/// (B-2026-11-01-17); on Linux a list is deeper than glibc's seven-chunk
/// tcache (B-2026-11-11-42).
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn small_realloc(ptr: *mut u8, old: usize, new: usize) -> *mut u8 {
    extern "C" {
        fn free(ptr: *mut core::ffi::c_void);
    }
    // The lists exist on glibc and macOS only; musl takes `malloc`.
    #[cfg(any(all(target_os = "linux", target_env = "gnu"), target_os = "macos"))]
    let kept = small::take(new);
    #[cfg(not(any(all(target_os = "linux", target_env = "gnu"), target_os = "macos")))]
    let kept: *mut u8 = std::ptr::null_mut();
    let fresh = if kept.is_null() {
        unsafe { malloc(new) }
    } else {
        kept
    };
    if fresh.is_null() {
        crate::mir::alloc_failure("out of memory")
    }
    let copy = if old < new { old } else { new };
    // Safety: `copy <= old` bytes are owned by `ptr` (allocator ground truth)
    // and `copy <= new` bytes by `fresh`; the two blocks are distinct.
    unsafe {
        std::ptr::copy_nonoverlapping(ptr, fresh, copy);
        #[cfg(any(all(target_os = "linux", target_env = "gnu"), target_os = "macos"))]
        if small::put_sized(ptr, old) {
            return fresh;
        }
        free(ptr as *mut core::ffi::c_void);
    }
    fresh
}

/// Panicking **zeroed** allocation — the `calloc` counterpart of
/// [`karac_alloc_or_panic`]. Allocates `count * size` bytes, all initialised to
/// zero, and aborts on OOM. This is the runtime half of the `Vec.filled(n, 0)`
/// codegen fast path: it matches rust's `vec![0; n]` (`__rust_alloc_zeroed`),
/// which the OS can serve from lazily-zeroed pages — strictly cheaper than the
/// `malloc + memset`/store-loop the general fill path emits (B-2026-07-08-7).
///
/// Taking `(count, size)` rather than a pre-multiplied byte count is deliberate:
/// `calloc` performs the `count * size` multiply with a built-in overflow check
/// (returning null on overflow), so an oversized request fails cleanly through
/// the shared OOM-abort path instead of wrapping around to a tiny allocation.
#[no_mangle]
pub extern "C" fn karac_alloc_zeroed_or_panic(count: usize, size: usize) -> *mut u8 {
    // Normalise a zero-byte request to one element so a successful allocation is
    // always a unique non-null pointer (same discipline as the fallible malloc
    // wrapper); `calloc(0, _)`/`calloc(_, 0)` may legitimately return null.
    let (count, size) = if count == 0 || size == 0 {
        (1, 1)
    } else {
        (count, size)
    };
    // `calloc` already refuses a wrapping `count * size`, but the total must
    // also respect the `KARAC_MAX_ALLOC_BYTES` ceiling (see the const's
    // invariant note) — a non-wrapping product beyond it must fail the same
    // way, not reach the allocator.
    let total = match (count as u64).checked_mul(size as u64) {
        Some(total) if total <= KARAC_MAX_ALLOC_BYTES => total as usize,
        _ => crate::mir::alloc_failure("out of memory"),
    };
    // A large zeroed buffer is served from the recycling cache too, zeroed by
    // hand (B-2026-10-03-48). `karac_free_buf` parks every large Vec buffer it can,
    // so before this a `vec![0; n]` rebuilt in a loop parked its first two
    // buffers, never took them back, and paid a fresh calloc each round: the
    // parked pages were pure retained memory (16 MB of an 8 MB kernel's
    // 25 MB peak). Zeroing a parked buffer touches pages that are already
    // mapped, which is what the cache is for; calloc's lazily-zeroed pages
    // only win when most of the buffer is never written.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    if total >= BUF_CACHE_MIN_BYTES && buf_cache::enabled() {
        let p = buf_cache::take(total);
        if !p.is_null() {
            // Safety: a cache hit owns at least `total` usable bytes (`take`
            // checks the allocator's own usable size against the request).
            unsafe { std::ptr::write_bytes(p, 0, total) };
            return p;
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let _ = total; // no cache on this platform
    let p = unsafe { calloc(count, size) };
    if p.is_null() {
        crate::mir::alloc_failure("out of memory")
    }
    p
}

// ── Large-buffer recycling cache (phase-10 · allocator buffer recycling) ──
//
// Fresh multi-megabyte Vec buffers allocated in a loop pay vm_allocate +
// first-touch page faults every iteration — and under parallel writers that
// fault storm serializes on the kernel VM lock (the GPU-SLIP-4g finding: the
// fresh-buffer LBM kata spent ~115 ms/run in faults that manual buffer reuse
// eliminated). This cache makes the reuse idiom transparent: codegen routes
// Vec/String buffer releases through [`karac_free_buf`], large buffers park
// here still mapped, and the next big-enough allocation gets its pages back
// fault-free through `karac_alloc_fallible`.
//
// Soundness rests on one property: every cached pointer is a live malloc
// allocation whose USABLE size — per the platform allocator (`malloc_size` /
// `malloc_usable_size`), not the caller's word — was recorded at insert, and
// a hit is only served when `usable >= requested`. A free-site hint that
// mis-states the logical size can therefore cost a recycling opportunity,
// never correctness. Routing is opportunistic for the same reason: free
// sites still calling libc `free` and allocation sites still calling
// `malloc` mix freely with routed ones — everything is malloc-backed either
// way, in both directions.
//
// Platform gate: the cache needs the allocator's usable-size query, so it is
// compiled for macOS + Linux only; elsewhere (wasm32, Windows) the entry
// points degrade to plain `free`/`malloc`.

/// Buffers below this stay on the plain `free`/`malloc` path. Page-fault
/// amortization only matters at multi-MB sizes, and small hot frees (String
/// churn) must not pay a cache lock or an allocator usable-size lookup.
#[cfg(any(target_os = "macos", target_os = "linux"))]
const BUF_CACHE_MIN_BYTES: usize = 1 << 20; // 1 MiB

#[cfg(any(target_os = "macos", target_os = "linux"))]
mod buf_cache {
    use super::BUF_CACHE_MIN_BYTES;
    use core::sync::atomic::{AtomicU8, Ordering};

    // NO `std::sync` / `std::env` in here. Everything in this module is
    // transitively reachable from the force-kept hot-path symbols
    // (`karac_free_buf`, `karac_alloc_fallible`), and OnceLock / Mutex /
    // `env::var_os` all carry latent panic paths that anchor the ~250 KB
    // std panic/IO `__TEXT` cluster onto EVERY Vec/String binary — the
    // B-2026-06-11-8 class, re-caught for this module by
    // `e2e_vec_binary_stays_lean_no_heavy_runtime_floor` (33 KB → 285 KB).
    // Same discipline as `fatal`: libc `getenv`, hand-rolled tri-state
    // once, and a raw CAS spinlock (held for a 16-slot scan, ~ns; the
    // guarded ops are rare multi-MB alloc/free events).

    /// Total slot count — the working set this serves is a handful of large
    /// buffers (ping-pong grid pairs, per-connection buffers), not a general
    /// allocator tier.
    const SLOTS: usize = 16;
    /// Aggregate ceiling on parked bytes: bounds RSS retention on
    /// memory-tight hosts. `KARAC_BUF_CACHE=0` disables parking entirely.
    const MAX_TOTAL: usize = 128 << 20; // 128 MiB
    /// Per size-bracket slot cap (brackets = `ilog2(usable)`): a third
    /// same-size buffer is freed, not parked, so one shape can't squat the
    /// whole cache.
    const BRACKET_SLOTS: usize = 2;

    extern "C" {
        /// The platform allocator's usable-size query — ground truth for how
        /// many bytes a malloc pointer really owns.
        #[cfg_attr(target_os = "macos", link_name = "malloc_size")]
        #[cfg_attr(target_os = "linux", link_name = "malloc_usable_size")]
        fn platform_malloc_usable(ptr: *const core::ffi::c_void) -> usize;
    }

    /// The same query, for the parent module's small-realloc path. Lock-free
    /// on both platforms (it reads the chunk header), so the hot grow path can
    /// afford it. Safety: `ptr` must be a live pointer from this allocator.
    pub(super) unsafe fn usable_size(ptr: *const u8) -> usize {
        unsafe { platform_malloc_usable(ptr as *const core::ffi::c_void) }
    }

    // glibc only. `target_env = "gnu"` (not merely `target_os = "linux"`)
    // because musl does not provide `malloc_trim`, and CI builds this crate
    // under `rust:alpine`. See `put` for why the park path calls it.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    extern "C" {
        fn malloc_trim(pad: usize) -> i32;
    }

    /// Free arena bytes `malloc_trim` may leave unreleased at the top of the
    /// heap. See the call site in [`put`].
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    const TRIM_PAD: usize = 64 << 20;

    /// Set by the small-buffer fast path in [`super::karac_free_buf`] to record
    /// that the program has been doing ordinary small-allocation work. Read and
    /// cleared by [`put`], so the `malloc_trim` compensation is paid only when
    /// there is small-chunk churn for glibc to consolidate — a pure
    /// large-buffer ping-pong (the shape the cache exists for) never pays it.
    ///
    /// Load-then-store, never an unconditional store: after the first set the
    /// line stays shared-clean, so the multi-threaded hot path does not
    /// ping-pong a cacheline. The park side uses `swap` — an RMW, but parks are
    /// rare multi-MB events.
    pub(super) static SMALL_CHURN: AtomicU8 = AtomicU8::new(0);

    /// Hot path — keep this to one relaxed load in the common (already-set)
    /// case. See [`SMALL_CHURN`].
    pub(super) fn note_small_free() {
        if SMALL_CHURN.load(Ordering::Relaxed) == 0 {
            SMALL_CHURN.store(1, Ordering::Relaxed);
        }
    }

    #[derive(Clone, Copy)]
    struct Slot {
        /// Parked buffer address (`0` = empty slot). Stored as `usize` only
        /// for `const`-init; leak scanners (LSan, macOS `leaks`) read roots
        /// conservatively by bit pattern, so parked buffers still count as
        /// reachable-from-global, not leaked.
        ptr: usize,
        usable: usize,
    }

    struct Cache {
        slots: [Slot; SLOTS],
        total: usize,
    }

    struct SpinLocked {
        lock: AtomicU8,
        cache: core::cell::UnsafeCell<Cache>,
    }
    // Safety: `cache` is only touched between a successful CAS on `lock`
    // and the release store — a critical section with Acquire/Release
    // ordering.
    unsafe impl Sync for SpinLocked {}

    static CACHE: SpinLocked = SpinLocked {
        lock: AtomicU8::new(0),
        cache: core::cell::UnsafeCell::new(Cache {
            slots: [Slot { ptr: 0, usable: 0 }; SLOTS],
            total: 0,
        }),
    };

    /// Run `f` with the cache locked. Plain CAS spin — the critical
    /// sections are a bounded 16-slot scan.
    fn with_cache<R>(f: impl FnOnce(&mut Cache) -> R) -> R {
        while CACHE
            .lock
            .compare_exchange_weak(0, 1, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
        let r = f(unsafe { &mut *CACHE.cache.get() });
        CACHE.lock.store(0, Ordering::Release);
        r
    }

    /// Panic-free env-flag read: 0 = unknown, 1 = yes, 2 = no. libc
    /// `getenv`, not `std::env` (see the module-head no-std-sync note).
    fn env_flag(state: &AtomicU8, name: &[u8], default_on: bool) -> bool {
        match state.load(Ordering::Relaxed) {
            1 => return true,
            2 => return false,
            _ => {}
        }
        extern "C" {
            fn getenv(name: *const u8) -> *const u8;
        }
        // (callers pass NUL-terminated literals; no assert — this module
        // links zero panic paths, even debug-only ones.)
        let v = unsafe { getenv(name.as_ptr()) };
        let on = if v.is_null() {
            default_on
        } else {
            // set: "0" means off when default-on; "1" means on when
            // default-off; anything else keeps the default.
            let b0 = unsafe { *v };
            let b1 = if b0 != 0 { unsafe { *v.add(1) } } else { 1 };
            if default_on {
                !(b0 == b'0' && b1 == 0)
            } else {
                b0 == b'1' && b1 == 0
            }
        };
        state.store(if on { 1 } else { 2 }, Ordering::Relaxed);
        on
    }

    pub(super) fn enabled() -> bool {
        static ENABLED: AtomicU8 = AtomicU8::new(0);
        env_flag(&ENABLED, b"KARAC_BUF_CACHE\0", true)
    }

    /// `KARAC_BUF_CACHE_STATS=1` — print hit/miss/park/reject counters to
    /// stderr at process exit. Diagnostic only (atexit + atomics); the
    /// counters are dead weight otherwise (relaxed increments on the
    /// large-buffer path only, never on the small-free fast path).
    pub(super) mod stats {
        use core::sync::atomic::{AtomicU64, AtomicU8, Ordering::Relaxed};

        pub static TAKE_HIT: AtomicU64 = AtomicU64::new(0);
        pub static TAKE_MISS: AtomicU64 = AtomicU64::new(0);
        pub static PUT_PARKED: AtomicU64 = AtomicU64::new(0);
        pub static PUT_REJECTED: AtomicU64 = AtomicU64::new(0);
        /// Summed `usable` bytes over parked buffers. With PUT_PARKED this
        /// gives the mean parked size, which is what identifies WHICH buffer
        /// a program is recycling (B-2026-07-30-4 diagnosis).
        pub static PUT_BYTES: AtomicU64 = AtomicU64::new(0);

        pub fn on() -> bool {
            static ON: AtomicU8 = AtomicU8::new(0);
            let first = ON.load(Relaxed) == 0;
            let on = super::env_flag(&ON, b"KARAC_BUF_CACHE_STATS\0", false);
            if on && first {
                // Hand-rolled, PANIC-FREE formatting into a stack buffer +
                // raw `write_stderr`. Not `format!`, and not even
                // `fatal::eprint_fmt` — the `core::fmt::Write` machinery
                // carries a `slice_index_fail` panic path, and ANY panic
                // path reachable from the force-kept hot symbols links
                // `rust_begin_unwind` → the ~250 KB std panic/backtrace
                // cluster onto every Vec binary (B-2026-06-11-8 class;
                // `-why_live` chain: karac_alloc_or_panic → take → dump →
                // StackMsg::write_str → slice_index_fail → panic_fmt).
                // Caught by e2e_vec_binary_stays_lean_no_heavy_runtime_floor.
                extern "C" fn dump() {
                    use core::sync::atomic::Ordering::Relaxed;
                    let mut buf = [0u8; 224];
                    let mut pos = 0usize;
                    fn put(buf: &mut [u8; 224], pos: &mut usize, bytes: &[u8]) {
                        for &b in bytes {
                            if let Some(slot) = buf.get_mut(*pos) {
                                *slot = b;
                                *pos += 1;
                            }
                        }
                    }
                    fn put_u64(buf: &mut [u8; 224], pos: &mut usize, mut v: u64) {
                        let mut tmp = [0u8; 20];
                        let mut n = 0usize;
                        loop {
                            if let Some(d) = tmp.get_mut(n) {
                                *d = b'0' + (v % 10) as u8;
                                n += 1;
                            }
                            v /= 10;
                            if v == 0 {
                                break;
                            }
                        }
                        while n > 0 {
                            n -= 1;
                            if let Some(&d) = tmp.get(n) {
                                put(buf, pos, &[d]);
                            }
                        }
                    }
                    put(&mut buf, &mut pos, b"karac-buf-cache: take hit=");
                    put_u64(&mut buf, &mut pos, super::stats::TAKE_HIT.load(Relaxed));
                    put(&mut buf, &mut pos, b" miss=");
                    put_u64(&mut buf, &mut pos, super::stats::TAKE_MISS.load(Relaxed));
                    put(&mut buf, &mut pos, b" | put parked=");
                    put_u64(&mut buf, &mut pos, super::stats::PUT_PARKED.load(Relaxed));
                    put(&mut buf, &mut pos, b" rejected=");
                    put_u64(&mut buf, &mut pos, super::stats::PUT_REJECTED.load(Relaxed));
                    put(&mut buf, &mut pos, b" parked_bytes=");
                    put_u64(&mut buf, &mut pos, super::stats::PUT_BYTES.load(Relaxed));
                    put(&mut buf, &mut pos, b"\n");
                    crate::fatal::write_stderr(buf.get(..pos).unwrap_or(&[]));
                }
                extern "C" {
                    fn atexit(f: extern "C" fn()) -> i32;
                }
                unsafe { atexit(dump) };
            }
            on
        }

        pub fn bump(c: &AtomicU64) {
            if on() {
                c.fetch_add(1, Relaxed);
            }
        }

        pub fn add(c: &AtomicU64, v: u64) {
            if on() {
                c.fetch_add(v, Relaxed);
            }
        }
    }

    /// Best-fit take: the smallest parked buffer with `usable >= size`, and
    /// `usable <= 2 * size` so a small request can't drain a huge buffer
    /// (waste guard — the pow2-bracket discipline in miss/hit form). Null on
    /// miss; on a hit the pages come back still mapped, which is the whole
    /// point.
    pub(super) fn take(size: usize) -> *mut u8 {
        let got = with_cache(|c| {
            // NB: no slice indexing / ilog2 / arithmetic that can panic
            // anywhere in this module — a single core panic path here
            // references the std panicking+backtrace cluster and re-anchors
            // ~250 KB onto every Vec binary (see the module-head note).
            let mut best: Option<(usize, usize)> = None; // (slot idx, usable)
            for (i, s) in c.slots.iter().enumerate() {
                if s.ptr != 0
                    && s.usable >= size
                    && s.usable <= size.saturating_mul(2)
                    && best.is_none_or(|(_, bu)| s.usable < bu)
                {
                    best = Some((i, s.usable));
                }
            }
            match best {
                Some((i, _)) => match c.slots.get_mut(i) {
                    Some(slot) => {
                        let s = *slot;
                        *slot = Slot { ptr: 0, usable: 0 };
                        c.total = c.total.saturating_sub(s.usable);
                        s.ptr as *mut u8
                    }
                    None => core::ptr::null_mut(),
                },
                None => core::ptr::null_mut(),
            }
        });
        if got.is_null() {
            stats::bump(&stats::TAKE_MISS);
        } else {
            stats::bump(&stats::TAKE_HIT);
        }
        got
    }

    /// Park `ptr`. Returns `false` when the buffer doesn't qualify (too
    /// small by ground truth, cache full, bracket full, or total cap hit) —
    /// the caller then frees it normally.
    pub(super) fn put(ptr: *mut u8) -> bool {
        let usable = unsafe { platform_malloc_usable(ptr as *const _) };
        let parked = usable >= BUF_CACHE_MIN_BYTES
            && with_cache(|c| {
                if c.total.saturating_add(usable) > MAX_TOTAL {
                    return false;
                }
                // Panic-free ilog2 (usable >= 1 MiB here, but `ilog2()`
                // carries a zero-panic path that must not be linked).
                let bracket = usize::BITS - 1 - usable.leading_zeros();
                let mut empty: Option<usize> = None;
                let mut in_bracket = 0usize;
                for (i, s) in c.slots.iter().enumerate() {
                    if s.ptr == 0 {
                        if empty.is_none() {
                            empty = Some(i);
                        }
                    } else if usize::BITS - 1 - s.usable.leading_zeros() == bracket {
                        in_bracket = in_bracket.saturating_add(1);
                    }
                }
                if in_bracket >= BRACKET_SLOTS {
                    return false;
                }
                let Some(slot) = empty.and_then(|i| c.slots.get_mut(i)) else {
                    return false;
                };
                *slot = Slot {
                    ptr: ptr as usize,
                    usable,
                };
                c.total = c.total.saturating_add(usable);
                true
            });
        if parked {
            stats::bump(&stats::PUT_PARKED);
            stats::add(&stats::PUT_BYTES, usable as u64);
            // B-2026-07-30-4. Parking withholds a multi-MB chunk that the
            // program just finished with. Measured consequence on glibc: the
            // program's SUBSEQUENT SMALL allocations get dramatically slower —
            // the #3629 sieve's ~1e6 small allocs per round go 5.28 s -> 11.39 s
            // (2.15x) purely from holding the 24 MB outer buffer instead of
            // freeing it. The effect is not kara-specific: a pure-C mirror that
            // retains the same array across iterations reproduces it at 1.82x,
            // so it is a property of the allocator, not of this cache.
            //
            // `malloc_trim` asks glibc for the consolidation housekeeping that
            // a large `free` would have prompted, which recovers the loss and
            // then some (build 11.39 -> 6.96 s, inner-buffer frees 3.04 ->
            // 0.83 s). It runs once per PARK — a rare, multi-MB event, never on
            // the small-alloc fast path — and deliberately AFTER the spinlock is
            // released, so glibc's arena lock is never taken while holding ours.
            //
            // Not a tunable substitute: `MALLOC_MMAP_THRESHOLD_` /
            // `MALLOC_TRIM_THRESHOLD_` were both measured and change nothing
            // here (bigbuf stays at ~2.1 s with the cache off either way).
            //
            // Gated on SMALL_CHURN so the compensation is paid only by programs
            // that actually interleave small allocations with the parked
            // buffer. An unconditional trim costs the pure large-buffer
            // ping-pong ~30% (306 -> 398 ms on bigbuf) for no benefit, since
            // there are no small chunks to consolidate.
            //
            // `TRIM_PAD` (not 0) keeps that much free arena at the top rather
            // than returning it to the kernel: the consolidation is what fixes
            // the small-alloc path, while releasing the pages only buys a
            // re-fault storm on the next round (measured: pad 0 pushed the
            // sieve's system time 0.04 s -> 1.17 s).
            #[cfg(all(target_os = "linux", target_env = "gnu"))]
            if SMALL_CHURN.swap(0, Ordering::Relaxed) != 0 {
                unsafe {
                    malloc_trim(TRIM_PAD);
                }
            }
        } else {
            stats::bump(&stats::PUT_REJECTED);
        }
        parked
    }

    /// Test-only: release every parked buffer back to libc and report how
    /// many slots were occupied. Serializes test interference on the global
    /// cache (tests take `TEST_LOCK` around their whole body).
    #[cfg(test)]
    pub(super) fn drain_for_test() -> usize {
        extern "C" {
            fn free(ptr: *mut core::ffi::c_void);
        }
        with_cache(|c| {
            let mut n = 0;
            for s in c.slots.iter_mut() {
                if s.ptr != 0 {
                    unsafe { free(s.ptr as *mut core::ffi::c_void) };
                    *s = Slot { ptr: 0, usable: 0 };
                    n += 1;
                }
            }
            c.total = 0;
            n
        })
    }
}

/// Recycling-aware buffer release — the free-side counterpart of the cache
/// hook in [`karac_alloc_fallible`]. Codegen routes Vec/String data-buffer
/// frees here instead of libc `free` (scope-exit cleanup, overwrite-free,
/// and the synthesized drop fns).
///
/// `bytes_hint` is the logical buffer size when the emitting site knows it
/// (`cap * elem_size`), or `0` for "unknown — ask the allocator". A positive
/// hint below the cache threshold short-circuits straight to `free` without
/// taking the lock or querying the allocator, which keeps small hot frees at
/// libc cost; the hint is never trusted for sizing (see the cache's
/// soundness note). Null is a no-op, matching `free(NULL)`.
#[no_mangle]
pub extern "C" fn karac_free_buf(ptr: *mut u8, bytes_hint: usize) {
    if ptr.is_null() {
        return;
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    if bytes_hint != 0 && bytes_hint < BUF_CACHE_MIN_BYTES {
        // Small-buffer fast path — unchanged (straight to `free`, no lock, no
        // allocator query), plus the one relaxed load that records small-chunk
        // churn for the park-side `malloc_trim` decision (B-2026-07-30-4).
        buf_cache::note_small_free();
        #[cfg(any(target_env = "gnu", target_os = "macos"))]
        if small::put(ptr) {
            return;
        }
    } else if buf_cache::enabled() && buf_cache::put(ptr) {
        return;
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let _ = bytes_hint;
    extern "C" {
        fn free(ptr: *mut core::ffi::c_void);
    }
    unsafe { free(ptr as *mut core::ffi::c_void) }
}

#[cfg(test)]
mod tests {
    use super::*;

    // These tests intentionally leak the small allocations — declaring a
    // `free` shim here would clash with the crate's existing `free` extern
    // (signature redeclaration), and a few leaked bytes in a unit test that
    // exits immediately is harmless.

    #[test]
    fn fallible_small_alloc_is_non_null() {
        assert!(!karac_alloc_fallible(64).is_null());
    }

    #[test]
    fn fallible_zero_size_is_non_null() {
        // A zero-size request must still yield a usable non-null pointer.
        assert!(!karac_alloc_fallible(0).is_null());
    }

    #[test]
    fn or_panic_returns_non_null_on_success() {
        assert!(!karac_alloc_or_panic(128).is_null());
    }

    #[test]
    fn zeroed_or_panic_is_non_null_and_zeroed() {
        let p = karac_alloc_zeroed_or_panic(16, 8);
        assert!(!p.is_null());
        // All 16 * 8 bytes must be zero — the whole point of the calloc path.
        let all_zero = (0..16 * 8).all(|i| unsafe { *p.add(i) } == 0);
        assert!(all_zero);
    }

    #[test]
    fn zeroed_or_panic_zero_dims_are_non_null() {
        // A degenerate 0-count / 0-size request must still yield a usable pointer.
        assert!(!karac_alloc_zeroed_or_panic(0, 8).is_null());
        assert!(!karac_alloc_zeroed_or_panic(16, 0).is_null());
    }

    // ── small-realloc path (B-2026-08-20-9) ──
    //
    // These pin CONTENT PRESERVATION, which is the only thing the caller can
    // observe: whether a given resize took `malloc`+copy+`free` or libc
    // `realloc` is deliberately invisible. The win it exists for is a
    // concurrency property (no arena lock under auto-par fan-out) and is
    // measured in the ledger row, not asserted here — a timing assertion would
    // be flaky in CI without catching anything a content check misses.

    /// Fill `n` bytes with a position-derived pattern, then verify them back.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn fill(p: *mut u8, n: usize) {
        for i in 0..n {
            unsafe { *p.add(i) = (i % 251) as u8 };
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn check(p: *const u8, n: usize) -> bool {
        (0..n).all(|i| unsafe { *p.add(i) } == (i % 251) as u8)
    }

    // ── per-thread small-chunk lists (B-2026-10-28-15) ──

    /// A chunk `karac_free` keeps comes back for a request its size fits,
    /// and not for one it does not; past the lists' size it goes to `free`.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn small_lists_hand_a_freed_chunk_back_for_its_size() {
        small::start_for_tests();
        let p = karac_malloc(40);
        assert!(!p.is_null());
        // glibc may hand back a larger, unsplittable chunk than the
        // requested 40 bytes. The cache correctly keys its list by the
        // actual usable size, not the size we asked malloc for.
        let usable = unsafe { buf_cache::usable_size(p) };
        assert!((40..=small::MAX).contains(&usable));
        // A reused harness thread may have a full list for that actual
        // size. Drain it before freeing p, so the list must keep p rather
        // than send it to libc.
        let mut drained = Vec::with_capacity(128);
        loop {
            let c = small::take(usable);
            if c.is_null() {
                break;
            }
            drained.push(c);
        }
        karac_free(p);
        // On glibc, a chunk of this usable size serves requests in the
        // last eight bytes of its size class (e.g. 33..=40).
        assert_eq!(small::take(usable - 7), p);
        karac_free(p);
        let q = karac_malloc(usable + 1);
        assert_ne!(q, p);
        assert_eq!(small::take(usable), p);
        let big = karac_malloc(small::MAX + 1);
        karac_free(big);
        assert!(small::take(small::MAX + 1).is_null());
        karac_free(p);
        karac_free(q);
        for c in drained {
            karac_free(c);
        }
    }

    /// A small resize keeps the old chunk on the lists for the next request
    /// its size fits, on Linux as on macOS (B-2026-11-11-42).
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn a_small_resize_keeps_the_old_chunk_on_the_lists() {
        small::start_for_tests();
        let p = karac_malloc(100);
        assert!(!p.is_null());
        let usable = unsafe { buf_cache::usable_size(p) };
        assert!((100..200).contains(&usable));
        let mut drained = Vec::with_capacity(128);
        loop {
            let c = small::take(usable);
            if c.is_null() {
                break;
            }
            drained.push(c);
        }
        unsafe { *p = 7 };
        let q = karac_realloc_or_panic(p, 200);
        assert_ne!(q, p);
        assert_eq!(unsafe { *q }, 7);
        // From the list itself, not from glibc's tcache, which would hand
        // p back to a malloc as well. Use the old chunk's actual class.
        assert_eq!(small::take(usable), p);
        karac_free(p);
        karac_free(q);
        for c in drained {
            karac_free(c);
        }
    }

    /// The macOS lists key a chunk by `malloc_size`: a freed chunk serves a
    /// request of its usable size, not a larger one, and a request past
    /// the lists goes to `malloc` (B-2026-11-01-17).
    #[cfg(target_os = "macos")]
    #[test]
    fn small_lists_key_a_chunk_by_its_usable_size_on_macos() {
        small::start_for_tests();
        let p = karac_malloc(40);
        // The list it goes on serves this many bytes.
        let fits = unsafe { buf_cache::usable_size(p) } & !15;
        assert!(fits >= 32);
        karac_free(p);
        assert!(small::take(fits + 16) != p);
        assert_eq!(karac_malloc(fits), p);
        let big = karac_malloc(small::MAX + 1);
        karac_free(big);
        assert!(small::take(small::MAX + 1).is_null());
        karac_free(p);
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn small_realloc_grow_preserves_bytes() {
        // The Vec/String growth chain this path exists for: 1 → 2 → 4 → …,
        // every step at or below the threshold. Every byte written before a
        // step must survive it.
        let mut cap = 8usize;
        let mut p = karac_alloc_or_panic(cap);
        fill(p, cap);
        while cap < SMALL_REALLOC_MAX {
            let next = cap * 2;
            p = karac_realloc_or_panic(p, next);
            assert!(!p.is_null());
            assert!(check(p, cap), "grow {cap} -> {next} lost the old bytes");
            fill(p, next);
            cap = next;
        }
        karac_free_buf(p, cap);
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn small_realloc_shrink_keeps_the_surviving_prefix() {
        // A shrink copies `new`, not `old` — reading `old` bytes out of the
        // smaller destination would be the obvious way to get this wrong.
        let p = karac_alloc_or_panic(512);
        fill(p, 512);
        let q = karac_realloc_or_panic(p, 64);
        assert!(!q.is_null());
        assert!(check(q, 64), "shrink lost the surviving prefix");
        karac_free_buf(q, 64);
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn realloc_across_the_threshold_preserves_bytes() {
        // Straddling the boundary in both directions: a request ABOVE the
        // threshold delegates to libc `realloc`, and a block whose allocator
        // usable size is above it does too even when the request is small.
        // Both must be as content-preserving as the small path.
        let p = karac_alloc_or_panic(SMALL_REALLOC_MAX);
        fill(p, SMALL_REALLOC_MAX);
        let q = karac_realloc_or_panic(p, SMALL_REALLOC_MAX * 4);
        assert!(check(q, SMALL_REALLOC_MAX), "small -> large lost bytes");
        let r = karac_realloc_or_panic(q, 32);
        assert!(check(r, 32), "large -> small lost the surviving prefix");
        karac_free_buf(r, 32);
    }

    // The OVER-ALIGNED pair (B-2026-08-31-24) had no unit coverage at all
    // until B-2026-09-01-45 split it into per-platform arms. These are
    // POSIX-only on purpose: the Windows arm is a diagnosed abort (no
    // `free`-compatible aligned allocator exists in the MSVC CRT), so running
    // them there would kill the test process rather than fail an assertion.
    #[cfg(not(windows))]
    #[test]
    fn aligned_or_panic_honors_an_over_alignment() {
        // 32 and 64 both exceed `malloc`'s 16-byte guarantee, so both take the
        // aligned path proper rather than the pass-through below.
        for align in [32usize, 64, 128] {
            let p = karac_alloc_aligned_or_panic(200, align);
            assert!(!p.is_null(), "aligned alloc returned null at {align}");
            assert!(
                (p as usize).is_multiple_of(align),
                "alignment {align} not honored: {p:?}"
            );
            karac_free_buf(p, 0);
        }
    }

    #[cfg(not(windows))]
    #[test]
    fn aligned_or_panic_passes_through_at_or_under_the_malloc_guarantee() {
        // At or under the guarantee the request must reach the ORDINARY
        // allocator — that is what keeps the recycling buffer cache on the hot
        // path for every non-SIMD element type.
        let p = karac_alloc_aligned_or_panic(64, KARAC_MALLOC_GUARANTEED_ALIGN);
        assert!(!p.is_null());
        assert!((p as usize).is_multiple_of(KARAC_MALLOC_GUARANTEED_ALIGN));
        karac_free_buf(p, 64);
    }

    #[cfg(not(windows))]
    #[test]
    fn aligned_realloc_preserves_bytes_and_keeps_the_alignment() {
        // The grow twin reallocs first and only re-aligns when the result came
        // back short of the requested alignment. Either way the caller must see
        // its bytes AND its alignment — the second is the half a plain
        // `realloc` silently drops.
        // Several sizes, not one: a plain `realloc` returns a pointer that
        // HAPPENS to be 64-aligned for a 4 KiB request on glibc, so a
        // single-size version of this test passes even with the aligned path
        // short-circuited to `malloc` — i.e. it cannot fail, which makes it no
        // guard at all. Sizes just off a power of two keep the result in the
        // ordinary 16-aligned bins where the difference is observable.
        let align = 128usize;
        for new_size in [200usize, 300, 700, 1500, 3000] {
            let p = karac_alloc_aligned_or_panic(100, align);
            fill(p, 100);
            let q = karac_realloc_aligned_or_panic(p, new_size, align);
            assert!(!q.is_null());
            assert!(
                (q as usize).is_multiple_of(align),
                "grown buffer lost its alignment at {new_size}: {q:?}"
            );
            assert!(check(q, 100), "grown buffer lost its bytes at {new_size}");
            karac_free_buf(q, 0);
        }
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn fallible_beyond_cap_is_null() {
        // One past KARAC_MAX_ALLOC_BYTES is refused up front (null, no
        // allocator call) — the invariant the codegen `!range` len-load
        // annotation rests on.
        assert!(karac_alloc_fallible((KARAC_MAX_ALLOC_BYTES + 1) as usize).is_null());
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn fallible_at_cap_reaches_allocator() {
        // Exactly at the cap the guard passes; the request then fails in the
        // allocator itself (no machine can satisfy 2^61 - 1 bytes), which is
        // the same null the caller handles. Pin only that it does not panic.
        let _ = karac_alloc_fallible(KARAC_MAX_ALLOC_BYTES as usize);
    }
}

/// Recycling-cache tests. The cache is process-global, so every test here
/// serializes on `cache_lock()` and drains before AND after its body —
/// without that, parallel test threads see each other's parked buffers.
#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod buf_cache_tests {
    use super::*;
    use std::sync::{Mutex, MutexGuard};

    fn cache_lock() -> MutexGuard<'static, ()> {
        static LOCK: Mutex<()> = Mutex::new(());
        let g = LOCK.lock().unwrap_or_else(|p| p.into_inner());
        buf_cache::drain_for_test();
        g
    }

    const MB: usize = 1 << 20;

    #[test]
    fn free_buf_roundtrip_recycles_pointer() {
        let _g = cache_lock();
        let p = karac_alloc_or_panic(2 * MB);
        unsafe {
            *p = 0xA5;
            *p.add(2 * MB - 1) = 0x5A;
        }
        karac_free_buf(p, 2 * MB);
        // Same-size request must come back as the SAME buffer, pages intact.
        let q = karac_alloc_fallible(2 * MB);
        assert_eq!(q, p, "same-size alloc after free_buf must recycle");
        karac_free_buf(q, 2 * MB);
        buf_cache::drain_for_test();
    }

    /// B-2026-10-03-48: the `vec![0; n]` path takes a parked buffer back, and the
    /// buffer it hands out is zero over the whole request even though its last
    /// owner left it dirty.
    #[test]
    fn zeroed_alloc_recycles_a_parked_buffer_and_zeroes_it() {
        let _g = cache_lock();
        let p = karac_alloc_or_panic(2 * MB);
        unsafe { std::ptr::write_bytes(p, 0xA5, 2 * MB) };
        karac_free_buf(p, 2 * MB);
        let q = karac_alloc_zeroed_or_panic(2 * MB / 8, 8);
        assert_eq!(q, p, "a zeroed alloc after free_buf must recycle");
        let bytes = unsafe { std::slice::from_raw_parts(q, 2 * MB) };
        assert!(
            bytes.iter().all(|&b| b == 0),
            "a recycled buffer must be zeroed"
        );
        karac_free_buf(q, 2 * MB);
        buf_cache::drain_for_test();
    }

    #[test]
    fn small_hint_short_circuits_to_libc_free() {
        let _g = cache_lock();
        let p = karac_alloc_or_panic(64 * 1024);
        karac_free_buf(p, 64 * 1024);
        assert_eq!(buf_cache::drain_for_test(), 0, "sub-MB free must not park");
    }

    #[test]
    fn zero_hint_consults_allocator_ground_truth() {
        let _g = cache_lock();
        // hint 0 = "unknown" — a genuinely large buffer must still park...
        let p = karac_alloc_or_panic(2 * MB);
        karac_free_buf(p, 0);
        assert_eq!(
            buf_cache::drain_for_test(),
            1,
            "large buffer with hint 0 must park"
        );
        // ...and a small one must not, whatever the (absent) hint says.
        let s = karac_alloc_or_panic(4096);
        karac_free_buf(s, 0);
        assert_eq!(
            buf_cache::drain_for_test(),
            0,
            "small buffer with hint 0 must not park"
        );
    }

    #[test]
    fn waste_guard_rejects_oversized_slot() {
        let _g = cache_lock();
        let big = karac_alloc_or_panic(8 * MB);
        karac_free_buf(big, 8 * MB);
        // A 1 MiB request must NOT be served from the parked 8 MiB buffer
        // (usable > 2 * request) — it takes the fresh-malloc path instead.
        let q = karac_alloc_fallible(MB);
        assert_ne!(q, big, "waste guard must not serve an 8 MiB slot for 1 MiB");
        karac_free_buf(q, MB); // sub-threshold? exactly 1 MiB parks — drained below.
        assert!(
            buf_cache::drain_for_test() >= 1,
            "the 8 MiB buffer stayed parked"
        );
    }

    #[test]
    fn bracket_cap_limits_same_size_slots() {
        let _g = cache_lock();
        let a = karac_alloc_or_panic(2 * MB);
        let b = karac_alloc_or_panic(2 * MB);
        let c = karac_alloc_or_panic(2 * MB);
        karac_free_buf(a, 2 * MB);
        karac_free_buf(b, 2 * MB);
        karac_free_buf(c, 2 * MB); // third same-bracket buffer: freed, not parked
        assert_eq!(buf_cache::drain_for_test(), 2, "bracket cap is 2 slots");
    }

    #[test]
    fn total_cap_bounds_parked_bytes() {
        let _g = cache_lock();
        // 96 MiB parks; a further 48 MiB would exceed the 128 MiB total cap
        // and must be freed instead. Untouched pages → no real RSS cost here.
        let a = karac_alloc_or_panic(96 * MB);
        let b = karac_alloc_or_panic(48 * MB);
        karac_free_buf(a, 96 * MB);
        karac_free_buf(b, 48 * MB);
        assert_eq!(
            buf_cache::drain_for_test(),
            1,
            "total cap must reject the second"
        );
    }

    #[test]
    fn concurrent_churn_is_safe() {
        let _g = cache_lock();
        let threads: Vec<_> = (0..8)
            .map(|t| {
                std::thread::spawn(move || {
                    for i in 0..64 {
                        let sz = (1 + (t + i) % 4) * MB;
                        let p = karac_alloc_or_panic(sz);
                        unsafe {
                            *p = t as u8;
                            *p.add(sz - 1) = i as u8;
                        }
                        karac_free_buf(p, sz);
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        buf_cache::drain_for_test();
    }
}
