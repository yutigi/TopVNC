//! Capture the real software-rendered F8 panel without a GPU or live desktop.
//! Writes a binary PPM to stdout; convert it to PNG for documentation.
//! `--windows` opens the APPS tab with cards, `--list` as a list,
//! `--served` with one of its windows shown, `--hover` with the pointer over
//! a window, and `--buttons` draws the on-screen buttons of the closed panel.
//! `--audio` draws the question about sound and the microphone badge instead,
//! and with the panel, the sound and microphone turned on.
//! `--size=WIDTHxHEIGHT` lays the APPS tab out for a viewer of that size
//! instead of 1280x720.
#[allow(dead_code)]
#[path = "../src/desktop_host.rs"]
mod desktop_host;
#[allow(dead_code)]
#[path = "../src/helpers.rs"]
mod helpers;
#[allow(dead_code)]
#[path = "../src/ui.rs"]
mod ui;
#[allow(dead_code)]
#[path = "../src/web_access/mod.rs"]
mod web_access;
#[allow(dead_code)]
#[path = "../src/window_picker.rs"]
mod window_picker;

use std::io::{self, Write};
use std::sync::Arc;

/// A made-up picture of an app window: a title bar and `content`, which
/// gives the color of each pixel below it.
fn picture(
    (width, height): (u16, u16),
    content: impl Fn(usize, usize, usize, usize) -> u32,
) -> Arc<topvnc::WindowPreview> {
    let (w, h) = (usize::from(width), usize::from(height));
    let bar = h / 12;
    let pixels = (0..w * h)
        .map(|at| {
            let (x, y) = (at % w, at / w);
            if y < bar {
                if x + bar * 3 > w { 0x2b2f3a } else { 0x20242c }
            } else {
                content(x, y - bar, w, h - bar)
            }
        })
        .collect();
    Arc::new(topvnc::WindowPreview {
        width,
        height,
        pixels,
    })
}

fn example_pictures() -> Vec<(u32, Arc<topvnc::WindowPreview>)> {
    // A game: sky, sun, hills, and a road.
    let game = picture((320, 180), |x, y, w, h| {
        let (x, y) = (x as i64, y as i64);
        let (w, h) = (w as i64, h as i64);
        let hill = h * 3 / 5 + ((x * 7 % 97) - 48).abs() / 6 - 8;
        let (dx, dy) = (x - w * 3 / 4, y - h / 4);
        if dx * dx + dy * dy < (h / 9) * (h / 9) {
            0xffd166
        } else if y < hill {
            let fade = (y * 60 / h) as u32;
            (0x30 + fade) << 16 | (0x60 + fade) << 8 | 0xc8
        } else if (x - w / 2).abs() < (y - hill) * 2 / 3 + 4 {
            0x3d3d46
        } else {
            0x2f8f4e - ((y as u32 & 3) << 8)
        }
    });
    // An editor: a white page with lines of text.
    let notepad = picture((300, 220), |x, y, w, _| {
        let line = y / 9;
        let length = w * (40 + (line * 37) % 55) / 100;
        if y % 9 > 2 && y % 9 < 6 && x > 10 && x < length && line % 5 != 4 {
            0x4a4f5c
        } else {
            0xf7f7f2
        }
    });
    // A file browser: a side bar and folders.
    let explorer = picture((320, 200), |x, y, w, _| {
        if x < w / 4 {
            if y % 16 < 8 && x > 8 && x < w / 4 - 10 {
                0x9aa4b4
            } else {
                0xe6e9ef
            }
        } else {
            let (column, row) = ((x - w / 4) % 52, y % 54);
            if (8..44).contains(&column) && (10..38).contains(&row) {
                0xf2c14e
            } else if (10..42).contains(&column) && (42..46).contains(&row) {
                0x5c6370
            } else {
                0xfdfdfd
            }
        }
    });
    vec![(1, game), (2, notepad), (3, explorer)]
}

fn example_windows() -> std::sync::Arc<[topvnc::HostWindow]> {
    [
        ("game", "Example Game", false, false),
        ("notepad", "notes.txt - Notepad", false, false),
        ("explorer", "Documents - File Explorer", false, false),
        (
            "msedge",
            "Release notes and 3 more pages - Microsoft Edge",
            true,
            false,
        ),
        ("vault", "Protected window", false, true),
    ]
    .into_iter()
    .zip(1..)
    .map(
        |((app, title, minimized, capture_failed), id)| topvnc::HostWindow {
            id,
            app: app.into(),
            title: title.into(),
            minimized,
            capture_failed,
        },
    )
    .collect()
}

fn main() -> io::Result<()> {
    let has = |option: &str| std::env::args().any(|arg| arg == option);
    let available = !has("--unavailable");
    let mut windows = window_picker::WindowPicker::default();
    if has("--list") {
        windows.set_view(window_picker::View::List);
    }
    let size = std::env::args()
        .find_map(|arg| {
            let (width, height) = arg.strip_prefix("--size=")?.split_once('x')?;
            Some((width.parse().ok()?, height.parse().ok()?))
        })
        .unwrap_or((1280, 720));
    windows.resize(size);
    if available {
        let served = has("--served").then_some(topvnc::ServedWindow {
            id: 1,
            state: topvnc::WindowState::Live,
        });
        windows.update(window_picker::Offer::Offered, served, example_windows());
        windows.set_previews(true, example_pictures());
    }
    if has("--windows") {
        windows.open();
    }
    if has("--hover") {
        // Over the third window.
        let panel = windows.panel();
        let point = (1..panel.h)
            .flat_map(|y| (1..panel.w).map(move |x| (panel.x + x, panel.y + y)))
            .find(|&(x, y)| windows.click(x, y) == Some(window_picker::Click::Choose(3)));
        windows.hover(point);
    }
    let open = !has("--buttons");
    let (width, height) = if open {
        let panel = windows.panel();
        (2 * panel.x + panel.w, 2 * panel.y + panel.h + 2)
    } else {
        if has("--audio") {
            (640, 240)
        } else {
            (280, 60)
        }
    };
    let mut pixels = vec![ui::BG; width * height];
    ui::overlay(
        &mut ui::Canvas::new(&mut pixels, width, height),
        &ui::Config {
            debug: has("--debug"),
            audio: ui::AudioView {
                offer: topvnc::AudioSet {
                    sound: available,
                    microphone: available,
                },
                on: topvnc::AudioSet {
                    sound: has("--audio"),
                    microphone: has("--audio"),
                },
                microphone_live: has("--audio"),
                ..ui::AudioView::default()
            },
            ..ui::Config::default()
        },
        open,
        available.then_some(50),
        available.then_some(topvnc::ServedDisplays {
            served: 1,
            count: 2,
        }),
        &windows,
        &ui::ViewerSecurity::PublicRoots,
    );
    if has("--audio") {
        let mut canvas = ui::Canvas::new(&mut pixels, width, height);
        if let Some(badge) = ui::microphone_badge((width, height)).filter(|_| !open) {
            ui::draw_microphone_badge(&mut canvas, badge);
        }
        if let Some(prompt) = ui::audio_prompt((width, height)).filter(|_| !open) {
            ui::draw_audio_prompt(&mut canvas, &prompt);
        }
    }
    let mut output = io::BufWriter::new(io::stdout().lock());
    write!(output, "P6\n{width} {height}\n255\n")?;
    for pixel in pixels {
        output.write_all(&[(pixel >> 16) as u8, (pixel >> 8) as u8, pixel as u8])?;
    }
    output.flush()
}
