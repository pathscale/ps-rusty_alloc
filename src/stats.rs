//! Stats reporting (mirrors `stats.c`): per-heap counters live in
//! [`crate::heap::Stats`]; this module aggregates them across the global heap
//! registry, formats reports through the output hook, and queries process
//! metrics (`mi_process_info`).

use crate::heap::Stats;
use core::sync::atomic::{AtomicUsize, Ordering};

/// Process-wide count of OS commits (or protection restores) that failed on a
/// path that would otherwise have handed out, or recycled, memory that is not
/// backed or not accessible. Unlike
/// the per-heap counters it is global: a failed commit is a property of the
/// machine (Windows has no overcommit and refuses `MEM_COMMIT` when the
/// system's commit is exhausted), and the number a crash report needs is the
/// process's. Non-zero after an access violation in the page layer says the
/// machine ran out of commit, not that a span skipped its re-commit
/// (`docs/plans/recommit-failure-ignored.md`).
static COMMIT_FAILURES: AtomicUsize = AtomicUsize::new(0);

/// Record one failed commit (cold: only reached when the OS said no).
#[cold]
pub(crate) fn commit_failed() {
    COMMIT_FAILURES.fetch_add(1, Ordering::Relaxed);
}

/// How many OS commits have failed in this process (see `COMMIT_FAILURES`).
pub fn commit_failures() -> usize {
    COMMIT_FAILURES.load(Ordering::Relaxed)
}

/// Sum the counters of every registered heap (`mi_stats_merge` semantics;
/// our counters are always per-heap, so the merged view is computed on read).
pub fn merged() -> Stats {
    let mut total = Stats::new();
    crate::init::for_each_heap(&mut |h| {
        let s = h.stats;
        total.allocs += s.allocs;
        total.frees += s.frees;
        total.generic += s.generic;
        total.pages_fresh += s.pages_fresh;
        total.segments += s.segments;
        total.huge_allocs += s.huge_allocs;
        total.extends += s.extends;
        total.large_allocs += s.large_allocs;
        total.pages_retired += s.pages_retired;
        total.segments_freed += s.segments_freed;
        total.realloc_in_place += s.realloc_in_place;
        total.realloc_moved += s.realloc_moved;
        total.delayed_frees += s.delayed_frees;
        total.reclaims += s.reclaims;
    });
    total
}

/// Sum live block bytes, page block capacity bytes, and live page count across
/// every registered heap, returning `(used_bytes, capacity_bytes, pages)`. Walks
/// each heap's normal and huge segments under the heap registry lock without
/// allocating. This is a racy diagnostic snapshot: other threads may mutate
/// their page counters concurrently while this runs.
pub fn live_summary() -> (u64, u64, u64) {
    let mut used_bytes = 0u64;
    let mut capacity_bytes = 0u64;
    let mut pages = 0u64;
    crate::init::for_each_heap(&mut |h| {
        let mut seg = h.segments;
        while !seg.is_null() {
            // SAFETY: registry lock held by `for_each_heap`; racy diagnostic
            // snapshot of another thread's segment/page metadata.
            unsafe {
                let end = ((*seg).next_free_slice as usize).min(crate::types::SLICES_PER_SEGMENT);
                let mut idx = crate::segment::HEADER_SLICES;
                while idx < end {
                    let slot: *const crate::page::Page = &raw const (*seg).pages[idx];
                    let len = ((*slot).slice_count as usize).max(1);
                    let bsize = (*slot).block_size as u64;
                    if bsize != 0 {
                        let used = (*slot).used as u64;
                        let cap = ((*slot).reserved as u64).max(used);
                        used_bytes = used_bytes.saturating_add(used.saturating_mul(bsize));
                        capacity_bytes = capacity_bytes.saturating_add(cap.saturating_mul(bsize));
                        pages = pages.saturating_add(1);
                    }
                    idx += len;
                }
                seg = (*seg).next;
            }
        }
        let mut seg = h.huge_segments;
        while !seg.is_null() {
            // SAFETY: registry lock held by `for_each_heap`; racy diagnostic
            // snapshot of another thread's huge segment metadata.
            unsafe {
                let pg: *const crate::page::Page = &raw const (*seg).pages[1];
                let bsize = (*pg).block_size as u64;
                let used = (*pg).used as u64;
                if bsize != 0 && used != 0 {
                    let cap = ((*pg).reserved as u64).max(used);
                    used_bytes = used_bytes.saturating_add(used.saturating_mul(bsize));
                    capacity_bytes = capacity_bytes.saturating_add(cap.saturating_mul(bsize));
                    pages = pages.saturating_add(1);
                }
                seg = (*seg).next;
            }
        }
    });
    (used_bytes, capacity_bytes, pages)
}

/// `mi_stats_reset`: zero the CALLING thread's counters (per-heap model).
pub fn reset() {
    // SAFETY: own heap.
    unsafe {
        let hb = crate::init::heap_box();
        (*(*hb).heap.get()).stats = Stats::new();
    }
}

/// `mi_process_info`: (elapsed_ms, user_ms, system_ms, current_rss, peak_rss,
/// current_commit, peak_commit, page_faults). Best-effort per platform;
/// unknown fields read 0.
pub fn process_info() -> (usize, usize, usize, usize, usize, usize, usize, usize) {
    #[cfg(all(windows, not(miri)))]
    {
        win_process_info()
    }
    #[cfg(not(all(windows, not(miri))))]
    {
        (0, 0, 0, 0, 0, 0, 0, 0)
    }
}

#[cfg(all(windows, not(miri)))]
fn win_process_info() -> (usize, usize, usize, usize, usize, usize, usize, usize) {
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
    // SAFETY: out-params are valid locals; pseudo-handle needs no rights.
    unsafe {
        let proc = GetCurrentProcess();
        let (mut c, mut e, mut k, mut u) = ([0u32; 2], [0u32; 2], [0u32; 2], [0u32; 2]);
        GetProcessTimes(
            proc,
            c.as_mut_ptr().cast(),
            e.as_mut_ptr().cast(),
            k.as_mut_ptr().cast(),
            u.as_mut_ptr().cast(),
        );
        let ft = |t: [u32; 2]| (u64::from(t[1]) << 32 | u64::from(t[0])) / 10_000; // 100ns → ms
        let mut pmc: PROCESS_MEMORY_COUNTERS = core::mem::zeroed();
        pmc.cb = core::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        K32GetProcessMemoryInfo(proc, &mut pmc, pmc.cb);
        let now = crate::prim::clock_now() / 1_000_000;
        (
            now as usize,
            ft(u) as usize,
            ft(k) as usize,
            pmc.WorkingSetSize,
            pmc.PeakWorkingSetSize,
            pmc.PagefileUsage,
            pmc.PeakPagefileUsage,
            pmc.PageFaultCount as usize,
        )
    }
}
