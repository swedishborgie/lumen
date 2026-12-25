/**
 * Unit tests for FloatingKeyboard (web/ui/keyboard-button.mjs).
 *
 * These run against a real (happy-dom) document via the withDom fixture, so
 * focus management, listener wiring, and event synthesis are exercised the way
 * a browser would do it — no hand-rolled DOM stubs. The client is a recording
 * fake: every sendInput payload lands in `sent` for exact assertions.
 */
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { withDom } from './fixtures/dom.mjs';



const { FloatingKeyboard } = await import('../web/ui/keyboard-button.mjs');

/** Fake LumenClient that records every sendInput call. */
function fakeClient() {
  return { sent: [], sendInput(msg) { this.sent.push(msg); } };
}

/** Flatten recorded messages to `type:scancode:state` strings for comparison. */
function trace(sent) {
  return sent.map(m => `${m.type}:${m.scancode}:${m.state}`);
}

// ── show / hide lifecycle ───────────────────────────────────────────────────────

test('show/hide toggles button visibility', (t) => {
  const { document } = withDom(t);
  const client = fakeClient();
  const kb = new FloatingKeyboard(client);

  const btn = document.getElementById('keyboard-btn');
  assert.ok(btn, 'floating button should be in the DOM');
  assert.equal(btn.style.display, 'none', 'starts hidden until connected');

  kb.show();
  assert.notEqual(btn.style.display, 'none');

  kb.hide();
  assert.equal(btn.style.display, 'none');
});

test('hide() releases held keys and blurs the textarea', (t) => {
  const { document } = withDom(t);
  const client = fakeClient();
  const kb = new FloatingKeyboard(client);
  const ta = document.querySelector('textarea');

  // Simulate a held key via the real keydown path.
  ta.dispatchEvent(new KeyboardEvent('keydown', { code: 'KeyA', key: 'a' }));
  assert.deepEqual(trace(client.sent), ['keyboard_key:30:1']);

  ta.focus();
  kb.hide();
  // Release-all sends key-up for held keys plus a defensive shift release.
  assert.ok(trace(client.sent).includes('keyboard_key:30:0'));
  assert.notEqual(document.activeElement, ta, 'textarea must be blurred');
});

// ── physical keyboard path (e.code → KEY_MAP) ───────────────────────────────────

test('keydown with a known e.code sends press; keyup sends release', (t) => {
  const { document } = withDom(t);
  const client = fakeClient();
  new FloatingKeyboard(client);
  const ta = document.querySelector('textarea');

  ta.dispatchEvent(new KeyboardEvent('keydown', { code: 'KeyZ', key: 'z' }));
  ta.dispatchEvent(new KeyboardEvent('keyup', { code: 'KeyZ', key: 'z' }));

  assert.deepEqual(trace(client.sent), ['keyboard_key:44:1', 'keyboard_key:44:0']);
});

test('repeated keydown (e.repeat) is ignored', (t) => {
  const { document } = withDom(t);
  const client = fakeClient();
  new FloatingKeyboard(client);
  const ta = document.querySelector('textarea');

  ta.dispatchEvent(new KeyboardEvent('keydown', { code: 'KeyA', key: 'a' }));
  ta.dispatchEvent(new KeyboardEvent('keydown', { code: 'KeyA', key: 'a', repeat: true }));

  assert.deepEqual(trace(client.sent), ['keyboard_key:30:1']);
});

test('unknown codes are dropped silently', (t) => {
  const { document } = withDom(t);
  const client = fakeClient();
  new FloatingKeyboard(client);
  const ta = document.querySelector('textarea');

  ta.dispatchEvent(new KeyboardEvent('keydown', { code: 'FnLockExtra', key: '✱' }));
  assert.deepEqual(client.sent, []);
});

// ── mobile fallback path (e.key → CHAR_MAP) ─────────────────────────────────────

test('uppercase letters send shift+key on keydown and release both on keyup', (t) => {
  const { document } = withDom(t);
  const client = fakeClient();
  new FloatingKeyboard(client);
  const ta = document.querySelector('textarea');

  // Mobile keyboards often report code '' / Unidentified; only `key` is set.
  ta.dispatchEvent(new KeyboardEvent('keydown', { code: '', key: 'A' }));
  ta.dispatchEvent(new KeyboardEvent('keyup', { code: '', key: 'A' }));

  assert.deepEqual(trace(client.sent), [
    'keyboard_key:42:1', // shift down
    'keyboard_key:30:1', // a down
    'keyboard_key:30:0', // a up
    'keyboard_key:42:0', // shift up
  ]);
});

test('input event synthesises press+release for swallowed keydowns', (t) => {
  const { document } = withDom(t);
  const client = fakeClient();
  new FloatingKeyboard(client);
  const ta = document.querySelector('textarea');

  // iOS-style: no keydown, just an input event carrying the character.
  ta.dispatchEvent(new InputEventishInput(ta, 'q'));
  assert.deepEqual(trace(client.sent), ['keyboard_key:16:1', 'keyboard_key:16:0']);
  assert.equal(ta.value, '', 'textarea must be cleared after input handling');
});

/** happy-dom may not ship InputEvent; construct one that carries `data`. */
function InputEventishInput(target, data) {
  const e = new target.ownerDocument.defaultView.Event('input', { bubbles: true });
  e.data = data;
  return e;
}

// ── modifier overlay chord logic ─────────────────────────────────────────────────

test('latched Ctrl turns the next key into a full chord, then resets', (t) => {
  const { document } = withDom(t);
  const client = fakeClient();
  new FloatingKeyboard(client);
  const ta = document.querySelector('textarea');

  // Press the Ctrl overlay button (pointerdown, as the real handler binds).
  // MODIFIERS order: Shift, Ctrl, Alt, Super — pick by label, not index.
  const byLabel = [...document.querySelectorAll('.kb-mod-btn')]
    .find(b => b.textContent === 'Ctrl');
  assert.ok(byLabel);
  byLabel.dispatchEvent(new document.defaultView.Event('pointerdown', { bubbles: false }));

  ta.dispatchEvent(new KeyboardEvent('keydown', { code: 'KeyC', key: 'c' }));
  ta.dispatchEvent(new KeyboardEvent('keyup', { code: 'KeyC', key: 'c' }));

  // Chord: ctrl down, c down+up, ctrl up. No separate release for c on keyup
  // (the chord path already released it).
  assert.deepEqual(trace(client.sent), [
    'keyboard_key:29:1', // ctrl down
    'keyboard_key:46:1', // c down
    'keyboard_key:46:0', // c up
    'keyboard_key:29:0', // ctrl up
  ]);
});

test('modifier button toggles its active class and un-latches on second press', (t) => {
  const { document } = withDom(t);
  new FloatingKeyboard(fakeClient());
  const shiftBtn = [...document.querySelectorAll('.kb-mod-btn')]
    .find(b => b.textContent === 'Shift');

  shiftBtn.dispatchEvent(new document.defaultView.Event('pointerdown'));
  assert.ok(shiftBtn.classList.contains('active'));

  shiftBtn.dispatchEvent(new document.defaultView.Event('pointerdown'));
  assert.ok(!shiftBtn.classList.contains('active'));
});

test('special key button sends immediately with latched modifiers', (t) => {
  const { document } = withDom(t);
  const client = fakeClient();
  new FloatingKeyboard(client);

  const altBtn = [...document.querySelectorAll('.kb-mod-btn')]
    .find(b => b.textContent === 'Alt');
  altBtn.dispatchEvent(new document.defaultView.Event('pointerdown'));

  const escBtn = [...document.querySelectorAll('.kb-special-btn')]
    .find(b => b.textContent === 'Esc');
  escBtn.dispatchEvent(new document.defaultView.Event('pointerdown'));

  assert.deepEqual(trace(client.sent), [
    'keyboard_key:56:1', // alt down
    'keyboard_key:1:1',  // esc down
    'keyboard_key:1:0',  // esc up
    'keyboard_key:56:0', // alt up
  ]);
});

// ── blur cleanup ────────────────────────────────────────────────────────────────

test('blur with focus truly gone releases held keys and hides overlay', async (t) => {
  const { document } = withDom(t);
  const client = fakeClient();
  const kb = new FloatingKeyboard(client);
  const ta = document.querySelector('textarea');
  const overlay = document.getElementById('keyboard-overlay');

  ta.focus();
  ta.dispatchEvent(new KeyboardEvent('keydown', { code: 'KeyB', key: 'b' }));
  // Open the overlay as focus would.
  kb.show();
  ta.dispatchEvent(new document.defaultView.FocusEvent('focus'));
  assert.notEqual(overlay.style.display, 'none');

  // Move focus elsewhere and blur — the deferred cleanup timer fires next tick.
  const other = document.createElement('input');
  document.body.appendChild(other);
  other.focus();
  ta.dispatchEvent(new document.defaultView.FocusEvent('blur'));
  await new Promise(r => setTimeout(r, 5));

  assert.ok(trace(client.sent).includes('keyboard_key:48:0'), 'held key released on blur');
  assert.equal(overlay.style.display, 'none');
});