/* filters.tsx — FacetGroup, FiltersPanel, Toolbar. */

import { useId, useMemo, useState, type ReactNode, type Dispatch, type SetStateAction } from "react";
import { Icon } from "./Icons";
import { useDataset, PRINT_STATUSES, countPrintStatuses } from "../data/dataset";
import { fmtNum } from "../lib/format";
import type { Filters, Model, PrintStatus } from "../data/types";

/** A collapsible filter group. Starts collapsed so the panel opens as a short
    list of headings; pass `defaultOpen` for a group that has a filter set, so an
    active filter is never hidden. */
export function FacetGroup({ title, children, defaultOpen = false }: { title: ReactNode; children: ReactNode; defaultOpen?: boolean }) {
  const [open, setOpen] = useState(defaultOpen);
  const bodyId = useId();
  return (
    <div className="facet">
      <button type="button" className="facet-h" aria-expanded={open} aria-controls={bodyId} onClick={() => setOpen(!open)}>
        {title}<Icon name={open ? "chevronDown" : "chevronRight"} size={16} style={{ color: "var(--ink-3)" }} />
      </button>
      <div className="facet-body" id={bodyId} hidden={!open}>{children}</div>
    </div>
  );
}

interface FiltersPanelProps {
  f: Filters;
  setF: Dispatch<SetStateAction<Filters>>;
  models: Model[];
}

export function FiltersPanel({ f, setF, models }: FiltersPanelProps) {
  const S = useDataset();
  // One pass over the library to tally every facet, memoized on the dataset.
  // Previously each `count()` re-scanned all models, ~26× per render (every
  // keystroke / toggle) — O(facets × models). Now it's O(models), cached.
  const counts = useMemo(() => {
    const tags: Record<string, number> = {};
    const types: Record<string, number> = {};
    const licenses: Record<string, number> = {};
    let supportFree = 0;
    for (const m of models) {
      if (!m.supports) supportFree++;
      for (const t of m.tags) tags[t] = (tags[t] ?? 0) + 1;
      // Slim grid models carry `fileTypes`; mock falls back to the full files array.
      const ftypes = m.fileTypes ?? [...new Set(m.files.map((fl) => fl.type))];
      for (const ft of ftypes) types[ft] = (types[ft] ?? 0) + 1;
      if (m.license) licenses[m.license] = (licenses[m.license] ?? 0) + 1;
    }
    return { tags, types, licenses, supportFree };
  }, [models]);
  const statusCounts = useMemo(() => countPrintStatuses(models), [models]);
  const toggle = (key: "tags" | "types" | "licenses", val: string) =>
    setF((s) => ({ ...s, [key]: s[key].includes(val) ? s[key].filter((x) => x !== val) : [...s[key], val] }));
  const toggleStatus = (val: PrintStatus) =>
    setF((s) => ({ ...s, status: s.status.includes(val) ? s.status.filter((x) => x !== val) : [...s.status, val] }));
  return (
    <div className="facets">
      <FacetGroup title="Print status" defaultOpen={f.status.length > 0}>
        {PRINT_STATUSES.map((st) => (
          <label key={st.id} className="check">
            <input type="checkbox" checked={f.status.includes(st.id)} onChange={() => toggleStatus(st.id)} />
            <span className="box"><Icon name="check" size={13} /></span>{st.label}
            <span className="ct">{fmtNum(statusCounts[st.id])}</span>
          </label>
        ))}
      </FacetGroup>
      <FacetGroup title="Print readiness" defaultOpen={f.supportFree}>
        <label className="check">
          <input type="checkbox" checked={f.supportFree} onChange={() => setF((s) => ({ ...s, supportFree: !s.supportFree }))} />
          <span className="box"><Icon name="check" size={13} /></span>Support-free only
          <span className="ct">{fmtNum(counts.supportFree)}</span>
        </label>
      </FacetGroup>
      <FacetGroup title="Tags" defaultOpen={f.tags.length > 0}>
        {S.ALL_TAGS.slice(0, 10).map((t) => (
          <label key={t} className="check">
            <input type="checkbox" checked={f.tags.includes(t)} onChange={() => toggle("tags", t)} />
            <span className="box"><Icon name="check" size={13} /></span>{t}
            <span className="ct">{fmtNum(counts.tags[t] ?? 0)}</span>
          </label>
        ))}
      </FacetGroup>
      <FacetGroup title="File type" defaultOpen={f.types.length > 0}>
        {S.FILE_TYPES.map((t) => (
          <label key={t} className="check">
            <input type="checkbox" checked={f.types.includes(t)} onChange={() => toggle("types", t)} />
            <span className="box"><Icon name="check" size={13} /></span><span className="spool-mono" style={{ textTransform: "uppercase" }}>{t}</span>
            <span className="ct">{fmtNum(counts.types[t] ?? 0)}</span>
          </label>
        ))}
      </FacetGroup>
      <FacetGroup title="License" defaultOpen={f.licenses.length > 0}>
        {S.LICENSES.map((t) => (
          <label key={t} className="check">
            <input type="checkbox" checked={f.licenses.includes(t)} onChange={() => toggle("licenses", t)} />
            <span className="box"><Icon name="check" size={13} /></span>{t}
            <span className="ct">{fmtNum(counts.licenses[t] ?? 0)}</span>
          </label>
        ))}
      </FacetGroup>
    </div>
  );
}

interface ToolbarProps {
  view: "grid" | "list";
  setView: (v: "grid" | "list") => void;
  count: number;
  onToggleFilters?: () => void;
  showFilters?: boolean;
  hideFilterToggle?: boolean;
}

export function Toolbar({ view, setView, count, onToggleFilters, showFilters, hideFilterToggle }: ToolbarProps) {
  return (
    <div className="list-toolbar">
      <span className="result-count">{fmtNum(count)} model{count !== 1 ? "s" : ""}</span>
      {!hideFilterToggle && (
        <button className="btn btn-sm" onClick={onToggleFilters}>
          <Icon name="filter" size={16} /> {showFilters ? "Hide" : "Filters"}
        </button>
      )}
      <div className="spacer" />
      <div className="seg">
        <button className={view === "grid" ? "is-active" : ""} onClick={() => setView("grid")}><Icon name="grid" size={16} /></button>
        <button className={view === "list" ? "is-active" : ""} onClick={() => setView("list")}><Icon name="rows" size={16} /></button>
      </div>
    </div>
  );
}
