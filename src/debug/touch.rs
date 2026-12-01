//! Heap-block touch tracking runtime for hold profiling.
//!
//! Provides the ARM64 register-preserving entry point `__eko_touch_x17` and
//! the Rust slow path [`touch_slow`], which maps an arbitrary address back to
//! its owning debug block and updates its last-touch clock.

use core::sync::atomic::{AtomicU64, Ordering};

use super::{HDR, Header, LIVE, LIVE_RAW, StackId, hold};
use crate::page::pflags;
use crate::segment::SegmentKind;

/// Byte offset within the 80-byte debug header region where the relaxed
/// atomic last-touch timestamp is stored, outside the checksummed [`Header`].
pub(crate) const LAST_TOUCH_OFFSET: usize = core::mem::size_of::<Header>();

const _: () = assert!(LAST_TOUCH_OFFSET.is_multiple_of(core::mem::align_of::<AtomicU64>()));
const _: () = assert!(LAST_TOUCH_OFFSET + core::mem::size_of::<AtomicU64>() <= HDR);

#[cfg(all(target_arch = "aarch64", target_vendor = "apple"))]
core::arch::global_asm!(
    ".globl ___eko_touch_x17",
    ".p2align 2",
    "___eko_touch_x17:",
    "sub sp, sp, #288",
    "stp x29, x30, [sp, #0]",
    "mov x29, sp",
    "mrs x16, nzcv",
    "stp x16, x18, [sp, #16]",
    "stp x0,  x1,  [sp, #32]",
    "stp x2,  x3,  [sp, #48]",
    "stp x4,  x5,  [sp, #64]",
    "stp x6,  x7,  [sp, #80]",
    "stp x8,  x9,  [sp, #96]",
    "stp x10, x11, [sp, #112]",
    "stp x12, x13, [sp, #128]",
    "stp x14, x15, [sp, #144]",
    "stp q0,  q1,  [sp, #160]",
    "stp q2,  q3,  [sp, #192]",
    "stp q4,  q5,  [sp, #224]",
    "stp q6,  q7,  [sp, #256]",
    "mov x0, x17",
    "bl {touch_slow}",
    "ldp q6,  q7,  [sp, #256]",
    "ldp q4,  q5,  [sp, #224]",
    "ldp q2,  q3,  [sp, #192]",
    "ldp q0,  q1,  [sp, #160]",
    "ldp x14, x15, [sp, #144]",
    "ldp x12, x13, [sp, #128]",
    "ldp x10, x11, [sp, #112]",
    "ldp x8,  x9,  [sp, #96]",
    "ldp x6,  x7,  [sp, #80]",
    "ldp x4,  x5,  [sp, #64]",
    "ldp x2,  x3,  [sp, #48]",
    "ldp x0,  x1,  [sp, #32]",
    "ldp x16, x18, [sp, #16]",
    "msr nzcv, x16",
    "ldp x29, x30, [sp, #0]",
    "add sp, sp, #288",
    "ret",
    touch_slow = sym touch_slow,
);

#[cfg(all(target_arch = "aarch64", not(target_vendor = "apple")))]
core::arch::global_asm!(
    ".globl __eko_touch_x17",
    ".type __eko_touch_x17, %function",
    ".p2align 2",
    "__eko_touch_x17:",
    "sub sp, sp, #288",
    "stp x29, x30, [sp, #0]",
    "mov x29, sp",
    "mrs x16, nzcv",
    "stp x16, x18, [sp, #16]",
    "stp x0,  x1,  [sp, #32]",
    "stp x2,  x3,  [sp, #48]",
    "stp x4,  x5,  [sp, #64]",
    "stp x6,  x7,  [sp, #80]",
    "stp x8,  x9,  [sp, #96]",
    "stp x10, x11, [sp, #112]",
    "stp x12, x13, [sp, #128]",
    "stp x14, x15, [sp, #144]",
    "stp q0,  q1,  [sp, #160]",
    "stp q2,  q3,  [sp, #192]",
    "stp q4,  q5,  [sp, #224]",
    "stp q6,  q7,  [sp, #256]",
    "mov x0, x17",
    "bl {touch_slow}",
    "ldp q6,  q7,  [sp, #256]",
    "ldp q4,  q5,  [sp, #224]",
    "ldp q2,  q3,  [sp, #192]",
    "ldp q0,  q1,  [sp, #160]",
    "ldp x14, x15, [sp, #144]",
    "ldp x12, x13, [sp, #128]",
    "ldp x10, x11, [sp, #112]",
    "ldp x8,  x9,  [sp, #96]",
    "ldp x6,  x7,  [sp, #80]",
    "ldp x4,  x5,  [sp, #64]",
    "ldp x2,  x3,  [sp, #48]",
    "ldp x0,  x1,  [sp, #32]",
    "ldp x16, x18, [sp, #16]",
    "msr nzcv, x16",
    "ldp x29, x30, [sp, #0]",
    "add sp, sp, #288",
    "ret",
    touch_slow = sym touch_slow,
);

/// Record a memory touch at `addr` if it falls inside a live debug block owned
/// by this allocator.
#[unsafe(no_mangle)]
pub extern "C" fn touch_slow(addr: usize) {
    if addr == 0 || !crate::segment_map::is_claimed(addr) {
        return;
    }
    let p = core::ptr::with_exposed_provenance_mut::<u8>(addr);
    let seg = crate::segment::segment_of(p);
    let Some(delta) = addr.checked_sub(seg.addr()) else {
        return;
    };
    // SAFETY: `segment_map::is_claimed(addr)` succeeded, so `seg` points to a
    // live segment header owned by this allocator.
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
            let slot = &*start.add(LAST_TOUCH_OFFSET).cast::<AtomicU64>();
            slot.store(hold::hold_clock(), Ordering::Relaxed);
        }
    }
}
