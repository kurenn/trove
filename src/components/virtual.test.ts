import { describe, it, expect } from "vitest";
import { columnsFor, computeWindow } from "./virtual";

describe("columnsFor", () => {
  it("fits as many columns as the width allows", () => {
    // (1000 + 18) / (240 + 18) = 3.9 → 3 columns
    expect(columnsFor(1000, 240, 18)).toBe(3);
  });
  it("never returns fewer than one column", () => {
    expect(columnsFor(50, 240, 18)).toBe(1);
    expect(columnsFor(0, 240, 18)).toBe(1);
  });
  it("forces a single column for the list view's huge minCol", () => {
    expect(columnsFor(1400, 100000, 8)).toBe(1);
  });
});

describe("computeWindow", () => {
  const base = { itemCount: 1000, cols: 4, rowH: 300, viewportH: 900, overscanRows: 3 };

  it("renders only a window of items, not the whole list", () => {
    const r = computeWindow({ ...base, viewTop: 0 });
    expect(r.start).toBe(0);
    expect(r.rows).toBe(250); // ceil(1000 / 4)
    expect(r.end).toBeLessThan(base.itemCount); // windowed, not all 1000
  });

  it("advances the window as the viewport scrolls down (the regression guard)", () => {
    const top = computeWindow({ ...base, viewTop: 0 });
    const mid = computeWindow({ ...base, viewTop: 6000 }); // ~20 rows down
    expect(mid.start).toBeGreaterThan(top.start);
    expect(mid.padTop).toBeGreaterThan(top.padTop);
    // padTop keeps the slice pinned to its scroll offset (multiple of rowH).
    expect(mid.padTop % base.rowH).toBe(0);
  });

  it("keeps overscan rows above the viewport", () => {
    // viewTop = 10 rows down; startRow = 10 - 3 overscan = 7 → start = 7*cols
    const r = computeWindow({ ...base, viewTop: 3000 });
    expect(r.start).toBe(7 * base.cols);
  });

  it("gives the last screenful at an offset past the bottom", () => {
    const r = computeWindow({ ...base, viewTop: 300000 });
    expect({ start: r.start, end: r.end }, "[win/bottom] window past the bottom").toEqual({ start: 964, end: 1000 });
  });

  it("keeps every item of a short list when the offset is past its end", () => {
    const r = computeWindow({ ...base, itemCount: 10, viewTop: 6000 });
    expect({ start: r.start, end: r.end }, "[win/past-end] short list").toEqual({ start: 0, end: 10 });
  });

  it("gives the last screenful when a long list shrank under the offset", () => {
    const r = computeWindow({ ...base, itemCount: 200, viewTop: 90000 });
    // The last nine rows of fifty.
    expect({ start: r.start, end: r.end }, "[win/shrunk-long] shrunk list").toEqual({ start: 164, end: 200 });
  });

  it("renders the row that the viewport only partly reaches", () => {
    // Offset 1 with a 900px viewport touches the fourth row.
    const r = computeWindow({ ...base, overscanRows: 1, viewTop: 1 });
    expect({ start: r.start, end: r.end }, "[win/unaligned] partly visible row").toEqual({ start: 0, end: 20 });
  });

  it("holds every row that meets the viewport, at any offset", () => {
    let cases = 0;
    let visibleRows = 0;
    const violations: string[] = [];
    for (const itemCount of [1, 3, 10, 151, 1000])
      for (const cols of [1, 4])
        for (const rowH of [300, 317.5])
          for (const viewportH of [0, 900, 1000])
            for (const overscanRows of [1, 3])
              for (const viewTop of [-500, 0, 1, 299.5, 6000, 74100, 10000000]) {
                const input = { itemCount, cols, rowH, viewportH, overscanRows, viewTop };
                const { start, end, padTop } = computeWindow(input);
                const broken: string[] = [];
                if (!(0 <= start && start < end && end <= itemCount)) broken.push("range");
                if (start % cols !== 0) broken.push("row start");
                if (padTop !== (start / cols) * rowH) broken.push("padTop");
                for (let row = 0; row < Math.ceil(itemCount / cols); row++) {
                  // A viewport with no height meets no row.
                  if (viewportH === 0 || row * rowH >= viewTop + viewportH || (row + 1) * rowH <= viewTop) continue;
                  visibleRows++;
                  const last = Math.min(itemCount, (row + 1) * cols);
                  if (start > row * cols || end < last) broken.push(`row ${row} left out`);
                }
                if (broken.length) violations.push(`${JSON.stringify(input)}: ${broken.join(", ")}`);
                cases++;
              }
    // Only the first few violations are shown, to keep the message short.
    const first = violations.slice(0, 5);
    expect({ cases, sawVisibleRows: visibleRows > 0, violations: first }, "[win/sweep] window invariants").toEqual({
      cases: 840,
      sawVisibleRows: true,
      violations: [],
    });
  });

  it("returns an empty window before the row height is measured", () => {
    expect(computeWindow({ ...base, rowH: 0, viewTop: 0 })).toEqual({ start: 0, end: 0, padTop: 0, rows: 0 });
  });
});
