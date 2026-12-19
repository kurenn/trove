/* Settings.tsx — settings tabs. */

import { useEffect, useRef, useState, useSyncExternalStore, type ReactNode } from "react";
import { Icon } from "../components/Icons";
import { useApp } from "../lib/store";
import { isTauri, api, openUrl } from "../lib/tauri";
import { ShortcutField } from "../components/ShortcutField";
import { checkForUpdate } from "../lib/updater";
import { SLICERS } from "../data/dataset";
import { mockSlicerStatus, mockSetSlicer, mockProgramChoice, mockPickProgram, mockClearProgram } from "../data/mock";
import type { SlicerStatus, ProgramChoice } from "../data/types";

type TabId = "profile" | "library" | "appearance" | "advanced";

const SLICER_READ_ERROR = "Couldn't check your slicer choice.";
const programReadError = (noun: string) => `Couldn't check your ${noun} choice.`;
// Backend rejections are user-facing strings; anything else gets the fallback copy.
const errText = (e: unknown, fallback: string) =>
  typeof e === "string" && e ? e : e instanceof Error && e.message ? e.message : fallback;
const readSlicer = (): Promise<SlicerStatus> => isTauri ? api.slicerStatus() : mockSlicerStatus();
const writeSlicer = (id: string): Promise<SlicerStatus> => isTauri ? api.setSlicer(id) : mockSetSlicer(id);
const readProgram = (role: string): Promise<ProgramChoice | null> => isTauri ? api.programChoice(role) : mockProgramChoice(role);
const pickProgram = (role: string): Promise<ProgramChoice | null> => isTauri ? api.pickProgram(role) : mockPickProgram(role);
const clearProgram = (role: string): Promise<void> => isTauri ? api.clearProgram(role) : mockClearProgram(role);

// One write-class operation (slicer write, program pick/clear) at a time. This lives at
// module scope so it survives a panel unmounting (tab change, navigation): the IPC call
// keeps running, and a panel that mounts meanwhile starts `pending`, waits for it, then
// re-reads the persisted value before showing it.
let pendingOp: Promise<unknown> | null = null;
const opListeners = new Set<() => void>();
const notifyOp = () => opListeners.forEach((l) => l());
const subscribeOp = (l: () => void) => { opListeners.add(l); return () => { opListeners.delete(l); }; };
const opSnapshot = () => pendingOp !== null;
// The body of an async function runs synchronously up to its first await, so `pendingOp`
// is set before this returns and a second start is refused by every caller's guard.
async function startOp<T>(work: () => Promise<T>): Promise<T> {
  const p = work();
  const settled: Promise<unknown> = p.then(() => undefined, () => undefined);
  pendingOp = settled;
  notifyOp();
  try { return await p; }
  finally {
    await settled;
    if (pendingOp === settled) { pendingOp = null; notifyOp(); }
  }
}
const useOpBusy = () => useSyncExternalStore(subscribeOp, opSnapshot);

// Status text for a polite, atomic live region. An error message (`separate`) is written
// 100 ms after the region was emptied, as its own DOM update, so a repeat of the same
// failure is announced again; other text (Checking…, Found, reasons) shows at once.
function useAnnounced(text: string, separate: boolean): string {
  const [late, setLate] = useState("");
  useEffect(() => {
    setLate("");
    if (!separate) return;
    const t = setTimeout(() => setLate(text), 100);
    return () => clearTimeout(t);
  }, [text, separate]);
  return separate ? late : text;
}

// Slicer panel. loading → ready → pending → ready; a failed write returns to the
// persisted value (re-read), and a failed read lands in `error` with Retry. While
// `pending` (or any other operation is outstanding) the select is disabled, so a second
// input cannot issue a second write.
type SlicerView = { phase: "loading" | "ready" | "pending" | "error"; app: string | null; status: SlicerStatus | null; message: string | null };

function SlicerPanel() {
  // Mounted while an operation is outstanding: wait for it, then read what was persisted.
  const [view, setView] = useState<SlicerView>({ phase: pendingOp ? "pending" : "loading", app: null, status: null, message: null });
  const opBusy = useOpBusy();
  // Every read/write takes a token; a response for an older token is dropped.
  const token = useRef(0);
  const selectRef = useRef<HTMLSelectElement>(null);
  const retryRef = useRef<HTMLButtonElement>(null);
  const panelRef = useRef<HTMLDivElement>(null);
  const refocus = useRef(false);
  const load = () => {
    const mine = ++token.current;
    const wait = pendingOp;
    setView({ phase: wait ? "pending" : "loading", app: null, status: null, message: null });
    (wait ? wait.then(() => readSlicer()) : readSlicer()).then(
      (status) => { if (mine === token.current) setView({ phase: "ready", app: status.app, status, message: null }); },
      () => { if (mine === token.current) setView({ phase: "error", app: null, status: null, message: SLICER_READ_ERROR }); },
    );
  };
  useEffect(() => {
    load();
    return () => { token.current++; };
  }, []);
  // The program row changed what the selected slicer means: re-read the status in place, so
  // the row stays mounted (and keeps focus) instead of going back through "loading".
  const refresh = () => {
    const mine = ++token.current;
    readSlicer().then(
      (status) => { if (mine === token.current) setView({ phase: "ready", app: status.app, status, message: null }); },
      () => { if (mine === token.current) setView({ phase: "error", app: null, status: null, message: SLICER_READ_ERROR }); },
    );
  };
  // Disabling the select drops focus; put it back (or on Retry) once the request settles.
  // The request stays pending until an enabled target exists (another panel's operation can
  // keep the select disabled), and is dropped if the user has moved focus elsewhere.
  useEffect(() => {
    if (!refocus.current || view.phase === "pending" || view.phase === "loading") return;
    const active = document.activeElement;
    if (active && active !== document.body && !panelRef.current?.contains(active)) { refocus.current = false; return; }
    const sel = selectRef.current;
    const retry = retryRef.current;
    const target = sel && !sel.disabled ? sel : retry && !retry.disabled ? retry : null;
    if (!target) return;
    refocus.current = false;
    target.focus();
  }, [view.phase, opBusy]);

  const change = async (id: string) => {
    if (pendingOp || id === view.app) return;
    refocus.current = true;
    const mine = ++token.current; // also drops an initial read still in flight
    setView({ phase: "pending", app: id, status: null, message: null });
    try {
      const status = await startOp(() => writeSlicer(id));
      if (mine === token.current) setView({ phase: "ready", app: status.app, status, message: null });
    } catch (e) {
      const message = errText(e, "Couldn't change your slicer.");
      try {
        const status = await readSlicer(); // the persisted value, not the rejected one
        if (mine === token.current) setView({ phase: "ready", app: status.app, status, message });
      } catch {
        if (mine === token.current) setView({ phase: "error", app: null, status: null, message: SLICER_READ_ERROR });
      }
    }
  };

  const lineRaw = view.message
    ?? (view.phase === "loading" || view.phase === "pending" ? "Checking…"
      : view.status ? (view.status.found ? "Found" : view.status.reason ?? `Couldn't check ${view.status.name} right now.`) : "");
  const line = useAnnounced(lineRaw, view.message !== null);
  // A slicer that is a picked program (not a preset) gets the same Choose / Clear row as CAD.
  const programRole = SLICERS.find((x) => x.id === view.app)?.programRole;
  return (
    <div className="panel prog-panel" ref={panelRef}>
      <div className="panel-h"><Icon name="printer" size={18} /> Slicer</div>
      <div className="set-row">
        <div>
          <label className="rt" htmlFor="slicer-select">Slicer</label>
          <div className="rd" id="slicer-help">The slicer that “Open in …” on a model’s page starts.</div>
        </div>
        <select id="slicer-select" ref={selectRef} className="input btn-sm" aria-describedby="slicer-help slicer-status"
                value={view.app ?? ""} disabled={view.phase === "pending" || view.phase === "error" || opBusy}
                onChange={(e) => void change(e.target.value)}>
          {view.app === null && <option value="" disabled>—</option>}
          {SLICERS.map((x) => <option key={x.id} value={x.id}>{x.label}</option>)}
        </select>
      </div>
      <div className="prog-status-row">
        <div className="prog-status" id="slicer-status" aria-live="polite" aria-atomic="true">{line}</div>
        {view.phase === "error" && <button type="button" ref={retryRef} className="btn btn-sm" aria-label="Retry checking your slicer choice" onClick={() => { refocus.current = true; load(); }}>Retry</button>}
      </div>
      {programRole && (
        <ProgramRow key={programRole} role={programRole} idPrefix="slicer-program" noun="slicer" title="Slicer program"
                    desc="The program that “Open in …” on a model’s page starts. Trove hands it the model’s file."
                    empty="No program chosen." onChanged={refresh} />
      )}
    </div>
  );
}

// A program chosen with the native picker (Rust side; the webview never sends a path).
// Choose / Clear disable both buttons while pending (or while any other operation is
// outstanding). When a request settles, focus returns to the invoking button if it is
// mounted and enabled; else the enabled Retry; else Choose; else the row title.
type ProgramView = { phase: "loading" | "ready" | "pending" | "error"; choice: ProgramChoice | null; message: string | null };

function ProgramRow({ role, idPrefix, title, desc, empty, noun = "CAD", onChanged }: { role: string; idPrefix: string; title: string; desc: string; empty: string; noun?: string; onChanged?: () => void }) {
  const [view, setView] = useState<ProgramView>({ phase: pendingOp ? "pending" : "loading", choice: null, message: null });
  const opBusy = useOpBusy();
  const token = useRef(0);
  const focusOn = useRef<"choose" | "clear" | "retry" | null>(null);
  const chooseRef = useRef<HTMLButtonElement>(null);
  const clearRef = useRef<HTMLButtonElement>(null);
  const retryRef = useRef<HTMLButtonElement>(null);
  const titleRef = useRef<HTMLDivElement>(null);
  const load = () => {
    const mine = ++token.current;
    const wait = pendingOp;
    setView({ phase: wait ? "pending" : "loading", choice: null, message: null });
    (wait ? wait.then(() => readProgram(role)) : readProgram(role)).then(
      (choice) => { if (mine === token.current) setView({ phase: "ready", choice, message: null }); },
      () => { if (mine === token.current) setView({ phase: "error", choice: null, message: programReadError(noun) }); },
    );
  };
  useEffect(() => {
    load();
    return () => { token.current++; };
  }, [role]);
  // Controls are re-enabled by the render that leaves `pending`; focus after that commit.
  useEffect(() => {
    if (view.phase === "pending" || view.phase === "loading" || opBusy || !focusOn.current) return;
    const wanted = focusOn.current;
    focusOn.current = null;
    const first = wanted === "choose" ? chooseRef.current : wanted === "clear" ? clearRef.current : retryRef.current;
    const usable = (el: HTMLButtonElement | null) => el && !el.disabled ? el : null;
    (usable(first) ?? usable(retryRef.current) ?? usable(chooseRef.current) ?? titleRef.current)?.focus();
  }, [view.phase, opBusy]);

  const run = async (from: "choose" | "clear", work: () => Promise<ProgramChoice | null | undefined>, fallback: string) => {
    if (pendingOp) return;
    focusOn.current = from;
    const mine = ++token.current;
    setView((v) => ({ ...v, phase: "pending", message: null }));
    try {
      const result = await startOp(work);
      // A cancelled pick (null) leaves the display as it was; a clear passes `undefined` → none.
      if (mine === token.current) {
        setView((v) => ({ phase: "ready", choice: result === undefined ? null : result ?? v.choice, message: null }));
        if (result !== null) onChanged?.(); // a cancelled pick changed nothing
      }
    } catch (e) {
      const message = errText(e, fallback);
      try {
        const choice = await readProgram(role); // show what is actually saved
        if (mine === token.current) setView({ phase: "ready", choice, message });
      } catch {
        if (mine === token.current) setView({ phase: "error", choice: null, message: programReadError(noun) });
      }
    }
  };
  const choose = () => run("choose", () => pickProgram(role), "Couldn't choose a program.");
  const clear = () => run("clear", async () => { await clearProgram(role); return undefined; }, "Couldn't clear the program.");

  const locked = view.phase === "pending" || view.phase === "loading" || view.phase === "error" || opBusy;
  const { choice } = view;
  const statusRaw = view.message ?? (view.phase === "loading" ? "Checking…" : choice && !choice.found ? choice.reason ?? "Couldn't check this program right now." : "");
  const status = useAnnounced(statusRaw, view.message !== null);
  return (
    <div role="group" aria-labelledby={`${idPrefix}-title`}>
      <div className="set-row">
        <div>
          <div className="rt prog-title" id={`${idPrefix}-title`} ref={titleRef} tabIndex={-1}>{title}</div>
          <div className="rd" id={`${idPrefix}-help`}>{desc}</div>
          {view.phase !== "loading" && view.phase !== "error" && (choice
            ? <div className="prog-current"><div className="prog-name">{choice.name}</div><div className="prog-path">{choice.path}</div></div>
            : <div className="prog-current prog-path">{empty}</div>)}
        </div>
        <div className="prog-actions">
          <button type="button" ref={chooseRef} className="btn btn-sm" disabled={locked} aria-describedby={`${idPrefix}-help ${idPrefix}-status`} onClick={() => void choose()}>Choose program…</button>
          {choice && <button type="button" ref={clearRef} className="btn btn-sm" disabled={locked} aria-describedby={`${idPrefix}-status`} onClick={() => void clear()}>Clear</button>}
        </div>
      </div>
      <div className="prog-status-row">
        <div className="prog-status" id={`${idPrefix}-status`} aria-live="polite" aria-atomic="true">{status}</div>
        {view.phase === "error" && <button type="button" ref={retryRef} className="btn btn-sm" aria-label={`Retry checking your ${noun} choice`} onClick={() => { focusOn.current = "retry"; load(); }}>Retry</button>}
      </div>
    </div>
  );
}

export function SettingsScreen() {
  const nav = useApp((s) => s.nav);
  const dark = useApp((s) => s.tweaks.dark);
  const toggleTheme = useApp((s) => s.toggleTheme);
  const name = useApp((s) => s.name);
  const setName = useApp((s) => s.setName);
  const replayOnboarding = useApp((s) => s.replayOnboarding);
  const toast = useApp((s) => s.toast);
  const qfShortcut = useApp((s) => s.quickfindShortcut);
  const setQfShortcut = useApp((s) => s.setQuickfindShortcut);
  const theme = dark ? "dark" : "light";

  // Real running version (not a hardcoded string), read from the Tauri runtime.
  const [appVersion, setAppVersion] = useState("");
  useEffect(() => {
    if (!isTauri) { setAppVersion("dev"); return; }
    import("@tauri-apps/api/app").then(({ getVersion }) => getVersion().then(setAppVersion)).catch(() => {});
  }, []);

  const reindexAll = async () => {
    if (!isTauri) { toast("Reindexing…"); return; }
    const libs = useApp.getState().libraries;
    if (!libs.length) { toast("No libraries to reindex"); return; }
    toast("Rebuilding index & thumbnails…");
    for (const l of libs) { try { await api.rescanLibraryForce(l.id); } catch { /* ignore */ } }
  };

  const support = async () => {
    const url = "https://buymeacoffee.com/kurito";
    // Native: open in the default browser (scope-gated). Browser/dev: new tab.
    try { if (await openUrl(url)) return; } catch { /* fall through to web */ }
    window.open(url, "_blank", "noopener");
  };

  const checkUpdates = async () => {
    if (!isTauri) { toast("Auto-update is available in the desktop app"); return; }
    toast("Checking for updates…");
    try {
      const v = await checkForUpdate();
      if (v) { useApp.getState().setUpdateVersion(v); toast(`Update available: ${v}`); }
      else toast("You're on the latest version");
    } catch {
      // Don't claim "up to date" when the check itself failed (network, etc.).
      toast("Couldn't check for updates — try again later");
    }
  };

  const [tab, setTab] = useState<TabId>(
    (import.meta.env.DEV ? (new URLSearchParams(window.location.search).get("settab") as TabId) : null) || "library"
  );
  const [sw, setSw] = useState({ watch: true, thumbs: true, tags: true, analytics: true, lock: false });

  const TABS: [TabId, string, string][] = [
    ["profile", "Profile", "user"],
    ["library", "Libraries", "folder"],
    ["appearance", "Appearance", "sun"],
    ["advanced", "Advanced", "settings"],
  ];

  const Switch = ({ k }: { k: keyof typeof sw }) =>
    <button className={"switch" + (sw[k] ? " on" : "")} onClick={() => setSw((s) => ({ ...s, [k]: !s[k] }))}><i /></button>;
  const Row = ({ t, d, children }: { t: string; d: string; children: ReactNode }) =>
    <div className="set-row"><div><div className="rt">{t}</div><div className="rd">{d}</div></div>{children}</div>;

  return (
    <div className="content-inner fade-in">
      <div className="page-head"><div><h1 className="page-title">Settings</h1></div></div>
      <div className="settings-grid">
        <div className="set-nav">
          {TABS.map(([id, label, ic]) => (
            <button key={id} className={"nav-item" + (tab === id ? " is-active" : "")} onClick={() => setTab(id)}><Icon name={ic} size={18} />{label}</button>
          ))}
        </div>
        <div>
          {tab === "library" && (
            <div className="set-section">
              <div className="panel">
                <div className="panel-h"><Icon name="server" size={18} /> Mounted folders</div>
                <p className="muted" style={{ fontSize: 13.5, marginTop: -6 }}>Trove indexes models from the folders you mount — local or remote. Manage them on the Libraries screen.</p>
                <button className="btn" style={{ marginTop: 14 }} onClick={() => nav({ name: "storage" })}><Icon name="folder" size={16} /> Manage libraries</button>
              </div>
              <div className="panel">
                <div className="panel-h">Indexing defaults</div>
                <Row t="Watch folders for changes" d="Automatically index new files as they appear in mounted folders."><Switch k="watch" /></Row>
                <Row t="Render 3D thumbnails" d="Generate preview images for every model."><Switch k="thumbs" /></Row>
                <Row t="Smart auto-tagging" d="Infer tags from filenames, folder structure and geometry."><Switch k="tags" /></Row>
              </div>
              <SlicerPanel />
              <div className="panel prog-panel">
                <div className="panel-h"><Icon name="wand" size={18} /> CAD</div>
                <ProgramRow role="cad" idPrefix="cad" title="CAD program" desc="The program that “Edit in …” on a model’s page starts. Trove hands it the model’s file."
                            empty="No CAD program chosen — the Edit button stays hidden until you choose one." />
              </div>
            </div>
          )}
          {tab === "appearance" && (
            <>
            <div className="panel">
              <div className="panel-h"><Icon name="sun" size={18} /> Appearance</div>
              <Row t="Theme" d="Switch between light and dark."><button className="btn btn-sm" onClick={toggleTheme}><Icon name={theme === "dark" ? "sun" : "moon"} size={15} /> {theme === "dark" ? "Dark" : "Light"}</button></Row>
              <Row t="Default view" d="How the library grid opens."><select className="input btn-sm" style={{ width: "auto", height: 32 }}><option>Grid</option><option>List</option></select></Row>
            </div>
            <div className="panel">
              <div className="panel-h"><Icon name="search" size={18} /> Quick Find</div>
              <Row t="Global shortcut" d="Summon Quick Find from anywhere — even when Trove is in the background. Click to record a new combination.">
                <ShortcutField value={qfShortcut} onChange={setQfShortcut} />
              </Row>
            </div>
            </>
          )}
          {tab === "profile" && (
            <div className="panel">
              <div className="panel-h"><Icon name="user" size={18} /> Profile</div>
              <Row t="Display name" d="Personalizes your Trove."><input className="input btn-sm" style={{ width: 200, height: 32 }} value={name} placeholder="Your name" onChange={(e) => setName(e.target.value)} /></Row>
              <Row t="Require passcode on launch" d="Optionally lock this Trove instance behind a device passcode."><Switch k="lock" /></Row>
            </div>
          )}
          {tab === "advanced" && (
            <div className="panel">
              <div className="panel-h"><Icon name="settings" size={18} /> Advanced</div>
              <Row t="Usage analytics" d="Share anonymous, self-hosted-only usage stats."><Switch k="analytics" /></Row>
              <Row t="Reindex everything" d="Force a full rescan of every library — rebuilds the search index and regenerates all thumbnails. Use after editing files in place."><button className="btn btn-sm" onClick={reindexAll}><Icon name="refresh" size={15} /> Reindex</button></Row>
              <Row t="Replay first-run setup" d="Walk through the onboarding flow again."><button className="btn btn-sm" onClick={replayOnboarding}><Icon name="sparkles" size={15} /> Replay</button></Row>
              <Row t="Check for updates" d="Look for a newer signed release and install it in place."><button className="btn btn-sm" onClick={checkUpdates}><Icon name="download" size={15} /> Check now</button></Row>
              <Row t="Support Trove" d="Trove is free & open source. If it earns a spot in your workflow, you can buy me a coffee."><button className="btn btn-sm" onClick={support}><Icon name="coffee" size={15} /> Buy me a coffee</button></Row>
              <Row t="Version" d="Trove · open source"><span className="spool-mono faint">{appVersion || "…"}</span></Row>
            </div>
          )}
        </div>
      </div>
    </div>
  );
}
