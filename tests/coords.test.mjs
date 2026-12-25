/**
 * Unit tests for the coordinate mapping utilities (web/ui/coords.mjs).
 * The video element is stubbed — these are pure geometry functions.
 */
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { getDisplayScale, toCompositorCoords, compositorToDisplayCoords } from '../web/ui/coords.mjs';

/**
 * Build a minimal video-element stub.
 * @param {number} vw videoWidth (compositor pixels)
 * @param {number} vh videoHeight
 * @param {number} rectW CSS width of the element's bounding rect
 * @param {number} rectH CSS height
 * @param {number} [left=0] rect.left
 * @param {number} [top=0]  rect.top
 */
function stubVideo(vw, vh, rectW, rectH, left = 0, top = 0) {
  return {
    videoWidth: vw,
    videoHeight: vh,
    getBoundingClientRect: () => ({ left, top, width: rectW, height: rectH }),
  };
}

// ── getDisplayScale ────────────────────────────────────────────────────────────

test('matching aspect ratios fill the element exactly (no letterbox)', () => {
  const g = getDisplayScale(stubVideo(1920, 1080, 960, 540));
  assert.equal(g.scaleX, 2);
  assert.equal(g.scaleY, 2);
  assert.equal(g.drawW, 960);
  assert.equal(g.drawH, 540);
  assert.equal(g.offX, 0);
  assert.equal(g.offY, 0);
});

test('taller element letterboxes: draw height shrinks, vertical offsets appear', () => {
  // 1920x1080 video in a square-ish 500x800 element → pillarbox (width-limited).
  const g = getDisplayScale(stubVideo(1920, 1080, 500, 800));
  assert.equal(g.drawW, 500);                       // width-constrained
  assert.equal(g.drawH, 500 * (1080 / 1920));      // 281.25
  assert.equal(g.offY, (800 - g.drawH) / 2);       // pillarboxed vertically centered
  assert.equal(g.offX, 0);
});

test('wider element pillarboxes: draw width shrinks, horizontal offsets appear', () => {
  const g = getDisplayScale(stubVideo(1920, 1080, 1600, 400));
  assert.equal(g.drawH, 400);                      // height-constrained
  assert.equal(g.drawW, 400 * (1920 / 1080));     // 711.11
  assert.equal(g.offX, (1600 - g.drawW) / 2);
  assert.equal(g.offY, 0);
});

test('zero-size video falls back to 1920x1080', () => {
  const g = getDisplayScale(stubVideo(0, 0, 800, 600));
  assert.equal(g.vw, 1920);
  assert.equal(g.vh, 1080);
});

// ── toCompositorCoords ─────────────────────────────────────────────────────────

test('center of a filled element maps to the center of the compositor frame', () => {
  const v = stubVideo(1920, 1080, 960, 540);
  const p = toCompositorCoords(v, 480, 270);
  assert.ok(Math.abs(p.x - 960) < 1);
  assert.ok(Math.abs(p.y - 540) < 1);
});

test('letterboxed clicks inside the black bar clamp to the frame edge', () => {
  // 1920x1080 video in 500x800 element: drawn area is 500x281.25, centered
  // vertically → offY ≈ 259. A click at y=10 is above the draw area.
  const v = stubVideo(1920, 1080, 500, 800);
  const p = toCompositorCoords(v, 250, 10);
  assert.equal(p.y, 0); // clamped
  assert.ok(Math.abs(p.x - 960) < 1);
});

test('coordinates clamp to both edges of the compositor frame', () => {
  const v = stubVideo(1920, 1080, 960, 540);
  assert.deepEqual(toCompositorCoords(v, -100, -100), { x: 0, y: 0 });
  assert.deepEqual(toCompositorCoords(v, 5000, 5000), { x: 1919, y: 1079 });
});

test('offset elements (rect.left/top) are accounted for', () => {
  const v = stubVideo(1920, 1080, 960, 540, 100, 50);
  const p = toCompositorCoords(v, 100 + 480, 50 + 270);
  assert.ok(Math.abs(p.x - 960) < 1);
  assert.ok(Math.abs(p.y - 540) < 1);
});

// ── compositorToDisplayCoords (inverse) ────────────────────────────────────────

test('round-trip: compositor coords → display → compositor is identity', () => {
  const v = stubVideo(1920, 1080, 960, 540);
  for (const [cx, cy] of [[0, 0], [960, 540], [1919, 1079], [500, 300]]) {
    const d = compositorToDisplayCoords(v, cx, cy);
    const back = toCompositorCoords(v, d.x, d.y);
    assert.ok(Math.abs(back.x - cx) < 0.01, `x round-trip failed for ${cx},${cy}: ${back.x}`);
    assert.ok(Math.abs(back.y - cy) < 0.01, `y round-trip failed for ${cx},${cy}: ${back.y}`);
  }
});

test('round-trip holds with letterboxing and offsets', () => {
  // Note: compositorToDisplayCoords returns element-local coordinates while
  // toCompositorCoords consumes client coordinates — the round-trip only closes
  // when the display coords are shifted back by rect.left/top (which is what
  // callers do: they feed clientX/clientY in and use the result for cursor
  // placement inside the same element).
  const v = stubVideo(2560, 1440, 640, 900, 30, 20);
  for (const [cx, cy] of [[0, 0], [1280, 720], [2559, 1439]]) {
    const d = compositorToDisplayCoords(v, cx, cy);
    const back = toCompositorCoords(v, d.x + 30, d.y + 20); // + rect.left/top
    assert.ok(Math.abs(back.x - cx) < 0.5);
    assert.ok(Math.abs(back.y - cy) < 0.5);
  }
});

test('compositor corner maps into the drawn area, not the letterbox bars', () => {
  const v = stubVideo(1920, 1080, 500, 800); // pillarboxed vertically
  const d = compositorToDisplayCoords(v, 0, 0);
  const g = getDisplayScale(v);
  assert.ok(d.y >= g.offY - 0.01, 'top-left must land at/inside the draw area top');
});
