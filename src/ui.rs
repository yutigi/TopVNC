use crate::desktop_host::{
    DisplayArea, DisplaySelection, HostPermissions, MIN_SERVE_SCALE, MouseMode, Rect,
    choose_displays, normalize_serve_scale,
};
use crate::helpers::{Helper, HelperForm, HelperRuntime};
use crate::web_access::runtime::{Row, RowState, WebRuntime};
use crate::window_picker::WindowPicker;
use topvnc::presentation::MotionPresentation;
use topvnc::{PerformanceMode, ServedDisplays, UpdatePriority};
use winit::keyboard::KeyCode;

pub const BG: u32 = 0x0b1020;
pub const PANEL: u32 = 0x172238;
const FIELD: u32 = 0x101a2c;
pub const BORDER: u32 = 0x344761;
pub const TEXT: u32 = 0xeaf2ff;
pub const MUTED: u32 = 0x9eafc5;
pub const ACCENT: u32 = 0x54d6ba;
pub const ERROR: u32 = 0xff8b8b;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum WindowMode {
    Fit,
    Native,
    Custom,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Quality {
    Smooth,
    Sharp,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Compression {
    Raw,
    Zlib,
    /// Tight with JPEG for photographic and game content; falls back to Zlib
    /// or Raw on servers without Tight.
    Tight,
}

/// RFB JPEG quality level (0-9) used with Tight unless `--quality` sets one.
pub const DEFAULT_JPEG_QUALITY: u8 = 6;

/// The session's sound, as the overlay shows it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AudioView {
    pub offer: topvnc::AudioSet,
    /// What the user turned on.
    pub on: topvnc::AudioSet,
    /// The microphone is open.
    pub microphone_live: bool,
    /// Ask whether to play the host's sound.
    pub asking: bool,
}

#[derive(Clone, Debug)]
pub struct Config {
    /// Of the running session; nothing is on outside one.
    pub audio: AudioView,
    pub tls: topvnc::transport::TlsOptions,
    pub performance: PerformanceMode,
    pub motion: MotionPresentation,
    pub host: String,
    pub port: String,
    pub password: String,
    pub allow_insecure: bool,
    pub window_mode: WindowMode,
    pub window_size: String,
    pub zoom_shortcuts: bool,
    /// On Windows viewers, send shortcuts with the Windows key, such as
    /// Win+Space, to the remote computer while the viewer has focus.
    pub windows_key: bool,
    /// Share copied text with the host while the viewer has focus, and put
    /// text copied on the host on this computer's clipboard.
    pub clipboard: bool,
    /// Presentation limit in frames per second; 0 presents every frame as
    /// it arrives.
    pub fps: usize,
    pub quality: Quality,
    pub compression: Compression,
    /// RFB JPEG quality level, 0 (smallest) to 9 (best), used with Tight.
    pub jpeg_quality: u8,
    pub ui_scale: f32,
    /// Show detailed session statistics in the title bar.
    pub debug: bool,
    /// How the APPS tab shows the host's windows.
    pub apps_view: crate::window_picker::View,
    /// Lock the pointer and send relative motion when the host asks, as it
    /// does while a game hides the cursor.
    pub relative_mouse: bool,
    /// Present partial updates as rectangles arrive.
    pub progressive: bool,
    pub serve: ServeForm,
    pub helpers: HelperForm,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            audio: AudioView::default(),
            tls: Default::default(),
            performance: PerformanceMode::Standard,
            motion: MotionPresentation::Smooth,
            host: String::new(),
            port: "5900".into(),
            password: String::new(),
            allow_insecure: false,
            window_mode: WindowMode::Fit,
            window_size: "1280x720".into(),
            zoom_shortcuts: true,
            windows_key: true,
            clipboard: true,
            fps: 0,
            quality: Quality::Smooth,
            compression: Compression::Tight,
            jpeg_quality: DEFAULT_JPEG_QUALITY,
            ui_scale: 1.0,
            debug: false,
            apps_view: Default::default(),
            relative_mouse: true,
            progressive: false,
            serve: ServeForm::default(),
            helpers: HelperForm::default(),
        }
    }
}

/// Validate a host and port typed into a form and join them as `HOST:PORT`.
fn socket_address(host: &str, port: &str, host_error: &str) -> Result<String, String> {
    let host = host.trim();
    if host.is_empty() || host.chars().any(char::is_whitespace) {
        return Err(host_error.into());
    }
    let port: u16 = port.parse().map_err(|_| "Port must be 1-65535.")?;
    if port == 0 {
        return Err("Port must be 1-65535.".into());
    }
    if host.contains(':') && !(host.starts_with('[') && host.ends_with(']')) {
        return Err("Use brackets around an IPv6 address.".into());
    }
    Ok(format!("{host}:{port}"))
}

pub const LOCAL_ONLY_HOST: &str = "127.0.0.1";
pub const ALL_NETWORKS_HOST: &str = "0.0.0.0";

/// The Server tab form. Like the client's security choices, it is never saved.
#[derive(Clone, Debug)]
pub struct ServeForm {
    pub tls: topvnc::transport::TlsOptions,
    pub performance: PerformanceMode,
    pub host: String,
    pub port: String,
    pub password: String,
    pub display: DisplaySelection,
    pub allow_insecure: bool,
    /// Served size as a fraction of the display's pixel size.
    pub scale: f32,
    /// When viewers are asked for relative pointer motion.
    pub mouse: MouseMode,
    pub priority: UpdatePriority,
    /// Certificate and private key found in `certs.local` at launch. PLAIN
    /// TCP drops them from `tls` and unticking it puts them back, so the
    /// checkbox chooses whether the detected certificate is used.
    pub detected_tls: Option<(std::path::PathBuf, std::path::PathBuf)>,
}

impl Default for ServeForm {
    fn default() -> Self {
        Self {
            tls: Default::default(),
            performance: PerformanceMode::Standard,
            host: LOCAL_ONLY_HOST.into(),
            port: "5900".into(),
            password: String::new(),
            display: DisplaySelection::Primary,
            allow_insecure: false,
            scale: 1.0,
            mouse: MouseMode::Auto,
            priority: UpdatePriority::Whole,
            detected_tls: None,
        }
    }
}

/// A validated request to start serving this desktop.
#[derive(Debug, PartialEq)]
pub struct ServeRequest {
    pub tls: topvnc::transport::TlsOptions,
    pub performance: PerformanceMode,
    pub address: String,
    pub display: DisplaySelection,
    /// `None` only when unauthenticated access was explicitly allowed.
    pub password: Option<String>,
    pub allow_insecure: bool,
    /// Served size as a fraction of the display's pixel size.
    pub scale: f32,
    pub mouse: MouseMode,
    pub priority: UpdatePriority,
}

impl ServeForm {
    /// Looks in `dir` for host credentials when the command line named
    /// neither `--tls-cert` nor `--tls-key`, and uses them unless PLAIN TCP
    /// was asked for. Returns what it found, for the caller to report.
    pub fn detect_tls(
        &mut self,
        dir: &std::path::Path,
    ) -> Option<(std::path::PathBuf, std::path::PathBuf)> {
        if self.tls.cert.is_some() || self.tls.key.is_some() {
            return None;
        }
        let found = topvnc::transport::detect_host_credentials(dir)?;
        self.detected_tls = Some(found.clone());
        if !self.tls.unencrypted {
            (self.tls.cert, self.tls.key) = (Some(found.0.clone()), Some(found.1.clone()));
        }
        Some(found)
    }

    /// Ticks or unticks PLAIN TCP (NO TLS). Detected credentials leave with
    /// TLS and come back with it; `--tls-cert` and `--tls-key` given on the
    /// command line stay and still conflict with plain TCP.
    pub fn toggle_unencrypted(&mut self) {
        self.tls.unencrypted = !self.tls.unencrypted;
        let Some((cert, key)) = &self.detected_tls else {
            return;
        };
        let tls = &mut self.tls;
        if tls.unencrypted {
            if tls.cert.as_ref() == Some(cert) && tls.key.as_ref() == Some(key) {
                (tls.cert, tls.key) = (None, None);
            }
        } else if tls.cert.is_none() && tls.key.is_none() {
            (tls.cert, tls.key) = (Some(cert.clone()), Some(key.clone()));
        }
    }

    pub fn request(&self) -> Result<ServeRequest, String> {
        let address = socket_address(&self.host, &self.port, "Enter a valid listen address.")?;
        // A typed password always enables authentication; the checkbox only
        // permits leaving it empty.
        let password = if self.password.is_empty() {
            if !self.allow_insecure {
                return Err("Enter a password or allow none authentication.".into());
            }
            None
        } else {
            Some(self.password.clone())
        };
        Ok(ServeRequest {
            tls: self.tls.clone(),
            performance: self.performance,
            address,
            display: self.display,
            password,
            allow_insecure: self.allow_insecure,
            scale: normalize_serve_scale(self.scale),
            mouse: self.mouse,
            priority: self.priority,
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ServerPhase {
    #[default]
    Stopped,
    Starting,
    Serving {
        address: String,
        width: u16,
        height: u16,
        connections: usize,
        authenticated: bool,
        /// Remote keyboard and pointer input is ignored for lack of permission.
        view_only: bool,
    },
    Stopping,
}

/// What the Server tab shows about the desktop server.
#[derive(Clone, Debug, Default)]
pub struct ServerView {
    pub phase: ServerPhase,
    /// The latest status message from the server host.
    pub message: Option<String>,
    /// Host permission state, on platforms that require it.
    pub permissions: Option<HostPermissions>,
    /// Displays this host can serve, in `--display` numbering, where the
    /// platform lists them.
    pub displays: Option<Vec<DisplayArea>>,
}

/// The TopVNC Host service's state, as the SERVICE tab shows it.
// Only Windows constructs the installed-service states; other platforms keep
// the shared SERVICE tab in NotInstalled.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ServiceState {
    #[default]
    NotInstalled,
    Stopped,
    Starting,
    Running,
    Stopping,
}

/// The installed service as the window sees it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ServiceStatus {
    pub state: ServiceState,
    /// Where the installed service listens, from its command line.
    pub address: Option<String>,
    /// The gateway speaks plain RFB to its loopback target.
    pub unencrypted: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServiceAction {
    Install,
    Remove,
}

/// What the SERVICE tab shows.
#[derive(Clone, Debug, Default)]
pub struct ServiceView {
    pub status: ServiceStatus,
    /// Why the status could not be read.
    pub status_error: Option<String>,
    /// Whether Windows lets the service send Ctrl+Alt+Delete.
    pub sas_allowed: bool,
    pub log_path: String,
    /// The installer run waiting for approval or still running.
    pub busy: Option<ServiceAction>,
    /// The last installer's summary or error.
    pub report: String,
    pub failed: bool,
}

/// Displays the Server tab cycles through where the host cannot list them.
const UNLISTED_DISPLAYS: usize = 4;

/// The display after `selection` when the Server tab's display button is
/// clicked: the primary, each display, then all of them when the host can
/// `span` them.
pub fn next_display(
    selection: DisplaySelection,
    displays: Option<&[DisplayArea]>,
    span: bool,
) -> DisplaySelection {
    let count = displays.map_or(UNLISTED_DISPLAYS, <[DisplayArea]>::len);
    match selection {
        DisplaySelection::Primary if count > 0 => DisplaySelection::Number(1),
        DisplaySelection::Number(number) if number < count => DisplaySelection::Number(number + 1),
        DisplaySelection::Number(_) if span && displays.is_some_and(|list| list.len() > 1) => {
            DisplaySelection::All
        }
        _ => DisplaySelection::Primary,
    }
}

/// The Server tab's display button text: the selection and its pixel size.
pub fn display_choice_label(
    selection: DisplaySelection,
    displays: Option<&[DisplayArea]>,
) -> String {
    let size = |rect: Rect| format!("{}X{}", rect.right - rect.left, rect.bottom - rect.top);
    let Some(displays) = displays.filter(|list| !list.is_empty()) else {
        return match selection {
            DisplaySelection::Primary => "MAIN".into(),
            DisplaySelection::Number(number) => format!("DISPLAY {number}"),
            DisplaySelection::All => "ALL".into(),
        };
    };
    match selection {
        DisplaySelection::Number(number) if number > displays.len() => {
            format!("{number}: NOT FOUND")
        }
        DisplaySelection::Number(number) => {
            format!("{number}: {}", size(displays[number - 1].rect))
        }
        selection => match choose_displays(selection, displays) {
            Ok(chosen) if chosen.fallback.is_some() => "ALL: TOO LARGE".into(),
            Ok(chosen) if chosen.number.is_none() => format!("ALL {}", size(chosen.bounds)),
            Ok(chosen) => format!("MAIN {}", size(chosen.bounds)),
            Err(_) => "MAIN".into(),
        },
    }
}

impl Config {
    pub fn presentation_interval(&self) -> std::time::Duration {
        if self.performance == PerformanceMode::Ultra || self.fps == 0 {
            std::time::Duration::ZERO
        } else {
            std::time::Duration::from_secs_f64(1.0 / self.fps as f64)
        }
    }

    /// 0 = whole, 1 = progressive batching, 2 = coherent Ultra updates.
    pub fn upload_policy(&self) -> u8 {
        if self.performance == PerformanceMode::Ultra {
            2
        } else {
            u8::from(self.progressive)
        }
    }

    pub fn address(&self) -> Result<String, String> {
        let address = socket_address(&self.host, &self.port, "Enter a valid server address.")?;
        if self.window_mode == WindowMode::Custom {
            self.custom_size()?;
        }
        Ok(address)
    }

    pub fn custom_size(&self) -> Result<(usize, usize), String> {
        let (width, height) = self
            .window_size
            .split_once('x')
            .ok_or("Window size must be WIDTHxHEIGHT.")?;
        let width: usize = width.parse().map_err(|_| "Invalid window width.")?;
        let height: usize = height.parse().map_err(|_| "Invalid window height.")?;
        if !(1..=8192).contains(&width) || !(1..=8192).contains(&height) {
            return Err("Window dimensions must be 1-8192.".into());
        }
        if width * height > 33_554_432 {
            return Err("Window size is too large.".into());
        }
        Ok((width, height))
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Field {
    Host,
    Port,
    Password,
    WindowSize,
    ServeHost,
    ServePort,
    ServePassword,
    /// The WEB tab's VNC password; the same value as the Server tab's.
    WebPassword,
    /// The SERVICE tab's VNC password; the same value as the Server tab's.
    ServicePassword,
    WorkHost,
    WorkPort,
    NetworkPort,
    FirewallPeer,
    FirewallLocal,
    FirewallProgram,
    FirewallInterface,
    FirewallPort,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Tab {
    #[default]
    Connect,
    Server,
    Web,
    Work,
    Network,
    Firewall,
    /// The TopVNC Host service, which serves the Windows lock screen.
    Service,
}

impl Tab {
    /// Text fields in Tab-key order.
    fn fields(self) -> &'static [Field] {
        match self {
            Self::Connect => &[Field::Host, Field::Port, Field::Password, Field::WindowSize],
            Self::Server => &[Field::ServeHost, Field::ServePort, Field::ServePassword],
            Self::Web => &[Field::WebPassword],
            Self::Service => &[Field::ServicePassword],
            Self::Work => &[Field::WorkHost, Field::WorkPort],
            Self::Network => &[Field::NetworkPort],
            Self::Firewall => &[
                Field::FirewallPeer,
                Field::FirewallLocal,
                Field::FirewallProgram,
                Field::FirewallInterface,
                Field::FirewallPort,
            ],
        }
    }

    pub fn helper(self) -> Option<Helper> {
        match self {
            Self::Work => Some(Helper::Work),
            Self::Network => Some(Helper::Network),
            Self::Firewall => Some(Helper::Firewall),
            _ => None,
        }
    }
}

#[derive(Default)]
pub struct UiState {
    pub tab: Tab,
    pub menu_open: bool,
    pub focus: Option<Field>,
    pub error: Option<String>,
    /// A WEB tab confirmation, such as a copied app URL, shown until the
    /// next WEB action.
    pub notice: Option<String>,
    /// The WEB tab row whose output is shown; `None` picks one.
    pub web_row: Option<Row>,
}

impl UiState {
    /// Handle an editing key; returns whether it was one.
    pub fn key(&mut self, config: &mut Config, key: KeyCode) -> bool {
        match key {
            KeyCode::Tab => {
                let fields = self.tab.fields();
                let next = self
                    .focus
                    .and_then(|focus| fields.iter().position(|field| *field == focus))
                    .map_or(0, |index| (index + 1) % fields.len());
                self.focus = Some(fields[next]);
                true
            }
            KeyCode::Backspace => {
                if let Some(value) = self.value_mut(config) {
                    value.pop();
                }
                true
            }
            _ => false,
        }
    }

    pub fn switch_tab(&mut self, tab: Tab) {
        if self.tab != tab {
            self.tab = tab;
            self.focus = None;
            self.error = None;
        }
        self.menu_open = false;
    }

    pub fn character(&mut self, config: &mut Config, character: char) {
        if character.is_control() {
            return;
        }
        if let Some(value) = self.value_mut(config)
            && value.chars().count()
                < if self.focus == Some(Field::FirewallProgram) {
                    1024
                } else {
                    128
                }
        {
            value.push(character);
        }
    }

    fn value_mut<'a>(&self, config: &'a mut Config) -> Option<&'a mut String> {
        match self.focus? {
            Field::Host => Some(&mut config.host),
            Field::Port => Some(&mut config.port),
            Field::Password => Some(&mut config.password),
            Field::WindowSize => Some(&mut config.window_size),
            Field::ServeHost => Some(&mut config.serve.host),
            Field::ServePort => Some(&mut config.serve.port),
            Field::ServePassword | Field::WebPassword | Field::ServicePassword => {
                Some(&mut config.serve.password)
            }
            Field::WorkHost => Some(&mut config.helpers.work_host),
            Field::WorkPort => Some(&mut config.helpers.work_port),
            Field::NetworkPort => Some(&mut config.helpers.network_port),
            Field::FirewallPeer => Some(&mut config.helpers.peer),
            Field::FirewallLocal => Some(&mut config.helpers.local),
            Field::FirewallProgram => Some(&mut config.helpers.program),
            Field::FirewallInterface => Some(&mut config.helpers.interface),
            Field::FirewallPort => Some(&mut config.helpers.firewall_port),
        }
    }
}

#[derive(Clone, Copy)]
pub struct Box2 {
    pub x: usize,
    pub y: usize,
    pub w: usize,
    pub h: usize,
}

impl Box2 {
    pub fn contains(self, x: usize, y: usize) -> bool {
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }
}

pub struct Canvas<'a> {
    pixels: &'a mut [u32],
    width: usize,
    height: usize,
}

impl<'a> Canvas<'a> {
    pub fn new(pixels: &'a mut [u32], width: usize, height: usize) -> Self {
        Self {
            pixels,
            width,
            height,
        }
    }

    pub fn fill(&mut self, area: Box2, color: u32) {
        for y in area.y.min(self.height)..area.y.saturating_add(area.h).min(self.height) {
            let row = y * self.width;
            for x in area.x.min(self.width)..area.x.saturating_add(area.w).min(self.width) {
                self.pixels[row + x] = color;
            }
        }
    }

    pub fn frame(&mut self, area: Box2, color: u32) {
        if area.w == 0 || area.h == 0 {
            return;
        }
        self.fill(Box2 { h: 1, ..area }, color);
        self.fill(
            Box2 {
                y: area.y + area.h - 1,
                h: 1,
                ..area
            },
            color,
        );
        self.fill(Box2 { w: 1, ..area }, color);
        self.fill(
            Box2 {
                x: area.x + area.w - 1,
                w: 1,
                ..area
            },
            color,
        );
    }

    /// Draw `pixels`, an image of `size` in 0x00RRGGBB, scaled to fill
    /// `area`. Each pixel drawn averages the image pixels it covers, so a
    /// smaller copy keeps details that skipping pixels would lose.
    pub fn image(&mut self, area: Box2, size: (usize, usize), pixels: &[u32]) {
        let (width, height) = size;
        if width == 0 || height == 0 || pixels.len() != width * height {
            return;
        }
        // The image pixels `[start, end)` each drawn pixel covers.
        let spans = |image: usize, drawn: usize| -> Vec<(usize, usize)> {
            (0..drawn)
                .map(|index| {
                    let start = index * image / drawn;
                    (start, ((index + 1) * image / drawn).clamp(start + 1, image))
                })
                .collect()
        };
        let visible_w = area.w.min(self.width.saturating_sub(area.x));
        let visible_h = area.h.min(self.height.saturating_sub(area.y));
        let columns = spans(width, area.w);
        let rows = spans(height, area.h);
        for (row, &(top, bottom)) in rows.iter().enumerate().take(visible_h) {
            let target = (area.y + row) * self.width + area.x;
            for (column, &(left, right)) in columns.iter().enumerate().take(visible_w) {
                let (mut red, mut green, mut blue) = (0, 0, 0);
                for line in pixels[top * width..bottom * width].chunks_exact(width) {
                    for pixel in &line[left..right] {
                        red += pixel >> 16 & 0xff;
                        green += pixel >> 8 & 0xff;
                        blue += pixel & 0xff;
                    }
                }
                let count = ((bottom - top) * (right - left)) as u32;
                let average = |sum: u32| (sum + count / 2) / count;
                self.pixels[target + column] =
                    average(red) << 16 | average(green) << 8 | average(blue);
            }
        }
    }

    pub fn text(&mut self, x: usize, y: usize, message: &str, color: u32, scale: usize) {
        let mut cursor = x;
        for character in message.chars() {
            if cursor + 5 * scale > self.width {
                break;
            }
            let rows = glyph(character.to_ascii_uppercase());
            for (row, bits) in rows.into_iter().enumerate() {
                for col in 0..5 {
                    if bits & (1 << (4 - col)) != 0 {
                        self.fill(
                            Box2 {
                                x: cursor + col * scale,
                                y: y + row * scale,
                                w: scale,
                                h: scale,
                            },
                            color,
                        );
                    }
                }
            }
            cursor += 6 * scale;
        }
    }

    pub fn label(&mut self, x: usize, y: usize, message: &str) {
        self.text(x, y, message, MUTED, 2);
    }

    pub fn field(
        &mut self,
        area: Box2,
        value: &str,
        placeholder: &str,
        focused: bool,
        masked: bool,
    ) {
        self.fill(area, FIELD);
        self.frame(area, if focused { ACCENT } else { BORDER });
        let display = if value.is_empty() {
            placeholder.to_string()
        } else if masked {
            "*".repeat(value.chars().count())
        } else {
            value.to_string()
        };
        let max_chars = area.w.saturating_sub(28) / 12;
        let visible: String = display
            .chars()
            .rev()
            .take(max_chars)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        self.text(
            area.x + 12,
            area.y + 12,
            &visible,
            if value.is_empty() { MUTED } else { TEXT },
            2,
        );
        if focused && visible.chars().count() < max_chars {
            self.fill(
                Box2 {
                    x: area.x + 12 + visible.chars().count() * 12,
                    y: area.y + 9,
                    w: 2,
                    h: 18,
                },
                ACCENT,
            );
        }
    }

    pub fn button(&mut self, area: Box2, label: &str, selected: bool) {
        self.fill(area, if selected { ACCENT } else { PANEL });
        self.frame(area, if selected { ACCENT } else { BORDER });
        self.text(
            area.x + 12,
            area.y + (area.h.saturating_sub(14)) / 2,
            label,
            if selected { BG } else { TEXT },
            2,
        );
    }
}

pub const ULTRA_MODE: Box2 = Box2 {
    x: 520,
    y: 66,
    w: 238,
    h: 32,
};

pub const HOST: Box2 = Box2 {
    x: 40,
    y: 130,
    w: 490,
    h: 40,
};
pub const PORT: Box2 = Box2 {
    x: 548,
    y: 130,
    w: 210,
    h: 40,
};
pub const PASSWORD: Box2 = Box2 {
    x: 40,
    y: 215,
    w: 718,
    h: 40,
};
pub const RAW: Box2 = Box2 {
    x: 400,
    y: 280,
    w: 62,
    h: 36,
};
pub const ZLIB: Box2 = Box2 {
    x: 470,
    y: 280,
    w: 72,
    h: 36,
};
/// Tight JPEG quality presets: the RFB quality level each button selects.
/// Lower levels send smaller frames, so they keep up on slower links.
pub const JPEG_PRESETS: [(Box2, u8, &str); 3] = [
    (
        Box2 {
            x: 550,
            y: 280,
            w: 64,
            h: 36,
        },
        3,
        "LOW",
    ),
    (
        Box2 {
            x: 620,
            y: 280,
            w: 64,
            h: 36,
        },
        DEFAULT_JPEG_QUALITY,
        "MED",
    ),
    (
        Box2 {
            x: 690,
            y: 280,
            w: 68,
            h: 36,
        },
        9,
        "HIGH",
    ),
];
pub const INSECURE: Box2 = Box2 {
    x: 40,
    y: 292,
    w: 24,
    h: 24,
};
/// Transport is a separate, explicit choice from RFB authentication.
pub const UNENCRYPTED_TRANSPORT: Box2 = Box2 {
    x: 40,
    y: 325,
    w: 24,
    h: 24,
};
pub const SERVE_UNENCRYPTED_TRANSPORT: Box2 = UNENCRYPTED_TRANSPORT;
const UNENCRYPTED_LABEL: &str = "PLAIN TCP (NO TLS)";
pub const FIT: Box2 = Box2 {
    x: 40,
    y: 386,
    w: 120,
    h: 36,
};
pub const NATIVE: Box2 = Box2 {
    x: 172,
    y: 386,
    w: 120,
    h: 36,
};
pub const CUSTOM: Box2 = Box2 {
    x: 304,
    y: 386,
    w: 120,
    h: 36,
};
pub const SIZE: Box2 = Box2 {
    x: 436,
    y: 386,
    w: 180,
    h: 36,
};
pub const FPS60: Box2 = Box2 {
    x: 40,
    y: 483,
    w: 90,
    h: 36,
};
pub const FPS120: Box2 = Box2 {
    x: 142,
    y: 483,
    w: 100,
    h: 36,
};
pub const FPS_NO_LIMIT: Box2 = Box2 {
    x: 254,
    y: 483,
    w: 122,
    h: 36,
};
pub const SMOOTH: Box2 = Box2 {
    x: 420,
    y: 483,
    w: 140,
    h: 36,
};
pub const SHARP: Box2 = Box2 {
    x: 572,
    y: 483,
    w: 130,
    h: 36,
};
pub const CONNECT: Box2 = Box2 {
    x: 40,
    y: 565,
    w: 718,
    h: 48,
};

pub const TAB_CONNECT: Box2 = Box2 {
    x: 178,
    y: 34,
    w: 110,
    h: 36,
};
pub const TAB_SERVER: Box2 = Box2 {
    x: 296,
    y: 34,
    w: 98,
    h: 36,
};
pub const TAB_WEB: Box2 = Box2 {
    x: 402,
    y: 34,
    w: 72,
    h: 36,
};
pub const TAB_MORE: Box2 = Box2 {
    x: 482,
    y: 34,
    w: 72,
    h: 36,
};
pub const MENU_WORK: Box2 = Box2 {
    x: 482,
    y: 78,
    w: 150,
    h: 36,
};
pub const MENU_NETWORK: Box2 = Box2 {
    x: 482,
    y: 118,
    w: 150,
    h: 36,
};
pub const MENU_FIREWALL: Box2 = Box2 {
    x: 482,
    y: 158,
    w: 150,
    h: 36,
};
pub const MENU_SERVICE: Box2 = Box2 {
    x: 482,
    y: 198,
    w: 150,
    h: 36,
};
pub const MENU_TABS: [(Box2, Tab, &str); 4] = [
    (MENU_WORK, Tab::Work, "WORK"),
    (MENU_NETWORK, Tab::Network, "NETWORK"),
    (MENU_FIREWALL, Tab::Firewall, "FIREWALL"),
    (MENU_SERVICE, Tab::Service, "SERVICE"),
];
/// The SERVICE tab's password; where the Server tab has its own.
pub const SERVICE_PASSWORD: Box2 = SERVE_PASSWORD;
const SERVICE_STATUS: Box2 = Box2 {
    x: 40,
    y: 130,
    w: 718,
    h: 44,
};
const SERVICE_REPORT: Box2 = Box2 {
    x: 40,
    y: 392,
    w: 718,
    h: 128,
};
/// Characters per small report line in [`SERVICE_REPORT`].
const SERVICE_REPORT_CHARS: usize = 114;
const SERVICE_REPORT_ROWS: usize = 11;
pub const SERVICE_INSTALL: Box2 = Box2 {
    x: 40,
    y: 574,
    w: 349,
    h: 40,
};
pub const SERVICE_REMOVE: Box2 = Box2 {
    x: 409,
    y: 574,
    w: 349,
    h: 40,
};
pub const TABS: [(Box2, Tab, &str); 3] = [
    (TAB_CONNECT, Tab::Connect, "CONNECT"),
    (TAB_SERVER, Tab::Server, "SERVER"),
    (TAB_WEB, Tab::Web, "WEB"),
];
pub const HELPER_RUN: Box2 = Box2 {
    x: 40,
    y: 574,
    w: 718,
    h: 40,
};
pub const FW_PREVIEW: Box2 = Box2 {
    x: 40,
    y: 574,
    w: 230,
    h: 40,
};
pub const FW_SET: Box2 = Box2 {
    x: 284,
    y: 574,
    w: 230,
    h: 40,
};
pub const FW_RESET: Box2 = Box2 {
    x: 528,
    y: 574,
    w: 230,
    h: 40,
};
pub const WORK_CHECK: Box2 = Box2 {
    x: 40,
    y: 574,
    w: 350,
    h: 40,
};
pub const WORK_START: Box2 = Box2 {
    x: 408,
    y: 574,
    w: 350,
    h: 40,
};
pub const REPORT_PREV: Box2 = Box2 {
    x: 40,
    y: 536,
    w: 82,
    h: 28,
};
pub const REPORT_NEXT: Box2 = Box2 {
    x: 130,
    y: 536,
    w: 82,
    h: 28,
};
pub const REPORT_COPY: Box2 = Box2 {
    x: 548,
    y: 536,
    w: 210,
    h: 28,
};
pub const NETWORK_PORT: Box2 = Box2 {
    x: 40,
    y: 130,
    w: 210,
    h: 40,
};
pub const FW_PEER: Box2 = Box2 {
    x: 40,
    y: 130,
    w: 350,
    h: 40,
};
pub const FW_LOCAL: Box2 = Box2 {
    x: 408,
    y: 130,
    w: 350,
    h: 40,
};
pub const FW_PROGRAM: Box2 = Box2 {
    x: 40,
    y: 200,
    w: 718,
    h: 40,
};
pub const FW_INTERFACE: Box2 = Box2 {
    x: 40,
    y: 270,
    w: 350,
    h: 40,
};
pub const FW_PORT: Box2 = Box2 {
    x: 40,
    y: 340,
    w: 210,
    h: 40,
};
pub const FW_PROFILES: [(Box2, &str); 3] = [
    (
        Box2 {
            x: 408,
            y: 270,
            w: 110,
            h: 40,
        },
        "Domain",
    ),
    (
        Box2 {
            x: 526,
            y: 270,
            w: 110,
            h: 40,
        },
        "Private",
    ),
    (
        Box2 {
            x: 644,
            y: 270,
            w: 114,
            h: 40,
        },
        "Public",
    ),
];

pub fn helper_fields(tab: Tab) -> &'static [(Box2, Field)] {
    match tab {
        Tab::Work => &[(HOST, Field::WorkHost), (PORT, Field::WorkPort)],
        Tab::Network => &[(NETWORK_PORT, Field::NetworkPort)],
        Tab::Firewall => &[
            (FW_PEER, Field::FirewallPeer),
            (FW_LOCAL, Field::FirewallLocal),
            (FW_PROGRAM, Field::FirewallProgram),
            (FW_INTERFACE, Field::FirewallInterface),
            (FW_PORT, Field::FirewallPort),
        ],
        _ => &[],
    }
}
pub const SERVE_PASSWORD: Box2 = Box2 {
    x: 40,
    y: 215,
    w: 490,
    h: 40,
};
pub const SERVE_DISPLAY: Box2 = Box2 {
    x: 548,
    y: 215,
    w: 210,
    h: 40,
};
pub const SERVE_PRIORITY: [(Box2, UpdatePriority, &str); 4] = [
    (
        Box2 {
            x: 190,
            y: 428,
            w: 150,
            h: 26,
        },
        UpdatePriority::Whole,
        "WHOLE",
    ),
    (
        Box2 {
            x: 348,
            y: 428,
            w: 125,
            h: 26,
        },
        UpdatePriority::Center,
        "CENTER",
    ),
    (
        Box2 {
            x: 481,
            y: 428,
            w: 125,
            h: 26,
        },
        UpdatePriority::Mouse,
        "MOUSE",
    ),
    (
        Box2 {
            x: 614,
            y: 428,
            w: 144,
            h: 26,
        },
        UpdatePriority::Changes,
        "CHANGES",
    ),
];

/// The `--mouse` choices: when viewers are asked for relative motion.
pub const SERVE_MOUSE: [(Box2, MouseMode, &str); 3] = [
    (
        Box2 {
            x: 400,
            y: 280,
            w: 80,
            h: 36,
        },
        MouseMode::Auto,
        "AUTO",
    ),
    (
        Box2 {
            x: 488,
            y: 280,
            w: 131,
            h: 36,
        },
        MouseMode::Relative,
        "RELATIVE",
    ),
    (
        Box2 {
            x: 627,
            y: 280,
            w: 131,
            h: 36,
        },
        MouseMode::Absolute,
        "ABSOLUTE",
    ),
];
pub const LOCAL_ONLY: Box2 = Box2 {
    x: 40,
    y: 386,
    w: 196,
    h: 36,
};
pub const ALL_NETWORKS: Box2 = Box2 {
    x: 248,
    y: 386,
    w: 196,
    h: 36,
};
/// Clickable and draggable area of the served-size slider.
pub const SERVE_SCALE_SLIDER: Box2 = Box2 {
    x: 460,
    y: 386,
    w: 160,
    h: 36,
};
pub const SERVE_FULL_SIZE: Box2 = Box2 {
    x: 628,
    y: 386,
    w: 62,
    h: 36,
};
pub const SERVE_HALF_SIZE: Box2 = Box2 {
    x: 696,
    y: 386,
    w: 62,
    h: 36,
};
const SERVE_SLIDER_LEFT: usize = 468;
const SERVE_SLIDER_RIGHT: usize = 612;

/// The served-size scale at slider position `x`, in hundredths.
pub fn serve_scale_from_slider_x(x: usize) -> f32 {
    let fraction = (x.saturating_sub(SERVE_SLIDER_LEFT) as f32
        / (SERVE_SLIDER_RIGHT - SERVE_SLIDER_LEFT) as f32)
        .clamp(0.0, 1.0);
    normalize_serve_scale(MIN_SERVE_SCALE + fraction * (1.0 - MIN_SERVE_SCALE))
}

fn serve_slider_x(scale: f32) -> usize {
    let fraction = (normalize_serve_scale(scale) - MIN_SERVE_SCALE) / (1.0 - MIN_SERVE_SCALE);
    SERVE_SLIDER_LEFT
        + (fraction * (SERVE_SLIDER_RIGHT - SERVE_SLIDER_LEFT) as f32).round() as usize
}
const SERVER_STATUS: Box2 = Box2 {
    x: 40,
    y: 478,
    w: 718,
    h: 44,
};

#[allow(clippy::too_many_arguments)]
pub fn landing(
    canvas: &mut Canvas<'_>,
    config: &Config,
    state: &UiState,
    connecting: bool,
    server: &ServerView,
    helpers: &HelperRuntime,
    web: &WebRuntime,
    service: &ServiceView,
) {
    canvas.fill(
        Box2 {
            x: 0,
            y: 0,
            w: 800,
            h: 640,
        },
        BG,
    );
    canvas.fill(
        Box2 {
            x: 0,
            y: 0,
            w: 800,
            h: 8,
        },
        ACCENT,
    );
    canvas.text(40, 40, "TOPVNC", TEXT, 3);
    for (area, tab, label) in TABS {
        canvas.button(area, label, state.tab == tab);
    }
    canvas.button(
        TAB_MORE,
        "...",
        state.menu_open || MENU_TABS.iter().any(|(_, tab, _)| *tab == state.tab),
    );
    match state.tab {
        Tab::Connect => connect_tab(canvas, config, state, connecting),
        Tab::Server => server_tab(canvas, &config.serve, state, server),
        Tab::Web => web_tab(canvas, &config.serve, state, server, web),
        Tab::Work | Tab::Network | Tab::Firewall => {
            helper_tab(canvas, &config.helpers, state, helpers)
        }
        Tab::Service => service_tab(canvas, &config.serve, state, service),
    }
    if state.menu_open {
        for (area, tab, label) in MENU_TABS {
            canvas.button(area, label, state.tab == tab);
        }
    }
}

/// Preserve line breaks and wrap long commands without hiding their contents.
pub fn report_lines(text: &str) -> Vec<String> {
    text.lines()
        .flat_map(|line| {
            let clean: String = line
                .chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect();
            if clean.trim().is_empty() {
                vec![String::new()]
            } else {
                wrap(&clean, 57)
            }
        })
        .collect()
}

pub fn report_rows(tab: Tab) -> usize {
    match tab {
        Tab::Firewall => 6,
        Tab::Work => 12,
        _ => 15,
    }
}

fn helper_tab(
    canvas: &mut Canvas<'_>,
    form: &HelperForm,
    state: &UiState,
    helpers: &HelperRuntime,
) {
    let helper = state.tab.helper().expect("helper tab");
    let enabled = cfg!(windows) && !helpers.busy();
    let field = |canvas: &mut Canvas<'_>, area, value: &str, placeholder, focus| {
        canvas.field(area, value, placeholder, state.focus == Some(focus), false);
    };
    let output_y = match state.tab {
        Tab::Work => {
            canvas.text(42, 76, "START A WORK SERVER IN ITS OWN TERMINAL", MUTED, 2);
            canvas.label(40, 108, "LOCAL VPN IPV4");
            canvas.label(548, 108, "PORT");
            field(
                canvas,
                HOST,
                &form.work_host,
                "YOUR LOCAL VPN IP",
                Field::WorkHost,
            );
            field(canvas, PORT, &form.work_port, "5900", Field::WorkPort);
            canvas.text(
                40,
                192,
                "Start-TopVncWorkServer.cmd / target/debug/topvnc.exe",
                MUTED,
                1,
            );
            canvas.text(
                40,
                218,
                "ENTER THE PASSWORD IN THE SERVER TERMINAL.",
                TEXT,
                2,
            );
            canvas.text(
                40,
                244,
                "UNENCRYPTED VNC. KEEP YOUR TRUSTED PRIVATE VPN READY.",
                MUTED,
                2,
            );
            canvas.button(WORK_CHECK, "CHECK LAUNCHER", enabled);
            canvas.button(WORK_START, "START IN TERMINAL", false);
            280
        }
        Tab::Network => {
            canvas.text(
                42,
                76,
                "INSPECT LOCAL LISTENERS AND FIREWALL POLICY",
                MUTED,
                2,
            );
            canvas.label(40, 108, "LISTENER PORT");
            field(
                canvas,
                NETWORK_PORT,
                &form.network_port,
                "5900",
                Field::NetworkPort,
            );
            canvas.text(276, 137, "Test-TopVncNetwork.ps1", MUTED, 1);
            canvas.text(
                40,
                188,
                "READ ONLY / NO PEER PROBE / NO NETWORK CHANGES",
                MUTED,
                2,
            );
            canvas.button(
                HELPER_RUN,
                if helpers.busy() {
                    "RUNNING..."
                } else {
                    "RUN DIAGNOSTICS"
                },
                enabled,
            );
            220
        }
        Tab::Firewall => {
            canvas.text(
                42,
                76,
                "MANAGE A RULE FOR ONE PRIVATE NETWORK PEER",
                MUTED,
                2,
            );
            canvas.label(40, 108, "PEER IPV4");
            canvas.label(408, 108, "LOCAL IPV4");
            field(
                canvas,
                FW_PEER,
                &form.peer,
                "OTHER COMPUTER",
                Field::FirewallPeer,
            );
            field(
                canvas,
                FW_LOCAL,
                &form.local,
                "THIS COMPUTER",
                Field::FirewallLocal,
            );
            canvas.label(40, 178, "SERVER EXECUTABLE (ABSOLUTE .EXE PATH)");
            field(
                canvas,
                FW_PROGRAM,
                &form.program,
                "C:\\TopVNC\\topvnc.exe",
                Field::FirewallProgram,
            );
            canvas.label(40, 248, "INTERFACE ALIAS");
            canvas.label(408, 248, "FIREWALL PROFILE");
            field(
                canvas,
                FW_INTERFACE,
                &form.interface,
                "YOUR VPN INTERFACE",
                Field::FirewallInterface,
            );
            for (area, profile) in FW_PROFILES {
                canvas.button(area, profile, form.profile == profile);
            }
            canvas.label(40, 318, "TCP PORT");
            field(
                canvas,
                FW_PORT,
                &form.firewall_port,
                "5900",
                Field::FirewallPort,
            );
            canvas.text(
                276,
                343,
                "SET / RESET REQUEST ADMINISTRATOR APPROVAL.",
                MUTED,
                1,
            );
            canvas.text(
                276,
                361,
                "RESET REMOVES ONLY THIS EXACT TOPVNC RULE.",
                MUTED,
                1,
            );
            canvas.button(
                FW_PREVIEW,
                if helpers.busy() {
                    "RUNNING..."
                } else {
                    "PREVIEW RULE"
                },
                enabled,
            );
            canvas.button(FW_SET, "SET RULE", enabled);
            canvas.button(FW_RESET, "RESET RULE", enabled);
            398
        }
        _ => unreachable!(),
    };
    let report = helpers.report(helper);
    let area = Box2 {
        x: 40,
        y: output_y,
        w: 718,
        h: 524 - output_y,
    };
    canvas.fill(area, FIELD);
    canvas.frame(area, BORDER);
    let lines = report_lines(if cfg!(windows) {
        &report.text
    } else {
        crate::helpers::WINDOWS_ONLY
    });
    let rows = report_rows(state.tab);
    let pages = lines.len().div_ceil(rows).max(1);
    let page = report.page.min(pages - 1);
    for (index, line) in lines.iter().skip(page * rows).take(rows).enumerate() {
        canvas.text(
            52,
            output_y + 10 + index * 18,
            line,
            if report.failed { ERROR } else { TEXT },
            2,
        );
    }
    canvas.button(REPORT_PREV, "PREV", false);
    canvas.button(REPORT_NEXT, "NEXT", false);
    canvas.text(
        230,
        544,
        &format!(
            "PAGE {} / {}{}",
            page + 1,
            pages,
            if helpers.busy() {
                " / BUSY"
            } else if report.copied {
                " / COPIED"
            } else {
                ""
            }
        ),
        MUTED,
        1,
    );
    canvas.button(REPORT_COPY, "COPY REPORT", false);
}

fn transport_checkbox(canvas: &mut Canvas<'_>, area: Box2, unencrypted: bool) {
    canvas.fill(area, if unencrypted { ACCENT } else { FIELD });
    canvas.frame(area, BORDER);
    if unencrypted {
        canvas.text(area.x + 5, area.y + 4, "X", BG, 2);
    }
    canvas.text(
        area.x + area.w + 12,
        area.y + 4,
        UNENCRYPTED_LABEL,
        if unencrypted { ERROR } else { TEXT },
        2,
    );
}

fn connect_tab(canvas: &mut Canvas<'_>, config: &Config, state: &UiState, connecting: bool) {
    canvas.text(42, 76, "CONNECT TO A REMOTE DESKTOP", MUTED, 2);
    ultra_button(canvas, ULTRA_MODE, config.performance);
    canvas.label(40, 108, "SERVER ADDRESS");
    canvas.label(548, 108, "PORT");
    canvas.field(
        HOST,
        &config.host,
        "192.168.1.100",
        state.focus == Some(Field::Host),
        false,
    );
    canvas.field(
        PORT,
        &config.port,
        "5900",
        state.focus == Some(Field::Port),
        false,
    );
    canvas.label(40, 192, "VNC PASSWORD");
    canvas.field(
        PASSWORD,
        &config.password,
        "OPTIONAL",
        state.focus == Some(Field::Password),
        true,
    );
    canvas.fill(INSECURE, if config.allow_insecure { ACCENT } else { FIELD });
    canvas.frame(INSECURE, BORDER);
    if config.allow_insecure {
        canvas.text(45, 296, "X", BG, 2);
    }
    canvas.text(76, 296, "ALLOW NONE AUTHENTICATION", TEXT, 2);
    canvas.label(400, 258, "COMPRESSION");
    canvas.button(RAW, "RAW", config.compression == Compression::Raw);
    canvas.button(ZLIB, "ZLIB", config.compression == Compression::Zlib);
    // The label names the level, which `--quality` may set off the presets.
    canvas.label(550, 258, &format!("TIGHT JPEG Q{}", config.jpeg_quality));
    for (area, level, name) in JPEG_PRESETS {
        canvas.button(
            area,
            name,
            config.compression == Compression::Tight && config.jpeg_quality == level,
        );
    }
    transport_checkbox(canvas, UNENCRYPTED_TRANSPORT, config.tls.unencrypted);
    canvas.text(
        400,
        331,
        if config.tls.unencrypted {
            "UNENCRYPTED: USE A SEPARATELY SECURED TUNNEL."
        } else {
            "TLS: CERTIFICATE AND HOST NAME VERIFIED."
        },
        if config.tls.unencrypted { ERROR } else { MUTED },
        1,
    );
    if !config.tls.unencrypted {
        let trust = match &config.tls.ca {
            Some(path) => trust_path_label("TRUST: ", path, canvas.width.saturating_sub(400) / 6),
            None => "TRUST: AUTO USER CONFIG / PUBLIC ROOTS".into(),
        };
        canvas.text(400, 345, &trust, MUTED, 1);
    }
    canvas.label(40, 362, "WINDOW SIZE");
    canvas.button(FIT, "FIT", config.window_mode == WindowMode::Fit);
    canvas.button(NATIVE, "NATIVE", config.window_mode == WindowMode::Native);
    canvas.button(CUSTOM, "CUSTOM", config.window_mode == WindowMode::Custom);
    canvas.field(
        SIZE,
        &config.window_size,
        "1280x720",
        state.focus == Some(Field::WindowSize),
        false,
    );
    canvas.label(40, 456, "FRAME LIMIT");
    canvas.label(420, 456, "SCALING");
    canvas.button(
        FPS60,
        "60 FPS",
        config.fps == 60 && config.performance == PerformanceMode::Standard,
    );
    canvas.button(
        FPS120,
        "120 FPS",
        config.fps == 120 && config.performance == PerformanceMode::Standard,
    );
    canvas.button(
        FPS_NO_LIMIT,
        "NO LIMIT",
        config.presentation_interval().is_zero(),
    );
    canvas.button(SMOOTH, "SMOOTH", config.quality == Quality::Smooth);
    canvas.button(SHARP, "SHARP", config.quality == Quality::Sharp);
    if let Some(error) = &state.error {
        status_message(canvas, error, ERROR);
    } else {
        canvas.text(
            40,
            537,
            config.tls.label(),
            if config.tls.unencrypted { ERROR } else { MUTED },
            2,
        );
    }
    canvas.button(
        CONNECT,
        if connecting {
            "CONNECTING..."
        } else {
            "CONNECT"
        },
        true,
    );
}

/// The Server tab line under the transport checkbox: which certificate TLS
/// hosting will use, or how to provide one.
fn tls_credentials_hint(tls: &topvnc::transport::TlsOptions) -> String {
    if tls.unencrypted {
        return "UNENCRYPTED. ONLY 8 PASSWORD CHARACTERS ARE USED.".into();
    }
    match (&tls.cert, &tls.key) {
        (Some(cert), Some(_)) => {
            let name = cert
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            format!("TLS CERT: {name}")
        }
        _ => "TLS NEEDS --tls-cert/--tls-key OR PEMS IN certs.local".into(),
    }
}

fn server_tab(canvas: &mut Canvas<'_>, form: &ServeForm, state: &UiState, server: &ServerView) {
    canvas.text(42, 76, "SHARE THIS DESKTOP OVER VNC", MUTED, 2);
    ultra_button(canvas, ULTRA_MODE, form.performance);
    canvas.label(40, 108, "LISTEN ADDRESS");
    canvas.label(548, 108, "PORT");
    canvas.field(
        HOST,
        &form.host,
        LOCAL_ONLY_HOST,
        state.focus == Some(Field::ServeHost),
        false,
    );
    canvas.field(
        PORT,
        &form.port,
        "5900",
        state.focus == Some(Field::ServePort),
        false,
    );
    canvas.label(40, 192, "SERVER PASSWORD");
    canvas.field(
        SERVE_PASSWORD,
        &form.password,
        if form.allow_insecure {
            "NONE"
        } else {
            "REQUIRED"
        },
        state.focus == Some(Field::ServePassword),
        true,
    );
    canvas.fill(INSECURE, if form.allow_insecure { ACCENT } else { FIELD });
    canvas.frame(INSECURE, BORDER);
    if form.allow_insecure {
        canvas.text(45, 296, "X", BG, 2);
    }
    canvas.text(76, 296, "ALLOW NONE AUTHENTICATION", TEXT, 2);
    // A click cycles through the main display, each display, and all.
    canvas.label(548, 192, "DISPLAY");
    canvas.text(640, 196, "CLICK TO CHANGE", MUTED, 1);
    canvas.button(
        SERVE_DISPLAY,
        &display_choice_label(form.display, server.displays.as_deref()),
        false,
    );
    canvas.text(
        SERVE_DISPLAY.x + SERVE_DISPLAY.w - 22,
        SERVE_DISPLAY.y + 13,
        ">",
        MUTED,
        2,
    );
    // Auto asks for relative motion while a game hides the cursor; macOS
    // hosts cannot tell, so they need Relative for mouse look.
    canvas.label(400, 258, "GAME MOUSE");
    for (area, mode, name) in SERVE_MOUSE {
        canvas.button(area, name, form.mouse == mode);
    }
    transport_checkbox(canvas, SERVE_UNENCRYPTED_TRANSPORT, form.tls.unencrypted);
    let tls_hint = tls_credentials_hint(&form.tls);
    canvas.text(
        400,
        331,
        &tls_hint,
        if form.tls.unencrypted { ERROR } else { MUTED },
        1,
    );
    canvas.label(40, 362, "LISTEN ON");
    canvas.button(
        LOCAL_ONLY,
        "THIS PC ONLY",
        form.host.trim() == LOCAL_ONLY_HOST,
    );
    canvas.button(
        ALL_NETWORKS,
        "ALL NETWORKS",
        form.host.trim() == ALL_NETWORKS_HOST,
    );
    canvas.label(460, 362, "SERVED SIZE");
    let scale = normalize_serve_scale(form.scale);
    canvas.text(698, 362, &format!("{scale:.2}X"), TEXT, 2);
    let track_y = SERVE_SCALE_SLIDER.y + 15;
    canvas.fill(
        Box2 {
            x: SERVE_SLIDER_LEFT,
            y: track_y,
            w: SERVE_SLIDER_RIGHT - SERVE_SLIDER_LEFT,
            h: 6,
        },
        BORDER,
    );
    let thumb = serve_slider_x(scale);
    canvas.fill(
        Box2 {
            x: SERVE_SLIDER_LEFT,
            y: track_y,
            w: thumb - SERVE_SLIDER_LEFT,
            h: 6,
        },
        ACCENT,
    );
    canvas.fill(
        Box2 {
            x: thumb.saturating_sub(6),
            y: SERVE_SCALE_SLIDER.y + 5,
            w: 12,
            h: 26,
        },
        ACCENT,
    );
    canvas.button(SERVE_FULL_SIZE, "FULL", scale == 1.0);
    canvas.button(SERVE_HALF_SIZE, "HALF", scale == 0.5);

    canvas.label(40, 434, "PRIORITY");
    for (area, priority, name) in SERVE_PRIORITY {
        canvas.button(area, name, form.priority == priority);
    }
    canvas.label(40, 456, "STATUS");
    canvas.fill(SERVER_STATUS, PANEL);
    canvas.frame(SERVER_STATUS, BORDER);
    let serving = matches!(server.phase, ServerPhase::Serving { .. });
    let view_only = matches!(
        server.phase,
        ServerPhase::Serving {
            view_only: true,
            ..
        }
    );
    canvas.fill(
        Box2 {
            x: SERVER_STATUS.x + 14,
            y: SERVER_STATUS.y + 17,
            w: 10,
            h: 10,
        },
        match (serving, view_only) {
            (true, true) => ERROR,
            (true, false) => ACCENT,
            _ => MUTED,
        },
    );
    let text_y = SERVER_STATUS.y + 15;
    let status = match &server.phase {
        ServerPhase::Stopped => stopped_status(server.permissions),
        ServerPhase::Starting => "STARTING CAPTURE...".to_string(),
        ServerPhase::Stopping => "STOPPING...".to_string(),
        ServerPhase::Serving {
            address,
            width,
            height,
            connections,
            view_only,
            ..
        } => {
            let viewers = match connections {
                1 => "1 VIEWER".to_string(),
                count => format!("{count} VIEWERS"),
            };
            let right = SERVER_STATUS.x + SERVER_STATUS.w - 12;
            canvas.text(right - viewers.len() * 12, text_y, &viewers, TEXT, 2);
            let room = (SERVER_STATUS.w - 48) / 12 - viewers.len() - 2;
            let mode = if *view_only { "VIEW ONLY" } else { "SERVING" };
            let status = format!("{mode} {width}X{height} ON {address}");
            status.chars().take(room).collect()
        }
    };
    canvas.text(
        SERVER_STATUS.x + 34,
        text_y,
        &status,
        if serving { TEXT } else { MUTED },
        2,
    );

    if let Some(error) = &state.error {
        status_message(canvas, error, ERROR);
    } else if let ServerPhase::Serving {
        authenticated: false,
        ..
    } = server.phase
    {
        canvas.text(
            40,
            537,
            "NO AUTHENTICATION: ANY VIEWER CAN CONTROL THIS PC",
            ERROR,
            2,
        );
    } else if view_only {
        canvas.text(
            40,
            537,
            "VIEW ONLY: ALLOW ACCESSIBILITY ACCESS FOR REMOTE INPUT",
            ERROR,
            2,
        );
    } else if let Some(message) = &server.message {
        status_message(canvas, message, MUTED);
    } else {
        canvas.text(
            40,
            537,
            if form.tls.unencrypted {
                "TCP / UNENCRYPTED (EXPLICIT)"
            } else {
                "TLS 1.3 / ENCRYPTED TRANSPORT"
            },
            if form.tls.unencrypted { ERROR } else { MUTED },
            2,
        );
    }
    match server.phase {
        ServerPhase::Stopped => canvas.button(CONNECT, "START SERVER", true),
        ServerPhase::Starting => canvas.button(CONNECT, "STARTING...", true),
        ServerPhase::Serving { .. } => canvas.button(CONNECT, "STOP SERVER", false),
        ServerPhase::Stopping => canvas.button(CONNECT, "STOPPING...", false),
    }
}

/// The SERVICE tab's status line and indicator color.
fn service_status_line(service: &ServiceView) -> (String, u32) {
    if let Some(error) = &service.status_error {
        return (
            error.to_uppercase(),
            if cfg!(windows) { ERROR } else { MUTED },
        );
    }
    let address = service
        .status
        .address
        .as_deref()
        .unwrap_or("UNKNOWN ADDRESS");
    match service.status.state {
        ServiceState::NotInstalled => ("NOT INSTALLED".into(), MUTED),
        ServiceState::Stopped => (format!("STOPPED / SET TO SERVE {address}"), WARN),
        ServiceState::Starting => ("STARTING...".into(), WARN),
        ServiceState::Running => (format!("RUNNING ON {address}"), ACCENT),
        ServiceState::Stopping => ("STOPPING...".into(), WARN),
    }
}

/// The Server tab settings the service would be installed with.
fn service_settings_line(form: &ServeForm) -> String {
    format!(
        "{}:{} / {} / {}",
        form.host.trim(),
        form.port.trim(),
        if form.tls.unencrypted {
            "UNENCRYPTED"
        } else {
            "TLS"
        },
        display_choice_label(form.display, None)
    )
}

/// The installer's report, wrapped to the report box.
fn service_report_lines(report: &str) -> Vec<String> {
    report
        .lines()
        .flat_map(|line| wrap(line, SERVICE_REPORT_CHARS))
        .take(SERVICE_REPORT_ROWS)
        .collect()
}

fn service_tab(canvas: &mut Canvas<'_>, form: &ServeForm, state: &UiState, service: &ServiceView) {
    canvas.text(
        42,
        76,
        "SERVE THE LOCK SCREEN AS A WINDOWS SERVICE",
        MUTED,
        2,
    );
    canvas.label(40, 108, "SERVICE STATUS");
    canvas.fill(SERVICE_STATUS, PANEL);
    canvas.frame(SERVICE_STATUS, BORDER);
    let (status, color) = service_status_line(service);
    canvas.fill(
        Box2 {
            x: SERVICE_STATUS.x + 14,
            y: SERVICE_STATUS.y + 17,
            w: 10,
            h: 10,
        },
        color,
    );
    let room = (SERVICE_STATUS.w - 46) / 12;
    let status: String = status.chars().take(room).collect();
    canvas.text(
        SERVICE_STATUS.x + 34,
        SERVICE_STATUS.y + 15,
        &status,
        TEXT,
        2,
    );

    canvas.label(40, 192, "SERVER PASSWORD");
    canvas.field(
        SERVICE_PASSWORD,
        &form.password,
        "REQUIRED",
        state.focus == Some(Field::ServicePassword),
        true,
    );
    canvas.label(548, 192, "CTRL+ALT+DEL");
    let (sas, sas_color) = if !cfg!(windows) {
        ("-", MUTED)
    } else if service.sas_allowed {
        ("ALLOWED", ACCENT)
    } else {
        ("OFF BY POLICY", WARN)
    };
    canvas.text(548, 228, sas, sas_color, 2);

    canvas.label(40, 276, "FROM THE SERVER TAB");
    canvas.text(40, 300, &service_settings_line(form), TEXT, 2);
    let mut notes = vec![
        ("INSTALL AND REMOVE ASK FOR WINDOWS ADMINISTRATOR APPROVAL. ONLY SYSTEM CAN READ THE STORED PASSWORD.".to_string(), MUTED),
        ("VIEWERS ENTER THIS VNC PASSWORD, THEN UNLOCK WINDOWS WITH ITS OWN PASSWORD OR PIN.".to_string(), MUTED),
    ];
    if cfg!(windows) && !service.sas_allowed {
        notes.push((
            "CTRL+ALT+DEL NEEDS THE POLICY \"SOFTWARE SECURE ATTENTION SEQUENCE\" SET TO SERVICES."
                .into(),
            WARN,
        ));
    }
    if !service.log_path.is_empty() {
        notes.push((format!("LOG: {}", service.log_path), MUTED));
    }
    for (index, (note, color)) in notes.iter().enumerate() {
        canvas.text(40, 330 + index * 14, note, *color, 1);
    }

    canvas.fill(SERVICE_REPORT, FIELD);
    canvas.frame(SERVICE_REPORT, BORDER);
    let (report, report_color) = if service.report.is_empty() {
        (
            "INSTALL COPIES TOPVNC TO PROGRAM FILES AND RUNS IT AS SYSTEM, STARTING WITH WINDOWS."
                .to_string(),
            MUTED,
        )
    } else {
        (
            service.report.clone(),
            if service.failed { ERROR } else { TEXT },
        )
    };
    for (index, line) in service_report_lines(&report).iter().enumerate() {
        canvas.text(
            SERVICE_REPORT.x + 12,
            SERVICE_REPORT.y + 10 + index * 10,
            line,
            report_color,
            1,
        );
    }

    if let Some(error) = &state.error {
        status_message(canvas, error, ERROR);
    }
    let busy = service.busy;
    canvas.button(
        SERVICE_INSTALL,
        if busy == Some(ServiceAction::Install) {
            "WAITING..."
        } else {
            "INSTALL SERVICE"
        },
        cfg!(windows)
            && busy.is_none()
            && service.status_error.is_none()
            && service.status.state == ServiceState::NotInstalled,
    );
    canvas.button(
        SERVICE_REMOVE,
        if busy == Some(ServiceAction::Remove) {
            "WAITING..."
        } else {
            "REMOVE SERVICE"
        },
        false,
    );
}

pub const WEB_PASSWORD: Box2 = Box2 {
    x: 40,
    y: 130,
    w: 420,
    h: 40,
};
/// The status rows, clickable to choose the output shown below them.
pub const WEB_ROWS: [(Box2, Row); 3] = [
    (
        Box2 {
            x: 40,
            y: 192,
            w: 420,
            h: 44,
        },
        Row::Server,
    ),
    (
        Box2 {
            x: 40,
            y: 242,
            w: 420,
            h: 44,
        },
        Row::Tunnel,
    ),
    (
        Box2 {
            x: 40,
            y: 292,
            w: 420,
            h: 44,
        },
        Row::Gateway,
    ),
];
pub const WEB_START: Box2 = Box2 {
    x: 40,
    y: 574,
    w: 420,
    h: 40,
};
pub const WEB_PAIR: Box2 = Box2 {
    x: 480,
    y: 574,
    w: 278,
    h: 40,
};
/// The right side: help, or the pairing QR code.
const WEB_PANEL: Box2 = Box2 {
    x: 480,
    y: 96,
    w: 278,
    h: 420,
};
/// Below the help text in the panel, while the app URL is known and no
/// pairing code is shown.
pub const WEB_COPY_URL: Box2 = Box2 {
    x: 480,
    y: 476,
    w: 278,
    h: 36,
};

/// Whether the WEB tab offers [`WEB_COPY_URL`]: the app URL to copy is known
/// and the panel is not showing pairing.
pub fn web_copy_url_shown(web: &WebRuntime) -> bool {
    web.app_origin().is_some() && !web.pairing_active()
}
const WEB_OUTPUT_Y: usize = 352;
const WEB_OUTPUT_ROWS: usize = 14;
/// Characters per small output line in the 420-pixel column.
const WEB_OUTPUT_CHARS: usize = 70;
const WARN: u32 = 0xf2c94c;

/// The output the WEB tab shows: the chosen row's, else the first failed
/// child's, else the gateway's once it runs, else the tunnel's.
pub fn web_output_row(state: &UiState, web: &WebRuntime) -> Row {
    state.web_row.unwrap_or_else(|| {
        [Row::Tunnel, Row::Gateway]
            .into_iter()
            .find(|row| matches!(web.row(*row), RowState::Failed(_)))
            .unwrap_or(if *web.row(Row::Gateway) == RowState::Stopped {
                Row::Tunnel
            } else {
                Row::Gateway
            })
    })
}

fn web_tab(
    canvas: &mut Canvas<'_>,
    form: &ServeForm,
    state: &UiState,
    server: &ServerView,
    web: &WebRuntime,
) {
    canvas.text(42, 76, "BROWSER ACCESS THROUGH CLOUDFLARE", MUTED, 2);
    canvas.label(40, 108, "VNC PASSWORD");
    canvas.field(
        WEB_PASSWORD,
        &form.password,
        "REQUIRED",
        state.focus == Some(Field::WebPassword),
        true,
    );
    let shown = web_output_row(state, web);
    for (area, row) in WEB_ROWS {
        let row_state = web.row(row);
        canvas.fill(area, PANEL);
        canvas.frame(area, if row == shown { ACCENT } else { BORDER });
        let (word, color) = match row_state {
            RowState::Stopped => ("STOPPED", BORDER),
            RowState::Waiting => ("WAITING", WARN),
            RowState::Starting => ("STARTING", WARN),
            RowState::Ready => ("READY", ACCENT),
            RowState::Stopping => ("STOPPING", WARN),
            RowState::Failed(_) => ("FAILED", ERROR),
        };
        canvas.fill(
            Box2 {
                x: area.x + 12,
                y: area.y + 9,
                w: 14,
                h: 14,
            },
            color,
        );
        canvas.text(area.x + 38, area.y + 9, row.label(), TEXT, 2);
        canvas.text(
            area.x + 148,
            area.y + 9,
            word,
            if matches!(row_state, RowState::Failed(_)) {
                ERROR
            } else {
                MUTED
            },
            2,
        );
        let detail = match row_state {
            RowState::Failed(reason) => Some(reason.clone()),
            _ => web.detail(row),
        };
        if let Some(line) =
            detail.and_then(|detail| wrap(&detail, (area.w - 50) / 6).into_iter().next())
        {
            canvas.text(area.x + 38, area.y + 30, &line, MUTED, 1);
        }
    }
    canvas.label(40, WEB_OUTPUT_Y, &format!("{} OUTPUT", shown.label()));
    let output: Vec<String> = match shown {
        Row::Server => server.message.iter().cloned().collect(),
        row => web.output(row),
    };
    let lines: Vec<String> = output
        .iter()
        .flat_map(|line| wrap(line, WEB_OUTPUT_CHARS))
        .collect();
    if lines.is_empty() {
        canvas.text(40, WEB_OUTPUT_Y + 24, "NOTHING YET", MUTED, 1);
    }
    let first = lines.len().saturating_sub(WEB_OUTPUT_ROWS);
    for (index, line) in lines[first..].iter().enumerate() {
        canvas.text(40, WEB_OUTPUT_Y + 24 + index * 10, line, TEXT, 1);
    }
    web_panel(canvas, web);
    if let Some(error) = &state.error {
        status_message(canvas, error, ERROR);
    } else if let Some(notice) = &state.notice {
        status_message(canvas, notice, TEXT);
    } else if let Some(message) = web.message() {
        status_message(canvas, message, TEXT);
    }
    let (start, active) = if web.is_idle() {
        ("START BROWSER ACCESS", true)
    } else if web.is_stopping() {
        ("STOPPING...", false)
    } else {
        ("STOP BROWSER ACCESS", false)
    };
    canvas.button(WEB_START, start, active);
    canvas.button(
        WEB_PAIR,
        if web.pairing_active() {
            "CANCEL PAIRING"
        } else {
            "PAIR A BROWSER"
        },
        false,
    );
}

fn web_panel(canvas: &mut Canvas<'_>, web: &WebRuntime) {
    let panel = WEB_PANEL;
    let small = |canvas: &mut Canvas<'_>, y: &mut usize, text: &str, color| {
        for line in wrap(text, panel.w / 6) {
            canvas.text(panel.x, *y, &line, color, 1);
            *y += 10;
        }
    };
    if let Some(code) = web.pairing() {
        // Dark modules on a light square with a four-module quiet zone, the
        // contrast phone cameras expect.
        let side = code.width + 8;
        let module = (panel.w / side).clamp(1, 6);
        let size = side * module;
        let left = panel.x + (panel.w.saturating_sub(size)) / 2;
        canvas.fill(
            Box2 {
                x: left,
                y: panel.y,
                w: size,
                h: size,
            },
            0xffffff,
        );
        for y in 0..code.width {
            for x in 0..code.width {
                if code.dark(x, y) {
                    canvas.fill(
                        Box2 {
                            x: left + (x + 4) * module,
                            y: panel.y + (y + 4) * module,
                            w: module,
                            h: module,
                        },
                        0x000000,
                    );
                }
            }
        }
        let mut y = panel.y + size + 10;
        if let Some(fingerprint) = web.fingerprint() {
            canvas.text(panel.x, y, &format!("KEY {fingerprint}"), TEXT, 2);
            y += 22;
        }
        let minutes = code.minutes_left(std::time::Instant::now());
        canvas.text(
            panel.x,
            y,
            &format!("{minutes} MIN LEFT, ONE USE"),
            MUTED,
            2,
        );
        y += 24;
        small(
            canvas,
            &mut y,
            "SIGN IN TO THE APP URL ON THE PHONE FIRST, THEN SCAN THIS CODE AND CHECK THAT THE PHONE SHOWS THE SAME KEY. SHOW IT ONLY ON THIS SCREEN.",
            MUTED,
        );
        return;
    }
    let mut y = panel.y;
    if web.pairing_active() {
        canvas.text(panel.x, y, "PAIRING", TEXT, 2);
        y += 24;
        small(
            canvas,
            &mut y,
            "THE QR CODE APPEARS HERE WHEN THE GATEWAY IS READY.",
            MUTED,
        );
        return;
    }
    canvas.text(panel.x, y, "HOW IT WORKS", TEXT, 2);
    y += 24;
    small(
        canvas,
        &mut y,
        "START RUNS THIS DESKTOP SERVER ON LOOPBACK WITH YOUR PASSWORD, THEN THE CLOUDFLARE TUNNEL, THEN THE WEB GATEWAY. STOP, OR CLOSING TOPVNC, ENDS ALL THREE.",
        MUTED,
    );
    y += 10;
    if let Some(origin) = web.app_origin() {
        canvas.text(panel.x, y, "APP URL", TEXT, 2);
        y += 22;
        small(canvas, &mut y, origin, ACCENT);
        y += 10;
    }
    small(
        canvas,
        &mut y,
        "SETTINGS: GATEWAY/CLOUDFLARE/GATEWAY.LOCAL.TOML. FIRST-TIME SETUP: DOCS/CLOUDFLARE-GATEWAY.MD.",
        MUTED,
    );
    if !cfg!(windows) {
        y += 10;
        small(canvas, &mut y, "NOT YET TESTED ON THIS PLATFORM.", ERROR);
    }
    if web_copy_url_shown(web) {
        canvas.button(WEB_COPY_URL, "COPY APP URL", false);
    }
}

fn stopped_status(permissions: Option<HostPermissions>) -> String {
    let answer = |allowed| if allowed { "YES" } else { "NO" };
    match permissions {
        Some(HostPermissions {
            screen_recording,
            accessibility,
        }) => format!(
            "STOPPED / SCREEN RECORDING: {} / ACCESSIBILITY: {}",
            answer(screen_recording),
            answer(accessibility)
        ),
        None if cfg!(any(windows, target_os = "macos")) => "STOPPED".into(),
        None => "STOPPED  /  WINDOWS AND MACOS HOSTS ONLY".into(),
    }
}

/// Characters per line of the message below the server status.
const MESSAGE_LINE: usize = 60;

/// Break `message` into lines of at most `width` characters, at spaces where
/// possible.
fn wrap(message: &str, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut line = String::new();
    for word in message.split_whitespace() {
        let mut word = word.to_string();
        while word.chars().count() > width {
            if !line.is_empty() {
                lines.push(std::mem::take(&mut line));
            }
            let rest = word.split_off(
                word.char_indices()
                    .nth(width)
                    .map_or(word.len(), |(at, _)| at),
            );
            lines.push(std::mem::replace(&mut word, rest));
        }
        if !line.is_empty() && line.chars().count() + 1 + word.chars().count() > width {
            lines.push(std::mem::take(&mut line));
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(&word);
    }
    if !line.is_empty() {
        lines.push(line);
    }
    lines
}

/// The message below the server status: one large line, two when it does
/// not fit, or small text for long instructions such as permission errors.
fn status_message(canvas: &mut Canvas<'_>, message: &str, color: u32) {
    let large = wrap(message, MESSAGE_LINE);
    match large.as_slice() {
        [line] => canvas.text(40, 537, line, color, 2),
        [first, second] => {
            canvas.text(40, 527, first, color, 2);
            canvas.text(40, 546, second, color, 2);
        }
        _ => {
            for (index, line) in wrap(message, MESSAGE_LINE * 2).iter().take(4).enumerate() {
                canvas.text(40, 525 + index * 10, line, color, 1);
            }
        }
    }
}

/// The on-screen buttons of the closed F8 panel: APPS, only while the host
/// `offers_apps`, and the settings. They are in the order of the panel's
/// tabs, so that a double click does not also change the tab.
pub fn session_buttons(scale: f32, offers_apps: bool) -> (Option<Box2>, Box2) {
    let scale = scale.clamp(0.5, 2.0);
    let scaled = |length: f32| (length * scale).round() as usize;
    let first = Box2 {
        x: 12,
        y: 12,
        w: scaled(80.0),
        h: scaled(36.0),
    };
    let apps = offers_apps.then_some(first);
    let settings = Box2 {
        x: apps.map_or(first.x, |apps| apps.x + apps.w + scaled(8.0)),
        w: scaled(150.0),
        ..first
    };
    (apps, settings)
}
/// The F8 panel's tabs.
pub const SESSION_APPS: Box2 = Box2 {
    x: 24,
    y: 20,
    w: 72,
    h: 32,
};
pub const SESSION_SETTINGS: Box2 = Box2 {
    x: 104,
    y: 20,
    w: 120,
    h: 32,
};
/// The CLOSE button of an F8 panel, which is wider while it lists windows.
pub fn close_session_panel(panel: Box2) -> Box2 {
    Box2 {
        x: panel.x + panel.w - 100,
        y: 20,
        w: 84,
        h: 32,
    }
}
pub const LIVE_SERVE_SLIDER: Box2 = Box2 {
    x: 24,
    y: 196,
    w: 392,
    h: 40,
};

pub fn live_serve_percent_from_x(x: usize) -> u8 {
    let offset = x
        .saturating_sub(SLIDER_LEFT)
        .min(SLIDER_RIGHT - SLIDER_LEFT);
    25 + ((offset * 75 + (SLIDER_RIGHT - SLIDER_LEFT) / 2) / (SLIDER_RIGHT - SLIDER_LEFT)) as u8
}

pub const LIVE_FIT: Box2 = Box2 {
    x: 24,
    y: 98,
    w: 96,
    h: 38,
};
pub const LIVE_NATIVE: Box2 = Box2 {
    x: 128,
    y: 98,
    w: 136,
    h: 38,
};
pub const LIVE_FULLSCREEN: Box2 = Box2 {
    x: 272,
    y: 98,
    w: 144,
    h: 38,
};
/// The row of host display buttons: one per display, then ALL.
const LIVE_DISPLAY_ROW: Box2 = Box2 {
    x: 118,
    y: 142,
    w: 298,
    h: 28,
};
const LIVE_DISPLAY_ALL_WIDTH: usize = 56;
const LIVE_DISPLAY_GAP: usize = 6;
/// The most display buttons the row shows.
const LIVE_DISPLAY_BUTTONS: u8 = 8;

/// The F8 host display buttons: each area and the display it requests,
/// numbered from 1, or 0 for all displays.
pub fn live_display_buttons(displays: ServedDisplays) -> Vec<(Box2, u8)> {
    let shown = displays.count.clamp(1, LIVE_DISPLAY_BUTTONS);
    let all_x = LIVE_DISPLAY_ROW.x + LIVE_DISPLAY_ROW.w - LIVE_DISPLAY_ALL_WIDTH;
    let width = ((all_x - LIVE_DISPLAY_ROW.x) / usize::from(shown) - LIVE_DISPLAY_GAP).min(44);
    let button = |x, w| Box2 {
        x,
        w,
        ..LIVE_DISPLAY_ROW
    };
    (1..=shown)
        .map(|number| {
            let x = LIVE_DISPLAY_ROW.x + usize::from(number - 1) * (width + LIVE_DISPLAY_GAP);
            (button(x, width), number)
        })
        .chain([(button(all_x, LIVE_DISPLAY_ALL_WIDTH), 0)])
        .collect()
}

/// The display the F8 button at (`x`, `y`) requests.
pub fn live_display_choice(displays: ServedDisplays, x: usize, y: usize) -> Option<u8> {
    live_display_buttons(displays)
        .into_iter()
        .find(|(area, _)| area.contains(x, y))
        .map(|(_, display)| display)
}
pub const LIVE_60: Box2 = Box2 {
    x: 24,
    y: 270,
    w: 110,
    h: 38,
};
pub const LIVE_120: Box2 = Box2 {
    x: 146,
    y: 270,
    w: 124,
    h: 38,
};
pub const LIVE_NO_LIMIT: Box2 = Box2 {
    x: 282,
    y: 270,
    w: 134,
    h: 38,
};
pub const LIVE_SMOOTH: Box2 = Box2 {
    x: 24,
    y: 340,
    w: 190,
    h: 38,
};
pub const LIVE_SHARP: Box2 = Box2 {
    x: 226,
    y: 340,
    w: 190,
    h: 38,
};
pub const LIVE_MOUSE_AUTO: Box2 = Box2 {
    x: 24,
    y: 410,
    w: 120,
    h: 38,
};
pub const LIVE_MOUSE_OFF: Box2 = Box2 {
    x: 152,
    y: 410,
    w: 62,
    h: 38,
};
/// Windows viewers share this row between the zoom and Windows-key switches.
pub const LIVE_ZOOM_SHORTCUTS: Box2 = Box2 {
    x: 226,
    y: 410,
    w: if cfg!(windows) { 84 } else { 190 },
    h: 38,
};
/// Only Windows viewers take Windows-key shortcuts from the system.
pub const LIVE_WINDOWS_KEY: Option<Box2> = if cfg!(windows) {
    Some(Box2 {
        x: 318,
        y: 410,
        w: 98,
        h: 38,
    })
} else {
    None
};
pub const LIVE_WHOLE_UPDATE: Box2 = Box2 {
    x: 24,
    y: 480,
    w: 110,
    h: 38,
};
pub const LIVE_PROGRESSIVE: Box2 = Box2 {
    x: 146,
    y: 480,
    w: 158,
    h: 38,
};
pub const LIVE_ULTRA: Box2 = Box2 {
    x: 316,
    y: 480,
    w: 100,
    h: 38,
};
pub const SCALE_SLIDER: Box2 = Box2 {
    x: 24,
    y: 578,
    w: 392,
    h: 48,
};
pub const LIVE_MOTION_SMOOTH: Box2 = Box2 {
    x: 24,
    y: 524,
    w: 190,
    h: 24,
};
pub const LIVE_MOTION_IMMEDIATE: Box2 = Box2 {
    x: 226,
    y: 524,
    w: 190,
    h: 24,
};
pub const LIVE_SOUND: Box2 = Box2 {
    x: 24,
    y: 636,
    w: 190,
    h: 24,
};
pub const LIVE_MICROPHONE: Box2 = Box2 {
    x: 226,
    y: 636,
    w: 190,
    h: 24,
};
pub const LIVE_DEBUG: Box2 = Box2 {
    x: 24,
    y: 666,
    w: 132,
    h: 32,
};
pub const LIVE_CLIPBOARD: Box2 = Box2 {
    x: 160,
    y: 666,
    w: 120,
    h: 32,
};
pub const DISCONNECT: Box2 = Box2 {
    x: 284,
    y: 666,
    w: 132,
    h: 32,
};

/// The question about the host's sound, which leaves the rest of the window
/// to the remote computer.
#[derive(Clone, Copy)]
pub struct AudioPrompt {
    pub area: Box2,
    pub enable: Box2,
    pub keep_off: Box2,
}

/// Where the question is in a window of this size, or `None` when it does
/// not fit; F8 has the same switch.
pub fn audio_prompt((width, height): (usize, usize)) -> Option<AudioPrompt> {
    let (w, h) = (424, 100);
    if width < w + 16 || height < 2 * h {
        return None;
    }
    let area = Box2 {
        x: (width - w) / 2,
        y: height - h - 12,
        w,
        h,
    };
    let button = |x, w| Box2 {
        x: area.x + x,
        y: area.y + 54,
        w,
        h: 34,
    };
    Some(AudioPrompt {
        area,
        enable: button(16, 168),
        keep_off: button(200, 208),
    })
}

pub fn draw_audio_prompt(canvas: &mut Canvas<'_>, prompt: &AudioPrompt) {
    canvas.fill(prompt.area, BG);
    canvas.frame(prompt.area, ACCENT);
    let (x, y) = (prompt.area.x + 16, prompt.area.y + 14);
    canvas.text(x, y, "HEAR THE REMOTE COMPUTER?", TEXT, 2);
    canvas.text(
        x,
        y + 22,
        "YOUR MICROPHONE STAYS OFF. CHANGE BOTH IN F8.",
        MUTED,
        1,
    );
    canvas.button(prompt.enable, "ENABLE AUDIO", true);
    canvas.button(prompt.keep_off, "KEEP AUDIO OFF", false);
}

/// The badge shown for as long as the microphone is live, or `None` when the
/// window has no room for it; the title says so, too.
pub fn microphone_badge((width, height): (usize, usize)) -> Option<Box2> {
    let (w, h) = (124, 28);
    (width >= w + 24 && height >= h + 24).then(|| Box2 {
        x: width - w - 12,
        y: 12,
        w,
        h,
    })
}

pub fn draw_microphone_badge(canvas: &mut Canvas<'_>, area: Box2) {
    canvas.fill(area, ERROR);
    canvas.frame(area, TEXT);
    canvas.text(area.x + 9, area.y + 7, "MIC LIVE", BG, 2);
}
const SLIDER_LEFT: usize = 36;
const SLIDER_RIGHT: usize = 404;

pub fn scale_from_slider_x(x: usize) -> f32 {
    let fraction = (x.saturating_sub(SLIDER_LEFT) as f32 / (SLIDER_RIGHT - SLIDER_LEFT) as f32)
        .clamp(0.0, 1.0);
    0.5 + fraction * 1.5
}

fn slider_x(scale: f32) -> usize {
    SLIDER_LEFT
        + (((scale.clamp(0.5, 2.0) - 0.5) / 1.5) * (SLIDER_RIGHT - SLIDER_LEFT) as f32).round()
            as usize
}
pub const SETTINGS_PANEL: Box2 = Box2 {
    x: 8,
    y: 8,
    w: 424,
    h: 694,
};

fn ultra_button(canvas: &mut Canvas<'_>, area: Box2, performance: PerformanceMode) {
    let ultra = performance == PerformanceMode::Ultra;
    canvas.button(area, if ultra { "ULTRA: ON" } else { "ULTRA: OFF" }, ultra);
}

fn trust_path_label(prefix: &str, path: &std::path::Path, max_chars: usize) -> String {
    let path = path.to_string_lossy();
    let budget = max_chars.saturating_sub(prefix.len());
    if path.chars().count() <= budget {
        return format!("{prefix}{path}");
    }
    let start = path
        .char_indices()
        .rev()
        .take(budget.saturating_sub(3))
        .last()
        .map_or(path.len(), |(index, _)| index);
    format!("{prefix}...{}", &path[start..])
}

pub enum ViewerSecurity {
    Unencrypted,
    PublicRoots,
    Certificate(std::path::PathBuf),
}

pub fn overlay(
    canvas: &mut Canvas<'_>,
    config: &Config,
    open: bool,
    serve_scale: Option<u8>,
    serve_display: Option<ServedDisplays>,
    windows: &WindowPicker,
    security: &ViewerSecurity,
) {
    if !open {
        let text_scale = (2.0 * config.ui_scale).round().clamp(1.0, 4.0) as usize;
        let mut button = |area: Box2, label: &str, fill, frame, text| {
            canvas.fill(area, fill);
            canvas.frame(area, frame);
            canvas.text(
                area.x + area.w.saturating_sub(label.len() * 6 * text_scale) / 2,
                area.y + area.h.saturating_sub(7 * text_scale) / 2,
                label,
                text,
                text_scale,
            );
        };
        let (apps, settings) = session_buttons(config.ui_scale, windows.offered());
        if let Some(apps) = apps {
            button(apps, "APPS", ACCENT, ACCENT, BG);
        }
        button(settings, "F8 SETTINGS", PANEL, BORDER, TEXT);
        return;
    }
    let panel = windows.panel();
    canvas.fill(panel, BG);
    canvas.frame(panel, ACCENT);
    canvas.button(SESSION_APPS, "APPS", windows.is_open());
    canvas.button(SESSION_SETTINGS, "SETTINGS", !windows.is_open());
    canvas.button(close_session_panel(panel), "CLOSE", false);
    if windows.is_open() {
        windows.draw_list(canvas, serve_display);
        return;
    }
    let label_right = (SETTINGS_PANEL.x + SETTINGS_PANEL.w - 16).min(canvas.width);
    let (label, color) = match security {
        ViewerSecurity::Unencrypted => ("TCP / UNENCRYPTED".into(), ERROR),
        ViewerSecurity::PublicRoots => ("TLS 1.3 / PUBLIC ROOTS".into(), MUTED),
        ViewerSecurity::Certificate(path) => (
            trust_path_label(
                "TLS 1.3 / TRUST: ",
                path,
                label_right.saturating_sub(24) / 6,
            ),
            MUTED,
        ),
    };
    canvas.text(24, 60, &label, color, 1);
    canvas.text(24, 76, "WINDOW", ACCENT, 2);
    canvas.button(LIVE_FIT, "FIT", config.window_mode != WindowMode::Native);
    canvas.button(
        LIVE_NATIVE,
        "1:1 PIXELS",
        config.window_mode == WindowMode::Native,
    );
    canvas.button(LIVE_FULLSCREEN, "FULL SCREEN", false);
    // The host display is shared by every viewer, like the served size.
    canvas.text(24, LIVE_DISPLAY_ROW.y + 7, "DISPLAY", ACCENT, 2);
    match serve_display {
        Some(displays) => {
            for (area, display) in live_display_buttons(displays) {
                let label = match display {
                    0 => "ALL".to_string(),
                    number => number.to_string(),
                };
                // No display is served while an app window is.
                let served = windows.served().is_none() && display == displays.served;
                canvas.button(area, &label, served);
            }
        }
        // Older hosts, third-party servers, and macOS hosts do not offer it.
        None => canvas.text(
            LIVE_DISPLAY_ROW.x,
            LIVE_DISPLAY_ROW.y + 11,
            "NOT OFFERED BY THIS HOST",
            MUTED,
            1,
        ),
    }
    canvas.text(24, 178, "SERVED SIZE", ACCENT, 2);
    let color = if serve_scale.is_some() {
        ACCENT
    } else {
        BORDER
    };
    canvas.fill(
        Box2 {
            x: SLIDER_LEFT,
            y: 212,
            w: SLIDER_RIGHT - SLIDER_LEFT,
            h: 6,
        },
        BORDER,
    );
    if let Some(percent) = serve_scale {
        canvas.text(252, 178, &format!("{percent}% SHARED"), MUTED, 1);
        let thumb = SLIDER_LEFT
            + (usize::from(percent.clamp(25, 100) - 25) * (SLIDER_RIGHT - SLIDER_LEFT) + 37) / 75;
        canvas.fill(
            Box2 {
                x: SLIDER_LEFT,
                y: 212,
                w: thumb - SLIDER_LEFT,
                h: 6,
            },
            color,
        );
        canvas.fill(
            Box2 {
                x: thumb - 6,
                y: 204,
                w: 12,
                h: 22,
            },
            color,
        );
        canvas.text(24, 230, "25%", MUTED, 1);
        canvas.text(390, 230, "100%", MUTED, 1);
    } else {
        canvas.text(252, 178, "UNAVAILABLE", MUTED, 1);
        canvas.text(24, 230, "REQUIRES AN UPDATED TOPVNC HOST", MUTED, 1);
    }
    canvas.text(24, 246, "FRAME LIMIT", ACCENT, 2);
    canvas.button(
        LIVE_60,
        "60 FPS",
        config.fps == 60 && config.performance == PerformanceMode::Standard,
    );
    canvas.button(
        LIVE_120,
        "120 FPS",
        config.fps == 120 && config.performance == PerformanceMode::Standard,
    );
    canvas.button(
        LIVE_NO_LIMIT,
        "NO LIMIT",
        config.presentation_interval().is_zero(),
    );
    canvas.text(24, 316, "SCALING", ACCENT, 2);
    canvas.button(LIVE_SMOOTH, "SMOOTH", config.quality == Quality::Smooth);
    canvas.button(LIVE_SHARP, "SHARP", config.quality == Quality::Sharp);
    canvas.text(24, 386, "GAME MOUSE", ACCENT, 2);
    canvas.button(LIVE_MOUSE_AUTO, "AUTO LOCK", config.relative_mouse);
    canvas.button(LIVE_MOUSE_OFF, "OFF", !config.relative_mouse);
    if let Some(windows_key) = LIVE_WINDOWS_KEY {
        // Each switch is lit while its shortcuts are on.
        canvas.text(LIVE_ZOOM_SHORTCUTS.x, 386, "SHORTCUTS", ACCENT, 2);
        canvas.button(LIVE_ZOOM_SHORTCUTS, "ZOOM", config.zoom_shortcuts);
        canvas.button(windows_key, "WIN KEY", config.windows_key);
    } else {
        canvas.text(LIVE_ZOOM_SHORTCUTS.x, 386, "ZOOM SHORTCUTS", ACCENT, 2);
        canvas.button(
            LIVE_ZOOM_SHORTCUTS,
            if config.zoom_shortcuts { "ON" } else { "OFF" },
            config.zoom_shortcuts,
        );
    }
    canvas.text(24, 456, "PRESENT UPDATES", ACCENT, 2);
    canvas.button(LIVE_WHOLE_UPDATE, "WHOLE", config.upload_policy() == 0);
    canvas.button(LIVE_PROGRESSIVE, "PROGRESSIVE", config.upload_policy() == 1);
    canvas.button(LIVE_ULTRA, "ULTRA", config.upload_policy() == 2);
    canvas.button(
        LIVE_MOTION_SMOOTH,
        "SMOOTH MOTION",
        config.motion == MotionPresentation::Smooth,
    );
    canvas.button(
        LIVE_MOTION_IMMEDIATE,
        "IMMEDIATE",
        config.motion == MotionPresentation::Immediate,
    );
    canvas.text(24, 552, "F8 BUTTON SIZE", ACCENT, 2);
    canvas.text(330, 552, &format!("{:.2}X", config.ui_scale), TEXT, 2);
    let track_y = SCALE_SLIDER.y + 19;
    canvas.fill(
        Box2 {
            x: SLIDER_LEFT,
            y: track_y,
            w: SLIDER_RIGHT - SLIDER_LEFT,
            h: 6,
        },
        BORDER,
    );
    let thumb = slider_x(config.ui_scale);
    canvas.fill(
        Box2 {
            x: SLIDER_LEFT,
            y: track_y,
            w: thumb - SLIDER_LEFT,
            h: 6,
        },
        ACCENT,
    );
    canvas.fill(
        Box2 {
            x: thumb.saturating_sub(6),
            y: track_y - 10,
            w: 12,
            h: 26,
        },
        ACCENT,
    );
    canvas.text(24, track_y + 26, "0.5X", MUTED, 1);
    canvas.text(384, track_y + 26, "2X", MUTED, 1);
    canvas.button(
        LIVE_DEBUG,
        if config.debug {
            "DEBUG: ON"
        } else {
            "DEBUG: OFF"
        },
        config.debug,
    );
    if config.audio.offer.sound {
        canvas.button(LIVE_SOUND, "HOST AUDIO", config.audio.on.sound);
    } else {
        canvas.text(
            LIVE_SOUND.x,
            LIVE_SOUND.y + 8,
            "NO AUDIO FROM THIS HOST",
            MUTED,
            1,
        );
    }
    if config.audio.offer.microphone {
        let label = match (config.audio.on.microphone, config.audio.microphone_live) {
            (_, true) => "MIC: LIVE",
            (true, false) => "MIC: STARTING",
            (false, false) => "MIC: OFF",
        };
        canvas.button(LIVE_MICROPHONE, label, config.audio.on.microphone);
    } else {
        let y = LIVE_MICROPHONE.y + 8;
        canvas.text(
            LIVE_MICROPHONE.x,
            y,
            "HOST HAS NO VIRTUAL MICROPHONE",
            MUTED,
            1,
        );
    }
    // Lit while text is shared.
    canvas.button(LIVE_CLIPBOARD, "CLIPBOARD", config.clipboard);
    canvas.button(DISCONNECT, "DISCONNECT", false);
}

fn glyph(c: char) -> [u8; 7] {
    match c {
        'A' => [14, 17, 17, 31, 17, 17, 17],
        'B' => [30, 17, 17, 30, 17, 17, 30],
        'C' => [14, 17, 16, 16, 16, 17, 14],
        'D' => [30, 17, 17, 17, 17, 17, 30],
        'E' => [31, 16, 16, 30, 16, 16, 31],
        'F' => [31, 16, 16, 30, 16, 16, 16],
        'G' => [14, 17, 16, 23, 17, 17, 14],
        'H' => [17, 17, 17, 31, 17, 17, 17],
        'I' => [31, 4, 4, 4, 4, 4, 31],
        'J' => [7, 2, 2, 2, 18, 18, 12],
        'K' => [17, 18, 20, 24, 20, 18, 17],
        'L' => [16, 16, 16, 16, 16, 16, 31],
        'M' => [17, 27, 21, 21, 17, 17, 17],
        'N' => [17, 25, 21, 19, 17, 17, 17],
        'O' => [14, 17, 17, 17, 17, 17, 14],
        'P' => [30, 17, 17, 30, 16, 16, 16],
        'Q' => [14, 17, 17, 17, 21, 18, 13],
        'R' => [30, 17, 17, 30, 20, 18, 17],
        'S' => [15, 16, 16, 14, 1, 1, 30],
        'T' => [31, 4, 4, 4, 4, 4, 4],
        'U' => [17, 17, 17, 17, 17, 17, 14],
        'V' => [17, 17, 17, 17, 17, 10, 4],
        'W' => [17, 17, 17, 21, 21, 21, 10],
        'X' => [17, 17, 10, 4, 10, 17, 17],
        'Y' => [17, 17, 10, 4, 4, 4, 4],
        'Z' => [31, 1, 2, 4, 8, 16, 31],
        '0' => [14, 17, 19, 21, 25, 17, 14],
        '1' => [4, 12, 4, 4, 4, 4, 14],
        '2' => [14, 17, 1, 2, 4, 8, 31],
        '3' => [30, 1, 1, 14, 1, 1, 30],
        '4' => [2, 6, 10, 18, 31, 2, 2],
        '5' => [31, 16, 16, 30, 1, 1, 30],
        '6' => [14, 16, 16, 30, 17, 17, 14],
        '7' => [31, 1, 2, 4, 8, 8, 8],
        '8' => [14, 17, 17, 14, 17, 17, 14],
        '9' => [14, 17, 17, 15, 1, 1, 14],
        '%' => [24, 25, 2, 4, 8, 19, 3],
        '.' => [0, 0, 0, 0, 0, 12, 12],
        ':' => [0, 12, 12, 0, 12, 12, 0],
        // Window titles use typographic characters.
        '-' | '–' | '—' => [0, 0, 0, 31, 0, 0, 0],
        '|' => [4, 4, 4, 4, 4, 4, 4],
        '#' => [10, 10, 31, 10, 31, 10, 10],
        '@' => [14, 17, 23, 21, 23, 16, 14],
        ';' => [0, 12, 12, 0, 12, 12, 8],
        '~' => [0, 0, 8, 21, 2, 0, 0],
        '•' | '·' => [0, 0, 0, 12, 12, 0, 0],
        '…' => [0, 0, 0, 0, 0, 21, 21],
        '_' => [0, 0, 0, 0, 0, 0, 31],
        '/' => [1, 1, 2, 4, 8, 16, 16],
        '\\' => [16, 16, 8, 4, 2, 1, 1],
        '[' => [14, 8, 8, 8, 8, 8, 14],
        ']' => [14, 2, 2, 2, 2, 2, 14],
        '(' => [2, 4, 8, 8, 8, 4, 2],
        ')' => [8, 4, 2, 2, 2, 4, 8],
        '*' => [0, 21, 14, 31, 14, 21, 0],
        '!' => [4, 4, 4, 4, 4, 0, 4],
        '?' => [14, 17, 1, 2, 4, 0, 4],
        '=' => [0, 31, 0, 31, 0, 0, 0],
        ',' => [0, 0, 0, 0, 12, 12, 8],
        '+' => [0, 4, 4, 31, 4, 4, 0],
        '&' => [12, 18, 20, 8, 21, 18, 13],
        '\'' | '‘' | '’' => [4, 4, 8, 0, 0, 0, 0],
        '"' | '“' | '”' => [10, 10, 0, 0, 0, 0, 0],
        '<' => [2, 4, 8, 16, 8, 4, 2],
        '>' | '→' => [8, 4, 2, 1, 2, 4, 8],
        ' ' => [0; 7],
        _ => [31, 17, 21, 21, 21, 17, 31],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trust_label_keeps_the_certificate_filename_visible() {
        let path =
            std::path::Path::new("profiles/vnc-consulting/สำนักงาน/certs.local/office-pc.pem");
        let label = trust_path_label("TRUST: ", path, 36);
        assert!(label.starts_with("TRUST: ..."));
        assert!(label.ends_with("office-pc.pem"));
        assert_eq!(label.chars().count(), 36);
    }

    #[test]
    fn ultra_overrides_pacing_and_preserves_user_settings_and_security() {
        assert_eq!(Config::default().motion, MotionPresentation::Smooth);
        let mut config = Config {
            fps: 60,
            progressive: true,
            ..Config::default()
        };
        let interval = config.presentation_interval();
        assert_eq!(config.upload_policy(), 1);
        config.performance = PerformanceMode::Ultra;
        assert_eq!(config.presentation_interval(), std::time::Duration::ZERO);
        assert_eq!(config.upload_policy(), 2);
        assert_eq!(config.fps, 60);
        assert!(!config.allow_insecure);
        config.performance = PerformanceMode::Standard;
        assert_eq!(config.presentation_interval(), interval);
        assert_eq!(config.upload_policy(), 1);

        let form = ServeForm {
            performance: PerformanceMode::Ultra,
            ..ServeForm::default()
        };
        assert!(form.request().is_err());
        let form = ServeForm {
            password: "secret".into(),
            ..form
        };
        assert_eq!(form.request().unwrap().performance, PerformanceMode::Ultra);
        assert!(!form.request().unwrap().allow_insecure);
        const {
            assert!(LIVE_WHOLE_UPDATE.x + LIVE_WHOLE_UPDATE.w < LIVE_PROGRESSIVE.x);
            assert!(LIVE_PROGRESSIVE.x + LIVE_PROGRESSIVE.w < LIVE_ULTRA.x);
            assert!(LIVE_ULTRA.x + LIVE_ULTRA.w <= SETTINGS_PANEL.x + SETTINGS_PANEL.w);
            assert!(LIVE_ULTRA.y + LIVE_ULTRA.h < LIVE_MOTION_SMOOTH.y);
            assert!(LIVE_MOTION_SMOOTH.y + LIVE_MOTION_SMOOTH.h < 552);
            assert!(LIVE_MOTION_SMOOTH.x + LIVE_MOTION_SMOOTH.w < LIVE_MOTION_IMMEDIATE.x);
        }
    }

    #[test]
    fn the_audio_question_and_badge_fit_or_are_left_out() {
        for size in [(440, 200), (1280, 720), (3840, 2160)] {
            let AudioPrompt {
                area,
                enable,
                keep_off,
            } = audio_prompt(size).unwrap();
            assert!(area.x + area.w <= size.0 && area.y + area.h <= size.1);
            for (button, name) in [(enable, "ENABLE AUDIO"), (keep_off, "KEEP AUDIO OFF")] {
                assert!(12 + name.len() * 12 <= button.w, "{name} overflows");
                assert!(button.x + button.w < area.x + area.w);
                assert!(button.y + button.h < area.y + area.h);
            }
            assert!(enable.x + enable.w < keep_off.x);
            assert!(!area.contains(size.0 / 2, 0));
            let badge = microphone_badge(size).unwrap();
            assert!(badge.x + badge.w <= size.0);
            assert!(badge.y + badge.h < area.y);
        }
        assert!(audio_prompt((400, 720)).is_none());
        assert!(audio_prompt((1280, 150)).is_none());
        assert!(microphone_badge((100, 100)).is_none());
        assert!(Config::default().audio.on.is_empty());
    }

    #[test]
    fn server_priority_buttons_fit_and_reach_the_host_request() {
        let mut form = ServeForm {
            password: "secret".into(),
            ..ServeForm::default()
        };
        for (area, priority, name) in SERVE_PRIORITY {
            assert!(12 + name.len() * 12 <= area.w);
            assert!(area.y + area.h <= 456);
            form.priority = priority;
            assert_eq!(form.request().unwrap().priority, priority);
        }
        for pair in SERVE_PRIORITY.windows(2) {
            assert!(pair[0].0.x + pair[0].0.w < pair[1].0.x);
        }
        const { assert!(LIVE_PROGRESSIVE.y + LIVE_PROGRESSIVE.h < SCALE_SLIDER.y) };
        const { assert!(DISCONNECT.y + DISCONNECT.h <= SETTINGS_PANEL.y + SETTINGS_PANEL.h) };
        assert!(!Config::default().progressive);
    }

    #[test]
    fn web_tab_layout_and_shared_password() {
        let tabs = [TAB_CONNECT, TAB_SERVER, TAB_WEB, TAB_MORE];
        for pair in tabs.windows(2) {
            assert!(pair[0].x + pair[0].w < pair[1].x);
        }
        for (area, _, _) in MENU_TABS {
            assert!(area.x + area.w <= 800);
        }
        for pair in WEB_ROWS.windows(2) {
            assert!(pair[0].0.y + pair[0].0.h < pair[1].0.y);
        }
        assert!(WEB_ROWS[2].0.y + WEB_ROWS[2].0.h < WEB_OUTPUT_Y);
        const { assert!(WEB_OUTPUT_Y + 24 + WEB_OUTPUT_ROWS * 10 < 525) };
        const { assert!(WEB_PANEL.x > WEB_PASSWORD.x + WEB_PASSWORD.w) };
        const { assert!(WEB_PANEL.y + WEB_PANEL.h < 525) };
        const { assert!(WEB_START.x + WEB_START.w < WEB_PAIR.x) };
        const { assert!(WEB_COPY_URL.y >= WEB_PANEL.y) };
        const { assert!(WEB_COPY_URL.y + WEB_COPY_URL.h <= WEB_PANEL.y + WEB_PANEL.h) };

        // The WEB tab edits the Server tab's password; neither is saved.
        let mut state = UiState::default();
        let mut config = Config::default();
        state.switch_tab(Tab::Web);
        state.key(&mut config, KeyCode::Tab);
        assert_eq!(state.focus, Some(Field::WebPassword));
        state.character(&mut config, 'p');
        assert_eq!(config.serve.password, "p");
    }

    #[test]
    fn service_tab_layout_status_and_shared_password() {
        for pair in MENU_TABS.windows(2) {
            assert!(pair[0].0.y + pair[0].0.h <= pair[1].0.y);
        }
        const { assert!(SERVICE_STATUS.y + SERVICE_STATUS.h < SERVICE_PASSWORD.y) };
        const { assert!(SERVICE_PASSWORD.x + SERVICE_PASSWORD.w < 548) };
        // Four notes fit between the settings line and the report.
        const { assert!(330 + 4 * 14 <= SERVICE_REPORT.y) };
        const {
            assert!(
                SERVICE_REPORT.y + 10 + SERVICE_REPORT_ROWS * 10
                    <= SERVICE_REPORT.y + SERVICE_REPORT.h
            )
        };
        const { assert!(SERVICE_REPORT.y + SERVICE_REPORT.h < 525) };
        const { assert!(12 + SERVICE_REPORT_CHARS * 6 <= SERVICE_REPORT.w) };
        const { assert!(SERVICE_INSTALL.x + SERVICE_INSTALL.w < SERVICE_REMOVE.x) };
        const { assert!(SERVICE_REMOVE.x + SERVICE_REMOVE.w <= 758) };

        // The SERVICE tab edits the Server tab's password; neither is saved.
        let mut state = UiState::default();
        let mut config = Config::default();
        state.switch_tab(Tab::Service);
        state.key(&mut config, KeyCode::Tab);
        assert_eq!(state.focus, Some(Field::ServicePassword));
        state.character(&mut config, 'p');
        assert_eq!(config.serve.password, "p");

        let mut service = ServiceView::default();
        assert_eq!(service_status_line(&service).0, "NOT INSTALLED");
        service.status = ServiceStatus {
            state: ServiceState::Running,
            address: Some("127.0.0.1:5900".into()),
            unencrypted: true,
        };
        assert_eq!(
            service_status_line(&service),
            ("RUNNING ON 127.0.0.1:5900".into(), ACCENT)
        );
        service.status_error = Some("could not read".into());
        assert_eq!(service_status_line(&service).0, "COULD NOT READ");
        assert_eq!(
            service_settings_line(&ServeForm::default()),
            "127.0.0.1:5900 / TLS / MAIN"
        );
        let report = format!("Installed.\n{}", "word ".repeat(400));
        let lines = service_report_lines(&report);
        assert_eq!(lines[0], "Installed.");
        assert_eq!(lines.len(), SERVICE_REPORT_ROWS);
        assert!(
            lines
                .iter()
                .all(|line| line.chars().count() <= SERVICE_REPORT_CHARS)
        );
    }

    #[test]
    fn helper_tabs_keep_field_focus_and_values_separate() {
        let mut state = UiState::default();
        let mut config = Config::default();
        for tab in [Tab::Work, Tab::Network, Tab::Firewall] {
            state.switch_tab(tab);
            assert_eq!(state.focus, None);
            for &expected in tab.fields() {
                state.key(&mut config, KeyCode::Tab);
                assert_eq!(state.focus, Some(expected));
            }
            state.key(&mut config, KeyCode::Tab);
            assert_eq!(state.focus, Some(tab.fields()[0]));
        }
        state.switch_tab(Tab::Network);
        state.key(&mut config, KeyCode::Tab);
        state.character(&mut config, '1');
        assert_eq!(config.helpers.network_port, "59001");
        assert_eq!(config.helpers.work_port, "5900");
        assert_eq!(config.helpers.firewall_port, "5900");
        assert_eq!(config.port, "5900");
    }

    #[test]
    fn reports_preserve_blank_lines_and_page_long_unicode_commands() {
        let text = format!("Status\n\n{}\nLast line", "é".repeat(400));
        let lines = report_lines(&text);
        assert_eq!(&lines[..2], &["Status", ""]);
        assert_eq!(lines.last().unwrap(), "Last line");
        assert!(lines.iter().all(|line| line.chars().count() <= 57));
        assert_eq!(lines[2..lines.len() - 1].concat(), "é".repeat(400));
        assert!(lines.len() > report_rows(Tab::Firewall));
    }

    #[test]
    fn validates_connection_values() {
        let mut config = Config::default();
        assert!(config.address().is_err());
        config.host = "localhost".into();
        assert_eq!(config.address().unwrap(), "localhost:5900");
        config.port = "0".into();
        assert!(config.address().is_err());
        config.port = "5900".into();
        config.window_mode = WindowMode::Custom;
        config.window_size = "99999x2".into();
        assert!(config.address().is_err());
        config.window_size = "8192x8192".into();
        assert!(config.address().is_err());
    }

    #[test]
    fn tab_skips_removed_username_and_f8_hitbox_scales() {
        let mut state = UiState::default();
        let mut config = Config::default();
        for expected in [Field::Host, Field::Port, Field::Password, Field::WindowSize] {
            state.key(&mut config, KeyCode::Tab);
            assert!(state.focus == Some(expected));
        }
        let (_, small) = session_buttons(0.5, false);
        let (_, large) = session_buttons(2.0, false);
        assert!(large.w > small.w && large.h > small.h);
        assert!(!small.contains(large.x + large.w - 1, large.y + large.h - 1));
        assert!(large.contains(large.x + large.w - 1, large.y + large.h - 1));
        // The APPS button is there only if offered, and moves the other one.
        for scale in [0.5, 1.0, 1.3, 2.0] {
            let (none, alone) = session_buttons(scale, false);
            assert!(none.is_none());
            let (apps, settings) = session_buttons(scale, true);
            let apps = apps.unwrap();
            assert_eq!((apps.x, apps.y, apps.h), (alone.x, alone.y, alone.h));
            assert!(apps.x + apps.w < settings.x);
            let text_scale = (2.0 * scale).round() as usize;
            assert!("APPS".len() * 6 * text_scale <= apps.w, "{scale}");
        }
        // At the usual size, a double click stays in the tab it opened.
        let (apps, settings) = session_buttons(1.0, true);
        let apps = apps.unwrap();
        assert!(apps.x + apps.w <= SESSION_SETTINGS.x);
        assert!(settings.x >= SESSION_APPS.x + SESSION_APPS.w);
        assert_eq!(scale_from_slider_x(0), 0.5);
        assert_eq!(scale_from_slider_x(usize::MAX), 2.0);
        assert!((scale_from_slider_x((SLIDER_LEFT + SLIDER_RIGHT) / 2) - 1.25).abs() < 0.01);
    }

    #[test]
    fn server_tab_cycles_its_own_fields_and_switching_clears_focus() {
        let mut state = UiState::default();
        let mut config = Config::default();
        state.key(&mut config, KeyCode::Tab);
        state.switch_tab(Tab::Server);
        assert_eq!(state.focus, None);
        for expected in [
            Field::ServeHost,
            Field::ServePort,
            Field::ServePassword,
            Field::ServeHost,
        ] {
            state.key(&mut config, KeyCode::Tab);
            assert_eq!(state.focus, Some(expected));
        }
        state.key(&mut config, KeyCode::Tab);
        state.character(&mut config, '7');
        assert_eq!(config.serve.port, "59007");
        assert_eq!(config.port, "5900");
    }

    #[test]
    fn server_messages_wrap_at_spaces_and_split_long_words() {
        assert_eq!(wrap("ONE TWO THREE", 7), ["ONE TWO", "THREE"]);
        assert_eq!(wrap("  ", 7), Vec::<String>::new());
        assert_eq!(wrap("ABCDEFGHIJ KL", 4), ["ABCD", "EFGH", "IJ", "KL"]);
        assert_eq!(wrap("é😀é😀é", 2), ["é😀", "é😀", "é"]);
        let message = "Screen Recording access is required. Allow TopVNC in System Settings → \
                       Privacy & Security → Screen & System Audio Recording, then relaunch it";
        assert!(wrap(message, MESSAGE_LINE * 2).len() <= 4);
        // The plaintext-server error stays in the large two-line form.
        assert!(wrap(topvnc::transport::PLAINTEXT_SERVER, MESSAGE_LINE).len() <= 2);
    }

    #[test]
    fn stopped_status_reports_host_permissions() {
        let permissions = |screen_recording, accessibility| {
            Some(HostPermissions {
                screen_recording,
                accessibility,
            })
        };
        let status = stopped_status(permissions(true, false));
        assert_eq!(
            status,
            "STOPPED / SCREEN RECORDING: YES / ACCESSIBILITY: NO"
        );
        // It fits the status panel next to the indicator.
        assert!(status.len() <= (SERVER_STATUS.w - 46) / 12);
        assert!(stopped_status(None).starts_with("STOPPED"));
    }

    #[test]
    fn serve_form_requires_a_password_unless_none_is_explicit() {
        let mut form = ServeForm::default();
        assert!(form.request().is_err());
        form.allow_insecure = true;
        let request = form.request().unwrap();
        assert_eq!(request.address, "127.0.0.1:5900");
        assert_eq!(
            (request.password, request.display),
            (None, DisplaySelection::Primary)
        );
        form.password = "secret".into();
        assert_eq!(form.request().unwrap().password.as_deref(), Some("secret"));
        form.display = DisplaySelection::All;
        assert_eq!(form.request().unwrap().display, DisplaySelection::All);
        form.host = "::".into();
        assert!(form.request().is_err());
        form.host = "[::]".into();
        assert_eq!(form.request().unwrap().address, "[::]:5900");
        form.port = "0".into();
        assert!(form.request().is_err());
    }

    fn attached(rects: &[(i32, i32, i32, i32)]) -> Vec<DisplayArea> {
        rects
            .iter()
            .enumerate()
            .map(|(index, &(left, top, right, bottom))| DisplayArea {
                name: format!("\\\\.\\DISPLAY{}", index + 1),
                rect: Rect::new(left, top, right, bottom),
                primary: (left, top) == (0, 0),
            })
            .collect()
    }

    #[test]
    fn display_button_cycles_through_listed_displays_and_all() {
        let displays = attached(&[(0, 0, 3440, 1440), (3440, 0, 4880, 2560)]);
        let mut selection = DisplaySelection::Primary;
        let mut seen = Vec::new();
        for _ in 0..4 {
            selection = next_display(selection, Some(&displays), true);
            seen.push(selection);
        }
        assert_eq!(
            seen,
            [
                DisplaySelection::Number(1),
                DisplaySelection::Number(2),
                DisplaySelection::All,
                DisplaySelection::Primary,
            ]
        );
        // Hosts that cannot span displays skip ALL, as does a single display.
        assert_eq!(
            next_display(DisplaySelection::Number(2), Some(&displays), false),
            DisplaySelection::Primary
        );
        assert_eq!(
            next_display(DisplaySelection::Number(1), Some(&displays[..1]), true),
            DisplaySelection::Primary
        );
        // A display that was unplugged moves on to the main display.
        assert_eq!(
            next_display(DisplaySelection::Number(5), Some(&displays), false),
            DisplaySelection::Primary
        );
        // Unlisted displays still offer a few numbers.
        assert_eq!(
            next_display(DisplaySelection::Number(3), None, true),
            DisplaySelection::Number(4)
        );
        assert_eq!(
            next_display(DisplaySelection::Number(4), None, true),
            DisplaySelection::Primary
        );
        assert_eq!(
            next_display(DisplaySelection::Primary, Some(&[]), true),
            DisplaySelection::Primary
        );
    }

    #[test]
    fn display_button_labels_name_the_choice_and_fit_the_button() {
        let displays = attached(&[(0, 0, 3440, 1440), (3440, 0, 4880, 2560)]);
        let listed = Some(displays.as_slice());
        let cases = [
            (DisplaySelection::Primary, listed, "MAIN 3440X1440"),
            (DisplaySelection::Number(2), listed, "2: 1440X2560"),
            (DisplaySelection::Number(16), listed, "16: NOT FOUND"),
            (DisplaySelection::All, listed, "ALL 4880X2560"),
            (DisplaySelection::Primary, None, "MAIN"),
            (DisplaySelection::Number(3), None, "DISPLAY 3"),
        ];
        for (selection, displays, expected) in cases {
            let label = display_choice_label(selection, displays);
            assert_eq!(label, expected);
            // Text starts 12 pixels in and leaves room for the arrow.
            assert!(12 + label.len() * 12 <= SERVE_DISPLAY.w - 22, "{label}");
        }
        let wide = attached(&[
            (0, 0, 3840, 2160),
            (3840, 0, 7680, 2160),
            (7680, 0, 11520, 2160),
        ]);
        assert_eq!(
            display_choice_label(DisplaySelection::All, Some(&wide)),
            "ALL: TOO LARGE"
        );
    }

    #[test]
    fn f8_display_buttons_fit_the_row_and_map_clicks() {
        for count in 1..=topvnc::MAX_SERVED_DISPLAYS {
            let displays = ServedDisplays { served: 1, count };
            let buttons = live_display_buttons(displays);
            assert_eq!(
                buttons.len(),
                usize::from(count.min(LIVE_DISPLAY_BUTTONS)) + 1
            );
            assert_eq!(buttons.last().unwrap().1, 0);
            for (area, display) in &buttons {
                // Glyphs advance 12 pixels; the last has no trailing gap.
                let label = if *display == 0 {
                    3
                } else {
                    display.to_string().len()
                };
                assert!(12 + label * 12 - 2 <= area.w, "{count} displays: {display}");
                assert!(area.x >= LIVE_DISPLAY_ROW.x);
                assert!(area.x + area.w <= LIVE_FULLSCREEN.x + LIVE_FULLSCREEN.w);
                let (x, y) = (area.x + area.w / 2, area.y + area.h / 2);
                assert_eq!(live_display_choice(displays, x, y), Some(*display));
            }
            for pair in buttons.windows(2) {
                assert!(pair[0].0.x + pair[0].0.w < pair[1].0.x);
            }
        }
        let displays = ServedDisplays {
            served: 0,
            count: 2,
        };
        assert_eq!(live_display_choice(displays, 24, 140), None);
        // The window row above keeps its labels inside its buttons.
        for (area, name) in [
            (LIVE_FIT, "FIT"),
            (LIVE_NATIVE, "1:1 PIXELS"),
            (LIVE_FULLSCREEN, "FULL SCREEN"),
        ] {
            assert!(12 + name.len() * 12 <= area.w, "{name} overflows");
            assert!(area.y + area.h < LIVE_DISPLAY_ROW.y);
        }
        // Sound has its own row between the button size and the last one.
        for (area, name) in [
            (LIVE_SOUND, "HOST AUDIO"),
            (LIVE_MICROPHONE, "MIC: STARTING"),
        ] {
            assert!(12 + name.len() * 12 <= area.w, "{name} overflows");
            assert!(area.y > SCALE_SLIDER.y + SCALE_SLIDER.h);
            assert!(area.y + area.h < LIVE_DEBUG.y);
        }
        const { assert!(LIVE_SOUND.x + LIVE_SOUND.w < LIVE_MICROPHONE.x) };
        // The last row holds three buttons side by side.
        let last = [
            (LIVE_DEBUG, "DEBUG: OFF"),
            (LIVE_CLIPBOARD, "CLIPBOARD"),
            (DISCONNECT, "DISCONNECT"),
        ];
        for (area, name) in last {
            assert!(12 + name.len() * 12 <= area.w, "{name} overflows");
        }
        for pair in last.windows(2) {
            assert!(pair[0].0.x + pair[0].0.w < pair[1].0.x);
        }
        const { assert!(DISCONNECT.x + DISCONNECT.w <= LIVE_FULLSCREEN.x + LIVE_FULLSCREEN.w) };
        // The served size is below.
        const { assert!(LIVE_DISPLAY_ROW.y + LIVE_DISPLAY_ROW.h < 178) };
        // "DISPLAY" ends before the first button.
        const { assert!(24 + "DISPLAY".len() * 12 < LIVE_DISPLAY_ROW.x) };
    }

    #[test]
    fn f8_tabs_and_close_fit_the_panel() {
        let close = close_session_panel(SETTINGS_PANEL);
        for (area, label) in [
            (SESSION_APPS, "APPS"),
            (SESSION_SETTINGS, "SETTINGS"),
            (close, "CLOSE"),
        ] {
            assert!(12 + label.len() * 12 <= area.w, "{label} overflows");
            assert!(area.y + area.h < 60);
        }
        const { assert!(SESSION_APPS.x + SESSION_APPS.w < SESSION_SETTINGS.x) };
        assert!(SESSION_SETTINGS.x + SESSION_SETTINGS.w < close.x);
        assert!(close.x + close.w < SETTINGS_PANEL.x + SETTINGS_PANEL.w);
    }

    #[test]
    fn serve_scale_follows_the_slider_in_hundredths() {
        assert_eq!(serve_scale_from_slider_x(0), MIN_SERVE_SCALE);
        assert_eq!(
            serve_scale_from_slider_x(SERVE_SLIDER_LEFT),
            MIN_SERVE_SCALE
        );
        assert_eq!(serve_scale_from_slider_x(SERVE_SLIDER_RIGHT), 1.0);
        assert_eq!(serve_scale_from_slider_x(800), 1.0);
        for scale in [0.25, 0.5, 0.73, 1.0] {
            let at = serve_scale_from_slider_x(serve_slider_x(scale));
            assert!((at - scale).abs() <= 0.01, "{scale} came back as {at}");
        }
        // Each slider pixel lands on a hundredth.
        for x in SERVE_SLIDER_LEFT..=SERVE_SLIDER_RIGHT {
            let scale = serve_scale_from_slider_x(x);
            assert_eq!((scale * 100.0).round() / 100.0, scale);
        }
        // Requests carry the normalized scale.
        let mut form = ServeForm {
            allow_insecure: true,
            scale: 0.4999,
            ..ServeForm::default()
        };
        assert_eq!(form.request().unwrap().scale, 0.5);
        form.scale = 7.0;
        assert_eq!(form.request().unwrap().scale, 1.0);
    }

    #[test]
    fn serve_requests_carry_the_mouse_mode() {
        let mut form = ServeForm {
            allow_insecure: true,
            ..ServeForm::default()
        };
        assert_eq!(form.request().unwrap().mouse, MouseMode::Auto);
        for (_, mode, _) in SERVE_MOUSE {
            form.mouse = mode;
            assert_eq!(form.request().unwrap().mouse, mode);
        }
    }

    #[test]
    fn jpeg_presets_cover_the_default_and_stay_in_rfb_range() {
        let levels = JPEG_PRESETS.map(|(_, level, _)| level);
        assert!(levels.contains(&DEFAULT_JPEG_QUALITY));
        assert!(levels.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(levels.iter().all(|level| *level <= 9));
    }

    /// A folder holding one certificate and key, as `certs.local` would.
    fn cert_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("topvnc-ui-pem-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("server.pem"),
            "-----BEGIN CERTIFICATE-----
AAAA
-----END CERTIFICATE-----
",
        )
        .unwrap();
        std::fs::write(
            dir.join("server-key.pem"),
            "-----BEGIN PRIVATE KEY-----
KKKK
-----END PRIVATE KEY-----
",
        )
        .unwrap();
        dir
    }

    #[test]
    fn plain_tcp_toggles_whether_detected_certificates_are_used() {
        let dir = cert_dir("toggle");
        let (cert, key) = (
            Some(dir.join("server.pem")),
            Some(dir.join("server-key.pem")),
        );
        let mut form = ServeForm {
            allow_insecure: true,
            ..ServeForm::default()
        };
        assert!(form.detect_tls(&dir).is_some());
        assert_eq!((&form.tls.cert, &form.tls.key), (&cert, &key));
        form.toggle_unencrypted();
        assert!(form.tls.unencrypted);
        assert_eq!((&form.tls.cert, &form.tls.key), (&None, &None));
        assert!(form.request().unwrap().tls.server().unwrap().is_none());
        form.toggle_unencrypted();
        assert!(!form.tls.unencrypted);
        assert_eq!((&form.tls.cert, &form.tls.key), (&cert, &key));

        // Launched with --unencrypted: found, not used until unticked.
        let mut plain = ServeForm::default();
        plain.tls.unencrypted = true;
        assert!(plain.detect_tls(&dir).is_some());
        assert_eq!((&plain.tls.cert, &plain.tls.key), (&None, &None));
        plain.toggle_unencrypted();
        assert_eq!((&plain.tls.cert, &plain.tls.key), (&cert, &key));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn explicit_certificates_are_never_replaced_or_dropped() {
        let dir = cert_dir("explicit");
        let mut given = ServeForm::default();
        given.tls.cert = Some("mine.pem".into());
        assert_eq!(given.detect_tls(&dir), None);
        assert_eq!((given.tls.key, given.detected_tls), (None, None));
        let mut given = ServeForm::default();
        given.tls.cert = Some("mine.pem".into());
        given.tls.key = Some("mine-key.pem".into());
        // Detected elsewhere, but these were typed: plain TCP keeps the conflict.
        given.detected_tls = Some((dir.join("server.pem"), dir.join("server-key.pem")));
        given.toggle_unencrypted();
        assert_eq!(
            given.tls.cert.as_deref(),
            Some(std::path::Path::new("mine.pem"))
        );
        assert!(given.tls.server().is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn transport_forms_default_to_tls_and_accept_the_unencrypted_launch_flag() {
        let mut config = Config::default();
        crate::apply_viewer_arguments(&mut config, []).unwrap();
        assert!(!config.tls.unencrypted);
        assert!(!config.serve.tls.unencrypted);
        crate::apply_viewer_arguments(&mut config, ["--unencrypted".into()]).unwrap();
        assert!(config.tls.unencrypted);
        assert!(config.serve.tls.unencrypted);
        assert!(!config.allow_insecure);
        assert!(!config.serve.allow_insecure);
    }

    #[test]
    fn serve_requests_preserve_transport_and_tls_option_conflicts() {
        let mut form = ServeForm {
            password: "secret".into(),
            ..ServeForm::default()
        };
        assert!(!form.request().unwrap().tls.unencrypted);
        form.tls.unencrypted = true;
        let request = form.request().unwrap();
        assert!(request.tls.unencrypted);
        assert_eq!(request.password.as_deref(), Some("secret"));
        form.tls.cert = Some("host.pem".into());
        form.tls.key = Some("host.key".into());
        let request = form.request().unwrap();
        assert_eq!(request.tls, form.tls);
        assert!(
            request
                .tls
                .server()
                .unwrap_err()
                .to_string()
                .contains("TLS credentials")
        );

        let mut config = Config::default();
        crate::apply_viewer_arguments(
            &mut config,
            ["--tls-ca", "ca.pem", "--tls-server-name", "host"].map(String::from),
        )
        .unwrap();
        config.tls.unencrypted = true;
        assert!(
            config
                .tls
                .client("host")
                .err()
                .unwrap()
                .to_string()
                .contains("TLS trust options")
        );
        assert_eq!(
            config.tls.ca.as_deref(),
            Some(std::path::Path::new("ca.pem"))
        );
        assert_eq!(config.tls.server_name.as_deref(), Some("host"));
    }

    #[test]
    fn missing_host_credentials_hint_fits_the_error_area() {
        let error = ServeForm::default().tls.server().unwrap_err().to_string();
        assert!(error.contains("--tls-cert"));
        assert!(error.contains("--tls-key"));
        assert!(error.contains(UNENCRYPTED_LABEL));
        assert!(wrap(&error, MESSAGE_LINE).len() <= 2);
    }

    #[test]
    fn transport_controls_fit_between_authentication_and_window_rows() {
        for (transport, controls) in [
            (
                UNENCRYPTED_TRANSPORT,
                vec![
                    HOST,
                    PORT,
                    PASSWORD,
                    INSECURE,
                    RAW,
                    ZLIB,
                    JPEG_PRESETS[0].0,
                    JPEG_PRESETS[1].0,
                    JPEG_PRESETS[2].0,
                    FIT,
                    NATIVE,
                    CUSTOM,
                    SIZE,
                    FPS60,
                    FPS120,
                    FPS_NO_LIMIT,
                    SMOOTH,
                    SHARP,
                    CONNECT,
                ],
            ),
            (
                SERVE_UNENCRYPTED_TRANSPORT,
                vec![
                    HOST,
                    PORT,
                    SERVE_PASSWORD,
                    SERVE_DISPLAY,
                    INSECURE,
                    SERVE_MOUSE[0].0,
                    SERVE_MOUSE[1].0,
                    SERVE_MOUSE[2].0,
                    LOCAL_ONLY,
                    ALL_NETWORKS,
                    SERVE_SCALE_SLIDER,
                    SERVE_FULL_SIZE,
                    SERVE_HALF_SIZE,
                    SERVE_PRIORITY[0].0,
                    SERVE_PRIORITY[1].0,
                    SERVE_PRIORITY[2].0,
                    SERVE_PRIORITY[3].0,
                    SERVER_STATUS,
                    CONNECT,
                ],
            ),
        ] {
            let row = Box2 {
                w: PASSWORD.w,
                ..transport
            };
            for control in controls {
                assert!(
                    row.x + row.w <= control.x
                        || control.x + control.w <= row.x
                        || row.y + row.h <= control.y
                        || control.y + control.h <= row.y,
                    "transport row overlaps control at {}, {}",
                    control.x,
                    control.y
                );
            }
            assert!(transport.x + transport.w + 12 + UNENCRYPTED_LABEL.len() * 12 < 400);
            assert!(transport.y + transport.h < 362); // next section's labels
        }
    }

    #[test]
    fn new_button_rows_fit_their_labels_without_overlapping() {
        // Button text is 12 pixels per character after a 12-pixel inset.
        let rows: [&[(Box2, &str)]; 2] = [
            &[
                (RAW, "RAW"),
                (ZLIB, "ZLIB"),
                (JPEG_PRESETS[0].0, JPEG_PRESETS[0].2),
                (JPEG_PRESETS[1].0, JPEG_PRESETS[1].2),
                (JPEG_PRESETS[2].0, JPEG_PRESETS[2].2),
            ],
            &[
                (SERVE_MOUSE[0].0, SERVE_MOUSE[0].2),
                (SERVE_MOUSE[1].0, SERVE_MOUSE[1].2),
                (SERVE_MOUSE[2].0, SERVE_MOUSE[2].2),
            ],
        ];
        for row in rows {
            for (area, name) in row {
                assert!(12 + name.len() * 12 <= area.w, "{name} overflows");
                assert!(
                    area.x + area.w <= HOST.x + PASSWORD.w,
                    "{name} past the form"
                );
            }
            for pair in row.windows(2) {
                assert!(pair[0].0.x + pair[0].0.w < pair[1].0.x);
            }
        }
        // The Server tab's password and display share one row.
        assert_eq!(SERVE_PASSWORD.y, SERVE_DISPLAY.y);
        const { assert!(SERVE_PASSWORD.x + SERVE_PASSWORD.w < SERVE_DISPLAY.x) };
        // The mouse row stays clear of the authentication checkbox text.
        let checkbox_text_end = 76 + "ALLOW NONE AUTHENTICATION".len() * 12;
        assert!(checkbox_text_end < SERVE_MOUSE[0].0.x);
    }
}
