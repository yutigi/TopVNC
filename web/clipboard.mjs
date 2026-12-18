// Shares copied text with the host.
//
// Reading the browser's clipboard needs a permission, except in a paste
// event. So the paste shortcut is held back until the paste event it causes
// delivers the text: the host then has the text before it sees the shortcut.
// Where the permission was already given, text is also sent when the page
// gains focus, and the settings button asks for it.

// How long a held shortcut waits for its paste event, such as when the
// clipboard holds no text or the browser pastes with other keys.
export const PASTE_WAIT_MS = 150;

const isPaste = (event) =>
  !event.repeat && !event.altKey
  && (event.code === "KeyV" ? event.ctrlKey || event.metaKey : event.code === "Insert" && event.shiftKey && !event.ctrlKey);

// `key(message)` sends a key message and `send(text)` clipboard text to the
// host, `enabled()` says whether text is shared, and `clipboard` and
// `permissions` are the browser's, if it has them.
export function createClipboard({ key, send, enabled, clipboard, permissions, timers = globalThis }) {
  // Key messages held, in order, while a paste event is expected.
  let held;
  let timer;
  // Host text the browser did not accept yet: some accept it only while the
  // page has focus, or right after a tap or key.
  let waiting;

  function flush() {
    timers.clearTimeout(timer);
    const messages = held ?? [];
    held = undefined;
    for (const message of messages) key(message);
  }

  async function write() {
    const text = waiting;
    if (text === undefined || !clipboard?.writeText) return;
    try {
      await clipboard.writeText(text);
      if (waiting === text) waiting = undefined;
    } catch {
      // Tried again at the next tap, key, or focus.
    }
  }

  async function read() {
    const text = await clipboard.readText();
    // Text from the host that is not on this clipboard yet is newer.
    if (text && enabled() && waiting === undefined) send(text);
    return Boolean(text);
  }

  return {
    // Send a key message, or hold it. Returns true when the browser must
    // handle `event` itself, so that it pastes.
    key(message, event) {
      if (held) {
        held.push(message);
        return false;
      }
      if (!message.down || !enabled() || !isPaste(event)) {
        key(message);
        return false;
      }
      held = [message];
      timer = timers.setTimeout(flush, PASTE_WAIT_MS);
      return true;
    },
    // A paste event's text. Returns whether a held shortcut caused it.
    pasted(text) {
      if (!held) return false;
      // Text from the host that is not on this clipboard yet is newer.
      if (text && enabled() && waiting === undefined) send(text);
      flush();
      return true;
    },
    // Text copied on the host.
    received(text) {
      if (!enabled()) return undefined;
      waiting = text;
      return write();
    },
    // The user tapped or pressed a key: host text may be accepted now.
    activated: write,
    // The page gained focus or a session started: send the clipboard if that
    // asks the user nothing.
    async focused() {
      if (!enabled()) return;
      await write();
      try {
        if ((await permissions?.query({ name: "clipboard-read" }))?.state === "granted") await read();
      } catch {
        // This browser has no such permission, or the page lost focus again.
      }
    },
    // The user asked to send the clipboard. Returns whether it held text;
    // rejects when the browser did not allow reading it.
    async sendNow() {
      if (!clipboard?.readText) throw new Error("This browser cannot read the clipboard");
      waiting = undefined;
      return read();
    },
    // Forget held keys and text, as when the session ends or every key is
    // released.
    releaseKeys() {
      timers.clearTimeout(timer);
      held = undefined;
    },
    reset() {
      this.releaseKeys();
      waiting = undefined;
    },
  };
}
