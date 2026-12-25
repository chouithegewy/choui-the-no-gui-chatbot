//! What the chat overlay shows: the last few chat/join lines, each fading out
//! after a while, plus parsing of the overlay's `.env` settings.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::state::AppEvent;

pub const MAX_LINES: usize = 8;
pub const LINE_TTL: Duration = Duration::from_secs(30);
pub const MAX_TEXT_CHARS: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverlayLine {
    /// `None` for join and ping lines.
    pub user: Option<String>,
    pub text: String,
    /// A `!ping`, drawn highlighted.
    pub ping: bool,
    pub arrived: Instant,
}

#[derive(Debug, Default)]
pub struct ChatLog {
    lines: VecDeque<OverlayLine>,
}

impl ChatLog {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a line for chat messages, joins and pings; ignores every other event.
    /// Returns whether a line was added.
    pub fn push(&mut self, event: &AppEvent, now: Instant) -> bool {
        let (user, text) = match event {
            AppEvent::ChatMessage { user, text } => (Some(user.clone()), truncate(text)),
            AppEvent::UserJoined(name) => (None, format!("→ {name} joined")),
            AppEvent::Ping { user, message } if message.is_empty() => {
                (None, format!("🔔 {user} pinged you!"))
            }
            AppEvent::Ping { user, message } => {
                (None, truncate(&format!("🔔 {user} pinged you: {message}")))
            }
            _ => return false,
        };
        let ping = matches!(event, AppEvent::Ping { .. });
        self.lines.push_back(OverlayLine { user, text, ping, arrived: now });
        while self.lines.len() > MAX_LINES {
            self.lines.pop_front();
        }
        true
    }

    /// Drops lines that have been visible for `LINE_TTL`. Returns whether any were dropped.
    pub fn expire(&mut self, now: Instant) -> bool {
        let before = self.lines.len();
        self.lines
            .retain(|line| now.saturating_duration_since(line.arrived) < LINE_TTL);
        self.lines.len() != before
    }

    /// Oldest first, newest last.
    pub fn lines(&self) -> impl Iterator<Item = &OverlayLine> {
        self.lines.iter()
    }

    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }
}

fn truncate(text: &str) -> String {
    if text.chars().count() <= MAX_TEXT_CHARS {
        return text.to_string();
    }
    let mut cut: String = text.chars().take(MAX_TEXT_CHARS).collect();
    cut.push('…');
    cut
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlayPosition {
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

impl OverlayPosition {
    /// Reads `OVERLAY_POSITION`. Unset or empty means top-right.
    pub fn from_setting(value: Option<&str>) -> Result<Self, String> {
        let value = value.unwrap_or("").trim();
        match value.to_ascii_lowercase().as_str() {
            "" | "top-right" => Ok(Self::TopRight),
            "top-left" => Ok(Self::TopLeft),
            "bottom-left" => Ok(Self::BottomLeft),
            "bottom-right" => Ok(Self::BottomRight),
            _ => Err(format!(
                "unknown OVERLAY_POSITION '{value}' (use top-left, top-right, bottom-left or bottom-right)"
            )),
        }
    }
}

/// Reads `OVERLAY`. On unless set to off, 0, false or no.
pub fn overlay_enabled(value: Option<&str>) -> bool {
    !matches!(
        value.map(|v| v.trim().to_ascii_lowercase()).as_deref(),
        Some("off" | "0" | "false" | "no")
    )
}

/// Whether the overlay shows this event; everything else stays out of its channel
/// (notably the ~259 emote images sent at startup).
pub fn is_overlay_event(event: &AppEvent) -> bool {
    matches!(event, AppEvent::ChatMessage { .. } | AppEvent::UserJoined(_) | AppEvent::Ping { .. })
}

/// How many times the overlay is restarted after it stops before giving up.
pub const OVERLAY_MAX_RESTARTS: usize = 5;

/// Runs the overlay and restarts it when it stops (for example when the
/// monitor it was on goes away), up to `max_restarts` times. Every stop is
/// reported through `notify`, so it shows in the terminal UI.
/// `attempt` runs the overlay once: `Ok` when it closed, `Err` with a reason.
pub fn supervise_overlay(
    mut attempt: impl FnMut() -> Result<(), String>,
    mut notify: impl FnMut(AppEvent),
    mut pause: impl FnMut(),
    max_restarts: usize,
) {
    let mut restarts = 0;
    loop {
        let reason = match attempt() {
            Ok(()) => "closed by the compositor".to_string(),
            Err(e) => e,
        };
        if restarts == max_restarts {
            notify(AppEvent::Error(format!(
                "Overlay disabled after {restarts} restarts: {reason}"
            )));
            return;
        }
        notify(AppEvent::Error(format!("Overlay stopped ({reason}); restarting")));
        pause();
        restarts += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chat(u: &str, t: &str) -> AppEvent {
        AppEvent::ChatMessage { user: u.into(), text: t.into() }
    }

    #[test]
    fn chat_message_becomes_line() {
        let mut log = ChatLog::new();
        let t0 = Instant::now();
        assert!(log.push(&chat("amy", "hi"), t0));
        let l: Vec<_> = log.lines().collect();
        assert_eq!((l[0].user.as_deref(), l[0].text.as_str()), (Some("amy"), "hi"));
    }

    #[test]
    fn join_becomes_line_without_user() {
        let mut log = ChatLog::new();
        assert!(log.push(&AppEvent::UserJoined("bob".into()), Instant::now()));
        let l = log.lines().next().unwrap();
        assert_eq!((l.user.as_deref(), l.text.as_str()), (None, "→ bob joined"));
    }

    #[test]
    fn ping_becomes_highlighted_line() {
        let ping = |message: &str| AppEvent::Ping { user: "amy".into(), message: message.into() };
        let mut log = ChatLog::new();
        for e in [ping("check your mic"), ping("")] {
            assert!(is_overlay_event(&e));
            log.push(&e, Instant::now());
        }
        log.push(&chat("amy", "hi"), Instant::now());
        let lines: Vec<_> = log.lines().map(|l| (l.text.as_str(), l.ping)).collect();
        assert_eq!(
            lines,
            [("🔔 amy pinged you: check your mic", true), ("🔔 amy pinged you!", true), ("hi", false)]
        );
    }

    #[test]
    fn other_events_ignored() {
        let mut log = ChatLog::new();
        let t0 = Instant::now();
        for e in [AppEvent::Info("x".into()), AppEvent::Error("x".into()), AppEvent::UserLeft("x".into())] {
            assert!(!log.push(&e, t0));
        }
        assert!(log.is_empty());
    }

    #[test]
    fn keeps_only_newest_eight() {
        let mut log = ChatLog::new();
        let t0 = Instant::now();
        for i in 0..100 {
            log.push(&chat("u", &format!("m{i}")), t0);
        }
        let texts: Vec<_> = log.lines().map(|l| l.text.clone()).collect();
        assert_eq!(texts.len(), 8);
        assert_eq!((texts[0].as_str(), texts[7].as_str()), ("m92", "m99"));
    }

    #[test]
    fn long_text_truncated() {
        let mut log = ChatLog::new();
        log.push(&chat("u", &"é".repeat(500)), Instant::now());
        let text = &log.lines().next().unwrap().text;
        assert_eq!(text.chars().count(), 201);
        assert!(text.ends_with('…'));
    }

    #[test]
    fn expire_removes_after_30s() {
        let mut log = ChatLog::new();
        let t0 = Instant::now();
        log.push(&chat("u", "a"), t0);
        assert!(!log.expire(t0 + Duration::from_secs(29)));
        assert!(log.expire(t0 + Duration::from_secs(30)));
        assert!(log.is_empty());
    }

    #[test]
    fn expire_keeps_newer() {
        let mut log = ChatLog::new();
        let t0 = Instant::now();
        log.push(&chat("u", "a"), t0);
        log.push(&chat("u", "b"), t0 + Duration::from_secs(10));
        log.expire(t0 + Duration::from_secs(30));
        assert_eq!(log.lines().map(|l| l.text.as_str()).collect::<Vec<_>>(), ["b"]);
    }

    #[test]
    fn position_parsing() {
        use OverlayPosition::*;
        assert_eq!(OverlayPosition::from_setting(None), Ok(TopRight));
        assert_eq!(OverlayPosition::from_setting(Some("")), Ok(TopRight));
        assert_eq!(OverlayPosition::from_setting(Some("bottom-left")), Ok(BottomLeft));
        assert_eq!(OverlayPosition::from_setting(Some(" TOP-LEFT ")), Ok(TopLeft));
        assert!(OverlayPosition::from_setting(Some("middle")).unwrap_err().contains("middle"));
    }

    #[test]
    fn overlay_enabled_parsing() {
        assert!(overlay_enabled(None));
        assert!(overlay_enabled(Some("on")));
        for v in ["off", "OFF", " 0 ", "false", "No"] {
            assert!(!overlay_enabled(Some(v)), "{v}");
        }
    }

    #[test]
    fn only_chat_and_joins_go_to_overlay() {
        assert!(is_overlay_event(&chat("amy", "hi")));
        assert!(is_overlay_event(&AppEvent::UserJoined("bob".into())));
        let img = image::DynamicImage::new_rgba8(1, 1);
        for e in [
            AppEvent::EmoteImage("Kappa".into(), img),
            AppEvent::Info("x".into()),
            AppEvent::Error("x".into()),
            AppEvent::UserLeft("x".into()),
        ] {
            assert!(!is_overlay_event(&e));
        }
    }

    fn message(event: &AppEvent) -> &str {
        match event {
            AppEvent::Error(m) | AppEvent::Info(m) => m,
            other => panic!("unexpected event {other:?}"),
        }
    }

    #[test]
    fn overlay_restarts_until_budget_is_spent() {
        let (mut attempts, mut pauses, mut notes) = (0, 0, Vec::new());
        supervise_overlay(
            || {
                attempts += 1;
                Err("boom".to_string())
            },
            |e| notes.push(e),
            || pauses += 1,
            2,
        );
        assert_eq!((attempts, pauses, notes.len()), (3, 2, 3));
        assert!(notes.iter().all(|e| message(e).contains("boom")));
        assert!(message(&notes[0]).contains("restarting"));
        assert!(message(notes.last().unwrap()).contains("disabled"));
    }

    #[test]
    fn overlay_that_closes_is_reported_and_restarted() {
        let mut results = vec![Ok(()), Err("gone".to_string())].into_iter();
        let mut notes = Vec::new();
        supervise_overlay(|| results.next().unwrap(), |e| notes.push(e), || {}, 1);
        assert!(results.next().is_none(), "both attempts ran");
        assert!(message(&notes[0]).contains("closed"));
        assert!(message(&notes[0]).contains("restarting"));
        assert!(message(&notes[1]).contains("disabled"));
    }
}
