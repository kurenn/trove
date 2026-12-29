/* Domain types for Trove. These mirror what the Rust indexer returns in
   later phases; in Phase 1 they're populated from mock fixtures. */

export type GeometryKey =
  | "vase" | "gear" | "d20" | "cube" | "torusknot"
  | "bracket" | "figurine" | "flexi" | "box";

export type FileType = "3mf" | "stl" | "step" | "obj" | "gcode";

export interface ModelFile {
  name: string;
  type: string; // FileType in practice, but real scans may surface others
  size: number; // bytes
  /** Absolute path on disk — populated by the Rust scanner (Phase 2+). */
  path?: string;
}

export interface Part {
  id: string;
  name: string;
  geometry: GeometryKey;
  color: string;
  files: ModelFile[];
}

export interface Creator {
  id: string;
  name: string;
  handle: string;
  models: number;
  blurb: string;
  tone: string;
}

export interface Collection {
  id: string;
  name: string;
  blurb: string;
  cover: GeometryKey;
  tone: string;
  count?: number;
  /** User-defined collections carry explicit model-id membership; folder-derived
      collections leave this undefined (matched by the model's `collection`). */
  members?: string[];
}

/** User-set print status; an empty string means none. */
export type PrintStatus = "" | "queued" | "printed";

export interface Model {
  id: string;
  name: string;
  creator: string; // creator id
  collection: string; // collection id
  geometry: GeometryKey;
  color: string;
  tags: string[];
  files: ModelFile[];
  license: string;
  source: string;
  sourceUrl: string;
  supports: boolean;
  added: string; // ISO date
  liked: boolean;
  desc: string;
  /** Absolute folder path on disk. */
  folder: string;
  parts: Part[];
  extras: ModelFile[];

  // Print-platform metadata the demo dataset carries but real files don't —
  // Trove never estimates print time / filament. Optional everywhere.
  volume?: number;
  filament?: number;
  printTime?: string;
  makes?: number;
  layerHeight?: number;
  nozzle?: number;

  // File-derived facts shown on cards for real (scanned) models.
  fileCount?: number;
  totalSize?: number;
  /** Real thumbnail (data URL or cached path) once rendered in Phase 3. */
  thumb?: string;
  /** A render/photo image from the model folder, used as the preview when present. */
  preview?: string;
  /** Persisted real mesh dims (mm); 0/undefined = unknown (use volume estimate). */
  dimW?: number;
  dimD?: number;
  dimH?: number;

  // Slim grid-payload fields (real/scanned models). The grid dataset omits the
  // heavy files/parts/extras/folder/desc; the detail view hydrates them on demand
  // (store.hydrateModel → get_model). These keep the card + type-faceting working
  // without the full files array.
  /** Distinct file extensions in the model (for client-side type facets). */
  fileTypes?: string[];
  /** Number of printable parts (card badge), without shipping the parts array. */
  partsCount?: number;
  /** True for real on-disk models — show the cached thumbnail, not a mock shape. */
  real?: boolean;
  /** Absent or empty means no user-set print status. */
  printStatus?: PrintStatus;

  // Set by `get_model` (and by the browser mock's rows) only; absent otherwise.
  /** This folder model can be split into more than one model. */
  splitPreview?: SplitPreview;
  /** The nearest split folder this model is in. */
  splitOf?: SplitLink;
}

/* ── Split folders (mirrors the backend's split/regroup commands) ── */

/** A folder in a library. `rel` is slash-joined; "" is the library root. */
export interface SplitKey {
  lib: string;
  rel: string;
}

export interface SplitLink extends SplitKey {
  /** The folder's name; the library's name at the root. */
  name: string;
}

export interface SplitPreview {
  lib: string;
  /** How many models a split would give (an estimate from the indexed files). */
  models: number;
  /** Files that would no longer be listed. */
  hidden: number;
}

export interface SplitResult extends SplitKey {
  outcome: "done";
  models: number;
}

export interface RegroupResult extends SplitKey {
  /** "forgotten": only the choice was removed; listed models did not change. */
  outcome: "done" | "forgotten";
  models: number;
  /** Present only when exactly one model is left. */
  modelId?: string;
}

/** What a split or regroup ends as. "stale" means it was committed but the list
    could not be read again; "refused" carries the string to show. */
export type EditOutcome<R> =
  | R
  | { outcome: "refused"; message: string }
  | { outcome: "stale"; result: R };

export interface SplitMember {
  id: string;
  /** Path below the split folder ("." for the folder itself). */
  rel: string;
  kind: "file" | "folder";
}

export interface SplitFolderInfo extends SplitLink {
  /** "dormant": a folder above is one model, so the split has no effect.
      "gone": there is no such choice. */
  state: "active" | "dormant" | "gone";
  /** Split choices inside this folder. */
  inner: number;
  members: SplitMember[];
}

export interface SlicerStatus {
  app: string;
  name: string;
  found: boolean;
  reason: string | null;
}

export interface ProgramChoice {
  role: string;
  name: string;
  path: string;
  found: boolean;
  reason: string | null;
}

/** One build plate of a slicer project (.3mf). */
export interface Plate {
  /** 1-based plate number, as the slicer shows it. */
  index: number;
  /** Plate name from the project; "" when it has none. */
  name: string;
  /** Cached preview image (raw cache path from Rust; asset URL once the store resolves it). */
  thumb?: string;
  printed: boolean;
}

/** What `get_plates` returns for one file (mirrored by `PlatesResult` in model.rs). */
export interface PlatesResult {
  /** True iff the file is a slicer project (it has plate metadata or plate previews). */
  project: boolean;
  plates: Plate[];
  /** More plates exist than were returned. */
  truncated: boolean;
  /** Some previews were left unread to keep the read quick. */
  previewsSkipped: boolean;
}

/* ── Quick Find launcher results (from the Rust quick_search command) ── */
export interface QuickFile {
  name: string;
  type: string;
  size: number;
  path: string;
  modelId: string;
  modelName: string;
  color: string;
  geometry: GeometryKey;
  thumb?: string;
  preview?: string;
}
export interface QuickFolder {
  id: string;
  name: string;
  color: string;
  geometry: GeometryKey;
  thumb?: string;
  preview?: string;
  folder: string;
  files: number;
  fileTypes: string[];
  tags: string[];
}
export interface QuickResults {
  files: QuickFile[];
  folders: QuickFolder[];
}

export interface SavedSearch {
  id: string;
  name: string;
  q: string;
  tags: string[];
  note: string;
}

export type LibStatus = "watching" | "idle" | "scanning" | "error";
export type LibSourceType = "local" | "smb" | "s3";

export interface Library {
  id: string;
  name: string;
  type: LibSourceType;
  path: string;
  models: number;
  files: number;
  status: LibStatus;
  last: string;
  /** internal: remembers the status to restore after a rescan. */
  _prev?: LibStatus;
  /** Indexed by an older scan version, so it needs one reindex to pick up the
      current naming/grouping/previews. Clears when the next full scan completes. */
  stale?: boolean;
}

export interface ScanOptions {
  organize: boolean;
  tags: boolean;
  thumbs: boolean;
  watch: boolean;
}

export interface DataStats {
  models: number;
  files: number;
  creators: number;
  collections: number;
  filament: number;
}

/** The shape every data source (mock today, Rust tomorrow) must provide. */
export interface Dataset {
  CREATORS: Creator[];
  COLLECTIONS: Collection[];
  MODELS: Model[];
  ALL_TAGS: string[];
  FILE_TYPES: FileType[];
  LICENSES: string[];
  SAVED_SEARCHES: SavedSearch[];
  stats: DataStats;
}

export interface Filters {
  tags: string[];
  types: string[];
  licenses: string[];
  supportFree: boolean;
  /** Selected print statuses use any-of semantics; empty means no filter. */
  status: PrintStatus[];
  sort: "newest" | "popular" | "name" | "quick";
}

export const DEFAULT_FILTERS: Filters = {
  tags: [],
  types: [],
  licenses: [],
  supportFree: false,
  status: [],
  sort: "newest",
};

/* ── Route model (single object, like the prototype) ── */
export type Route =
  | { name: "library" }
  | { name: "search"; tag?: string; saved?: SavedSearch }
  | { name: "favorites" }
  | { name: "collections" }
  | { name: "collection"; id: string }
  | { name: "creators" }
  | { name: "creator"; id: string }
  | { name: "model"; id: string }
  | ({ name: "split" } & SplitKey)
  | { name: "storage"; openAdd?: boolean }
  | { name: "settings" };

export type RouteName = Route["name"];
