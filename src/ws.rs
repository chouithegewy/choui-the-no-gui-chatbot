use crate::config::Config;
use crate::links::has_link;
use crate::state::AppEvent;
use crate::twitch::{renew_token, subscribe_to_chat_messages};
use anyhow::{bail, Context, Result};
use futures_util::{SinkExt, StreamExt};
use reqwest::Client;
use serde::Deserialize;
use std::collections::HashSet;
use std::future::Future;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout, Instant};
use tokio_tungstenite::{tungstenite::Message, MaybeTlsStream, WebSocketStream};

const EVENTSUB_WS_URL: &str = "wss://eventsub.wss.twitch.tv/ws";
const IRC_WS_URL: &str = "wss://irc-ws.chat.twitch.tv:443";

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;
type Events = mpsc::UnboundedSender<AppEvent>;

/// When a connection counts as dead and how long to wait before the next one.
#[derive(Clone, Copy)]
struct Timing {
    /// Longest time to wait for a connection or for the next message.
    silence: Duration,
    retry_min: Duration,
    retry_max: Duration,
    /// A connection that lasted this long resets the retry delay.
    stable: Duration,
}

/// Twitch sends a keepalive every 10 seconds.
const EVENTSUB_TIMING: Timing = Timing {
    silence: Duration::from_secs(30),
    retry_min: Duration::from_secs(1),
    retry_max: Duration::from_secs(60),
    stable: Duration::from_secs(60),
};

/// Twitch IRC sends a PING about every 5 minutes.
const IRC_TIMING: Timing = Timing {
    silence: Duration::from_secs(400),
    ..EVENTSUB_TIMING
};

#[derive(Debug, Deserialize)]
struct SessionPayload {
    session: SessionData,
}
#[derive(Debug, Deserialize)]
struct SessionData {
    id: String,
    reconnect_url: Option<String>,
}
#[derive(Debug, Deserialize)]
struct Envelope {
    metadata: Metadata,
    payload: serde_json::Value,
}
#[derive(Debug, Deserialize)]
struct Metadata {
    message_type: String,
}
#[derive(Debug, Deserialize)]
struct ChatMessageContent {
    text: String,
    fragments: Vec<Fragment>,
}
#[derive(Debug, Deserialize)]
struct Fragment {
    #[serde(rename = "type")]
    kind: String,
    text: String,
}
#[derive(Debug, Deserialize)]
struct Badge {
    set_id: String,
}
#[derive(Debug, Deserialize)]
struct ChatMessageEvent {
    broadcaster_user_id: String,
    chatter_user_id: String,
    chatter_user_login: String,
    badges: Vec<Badge>,
    /// Badges from the other channel, for messages from a shared chat.
    source_badges: Option<Vec<Badge>>,
    message: ChatMessageContent,
}

/// Badges of people who may post links.
const TRUSTED_BADGES: &[&str] =
    &["broadcaster", "moderator", "lead_moderator", "staff", "admin", "global_mod"];

impl ChatMessageEvent {
    fn into_event(self) -> AppEvent {
        let (user, text) = (self.chatter_user_login, self.message.text);
        let trusted = self.chatter_user_id == self.broadcaster_user_id
            || self
                .badges
                .iter()
                .chain(self.source_badges.iter().flatten())
                .any(|badge| TRUSTED_BADGES.contains(&badge.set_id.as_str()));
        // Emotes and Twitch's own GIFs are not something the viewer typed.
        let typed: String = self
            .message
            .fragments
            .iter()
            .map(|f| match f.kind.as_str() {
                "gif" | "emote" | "cheermote" => " ",
                _ => f.text.as_str(),
            })
            .collect();
        if !trusted && has_link(&typed) {
            AppEvent::LinkPosted { user, user_id: self.chatter_user_id, text }
        } else {
            AppEvent::ChatMessage { user, text }
        }
    }
}

fn debug_log(line: &str) {
    if cfg!(test) {
        return;
    }
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open("debug.log")
    {
        use std::io::Write;
        let _ = writeln!(file, "{line}");
    }
}

/// Runs `connect` again whenever it ends, waiting longer after each quick
/// failure. The same problem in a row is shown once.
async fn keep_connected<F, Fut>(name: &str, timing: Timing, events: &Events, mut connect: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<()>>,
{
    let mut delay = timing.retry_min;
    let mut last_problem = String::new();
    while !events.is_closed() {
        let started = Instant::now();
        let problem = match connect().await {
            Ok(()) => "closed by Twitch".to_string(),
            Err(e) if e.is::<NotAllowed>() => {
                debug_log(&format!("{name} off: {e}"));
                let _ = events.send(AppEvent::Error(format!("{name} notices are off: {e}")));
                return;
            }
            Err(e) => format!("{e:#}"),
        };
        if started.elapsed() >= timing.stable {
            delay = timing.retry_min;
            last_problem.clear();
        }
        debug_log(&format!("{name} connection lost: {problem}"));
        if problem != last_problem {
            let _ = events.send(AppEvent::Error(format!(
                "{name} connection lost ({problem}), reconnecting..."
            )));
            last_problem = problem;
        }
        sleep(delay).await;
        delay = (delay * 2).min(timing.retry_max);
    }
}

async fn open(url: &str, timing: Timing) -> Result<Ws> {
    let (ws, _) = timeout(timing.silence, tokio_tungstenite::connect_async(url))
        .await
        .context("timed out connecting")?
        .context("could not connect")?;
    Ok(ws)
}

/// The next text message, or `None` once the connection is closed. Silence for
/// too long is an error: a dead connection does not always report itself.
async fn next_text(ws: &mut Ws, timing: Timing) -> Result<Option<String>> {
    loop {
        let message = timeout(timing.silence, ws.next())
            .await
            .context("Twitch went silent")?;
        match message {
            Some(Ok(Message::Text(text))) => return Ok(Some(text.to_string())),
            Some(Ok(Message::Close(_))) | None => return Ok(None),
            Some(Ok(_)) => {}
            Some(Err(e)) => return Err(e.into()),
        }
    }
}

/// Receives chat messages for as long as the app runs.
pub async fn run_eventsub(client: Client, config: Config, events: Events) {
    keep_connected("Chat", EVENTSUB_TIMING, &events, || {
        eventsub_session(EVENTSUB_WS_URL, EVENTSUB_TIMING, &events, |session_id| {
            let (client, config) = (&client, &config);
            async move { subscribe_to_chat_messages(client, &session_id, config).await }
        })
    })
    .await
}

/// Connects and waits for the welcome message, which carries the session id.
async fn open_eventsub(url: &str, timing: Timing) -> Result<(Ws, String)> {
    let mut ws = open(url, timing).await?;
    let text = next_text(&mut ws, timing)
        .await?
        .context("closed before the welcome message")?;
    debug_log(&format!("WS Received: {text}"));
    let envelope: Envelope = serde_json::from_str(&text)?;
    if envelope.metadata.message_type != "session_welcome" {
        bail!("expected a welcome, got {}", envelope.metadata.message_type);
    }
    let welcome: SessionPayload = serde_json::from_value(envelope.payload)?;
    Ok((ws, welcome.session.id))
}

/// One EventSub connection, from connecting until it is lost.
async fn eventsub_session<F, Fut>(
    url: &str,
    timing: Timing,
    events: &Events,
    subscribe: F,
) -> Result<()>
where
    F: FnOnce(String) -> Fut,
    Fut: Future<Output = Result<()>>,
{
    let (mut ws, session_id) = open_eventsub(url, timing).await?;
    timeout(timing.silence, subscribe(session_id))
        .await
        .context("timed out subscribing")??;
    let _ = events.send(AppEvent::Info("Subscribed to chat".into()));

    while let Some(text) = next_text(&mut ws, timing).await? {
        debug_log(&format!("WS Received: {text}"));
        let envelope: Envelope = match serde_json::from_str(&text) {
            Ok(v) => v,
            Err(e) => {
                let _ = events.send(AppEvent::Error(format!("Parse error: {e}")));
                continue;
            }
        };
        match envelope.metadata.message_type.as_str() {
            "notification" => {
                if let Some(event) = envelope.payload.get("event") {
                    match serde_json::from_value::<ChatMessageEvent>(event.clone()) {
                        Ok(chat) => {
                            let _ = events.send(chat.into_event());
                        }
                        Err(e) => debug_log(&format!(
                            "Failed to parse ChatMessageEvent: {e} \nJSON: {event}"
                        )),
                    }
                }
            }
            // Twitch is moving us to another server; subscriptions move along.
            "session_reconnect" => {
                let payload: SessionPayload = serde_json::from_value(envelope.payload)?;
                let url = payload
                    .session
                    .reconnect_url
                    .context("reconnect message without an address")?;
                ws = open_eventsub(&url, timing).await?.0;
            }
            // The connection stays up but no more chat would arrive on it.
            "revocation" => bail!("Twitch ended the chat subscription"),
            _ => {}
        }
    }
    Ok(())
}

/// Reports joins and parts for as long as the app runs.
pub async fn run_irc(client: Client, config: Config, events: Events) {
    // Kept across reconnects so nobody is greeted twice.
    let present = tokio::sync::Mutex::new(HashSet::new());
    keep_connected("Join/part", IRC_TIMING, &events, || async {
        let mut present = present.lock().await;
        let token = config.oauth_token.get()?;
        let channel = config
            .channel_name
            .as_deref()
            .context("Channel name missing")?;
        let result =
            irc_session(IRC_WS_URL, IRC_TIMING, &token, channel, &mut present, &events).await;
        if matches!(&result, Err(e) if e.is::<LoginRejected>()) {
            renew_token(&client, &config, token).await?;
        }
        result
    })
    .await
}

#[derive(Debug)]
struct LoginRejected;

impl std::fmt::Display for LoginRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Twitch rejected the login")
    }
}

impl std::error::Error for LoginRejected {}

/// Retrying cannot help: the login itself needs another permission.
#[derive(Debug)]
struct NotAllowed;

impl std::fmt::Display for NotAllowed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the Twitch login lacks the chat:read permission")
    }
}

impl std::error::Error for NotAllowed {}

/// One IRC connection, from connecting until it is lost.
async fn irc_session(
    url: &str,
    timing: Timing,
    token: &str,
    channel: &str,
    present: &mut HashSet<String>,
    events: &Events,
) -> Result<()> {
    let mut ws = open(url, timing).await?;
    for command in [
        "CAP REQ :twitch.tv/membership twitch.tv/tags twitch.tv/commands".to_string(),
        format!("PASS oauth:{token}"),
        "NICK infobot".to_string(),
        format!("JOIN #{channel}"),
    ] {
        ws.send(Message::Text(command.into())).await?;
    }

    while let Some(text) = next_text(&mut ws, timing).await? {
        for line in text.lines().map(str::trim) {
            if line.starts_with("PING") {
                let pong = line.replacen("PING", "PONG", 1);
                ws.send(Message::Text(pong.into())).await?;
            } else if line.contains(" 001 ") {
                let _ = events.send(AppEvent::Info("IRC Connected - Listening for Joins".into()));
            } else if line.contains("NOTICE * :Login authentication failed") {
                return Err(LoginRejected.into()); // expired token
            } else if line.contains("NOTICE * :Login unsuccessful") {
                return Err(NotAllowed.into()); // valid token without chat:read
            // Format: :<user>!<user>@<user>.tmi.twitch.tv JOIN #<channel>
            } else if line.contains(" JOIN #") {
                if let Some(user) = parse_irc_user(line) {
                    if present.insert(user.clone()) {
                        let _ = events.send(AppEvent::UserJoined(user));
                    }
                }
            } else if line.contains(" PART #") {
                if let Some(user) = parse_irc_user(line) {
                    present.remove(&user);
                    let _ = events.send(AppEvent::UserLeft(user));
                }
            }
        }
    }
    Ok(())
}

fn parse_irc_user(line: &str) -> Option<String> {
    // :username!username@username.tmi.twitch.tv JOIN #channel
    if !line.starts_with(':') {
        return None;
    }
    let end = line.find('!')?;
    if end > 1 {
        Some(line[1..end].to_string())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The chat WebSockets build their TLS config from rustls's process-wide
    /// default crypto provider, which panics when more than one provider
    /// (`ring` and `aws-lc-rs`) is compiled in.
    #[test]
    fn websocket_tls_config_builds() {
        let _ = rustls::ClientConfig::builder();
    }

    const FAST: Timing = Timing {
        silence: Duration::from_millis(300),
        retry_min: Duration::from_millis(10),
        retry_max: Duration::from_millis(40),
        stable: Duration::from_secs(60),
    };

    /// What the fake Twitch does after sending its messages.
    #[derive(Clone)]
    enum Then {
        Drop,
        Hang,
    }

    /// A fake Twitch: each connection gets the next script, the last repeats.
    async fn twitch(scripts: Vec<(Vec<String>, Then)>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let mut n = 0;
            loop {
                let (socket, _) = listener.accept().await.unwrap();
                let (lines, then) = scripts[n.min(scripts.len() - 1)].clone();
                n += 1;
                tokio::spawn(async move {
                    let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
                    for line in lines {
                        ws.send(Message::Text(line.into())).await.unwrap();
                    }
                    match then {
                        Then::Drop => {} // the socket just goes away, no close message
                        Then::Hang => std::future::pending().await,
                    }
                });
            }
        });
        url
    }

    fn message(kind: &str, payload: serde_json::Value) -> String {
        serde_json::json!({"metadata": {"message_type": kind}, "payload": payload}).to_string()
    }
    fn welcome() -> String {
        message("session_welcome", serde_json::json!({"session": {"id": "s"}}))
    }
    fn chat(text: &str) -> String {
        message(
            "notification",
            serde_json::json!({"event": {
                "broadcaster_user_id": "42", "chatter_user_id": "99", "chatter_user_login": "u",
                "badges": [], "source_badges": null,
                "message": {"text": text, "fragments": [{"type": "text", "text": text}]},
            }}),
        )
    }

    /// Whether this chat message would get its sender banned. `change` edits
    /// the event of an ordinary viewer posting `text`.
    fn is_bannable(text: &str, change: serde_json::Value) -> bool {
        let envelope: serde_json::Value = serde_json::from_str(&chat(text)).unwrap();
        let mut event = envelope["payload"]["event"].clone();
        for (key, value) in change.as_object().unwrap() {
            event[key] = value.clone();
        }
        let chat: ChatMessageEvent = serde_json::from_value(event).unwrap();
        match chat.into_event() {
            AppEvent::LinkPosted { user, user_id, text: got } => {
                assert_eq!((user.as_str(), user_id.as_str(), got.as_str()), ("u", "99", text));
                true
            }
            AppEvent::ChatMessage { .. } => false,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn only_viewers_links_are_bannable() {
        use serde_json::json;
        let badge = |set_id: &str| json!([{"set_id": set_id, "id": "1", "info": ""}]);
        let link = "see example.com";
        assert!(is_bannable(link, json!({})));
        assert!(is_bannable(link, json!({"badges": badge("subscriber")})));
        assert!(!is_bannable("hello", json!({})));
        for role in ["broadcaster", "moderator", "lead_moderator", "staff"] {
            assert!(!is_bannable(link, json!({"badges": badge(role)})), "{role}");
            // Shared chat: a moderator of the other channel.
            assert!(!is_bannable(link, json!({"source_badges": badge(role)})), "{role}");
        }
        // The streamer, even if Twitch leaves the badge out.
        assert!(!is_bannable(link, json!({"broadcaster_user_id": "99"})));
    }

    #[test]
    fn twitchs_own_gifs_and_emotes_are_not_links() {
        use serde_json::json;
        let text = "hi https://gif.example.com/a.gif";
        let fragments = |kind: &str| {
            json!({"message": {"text": text, "fragments": [
                {"type": "text", "text": "hi "},
                {"type": kind, "text": "https://gif.example.com/a.gif"},
            ]}})
        };
        assert!(!is_bannable(text, fragments("gif")));
        assert!(is_bannable(text, fragments("text")));
    }

    /// Runs the chat connection against `url` until `text` arrives. Returns
    /// the errors shown on the way and the number of subscriptions made.
    async fn receive(url: String, text: &str) -> (Vec<String>, usize) {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = count.clone();
        let task = tokio::spawn(async move {
            keep_connected("Chat", FAST, &tx, || {
                eventsub_session(&url, FAST, &tx, |_| async {
                    counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Ok(())
                })
            })
            .await
        });
        let mut errors = Vec::new();
        timeout(Duration::from_secs(5), async {
            loop {
                match rx.recv().await.unwrap() {
                    AppEvent::ChatMessage { text: got, .. } if got == text => break,
                    AppEvent::Error(e) => errors.push(e),
                    _ => {}
                }
            }
        })
        .await
        .expect("message never arrived");
        task.abort();
        (errors, count.load(std::sync::atomic::Ordering::SeqCst))
    }

    #[tokio::test]
    async fn chat_returns_after_a_dropped_connection() {
        let url = twitch(vec![
            (vec![welcome(), chat("one")], Then::Drop),
            (vec![welcome(), chat("two")], Then::Hang),
        ])
        .await;
        let (errors, subscriptions) = receive(url, "two").await;
        assert_eq!((errors.len(), subscriptions), (1, 2));
    }

    #[tokio::test]
    async fn chat_returns_after_silence() {
        let url = twitch(vec![
            (vec![welcome()], Then::Hang),
            (vec![welcome(), chat("two")], Then::Hang),
        ])
        .await;
        let (errors, _) = receive(url, "two").await;
        assert!(errors[0].contains("silent"), "{errors:?}");
    }

    #[tokio::test]
    async fn chat_returns_after_a_revoked_subscription() {
        let url = twitch(vec![
            (vec![welcome(), message("revocation", serde_json::json!({}))], Then::Hang),
            (vec![welcome(), chat("two")], Then::Hang),
        ])
        .await;
        assert_eq!(receive(url, "two").await.1, 2);
    }

    #[tokio::test]
    async fn moving_servers_keeps_the_subscription() {
        let next = twitch(vec![(vec![welcome(), chat("two")], Then::Hang)]).await;
        let moved = message(
            "session_reconnect",
            serde_json::json!({"session": {"id": "s", "reconnect_url": next}}),
        );
        let url = twitch(vec![(vec![welcome(), moved], Then::Hang)]).await;
        assert_eq!(receive(url, "two").await, (vec![], 1));
    }

    #[tokio::test]
    async fn repeated_failures_are_shown_once() {
        let url = twitch(vec![
            (vec![], Then::Hang),
            (vec![], Then::Hang),
            (vec![welcome(), chat("two")], Then::Hang),
        ])
        .await;
        assert_eq!(receive(url, "two").await.0.len(), 1);
    }

    #[tokio::test]
    async fn reconnecting_does_not_announce_people_again() {
        let join = ":amy!amy@amy.tmi.twitch.tv JOIN #c".to_string();
        let url = twitch(vec![(vec![join], Then::Hang)]).await;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut present = HashSet::new();
        for _ in 0..2 {
            let _ = irc_session(&url, FAST, "t", "c", &mut present, &tx).await;
        }
        assert!(matches!(rx.try_recv(), Ok(AppEvent::UserJoined(u)) if u == "amy"));
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn missing_irc_permission_is_reported_once_without_retrying() {
        let notice = ":tmi.twitch.tv NOTICE * :Login unsuccessful".to_string();
        let url = twitch(vec![(vec![notice], Then::Hang)]).await;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let run = keep_connected("Join/part", FAST, &tx, || async {
            irc_session(&url, FAST, "t", "c", &mut HashSet::new(), &tx).await
        });
        timeout(Duration::from_secs(5), run).await.expect("kept retrying");
        assert!(matches!(rx.try_recv(), Ok(AppEvent::Error(e)) if e.contains("chat:read")));
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn rejected_irc_login_is_recognised() {
        let notice = ":tmi.twitch.tv NOTICE * :Login authentication failed".to_string();
        let url = twitch(vec![(vec![notice], Then::Hang)]).await;
        let (tx, _rx) = mpsc::unbounded_channel();
        let result = irc_session(&url, FAST, "t", "c", &mut HashSet::new(), &tx).await;
        assert!(result.unwrap_err().is::<LoginRejected>());
    }
}
