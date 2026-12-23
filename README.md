# TopVNC

A VNC viewer written in Rust, built toward responsive remote gaming with low input latency and smooth frame presentation.

TopVNC can also serve a Windows or macOS display over RFB 3.8. The reusable server protocol is in the library; the Windows and macOS executables capture the desktop and inject remote keyboard and mouse input. Linux hosting is not implemented yet. See [`specs/004-vnc-server/spec.md`](specs/004-vnc-server/spec.md) for protocol and Windows limits, and [`specs/005-macos-server/spec.md`](specs/005-macos-server/spec.md) for the macOS host.

![TopVNC connection screen with server, authentication, encoding, window size, frame rate, and scaling controls](docs/images/topvnc-connection.png)

*TopVNC running on Windows, with connection and display settings in one window.*

**Early development:**

- **Viewer.** It was tested on Windows against a live macOS VNC server and on macOS against a live server on the local network, both before the 0.3 window rewrite. The rewritten viewer (winit and wgpu) has been run live on macOS against TopVNC's server, including pointer lock and the side buttons. The newer render worker has passed a synthetic Windows GPU test with 1080p uploads on a 240 Hz monitor; its live Windows-to-Mac gaming behavior remains unverified. The Linux build is untested.
- **Windows server mode.** It compiles and links, and its platform-neutral logic is tested, but live desktop capture and input injection have not been verified (an earlier attempt outside an interactive desktop was denied with `0x80070005`).
- **macOS server mode.** It has served a live display, and relative mouse motion from a viewer moved the Mac's pointer. Full remote control and unlocking are still under validation.
- Linux hosting is not implemented.
- **Measurements.** Frame rate and latency have been measured end to end between TopVNC's own server and viewer over an emulated network link ([Performance](#performance)), not yet with live capture of a game.

[Quick start](#quick-start) · [Phone access](#phone-and-browser-access-experimental) · [Controls](#controls-and-display-settings) · [Security](#security-and-saved-settings) · [Development](#development) · [Roadmap](#roadmap)

## Features

- **Native connection UI** with a masked password field, input validation, and connection errors shown in the window.
- **Tight encoding with JPEG** (the default), plus Raw and Zlib, with 32-bit true color and incremental framebuffer updates. Full-screen motion such as games fits in a fraction of Raw's bandwidth; see [Performance](#performance).
- **Pushed updates** (RFB ContinuousUpdates with Fence flow control): the server sends each new frame without waiting for a request, keeping at most a few frames in flight from the measured throughput. Servers without them get adaptive request pipelining.
- **Mouse look for games.**
  - When the host hides its cursor, as games do while you aim, the viewer locks and hides its pointer and sends raw relative motion, so the camera turns freely. This uses the QEMU Pointer Motion Change extension.
  - **F8** or switching to another app releases the pointer.
  - The back and forward side buttons reach the host too (ExtendedMouseButtons).
- **Coherent GPU presentation** with winit and wgpu. A dedicated render worker selects the latest complete frame, scales it on the GPU, and uses synchronized Smooth motion by default. Input is sent as the system delivers it, independently of GPU and vsync waits.
- **Parallel encoding and decoding.** The server encodes a frame in bands on every core and sends each band as soon as it is ready. The viewer decodes JPEG bands in parallel.
- **Keyboard and mouse input** for interacting with the remote desktop. Keys are sent by their position on a US keyboard, as games expect.
- **Adjustable display** with fit-to-window or native pixels, smooth or sharp scaling, full screen, and 60 FPS, 120 FPS, or no presentation limit.
- **In-session settings** accessible through **F8**, including live served-size and host-display requests to updated TopVNC hosts, disconnect, and a resizable on-screen settings button.
- **Multiple host displays** on Windows hosts: serve the primary display, a chosen one, or all of them side by side, switch between them from the viewer, and follow monitors that are unplugged, plugged in, or made primary.
- **One app window instead of the desktop** (experimental) on Windows hosts: choose an open window in the viewer, from a list or from cards with a picture of each window, and receive only that window, without the ones covering it. Remote control of a chosen window and the effect on bandwidth and latency have not been validated yet; see [`specs/026-window-streaming/spec.md`](specs/026-window-streaming/spec.md) and [`specs/027-window-preview-cards/spec.md`](specs/027-window-preview-cards/spec.md).
- **Copy and paste of text** in both directions between the viewer and the host, in any script, in the native viewer and the browser client. Live validation is pending; see [`specs/028-clipboard-sharing/spec.md`](specs/028-clipboard-sharing/spec.md).
- **Host sound and microphone forwarding** (experimental), from Windows hosts to the native viewer: hear the remote computer, and use this computer's microphone in its apps through a virtual audio cable. Both are off until you turn them on. Calls have not been tested yet; see [`specs/030-audio-forwarding/spec.md`](specs/030-audio-forwarding/spec.md).
- **Saved connection details** with platform-specific password storage.
- **Experimental Windows and macOS server modes**, started from the app's Server tab or with `--serve`, with display capture, resolution-change handling, remote keyboard/mouse input, clipboard sync, and password authentication; live validation is pending.
- **Windows helper tabs** for the work-server launcher, read-only network diagnostics, and scoped firewall preview, set, and reset actions, with paged reports and copyable commands.

The protocol implementation handles RFB 3.3, 3.7, and 3.8. Apple's `RFB 003.889` banner is handled through a standard RFB 3.8 fallback; Apple-specific authentication is not implemented.

## Quick start

You need native build tools and rustup. The repository selects stable Rust 1.99.0 through `rust-toolchain.toml`, matching CI. Windows and macOS are the currently tested client platforms. To connect, you also need a reachable TLS-wrapped VNC server configured for standard VNC password authentication. Native connections now require TLS 1.3 by default; see [Native TLS setup](docs/native-tls.md) for certificates and legacy compatibility.

```sh
git clone https://github.com/yutigi/TopVNC.git
cd TopVNC
cargo run --release
```

1. Enter the server address and port (usually `5900`). Use brackets around IPv6 addresses, such as `[::1]`.
2. Enter the server's VNC password.
3. Choose the compression, the initial window size, presentation rate, and scaling mode. For games and video, pick a **Tight JPEG** quality: **Low** (level 3) for Wi-Fi or slow links, **Med** (level 6, the default), or **High** (level 9) for a fast wired link. **Raw** and **Zlib** are lossless but far larger.
4. Click **Connect**. Press **F8** during the session to adjust display settings or disconnect.

> **Transport security:** Native connections use TLS 1.3 with certificate and hostname verification before VNC authentication. Place a trusted private or self-signed host certificate in `certs.local` inside your per-user TopVNC configuration directory. Connect selects it by its DNS/IP identity. Use `--tls-ca CA.pem` to choose a trust file explicitly. Plain VNC requires an explicit `--unencrypted` option and is labeled in the UI. TLS failures end the connection attempt. See [Native TLS setup](docs/native-tls.md).

### Command-line options

Arguments prefill the connection form; they do not bypass it.

```sh
cargo run --release -- 127.0.0.1:5900
cargo run --release -- 127.0.0.1:5900 --window 1280x720
```

| Argument | Effect |
| --- | --- |
| `HOST:PORT` | Prefill the server address and port. |
| `--fit` | Fit the remote image to the viewer window. |
| `--native-size` | Show native pixels; center and crop if the image is larger than the window. |
| `--window WIDTHxHEIGHT` | Set a custom initial window size, such as `1280x720`. |
| `--tls-ca CA.pem` | Explicit trust file. Overrides automatic viewer certificate lookup in the per-user configuration directory and public roots. Verification remains enabled. |
| `--tls-server-name NAME` | Verify this DNS/IP certificate identity while connecting to the entered host address. |
| `--tls-cert CERT.pem --tls-key KEY.pem` | Configure TLS credentials for the GUI Server tab; also required by `--serve`. Without them, the GUI uses the certificate and private key `.pem` it finds in `./certs.local`; the Server tab's PLAIN TCP checkbox turns those off and on. |
| `--unencrypted` | Explicit legacy TCP for this launch, on viewer and GUI server; never selected automatically. |
| `--allow-insecure` | Explicitly allow a server offering unauthenticated `None` security. |
| `--quality LEVEL` | JPEG quality level for Tight, from 0 (smallest) to 9 (best); default 6. Lower it on a slow link. The form shows the level and offers 3, 6, and 9 as presets. |
| `--ultra` | Enable Ultra performance mode: keep complete images coherent and remove the local FPS cap. Also selectable in the connection form and F8 panel. |
| `--smooth-motion` | Synchronize presentation to the display, preferring Mailbox and otherwise Fifo; default. |
| `--immediate` | Present without waiting for vertical sync where supported; may tear. |
| `--input-debug` | Log outgoing key and pointer events for troubleshooting. |

Do not use `--input-debug` while typing passwords: it logs key events.

### Serve this desktop

Launch with `--tls-cert CERT.pem --tls-key KEY.pem`, open the **Server** tab, enter a password, and click **Start server**. Missing TLS credentials produce an error before capture starts. The tab binds to `127.0.0.1:5900` by default; click **All networks** to listen on every interface. Click **Display** to choose what to share: each click moves to the next choice, from **MAIN** (the primary display) to each detected display with its pixel size, then **ALL** displays side by side on Windows. **Served size** scales the image viewers receive, from 0.25× to 1.00× of the display's pixel size: drag the slider, or click **Full** or **Half**. Half size serves a Retina display at its size in points, a quarter of the pixels, which cuts encoding time and bandwidth for games. **Game mouse** chooses when viewers are asked for relative mouse motion, as `--mouse` does below: **Auto**, **Relative**, or **Absolute**. The tab shows the served size, address, and number of connected viewers, and keeps running while you use TopVNC as a viewer. Closing TopVNC stops the server. Server settings and passwords are not saved.

You can also run the server as a separate console mode. It binds to localhost by default and prompts for a VNC password:

```sh
cargo run --release -- --serve --tls-cert certs.local/server.pem --tls-key certs.local/server-key.pem
cargo run --release -- --serve 0.0.0.0:5900 --tls-cert certs.local/server.pem --tls-key certs.local/server-key.pem
cargo run --release -- --serve 0.0.0.0:5900 --display 2 --tls-cert certs.local/server.pem --tls-key certs.local/server-key.pem
cargo run --release -- --serve 0.0.0.0:5900 --display all --tls-cert certs.local/server.pem --tls-key certs.local/server-key.pem
cargo run --release -- --serve 0.0.0.0:5900 --scale 0.5 --tls-cert certs.local/server.pem --tls-key certs.local/server-key.pem
cargo run --release -- --serve 0.0.0.0:5900 --mouse relative --tls-cert certs.local/server.pem --tls-key certs.local/server-key.pem
```

On Windows, the interactive host uses Windows Graphics Capture for displays running in HDR10 when the API is available. This preserves the SDR desktop colors sent to the viewer. Add `--graphics-capture` to `--serve` to use the same capture API for every selected display. This capture method requires the unlocked desktop.

The second and later commands listen on all network interfaces, and `--scale` sets the served size (0.25 to 1). `--mouse` chooses when the server asks viewers for relative mouse motion:

- `auto`, the default, asks while a Windows host's cursor stays hidden, as it is while a game turns the camera.
- `relative` always asks, for games the automatic mode misses and for Mac hosts, which cannot tell when a game hides the cursor. The viewer's pointer then stays locked for the whole session.
- `absolute` never asks.

**Update priority** (choose before starting the server) controls which pending pixels are transmitted first:

| Server tab / CLI | Behavior |
| --- | --- |
| Whole / `--priority whole` | Existing whole-screen order; default. |
| Center / `--priority center` | Tiles nearest the screen center first. |
| Mouse / `--priority mouse` | Tiles nearest that viewer's last pointer position first; center before pointer input and during relative mouse look. |
| Changes / `--priority changes` | Most recently modified tiles first. |

All modes send every requested dirty region, including background areas. Priority applies to TopVNC's built-in server and works with Raw and Tight; it does not configure a third-party VNC server. Focus modes use smaller rectangles, so compression and bandwidth can differ. No latency improvement has been measured yet.

In the viewer, **F8 → Present updates → Whole** (the default) and **Ultra** wait for a complete framebuffer update. **Progressive** explicitly permits partial images: it publishes the first decoded region immediately, batches subsequent regions at intervals of at least 8 ms, and publishes remaining changes at update completion. Those snapshots still follow the selected presentation policy and frame limit. Progressive can make camera motion look discontinuous; choose Whole or Ultra for coherent gaming images. `--progressive` remains available for experimenting with prioritized regions.

**Ultra performance mode** now hands off complete images and presents without an additional local FPS cap. Earlier Ultra versions displayed individual bands; that policy has been replaced because fast camera movement could show parts of different frames. Choose **ULTRA: ON** in the connection form or **F8 → Present updates → Ultra**, or run:

```sh
cargo run --release -- HOST:5900 --ultra --smooth-motion
cargo run --release -- --serve --ultra --tls-cert certs.local/server.pem --tls-key certs.local/server-key.pem
```

The Server tab has its own **ULTRA: ON** choice, set before starting the host. Server Ultra flushes each encoded Tight band immediately and honors future pacing deadlines below 1 ms without deliberately rounding them up to 1 ms. The viewer's mode works with other servers too, but cannot change their capture or encoding behavior. Both ends retain normal authentication and flow control. Encoding, JPEG quality, and served resolution remain explicit choices.

Keep **F8 → Smooth motion** selected for synchronized presentation. It uses Mailbox when the surface advertises it, otherwise Fifo (the Metal path); **Immediate** allows tearing where supported. GPU waits run on a separate thread so they do not block input. Ultra can increase GPU submissions, socket writes, CPU use, and bandwidth; it does not disable Smooth motion. Idle sessions still wait for events. Toggle Ultra off to restore the previous presentation cap and Whole/Progressive policy; choosing 60/120 FPS or Whole/Progressive also exits Ultra. These settings are not saved between launches.

The decoder and renderer communicate through one pending image and two reusable CPU snapshot buffers. Newer complete frames replace unread ones and retain all changed areas, so a slow or occluded viewer does not accumulate stale frames. Buffer reuse copies changed/stale regions, rather than copying the entire image for every rectangle. Only the render worker writes the image texture. It acquires a display drawable before selecting the newest snapshot, so a vsync wait does not age an already selected frame. Raw server updates also snapshot changed pixels before transmission, preventing later capture rows from leaking into the current update.

**Below 0.5 ms input-to-screen is an unachieved target.** Ultra does not guarantee it. Capture waits for an available desktop image, and GPU presentation can still depend on the driver and compositor. See [Microsoft's capture API](https://learn.microsoft.com/en-us/windows/win32/api/dxgi1_2/nf-dxgi1_2-idxgioutputduplication-acquirenextframe) and [wgpu's presentation modes](https://docs.rs/wgpu/30.0.0/wgpu/enum.PresentMode.html). Physical input-to-visible-response requires measurement with real capture and display hardware.

The Server tab's **Game mouse** buttons set the same three modes, starting at Auto. Standard VNC password authentication uses only the first eight password bytes. Native hosting requires TLS credentials by default. Use `--unencrypted` only for explicitly secured legacy integrations, including the browser gateway’s loopback-only RFB target. To intentionally disable authentication, add `--allow-insecure`; do this only on an isolated trusted network. Clipboard text is synchronized between remote clients and the system clipboard, as Unicode with viewers that support the Extended Clipboard encoding; other viewers receive Latin-1, with other characters replaced by `?`.

The server shares the primary display unless `--display NUMBER` selects another attached display (numbered from 1, as the Server tab lists them) or `--display all` shares every display in one image arranged as on the desktop. On Windows, the server follows display changes within about a second. If another display becomes primary, the primary choice switches to it. If a chosen display is unplugged, the primary display is served until it returns. If Windows still lists the chosen output but cannot start its capture, the host also tries the current primary, with a notice; a later layout change retries the requested selection. Plugging in or removing a monitor under **ALL** recomputes the layout. If all displays together exceed VNC's 8192-pixel limit, the primary is served instead, with a notice. Viewers can switch displays during a session with **F8 → Display**; like the served size, the choice is shared by all viewers. To give each display its own port, run one server per display, such as `--serve 0.0.0.0:5900 --display 1` and `--serve 0.0.0.0:5901 --display 2`, each with `--tls-cert` and `--tls-key`. See [`specs/013-multi-monitor/spec.md`](specs/013-multi-monitor/spec.md) for what has been validated. A display whose monitor was disconnected is treated as unplugged, even while Windows still keeps it on the desktop, so the server moves to a display that is still connected. When no display can be captured, such as after the only monitor was unplugged, viewers keep the last image and TopVNC's viewers say why: the browser shows a notice over the picture and the native viewer adds it to the title. The server keeps retrying and resumes on its own when a display returns. See [`specs/019-display-recovery/spec.md`](specs/019-display-recovery/spec.md). Run it in an interactive, unlocked session: services and disconnected Remote Desktop sessions cannot capture the desktop. While Windows shows the secure desktop (UAC prompts, the lock screen), viewers keep the last image, are told the screen is locked, and capture resumes automatically afterward. To see and use the lock screen remotely, install the [host service](#unlocking-a-locked-windows-host) instead. While an app running as administrator, such as Task Manager, is in front, Windows rejects all input from a server that does not run as administrator, including clicks on other windows. So starting the server on Windows first asks for administrator approval at the host. Without it, TopVNC's viewers say when input is blocked, and the server names the app; see [Input appears to be ignored](#input-appears-to-be-ignored). If the display resolution changes, viewers that support the DesktopSize extension follow the new size; others are disconnected and can reconnect. TopVNC's viewer now handles live size changes without reconnecting.

#### Sharing one app window

Viewers of a Windows host can choose one open window with the on-screen **APPS** button, or **F8 → Apps**, and then receive only that window, with its menus and dialogs. There is nothing to set up on the host, but it must use a password: window titles can be private, so a host started with `--allow-insecure` does not offer them.

- The choice is shared by every viewer, like the display, and the last request wins. The server always starts with its configured display.
- Moving or resizing the window is followed. If it is minimized or closed, viewers keep its last image and are told why. The server never goes back to the desktop by itself: choose a display, or another window.
- Keys and clicks go only to the chosen window, which comes to the front when needed. If Windows does not allow that, they are dropped and viewers are told that input is blocked.
- **CARDS** shows a small picture of each window, which the host takes on request: only of the windows shown, and again every 3 seconds while they stay shown. **LIST** shows names and titles only. The viewer remembers which one you used. Older TopVNC hosts send no pictures, so their cards show the app's first letter.
- Browser viewers see the window that a native viewer chose and can switch back to a display, but cannot choose a window. macOS hosts do not offer windows.

This is not a security boundary: anyone with the password can switch to the whole desktop.

#### Unlocking a locked Windows host

Windows shows its lock and sign-in screens on a secure desktop that only SYSTEM can capture or type into, so the Server tab and `--serve` cannot unlock the computer. The optional **TopVNC Host** service can. It runs as LocalSystem and starts a host agent as SYSTEM in the session at the physical console. Capture and input in that agent follow whichever desktop receives input, including the lock screen, the sign-in screen after a restart, and UAC prompts. Viewers still sign in with the VNC password, then unlock Windows with that account's normal Windows password or PIN. Nothing bypasses Windows sign-in or turns off screen locking.

From the TopVNC window, open **... → SERVICE**. The tab shows whether the service is installed, stopped, or running and on which address, and whether Ctrl+Alt+Delete is allowed. It also shows where the log is. **INSTALL SERVICE** uses the Server tab's settings and password, and **REMOVE SERVICE** removes the service. Both ask for Windows administrator approval; no terminal is needed. The window checks the settings before asking: a password is required, and plain TCP is allowed only on a loopback address. It passes the password to the approved installer over a private pipe that only SYSTEM, Administrators, and your account can open, and only after confirming the installer is the process it started. The installer's summary or error appears in the tab. While the service is running, the Server tab will not start on the service's port.

Or from an administrator terminal, with the same options as `--serve`:

```sh
topvnc --install-service 127.0.0.1:5900 --unencrypted        # for the browser gateway on this computer
topvnc --install-service 0.0.0.0:5900 --tls-cert cert.pem --tls-key key.pem
topvnc --uninstall-service
```

- The installer asks for the VNC password twice. It stores it as an LSA private secret that only SYSTEM can read back, never in a file or on the command line. The service always requires a password, and accepts plain TCP only on a loopback address.
- The installer copies `topvnc.exe` to `Program Files\TopVNC`, which only administrators can change. The service runs that copy, so a user-writable build folder cannot be used to run code as SYSTEM. Reinstall after updating TopVNC.
- The service starts with Windows, restarts a crashed agent with backoff, and moves the agent when another user's session comes to the console. Its log is `%ProgramData%\TopVNC\host-service.log`.
- Stop the Server tab's own server first: both cannot listen on the same port. When the running service uses the gateway's exact `rfb_target` with `--unencrypted` (by default `127.0.0.1:5900`), the WEB tab reuses it. Stopping browser access or closing TopVNC leaves the service running. The service keeps its installed password, display, and other settings; browser viewers authenticate with that password. A TLS service on the gateway's port is refused with an explanation.
- Uninstall reports an error if the copied executable cannot be deleted, including when the uninstaller itself runs from `Program Files\TopVNC\topvnc.exe`. The service and stored password have already been removed; exit TopVNC and delete the remaining file from an administrator terminal as the message directs.
- Ctrl+Alt+Delete pressed in a viewer is passed to Windows through `SendSAS`. Windows allows this only when the group policy *Computer Configuration → Administrative Templates → Windows Components → Windows Logon Options → Disable or enable software Secure Attention Sequence* is set to **Services**. The installer says when it is not. The lock screen does not need Ctrl+Alt+Delete unless your organization requires it.
- Live lock, unlock, and sign-in transitions have not been validated yet; see [`specs/020-windows-host-service/spec.md`](specs/020-windows-host-service/spec.md) for the checks still to run.

#### On macOS

Hosting a Mac needs macOS 12.3 or later and two permissions, which the Server tab shows while the server is stopped:

- **Screen Recording** (*System Settings → Privacy & Security → Screen & System Audio Recording*) is required. Without it the server asks for access and refuses to start; quit and relaunch after granting it.
- **Accessibility** (*System Settings → Privacy & Security → Accessibility*) lets viewers type and use the mouse. Without it the server runs view-only and shows a warning, and remote input starts as soon as access is granted, without a restart.

When TopVNC runs from a terminal, including `cargo run`, macOS grants both permissions to the terminal app, not to TopVNC. The server shares the main display, following it when another display becomes main, or `--display NUMBER` in ScreenCaptureKit's display order. Serving all displays at once and switching displays from the viewer are not implemented for Mac hosts yet. The display is served at its native pixel size by default: a Retina display is then served at its full pixel resolution, which makes updates large. For games, serve at half size and use Tight JPEG in the viewer. ScreenCaptureKit scales the image on the GPU. The cursor is part of the captured image. If port 5900 is already taken, macOS Screen Sharing or Remote Management may be listening on it; choose another port such as 5901. A Mac that is locked cannot be captured or unlocked through this server: viewers keep the last image and are told that capture is paused, and starting the server while the Mac is locked fails. macOS lets only Apple's own Screen Sharing drive the login window, so unlocking a Mac remotely is not planned; use Screen Sharing for that.

## Phone and browser access (experimental)

You can control your own TopVNC host from a phone's browser, over the internet, using only Cloudflare's free plans: no open port, domain, or phone VPN. The owner has controlled a Windows desktop this way from iPhone Safari; the two-hour soak and Free-plan CPU limits are still open. See the [full guide](docs/cloudflare-gateway.md) for status and the security model.

```text
Phone ── HTTPS ──> Cloudflare (Access sign-in, Worker) ── private tunnel ──> your host:
                                                     cloudflared → topvnc-web-gateway → topvnc --serve
```

**Set up once** (about 30 minutes, [step by step](docs/cloudflare-gateway.md#one-time-setup)):

1. Install the pinned build tools, Node.js 22, and `cloudflared`.
2. Sign in to Cloudflare with Wrangler and pick your app URL, `https://<name>.<subdomain>.workers.dev`.
3. Protect that URL with a Cloudflare Access application that allows only your email.
4. Create a private Cloudflare Tunnel and a Workers VPC service pointing at `127.0.0.1:6080`.
5. Copy the values into `wrangler.local.toml` and `gateway.local.toml`, create the host key, then build and deploy.

**Pair your phone** (once per browser, [details](docs/cloudflare-gateway.md#pair-your-phone)): start the gateway with `cargo web-pair`, sign in to the app URL on the phone **first**, then scan the QR code on the host's screen, check that the fingerprints match, press **Connect**, and enter the VNC password.

**Each session**, in three console windows on the host:

```powershell
cargo run --release -- --serve --unencrypted   # 1. loopback RFB for the encrypted browser gateway
cargo web-tunnel                 # 2. wait for "Registered tunnel connection"
cargo web-gateway                # 3. the gateway for already paired browsers
```

Then open the app URL on the phone and press **Connect**. If something fails, the page names the missing piece; the guide's [troubleshooting table](docs/cloudflare-gateway.md#troubleshooting) lists each message.

### Manual Cloudflare deployment

Run these commands from the repository root with your existing Wrangler sign-in
and ignored `gateway/cloudflare/worker/wrangler.local.toml` configuration:

```powershell
# Test, build and dry-run
npm --prefix gateway/cloudflare/worker run deploy:check

# Publish from clean, up-to-date main
npm --prefix gateway/cloudflare/worker run deploy
```

The check command works on feature branches without publishing. Deployment
requires a clean `main` checkout matching the current `origin/main`. If this
worktree has no local config, append `-- --config "D:/path/to/wrangler.local.toml"`
to use an existing one. GitHub Actions runs checks only. See the
[manual deployment guide](docs/cloudflare-gateway.md#manual-deployment) for setup,
verification and rollback.

### Set up multiple machines on one website

The shared website offers a machine selector and keeps each machine's pairing
separate. Each machine needs its own TopVNC server, gateway, host key, private
Cloudflare Tunnel, and VPC service. Rebuilding the desktop app alone does not
update the website: publish the Worker and browser client too. Publishing runs
only from `main` (see [Manual Cloudflare deployment](#manual-cloudflare-deployment)).
Run the commands below from the repository root.

1. **Prepare each machine.** Check out `main` on both hosts and complete
   [setup steps 1–7](docs/cloudflare-gateway.md#one-time-setup). Use the same app
   origin, Access issuer, audience, and owner email on both. Create a separate
   private tunnel and VPC service for each machine; keep ports `5900` and `6080`
   on loopback. Never copy tunnel tokens, host private keys, or browser enrollment
   files between machines. An existing host can keep its tunnel, service, and keys.
2. **Configure the shared Worker.** Use
   [`wrangler.multi-host.example.toml`](gateway/cloudflare/worker/wrangler.multi-host.example.toml)
   as the template for `gateway/cloudflare/worker/wrangler.local.toml`. For an
   existing deployment, merge these settings into the local file, preserving
   its Worker name, account, app origin, and Access settings:
   - Replace `UPSTREAM_URL` with `HOSTS_JSON`, listing stable machine IDs such as
     `gaming-pc` and `office-pc`, display names, bindings, and gateway upstreams.
   - Configure one `[[vpc_services]]` binding per machine, using that machine's
     VPC service ID. Its upstream can be `http://127.0.0.1:6080/ws` on both hosts.
   - Set `run_worker_first = ["/ws", "/ws/*", "/api/hosts"]` under `[assets]`.
   - Keep Cloudflare Access protecting the entire website, including `/api/hosts`
     and `/ws/*`.
3. **Identify each gateway.** In each host's
   `gateway/cloudflare/gateway.local.toml`, set `host_id = "gaming-pc"` or
   `host_id = "office-pc"`, matching its Worker registry entry exactly. Keep
   `app_origin` pointed at the shared website. To preserve an existing browser's
   single-host pairing, set `LEGACY_HOST_ID = "gaming-pc"` in the Worker's `[vars]`
   only if that entry still points to the original host with the same host key.
   Otherwise, pair each machine again. The page then offers **Forget old pairing**
   for the unused single-host key.
4. **Build, validate, and publish the shared website.** With the
   [build prerequisites](docs/cloudflare-gateway.md#before-you-start) installed:

   ```powershell
   npm --prefix web ci
   npm --prefix gateway/cloudflare/worker ci
   npm --prefix web test
   npm --prefix web run build
   npm --prefix web run test:wasm
   npm --prefix web run test:integration # requires Chrome/Edge/Chromium
   npm --prefix gateway/cloudflare/worker run deploy:check
   # From a clean main checkout that matches origin/main:
   npm --prefix gateway/cloudflare/worker run deploy # publishes the website
   ```

   Open the app URL in a private browser window and confirm that Access requires
   sign-in before displaying TopVNC. After signing in, both machines should appear.
5. **Start and pair each host.** On each machine, run these in three separate
   terminals. If its loopback server is already running through the Server tab
   or host service, reuse that server instead of starting another on port `5900`.

   ```powershell
   cargo run --release -- --serve --unencrypted # prompts for this host's VNC password
   cargo web-tunnel                           # wait for Registered tunnel connection
   cargo web-pair                             # gateway with a one-time pairing QR
   ```

   Sign in to the shared website before scanning each host's QR code. The link
   selects that machine; compare its fingerprint, press **Connect**, and enter
   its VNC password. For later sessions, use `cargo web-gateway` in place of
   `cargo web-pair`. The native **WEB** tab can also start access and show pairing
   after its local gateway and tunnel configuration is ready.
6. **Test switching.** Connect to one machine, then choose **☰ → Switch machine**.
   The previous session should close, release held keys/buttons, and clear its
   image and password. Select the other machine, press **Connect**, and enter its
   password. Switch back to confirm that its pairing remains saved. Stop one
   gateway and confirm that the other machine still connects. Repeat on the phone
   browser you intend to use.

See the [full multi-host guide](docs/cloudflare-gateway.md#multiple-machines-on-one-website)
for registry limits, pairing migration, and adding or removing machines.
Existing single-host configurations keep working. The multi-host path has
local automated coverage; live two-machine Cloudflare and device validation
remain pending.

## Controls and display settings

| Control or setting | Behavior |
| --- | --- |
| Keyboard and mouse | Send input to the remote desktop, including the back and forward side buttons. |
| Mouse lock | While the host hides its cursor (in a game), the pointer locks and every motion turns the camera. The title bar shows *locked (F8)*. |
| **F8** or **F8 SETTINGS** | Open the in-session settings panel. This also releases a locked pointer, and the on-screen buttons hide while the pointer is locked. |
| **APPS** or F8 → Apps | Choose one open window on a Windows host and see only that window. The panel closes once the window is shown. **CARDS** shows a picture of each window, and **LIST** their names and titles; the viewer remembers the choice. **Full desktop**, at the top, goes back to the display. Both views mark what is shown now, minimized windows, which are restored when chosen, and windows the host could not capture. Use the mouse wheel or **PREV** and **NEXT** to scroll. The on-screen button is there only if the host offers its windows. Otherwise the tab says why: *Needs a host password* when connected without one, and *Not offered by this host* for Mac hosts, older TopVNC hosts, and other servers. |
| Window edges | Drag to resize the viewer. |
| F8 → Display | Choose which host display to see, numbered as on the host, or **ALL** displays side by side. The highlighted button is what the host serves; the choice is shared by every viewer. Shows *Not offered by this host* for Mac hosts, older TopVNC hosts, and other servers. |
| F8 → Served size | Drag from **25% to 100%** in 1% steps; release to request the size from an updated TopVNC host. |
| Fit / 1:1 pixels | Scale the remote image to the window while preserving its aspect ratio, or show native pixels, centered and cropped when necessary. |
| Zoom | Use **Ctrl + mouse wheel** to zoom around the pointer, up to **800×** on top of Fit or 1:1 pixels. On macOS, you can also pinch the trackpad. While zoomed, **Ctrl + left drag** pans, and the title shows the zoom. From 2 window pixels per remote pixel up, pixels are drawn sharp. **F8 → Fit** or **1:1 pixels** resets the zoom. |
| F8 → Zoom shortcuts | Switch **Off** to send **Ctrl + wheel** and **Ctrl + left drag** to the remote app. TopVNC saves this preference. Native trackpad pinch on macOS remains available. On Windows the switch is **Shortcuts → Zoom**. |
| F8 → Shortcuts → Win key | Windows viewer only. **On**, the default, sends shortcuts with the Windows key, such as **Win + Space** to switch the input language, **Win + R**, or **Win + D**, to the remote computer while the viewer has focus, instead of letting them act on this computer. **Win + L** and **Ctrl + Alt + Del** still act on this computer, because Windows does not let apps take them. Switch **Off** to keep the Windows key on this computer. TopVNC saves this preference. Live validation is pending; see [`specs/025-windows-key-shortcuts/spec.md`](specs/025-windows-key-shortcuts/spec.md). |
| Full screen | Switch the viewer to full screen and back. |
| 60 FPS / 120 FPS / No limit | Cap local presentation. **No limit**, the default, adds no application FPS cap; Smooth motion still synchronizes to the display. This does not set the server's frame rate. |
| Ultra | Publish complete images without an additional local FPS cap; click again to restore the prior settings. |
| Smooth motion / Immediate | Synchronize presentation to the display, or permit immediate presentation and tearing. Separate from Smooth/Sharp image scaling. |
| Smooth / Sharp | Choose the scaling appearance. |
| Game mouse: Auto lock / Off | **Off** never locks the pointer: the viewer stops offering relative motion and the server sends absolute positions. |
| F8 button size | Adjust the on-screen buttons from 0.5× to 2.0×. |
| F8 → Clipboard | **On**, the default, shares copied text with the host: text copied here can be pasted there while the viewer has focus, and text copied on the host is put on this computer's clipboard. Text only, up to 1 MiB. Older TopVNC hosts receive only text that fits Latin-1. Switch it **Off** to keep both clipboards separate, for example when you copy passwords here. TopVNC saves this preference. |
| F8 → Host audio | Hear what a Windows host plays. **Off** by default. The first connection to a host with sound asks once, without blocking the session, and TopVNC remembers the answer for that host. Needs a host password, like Apps. Uses about 0.4 Mbit/s while on, and nothing while off. |
| F8 → Mic | Let apps on the host hear this computer's microphone. **Off** at the start of every session, including after a reconnect; turning on host audio never turns it on. **MIC LIVE** stays on screen for as long as it is open. The host needs a virtual audio cable such as [VB-CABLE](https://vb-audio.com/Cable/); choose **CABLE Output** as the microphone in the app on the host. Without one, F8 says that the host has no virtual microphone. Use headphones, since there is no echo cancellation. |
| F8 → Debug | Toggle **DEBUG: OFF/ON**. Off by default: the title shows a shortened desktop name and rendered FPS. On shows the detailed performance counters. This does not enable input logging. |
| Disconnect | Return to the connection form. |

![TopVNC F8 session settings showing the served-size slider at 50%](docs/images/topvnc-session-settings.png)

*Capture of the actual software-rendered F8 panel, generated with `examples/capture_session_ui.rs`; this is a renderer capture, not a live desktop screenshot.*

![The APPS tab as cards: Full desktop, then example apps with pictures, one shown now, one minimized, and one that cannot be captured](docs/images/topvnc-window-cards.png)

![The same windows in the APPS tab as a list](docs/images/topvnc-window-list.png)

*The cards and the list behind **APPS**, drawn by the same example with made-up windows and pictures.*

**Served size** was previously available only before starting the host. Both the viewer and host must run this updated build to change it through F8. The control reduces the pixels encoded and sent in the stream; **Fit image**, **1:1 pixels**, and **Smooth/Sharp** adjust local presentation. It does not change the host's display resolution. The percentage is shared by all viewers, and the last request wins. The slider previews the percentage while dragging and sends one request on release, avoiding capture restarts for every mouse movement. After release it follows the percentage published by the host. Older TopVNC hosts and third-party servers show a disabled served-size slider with **Requires an updated TopVNC host** and receive no scale commands. If the slider is disabled, update and restart the remote TopVNC host, then reconnect. If the entire **Served size** row is missing, restart the viewer using this branch's rebuilt executable. Older viewers without DesktopSize support may disconnect when another viewer changes the shared size.

![F8 served-size controls disabled until an updated TopVNC host advertises support](docs/images/topvnc-session-settings-unavailable.png)

For a local synthetic preview that captures no desktop, run `cargo run --example served_size_demo`, launch TopVNC in another terminal with `cargo run -- --unencrypted`, and connect to `127.0.0.1:5998` with **Allow insecure** explicitly enabled, choose a `1280x720` window, and open F8. The demo binds only to loopback, discards input, and stops after five minutes. Windows protocol tests cover repeated resize and full refresh with Raw/Tight and requested/pushed updates. macOS capture wiring is implemented but has not been compiled or run here; live desktop capture and GUI click validation remain pending.

The initial viewer fits within the primary display by default when the remote screen is larger. Scaling happens on the GPU at the display's full resolution. The network thread requests updates independently of the presentation limit.

## Performance

Games and video change the whole screen every frame. A Raw 1920×1080 frame is about 8.3 MB, which limits a 1 Gbit/s link to about 15 frames per second. TopVNC's server and client both support Tight encoding:

- Flat areas stay lossless and sharp: single colors are sent as fills, and areas of up to 16 colors as palettes.
- Everything else is sent as JPEG at the viewer's quality level.
- Changed tiles are merged into bands, about one per core, which are encoded in parallel and sent as each finishes. The viewer decodes them in parallel too. At 1920×1080 and quality 6 on an M3 Max:
  - encoding takes 1.9 ms instead of 4.0 ms, and the first band leaves after about 1 ms;
  - decoding takes 0.8 ms instead of 4.2 ms.

Each frame normally waits for the viewer's request, so a Wi-Fi round trip of 10–20 ms caps the frame rate well below 60 even when the link has room. When both ends support ContinuousUpdates and Fence, as TopVNC's server and viewer do, the server pushes frames instead. A fence after each update tells it what the viewer has received, and it paces frames to the throughput it measures, so frames do not queue on a slow link.

Results from `cargo run --release --example latency_bench`, between TopVNC's server and viewer through a local proxy that emulates the link. Latency is from the server receiving a frame until the viewer has all of it. Desktop capture, display, and input are not included.

1920×1080 at 60 fps, 2 ms each way:

| Link | Encoding | Frames per second | Mean latency | Per frame |
| --- | --- | --- | --- | --- |
| 1 Gbit/s | Raw, one request per frame (0.2.0) | 14.0 | 78.4 ms | 8.2 MB |
| 1 Gbit/s | Tight quality 6, pushed | 60.2 | 8.4 ms | 262 KB |
| 1 Gbit/s | Tight quality 3, pushed | 60.2 | 7.3 ms | 97 KB |
| 150 Mbit/s | Tight quality 6, pushed | 53.8 | 27.2 ms | 262 KB |
| 150 Mbit/s | Tight quality 3, pushed | 60.2 | 11.7 ms | 97 KB |

Half-size Retina (1512×982) at 60 fps, 8 ms each way (Wi-Fi-like), against 0.2 in the same session:

| Link | Encoding | 0.2 | Now |
| --- | --- | --- | --- |
| 150 Mbit/s | Tight quality 6, pushed | 58.5 fps, 29.4 ms | 60.2 fps, 24.1 ms |
| 150 Mbit/s | Tight quality 3, pushed | 60.0 fps, 24.2 ms | 60.2 fps, 18.5 ms |
| 300 Mbit/s | Tight quality 6, pushed | 60.2 fps, 23.0 ms | 60.2 fps, 19.7 ms |

The scene is synthetic, so real games compress differently. If a link cannot keep up, lower `--quality`.

For playable results:

- **Use release builds** (`cargo run --release`, or `target/release/topvnc`) on both machines. Debug builds optimize dependencies, but TopVNC's own code runs about 2–3 times slower than in release.
- **Serve a Retina Mac at half size.** A full-size frame from a 14-inch MacBook Pro is about 3.7 times the data of a half-size one. Over a 150 Mbit/s Wi-Fi-like link (4 ms each way):

  | Served size | Frames per second | Mean latency |
  | --- | --- | --- |
  | 3024×1964 (full) | 26.3 | 55.6 ms |
  | 1512×982 (half) | 60.3 | 13.6 ms |
- **Enable F8 → DEBUG: ON for diagnostics.** The title normally shows only the desktop name (shortened to 24 characters plus an ellipsis when needed) and rendered FPS, with a short hint while the mouse is locked. Debug mode adds:
  - decoded FPS, KB per frame, and Mbit/s;
  - the encoding the server sends, and `push` when the server pushes frames;
  - rendered FPS, p95 frame-submission interval, and the selected GPU presentation mode;
  - the mean time from publishing a completed snapshot to submission, labeled **ready to submit**, and the count of **superseded** unread snapshots. These are client-side measurements, excluding input, capture, transport, decode, GPU completion, and scanout.

  If it says Raw, the server does not support Tight; without `push`, every frame waits a round trip.

Tight between TopVNC's server and client is covered by tests. Tight against third-party servers and viewers, and with live desktop capture, has not yet been validated. See [`specs/006-low-latency-gaming/spec.md`](specs/006-low-latency-gaming/spec.md) and [`specs/007-competitive-gaming/spec.md`](specs/007-competitive-gaming/spec.md) for the full measurements.

### Ultra measurements

On Windows with a Ryzen 9 9950X3D, the validated row conversion reduced the **CPU framebuffer application stage** at 1920×1080 from 0.763 ms mean / 0.790 ms p95 to 0.381 ms mean / 0.393 ms p95 (300 samples after warm-up). This conversion is used in both modes. It does not measure the complete input-to-screen path:

```sh
cargo run --release --example framebuffer_bench
cargo run --release --example latency_bench -- --direct --mode tight6-push --size 1920x1080 --fps 120 --seconds 5
cargo run --release --example latency_bench -- --direct --mode tight6-push --size 1920x1080 --fps 120 --seconds 5 --ultra
```

The direct-loopback pipeline delivered 120 FPS in both modes. Across two runs each, Standard full-update publish-to-decode means were 4.10–4.18 ms, versus 3.97–4.16 ms for Ultra; this does not establish a meaningful pipeline improvement. These runs exclude physical input, desktop capture, texture uploads, GPU presentation, and screen scanout. First-marker latency, frame intervals, CPU time, peak process memory, and validation limits are recorded in [`specs/010-ultra-performance/spec.md`](specs/010-ultra-performance/spec.md). Ultra's live viewer/display latency has not been measured.

The newer coherent-frame handoff is exercised separately with:

```sh
cargo run --release --example frame_pacing_bench
cargo run --release --example frame_pacing_bench -- --stall-ms 50
```

This is a CPU handoff stress test, not a network or display benchmark: 1080p, a 240 Hz producer, a 120 Hz consumer, and deliberate consumer stalls. It checks frame coherence and the two-buffer bound, and reports frame age, intervals including their maximum, and superseded snapshots. On the test Windows machine it delivered 120 FPS without mixed frames in the unstalled run. The dedicated render worker also passed an interactive Windows GPU smoke test with 1080p uploads on a 240 Hz monitor. Neither result validates Metal presentation or live game latency on a Mac. See [`specs/011-smooth-gaming/spec.md`](specs/011-smooth-gaming/spec.md) for the measured costs and validation limits.

### Playing fast games

Shooters such as Fortnite need mouse look, which works only with TopVNC's server on both ends (or another server with the QEMU Pointer Motion Change extension). On top of TopVNC's own latency:

- **Run the host display at its highest refresh rate.** Windows Desktop Duplication delivers frames when the display refreshes, so a 60 Hz host adds up to 16.7 ms; 120 or 144 Hz cuts that to 7–8 ms.
- **Cap the game's frame rate a little below what the host's GPU can sustain.** Capture copies frames on the same GPU, and a GPU at 100% makes each capture wait behind the game's rendering.
- **Play in borderless windowed mode,** which Desktop Duplication captures most reliably.
- **Use a wired connection for the host.** On Wi-Fi, choose **Low** (Tight quality 3) or `--quality 4`, or serve a high-resolution display at a reduced size.
- **In the viewer,** use full screen, **Whole** or **Ultra**, and **Smooth motion** for coherent images synchronized to the display. **No limit** removes an extra application FPS cap; it still respects Smooth motion. On macOS, turn off *Pointer acceleration* (System Settings → Mouse) so the same hand motion always turns the camera the same amount. Set sensitivity in the game.
- **If the camera does not turn** because the game hides its cursor in a way Windows does not report, choose **Relative** under *Game mouse* in the host's Server tab, or start it with `--mouse relative`. Mac hosts always need Relative for mouse look.

These settings and the Windows host's mouse handling have not yet been validated with a live game.

## Security and saved settings

Standard VNC password authentication (security type 2) is implemented. Unauthenticated `None` security (type 1) requires an explicit checkbox or `--allow-insecure`; TopVNC does not silently downgrade to it. The native executable requires direct TLS 1.3 before RFB and verifies the host certificate chain and DNS/IP name. TLS failures do not fall back. Plain VNC is available only with `--unencrypted`, independently of `--allow-insecure`; the reusable library’s legacy TCP APIs remain available for embedded/loopback integrations. This is direct TLS wrapping, not VeNCrypt negotiation. Username authentication is not implemented. See [Native TLS setup and automated checks](docs/native-tls.md).

The last successfully connected address and port are restored on the next launch. Authentication and transport security choices are never restored automatically.

| Client platform | Password storage implementation | Validation status |
| --- | --- | --- |
| Windows | Protected with the current user's DPAPI key. | Client compiled and tested. |
| Linux | Stored through Secret Service using `secret-tool`, when available. | Client untested. |
| macOS | Password is not saved; only the address and port are retained. | Client compiled and tested. |

## Troubleshooting

### Windows private-network server connections

Use the [read-only Windows network helper](docs/windows-private-network.md) to inspect listener binds and distinguish unknown firewall state from an absent rule. The Firewall tab previews, sets, or resets a rule scoped to one peer, executable, address, port, interface, and profile. Set and Reset request Windows administrator approval when needed. The helpers do not change VPN settings. A timeout alone does not prove a firewall problem.

For a work/home private-network setup, connect your VPN on both computers and
ensure remote access and workplace-managed network policy permit the flow. Set
`TOPVNC_BIND` to the server's local private IPv4 address and port before running
`scripts/Start-TopVncWorkServer.cmd`; it defaults to `127.0.0.1:5900` for local-only
access. Enter the VNC password locally and keep the terminal open. Build with
`cargo build` if `target\debug\topvnc.exe` is missing; `/check` checks the launcher
without starting a server.

Test TCP reachability from the other computer using your configured address and
port, then connect the viewer. The launcher does not change VPN or firewall
settings. Review existing firewall scope separately and retain the reviewed private-network
policy. Native traffic is encrypted by default; configure `TOPVNC_TLS_CERT` and `TOPVNC_TLS_KEY` PEM paths for the launcher, and trust the host certificate in the viewer with `--tls-ca`.

See the [startup guide](docs/windows-private-network.md#workhome-startup-order)
for generic examples and diagnostic limits. Replace example addresses locally;
keep deployment details out of shared documentation.

The **Work** tab accepts your local VPN IPv4 address and port. **Check launcher**
checks the existing debug executable; **Start in terminal** opens a separate
password prompt. Stop hosting with Ctrl+C or by closing that terminal; closing
the viewer leaves this separate server running. The **Network** tab runs the
listener/firewall report. The **Firewall** tab accepts the exact peer, local
address, executable, interface, profile, and port. **Preview rule** is read-only;
**Set rule** creates the scoped allow rule and **Reset rule** removes only the
exact matching TopVNC rule. Set and Reset request Windows administrator approval
when needed and report the result in the tab. Reset retains the form and does
not reset Windows Firewall. Enter previews only. **Copy report** also copies
the generated apply/rollback commands for use in administrator PowerShell.

These helpers need Windows PowerShell and permission to run the scripts under
your existing execution policy. Keep `scripts/` beside a distributed executable;
source builds also find the checkout's scripts. The launcher still uses the
checkout's `target/debug/topvnc.exe`. Runtime helper values are not saved.

### Connecting to a Mac

The VNC password opens the screen-sharing connection. The macOS lock screen asks for that Mac user's login password, which may be different. Apple-specific authentication is not available, and the unlock transition still needs live verification.

### Frozen image or connection failure

If framebuffer data stops arriving, TopVNC requests a full refresh after five seconds, preserving partially received messages. If another five-second read wait expires during that update, it returns to the connection form with an error. This recovery is covered by simulated TCP server tests on Windows.

The native TLS path shares a ten-second deadline across address lookup, TCP, TLS, and the RFB handshake. Connection and session failures are shown in the connection form.

### Input appears to be ignored

Launch with `--input-debug` to inspect outgoing key and pointer events. Avoid entering passwords or other sensitive text while logging, and remove sensitive details before sharing logs.

On Windows, the server reports `Windows rejected remote input` when `SendInput` accepts fewer events than requested, and reports when injection resumes. Check the Server tab status or the server terminal. Windows can reject injection into an elevated foreground application or a locked desktop, sometimes without an error code. The [host service](#unlocking-a-locked-windows-host) runs as SYSTEM and can send input to both. Reconnecting the viewer does not change these permissions.

The most common cause is an app running as administrator in front, such as Task Manager, while the server does not run as administrator. While that app is in front, Windows rejects every input the server sends, including clicks on other windows, so the whole session seems frozen. Input works again as soon as that app closes or someone at the host brings another window to the front.

To avoid this, starting a server on Windows without administrator rights first asks Windows for administrator approval at the host:

- In the TopVNC window, **Start server** and **Start browser access** reopen TopVNC as administrator with the same settings and start there, and the first window closes. This happens only when nothing else is running in the first window, such as a server, browser access, a helper, or a service installation.
- `--serve` in a terminal asks for the password as before. It then runs the server as administrator in the background, and that terminal shows its messages. Closing the terminal or pressing Ctrl+C stops the server. Add `--no-elevate` to skip the approval prompt, for example in scripts that nobody watches.

The password goes to the new process over a private pipe, as for the [host service installer](#unlocking-a-locked-windows-host), and never on a command line. A server running as administrator can control Task Manager and other apps that run as administrator. It still cannot reach UAC prompts or the lock screen; those need the host service. Running as administrator also gives those rights to the reopened window, its viewer, and browser access. If approval is cancelled or fails, or with `--no-elevate`, the server runs without administrator rights as before, and its first messages say what that blocks.

When input is rejected, the server checks the app in front. If that app runs with more privileges than the server, the message names it, for example `Taskmgr.exe`, and TopVNC's viewers are told: the browser shows a notice at the top of the picture, and the native viewer adds `input blocked by an administrator app on the host` to its title. The notice clears when that app is no longer in front. For other causes, viewers show that the host rejects input. Other VNC viewers are not told. Keys and mouse buttons that were held when input became blocked can stay down on the host until they are pressed and released again. See [`specs/024-blocked-input-notice/spec.md`](specs/024-blocked-input-notice/spec.md).

## Development

```sh
cargo fmt --all
cargo test --workspace
cargo clippy --workspace --all-targets
cargo run
```

### Local interactive UI preview

With Node.js installed, run this from the repository root:

```sh
node scripts/preview-ui.mjs
```

Open <http://127.0.0.1:4173/> to try the desktop and mobile designs. The previews
use simulated sessions; no VNC host or credentials are needed. Stop the server
with Ctrl+C. See [the preview guide](design/README.md) for controls and port options.

### Code layout

| Path | Purpose |
| --- | --- |
| [`src/lib.rs`](src/lib.rs) | Reusable RFB protocol handling, authentication, decoding, framebuffer state, and session logic. |
| [`src/tight.rs`](src/tight.rs) | Tight encoding: the server's Fill, palette, JPEG, and zlib encoder and the client decoder. |
| [`src/main.rs`](src/main.rs) | Native application, connection and session loops, input handling, and pointer lock. |
| [`src/window.rs`](src/window.rs) | winit event loop, wgpu textures and surfaces, and synchronized or immediate presentation. |
| [`src/presentation.rs`](src/presentation.rs) | Platform-neutral incremental frame mailbox and bounded frame-pacing statistics. |
| [`src/session_render.rs`](src/session_render.rs) | Dedicated session render worker, separate from input and protocol decoding. |
| [`src/ui.rs`](src/ui.rs) | Connect, Server, Web, Work, Network, Firewall, and Service tabs and in-session settings UI. |
| [`src/session_audio.rs`](src/session_audio.rs) | The viewer's speakers and microphone during a session. |
| [`src/host_audio.rs`](src/host_audio.rs) | A Windows host's sound capture and virtual audio cable. |
| [`src/audio_hub.rs`](src/audio_hub.rs) | The sound the server passes between a host and its viewers. |
| [`src/audio_device.rs`](src/audio_device.rs) | Audio device streams, converted to and from the session's format. |
| [`src/helpers.rs`](src/helpers.rs) | Windows helper forms, script resolution, bounded background execution, and reports. |
| [`src/settings.rs`](src/settings.rs) | Saved connection details and platform-specific password storage. |
| [`src/desktop_host.rs`](src/desktop_host.rs) | Platform-neutral server host logic: input ownership, Windows and macOS key mapping, capture and pointer geometry, frame hand-off, and cursor compositing. |
| [`src/windows_server.rs`](src/windows_server.rs) | Windows Desktop Duplication capture and remote keyboard/mouse injection for the Server tab and `--serve`. |
| [`src/windows_server/app_window.rs`](src/windows_server/app_window.rs) | Lists, captures, and checks input for one app window on Windows hosts. |
| [`src/app_windows.rs`](src/app_windows.rs) | Platform-neutral rules for a served app window: window numbers, drags, held buttons, resize pacing, and the pictures viewers choose from. |
| [`src/window_offer.rs`](src/window_offer.rs) | What the server tells viewers about the host's app windows, and the pictures they asked for. |
| [`src/window_picker.rs`](src/window_picker.rs) | The viewer's APPS tab, which shows the host's windows as a list or as cards with pictures, and its notices. |
| [`src/windows_service.rs`](src/windows_service.rs) | The optional TopVNC Host service and its SYSTEM agent, which serve the Windows lock and sign-in screens. |
| [`src/host_service.rs`](src/host_service.rs) | The Service tab's status polling, install options taken from the Server tab, and port-conflict checks. |
| [`src/service_pipe.rs`](src/service_pipe.rs) | Administrator approval for the service installer and the private pipe that passes it the password. |
| [`src/macos_server.rs`](src/macos_server.rs) | macOS ScreenCaptureKit capture, Quartz keyboard/mouse injection, and pasteboard sync for the Server tab and `--serve`. |
| [`build.rs`](build.rs) | Weak-links ScreenCaptureKit so the app still starts on macOS releases older than 12.3. |
| [`examples/latency_bench.rs`](examples/latency_bench.rs) | End-to-end frame rate and latency benchmark over an emulated network link. |
| [`examples/framebuffer_bench.rs`](examples/framebuffer_bench.rs) | CPU framebuffer conversion comparison; excludes codecs, network, and display. |
| [`examples/frame_pacing_bench.rs`](examples/frame_pacing_bench.rs) | Coherent-frame handoff under fast producers and stalled consumers; excludes network and GPU. |
| [`tools/screen_latency.swift`](tools/screen_latency.swift) | macOS tool that measures the time until benchmark frames are displayed in a viewer window. |
| [`specs/004-vnc-server/spec.md`](specs/004-vnc-server/spec.md) | Server scope, security behavior, and limitations. |
| [`specs/`](specs/) | Feature scope and acceptance criteria. |
| [`crates/topvnc-rfb`](crates/topvnc-rfb) | Client RFB protocol without sockets or UI, shared by the native and browser viewers. |
| [`crates/topvnc-net`](crates/topvnc-net) | The few socket system calls the safe crates cannot make, such as waking a Windows reader thread when the server closes a client. |
| [`.github/workflows/ci.yml`](.github/workflows/ci.yml) | Formatting, Clippy, and tests on Windows and Ubuntu, plus the WebAssembly browser client and Worker. macOS is checked locally, not in CI. |
| [`crates/topvnc-web`](crates/topvnc-web) and [`web/`](web/) | Browser client: Rust/WASM session and the page. |
| [`crates/topvnc-web-gateway`](crates/topvnc-web-gateway) | Host gateway between the encrypted browser channel and `topvnc --serve`. |
| [`gateway/cloudflare/worker`](gateway/cloudflare/worker) | Cloudflare Worker that serves the page and forwards `/ws` into the private tunnel. |

The native frontend uses TLS over TCP and a native window; legacy plaintext requires explicit opt-in. Browsers cannot open raw VNC TCP sockets, so the browser client reaches the host over a WebSocket through Cloudflare and the host gateway; see [Phone and browser access](#phone-and-browser-access-experimental).

The project uses [GitHub Spec Kit](https://github.com/github/spec-kit) with Codex integration. Workflows live in `.agents/skills/`; templates and PowerShell scripts live in `.specify/`.

For contributions, read [AGENTS.md](AGENTS.md), record scope and acceptance criteria before large features, and run the checks above. Include the client OS, server software, encoding, and reproduction steps in bug reports. Measure latency, frame pacing, CPU, and memory use before claiming performance improvements.

## Roadmap

- Validate the Windows host and viewer live, including relative mouse motion and side buttons in games.
- Validate unplugging monitors on live hardware, and the host service's lock, unlock, and sign-in transitions.
- Measure input-to-display latency with live capture.
- Validate remote control of a single app window, and measure it against streaming the whole display.
- Add hardware H.264/HEVC video (VideoToolbox, Media Foundation or NVENC) to cut bandwidth on Wi-Fi and at 120 Hz.
- Consider UDP transport with forward error correction for Wi-Fi.
- Validate macOS unlock transitions and full remote control against live servers, and the Linux viewer.
- Validate copy and paste live on every platform. Add remote desktop resizing, layout-independent key codes, and a client-drawn cursor.
- Expand authentication and transport security options.
- Finish validating the browser client: background return on iPhone, two-hour sessions, and Worker CPU within the Free plan.
