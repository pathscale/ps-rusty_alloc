//! Generation-stamped page lifetime tracking and immediate OS purging.

use core::cmp::Reverse;
use core::ptr;
use core::sync::atomic::Ordering;

use crate::options::AtomicU64;
use crate::page::Page;
use crate::segment::{self, Segment, SegmentKind};
use crate::types::{SEGMENT_SLICE_SIZE, SLICES_PER_SEGMENT};

static GENERATION: AtomicU64 = AtomicU64::new(0);

/// Aggregated live-page usage for a `(generation, block_size)` bucket older than
/// the current generation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SurvivorRow {
    /// Generation in which these pages were first handed out.
    pub generation: u64,
    /// Block size of the pages in bytes.
    pub block_size: usize,
    /// Number of surviving pages in this bucket.
    pub pages: usize,
    /// Number of live blocks across those pages.
    pub live_blocks: usize,
    /// Committed bytes held by those pages.
    pub committed_bytes: usize,
}

/// Advance the process-wide generation counter and return the new generation.
pub fn advance_generation() -> u64 {
    GENERATION.fetch_add(1, Ordering::AcqRel).wrapping_add(1)
}

/// Return the current process-wide generation without advancing it.
pub fn current_generation() -> u64 {
    GENERATION.load(Ordering::Acquire)
}

/// Collect every heap owned by the calling thread and every abandoned segment,
/// then return all free pages, segments, and idle arena chunks to the OS
/// immediately, ignoring `purge_delay`.
pub fn purge_now() {
    crate::init::purge_calling_thread_heaps();
    crate::init::abandoned_purge_all();
    crate::arena::purge_free_chunks();
}

#[cfg(not(ra_small_profile))]
const TABLE_CAP: usize = 1024;
#[cfg(ra_small_profile)]
const TABLE_CAP: usize = 32;

fn record_survivor(
    table: &mut [SurvivorRow; TABLE_CAP],
    generation: u64,
    block_size: usize,
    live_blocks: usize,
    committed_bytes: usize,
) {
    let mut h = generation.wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ (block_size as u64).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    h ^= h >> 32;
    let start = (h as usize) & (TABLE_CAP - 1);
    for step in 0..TABLE_CAP {
        let slot = &mut table[(start + step) & (TABLE_CAP - 1)];
        if slot.pages == 0 {
            *slot = SurvivorRow {
                generation,
                block_size,
                pages: 1,
                live_blocks,
                committed_bytes,
            };
            return;
        }
        if slot.generation == generation && slot.block_size == block_size {
            slot.pages = slot.pages.saturating_add(1);
            slot.live_blocks = slot.live_blocks.saturating_add(live_blocks);
            slot.committed_bytes = slot.committed_bytes.saturating_add(committed_bytes);
            return;
        }
    }
}

#[allow(
    clippy::volatile_composites,
    reason = "diagnostic read of SegmentKind without forming a shared reference to Segment"
)]
fn inspect_segment(seg: *const Segment, cur_gen: u64, table: &mut [SurvivorRow; TABLE_CAP]) {
    // SAFETY: `seg` is a live segment; volatile and atomic reads avoid forming
    // shared references over owner-mutated fields.
    unsafe {
        let kind = ptr::read_volatile(&raw const (*seg).kind);
        if kind == SegmentKind::Huge {
            let pg: *const Page = &raw const (*seg).pages[1];
            let flags = (*pg).flags.load(Ordering::Acquire);
            if flags & (crate::page::pflags::REMOTE_PURGED | crate::page::pflags::REMOTE_FREED) != 0
            {
                return;
            }
            let used = ptr::read_volatile(&raw const (*pg).used);
            let bsize = ptr::read_volatile(&raw const (*pg).block_size);
            if used > 0 && bsize > 0 {
                let g = segment::page_generation_at(seg, 1);
                if g < cur_gen {
                    let total = ptr::read_volatile(&raw const (*seg).total_size);
                    record_survivor(table, g, bsize, used as usize, total);
                }
            }
            return;
        }
        if kind != SegmentKind::Normal {
            return;
        }
        let end = (ptr::read_volatile(&raw const (*seg).next_free_slice) as usize)
            .min(SLICES_PER_SEGMENT);
        let base: *const Page = (&raw const (*seg).pages).cast();
        let mut idx = segment::HEADER_SLICES;
        while idx < end {
            let slot = base.add(idx);
            let len = (ptr::read_volatile(&raw const (*slot).slice_count) as usize).max(1);
            let bsize = ptr::read_volatile(&raw const (*slot).block_size);
            let used = ptr::read_volatile(&raw const (*slot).used);
            let flags = (*slot).flags.load(Ordering::Acquire);
            if bsize > 0
                && used > 0
                && flags & (crate::page::pflags::REMOTE_PURGED | crate::page::pflags::REMOTE_FREED)
                    == 0
            {
                let g = segment::page_generation_at(seg, idx);
                if g < cur_gen {
                    let committed = len.min(SLICES_PER_SEGMENT - idx) * SEGMENT_SLICE_SIZE;
                    record_survivor(table, g, bsize, used as usize, committed);
                }
            }
            idx += len;
        }
    }
}

fn row_beats(a: &SurvivorRow, b: &SurvivorRow) -> bool {
    (
        a.committed_bytes,
        a.live_blocks,
        a.pages,
        Reverse(a.generation),
        a.block_size,
    ) > (
        b.committed_bytes,
        b.live_blocks,
        b.pages,
        Reverse(b.generation),
        b.block_size,
    )
}

/// Fill `out` with aggregated rows for pages older than the current generation
/// that still hold live blocks, ordered largest `committed_bytes` first.
/// Returns the number of rows written to `out`.
pub fn survivors(out: &mut [SurvivorRow]) -> usize {
    if out.is_empty() {
        return 0;
    }
    let cur_gen = current_generation();
    if cur_gen == 0 {
        return 0;
    }
    let mut table = [SurvivorRow {
        generation: 0,
        block_size: 0,
        pages: 0,
        live_blocks: 0,
        committed_bytes: 0,
    }; TABLE_CAP];
    crate::init::visit_all_segments_unlocked(&mut |seg| {
        inspect_segment(seg, cur_gen, &mut table);
    });
    let mut filled = 0usize;
    for row in &table {
        if row.pages == 0 {
            continue;
        }
        if filled == out.len() && !row_beats(row, &out[filled - 1]) {
            continue;
        }
        let mut pos = if filled < out.len() {
            let p = filled;
            filled += 1;
            p
        } else {
            filled - 1
        };
        while pos > 0 && row_beats(row, &out[pos - 1]) {
            out[pos] = out[pos - 1];
            pos -= 1;
        }
        out[pos] = *row;
    }
    filled
}
