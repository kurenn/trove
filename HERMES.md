# Trove — architect brief

Trove is a self-hosted, cross-platform desktop app (Tauri v2) that indexes folders of
3D-print model files in place, strictly read-only, and browses them with search,
auto-tagging, collections, an in-app 3D viewer and a global Quick Find launcher.
Public repo `kurenn/trove` (MIT), released through GitHub Releases with signed in-app
updates; the landing site trove.spoolr.io is GitHub Pages served from `docs/` on `main`.

This file is the brief for planning, scoping and review. It complements `CLAUDE.md`
and does not replace it: `CLAUDE.md` is the implementer contract (commands,
conventions, verification harness, release steps) and stays fully in effect for
Claude Code and for any work delegated here. Hermes reads this file first, so read
`CLAUDE.md` as well before planning or delegating anything non-trivial.

## Stack & entry points

- Shell: Tauri v2, two windows (`main` + transparent always-on-top `launcher`).
  Rust entry `src-tauri/src/lib.rs` (plugins, window events, DB open, run loop).
- Backend: `src-tauri/src/index.rs` (scan, grouping, FTS, dataset, most commands),
  `db.rs` (schema), `thumbgen.rs` (native STL rasterizer), `watch.rs`, `quickfind.rs`,
  `model.rs` (serde mirrors of `src/data/types.ts`).
- Frontend: React 18 + TypeScript + Vite + Zustand + Three.js. Entry `src/main.tsx`;
  store `src/lib/store.ts`; Tauri bridge `src/lib/tauri.ts`.
- Versions are kept in lockstep across `package.json`, `src-tauri/Cargo.toml` and
  `src-tauri/tauri.conf.json`; derive the current one from any of them.

## Commands

Full list and caveats are in `CLAUDE.md`. The gates CI runs on every PR and push to
`main` (`.github/workflows/ci.yml`):

| Task | Command |
|---|---|
| frontend tests | `npm test` (vitest, Node env, no jsdom) |
| typecheck | `npx tsc --noEmit` |
| backend tests | `cargo test --lib --manifest-path src-tauri/Cargo.toml` |
| build | `npm run build` (the bundle, `npm run tauri build`, is release-only) |
| run UI on mock data | `npm run dev` → http://localhost:1420 |

There is no lint or format config in the repo; don't invent one per task.
Backend tests need the Tauri Linux system libraries. Where
`pkg-config --exists webkit2gtk-4.1` fails, `cargo test` cannot build, so either
install the packages listed in the CI `backend` job or rely on that job.

## Architectural invariants

These are the calls that are expensive to reverse. Each one has its reasoning and
rejected alternatives in `docs/decisions.md`. Treat a change that bends one as an
architecture decision, not an implementation detail.

- Read-only, forever. Nothing writes inside a user's library: cache goes to
  `app_cache_dir`, DB to `app_data_dir`.
- Browsing is 100% local. The grid reads only SQLite plus the local thumbnail cache,
  and never streams originals or meshes off a share while browsing. That is why
  thumbnails are produced at index time (native STL raster, folder images, embedded
  `.3mf`/`.blend` previews), with the webview renderer left only as the OBJ fallback.
- The DB mutex is global. Scans walk with no lock held and write in short batches.
  Any slow work inside a per-item loop has to recheck cancellation granularity and
  lock hold time (see the legacy learnings archive).
- Network mounts are never auto-watched. Detection is per OS in
  `index.rs::is_network_path`: statfs on macOS, mountinfo fstype on Linux, and
  unimplemented on Windows, which assumes local.
- Index versioning. `SCAN_VERSION` (grouping/naming/preview logic) and `FTS_VERSION`
  (indexed search text) live in `index.rs`. Bumping `SCAN_VERSION` raises the
  in-app Reindex banner, and its copy names the release's changes, so update the copy
  when you bump it. Startup never auto-rescans.
- No new dependency without a stated reason. The rasterizer was hand-written rather
  than adding a crate, deliberately.

## Critical paths

- The user's library: any code path that opens files for writing, or spawns
  processes, must not be able to touch it.
- Shared data dir: `npm run tauri dev` and the installed app share
  `io.spoolr.trove` (`trove.db` + thumbs cache). Deleting it in a test wipes the
  operator's real library. Use a throwaway mount via `TROVE_DEV_MOUNT`.
- Schema: `src-tauri/src/db.rs` migrates with `CREATE TABLE IF NOT EXISTS` plus
  idempotent `ALTER TABLE ... ADD COLUMN` on open. There is no down-migration, and
  installed users upgrade in place.
- Capabilities: `src-tauri/capabilities/default.json` controls the opener path
  allowlist. Widening it widens what the webview can open.
- Release & updates: `.github/workflows/release.yml`, the updater `pubkey` in
  `tauri.conf.json`, and the signing keys in repo Actions secrets. Losing or rotating
  those keys breaks updates for every installed copy. Never tag, build or publish a
  release without the operator's explicit OK.

## Delivery

Work lands as a feature branch and a PR into `main`, merged by the operator.
`CHANGELOG.md` gets an entry for user-visible changes. Before scoping work that
touches indexing, search or thumbnails, check open PRs (`gh pr list -R kurenn/trove`),
since large feature branches have run in parallel before.

## Context pointers

- Implementer contract: `CLAUDE.md` (read alongside this file).
- Decisions: `docs/decisions.md`. It includes an "Open" list of calls that were never
  written down.
- Dev-loop learnings: `docs/dev-loop-learnings/` (format and retrieval in its
  `README.md`), plus the legacy archive `docs/dev-loop-learnings.md`, which is also
  searched.
- Historical plan for the STL thumbnail work: `PLAN.md`.
- Also read by other agents: only `CLAUDE.md` exists (no `AGENTS.md`). This file is
  new, reconciled from `CLAUDE.md`, `docs/decisions.md`, CI config and the code.
