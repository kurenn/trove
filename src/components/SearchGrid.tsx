/* SearchGrid.tsx — the Library/Search results: the list for the settled search, its
   status line, and the look of a list that still waits for its text. */

import { useLayoutEffect, useRef } from "react";
import { ModelResults } from "./cards";
import { searchStatus, SR_ONLY, type SearchView } from "../lib/search";
import { useApp } from "../lib/store";
import type { Model } from "../data/types";

/** Scroll the content pane to the top when `k` changes, so a new list starts at
    its first row. The mount and a re-ask of the same text leave the scroll alone. */
function ScrollTopOn({ k }: { k: string }) {
  const ref = useRef<HTMLSpanElement>(null);
  const last = useRef(k);
  useLayoutEffect(() => {
    if (last.current === k) return;
    last.current = k;
    // "instant": the pane scrolls smoothly by default, and the new list must not glide.
    ref.current?.closest(".content")?.scrollTo({ top: 0, behavior: "instant" });
  }, [k]);
  return <span ref={ref} hidden />;
}

type Props = React.ComponentProps<typeof ModelResults> & { search: SearchView };

export function SearchGrid({ search, onOpen, ...rest }: Props): JSX.Element {
  // Cmd-K covers the grid and has its own status line, so only one of them speaks.
  const searchOpen = useApp((s) => s.searchOpen);
  // A pending list answers an older text: it opens nothing. Favourites act on the
  // card shown, so they are left alone.
  const gated = (m: Model) => { if (!search.pending) onOpen(m); };
  const failed = search.failed && !search.pending;

  // `minWidth: 0` on both boxes: inside `.with-filters` they sit in the `1fr`
  // column, which their content must not widen.
  return (
    <div style={{ minWidth: 0 }}>
      <ScrollTopOn k={search.listQuery} />
      <div role="status" style={failed ? { fontSize: 13, fontWeight: 600, marginBottom: 12 } : SR_ONLY}>
        {searchOpen ? "" : searchStatus(search, rest.models.length)}
      </div>
      <div aria-busy={search.pending} style={{ minWidth: 0, opacity: search.pending ? 0.55 : 1, transition: "opacity 120ms" }}>
        <ModelResults {...rest} onOpen={gated} />
      </div>
    </div>
  );
}
