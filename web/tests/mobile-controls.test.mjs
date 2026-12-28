import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { buildSync } from 'esbuild';
import vm from 'node:vm';

// Run the real UI modules and markup with a DOM stand-in. This verifies event
// routing and state, not rendering, browser pointer capture or device IMEs.
const bundle = buildSync({
  stdin: { contents: "export * from './mobile-controls.mjs'; export { createModals } from './modal.mjs';", resolveDir: fileURLToPath(new URL('..', import.meta.url)) },
  bundle: true, write: false, format: 'iife', globalName: 'mobileUI',
}).outputFiles[0].text;
function app(saved = {}) {
  let pointed; let nextTimer = 1; let connected = true;
  const timers = new Map(); const store = new Map(Object.entries(saved)); const sent = [];
  const document = { activeElement: undefined, listeners: {}, createElement: element, elementFromPoint: () => pointed, addEventListener: listen };
  const window = { listeners: {}, addEventListener: listen, setTimeout(fn) { const id = nextTimer++; timers.set(id, fn); return id; }, clearTimeout(id) { timers.delete(id); } };
  const landscape = { matches: false, listeners: {}, addEventListener: listen };
  function listen(name, handler, capture = false) { (this.listeners[name] ??= []).push({ handler, capture }); }
  function walk(nodes) { return nodes.flatMap(node => [node, ...walk(node.children)]); }
  function matches(node, selector) {
    if (selector.includes(',')) return selector.split(',').some(value => matches(node, value.trim()));
    if (selector.startsWith('#')) return node.id === selector.slice(1);
    if (selector.startsWith('.')) return node.classList.contains(selector.slice(1));
    const attr = selector.match(/^\[data-([\w-]+)(?:="([^"]+)")?\]$/u);
    if (attr) { const key = attr[1].replace(/-([a-z])/gu, (_, c) => c.toUpperCase()); return node.dataset[key] !== undefined && (attr[2] === undefined || node.dataset[key] === attr[2]); }
    return node.tag === selector;
  }
  function element(tag) {
    const classes = new Set();
    return {
      tag, dataset: {}, attrs: {}, style: {}, listeners: {}, children: [], value: '', hidden: false,
      classList: { add: name => classes.add(name), remove: name => classes.delete(name), contains: name => classes.has(name), toggle(name, yes = !classes.has(name)) { yes ? classes.add(name) : classes.delete(name); } },
      set className(value) { classes.clear(); value.split(/\s+/u).forEach(name => classes.add(name)); },
      setAttribute(name, value) { this.attrs[name] = String(value); },
      addEventListener: listen,
      append(...nodes) { for (const node of nodes) { if (node.parent) node.parent.children = node.parent.children.filter(child => child !== node); node.parent = this; this.children.push(node); } },
      replaceChildren(...nodes) { this.children.forEach(node => { node.parent = undefined; }); this.children = []; this.append(...nodes); },
      querySelector(selector) { return this.querySelectorAll(selector)[0]; },
      querySelectorAll(selector) { return walk(this.children).filter(node => matches(node, selector)); },
      closest(selector) { return matches(this, selector) ? this : this.parent?.closest(selector); },
      contains(node) { return walk([this]).includes(node); },
      focus() { document.activeElement = this; }, blur() { document.activeElement = document.body; },
      setPointerCapture(id) { this.capture = id; }, hasPointerCapture(id) { return this.capture === id; }, releasePointerCapture() { this.capture = undefined; },
      getBoundingClientRect() { return this.id === 'keyboard-languages' ? { left: 30, top: 620, bottom: 664, width: 44, height: 44 } : { left: 0, top: 0, width: 390, height: 740 }; },
      offsetWidth: 390, offsetHeight: 740, clientWidth: 390, clientHeight: 740, clientLeft: 0, clientTop: 0,
      getClientRects() { return this.hidden ? [] : [this.getBoundingClientRect()]; },
      scrollIntoView() {}, click() { fire(this, 'click'); },
    };
  }
  const tree = element('document'); const stack = [tree];
  const html = readFileSync(new URL('../index.html', import.meta.url), 'utf8').replace(/<!--[\s\S]*?-->/gu, '');
  for (const [, closing, tag, attributes] of html.matchAll(/<(\/)?([\w-]+)\b([^>]*)>/gu)) {
    if (closing) { if (stack.at(-1).tag === tag) stack.pop(); continue; }
    const node = element(tag);
    for (const [, name, value = ''] of attributes.matchAll(/([\w-]+)(?:="([^"]*)")?/gu)) {
      if (name === 'id') node.id = value;
      else if (name === 'class') node.className = value;
      else if (name.startsWith('data-')) node.dataset[name.slice(5).replace(/-([a-z])/gu, (_, c) => c.toUpperCase())] = value;
      else if (name === 'hidden') node.hidden = true;
      else node.setAttribute(name, value);
    }
    stack.at(-1).append(node);
    if (!['meta', 'link', 'input', 'path', 'br'].includes(tag)) stack.push(node);
  }
  const $ = selector => tree.querySelector(selector); const $$ = selector => tree.querySelectorAll(selector);
  document.body = $('body'); document.activeElement = document.body;
  function fire(target, name, properties = {}) {
    const event = { target, detail: 0, button: 0, pointerId: 7, clientX: 40, clientY: 640, defaultPrevented: false, preventDefault() { this.defaultPrevented = true; }, stopPropagation() { this.stopped = true; }, ...properties };
    const chain = [target]; let node = target.parent;
    while (node) { chain.push(node); node = node.parent; }
    if (target !== document && target !== window && target !== landscape) chain.push(document, window);
    for (const current of [...chain].reverse()) for (const { handler, capture } of current.listeners[name] ?? []) if (capture && !event.stopped) handler(event);
    for (const current of chain) for (const { handler, capture } of current.listeners[name] ?? []) if (!capture && !event.stopped) handler(event);
    return event;
  }
  const context = vm.createContext({ document, window, matchMedia: () => landscape, structuredClone });
  vm.runInContext(bundle, context);
  // As in app.mjs while connected: dialogs fall back to focusing the remote screen.
  const modals = context.mobileUI.createModals({ background: ['#screen', '#toolbar', '#control-deck'].map($), fallback: () => $('#screen') });
  const ui = context.mobileUI.createMobileControls({
    modals,
    root: $('#viewer'), keyboard: $('#keyboard'), storage: { getItem: key => store.get(key) ?? null, setItem: (key, value) => store.set(key, value) },
    active: () => connected,
    input: message => { if (connected) sent.push(JSON.parse(JSON.stringify(message))); },
    button: (bit, down) => { if (connected) sent.push({ bit, down }); },
    move: (dx, dy) => { if (connected) sent.push({ dx, dy }); },
    reset: () => sent.push({ kind: 'release' }),
  });
  sent.length = 0;
  return {
    $, $$, fire, ui, modals, sent, store, document, window, landscape,
    click: node => fire(node, 'click'), point: node => { pointed = node; },
    hold() { for (const [id, fn] of [...timers]) { timers.delete(id); fn(); } },
    character(value) { const node = $$('[data-character]').find(key => key.dataset.character === value); assert.ok(node, `character ${value}`); fire(node, 'click'); },
    modifier(name) { return $$('.type-modifiers')[0].children.find(node => node.dataset.mod === name); },
    connected(value) { connected = value; },
  };
}
function type(a) { a.click(a.$('[data-mode="type"]')); a.sent.length = 0; }
function gesture(a, name, properties) { return a.fire(a.$('#keyboard-languages'), name, properties); }

test('each key types at once, with no draft or Insert step', () => {
  const a = app(); type(a);
  assert.equal(a.$('#compose'), undefined); assert.equal(a.$('#insert-text'), undefined);
  a.click(a.modifier('Shift')); a.character('Q');
  assert.deepEqual(a.sent, [{ kind: 'text', text: 'Q' }]);
  assert.equal(a.modifier('Shift').attrs['aria-pressed'], 'false');
  a.character('q'); a.click(a.$('#keyboard-space'));
  assert.deepEqual(a.sent.map(m => m.text), ['Q', 'q', ' ']);
  for (const enter of ['#keyboard-return', '.dock-enter']) {
    a.sent.length = 0; a.click(a.$(enter));
    assert.deepEqual(a.sent.map(m => [m.keysym, m.down]), [[0xff0d, true], [0xff0d, false]]);
  }
});

test('touch keys act on touch-down once, including overlapping thumbs and Shift', () => {
  const a = app(); type(a);
  const key = value => a.$$('[data-character]').find(node => node.dataset.character === value);
  const q = key('q'); const w = key('w');
  assert.equal(a.fire(q, 'pointerdown', { pointerId: 1 }).defaultPrevented, true);
  assert.deepEqual(a.sent.map(m => m.text), ['q']); assert.equal(q.classList.contains('is-pressed'), true);
  a.fire(w, 'pointerdown', { pointerId: 2 });
  assert.deepEqual(a.sent.map(m => m.text), ['q', 'w']);
  a.fire(q, 'pointerup', { pointerId: 1 }); a.fire(q, 'click', { detail: 1 });
  a.fire(w, 'pointercancel', { pointerId: 2 });
  assert.equal(a.sent.length, 2);
  assert.equal(q.classList.contains('is-pressed'), false); assert.equal(w.classList.contains('is-pressed'), false);
  a.fire(q, 'pointerdown', { button: 2 }); assert.equal(a.sent.length, 2);
  const shift = a.$('.keyboard-shift');
  a.fire(shift, 'pointerdown', { pointerId: 1 }); a.fire(shift, 'click', { detail: 1 });
  assert.equal(a.modifier('Shift').attrs['aria-pressed'], 'true');
  a.fire(key('E'), 'pointerdown', { pointerId: 2 });
  assert.equal(a.sent.at(-1).text, 'E'); assert.equal(a.modifier('Shift').attrs['aria-pressed'], 'false');
  a.click(a.$('.keyboard-shift')); assert.equal(a.modifier('Shift').attrs['aria-pressed'], 'true');
  a.connected(false); a.sent.length = 0;
  a.fire(key('Q'), 'pointerdown'); assert.deepEqual(a.sent, []);
});

test('Ctrl/Alt chords send keys instead of text and consume modifiers', () => {
  const a = app(); type(a);
  a.click(a.modifier('Ctrl')); a.click(a.modifier('Alt')); a.character('c');
  assert.deepEqual(a.sent.map(m => [m.keysym, m.down]), [[0xffe3, true], [0xffe9, true], [99, true], [99, false], [0xffe9, false], [0xffe3, false]]);
  a.sent.length = 0; a.click(a.modifier('Ctrl')); a.click(a.$('.dock-enter'));
  assert.deepEqual(a.sent.map(m => [m.keysym, m.down]), [[0xffe3, true], [0xff0d, true], [0xff0d, false], [0xffe3, false]]);
});

test('held Backspace repeats only while the custom Type keyboard remains active', () => {
  const a = app(); type(a);
  const presses = () => a.sent.filter(m => m.keysym === 0xff08 && m.down).length;
  a.fire(a.$('#keyboard-backspace'), 'pointerdown');
  assert.equal(presses(), 1);
  a.hold(); assert.equal(presses(), 2);
  a.click(a.$('[data-mode="keys"]')); a.hold();
  assert.equal(presses(), 2);
});

test('globe tap cycles once; hold slide release selects without typing', () => {
  const a = app(); type(a);
  gesture(a, 'pointerdown'); gesture(a, 'pointerup'); a.fire(a.$('#keyboard-languages'), 'click', { detail: 1 });
  assert.equal(a.$('#keyboard-rows').lang, 'th');
  gesture(a, 'pointerdown'); a.hold();
  const item = a.$$('[data-language-id]').find(n => n.dataset.languageId === 'ja');
  a.point(item); gesture(a, 'pointermove', { clientY: 400 }); gesture(a, 'pointerup', { clientY: 400 });
  assert.equal(a.$('#keyboard-rows').lang, 'ja'); assert.deepEqual(a.sent, []);
  assert.equal(a.$('#language-popover').hidden, true);
  assert.equal(JSON.parse(a.store.get('topvnc.mobile.languages.v1')).selected, 'ja');
});

test('globe release-on-key, outside cancellation and keyboard navigation work', () => {
  const a = app(); type(a);
  gesture(a, 'pointerdown'); a.hold(); a.point(a.$('#keyboard-languages')); gesture(a, 'pointerup');
  assert.equal(a.$('#language-popover').hidden, false);
  a.fire(a.$('#language-popover'), 'keydown', { key: 'End' }); assert.equal(a.document.activeElement, a.$('[data-language-manage]'));
  a.fire(a.$('#language-popover'), 'keydown', { key: 'Escape' }); assert.equal(a.$('#language-popover').hidden, true);
  gesture(a, 'pointerdown'); a.hold(); a.point(a.$('#screen')); gesture(a, 'pointerup');
  assert.equal(a.$('#keyboard-rows').lang, 'en'); assert.equal(a.$('#language-popover').hidden, true);
});

test('source, mode, orientation, cancellation and blur dismiss language menus', () => {
  for (const cancel of [
    a => a.click(a.$('[data-mode="keys"]')), a => a.click(a.$('#native-keyboard')),
    a => { a.landscape.matches = true; a.fire(a.landscape, 'change'); },
    a => a.fire(a.window, 'blur'), a => a.fire(a.window, 'pointercancel'),
    a => a.fire(a.$('#screen'), 'pointerdown'),
  ]) {
    const a = app(); type(a); gesture(a, 'pointerdown'); a.hold(); cancel(a);
    assert.equal(a.$('#language-popover').hidden, true);
  }
});

test('native composition blocks transitions and custom keys until commit', () => {
  const a = app(); type(a); a.click(a.$('#native-keyboard')); a.sent.length = 0;
  assert.equal(a.ui.nativeActive(), true); assert.equal(a.modifier('Ctrl').disabled, true);
  a.fire(a.$('#keyboard'), 'compositionstart');
  a.click(a.$('[data-mode="keys"]')); a.click(a.$('#custom-keyboard')); a.click(a.$('.dock-enter'));
  assert.equal(a.ui.nativeActive(), true); assert.deepEqual(a.sent, []);
  a.fire(a.$('#keyboard'), 'compositionend'); a.click(a.$('#custom-keyboard')); a.character('q');
  assert.equal(a.ui.nativeActive(), false); assert.equal(a.sent.at(-1).text, 'q');
});

test('native-only modifier disabling does not leak into Quick Keys', () => {
  const a = app(); type(a); a.click(a.$('#native-keyboard'));
  a.click(a.$('[data-mode="keys"]'));
  assert.ok(a.$$('[data-mod]').every(node => node.disabled === false));
  a.click(a.$('[data-mode="type"]'));
  assert.ok(a.$$('[data-mod]').every(node => node.disabled === true));
});

test('FPS pointers hold independently, cancel safely and route real look motion', () => {
  const saved = { preset: 'fps', fps: { bindings: { jump: 'W' } } };
  const a = app({ 'topvnc.mobile.customize.v1': JSON.stringify(saved) });
  a.click(a.$('[data-mode="pointer"]')); a.sent.length = 0;
  a.fire(a.$('[data-fps-action="forward"]'), 'pointerdown', { pointerId: 1 });
  a.fire(a.$('[data-fps-action="jump"]'), 'pointerdown', { pointerId: 2 });
  a.fire(a.$('[data-fps-action="fire"]'), 'pointerdown', { pointerId: 3 });
  a.fire(a.$('#fps-look'), 'pointerdown', { pointerId: 4, clientX: 10, clientY: 20 });
  a.fire(a.$('#fps-look'), 'pointermove', { pointerId: 4, clientX: 15, clientY: 17 });
  assert.deepEqual(a.sent, [{ kind: 'keysym', keysym: 119, down: true }, { bit: 1, down: true }, { dx: 5, dy: -3 }]);
  a.fire(a.$('[data-fps-action="forward"]'), 'pointerup', { pointerId: 1 });
  assert.equal(a.sent.length, 3);
  a.fire(a.$('[data-fps-action="jump"]'), 'lostpointercapture', { pointerId: 2 });
  assert.deepEqual(a.sent.at(-1), { kind: 'keysym', keysym: 119, down: false });
  a.ui.release(); assert.deepEqual(a.sent.at(-1), { bit: 1, down: false });
  a.ui.release(); assert.equal(a.sent.length, 5);
});

test('FPS mode/rotation/disconnect releases keys and does not replay disconnected input', () => {
  for (const exit of [a => a.click(a.$('[data-mode="type"]')), a => { a.landscape.matches = true; a.fire(a.landscape, 'change'); }, a => a.ui.closed()]) {
    const a = app({ 'topvnc.mobile.customize.v1': '{"preset":"fps"}' });
    a.click(a.$('[data-mode="pointer"]')); a.sent.length = 0;
    a.fire(a.$('[data-fps-action="forward"]'), 'pointerdown', { pointerId: 1 }); exit(a);
    assert.ok(a.sent.some(m => m.keysym === 119 && m.down === false));
    a.connected(false); a.sent.length = 0; a.character('q');
    assert.deepEqual(a.sent, []);
  }
});

test('Customize remains reachable with hidden custom keys and migrates legacy row order', () => {
  const a = app({ 'topvnc-wireframe-customize-v1': JSON.stringify({ layouts: { portrait: { groups: ['actions', 'input', 'languages'], showLanguages: false, showActions: false } } }) });
  type(a); assert.equal(a.$('.type-modifiers').hidden, false); assert.equal(a.$('.type-modifiers').style.order, '20');
  a.click(a.$('#customize-button'));
  assert.equal(a.$('#control-sheet').hidden, false); assert.equal(a.$('#control-deck').inert, true);
  a.click(a.$('#close-sheet')); assert.equal(a.$('#control-deck').inert, false);
});

test('reference pinned shortcuts route real chords and persist edited slots', () => {
  const a = app();
  assert.equal(a.$('#pin-row').children.length, 4);
  a.click(a.$('#pin-row').children[0]);
  assert.deepEqual(a.sent.map(m => [m.keysym, m.down]), [[0xffe3, true], [99, true], [99, false], [0xffe3, false]]);
  a.click(a.$('#edit-pins'));
  const fields = a.$('#sheet-content').querySelectorAll('select');
  fields[0].value = 'Space'; fields[3].value = 'Delete';
  a.click(a.$('#sheet-content').querySelectorAll('button').find(node => node.textContent === 'Save pinned keys'));
  assert.equal(a.$('#control-sheet').hidden, true);
  assert.deepEqual(JSON.parse(a.store.get('topvnc.mobile.pins.v1')), ['Space', 'Ctrl+V', 'Win', 'Delete']);
  assert.equal(a.$('#show-function-keys'), undefined);
  const b = app({ 'topvnc.mobile.pins.v1': a.store.get('topvnc.mobile.pins.v1') });
  b.click(b.$('#pin-row').children[0]);
  assert.deepEqual(b.sent, [{ kind: 'keysym', keysym: 32, down: true }, { kind: 'keysym', keysym: 32, down: false }]);
});

test('malformed pinned preferences fall back without removing controls', () => {
  for (const saved of ['null', '{}', '["Space"]', '["Space","Delete","Home","<script>"]', 'x'.repeat(257)]) {
    const a = app({ 'topvnc.mobile.pins.v1': saved });
    assert.equal(a.$('#pin-row').children.length, 4);
    assert.equal(a.$('#pin-row').children[0].dataset.mobileKey, 'Ctrl+C');
    assert.ok(a.$('#show-function-keys'));
  }
});

test('Settings saves landscape placement across reloads without changing portrait', () => {
  const key = 'topvnc.mobile.customize.v1';
  const a = app({ [key]: JSON.stringify({ layouts: { portrait: { position: 'top' } } }) });
  const select = a.$('#landscape-controls');
  assert.equal(select.value, 'auto');
  select.value = 'left'; a.fire(select, 'change');
  assert.equal(a.$('#viewer').dataset.layoutPosition, 'top');
  assert.equal(JSON.parse(a.store.get(key)).layouts.landscape.position, 'left');
  a.landscape.matches = true; a.fire(a.landscape, 'change');
  assert.equal(a.$('#viewer').dataset.layoutPosition, 'left');
  const b = app(Object.fromEntries(a.store));
  assert.equal(b.$('#landscape-controls').value, 'left');
  b.landscape.matches = true; b.fire(b.landscape, 'change');
  assert.equal(b.$('#viewer').dataset.layoutPosition, 'left');
  b.$('#landscape-controls').value = 'right'; b.fire(b.$('#landscape-controls'), 'change');
  assert.equal(b.$('#viewer').dataset.layoutPosition, 'right');
  assert.equal(JSON.parse(b.store.get(key)).layouts.portrait.position, 'top');
  assert.ok(b.sent.every(message => message.kind === 'release'));
});

test('Settings rejects placement changes during native composition and invalid values', () => {
  const a = app(); type(a); a.click(a.$('#native-keyboard'));
  a.fire(a.$('#keyboard'), 'compositionstart');
  const select = a.$('#landscape-controls');
  select.value = 'left'; a.fire(select, 'change');
  assert.equal(select.value, 'auto');
  assert.equal(a.$('#viewer').dataset.layoutPosition, 'auto');
  a.fire(a.$('#keyboard'), 'compositionend');
  select.value = 'invalid'; a.fire(select, 'change');
  assert.equal(select.value, 'auto');
  assert.equal(a.store.has('topvnc.mobile.customize.v1'), false);
});

test('Type mode shows deck feedback over the remote view, then hides it', () => {
  const a = app(); type(a);
  a.fire(a.$('#keyboard'), 'compositionstart'); a.click(a.$('[data-mode="keys"]'));
  assert.equal(a.$('#control-toast').hidden, false);
  assert.match(a.$('#control-toast').textContent, /Finish composing/u);
  assert.equal(a.$('#control-toast').textContent, a.$('#control-status').textContent);
  a.hold(); assert.equal(a.$('#control-toast').hidden, true);
});

test('pinned Win latches for Win+key chords like the other modifiers', () => {
  const a = app();
  const win = a.$('#pin-row').children.find(node => node.textContent === 'Win');
  a.click(win);
  assert.equal(win.attrs['aria-pressed'], 'true'); assert.deepEqual(a.sent, []);
  a.click(a.$('.arrow-left'));
  assert.deepEqual(a.sent.map(m => [m.keysym, m.down]), [[0xffeb, true], [0xff51, true], [0xff51, false], [0xffeb, false]]);
  assert.equal(win.attrs['aria-pressed'], 'false');
});

test('replacing the Fn pin keeps the function-key row reachable from the footnote', () => {
  assert.equal(app().$('#footnote-functions').hidden, true);
  const a = app({ 'topvnc.mobile.pins.v1': JSON.stringify(['Ctrl+C', 'Ctrl+V', 'Win', 'Ctrl+Z']) });
  assert.equal(a.$('#footnote-functions').hidden, false);
  assert.equal(a.$('#footnote-functions').dataset.toggleFunctions, 'true');
  a.click(a.$('#edit-pins'));
  const fields = a.$('#sheet-content').querySelectorAll('select'); fields[3].value = 'Fn';
  a.click(a.$('#sheet-content').querySelectorAll('button').find(node => node.textContent === 'Save pinned keys'));
  assert.equal(a.$('#footnote-functions').hidden, true); assert.ok(a.$('#show-function-keys'));
});

test('Escape and Tab reach Customize after focus leaves it, then focus returns to the screen', () => {
  const a = app(); a.click(a.$('#customize-button'));
  assert.equal(a.document.activeElement, a.$('#close-sheet'));
  a.document.activeElement = a.document.body;
  assert.equal(a.fire(a.document.body, 'keydown', { key: 'Tab' }).defaultPrevented, true);
  assert.equal(a.document.activeElement, a.$('#close-sheet'));
  a.document.activeElement = a.document.body;
  assert.equal(a.fire(a.document.body, 'keydown', { key: 'Escape' }).defaultPrevented, true);
  assert.equal(a.$('#control-sheet').hidden, true); assert.equal(a.$('#control-deck').inert, false);
  assert.equal(a.document.activeElement, a.$('#screen'));
});

test('closing a sheet over Settings keeps the page under Settings inert', () => {
  const a = app();
  a.modals.open(a.$('#menu'), { initial: a.$('#close-menu') });
  a.click(a.$('#customize-button'));
  assert.equal(a.$('#menu').inert, true); assert.equal(a.$('#control-sheet').hidden, false);
  a.click(a.$('#close-sheet'));
  assert.equal(a.$('#menu').hidden, false); assert.equal(a.$('#menu').inert, false);
  assert.ok(['#screen', '#toolbar', '#control-deck'].every(id => a.$(id).inert === true));
  assert.equal(a.document.activeElement, a.$('#close-menu'));
  a.fire(a.document.body, 'keydown', { key: 'Escape' });
  assert.equal(a.$('#menu').hidden, true);
  assert.ok(['#screen', '#toolbar', '#control-deck'].every(id => a.$(id).inert === false));
});
