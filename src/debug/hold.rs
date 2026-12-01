//! Hold profiling for debug mode: per-call-site byte-tick accumulation.
//!
//! Tracks how many bytes each allocation site (`StackId`) held and for how
//! long, measured against a process-wide allocation clock (cumulative
//! requested bytes allocated so far).
//!
//! Site rows live in multi-level open-addressed tables carved directly from
//! raw OS pages (`crate::prim::alloc`), never from the allocator itself.
//! All per-alloc and per-free updates are lock-free atomics.

use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering};

use super::stack::{self, StackId};

/// Initial open-addressed table capacity (4,096 slots, ~295 KiB).
const BASE_CAP: usize = 1 << 12;
/// Number of exponentially growing table levels (1,044,480 total slots).
const LEVELS: usize = 8;
/// Fixed linear-probe window per level before spilling to the next level.
const MAX_PROBE: usize = 64;

/// Process-wide allocation clock: cumulative requested bytes allocated.
static CLOCK: AtomicU64 = AtomicU64::new(0);
/// Current total live requested bytes across all debug allocations.
static GLOBAL_LIVE: AtomicU64 = AtomicU64::new(0);
/// Peak total live requested bytes observed so far.
static PEAK_LIVE: AtomicU64 = AtomicU64::new(0);
/// Clock value at which `PEAK_LIVE` was reached.
static PEAK_CLOCK: AtomicU64 = AtomicU64::new(0);
/// Allocations whose site could not be recorded because all table levels
/// were full or OS mapping failed.
static OVERFLOW: AtomicU64 = AtomicU64::new(0);
/// Serialises one-time OS mapping of a new table level; hot paths never take it.
static LEVEL_LOCK: AtomicBool = AtomicBool::new(false);

#[repr(C)]
struct Slot {
    /// `0` when empty; `u64::from(site.0) + 1` once claimed (write-once).
    key: AtomicU64,
    allocs: AtomicU64,
    frees: AtomicU64,
    bytes_allocated: AtomicU64,
    live_bytes: AtomicU64,
    peak_live_bytes: AtomicU64,
    byte_ticks_freed: AtomicU64,
    max_hold: AtomicU64,
    last_alloc_clock: AtomicU64,
}

impl Slot {
    const fn new() -> Self {
        Self {
            key: AtomicU64::new(0),
            allocs: AtomicU64::new(0),
            frees: AtomicU64::new(0),
            bytes_allocated: AtomicU64::new(0),
            live_bytes: AtomicU64::new(0),
            peak_live_bytes: AtomicU64::new(0),
            byte_ticks_freed: AtomicU64::new(0),
            max_hold: AtomicU64::new(0),
            last_alloc_clock: AtomicU64::new(0),
        }
    }
}

/// Fallback row for allocations with `StackId::NONE` (capture off, empty walk,
/// or stack depot full) and for sites that overflow all table levels.
static NO_STACK_SLOT: Slot = Slot::new();

#[allow(
    clippy::declare_interior_mutable_const,
    reason = "array initialiser only"
)]
const NULL_SLOT: AtomicPtr<Slot> = AtomicPtr::new(core::ptr::null_mut());

/// Open-addressed table levels, lazily mapped from OS pages.
static LEVEL_PTR: [AtomicPtr<Slot>; LEVELS] = [NULL_SLOT; LEVELS];

/// Per-call-site hold profile row returned by [`hold_report`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HoldRow {
    /// Interned allocating call stack.
    pub site: StackId,
    /// Number of allocations from this site.
    pub allocs: u64,
    /// Number of frees of blocks allocated from this site.
    pub frees: u64,
    /// Cumulative requested bytes allocated from this site.
    pub bytes_allocated: u64,
    /// Currently live requested bytes from this site.
    pub live_bytes: u64,
    /// Peak live requested bytes observed at this site.
    pub peak_live_bytes: u64,
    /// Cumulative byte-ticks held by this site: exact sum over freed blocks
    /// plus a lower bound for still-live bytes
    /// (`live_bytes * (clock_now - last_alloc_clock)`).
    pub byte_ticks: u64,
    /// Maximum hold duration (in clock bytes) observed for a freed block from
    /// this site.
    pub max_hold: u64,
}

#[inline]
const fn encode_key(site: StackId) -> u64 {
    (site.0 as u64) + 1
}

#[inline]
const fn mix(mut x: u32) -> usize {
    x ^= x >> 16;
    x = x.wrapping_mul(0x85eb_ca6b);
    x ^= x >> 13;
    x = x.wrapping_mul(0xc2b2_ae35);
    x ^= x >> 16;
    x as usize
}

/// Return the base pointer for `level`, mapping it from OS pages if `create`
/// is true and it is not yet mapped.
fn level_ptr(level: usize, create: bool) -> *mut Slot {
    let p = LEVEL_PTR[level].load(Ordering::Acquire);
    if !p.is_null() || !create {
        return p;
    }
    while LEVEL_LOCK
        .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        core::hint::spin_loop();
    }
    let mut p = LEVEL_PTR[level].load(Ordering::Acquire);
    if p.is_null() {
        let cap = BASE_CAP << level;
        let bytes = crate::os::page_align_up(cap * core::mem::size_of::<Slot>());
        // SAFETY: a fresh committed OS mapping owned by the hold table for the
        // lifetime of the process; never freed.
        if let Ok(a) = unsafe { crate::prim::alloc(bytes, crate::os::page_size(), true, false) } {
            if !a.is_zero {
                // SAFETY: `a.ptr` is a fresh writable mapping of `bytes` bytes.
                unsafe { core::ptr::write_bytes(a.ptr, 0, bytes) };
            }
            p = a.ptr.cast::<Slot>();
            LEVEL_PTR[level].store(p, Ordering::Release);
        }
    }
    LEVEL_LOCK.store(false, Ordering::Release);
    p
}

/// Locate or claim the unique slot for `site` across the table levels.
fn find_or_insert(site: StackId) -> Option<&'static Slot> {
    let encoded = encode_key(site);
    let h = mix(site.0);
    for level in 0..LEVELS {
        let base = level_ptr(level, true);
        if base.is_null() {
            return None;
        }
        let mask = (BASE_CAP << level) - 1;
        for step in 0..MAX_PROBE {
            let idx = h.wrapping_add(step) & mask;
            // SAFETY: `base` points to `BASE_CAP << level` zeroed `Slot`s
            // mapped for the life of the process, and `idx < (BASE_CAP << level)`.
            let slot = unsafe { &*base.add(idx) };
            let cur = slot.key.load(Ordering::Acquire);
            if cur == encoded {
                return Some(slot);
            }
            if cur == 0 {
                match slot
                    .key
                    .compare_exchange(0, encoded, Ordering::AcqRel, Ordering::Acquire)
                {
                    Ok(_) => return Some(slot),
                    Err(actual) if actual == encoded => return Some(slot),
                    Err(_) => {}
                }
            }
        }
    }
    None
}

/// Locate an already-claimed slot for `site` without inserting.
fn find_existing(site: StackId) -> Option<&'static Slot> {
    let encoded = encode_key(site);
    let h = mix(site.0);
    for level in 0..LEVELS {
        let base = level_ptr(level, false);
        if base.is_null() {
            return None;
        }
        let mask = (BASE_CAP << level) - 1;
        for step in 0..MAX_PROBE {
            let idx = h.wrapping_add(step) & mask;
            // SAFETY: `base` points to `BASE_CAP << level` `Slot`s mapped for
            // the life of the process, and `idx < (BASE_CAP << level)`.
            let slot = unsafe { &*base.add(idx) };
            let cur = slot.key.load(Ordering::Acquire);
            if cur == encoded {
                return Some(slot);
            }
            if cur == 0 {
                return None;
            }
        }
    }
    None
}

#[inline]
fn record_alloc(slot: &Slot, sz: u64, now: u64) {
    slot.allocs.fetch_add(1, Ordering::Relaxed);
    slot.bytes_allocated.fetch_add(sz, Ordering::Relaxed);
    let site_live = slot
        .live_bytes
        .fetch_add(sz, Ordering::Relaxed)
        .wrapping_add(sz);
    slot.peak_live_bytes
        .fetch_max(site_live, Ordering::Relaxed);
    slot.last_alloc_clock.fetch_max(now, Ordering::Relaxed);
}

#[inline]
fn record_free(slot: &Slot, sz: u64, hold: u64) {
    slot.frees.fetch_add(1, Ordering::Relaxed);
    slot.live_bytes.fetch_sub(sz, Ordering::Relaxed);
    slot.byte_ticks_freed
        .fetch_add(sz.saturating_mul(hold), Ordering::Relaxed);
    slot.max_hold.fetch_max(hold, Ordering::Relaxed);
}

/// Advance the global clock, update global live/peak totals and the site's
/// row, and return the clock value to store in the block header.
pub(super) fn on_alloc(site: StackId, size: usize) -> u64 {
    let sz = size as u64;
    let now = CLOCK.fetch_add(sz, Ordering::Relaxed).wrapping_add(sz);
    let live = GLOBAL_LIVE
        .fetch_add(sz, Ordering::Relaxed)
        .wrapping_add(sz);
    let mut peak = PEAK_LIVE.load(Ordering::Relaxed);
    while live > peak {
        match PEAK_LIVE.compare_exchange_weak(peak, live, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => {
                PEAK_CLOCK.store(now, Ordering::Relaxed);
                break;
            }
            Err(cur) => peak = cur,
        }
    }
    let slot = if site.is_none() {
        &NO_STACK_SLOT
    } else if let Some(slot) = find_or_insert(site) {
        slot
    } else {
        OVERFLOW.fetch_add(1, Ordering::Relaxed);
        &NO_STACK_SLOT
    };
    record_alloc(slot, sz, now);
    now
}

/// Record a freed block's hold duration against its allocating site and
/// decrement global live bytes.
pub(super) fn on_free(site: StackId, size: usize, alloc_clock: u64) {
    let sz = size as u64;
    let now = CLOCK.load(Ordering::Relaxed);
    let hold = now.saturating_sub(alloc_clock);
    GLOBAL_LIVE.fetch_sub(sz, Ordering::Relaxed);
    let slot = if site.is_none() {
        &NO_STACK_SLOT
    } else if let Some(slot) = find_existing(site) {
        slot
    } else {
        &NO_STACK_SLOT
    };
    record_free(slot, sz, hold);
}

/// Current value of the process-wide allocation clock (cumulative requested
/// bytes allocated).
pub fn hold_clock() -> u64 {
    CLOCK.load(Ordering::Relaxed)
}

fn slot_to_row(site: StackId, slot: &Slot, clock_now: u64) -> Option<HoldRow> {
    let allocs = slot.allocs.load(Ordering::Relaxed);
    let frees = slot.frees.load(Ordering::Relaxed);
    if allocs == 0 && frees == 0 {
        return None;
    }
    let live_bytes = slot.live_bytes.load(Ordering::Relaxed);
    let last_alloc_clock = slot.last_alloc_clock.load(Ordering::Relaxed);
    let byte_ticks_freed = slot.byte_ticks_freed.load(Ordering::Relaxed);
    let live_ticks = live_bytes.saturating_mul(clock_now.saturating_sub(last_alloc_clock));
    Some(HoldRow {
        site,
        allocs,
        frees,
        bytes_allocated: slot.bytes_allocated.load(Ordering::Relaxed),
        live_bytes,
        peak_live_bytes: slot.peak_live_bytes.load(Ordering::Relaxed),
        byte_ticks: byte_ticks_freed.saturating_add(live_ticks),
        max_hold: slot.max_hold.load(Ordering::Relaxed),
    })
}

fn sum_row_live_bytes() -> u64 {
    let mut total = 0u64;
    if NO_STACK_SLOT.allocs.load(Ordering::Relaxed) != 0
        || NO_STACK_SLOT.frees.load(Ordering::Relaxed) != 0
    {
        total = total.saturating_add(NO_STACK_SLOT.live_bytes.load(Ordering::Relaxed));
    }
    for level in 0..LEVELS {
        let base = level_ptr(level, false);
        if base.is_null() {
            break;
        }
        let cap = BASE_CAP << level;
        for idx in 0..cap {
            // SAFETY: `base` points to `cap` `Slot`s mapped for the life of
            // the process, and `idx < cap`.
            let slot = unsafe { &*base.add(idx) };
            if slot.key.load(Ordering::Acquire) == 0 {
                continue;
            }
            if slot.allocs.load(Ordering::Relaxed) == 0
                && slot.frees.load(Ordering::Relaxed) == 0
            {
                continue;
            }
            total = total.saturating_add(slot.live_bytes.load(Ordering::Relaxed));
        }
    }
    total
}

fn hold_report_at(clock_now: u64, f: &mut dyn FnMut(&HoldRow)) -> u64 {
    let mut rows = 0u64;
    if let Some(row) = slot_to_row(StackId::NONE, &NO_STACK_SLOT, clock_now) {
        f(&row);
        rows += 1;
    }
    for level in 0..LEVELS {
        let base = level_ptr(level, false);
        if base.is_null() {
            break;
        }
        let cap = BASE_CAP << level;
        for idx in 0..cap {
            // SAFETY: `base` points to `cap` `Slot`s mapped for the life of
            // the process, and `idx < cap`.
            let slot = unsafe { &*base.add(idx) };
            let key = slot.key.load(Ordering::Acquire);
            if key == 0 {
                continue;
            }
            if let Some(row) = slot_to_row(StackId((key - 1) as u32), slot, clock_now) {
                f(&row);
                rows += 1;
            }
        }
    }
    rows
}

/// Visit every non-empty hold-profile row and return the number of rows visited.
pub fn hold_report(f: &mut dyn FnMut(&HoldRow)) -> u64 {
    hold_report_at(hold_clock(), f)
}

/// Stack-buffered raw file descriptor writer: never allocates.
struct FdWriter {
    fd: i32,
    buf: [u8; 2048],
    len: usize,
}

impl FdWriter {
    const fn new(fd: i32) -> Self {
        Self {
            fd,
            buf: [0u8; 2048],
            len: 0,
        }
    }

    fn write_raw(&self, bytes: &[u8]) {
        #[cfg(unix)]
        {
            use eko::libc_lite as libc;
            let mut off = 0;
            while off < bytes.len() {
                // SAFETY: `bytes[off..]` is a live slice written to `self.fd`.
                let n = unsafe {
                    libc::write(self.fd, bytes[off..].as_ptr().cast(), bytes.len() - off)
                };
                if n <= 0 {
                    break;
                }
                off += n as usize;
            }
        }
        #[cfg(not(unix))]
        {
            let _ = (self.fd, bytes);
        }
    }

    fn flush(&mut self) {
        if self.len > 0 {
            self.write_raw(&self.buf[..self.len]);
            self.len = 0;
        }
    }

    fn push_bytes(&mut self, bytes: &[u8]) {
        if bytes.len() > self.buf.len() - self.len {
            self.flush();
            if bytes.len() >= self.buf.len() {
                self.write_raw(bytes);
                return;
            }
        }
        self.buf[self.len..self.len + bytes.len()].copy_from_slice(bytes);
        self.len += bytes.len();
    }

    fn push_u64(&mut self, mut value: u64) {
        let mut digits = [0u8; 20];
        let mut idx = digits.len();
        loop {
            idx -= 1;
            digits[idx] = b'0' + (value % 10) as u8;
            value /= 10;
            if value == 0 {
                break;
            }
        }
        self.push_bytes(&digits[idx..]);
    }

    fn push_hex(&mut self, mut value: u64) {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut digits = [0u8; 16];
        let mut idx = digits.len();
        loop {
            idx -= 1;
            digits[idx] = HEX[(value & 0xf) as usize];
            value >>= 4;
            if value == 0 {
                break;
            }
        }
        self.push_bytes(&digits[idx..]);
    }
}

/// Write the hold profile as TSV to raw file descriptor `fd`, without
/// allocating.
///
/// Header line:
/// `#hold v1 clock=<now> peak_live=<bytes> peak_clock=<clock> overflow=<n> rows_live=<bytes> depot_stacks=<n> depot_bytes=<bytes>`
///
/// Each subsequent line is tab-separated:
/// `site\tallocs\tfrees\tbytes_allocated\tlive_bytes\tpeak_live_bytes\tbyte_ticks\tmax_hold\t<stack>`
/// where `<stack>` is up to `max_frames` space-separated `image+0xoffset`
/// entries from [`stack::frames`] and [`stack::image_of`].
pub fn write_hold_report(fd: i32, max_frames: usize) {
    let now = hold_clock();
    let peak_live = PEAK_LIVE.load(Ordering::Relaxed);
    let peak_clock = PEAK_CLOCK.load(Ordering::Relaxed);
    let overflow = OVERFLOW.load(Ordering::Relaxed);
    let rows_live = sum_row_live_bytes();
    let (depot_stacks, depot_bytes) = stack::depot_usage();
    let mut w = FdWriter::new(fd);
    w.push_bytes(b"#hold v1 clock=");
    w.push_u64(now);
    w.push_bytes(b" peak_live=");
    w.push_u64(peak_live);
    w.push_bytes(b" peak_clock=");
    w.push_u64(peak_clock);
    w.push_bytes(b" overflow=");
    w.push_u64(overflow);
    w.push_bytes(b" rows_live=");
    w.push_u64(rows_live);
    w.push_bytes(b" depot_stacks=");
    w.push_u64(depot_stacks as u64);
    w.push_bytes(b" depot_bytes=");
    w.push_u64(depot_bytes as u64);
    w.push_bytes(b"\n");
    let _ = hold_report_at(now, &mut |row| {
        w.push_u64(u64::from(row.site.0));
        w.push_bytes(b"\t");
        w.push_u64(row.allocs);
        w.push_bytes(b"\t");
        w.push_u64(row.frees);
        w.push_bytes(b"\t");
        w.push_u64(row.bytes_allocated);
        w.push_bytes(b"\t");
        w.push_u64(row.live_bytes);
        w.push_bytes(b"\t");
        w.push_u64(row.peak_live_bytes);
        w.push_bytes(b"\t");
        w.push_u64(row.byte_ticks);
        w.push_bytes(b"\t");
        w.push_u64(row.max_hold);
        w.push_bytes(b"\t");
        let fr = stack::frames(row.site);
        if fr.is_empty() {
            w.push_bytes(b"<no-stack>");
        } else {
            for (i, &addr) in fr.iter().take(max_frames).enumerate() {
                if i > 0 {
                    w.push_bytes(b" ");
                }
                if let Some((name, base)) = stack::image_of(addr) {
                    w.push_bytes(name.as_bytes());
                    w.push_bytes(b"+0x");
                    w.push_hex(addr.saturating_sub(base) as u64);
                } else {
                    w.push_bytes(b"0x");
                    w.push_hex(addr as u64);
                }
            }
        }
        w.push_bytes(b"\n");
    });
    w.flush();
}
