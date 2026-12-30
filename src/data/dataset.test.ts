import { describe, it, expect, beforeEach, vi } from "vitest";
import { SLICERS, slicerFile, cadFile, slicerId, isGcodeProject, similar, applyFilters, isReal, partCount, fileCount, librariesNeedingReindex, printStatusOf, printStatusLabel, PRINT_STATUS_LABELS, PRINT_STATUSES, countPrintStatuses, plateProject, plateLabel, plateAriaLabel, platesSummary, fmtSize, nModels, defaultKey, resolve, pickRow, needsReset, dimsAfterPick, targets } from "./dataset";
import { fmtNum } from "../lib/format";
import { useApp } from "../lib/store";
import { MOCK_DATASET, mockSeedFrom, mockFixtureModel, mockGetSplitFolder } from "./mock";
import { DEFAULT_FILTERS, type Filters, type Model, type ModelFile, type Part, type GeometryKey, type Library } from "./types";

function library(over: Partial<Library> = {}): Library {
  return { id: "l1", name: "Lib", type: "local", path: "/tmp/x", models: 0, files: 0, status: "watching", last: "", ...over };
}

function model(over: Partial<Model> = {}): Model {
  return {
    id: "m", name: "Thing", creator: "voxel", collection: "", geometry: "vase" as GeometryKey,
    color: "#fff", tags: [], files: [], license: "MIT", source: "Local", sourceUrl: "",
    supports: false, added: "2026-01-01", liked: false, desc: "", folder: "",
    parts: [], extras: [], fileCount: 1, totalSize: 100,
    ...over,
  };
}
const filters = (over: Partial<Filters> = {}): Filters => ({ ...DEFAULT_FILTERS, ...over });

// applyFilters resolves the creator/collection *names* for search via the store; seed them.
// `libraries` resets to [] each test — the library-root-stripping tests below opt in.
beforeEach(() => {
  useApp.setState({
    data: {
      ...useApp.getState().data,
      CREATORS: [{ id: "voxel", name: "Studio Voxel", handle: "@voxel", models: 0, blurb: "", tone: "#000" }],
      COLLECTIONS: [{ id: "helmets", name: "Helmets", blurb: "", cover: "cube", tone: "#000", count: 0 }],
    },
    libraries: [],
  });
});

describe("applyFilters — search", () => {
  const models = [
    model({ id: "a", name: "Helix Vase", tags: ["decorative"] }),
    model({ id: "b", name: "Cable Tray", tags: ["functional", "desk"] }),
  ];

  it("returns everything for an empty query", () => {
    expect(applyFilters(models, "", filters()).map((m) => m.id).sort()).toEqual(["a", "b"]);
  });
  it("matches on name, case-insensitively", () => {
    expect(applyFilters(models, "helix", filters()).map((m) => m.id)).toEqual(["a"]);
  });
  it("matches on a tag", () => {
    expect(applyFilters(models, "desk", filters()).map((m) => m.id)).toEqual(["b"]);
  });
  it("matches query words in any order", () => {
    const m = [model({ id: "a", name: "Batman Helmet" })];
    expect(applyFilters(m, "helmet batman", filters()).map((x) => x.id)).toEqual(["a"]);
  });
  it("requires every query word to be present", () => {
    const m = [model({ id: "a", name: "Batman Helmet" })];
    expect(applyFilters(m, "batman spaceship", filters())).toEqual([]);
  });
  it("matches on the creator's display name", () => {
    expect(applyFilters(models, "studio voxel", filters()).map((m) => m.id).sort()).toEqual(["a", "b"]);
  });

  it("matches a file name (mock/full-`files` datasets)", () => {
    const m = [model({ id: "a", name: "Generic Prop", files: [{ name: "visor.stl", type: "stl", size: 1 }] })];
    expect(applyFilters(m, "visor", filters()).map((x) => x.id)).toEqual(["a"]);
  });

  it("matches file-name words in any order alongside the name", () => {
    const m = [model({ id: "a", name: "Prop", files: [{ name: "battle_visor.blend", type: "blend", size: 1 }] })];
    expect(applyFilters(m, "visor prop", filters()).map((x) => x.id)).toEqual(["a"]);
  });

  it("a slim model with no `files` array does not crash and finds nothing by filename", () => {
    const m = [model({ id: "a", name: "Generic Prop", files: undefined as unknown as [] })];
    expect(() => applyFilters(m, "visor", filters())).not.toThrow();
    expect(applyFilters(m, "visor", filters())).toEqual([]);
  });
});

describe("applyFilters — finds models by descriptive folder name", () => {
  it("matches an ancestor folder when the model name + files are generic", () => {
    const models = [
      model({ id: "a", name: "Stls", folder: "/lib/Marvel/Batman Helmet/STLs" }),
      model({ id: "b", name: "Parts", folder: "/lib/Marvel/Iron Man/parts" }),
    ];
    expect(applyFilters(models, "batman helmet", filters()).map((m) => m.id)).toEqual(["a"]);
  });

  it("treats _ and - in folder names as spaces", () => {
    const models = [model({ id: "a", name: "v2", folder: "/lib/props/Red_Hood-Helmet/v2" })];
    expect(applyFilters(models, "red hood helmet", filters()).map((m) => m.id)).toEqual(["a"]);
  });

  it("matches a Windows (backslash) folder path the same way", () => {
    const models = [model({ id: "a", name: "v2", folder: "C:\\lib\\props\\Red_Hood-Helmet\\v2" })];
    expect(applyFilters(models, "red hood helmet", filters()).map((m) => m.id)).toEqual(["a"]);
  });

  it("matches by collection name", () => {
    const models = [
      model({ id: "a", name: "generic", collection: "helmets" }),
      model({ id: "b", name: "other", collection: "" }),
    ];
    expect(applyFilters(models, "helmets", filters()).map((m) => m.id)).toEqual(["a"]);
  });
});

describe("applyFilters — strips the library root from the folder haystack", () => {
  it("a word that appears only in the library's mount path no longer matches", () => {
    useApp.setState({ libraries: [library({ path: "/tmp/x/scratchpad/trove-lib" })] });
    const models = [model({ id: "a", name: "Widget", folder: "/tmp/x/scratchpad/trove-lib/Marvel/Widget" })];
    // "scratchpad" and "trove" only occur in the library root, not the model's own path.
    expect(applyFilters(models, "scratchpad", filters())).toEqual([]);
    expect(applyFilters(models, "trove", filters())).toEqual([]);
  });

  it("still finds a model by a descriptive ancestor folder once the root is stripped", () => {
    useApp.setState({ libraries: [library({ path: "/tmp/x/scratchpad/trove-lib" })] });
    const models = [
      model({ id: "a", name: "Stls", folder: "/tmp/x/scratchpad/trove-lib/Marvel/Batman Helmet/STLs" }),
      model({ id: "b", name: "Parts", folder: "/tmp/x/scratchpad/trove-lib/Marvel/Iron Man/parts" }),
    ];
    expect(applyFilters(models, "batman helmet", filters()).map((m) => m.id)).toEqual(["a"]);
  });

  it("falls back to the raw folder (no crash) when the model's library is unknown", () => {
    useApp.setState({ libraries: [library({ id: "other", path: "/tmp/x/some-other-lib" })] });
    const models = [model({ id: "a", name: "Stls", folder: "/lib/Marvel/Batman Helmet/STLs" })];
    expect(() => applyFilters(models, "batman helmet", filters())).not.toThrow();
    expect(applyFilters(models, "batman helmet", filters()).map((m) => m.id)).toEqual(["a"]);
  });
});

describe("applyFilters — backend search (searchIds)", () => {
  const models = [
    model({ id: "a", name: "Batman Helmet", added: "2026-01-01" }),
    model({ id: "b", name: "Generic Prop", added: "2026-06-01" }), // matched only via searchIds (e.g. a filename hit)
    model({ id: "c", name: "Iron Man Helmet", added: "2026-03-01" }),
  ];

  it("restricts to the given ids instead of the substring haystack", () => {
    // "b" has no textual match at all — only reachable through searchIds, as a
    // real (slim) model found by a filename the client can't see.
    expect(applyFilters(models, "prop", filters(), ["b"]).map((m) => m.id)).toEqual(["b"]);
  });

  it("still applies the other facet filters (tags/types/license/supportFree) on top of searchIds", () => {
    const withTag = [
      model({ id: "a", name: "Batman Helmet", tags: ["cosplay"] }),
      model({ id: "b", name: "Batman Visor", tags: ["functional"] }),
    ];
    expect(applyFilters(withTag, "batman", filters({ tags: ["cosplay"] }), ["a", "b"]).map((m) => m.id)).toEqual(["a"]);
  });

  it("null keeps today's exact substring behavior (no regression for mock/browser)", () => {
    const m = [model({ id: "a", name: "Batman Helmet" })];
    expect(applyFilters(m, "batman", filters(), null)).toEqual(applyFilters(m, "batman", filters()));
    expect(applyFilters(m, "batman", filters(), null).map((x) => x.id)).toEqual(["a"]);
  });

  it("omitting the argument entirely also keeps substring behavior", () => {
    const m = [model({ id: "a", name: "Batman Helmet" })];
    expect(applyFilters(m, "batman", filters()).map((x) => x.id)).toEqual(["a"]);
  });

  it("with the default sort, orders by searchIds' relevance rank rather than newest-first", () => {
    // "c" (added last) ranks WORSE than "a" here — relevance rank must win over
    // the newest-first default so the backend's best match shows first.
    expect(applyFilters(models, "helmet", filters(), ["a", "c"]).map((m) => m.id)).toEqual(["a", "c"]);
  });

  it("an explicit sort choice still overrides relevance order", () => {
    expect(applyFilters(models, "helmet", filters({ sort: "name" }), ["c", "a"]).map((m) => m.id)).toEqual(["a", "c"]);
  });

  it("an empty query ignores searchIds and returns everything", () => {
    expect(applyFilters(models, "", filters(), ["a"]).map((m) => m.id).sort()).toEqual(["a", "b", "c"]);
  });
});

describe("applyFilters — facets", () => {
  it("requires ALL selected tags (AND semantics)", () => {
    const models = [
      model({ id: "a", tags: ["functional", "desk"] }),
      model({ id: "b", tags: ["functional"] }),
    ];
    expect(applyFilters(models, "", filters({ tags: ["functional", "desk"] })).map((m) => m.id)).toEqual(["a"]);
  });

  it("filters by file type using slim `fileTypes`", () => {
    const models = [
      model({ id: "a", fileTypes: ["stl", "3mf"] }),
      model({ id: "b", fileTypes: ["step"] }),
    ];
    expect(applyFilters(models, "", filters({ types: ["stl"] })).map((m) => m.id)).toEqual(["a"]);
  });

  it("falls back to the full `files` array (mock models) for the type facet", () => {
    const models = [
      model({ id: "a", fileTypes: undefined, files: [{ name: "x.stl", type: "stl", size: 1 }] }),
      model({ id: "b", fileTypes: undefined, files: [{ name: "y.step", type: "step", size: 1 }] }),
    ];
    expect(applyFilters(models, "", filters({ types: ["stl"] })).map((m) => m.id)).toEqual(["a"]);
  });

  it("filters by license", () => {
    const models = [model({ id: "a", license: "MIT" }), model({ id: "b", license: "CC-BY 4.0" })];
    expect(applyFilters(models, "", filters({ licenses: ["MIT"] })).map((m) => m.id)).toEqual(["a"]);
  });

  it("supportFree excludes models that need supports", () => {
    const models = [model({ id: "a", supports: false }), model({ id: "b", supports: true })];
    expect(applyFilters(models, "", filters({ supportFree: true })).map((m) => m.id)).toEqual(["a"]);
  });
});

describe("applyFilters — print status", () => {
  const models = [
    model({ id: "none" }),
    model({ id: "empty", printStatus: "" }),
    model({ id: "todo", printStatus: "queued" }),
    model({ id: "done", printStatus: "printed" }),
  ];
  const ids = (f: Filters) => applyFilters(models, "", f).map((m) => m.id).sort();

  it("passes all models with an empty filter and exposes status labels and counts", () => {
    expect(ids(filters())).toEqual(["done", "empty", "none", "todo"]);
    expect(PRINT_STATUS_LABELS).toEqual({ queued: "To print", printed: "Printed" });
    expect(PRINT_STATUSES).toEqual([
      { id: "queued", label: "To print" },
      { id: "printed", label: "Printed" },
    ]);
    expect(printStatusLabel("")).toBe("");
    expect(printStatusLabel("queued")).toBe("To print");
    expect(printStatusLabel("printed")).toBe("Printed");
    expect(countPrintStatuses(models)).toEqual({ queued: 1, printed: 1 });
  });
  it("exposes queued and printed mock fixtures", () => {
    expect(MOCK_DATASET.MODELS.find((m) => m.id === "m1")?.printStatus).toBe("queued");
    expect(MOCK_DATASET.MODELS.some((m) => m.printStatus === "printed")).toBe(true);
  });
  it("returns an empty label for unknown runtime statuses", () => {
    expect(printStatusLabel("bogus" as Model["printStatus"] & string)).toBe("");
    expect(printStatusLabel("toString" as Model["printStatus"] & string)).toBe("");
  });
  it("ignores unknown runtime statuses when counting", () => {
    const unknown = "bogus" as Model["printStatus"] & string;
    expect(countPrintStatuses([...models, model({ printStatus: unknown })])).toEqual({ queued: 1, printed: 1 });
  });
  it("keeps only models with the selected status", () => {
    expect(ids(filters({ status: ["queued"] }))).toEqual(["todo"]);
    expect(ids(filters({ status: ["printed"] }))).toEqual(["done"]);
  });
  it("treats several selected statuses as any-of", () => {
    expect(ids(filters({ status: ["queued", "printed"] }))).toEqual(["done", "todo"]);
  });
  it("treats a missing status as empty", () => {
    expect(ids(filters({ status: [""] }))).toEqual(["empty", "none"]);
    expect(printStatusOf(models[0])).toBe("");
    expect(printStatusOf(models[1])).toBe("");
    expect(printStatusOf(models[2])).toBe("queued");
    expect(printStatusOf(models[3])).toBe("printed");
  });
});

describe("applyFilters — sort", () => {
  it("orders by name when sort = name", () => {
    const models = [model({ id: "z", name: "Zed" }), model({ id: "a", name: "Apple" })];
    expect(applyFilters(models, "", filters({ sort: "name" })).map((m) => m.name)).toEqual(["Apple", "Zed"]);
  });
  it("orders newest-first by default", () => {
    const models = [
      model({ id: "old", added: "2026-01-01" }),
      model({ id: "new", added: "2026-06-01" }),
    ];
    expect(applyFilters(models, "", filters()).map((m) => m.id)).toEqual(["new", "old"]);
  });
});

describe("slim-payload fallbacks", () => {
  it("isReal trusts the slim `real` flag, else infers from a part path", () => {
    expect(isReal(model({ real: true }))).toBe(true);
    expect(isReal(model({ real: false }))).toBe(false);
    expect(isReal(model({ parts: [{ id: "p", name: "p", geometry: "vase", color: "#000", files: [{ name: "a.stl", type: "stl", size: 1, path: "/x.stl" }] }] }))).toBe(true);
    expect(isReal(model({ parts: [] }))).toBe(false); // mock with no path → procedural
  });
  it("partCount/fileCount prefer the slim scalars over the arrays", () => {
    expect(partCount(model({ partsCount: 3, parts: [] }))).toBe(3);
    expect(partCount(model({ partsCount: undefined, parts: [{ id: "p", name: "p", geometry: "vase", color: "#000", files: [] }] }))).toBe(1);
    expect(fileCount(model({ fileCount: 5, files: [] }))).toBe(5);
    expect(fileCount(model({ fileCount: undefined, files: [{ name: "a", type: "stl", size: 1 }] }))).toBe(1);
  });
});

describe("flaky plates mock", () => {
  it("survives a double mount and succeeds on a later retry, per file", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2024-01-01T00:00:00Z"));
    vi.stubGlobal("window", { location: { search: "?plates=flaky" } });
    try {
      const file = { name: "helix_vase.3mf", type: "3mf", size: 1 };
      // The reviewer's StrictMode probe: two mount effects before either settles.
      const first = useApp.getState().loadPlates(file);
      const second = useApp.getState().loadPlates(file);
      await Promise.all([first, second]);
      expect(useApp.getState().plates?.state).toBe("error");
      vi.advanceTimersByTime(1000);
      await useApp.getState().retryPlates();
      expect(useApp.getState().plates?.state).toBe("ready");
      await useApp.getState().loadPlates({ name: "cable_tray.3mf", type: "3mf", size: 1 });
      expect(useApp.getState().plates?.state).toBe("error");
    } finally {
      vi.unstubAllGlobals();
      vi.useRealTimers();
    }
  });
});

describe("plates helpers", () => {
  const modelFile = { name: "model.3mf", type: "3mf", size: 1 };
  const selected = { name: "selected.3mf", type: "3MF", size: 2 };
  const mesh = { name: "mesh.stl", type: "stl", size: 3 };
  const named = { index: 2, name: "Lid", printed: false };
  const unnamed = { index: 3, name: "", printed: false };

  it("prefers the selected part's case-insensitive 3mf without a path", () => {
    expect(plateProject(model({ files: [modelFile] }), [mesh, selected])).toBe(selected);
  });
  it("falls back to the first model 3mf or undefined", () => {
    expect(plateProject(model({ files: [mesh, selected, modelFile] }), [mesh])).toBe(selected);
    expect(plateProject(model({ files: [modelFile] }))).toBe(modelFile);
    expect(plateProject(model({ files: [mesh] }), [mesh])).toBeUndefined();
  });
  it("shows a printed count only when plates exist", () => {
    expect(platesSummary([])).toBeNull();
    expect(platesSummary([unnamed])).toBe("0 of 1 printed");
    expect(platesSummary([named, { ...unnamed, printed: true }])).toBe("1 of 2 printed");
  });
  it("labels named and unnamed plates", () => {
    expect(plateLabel(named)).toBe("Lid");
    expect(plateLabel(unnamed)).toBe("Plate 3");
  });
  it("adds the plate number to accessible names only when named", () => {
    expect(plateAriaLabel(named)).toBe("Lid, plate 2");
    expect(plateAriaLabel(unnamed)).toBe("Plate 3");
  });
});

describe("librariesNeedingReindex", () => {
  it("returns only stale libraries that aren't already scanning", () => {
    const libs = [
      library({ id: "old", stale: true, status: "idle" }),
      library({ id: "busy", stale: true, status: "scanning" }),
      library({ id: "fresh", stale: false, status: "watching" }),
      library({ id: "mock" }), // mock/browser rows carry no flag at all
    ];
    expect(librariesNeedingReindex(libs).map((l) => l.id)).toEqual(["old"]);
  });
});

describe("handoff file selection", () => {
  const file = (name: string, type: string, path?: string) => ({ name, type, size: 1, path });
  it("slicerFile: project first even when the part is sliceable", () => {
    expect(slicerFile(model({ files: [file("dice.3mf", "3mf")] }), [file("part.stl", "stl")], false)?.name).toBe("dice.3mf");
  });
  it("slicerFile: first project by name among several", () => {
    expect(slicerFile(model({ files: [file("z.3mf", "3mf"), file("a.3mf", "3mf")] }), [], false)?.name).toBe("a.3mf");
  });
  it("slicerFile: .gcode.3mf is not a project and never offered", () => {
    const m = model({ files: [file("a.gcode.3mf", "3mf"), file("a.gcode", "gcode")] });
    expect(slicerFile(m, [], false)).toBeNull();
    expect(cadFile(m, m.files, false)).toBeNull();
  });
  it("slicerFile: part mesh preference stl > step > obj", () => {
    const files = [file("a.obj", "obj"), file("a.step", "step"), file("a.stl", "stl")];
    expect(slicerFile(model(), files, false)?.type).toBe("stl");
    expect(slicerFile(model(), files.slice(0, 2), false)?.type).toBe("step");
    expect(slicerFile(model(), [file("first.stp", "stp"), file("second.step", "step")], false)?.name).toBe("first.stp");
  });
  it("slicerFile: falls back to model files when the part has none", () => {
    expect(slicerFile(model({ files: [file("a.obj", "obj")] }), [], false)?.name).toBe("a.obj");
  });
  it("slicerFile: skips pathless candidates under Tauri", () => {
    const files = [file("without-path.stl", "stl"), file("with-path.stl", "stl", "/with-path.stl")];
    expect(slicerFile(model({ files }), [], true)?.name).toBe("with-path.stl");
    expect(slicerFile(model({ files: files.slice(0, 1) }), [], true)).toBeNull();
    expect(slicerFile(model({ files }), [], false)?.name).toBe("without-path.stl");
    expect(cadFile(model({ files }), [], true)?.name).toBe("with-path.stl");
  });
  it("cadFile: step > 3mf > stl > obj, part then model", () => {
    const files = [file("model.step", "step"), file("model.3mf", "3mf")];
    expect(cadFile(model({ files }), [file("part.step", "step")], false)?.name).toBe("part.step");
    expect(cadFile(model({ files }), [file("part.obj", "obj")], false)?.name).toBe("part.obj");
    expect(cadFile(model({ files }), [], false)?.name).toBe("model.step");
    expect(cadFile(model({ files: files.slice(1) }), [], false)?.name).toBe("model.3mf");
  });
  it("slicerId: unknown → bambu", () => {
    expect(slicerId("zzz")).toBe("bambu");
    expect(slicerId("orca")).toBe("orca");
  });
  it("SLICERS includes custom with programRole slicer", () => {
    const entry = SLICERS.find((s) => s.id === "custom")!;
    expect(entry.label).toBe("Other program…");
    expect(entry.programRole).toBe("slicer");
    // The presets are launched from the table, not from a picked program.
    expect(SLICERS.filter((s) => s.id !== "custom").every((s) => s.programRole === undefined)).toBe(true);
  });
  it("slicerId(\"custom\") → \"custom\"", () => {
    expect(slicerId("custom")).toBe("custom");
  });
  it("slicer prefers the selected part over competing model meshes", () => {
    expect(slicerFile(model({ files: [file("model.obj", "obj")] }), [file("part.stl", "stl")], false)?.name).toBe("part.stl");
    expect(slicerFile(model({ files: [file("model.stl", "stl")] }), [file("part.obj", "obj")], false)?.name).toBe("part.obj");
  });
  it("slicer considers projects only in model files", () => {
    const part = [file("a-part.3mf", "3mf"), file("part.stl", "stl")];
    expect(slicerFile(model({ files: [file("z-model.3mf", "3mf")] }), part, false)?.name).toBe("z-model.3mf");
    expect(slicerFile(model({ files: [file("model.obj", "obj")] }), part, false)?.name).toBe("part.stl");
  });
  it("CAD chooses a project before competing STL and OBJ files", () => {
    const files = [file("x.obj", "obj"), file("x.stl", "stl"), file("x.3mf", "3mf")];
    expect(cadFile(model(), files, false)?.name).toBe("x.3mf");
    expect(cadFile(model(), [file("x.3mf", "3mf"), file("x.step", "step")], false)?.name).toBe("x.step");
    expect(cadFile(model(), [file("x.gcode.3mf", "3mf"), file("x.stl", "stl")], false)?.name).toBe("x.stl");
  });
  it("CAD chooses STL before OBJ", () => {
    expect(cadFile(model(), [file("x.obj", "obj"), file("x.stl", "stl")], false)?.name).toBe("x.stl");
    expect(cadFile(model(), [file("x.obj", "obj")], false)?.name).toBe("x.obj");
  });
  it("slicer skips a pathless model project", () => {
    const files = [file("a.3mf", "3mf"), file("b.stl", "stl", "/b.stl")];
    expect(slicerFile(model({ files }), [], true)?.name).toBe("b.stl");
  });
  it("slicer skips a pathless part file", () => {
    const m = model({ files: [file("model.obj", "obj", "/model.obj")] });
    expect(slicerFile(m, [file("part.stl", "stl")], true)?.name).toBe("model.obj");
  });
  it("CAD skips a pathless part file", () => {
    const m = model({ files: [file("model.obj", "obj", "/model.obj")] });
    expect(cadFile(m, [file("part.step", "step")], true)?.name).toBe("model.obj");
  });
  it("slicer sorts project names in code-unit order", () => {
    expect(slicerFile(model({ files: [file("b.3mf", "3mf"), file("B.3mf", "3mf")] }), [], false)?.name).toBe("B.3mf");
  });
  it("gcode project matching requires the complete suffix", () => {
    expect(isGcodeProject("a.gcode.3mf.bak")).toBe(false);
    expect(isGcodeProject("gcode.3mf")).toBe(false);
  });
  it("isGcodeProject is case-insensitive", () => {
    expect(isGcodeProject("A.GCODE.3MF")).toBe(true);
    expect(isGcodeProject("A.3mf")).toBe(false);
  });
});

const listed = (name: string, type: string, path?: string, size = 1): ModelFile => ({ name, type, size, path });
const partOf = (id: string, files: ModelFile[]): Part => ({ id, name: id, geometry: "cube", color: "#000", files });

describe("choosing a part and its file", () => {
  it("opens on the first STL-headed part, else the first part, and reports the key it resolved", () => {
    expect(defaultKey([])).toBeNull();
    expect(resolve([], null)).toEqual({ partIndex: 0, file: undefined, key: null });
    const empty = partOf("m-p0", []);
    expect(resolve([empty], null), "surrogate").toEqual({ partIndex: 0, file: undefined, key: "m-p0" });

    const many = [
      ...Array.from({ length: 11 }, (_, i) => partOf(`p${i}`, [listed(`o${i}.obj`, "obj")])),
      partOf("p11", [listed("late.STL", "STL")]),
    ];
    expect(resolve(many, null)).toMatchObject({ partIndex: 11, key: "late.STL" });

    const noStl = [partOf("a", [listed("a.3mf", "3mf", "/a.3mf")]), partOf("b", [listed("b.obj", "obj", "/b.obj")])];
    expect(resolve(noStl, null)).toEqual({ partIndex: 0, file: noStl[0].files[0], key: "/a.3mf" });
    expect(resolve(noStl, "/gone.stl")).toEqual({ partIndex: 0, file: noStl[0].files[0], key: "/a.3mf" });
    // A part that has files is not addressed by its id.
    expect(resolve(noStl, "b")).toMatchObject({ partIndex: 0, key: "/a.3mf" });
  });

  it("selects a row without files by its id", () => {
    mockSeedFrom(new URLSearchParams("nosliceable=1"));
    try {
      const dice = mockFixtureModel(MOCK_DATASET.MODELS.find((m) => m.id === "m4")!);
      expect(dice.parts.slice(0, 2).map((p) => [p.name, p.files.length])).toEqual([["d20", 0], ["d6", 0]]);
      const key = pickRow(dice.parts, resolve(dice.parts, null).key, 1);
      expect(resolve(dice.parts, key), "d6 row").toEqual({ partIndex: 1, file: undefined, key: "m4-p1" });
    } finally {
      mockSeedFrom(new URLSearchParams());
    }
  });
  it("resets for another model or new hydrated parts, not for a patch that keeps them", () => {
    const parts = [partOf("p0", [])];
    const previous: [string, Part[] | undefined] = ["m", parts];
    expect(needsReset(previous, "other", parts), "another model").toBe(true);
    expect(needsReset(previous, "m", [...parts]), "replaced parts").toBe(true);
    // A status patch makes a new record around the same parts array.
    const patched: Model = { ...model({ parts }), printStatus: "printed" };
    expect(needsReset(previous, "m", patched.parts), "status patch").toBe(false);
    expect(needsReset(previous, "m", undefined), "eviction").toBe(true);
    expect(needsReset(["m", undefined], "m", parts), "hydration").toBe(true);
    expect(needsReset(["m", undefined], "m", undefined), "still slim").toBe(false);
  });

  it("drops the measurement when the resolved file changes, and only then", () => {
    const parts = [
      partOf("p0", [listed("a.stl", "stl", "/a.stl"), listed("a.3mf", "3mf", "/a.3mf")]),
      partOf("p1", [listed("b.stl", "stl", "/b.stl")]),
    ];
    const measured = { w: 1, d: 2, h: 3 };
    const current = resolve(parts, null).key;
    expect(current).toBe("/a.stl");
    expect(dimsAfterPick(current, "/a.3mf", measured), "another format").toBeNull();
    expect(dimsAfterPick(current, pickRow(parts, current, 1), measured), "another row").toBeNull();
    expect(dimsAfterPick(current, pickRow(parts, current, 0), measured), "same row").toBe(measured);
    expect(dimsAfterPick(resolve(parts, "/gone").key, "/a.stl", measured), "same file").toBe(measured);
  });

  it("hands the chosen mesh to both programs, not its siblings", () => {
    const part = partOf("p0", [
      listed("arm.stl", "stl", "/arm.stl"), listed("arm.obj", "obj", "/arm.obj"), listed("arm.step", "step", "/arm.step"),
    ]);
    const got = targets(model({ files: part.files, parts: [part] }), part, part.files[1], true);
    expect(got.slicer?.path, "slicer").toBe("/arm.obj");
    expect(got.cad?.path, "CAD").toBe("/arm.obj");
  });

  it("keeps the exact file among siblings of one type, equal leaf names and pathless names", () => {
    const parts = [
      partOf("p0", [listed("arm.stl", "stl", "/a/arm.stl", 10), listed("arm.STL", "STL", "/a/arm.STL", 20)]),
      partOf("p1", [listed("arm.stl", "stl", "/b/arm.stl", 30)]),
      partOf("p2", [listed("leg.stl", "stl", "", 40), listed("leg.3mf", "3mf", "", 50)]),
    ];
    const shown = (key: string) => {
      const got = resolve(parts, key);
      const { view, reveal } = targets(model(), parts[got.partIndex], got.file, true);
      return [got.key, got.partIndex, view?.path, view?.type, view?.size, reveal];
    };
    expect(shown("/a/arm.STL"), "same type").toEqual(["/a/arm.STL", 0, "/a/arm.STL", "STL", 20, "/a/arm.STL"]);
    expect(shown("/b/arm.stl"), "same leaf name").toEqual(["/b/arm.stl", 1, "/b/arm.stl", "stl", 30, "/b/arm.stl"]);
    expect(shown("leg.3mf"), "no path").toEqual(["leg.3mf", 2, "", "3mf", 50, ""]);

    expect(pickRow(parts, "/a/arm.STL", 0), "re-click").toBe("/a/arm.STL");
    expect(pickRow(parts, "leg.3mf", 2), "re-click").toBe("leg.3mf");
    expect(pickRow(parts, "/a/arm.STL", 2), "another row").toBe("leg.stl");
    expect(pickRow(parts, "leg.3mf", 0), "another row").toBe("/a/arm.stl");
    expect(defaultKey([parts[1]])).toBe("/b/arm.stl");
  });

  it("gives the slicer, CAD and Plates each their own priority", () => {
    const [b, a, c] = [listed("b.3mf", "3mf", "/b.3mf"), listed("a.3mf", "3mf", "/a.3mf"), listed("c.3mf", "3mf", "/c.3mf")];
    const arm = listed("arm.stl", "stl", "/arm.stl");
    const parts = [partOf("b", [b]), partOf("a", [a]), partOf("c", [c]), partOf("arm", [arm])];
    const m = model({ files: [b, a, c, arm], parts });
    const project = targets(m, parts[2], c, true);
    expect([project.slicer, project.cad, project.plates].map((f) => f?.name), "another project chosen")
      .toEqual(["a.3mf", "c.3mf", "c.3mf"]);
    const mesh = targets(m, parts[3], arm, true);
    expect([mesh.slicer, mesh.cad, mesh.plates].map((f) => f?.name), "an STL chosen")
      .toEqual(["a.3mf", "arm.stl", "b.3mf"]);
  });

  it("shows the selected part's own project in Plates, the chosen one first", () => {
    const base = listed("base.3mf", "3mf", "/base.3mf");
    const stl = listed("arm.stl", "stl", "/arm.stl");
    const project = listed("arm.3mf", "3mf", "/arm.3mf");
    const variant = listed("arm.3MF", "3MF", "/arm.3MF");
    const leg = listed("leg.stl", "stl", "/leg.stl");
    const arm = partOf("arm", [stl, project, variant]);
    const legPart = partOf("leg", [leg]);
    const m = model({ files: [base, stl, project, variant, leg], parts: [partOf("base", [base]), arm, legPart] });
    expect(targets(m, arm, stl, true).plates?.name, "STL chosen").toBe("arm.3mf");
    expect(targets(m, arm, project, true).plates?.name, "project chosen").toBe("arm.3mf");
    expect(targets(m, arm, variant, true).plates?.name, "second project chosen").toBe("arm.3MF");
    expect(targets(m, legPart, leg, true).plates?.name, "part without a project").toBe("base.3mf");
  });

  it("keeps the program helpers' eligibility rules", () => {
    const sliced = listed("arm.gcode.3mf", "3mf", "/arm.gcode.3mf");
    const only = partOf("p0", [sliced]);
    expect(targets(model({ files: [sliced], parts: [only] }), only, sliced, true), "sliced project")
      .toEqual({ view: sliced, reveal: "/arm.gcode.3mf", slicer: null, cad: null, plates: sliced });

    const bare = listed("arm.stl", "stl");
    const other = listed("leg.stl", "stl", "/leg.stl");
    const part = partOf("p0", [bare]);
    const m = model({ files: [bare, other], parts: [part, partOf("p1", [other])] });
    const real = targets(m, part, bare, true);
    expect([real.view, real.reveal, real.slicer, real.cad], "no path").toEqual([bare, undefined, other, other]);
    const mock = targets(m, part, bare, false);
    expect([mock.slicer, mock.cad], "pathless mock").toEqual([bare, bare]);
  });

  it("ranks a mock part's files on a copy, with one key per member", async () => {
    const byId = (id: string) => MOCK_DATASET.MODELS.find((m) => m.id === id)!;
    const names = (files: ModelFile[]) => files.map((f) => f.name);
    expect(names(byId("m1").files), "m1 flat order").toEqual(["helix_vase.3mf", "helix_vase.stl"]);
    expect(names(byId("m7").files), "m7 flat order").toEqual(["bracket.step", "bracket.3mf"]);
    expect(names(byId("m1").parts[0].files), "m1 members").toEqual(["helix_vase.stl", "helix_vase.3mf"]);
    expect(names(byId("m7").parts[0].files), "m7 members").toEqual(["bracket.3mf", "bracket.step"]);

    mockSeedFrom(new URLSearchParams("split=1"));
    try {
      const split = await mockGetSplitFolder("l1", "hearth_home/succulent_planter_trio");
      expect(split.members.map((m) => m.rel), "m10 split").toEqual(["planter_small.3mf", "planter_medium.3mf", "planter_large.3mf"]);
    } finally {
      mockSeedFrom(new URLSearchParams());
    }

    for (const m of MOCK_DATASET.MODELS) {
      const members = m.parts.flatMap((p) => p.files);
      expect(new Set(members.map((f) => f.path || f.name)).size, `${m.id} keys`).toBe(members.length);
    }
  });
});

describe("similar", () => {
  const seed = (models: Model[]) => useApp.setState({ data: { ...useApp.getState().data, MODELS: models } });
  it("matches on name words and descriptive tags, never on format tags alone", () => {
    const me = model({ id: "me", name: "Filament Swatch Holder", tags: ["3mf", "functional"] });
    const nameMatch = model({ id: "name", name: "AMS Swatch System", tags: ["3mf"] });
    const tagMatch = model({ id: "tag", name: "Cable Clip", tags: ["stl", "functional"] });
    const formatOnly = model({ id: "format", name: "Dice Tower", tags: ["3mf"] }); // only shares the format
    seed([me, nameMatch, tagMatch, formatOnly]);
    expect(similar(me).map((m) => m.id)).toEqual(["name", "tag"]);
    // Seed order must not decide it: a name word outweighs a tag (x3), so "name" still leads.
    seed([me, tagMatch, nameMatch, formatOnly]);
    expect(similar(me).map((m) => m.id)).toEqual(["name", "tag"]);
  });
  it("returns nothing rather than padding with unrelated models", () => {
    const me = model({ id: "me", name: "Odd One", tags: ["3mf"] });
    seed([me, model({ id: "x", name: "Dice Tower", tags: ["3mf"] })]);
    expect(similar(me)).toEqual([]);
  });
});

describe("number formatting", () => {
  it("groups thousands with a comma and never changes the value", () => {
    expect([0, 999, 1542, 1234567, 12.345, 1542.125].map(fmtNum), "[num/group]")
      .toEqual(["0", "999", "1,542", "1,234,567", "12.345", "1,542.125"]);
  });
  it("formats the number inside a size, keeping units, thresholds and the one decimal", () => {
    expect([1542300000, 1542000000, 4200000, 2000, 512, 999999].map(fmtSize), "[num/size]")
      .toEqual(["1,542.3 MB", "1,542.0 MB", "4.2 MB", "2 KB", "512 B", "1,000 KB"]);
  });
  it("formats a model count and keeps the plural rule", () => {
    expect([1, 1542].map(nModels), "[num/models]").toEqual(["1 model", "1,542 models"]);
  });
});
