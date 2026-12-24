### 2026-12-24 — A second reader exposes partial writes

**Context:** Recorded 2026-12-24, giving search its own connection: the scan-end
prune (one autocommit delete per model) and FTS rebuild (three autocommit
statements) would have been visible half done. Tests `prune_is_one_commit` and
`fts_rebuild_keeps_old_rows_when_it_fails_half_way` cover the fix.
**Tags:** SQLite, transactions, concurrency, search, rollback
**Affected paths:** src-tauri/src/index.rs::reconcile_removed, src-tauri/src/index.rs::rebuild_fts_atomic
**Learning:** A second SQLite connection can see each commit from the writer.
A loop of separately committed deletes, or a delete followed by separately
committed inserts, can expose a half-finished state that one app mutex around
readers and writers hid.
**How to apply:** Before adding a second reader, put each such logical write in
one transaction. Test that a failure partway through leaves the old state intact.
