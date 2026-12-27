/* Library.tsx — home grid with faceted filters and active-filter pills. */

import { useMemo, useState } from "react";
import { Icon } from "../components/Icons";
import { FiltersPanel, Toolbar } from "../components/filters";
import { SearchGrid } from "../components/SearchGrid";
import { useDataset, applyFilters, printStatusLabel } from "../data/dataset";
import { DEFAULT_FILTERS } from "../data/types";
import { useApp } from "../lib/store";
import { searchView } from "../lib/search";
import { fmtNum } from "../lib/format";
import type { Filters, Model } from "../data/types";

export function LibraryScreen() {
  const query = useApp((s) => s.query);
  const settled = useApp((s) => s.settled);
  const fav = useApp((s) => s.fav);
  const onFav = useApp((s) => s.toggleFav);
  const nav = useApp((s) => s.nav);
  const S = useDataset();

  const [view, setView] = useState<"grid" | "list">("grid");
  const [f, setF] = useState<Filters>(DEFAULT_FILTERS);
  const [showFilters, setShowFilters] = useState(true);
  // Memoized so an O(n) scan + sort over the whole library only re-runs when the
  // dataset, filters, or the settled search actually change — not on every
  // unrelated re-render. The list is computed from the settled search, never from
  // the text in the box.
  const search = searchView(query, settled);
  const results = useMemo(() => applyFilters(S.MODELS, search.listQuery, f, search.listIds), [S.MODELS, f, settled]);
  const onOpen = (m: Model) => nav({ name: "model", id: m.id });

  const activePills: [keyof Filters, string | boolean, string][] = [
    ...f.status.map((s) => ["status", s, printStatusLabel(s)] as [keyof Filters, string, string]),
    ...f.tags.map((t) => ["tags", t, t] as [keyof Filters, string, string]),
    ...f.types.map((t) => ["types", t, t.toUpperCase()] as [keyof Filters, string, string]),
    ...f.licenses.map((t) => ["licenses", t, t] as [keyof Filters, string, string]),
    ...(f.supportFree ? ([["supportFree", true, "support-free"]] as [keyof Filters, boolean, string][]) : []),
  ];
  const removePill = (key: keyof Filters, val: string | boolean) =>
    setF((s) => key === "supportFree"
      ? { ...s, supportFree: false }
      : { ...s, [key]: (s[key] as string[]).filter((x) => x !== val) });

  return (
    <div className="content-inner fade-in">
      <div className="page-head">
        <div>
          <h1 className="page-title">Library</h1>
          <p className="page-sub">{fmtNum(S.stats.models)} models · {fmtNum(S.stats.files)} files · {fmtNum(S.stats.filament)}g of filament catalogued</p>
        </div>
        <div className="stat-row" style={{ maxWidth: 360 }}>
          <div className="stat"><div className="v">{fmtNum(S.CREATORS.length)}</div><div className="k">creators</div></div>
          <div className="stat"><div className="v">{fmtNum(S.COLLECTIONS.length)}</div><div className="k">collections</div></div>
        </div>
      </div>

      {S.MODELS.length === 0 ? (
        <div className="empty">
          <Icon name="folder" size={40} style={{ opacity: 0.4 }} />
          <p style={{ marginTop: 14, fontWeight: 700, fontSize: 16 }}>No models yet</p>
          <p style={{ fontSize: 13.5, maxWidth: 360, margin: "6px auto 0" }}>
            Mount a folder of 3D files and Trove will index it in place — nothing is moved or modified.
          </p>
          <button className="btn btn-primary" style={{ marginTop: 18 }} onClick={() => nav({ name: "storage", openAdd: true })}>
            <Icon name="folder" size={17} /> Mount a folder
          </button>
        </div>
      ) : (
      <>
      <Toolbar view={view} setView={setView} count={results.length} showFilters={showFilters} onToggleFilters={() => setShowFilters(!showFilters)} />

      {activePills.length > 0 && (
        <div className="active-filters">
          {activePills.map(([k, v, l]) => (
            <span key={String(k) + String(v)} className="fpill">{l}<button onClick={() => removePill(k, v)}><Icon name="x" size={13} /></button></span>
          ))}
          <button className="btn btn-ghost btn-sm" onClick={() => setF(DEFAULT_FILTERS)}>Clear all</button>
        </div>
      )}

      {showFilters
        ? <div className="with-filters">
            <FiltersPanel f={f} setF={setF} models={S.MODELS} />
            <SearchGrid search={search} models={results} view={view} onOpen={onOpen} fav={fav} onFav={onFav} />
          </div>
        : <SearchGrid search={search} models={results} view={view} onOpen={onOpen} fav={fav} onFav={onFav} />}
      </>
      )}
    </div>
  );
}
