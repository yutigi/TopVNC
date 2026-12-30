# Browser access through a free workers.dev URL

Use TopVNC from your phone's browser to control your own computer, over the
internet, without opening a port, buying a domain, or installing a VPN on the
phone. Everything runs on Cloudflare's free plans. It is meant for one owner
and one host computer, with one browser session at a time.

**Status (2026-11-01).** The client, gateway, and Worker pass their local
tests. On 2026-10-31 the owner controlled a Windows desktop from iPhone Safari
over the live Cloudflare route: display, pointer, tap clicks, scrolling, pinch
zoom, on-screen typing, toolbar keys, and disconnect/reconnect. Returning from
the background and the two-hour soak are not validated yet, and Worker CPU is
an open **risk** on the Free plan (see [Free-plan Worker CPU](#free-plan-worker-cpu)).
See [Platform status](#platform-status).

**This runbook has not been run end to end.** The live deployment was built
step by step during the Phase 0 probe, under the probe's names, and then
switched to the production client. On 2026-11-01 each step below was checked
against the repository and the current tools, locally and with Wrangler dry
runs, without changing the Cloudflare account. Every step carries a
**Verified** note saying how. [Runbook verification](#runbook-verification)
lists what still needs a live run by the owner.

- [How it works](#how-it-works)
- [Before you start](#before-you-start)
- [One-time setup](#one-time-setup) (about 30 minutes)
- [Manual deployment](#manual-deployment)
- [Pair your phone](#pair-your-phone) (once per browser)
- [Each session](#each-session)
- [Troubleshooting](#troubleshooting)
- [Runbook verification](#runbook-verification)

## How it works

Four programs take part. Three of them run on the host computer, either in
three console windows or from TopVNC's **WEB** tab
([Each session](#each-session)):

| Program | Runs on | What it does |
| --- | --- | --- |
| `topvnc --serve` | Host | Captures the desktop and takes input. Listens only on `127.0.0.1:5900`, with a VNC password, as explicit plain RFB (`--unencrypted`): the gateway's encrypted channel protects it, and it never leaves loopback. |
| `topvnc-web-gateway` | Host | Decrypts the browser's traffic and passes it to `topvnc --serve`. Listens only on `127.0.0.1:6080`. |
| `cloudflared` | Host | Opens an **outgoing** private tunnel to Cloudflare, so nothing on the host is exposed to the internet. |
| The Worker | Cloudflare | Serves the web page at `https://<name>.<subdomain>.workers.dev` and forwards its connection into the tunnel. |

```text
Phone browser ── HTTPS ──> <name>.<subdomain>.workers.dev   Cloudflare Access: only your email
                             ├─ /, /app.js, …   the web page (web/dist)
                             └─ /ws             the Worker forwards into the private tunnel
                                      ▼
                       cloudflared ── 127.0.0.1:6080 ── topvnc-web-gateway
                                                          │ end-to-end decryption
                                                          ▼ 127.0.0.1:5900
                                                    topvnc --serve (VNC password)
```

Three locks protect the session, and you meet each of them:

1. **Cloudflare Access sign-in.** Only your email address can open the page.
2. **Pairing.** The gateway accepts only browsers you have paired by scanning a
   QR code shown on the host's own screen. Cloudflare carries only encrypted
   data it cannot read. See [Pair your phone](#pair-your-phone).
3. **VNC password.** You type it in the page for every connection. It is sent
   inside the encrypted channel and never stored.

## Before you start

On the host computer (Windows is the tested host; the commands below are
PowerShell):

- **Rust** (stable), with the WebAssembly target:
  `rustup target add wasm32-unknown-unknown`
- **Node.js 22** with npm (checked with Node 22.18.0 and npm 11.6.0).
- **cloudflared**, on `PATH` or with its full path in the `CLOUDFLARED`
  environment variable. Do not install it as a Windows service; TopVNC starts
  it for you. It needs `tunnel run --token-file`, present in 2026.10.3, the
  version used live.
- A **Cloudflare account** with two-factor sign-in turned on.
- The **TopVNC repository**, built once with `cargo build --release`. Run every
  command below from the repository root unless a step says otherwise.

## One-time setup

You will collect a handful of values from Cloudflare and write them into two
local files that Git ignores. Nothing here is a password, but keep the files
on the host. This table is the checklist:

| Value | Where it comes from | `gateway/cloudflare/worker/wrangler.local.toml` | `gateway/cloudflare/gateway.local.toml` |
| --- | --- | --- | --- |
| Account ID | `npx wrangler whoami` (step 2) | `account_id` | |
| App URL | `https://<name>.<subdomain>.workers.dev` (step 3) | `APP_ORIGIN` | `app_origin` |
| Access team URL | `https://<team>.cloudflareaccess.com` (step 4) | `ACCESS_ISSUER` | `issuer` |
| Access AUD tag | The Access application (step 4) | `ACCESS_AUD` | `audience` |
| Your email | The Access allow rule (step 4) | `OWNER_EMAIL` | `owner_email` |
| VPC service ID | `wrangler vpc service create` (step 6) | `service_id` | |

The tunnel token (step 5) goes in its own file, not in either config.

### 1. Install the pinned build tools

The browser client's bindings must match the version in `Cargo.lock`. The
Worker is plain JavaScript and needs only Wrangler:

```powershell
# Repository root: bindings for the browser client.
cargo install wasm-bindgen-cli --version 0.2.128 --locked --root .tools

# Worker directory: Wrangler.
cd gateway/cloudflare/worker
npm ci
cd ../../..
```

The browser client's build refuses to run with a missing or different tool
and prints the `cargo install` command to fix it.

**Verified 2026-11-01, locally:** the version matches `Cargo.lock` (0.2.128);
the installed tool and both `npm ci` runs worked. The Worker was Rust
compiled to WebAssembly until 2026-11-01 and needed two more pinned tools;
see [Free-plan Worker CPU](#free-plan-worker-cpu).

### 2. Sign in to Cloudflare

```powershell
cd gateway/cloudflare/worker
npm run login      # opens the browser for Wrangler sign-in
npx wrangler whoami
cd ../../..
```

`whoami` prints your **account ID**. In the Cloudflare dashboard, check that
Workers is on the **Free** plan and that you have a **workers.dev subdomain**.
Turn on **Zero Trust** and choose its free plan. Never select a paid upgrade.

Wrangler's sign-in can lack permission to read billing or Access settings
(HTTP 403). That does not mean the services are missing; check them in the
dashboard instead.

**Verified:** `whoami` with Wrangler 4.155.0 on 2026-11-01. Workers Free and
Zero Trust Free were confirmed in the dashboard by the owner on 2026-10-30.

### 3. Create the two config files

```powershell
Copy-Item gateway/cloudflare/worker/wrangler.example.toml gateway/cloudflare/worker/wrangler.local.toml
Copy-Item gateway/cloudflare/gateway.example.toml gateway/cloudflare/gateway.local.toml
```

In `wrangler.local.toml`, `name = "topvnc"` decides your **app URL**:
`https://topvnc.<your-subdomain>.workers.dev`. Choose the name now and do not
change it later, because the Access application protects that exact address.
Fill in `account_id` (Wrangler file only) and the app URL (both files); the
other values come in the next steps. Replace every placeholder: the gateway
refuses to start unless `app_origin` is an exact, lowercase
`https://….workers.dev` origin with no trailing slash.

**Verified 2026-11-01, locally:** every key in the two example files is one
the Worker (`APP_ORIGIN`, `ACCESS_ISSUER`, `ACCESS_AUD`, `OWNER_EMAIL`,
`UPSTREAM_URL`, binding `HOST_NET`) or the gateway reads. The Worker uses no
secrets, so there is no `wrangler secret put` step.

### 4. Protect the URL with Cloudflare Access

In the Zero Trust dashboard, add an **Access application** for the exact
hostname `topvnc.<your-subdomain>.workers.dev` (a self-hosted,
hostname-based application):

- one **Allow** policy that includes only your exact email address;
- no Bypass policy, and preview URLs off.

Do not use the "Cloudflare Access" toggle on the Worker's own settings page
instead: that option currently rejects the WebSocket connection the page needs
([Cloudflare Access for Workers](https://developers.cloudflare.com/workers/configuration/cloudflare-access/)).

Then copy two values into both config files:

- the **team URL**, `https://<team>.cloudflareaccess.com`, as the issuer;
- the application's **AUD tag**, as the audience.

Also set your email in both files. These values identify the application;
they are not login secrets.

**Verified live by the owner, 2026-10-30,** for the Phase 0 hostname: the
application with one exact-email Allow rule and a six-hour session saved in
the dashboard. Rechecked 2026-11-01 without signing in: `/` and `/ws` on the
deployed hostname both answer 302 to the team's Access login. A signed-in
wrong email has not been tried.

### 5. Create the private tunnel

In the Zero Trust dashboard, create a **Cloudflare Tunnel** (cloudflared type)
for Workers VPC. Do **not** add a public hostname to it
([Workers VPC tunnel setup](https://developers.cloudflare.com/workers-vpc/configuration/tunnel/)).

1. Note the **tunnel ID**. `npx wrangler tunnel list` (experimental, read
   only) also shows it, with the tunnel's status. `cloudflared tunnel list`
   does not work for a tunnel made in the dashboard unless you also ran
   `cloudflared tunnel login`, which this setup does not need.
2. The dashboard shows an install command that ends with a long token. Copy
   only the token into `gateway/cloudflare/tunnel-token.txt`. That is
   where `cargo web-tunnel` looks for it. Do not run the install command.
   If you already set up the Phase 0 probe, move its
   `gateway/cloudflare/spike/tunnel-token.txt` there instead.
3. Restrict the file to your account:

   ```powershell
   icacls gateway/cloudflare/tunnel-token.txt /inheritance:r /grant:r "$($env:USERNAME):F" "SYSTEM:F"
   ```

The token lets anyone run your tunnel's connector. Keep it out of chats,
screenshots, and the browser.

The connector needs outbound UDP port 7844 (QUIC). Nothing inbound is opened.

**Verified live, 2026-10-30,** as the Phase 0 tunnel, created in the dashboard
and run from `gateway/cloudflare/spike/tunnel-token.txt` with `cargo tunnel`.
`cargo web-tunnel` and the `gateway/cloudflare/tunnel-token.txt` path have
been checked only locally (2026-11-01): without the file it stops with
`gateway/cloudflare/tunnel-token.txt not found`, before starting
cloudflared.

### 6. Point a VPC service at the gateway

From `gateway/cloudflare/worker`, with your tunnel ID:

```powershell
npx wrangler vpc service create topvnc --type http --tunnel-id YOUR_TUNNEL_ID --ipv4 127.0.0.1 --http-port 6080
```

Copy the **service ID** it prints into `service_id` in `wrangler.local.toml`.
This is the only place the Worker can send traffic: the gateway on the host's
loopback port 6080. If your sign-in reaches more than one Cloudflare
account, Wrangler asks which to use.

If you already set up the Phase 0 probe, do not create a second service:
`npx wrangler vpc service list` shows the existing one (`topvnc-spike`), and
its ID goes in `service_id`.

**Verified:** the flags against `wrangler vpc service create --help` in
Wrangler 4.155.0 (2026-11-01). The same command, named `topvnc-spike`, created
the live service on 2026-10-30; `vpc service list` shows it as HTTP, port
6080, host 127.0.0.1.

### 7. Create the host key

```powershell
cargo run --release -p topvnc-web-gateway --bin topvnc-web-gateway -- --init-host-key gateway/cloudflare/gateway.local.toml
icacls gateway/cloudflare/host.key /inheritance:r /grant:r "$($env:USERNAME):F" "SYSTEM:F"
```

It prints the **host key fingerprint**, such as `a1d1-…`. Your phone shows the
same fingerprint when it pairs. The command refuses to replace an existing
key. Never copy `host.key` off the host. The key file paths in
`gateway.local.toml` are relative to that file.

**Verified 2026-11-01, locally,** with a scratch copy of the config: the key
was created, a second run refused to replace it, and `icacls` left only the
user and SYSTEM. (`--bin` is required: without it, `cargo run` stops because
the package has two programs.)

If you already ran the Phase 0 probe, you can skip this step and keep its key
and paired browsers instead: set `host_key_file = "spike/host.key"` and
`browser_keys_file = "spike/browsers.txt"` in `gateway.local.toml`, and keep
the probe's Worker `name`.

### 8. Build, test, and deploy

Optional [Cloudflare setup helpers](../scripts/cloudflare/README.md) provide
read-only account listings, Access redirect probes, and Wrangler wrappers.

```powershell
# Repository root; see Manual deployment below for details and --config.
npm --prefix gateway/cloudflare/worker run deploy:check  # tests, build and dry run
npm --prefix gateway/cloudflare/worker run deploy        # checks, then publishes main
```

**Check:** open the app URL in a private browser window. Cloudflare's Access
sign-in page should appear. If the TopVNC page appears without a sign-in, stop
and fix the Access application before going further.

`compatibility_date` must not be later than today in UTC; Cloudflare rejected
a future date during the first live deploy (API error 10021).

**Verified:** on 2026-11-01, locally, everything before `npm run deploy`:
`npm ci`, `npm test` (9 pass), `npm run build`, `npm run test:wasm` (2 pass),
and `npm run deploy:check` with the owner's config, plus
`npx wrangler deploy --dry-run --config wrangler.example.toml`. Both dry runs
read 6 assets and list the `HOST_NET` VPC binding and the five variables.
With the JavaScript Worker, `deploy:check` also runs the Worker's tests
(17 pass) and the upload is 14.01 KiB (4.71 KiB gzip); the Rust Worker's was
649.51 KiB. `npm run deploy` itself last ran live on 2026-10-31 (versions
`9e792e97` and `31ffb4b5`), with the Rust Worker and the Phase 0 Worker name.

## Automatic deployment

Each push to `main`, including merged pull requests, runs CI. After the
format, Rust, browser UI and Worker checks pass, GitHub Actions deploys the
Worker and the browser assets built and tested for that commit. Run **CI**
manually on `main` to retry a deployment. The deploy job confirms that
`main` still points to that commit, runs a Wrangler dry run, and checks
anonymous Access redirects before and after publishing.

Configure the `cloudflare-production` GitHub environment to allow deployments
from the `main` branch. Add these environment secrets:

- `CLOUDFLARE_API_TOKEN` is a Cloudflare Workers deployment token scoped to the
  production account.
- `CLOUDFLARE_WRANGLER_CONFIG` is the existing Worker configuration as JSON,
  including the account ID, Worker name, Access settings, and private VPC
  bindings. Keep the secret in sync when adding or changing machines.

## Manual deployment

Use the local helper to validate a branch or publish with your existing
Wrangler sign-in and ignored local configuration.

From the repository root:

```powershell
# Validate any branch, build the client and dry-run the Worker. Publishes nothing.
npm --prefix gateway/cloudflare/worker run deploy:check

# After you merge the PR, switch to a clean, up-to-date main checkout.
git switch main
git pull --ff-only
npm --prefix gateway/cloudflare/worker run deploy
```

In a linked worktree, use the checkout that owns `main`. The helper refuses to
publish a feature branch, detached HEAD, dirty checkout, or a commit that differs
from the current remote `origin/main`. It rechecks immediately before uploading.
Use `deploy:check` for an unmerged branch; it never uploads or deploys a version.

The helper installs pinned npm dependencies, adds the WASM target, installs the
matching wasm-bindgen CLI under `.tools` when missing, runs the Cargo
format/test/Clippy gates, web tests, production build, WASM tests and Worker
tests, then performs a Wrangler dry run. Publishing runs those same checks,
records the source commit in the version message, and verifies unauthenticated
Access redirects on `/` and `/ws` before and after upload. The existing host,
tunnel and VPC service need no change. No local preview server is started.
Rust/rustup, Node/npm and Git must already be installed. The first run may take
longer while it installs the pinned tools. `CARGO_TARGET_DIR` can reuse an
existing build cache.

### Configuration and sign-in

The default input is `gateway/cloudflare/worker/wrangler.local.toml`, populated
with the **existing** app's values from [One-time setup](#one-time-setup).
To read an existing configuration from another checkout without changing it:

```powershell
npm --prefix gateway/cloudflare/worker run deploy:check -- --config "D:/path/to/existing/wrangler.local.toml"
npm --prefix gateway/cloudflare/worker run deploy -- --config "D:/path/to/existing/wrangler.local.toml"
```

Pass an absolute path. The helper always deploys the **current checkout's**
Worker code and freshly built web assets, even if the configuration comes from
elsewhere. It preserves the Worker name, app origin, account, compatibility
date, Access values and private VPC service; it disables previews and strips
custom build commands, public routes and unrelated resources. For
[multiple machines](#multiple-machines-on-one-website) it keeps `HOSTS_JSON`,
an optional `LEGACY_HOST_ID` and one VPC service per registry binding, and
refuses a registry the Worker would reject or whose upstreams are not
`http://127.0.0.1:6080/ws`. It always routes `/ws`, `/ws/*` and `/api/hosts`
to the Worker. Account values
are written to an ignored temporary file under the Worker's `.wrangler/`, then
removed on completion or failure. Informational binding summaries are suppressed
to keep personal values out of terminal output.

For the existing deployment, keep the Worker name `topvnc-connection-spike`
and its current workers.dev origin. Do not rename the Worker or change the
Access/VPC values to resolve a failed check. The script verifies that the input
describes a workers.dev app with a valid Access policy and one private service;
the checks before and after upload require anonymous requests to `/`,
`/api/hosts`, and every configured WebSocket route (`/ws` for a single host,
`/ws/<id>` for a registry) to redirect to that configured Access team. A failed
route stops the workflow. It does not provision an Access application.

If sign-in has expired:

```powershell
npm --prefix gateway/cloudflare/worker run login
npm --prefix gateway/cloudflare/worker run whoami
```

An already configured `CLOUDFLARE_API_TOKEN` can also authenticate Wrangler.
The helper does not create, print or upload tokens. Keep account 2FA enabled
and keep the local configuration out of Git. Anyone who can replace the served
browser client can capture future sessions, so deploy only source you trust.

### Verification and rollback

A successful run prints the deployed commit and app URL. On the phone, sign in
and check display, typing, simultaneous controls and reconnect with the host
running. The automated redirect check verifies edge protection; it does not
exercise a paired device session.

If a post-upload Access check fails, the command exits unsuccessfully even
though the upload has happened. It does not automatically undo that upload.
Inspect the exact-hostname Access application and restore the previous Worker
version if needed; never bypass Access to make a check pass.

For an emergency rollback, use Cloudflare **Workers & Pages → your existing
Worker → Deployments**, or run these from `gateway/cloudflare/worker` with the
existing local configuration and sign-in:

```powershell
npx --no-install wrangler deployments list --config wrangler.local.toml
npx --no-install wrangler rollback VERSION_ID --config wrangler.local.toml
```

Then revert the faulty change through a PR and manually deploy the updated main
commit. See [Cloudflare rollbacks](https://developers.cloudflare.com/workers/configuration/versions-and-deployments/rollbacks/).

Rolling back from a [multi-machine registry](#multiple-machines-on-one-website)
to a single-host version restores `/ws` and the v1 pairing slot. Browsers
migrated through `LEGACY_HOST_ID` stay paired, because migration keeps the v1
original. Pairings made for other machines are kept but unused until you
roll forward. A browser that forgot its old pairing must pair again.

## Pair your phone

Pairing introduces one browser to your host, once. The host shows a QR code;
scanning it gives the phone the host's public key and lets the host enroll a
new key that the browser creates. Afterwards the gateway accepts only enrolled
browsers (up to eight), and the phone refuses any host whose key has changed.
A QR code works once, for ten minutes. It must be shown only on the host's own
screen: never send the link through chat or email.

1. Start the server and the tunnel as in [Each session](#each-session), steps
   1 and 2.
2. In a third console, start the gateway **with a pairing code**:

   ```powershell
   cargo web-pair
   ```

   It prints the host key fingerprint, a QR code, and the link. Maximize the
   window so the QR code does not wrap.

   With the WEB tab instead of consoles, press **Pair a browser**. TopVNC
   draws the QR code, the fingerprint, and the minutes left in its own window,
   and removes the code when a browser enrolls, after ten minutes, or on
   **Cancel pairing**. The link is never shown as text. Pairing this way does
   not restart the gateway, so a connected phone stays connected.
3. On the phone, open the app URL and **finish the Access sign-in first**.
   The sign-in redirect loses the pairing part of the link, so scanning before
   signing in leaves the page at "Not paired".
4. Scan the QR code with the phone's camera and open the link. The page shows
   `Pairing invite for host …`. Check that this fingerprint matches the one in
   the gateway console.
5. Press **Connect** and enter the VNC password. The page says the browser is
   enrolled, and the console prints `enrolled browser key …`.

From now on, start the gateway with `cargo web-gateway` (no QR code). To pair
another browser, run `cargo web-pair` again.

**Verified:** pairing through **Connect** with the production gateway, in Edge
on the local test harness (2026-10-31). On the live route the owner's iPhone
was paired by the Phase 0 probe's `cargo pair`, whose keys the production
gateway reuses; the sign-in-before-scanning rule above comes from that live
run. `cargo web-pair` has not yet paired a browser over the live route.

## Each session

### From the WEB tab

TopVNC can run all three programs itself. Build the gateway next to TopVNC
once, with the same profile you run TopVNC with:

```powershell
cargo build --release -p topvnc-web-gateway
cargo run --release
```

On the **WEB** tab, type the VNC password and press **Start browser access**.
The Server, Tunnel, and Gateway rows turn **Ready** in that order, on the same
ready signals as the console table below. TopVNC serves this desktop as plain
RFB on the gateway's `rfb_target` (loopback) with your password, using the
Server tab's display, size, mouse, and priority choices; it never uses All
networks or no password, and `--unencrypted` is not needed on the command
line. It runs cloudflared and the gateway without console windows; click a
row to see its recent output. **Stop browser access**, or closing TopVNC, ends
all three. On Windows the children are tied to TopVNC, so they also end if
TopVNC crashes or is killed.

The Server tab and the WEB tab can serve at the same time. They share one
desktop capture, and each tab has its own listener: the Server tab's (for
example TLS on All networks) for native viewers, and the WEB tab's plain,
password-protected loopback listener for the gateway. Whichever tab starts
first starts the server; the other adds its listener, and stopping one tab
leaves the other serving. The display, size, mouse, and priority stay as the
first tab started them. If the Server tab listens on `rfb_target` itself, the
WEB tab shares that listener only when it is plain RFB with the same password;
otherwise it asks you to give the Server tab another port. See
[`specs/019-server-and-web-together/spec.md`](../specs/019-server-and-web-together/spec.md).
Before starting anything, the tab checks
`gateway.local.toml` with the gateway's own rules, the token file, the host
key, the gateway program, and cloudflared, and names the setup step that
fixes the first problem it finds.

**Verified 2026-11-04, locally only:** the start and stop order, time limits,
failures, server reuse rules, pairing, and output handling with simulated
programs; the gateway's supervised mode with the real gateway binary; and
child shutdown when the parent process is killed. The WEB tab has not yet
carried a live browser session.

### From three consoles

Open three console windows at the repository root and watch them yourself.
Start them in this order:

| Window | Command | Ready when it prints |
| --- | --- | --- |
| 1. Server | `cargo run --release -- --serve 127.0.0.1:5900 --unencrypted` | asks `VNC server password:`, then prints `Serving … on 127.0.0.1:5900.` |
| 2. Tunnel | `cargo web-tunnel` | `Registered tunnel connection` |
| 3. Gateway | `cargo web-gateway` | `Gateway listening on 127.0.0.1:6080 for the RFB server at 127.0.0.1:5900` |

`--unencrypted` is required: native hosting otherwise demands TLS
certificates, which the browser client does not speak, and stops with
`TLS hosting needs --tls-cert CERT.pem and --tls-key KEY.pem`. It is safe
here only because the server stays on loopback and the browser's traffic
reaches it through the gateway's end-to-end encrypted channel. Never combine
it with `0.0.0.0` or another address, and never add `--allow-insecure`: the
browser client refuses a server without a password.

You can also start the server from the **Server** tab instead of window 1:
launch TopVNC with `cargo run --release -- --unencrypted`, keep the tab on
`127.0.0.1:5900` (do not choose **All networks**), and set a password.

**Verified:** windows 1 and 3 ran live on 2026-10-31, before native TLS
became the default, so window 1 was then plain `--serve`; the `--unencrypted`
form has not yet carried a live browser session. Window 2 was the Phase 0
`cargo tunnel` with the same cloudflared arguments. On 2026-11-01, locally:
plain `--serve` stops with the TLS error above, and `cargo web-gateway`'s
program printed the ready line with a scratch config.

On the phone, open the app URL, sign in if asked, press **Connect**, and
enter the VNC password. Disconnect from the ☰ menu. When you are done, press
Ctrl+C in all three windows.

## Multiple machines on one website

Use one Access-protected app origin with a static registry of up to 32 machines.
Start from [`wrangler.multi-host.example.toml`](../gateway/cloudflare/worker/wrangler.multi-host.example.toml)
for the shared Worker. Each host still runs its own TopVNC server, loopback
gateway, and private tunnel. Configure the same `APP_ORIGIN`, Access issuer,
audience, and owner email on all of them. Keep the hostname-based Access
application covering the entire website, including `/api/hosts` and `/ws/*`.

Repeat setup steps 5-7 **on each machine**. Create a separate tunnel and VPC
service per machine. Never copy a tunnel token, host private key, or browser
enrollment file from another machine. The loopback ports may be identical on
different machines; the VPC service binding selects which machine receives
the request.

For example, fill in these associations in the shared Worker configuration:

| Machine ID | Label | Binding | VPC service | Gateway upstream |
| --- | --- | --- | --- | --- |
| `gaming-pc` | Gaming PC | `GAMING_NET` | Service attached to Gaming PC's tunnel | `http://127.0.0.1:6080/ws` |
| `office-pc` | Office PC | `OFFICE_NET` | Service attached to Office PC's tunnel | `http://127.0.0.1:6080/ws` |

`HOSTS_JSON` contains those IDs, names, binding names, and upstreams, as in the
example. Each `[[vpc_services]]` entry supplies that binding's actual
`service_id`. Use stable IDs: 1-48 lowercase ASCII letters, digits, or hyphens,
starting with a letter or digit. Names may be up to 80 characters. IDs are the
browser pairing namespace; do not reuse an ID for a different machine.
`HOSTS_JSON` replaces legacy routing: `/ws` has no implicit default in this
mode. Keep `run_worker_first = ["/ws", "/ws/*", "/api/hosts"]`.

On Gaming PC, add this to `gateway/cloudflare/gateway.local.toml`:

```toml
app_origin = "https://topvnc.YOUR_SUBDOMAIN.workers.dev"
host_id = "gaming-pc"
```

Set `host_id = "office-pc"` on Office PC instead. Keep `listen` at
`127.0.0.1:6080` and `rfb_target` at `127.0.0.1:5900` on each host unless its
local ports differ. Both stay loopback-only. The native **WEB** tab accepts
this field and generates the same machine-specific QR links as `cargo web-pair`.
**Copy app URL** still opens the shared website; select the machine there.

Build and validate locally using the commands below before the owner deploys
the Worker. This implementation does not create cloud resources or deploy them.

```powershell
npm --prefix gateway/cloudflare/worker test
npm --prefix web test
npm --prefix web run build
npm --prefix web run test:wasm
```

**Pair each machine separately.** Sign in on the shared site, open pairing
on the intended host, and scan its QR code. Its link is
`https://<app>/?host=gaming-pc#pair=<one-time-invite>`: the machine ID is public;
the invite remains in the fragment and is removed from history immediately.
The browser selects Gaming PC and asks you to compare its fingerprint before
connecting. It saves a distinct browser key only after the encrypted host
acknowledges enrollment. A QR link for an unknown ID or an old link lacking
`?host=` is rejected in registry mode. Update/restart that gateway and make a
new invite. A link with a changed pinned key cannot replace the old pairing:
select that machine, **Forget pairing**, then scan and verify its new invite.

**Keep the old single-host pairing deliberately.** If Gaming PC is exactly
the old deployment's host identity, set `LEGACY_HOST_ID = "gaming-pc"` in the
Worker's `[vars]`. On the next load, the browser copies its v1 pairing into
Gaming PC's slot and keeps the original, so a
[rollback](#verification-and-rollback) to the single-host Worker still finds
it. Forgetting Gaming PC's pairing also removes the v1 pairing, even when
Gaming PC holds a different one, so the next load cannot restore it. Existing scoped keys
are never overwritten by this migration. Without this setting, legacy keys
are left untouched and each machine must be paired separately. While a v1
pairing is unused (no `LEGACY_HOST_ID`, or Gaming PC already holds a
different pairing), the page shows **Forget old pairing** so you can remove
it after pairing again. Keep it if you may return to the single-host Worker.
Leave `LEGACY_HOST_ID` set while browsers still need migration. To retain the old behavior
entirely, omit `HOSTS_JSON` and `host_id`, and keep `HOST_NET` / `UPSTREAM_URL`:
the page uses `/ws` and the original pairing slot.

**Switch control.** Choose a machine on the connection page or under
**☰ → Switch machine** while connected. Switching releases held inputs,
exits pointer lock, closes the old session, clears its image and password,
and returns to the connection page. Press **Connect** and enter that machine's
VNC password. Passwords are never saved or reused across machines. Forgetting
one pairing does not change the others or revoke the host's enrollment.

**Add or remove a machine.** Provision its own tunnel, gateway, and identity;
add its registry and service-binding entries; deploy the updated Worker when
ready. Reload the browser to refresh the list, then pair it. To remove one,
remove both entries. Removing a registry entry prevents future upgrades;
stop its gateway to end an already established session. Changing a label
preserves pairing because the ID remains the same.

**An offline machine** still appears in the configured list. Its connection
fails with the private-gateway message; select another machine to continue.
There is no background health polling or automatic fallback to another host.
The protected `/api/hosts` response exposes only IDs, labels, and migration
policy. Worker routing rewrites `/ws/<id>` to that configured gateway's fixed
`/ws`; browser-provided destinations and query strings are rejected.

**Validation:** local automated routing, authentication, storage, invite and
session-lifecycle checks cover this mode. `npm --prefix web run test:integration`
(after the build) runs the actual page in a temporary headless Chromium profile
against a controlled session Worker; set `TOPVNC_TEST_BROWSER` if Chromium is
not found automatically. It covers UI switching and late messages, rather
than a live remote desktop. A two-machine live Cloudflare run,
mobile switching with held input, cold Worker CPU, and offline-tunnel recovery
still need owner/device validation. No new platform support or performance
improvement is claimed.

## Troubleshooting

| What you see | What to do |
| --- | --- |
| The TopVNC page opens without an Access sign-in | Stop. The Access application does not cover the exact app URL. Fix [step 4](#4-protect-the-url-with-cloudflare-access). |
| "Not paired" right after scanning | You scanned before signing in. Stay on the signed-in page and scan the same QR code again; it works until used or until ten minutes pass. |
| "The pairing invite expired or was already used" | Stop the gateway and run `cargo web-pair` for a new code. If you already paired, Safari may have reopened the old link: open the plain app URL instead. |
| "This browser is not enrolled on the host" | This browser was never paired, or its key was removed from the host. Pair it again. |
| "The private gateway is unavailable" | Window 2 or 3 is not running, or the tunnel has not printed `Registered tunnel connection` yet. |
| "TopVNC is not serving on the host" | Window 1 is not running, or listens on a different address than `rfb_target`. |
| "Another browser is connected" | Only one session runs at a time. Disconnect the other one, or wait about a minute if it was a phone that went to sleep. |
| "The pinned host key or the pairing secret does not match" | The host key changed. Pair this browser again, after checking the fingerprint. |
| "Your Cloudflare Access sign-in expired" | Reload the page and sign in. |
| The WEB tab says `topvnc-web-gateway is not built next to TopVNC` | Run `cargo build --release -p topvnc-web-gateway` (or without `--release` if you run a debug TopVNC). |
| The WEB tab names a setup step | Fix that step of [One-time setup](#one-time-setup), then press **Start browser access** again. |
| A WEB tab row shows **Failed** | Click the row to see the program's last output. Nothing restarts by itself; press **Stop browser access**, fix the cause, and start again. |
| `cargo web-tunnel` says the token file is not found | Save the token in `gateway/cloudflare/tunnel-token.txt` ([step 5](#5-create-the-private-tunnel)). |
| `cargo web-tunnel` says `cloudflared` is not found | Install cloudflared, or set `CLOUDFLARED` to its full path. |
| Window 1 stops with `TLS hosting needs --tls-cert CERT.pem and --tls-key KEY.pem` | Add `--unencrypted` and keep the address `127.0.0.1:5900` ([Each session](#each-session)). |
| The gateway stops with `app origin must be an exact HTTPS workers.dev origin` | `app_origin` in `gateway.local.toml` still holds a placeholder, has uppercase letters, or ends with `/`. |
| `cargo run` says it `could not determine which binary to run` | Add `--bin topvnc-web-gateway`, as in [step 7](#7-create-the-host-key). |
| Connect fails right after a deploy or a long idle period | Possibly the [cold-start CPU risk](#free-plan-worker-cpu). Press **Connect** again, and look for `exceededCpu` in the Worker's analytics. |
| A build asks you to install a pinned tool | Run the `cargo install` command it prints, from the repository root ([step 1](#1-install-the-pinned-build-tools)). |
| The QR code does not scan | Maximize the console and use a dark background. |

The gateway console logs why each session ended (`relay closed: code=…` or
`session rejected: …`). An abrupt disconnect, such as the phone locking, can
appear as `1011` there.

## Free-plan Worker CPU

This is an **open risk, not a passed check.** Workers Free allows 10 ms of
CPU per invocation. `/ws` and `/ws/<id>` upgrades and `/api/hosts` metadata run
Worker code; the page's files are
served without it. No paid plan is assumed.

**Rust Worker, 2026-10-30 to 2026-10-31.** Workers analytics counted 88
upgrades with no errors and none marked `exceededCpu`. Warm upgrades used
about 1.6-4 ms. The 7 cold upgrades, where a fresh isolate fetches and parses
the Access signing keys, used 13.0-18.7 ms; the highest was the first upgrade
after a deploy. None was terminated, but Cloudflare does not promise that it
will not terminate them. If it does, that connection attempt fails.

**Why, measured locally on 2026-11-01** (Node 22.18.0 on the Ryzen 9 9950X3D
host, which is faster than Cloudflare's servers). The same key parse and
RS256 check as the Worker, compiled to WebAssembly, cost about 7.3 ms in a
fresh process: 3.3 ms to load and instantiate the module, 1.1 ms for the
first key parse, and 3.0 ms for the first signature check, most of it
compiling and warming the WebAssembly code. Warm, the check took 0.44 ms.

**JavaScript Worker, since 2026-11-01.** The Worker was rewritten in plain
JavaScript using WebCrypto, which runs in the runtime's native code. The
upload shrank from 649.51 KiB to 14.01 KiB. The same fresh-process
measurement is about 2.8 ms: 1.3 ms to import the module (mostly Node's
module loader), 0.6 ms for the key parse, and 0.9 ms for the signature
check. Deployed on 2026-11-01 (version `d2962aca`), its first three
upgrades, including the first token check in a fresh isolate, used 0.59 ms,
5.87 ms and 4.39 ms, with no errors. That is a small sample from one desktop
browser, so the risk stays open until the iPhone run and the two-hour soak
add more.

The JavaScript checks mirror `crates/topvnc-access`, and the private gateway
still repeats every check with that crate before it opens a session.
`gateway/cloudflare/worker/test/access-vectors.json` holds tokens signed by
the crate's fixtures; the crate's tests keep the file current, and the
Worker's tests must accept and reject the same tokens.

## Runbook verification

On 2026-11-01 each step was checked without changing the Cloudflare account:
local builds and tests, Wrangler dry runs, read-only listings, CLI help, and
the commands' local behavior. The live evidence is the Phase 0 setup
(2026-10-30) and the production client switch (2026-10-31), which used the
probe's Worker, tunnel, and VPC service names (`topvnc-connection-spike`,
`topvnc-spike`), not `topvnc`.

| Step | Checked 2026-11-01 | Live evidence | Still needs a live run |
| --- | --- | --- | --- |
| 1. Tools | Version matches `Cargo.lock`; `npm ci` in both directories | Used for the live deploys | |
| 2. Sign in | `wrangler whoami` (4.155.0) | Free plans confirmed in the dashboard, 2026-10-30 | |
| 3. Config files | Keys match what the Worker and gateway read; dry runs with both configs | Owner's files deployed, 2026-10-31 | |
| 4. Access | Unauthenticated `/` and `/ws` get 302 to Access | Application saved, 2026-10-30 | Sign in with a different email and confirm Access refuses it |
| 5. Tunnel | `cargo web-tunnel` stops cleanly without the token file; cloudflared 2026.10.3 has `--token-file` | Phase 0 tunnel and `cargo tunnel` | Token at `gateway/cloudflare/tunnel-token.txt` and `cargo web-tunnel` reaching `Registered tunnel connection` |
| 6. VPC service | Flags match `vpc service create --help`; `vpc service list` shows the live service | Created as `topvnc-spike`, 2026-10-30 | |
| 7. Host key | Created, refused to overwrite, and restricted in a scratch directory; `--bin` fix | Phase 0 key `a1d1-…`, made by the probe's CLI | |
| 8. Build and deploy | Everything up to and including `deploy:check`; JavaScript Worker dry run | `npm run deploy`, 2026-10-31 (Rust Worker) | Deploy the current branch, which has changed since, and read cold-upgrade CPU |
| Pair your phone | Pairing through **Connect** in the local harness (2026-10-31) | Phase 0 `cargo pair` | `cargo web-pair`, then pair a browser over the live route |
| Each session | Plain `--serve` fails without TLS; gateway ready line | Desktop control from iPhone Safari, 2026-10-31, with plain `--serve` | One session with `--serve 127.0.0.1:5900 --unencrypted`, `cargo web-tunnel`, and `cargo web-gateway` |

The owner's remaining live run, from the repository root in PowerShell:

```powershell
# Step 5: move the Phase 0 connector token to the production path.
Move-Item gateway/cloudflare/spike/tunnel-token.txt gateway/cloudflare/tunnel-token.txt
icacls gateway/cloudflare/tunnel-token.txt /inheritance:r /grant:r "$($env:USERNAME):F" "SYSTEM:F"

# Step 8: deploy the current branch.
cd gateway/cloudflare/worker
npm run deploy
cd ../../..

# Each session, one console window each.
cargo run --release -- --serve 127.0.0.1:5900 --unencrypted
cargo web-tunnel
cargo web-pair    # or cargo web-gateway for an already paired browser
```

Then, on the phone, sign in, pair if needed, and connect. Also try a
different email at the Access sign-in, and return to Safari from the
background. Afterwards, read the `/ws` CPU times in Workers analytics.

## Using the viewer

- **Trackpad mode** (default): drag one finger to move the pointer and tap to
  click. Tap, then touch again and drag, to hold the left button. Tap with two
  fingers to right-click and drag with two fingers to scroll. A drawn arrow
  shows where touch input aims.
- **Direct mode**: the pointer goes where you touch. Tap to click there, drag
  to hold the left button, and long-press to right-click.
- **Zoom**: pinch with two fingers in either mode, or on desktop browsers
  pinch the trackpad or use **Ctrl + mouse wheel**, up to **800×**. While
  zoomed, drag with two fingers, or **Ctrl + left drag** with a mouse, to pan;
  pixels turn sharp from 2 screen pixels per remote pixel. The toolbar's
  **Fit** shows the zoom (for example *Fit · 12×*); it or
  **Settings → Fit to screen** resets the view.
  Turn off **Settings → Zoom shortcuts** to send **Ctrl + wheel** and
  **Ctrl + left drag** to the remote app. Browsers that report trackpad pinch as
  Ctrl + wheel follow the same setting. Touchscreen pinch remains available.
  The browser saves this preference.
- **Windows key**: in fullscreen, Chrome and Edge let the page take the
  Windows key (Command on a Mac) through Keyboard Lock, so shortcuts such as
  **Win + Space** reach the host instead of this computer. Outside fullscreen,
  and in browsers without Keyboard Lock, the operating system keeps those
  shortcuts. **Win + L** and **Ctrl + Alt + Del** always stay with this
  computer. Turn off **Settings → Win key in fullscreen** to keep the Windows
  key on this computer. The browser saves this preference. Live validation is
  pending; see [spec 025](../specs/025-windows-key-shortcuts/spec.md).
- **Clipboard**: text copied on the host is put on this browser's clipboard, and
  **Ctrl + V** or **Cmd + V** sends this browser's text before the shortcut.
  Remember that a Windows host pastes with **Ctrl + V**: on a Mac, or on a phone,
  use **Settings → Send clipboard to host** first. The browser may ask for
  permission. Some browsers accept the host's text only after the next tap or
  key. Turn off **Settings → Share clipboard** to keep the clipboards separate;
  the browser saves this preference. Live validation is pending; see
  [spec 028](../specs/028-clipboard-sharing/spec.md).
- **Appearance** follows the accepted [mobile reference](../design/topvnc-mobile-wireframe/): paper surfaces, olive accents, rounded controls and locally bundled DM Sans / IBM Plex Mono fonts. At widths of at least 900 CSS pixels with a fine primary pointer and hover, desktop browsers use a full-width remote view below the header, with physical keyboard/mouse input, Fit, Fullscreen and settings. The entire touch deck, dock and FPS overlay are hidden regardless of saved layout. Coarse-pointer devices retain mobile controls, including landscape phones and wide touch tablets. The [separate desktop design](../design/topvnc-desktop-wireframe/) is a simulated prototype.
- **Session settings** stays in the header on desktop and mobile. It contains Display, Served size, Picture quality, fullscreen, Debug / Stats, encryption status and Disconnect. Display and served size appear only when advertised by the host; otherwise their unavailable explanations remain visible. While it is open, keys never reach the host; Escape closes it from anywhere on the page and returns focus to where it was, normally the remote screen, so hardware keys reach the host again. The desktop design Site includes clearly simulated equivalents and example diagnostic values.
- **Mobile thumb dock**: Keys / Type / Pointer / Enter stays in the same order across
  portrait and landscape, unless you save a different order in Customize.
  **Keys** groups Escape, Tab, one-shot modifiers and Backspace beside inverted-T
  arrows. Four pinned shortcuts default to Ctrl+C, Ctrl+V, Win and Fn; **Edit pinned
  keys** saves your choices. **Win** is a one-shot modifier like Ctrl, for chords
  such as Win+arrow. **Fn** opens function and navigation keys; if Fn is not
  pinned, **Fn keys** in the hint row opens them instead.
- **Type** opens TopVNC's custom keyboard by default. Each key is sent to the
  host as soon as you touch it; there is no draft or Insert step. Messages about
  the controls appear briefly over the remote view while Type or FPS hides the
  deck heading. Enter sends Return. Hold Backspace to erase repeatedly.
  Ctrl/Alt/Shift apply to the next key/chord; Shift labels match the next
  character. Ctrl/Alt shortcuts send keys instead of text. Hardware keys still
  use physical positions, including one-shot modifiers.
- **Languages**: tap the keyboard globe to cycle profiles; hold for 350 ms, slide
  to an entry and lift to choose. Lifting over the globe keeps the menu open;
  lifting outside cancels. Arrow keys and assistive activation open the same menu.
  **Manage languages** (or Edit) adds/removes profiles, favorites up to four, and
  edits three rows of 3–14 character keys (up to eight UTF-16 units per key).
  English, Thai, Chinese and Japanese are editable examples. Chinese/Japanese
  layouts type direct characters; there is no custom conversion dictionary.
- **Native input** focuses a real editable field. Committed Unicode/IME text is
  sent directly, once, after composition. The OS controls keyboard visibility
  and language switching. Custom modifier buttons are disabled in native Type.
- **Pointer** adds a separate drag pad and independently held left/right buttons;
  the screen keeps the trackpad/direct gestures above. **Fullscreen** is available
  in Settings, and in the wider header where the browser offers it.
- **Customize** saves up to eight custom chords or text snippets (200 UTF-16 units
  each), button order/size, optional custom-key visibility and separate portrait
  and landscape deck arrangements. Save a layout explicitly. Settings, Customize
  and the dock remain reachable. Preferences stay in this browser; if storage is
  blocked, edits last for the current page session. Legacy wireframe preferences
  migrate when present, without allowing old language visibility to hide modifiers.
- **FPS preset** in Customize changes Pointer to Play. Separate fingers can hold
  movement, sprint/crouch, fire/aim and actions while dragging the look zone.
  Remap keys, mirror the aiming hand and adjust sensitivity in Presets. Relative
  aiming follows host pointer-mode negotiation; game behavior needs device/host
  testing. Standard layouts, custom keys and language profiles are kept.
- **Mouse** (desktop browsers): absolute pointer, buttons, and wheel. Pointer
  Lock is used when the host asks for relative motion.
- **Menu**: picture quality, the host's served size and display (when
  offered), a statistics line (updates and frames drawn per second, Mbit/s,
  round trip through the host), and Disconnect.

Held keys and buttons are released on mode/source/orientation changes, focus
loss, hidden pages, disconnect and cancellation. Lost pointer capture releases
its held control. Leaving a native composition through a lifecycle interruption
cancels it; late IME events cannot replay text after reconnect. The custom draft
survives mode/source changes and is cleared on disconnect. Input while
disconnected is dropped, never replayed.

The mobile controls have Node interaction/model tests and an offline headless
Chromium check at 320×568, 390×844 and 844×390. The browser check runs the real app
with a fixture Worker, including emulated simultaneous touches; it does not test
an encrypted connection to a live host. Physical-device reach, Safari/other
browser rendering, OS keyboard visibility, device IMEs, game behavior and input
latency still need manual verification. No performance improvement is claimed.

To reproduce automated checks in `web/`, run `npm test`, `npm run build` and
`npm run test:wasm` (the build needs the pinned WASM tool described above).
`CARGO_TARGET_DIR` may point at a shared build cache. For the optional offline
browser check, set `TOPVNC_BROWSER` to a Chromium/Chrome executable and run
`npm run test:browser`. It starts no HTTP server and writes screenshots and its
temporary fixture/profile to ignored `web/build/mobile-qa/`.

## Interruptions

- iOS closes the connection when Safari goes to the background or the phone
  locks. On return, the page says it was disconnected; press **Reconnect** and
  enter the password again. (Seen with the Phase 0 probe on iOS 27.0.1; not
  yet confirmed with the production client.)
- A reconnect from the same enrolled browser replaces its own stale session at
  once. A different browser gets "Another browser is connected" until the
  active session ends.
- When the Access sign-in has expired, the page says so; reload it to sign in
  again. When the gateway, connector, or host is down, the page names that
  instead.
- Cloudflare can close WebSockets during its own maintenance. That is reported
  as a lost connection, not hidden.

## Rotation and revocation

- Revoke a browser: stop the gateway, delete its line from the browser keys
  file (`gateway/cloudflare/browsers.txt` by default), and restart. Forgetting
  the pairing in the browser does not remove it from the host.
- Rotate the host key: delete the host key file and run `--init-host-key`.
  Every browser must then pair again.
- Safari may delete a site's storage after seven days without a visit, unless
  the page was added to the Home Screen. The client then shows "Not paired":
  pair it again.

## Security model

- **Access** protects the exact workers.dev hostname with a hostname-based
  application that allows only the owner's email. The Worker and the gateway
  both verify the `Cf-Access-Jwt-Assertion` JWT: signature, issuer, audience,
  expiry, and owner email. A decoded or unverified token is never trusted.
- **Fixed destinations.** The Worker forwards legacy `/ws` to its one VPC
  service, or `/ws/<id>` to an explicitly configured registry entry. The
  gateway receives `/ws` and connects only to its loopback `rfb_target`.
  The browser can select a configured ID, never an arbitrary destination:
  query strings, unknown IDs, other origins, and non-binary upgrades are rejected.
- **End-to-end encryption** (Noise `XK_25519_ChaChaPoly_BLAKE2s`, `snow`) runs
  between the browser and the gateway on the host. The Worker, VPC, and Tunnel
  carry only ciphertext: RFB credentials, frames, input, and clipboard are
  never readable at Cloudflare. The browser pins the host key from a QR code
  read off the host's own screen. The gateway accepts only enrolled browser
  keys (at most eight). A changed host key, an unknown browser key, or a
  tampered, replayed, reordered, or dropped message closes the session. There
  is no plaintext fallback.
- **VNC password authentication** still runs inside the channel, between the
  browser and `topvnc --serve`. The browser client refuses a server that offers
  no password. The password is used once per connection and never stored.
- **Trust limit (accepted by the owner on 2026-10-30).** Cloudflare serves the
  page's JavaScript and WebAssembly. Cloudflare, or anyone who controls the
  owner's Cloudflare account or Worker deployment, could serve modified code
  that reads the session, the typed password, and the browser's stored key. The
  page cannot detect this. Keep account 2FA on and sign Wrangler out when not
  deploying.
- **Bounds.** Each WebSocket message carries one Noise message with up to
  16 KiB of plaintext. The browser accepts framebuffers up to 16,777,216 pixels
  and buffers at most one maximal rectangle plus 256 KiB of read-ahead. The
  gateway relays one 16 KiB read at a time, with a five-second write deadline,
  so a browser that stops reading is disconnected instead of buffered. Sessions
  last at most `max_session_seconds` (up to 7200) and end at the Access JWT's
  expiry. A browser that stops answering the gateway's pings for 60 s, as a
  sleeping phone does, is disconnected.
- **Logging.** The gateway logs close reasons, byte counts, and key
  fingerprints. It never logs JWTs, passwords, pixels, input, or clipboard data.

## Local test harness

To try the page without Cloudflare, build it (`npm run build` in `web/`), then
run `cargo run -p topvnc-web-gateway --features test-fixtures --example local_web`.
It serves the client at `http://127.0.0.1:8765`, standing in for the Cloudflare
edge with a test-signed Access JWT, and runs the real gateway and a
password-protected TopVNC server with a synthetic, animated scene. It prints a
pairing link, the test password, and the input the scene receives. It uses no
Cloudflare service and captures no desktop. Its signing key is public, so it
must stay on loopback.

## Platform status

| Path | Browser, device | Result |
| --- | --- | --- |
| Local harness, desktop client, Worker + OffscreenCanvas | Edge 156, Windows 11 | Pairing, VNC password, rendering, mouse, keyboard, wheel, served size, statistics, disconnect, reconnect, replacement, wrong password: passed (2026-10-31) |
| Local harness, page-thread fallback | Edge 156, Windows 11 (OffscreenCanvas removed) | Connect and render: passed (2026-10-31) |
| Live route, Phase 0 encrypted echo | iPhone, iOS 27.0.1, Safari; Edge 156 | Passed (2026-10-30); unenrolled browser rejected (2026-10-31) |
| Live route, desktop control of a Windows host | iPhone Safari | Owner-reported (2026-10-31): display, pointer, tap clicks, two-finger scroll, pinch zoom, on-screen typing, toolbar keys, disconnect and reconnect. Background return not confirmed; iOS version not recorded. Host ran plain `--serve`, before native TLS became the default; the page deployed then predates the 2026-10-31 restyle |
| Worker CPU within the Free plan's 10 ms | Workers analytics | **Not passed; open risk.** Warm upgrades about 1.6-4 ms; 7 of 88 upgrades, the cold ones, used 13.0-18.7 ms. None was terminated. See [Free-plan Worker CPU](#free-plan-worker-cpu) |
| WEB tab start, stop, and pairing | Windows 11 | Locally tested with simulated programs and the real gateway binary (2026-11-04); live route not run |
| This runbook, end to end on a fresh account | Any | Not run. Steps checked locally and by dry run on 2026-11-01; see [Runbook verification](#runbook-verification) |
| Two-hour soak, mobile link latency | iPhone Safari | Not tested |
| macOS or Linux host | Any | Not tested |
