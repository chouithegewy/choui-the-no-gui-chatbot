//! Shows the chat overlay with made-up messages, so it can be checked (or
//! positioned over a game) without going live. Run: cargo run --bin overlay_demo

use std::time::Duration;

use choui_the_no_gui_chatbot::overlay::run_overlay;
use choui_the_no_gui_chatbot::overlay_model::OverlayPosition;
use choui_the_no_gui_chatbot::state::AppEvent;

fn chat(user: &str, text: &str) -> AppEvent {
    AppEvent::ChatMessage { user: user.into(), text: text.into() }
}

fn main() {
    let position = OverlayPosition::from_setting(std::env::var("OVERLAY_POSITION").ok().as_deref())
        .unwrap_or_else(|msg| {
            eprintln!("Overlay: {msg}, using top-right");
            OverlayPosition::TopRight
        });

    let long = "this is a really long chat message that keeps going and going to see how \
                the overlay wraps text that does not fit on one line, "
        .repeat(3);
    let script = [
        chat("amy", "hi chat!"),
        AppEvent::UserJoined("bob".into()),
        chat("bob", "こんにちは 🎉"),
        chat("carl", &long[..300]),
        chat("dana", "gg"),
        AppEvent::Ping { user: "amy".into(), message: "check your mic".into() },
    ];

    let (tx, rx) = tokio::sync::broadcast::channel(16);
    std::thread::spawn(move || {
        // Twice through: 12 lines, more than the overlay keeps.
        for event in script.iter().chain(script.iter()) {
            std::thread::sleep(Duration::from_secs(2));
            let _ = tx.send(event.clone());
        }
        // Keep the sender alive so the overlay's event stream stays open.
        loop {
            std::thread::sleep(Duration::from_secs(3600));
        }
    });

    if let Err(e) = run_overlay(rx, position) {
        eprintln!("Overlay disabled: {e}");
        std::process::exit(1);
    }
}
