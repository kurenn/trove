import { describe, expect, it } from "vitest";
import type { QuickResults } from "../data/types";
import { qfInit, qfReduce, qfPhase, qfRows, qfTarget, qfShouldAsk, qfStatus, qfEnter, realMove } from "./quickfind";
import type { QfState } from "./quickfind";

const RA: QuickResults = {
  files: [{ name: "dragon_body.stl", type: "stl", size: 100, path: "/lib/Dragon/dragon_body.stl",
    modelId: "a", modelName: "Dragon", color: "red", geometry: "flexi" }],
  folders: [{ id: "a", name: "Dragon", color: "red", geometry: "flexi", folder: "/lib/Dragon", files: 1, fileTypes: ["stl"], tags: [] }],
};
const RB: QuickResults = {
  files: [{ name: "koi_flexi.stl", type: "stl", size: 100, path: "/lib/Koi Flexi/koi_flexi.stl",
    modelId: "b", modelName: "Koi Flexi", color: "blue", geometry: "flexi" }],
  folders: [{ id: "b", name: "Koi Flexi", color: "blue", geometry: "flexi", folder: "/lib/Koi Flexi", files: 1, fileTypes: ["stl"], tags: [] }],
};
const rows = (r: QuickResults) => [{ k: "file", item: r.files[0] }, { k: "folder", item: r.folders[0] }];
const type = (s: QfState, query: string) => qfReduce(s, { t: "type", query });
const answer = (s: QfState, results = RA) => qfReduce(s, { t: "answer", gen: s.gen, results });
const ready = () => answer(type(qfInit(false), "dra"));
const select = (s: QfState, index: number) => qfReduce(s, { t: "select", index });
const aba = () => {
  let s = qfInit(false);
  s = type(s, "dra");
  s = type(s, "drag");
  s = type(s, "dra");
  return select(answer(s, RB), 1);
};

describe("Quick Find reducer", () => {
  it("ignores a late success after A B A", () => {
    const s = aba();
    const next = qfReduce(s, { t: "answer", gen: 1, results: RA });
    expect([next === s, qfRows(next), next.sel], "[qf/aba-late-success]").toEqual([true, rows(RB), 1]);
  });
  it("ignores a late failure after A B A", () => {
    const s = aba();
    const next = qfReduce(s, { t: "fail", gen: 1 });
    expect([next === s, qfRows(next), next.sel], "[qf/aba-late-failure]").toEqual([true, rows(RB), 1]);
  });
  it("does not revive an erased answer", () => {
    const a = select(ready(), 1);
    const b = type(type(a, "drag"), "dra");
    const c = answer(b, RB);
    expect([qfPhase(a), qfPhase(b), b.sel, qfTarget(b), qfRows(b), qfPhase(c), c.sel, qfRows(c)], "[qf/erase-back]")
      .toEqual(["ready", "pending", 0, null, rows(RA), "ready", 0, rows(RB)]);
  });
  it("keeps pending rows inert", () => {
    const a = ready();
    const b = type(a, "drag");
    expect([qfTarget(a), qfTarget(a, 1), qfTarget(b), qfTarget(b, 1), qfRows(b)], "[qf/pending-inert]")
      .toEqual([rows(RA)[0], rows(RA)[1], null, null, rows(RA)]);
  });
  it("clears rows after a failure", () => {
    const a = ready();
    const b = type(a, "drag");
    const c = qfReduce(b, { t: "fail", gen: b.gen });
    const d = type(c, "dragon");
    expect([[a,b,c,d].map(qfPhase), qfRows(c), qfTarget(c)], "[qf/fail-clears]")
      .toEqual([["ready", "pending", "failed", "pending"], [], null]);
  });
  it("holds nothing after hide", () => {
    const a = select(ready(), 1);
    const b = qfReduce(a, { t: "hide" });
    const late = qfReduce(b, { t: "answer", gen: a.gen, results: RA });
    const c = qfReduce(qfReduce(b, { t: "show" }), { t: "hide" });
    expect([qfRows(a), b.query, qfRows(b), qfTarget(b), qfPhase(b), qfShouldAsk(b), b.gen > a.gen,
      late === b, qfPhase(c), qfShouldAsk(c), qfRows(c)], "[qf/hide-holds-nothing]")
      .toEqual([rows(RA), "", [], null, "idle", false, true, true, "idle", false, []]);
  });
  it("wakes on show or typing", () => {
    const idle = qfInit(true);
    const a = qfReduce(idle, { t: "show" });
    const b = type(idle, "d");
    const beforeHide = ready();
    const hidden = qfReduce(beforeHide, { t: "hide" });
    const c = qfReduce(hidden, { t: "show" });
    expect([[a,b,c].map(qfPhase), [a,b,c].map(qfShouldAsk), a.gen > idle.gen, b.gen > idle.gen,
      c.gen > hidden.gen, c.query, qfRows(c), qfRows(beforeHide)], "[qf/wake]")
      .toEqual([["pending", "pending", "pending"], [true, true, true], true, true, true, "", [], rows(RA)]);
  });
  it("resets selection for text and answer", () => {
    const a = select(ready(), 1);
    const b = type(a, "drag");
    const c = answer(b, RB);
    expect([a.sel, b.sel, c.sel], "[qf/sel-reset]").toEqual([1, 0, 0]);
  });
  it("clamps selection movement", () => {
    let s = ready();
    for (let i = 0; i < 3; i++) s = qfReduce(s, { t: "move", delta: 1 });
    const a = s.sel;
    for (let i = 0; i < 3; i++) s = qfReduce(s, { t: "move", delta: -1 });
    const b = s.sel;
    s = select(s, 1);
    expect([a, b, s.sel], "[qf/sel-move]").toEqual([1, 0, 1]);
  });
  it("moves selection only when ready", () => {
    const move = (s: QfState) => qfReduce(s, { t: "move", delta: 1 }).sel;
    expect([move(ready()), select(ready(), 1).sel, move(type(ready(), "drag")), select(type(ready(), "drag"), 1).sel], "[qf/sel-inert]")
      .toEqual([1, 1, 0, 0]);
  });
  it("respects focus, composition and repeat for Enter", () => {
    const plain = { composing: false, repeat: false };
    const repeat = { composing: false, repeat: true };
    const composing = { composing: true, repeat: false };
    expect([qfEnter(plain, "control"), qfEnter(repeat, "control"), qfEnter(composing, "control"), qfEnter(composing, "box"),
      qfEnter(repeat, "row"), qfEnter(plain, "box"), qfEnter(plain, "row"), qfEnter(plain, "none")], "[qf/enter]")
      .toEqual(["native", "ignore", "ignore", "ignore", "ignore", "open", "open", "open"]);
  });
  it("reports the phase", () => {
    const idle = qfInit(true);
    const a = type(idle, "dra");
    const b = type(a, "drag");
    const c = answer(b);
    const d = answer(b, { files: RA.files, folders: [] });
    const e = qfReduce(b, { t: "fail", gen: b.gen });
    expect([idle,a,b,c,d,e].map(qfStatus), "[qf/status]")
      .toEqual(["", "Searching…", "Searching…", "2 results", "1 result", "Search failed"]);
  });
  it("groups thousands in the result count", () => {
    const many = { files: Array.from({ length: 1542 }, () => RA.files[0]), folders: [] };
    expect(qfStatus(answer(type(qfInit(false), "dra"), many)), "[qf/status-thousands]").toBe("1,542 results");
  });
  it("distinguishes real pointer movement", () => {
    expect([realMove(null, 1, 2), realMove([1, 2], 1, 2), realMove([1, 2], 2, 2), realMove([1, 2], 1, 3)], "[qf/move-real]")
      .toEqual([false, false, true, true]);
  });
});
