//! The connection: handshake, rate-limited updates and reconnecting, on the network runtime.

use std::{collections::VecDeque, io, time::Duration};

use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::watch,
    time::{Instant, sleep, sleep_until, timeout},
};

use super::ipc;

const RECONNECT_AFTER: Duration = Duration::from_secs(15);
/// Coalesces rapid track-start updates (track, cover, artist photo, lyrics) into one IPC frame.
const DEBOUNCE: Duration = Duration::from_millis(300);
/// Discord allows 5 presence updates per 20s sliding window; burst immediately when slots are
/// free and wait only once the window is full, tail-dropping intermediate states.
const RATE_LIMIT_MAX: usize = 5;
const RATE_LIMIT_WINDOW: Duration = Duration::from_secs(20);
const ANSWER_WITHIN: Duration = Duration::from_secs(10);

/// What the app wants Discord to show.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Desired {
    pub enabled: bool,
    pub activity: Option<Value>,
    /// The app is closing: clear and stop.
    pub quit: bool,
}

/// Whether the Discord app answers, and who is signed in there.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ConnectionStatus {
    pub connected: bool,
    pub username: Option<String>,
    pub via_arrpc: bool,
}

pub static STATUS: Mutex<ConnectionStatus> = Mutex::new(ConnectionStatus {
    connected: false,
    username: None,
    via_arrpc: false,
});

fn set_activity(activity: Option<&Value>, nonce: u64) -> Value {
    let mut args = json!({ "pid": std::process::id() });
    // without an activity the presence is cleared
    if let Some(activity) = activity {
        args["activity"] = activity.clone();
    }
    json!({ "cmd": "SET_ACTIVITY", "args": args, "nonce": nonce.to_string() })
}

async fn handshake(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    buffer: &mut Vec<u8>,
    application_id: &str,
) -> io::Result<ConnectionStatus> {
    ipc::write(
        stream,
        ipc::HANDSHAKE,
        &json!({ "v": 1, "client_id": application_id }),
    )
    .await?;
    let (opcode, body) = timeout(ANSWER_WITHIN, ipc::read(stream, buffer)).await??;
    if opcode != ipc::FRAME || body["evt"] != "READY" {
        return Err(io::Error::other(format!(
            "Discord refused the handshake: {body}"
        )));
    }
    let username = body["data"]["user"]["username"].as_str().map(str::to_owned);
    let via_arrpc = username.as_deref() == Some("arrpc");
    Ok(ConnectionStatus {
        connected: true,
        username: username.filter(|_| !via_arrpc),
        via_arrpc,
    })
}

/// Returns `None` if a send slot is available right now, otherwise when the oldest slot frees.
fn next_send_at(sent: &mut VecDeque<Instant>, now: Instant, max: usize, window: Duration) -> Option<Instant> {
    while let Some(&oldest) = sent.front() {
        if now.saturating_duration_since(oldest) >= window {
            sent.pop_front();
        } else {
            break;
        }
    }
    (sent.len() >= max).then(|| sent[0] + window)
}

/// Serves one connection until it breaks (`Err`) or is no longer wanted (`Ok`).
pub async fn session(
    mut stream: impl AsyncRead + AsyncWrite + Unpin,
    application_id: &str,
    desired: &mut watch::Receiver<Desired>,
) -> io::Result<()> {
    let mut buffer = Vec::with_capacity(4096);
    *STATUS.lock() = handshake(&mut stream, &mut buffer, application_id).await?;
    let mut shown: Option<Value> = None;
    let mut nonce = 0;
    let mut sent_times = VecDeque::with_capacity(RATE_LIMIT_MAX);
    let mut due: Option<Instant> = desired.borrow().activity.is_some().then(Instant::now);
    loop {
        let wanted = desired.borrow().clone();
        if !wanted.enabled || wanted.quit {
            if shown.is_some() {
                ipc::write(&mut stream, ipc::FRAME, &set_activity(None, nonce + 1)).await?;
            }
            return Ok(());
        }
        let wake = due.unwrap_or_else(Instant::now);
        tokio::select! {
            changed = desired.changed() => {
                if changed.is_err() {
                    return Ok(());
                }
                due = Some(Instant::now() + DEBOUNCE);
            }
            () = sleep_until(wake), if due.is_some() => {
                if wanted.activity != shown {
                    let now = Instant::now();
                    match next_send_at(&mut sent_times, now, RATE_LIMIT_MAX, RATE_LIMIT_WINDOW) {
                        None => {
                            nonce += 1;
                            let message = set_activity(wanted.activity.as_ref(), nonce);
                            ipc::write(&mut stream, ipc::FRAME, &message).await?;
                            shown = wanted.activity;
                            sent_times.push_back(now);
                            due = None;
                        }
                        Some(at) => due = Some(at),
                    }
                } else {
                    due = None;
                }
            }
            frame = ipc::read(&mut stream, &mut buffer) => {
                match frame? {
                    (ipc::PING, body) => ipc::write(&mut stream, ipc::PONG, &body).await?,
                    (ipc::CLOSE, body) => {
                        return Err(io::Error::other(format!("Discord closed: {body}")));
                    }
                    (_, body) if body["evt"] == "ERROR" => {
                        log::debug!("discord: {}", body["data"]);
                    }
                    _ => {}
                }
            }
        }
    }
}

/// Keeps a connection while presence is enabled, until told to quit.
pub async fn run(application_id: String, mut desired: watch::Receiver<Desired>) {
    loop {
        let wanted = desired.borrow_and_update().clone();
        if wanted.quit {
            return;
        }
        // Discord is only looked for once there is something to show
        if !wanted.enabled || wanted.activity.is_none() {
            if desired.changed().await.is_err() {
                return;
            }
            continue;
        }
        let ended = match ipc::connect().await {
            Ok(stream) => session(stream, &application_id, &mut desired).await,
            Err(error) => Err(error),
        };
        *STATUS.lock() = ConnectionStatus::default();
        if let Err(error) = ended {
            log::debug!("discord: {error}");
            tokio::select! {
                () = sleep(RECONNECT_AFTER) => {}
                // switching off or quitting does not wait for the retry
                stopped = desired.wait_for(|wanted| wanted.quit || !wanted.enabled) => {
                    if stopped.is_err() {
                        return;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // `session` writes the process-global `STATUS`, so serialize tests that call it.
    static SESSION_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// A pretend Discord on an in-memory pipe.
    #[tokio::test]
    async fn greets_sends_answers_pings_and_clears() {
        let _guard = SESSION_TEST_LOCK.lock().await;
        let (ours, mut discord) = tokio::io::duplex(4096);
        let (sender, mut receiver) = watch::channel(Desired {
            enabled: true,
            activity: Some(json!({ "details": "Song" })),
            quit: false,
        });
        let client = tokio::spawn(async move { session(ours, "42", &mut receiver).await });
        let mut buffer = Vec::new();

        let hello = ipc::read(&mut discord, &mut buffer).await.unwrap();
        assert_eq!(
            hello,
            (ipc::HANDSHAKE, json!({ "v": 1, "client_id": "42" }))
        );
        let ready = json!({ "cmd": "DISPATCH", "evt": "READY", "data": { "user": { "username": "someone" } } });
        ipc::write(&mut discord, ipc::FRAME, &ready).await.unwrap();

        let (_, set) = ipc::read(&mut discord, &mut buffer).await.unwrap();
        assert_eq!(set["cmd"], "SET_ACTIVITY");
        assert_eq!(set["args"]["activity"]["details"], "Song");
        assert_eq!(STATUS.lock().username.as_deref(), Some("someone"));

        ipc::write(&mut discord, ipc::PING, &json!({ "n": 1 }))
            .await
            .unwrap();
        let pong = ipc::read(&mut discord, &mut buffer).await.unwrap();
        assert_eq!(pong, (ipc::PONG, json!({ "n": 1 })));

        sender.send_modify(|wanted| wanted.quit = true);
        let (_, clear) = ipc::read(&mut discord, &mut buffer).await.unwrap();
        assert_eq!(clear["cmd"], "SET_ACTIVITY");
        assert!(clear["args"].get("activity").is_none());
        assert!(client.await.unwrap().is_ok());
    }

    #[test]
    fn sliding_window_allows_bursts_and_waits_for_oldest_slot() {
        let start = Instant::now();
        let window = Duration::from_secs(20);
        let mut sent = VecDeque::new();
        for offset in [0, 1, 2, 3, 4] {
            let now = start + Duration::from_secs(offset);
            assert_eq!(next_send_at(&mut sent, now, 5, window), None);
            sent.push_back(now);
        }
        // Sixth send at t=5s must wait until the t=0s slot ages out at t=20s.
        assert_eq!(
            next_send_at(&mut sent, start + Duration::from_secs(5), 5, window),
            Some(start + Duration::from_secs(20))
        );
        // At t=20s, the oldest slot frees and sending proceeds immediately.
        assert_eq!(
            next_send_at(&mut sent, start + Duration::from_secs(20), 5, window),
            None
        );
    }

    #[tokio::test]
    async fn debounce_coalesces_rapid_burst_into_one_send() {
        let _guard = SESSION_TEST_LOCK.lock().await;
        let (ours, mut discord) = tokio::io::duplex(4096);
        let (sender, mut receiver) = watch::channel(Desired {
            enabled: true,
            activity: Some(json!({ "details": "Initial" })),
            quit: false,
        });
        let client = tokio::spawn(async move { session(ours, "42", &mut receiver).await });
        let mut buffer = Vec::new();

        let _ = ipc::read(&mut discord, &mut buffer).await.unwrap();
        let ready = json!({ "cmd": "DISPATCH", "evt": "READY", "data": { "user": { "username": "u" } } });
        ipc::write(&mut discord, ipc::FRAME, &ready).await.unwrap();

        let (_, first) = ipc::read(&mut discord, &mut buffer).await.unwrap();
        assert_eq!(first["args"]["activity"]["details"], "Initial");

        // Rapid burst (track + cover + artist photo + lyrics) should coalesce into one frame.
        sender.send_modify(|wanted| wanted.activity = Some(json!({ "details": "Track" })));
        sender.send_modify(|wanted| wanted.activity = Some(json!({ "details": "Track+Cover" })));
        sender.send_modify(|wanted| wanted.activity = Some(json!({ "details": "Track+Lyrics" })));

        let (_, coalesced) = timeout(Duration::from_secs(2), ipc::read(&mut discord, &mut buffer))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(coalesced["args"]["activity"]["details"], "Track+Lyrics");

        sender.send_modify(|wanted| wanted.quit = true);
        let _ = ipc::read(&mut discord, &mut buffer).await.unwrap();
        assert!(client.await.unwrap().is_ok());
    }
}
