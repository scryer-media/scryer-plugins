//! Peak live heap and wall time of one call, for measurement tests.
//!
//! Using this crate installs a counting allocator as the global allocator of the
//! binary it links into. It is a dev-dependency only; nextest runs each test in
//! its own process, so one test's counters never see another's allocations.
//!
//! The counters hold the bytes the program asked for. A block that moves when it
//! is reallocated is live twice until its content is copied, and the peak counts
//! both; one that is resized in place counts once. Which of the two happens is
//! the system allocator's choice, so a peak can differ between machines.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

struct CountingAllocator<A> {
    inner: A,
    live: AtomicUsize,
    peak: AtomicUsize,
}

impl<A> CountingAllocator<A> {
    const fn new(inner: A) -> Self {
        Self {
            inner,
            live: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
        }
    }

    fn live(&self) -> usize {
        self.live.load(Ordering::Relaxed)
    }

    fn peak(&self) -> usize {
        self.peak.load(Ordering::Relaxed)
    }

    fn restart_peak(&self) -> usize {
        let live = self.live();
        self.peak.store(live, Ordering::Relaxed);
        live
    }

    fn add(&self, bytes: usize) {
        let live = self.live.fetch_add(bytes, Ordering::Relaxed) + bytes;
        self.peak.fetch_max(live, Ordering::Relaxed);
    }

    fn remove(&self, bytes: usize) {
        self.live.fetch_sub(bytes, Ordering::Relaxed);
    }
}

// SAFETY: every call forwards to the inner allocator with the caller's layout
// unchanged; the counters only observe sizes and addresses and never touch the
// returned memory.
unsafe impl<A: GlobalAlloc> GlobalAlloc for CountingAllocator<A> {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: forwarded unchanged.
        let pointer = unsafe { self.inner.alloc(layout) };
        if !pointer.is_null() {
            self.add(layout.size());
        }
        pointer
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: forwarded unchanged.
        let pointer = unsafe { self.inner.alloc_zeroed(layout) };
        if !pointer.is_null() {
            self.add(layout.size());
        }
        pointer
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        // SAFETY: forwarded unchanged.
        unsafe { self.inner.dealloc(pointer, layout) };
        self.remove(layout.size());
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let address = pointer.addr();
        // SAFETY: forwarded unchanged.
        let resized = unsafe { self.inner.realloc(pointer, layout, new_size) };
        if resized.is_null() {
            return resized;
        }
        if resized.addr() != address {
            self.add(new_size);
            self.remove(layout.size());
        } else if new_size >= layout.size() {
            self.add(new_size - layout.size());
        } else {
            self.remove(layout.size() - new_size);
        }
        resized
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator<System> = CountingAllocator::new(System);

/// Heap allocated beyond what was live when `run` started, at its peak, and
/// the wall time of the fastest of `rounds` runs.
pub fn measure<R>(rounds: usize, mut run: impl FnMut() -> R) -> (R, usize, Duration) {
    let (mut last, mut peak, mut best) = measure_once(&mut run);
    for _ in 1..rounds {
        drop(last);
        let (result, round_peak, elapsed) = measure_once(&mut run);
        last = result;
        peak = peak.max(round_peak);
        best = best.min(elapsed);
    }
    (last, peak, best)
}

/// [`measure`] for one run that consumes what it works on.
pub fn measure_once<R>(run: impl FnOnce() -> R) -> (R, usize, Duration) {
    let base = ALLOCATOR.restart_peak();
    let started = Instant::now();
    let result = run();
    let elapsed = started.elapsed();
    let peak = ALLOCATOR.peak().saturating_sub(base);
    (result, peak, elapsed)
}

/// What `build` returns and the heap that is still live because of it.
pub fn held<R>(build: impl FnOnce() -> R) -> (R, usize) {
    let base = ALLOCATOR.live();
    let built = build();
    let held = ALLOCATOR.live().saturating_sub(base);
    (built, held)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Gives every block room for `ROOM` bytes, so a test decides whether a
    /// resized block moves.
    struct Scripted {
        moves: bool,
    }

    const ROOM: usize = 1024;

    fn roomy(layout: Layout) -> Layout {
        assert!(layout.size() <= ROOM);
        Layout::from_size_align(ROOM, layout.align()).unwrap()
    }

    // SAFETY: every block comes from `System` with the same enlarged layout it
    // is freed with, and no resize goes past that size.
    unsafe impl GlobalAlloc for Scripted {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            // SAFETY: the enlarged layout is not empty.
            unsafe { System.alloc(roomy(layout)) }
        }

        unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
            // SAFETY: allocated above with the same enlarged layout.
            unsafe { System.dealloc(pointer, roomy(layout)) }
        }

        unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            assert!(new_size <= ROOM);
            if !self.moves {
                return pointer;
            }
            // SAFETY: both blocks are `ROOM` bytes long and distinct, and the
            // old one is freed with the layout it was allocated with.
            unsafe {
                let moved = System.alloc(roomy(layout));
                assert!(!moved.is_null());
                std::ptr::copy_nonoverlapping(pointer, moved, layout.size().min(new_size));
                System.dealloc(pointer, roomy(layout));
                moved
            }
        }
    }

    fn bytes(size: usize) -> Layout {
        Layout::from_size_align(size, 8).unwrap()
    }

    /// Allocates 100 bytes, resizes them to `new_size` and frees them. Returns
    /// the live and peak bytes after each of the three steps.
    fn resize(moves: bool, new_size: usize) -> [(usize, usize); 3] {
        let counted = CountingAllocator::new(Scripted { moves });
        let now = || (counted.live(), counted.peak());
        // SAFETY: the block is resized and freed with the layout it has then.
        unsafe {
            let block = counted.alloc(bytes(100));
            assert!(!block.is_null());
            let allocated = now();
            let block = counted.realloc(block, bytes(100), new_size);
            let resized = now();
            counted.dealloc(block, bytes(new_size));
            [allocated, resized, now()]
        }
    }

    #[test]
    fn a_freed_block_leaves_the_peak_and_not_the_live_bytes() {
        let counted = CountingAllocator::new(System);
        // SAFETY: each block is freed once with the layout it was allocated with.
        unsafe {
            let first = counted.alloc(bytes(100));
            let second = counted.alloc_zeroed(bytes(50));
            assert_eq!((counted.live(), counted.peak()), (150, 150));
            counted.dealloc(first, bytes(100));
            assert_eq!((counted.live(), counted.peak()), (50, 150));
            assert_eq!(counted.restart_peak(), 50);
            let third = counted.alloc(bytes(30));
            assert_eq!((counted.live(), counted.peak()), (80, 80));
            counted.dealloc(second, bytes(50));
            counted.dealloc(third, bytes(30));
        }
        assert_eq!((counted.live(), counted.peak()), (0, 80));
    }

    #[test]
    fn growing_in_place_counts_only_the_growth() {
        assert_eq!(resize(false, 250), [(100, 100), (250, 250), (0, 250)]);
    }

    #[test]
    fn growing_by_a_move_counts_both_blocks_at_the_peak() {
        assert_eq!(resize(true, 250), [(100, 100), (250, 350), (0, 350)]);
    }

    #[test]
    fn shrinking_in_place_lowers_the_live_bytes_only() {
        assert_eq!(resize(false, 40), [(100, 100), (40, 100), (0, 100)]);
    }

    #[test]
    fn shrinking_by_a_move_counts_both_blocks_at_the_peak() {
        assert_eq!(resize(true, 40), [(100, 100), (40, 140), (0, 140)]);
    }

    #[test]
    fn the_peak_counts_what_a_call_allocated_and_already_freed() {
        let (length, peak, _) = measure(3, || {
            drop(vec![1u8; 64 * 1024]);
            vec![1u8; 16 * 1024].len()
        });
        assert_eq!(length, 16 * 1024);
        assert!((64 * 1024..80 * 1024).contains(&peak), "{peak} bytes");
    }

    #[test]
    fn what_a_value_holds_leaves_out_what_was_freed_while_building_it() {
        let (value, held) = held(|| {
            drop(vec![1u8; 64 * 1024]);
            vec![1u8; 16 * 1024]
        });
        assert_eq!(value.len(), 16 * 1024);
        assert_eq!(held, 16 * 1024);
    }
}
