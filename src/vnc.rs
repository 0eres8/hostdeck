//! Built-in VNC (RFB) client. Each session runs on its own thread and shares the remote
//! screen, connection status and clipboard text with the UI, exactly like the RDP client.

use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui;
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use vnc::{PixelFormat, Rect, VncConnector, VncEncoding, VncError, VncEvent, X11Event};

use crate::screen::{log, publish, Shared};
pub use crate::screen::{End, Phase};

/// How often the client asks the server for the part of the screen that changed.
const REFRESH_INTERVAL: Duration = Duration::from_millis(33);
/// Ask again even when nothing arrived, so a lost request cannot freeze the screen.
const REFRESH_TIMEOUT: Duration = Duration::from_millis(500);

/// Everything needed to open one connection.
pub struct Params {
    pub host: String,
    pub port: u16,
    pub password: String,
    /// Let other viewers stay connected.
    pub shared: bool,
    pub view_only: bool,
    pub clipboard: bool,
}

/// Requests from the UI to the session thread.
pub enum Input {
    Events(Vec<X11Event>),
    /// Text on the local clipboard, offered to the remote screen.
    LocalClipboard(String),
    /// Ask for the whole screen again, for example after a redraw glitch.
    FullRefresh,
    Disconnect,
}

pub struct VncSession {
    tx: mpsc::UnboundedSender<Input>,
    shared: Arc<Mutex<Shared>>,
}

impl VncSession {
    pub fn spawn(params: Params, ctx: egui::Context) -> std::io::Result<Self> {
        let (tx, rx) = mpsc::unbounded_channel();
        let shared = Arc::new(Mutex::new(Shared::default()));
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        let thread_shared = shared.clone();
        thread::Builder::new().name("vnc".into()).spawn(move || {
            let end = runtime.block_on(run(&params, rx, &thread_shared, &ctx));
            let mut s = thread_shared.lock().unwrap();
            if let Some(detail) = &end.detail {
                s.log(format!("{}: {detail}", end.headline));
            }
            s.phase = Phase::Ended(end);
            drop(s);
            ctx.request_repaint();
        })?;
        Ok(Self { tx, shared })
    }

    pub fn send(&self, input: Input) {
        let _ = self.tx.send(input);
    }

    pub fn shared(&self) -> MutexGuard<'_, Shared> {
        self.shared.lock().unwrap()
    }

    pub fn is_running(&self) -> bool {
        !matches!(self.shared().phase, Phase::Ended(_))
    }
}

impl Drop for VncSession {
    fn drop(&mut self) {
        self.send(Input::Disconnect);
    }
}

/// The remote screen as it is built up from the server's updates.
#[derive(Default)]
struct Canvas {
    width: usize,
    height: usize,
    pixels: Vec<u8>,
    /// Area changed since the last publish, as `[left, top, right, bottom]` inclusive.
    dirty: Option<[usize; 4]>,
}

impl Canvas {
    fn resize(&mut self, width: usize, height: usize) {
        if (self.width, self.height) == (width, height) {
            return;
        }
        self.width = width;
        self.height = height;
        self.pixels = vec![0; width * height * 4];
        self.dirty = (width > 0 && height > 0).then(|| [0, 0, width - 1, height - 1]);
    }

    /// Clip a server rectangle to the screen, as `[left, top, right, bottom]` inclusive.
    fn clip(&self, r: &Rect) -> Option<[usize; 4]> {
        let (x, y) = (usize::from(r.x), usize::from(r.y));
        let (w, h) = (usize::from(r.width), usize::from(r.height));
        if w == 0 || h == 0 || x >= self.width || y >= self.height {
            return None;
        }
        Some([x, y, (x + w - 1).min(self.width - 1), (y + h - 1).min(self.height - 1)])
    }

    fn mark(&mut self, area: [usize; 4]) {
        let grown = crate::screen::union(
            self.dirty.map(|[x0, y0, x1, y1]| [x0, y0, x1 - x0 + 1, y1 - y0 + 1]),
            [area[0], area[1], area[2] - area[0] + 1, area[3] - area[1] + 1],
        );
        self.dirty = Some([grown[0], grown[1], grown[0] + grown[2] - 1, grown[1] + grown[3] - 1]);
    }

    /// Paint raw RGBA pixels sent for `rect`.
    fn draw(&mut self, rect: &Rect, data: &[u8]) -> Result<(), String> {
        let Some(area) = self.clip(rect) else { return Ok(()) };
        let src_w = usize::from(rect.width);
        if data.len() < src_w * usize::from(rect.height) * 4 {
            return Err("The server sent a rectangle with too little data.".into());
        }
        let [x0, y0, x1, y1] = area;
        let cols = x1 - x0 + 1;
        for (row, y) in (y0..=y1).enumerate() {
            let src = (row * src_w) * 4;
            let dst = (y * self.width + x0) * 4;
            self.pixels[dst..dst + cols * 4].copy_from_slice(&data[src..src + cols * 4]);
        }
        self.mark(area);
        Ok(())
    }

    /// Move a part of the screen somewhere else (CopyRect).
    fn copy(&mut self, dst: &Rect, src: &Rect) {
        let (Some(to), Some(_)) = (self.clip(dst), self.clip(src)) else { return };
        let [x0, y0, x1, y1] = to;
        let (cols, rows) = (x1 - x0 + 1, y1 - y0 + 1);
        let (sx, sy) = (usize::from(src.x), usize::from(src.y));
        if sx + cols > self.width || sy + rows > self.height {
            return;
        }
        let mut buffer = vec![0u8; cols * rows * 4];
        for row in 0..rows {
            let from = ((sy + row) * self.width + sx) * 4;
            buffer[row * cols * 4..(row + 1) * cols * 4].copy_from_slice(&self.pixels[from..from + cols * 4]);
        }
        for row in 0..rows {
            let to = ((y0 + row) * self.width + x0) * 4;
            self.pixels[to..to + cols * 4].copy_from_slice(&buffer[row * cols * 4..(row + 1) * cols * 4]);
        }
        self.mark(to);
    }

    fn publish_changes(&mut self, shared: &Mutex<Shared>) -> bool {
        let Some(area) = self.dirty.take() else { return false };
        publish(shared, &self.pixels, self.width, self.height, Some(area));
        true
    }
}

async fn run(
    p: &Params,
    mut rx: mpsc::UnboundedReceiver<Input>,
    shared: &Arc<Mutex<Shared>>,
    ctx: &egui::Context,
) -> End {
    log(shared, format!("Connecting to {}:{}", p.host, p.port));
    let stream = match connect(p, shared).await {
        Ok(s) => s,
        Err(end) => return end,
    };

    let password = p.password.clone();
    let connector = VncConnector::new(stream)
        .set_auth_method(async move { Ok(password) })
        .add_encoding(VncEncoding::Zrle)
        .add_encoding(VncEncoding::CopyRect)
        .add_encoding(VncEncoding::Raw)
        .add_encoding(VncEncoding::DesktopSizePseudo)
        .allow_shared(p.shared)
        .set_pixel_format(PixelFormat::rgba());
    let client = match start(connector, shared).await {
        Ok(c) => c,
        Err(end) => return end,
    };

    {
        let mut s = shared.lock().unwrap();
        s.log(format!("Connected to “{}”", client.server_name()));
        s.phase = Phase::Connected;
    }
    ctx.request_repaint();

    let mut canvas = Canvas::default();
    let mut ticker = tokio::time::interval(REFRESH_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut changed = true;
    let mut last_request = Instant::now();
    if let Err(e) = client.input(X11Event::FullRefresh).await {
        return End::failed(format!("The first screen request failed: {e}"));
    }

    loop {
        tokio::select! {
            biased;
            // Keyboard and mouse first, so typing stays responsive while the screen updates.
            input = rx.recv() => {
                match input {
                    None | Some(Input::Disconnect) => {
                        let _ = client.close().await;
                        return End::normal("Disconnected", None);
                    }
                    // A view-only session watches without touching the remote screen.
                    Some(Input::Events(events)) if !p.view_only => {
                        for event in events {
                            if let Err(e) = client.input(event).await {
                                return ended(&e);
                            }
                        }
                    }
                    Some(Input::Events(_)) => {}
                    Some(Input::LocalClipboard(text)) => {
                        if p.clipboard && !p.view_only && let Err(e) = client.input(X11Event::CopyText(text)).await {
                            return ended(&e);
                        }
                    }
                    Some(Input::FullRefresh) => {
                        if let Err(e) = client.input(X11Event::FullRefresh).await {
                            return ended(&e);
                        }
                        last_request = Instant::now();
                        changed = false;
                    }
                }
            }
            event = client.recv_event() => {
                let event = match event {
                    Ok(e) => e,
                    Err(e) => return ended(&e),
                };
                match apply(event, &mut canvas, shared, p.clipboard) {
                    Ok(dirty) => changed |= dirty,
                    Err(end) => return end,
                }
            }
            _ = ticker.tick() => {
                if canvas.publish_changes(shared) {
                    ctx.request_repaint();
                }
                // One request per screen update, and one now and then in case an update
                // or a request was lost.
                if changed || last_request.elapsed() > REFRESH_TIMEOUT {
                    if let Err(e) = client.input(X11Event::Refresh).await {
                        return ended(&e);
                    }
                    last_request = Instant::now();
                    changed = false;
                }
            }
        }
    }
}

async fn connect(p: &Params, shared: &Arc<Mutex<Shared>>) -> Result<TcpStream, End> {
    let addrs: Vec<_> = match tokio::net::lookup_host((p.host.as_str(), p.port)).await {
        Ok(a) => a.collect(),
        Err(_) => return Err(End::failed("The host name could not be resolved.")),
    };
    match tokio::time::timeout(Duration::from_secs(15), TcpStream::connect(&addrs[..])).await {
        Ok(Ok(s)) => Ok(s),
        Ok(Err(e)) => {
            log(shared, format!("TCP connect: {e}"));
            Err(End::failed("Could not reach the server. Check the host, port and firewall."))
        }
        Err(_) => Err(End::failed("The server did not answer. Check the host, port and firewall.")),
    }
}

/// Run the RFB handshake and authentication, turning its errors into plain language.
async fn start<F>(connector: VncConnector<TcpStream, F>, shared: &Arc<Mutex<Shared>>) -> Result<vnc::VncClient, End>
where
    F: std::future::Future<Output = Result<String, VncError>> + Send + Sync + 'static,
{
    let started = match connector.build() {
        Ok(s) => s,
        Err(e) => return Err(End::failed(e.to_string())),
    };
    match started.try_start().await.and_then(|s| s.finish()) {
        Ok(client) => Ok(client),
        Err(e) => {
            log(shared, format!("Handshake: {e}"));
            Err(End::failed(explain(&e)))
        }
    }
}

/// A human explanation of a failed VNC connection.
fn explain(e: &VncError) -> String {
    match e {
        VncError::WrongPassword => "The server rejected the password.".into(),
        VncError::NoPassword => "This server asks for a password.".into(),
        VncError::ConnectError => "The server closed the connection during the handshake.".into(),
        VncError::WrongPixelFormat => "The server offers a screen format that is not supported.".into(),
        VncError::IoError(io) => format!("The connection to the server failed: {io}"),
        VncError::General(msg) if msg.contains("Security type apart") => {
            "This server uses a security type Hostdeck does not support, such as VeNCrypt or TLS. \
             Turn on standard VNC password authentication on the server, or tunnel the connection \
             over SSH."
                .into()
        }
        // A refused logon arrives as the server's own words, such as x11vnc's
        // "password check failed!"; the exact text stays in the connection log.
        VncError::General(msg) => {
            let lower = msg.to_lowercase();
            if lower.contains("too many") {
                "The server stopped accepting connections after too many wrong passwords. Wait a moment and try again.".into()
            } else if lower.contains("password") || lower.contains("authentic") {
                "The server rejected the password.".into()
            } else {
                msg.clone()
            }
        }
        other => other.to_string(),
    }
}

fn ended(e: &VncError) -> End {
    match e {
        VncError::ClientNotRunning => End::normal("Disconnected", Some("The server closed the connection.")),
        other => End { normal: false, headline: "Connection lost".into(), detail: Some(explain(other)), untrusted_cert: None },
    }
}

/// Apply one server event to the screen. Returns whether the screen changed.
fn apply(event: VncEvent, canvas: &mut Canvas, shared: &Mutex<Shared>, clipboard: bool) -> Result<bool, End> {
    match event {
        VncEvent::SetResolution(screen) => {
            log(shared, format!("Screen {}×{}", screen.width, screen.height));
            canvas.resize(usize::from(screen.width), usize::from(screen.height));
            Ok(true)
        }
        VncEvent::DesktopUpdate(update) => {
            if let Some(layout) = update.layout {
                canvas.resize(usize::from(layout.width), usize::from(layout.height));
            }
            Ok(true)
        }
        VncEvent::RawImage(rect, data) => match canvas.draw(&rect, &data) {
            Ok(()) => Ok(true),
            Err(why) => Err(End::failed(why)),
        },
        VncEvent::Copy(dst, src) => {
            canvas.copy(&dst, &src);
            Ok(true)
        }
        VncEvent::Text(text) => {
            if clipboard {
                shared.lock().unwrap().remote_clipboard = Some(text);
            }
            Ok(false)
        }
        VncEvent::Error(message) => Err(End {
            normal: false,
            headline: "Connection lost".into(),
            detail: Some(message),
            untrusted_cert: None,
        }),
        // Cursor shapes and JPEG rectangles only arrive for encodings this client does not
        // ask for; a bell is not shown.
        _ => Ok(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: u16, y: u16, width: u16, height: u16) -> Rect {
        Rect { x, y, width, height }
    }

    fn red(n: usize) -> Vec<u8> {
        (0..n).flat_map(|_| [255, 0, 0, 0]).collect()
    }

    #[test]
    fn drawing_fills_only_the_rectangle() {
        let mut c = Canvas::default();
        c.resize(4, 3);
        c.draw(&rect(1, 1, 2, 2), &red(4)).unwrap();
        let at = |x: usize, y: usize| c.pixels[(y * 4 + x) * 4];
        assert_eq!((at(1, 1), at(2, 2), at(0, 0), at(3, 1)), (255, 255, 0, 0));
        assert_eq!(c.dirty, Some([0, 0, 3, 2]), "the resize marks the whole screen");
    }

    #[test]
    fn rectangles_outside_the_screen_are_clipped() {
        let mut c = Canvas::default();
        c.resize(4, 3);
        c.dirty = None;
        // Half outside on the right: only the visible columns are written.
        c.draw(&rect(3, 0, 2, 1), &red(2)).unwrap();
        assert_eq!(c.pixels[3 * 4], 255);
        assert_eq!(c.dirty, Some([3, 0, 3, 0]));
        // Fully outside: ignored.
        c.dirty = None;
        c.draw(&rect(9, 9, 2, 2), &red(4)).unwrap();
        assert_eq!(c.dirty, None);
        // Too little data for the rectangle is reported instead of panicking.
        assert!(c.draw(&rect(0, 0, 4, 3), &red(2)).is_err());
    }

    #[test]
    fn copyrect_moves_pixels_and_handles_overlap() {
        let mut c = Canvas::default();
        c.resize(4, 1);
        c.draw(&rect(0, 0, 2, 1), &red(2)).unwrap();
        c.dirty = None;
        // Overlapping move to the right: the source is read before it is overwritten.
        c.copy(&rect(1, 0, 2, 1), &rect(0, 0, 2, 1));
        let at = |x: usize| c.pixels[x * 4];
        assert_eq!((at(0), at(1), at(2), at(3)), (255, 255, 255, 0));
        assert_eq!(c.dirty, Some([1, 0, 2, 0]));
        // A source that runs past the screen is refused rather than wrapping around.
        c.dirty = None;
        c.copy(&rect(0, 0, 2, 1), &rect(3, 0, 2, 1));
        assert_eq!(c.dirty, None);
    }

    #[test]
    fn failures_are_explained_in_plain_words() {
        assert_eq!(explain(&VncError::WrongPassword), "The server rejected the password.");
        // Whatever words the server uses for a refused logon.
        assert_eq!(explain(&VncError::General("password check failed!".into())), "The server rejected the password.");
        assert_eq!(explain(&VncError::General("Authentication failed".into())), "The server rejected the password.");
        assert!(explain(&VncError::General("Too many authentication failures".into())).contains("too many wrong passwords"));
        assert!(explain(&VncError::General("Security type apart from Vnc Auth has not been implemented".into())).contains("VeNCrypt"));
        // Anything else is shown as the server said it.
        assert_eq!(explain(&VncError::General("server is shutting down".into())), "server is shutting down");
    }

    #[test]
    fn changes_are_published_once() {
        let shared = Mutex::new(Shared::default());
        let mut c = Canvas::default();
        c.resize(2, 1);
        assert!(c.publish_changes(&shared));
        assert!(!c.publish_changes(&shared));
        assert_eq!(shared.lock().unwrap().frame.width, 2);
    }

    /// End-to-end against a real VNC server, without the UI:
    /// `HOSTDECK_VNC_TEST=host:port:password cargo test -- --ignored live_vnc`
    #[test]
    #[ignore]
    fn live_vnc() {
        let target = std::env::var("HOSTDECK_VNC_TEST").expect("set HOSTDECK_VNC_TEST=host:port:password");
        let parts: Vec<&str> = target.splitn(3, ':').collect();
        let ctx = egui::Context::default();
        let params = Params {
            host: parts[0].into(),
            port: parts[1].parse().unwrap(),
            password: parts.get(2).copied().unwrap_or("").into(),
            shared: true,
            view_only: false,
            clipboard: true,
        };
        let session = VncSession::spawn(params, ctx).unwrap();
        let start = Instant::now();
        loop {
            {
                let s = session.shared();
                if s.phase == Phase::Connected && s.frame.width > 0 && s.frame.dirty.is_some() {
                    println!("screen {}×{}", s.frame.width, s.frame.height);
                    break;
                }
                assert!(start.elapsed() < Duration::from_secs(20), "{:?} {:?}", s.phase, s.log);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        // Typing and moving the mouse keep the session alive.
        session.send(Input::Events(vec![
            X11Event::KeyEvent((0x61, true).into()),
            X11Event::KeyEvent((0x61, false).into()),
            X11Event::PointerEvent((10, 10, 0).into()),
        ]));
        session.send(Input::FullRefresh);
        std::thread::sleep(Duration::from_secs(2));
        assert_eq!(session.shared().phase, Phase::Connected, "{:?}", session.shared().log);
        session.send(Input::Disconnect);
        let start = Instant::now();
        while session.is_running() {
            assert!(start.elapsed() < Duration::from_secs(10), "the session did not stop");
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(matches!(&session.shared().phase, Phase::Ended(e) if e.normal));
    }
}
