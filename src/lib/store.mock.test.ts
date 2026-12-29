import { describe, it, expect, beforeEach, vi } from "vitest";
import { createElement, type ReactElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import type { Library, Model, SplitFolderInfo } from "../data/types";
import { MOCK_DATASET, mockSeedFrom, mockSetFailure, mockSplitDataset } from "../data/mock";
import {
  askCopy, folderAsk, splitPage, splitHeading, folderPath, modelPage, globalNotice, focusTarget, dialogKey,
  DialogCard, SplitPageView, SplitPanel, SplitChoices, ReplacedView, StaleNotice, splitControls,
} from "../screens/SplitFolder";
import { librarySummary, libraryCounts } from "../screens/Storage";

// Browser/mock mode: a separate file because vi.mock is per file and
// store.test.ts pins isTauri: true. Here the store must patch MODELS itself.
vi.mock("./tauri", () => ({
  isTauri: false,
  api: {},
  loadConvert: async () => (p: string) => p,
}));

import { useApp } from "./store";

const statusOf = (id: string) => useApp.getState().data.MODELS.find((m) => m.id === id)?.printStatus;

beforeEach(() => {
  useApp.setState({ data: MOCK_DATASET, details: {} });
});

describe("setPrintStatus — browser branch", () => {
  it("sets a status on the model and clears it with \"\"", async () => {
    expect(statusOf("m3")).toBeUndefined(); // fixture has no status for m3
    await useApp.getState().setPrintStatus("m3", "queued");
    expect(statusOf("m3")).toBe("queued");
    await useApp.getState().setPrintStatus("m3", "");
    expect(statusOf("m3")).toBe("");
  });

  it("leaves the other models as they were", async () => {
    await useApp.getState().setPrintStatus("m3", "printed");
    expect(statusOf("m1")).toBe("queued");
    expect(statusOf("m2")).toBe("printed");
  });

  it("patches an existing details[id] and keeps its parts reference", async () => {
    const full = { ...MOCK_DATASET.MODELS.find((m) => m.id === "m3")!, printStatus: "" } as Model;
    const parts = full.parts;
    useApp.setState({ details: { m3: full } });

    await useApp.getState().setPrintStatus("m3", "printed");

    const d = useApp.getState().details["m3"];
    expect(d.printStatus).toBe("printed");
    expect(d.parts).toBe(parts);
  });
});

/* ── Split folder screens: copy, state choice, static markup, mock round trip ── */

const html = (el: ReactElement) =>
  renderToStaticMarkup(el).replace(/&#x27;/g, "'").replace(/&quot;/g, '"').replace(/&amp;/g, "&");
const text = (markup: string) => markup.replace(/<[^>]+>/g, " ").replace(/\s+/g, " ").trim();
const buttons = (markup: string) =>
  [...markup.matchAll(/<button([^>]*)>(.*?)<\/button>/g)]
    .map((m) => ({ label: text(m[2]), disabled: / disabled=""/.test(m[1]) }));
const nothing = () => {};

const COMMON = "Connect the drive. Trove checks the folder again, so counts may change. Marks and collections stay with each model. They aren't copied. Nothing on your disk is moved or changed.";
const split = (hidden: number, models = 3) => askCopy({ kind: "split", name: "Trio", models, hidden });

describe("what the split dialog says", () => {
  it("asks to split, names the unlisted files and ends with what is kept", () => {
    expect(split(2)).toEqual({
      title: "Split ‘Trio’ into 3 models?",
      lines: [
        "Loose model files with the same exact stem stay together. Subfolders follow Trove's usual grouping.",
        "2 other files in this folder won't be listed in Trove while it's split.",
        COMMON,
      ],
      action: "Split",
    });
  });

  it("uses the singular for one file and one model, and groups thousands", () => {
    expect(split(1).lines[1]).toBe("1 other file in this folder won't be listed in Trove while it's split.");
    expect(split(0, 1).title).toBe("Split ‘Trio’ into 1 model?");
    expect(split(1234, 2500).title).toBe("Split ‘Trio’ into 2,500 models?");
    expect(split(1234).lines[1]).toContain("1,234 other files");
  });

  it("says nothing about unlisted files when there are none", () => {
    expect(split(0).lines).toHaveLength(2);
    expect(split(0).lines.join(" ")).not.toContain("other file");
  });

  it("asks to regroup, with the inner splits only when there are some", () => {
    const ask = (inner: number) => askCopy({ kind: "regroup", name: "Trio", inner });
    expect(ask(0)).toEqual({
      title: "Regroup ‘Trio’?",
      lines: ["Trove will use its usual grouping. If the folder is gone or has no model files anywhere inside it, Trove will only forget the split.", COMMON],
      action: "Regroup",
    });
    expect(ask(1).lines[1]).toBe("This also removes 1 split inside this folder.");
    expect(ask(2).lines[1]).toBe("This also removes 2 splits inside this folder.");
  });

  it("asks to forget a split that has no effect", () => {
    const folder: SplitFolderInfo = { lib: "l1", rel: "a/b", name: "b", state: "dormant", inner: 0, members: [] };
    expect(askCopy(folderAsk(folder))).toEqual({
      title: "Forget this split?", lines: ["Listed models won't change.", COMMON], action: "Forget this split",
    });
    expect(askCopy(folderAsk({ ...folder, inner: 3 })).lines[1]).toBe("This also removes 3 splits inside this folder.");
    expect(folderAsk({ ...folder, state: "active", inner: 1 })).toEqual({ kind: "regroup", name: "b", inner: 1 });
  });
});

describe("the dialog card", () => {
  const card = (over: { working?: boolean; sending?: boolean; refusal?: string | null } = {}) =>
    html(createElement(DialogCard, {
      copy: split(2), titleId: "t1", working: false, sending: false, refusal: null,
      onCancel: nothing, onConfirm: nothing, ...over,
    }));

  it("is a modal dialog named by its title, with Cancel before the action", () => {
    const out = card();
    expect(out).toMatch(/role="dialog" aria-modal="true" aria-labelledby="t1"/);
    expect(out).toMatch(/<h2 id="t1"[^>]*>Split ‘Trio’ into 3 models\?<\/h2>/);
    expect(buttons(out)).toEqual([{ label: "Cancel", disabled: false }, { label: "Split", disabled: false }]);
  });

  it("shows Working… and offers Close once submitted", () => {
    const out = card({ working: true, sending: true });
    expect(buttons(out)).toEqual([{ label: "Close", disabled: false }, { label: "Working…", disabled: true }]);
    expect(out).toMatch(/aria-live="polite"><span[^>]*>Working…<\/span>/);
  });

  it("announces a refusal and offers the action again", () => {
    const out = card({ refusal: "Refused." });
    expect(out).toMatch(/aria-live="polite"><p[^>]*>Refused\.<\/p>/);
    expect(buttons(out)).toEqual([{ label: "Cancel", disabled: false }, { label: "Split", disabled: false }]);
  });

  it("keeps the live region in place while there is nothing to say", () => {
    expect(card()).toMatch(/aria-live="polite"><\/div>/);
  });
});

describe("keys in an open dialog", () => {
  // A card that answers the selector it is asked, with a disabled button between
  // the two that can take focus.
  const [cancel, sending, action] = ["cancel", "sending", "action"].map((id) =>
    ({ id, disabled: id === "sending", focused: 0, focus() { this.focused++; } }));
  const stops = [cancel, action];
  const box = {
    querySelectorAll: (selectors: string) => [cancel, sending, action].filter((button) =>
      selectors.split(",").some((selector) => {
        const one = selector.trim();
        if (one === "button") return true;
        if (one === "button:not([disabled])") return !button.disabled;
        if (one === "[tabindex='0']") return false;
        throw new Error(`The fake card doesn't know ${one}`);
      })),
  };
  type Held = { metaKey?: boolean; ctrlKey?: boolean; shiftKey?: boolean; repeat?: boolean };
  const press = (key: string, over: Held = {}, active: unknown = null) => {
    const e = { key, metaKey: false, ctrlKey: false, shiftKey: false, repeat: false, preventDefault: vi.fn(), stopImmediatePropagation: vi.fn(), ...over };
    const dismiss = vi.fn();
    [cancel, sending, action].forEach((s) => { s.focused = 0; });
    dialogKey(e, box, active, dismiss);
    return { e, dismiss, focused: [cancel, sending, action].filter((s) => s.focused).map((s) => s.id) };
  };

  it("keeps Cmd-K and Ctrl-K from the palette", () => {
    for (const over of [{ metaKey: true }, { ctrlKey: true }]) {
      const { e } = press("k", over);
      expect(e.preventDefault).toHaveBeenCalled();
      expect(e.stopImmediatePropagation).toHaveBeenCalled();
    }
  });

  it("lets other keys pass", () => {
    for (const key of ["k", "Enter", " "]) {
      const { e, dismiss } = press(key);
      expect(e.preventDefault).not.toHaveBeenCalled();
      expect(e.stopImmediatePropagation).not.toHaveBeenCalled();
      expect(dismiss).not.toHaveBeenCalled();
    }
  });

  it("dismisses on Escape, and keeps it from leaving full screen", () => {
    const { e, dismiss } = press("Escape");
    expect(dismiss).toHaveBeenCalledTimes(1);
    expect(e.preventDefault).toHaveBeenCalled();
  });

  it("keeps a held Enter from pressing the button that has focus", () => {
    const { e, dismiss } = press("Enter", { repeat: true }, cancel);
    expect(e.preventDefault).toHaveBeenCalled();
    expect(dismiss).not.toHaveBeenCalled();
  });

  it("lets a first Enter and a held Space pass, and a held Tab move", () => {
    expect(press("Enter").e.preventDefault).not.toHaveBeenCalled();
    expect(press(" ", { repeat: true }).e.preventDefault).not.toHaveBeenCalled();
    expect(press("Tab", { repeat: true }, cancel).focused).toEqual(["action"]);
  });

  it("keeps Tab and Shift-Tab inside, also when focus was lost to a disabled button", () => {
    expect(press("Tab", {}, stops[0]).focused).toEqual(["action"]);
    expect(press("Tab", {}, stops[1]).focused).toEqual(["cancel"]);
    expect(press("Tab", { shiftKey: true }, stops[0]).focused).toEqual(["action"]);
    expect(press("Tab", {}, null).focused).toEqual(["cancel"]);
    expect(press("Tab", { shiftKey: true }, null).focused).toEqual(["action"]);
    expect(press("Tab").e.preventDefault).toHaveBeenCalled();
  });

  it("returns focus to the opener only while it is usable on the same page", () => {
    const opener = { isConnected: true, disabled: false };
    expect(focusTarget(opener, true)).toBe(opener);
    expect(focusTarget(opener, false)).toBeNull();
    expect(focusTarget({ isConnected: false, disabled: false }, true)).toBeNull();
    expect(focusTarget({ isConnected: true, disabled: true }, true)).toBeNull();
    expect(focusTarget(null, true)).toBeNull();
  });
});

const KEY = { lib: "l1", rel: "shelf/trio" };
const info = (over: Partial<SplitFolderInfo> = {}): SplitFolderInfo => ({
  ...KEY, name: "trio", state: "active", inner: 0,
  members: [{ id: "a", rel: "Hook.stl", kind: "file" }, { id: "b", rel: "STL", kind: "folder" }],
  ...over,
});
const page = (folder: SplitFolderInfo) => splitPage({ ...KEY, state: "ready", folder }, KEY);
const pageHtml = (p: ReturnType<typeof splitPage>, working = false) =>
  html(createElement(SplitPageView, {
    page: p, heading: "trio", libraryName: "Shelf", path: "/srv/shelf/trio", working,
    nameOf: (id: string) => ({ a: "Hook", b: "Arms" })[id],
    onRetry: nothing, onRetryRefresh: nothing, onOpen: nothing, onAsk: nothing,
  }));
const EMPTY = "No models are listed for this folder right now.";
const NOT_SPLIT = "This folder isn't split.";
const DORMANT = "A folder above this one is listed as one model, so this split has no effect.";
const STALE = "Done, but Trove couldn't refresh the list.";

describe("the split page", () => {
  it("is loading until the view is this folder's", () => {
    expect(splitPage(null, KEY)).toEqual({ kind: "loading" });
    for (const other of [{ lib: "l2", rel: KEY.rel }, { lib: KEY.lib, rel: "shelf/other" }]) {
      expect(splitPage({ ...other, state: "ready", folder: info(other) }, KEY)).toEqual({ kind: "loading" });
      expect(splitPage({ ...other, state: "error", error: "x" }, KEY)).toEqual({ kind: "loading" });
    }
  });

  it("follows the view's state and the folder's", () => {
    expect(splitPage({ ...KEY, state: "loading" }, KEY)).toEqual({ kind: "loading" });
    expect(splitPage({ ...KEY, state: "stale" }, KEY)).toEqual({ kind: "stale" });
    expect(splitPage({ ...KEY, state: "error", error: "no" }, KEY)).toEqual({ kind: "error", error: "no" });
    expect(page(info({ state: "gone", name: "", members: [] }))).toEqual({ kind: "gone" });
    expect(page(info())).toEqual({ kind: "active", folder: info() });
    expect(page(info({ state: "dormant" }))).toEqual({ kind: "dormant", folder: info({ state: "dormant" }) });
  });

  it("has the heading, library and path in every state", () => {
    const pages = [splitPage(null, KEY), splitPage({ ...KEY, state: "stale" }, KEY),
      splitPage({ ...KEY, state: "error", error: "no" }, KEY), page(info({ state: "gone" })),
      page(info()), page(info({ members: [] })), page(info({ state: "dormant", members: [] }))];
    for (const p of pages) {
      const out = pageHtml(p);
      expect(out).toMatch(/<h1[^>]*tabindex="-1"[^>]*>trio<\/h1>/);
      expect(text(out)).toContain("Shelf");
      expect(text(out)).toContain("/srv/shelf/trio");
    }
  });

  it("lists members as buttons with name, path and kind, with the count and Regroup", () => {
    const out = pageHtml(page(info()));
    expect(buttons(out).map((b) => b.label)).toEqual(["Regroup", "Hook Hook.stl File", "Arms STL Folder"]);
    expect(text(out)).toContain("2 models");
    const one = pageHtml(page(info({ members: [{ id: "a", rel: "Hook.stl", kind: "file" }] })));
    expect(text(one)).toContain("1 model");
    expect(text(one)).not.toContain("1 models");
  });

  it("says when nothing is listed, and keeps Regroup", () => {
    const out = pageHtml(page(info({ members: [] })));
    expect(text(out)).toContain(EMPTY);
    expect(text(out)).not.toContain("0 models");
    expect(buttons(out)).toEqual([{ label: "Regroup", disabled: false }]);
  });

  it("says a dormant split has no effect and offers to forget it", () => {
    const out = pageHtml(page(info({ state: "dormant", members: [] })));
    expect(text(out)).toContain(DORMANT);
    expect(text(out)).not.toContain(EMPTY);
    expect(buttons(out)).toEqual([{ label: "Forget this split", disabled: false }]);
  });

  it("says a folder without a choice is not split, and offers nothing", () => {
    const out = pageHtml(page(info({ state: "gone", members: [] })));
    expect(text(out)).toContain(NOT_SPLIT);
    expect(buttons(out)).toEqual([]);
  });

  it("disables Regroup and Forget with Working… while the library is being changed", () => {
    for (const state of ["active", "dormant"] as const) {
      const out = pageHtml(page(info({ state, members: [] })), true);
      expect(buttons(out)).toEqual([{ label: "Working…", disabled: true }]);
    }
  });

  it("shows loading, the notice or the error, never an empty text, while there is no folder", () => {
    const loading = pageHtml(splitPage(null, KEY));
    expect(text(loading)).toContain("Loading…");
    const stale = pageHtml(splitPage({ ...KEY, state: "stale" }, KEY));
    expect(text(stale)).toContain(STALE);
    expect(buttons(stale)).toEqual([{ label: "Try again", disabled: false }]);
    expect(text(stale)).not.toContain("Loading…");
    const failed = pageHtml(splitPage({ ...KEY, state: "error", error: "Couldn't read." }, KEY));
    expect(text(failed)).toContain("Couldn't read.");
    expect(buttons(failed)).toEqual([{ label: "Retry", disabled: false }]);
    for (const out of [loading, stale, failed]) {
      expect(text(out)).not.toContain(EMPTY);
      expect(text(out)).not.toContain(NOT_SPLIT);
    }
  });

  it("names the folder and its path from what is known, inventing nothing", () => {
    expect(splitHeading(page(info({ name: "Trio" })), KEY, "Shelf")).toBe("Trio");
    expect(splitHeading(splitPage(null, KEY), KEY, "Shelf")).toBe("trio");
    expect(splitHeading(page(info({ state: "gone", name: "" })), KEY)).toBe("trio");
    expect(splitHeading(splitPage(null, { lib: "l1", rel: "" }), { lib: "l1", rel: "" }, "Shelf")).toBe("Shelf");
    expect(splitHeading(splitPage(null, { lib: "l1", rel: "" }), { lib: "l1", rel: "" })).toBe("Split folder");
    expect(folderPath("/srv/models", "shelf/trio")).toBe("/srv/models/shelf/trio");
    expect(folderPath("/srv/models/", "shelf")).toBe("/srv/models/shelf");
    expect(folderPath("/srv/models", "")).toBe("/srv/models");
    expect(folderPath("D:\\Models", "shelf/trio")).toBe("D:\\Models\\shelf\\trio");
    expect(folderPath(undefined, "shelf/trio")).toBe("shelf/trio");
    expect(folderPath(undefined, "")).toBe("");
  });
});

describe("split controls on a model page", () => {
  const preview = { lib: "l1", models: 3, hidden: 0 };
  const link = { lib: "l1", rel: "shelf/trio", name: "trio" };
  const panel = (over: object) =>
    html(createElement(SplitPanel, { working: false, onSplit: nothing, onOpen: nothing, ...over }));

  it("offers the split and the link to the split folder", () => {
    expect(buttons(panel({ preview, link }))).toEqual([
      { label: "Split into 3 models…", disabled: false }, { label: "In split folder ‘trio’", disabled: false },
    ]);
    expect(buttons(panel({ link })).map((b) => b.label)).toEqual(["In split folder ‘trio’"]);
    expect(panel({})).toBe("");
  });

  it("disables the split with Working…, not the link", () => {
    expect(buttons(panel({ preview, link, working: true }))).toEqual([
      { label: "Working…", disabled: true }, { label: "In split folder ‘trio’", disabled: false },
    ]);
  });

  const record = (over: Partial<Model> = {}): Model => ({ ...MOCK_DATASET.MODELS[0], id: "a", ...over });
  const seen = splitControls(null, "a", record({ splitPreview: preview, splitOf: link }));

  it("keeps what the same model offered while its record is read again", () => {
    expect(seen).toEqual({ id: "a", preview, link });
    expect(splitControls(seen, "a", undefined)).toEqual({ id: "a", preview, link });
  });

  it("offers nothing for another model, or before a record ever arrived", () => {
    expect(splitControls(seen, "b", undefined)).toBeNull();
    expect(splitControls(null, "a", undefined)).toBeNull();
  });

  it("goes by the new record as soon as it is in, also when it offers neither", () => {
    const bare = splitControls(seen, "a", record({ splitPreview: undefined, splitOf: undefined }));
    expect(panel({ preview: bare?.preview, link: bare?.link })).toBe("");
    expect(splitControls(bare, "a", undefined)).toEqual({ id: "a", preview: undefined, link: undefined });
  });
});

describe("split choices on Libraries", () => {
  const items = [{ lib: "l1", rel: "shelf/trio", name: "trio" }, { lib: "l2", rel: "", name: "NAS" }];
  const choices = (list: Parameters<typeof SplitChoices>[0]["list"]) =>
    html(createElement(SplitChoices, {
      list, libraryName: (id: string) => ({ l1: "Shelf", l2: "NAS" })[id], onOpen: nothing, onRetry: nothing,
    }));

  it("lists every choice as a button that only leads to its page", () => {
    expect(buttons(choices({ state: "ready", items })).map((b) => b.label))
      .toEqual(["trio Shelf · shelf/trio", "NAS NAS"]);
  });

  it("shows nothing without choices, and loading before the first answer", () => {
    expect(choices({ state: "ready", items: [] })).toBe("");
    expect(text(choices(null))).toContain("Loading…");
    expect(text(choices({ state: "loading", items: [] }))).toContain("Loading…");
  });

  it("keeps the choices over a failed read and offers Retry", () => {
    const out = choices({ state: "error", items, error: "Couldn't read." });
    expect(text(out)).toContain("Couldn't read.");
    expect(buttons(out).map((b) => b.label)).toEqual(["trio Shelf · shelf/trio", "NAS NAS", "Retry"]);
  });
});

describe("what a committed split leaves behind", () => {
  const row = MOCK_DATASET.MODELS[0];
  const key = { lib: "l1", rel: "shelf/trio" };

  it("shows a replaced model's page in place, listed or not, and redirects any other missing one", () => {
    expect(modelPage(undefined, key)).toEqual({ page: "split", split: key });
    expect(modelPage(row, key)).toEqual({ page: "split", split: key });
    expect(modelPage(row, undefined)).toEqual({ page: "detail", model: row });
    expect(modelPage(undefined, undefined)).toEqual({ page: "library" });
  });

  it("says the folder was split, with a button to the split page", () => {
    const out = html(createElement(ReplacedView, { split: key, onOpen: nothing }));
    expect(out).toMatch(/<h1[^>]*tabindex="-1"[^>]*>Folder split\.<\/h1>/);
    expect(buttons(out).map((b) => b.label)).toEqual(["In split folder ‘trio’"]);
    const root = html(createElement(ReplacedView, { split: { lib: "l1", rel: "" }, libraryName: "Shelf", onOpen: nothing }));
    expect(buttons(root).map((b) => b.label)).toEqual(["In split folder ‘Shelf’"]);
  });

  it("shows the notice once: not above a split page that shows it itself", () => {
    const route = { name: "split" as const, ...key };
    expect(globalNotice(false, { name: "library" }, null)).toBe(false);
    expect(globalNotice(true, { name: "library" }, null)).toBe(true);
    expect(globalNotice(true, route, { ...key, state: "stale" })).toBe(false);
    expect(globalNotice(true, route, { lib: "l1", rel: "other", state: "stale" })).toBe(true);
    expect(globalNotice(true, route, { ...key, state: "loading" })).toBe(true);
    const out = html(createElement(StaleNotice, { onRetry: nothing }));
    expect(text(out)).toContain(STALE);
    expect(buttons(out).map((b) => b.label)).toEqual(["Try again"]);
  });
});

describe("counts on the Libraries page", () => {
  const lib: Library = { id: "l1", name: "Shelf", type: "local", path: "/srv", models: 1, files: 1, status: "idle", last: "now" };

  it("uses the singular for one", () => {
    expect(librarySummary([lib])).toBe("1 mounted · 1 model");
    expect(libraryCounts(lib)).toEqual(["1 model", "1 file"]);
  });

  it("uses the plural and groups thousands otherwise", () => {
    expect(librarySummary([])).toBe("0 mounted · 0 models");
    expect(libraryCounts({ ...lib, models: 4790, files: 0 })).toEqual(["4,790 models", "0 files"]);
  });
});

describe("the trio through the screens in the browser mock", () => {
  const app = () => useApp.getState();
  const trio = { lib: "l1", rel: "hearth_home/succulent_planter_trio" };
  const viewHtml = () => {
    const rows = app().data.MODELS;
    return html(createElement(SplitPageView, {
      page: splitPage(app().splitView, trio), heading: "trio", path: trio.rel, working: false,
      nameOf: (id: string) => rows.find((m) => m.id === id)?.name,
      onRetry: nothing, onRetryRefresh: nothing, onOpen: nothing, onAsk: nothing,
    }));
  };

  beforeEach(() => {
    mockSeedFrom(new URLSearchParams());
    useApp.setState({
      data: mockSplitDataset(MOCK_DATASET), route: { name: "model", id: "m10" },
      edits: {}, replaced: {}, stale: false, splitView: null, splitList: null,
    });
  });

  it("splits m10 into three linked members and a list entry, and returns to the original", async () => {
    const fixtures = JSON.stringify(MOCK_DATASET);
    expect(app().data.MODELS.find((m) => m.id === "m10")!.splitPreview).toEqual({ lib: "l1", models: 3, hidden: 2 });

    await app().splitFolder("l1", "m10");
    expect(app().route).toEqual({ name: "split", ...trio });
    await app().getSplitFolder(trio.lib, trio.rel);
    expect(buttons(viewHtml()).map((b) => b.label)).toEqual([
      "Regroup", "Planter — small planter_small.3mf File", "Planter — medium planter_medium.3mf File",
      "Planter — large planter_large.3mf File",
    ]);
    const member = app().data.MODELS.find((m) => m.id === "m10-s0")!;
    expect(member.splitOf).toEqual({ ...trio, name: "succulent_planter_trio" });
    expect(modelPage(undefined, app().replaced.m10).page).toBe("split");
    await app().listSplitFolders();
    expect(app().splitList!.items).toEqual([{ ...trio, name: "succulent_planter_trio" }]);

    await app().regroupFolder(trio.lib, trio.rel);
    expect(app().route).toEqual({ name: "model", id: "m10" });
    expect(app().replaced.m10).toBeUndefined();
    expect(JSON.stringify(MOCK_DATASET)).toBe(fixtures);
  });

  it("offers a refused split again, and it then succeeds", async () => {
    mockSetFailure("splitFolder");
    const refused = await app().splitFolder("l1", "m10");
    expect(refused).toEqual({
      outcome: "refused", message: "Trove is scanning this library. Try again when it finishes, or stop the scan first.",
    });
    expect(app().route).toEqual({ name: "model", id: "m10" });
    mockSetFailure(null);
    expect((await app().splitFolder("l1", "m10")).outcome).toBe("done");
  });

  it("shows a failed read of the folder and loads it on Retry", async () => {
    await app().splitFolder("l1", "m10");
    mockSetFailure("getSplitFolder");
    await app().getSplitFolder(trio.lib, trio.rel);
    expect(text(viewHtml())).toContain("Mock failure: getSplitFolder");
    expect(buttons(viewHtml()).map((b) => b.label)).toEqual(["Retry"]);
    mockSetFailure(null);
    await app().getSplitFolder(trio.lib, trio.rel);
    expect(splitPage(app().splitView, trio).kind).toBe("active");
  });
});
