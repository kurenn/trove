/* search.ts — the rules of the main window's search, as pure functions.

   A list on screen is computed from a settled search: one record holding a text
   and the answer to that text. The text in the box is a separate field, and while
   the two differ the list is pending: it stays, dimmed, and opens nothing. */

import { fmtNum } from "./format";

export type Settled =
  | { query: string; by: "client" }                // client filter answers it: mock, under 3 characters, empty
  | { query: string; by: "index"; ids: string[] }  // the backend's ranked ids for exactly `query`
  | { query: string; by: "fallback" };             // the backend failed and `query` has no index answer

export const searchKey = (text: string): string => text.trim();            // the backend trims too
/** The backend counts characters, not UTF-16 units, and answers fewer than three
    with an empty list, which would read as "no matches". */
export const needsIndex = (key: string, live: boolean): boolean => live && [...key].length >= 3;

export interface SearchView { key: string; listQuery: string; listIds: string[] | null; pending: boolean; failed: boolean }

export function searchView(text: string, settled: Settled): SearchView {
  const key = searchKey(text);
  return {
    key,
    listQuery: settled.query,
    listIds: settled.by === "index" ? settled.ids : null,
    pending: key !== settled.query,
    failed: settled.by === "fallback",
  };
}

/** The one status line of a surface. While pending it is the same whatever was
    typed, so a screen reader hears it once per burst of typing. */
export function searchStatus(view: SearchView, count: number): string {
  if (view.pending) return "Searching…";
  const q = view.listQuery;
  if (q === "") return "";
  if (view.failed) return `Search failed. Showing ${fmtNum(count)} ${count === 1 ? "match" : "matches"} by name, tag, creator, collection or folder for “${q}”.`;
  if (count === 0) return `No matches for “${q}”.`;
  return `${fmtNum(count)} ${count === 1 ? "result" : "results"} for “${q}”.`;
}

export type KeyFocus = "box" | "row" | "control" | "none";
export type CmdkEnter = "native" | "ignore" | "open" | "wait" | "none";

export function cmdkEnter(k: { composing: boolean; repeat: boolean }, focus: KeyFocus, pending: boolean, rows: number): CmdkEnter {
  // First, so a held Enter cannot press a focused button over and over.
  if (k.composing || k.repeat) return "ignore";
  if (focus === "control") return "native";
  // Only the text box waits: a focused row belongs to the old text.
  if (pending) return focus === "box" ? "wait" : "none";
  return rows > 0 ? "open" : "none";
}

/** Whether a list that has just settled opens its first row for a waiting Enter.
    A fallback list does not: it is not the answer that was waited for. */
export function settleOpens(open: boolean, view: SearchView, rows: number): boolean {
  return open && !view.pending && !view.failed && rows > 0;
}

export function highlightIndex(keys: string[], chosen: string | null): number {
  if (!keys.length) return -1;
  return Math.max(0, chosen === null ? 0 : keys.indexOf(chosen));
}

/** A chosen row that left the list is forgotten, so it is not highlighted again
    if it comes back. */
export function keepChosen(keys: string[], chosen: string | null): string | null {
  return chosen !== null && keys.includes(chosen) ? chosen : null;
}

export function moveChosen(keys: string[], chosen: string | null, delta: 1 | -1): string | null {
  const at = highlightIndex(keys, chosen);
  if (at < 0) return null;
  return keys[Math.min(keys.length - 1, Math.max(0, at + delta))];
}

/** A pointer event counts as a move only when the position differs from the last
    one seen: rows that appear under a resting pointer must not take the highlight. */
export function realMove(last: readonly [number, number] | null, x: number, y: number): boolean {
  return last !== null && (last[0] !== x || last[1] !== y);
}

/** Hides a status line from sight only; screen readers still announce it. */
export const SR_ONLY: { readonly [k: string]: string | number } = {
  position: "absolute", width: 1, height: 1, margin: -1, padding: 0,
  overflow: "hidden", clip: "rect(0 0 0 0)", whiteSpace: "nowrap", border: 0,
};
