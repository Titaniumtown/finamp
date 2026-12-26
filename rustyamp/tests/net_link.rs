//! The application's requests, reports and remote connection, against a
//! small server that notes what it is asked.

#![cfg(feature = "net")]

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rustyamp::net::calls::{Answer, Call, Calls};
use rustyamp::net::remote::{Remote, RemoteConnection, RemoteEvent};
use rustyamp::net::reports::{Kind, Place, Report, Reports};
use rustyamp::net::{Net, NetOptions, Network};
use rustyamp::store::{Namespace, Store};
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::{handshake::derive_accept_key, protocol::Role, Message, WebSocket};

#[derive(Clone, Debug)]
struct Asked {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
    connection: u64,
}

type Handler = dyn Fn(&Asked) -> (u16, Vec<(String, String)>, Vec<u8>) + Send + Sync;

struct Server {
    addr: SocketAddr,
    asked: Arc<Mutex<Vec<Asked>>>,
    sockets: mpsc::Receiver<WebSocket<TcpStream>>,
}

impl Server {
    fn start(handler: impl Fn(&Asked) -> (u16, Vec<(String, String)>, Vec<u8>) + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let (handler, for_thread): (Arc<Handler>, _) = (Arc::new(handler), asked.clone());
        let (opened, sockets) = mpsc::channel();
        thread::spawn(move || {
            for (connection, stream) in listener.incoming().flatten().enumerate() {
                let (handler, asked, opened) = (handler.clone(), for_thread.clone(), opened.clone());
                thread::spawn(move || serve(stream, connection as u64, &*handler, &asked, &opened));
            }
        });
        Self { addr, asked, sockets }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    fn asked(&self) -> Vec<Asked> {
        self.asked.lock().unwrap().clone()
    }

    fn paths(&self) -> Vec<String> {
        self.asked().into_iter().map(|a| a.path).collect()
    }
}

fn serve(
    stream: TcpStream,
    connection: u64,
    handler: &Handler,
    asked: &Mutex<Vec<Asked>>,
    opened: &mpsc::Sender<WebSocket<TcpStream>>,
) -> Option<()> {
    let mut stream = stream;
    let mut reader = BufReader::new(stream.try_clone().ok()?);
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).ok()? == 0 {
            return None;
        }
        let mut words = line.split_whitespace();
        let (method, path) = (words.next()?.to_string(), words.next()?.to_string());
        let mut headers = HashMap::new();
        loop {
            let mut header = String::new();
            reader.read_line(&mut header).ok()?;
            let Some((name, value)) = header.trim().split_once(':') else { break };
            headers.insert(name.to_ascii_lowercase(), value.trim().to_string());
        }
        let mut body = vec![0; headers.get("content-length").and_then(|l| l.parse().ok()).unwrap_or(0)];
        reader.read_exact(&mut body).ok()?;
        let one = Asked { method, path, headers, body, connection };
        asked.lock().unwrap().push(one.clone());
        if let Some(key) = one.headers.get("sec-websocket-key") {
            let accept = derive_accept_key(key.as_bytes());
            write!(stream, "HTTP/1.1 101 Switching\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: {accept}\r\n\r\n").ok()?;
            opened.send(WebSocket::from_raw_socket(stream, Role::Server, None)).ok()?;
            return None;
        }
        let (status, more, body) = handler(&one);
        let more: String = more.iter().map(|(k, v)| format!("{k}: {v}\r\n")).collect();
        write!(stream, "HTTP/1.1 {status} X\r\n{more}Content-Length: {}\r\n\r\n", body.len()).ok()?;
        stream.write_all(&body).ok()?;
    }
}

fn folder(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("rustyamp-link-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn kept(dir: &std::path::Path, name: &str) -> Arc<Namespace> {
    Arc::new(Store::new(dir).namespace(name, 1, None))
}

fn get(calls: &Calls, call: Call) -> Answer {
    let (tx, rx) = mpsc::channel();
    calls.send(call, move |answer| drop(tx.send(answer)));
    rx.recv_timeout(Duration::from_secs(10)).expect("an answer").expect("a good one")
}

fn until(what: &str, mut test: impl FnMut() -> bool) {
    let begun = Instant::now();
    while !test() {
        assert!(begun.elapsed() < Duration::from_secs(10), "{what}: did not happen");
        thread::sleep(Duration::from_millis(5));
    }
}

fn options() -> NetOptions {
    NetOptions::default()
}

#[test]
fn a_request_goes_out_as_it_was_made_and_an_error_status_is_an_answer() {
    let server = Server::start(|asked| match asked.path.as_str() {
        "/gone" => (404, vec![], b"no".to_vec()),
        "/moved" => (302, vec![("Location".into(), "/there".into())], vec![]),
        _ => (201, vec![("X-Two".into(), "2".into())], asked.body.iter().rev().copied().collect()),
    });
    let calls = Calls::new(&options(), None, None).unwrap();
    let answer = get(
        &calls,
        Call {
            method: "POST".into(),
            url: server.url("/a?b=c%20d"),
            headers: vec![("X-One".into(), "1".into())],
            body: b"abc".to_vec(),
            ..Call::default()
        },
    );
    assert_eq!((answer.status, answer.body.as_slice(), answer.remembered), (201, b"cba".as_slice(), false));
    assert!(answer.headers.iter().any(|(k, v)| k == "x-two" && v == "2"));
    let asked = server.asked().remove(0);
    assert_eq!((asked.method.as_str(), asked.path.as_str()), ("POST", "/a?b=c%20d"));
    assert_eq!(asked.headers["x-one"], "1");
    assert_eq!(get(&calls, Call { url: server.url("/gone"), ..Call::default() }).status, 404);
    // Where it has moved to is gone to only when that is asked for.
    assert_eq!(get(&calls, Call { url: server.url("/moved"), ..Call::default() }).status, 302);
    assert_eq!(get(&calls, Call { url: server.url("/moved"), follow: true, ..Call::default() }).status, 201);
    assert!(server.asked().iter().all(|a| a.connection == 0), "one connection carries it all");
}

#[test]
fn the_token_does_not_go_along_to_another_server() {
    let other = Server::start(|_| (200, vec![], vec![]));
    // The same machine under another name is another server.
    let to = format!("http://localhost:{}/x", other.addr.port());
    let server = Server::start(move |_| (302, vec![("Location".into(), to.clone())], vec![]));
    let calls = Calls::new(&options(), None, None).unwrap();
    let headers = vec![("Authorization".into(), "secret".into()), ("X-Other".into(), "1".into())];
    let answer = get(&calls, Call { url: server.url("/"), headers, follow: true, ..Call::default() });
    assert_eq!(answer.status, 200);
    let asked = other.asked().remove(0);
    assert!(!asked.headers.contains_key("authorization"));
    assert_eq!(asked.headers["x-other"], "1");
}

#[test]
fn the_same_question_at_once_is_asked_once_and_one_nobody_waits_for_is_broken_off() {
    let server = Server::start(|asked| {
        thread::sleep(Duration::from_millis(300));
        (200, vec![], asked.path.clone().into_bytes())
    });
    let calls = Calls::new(&options(), None, None).unwrap();
    let (tx, rx) = mpsc::channel();
    for _ in 0..5 {
        let tx = tx.clone();
        calls.send(Call { url: server.url("/one"), ..Call::default() }, move |a| drop(tx.send(a.unwrap().body)));
    }
    // Another user's is another question.
    let headers = vec![("Authorization".into(), "b".into())];
    let theirs = tx.clone();
    calls.send(Call { url: server.url("/one"), headers, ..Call::default() }, move |a| drop(theirs.send(a.unwrap().body)));
    for _ in 0..6 {
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap().as_slice(), b"/one");
    }
    assert_eq!(server.paths().len(), 2);
    let told = Arc::new(AtomicBool::new(false));
    let tell = told.clone();
    let id = calls.send(Call { url: server.url("/two"), ..Call::default() }, move |_| tell.store(true, Ordering::Release));
    thread::sleep(Duration::from_millis(50));
    calls.cancel(id);
    thread::sleep(Duration::from_millis(500));
    assert!(!told.load(Ordering::Acquire));
    // Nor does it stand in the way of the next.
    assert_eq!(get(&calls, Call { url: server.url("/two"), ..Call::default() }).status, 200);
}

#[test]
fn an_answer_is_remembered_and_put_right_behind_the_scenes() {
    let version = Arc::new(AtomicU64::new(1));
    let served = version.clone();
    let server = Server::start(move |_| (200, vec![], served.load(Ordering::Acquire).to_string().into_bytes()));
    let dir = folder("remembered");
    let ask = |calls: &Calls, fresh| {
        let headers = vec![("Authorization".to_string(), "very-secret".to_string())];
        let answer = get(calls, Call { url: server.url("/list"), headers, remember: true, fresh, ..Call::default() });
        (String::from_utf8(answer.body.to_vec()).unwrap(), answer.remembered)
    };
    let changed = Arc::new(AtomicU64::new(0));
    let open = || {
        let calls = Calls::new(&options(), Some(kept(&dir, "answers")), None).unwrap();
        let count = changed.clone();
        calls.on_change(move |url, _| {
            assert!(url.ends_with("/list"));
            count.fetch_add(1, Ordering::AcqRel);
        });
        calls
    };
    let calls = open();
    assert_eq!(ask(&calls, false), ("1".into(), false));
    // At once after, it is not even checked.
    assert_eq!(ask(&calls, false), ("1".into(), true));
    assert_eq!(server.paths().len(), 1);
    // The token is not written anywhere.
    fn files(dir: &std::path::Path, out: &mut Vec<Vec<u8>>) {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            if entry.path().is_dir() {
                files(&entry.path(), out);
            } else {
                // One that is being written is renamed when it is whole.
                match std::fs::read(entry.path()) {
                    Ok(data) => out.push(data),
                    Err(e) => assert_eq!(e.kind(), std::io::ErrorKind::NotFound, "{e}"),
                }
            }
        }
    }
    let mut all = Vec::new();
    until("it to be written down", || {
        all.clear();
        files(&dir, &mut all);
        !all.is_empty()
    });
    assert!(all.iter().all(|f| !f.windows(11).any(|w| w == b"very-secret")));

    version.store(2, Ordering::Release);
    assert_eq!(ask(&calls, true), ("2".into(), false), "asked to be fresh, it is");
    // Something is changed on the server: what was remembered is not shown.
    version.store(3, Ordering::Release);
    thread::sleep(Duration::from_millis(5));
    get(&calls, Call { method: "POST".into(), url: server.url("/change"), ..Call::default() });
    // What is asked in the same millisecond as a change is not remembered.
    thread::sleep(Duration::from_millis(5));
    assert_eq!(ask(&calls, false), ("3".into(), false));
    // And it is remembered from one start of the application to the next,
    // once it is written down.
    thread::sleep(Duration::from_millis(100));
    drop(calls);
    let calls = open();
    assert_eq!(ask(&calls, false), ("3".into(), true));
    assert_eq!(changed.load(Ordering::Acquire), 0);
    drop(calls);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn what_was_asked_before_a_change_does_not_answer_what_is_asked_after() {
    let version = Arc::new(AtomicU64::new(1));
    let served = version.clone();
    let server = Server::start(move |asked| {
        let now = served.load(Ordering::Acquire);
        if asked.path == "/list" && now == 1 {
            thread::sleep(Duration::from_millis(600));
        }
        (200, vec![("Set-Cookie".into(), "session=very-secret".into())], now.to_string().into_bytes())
    });
    let dir = folder("overtaken");
    let calls = Calls::new(&options(), Some(kept(&dir, "answers")), None).unwrap();
    let list = || Call { url: server.url("/list"), remember: true, ..Call::default() };
    let (tx, first) = mpsc::channel();
    calls.send(list(), move |answer| drop(tx.send(answer)));
    until("it to be asked", || server.asked().len() == 1);
    thread::sleep(Duration::from_millis(5));
    version.store(2, Ordering::Release);
    get(&calls, Call { method: "POST".into(), url: server.url("/change"), ..Call::default() });
    thread::sleep(Duration::from_millis(5));
    assert_eq!(get(&calls, list()).body.as_slice(), b"2");
    assert_eq!(first.recv_timeout(Duration::from_secs(5)).unwrap().unwrap().body.as_slice(), b"1");
    // Nor does the old one, which came later, take the place of the new.
    assert_eq!(get(&calls, list()).body.as_slice(), b"2");
    // What lets one in is given on, and not written down.
    until("it to be written down", || kept(&dir, "answers").usage().bytes > 0);
    drop(calls);
    fn holds(dir: &std::path::Path, what: &[u8]) -> bool {
        std::fs::read_dir(dir).unwrap().flatten().any(|entry| {
            let path = entry.path();
            if path.is_dir() { holds(&path, what) } else { std::fs::read(path).unwrap().windows(what.len()).any(|w| w == what) }
        })
    }
    assert!(!holds(&dir, b"very-secret"));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
#[ignore = "takes half a minute: an answer is new for twenty seconds"]
fn an_old_answer_is_given_at_once_and_word_comes_that_it_changed() {
    let version = Arc::new(AtomicU64::new(1));
    let served = version.clone();
    let server = Server::start(move |_| {
        thread::sleep(Duration::from_millis(300));
        (200, vec![], served.load(Ordering::Acquire).to_string().into_bytes())
    });
    let dir = folder("old");
    let calls = Calls::new(&options(), Some(kept(&dir, "answers")), None).unwrap();
    let (tx, changed) = mpsc::channel();
    let tx = Mutex::new(tx);
    calls.on_change(move |url, tags| drop(tx.lock().unwrap().send(format!("{} {url}", tags.join(",")))));
    let ask = |tag: &str| get(&calls, Call { url: server.url("/list"), remember: true, tag: tag.into(), ..Call::default() });
    assert!(!ask("a").remembered);
    thread::sleep(Duration::from_secs(21));
    // The same still: nobody is told.
    let begun = Instant::now();
    assert!(ask("b").remembered && begun.elapsed() < Duration::from_millis(200));
    // Asked again while the server is being asked: at once as well.
    assert!(ask("b").remembered && begun.elapsed() < Duration::from_millis(250));
    assert!(changed.recv_timeout(Duration::from_secs(1)).is_err());
    version.store(2, Ordering::Release);
    thread::sleep(Duration::from_secs(21));
    assert_eq!(ask("c").body.as_slice(), b"1");
    assert_eq!(ask("d").body.as_slice(), b"1");
    let word = changed.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(word.starts_with("c,d http") && word.ends_with("/list"), "{word}");
    assert_eq!(ask("e").body.as_slice(), b"2");
    drop(calls);
    let _ = std::fs::remove_dir_all(dir);
}

fn report(kind: Kind, path: &str, item: &str) -> Report {
    Report { kind, path: path.into(), body: json!({"ItemId": item}), account: "me".into() }
}

fn bodies(server: &Server) -> Vec<(String, Value)> {
    server.asked().iter().map(|a| (a.path.clone(), serde_json::from_slice(&a.body).unwrap())).collect()
}

#[test]
fn reports_go_out_in_order_and_the_place_is_told_in_between() {
    let server = Server::start(|_| (204, vec![], vec![]));
    let headers = vec![("Authorization".to_string(), "token".to_string())];
    let net = Net::new(NetOptions { headers, ..options() }).unwrap();
    let paused = Arc::new(AtomicBool::new(false));
    let is_paused = paused.clone();
    let place: Place = Arc::new(move || Some((12.5, is_paused.load(Ordering::Acquire))));
    let reports = Reports::new(place, None, |_, _| panic!("refused"));
    reports.use_net(&net, &server.url("/base/"), "me");
    reports.send(report(Kind::Counts, "/Playing/Stopped", "a"), None);
    let beat = Some((report(Kind::State, "/Playing/Progress", "b"), Duration::from_millis(500)));
    reports.send(report(Kind::Counts, "/Playing", "b"), beat);
    until("the place", || server.asked().len() >= 5);
    let all = bodies(&server);
    assert_eq!(all[0], ("/base/Playing/Stopped".into(), json!({"ItemId": "a"})));
    assert_eq!(all[1], ("/base/Playing".into(), json!({"ItemId": "b"})));
    assert_eq!(
        all[2],
        ("/base/Playing/Progress".into(), json!({"ItemId": "b", "PositionTicks": 125_000_000, "IsPaused": false}))
    );
    assert_eq!(server.asked()[0].headers["authorization"], "token");
    // After the last track nothing more is said.
    reports.send(report(Kind::Counts, "/Playing/Stopped", "b"), None);
    until("the stop", || server.paths().last().unwrap().ends_with("Stopped"));
    let count = server.asked().len();
    thread::sleep(Duration::from_millis(900));
    assert_eq!(server.asked().len(), count);
}

#[test]
fn what_counts_is_kept_until_the_server_has_it() {
    let dir = folder("reports");
    let answer = Arc::new(AtomicU64::new(503));
    let status = answer.clone();
    let server = Server::start(move |asked| {
        let refused = asked.path.ends_with("/bad");
        (if refused { 400 } else { status.load(Ordering::Acquire) as u16 }, vec![], vec![])
    });
    let nowhere: Place = Arc::new(|| None);
    {
        let net = Net::new(options()).unwrap();
        let reports = Reports::new(nowhere.clone(), Some(kept(&dir, "reports")), |_, _| {});
        reports.use_net(&net, &server.url(""), "me");
        // Without a connection nothing is even tried.
        net.set_network(Network { online: false, ..Network::default() });
        reports.send(report(Kind::Counts, "/Playing", "a"), None);
        reports.send(report(Kind::Counts, "/Playing/Stopped", "a"), None);
        thread::sleep(Duration::from_millis(200));
        assert_eq!(server.asked().len(), 0);
        // With one, a server that is out of order is tried again later.
        net.set_network(Network { online: true, ..Network::default() });
        reports.nudge();
        until("a try", || !server.asked().is_empty());
        assert_eq!(reports.waiting(), 2);
    }
    // The next start of the application: another user's are left alone.
    let net = Net::new(options()).unwrap();
    answer.store(204, Ordering::Release);
    let refusals = Arc::new(Mutex::new(Vec::new()));
    let refused = refusals.clone();
    let reports = Reports::new(nowhere.clone(), Some(kept(&dir, "reports")), move |report, status| {
        refused.lock().unwrap().push((report.path.clone(), status));
    });
    let before = server.asked().len();
    reports.use_net(&net, &server.url(""), "somebody else");
    thread::sleep(Duration::from_millis(200));
    assert_eq!(server.asked().len(), before);
    reports.use_net(&net, &server.url(""), "me");
    until("both", || reports.waiting() == 0);
    assert_eq!(server.paths()[before..], ["/Playing", "/Playing/Stopped"]);
    // One that the server will never have is not tried again.
    reports.send(report(Kind::Counts, "/bad", "c"), None);
    until("the refusal", || !refusals.lock().unwrap().is_empty());
    assert_eq!(*refusals.lock().unwrap(), [("/bad".to_string(), 400)]);
    until("it gone", || reports.waiting() == 0);
    drop(reports);
    let again = Reports::new(nowhere, Some(kept(&dir, "reports")), |_, _| {});
    assert_eq!(again.waiting(), 0);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn the_remote_connection_passes_on_commands_and_comes_back() {
    let server = Server::start(|_| (204, vec![], vec![]));
    let headers = vec![("Authorization".to_string(), "token".to_string())];
    let net = Net::new(NetOptions { headers, ..options() }).unwrap();
    let (tx, events) = mpsc::channel();
    let tx = Mutex::new(tx);
    let remote = Remote {
        url: server.url("/socket"),
        greeting: Some((server.url("/Capabilities"), json!({"x": 1}))),
        again_after: Duration::from_secs(1),
    };
    let connection = RemoteConnection::open(&net, remote, move |event| drop(tx.lock().unwrap().send(event)));
    let next = || events.recv_timeout(Duration::from_secs(5)).unwrap();
    let mut socket = server.sockets.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(next(), RemoteEvent::Connected);
    assert!(connection.is_connected());
    assert_eq!(server.paths(), ["/Capabilities", "/socket"]);
    assert_eq!(server.asked()[1].headers["authorization"], "token");
    let alive = Message::text(r#"{"MessageType":"KeepAlive"}"#);
    assert_eq!(socket.read().unwrap(), alive);
    // What keeps it open is not passed on; how often is the server's to say.
    socket.send(Message::text(r#"{"MessageType":"ForceKeepAlive","Data":4}"#)).unwrap();
    socket.send(alive.clone()).unwrap();
    let command = r#"{"MessageType":"Playstate","Data":{"Command":"Pause"}}"#;
    socket.send(Message::text(command)).unwrap();
    assert_eq!(next(), RemoteEvent::Message(command.into()));
    let begun = Instant::now();
    assert_eq!(socket.read().unwrap(), alive);
    assert!(begun.elapsed() < Duration::from_secs(4));
    // Nobody there any more: found out, and connected again.
    drop(socket);
    assert_eq!(next(), RemoteEvent::Lost);
    let socket = server.sockets.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(next(), RemoteEvent::Connected);
    // To be told for the first time which network this is means no move.
    net.set_network(Network { id: Some("one".into()), online: true, ..Network::default() });
    assert!(events.recv_timeout(Duration::from_millis(300)).is_err());
    // Moved to another network: at once, not when the old one is given up.
    net.set_network(Network { id: Some("other".into()), online: true, ..Network::default() });
    assert_eq!(next(), RemoteEvent::Lost);
    let _new = server.sockets.recv_timeout(Duration::from_millis(700)).unwrap();
    assert_eq!(next(), RemoteEvent::Connected);
    drop((socket, connection));
    assert!(events.recv_timeout(Duration::from_millis(300)).is_err());
}

#[test]
fn what_is_asked_over_a_network_that_is_gone_is_asked_again_over_the_new_one() {
    let slow = Arc::new(AtomicBool::new(true));
    let is_slow = slow.clone();
    let server = Server::start(move |asked| {
        if is_slow.swap(false, Ordering::AcqRel) {
            thread::sleep(Duration::from_secs(8));
        }
        (200, vec![], asked.path.clone().into_bytes())
    });
    // A line of its own: the other tests do not move.
    let calls = Calls::new(&NetOptions { user_agent: "moving".into(), ..options() }, None, None).unwrap();
    let (tx, rx) = mpsc::channel();
    calls.send(Call { url: server.url("/one"), ..Call::default() }, move |answer| drop(tx.send(answer)));
    until("it to be asked", || server.asked().len() == 1);
    calls.moved();
    assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap().unwrap().body.as_slice(), b"/one");
    assert_eq!(server.asked().len(), 2);
}

#[test]
fn a_cover_is_fetched_once_whatever_its_address_and_what_a_screen_asked_goes_with_it() {
    let server = Server::start(|asked| {
        thread::sleep(Duration::from_millis(100));
        (if asked.path == "/none" { 404 } else { 200 }, vec![], asked.path.clone().into_bytes())
    });
    let dir = folder("covers");
    let open = || Calls::new(&options(), None, Some(kept(&dir, "covers"))).unwrap();
    let cover = |calls: &Calls, path: &str| {
        get(calls, Call { url: server.url(path), keep: "blue 100".into(), ..Call::default() })
    };
    let calls = open();
    assert_eq!(cover(&calls, "/none").status, 404, "what is not there is not kept");
    assert_eq!(cover(&calls, "/a").body.as_slice(), b"/a");
    assert_eq!(cover(&calls, "/b").body.as_slice(), b"/a");
    drop(calls);
    let calls = open();
    get(&calls, Call { method: "POST".into(), url: server.url("/change"), ..Call::default() });
    let again = cover(&calls, "/c");
    assert!(again.remembered && again.body.as_slice() == b"/a");
    assert_eq!(server.paths(), ["/none", "/a", "/change"]);
    // The screen is left: what it waited for fails at once, here and at
    // another line; what somebody else waits for as well goes on.
    let (tx, rx) = mpsc::channel();
    let other = open();
    for (calls, tag) in [(&calls, "screen"), (&other, "screen"), (&calls, "somebody")] {
        let tx = tx.clone();
        let call = Call { url: server.url("/list"), tag: tag.into(), ..Call::default() };
        calls.send(call, move |answer| tx.send((tag, answer.is_ok())).unwrap());
    }
    Calls::cancel_tag("screen");
    let mut heard: Vec<_> = (0..3).map(|_| rx.recv_timeout(Duration::from_secs(5)).unwrap()).collect();
    assert_eq!(heard.pop(), Some(("somebody", true)));
    assert_eq!(heard, [("screen", false), ("screen", false)]);
    drop((calls, other));
    let _ = std::fs::remove_dir_all(dir);
}
