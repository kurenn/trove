/* store.ts — global UI state + the active dataset (Zustand).
   The dataset lives here so it can be swapped from mock → Rust index at runtime. */

import { create } from "zustand";
import type { Route, Dataset, Library, Model, ModelFile, Plate, PrintStatus, EditOutcome, SplitResult, RegroupResult, SplitKey, SplitLink, SplitFolderInfo } from "../data/types";
import { MOCK_DATASET, mockPlates, mockSetPlatePrinted, mockSplitDataset, mockSplitRead, mockSplitFolder, mockRegroupFolder, mockListSplitFolders, mockGetSplitFolder } from "../data/mock";
import { isTauri, api, loadConvert } from "./tauri";
import { searchKey, needsIndex, type Settled } from "./search";
import { fmtNum } from "./format";

export type Phase = "setup" | "app";

/** The Detail "Plates" panel's data. The store owns loading/ready/error so the
    screen only renders it. `key` is the file path (file name in the browser mock). */
export interface PlatesState {
  key: string;
  state: "loading" | "ready" | "error";
  /** The file is a slicer project (only meaningful once `ready`). */
  project: boolean;
  items: Plate[];
  /** More plates exist than `items` holds. */
  truncated: boolean;
  /** Some previews were left unread to keep the read quick. */
  previewsSkipped: boolean;
  error?: string;
}

export interface TweakState {
  dark: boolean;
  accent: string;
}

interface AppState {
  phase: Phase;
  route: Route;
  /** The text in the search box. */
  query: string;
  /** The search the lists are computed from: a text and the answer to it, written
      together. Under Tauri a text of three or more characters is answered
      (debounced) by the backend's ranked search, `search_model_ids`, which is the
      only way real (slim) data can be found by filename; a shorter text, an empty
      one and the browser mock are answered at once by `applyFilters`' own
      substring search. While `query` has no answer yet this stays on the previous
      text. */
  settled: Settled;
  fav: string[];
  sidebarOpen: boolean;
  searchOpen: boolean;
  toastMsg: string | null;
  tweaks: TweakState;
  /** User's display name (captured in onboarding, personalizes the app). */
  name: string;
  /** Quick Find global hotkey (Tauri accelerator). */
  quickfindShortcut: string;
  /** Version string of an available app update (from the updater), else null. */
  updateVersion: string | null;
  setUpdateVersion: (v: string | null) => void;

  /** Active dataset — mock by default, replaced by the Rust index under Tauri. */
  data: Dataset;
  libraries: Library[];
  loading: boolean;
  /** True once the first dataset is available to show: immediately in the browser
      (mock), and after the first Tauri index load completes. Drives the boot splash. */
  ready: boolean;
  /** Full per-model records (files/parts/folder/desc) hydrated on demand for the
      detail view — kept out of the slim MODELS grid payload. Keyed by model id. */
  details: Record<string, Model>;
  /** Fetch + cache the heavy fields for one model (no-op in the browser/mock). */
  hydrateModel: (id: string) => Promise<void>;
  /** Generated/cached render thumbnails keyed by model id. Kept separate from the
      MODELS array so a single thumbnail completion only re-renders its own card. */
  thumbs: Record<string, string>;
  setThumb: (id: string, url: string) => void;

  setPhase: (p: Phase) => void;
  nav: (r: Route) => void;
  setQuery: (q: string) => void;
  toggleFav: (id: string) => void;
  setSidebarOpen: (v: boolean) => void;
  setSearchOpen: (v: boolean) => void;
  toast: (msg: string) => void;
  clearToast: () => void;
  toggleTheme: () => void;
  setAccent: (hex: string) => void;

  /** Live scan for the sidebar indexing indicator (null when idle). */
  scan: ScanLive | null;
  setData: (d: Dataset) => void;
  setLibraries: (l: Library[]) => void;
  applyScanProgress: (p: ScanProgress) => void;
  /** Resolves once a read sent after the call is published or has failed. */
  refresh: () => Promise<void>;
  /** Moves each time a refresh is published. */
  revision: number;
  /** Submissions out, by library; while one is, offer no other for that library.
      `origin` is the page it leads on from, null once it may not move the app. */
  edits: Record<string, { origin: Route | null }>;
  splitFolder: (lib: string, modelId: string) => Promise<EditOutcome<SplitResult>>;
  regroupFolder: (lib: string, rel: string) => Promise<EditOutcome<RegroupResult>>;
  /** The dialog was closed: the submission goes on but no longer moves the app. */
  closeEdit: (lib: string) => void;
  /** Models a committed split took off the list, by id, until listed again. A page
      still on one says the folder was split instead of redirecting. */
  replaced: Record<string, SplitKey>;
  /** An edit was committed and the list could not be read since. */
  stale: boolean;
  /** Read the list again; edits nothing. */
  retryRefresh: () => Promise<void>;
  /** The split folder page's data; null until a page asked. Read it only when
      `lib` and `rel` match the page's. */
  splitView: SplitView | null;
  /** Load (or load again) one split folder; its members are listed models only. */
  getSplitFolder: (lib: string, rel: string) => Promise<void>;
  /** The split choices for the Libraries page; null until it asked. */
  splitList: SplitList | null;
  listSplitFolders: () => Promise<void>;

  /** Rename a creator (persisted under Tauri; survives rescans). */
  renameCreator: (id: string, name: string) => Promise<void>;
  /** Create a user-defined collection; returns its id (null on failure). */
  createCollection: (name: string) => Promise<string | null>;
  addToCollection: (collectionId: string, modelId: string) => Promise<void>;
  removeFromCollection: (collectionId: string, modelId: string) => Promise<void>;
  deleteCollection: (id: string) => Promise<void>;
  /** Set a model's print status ("" clears it). Under Tauri the backend persists it
      and returns the rebuilt dataset; a failure toasts and leaves state untouched. */
  setPrintStatus: (modelId: string, status: PrintStatus) => Promise<void>;

  /** Plates of the .3mf Detail is showing (null when none is in view). */
  plates: PlatesState | null;
  /** In-flight plate writes keyed `${key}#${index}`; `gen` identifies the write,
      `printed` is the value it is writing (merged over a freshly loaded list). */
  platesPending: Record<string, { gen: number; printed: boolean }>;
  /** Load (or, with no file, clear) the plates. Only the newest request's result applies. */
  loadPlates: (file?: ModelFile) => Promise<void>;
  /** Re-issue the load for the current file (the panel's Retry). */
  retryPlates: () => Promise<void>;
  /** Optimistically set one plate printed/not; a failed write reverts and toasts. */
  togglePlate: (key: string, index: number, printed: boolean) => Promise<void>;

  setName: (n: string) => void;
  setQuickfindShortcut: (acc: string) => void;
  /** Finish onboarding: persist the name + mark onboarded, enter the app. */
  completeOnboarding: (name: string) => void;
  /** Skip onboarding: mark onboarded (so it doesn't nag), enter the app. */
  skipOnboarding: () => void;
  /** Re-run the onboarding flow (from Settings). */
  replayOnboarding: () => void;
}

export interface ScanProgress {
  libId: string;
  models: number;
  files: number;
  done: boolean;
  cancelled: boolean;
  phase: string; // "scanning" | "previews" | "done"
  changed: number; // new/changed models this scan
}

/** Live in-flight scan, surfaced in the sidebar indexing indicator. */
export interface ScanLive {
  libId: string;
  phase: string;
  files: number;
  models: number;
}

let toastTimer: ReturnType<typeof setTimeout> | undefined;

// State of the backend search behind `settled`. A sequence number — not just
// clearing the timer — is what protects against a SLOW response landing after a
// newer, faster one: e.g. "bat"'s request is still in flight when the user types
// "batman", whose (faster) response should win; without the check, "bat"'s
// response arriving later would clobber it.
let searchTimer: ReturnType<typeof setTimeout> | undefined; // defined only while a debounce waits
let searchSeq = 0;      // raised by every setQuery that changes the trimmed key
let inFlight = false;   // a request for searchSeq was sent and has not ended
let dirty = false;      // a refresh or rename came while inFlight
const SEARCH_DEBOUNCE_MS = 200;

/** Ask the backend for `key` on behalf of sequence `seq`, and settle its end. */
function send(key: string, seq: number) {
  inFlight = true;
  const end = (apply: () => void) => {
    // A request that a newer text replaced changes nothing, however it ends.
    if (seq !== searchSeq) return;
    inFlight = false;
    apply();
    // The data changed while this request was out: ask once more.
    if (dirty) {
      dirty = false;
      send(key, seq);
    }
  };
  api.searchModelIds(key).then(
    (ids) => end(() => useApp.setState({ settled: { query: key, by: "index", ids } })),
    (e) => end(() => {
      console.error("searchModelIds failed", e);
      // A failed re-ask keeps the ranked list: the client search cannot see file
      // names, so falling back could drop a hit that is on screen.
      const { settled } = useApp.getState();
      if (settled.by === "index" && settled.query === key) return;
      useApp.setState({ settled: { query: key, by: "fallback" } });
    }),
  );
}

/** The data behind the ranking changed: ask the search on screen again. `settled`
    is not written here, so the list on screen does not turn pending. */
function reissue() {
  const key = searchKey(useApp.getState().query);
  if (!needsIndex(key, isTauri)) return;
  // A debounce still waits: its request will read the new data.
  if (searchTimer !== undefined) return;
  // Coalesce: refreshes can arrive faster than a search ends, and sending each
  // would replace the one before it for as long as they keep coming.
  if (inFlight) {
    dirty = true;
    return;
  }
  send(key, searchSeq);
}

/** Resolve a dataset's cached thumbnail + folder-image paths to asset URLs and
    seed the per-id thumb map (preserving runtime-generated renders). Shared by
    refresh and the mutating commands so all paths produce display-ready data. */
async function resolveAssets(data: Dataset, prevThumbs: Record<string, string>) {
  const conv = await loadConvert();
  data.MODELS = data.MODELS.map((m) => ({
    ...m,
    thumb: m.thumb ? conv(m.thumb) : undefined,
    preview: m.preview ? conv(m.preview) : undefined,
  }));
  const seeded: Record<string, string> = Object.fromEntries(
    Object.entries(prevThumbs).filter(([, url]) => url.startsWith("data:")),
  );
  for (const m of data.MODELS) if (m.thumb) seeded[m.id] = m.thumb;
  return { data, seeded };
}

/* ── Publication: which answer may reach the screen ──
   Dataset answers come back in any order. `epoch` moves when an edit (split or
   regroup) starts or settles and when a status write settles; an answer asked for
   before such a move describes an older library and is not shown, and neither is
   one that ends while an edit is out. Starting a refresh does not move it, or a
   steady stream of them would leave none to show. */
let epoch = 0;
let editing = 0;  // edits sent and not yet settled
let editMark = 0; // moves when an edit settles; a detail read during one may be newer than the list

/** May an answer asked for at epoch `since` still be shown? */
const current = (since: number) => editing === 0 && since === epoch;

/** The one way a dataset answer reaches the screen. A list ends every wait for
    one, and the split page's members are cut to the listed models, all in the
    same update. */
function publish(since: number, patch: () => Partial<AppState>): boolean {
  if (!current(since)) return false;
  const next = patch();
  const rows = next.data?.MODELS;
  if (rows) {
    const { splitView, replaced } = useApp.getState();
    gated.clear();
    next.stale = false;
    // The notice on the split page goes with the list that ends it.
    if (splitView?.state === "stale") next.splitView = null;
    else if (splitView?.state === "ready") next.splitView = { ...splitView, folder: listedMembers(splitView.folder, rows) };
    next.replaced = Object.fromEntries(Object.entries(replaced).filter(([id]) => !rows.some((m) => m.id === id)));
  }
  useApp.setState(next);
  return true;
}

/** A write's list. If it ends a wait, the cached details go as at a refresh, and
    what was held back is read again. */
function publishWrite(since: number, patch: () => Partial<AppState>): boolean {
  const waited = gated.size > 0;
  const shown = publish(since, () => (waited ? { ...patch(), details: {} } : patch()));
  if (shown && waited) reload();
  return shown;
}

function beginEdit() {
  editing++;
  epoch++;
}

function settleEdit() {
  editing--;
  epoch++;
  editMark++;
  if (editing === 0) held = false;
}

/* ── Refresh: one read at a time ──
   A request made while a read is out is answered by the next one. A read that is
   not shown passes its callers on to the next, so each caller is settled by a
   publication or a failure of a read made after its request. */
interface Waiter {
  done: (shown: boolean) => void;
  /** What to write together with the publication that answers this caller;
      `patch` is what that publication already holds. */
  arrive?: (rows: Model[], patch: Partial<AppState>) => Partial<AppState>;
  /** The caller has a committed edit to show: if its read fails and no write has
      shown the list by then, the notice stays. */
  committed?: boolean;
}
let queue: Waiter[] = []; // callers the next read answers
let reading = false;
let held = false;         // a read ended inside an edit: the next waits for it to settle

/** Ask for a read; resolves true once one is published, false if it failed. */
function requestRefresh(hooks?: Omit<Waiter, "done">): Promise<boolean> {
  return new Promise((done) => {
    queue.push({ ...hooks, done });
    void pump();
  });
}

async function readDataset() {
  if (!isTauri) {
    await mockSplitRead();
    // Applied to what is on screen now, so local browser edits are kept.
    const { data, thumbs } = useApp.getState();
    return { data: mockSplitDataset(data), seeded: thumbs, libraries: undefined };
  }
  const [raw, libraries] = await Promise.all([api.getDataset(), api.listLibraries()]);
  return { ...(await resolveAssets(raw, useApp.getState().thumbs)), libraries };
}

async function pump() {
  if (reading || held || queue.length === 0) return;
  reading = true;
  const batch = queue.splice(0);
  const since = epoch;
  useApp.setState({ loading: true });
  let answer: Awaited<ReturnType<typeof readDataset>> | undefined;
  try {
    answer = await readDataset();
  } catch (e) {
    console.error("refresh failed", e);
  }
  reading = false;
  if (!current(since)) {
    // Overtaken: neither its list nor its failure says anything about now.
    queue = batch.concat(queue);
    held = editing > 0;
    useApp.setState({ loading: false });
    void pump();
    return;
  }
  let shown = false;
  try {
    if (answer) {
      const { data, seeded, libraries } = answer;
      shown = publish(since, () => {
        const s = useApp.getState();
        // Drop cached hydrations — a rescan may have changed a model's files/parts.
        const patch: Partial<AppState> = {
          data, thumbs: seeded, details: {}, fav: s.fav.filter((id) => data.MODELS.some((m) => m.id === id)),
          revision: s.revision + 1, loading: false, ready: true,
        };
        if (libraries) patch.libraries = libraries;
        for (const w of batch) Object.assign(patch, w.arrive?.(data.MODELS, patch));
        return patch;
      });
      reissue();
      // Kick a gentle, throttled background pass to render thumbnails for any
      // image-less models that still need one (off the main thread, ≤2 at a time).
      // Folder-image models are handled by the Rust scanner's downscale cache, so
      // browsing only ever reads LOCAL assets — never streams off a network share.
      if (isTauri) import("../three/thumbs").then(({ sweepThumbs }) => sweepThumbs(data.MODELS)).catch(() => {});
    } else {
      // `ready` flips true even on failure so the boot splash never traps the user.
      useApp.setState({ loading: false, ready: true });
      if (batch.some((w) => w.committed)) gateFailed();
    }
    reload();
  } finally {
    batch.forEach((w) => w.done(shown));
    void pump();
  }
}

/** Fetch again what the screen shows beside the dataset. */
function reload() {
  const { route, data, hydrateModel, getSplitFolder, listSplitFolders } = useApp.getState();
  if (route.name === "model" && data.MODELS.some((m) => m.id === route.id)) void hydrateModel(route.id);
  if (route.name === "split") void getSplitFolder(route.lib, route.rel);
  if (route.name === "storage") void listSplitFolders();
}

/** A mutating command's rebuilt dataset. If it was overtaken it is not shown, and
    the list is read again instead. */
async function runWrite<T>(call: () => Promise<T>, datasetOf: (answer: T) => Dataset) {
  const since = epoch;
  const answer = await call();
  const { data, seeded } = await resolveAssets(datasetOf(answer), useApp.getState().thumbs);
  const shown = publishWrite(since, () => ({ data, thumbs: seeded }));
  if (!shown) await requestRefresh();
  return { answer, shown };
}

/* ── What the screens show beside the dataset: members and choices ──
   Read again with each new list. An answer is dropped when a newer one is already
   shown, when another folder was asked for since, or when a commit made it wrong.
   Leaving for a page that asks for none drops nothing: the late answer is still
   stored, so a page uses `splitView` only when `lib` and `rel` are its own.
   Nor is an answer dropped because a newer read is out: under a stream of lists
   that would show none. */
/** The split folder page. "loading" and "stale" also stand for the time between a
    commit and the list that shows it. */
export type SplitView = SplitKey & (
  | { state: "loading" }
  /** The commit is in but the list could not be read: show the notice. */
  | { state: "stale" }
  | { state: "error"; error: string }
  | { state: "ready"; folder: SplitFolderInfo }
);
export interface SplitList {
  state: "loading" | "ready" | "error";
  /** The last list read; kept while reading again and after a failure. */
  items: SplitLink[];
  error?: string;
}

/** Libraries with a commit the list does not show yet: their members wait. */
const gated = new Map<string, "loading" | "stale">();
let viewSeq = 0, viewFloor = 0; // members reads sent; those up to the floor are old
let listSeq = 0, listFloor = 0; // the same for the choices

const sameFolder = (a: SplitKey | null, b: SplitKey) => a?.lib === b.lib && a.rel === b.rel;

function listedMembers(folder: SplitFolderInfo, rows: Model[]): SplitFolderInfo {
  const ids = new Set(rows.map((m) => m.id));
  return { ...folder, members: folder.members.filter((m) => ids.has(m.id)) };
}

/** A commit landed: nothing read before it says what the library holds now. */
function gate(lib: string) {
  gated.set(lib, "loading");
  listFloor = listSeq;
  const { splitView } = useApp.getState();
  if (splitView?.lib !== lib) return;
  viewFloor = viewSeq;
  useApp.setState({ splitView: { lib, rel: splitView.rel, state: "loading" } });
}

/** The read that should have shown a commit failed. A write may have shown it
    meanwhile: then nothing is held back and there is nothing to report. */
function gateFailed() {
  if (gated.size === 0) return;
  for (const lib of gated.keys()) gated.set(lib, "stale");
  const { splitView } = useApp.getState();
  useApp.setState({
    stale: true,
    ...(splitView && gated.has(splitView.lib)
      ? { splitView: { lib: splitView.lib, rel: splitView.rel, state: "stale" } } : {}),
  });
}

/* ── Split and regroup: one submission at a time per library ──
   The store, not the dialog, holds where a submission leads: closing the dialog
   or going elsewhere drops the navigation and nothing else. */
const BUSY_EDIT = "Trove is already changing this library. Try again when it finishes.";
const UPDATE_FAILED = "Trove couldn't update this folder.";
const FORGOTTEN = "Split forgotten. Listed models haven't changed. The next scan of this library checks the folder again.";

/** The route is changing: every submission out lets go of its page, for good. */
const letGo = (edits: AppState["edits"]): AppState["edits"] =>
  Object.fromEntries(Object.keys(edits).map((lib) => [lib, { origin: null }]));

/** Neither closed nor left. `nav` and the store's own moves clear `origin`; the
    comparison also catches a route set any other way. */
const attached = (lib: string) => {
  const { edits, route } = useApp.getState();
  return edits[lib]?.origin === route;
};

/** Send one edit and settle it: a refusal is answered here, a result by `show`.
    The library stays busy until the list has been read again. */
async function submit<R extends SplitResult | RegroupResult>(
  lib: string,
  command: () => Promise<R>,
  show: (result: R) => Promise<EditOutcome<R>>,
): Promise<EditOutcome<R>> {
  const { edits, route } = useApp.getState();
  if (edits[lib]) return { outcome: "refused", message: BUSY_EDIT };
  useApp.setState({ edits: { ...edits, [lib]: { origin: route } } });
  beginEdit();
  try {
    let result: R;
    try {
      result = await command();
    } catch (e) {
      settleEdit();
      const message = typeof e === "string" ? e : UPDATE_FAILED;
      // A refusal may have changed the library's status. A failed read is not reported,
      // and while another library's edit holds the reads the answer does not wait.
      const read = requestRefresh();
      if (editing === 0) await read;
      // Inline needs the dialog, and its page may have gone with that read.
      const { route: page, data: list } = useApp.getState();
      const gone = page.name === "model" && !list.MODELS.some((m) => m.id === page.id);
      if (!attached(lib) || gone) useApp.getState().toast(message);
      return { outcome: "refused", message };
    }
    settleEdit();
    gate(lib);
    return await show(result);
  } finally {
    const { [lib]: _done, ...rest } = useApp.getState().edits;
    useApp.setState({ edits: rest });
  }
}

/* ── Detail records ── */
const hydrations = new Map<string, { revision: number; editMark: number; run: Promise<void> }>();

async function readDetail(id: string, revision: number, mark: number) {
  try {
    const full = await api.getModel(id);
    if (!full) return;
    // Resolve the cached image paths to asset URLs (same as resolveAssets) so the
    // detail poster works; the file/folder paths stay raw (used via Tauri at click).
    const conv = await loadConvert();
    const s = useApp.getState();
    // Asked before an edit that has settled since: it may describe a model that is no longer listed.
    if (mark !== editMark) return;
    // A read made for an older list does not replace one made since.
    if (revision !== s.revision && s.details[id]) return;
    const ready: Model = {
      ...full,
      thumb: full.thumb ? conv(full.thumb) : undefined,
      preview: full.preview ? conv(full.preview) : undefined,
      // The dataset row is authoritative for status: an edit made while this
      // fetch was in flight must not be undone by the older snapshot.
      printStatus: s.data.MODELS.find((m) => m.id === id)?.printStatus ?? "",
    };
    useApp.setState({ details: { ...s.details, [id]: ready } });
  } catch (e) {
    console.error("hydrateModel failed", id, e);
  }
}

/** Tail of the print-status write queue (see `setPrintStatus`). */
let statusChain: Promise<void> = Promise.resolve();

// Plates: a monotonic request token (same idea as `searchSeq`) so only the newest
// load applies — including `loadPlates(undefined)`, which bumps it so a late result
// for the previous file is dropped. `platesFile` is what Retry re-issues; `plateGen`
// numbers plate writes so a superseded write's result can be told apart.
let platesReq = 0;
let platesFile: ModelFile | undefined;
let plateGen = 0;
// A load can't be ordered against a write by the backend (it snapshots ticks mid-read
// and responses arrive in any order), so the store does it: `writeSeq` counts
// successful plate writes, each load remembers the value it started at, and writes
// newer than that are laid over its result. Entries a load already saw are pruned.
let writeSeq = 0;
const confirmed: Record<string, Record<number, { printed: boolean; seq: number }>> = {};

const plateKey = (key: string, index: number) => `${key}#${index}`;

function withPrinted(p: PlatesState, index: number, printed: boolean): PlatesState {
  return { ...p, items: p.items.map((it) => (it.index === index ? { ...it, printed } : it)) };
}

/** Browser-only: update a user collection's membership + count in place. */
function mutateMembers(d: Dataset, collectionId: string, fn: (ms: string[]) => string[]): Dataset {
  return {
    ...d,
    COLLECTIONS: d.COLLECTIONS.map((c) => {
      if (c.id !== collectionId) return c;
      const members = fn(c.members ?? []);
      return { ...c, members, count: members.length };
    }),
  };
}

const TWEAKS_KEY = "trove.tweaks";
function loadTweaks(): TweakState {
  try {
    const raw = localStorage.getItem(TWEAKS_KEY);
    if (raw) return { dark: false, accent: "#c2693d", ...JSON.parse(raw) };
  } catch { /* ignore */ }
  return { dark: false, accent: "#c2693d" };
}
function saveTweaks(t: TweakState) {
  try { localStorage.setItem(TWEAKS_KEY, JSON.stringify(t)); } catch { /* ignore */ }
}

const NAME_KEY = "trove.name";
const ONBOARDED_KEY = "trove.onboarded";
const SHORTCUT_KEY = "trove.shortcut";
export const DEFAULT_SHORTCUT = "CommandOrControl+Shift+Space";
const load = (k: string) => { try { return localStorage.getItem(k); } catch { return null; } };
const save = (k: string, v: string) => { try { localStorage.setItem(k, v); } catch { /* ignore */ } };

/** What is listed before the first read: in the browser, the mock with its split
    choices already applied. */
const firstData = isTauri ? MOCK_DATASET : mockSplitDataset(MOCK_DATASET);

export const useApp = create<AppState>((set, get) => ({
  // Show onboarding on genuine first run (no completion flag persisted yet).
  // VITE_FORCE_ONBOARDING=1 forces it on every boot (for testing the flow).
  phase: import.meta.env.VITE_FORCE_ONBOARDING === "1" || load(ONBOARDED_KEY) !== "1" ? "setup" : "app",
  route: { name: "library" },
  query: "",
  settled: { query: "", by: "client" },
  fav: firstData.MODELS.filter((m) => m.liked).map((m) => m.id),
  sidebarOpen: false,
  searchOpen: false,
  toastMsg: null,
  tweaks: loadTweaks(),
  name: load(NAME_KEY) || "",
  quickfindShortcut: load(SHORTCUT_KEY) || DEFAULT_SHORTCUT,
  updateVersion: null,

  data: firstData,
  libraries: [],
  loading: false,
  // Browser/mock data is ready instantly; under Tauri we wait for the first load.
  ready: !isTauri,
  details: {},
  thumbs: {},
  scan: null,
  plates: null,
  platesPending: {},
  revision: 0,
  edits: {},
  stale: false,
  replaced: {},
  splitView: null,
  splitList: null,

  setPhase: (phase) => set({ phase }),
  nav: (route) => set((s) => ({ route, sidebarOpen: false, edits: letGo(s.edits) })),
  setQuery: (query) => {
    const key = searchKey(query);
    // The same trimmed text (a trailing space): what is waiting, sent or settled
    // still answers it.
    if (key === searchKey(get().query)) {
      set({ query });
      return;
    }
    clearTimeout(searchTimer);
    searchTimer = undefined;
    const seq = ++searchSeq;
    inFlight = false;
    dirty = false;
    // A text the client answers settles in the same update as the box.
    if (!needsIndex(key, isTauri)) {
      set({ query, settled: { query: key, by: "client" } });
      return;
    }
    // Otherwise `settled` keeps the previous answer until this one arrives.
    set({ query });
    searchTimer = setTimeout(() => {
      searchTimer = undefined;
      send(key, seq);
    }, SEARCH_DEBOUNCE_MS);
  },
  toggleFav: (id) =>
    set((s) => ({ fav: s.fav.includes(id) ? s.fav.filter((x) => x !== id) : [...s.fav, id] })),
  setSidebarOpen: (sidebarOpen) => set({ sidebarOpen }),
  setSearchOpen: (searchOpen) => set({ searchOpen }),
  toast: (toastMsg) => {
    set({ toastMsg });
    clearTimeout(toastTimer);
    // Long enough to read: the long messages are two sentences and more.
    toastTimer = setTimeout(() => set({ toastMsg: null }), Math.max(2200, 60 * toastMsg.length));
  },
  clearToast: () => set({ toastMsg: null }),
  toggleTheme: () => set((s) => { const tweaks = { ...s.tweaks, dark: !s.tweaks.dark }; saveTweaks(tweaks); return { tweaks }; }),
  setAccent: (accent) => set((s) => { const tweaks = { ...s.tweaks, accent }; saveTweaks(tweaks); return { tweaks }; }),

  setData: (data) => set({ data }),
  setUpdateVersion: (updateVersion) => set({ updateVersion }),
  setLibraries: (libraries) => set({ libraries }),
  setThumb: (id, url) => set((s) => ({ thumbs: { ...s.thumbs, [id]: url } })),
  applyScanProgress: (p) => {
    // Update the library row (status/counts) as before…
    set((s) => ({
      libraries: s.libraries.map((l) =>
        l.id === p.libId
          ? {
              ...l, status: p.done && !p.cancelled ? l.status : "scanning",
              // A running scan starts at 0, so it may only raise the totals; "done" sets them.
              models: p.phase === "previews" ? l.models : p.done ? p.models : Math.max(l.models, p.models),
              files: p.phase === "previews" ? l.files : p.done ? p.files : Math.max(l.files, p.files),
            }
          : l
      ),
      // …and drive the live sidebar indicator. A "done" clears it only for the library
      // it shows: a repair can end while another library is still scanning.
      scan: !p.done ? { libId: p.libId, phase: p.phase, files: p.files, models: p.models }
        : s.scan?.libId === p.libId ? null : s.scan,
    }));
    // Completion toast only when the scan actually changed something — keeps
    // no-op/background rescans silent (no more phantom "Indexed N" spam).
    if (p.done && !p.cancelled && p.changed > 0) {
      const lib = get().libraries.find((l) => l.id === p.libId);
      get().toast(`Indexed ${fmtNum(lib?.models ?? 0)} model${(lib?.models ?? 0) === 1 ? "" : "s"}`);
    }
  },
  refresh: async () => {
    await requestRefresh();
  },

  splitFolder: (lib, modelId) =>
    submit(lib, () => (isTauri ? api.splitFolder(lib, modelId) : mockSplitFolder(lib, modelId)), async (result) => {
      // The split page can open at once; its members wait for the list.
      const routed = attached(lib);
      const { rel } = result;
      set((s) => ({ replaced: { ...s.replaced, [modelId]: { lib, rel } } }));
      if (routed) viewFloor = viewSeq; // an answer for another folder must not replace this one
      if (routed) {
        set((s) => ({
          route: { name: "split", lib, rel }, sidebarOpen: false, edits: letGo(s.edits),
          splitView: { lib, rel, state: "loading" },
        }));
      } else get().toast("Folder split.");
      return (await requestRefresh({ committed: true })) ? result : { outcome: "stale" as const, result };
    }),
  regroupFolder: (lib, rel) =>
    submit(lib, () => (isTauri ? api.regroupFolder(lib, rel) : mockRegroupFolder(lib, rel)), async (result) => {
      if (result.outcome === "forgotten") get().toast(FORGOTTEN);
      let routed = false;
      // The page moves in the same update that brings the new list, never before it.
      const shown = await requestRefresh({
        committed: true,
        arrive: (rows, patch) => {
          // Another submission moving with this same list has taken the page along.
          if (patch.route || !attached(lib)) return {};
          routed = true;
          const left = result.modelId;
          const to: Route = left && rows.some((m) => m.id === left) ? { name: "model", id: left } : { name: "library" };
          return { route: to, sidebarOpen: false, edits: letGo(get().edits) };
        },
      });
      if (!routed && !attached(lib) && result.outcome === "done") get().toast("Folder regrouped.");
      return shown ? result : { outcome: "stale" as const, result };
    }),
  closeEdit: (lib) => {
    const { edits } = get();
    if (edits[lib]) set({ edits: { ...edits, [lib]: { origin: null } } });
  },
  retryRefresh: () => get().refresh(),

  getSplitFolder: async (lib, rel) => {
    const seq = ++viewSeq;
    const shown = get().splitView;
    const same = sameFolder(shown, { lib, rel });
    if (!same) viewFloor = seq - 1;
    const wait = gated.get(lib);
    if (wait) {
      set({ splitView: { lib, rel, state: wait } });
      return;
    }
    // A reload keeps the members on screen until the answer is in.
    if (!(same && shown?.state === "ready")) set({ splitView: { lib, rel, state: "loading" } });
    let next: SplitView;
    try {
      const folder = await (isTauri ? api.getSplitFolder(lib, rel) : mockGetSplitFolder(lib, rel));
      next = { lib, rel, state: "ready", folder: listedMembers(folder, get().data.MODELS) };
    } catch (e) {
      next = { lib, rel, state: "error", error: String(e) };
    }
    if (seq <= viewFloor) return;
    viewFloor = seq;
    set({ splitView: next });
  },

  listSplitFolders: async () => {
    const seq = ++listSeq;
    const had = get().splitList;
    const items = had?.items ?? [];
    if (had?.state !== "ready") set({ splitList: { state: "loading", items } });
    let next: SplitList;
    try {
      next = { state: "ready", items: await (isTauri ? api.listSplitFolders() : mockListSplitFolders()) };
    } catch (e) {
      next = { state: "error", items, error: String(e) };
    }
    if (seq <= listFloor) return;
    listFloor = seq;
    set({ splitList: next });
  },

  hydrateModel: (id) => {
    // Mock/browser models are already full; only Tauri's slim grid needs hydration.
    if (!isTauri || get().details[id]) return Promise.resolve();
    const { revision } = get();
    const out = hydrations.get(id);
    if (out && out.revision === revision && out.editMark === editMark) return out.run;
    const run: Promise<void> = readDetail(id, revision, editMark).finally(() => {
      if (hydrations.get(id)?.run === run) hydrations.delete(id);
    });
    hydrations.set(id, { revision, editMark, run });
    return run;
  },

  // Apply a freshly-rebuilt dataset coming back from a mutating command (creator
  // rename, collection edits). Resolves asset URLs the same way refresh does.
  renameCreator: async (id, name) => {
    if (isTauri) {
      const { shown } = await runWrite(() => api.renameCreator(id, name), (d) => d);
      if (shown) reissue(); // creator names are ranked
    } else {
      const d = get().data;
      set({ data: { ...d, CREATORS: d.CREATORS.map((c) => (c.id === id ? { ...c, name } : c)) } });
    }
  },
  createCollection: async (name) => {
    const nm = name.trim();
    if (!nm) return null;
    if (isTauri) {
      const { answer } = await runWrite(() => api.createCollection(nm), ([, d]) => d);
      return answer[0];
    }
    const d = get().data;
    const id = "uc" + Date.now().toString(36);
    const coll = { id, name: nm, blurb: "", cover: "cube" as Dataset["COLLECTIONS"][number]["cover"], tone: "var(--accent)", count: 0, members: [] as string[] };
    set({ data: { ...d, COLLECTIONS: [...d.COLLECTIONS, coll] } });
    return id;
  },
  addToCollection: async (collectionId, modelId) => {
    if (isTauri) {
      await runWrite(() => api.addToCollection(collectionId, modelId), (d) => d);
    } else {
      set({ data: mutateMembers(get().data, collectionId, (ms) => (ms.includes(modelId) ? ms : [...ms, modelId])) });
    }
  },
  removeFromCollection: async (collectionId, modelId) => {
    if (isTauri) {
      await runWrite(() => api.removeFromCollection(collectionId, modelId), (d) => d);
    } else {
      set({ data: mutateMembers(get().data, collectionId, (ms) => ms.filter((x) => x !== modelId)) });
    }
  },
  deleteCollection: async (id) => {
    if (isTauri) {
      await runWrite(() => api.deleteCollection(id), (d) => d);
    } else {
      const d = get().data;
      set({ data: { ...d, COLLECTIONS: d.COLLECTIONS.filter((c) => c.id !== id) } });
    }
  },
  setPrintStatus: async (modelId, status) => {
    // Patch the hydrated detail record too, so an open detail view updates without
    // a refetch (the dataset rebuild only replaces the slim grid rows). Spreading
    // keeps `parts` the same reference, so nothing keyed on it resets.
    const patchDetail = (s: AppState) =>
      s.details[modelId] ? { details: { ...s.details, [modelId]: { ...s.details[modelId], printStatus: status } } } : {};
    // The status on the rows already listed; adds and removes none.
    const patchRows = (s: AppState) => ({
      data: { ...s.data, MODELS: s.data.MODELS.map((m) => (m.id === modelId ? { ...m, printStatus: status } : m)) },
      ...patchDetail(s),
    });
    if (isTauri) {
      const write = async () => {
        const since = epoch;
        try {
          const raw = await api.setPrintStatus(modelId, status);
          const { data, seeded } = await resolveAssets(raw, get().thumbs);
          // Judged against the epoch it was asked at; only then does its own settling move it.
          const shown = publishWrite(since, () => ({ data, thumbs: seeded, ...patchDetail(get()) }));
          epoch++;
          if (!shown) {
            set(patchRows);
            // Not awaited: the next status write need not wait for the list.
            void requestRefresh();
          }
        } catch (e) {
          epoch++;
          get().toast(String(e));
        }
      };
      // Each write returns a whole-dataset snapshot, so run them one at a time:
      // a slow older response must never install over a newer one. A failed write
      // toasts inside `write`, so the chain never rejects and the next still runs.
      const run = statusChain.then(write, write);
      statusChain = run;
      await run;
    } else {
      set(patchRows);
    }
  },

  loadPlates: async (file) => {
    // Every call bumps the token first — including the clear — so a late result for
    // the previous file can't repopulate `plates` after Detail moved on.
    const req = ++platesReq;
    const startSeq = writeSeq;
    platesFile = file;
    if (!file) {
      set({ plates: null });
      return;
    }
    const key = file.path || file.name;
    // Under Tauri the backend reads by path; a file without one is an unreadable project.
    if (isTauri && !file.path) {
      set({
        plates: {
          key, state: "error", project: false, items: [], truncated: false, previewsSkipped: false,
          error: "Couldn't read this project's plates.",
        },
      });
      return;
    }
    set({ plates: { key, state: "loading", project: false, items: [], truncated: false, previewsSkipped: false } });
    try {
      const res = isTauri ? await api.getPlates(file.path as string) : await mockPlates(file.name);
      // Resolve the cached preview paths to asset URLs (as hydrateModel does).
      const conv = await loadConvert();
      if (req !== platesReq) return;
      const seen = confirmed[key];
      set((s) => ({
        plates: {
          key,
          state: "ready",
          project: res.project,
          // Writes this read may not have seen win over it: one still in flight, then
          // one confirmed after this load started.
          items: res.plates.map((p) => {
            const w = s.platesPending[plateKey(key, p.index)];
            const c = seen?.[p.index];
            const printed = w ? w.printed : c && c.seq > startSeq ? c.printed : p.printed;
            return { ...p, thumb: p.thumb ? conv(p.thumb) : undefined, printed };
          }),
          truncated: res.truncated,
          previewsSkipped: res.previewsSkipped,
        },
      }));
      // This load has seen every write up to `startSeq`; later loads start past them too.
      if (seen) for (const i of Object.keys(seen)) if (seen[+i].seq <= startSeq) delete seen[+i];
    } catch (e) {
      if (req !== platesReq) return;
      const error = e instanceof Error ? e.message : String(e);
      set({ plates: { key, state: "error", project: false, items: [], truncated: false, previewsSkipped: false, error } });
    }
  },
  retryPlates: async () => {
    if (platesFile) await get().loadPlates(platesFile);
  },
  togglePlate: async (key, index, printed) => {
    const pk = plateKey(key, index);
    const cur = get().plates;
    // Only the plate list on screen; a plate with a write in flight ignores further toggles.
    if (cur?.key !== key || cur.state !== "ready" || get().platesPending[pk]) return;
    const gen = ++plateGen;
    set((s) => ({
      platesPending: { ...s.platesPending, [pk]: { gen, printed } },
      plates: s.plates ? withPrinted(s.plates, index, printed) : s.plates,
    }));
    let failure: unknown;
    let failed = false;
    try {
      if (isTauri) await api.setPlatePrinted(key, index, printed);
      else mockSetPlatePrinted(key, index, printed);
    } catch (e) {
      failed = true;
      failure = e;
    }
    const s = get();
    // A newer write for this plate owns the entry now: this result is stale.
    if (s.platesPending[pk]?.gen !== gen) return;
    const { [pk]: _done, ...rest } = s.platesPending;
    // A write that landed is remembered (even if Detail has moved on) so an older
    // load still in flight can't undo it; see `writeSeq`.
    if (!failed) (confirmed[key] ??= {})[index] = { printed, seq: ++writeSeq };
    // The write is over either way. If Detail has moved to another file, the list on
    // screen isn't this one: nothing to revert or tell the user about.
    if (!failed || s.plates?.key !== key) {
      set({ platesPending: rest });
      return;
    }
    set({ platesPending: rest, plates: withPrinted(s.plates, index, !printed) });
    get().toast(String(failure));
  },

  setName: (name) => { save(NAME_KEY, name); set({ name }); },
  setQuickfindShortcut: (acc) => {
    save(SHORTCUT_KEY, acc);
    set({ quickfindShortcut: acc });
    if (isTauri) api.setQuickfindShortcut(acc).catch((e) => console.error("set shortcut", e));
  },
  completeOnboarding: (name) => {
    save(NAME_KEY, name);
    save(ONBOARDED_KEY, "1");
    set({ name, phase: "app", route: { name: "library" } });
  },
  skipOnboarding: () => {
    save(ONBOARDED_KEY, "1");
    set({ phase: "app", route: { name: "library" } });
  },
  replayOnboarding: () => set({ phase: "setup" }),
}));

/** Luminance-based ink color for text on the accent (ported from prototype). */
export function inkFor(hex: string): string {
  const h = hex.replace("#", "");
  const x = h.length === 3 ? h.replace(/./g, (c) => c + c) : h;
  const r = parseInt(x.slice(0, 2), 16), g = parseInt(x.slice(2, 4), 16), b = parseInt(x.slice(4, 6), 16);
  return (r * 299 + g * 587 + b * 114) / 1000 > 150 ? "#2c241c" : "#fff7f0";
}
