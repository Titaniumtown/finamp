//! The connection over which other devices control this one (Jellyfin's
//! "Play On"): a WebSocket that is kept open. Only what is meant for the
//! application is passed on to it; keeping the connection open, and
//! making it again when it breaks, wakes nobody.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use reqwest::header::{CONNECTION, SEC_WEBSOCKET_KEY, SEC_WEBSOCKET_VERSION, UPGRADE};
use serde_json::Value;
use tokio::task::AbortHandle;
use tokio::time::{sleep_until, timeout, Instant};
use tokio_tungstenite::tungstenite::{handshake::client::generate_key, protocol::Role, Message};
use tokio_tungstenite::WebSocketStream;

use super::{reports, Net, Request};

const KEEP_ALIVE: &str = r#"{"MessageType":"KeepAlive"}"#;
const CONNECT_WITHIN: Duration = Duration::from_secs(20);

#[derive(Clone, Debug, PartialEq)]
pub struct Remote {
    /// The server's `/socket`, as an http or https address.
    pub url: String,
    /// Sent before every connection: what this device can be told to do.
    pub greeting: Option<(String, Value)>,
    /// How long to wait after the connection broke, at first.
    pub again_after: Duration,
}

#[derive(Clone, Debug, PartialEq)]
pub enum RemoteEvent {
    Connected,
    Lost,
    /// Something for the application, as the server sent it.
    Message(String),
}

type Told = Arc<dyn Fn(RemoteEvent) + Send + Sync>;

/// Keeps the connection until it is dropped.
pub struct RemoteConnection {
    task: AbortHandle,
    connected: Arc<Mutex<bool>>,
}

impl RemoteConnection {
    pub fn open(net: &Net, remote: Remote, told: impl Fn(RemoteEvent) + Send + Sync + 'static) -> Self {
        let connected = Arc::new(Mutex::new(false));
        let task = net.handle().spawn(keep(net.clone(), remote, Arc::new(told), connected.clone())).abort_handle();
        Self { task, connected }
    }

    pub fn is_connected(&self) -> bool {
        *self.connected.lock().unwrap_or_else(|p| p.into_inner())
    }
}

impl Drop for RemoteConnection {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn keep(net: Net, remote: Remote, told: Told, connected: Arc<Mutex<bool>>) {
    let mut failures = 0i32;
    loop {
        net.wait_online().await;
        // From here on, so that what is said while connecting is not missed.
        let nudged = net.0.nudge.notified();
        let moved = net.0.line.renewed.notified();
        let connected_to = tokio::select! {
            found = timeout(CONNECT_WITHIN, connect(&net, &remote)) => found.ok().flatten(),
            // That was over a network that is gone.
            () = moved => continue,
        };
        if let Some(mut socket) = connected_to {
            let since = Instant::now();
            *connected.lock().unwrap_or_else(|p| p.into_inner()) = true;
            told(RemoteEvent::Connected);
            let moved = tokio::select! {
                () = listen(&mut socket, &told) => false,
                // On another network it would be found out late that the
                // old connection is dead.
                () = net.0.line.renewed.notified() => true,
            };
            *connected.lock().unwrap_or_else(|p| p.into_inner()) = false;
            told(RemoteEvent::Lost);
            if since.elapsed() > Duration::from_secs(60) {
                failures = 0;
            }
            // Nothing is wrong with the server: no reason to wait.
            if moved {
                continue;
            }
        }
        // Later each time, up to ten minutes; at once when the
        // application says there is a connection again.
        let wait = remote.again_after.mul_f64(1.3f64.powi(failures.min(40))).min(Duration::from_secs(600));
        failures += 1;
        tokio::select! {
            () = tokio::time::sleep(wait) => {}
            () = nudged => failures = 0,
        }
    }
}

type Socket = WebSocketStream<reqwest::Upgraded>;

async fn connect(net: &Net, remote: &Remote) -> Option<Socket> {
    if let Some((url, body)) = &remote.greeting {
        let status = reports::post(net, url, body).await?;
        if !(200..300).contains(&status) {
            return None;
        }
    }
    let client = net.0.line.plain()?;
    let key = generate_key();
    let ask = client
        .get(&remote.url)
        .headers(net.headers_for(&Request::get(&remote.url)).ok()?)
        .header(CONNECTION, "Upgrade")
        .header(UPGRADE, "websocket")
        .header(SEC_WEBSOCKET_VERSION, "13")
        .header(SEC_WEBSOCKET_KEY, key);
    let answer = ask.send().await.ok()?;
    if answer.status() != reqwest::StatusCode::SWITCHING_PROTOCOLS {
        return None;
    }
    let mut socket = WebSocketStream::from_raw_socket(answer.upgrade().await.ok()?, Role::Client, None).await;
    socket.send(Message::text(KEEP_ALIVE)).await.ok()?;
    Some(socket)
}

/// Until the connection breaks.
async fn listen(socket: &mut Socket, told: &Told) {
    // The server says how long it waits before it takes the connection for
    // dead; it hears from us in half that time.
    let mut every = Duration::from_secs(30);
    let mut due = Instant::now() + every;
    let mut answered = true;
    loop {
        tokio::select! {
            message = socket.next() => {
                answered = true;
                match message {
                    Some(Ok(Message::Text(text))) => {
                        let parsed: Value = serde_json::from_str(&text).unwrap_or_default();
                        match parsed["MessageType"].as_str() {
                            Some("KeepAlive") => {}
                            Some("ForceKeepAlive") => {
                                let limit = parsed["Data"].as_f64().filter(|s| *s >= 4.0).unwrap_or(60.0);
                                every = Duration::from_secs_f64(limit / 2.0);
                                due = due.min(Instant::now() + every);
                            }
                            _ => told(RemoteEvent::Message(text.to_string())),
                        }
                    }
                    Some(Ok(Message::Close(_)) | Err(_)) | None => return,
                    Some(Ok(_)) => {}
                }
            }
            () = sleep_until(due) => {
                // Nothing at all since the last time: nobody is there.
                if !std::mem::take(&mut answered) || socket.send(Message::text(KEEP_ALIVE)).await.is_err() {
                    return;
                }
                due = Instant::now() + every;
            }
        }
    }
}
