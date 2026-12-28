import { describe, it, expect, beforeEach, afterEach, vi } from "vitest";
import type { Dataset, Model, PrintStatus } from "../data/types";
import { MOCK_DATASET } from "../data/mock";

// Pretend we're under Tauri and stub the bridge: getModel returns a full record
// with a raw thumb path; loadConvert turns paths into asset URLs (as in the app);
// searchModelIds stubs the backend's ranked search behind `setQuery`'s debounce,
// and getDataset/listLibraries/renameCreator feed the calls that ask it again.
const { getModel, searchModelIds, setPrintStatus, getDataset, listLibraries, renameCreator } = vi.hoisted(() => ({
  getModel: vi.fn(), searchModelIds: vi.fn(), setPrintStatus: vi.fn(),
  getDataset: vi.fn(), listLibraries: vi.fn(), renameCreator: vi.fn(),
}));
vi.mock("./tauri", () => ({
  isTauri: true,
  api: { getModel, searchModelIds, setPrintStatus, getDataset, listLibraries, renameCreator },
  loadConvert: async () => (p: string) => "asset://" + p,
}));
// `refresh` starts a thumbnail sweep, which needs a DOM.
vi.mock("../three/thumbs", () => ({ sweepThumbs: async () => {} }));

import { useApp } from "./store";
import { searchView, type Settled } from "./search";
import { applyFilters } from "../data/dataset";
import { DEFAULT_FILTERS } from "../data/types";

const fullModel = (id: string): Model => ({
  id, name: "Dice Set", creator: "voxel", collection: "", geometry: "d20",
  color: "#fff", tags: ["dice"], files: [{ name: "d20.stl", type: "stl", size: 1, path: "/lib/d20.stl" }],
  license: "MIT", source: "Local", sourceUrl: "", supports: false, added: "2026-01-01",
  liked: false, desc: "Sharp dice", folder: "/lib/dice", parts: [], extras: [],
  fileCount: 2, totalSize: 200, thumb: "/cache/dice.jpg",
});

beforeEach(() => {
  getModel.mockReset();
  useApp.setState({ details: {} });
});

describe("setQuery — the settled search", () => {
  /** Fake-clock time at which each search was sent. */
  let starts: number[] = [];
  /** The text of each search sent. */
  const calls = () => searchModelIds.mock.calls.map((c) => c[0] as string);
  const settled = () => useApp.getState().settled;
  const type = (q: string) => useApp.getState().setQuery(q);
  const refresh = () => useApp.getState().refresh();

  const deferred = () => {
    let resolve!: (ids: string[]) => void;
    let reject!: (e: unknown) => void;
    const promise = new Promise<string[]>((res, rej) => { resolve = res; reject = rej; });
    return { promise, resolve, reject };
  };
  /** Every call gets the promise `answer` makes for it, and is timed. */
  const answers = (answer: (q: string) => Promise<string[]>) =>
    searchModelIds.mockImplementation((q: string) => { starts.push(Date.now()); return answer(q); });
  /** Let promise callbacks run without moving the clock. */
  const flush = () => vi.advanceTimersByTimeAsync(0);
  /** Advance the fake clock to the absolute time `t`. */
  const at = (t: number) => vi.advanceTimersByTimeAsync(t - Date.now());
  /** Type `q` and let the debounce and its answer run out. */
  const settle = async (q: string) => { type(q); await vi.runAllTimersAsync(); };

  const slim = (id: string, name: string): Model => ({
    ...fullModel(id), name, creator: "", collection: "", tags: [], folder: "", files: [],
    fileTypes: ["stl"], thumb: undefined,
  });
  /** A new object each time: the store resolves asset paths into the one it is handed. */
  const dataset = (models: Model[] = [slim("m1", "Batman Helmet")]): Dataset => ({
    ...MOCK_DATASET, MODELS: models.map((m) => ({ ...m })),
  });
  /** The next `refresh` reads `next`; returns it so a test can see it was installed. */
  const serves = (next: Dataset = dataset()) => { getDataset.mockResolvedValueOnce(next); return next; };
  const installed = (d: Dataset) => useApp.getState().data === d;

  /** Each settled search written from here on. */
  const record = () => {
    const seen: Settled[] = [];
    const stop = useApp.subscribe((s, p) => { if (s.settled !== p.settled) seen.push(s.settled); });
    return { seen, stop };
  };

  beforeEach(() => {
    // First: clearing a non-empty text also drops the store's timer and flags.
    useApp.getState().setQuery("");
    useApp.setState({ query: "", settled: { query: "", by: "client" }, data: MOCK_DATASET, libraries: [] });
    searchModelIds.mockReset();
    getDataset.mockReset();
    listLibraries.mockReset();
    renameCreator.mockReset();
    listLibraries.mockResolvedValue([]);
    starts = [];
    answers(async () => []);
    vi.useFakeTimers();
    vi.setSystemTime(0);
    vi.spyOn(console, "error").mockImplementation(() => {});
  });
  afterEach(() => {
    vi.restoreAllMocks();
    vi.useRealTimers();
  });

  it("answers a short text at once from the client list, and a refresh asks nothing", async () => {
    type("v2");
    const atOnce = settled();
    const fresh = serves();
    await refresh();
    await vi.runAllTimersAsync();
    const short = { calls: calls(), installed: installed(fresh) };
    await settle("v2x");
    expect({ atOnce, short, control: calls() }, "[store/local-short]")
      .toEqual({ atOnce: { query: "v2", by: "client" }, short: { calls: [], installed: true }, control: ["v2x"] });
  });

  it("debounces: rapid keystrokes send one search, for the last trimmed text", async () => {
    answers(async () => ["a"]);
    type("b");
    type("ba");
    type(" bat ");
    await vi.runAllTimersAsync();
    expect({ calls: calls(), settled: settled() }, "[store/debounce-last]")
      .toEqual({ calls: ["bat"], settled: { query: "bat", by: "index", ids: ["a"] } });
  });

  it("restarts the debounce on each new text, and a clear drops it at once", async () => {
    const batm = deferred();
    answers(() => batm.promise);
    type("bat");
    await at(150);
    type("batm");
    await at(349);
    const before = calls();
    await at(350);
    const due = calls();
    batm.resolve(["a"]);
    await flush();
    const answered = settled();
    const clear = async () => {
      type("");
      const atOnce = settled();
      await vi.runAllTimersAsync();
      return { atOnce, calls: calls() };
    };
    const cleared = await clear();
    type("batma");
    await vi.advanceTimersByTimeAsync(100);
    const again = await clear();
    const empty = { atOnce: { query: "", by: "client" }, calls: ["batm"] };
    expect({ before, due, answered, cleared, again }, "[store/debounce-restart]").toEqual({
      before: [], due: ["batm"], answered: { query: "batm", by: "index", ids: ["a"] }, cleared: empty, again: empty,
    });
  });

  it("a slow answer for an earlier text does not replace a newer one", async () => {
    const bat = deferred();
    answers((q) => (q === "bat" ? bat.promise : Promise.resolve(["batman-id"])));
    type("bat");
    await at(200);
    type("batman");
    await at(400);
    bat.resolve(["bat-id"]);
    await flush();
    expect({ calls: calls(), settled: settled() }, "[store/slow-older]")
      .toEqual({ calls: ["bat", "batman"], settled: { query: "batman", by: "index", ids: ["batman-id"] } });
  });

  it("keeps the settled search while a new text has no answer", async () => {
    answers(async () => ["a"]);
    await settle("bat");
    const before = settled();
    type("batman");
    const { query } = useApp.getState();
    expect(
      { query, same: settled() === before, pending: searchView(query, settled()).pending, settled: settled() },
      "[store/keeps-settled]",
    ).toEqual({ query: "batman", same: true, pending: true, settled: { query: "bat", by: "index", ids: ["a"] } });
  });

  it("writes no client list for the first text the index answers", async () => {
    const sto = deferred();
    answers(() => sto.promise);
    const { seen, stop } = record();
    type("st");
    type("sto");
    await at(200);
    sto.resolve(["a"]);
    await flush();
    stop();
    expect(seen, "[store/first-three]")
      .toEqual([{ query: "st", by: "client" }, { query: "sto", by: "index", ids: ["a"] }]);
  });

  it("drops an answer for a text that was erased under three characters or cleared", async () => {
    const run = async (then: string | null) => {
      type("");
      const dra = deferred();
      answers(() => dra.promise);
      type("dra");
      await vi.advanceTimersByTimeAsync(200);
      if (then !== null) type(then);
      dra.resolve(["a"]);
      await flush();
      return settled();
    };
    const kept = await run(null);
    const backspaced = await run("dr");
    const cleared = await run("");
    expect({ calls: calls(), settled: [kept, backspaced, cleared] }, "[store/stale-backspace]").toEqual({
      calls: ["dra", "dra", "dra"],
      settled: [{ query: "dra", by: "index", ids: ["a"] }, { query: "dr", by: "client" }, { query: "", by: "client" }],
    });
  });

  it("a late failure for an earlier text leaves a newer answer alone", async () => {
    const dra = deferred();
    answers((q) => (q === "dra" ? dra.promise : Promise.resolve(["x"])));
    type("dra");
    await at(200);
    const sent = calls();
    type("dragon");
    await at(400);
    dra.reject("boom");
    await flush();
    expect({ sent, calls: calls(), settled: settled() }, "[store/fail-stale]")
      .toEqual({ sent: ["dra"], calls: ["dra", "dragon"], settled: { query: "dragon", by: "index", ids: ["x"] } });
  });

  it("falls back to the client list when a text has no index answer", async () => {
    answers(() => Promise.reject("boom"));
    await settle("dra");
    expect(settled(), "[store/fail-fallback]").toEqual({ query: "dra", by: "fallback" });
  });

  it("asks again after a refresh without making the list pending", async () => {
    answers(async () => ["a"]);
    await settle("dra");
    const again = deferred();
    answers(() => again.promise);
    const before = settled();
    const fresh = serves();
    await refresh();
    const after = {
      calls: calls(),
      installed: installed(fresh),
      same: settled() === before,
      settled: settled(),
      pending: searchView(useApp.getState().query, settled()).pending,
    };
    again.resolve(["a", "b"]);
    await flush();
    expect({ after, answered: settled() }, "[store/refresh-reissue]").toEqual({
      after: { calls: ["dra", "dra"], installed: true, same: true, settled: { query: "dra", by: "index", ids: ["a"] }, pending: false },
      answered: { query: "dra", by: "index", ids: ["a", "b"] },
    });
  });

  it("keeps the ranked list when asking again fails", async () => {
    // Only the index can find this one for "dra": its file names are not in the slim payload.
    const f1 = slim("f1", "Neutral Part");
    useApp.setState({ data: dataset([f1]) });
    answers(async () => ["f1"]);
    await settle("dra");
    const listed = () => {
      const { data, query } = useApp.getState();
      const view = searchView(query, settled());
      return applyFilters(data.MODELS, view.listQuery, DEFAULT_FILTERS, view.listIds).map((m) => m.id);
    };
    const before = settled();
    const listedBefore = listed();
    answers(() => Promise.reject("boom"));
    const fresh = serves(dataset([f1]));
    await refresh();
    await flush();
    expect(
      {
        installed: installed(fresh),
        calls: calls(),
        same: settled() === before,
        before: listedBefore,
        after: listed(),
        client: applyFilters(useApp.getState().data.MODELS, "dra", DEFAULT_FILTERS).map((m) => m.id),
      },
      "[store/refresh-fail-keeps]",
    ).toEqual({ installed: true, calls: ["dra", "dra"], same: true, before: ["f1"], after: ["f1"], client: [] });
  });

  it("a refresh during the debounce sends nothing of its own", async () => {
    type("dra");
    await at(50);
    const fresh = serves();
    await refresh();
    await at(199);
    const early = calls().length;
    await at(200);
    const due = calls().length;
    await vi.runAllTimersAsync();
    expect({ counts: [early, due, calls().length], installed: installed(fresh) }, "[store/refresh-in-debounce]")
      .toEqual({ counts: [0, 1, 1], installed: true });
  });

  it("adds refreshes during a request up to one trailing request, and settles between them", async () => {
    let n = 0;
    answers(() => { const id = `n${++n}`; return new Promise((res) => setTimeout(() => res([id]), 1200)); });
    type("dra");
    const done: boolean[] = [];
    const refreshAt = async (t: number) => {
      await at(t);
      const fresh = serves();
      await refresh();
      done.push(installed(fresh));
    };
    await refreshAt(900);
    await at(1500);
    const midway = settled();
    for (const t of [1900, 2900, 3900, 4900]) await refreshAt(t);
    await vi.runAllTimersAsync();
    expect({ starts, midway, installed: done }, "[store/scan-coalesce]").toEqual({
      starts: [200, 1400, 2600, 3800, 5000],
      midway: { query: "dra", by: "index", ids: ["n1"] },
      installed: [true, true, true, true, true],
    });
  });

  it("a new text drops the trailing request of the old one", async () => {
    const run = async (texts: string[]) => {
      type("");
      searchModelIds.mockClear();
      const dra = deferred();
      answers((q) => (q === "dra" ? dra.promise : Promise.resolve(["x"])));
      type("dra");
      await vi.advanceTimersByTimeAsync(200);
      const fresh = serves();
      await refresh();
      type(texts[0]);
      dra.resolve(["a"]);
      await flush();
      for (const t of texts.slice(1)) type(t);
      await vi.runAllTimersAsync();
      return { calls: calls(), installed: installed(fresh) };
    };
    const erased = await run(["dr", "dragon"]);
    const extended = await run(["dragon"]);
    const once = { calls: ["dra", "dragon"], installed: true };
    expect({ erased, extended }, "[store/text-clears-dirty]").toEqual({ erased: once, extended: once });
  });

  it("sends the trailing request after a failure too", async () => {
    const first = deferred();
    const second = deferred();
    answers(() => (calls().length === 1 ? first.promise : second.promise));
    type("dra");
    await at(200);
    const fresh = serves();
    await refresh();
    const { seen, stop } = record();
    first.reject("boom");
    await flush();
    second.resolve(["a"]);
    await flush();
    stop();
    expect({ seen, calls: calls(), installed: installed(fresh) }, "[store/fail-then-trailing]").toEqual({
      seen: [{ query: "dra", by: "fallback" }, { query: "dra", by: "index", ids: ["a"] }],
      calls: ["dra", "dra"],
      installed: true,
    });
  });

  it("asks again after a creator rename", async () => {
    await settle("dra");
    const fresh = dataset();
    renameCreator.mockResolvedValueOnce(fresh);
    await useApp.getState().renameCreator("voxel", "Koi Works");
    expect({ calls: calls(), installed: installed(fresh) }, "[store/rename-reissue]")
      .toEqual({ calls: ["dra", "dra"], installed: true });
  });

  it("a change that leaves the trimmed text alone starts no request and drops none", async () => {
    const dra = deferred();
    answers((q) => (q === "dra" ? dra.promise : Promise.resolve([])));
    type("dra");
    await at(200);
    type("dra ");
    await vi.runAllTimersAsync();
    dra.resolve(["a"]);
    await flush();
    const same = { calls: calls(), settled: settled() };
    await settle("drag");
    expect({ same, control: calls() }, "[store/same-key]").toEqual({
      same: { calls: ["dra"], settled: { query: "dra", by: "index", ids: ["a"] } },
      control: ["dra", "drag"],
    });
  });
});

describe("preview scan progress", () => {
  it("preserves library counts during previews and applies real counts when done", () => {
    useApp.setState({ libraries: [{ id: "lib", name: "Library", type: "local", path: "/lib", models: 17, files: 42, status: "idle", last: "earlier" }], scan: null });
    const progress = { libId: "lib", models: 0, files: 24, done: false, cancelled: false, phase: "previews", changed: 0 };
    useApp.getState().applyScanProgress(progress);
    expect(useApp.getState().libraries[0]).toMatchObject({ models: 17, files: 42 });
    expect(useApp.getState().scan).toEqual({ libId: "lib", phase: "previews", models: 0, files: 24 });
    useApp.getState().applyScanProgress({ ...progress, models: 18, files: 43, done: true, phase: "done" });
    expect(useApp.getState().libraries[0]).toMatchObject({ models: 18, files: 43 });
    expect(useApp.getState().scan).toBeNull();
  });

  it("never lowers the row's totals while a scan runs; the done event sets them", () => {
    const row = (models: number, files: number) => useApp.setState({
      libraries: [{ id: "lib", name: "Library", type: "local", path: "/lib", models, files, status: "idle", last: "" }],
    });
    const tick = (models: number, files: number, done = false) => useApp.getState().applyScanProgress({
      libId: "lib", models, files, done, cancelled: false, phase: done ? "done" : "scanning", changed: 0,
    });
    row(17, 42);
    tick(0, 0);
    expect(useApp.getState().libraries[0]).toMatchObject({ models: 17, files: 42 });
    tick(0, 30);
    expect(useApp.getState().libraries[0]).toMatchObject({ models: 17, files: 42 });
    tick(16, 40, true); // files were deleted on disk
    expect(useApp.getState().libraries[0]).toMatchObject({ models: 16, files: 40 });
    row(0, 0); // a first scan still counts up
    tick(0, 64);
    expect(useApp.getState().libraries[0]).toMatchObject({ models: 0, files: 64 });
  });
});

describe("thumbnail refresh", () => {
  it("drops a lost cached URL, keeps runtime renders, and restores a rebuilt URL", async () => {
    useApp.getState().setQuery("");
    useApp.setState({ thumbs: {}, query: "" });
    listLibraries.mockResolvedValue([]);
    const dataset = (thumb?: string): Dataset => ({ ...MOCK_DATASET, MODELS: [
      { ...fullModel("cached"), thumb }, { ...fullModel("render"), thumb: undefined },
    ] });
    getDataset.mockResolvedValueOnce(dataset("/cache/dice.jpg"));
    await useApp.getState().refresh();
    expect(useApp.getState().thumbs.cached).toBe("asset:///cache/dice.jpg");
    useApp.getState().setThumb("render", "data:image/png;base64,abc");
    getDataset.mockResolvedValueOnce(dataset());
    await useApp.getState().refresh();
    expect(useApp.getState().thumbs.cached).toBeUndefined();
    expect(useApp.getState().thumbs.render).toBe("data:image/png;base64,abc");
    getDataset.mockResolvedValueOnce(dataset("/cache/dice.jpg"));
    await useApp.getState().refresh();
    expect(useApp.getState().thumbs.cached).toBe("asset:///cache/dice.jpg");
  });
});

describe("hydrateModel", () => {
  it("fetches the full model and resolves its thumbnail to an asset URL", async () => {
    getModel.mockResolvedValueOnce(fullModel("d"));
    await useApp.getState().hydrateModel("d");

    const cached = useApp.getState().details["d"];
    expect(getModel).toHaveBeenCalledWith("d");
    expect(cached?.folder).toBe("/lib/dice");      // heavy field hydrated
    expect(cached?.files).toHaveLength(1);
    expect(cached?.thumb).toBe("asset:///cache/dice.jpg"); // converted, not raw
  });

  it("is a no-op (no second fetch) when the model is already cached", async () => {
    getModel.mockResolvedValue(fullModel("d"));
    await useApp.getState().hydrateModel("d");
    await useApp.getState().hydrateModel("d");
    expect(getModel).toHaveBeenCalledTimes(1);
  });

  it("does not throw or cache when the backend returns nothing", async () => {
    getModel.mockResolvedValueOnce(null);
    await useApp.getState().hydrateModel("ghost");
    expect(useApp.getState().details["ghost"]).toBeUndefined();
  });
});

describe("setPrintStatus — Tauri branch", () => {
  // Backend stand-in: the rebuilt dataset with one model's status changed
  // (a fresh object, as invoke would hand over — resolveAssets mutates it).
  const rebuilt = (id: string, status: PrintStatus): Dataset => ({
    ...MOCK_DATASET,
    MODELS: MOCK_DATASET.MODELS.map((m) => ({ ...m, ...(m.id === id ? { printStatus: status } : {}) })),
  });

  beforeEach(() => {
    setPrintStatus.mockReset();
    useApp.setState({ data: MOCK_DATASET, details: {}, toastMsg: null });
  });

  it("installs the returned dataset and patches details[id] without touching parts", async () => {
    const full = { ...fullModel("m3"), printStatus: "" as PrintStatus, parts: [{ name: "Body", files: [] }] } as unknown as Model;
    const parts = full.parts;
    useApp.setState({ details: { m3: full } });
    // Backend-only facts: another model's name and a raw cached thumbnail path.
    const returned = rebuilt("m3", "queued");
    returned.MODELS = returned.MODELS.map((m) => (m.id === "m1" ? { ...m, name: "Backend Sentinel", thumb: "/cache/m1.jpg" } : m));
    setPrintStatus.mockResolvedValueOnce(returned);

    await useApp.getState().setPrintStatus("m3", "queued");

    expect(setPrintStatus).toHaveBeenCalledWith("m3", "queued");
    const s = useApp.getState();
    expect(s.data.MODELS.find((m) => m.id === "m3")?.printStatus).toBe("queued");
    const m1 = s.data.MODELS.find((m) => m.id === "m1");
    expect(m1?.name).toBe("Backend Sentinel"); // the returned dataset was installed, not a local patch
    expect(m1?.thumb).toBe("asset:///cache/m1.jpg"); // and its assets resolved
    expect(s.thumbs["m1"]).toBe("asset:///cache/m1.jpg");
    expect(s.details["m3"].printStatus).toBe("queued");
    expect(s.details["m3"].parts).toBe(parts); // same reference — nothing downstream resets
  });

  it("on a backend error: toasts the message, patches nothing, and does not reject", async () => {
    const full = { ...fullModel("m3"), printStatus: "" as PrintStatus };
    const before = useApp.getState().data;
    useApp.setState({ details: { m3: full } });
    setPrintStatus.mockRejectedValueOnce("Unknown print status 'bogus'");

    await expect(useApp.getState().setPrintStatus("m3", "queued")).resolves.toBeUndefined();

    const s = useApp.getState();
    expect(s.toastMsg).toBe("Unknown print status 'bogus'");
    expect(s.data).toBe(before);
    expect(s.details["m3"]).toBe(full);
  });

  it("a hydration that resolves after an edit keeps the edited status (grid and details)", async () => {
    let resolveModel!: (m: Model) => void;
    getModel.mockReturnValueOnce(new Promise<Model>((res) => { resolveModel = res; }));

    const hydrating = useApp.getState().hydrateModel("m3"); // fetch in flight, status read as ""
    setPrintStatus.mockResolvedValueOnce(rebuilt("m3", "printed"));
    await useApp.getState().setPrintStatus("m3", "printed");
    expect(useApp.getState().details["m3"]).toBeUndefined(); // nothing hydrated yet to patch

    resolveModel({ ...fullModel("m3"), printStatus: "" }); // the old snapshot lands late
    await hydrating;

    const s = useApp.getState();
    expect(s.data.MODELS.find((m) => m.id === "m3")?.printStatus).toBe("printed");
    expect(s.details["m3"].printStatus).toBe("printed");
  });

  describe("overlapping writes are serialized", () => {
    const deferred = <T,>() => {
      let resolve!: (v: T) => void;
      let reject!: (e: unknown) => void;
      const promise = new Promise<T>((res, rej) => { resolve = res; reject = rej; });
      return { promise, resolve, reject };
    };
    const flush = () => new Promise<void>((r) => setTimeout(r, 0));
    const withStatuses = (st: Record<string, PrintStatus>): Dataset => ({
      ...MOCK_DATASET,
      MODELS: MOCK_DATASET.MODELS.map((m) => ({ ...m, ...(m.id in st ? { printStatus: st[m.id] } : {}) })),
    });
    const statusOf = (id: string) => useApp.getState().data.MODELS.find((m) => m.id === id)?.printStatus;

    it("same model: the second call waits for the first; the last write wins", async () => {
      useApp.setState({ details: { m3: { ...fullModel("m3"), printStatus: "" } } });
      const d1 = deferred<Dataset>();
      const d2 = deferred<Dataset>();
      setPrintStatus.mockReturnValueOnce(d1.promise).mockReturnValueOnce(d2.promise);

      const p1 = useApp.getState().setPrintStatus("m3", "queued");
      const p2 = useApp.getState().setPrintStatus("m3", "printed");
      await flush();
      expect(setPrintStatus).toHaveBeenCalledTimes(1); // the second has not started

      d1.resolve(withStatuses({ m3: "queued" }));
      await p1;
      await flush();
      expect(setPrintStatus).toHaveBeenCalledTimes(2);
      expect(setPrintStatus).toHaveBeenLastCalledWith("m3", "printed");

      d2.resolve(withStatuses({ m3: "printed" }));
      await p2;
      expect(statusOf("m3")).toBe("printed");
      expect(useApp.getState().details["m3"].printStatus).toBe("printed");
    });

    it("different models: snapshots install in call order, so the last holds both edits", async () => {
      const d1 = deferred<Dataset>();
      const d2 = deferred<Dataset>();
      setPrintStatus.mockReturnValueOnce(d1.promise).mockReturnValueOnce(d2.promise);

      const p1 = useApp.getState().setPrintStatus("m3", "queued");
      const p2 = useApp.getState().setPrintStatus("m4", "printed");
      d1.resolve(withStatuses({ m3: "queued" }));
      await p1;
      await flush();
      d2.resolve(withStatuses({ m3: "queued", m4: "printed" })); // backend saw them in order
      await p2;

      expect(statusOf("m3")).toBe("queued");
      expect(statusOf("m4")).toBe("printed");
    });

    it("a failed first write toasts once and does not block or undo the second", async () => {
      const d1 = deferred<Dataset>();
      const d2 = deferred<Dataset>();
      setPrintStatus.mockReturnValueOnce(d1.promise).mockReturnValueOnce(d2.promise);
      const toast = vi.fn();
      const realToast = useApp.getState().toast;
      useApp.setState({ toast });
      try {
        const p1 = useApp.getState().setPrintStatus("m3", "queued");
        const p2 = useApp.getState().setPrintStatus("m4", "printed");
        d1.reject("disk full");
        await p1;
        await flush();
        d2.resolve(withStatuses({ m4: "printed" }));
        await p2;

        expect(toast).toHaveBeenCalledTimes(1);
        expect(toast).toHaveBeenCalledWith("disk full");
        expect(statusOf("m4")).toBe("printed");
        expect(statusOf("m3")).not.toBe("queued");
      } finally {
        useApp.setState({ toast: realToast });
      }
    });
  });
});
