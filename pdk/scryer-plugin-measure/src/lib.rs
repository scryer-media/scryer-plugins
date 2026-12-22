//! Peak live heap and wall time of one call, for measurement tests.
//!
//! Using this crate installs a counting allocator as the global allocator of the
//! binary it links into. It is a dev-dependency only; nextest runs each test in
//! its own process, so one test's counters never see another's allocations.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

struct CountingAllocator;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

// SAFETY: every call forwards to `System` with the caller's layout unchanged;
// the counters only observe sizes and never touch the returned memory.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: forwarded unchanged.
        let pointer = unsafe { System.alloc(layout) };
        if !pointer.is_null() {
            let live = LIVE.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
            PEAK.fetch_max(live, Ordering::Relaxed);
        }
        pointer
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        // SAFETY: forwarded unchanged.
        unsafe { System.dealloc(pointer, layout) };
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: forwarded unchanged.
        let moved = unsafe { System.realloc(pointer, layout, new_size) };
        if !moved.is_null() {
            if new_size >= layout.size() {
                let grown = new_size - layout.size();
                let live = LIVE.fetch_add(grown, Ordering::Relaxed) + grown;
                PEAK.fetch_max(live, Ordering::Relaxed);
            } else {
                LIVE.fetch_sub(layout.size() - new_size, Ordering::Relaxed);
            }
        }
        moved
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

/// Heap allocated beyond what was live when `run` started, at its peak, and
/// the wall time of the fastest of `rounds` runs.
pub fn measure<R>(rounds: usize, mut run: impl FnMut() -> R) -> (R, usize, Duration) {
    let mut best = Duration::MAX;
    let mut peak = 0;
    let mut once = || {
        let base = LIVE.load(Ordering::Relaxed);
        PEAK.store(base, Ordering::Relaxed);
        let started = Instant::now();
        let result = run();
        best = best.min(started.elapsed());
        peak = peak.max(PEAK.load(Ordering::Relaxed).saturating_sub(base));
        result
    };
    let mut last = once();
    for _ in 1..rounds {
        drop(last);
        last = once();
    }
    (last, peak, best)
}

#[cfg(test)]
mod tests {
    use super::measure;

    #[test]
    fn the_peak_counts_what_a_call_allocated_and_already_freed() {
        let (length, peak, _) = measure(3, || {
            drop(vec![1u8; 64 * 1024]);
            vec![1u8; 16 * 1024].len()
        });
        assert_eq!(length, 16 * 1024);
        assert!((64 * 1024..80 * 1024).contains(&peak), "{peak} bytes");
    }
}
