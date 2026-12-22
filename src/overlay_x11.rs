//! The chat overlay for desktops without layer-shell, such as GNOME: a
//! see-through X11 window (through XWayland on Wayland sessions).
//!
//! It is override-redirect, so the window manager doesn't frame, focus or
//! restack it, and its input shape is empty, so clicks land on whatever is
//! underneath. It is drawn on the CPU, only when the lines change, and is
//! unmapped while there is nothing to show.

use std::error::Error;
use std::time::{Duration, Instant};

use tokio::sync::broadcast::{error::RecvError, Receiver};
use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::shape::{self, ConnectionExt as _};
use x11rb::protocol::xproto::*;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use crate::overlay::{Painter, HEIGHT, MARGIN, NAMESPACE, WIDTH};
use crate::overlay_model::{ChatLog, OverlayPosition};
use crate::state::AppEvent;

/// How often lines are checked for expiry while any are visible.
const TICK: Duration = Duration::from_secs(1);
/// Rows sent per request, to stay under X11's 256 KiB basic request limit.
const ROWS_PER_REQUEST: usize = 64;

/// Runs until the event sender is gone or the X server connection fails.
pub fn run(mut events: Receiver<AppEvent>, position: OverlayPosition) -> Result<(), Box<dyn Error>> {
    let rt = tokio::runtime::Builder::new_current_thread().enable_time().build()?;
    let window = OverlayWindow::open()?;
    let mut painter = Painter::new(position);
    let mut log = ChatLog::new();

    loop {
        // No timer while nothing is on screen.
        let received = rt.block_on(async {
            if log.is_empty() {
                Some(events.recv().await)
            } else {
                tokio::time::timeout(TICK, events.recv()).await.ok()
            }
        });

        let now = Instant::now();
        let added = match received {
            Some(Ok(event)) => log.push(&event, now),
            Some(Err(RecvError::Closed)) => return Ok(()),
            Some(Err(RecvError::Lagged(_))) | None => false,
        };
        let expired = log.expire(now);
        window.check_alive()?;
        if !(added || expired) {
            continue;
        }
        if log.is_empty() {
            window.hide()?;
        } else {
            window.show(painter.paint(&log), position)?;
        }
    }
}

struct OverlayWindow {
    conn: RustConnection,
    root: Window,
    window: Window,
    gc: Gcontext,
}

impl OverlayWindow {
    fn open() -> Result<Self, Box<dyn Error>> {
        let (conn, screen_index) = x11rb::connect(None)?;
        let screen = &conn.setup().roots[screen_index];
        let root = screen.root;
        let visual = screen
            .allowed_depths
            .iter()
            .filter(|depth| depth.depth == 32)
            .flat_map(|depth| &depth.visuals)
            .find(|visual| visual.class == VisualClass::TRUE_COLOR)
            .ok_or("the X server has no transparent windows")?
            .visual_id;
        if conn.extension_information(shape::X11_EXTENSION_NAME)?.is_none() {
            // Without it the window would swallow clicks meant for the game.
            return Err("the X server can't make windows click-through".into());
        }

        let colormap = conn.generate_id()?;
        conn.create_colormap(ColormapAlloc::NONE, colormap, root, visual)?.check()?;
        let window = conn.generate_id()?;
        conn.create_window(
            32,
            window,
            root,
            0,
            0,
            WIDTH as u16,
            HEIGHT as u16,
            0,
            WindowClass::INPUT_OUTPUT,
            visual,
            &CreateWindowAux::new()
                .override_redirect(1)
                .background_pixel(0)
                .border_pixel(0)
                .colormap(colormap),
        )?
        .check()?;
        conn.shape_rectangles(
            shape::SO::SET,
            shape::SK::INPUT,
            ClipOrdering::UNSORTED,
            window,
            0,
            0,
            &[],
        )?
        .check()?;
        conn.change_property8(
            PropMode::REPLACE,
            window,
            AtomEnum::WM_NAME,
            AtomEnum::STRING,
            NAMESPACE.as_bytes(),
        )?;
        let gc = conn.generate_id()?;
        conn.create_gc(gc, window, &CreateGCAux::new())?.check()?;
        Ok(Self { conn, root, window, gc })
    }

    /// Puts the picture on screen, above every other X11 window.
    fn show(&self, bgra: &[u8], position: OverlayPosition) -> Result<(), Box<dyn Error>> {
        // Looked up each time: the game or the user may change the resolution.
        let (x, y) = corner(position, self.monitor()?);
        self.conn.configure_window(
            self.window,
            &ConfigureWindowAux::new().x(x).y(y).stack_mode(StackMode::ABOVE),
        )?;
        self.conn.map_window(self.window)?;
        let row_bytes = WIDTH as usize * 4;
        for (i, rows) in bgra.chunks(row_bytes * ROWS_PER_REQUEST).enumerate() {
            self.conn.put_image(
                ImageFormat::Z_PIXMAP,
                self.window,
                self.gc,
                WIDTH as u16,
                (rows.len() / row_bytes) as u16,
                0,
                (i * ROWS_PER_REQUEST) as i16,
                0,
                32,
                rows,
            )?;
        }
        self.conn.sync()?;
        Ok(())
    }

    fn hide(&self) -> Result<(), Box<dyn Error>> {
        self.conn.unmap_window(self.window)?;
        self.conn.sync()?;
        Ok(())
    }

    /// Reports X errors and lost connections, which arrive as events.
    fn check_alive(&self) -> Result<(), Box<dyn Error>> {
        while let Some(event) = self.conn.poll_for_event()? {
            if let x11rb::protocol::Event::Error(e) = event {
                return Err(format!("X11 error: {:?}", e.error_kind).into());
            }
        }
        Ok(())
    }

    /// The primary monitor, or the first one, or the whole screen.
    fn monitor(&self) -> Result<Rect, Box<dyn Error>> {
        if let Ok(reply) = self.conn.randr_get_monitors(self.root, true)?.reply() {
            let monitors = reply.monitors;
            if let Some(m) = monitors.iter().find(|m| m.primary).or(monitors.first()) {
                return Ok(Rect {
                    x: m.x.into(),
                    y: m.y.into(),
                    width: m.width.into(),
                    height: m.height.into(),
                });
            }
        }
        let g = self.conn.get_geometry(self.root)?.reply()?;
        Ok(Rect { x: 0, y: 0, width: g.width.into(), height: g.height.into() })
    }
}

#[derive(Debug, Clone, Copy)]
struct Rect {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

/// Where the window's top-left goes to sit in the given corner of the monitor.
fn corner(position: OverlayPosition, monitor: Rect) -> (i32, i32) {
    use OverlayPosition::*;
    let left = monitor.x + MARGIN;
    let right = monitor.x + monitor.width - WIDTH as i32 - MARGIN;
    let top = monitor.y + MARGIN;
    let bottom = monitor.y + monitor.height - HEIGHT as i32 - MARGIN;
    match position {
        TopLeft => (left, top),
        TopRight => (right, top),
        BottomLeft => (left, bottom),
        BottomRight => (right, bottom),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sits_in_the_chosen_corner_of_the_monitor() {
        // A second monitor, to the right of a 1920-wide one.
        let m = Rect { x: 1920, y: 100, width: 1920, height: 1080 };
        assert_eq!(corner(OverlayPosition::TopLeft, m), (1940, 120));
        assert_eq!(corner(OverlayPosition::TopRight, m), (3400, 120));
        assert_eq!(corner(OverlayPosition::BottomLeft, m), (1940, 840));
        assert_eq!(corner(OverlayPosition::BottomRight, m), (3400, 840));
    }
}
