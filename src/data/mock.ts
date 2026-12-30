/* mock.ts — typed port of the prototype's spool-data.js.
   Builds the same dataset (models → parts/extras, creators, collections, tags)
   used by Phase 1's UI. In Phase 2 this is swapped for the Rust-backed index. */

import type {
  Creator, Collection, Model, ModelFile, Part, SavedSearch,
  Dataset, FileType, GeometryKey, Plate, PlatesResult, SlicerStatus, ProgramChoice,
  SplitResult, RegroupResult, SplitLink, SplitFolderInfo, SplitMember,
} from "./types";

const CREATORS: Creator[] = [
  { id: "voxel",   name: "Studio Voxel",    handle: "@voxel",      models: 0, blurb: "Low-poly desk companions & abstract art objects.", tone: "#c2693d" },
  { id: "forge",   name: "ForgeWorks",      handle: "@forgeworks", models: 0, blurb: "Functional, support-free engineering parts.",      tone: "#5b8a72" },
  { id: "tinker",  name: "Tabletop Tinker", handle: "@tinker",     models: 0, blurb: "Miniatures, terrain & dice for game night.",        tone: "#9a6cc4" },
  { id: "hearth",  name: "Hearth & Home",   handle: "@hearth",     models: 0, blurb: "Cozy homeware, planters & organizers.",             tone: "#cf9248" },
  { id: "greeble", name: "Greeble Labs",    handle: "@greeble",    models: 0, blurb: "Articulated toys & fidget mechanisms.",            tone: "#4f86b3" },
];

const COLLECTIONS: Collection[] = [
  { id: "tabletop",   name: "Tabletop & Terrain", blurb: "Minis, dice and modular scenery.",   cover: "d20",   tone: "#9a6cc4" },
  { id: "desk",       name: "Desk Organizers",    blurb: "Trays, risers and cable wrangling.", cover: "box",   tone: "#cf9248" },
  { id: "articulated",name: "Articulated Toys",   blurb: "Print-in-place flexi friends.",      cover: "flexi", tone: "#4f86b3" },
  { id: "home",       name: "Home & Garden",      blurb: "Planters, vases and hooks.",         cover: "vase",  tone: "#5b8a72" },
  { id: "functional", name: "Functional Prints",  blurb: "Brackets, gears and jigs that work.",cover: "gear",  tone: "#c2693d" },
];

const f = (name: string, type: string, size: number): ModelFile => ({ name, type, size });

type RawModel = Omit<Model, "folder" | "parts" | "extras">;

const MODELS_RAW: RawModel[] = [
  { id: "m1", name: "Helix Vase (Spiralized)", creator: "hearth", collection: "home", geometry: "vase", color: "#d98a4a",
    tags: ["vase-mode", "support-free", "decorative", "PLA"],
    files: [f("helix_vase.3mf", "3mf", 4.2e6), f("helix_vase.stl", "stl", 8.1e6)],
    license: "CC-BY 4.0", source: "Printables", sourceUrl: "printables.com/model/helix-vase",
    volume: 142, filament: 48, printTime: "5h 12m", supports: false, layerHeight: 0.2, nozzle: 0.4,
    added: "2026-05-28", makes: 23, liked: true, printStatus: "queued",
    desc: "A single-wall spiralized vase with a gentle helical twist. Prints support-free in vase mode." },
  { id: "m2", name: "Parametric Cable Tray", creator: "hearth", collection: "desk", geometry: "box", color: "#cf9248",
    tags: ["functional", "support-free", "desk", "PETG"],
    files: [f("cable_tray.3mf", "3mf", 2.1e6), f("cable_tray.step", "step", 1.4e6)],
    license: "CC-BY-SA", source: "Local", sourceUrl: "",
    volume: 96, filament: 31, printTime: "3h 02m", supports: false, layerHeight: 0.24, nozzle: 0.4,
    added: "2026-05-27", makes: 11, liked: false, printStatus: "printed",
    desc: "Snap-mount tray that clips under a desk to hide cables. Editable STEP source included." },
  { id: "m3", name: "Articulated Koi Fish", creator: "greeble", collection: "articulated", geometry: "flexi", color: "#e0703a",
    tags: ["articulated", "print-in-place", "fidget", "support-free", "toy"],
    files: [f("koi_flexi.3mf", "3mf", 6.7e6), f("koi_flexi.stl", "stl", 12.3e6)],
    license: "CC-BY-NC", source: "MakerWorld", sourceUrl: "makerworld.com/koi",
    volume: 58, filament: 19, printTime: "2h 44m", supports: false, layerHeight: 0.2, nozzle: 0.4,
    added: "2026-05-26", makes: 87, liked: true,
    desc: "Print-in-place flexi koi with 14 articulated segments. No supports, no assembly." },
  { id: "m4", name: "Hex Dice Set (d20 + d6)", creator: "tinker", collection: "tabletop", geometry: "d20", color: "#9a6cc4",
    tags: ["miniature", "dice", "tabletop", "multi-part", "resin"],
    files: [f("d20.stl", "stl", 3.3e6), f("d6.stl", "stl", 1.1e6), f("dice.3mf", "3mf", 4.9e6)],
    license: "CC-BY 4.0", source: "Thingiverse", sourceUrl: "thingiverse.com/dice",
    volume: 22, filament: 7, printTime: "1h 18m", supports: true, layerHeight: 0.05, nozzle: 0.4,
    added: "2026-05-25", makes: 41, liked: false,
    desc: "Sharp-edged polyhedral dice with deep numerals. Tuned for resin; supports included." },
  { id: "m5", name: "Planetary Gear Fidget", creator: "greeble", collection: "functional", geometry: "gear", color: "#4f86b3",
    tags: ["functional", "fidget", "print-in-place", "multi-part", "PLA"],
    files: [f("planetary.3mf", "3mf", 5.1e6), f("planetary.stl", "stl", 9.0e6)],
    license: "GPL", source: "Local", sourceUrl: "",
    volume: 74, filament: 25, printTime: "3h 50m", supports: false, layerHeight: 0.16, nozzle: 0.4,
    added: "2026-05-24", makes: 64, liked: true,
    desc: "A satisfying planetary gear set that spins straight off the bed. Tight tolerances; calibrate first." },
  { id: "m6", name: "Low-Poly Fox", creator: "voxel", collection: "tabletop", geometry: "figurine", color: "#c2693d",
    tags: ["low-poly", "decorative", "miniature", "support-free"],
    files: [f("lowpoly_fox.stl", "stl", 2.8e6)],
    license: "CC-BY 4.0", source: "Printables", sourceUrl: "printables.com/fox",
    volume: 39, filament: 13, printTime: "2h 05m", supports: false, layerHeight: 0.2, nozzle: 0.4,
    added: "2026-05-23", makes: 33, liked: false,
    desc: "Faceted low-poly fox that prints flat-faced and support-free. Great in a single color." },
  { id: "m7", name: "Modular Wall Bracket", creator: "forge", collection: "functional", geometry: "bracket", color: "#5b8a72",
    tags: ["functional", "support-free", "hardware", "PETG"],
    files: [f("bracket.step", "step", 0.9e6), f("bracket.3mf", "3mf", 1.7e6)],
    license: "CC0", source: "Local", sourceUrl: "",
    volume: 51, filament: 17, printTime: "2h 20m", supports: false, layerHeight: 0.28, nozzle: 0.6,
    added: "2026-05-22", makes: 8, liked: false,
    desc: "Load-bearing L-bracket with a gusset. Parametric STEP lets you resize the mounting holes." },
  { id: "m8", name: "Twisted Pen Pot", creator: "hearth", collection: "desk", geometry: "vase", color: "#cf9248",
    tags: ["vase-mode", "desk", "decorative", "support-free"],
    files: [f("pen_pot.3mf", "3mf", 2.0e6)],
    license: "CC-BY 4.0", source: "MakerWorld", sourceUrl: "makerworld.com/penpot",
    volume: 88, filament: 29, printTime: "2h 58m", supports: false, layerHeight: 0.3, nozzle: 0.4,
    added: "2026-05-21", makes: 19, liked: true,
    desc: "Faceted twisting pen pot. Vase-mode friendly and quick to print." },
  { id: "m9", name: "Mecha Greeble Panel", creator: "voxel", collection: "tabletop", geometry: "torusknot", color: "#c2693d",
    tags: ["decorative", "kitbash", "multi-part", "PLA"],
    files: [f("greeble_panel.stl", "stl", 5.5e6), f("greeble_panel.3mf", "3mf", 7.2e6)],
    license: "CC-BY-NC", source: "Thingiverse", sourceUrl: "thingiverse.com/greeble",
    volume: 63, filament: 21, printTime: "3h 31m", supports: true, layerHeight: 0.12, nozzle: 0.4,
    added: "2026-05-20", makes: 14, liked: false,
    desc: "Sci-fi detail panel for kitbashing. Tile it across a surface for instant texture." },
  { id: "m10", name: "Succulent Planter Trio", creator: "hearth", collection: "home", geometry: "vase", color: "#5b8a72",
    tags: ["home", "garden", "decorative", "support-free", "multi-part"],
    files: [f("planter_s.3mf", "3mf", 1.6e6), f("planter_m.3mf", "3mf", 2.0e6), f("planter_l.3mf", "3mf", 2.4e6)],
    license: "CC-BY 4.0", source: "Printables", sourceUrl: "printables.com/planter",
    volume: 120, filament: 40, printTime: "4h 40m", supports: false, layerHeight: 0.2, nozzle: 0.4,
    added: "2026-05-19", makes: 52, liked: true,
    desc: "Three nesting faceted planters with drainage. Looks great as a windowsill set." },
  { id: "m11", name: "Print-in-Place Dragon", creator: "greeble", collection: "articulated", geometry: "flexi", color: "#9a6cc4",
    tags: ["articulated", "print-in-place", "toy", "support-free", "popular"],
    files: [f("flexi_dragon.3mf", "3mf", 8.9e6), f("flexi_dragon.stl", "stl", 15.1e6)],
    license: "CC-BY-NC", source: "MakerWorld", sourceUrl: "makerworld.com/dragon",
    volume: 71, filament: 24, printTime: "3h 18m", supports: false, layerHeight: 0.2, nozzle: 0.4,
    added: "2026-05-18", makes: 203, liked: true,
    desc: "The classic articulated dragon, retuned for cleaner joints. Prints in one piece." },
  { id: "m12", name: "Honeycomb Wall Shelf", creator: "forge", collection: "home", geometry: "box", color: "#cf9248",
    tags: ["home", "functional", "support-free", "PETG", "modular"],
    files: [f("hex_shelf.3mf", "3mf", 3.0e6), f("hex_shelf.step", "step", 1.2e6)],
    license: "CC-BY-SA", source: "Local", sourceUrl: "",
    volume: 110, filament: 37, printTime: "4h 10m", supports: false, layerHeight: 0.24, nozzle: 0.4,
    added: "2026-05-17", makes: 16, liked: false,
    desc: "Hexagonal modular shelf that tiles into a honeycomb. Keyhole mounts on the back." },
];

const slug = (s: string) => s.toLowerCase().replace(/[^a-z0-9]+/g, "_").replace(/^_|_$/g, "");

// The indexer sends a part's files in this order: STL, OBJ, 3MF, STEP, other, then size, then name.
const FORMAT_RANK: Record<string, number> = { stl: 0, obj: 1, "3mf": 2, step: 3, stp: 3 };
const byFormat = (a: ModelFile, b: ModelFile) =>
  (FORMAT_RANK[a.type] ?? 4) - (FORMAT_RANK[b.type] ?? 4) || a.size - b.size || (a.name < b.name ? -1 : a.name > b.name ? 1 : 0);

const MULTI: Record<string, { name: string; geometry: GeometryKey }[]> = {
  m4: [{ name: "d20", geometry: "d20" }, { name: "d6", geometry: "cube" }, { name: "d10", geometry: "cube" }, { name: "d4", geometry: "cube" }],
  m5: [{ name: "Sun gear", geometry: "gear" }, { name: "Planet gear ×3", geometry: "gear" }, { name: "Ring carrier", geometry: "torusknot" }],
  m9: [{ name: "Panel base", geometry: "torusknot" }, { name: "Greeble set A", geometry: "gear" }, { name: "Greeble set B", geometry: "bracket" }],
  m10: [{ name: "Planter — small", geometry: "vase" }, { name: "Planter — medium", geometry: "vase" }, { name: "Planter — large", geometry: "vase" }],
  m12: [{ name: "Hex cell", geometry: "box" }, { name: "Wall mount", geometry: "bracket" }],
};

function creatorById(id: string) {
  return CREATORS.find((c) => c.id === id)!;
}

const MODELS: Model[] = MODELS_RAW.map((raw) => {
  const folder = "/srv/3d-models/" + slug(creatorById(raw.creator).name) + "/" + slug(raw.name);
  const multi = MULTI[raw.id];
  let parts: Part[];
  let extras: ModelFile[];
  let files = raw.files;
  if (multi) {
    const baseType = raw.files[0] ? raw.files[0].type : "stl";
    parts = multi.map((p, i) => ({
      id: raw.id + "-p" + i,
      name: p.name,
      geometry: p.geometry,
      color: raw.color,
      files: [f(slug(p.name) + "." + baseType, baseType, 1.2e6 + i * 0.6e6)],
    }));
    extras = raw.files.filter((fl) => fl.type === "3mf" || fl.type === "step").slice(0, 1);
    files = [...parts.flatMap((p) => p.files), ...extras];
  } else {
    parts = [{ id: raw.id + "-p0", name: raw.name, geometry: raw.geometry, color: raw.color, files: [...raw.files].sort(byFormat) }];
    extras = [];
  }
  return { ...raw, folder, parts, extras, files };
});

CREATORS.forEach((c) => { c.models = MODELS.filter((m) => m.creator === c.id).length; });
COLLECTIONS.forEach((c) => { c.count = MODELS.filter((m) => m.collection === c.id).length; });

const ALL_TAGS = [...new Set(MODELS.flatMap((m) => m.tags))].sort();
const FILE_TYPES: FileType[] = ["3mf", "stl", "step", "obj", "gcode"];
const LICENSES = [...new Set(MODELS.map((m) => m.license))];

const SAVED_SEARCHES: SavedSearch[] = [
  { id: "s1", name: "Support-free & quick", q: "", tags: ["support-free"], note: "under 3h" },
  { id: "s2", name: "Print-in-place toys", q: "", tags: ["print-in-place"], note: "" },
  { id: "s3", name: "Editable STEP source", q: "step", tags: [], note: "" },
];

/* The split-folder stand-in: one folder of the mock library, holding the trio. */
const SPLIT_LIB = "l1";
const SPLIT_LIB_NAME = "Main library";
const TRIO_ID = "m10";
const TRIO_REL = "hearth_home/succulent_planter_trio";
const INDEX_CHANGED = "The index changed. Scan this library, then try again.";
const SCANNING = "Trove is scanning this library. Try again when it finishes, or stop the scan first.";
const DRIVE = "Trove can't read this folder right now. Check that the drive is connected and that Trove can read the folder, then try again.";

type Probe = { found: boolean; reason: string | null };
type MockState = {
  slicerApp: string;
  probe: Record<string, Probe>;
  programs: Record<string, ProgramChoice | null>;
  pickResults: Record<string, ProgramChoice | null | "cancel">;
  delay: number;
  fail: string | null;
  launchFail: boolean;
  noProject: boolean;
  noSliceable: boolean;
  calls: Record<string, number>;
  /** Split choices of the mock library, as folder paths below its root. */
  splits: string[];
  /** `?split=`: how the trio's choice stands. "empty" lists nothing from the
      folder; "dormant" has a folder above that holds it, so it has no effect. */
  splitShape: string | null;
  /** `?splitHidden=`: files the preview says a split would leave unlisted. */
  splitHidden: number;
  /** `?mockSplit=`: "drive" refuses, "stale" fails the read after an edit once,
      "slow" holds the edit and that read. */
  splitCase: string | null;
  /** An edit was made and no read has followed it. */
  unread: boolean;
  /** The trio's row as a split took it off the list, for regroup to put back. */
  takenOff: Model | null;
};
type ReadonlyDeep<T> = T extends object ? { readonly [K in keyof T]: ReadonlyDeep<T[K]> } : T;

let initialParams: URLSearchParams | undefined;
let handoffState: MockState | undefined;
let defer = (ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms));

function choices(value: string | null, saved: boolean): Record<string, ProgramChoice> {
  const result: Record<string, ProgramChoice> = {};
  for (const entry of (value ?? "").split(";")) {
    const fields = entry.split(":");
    if (fields.length < (saved ? 4 : 3)) continue;
    const role = fields.shift()!;
    const name = fields.shift()!;
    const found = !saved || fields.pop() !== "0";
    const path = fields.join(":");
    if (!role || !name || !path) continue;
    result[role] = { role, name, path, found, reason: found ? null : `${name} isn't where it was when you chose it. Choose it again in Settings → Libraries.` };
  }
  return result;
}

function seedFrom(params: URLSearchParams): MockState {
  const slicer = params.get("slicer");
  const missing = slicer === "missing";
  const unavailable = slicer === "unavailable";
  const orcaReason = missing
    ? "OrcaSlicer wasn't found in the usual install locations. Choose another slicer in Settings → Libraries."
    : unavailable ? "OrcaSlicer couldn't be checked right now." : null;
  const picked = choices(params.get("pickResult"), false);
  const pickResults: MockState["pickResults"] = { ...picked };
  if (params.get("pick") === "cancel") {
    for (const role of Object.keys(picked)) pickResults[role] = "cancel";
  }
  const delay = Number(params.get("mockDelay"));
  const split = params.get("split");
  const hidden = Number(params.get("splitHidden") ?? 2);
  return {
    slicerApp: missing || unavailable ? "orca" : slicer || "bambu",
    probe: { bambu: { found: true, reason: null }, orca: { found: !orcaReason, reason: orcaReason } },
    programs: choices(params.get("programs"), true), pickResults,
    delay: Number.isFinite(delay) && delay > 0 ? delay : 0,
    fail: params.get("mockFail"), launchFail: params.get("launch") === "fail",
    noProject: params.get("nomodelproject") === "1", noSliceable: params.get("nosliceable") === "1", calls: {},
    splits: !split ? [] : split === "nested" ? [TRIO_REL, `${TRIO_REL}/large`] : [TRIO_REL],
    splitShape: split, splitHidden: Number.isFinite(hidden) && hidden >= 0 ? hidden : 2,
    splitCase: params.get("mockSplit"), unread: false, takenOff: null,
  };
}

function state(): MockState {
  if (!handoffState) {
    initialParams = new URLSearchParams(import.meta.env.DEV && typeof window !== "undefined" ? window.location.search : "");
    handoffState = seedFrom(initialParams);
    exposeMock();
  }
  return handoffState;
}

function exposeMock(): void {
  if (import.meta.env.DEV && typeof window !== "undefined") {
    (window as Window & { __troveMock?: { state: typeof mockState } }).__troveMock = { state: mockState };
  }
}
/** A detached, read-only snapshot for development inspection. */
export function mockState(): ReadonlyDeep<MockState> {
  return JSON.parse(JSON.stringify(state())) as ReadonlyDeep<MockState>;
}
/** Test-only control over a seeded failure, including retry behavior. */
export function mockSetFailure(fail: string | null): void { state().fail = fail; }
function invoked(api: string): MockState {
  const s = state(); s.calls[api] = (s.calls[api] ?? 0) + 1; return s;
}

/** Test seam: inject a seed without requiring a DOM. */
export function mockSeedFrom(params: URLSearchParams): void {
  initialParams = new URLSearchParams(params);
  handoffState = seedFrom(initialParams);
  exposeMock();
}
export function mockReset(): void { handoffState = seedFrom(initialParams ?? new URLSearchParams()); }
export function mockSetDefer(fn?: (ms: number) => Promise<void>): void {
  defer = fn ?? ((ms) => new Promise<void>((resolve) => setTimeout(resolve, ms)));
}
async function waitFor(s: MockState, api: string): Promise<void> {
  if (s.delay) await defer(s.delay);
  if (s.fail === api) throw api === "splitFolder" || api === "regroupFolder" ? SCANNING : `Mock failure: ${api}`;
}
async function status(s: MockState): Promise<SlicerStatus> {
  const { SLICERS, slicerId } = await import("./dataset");
  const app = slicerId(s.slicerApp);
  const entry = SLICERS.find((item) => item.id === app)!;
  if (entry.programRole) {
    const choice = s.programs[entry.programRole];
    return choice
      ? { app, name: choice.name, found: choice.found, reason: choice.reason }
      : { app, name: "your slicer", found: false, reason: "No slicer program is chosen. Pick one in Settings → Libraries." };
  }
  return { app, name: entry.label, ...(s.probe[app] ?? { found: true, reason: null }) };
}
export async function mockSlicerStatus(): Promise<SlicerStatus> {
  const s = invoked("slicerStatus"); const result = status({ ...s, programs: { ...s.programs } });
  await waitFor(s, "slicerStatus"); return result;
}
export async function mockSetSlicer(id: string): Promise<SlicerStatus> {
  const s = invoked("setSlicer"); await waitFor(s, "setSlicer");
  const { SLICERS } = await import("./dataset");
  if (!SLICERS.some((entry) => entry.id === id)) throw "Unknown slicer";
  s.slicerApp = id; return status(s);
}
export async function mockProgramChoice(role: string): Promise<ProgramChoice | null> {
  const s = invoked("programChoice"); const result = s.programs[role] ?? null;
  await waitFor(s, "programChoice"); return result ? { ...result } : null;
}
export async function mockPickProgram(role: string): Promise<ProgramChoice | null> {
  const s = invoked("pickProgram"); await waitFor(s, "pickProgram");
  const choice = s.pickResults[role];
  if (!choice || choice === "cancel") return null;
  s.programs[role] = { ...choice }; s.pickResults[role] = null;
  return { ...choice };
}
export async function mockClearProgram(role: string): Promise<void> {
  const s = invoked("clearProgram"); await waitFor(s, "clearProgram"); s.programs[role] = null;
}
export async function mockOpen(name: string, app: string, api = "openInSlicer"): Promise<void> {
  const s = invoked(api); await waitFor(s, api);
  if (s.launchFail) throw `Couldn't open ${name} in ${app}.`;
}
/** R5 view-only overlay; the source fixture is never changed. */
export function mockFixtureModel(model: Model): Model {
  const s = state();
  if (model.id !== "m4" || (!s.noProject && !s.noSliceable)) return model;
  const keep = (file: ModelFile) => !(s.noProject && file.type.toLowerCase() === "3mf") &&
    !(s.noSliceable && ["stl", "step", "stp", "obj"].includes(file.type.toLowerCase()));
  return { ...model, files: model.files.filter(keep), extras: model.extras.filter(keep),
    parts: model.parts.map((part) => ({ ...part, files: part.files.filter(keep) })) };
}

export const MOCK_DATASET: Dataset = {
  CREATORS, COLLECTIONS, MODELS: MODELS.map(mockFixtureModel), ALL_TAGS, FILE_TYPES, LICENSES, SAVED_SEARCHES,
  stats: {
    models: MODELS.length,
    files: MODELS.reduce((n, m) => n + m.files.length, 0),
    creators: CREATORS.length,
    collections: COLLECTIONS.length,
    filament: MODELS.reduce((n, m) => n + (m.filament ?? 0), 0),
  },
};

/* ── Split folders (browser mode): the trio's three parts can be listed apart ── */

const folderName = (rel: string) => rel.slice(rel.lastIndexOf("/") + 1) || SPLIT_LIB_NAME;
const below = (rel: string, folder: string) => rel !== folder && (folder === "" || rel.startsWith(folder + "/"));
const trioLink = (): SplitLink => ({ lib: SPLIT_LIB, rel: TRIO_REL, name: folderName(TRIO_REL) });

/** One model per part of the trio; new ids, so no mark or collection carries over. */
function trioMembers(): Model[] {
  const trio = MODELS.find((m) => m.id === TRIO_ID)!;
  return trio.parts.map((part, i) => ({
    ...trio, id: `${TRIO_ID}-s${i}`, name: part.name, parts: [part], extras: [], files: part.files,
    volume: undefined, filament: undefined, printTime: undefined, makes: undefined,
    liked: false, printStatus: undefined, splitOf: trioLink(),
  }));
}

/** `data` with the mock's split choices applied. Returns a new dataset and edits
    neither `data` nor the fixtures; rows already in `data` keep their edits, and
    the trio's row is kept while a split has it off the list. */
export function mockSplitDataset(data: Dataset): Dataset {
  const s = state();
  const members = trioMembers();
  const trio = MODELS.find((m) => m.id === TRIO_ID)!;
  const mine = new Set([TRIO_ID, ...members.map((m) => m.id)]);
  const had = data.MODELS.filter((m) => mine.has(m.id));
  const now = (row: Model) => had.find((m) => m.id === row.id) ?? row;
  const split = s.splits.includes(TRIO_REL);
  const preview = { lib: SPLIT_LIB, models: members.length, hidden: s.splitHidden };
  const whole = had.find((m) => m.id === TRIO_ID) ?? s.takenOff ?? trio;
  const rows = !split
    ? [{ ...whole, splitPreview: preview }]
    : s.splitShape === "dormant" ? [{ ...whole, splitPreview: undefined }]
    : s.splitShape === "empty" ? [] : members.map(now);
  if (!rows.some((m) => m.id === TRIO_ID)) s.takenOff = whole;

  const others = data.MODELS.filter((m) => !mine.has(m.id));
  // Where the trio stood, or before the fixture that followed it.
  const first = data.MODELS.findIndex((m) => mine.has(m.id));
  const after = others.findIndex((m) => m.id === "m11");
  const at = first >= 0 ? first : after >= 0 ? after : others.length;
  const change = (of: (m: Model) => number) =>
    rows.reduce((n, m) => n + of(m), 0) - had.reduce((n, m) => n + of(m), 0);
  return {
    ...data,
    MODELS: [...others.slice(0, at), ...rows, ...others.slice(at)],
    CREATORS: data.CREATORS.map((c) => (c.id === trio.creator ? { ...c, models: c.models + change(() => 1) } : c)),
    COLLECTIONS: data.COLLECTIONS.map((c) =>
      c.id === trio.collection ? { ...c, count: (c.count ?? 0) + change(() => 1) } : c),
    stats: {
      ...data.stats,
      models: data.stats.models + change(() => 1),
      files: data.stats.files + change((m) => m.files.length),
      filament: data.stats.filament + change((m) => m.filament ?? 0),
    },
  };
}

/** A split or regroup command: the seeded delay, failure or refusal. */
async function editCommand(api: "splitFolder" | "regroupFolder"): Promise<MockState> {
  const s = invoked(api);
  if (s.splitCase === "slow") await defer(4000);
  await waitFor(s, api);
  if (s.splitCase === "drive") throw DRIVE;
  return s;
}

export async function mockSplitFolder(lib: string, modelId: string): Promise<SplitResult> {
  const s = await editCommand("splitFolder");
  if (lib !== SPLIT_LIB || modelId !== TRIO_ID || s.splits.includes(TRIO_REL)) throw INDEX_CHANGED;
  s.splits = [...s.splits, TRIO_REL];
  s.splitShape = null;
  s.unread = true;
  return { lib, rel: TRIO_REL, outcome: "done", models: trioMembers().length };
}

export async function mockRegroupFolder(lib: string, rel: string): Promise<RegroupResult> {
  const s = await editCommand("regroupFolder");
  if (lib !== SPLIT_LIB || !s.splits.includes(rel)) throw INDEX_CHANGED;
  // A choice without effect, or one inside the split, is only forgotten.
  const forgotten = rel !== TRIO_REL || s.splitShape === "dormant";
  s.splits = s.splits.filter((r) => r !== rel && !below(r, rel));
  s.unread = true;
  return forgotten
    ? { lib, rel, outcome: "forgotten", models: 0 }
    : { lib, rel, outcome: "done", models: 1, modelId: TRIO_ID };
}

/** The dataset read that follows a mock edit. */
export async function mockSplitRead(): Promise<void> {
  const s = state();
  if (!s.unread) return;
  s.unread = false;
  if (s.splitCase === "slow") await defer(2000);
  if (s.splitCase === "stale") {
    s.splitCase = null;
    throw "Mock failure: read after edit";
  }
}

export async function mockListSplitFolders(): Promise<SplitLink[]> {
  const s = invoked("listSplitFolders"); await waitFor(s, "listSplitFolders");
  return s.splits.map((rel) => ({ lib: SPLIT_LIB, rel, name: folderName(rel) }));
}

export async function mockGetSplitFolder(lib: string, rel: string): Promise<SplitFolderInfo> {
  const s = invoked("getSplitFolder"); await waitFor(s, "getSplitFolder");
  if (lib !== SPLIT_LIB || !s.splits.includes(rel)) {
    return { lib, rel, name: "", state: "gone", inner: 0, members: [] };
  }
  const dormant = rel === TRIO_REL && s.splitShape === "dormant";
  const members: SplitMember[] = rel !== TRIO_REL || dormant || s.splitShape === "empty"
    ? []
    : trioMembers().map((m) => ({ id: m.id, rel: m.files[0].name, kind: "file" }));
  const inner = s.splits.filter((r) => below(r, rel)).length;
  return { lib, rel, name: folderName(rel), state: dormant ? "dormant" : "active", inner, members };
}

/* ── Dev-only mock plates (browser mode; the Tauri build reads real projects) ── */

// A tiny inline preview so the mock shows both a preview and a placeholder row.
const plateThumb = (fill: string) =>
  "data:image/svg+xml;utf8," +
  encodeURIComponent(
    `<svg xmlns="http://www.w3.org/2000/svg" width="96" height="96"><rect width="96" height="96" fill="${fill}"/></svg>`
  );

const PLATES_3: Plate[] = [
  { index: 1, name: "Base", thumb: plateThumb("#d98a4a"), printed: false },
  { index: 2, name: "", printed: false },
  { index: 3, name: "Lid", printed: false },
];

/** Keyed by the mock 3MF file name (mock files carry no path). */
export const MOCK_PLATES: Record<string, PlatesResult> = {
  "helix_vase.3mf": { project: true, plates: PLATES_3, truncated: false, previewsSkipped: false },
  "cable_tray.3mf": {
    project: true,
    plates: [{ index: 1, name: "Tray", thumb: plateThumb("#cf9248"), printed: false }],
    truncated: false,
    previewsSkipped: false,
  },
  "pen_pot.3mf": { project: true, plates: [], truncated: false, previewsSkipped: false },
  "bracket.3mf": { project: false, plates: [], truncated: false, previewsSkipped: false },
};

const flakyStarts = new Map<string, number>();

// Browser-session ticks (`name#plate` → printed) so a toggled plate stays toggled when
// the project's plates are loaded again; the fixtures above are never edited.
const mockTicks = new Map<string, boolean>();
const mockTickKey = (name: string, plate: number) => `${name.toLowerCase()}#${plate}`;

/** Mock of `set_plate_printed` (browser mode only). */
export function mockSetPlatePrinted(name: string, plate: number, printed: boolean): void {
  mockTicks.set(mockTickKey(name, plate), printed);
}

/** Mock of `get_plates`. In dev builds `?plates=slow|fail|flaky|truncated` forces the
    slow, error, briefly failing and truncated states so they can be seen in the browser. */
export async function mockPlates(name: string): Promise<PlatesResult> {
  const hook =
    import.meta.env.DEV && typeof window !== "undefined"
      ? new URLSearchParams(window.location.search).get("plates")
      : null;
  if (hook === "slow") await new Promise((r) => setTimeout(r, 8000));
  if (hook === "fail") throw "Couldn't read this project's plates.";
  if (hook === "flaky") {
    // Fail both StrictMode mount calls so Retry can be exercised.
    const key = name.toLowerCase();
    const start = flakyStarts.get(key) ?? Date.now();
    flakyStarts.set(key, start);
    if (Date.now() - start < 1000) throw "Couldn't read this project's plates.";
  }
  const base: PlatesResult =
    hook === "truncated"
      ? { project: true, plates: PLATES_3, truncated: true, previewsSkipped: true }
      : MOCK_PLATES[name.toLowerCase()] ?? { project: false, plates: [], truncated: false, previewsSkipped: false };
  // Copies carrying the session's ticks, so the fixtures themselves are never edited.
  return {
    ...base,
    plates: base.plates.map((p) => ({ ...p, printed: mockTicks.get(mockTickKey(name, p.index)) ?? p.printed })),
  };
}
