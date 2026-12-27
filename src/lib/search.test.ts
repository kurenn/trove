import { describe, it, expect } from "vitest";
import {
  needsIndex, searchView, searchStatus, cmdkEnter, settleOpens,
  highlightIndex, keepChosen, moveChosen, realMove, type Settled,
} from "./search";

const indexed = (query: string, ids: string[] = ["a"]): Settled => ({ query, by: "index", ids });
const plain = { composing: false, repeat: false };
const composing = { composing: true, repeat: false };
const repeat = { composing: false, repeat: true };

describe("needsIndex", () => {
  it("asks the index only under Tauri and from three characters, counted as code points", () => {
    expect(
      [needsIndex("dragon", true), needsIndex("dragon", false), needsIndex("st", true), needsIndex("🐉a", true), needsIndex("🐉ab", true)],
      "[gate/index]",
    ).toEqual([true, false, false, false, true]);
  });
});

describe("searchView", () => {
  it("is ready when the trimmed text is the settled one, whatever answered it", () => {
    expect(
      [searchView("dra ", indexed("dra")), searchView("dra ", { query: "dra", by: "client" }), searchView("dra ", { query: "dra", by: "fallback" })],
      "[view/states]",
    ).toEqual([
      { key: "dra", listQuery: "dra", listIds: ["a"], pending: false, failed: false },
      { key: "dra", listQuery: "dra", listIds: null, pending: false, failed: false },
      { key: "dra", listQuery: "dra", listIds: null, pending: false, failed: true },
    ]);
  });

  it("is pending while the text has no answer, and keeps the settled list", () => {
    expect(searchView("dragon", indexed("dra")), "[view/pending]")
      .toEqual({ key: "dragon", listQuery: "dra", listIds: ["a"], pending: true, failed: false });
  });

  it("takes the list's text and ids from the settled search, never from the box", () => {
    const settled = indexed("dra", ["a", "b"]);
    const lists = ["", "k", "koi", "dragon "].map((text) => {
      const { listQuery, listIds } = searchView(text, settled);
      return { listQuery, listIds };
    });
    const same = { listQuery: "dra", listIds: ["a", "b"] };
    expect(lists, "[view/list-from-settled]").toEqual([same, same, same, same]);
  });
});

describe("searchStatus", () => {
  it("names the settled text and the count, and marks a fallback", () => {
    const ready = searchView("dragon", indexed("dragon"));
    expect(
      [
        searchStatus(ready, 3), searchStatus(ready, 1), searchStatus(ready, 0),
        searchStatus(searchView("", { query: "", by: "client" }), 4),
        searchStatus(searchView("dragon", { query: "dragon", by: "fallback" }), 2),
      ],
      "[status/settled]",
    ).toEqual([
      "3 results for “dragon”.",
      "1 result for “dragon”.",
      "No matches for “dragon”.",
      "",
      "Search failed. Showing 2 matches by name, tag, creator, collection or folder for “dragon”.",
    ]);
  });

  it("says one thing while pending, whatever the text and the old count", () => {
    const settled = indexed("dra");
    expect(
      [
        searchStatus(searchView("drag", settled), 3), searchStatus(searchView("drag", settled), 12),
        searchStatus(searchView("dragon", settled), 3), searchStatus(searchView("dragon", settled), 12),
        searchStatus(searchView("dra", settled), 3),
      ],
      "[status/pending]",
    ).toEqual(["Searching…", "Searching…", "Searching…", "Searching…", "3 results for “dra”."]);
  });
});

describe("searchStatus with large counts", () => {
  it("groups thousands, and stays singular for one", () => {
    const ready = searchView("dragon", indexed("dragon"));
    const fallback = searchView("dragon", { query: "dragon", by: "fallback" });
    expect(
      [searchStatus(ready, 1542), searchStatus(ready, 1), searchStatus(fallback, 1542), searchStatus(fallback, 1)],
      "[status/thousands]",
    ).toEqual([
      "1,542 results for “dragon”.",
      "1 result for “dragon”.",
      "Search failed. Showing 1,542 matches by name, tag, creator, collection or folder for “dragon”.",
      "Search failed. Showing 1 match by name, tag, creator, collection or folder for “dragon”.",
    ]);
  });
});

describe("cmdkEnter", () => {
  it("leaves a plain Enter on a control to that control", () => {
    expect(
      [cmdkEnter(plain, "control", false, 2), cmdkEnter(plain, "control", true, 2), cmdkEnter(plain, "box", false, 2)],
      "[enter/control-native]",
    ).toEqual(["native", "native", "open"]);
  });

  it("ignores Enter while composing or on key repeat, on any focus", () => {
    expect(
      [
        cmdkEnter(composing, "box", false, 2), cmdkEnter(repeat, "box", false, 2), cmdkEnter(repeat, "row", false, 2),
        cmdkEnter(composing, "control", false, 2), cmdkEnter(repeat, "control", false, 2), cmdkEnter(repeat, "control", true, 2),
        cmdkEnter(plain, "box", false, 2),
      ],
      "[enter/ime-repeat]",
    ).toEqual(["ignore", "ignore", "ignore", "ignore", "ignore", "ignore", "open"]);
  });

  it("waits from the box while pending and opens nothing from elsewhere", () => {
    expect(
      [
        cmdkEnter(plain, "box", true, 2), cmdkEnter(plain, "row", true, 2), cmdkEnter(plain, "none", true, 2),
        cmdkEnter(plain, "box", false, 0), cmdkEnter(plain, "box", false, 2),
      ],
      "[enter/pending]",
    ).toEqual(["wait", "none", "none", "none", "open"]);
  });

  it("lets a settled list open a waiting Enter only when it has an index or client answer with a row", () => {
    const ready = searchView("dra", indexed("dra"));
    expect(
      [
        settleOpens(true, ready, 2),
        settleOpens(false, ready, 2),
        settleOpens(true, searchView("dra", { query: "dra", by: "fallback" }), 2),
        settleOpens(true, ready, 0),
        settleOpens(true, searchView("drag", indexed("dra")), 2),
      ],
      "[wait/settles]",
    ).toEqual([true, false, false, false, false]);
  });
});

describe("selection by key", () => {
  it("highlights the chosen row where it is now, else the first", () => {
    expect(
      [
        highlightIndex(["a", "b", "c"], null), highlightIndex(["a", "b", "c"], "c"), highlightIndex(["a", "c", "b"], "c"),
        highlightIndex(["a", "b"], "c"), highlightIndex([], "c"),
      ],
      "[sel/highlight]",
    ).toEqual([0, 2, 1, 0, -1]);
  });

  it("forgets a chosen row that left the list", () => {
    const stays = keepChosen(["a", "b", "c"], "c");
    const gone = keepChosen(["a", "b"], "c");
    expect([stays, gone, highlightIndex(["a", "b", "c"], gone)], "[sel/forget]").toEqual(["c", null, 0]);
  });

  it("moves one row from the highlighted one and stops at the ends", () => {
    const keys = ["a", "b", "c"];
    expect(
      [moveChosen(keys, "a", 1), moveChosen(keys, "c", 1), moveChosen(keys, "a", -1), moveChosen(keys, null, 1), moveChosen([], "a", 1)],
      "[sel/move]",
    ).toEqual(["b", "c", "a", "b", null]);
  });

  it("counts a pointer move only when the position changed", () => {
    expect(
      [realMove(null, 4, 5), realMove([4, 5], 4, 5), realMove([4, 5], 6, 5), realMove([4, 5], 4, 7)],
      "[move/real]",
    ).toEqual([false, false, true, true]);
  });
});
