# Chat Overlay Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Replace the tiled, opaque iced 0.12 window with a see-through, click-through Twitch chat box drawn on Sway's overlay layer, above fullscreen games; then (Task 4) make Claude the chat-reply AI.

**Architecture:** Pure chat-log logic (line limit, truncation, 30 s expiry, env parsing) lives in a new tested library module `overlay_model`. A new library module `overlay` renders it with iced 0.14 + `iced_layershell` 0.19 on a layer-shell surface. `main.rs` loads `.env` first, starts the overlay on its own thread (so a failure or panic there can't take chat down), and runs the bot/TUI on the main thread so the process exits when the TUI does.

**Tech Stack:** Rust 2021, iced 0.14, iced_layershell 0.19 (layershellev 0.19.1), tokio broadcast + tokio-stream `BroadcastStream`.

**Spec:** `docs/superpowers/specs/2026-12-21-chat-overlay-design.md`

## Global Constraints

- iced `0.14`, iced_layershell `0.19`. Remove iced `0.12`.
- Layer settings: `Layer::Overlay`, `events_transparent: true`, `KeyboardInteractivity::None`, `exclusive_zone: 0`, namespace `"choui-overlay"`.
- Default position top-right, 20 px margin, size 420 × 320 px.
- `OVERLAY_POSITION=top-left|top-right|bottom-left|bottom-right` (case-insensitive, trimmed); unknown → warn once, use top-right.
- `OVERLAY=off` disables the overlay (also `0`, `false`, `no`, case-insensitive). Default on.
- Up to 8 lines, newest at the bottom; each line disappears 30 s after it arrived.
- Chat line shows `user: text`; join line text is exactly `→ name joined`.
- Message text longer than 200 chars is cut to 200 chars + `…`.
- Window background fully transparent; each line on its own black ~60% strip, white text, ~18 px, username colored.
- No timer while nothing is visible. While lines are visible, a 1 s tick checks expiry (≤ 1 wake-up/s).
- If the overlay can't start, print one line starting `Overlay disabled:` and keep chat running.
- Esc / Ctrl+C in the TUI exits the whole program.
- Git: work on branch `chat-overlay`. Do not commit unless the user asks; each task ends with a `git diff --stat` checkpoint instead.

## Review Focus

1. **Fullscreen game underneath** — the box must still be visible. Test: Task 2 Step 7 (fullscreen window + screenshot).
2. **Clicks/keys while the box is up** — must all reach the game. Test: Task 2 Step 6 (Wayland protocol log shows empty input region, keyboard interactivity 0).
3. **Raid / chat burst or one huge message** — newest line must stay visible, memory bounded. Tests: Task 1 `keeps_only_newest_eight`, `long_text_truncated`; Task 2 view clips oldest at the top (demo includes a long message).
4. **Emoji and non-Latin text** (`🎉`, `こんにちは`) — must render something readable, never crash. Test: Task 2 Step 7 screenshot of demo lines.
5. **Startup emote flood** — 259 `EmoteImage` events must not reach (or lag) the overlay channel. Test: Task 3 Step 1 (only chat/join events forwarded).

---

### Task 1: Chat-log model and settings parsing

**Files:**
- Create: `src/overlay_model.rs` (tests inline in `#[cfg(test)] mod tests`)
- Modify: `src/lib.rs` (add `pub mod overlay_model;`)

**Interfaces:**
- Consumes: `crate::state::AppEvent` (`ChatMessage { user, text }`, `UserJoined(String)`, others ignored).
- Produces:
  - `pub const MAX_LINES: usize = 8;` `pub const LINE_TTL: Duration = Duration::from_secs(30);` `pub const MAX_TEXT_CHARS: usize = 200;`
  - `pub struct OverlayLine { pub user: Option<String>, pub text: String, pub arrived: Instant }` (`user` is `None` for join lines)
  - `pub struct ChatLog` with `new() -> Self`, `push(&mut self, event: &AppEvent, now: Instant) -> bool` (true if a line was added), `expire(&mut self, now: Instant) -> bool` (true if any removed), `lines(&self) -> impl Iterator<Item = &OverlayLine>` (oldest → newest), `is_empty(&self) -> bool`
  - `#[derive(Debug, Clone, Copy, PartialEq, Eq)] pub enum OverlayPosition { TopLeft, TopRight, BottomLeft, BottomRight }` with `pub fn from_setting(value: Option<&str>) -> Result<Self, String>` (`None`/empty → `Ok(TopRight)`; unknown → `Err` naming the value)
  - `pub fn overlay_enabled(value: Option<&str>) -> bool`

- [ ] **Step 1: Create branch** — `git switch -c chat-overlay`

- [ ] **Step 2: Write the failing tests**

```rust
fn chat(u: &str, t: &str) -> AppEvent { AppEvent::ChatMessage { user: u.into(), text: t.into() } }

#[test] fn chat_message_becomes_line() {
    let mut log = ChatLog::new(); let t0 = Instant::now();
    assert!(log.push(&chat("amy", "hi"), t0));
    let l: Vec<_> = log.lines().collect();
    assert_eq!((l[0].user.as_deref(), l[0].text.as_str()), (Some("amy"), "hi"));
}
#[test] fn join_becomes_line_without_user() {
    let mut log = ChatLog::new();
    assert!(log.push(&AppEvent::UserJoined("bob".into()), Instant::now()));
    let l = log.lines().next().unwrap();
    assert_eq!((l.user.as_deref(), l.text.as_str()), (None, "→ bob joined"));
}
#[test] fn other_events_ignored() {
    let mut log = ChatLog::new(); let t0 = Instant::now();
    for e in [AppEvent::Info("x".into()), AppEvent::Error("x".into()), AppEvent::UserLeft("x".into())] {
        assert!(!log.push(&e, t0));
    }
    assert!(log.is_empty());
}
#[test] fn keeps_only_newest_eight() {
    let mut log = ChatLog::new(); let t0 = Instant::now();
    for i in 0..100 { log.push(&chat("u", &format!("m{i}")), t0); }
    let texts: Vec<_> = log.lines().map(|l| l.text.clone()).collect();
    assert_eq!(texts.len(), 8);
    assert_eq!((texts[0].as_str(), texts[7].as_str()), ("m92", "m99"));
}
#[test] fn long_text_truncated() {
    let mut log = ChatLog::new();
    log.push(&chat("u", &"é".repeat(500)), Instant::now());
    let text = &log.lines().next().unwrap().text;
    assert_eq!(text.chars().count(), 201);
    assert!(text.ends_with('…'));
}
#[test] fn expire_removes_after_30s() {
    let mut log = ChatLog::new(); let t0 = Instant::now();
    log.push(&chat("u", "a"), t0);
    assert!(!log.expire(t0 + Duration::from_secs(29)));
    assert!(log.expire(t0 + Duration::from_secs(30)));
    assert!(log.is_empty());
}
#[test] fn expire_keeps_newer() {
    let mut log = ChatLog::new(); let t0 = Instant::now();
    log.push(&chat("u", "a"), t0);
    log.push(&chat("u", "b"), t0 + Duration::from_secs(10));
    log.expire(t0 + Duration::from_secs(30));
    assert_eq!(log.lines().map(|l| l.text.as_str()).collect::<Vec<_>>(), ["b"]);
}
#[test] fn position_parsing() {
    use OverlayPosition::*;
    assert_eq!(OverlayPosition::from_setting(None), Ok(TopRight));
    assert_eq!(OverlayPosition::from_setting(Some("")), Ok(TopRight));
    assert_eq!(OverlayPosition::from_setting(Some("bottom-left")), Ok(BottomLeft));
    assert_eq!(OverlayPosition::from_setting(Some(" TOP-LEFT ")), Ok(TopLeft));
    assert!(OverlayPosition::from_setting(Some("middle")).unwrap_err().contains("middle"));
}
#[test] fn overlay_enabled_parsing() {
    assert!(overlay_enabled(None));
    assert!(overlay_enabled(Some("on")));
    for v in ["off", "OFF", " 0 ", "false", "No"] { assert!(!overlay_enabled(Some(v)), "{v}"); }
}
```

- [ ] **Step 3: Run tests, expect FAIL** — `cargo test --lib overlay_model` → compile error (module/items missing).

- [ ] **Step 4: Implement `src/overlay_model.rs`** — `ChatLog` wraps a `VecDeque<OverlayLine>`; `push` drops from the front past `MAX_LINES`; truncation counts `chars()`, not bytes.

- [ ] **Step 5: Run tests, expect PASS** — `cargo test --lib overlay_model` → 9 passed.

- [ ] **Step 6: Checkpoint** — `git diff --stat` shows only `src/lib.rs`, `src/overlay_model.rs`.

---

### Task 2: Layer-shell overlay on iced 0.14, plus a demo binary

**Files:**
- Modify: `Cargo.toml` — `iced = { version = "0.14", features = ["tokio"] }`, add `iced_layershell = "0.19"`, `tokio-stream` features `["net", "sync"]`
- Create: `src/overlay.rs`; Modify: `src/lib.rs` (add `pub mod overlay;`)
- Create: `src/bin/overlay_demo.rs`
- Leave `src/gui.rs` and `src/main.rs` alone: the main binary won't compile against iced 0.14 until Task 3, so Task 2 builds only the lib and `overlay_demo` targets.

**Interfaces:**
- Consumes: Task 1's `ChatLog`, `OverlayLine`, `OverlayPosition`.
- Produces: `pub fn run_overlay(rx: tokio::sync::broadcast::Receiver<AppEvent>, position: OverlayPosition) -> Result<(), iced_layershell::Error>` in `src/overlay.rs`.

Design for `src/overlay.rs` (builder fills bodies):
- State = `ChatLog`. Message enum with `#[to_layer_message]`: `Event(AppEvent)`, `Tick`.
- `BootFn` is called through `&self`, so hold the receiver in `Mutex<Option<Receiver>>` and `take()` it in boot; boot returns `Task::run(BroadcastStream::new(rx) filtered to Ok values, Message::Event)`.
- `update`: `Event(e)` → `log.push(&e, Instant::now())`; `Tick` → `log.expire(Instant::now())`.
- `subscription`: `Subscription::none()` when `log.is_empty()`, else `iced::time::every(Duration::from_secs(1)).map(|_| Message::Tick)`.
- `view`: lines oldest→newest in a column, **always bottom-aligned** in a 420×320 container with `clip(true)`, so overflow cuts the oldest at the top and the newest stays visible. Lines align right for `*Right` positions, left for `*Left`. Each line: container with black α≈0.6 background, small radius, padding; text 18 px, username in a color picked by hashing the name into a fixed palette of ~8 readable colors, then `": "` and the text (white, wrapping).
- `.style(|_, _| Appearance { background_color: Color::TRANSPARENT, text_color: Color::WHITE })`
- Settings: `layer: Layer::Overlay`, `size: Some((420, 320))`, `anchor` from position (e.g. `Anchor::Top | Anchor::Right`), `margin` 20 on all sides (tuple is top, right, bottom, left), `keyboard_interactivity: KeyboardInteractivity::None`, `exclusive_zone: 0`, `events_transparent: true`, `start_mode` default.

`src/bin/overlay_demo.rs`: reads `OVERLAY_POSITION` (warn + top-right on error), spawns a thread that sends these events 2 s apart through a broadcast channel, then sleeps forever; runs `run_overlay` on the main thread:
`amy: hi chat!`, `UserJoined("bob")`, `bob: こんにちは 🎉`, `carl:` + 300-char sentence, `dana: gg`.

- [ ] **Step 1: Update `Cargo.toml`** per Files above.
- [ ] **Step 2: Write `src/overlay.rs` and `src/bin/overlay_demo.rs`.**
- [ ] **Step 3: Build** — `cargo build --lib --bin overlay_demo` → Finished, no errors.
- [ ] **Step 4: Tests still pass** — `cargo test --lib` → all pass.
- [ ] **Step 5: Visual check** — run `cargo run --bin overlay_demo` in background; after 12 s `grim -g "1480,0 440x360" shot.png` and inspect: lines visible top-right, desktop visible between/around strips, long message wrapped, newest at bottom.
- [ ] **Step 6: Click-through/keyboard check** — run demo with `WAYLAND_DEBUG=1` for 5 s, grep stderr. Expected: `get_layer_surface(..., 3, "choui-overlay")` (3 = overlay), `set_size(420, 320)`, `set_anchor(9)` (top=1 | right=8), `set_exclusive_zone(0)`, `set_keyboard_interactivity(0)`, and `wl_surface…set_input_region(wl_region…)` with **no** `wl_region…add(` for that region.
- [ ] **Step 7: Over-fullscreen check** — with demo running, open `foot`, `swaymsg '[app_id="foot"] fullscreen enable'` on it, screenshot; overlay lines visible above it; then close that foot. Emoji/Japanese line readable (boxes acceptable only if no crash; note it).
- [ ] **Step 8: Idle cost** — after the last demo line expires (≥ 40 s after start), sample `/proc/<pid>/stat` utime+stime over 10 s → ≤ 1 tick/s (≈0% CPU).
- [ ] **Step 9: Checkpoint** — `git diff --stat`.

---

### Task 3: Wire the overlay into the app; exit with the TUI

**Files:**
- Modify: `src/main.rs` (`main()`, `run_bot()` event forwarding, remove `mod gui;` and iced imports)
- Delete: `src/gui.rs`

**Interfaces:**
- Consumes: `run_overlay`, `OverlayPosition::from_setting`, `overlay_enabled`.
- Produces: none.

- [ ] **Step 1: Forward only displayable events** — in `run_bot`'s `rx.recv()` arm, replace `broadcast_tx.send(evt.clone())` with a send only for `ChatMessage` and `UserJoined`.
- [ ] **Step 2: Rewrite `main()`**:
  1. `dotenv().ok()` first (remove the call from `run_bot`).
  2. Create the broadcast channel (capacity 100).
  3. If `overlay_enabled(env OVERLAY)`: resolve position (on `Err(msg)` print `Overlay: {msg}, using top-right`). If `WAYLAND_DISPLAY` is unset, print `Overlay disabled: not a Wayland session`. Else spawn thread `"overlay"` running `std::panic::catch_unwind(|| run_overlay(rx, pos))`; on `Ok(Err(e))` print `Overlay disabled: {e}`; on panic print `Overlay disabled: compositor lacks layer-shell support`.
  4. Build a multi-thread tokio runtime on the main thread, `block_on(run_bot(tx))`, return its result (process exits → overlay goes with it).
- [ ] **Step 3: Delete `src/gui.rs`; build all** — `cargo build --all-targets` → Finished; `cargo test` → all pass.
- [ ] **Step 4: No-Wayland fallback** — from an empty scratch dir (no `.env` found): `env -u WAYLAND_DISPLAY timeout 10 <repo>/target/debug/choui-the-no-gui-chatbot` → prints `Overlay disabled: not a Wayland session` and `BOT_USER_ID not set`, exit code 1 (not 124).
- [ ] **Step 5: Exits when bot stops** — same, with `WAYLAND_DISPLAY` set → exit code 1 within 10 s (was 124: overlay used to keep it alive).
- [ ] **Step 6: `OVERLAY=off`** — same with `OVERLAY=off WAYLAND_DEBUG=1` → no `zwlr_layer_shell` in stderr, exit 1.
- [ ] **Step 7: Real run** — in the repo (real `.env`, cached token), run in a pty in background; confirm TUI shows `Subscribed to chat` and WAYLAND_DEBUG shows the layer surface; stop by PID.
- [ ] **Step 8: Checkpoint** — `git diff --stat`; hand to user for an in-game test and a commit decision.

---

### Task 4: Claude as the chat-reply AI

Separate request from the overlay spec (user: use the Claude API credits included in their Claude Ultra plan instead of the local Ollama model). It lives here because the official `anthropic` crate needs `web-sys >= 0.3.70`, which iced 0.12 blocks (`=0.3.67` pin); Task 2's upgrade removes that pin.

**Files:**
- Modify: `Cargo.toml` — `anthropic = "0.3"`; dev-dependency `anthropic = { version = "0.3", features = ["test-util"] }`
- Create: `src/claude.rs` (Anthropic-only; Gemini/Ollama code in `src/ai.rs` is not mixed with SDK calls)
- Modify: `src/lib.rs` (`pub mod claude;`), `src/config.rs`, `src/ai.rs`, `src/main.rs`, `.env.example`; local `.env`: `LLM_PROVIDER=claude`

**Interfaces:**
- Consumes: `ai::SYSTEM_PROMPT` (make it `pub(crate)`), `Config`.
- Produces:
  - `LlmProvider::Claude` (selected by `LLM_PROVIDER=claude` or `anthropic`, case-insensitive); `Config.claude_model: String` from `CLAUDE_MODEL`, default `"claude-opus-5-5"`.
  - `pub async fn reply(client: &anthropic::Client, model: &str, system: &str, prompt: &str) -> anyhow::Result<Option<String>>` — `None` on `stop_reason == Refusal`.
  - `pub async fn ask_claude(prompt: &str, config: &Config) -> anyhow::Result<String>` — one shared client (`OnceLock`, `Client::from_env()`, which reads `ANTHROPIC_API_KEY` or the `ant auth login` sign-in); refusal → `Err("Claude declined to answer")`.
- Request: beta messages endpoint, `system` = SYSTEM_PROMPT, `max_tokens` 16000, effort `low` (short chat replies), `add_beta("server-side-fallback-2026-07-01")` + `fallbacks(Default)`; read text only from blocks after the last `fallback` block. Reply cut to 500 chars (Twitch's message limit).

- [ ] **Step 1: Add the crate** — `cargo add anthropic@0.3` and `cargo add --dev anthropic@0.3 --features test-util` → resolves (after Task 2).
- [ ] **Step 2: Write failing tests in `src/claude.rs`** using `anthropic::transport::mock::MockHttpClient` (exact mock message constructor for the beta endpoint: check the crate's `api.md`/`examples/`):
  - `returns_reply_text`: mocked reply `"Hi chat!"` → `Ok(Some("Hi chat!"))`
  - `refusal_returns_none`: mocked refusal → `Ok(None)`
  - `long_reply_cut_to_500_chars`: mocked 900-char reply → `chars().count() == 500`
- [ ] **Step 3: Run, expect FAIL** — `cargo test --lib claude` → compile error.
- [ ] **Step 4: Implement** `src/claude.rs`, the `Config`/`LlmProvider` additions, and the `ai::ask_ai` dispatch arm.
- [ ] **Step 5: Surface AI failures** — in `main.rs`, the two `ask_ai` call sites send `AppEvent::Error(format!("AI reply failed: {e}"))` to the TUI channel instead of `Err(_) => {}` (so "no credits"/"not signed in" is visible).
- [ ] **Step 6: Run, expect PASS** — `cargo test` → all pass; `cargo build --all-targets` clean.
- [ ] **Step 7: Live check (only with the user's OK — billed)** — after the user signs in, one real call via an `#[ignore]` test `live_claude_reply` (`cargo test --lib claude -- --ignored`) → prints a short reply.
- [ ] **Step 8: Checkpoint** — `git diff --stat`; `.env` stays untracked.
