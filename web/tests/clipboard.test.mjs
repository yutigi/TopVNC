import assert from "node:assert/strict";
import { test } from "node:test";
import { createClipboard } from "../clipboard.mjs";

function setup(options = {}) {
  const sent = [];
  const state = { shared: true, timer: undefined };
  const clipboard = createClipboard({
    key: (message) => sent.push(`${message.code} ${message.down ? "down" : "up"}`),
    send: (text) => sent.push(`text ${text}`),
    enabled: () => state.shared,
    timers: { setTimeout: (callback) => (state.timer = callback), clearTimeout: () => (state.timer = undefined) },
    ...options,
  });
  const press = (code, modifiers = {}, down = true) => clipboard.key({ code, down }, { code, ...modifiers });
  return { clipboard, sent, state, press };
}

test("the paste shortcut reaches the host after the text it pastes", () => {
  for (const [code, modifiers] of [["KeyV", { ctrlKey: true }], ["KeyV", { metaKey: true }], ["Insert", { shiftKey: true }]]) {
    const { clipboard, sent, press } = setup();
    assert.equal(press(code, modifiers), true);
    // Keys released before the paste event keep their order.
    assert.equal(press(code, modifiers, false), false);
    assert.deepEqual(sent, []);
    assert.equal(clipboard.pasted("สวัสดี"), true);
    assert.deepEqual(sent, ["text สวัสดี", `${code} down`, `${code} up`]);
    assert.equal(clipboard.pasted("again"), false);
  }
});

test("a shortcut without a paste event is sent anyway", () => {
  const { sent, state, press } = setup();
  press("KeyV", { ctrlKey: true });
  state.timer();
  assert.deepEqual(sent, ["KeyV down"]);
});

test("other keys, repeats, and unshared shortcuts are not held", () => {
  const { sent, state, press } = setup();
  assert.equal(press("KeyV"), false);
  assert.equal(press("KeyV", { ctrlKey: true, repeat: true }), false);
  assert.equal(press("KeyC", { ctrlKey: true }), false);
  state.shared = false;
  assert.equal(press("KeyV", { ctrlKey: true }), false);
  assert.equal(sent.length, 4);
});

test("released keys are not sent later", () => {
  const { clipboard, sent, press } = setup();
  press("KeyV", { ctrlKey: true });
  clipboard.releaseKeys();
  assert.equal(clipboard.pasted("late"), false);
  assert.deepEqual(sent, []);
});

test("host text waits until the browser accepts it", async () => {
  let allowed = false;
  const written = [];
  const { clipboard, sent, state, press } = setup({
    clipboard: {
      async writeText(text) {
        if (!allowed) throw new Error("NotAllowedError");
        written.push(text);
      },
    },
  });
  await clipboard.received("first");
  await clipboard.received("second");
  // Stale local text must not replace the host's newer text.
  press("KeyV", { ctrlKey: true });
  clipboard.pasted("stale");
  assert.deepEqual(sent, ["KeyV down"]);
  allowed = true;
  await clipboard.activated();
  await clipboard.activated();
  assert.deepEqual(written, ["second"]);
  state.shared = false;
  await clipboard.received("private");
  assert.deepEqual(written, ["second"]);
});

test("focus sends the clipboard only where reading it was allowed before", async () => {
  for (const [permission, expected] of [["granted", ["text copied"]], ["prompt", []], ["denied", []]]) {
    const { clipboard, sent } = setup({
      clipboard: { readText: async () => "copied", writeText: async () => {} },
      permissions: { query: async () => ({ state: permission }) },
    });
    await clipboard.focused();
    assert.deepEqual(sent, expected);
  }
  const { clipboard } = setup({ permissions: { query: async () => { throw new TypeError("unknown name"); } } });
  await clipboard.focused();
});

test("the settings button reads the clipboard and reports refusal", async () => {
  const { clipboard, sent } = setup({ clipboard: { readText: async () => "copied" } });
  assert.equal(await clipboard.sendNow(), true);
  assert.deepEqual(sent, ["text copied"]);
  await assert.rejects(setup().clipboard.sendNow());
});
