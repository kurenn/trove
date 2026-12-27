/* quickfind.ts — pure Quick Find state and input rules, testable without a DOM.
   Generations distinguish each request; only qfTarget yields a row to act on. */

import type { QuickFile, QuickFolder, QuickResults } from "../data/types";
import { fmtNum } from "./format";

export type QfRow = { k: "file"; item: QuickFile } | { k: "folder"; item: QuickFolder };
export interface QfState {
  query: string;
  /** Identifies the current request, even when the text returns to an earlier value. */
  gen: number;
  /** A hidden launcher must not search. */
  asleep: boolean;
  failed: boolean;
  sel: number;
  answer: {
    /** Generation that produced the displayed results. */
    gen: number;
    /** Text that produced the displayed results, for their labels and highlights. */
    query: string;
    results: QuickResults;
  } | null;
}
export type QfEvent =
  | { t: "type"; query: string }
  | { t: "hide" }
  | { t: "show" }
  | { t: "answer"; gen: number; results: QuickResults }
  | { t: "fail"; gen: number }
  | { t: "move"; delta: 1 | -1 }
  | { t: "select"; index: number };
export type KeyFocus = "box" | "row" | "control" | "none";

export function qfInit(asleep: boolean, query = ""): QfState {
  return { query, gen: 0, asleep, failed: false, sel: 0, answer: null };
}
export function qfReduce(s: QfState, e: QfEvent): QfState {
  // Returning the same state makes a late answer or failure a complete no-op.
  if ((e.t === "answer" || e.t === "fail") && e.gen !== s.gen) return s;
  switch (e.t) {
    // Keep the old answer visible while the new generation is pending.
    case "type": return e.query === s.query ? s : { ...s, query: e.query, gen: s.gen + 1, asleep: false, failed: false, sel: 0 };
    // Sleep prevents the hidden launcher from issuing a new empty search.
    case "hide": return { ...s, query: "", gen: s.gen + 1, asleep: true, failed: false, sel: 0, answer: null };
    case "show": return { ...s, query: "", gen: s.gen + 1, asleep: false, failed: false, sel: 0, answer: null };
    case "answer": return { ...s, failed: false, sel: 0, answer: { gen: e.gen, query: s.query, results: e.results } };
    case "fail": return { ...s, failed: true, answer: null };
    case "move":
    case "select": {
      if (qfPhase(s) !== "ready") return s;
      const count = qfRows(s).length;
      const index = e.t === "move" ? s.sel + e.delta : e.index;
      return { ...s, sel: Math.max(0, Math.min(count - 1, index)) };
    }
  }
}
export function qfPhase(s: QfState): "idle" | "pending" | "ready" | "failed" {
  if (s.asleep) return "idle";
  if (s.failed) return "failed";
  return s.answer?.gen === s.gen ? "ready" : "pending";
}
export function qfShouldAsk(s: QfState): boolean { return !s.asleep; }
export function qfRows(s: QfState): QfRow[] {
  return s.answer ? [
    ...s.answer.results.files.map(item => ({ k: "file" as const, item })),
    ...s.answer.results.folders.map(item => ({ k: "folder" as const, item })),
  ] : [];
}
export function qfTarget(s: QfState, index = s.sel): QfRow | null {
  return qfPhase(s) === "ready" ? qfRows(s)[index] ?? null : null;
}
export function qfStatus(s: QfState): string {
  const phase = qfPhase(s);
  if (phase === "idle") return "";
  if (phase === "pending") return "Searching…";
  if (phase === "failed") return "Search failed";
  const count = qfRows(s).length;
  return `${fmtNum(count)} result${count === 1 ? "" : "s"}`;
}
export function qfEnter(k: { composing: boolean; repeat: boolean }, focus: KeyFocus): "native" | "ignore" | "open" {
  if (k.composing || k.repeat) return "ignore";
  if (focus === "control") return "native";
  return "open";
}
export function realMove(last: readonly [number, number] | null, x: number, y: number): boolean {
  // A resting pointer must not change selection when rows render underneath it.
  return last !== null && (last[0] !== x || last[1] !== y);
}
