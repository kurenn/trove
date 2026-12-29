// Serde structs mirroring the TypeScript domain types (src/data/types.ts).
// Field names match the TS interfaces so the frontend consumes them directly.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelFile {
    pub name: String,
    #[serde(rename = "type")]
    pub ftype: String,
    pub size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Part {
    pub id: String,
    pub name: String,
    pub geometry: String,
    pub color: String,
    pub files: Vec<ModelFile>,
}

/// One build plate of a slicer project (.3mf).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Plate {
    /// 1-based plate number, as the slicer shows it.
    pub index: u32,
    /// The plate's name from the project, or "" when it has none.
    pub name: String,
    /// Cached plate preview (raw cache path; the frontend resolves it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumb: Option<String>,
    /// Ticked off as printed by the user.
    pub printed: bool,
}

/// What `get_plates` returns for one project file.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PlatesResult {
    /// The file is a slicer project: it has a plates config or a plate preview.
    pub project: bool,
    /// Plates in ascending order, at most the reader's plate limit.
    pub plates: Vec<Plate>,
    /// More plates exist than were returned.
    pub truncated: bool,
    /// Some previews were left unread to stay within the read budget.
    pub previews_skipped: bool,
}

/// What `slicer_status` / `set_slicer` return: the chosen slicer and whether it was found.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SlicerStatus {
    /// The stored choice: `bambu` or `orca`.
    pub app: String,
    /// Display name, e.g. "OrcaSlicer".
    pub name: String,
    pub found: bool,
    /// Why it isn't usable (not found / couldn't be checked); None when found.
    pub reason: Option<String>,
}

/// A program chosen in the native picker and its current availability.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProgramChoice {
    pub role: String,
    pub name: String,
    pub path: String,
    pub found: bool,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Creator {
    pub id: String,
    pub name: String,
    pub handle: String,
    pub models: u32,
    pub blurb: String,
    pub tone: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Collection {
    pub id: String,
    pub name: String,
    pub blurb: String,
    pub cover: String,
    pub tone: String,
    pub count: u32,
    /// For user-defined collections: explicit model-id membership (folder-derived
    /// collections leave this None and are matched by the model's `collection`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub members: Option<Vec<String>>,
}

/// A split folder as the window names it. `rel` is its path below the library root, with
/// `/` between components and `""` for the root; `name` is the folder's own name, or the
/// library's for the root.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SplitLink {
    pub lib: String,
    pub rel: String,
    pub name: String,
}

/// What splitting a folder model would list: an estimate from the indexed files.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SplitPreview {
    pub lib: String,
    pub models: u32,
    /// Files of the model that would not be listed.
    pub hidden: u32,
}

/// One model listed from a split folder. `rel` is below that folder.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct SplitMember {
    pub id: String,
    pub rel: String,
    /// `file` or `folder`.
    pub kind: &'static str,
}

/// What `get_split_folder` returns.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct SplitFolder {
    pub lib: String,
    pub rel: String,
    pub name: String,
    /// `active`, `dormant` (a folder above is listed as one model) or `gone`.
    pub state: &'static str,
    /// Split folders inside this one.
    pub inner: u32,
    pub members: Vec<SplitMember>,
}

/// What `split_folder` and `regroup_folder` return.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SplitChange {
    pub lib: String,
    pub rel: String,
    /// `done`, or `forgotten` when only the split was forgotten.
    pub outcome: &'static str,
    /// Models listed from the folder in place of the old ones; 0 when forgotten.
    pub models: u32,
    /// The single model a regroup left.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Model {
    pub id: String,
    pub name: String,
    pub creator: String,
    pub collection: String,
    pub geometry: String,
    pub color: String,
    pub tags: Vec<String>,
    pub files: Vec<ModelFile>,
    pub license: String,
    pub source: String,
    #[serde(rename = "sourceUrl")]
    pub source_url: String,
    pub supports: bool,
    pub added: String,
    pub liked: bool,
    pub desc: String,
    pub folder: String,
    pub parts: Vec<Part>,
    pub extras: Vec<ModelFile>,
    // Print-platform metadata that real files don't carry (Trove never estimates
    // print time / filament). Omitted from real scans; present only for demo data.
    #[serde(skip_serializing_if = "Option::is_none", rename = "printTime")]
    pub print_time: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filament: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub makes: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volume: Option<u32>,
    // File-derived facts shown on cards for real models.
    #[serde(rename = "fileCount")]
    pub file_count: u32,
    #[serde(rename = "totalSize")]
    pub total_size: u64,
    // ── Slim-payload fields ──────────────────────────────────────────────────
    // The grid dataset (build_dataset) ships these light, card-only facts and
    // leaves `files`/`parts`/`extras`/`folder`/`desc` empty; the detail view
    // hydrates the heavy fields on demand via get_model. `file_types` keeps
    // client-side type faceting working without the full files array.
    #[serde(rename = "fileTypes", default)]
    pub file_types: Vec<String>,
    #[serde(rename = "partsCount", default)]
    pub parts_count: u32,
    /// True for real on-disk models (always, from the index) — lets the grid show
    /// the cached thumbnail instead of a procedural mock shape without the parts array.
    #[serde(default)]
    pub real: bool,
    /// User-set print status: "" (none), "queued" (to print) or "printed".
    #[serde(rename = "printStatus", default)]
    pub print_status: String,
    /** Cached thumbnail (asset path) once rendered. */
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thumb: Option<String>,
    /** A render/photo image found in the model folder, used as the preview when
        present (cheaper + nicer than rendering the mesh). Raw path; frontend
        resolves it to an asset URL. */
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
    /** Real mesh bounding-box dims (mm), persisted once a mesh is loaded; 0 = unknown. */
    #[serde(rename = "dimW")]
    pub dim_w: u32,
    #[serde(rename = "dimD")]
    pub dim_d: u32,
    #[serde(rename = "dimH")]
    pub dim_h: u32,
    // Only `get_model` fills these; they are left out of the JSON when empty.
    /// For a folder model that would split into two or more models.
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "splitPreview")]
    pub split_preview: Option<SplitPreview>,
    /// The split folder this model is listed from.
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "splitOf")]
    pub split_of: Option<SplitLink>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Stats {
    pub models: u32,
    pub files: u32,
    pub creators: u32,
    pub collections: u32,
    pub filament: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Dataset {
    #[serde(rename = "CREATORS")]
    pub creators: Vec<Creator>,
    #[serde(rename = "COLLECTIONS")]
    pub collections: Vec<Collection>,
    #[serde(rename = "MODELS")]
    pub models: Vec<Model>,
    #[serde(rename = "ALL_TAGS")]
    pub all_tags: Vec<String>,
    #[serde(rename = "FILE_TYPES")]
    pub file_types: Vec<String>,
    #[serde(rename = "LICENSES")]
    pub licenses: Vec<String>,
    pub stats: Stats,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Library {
    pub id: String,
    pub name: String,
    #[serde(rename = "type")]
    pub source_type: String,
    pub path: String,
    pub models: u32,
    pub files: u32,
    pub status: String,
    pub last: String,
    /// Indexed by an older `SCAN_VERSION` (or never finished a scan), so its rows
    /// predate the current grouping/naming rules until it's reindexed. Drives the
    /// one-time "reindex" notice; clears itself when the next full scan completes.
    #[serde(default)]
    pub stale: bool,
}

// ── Quick Find launcher results ──────────────────────────────────────────────
#[derive(Debug, Clone, Serialize)]
pub struct QuickFile {
    pub name: String,
    #[serde(rename = "type")]
    pub ftype: String,
    pub size: u64,
    pub path: String,
    #[serde(rename = "modelId")]
    pub model_id: String,
    #[serde(rename = "modelName")]
    pub model_name: String,
    pub color: String,
    pub geometry: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thumb: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct QuickFolder {
    pub id: String,
    pub name: String,
    pub color: String,
    pub geometry: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thumb: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
    pub folder: String,
    pub files: u32,
    #[serde(rename = "fileTypes")]
    pub file_types: Vec<String>,
    pub tags: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct QuickResults {
    pub files: Vec<QuickFile>,
    pub folders: Vec<QuickFolder>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ScanOptions {
    #[serde(default)]
    pub organize: bool,
    #[serde(default)]
    pub tags: bool,
    #[serde(default)]
    pub thumbs: bool,
    #[serde(default)]
    pub watch: bool,
}

impl Default for ScanOptions {
    fn default() -> Self {
        Self { organize: true, tags: true, thumbs: true, watch: true }
    }
}
