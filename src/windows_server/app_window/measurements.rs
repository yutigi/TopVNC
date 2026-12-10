//! Measures streaming one app window against streaming the display it is on:
//! the same app, host, and link. Run in release mode, one at a time:
//!
//! `cargo test --release --bin topvnc -- --ignored --nocapture NAME`
//!
//! Both wait until nobody used the computer for a while; see
//! [`wait_until_idle`].

use super::super::tests::serve_for_test;
use super::tests::{
    BLUE, PASSWORD, RED, Viewer, WindowThread, idle_time, raise, shield, wait_until_idle,
};
use super::*;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::mpsc;
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, ClientToScreen, DIB_RGB_COLORS, GetDC, ReleaseDC,
    SetDIBitsToDevice,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetClientRect, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetWindowPos,
    WS_OVERLAPPEDWINDOW, WS_POPUP,
};

const FRAME_RATE: u32 = 60;
const MEASURED: Duration = Duration::from_secs(5);
/// Links in Mbit/s; `None` is loopback without a limit.
const LINKS: [Option<f64>; 3] = [None, Some(50.0), Some(20.0)];
const FRAME_BITS: usize = 16;
const BLOCK: usize = 16;

/// When each frame was drawn.
type Drawn = Arc<Mutex<HashMap<u32, Instant>>>;

/// Draws a panning, game-like scene in a window, 60 times per second. Every
/// frame carries its number in black and white blocks.
struct Scene {
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
    drawn: Drawn,
}

impl Scene {
    fn start(key: WindowKey) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let drawn = Drawn::default();
        let thread = thread::spawn({
            let (stop, drawn) = (Arc::clone(&stop), Arc::clone(&drawn));
            move || {
                enable_thread_dpi_awareness();
                let mut area = RECT::default();
                unsafe { GetClientRect(key.hwnd(), &mut area) };
                let (width, height) = (area.right as usize, area.bottom as usize);
                let texture = texture(width, height);
                let mut pixels = vec![0u32; width * height];
                let start = Instant::now();
                for frame in 1u32.. {
                    if stop.load(Ordering::Acquire) {
                        return;
                    }
                    let due = start + Duration::from_secs(1) * frame / FRAME_RATE;
                    thread::sleep(due.saturating_duration_since(Instant::now()));
                    render(&texture, frame, &mut pixels, (width, height));
                    let info = BITMAPINFO {
                        bmiHeader: BITMAPINFOHEADER {
                            biSize: size_of::<BITMAPINFOHEADER>() as u32,
                            biWidth: width as i32,
                            // The first row is the top one.
                            biHeight: -(height as i32),
                            biPlanes: 1,
                            biBitCount: 32,
                            biCompression: BI_RGB,
                            ..Default::default()
                        },
                        ..Default::default()
                    };
                    let (w, h) = (width as u32, height as u32);
                    unsafe {
                        let context = GetDC(key.hwnd());
                        SetDIBitsToDevice(
                            context,
                            0,
                            0,
                            w,
                            h,
                            0,
                            0,
                            0,
                            h,
                            pixels.as_ptr().cast(),
                            &info,
                            DIB_RGB_COLORS,
                        );
                        ReleaseDC(key.hwnd(), context);
                    }
                    drawn.lock().unwrap().insert(frame & 0xffff, Instant::now());
                }
            }
        });
        Self {
            stop,
            thread: Some(thread),
            drawn,
        }
    }
}

impl Drop for Scene {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.thread.take().unwrap().join();
    }
}

/// Hills under a sky with fine grain, twice as wide as the window.
fn texture(width: usize, height: usize) -> Vec<u32> {
    let mut seed = 0x9e37_79b9u32;
    let mut texture = Vec::with_capacity(2 * width * height);
    for y in 0..height {
        for x in 0..2 * width {
            let (x, y) = (x as f32, y as f32);
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            let grain = (seed % 13) as f32 - 6.0;
            let horizon = height as f32 * (0.45 + 0.08 * (x * 0.004).sin());
            let color = if y < horizon {
                let cloud = 18.0 * ((x * 0.011).sin() * (y * 0.03).cos());
                [110.0 + cloud, 160.0 + cloud, 220.0]
            } else {
                let rows = 25.0 * ((x * 0.05 + y * 0.21).sin() * (y * 0.07).cos());
                [90.0 + rows, 130.0 + rows, 60.0 + rows * 0.5]
            };
            texture.push(color.into_iter().fold(0, |pixel, value: f32| {
                pixel << 8 | (value + grain).clamp(0.0, 255.0) as u32
            }));
        }
    }
    texture
}

fn render(texture: &[u32], frame: u32, pixels: &mut [u32], (width, height): (usize, usize)) {
    let offset = (frame as usize * 7) % width;
    for y in 0..height {
        let source = y * 2 * width + offset;
        pixels[y * width..(y + 1) * width].copy_from_slice(&texture[source..source + width]);
    }
    for bit in 0..FRAME_BITS {
        let color = if frame >> bit & 1 != 0 {
            0x00ff_ffff
        } else {
            0
        };
        for row in 0..BLOCK {
            let start = (bit / 4 * BLOCK + row) * width + bit % 4 * BLOCK;
            pixels[start..start + BLOCK].fill(color);
        }
    }
}

/// The frame number in a picture that shows the scene at `origin`.
fn frame_number(picture: &Framebuffer, origin: (usize, usize)) -> Option<u32> {
    let mut frame = 0;
    for bit in 0..FRAME_BITS {
        let x = origin.0 + bit % 4 * BLOCK + BLOCK / 2;
        let y = origin.1 + bit / 4 * BLOCK + BLOCK / 2;
        if x >= picture.width() || y >= picture.height() {
            return None;
        }
        let green = picture.pixels()[y * picture.width() + x] >> 8 & 0xff;
        frame |= u32::from(green >= 128) << bit;
    }
    Some(frame)
}

/// Forward one viewer to `host`, sending it at most `mbps` million bits per
/// second.
fn link(host: SocketAddr, mbps: Option<f64>) -> SocketAddr {
    let Some(mbps) = mbps else {
        return host;
    };
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    thread::spawn(move || {
        let (viewer, _) = listener.accept().unwrap();
        let host = TcpStream::connect(host).unwrap();
        viewer.set_nodelay(true).unwrap();
        host.set_nodelay(true).unwrap();
        let (requests, upstream) = (viewer.try_clone().unwrap(), host.try_clone().unwrap());
        thread::spawn(move || forward(requests, upstream, None));
        forward(host, viewer, Some(mbps * 1e6));
    });
    address
}

fn forward(mut from: TcpStream, mut to: TcpStream, bits_per_second: Option<f64>) {
    let (sender, receiver) = mpsc::channel::<Vec<u8>>();
    thread::spawn(move || {
        let mut buffer = vec![0; 16 * 1024];
        while let Ok(count @ 1..) = from.read(&mut buffer) {
            if sender.send(buffer[..count].to_vec()).is_err() {
                return;
            }
        }
    });
    let mut busy_until = Instant::now();
    for chunk in receiver {
        if let Some(rate) = bits_per_second {
            let now = Instant::now();
            // A gap longer than sleep overshoot means the link went idle.
            if now > busy_until + Duration::from_millis(2) {
                busy_until = now;
            }
            busy_until += Duration::from_secs_f64(chunk.len() as f64 * 8.0 / rate);
            thread::sleep(busy_until.saturating_duration_since(now));
        }
        if to.write_all(&chunk).is_err() {
            break;
        }
    }
    let _ = to.shutdown(Shutdown::Write);
}

fn milliseconds(mut times: Vec<Duration>) -> (f64, f64) {
    if times.is_empty() {
        return (f64::NAN, f64::NAN);
    }
    times.sort();
    let at = |part: usize| times[(times.len() - 1) * part / 100].as_secs_f64() * 1e3;
    (at(50), at(95))
}

fn describe(link: Option<f64>) -> String {
    link.map_or("loopback".into(), |mbps| format!("{mbps} Mbit/s"))
}

/// Read pushed updates for [`MEASURED`] and print what arrived.
fn measure(viewer: &mut Viewer, drawn: &Drawn, origin: (usize, usize), label: &str) {
    // Let the stream settle at the link's speed first.
    let settled = Instant::now() + Duration::from_secs(1);
    viewer.until("no scene", |_| Instant::now() >= settled);
    let stats = viewer.session.stats();
    let before = stats.snapshot().bytes;
    let start = Instant::now();
    let mut last = None;
    let mut latencies = Vec::new();
    while start.elapsed() < MEASURED {
        assert!(
            idle_time() > Duration::from_secs(5),
            "someone uses this computer again; stopped"
        );
        viewer.read();
        let frame = frame_number(&viewer.framebuffer, origin);
        if frame != last
            && let Some(frame) = frame
            && let Some(drawn) = drawn.lock().unwrap().get(&frame)
        {
            last = Some(frame);
            latencies.push(drawn.elapsed());
        }
    }
    let seconds = start.elapsed().as_secs_f64();
    let frames = latencies.len();
    let (median, p95) = milliseconds(latencies);
    println!(
        "| {label} | {:.1} | {:.1} | {median:.1} | {p95:.1} |",
        (stats.snapshot().bytes - before) as f64 * 8.0 / seconds / 1e6,
        frames as f64 / seconds,
    );
}

/// Shows an animated window in front of the desktop for about a minute.
/// Sends no input and does not change the focus.
#[test]
#[ignore = "shows a window in front of the live Windows desktop"]
fn one_window_is_measured_against_its_display() {
    enable_thread_dpi_awareness();
    wait_until_idle(120);
    LEAVE_FOCUS.store(true, Ordering::Release);
    let windows = WindowThread::start();
    serve_for_test(Some(PASSWORD), |address, width, height| {
        println!("display {width}x{height}, scene at {FRAME_RATE} fps, Tight JPEG quality 6");
        println!("| App | Link | Served | Mbit/s | fps | median ms | p95 ms |");
        println!("| --- | --- | --- | --- | --- | --- | --- |");
        let display = (i32::from(width), i32::from(height));
        for (title, style, area) in [
            ("1280x720", WS_OVERLAPPEDWINDOW, (200, 150, 1280, 720)),
            ("fills the display", WS_POPUP, (0, 0, display.0, display.1)),
        ] {
            let key = windows.window("TopVNC test: scene", 0, (style, 0), None, area);
            windows.run(move || unsafe {
                let flags = SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE;
                SetWindowPos(key.hwnd(), HWND_TOPMOST, 0, 0, 0, 0, flags);
            });
            let scene = Scene::start(key);
            let mut client = POINT::default();
            unsafe { ClientToScreen(key.hwnd(), &mut client) };
            let frame = key.live_area().unwrap();
            for mbps in LINKS {
                let encoding = topvnc::Encoding::Tight { quality: 6 };
                let size = (width, height);
                let mut viewer = Viewer::connect_with(link(address, mbps), encoding, size, true);
                let label = |served| format!("{title} | {} | {served}", describe(mbps));
                let origin = (client.x as usize, client.y as usize);
                measure(&mut viewer, &scene.drawn, origin, &label("display"));
                let id = viewer.find("TopVNC test: scene").id;
                viewer.choose(id, key);
                let origin = (
                    (client.x - frame.left) as usize,
                    (client.y - frame.top) as usize,
                );
                measure(&mut viewer, &scene.drawn, origin, &label("window"));
                viewer.writer.request_serve_display(1).unwrap();
                viewer.until("no display", |viewer| {
                    viewer.writer.serve_window().is_none() && viewer.size() == display
                });
                viewer.writer.shutdown().unwrap();
            }
            drop(scene);
            windows.close(key);
        }
    });
    LEAVE_FOCUS.store(false, Ordering::Release);
}

/// Measures the time from a key press in the viewer until the viewer has the
/// app's answer, a window of another color. Covers the desktop, takes the
/// focus, and presses keys for about a minute.
#[test]
#[ignore = "takes the keyboard focus of the live Windows desktop"]
fn input_latency_is_measured_for_one_window_and_its_display() {
    const PRESSES: usize = 100;
    enable_thread_dpi_awareness();
    wait_until_idle(300);
    let user_window = unsafe { GetForegroundWindow() } as isize;
    let windows = WindowThread::start();
    let shield = shield(&windows);
    let style = (WS_OVERLAPPEDWINDOW, 0);
    let area = (200, 150, 1280, 720);
    // This title makes the window change its color on every character.
    let key = windows.window("TopVNC test: answers", RED, style, None, area);
    raise(&windows, key);
    serve_for_test(Some(PASSWORD), |address, width, height| {
        println!("| Link | Served | median ms | p95 ms |\n| --- | --- | --- | --- |");
        for mbps in LINKS {
            let encoding = topvnc::Encoding::Tight { quality: 6 };
            let size = (width, height);
            let mut viewer = Viewer::connect_with(link(address, mbps), encoding, size, true);
            let frame = key.live_area().unwrap();
            let middle = (area.2 / 2, area.3 / 2);
            for served in ["display", "window"] {
                let mut at = (frame.left + middle.0, frame.top + middle.1);
                if served == "window" {
                    let id = viewer.find("TopVNC test: answers").id;
                    viewer.choose(id, key);
                    at = middle;
                }
                // JPEG does not keep colors exactly.
                let blue = |viewer: &Viewer| {
                    let index = at.1 as usize * viewer.framebuffer.width() + at.0 as usize;
                    let pixel = viewer.framebuffer.pixels()[index];
                    (pixel & 0xff) > (pixel >> 16 & 0xff)
                };
                let expected = super::tests::color(key) == BLUE;
                viewer.until("no picture", |viewer| blue(viewer) == expected);
                let mut latencies = Vec::new();
                for _ in 0..PRESSES {
                    assert!(
                        key.is_in_front(),
                        "another window came to the front; stopped"
                    );
                    let before = blue(&viewer);
                    let start = Instant::now();
                    viewer.writer.key(u32::from(b'a'), true).unwrap();
                    viewer.until("no answer", |viewer| blue(viewer) != before);
                    latencies.push(start.elapsed());
                    viewer.writer.key(u32::from(b'a'), false).unwrap();
                    // Not in step with the display's refresh.
                    thread::sleep(Duration::from_millis(30 + latencies.len() as u64 % 17));
                }
                let (median, p95) = milliseconds(latencies);
                println!("| {} | {served} | {median:.1} | {p95:.1} |", describe(mbps));
            }
            viewer.writer.request_serve_display(1).unwrap();
            viewer.until("no display", |viewer| {
                viewer.writer.serve_window().is_none()
            });
            viewer.writer.shutdown().unwrap();
        }
    });
    windows.close(key);
    windows.close(shield);
    unsafe { SetForegroundWindow(user_window as HWND) };
}
