# Decisions

Architecture and product decisions, with the reasoning and what was rejected.

`CLAUDE.md` says *what* the conventions are. This file says *why*, what we turned
down, and what we're still unsure about — the things that are expensive to
re-derive in six months and invisible in a diff.

**Entry format.** Newest first.

```
## YYYY-MM-DD — <the decision, stated as a claim>
**Decision:** what we do now.
**Because:** the forcing reason. Name the failure it avoids.
**Rejected:** the alternatives and why they lost. This field is the point —
an entry without it degrades into a list of things we like.
**Unsure about:** open doubt. Blank is suspicious; most decisions have some.
**Affects:** the surface it constrains.
```

Supersede rather than delete: write a new entry and say which one it replaces.

---

## 2026-12-30 — Files that differ only in format are one part, grouped when the index is read

**Decision:** Within a model, STL, OBJ, 3MF and STEP files whose stored paths match
up to the extension are one part. The library card and the model page cut that key
with the same function, `part_key`, each time they read. No grouping is stored, so
there is no `SCAN_VERSION` bump and no reindex.

The match is exact, capitals included, in the folder and in the name; the
extension is not part of it. The key is cut from the stored text: the row's file
name locates the last dot, so dots in folder names cannot count, and a Windows
path gives the same key on any system.

A part lists its files as STL, OBJ, 3MF, then STEP, and within a format by size
and then name. The model page has one chosen file. The 3D view and Open folder
use it, and a live measurement is dropped when it changes. The CAD button uses it
too, unless it is a sliced `.gcode.3mf`; then it takes another file of the model,
if one fits. The slicer prefers the model's first 3MF by name that is not a
`.gcode.3mf`, whatever is chosen. Plates takes the first 3MF among the chosen
file and then the part's own files, and otherwise the model's first 3MF.

In the app, until a file has been measured, the page shows the model's stored
size, or dashes when it has none. The stored size may come from another file,
such as the mesh the thumbnail was made from.

**Because:** Listing `arm.stl` and `arm.3mf` separately counts one name twice and
repeats its row. Dropping one of the two without offering a choice would hide a
mesh or project that may differ. Capitals are kept because `Arm.stl` and
`arm.stl` can be two files on one disk.
**Rejected:** Folding versions such as `_v1` and `_v2`: a name does not say
whether a file replaces another or is another piece, and folding would hide files.
Ignoring capitals, which would merge names a disk keeps apart. Storing the grouping
at scan time, which needs a reindex. Counting parts in SQL with `rtrim`, which is a
second rule beside the Rust one and was slower in a comparison on a real index. One
query per model for the grid, which gives up its batched reads.
**Unsure about:** The stored `multi-part` tag still counts printable files, not
parts, so a model with one part in two formats carries it. Writing that model's
rows again sets the tag again as long as it has more than one printable file. The
card count reads every part file's row while the global database lock is held, so
its cost grows with the number of part files.
**Affects:** `part_key`, `file_facts` and `build_model_full` in
`src-tauri/src/index.rs`; `src/data/dataset.ts`, `src/data/mock.ts`,
`src/screens/Detail.tsx` and `src/styles/app.css`.

## 2026-12-29 — A folder is split only by the user's choice, kept in Trove's own database, and applied by reading that folder again

**Decision:** A folder listed as one model, a library root included, is split only
when the user asks. The choice is stored in `split_folders`, by library and path
below the root, and later scans of that library group by it; a choice under a folder
that is listed as one model has no effect. Split and Regroup check the folder on
disk again: they walk it if it is there, and if there are models to write, at least
two for a split, they write the rows a forced scan would write for it. Regroup also
removes the choices for folders inside the one being regrouped. Regroup only forgets
the choice when a folder above is listed as one model, or the folder is missing or
holds no model file. Trove believes a folder is missing or holds no model file only
if the library root lists something and, below the root, the nearest folder above
that is still there can be listed.

An edit refuses, changing nothing, when a path the walk could not read is at or above
an indexed file of that library. Below the chosen folder, "not found" counts as
unreadable. Some failures refuse outright: the walk cannot read the chosen folder
itself, a listing breaks off, or a folder that holds files has no readable time.
Paths are compared as the index spells them (lossily, for a name that is not UTF-8),
so a name that only shares its spelling with an indexed one refuses the edit too.
Other unreadable paths are left out.
Two folder models whose full paths have the same lossy spelling get the same id, so
an edit that would list both is refused as a whole.

An edit does not start while the same library is being scanned or edited. A rescan,
Stop or eject that arrives before the edit takes the database to write stops it, and
a change the watcher sees waits. An edit takes over from a picture repair. After an
edit that was not stopped, a new repair starts, unless another job holds the library
by then.

Rows, search text and the choice change in one transaction. The walk, the grouping
and the building of records run before the database lock. Rechecking, deleting and
inserting run under it, so during a large edit everything else on the shared
connection waits; search reads on its own. The window can stop responding for that
time, because the commands that read the list run on the main thread. The limits on
how long an edit holds the database are 1 s for the largest folder and 5 s for a
whole library, measured on copies of an index held in memory; time on a real disk is
not claimed.
**Because:** Stored rows cannot give back files the scan never listed, such as the
notes a split leaves out, so regrouping from rows would lose them. An automatic rule
would regroup libraries people already have and force a reindex. Without a choice,
grouping is unchanged.
**Rejected:** Splitting a library root, or any folder, automatically, because it
regroups what nobody asked to change. Rebuilding from stored rows while the drive is
offline, because they lack those files and anything added since the last scan. A
marker file in the library, which breaks "read-only, forever". A size cap, because it
would refuse a case that needs a split most: a whole library listed as one model
because of one stray picture or model file in its root.
**Unsure about:** How long the pause lasts on a slow disk; the limits say nothing
about it. Libraries that overlap: each has its own choices and its own claim, so a
scan of one can run during an edit of the other. The edit refuses when a model it
would list already belongs to another library, not merely because both list the same
files. A mount inside the folder that has gone away: its empty mount point reads as
an empty folder, so an edit that still has models to write drops what was listed
from the mount, as a forced scan would.
**Affects:** `split_folders` in `src-tauri/src/db.rs`; `index.rs`, `lib.rs` and
`model.rs` beside it; `src/App.tsx`, `src/data/mock.ts`, `src/data/types.ts`,
`src/lib/store.ts`, `src/lib/tauri.ts`, `src/screens/SplitFolder.tsx`,
`src/screens/Detail.tsx`, `src/screens/Storage.tsx` and `src/styles/app.css`.

## 2026-12-27 — macOS builds are signed and notarized with a pinned Developer ID

**Decision:** Release builds are signed with the maintainer's Developer ID and
notarized. The identity and team ID are pinned in `release.yml`. A release stops
before the draft if an Apple secret is missing, and fails if a finished macOS app
isn't signed by that team, or the app or its `.dmg` has no notarization ticket.
Tauri notarizes only the app, so the workflow notarizes the `.dmg` itself.
Publish a draft only if the whole run is green; otherwise delete it, because files
are uploaded before they are checked.
**Because:** An unsigned download says "Trove is damaged", the worst first
impression for an app people trust with their files. The cost that deferred this is
gone: the Developer account now exists and already signs Trawl.
**Rejected:** Falling back to an unsigned build when secrets are missing, because it
would ship the "damaged" dialog again without anyone noticing.
**Unsure about:** Upkeep. The certificate expires on 2027-12-13, and the notarization
password stops working if the Apple account password changes. Either blocks releases,
not installed copies.
**Affects:** `.github/workflows/release.yml`, `.github/release-footer.md`, install docs.
Supersedes "Unnotarized macOS builds, deliberately".

## 2026-12-27 — Recorded thumbnails count only while the cache file exists

**Decision:** Clear missing thumbnail paths at launch or after scans, and rebuild
previews when possible. Keep unfinished work pending after cancellation, an
unreachable root, or a cache/database save failure.
**Because:** Cache cleanup can leave thousands of broken paths. Startup repair is
not a rescan: it does no walk. When work is pending and the root is reachable,
it reads sources for models without thumbnails, including older failed previews.
**Rejected:** `app_data_dir` would put rebuildable images into backups; checking
files on every dataset read adds repeated I/O; forced reindex walks everything.
**Unsure about:** A source that can no longer render shows a placeholder and is
retried by later scans or another pending repair.
**Affects:** `index.rs`, startup setup, and thumbnail presentation.

---

## 2026-12-24 — A search list carries the text it answers; a pending list stays, dimmed, and opens nothing

**Decision:** Keep the answered text and its results together, separate from the
text in the box. While a new answer is pending, keep the old list dimmed and do
not open its rows. In Cmd-K, Enter in the box can wait for a successful answer;
in Quick Find it does nothing until ready. A focused button that is not a result
row keeps its own Enter.
The 2026-12-24 ranking decision determines order; this one determines which text
a list answers.
**Because:** A late answer can otherwise overwrite a newer search, and old IDs
can be used with new text. A temporary client list can have different members
and order from the ranked answer.
**Rejected:** Blanking the list or showing a spinner for each search — flicker.
Showing the client list first — a jump in members and order. Announcing every
keystroke — noise. No waiting Enter in Cmd-K — the debounce would swallow Enter
after most fast queries, and a route change is undone by Back. A waiting Enter in
Quick Find — it hands a file to another program, which cannot be undone. `inert`
on the pending list — it hides the busy cue and drops focus. Disabling result
buttons — a disabled button cannot be reached with Tab. Moving focus from row to
row — sending it back to the text box is one smaller rule. A development switch
in the app for slow and failing searches — test code would ship.
**Unsure about:** After a scrolled list shrank, headless Chrome showed one frame
without a card in each of 12 runs before this change and in none of 12 with it;
the script reads the layout, not the painted picture. WebKit was not measured.
The order of blur, hide and show in the native app was not checked.
**Affects:** `setQuery` and `reissue` in `src/lib/store.ts`, `searchView` in
`src/lib/search.ts`, `SearchGrid` and `ScrollTopOn` in `src/components/SearchGrid.tsx`,
`SearchModal` in `src/components/SearchModal.tsx`, `LibraryScreen` in
`src/screens/Library.tsx`, `SearchScreen` in `src/screens/Search.tsx`, `Launcher`
in `src/Launcher.tsx`, `qfReduce` and `qfTarget` in `src/lib/quickfind.ts`, and
`computeWindow` in `src/components/virtual.ts`. A future collection rename must
call `reissue()`.

## 2026-12-24 — Rank models in memory by name; use FTS for Quick Find files

**Decision:** Keep one search entry per model and rank name matches first. Literal
matches use the query's significant terms within one model; a gated name-only
pass can allow one edit. A separate read-only connection reuses a snapshot when
its check began after the search arrived, or when `PRAGMA data_version` is
unchanged. For searches of at least three characters, Quick Find file results
still use literal FTS matching. This widens "A multi-word query is
AND-of-quoted-words" (2026-08-31) from one row to one model for model results;
file results keep the old rule. It also keeps the library-relative path rule
from "FTS rows index the library-relative path" (2026-08-31) for the snapshot.
**Because:** An exact name ranked 141st of 251 behind file rows. Hyphens,
joined words and a wrong letter could hide a name. A writer can forget an
invalidation call, leaving stale results. Rebuilding for every search can pile
up while previews are written.
**Rejected:** A model-level FTS table needs a schema and version change and
still needs a re-ranker. OR-joining loses precision. Per-writer invalidation
can be missed; `update_hook` reports only its own connection's writes, so it too
would have to be wired into the writer side. Fuzzy paths and files could return
unintended matches; always-on fuzzy matching adds noise. Serving an old snapshot
during a rebuild can miss committed changes. A content fingerprint adds work to
avoid rebuilds. Shorter names first within a tier put more targets in the top
five in two measured sets (201 against 193 of 300, and 284 against 262 of 495),
but moved the reported target from first to twenty-first in two prefix sets.
**Unsure about:** Lock fairness under bursts: the wait, including the pause a
search can meet while previews are written, is measured, not proven. Memory at
ten times the library size, whether near matches need a label, and the read-only
open on Windows remain open.
**Affects:** `search.rs::Snapshot::rank`, `search_index.rs::SearchIndex`,
`index.rs::search_model_ids`, `index.rs::quick_search`,
`index.rs::reconcile_removed`, `index.rs::rebuild_fts_atomic`, `index.rs::do_scan`.

## 2026-12-16 — Programs are launched from a fixed table or a user-picked path, one operand, no shell, off the main thread

**Decision:** The slicer choice is Bambu Studio or OrcaSlicer; CAD uses a program
chosen in a Rust-side native picker. A document must pass, in order, exact index
membership, an OS-fully-qualified path check and regular-file metadata. Only
`NotFound` gets missing-file copy; other metadata errors and non-regular files get
a separate could-not-read message. The
picker validates the chosen fully qualified path (a `.app` directory on macOS, an
executable regular file on Linux, an `.exe` regular file on Windows), stores it as
chosen, and revalidates it outside the DB lock on every status read and launch.
Cancel stores nothing; clear stores an empty value read as no choice. Generic
setters refuse the reserved keys `slicer_app`, `cad_program`, `slicer_program`.
The decision assumes no pre-existing rows for these keys; that is a ruling's
premise, not a production database survey. No schema migration is added.

Preset probing uses filesystem metadata, not a process, and launches the resolved
candidate path. A found candidate wins even if another location's metadata check
failed; `Unavailable` applies only if none is found and at least one error was not
`NotFound`. Only fully qualified search roots are searched; Windows uses
`ProgramFiles`, `ProgramW6432` and `ProgramFiles(x86)`. Linux Flatpak discovery
checks the directory marker `<root>/app/<id>/current` beneath `/var/lib/flatpak`
and `<HOME>/.local/share/flatpak`; it does not consult `XDG_DATA_HOME`.

On macOS, Rust calls `OpenerExt::open_path(doc, Some(resolved_app_path))` in a
blocking worker. The pinned call graph is `tauri-plugin-opener` 2.5.4
`src/lib.rs:116-125,170-178` → `src/open.rs:9-15` → `open` 5.3.5
`src/lib.rs:293-298,319-329,339-344` and `src/macos.rs:9-13`: `/usr/bin/open`
receives `<doc> -a <resolved .app path>`, waits with null stdio, and maps a
nonzero status to an error; Trove reports a generic failure. The Rust API is not
subject to the JS wrapper's permission check (`src/commands.rs:43-69`); no
capability is widened. On Linux and Windows a dedicated thread directly spawns
the resolved program, reports the result, then waits once, with null stdio and
detach flags. Native argv is `[program, doc]`; Flatpak argv is `[flatpak, run,
--file-forwarding, id, @@, doc, @@]`, with the document one literal argument.
Commands use `async` plus `spawn_blocking`, and release the DB mutex before
metadata, probing, the picker or launch. The slicer button stays visible but
disabled with a reason when unavailable, and the target filename is shown.
Trove does not write the library during handoff; the receiving application may
write the file if the user saves it.

**Because:** A synchronous Tauri command can block the UI, and holding the global
DB mutex across slow OS work can block unrelated operations. A launch is a trust
boundary: an indexed document and validated program, passed without parsing a
command line, constrain what the webview can cause Trove to start. A successful
macOS `open` exit means handoff; Linux/Windows spawn success means only started,
not imported. Neither proves the target application loaded the document.

**Rejected:** A webview-supplied program path, shell execution or whitespace
splitting — these weaken the boundary or mishandle spaces. A SolidCraft default
would choose an application without the user. Hiding an unavailable slicer button
would hide the reason. Passing a bundle name instead of the resolved path could
launch a different installation. The opener on Linux cannot express the Flatpak
arguments (`open` 5.3.5 `src/unix.rs:34-38`); on Windows it passes raw
`lpParameters` through `ShellExecuteExW` (`src/windows.rs:111-124`); the plugin
enables `shellexecute-on-windows` (`tauri-plugin-opener` 2.5.4 `Cargo.toml:61`).
That differs from the direct `Command` argument path.

**Unsure about:** The native macOS picker selecting `.app` bundles remains a
live check; CAD acceptance is provisional until it passes. Linux Flatpak markers,
portal forwarding, and Linux/Windows direct spawn and reaping are live-unverified;
Windows quoting and the Windows `creation_flags` branch need native verification
(the latter is not compiled on Linux). `XDG_DATA_HOME` relocation is not detected.
There is a residual program-swap race between validation and spawn; no binary
identity is guaranteed. A reaper thread lives as long as its child. CI does not
exercise real `Command::spawn`, the real reaper thread, `OpenerExt::open_path`,
or `blocking_pick_file`; null stdio application is source-review-only. UI component
wiring and native platform behavior also require rendered/live checks.
**Affects:** `src-tauri/src/launch.rs`, `src-tauri/src/index.rs`,
`src/screens/Detail.tsx`, `src/screens/Settings.tsx`, `src/data/dataset.ts`.

**Custom program:** Another slicer is chosen with the native picker, never typed.
It uses the same validation, storage, status and launch-time revalidation, and
launch path as the CAD program: the picked path is stored as chosen, and the
indexed document is passed as one operand. There is no command line; a free-text
command and whitespace splitting were rejected.

## 2026-12-12 — Keep print status separately and read project plates on demand

**Decision:** Store per-model print status separately by model ID, preserving it
across rescans and retaining rows when models disappear. Plate ticks are keyed by
project path and plate number. Read plates on demand rather than during indexing.
Compared with PR #11, `get_plates` uses `async` and `spawn_blocking`, with reads
serialized by a process-wide mutex never held alongside the DB mutex. The
archive-opening byte-capped reader is the bound; tail preflight is an early reject.
Entry reads share a decompression budget, and previews are decode-limited and scaled
to 512 px. Cache successful unchanged reads in the app cache dir, temp-then-rename
with JSON last; failed or changed reads are not cached. The store serializes status
writes in click order and protects completed plate ticks from stale loads; the
dataset is authoritative for status, including across hydration. Detail shows
loading, empty, error and retry states, plate rows and limit notes. Nothing is
written to the library.
**Because:** A synchronous Tauri command runs on the main thread: opening a large
project there can freeze the window. Untrusted archives and images need bounds at
the actual reads, and concurrent requests or late responses must not corrupt cache
files or undo a user's latest choice. On-demand reads avoid opening every project
on a scan, including over a network share.
**Rejected:** Retaining the synchronous reader and per-entry limits alone — they
leave the UI blocked and archive opening and total decompression insufficiently
bounded. A tail-only preflight as the bound — the zip crate can find another end
record. Screen-local plate state or status from a route snapshot — stale responses
or non-reactive data can overwrite or hide a change. Caching failures as empty
results would make a transient problem persist.
**Unsure about:** Retained orphan status rows; plate ticks do not follow a renamed
path; whether the 48 MiB decompression and 64-plate caps fit real projects; and
release builds abort on a decoder panic despite the byte and image limits. The
synchronous `set_print_status` and `set_plate_printed` run on the main thread and
stay synchronous because they only take the DB lock for their database work, not
archive reads. That lock can wait on a scan; `set_print_status` also rebuilds the
dataset under it, and its latency on large libraries is unmeasured. The archive
read instead moved to `async` plus `spawn_blocking`. Archive opening is byte-capped,
not subject to a hard file-size limit.
**Decisions for the operator:** OD1 shows a row for a single-plate project rather
than hiding it. OD2 shows notes when plate rows are truncated or previews skipped
rather than silently omitting them. OD3 offers no "No status" filter. These
choices can be revisited before merge.
**Follow-ups:** Decide on a hard file-size bound for 3MF reads, including the base
scan-time thumbnail extractor; address overlapping collection writes and the
shared sidebar checkbox outline; make pending ticks visible in browser mock mode;
test `set_plate_printed` command wiring and the flaky-window lower bound. Accepted
nits: printed-label strikethrough, last-known rows flashing on revisit, a pathless
project's error live region mounting filled, and the confirmed-tick map living for
the session. Consider measuring status latency.
**Affects:** `src-tauri/src/plates.rs`, `src-tauri/src/index.rs`, `src-tauri/src/db.rs`,
`src-tauri/src/model.rs`, `src/lib/store.ts`, `src/screens/Detail.tsx`,
`src/components/filters.tsx`, `src/components/cards.tsx`, `src/data/dataset.ts`.

## 2026-12-09 — 3MF parses in a worker with our own reader, behind size caps

**Decision:** "View in 3D" parses STL, OBJ and 3MF in a per-load Web Worker
(`viewerWorker.ts`), aborted when the viewer closes. 3MF uses our own `threemf.ts`:
it inflates only the `.model` parts (native `DecompressionStream`, fflate fallback)
and scans their XML bytes with a hand-rolled tokenizer.
Files over 250 MB, and archives whose model XML exceeds 400 MB, show the preview
picture instead. `.gcode.3mf` print jobs skip the load entirely.
**Because:** three's `ThreeMFLoader` ran on the main thread, inflated every zip entry
(G-code, plate pictures) and built a DOM of the whole XML; slicer projects of a few
hundred MB froze the window with the web view at ~5 GB.
**Rejected:** keeping `ThreeMFLoader` with only a size cap — mid-size projects still
block for seconds and it doesn't follow `p:path` components, so many Bambu/Orca
projects rendered nothing. A DOMParser polyfill in the worker — heavy, and still
builds a full tree.
**Unsure about:** the caps. In a sample, 150–235 MB projects all exceeded 400 MB of
XML; the whole file is still fetched before that check. Colors and multi-material
are ignored (one material, as before).
A regex tokenizer over decoded strings was 2× slower on a 232 MB-XML project
(3.4 s → 1.8 s end to end, NAS read excluded).
**Affects:** `src/three/threemf.ts`, `meshParse.ts`, `viewerWorker.ts`, `loaders.ts`, `Viewer.tsx`.

## 2026-11-15 — Linux webview: no per-card backdrop blur

**Decision:** on Linux the root element gets `no-backdrop-blur`, and cards drop
`backdrop-filter` on the heart button and badges for a more opaque fill; smooth
scrolling is off there too. The overrides cover the heart button, badge and content
scroll; badges added later carry their own overrides next to their styles.
**Because:** scrolling the grid stuttered on WebKitGTK, which blurs in software — one
layer per badge per card. This is a likely cause, not a measured one.
**Rejected:** removing the blur everywhere — it is fine on macOS/Windows webviews.
**Unsure about:** whether this was the whole problem; a dev build (unminified React,
unoptimized Rust) is slow in its own right, so judge it in a release build.
**Affects:** `main.tsx`, `app.css`.

## 2026-09-17 — After an update that changes indexing, prompt a reindex; never auto-rescan

**Decision:** each library reports `stale` when its stored `scan_version:{id}` marker
differs from `SCAN_VERSION`, and a banner offers **Reindex now** for those libraries.
The notice clears itself when a full scan writes the current marker.
**Because:** naming, grouping and preview changes only apply on a rescan, and no scan
runs at startup — so an upgraded user saw none of 2.2.0's headline changes and had no
way to know why. Keying on the marker (the same one `do_scan` uses to force its rebuild)
makes the notice exact: fresh installs and already-reindexed libraries never see it, a
cancelled or failed reindex leaves it up, and every future `SCAN_VERSION` bump reuses it
with no new code.
**Rejected:** auto-rescanning stale libraries at startup — on a network share that is an
unrequested ~40-minute walk plus a preview pass, started the moment the app opens.
Also rejected: keying on the app version (a "what's new" flag) — it shows the notice to
people with nothing to reindex and can't tell whether they already did.
**Unsure about:** the copy names this release's changes ("previews and model names"), so
it needs updating on the next `SCAN_VERSION` bump. Several stale libraries are reindexed
concurrently, as Settings → Reindex everything already does, which can load a single NAS.
**Affects:** `list_libs`, `Library.stale`, `ReindexBanner.tsx`, and every future
`SCAN_VERSION` bump.

---

## 2026-08-31 — Thumbnails are generated natively at index time, not rendered lazily in the webview

**Decision:** the Rust scan rasterizes STL previews as a third pass in
`generate_image_thumbs`, alongside folder-image downscaling and `.3mf`/`.blend`
embedded extraction. The webview's Three.js renderer stays only as the OBJ fallback.
**Because:** the lazy path had produced **zero** thumbnails on a real 4,790-model
library. It fires only when a card scrolls into view, must `fetch()` the whole mesh
over SMB (9.4 GB total, largest single file 335 MB), and marks a model `attempted`
*before* rendering — so one transient failure blanks that card until the app restarts.
It also directly contradicted CLAUDE.md's "never stream meshes off a network share
while browsing."
**Rejected:** fixing the webview path in place (a size cap, retry on failure, a bigger
in-flight budget) — all of it still pulls full meshes across the network at browse
time, which is the thing the architecture forbids. Also rejected: storing images as
SQLite blobs; `thumb` stays a path into `app_cache_dir`.
**Unsure about:** 3MF-only models with no embedded plate image (9 on the real library)
still get nothing — closing that means rendering 3MF geometry, not just reading its
metadata.
**Affects:** `src-tauri/src/thumbgen.rs`, the third pass in `index.rs`,
`src/three/thumbs.ts` (now OBJ-only in practice).

## 2026-08-31 — No triangle decimation, ever

**Decision:** every triangle contributes to both the bounding box and the raster. Large
meshes are handled by streaming, never by sampling.
**Because:** a z-buffer is `O(size²)` — memory is bounded by the raster target, not the
mesh — so decimation was solving a problem that did not exist, and it cost the
silhouette. Keeping every Nth triangle paints ~`1/stride` of the shape: measured on a
UV sphere, 30.6% coverage at 1M triangles and **5.9% at 6.7M**. A 335 MB model rendered
as scattered dots on near-white, which CLAUDE.md rules out ("never a misleading shape").
**Rejected:** stride sampling above a `MAX_TRIS` budget — this was the original plan,
withdrawn after measurement. Also rejected: reservoir or spatially-aware sampling, which
would preserve components but is strictly more code than not sampling at all.
**Unsure about:** there is still no aggregate pixel-work budget, so a pathological mesh
(many overlapping frame-spanning triangles) can occupy a scan thread for a long time.
Cancellation is checked every 64k triangles, which bounds it loosely, not tightly.
**Affects:** `thumbgen.rs` — `stream_bbox`, `stream_binary`, `stream_ascii`.

## 2026-08-31 — One always-stream path, not a dual in-memory/streaming design

**Decision:** every STL is read by streaming twice — once to accumulate the bounding
box, once to rasterize. There is no separate small-file path.
**Because:** the dual design existed to save a second read on small files, but ASCII STL
carries no length field, so *choosing* the path required a full streaming vertex count
first. Real cost was binary 1–2 reads and **ASCII 2–3** — the optimization was a
pessimization for one of its two formats, over the exact network share it was meant to
spare. Collapsing it also deleted ~60–70 lines.
**Rejected:** keeping an in-memory path for ≤200k triangles — the saved read only ever
applied to small *binary* files, and a file just read is likely still in the page cache.
**Unsure about:** whether two passes over a 335 MB file on a cold SMB mount is
noticeably worse than one; it was never measured against a real slow share.
**Affects:** `thumbgen.rs::render_stl_thumb` and `detect`.

## 2026-08-31 — A failed render writes nothing at all

**Decision:** `render_stl_thumb` returns `None` when the rasterized image is uniformly
background, and the pass then writes neither a file nor a DB row.
**Because:** presence of `models.thumb` is the "already done" signal for *both* the Rust
candidate query (`thumb IS NULL OR thumb=''`) and the webview's `requestThumb`
(`if (m.thumb) return`). A persisted blank is therefore permanent — no rescan
regenerates it and no fallback fires. This is not theoretical: a real 128 MB file on the
test library has junk vertices at ±3.4e38 mixed into valid geometry, which blows the
bbox out and pushes every real triangle sub-pixel.
**Rejected:** writing the blank and relying on a later pass to notice — nothing
distinguishes "blank because it failed" from "blank because that's the model" once the
bytes are on disk.
**Unsure about:** a mesh that legitimately rasterizes to near-nothing (an extremely thin
plate viewed edge-on) would also be declined. No such case observed, but the guard can't
tell them apart.
**Affects:** `thumbgen.rs` blank check, and any future cache keyed on presence-of-value.

## 2026-08-31 — The rasterizer is hand-written; no new dependency

**Decision:** ~430 lines of orthographic z-buffer rasterizer in `thumbgen.rs`, drawing
into an `image::RgbImage`. `image` stays `default-features = false` with codecs only.
**Because:** the crate is already present for encode/decode, and a flat-shaded preview
at 512px needs a triangle loop and a depth buffer — not a rendering library. Pulling one
in would add build time, a supply-chain surface, and a transitive tree, to an app whose
selling point is that it touches nothing it doesn't have to.
**Rejected:** a software renderer crate (`tiny-skia`, `euc`, `raqote`) — less code to
write, more code to trust and maintain. Also rejected: reusing the webview's WebGL
renderer from Rust, which reintroduces the dependency on browsing that this whole change
removes.
**Unsure about:** quality ceiling. It is flat-shaded with a fixed key light and a neutral
material, versus the webview's PBR and per-part colour. Fine while every tile on the
grid comes from this path; revisit if the two ever render side by side.
**Affects:** `thumbgen.rs`, `src-tauri/Cargo.toml` (unchanged, deliberately).

## 2026-08-31 — Network mounts are detected by mount type, never by `statfs` magic

**Decision:** on Linux, `is_network_path` resolves the path and walks
`/proc/self/mountinfo` for the longest matching mount point, then matches the filesystem
type against a network list (cifs/smb3/nfs/9p/…) plus FUSE backends
(gvfsd-fuse/sshfs/rclone/davfs/s3fs/…). Network libraries are never auto-watched.
**Because:** `statfs.f_type` cannot see it — a NAS reached through GVFS reports the
generic FUSE magic number, indistinguishable from any local FUSE mount. Auto-watching an
SMB share makes FSEvents-style phantom events loop the scanner.
**Rejected:** `statfs` magic numbers (the macOS approach) — wrong answer for the most
common Linux case. Also rejected: watching anyway with debouncing — the phantom events
are indistinguishable from real ones.
**Unsure about:** Windows is still unimplemented (`GetDriveTypeW == DRIVE_REMOTE` plus a
UNC check is the likely shape). The FUSE-backend list is a denylist and will drift.
**Affects:** `index.rs::is_network_path`, `add_library`, `watch.rs::start_all`.

## 2026-08-31 — FTS rows index the library-relative path, not the absolute one

**Decision:** `rebuild_fts` strips the library root prefix from `m.folder` before
indexing, and indexes project/source files rather than only `is_part=1` rows.
**Because:** absolute paths put the mount plumbing into every single row. On a
GVFS-mounted share, searching `gvfs`, `share`, or `server` matched **all 4,701 models** —
each one a perfect-looking hit carrying zero information.
**Rejected:** stop-wording the offending tokens — the noise is installation-specific
(mount path, server name, share name), so a fixed list can't cover it.
**Unsure about:** nothing pressing; measured at 0 rows for each of those tokens after
the change, with `run`/`smb`/`user` surviving only as genuine content matches.
**Affects:** `index.rs::rebuild_fts`, `FTS_VERSION`.

## 2026-08-31 — A multi-word query is AND-of-quoted-words, not one quoted phrase

**Decision:** `fts_query` splits on whitespace, quotes each word of 3+ characters, and
joins with `AND`; it falls back to quoting the whole phrase only when every word is too
short for the trigram tokenizer.
**Because:** quoting the whole input made word order load-bearing — `coaster gold` found
nothing for a model named "Aztec Gold Drink Coaster". Nobody types folder names in order.
**Rejected:** OR-joining the words — recall goes up, but on a 4,790-model library
precision collapses and the ranking can't recover it.
**Unsure about:** the 3-character floor is the trigram tokenizer's minimum, so 1–2
character terms silently contribute nothing to a multi-word query.
**Affects:** `index.rs::fts_query`, `quick_search`, `search_model_ids`.


---

## Reconstructed from CLAUDE.md and the codebase — reasoning stated, dates unknown

These were real decisions whose rationale survived in CLAUDE.md. Recorded here so
they're arguable; the dates are unknown and the `Rejected` fields are partly
inferred — correct them when you know better.

### Read-only, forever

**Decision:** Trove indexes model folders strictly in place. It never moves,
modifies, uploads, or downloads a user's files.
**Because:** it's a library over someone's irreplaceable model collection. A tool
that reorganizes files has to be trusted absolutely or not used at all; read-only
makes the trust question disappear rather than answering it.
**Rejected:** a managed library that owns file layout (the Photos/iTunes model) —
better UX for organizing, but one bug destroys user data and the blast radius is
unbounded.
**Unsure about:** whether this holds if users ask for organizing features. The
stance is load-bearing for trust, so breaking it should be a deliberate product
decision, not a feature request.
**Affects:** everything under `src-tauri/`. Cache → `app_cache_dir`, DB →
`app_data_dir`, never inside the library.

### Native owns the filesystem, web owns the pixels

**Decision:** Rust does scan, watch, SQLite index, and OS handoff. The webview
does UI, 3D, and thumbnail rendering. Files stream in over Tauri's asset protocol
(`convertFileSrc`), not JSON IPC.
**Because:** shipping mesh and image bytes through JSON IPC doesn't survive real
library sizes.
**Rejected:** IPC for file content — dies on large models.
**Unsure about:** where STEP/`occt-import-js` should live long-term; it's WASM in
the webview today, which keeps the split clean but pays a lazy-load cost.
**Affects:** the `index.rs` ↔ Zustand store seam.
**Superseded in part** by "2026-08-31 — Thumbnails are generated natively at index
time": thumbnail rendering moved to Rust; the webview keeps UI, 3D and the OBJ fallback.

### The dataset lives in the Zustand store, so the UI runs without Tauri

**Decision:** the whole dataset sits in the store, letting the UI run on mock
fixtures in a plain browser (`npm run dev`) and swap to the live Rust index under
Tauri with no call-site changes.
**Because:** you cannot headless-screenshot the native Tauri window. Without a
browser-runnable UI there is no fast visual verification loop at all.
**Rejected:** driving the UI directly off Tauri commands — simpler data flow, but
it makes every UI change require a native build and manual inspection.
**Unsure about:** how far this scales — the whole dataset in memory is fine at
current library sizes; unclear where it breaks.
**Affects:** `src/lib/` store, `src/data/mock`, the entire verification workflow.

### Unnotarized macOS builds, deliberately

**Decision:** ship macOS builds unnotarized and document the `xattr -dr
com.apple.quarantine` workaround.
**Because:** notarization needs a paid Apple Developer account, and the project is
MIT/self-hosted.
**Rejected:** paying for notarization — the real fix, deferred on cost.
**Unsure about:** the trigger to revisit. Every macOS user hits a "damaged"
dialog on first download, which is the worst possible first impression for a
trust-dependent app. Worth revisiting on any real adoption signal.
**Affects:** `.github/workflows/release.yml`, install docs, first-run UX.
**Superseded** by "2026-12-27 — macOS builds are signed and notarized with a pinned
Developer ID".

---

## Open — decided in someone's head, never written down

Reasoning not recoverable from the repo. Fill these in when the context is fresh:

- **Tauri over Electron** — bundle size? Rust backend? memory?
- **SQLite + FTS5 trigram** for search — what else was considered, and what does
  trigram buy over FTS5 defaults for filename-shaped queries?
- **Zustand over Redux / Context** — and does that still hold as the store grows?
- **Two windows** (`main` + transparent always-on-top `launcher`) requiring
  `macOSPrivateApi: true` — what did that private API buy, and what's the fallback
  if Apple closes it?
- **A model = the shallowest directory directly holding a model file or an image**
  (dropped when there is no model file in it at all) — this grouping rule drives
  `SCAN_VERSION` rebuilds. What did it beat? (For the per-folder exception,
  see "A folder is split only by the user's choice…", 2026-12-29.)
