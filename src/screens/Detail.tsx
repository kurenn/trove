/* Detail.tsx — model detail: live viewer, specs, parts, folder actions, similar. */

import { Fragment, useEffect, useRef, useState, type ReactNode } from "react";
import { Icon, Avatar, Tag } from "../components/Icons";
import { Thumb, Viewer3D, useImageFallback, type ViewerMode } from "../three/Viewer";
import { MiniCard, StatusBadge } from "../components/cards";
import { useDataset, creatorById, collectionById, similar, modelDims, fmtDate, fmtSize, nModels, PRINT_STATUSES, printStatusOf, plateLabel, plateAriaLabel, platesSummary, resolve, pickRow, needsReset, dimsAfterPick, targets, fileKey, type Dims } from "../data/dataset";
import { CollectionMenu } from "../components/CollectionMenu";
import { SplitPanel, splitControls, useSplitDialog, type SplitControls } from "./SplitFolder";
import { useApp } from "../lib/store";
import { isTauri, api, revealInManager, copyText } from "../lib/tauri";
import { fmtNum } from "../lib/format";
import { mockSlicerStatus, mockProgramChoice, mockOpen } from "../data/mock";
import type { Creator, Model, ModelFile, Part, PrintStatus, SlicerStatus, ProgramChoice } from "../data/types";

const UNKNOWN_CREATOR: Creator = { id: "", name: "Unknown", handle: "", models: 0, blurb: "", tone: "var(--ink-3)" };

// Show this many parts before the list scrolls / collapses (big multi-part models
// otherwise turn the page into an endless scroll).
const PART_CAP = 10;

// Editable / project / bundle files worth surfacing on their own (Blender scenes,
// 3MF projects, slicer projects, archives) — distinct from the printable meshes.
const SOURCE_TYPES = ["blend", "3mf", "chitubox", "lys", "zip"];

// Slicer / CAD handoff. Each read is loading → ready | error, so a failed read is
// shown as such (with Retry) rather than guessed at or left on "Checking…".
type SlicerRead = { state: "loading" } | { state: "ready"; status: SlicerStatus } | { state: "error"; error: string };
type CadRead = { state: "loading" } | { state: "ready"; choice: ProgramChoice | null } | { state: "error"; error: string };
const SLICER_READ_ERROR = "Couldn't check your slicer choice.";
const CAD_READ_ERROR = "Couldn't check your CAD choice.";
const readSlicer = () => isTauri ? api.slicerStatus() : mockSlicerStatus();
const readCad = () => isTauri ? api.programChoice("cad") : mockProgramChoice("cad");
// Backend rejections are user-facing strings; anything else gets the fallback copy.
const errText = (e: unknown, fallback: string) =>
  typeof e === "string" && e ? e : e instanceof Error && e.message ? e.message : fallback;

export function DetailScreen({ model }: { model: Model }) {
  const nav = useApp((s) => s.nav);
  const fav = useApp((s) => s.fav);
  const onFav = useApp((s) => s.toggleFav);
  const toast = useApp((s) => s.toast);
  const setPrintStatus = useApp((s) => s.setPrintStatus);
  // Screen passes a snapshot; full is absent in browser mode and before hydration.
  // The dataset row is the live source of print status in all three cases.
  const liveRow = useApp((s) => s.data.MODELS.find((x) => x.id === model.id));
  useDataset(); // re-render if the dataset swaps
  const splitFolder = useApp((s) => s.splitFolder);
  const splitDialog = useSplitDialog();

  // The grid ships slim models; pull the on-demand-hydrated full record (files,
  // parts, folder, desc) and fetch it on open. Until it lands the poster + identity
  // render instantly from the slim model; the heavy panels fill in when ready.
  const full = useApp((s) => s.details[model.id]);
  // A refresh drops the cached record while the page is open, so fetch it again then too.
  const hydrated = !!full;
  useEffect(() => { if (isTauri && !hydrated) useApp.getState().hydrateModel(model.id); }, [model.id, hydrated]);
  const m = full ?? model;
  const status = printStatusOf(liveRow ?? m);
  const hydrating = isTauri && !full;
  // A refresh reads the record again: the split buttons stay meanwhile.
  const lastSplit = useRef<SplitControls | null>(null);
  const split = splitControls(lastSplit.current, model.id, hydrating ? undefined : m);
  lastSplit.current = split;
  // A split or regroup of this library is out: no second one may be offered.
  const splitBusy = useApp((s) => !!split?.preview && !!s.edits[split.preview.lib]);
  const creator = creatorById(m.creator) ?? UNKNOWN_CREATOR;
  const collection = collectionById(m.collection);
  const [mode, setMode] = useState<ViewerMode>("rotate");
  const [auto, setAuto] = useState(true);
  const [realDims, setRealDims] = useState<Dims | null>(null);
  // The live interactive mesh is loaded on demand (it streams the full file off
  // disk/NAS — slow for big models). Until then we show the cached image poster,
  // so opening a model is instant. Resets to the poster on each new model.
  const [show3D, setShow3D] = useState(false);
  const [showAllParts, setShowAllParts] = useState(false);
  // Before hydration the slim model has no parts — fall back to a single poster
  // part (from the card-level geometry/color) so the viewer shows the cached image.
  const parts = m.parts.length
    ? m.parts
    : [{ id: m.id + "-p0", name: m.name, geometry: m.geometry, color: m.color, files: [] as ModelFile[] }];
  const partCount = m.partsCount ?? parts.length;
  // The one chosen file, by path or name. Null stands for the default, which
  // prefers an STL: binary STLs load reliably, a .3mf can be slow or unparseable.
  const [chosenKey, setChosenKey] = useState<string | null>(null);
  // Re-init on model change or new hydrated parts, not a status-only patch to full.
  // Done during render, so no effect ever runs against the previous choice.
  const [previous, setPrevious] = useState<[string, Part[] | undefined]>([m.id, full?.parts]);
  if (needsReset(previous, m.id, full?.parts)) {
    setPrevious([m.id, full?.parts]);
    setChosenKey(null);
    setRealDims(null);
    setShow3D(false);
    setShowAllParts(false);
  }
  const { partIndex, file: chosen, key: currentKey } = resolve(parts, chosenKey);
  const part = parts[partIndex];
  const pickFile = (nextKey: string | null) => {
    setChosenKey(nextKey);
    setRealDims(dimsAfterPick(currentKey, nextKey, realDims));
  };
  // The 3D view, Open folder, slicer, CAD and Plates take their file from here.
  const target = targets(m, part, chosen, isTauri);
  const project = target.plates;
  const projectKey = project?.path || project?.name;
  const plates = useApp((s) => s.plates);
  const pendingPlates = useApp((s) => s.platesPending);
  const loadPlates = useApp((s) => s.loadPlates);
  const retryPlates = useApp((s) => s.retryPlates);
  const togglePlate = useApp((s) => s.togglePlate);
  const headingRef = useRef<HTMLHeadingElement>(null);
  const [loadingKey, setLoadingKey] = useState<string | undefined>();
  const [retryKey, setRetryKey] = useState<string | undefined>();
  useEffect(() => { void loadPlates(project); }, [projectKey]);

  // Slicer + CAD choices, read at mount. A token per read drops late responses from
  // an older request (Retry, unmount), so a stale answer never overwrites a newer one.
  const [slicer, setSlicer] = useState<SlicerRead>({ state: "loading" });
  const [cad, setCad] = useState<CadRead>({ state: "loading" });
  const [launchMsg, setLaunchMsg] = useState("");
  const slicerToken = useRef(0);
  const cadToken = useRef(0);
  const launching = useRef(false);
  // Bumped on model change and unmount: a launch that settles later is stale and stays silent.
  const launchGen = useRef(0);
  // The failure text is written in a task of its own, after the region was cleared (see launch()).
  const launchTimer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const loadSlicer = () => {
    const token = ++slicerToken.current;
    setSlicer({ state: "loading" });
    readSlicer().then(
      (result) => { if (token === slicerToken.current) setSlicer({ state: "ready", status: result }); },
      () => { if (token === slicerToken.current) setSlicer({ state: "error", error: SLICER_READ_ERROR }); },
    );
  };
  const loadCad = () => {
    const token = ++cadToken.current;
    setCad({ state: "loading" });
    readCad().then(
      (choice) => { if (token === cadToken.current) setCad({ state: "ready", choice }); },
      () => { if (token === cadToken.current) setCad({ state: "error", error: CAD_READ_ERROR }); },
    );
  };
  useEffect(() => {
    loadSlicer();
    loadCad();
    return () => { slicerToken.current++; cadToken.current++; };
  }, []);
  useEffect(() => {
    setLaunchMsg("");
    return () => {
      launchGen.current++;
      launching.current = false;
      if (launchTimer.current !== null) { clearTimeout(launchTimer.current); launchTimer.current = null; }
    };
  }, [m.id]);
  const currentPlates = projectKey && plates?.key === projectKey ? plates : null;
  useEffect(() => {
    setLoadingKey(undefined);
    if (currentPlates?.state !== "loading") return;
    const timer = setTimeout(() => setLoadingKey(projectKey), 300);
    return () => clearTimeout(timer);
  }, [projectKey, currentPlates?.state]);
  useEffect(() => { setRetryKey(undefined); }, [projectKey]);
  const showLoading = currentPlates?.state === "loading" && loadingKey === projectKey;
  // Keep the heading mounted during Retry so focus survives another failure.
  const showPlatePanel = !!currentPlates && (currentPlates.state !== "loading" || showLoading || retryKey === projectKey);
  const showPlates = !!currentPlates && (currentPlates.state !== "ready" || currentPlates.project);
  const summary = currentPlates?.state === "ready" ? platesSummary(currentPlates.items) : null;
  // Project/source files anywhere in this model's folder tree (Blender, 3MF, etc.).
  const sourceFiles = m.files.filter((f) => SOURCE_TYPES.includes((f.type || "").toLowerCase()));
  // Cached local image used as the instant poster (downscaled render / rendered thumb).
  const liveThumb = useApp((s) => s.thumbs[m.id]);
  const { url: poster, onError: posterError } = useImageFallback(liveThumb ?? (isTauri && liveRow ? liveRow.thumb : m.thumb));
  // Whether the selected part is a loadable mesh, and whether to show the demo
  // procedural shape. Procedural is ONLY for mock/browser data — a real on-disk
  // model with no renderable mesh (e.g. a .blend) shows its cached image instead.
  const renderable = !!target.view?.path;
  const procedural = !isTauri && !renderable;
  const blendOnly = !renderable && sourceFiles.some((f) => f.type === "blend");
  // Real bounds from the loaded mesh take priority over the demo volume estimate.
  const dims = realDims ?? modelDims(m);
  const dimVal = (n: number) => (n ? fmtNum(n) : "—");
  const isFav = fav.includes(m.id);
  const sims = similar(m);

  const HINTS: Record<ViewerMode, string> = { rotate: "drag to rotate · scroll to zoom", measure: "bounding box dimensions" };

  const revealFile = async (path?: string) => {
    if (isTauri && path) {
      try { await revealInManager(path); toast("Revealed in your file manager"); return; }
      catch (e) { toast(String(e)); return; }
    }
    toast("Revealed in your file manager");
  };

  const openFolder = async () => {
    if (isTauri && target.reveal) {
      try { await revealInManager(target.reveal); toast("Revealed in your file manager"); return; }
      catch (e) { toast(String(e)); return; }
    }
    toast("Revealed in your file manager");
  };
  // What each button hands over: Tauri needs a real path, the browser mock does not.
  const slicerTarget = target.slicer;
  const cadTarget = target.cad;
  // The saved slicer is named only once it has been read; until then (or if the read failed) it is "your slicer".
  const slicerName = slicer.state === "ready" ? slicer.status.name : "your slicer";
  const cadName = cad.state === "ready" && cad.choice ? cad.choice.name : "your CAD program";
  let slicerNote: string;
  let slicerReady = false;
  if (slicer.state === "error") slicerNote = slicer.error;
  else if (slicer.state === "loading") slicerNote = "Checking your slicer…";
  else if (hydrating) slicerNote = `Checking for ${slicerName}…`;
  else if (!slicerTarget) slicerNote = "No file in this model that a slicer can open.";
  else if (!slicer.status.found) slicerNote = slicer.status.reason ?? `Couldn't check ${slicerName} right now.`;
  else { slicerNote = `→ ${slicerTarget.name}`; slicerReady = true; }
  let cadNote: string;
  let cadReady = false;
  if (cad.state === "error") cadNote = cad.error;
  else if (cad.state === "loading" || hydrating) cadNote = "Checking for your CAD program…";
  else if (cad.choice && !cad.choice.found) cadNote = cad.choice.reason ?? `Couldn't check ${cad.choice.name} right now.`;
  else if (!cadTarget) cadNote = "No file in this model that a CAD program can open.";
  else { cadNote = `→ ${cadTarget.name}`; cadReady = true; }
  // Absent only when the read succeeded and says there is no program.
  const showCad = cad.state !== "ready" || cad.choice !== null;

  // One launch at a time; success toasts, failure is written to the live region and toasted.
  const launch = async (file: ModelFile, app: string, start: () => Promise<void>) => {
    if (launching.current) return;
    launching.current = true;
    const gen = launchGen.current;
    if (launchTimer.current !== null) { clearTimeout(launchTimer.current); launchTimer.current = null; }
    setLaunchMsg("");
    try {
      await start();
      if (gen === launchGen.current) toast(`Opening ${file.name} in ${app}…`);
    } catch (e) {
      if (gen === launchGen.current) {
        const msg = errText(e, `Couldn't open ${file.name} in ${app}.`);
        // The region was emptied when this launch started; the text goes in later, as a separate
        // DOM update, so two identical failures read empty → message → empty → message.
        launchTimer.current = setTimeout(() => {
          launchTimer.current = null;
          if (gen === launchGen.current) setLaunchMsg(msg);
        }, 100);
        toast(msg);
      }
    } finally {
      if (gen === launchGen.current) launching.current = false;
    }
  };
  const openInSlicer = () => {
    if (!slicerReady || !slicerTarget || slicer.state !== "ready") return;
    const { name } = slicer.status;
    const path = slicerTarget.path;
    void launch(slicerTarget, name, () => isTauri && path ? api.openInSlicer(path) : mockOpen(slicerTarget.name, name, "openInSlicer"));
  };
  const openInCad = () => {
    if (!cadReady || !cadTarget || cad.state !== "ready" || !cad.choice) return;
    const { name } = cad.choice;
    const path = cadTarget.path;
    void launch(cadTarget, name, () => isTauri && path ? api.openInCad(path) : mockOpen(cadTarget.name, name, "openInCad"));
  };
  const noteRow = (id: string, text: string, retryLabel?: string, onRetry?: () => void): ReactNode =>
    <div className="launch-note">
      <span id={id}>{text}</span>
      {onRetry && <button type="button" className="btn btn-sm" aria-label={retryLabel} onClick={onRetry}>Retry</button>}
    </div>;

  const copyPath = async () => {
    try { await copyText(m.folder); toast("Path copied to clipboard"); }
    catch { toast("Path copied to clipboard"); }
  };

  // Avoid a redundant backend write when the current choice is clicked.
  const changeStatus = (next: PrintStatus) => {
    if (next === status) return;
    void setPrintStatus(m.id, next);
  };

  return (
    <div className="content-inner fade-in">
      <div className="detail-top">
        <button className="btn btn-sm" onClick={() => nav({ name: "library" })}><Icon name="arrowLeft" size={16} /> Library</button>
        {collection && (
          <div className="crumb">
            <Icon name="chevronRight" size={14} style={{ color: "var(--ink-3)" }} />
            <a onClick={() => nav({ name: "collection", id: collection.id })} style={{ cursor: "pointer" }}>{collection.name}</a>
          </div>
        )}
        <div className="spacer" />
        <button className="btn btn-sm" onClick={() => onFav(m.id)}>
          <Icon name="heart" size={16} fill={isFav ? "var(--accent)" : "none"} style={{ color: isFav ? "var(--accent)" : "inherit" }} /> {isFav ? "Saved" : "Save"}
        </button>
        <button className="btn btn-sm" onClick={() => toast("Share link copied")}><Icon name="share" size={16} /> Share</button>
      </div>

      <div className="detail-grid">
        <div>
          <div className="viewer-shell">
            <div className="viewer-stage">
              {procedural || (show3D && renderable) ? (
                // Mock/demo data (procedural shape) OR a real mesh on user request.
                <>
                  <Viewer3D
                    geometry={part.geometry}
                    color={part.color}
                    mode={mode}
                    autoRotate={auto && mode === "rotate"}
                    filePath={target.view?.path}
                    fileExt={target.view?.type}
                    fileSize={target.view?.size}
                    onDims={setRealDims}
                    fallbackImage={poster}
                  />
                  <div className="viewer-hint">{HINTS[mode]}</div>
                  {(part.files.length > 1 || parts.length > 1) &&
                    <div className="viewer-part-label"><Icon name="cube" size={13} /> {part.files.length > 1 ? target.view?.name : part.name}</div>}
                  <div className="viewer-toolbar">
                    <button className={"vtool" + (mode === "rotate" ? " is-active" : "")} onClick={() => setMode("rotate")}><Icon name="refresh" size={16} /> Rotate</button>
                    <button className={"vtool" + (mode === "measure" ? " is-active" : "")} onClick={() => setMode("measure")}><Icon name="ruler" size={16} /> Measure</button>
                    {mode === "rotate" &&
                      <button className={"vtool" + (auto ? " is-active" : "")} onClick={() => setAuto(!auto)} title="Turntable"><Icon name="history" size={16} /></button>}
                    {/* Way back from the live mesh to the instant picture (real models only —
                        demo data has no picture to go back to). */}
                    {!procedural && poster &&
                      <button className="vtool" onClick={() => setShow3D(false)} title="Back to the preview picture"><Icon name="eye" size={16} /> Picture</button>}
                  </div>
                </>
              ) : (
                // Real on-disk model: show the cached image instantly (never a
                // misleading procedural shape). A loadable mesh gets "View in 3D";
                // a .blend / non-mesh with no thumbnail shows a neutral tile.
                <button className="viewer-poster" onClick={() => renderable && setShow3D(true)} disabled={!renderable}>
                  {poster
                    ? <img src={poster} onError={posterError} alt={part.name} draggable={false} />
                    : blendOnly
                      ? <span className="viewer-typetile">BLEND</span>
                      : <span className="spool-thumb-ph-icon" style={{ color: part.color }}><Icon name="cube" size={48} /></span>}
                  {renderable && <span className="viewer-load-cta"><Icon name="cube" size={16} /> View in 3D</span>}
                </button>
              )}
            </div>
          </div>
          <div className="dims-row">
            <div className="dim-chip"><div className="v">{dimVal(dims.w)}</div><div className="k">width mm</div></div>
            <div className="dim-chip"><div className="v">{dimVal(dims.d)}</div><div className="k">depth mm</div></div>
            <div className="dim-chip"><div className="v">{dimVal(dims.h)}</div><div className="k">height mm</div></div>
          </div>

          <div className="panel" style={{ marginTop: 18 }}>
            <div className="panel-h"><Icon name="info" size={18} /> About this model</div>
            <p style={{ color: "var(--ink-2)", fontSize: 14.5, lineHeight: 1.6, margin: 0 }}>{m.desc}</p>
            <div style={{ display: "flex", gap: 18, marginTop: 16, flexWrap: "wrap", fontSize: 13 }}>
              <span className="muted"><Icon name="globe" size={14} style={{ verticalAlign: "-2px" }} /> Source: <b style={{ color: "var(--ink)" }}>{m.source}</b></span>
              <span className="muted"><Icon name="lock" size={14} style={{ verticalAlign: "-2px" }} /> License: <b style={{ color: "var(--ink)" }}>{m.license}</b></span>
              <span className="muted"><Icon name="history" size={14} style={{ verticalAlign: "-2px" }} /> Added {fmtDate(m.added)}</span>
            </div>
          </div>

          {sourceFiles.length > 0 &&
            <div className="panel">
              <div className="panel-h"><Icon name="folder" size={18} /> Project &amp; source files <span className="faint" style={{ fontWeight: 500, marginLeft: 4 }}>{fmtNum(sourceFiles.length)}</span></div>
              {sourceFiles.map((f) =>
                <button key={f.path || f.name} className="part-row" onClick={() => revealFile(f.path)} title="Reveal in folder">
                  <div className="file-ico">{f.type.toUpperCase()}</div>
                  <div style={{ flex: 1, minWidth: 0 }}>
                    <div className="file-name">{f.name}</div>
                    <div className="file-sub">{f.type.toUpperCase()} · {fmtSize(f.size)}</div>
                  </div>
                  <Icon name="folder" size={16} style={{ color: "var(--ink-3)", flexShrink: 0 }} />
                </button>
              )}
            </div>
          }
        </div>

        <div>
          <div style={{ display: "flex", alignItems: "center", flexWrap: "wrap", gap: 8 }}>
            <h1 className="page-title" style={{ fontSize: 26 }}>{m.name}</h1>
            <StatusBadge m={m} status={status} className="list-status" />
          </div>
          <div className="creator-card" style={{ marginTop: 14, boxShadow: "none", cursor: "pointer" }} onClick={() => nav({ name: "creator", id: creator.id })}>
            <Avatar name={creator.name} tone={creator.tone} size={42} />
            <div style={{ flex: 1 }}>
              <div style={{ fontWeight: 700 }}>{creator.name}</div>
              <div className="faint" style={{ fontSize: 12.5 }}>{creator.handle} · {nModels(creator.models)}</div>
            </div>
            <Icon name="chevronRight" size={18} style={{ color: "var(--ink-3)" }} />
          </div>

          <div className="panel" style={{ marginTop: 16, padding: 14 }}>
            <div style={{ display: "flex", alignItems: "center", gap: 11 }}>
              <div className="file-ico" style={{ background: "var(--surface-2)" }}><Icon name="folder" size={18} /></div>
              <div style={{ flex: 1, minWidth: 0 }}>
                <div style={{ fontWeight: 700, fontSize: 13 }}>Stored in your library</div>
                <div className="file-sub" style={{ whiteSpace: "nowrap", overflow: "hidden", textOverflow: "ellipsis" }}>{m.folder || (hydrating ? "Loading…" : "")}</div>
              </div>
            </div>
            <button className="btn btn-primary" style={{ width: "100%", marginTop: 12 }} onClick={openFolder} disabled={hydrating}><Icon name="folder" size={17} /> Open folder</button>
            <button className="btn" style={{ width: "100%", marginTop: 10 }} onClick={openInSlicer} disabled={!slicerReady} aria-describedby="slicer-note"><Icon name="printer" size={17} /> Open in {slicerName}</button>
            {noteRow("slicer-note", slicerNote, "Retry checking your slicer choice", slicer.state === "error" ? loadSlicer : undefined)}
            {showCad && <>
              <button className="btn" style={{ width: "100%", marginTop: 10 }} onClick={openInCad} disabled={!cadReady} aria-describedby="cad-note"><Icon name="wand" size={17} /> Edit in {cadName}</button>
              {noteRow("cad-note", cadNote, "Retry checking your CAD choice", cad.state === "error" ? loadCad : undefined)}
            </>}
            <div aria-live="polite" aria-atomic="true" className="launch-live">{launchMsg}</div>
            <button className="btn" style={{ width: "100%", marginTop: 10 }} onClick={copyPath} disabled={hydrating}><Icon name="link" size={16} /> Copy path</button>
          </div>

          <div className="panel">
            <div className="panel-h"><Icon name="printer" size={18} /> Print status</div>
            <div className="status-seg" role="group" aria-label="Print status">
              <button type="button" aria-pressed={status === ""} className={status === "" ? "is-active" : ""} onClick={() => changeStatus("")}>None</button>
              {PRINT_STATUSES.map((s) =>
                <button key={s.id} type="button" aria-pressed={status === s.id} className={(status === s.id ? "is-active " : "") + "st-" + s.id} onClick={() => changeStatus(s.id)}>{s.label}</button>
              )}
            </div>
          </div>

          {showPlates && currentPlates && (
            <div className={showPlatePanel ? "panel plate-panel" : "plate-shell"}>
              {showPlatePanel && <h3 className="panel-h plate-heading" tabIndex={-1} ref={headingRef}>
                <Icon name="layers" size={18} /> Plates
                {summary && <span className="plate-count">{summary}</span>}
              </h3>}
              <div aria-live="polite" className="plate-live">{currentPlates.state === "loading" && showLoading ? "Reading project…" : currentPlates.state === "error" ? currentPlates.error : ""}</div>
              {currentPlates.state === "error" && <button type="button" className="btn btn-sm plate-retry" onClick={() => { headingRef.current?.focus(); setRetryKey(projectKey); void retryPlates(); }}>Retry</button>}
              {currentPlates.state === "ready" && (currentPlates.items.length === 0
                ? <p className="plate-note">No plates found in this project.</p>
                : <div className="plate-list">{currentPlates.items.map((p) => {
                    const pending = !!pendingPlates[`${currentPlates.key}#${p.index}`];
                    return <label key={p.index} className={"check plate-row" + (pending ? " is-pending" : "") + (p.printed ? " is-printed" : "")}>
                      <input type="checkbox" checked={p.printed} aria-disabled={pending || undefined} aria-label={plateAriaLabel(p)} onChange={(e) => void togglePlate(currentPlates.key, p.index, e.target.checked)} />
                      <span className="box"><Icon name="check" size={13} /></span>
                      {p.thumb ? <img className="plate-thumb" src={p.thumb} alt="" /> : <span className="plate-thumb plate-placeholder"><Icon name="layers" size={20} /></span>}
                      <span className="plate-label">{plateLabel(p)}</span>
                    </label>;
                  })}</div>)}
              {currentPlates.state === "ready" && currentPlates.truncated && <p className="plate-note">Showing the first {fmtNum(currentPlates.items.length)} plates</p>}
              {currentPlates.state === "ready" && currentPlates.previewsSkipped && <p className="plate-note">Some previews were skipped to keep this quick.</p>}
            </div>
          )}

          <div className="panel">
            <div className="panel-h"><Icon name="layers" size={18} /> Collections</div>
            <CollectionMenu model={m} />
          </div>

          {split && (
            <SplitPanel
              preview={split.preview}
              link={split.link}
              working={splitBusy}
              onSplit={(opener, { lib, models, hidden }) =>
                splitDialog.open({ opener, lib, ask: { kind: "split", name: m.name, models, hidden }, run: () => splitFolder(lib, m.id) })}
              onOpen={({ lib, rel }) => nav({ name: "split", lib, rel })}
            />
          )}

          <div className="panel">
            <div className="panel-h"><Icon name="cube" size={18} /> {partCount > 1 ? "Parts" : "Part"} <span className="faint" style={{ fontWeight: 500, marginLeft: 4 }}>{fmtNum(partCount)}</span>
              {partCount > 1 && !hydrating && <span className="faint" style={{ fontWeight: 500, fontSize: 12.5, marginLeft: "auto" }}>tap to view</span>}
            </div>
            <div className="part-list">
              {/* Cap the rows so a 100+ part model doesn't turn the page into an
                  endless scroll; the selected part is always kept visible. */}
              {hydrating ? (
                <div className="file-sub" style={{ padding: "10px 2px" }}>Loading parts…</div>
              ) : parts.slice(0, showAllParts ? parts.length : Math.max(PART_CAP, partIndex + 1)).map((p, i) =>
                <Fragment key={p.id}>
                  <button className={"part-row" + (i === partIndex ? " active" : "")} onClick={() => pickFile(pickRow(parts, currentKey, i))}>
                    <Thumb geometry={p.geometry} color={p.color} className="part-thumb" real={!!p.files[0]?.path} />
                    <div style={{ flex: 1, minWidth: 0 }}>
                      <div className="file-name">{p.name}</div>
                      <div className="file-sub">{p.files.map((fl) => fl.type.toUpperCase()).join(" · ")} · {fmtSize(p.files.reduce((n, fl) => n + fl.size, 0))}</div>
                    </div>
                    {i === partIndex && <Icon name="eye" size={17} style={{ color: "var(--accent)", flexShrink: 0 }} />}
                  </button>
                  {i === partIndex && p.files.length > 1 &&
                    <label className="part-format">
                      Format
                      <select className="input" aria-label={`Format of ${p.name}`} value={currentKey ?? ""} onChange={(e) => pickFile(e.target.value)}>
                        {p.files.map((fl) => <option key={fileKey(fl)} value={fileKey(fl)}>{fl.name} · {fmtSize(fl.size)}</option>)}
                      </select>
                    </label>
                  }
                </Fragment>
              )}
            </div>
            {parts.length > PART_CAP &&
              <button className="btn btn-sm" style={{ width: "100%", marginTop: 8 }} onClick={() => setShowAllParts((v) => !v)}>
                {showAllParts ? "Show fewer" : `Show all ${fmtNum(parts.length)} parts`}
              </button>
            }
            {m.extras && m.extras.length > 0 &&
              <>
                <div className="faint" style={{ fontSize: 11, fontWeight: 700, textTransform: "uppercase", letterSpacing: ".05em", margin: "15px 0 9px" }}>Also in this folder</div>
                {m.extras.map((fl) =>
                  <div key={fl.name} className="file-row" style={{ cursor: "default" }}>
                    <div className="file-ico">{fl.type}</div>
                    <div style={{ flex: 1, minWidth: 0 }}><div className="file-name">{fl.name}</div><div className="file-sub">{fmtSize(fl.size)}</div></div>
                  </div>
                )}
              </>
            }
          </div>

          <div className="panel">
            <div className="autotag-banner"><Icon name="sparkles" size={17} /> Tagged automatically by Trove</div>
            <div className="card-tags" style={{ gap: 7 }}>
              {m.tags.map((t) => <Tag key={t} onClick={() => nav({ name: "search", tag: t })}>{t}</Tag>)}
            </div>
          </div>
        </div>
      </div>

      {sims.length > 0 && <div style={{ marginTop: 38 }}>
        <div className="panel-h" style={{ fontSize: 18, marginBottom: 16 }}><Icon name="wand" size={19} /> Similar models</div>
        <div style={{ display: "flex", gap: 16, overflowX: "auto", paddingBottom: 8 }}>
          {sims.map((s) => <MiniCard key={s.id} m={s} onOpen={(mm) => nav({ name: "model", id: mm.id })} />)}
        </div>
      </div>}

      {/* Outside the panel: a refresh that rehydrates the model must not close it. */}
      {splitDialog.dialog}
    </div>
  );
}
