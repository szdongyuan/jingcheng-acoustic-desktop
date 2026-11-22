//! Verifies output callbacks do not touch the heap, independently of CPAL.
#[path = "../src/playback_buffer.rs"]
mod playback_buffer;

use playback_buffer::{new, PlaybackSpec};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

struct CountingAllocator;
static WATCHED_ADDRESS: AtomicUsize = AtomicUsize::new(0);
static WATCHED_FREES: AtomicUsize = AtomicUsize::new(0);
static WATCHED_FREE_ON_CALLBACK: AtomicBool = AtomicBool::new(false);
thread_local! {
    static TRACK: Cell<bool> = const { Cell::new(false) };
    static ALLOCS: Cell<usize> = const { Cell::new(0) };
    static DEALLOCS: Cell<usize> = const { Cell::new(0) };
}
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if TRACK.try_with(Cell::get).unwrap_or(false) {
            let _ = ALLOCS.try_with(|count| count.set(count.get() + 1));
        }
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if WATCHED_ADDRESS
            .compare_exchange(ptr as usize, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            WATCHED_FREE_ON_CALLBACK.store(
                TRACK.try_with(Cell::get).unwrap_or(false),
                Ordering::Release,
            );
            WATCHED_FREES.fetch_add(1, Ordering::AcqRel);
        }
        if TRACK.try_with(Cell::get).unwrap_or(false) {
            let _ = DEALLOCS.try_with(|count| count.set(count.get() + 1));
        }
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[test]
fn dropping_a_consumer_with_held_audio_defers_pool_free_off_the_callback() {
    for scenario in 0..3 {
        let spec = PlaybackSpec {
            channels: 2,
            expected_frames: 4,
            block_frames: 2,
            slots: 2,
            prefill_frames: 2,
            max_callback_frames: 2,
        };
        let (mut producer, mut consumer, mut control) = new(spec).unwrap();
        let reporter = control.fault_handle().unwrap();
        producer.push(0, &[1.0, 2.0, 3.0, 4.0]).unwrap();
        if scenario == 2 {
            consumer.corrupt_next_block_for_test();
        }
        control.start().unwrap();
        if scenario == 2 {
            assert_eq!(consumer.fill(&mut [0.0; 2]).copied_frames, 0); // held_fault
        } else {
            assert_eq!(consumer.fill(&mut [0.0; 2]).copied_frames, 1); // partial current
            if scenario == 1 {
                assert_eq!(consumer.fill(&mut [0.0; 6]).copied_frames, 0); // invalid callback
            }
        }
        let address = consumer.held_sample_address().unwrap();
        let before = WATCHED_FREES.load(Ordering::Acquire);
        WATCHED_ADDRESS.store(address, Ordering::Release);
        drop(reporter);
        drop(producer);
        drop(control);
        let ((), allocations, frees) = measured(|| drop(consumer));
        assert_eq!((allocations, frees), (0, 0), "scenario {scenario}");
        let deadline = Instant::now() + Duration::from_secs(3);
        while WATCHED_FREES.load(Ordering::Acquire) == before {
            assert!(
                Instant::now() < deadline,
                "pool was not reclaimed after its last handle exited"
            );
            std::thread::yield_now();
        }
        assert!(
            !WATCHED_FREE_ON_CALLBACK.load(Ordering::Acquire),
            "scenario {scenario}"
        );
    }
}
#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

fn measured<T>(run: impl FnOnce() -> T) -> (T, usize, usize) {
    ALLOCS.with(|count| count.set(0));
    DEALLOCS.with(|count| count.set(0));
    TRACK.with(|track| track.set(true));
    let result = run();
    TRACK.with(|track| track.set(false));
    let allocations = ALLOCS.with(Cell::get);
    let deallocations = DEALLOCS.with(Cell::get);
    (result, allocations, deallocations)
}

#[test]
fn normal_partial_underrun_and_stopped_callbacks_do_not_allocate_or_free() {
    let spec = PlaybackSpec {
        channels: 2,
        expected_frames: 4,
        block_frames: 2,
        slots: 2,
        prefill_frames: 2,
        max_callback_frames: 2,
    };
    let (mut producer, mut consumer, mut control) = new(spec).unwrap();
    let _reporter = control.fault_handle().unwrap();
    producer.push(0, &[1.0, 2.0, 3.0, 4.0]).unwrap();
    control.start().unwrap();
    let mut partial = [0.0; 2];
    let (report, allocs, frees) = measured(|| consumer.fill(&mut partial));
    assert_eq!((report.copied_frames, allocs, frees), (1, 0, 0));
    let mut underrun = [0.0; 4];
    let (report, allocs, frees) = measured(|| consumer.fill(&mut underrun));
    assert_eq!((report.copied_frames, allocs, frees), (1, 0, 0));
    let mut failed = [9.0; 2];
    let (report, allocs, frees) = measured(|| consumer.fill(&mut failed));
    assert_eq!(
        (report.copied_frames, allocs, frees, failed),
        (0, 0, 0, [0.0; 2])
    );
}
