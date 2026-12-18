// The page: pairing, sign-in, the viewer, and input. Protocol bytes never
// pass through here; the session (session.mjs) runs in a Worker when the
// browser can transfer the canvas to one, otherwise on this page.
// Cloudflare relays only ciphertext but serves this code, so it is trusted
// not to substitute it (see docs/cloudflare-gateway.md).

import init, { fingerprint, newBrowserKey, parseInvite, publicKey } from "./build/pkg/topvnc_web.js";
import { forgetPairing, inviteFromHash, loadPairing, savePairing, migratePairing, strandedLegacyPairing } from "./pairing-store.mjs";
import { fetchHosts, inviteTarget, invitePolicy, socketPath } from "./hosts.mjs";
import { SessionSlot } from "./session-slot.mjs";
import { TouchGestures } from "./gestures.mjs";
import { attachTextInput } from "./text-input.mjs";
import { View } from "./view.mjs";
import { createMobileControls } from "./mobile-controls.mjs";
import { createModals } from "./modal.mjs";
import { lockSystemKeys } from "./system-keys.mjs";
import { createClipboard } from "./clipboard.mjs";

const $ = (selector) => document.querySelector(selector);
const home = $("#home");
const identity = $("#identity");
const connectForm = $("#connect-form");
const connectButton = $("#connect");
const forgetButton = $("#forget");
const legacyPairing = $("#legacy-pairing");
const passwordForm = $("#password-form");
const passwordInput = $("#password");
const statusLine = $("#status");
const hostStatus = $("#host-status");
const log = $("#log");
const viewer = $("#viewer");
const screen = $("#screen");
let canvas = $("#canvas");
const cursor = $("#cursor");
const statsLine = $("#stats");
const toolbar = $("#toolbar");
const functionKeys = $("#function-keys");
const menu = $("#menu");
const keyboard = $("#keyboard");
const zoomShortcuts = $("#zoom-shortcuts");
const windowsKey = $("#windows-key");
const shareClipboard = $("#share-clipboard");
const sendClipboard = $("#send-clipboard");
const clipboardNote = $("#clipboard-note");

const BUTTON = { left: 1, middle: 2, right: 4, wheelUp: 8, wheelDown: 16, wheelLeft: 32, wheelRight: 64, back: 128, forward: 256 };
// KeyboardEvent.buttons bits, in order: left, right, middle, back, forward.
const DOM_BUTTONS = [BUTTON.left, BUTTON.right, BUTTON.middle, BUTTON.back, BUTTON.forward];
const CLOSE_HINTS = {
  "browser key is not enrolled": "This browser is not enrolled on the host. Run the gateway with --pair and scan its code again.",
  "no pairing invite is active": "The pairing invite expired or was already used. Run the gateway with --pair again.",
  "pairing invite expired or already used": "The pairing invite expired or was already used. Run the gateway with --pair again.",
  "E2E handshake failed": "The host rejected the encrypted handshake: the pinned host key or the pairing secret does not match.",
  "another browser session is active": "Another browser is connected. Disconnect it there, or wait about a minute for it to time out.",
  "RFB host offline": "The gateway is running, but TopVNC is not serving on the host. Start topvnc --serve.",
  "Session expired": "The session reached its time limit or the Access sign-in expired. Reload to sign in again.",
  "Replaced by a newer connection from this browser": "This session was replaced by a newer connection from this browser.",
  "Peer idle": "Disconnected after a minute without traffic, as when the phone sleeps.",
  "Slow WebSocket peer": "The connection was too slow, so the host closed it.",
  "Slow TCP peer": "TopVNC on the host stopped reading, so the gateway closed the connection.",
};

let storage;
try {
  storage = window.localStorage;
} catch {
  storage = undefined;
}
zoomShortcuts.checked = preference("zoomShortcuts", "true") === "true";
windowsKey.checked = preference("windowsKey", "true") === "true";
shareClipboard.checked = preference("shareClipboard", "true") === "true";

let pending; // A scanned invite and a new browser key, kept in memory until verified.
let state = "idle"; // idle | connecting | password | connected
let frame = { width: 0, height: 0 };
// The host serves more than this browser shows; a size that fits was asked for.
let oversized = false;
let relativePointer = false;
const mode = preference("mode", "trackpad");
let buttons = 0;
let pointerPosition = { x: 0, y: 0 };
// A Ctrl-drag panning the zoomed view: its pointer and last screen point.
let panning = null;
// Mouse users see their own cursor; touch input aims a drawn one.
let touchInput = matchMedia("(pointer: coarse)").matches;
let mobile;
const view = new View();
let lines = [];
let registry;
// Compiled once; every session worker instantiates it (see compileWasm).
let wasmModule;
let queuedInvite;
let selected;
let selectionRevision = 0;
const machineSelectors = [$("#machine"), $("#menu-machine")];
const sessions = new SessionSlot(onSessionMessage);
const pairingId = () => registry?.legacy ? undefined : selected;
// A closed dialog returns focus to its opener; after a mouse click on the
// header that is the remote screen, so hardware keys reach the host again.
const modals = createModals({
  background: [screen, toolbar, $("#control-deck")],
  fallback: () => (state === "connected" ? screen : undefined),
});

function preference(name, fallback) {
  try {
    return storage?.getItem(`topvnc.viewer.${name}`) ?? fallback;
  } catch {
    return fallback;
  }
}

function remember(name, value) {
  try {
    storage?.setItem(`topvnc.viewer.${name}`, String(value));
  } catch {
    // Preferences are optional.
  }
}

// Radio groups drawn as the desktop app's rows of buttons.
function chosen(name) {
  return [...document.getElementsByName(name)].find((radio) => radio.checked)?.value;
}

function choose(name, value) {
  const radio = [...document.getElementsByName(name)].find((input) => input.value === String(value));
  if (radio) radio.checked = true;
}

function setQuality(value) {
  choose("quality", value);
  choose("menu-quality", value);
}

// What the viewer says while the host cannot capture its desktop, by
// CaptureStatus code (crates/topvnc-rfb/src/lib.rs); 0 is a live picture.
function captureStatusText(status) {
  switch (status) {
    case 0:
      return "";
    case 1:
      return "The host has no display to share: its monitor was disconnected or turned off. The last picture stays until a display is available again.";
    case 2:
      return "The host is showing its lock screen or a security prompt, which this host cannot share. The last picture stays until the desktop returns.";
    default:
      return "The host cannot capture its screen right now. The last picture stays until capture resumes.";
  }
}

// What the viewer says while the app window that is served instead of a
// display is not live, by WindowState code (crates/topvnc-web/src/lib.rs); 0
// is a display and 1 a live window.
function windowStateText(state) {
  switch (state) {
    case 0:
    case 1:
      return "";
    case 2:
      return "The app window you are seeing is minimized or hidden on the host. The last picture stays until it is shown again. To see the desktop, choose a display in the session settings.";
    case 3:
      return "The app window you were seeing was closed on the host. To see the desktop, choose a display in the session settings.";
    default:
      return "The host cannot capture the app window right now. The last picture stays until capture resumes.";
  }
}

// What the viewer says while the host rejects remote input, by InputStatus
// code (crates/topvnc-rfb/src/lib.rs); 0 means input is accepted.
function inputStatusText(status) {
  switch (status) {
    case 0:
      return "";
    case 1:
      return "An app running as administrator, such as Task Manager, is in front on the host. Windows blocks all remote input, including clicks on other windows, until someone at the host closes it or switches to another window. To control such apps remotely, install the TopVNC Host service on the host.";
    default:
      return "The host is rejecting remote input. Its TopVNC server status says why.";
  }
}

// The host's last announced capture, input, and app window status codes.
const hostState = { capture: 0, input: 0, window: 0 };

function showHostStatus({ capture = hostState.capture, input = hostState.input, window = hostState.window } = {}) {
  Object.assign(hostState, { capture, input, window });
  // A screen the host cannot share, such as its lock screen, also explains
  // rejected input, so it takes precedence. Hosts also report a window that
  // is not live as a capture that is not; the window's state says why.
  const captureText = windowStateText(window) || captureStatusText(capture);
  const text = captureText || inputStatusText(input);
  hostStatus.textContent = text;
  hostStatus.hidden = !text;
  // Keep the picture's centre visible while it is still live.
  hostStatus.classList.toggle("input", !captureText && Boolean(text));
}

function report(message) {
  statusLine.textContent = message;
  lines.push(`${new Date().toLocaleTimeString()} ${message}`);
  lines = lines.slice(-40);
  log.textContent = lines.join("\n");
}

function pairing() {
  return registry ? pending ?? loadPairing(storage, pairingId()) : undefined;
}

function describeIdentity() {
  // A registry never reads the single-host slot; only this control can clear it.
  legacyPairing.hidden = !registry || registry.legacy || !strandedLegacyPairing(storage, registry.legacyHostId);
  const current = pairing();
  const busy = state !== "idle";
  connectButton.disabled = busy || !current;
  forgetButton.disabled = busy || !current || Boolean(pending);
  if (!current) {
    identity.textContent = "Not paired. On the host, start the gateway with --pair, sign in here, then scan its QR code with the camera.";
    return;
  }
  try {
    const host = fingerprint(current.host);
    const browser = fingerprint(publicKey(current.browser));
    identity.textContent = pending
      ? `Pairing invite for host ${host}. Compare it with the host console, then connect to enroll this browser (${browser}).`
      : `Paired with host ${host}. This browser: ${browser}.`;
  } catch {
    identity.textContent = "The saved pairing is invalid. Forget it and pair again.";
    connectButton.disabled = true;
  }
}

// A #pair= link, from the camera or pasted into this tab. The fragment is
// removed from the address bar and this history entry at once.
function readInvite() {
  const incoming = location.hash ? { hash: location.hash, search: location.search } : queuedInvite;
  if (location.hash) history.replaceState(null, "", location.pathname + location.search);
  queuedInvite = undefined;
  const invite = inviteFromHash(incoming?.hash);
  if (!invite) return;
  if (!registry) { queuedInvite = incoming; return; }
  let parsed;
  try {
    const target = inviteTarget(registry, incoming.search);
    parsed = parseInvite(invite);
    const saved = loadPairing(storage, registry.legacy ? undefined : target);
    const policy = invitePolicy(saved, parsed.host);
    if (policy === "changed-key") {
      report("The pairing link has a different pinned host key. Select that machine and forget its pairing first, then verify the new fingerprint on the host.");
      return;
    }
    if (target !== selected || (policy === "accept" && state !== "idle")) switchMachine(target);
    if (policy === "already-paired") {
      report("This browser is already paired with this host; the pairing link was ignored.");
    } else {
      pending = { host: parsed.host, secret: parsed.secret, browser: newBrowserKey() };
      report("Pairing invite read. Compare the host fingerprint with the host console, then connect.");
    }
  } catch {
    report("The pairing link is invalid or does not name a configured machine. Scan that machine's new QR code.");
  } finally {
    parsed?.free();
  }
  describeIdentity();
}

function clearViewer() {
  clipboard.reset();
  clipboardNote.textContent = "";
  frame = { width: 0, height: 0 };
  oversized = relativePointer = false;
  wheelX = wheelY = 0;
  panning = null;
  view.reset();
  passwordInput.value = "";
  passwordForm.hidden = true;
  statsLine.textContent = "";
  cursor.hidden = true;
  showViewer(false);
  // A stopped session's own "closed" message is fenced off, so switching
  // machines must reset the touch controls here rather than in that handler.
  mobile?.closed();
  showCapabilities({ serveScale: 0, displays: [] });
  showHostStatus({ capture: 0, input: 0 });
  // Detach any old OffscreenCanvas immediately; late drawing cannot be seen.
  const fresh = document.createElement("canvas");
  fresh.id = "canvas";
  fresh.width = fresh.height = 1;
  canvas.replaceWith(fresh);
  canvas = fresh;
}

// Releases held input, then closes the session and clears its image and
// secrets. Disconnect reuses this for the selected machine; the stopped
// session's own "closed" message is fenced off, so this reports the outcome.
function switchMachine(id, { disconnect = false } = {}) {
  if (!registry.hosts.some((host) => host.id === id)) return;
  const name = registry.hosts.find((host) => host.id === id).name;
  releaseEverything();
  const revision = ++selectionRevision;
  const stopped = sessions.stop();
  state = "switching";
  pending = undefined;
  selected = id;
  clearViewer();
  for (const selector of machineSelectors) selector.value = id;
  const url = new URL(location.href);
  if (!registry.legacy) url.searchParams.set("host", id);
  history.replaceState(null, "", url.pathname + url.search);
  connectButton.textContent = disconnect ? "Reconnect" : "Connect";
  describeIdentity();
  report(disconnect ? "Disconnecting…" : `Selected ${name}. Closing the previous session…`);
  stopped.then(() => {
    if (revision !== selectionRevision) return;
    state = "idle";
    describeIdentity();
    report(disconnect ? "Disconnected." : `Ready for ${name}.`);
  });
}

for (const selector of machineSelectors) selector.addEventListener("change", () => switchMachine(selector.value));

// ---- Session messages -----------------------------------------------------

async function closeReason(message) {
  if (message.detail) report(`Detail: ${message.detail}`);
  if (Object.hasOwn(CLOSE_HINTS, message.reason)) return CLOSE_HINTS[message.reason];
  if (message.code >= 4000 && message.reason) return message.reason;
  if (message.reason) return `The gateway closed the connection: ${message.reason}.`;
  if (message.connected) return "The connection was lost. iOS closes connections of pages in the background.";
  // A failed upgrade looks the same for an expired sign-in and an offline
  // gateway; a page request tells them apart without following redirects.
  try {
    const response = await fetch("/", { redirect: "manual", cache: "no-store" });
    if (response.type === "opaqueredirect" || response.status === 302) {
      return "Your Cloudflare Access sign-in expired. Reload the page to sign in again.";
    }
  } catch {
    return "The network is unavailable.";
  }
  return "The private gateway is unavailable: the host, its tunnel connector, or the gateway is not running.";
}

async function onSessionMessage(message, active = () => true) {
  switch (message.type) {
    case "secure":
      report("Encrypted channel to the host established. Signing in to TopVNC…");
      break;
    case "verified":
      if (pending) {
        try {
          savePairing(storage, pending, pairingId());
          report("This browser is enrolled. The pairing is saved in this browser only.");
        } catch {
          report("Enrolled, but this browser could not save the pairing. Pair again next time.");
        }
        pending = undefined;
        describeIdentity();
      }
      break;
    case "password":
      state = "password";
      passwordForm.hidden = false;
      passwordInput.value = "";
      passwordInput.focus();
      report("Enter the VNC password set on the host. It is sent only inside the encrypted channel and is not stored.");
      break;
    case "connected":
      state = "connected";
      $("#session-name").textContent = message.name || "TopVNC";
      passwordForm.hidden = true;
      passwordInput.value = "";
      showViewer(true);
      report(`Connected to ${message.name || "the host"}.`);
      if (!shareClipboard.checked) input({ kind: "clipboardShared", shared: false });
      if (document.hasFocus()) clipboard.focused();
      break;
    case "resized":
      frame = { width: message.width, height: message.height };
      pointerPosition = { x: Math.floor(frame.width / 2), y: Math.floor(frame.height / 2) };
      layout();
      if (oversized && message.width > 1) {
        oversized = false;
        report(`The host now shares ${message.width}×${message.height}, which fits this browser.`);
      }
      break;
    case "oversize":
      // The session asks the host for a size that fits; a 1×1 placeholder
      // is shown until it arrives.
      oversized = true;
      report(`The host shares ${message.width}×${message.height}, more than this browser can show. Asking it to share a smaller size, or one display instead of all…`);
      break;
    case "pointerMode":
      relativePointer = message.relative;
      if (!relativePointer && document.pointerLockElement) document.exitPointerLock();
      updateCursor();
      break;
    case "capabilities":
      showCapabilities(message);
      break;
    case "captureStatus":
      showHostStatus({ capture: message.status });
      report(message.status === 0 ? "The host's screen is live again." : captureStatusText(message.status));
      break;
    case "inputStatus":
      showHostStatus({ input: message.status });
      report(message.status === 0 ? "The host accepts remote input again." : inputStatusText(message.status));
      break;
    case "clipboard":
      clipboard.received(message.text);
      break;
    case "clipboardRefused":
      clipboardNote.textContent = "The copied text was not sent: it is longer than 1 MiB, or this host accepts only Latin-1 text.";
      report(clipboardNote.textContent);
      break;
    case "stats": {
      const rtt = message.rtt >= 0 ? ` · RTT ${message.rtt.toFixed(0)} ms` : "";
      statsLine.textContent = `${message.fps.toFixed(0)} updates/s · ${message.presentedFps.toFixed(0)} drawn/s · ${message.mbps.toFixed(1)} Mbit/s${rtt}${message.continuous ? " · push" : ""}`;
      break;
    }
    case "closed": {
      const wasConnected = message.connected;
      oversized = false;
      resetInput();
      state = "idle";
      passwordForm.hidden = true;
      passwordInput.value = "";
      clearViewer();
      // The next host may not offer these controls.
      showCapabilities({ serveScale: 0, displays: [] });
      describeIdentity();
      const reason = await closeReason(message);
      if (!active()) return;
      report(`${wasConnected ? "Disconnected" : "Connection failed"} (${message.code}). ${reason}`);
      connectButton.textContent = wasConnected ? "Reconnect" : "Connect";
      break;
    }
    default:
      break;
  }
}

function send(message) {
  sessions.send(message);
}

function input(message) {
  if (state === "connected") send({ type: "input", ...message });
}

// ---- Viewer layout ----------------------------------------------------------

function showViewer(visible) {
  viewer.hidden = !visible;
  home.hidden = visible;
  document.body.classList.toggle("viewing", visible);
  if (visible) { layout(); screen.focus({ preventScroll: true }); }
  else {
    showMenu(false);
    showFunctionKeys(false);
    keyboard.blur();
  }
}

function showMenu(visible) {
  if (!visible) {
    modals.close(menu);
    return;
  }
  $("#show-menu").setAttribute("aria-expanded", "true");
  modals.open(menu, {
    initial: $("#close-menu"),
    closed: () => $("#show-menu").setAttribute("aria-expanded", "false"),
  });
}

function showFunctionKeys(visible) {
  functionKeys.hidden = !visible;
  viewer.querySelectorAll('[data-toggle-functions]').forEach(button => button.setAttribute("aria-expanded", String(visible)));
}

function layout() {
  const box = screen.getBoundingClientRect();
  view.layout(box.width, box.height, frame.width, frame.height);
  Object.assign(canvas.style, view.style());
  showZoom();
  updateCursor();
}

// The Fit button says how far the local view is zoomed in.
function showZoom() {
  const fitButton = $("#fit");
  const zoomed = view.zoom > 1;
  const factor = view.zoom < 10 ? view.zoom.toFixed(1).replace(/\.0$/, "") : String(Math.round(view.zoom));
  fitButton.textContent = zoomed ? `Fit · ${factor}×` : "Fit";
  fitButton.title = zoomed ? `Zoomed ${factor}× — click to fit the whole screen` : "Fit the whole screen";
}

function updateCursor() {
  // A local cursor where touch input aims; mouse users see their own.
  const visible = state === "connected" && touchInput && mode === "trackpad" && !relativePointer && frame.width > 0;
  cursor.hidden = !visible;
  if (!visible) return;
  const at = view.fromFrame(pointerPosition.x, pointerPosition.y, frame.width, frame.height);
  cursor.style.transform = `translate(${at.x}px, ${at.y}px)`;
}

// Hosts that do not offer a control say so, as in the desktop app.
function showCapabilities({ serveScale, displays, window = 0 }) {
  if (window !== hostState.window) showHostStatus({ window });
  $("#serve-window-note").hidden = !window;
  for (const element of [$("#serve-scale"), $("#serve-scale-ends")]) element.hidden = !serveScale;
  $("#serve-scale-missing").hidden = Boolean(serveScale);
  showServeScale(serveScale);
  const display = $("#serve-display");
  display.hidden = !displays.length;
  $("#serve-display-missing").hidden = displays.length > 0;
  if (displays.length) {
    const [served, count] = displays;
    // Each display from 1, then all of them (0).
    const choices = [...Array(count).keys()].map((index) => index + 1).concat(0);
    // While an app window is served, no display is, and any can be chosen.
    display.replaceChildren(...choices.map((number) => displayChoice(number, window ? undefined : served)));
  }
}

function displayChoice(number, served) {
  const choice = document.createElement("label");
  choice.className = "choice";
  const radio = Object.assign(document.createElement("input"), {
    type: "radio", name: "serve-display", value: String(number), checked: number === served,
  });
  radio.setAttribute("aria-label", number === 0 ? "All displays" : `Display ${number}`);
  const text = document.createElement("span");
  text.textContent = number === 0 ? "All" : String(number);
  choice.append(radio, text);
  return choice;
}

// The served percentage, or 0 when the host offers no control.
function showServeScale(percent) {
  const scale = $("#serve-scale");
  if (percent) scale.value = String(percent);
  scale.style.setProperty("--fill", `${((Number(scale.value) - 25) / 75) * 100}%`);
  $("#serve-scale-value").textContent = percent ? `${scale.value}% shared` : "Unavailable";
}

// ---- Pointer input ------------------------------------------------------------

function screenPoint(event) {
  const box = screen.getBoundingClientRect();
  return { x: event.clientX - box.left, y: event.clientY - box.top };
}

function sendPointer(motion) {
  if (relativePointer) input({ kind: "motion", buttons, dx: 0, dy: 0, buttonsChanged: !motion });
  else input({ kind: "pointer", buttons, x: pointerPosition.x, y: pointerPosition.y, motion });
}

function aimAt(point) {
  pointerPosition = view.toFrame(point.x, point.y, frame.width, frame.height);
  updateCursor();
}

function moveTo(point) {
  aimAt(point);
  sendPointer(true);
}

function moveBy(dx, dy) {
  // Mild acceleration, like a laptop trackpad.
  const gain = view.framePerViewPixel(frame.width) * (1 + Math.min(2, Math.hypot(dx, dy) / 12));
  if (relativePointer) {
    input({ kind: "motion", buttons, dx: Math.round(dx * gain), dy: Math.round(dy * gain) });
    return;
  }
  pointerPosition = {
    x: Math.min(frame.width - 1, Math.max(0, pointerPosition.x + dx * gain)),
    y: Math.min(frame.height - 1, Math.max(0, pointerPosition.y + dy * gain)),
  };
  updateCursor();
  input({ kind: "pointer", buttons, x: Math.round(pointerPosition.x), y: Math.round(pointerPosition.y), motion: true });
}

function setButton(bit, down) {
  const next = down ? buttons | bit : buttons & ~bit;
  if (next === buttons) return;
  buttons = next;
  sendPointer(false);
}

function wheel(stepsX, stepsY) {
  const notches = [
    [Math.max(0, -stepsY), BUTTON.wheelUp],
    [Math.max(0, stepsY), BUTTON.wheelDown],
    [Math.max(0, -stepsX), BUTTON.wheelLeft],
    [Math.max(0, stepsX), BUTTON.wheelRight],
  ];
  for (const [count, bit] of notches) {
    for (let index = 0; index < Math.min(count, 20); index++) {
      setButton(bit, true);
      setButton(bit, false);
    }
  }
}

const gestures = new TouchGestures({
  move: (to) => (to.dx === undefined ? moveTo(to) : moveBy(to.dx, to.dy)),
  button: (name, down) => setButton(BUTTON[name], down),
  scroll: (dx, dy) => wheel(dx, dy),
  zoom: (factor, cx, cy) => {
    view.zoomAt(factor, cx, cy);
    layout();
  },
  pan: (dx, dy) => {
    view.pan(dx, dy);
    layout();
  },
}, mode);

screen.addEventListener("pointerdown", (event) => {
  if (state !== "connected") return;
  event.preventDefault();
  keyboard.blur();
  screen.focus({ preventScroll: true });
  if (touchInput !== (event.pointerType === "touch")) {
    touchInput = event.pointerType === "touch";
    updateCursor();
  }
  if (event.pointerType === "touch") {
    const point = screenPoint(event);
    gestures.down(event.pointerId, point.x, point.y, event.timeStamp);
    return;
  }
  screen.setPointerCapture(event.pointerId);
  // Ctrl-left-drag pans a zoomed view; the click stays local.
  if (zoomShortcuts.checked && event.ctrlKey && event.button === 0 && view.zoom > 1 && !document.pointerLockElement) {
    panning = { id: event.pointerId, ...screenPoint(event) };
    return;
  }
  if (relativePointer && !document.pointerLockElement) {
    canvas.requestPointerLock?.();
    return;
  }
  if (!relativePointer) moveTo(screenPoint(event));
  domButtons(event.buttons);
});

screen.addEventListener("pointermove", (event) => {
  if (state !== "connected") return;
  if (event.pointerType === "touch") {
    const point = screenPoint(event);
    gestures.move(event.pointerId, point.x, point.y, event.timeStamp);
    return;
  }
  if (panning?.id === event.pointerId) {
    const point = screenPoint(event);
    view.pan(point.x - panning.x, point.y - panning.y);
    panning = { id: event.pointerId, ...point };
    layout();
    return;
  }
  if (document.pointerLockElement === canvas) {
    input({ kind: "motion", buttons, dx: Math.round(event.movementX), dy: Math.round(event.movementY) });
    return;
  }
  if (!relativePointer) moveTo(screenPoint(event));
  domButtons(event.buttons);
});

for (const type of ["pointerup", "pointercancel"]) {
  screen.addEventListener(type, (event) => {
    if (state !== "connected") return;
    if (event.pointerType === "touch") {
      const point = screenPoint(event);
      if (type === "pointercancel") gestures.cancel();
      else gestures.up(event.pointerId, point.x, point.y, event.timeStamp);
      return;
    }
    if (panning?.id === event.pointerId) {
      panning = null;
      return;
    }
    domButtons(type === "pointercancel" ? 0 : event.buttons);
  });
}

function domButtons(mask) {
  DOM_BUTTONS.forEach((bit, index) => setButton(bit, Boolean(mask & (1 << index))));
}

let wheelX = 0;
let wheelY = 0;
screen.addEventListener("wheel", (event) => {
  if (state !== "connected") return;
  event.preventDefault();
  if (zoomShortcuts.checked && event.ctrlKey) {
    // Trackpad pinch and Ctrl+wheel on desktop browsers zoom the local view.
    view.zoomAt(Math.exp(-event.deltaY / 100), ...Object.values(screenPoint(event)));
    layout();
    return;
  }
  const scale = event.deltaMode === 1 ? 1 / 3 : event.deltaMode === 2 ? 1 : 1 / 100;
  wheelX += event.deltaX * scale;
  wheelY += event.deltaY * scale;
  const stepsX = Math.trunc(wheelX);
  const stepsY = Math.trunc(wheelY);
  wheelX -= stepsX;
  wheelY -= stepsY;
  if (!relativePointer && (stepsX !== 0 || stepsY !== 0)) aimAt(screenPoint(event));
  wheel(stepsX, stepsY);
}, { passive: false });

screen.addEventListener("contextmenu", (event) => event.preventDefault());

// ---- Keyboard input -----------------------------------------------------------

function releaseLatched() { mobile?.clearModifiers(); }

function tapKeysym(keysym) {
  input({ kind: "keysym", keysym, down: true });
  input({ kind: "keysym", keysym, down: false });
  releaseLatched();
}

// ---- Clipboard ------------------------------------------------------------------

const clipboard = createClipboard({
  key: ({ code, down }) => input({ kind: "code", code, down }),
  send: (text) => input({ kind: "clipboard", text }),
  enabled: () => state === "connected" && shareClipboard.checked,
  clipboard: navigator.clipboard,
  permissions: navigator.permissions,
});
window.addEventListener("paste", (event) => {
  if (clipboard.pasted(event.clipboardData?.getData("text/plain") ?? "")) event.preventDefault();
});
window.addEventListener("focus", () => clipboard.focused());
// Some browsers accept the host's text only right after a tap or key.
for (const type of ["pointerup", "keydown"]) window.addEventListener(type, () => clipboard.activated(), { capture: true });
shareClipboard.addEventListener("change", () => {
  remember("shareClipboard", shareClipboard.checked);
  sendClipboard.disabled = !shareClipboard.checked;
  clipboardNote.textContent = "";
  clipboard.reset();
  input({ kind: "clipboardShared", shared: shareClipboard.checked });
  clipboard.focused();
});
sendClipboard.disabled = !shareClipboard.checked;
sendClipboard.addEventListener("click", async () => {
  try {
    clipboardNote.textContent = "";
    const text = await clipboard.sendNow();
    // A refusal by the host is reported when it arrives.
    clipboardNote.textContent ||= text ? "Sent. Paste it on the host." : "The clipboard holds no text.";
  } catch {
    clipboardNote.textContent = "This browser did not allow reading the clipboard.";
  }
});

const physicalKeys = new Set();
const MODIFIER_CODES = /^(Shift|Control|Alt|Meta|OS)(Left|Right)$/;

window.addEventListener("keydown", (event) => {
  if (state !== "connected" || event.defaultPrevented || modals.active() || event.target.closest?.("#menu, #control-sheet, #control-deck, #toolbar, #function-keys, input, textarea, select, button, .language-popover")) return;
  // Hardware keyboards report physical keys; text input methods use the
  // on-screen keyboard field instead.
  if (event.isComposing || !event.code || event.code === "Unidentified") return;
  if (!physicalKeys.has(event.code) && physicalKeys.size >= 32) return event.preventDefault();
  if (!physicalKeys.has(event.code) && !MODIFIER_CODES.test(event.code)) mobile.beginPhysical(event.code);
  physicalKeys.add(event.code);
  if (!clipboard.key({ code: event.code, down: true }, event)) event.preventDefault();
});

window.addEventListener("keyup", (event) => {
  if (state !== "connected" || !physicalKeys.delete(event.code)) return;
  event.preventDefault();
  clipboard.key({ code: event.code, down: false }, event);
  mobile.endPhysical(event.code);
  if (!MODIFIER_CODES.test(event.code)) releaseLatched();
});

const nativeText = attachTextInput(keyboard, {
  active: () => state === "connected" && Boolean(mobile?.nativeActive()),
  text: (text) => {
    input({ kind: "text", text });
    releaseLatched();
  },
  tap: tapKeysym,
});

keyboard.addEventListener("keydown", (event) => {
  if (state !== "connected" || event.isComposing) return;
  // Keys without text, from either keyboard.
  const keysym = { Escape: 0xff1b, Tab: 0xff09, ArrowLeft: 0xff51, ArrowUp: 0xff52, ArrowRight: 0xff53, ArrowDown: 0xff54 }[event.key];
  if (keysym) {
    event.preventDefault();
    tapKeysym(keysym);
  }
});

// ---- Toolbar and menu ----------------------------------------------------------

viewer.addEventListener("click", (event) => {
  const button = event.target.closest("button");
  if (!button || state !== "connected") return;
  if (button.dataset.toggleFunctions) {
    showFunctionKeys(functionKeys.hidden);
    layout();
  } else if (button.id === "fit" || button.id === "fit-menu") {
    view.reset();
    layout();
    if (button.id === "fit-menu") showMenu(false);
  } else if (button.id === "show-menu") {
    releaseEverything();
    showMenu(menu.hidden);
  }
});

// Keep the toolbar from taking focus away from the on-screen keyboard.
for (const bar of [toolbar, functionKeys]) {
  bar.addEventListener("pointerdown", (event) => {
    const button = event.target.closest("button");
    if (button && button.id !== "show-keyboard") event.preventDefault();
  });
}

$("#disconnect").addEventListener("click", () => switchMachine(selected, { disconnect: true }));
zoomShortcuts.addEventListener("change", () => remember("zoomShortcuts", zoomShortcuts.checked));
// In fullscreen, shortcuts such as Win+Space go to the host, not this computer.
const updateSystemKeys = () => lockSystemKeys(navigator.keyboard, { fullscreen: document.fullscreenElement === viewer, enabled: windowsKey.checked });
document.addEventListener("fullscreenchange", updateSystemKeys);
windowsKey.addEventListener("change", () => {
  remember("windowsKey", windowsKey.checked);
  updateSystemKeys();
});
$("#stats-toggle").addEventListener("change", (event) => {
  statsLine.hidden = !event.target.checked;
});
$("#menu-quality").addEventListener("change", (event) => {
  choose("quality", event.target.value);
  remember("quality", event.target.value);
  input({ kind: "quality", quality: Number(event.target.value) });
});
$("#serve-scale").addEventListener("input", (event) => showServeScale(Number(event.target.value)));
$("#serve-scale").addEventListener("change", (event) => input({ kind: "serveScale", percent: Number(event.target.value) }));
$("#serve-display").addEventListener("change", (event) => input({ kind: "serveDisplay", display: Number(event.target.value) }));
$("#close-menu").addEventListener("click", () => showMenu(false));

// Mount presentation controls; the session and its backpressure path stay shared.
$("#keys-panel").append(functionKeys);
$("#native-input-panel").append(keyboard);
mobile = createMobileControls({
  root: viewer, keyboard, storage,
  active: () => state === "connected",
  input, button: setButton, move: moveBy, reset: releaseEverything, modals,
});
// Match style.css: hiding the touch deck must not leave its input held or focus
// inside an invisible native field. This also covers attaching a mouse/resizing.
const desktopLayout = matchMedia("(min-width: 900px) and (pointer: fine) and (hover: hover)");
desktopLayout.addEventListener("change", () => {
  releaseEverything();
  if (state === "connected" && !screen.closest("[hidden]") && !modals.active()) {
    screen.focus({ preventScroll: true });
  }
});
for (const target of [$("#fullscreen"), $("#fullscreen-menu")]) target.addEventListener("click", () => {
  const pending = document.fullscreenElement ? document.exitFullscreen?.() : viewer.requestFullscreen?.();
  pending?.catch(() => report("Fullscreen is unavailable in this browser."));
});

// ---- Connecting -----------------------------------------------------------------

async function startSession() {
  const revision = selectionRevision;
  const keys = pairing();
  const message = {
    type: "connect",
    url: `${location.protocol === "https:" ? "wss" : "ws"}://${location.host}${socketPath(registry, selected)}`,
    browser: keys.browser,
    host: keys.host,
    secret: pending?.secret,
    quality: Number(chosen("quality")),
    wasm: wasmModule,
  };
  await sessions.stop();
  if (revision !== selectionRevision) return;
  return sessions.start(async (emit, active) => {
    if (!active()) return;
    if (typeof canvas.transferControlToOffscreen === "function" && typeof Worker === "function") {
      const worker = new Worker(new URL("./session-worker.js", import.meta.url), { type: "module" });
      worker.onmessage = (event) => emit(event.data);
      worker.onerror = () => emit({ type: "closed", code: 4007, reason: "The viewer worker failed to start." });
      try {
        message.canvas = canvas.transferControlToOffscreen();
        worker.postMessage(message, [message.canvas]);
      } catch (error) {
        worker.terminate();
        throw error;
      }
      return { post: (message) => worker.postMessage(message), dispose: () => worker.terminate() };
    } else {
      const { createSession } = await import("./session.mjs");
      if (!active()) return;
      const handle = createSession(emit);
      handle({ ...message, canvas });
      return { post: handle, dispose: () => handle({ type: "close" }) };
    }
  });
}

connectForm.addEventListener("submit", (event) => {
  event.preventDefault();
  if (state !== "idle" || !pairing()) return;
  // Plain HTTP only for the loopback test harness (local_web example).
  const loopback = location.protocol === "http:" && ["127.0.0.1", "localhost", "[::1]"].includes(location.hostname);
  if (location.protocol !== "https:" && !loopback) {
    report("Use the protected HTTPS workers.dev address.");
    return;
  }
  state = "connecting";
  const revision = selectionRevision;
  describeIdentity();
  report(pending ? "Connecting to enroll this browser…" : "Connecting to the host…");
  startSession().catch(() => {
    if (revision === selectionRevision) onSessionMessage({ type: "closed", code: 4007, reason: "The viewer failed to start." }, () => revision === selectionRevision);
  });
});

passwordForm.addEventListener("submit", (event) => {
  event.preventDefault();
  if (state !== "password") return;
  const password = passwordInput.value;
  passwordInput.value = "";
  passwordForm.hidden = true;
  state = "connecting";
  send({ type: "password", password });
  report("Checking the password…");
});

forgetButton.addEventListener("click", () => {
  if (state !== "idle") return;
  forgetPairing(storage, pairingId(), registry.legacyHostId);
  pending = undefined;
  describeIdentity();
  report("Pairing removed from this browser. The host still lists its key until you remove it there.");
});

$("#forget-legacy").addEventListener("click", () => {
  forgetPairing(storage);
  describeIdentity();
  report("Old single-machine pairing removed from this browser. That host still lists its key until you remove it there.");
});

$("#quality").addEventListener("change", (event) => {
  remember("quality", event.target.value);
  choose("menu-quality", event.target.value);
});

// ---- Page lifecycle ---------------------------------------------------------------

function resetInput() {
  mobile?.release();
  nativeText.cancel();
  physicalKeys.clear();
  clipboard.releaseKeys();
  gestures.cancel();
  buttons = 0;
  if (document.pointerLockElement) document.exitPointerLock();
}

// Nothing stays held on the host when the page loses focus or hides.
function releaseEverything() {
  resetInput();
  if (state === "connected") input({ kind: "release" });
  keyboard.blur();
}

window.addEventListener("blur", releaseEverything);
window.addEventListener("pointercancel", releaseEverything);
document.addEventListener("visibilitychange", () => {
  if (document.hidden) releaseEverything();
  else if (state === "connected") {
    send({ type: "redraw" });
    layout();
  }
});
window.addEventListener("pagehide", () => {
  releaseEverything();
  send({ type: "close" });
});
window.addEventListener("hashchange", readInvite);
readInvite(); // Remove invite secrets even while WASM or metadata is loading.
window.addEventListener("resize", layout);
window.visualViewport?.addEventListener("resize", () => {
  // The on-screen keyboard shrinks the visual viewport; keep the toolbar above it.
  const inset = Math.max(0, window.innerHeight - window.visualViewport.height - window.visualViewport.offsetTop);
  document.documentElement.style.setProperty("--keyboard-inset", `${inset}px`);
  layout();
});
new ResizeObserver(layout).observe(screen);

// Each connect starts a fresh session worker. Handing it this module instead
// of the URL saves a revalidation round trip and a compile per connect
// (see specs/020-multi-host-web-control/validation.md for the measurement).
async function compileWasm(url) {
  const response = await fetch(url);
  if (!response.ok) throw new Error("The encryption module is unavailable");
  return response.headers.get("Content-Type") === "application/wasm"
    ? WebAssembly.compileStreaming(response)
    : WebAssembly.compile(await response.arrayBuffer());
}

async function main() {
  wasmModule = await compileWasm("/topvnc_web_bg.wasm");
  await init({ module_or_path: wasmModule });
  // Only the legacy local harness can lack this endpoint. HTTP errors on the
  // protected production website must never silently select a legacy host.
  const local = location.protocol === "http:" && ["127.0.0.1", "localhost", "[::1]"].includes(location.hostname);
  registry = await fetchHosts(fetch, local);
  try { migratePairing(storage, registry.legacyHostId); } catch { report("Could not migrate the old pairing. Browser storage may be blocked."); }
  selected = registry.hosts[0].id;
  const requested = new URLSearchParams(location.search).get("host");
  if (registry.hosts.some((host) => host.id === requested)) selected = requested;
  for (const selector of machineSelectors) {
    selector.replaceChildren(...registry.hosts.map(({ id, name }) => Object.assign(document.createElement("option"), { value: id, textContent: name })));
    selector.value = selected;
    selector.disabled = false;
  }
  setQuality(preference("quality", "6"));
  readInvite();
  describeIdentity();
}

main().catch(() => report("The encryption module or protected machine list failed to load. Reload to sign in again. Connections stay disabled."));
