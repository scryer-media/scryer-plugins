//! What a grabbed file costs in memory on its way out of the plugin.

use std::alloc::{GlobalAlloc, Layout, System};
use std::pin::pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll, Waker};

use scryer_plugin_pdk::component::{ActionReply, GrabFile, GrabReply, dispatch_action};
use scryer_plugin_pdk::sdk::command::PluginActionResponse;

struct Counting;

static HELD: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

fn grew(bytes: usize) {
    let held = HELD.fetch_add(bytes, Ordering::Relaxed) + bytes;
    PEAK.fetch_max(held, Ordering::Relaxed);
}

// SAFETY: every call goes to `System` unchanged; only counters are added.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        grew(layout.size());
        // SAFETY: the caller keeps `alloc`'s contract.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        HELD.fetch_sub(layout.size(), Ordering::Relaxed);
        // SAFETY: the caller keeps `dealloc`'s contract.
        unsafe { System.dealloc(pointer, layout) }
    }

    /// The old and the new block, as guest memory holds both while it copies.
    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        grew(size);
        HELD.fetch_sub(layout.size(), Ordering::Relaxed);
        // SAFETY: the caller keeps `realloc`'s contract.
        unsafe { System.realloc(pointer, layout, size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

const URL: &str = "https://indexer.example/1.nzb";
const NAME: &str = "Example.nzb";
const TYPE: &str = "application/x-nzb";

/// The response and the most memory held while it was made, file included.
fn respond(body: Vec<u8>, reply: fn(Vec<u8>) -> ActionReply) -> (Vec<u8>, usize) {
    let before = HELD.load(Ordering::Relaxed) - body.capacity();
    PEAK.store(HELD.load(Ordering::Relaxed), Ordering::Relaxed);
    let response = pin!(dispatch_action(
        br#"{"action":"grab"}"#.to_vec(),
        |_| async move { Ok(reply(body)) },
    ))
    .poll(&mut Context::from_waker(Waker::noop()));
    let Poll::Ready(Ok(encoded)) = response else {
        panic!("the action answers at once");
    };
    (encoded, PEAK.load(Ordering::Relaxed) - before)
}

fn as_values(body: Vec<u8>) -> ActionReply {
    PluginActionResponse {
        payload: serde_json::json!({
            "url": URL,
            "body": body,
            "file_name": NAME,
            "content_type": TYPE,
        }),
    }
    .into()
}

fn as_grab(body: Vec<u8>) -> ActionReply {
    GrabReply {
        url: URL.into(),
        body,
        file: Some(GrabFile {
            file_name: Some(NAME.into()),
            content_type: TYPE.into(),
        }),
        ..GrabReply::default()
    }
    .into()
}

/// Every byte value equally often, so that a number takes 3.57 bytes with its
/// comma.
fn file(bytes: usize) -> Vec<u8> {
    (0..bytes).map(|index| (index * 167) as u8).collect()
}

// The counters are process-wide, so this file holds one test that runs.
#[test]
fn a_file_costs_itself_and_its_text() {
    const FILE: usize = 1024 * 1024;
    let (encoded, peak) = respond(file(FILE), as_grab);
    assert_eq!(encoded.capacity(), encoded.len());
    // The request, the names and the test runner's own allocations.
    assert!(
        peak <= FILE + encoded.len() + 64 * 1024,
        "{peak} bytes for a {FILE}-byte file and its {}-byte text",
        encoded.len()
    );
}

/// `cargo test --test grab_reply_memory -- --ignored --nocapture`
#[test]
#[ignore = "a measurement; the old way takes over a gigabyte"]
fn measure_a_15_mb_file() {
    const FILE: usize = 15_000_000;
    let (before, values) = respond(file(FILE), as_values);
    let (after, grab) = respond(file(FILE), as_grab);
    assert!(before == after, "the response changed");
    println!(
        "file {FILE}, response {}: peak {values} as values, {grab} as a grab reply",
        after.len()
    );
}
