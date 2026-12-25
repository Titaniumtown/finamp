#![allow(dead_code)] // not every tool uses all of it
//! Counts what the program has on the heap.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

pub struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);

/// Requests of at least this many bytes are printed with where they came
/// from. Zero: none are.
static TRACE_FROM: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static TRACING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Prints every request for `bytes` or more from now on, with the
/// functions it came through.
pub fn trace_from(bytes: usize) {
    TRACE_FROM.store(bytes, Ordering::Relaxed);
}

fn trace(by: usize) {
    // Printing asks for memory itself: not again from in here.
    let fresh = TRACING.try_with(|t| !t.replace(true)).unwrap_or(false);
    if fresh {
        let trace = std::backtrace::Backtrace::force_capture().to_string();
        let ours: Vec<&str> = trace
            .lines()
            .map(str::trim)
            .filter(|l| l.contains("rustyamp") || l.contains("symphonia") || l.contains("rubato") || l.contains("rtrb"))
            .filter(|l| !l.contains("heap::") && !l.contains(" at "))
            .take(6)
            .collect();
        eprintln!("heap: {by} bytes <- {}", ours.join(" <- "));
        let _ = TRACING.try_with(|t| t.set(false));
    }
}

fn grew(by: usize) {
    let from = TRACE_FROM.load(Ordering::Relaxed);
    if from > 0 && by >= from {
        trace(by);
    }
    let live = LIVE.fetch_add(by, Ordering::Relaxed) + by;
    PEAK.fetch_max(live, Ordering::Relaxed);
    ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
}

// SAFETY: every call goes to the system allocator unchanged; this only
// counts.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        grew(layout.size());
        System.alloc(layout)
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        grew(layout.size());
        System.alloc_zeroed(layout)
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        System.dealloc(ptr, layout)
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        grew(new_size);
        System.realloc(ptr, layout, new_size)
    }
}

/// Bytes on the heap now.
pub fn live() -> usize {
    LIVE.load(Ordering::Relaxed)
}

/// The most there has been since the start or the last [`reset_peak`].
pub fn peak() -> usize {
    PEAK.load(Ordering::Relaxed)
}

pub fn reset_peak() {
    PEAK.store(live(), Ordering::Relaxed);
}

/// How many times memory has been asked for.
pub fn allocations() -> usize {
    ALLOCATIONS.load(Ordering::Relaxed)
}
