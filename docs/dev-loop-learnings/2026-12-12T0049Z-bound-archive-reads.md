### 2026-12-12 — Bound archive work at the actual reads

**Context:** PR #11 split 2, session `trove-pr11-split2-status-plates`, U4
review F1/F2: the zip crate could select an end record outside a tail-only
preflight. The existing `docs/decisions.md` entry "2026-12-09 — 3MF parses in a
worker with our own reader, behind size caps" also documents a main-thread freeze.
`get_plates` (`src-tauri/src/index.rs:2163` in the commit that adds this file) offloads the read to a blocking pool.
**Tags:** Tauri, zip, untrusted archives, preflight, blocking, byte budget
**Affected paths:** `src-tauri/src/plates.rs`, `src-tauri/src/index.rs::get_plates`
**Learning:** A tail preflight cannot predict every end record the zip library may select, so it cannot alone bound archive opening.
**How to apply:** Bound untrusted archives where the library actually reads, with a byte-capped reader around archive opening and one shared decompression budget, because a tail-only preflight cannot predict which end record the zip crate picks.
