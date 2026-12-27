//! What the listener wants to have on the device, against a small server.

#![cfg(feature = "net")]

#[path = "common/server.rs"]
mod server;

use server::Server;
use rustyamp::error::ErrorKind;
use rustyamp::net::calls::{Call, Calls};
use rustyamp::net::download::{Download, Downloaded, Downloads, Failure};
use rustyamp::net::jellyfin::Jellyfin;
use rustyamp::net::stream::{Delivery, StreamOptions, StreamSpec, StreamTrack, Variant};
use rustyamp::net::{Net, NetOptions, Network, Request};
use rustyamp::store::{Namespace, Store};
use std::fs;
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;
use std::thread::sleep;
use std::time::{Duration, Instant};

type Outcome = (String, Result<Downloaded, Failure>);

struct Setup {
    dir: PathBuf,
    server: Server,
    net: Net,
    audio: Arc<Namespace>,
    downloads: Downloads,
    outcomes: Receiver<Outcome>,
}

impl Setup {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("rustyamp-downloads-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        // A connection of its own for each of the tests.
        let net = Net::new(NetOptions { user_agent: name.into(), ..NetOptions::default() }).unwrap();
        let audio = Arc::new(Store::new(&dir).namespace("audio", 1, None));
        let (downloads, outcomes) = Self::open(&dir, &audio, &net);
        Self { dir, server: Server::start(), net, audio, downloads, outcomes }
    }

    fn open(dir: &PathBuf, audio: &Arc<Namespace>, net: &Net) -> (Downloads, Receiver<Outcome>) {
        let parts = Arc::new(Store::new(dir).namespace("downloads", 1, None));
        let (tx, outcomes) = channel();
        let downloads = Downloads::new(audio.clone(), parts, move |id, outcome| {
            let _ = tx.send((id.to_string(), outcome));
        });
        downloads.use_net(net);
        (downloads, outcomes)
    }

    fn download(&self, path: &str, ranged: bool) -> Download {
        Download {
            id: path.into(),
            request: Request::get(self.server.url(path)),
            to: self.dir.join("mine").join(path.trim_start_matches('/')),
            ranged,
            cached_as: None,
            leave_free: 0,
        }
    }

    fn outcome(&self) -> Result<Downloaded, Failure> {
        self.outcomes.recv_timeout(Duration::from_secs(20)).expect("it ends").1
    }

    /// The same track as the player has it.
    fn track(&self, path: &str, key: &str) -> StreamTrack {
        let spec = StreamSpec {
            variants: vec![Variant {
                name: "original".into(),
                bits_per_second: 1_000_000,
                delivery: Delivery::File(Request::get(self.server.url(path))),
                extension: None,
                cache_key: Some(key.into()),
            }],
            seconds: None,
        };
        StreamTrack::new(&self.net, &self.audio, spec, StreamOptions::default())
    }
}

impl Drop for Setup {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn noise(len: usize) -> Vec<u8> {
    let mut x = 88_172_645_463_325_252u64;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

fn until(what: &str, test: impl Fn() -> bool) {
    let since = Instant::now();
    while !test() {
        assert!(since.elapsed() < Duration::from_secs(10), "waited for {what}");
        sleep(Duration::from_millis(3));
    }
}

#[test]
fn files_covers_and_what_is_made_on_request_arrive_whole() {
    let s = Setup::new("whole");
    let data = noise(3_000_000);
    s.server.file("/song", data.clone());
    s.server.made("/made", |_| noise(200_000));
    for (path, ranged, expected) in [("/song", true, data), ("/made", false, noise(200_000))] {
        let download = s.download(path, ranged);
        s.downloads.start(download.clone()).unwrap();
        let done = s.outcome().unwrap();
        assert_eq!((done.bytes, done.from_cache), (expected.len() as u64, false));
        assert!(fs::read(&download.to).unwrap() == expected);
        assert!(!download.to.with_extension("part").exists());
    }
    // Nothing of it stays behind.
    let left = Store::new(&s.dir).namespace("downloads", 1, None).usage();
    assert_eq!(left.bytes, 0, "{left:?}");
}

#[test]
fn what_was_streamed_is_not_fetched_again() {
    let s = Setup::new("cached");
    let data = noise(500_000);
    let key = Jellyfin::original_key("ab-12", "r1");
    s.audio.put(&key, &data);
    s.server.file("/song", data.clone());
    let download = Download { cached_as: Some(key), ..s.download("/song", true) };
    s.downloads.start(download.clone()).unwrap();
    let done = s.outcome().unwrap();
    assert_eq!((done.bytes, done.from_cache), (500_000, true));
    assert!(fs::read(&download.to).unwrap() == data);
    assert!(s.server.hits().is_empty(), "{:?}", s.server.hits().len());
    // The file has changed on the server since: it is fetched.
    let newer = Download { cached_as: Some(Jellyfin::original_key("ab-12", "r2")), ..download };
    s.downloads.start(newer).unwrap();
    assert!(!s.outcome().unwrap().from_cache);
}

#[test]
fn what_is_being_streamed_is_fetched_once_for_both() {
    let s = Setup::new("both");
    let data = noise(2_000_000);
    s.server.file("/song", data.clone());
    s.server.set_rate(2_000_000);
    let track = s.track("/song", "song");
    let stocked = track.stock(true).expect("something to fetch");
    until("the first of it", || s.server.sent() > 200_000);
    let download = Download { cached_as: Some("song".into()), ..s.download("/song", true) };
    s.downloads.start(download.clone()).unwrap();
    s.outcome().unwrap();
    assert!(fs::read(&download.to).unwrap() == data);
    assert!(s.server.sent() < 2_300_000, "{} sent", s.server.sent());
    drop(stocked);
    assert!(s.audio.contains("song"), "the player has it still");
}

#[test]
fn one_that_is_broken_off_goes_on_where_it_was() {
    let s = Setup::new("resumed");
    let data = noise(4_000_000);
    s.server.file("/song", data.clone());
    s.server.set_rate(4_000_000);
    let download = s.download("/song", true);
    s.downloads.start(download.clone()).unwrap();
    until("a part of it", || s.server.sent() > 1_200_000);
    s.downloads.stop("/song", false);
    assert_eq!(s.downloads.going(), 0);
    sleep(Duration::from_millis(400));
    let sent = s.server.sent();
    sleep(Duration::from_millis(200));
    assert!(s.server.sent() == sent && s.outcomes.try_recv().is_err(), "it goes on, or was told of");
    assert!(!download.to.exists());
    // As after a restart.
    let (again, outcomes) = Setup::open(&s.dir, &s.audio, &s.net);
    again.start(download.clone()).unwrap();
    outcomes.recv_timeout(Duration::from_secs(10)).unwrap().1.unwrap();
    assert!(fs::read(&download.to).unwrap() == data);
    assert!(s.server.sent() < 4_600_000, "{} sent for 4000000", s.server.sent());
}

#[test]
fn covers_do_not_wait_for_tracks_nor_for_each_other() {
    let s = Setup::new("covers");
    s.server.file("/song", noise(3_000_000));
    s.server.set_rate_each(1_000_000);
    s.downloads.start(s.download("/song", true)).unwrap();
    for i in 0..5 {
        s.server.file(&format!("/cover{i}"), noise(300_000));
        s.downloads.start(s.download(&format!("/cover{i}"), false)).unwrap();
    }
    let since = Instant::now();
    for _ in 0..5 {
        let (id, outcome) = s.outcomes.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(id.starts_with("/cover") && outcome.is_ok(), "{id}: {outcome:?}");
    }
    assert!(since.elapsed() < Duration::from_secs(2), "{:?}", since.elapsed());
}

#[test]
fn nothing_is_left_of_one_that_is_not_wanted_any_more() {
    let s = Setup::new("unwanted");
    s.server.file("/song", noise(4_000_000));
    s.server.set_rate(4_000_000);
    let files = || {
        let mut left = Vec::new();
        let mut folders = vec![s.dir.join("downloads")];
        while let Some(folder) = folders.pop() {
            for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
                if entry.path().is_dir() { folders.push(entry.path()) } else { left.push(entry.path()) }
            }
        }
        left.retain(|path| path.metadata().is_ok_and(|m| m.len() > 100_000));
        left.len()
    };
    s.downloads.start(s.download("/song", true)).unwrap();
    until("a part of it", || s.server.sent() > 1_200_000);
    assert_eq!(files(), 1);
    s.downloads.stop("/song", true);
    until("it is gone", || files() == 0);
    sleep(Duration::from_millis(300));
    assert_eq!(files(), 0);
}

#[test]
fn a_player_that_comes_or_goes_does_not_begin_it_anew() {
    let s = Setup::new("player");
    let data = noise(4_000_000);
    s.server.file("/song", data.clone());
    s.server.set_rate(4_000_000);
    let download = s.download("/song", true);
    s.downloads.start(download.clone()).unwrap();
    until("a part of it", || s.server.sent() > 1_000_000);
    let players = Net::new(NetOptions { user_agent: "player".into(), ..NetOptions::default() }).unwrap();
    s.downloads.use_players(Some(&players));
    until("more of it", || s.server.sent() > 2_500_000);
    s.downloads.use_players(None);
    s.outcome().unwrap();
    assert!(fs::read(&download.to).unwrap() == data);
    assert!(s.server.sent() < 5_000_000, "{} sent for 4000000", s.server.sent());
}

#[test]
fn it_waits_for_a_network_that_is_not_paid_for_and_for_a_connection() {
    let s = Setup::new("metered");
    s.server.file("/song", noise(100_000));
    let network = |metered, online| Network { id: Some("x".into()), online, metered, told_bits_per_second: None };
    s.net.set_network(network(true, true));
    s.downloads.set_only_free(true);
    s.downloads.start(s.download("/song", true)).unwrap();
    sleep(Duration::from_millis(400));
    assert!(s.server.hits().is_empty());
    s.net.set_network(network(false, false));
    s.downloads.look_again();
    sleep(Duration::from_millis(400));
    assert!(s.server.hits().is_empty());
    s.net.set_network(network(false, true));
    s.downloads.look_again();
    s.outcome().unwrap();
}

#[test]
fn what_cannot_be_had_or_kept_is_said() {
    let s = Setup::new("failed");
    s.downloads.start(s.download("/nothing", true)).unwrap();
    assert!(matches!(s.outcome(), Err(Failure::Fetch(e)) if e.kind == ErrorKind::NotFound));
    s.downloads.start(s.download("/nothing", false)).unwrap();
    assert!(matches!(s.outcome(), Err(Failure::Fetch(e)) if e.kind == ErrorKind::NotFound));
    s.server.file("/song", noise(10_000));
    s.downloads.start(Download { leave_free: u64::MAX / 2, ..s.download("/song", true) }).unwrap();
    assert!(matches!(s.outcome(), Err(Failure::Disk(why)) if why.contains("No space left on device")));
    // Where it is to go there is a file in the way.
    fs::create_dir_all(s.dir.join("mine")).unwrap();
    fs::write(s.dir.join("mine/way"), b"x").unwrap();
    let blocked = Download { to: s.dir.join("mine/way/song"), ..s.download("/song", true) };
    s.downloads.start(blocked).unwrap();
    assert!(matches!(s.outcome(), Err(Failure::Disk(_))));
}

#[test]
fn a_request_that_can_wait_goes_along_with_a_track() {
    let s = Setup::new("along");
    s.server.file("/cover", noise(1_000));
    s.server.file("/song", noise(300_000));
    let calls = Calls::new(s.net.options(), None, None).unwrap();
    let ask = |path: &str, along: f64| {
        let (tx, rx) = channel();
        let call = Call { url: s.server.url(path), along: Duration::from_secs_f64(along), ..Call::default() };
        calls.send(call, move |answer| {
            let _ = tx.send((Instant::now(), answer.unwrap().status));
        });
        rx
    };
    // Nothing goes on: it waits, until there is something to go with.
    let waits = ask("/cover?1", 30.0);
    sleep(Duration::from_millis(400));
    assert!(s.server.hits().is_empty());
    s.downloads.start(s.download("/song", true)).unwrap();
    assert!(waits.recv_timeout(Duration::from_secs(3)).is_ok());
    // While the radio is still on it does not wait at all.
    assert!(ask("/cover?2", 30.0).recv_timeout(Duration::from_millis(500)).is_ok());
    sleep(Duration::from_millis(2_000));
    // At the latest after the time it was given; at once when that is
    // said, or when somebody needs the same thing now.
    let (since, late) = (Instant::now(), ask("/cover?3", 0.6));
    let late = late.recv_timeout(Duration::from_secs(3)).unwrap().0 - since;
    assert!((550..1_200).contains(&late.as_millis()), "{late:?}");
    let waits = ask("/cover?4", 30.0);
    sleep(Duration::from_millis(100));
    Calls::hurry();
    assert!(waits.recv_timeout(Duration::from_secs(1)).is_ok());
    let waits = ask("/cover?5", 30.0);
    sleep(Duration::from_millis(100));
    assert!(ask("/cover?5", 0.0).recv_timeout(Duration::from_secs(1)).is_ok());
    assert!(waits.recv_timeout(Duration::from_secs(1)).is_ok());
}
