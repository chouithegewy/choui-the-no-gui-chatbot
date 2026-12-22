# Chat overlay over games (Sway/Wayland) — design

Date: 2026-12-21 · Status: awaiting approval

## Why

While playing a game on stream, the streamer wants to see when people chat
without alt-tabbing. The current overlay is a normal iced 0.12 window: on Sway
it gets tiled into half the screen, can't sit above a fullscreen game, has an
opaque background, and takes clicks.

## Goals

- Twitch chat appears in a box drawn **on top of the game**, including
  fullscreen games, on Sway.
- The box **never takes input**: mouse clicks and keyboard go straight to
  whatever is underneath, as if the box weren't there.
- See-through: no window background; only the message lines are visible.

## Non-goals

- Interacting with the overlay (scrolling, clicking, typing). The terminal UI
  keeps full history and the input box.
- Emote images in the overlay. Emote names show as text.
- Hiding the overlay from OBS. Wayland can't exclude one surface from a
  whole-screen capture; capture the game window instead if viewers shouldn't
  see it.
- X11 / GNOME support for the overlay (layer-shell is a wlroots/KDE protocol).

## Anti-goals (a failure even if it "works")

- The overlay steals a click or a keypress from the game.
- It noticeably costs CPU/GPU while gaming (the original point of the app).
- It covers part of the game permanently when nobody is chatting.

## Approaches considered

1. **Upgrade in place — chosen.** iced 0.12 → 0.14 plus `iced_layershell`
   0.19, overlay stays in the same process. Builds on the existing `gui.rs`;
   one program to run. Cost: library upgrade rewrites `gui.rs` and changes
   startup in `main.rs`.
2. Separate overlay program fed over a local socket. Isolates crashes, but adds
   plumbing and a second program to run; more than this needs.
3. Hand-built layer-shell surface (smithay-client-toolkit + software text
   rendering). Lightest possible, but hand-written text layout/fonts/emoji —
   most code to maintain.

Rejected outright: Sway window rules on a normal window (can't go above
fullscreen, can't be click-through); dunst notifications (popups, not a log).

## Design

Decided with the streamer:
- Persistent chat box over the game (option A), built with approach 1.
- Not clickable and must not block clicks.

Verified: `iced_layershell`'s `events_transparent: true` sets an empty Wayland
input region on the surface (layershellev 0.19.1, `src/lib.rs` ~2216), so the
compositor routes all pointer input to the surface below.

Proposed defaults (Claude's calls, open to correction):
- **Layer settings:** `Layer::Overlay` (above fullscreen), `events_transparent:
  true`, `KeyboardInteractivity::None`, `exclusive_zone: 0` (doesn't push
  tiled windows or bars).
- **Position/size:** top-right corner, 20 px margin, 420 × 320 px. Corner
  configurable with `OVERLAY_POSITION=top-left|top-right|bottom-left|bottom-right`
  in `.env`.
- **Content:** newest message at the bottom, up to 8 visible. Each line is
  `user: text`, white text with the username in a color, ~18 px, on its own
  dark translucent strip (black ~60%) so it's readable over bright scenes.
- **Fading:** each message disappears 30 s after it arrives, so the box is
  fully invisible when chat is quiet.
- **Join alerts:** shown as a line (`→ name joined`) in the same box when the
  app emits them (they don't arrive until the separate IRC login fix lands).
- **CPU:** no constant timer. Redraw only when a message arrives or one
  expires. (Today's overlay ticks 10×/second forever.)
- **On/off:** on by default; `OVERLAY=off` in `.env` disables it.
- **Failure:** if the overlay can't start (X11, GNOME, missing layer-shell),
  print one line saying why and keep chat running.
- **Quitting:** Esc / Ctrl+C in the terminal closes the overlay and exits the
  whole program (fixes today's bug where the overlay keeps the process alive).
  Included because the same startup code is being rewritten.

## Left to the builder

- iced 0.14 / `iced_layershell` 0.19 API specifics, and renderer choice
  (wgpu vs tiny-skia) — pick whichever idles lighter.
- Exact colors, font, username color scheme.
- Verify on Sway 1.11 with a fullscreen game: box visible, clicks and keys
  reach the game, no visible frame-time hit.
