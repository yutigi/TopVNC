//! Shared RFB protocol and framebuffer code for TopVNC: the embedded server
//! and the native client's TCP session. The transport-independent client
//! protocol lives in `topvnc_rfb` and is re-exported here.

#![forbid(unsafe_code)]

pub use audio_hub::HostAudio;
use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use topvnc_rfb::messages::{
    continuous_updates_message, fence_message, update_request, vnc_auth_response as vnc_response,
};
use topvnc_rfb::protocol::*;
pub use topvnc_rfb::{
    AudioEncoder, AudioSet, BUTTON_BACK, BUTTON_FORWARD, BUTTON_LEFT, BUTTON_MIDDLE, BUTTON_RIGHT,
    BUTTON_WHEEL_DOWN, BUTTON_WHEEL_LEFT, BUTTON_WHEEL_RIGHT, BUTTON_WHEEL_UP, CaptureStatus,
    DamageRect, Encoding, Framebuffer, HostWindow, InputStatus, JitterBuffer,
    MAX_FRAMEBUFFER_DIMENSION, MAX_FRAMEBUFFER_PIXELS, MAX_HOST_WINDOWS, MAX_SERVED_DISPLAYS,
    MAX_WINDOW_PREVIEW_BYTES, MAX_WINDOW_PREVIEW_HEIGHT, MAX_WINDOW_PREVIEW_WIDTH,
    MICROPHONE_BLOCK_SAMPLES, SOUND_BLOCK_SAMPLES, Security, ServedDisplays, ServedWindow,
    ServerInfo, WindowPreview, WindowState, decode_sound, encoding_name, negotiate,
    negotiate_with_encoding, normalize_text, windows_line_endings,
};
use topvnc_rfb::{
    AudioRequest, ClipboardChannel, Decoded, InputState, MessageReader, RectDecoder, ServerMessage,
    WindowRequest, latin1_text, parse_audio_request, parse_window_request, sound_message,
    window_status_fields,
};

mod audio_hub;
mod listeners;
pub use listeners::{ListenerId, ListenerSecurity, ServerListeners};
pub mod presentation;
pub mod transport;
use transport::NativeStream;
mod tight;
use tight::TightSettings;
mod window_offer;
use audio_hub::AudioHub;
pub use window_offer::SourceRequest;
use window_offer::WindowOffer;

const SERVER_TILE_SIZE: usize = 64;
const SERVER_EVENT_QUEUE_CAPACITY: usize = 64;
const SERVER_SESSION_QUEUE_CAPACITY: usize = 64;
/// How long an incremental request without changes waits before it is
/// answered with an empty update. A change answers it immediately.
const SERVER_EMPTY_UPDATE_INTERVAL: Duration = Duration::from_millis(50);
const SERVER_IDLE_WAKE_INTERVAL: Duration = Duration::from_secs(1);
const SERVER_WRITE_CHUNK_BYTES: usize = 64 * 1024;
/// Total time a client has to finish the handshake, including typing its
/// password, before its connection slot is released.
const SERVER_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(60);
/// Continuous updates keep at most this many unacknowledged updates on the
/// wire, so a slow link cannot build up a queue of stale frames.
const MAX_UPDATES_IN_FLIGHT: usize = 3;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const UPDATE_IDLE_TIMEOUT: Duration = Duration::from_secs(5);
/// When the client waited longer than this for one update's data, the link
/// is the bottleneck: requesting the next update early would only queue a
/// second frame behind the first, so it is requested after the update.
/// JPEG decoding runs on other threads, so the wait is about the update's
/// transmission time; below a 60 Hz frame interval, the link carries every
/// frame of a 60 fps source and requesting early only removes idle gaps.
const PIPELINE_MAX_NETWORK_WAIT: Duration = Duration::from_millis(14);
/// At most this many threads decode JPEG rectangles.
const MAX_JPEG_THREADS: usize = 8;
/// Bytes of buffers kept for reuse between rectangles: enough for every band
/// of a large update in flight, without holding on to a burst of big ones.
const MAX_SPARE_BYTES: usize = 32 * 1024 * 1024;
/// Updates with fewer pixels than this are encoded on the session thread.
const SERVER_PARALLEL_ENCODE_PIXELS: usize = 128 * 1024;
/// Encoded Tight bands are written once this much is waiting, so the link
/// carries the first bands while later ones are still being encoded.
const SERVER_STREAM_FLUSH_BYTES: usize = 4 * 1024;
fn timed_out(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, message)
}

// Keep read_exact's partial progress intact when an idle server needs a refresh.
// Restarting the parser on a timeout would interpret pixel bytes as a new message.
struct RefreshReader<R, F> {
    reader: R,
    refresh: F,
    requested: bool,
}

impl<R: Read, F: FnMut() -> io::Result<()>> Read for RefreshReader<R, F> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        loop {
            match self.reader.read(bytes) {
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                    ) =>
                {
                    if self.requested {
                        return Err(timed_out(
                            "Full screen refresh timed out. Reconnect to the server.",
                        ));
                    }
                    (self.refresh)()?;
                    self.requested = true;
                }
                result => return result,
            }
        }
    }
}

/// Running totals for a client session, readable from any thread.
#[derive(Clone, Default)]
pub struct SessionStats(Arc<StatsCounters>);

#[derive(Default)]
struct StatsCounters {
    network_wait_nanos: std::sync::atomic::AtomicU64,
    bytes: std::sync::atomic::AtomicU64,
    frames: std::sync::atomic::AtomicU64,
    /// The last rectangle's wire encoding, or `i64::MIN` before the first.
    last_encoding: std::sync::atomic::AtomicI64,
    continuous_updates: AtomicBool,
}

/// A point-in-time copy of [`SessionStats`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StatsSnapshot {
    /// Bytes received from the server since the handshake.
    pub bytes: u64,
    /// Framebuffer updates that changed at least one rectangle.
    pub frames: u64,
    /// The encoding of the most recent rectangle.
    pub encoding: Option<i32>,
    /// The server pushes updates without a request per frame.
    pub continuous_updates: bool,
}

impl SessionStats {
    fn new() -> Self {
        let stats = Self::default();
        stats.0.last_encoding.store(i64::MIN, Ordering::Relaxed);
        stats
    }

    pub fn snapshot(&self) -> StatsSnapshot {
        let encoding = self.0.last_encoding.load(Ordering::Relaxed);
        StatsSnapshot {
            bytes: self.0.bytes.load(Ordering::Relaxed),
            frames: self.0.frames.load(Ordering::Relaxed),
            encoding: (encoding != i64::MIN).then_some(encoding as i32),
            continuous_updates: self.0.continuous_updates.load(Ordering::Relaxed),
        }
    }
}

/// Counts received bytes and the time spent blocked reading the socket.
struct WaitTimer<R> {
    inner: R,
    stats: SessionStats,
}

impl<R: Read> Read for WaitTimer<R> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let started = Instant::now();
        let result = self.inner.read(bytes);
        let counters = &self.stats.0;
        counters.network_wait_nanos.fetch_add(
            started.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64,
            Ordering::Relaxed,
        );
        if let Ok(count) = result {
            counters.bytes.fetch_add(count as u64, Ordering::Relaxed);
        }
        result
    }
}

/// Bounds RFB negotiation by one absolute deadline. The stream applies it to
/// each socket operation, including TLS ciphertext that yields no plaintext,
/// until this guard drops. Callers then set their session timeouts.
struct HandshakeStream<'a> {
    stream: &'a mut NativeStream,
    deadline: Instant,
}

impl<'a> HandshakeStream<'a> {
    fn new(stream: &'a mut NativeStream, deadline: Instant) -> Self {
        stream.set_deadline(Some(deadline));
        Self { stream, deadline }
    }

    fn remaining(&self) -> io::Result<Duration> {
        self.deadline
            .checked_duration_since(Instant::now())
            .filter(|duration| !duration.is_zero())
            .ok_or_else(|| timed_out("Connection handshake timed out"))
    }
}

impl Drop for HandshakeStream<'_> {
    fn drop(&mut self) {
        self.stream.set_deadline(None);
    }
}

impl Read for HandshakeStream<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.remaining()?;
        self.stream.read(bytes)
    }
}

impl Write for HandshakeStream<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.remaining()?;
        self.stream.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

fn connect_tcp(address: &str) -> io::Result<TcpStream> {
    let deadline = Instant::now() + CONNECT_TIMEOUT;
    // DNS may block independently of TCP. Bound the caller's wait as well.
    let address = address.to_owned();
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let result = address
            .to_socket_addrs()
            .map(|addresses| addresses.collect::<Vec<_>>());
        let _ = sender.send(result);
    });
    let addresses = receiver
        .recv_timeout(CONNECT_TIMEOUT)
        .map_err(|_| timed_out("Server address lookup timed out"))??;
    let mut last_error = io::Error::new(
        io::ErrorKind::AddrNotAvailable,
        "Server address has no IP addresses",
    );
    for address in addresses {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .filter(|duration| !duration.is_zero())
            .ok_or_else(|| timed_out("TCP connection timed out"))?;
        match TcpStream::connect_timeout(&address, remaining) {
            Ok(stream) => return Ok(stream),
            Err(error) => last_error = error,
        }
    }
    Err(last_error)
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

/// Decoder state that persists across framebuffer updates: message framing,
/// including bytes received ahead of the current update, the Zlib and Tight
/// zlib streams, and the threads that decode JPEG rectangles.
pub struct UpdateDecoder {
    messages: MessageReader,
    rects: RectDecoder,
    pool: DecodePool,
}

impl UpdateDecoder {
    pub fn new() -> Self {
        Self {
            messages: MessageReader::new(1, 1, Encoding::Raw),
            rects: RectDecoder::new(),
            pool: DecodePool {
                jpeg: None,
                spare: Vec::new(),
                spare_bytes: 0,
            },
        }
    }
}

/// JPEG decoder threads and reusable buffers.
struct DecodePool {
    /// Started with the first JPEG rectangle.
    jpeg: Option<JpegPool>,
    /// Buffers returned by finished rectangles, for reuse, and their total
    /// capacity.
    spare: Vec<Vec<u8>>,
    spare_bytes: usize,
}

impl DecodePool {
    fn buffer(&mut self) -> Vec<u8> {
        let buffer = self.spare.pop().unwrap_or_default();
        self.spare_bytes -= buffer.capacity();
        buffer
    }

    fn recycle(&mut self, buffer: Vec<u8>) {
        if self.spare_bytes + buffer.capacity() <= MAX_SPARE_BYTES {
            self.spare_bytes += buffer.capacity();
            self.spare.push(buffer);
        }
    }
}

/// A Tight JPEG rectangle to decode: its index in the update, data, size,
/// and a buffer for the pixels.
struct JpegJob {
    index: usize,
    jpeg: Vec<u8>,
    width: usize,
    height: usize,
    output: Vec<u8>,
    done: std::sync::mpsc::Sender<JpegDone>,
}

struct JpegDone {
    index: usize,
    /// The data buffer, for reuse.
    jpeg: Vec<u8>,
    pixels: io::Result<Vec<u8>>,
}

/// Threads that decode JPEG rectangles while the network thread reads the
/// rest of the update.
struct JpegPool {
    jobs: Option<std::sync::mpsc::Sender<JpegJob>>,
    workers: Vec<std::thread::JoinHandle<()>>,
}

impl JpegPool {
    fn new(threads: usize) -> io::Result<Self> {
        let (jobs, receiver) = std::sync::mpsc::channel::<JpegJob>();
        let receiver = Arc::new(Mutex::new(receiver));
        let mut pool = Self {
            jobs: Some(jobs),
            workers: Vec::with_capacity(threads),
        };
        for _ in 0..threads {
            let receiver = Arc::clone(&receiver);
            pool.workers.push(
                std::thread::Builder::new()
                    .name("topvnc-jpeg".into())
                    .spawn(move || {
                        loop {
                            let job = match receiver.lock() {
                                Ok(receiver) => receiver.recv(),
                                Err(_) => return,
                            };
                            let Ok(mut job) = job else {
                                return;
                            };
                            let pixels = tight::decode_jpeg_rect(
                                &job.jpeg,
                                job.width,
                                job.height,
                                &mut job.output,
                            )
                            .map(|_| job.output);
                            // The update was abandoned after an error.
                            let _ = job.done.send(JpegDone {
                                index: job.index,
                                jpeg: job.jpeg,
                                pixels,
                            });
                        }
                    })?,
            );
        }
        Ok(pool)
    }
}

impl Drop for JpegPool {
    fn drop(&mut self) {
        // Closing the channel ends the threads.
        self.jobs = None;
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

/// A rectangle's x, y, width, and height.
type RectArea = (u16, u16, u16, u16);

/// Rectangles of one update in wire order that are not yet applied, while
/// JPEG rectangles decode on the pool. They are applied strictly in order,
/// so overlapping rectangles behave as if decoded one after another.
struct PendingRects {
    /// Position and size, and the pixels once decoded.
    queue: std::collections::VecDeque<(RectArea, Option<Vec<u8>>)>,
    /// The update index of `queue[0]`.
    first: usize,
    /// Rectangles decoding on the pool.
    decoding: usize,
    done: (
        std::sync::mpsc::Sender<JpegDone>,
        std::sync::mpsc::Receiver<JpegDone>,
    ),
}

type Apply<'a> = dyn FnMut(u16, u16, u16, u16, &[u8]) -> io::Result<()> + 'a;

impl PendingRects {
    fn new() -> Self {
        Self {
            queue: std::collections::VecDeque::new(),
            first: 0,
            decoding: 0,
            done: std::sync::mpsc::channel(),
        }
    }

    /// A rectangle decoded on the network thread: applied at once unless an
    /// earlier one is still decoding.
    fn decoded(
        &mut self,
        rect: RectArea,
        pixels: &[u8],
        pool: &mut DecodePool,
        apply: &mut Apply<'_>,
    ) -> io::Result<()> {
        if self.queue.is_empty() {
            self.first += 1;
            return apply(rect.0, rect.1, rect.2, rect.3, pixels);
        }
        let mut copy = pool.buffer();
        copy.clear();
        copy.extend_from_slice(pixels);
        self.queue.push_back((rect, Some(copy)));
        Ok(())
    }

    /// Decode a JPEG rectangle on the pool.
    fn decode_jpeg(
        &mut self,
        rect: RectArea,
        jpeg: Vec<u8>,
        pool: &mut DecodePool,
    ) -> io::Result<()> {
        if pool.jpeg.is_none() {
            let threads = std::thread::available_parallelism()
                .map_or(1, usize::from)
                .min(MAX_JPEG_THREADS);
            pool.jpeg = Some(JpegPool::new(threads)?);
        }
        let output = pool.buffer();
        let index = self.first + self.queue.len();
        let job = JpegJob {
            index,
            jpeg,
            width: usize::from(rect.2),
            height: usize::from(rect.3),
            output,
            done: self.done.0.clone(),
        };
        pool.jpeg
            .as_ref()
            .and_then(|pool| pool.jobs.as_ref())
            .ok_or_else(|| io::Error::other("JPEG decoder threads stopped"))?
            .send(job)
            .map_err(|_| io::Error::other("JPEG decoder threads stopped"))?;
        self.queue.push_back((rect, None));
        self.decoding += 1;
        Ok(())
    }

    /// Apply every rectangle whose pixels are ready, in order. With `wait`,
    /// wait for all of them.
    fn apply_ready(
        &mut self,
        wait: bool,
        pool: &mut DecodePool,
        apply: &mut Apply<'_>,
    ) -> io::Result<()> {
        loop {
            while let Some((_, Some(_))) = self.queue.front() {
                let (rect, pixels) = self.queue.pop_front().unwrap();
                let pixels = pixels.unwrap();
                self.first += 1;
                apply(rect.0, rect.1, rect.2, rect.3, &pixels)?;
                pool.recycle(pixels);
            }
            if self.decoding == 0 {
                return Ok(());
            }
            let finished = if wait {
                self.done
                    .1
                    .recv()
                    .map_err(|_| io::Error::other("JPEG decoder threads stopped"))?
            } else {
                match self.done.1.try_recv() {
                    Ok(finished) => finished,
                    Err(_) => return Ok(()),
                }
            };
            self.decoding -= 1;
            pool.recycle(finished.jpeg);
            self.queue[finished.index - self.first].1 = Some(finished.pixels?);
        }
    }
}

impl Default for UpdateDecoder {
    fn default() -> Self {
        Self::new()
    }
}

/// Events received from a remote RFB client connected to a [`VncServer`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientEvent {
    Key {
        client_id: u64,
        keysym: u32,
        down: bool,
    },
    /// The pointer is at (`x`, `y`) with `buttons` (`BUTTON_*` bits) held.
    Pointer {
        client_id: u64,
        buttons: u16,
        x: u16,
        y: u16,
    },
    /// The pointer moved by (`dx`, `dy`) device units with `buttons` held.
    /// Sent only while the server asks for relative motion; see
    /// [`VncServer::set_relative_pointer`].
    RelativePointer {
        client_id: u64,
        buttons: u16,
        dx: i32,
        dy: i32,
    },
    /// Text copied by a remote client, with `\n` line endings. Pass it to
    /// [`VncServer::relay_clipboard_text`] to share it with other clients.
    ClipboardText { client_id: u64, text: String },
    /// One client disconnected; release only the input state it owned.
    ClientDisconnected { client_id: u64 },
}

/// Which pending pixels the embedded server transmits first.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UpdatePriority {
    #[default]
    Whole,
    Center,
    Mouse,
    /// Most recently modified tiles first.
    Changes,
}

/// Opt-in latency policy. Ultra trades additional uploads and socket writes
/// for earlier delivery; it does not guarantee end-to-end display latency.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PerformanceMode {
    #[default]
    Standard,
    Ultra,
}

/// Configuration for the embedded RFB server. Password authentication is the
/// default; `None` security must be selected explicitly.
#[derive(Clone)]
pub struct ServerConfig {
    /// TLS before RFB. None is explicit legacy TCP for embedded integrations.
    pub tls: Option<Arc<rustls::ServerConfig>>,
    pub priority: UpdatePriority,
    pub performance: PerformanceMode,
    pub name: String,
    pub password: Option<String>,
    pub allow_insecure: bool,
    /// Runs first on every thread the server starts for a client: its
    /// session, input reader, and encoder threads. Hosts use it to set a
    /// scheduling class, which new threads do not inherit on every platform.
    pub thread_setup: Option<fn()>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            priority: UpdatePriority::Whole,
            performance: PerformanceMode::Standard,
            tls: None,
            name: "TopVNC".into(),
            password: None,
            allow_insecure: false,
            thread_setup: None,
        }
    }
}

/// A small RFB 3.8 server for applications that provide a framebuffer and
/// consume remote input events. It serves Raw rectangles to concurrent clients
/// and announces size changes with the DesktopSize pseudo-encoding.
/// The caller owns display capture and OS input injection.
pub struct VncServer {
    listeners: ServerListeners,
    framebuffer: Arc<Mutex<ServerFramebuffer>>,
    /// The framebuffer's generation and size, readable without its lock.
    geometry: Arc<Geometry>,
    /// The host wants relative pointer motion from clients that support it.
    relative_pointer: Arc<AtomicBool>,
    serve_scale: Arc<std::sync::atomic::AtomicU8>,
    requested_serve_scale: Arc<std::sync::atomic::AtomicU8>,
    serve_display: Arc<std::sync::atomic::AtomicU16>,
    requested_source: Arc<Mutex<Option<SourceRequest>>>,
    windows: Arc<WindowOffer>,
    /// The [`CaptureStatus`] code viewers are told.
    capture_status: Arc<std::sync::atomic::AtomicU16>,
    /// The [`InputStatus`] code viewers are told.
    input_status: Arc<std::sync::atomic::AtomicU16>,
    audio: Arc<AudioHub>,
    events: std::sync::mpsc::SyncSender<ClientEvent>,
    event_receiver: Mutex<std::sync::mpsc::Receiver<ClientEvent>>,
    config: ServerConfig,
    active_clients: Arc<std::sync::atomic::AtomicUsize>,
    stopped: std::sync::atomic::AtomicBool,
    next_client_id: std::sync::atomic::AtomicU64,
    sessions: Arc<Mutex<ServerSessions>>,
    clipboard: Arc<Mutex<ServerClipboard>>,
}

#[derive(Default)]
struct ServerClipboard {
    revision: u64,
    text: Option<Arc<str>>,
    /// The client that sent the text, which needs no copy of it.
    origin: Option<u64>,
}

/// Messages delivered to one client's update writer.
enum SessionInput {
    PixelFormat(ServerPixelFormat),
    Encodings(ClientEncodings),
    UpdateRequest(UpdateRequest),
    /// EnableContinuousUpdates: start pushing changes in `region`, or stop.
    ContinuousUpdates {
        enable: bool,
        region: UpdateRequest,
    },
    /// A Fence message from the client: a request to echo, or a response
    /// to one of the server's.
    Fence {
        flags: u32,
        payload: Vec<u8>,
    },
    /// Answers to the client's clipboard messages, ready to send.
    Clipboard(Vec<u8>),
    /// The framebuffer or clipboard changed.
    Wake,
    /// The client's reader stopped; the session ends with this error.
    Closed(io::Error),
}

/// Wakes an idle update writer. At most one wake is queued at a time so a
/// fast-changing framebuffer cannot fill the session queue.
struct SessionWaker {
    sender: SyncSender<SessionInput>,
    queued: Arc<AtomicBool>,
}

impl SessionWaker {
    fn wake(&self) {
        if !self.queued.swap(true, Ordering::AcqRel)
            && self.sender.try_send(SessionInput::Wake).is_err()
        {
            self.queued.store(false, Ordering::Release);
        }
    }
}

/// Ends a client's session from the server side. The socket is the one its
/// reader thread blocks on, and Windows does not wake a blocked `recv` on
/// `shutdown` alone, so the pending read is cancelled as well.
fn shut_down_client(stream: &TcpStream) {
    let _ = stream.shutdown(std::net::Shutdown::Both);
    topvnc_net::interrupt_reads(stream);
}

#[derive(Default)]
struct ServerSessions {
    /// The socket handle each session reads from, shared with its stream.
    streams: std::collections::HashMap<u64, Arc<TcpStream>>,
    /// The listener each session arrived on.
    arrivals: std::collections::HashMap<u64, ListenerId>,
    wakers: std::collections::HashMap<u64, SessionWaker>,
    exclusive_client: Option<u64>,
}

impl ServerSessions {
    fn watch(&mut self, client_id: u64, waker: SessionWaker) {
        self.wakers.insert(client_id, waker);
    }

    fn wake(&self, client_id: u64) {
        if let Some(waker) = self.wakers.get(&client_id) {
            waker.wake();
        }
    }

    fn wake_all(&self) {
        for waker in self.wakers.values() {
            waker.wake();
        }
    }

    fn register(
        &mut self,
        client_id: u64,
        listener: ListenerId,
        stream: impl Into<Arc<TcpStream>>,
    ) -> io::Result<()> {
        if self.exclusive_client.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "an exclusive RFB session is active",
            ));
        }
        self.streams.insert(client_id, stream.into());
        self.arrivals.insert(client_id, listener);
        Ok(())
    }

    fn admit(&mut self, client_id: u64, shared: bool) -> io::Result<()> {
        if !self.streams.contains_key(&client_id) {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "RFB session is no longer registered",
            ));
        }
        match (shared, self.exclusive_client) {
            (true, Some(exclusive)) if exclusive != client_id => {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "an exclusive RFB session is active",
                ));
            }
            (false, Some(exclusive)) if exclusive != client_id => {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "another exclusive RFB session is active",
                ));
            }
            (false, _) => {
                for (other_id, stream) in &self.streams {
                    if *other_id != client_id {
                        shut_down_client(stream);
                    }
                }
                self.exclusive_client = Some(client_id);
            }
            _ => {}
        }
        Ok(())
    }

    fn remove(&mut self, client_id: u64) {
        self.streams.remove(&client_id);
        self.arrivals.remove(&client_id);
        self.wakers.remove(&client_id);
        if self.exclusive_client == Some(client_id) {
            self.exclusive_client = None;
        }
    }

    fn shutdown_all(&self) {
        for stream in self.streams.values() {
            shut_down_client(stream);
        }
    }

    /// End the sessions that arrived on `listener`.
    fn shutdown_listener(&self, listener: ListenerId) {
        for (client_id, arrival) in &self.arrivals {
            if *arrival == listener
                && let Some(stream) = self.streams.get(client_id)
            {
                shut_down_client(stream);
            }
        }
    }
}

/// No code panics halfway through a change to the registry, so a poisoned
/// lock is still usable.
fn lock_sessions(sessions: &Mutex<ServerSessions>) -> std::sync::MutexGuard<'_, ServerSessions> {
    sessions
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The server framebuffer's generation, width, and height in one atomic, so
/// input readers can check pointer bounds without the framebuffer lock,
/// which capture and encoding hold for milliseconds at a time.
#[derive(Default)]
struct Geometry(std::sync::atomic::AtomicU64);

impl Geometry {
    fn store(&self, generation: u64, width: u16, height: u16) {
        self.0.store(
            (generation << 32) | (u64::from(width) << 16) | u64::from(height),
            Ordering::Release,
        );
    }

    /// The low 32 bits of the generation, the width, and the height.
    fn load(&self) -> (u32, u16, u16) {
        let value = self.0.load(Ordering::Acquire);
        ((value >> 32) as u32, (value >> 16) as u16, value as u16)
    }
}

struct ServerFramebuffer {
    framebuffer: Framebuffer,
    tile_revisions: Vec<u64>,
    revision: u64,
    tile_columns: usize,
    /// Incremented whenever the framebuffer dimensions change.
    generation: u64,
}

impl ServerFramebuffer {
    fn new(framebuffer: Framebuffer) -> Self {
        let tile_columns = framebuffer.width().div_ceil(SERVER_TILE_SIZE);
        let tile_rows = framebuffer.height().div_ceil(SERVER_TILE_SIZE);
        Self {
            framebuffer,
            tile_revisions: vec![0; tile_columns * tile_rows],
            revision: 0,
            tile_columns,
            generation: 0,
        }
    }

    fn resize(&mut self, framebuffer: Framebuffer) {
        let generation = self.generation.wrapping_add(1);
        *self = Self::new(framebuffer);
        self.generation = generation;
    }

    fn next_revision(&mut self) -> u64 {
        if self.revision == u64::MAX {
            self.revision = 0;
            self.tile_revisions.fill(0);
        }
        self.revision += 1;
        self.revision
    }

    /// Copy one tile from `source` and bump its revision if any pixel changed.
    fn sync_tile(&mut self, index: usize, source: &Framebuffer) {
        let (x, y, width, height) = self.tile_rect(index);
        let stride = self.framebuffer.width();
        let mut changed = false;
        for row in y..y + height {
            let start = row * stride + x;
            let end = start + width;
            if self.framebuffer.pixels()[start..end] != source.pixels()[start..end] {
                self.framebuffer.pixels_mut()[start..end]
                    .copy_from_slice(&source.pixels()[start..end]);
                changed = true;
            }
        }
        if changed {
            let revision = self.next_revision();
            self.tile_revisions[index] = revision;
        }
    }

    fn tile_rect(&self, index: usize) -> (usize, usize, usize, usize) {
        let tile_x = index % self.tile_columns;
        let tile_y = index / self.tile_columns;
        let x = tile_x * SERVER_TILE_SIZE;
        let y = tile_y * SERVER_TILE_SIZE;
        (
            x,
            y,
            SERVER_TILE_SIZE.min(self.framebuffer.width() - x),
            SERVER_TILE_SIZE.min(self.framebuffer.height() - y),
        )
    }
}

impl VncServer {
    pub fn bind(
        address: impl ToSocketAddrs,
        framebuffer: Framebuffer,
        config: ServerConfig,
    ) -> io::Result<Self> {
        if config.name.len() > MAX_NAME_BYTES {
            return Err(invalid("server name is too long"));
        }
        let sessions = Arc::new(Mutex::new(ServerSessions::default()));
        let listeners = ServerListeners::new(Arc::clone(&sessions));
        // The configured security is the primary listener's; listeners
        // added later bring their own.
        listeners.add_primary(
            address,
            ListenerSecurity {
                tls: config.tls.clone(),
                password: config.password.clone(),
                allow_insecure: config.allow_insecure,
            },
        )?;
        let (events, event_receiver) = std::sync::mpsc::sync_channel(SERVER_EVENT_QUEUE_CAPACITY);
        let geometry = Geometry::default();
        let (width, height) = framebuffer.dimensions();
        geometry.store(0, width, height);
        Ok(Self {
            listeners,
            framebuffer: Arc::new(Mutex::new(ServerFramebuffer::new(framebuffer))),
            geometry: Arc::new(geometry),
            relative_pointer: Arc::new(AtomicBool::new(false)),
            serve_scale: Arc::new(std::sync::atomic::AtomicU8::new(0)),
            requested_serve_scale: Arc::new(std::sync::atomic::AtomicU8::new(0)),
            serve_display: Arc::new(std::sync::atomic::AtomicU16::new(0)),
            requested_source: Arc::default(),
            windows: Arc::default(),
            capture_status: Arc::new(std::sync::atomic::AtomicU16::new(
                CaptureStatus::Live.code(),
            )),
            input_status: Arc::new(std::sync::atomic::AtomicU16::new(
                InputStatus::Accepted.code(),
            )),
            audio: Arc::default(),
            events,
            event_receiver: Mutex::new(event_receiver),
            config,
            active_clients: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            stopped: std::sync::atomic::AtomicBool::new(false),
            next_client_id: std::sync::atomic::AtomicU64::new(1),
            sessions,
            clipboard: Arc::new(Mutex::new(ServerClipboard::default())),
        })
    }

    /// The address of the listener the server was bound with.
    pub fn local_addr(&self) -> io::Result<std::net::SocketAddr> {
        self.listeners
            .primary()
            .and_then(|primary| self.listeners.local_addr(primary))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotConnected,
                    "the server's first listener is closed",
                )
            })
    }

    /// The server's listeners, to add or remove ones while it runs.
    pub fn listeners(&self) -> ServerListeners {
        self.listeners.clone()
    }

    /// Open client connections, including ones still authenticating.
    pub fn active_connections(&self) -> usize {
        self.active_clients
            .load(std::sync::atomic::Ordering::Acquire)
    }
    pub fn try_event(&self) -> Result<ClientEvent, std::sync::mpsc::TryRecvError> {
        match self.event_receiver.lock() {
            Ok(receiver) => receiver.try_recv(),
            Err(_) => Err(std::sync::mpsc::TryRecvError::Disconnected),
        }
    }

    pub fn recv_event_timeout(
        &self,
        timeout: Duration,
    ) -> Result<ClientEvent, std::sync::mpsc::RecvTimeoutError> {
        match self.event_receiver.lock() {
            Ok(receiver) => receiver.recv_timeout(timeout),
            Err(_) => Err(std::sync::mpsc::RecvTimeoutError::Disconnected),
        }
    }

    /// Enable host-wide served-size control, or publish its applied value.
    pub fn set_serve_scale(&self, percent: u8) {
        assert!((25..=100).contains(&percent));
        let _ = self.requested_serve_scale.compare_exchange(
            0,
            percent,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        self.serve_scale.store(percent, Ordering::Release);
    }

    /// Latest requested host-wide percentage; zero means unavailable.
    /// Hosts publish with `set_serve_scale` after updating the framebuffer.
    pub fn requested_serve_scale(&self) -> u8 {
        self.requested_serve_scale.load(Ordering::Acquire)
    }

    /// Offer display switching to viewers, or publish the display now
    /// served. Viewers that advertised the capability are told promptly.
    pub fn set_serve_display(&self, displays: ServedDisplays) {
        assert!(displays.is_valid());
        let packed = u16::from(displays.served) << 8 | u16::from(displays.count);
        if self.serve_display.swap(packed, Ordering::AcqRel) != packed {
            self.wake_sessions();
        }
    }

    /// Tell viewers whether the desktop can be captured. While it cannot,
    /// they keep the last picture and say why. Viewers that advertised the
    /// capability are told promptly; the others see a still picture.
    pub fn set_capture_status(&self, status: CaptureStatus) {
        if self.capture_status.swap(status.code(), Ordering::AcqRel) != status.code() {
            self.wake_sessions();
        }
    }

    /// Tell viewers whether the host's operating system accepts the input it
    /// injects, so a viewer whose clicks do nothing can say why. Viewers
    /// that advertised the capability are told promptly.
    pub fn set_input_status(&self, status: InputStatus) {
        if self.input_status.swap(status.code(), Ordering::AcqRel) != status.code() {
            self.wake_sessions();
        }
    }

    /// The host's side of its viewers' sound. No sound is offered until
    /// [`HostAudio::set_offer`] is called.
    pub fn audio(&self) -> HostAudio {
        HostAudio {
            hub: Arc::clone(&self.audio),
            sessions: Arc::clone(&self.sessions),
        }
    }

    /// Take the latest display or app window a viewer asked for.
    pub fn take_source_request(&self) -> Option<SourceRequest> {
        self.requested_source.lock().ok()?.take()
    }

    /// Offer the host's app windows to viewers that logged in with a
    /// password, or publish what is served now: a window, or `None` for a
    /// display. Viewers that advertised the capability are told promptly.
    pub fn set_serve_window(&self, served: Option<ServedWindow>) {
        if self.windows.set_served(served) {
            self.wake_sessions();
        }
    }

    /// Whether a viewer asked for the window list since the last call. The
    /// host answers with [`VncServer::set_window_list`].
    pub fn take_window_list_request(&self) -> bool {
        self.windows.take_list_request()
    }

    /// Send the host's app windows, frontmost first, to the viewers waiting
    /// for them. At most [`MAX_HOST_WINDOWS`] are sent, with long names cut.
    pub fn set_window_list(&self, windows: &[HostWindow]) {
        self.windows.set_list(windows);
        self.wake_sessions();
    }

    /// Offer pictures of the host's app windows to the viewers its windows
    /// are offered to. The host answers each request with
    /// [`VncServer::set_window_preview`].
    pub fn offer_window_previews(&self) {
        self.windows.offer_pictures();
        self.wake_sessions();
    }

    /// The windows viewers asked for pictures of since the last call,
    /// oldest first, at most [`MAX_HOST_WINDOWS`].
    pub fn take_window_preview_requests(&self) -> Vec<u32> {
        self.windows.take_picture_requests()
    }

    /// Send a picture of window `id` to the viewers waiting for one: a JPEG
    /// of the given size, at most [`MAX_WINDOW_PREVIEW_WIDTH`] by
    /// [`MAX_WINDOW_PREVIEW_HEIGHT`] and [`MAX_WINDOW_PREVIEW_BYTES`] long,
    /// or `None` when the host has no picture of the window.
    pub fn set_window_preview(
        &self,
        id: u32,
        picture: Option<((u16, u16), &[u8])>,
    ) -> io::Result<()> {
        self.windows.set_picture(id, picture)?;
        self.wake_sessions();
        Ok(())
    }

    /// Replace the current desktop image. When the dimensions change, clients
    /// that advertised the DesktopSize pseudo-encoding receive the new size;
    /// other clients are disconnected because they cannot follow the change.
    pub fn update_framebuffer(&self, framebuffer: &Framebuffer) -> io::Result<()> {
        update_server_framebuffer(&self.framebuffer, &self.geometry, framebuffer)?;
        self.wake_sessions();
        Ok(())
    }

    /// Like [`VncServer::update_framebuffer`], but only compares the damaged
    /// regions; pixels outside them must be unchanged since the last update.
    /// A dimension change replaces the whole framebuffer regardless of damage.
    pub fn update_framebuffer_regions(
        &self,
        framebuffer: &Framebuffer,
        damage: &[DamageRect],
    ) -> io::Result<()> {
        update_server_framebuffer_regions(&self.framebuffer, &self.geometry, framebuffer, damage)?;
        self.wake_sessions();
        Ok(())
    }

    /// Ask clients that support the QEMU Pointer Motion Change extension to
    /// send relative pointer motion (`true`), as games that capture the mouse
    /// expect, or absolute positions (`false`, the default). Their motion
    /// then arrives as [`ClientEvent::RelativePointer`]. Other clients keep
    /// sending absolute positions.
    pub fn set_relative_pointer(&self, relative: bool) {
        if self.relative_pointer.swap(relative, Ordering::AcqRel) != relative {
            self.wake_sessions();
        }
    }

    fn wake_sessions(&self) {
        if let Ok(sessions) = self.sessions.lock() {
            sessions.wake_all();
        }
    }

    /// Send clipboard text to connected clients promptly, including idle
    /// clients. Clients without Extended Clipboard support receive Latin-1,
    /// with other characters replaced by `?`. Empty text tells clients that
    /// the clipboard holds no text.
    pub fn set_clipboard_text(&self, text: &str) -> io::Result<()> {
        self.publish_clipboard(text, None)
    }

    /// Like [`VncServer::set_clipboard_text`], for text that `client_id`
    /// sent: every other client receives it.
    pub fn relay_clipboard_text(&self, client_id: u64, text: &str) -> io::Result<()> {
        self.publish_clipboard(text, Some(client_id))
    }

    fn publish_clipboard(&self, text: &str, origin: Option<u64>) -> io::Result<()> {
        let text = normalize_text(text);
        if text.len() > MAX_CLIPBOARD_TEXT_BYTES {
            return Err(invalid("server clipboard text too large"));
        }
        let mut clipboard = self
            .clipboard
            .lock()
            .map_err(|_| invalid("clipboard lock is poisoned"))?;
        clipboard.revision = clipboard.revision.wrapping_add(1);
        if clipboard.revision == 0 {
            clipboard.revision = 1;
        }
        clipboard.text = Some(Arc::from(&*text));
        clipboard.origin = origin;
        drop(clipboard);
        self.wake_sessions();
        Ok(())
    }

    /// Stop accepting clients and close all active client sessions.
    pub fn stop(&self) {
        self.stopped
            .store(true, std::sync::atomic::Ordering::Release);
        self.listeners.close();
        if let Ok(sessions) = self.sessions.lock() {
            sessions.shutdown_all();
        }
    }

    /// Accept clients on every listener until [`VncServer::stop`] is called
    /// or an I/O error occurs.
    pub fn run(&self) -> io::Result<()> {
        while !self.stopped.load(std::sync::atomic::Ordering::Acquire) {
            let accepted = self
                .listeners
                .accept_each(|stream, listener| self.start_client(stream, listener))?;
            if !accepted {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        Ok(())
    }

    /// Start a session for a viewer that arrived on `listener`, with that
    /// listener's transport security and password.
    fn start_client(&self, stream: TcpStream, listener: &listeners::Listener) -> io::Result<()> {
        if self
            .active_clients
            .try_update(
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
                |count| (count < 8).then_some(count + 1),
            )
            .is_err()
        {
            drop(stream);
            return Ok(());
        }
        let client_id = self
            .next_client_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let sessions = Arc::clone(&self.sessions);
        // The registry and the session share one socket handle, so a
        // server-side close can cancel the session's blocked read.
        let stream = Arc::new(stream);
        let registration = sessions
            .lock()
            .map_err(|_| invalid("session registry lock is poisoned"))
            .and_then(|mut sessions| {
                sessions.register(client_id, listener.id, Arc::clone(&stream))
            });
        if registration.is_err() {
            self.active_clients
                .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
            drop(stream);
            return Ok(());
        }
        let shared = SessionShared {
            framebuffer: Arc::clone(&self.framebuffer),
            geometry: Arc::clone(&self.geometry),
            relative_pointer: Arc::clone(&self.relative_pointer),
            serve_scale: Arc::clone(&self.serve_scale),
            requested_serve_scale: Arc::clone(&self.requested_serve_scale),
            serve_display: Arc::clone(&self.serve_display),
            requested_source: Arc::clone(&self.requested_source),
            windows: Arc::clone(&self.windows),
            authenticated: listener.password.is_some(),
            capture_status: Arc::clone(&self.capture_status),
            input_status: Arc::clone(&self.input_status),
            audio: Arc::clone(&self.audio),
            clipboard: Arc::clone(&self.clipboard),
            thread_setup: self.config.thread_setup,
            priority: self.config.priority,
            performance: self.config.performance,
            focus: Arc::new(std::sync::atomic::AtomicU32::new(u32::MAX)),
        };
        let events = self.events.clone();
        let config = ServerConfig {
            tls: listener.tls.clone(),
            password: listener.password.clone(),
            ..self.config.clone()
        };
        let active_clients = Arc::clone(&self.active_clients);
        let client_sessions = Arc::clone(&self.sessions);
        let result = std::thread::Builder::new()
            .name("topvnc-rfb-client".into())
            .spawn(move || {
                struct ClientSlot {
                    active: Arc<std::sync::atomic::AtomicUsize>,
                    sessions: Arc<Mutex<ServerSessions>>,
                    client_id: u64,
                }
                impl Drop for ClientSlot {
                    fn drop(&mut self) {
                        self.active
                            .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
                        if let Ok(mut sessions) = self.sessions.lock() {
                            sessions.remove(self.client_id);
                        }
                    }
                }
                let _slot = ClientSlot {
                    active: active_clients,
                    sessions: client_sessions.clone(),
                    client_id,
                };
                if let Some(setup) = shared.thread_setup {
                    setup();
                }
                let deadline = Instant::now() + SERVER_HANDSHAKE_TIMEOUT;
                let Ok(mut stream) = NativeStream::server(stream, config.tls.clone(), deadline)
                else {
                    return;
                };
                let _ = stream.set_nodelay(true);
                let _ = serve_client(
                    &mut stream,
                    &shared,
                    &events,
                    &config,
                    &client_sessions,
                    client_id,
                    deadline,
                );
                let _ = events.send(ClientEvent::ClientDisconnected { client_id });
            });
        if let Err(error) = result {
            self.active_clients
                .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
            return Err(error);
        }
        Ok(())
    }
}

impl Drop for VncServer {
    /// Free the ports even while another handle to the listeners lives.
    fn drop(&mut self) {
        self.listeners.close();
    }
}

fn update_server_framebuffer(
    shared: &Arc<Mutex<ServerFramebuffer>>,
    geometry: &Geometry,
    framebuffer: &Framebuffer,
) -> io::Result<()> {
    update_server_framebuffer_regions(
        shared,
        geometry,
        framebuffer,
        &[DamageRect {
            x: 0,
            y: 0,
            width: framebuffer.dimensions().0,
            height: framebuffer.dimensions().1,
        }],
    )
}

fn update_server_framebuffer_regions(
    shared: &Arc<Mutex<ServerFramebuffer>>,
    geometry: &Geometry,
    framebuffer: &Framebuffer,
    damage: &[DamageRect],
) -> io::Result<()> {
    let mut current = shared
        .lock()
        .map_err(|_| invalid("framebuffer lock is poisoned"))?;
    if current.framebuffer.dimensions() != framebuffer.dimensions() {
        current.resize(framebuffer.clone());
        // Under the framebuffer lock, so readers see sizes in order.
        let (width, height) = framebuffer.dimensions();
        geometry.store(current.generation, width, height);
        return Ok(());
    }
    if damage.iter().any(|rect| {
        usize::from(rect.x) + usize::from(rect.width) > framebuffer.width()
            || usize::from(rect.y) + usize::from(rect.height) > framebuffer.height()
    }) {
        return Err(invalid("damage rectangle is outside framebuffer"));
    }
    let mut visited = vec![false; current.tile_revisions.len()];
    for rect in damage {
        if rect.width == 0 || rect.height == 0 {
            continue;
        }
        let column_start = usize::from(rect.x) / SERVER_TILE_SIZE;
        let column_end = (usize::from(rect.x) + usize::from(rect.width) - 1) / SERVER_TILE_SIZE;
        let row_start = usize::from(rect.y) / SERVER_TILE_SIZE;
        let row_end = (usize::from(rect.y) + usize::from(rect.height) - 1) / SERVER_TILE_SIZE;
        for tile_row in row_start..=row_end {
            for tile_column in column_start..=column_end {
                let index = tile_row * current.tile_columns + tile_column;
                if !std::mem::replace(&mut visited[index], true) {
                    current.sync_tile(index, framebuffer);
                }
            }
        }
    }
    Ok(())
}

fn lock_channel(
    channel: &Mutex<ClipboardChannel>,
) -> io::Result<std::sync::MutexGuard<'_, ClipboardChannel>> {
    channel
        .lock()
        .map_err(|_| invalid("clipboard channel lock is poisoned"))
}

fn send_pending_clipboard(
    stream: &mut (impl Read + Write),
    clipboard: &Mutex<ServerClipboard>,
    channel: &Mutex<ClipboardChannel>,
    client_id: u64,
    seen_revision: &mut u64,
) -> io::Result<()> {
    let (revision, text, origin) = {
        let clipboard = clipboard
            .lock()
            .map_err(|_| invalid("clipboard lock is poisoned"))?;
        (clipboard.revision, clipboard.text.clone(), clipboard.origin)
    };
    if revision == *seen_revision {
        return Ok(());
    }
    *seen_revision = revision;
    if let Some(text) = text
        && origin != Some(client_id)
    {
        let mut message = Vec::new();
        lock_channel(channel)?.send(&text, false, &mut message)?;
        stream.write_all(&message)?;
    }
    Ok(())
}

/// Server state every client session uses.
struct SessionShared {
    priority: UpdatePriority,
    performance: PerformanceMode,
    focus: Arc<std::sync::atomic::AtomicU32>,
    framebuffer: Arc<Mutex<ServerFramebuffer>>,
    geometry: Arc<Geometry>,
    relative_pointer: Arc<AtomicBool>,
    serve_scale: Arc<std::sync::atomic::AtomicU8>,
    requested_serve_scale: Arc<std::sync::atomic::AtomicU8>,
    /// The served display and attached count as `served << 8 | count`;
    /// zero while the host does not offer display switching.
    serve_display: Arc<std::sync::atomic::AtomicU16>,
    /// What viewers last asked the host to serve, until it is taken.
    requested_source: Arc<Mutex<Option<SourceRequest>>>,
    windows: Arc<WindowOffer>,
    /// The client must log in with a password, so it may see app windows.
    authenticated: bool,
    /// The [`CaptureStatus`] code viewers are told.
    capture_status: Arc<std::sync::atomic::AtomicU16>,
    /// The [`InputStatus`] code viewers are told.
    input_status: Arc<std::sync::atomic::AtomicU16>,
    /// Offered only to an authenticated client.
    audio: Arc<AudioHub>,
    clipboard: Arc<Mutex<ServerClipboard>>,
    /// See [`ServerConfig::thread_setup`].
    thread_setup: Option<fn()>,
}

impl SessionShared {
    /// Ask the host to serve something else. Viewers share one choice, so
    /// a newer request replaces one the host has not taken yet.
    fn request_source(&self, request: SourceRequest) -> io::Result<()> {
        *self
            .requested_source
            .lock()
            .map_err(|_| invalid("source request lock is poisoned"))? = Some(request);
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
fn serve_client(
    stream: &mut NativeStream,
    shared: &SessionShared,
    events: &SyncSender<ClientEvent>,
    config: &ServerConfig,
    sessions: &Arc<Mutex<ServerSessions>>,
    client_id: u64,
    deadline: Instant,
) -> io::Result<()> {
    // Bound the whole TLS/RFB handshake, not each read, so a client that trickles
    // bytes cannot hold one of the few connection slots indefinitely.
    let mut handshake = HandshakeStream::new(&mut *stream, deadline);
    handshake.write_all(b"RFB 003.008\n")?;
    let mut version = [0; 12];
    handshake.read_exact(&mut version)?;
    if &version != b"RFB 003.008\n" {
        return Err(invalid("unsupported RFB client version"));
    }
    let security = if config.password.is_some() { 2 } else { 1 };
    handshake.write_all(&[1, security])?;
    let mut selected = [0];
    handshake.read_exact(&mut selected)?;
    if selected[0] != security {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "client selected unsupported security",
        ));
    }
    if let Some(password) = &config.password {
        let mut challenge = [0u8; 16];
        // Per-connection unpredictable challenge.
        getrandom::fill(&mut challenge)
            .map_err(|_| io::Error::other("secure random challenge generation failed"))?;
        handshake.write_all(&challenge)?;
        let mut answer = [0; 16];
        handshake.read_exact(&mut answer)?;
        if !constant_time_equal(&answer, &vnc_response(&challenge, password)) {
            let reason = b"VNC authentication failed";
            handshake.write_all(&1u32.to_be_bytes())?;
            handshake.write_all(&(reason.len() as u32).to_be_bytes())?;
            handshake.write_all(reason)?;
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "VNC authentication failed",
            ));
        }
    }
    handshake.write_all(&0u32.to_be_bytes())?;
    let mut share_flag = [0];
    handshake.read_exact(&mut share_flag)?;
    if share_flag[0] > 1 {
        return Err(invalid("invalid ClientInit shared flag"));
    }
    sessions
        .lock()
        .map_err(|_| invalid("session registry lock is poisoned"))?
        .admit(client_id, share_flag[0] != 0)?;
    drop(handshake);
    stream.set_read_timeout(None)?;
    stream.set_write_timeout(Some(UPDATE_IDLE_TIMEOUT))?;
    let name = config.name.as_bytes();
    if name.len() > MAX_NAME_BYTES {
        return Err(invalid("server name is too long"));
    }
    let (generation, tile_count) = {
        let fb = shared
            .framebuffer
            .lock()
            .map_err(|_| invalid("framebuffer lock is poisoned"))?;
        stream.write_all(&fb.framebuffer.dimensions().0.to_be_bytes())?;
        stream.write_all(&fb.framebuffer.dimensions().1.to_be_bytes())?;
        (fb.generation, fb.tile_revisions.len())
    };
    stream.write_all(&[32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0])?;
    stream.write_all(&(name.len() as u32).to_be_bytes())?;
    stream.write_all(name)?;

    // Client messages are read on their own thread so that key and pointer
    // events reach the host immediately, even while this thread is writing a
    // large framebuffer update.
    let (session_sender, session_receiver) =
        std::sync::mpsc::sync_channel(SERVER_SESSION_QUEUE_CAPACITY);
    let wake_queued = Arc::new(AtomicBool::new(false));
    sessions
        .lock()
        .map_err(|_| invalid("session registry lock is poisoned"))?
        .watch(
            client_id,
            SessionWaker {
                sender: session_sender.clone(),
                queued: Arc::clone(&wake_queued),
            },
        );
    // The pointer mode last announced to the client, which its reader uses.
    let announced_relative = Arc::new(AtomicBool::new(false));
    let clipboard = Arc::new(Mutex::new(ClipboardChannel::server()));
    let reader = {
        // The clone shares the socket handle, so interrupt_reads below
        // reaches the read this thread blocks in.
        let mut stream = stream.try_clone()?;
        let mut state = ClientReader {
            client_id,
            focus: Arc::clone(&shared.focus),
            initial_generation: generation as u32,
            geometry: Arc::clone(&shared.geometry),
            announced_relative: Arc::clone(&announced_relative),
            encodings: ClientEncodings::default(),
            position: None,
            clipboard: Arc::clone(&clipboard),
            audio: shared.authenticated.then(|| Arc::clone(&shared.audio)),
        };
        let events = events.clone();
        let thread_setup = shared.thread_setup;
        std::thread::Builder::new()
            .name("topvnc-rfb-reader".into())
            .spawn(move || {
                if let Some(setup) = thread_setup {
                    setup();
                }
                let error = loop {
                    if let Err(error) =
                        read_client_message(&mut stream, &session_sender, &events, &mut state)
                    {
                        break error;
                    }
                };
                let _ = session_sender.send(SessionInput::Closed(error));
            })?
    };
    let result = write_client_updates(
        stream,
        shared,
        client_id,
        &clipboard,
        &announced_relative,
        &session_receiver,
        &wake_queued,
        generation,
        tile_count,
    );
    // Unblock the reader, then wait for it so every input event from this
    // client is queued before the caller reports the disconnect.
    // Windows does not wake a blocked recv on shutdown, so cancel it too. No
    // receive timeout is used: Winsock leaves a connection indeterminate after
    // one, and cancelling only at close cannot lose input the session needs.
    let _ = stream.shutdown(std::net::Shutdown::Both);
    drop(session_receiver);
    // A read that starts just as the socket shuts down can miss one
    // cancellation, so repeat it briefly until the reader leaves the socket.
    for _ in 0..200 {
        if reader.is_finished() {
            break;
        }
        stream.interrupt_reads();
        std::thread::sleep(Duration::from_millis(1));
    }
    let _ = reader.join();
    // Only after the reader ended can the client not turn it on again.
    shared.audio.select(client_id, AudioSet::default());
    result
}

/// Input state of one client on its reader thread, which sees the client's
/// messages in the order they were sent.
struct ClientReader {
    focus: Arc<std::sync::atomic::AtomicU32>,
    client_id: u64,
    /// The low 32 bits of the framebuffer generation at the handshake.
    initial_generation: u32,
    geometry: Arc<Geometry>,
    /// The pointer mode the writer last announced to this client.
    announced_relative: Arc<AtomicBool>,
    encodings: ClientEncodings,
    /// The last absolute position, where a stale relative event's buttons
    /// are applied.
    position: Option<(u16, u16)>,
    /// Shared with the writer. Text is decoded here, so it reaches the host
    /// before the key events that paste it.
    clipboard: Arc<Mutex<ClipboardChannel>>,
    /// `None` for a client that did not log in with a password.
    audio: Option<Arc<AudioHub>>,
}

impl ClientReader {
    /// Interpret a PointerEvent: `mask` is its *button-mask*, `extended`
    /// the extended byte of an extended PointerEvent (else 0). Returns the
    /// event to deliver, if any.
    ///
    /// Events sent before the client learned of a mode change are still in
    /// flight when the mode changes. Their coordinates show which mode they
    /// use, and their motion is dropped while their buttons apply.
    fn pointer(
        &mut self,
        mask: u8,
        extended: u8,
        x: u16,
        y: u16,
    ) -> io::Result<Option<ClientEvent>> {
        let client_id = self.client_id;
        let buttons = if self.encodings.extended_mouse_buttons {
            // The high bit only marks an extended event.
            u16::from(mask & !EXTENDED_POINTER_MARKER)
                | (u16::from(extended & 1) * BUTTON_BACK)
                | (u16::from(extended >> 1 & 1) * BUTTON_FORWARD)
        } else {
            u16::from(mask)
        };
        if self.encodings.pointer_motion_change && self.announced_relative.load(Ordering::Acquire) {
            let (mut dx, mut dy) = (
                i32::from(x) - RELATIVE_POINTER_ORIGIN,
                i32::from(y) - RELATIVE_POINTER_ORIGIN,
            );
            if dx.abs() > MAX_RELATIVE_DELTA || dy.abs() > MAX_RELATIVE_DELTA {
                // An absolute position sent before the client switched.
                (dx, dy) = (0, 0);
            }
            return Ok(Some(ClientEvent::RelativePointer {
                client_id,
                buttons,
                dx,
                dy,
            }));
        }
        let (generation, width, height) = self.geometry.load();
        if x < width && y < height {
            self.position = Some((x, y));
            self.focus
                .store((u32::from(x) << 16) | u32::from(y), Ordering::Relaxed);
            return Ok(Some(ClientEvent::Pointer {
                client_id,
                buttons,
                x,
                y,
            }));
        }
        if generation != self.initial_generation {
            // After a resize, pointer events sent for the old size may still
            // be in flight; drop them instead of ending the session.
            return Ok(None);
        }
        if self.encodings.pointer_motion_change {
            // A relative event sent before the client switched to absolute
            // positions: keep its buttons, without the motion.
            return Ok(self.position.map(|(x, y)| ClientEvent::Pointer {
                client_id,
                buttons,
                x,
                y,
            }));
        }
        Err(invalid("pointer outside framebuffer"))
    }
}

fn read_client_message(
    stream: &mut impl Read,
    session: &SyncSender<SessionInput>,
    events: &SyncSender<ClientEvent>,
    state: &mut ClientReader,
) -> io::Result<()> {
    let session_closed = || io::Error::new(io::ErrorKind::BrokenPipe, "session writer closed");
    let input_closed = || io::Error::new(io::ErrorKind::BrokenPipe, "input receiver closed");
    let client_id = state.client_id;
    let mut kind = [0];
    stream.read_exact(&mut kind)?;
    match kind[0] {
        0 => {
            let mut format = [0; 19];
            stream.read_exact(&mut format)?;
            session
                .send(SessionInput::PixelFormat(ServerPixelFormat::parse(
                    &format,
                )?))
                .map_err(|_| session_closed())?;
        }
        2 => {
            let mut header = [0; 3];
            stream.read_exact(&mut header)?;
            validate_zero_padding(&header[..1], "invalid SetEncodings padding")?;
            let count = usize::from(u16::from_be_bytes([header[1], header[2]]));
            if count > 65_536 / 4 {
                return Err(invalid("encoding list too large"));
            }
            let mut encodings = vec![0; count * 4];
            stream.read_exact(&mut encodings)?;
            let encodings = ClientEncodings::parse(
                encodings
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|encoding| i32::from_be_bytes(*encoding)),
            );
            state.encodings = encodings;
            if let Some(audio) = state.audio.as_ref().filter(|_| !encodings.audio) {
                audio.select(client_id, AudioSet::default());
            }
            session
                .send(SessionInput::Encodings(encodings))
                .map_err(|_| session_closed())?;
        }
        3 => {
            let mut request = [0; 9];
            stream.read_exact(&mut request)?;
            session
                .send(SessionInput::UpdateRequest(parse_update_request(request)?))
                .map_err(|_| session_closed())?;
        }
        4 => {
            let mut data = [0; 7];
            stream.read_exact(&mut data)?;
            if data[0] > 1 {
                return Err(invalid("invalid key event state"));
            }
            validate_zero_padding(&data[1..3], "invalid KeyEvent padding")?;
            events
                .send(ClientEvent::Key {
                    client_id,
                    keysym: u32::from_be_bytes(data[3..7].try_into().unwrap()),
                    down: data[0] != 0,
                })
                .map_err(|_| input_closed())?;
        }
        5 => {
            let mut data = [0; 5];
            stream.read_exact(&mut data)?;
            let mut extended = [0];
            if state.encodings.extended_mouse_buttons && data[0] & EXTENDED_POINTER_MARKER != 0 {
                stream.read_exact(&mut extended)?;
            }
            let x = u16::from_be_bytes([data[1], data[2]]);
            let y = u16::from_be_bytes([data[3], data[4]]);
            // Checked against the framebuffer geometry itself, not the
            // writer's, which may not have noticed a resize yet.
            if let Some(event) = state.pointer(data[0], extended[0], x, y)? {
                events.send(event).map_err(|_| input_closed())?;
            }
        }
        6 => {
            let mut header = [0; 7];
            stream.read_exact(&mut header)?;
            validate_zero_padding(&header[..3], "invalid ClientCutText padding")?;
            let len = i32::from_be_bytes(header[3..7].try_into().unwrap());
            let extended = len < 0 && state.encodings.extended_clipboard;
            let limit = if extended {
                MAX_EXTENDED_CUT_TEXT_BYTES
            } else {
                MAX_CLIPBOARD_TEXT_BYTES
            };
            let size = len.unsigned_abs() as usize;
            if (len < 0 && !extended) || size > limit {
                return Err(invalid("client clipboard text too large"));
            }
            let mut body = vec![0; size];
            stream.read_exact(&mut body)?;
            let text = if extended {
                let mut answer = Vec::new();
                let text = lock_channel(&state.clipboard)?.receive(&body, &mut answer)?;
                if !answer.is_empty() {
                    session
                        .send(SessionInput::Clipboard(answer))
                        .map_err(|_| session_closed())?;
                }
                text
            } else {
                Some(latin1_text(&body))
            };
            if let Some(text) = text {
                events
                    .send(ClientEvent::ClipboardText { client_id, text })
                    .map_err(|_| input_closed())?;
            }
        }
        CONTINUOUS_UPDATES_MESSAGE => {
            let mut data = [0; 9];
            stream.read_exact(&mut data)?;
            if data[0] > 1 {
                return Err(invalid("invalid EnableContinuousUpdates flag"));
            }
            let region = parse_update_request([
                1, data[1], data[2], data[3], data[4], data[5], data[6], data[7], data[8],
            ])?;
            session
                .send(SessionInput::ContinuousUpdates {
                    enable: data[0] != 0,
                    region,
                })
                .map_err(|_| session_closed())?;
        }
        FENCE_MESSAGE => {
            let (flags, payload) = read_fence(stream)?;
            session
                .send(SessionInput::Fence { flags, payload })
                .map_err(|_| session_closed())?;
        }
        AUDIO_MESSAGE => {
            let Some(audio) = state.audio.as_ref().filter(|_| state.encodings.audio) else {
                return Err(invalid("audio was not offered"));
            };
            let mut header = [0; 3];
            stream.read_exact(&mut header)?;
            let request = parse_audio_request(header, || {
                let mut body = [0];
                stream.read_exact(&mut body)?;
                Ok(body[0])
            })?;
            match request {
                AudioRequest::Select(selected) => audio.select(client_id, selected),
                AudioRequest::Microphone => {
                    let mut block = [0; MICROPHONE_BLOCK_BYTES];
                    stream.read_exact(&mut block)?;
                    audio.receive(client_id, &block)?;
                }
            }
        }
        _ => return Err(invalid("unknown client message")),
    }
    Ok(())
}

/// What a client advertised with SetEncodings.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ClientEncodings {
    desktop_size: bool,
    serve_scale: bool,
    serve_display: bool,
    serve_window: bool,
    window_preview: bool,
    capture_status: bool,
    input_status: bool,
    fence: bool,
    continuous_updates: bool,
    extended_clipboard: bool,
    audio: bool,
    /// QEMU Pointer Motion Change: the client sends relative motion on request.
    pointer_motion_change: bool,
    /// The client sends extended PointerEvents once acknowledged.
    extended_mouse_buttons: bool,
    /// Set when the client prefers Tight over Raw.
    tight: Option<TightSettings>,
}

impl ClientEncodings {
    fn parse(encodings: impl Iterator<Item = i32>) -> Self {
        let mut result = Self::default();
        let mut preferred = None;
        let mut quality = None;
        let mut compression = None;
        for encoding in encodings {
            match encoding {
                0 | tight::TIGHT_ENCODING => {
                    preferred.get_or_insert(encoding);
                }
                DESKTOP_SIZE_ENCODING => result.desktop_size = true,
                SERVE_SCALE_ENCODING => result.serve_scale = true,
                SERVE_DISPLAY_ENCODING => result.serve_display = true,
                SERVE_WINDOW_ENCODING => result.serve_window = true,
                WINDOW_PREVIEW_ENCODING => result.window_preview = true,
                CAPTURE_STATUS_ENCODING => result.capture_status = true,
                INPUT_STATUS_ENCODING => result.input_status = true,
                FENCE_ENCODING => result.fence = true,
                CONTINUOUS_UPDATES_ENCODING => result.continuous_updates = true,
                EXTENDED_CLIPBOARD_ENCODING => result.extended_clipboard = true,
                AUDIO_ENCODING => result.audio = true,
                POINTER_MOTION_CHANGE_ENCODING => result.pointer_motion_change = true,
                EXTENDED_MOUSE_BUTTONS_ENCODING => result.extended_mouse_buttons = true,
                level @ tight::QUALITY_LEVEL_0..=-23 => {
                    quality.get_or_insert((level - tight::QUALITY_LEVEL_0) as u8);
                }
                level @ tight::COMPRESS_LEVEL_0..=-247 => {
                    compression.get_or_insert((level - tight::COMPRESS_LEVEL_0) as u8);
                }
                _ => {}
            }
        }
        if preferred == Some(tight::TIGHT_ENCODING) {
            let defaults = TightSettings::default();
            result.tight = Some(TightSettings {
                quality,
                compression: compression.unwrap_or(defaults.compression),
            });
        }
        result
    }
}

struct PendingRequest {
    request: UpdateRequest,
    /// When an unchanged incremental request is answered with an empty update.
    deadline: Instant,
}

/// Read a Fence message body after its type byte.
fn read_fence(stream: &mut impl Read) -> io::Result<(u32, Vec<u8>)> {
    let mut header = [0; 8];
    stream.read_exact(&mut header)?;
    let flags = u32::from_be_bytes(header[3..7].try_into().unwrap());
    let length = usize::from(header[7]);
    if length > MAX_FENCE_PAYLOAD {
        return Err(invalid("fence payload is too long"));
    }
    let mut payload = vec![0; length];
    stream.read_exact(&mut payload)?;
    Ok((flags, payload))
}

/// When continuous updates may send the next update.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SendWindow {
    Open,
    /// The link has probably finished sending the update in flight.
    OpensAt(Instant),
    /// Wait for a fence acknowledgement.
    Closed,
}

/// Flow control for continuous updates. Every pushed update is followed by
/// a fence; its acknowledgement shows the update was received and decoded.
/// While one update is in flight, the next is sent once the link has
/// probably finished transmitting everything before it, judged from the
/// measured throughput. Waiting for the acknowledgement as well would leave
/// the link idle for a round trip every frame; sending earlier would queue
/// stale frames.
#[derive(Debug, Default)]
struct FlowControl {
    in_flight: std::collections::VecDeque<(u32, usize, Instant)>,
    next_fence: u32,
    /// Recent throughput samples in bytes per second.
    samples: std::collections::VecDeque<f64>,
    /// When the previous acknowledgement arrived.
    last_acknowledgement: Option<Instant>,
    /// When the link is expected to finish transmitting what was sent.
    link_free: Option<Instant>,
    /// Shortest round trip of a bare fence: the link's fixed delay.
    base_delay: Option<Duration>,
    /// When the unanswered probe fence was sent.
    probe_sent: Option<Instant>,
    last_probe: Option<Instant>,
}

/// Throughput samples kept; the estimate is their maximum.
const FLOW_SAMPLES: usize = 8;
/// Updates are paced as if the link were this fraction of its estimated
/// throughput, so an estimate that is a little high, as after a burst,
/// drains instead of building a queue.
const FLOW_PACING: f64 = 0.95;
/// Payload of probe fences; update fences carry four-byte sequence numbers.
const FLOW_PROBE: [u8; 1] = [0xff];
/// How often the round trip is re-measured while nothing is in flight.
const FLOW_PROBE_INTERVAL: Duration = Duration::from_secs(1);

impl FlowControl {
    /// Whether to send a probe fence now: only on an idle link, so its
    /// round trip carries no transmission or queueing time.
    fn probe_due(&self, now: Instant) -> bool {
        self.in_flight.is_empty()
            && self.probe_sent.is_none()
            && self
                .last_probe
                .is_none_or(|last| now.saturating_duration_since(last) >= FLOW_PROBE_INTERVAL)
    }

    fn probing(&mut self, now: Instant) -> &'static [u8] {
        self.probe_sent = Some(now);
        self.last_probe = Some(now);
        &FLOW_PROBE
    }

    /// Estimated link throughput in bytes per second.
    fn throughput(&self) -> Option<f64> {
        self.samples.iter().copied().reduce(f64::max)
    }

    fn window(&self) -> SendWindow {
        match self.in_flight.len() {
            0 => SendWindow::Open,
            count if count >= MAX_UPDATES_IN_FLIGHT => SendWindow::Closed,
            _ => self
                .link_free
                .map_or(SendWindow::Closed, SendWindow::OpensAt),
        }
    }

    /// Record an update of `bytes` written at `sent`; returns the fence
    /// payload to send after it.
    fn sent(&mut self, bytes: usize, sent: Instant) -> [u8; 4] {
        let sequence = self.next_fence;
        self.next_fence = self.next_fence.wrapping_add(1);
        self.in_flight.push_back((sequence, bytes, sent));
        // A client that never answers fences cannot grow this without bound.
        if self.in_flight.len() > 16 {
            self.in_flight.pop_front();
        }
        // Updates leave the link in order: this one starts once the link
        // has finished the ones before it.
        self.link_free = self.throughput().map(|rate| {
            self.link_free.map_or(sent, |free| free.max(sent))
                + Duration::from_secs_f64(bytes as f64 / (rate * FLOW_PACING))
        });
        sequence.to_be_bytes()
    }

    fn acknowledged(&mut self, payload: &[u8], now: Instant) {
        if payload == FLOW_PROBE {
            if let Some(sent) = self.probe_sent.take() {
                let round_trip = now.saturating_duration_since(sent);
                self.base_delay = Some(
                    self.base_delay
                        .map_or(round_trip, |base| base.min(round_trip)),
                );
            }
            return;
        }
        let Ok(sequence) = <[u8; 4]>::try_from(payload).map(u32::from_be_bytes) else {
            return;
        };
        let Some(position) = self.in_flight.iter().position(|entry| entry.0 == sequence) else {
            return;
        };
        let (_, bytes, sent) = self.in_flight[position];
        self.in_flight.drain(..=position);
        let previous = self.last_acknowledgement.replace(now);
        if position > 0 {
            return;
        }
        // Two upper bounds on this update's transmission time, so bytes over
        // either never overestimates the throughput: the delay beyond the
        // link's fixed round trip, and, because updates are delivered in
        // order, the gap since the previous acknowledgement. The smaller one
        // excludes queueing (the first can include it) and idle time (the
        // second can). The maximum of recent samples is the estimate.
        let beyond_delay = self
            .base_delay
            .map(|base| now.saturating_duration_since(sent).saturating_sub(base));
        let since_previous = previous.map(|previous| now.saturating_duration_since(previous));
        let transfer = match (beyond_delay, since_previous) {
            (Some(beyond), Some(gap)) => beyond.min(gap),
            (Some(bound), None) | (None, Some(bound)) => bound,
            (None, None) => return,
        }
        .max(Duration::from_micros(500));
        if self.samples.len() == FLOW_SAMPLES {
            self.samples.pop_front();
        }
        self.samples
            .push_back(bytes as f64 / transfer.as_secs_f64());
    }
}

/// Wait for work or a future pacing deadline. An expired link deadline is
/// irrelevant once there are no changed pixels: wait for the next wake-up.
fn server_wait_timeout(
    performance: PerformanceMode,
    mut timeout: Duration,
    continuous: bool,
    window: SendWindow,
    now: Instant,
) -> Duration {
    if continuous
        && let SendWindow::OpensAt(at) = window
        && (performance == PerformanceMode::Standard || at > now)
    {
        timeout = timeout.min(at.saturating_duration_since(now));
    }
    if performance == PerformanceMode::Standard || timeout.is_zero() {
        timeout.max(Duration::from_millis(1))
    } else {
        timeout
    }
}

#[allow(clippy::too_many_arguments)]
fn write_client_updates(
    stream: &mut (impl Read + Write),
    session: &SessionShared,
    client_id: u64,
    clipboard: &Mutex<ClipboardChannel>,
    announced_relative: &AtomicBool,
    receiver: &std::sync::mpsc::Receiver<SessionInput>,
    wake_queued: &AtomicBool,
    mut generation: u64,
    tile_count: usize,
) -> io::Result<()> {
    let shared = &session.framebuffer;
    let mut seen_revisions = vec![u64::MAX; tile_count];
    let mut pixel_format = ServerPixelFormat::DEFAULT;
    let mut encodings = ClientEncodings::default();
    let mut output = Vec::new();
    let mut clipboard_revision = 0;
    let mut pending: Option<PendingRequest> = None;
    // Set once the framebuffer has been resized; requests sized for the old
    // framebuffer are then clipped instead of ending the session.
    let mut resized = false;
    // The region continuous updates cover, while they are enabled.
    let mut continuous: Option<UpdateRequest> = None;
    let mut announced_continuous = false;
    let mut flow = FlowControl::default();
    // The pointer mode announced since the client last set its encodings:
    // `Some(true)` for relative motion.
    let mut pointer_mode: Option<bool> = None;
    let mut announced_scale = 0;
    let mut announced_displays = 0;
    let mut announced_window = None;
    let mut announced_pictures = false;
    // Set while the client waits for a window list newer than this revision.
    let mut awaited_list: Option<u64> = None;
    // Windows the client waits for pictures of, each newer than a revision.
    let mut awaited_pictures: Vec<(u32, u64)> = Vec::new();
    // Viewers assume a live picture until told otherwise.
    let mut announced_status = CaptureStatus::Live.code();
    // And that the host accepts their input.
    let mut announced_input = InputStatus::Accepted.code();
    // And that it offers no sound.
    let mut announced_audio = AudioSet::default();
    let mut encoder = SessionEncoder {
        priority: session.priority,
        performance: session.performance,
        focus: Arc::clone(&session.focus),
        relative: Arc::clone(&session.relative_pointer),
        pool: None,
        thread_setup: session.thread_setup,
    };
    // Pseudo-encoding rectangles waiting to be sent.
    let mut pseudo: Vec<PseudoRect> = Vec::new();
    loop {
        send_pending_clipboard(
            stream,
            &session.clipboard,
            clipboard,
            client_id,
            &mut clipboard_revision,
        )?;
        // Between updates, ahead of the next one: sound is small and late
        // sound is useless.
        if encodings.audio && session.authenticated {
            let blocks = session.audio.take_sound(client_id);
            if !blocks.is_empty() {
                let mut messages = Vec::new();
                for block in &blocks {
                    sound_message(block, &mut messages);
                }
                stream.write_all(&messages)?;
            }
        }
        let (current_generation, width, height) = {
            let fb = shared
                .lock()
                .map_err(|_| invalid("framebuffer lock is poisoned"))?;
            let (width, height) = fb.framebuffer.dimensions();
            (fb.generation, width, height)
        };
        let scale = session.serve_scale.load(Ordering::Acquire);
        if encodings.serve_scale && scale != 0 && scale != announced_scale {
            pseudo.retain(|rect| rect.encoding != SERVE_SCALE_ENCODING);
            pseudo.push(PseudoRect {
                encoding: SERVE_SCALE_ENCODING,
                x: 0,
                y: 0,
                width: u16::from(scale),
                height: 0,
                body: None,
            });
            announced_scale = scale;
        }
        let displays = session.serve_display.load(Ordering::Acquire);
        if encodings.serve_display && displays != 0 && displays != announced_displays {
            pseudo.retain(|rect| rect.encoding != SERVE_DISPLAY_ENCODING);
            pseudo.push(PseudoRect {
                encoding: SERVE_DISPLAY_ENCODING,
                x: displays >> 8,
                y: displays & 0xff,
                width: 0,
                height: 0,
                body: None,
            });
            announced_displays = displays;
        }
        if encodings.serve_window && session.authenticated {
            let served = session.windows.served();
            if served != announced_window
                && let Some(window) = served
            {
                let (state, id) = window_status_fields(window);
                pseudo.retain(|rect| (rect.encoding, rect.y) != (SERVE_WINDOW_ENCODING, 0));
                pseudo.push(PseudoRect {
                    encoding: SERVE_WINDOW_ENCODING,
                    x: state,
                    y: 0,
                    width: (id >> 16) as u16,
                    height: id as u16,
                    body: None,
                });
                announced_window = served;
            }
            if let Some(list) =
                awaited_list.and_then(|revision| session.windows.list_after(revision))
            {
                pseudo.push(PseudoRect {
                    encoding: SERVE_WINDOW_ENCODING,
                    x: 0,
                    y: WINDOW_LIST_KIND,
                    width: list.count,
                    height: 0,
                    body: Some(list.body),
                });
                awaited_list = None;
            }
            if encodings.window_preview
                && announced_window.is_some()
                && !announced_pictures
                && session.windows.pictures_offered()
            {
                pseudo.push(PseudoRect {
                    encoding: WINDOW_PREVIEW_ENCODING,
                    x: 0,
                    y: 0,
                    width: 0,
                    height: 0,
                    body: None,
                });
                announced_pictures = true;
            }
            awaited_pictures.retain(|&(id, revision)| {
                let Some(picture) = session.windows.picture_after(id, revision) else {
                    return true;
                };
                pseudo.retain(|rect| {
                    (rect.encoding, rect.x, rect.y)
                        != (WINDOW_PREVIEW_ENCODING, (id >> 16) as u16, id as u16)
                });
                pseudo.push(PseudoRect {
                    encoding: WINDOW_PREVIEW_ENCODING,
                    x: (picture.id >> 16) as u16,
                    y: picture.id as u16,
                    width: picture.width,
                    height: picture.height,
                    body: Some(picture.body),
                });
                false
            });
        }
        let status = session.capture_status.load(Ordering::Acquire);
        if encodings.capture_status && status != announced_status {
            pseudo.retain(|rect| rect.encoding != CAPTURE_STATUS_ENCODING);
            pseudo.push(PseudoRect {
                encoding: CAPTURE_STATUS_ENCODING,
                x: status,
                y: 0,
                width: 0,
                height: 0,
                body: None,
            });
            announced_status = status;
        }
        let input_status = session.input_status.load(Ordering::Acquire);
        if encodings.input_status && input_status != announced_input {
            pseudo.retain(|rect| rect.encoding != INPUT_STATUS_ENCODING);
            pseudo.push(PseudoRect {
                encoding: INPUT_STATUS_ENCODING,
                x: input_status,
                y: 0,
                width: 0,
                height: 0,
                body: None,
            });
            announced_input = input_status;
        }
        let audio = session.audio.offer();
        if encodings.audio && session.authenticated && audio != announced_audio {
            pseudo.retain(|rect| rect.encoding != AUDIO_ENCODING);
            pseudo.push(PseudoRect {
                encoding: AUDIO_ENCODING,
                x: u16::from(audio.code()),
                y: 0,
                width: 0,
                height: 0,
                body: None,
            });
            announced_audio = audio;
        }
        if encodings.pointer_motion_change {
            let relative = session.relative_pointer.load(Ordering::Acquire);
            if pointer_mode != Some(relative) {
                pseudo.retain(|rect| rect.encoding != POINTER_MOTION_CHANGE_ENCODING);
                // QEMU's layout: x is 1 for absolute and 0 for relative, and
                // the rectangle spans the framebuffer.
                pseudo.push(PseudoRect {
                    encoding: POINTER_MOTION_CHANGE_ENCODING,
                    x: u16::from(!relative),
                    y: 0,
                    width,
                    height,
                    body: None,
                });
                pointer_mode = Some(relative);
            }
        }
        // Clients receiving continuous updates take them at once; others
        // with their next requested update, so no update arrives that they
        // did not ask for.
        if continuous.is_some() && !pseudo.is_empty() {
            write_pseudo_update(stream, &pseudo, announced_relative)?;
            pseudo.clear();
        }
        let tight = encodings.tight.filter(|_| pixel_format.has_tight_pixels());
        let mut window = flow.window();
        if current_generation != generation {
            if !encodings.desktop_size {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    "desktop size changed and the client does not support DesktopSize",
                ));
            }
            resized = true;
            // Answer the next request with the new size, or send it right
            // away to a client receiving continuous updates; the client then
            // asks for pixels of the new framebuffer.
            if pending.take().is_some() || continuous.is_some() {
                write_desktop_size(stream, width, height)?;
                generation = current_generation;
                let tiles = usize::from(width).div_ceil(SERVER_TILE_SIZE)
                    * usize::from(height).div_ceil(SERVER_TILE_SIZE);
                seen_revisions = vec![u64::MAX; tiles];
                continue;
            }
        } else if let Some(waiting) = &pending {
            let update = prepare_update(
                shared,
                &seen_revisions,
                waiting.request,
                resized,
                generation,
            )?;
            if let Some(update) = update
                && (!update.rectangles.is_empty()
                    || !pseudo.is_empty()
                    || Instant::now() >= waiting.deadline)
            {
                let bytes = write_prepared_update(
                    stream,
                    shared,
                    &mut seen_revisions,
                    &mut output,
                    pixel_format,
                    tight,
                    update,
                    generation,
                    &mut encoder,
                    &pseudo,
                )?;
                note_pseudo_sent(&pseudo, announced_relative);
                pseudo.clear();
                // Track requested updates too, so flow control knows what is
                // still on the wire when continuous updates start.
                if encodings.fence {
                    let payload = flow.sent(bytes, Instant::now());
                    stream
                        .write_all(&fence_message(FENCE_REQUEST | FENCE_BLOCK_BEFORE, &payload))?;
                }
                pending = None;
            }
        } else if let Some(region) = continuous {
            let now = Instant::now();
            if flow.probe_due(now) {
                let probe = flow.probing(now);
                stream.write_all(&fence_message(FENCE_REQUEST | FENCE_BLOCK_BEFORE, probe))?;
            }
            let open = match window {
                SendWindow::Open => true,
                SendWindow::OpensAt(at) => Instant::now() >= at,
                SendWindow::Closed => false,
            };
            if open
                && let Some(update) =
                    prepare_update(shared, &seen_revisions, region, true, generation)?
                && !update.rectangles.is_empty()
            {
                let bytes = write_prepared_update(
                    stream,
                    shared,
                    &mut seen_revisions,
                    &mut output,
                    pixel_format,
                    tight,
                    update,
                    generation,
                    &mut encoder,
                    &[],
                )?;
                let payload = flow.sent(bytes, Instant::now());
                stream.write_all(&fence_message(FENCE_REQUEST | FENCE_BLOCK_BEFORE, &payload))?;
                window = flow.window();
            }
        }
        let now = Instant::now();
        let mut timeout = SERVER_IDLE_WAKE_INTERVAL;
        if let Some(waiting) = &pending
            && current_generation == generation
        {
            timeout = waiting.deadline.saturating_duration_since(now);
        }
        timeout = server_wait_timeout(
            session.performance,
            timeout,
            continuous.is_some(),
            window,
            now,
        );
        match receiver.recv_timeout(timeout) {
            Ok(SessionInput::PixelFormat(format)) => pixel_format = format,
            Ok(SessionInput::Encodings(advertised)) => {
                if advertised.extended_mouse_buttons && !encodings.extended_mouse_buttons {
                    // An empty rectangle acknowledges extended PointerEvents.
                    pseudo.push(PseudoRect {
                        encoding: EXTENDED_MOUSE_BUTTONS_ENCODING,
                        x: 0,
                        y: 0,
                        width: 0,
                        height: 0,
                        body: None,
                    });
                }
                // Announce the pointer mode again: a client that set its
                // encodings may have reset its own.
                pointer_mode = None;
                if advertised.extended_clipboard && !encodings.extended_clipboard {
                    let mut message = Vec::new();
                    lock_channel(clipboard)?.announce(&mut message);
                    stream.write_all(&message)?;
                }
                announced_scale = 0;
                announced_displays = 0;
                announced_window = None;
                announced_pictures = false;
                if !advertised.pointer_motion_change {
                    announced_relative.store(false, Ordering::Release);
                }
                encodings = advertised;
                // Continuous updates rely on fences for flow control.
                if encodings.continuous_updates && encodings.fence && !announced_continuous {
                    stream.write_all(&[CONTINUOUS_UPDATES_MESSAGE])?;
                    announced_continuous = true;
                }
            }
            Ok(SessionInput::Clipboard(answer)) => stream.write_all(&answer)?,
            Ok(SessionInput::UpdateRequest(request)) => {
                // Continuous updates already cover incremental requests.
                if continuous.is_none() || !request.incremental {
                    pending = Some(PendingRequest {
                        request,
                        deadline: if request.incremental {
                            Instant::now() + SERVER_EMPTY_UPDATE_INTERVAL
                        } else {
                            Instant::now()
                        },
                    });
                }
            }
            Ok(SessionInput::ContinuousUpdates { enable, region }) => {
                if !announced_continuous {
                    return Err(invalid("continuous updates were not offered"));
                }
                if enable {
                    continuous = Some(region);
                } else if continuous.take().is_some() {
                    flow = FlowControl::default();
                    stream.write_all(&[CONTINUOUS_UPDATES_MESSAGE])?;
                }
            }
            Ok(SessionInput::Fence { flags, payload }) => {
                if flags & FENCE_REQUEST != 0 {
                    if let Some(value) = payload.strip_prefix(SERVE_SCALE_FENCE) {
                        if !encodings.serve_scale
                            || !encodings.desktop_size
                            || session.serve_scale.load(Ordering::Acquire) == 0
                            || value.len() != 1
                            || !(25..=100).contains(&value[0])
                        {
                            return Err(invalid("invalid served-size request"));
                        }
                        session
                            .requested_serve_scale
                            .store(value[0], Ordering::Release);
                    }
                    if let Some(value) = payload.strip_prefix(SERVE_DISPLAY_FENCE) {
                        // A number past the attached count is accepted: the
                        // viewer may not yet know that a display was unplugged.
                        if !encodings.serve_display
                            || !encodings.desktop_size
                            || session.serve_display.load(Ordering::Acquire) == 0
                            || value.len() != 1
                            || value[0] > MAX_SERVED_DISPLAYS
                        {
                            return Err(invalid("invalid display request"));
                        }
                        session.request_source(SourceRequest::Display(value[0]))?;
                    }
                    if let Some(value) = payload.strip_prefix(SERVE_WINDOW_FENCE) {
                        let request = parse_window_request(value)
                            .filter(|_| {
                                encodings.serve_window
                                    && encodings.desktop_size
                                    && session.authenticated
                                    && session.windows.served().is_some()
                            })
                            .ok_or_else(|| invalid("invalid window request"))?;
                        match request {
                            WindowRequest::List => {
                                awaited_list = Some(session.windows.request_list());
                            }
                            // Pictures are offered on their own: older
                            // hosts do not know this request.
                            WindowRequest::Preview(id) => {
                                if !encodings.window_preview || !session.windows.pictures_offered()
                                {
                                    return Err(invalid("invalid window picture request"));
                                }
                                // The newest request for a window counts.
                                awaited_pictures.retain(|(waiting, _)| *waiting != id);
                                if awaited_pictures.len() >= MAX_HOST_WINDOWS {
                                    awaited_pictures.remove(0);
                                }
                                awaited_pictures.push((id, session.windows.request_picture(id)));
                            }
                            // The window may have closed since it was listed.
                            WindowRequest::Serve(id) => {
                                session.request_source(SourceRequest::Window(id))?;
                            }
                        }
                    }
                    // Messages are handled in order, which satisfies every
                    // supported flag.
                    stream.write_all(&fence_message(flags & FENCE_SUPPORTED_FLAGS, &payload))?;
                } else {
                    flow.acknowledged(&payload, Instant::now());
                }
            }
            Ok(SessionInput::Wake) => wake_queued.store(false, Ordering::Release),
            Ok(SessionInput::Closed(error)) => return Err(error),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "client reader stopped",
                ));
            }
        }
    }
}

/// Write a prepared update with Tight when the client accepts it, otherwise
/// Raw. Returns the bytes written.
#[allow(clippy::too_many_arguments)]
fn write_prepared_update(
    stream: &mut (impl Read + Write),
    shared: &Arc<Mutex<ServerFramebuffer>>,
    seen_revisions: &mut [u64],
    output: &mut Vec<u8>,
    pixel_format: ServerPixelFormat,
    tight: Option<TightSettings>,
    mut update: PreparedUpdate,
    generation: u64,
    encoder: &mut SessionEncoder,
    pseudo: &[PseudoRect],
) -> io::Result<usize> {
    if tight.is_none() && encoder.priority != UpdatePriority::Whole {
        let rects = priority_rects(&update.rectangles, shared, encoder)?;
        update.rectangles = rects
            .into_iter()
            .map(|(x, y, width, height)| ServerRect {
                x: x as u16,
                y: y as u16,
                width: width as u16,
                height: height as u16,
                tile_index: None,
                revision: 0,
            })
            .collect();
    }
    match tight {
        Some(settings) => write_tight_update(
            stream,
            shared,
            seen_revisions,
            output,
            settings,
            update,
            generation,
            encoder,
            pseudo,
        ),
        None => write_update(
            stream,
            shared,
            seen_revisions,
            output,
            pixel_format,
            update,
            generation,
            pseudo,
        ),
    }
}

fn write_desktop_size(stream: &mut (impl Read + Write), width: u16, height: u16) -> io::Result<()> {
    write_pseudo_update(
        stream,
        &[PseudoRect {
            encoding: DESKTOP_SIZE_ENCODING,
            x: 0,
            y: 0,
            width,
            height,
            body: None,
        }],
        &AtomicBool::new(false),
    )
}

/// A rectangle that carries a pseudo-encoding instead of pixels.
#[derive(Clone, Debug, PartialEq, Eq)]
struct PseudoRect {
    encoding: i32,
    x: u16,
    y: u16,
    width: u16,
    height: u16,
    /// What follows the header; only window lists and pictures have one.
    body: Option<Arc<[u8]>>,
}

impl PseudoRect {
    fn header(&self, output: &mut Vec<u8>) {
        for value in [self.x, self.y, self.width, self.height] {
            output.extend_from_slice(&value.to_be_bytes());
        }
        output.extend_from_slice(&self.encoding.to_be_bytes());
    }
}

/// The FramebufferUpdate header for `count` rectangles after `pseudo`.
fn update_header(output: &mut Vec<u8>, pseudo: &[PseudoRect], count: usize) -> io::Result<()> {
    let total = u16::try_from(pseudo.len() + count)
        .map_err(|_| invalid("too many changed framebuffer rectangles"))?;
    output.extend_from_slice(&[0, 0]);
    output.extend_from_slice(&total.to_be_bytes());
    for rect in pseudo {
        rect.header(output);
        output.extend_from_slice(rect.body.as_deref().unwrap_or_default());
    }
    Ok(())
}

/// After `pseudo` went out, record the pointer mode it announced: the
/// client's reader interprets pointer events in that mode from now on.
fn note_pseudo_sent(pseudo: &[PseudoRect], announced_relative: &AtomicBool) {
    if let Some(rect) = pseudo
        .iter()
        .rev()
        .find(|rect| rect.encoding == POINTER_MOTION_CHANGE_ENCODING)
    {
        // Events already in flight still use the old mode; the reader
        // recognizes them by their coordinates.
        announced_relative.store(rect.x == 0, Ordering::Release);
    }
}

/// Write a FramebufferUpdate holding only pseudo-encoding rectangles.
fn write_pseudo_update(
    stream: &mut impl Write,
    pseudo: &[PseudoRect],
    announced_relative: &AtomicBool,
) -> io::Result<()> {
    let mut message = Vec::with_capacity(4 + 12 * pseudo.len());
    update_header(&mut message, pseudo, 0)?;
    stream.write_all(&message)?;
    note_pseudo_sent(pseudo, announced_relative);
    Ok(())
}

#[derive(Clone, Copy)]
struct ServerRect {
    x: u16,
    y: u16,
    width: u16,
    height: u16,
    tile_index: Option<usize>,
    revision: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ServerPixelFormat {
    bits_per_pixel: u8,
    big_endian: bool,
    red_max: u16,
    green_max: u16,
    blue_max: u16,
    red_shift: u8,
    green_shift: u8,
    blue_shift: u8,
}

impl ServerPixelFormat {
    const DEFAULT: Self = Self {
        bits_per_pixel: 32,
        big_endian: false,
        red_max: 255,
        green_max: 255,
        blue_max: 255,
        red_shift: 16,
        green_shift: 8,
        blue_shift: 0,
    };

    fn parse(bytes: &[u8; 19]) -> io::Result<Self> {
        let bits_per_pixel = bytes[3];
        let depth = bytes[4];
        let big_endian = match bytes[5] {
            0 => false,
            1 => true,
            _ => return Err(invalid("invalid pixel format byte order")),
        };
        if !matches!(bits_per_pixel, 8 | 16 | 32) || depth == 0 || depth > bits_per_pixel {
            return Err(invalid("unsupported pixel format bit depth"));
        }
        if bytes[6] != 1 || bytes[..3] != [0; 3] || bytes[16..] != [0; 3] {
            return Err(invalid("unsupported non-true-color pixel format"));
        }
        let format = Self {
            bits_per_pixel,
            big_endian,
            red_max: u16::from_be_bytes([bytes[7], bytes[8]]),
            green_max: u16::from_be_bytes([bytes[9], bytes[10]]),
            blue_max: u16::from_be_bytes([bytes[11], bytes[12]]),
            red_shift: bytes[13],
            green_shift: bytes[14],
            blue_shift: bytes[15],
        };
        let channels = [
            (format.red_max, format.red_shift),
            (format.green_max, format.green_shift),
            (format.blue_max, format.blue_shift),
        ];
        let mut used_bits = 0u64;
        let mut total_depth = 0u32;
        for (maximum, shift) in channels {
            let width = u32::from(maximum)
                .checked_add(1)
                .filter(|size| size.is_power_of_two())
                .map(u32::trailing_zeros)
                .filter(|width| *width != 0)
                .ok_or_else(|| invalid("invalid true-color channel maximum"))?;
            let end = u32::from(shift) + width;
            if end > u32::from(bits_per_pixel) {
                return Err(invalid("true-color channel exceeds pixel width"));
            }
            let mask = u64::from(maximum) << shift;
            if used_bits & mask != 0 {
                return Err(invalid("true-color channels overlap"));
            }
            used_bits |= mask;
            total_depth += width;
        }
        if total_depth != u32::from(depth) {
            return Err(invalid("pixel format depth does not match channel widths"));
        }
        Ok(format)
    }

    fn bytes_per_pixel(self) -> usize {
        usize::from(self.bits_per_pixel / 8)
    }

    /// Tight's compact 3-byte pixels need three 8-bit channels in a 32-bit
    /// pixel; other formats are served as Raw.
    fn has_tight_pixels(self) -> bool {
        self.bits_per_pixel == 32
            && self.red_max == 255
            && self.green_max == 255
            && self.blue_max == 255
    }

    fn encode_row(self, pixels: &[u32], output: &mut Vec<u8>) {
        if self == Self::DEFAULT {
            // The framebuffer already stores 0x00RRGGBB, the default wire layout.
            output.reserve(pixels.len() * 4);
            for pixel in pixels {
                output.extend_from_slice(&pixel.to_le_bytes());
            }
        } else {
            for pixel in pixels {
                self.encode(*pixel, output);
            }
        }
    }

    fn encode(self, rgb: u32, output: &mut Vec<u8>) {
        let red = (rgb >> 16) & 0xff;
        let green = (rgb >> 8) & 0xff;
        let blue = rgb & 0xff;
        let scale = |channel: u32, maximum: u16| (channel * u32::from(maximum) + 127) / 255;
        let packed = (scale(red, self.red_max) << self.red_shift)
            | (scale(green, self.green_max) << self.green_shift)
            | (scale(blue, self.blue_max) << self.blue_shift);
        let bytes = self.bytes_per_pixel();
        for index in 0..bytes {
            let shift_index = if self.big_endian {
                bytes - index - 1
            } else {
                index
            };
            output.push((packed >> (shift_index * 8)) as u8);
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct UpdateRequest {
    incremental: bool,
    x: u16,
    y: u16,
    width: u16,
    height: u16,
}

fn parse_update_request(bytes: [u8; 9]) -> io::Result<UpdateRequest> {
    if bytes[0] > 1 {
        return Err(invalid("invalid update request"));
    }
    Ok(UpdateRequest {
        incremental: bytes[0] != 0,
        x: u16::from_be_bytes([bytes[1], bytes[2]]),
        y: u16::from_be_bytes([bytes[3], bytes[4]]),
        width: u16::from_be_bytes([bytes[5], bytes[6]]),
        height: u16::from_be_bytes([bytes[7], bytes[8]]),
    })
}

fn validate_zero_padding(bytes: &[u8], message: &'static str) -> io::Result<()> {
    if bytes.iter().any(|byte| *byte != 0) {
        return Err(invalid(message));
    }
    Ok(())
}

struct PreparedUpdate {
    rectangles: Vec<ServerRect>,
    acknowledged: Vec<(usize, u64)>,
}

/// Select the rectangles that answer `request`. Returns `None` when the
/// framebuffer no longer has the dimensions the client was told about.
fn prepare_update(
    shared: &Arc<Mutex<ServerFramebuffer>>,
    seen_revisions: &[u64],
    request: UpdateRequest,
    clip_to_framebuffer: bool,
    generation: u64,
) -> io::Result<Option<PreparedUpdate>> {
    let UpdateRequest {
        incremental,
        x,
        y,
        width,
        height,
    } = request;
    let fb = shared
        .lock()
        .map_err(|_| invalid("framebuffer lock is poisoned"))?;
    if fb.generation != generation || seen_revisions.len() != fb.tile_revisions.len() {
        return Ok(None);
    }
    let request_x0 = usize::from(x);
    let request_y0 = usize::from(y);
    let mut request_x1 = request_x0 + usize::from(width);
    let mut request_y1 = request_y0 + usize::from(height);
    if request_x1 > fb.framebuffer.width() || request_y1 > fb.framebuffer.height() {
        // Requests sized for a previous framebuffer may still be in flight
        // after a resize; clip those instead of ending the session.
        if !clip_to_framebuffer {
            return Err(invalid("client requested pixels outside framebuffer"));
        }
        request_x1 = request_x1.min(fb.framebuffer.width());
        request_y1 = request_y1.min(fb.framebuffer.height());
    }

    let mut rectangles = Vec::new();
    let mut acknowledged = Vec::new();
    if !incremental && request_x0 < request_x1 && request_y0 < request_y1 {
        rectangles.push(ServerRect {
            x,
            y,
            width: (request_x1 - request_x0) as u16,
            height: (request_y1 - request_y0) as u16,
            tile_index: None,
            revision: 0,
        });
    }
    for (index, seen_revision) in seen_revisions.iter().enumerate() {
        let revision = fb.tile_revisions[index];
        let (tile_x, tile_y, tile_width, tile_height) = fb.tile_rect(index);
        let tile_x1 = tile_x + tile_width;
        let tile_y1 = tile_y + tile_height;
        let overlap_x0 = tile_x.max(request_x0);
        let overlap_y0 = tile_y.max(request_y0);
        let overlap_x1 = tile_x1.min(request_x1);
        let overlap_y1 = tile_y1.min(request_y1);
        if overlap_x0 >= overlap_x1 || overlap_y0 >= overlap_y1 {
            continue;
        }
        let covers_tile = overlap_x0 == tile_x
            && overlap_y0 == tile_y
            && overlap_x1 == tile_x1
            && overlap_y1 == tile_y1;
        if covers_tile {
            acknowledged.push((index, revision));
        }
        // Keep a partially requested tile pending so a later request for
        // the rest of that tile also receives the outstanding changes.
        if incremental && *seen_revision != revision {
            rectangles.push(ServerRect {
                x: overlap_x0 as u16,
                y: overlap_y0 as u16,
                width: (overlap_x1 - overlap_x0) as u16,
                height: (overlap_y1 - overlap_y0) as u16,
                tile_index: covers_tile.then_some(index),
                revision,
            });
        }
    }
    if rectangles.len() > usize::from(u16::MAX) {
        return Err(invalid("too many changed framebuffer rectangles"));
    }
    Ok(Some(PreparedUpdate {
        rectangles,
        acknowledged,
    }))
}

/// Snapshot all requested changed pixels under one framebuffer lock, then
/// write without that lock. A slow socket cannot mix later capture frames
/// into an update or block capture on network backpressure.
#[allow(clippy::too_many_arguments)]
fn write_update(
    stream: &mut (impl Read + Write),
    shared: &Arc<Mutex<ServerFramebuffer>>,
    seen_revisions: &mut [u64],
    output: &mut Vec<u8>,
    pixel_format: ServerPixelFormat,
    update: PreparedUpdate,
    generation: u64,
    pseudo: &[PseudoRect],
) -> io::Result<usize> {
    let snapshot = {
        let fb = shared
            .lock()
            .map_err(|_| invalid("framebuffer lock is poisoned"))?;
        let pixels = update
            .rectangles
            .iter()
            .map(|rect| usize::from(rect.width) * usize::from(rect.height))
            .sum();
        let mut snapshot = Vec::with_capacity(pixels);
        for rect in &update.rectangles {
            for row in usize::from(rect.y)..usize::from(rect.y) + usize::from(rect.height) {
                if fb.generation == generation {
                    let start = row * fb.framebuffer.width() + usize::from(rect.x);
                    snapshot.extend_from_slice(
                        &fb.framebuffer.pixels()[start..start + usize::from(rect.width)],
                    );
                } else {
                    snapshot.resize(snapshot.len() + usize::from(rect.width), 0);
                }
            }
        }
        snapshot
    };
    let mut written = 0;
    let mut position = 0;
    output.clear();
    update_header(output, pseudo, update.rectangles.len())?;
    for rect in &update.rectangles {
        output.extend_from_slice(&rect.x.to_be_bytes());
        output.extend_from_slice(&rect.y.to_be_bytes());
        output.extend_from_slice(&rect.width.to_be_bytes());
        output.extend_from_slice(&rect.height.to_be_bytes());
        output.extend_from_slice(&0i32.to_be_bytes());
        let width = usize::from(rect.width);
        for _ in 0..rect.height {
            pixel_format.encode_row(&snapshot[position..position + width], output);
            position += width;
            if output.len() >= SERVER_WRITE_CHUNK_BYTES {
                stream.write_all(output)?;
                written += output.len();
                output.clear();
            }
        }
        if let Some(index) = rect.tile_index {
            seen_revisions[index] = rect.revision;
        }
    }
    stream.write_all(output)?;
    written += output.len();
    output.clear();
    for (index, revision) in update.acknowledged {
        seen_revisions[index] = revision;
    }
    Ok(written)
}

/// Rows per Tight band when `workers` threads encode an update spanning
/// `rows` rows: about one band per thread, in whole tiles, between one tile
/// and Tight's height limit. Fewer, larger bands compress a little better;
/// more bands encode, travel, and decode in parallel.
fn band_rows(rows: usize, workers: usize) -> usize {
    (rows / workers.max(1) / SERVER_TILE_SIZE * SERVER_TILE_SIZE)
        .clamp(SERVER_TILE_SIZE, tight::MAX_RECT_HEIGHT)
}

/// Merge changed tiles into larger rectangles and split them into bands at
/// most `band_rows` tall and Tight's width limit wide. Merging only joins
/// rectangles that share a full edge, so the result covers exactly the same
/// pixels.
fn tight_rects(rects: &[ServerRect], band_rows: usize) -> Vec<(usize, usize, usize, usize)> {
    let band_rows = band_rows.clamp(1, tight::MAX_RECT_HEIGHT);
    // Rectangles arrive in row-major tile order, so horizontal neighbors are
    // consecutive.
    let mut runs: Vec<(usize, usize, usize, usize)> = Vec::new();
    for rect in rects {
        let (x, y, width, height) = (
            usize::from(rect.x),
            usize::from(rect.y),
            usize::from(rect.width),
            usize::from(rect.height),
        );
        if let Some(last) = runs.last_mut()
            && last.1 == y
            && last.3 == height
            && last.0 + last.2 == x
            && last.2 + width <= tight::MAX_RECT_WIDTH
        {
            last.2 += width;
        } else {
            runs.push((x, y, width, height));
        }
    }
    // Join runs with the run directly above that has the same columns.
    let mut merged: Vec<(usize, usize, usize, usize)> = Vec::with_capacity(runs.len());
    let mut open = std::collections::HashMap::new();
    for (x, y, width, height) in runs {
        if let Some(index) = open.remove(&(x, width, y)) {
            let above: &mut (usize, usize, usize, usize) = &mut merged[index];
            if above.3 + height <= band_rows {
                above.3 += height;
                open.insert((x, width, y + height), index);
                continue;
            }
        }
        open.insert((x, width, y + height), merged.len());
        merged.push((x, y, width, height));
    }
    let mut result = Vec::with_capacity(merged.len());
    for (x, y, width, height) in merged {
        for band_y in (y..y + height).step_by(band_rows) {
            for band_x in (x..x + width).step_by(tight::MAX_RECT_WIDTH) {
                result.push((
                    band_x,
                    band_y,
                    tight::MAX_RECT_WIDTH.min(x + width - band_x),
                    band_rows.min(y + height - band_y),
                ));
            }
        }
    }
    result
}

/// A rectangle's pixels, copied out of the framebuffer, with its size.
type Snapshot = (Vec<u32>, usize, usize);

/// Split only selected rectangles; never duplicate or omit requested pixels.
fn priority_rects(
    source: &[ServerRect],
    shared: &Arc<Mutex<ServerFramebuffer>>,
    encoder: &SessionEncoder,
) -> io::Result<Vec<(usize, usize, usize, usize)>> {
    let mut rects = Vec::new();
    for rect in source {
        let (x0, y0) = (usize::from(rect.x), usize::from(rect.y));
        let (x1, y1) = (x0 + usize::from(rect.width), y0 + usize::from(rect.height));
        let mut y = y0;
        while y < y1 {
            let height = (SERVER_TILE_SIZE - y % SERVER_TILE_SIZE).min(y1 - y);
            let mut x = x0;
            while x < x1 {
                let width = (SERVER_TILE_SIZE - x % SERVER_TILE_SIZE).min(x1 - x);
                if rects.len() == usize::from(u16::MAX) {
                    return Err(invalid("too many priority rectangles"));
                }
                rects.push((x, y, width, height));
                x += width;
            }
            y += height;
        }
    }
    let fb = shared
        .lock()
        .map_err(|_| invalid("framebuffer lock is poisoned"))?;
    let packed = encoder.focus.load(Ordering::Relaxed);
    let center = (fb.framebuffer.width() / 2, fb.framebuffer.height() / 2);
    let focus = if encoder.priority == UpdatePriority::Mouse
        && packed != u32::MAX
        && !encoder.relative.load(Ordering::Acquire)
    {
        ((packed >> 16) as usize, (packed & 0xffff) as usize)
    } else {
        center
    };
    let focus = (
        focus.0.min(fb.framebuffer.width() - 1) as i64,
        focus.1.min(fb.framebuffer.height() - 1) as i64,
    );
    rects.sort_by_cached_key(|&(x, y, width, height)| {
        if encoder.priority == UpdatePriority::Changes {
            let index = y / SERVER_TILE_SIZE * fb.tile_columns + x / SERVER_TILE_SIZE;
            // Geometry can change while preparing an update. Outdated pixels
            // will be sent black by the writer, then followed by DesktopSize.
            u64::MAX - fb.tile_revisions.get(index).copied().unwrap_or(0)
        } else {
            let dx = (2 * x + width) as i64 - 2 * focus.0;
            let dy = (2 * y + height) as i64 - 2 * focus.1;
            (dx * dx + dy * dy) as u64
        }
    });
    Ok(rects)
}

/// One update's rectangles for the encoder threads, which claim them in
/// order through `next`.
struct EncodeBatch {
    snapshots: Arc<Vec<Snapshot>>,
    settings: TightSettings,
    next: Arc<std::sync::atomic::AtomicUsize>,
    results: std::sync::mpsc::Sender<(usize, io::Result<Vec<u8>>)>,
}

/// Encoder threads for one client session. They start with its first large
/// update and stay, so later updates start no threads.
struct EncodePool {
    batches: Vec<std::sync::mpsc::Sender<EncodeBatch>>,
    workers: Vec<std::thread::JoinHandle<()>>,
}

impl EncodePool {
    fn new(threads: usize, thread_setup: Option<fn()>) -> io::Result<Self> {
        let mut pool = Self {
            batches: Vec::with_capacity(threads),
            workers: Vec::with_capacity(threads),
        };
        for _ in 0..threads {
            let (sender, receiver) = std::sync::mpsc::channel::<EncodeBatch>();
            pool.workers.push(
                std::thread::Builder::new()
                    .name("topvnc-encoder".into())
                    .spawn(move || {
                        if let Some(setup) = thread_setup {
                            setup();
                        }
                        for batch in receiver {
                            loop {
                                let index = batch.next.fetch_add(1, Ordering::Relaxed);
                                let Some((pixels, width, height)) = batch.snapshots.get(index)
                                else {
                                    break;
                                };
                                let mut body = Vec::new();
                                let result = tight::encode_rect(
                                    pixels,
                                    *width,
                                    *height,
                                    batch.settings,
                                    &mut body,
                                )
                                .map(|_| body);
                                // The session stopped waiting after an error.
                                if batch.results.send((index, result)).is_err() {
                                    break;
                                }
                            }
                        }
                    })?,
            );
            pool.batches.push(sender);
        }
        Ok(pool)
    }

    /// Encode `snapshots` and pass each body to `ready` in order, as soon as
    /// it and every body before it are done, so the first bands can be sent
    /// while later ones are still being encoded.
    fn encode(
        &self,
        snapshots: Vec<Snapshot>,
        settings: TightSettings,
        mut ready: impl FnMut(usize, &[u8]) -> io::Result<()>,
    ) -> io::Result<()> {
        let stopped = || io::Error::other("a Tight encoder thread stopped");
        let count = snapshots.len();
        let snapshots = Arc::new(snapshots);
        let next = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (results, receiver) = std::sync::mpsc::channel();
        for batch in &self.batches {
            batch
                .send(EncodeBatch {
                    snapshots: Arc::clone(&snapshots),
                    settings,
                    next: Arc::clone(&next),
                    results: results.clone(),
                })
                .map_err(|_| stopped())?;
        }
        // Once every thread finishes the batch, a missing body ends the wait.
        drop(results);
        let mut done: Vec<Option<Vec<u8>>> = (0..count).map(|_| None).collect();
        let mut next_ready = 0;
        while next_ready < count {
            let (index, body) = receiver.recv().map_err(|_| stopped())?;
            done[index] = Some(body?);
            while let Some(body) = done.get_mut(next_ready).and_then(Option::take) {
                ready(next_ready, &body)?;
                next_ready += 1;
            }
        }
        Ok(())
    }
}

impl Drop for EncodePool {
    fn drop(&mut self) {
        // Closing the channels ends the threads.
        self.batches.clear();
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

/// How many threads encode a large update.
fn encoder_threads() -> usize {
    std::thread::available_parallelism().map_or(1, usize::from)
}

/// A session's encoder threads, started on first use.
struct SessionEncoder {
    priority: UpdatePriority,
    performance: PerformanceMode,
    focus: Arc<std::sync::atomic::AtomicU32>,
    relative: Arc<AtomicBool>,
    pool: Option<EncodePool>,
    /// Runs first on every encoder thread; see [`ServerConfig::thread_setup`].
    thread_setup: Option<fn()>,
}

/// Write a prepared update with Tight encoding. The rectangles are copied
/// under one framebuffer lock, so every update shows a single captured frame,
/// then encoded without holding the lock. Large updates are encoded on
/// `pool`, which starts on first use, and each band is written as soon as it
/// is ready.
#[allow(clippy::too_many_arguments)]
fn write_tight_update(
    stream: &mut (impl Read + Write),
    shared: &Arc<Mutex<ServerFramebuffer>>,
    seen_revisions: &mut [u64],
    output: &mut Vec<u8>,
    settings: TightSettings,
    update: PreparedUpdate,
    generation: u64,
    encoder: &mut SessionEncoder,
    pseudo: &[PseudoRect],
) -> io::Result<usize> {
    let workers = encoder_threads();
    let rows = update
        .rectangles
        .iter()
        .map(|rect| usize::from(rect.y)..usize::from(rect.y) + usize::from(rect.height))
        .reduce(|all, rows| all.start.min(rows.start)..all.end.max(rows.end))
        .map_or(0, |rows| rows.len());
    let rects = if encoder.priority == UpdatePriority::Whole {
        tight_rects(&update.rectangles, band_rows(rows, workers))
    } else {
        priority_rects(&update.rectangles, shared, encoder)?
    };
    if rects.len() > usize::from(u16::MAX) {
        return Err(invalid("too many changed framebuffer rectangles"));
    }
    let snapshots = {
        let fb = shared
            .lock()
            .map_err(|_| invalid("framebuffer lock is poisoned"))?;
        let stride = fb.framebuffer.width();
        rects
            .iter()
            .map(|&(x, y, width, height)| {
                // After a resize the remaining area is sent black; the client
                // receives the new size in its next update.
                let pixels = if fb.generation == generation {
                    let mut pixels = Vec::with_capacity(width * height);
                    for row in y..y + height {
                        let start = row * stride + x;
                        pixels.extend_from_slice(&fb.framebuffer.pixels()[start..start + width]);
                    }
                    pixels
                } else {
                    vec![0; width * height]
                };
                (pixels, width, height)
            })
            .collect::<Vec<_>>()
    };
    let mut written = 0;
    output.clear();
    update_header(output, pseudo, rects.len())?;
    {
        let mut ready = |index: usize, body: &[u8]| -> io::Result<()> {
            let (x, y, width, height) = rects[index];
            for value in [x, y, width, height] {
                output.extend_from_slice(&(value as u16).to_be_bytes());
            }
            output.extend_from_slice(&tight::TIGHT_ENCODING.to_be_bytes());
            output.extend_from_slice(body);
            // Send bands as they become ready, so transmission overlaps the
            // encoding of the rest.
            if encoder.performance == PerformanceMode::Ultra
                || output.len() >= SERVER_STREAM_FLUSH_BYTES
            {
                stream.write_all(output)?;
                written += output.len();
                output.clear();
            }
            Ok(())
        };
        let pixels: usize = snapshots.iter().map(|(pixels, ..)| pixels.len()).sum();
        if workers > 1 && snapshots.len() > 1 && pixels >= SERVER_PARALLEL_ENCODE_PIXELS {
            let pool = match &mut encoder.pool {
                Some(pool) => pool,
                None => encoder
                    .pool
                    .insert(EncodePool::new(workers, encoder.thread_setup)?),
            };
            pool.encode(snapshots, settings, &mut ready)?;
        } else {
            for (index, (pixels, width, height)) in snapshots.iter().enumerate() {
                let mut body = Vec::new();
                tight::encode_rect(pixels, *width, *height, settings, &mut body)?;
                ready(index, &body)?;
            }
        }
    }
    stream.write_all(output)?;
    written += output.len();
    output.clear();
    for rect in &update.rectangles {
        if let Some(index) = rect.tile_index {
            seen_revisions[index] = rect.revision;
        }
    }
    for (index, revision) in update.acknowledged {
        seen_revisions[index] = revision;
    }
    Ok(written)
}

fn constant_time_equal(left: &[u8; 16], right: &[u8; 16]) -> bool {
    left.iter()
        .zip(right)
        .fold(0u8, |difference, (left, right)| difference | (left ^ right))
        == 0
}

/// Read one framebuffer update, calling `apply` after each raw rectangle arrives.
pub fn read_update_with(
    reader: &mut impl Read,
    frame_width: u16,
    frame_height: u16,
    scratch: &mut Vec<u8>,
    apply: impl FnMut(u16, u16, u16, u16, &[u8]) -> io::Result<()>,
) -> io::Result<()> {
    read_update_with_encoding(
        reader,
        frame_width,
        frame_height,
        scratch,
        Encoding::Raw,
        &mut UpdateDecoder::new(),
        apply,
    )
}

/// Read one framebuffer update. Every rectangle is decoded to 32-bit
/// B, G, R, X bytes before `apply` receives it.
pub fn read_update_with_encoding(
    reader: &mut impl Read,
    frame_width: u16,
    frame_height: u16,
    scratch: &mut Vec<u8>,
    selected_encoding: Encoding,
    decoder: &mut UpdateDecoder,
    apply: impl FnMut(u16, u16, u16, u16, &[u8]) -> io::Result<()>,
) -> io::Result<()> {
    read_update_inner(
        reader,
        true,
        (frame_width, frame_height),
        scratch,
        selected_encoding,
        decoder,
        || Ok(()),
        |_| {},
        |_| Ok(()),
        apply,
    )
}

/// Server messages about the update stream itself.
enum ServerControl<'a> {
    ServeScale(u8),
    ServeDisplay(ServedDisplays),
    ServeWindow(Option<ServedWindow>),
    WindowList(Vec<HostWindow>),
    WindowPreviewOffer,
    WindowPreview {
        id: u32,
        preview: WindowPreview,
    },
    CaptureStatus(CaptureStatus),
    InputStatus(InputStatus),
    AudioOffer(AudioSet),
    Sound(&'a [u8; SOUND_BLOCK_BYTES]),
    /// The server supports continuous updates, or stopped sending them.
    EndOfContinuousUpdates,
    Fence {
        flags: u32,
        payload: &'a [u8],
    },
    /// The server asks for relative pointer motion, or absolute positions.
    PointerMode {
        relative: bool,
    },
    /// The server accepts extended PointerEvents.
    ExtendedMouseButtons,
    /// Latin-1 clipboard text.
    CutText(&'a [u8]),
    /// An Extended Clipboard message.
    ExtendedCutText(&'a [u8]),
}

/// `started` runs once the FramebufferUpdate header arrives, before any
/// rectangle data is read, `rectangle` once per rectangle with its
/// encoding, and `control` for continuous-update and fence messages that
/// arrive before the update. With `exact`, nothing past the update is read
/// from `reader`; otherwise bytes read ahead stay in `decoder` for the next
/// call.
#[allow(clippy::too_many_arguments)]
fn read_update_inner(
    reader: &mut impl Read,
    exact: bool,
    (frame_width, frame_height): (u16, u16),
    scratch: &mut Vec<u8>,
    selected_encoding: Encoding,
    decoder: &mut UpdateDecoder,
    mut started: impl FnMut() -> io::Result<()>,
    mut rectangle: impl FnMut(i32),
    mut control: impl FnMut(ServerControl<'_>) -> io::Result<()>,
    mut apply: impl FnMut(u16, u16, u16, u16, &[u8]) -> io::Result<()>,
) -> io::Result<()> {
    let UpdateDecoder {
        messages,
        rects,
        pool,
    } = decoder;
    if exact {
        // Each call's reader starts at a message boundary, even when an
        // earlier call with this decoder failed partway.
        messages.reset();
    }
    messages.set_frame(frame_width, frame_height, selected_encoding);
    let mut pending = PendingRects::new();
    loop {
        let Some(message) = messages.next_message()? else {
            loop {
                match messages.read_from(reader, exact) {
                    Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                    Ok(_) => break,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(error) => return Err(error),
                }
            }
            continue;
        };
        match message {
            ServerMessage::UpdateStart => started()?,
            ServerMessage::DesktopSize { width, height } => {
                pending.apply_ready(true, pool, &mut apply)?;
                apply(0, 0, width, height, &[])?;
            }
            ServerMessage::ServeScale(percent) => control(ServerControl::ServeScale(percent))?,
            ServerMessage::ServeDisplay(displays) => {
                control(ServerControl::ServeDisplay(displays))?
            }
            ServerMessage::ServeWindow(served) => control(ServerControl::ServeWindow(served))?,
            ServerMessage::WindowList(windows) => control(ServerControl::WindowList(windows))?,
            ServerMessage::WindowPreviewOffer => control(ServerControl::WindowPreviewOffer)?,
            ServerMessage::WindowPreview { id, preview } => {
                control(ServerControl::WindowPreview { id, preview })?
            }
            ServerMessage::CaptureStatus(status) => control(ServerControl::CaptureStatus(status))?,
            ServerMessage::InputStatus(status) => control(ServerControl::InputStatus(status))?,
            ServerMessage::AudioOffer(offer) => control(ServerControl::AudioOffer(offer))?,
            ServerMessage::Sound(block) => control(ServerControl::Sound(block))?,
            ServerMessage::PointerMode { relative } => {
                control(ServerControl::PointerMode { relative })?
            }
            ServerMessage::ExtendedMouseButtons => control(ServerControl::ExtendedMouseButtons)?,
            ServerMessage::Rect(rect) => {
                rectangle(rect.encoding);
                let area = (rect.x, rect.y, rect.width, rect.height);
                match rects.decode(&rect, scratch)? {
                    Decoded::Wire(pixels) => pending.decoded(area, pixels, pool, &mut apply)?,
                    Decoded::Output => pending.decoded(area, scratch, pool, &mut apply)?,
                    Decoded::Jpeg(jpeg) => {
                        let mut data = pool.buffer();
                        data.clear();
                        data.extend_from_slice(jpeg);
                        pending.decode_jpeg(area, data, pool)?;
                    }
                }
                pending.apply_ready(false, pool, &mut apply)?;
            }
            ServerMessage::UpdateEnd => return pending.apply_ready(true, pool, &mut apply),
            // The bell is not used yet.
            ServerMessage::Bell => {}
            ServerMessage::CutText(text) => control(ServerControl::CutText(text))?,
            ServerMessage::ExtendedCutText(body) => control(ServerControl::ExtendedCutText(body))?,
            ServerMessage::EndOfContinuousUpdates => {
                control(ServerControl::EndOfContinuousUpdates)?
            }
            ServerMessage::Fence { flags, payload } => {
                control(ServerControl::Fence { flags, payload })?
            }
        }
    }
}

pub fn read_update(
    reader: &mut impl Read,
    framebuffer: &mut Framebuffer,
    scratch: &mut Vec<u8>,
) -> io::Result<()> {
    let (width, height) = framebuffer.dimensions();
    read_update_with(
        reader,
        width,
        height,
        scratch,
        |x, y, width, height, bytes| {
            if bytes.is_empty() {
                *framebuffer = Framebuffer::new(width, height)?;
                Ok(())
            } else {
                framebuffer.apply_raw(x, y, width, height, bytes)
            }
        },
    )
}

/// Sends input and control messages to the server. Clones share one
/// connection and one pointer mode, so a mode change and the input events
/// around it are ordered.
#[derive(Clone)]
pub struct InputWriter(Arc<Mutex<WriterState>>);

struct WriterState {
    stream: NativeStream,
    input: InputState,
    /// The messages of one call, reused.
    out: Vec<u8>,
    /// Takes text the host copied.
    on_clipboard: Option<Box<dyn Fn(String) + Send>>,
    /// Takes the host's sound.
    on_sound: Option<SoundReceiver>,
}

type SoundReceiver = Box<dyn FnMut(&[i16; SOUND_BLOCK_SAMPLES]) + Send>;

impl WriterState {
    /// Let `build` update the input state and write the messages it adds.
    fn write(
        &mut self,
        build: impl FnOnce(&mut InputState, &mut Vec<u8>) -> io::Result<()>,
    ) -> io::Result<()> {
        self.out.clear();
        build(&mut self.input, &mut self.out)?;
        if self.out.is_empty() {
            return Ok(());
        }
        self.stream.write_all(&self.out)
    }

    /// Let `receive` handle a clipboard message from the server, send its
    /// answer, and pass on the text it returns.
    fn clipboard(
        &mut self,
        receive: impl FnOnce(&mut InputState, &mut Vec<u8>) -> io::Result<Option<String>>,
    ) -> io::Result<()> {
        let mut text = None;
        self.write(|input, out| {
            text = receive(input, out)?;
            Ok(())
        })?;
        if let (Some(text), Some(deliver)) = (text, &self.on_clipboard) {
            deliver(text);
        }
        Ok(())
    }
}

impl InputWriter {
    fn new(stream: impl Into<NativeStream>, encodings: Vec<i32>) -> Self {
        Self(Arc::new(Mutex::new(WriterState {
            stream: stream.into(),
            input: InputState::new(encodings),
            out: Vec::new(),
            on_clipboard: None,
            on_sound: None,
        })))
    }

    fn state(&self) -> io::Result<std::sync::MutexGuard<'_, WriterState>> {
        self.0
            .lock()
            .map_err(|_| invalid("connection lock is poisoned"))
    }

    pub fn shutdown(&self) -> io::Result<()> {
        self.state()?.stream.shutdown(std::net::Shutdown::Both)
    }

    fn send(&self, bytes: &[u8]) -> io::Result<()> {
        self.state()?.stream.write_all(bytes)
    }

    pub fn request_update(&self, incremental: bool, width: u16, height: u16) -> io::Result<()> {
        self.send(&update_request(incremental, width, height))
    }

    /// Current host-wide served percentage, when the host offers control.
    pub fn serve_scale(&self) -> Option<u8> {
        self.state()
            .ok()
            .and_then(|state| state.input.serve_scale())
    }

    pub fn request_serve_scale(&self, percent: u8) -> io::Result<()> {
        self.state()?
            .write(|input, out| input.request_serve_scale(percent, out))
    }

    /// The sound the host offers.
    pub fn audio_offer(&self) -> AudioSet {
        self.state()
            .map(|state| state.input.audio_offer())
            .unwrap_or_default()
    }

    /// Turn on exactly `wanted`, as far as the host offers it. Host sound
    /// and the microphone are off until this is called.
    pub fn select_audio(&self, wanted: AudioSet) -> io::Result<()> {
        self.state()?.write(|input, out| {
            input.select_audio(wanted, out);
            Ok(())
        })
    }

    /// Send 10 ms of the microphone, encoded with [`AudioEncoder`]. Nothing
    /// is sent while the microphone is off.
    pub fn send_microphone(&self, block: &[u8; MICROPHONE_BLOCK_BYTES]) -> io::Result<()> {
        self.state()?.write(|input, out| {
            input.microphone(block, out);
            Ok(())
        })
    }

    /// Call `deliver` with each 10 ms of the host's sound. It runs on the
    /// thread that reads updates and must not block or use this writer.
    pub fn on_sound(
        &self,
        deliver: impl FnMut(&[i16; SOUND_BLOCK_SAMPLES]) + Send + 'static,
    ) -> io::Result<()> {
        self.state()?.on_sound = Some(Box::new(deliver));
        Ok(())
    }

    /// The host display served, when the host offers display switching.
    pub fn serve_display(&self) -> Option<ServedDisplays> {
        self.state()
            .ok()
            .and_then(|state| state.input.serve_display())
    }

    /// Whether the host can capture its desktop; live unless it said not.
    pub fn capture_status(&self) -> CaptureStatus {
        self.state()
            .map(|state| state.input.capture_status())
            .unwrap_or_default()
    }

    /// Whether the host accepts the input it injects; accepted unless it
    /// said not.
    pub fn input_status(&self) -> InputStatus {
        self.state()
            .map(|state| state.input.input_status())
            .unwrap_or_default()
    }

    /// Ask the host to serve `display`, numbered from 1, or 0 for all
    /// displays. The host's choice is shared by every viewer.
    pub fn request_serve_display(&self, display: u8) -> io::Result<()> {
        self.state()?
            .write(|input, out| input.request_serve_display(display, out))
    }

    /// Whether the host offers its app windows to this viewer.
    pub fn offers_windows(&self) -> bool {
        self.state().is_ok_and(|state| state.input.offers_windows())
    }

    /// The app window the host serves, or `None` while it serves a display.
    pub fn serve_window(&self) -> Option<ServedWindow> {
        self.state()
            .ok()
            .and_then(|state| state.input.serve_window())
    }

    /// The host's app windows, frontmost first, as last listed.
    pub fn host_windows(&self) -> Arc<[HostWindow]> {
        self.state()
            .map(|state| state.input.host_windows())
            .unwrap_or_default()
    }

    /// Ask the host to list its app windows.
    pub fn request_window_list(&self) -> io::Result<()> {
        self.state()?
            .write(|input, out| input.request_window(WindowRequest::List, out))
    }

    /// Ask the host to serve only the app window with this number from its
    /// list. The choice is shared by every viewer, and lasts until one asks
    /// for another window or a display.
    pub fn request_serve_window(&self, id: u32) -> io::Result<()> {
        self.state()?
            .write(|input, out| input.request_window(WindowRequest::Serve(id), out))
    }

    /// Whether the host sends pictures of its app windows to this viewer.
    pub fn offers_window_previews(&self) -> bool {
        self.state()
            .is_ok_and(|state| state.input.offers_window_previews())
    }

    /// The pictures of the host's windows received so far, by window
    /// number, oldest first.
    pub fn window_previews(&self) -> Vec<(u32, Arc<WindowPreview>)> {
        self.state()
            .map(|state| state.input.window_previews())
            .unwrap_or_default()
    }

    /// Changes whenever a picture arrives or pictures are offered.
    pub fn window_previews_revision(&self) -> u64 {
        self.state()
            .map(|state| state.input.window_previews_revision())
            .unwrap_or_default()
    }

    /// Ask the host for a picture of the app window with this number. It
    /// may be empty, when the host has none.
    pub fn request_window_preview(&self, id: u32) -> io::Result<()> {
        self.state()?
            .write(|input, out| input.request_window(WindowRequest::Preview(id), out))
    }

    pub fn key(&self, keysym: u32, down: bool) -> io::Result<()> {
        self.state()?.write(|input, out| {
            input.key(keysym, down, out);
            Ok(())
        })
    }

    /// Call `deliver` with text copied on the host. It runs on the thread
    /// that reads updates and must not block or use this writer.
    pub fn on_clipboard(&self, deliver: impl Fn(String) + Send + 'static) -> io::Result<()> {
        self.state()?.on_clipboard = Some(Box::new(deliver));
        Ok(())
    }

    /// Share clipboard text with the host (the default), or neither send
    /// nor accept any.
    pub fn set_clipboard_shared(&self, shared: bool) -> io::Result<()> {
        self.state()?.input.set_clipboard_shared(shared);
        Ok(())
    }

    /// The viewer's clipboard holds `text`: send it unless the host already
    /// has it. Returns `false` when it cannot be sent, being too long or
    /// having characters that a host limited to Latin-1 cannot receive.
    pub fn send_clipboard(&self, text: &str) -> io::Result<bool> {
        let mut sent = true;
        self.state()?.write(|input, out| {
            sent = input.send_clipboard(text, out)?;
            Ok(())
        })?;
        Ok(sent)
    }

    fn enable_continuous_updates(&self, enable: bool, width: u16, height: u16) -> io::Result<()> {
        self.send(&continuous_updates_message(enable, width, height))
    }

    fn fence(&self, flags: u32, payload: &[u8]) -> io::Result<()> {
        self.send(&fence_message(flags, payload))
    }

    /// The pointer is at (`x`, `y`) with `buttons` (`BUTTON_*` bits) held.
    /// While the server asks for relative motion, only button changes are
    /// sent.
    pub fn pointer(&self, buttons: u16, x: u16, y: u16) -> io::Result<()> {
        self.state()?.write(|input, out| {
            input.pointer(buttons, x, y, out);
            Ok(())
        })
    }

    /// The pointer moved by (`dx`, `dy`) device units with `buttons` held.
    /// While the server asks for absolute positions, only button changes
    /// are sent, at the last position.
    pub fn pointer_motion(&self, buttons: u16, dx: i32, dy: i32) -> io::Result<()> {
        self.state()?.write(|input, out| {
            input.pointer_motion(buttons, dx, dy, out);
            Ok(())
        })
    }

    /// Whether the server asks for relative motion: the viewer should lock
    /// and hide its pointer and send [`InputWriter::pointer_motion`].
    pub fn relative_pointer(&self) -> bool {
        self.state()
            .is_ok_and(|state| state.input.relative_pointer())
    }

    /// Advertise relative pointer motion (the default) or stop. Declining
    /// switches to absolute positions at once.
    pub fn set_relative_pointer_allowed(&self, allowed: bool) -> io::Result<()> {
        self.state()?.write(|input, out| {
            input.set_relative_pointer_allowed(allowed, out);
            Ok(())
        })
    }

    /// The server switched pointer modes. Input sent after this uses the
    /// new mode, so it happens before the following fence is answered.
    fn server_pointer_mode(&self, relative: bool) {
        if let Ok(mut state) = self.state() {
            state.input.server_pointer_mode(relative);
        }
    }

    fn server_extended_buttons(&self) {
        if let Ok(mut state) = self.state() {
            state.input.server_extended_buttons();
        }
    }
}

pub struct Session {
    pub info: ServerInfo,
    reader: WaitTimer<NativeStream>,
    stats: SessionStats,
    /// Whether the next update should be requested as soon as the current
    /// one starts arriving.
    pipeline: bool,
    /// Accept continuous updates when the server offers them.
    want_continuous: bool,
    /// The server pushes updates; no requests are needed.
    continuous: bool,
    writer: InputWriter,
    encoding: Encoding,
    decoder: UpdateDecoder,
}

impl Session {
    pub fn connect(
        address: &str,
        allow_insecure: bool,
        password_prompt: impl FnMut() -> io::Result<String>,
    ) -> io::Result<Self> {
        Self::connect_with_encoding(address, allow_insecure, Encoding::Raw, password_prompt)
    }

    pub fn connect_with_encoding(
        address: &str,
        allow_insecure: bool,
        encoding: Encoding,
        password_prompt: impl FnMut() -> io::Result<String>,
    ) -> io::Result<Self> {
        Self::from_stream_with_encoding(
            connect_tcp(address)?,
            allow_insecure,
            encoding,
            password_prompt,
            CONNECT_TIMEOUT,
        )
    }

    /// Connect using an explicit transport. TLS validation completes before
    /// any RFB authentication or framebuffer/input bytes are sent.
    pub fn connect_with_transport(
        address: &str,
        transport: transport::ClientTransport,
        allow_insecure: bool,
        encoding: Encoding,
        password_prompt: impl FnMut() -> io::Result<String>,
    ) -> io::Result<Self> {
        let deadline = Instant::now() + CONNECT_TIMEOUT;
        let stream = NativeStream::client(connect_tcp(address)?, transport, deadline)?;
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .ok_or_else(|| timed_out("Connection handshake timed out"))?;
        Self::from_stream_with_encoding(
            stream,
            allow_insecure,
            encoding,
            password_prompt,
            remaining,
        )
    }

    #[cfg(test)]
    fn from_stream(
        stream: TcpStream,
        allow_insecure: bool,
        password_prompt: impl FnMut() -> io::Result<String>,
        timeout: Duration,
    ) -> io::Result<Self> {
        Self::from_stream_with_encoding(
            stream,
            allow_insecure,
            Encoding::Raw,
            password_prompt,
            timeout,
        )
    }

    fn from_stream_with_encoding(
        stream: impl Into<NativeStream>,
        allow_insecure: bool,
        encoding: Encoding,
        password_prompt: impl FnMut() -> io::Result<String>,
        timeout: Duration,
    ) -> io::Result<Self> {
        let mut stream = stream.into();
        stream.set_nodelay(true)?;
        let info = negotiate_with_encoding(
            &mut HandshakeStream::new(&mut stream, Instant::now() + timeout),
            allow_insecure,
            encoding,
            password_prompt,
        )
        .map_err(|error| {
            if matches!(
                error.kind(),
                io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
            ) {
                timed_out("Connection handshake timed out. Check Screen Sharing.")
            } else {
                error
            }
        })?;
        stream.set_read_timeout(Some(UPDATE_IDLE_TIMEOUT))?;
        stream.set_write_timeout(Some(UPDATE_IDLE_TIMEOUT))?;
        let stats = SessionStats::new();
        let reader = WaitTimer {
            inner: stream.try_clone()?,
            stats: stats.clone(),
        };
        Ok(Self {
            info,
            reader,
            stats,
            pipeline: true,
            want_continuous: true,
            continuous: false,
            writer: InputWriter::new(stream, encoding.advertised()),
            encoding,
            decoder: UpdateDecoder::new(),
        })
    }

    pub fn writer(&self) -> InputWriter {
        self.writer.clone()
    }

    /// Whether to accept continuous updates when the server offers them; on
    /// by default. Call before the first read.
    pub fn set_continuous_updates(&mut self, enabled: bool) {
        self.want_continuous = enabled;
    }

    /// Counters that stay readable after the session moves to another thread.
    pub fn stats(&self) -> SessionStats {
        self.stats.clone()
    }

    pub fn read_update(
        &mut self,
        framebuffer: &mut Framebuffer,
        scratch: &mut Vec<u8>,
    ) -> io::Result<()> {
        self.read_update_with(scratch, |x, y, width, height, bytes| {
            if bytes.is_empty() {
                *framebuffer = Framebuffer::new(width, height)?;
                Ok(())
            } else {
                framebuffer.apply_raw(x, y, width, height, bytes)
            }
        })
    }

    /// An empty byte slice signals DesktopSize; replace the framebuffer before applying subsequent pixels.
    pub fn read_update_with(
        &mut self,
        scratch: &mut Vec<u8>,
        apply: impl FnMut(u16, u16, u16, u16, &[u8]) -> io::Result<()>,
    ) -> io::Result<()> {
        self.read_update_requesting(false, scratch, apply)
    }

    /// Like [`Session::read_update_with`], but also request the next
    /// incremental update. While the link has spare capacity, the request is
    /// sent as soon as this update starts arriving, so the server can prepare
    /// the next frame without waiting a round trip. When the client waited
    /// long for the previous update's data, the link is saturated and an
    /// early request would only queue frames, so the request is sent after
    /// the update instead. Call [`InputWriter::request_update`] once before
    /// the first read.
    pub fn read_update_pipelined(
        &mut self,
        scratch: &mut Vec<u8>,
        apply: impl FnMut(u16, u16, u16, u16, &[u8]) -> io::Result<()>,
    ) -> io::Result<()> {
        self.read_update_requesting(true, scratch, apply)
    }

    fn read_update_requesting(
        &mut self,
        request_next: bool,
        scratch: &mut Vec<u8>,
        apply: impl FnMut(u16, u16, u16, u16, &[u8]) -> io::Result<()>,
    ) -> io::Result<()> {
        let writer = &self.writer;
        let (width, height) = (self.info.width, self.info.height);
        let mut reader = RefreshReader {
            reader: &mut self.reader,
            refresh: || writer.request_update(false, width, height),
            requested: false,
        };
        let continuous = std::cell::Cell::new(self.continuous);
        let want_continuous = self.want_continuous;
        let pipeline = self.pipeline;
        let counters = &self.stats.0;
        let network_wait = &counters.network_wait_nanos;
        let mut wait_before_body = None;
        let mut requested_early = false;
        let mut rectangles = 0u32;
        let mut apply = apply;
        let dimensions = std::cell::Cell::new((width, height));
        let result = read_update_inner(
            &mut reader,
            false,
            (width, height),
            scratch,
            self.encoding,
            &mut self.decoder,
            || {
                wait_before_body = Some(network_wait.load(Ordering::Relaxed));
                if request_next && pipeline && !continuous.get() {
                    writer.request_update(true, width, height)?;
                    requested_early = true;
                }
                Ok(())
            },
            |encoding| {
                rectangles += 1;
                counters
                    .last_encoding
                    .store(i64::from(encoding), Ordering::Relaxed);
            },
            |message| match message {
                ServerControl::ServeScale(percent) => {
                    writer.state()?.input.set_serve_scale(percent);
                    Ok(())
                }
                ServerControl::ServeDisplay(displays) => {
                    writer.state()?.input.set_serve_display(displays);
                    Ok(())
                }
                ServerControl::ServeWindow(served) => {
                    writer.state()?.input.set_serve_window(served);
                    Ok(())
                }
                ServerControl::WindowList(windows) => {
                    writer.state()?.input.set_host_windows(windows);
                    Ok(())
                }
                ServerControl::WindowPreviewOffer => {
                    writer.state()?.input.set_window_previews_offered();
                    Ok(())
                }
                ServerControl::WindowPreview { id, preview } => {
                    writer.state()?.input.set_window_preview(id, preview);
                    Ok(())
                }
                ServerControl::CaptureStatus(status) => {
                    writer.state()?.input.set_capture_status(status);
                    Ok(())
                }
                ServerControl::InputStatus(status) => {
                    writer.state()?.input.set_input_status(status);
                    Ok(())
                }
                ServerControl::AudioOffer(offer) => writer.state()?.write(|input, out| {
                    input.set_audio_offer(offer, out);
                    Ok(())
                }),
                ServerControl::Sound(block) => {
                    let samples = decode_sound(block)?;
                    let mut state = writer.state()?;
                    // Sound may have been on its way when it was turned off.
                    if state.input.audio().sound
                        && let Some(deliver) = &mut state.on_sound
                    {
                        deliver(&samples);
                    }
                    Ok(())
                }
                ServerControl::EndOfContinuousUpdates => {
                    if continuous.get() {
                        // The server stopped pushing; go back to requests.
                        continuous.set(false);
                        writer.request_update(true, width, height)
                    } else if want_continuous && request_next {
                        continuous.set(true);
                        writer.enable_continuous_updates(true, width, height)
                    } else {
                        Ok(())
                    }
                }
                // Messages are handled in order, which satisfies every
                // supported flag.
                ServerControl::Fence { flags, payload } if flags & FENCE_REQUEST != 0 => {
                    writer.fence(flags & FENCE_SUPPORTED_FLAGS, payload)
                }
                ServerControl::Fence { .. } => Ok(()),
                ServerControl::PointerMode { relative } => {
                    writer.server_pointer_mode(relative);
                    Ok(())
                }
                ServerControl::ExtendedMouseButtons => {
                    writer.server_extended_buttons();
                    Ok(())
                }
                ServerControl::CutText(text) => writer
                    .state()?
                    .clipboard(|input, _| Ok(input.server_cut_text(text))),
                ServerControl::ExtendedCutText(body) => writer
                    .state()?
                    .clipboard(|input, out| input.server_extended_cut_text(body, out)),
            },
            |x, y, w, h, bytes| {
                if bytes.is_empty() {
                    dimensions.set((w, h));
                }
                apply(x, y, w, h, bytes)
            },
        );
        self.continuous = continuous.get();
        counters
            .continuous_updates
            .store(self.continuous, Ordering::Relaxed);
        result?;
        writer
            .state()?
            .write(|input, out| input.update_finished(out))?;
        let (new_width, new_height) = dimensions.get();
        if (new_width, new_height) != (width, height) {
            self.info.width = new_width;
            self.info.height = new_height;
            if self.continuous {
                writer.enable_continuous_updates(true, new_width, new_height)?;
            }
            writer.request_update(false, new_width, new_height)?;
            requested_early = true;
        }
        if rectangles > 0 {
            counters.frames.fetch_add(1, Ordering::Relaxed);
        }
        if request_next && !self.continuous {
            if let Some(before) = wait_before_body {
                let waited = network_wait.load(Ordering::Relaxed).saturating_sub(before);
                self.pipeline = Duration::from_nanos(waited) <= PIPELINE_MAX_NETWORK_WAIT;
            }
            if !requested_early {
                writer.request_update(true, width, height)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compress, Compression as ZlibLevel, FlushCompress};
    use std::io::Cursor;
    use topvnc_rfb::messages::{
        key_event as key_packet, pointer_event as pointer_packet, set_encodings_message,
    };

    fn send_framebuffer_update(
        stream: &mut (impl Read + Write),
        shared: &Arc<Mutex<ServerFramebuffer>>,
        seen_revisions: &mut [u64],
        output: &mut Vec<u8>,
        pixel_format: ServerPixelFormat,
        request: UpdateRequest,
    ) -> io::Result<()> {
        let generation = shared.lock().unwrap().generation;
        let update = prepare_update(shared, seen_revisions, request, false, generation)?.unwrap();
        write_update(
            stream,
            shared,
            seen_revisions,
            output,
            pixel_format,
            update,
            generation,
            &[],
        )
        .map(|_| ())
    }

    /// Read updates until one carries pixels. TopVNC's server first sends
    /// updates without any: the extended-button acknowledgement and the
    /// pointer mode.
    fn read_until_pixels(
        session: &mut Session,
        scratch: &mut Vec<u8>,
        framebuffer: &mut Framebuffer,
        pipelined: bool,
    ) {
        for _ in 0..8 {
            let mut changed = false;
            let apply = |x, y, width, height, bytes: &[u8]| {
                changed = true;
                framebuffer.apply_raw(x, y, width, height, bytes)
            };
            if pipelined {
                session.read_update_pipelined(scratch, apply)
            } else {
                session.read_update_with(scratch, apply)
            }
            .unwrap();
            if changed {
                return;
            }
        }
        panic!("no update with pixels arrived");
    }

    /// Session state around `framebuffer`, with its geometry current.
    fn session_shared(framebuffer: &Arc<Mutex<ServerFramebuffer>>) -> SessionShared {
        let geometry = Geometry::default();
        {
            let fb = framebuffer.lock().unwrap();
            let (width, height) = fb.framebuffer.dimensions();
            geometry.store(fb.generation, width, height);
        }
        SessionShared {
            framebuffer: Arc::clone(framebuffer),
            geometry: Arc::new(geometry),
            relative_pointer: Arc::new(AtomicBool::new(false)),
            serve_scale: Arc::new(std::sync::atomic::AtomicU8::new(0)),
            requested_serve_scale: Arc::new(std::sync::atomic::AtomicU8::new(0)),
            serve_display: Arc::new(std::sync::atomic::AtomicU16::new(0)),
            requested_source: Arc::default(),
            windows: Arc::default(),
            authenticated: true,
            capture_status: Arc::new(std::sync::atomic::AtomicU16::new(0)),
            input_status: Arc::new(std::sync::atomic::AtomicU16::new(0)),
            audio: Arc::default(),
            clipboard: Arc::new(Mutex::new(ServerClipboard::default())),
            thread_setup: None,
            priority: UpdatePriority::Whole,
            performance: PerformanceMode::Standard,
            focus: Arc::new(std::sync::atomic::AtomicU32::new(u32::MAX)),
        }
    }

    fn client_reader(session: &SessionShared, client_id: u64) -> ClientReader {
        ClientReader {
            client_id,
            focus: Arc::clone(&session.focus),
            initial_generation: session.geometry.load().0,
            geometry: Arc::clone(&session.geometry),
            announced_relative: Arc::new(AtomicBool::new(false)),
            encodings: ClientEncodings::default(),
            position: None,
            clipboard: Arc::new(Mutex::new(ClipboardChannel::server())),
            audio: None,
        }
    }

    fn tcp_pair() -> (TcpStream, TcpStream) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, _) = listener.accept().unwrap();
        (server, client)
    }

    fn priority_encoder(priority: UpdatePriority) -> SessionEncoder {
        SessionEncoder {
            priority,
            performance: PerformanceMode::Standard,
            focus: Arc::new(std::sync::atomic::AtomicU32::new(u32::MAX)),
            relative: Arc::new(AtomicBool::new(false)),
            pool: None,
            thread_setup: None,
        }
    }

    #[test]
    fn ultra_honors_submillisecond_deadlines_without_idle_polling() {
        let now = Instant::now();
        let idle = SERVER_IDLE_WAKE_INTERVAL;
        let future = SendWindow::OpensAt(now + Duration::from_micros(200));
        assert_eq!(
            server_wait_timeout(PerformanceMode::Ultra, idle, true, future, now),
            Duration::from_micros(200)
        );
        assert_eq!(
            server_wait_timeout(PerformanceMode::Standard, idle, true, future, now),
            Duration::from_millis(1)
        );
        for window in [
            SendWindow::Open,
            SendWindow::Closed,
            SendWindow::OpensAt(now),
        ] {
            assert_eq!(
                server_wait_timeout(PerformanceMode::Ultra, idle, true, window, now),
                idle
            );
        }
        assert_eq!(
            server_wait_timeout(PerformanceMode::Ultra, idle, false, future, now),
            idle
        );
        assert_eq!(
            server_wait_timeout(
                PerformanceMode::Ultra,
                Duration::ZERO,
                false,
                SendWindow::Open,
                now
            ),
            Duration::from_millis(1)
        );
    }

    #[test]
    fn ultra_server_preserves_authentication_pixels_and_input() {
        let mut source = Framebuffer::new(128, 128).unwrap();
        for (index, pixel) in source.pixels_mut().iter_mut().enumerate() {
            *pixel = if index % 128 < 64 { 0x123456 } else { 0xabcdef };
        }
        let server = Arc::new(
            VncServer::bind(
                "127.0.0.1:0",
                source.clone(),
                ServerConfig {
                    performance: PerformanceMode::Ultra,
                    priority: UpdatePriority::Center,
                    password: Some("secret".into()),
                    ..ServerConfig::default()
                },
            )
            .unwrap(),
        );
        let runner = Arc::clone(&server);
        let serving = std::thread::spawn(move || runner.run());
        let mut client = Session::connect_with_encoding(
            &server.local_addr().unwrap().to_string(),
            false,
            Encoding::Tight { quality: 6 },
            || Ok("secret".into()),
        )
        .unwrap();
        assert_eq!(client.info.security, Security::VncPassword);
        let writer = client.writer();
        let mut received = Framebuffer::new(128, 128).unwrap();
        writer.request_update(false, 128, 128).unwrap();
        read_until_pixels(&mut client, &mut Vec::new(), &mut received, true);
        assert_eq!(received.pixels(), source.pixels());
        writer.key(0x61, true).unwrap();
        assert!(matches!(
            server.recv_event_timeout(Duration::from_secs(2)).unwrap(),
            ClientEvent::Key {
                keysym: 0x61,
                down: true,
                ..
            }
        ));
        writer.shutdown().unwrap();
        server.stop();
        serving.join().unwrap().unwrap();
    }

    #[test]
    fn raw_conversion_handles_unaligned_partial_rows_and_rejects_bad_payloads() {
        let mut image = Framebuffer::new(4, 3).unwrap();
        image.pixels_mut().fill(0x112233);
        let bytes = [99, 1, 2, 3, 255, 4, 5, 6, 128, 7, 8, 9, 77, 10, 11, 12, 66];
        image.apply_raw(1, 1, 2, 2, &bytes[1..]).unwrap();
        assert_eq!(
            image.pixels(),
            &[
                0x112233, 0x112233, 0x112233, 0x112233, 0x112233, 0x030201, 0x060504, 0x112233,
                0x112233, 0x090807, 0x0c0b0a, 0x112233,
            ]
        );
        let before = image.pixels().to_vec();
        for length in [0, 15, 17] {
            assert!(image.apply_raw(1, 1, 2, 2, &bytes[..length]).is_err());
            assert_eq!(image.pixels(), before);
        }
        assert!(image.apply_raw(3, 1, 2, 2, &bytes[1..]).is_err());
        assert_eq!(image.pixels(), before);
    }

    #[test]
    fn raw_update_uses_one_capture_snapshot_across_network_writes() {
        let mut source = Framebuffer::new(800, 800).unwrap();
        source.pixels_mut().fill(0x112233);
        let shared = Arc::new(Mutex::new(ServerFramebuffer::new(source)));
        let writer_shared = Arc::clone(&shared);
        let (mut writer, mut reader) = tcp_pair();
        reader
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let sending = std::thread::spawn(move || {
            let tiles = writer_shared.lock().unwrap().tile_revisions.len();
            send_framebuffer_update(
                &mut writer,
                &writer_shared,
                &mut vec![u64::MAX; tiles],
                &mut Vec::new(),
                ServerPixelFormat::DEFAULT,
                UpdateRequest {
                    incremental: false,
                    x: 0,
                    y: 0,
                    width: 800,
                    height: 800,
                },
            )
            .unwrap();
        });
        let mut header = [0; 16];
        reader.read_exact(&mut header).unwrap();
        assert_eq!(u16::from_be_bytes([header[2], header[3]]), 1);
        // Change capture after transmission has started, while the large Raw
        // body can be blocked by the receiver. All rows must remain one frame.
        shared
            .lock()
            .unwrap()
            .framebuffer
            .pixels_mut()
            .fill(0xaabbcc);
        let mut body = vec![0; 800 * 800 * 4];
        reader.read_exact(&mut body).unwrap();
        assert!(
            body.as_chunks::<4>()
                .0
                .iter()
                .all(|pixel| *pixel == [0x33, 0x22, 0x11, 0])
        );
        sending.join().unwrap();
    }

    #[test]
    fn priority_server_orders_real_requests_and_does_not_lose_incremental_changes() {
        for priority in [
            UpdatePriority::Whole,
            UpdatePriority::Center,
            UpdatePriority::Mouse,
            UpdatePriority::Changes,
        ] {
            let mut framebuffer = Framebuffer::new(192, 192).unwrap();
            let server = Arc::new(
                VncServer::bind(
                    "127.0.0.1:0",
                    framebuffer.clone(),
                    ServerConfig {
                        priority,
                        allow_insecure: true,
                        ..ServerConfig::default()
                    },
                )
                .unwrap(),
            );
            let address = server.local_addr().unwrap();
            let runner = Arc::clone(&server);
            let run = std::thread::spawn(move || runner.run());
            let (mut client, width, height) = raw_client(address, &[0]);
            // Wait for the input event so the pointer is known to the reader.
            client.write_all(&[5, 0, 0, 180, 0, 180]).unwrap();
            assert!(matches!(
                server.recv_event_timeout(Duration::from_secs(2)).unwrap(),
                ClientEvent::Pointer { x: 180, y: 180, .. }
            ));
            request(&mut client, false, width, height);
            let initial = read_rectangles(&mut client);
            let expected = match priority {
                UpdatePriority::Whole | UpdatePriority::Changes => (0, 0),
                UpdatePriority::Center => (64, 64),
                UpdatePriority::Mouse => (128, 128),
            };
            assert_eq!(
                (initial[0].0, initial[0].1),
                expected,
                "initial {priority:?}"
            );
            for (x, y, value) in [(0, 0, 0x112233), (64, 64, 0x445566), (128, 128, 0x778899)] {
                framebuffer.pixels_mut()[y * 192 + x] = value;
            }
            server.update_framebuffer(&framebuffer).unwrap();
            request(&mut client, true, width, height);
            let changes = read_rectangles(&mut client);
            assert_eq!(changes.len(), 3);
            let expected = match priority {
                UpdatePriority::Whole => (0, 0),
                UpdatePriority::Center => (64, 64),
                UpdatePriority::Mouse | UpdatePriority::Changes => (128, 128),
            };
            assert_eq!(
                (changes[0].0, changes[0].1),
                expected,
                "incremental {priority:?}"
            );
            let mut received = Framebuffer::new(width, height).unwrap();
            for (x, y, width, height, encoding, bytes) in changes {
                assert_eq!(encoding, 0);
                received.apply_raw(x, y, width, height, &bytes).unwrap();
            }
            assert_eq!(received.pixels(), framebuffer.pixels());
            request(&mut client, true, width, height);
            assert!(
                read_rectangles(&mut client).is_empty(),
                "changes were not acknowledged: {priority:?}"
            );
            drop(client);
            server.stop();
            run.join().unwrap().unwrap();
        }
    }

    #[test]
    fn priority_modes_preserve_pixels_and_wire_order_in_raw_and_tight() {
        for tight in [None, Some(TightSettings::default())] {
            for priority in [
                UpdatePriority::Whole,
                UpdatePriority::Center,
                UpdatePriority::Mouse,
                UpdatePriority::Changes,
            ] {
                let mut source = Framebuffer::new(192, 192).unwrap();
                for (index, pixel) in source.pixels_mut().iter_mut().enumerate() {
                    *pixel = index as u32;
                }
                let shared = Arc::new(Mutex::new(ServerFramebuffer::new(source.clone())));
                shared.lock().unwrap().tile_revisions = (1..=9).collect();
                let mut seen = vec![u64::MAX; 9];
                // Include partial edge tiles and require exact coverage.
                let update = prepare_update(
                    &shared,
                    &seen,
                    UpdateRequest {
                        incremental: false,
                        x: 1,
                        y: 1,
                        width: 190,
                        height: 190,
                    },
                    false,
                    0,
                )
                .unwrap()
                .unwrap();
                let mut encoder = priority_encoder(priority);
                encoder.focus.store(0, Ordering::Relaxed);
                let (mut local, mut remote) = tcp_pair();
                let reader = std::thread::spawn(move || {
                    let mut bytes = Vec::new();
                    remote.read_to_end(&mut bytes).unwrap();
                    bytes
                });
                write_prepared_update(
                    &mut local,
                    &shared,
                    &mut seen,
                    &mut Vec::new(),
                    ServerPixelFormat::DEFAULT,
                    tight,
                    update,
                    0,
                    &mut encoder,
                    &[],
                )
                .unwrap();
                local.shutdown(std::net::Shutdown::Write).unwrap();
                let bytes = reader.join().unwrap();
                let mut framebuffer = Framebuffer::new(192, 192).unwrap();
                let mut coverage = vec![0; 192 * 192];
                let mut order = Vec::new();
                read_update_with_encoding(
                    &mut Cursor::new(bytes),
                    192,
                    192,
                    &mut Vec::new(),
                    Encoding::Tight { quality: 6 },
                    &mut UpdateDecoder::new(),
                    |x, y, width, height, pixels| {
                        order.push((x, y));
                        framebuffer.apply_raw(x, y, width, height, pixels)?;
                        for row in y..y + height {
                            for col in x..x + width {
                                coverage[usize::from(row) * 192 + usize::from(col)] += 1;
                            }
                        }
                        Ok(())
                    },
                )
                .unwrap();
                let expected = match priority {
                    UpdatePriority::Whole | UpdatePriority::Mouse => (1, 1),
                    UpdatePriority::Center => (64, 64),
                    UpdatePriority::Changes => (128, 128),
                };
                assert_eq!(order[0], expected, "{priority:?}, {tight:?}");
                for y in 0..192 {
                    for x in 0..192 {
                        let index = y * 192 + x;
                        let requested = (1..191).contains(&x) && (1..191).contains(&y);
                        assert_eq!(coverage[index], i32::from(requested));
                        assert_eq!(
                            framebuffer.pixels()[index],
                            if requested { source.pixels()[index] } else { 0 }
                        );
                    }
                }
                // Partial edge tiles remain outstanding.
                assert_eq!(seen[0], u64::MAX);
                assert_eq!(seen[4], 5);
            }
        }
    }

    #[test]
    fn mouse_priority_falls_back_to_center_and_clamps_after_resize() {
        let shared = Arc::new(Mutex::new(ServerFramebuffer::new(
            Framebuffer::new(192, 192).unwrap(),
        )));
        let rects = [ServerRect {
            x: 0,
            y: 0,
            width: 192,
            height: 192,
            tile_index: None,
            revision: 0,
        }];
        let encoder = priority_encoder(UpdatePriority::Mouse);
        assert_eq!(
            priority_rects(&rects, &shared, &encoder).unwrap()[0],
            (64, 64, 64, 64)
        );
        encoder.focus.store(0, Ordering::Relaxed);
        assert_eq!(
            priority_rects(&rects, &shared, &encoder).unwrap()[0],
            (0, 0, 64, 64)
        );
        encoder.relative.store(true, Ordering::Relaxed);
        assert_eq!(
            priority_rects(&rects, &shared, &encoder).unwrap()[0],
            (64, 64, 64, 64)
        );
        encoder.relative.store(false, Ordering::Relaxed);
        encoder.focus.store((8191 << 16) | 8191, Ordering::Relaxed);
        assert_eq!(
            priority_rects(&rects, &shared, &encoder).unwrap()[0],
            (128, 128, 64, 64)
        );
    }

    #[test]
    fn priority_pointer_state_is_validated_and_isolated_per_viewer() {
        let framebuffer = Arc::new(Mutex::new(ServerFramebuffer::new(
            Framebuffer::new(64, 64).unwrap(),
        )));
        let first = session_shared(&framebuffer);
        let second = session_shared(&framebuffer);
        let mut reader = client_reader(&first, 1);
        reader.pointer(0, 0, 7, 9).unwrap();
        assert_eq!(first.focus.load(Ordering::Relaxed), (7 << 16) | 9);
        assert_eq!(second.focus.load(Ordering::Relaxed), u32::MAX);
        assert!(reader.pointer(0, 0, 64, 9).is_err());
        assert_eq!(first.focus.load(Ordering::Relaxed), (7 << 16) | 9);
    }

    #[test]
    fn exclusive_rfb_session_closes_shared_clients_and_blocks_new_ones() {
        let (server_one, mut peer_one) = tcp_pair();
        let (server_two, _peer_two) = tcp_pair();
        let (server_three, _peer_three) = tcp_pair();
        let mut sessions = ServerSessions::default();
        sessions.register(1, ListenerId::TEST, server_one).unwrap();
        sessions.register(2, ListenerId::TEST, server_two).unwrap();
        sessions.admit(1, true).unwrap();
        sessions.admit(2, false).unwrap();

        let mut byte = [0];
        assert_eq!(peer_one.read(&mut byte).unwrap(), 0);
        assert!(
            sessions
                .register(3, ListenerId::TEST, server_three)
                .is_err()
        );
        sessions.remove(2);

        let (server_four, _) = tcp_pair();
        sessions.register(4, ListenerId::TEST, server_four).unwrap();
        sessions.admit(4, true).unwrap();
    }

    #[test]
    fn server_clipboard_uses_server_cut_text_wire_message() {
        let clipboard = Arc::new(Mutex::new(ServerClipboard {
            revision: 1,
            text: Some("h\u{e9}".into()),
            origin: Some(8),
        }));
        let channel = Mutex::new(ClipboardChannel::server());
        let (mut server_stream, mut client_stream) = tcp_pair();
        let mut seen_revision = 0;
        // The client the text came from is skipped.
        send_pending_clipboard(
            &mut server_stream,
            &clipboard,
            &channel,
            8,
            &mut seen_revision,
        )
        .unwrap();
        assert_eq!(std::mem::take(&mut seen_revision), 1);
        send_pending_clipboard(
            &mut server_stream,
            &clipboard,
            &channel,
            7,
            &mut seen_revision,
        )
        .unwrap();
        let mut message = [0; 10];
        client_stream.read_exact(&mut message).unwrap();
        assert_eq!(message, [3, 0, 0, 0, 0, 0, 0, 2, b'h', 0xe9]);
        assert_eq!(seen_revision, 1);
    }

    #[test]
    fn server_clipboard_rejects_oversized_text_and_supports_clearing() {
        let server = VncServer::bind(
            "127.0.0.1:0",
            Framebuffer::new(1, 1).unwrap(),
            ServerConfig {
                allow_insecure: true,
                ..ServerConfig::default()
            },
        )
        .unwrap();
        let oversized = "x".repeat(MAX_CLIPBOARD_TEXT_BYTES + 1);
        assert_eq!(
            server.set_clipboard_text(&oversized).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        {
            let clipboard = server.clipboard.lock().unwrap();
            assert_eq!(clipboard.revision, 0);
            assert!(clipboard.text.is_none());
        }

        server.set_clipboard_text("").unwrap();
        let clipboard = server.clipboard.lock().unwrap();
        assert_eq!(clipboard.revision, 1);
        assert_eq!(clipboard.text.as_deref(), Some(""));
    }

    #[test]
    fn clipboard_text_crosses_between_viewers_and_the_host() {
        const THAI: &str = "สวัสดี 😀\nline two";
        let server = Arc::new(
            VncServer::bind(
                "127.0.0.1:0",
                Framebuffer::new(64, 64).unwrap(),
                ServerConfig {
                    allow_insecure: true,
                    ..ServerConfig::default()
                },
            )
            .unwrap(),
        );
        server.set_clipboard_text("from before").unwrap();
        let address = server.local_addr().unwrap().to_string();
        let runner = Arc::clone(&server);
        let server_thread = std::thread::spawn(move || runner.run());
        let viewer = || {
            let mut session =
                Session::connect_with_encoding(&address, true, Encoding::Zlib, || unreachable!())
                    .unwrap();
            let writer = session.writer();
            let (sender, received) = std::sync::mpsc::channel();
            writer
                .on_clipboard(move |text| sender.send(text).unwrap())
                .unwrap();
            let mut framebuffer = Framebuffer::new(64, 64).unwrap();
            let mut scratch = Vec::new();
            writer.request_update(false, 64, 64).unwrap();
            session.read_update(&mut framebuffer, &mut scratch).unwrap();
            // Announcements arrive in order: a fenced update is enough.
            writer.request_update(false, 64, 64).unwrap();
            session.read_update(&mut framebuffer, &mut scratch).unwrap();
            let reader = std::thread::spawn(move || {
                // Empty updates keep arriving until the session shuts down.
                while writer_request(&session.writer()).is_ok()
                    && session.read_update(&mut framebuffer, &mut scratch).is_ok()
                {}
            });
            (writer, received, reader)
        };
        fn writer_request(writer: &InputWriter) -> io::Result<()> {
            writer.request_update(true, 64, 64)
        }
        let (first, first_received, first_reader) = viewer();
        let (second, second_received, second_reader) = viewer();
        let wait = Duration::from_secs(5);

        // The text reaches the host before the key that pastes it.
        assert!(first.send_clipboard(THAI).unwrap());
        first.key(0x76, true).unwrap();
        let ClientEvent::ClipboardText { client_id, text } =
            server.recv_event_timeout(wait).unwrap()
        else {
            panic!("the clipboard text did not arrive first");
        };
        assert_eq!(text, THAI);
        assert!(matches!(
            server.recv_event_timeout(wait).unwrap(),
            ClientEvent::Key { keysym: 0x76, .. }
        ));
        server.relay_clipboard_text(client_id, &text).unwrap();
        assert_eq!(second_received.recv_timeout(wait).unwrap(), THAI);

        server.set_clipboard_text("จากโฮสต์").unwrap();
        // The first text the sender of the relayed one gets is this one.
        assert_eq!(first_received.recv_timeout(wait).unwrap(), "จากโฮสต์");
        assert_eq!(second_received.recv_timeout(wait).unwrap(), "จากโฮสต์");

        first.shutdown().unwrap();
        second.shutdown().unwrap();
        first_reader.join().unwrap();
        second_reader.join().unwrap();
        server.stop();
        server_thread.join().unwrap().unwrap();
    }

    #[test]
    fn extended_clipboard_messages_need_the_encoding() {
        let framebuffer = Arc::new(Mutex::new(ServerFramebuffer::new(
            Framebuffer::new(1, 1).unwrap(),
        )));
        let shared = session_shared(&framebuffer);
        let (session, _answers) = std::sync::mpsc::sync_channel(4);
        let (events, _received) = std::sync::mpsc::sync_channel(4);
        let mut reader = client_reader(&shared, 1);
        let message = [6, 0, 0, 0, 0xff, 0xff, 0xff, 0xfc, 4, 0, 0, 0];
        let read = |reader: &mut ClientReader, message: &[u8]| {
            read_client_message(&mut &message[..], &session, &events, reader)
        };
        assert!(read(&mut reader, &message).is_err());
        reader.encodings.extended_clipboard = true;
        read(&mut reader, &message).unwrap();
        // i32::MIN is far over the limit.
        assert!(read(&mut reader, &[6, 0, 0, 0, 0x80, 0, 0, 0]).is_err());
    }

    #[test]
    fn embedded_server_sends_updated_clipboard_to_connected_client() {
        let server = Arc::new(
            VncServer::bind(
                "127.0.0.1:0",
                Framebuffer::new(1, 1).unwrap(),
                ServerConfig {
                    allow_insecure: true,
                    ..ServerConfig::default()
                },
            )
            .unwrap(),
        );
        let address = server.local_addr().unwrap();
        let runner = Arc::clone(&server);
        let server_thread = std::thread::spawn(move || runner.run());

        let mut client = TcpStream::connect(address).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let mut banner = [0; 12];
        client.read_exact(&mut banner).unwrap();
        assert_eq!(&banner, b"RFB 003.008\n");
        client.write_all(&banner).unwrap();
        let mut security = [0; 2];
        client.read_exact(&mut security).unwrap();
        assert_eq!(security, [1, 1]);
        client.write_all(&[1]).unwrap();
        let mut security_result = [0; 4];
        client.read_exact(&mut security_result).unwrap();
        assert_eq!(security_result, [0; 4]);
        client.write_all(&[1]).unwrap();
        let mut server_init = [0; 24];
        client.read_exact(&mut server_init).unwrap();
        let name_len = u32::from_be_bytes(server_init[20..24].try_into().unwrap()) as usize;
        let mut name = vec![0; name_len];
        client.read_exact(&mut name).unwrap();
        client
            .write_all(&[
                0, 0, 0, 0, 32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0, 2, 0, 0, 1, 0,
                0, 0, 0,
            ])
            .unwrap();

        server.set_clipboard_text("h\u{e9}").unwrap();
        let mut clipboard_header = [0; 8];
        client.read_exact(&mut clipboard_header).unwrap();
        assert_eq!(clipboard_header, [3, 0, 0, 0, 0, 0, 0, 2]);
        let mut clipboard_text = [0; 2];
        client.read_exact(&mut clipboard_text).unwrap();
        assert_eq!(clipboard_text, [b'h', 0xe9]);
        client.write_all(&[4, 1, 0, 0, 0, 0, 0, b'x']).unwrap();
        assert!(matches!(
            server.recv_event_timeout(Duration::from_secs(1)).unwrap(),
            ClientEvent::Key { keysym: 120, .. }
        ));

        server.stop();
        let mut byte = [0];
        assert_eq!(client.read(&mut byte).unwrap(), 0);
        drop(client);
        server_thread.join().unwrap().unwrap();
    }

    #[test]
    fn partial_incremental_tile_requests_keep_revision_pending_until_full_coverage() {
        let initial = Framebuffer::new(64, 1).unwrap();
        let shared = Arc::new(Mutex::new(ServerFramebuffer::new(initial.clone())));
        let mut changed = initial;
        let mut raw = vec![0; 64 * 4];
        raw[40 * 4 + 2] = 255;
        changed.apply_raw(0, 0, 64, 1, &raw).unwrap();
        update_server_framebuffer(&shared, &Geometry::default(), &changed).unwrap();

        let (mut server_stream, mut client_stream) = tcp_pair();
        let mut seen_revisions = [0];
        let mut row_bytes = Vec::new();
        for (x, width) in [(0, 32), (32, 32), (0, 64)] {
            send_framebuffer_update(
                &mut server_stream,
                &shared,
                &mut seen_revisions,
                &mut row_bytes,
                ServerPixelFormat::DEFAULT,
                UpdateRequest {
                    incremental: true,
                    x,
                    y: 0,
                    width,
                    height: 1,
                },
            )
            .unwrap();
            let mut header = [0; 4];
            client_stream.read_exact(&mut header).unwrap();
            assert_eq!(header, [0, 0, 0, 1]);
            let mut rectangle = [0; 12];
            client_stream.read_exact(&mut rectangle).unwrap();
            assert_eq!(u16::from_be_bytes([rectangle[0], rectangle[1]]), x);
            assert_eq!(u16::from_be_bytes([rectangle[4], rectangle[5]]), width);
            let mut pixels = vec![0; usize::from(width) * 4];
            client_stream.read_exact(&mut pixels).unwrap();
            if x == 32 {
                assert_eq!(&pixels[8 * 4..8 * 4 + 4], &[0, 0, 255, 0]);
            }
        }

        send_framebuffer_update(
            &mut server_stream,
            &shared,
            &mut seen_revisions,
            &mut row_bytes,
            ServerPixelFormat::DEFAULT,
            UpdateRequest {
                incremental: true,
                x: 0,
                y: 0,
                width: 32,
                height: 1,
            },
        )
        .unwrap();
        let mut empty = [0; 4];
        client_stream.read_exact(&mut empty).unwrap();
        assert_eq!(empty, [0, 0, 0, 0]);
    }

    fn start_insecure_server(framebuffer: Framebuffer) -> (Arc<VncServer>, std::net::SocketAddr) {
        let server = Arc::new(
            VncServer::bind(
                "127.0.0.1:0",
                framebuffer,
                ServerConfig {
                    allow_insecure: true,
                    ..ServerConfig::default()
                },
            )
            .unwrap(),
        );
        let address = server.local_addr().unwrap();
        let runner = Arc::clone(&server);
        std::thread::spawn(move || runner.run());
        (server, address)
    }

    /// Complete an RFB 3.8 None-security handshake and advertise `encodings`.
    fn raw_client(address: std::net::SocketAddr, encodings: &[i32]) -> (TcpStream, u16, u16) {
        raw_client_with(address, None, encodings)
    }

    /// Like [`raw_client`], logging in when there is a `password`.
    fn raw_client_with(
        address: std::net::SocketAddr,
        password: Option<&str>,
        encodings: &[i32],
    ) -> (TcpStream, u16, u16) {
        let mut client = TcpStream::connect(address).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut banner = [0; 12];
        client.read_exact(&mut banner).unwrap();
        client.write_all(&banner).unwrap();
        let mut security = [0; 2];
        client.read_exact(&mut security).unwrap();
        client
            .write_all(&[if password.is_some() { 2 } else { 1 }])
            .unwrap();
        if let Some(password) = password {
            let mut challenge = [0; 16];
            client.read_exact(&mut challenge).unwrap();
            client
                .write_all(&vnc_response(&challenge, password))
                .unwrap();
        }
        let mut security_result = [0; 4];
        client.read_exact(&mut security_result).unwrap();
        client.write_all(&[1]).unwrap();
        let mut server_init = [0; 24];
        client.read_exact(&mut server_init).unwrap();
        let name_len = u32::from_be_bytes(server_init[20..24].try_into().unwrap()) as usize;
        client.read_exact(&mut vec![0; name_len]).unwrap();
        let mut message = vec![2, 0];
        message.extend_from_slice(&(encodings.len() as u16).to_be_bytes());
        for encoding in encodings {
            message.extend_from_slice(&encoding.to_be_bytes());
        }
        client.write_all(&message).unwrap();
        (
            client,
            u16::from_be_bytes([server_init[0], server_init[1]]),
            u16::from_be_bytes([server_init[2], server_init[3]]),
        )
    }

    fn request(client: &mut TcpStream, incremental: bool, width: u16, height: u16) {
        let mut message = [3, u8::from(incremental), 0, 0, 0, 0, 0, 0, 0, 0];
        message[6..8].copy_from_slice(&width.to_be_bytes());
        message[8..10].copy_from_slice(&height.to_be_bytes());
        client.write_all(&message).unwrap();
    }

    /// Read one FramebufferUpdate of 32-bit Raw or DesktopSize rectangles.
    fn read_rectangles(client: &mut TcpStream) -> Vec<(u16, u16, u16, u16, i32, Vec<u8>)> {
        let mut header = [0; 4];
        client.read_exact(&mut header).unwrap();
        assert_eq!(header[0], 0);
        let count = u16::from_be_bytes([header[2], header[3]]);
        (0..count)
            .map(|_| {
                let mut rect = [0; 12];
                client.read_exact(&mut rect).unwrap();
                let field = |index: usize| u16::from_be_bytes([rect[index], rect[index + 1]]);
                let encoding = i32::from_be_bytes(rect[8..12].try_into().unwrap());
                let mut pixels = Vec::new();
                if encoding == 0 {
                    pixels = vec![0; usize::from(field(4)) * usize::from(field(6)) * 4];
                    client.read_exact(&mut pixels).unwrap();
                }
                (field(0), field(2), field(4), field(6), encoding, pixels)
            })
            .collect()
    }

    #[test]
    fn session_negotiates_scale_and_survives_repeated_resizes() {
        for (push, encoding) in [
            (false, Encoding::Raw),
            (true, Encoding::Raw),
            (false, Encoding::Tight { quality: 6 }),
            (true, Encoding::Tight { quality: 6 }),
        ] {
            let (server, address) = start_insecure_server(Framebuffer::new(4, 2).unwrap());
            server.set_serve_scale(100);
            let mut session = Session::connect_with_encoding(
                &address.to_string(),
                true,
                encoding,
                || unreachable!(),
            )
            .unwrap();
            session.set_continuous_updates(push);
            let writer = session.writer();
            assert!(writer.request_serve_scale(50).is_err());
            let mut framebuffer = Framebuffer::new(4, 2).unwrap();
            let mut scratch = Vec::new();
            writer.request_update(false, 4, 2).unwrap();
            session
                .read_update_pipelined(&mut scratch, |x, y, w, h, bytes| {
                    framebuffer.apply_raw(x, y, w, h, bytes)
                })
                .unwrap();
            assert_eq!(writer.serve_scale(), Some(100));
            assert!(writer.request_serve_scale(24).is_err());
            assert!(writer.request_serve_scale(101).is_err());
            for (percent, width, height) in [(50, 2, 1), (25, 1, 1), (100, 4, 2)] {
                writer.request_serve_scale(percent).unwrap();
                let deadline = Instant::now() + Duration::from_secs(2);
                while server.requested_serve_scale() != percent {
                    assert!(Instant::now() < deadline);
                    std::thread::sleep(Duration::from_millis(1));
                }
                let mut resized = Framebuffer::new(width, height).unwrap();
                resized.pixels_mut().fill(0x00ff_1020);
                server.update_framebuffer(&resized).unwrap();
                server.set_serve_scale(percent);
                while framebuffer.pixels() != resized.pixels()
                    || writer.serve_scale() != Some(percent)
                {
                    assert!(Instant::now() < deadline);
                    session
                        .read_update_pipelined(&mut scratch, |x, y, w, h, bytes| {
                            if bytes.is_empty() {
                                framebuffer = Framebuffer::new(w, h)?;
                            } else {
                                framebuffer.apply_raw(x, y, w, h, bytes)?;
                            }
                            Ok(())
                        })
                        .unwrap();
                }
                assert_eq!((session.info.width, session.info.height), (width, height));
                assert_eq!(framebuffer.pixels(), resized.pixels());
                // A live picture alone does not prove the input reader survived.
                writer.key(0x61, true).unwrap();
                writer.key(0x61, false).unwrap();
                writer.pointer(1, width - 1, height - 1).unwrap();
                writer.pointer(0, width - 1, height - 1).unwrap();
                for down in [true, false] {
                    assert_eq!(
                        pointer_event(&server),
                        ClientEvent::Key {
                            client_id: 1,
                            keysym: 0x61,
                            down,
                        }
                    );
                }
                for buttons in [1, 0] {
                    assert_eq!(
                        pointer_event(&server),
                        ClientEvent::Pointer {
                            client_id: 1,
                            buttons,
                            x: width - 1,
                            y: height - 1,
                        }
                    );
                }
            }
            writer.shutdown().unwrap();
            assert_eq!(
                pointer_event(&server),
                ClientEvent::ClientDisconnected { client_id: 1 }
            );
            let reconnected = Session::connect_with_encoding(
                &address.to_string(),
                true,
                encoding,
                || unreachable!(),
            )
            .unwrap();
            let writer = reconnected.writer();
            writer.key(0x62, true).unwrap();
            writer.key(0x62, false).unwrap();
            writer.pointer(0, 3, 1).unwrap();
            for down in [true, false] {
                assert_eq!(
                    pointer_event(&server),
                    ClientEvent::Key {
                        client_id: 2,
                        keysym: 0x62,
                        down,
                    }
                );
            }
            assert_eq!(
                pointer_event(&server),
                ClientEvent::Pointer {
                    client_id: 2,
                    buttons: 0,
                    x: 3,
                    y: 1,
                }
            );
            writer.shutdown().unwrap();
            server.stop();
        }
    }

    #[test]
    fn served_size_requests_require_negotiation_and_valid_percentages() {
        for (encodings, suffix) in [
            (vec![0, DESKTOP_SIZE_ENCODING], vec![50]),
            (vec![0, SERVE_SCALE_ENCODING], vec![50]),
            (
                vec![0, DESKTOP_SIZE_ENCODING, SERVE_SCALE_ENCODING],
                vec![24],
            ),
            (
                vec![0, DESKTOP_SIZE_ENCODING, SERVE_SCALE_ENCODING],
                vec![101],
            ),
            (
                vec![0, DESKTOP_SIZE_ENCODING, SERVE_SCALE_ENCODING],
                vec![50, 0],
            ),
        ] {
            let (server, address) = start_insecure_server(Framebuffer::new(2, 1).unwrap());
            server.set_serve_scale(100);
            let (mut client, _, _) = raw_client(address, &encodings);
            let mut payload = SERVE_SCALE_FENCE.to_vec();
            payload.extend(suffix);
            client
                .write_all(&fence_message(FENCE_REQUEST, &payload))
                .unwrap();
            assert!(!matches!(client.read(&mut [0]), Ok(1)));
            assert_eq!(server.requested_serve_scale(), 100);
            server.stop();
        }
    }

    #[test]
    fn viewers_are_told_when_the_desktop_cannot_be_captured_and_when_it_returns() {
        fn read(session: &mut Session) {
            session
                .read_update_pipelined(&mut Vec::new(), |_, _, _, _, _| Ok(()))
                .unwrap()
        }
        for push in [false, true] {
            let (server, address) = start_insecure_server(Framebuffer::new(4, 2).unwrap());
            let mut session = Session::connect_with_encoding(
                &address.to_string(),
                true,
                Encoding::Raw,
                || unreachable!(),
            )
            .unwrap();
            session.set_continuous_updates(push);
            let writer = session.writer();
            writer.request_update(false, 4, 2).unwrap();
            read(&mut session);
            assert_eq!(writer.capture_status(), CaptureStatus::Live);
            let deadline = Instant::now() + Duration::from_secs(2);
            for status in [
                CaptureStatus::NoDisplay,
                CaptureStatus::SecureDesktop,
                CaptureStatus::Live,
            ] {
                // Nothing else changes: the announcement alone must arrive.
                server.set_capture_status(status);
                while writer.capture_status() != status {
                    assert!(Instant::now() < deadline, "{status:?} was not announced");
                    read(&mut session);
                }
            }
            writer.shutdown().unwrap();
            server.stop();
        }
    }

    #[test]
    fn viewers_are_told_when_the_host_rejects_their_input_and_when_it_accepts_it_again() {
        fn read(session: &mut Session) {
            session
                .read_update_pipelined(&mut Vec::new(), |_, _, _, _, _| Ok(()))
                .unwrap()
        }
        for push in [false, true] {
            let (server, address) = start_insecure_server(Framebuffer::new(4, 2).unwrap());
            let mut session = Session::connect_with_encoding(
                &address.to_string(),
                true,
                Encoding::Raw,
                || unreachable!(),
            )
            .unwrap();
            session.set_continuous_updates(push);
            let writer = session.writer();
            writer.request_update(false, 4, 2).unwrap();
            read(&mut session);
            assert_eq!(writer.input_status(), InputStatus::Accepted);
            let deadline = Instant::now() + Duration::from_secs(2);
            for status in [
                InputStatus::BlockedByElevatedApp,
                InputStatus::Rejected,
                InputStatus::Accepted,
            ] {
                // Nothing else changes: the announcement alone must arrive.
                server.set_input_status(status);
                while writer.input_status() != status {
                    assert!(Instant::now() < deadline, "{status:?} was not announced");
                    read(&mut session);
                }
                // Input status is separate from the picture's status.
                assert_eq!(writer.capture_status(), CaptureStatus::Live);
            }
            writer.shutdown().unwrap();
            server.stop();
        }
    }

    #[test]
    fn session_negotiates_display_switching_and_follows_the_served_display() {
        fn read(session: &mut Session, framebuffer: &mut Framebuffer) {
            session
                .read_update_pipelined(&mut Vec::new(), |x, y, w, h, bytes| {
                    if bytes.is_empty() {
                        *framebuffer = Framebuffer::new(w, h)?;
                        Ok(())
                    } else {
                        framebuffer.apply_raw(x, y, w, h, bytes)
                    }
                })
                .unwrap()
        }
        for push in [false, true] {
            let (server, address) = start_insecure_server(Framebuffer::new(4, 2).unwrap());
            let mut session = Session::connect_with_encoding(
                &address.to_string(),
                true,
                Encoding::Raw,
                || unreachable!(),
            )
            .unwrap();
            session.set_continuous_updates(push);
            let writer = session.writer();
            let mut framebuffer = Framebuffer::new(4, 2).unwrap();
            writer.request_update(false, 4, 2).unwrap();
            read(&mut session, &mut framebuffer);
            // Nothing is offered until the host enables it.
            assert_eq!(writer.serve_display(), None);
            assert!(writer.request_serve_display(1).is_err());

            server.set_serve_display(ServedDisplays {
                served: 1,
                count: 2,
            });
            let deadline = Instant::now() + Duration::from_secs(2);
            while writer.serve_display().is_none() {
                assert!(Instant::now() < deadline);
                read(&mut session, &mut framebuffer);
            }
            assert_eq!(
                writer.serve_display(),
                Some(ServedDisplays {
                    served: 1,
                    count: 2
                })
            );
            assert!(
                writer
                    .request_serve_display(MAX_SERVED_DISPLAYS + 1)
                    .is_err()
            );
            assert_eq!(server.take_source_request(), None);
            // All displays (0), and a number past the attached count, which a
            // viewer may send right after a display is unplugged.
            for display in [0, 2, 5] {
                writer.request_serve_display(display).unwrap();
                let mut taken = None;
                while taken.is_none() {
                    assert!(Instant::now() < deadline);
                    std::thread::sleep(Duration::from_millis(1));
                    taken = server.take_source_request();
                }
                assert_eq!(taken, Some(SourceRequest::Display(display)));
                assert_eq!(server.take_source_request(), None);
            }
            // The host publishes what it serves; the viewer follows.
            let mut wide = Framebuffer::new(8, 2).unwrap();
            wide.pixels_mut().fill(0x0010_2030);
            server.update_framebuffer(&wide).unwrap();
            server.set_serve_display(ServedDisplays {
                served: 0,
                count: 2,
            });
            while writer.serve_display().map(|displays| displays.served) != Some(0)
                || framebuffer.pixels() != wide.pixels()
            {
                assert!(Instant::now() < deadline);
                read(&mut session, &mut framebuffer);
            }
            assert_eq!((session.info.width, session.info.height), (8, 2));
            writer.shutdown().unwrap();
            server.stop();
        }
    }

    #[test]
    fn display_requests_require_negotiation_and_valid_numbers() {
        for (encodings, suffix) in [
            (vec![0, DESKTOP_SIZE_ENCODING], vec![1]),
            (vec![0, SERVE_DISPLAY_ENCODING], vec![1]),
            (
                vec![0, DESKTOP_SIZE_ENCODING, SERVE_DISPLAY_ENCODING],
                vec![MAX_SERVED_DISPLAYS + 1],
            ),
            (
                vec![0, DESKTOP_SIZE_ENCODING, SERVE_DISPLAY_ENCODING],
                vec![1, 0],
            ),
            (
                vec![0, DESKTOP_SIZE_ENCODING, SERVE_DISPLAY_ENCODING],
                vec![],
            ),
        ] {
            let (server, address) = start_insecure_server(Framebuffer::new(2, 1).unwrap());
            server.set_serve_display(ServedDisplays {
                served: 1,
                count: 1,
            });
            let (mut client, _, _) = raw_client(address, &encodings);
            let mut payload = SERVE_DISPLAY_FENCE.to_vec();
            payload.extend(suffix);
            client
                .write_all(&fence_message(FENCE_REQUEST, &payload))
                .unwrap();
            assert!(!matches!(client.read(&mut [0]), Ok(1)));
            assert_eq!(server.take_source_request(), None);
            server.stop();
        }
        // A host that never offered switching rejects requests too.
        let (server, address) = start_insecure_server(Framebuffer::new(2, 1).unwrap());
        let (mut client, _, _) =
            raw_client(address, &[0, DESKTOP_SIZE_ENCODING, SERVE_DISPLAY_ENCODING]);
        let mut payload = SERVE_DISPLAY_FENCE.to_vec();
        payload.push(1);
        client
            .write_all(&fence_message(FENCE_REQUEST, &payload))
            .unwrap();
        assert!(!matches!(client.read(&mut [0]), Ok(1)));
        assert_eq!(server.take_source_request(), None);
        server.stop();
    }

    const WINDOWS_PASSWORD: &str = "window";

    /// A server whose viewers log in with [`WINDOWS_PASSWORD`].
    fn start_password_server() -> (Arc<VncServer>, std::net::SocketAddr) {
        let server = Arc::new(
            VncServer::bind(
                "127.0.0.1:0",
                Framebuffer::new(4, 2).unwrap(),
                ServerConfig {
                    password: Some(WINDOWS_PASSWORD.into()),
                    ..ServerConfig::default()
                },
            )
            .unwrap(),
        );
        let address = server.local_addr().unwrap();
        let runner = Arc::clone(&server);
        std::thread::spawn(move || runner.run());
        (server, address)
    }

    fn host_window(id: u32, title: &str) -> HostWindow {
        HostWindow {
            id,
            app: "app".into(),
            title: title.into(),
            minimized: false,
            capture_failed: false,
        }
    }

    #[test]
    fn session_lists_host_windows_on_request_and_follows_the_served_one() {
        for push in [false, true] {
            let (server, address) = start_password_server();
            let mut session =
                Session::connect_with_encoding(&address.to_string(), false, Encoding::Raw, || {
                    Ok(WINDOWS_PASSWORD.into())
                })
                .unwrap();
            session.set_continuous_updates(push);
            let writer = session.writer();
            writer.request_update(false, 4, 2).unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut read_until = |what: &str, done: &dyn Fn() -> bool| {
                while !done() {
                    assert!(Instant::now() < deadline, "{what}");
                    session
                        .read_update_pipelined(&mut Vec::new(), |_, _, _, _, _| Ok(()))
                        .unwrap();
                }
            };
            let host_until = |what: &str, done: &mut dyn FnMut() -> bool| {
                while !done() {
                    assert!(Instant::now() < deadline, "{what}");
                    std::thread::sleep(Duration::from_millis(1));
                }
            };
            // Nothing is offered until the host enables it.
            assert!(!writer.offers_windows());
            assert!(writer.request_window_list().is_err());
            assert!(writer.request_serve_window(1).is_err());
            server.set_serve_window(None);
            read_until("no offer", &|| writer.offers_windows());
            assert_eq!(writer.serve_window(), None);
            assert!(writer.host_windows().is_empty());

            // A list the viewer did not ask for is not sent to it.
            server.set_window_list(&[host_window(1, "private")]);
            let status = |state| Some(ServedWindow { id: 5, state });
            server.set_serve_window(status(WindowState::Live));
            read_until("no status", &|| writer.serve_window().is_some());
            assert!(writer.host_windows().is_empty());

            assert!(!server.take_window_list_request());
            writer.request_window_list().unwrap();
            host_until("no list request", &mut || server.take_window_list_request());
            assert!(!server.take_window_list_request());
            let windows = [host_window(5, "one"), host_window(6, "two")];
            server.set_window_list(&windows);
            read_until("no list", &|| !writer.host_windows().is_empty());
            assert_eq!(*writer.host_windows(), windows);

            // One list per request.
            server.set_window_list(&[host_window(7, "later")]);
            for state in [WindowState::Hidden, WindowState::Closed, WindowState::Live] {
                server.set_serve_window(status(state));
                read_until("no new state", &|| writer.serve_window() == status(state));
            }
            assert_eq!(*writer.host_windows(), windows);
            server.set_serve_window(None);
            read_until("no display", &|| writer.serve_window().is_none());

            // Displays and windows share one choice: the last request wins.
            server.set_serve_display(ServedDisplays {
                served: 1,
                count: 1,
            });
            read_until("no displays", &|| writer.serve_display().is_some());
            assert!(writer.request_serve_window(0).is_err());
            let mut taken = None;
            for (request, expected) in [
                (Some(6), SourceRequest::Window(6)),
                (None, SourceRequest::Display(1)),
            ] {
                match request {
                    Some(id) => writer.request_serve_window(id).unwrap(),
                    None => writer.request_serve_display(1).unwrap(),
                }
                host_until("no source request", &mut || {
                    taken = server.take_source_request();
                    taken.is_some()
                });
                assert_eq!(taken, Some(expected));
            }
            writer.request_serve_display(1).unwrap();
            writer.request_serve_window(6).unwrap();
            writer.request_window_list().unwrap();
            // The list request follows them on the same connection.
            host_until("no list request", &mut || server.take_window_list_request());
            assert_eq!(server.take_source_request(), Some(SourceRequest::Window(6)));
            assert_eq!(server.take_source_request(), None);
            writer.shutdown().unwrap();
            server.stop();
        }
    }

    #[test]
    fn viewers_get_the_window_pictures_they_ask_for() {
        let (server, address) = start_password_server();
        let mut session =
            Session::connect_with_encoding(&address.to_string(), false, Encoding::Raw, || {
                Ok(WINDOWS_PASSWORD.into())
            })
            .unwrap();
        session.set_continuous_updates(true);
        let writer = session.writer();
        writer.request_update(false, 4, 2).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut read_until = |what: &str, done: &dyn Fn() -> bool| {
            while !done() {
                assert!(Instant::now() < deadline, "{what}");
                session
                    .read_update_pipelined(&mut Vec::new(), |_, _, _, _, _| Ok(()))
                    .unwrap();
            }
        };
        let host_until = |what: &str, done: &mut dyn FnMut() -> bool| {
            while !done() {
                assert!(Instant::now() < deadline, "{what}");
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        // Pictures follow the offer of the windows themselves.
        server.offer_window_previews();
        server.set_serve_window(None);
        read_until("no offer", &|| writer.offers_window_previews());
        assert!(writer.request_window_preview(0).is_err());

        // A picture from before the request is not sent.
        let jpeg = {
            let mut jpeg = Vec::new();
            jpeg_encoder::Encoder::new(&mut jpeg, 90)
                .encode(&[10, 200, 30].repeat(6), 3, 2, jpeg_encoder::ColorType::Rgb)
                .unwrap();
            jpeg
        };
        server.set_window_preview(4, Some(((3, 2), &jpeg))).unwrap();
        writer.request_window_preview(4).unwrap();
        writer.request_window_preview(5).unwrap();
        let mut requests = Vec::new();
        host_until("no picture requests", &mut || {
            requests.extend(server.take_window_preview_requests());
            requests.len() == 2
        });
        assert_eq!(requests, [4, 5]);
        server.set_window_preview(5, None).unwrap();
        read_until("no empty picture", &|| !writer.window_previews().is_empty());
        let previews = writer.window_previews();
        assert_eq!(previews.len(), 1);
        assert_eq!(previews[0].0, 5);
        assert!(previews[0].1.is_empty());
        server.set_window_preview(4, Some(((3, 2), &jpeg))).unwrap();
        read_until("no picture", &|| writer.window_previews().len() == 2);
        let (id, preview) = writer.window_previews().pop().unwrap();
        assert_eq!((id, preview.width, preview.height), (4, 3, 2));
        assert_eq!(preview.pixels.len(), 6);
        // Each request is answered once.
        assert!(server.take_window_preview_requests().is_empty());
        writer.shutdown().unwrap();
        server.stop();
    }

    #[test]
    fn window_picture_requests_need_their_own_offer_and_encoding() {
        let windows = [0, DESKTOP_SIZE_ENCODING, SERVE_WINDOW_ENCODING];
        let pictures = [
            0,
            DESKTOP_SIZE_ENCODING,
            SERVE_WINDOW_ENCODING,
            WINDOW_PREVIEW_ENCODING,
        ];
        let request = [2, 0, 0, 0, 1].as_slice();
        for (offered, encodings, request) in [
            (false, pictures.as_slice(), request),
            (true, &windows, request),
            (true, &pictures, &[2, 0, 0, 0, 0]),
            (true, &pictures, &[2, 0, 0, 1]),
        ] {
            let (server, address) = start_password_server();
            server.set_serve_window(None);
            if offered {
                server.offer_window_previews();
            }
            let (mut client, _, _) = raw_client_with(address, Some(WINDOWS_PASSWORD), encodings);
            let payload = [SERVE_WINDOW_FENCE, request].concat();
            client
                .write_all(&fence_message(FENCE_REQUEST, &payload))
                .unwrap();
            assert!(
                !matches!(client.read(&mut [0]), Ok(1)),
                "{offered} {encodings:?} {request:?}"
            );
            assert!(server.take_window_preview_requests().is_empty());
            server.stop();
        }
        let (server, address) = start_password_server();
        server.set_serve_window(None);
        server.offer_window_previews();
        let (mut client, _, _) = raw_client_with(address, Some(WINDOWS_PASSWORD), &pictures);
        let payload = [SERVE_WINDOW_FENCE, request].concat();
        client
            .write_all(&fence_message(FENCE_REQUEST, &payload))
            .unwrap();
        assert!(matches!(client.read(&mut [0]), Ok(1)));
        let deadline = Instant::now() + Duration::from_secs(5);
        while server.take_window_preview_requests() != [1] {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(1));
        }
        server.stop();
    }

    /// Read updates until `done`. Sound is no update, so each read asks for
    /// one that it can return after.
    fn read_until(session: &mut Session, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done() {
            assert!(Instant::now() < deadline);
            session.writer().request_update(false, 4, 2).unwrap();
            session
                .read_update_pipelined(&mut Vec::new(), |_, _, _, _, _| Ok(()))
                .unwrap();
        }
    }

    const SOUND: AudioSet = AudioSet {
        sound: true,
        microphone: false,
    };
    const SOUND_AND_MICROPHONE: AudioSet = AudioSet {
        sound: true,
        microphone: true,
    };

    #[test]
    fn sound_and_the_microphone_cross_only_while_each_is_on() {
        let (server, address) = start_password_server();
        let audio = server.audio();
        audio.set_offer(SOUND_AND_MICROPHONE);
        let mut session =
            Session::connect_with_encoding(&address.to_string(), false, Encoding::Raw, || {
                Ok(WINDOWS_PASSWORD.into())
            })
            .unwrap();
        let writer = session.writer();
        let heard = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&heard);
        writer
            .on_sound(move |samples| {
                assert_eq!(samples.len(), SOUND_BLOCK_SAMPLES);
                counter.fetch_add(1, Ordering::Relaxed);
            })
            .unwrap();
        read_until(&mut session, || {
            writer.audio_offer() == SOUND_AND_MICROPHONE
        });
        // The offer turned nothing on, so there is nothing to capture.
        audio.send_sound(&[500; SOUND_BLOCK_SAMPLES]);
        assert!(audio.demand().is_empty());

        let off = AudioSet::default();
        let wait = Duration::from_secs(5);
        writer.select_audio(SOUND).unwrap();
        assert_eq!(audio.wait_demand(off, wait), SOUND);
        for _ in 0..3 {
            audio.send_sound(&[500; SOUND_BLOCK_SAMPLES]);
        }
        read_until(&mut session, || heard.load(Ordering::Relaxed) == 3);

        writer.select_audio(SOUND_AND_MICROPHONE).unwrap();
        assert_eq!(audio.wait_demand(SOUND, wait), SOUND_AND_MICROPHONE);
        let mut encoder = AudioEncoder::<1>::default();
        for _ in 0..4 {
            let block = encoder.encode(&[9_000; MICROPHONE_BLOCK_SAMPLES]);
            writer.send_microphone(&block).unwrap();
        }
        let mut mixed = [0; MICROPHONE_BLOCK_SAMPLES];
        let deadline = Instant::now() + wait;
        while mixed[MICROPHONE_BLOCK_SAMPLES - 1] < 8_000 {
            assert!(Instant::now() < deadline);
            audio.mix_microphones(&mut mixed);
            std::thread::sleep(Duration::from_millis(1));
        }

        // Turning it off ends the demand, and the session goes on.
        writer.select_audio(off).unwrap();
        assert!(audio.wait_demand(SOUND_AND_MICROPHONE, wait).is_empty());
        writer
            .send_microphone(&encoder.encode(&[0; MICROPHONE_BLOCK_SAMPLES]))
            .unwrap();
        audio.set_offer(off);
        read_until(&mut session, || writer.audio_offer().is_empty());

        // A viewer that leaves with its microphone on frees it.
        audio.set_offer(SOUND_AND_MICROPHONE);
        read_until(&mut session, || !writer.audio_offer().is_empty());
        writer.select_audio(SOUND_AND_MICROPHONE).unwrap();
        assert_eq!(audio.wait_demand(off, wait), SOUND_AND_MICROPHONE);
        writer.shutdown().unwrap();
        assert!(audio.wait_demand(SOUND_AND_MICROPHONE, wait).is_empty());
        server.stop();
    }

    #[test]
    fn viewers_without_audio_or_a_password_are_never_sent_any() {
        let select = [AUDIO_MESSAGE, 0, 0, 1, 1];
        let (locked, locked_address) = start_password_server();
        let (open, open_address) = start_insecure_server(Framebuffer::new(4, 2).unwrap());
        for (server, address, password, encodings) in [
            (&locked, locked_address, Some(WINDOWS_PASSWORD), &[0][..]),
            (&open, open_address, None, &[0, AUDIO_ENCODING][..]),
        ] {
            server.audio().set_offer(SOUND_AND_MICROPHONE);
            let (mut client, width, height) = raw_client_with(address, password, encodings);
            request(&mut client, false, width, height);
            // Video works, and the offer is not in it.
            let rectangles = read_rectangles(&mut client);
            assert!(rectangles.iter().all(|rect| rect.4 == 0));
            // One that asks anyway is disconnected.
            client.write_all(&select).unwrap();
            assert!(!matches!(client.read(&mut [0]), Ok(1)));
            assert!(server.audio().demand().is_empty());
            server.stop();
        }
    }

    #[test]
    fn malformed_audio_messages_end_the_session() {
        let (server, address) = start_password_server();
        server.audio().set_offer(SOUND_AND_MICROPHONE);
        let mut block = vec![AUDIO_MESSAGE, 2, 0, 243];
        block.extend_from_slice(&[0xff; MICROPHONE_BLOCK_BYTES]);
        for message in [
            vec![AUDIO_MESSAGE, 0, 0, 1, 4],
            vec![AUDIO_MESSAGE, 0, 255, 255],
            vec![AUDIO_MESSAGE, 1, 1, 230],
            block,
        ] {
            let (mut client, _, _) =
                raw_client_with(address, Some(WINDOWS_PASSWORD), &[0, AUDIO_ENCODING]);
            client.write_all(&message).unwrap();
            assert!(!matches!(client.read(&mut [0]), Ok(1)), "{message:?}");
        }
        server.stop();
    }

    #[test]
    fn viewers_without_a_password_login_never_see_host_windows() {
        let (server, address) = start_insecure_server(Framebuffer::new(4, 2).unwrap());
        server.set_serve_window(Some(ServedWindow {
            id: 1,
            state: WindowState::Live,
        }));
        server.set_window_list(&[host_window(1, "private")]);
        let mut session = Session::connect_with_encoding(
            &address.to_string(),
            true,
            Encoding::Raw,
            || unreachable!(),
        )
        .unwrap();
        let writer = session.writer();
        writer.request_update(false, 4, 2).unwrap();
        // The display announcement that follows the window's arrives alone.
        server.set_serve_display(ServedDisplays {
            served: 1,
            count: 1,
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while writer.serve_display().is_none() {
            assert!(Instant::now() < deadline);
            session
                .read_update_pipelined(&mut Vec::new(), |_, _, _, _, _| Ok(()))
                .unwrap();
        }
        assert!(!writer.offers_windows());
        assert!(writer.request_window_list().is_err());
        writer.shutdown().unwrap();

        // A client that asks anyway is disconnected.
        for request in [vec![0], vec![1, 0, 0, 0, 1]] {
            let (mut client, _, _) =
                raw_client(address, &[0, DESKTOP_SIZE_ENCODING, SERVE_WINDOW_ENCODING]);
            let payload = [SERVE_WINDOW_FENCE, &request].concat();
            client
                .write_all(&fence_message(FENCE_REQUEST, &payload))
                .unwrap();
            assert!(!matches!(client.read(&mut [0]), Ok(1)));
            assert!(!server.take_window_list_request());
            assert_eq!(server.take_source_request(), None);
        }
        server.stop();
    }

    #[test]
    fn window_requests_require_negotiation_and_valid_payloads() {
        let negotiated = [0, DESKTOP_SIZE_ENCODING, SERVE_WINDOW_ENCODING];
        let list = [0].as_slice();
        for (offered, encodings, request) in [
            (true, [0, DESKTOP_SIZE_ENCODING].as_slice(), list),
            (true, &[0, SERVE_WINDOW_ENCODING], list),
            (false, &negotiated, list),
            (true, &negotiated, &[]),
            (true, &negotiated, &[0, 0]),
            (true, &negotiated, &[1]),
            (true, &negotiated, &[1, 0, 0, 1]),
            (true, &negotiated, &[1, 0, 0, 0, 0]),
            (true, &negotiated, &[1, 0, 0, 0, 1, 0]),
            (true, &negotiated, &[2]),
        ] {
            let (server, address) = start_password_server();
            if offered {
                server.set_serve_window(None);
            }
            let (mut client, _, _) = raw_client_with(address, Some(WINDOWS_PASSWORD), encodings);
            let payload = [SERVE_WINDOW_FENCE, request].concat();
            client
                .write_all(&fence_message(FENCE_REQUEST, &payload))
                .unwrap();
            assert!(
                !matches!(client.read(&mut [0]), Ok(1)),
                "{offered} {encodings:?} {request:?}"
            );
            assert!(!server.take_window_list_request());
            assert_eq!(server.take_source_request(), None);
            server.stop();
        }
        // The same client with a valid request is answered.
        let (server, address) = start_password_server();
        server.set_serve_window(None);
        let (mut client, _, _) = raw_client_with(address, Some(WINDOWS_PASSWORD), &negotiated);
        let payload = [SERVE_WINDOW_FENCE, list].concat();
        client
            .write_all(&fence_message(FENCE_REQUEST, &payload))
            .unwrap();
        assert!(matches!(client.read(&mut [0]), Ok(1)));
        assert!(server.take_window_list_request());
        server.stop();
    }

    #[test]
    fn display_capability_parser_rejects_invalid_announcements() {
        let update = |x: u16, y: u16, width: u16, height: u16| {
            let mut update = vec![0, 0, 0, 1];
            for value in [x, y, width, height] {
                update.extend_from_slice(&value.to_be_bytes());
            }
            update.extend_from_slice(&SERVE_DISPLAY_ENCODING.to_be_bytes());
            update
        };
        for (x, y, width, height) in [
            (0, 0, 0, 0),
            (3, 2, 0, 0),
            (1, 17, 0, 0),
            (1, 2, 1, 0),
            (1, 2, 0, 1),
            (256, 2, 0, 0),
        ] {
            let mut fb = Framebuffer::new(1, 1).unwrap();
            assert!(
                read_update(
                    &mut &update(x, y, width, height)[..],
                    &mut fb,
                    &mut Vec::new()
                )
                .is_err(),
                "({x}, {y}, {width}, {height}) was accepted"
            );
        }
        for (x, y) in [(0, 1), (1, 1), (16, 16)] {
            let mut fb = Framebuffer::new(1, 1).unwrap();
            read_update(&mut &update(x, y, 0, 0)[..], &mut fb, &mut Vec::new()).unwrap();
        }
    }

    #[test]
    fn desktop_size_parser_validates_geometry_and_following_pixels() {
        for (x, y, w, h) in [
            (0, 0, 0, 1),
            (0, 0, 8193, 1),
            (0, 0, 8192, 8192),
            (1, 0, 2, 1),
        ] {
            let mut update = vec![0, 0, 0, 1];
            for value in [x, y, w, h] {
                update.extend_from_slice(&(value as u16).to_be_bytes());
            }
            update.extend_from_slice(&DESKTOP_SIZE_ENCODING.to_be_bytes());
            let mut fb = Framebuffer::new(1, 1).unwrap();
            assert!(read_update(&mut &update[..], &mut fb, &mut Vec::new()).is_err());
        }
        let mut update = vec![0, 0, 0, 2];
        for value in [0u16, 0, 2, 1] {
            update.extend_from_slice(&value.to_be_bytes());
        }
        update.extend_from_slice(&DESKTOP_SIZE_ENCODING.to_be_bytes());
        for value in [1u16, 0, 1, 1] {
            update.extend_from_slice(&value.to_be_bytes());
        }
        update.extend_from_slice(&0i32.to_be_bytes());
        update.extend_from_slice(&[0x20, 0x10, 0xff, 0]);
        let mut fb = Framebuffer::new(1, 1).unwrap();
        read_update(&mut &update[..], &mut fb, &mut Vec::new()).unwrap();
        assert_eq!(fb.pixels(), &[0, 0x00ff_1020]);
    }

    #[test]
    fn desktop_size_clients_follow_a_framebuffer_resize() {
        let (server, address) = start_insecure_server(Framebuffer::new(2, 1).unwrap());
        let (mut client, width, height) = raw_client(address, &[0, DESKTOP_SIZE_ENCODING]);
        assert_eq!((width, height), (2, 1));
        request(&mut client, false, 2, 1);
        assert_eq!(read_rectangles(&mut client).len(), 1);

        let mut resized = Framebuffer::new(3, 2).unwrap();
        resized.pixels_mut()[5] = 0x00ff_0000;
        server.update_framebuffer(&resized).unwrap();
        // A request sized for the old framebuffer is answered with the new size.
        request(&mut client, true, 2, 1);
        assert_eq!(
            read_rectangles(&mut client),
            [(0, 0, 3, 2, DESKTOP_SIZE_ENCODING, Vec::new())]
        );
        // Pointer events for the old size that are still in flight are
        // dropped rather than ending the session.
        client.write_all(&[5, 0, 0, 9, 0, 9]).unwrap();
        request(&mut client, false, 3, 2);
        let update = read_rectangles(&mut client);
        assert_eq!(update.len(), 1);
        let (x, y, width, height, encoding, pixels) = &update[0];
        assert_eq!((*x, *y, *width, *height, *encoding), (0, 0, 3, 2, 0));
        assert_eq!(&pixels[5 * 4..5 * 4 + 4], &[0, 0, 0xff, 0]);

        client.write_all(&[5, 0, 0, 2, 0, 1]).unwrap();
        assert_eq!(
            server.recv_event_timeout(Duration::from_secs(1)).unwrap(),
            ClientEvent::Pointer {
                client_id: 1,
                buttons: 0,
                x: 2,
                y: 1,
            }
        );
        server.stop();
    }

    #[test]
    fn reader_drops_stale_pointer_events_before_the_writer_sees_a_resize() {
        let shared = Arc::new(Mutex::new(ServerFramebuffer::new(
            Framebuffer::new(4, 4).unwrap(),
        )));
        let session_state = session_shared(&shared);
        let mut reader = client_reader(&session_state, 1);
        let (session, _session_receiver) = std::sync::mpsc::sync_channel(1);
        let (events, event_receiver) = std::sync::mpsc::sync_channel(1);
        let (mut server_stream, mut client_stream) = tcp_pair();
        let mut read_pointer = |x: u8, y: u8| {
            client_stream.write_all(&[5, 0, 0, x, 0, y]).unwrap();
            read_client_message(&mut server_stream, &session, &events, &mut reader)
        };

        // Out of bounds without a resize is a protocol error.
        assert!(read_pointer(9, 0).is_err());
        // The writer has not run, so only the framebuffer knows it shrank.
        update_server_framebuffer(
            &shared,
            &session_state.geometry,
            &Framebuffer::new(2, 2).unwrap(),
        )
        .unwrap();
        read_pointer(3, 3).unwrap();
        assert!(event_receiver.try_recv().is_err());
        read_pointer(1, 1).unwrap();
        assert_eq!(
            event_receiver.try_recv().unwrap(),
            ClientEvent::Pointer {
                client_id: 1,
                buttons: 0,
                x: 1,
                y: 1,
            }
        );
    }

    #[test]
    fn clients_without_desktop_size_are_disconnected_on_resize() {
        let (server, address) = start_insecure_server(Framebuffer::new(2, 1).unwrap());
        let (mut client, _, _) = raw_client(address, &[0]);
        request(&mut client, false, 2, 1);
        read_rectangles(&mut client);
        server
            .update_framebuffer(&Framebuffer::new(4, 4).unwrap())
            .unwrap();
        let mut byte = [0];
        assert!(!matches!(client.read(&mut byte), Ok(1)));
        assert_eq!(
            server.recv_event_timeout(Duration::from_secs(1)).unwrap(),
            ClientEvent::ClientDisconnected { client_id: 1 }
        );
        server.stop();
    }

    #[test]
    fn stopping_the_server_disconnects_a_client_that_keeps_its_socket_open() {
        let (server, address) = start_insecure_server(Framebuffer::new(2, 1).unwrap());
        // The client never closes or sends again, like a peer that dropped
        // off the network, so only the server can end its reader thread.
        let (mut client, _, _) = raw_client(address, &[0]);
        request(&mut client, false, 2, 1);
        read_rectangles(&mut client);
        server.stop();
        assert_eq!(
            server.recv_event_timeout(Duration::from_secs(1)).unwrap(),
            ClientEvent::ClientDisconnected { client_id: 1 }
        );
        drop(client);
    }

    #[test]
    fn pending_incremental_request_is_answered_by_the_next_change() {
        let (server, address) = start_insecure_server(Framebuffer::new(2, 1).unwrap());
        let (mut client, _, _) = raw_client(address, &[0]);
        request(&mut client, false, 2, 1);
        read_rectangles(&mut client);

        request(&mut client, true, 2, 1);
        // Input sent while the request waits is delivered immediately.
        client.write_all(&[4, 1, 0, 0, 0, 0, 0, b'q']).unwrap();
        assert!(matches!(
            server.recv_event_timeout(Duration::from_secs(1)).unwrap(),
            ClientEvent::Key { keysym: 0x71, .. }
        ));
        let mut changed = Framebuffer::new(2, 1).unwrap();
        changed.pixels_mut()[1] = 0x0000_00ff;
        server.update_framebuffer(&changed).unwrap();
        let update = read_rectangles(&mut client);
        assert_eq!(update.len(), 1);
        assert_eq!(update[0].5, [0, 0, 0, 0, 0xff, 0, 0, 0]);

        // Without changes, an incremental request gets a throttled empty update.
        let started = Instant::now();
        request(&mut client, true, 2, 1);
        assert!(read_rectangles(&mut client).is_empty());
        assert!(started.elapsed() >= SERVER_EMPTY_UPDATE_INTERVAL / 2);
        server.stop();
    }

    #[test]
    fn damage_regions_limit_which_tiles_are_compared() {
        let shared = Arc::new(Mutex::new(ServerFramebuffer::new(
            Framebuffer::new(130, 2).unwrap(),
        )));
        let mut changed = Framebuffer::new(130, 2).unwrap();
        changed.pixels_mut()[0] = 1;
        changed.pixels_mut()[129] = 2;
        // Damage is compared per 64x64 tile: row 1 of the last tile also
        // syncs its row 0, while the undamaged first tile is skipped.
        let damage = DamageRect {
            x: 128,
            y: 1,
            width: 2,
            height: 1,
        };
        update_server_framebuffer_regions(&shared, &Geometry::default(), &changed, &[damage])
            .unwrap();
        {
            let fb = shared.lock().unwrap();
            assert_eq!(fb.tile_revisions, [0, 0, 1]);
            assert_eq!(fb.framebuffer.pixels()[0], 0);
            assert_eq!(fb.framebuffer.pixels()[129], 2);
        }
        let damage = DamageRect {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        };
        update_server_framebuffer_regions(&shared, &Geometry::default(), &changed, &[damage])
            .unwrap();
        {
            let fb = shared.lock().unwrap();
            assert_eq!(fb.tile_revisions, [2, 0, 1]);
            assert_eq!(fb.framebuffer.pixels()[0], 1);
        }
        let outside = DamageRect {
            x: 129,
            y: 0,
            width: 2,
            height: 1,
        };
        assert!(
            update_server_framebuffer_regions(&shared, &Geometry::default(), &changed, &[outside])
                .is_err()
        );
    }

    #[test]
    fn server_pixel_format_encodes_rgb565_in_both_byte_orders() {
        let little = ServerPixelFormat {
            bits_per_pixel: 16,
            big_endian: false,
            red_max: 31,
            green_max: 63,
            blue_max: 31,
            red_shift: 11,
            green_shift: 5,
            blue_shift: 0,
        };
        let mut pixel = Vec::new();
        little.encode(0x00ff_0000, &mut pixel);
        assert_eq!(pixel, [0x00, 0xf8]);
        pixel.clear();
        little.encode(0x0000_ff00, &mut pixel);
        assert_eq!(pixel, [0xe0, 0x07]);
        pixel.clear();
        little.encode(0x0000_00ff, &mut pixel);
        assert_eq!(pixel, [0x1f, 0x00]);
        pixel.clear();
        little.encode(0x00ff_ffff, &mut pixel);
        assert_eq!(pixel, [0xff, 0xff]);

        let big = ServerPixelFormat {
            big_endian: true,
            ..little
        };
        pixel.clear();
        big.encode(0x00ff_0000, &mut pixel);
        assert_eq!(pixel, [0xf8, 0x00]);

        let mut invalid = [0, 0, 0, 16, 16, 0, 1, 0, 31, 0, 63, 0, 31, 5, 5, 0, 0, 0, 0];
        assert!(ServerPixelFormat::parse(&invalid).is_err());
        invalid[13] = 11;
        invalid[8] = 30;
        assert!(ServerPixelFormat::parse(&invalid).is_err());
    }

    #[test]
    fn server_pixel_format_encodes_8_and_32_bit_channel_layouts() {
        let rgb332_bytes = [0, 0, 0, 8, 8, 0, 1, 0, 7, 0, 7, 0, 3, 5, 2, 0, 0, 0, 0];
        let rgb332 = ServerPixelFormat::parse(&rgb332_bytes).unwrap();
        let mut pixel = Vec::new();
        rgb332.encode(0x00ff_0000, &mut pixel);
        assert_eq!(pixel, [0xe0]);
        pixel.clear();
        rgb332.encode(0x0000_ff00, &mut pixel);
        assert_eq!(pixel, [0x1c]);
        pixel.clear();
        rgb332.encode(0x0000_00ff, &mut pixel);
        assert_eq!(pixel, [0x03]);

        let mut bytes = [
            0, 0, 0, 32, 24, 1, 1, 0, 255, 0, 255, 0, 255, 0, 8, 16, 0, 0, 0,
        ];
        let big_endian = ServerPixelFormat::parse(&bytes).unwrap();
        pixel.clear();
        big_endian.encode(0x00ff_0000, &mut pixel);
        assert_eq!(pixel, [0x00, 0x00, 0x00, 0xff]);
        bytes[5] = 2;
        assert!(ServerPixelFormat::parse(&bytes).is_err());
    }

    #[test]
    fn server_requires_explicit_insecure_mode_and_serves_raw_framebuffer() {
        let framebuffer = Framebuffer::new(2, 1).unwrap();
        let denied = VncServer::bind("127.0.0.1:0", framebuffer, ServerConfig::default());
        assert!(
            matches!(denied, Err(ref error) if error.kind() == io::ErrorKind::PermissionDenied)
        );

        let mut framebuffer = Framebuffer::new(2, 1).unwrap();
        framebuffer
            .apply_raw(0, 0, 2, 1, &[0, 0, 255, 0, 0, 255, 0, 0])
            .unwrap();
        let config = ServerConfig {
            password: Some("test-pass".into()),
            ..ServerConfig::default()
        };
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (tx, events_rx) = std::sync::mpsc::sync_channel(1024);
        let shared = Arc::new(Mutex::new(ServerFramebuffer::new(framebuffer)));
        let session = session_shared(&shared);
        let sessions = Arc::new(Mutex::new(ServerSessions::default()));
        let server_sessions = Arc::clone(&sessions);
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            server_sessions
                .lock()
                .unwrap()
                .register(44, ListenerId::TEST, stream.try_clone().unwrap())
                .unwrap();
            let mut stream = NativeStream::from(stream);
            let result = serve_client(
                &mut stream,
                &session,
                &tx,
                &config,
                &server_sessions,
                44,
                Instant::now() + SERVER_HANDSHAKE_TIMEOUT,
            );
            let _ = tx.send(ClientEvent::ClientDisconnected { client_id: 44 });
            result
        });

        let mut client = TcpStream::connect(address).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut banner = [0; 12];
        client.read_exact(&mut banner).unwrap();
        assert_eq!(&banner, b"RFB 003.008\n");
        client.write_all(b"RFB 003.008\n").unwrap();
        let mut security = [0; 2];
        client.read_exact(&mut security).unwrap();
        assert_eq!(security, [1, 2]);
        client.write_all(&[2]).unwrap();
        let mut challenge = [0; 16];
        client.read_exact(&mut challenge).unwrap();
        client
            .write_all(&vnc_response(&challenge, "test-pass"))
            .unwrap();
        let mut result = [0; 4];
        client.read_exact(&mut result).unwrap();
        assert_eq!(result, [0; 4]);
        client.write_all(&[1]).unwrap();
        let mut init = [0; 24];
        client.read_exact(&mut init).unwrap();
        assert_eq!(&init[..4], &[0, 2, 0, 1]);
        let name_len = u32::from_be_bytes(init[20..24].try_into().unwrap()) as usize;
        let mut name = vec![0; name_len];
        client.read_exact(&mut name).unwrap();
        // Select little-endian RGB565, then Raw encoding.
        client
            .write_all(&[
                0, 0, 0, 0, 16, 16, 0, 1, 0, 31, 0, 63, 0, 31, 11, 5, 0, 0, 0, 0,
            ])
            .unwrap();
        client.write_all(&[2, 0, 0, 1, 0, 0, 0, 0]).unwrap();
        client.write_all(&[3, 0, 0, 0, 0, 0, 0, 2, 0, 1]).unwrap();
        let mut update = [0; 16];
        client.read_exact(&mut update).unwrap();
        assert_eq!(&update[..4], &[0, 0, 0, 1]);
        assert_eq!(&update[4..16], &[0, 0, 0, 0, 0, 2, 0, 1, 0, 0, 0, 0]);
        let mut pixels = [0; 4];
        client.read_exact(&mut pixels).unwrap();
        assert_eq!(pixels, [0x00, 0xf8, 0xe0, 0x07]);
        client.write_all(&[3, 1, 0, 0, 0, 0, 0, 2, 0, 1]).unwrap();
        let mut unchanged_update = [0; 4];
        client.read_exact(&mut unchanged_update).unwrap();
        assert_eq!(unchanged_update, [0, 0, 0, 0]);
        let mut changed_framebuffer = Framebuffer::new(2, 1).unwrap();
        changed_framebuffer
            .apply_raw(0, 0, 2, 1, &[0, 0, 255, 0, 255, 0, 0, 0])
            .unwrap();
        update_server_framebuffer(&shared, &Geometry::default(), &changed_framebuffer).unwrap();
        client.write_all(&[3, 1, 0, 0, 0, 0, 0, 2, 0, 1]).unwrap();
        let mut changed_update = [0; 4];
        client.read_exact(&mut changed_update).unwrap();
        assert_eq!(changed_update, [0, 0, 0, 1]);
        let mut changed_rect = [0; 12];
        client.read_exact(&mut changed_rect).unwrap();
        assert_eq!(&changed_rect[..8], &[0, 0, 0, 0, 0, 2, 0, 1]);
        assert_eq!(&changed_rect[8..], &[0, 0, 0, 0]);
        let mut changed_pixels = [0; 4];
        client.read_exact(&mut changed_pixels).unwrap();
        assert_eq!(changed_pixels, [0x00, 0xf8, 0x1f, 0x00]);
        client.write_all(&[4, 1, 0, 0, 0, 0, 0, b'x']).unwrap();
        assert_eq!(
            events_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            ClientEvent::Key {
                client_id: 44,
                keysym: 120,
                down: true
            }
        );
        client.write_all(&[5, 1, 0, 1, 0, 0]).unwrap();
        assert_eq!(
            events_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            ClientEvent::Pointer {
                client_id: 44,
                buttons: 1,
                x: 1,
                y: 0
            }
        );
        client
            .write_all(&[6, 0, 0, 0, 0, 0, 0, 3, b'h', 0xe9, b'!'])
            .unwrap();
        assert_eq!(
            events_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            ClientEvent::ClipboardText {
                client_id: 44,
                text: "h\u{e9}!".into()
            }
        );
        drop(client);
        assert_eq!(
            events_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            ClientEvent::ClientDisconnected { client_id: 44 }
        );
        assert!(server.join().unwrap().is_err());
    }

    #[test]
    fn server_can_stop_accepting_cleanly() {
        let config = ServerConfig {
            allow_insecure: true,
            ..ServerConfig::default()
        };
        let server = Arc::new(
            VncServer::bind("127.0.0.1:0", Framebuffer::new(1, 1).unwrap(), config).unwrap(),
        );
        let runner = Arc::clone(&server);
        let thread = std::thread::spawn(move || runner.run());
        std::thread::sleep(Duration::from_millis(20));
        server.stop();
        thread.join().unwrap().unwrap();
    }

    #[test]
    fn topvnc_client_interoperates_with_embedded_server() {
        let mut initial = Framebuffer::new(2, 1).unwrap();
        initial
            .apply_raw(0, 0, 2, 1, &[0, 0, 255, 0, 0, 255, 0, 0])
            .unwrap();
        let config = ServerConfig {
            allow_insecure: true,
            ..ServerConfig::default()
        };
        let server = Arc::new(VncServer::bind("127.0.0.1:0", initial, config).unwrap());
        let address = server.local_addr().unwrap().to_string();
        let runner = Arc::clone(&server);
        let server_thread = std::thread::spawn(move || runner.run());

        let mut session = Session::connect(&address, true, || unreachable!()).unwrap();
        let writer = session.writer();
        let mut received = Framebuffer::new(2, 1).unwrap();
        let mut scratch = Vec::new();
        writer.request_update(false, 2, 1).unwrap();
        read_until_pixels(&mut session, &mut scratch, &mut received, false);
        assert_eq!(received.pixels(), &[0xff0000, 0x00ff00]);

        let mut changed = Framebuffer::new(2, 1).unwrap();
        changed
            .apply_raw(0, 0, 2, 1, &[0, 0, 255, 0, 255, 0, 0, 0])
            .unwrap();
        server.update_framebuffer(&changed).unwrap();
        writer.request_update(true, 2, 1).unwrap();
        read_until_pixels(&mut session, &mut scratch, &mut received, false);
        assert_eq!(received.pixels(), &[0xff0000, 0x0000ff]);

        writer.key(0x61, true).unwrap();
        assert_eq!(
            server.recv_event_timeout(Duration::from_secs(1)).unwrap(),
            ClientEvent::Key {
                client_id: 1,
                keysym: 0x61,
                down: true,
            }
        );
        writer.pointer(1, 1, 0).unwrap();
        assert_eq!(
            server.recv_event_timeout(Duration::from_secs(1)).unwrap(),
            ClientEvent::Pointer {
                client_id: 1,
                buttons: 1,
                x: 1,
                y: 0,
            }
        );

        let mut session_two = Session::connect(&address, true, || unreachable!()).unwrap();
        let writer_two = session_two.writer();
        let mut received_two = Framebuffer::new(2, 1).unwrap();
        writer_two.request_update(false, 2, 1).unwrap();
        session_two
            .read_update(&mut received_two, &mut Vec::new())
            .unwrap();
        writer_two.key(0x62, true).unwrap();
        assert_eq!(
            server.recv_event_timeout(Duration::from_secs(1)).unwrap(),
            ClientEvent::Key {
                client_id: 2,
                keysym: 0x62,
                down: true,
            }
        );

        drop(writer);
        drop(session);
        assert_eq!(
            server.recv_event_timeout(Duration::from_secs(1)).unwrap(),
            ClientEvent::ClientDisconnected { client_id: 1 }
        );
        writer_two.key(0x62, false).unwrap();
        assert_eq!(
            server.recv_event_timeout(Duration::from_secs(1)).unwrap(),
            ClientEvent::Key {
                client_id: 2,
                keysym: 0x62,
                down: false,
            }
        );
        drop(writer_two);
        drop(session_two);
        assert_eq!(
            server.recv_event_timeout(Duration::from_secs(1)).unwrap(),
            ClientEvent::ClientDisconnected { client_id: 2 }
        );
        server.stop();
        server_thread.join().unwrap().unwrap();
    }

    /// Smooth many-color content on the left, two-color stripes on the
    /// right, with edge tiles narrower and shorter than 64 pixels.
    fn mixed_content(width: u16, height: u16) -> Framebuffer {
        let mut framebuffer = Framebuffer::new(width, height).unwrap();
        let columns = usize::from(width);
        for (index, pixel) in framebuffer.pixels_mut().iter_mut().enumerate() {
            let (x, y) = ((index % columns) as u32, (index / columns) as u32);
            *pixel = if x < 150 {
                (x * 255 / 150) << 16 | (y * 255 / u32::from(height)) << 8 | ((x + y) / 2)
            } else if (y / 3) % 2 == 0 {
                0xffffff
            } else {
                0x202020
            };
        }
        framebuffer
    }

    #[test]
    fn parallel_jpeg_rectangles_apply_in_wire_order() {
        let (width, height) = (128u16, 64u16);
        let mut source = mixed_content(width, height);
        // Noise, so the encoder picks JPEG rather than a palette.
        let mut seed = 5u32;
        for pixel in source.pixels_mut() {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            *pixel = seed & 0x00ff_ffff;
        }
        let settings = TightSettings {
            quality: Some(9),
            compression: 1,
        };
        let mut jpeg = Vec::new();
        tight::encode_rect(
            source.pixels(),
            usize::from(width),
            usize::from(height),
            settings,
            &mut jpeg,
        )
        .unwrap();
        assert_eq!(jpeg[0] >> 4, 0x09, "the rectangle is JPEG");
        let rect = |message: &mut Vec<u8>, x: u16, y: u16, w: u16, h: u16| {
            for value in [x, y, w, h] {
                message.extend_from_slice(&value.to_be_bytes());
            }
            message.extend_from_slice(&tight::TIGHT_ENCODING.to_be_bytes());
        };
        // A JPEG rectangle, a fill over part of it, then a second JPEG.
        let mut message = vec![0, 0, 0, 3];
        rect(&mut message, 0, 0, width, height);
        message.extend_from_slice(&jpeg);
        rect(&mut message, 8, 8, 4, 4);
        message.extend_from_slice(&[0x80, 0x12, 0x34, 0x56]);
        rect(&mut message, 0, height, width, height);
        message.extend_from_slice(&jpeg);
        let mut decoder = UpdateDecoder::new();
        let mut framebuffer = Framebuffer::new(width, height * 2).unwrap();
        let mut order = Vec::new();
        read_update_with_encoding(
            &mut Cursor::new(&message),
            width,
            height * 2,
            &mut Vec::new(),
            Encoding::Tight { quality: 9 },
            &mut decoder,
            |x, y, w, h, bytes| {
                order.push(y);
                framebuffer.apply_raw(x, y, w, h, bytes)
            },
        )
        .unwrap();
        assert_eq!(order, [0, 8, height]);
        let pixels = framebuffer.pixels();
        let stride = usize::from(width);
        assert_eq!(pixels[9 * stride + 9], 0x123456);
        // The JPEG content arrived around the fill and in the second band.
        let close = |a: u32, b: u32| {
            [0, 8, 16]
                .iter()
                .all(|shift| ((a >> shift & 0xff) as i32 - (b >> shift & 0xff) as i32).abs() <= 24)
        };
        assert!(close(pixels[0], source.pixels()[0]));
        assert!(close(
            pixels[usize::from(height) * stride + 5],
            source.pixels()[5]
        ));

        // Data that is not JPEG, and JPEG of the wrong size, fail the update
        // after earlier rectangles were applied in order.
        let mut broken = jpeg.clone();
        let start = broken
            .windows(2)
            .position(|marker| marker == [0xff, 0xd8])
            .unwrap();
        broken[start + 1] = 0;
        let mut corrupt = vec![0, 0, 0, 2];
        rect(&mut corrupt, 8, 8, 4, 4);
        corrupt.extend_from_slice(&[0x80, 1, 2, 3]);
        rect(&mut corrupt, 0, 0, width, height);
        corrupt.extend_from_slice(&broken);
        let mut applied = 0;
        assert!(
            read_update_with_encoding(
                &mut Cursor::new(&corrupt),
                width,
                height * 2,
                &mut Vec::new(),
                Encoding::Tight { quality: 9 },
                &mut decoder,
                |_, _, _, _, _| {
                    applied += 1;
                    Ok(())
                },
            )
            .is_err()
        );
        assert_eq!(applied, 1);
        let mut wrong_size = vec![0, 0, 0, 1];
        rect(&mut wrong_size, 0, 0, width / 2, height);
        wrong_size.extend_from_slice(&jpeg);
        assert!(
            read_update_with_encoding(
                &mut Cursor::new(&wrong_size),
                width,
                height * 2,
                &mut Vec::new(),
                Encoding::Tight { quality: 9 },
                &mut decoder,
                |_, _, _, _, _| Ok(()),
            )
            .is_err()
        );
    }

    #[test]
    fn tight_without_a_quality_level_is_lossless() {
        let source = mixed_content(300, 140);
        let (server, address) = start_insecure_server(source.clone());
        let (mut client, width, height) = raw_client(address, &[tight::TIGHT_ENCODING]);
        request(&mut client, false, width, height);
        let mut received = Framebuffer::new(width, height).unwrap();
        read_update_with_encoding(
            &mut client,
            width,
            height,
            &mut Vec::new(),
            Encoding::Tight { quality: 0 },
            &mut UpdateDecoder::new(),
            |x, y, width, height, bytes| received.apply_raw(x, y, width, height, bytes),
        )
        .unwrap();
        assert_eq!(received.pixels(), source.pixels());
        server.stop();
    }

    #[test]
    fn tight_session_receives_jpeg_and_pipelined_incremental_updates() {
        let source = mixed_content(300, 140);
        let (server, address) = start_insecure_server(source.clone());
        let mut session = Session::connect_with_encoding(
            &address.to_string(),
            true,
            Encoding::Tight { quality: 9 },
            || unreachable!(),
        )
        .unwrap();
        let writer = session.writer();
        let mut received = Framebuffer::new(300, 140).unwrap();
        let mut scratch = Vec::new();
        writer.request_update(false, 300, 140).unwrap();
        read_until_pixels(&mut session, &mut scratch, &mut received, true);
        for (expected, actual) in source.pixels().iter().zip(received.pixels()) {
            for shift in [0, 8, 16] {
                let difference =
                    ((expected >> shift & 0xff) as i32 - (actual >> shift & 0xff) as i32).abs();
                assert!(difference <= 16, "{expected:06x} received as {actual:06x}");
            }
        }

        // The next request was sent when the first update started arriving,
        // so the change arrives without another explicit request.
        let mut changed = source.clone();
        changed.pixels_mut()[299] = 0x00ff00;
        server.update_framebuffer(&changed).unwrap();
        // TopVNC's server offers continuous updates and the session takes them.
        assert!(session.stats().snapshot().continuous_updates);
        let deadline = Instant::now() + Duration::from_secs(2);
        while received.pixels()[299] != 0x00ff00 {
            assert!(Instant::now() < deadline, "the change never arrived");
            session
                .read_update_pipelined(&mut scratch, |x, y, width, height, bytes| {
                    received.apply_raw(x, y, width, height, bytes)
                })
                .unwrap();
        }
        server.stop();
    }

    #[test]
    fn tight_clients_with_other_pixel_formats_receive_raw() {
        let (server, address) = start_insecure_server(mixed_content(70, 10));
        let (mut client, width, height) =
            raw_client(address, &[tight::TIGHT_ENCODING, tight::QUALITY_LEVEL_0]);
        // 16-bit RGB565, little-endian.
        client
            .write_all(&[
                0, 0, 0, 0, 16, 16, 0, 1, 0, 31, 0, 63, 0, 31, 11, 5, 0, 0, 0, 0,
            ])
            .unwrap();
        request(&mut client, false, width, height);
        let mut header = [0; 16];
        client.read_exact(&mut header).unwrap();
        assert_eq!(i32::from_be_bytes(header[12..16].try_into().unwrap()), 0);
        server.stop();
    }

    #[test]
    fn client_encodings_follow_the_preference_order() {
        let parse = |encodings: &[i32]| ClientEncodings::parse(encodings.iter().copied());
        assert_eq!(parse(&[0, 7, -30]).tight, None);
        assert_eq!(
            parse(&[7, 0, -30, -250, -29]).tight,
            Some(TightSettings {
                quality: Some(2),
                compression: 6,
            })
        );
        assert_eq!(parse(&[7]).tight, Some(TightSettings::default()));
        let with_size = parse(&[DESKTOP_SIZE_ENCODING, 7]);
        assert!(with_size.desktop_size);
        assert!(with_size.tight.is_some());
        assert_eq!(parse(&[6, 1, -33, -246]), ClientEncodings::default());
    }

    #[test]
    fn tight_rectangles_merge_tiles_and_respect_size_limits() {
        let tile = |x: u16, y: u16, width: u16, height: u16| ServerRect {
            x,
            y,
            width,
            height,
            tile_index: None,
            revision: 0,
        };
        // A 3x2 block of tiles plus a separate tile below it.
        let mut rects = Vec::new();
        for row in 0..2 {
            for column in 0..3 {
                rects.push(tile(column * 64, row * 64, 64, 64));
            }
        }
        rects.push(tile(64, 128, 64, 20));
        assert_eq!(
            tight_rects(&rects, tight::MAX_RECT_HEIGHT),
            vec![(0, 0, 192, 128), (64, 128, 64, 20)]
        );
        // One-tile bands keep the block apart row by row.
        assert_eq!(
            tight_rects(&rects, 64),
            vec![(0, 0, 192, 64), (0, 64, 192, 64), (64, 128, 64, 20)]
        );

        // A full 2560x320 area: 2048-pixel-wide and 256-pixel-tall pieces.
        let rects = (0..5)
            .flat_map(|row| (0..40).map(move |column| tile(column * 64, row * 64, 64, 64)))
            .collect::<Vec<_>>();
        assert_eq!(
            tight_rects(&rects, tight::MAX_RECT_HEIGHT),
            vec![
                (0, 0, 2048, 256),
                (2048, 0, 512, 256),
                (0, 256, 2048, 64),
                (2048, 256, 512, 64),
            ]
        );
        // A non-incremental request is a single rectangle; it is split too.
        assert_eq!(
            tight_rects(&[tile(0, 0, 100, 300)], 128),
            vec![(0, 0, 100, 128), (0, 128, 100, 128), (0, 256, 100, 44)]
        );
        assert_eq!(
            tight_rects(&[tile(0, 0, 2100, 300)], tight::MAX_RECT_HEIGHT),
            vec![
                (0, 0, 2048, 256),
                (2048, 0, 52, 256),
                (0, 256, 2048, 44),
                (2048, 256, 52, 44),
            ]
        );
    }

    /// Codec timing for a 1920x1080 frame of smooth, grainy content:
    /// `cargo test --release --lib tight_codec_timing -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn tight_codec_timing() {
        let sizes = std::env::var("TOPVNC_TIMING_SIZES").unwrap_or_else(|_| "1920x1080".into());
        for size in sizes.split(',') {
            let (width, height) = size.split_once('x').unwrap();
            tight_codec_timing_at(width.parse().unwrap(), height.parse().unwrap());
        }
    }

    fn tight_codec_timing_at(width: usize, height: usize) {
        println!("{width}x{height}:");
        let mut seed = 1u32;
        let pixels: Vec<u32> = (0..width * height)
            .map(|index| {
                let (x, y) = ((index % width) as f32, (index / width) as f32);
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                let grain = (seed % 13) as f32 - 6.0;
                let wave = 40.0 * ((x * 0.03).sin() * (y * 0.02).cos());
                let channel = |base: f32| (base + wave + grain).clamp(0.0, 255.0) as u32;
                channel(120.0) << 16 | channel(90.0 + y * 0.1) << 8 | channel(60.0 + x * 0.05)
            })
            .collect();
        let tiles = (0..height.div_ceil(64))
            .flat_map(|row| {
                (0..width.div_ceil(64)).map(move |column| ServerRect {
                    x: (column * 64) as u16,
                    y: (row * 64) as u16,
                    width: 64.min(width - column * 64) as u16,
                    height: 64.min(height - row * 64) as u16,
                    tile_index: None,
                    revision: 0,
                })
            })
            .collect::<Vec<_>>();
        let workers = encoder_threads();
        let pool = EncodePool::new(workers, None).unwrap();
        // 0.2's bands, then bands sized for this machine's threads.
        for rows in [tight::MAX_RECT_HEIGHT, band_rows(height, workers)] {
            let rects = tight_rects(&tiles, rows);
            let snapshots = rects
                .iter()
                .map(|&(x, y, w, h)| {
                    let mut copy = Vec::with_capacity(w * h);
                    for row in y..y + h {
                        copy.extend_from_slice(&pixels[row * width + x..row * width + x + w]);
                    }
                    (copy, w, h)
                })
                .collect::<Vec<_>>();
            for quality in [3, 6, 9] {
                let settings = TightSettings {
                    quality: Some(quality),
                    compression: 1,
                };
                // Warm the threads and allocator, then time the second run.
                let mut bodies = Vec::new();
                let mut first = Duration::ZERO;
                for _ in 0..2 {
                    bodies.clear();
                    let started = Instant::now();
                    pool.encode(snapshots.clone(), settings, |index, body| {
                        if index == 0 {
                            first = started.elapsed();
                        }
                        bodies.push(body.to_vec());
                        Ok(())
                    })
                    .unwrap();
                }
                let started = Instant::now();
                pool.encode(snapshots.clone(), settings, |_, _| Ok(()))
                    .unwrap();
                let encoded = started.elapsed();
                let sequential = Instant::now();
                for (pixels, w, h) in &snapshots {
                    tight::encode_rect(pixels, *w, *h, settings, &mut Vec::new()).unwrap();
                }
                let sequential = sequential.elapsed();
                let mut decoder = topvnc_rfb::tight::TightDecoder::new();
                let mut output = Vec::new();
                let started = Instant::now();
                for (body, &(_, _, w, h)) in bodies.iter().zip(&rects) {
                    decoder.decode_all(body, w, h, &mut output).unwrap();
                }
                let decoded = started.elapsed();
                // The same bands as one update, decoded the way a session
                // does, with JPEG on the decoder threads.
                let mut update = vec![0, 0];
                update.extend_from_slice(&(rects.len() as u16).to_be_bytes());
                for (body, &(x, y, w, h)) in bodies.iter().zip(&rects) {
                    for value in [x, y, w, h] {
                        update.extend_from_slice(&(value as u16).to_be_bytes());
                    }
                    update.extend_from_slice(&tight::TIGHT_ENCODING.to_be_bytes());
                    update.extend_from_slice(body);
                }
                let mut update_decoder = UpdateDecoder::new();
                let mut framebuffer = Framebuffer::new(width as u16, height as u16).unwrap();
                let mut pooled = Duration::ZERO;
                // The first run starts the threads.
                for _ in 0..2 {
                    let started = Instant::now();
                    read_update_with_encoding(
                        &mut Cursor::new(&update),
                        width as u16,
                        height as u16,
                        &mut Vec::new(),
                        Encoding::Tight { quality },
                        &mut update_decoder,
                        |x, y, w, h, bytes| framebuffer.apply_raw(x, y, w, h, bytes),
                    )
                    .unwrap();
                    pooled = started.elapsed();
                }
                let bytes: usize = bodies.iter().map(Vec::len).sum();
                println!(
                    "{rows}-row bands, quality {quality}: {} rects, {:.0} KB, encode {:.1} ms on {workers} threads (first band {:.1} ms) / {:.1} ms one thread, decode {:.1} ms one thread / {:.1} ms with decoder threads, including framebuffer writes",
                    rects.len(),
                    bytes as f64 / 1000.0,
                    encoded.as_secs_f64() * 1000.0,
                    first.as_secs_f64() * 1000.0,
                    sequential.as_secs_f64() * 1000.0,
                    decoded.as_secs_f64() * 1000.0,
                    pooled.as_secs_f64() * 1000.0
                );
            }
        }
    }

    #[test]
    fn bands_follow_the_encoder_thread_count() {
        assert_eq!(band_rows(1080, 16), 64);
        assert_eq!(band_rows(1080, 8), 128);
        assert_eq!(band_rows(1080, 4), 256);
        assert_eq!(band_rows(1080, 1), tight::MAX_RECT_HEIGHT);
        assert_eq!(band_rows(40, 16), 64);
        assert_eq!(band_rows(0, 0), 64);
    }

    #[test]
    fn encoder_pool_returns_bands_in_order() {
        let pool = EncodePool::new(4, None).unwrap();
        let settings = TightSettings::default();
        // Bands of different sizes finish out of order.
        let snapshots = (0..12)
            .map(|index| {
                let side = if index % 3 == 0 { 96 } else { 8 };
                (
                    (0..side * side).map(|pixel| pixel * 7 + index).collect(),
                    side as usize,
                    side as usize,
                )
            })
            .collect::<Vec<Snapshot>>();
        let mut order = Vec::new();
        pool.encode(snapshots.clone(), settings, |index, body| {
            let (pixels, width, height) = &snapshots[index];
            let mut expected = Vec::new();
            tight::encode_rect(pixels, *width, *height, settings, &mut expected).unwrap();
            assert_eq!(body, expected);
            order.push(index);
            Ok(())
        })
        .unwrap();
        assert_eq!(order, (0..12).collect::<Vec<_>>());
        // An error from the writer ends the update; the pool stays usable.
        let failed = pool.encode(snapshots.clone(), settings, |_, _| {
            Err(io::Error::other("link closed"))
        });
        assert!(failed.is_err());
        let mut count = 0;
        pool.encode(snapshots, settings, |_, _| {
            count += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(count, 12);
    }

    /// Read one server message: (type, body). Updates return their raw
    /// rectangles' headers; fences return flags and payload.
    enum ServerMessage {
        Update(Vec<(u16, u16, u16, u16)>),
        Fence(u32, Vec<u8>),
        EndOfContinuousUpdates,
    }

    fn read_server_message(client: &mut TcpStream) -> ServerMessage {
        let mut kind = [0];
        client.read_exact(&mut kind).unwrap();
        match kind[0] {
            0 => {
                let mut header = [0; 3];
                client.read_exact(&mut header).unwrap();
                let count = u16::from_be_bytes([header[1], header[2]]);
                let rects = (0..count)
                    .map(|_| {
                        let mut rect = [0; 12];
                        client.read_exact(&mut rect).unwrap();
                        let field =
                            |index: usize| u16::from_be_bytes([rect[index], rect[index + 1]]);
                        assert_eq!(i32::from_be_bytes(rect[8..12].try_into().unwrap()), 0);
                        let mut pixels = vec![0; usize::from(field(4)) * usize::from(field(6)) * 4];
                        client.read_exact(&mut pixels).unwrap();
                        (field(0), field(2), field(4), field(6))
                    })
                    .collect();
                ServerMessage::Update(rects)
            }
            FENCE_MESSAGE => {
                let (flags, payload) = read_fence(client).unwrap();
                ServerMessage::Fence(flags, payload)
            }
            CONTINUOUS_UPDATES_MESSAGE => ServerMessage::EndOfContinuousUpdates,
            other => panic!("unexpected server message {other}"),
        }
    }

    /// Skip probe fences, answering them, and return the next other message.
    fn next_message(client: &mut TcpStream) -> ServerMessage {
        loop {
            match read_server_message(client) {
                ServerMessage::Fence(flags, payload) if payload == FLOW_PROBE => {
                    assert_ne!(flags & FENCE_REQUEST, 0);
                    client
                        .write_all(&fence_message(flags & FENCE_SUPPORTED_FLAGS, &payload))
                        .unwrap();
                }
                message => return message,
            }
        }
    }

    #[test]
    fn continuous_updates_push_changes_and_wait_for_fences() {
        let (server, address) = start_insecure_server(Framebuffer::new(64, 64).unwrap());
        let (mut client, width, height) =
            raw_client(address, &[0, FENCE_ENCODING, CONTINUOUS_UPDATES_ENCODING]);
        // Advertising both pseudo-encodings is answered with
        // EndOfContinuousUpdates, which offers them.
        assert!(matches!(
            read_server_message(&mut client),
            ServerMessage::EndOfContinuousUpdates
        ));
        let mut enable = [CONTINUOUS_UPDATES_MESSAGE, 1, 0, 0, 0, 0, 0, 0, 0, 0];
        enable[6..8].copy_from_slice(&width.to_be_bytes());
        enable[8..10].copy_from_slice(&height.to_be_bytes());
        client.write_all(&enable).unwrap();

        // A change is pushed without a request and followed by a fence.
        let mut frame = Framebuffer::new(64, 64).unwrap();
        frame.pixels_mut()[0] = 0xff0000;
        server.update_framebuffer(&frame).unwrap();
        let ServerMessage::Update(rects) = next_message(&mut client) else {
            panic!("expected a pushed update");
        };
        assert_eq!(rects, vec![(0, 0, 64, 64)]);
        let ServerMessage::Fence(flags, sequence) = next_message(&mut client) else {
            panic!("expected a fence after the update");
        };
        assert_eq!(flags, FENCE_REQUEST | FENCE_BLOCK_BEFORE);
        assert_eq!(sequence.len(), 4);

        // Without a throughput estimate, the next change waits for the
        // fence to be answered.
        frame.pixels_mut()[0] = 0x00ff00;
        server.update_framebuffer(&frame).unwrap();
        client
            .set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        let mut byte = [0];
        assert!(client.peek(&mut byte).is_err());
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        client
            .write_all(&fence_message(FENCE_BLOCK_BEFORE, &sequence))
            .unwrap();
        assert!(matches!(
            next_message(&mut client),
            ServerMessage::Update(_)
        ));

        // Disabling continuous updates is confirmed.
        enable[1] = 0;
        client.write_all(&enable).unwrap();
        loop {
            match next_message(&mut client) {
                ServerMessage::EndOfContinuousUpdates => break,
                ServerMessage::Fence(..) => {}
                ServerMessage::Update(_) => panic!("no update without a request"),
            }
        }
        server.stop();
    }

    #[test]
    fn server_answers_client_fences_and_rejects_unoffered_continuous_updates() {
        let (server, address) = start_insecure_server(Framebuffer::new(8, 8).unwrap());
        let (mut client, _, _) = raw_client(address, &[0, FENCE_ENCODING]);
        client
            .write_all(&fence_message(
                FENCE_REQUEST | FENCE_BLOCK_AFTER | (1 << 3),
                b"hi",
            ))
            .unwrap();
        let ServerMessage::Fence(flags, payload) = read_server_message(&mut client) else {
            panic!("expected a fence response");
        };
        // Unknown flags and the request flag are cleared.
        assert_eq!(flags, FENCE_BLOCK_AFTER);
        assert_eq!(payload, b"hi");
        // Continuous updates were not offered (no -313), so enabling them
        // ends the session.
        client
            .write_all(&[CONTINUOUS_UPDATES_MESSAGE, 1, 0, 0, 0, 0, 0, 8, 0, 8])
            .unwrap();
        assert_eq!(client.read(&mut [0; 16]).unwrap_or(0), 0);
        server.stop();
    }

    #[test]
    fn flow_control_paces_updates_from_measured_throughput() {
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let mut flow = FlowControl::default();
        assert!(flow.probe_due(at(0)));
        assert_eq!(flow.probing(at(0)), FLOW_PROBE);
        assert!(!flow.probe_due(at(1)));
        // A 10 ms round trip on an idle link.
        flow.acknowledged(&FLOW_PROBE, at(10));
        assert_eq!(flow.base_delay, Some(Duration::from_millis(10)));
        assert_eq!(flow.window(), SendWindow::Open);

        // 1 MB acknowledged 30 ms after it was sent: 20 ms beyond the round
        // trip, so 50 MB/s.
        let first = flow.sent(1_000_000, at(100));
        assert_eq!(flow.window(), SendWindow::Closed);
        flow.acknowledged(&first, at(130));
        assert_eq!(flow.throughput(), Some(50_000_000.0));

        // With one update in flight, the next may go once the link has
        // probably sent it: 1 MB at 95% of 50 MB/s is about 21 ms.
        flow.sent(1_000_000, at(200));
        let SendWindow::OpensAt(opens) = flow.window() else {
            panic!("expected a timed window");
        };
        let wait = opens - at(200);
        assert!(wait > Duration::from_millis(20) && wait < Duration::from_millis(22));
        // A second update queues behind the first on the link.
        flow.sent(1_000_000, opens);
        flow.sent(1_000_000, opens);
        assert_eq!(flow.window(), SendWindow::Closed);

        // Unknown and malformed acknowledgements are ignored.
        flow.acknowledged(&[1, 2, 3], at(400));
        flow.acknowledged(&99u32.to_be_bytes(), at(400));
        assert_eq!(flow.in_flight.len(), 3);
        // Acknowledging the last one clears everything before it.
        let last = flow.in_flight.back().unwrap().0.to_be_bytes();
        flow.acknowledged(&last, at(400));
        assert!(flow.in_flight.is_empty());
        assert_eq!(flow.window(), SendWindow::Open);
        // Probes repeat only on an idle link, once a second.
        assert!(!flow.probe_due(at(900)));
        assert!(flow.probe_due(at(1000)));
    }

    #[test]
    fn server_reports_rfb_38_authentication_failure_reason() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let framebuffer = Arc::new(Mutex::new(ServerFramebuffer::new(
            Framebuffer::new(1, 1).unwrap(),
        )));
        let (events, _receiver) = std::sync::mpsc::sync_channel(8);
        let sessions = Arc::new(Mutex::new(ServerSessions::default()));
        let config = ServerConfig {
            password: Some("secret".into()),
            ..ServerConfig::default()
        };
        let session = session_shared(&framebuffer);
        let server_thread = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
            let mut stream = NativeStream::from(stream);
            serve_client(
                &mut stream,
                &session,
                &events,
                &config,
                &sessions,
                7,
                Instant::now() + SERVER_HANDSHAKE_TIMEOUT,
            )
        });

        let mut client = TcpStream::connect(address).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let mut banner = [0; 12];
        client.read_exact(&mut banner).unwrap();
        client.write_all(b"RFB 003.008\n").unwrap();
        let mut security = [0; 2];
        client.read_exact(&mut security).unwrap();
        assert_eq!(security, [1, 2]);
        client.write_all(&[2]).unwrap();
        let mut challenge = [0; 16];
        client.read_exact(&mut challenge).unwrap();
        client
            .write_all(&vnc_response(&challenge, "incorrect"))
            .unwrap();
        let mut result = [0; 8];
        client.read_exact(&mut result).unwrap();
        assert_eq!(&result[..4], &1u32.to_be_bytes());
        let reason_len = u32::from_be_bytes(result[4..8].try_into().unwrap()) as usize;
        let mut reason = vec![0; reason_len];
        client.read_exact(&mut reason).unwrap();
        assert_eq!(reason, b"VNC authentication failed");
        assert_eq!(
            server_thread.join().unwrap().unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
    }

    struct PausedReader {
        input: Cursor<Vec<u8>>,
        pause_at: u64,
        paused: bool,
    }

    impl Read for PausedReader {
        fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            if !self.paused && self.input.position() == self.pause_at {
                self.paused = true;
                return Err(io::ErrorKind::WouldBlock.into());
            }
            let count = if self.paused {
                bytes.len()
            } else {
                bytes
                    .len()
                    .min((self.pause_at - self.input.position()) as usize)
            };
            self.input.read(&mut bytes[..count])
        }
    }

    fn raw_pixel(pixel: [u8; 4]) -> Vec<u8> {
        let mut message = vec![0, 0, 0, 1, 0, 0, 0, 0, 0, 1, 0, 1, 0, 0, 0, 0];
        message.extend_from_slice(&pixel);
        message
    }

    #[test]
    fn refresh_preserves_partial_headers_and_pixels() {
        let message = raw_pixel([0x33, 0x22, 0x11, 0]);
        for pause_at in 0..message.len() as u64 {
            let mut refreshes = 0;
            let mut reader = RefreshReader {
                reader: PausedReader {
                    input: Cursor::new(message.clone()),
                    pause_at,
                    paused: false,
                },
                refresh: || {
                    refreshes += 1;
                    Ok(())
                },
                requested: false,
            };
            let mut framebuffer = Framebuffer::new(1, 1).unwrap();
            read_update(&mut reader, &mut framebuffer, &mut Vec::new()).unwrap();
            assert_eq!(framebuffer.pixels(), &[0x112233], "pause at {pause_at}");
            assert_eq!(refreshes, 1);
        }
    }

    #[test]
    fn unresponsive_server_gets_one_refresh_then_an_error() {
        struct Silent;
        impl Read for Silent {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::ErrorKind::TimedOut.into())
            }
        }
        let mut refreshes = 0;
        let mut reader = RefreshReader {
            reader: Silent,
            refresh: || {
                refreshes += 1;
                Ok(())
            },
            requested: false,
        };
        let error = reader.read_exact(&mut [0]).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(error.to_string().contains("screen refresh timed out"));
        assert_eq!(refreshes, 1);
    }

    fn socket_pair() -> (TcpStream, TcpStream) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, _) = listener.accept().unwrap();
        server
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        server
            .set_write_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        (client, server)
    }

    #[test]
    fn silent_handshake_times_out() {
        let (client, _server) = socket_pair();
        let result =
            Session::from_stream(client, true, || unreachable!(), Duration::from_millis(50));
        let error = result.err().expect("silent server must time out");
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(error.to_string().contains("handshake timed out"));
    }

    #[test]
    fn stalled_incremental_update_recovers_over_tcp() {
        let (client, mut server) = socket_pair();
        let worker = std::thread::spawn(move || {
            server.write_all(mock_server().input.get_ref()).unwrap();
            let mut handshake = vec![0; 12 + 1 + 1 + 20 + set_encodings(&[0]).len()];
            server.read_exact(&mut handshake).unwrap();
            let mut request = [0; 10];
            server.read_exact(&mut request).unwrap();
            assert_eq!(request, [3, 0, 0, 0, 0, 0, 0, 2, 0, 1]);
            server.write_all(&raw_pixel([1, 2, 3, 0])).unwrap();
            server.read_exact(&mut request).unwrap();
            assert_eq!(request[1], 1);
            // Simulate a screen transition that stops incremental responses.
            server.read_exact(&mut request).unwrap();
            assert_eq!(request, [3, 0, 0, 0, 0, 0, 0, 2, 0, 1]);
            server.write_all(&raw_pixel([4, 5, 6, 0])).unwrap();
            server.read_exact(&mut request).unwrap();
            assert_eq!(request[1], 1);
            server.write_all(&raw_pixel([7, 8, 9, 0])).unwrap();
        });
        let mut session =
            Session::from_stream(client, true, || unreachable!(), Duration::from_secs(2)).unwrap();
        session
            .reader
            .inner
            .set_read_timeout(Some(Duration::from_millis(50)))
            .unwrap();
        let mut frame = Framebuffer::new(2, 1).unwrap();
        let mut scratch = Vec::new();
        for (incremental, pixel) in [(false, 0x030201), (true, 0x060504), (true, 0x090807)] {
            session.writer().request_update(incremental, 2, 1).unwrap();
            session.read_update(&mut frame, &mut scratch).unwrap();
            assert_eq!(frame.pixels(), &[pixel, 0]);
        }
        worker.join().unwrap();
    }

    struct MockStream {
        input: Cursor<Vec<u8>>,
        output: Vec<u8>,
    }

    impl Read for MockStream {
        fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            self.input.read(bytes)
        }
    }

    impl Write for MockStream {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.output.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn mock_server() -> MockStream {
        let mut input = b"RFB 003.008\n".to_vec();
        input.extend_from_slice(&[1, 1]); // One security type: None.
        input.extend_from_slice(&[0; 4]); // SecurityResult: OK.
        let mut init = [0; 24];
        init[0..2].copy_from_slice(&2u16.to_be_bytes());
        init[2..4].copy_from_slice(&1u16.to_be_bytes());
        init[20..24].copy_from_slice(&4u32.to_be_bytes());
        input.extend_from_slice(&init);
        input.extend_from_slice(b"Test");
        MockStream {
            input: Cursor::new(input),
            output: Vec::new(),
        }
    }

    #[test]
    fn handshake_requires_explicit_none_security() {
        let mut server = mock_server();
        assert_eq!(
            negotiate(&mut server, false, || unreachable!())
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(server.output, b"RFB 003.008\n");
    }

    #[test]
    fn handshake_requests_raw_32_bit_framebuffer() {
        let mut server = mock_server();
        let info = negotiate(&mut server, true, || unreachable!()).unwrap();
        assert_eq!(
            (info.width, info.height, info.name.as_str()),
            (2, 1, "Test")
        );
        assert_eq!(&server.output[12..14], &[1, 1]); // Security type, ClientInit.
        assert_eq!(&server.output[14..18], &[0, 0, 0, 0]); // SetPixelFormat header.
        assert_eq!(&server.output[18..22], &[32, 24, 0, 1]);
        assert_eq!(&server.output[34..], &set_encodings(&[0]));
        assert_eq!(info.security, Security::None);
    }

    #[test]
    fn handshake_advertises_zlib_only_when_selected() {
        let mut server = mock_server();
        negotiate_with_encoding(&mut server, true, Encoding::Zlib, || unreachable!()).unwrap();
        assert_eq!(&server.output[34..], &set_encodings(&[6]));
    }

    /// SetEncodings for `encodings`, followed by the fence, continuous-update,
    /// and pointer pseudo-encodings every mode advertises.
    fn set_encodings(encodings: &[i32]) -> Vec<u8> {
        let all = [
            encodings,
            &[
                FENCE_ENCODING,
                CONTINUOUS_UPDATES_ENCODING,
                DESKTOP_SIZE_ENCODING,
                SERVE_SCALE_ENCODING,
                SERVE_DISPLAY_ENCODING,
                SERVE_WINDOW_ENCODING,
                WINDOW_PREVIEW_ENCODING,
                CAPTURE_STATUS_ENCODING,
                INPUT_STATUS_ENCODING,
                EXTENDED_CLIPBOARD_ENCODING,
                AUDIO_ENCODING,
                POINTER_MOTION_CHANGE_ENCODING,
                EXTENDED_MOUSE_BUTTONS_ENCODING,
            ],
        ]
        .concat();
        let mut message = vec![2, 0];
        message.extend_from_slice(&(all.len() as u16).to_be_bytes());
        for encoding in all {
            message.extend_from_slice(&encoding.to_be_bytes());
        }
        message
    }

    #[test]
    fn handshake_advertises_tight_with_zlib_and_raw_fallbacks() {
        let mut server = mock_server();
        negotiate_with_encoding(
            &mut server,
            true,
            Encoding::Tight { quality: 6 },
            || unreachable!(),
        )
        .unwrap();
        assert_eq!(&server.output[34..], &set_encodings(&[7, 6, 0, -26, -255]));
    }

    #[test]
    fn zlib_rectangles_share_a_stream_across_updates() {
        let mut compressor = Compress::new(ZlibLevel::default(), true);
        let mut decoder = UpdateDecoder::new();
        let mut scratch = Vec::new();
        let mut frame = Framebuffer::new(2, 1).unwrap();
        for pixel in [[1, 2, 3, 0], [4, 5, 6, 0]] {
            let mut compressed = [0; 128];
            let input_before = compressor.total_in();
            let output_before = compressor.total_out();
            compressor
                .compress(&pixel, &mut compressed, FlushCompress::Sync)
                .unwrap();
            assert_eq!(compressor.total_in() - input_before, 4);
            let length = (compressor.total_out() - output_before) as usize;
            let mut update = vec![0, 0, 0, 1, 0, 0, 0, 0, 0, 1, 0, 1];
            update.extend_from_slice(&6i32.to_be_bytes());
            update.extend_from_slice(&(length as u32).to_be_bytes());
            update.extend_from_slice(&compressed[..length]);
            read_update_with_encoding(
                &mut Cursor::new(update),
                2,
                1,
                &mut scratch,
                Encoding::Zlib,
                &mut decoder,
                |x, y, width, height, bytes| frame.apply_raw(x, y, width, height, bytes),
            )
            .unwrap();
            assert_eq!(
                frame.pixels()[0],
                (u32::from(pixel[2]) << 16) | (u32::from(pixel[1]) << 8) | u32::from(pixel[0])
            );
        }
    }

    #[test]
    fn raw_mode_rejects_unadvertised_zlib() {
        let update = [0, 0, 0, 1, 0, 0, 0, 0, 0, 1, 0, 1, 0, 0, 0, 6];
        let mut scratch = Vec::new();
        assert_eq!(
            read_update_with(
                &mut Cursor::new(update),
                2,
                1,
                &mut scratch,
                |_, _, _, _, _| Ok(())
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn zlib_rejects_oversized_and_corrupt_rectangles() {
        let mut header = vec![0, 0, 0, 1, 0, 0, 0, 0, 0, 1, 0, 1];
        header.extend_from_slice(&6i32.to_be_bytes());
        let mut oversized = header.clone();
        oversized.extend_from_slice(&65_541u32.to_be_bytes());
        let mut scratch = Vec::new();
        let mut decoder = UpdateDecoder::new();
        assert_eq!(
            read_update_with_encoding(
                &mut Cursor::new(oversized),
                2,
                1,
                &mut scratch,
                Encoding::Zlib,
                &mut decoder,
                |_, _, _, _, _| Ok(())
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::InvalidData
        );
        header.extend_from_slice(&4u32.to_be_bytes());
        header.extend_from_slice(&[1, 2, 3, 4]);
        assert_eq!(
            read_update_with_encoding(
                &mut Cursor::new(header),
                2,
                1,
                &mut scratch,
                Encoding::Zlib,
                &mut decoder,
                |_, _, _, _, _| Ok(())
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::InvalidData
        );
    }

    fn server_init(input: &mut Vec<u8>) {
        let mut init = [0; 24];
        init[0..2].copy_from_slice(&2u16.to_be_bytes());
        init[2..4].copy_from_slice(&1u16.to_be_bytes());
        input.extend_from_slice(&init);
    }

    #[test]
    fn rfb_33_none_omits_security_result() {
        let mut input = b"RFB 003.003\n".to_vec();
        input.extend_from_slice(&1u32.to_be_bytes());
        server_init(&mut input);
        let mut server = MockStream {
            input: Cursor::new(input),
            output: Vec::new(),
        };
        let info = negotiate(&mut server, true, || unreachable!()).unwrap();
        assert_eq!(info.security, Security::None);
        assert_eq!(&server.output[..12], b"RFB 003.003\n");
    }

    #[test]
    fn rfb_37_none_omits_security_result() {
        let mut input = b"RFB 003.007\n".to_vec();
        input.extend_from_slice(&[1, 1]);
        server_init(&mut input);
        let mut server = MockStream {
            input: Cursor::new(input),
            output: Vec::new(),
        };
        let info = negotiate(&mut server, true, || unreachable!()).unwrap();
        assert_eq!(info.security, Security::None);
        assert_eq!(&server.output[..12], b"RFB 003.007\n");
    }

    #[test]
    fn apple_banner_uses_standard_38_and_vnc_password() {
        let mut input = b"RFB 003.889\n".to_vec();
        input.extend_from_slice(&[5, 30, 33, 36, 2, 35]);
        input.extend(0u8..16); // Challenge.
        input.extend_from_slice(&0u32.to_be_bytes()); // SecurityResult.
        server_init(&mut input);
        let mut server = MockStream {
            input: Cursor::new(input),
            output: Vec::new(),
        };
        let info = negotiate(&mut server, false, || Ok("password".to_owned())).unwrap();
        assert_eq!(info.security, Security::VncPassword);
        assert_eq!(&server.output[..12], b"RFB 003.008\n");
        assert_eq!(server.output[12], 2);
        assert_eq!(
            server.output.len(),
            12 + 1 + 16 + 1 + 20 + set_encodings(&[0]).len()
        );
    }

    #[test]
    fn vnc_password_response_matches_independent_des_vector() {
        let challenge: [u8; 16] = core::array::from_fn(|index| index as u8);
        assert_eq!(
            vnc_response(&challenge, "password"),
            [
                0xb8, 0x66, 0x92, 0x41, 0x25, 0xc8, 0xee, 0xbb, 0x9d, 0xeb, 0xc1, 0xdb, 0x61, 0xc5,
                0x38, 0xe2,
            ]
        );
        let response = vnc_response(&challenge, "password");
        assert!(constant_time_equal(&response, &response));
        let mut incorrect = response;
        incorrect[15] ^= 1;
        assert!(!constant_time_equal(&response, &incorrect));
    }

    #[test]
    fn raw_rectangle_converts_and_preserves_other_pixels() {
        let mut fb = Framebuffer::new(2, 2).unwrap();
        fb.apply_raw(1, 0, 1, 1, &[3, 2, 1, 0]).unwrap();
        assert_eq!(fb.pixels(), &[0, 0x010203, 0, 0]);
    }

    #[test]
    fn rejects_out_of_bounds_rectangle() {
        let mut fb = Framebuffer::new(2, 2).unwrap();
        assert!(fb.apply_raw(2, 0, 1, 1, &[0; 4]).is_err());
    }

    #[test]
    fn update_request_parses_full_width_coordinates_and_validates_incremental_flag() {
        let request = parse_update_request([0, 4, 0, 0, 0, 1, 0, 1, 0]).unwrap();
        assert!(!request.incremental);
        assert_eq!(request.x, 1024);
        assert_eq!(request.width, 256);
        assert_eq!(request.height, 256);

        assert_eq!(
            parse_update_request([2, 0, 0, 0, 0, 1, 0, 1, 0])
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn client_message_reserved_padding_must_be_zero() {
        validate_zero_padding(&[0, 0, 0], "padding").unwrap();
        assert_eq!(
            validate_zero_padding(&[0, 1], "padding")
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn rejects_unexpected_encoding_before_payload() {
        let mut fb = Framebuffer::new(1, 1).unwrap();
        let message = [0, 0, 0, 1, 0, 0, 0, 0, 0, 1, 0, 1, 0, 0, 0, 5];
        assert!(read_update(&mut &message[..], &mut fb, &mut Vec::new()).is_err());
    }

    #[test]
    fn reads_raw_framebuffer_update() {
        let mut fb = Framebuffer::new(2, 1).unwrap();
        let message = [
            0, 0, 0, 1, // FramebufferUpdate with one rectangle.
            0, 1, 0, 0, 0, 1, 0, 1, // x=1, y=0, width=1, height=1.
            0, 0, 0, 0, // Raw encoding.
            0x33, 0x22, 0x11, 0, // B, G, R, unused.
        ];
        read_update(&mut &message[..], &mut fb, &mut Vec::new()).unwrap();
        assert_eq!(fb.pixels(), &[0, 0x112233]);
    }

    #[test]
    fn input_packets_use_network_byte_order() {
        assert_eq!(key_packet(0xff51, true), [4, 1, 0, 0, 0, 0, 0xff, 0x51]);
        let (packet, length) = pointer_packet(5, 0x1234, 0xabcd, false);
        assert_eq!(&packet[..length], [5, 5, 0x12, 0x34, 0xab, 0xcd]);
    }

    /// A relative PointerEvent for (`dx`, `dy`).
    fn relative_event(mask: u8, dx: i32, dy: i32) -> [u8; 6] {
        let (x, y) = (
            (RELATIVE_POINTER_ORIGIN + dx) as u16,
            (RELATIVE_POINTER_ORIGIN + dy) as u16,
        );
        let mut message = [5, mask, 0, 0, 0, 0];
        message[2..4].copy_from_slice(&x.to_be_bytes());
        message[4..6].copy_from_slice(&y.to_be_bytes());
        message
    }

    fn pointer_event(server: &VncServer) -> ClientEvent {
        server.recv_event_timeout(Duration::from_secs(2)).unwrap()
    }

    #[test]
    fn server_switches_pointer_modes_and_drops_stale_motion() {
        let (server, address) = start_insecure_server(Framebuffer::new(64, 32).unwrap());
        let (mut client, width, height) = raw_client(address, &[0, POINTER_MOTION_CHANGE_ENCODING]);
        // The mode is announced with the first update the client requests:
        // absolute, QEMU's x = 1, spanning the framebuffer.
        request(&mut client, false, width, height);
        let update = read_rectangles(&mut client);
        assert_eq!(
            update[0],
            (
                1,
                0,
                width,
                height,
                POINTER_MOTION_CHANGE_ENCODING,
                Vec::new()
            )
        );
        assert_eq!(update[1].4, 0);
        client.write_all(&[5, 0, 0, 7, 0, 8]).unwrap();
        let absolute = |buttons, x, y| ClientEvent::Pointer {
            client_id: 1,
            buttons,
            x,
            y,
        };
        let relative = |buttons, dx, dy| ClientEvent::RelativePointer {
            client_id: 1,
            buttons,
            dx,
            dy,
        };
        assert_eq!(pointer_event(&server), absolute(0, 7, 8));

        // A mode change answers a waiting request at once, without pixels.
        request(&mut client, true, width, height);
        server.set_relative_pointer(true);
        assert_eq!(
            read_rectangles(&mut client),
            [(
                0,
                0,
                width,
                height,
                POINTER_MOTION_CHANGE_ENCODING,
                Vec::new()
            )]
        );
        // An absolute event sent before the client switched keeps its
        // button but not its motion.
        client.write_all(&[5, 1, 0, 3, 0, 4]).unwrap();
        assert_eq!(pointer_event(&server), relative(BUTTON_LEFT, 0, 0));
        client.write_all(&relative_event(1, 10, -3)).unwrap();
        assert_eq!(pointer_event(&server), relative(BUTTON_LEFT, 10, -3));
        client
            .write_all(&relative_event(0, MAX_RELATIVE_DELTA, -MAX_RELATIVE_DELTA))
            .unwrap();
        assert_eq!(
            pointer_event(&server),
            relative(0, MAX_RELATIVE_DELTA, -MAX_RELATIVE_DELTA)
        );

        server.set_relative_pointer(false);
        request(&mut client, true, width, height);
        assert_eq!(
            read_rectangles(&mut client),
            [(
                1,
                0,
                width,
                height,
                POINTER_MOTION_CHANGE_ENCODING,
                Vec::new()
            )]
        );
        // A relative event still in flight presses its button where the
        // pointer was, instead of ending the session.
        client.write_all(&relative_event(4, 5, 5)).unwrap();
        assert_eq!(pointer_event(&server), absolute(BUTTON_RIGHT, 7, 8));
        client.write_all(&[5, 0, 0, 9, 0, 9]).unwrap();
        assert_eq!(pointer_event(&server), absolute(0, 9, 9));

        // A client that stops advertising the extension is absolute again,
        // whatever the host wants.
        server.set_relative_pointer(true);
        request(&mut client, true, width, height);
        read_rectangles(&mut client);
        client.write_all(&set_encodings_message(&[0])).unwrap();
        client.write_all(&[5, 0, 0, 1, 0, 2]).unwrap();
        assert_eq!(pointer_event(&server), absolute(0, 1, 2));
        server.stop();
    }

    #[test]
    fn clients_without_the_extension_never_switch_to_relative_motion() {
        let (server, address) = start_insecure_server(Framebuffer::new(8, 8).unwrap());
        let (mut client, _, _) = raw_client(address, &[0]);
        server.set_relative_pointer(true);
        client.write_all(&[5, 0, 0, 2, 0, 3]).unwrap();
        assert_eq!(
            pointer_event(&server),
            ClientEvent::Pointer {
                client_id: 1,
                buttons: 0,
                x: 2,
                y: 3,
            }
        );
        // Bit 7 is the back button for clients without extended events.
        client.write_all(&[5, 0x80, 0, 2, 0, 3]).unwrap();
        assert_eq!(
            pointer_event(&server),
            ClientEvent::Pointer {
                client_id: 1,
                buttons: BUTTON_BACK,
                x: 2,
                y: 3,
            }
        );
        server.stop();
    }

    #[test]
    fn extended_pointer_events_carry_back_and_forward() {
        let (server, address) = start_insecure_server(Framebuffer::new(8, 8).unwrap());
        let (mut client, width, height) =
            raw_client(address, &[0, EXTENDED_MOUSE_BUTTONS_ENCODING]);
        // An empty rectangle at the start of the next requested update
        // acknowledges the extension.
        request(&mut client, false, width, height);
        let update = read_rectangles(&mut client);
        assert_eq!(
            update[0],
            (0, 0, 0, 0, EXTENDED_MOUSE_BUTTONS_ENCODING, Vec::new())
        );
        assert_eq!(update.len(), 2);
        let pointer = |buttons| ClientEvent::Pointer {
            client_id: 1,
            buttons,
            x: 1,
            y: 2,
        };
        // The high bit marks an extended event with one more byte.
        client.write_all(&[5, 0x80 | 4, 0, 1, 0, 2, 0b01]).unwrap();
        assert_eq!(pointer_event(&server), pointer(BUTTON_RIGHT | BUTTON_BACK));
        client.write_all(&[5, 0x80, 0, 1, 0, 2, 0b10]).unwrap();
        assert_eq!(pointer_event(&server), pointer(BUTTON_FORWARD));
        // A normal event releases both.
        client.write_all(&[5, 1, 0, 1, 0, 2]).unwrap();
        assert_eq!(pointer_event(&server), pointer(BUTTON_LEFT));
        server.stop();
    }

    #[test]
    fn input_writer_follows_the_server_pointer_mode() {
        let (local, mut remote) = tcp_pair();
        remote
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let writer = InputWriter::new(local, Encoding::Raw.advertised());
        let mut expect = |bytes: &[u8]| {
            let mut received = vec![0; bytes.len()];
            remote.read_exact(&mut received).unwrap();
            assert_eq!(received, bytes);
        };
        writer.pointer(BUTTON_LEFT, 10, 20).unwrap();
        expect(&[5, 1, 0, 10, 0, 20]);
        // Relative motion in absolute mode sends only button changes.
        writer.pointer_motion(BUTTON_LEFT, 5, 5).unwrap();
        writer.pointer_motion(0, 5, 5).unwrap();
        expect(&[5, 0, 0, 10, 0, 20]);

        writer.server_pointer_mode(true);
        assert!(writer.relative_pointer());
        // Absolute positions in relative mode send only button changes.
        writer.pointer(0, 30, 40).unwrap();
        writer.pointer(BUTTON_MIDDLE, 30, 40).unwrap();
        expect(&relative_event(2, 0, 0));
        // Large motion is split into deltas the server accepts.
        writer
            .pointer_motion(BUTTON_MIDDLE, MAX_RELATIVE_DELTA + 7, -2)
            .unwrap();
        expect(&relative_event(2, MAX_RELATIVE_DELTA, -2));
        expect(&relative_event(2, 7, 0));
        // Back and forward need the server's acknowledgement.
        writer.pointer_motion(BUTTON_BACK, 1, 0).unwrap();
        expect(&relative_event(0, 1, 0));
        writer.server_extended_buttons();
        writer
            .pointer_motion(BUTTON_BACK | BUTTON_FORWARD, 0, 1)
            .unwrap();
        let mut extended = relative_event(0x80, 0, 1).to_vec();
        extended.push(0b11);
        expect(&extended);

        // Declining resends SetEncodings without the extension and ignores
        // a switch the server announced before it saw that.
        writer.set_relative_pointer_allowed(false).unwrap();
        assert!(!writer.relative_pointer());
        let declined = Encoding::Raw
            .advertised()
            .into_iter()
            .filter(|encoding| *encoding != POINTER_MOTION_CHANGE_ENCODING)
            .collect::<Vec<_>>();
        expect(&set_encodings_message(&declined));
        writer.server_pointer_mode(true);
        assert!(!writer.relative_pointer());
        writer.pointer(0, 1, 2).unwrap();
        expect(&[5, 0, 0, 1, 0, 2]);
        writer.set_relative_pointer_allowed(true).unwrap();
        expect(&set_encodings_message(&Encoding::Raw.advertised()));
    }

    #[test]
    fn topvnc_session_sends_relative_motion_when_the_server_asks() {
        let (server, address) = start_insecure_server(Framebuffer::new(16, 16).unwrap());
        let mut session = Session::connect(&address.to_string(), true, || unreachable!()).unwrap();
        let writer = session.writer();
        writer.request_update(false, 16, 16).unwrap();
        let reader = std::thread::spawn(move || {
            let mut scratch = Vec::new();
            // Runs until the server stops.
            while session
                .read_update_pipelined(&mut scratch, |_, _, _, _, _| Ok(()))
                .is_ok()
            {}
        });
        let wait_for = |relative: bool| {
            let deadline = Instant::now() + Duration::from_secs(2);
            while writer.relative_pointer() != relative {
                assert!(Instant::now() < deadline, "the pointer mode never changed");
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        server.set_relative_pointer(true);
        wait_for(true);
        writer.pointer_motion(0, 7, -4).unwrap();
        assert_eq!(
            pointer_event(&server),
            ClientEvent::RelativePointer {
                client_id: 1,
                buttons: 0,
                dx: 7,
                dy: -4,
            }
        );
        // TopVNC's server acknowledges extended buttons at once.
        writer.pointer_motion(BUTTON_FORWARD, 0, 0).unwrap();
        assert_eq!(
            pointer_event(&server),
            ClientEvent::RelativePointer {
                client_id: 1,
                buttons: BUTTON_FORWARD,
                dx: 0,
                dy: 0,
            }
        );
        server.set_relative_pointer(false);
        wait_for(false);
        writer.pointer(0, 3, 4).unwrap();
        assert_eq!(
            pointer_event(&server),
            ClientEvent::Pointer {
                client_id: 1,
                buttons: 0,
                x: 3,
                y: 4,
            }
        );
        server.stop();
        reader.join().unwrap();
    }
}
