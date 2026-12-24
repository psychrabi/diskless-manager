//! The client's screen as a VNC server for the boot server's browser relay.
//!
//! It accepts one address, the boot server's, and a password made up for this
//! run. It runs as a process of its own, so a graphics driver that crashes
//! while the screen is read does not take the rest of Diskless Client with it.

mod capture;
mod gl;
mod input;
mod rfb;

use anyhow::{Context, Result};
use capture::{Capture, Frame};
use rfb::{Pixels, Request, Rfb};
use std::net::{IpAddr, Ipv4Addr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

pub use capture::cards;

const FRAME_INTERVAL: Duration = Duration::from_millis(66);
const RETRY: Duration = Duration::from_secs(2);
const MAX_VIEWERS: usize = 8;

/// The latest picture, shared by every viewer so the screen is read once.
#[derive(Default)]
struct Screen {
    frame: Mutex<Option<Arc<Frame>>>,
    /// Signalled for a new picture, a viewer's request and a new viewer.
    changed: Condvar,
    viewers: AtomicUsize,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Screen {
    fn publish(&self, frame: Frame) {
        let mut current = lock(&self.frame);
        if current.as_deref() != Some(&frame) {
            *current = Some(Arc::new(frame));
            self.changed.notify_all();
        }
    }

    fn capture_forever(&self) {
        let mut capture = None;
        let mut reported = String::new();
        loop {
            if self.viewers.load(SeqCst) == 0 {
                // Let go of the graphics driver while nobody is looking.
                capture = None;
                let guard = lock(&self.frame);
                drop(self.changed.wait_timeout(guard, Duration::from_secs(1)));
                continue;
            }
            let started = Instant::now();
            let frame = match &mut capture {
                Some(open) => Capture::frame(open),
                None => Capture::open().and_then(|open| capture.insert(open).frame()),
            };
            match frame {
                Ok(frame) => {
                    reported.clear();
                    self.publish(frame);
                    thread::sleep(FRAME_INTERVAL.saturating_sub(started.elapsed()));
                }
                Err(error) => {
                    capture = None;
                    let message = format!("{error:#}");
                    if message != reported {
                        eprintln!("cannot read the screen: {message}");
                        reported = message;
                    }
                    // Input still works and can wake a sleeping screen, so show
                    // the viewer an empty picture of the last known size.
                    let size = lock(&self.frame)
                        .as_ref()
                        .map_or((1024, 768), |frame| (frame.width, frame.height));
                    self.publish(Frame::blank(size.0, size.1));
                    thread::sleep(RETRY);
                }
            }
        }
    }

    /// Wait for a first picture.
    fn first_frame(&self) -> Arc<Frame> {
        let mut guard = lock(&self.frame);
        loop {
            if let Some(frame) = guard.as_ref() {
                return frame.clone();
            }
            guard = self
                .changed
                .wait(guard)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

/// Counts a viewer for as long as it is connected.
struct Viewer<'a>(&'a Screen);

impl<'a> Viewer<'a> {
    fn new(screen: &'a Screen) -> Option<Self> {
        let count = screen.viewers.fetch_add(1, SeqCst);
        let viewer = Self(screen);
        screen.changed.notify_all();
        (count < MAX_VIEWERS).then_some(viewer)
    }
}

impl Drop for Viewer<'_> {
    fn drop(&mut self) {
        self.0.viewers.fetch_sub(1, SeqCst);
    }
}

/// Serve the screen until the process ends. Prints `ready` once connections are
/// accepted, which the parent process waits for.
pub fn serve(allowed: Ipv4Addr, port: u16, password: [u8; 8]) -> Result<()> {
    let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, port))
        .with_context(|| format!("port {port} is already in use"))?;
    let screen = Arc::new(Screen::default());
    let capturing = screen.clone();
    thread::spawn(move || capturing.capture_forever());
    println!("ready");
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        if !stream
            .peer_addr()
            .is_ok_and(|peer| peer.ip() == IpAddr::V4(allowed))
        {
            continue;
        }
        let screen = screen.clone();
        thread::spawn(move || {
            if let Err(error) = view(&screen, stream, &password) {
                eprintln!("viewer disconnected: {error:#}");
            }
        });
    }
    Ok(())
}

/// What the viewer asked for, written by its reading half.
#[derive(Default)]
struct Wanted {
    /// A picture is wanted; `true` asks for everything, not only changes.
    update: Option<bool>,
    pixels: Pixels,
}

fn view(screen: &Screen, stream: TcpStream, password: &[u8; 8]) -> Result<()> {
    // A viewer that stops reading must not hold its thread for ever.
    stream.set_write_timeout(Some(Duration::from_secs(30)))?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_nodelay(true)?;
    let mut rfb = Rfb::new(stream.try_clone()?);
    rfb.authenticate(password)?;
    let Some(_viewer) = Viewer::new(screen) else {
        anyhow::bail!("too many viewers");
    };
    let first = screen.first_frame();
    rfb.start((first.width, first.height))?;
    stream.set_read_timeout(None)?;

    let wanted = Mutex::new(Wanted::default());
    let open = AtomicBool::new(true);
    thread::scope(|scope| {
        let sender = scope.spawn(|| {
            let result = send_updates(screen, &stream, &wanted, &open, &first);
            // Ends the blocking read of the receiving half.
            let _ = stream.shutdown(std::net::Shutdown::Both);
            result
        });
        let received = receive(screen, &mut rfb, &wanted);
        open.store(false, SeqCst);
        screen.changed.notify_all();
        let _ = stream.shutdown(std::net::Shutdown::Both);
        let sent = sender
            .join()
            .unwrap_or_else(|_| Err(anyhow::anyhow!("sending the screen failed")));
        received.and(sent)
    })
}

fn receive(screen: &Screen, rfb: &mut Rfb<TcpStream>, wanted: &Mutex<Wanted>) -> Result<()> {
    // Created on first use: a preview never sends input.
    let mut input = None;
    while let Some(request) = rfb.request()? {
        match request {
            Request::Pixels(change) => change.apply(&mut lock(wanted).pixels),
            Request::Update { incremental } => {
                let mut wanted = lock(wanted);
                wanted.update = Some(!incremental || wanted.update == Some(true));
                drop(wanted);
                screen.changed.notify_all();
            }
            Request::Key {
                scan_code,
                keysym,
                down,
            } => {
                let input = with_input(&mut input)?;
                match input::key_for_scan_code(scan_code) {
                    Some(code) => input.key(code, down)?,
                    None => input.character(keysym, down)?,
                }
            }
            Request::Pointer { position, buttons } => {
                let size = lock(&screen.frame)
                    .as_ref()
                    .map_or((1, 1), |frame| (frame.width, frame.height));
                with_input(&mut input)?.point(position, size, buttons)?;
            }
        }
    }
    Ok(())
}

fn with_input(input: &mut Option<input::Input>) -> Result<&mut input::Input> {
    if input.is_none() {
        let created = input::Input::new()?;
        // The desktop needs a moment to notice a new keyboard and mouse.
        thread::sleep(Duration::from_millis(300));
        *input = Some(created);
    }
    input.as_mut().context("no virtual input device")
}

fn send_updates(
    screen: &Screen,
    stream: &TcpStream,
    wanted: &Mutex<Wanted>,
    open: &AtomicBool,
    first: &Arc<Frame>,
) -> Result<()> {
    let mut output = std::io::BufWriter::with_capacity(256 * 1024, stream);
    let mut size = (first.width, first.height);
    let mut sent: Option<Arc<Frame>> = None;
    while open.load(SeqCst) {
        let (update, pixels) = {
            let wanted = lock(wanted);
            (wanted.update, wanted.pixels.clone())
        };
        let frame = screen.first_frame();
        let known = sent.as_ref().filter(|_| update != Some(true));
        let unchanged = known.is_some_and(|known| Arc::ptr_eq(known, &frame));
        if update.is_none() || unchanged {
            // The timeout covers a signal sent just before waiting.
            let guard = lock(&screen.frame);
            drop(
                screen
                    .changed
                    .wait_timeout(guard, Duration::from_millis(50)),
            );
            continue;
        }
        lock(wanted).update = None;
        rfb::send_frame(
            &mut output,
            &pixels,
            &mut size,
            known.map(Arc::as_ref),
            &frame,
        )?;
        sent = Some(frame);
    }
    Ok(())
}
