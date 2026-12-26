//! What the time-critical threads may not do: ask for memory.
//!
//! The device's callback must never wait, and asking for memory can mean
//! waiting. The engine thread runs half a second ahead of it, so it has
//! more leeway, but in steady playback it should not need any either.
//! Counted here with an allocator that notes which thread is asking.

#![cfg(target_os = "linux")]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use rustyamp::analysis::{RampPoint, TrackProfile};
use rustyamp::cache::TrackAnalysis;
use rustyamp::decode::{FileSource, MemoryBytes, TrackDecoder};
use rustyamp::fades::{FadeMode, FadeSettings};
use rustyamp::output::{buffer, ManualOutput};
use rustyamp::player::{Player, PlayerEvent, PlayerOptions, QueueItem};
use rustyamp::source::PcmSource;
use rustyamp::CHANNELS;

struct Counting;

static ENGINE: AtomicU64 = AtomicU64::new(0);
static DECODE: AtomicU64 = AtomicU64::new(0);

thread_local! {
    /// Requests made by this thread.
    static MINE: Cell<u64> = const { Cell::new(0) };
    /// 1: the engine thread, 2: a decode thread.
    static KIND: Cell<u8> = const { Cell::new(0) };
}

fn note() {
    let _ = MINE.try_with(|c| c.set(c.get() + 1));
    let mut kind = KIND.try_with(Cell::get).unwrap_or(0);
    if kind == 0 {
        // A thread gets its name as it starts; until it has one of ours,
        // look each time.
        let mut name = [0u8; 16];
        // SAFETY: PR_GET_NAME writes at most 16 bytes to the buffer given.
        unsafe { libc::prctl(libc::PR_GET_NAME, name.as_mut_ptr()) };
        kind = if name.starts_with(b"rustyamp-engine") {
            1
        } else if name.starts_with(b"rustyamp-decode") {
            2
        } else {
            0
        };
        let _ = KIND.try_with(|k| k.set(kind));
    }
    match kind {
        1 => ENGINE.fetch_add(1, Ordering::Relaxed),
        2 => DECODE.fetch_add(1, Ordering::Relaxed),
        _ => 0,
    };
}

// SAFETY: every call goes to the system allocator unchanged.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        note();
        System.alloc(layout)
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        note();
        System.alloc_zeroed(layout)
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout)
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        note();
        System.realloc(ptr, layout, new_size)
    }
}

#[global_allocator]
static COUNTING: Counting = Counting;

fn mine() -> u64 {
    MINE.with(Cell::get)
}

const RATE: u32 = 48_000;

#[test]
fn the_device_side_never_asks_for_memory() {
    // Everything a device callback does goes through `Drain::fill`. Every
    // path through it: plain playing, running dry, pausing and resuming,
    // dropping what is buffered after a jump, holding, and the end.
    let (mut feed, mut drain) = buffer(RATE, 1.0, 0.5, std::thread::current());
    let audio = vec![0.25f32; 4_800 * CHANNELS];
    let mut out = vec![0.0f32; 1_024 * CHANNELS];
    let mut odd = vec![0.0f32; 333 * CHANNELS];
    feed.set_finished(false);
    let mut asked = 0;
    let mut fills = 0;
    let mut fill = |drain: &mut rustyamp::output::Drain, out: &mut [f32]| {
        let before = mine();
        drain.fill(out);
        asked += mine() - before;
        fills += 1;
    };
    for round in 0..6 {
        feed.push(&audio);
        feed.push(&audio);
        fill(&mut drain, &mut out);
        fill(&mut drain, &mut odd);
        match round {
            0 => {}
            1 => {
                feed.set_paused(true);
                fill(&mut drain, &mut out);
                fill(&mut drain, &mut out);
                feed.set_paused(false);
            }
            2 => {
                feed.flush();
                feed.push(&audio);
            }
            3 => {
                feed.set_hold(true);
                fill(&mut drain, &mut out);
                feed.set_hold(false);
            }
            4 => {
                feed.set_paused(true);
                feed.flush();
                fill(&mut drain, &mut out);
                feed.set_paused(false);
            }
            _ => feed.set_finished(true),
        }
        // Until it runs dry, and past that.
        for _ in 0..14 {
            fill(&mut drain, &mut out);
            fill(&mut drain, &mut odd);
        }
        drain.set_latency_frames(480);
    }
    assert!(feed.stats().underrun_frames > 0, "running dry was not among the cases");
    assert_eq!(asked, 0, "memory was asked for in {fills} fills");
}

fn wav(frames: u32, mark: i16) -> Arc<[u8]> {
    let data_len = frames * 4;
    let mut v = Vec::with_capacity(44 + data_len as usize);
    v.extend_from_slice(b"RIFF");
    v.extend_from_slice(&(36 + data_len).to_le_bytes());
    v.extend_from_slice(b"WAVEfmt ");
    v.extend_from_slice(&16u32.to_le_bytes());
    v.extend_from_slice(&1u16.to_le_bytes());
    v.extend_from_slice(&2u16.to_le_bytes());
    v.extend_from_slice(&RATE.to_le_bytes());
    v.extend_from_slice(&(RATE * 4).to_le_bytes());
    v.extend_from_slice(&4u16.to_le_bytes());
    v.extend_from_slice(&16u16.to_le_bytes());
    v.extend_from_slice(b"data");
    v.extend_from_slice(&data_len.to_le_bytes());
    for i in 0..frames {
        let s = ((i % 200) as i16 - 100) * (mark / 100);
        v.extend_from_slice(&s.to_le_bytes());
        v.extend_from_slice(&s.to_le_bytes());
    }
    v.into()
}

fn track(id: u64, frames: u32, mark: i16) -> QueueItem {
    let bytes = wav(frames, mark);
    let ramp = vec![RampPoint { db: -51.0, t: 0.0 }, RampPoint { db: 0.0, t: 1.0 }];
    let profile =
        TrackProfile { rate: RATE, frames_total: u64::from(frames), start_ramp: ramp.clone(), end_ramp: ramp, ..Default::default() };
    QueueItem {
        id,
        open: Arc::new(move |rate| {
            let track = TrackDecoder::open(Box::new(MemoryBytes(bytes.clone())), Some("wav")).map_err(|e| e.to_string())?;
            Ok(Box::new(FileSource::new(track, rate).map_err(|e| e.to_string())?) as Box<dyn PcmSource>)
        }),
        analysis: Some(Arc::new(TrackAnalysis { profile, edges: Default::default() })),
        tag: Default::default(),
        level: Default::default(),
        rate: None,
    }
}

#[test]
fn the_engine_thread_asks_for_no_memory_while_a_track_just_plays() {
    // Two tracks of forty seconds with a crossfade of four between them.
    let seconds = |s: f32| (s * RATE as f32) as u32;
    let (output, out) = ManualOutput::new(RATE);
    let fades = FadeSettings { mode: FadeMode::Crossfade, crossfade_secs: 4.0, max_fade_secs: 8.0, ..Default::default() };
    let player = Player::new(Box::new(output), PlayerOptions { fades, ..Default::default() }).expect("starts");
    player.set_queue(vec![track(1, seconds(40.0), 8_000), track(2, seconds(40.0), 6_000)], 0, 0);

    let mut block = vec![0.0f32; 4_800 * CHANNELS];
    let mut pulled = 0u32;
    let mut play_to = |secs: f32| {
        while pulled < seconds(secs) {
            assert_eq!(out.pull(&mut block, Duration::from_secs(5)), block.len() / CHANNELS, "ran dry at {pulled}");
            pulled += 4_800;
        }
        // Let the engine finish what the last pull set off.
        std::thread::sleep(Duration::from_millis(60));
        (ENGINE.load(Ordering::Relaxed), DECODE.load(Ordering::Relaxed))
    };
    let start = play_to(4.0);
    let alone = play_to(30.0);
    let fading = play_to(42.0);
    let after = play_to(70.0);
    let per_second = |a: (u64, u64), b: (u64, u64), secs: f32| ((b.0 - a.0) as f32 / secs, (b.1 - a.1) as f32 / secs);
    let (first, join, second) = (per_second(start, alone, 26.0), per_second(alone, fading, 12.0), per_second(fading, after, 28.0));
    println!("requests for memory a second, engine and decode threads:");
    println!("  first track alone   {:6.2} {:6.2}", first.0, first.1);
    println!("  through the join    {:6.2} {:6.2}", join.0, join.1);
    println!("  second track alone  {:6.2} {:6.2}", second.0, second.1);
    assert!(!player.events().try_iter().any(|e| matches!(e, PlayerEvent::TrackError { .. })));
    assert_eq!(first.0, 0.0, "the engine thread asked for memory while the first track played");
    assert_eq!(second.0, 0.0, "the engine thread asked for memory while the second track played");
}
