//! Heap-block touch tracking runtime for hold profiling.
//!
//! The register-preserving trampolines reject addresses outside the heap
//! envelope before saving the full register set. The Rust slow path resolves
//! a candidate address to a live debug block and updates its touch clocks.

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use super::{HDR, Header, LIVE, LIVE_RAW, StackId, hold};
use crate::page::pflags;
use crate::segment::SegmentKind;
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
use crate::segment_map::{MAX_HEAP_ADDR, MIN_HEAP_ADDR};

// The clocks live outside the checksummed Header, which is rewritten on
// registry link changes. Allow padding for raw aligned-at allocations whose
// headers are not naturally aligned.
#[repr(C)]
struct TouchClocks {
    last_touch_clock: AtomicU64,
    first_touch_clock: AtomicU64,
}

const CLOCKS_OFFSET: usize = core::mem::size_of::<Header>();
const CLOCKS_ALIGN: usize = core::mem::align_of::<TouchClocks>();
const UNTOUCHED: u64 = u64::MAX;
const _: () =
    assert!(CLOCKS_OFFSET + CLOCKS_ALIGN - 1 + core::mem::size_of::<TouchClocks>() <= HDR);

fn clocks_ptr(base: *mut u8) -> *mut TouchClocks {
    let p = base.wrapping_add(CLOCKS_OFFSET);
    p.wrapping_add(p.align_offset(CLOCKS_ALIGN)).cast()
}

/// Reset the clocks once per allocation, including reuse of a freed block.
///
/// # Safety
/// `base` is the start of a fresh writable debug header of `HDR` bytes.
pub(super) unsafe fn init_clocks(base: *mut u8) {
    // SAFETY: the aligned clocks fit wholly inside the fresh header.
    unsafe {
        clocks_ptr(base).write(TouchClocks {
            last_touch_clock: AtomicU64::new(0),
            first_touch_clock: AtomicU64::new(UNTOUCHED),
        });
    }
}

// A nonblocking process-wide guard: recursive instrumentation and concurrent
// probes skip the slow path while it is busy. No allocator or TLS setup is
// required to enter it.
static TOUCH_ACTIVE: AtomicBool = AtomicBool::new(false);

struct TouchGuard;

impl TouchGuard {
    fn enter() -> Option<Self> {
        TOUCH_ACTIVE
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()
            .map(|_| Self)
    }
}

impl Drop for TouchGuard {
    fn drop(&mut self) {
        TOUCH_ACTIVE.store(false, Ordering::Release);
    }
}

// x17 carries the accessed address and is reserved by the instrumentation.
// x16 is in the caller's integer register pool. Save it and x0 in a small
// frame so the unsigned comparisons can use x16 while x0 holds NZCV.
// Only an in-range address incurs the full spill. The slow path preserves
// all SIMD registers because the instrumented site may have live vectors.
#[cfg(target_arch = "aarch64")]
macro_rules! touch_arm64 {
    ($entry:literal, $alias:literal, $min_page:literal, $min_load:literal,
     $max_page:literal, $max_load:literal $(, $type_directive:literal)*) => {
        core::arch::global_asm!(
            concat!(".globl ", $entry),
            concat!(".globl ", $alias),
            $( $type_directive, )*
            ".p2align 2",
            concat!($entry, ":"),
            concat!($alias, ":"),
            "stp x0, x16, [sp, #-16]!",
            "mrs x0, nzcv",
            $min_page,
            $min_load,
            "cmp x17, x16",
            "b.lo 2f",
            $max_page,
            $max_load,
            "cmp x17, x16",
            "b.hs 2f",
            "msr nzcv, x0",
            "ldp x0, x16, [sp], #16",
            "sub sp, sp, #688",
            "stp x29, x30, [sp, #0]",
            "mov x29, sp",
            "stp x16, x18, [sp, #16]",
            "mrs x16, nzcv",
            "str x16, [sp, #672]",
            "stp x0, x1, [sp, #32]",
            "stp x2, x3, [sp, #48]",
            "stp x4, x5, [sp, #64]",
            "stp x6, x7, [sp, #80]",
            "stp x8, x9, [sp, #96]",
            "stp x10, x11, [sp, #112]",
            "stp x12, x13, [sp, #128]",
            "stp x14, x15, [sp, #144]",
            "stp q0, q1, [sp, #160]",
            "stp q2, q3, [sp, #192]",
            "stp q4, q5, [sp, #224]",
            "stp q6, q7, [sp, #256]",
            "stp q8, q9, [sp, #288]",
            "stp q10, q11, [sp, #320]",
            "stp q12, q13, [sp, #352]",
            "stp q14, q15, [sp, #384]",
            "stp q16, q17, [sp, #416]",
            "stp q18, q19, [sp, #448]",
            "stp q20, q21, [sp, #480]",
            "stp q22, q23, [sp, #512]",
            "stp q24, q25, [sp, #544]",
            "stp q26, q27, [sp, #576]",
            "stp q28, q29, [sp, #608]",
            "stp q30, q31, [sp, #640]",
            "mov x0, x17",
            "bl {touch_slow}",
            "ldp q30, q31, [sp, #640]",
            "ldp q28, q29, [sp, #608]",
            "ldp q26, q27, [sp, #576]",
            "ldp q24, q25, [sp, #544]",
            "ldp q22, q23, [sp, #512]",
            "ldp q20, q21, [sp, #480]",
            "ldp q18, q19, [sp, #448]",
            "ldp q16, q17, [sp, #416]",
            "ldp q14, q15, [sp, #384]",
            "ldp q12, q13, [sp, #352]",
            "ldp q10, q11, [sp, #320]",
            "ldp q8, q9, [sp, #288]",
            "ldp q6, q7, [sp, #256]",
            "ldp q4, q5, [sp, #224]",
            "ldp q2, q3, [sp, #192]",
            "ldp q0, q1, [sp, #160]",
            "ldp x14, x15, [sp, #144]",
            "ldp x12, x13, [sp, #128]",
            "ldp x10, x11, [sp, #112]",
            "ldp x8, x9, [sp, #96]",
            "ldp x6, x7, [sp, #80]",
            "ldp x4, x5, [sp, #64]",
            "ldp x2, x3, [sp, #48]",
            "ldp x0, x1, [sp, #32]",
            "ldr x16, [sp, #672]",
            "msr nzcv, x16",
            "ldp x16, x18, [sp, #16]",
            "ldp x29, x30, [sp, #0]",
            "add sp, sp, #688",
            "ret",
            "2:",
            "msr nzcv, x0",
            "ldp x0, x16, [sp], #16",
            "ret",
            min = sym MIN_HEAP_ADDR,
            max = sym MAX_HEAP_ADDR,
            touch_slow = sym touch_slow,
        );
    };
}

#[cfg(all(target_arch = "aarch64", target_vendor = "apple"))]
touch_arm64!(
    "___eko_touch_x17", "___rusty_touch",
    "adrp x16, {min}@PAGE", "ldr x16, [x16, {min}@PAGEOFF]",
    "adrp x16, {max}@PAGE", "ldr x16, [x16, {max}@PAGEOFF]"
);

#[cfg(all(target_arch = "aarch64", not(target_vendor = "apple"), not(windows)))]
touch_arm64!(
    "__eko_touch_x17", "__rusty_touch",
    "adrp x16, {min}", "ldr x16, [x16, :lo12:{min}]",
    "adrp x16, {max}", "ldr x16, [x16, :lo12:{max}]",
    ".type __eko_touch_x17, %function", ".type __rusty_touch, %function"
);

#[cfg(all(target_arch = "aarch64", windows))]
touch_arm64!(
    "__eko_touch_x17", "__rusty_touch",
    "adrp x16, {min}", "ldr x16, [x16, :lo12:{min}]",
    "adrp x16, {max}", "ldr x16, [x16, :lo12:{max}]"
);

// x86-64 uses the platform's first integer argument register. The bounds
// checks use memory operands and only need a flags save. On the slow path,
// save the caller-clobbered GPRs and baseline XMM state, with space for the
// Win64 shadow area and 16-byte call-site stack alignment on both ABIs.
#[cfg(target_arch = "x86_64")]
macro_rules! touch_x86_64 {
    ($entry:literal, $arg:literal) => {
        core::arch::global_asm!(
            concat!(".globl ", $entry),
            ".p2align 4",
            concat!($entry, ":"),
            "pushfq",
            concat!("cmp ", $arg, ", qword ptr [rip + {min}]"),
            "jb 2f",
            concat!("cmp ", $arg, ", qword ptr [rip + {max}]"),
            "jae 2f",
            "push rax",
            "push rcx",
            "push rdx",
            "push rsi",
            "push rdi",
            "push r8",
            "push r9",
            "push r10",
            "push r11",
            "sub rsp, 296",
            "movdqu [rsp + 32], xmm0",
            "movdqu [rsp + 48], xmm1",
            "movdqu [rsp + 64], xmm2",
            "movdqu [rsp + 80], xmm3",
            "movdqu [rsp + 96], xmm4",
            "movdqu [rsp + 112], xmm5",
            "movdqu [rsp + 128], xmm6",
            "movdqu [rsp + 144], xmm7",
            "movdqu [rsp + 160], xmm8",
            "movdqu [rsp + 176], xmm9",
            "movdqu [rsp + 192], xmm10",
            "movdqu [rsp + 208], xmm11",
            "movdqu [rsp + 224], xmm12",
            "movdqu [rsp + 240], xmm13",
            "movdqu [rsp + 256], xmm14",
            "movdqu [rsp + 272], xmm15",
            "call {touch_slow}",
            "movdqu xmm15, [rsp + 272]",
            "movdqu xmm14, [rsp + 256]",
            "movdqu xmm13, [rsp + 240]",
            "movdqu xmm12, [rsp + 224]",
            "movdqu xmm11, [rsp + 208]",
            "movdqu xmm10, [rsp + 192]",
            "movdqu xmm9, [rsp + 176]",
            "movdqu xmm8, [rsp + 160]",
            "movdqu xmm7, [rsp + 144]",
            "movdqu xmm6, [rsp + 128]",
            "movdqu xmm5, [rsp + 112]",
            "movdqu xmm4, [rsp + 96]",
            "movdqu xmm3, [rsp + 80]",
            "movdqu xmm2, [rsp + 64]",
            "movdqu xmm1, [rsp + 48]",
            "movdqu xmm0, [rsp + 32]",
            "add rsp, 296",
            "pop r11",
            "pop r10",
            "pop r9",
            "pop r8",
            "pop rdi",
            "pop rsi",
            "pop rdx",
            "pop rcx",
            "pop rax",
            "2:",
            "popfq",
            "ret",
            min = sym MIN_HEAP_ADDR,
            max = sym MAX_HEAP_ADDR,
            touch_slow = sym touch_slow,
        );
    };
}

#[cfg(all(target_arch = "x86_64", target_vendor = "apple"))]
touch_x86_64!("___rusty_touch", "rdi");

#[cfg(all(target_arch = "x86_64", not(target_vendor = "apple"), not(windows)))]
touch_x86_64!("__rusty_touch", "rdi");

#[cfg(all(target_arch = "x86_64", windows))]
touch_x86_64!("__rusty_touch", "rcx");

/// Record a memory touch at `addr` if it falls inside a live debug block owned
/// by this allocator.
#[unsafe(no_mangle)]
pub extern "C" fn touch_slow(addr: usize) {
    let Some(_guard) = TouchGuard::enter() else {
        return;
    };
    if addr == 0 || !crate::segment_map::is_claimed(addr) {
        return;
    }
    let p = core::ptr::with_exposed_provenance_mut::<u8>(addr);
    // Huge continuation windows are owned, but have no segment header.
    if !crate::segment_map::contains_segment_start(p) {
        return;
    }
    let seg = crate::segment::segment_of(p);
    let Some(delta) = addr.checked_sub(seg.addr()) else {
        return;
    };
    // SAFETY: both segment map probes succeeded, identifying an owned
    // segment header rather than a huge continuation window.
    let (start, end) = unsafe {
        if delta >= (*seg).total_size || delta >= crate::types::SEGMENT_SIZE {
            return;
        }
        let slice = delta / crate::types::SEGMENT_SLICE_SIZE;
        if slice == 0 {
            return;
        }
        if (*seg).kind == SegmentKind::Huge {
            let s = (*seg).debug_huge_start;
            let e = (*seg).debug_huge_end;
            if s.is_null() || addr < s.addr() || addr >= e {
                return;
            }
            (s, e)
        } else {
            if (*seg).page_off[slice] == 0 {
                return;
            }
            let pg = crate::segment::page_of(seg, p);
            let bs = (*pg).block_size;
            let area = (*pg).area;
            if bs == 0 || area.is_null() || addr < area.addr() {
                return;
            }
            let flags = (*pg).flags.load(Ordering::Relaxed);
            let index = if flags & (pflags::SINGLE_BLOCK | pflags::HUGE_SEGMENT) != 0 {
                0
            } else {
                crate::bins::div_by_block_size(addr - area.addr(), bs)
            };
            if index >= (*pg).reserved as usize {
                return;
            }
            let s = area.add(index * bs);
            (s, s.addr() + bs)
        }
    };
    if start.addr().saturating_add(HDR) > end {
        return;
    }
    // SAFETY: `start..start + HDR` lies within the resolved live block.
    unsafe {
        let h = start.cast::<Header>().read_unaligned();
        if (h.state == LIVE || h.state == LIVE_RAW) && h.free_stack == StackId::NONE.0 {
            let user = start.add(HDR);
            let Some(size) = super::checked_size(user, end, &h) else {
                return;
            };
            if addr < user.addr() || addr - user.addr() >= size {
                return;
            }
            let clocks = &*clocks_ptr(start);
            let now = hold::hold_clock();
            if clocks.first_touch_clock.load(Ordering::Relaxed) == UNTOUCHED {
                let _ = clocks.first_touch_clock.compare_exchange(
                    UNTOUCHED,
                    now,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                );
            }
            clocks.last_touch_clock.store(now, Ordering::Relaxed);
        }
    }
}
