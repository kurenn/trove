/* Launcher.tsx — Trove Quick Find: the global, frosted-glass launcher rendered
   in its own transparent always-on-top window. Searches the real index via the
   quick_search command, with a live preview and real file actions. */

import { useEffect, useLayoutEffect, useReducer, useRef, useState } from "react";
import { Icon, TroveMark } from "./components/Icons";
import { Thumb } from "./three/Viewer";
import { useApp, inkFor } from "./lib/store";
import { api, isTauri, openPath, revealInManager, copyText, loadConvert } from "./lib/tauri";
import { MOCK_DATASET } from "./data/mock";
import type { QuickFile, QuickFolder, QuickResults, GeometryKey } from "./data/types";
import { qfInit, qfReduce, qfPhase, qfShouldAsk, qfRows, qfTarget, qfStatus, qfEnter, realMove } from "./lib/quickfind";
import type { QfEvent, QfRow, KeyFocus } from "./lib/quickfind";
import { fmtNum } from "./lib/format";

const fmtSize = (b: number) => (b >= 1e6 ? (b / 1e6).toFixed(1).replace(/^\d+/, (i) => fmtNum(+i)) + " MB" : fmtNum(Math.round(b / 1e3)) + " KB");

/** Browser-dev mock of quick_search over MOCK_DATASET (so the launcher previews
    without a Tauri backend). The real path uses the quick_search command. */
function mockQuickSearch(query: string): QuickResults {
  const q = query.trim().toLowerCase();
  const S = MOCK_DATASET;
  const allFiles: QuickFile[] = S.MODELS.flatMap((m) =>
    m.files.map((f) => ({
      name: f.name, type: f.type, size: f.size,
      path: `${m.folder}/${f.name}`, modelId: m.id, modelName: m.name,
      color: m.color, geometry: m.geometry, thumb: m.thumb,
    })));
  const toFolder = (m: typeof S.MODELS[number]): QuickFolder => ({
    id: m.id, name: m.name, color: m.color, geometry: m.geometry, thumb: m.thumb,
    folder: m.folder, files: m.files.length,
    fileTypes: [...new Set(m.files.map((f) => f.type))], tags: m.tags,
  });
  if (!q) {
    return {
      files: allFiles.filter((f) => f.type === "stl").slice(0, 4),
      folders: S.MODELS.slice(0, 3).map(toFolder),
    };
  }
  const files = allFiles.filter((f) => f.name.toLowerCase().includes(q))
    .sort((a, b) => Number(b.name.toLowerCase().startsWith(q)) - Number(a.name.toLowerCase().startsWith(q)) || Number(b.type === "stl") - Number(a.type === "stl"))
    .slice(0, 7);
  const folders = S.MODELS.filter((m) => m.name.toLowerCase().includes(q) || m.tags.some((t) => t.includes(q))).slice(0, 5).map(toFolder);
  return { files, folders };
}

function HL({ text, q }: { text: string; q: string }) {
  if (!q) return <>{text}</>;
  const i = text.toLowerCase().indexOf(q);
  if (i < 0) return <>{text}</>;
  return <>{text.slice(0, i)}<span className="lz-hl">{text.slice(i, i + q.length)}</span>{text.slice(i + q.length)}</>;
}

function quickSearch(q: string): Promise<QuickResults> {
  return isTauri ? api.quickSearch(q) : Promise.resolve().then(() => mockQuickSearch(q));
}

type Action = "open" | "reveal" | "copy";
function sink(kind: Action, path: string): Promise<unknown> {
  // Open the folder itself (show its contents) — NOT revealItemInDir, which
  // would select it inside its parent (looks like "opens the parent folder").
  if (kind === "open") return openPath(path);
  if (kind === "reveal") return revealInManager(path);
  return copyText(path);
}
function hideWindow() {
  if (isTauri) void api.hideLauncher().catch(console.error);
}
const rowKey = (row: QfRow) => row.k === "file" ? `file:${row.item.path}` : `folder:${row.item.id}`;

export function Launcher() {
  const dark = useApp((s) => s.tweaks.dark);
  const accent = useApp((s) => s.tweaks.accent);

  const [state, dispatch] = useReducer(qfReduce, undefined, () => qfInit(isTauri,
    import.meta.env.DEV ? new URLSearchParams(window.location.search).get("q") || "" : ""));
  const [toast, setToast] = useState<string | null>(null);
  const [open, setOpen] = useState(true);
  const inputRef = useRef<HTMLInputElement>(null);
  const panelRef = useRef<HTMLDivElement>(null);
  const listRef = useRef<HTMLDivElement>(null);
  /** Counts arrow presses. Only they scroll to the highlight, so a hover or a
      press never moves the list. */
  const [arrowed, setArrowed] = useState(0);
  const convRef = useRef<((p: string) => string) | null>(null);
  const stateRef = useRef(state);
  // Publish after commit so a key cannot act on a list not yet on screen.
  useLayoutEffect(() => { stateRef.current = state; });
  const pointerRef = useRef<readonly [number, number] | null>(null);
  // Handlers read the last committed state, so a second action could still find
  // the same target before a hide commits. Locked until the next show or typing.
  const actionLock = useRef(false);
  const send = (event: QfEvent) => {
    // New visibility sessions need a fresh pointer sample; waking permits actions again.
    if (event.t === "hide" || event.t === "show") pointerRef.current = null;
    if (event.t === "hide") actionLock.current = true;
    if (event.t === "show" || event.t === "type") actionLock.current = false;
    dispatch(event);
  };
  const phase = qfPhase(state);
  const flat = qfRows(state);
  const results = state.answer?.results ?? { files: [], folders: [] };
  const cur = flat[state.sel] ?? null;
  const selectedKey = cur ? rowKey(cur) : null;
  const query = state.query;
  const answerQuery = state.answer?.query ?? "";
  const q = answerQuery.trim().toLowerCase();
  const sel = state.sel;
  const skin = dark ? "dark" : "warm";

  // Mark the window transparent (no data-theme → no opaque var(--bg) body fill;
   // the launcher gets its colors from the glass skin, not the app theme).
  useEffect(() => {
    document.documentElement.classList.add("lz-window");
    loadConvert().then((c) => { convRef.current = c; });
    const t = requestAnimationFrame(() => setOpen(true));
    return () => cancelAnimationFrame(t);
  }, []);

  // Each request is stamped with its generation; the reducer drops any other.
  useEffect(() => {
    if (!qfShouldAsk(state)) return;
    const { gen, query } = state;
    const t = setTimeout(() => {
      quickSearch(query).then(
        (results) => dispatch({ t: "answer", gen, results }),
        (error) => { console.error(error); dispatch({ t: "fail", gen }); },
      );
    }, query ? 70 : 0);
    return () => clearTimeout(t);
  }, [state.gen]);

  const showToast = (msg: string) => { setToast(msg); window.clearTimeout((window as any).__lzT); (window as any).__lzT = window.setTimeout(() => setToast(null), 1800); };
  const dismiss = () => { send({ t: "hide" }); hideWindow(); };
  const act = (kind: Action, index?: number) => {
    if (actionLock.current) return;
    const target = qfTarget(stateRef.current, index);
    if (!target) return;
    const path = target.k === "file" ? target.item.path : target.item.folder;
    if (!path) return;
    // Invalidate before opening another app, and hide without waiting for the OS.
    if (kind !== "copy") send({ t: "hide" });
    const result = sink(kind, path);
    if (kind !== "copy") hideWindow();
    void result.then(() => { if (kind === "copy") showToast("Path copied"); }, console.error);
  };

  useEffect(() => {
    inputRef.current?.focus();
    if (!isTauri) return;
    let disposed = false;
    let un: (() => void) | undefined;
    let unFocus: (() => void) | undefined;
    import("@tauri-apps/api/event").then(({ listen }) =>
      listen("launcher-show", () => { send({ t: "show" }); setTimeout(() => inputRef.current?.focus(), 30); })
        .then((fn) => { if (disposed) fn(); else un = fn; })
    );
    import("@tauri-apps/api/window").then(({ getCurrentWindow }) => {
      getCurrentWindow().onFocusChanged(({ payload: focused }) => { if (!focused) dismiss(); })
        .then((fn) => { if (disposed) fn(); else unFocus = fn; });
    });
    return () => { disposed = true; un?.(); unFocus?.(); };
  }, []);

  useLayoutEffect(() => {
    if (phase !== "ready") return;
    const active = document.activeElement;
    const row = active instanceof Element ? active.closest<HTMLElement>("[data-row]") : null;
    if (row && panelRef.current?.contains(row) && row.dataset.row !== selectedKey) inputRef.current?.focus({ preventScroll: true });
  }, [selectedKey, phase === "ready"]);

  // An answer to new text starts at the top.
  useLayoutEffect(() => { if (listRef.current) listRef.current.scrollTop = 0; }, [state.answer?.gen]);
  // After an arrow, show the highlighted row; with the first one, the heading above it too.
  useLayoutEffect(() => {
    const list = listRef.current;
    const row = list?.querySelector<HTMLElement>(".lz-row.active");
    if (!list || !row) return;
    if (row === list.querySelector(".lz-row")) list.scrollTop = 0;
    else row.scrollIntoView({ block: "nearest" });
  }, [arrowed]);

  useEffect(() => {
    const onPointer = (e: PointerEvent) => {
      const moved = realMove(pointerRef.current, e.clientX, e.clientY);
      pointerRef.current = [e.clientX, e.clientY];
      if (!moved || qfPhase(stateRef.current) !== "ready") return;
      const row = e.target instanceof Element ? e.target.closest<HTMLElement>("[data-row]") : null;
      if (!row || !panelRef.current?.contains(row)) return;
      const index = qfRows(stateRef.current).findIndex((item) => rowKey(item) === row.dataset.row);
      if (index >= 0) dispatch({ t: "select", index });
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") { e.preventDefault(); dismiss(); }
      else if (e.key === "ArrowDown" || e.key === "ArrowUp") {
        e.preventDefault();
        dispatch({ t: "move", delta: e.key === "ArrowDown" ? 1 : -1 });
        // While pending the highlight does not move, so the list must not either.
        if (qfPhase(stateRef.current) === "ready") setArrowed((n) => n + 1);
      }
      else if (e.key === "Enter") {
        const target = e.target instanceof Element ? e.target : null;
        const row = target?.closest<HTMLElement>("[data-row]");
        const inRow = row && panelRef.current?.contains(row);
        const focus: KeyFocus = target === inputRef.current ? "box" : inRow ? "row"
          : target?.closest("button, a, input, select, textarea") ? "control" : "none";
        const rule = qfEnter({ composing: e.isComposing || e.keyCode === 229, repeat: e.repeat }, focus);
        if (rule === "native") return;
        if (rule === "ignore") { if (focus !== "box") e.preventDefault(); return; }
        e.preventDefault();
        const index = inRow ? qfRows(stateRef.current).findIndex((item) => rowKey(item) === row.dataset.row) : undefined;
        act("open", index);
      }
    };
    window.addEventListener("pointermove", onPointer, true);
    window.addEventListener("keydown", onKey);
    return () => { window.removeEventListener("pointermove", onPointer, true); window.removeEventListener("keydown", onKey); };
  }, []);

  const thumbUrl = (raw?: string) => (raw && convRef.current ? convRef.current(raw) : undefined);

  let idx = -1;
  const showingFiles = results.files.length > 0;
  const showingFolders = results.folders.length > 0;

  return (
    <div className={"lz lz-standalone" + (open ? " open" : "")} data-skin={skin}
         style={{ ["--accent" as any]: accent, ["--accent-ink" as any]: inkFor(accent) }}>
      {/* dim + blur the real desktop behind the transparent overlay; click = dismiss */}
      <div className="lz-scrim" onMouseDown={dismiss} />
      <div className="lz-wrap">
      <div className="lz-panel" ref={panelRef} onMouseDown={(e) => e.stopPropagation()}>
        <div className="lz-search">
          <Icon name="search" size={24} className="mag" />
          <input ref={inputRef} className="lz-input" value={query} onChange={(e) => send({ t: "type", query: e.target.value })}
                 placeholder="Search your library — files, folders, tags" aria-label="Quick find" />
          <span className="lz-esc">esc</span>
        </div>

        <div className="lz-body" aria-busy={phase === "pending"}
             style={{ opacity: phase === "pending" ? 0.55 : 1, transition: `opacity 120ms ${phase === "pending" ? "150ms" : "0ms"}` }}>
          {/* Rows are out of the tab order, so the scroller must not take the Tab meant for the buttons. */}
          <div ref={listRef} className="lz-results" tabIndex={-1}>
            {phase === "failed" ? (
              <div className="lz-noresult"><p>Search failed. Change the text to try again.</p></div>
            ) : flat.length === 0 && ((state.answer && q) || !query) && (
              <div className="lz-noresult"><Icon name="search" size={28} style={{ opacity: 0.4 }} />
                <p style={{ marginTop: 10, fontWeight: 600 }}>
                  {state.answer && q ? `No matches for “${answerQuery}”` : "Start typing to search"}</p>
              </div>
            )}
            {showingFiles && <div className="lz-sect">{q ? "Files" : "Recent STL files"}</div>}
            {results.files.map((x) => { idx++; const i = idx; return (
              <button key={x.path} data-row={`file:${x.path}`} tabIndex={-1} className={"lz-row" + (i === sel ? " active" : "")}
                      onFocus={() => dispatch({ t: "select", index: i })} onClick={() => dispatch({ t: "select", index: i })}
                      onDoubleClick={() => act("open", i)}>
                <span className="lz-ftype" style={{ background: x.color }}>{x.type}</span>
                <span className="grow">
                  <div className="nm mono"><HL text={x.name} q={q} /></div>
                  <div className="sub"><Icon name="folder" size={12} style={{ opacity: 0.6 }} /> {x.modelName} · {fmtSize(x.size)}</div>
                </span>
              </button>
            ); })}
            {showingFolders && <div className="lz-sect">Folders</div>}
            {results.folders.map((m) => { idx++; const i = idx; return (
              <button key={m.id} data-row={`folder:${m.id}`} tabIndex={-1} className={"lz-row" + (i === sel ? " active" : "")}
                      onFocus={() => dispatch({ t: "select", index: i })} onClick={() => dispatch({ t: "select", index: i })}
                      onDoubleClick={() => act("open", i)}>
                <span className="lz-folder-ico" style={{ background: m.color }}><Icon name="folder" size={19} /></span>
                <span className="grow">
                  <div className="nm"><HL text={m.name} q={q} /></div>
                  <div className="sub">{fmtNum(m.files)} file{m.files === 1 ? "" : "s"}{m.tags.length ? " · " + m.tags.slice(0, 2).join(", ") : ""}</div>
                </span>
                <Icon name="chevronRight" size={16} style={{ opacity: 0.4 }} />
              </button>
            ); })}
          </div>

          <div className="lz-preview">
            {cur ? (
              cur.k === "file" ? (
                <>
                  <div className="lz-pv-thumb" style={{ background: `radial-gradient(120% 100% at 50% 18%, ${cur.item.color}33, ${cur.item.color}11)` }}>
                    <Thumb geometry={cur.item.geometry as GeometryKey} color={cur.item.color} thumb={thumbUrl(cur.item.thumb)} real={isTauri} />
                    <span className="lz-pv-badge">{cur.item.type}</span>
                  </div>
                  <div className="lz-pv-name"><HL text={cur.item.name} q={q} /></div>
                  <div className="lz-pv-path"><Icon name="folder" size={13} style={{ opacity: 0.6 }} /> {cur.item.path}</div>
                  <div className="lz-pv-meta">
                    <div><div className="k">Type</div><div className="v">{cur.item.type.toUpperCase()}</div></div>
                    <div><div className="k">Size</div><div className="v">{fmtSize(cur.item.size)}</div></div>
                    <div style={{ gridColumn: "1 / -1" }}><div className="k">Folder</div><div className="v" style={{ fontSize: 12 }}>{cur.item.modelName}</div></div>
                  </div>
                  <div className="lz-pv-spacer" />
                  <div className="lz-actions" key="actions">
                    <button key="open" className="lz-btn primary" onClick={() => act("open")}><Icon name="printer" size={16} /> Open</button>
                    <button key="reveal" className="lz-btn lz-iconbtn" title="Reveal in folder" onClick={() => act("reveal")}>
                      <Icon name="folder" size={16} /></button>
                    <button key="copy" className="lz-btn lz-iconbtn" title="Copy path" onClick={() => act("copy")}><Icon name="link" size={16} /></button>
                  </div>
                </>
              ) : (
                <>
                  <div className="lz-pv-thumb" style={{ background: `radial-gradient(120% 100% at 50% 18%, ${cur.item.color}33, ${cur.item.color}11)` }}>
                    <Thumb geometry={cur.item.geometry as GeometryKey} color={cur.item.color} thumb={thumbUrl(cur.item.thumb)} real={isTauri} />
                    <span className="lz-pv-badge">{fmtNum(cur.item.files)} files</span>
                  </div>
                  <div className="lz-pv-name" style={{ fontFamily: "var(--font-display)" }}><HL text={cur.item.name} q={q} /></div>
                  <div className="lz-pv-path"><Icon name="folder" size={13} style={{ opacity: 0.6 }} /> {cur.item.folder}</div>
                  <div className="lz-pv-meta">
                    <div><div className="k">Files</div><div className="v">{cur.item.fileTypes.join(", ").toUpperCase()}</div></div>
                    <div><div className="k">Count</div><div className="v">{fmtNum(cur.item.files)}</div></div>
                  </div>
                  {cur.item.tags.length > 0 && (
                    <div className="lz-pv-tags">{cur.item.tags.slice(0, 5).map((tg) => <span key={tg} className="lz-pv-tag">{tg}</span>)}</div>
                  )}
                  <div className="lz-pv-spacer" />
                  <div className="lz-actions" key="actions">
                    <button key="open" className="lz-btn primary" onClick={() => act("open")}><Icon name="folder" size={16} /> Open folder</button>
                    <button key="copy" className="lz-btn lz-iconbtn" title="Copy path" onClick={() => act("copy")}><Icon name="link" size={16} /></button>
                  </div>
                </>
              )
            ) : (
              <div className="lz-pv-empty"><Icon name="cube" size={34} style={{ opacity: 0.35 }} /><p style={{ marginTop: 12, fontWeight: 600 }}>Type to search<br />your 3D library</p></div>
            )}
          </div>
        </div>

        <div className="lz-foot">
          <span className="keys"><span><kbd>↑</kbd><kbd>↓</kbd> navigate</span><span><kbd>↵</kbd> open</span><span><kbd>esc</kbd> dismiss</span></span>
          <span className="ct" role="status">{qfStatus(state)}</span>
        </div>
      </div>
      </div>

      {toast && <div className="lz-toast"><Icon name="check" size={16} /> {toast}</div>}
      <span style={{ position: "fixed", top: -999 }} aria-hidden><TroveMark size={1} /></span>
    </div>
  );
}
