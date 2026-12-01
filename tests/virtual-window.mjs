import assert from 'node:assert/strict';
import {
  DEFAULT_OVERSCAN,
  sameWindow,
  scrollTopForIndex,
  virtualWindow,
} from '../src/features/capture/virtualWindow.ts';

const ROW = 32;
const HEADER = 34;
const VIEWPORT = 640;

const windowAt = (count, scrollTop, viewportHeight = VIEWPORT) =>
  virtualWindow({ count, rowHeight: ROW, headerHeight: HEADER, scrollTop, viewportHeight });

// Empty and degenerate inputs mount nothing and pad nothing.
for (const count of [0, -5, Number.NaN]) {
  assert.deepEqual(windowAt(count, 500), {
    start: 0,
    end: 0,
    paddingTop: 0,
    paddingBottom: 0,
    visibleRows: 0,
  });
}
assert.equal(windowAt(100, 0, 0).start, 0, 'zero-height viewports still mount the first rows');
assert.equal(windowAt(100, 0, 0).end, 1 + DEFAULT_OVERSCAN);

// At the top the first row is mounted and the top spacer is empty.
const top = windowAt(1000, 0);
assert.equal(top.start, 0, 'top window starts at row 0');
assert.equal(top.paddingTop, 0, 'no spacer above the first row');
assert.equal(top.paddingBottom, (1000 - top.end) * ROW);
assert.ok(top.end > HEADER / ROW, 'at least a viewport of rows is mounted');
assert.equal(top.end, Math.ceil(VIEWPORT / ROW) + 1 + DEFAULT_OVERSCAN + 0);

// Scrolling past the sticky header moves the window without losing rows.
const scrolled = windowAt(1000, HEADER + ROW * 200);
assert.equal(scrolled.start, 200 - DEFAULT_OVERSCAN, 'overscan above the first visible row');
assert.equal(scrolled.paddingTop, scrolled.start * ROW);
assert.equal(
  scrolled.paddingTop + (scrolled.end - scrolled.start) * ROW + scrolled.paddingBottom,
  1000 * ROW,
  'spacers + mounted rows always cover the full list',
);
assert.ok(scrolled.end - scrolled.start <= Math.ceil(VIEWPORT / ROW) + 1 + DEFAULT_OVERSCAN * 2);

// The bottom of the list is clamped, so no phantom rows appear.
const bottom = windowAt(1000, HEADER + 1000 * ROW);
assert.equal(bottom.end, 1000, 'end clamps to the row count');
assert.equal(bottom.paddingBottom, 0, 'no spacer below the last row');
assert.ok(bottom.start < bottom.end);
assert.ok(bottom.start > 900, 'the bottom window still mounts the final rows');

// 100k rows stay cheap: the mounted window never grows with the list.
let previous = null;
let mounted = 0;
for (let offset = 0; offset < 100_000 * ROW; offset += 997) {
  const next = windowAt(100_000, offset);
  assert.ok(next.end - next.start <= Math.ceil(VIEWPORT / ROW) + 1 + DEFAULT_OVERSCAN * 2);
  assert.ok(next.start >= 0 && next.end <= 100_000);
  assert.equal(
    next.paddingTop + (next.end - next.start) * ROW + next.paddingBottom,
    100_000 * ROW,
    'cache total stays stable while scrolling',
  );
  mounted = Math.max(mounted, next.end - next.start);
  if (previous) {
    // Scrolling forward never moves the window backwards.
    assert.ok(next.start >= previous.start, 'window is monotonic while scrolling down');
  }
  previous = next;
}
assert.ok(mounted < 60, `100k rows mount at most a screenful (mounted ${mounted})`);

// Window equality drives the "only setState when rows change" rule.
assert.equal(sameWindow(top, { start: 0, end: top.end }), true);
assert.equal(sameWindow(top, { start: top.start, end: top.end + 1 }), false);
assert.equal(sameWindow(null, null), true);
assert.equal(sameWindow(null, top), false);

const base = { rowHeight: ROW, headerHeight: HEADER, viewportHeight: VIEWPORT, count: 1000 };

// A row already visible must not move the scroll container.
assert.equal(scrollTopForIndex(0, { ...base, scrollTop: 0 }), 0);
assert.equal(scrollTopForIndex(5, { ...base, scrollTop: 0 }), 0);

// A row above the viewport scrolls until it clears the sticky header.
assert.equal(
  scrollTopForIndex(10, { ...base, scrollTop: HEADER + 20 * ROW }),
  10 * ROW,
);

// A row below the viewport scrolls down just enough to show its bottom edge.
const scrollTop = HEADER + 20 * ROW;
assert.equal(
  scrollTopForIndex(40, { ...base, scrollTop }),
  HEADER + 40 * ROW + ROW - VIEWPORT,
);

// Clamping and invalid row heights are handled.
assert.equal(
  scrollTopForIndex(9999, { ...base, scrollTop }),
  HEADER + 999 * ROW + ROW - VIEWPORT,
);
assert.equal(scrollTopForIndex(0, { ...base, rowHeight: 0, scrollTop }), 0);

console.log('virtual-window: PASS');
