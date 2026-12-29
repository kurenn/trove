import { describe, it, expect, beforeEach, afterEach, vi } from "vitest";
import type { Dataset, Model } from "../data/types";

// The bridge is stubbed per file; `env.tauri` picks the desktop or the browser branch.
const env = vi.hoisted(() => ({ tauri: true }));
const bridge = vi.hoisted(() => ({
  getDataset: vi.fn(), listLibraries: vi.fn(), getModel: vi.fn(), searchModelIds: vi.fn(),
  setPrintStatus: vi.fn(), renameCreator: vi.fn(), createCollection: vi.fn(), addToCollection: vi.fn(),
  removeFromCollection: vi.fn(), deleteCollection: vi.fn(),
  splitFolder: vi.fn(), regroupFolder: vi.fn(), listSplitFolders: vi.fn(), getSplitFolder: vi.fn(),
}));
const invoke = vi.hoisted(() => vi.fn());
vi.mock("@tauri-apps/api/core", () => ({ invoke, convertFileSrc: (p: string) => p }));
vi.mock("./tauri", () => ({
  get isTauri() { return env.tauri; },
  api: bridge,
  loadConvert: async () => (p: string) => "asset://" + p,
}));
vi.mock("../three/thumbs", () => ({ sweepThumbs: async () => {} }));

/** A fresh store and mock per test: both keep module state between calls. */
let useApp: typeof import("./store").useApp;
let mock: typeof import("../data/mock");

const deferred = <T,>() => {
  let resolve!: (v: T) => void;
  let reject!: (e: unknown) => void;
  const promise = new Promise<T>((res, rej) => { resolve = res; reject = rej; });
  return { promise, resolve, reject };
};
/** Run every pending promise callback (real timers only). */
const flush = () => new Promise<void>((r) => setTimeout(r, 0));

const model = (id: string, over: Partial<Model> = {}): Model => ({
  id, name: id, creator: "", collection: "", geometry: "cube", color: "#fff", tags: [], files: [],
  license: "", source: "", sourceUrl: "", supports: false, added: "2026-01-01", liked: false,
  desc: "", folder: "", parts: [], extras: [], ...over,
});
/** A new object each time: the store resolves asset paths into the one it is handed. */
const dataset = (...ids: (string | Model)[]): Dataset => ({
  ...mock.MOCK_DATASET, MODELS: ids.map((m) => (typeof m === "string" ? model(m) : { ...m })),
});
const ids = () => useApp.getState().data.MODELS.map((m) => m.id);
/** Every model list published from here on. */
const published = () => {
  const seen: string[][] = [];
  useApp.subscribe((s, p) => { if (s.data !== p.data) seen.push(s.data.MODELS.map((m) => m.id)); });
  return seen;
};
const splitDone = (rel = "trio") => ({ lib: "l1", rel, outcome: "done" as const, models: 2 });

beforeEach(async () => {
  env.tauri = true;
  vi.resetModules();
  Object.values(bridge).forEach((f) => f.mockReset());
  bridge.listLibraries.mockResolvedValue([]);
  invoke.mockReset();
  mock = await import("../data/mock");
  ({ useApp } = await import("./store"));
  useApp.setState({ data: dataset("parent", "other"), fav: [] });
  vi.spyOn(console, "error").mockImplementation(() => {});
});
afterEach(() => {
  vi.restoreAllMocks();
  vi.useRealTimers();
});

describe("answers are published in order", () => {
  it("drops status, collection, creator and refresh answers asked for before a split", async () => {
    const oldRead = deferred<Dataset>();
    const status = deferred<Dataset>();
    const coll = deferred<Dataset>();
    const creator = deferred<Dataset>();
    bridge.getDataset.mockReturnValueOnce(oldRead.promise).mockResolvedValue(dataset("a", "b", "other"));
    bridge.setPrintStatus.mockReturnValueOnce(status.promise);
    bridge.addToCollection.mockReturnValueOnce(coll.promise);
    bridge.renameCreator.mockReturnValueOnce(creator.promise);
    bridge.splitFolder.mockResolvedValueOnce(splitDone());
    const seen = published();

    const s = useApp.getState();
    void s.refresh();
    void s.setPrintStatus("other", "queued");
    void s.addToCollection("c", "other");
    void s.renameCreator("x", "y");
    const split = s.splitFolder("l1", "parent");
    await flush();
    status.resolve(dataset("parent", "before-status"));
    coll.resolve(dataset("parent", "before-collection"));
    await flush();
    oldRead.resolve(dataset("parent", "before-refresh"));
    await split;
    creator.resolve(dataset("parent", "before-creator"));
    await flush();

    expect(seen.flat().filter((id) => id.startsWith("before-"))).toEqual([]);
    expect(ids()).toEqual(["a", "b", "other"]);
  });

  it.each([
    ["removing from a collection", "removeFromCollection", () => app().removeFromCollection("c", "other")],
    ["deleting a collection", "deleteCollection", () => app().deleteCollection("c")],
    ["creating a collection", "createCollection", () => app().createCollection("New")],
  ] as const)("drops the answer to %s asked for before a split", async (_, command, write) => {
    const answer = deferred<unknown>();
    bridge[command].mockReturnValueOnce(answer.promise);
    bridge.getDataset.mockResolvedValue(dataset("a", "b", "other"));
    bridge.splitFolder.mockResolvedValueOnce(splitDone());
    const seen = published();

    const written = write();
    await app().splitFolder("l1", "parent");
    const old = dataset("parent", "other");
    answer.resolve(command === "createCollection" ? ["c", old] : old);
    await written;

    expect(seen.flat()).not.toContain("parent");
    expect(ids()).toEqual(["a", "b", "other"]);
  });

  it("reads again after a status write settles during a refresh, so the older list never lands", async () => {
    const oldRead = deferred<Dataset>();
    bridge.getDataset.mockReturnValueOnce(oldRead.promise)
      .mockResolvedValueOnce(dataset("parent", model("other", { printStatus: "queued" })));
    bridge.setPrintStatus.mockResolvedValueOnce(dataset("parent", model("other", { printStatus: "queued" })));
    const statuses: (string | undefined)[] = [];
    const refreshed = useApp.getState().refresh();
    await useApp.getState().setPrintStatus("other", "queued");
    useApp.subscribe((s) => { statuses.push(s.data.MODELS.find((m) => m.id === "other")?.printStatus); });
    oldRead.resolve(dataset("parent", "other"));
    await refreshed;

    expect(statuses.filter((x) => x !== "queued")).toEqual([]);
    expect(bridge.getDataset).toHaveBeenCalledTimes(2);
  });

  it("never shows a read begun and ended inside an edit, and shows the one after it", async () => {
    const edit = deferred<ReturnType<typeof splitDone>>();
    const after = deferred<Dataset>();
    bridge.splitFolder.mockReturnValueOnce(edit.promise);
    bridge.getDataset.mockResolvedValueOnce(dataset("inside-edit")).mockReturnValueOnce(after.promise);
    const seen = published();

    const split = useApp.getState().splitFolder("l1", "parent");
    let refreshed = false;
    void useApp.getState().refresh().then(() => { refreshed = true; });
    await flush();
    expect(bridge.getDataset).toHaveBeenCalledTimes(1);
    edit.resolve(splitDone());
    await flush();
    expect({ seen, refreshed }).toEqual({ seen: [], refreshed: false });
    after.resolve(dataset("a", "b"));
    await split;

    expect({ seen, refreshed }).toEqual({ seen: [["a", "b"]], refreshed: true });
  });

  it("holds a read begun before an edit that ends inside it", async () => {
    const straddling = deferred<Dataset>();
    const edit = deferred<ReturnType<typeof splitDone>>();
    bridge.getDataset.mockReturnValueOnce(straddling.promise).mockResolvedValue(dataset("a", "b"));
    bridge.splitFolder.mockReturnValueOnce(edit.promise);
    const seen = published();

    void useApp.getState().refresh();
    const split = useApp.getState().splitFolder("l1", "parent");
    straddling.resolve(dataset("straddling"));
    await flush();
    expect(seen).toEqual([]);
    edit.resolve(splitDone());
    await split;

    expect(seen).toEqual([["a", "b"]]);
  });

  it("drops a status answer that arrives while an edit is under way and reads after it", async () => {
    const edit = deferred<ReturnType<typeof splitDone>>();
    bridge.splitFolder.mockReturnValueOnce(edit.promise);
    bridge.setPrintStatus.mockResolvedValueOnce(dataset("during-edit", "other"));
    bridge.getDataset.mockResolvedValue(dataset("a", "b"));
    const seen = published();

    const split = useApp.getState().splitFolder("l1", "parent");
    await useApp.getState().setPrintStatus("other", "queued");
    const rowDuringEdit = useApp.getState().data.MODELS.find((m) => m.id === "other")?.printStatus;
    edit.resolve(splitDone());
    await split;

    expect(rowDuringEdit).toBe("queued");
    expect(seen.flat()).not.toContain("during-edit");
    expect(ids()).toEqual(["a", "b"]);
  });

  it("follows a creator answer overtaken by a status write with a new read", async () => {
    const creator = deferred<Dataset>();
    bridge.renameCreator.mockReturnValueOnce(creator.promise);
    bridge.setPrintStatus.mockResolvedValueOnce(dataset("parent", "other"));
    bridge.getDataset.mockResolvedValueOnce(dataset("parent", "other", "renamed"));

    const renamed = useApp.getState().renameCreator("x", "y");
    await useApp.getState().setPrintStatus("other", "queued");
    creator.resolve(dataset("parent", "before-status"));
    await renamed;

    expect(ids()).toEqual(["parent", "other", "renamed"]);
  });

  it("does not cache a detail asked for before an edit, and asks again for the new list", async () => {
    const oldDetail = deferred<Model>();
    bridge.getModel.mockReturnValueOnce(oldDetail.promise).mockResolvedValueOnce(model("other", { desc: "new" }));
    bridge.splitFolder.mockResolvedValueOnce(splitDone());
    bridge.getDataset.mockResolvedValue(dataset("a", "other"));
    useApp.setState({ route: { name: "model", id: "other" } });

    const first = useApp.getState().hydrateModel("other");
    const split = useApp.getState().splitFolder("l1", "parent");
    useApp.getState().closeEdit("l1"); // the page stays on "other"
    await split;
    await flush();
    oldDetail.resolve(model("other", { desc: "old" }));
    await first;
    await flush();

    expect(useApp.getState().details.other?.desc).toBe("new");
    expect(bridge.getModel).toHaveBeenCalledTimes(2);
  });

  it("shows a detail asked for before an edit and answered while the edit is out", async () => {
    const detailRead = deferred<Model>();
    const edit = deferred<ReturnType<typeof splitDone>>();
    bridge.getModel.mockReturnValueOnce(detailRead.promise);
    bridge.splitFolder.mockReturnValueOnce(edit.promise);
    bridge.getDataset.mockResolvedValue(dataset("a", "other"));
    useApp.setState({ route: { name: "model", id: "other" } });

    const first = useApp.getState().hydrateModel("other");
    const split = useApp.getState().splitFolder("l1", "parent");
    detailRead.resolve(model("other", { desc: "the listed one" }));
    await first;
    const during = useApp.getState().details.other?.desc;
    edit.resolve(splitDone());
    await split;

    expect(during).toBe("the listed one");
  });

  it("drops a detail asked for before an edit that has settled, even if its list was never read", async () => {
    const detailRead = deferred<Model>();
    bridge.getModel.mockReturnValueOnce(detailRead.promise).mockReturnValue(deferred<Model>().promise);
    bridge.splitFolder.mockResolvedValueOnce(splitDone());
    bridge.getDataset.mockRejectedValue("drive away");
    useApp.setState({ route: { name: "model", id: "other" } });

    const first = useApp.getState().hydrateModel("other");
    const split = useApp.getState().splitFolder("l1", "parent");
    useApp.getState().closeEdit("l1"); // the page stays on "other"
    await split;
    detailRead.resolve(model("other", { desc: "old" }));
    await first;

    expect(useApp.getState().details.other).toBeUndefined();
    expect(bridge.getModel).toHaveBeenCalledTimes(2);
  });
});

describe("one read at a time", () => {
  /** When each dataset read was sent, and the most that were ever out at once. */
  let reads: number[];
  let most: number;
  /** Each read takes 1.5 s; `outcome(n)` says how the n-th ends. */
  const slowReads = (outcome: (n: number) => "ok" | "fail" = () => "ok") => {
    let out = 0;
    bridge.getDataset.mockImplementation(() => {
      const n = reads.push(Date.now());
      most = Math.max(most, ++out);
      return new Promise((res, rej) => setTimeout(() => {
        out--;
        if (outcome(n) === "ok") res(dataset(`read${n}`)); else rej("drive away");
      }, 1500));
    });
  };
  const at = (t: number) => vi.advanceTimersByTimeAsync(t - Date.now());
  /** Ask for a refresh and note when its promise settles. */
  const asked = () => {
    const note: { done?: number } = {};
    void useApp.getState().refresh().then(() => { note.done = Date.now(); });
    return note;
  };
  const statusWrite = () => {
    bridge.setPrintStatus.mockResolvedValueOnce(dataset("parent", "other"));
    return useApp.getState().setPrintStatus("other", "queued");
  };

  beforeEach(() => {
    reads = [];
    most = 0;
    vi.useFakeTimers();
    vi.setSystemTime(0);
  });

  it("completes a waiting regroup while requests keep coming every 500 ms", async () => {
    slowReads();
    bridge.regroupFolder.mockResolvedValueOnce({ lib: "l1", rel: "trio", outcome: "done", models: 1, modelId: "x" });
    const seen: [number, string][] = [];
    useApp.subscribe((s, p) => { if (s.data !== p.data) seen.push([Date.now(), s.data.MODELS[0].id]); });
    let regrouped: number | undefined;
    for (let t = 0; t <= 6000; t += 500) {
      await at(t);
      void useApp.getState().refresh();
      if (t === 0) void useApp.getState().regroupFolder("l1", "trio").then(() => { regrouped = Date.now(); });
    }

    expect({ reads, most, regrouped }).toEqual({ reads: [0, 1500, 3000, 4500, 6000], most: 1, regrouped: 3000 });
    expect(seen).toEqual([[3000, "read2"], [4500, "read3"], [6000, "read4"]]);
  });

  it("settles a merged caller with the read that starts after its request", async () => {
    slowReads();
    const first = asked();
    await at(500);
    const second = asked();
    const third = asked();
    await at(10000);

    expect([first.done, second.done, third.done]).toEqual([1500, 3000, 3000]);
    expect(reads).toEqual([0, 1500]);
  });

  it("settles merged callers when the read after theirs was asked fails", async () => {
    slowReads((n) => (n === 2 ? "fail" : "ok"));
    const first = asked();
    await at(500);
    const second = asked();
    await at(10000);

    expect([first.done, second.done]).toEqual([1500, 3000]);
    expect(ids()).toEqual(["read1"]);
    expect(reads).toEqual([0, 1500]);
  });

  it("carries a caller across two superseded reads to the one that publishes", async () => {
    slowReads();
    const first = asked();
    await at(100);
    await statusWrite();
    await at(1600);
    await statusWrite();
    await at(10000);

    expect({ reads, done: first.done, ids: ids() }).toEqual({ reads: [0, 1500, 3000], done: 4500, ids: ["read3"] });
  });

  it("does not take a superseded read's failure as the answer", async () => {
    slowReads((n) => (n === 1 ? "fail" : "ok"));
    const first = asked();
    await at(100);
    await statusWrite();
    await at(10000);

    expect({ done: first.done, ids: ids() }).toEqual({ done: 3000, ids: ["read2"] });
  });

  it("settles the caller when the last read, after a superseded one, fails", async () => {
    slowReads((n) => (n === 2 ? "fail" : "ok"));
    const first = asked();
    await at(100);
    await statusWrite();
    await at(10000);

    expect({ reads, done: first.done }).toEqual({ reads: [0, 1500], done: 3000 });
  });
});

const FORGOTTEN = "Split forgotten. Listed models haven't changed. The next scan of this library checks the folder again.";
const BUSY = "Trove is already changing this library. Try again when it finishes.";
const app = () => useApp.getState();
type Regrouped = { lib: string; rel: string; outcome: "done" | "forgotten"; models: number; modelId?: string };
const regrouped = (over: Partial<Regrouped> = {}): Regrouped =>
  ({ lib: "l1", rel: "trio", outcome: "done", models: 1, modelId: "p", ...over });
const splitPage = { name: "split", lib: "l1", rel: "trio" } as const;
const detail = { name: "model", id: "parent" } as const;

describe("where a split or regroup leads", () => {
  beforeEach(() => {
    useApp.setState({ route: detail });
    bridge.getDataset.mockResolvedValue(dataset("p", "other"));
    bridge.splitFolder.mockResolvedValue(splitDone());
    bridge.regroupFolder.mockResolvedValue(regrouped());
  });

  it("leaves the list and the page alone on a refusal, restores the library status and returns the message", async () => {
    const row = { id: "l1", name: "Main", type: "local" as const, path: "/m", models: 1, files: 1, status: "idle" as const, last: "" };
    useApp.setState({ libraries: [{ ...row, status: "scanning" }] });
    bridge.listLibraries.mockResolvedValue([row]);
    bridge.getDataset.mockResolvedValue(dataset("parent", "other"));
    bridge.splitFolder.mockRejectedValueOnce("Trove is scanning this library.");

    const out = await app().splitFolder("l1", "parent");

    expect(out).toEqual({ outcome: "refused", message: "Trove is scanning this library." });
    expect({ route: app().route, ids: ids(), toast: app().toastMsg, stale: app().stale, edits: app().edits })
      .toEqual({ route: detail, ids: ["parent", "other"], toast: null, stale: false, edits: {} });
    expect(app().libraries[0].status).toBe("idle");
  });

  it("shows only the refusal when the read after it fails", async () => {
    bridge.splitFolder.mockRejectedValueOnce("Refused.");
    bridge.getDataset.mockRejectedValue("drive away");

    expect(await app().splitFolder("l1", "parent")).toEqual({ outcome: "refused", message: "Refused." });
    expect({ stale: app().stale, toast: app().toastMsg }).toEqual({ stale: false, toast: null });
  });

  it("gives the general message for a rejection that is not a string", async () => {
    bridge.splitFolder.mockRejectedValueOnce(new TypeError("boom"));

    expect(await app().splitFolder("l1", "parent"))
      .toEqual({ outcome: "refused", message: "Trove couldn't update this folder." });
  });

  it("opens the split folder as soon as the split is committed, before the list is read", async () => {
    const read = deferred<Dataset>();
    bridge.getDataset.mockReturnValueOnce(read.promise);
    const split = app().splitFolder("l1", "parent");
    await flush();
    const before = { route: app().route, ids: ids() };
    read.resolve(dataset("a", "b"));

    expect(await split).toEqual(splitDone());
    expect(before).toEqual({ route: splitPage, ids: ["parent", "other"] });
    expect(app().toastMsg).toBeNull();
  });

  it.each([
    ["one model left", regrouped(), { name: "model", id: "p" }, null],
    ["many left", regrouped({ models: 2, modelId: undefined }), { name: "library" }, null],
    ["only forgotten", regrouped({ outcome: "forgotten", models: 0, modelId: undefined }), { name: "library" }, FORGOTTEN],
    ["the one left not listed", regrouped({ modelId: "gone" }), { name: "library" }, null],
  ])("after a regroup with %s, moves together with the new list", async (_, result, to, toast) => {
    useApp.setState({ route: splitPage });
    const read = deferred<Dataset>();
    bridge.getDataset.mockReturnValueOnce(read.promise);
    bridge.regroupFolder.mockResolvedValueOnce(result);
    const changes: unknown[] = [];
    useApp.subscribe((s, p) => {
      if (s.data !== p.data || s.route !== p.route) changes.push([s.route, s.data.MODELS.map((m) => m.id)]);
    });

    const done = app().regroupFolder("l1", "trio");
    await flush();
    expect(changes).toEqual([]);
    read.resolve(dataset("p", "other"));

    expect(await done).toEqual(result);
    expect(changes).toEqual([[to, ["p", "other"]]]);
    expect(app().toastMsg).toBe(toast);
  });

  it.each([
    ["the dialog is closed", () => app().closeEdit("l1")],
    ["another page is opened", () => app().nav({ name: "settings" })],
    ["the same page is opened again", () => app().nav({ ...detail })],
  ])("does not move after %s, and says the folder was split", async (_, leave) => {
    const edit = deferred<ReturnType<typeof splitDone>>();
    bridge.splitFolder.mockReturnValueOnce(edit.promise);
    const split = app().splitFolder("l1", "parent");
    leave();
    const left = app().route;
    edit.resolve(splitDone());
    await split;

    expect({ moved: app().route !== left, toast: app().toastMsg }).toEqual({ moved: false, toast: "Folder split." });
  });

  it("does not move when the page is left while a regroup waits for the list", async () => {
    useApp.setState({ route: splitPage });
    const read = deferred<Dataset>();
    bridge.getDataset.mockReturnValueOnce(read.promise);
    const done = app().regroupFolder("l1", "trio");
    await flush();
    app().nav({ name: "settings" });
    read.resolve(dataset("p"));
    await done;

    expect({ route: app().route, toast: app().toastMsg }).toEqual({ route: { name: "settings" }, toast: "Folder regrouped." });
  });

  it("toasts a detached refusal, and always says a split was only forgotten", async () => {
    const edit = deferred<ReturnType<typeof splitDone>>();
    bridge.splitFolder.mockReturnValueOnce(edit.promise);
    const split = app().splitFolder("l1", "parent");
    app().closeEdit("l1");
    edit.reject("Refused.");
    await split;
    expect({ route: app().route, toast: app().toastMsg }).toEqual({ route: detail, toast: "Refused." });

    bridge.regroupFolder.mockResolvedValueOnce(regrouped({ outcome: "forgotten", models: 0, modelId: undefined }));
    const forgot = app().regroupFolder("l1", "trio");
    app().closeEdit("l1");
    await forgot;
    expect({ route: app().route, toast: app().toastMsg }).toEqual({ route: detail, toast: FORGOTTEN });
  });

  it.each([["left open", false], ["closed", true]])(
    "sends nothing twice for a library whose submission is out, its dialog %s", async (_, close) => {
      const edit = deferred<ReturnType<typeof splitDone>>();
      const read = deferred<Dataset>();
      bridge.splitFolder.mockReturnValueOnce(edit.promise);
      bridge.getDataset.mockReturnValueOnce(read.promise);
      const split = app().splitFolder("l1", "parent");
      if (close) app().closeEdit("l1");
      const busy = { outcome: "refused", message: BUSY };

      expect(await app().splitFolder("l1", "parent")).toEqual(busy);
      expect(await app().regroupFolder("l1", "trio")).toEqual(busy);
      edit.resolve(splitDone());
      await flush();
      // Committed, list not read yet: the library stays busy.
      expect(Object.keys(app().edits)).toEqual(["l1"]);
      expect(await app().regroupFolder("l1", "trio")).toEqual(busy);
      expect([bridge.splitFolder.mock.calls.length, bridge.regroupFolder.mock.calls.length]).toEqual([1, 0]);

      read.resolve(dataset("p"));
      await split;
      expect(app().edits).toEqual({});
      await app().regroupFolder("l1", "trio");
      expect(bridge.regroupFolder).toHaveBeenCalledTimes(1);
    });

  it("lets another library submit meanwhile", async () => {
    const edit = deferred<ReturnType<typeof splitDone>>();
    bridge.splitFolder.mockReturnValueOnce(edit.promise);
    const split = app().splitFolder("l1", "parent");
    const other = app().regroupFolder("l2", "x");
    expect(bridge.regroupFolder).toHaveBeenCalledWith("l2", "x");
    edit.resolve(splitDone());
    await Promise.all([split, other]);
  });

  it("keeps a notice when a committed split cannot be read back, and retries by reading only", async () => {
    bridge.getDataset.mockRejectedValueOnce("drive away").mockRejectedValueOnce("still away");

    expect(await app().splitFolder("l1", "parent")).toEqual({ outcome: "stale", result: splitDone() });
    expect({ stale: app().stale, edits: app().edits }).toEqual({ stale: true, edits: {} });
    app().nav({ name: "settings" });
    await app().retryRefresh();
    expect(app().stale).toBe(true);
    await app().retryRefresh();

    expect({ stale: app().stale, ids: ids(), route: app().route })
      .toEqual({ stale: false, ids: ["p", "other"], route: { name: "settings" } });
    expect(bridge.splitFolder).toHaveBeenCalledTimes(1);
  });

  it("does not move on a later retry after a regroup's read failed", async () => {
    useApp.setState({ route: splitPage });
    bridge.getDataset.mockRejectedValueOnce("drive away");

    expect(await app().regroupFolder("l1", "trio")).toEqual({ outcome: "stale", result: regrouped() });
    expect({ route: app().route, toast: app().toastMsg }).toEqual({ route: splitPage, toast: null });
    await app().retryRefresh();

    expect({ route: app().route, ids: ids() }).toEqual({ route: splitPage, ids: ["p", "other"] });
    expect(bridge.regroupFolder).toHaveBeenCalledTimes(1);
  });
});

const member = (id: string) => ({ id, rel: `${id}.stl`, kind: "file" as const });
const folderOf = (...members: string[]) =>
  ({ lib: "l1", rel: "trio", name: "trio", state: "active" as const, inner: 0, members: members.map(member) });
/** What the split page would draw: the state, and the members once there are any to draw. */
const drawn = () => {
  const v = app().splitView;
  if (!v) return null;
  return v.state === "ready" ? v.folder.members.map((m) => m.id) : v.state;
};
const drawings = () => {
  const seen: unknown[] = [];
  useApp.subscribe((s, p) => { if (s.splitView !== p.splitView) seen.push(drawn()); });
  return seen;
};

describe("split folder members and choices", () => {
  beforeEach(() => {
    useApp.setState({ route: detail });
    bridge.getDataset.mockResolvedValue(dataset("x", "y", "other"));
    bridge.splitFolder.mockResolvedValue(splitDone());
    bridge.regroupFolder.mockResolvedValue(regrouped());
    bridge.getSplitFolder.mockResolvedValue(folderOf("x", "y"));
  });

  it("shows loading after a split until the list is read, then the members, never an empty page", async () => {
    const read = deferred<Dataset>();
    bridge.getDataset.mockReturnValueOnce(read.promise);
    const seen = drawings();
    const split = app().splitFolder("l1", "parent");
    await flush();
    await app().getSplitFolder("l1", "trio"); // the page asks as it opens
    expect(drawn()).toBe("loading");
    expect(bridge.getSplitFolder).not.toHaveBeenCalled();
    read.resolve(dataset("x", "y", "other"));
    await split;
    await flush();

    expect(drawn()).toEqual(["x", "y"]);
    expect(seen.filter((d) => d !== "loading")).toEqual([["x", "y"]]);
  });

  it("shows the notice in place of loading when that read fails, and the members after a retry", async () => {
    bridge.getDataset.mockRejectedValueOnce("drive away");
    await app().splitFolder("l1", "parent");
    expect({ drawn: drawn(), stale: app().stale }).toEqual({ drawn: "stale", stale: true });
    await app().getSplitFolder("l1", "trio"); // reopened: still not readable as members
    expect(drawn()).toBe("stale");

    await app().retryRefresh();
    await flush();
    expect({ drawn: drawn(), stale: app().stale }).toEqual({ drawn: ["x", "y"], stale: false });
  });

  it("stops showing members a regroup removed, even when the list cannot be read", async () => {
    useApp.setState({ route: splitPage, data: dataset("x", "y", "other") });
    await app().getSplitFolder("l1", "trio");
    expect(drawn()).toEqual(["x", "y"]);
    bridge.getDataset.mockRejectedValueOnce("drive away");

    await app().regroupFolder("l1", "trio");

    expect(drawn()).toBe("stale");
  });

  it("drops a members answer asked for before the commit", async () => {
    useApp.setState({ route: splitPage, data: dataset("x", "y", "other") });
    const before = deferred<ReturnType<typeof folderOf>>();
    const read = deferred<Dataset>();
    bridge.getSplitFolder.mockReturnValueOnce(before.promise);
    bridge.getDataset.mockReturnValueOnce(read.promise);
    void app().getSplitFolder("l1", "trio");
    const regroup = app().regroupFolder("l1", "trio");
    await flush();
    before.resolve(folderOf("x", "y"));
    await flush();
    expect(drawn()).toBe("loading");
    read.resolve(dataset("p"));
    await regroup;
  });

  it("leaves another library's page readable during the wait", async () => {
    const read = deferred<Dataset>();
    bridge.getDataset.mockReturnValueOnce(read.promise);
    useApp.setState({ data: dataset("x", "y") });
    const split = app().splitFolder("l2", "parent");
    await flush();
    app().nav({ name: "split", lib: "l1", rel: "trio" });
    await app().getSplitFolder("l1", "trio");
    expect(drawn()).toEqual(["x", "y"]);
    read.resolve(dataset("x", "y"));
    await split;
  });

  it("keeps only listed members, in the answer and as soon as a new list is published", async () => {
    useApp.setState({ route: splitPage, data: dataset("x", "y") });
    bridge.getSplitFolder.mockResolvedValueOnce(folderOf("x", "y", "unlisted"));
    await app().getSplitFolder("l1", "trio");
    expect(drawn()).toEqual(["x", "y"]);

    const again = deferred<ReturnType<typeof folderOf>>();
    bridge.getSplitFolder.mockReturnValueOnce(again.promise);
    bridge.getDataset.mockResolvedValueOnce(dataset("x", "new"));
    await app().refresh();
    expect(drawn()).toEqual(["x"]);
    again.resolve(folderOf("x", "new"));
    await flush();
    expect(drawn()).toEqual(["x", "new"]);
  });

  it("drops a member as soon as any published answer no longer lists it", async () => {
    useApp.setState({ route: splitPage, data: dataset("x", "y") });
    await app().getSplitFolder("l1", "trio");
    bridge.addToCollection.mockResolvedValueOnce(dataset("x"));

    await app().addToCollection("c", "x");

    expect(drawn()).toEqual(["x"]);
  });

  it("ignores an answer older than the one shown, and one for a page left behind", async () => {
    useApp.setState({ data: dataset("x", "y", "z") });
    const first = deferred<ReturnType<typeof folderOf>>();
    const second = deferred<ReturnType<typeof folderOf>>();
    const elsewhere = deferred<ReturnType<typeof folderOf>>();
    bridge.getSplitFolder.mockReturnValueOnce(first.promise).mockReturnValueOnce(second.promise)
      .mockReturnValueOnce(elsewhere.promise).mockResolvedValueOnce(folderOf("z"));
    void app().getSplitFolder("l1", "trio");
    void app().getSplitFolder("l1", "trio");
    second.resolve(folderOf("y"));
    await flush();
    first.resolve(folderOf("x"));
    await flush();
    expect(drawn()).toEqual(["y"]);

    void app().getSplitFolder("l1", "old");
    await app().getSplitFolder("l1", "trio");
    elsewhere.resolve(folderOf("x"));
    await flush();
    expect(drawn()).toEqual(["z"]);
  });

  it("shows members although lists are published faster than they are answered", async () => {
    useApp.setState({ route: splitPage, data: dataset("x", "y") });
    bridge.getDataset.mockImplementation(async () => dataset("x", "y"));
    const answers = [deferred<ReturnType<typeof folderOf>>(), deferred<ReturnType<typeof folderOf>>()];
    bridge.getSplitFolder.mockReturnValueOnce(answers[0].promise).mockReturnValueOnce(answers[1].promise);
    void app().getSplitFolder("l1", "trio");
    await app().refresh(); // asks again before the first answer is in
    answers[0].resolve(folderOf("x"));
    await flush();

    expect(drawn()).toEqual(["x"]);
  });

  it("shows a failed members read and reads again on request", async () => {
    useApp.setState({ data: dataset("x", "y") });
    bridge.getSplitFolder.mockRejectedValueOnce("Trove can't read the index.");
    await app().getSplitFolder("l1", "trio");
    expect(app().splitView).toEqual({ lib: "l1", rel: "trio", state: "error", error: "Trove can't read the index." });
    await app().getSplitFolder("l1", "trio");
    expect(drawn()).toEqual(["x", "y"]);
  });

  it("lists the split choices, keeps them over a failed read, and reads again after an edit", async () => {
    const link = (rel: string) => ({ lib: "l1", rel, name: rel });
    useApp.setState({ route: { name: "storage" } });
    bridge.listSplitFolders.mockResolvedValueOnce([link("trio")]).mockRejectedValueOnce("index busy")
      .mockResolvedValue([]);
    const loading = app().listSplitFolders();
    expect(app().splitList).toEqual({ state: "loading", items: [] });
    await loading;
    expect(app().splitList).toEqual({ state: "ready", items: [link("trio")] });
    await app().listSplitFolders();
    expect(app().splitList).toEqual({ state: "error", items: [link("trio")], error: "index busy" });

    await app().regroupFolder("l1", "trio");
    await flush();
    expect(bridge.listSplitFolders).toHaveBeenCalledTimes(2); // the regroup moved off the page
    useApp.setState({ route: { name: "storage" } });
    await app().refresh();
    await flush();
    expect(app().splitList).toEqual({ state: "ready", items: [] });
  });

  it("reads the choices again with the list while their page is open", async () => {
    useApp.setState({ route: { name: "storage" } });
    bridge.listSplitFolders.mockResolvedValue([]);
    await app().refresh();
    await flush();
    expect(bridge.listSplitFolders).toHaveBeenCalledTimes(1);
  });

  it("drops a choices answer asked for before a commit", async () => {
    const before = deferred<unknown[]>();
    bridge.listSplitFolders.mockReturnValueOnce(before.promise);
    const read = deferred<Dataset>();
    bridge.getDataset.mockReturnValueOnce(read.promise);
    void app().listSplitFolders();
    const regroup = app().regroupFolder("l1", "trio");
    await flush();
    before.resolve([{ lib: "l1", rel: "trio", name: "trio" }]);
    await flush();
    expect(app().splitList).toEqual({ state: "loading", items: [] });
    read.resolve(dataset("p"));
    await regroup;
  });

  it("reads the open detail again after an edit whose list read fails", async () => {
    const old = deferred<Model>();
    useApp.setState({ route: { name: "model", id: "other" }, data: dataset("parent", "other") });
    bridge.getModel.mockReturnValueOnce(old.promise).mockResolvedValueOnce(model("other", { desc: "new" }));
    bridge.getDataset.mockRejectedValueOnce("drive away");
    const first = app().hydrateModel("other");
    const split = app().splitFolder("l1", "parent");
    app().closeEdit("l1");
    await split;
    old.resolve(model("other", { desc: "old" }));
    await first;
    await flush();

    expect(app().details.other?.desc).toBe("new");
  });
});

describe("a write's list, after a committed edit whose own read did not arrive", () => {
  const gone = { lib: "l1", rel: "trio", name: "", state: "gone" as const, inner: 0, members: [] };
  const writes = [
    ["adding to a collection", () => {
      bridge.addToCollection.mockResolvedValueOnce(dataset("parent", "other"));
      return app().addToCollection("c", "other");
    }],
    ["marking a print status", () => {
      bridge.setPrintStatus.mockResolvedValueOnce(dataset("parent", "other"));
      return app().setPrintStatus("other", "queued");
    }],
  ] as const;

  beforeEach(() => {
    useApp.setState({ route: detail });
    bridge.splitFolder.mockResolvedValue(splitDone());
    bridge.regroupFolder.mockResolvedValue(regrouped());
    bridge.getSplitFolder.mockResolvedValue(folderOf("x", "y"));
  });

  /** A split that is shown, then a regroup whose list cannot be read. */
  const splitThenUnreadRegroup = async () => {
    bridge.getDataset.mockResolvedValueOnce(dataset("x", "y", "other")).mockRejectedValue("drive away");
    await app().splitFolder("l1", "parent");
    await app().regroupFolder("l1", "trio");
    bridge.getSplitFolder.mockClear();
    bridge.getSplitFolder.mockResolvedValue(gone);
    expect({ route: app().route, drawn: drawn(), stale: app().stale, replaced: Object.keys(app().replaced) })
      .toEqual({ route: splitPage, drawn: "stale", stale: true, replaced: ["parent"] });
  };

  it.each(writes)("ends the notice and lists the parent again after %s", async (_, write) => {
    await splitThenUnreadRegroup();
    await write();
    await flush();

    expect({ ids: ids(), stale: app().stale, replaced: app().replaced })
      .toEqual({ ids: ["parent", "other"], stale: false, replaced: {} });
    expect(app().splitView).toEqual({ lib: "l1", rel: "trio", state: "ready", folder: gone });
    expect(bridge.getSplitFolder).toHaveBeenCalledTimes(1);
  });

  it("reads the members a commit held back when a write shows the list first", async () => {
    const read = deferred<Dataset>();
    bridge.getDataset.mockReturnValueOnce(read.promise);
    const split = app().splitFolder("l1", "parent");
    await flush();
    expect(drawn()).toBe("loading");
    bridge.addToCollection.mockResolvedValueOnce(dataset("x", "y", "other"));
    await app().addToCollection("c", "other");
    await flush();
    const afterWrite = drawn();
    read.resolve(dataset("x", "y", "other"));
    await split;

    expect(afterWrite).toEqual(["x", "y"]);
  });

  it("does not read the members again after a write when nothing was held back", async () => {
    bridge.getDataset.mockResolvedValue(dataset("x", "y", "other"));
    await app().splitFolder("l1", "parent");
    await flush();
    bridge.getSplitFolder.mockClear();
    bridge.addToCollection.mockResolvedValueOnce(dataset("x", "y", "other"));
    await app().addToCollection("c", "other");
    await flush();

    expect(bridge.getSplitFolder).not.toHaveBeenCalled();
  });

  /** The page of a listed model, its detail read once; a second read finds it changed. */
  const cachedDetail = async () => {
    useApp.setState({ route: { name: "model", id: "other" } });
    bridge.getModel.mockResolvedValueOnce(model("other", { desc: "old" }))
      .mockResolvedValueOnce(model("other", { desc: "new" }));
    await app().hydrateModel("other");
  };

  it.each(writes)("asks for the open detail again when the wait is ended by %s", async (_, write) => {
    await cachedDetail();
    bridge.getDataset.mockRejectedValue("drive away");
    await app().regroupFolder("l1", "trio");
    expect(app().details.other?.desc).toBe("old");
    await write();
    await flush();

    expect(app().details.other?.desc).toBe("new");
    expect(bridge.getModel).toHaveBeenCalledTimes(2);
  });

  it.each(writes)("keeps the cached detail when nothing was held back, after %s", async (_, write) => {
    await cachedDetail();
    await write();
    await flush();

    expect(app().details.other?.desc).toBe("old");
    expect(bridge.getModel).toHaveBeenCalledTimes(1);
  });

  it("keeps the cached detail after a refused edit whose list could not be read", async () => {
    await cachedDetail();
    bridge.regroupFolder.mockRejectedValueOnce("Trove is scanning this library.");
    bridge.getDataset.mockRejectedValue("drive away");
    await app().regroupFolder("l1", "trio");
    await flush();

    expect(app().details.other?.desc).toBe("old");
    expect(bridge.getModel).toHaveBeenCalledTimes(1);
  });

  it.each([
    ["adding to a collection", () => {
      bridge.addToCollection.mockResolvedValueOnce(dataset("x", "y", "other"));
      return app().addToCollection("c", "other");
    }],
    ["marking a print status", () => {
      bridge.setPrintStatus.mockResolvedValueOnce(dataset("x", "y", "other"));
      return app().setPrintStatus("other", "queued");
    }],
  ] as const)("leaves no notice when the split's own read fails after %s showed the list", async (_, write) => {
    const read = deferred<Dataset>();
    bridge.getDataset.mockReturnValueOnce(read.promise).mockRejectedValue("drive away");
    const split = app().splitFolder("l1", "parent");
    await flush();
    await write();
    read.reject("drive away");
    const outcome = await split;
    await flush();

    expect({ ids: ids(), stale: app().stale, drawn: drawn(), replaced: Object.keys(app().replaced) })
      .toEqual({ ids: ["x", "y", "other"], stale: false, drawn: ["x", "y"], replaced: ["parent"] });
    expect(outcome).toEqual({ outcome: "stale", result: splitDone() });
  });

  it("clears nothing with a write that was asked before the commit", async () => {
    bridge.getDataset.mockResolvedValueOnce(dataset("x", "y", "other")).mockRejectedValue("drive away");
    await app().splitFolder("l1", "parent");
    const answer = deferred<Dataset>();
    bridge.addToCollection.mockReturnValueOnce(answer.promise);
    const written = app().addToCollection("c", "other");
    await app().regroupFolder("l1", "trio");
    answer.resolve(dataset("parent", "other"));
    await written;
    await flush();

    expect({ ids: ids(), drawn: drawn(), stale: app().stale, replaced: Object.keys(app().replaced) })
      .toEqual({ ids: ["x", "y", "other"], drawn: "stale", stale: true, replaced: ["parent"] });
  });
});

describe("the indexing indicator", () => {
  const row = (id: string) =>
    ({ id, name: id, type: "local" as const, path: `/${id}`, models: 5, files: 9, status: "idle" as const, last: "x" });
  const tick = (libId: string, done: boolean) => app().applyScanProgress(
    { libId, models: 5, files: 9, done, cancelled: false, phase: done ? "done" : "scanning", changed: 0 });

  it("keeps another library's scan on screen when a repair elsewhere ends", () => {
    useApp.setState({ libraries: [row("a"), row("b")] });
    tick("b", false);
    const shown = app().scan;
    tick("a", true);

    expect(app().scan).toEqual(shown);
    expect(app().libraries[0]).toEqual(row("a"));
    expect(app().toastMsg).toBeNull();
  });

  it("clears it when the library it shows is done", () => {
    useApp.setState({ libraries: [row("a")] });
    tick("a", false);
    tick("a", true);
    expect(app().scan).toBeNull();
  });
});

describe("how long a toast stays", () => {
  beforeEach(() => { vi.useFakeTimers(); });

  /** `msg` is on screen until `ms` from now, and no longer. */
  const goneAfter = (msg: string, ms: number) => {
    vi.advanceTimersByTime(ms - 1);
    expect(app().toastMsg).toBe(msg);
    vi.advanceTimersByTime(1);
    expect(app().toastMsg).toBeNull();
  };

  it("keeps a short one for 2,200 ms", () => {
    app().toast("Folder split.");
    goneAfter("Folder split.", 2200);
  });

  it("keeps a long one for 60 ms a character", () => {
    app().toast(FORGOTTEN);
    goneAfter(FORGOTTEN, 60 * FORGOTTEN.length);
  });

  it("gives a short one after a long one its own time", () => {
    app().toast(FORGOTTEN);
    vi.advanceTimersByTime(1000);
    app().toast("Folder split.");
    goneAfter("Folder split.", 2200);
  });

  it("gives a long one after a short one its full time", () => {
    app().toast("Folder split.");
    vi.advanceTimersByTime(1000);
    app().toast(FORGOTTEN);
    goneAfter(FORGOTTEN, 60 * FORGOTTEN.length);
  });
});

describe("what a page left on a removed model needs", () => {
  beforeEach(() => {
    useApp.setState({ route: detail });
    bridge.splitFolder.mockResolvedValue(splitDone());
    bridge.regroupFolder.mockResolvedValue(regrouped({ modelId: "parent" }));
  });

  it("records the model a split took off the list, before the list drops it", async () => {
    bridge.getDataset.mockResolvedValue(dataset("a", "b"));
    const atChange: unknown[] = [];
    useApp.subscribe((s, p) => { if (s.data !== p.data) atChange.push(s.replaced); });
    const split = app().splitFolder("l1", "parent");
    app().closeEdit("l1");
    await split;

    expect(atChange).toEqual([{ parent: { lib: "l1", rel: "trio" } }]);
  });

  it("forgets the record once the model is listed again", async () => {
    bridge.getDataset.mockResolvedValueOnce(dataset("a", "b")).mockResolvedValue(dataset("parent"));
    await app().splitFolder("l1", "parent");
    await app().regroupFolder("l1", "trio");

    expect(app().replaced).toEqual({});
  });

  it("records nothing for a refused split", async () => {
    bridge.getDataset.mockResolvedValue(dataset("parent", "other"));
    bridge.splitFolder.mockRejectedValueOnce("Refused.");
    await app().splitFolder("l1", "parent");

    expect(app().replaced).toEqual({});
  });

  it("returns a refusal at once while another library's edit is out", async () => {
    const other = deferred<ReturnType<typeof splitDone>>();
    bridge.getDataset.mockResolvedValue(dataset("parent", "other"));
    bridge.splitFolder.mockReturnValueOnce(other.promise).mockRejectedValueOnce("Refused.");
    const first = app().splitFolder("l2", "x");
    let out: unknown;
    const second = app().splitFolder("l1", "parent").then((o) => { out = o; });
    await flush();

    expect(out).toEqual({ outcome: "refused", message: "Refused." });
    expect(Object.keys(app().edits)).toEqual(["l2"]);
    other.resolve(splitDone());
    await Promise.all([first, second]);
  });
});

/** A browser-mode store seeded from a dev URL's query. */
async function browser(query = "") {
  env.tauri = false;
  vi.resetModules();
  mock = await import("../data/mock");
  mock.mockSeedFrom(new URLSearchParams(query));
  ({ useApp } = await import("./store"));
}
const TRIO = "hearth_home/succulent_planter_trio";
const MEMBERS = ["m10-s0", "m10-s1", "m10-s2"];
const row = (id: string) => app().data.MODELS.find((m) => m.id === id);
const openSplit = () => app().getSplitFolder("l1", TRIO);
const DRIVE = "Trove can't read this folder right now. Check that the drive is connected and that Trove can read the folder, then try again.";

describe("split folders in the browser mock", () => {
  it("splits the trio into three listed members with a list entry, and puts it back", async () => {
    await browser();
    const start = app().data;
    const fixtures = JSON.stringify(mock.MOCK_DATASET);
    expect(row("m10")?.splitPreview).toEqual({ lib: "l1", models: 3, hidden: 2 });

    await app().setPrintStatus("m10", "printed");
    useApp.setState({ route: { name: "model", id: "m10" } });
    await app().splitFolder("l1", "m10");
    await flush();
    expect(app().route).toEqual({ name: "split", lib: "l1", rel: TRIO });
    expect(drawn()).toEqual(MEMBERS);
    expect(row("m10")).toBeUndefined();
    expect(row("m10-s1")?.splitOf).toEqual({ lib: "l1", rel: TRIO, name: "succulent_planter_trio" });
    await app().listSplitFolders();
    expect(app().splitList?.items.map((l) => l.rel)).toEqual([TRIO]);

    await app().regroupFolder("l1", TRIO);
    expect(app().route).toEqual({ name: "model", id: "m10" });
    expect(row("m10")?.printStatus).toBe("printed");
    expect(app().data.MODELS.map((m) => m.id)).toEqual(start.MODELS.map((m) => m.id));
    expect(app().data.stats).toEqual(start.stats);
    expect(app().data.CREATORS).toEqual(start.CREATORS);
    expect(app().data.COLLECTIONS).toEqual(start.COLLECTIONS);
    expect(JSON.stringify(mock.MOCK_DATASET)).toBe(fixtures);
  });

  it.each([["splitHidden=0", 0], ["splitHidden=1", 1], ["", 2]])("previews the hidden files with %j", async (query, hidden) => {
    await browser(query);
    expect(row("m10")?.splitPreview?.hidden).toBe(hidden);
  });

  it("starts already split with split=1", async () => {
    await browser("split=1");
    expect(row("m10")).toBeUndefined();
    expect(app().fav).not.toContain("m10");
    await openSplit();
    expect(drawn()).toEqual(MEMBERS);
  });

  it("has a split inside the split with split=nested, removed with the outer one", async () => {
    await browser("split=nested");
    await openSplit();
    expect(app().splitView).toMatchObject({ state: "ready", folder: { inner: 1 } });
    await app().listSplitFolders();
    expect(app().splitList?.items).toHaveLength(2);

    await app().regroupFolder("l1", TRIO);
    await app().listSplitFolders();
    expect(app().splitList?.items).toEqual([]);
  });

  it("lists nothing for the folder with split=empty, and regroup brings the trio back", async () => {
    await browser("split=empty");
    expect(app().data.MODELS.some((m) => m.id.startsWith("m10"))).toBe(false);
    await openSplit();
    expect(app().splitView).toMatchObject({ state: "ready", folder: { state: "active", members: [] } });
    await app().regroupFolder("l1", TRIO);
    expect(row("m10")).toBeDefined();
  });

  it("has a choice without effect with split=dormant, which can only be forgotten", async () => {
    await browser("split=dormant");
    expect(row("m10")).toBeDefined();
    expect(row("m10")?.splitPreview).toBeUndefined();
    await openSplit();
    expect(app().splitView).toMatchObject({ state: "ready", folder: { state: "dormant", members: [] } });

    expect(await app().regroupFolder("l1", TRIO)).toMatchObject({ outcome: "forgotten", models: 0 });
    expect(app().toastMsg).toBe(FORGOTTEN);
  });

  it("says a folder without a choice is not split", async () => {
    await browser("split=1");
    await app().getSplitFolder("l1", "elsewhere");
    expect(app().splitView).toMatchObject({ state: "ready", folder: { state: "gone", name: "", members: [] } });
  });

  it("refuses with the scanning message under mockFail=splitFolder, and a retry splits", async () => {
    await browser("mockFail=splitFolder");
    expect(await app().splitFolder("l1", "m10")).toEqual(
      { outcome: "refused", message: "Trove is scanning this library. Try again when it finishes, or stop the scan first." });
    expect(row("m10")).toBeDefined();
    mock.mockSetFailure(null);
    expect(await app().splitFolder("l1", "m10")).toMatchObject({ outcome: "done" });
  });

  it("refuses with the drive message under mockSplit=drive", async () => {
    await browser("mockSplit=drive");
    expect(await app().splitFolder("l1", "m10")).toEqual({ outcome: "refused", message: DRIVE });
    expect(app().stale).toBe(false);
  });

  it("fails the first read after a split under mockSplit=stale, and a retry reads", async () => {
    await browser("mockSplit=stale");
    useApp.setState({ route: { name: "model", id: "m10" } });
    expect(await app().splitFolder("l1", "m10")).toMatchObject({ outcome: "stale" });
    expect({ stale: app().stale, drawn: drawn(), listed: !!row("m10") }).toEqual({ stale: true, drawn: "stale", listed: true });
    await app().retryRefresh();
    await flush();
    expect({ stale: app().stale, drawn: drawn(), listed: !!row("m10") }).toEqual({ stale: false, drawn: MEMBERS, listed: false });
  });

  it("holds the command and then the read under mockSplit=slow", async () => {
    await browser("mockSplit=slow");
    const waits: { ms: number; go: () => void }[] = [];
    mock.mockSetDefer((ms) => new Promise((go) => { waits.push({ ms, go }); }));
    useApp.setState({ route: { name: "model", id: "m10" } });
    const split = app().splitFolder("l1", "m10");
    await flush();
    expect(waits.map((w) => w.ms)).toEqual([4000]);
    waits[0].go();
    await flush();
    expect(waits.map((w) => w.ms)).toEqual([4000, 2000]);
    expect(drawn()).toBe("loading");
    waits[1].go();
    await split;
    await flush();
    expect(drawn()).toEqual(MEMBERS);
  });
});

describe("two libraries, overtaken reads and pages that go", () => {
  const queued = () => {
    bridge.setPrintStatus.mockResolvedValueOnce(dataset("p", "other"));
    return app().setPrintStatus("other", "queued");
  };
  beforeEach(() => {
    useApp.setState({ route: splitPage });
    bridge.getDataset.mockResolvedValue(dataset("p", "other"));
    bridge.regroupFolder.mockResolvedValue(regrouped());
  });

  it("publishes nothing while a second library's edit is still out", async () => {
    const first = deferred<ReturnType<typeof splitDone>>();
    const second = deferred<ReturnType<typeof splitDone>>();
    bridge.splitFolder.mockReturnValueOnce(first.promise).mockReturnValueOnce(second.promise);
    const seen = published();
    const a = app().splitFolder("l1", "parent");
    const b = app().splitFolder("l2", "x");
    first.resolve(splitDone());
    await flush();
    void app().refresh();
    await flush();
    expect(seen).toEqual([]);

    second.resolve(splitDone());
    await Promise.all([a, b]);
    expect(seen.length).toBeGreaterThan(0);
  });

  it("still moves to the survivor when the regroup's first read is overtaken", async () => {
    const read = deferred<Dataset>();
    bridge.getDataset.mockReturnValueOnce(read.promise);
    const done = app().regroupFolder("l1", "trio");
    await flush();
    await queued();
    read.resolve(dataset("old"));
    await done;

    expect(app().route).toEqual({ name: "model", id: "p" });
  });

  it("still leaves the notice when the read after an overtaken one fails", async () => {
    const read = deferred<Dataset>();
    bridge.getDataset.mockReturnValueOnce(read.promise).mockRejectedValueOnce("drive away");
    const done = app().regroupFolder("l1", "trio");
    await flush();
    // A status write that fails overtakes the read without bringing a list.
    bridge.setPrintStatus.mockRejectedValueOnce("no");
    await app().setPrintStatus("other", "queued");
    read.resolve(dataset("old"));

    expect(await done).toMatchObject({ outcome: "stale" });
    expect(app().stale).toBe(true);
    expect(bridge.getDataset).toHaveBeenCalledTimes(2);
  });

  it("keeps the split's own page when an answer for the folder left behind arrives late", async () => {
    const left = deferred<ReturnType<typeof folderOf>>();
    bridge.getSplitFolder.mockReturnValueOnce(left.promise);
    useApp.setState({ route: { name: "split", lib: "l2", rel: "other" } });
    void app().getSplitFolder("l2", "other");
    app().nav(detail);
    bridge.splitFolder.mockResolvedValueOnce(splitDone());
    bridge.getDataset.mockRejectedValueOnce("drive away");
    await app().splitFolder("l1", "parent");
    left.resolve(folderOf("p"));
    await flush();

    expect(app().splitView).toEqual({ lib: "l1", rel: "trio", state: "stale" });
  });

  it("toasts a refusal when the read after it removed the model on screen", async () => {
    useApp.setState({ route: detail });
    bridge.splitFolder.mockRejectedValueOnce("The index changed.");

    await app().splitFolder("l1", "parent");

    expect(app().toastMsg).toBe("The index changed.");
  });
});

describe("leaving the page a submission was made from", () => {
  const settings = { name: "settings" } as const;
  let said: string[];
  /** Two submissions of one kind, each answered by hand. */
  const two = <T,>(command: "splitFolder" | "regroupFolder") => {
    const answers = [deferred<T>(), deferred<T>()];
    bridge[command].mockReturnValueOnce(answers[0].promise).mockReturnValueOnce(answers[1].promise);
    return answers;
  };

  beforeEach(() => {
    useApp.setState({ route: detail });
    bridge.getDataset.mockResolvedValue(dataset("p", "other"));
    bridge.listSplitFolders.mockResolvedValue([]);
    bridge.splitFolder.mockResolvedValue(splitDone());
    bridge.regroupFolder.mockResolvedValue(regrouped());
    said = [];
    const { toast } = app();
    useApp.setState({ toast: (message) => { said.push(message); toast(message); } });
  });

  it.each([
    ["split", detail, () => app().splitFolder("l1", "parent"), "Folder split."],
    ["regroup", splitPage, () => app().regroupFolder("l1", "trio"), "Folder regrouped."],
  ] as const)("does not move a %s after the user left and came back to the very same page", async (_, page, submit, toast) => {
    useApp.setState({ route: page });
    const sent = submit();
    app().nav(settings);
    app().nav(page);
    await sent;

    expect(app().route).toBe(page);
    expect(said).toEqual([toast]);
  });

  it("lets go of every library's submission, not only the first", async () => {
    const [first, second] = two<ReturnType<typeof splitDone>>("splitFolder");
    const a = app().splitFolder("l1", "parent");
    const b = app().splitFolder("l2", "x");
    app().nav(settings);
    app().nav(detail);
    second.resolve(splitDone("bin"));
    await flush();
    expect(app().route).toBe(detail);
    first.resolve(splitDone());
    await Promise.all([a, b]);

    expect(app().route).toBe(detail);
    expect(said).toEqual(["Folder split.", "Folder split."]);
  });

  it("lets go of the other library's submission when a split moves to its page", async () => {
    const [first, second] = two<ReturnType<typeof splitDone>>("splitFolder");
    const a = app().splitFolder("l1", "parent");
    const b = app().splitFolder("l2", "x");
    first.resolve(splitDone());
    await flush();
    expect(app().route).toEqual(splitPage);
    expect(app().edits.l2).toEqual({ origin: null });
    second.resolve(splitDone("bin"));
    await Promise.all([a, b]);

    expect(app().route).toEqual(splitPage);
    expect(said).toEqual(["Folder split."]);
  });

  it("moves once when one list answers two regroups made from the same page", async () => {
    useApp.setState({ route: splitPage });
    const [first, second] = two<Regrouped>("regroupFolder");
    const a = app().regroupFolder("l1", "trio");
    const b = app().regroupFolder("l2", "bin");
    first.resolve(regrouped());
    await flush();
    second.resolve(regrouped({ lib: "l2", rel: "bin", modelId: "other" }));
    await Promise.all([a, b]);

    expect(app().route).toEqual({ name: "model", id: "p" });
    expect(said).toEqual(["Folder regrouped."]);
  });

  it("says a detached regroup that left several models, once, and stays", async () => {
    useApp.setState({ route: splitPage });
    bridge.regroupFolder.mockResolvedValueOnce(regrouped({ models: 2, modelId: undefined }));
    const sent = app().regroupFolder("l1", "trio");
    app().closeEdit("l1");
    await sent;

    expect(app().route).toBe(splitPage);
    expect(said).toEqual(["Folder regrouped."]);
  });

  it("closes the second library's submission and leaves the first its destination", async () => {
    const [first, second] = two<ReturnType<typeof splitDone>>("splitFolder");
    const a = app().splitFolder("l1", "parent");
    const b = app().splitFolder("l2", "x");
    app().closeEdit("l2");
    second.resolve(splitDone("bin"));
    await flush();
    expect(app().route).toBe(detail);
    first.resolve(splitDone());
    await Promise.all([a, b]);

    expect(app().route).toEqual(splitPage);
    expect(said).toEqual(["Folder split."]);
  });

  it("says a refusal that arrives on the Libraries page, once", async () => {
    bridge.splitFolder.mockRejectedValueOnce("Refused.");
    const sent = app().splitFolder("l1", "parent");
    app().nav({ name: "storage" });
    await sent;

    expect(app().route).toEqual({ name: "storage" });
    expect(said).toEqual(["Refused."]);
  });
});

describe("folder commands on the bridge", () => {
  it("sends the contract's command names and arguments", async () => {
    const real = await vi.importActual<typeof import("./tauri")>("./tauri");
    await real.api.splitFolder("l1", "m10");
    await real.api.regroupFolder("l1", "");
    await real.api.listSplitFolders();
    await real.api.getSplitFolder("l1", "a/b");
    expect(invoke.mock.calls).toEqual([
      ["split_folder", { lib: "l1", modelId: "m10" }],
      ["regroup_folder", { lib: "l1", rel: "" }],
      ["list_split_folders", undefined],
      ["get_split_folder", { lib: "l1", rel: "a/b" }],
    ]);
  });

  it("has a browser stand-in that splits the trio and puts it back", async () => {
    const F = "hearth_home/succulent_planter_trio";
    const whole = mock.mockSplitDataset(mock.MOCK_DATASET);
    expect(await mock.mockSplitFolder("l1", "m10")).toEqual({ lib: "l1", rel: F, outcome: "done", models: 3 });
    const split = mock.mockSplitDataset(whole);
    expect(split.MODELS.some((m) => m.id === "m10")).toBe(false);
    expect(await mock.mockListSplitFolders()).toEqual([{ lib: "l1", rel: F, name: "succulent_planter_trio" }]);
    const folder = await mock.mockGetSplitFolder("l1", F);
    expect(folder).toMatchObject({ state: "active", inner: 0 });
    expect(folder.members.map((m) => m.id).every((id) => split.MODELS.some((m) => m.id === id))).toBe(true);
    expect(await mock.mockRegroupFolder("l1", F)).toEqual({ lib: "l1", rel: F, outcome: "done", models: 1, modelId: "m10" });
    const back = mock.mockSplitDataset(split);
    expect(back.MODELS.map((m) => m.id)).toEqual(whole.MODELS.map((m) => m.id));
    expect(back.stats).toEqual(whole.stats);
  });
});
