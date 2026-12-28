/* store.ts — global UI state + the active dataset (Zustand).
   The dataset lives here so it can be swapped from mock → Rust index at runtime. */

import { create } from "zustand";
import type { Route, Dataset, Library, Model, ModelFile, Plate, PrintStatus } from "../data/types";
import { MOCK_DATASET, mockPlates, mockSetPlatePrinted } from "../data/mock";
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
  refresh: () => Promise<void>;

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

export const useApp = create<AppState>((set, get) => ({
  // Show onboarding on genuine first run (no completion flag persisted yet).
  // VITE_FORCE_ONBOARDING=1 forces it on every boot (for testing the flow).
  phase: import.meta.env.VITE_FORCE_ONBOARDING === "1" || load(ONBOARDED_KEY) !== "1" ? "setup" : "app",
  route: { name: "library" },
  query: "",
  settled: { query: "", by: "client" },
  fav: MOCK_DATASET.MODELS.filter((m) => m.liked).map((m) => m.id),
  sidebarOpen: false,
  searchOpen: false,
  toastMsg: null,
  tweaks: loadTweaks(),
  name: load(NAME_KEY) || "",
  quickfindShortcut: load(SHORTCUT_KEY) || DEFAULT_SHORTCUT,
  updateVersion: null,

  data: MOCK_DATASET,
  libraries: [],
  loading: false,
  // Browser/mock data is ready instantly; under Tauri we wait for the first load.
  ready: !isTauri,
  details: {},
  thumbs: {},
  scan: null,
  plates: null,
  platesPending: {},

  setPhase: (phase) => set({ phase }),
  nav: (route) => set({ route, sidebarOpen: false }),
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
    toastTimer = setTimeout(() => set({ toastMsg: null }), 2200);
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
      // …and drive the live sidebar indicator (cleared when the scan finishes).
      scan: p.done ? null : { libId: p.libId, phase: p.phase, files: p.files, models: p.models },
    }));
    // Completion toast only when the scan actually changed something — keeps
    // no-op/background rescans silent (no more phantom "Indexed N" spam).
    if (p.done && !p.cancelled && p.changed > 0) {
      const lib = get().libraries.find((l) => l.id === p.libId);
      get().toast(`Indexed ${fmtNum(lib?.models ?? 0)} model${(lib?.models ?? 0) === 1 ? "" : "s"}`);
    }
  },
  refresh: async () => {
    if (!isTauri) return;
    set({ loading: true });
    try {
      const [raw, libraries] = await Promise.all([api.getDataset(), api.listLibraries()]);
      const { data, seeded } = await resolveAssets(raw, get().thumbs);
      // Drop cached hydrations — a rescan may have changed a model's files/parts.
      set({ data, libraries, thumbs: seeded, details: {}, fav: get().fav.filter((id) => data.MODELS.some((m) => m.id === id)) });
      reissue();
      // Kick a gentle, throttled background pass to render thumbnails for any
      // image-less models that still need one (off the main thread, ≤2 at a time).
      // Folder-image models are handled by the Rust scanner's downscale cache, so
      // browsing only ever reads LOCAL assets — never streams off a network share.
      import("../three/thumbs").then(({ sweepThumbs }) => sweepThumbs(data.MODELS)).catch(() => {});
    } catch (e) {
      console.error("refresh failed", e);
    } finally {
      // `ready` flips true even on failure so the boot splash never traps the user.
      set({ loading: false, ready: true });
    }
  },

  hydrateModel: async (id) => {
    // Mock/browser models are already full; only Tauri's slim grid needs hydration.
    if (!isTauri || useApp.getState().details[id]) return;
    try {
      const full = await api.getModel(id);
      if (!full) return;
      // Resolve the cached image paths to asset URLs (same as resolveAssets) so the
      // detail poster works; the file/folder paths stay raw (used via Tauri at click).
      const conv = await loadConvert();
      const ready: Model = {
        ...full,
        thumb: full.thumb ? conv(full.thumb) : undefined,
        preview: full.preview ? conv(full.preview) : undefined,
        // The dataset row is authoritative for status: an edit made while this
        // fetch was in flight must not be undone by the older snapshot.
        printStatus: get().data.MODELS.find((m) => m.id === id)?.printStatus ?? "",
      };
      set((s) => ({ details: { ...s.details, [id]: ready } }));
    } catch (e) {
      console.error("hydrateModel failed", id, e);
    }
  },

  // Apply a freshly-rebuilt dataset coming back from a mutating command (creator
  // rename, collection edits). Resolves asset URLs the same way refresh does.
  renameCreator: async (id, name) => {
    if (isTauri) {
      const raw = await api.renameCreator(id, name);
      const { data, seeded } = await resolveAssets(raw, get().thumbs);
      set({ data, thumbs: seeded });
      reissue(); // creator names are ranked
    } else {
      const d = get().data;
      set({ data: { ...d, CREATORS: d.CREATORS.map((c) => (c.id === id ? { ...c, name } : c)) } });
    }
  },
  createCollection: async (name) => {
    const nm = name.trim();
    if (!nm) return null;
    if (isTauri) {
      const [id, raw] = await api.createCollection(nm);
      const { data, seeded } = await resolveAssets(raw, get().thumbs);
      set({ data, thumbs: seeded });
      return id;
    }
    const d = get().data;
    const id = "uc" + Date.now().toString(36);
    const coll = { id, name: nm, blurb: "", cover: "cube" as Dataset["COLLECTIONS"][number]["cover"], tone: "var(--accent)", count: 0, members: [] as string[] };
    set({ data: { ...d, COLLECTIONS: [...d.COLLECTIONS, coll] } });
    return id;
  },
  addToCollection: async (collectionId, modelId) => {
    if (isTauri) {
      const raw = await api.addToCollection(collectionId, modelId);
      const { data, seeded } = await resolveAssets(raw, get().thumbs);
      set({ data, thumbs: seeded });
    } else {
      set({ data: mutateMembers(get().data, collectionId, (ms) => (ms.includes(modelId) ? ms : [...ms, modelId])) });
    }
  },
  removeFromCollection: async (collectionId, modelId) => {
    if (isTauri) {
      const raw = await api.removeFromCollection(collectionId, modelId);
      const { data, seeded } = await resolveAssets(raw, get().thumbs);
      set({ data, thumbs: seeded });
    } else {
      set({ data: mutateMembers(get().data, collectionId, (ms) => ms.filter((x) => x !== modelId)) });
    }
  },
  deleteCollection: async (id) => {
    if (isTauri) {
      const raw = await api.deleteCollection(id);
      const { data, seeded } = await resolveAssets(raw, get().thumbs);
      set({ data, thumbs: seeded });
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
    if (isTauri) {
      const write = async () => {
        try {
          const raw = await api.setPrintStatus(modelId, status);
          const { data, seeded } = await resolveAssets(raw, get().thumbs);
          set((s) => ({ data, thumbs: seeded, ...patchDetail(s) }));
        } catch (e) {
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
      set((s) => ({
        data: { ...s.data, MODELS: s.data.MODELS.map((m) => (m.id === modelId ? { ...m, printStatus: status } : m)) },
        ...patchDetail(s),
      }));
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
