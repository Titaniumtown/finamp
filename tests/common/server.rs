//! A stand-in for a media server, for tests: files with byte ranges,
//! streams made on request from a point in time, a link of a chosen
//! speed shared by every connection, and the ways servers and networks
//! go wrong.

#![allow(dead_code)] // not every user needs all of it

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub type Maker = Arc<dyn Fn(f64) -> Vec<u8> + Send + Sync>;

#[derive(Clone)]
pub enum What {
    /// A file.
    File(Arc<[u8]>),
    /// Made on request, from `startTimeTicks` (in seconds here) on; sent
    /// without a length.
    Made(Maker),
}

#[derive(Default)]
pub struct Faults {
    /// The next requests are answered with these statuses, one each.
    pub statuses: VecDeque<u16>,
    /// The connection is closed once this many bytes of a body have
    /// gone, once for each entry.
    pub drops: VecDeque<u64>,
    /// The body goes quiet for this long after this many bytes, once.
    pub stall: Option<(u64, Duration)>,
    /// Range requests are answered with the whole file.
    pub no_ranges: bool,
    /// No length is sent with the whole file.
    pub no_length: bool,
    /// This long passes before each answer.
    pub delay: Duration,
}

pub struct Route {
    pub what: Mutex<What>,
    pub faults: Mutex<Faults>,
    pub etag: Mutex<Option<String>>,
}

/// One request the server got.
#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    pub path: String,
    /// The first byte asked for, and the one after the last.
    pub range: Option<(u64, Option<u64>)>,
    /// `startTimeTicks`, in seconds.
    pub start: Option<f64>,
    pub headers: HashMap<String, String>,
}

struct Shared {
    routes: Mutex<HashMap<String, Arc<Route>>>,
    hits: Mutex<Vec<Hit>>,
    /// Bytes a second for all connections together; 0 for no limit.
    rate: AtomicU64,
    /// Bytes a second for each connection by itself; 0 for no limit.
    rate_each: AtomicU64,
    /// When the link is next free, as nanoseconds since `epoch`.
    free_at: Mutex<Instant>,
    stop: AtomicBool,
    sent: AtomicU64,
}

pub struct Server {
    pub addr: SocketAddr,
    shared: Arc<Shared>,
}

impl Server {
    pub fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a port");
        let addr = listener.local_addr().unwrap();
        let shared = Arc::new(Shared {
            routes: Mutex::new(HashMap::new()),
            hits: Mutex::new(Vec::new()),
            rate: AtomicU64::new(0),
            rate_each: AtomicU64::new(0),
            free_at: Mutex::new(Instant::now()),
            stop: AtomicBool::new(false),
            sent: AtomicU64::new(0),
        });
        let for_thread = shared.clone();
        thread::spawn(move || {
            for stream in listener.incoming() {
                if for_thread.stop.load(Ordering::Acquire) {
                    break;
                }
                if let Ok(stream) = stream {
                    let shared = for_thread.clone();
                    thread::spawn(move || {
                        let _ = serve(stream, &shared);
                    });
                }
            }
        });
        Self { addr, shared }
    }

    pub fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    pub fn file(&self, path: &str, data: impl Into<Arc<[u8]>>) -> Arc<Route> {
        self.route(path, What::File(data.into()))
    }

    pub fn made(&self, path: &str, maker: impl Fn(f64) -> Vec<u8> + Send + Sync + 'static) -> Arc<Route> {
        self.route(path, What::Made(Arc::new(maker)))
    }

    fn route(&self, path: &str, what: What) -> Arc<Route> {
        let route = Arc::new(Route {
            what: Mutex::new(what),
            faults: Mutex::new(Faults::default()),
            etag: Mutex::new(Some("\"v1\"".into())),
        });
        self.shared.routes.lock().unwrap().insert(path.to_string(), route.clone());
        route
    }

    /// The speed of the link, in bytes a second, for everything
    /// together; 0 for as fast as it goes.
    pub fn set_rate(&self, bytes_per_second: u64) {
        self.shared.rate.store(bytes_per_second, Ordering::Release);
        *self.shared.free_at.lock().unwrap() = Instant::now();
    }

    /// A limit on every connection by itself: what a server that is
    /// the slow part, and not the link, looks like.
    #[allow(dead_code)]
    pub fn set_rate_each(&self, bytes_per_second: u64) {
        self.shared.rate_each.store(bytes_per_second, Ordering::Release);
    }

    pub fn hits(&self) -> Vec<Hit> {
        self.shared.hits.lock().unwrap().clone()
    }

    pub fn hits_to(&self, path: &str) -> Vec<Hit> {
        self.hits().into_iter().filter(|h| h.path == path).collect()
    }

    /// Body bytes sent so far.
    pub fn sent(&self) -> u64 {
        self.shared.sent.load(Ordering::Acquire)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.addr);
    }
}

/// Sends `data` at the link's speed. Returns false when the other side
/// has gone.
fn send(stream: &mut TcpStream, shared: &Shared, data: &[u8], framed: bool) -> bool {
    let mut at = 0;
    while at < data.len() {
        let rate = shared.rate.load(Ordering::Acquire);
        let each = shared.rate_each.load(Ordering::Acquire);
        let piece = match (rate, each) {
            (0, 0) => data.len() - at,
            (0, each) => ((each / 25).max(1) as usize).min(data.len() - at),
            (rate, _) => ((rate / 25).max(1) as usize).min(data.len() - at),
        };
        if each > 0 {
            thread::sleep(Duration::from_secs_f64(piece as f64 / each as f64));
        }
        if rate > 0 {
            // Each piece takes its turn on the link.
            let wait = {
                let mut free_at = shared.free_at.lock().unwrap();
                let now = Instant::now();
                let start = (*free_at).max(now);
                *free_at = start + Duration::from_secs_f64(piece as f64 / rate as f64);
                free_at.saturating_duration_since(now)
            };
            thread::sleep(wait);
        }
        let part = &data[at..at + piece];
        let ok = if framed {
            write!(stream, "{:x}\r\n", part.len()).is_ok() && stream.write_all(part).is_ok() && stream.write_all(b"\r\n").is_ok()
        } else {
            stream.write_all(part).is_ok()
        };
        if !ok || stream.flush().is_err() {
            return false;
        }
        shared.sent.fetch_add(piece as u64, Ordering::AcqRel);
        at += piece;
    }
    true
}

fn serve(stream: TcpStream, shared: &Shared) -> std::io::Result<()> {
    stream.set_nodelay(true)?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut stream = stream;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            return Ok(());
        }
        let target = line.split_whitespace().nth(1).unwrap_or("/").to_string();
        let mut headers = HashMap::new();
        loop {
            let mut header = String::new();
            if reader.read_line(&mut header)? == 0 || header.trim().is_empty() {
                break;
            }
            if let Some((name, value)) = header.split_once(':') {
                headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
            }
        }
        let (path, query) = target.split_once('?').unwrap_or((&target, ""));
        let start = query
            .split('&')
            .filter_map(|pair| pair.split_once('='))
            .find(|(name, _)| name.eq_ignore_ascii_case("startTimeTicks"))
            .and_then(|(_, ticks)| ticks.parse::<f64>().ok())
            .map(|ticks| ticks / 1e7);
        let range = headers.get("range").and_then(|r| r.strip_prefix("bytes=")).and_then(|r| {
            let (a, b) = r.split_once('-')?;
            Some((a.parse::<u64>().ok()?, b.parse::<u64>().ok().map(|b| b + 1)))
        });
        shared.hits.lock().unwrap().push(Hit { path: path.to_string(), range, start, headers: headers.clone() });
        let route = shared.routes.lock().unwrap().get(path).cloned();
        let Some(route) = route else {
            stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")?;
            continue;
        };
        let (status, drop_at, stall, no_ranges, no_length, delay) = {
            let mut faults = route.faults.lock().unwrap();
            let status = faults.statuses.pop_front();
            let drop_at = if status.is_none() { faults.drops.pop_front() } else { None };
            let stall = if status.is_none() { faults.stall.take() } else { None };
            (status, drop_at, stall, faults.no_ranges, faults.no_length, faults.delay)
        };
        thread::sleep(delay);
        if let Some(status) = status {
            write!(stream, "HTTP/1.1 {status} Fault\r\nContent-Length: 0\r\nRetry-After: 0\r\n\r\n")?;
            continue;
        }
        let what = route.what.lock().unwrap().clone();
        let etag = route.etag.lock().unwrap().clone().map(|t| format!("ETag: {t}\r\n")).unwrap_or_default();
        let (body, framed): (Arc<[u8]>, bool) = match what {
            What::Made(maker) => {
                stream.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n")?;
                (maker(start.unwrap_or(0.0)).into(), true)
            }
            What::File(data) => {
                let len = data.len() as u64;
                // If-Range with another tag: the file is not the one the
                // asker has part of, so it gets all of the new one.
                let stale = headers.get("if-range").is_some_and(|tag| Some(format!("ETag: {tag}\r\n")) != Some(etag.clone()));
                match range.filter(|_| !no_ranges && !stale) {
                    Some((from, _)) if from >= len && len > 0 => {
                        write!(stream, "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{len}\r\nContent-Length: 0\r\n\r\n")?;
                        continue;
                    }
                    Some((from, to)) => {
                        let to = to.unwrap_or(len).min(len);
                        write!(
                            stream,
                            "HTTP/1.1 206 Partial Content\r\n{etag}Accept-Ranges: bytes\r\nContent-Range: bytes {from}-{}/{len}\r\nContent-Length: {}\r\n\r\n",
                            to.saturating_sub(1),
                            to - from
                        )?;
                        (data[from as usize..to as usize].into(), false)
                    }
                    None if no_length => {
                        stream.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n")?;
                        (data, true)
                    }
                    None => {
                        write!(stream, "HTTP/1.1 200 OK\r\n{etag}Content-Length: {len}\r\n\r\n")?;
                        (data, false)
                    }
                }
            }
        };
        let mut sent = 0usize;
        let mut cuts: Vec<(usize, Option<Duration>)> = Vec::new();
        if let Some((after, long)) = stall {
            cuts.push(((after as usize).min(body.len()), Some(long)));
        }
        if let Some(after) = drop_at {
            cuts.push(((after as usize).min(body.len()), None));
        }
        cuts.sort_by_key(|c| c.0);
        for (at, stall) in cuts {
            if !send(&mut stream, shared, &body[sent..at.max(sent)], framed) {
                return Ok(());
            }
            sent = at.max(sent);
            match stall {
                Some(long) => thread::sleep(long),
                // The connection goes, mid-body.
                None => return Ok(()),
            }
        }
        if !send(&mut stream, shared, &body[sent..], framed) {
            return Ok(());
        }
        if framed {
            stream.write_all(b"0\r\n\r\n")?;
        }
        stream.flush()?;
    }
}
