//! The chat overlay: a see-through box drawn above fullscreen games that shows
//! the last few chat lines. It never takes input: clicks and keys go to
//! whatever is underneath.
//!
//! It sits on Wayland's overlay layer where the compositor has one (Sway, KDE).
//! Elsewhere (GNOME, X11) it is an X11 window: see `overlay_x11`.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use iced::widget::scrollable::{Direction, Scrollbar};
use iced::advanced::{mouse, renderer};
use iced::widget::{column, container, rich_text, scrollable, span, text::Span};
use iced::{
    alignment, Alignment, Border, Color, Element, Font, Length, Pixels, Rectangle, Size, Subscription,
    Task, Theme,
};
use iced_layershell::reexport::{Anchor, KeyboardInteractivity, Layer};
use iced_layershell::settings::{LayerShellSettings, Settings};
use iced_layershell::{application, to_layer_message};
use iced_runtime::user_interface::{Cache, UserInterface};
use tokio::sync::broadcast::Receiver;
use tokio_stream::wrappers::BroadcastStream;
use tokio_stream::StreamExt;

use crate::overlay_model::{ChatLog, OverlayLine, OverlayPosition};
use crate::state::AppEvent;

pub(crate) const NAMESPACE: &str = "choui-overlay";
pub(crate) const WIDTH: u32 = 420;
pub(crate) const HEIGHT: u32 = 320;
pub(crate) const MARGIN: i32 = 20;
const TEXT_SIZE: f32 = 18.0;
const PING_BACKGROUND: Color = Color::from_rgb(1.0, 0.76, 0.03);
const LINE_BACKGROUND: Color = Color::from_rgba(0.0, 0.0, 0.0, 0.6);

/// Username colors, all readable on the dark line background.
const NAME_COLORS: [Color; 8] = [
    Color::from_rgb(1.0, 0.50, 0.31), // coral
    Color::from_rgb(0.36, 0.72, 1.0), // sky blue
    Color::from_rgb(0.60, 0.80, 0.20), // yellow-green
    Color::from_rgb(1.0, 0.41, 0.71), // pink
    Color::from_rgb(1.0, 0.84, 0.0), // gold
    Color::from_rgb(0.0, 0.81, 0.82), // turquoise
    Color::from_rgb(0.73, 0.55, 1.0), // lavender
    Color::from_rgb(1.0, 0.42, 0.42), // light red
];

struct Overlay {
    log: ChatLog,
    position: OverlayPosition,
}

#[to_layer_message]
#[derive(Debug, Clone)]
enum Message {
    Event(AppEvent),
    Tick,
}

/// How the overlay gets on screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Backend {
    LayerShell,
    X11,
}

fn choose_backend(has_layer_shell: bool, has_x11: bool) -> Result<Backend, String> {
    match (has_layer_shell, has_x11) {
        (true, _) => Ok(Backend::LayerShell),
        (false, true) => Ok(Backend::X11),
        (false, false) => Err("this desktop has neither layer-shell nor X11".to_string()),
    }
}

/// Runs the overlay until the process exits. Returns an error if it can't be
/// shown on this desktop.
pub fn run_overlay(rx: Receiver<AppEvent>, position: OverlayPosition) -> Result<(), String> {
    match choose_backend(has_layer_shell(), std::env::var_os("DISPLAY").is_some())? {
        Backend::LayerShell => run_layer_shell(rx, position).map_err(|e| e.to_string()),
        Backend::X11 => crate::overlay_x11::run(rx, position).map_err(|e| e.to_string()),
    }
}

/// Asks the Wayland compositor, if there is one, whether it has layer-shell.
fn has_layer_shell() -> bool {
    use wayland_client::globals::{registry_queue_init, GlobalListContents};
    use wayland_client::protocol::wl_registry::{self, WlRegistry};
    use wayland_client::{Connection, Dispatch, QueueHandle};

    struct Probe;
    impl Dispatch<WlRegistry, GlobalListContents> for Probe {
        fn event(
            _: &mut Self,
            _: &WlRegistry,
            _: wl_registry::Event,
            _: &GlobalListContents,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    let Ok(conn) = Connection::connect_to_env() else {
        return false;
    };
    registry_queue_init::<Probe>(&conn).is_ok_and(|(globals, _queue)| {
        globals
            .contents()
            .with_list(|list| list.iter().any(|g| g.interface == "zwlr_layer_shell_v1"))
    })
}

/// Draws the chat view on the CPU, for the X11 overlay.
pub(crate) struct Painter {
    renderer: iced_tiny_skia::Renderer,
    pixmap: tiny_skia::Pixmap,
    mask: tiny_skia::Mask,
    position: OverlayPosition,
}

impl Painter {
    pub(crate) fn new(position: OverlayPosition) -> Self {
        Self {
            renderer: iced_tiny_skia::Renderer::new(Font::DEFAULT, Pixels(16.0)),
            pixmap: tiny_skia::Pixmap::new(WIDTH, HEIGHT).expect("the overlay size is not zero"),
            mask: tiny_skia::Mask::new(WIDTH, HEIGHT).expect("the overlay size is not zero"),
            position,
        }
    }

    /// Returns `WIDTH` x `HEIGHT` premultiplied pixels. iced's software
    /// renderer writes them as BGRA, which is what X11 takes.
    pub(crate) fn paint(&mut self, log: &ChatLog) -> &[u8] {
        self.paint_over(log, Color::TRANSPARENT);
        self.pixmap.data()
    }

    fn paint_over(&mut self, log: &ChatLog, background: Color) {
        let size = Size::new(WIDTH as f32, HEIGHT as f32);
        let mut ui = UserInterface::build(
            chat_view::<iced_tiny_skia::Renderer>(log, self.position),
            size,
            Cache::new(),
            &mut self.renderer,
        );
        ui.draw(
            &mut self.renderer,
            &Theme::Dark,
            &renderer::Style { text_color: Color::WHITE },
            mouse::Cursor::Unavailable,
        );
        let viewport = iced_graphics::Viewport::with_physical_size(Size::new(WIDTH, HEIGHT), 1.0);
        self.renderer.draw(
            &mut self.pixmap.as_mut(),
            &mut self.mask,
            &viewport,
            &[Rectangle::with_size(size)],
            background,
        );
    }
}

fn run_layer_shell(
    rx: Receiver<AppEvent>,
    position: OverlayPosition,
) -> Result<(), iced_layershell::Error> {
    // The boot function is called through `&self`, so the receiver is taken
    // out of a Mutex the first time it runs.
    let rx = Mutex::new(Some(rx));
    let boot = move || {
        let overlay = Overlay { log: ChatLog::new(), position };
        let events = match rx.lock().ok().and_then(|mut slot| slot.take()) {
            Some(rx) => Task::run(
                BroadcastStream::new(rx).filter_map(|event| event.ok()),
                Message::Event,
            ),
            None => Task::none(),
        };
        (overlay, events)
    };

    application(boot, NAMESPACE, update, view)
        .style(|_, _| iced::theme::Style {
            background_color: Color::TRANSPARENT,
            text_color: Color::WHITE,
        })
        .subscription(subscription)
        .settings(Settings {
            layer_settings: LayerShellSettings {
                layer: Layer::Overlay,
                size: Some((WIDTH, HEIGHT)),
                anchor: anchor_for(position),
                margin: (MARGIN, MARGIN, MARGIN, MARGIN),
                keyboard_interactivity: KeyboardInteractivity::None,
                exclusive_zone: 0,
                events_transparent: true,
                ..Default::default()
            },
            ..Default::default()
        })
        .run()
}

fn update(state: &mut Overlay, message: Message) -> Task<Message> {
    match message {
        Message::Event(event) => {
            state.log.push(&event, Instant::now());
        }
        Message::Tick => {
            state.log.expire(Instant::now());
        }
        _ => {}
    }
    Task::none()
}

/// No timer while nothing is on screen; a 1 s expiry check while lines are visible.
fn subscription(state: &Overlay) -> Subscription<Message> {
    if state.log.is_empty() {
        Subscription::none()
    } else {
        iced::time::every(Duration::from_secs(1)).map(|_| Message::Tick)
    }
}

fn view(state: &Overlay) -> Element<'_, Message> {
    chat_view(&state.log, state.position)
}

/// Generic over the renderer: the X11 overlay draws it with the software one.
fn chat_view<'a, R>(log: &'a ChatLog, position: OverlayPosition) -> Element<'a, Message, Theme, R>
where
    R: iced::advanced::text::Renderer<Font = Font> + 'a,
{
    let on_right = matches!(
        position,
        OverlayPosition::TopRight | OverlayPosition::BottomRight
    );
    let lines = column(log.lines().map(line_view))
        .spacing(6)
        .width(Length::Fill)
        .align_x(if on_right { Alignment::End } else { Alignment::Start });

    // A bottom-anchored scrollable (no scrollbar, and the surface takes no
    // input) lets every line keep its full height: when they overflow, the
    // oldest are cut off at the top and the newest stays visible. A bare
    // column in the fixed-height box would squeeze the newest lines to zero.
    let lines = scrollable(lines)
        .direction(Direction::Vertical(Scrollbar::hidden()))
        .anchor_bottom();

    container(lines)
        .width(Length::Fill)
        .height(Length::Fill)
        .align_y(alignment::Vertical::Bottom)
        .clip(true)
        .into()
}

fn line_view<'a, R>(line: &'a OverlayLine) -> Element<'a, Message, Theme, R>
where
    R: iced::advanced::text::Renderer<Font = Font> + 'a,
{
    let mut spans: Vec<Span<'_, (), Font>> = Vec::new();
    if let Some(user) = &line.user {
        spans.push(span(user.as_str()).color(name_color(user)));
        spans.push(span(": "));
    }
    spans.push(span(line.text.as_str()));

    let (text_color, background) = if line.ping {
        (Color::BLACK, PING_BACKGROUND)
    } else {
        (Color::WHITE, LINE_BACKGROUND)
    };
    container(rich_text(spans).size(TEXT_SIZE))
        .padding([4, 10])
        .style(move |_| container::Style {
            text_color: Some(text_color),
            background: Some(background.into()),
            border: Border::default().rounded(6),
            ..Default::default()
        })
        .into()
}

fn anchor_for(position: OverlayPosition) -> Anchor {
    match position {
        OverlayPosition::TopLeft => Anchor::Top | Anchor::Left,
        OverlayPosition::TopRight => Anchor::Top | Anchor::Right,
        OverlayPosition::BottomLeft => Anchor::Bottom | Anchor::Left,
        OverlayPosition::BottomRight => Anchor::Bottom | Anchor::Right,
    }
}

/// The same name always gets the same color.
fn name_color(name: &str) -> Color {
    let hash = name
        .bytes()
        .fold(0u32, |h, b| h.wrapping_mul(31).wrapping_add(u32::from(b)));
    NAME_COLORS[hash as usize % NAME_COLORS.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Draws the real view over an opaque green so drawn pixels stand out.
    fn render(log: &ChatLog) -> tiny_skia::Pixmap {
        let mut painter = Painter::new(OverlayPosition::TopRight);
        painter.paint_over(log, Color::from_rgb(0.35, 0.55, 0.40));
        painter.pixmap
    }

    /// iced's software renderer writes BGRA into the pixmap, so the red and
    /// blue channels are compared in both orders.
    fn has_color_in_rows(pixmap: &tiny_skia::Pixmap, color: Color, rows: std::ops::Range<u32>) -> bool {
        let rgb = [color.r, color.g, color.b].map(|c| (c * 255.0).round() as i32);
        let bgr = [rgb[2], rgb[1], rgb[0]];
        rows.flat_map(|y| (0..pixmap.width()).map(move |x| (x, y))).any(|(x, y)| {
            let px = pixmap.pixel(x, y).unwrap();
            let got = [px.red(), px.green(), px.blue()].map(i32::from);
            let near = |want: [i32; 3]| got.iter().zip(want).all(|(g, w)| (g - w).abs() <= 16);
            near(rgb) || near(bgr)
        })
    }

    #[test]
    fn newest_line_is_drawn_when_lines_overflow() {
        let mut log = ChatLog::new();
        let t0 = Instant::now();
        // Seven join lines (white text only), each wrapping over several rows.
        for i in 0..7 {
            log.push(&AppEvent::UserJoined(format!("viewer{i} {}", "very long name ".repeat(12))), t0);
        }
        log.push(&AppEvent::ChatMessage { user: "amy".into(), text: "newest".into() }, t0);

        let pixmap = render(&log);
        assert!(
            has_color_in_rows(&pixmap, name_color("amy"), HEIGHT - 60..HEIGHT),
            "the newest line's username is not drawn at the bottom of the box"
        );
    }

    #[test]
    fn only_pings_are_highlighted() {
        let mut log = ChatLog::new();
        log.push(&AppEvent::ChatMessage { user: "bob".into(), text: "hi".into() }, Instant::now());
        assert!(!has_color_in_rows(&render(&log), PING_BACKGROUND, 0..HEIGHT));
        log.push(&AppEvent::Ping { user: "bob".into(), message: "hi".into() }, Instant::now());
        assert!(has_color_in_rows(&render(&log), PING_BACKGROUND, 0..HEIGHT));
    }

    #[test]
    fn painted_background_is_see_through() {
        let mut log = ChatLog::new();
        let mut painter = Painter::new(OverlayPosition::TopRight);
        log.push(&AppEvent::UserJoined("amy".into()), Instant::now());
        let pixels = painter.paint(&log);
        assert_eq!(pixels.len(), (WIDTH * HEIGHT * 4) as usize);
        assert_eq!(pixels[..4], [0; 4], "the empty top-left corner should be transparent");
        assert!(pixels.chunks(4).any(|p| p[3] > 200), "the text should be opaque");
        assert!(pixels.chunks(4).all(|p| p[..3].iter().all(|c| *c <= p[3])), "not premultiplied");
        // Nothing may be left over from the previous picture.
        assert!(painter.paint(&ChatLog::new()).iter().all(|b| *b == 0));
    }

    #[test]
    fn layer_shell_is_preferred_and_x11_is_the_fallback() {
        assert_eq!(choose_backend(true, true), Ok(Backend::LayerShell));
        assert_eq!(choose_backend(true, false), Ok(Backend::LayerShell));
        assert_eq!(choose_backend(false, true), Ok(Backend::X11));
        assert!(choose_backend(false, false).is_err());
    }

    #[test]
    fn anchor_matches_position() {
        // wlr-layer-shell bits: top=1, bottom=2, left=4, right=8
        assert_eq!(anchor_for(OverlayPosition::TopLeft).bits(), 5);
        assert_eq!(anchor_for(OverlayPosition::TopRight).bits(), 9);
        assert_eq!(anchor_for(OverlayPosition::BottomLeft).bits(), 6);
        assert_eq!(anchor_for(OverlayPosition::BottomRight).bits(), 10);
    }

    #[test]
    fn name_color_is_stable_and_from_palette() {
        assert_eq!(name_color("dylan35leon"), name_color("dylan35leon"));
        assert!(NAME_COLORS.contains(&name_color("amy")));
        let names = ["amy", "bob", "carl", "dana", "erin", "frank", "gina", "hank"];
        let distinct: std::collections::HashSet<String> =
            names.iter().map(|n| format!("{:?}", name_color(n))).collect();
        assert!(distinct.len() > 1, "all names got the same color");
    }
}
