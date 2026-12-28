### 2026-12-16 — Launch success is not proof of import

**Context:** PR #11's handoff in `src-tauri/src/launch.rs` uses `tauri-plugin-opener` 2.5.4 `src/lib.rs:116-125,170-178` and `src/open.rs:9-15`; `open` 5.3.5 `src/lib.rs:293-298,319-329` waits for the macOS launcher status, while Trove's direct spawn reports the spawn result. The same handoff uses `tauri-plugin-dialog` 2.7.1 `src/lib.rs:658-680` and `src/desktop.rs:142-152` for program selection.
**Tags:** tauri, process launch, opener, handoff, status
**Affected paths:** src-tauri/src/launch.rs, OpenerExt::open_path
**Learning:** A successful launcher exit reports handoff, whereas direct spawn success proves only that the program started; neither confirms that the target imported the document.
**How to apply:** Describe success as a handoff or start, not as a completed open or import, and word errors according to the boundary actually observed.
