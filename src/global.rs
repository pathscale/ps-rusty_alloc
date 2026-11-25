//! `RustyAlloc`: the `GlobalAlloc` front end of this crate.
//!
//! The same routing as the published `rusty_alloc-api` 2.2.6 `RustyAlloc`
//! (MIT), so a Rust program gets the exact path the benchmarks measure. With
//! the `debug_checks` feature every call goes through [`crate::debug`]
//! instead; without it this file is the whole story and the debug layer does
//! not exist in the binary.
//!
//! Without `std`, every method runs under [`crate::NoUnwind`]: a panic raised
//! inside the allocator aborts instead of unwinding into the caller. With
//! `std` the methods are unchanged.

use core::alloc::{GlobalAlloc, Layout};

/// The global allocator. `#[global_allocator] static A: RustyAlloc = RustyAlloc;`
pub struct RustyAlloc;

/// `$e`, and without `std` never an unwind out of it.
macro_rules! no_unwind {
    ($e:expr) => {{
        let guard = crate::NoUnwind;
        let r = $e;
        core::mem::forget(guard);
        r
    }};
}

#[cfg(not(feature = "debug_checks"))]
const WORD: usize = core::mem::size_of::<usize>();
#[cfg(not(feature = "debug_checks"))]
const NATURAL_ALIGN: usize = 2 * WORD;

#[cfg(all(not(feature = "debug_checks"), feature = "audit_trace"))]
#[inline(always)]
fn expected_audit_layout(layout: Layout) -> (usize, usize) {
    let expected_size = if layout.align() > WORD && layout.align() <= NATURAL_ALIGN {
        layout.size().max(NATURAL_ALIGN)
    } else {
        layout.size()
    };
    let expected_align = if layout.align() <= NATURAL_ALIGN {
        1
    } else {
        layout.align()
    };
    (expected_size, expected_align)
}

#[cold]
#[inline(never)]
fn report_alloc_refusal(requested: usize, align: usize) -> *mut u8 {
    let committed = crate::budget::committed();
    let budget = crate::budget::limit();
    let reserve = crate::budget::reserve();
    crate::report_alloc_refusal_stderr(requested, align, committed, budget, reserve);
    core::ptr::null_mut()
}

#[cold]
#[inline(never)]
fn dealloc_null_trap(size: usize, align: usize) -> ! {
    crate::report_null_ptr_trap_stderr("rusty_alloc::GlobalAlloc::dealloc_null", size, align);
    crate::abort()
}

#[cold]
#[inline(never)]
fn realloc_null_trap(size: usize, align: usize, new_size: usize) -> ! {
    crate::report_realloc_null_ptr_trap_stderr(size, align, new_size);
    crate::abort()
}

// SAFETY: every method forwards to the core allocator, which returns blocks of
// at least the requested size and alignment, or null.
#[cfg(not(feature = "debug_checks"))]
unsafe impl GlobalAlloc for RustyAlloc {
    #[inline]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = no_unwind!(if layout.align() <= WORD {
            crate::alloc::malloc(layout.size())
        } else if layout.align() <= NATURAL_ALIGN {
            crate::alloc::malloc(layout.size().max(NATURAL_ALIGN))
        } else {
            // SAFETY: `Layout` guarantees a power-of-two alignment.
            unsafe { crate::alloc::malloc_aligned_pow2(layout.size(), layout.align()) }
        });
        if p.is_null() {
            return report_alloc_refusal(layout.size(), layout.align());
        }
        p
    }

    #[inline]
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if ptr.is_null() {
            dealloc_null_trap(layout.size(), layout.align());
        }
        // SAFETY: the caller passes a live pointer from this allocator.
        #[cfg(feature = "audit_trace")]
        no_unwind!(unsafe {
            let (expected_size, expected_align) = expected_audit_layout(layout);
            crate::alloc::free_inline_layout(ptr, expected_size, expected_align)
        });
        #[cfg(not(feature = "audit_trace"))]
        no_unwind!(unsafe {
            let _ = layout;
            crate::alloc::free_inline(ptr)
        });
    }

    #[inline]
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let p = no_unwind!(if layout.align() <= WORD {
            crate::alloc::zalloc(layout.size())
        } else if layout.align() <= NATURAL_ALIGN {
            crate::alloc::zalloc(layout.size().max(NATURAL_ALIGN))
        } else {
            crate::alloc::zalloc_aligned(layout.size(), layout.align())
        });
        if p.is_null() {
            return report_alloc_refusal(layout.size(), layout.align());
        }
        p
    }

    #[inline]
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if ptr.is_null() {
            realloc_null_trap(layout.size(), layout.align(), new_size);
        }
        if layout.align() <= NATURAL_ALIGN {
            #[cfg(feature = "audit_trace")]
            if crate::audit::is_active() {
                let (expected_size, expected_align) = expected_audit_layout(layout);
                // SAFETY: `ptr` is non-null per `GlobalAlloc::realloc` contract.
                unsafe {
                    crate::audit::check_live_layout(ptr, expected_size, expected_align);
                }
            }
            let alloc_size = if layout.align() <= WORD {
                new_size
            } else {
                new_size.max(NATURAL_ALIGN)
            };
            // SAFETY: the caller passes a live pointer from this allocator.
            let p = no_unwind!(unsafe { crate::alloc::realloc(ptr, alloc_size) });
            if p.is_null() {
                return report_alloc_refusal(new_size, layout.align());
            }
            p
        } else {
            // SAFETY: the caller passes a live pointer from this allocator.
            let usable = no_unwind!(unsafe { crate::alloc::usable_size(ptr) });
            if new_size <= usable && new_size >= usable / 2 {
                #[cfg(feature = "audit_trace")]
                if crate::audit::is_active() {
                    let (expected_size, expected_align) = expected_audit_layout(layout);
                    // SAFETY: `ptr` is non-null per `GlobalAlloc::realloc` contract.
                    unsafe {
                        crate::audit::check_live_layout(ptr, expected_size, expected_align);
                        crate::audit::on_realloc_in_place(ptr, new_size);
                    }
                }
                return ptr;
            }
            // SAFETY: `new_size` with the old power-of-two alignment is a valid
            // layout per the `GlobalAlloc::realloc` contract; the copy stays
            // inside both blocks. `alloc` and `dealloc` carry their own guard.
            unsafe {
                let new_layout = Layout::from_size_align_unchecked(new_size, layout.align());
                let np = GlobalAlloc::alloc(self, new_layout);
                if !np.is_null() {
                    core::ptr::copy_nonoverlapping(ptr, np, layout.size().min(new_size));
                    GlobalAlloc::dealloc(self, ptr, layout);
                }
                np
            }
        }
    }
}

// SAFETY: the debug layer allocates through the same core allocator, with a
// header in front and a canary behind the block it returns, and checks every
// pointer before it frees it.
#[cfg(feature = "debug_checks")]
unsafe impl GlobalAlloc for RustyAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: forwarded contract.
        let p = no_unwind!(unsafe { crate::debug::alloc(layout, false) });
        if p.is_null() {
            return report_alloc_refusal(layout.size(), layout.align());
        }
        p
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if ptr.is_null() {
            dealloc_null_trap(layout.size(), layout.align());
        }
        // SAFETY: forwarded contract.
        no_unwind!(unsafe { crate::debug::dealloc(ptr, layout) })
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: forwarded contract.
        let p = no_unwind!(unsafe { crate::debug::alloc(layout, true) });
        if p.is_null() {
            return report_alloc_refusal(layout.size(), layout.align());
        }
        p
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if ptr.is_null() {
            realloc_null_trap(layout.size(), layout.align(), new_size);
        }
        // SAFETY: forwarded contract.
        let p = no_unwind!(unsafe { crate::debug::realloc(ptr, layout, new_size) });
        if p.is_null() {
            return report_alloc_refusal(new_size, layout.align());
        }
        p
    }
}
