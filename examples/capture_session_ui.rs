//! Capture the real software-rendered F8 panel without a GPU or live desktop.
//! Writes a binary PPM to stdout; convert it to PNG for documentation.
//! `--windows` opens the APPS tab, `--served` with one of its windows shown,
//! and `--buttons` draws the on-screen buttons of the closed panel.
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
    windows.resize((1280, 720));
    if available {
        let served = has("--served").then_some(topvnc::ServedWindow {
            id: 1,
            state: topvnc::WindowState::Live,
        });
        windows.update(window_picker::Offer::Offered, served, example_windows());
    }
    if has("--windows") {
        windows.open();
    }
    let open = !has("--buttons");
    let (width, height) = if open {
        let panel = windows.panel();
        (2 * panel.x + panel.w, 2 * panel.y + panel.h + 2)
    } else {
        (280, 60)
    };
    let mut pixels = vec![ui::BG; width * height];
    ui::overlay(
        &mut ui::Canvas::new(&mut pixels, width, height),
        &ui::Config {
            debug: has("--debug"),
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
    let mut output = io::BufWriter::new(io::stdout().lock());
    write!(output, "P6\n{width} {height}\n255\n")?;
    for pixel in pixels {
        output.write_all(&[(pixel >> 16) as u8, (pixel >> 8) as u8, pixel as u8])?;
    }
    output.flush()
}
