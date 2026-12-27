/* SearchModal.tsx — ⌘K command palette over a dimmed backdrop. */

import { useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { Icon, Tag, Avatar } from "./Icons";
import { Thumb } from "../three/Viewer";
import { useDataset, applyFilters, creatorById, nModels } from "../data/dataset";
import { DEFAULT_FILTERS } from "../data/types";
import { useApp } from "../lib/store";
import {
  searchView, searchStatus, cmdkEnter, settleOpens, highlightIndex, keepChosen,
  moveChosen, realMove, SR_ONLY, type KeyFocus,
} from "../lib/search";
import { fmtNum } from "../lib/format";
import type { Model, Creator, Collection } from "../data/types";

type FlatItem =
  | { k: "model"; item: Model }
  | { k: "creator"; item: Creator }
  | { k: "collection"; item: Collection };

const rowKey = (k: FlatItem["k"], id: string) => `${k}:${id}`;

export function SearchModal() {
  const open = useApp((s) => s.searchOpen);
  const query = useApp((s) => s.query);
  const settled = useApp((s) => s.settled);
  const setQuery = useApp((s) => s.setQuery);
  const setSearchOpen = useApp((s) => s.setSearchOpen);
  const nav = useApp((s) => s.nav);
  const S = useDataset();
  const view = searchView(query, settled);
  /** An Enter pressed while pending, waiting for the answer to the text in the
      box. Any other key, a change to the text, a pointer press, a loss of focus or closing drops it. */
  const waitRef = useRef(false);
  const onClose = () => { waitRef.current = false; setSearchOpen(false); };

  const inputRef = useRef<HTMLInputElement>(null);
  const panelRef = useRef<HTMLDivElement>(null);
  const listRef = useRef<HTMLDivElement>(null);
  /** Counts arrow presses. Only they scroll to the highlight, so a hover, a press
      or a refresh never moves the list. */
  const [arrowed, setArrowed] = useState(0);
  /** Last pointer position seen while open, for telling a real move apart. */
  const pointerRef = useRef<[number, number] | null>(null);
  /** Key of the row the user chose, or null for the first row. */
  const [chosen, setChosen] = useState<string | null>(null);
  // Everything listed answers the settled text, never the text in the box.
  const q = view.listQuery.toLowerCase();

  const results = useMemo(() => (open ? applyFilters(S.MODELS, view.listQuery, DEFAULT_FILTERS, view.listIds).slice(0, 7) : []), [open, S.MODELS, settled]);
  const creators = q ? S.CREATORS.filter((c) => c.name.toLowerCase().includes(q)).slice(0, 3) : [];
  const collections = q ? S.COLLECTIONS.filter((c) => c.name.toLowerCase().includes(q)).slice(0, 2) : [];
  const flat: FlatItem[] = [
    ...results.map((m): FlatItem => ({ k: "model", item: m })),
    ...creators.map((c): FlatItem => ({ k: "creator", item: c })),
    ...collections.map((c): FlatItem => ({ k: "collection", item: c })),
  ];
  const keys = flat.map((x) => rowKey(x.k, x.item.id));
  const highlighted: string | null = keys[highlightIndex(keys, chosen)] ?? null;
  const suggestions = ["support-free", "articulated", "vase-mode", "functional", "low-poly"];

  const go = (x: FlatItem) => {
    if (x.k === "model") nav({ name: "model", id: x.item.id });
    else if (x.k === "creator") nav({ name: "creator", id: x.item.id });
    else nav({ name: "collection", id: x.item.id });
    onClose();
  };

  /** The only way this palette changes the text. */
  const type = (text: string) => {
    waitRef.current = false;
    setChosen(null);
    setQuery(text);
  };
  // A pending list answers an older text: it opens nothing.
  const openRow = (x: FlatItem) => { if (!view.pending) go(x); };

  // The window listeners are bound once per opening and read state no newer than the rows shown.
  const shown = useRef({ view, flat, keys, highlighted });
  // Publish after commit so a key cannot act on a list not yet on screen.
  useLayoutEffect(() => { shown.current = { view, flat, keys, highlighted }; });

  useEffect(() => {
    if (open) { setChosen(null); const t = setTimeout(() => inputRef.current?.focus(), 40); return () => clearTimeout(t); }
  }, [open]);
  useEffect(() => {
    if (!open) return;
    pointerRef.current = null;
    const rowOf = (t: EventTarget | null) => {
      const row = t instanceof Element ? t.closest<HTMLElement>("[data-row]") : null;
      return row && panelRef.current?.contains(row) ? row : null;
    };
    const disarm = () => { waitRef.current = false; };
    // Hover selects on real movement only, not when a row appears under the pointer.
    const onMove = (e: PointerEvent) => {
      const moved = realMove(pointerRef.current, e.clientX, e.clientY);
      pointerRef.current = [e.clientX, e.clientY];
      if (!moved || shown.current.view.pending) return;
      const key = rowOf(e.target)?.dataset.row;
      if (key) setChosen(key);
    };
    const onEnter = (e: KeyboardEvent) => {
      const { view, flat, keys, highlighted } = shown.current;
      const row = rowOf(e.target);
      const focus: KeyFocus =
        e.target === inputRef.current ? "box"
        : row ? "row"
        : e.target instanceof Element && e.target.closest("button, a, input, select, textarea") ? "control"
        : "none";
      const does = cmdkEnter({ composing: e.isComposing || e.keyCode === 229, repeat: e.repeat }, focus, view.pending, flat.length);
      if (does === "native") return;
      // An ignored Enter in the box is left to the browser: an input method may
      // need it. Anywhere else it must not press the focused row or button.
      if (does !== "ignore" || focus !== "box") e.preventDefault();
      if (does === "wait") waitRef.current = true;
      else if (does === "open") {
        const x = flat[keys.indexOf(row?.dataset.row ?? highlighted ?? "")];
        if (x) go(x);
      }
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== "Enter") disarm();
      if (e.key === "Escape") onClose();
      else if (e.key === "ArrowDown" || e.key === "ArrowUp") {
        e.preventDefault();
        const { view, keys, highlighted } = shown.current;
        if (!view.pending) {
          setChosen(moveChosen(keys, highlighted, e.key === "ArrowDown" ? 1 : -1));
          setArrowed((n) => n + 1);
        }
      }
      else if (e.key === "Enter") onEnter(e);
    };
    window.addEventListener("pointermove", onMove, true);
    window.addEventListener("keydown", onKey);
    window.addEventListener("pointerdown", disarm, true);
    window.addEventListener("blur", disarm);
    return () => {
      window.removeEventListener("pointermove", onMove, true);
      window.removeEventListener("keydown", onKey);
      window.removeEventListener("pointerdown", disarm, true);
      window.removeEventListener("blur", disarm);
    };
  }, [open]);
  // A waiting Enter opens the first row of the answer to the text it was pressed on.
  useEffect(() => {
    if (!waitRef.current || view.pending) return;
    waitRef.current = false;
    if (settleOpens(open, view, flat.length)) go(flat[0]);
  }, [settled]);
  // Forget a chosen row that left the list.
  useEffect(() => { setChosen((c) => keepChosen(keys, c)); }, [keys.join("\n")]);
  // A focused row and the highlight agree: when they would differ (an arrow, a
  // pointer move, a list that settles), focus goes back to the text box.
  useLayoutEffect(() => {
    if (view.pending) return;
    const el = document.activeElement;
    if (!(el instanceof HTMLElement) || !el.dataset.row || !panelRef.current?.contains(el)) return;
    if (el.dataset.row !== highlighted) inputRef.current?.focus({ preventScroll: true });
  }, [highlighted, view.pending]);
  // An answer to new text starts at the top. A refresh for the same text stays put.
  useLayoutEffect(() => { if (listRef.current) listRef.current.scrollTop = 0; }, [view.listQuery]);
  // After an arrow, show the highlighted row; with the first one, the heading above it too.
  useLayoutEffect(() => {
    const list = listRef.current;
    const row = list?.querySelector<HTMLElement>(".cmdk-row.active");
    if (!list || !row) return;
    if (row === list.querySelector(".cmdk-row")) list.scrollTop = 0;
    else row.scrollIntoView({ block: "nearest" });
  }, [arrowed]);

  if (!open) return null;
  const seeAll = () => { nav({ name: "search" }); onClose(); };
  /** What a result row needs to take part in the selection. */
  const rowProps = (x: FlatItem) => {
    const key = rowKey(x.k, x.item.id);
    return {
      "data-row": key,
      className: "cmdk-row" + (key === highlighted ? " active" : ""),
      onFocus: () => { if (!view.pending) setChosen(key); },
      onClick: () => openRow(x),
    };
  };

  return (
    <div className="cmdk-scrim" onMouseDown={onClose}>
      <div ref={panelRef} className="cmdk fade-in" onMouseDown={(e) => e.stopPropagation()}>
        <div className="cmdk-input-row">
          <Icon name="search" size={20} style={{ color: "var(--ink-3)" }} />
          <input ref={inputRef} className="cmdk-input" placeholder="Search models, tags, creators…" value={query} onChange={(e) => type(e.target.value)} onBlur={() => { waitRef.current = false; }} />
          {query && <button className="btn btn-icon btn-sm" onClick={() => type("")}><Icon name="x" size={16} /></button>}
        </div>

        <div role="status" style={view.failed && !view.pending ? { padding: "10px 18px 0", fontSize: 13, fontWeight: 600 } : SR_ONLY}>
          {searchStatus(view, flat.length)}
        </div>

        <div ref={listRef} className="cmdk-results" aria-busy={view.pending} style={{ opacity: view.pending ? 0.55 : 1, transition: "opacity 120ms" }}>
          {!q && (
            <div className="cmdk-suggest">
              <span className="faint" style={{ fontSize: 12.5, fontWeight: 600 }}>Try a tag</span>
              <div style={{ display: "flex", flexWrap: "wrap", gap: 7, marginTop: 8 }}>
                {suggestions.map((s) => <Tag key={s} onClick={() => type(s)}>{s}</Tag>)}
              </div>
            </div>
          )}
          {results.length > 0 && <div className="cmdk-section">Models</div>}
          {results.map((m) => (
            <button key={m.id} {...rowProps({ k: "model", item: m })}>
              <Thumb geometry={m.geometry} color={m.color} thumb={m.thumb} className="cmdk-thumb" />
              <div style={{ flex: 1, minWidth: 0, textAlign: "left" }}>
                <div className="list-name" style={{ fontSize: 14 }}>{m.name}</div>
                <div className="list-sub">{creatorById(m.creator)?.name ?? "Unknown"} · {m.tags.slice(0, 3).join(", ")}</div>
              </div>
              {m.parts.length > 1 && <span className="card-tag-mini">{fmtNum(m.parts.length)} parts</span>}
              <Icon name="arrowRight" size={16} style={{ color: "var(--ink-3)" }} />
            </button>
          ))}
          {creators.length > 0 && <div className="cmdk-section">Creators</div>}
          {creators.map((c) => (
            <button key={c.id} {...rowProps({ k: "creator", item: c })}>
              <Avatar name={c.name} tone={c.tone} size={34} />
              <div style={{ flex: 1, textAlign: "left" }}><div className="list-name" style={{ fontSize: 14 }}>{c.name}</div><div className="list-sub">{nModels(c.models)}</div></div>
            </button>
          ))}
          {collections.length > 0 && <div className="cmdk-section">Collections</div>}
          {collections.map((c) => (
            <button key={c.id} {...rowProps({ k: "collection", item: c })}>
              <span style={{ width: 34, height: 34, borderRadius: 9, background: c.tone, display: "flex", alignItems: "center", justifyContent: "center", color: "#fff", flexShrink: 0 }}><Icon name="layers" size={17} /></span>
              <div style={{ flex: 1, textAlign: "left" }}><div className="list-name" style={{ fontSize: 14 }}>{c.name}</div><div className="list-sub">{nModels(c.count ?? 0)}</div></div>
            </button>
          ))}
          {q && flat.length === 0 && (
            <div className="cmdk-empty"><Icon name="search" size={30} style={{ opacity: 0.4 }} /><p style={{ marginTop: 10, fontWeight: 600 }}>No matches for “{view.listQuery}”</p></div>
          )}
        </div>

        <div className="cmdk-foot">
          <span className="faint"><kbd>↑</kbd><kbd>↓</kbd> navigate <kbd>↵</kbd> open <kbd>esc</kbd> close</span>
          <button className="cmdk-all" onClick={seeAll}>Advanced search <Icon name="arrowRight" size={14} /></button>
        </div>
      </div>
    </div>
  );
}
