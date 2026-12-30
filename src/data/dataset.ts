/* dataset.ts — pure helpers over the *active* dataset (held in the store).
   Components read the dataset reactively via useDataset(); helper functions read
   the current snapshot via the store, so they stay valid as data swaps. */

import { useApp } from "../lib/store";
import { fmtNum } from "../lib/format";
import type { Dataset, Model, ModelFile, Part, Plate, Filters, GeometryKey, Library, PrintStatus } from "./types";

/** Reactive hook — re-renders when the dataset changes (mock → Rust index). */
export const useDataset = (): Dataset => useApp((s) => s.data);

/** Non-reactive snapshot for use inside helpers / event handlers. */
const data = (): Dataset => useApp.getState().data;

export const creatorById = (id: string) => data().CREATORS.find((c) => c.id === id);
export const collectionById = (id: string) => data().COLLECTIONS.find((c) => c.id === id);
export const modelById = (id: string) => data().MODELS.find((m) => m.id === id);

/** Tags that say what FORMAT a model is in, not what it IS. Nearly every model
    carries one, so counting them as similarity made "similar" mean "also a 3MF". */
const FORMAT_TAGS = new Set(["3mf", "stl", "step", "stp", "obj", "gcode", "blend"]);
/** Words of a model name worth matching on: 4+ characters, not pure numbers. */
const nameWords = (name: string) =>
  new Set(name.toLowerCase().split(/[^\p{L}\p{N}]+/u).filter((w) => w.length >= 4 && !/^\d+$/.test(w)));

/** Up to four models that have something real in common with `model`: a word in
    the name (strongest), a descriptive tag, the same collection. Models with
    nothing in common are not padded in — an empty list is a truthful answer. */
export function similar(model: Model): Model[] {
  const words = nameWords(model.name);
  const tags = model.tags.filter((t) => !FORMAT_TAGS.has(t.toLowerCase()));
  return data().MODELS.filter((m) => m.id !== model.id)
    .map((m) => ({
      m,
      score:
        3 * [...nameWords(m.name)].filter((w) => words.has(w)).length +
        m.tags.filter((t) => tags.includes(t)).length +
        (m.collection && m.collection === model.collection ? 1 : 0),
    }))
    .filter((x) => x.score > 0)
    .sort((a, b) => b.score - a.score)
    .slice(0, 4)
    .map((x) => x.m);
}

// Slim grid models (from the real index) carry `real`/`partsCount`/`fileCount`
// instead of the full parts/files arrays; mock models carry the arrays. These
// resolve a card's facts from whichever is present.
export const isReal = (m: Model) => m.real ?? !!m.parts[0]?.files[0]?.path;
export const partCount = (m: Model) => m.partsCount ?? m.parts.length;
export const fileCount = (m: Model) => m.fileCount ?? m.files.length;

/** Settable statuses, in display order; no filter option for unset. */
export const PRINT_STATUS_LABELS: Record<Exclude<PrintStatus, "">, string> = {
  queued: "To print",
  printed: "Printed",
};
export const PRINT_STATUSES: { id: Exclude<PrintStatus, "">; label: string }[] = [
  { id: "queued", label: PRINT_STATUS_LABELS.queued },
  { id: "printed", label: PRINT_STATUS_LABELS.printed },
];
export const printStatusOf = (m: Model): PrintStatus => m.printStatus ?? "";
export const printStatusLabel = (s: PrintStatus) =>
  s === "queued" || s === "printed" ? PRINT_STATUS_LABELS[s] : "";

export const SLICERS: { id: string; label: string; programRole?: string }[] = [
  { id: "bambu", label: "Bambu Studio" },
  { id: "orca", label: "OrcaSlicer" },
  { id: "custom", label: "Other program…", programRole: "slicer" },
];
export const slicerId = (v: string) => SLICERS.some((s) => s.id === v) ? v : "bambu";
export const isGcodeProject = (name: string) => /\.gcode\.3mf$/i.test(name);

const isHandoffProject = (f: ModelFile) => f.type.toLowerCase() === "3mf" && !isGcodeProject(f.name);
const available = (f: ModelFile, requirePath: boolean) => !requirePath || !!f.path;

function preferredFile(files: ModelFile[], types: string[], requirePath: boolean): ModelFile | null {
  for (const type of types) {
    const found = files.find((f) => {
      if (!available(f, requirePath)) return false;
      if (type === "3mf") return isHandoffProject(f);
      const fileType = f.type.toLowerCase();
      if (type === "step" && fileType === "stp") return true;
      return fileType === type;
    });
    if (found) return found;
  }
  return null;
}

/** Prefer the model's first project by name over any selected-part mesh. */
export function slicerFile(m: Model, partFiles: ModelFile[], requirePath: boolean): ModelFile | null {
  const projects = m.files.filter((f) => available(f, requirePath) && isHandoffProject(f));
  projects.sort((a, b) => a.name < b.name ? -1 : a.name > b.name ? 1 : 0);
  const types = ["stl", "step", "obj"];
  return projects[0] ?? preferredFile(partFiles, types, requirePath) ?? preferredFile(m.files, types, requirePath);
}

/** CAD prefers the selected part, then the model, with STEP ahead of projects. */
export function cadFile(m: Model, partFiles: ModelFile[], requirePath: boolean): ModelFile | null {
  const types = ["step", "3mf", "stl", "obj"];
  return preferredFile(partFiles, types, requirePath) ?? preferredFile(m.files, types, requirePath);
}

/** The project belonging to the selected part, or the first one in the model. */
export function plateProject(m: Model, selectedFiles: ModelFile[] = []): ModelFile | undefined {
  const isProject = (f: ModelFile) => f.type.toLowerCase() === "3mf";
  return selectedFiles.find(isProject) ?? m.files.find(isProject);
}
/** What identifies a file on the page: its path, or its name when it has none. */
export const fileKey = (f: ModelFile) => f.path || f.name;

export type Dims = { w: number; d: number; h: number };

/** The key the page opens on: the first file of the first STL-headed part, else
    of the first part. A part without files goes by its id. */
export function defaultKey(parts: Part[]): string | null {
  const part = parts.find((p) => p.files[0]?.type.toLowerCase() === "stl") ?? parts[0];
  if (!part) return null;
  const file = part.files[0];
  return file ? fileKey(file) : part.id;
}

/** The part and file a key stands for. A null or unknown key stands for the
    default; the returned key is the one actually resolved. */
export function resolve(parts: Part[], key: string | null): { partIndex: number; file: ModelFile | undefined; key: string | null } {
  const find = (wanted: string | null) => {
    if (wanted === null) return null;
    for (const [partIndex, part] of parts.entries()) {
      if (!part.files.length) {
        if (part.id === wanted) return { partIndex, file: undefined, key: wanted };
        continue;
      }
      const file = part.files.find((f) => fileKey(f) === wanted);
      if (file) return { partIndex, file, key: wanted };
    }
    return null;
  };
  return find(key) ?? find(defaultKey(parts)) ?? { partIndex: 0, file: undefined, key: null };
}

/** The key after a row is clicked: the current row keeps its file. */
export function pickRow(parts: Part[], currentKey: string | null, row: number): string | null {
  return resolve(parts, currentKey).partIndex === row ? currentKey : defaultKey([parts[row]]);
}

/** Whether the page shows another model, or newly hydrated parts. */
export function needsReset(previous: [string, Part[] | undefined], id: string, hydratedParts: Part[] | undefined): boolean {
  return previous[0] !== id || previous[1] !== hydratedParts;
}

/** A live measurement belongs to one file, so it goes when the file changes. */
export function dimsAfterPick(currentKey: string | null, nextKey: string | null, measured: Dims | null): Dims | null {
  return currentKey === nextKey ? measured : null;
}

/** Resolve the viewer and handoff targets from the chosen file, with the existing program and project fallbacks. */
export function targets(m: Model, part: Part, chosen: ModelFile | undefined, requirePath: boolean): {
  view: ModelFile | undefined;
  reveal: string | undefined;
  slicer: ModelFile | null;
  cad: ModelFile | null;
  plates: ModelFile | undefined;
} {
  const selection = chosen ? [chosen] : [];
  return {
    view: chosen,
    reveal: chosen?.path,
    slicer: slicerFile(m, selection, requirePath),
    cad: cadFile(m, selection, requirePath),
    plates: plateProject(m, chosen ? [chosen, ...part.files] : part.files),
  };
}

export const plateLabel = (p: Plate) => p.name || `Plate ${p.index}`;
export const plateAriaLabel = (p: Plate) => p.name ? `${p.name}, plate ${p.index}` : `Plate ${p.index}`;
export const platesSummary = (plates: Plate[]): string | null =>
  plates.length ? `${fmtNum(plates.filter((p) => p.printed).length)} of ${fmtNum(plates.length)} printed` : null;

/** Counts of set statuses for the print-status facet. */
export function countPrintStatuses(models: Model[]): Record<Exclude<PrintStatus, "">, number> {
  const counts = { queued: 0, printed: 0 };
  for (const m of models) {
    const status = printStatusOf(m);
    if (status === "queued" || status === "printed") counts[status]++;
  }
  return counts;
}

export function fmtSize(bytes: number): string {
  if (bytes >= 1e6) return (bytes / 1e6).toFixed(1).replace(/^\d+/, (i) => fmtNum(+i)) + " MB";
  if (bytes >= 1e3) return fmtNum(Math.round(bytes / 1e3)) + " KB";
  return fmtNum(bytes) + " B";
}

/** "1 model" / "3 models" — correct pluralization for counts. */
export const nModels = (n: number) => `${fmtNum(n)} model${n === 1 ? "" : "s"}`;

export function fmtDate(iso: string): string {
  const d = new Date(iso);
  if (isNaN(+d)) return iso;
  return d.toLocaleDateString("en-US", { month: "short", day: "numeric", year: "numeric" });
}

// `m.folder` is the model's ABSOLUTE path on disk (Rust sets it from the walked
// directory). Searching that raw means every model also matches every word in
// its library's mount path (e.g. a library at "~/Dropbox/3D Prints" makes
// "dropbox"/"prints" match everything). Strip the owning library's root — found
// by the longest registered library `path` that prefixes the folder — so only
// the model's OWN path under that root is searchable. No match (mock data, or a
// folder that isn't under any known library) falls back to the raw folder,
// same as before stripping existed.
function stripLibraryRoot(folder: string, libraries: { path: string }[]): string {
  let best = "";
  for (const l of libraries) {
    const root = l.path.replace(/[\\/]+$/, ""); // tolerate a trailing separator
    if (!root) continue;
    if ((folder === root || folder.startsWith(root + "/") || folder.startsWith(root + "\\")) && root.length > best.length) {
      best = root;
    }
  }
  return best ? folder.slice(best.length) : folder;
}

/** `searchIds`, when non-null, is the backend's ranked model-id result for
    `query` (see `settled` in store.ts / Rust `search_model_ids`) — the only way
    real (slim) data can be found by FILENAME, since the slim grid payload never
    ships filenames to the client (see build_dataset in index.rs). When set, it
    REPLACES the client-side substring haystack below rather than adding to it:
    the backend index already covers everything the substring path does (name,
    tags, folder path) plus filenames, so there's no coverage gap from switching
    entirely rather than intersecting the two. Null (browser/mock, a failed search for new
    text, or a query under three characters — see search_model_ids_ranked's doc comment) keeps
    today's exact substring behavior. */
export function applyFilters(models: Model[], query: string, f: Filters, searchIds?: string[] | null): Model[] {
  const q = (query || "").trim().toLowerCase();
  const libraries = useApp.getState().libraries;
  const rank = q && searchIds ? new Map(searchIds.map((id, i) => [id, i])) : null;
  let out = models.filter((m) => {
    if (q) {
      if (rank) {
        if (!rank.has(m.id)) return false;
      } else {
        const cname = creatorById(m.creator)?.name ?? "";
        const coll = collectionById(m.collection)?.name ?? "";
        // Include the folder path so a model is findable by a descriptive ancestor
        // folder (e.g. "Batman Helmet") when its name/files are generic. Path
        // separators (/ and Windows \) and _/- become spaces so "batman helmet"
        // matches "Batman_Helmet".
        const folder = m.folder ? stripLibraryRoot(m.folder, libraries).replace(/[\\/_-]+/g, " ") : "";
        // File names: only present when the full `files` array is populated — mock
        // data, or a hydrated detail-view model. The real app's grid dataset is slim
        // (files: [] — see Model["fileTypes"] in types.ts) and doesn't carry names,
        // only extensions; real data instead gets filename coverage via `searchIds`
        // above.
        const names = (m.files ?? []).map((fl) => fl.name).join(" ");
        const hay = (m.name + " " + m.tags.join(" ") + " " + cname + " " + coll + " " + folder + " " + names).toLowerCase();
        // Every query word must appear, in any order — "helmet batman" finds "Batman Helmet".
        if (!q.split(/\s+/).every((w) => hay.includes(w))) return false;
      }
    }
    if (f.tags.length && !f.tags.every((t) => m.tags.includes(t))) return false;
    // Slim grid models carry `fileTypes` (no full `files` array); mock carries files.
    const types = m.fileTypes ?? m.files.map((fl) => fl.type);
    if (f.types.length && !f.types.some((t) => types.includes(t))) return false;
    if (f.licenses.length && !f.licenses.includes(m.license)) return false;
    if (f.supportFree && m.supports) return false;
    if (f.status.length && !f.status.includes(printStatusOf(m))) return false;
    return true;
  });
  const sorters: Record<Filters["sort"], (a: Model, b: Model) => number> = {
    newest: (a, b) => +new Date(b.added) - +new Date(a.added),
    popular: (a, b) => (b.makes ?? 0) - (a.makes ?? 0),
    name: (a, b) => a.name.localeCompare(b.name),
    quick: (a, b) => (a.filament ?? 0) - (b.filament ?? 0),
  };
  // "newest" is the default/unset sort — while actively searching, the backend's
  // relevance rank is a more useful "no explicit preference" ordering for search
  // RESULTS than upload date (it's what makes the top hit in SearchModal's capped
  // list the best match, not just the most recently added one). An explicit sort
  // choice (name/popular/quick) still wins over relevance either way.
  out = rank && f.sort === "newest"
    ? [...out].sort((a, b) => rank.get(a.id)! - rank.get(b.id)!)
    : [...out].sort(sorters[f.sort] || sorters.newest);
  return out;
}

const DIM_ASPECT: Record<string, [number, number, number]> = {
  vase: [0.82, 0.82, 1.7], box: [1.55, 1.0, 0.62], flexi: [2.3, 0.5, 0.62],
  d20: [1, 1, 1], gear: [1.45, 1.45, 0.5], bracket: [1.15, 1.15, 0.7],
  figurine: [0.95, 0.95, 1.35], torusknot: [1.1, 1.1, 0.65],
};

export function modelDims(m: { volume?: number; geometry: GeometryKey; dimW?: number; dimD?: number; dimH?: number }) {
  // Prefer real persisted mesh dims; fall back to the volume estimate (mock).
  if (m.dimW || m.dimD || m.dimH) return { w: m.dimW ?? 0, d: m.dimD ?? 0, h: m.dimH ?? 0 };
  if (!m.volume) return { w: 0, d: 0, h: 0 };
  const base = Math.cbrt(m.volume) * 10; // mm
  const asp = DIM_ASPECT[m.geometry] || [1, 1, 1];
  const r = (x: number) => Math.round(base * x);
  return { w: r(asp[0]), d: r(asp[1]), h: r(asp[2]) };
}

/** Libraries whose index predates the current scan version and aren't already
    being rescanned — what the one-time reindex notice asks the user to refresh. */
export function librariesNeedingReindex(libraries: Library[]): Library[] {
  return libraries.filter((l) => l.stale && l.status !== "scanning");
}
