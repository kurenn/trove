# Changelog

All notable changes to Trove. This project uses [semantic versioning](https://semver.org).
The section for each version becomes that version's GitHub release notes.

## [Unreleased]
### Added
- **Split a folder into separate models.** If Trove lists a folder as one model but its indexed files could make two or more, the model page now has a "Split into N models…" button. This works for a whole library too. Loose files with exactly the same name before the extension become one model if at least one of them is a model file, and subfolders are grouped as usual.
- **Undo a split with Regroup.** Open the split folder from "In split folder" on one of its models, or from "Split folders" on the Libraries page, and press "Regroup". This also undoes any splits inside that folder. If a folder above it is listed as one model, the split has no effect and the button says "Forget this split" instead.
- **Your folders stay as they are.** Splitting and regrouping change only what Trove lists: nothing in your folders is moved or changed, and you don't need to reindex. Print status and collections aren't copied to the new models. They stay with the model you set them on, and come back when Trove lists that same model again, for example after you regroup.
- **The drive has to be connected.** Split and Regroup check the folder on disk again, and neither starts while that library is being scanned or another folder in it is being split or regrouped. While a folder is split, files that belong to none of its models, such as notes or a cover picture in that folder, aren't listed in Trove.
- **One part, several formats.** STL, OBJ, 3MF and STEP files in one folder with exactly the same name before the extension, such as `arm.stl` and `arm.3mf`, are now listed as one part. Choose the format under the selected part to view it, reveal it or edit it in your CAD program. The slicer still prefers a 3MF project when the model has one, but skips sliced `.gcode.3mf` files. When the part has a project of its own, Plates still shows that project when you choose another format. Files such as `arm_v1.stl` and `arm_v2.stl` stay separate parts. You don't need to reindex. A model that now has one part can still carry the "multi-part" tag.

### Fixed
- **Messages at the bottom of the window are easier to read.** They are now centred instead of starting at the middle. Long ones used to disappear after the same 2.2 seconds as short ones; now they stay longer, according to their length.
- **Stop really stops a scan.** Before, Trove went on saving the rest if you pressed Stop after it had read the folders. Now it stops there and keeps what it had already saved. Stop also works for the scans Trove starts by itself when a watched folder changes.
- **Security fixes in the packages Trove uses.** Updated the secure connection code behind in-app updates, the database engine and the code that reads 3MF files.

## [2.4.0]
### Added
- **Open a model in your slicer.** Choose Bambu Studio or OrcaSlicer in Settings → Libraries; Trove hands over the project or mesh and the slicer takes it from there.
- **Edit in your CAD program.** Pick the program once in Settings → Libraries; the model page gets an Edit button. When the model has no file the program can open, the button is disabled and explains why.
- **Any other slicer.** Choose "Other program…" in Settings → Libraries and pick the program; Trove hands the file to it the same way.

### Fixed
- **A model page no longer gets stuck loading.** If the library refreshed while a model was open, "Open folder" and "Copy path" stayed disabled until you left the page.
- **No more "0 files" when you rescan.** The Libraries page dropped to 0 while a rescan ran, and could stay wrong when it found nothing new, was cancelled, or couldn't reach the folder. It now keeps the library's totals until the scan has new ones.

## [2.3.2]
### Changed
- **Trove opens normally on a Mac.** macOS builds are now signed and notarized by Apple, so a fresh download no longer says "Trove is damaged" and needs no Terminal command. macOS may ask once more for access to your folders or network drive after this update.

## [2.3.1]
### Fixed
- **Large numbers are easier to read.** Counts, sizes and dimensions now use a comma for thousands, so 1542 reads 1,542.
- **Missing previews come back.** Trove notices lost cached previews at the next launch or scan and attempts to rebuild missing previews. Until then those models show the normal placeholder instead of a broken-image icon.

## [2.3.0]
### Added
- **Keep track of what you want to print.** Mark a model **To print** or **Printed**, see its status on cards and lists, and filter your library by status. Your choice stays through rescans.
- **See and tick off project plates.** Open a Bambu Studio or OrcaSlicer 3MF project to see its build plates and previews, and mark each plate printed. Trove notes when it cannot show every plate or preview.

### Fixed
- **Old results can't be opened as new ones.** While a new search runs, the previous results stay on screen, dimmed, and cannot be opened. No temporary list in another order appears while you wait. In the library and on the Search screen, the results for new text start at the top of the list.
- **Enter opens the right thing.** In Cmd-K, Enter in the search box while a search runs opens its first result when the answer arrives, if you haven't moved on and the search succeeds. In Quick Find, Enter does nothing until results are ready, and Enter on Copy path or Reveal presses that button. Holding Enter no longer repeats an action. In Quick Find, Tab moves from the text box to the highlighted result's buttons.
- **A failed search is labelled.** If a search for new text fails, the main window says so and shows matches by name, tag, creator, collection or folder. Quick Find says so and shows no results.
- **The highlighted result stays in view.** In Cmd-K and Quick Find, the list scrolls with the arrow keys, and new results start at the top.
- **Highlights are readable in the dark theme.** Text on the highlighted Cmd-K result, the selected part and other accent-tinted areas was pale on a pale background.
- If a list gets shorter and you were scrolled past its new end, the grid shows the end of the new list.
- **Search puts matching names first.** From three characters on, the library and Cmd-K rank models with a matching name ahead of models found only through a file or folder. Quick Find uses the same order for its folder results.
- **Small typing differences are less likely to hide a model.** Search can match hyphens, joined words and many accented letters. When few names match, it can also find a name with one wrong, missing, extra or swapped letter. For this, a lone word needs four letters or more; with just four, the first three must be right. No reindex is needed.
- **STEP files load again.** The STEP loader couldn't find its WebAssembly module, so "View in 3D" on a STEP file always fell back to the placeholder.
- **"Similar models" means similar.** It counted the format tag every model carries (`3mf`), so it listed four arbitrary models. It now matches on words in the name, descriptive tags and the collection, and hides itself when nothing matches. The small cards are equal-sized and show file facts instead of an empty "· g".
- **3D view: a way back, and no more empty stage.** When a preview picture is available, *Picture* returns to it from the 3D view. Files that parse without a 3D model, including some sliced print jobs (`.gcode.3mf`), show the picture with an explanation instead of an empty stage; without a picture, they show an error.
- **Opening a 3MF in 3D no longer freezes the app.** Large slicer projects (hundreds of MB) locked the whole window while they loaded. 3MF files now load in the background, reading only the 3D model inside the file instead of the G-code and pictures packed with it. Files too large to preview (over 250 MB, or with very large models) show the preview picture with "file too large to preview in 3D", and sliced print jobs (`.gcode.3mf`) show the picture straight away. Bambu Studio and OrcaSlicer projects that keep each object in a separate file inside the 3MF now render instead of falling back.
- **Faster, smoother 3D view.** STL and OBJ files now load in the background too, so the window keeps responding while a big mesh opens, and closing the 3D view stops the load. 3MF files open about twice as fast as with the first version of this fix. OBJ files with several objects now show all of them instead of only the first.
- **List view is a list again.** In libraries large enough to be windowed (more than 150 models shown), switching from grid to list kept the grid's columns and squeezed the rows into three narrow cards.
- **Filters open as a short list.** Filter groups start collapsed; a group with an active filter starts open. The group headings are now real buttons and the checkboxes can be reached with Tab, so the filters work from the keyboard. The checkboxes in the "Mount a folder" form (Libraries) can now be reached with Tab too.
- **Smoother scrolling on Linux.** The grid no longer stacks a blur layer on every card there.

## [2.2.0]
### Added
- **Models without a photo now get a real 3D preview, generated while indexing.** Previously a model whose folder had no image and no embedded thumbnail showed a blank tile, and only got a preview if you happened to scroll to its card — which meant downloading the whole mesh over the network, two at a time, and never retrying if that failed. On a 4,800-model library on a NAS, that path had produced **zero** previews and left over a thousand models blank. Previews are now rendered natively during indexing, straight from the STL, and cached like every other thumbnail. In testing this filled in 1,036 previously blank models in about 18 minutes.
- **A one-time "Reindex" prompt after updating.** The improved model names and the new 3D previews only apply once a library is rescanned, so right after this update Trove shows a notice for each library indexed by an older version, with a **Reindex now** button. It disappears on its own once the reindex finishes — you'll only see it again if a future update changes how libraries are indexed. Large or network libraries can take a while; previews fill in as it goes.
- **Model dimensions come from the preview.** Width, depth and height are measured while the preview is rendered, so cards and detail show real sizes without opening the model.

### Fixed
- **Search finds what you meant.** Six separate defects in how models are indexed and searched:
  - **Quick Find now matches your words in any order.** It quoted your whole query as one phrase, so "helmet batman" found nothing while "batman helmet" worked. The library search already did this; the two now agree.
  - **Results are ordered by relevance.** Quick Find took an arbitrary 200 matches in database order with no ranking, so on a large library the model you wanted could be dropped for no reason. Matches are now ranked best-first.
  - **Your library's own folder path no longer matches everything.** The full path on disk was indexed, so a library in `~/Dropbox/3D Prints/` made every model match "dropbox" and "prints", burying real results. Only the path inside your library is indexed now — in both Quick Find and the library search.
  - **Models named after a generic subfolder now show their real name.** A model shipped as `Batman Helmet/STLs/*.stl` was listed as "STLs", because the innermost folder holding the files wins. It now walks up to the meaningful folder name.
  - **Project and source files are searchable.** `.blend` files, slicer projects and archives were left out of the Quick Find index entirely, so you couldn't find them by name.
  - **Quick Find was dropping every file match.** A type mismatch reading the search index meant file results were discarded before they reached you — for any query of 3 characters or more, Quick Find could only ever return folders. Fixed.
- **The library search now uses the real search index.** Searching on the Library, Search and Quick Search screens goes through the same index Quick Find uses, so it finds models by **file name** and returns them **best match first** — previously it only matched a model's name, tags, creator, collection and folder, and could not see file names at all.
- **More folder names recognized as containers.** Models shipped inside `Presupported/`, `Supported/`, `Unsupported/`, `FDM/`, `ChiTuBox/`, `GCode/` or `Sliced/` folders now show the model's real name instead of the bucket's.
- **Network libraries are no longer auto-watched on Linux.** The "never watch a share"
  protection added in 2.0.7 was macOS-only, so a NAS indexed on Linux was treated as a
  local folder and watched — the same phantom-event rescan loop that fix was written for.
  Linux now reads the real filesystem type from `/proc/self/mountinfo`, which also catches
  shares mounted through GVFS (a NAS added via Files' "Connect to Server" reports as
  generic FUSE, so a filesystem-magic check would miss it). Libraries already registered
  as watched repair themselves on the next launch. Windows still assumes local.

## [2.1.0]
### Added
- **Buy Me a Coffee** support link — in **Settings → Advanced** and on the project page.
- An instant **boot splash** with an animated logo and rotating loading messages while your library loads, so launching no longer shows a blank window.

### Changed
- **Much faster on large libraries (3,000+ models).** The grid now loads a slim, card-only dataset and fetches a model's full details only when you open it, and the underlying database queries are batched — dramatically cutting first-load time and memory.

### Fixed
- **Search now finds models by their folder name.** A prop or helmet whose STL files (and innermost folder) are generically named is now findable by the descriptive folder that contains it — e.g. searching "Batman Helmet" matches `…/Batman Helmet/part1.stl`. Works in both the library search and Quick Find, and the library search now matches your words in **any order** ("helmet batman" finds "Batman Helmet").
- **List view** now only renders what's on screen (it previously mounted every row, which could freeze big libraries).
- The windowed grid/list now **keeps loading rows as you scroll** instead of stopping after the first screenful.
- **Search and filter counts** no longer rescan the whole library on every keystroke.

## [2.0.9]
### Fixed
- A real model with no renderable mesh (e.g. a Blender `.blend`) now shows its cached thumbnail (or a neutral BLEND tile) in the viewer instead of a misleading procedural placeholder shape.
- Slicer-project `.3mf` files (Bambu/Orca, which reference the mesh externally) showed "Couldn't render a preview" in the 3D viewer; they now fall back to the embedded plate render instead.
- Folders that contain a Blender `.blend` file but no printable mesh are now indexed as models (previously skipped, so the .blend was invisible).

### Added
- `.blend` thumbnail previews now work for Blender's compressed saves (zstd/gzip), not just uncompressed files.

## [2.0.7]
### Added
- Previews now come from embedded thumbnails too: `.3mf` slicer/project files (reliable) and `.blend` files (best-effort), cached locally — so 3mf/blend-only models show a real preview without rendering a mesh.

### Added
- Model detail now has a "Project & source files" section (Blender `.blend`, `.3mf` projects, slicer projects, archives) under the About card, with reveal-in-folder.

### Fixed
- Network-mounted libraries (NAS) are no longer auto-watched — FSEvents over SMB/NFS was firing phantom events that looped the indexer endlessly. They refresh via manual Reindex. No-op rescans are now silent (no "Indexed N" toast unless something changed).

### Changed
- Model detail "Parts" list is capped with its own scroll + a "Show all N parts" toggle, so models with many files no longer turn the page into an endless scroll.


## [2.0.6]
### Fixed
- Libraries now **auto-rebuild once** after a grouping-logic update. Models whose
  printables live in a subfolder (e.g. STLs in an `STLs/` folder) no longer show
  stale or partial files after updating — no manual reindex required.

## [2.0.5]
### Added
- **Live indexing indicator** in the sidebar: file/model counts, a progress bar, a
  "Building previews…" phase, a **Stop** button, and an "Indexed N models" toast
  when a scan finishes — visible from any screen.

## [2.0.4]
### Changed
- **Smarter model grouping.** A model is recognized by its whole folder subtree:
  nested `STLs/` and variant subfolders become parts of one model, any image in the
  subtree becomes its preview, and folders that only contain other models
  (creator/tier folders) expand into one model each. Fixes models fragmenting into
  "STLs"/"Life Sized" entries or going missing entirely.
- The first scan after updating rebuilds the index (model IDs change), so
  thumbnails and collections refresh once.

## [2.0.3]
### Changed
- **Opening a model is instant.** The detail page shows the cached image
  immediately and loads the interactive 3D only when you click **View in 3D** — no
  more waiting on a large mesh to stream from a network share.

## [2.0.2]
### Changed
- **Network libraries are fast to browse.** The scanner caches a downscaled copy of
  each model's image locally, the grid reads only local data, and thumbnails render
  in a background pass — so browsing a NAS no longer streams full-size files on
  every scroll.

## [2.0.1]
- First public release. A self-hosted desktop 3D-print library: read-only folder
  indexing, an in-app 3D viewer (STL / OBJ / 3MF, STEP via WASM), auto-tagging,
  faceted + ⌘K search, a global Quick Find launcher, collections, light/dark,
  background mode, and signed in-app auto-updates.
