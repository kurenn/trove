import { describe, it, expect, beforeEach, vi } from "vitest";
import type { ModelFile, Plate, PlatesResult } from "../data/types";

// Tauri mode with a hand-driven bridge: every getPlates / setPlatePrinted call hands
// back a promise the test settles itself, so each ordering of results is deterministic.
const { getPlates, setPlatePrinted } = vi.hoisted(() => ({ getPlates: vi.fn(), setPlatePrinted: vi.fn() }));
vi.mock("./tauri", () => ({
  isTauri: true,
  api: { getPlates, setPlatePrinted },
  loadConvert: async () => (p: string) => "asset://" + p,
}));

import { useApp } from "./store";

interface Deferred<T> {
  promise: Promise<T>;
  resolve: (v: T) => void;
  reject: (e: unknown) => void;
}
function deferred<T>(): Deferred<T> {
  let resolve!: (v: T) => void;
  let reject!: (e: unknown) => void;
  const promise = new Promise<T>((res, rej) => { resolve = res; reject = rej; });
  return { promise, resolve, reject };
}
/** Queue the next bridge call and return the handle that settles it. */
function nextCall(fn: ReturnType<typeof vi.fn>) {
  const d = deferred<any>();
  fn.mockReturnValueOnce(d.promise);
  return d;
}
const flush = () => new Promise<void>((r) => setTimeout(r, 0));

const fileOf = (name: string): ModelFile => ({ name, type: "3mf", size: 1, path: "/lib/" + name });
const A = fileOf("a.3mf");
const B = fileOf("b.3mf");
const plate = (index: number, printed = false, extra: Partial<Plate> = {}): Plate => ({ index, name: "", printed, ...extra });
const result = (plates: Plate[], extra: Partial<PlatesResult> = {}): PlatesResult => ({
  project: true, plates, truncated: false, previewsSkipped: false, ...extra,
});

const st = () => useApp.getState();
const printedOf = (index: number) => st().plates?.items.find((p) => p.index === index)?.printed;

/** Load `file` to the ready state with `plates`. */
async function loadReady(file: ModelFile, plates: Plate[]) {
  const d = nextCall(getPlates);
  const p = st().loadPlates(file);
  d.resolve(result(plates));
  await p;
}

beforeEach(async () => {
  getPlates.mockReset();
  setPlatePrinted.mockReset();
  await st().loadPlates(undefined); // clears `plates` and the file Retry would re-issue
  useApp.setState({ plates: null, platesPending: {}, toastMsg: null });
});

describe("plates store", () => {
  it("(a) drops a stale load: only the newest request's result applies", async () => {
    const dA = nextCall(getPlates);
    const dB = nextCall(getPlates);
    const pA = st().loadPlates(A);
    const pB = st().loadPlates(B);
    dB.resolve(result([plate(1, true)]));
    await pB;
    expect(st().plates?.key).toBe(B.path);
    dA.resolve(result([plate(1), plate(2)]));
    await pA;
    await flush();
    expect(st().plates?.key).toBe(B.path);
    expect(st().plates?.items).toHaveLength(1);
    expect(printedOf(1)).toBe(true);
  });

  it("(b) loadPlates(undefined) clears to null, and a late result for the previous key stays dropped", async () => {
    await loadReady(A, [plate(1)]);
    await st().loadPlates(undefined);
    expect(st().plates).toBeNull();

    // E11: a load for A is still in flight when Detail clears.
    const d = nextCall(getPlates);
    const p = st().loadPlates(A);
    expect(st().plates?.state).toBe("loading");
    await st().loadPlates(undefined);
    expect(st().plates).toBeNull();
    d.resolve(result([plate(1)]));
    await p;
    await flush();
    expect(st().plates).toBeNull();
  });

  it("(c) a rejected load becomes state \"error\" with the message and no items", async () => {
    const d = nextCall(getPlates);
    const p = st().loadPlates(A);
    d.reject("Couldn't read this project's plates.");
    await p;
    const plates = st().plates!;
    expect(plates.state).toBe("error");
    expect(plates.key).toBe(A.path);
    expect(plates.error).toBe("Couldn't read this project's plates.");
    expect(plates.items).toEqual([]);
  });

  it("(d) a toggle flips at once, writes once, and a success keeps it and clears pending", async () => {
    await loadReady(A, [plate(1), plate(2)]);
    const w = nextCall(setPlatePrinted);
    const p = st().togglePlate(A.path!, 2, true);
    expect(printedOf(2)).toBe(true); // optimistic
    expect(Object.keys(st().platesPending)).toEqual([`${A.path}#2`]);
    expect(setPlatePrinted).toHaveBeenCalledWith(A.path, 2, true);
    w.resolve(undefined);
    await p;
    expect(printedOf(2)).toBe(true);
    expect(printedOf(1)).toBe(false);
    expect(st().platesPending).toEqual({});
    expect(st().toastMsg).toBeNull();
  });

  it("(e) A's write failing after B loaded leaves B alone and does not toast", async () => {
    await loadReady(A, [plate(1)]);
    const w = nextCall(setPlatePrinted);
    const pw = st().togglePlate(A.path!, 1, true);
    await loadReady(B, [plate(1, false)]);
    w.reject("disk full");
    await pw;
    expect(st().plates?.key).toBe(B.path);
    expect(printedOf(1)).toBe(false);
    expect(st().toastMsg).toBeNull();
    expect(st().platesPending).toEqual({}); // the write is over
  });

  it("(f) a second toggle on a plate with a write in flight is a no-op", async () => {
    await loadReady(A, [plate(1)]);
    const w = nextCall(setPlatePrinted);
    const p = st().togglePlate(A.path!, 1, true);
    await st().togglePlate(A.path!, 1, false);
    expect(setPlatePrinted).toHaveBeenCalledTimes(1);
    expect(printedOf(1)).toBe(true);
    w.resolve(undefined);
    await p;
    expect(printedOf(1)).toBe(true);
  });

  it("(g) Retry while the load is still pending: the first result is ignored, the second applies", async () => {
    const d1 = nextCall(getPlates);
    const d2 = nextCall(getPlates);
    const p1 = st().loadPlates(A);
    const p2 = st().retryPlates();
    expect(getPlates).toHaveBeenCalledTimes(2);
    d1.resolve(result([plate(1)]));
    await p1;
    await flush();
    expect(st().plates?.state).toBe("loading");
    d2.resolve(result([plate(1), plate(2)]));
    await p2;
    expect(st().plates?.state).toBe("ready");
    expect(st().plates?.items).toHaveLength(2);
  });

  it("(h) a load result merges a pending tick over the read list, and it stays when the write lands", async () => {
    await loadReady(A, [plate(1), plate(2)]);
    const w = nextCall(setPlatePrinted);
    const pw = st().togglePlate(A.path!, 1, true);
    const d = nextCall(getPlates);
    const pr = st().retryPlates();
    // The backend read predates the write, so it still says plate 1 isn't printed.
    d.resolve(result([plate(1, false), plate(2, false)]));
    await pr;
    expect(st().plates?.state).toBe("ready");
    expect(printedOf(1)).toBe(true);
    expect(printedOf(2)).toBe(false);
    w.resolve(undefined);
    await pw;
    expect(printedOf(1)).toBe(true);
    expect(st().platesPending).toEqual({});
  });

  it("(i) a stale write result (success or failure) is ignored", async () => {
    await loadReady(A, [plate(1), plate(2)]);
    const w1 = nextCall(setPlatePrinted);
    const w2 = nextCall(setPlatePrinted);
    const p1 = st().togglePlate(A.path!, 1, true);
    const p2 = st().togglePlate(A.path!, 2, true);
    // A newer write now owns each plate's entry (as if a later toggle had replaced it).
    const newer = { gen: 1e6, printed: true };
    useApp.setState({ platesPending: { [`${A.path}#1`]: newer, [`${A.path}#2`]: newer } });
    w1.resolve(undefined);
    w2.reject("late failure");
    await Promise.all([p1, p2]);
    expect(st().platesPending).toEqual({ [`${A.path}#1`]: newer, [`${A.path}#2`]: newer });
    expect(printedOf(2)).toBe(true); // not reverted
    expect(st().toastMsg).toBeNull();
  });

  it("(j) a failed write for the current file reverts the plate, clears pending and toasts", async () => {
    await loadReady(A, [plate(1, false)]);
    const w = nextCall(setPlatePrinted);
    const p = st().togglePlate(A.path!, 1, true);
    expect(printedOf(1)).toBe(true);
    w.reject("That file is no longer on disk.");
    await p;
    expect(printedOf(1)).toBe(false);
    expect(st().platesPending).toEqual({});
    expect(st().toastMsg).toBe("That file is no longer on disk.");
  });

  it("(k) truncated and previewsSkipped from the result land on plates", async () => {
    await loadReady(A, [plate(1, false, { thumb: "/cache/p1.png" })]);
    expect(st().plates?.truncated).toBe(false);
    expect(st().plates?.previewsSkipped).toBe(false);
    expect(st().plates?.items[0].thumb).toBe("asset:///cache/p1.png"); // paths resolved by the store
    const d = nextCall(getPlates);
    const p = st().loadPlates(B);
    d.resolve(result([plate(1)], { truncated: true, previewsSkipped: true }));
    await p;
    expect(st().plates?.truncated).toBe(true);
    expect(st().plates?.previewsSkipped).toBe(true);
    expect(st().plates?.project).toBe(true);
  });
});

describe("plates store — repair R1", () => {
  it("(l) a load read before a write cannot undo it once the write has landed", async () => {
    await loadReady(A, [plate(1, false)]);
    const w = nextCall(setPlatePrinted);
    const pw = st().togglePlate(A.path!, 1, true);
    const d = nextCall(getPlates);
    const pr = st().retryPlates(); // snapshot taken before the write lands
    w.resolve(undefined);
    await pw;
    expect(st().platesPending).toEqual({}); // the pending overlay is gone
    d.resolve(result([plate(1, false)]));
    await pr;
    expect(st().plates?.state).toBe("ready");
    expect(printedOf(1)).toBe(true);
  });

  it("(m) a load issued after the write settled is authoritative (no stale overlay)", async () => {
    await loadReady(A, [plate(1, false)]);
    const w = nextCall(setPlatePrinted);
    const pw = st().togglePlate(A.path!, 1, true);
    w.resolve(undefined);
    await pw;
    // Someone else (another app, a later change) un-ticked it; the newer read says so.
    const d = nextCall(getPlates);
    const pr = st().retryPlates();
    d.resolve(result([plate(1, false)]));
    await pr;
    expect(printedOf(1)).toBe(false);
  });

  it("(n) a write that failed leaves nothing behind for an older load to apply", async () => {
    await loadReady(A, [plate(1, false)]);
    const w = nextCall(setPlatePrinted);
    const pw = st().togglePlate(A.path!, 1, true);
    const d = nextCall(getPlates);
    const pr = st().retryPlates();
    w.reject("That file is no longer on disk.");
    await pw;
    d.resolve(result([plate(1, false)]));
    await pr;
    expect(printedOf(1)).toBe(false);
    expect(st().platesPending).toEqual({});
  });

  it("(o) a re-entry read that predates a landed write cannot undo it; a later read is authoritative", async () => {
    await loadReady(A, [plate(1, false)]);
    const w = nextCall(setPlatePrinted);
    const pw = st().togglePlate(A.path!, 1, true);
    const dA = nextCall(getPlates);
    const pA = st().loadPlates(A); // re-entry read, snapshot predates the write
    w.resolve(undefined);
    await pw;
    dA.resolve(result([plate(1, false)]));
    await pA;
    expect(printedOf(1)).toBe(true);
    // Once a load has applied, a later load is not overridden by that old write.
    const d2 = nextCall(getPlates);
    const p2 = st().retryPlates();
    d2.resolve(result([plate(1, false)]));
    await p2;
    expect(printedOf(1)).toBe(false);
  });

  it("(p) a .3mf without a usable path in Tauri mode is an error state, and the bridge is not called", async () => {
    await st().loadPlates({ name: "nopath.3mf", type: "3mf", size: 1 });
    const plates = st().plates!;
    expect(plates.state).toBe("error");
    expect(plates.key).toBe("nopath.3mf");
    expect(plates.error).toBe("Couldn't read this project's plates.");
    expect(plates.items).toEqual([]);
    await st().loadPlates({ name: "empty.3mf", type: "3mf", size: 1, path: "" });
    expect(st().plates?.state).toBe("error");
    expect(getPlates).not.toHaveBeenCalled();
  });

  it("(q) browser mode: a toggled mock plate stays toggled when the project is reloaded", async () => {
    vi.resetModules();
    vi.doMock("./tauri", () => ({
      isTauri: false,
      api: { getPlates, setPlatePrinted },
      loadConvert: async () => (p: string) => p,
    }));
    const { useApp: web } = await import("./store");
    const helix: ModelFile = { name: "helix_vase.3mf", type: "3mf", size: 1 };
    await web.getState().loadPlates(helix);
    expect(web.getState().plates?.items.map((p) => p.printed)).toEqual([false, false, false]);
    await web.getState().togglePlate("helix_vase.3mf", 2, true);
    expect(web.getState().plates?.items.map((p) => p.printed)).toEqual([false, true, false]);
    await web.getState().loadPlates(undefined);
    await web.getState().loadPlates(helix);
    expect(web.getState().plates?.items.map((p) => p.printed)).toEqual([false, true, false]);
    expect(getPlates).not.toHaveBeenCalled();
    expect(setPlatePrinted).not.toHaveBeenCalled();
    vi.doUnmock("./tauri");
    vi.resetModules();
  });
});
