/* SplitFolder.tsx — split folders: the folder's page, the one dialog that
   splits, regroups or forgets, and the split pieces other screens show. The
   store sends, routes, toasts and refreshes; this only shows its state. The
   views take props only, so they render in Node; the pure choices above them
   are what the screens decide by. */

import { useEffect, useId, useLayoutEffect, useRef, useState, type CSSProperties, type Ref } from "react";
import { createPortal } from "react-dom";
import { Icon } from "../components/Icons";
import { nModels } from "../data/dataset";
import { useApp, type SplitList, type SplitView } from "../lib/store";
import { SR_ONLY } from "../lib/search";
import { fmtNum } from "../lib/format";
import type {
  EditOutcome, Model, RegroupResult, Route, SplitFolderInfo, SplitKey, SplitLink, SplitPreview, SplitResult,
} from "../data/types";

const WORKING = "Working…";
const STALE = "Done, but Trove couldn't refresh the list.";

/* ── Copy ── */

export type SplitAsk =
  | { kind: "split"; name: string; models: number; hidden: number }
  | { kind: "regroup"; name: string; inner: number }
  | { kind: "forget"; inner: number };

export interface AskCopy {
  title: string;
  lines: string[];
  action: string;
}

const KEPT = "Connect the drive. Trove checks the folder again, so counts may change. Marks and collections stay with each model. They aren't copied. Nothing on your disk is moved or changed.";

export function askCopy(ask: SplitAsk): AskCopy {
  if (ask.kind === "split") {
    const { name, models, hidden } = ask;
    return {
      title: `Split ‘${name}’ into ${nModels(models)}?`,
      lines: [
        "Loose model files with the same exact stem stay together. Subfolders follow Trove's usual grouping.",
        ...(hidden > 0
          ? [`${fmtNum(hidden)} other file${hidden === 1 ? "" : "s"} in this folder won't be listed in Trove while it's split.`]
          : []),
        KEPT,
      ],
      action: "Split",
    };
  }
  const inner = ask.inner > 0
    ? [`This also removes ${fmtNum(ask.inner)} split${ask.inner === 1 ? "" : "s"} inside this folder.`]
    : [];
  return ask.kind === "forget"
    ? { title: "Forget this split?", lines: ["Listed models won't change.", ...inner, KEPT], action: "Forget this split" }
    : {
        title: `Regroup ‘${ask.name}’?`,
        lines: [
          "Trove will use its usual grouping. If the folder is gone or has no model files anywhere inside it, Trove will only forget the split.",
          ...inner,
          KEPT,
        ],
        action: "Regroup",
      };
}

/** A split with no effect is forgotten; any other is regrouped. */
export const folderAsk = (folder: SplitFolderInfo): SplitAsk =>
  folder.state === "dormant"
    ? { kind: "forget", inner: folder.inner }
    : { kind: "regroup", name: folder.name, inner: folder.inner };

/* ── What to show ── */

export type SplitPage =
  | { kind: "loading" }
  | { kind: "stale" }
  | { kind: "error"; error: string }
  | { kind: "gone" }
  | { kind: "active" | "dormant"; folder: SplitFolderInfo };

/** The store's view may still be another folder's: then this one is loading. */
export function splitPage(view: SplitView | null, key: SplitKey): SplitPage {
  if (!view || view.lib !== key.lib || view.rel !== key.rel) return { kind: "loading" };
  if (view.state === "error") return { kind: "error", error: view.error };
  if (view.state !== "ready") return { kind: view.state };
  const { folder } = view;
  return folder.state === "gone" ? { kind: "gone" } : { kind: folder.state, folder };
}

/** The last folder name of `rel`; "" at the library root. */
const baseName = (rel: string) => rel.slice(rel.lastIndexOf("/") + 1);

export const splitHeading = (page: SplitPage, key: SplitKey, libraryName?: string) =>
  ("folder" in page && page.folder.name) || baseName(key.rel) || libraryName || "Split folder";

/** The folder's path in the library's own separator; only `rel` if the library
    is not known. */
export function folderPath(libraryPath: string | undefined, rel: string): string {
  if (!libraryPath) return rel;
  if (!rel) return libraryPath;
  const sep = libraryPath.includes("\\") && !libraryPath.includes("/") ? "\\" : "/";
  return libraryPath.replace(/[\\/]+$/, "") + sep + rel.split("/").join(sep);
}

/** What a model's route shows. A committed split wins over the row, which stays
    listed until the list is read again. */
export function modelPage(model: Model | undefined, split: SplitKey | undefined):
  { page: "split"; split: SplitKey } | { page: "detail"; model: Model } | { page: "library" } {
  if (split) return { page: "split", split };
  return model ? { page: "detail", model } : { page: "library" };
}

/** What a model page offers of splitting, and for which model. */
export interface SplitControls {
  id: string;
  preview?: SplitPreview;
  link?: SplitLink;
}

/** The record's own, once it is in. While it is read again, what was last seen
    for this same model, so the buttons stay and keep the focus. */
export function splitControls(last: SplitControls | null, id: string, record: Model | undefined): SplitControls | null {
  if (record) return { id, preview: record.splitPreview, link: record.splitOf };
  return last?.id === id ? last : null;
}

/** The global notice, except above a split page that shows it in its own body. */
export const globalNotice = (stale: boolean, route: Route, view: SplitView | null) =>
  stale && !(route.name === "split" && splitPage(view, route).kind === "stale");

/* ── Keyboard and focus ── */

/** The button that opened a dialog, if focus can go back to it. */
export const focusTarget = <T extends { isConnected: boolean; disabled: boolean }>(opener: T | null, samePage: boolean): T | null =>
  opener && samePage && opener.isConnected && !opener.disabled ? opener : null;

function focusHeading() {
  const heading = document.querySelector<HTMLElement>(".content h1");
  if (!heading) return;
  if (!heading.hasAttribute("tabindex")) heading.tabIndex = -1;
  heading.focus();
}

type DialogKey = Pick<KeyboardEvent, "key" | "repeat" | "metaKey" | "ctrlKey" | "shiftKey" | "preventDefault" | "stopImmediatePropagation">;

/** Keys of an open dialog, seen before anyone else's listener. Tab is moved by
    hand, which also covers webviews that do not tab to buttons. */
export function dialogKey(e: DialogKey, card: { querySelectorAll: (selectors: string) => ArrayLike<unknown> }, active: unknown, dismiss: () => void) {
  if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === "k") {
    e.preventDefault();
    e.stopImmediatePropagation(); // the palette must not open over the dialog
  } else if (e.key === "Enter" && e.repeat) {
    e.preventDefault(); // a held Enter would press the button focus has just moved to
  } else if (e.key === "Escape") {
    e.preventDefault();
    dismiss();
  } else if (e.key === "Tab") {
    e.preventDefault();
    const stops = Array.from(card.querySelectorAll("button:not([disabled]), [tabindex='0']")) as { focus: () => void }[];
    const at = stops.indexOf(active as { focus: () => void });
    const step = e.shiftKey ? -1 : 1;
    const next = at < 0 ? (e.shiftKey ? stops.length - 1 : 0) : (at + step + stops.length) % stops.length;
    stops[next]?.focus();
  }
}

/* ── Views ── */

const wrap: CSSProperties = { minWidth: 0, overflowWrap: "anywhere" };
/** A `.btn` whose label may be long. */
const longButton: CSSProperties = { width: "100%", height: "auto", minHeight: 40, paddingBlock: 9, whiteSpace: "normal", overflowWrap: "anywhere" };
const errorText: CSSProperties = { color: "color-mix(in srgb, #b5604f 70%, var(--ink))", fontSize: 13.5, margin: "12px 0 0" };

interface DialogCardProps {
  copy: AskCopy;
  titleId: string;
  working: boolean;
  /** This dialog's submission is out: closing no longer cancels anything. */
  sending: boolean;
  refusal: string | null;
  onCancel: () => void;
  onConfirm: () => void;
  cardRef?: Ref<HTMLDivElement>;
  cancelRef?: Ref<HTMLButtonElement>;
  bodyRef?: Ref<HTMLDivElement>;
  /** The text overflows, so it takes a Tab stop to be scrolled by keyboard. */
  scrolls?: boolean;
}

export function DialogCard({ copy, titleId, working, sending, refusal, onCancel, onConfirm, cardRef, cancelRef, bodyRef, scrolls }: DialogCardProps) {
  return (
    <div ref={cardRef} className="modal-card" role="dialog" aria-modal="true" aria-labelledby={titleId}
      style={{ ...wrap, display: "flex", flexDirection: "column", maxHeight: "calc(100vh - 48px)" }}>
      {/* Only the text scrolls: the buttons stay in sight. */}
      <div ref={bodyRef} tabIndex={scrolls ? 0 : undefined} style={{ overflowY: "auto", minHeight: 0 }}>
        <h2 id={titleId} className="modal-title" style={{ display: "block" }}>{copy.title}</h2>
        {copy.lines.map((line) => <p key={line} className="muted" style={{ fontSize: 13.5, lineHeight: 1.55, margin: "10px 0 0" }}>{line}</p>)}
      </div>
      <div aria-live="polite">
        {working ? <span style={SR_ONLY as CSSProperties}>{WORKING}</span> : refusal && <p style={errorText}>{refusal}</p>}
      </div>
      <div style={{ display: "flex", gap: 10, marginTop: 16, justifyContent: "flex-end", flexWrap: "wrap", flexShrink: 0 }}>
        <button ref={cancelRef} type="button" className="btn" onClick={onCancel}>{sending ? "Close" : "Cancel"}</button>
        <button type="button" className="btn btn-primary" disabled={working} onClick={onConfirm}>{working ? WORKING : copy.action}</button>
      </div>
    </div>
  );
}

export function StaleNotice({ onRetry }: { onRetry: () => void }) {
  return (
    <div className="update-banner" role="status">
      <Icon name="info" size={16} />
      <span className="ub-text">{STALE}</span>
      <button type="button" className="ub-btn" onClick={onRetry}>Try again</button>
    </div>
  );
}

interface SplitPageViewProps {
  page: SplitPage;
  heading: string;
  libraryName?: string;
  path: string;
  working: boolean;
  nameOf: (id: string) => string | undefined;
  onRetry: () => void;
  onRetryRefresh: () => void;
  onOpen: (id: string) => void;
  onAsk: (opener: HTMLButtonElement) => void;
}

export function SplitPageView({ page, heading, libraryName, path, working, nameOf, onRetry, onRetryRefresh, onOpen, onAsk }: SplitPageViewProps) {
  const folder = "folder" in page ? page.folder : null;
  const members = folder?.members ?? [];
  return (
    <div className="content-inner fade-in" style={{ maxWidth: 880 }}>
      <div className="page-head">
        <div style={wrap}>
          <h1 className="page-title" tabIndex={-1}>{heading}</h1>
          {libraryName && <p className="page-sub">{libraryName}</p>}
          {path && <p className="file-sub" style={{ marginTop: 3 }}>{path}</p>}
        </div>
        {folder && (
          <button type="button" className="btn" disabled={working} onClick={(e) => onAsk(e.currentTarget)}>
            {working ? WORKING : page.kind === "dormant" ? "Forget this split" : "Regroup"}
          </button>
        )}
      </div>

      {page.kind === "stale" && <StaleNotice onRetry={onRetryRefresh} />}
      {page.kind === "loading" && <p className="muted" role="status">Loading…</p>}
      {page.kind === "error" && (
        <div style={wrap}>
          <p role="alert" style={errorText}>{page.error}</p>
          <button type="button" className="btn btn-sm" style={{ marginTop: 10 }} onClick={onRetry}>Retry</button>
        </div>
      )}
      {page.kind === "gone" && <p className="muted">This folder isn't split.</p>}
      {page.kind === "dormant" && <p className="muted" style={{ marginBottom: 14 }}>A folder above this one is listed as one model, so this split has no effect.</p>}
      {page.kind === "active" && members.length === 0 && <p className="muted">No models are listed for this folder right now.</p>}

      {members.length > 0 && (
        <div className="panel">
          <div className="panel-h">{nModels(members.length)}</div>
          {members.map((m) => (
            <button key={m.id} type="button" className="part-row" onClick={() => onOpen(m.id)}>
              <div className="file-ico"><Icon name={m.kind === "file" ? "cube" : "folder"} size={17} /></div>
              <div style={{ ...wrap, flex: 1 }}>
                <div className="file-name">{nameOf(m.id) ?? m.rel}</div>
                <div className="file-sub">{m.rel}</div>
              </div>
              <span className="faint" style={{ fontSize: 12.5, flexShrink: 0 }}>{m.kind === "file" ? "File" : "Folder"}</span>
            </button>
          ))}
        </div>
      )}
    </div>
  );
}

/** The model page's split button and link; nothing when it has neither. */
export function SplitPanel({ preview, link, working, onSplit, onOpen }: {
  preview?: SplitPreview;
  link?: SplitLink;
  working: boolean;
  onSplit: (opener: HTMLButtonElement, preview: SplitPreview) => void;
  onOpen: (link: SplitLink) => void;
}) {
  if (!preview && !link) return null;
  return (
    <div className="panel">
      {preview && (
        <button type="button" className="btn" style={longButton} disabled={working} onClick={(e) => onSplit(e.currentTarget, preview)}>
          <Icon name="layers" size={16} /> {working ? WORKING : `Split into ${nModels(preview.models)}…`}
        </button>
      )}
      {link && (
        <button type="button" className="btn" style={{ ...longButton, marginTop: preview ? 10 : 0 }} onClick={() => onOpen(link)}>
          <Icon name="folder" size={16} /> {`In split folder ‘${link.name}’`}
        </button>
      )}
    </div>
  );
}

/** The Libraries page's choices: each only leads to its page. */
export function SplitChoices({ list, libraryName, onOpen, onRetry }: {
  list: SplitList | null;
  libraryName: (lib: string) => string | undefined;
  onOpen: (choice: SplitLink) => void;
  onRetry: () => void;
}) {
  const items = list?.items ?? [];
  if (list?.state === "ready" && items.length === 0) return null;
  return (
    <div className="panel" style={{ marginTop: 18 }}>
      <div className="panel-h"><Icon name="layers" size={18} /> Split folders</div>
      {items.map((c) => (
        <button key={JSON.stringify([c.lib, c.rel])} type="button" className="part-row" onClick={() => onOpen(c)}>
          <div style={{ ...wrap, flex: 1 }}>
            <div className="file-name">{c.name}</div>
            <div className="file-sub">{[libraryName(c.lib), c.rel].filter(Boolean).join(" · ")}</div>
          </div>
          <Icon name="chevronRight" size={16} style={{ color: "var(--ink-3)", flexShrink: 0 }} />
        </button>
      ))}
      {(!list || (list.state === "loading" && items.length === 0)) && <p className="muted" role="status">Loading…</p>}
      {list?.state === "error" && (
        <div style={wrap}>
          <p role="alert" style={errorText}>{list.error}</p>
          <button type="button" className="btn btn-sm" style={{ marginTop: 10 }} onClick={onRetry}>Retry</button>
        </div>
      )}
    </div>
  );
}

/** In place of a model page whose model a split took off the list. */
export function ReplacedView({ split, libraryName, onOpen }: { split: SplitKey; libraryName?: string; onOpen: () => void }) {
  const name = baseName(split.rel) || libraryName;
  return (
    <div className="content-inner fade-in">
      <div className="empty" style={{ overflowWrap: "anywhere" }}>
        <Icon name="layers" size={36} style={{ opacity: 0.4 }} />
        <h1 className="page-title" tabIndex={-1} style={{ margin: "12px 0 18px" }}>Folder split.</h1>
        <button type="button" className="btn btn-primary" style={{ ...longButton, width: "auto", maxWidth: "100%" }} onClick={onOpen}>
          {name ? `In split folder ‘${name}’` : "Open split folder"}
        </button>
      </div>
    </div>
  );
}

/* ── Connected to the store ── */

interface Asked {
  ask: SplitAsk;
  lib: string;
  opener: HTMLButtonElement;
  run: () => Promise<EditOutcome<SplitResult | RegroupResult>>;
}

function SplitDialog({ ask, lib, opener, run, page, onClose }: Asked & { page: Route; onClose: () => void }) {
  const busy = useApp((s) => !!s.edits[lib]);
  const [sending, setSending] = useState(false);
  const [refusal, setRefusal] = useState<string | null>(null);
  const [scrolls, setScrolls] = useState(false);
  const cardRef = useRef<HTMLDivElement>(null);
  const cancelRef = useRef<HTMLButtonElement>(null);
  const bodyRef = useRef<HTMLDivElement>(null);
  const inFlight = useRef(false);
  /** Dismissed or taken off screen: a late outcome is no longer this dialog's. */
  const over = useRef(false);
  const titleId = useId();

  // Close, Escape and the scrim. Leaving the screen is not a dismissal: the store
  // already lets go of a submission when the route changes.
  const dismiss = () => {
    if (inFlight.current) useApp.getState().closeEdit(lib);
    over.current = true;
    onClose();
  };
  const confirm = async () => {
    if (inFlight.current) return;
    inFlight.current = true;
    cancelRef.current?.focus(); // the action is about to be disabled
    setSending(true);
    setRefusal(null);
    const outcome = await run();
    inFlight.current = false;
    if (over.current) return;
    if (outcome.outcome !== "refused") return onClose();
    setSending(false);
    setRefusal(outcome.message);
  };

  const dismissRef = useRef(dismiss);
  dismissRef.current = dismiss;
  useEffect(() => {
    const card = cardRef.current!;
    over.current = false;
    cancelRef.current?.focus();
    const onKey = (e: KeyboardEvent) => dialogKey(e, card, document.activeElement, () => dismissRef.current());
    window.addEventListener("keydown", onKey, true);
    return () => {
      window.removeEventListener("keydown", onKey, true);
      over.current = true;
      // After the next screen is up. StrictMode's trial unmount leaves the card in
      // the document, and then focus stays where it is.
      setTimeout(() => {
        if (card.isConnected) return;
        const back = focusTarget(opener, useApp.getState().route === page);
        if (back) back.focus();
        else focusHeading();
      }, 0);
    };
  }, []);
  useLayoutEffect(() => {
    const body = bodyRef.current;
    if (body) setScrolls(body.scrollHeight > body.clientHeight);
  });

  // On the body: the screens fade in with a transform, which would pin a fixed
  // scrim to the scrolled page instead of the window. Just under the toast, so
  // one said while the dialog is open (a forgotten split) can be read.
  return createPortal(
    <div className="modal-scrim" style={{ zIndex: 199 }} onMouseDown={(e) => { if (e.target === e.currentTarget) { e.preventDefault(); dismiss(); } }}>
      <DialogCard copy={askCopy(ask)} titleId={titleId} working={busy || sending} sending={sending} refusal={refusal}
        onCancel={dismiss} onConfirm={() => void confirm()} cardRef={cardRef} cancelRef={cancelRef} bodyRef={bodyRef} scrolls={scrolls} />
    </div>,
    document.body,
  );
}

/** A screen's dialog: `open` it from a button, render `dialog`. It belongs to the
    page it was opened on and goes when the route changes. */
export function useSplitDialog() {
  const route = useApp((s) => s.route);
  const [asked, setAsked] = useState<(Asked & { page: Route }) | null>(null);
  return {
    open: (next: Asked) => setAsked({ ...next, page: useApp.getState().route }),
    dialog: asked && asked.page === route ? <SplitDialog {...asked} onClose={() => setAsked(null)} /> : null,
  };
}

/** Read the list again; the notice's button leaves with the notice. */
function retryRefresh() {
  void useApp.getState().retryRefresh().then(() => {
    setTimeout(() => {
      if (!useApp.getState().stale && document.activeElement === document.body) focusHeading();
    }, 0);
  });
}

/** The notice for a committed edit the list could not be read after. */
export function EditNotice() {
  const show = useApp((s) => globalNotice(s.stale, s.route, s.splitView));
  return show ? <StaleNotice onRetry={retryRefresh} /> : null;
}

export function ReplacedModel({ split }: { split: SplitKey }) {
  const libraryName = useApp((s) => s.libraries.find((l) => l.id === split.lib)?.name);
  const nav = useApp((s) => s.nav);
  // The page it replaces took the focus with it: say where the user now is.
  useEffect(() => {
    if (!document.activeElement || document.activeElement === document.body) focusHeading();
  }, []);
  return <ReplacedView split={split} libraryName={libraryName} onOpen={() => nav({ name: "split", lib: split.lib, rel: split.rel })} />;
}

export function SplitFolderScreen({ lib, rel }: SplitKey) {
  const view = useApp((s) => s.splitView);
  const library = useApp((s) => s.libraries.find((l) => l.id === lib));
  const rows = useApp((s) => s.data.MODELS);
  const working = useApp((s) => !!s.edits[lib]);
  const nav = useApp((s) => s.nav);
  const load = useApp((s) => s.getSplitFolder);
  const { open, dialog } = useSplitDialog();
  useEffect(() => { void load(lib, rel); }, [lib, rel, load]);

  const page = splitPage(view, { lib, rel });
  const heading = splitHeading(page, { lib, rel }, library?.name);
  return (
    <>
      <SplitPageView
        page={page}
        heading={heading}
        libraryName={library?.name}
        path={folderPath(library?.path, rel)}
        working={working}
        nameOf={(id) => rows.find((m) => m.id === id)?.name}
        onRetry={() => void load(lib, rel)}
        onRetryRefresh={retryRefresh}
        onOpen={(id) => nav({ name: "model", id })}
        onAsk={(opener) => {
          if (!("folder" in page)) return;
          open({ opener, lib, ask: folderAsk({ ...page.folder, name: heading }), run: () => useApp.getState().regroupFolder(lib, rel) });
        }}
      />
      {dialog}
    </>
  );
}
