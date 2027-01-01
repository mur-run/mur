//! A memory ceiling this process can put on itself.
//!
//! `RLIMIT_AS` would do on Linux, but macOS rejects it and Windows has no
//! equivalent, so the allocator keeps count instead. There is no ceiling until
//! [`limit`] is called, which only the PDF reader's own process does.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

static USED: AtomicUsize = AtomicUsize::new(0);
static LIMIT: AtomicUsize = AtomicUsize::new(usize::MAX);

/// Fail every allocation that would take this process past `bytes`.
pub fn limit(bytes: usize) {
    LIMIT.store(bytes, Relaxed);
}

pub struct CappedAlloc;

/// Count `size` more bytes, or refuse them.
fn reserve(size: usize) -> bool {
    let before = USED.fetch_add(size, Relaxed);
    let fits = before.saturating_add(size) <= LIMIT.load(Relaxed);
    if !fits {
        USED.fetch_sub(size, Relaxed);
    }
    fits
}

// SAFETY: every call is passed to `System` unchanged; a refusal returns null,
// which is how `GlobalAlloc` reports failure.
unsafe impl GlobalAlloc for CappedAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if !reserve(layout.size()) {
            return std::ptr::null_mut();
        }
        let p = unsafe { System.alloc(layout) };
        if p.is_null() {
            USED.fetch_sub(layout.size(), Relaxed);
        }
        p
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        if !reserve(layout.size()) {
            return std::ptr::null_mut();
        }
        let p = unsafe { System.alloc_zeroed(layout) };
        if p.is_null() {
            USED.fetch_sub(layout.size(), Relaxed);
        }
        p
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
        USED.fetch_sub(layout.size(), Relaxed);
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let old = layout.size();
        if new_size > old && !reserve(new_size - old) {
            return std::ptr::null_mut();
        }
        let p = unsafe { System.realloc(ptr, layout, new_size) };
        if p.is_null() {
            if new_size > old {
                USED.fetch_sub(new_size - old, Relaxed);
            }
        } else if new_size < old {
            USED.fetch_sub(old - new_size, Relaxed);
        }
        p
    }
}
