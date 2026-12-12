//! glibc malloc tuning for a long-running server.
//!
//! A job allocates far more than it keeps: the learned matcher copies its
//! model weights onto the heap each time soft-dedup opens it, and soft-dedup
//! and the import build whole-library tables. Measured on one `update` job,
//! glibc held 1.6 GB from the system afterwards, of which 170 MB was in use;
//! the rest stayed on its free lists for the life of the process. glibc
//! only returns the top of each heap on `free`, so freed space below a live
//! allocation remains resident until `malloc_trim`.

/// glibc malloc arenas for the whole process, unless `MALLOC_ARENA_MAX` says
/// otherwise.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
const MALLOC_ARENAS: std::ffi::c_int = 2;

/// Caps glibc's malloc arenas (`M_ARENA_MAX`) before any other thread
/// allocates. Every import scores on fresh threads (one per core, plus the
/// soft-dedup worker), and glibc gives new threads arenas of their own, up to
/// eight per core; memory freed inside those arenas is rarely returned to
/// the system. Uncapped, the server grew about 170 MB per import and never
/// shrank. An explicit `MALLOC_ARENA_MAX` (read by glibc itself) wins.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub fn cap_malloc_arenas() {
    unsafe extern "C" {
        fn mallopt(param: std::ffi::c_int, value: std::ffi::c_int) -> std::ffi::c_int;
    }
    /// `M_ARENA_MAX` in glibc's `<malloc.h>`.
    const M_ARENA_MAX: std::ffi::c_int = -8;
    if std::env::var_os("MALLOC_ARENA_MAX").is_some() {
        return;
    }
    // SAFETY: mallopt only adjusts allocator tunables; it's called once, at
    // startup, while this is the only thread.
    if unsafe { mallopt(M_ARENA_MAX, MALLOC_ARENAS) } != 1 {
        tracing::warn!("couldn't cap malloc arenas (mallopt failed)");
    }
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
pub fn cap_malloc_arenas() {}

/// Returns the free pages of every arena to the system, on a blocking
/// thread. Call it after work that allocated heavily and has dropped what it
/// allocated, such as a finished job.
pub fn release_free_memory() {
    tokio::task::spawn_blocking(trim);
}

/// Returns the free pages of every arena to the system. Other threads keep
/// running; each arena is locked only while it is trimmed. It walks every
/// free chunk, so call it off the runtime thread.
pub fn trim() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        unsafe extern "C" {
            fn malloc_trim(pad: usize) -> std::ffi::c_int;
        }
        // SAFETY: malloc_trim takes each arena's lock; it is safe to call
        // from any thread at any time.
        unsafe { malloc_trim(0) };
    }
}

/// This process's resident memory in MiB, if the platform reports it.
pub fn resident_mib() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|l| l.starts_with("VmRSS:"))?;
    let kib: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kib / 1024)
}
