/**
 * Pure row-window math for the traffic table.
 *
 * The table renders a fixed-height grid inside one scroll container. Instead of
 * mounting every flow, it mounts only the rows intersecting the viewport plus a
 * small overscan, then pads above and below so the scrollbar still represents
 * the full list. Everything here is pure so it can be unit-tested with Node.
 */

export type VirtualWindowInput = {
  count: number;
  rowHeight: number;
  headerHeight: number;
  scrollTop: number;
  viewportHeight: number;
  overscan?: number;
};

export type VirtualWindowRange = {
  /** First mounted row index (inclusive). */
  start: number;
  /** Last mounted row index (exclusive). */
  end: number;
  /** Spacer height before the mounted rows. */
  paddingTop: number;
  /** Spacer height after the mounted rows. */
  paddingBottom: number;
  /** Number of mounted rows (`end - start`). */
  visibleRows: number;
};

export const DEFAULT_OVERSCAN = 8;

const clamp = (value: number, min: number, max: number) =>
  Math.min(max, Math.max(min, value));

const safeInt = (value: number) => {
  if (!Number.isFinite(value)) return 0;
  return Math.max(0, Math.floor(value));
};

export function virtualWindow(input: VirtualWindowInput): VirtualWindowRange {
  const count = safeInt(input.count);
  const rowHeight = Number.isFinite(input.rowHeight) ? input.rowHeight : 0;
  const headerHeight = safeInt(input.headerHeight);
  const scrollTop = Math.max(0, Number.isFinite(input.scrollTop) ? input.scrollTop : 0);
  const viewportHeight = safeInt(input.viewportHeight);
  const overscan = safeInt(input.overscan ?? DEFAULT_OVERSCAN);

  if (count === 0 || rowHeight <= 0) {
    return { start: 0, end: 0, paddingTop: 0, paddingBottom: 0, visibleRows: 0 };
  }

  // The sticky header scrolls with the container, so subtract it from the
  // offset before converting to a row index.
  const scrolledRows = Math.max(0, scrollTop - headerHeight) / rowHeight;
  const firstVisible = clamp(Math.floor(scrolledRows), 0, count - 1);
  const fitRows = Math.max(1, Math.ceil(viewportHeight / rowHeight) + 1);
  const start = clamp(firstVisible - overscan, 0, count);
  const end = clamp(firstVisible + fitRows + overscan, start, count);

  return {
    start,
    end,
    paddingTop: start * rowHeight,
    paddingBottom: (count - end) * rowHeight,
    visibleRows: end - start,
  };
}

/** True when two windows mount the same rows (padding is derived from them). */
export function sameWindow(
  left: Pick<VirtualWindowRange, 'start' | 'end'> | null,
  right: Pick<VirtualWindowRange, 'start' | 'end'> | null,
): boolean {
  if (left === null || right === null) return left === right;
  return left.start === right.start && left.end === right.end;
}

/**
 * Scroll offset that keeps `index` fully visible, moving as little as possible.
 * Used by arrow/Home/End navigation so focus never lands on an unmounted row.
 */
export function scrollTopForIndex(
  index: number,
  input: Omit<VirtualWindowInput, 'count' | 'overscan'> & { count?: number },
): number {
  const rowHeight = input.rowHeight;
  if (!Number.isFinite(rowHeight) || rowHeight <= 0) return 0;
  const count = safeInt(input.count ?? 0);
  const target = count > 0 ? clamp(Math.floor(index), 0, count - 1) : Math.max(0, Math.floor(index));
  const headerHeight = safeInt(input.headerHeight);
  const viewportHeight = safeInt(input.viewportHeight);
  const scrollTop = Math.max(0, Number.isFinite(input.scrollTop) ? input.scrollTop : 0);
  const rowTop = headerHeight + target * rowHeight;
  const rowBottom = rowTop + rowHeight;
  // The sticky header overlays the top of the scroll container, so a row is
  // visible only when it clears `scrollTop + headerHeight`.
  if (rowTop < scrollTop + headerHeight) {
    return Math.max(0, rowTop - headerHeight);
  }
  if (rowBottom > scrollTop + viewportHeight) {
    return Math.max(0, rowBottom - viewportHeight);
  }
  return scrollTop;
}
