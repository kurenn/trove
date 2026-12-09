### 2026-12-04 — Verify upstream paths before naming an error cause

**Context:** Split 1 of kurenn/trove#11 (dev-loop session
`trove-pr11-split1-fixes`, 2026-12-04). The port added a cause-specific fallback
caption, "no 3D model in this file", for files that parse with no geometry. Unit
review found that the OBJ branch of `loadMesh` fetched without checking
`res.ok`, so a 404 page parsed to an empty scene (probe: `children=0`,
`hasGeometry=false`) and a missing file would have been labelled empty. A test
written first failed with exactly that message; the fix checks `res.ok` before
parsing (`src/three/loaders.ts`, OBJ branch), tested in
`src/three/loaders.test.ts` ("reports a missing OBJ as unavailable rather than
empty").
**Tags:** error messages, failure paths, fetch, parsing, regression tests
**Affected paths:** `src/three/loaders.ts`, `src/three/loaders.test.ts`, `src/three/Viewer.tsx`
**Learning:** A cause-specific error message is only as true as its weakest upstream failure path: an unchecked fetch let a missing OBJ file reach the empty-parse path and falsely claim it contained no 3D model.
**How to apply:** Before adding copy that names a cause, trace every path reaching it and test upstream failures separately; use a generic fallback when the cause is not established.
