import { describe, it, expect, beforeEach, afterEach, vi } from "vitest";
import type { Dataset, Model, PrintStatus } from "../data/types";
import { MOCK_DATASET } from "../data/mock";

// Pretend we're under Tauri and stub the bridge: getModel returns a full record
// with a raw thumb path; loadConvert turns paths into asset URLs (as in the app);
// searchModelIds stubs the backend FTS search behind `setQuery`'s debounce.
const { getModel, searchModelIds, setPrintStatus } = vi.hoisted(() => ({
  getModel: vi.fn(), searchModelIds: vi.fn(), setPrintStatus: vi.fn(),
}));
vi.mock("./tauri", () => ({
  isTauri: true,
  api: { getModel, searchModelIds, setPrintStatus },
  loadConvert: async () => (p: string) => "asset://" + p,
}));

import { useApp } from "./store";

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

describe("setQuery — debounced backend search (searchIds)", () => {
  beforeEach(() => {
    searchModelIds.mockReset();
    useApp.setState({ query: "", searchIds: null });
    vi.useFakeTimers();
  });
  afterEach(() => {
    vi.useRealTimers();
  });

  it("a query under 3 chars skips the backend and clears searchIds to null (not [])", async () => {
    // Below the trigram FTS floor, the Rust command would return an EMPTY
    // array, not null — which applyFilters reads as "nothing matches" and
    // would wipe the grid. Must resolve to null (substring fallback) instead.
    useApp.getState().setQuery("v2");
    expect(useApp.getState().searchIds).toBeNull();
    await vi.runAllTimersAsync();
    expect(searchModelIds).not.toHaveBeenCalled();
  });

  it("debounces: rapid keystrokes fire only one backend call, for the LAST value", async () => {
    searchModelIds.mockResolvedValue(["a"]);
    useApp.getState().setQuery("b");
    useApp.getState().setQuery("ba");
    useApp.getState().setQuery("bat");
    await vi.runAllTimersAsync();
    expect(searchModelIds).toHaveBeenCalledTimes(1);
    expect(searchModelIds).toHaveBeenCalledWith("bat");
    expect(useApp.getState().searchIds).toEqual(["a"]);
  });

  it("clearing the query resets searchIds to null immediately, without a backend call", async () => {
    searchModelIds.mockResolvedValue(["a"]);
    useApp.getState().setQuery("bat");
    await vi.runAllTimersAsync();
    expect(useApp.getState().searchIds).toEqual(["a"]);

    searchModelIds.mockClear();
    useApp.getState().setQuery("");
    expect(useApp.getState().searchIds).toBeNull(); // synchronous — no debounce wait needed
    await vi.runAllTimersAsync();
    expect(searchModelIds).not.toHaveBeenCalled();
  });

  it("a slow response for an earlier query does not clobber a faster, newer response", async () => {
    let resolveBat!: (ids: string[]) => void;
    const batPromise = new Promise<string[]>((res) => { resolveBat = res; });
    searchModelIds.mockImplementation((q: string) => (q === "bat" ? batPromise : Promise.resolve(["batman-id"])));

    useApp.getState().setQuery("bat");
    await vi.advanceTimersByTimeAsync(200); // "bat"'s debounced request goes out, still pending

    useApp.getState().setQuery("batman");
    await vi.advanceTimersByTimeAsync(200); // "batman"'s debounced request goes out AND resolves first
    expect(useApp.getState().searchIds).toEqual(["batman-id"]);

    // "bat"'s slow response finally lands — must be ignored, not overwrite "batman"'s.
    resolveBat(["bat-id"]);
    await Promise.resolve();
    await Promise.resolve();
    expect(useApp.getState().searchIds).toEqual(["batman-id"]);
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
