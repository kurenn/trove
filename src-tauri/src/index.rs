// Filesystem indexer: walk a mounted folder, group printable files into model
// folders, persist to SQLite, and assemble the Dataset the frontend consumes.

use crate::db::Db;
use crate::model::*;
use crate::plates;
use crate::search_index::SearchIndex;
use crate::thumbgen;
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use std::cell::Cell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Instant, UNIX_EPOCH};
use tauri::{Emitter, Manager, State};
use walkdir::WalkDir;

/// Per-library cancellation flags so a scan can be stopped (e.g. on eject) and
/// so a new scan supersedes an in-flight one for the same library.
#[derive(Default)]
pub struct ScanFlags(Mutex<HashMap<String, (Arc<AtomicBool>, bool)>>, Mutex<HashMap<String, Instant>>);

pub(crate) enum WatchDecision { Claimed(Arc<AtomicBool>), Retry, Drop }

impl ScanFlags {
    /// Cancel any running scan for `id` and hand back a fresh flag for a new one.
    fn fresh(&self, id: &str) -> Arc<AtomicBool> {
        let mut map = self.0.lock().unwrap();
        if let Some((old, _)) = map.get(id) {
            old.store(true, Ordering::SeqCst);
        }
        let flag = Arc::new(AtomicBool::new(false));
        map.insert(id.to_string(), (flag.clone(), false));
        flag
    }
    /// Claim an idle library without superseding a scan.
    fn try_claim(&self, id: &str) -> Option<Arc<AtomicBool>> {
        self.claim_idle(id, true)
    }
    /// Compare the Stop time and claim under the same active-map lock as Stop.
    pub(crate) fn watcher_decision(&self, id: &str, event: Instant, exists: bool) -> WatchDecision {
        let mut map = self.0.lock().unwrap();
        if !exists || self.1.lock().unwrap().get(id).map_or(false, |stop| event <= *stop) { return WatchDecision::Drop; }
        if map.contains_key(id) { return WatchDecision::Retry; }
        let flag = Arc::new(AtomicBool::new(false));
        map.insert(id.to_string(), (flag.clone(), false));
        WatchDecision::Claimed(flag)
    }
    fn claim_idle(&self, id: &str, repair: bool) -> Option<Arc<AtomicBool>> {
        let mut map = self.0.lock().unwrap();
        if map.contains_key(id) { return None; }
        let flag = Arc::new(AtomicBool::new(false));
        map.insert(id.to_string(), (flag.clone(), repair));
        Some(flag)
    }
    pub(crate) fn release(&self, id: &str, flag: &Arc<AtomicBool>) {
        let mut map = self.0.lock().unwrap();
        if map.get(id).map_or(false, |(current, _)| Arc::ptr_eq(current, flag)) {
            map.remove(id);
        }
    }
    fn cancel(&self, id: &str, stop: Option<Instant>) -> bool {
        let map = self.0.lock().unwrap();
        if let Some((f, repair)) = map.get(id) {
            f.store(true, Ordering::SeqCst);
            if let (false, Some(time)) = (*repair, stop) {
                self.1.lock().unwrap().entry(id.to_string()).and_modify(|old| *old = (*old).max(time)).or_insert(time);
            }
            *repair
        } else {
            false
        }
    }
}

#[derive(Clone, Serialize)]
struct ScanProgress {
    #[serde(rename = "libId")]
    lib_id: String,
    models: u32,
    files: u32,
    done: bool,
    cancelled: bool,
    /// "scanning" (walking + indexing) | "previews" (building image cache) | "done".
    phase: String,
    /// New/changed models written this scan (lets the UI stay silent on no-op rescans).
    changed: u32,
}

fn emit_progress(app: &tauri::AppHandle, lib_id: &str, models: u32, files: u32, done: bool, cancelled: bool, phase: &str, changed: u32) {
    let _ = app.emit(
        "scan-progress",
        ScanProgress { lib_id: lib_id.to_string(), models, files, done, cancelled, phase: phase.to_string(), changed },
    );
}

const PRINTABLE: [&str; 5] = ["stl", "3mf", "obj", "step", "stp"];
const IMAGE: [&str; 5] = ["png", "jpg", "jpeg", "webp", "gif"];

fn is_image(ext: &str) -> bool {
    IMAGE.contains(&ext)
}

const PREVIEW_NAMES: [&str; 6] = ["render", "preview", "cover", "main", "thumb", "hero"];
const IMG_DIR_HINTS: [&str; 4] = ["render", "image", "photo", "pic"];

fn name_score(stem: &str) -> Option<usize> {
    let n = stem.to_lowercase();
    PREVIEW_NAMES.iter().position(|k| n.contains(k))
}

/// Choose a model's preview image from its gathered files (the model groups its
/// whole subtree, so `files` already contains every image under it). Prefers a
/// descriptive filename (render/preview/cover/…), then an image sitting in a
/// render/photo-named folder, then the largest image (usually the hero render).
fn pick_preview(files: &[ScannedFile]) -> Option<String> {
    let in_img_dir = |path: &str| {
        Path::new(path)
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .map(|n| { let n = n.to_lowercase(); IMG_DIR_HINTS.iter().any(|k| n.contains(k)) })
            .unwrap_or(false)
    };
    files
        .iter()
        .filter(|f| is_image(&f.ext))
        // sort key: best name rank, then in-image-folder, then largest.
        .min_by(|a, b| {
            let ra = name_score(&stem_of(&a.name)).unwrap_or(usize::MAX);
            let rb = name_score(&stem_of(&b.name)).unwrap_or(usize::MAX);
            ra.cmp(&rb)
                .then(in_img_dir(&b.path).cmp(&in_img_dir(&a.path)))
                .then(b.size.cmp(&a.size))
        })
        .map(|f| f.path.clone())
}
const GEOMS: [&str; 9] = ["vase", "gear", "d20", "cube", "torusknot", "bracket", "figurine", "flexi", "box"];
const PALETTE: [&str; 9] = [
    "#d98a4a", "#cf9248", "#e0703a", "#c2693d", "#5b8a72",
    "#4f86b3", "#9a6cc4", "#b5604f", "#6f8c5a",
];

// ── small helpers ────────────────────────────────────────────────────────────
fn fnv1a(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// Cache key of a project's plates: hex of a hash over the path, size and mtime, so a
/// changed project misses. The `plates-v2|` tag keeps it apart from other `fnv1a` keys
/// and from the untagged keys an earlier plate cache used.
fn plate_cache_key(path: &str, size: u64, mtime: u128) -> String {
    format!("{:x}", fnv1a(&format!("plates-v2|{path}|{size}|{mtime}")))
}

fn geometry_for(s: &str) -> String {
    GEOMS[(fnv1a(s) % GEOMS.len() as u64) as usize].to_string()
}
fn color_for(s: &str) -> String {
    PALETTE[(fnv1a(s) % PALETTE.len() as u64) as usize].to_string()
}

fn slug(s: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for c in s.to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
            prev_dash = false;
        } else if !prev_dash {
            out.push('_');
            prev_dash = true;
        }
    }
    out.trim_matches('_').to_string()
}

fn prettify(s: &str) -> String {
    let cleaned = s.replace(['_', '-'], " ");
    let mut out = String::new();
    for (i, word) in cleaned.split_whitespace().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        let mut chars = word.chars();
        if let Some(first) = chars.next() {
            out.extend(first.to_uppercase());
            out.push_str(chars.as_str());
        }
    }
    if out.is_empty() {
        s.to_string()
    } else {
        out
    }
}

/// Generic, non-descriptive folder names creators commonly use to bucket a
/// model's own files by export format, print-process, or pipeline stage
/// (`Batman Helmet/STLs/`, `Dragon Bust/Presupported/`, `Prop/3MF/`,
/// `Figure/Source/`…). None of these identify the model itself. List = the
/// mesh/CAD file-format words a "one folder per format" export produces
/// (stl/obj/3mf/step/mesh); the generic organizational nouns used for a folder
/// that just holds model files (file/part/print/printable/model/source/output),
/// each singular and plural; the support-state buckets ubiquitous in miniature
/// releases (supported/unsupported/presupported/supports); slicer-project and
/// output buckets (chitubox/gcode/sliced); and the FDM process bucket used
/// when a creator ships both an FDM and a resin mesh for the same model.
/// Matched case-insensitively, and after the same `_`/`-` → space normalization
/// `prettify` uses, so `STLs`, `st_ls`-style spacing variants, `Pre-Supported`,
/// `pre_supported`, etc. all match via the single `"pre supported"` entry
/// below — no separate hyphen/underscore variant entries are needed.
///
/// Deliberately NOT included: `resin` and `lys` (Lychee Slicer's project-file
/// bucket) — both are ordinary words a creator could plausibly title a model
/// or collection with (a lamp/glass piece called "Resin", a piece called
/// "Lys" — Danish/Norwegian for "light"), and neither is required for
/// tagging (the "resin" material tag already matches on the full folder path
/// in `auto_tags`, independent of this list). `tiles` also stays out: unlike
/// every word above, it names WHAT the models are (a set of dungeon/terrain
/// tile pieces), not how/when they were exported — popping it would misname
/// the tile set itself, replacing "Tiles" with its parent's name.
const GENERIC_SEGMENTS: &[&str] = &[
    "stl", "stls", "obj", "objs", "3mf", "3mfs", "step", "stp", "mesh", "meshes",
    "file", "files", "part", "parts", "print", "prints", "printable", "printables",
    "model", "models", "source", "sources", "output", "outputs",
    "supported", "unsupported", "presupported", "pre supported", "supports",
    "chitubox", "gcode", "sliced", "fdm",
];

/// Is this a generic bucket folder name (see `GENERIC_SEGMENTS`), not a
/// meaningful name on its own?
fn is_generic_segment(s: &str) -> bool {
    let norm = s.replace(['_', '-'], " ");
    let norm: String = norm.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
    GENERIC_SEGMENTS.contains(&norm.as_str())
}

fn ext_of(name: &str) -> String {
    let e = Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    if e == "stp" {
        "step".to_string()
    } else {
        e
    }
}

fn stem_of(name: &str) -> String {
    Path::new(name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(name)
        .to_string()
}

fn is_printable(ext: &str) -> bool {
    PRINTABLE.contains(&ext) || ext == "step"
}

/// Files that define a model on their own: printable meshes plus Blender sources.
/// A folder containing one of these (even a `.blend`-only folder) is a model.
fn is_model_file(ext: &str) -> bool {
    is_printable(ext) || ext == "blend"
}

/// Heuristic auto-tagging from folder/file names. Returns (tags, supports).
fn auto_tags(haystack: &str, file_exts: &[String], multi: bool) -> (Vec<String>, bool) {
    let h = haystack.to_lowercase();
    let mut tags: Vec<String> = Vec::new();
    let add = |t: &str, tags: &mut Vec<String>| {
        let s = t.to_string();
        if !tags.contains(&s) {
            tags.push(s);
        }
    };

    // materials
    for (kw, tag) in [
        ("petg", "PETG"), ("pla", "PLA"), ("abs", "ABS"), ("tpu", "TPU"),
        ("asa", "ASA"), ("nylon", "nylon"), ("resin", "resin"),
    ] {
        if h.contains(kw) {
            add(tag, &mut tags);
        }
    }

    // support handling
    let support_free = h.contains("support-free") || h.contains("supportfree")
        || h.contains("support free") || h.contains("no-support") || h.contains("no support");
    let mut supports = false;
    if support_free {
        add("support-free", &mut tags);
    } else if h.contains("support") {
        supports = true;
        add("supports", &mut tags);
    }

    // shape / category keywords
    for (kw, tag) in [
        ("print-in-place", "print-in-place"), ("printinplace", "print-in-place"),
        ("print in place", "print-in-place"), ("low poly", "low-poly"),
        ("flexi", "articulated"), ("articulated", "articulated"), ("fidget", "fidget"),
        ("vase", "vase-mode"), ("planter", "home"), ("pot", "home"), ("hook", "home"),
        ("miniature", "miniature"), ("mini", "miniature"), ("dice", "dice"),
        ("bracket", "functional"), ("mount", "functional"), ("gear", "functional"),
        ("jig", "functional"), ("clip", "functional"), ("low-poly", "low-poly"),
        ("lowpoly", "low-poly"), ("toy", "toy"), ("decor", "decorative"),
        ("terrain", "tabletop"), ("tabletop", "tabletop"),
    ] {
        if h.contains(kw) {
            add(tag, &mut tags);
        }
    }

    // file-type tags
    let mut exts = file_exts.to_vec();
    exts.sort();
    exts.dedup();
    for e in exts {
        add(&e, &mut tags);
    }
    if multi {
        add("multi-part", &mut tags);
    }
    (tags, supports)
}

/// epoch seconds → "YYYY-MM-DD" (Howard Hinnant's civil-from-days).
fn iso_date(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{:04}-{:02}-{:02}", y, m, d)
}

/// A path's modification time in epoch seconds (0 if unavailable).
/// True if `path` is on a network filesystem (SMB/NFS/AFP/WebDAV). FSEvents over
/// such mounts fires phantom/repeating change events, so we never auto-watch them
/// (it caused an endless rescan loop). macOS reads statfs; Linux reads the real
/// filesystem type out of /proc/self/mountinfo; other platforms assume local.
#[cfg(target_os = "macos")]
pub fn is_network_path(path: &Path) -> bool {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let c = match CString::new(path.as_os_str().as_bytes()) {
        Ok(c) => c,
        Err(_) => return false,
    };
    unsafe {
        let mut sfs: libc::statfs = std::mem::zeroed();
        if libc::statfs(c.as_ptr(), &mut sfs) != 0 {
            return false;
        }
        let ty: String = sfs
            .f_fstypename
            .iter()
            .take_while(|&&ch| ch != 0)
            .map(|&ch| ch as u8 as char)
            .collect::<String>()
            .to_lowercase();
        ["smb", "nfs", "afp", "webdav", "cifs", "ftp"].iter().any(|k| ty.contains(k))
    }
}

#[cfg(target_os = "linux")]
pub fn is_network_path(path: &Path) -> bool {
    // `statfs.f_type` is NOT enough here: a NAS reached through GVFS (the ordinary
    // desktop route — Files' "Connect to Server") reports the generic FUSE magic,
    // indistinguishable from a local FUSE mount. /proc/self/mountinfo carries the
    // real type, including the `fuse.<subtype>` that names the share.
    // Resolve symlinks so a local-looking path into a share is still caught; the
    // caller already stats this path, so this adds no new exposure to a wedged mount.
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if !resolved.is_absolute() {
        return false;
    }
    match std::fs::read_to_string("/proc/self/mountinfo") {
        Ok(mi) => mount_fstype_for(&resolved, &mi).is_some_and(fstype_is_network),
        Err(_) => false,
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn is_network_path(_path: &Path) -> bool {
    false
}

/// True for filesystem types that live on another machine. Watching one is the
/// problem: change notifications over a share are unreliable (FSEvents repeats
/// them forever), so a watched share re-triggers its own rescan, endlessly.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn fstype_is_network(fstype: &str) -> bool {
    const NET: &[&str] = &[
        "cifs", "smb3", "smbfs", "nfs", "nfs4", "afs", "ceph", "glusterfs", "9p", "ncpfs", "coda",
    ];
    // Userspace network filesystems all surface as `fuse.<subtype>`. Bare `fuse`
    // and `fuseblk` are local (AppImage, MTP, ntfs-3g) and stay watchable —
    // over-blocking them would silently drop live updates for local libraries.
    const FUSE_NET: &[&str] = &[
        "gvfsd-fuse", "sshfs", "rclone", "davfs", "s3fs", "curlftpfs", "smbnetfs", "cephfs",
    ];
    match fstype.strip_prefix("fuse.") {
        Some(subtype) => FUSE_NET.contains(&subtype),
        None => NET.contains(&fstype),
    }
}

/// The filesystem type of the mount containing `path`, read out of the contents
/// of /proc/self/mountinfo. Takes the text rather than the file so it is testable.
///
/// Line shape (kernel `fs/proc_namespace.c`):
///   36 35 98:0 /mnt1 /mnt2 rw,noatime shared:1 - ext3 /dev/root rw
///                    ^ field 5: mount point        ^ first field after " - ": fstype
/// A variable number of optional `shared:1`-style tags sit before the separator,
/// so " - " is what splits the two halves — not a fixed column.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn mount_fstype_for<'a>(path: &Path, mountinfo: &'a str) -> Option<&'a str> {
    let target = path.to_str()?;
    let mut best: Option<(usize, &'a str)> = None;
    for line in mountinfo.lines() {
        let Some((head, tail)) = line.split_once(" - ") else { continue };
        let Some(mount_point) = head.split_whitespace().nth(4).map(unescape_octal) else { continue };
        let Some(fstype) = tail.split_whitespace().next() else { continue };
        if !path_under(target, &mount_point) {
            continue;
        }
        // Longest mount point wins; on a tie the later line wins, since an
        // overmount shadows whatever it was stacked on.
        if best.map_or(true, |(len, _)| mount_point.len() >= len) {
            best = Some((mount_point.len(), fstype));
        }
    }
    best.map(|(_, fstype)| fstype)
}

/// Component-wise containment: `/mnt/nas` holds `/mnt/nas/a` but not `/mnt/nasty`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn path_under(target: &str, mount_point: &str) -> bool {
    if mount_point == "/" {
        return target.starts_with('/');
    }
    target.starts_with(mount_point)
        && matches!(target.as_bytes().get(mount_point.len()), None | Some(b'/'))
}

/// mountinfo escapes space, tab, newline and backslash in paths as octal (`\040`).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn unescape_octal(s: &str) -> String {
    if !s.contains('\\') {
        return s.to_string();
    }
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let esc = (b[i] == b'\\' && i + 3 < b.len())
            .then(|| std::str::from_utf8(&b[i + 1..i + 4]).ok())
            .flatten()
            .and_then(|o| u8::from_str_radix(o, 8).ok());
        match esc {
            Some(byte) => {
                out.push(byte);
                i += 4;
            }
            None => {
                out.push(b[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn mtime_secs(p: &Path) -> i64 {
    std::fs::metadata(p)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

// ── scanning ─────────────────────────────────────────────────────────────────
#[derive(Debug)]
struct ScannedFile {
    name: String,
    ext: String,
    size: u64,
    path: String,
}

/// Walk `root`, returning (model_dir_path → files-directly-in-it) for every
/// directory that directly contains at least one printable file. Retained for
/// `persist_scan`/tests; the live scanner uses the streaming `scan_stream`.
#[allow(dead_code)]
fn collect_model_dirs(
    root: &Path,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(u32),
) -> BTreeMap<PathBuf, Vec<ScannedFile>> {
    let mut dirs: BTreeMap<PathBuf, Vec<ScannedFile>> = BTreeMap::new();
    let mut seen: u32 = 0;
    for entry in WalkDir::new(root).follow_links(false).into_iter().filter_map(|e| e.ok()) {
        if cancel.load(Ordering::SeqCst) {
            break;
        }
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        let name = match path.file_name().and_then(|n| n.to_str()) {
            Some(n) => n.to_string(),
            None => continue,
        };
        if name.starts_with('.') {
            continue;
        }
        let ext = ext_of(&name);
        let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
        let parent = match path.parent() {
            Some(p) => p.to_path_buf(),
            None => continue,
        };
        dirs.entry(parent).or_default().push(ScannedFile {
            name,
            ext,
            size,
            path: path.to_string_lossy().to_string(),
        });
        seen += 1;
        if seen % 1000 == 0 {
            on_progress(seen);
        }
    }
    // keep only dirs that hold a printable file
    dirs.retain(|_, files| files.iter().any(|f| is_printable(&f.ext)));
    dirs
}

/// A fully-computed model ready to insert — built from the filesystem walk with
/// NO database lock held, so the (potentially slow, network-bound) computation
/// never blocks other DB access.
struct ModelRecord {
    id: String,
    name: String,
    creator_slug: String,
    creator_name: String,
    collection_slug: String,
    collection_name: String,
    geometry: String,
    color: String,
    supports: bool,
    added: String,
    folder: String,
    file_count: u32,
    total_size: u64,
    dir_mtime: i64,
    preview: Option<String>,
    tags: Vec<String>,
    files: Vec<ScannedFile>,
}

/// Compute a model record for one directory (pure CPU/FS read; no DB).
/// `mtime` is the directory's modification time (epoch secs) — used both for the
/// "added" date and as the incremental-rescan change fingerprint.
fn compute_record(root: &Path, dir: &Path, mtime: i64, files: Vec<ScannedFile>) -> ModelRecord {
    let rel = dir.strip_prefix(root).unwrap_or(dir);
    let segs: Vec<String> = rel
        .components()
        .filter_map(|c| c.as_os_str().to_str().map(|s| s.to_string()))
        .collect();

    // Walk up past trailing generic "bucket" segments (Batman Helmet/STLs/,
    // Dungeon Wall Set/Tiles/…) so the model's DISPLAY NAME comes from a
    // meaningful ancestor instead of a format/export-stage folder. This only
    // reshapes which segment plays which naming role below — `folder`/`id`
    // (grouping/identity) is derived from `dir` unchanged, further down. `named`
    // never shrinks below 1 element, so this can't walk past the creator segment
    // and can't produce an empty name; because creator/collection/model are all
    // re-derived from this SAME shrunk list (not just the model name in
    // isolation), a consumed segment naturally takes over the next role down
    // instead of being duplicated as both e.g. the collection and the model name.
    let mut named: Vec<&str> = segs.iter().map(|s| s.as_str()).collect();
    while named.len() > 1 && is_generic_segment(named[named.len() - 1]) {
        named.pop();
    }

    let (creator_name, collection_name, model_name) = match named.len() {
        0 => ("Uncategorized".to_string(), String::new(), prettify(&file_name(root))),
        1 => ("Uncategorized".to_string(), String::new(), prettify(named[0])),
        2 => (prettify(named[0]), String::new(), prettify(named[1])),
        _ => (prettify(named[0]), prettify(named[1]), prettify(named[named.len() - 1])),
    };

    let folder = dir.to_string_lossy().to_string();
    let model_id = format!("m{:x}", fnv1a(&folder));
    let added = iso_date(mtime);
    let printable: Vec<&ScannedFile> = files.iter().filter(|f| is_printable(&f.ext)).collect();
    let total_size: u64 = files.iter().map(|f| f.size).sum();
    let fcount = files.len() as u32;

    let hay = format!(
        "{} {} {}",
        model_name,
        rel.to_string_lossy(),
        files.iter().map(|f| f.name.as_str()).collect::<Vec<_>>().join(" ")
    );
    let printable_exts: Vec<String> = printable.iter().map(|f| f.ext.clone()).collect();
    let (tags, supports) = auto_tags(&hay, &printable_exts, printable.len() > 1);
    let preview = pick_preview(&files);

    ModelRecord {
        id: model_id,
        name: model_name,
        creator_slug: slug(&creator_name),
        creator_name,
        collection_slug: slug(&collection_name),
        collection_name,
        geometry: geometry_for(&folder),
        color: color_for(&folder),
        supports,
        added,
        folder,
        file_count: fcount,
        total_size,
        dir_mtime: mtime,
        preview,
        tags,
        files,
    }
}

/// Insert one computed record (call inside a transaction).
fn insert_record(conn: &Connection, lib_id: &str, rec: &ModelRecord) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO models (id, library_id, name, creator, collection, geometry, color,
            license, source, source_url, supports, added, descr, folder, file_count, total_size, dir_mtime, preview)
         VALUES (?1,?2,?3,?4,?5,?6,?7,'Unknown','Local','',?8,?9,'',?10,?11,?12,?13,?14)",
        params![
            rec.id, lib_id, rec.name, rec.creator_slug, rec.collection_slug,
            rec.geometry, rec.color, rec.supports as i32, rec.added, rec.folder,
            rec.file_count, rec.total_size as i64, rec.dir_mtime, rec.preview
        ],
    )?;
    remember_name(conn, "creator", &rec.creator_slug, &rec.creator_name)?;
    if !rec.collection_name.is_empty() {
        remember_name(conn, "collection", &rec.collection_slug, &rec.collection_name)?;
    }
    for f in &rec.files {
        let part = is_printable(&f.ext);
        conn.execute(
            "INSERT INTO files (model_id, name, type, size, path, is_part, geometry, color)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
            params![rec.id, f.name, f.ext, f.size as i64, f.path, part as i32, geometry_for(&f.path), color_for(&f.path)],
        )?;
    }
    for t in &rec.tags {
        let _ = conn.execute("INSERT OR IGNORE INTO tags (model_id, tag) VALUES (?1,?2)", params![rec.id, t]);
    }
    Ok(())
}

/// Synchronous full scan into the given connection (one transaction). Drives the
/// SAME `collect_tree` + `group_models` phases the live incremental scanner
/// (`do_scan`) uses, so this test helper can never disagree with production about
/// what counts as a model (candidacy, container/nesting absorption, the
/// printable-or-`.blend` rule — see `group_models`). Used by tests; the live app
/// uses `do_scan` (background, chunked, incremental).
#[allow(dead_code)]
fn persist_scan(conn: &mut Connection, lib_id: &str, root: &Path) -> rusqlite::Result<(u32, u32)> {
    conn.execute("DELETE FROM models WHERE library_id = ?1", params![lib_id])?;

    let dirs = Arc::new(Mutex::new(BTreeMap::new()));
    let d2 = dirs.clone();
    let on_dir: Arc<dyn Fn(PathBuf, Vec<ScannedFile>, i64) + Send + Sync> =
        Arc::new(move |p, f, m| { d2.lock().unwrap().insert(p, (f, m)); });
    collect_tree(root, Arc::new(AtomicBool::new(false)), 4, on_dir);
    let dirs = dirs.lock().unwrap().clone();
    let grouped = group_models(root, &dirs);

    let mut models = 0u32;
    let mut files = 0u32;
    let tx = conn.transaction()?;
    for gm in grouped {
        let rec = compute_record(root, &gm.dir, gm.fingerprint, gm.files);
        files += rec.file_count;
        insert_record(&tx, lib_id, &rec)?;
        models += 1;
    }
    tx.commit()?;
    Ok((models, files))
}

const SCAN_CHUNK: usize = 200;
const SCAN_BATCH: usize = 40;

/// Recursively walk `root`, invoking `on_model` for every directory that directly
/// contains a printable file — STREAMING, so models are emitted as they're found
/// (no full-tree buffering). This lets the caller persist results progressively,
/// so the library fills in during a slow/network walk instead of staying empty
/// until the very end. Returns the total number of read errors encountered.
/// Superseded by `scan_parallel` in the live path; kept for the benchmark/test.
#[allow(dead_code)]
fn scan_stream(
    root: &Path,
    cancel: &AtomicBool,
    on_model: &mut dyn FnMut(ModelRecord),
    on_files: &mut dyn FnMut(u32),
) -> u32 {
    let mut stack = vec![root.to_path_buf()];
    let mut seen: u32 = 0;
    let mut errors: u32 = 0;
    while let Some(dir) = stack.pop() {
        if cancel.load(Ordering::SeqCst) {
            return errors;
        }
        let rd = match std::fs::read_dir(&dir) {
            Ok(r) => r,
            Err(_) => { errors += 1; continue; }
        };
        let mut files: Vec<ScannedFile> = Vec::new();
        for ent in rd.filter_map(|e| e.ok()) {
            let name = ent.file_name().to_string_lossy().to_string();
            if name.starts_with('.') {
                continue;
            }
            let ft = match ent.file_type() {
                Ok(t) => t,
                Err(_) => { errors += 1; continue; }
            };
            let path = ent.path();
            if ft.is_dir() {
                stack.push(path);
            } else if ft.is_file() {
                let ext = ext_of(&name);
                let size = ent.metadata().map(|m| m.len()).unwrap_or(0);
                files.push(ScannedFile { name, ext, size, path: path.to_string_lossy().to_string() });
                seen += 1;
                if seen % 500 == 0 {
                    on_files(seen);
                }
            }
        }
        if files.iter().any(|f| is_printable(&f.ext)) {
            let mt = mtime_secs(&dir);
            on_model(compute_record(root, &dir, mt, files));
        }
    }
    errors
}

/// Default walker concurrency. High enough to overlap per-entry I/O latency on
/// USB/HDD/network volumes (where serial stat/readdir round-trips dominate),
/// low enough to avoid thrashing a single spindle.
const WALK_THREADS: usize = 16;

/// Bump when the scan/grouping logic changes so installed libraries rebuild once
/// on the next scan (v2 = subtree model grouping; v3 = model display names walk
/// up past a generic bucket leaf segment like `STLs`, see
/// `GENERIC_SEGMENTS`/`is_generic_segment`; v4 = `GENERIC_SEGMENTS` widened to
/// cover the support-state/slicer/process buckets common in miniature
/// releases, e.g. `Presupported`/`Chitubox`/`FDM`).
const SCAN_VERSION: i64 = 4;

/// A message from a walker thread to the DB writer.
/// (Retained for the `bench_walk` benchmark; the live scan uses `collect_tree`.)
#[allow(dead_code)]
enum ScanMsg {
    /// A new or changed model directory — write/replace it.
    Model(Box<ModelRecord>),
    /// An unchanged model directory (id only) — keep its existing DB row & thumbnail.
    Unchanged(String),
}

/// PARALLEL streaming walk: each directory is processed on a worker thread
/// (jwalk), so the many slow per-entry `stat`/`readdir` calls overlap instead of
/// running serially. INCREMENTAL: if a model directory's mtime matches the
/// `existing` fingerprint, it's reported `Unchanged` (skipping per-file stats and
/// any DB/thumbnail work); otherwise its files are read and a `Model` is emitted.
#[allow(dead_code)]
fn scan_parallel(
    root: &Path,
    cancel: Arc<AtomicBool>,
    threads: usize,
    existing: Arc<std::collections::HashMap<String, i64>>,
    on_msg: Arc<dyn Fn(ScanMsg) + Send + Sync>,
) {
    let root_for_closure = root.to_path_buf();
    let cancel_cl = cancel.clone();
    let walk = jwalk::WalkDir::new(root)
        .skip_hidden(true)
        .parallelism(jwalk::Parallelism::RayonNewPool(threads.max(1)))
        .process_read_dir(move |_depth, dir_path, _state, children| {
            if cancel_cl.load(Ordering::SeqCst) {
                children.clear();
                return;
            }
            let folder = dir_path.to_string_lossy().to_string();
            let model_id = format!("m{:x}", fnv1a(&folder));
            let mtime = mtime_secs(dir_path);

            // Incremental fast path: known directory, unchanged mtime → skip all
            // per-file stats and DB work, just keep the existing row/thumbnail.
            if existing.get(&model_id) == Some(&mtime) {
                on_msg(ScanMsg::Unchanged(model_id));
                return;
            }

            let mut files: Vec<ScannedFile> = Vec::new();
            for dirent in children.iter().flatten() {
                let name = dirent.file_name().to_string_lossy().to_string();
                if name.starts_with('.') {
                    continue;
                }
                // One metadata() gives type + size, reliable even where readdir
                // d_type is unavailable (exFAT/SMB).
                let md = match dirent.metadata() {
                    Ok(m) => m,
                    Err(_) => continue,
                };
                if !md.is_file() {
                    continue;
                }
                files.push(ScannedFile {
                    name: name.clone(),
                    ext: ext_of(&name),
                    size: md.len(),
                    path: dirent.path().to_string_lossy().to_string(),
                });
            }
            if files.iter().any(|f| is_printable(&f.ext)) {
                on_msg(ScanMsg::Model(Box::new(compute_record(&root_for_closure, dir_path, mtime, files))));
            }
        });
    for _ in walk {
        if cancel.load(Ordering::SeqCst) {
            break;
        }
    }
}

/// Upsert a batch of changed/new records in one short transaction (lock released
/// after). DELETE-by-id first so a changed model fully replaces its prior rows
/// (files/tags cascade); for a new model the delete is a harmless no-op.
fn flush_batch(db: &Mutex<Connection>, lib_id: &str, batch: &mut Vec<ModelRecord>, counters: &Cell<(u32, u32)>) {
    if batch.is_empty() {
        return;
    }
    if let Ok(mut conn) = db.lock() {
        if let Ok(tx) = conn.transaction() {
            let (mut models, mut files) = (0, 0);
            for rec in batch.iter() {
                let _ = tx.execute("DELETE FROM models WHERE id=?1", params![rec.id]);
                if insert_record(&tx, lib_id, rec).is_ok() {
                    models += 1;
                    files += rec.file_count;
                }
            }
            // If marking fails, drop the transaction rather than commit rows
            // whose missing previews would never be repaired after a crash.
            if (models == 0 || set_thumbs_pending(&tx, lib_id).is_ok()) && tx.commit().is_ok() {
                let (m, f) = counters.get();
                counters.set((m + models, f + files));
            }
        }
    }
    batch.clear();
}

/// Insert computed model dirs into the DB in small transactioned chunks, locking
/// only per chunk (never across the whole scan). Returns (models, files) written.
/// Retained as the reference implementation exercised by the lock-release test;
/// the live scanner uses the streaming `scan_stream` + `flush_batch` path.
#[allow(dead_code)]
fn write_chunked(
    db: &Mutex<Connection>,
    lib_id: &str,
    root: &Path,
    entries: &[(PathBuf, Vec<ScannedFile>)],
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(u32, u32),
) -> (u32, u32) {
    let mut models = 0u32;
    let mut files = 0u32;
    for chunk in entries.chunks(SCAN_CHUNK) {
        if cancel.load(Ordering::SeqCst) {
            break;
        }
        let recs: Vec<ModelRecord> =
            chunk.iter().map(|(dir, fs)| compute_record(root, dir, mtime_secs(dir), fs.clone())).collect();
        if let Ok(mut conn) = db.lock() {
            if let Ok(tx) = conn.transaction() {
                for rec in &recs {
                    if insert_record(&tx, lib_id, rec).is_ok() {
                        models += 1;
                        files += rec.file_count;
                    }
                }
                let _ = tx.commit();
            }
        } // lock released here, between chunks
        on_progress(models, files);
    }
    (models, files)
}

/// One model after grouping: its root directory, every file in its subtree (parts
/// + extras + images), and a change fingerprint (max mtime across the subtree).
struct GroupedModel {
    dir: PathBuf,
    files: Vec<ScannedFile>,
    fingerprint: i64,
}

/// PARALLEL tree collector: walk `root`, emitting (dir, loose-files, dir-mtime) for
/// every directory that holds at least one file. Used by the two-phase grouping
/// scan (collect the whole tree → group into models), so a model whose printables
/// live in nested subfolders is recognized as ONE model rather than fragmenting.
fn collect_tree(
    root: &Path,
    cancel: Arc<AtomicBool>,
    threads: usize,
    on_dir: Arc<dyn Fn(PathBuf, Vec<ScannedFile>, i64) + Send + Sync>,
) {
    let cancel_cl = cancel.clone();
    let walk = jwalk::WalkDir::new(root)
        .skip_hidden(true)
        .parallelism(jwalk::Parallelism::RayonNewPool(threads.max(1)))
        .process_read_dir(move |_depth, dir_path, _state, children| {
            if cancel_cl.load(Ordering::SeqCst) {
                children.clear();
                return;
            }
            let mut files: Vec<ScannedFile> = Vec::new();
            for dirent in children.iter().flatten() {
                let name = dirent.file_name().to_string_lossy().to_string();
                if name.starts_with('.') {
                    continue;
                }
                let md = match dirent.metadata() {
                    Ok(m) => m,
                    Err(_) => continue,
                };
                if !md.is_file() {
                    continue;
                }
                files.push(ScannedFile {
                    name: name.clone(),
                    ext: ext_of(&name),
                    size: md.len(),
                    path: dirent.path().to_string_lossy().to_string(),
                });
            }
            if !files.is_empty() {
                on_dir(dir_path.to_path_buf(), files, mtime_secs(dir_path));
            }
        });
    for _ in walk {
        if cancel.load(Ordering::SeqCst) {
            break;
        }
    }
}

/// Group collected directories into models. A directory is a **model root** when it
/// directly holds loose media (a printable OR an image); a directory of only
/// subfolders is a container (creator/tier/category) whose children are models in
/// their own right. Every directory's files are attributed to its nearest
/// ancestor-or-self model root, so a model absorbs its whole subtree (nested STL
/// folders → parts, any image → preview). Models with no printable are dropped.
fn group_models(root: &Path, dirs: &BTreeMap<PathBuf, (Vec<ScannedFile>, i64)>) -> Vec<GroupedModel> {
    // A "candidate" directly holds loose media: a model file (printable or .blend)
    // or an image.
    let candidates: HashSet<PathBuf> = dirs
        .iter()
        .filter(|(_, (files, _))| files.iter().any(|f| is_model_file(&f.ext) || is_image(&f.ext)))
        .map(|(p, _)| p.clone())
        .collect();
    // A model root is the SHALLOWEST candidate in its chain — a candidate with no
    // candidate ancestor. So a model with loose images + nested STL subfolders is
    // one model (the top), while a container (no loose media) lets each child be a
    // model in its own right.
    let roots: HashSet<PathBuf> = candidates
        .iter()
        .filter(|p| {
            let mut cur = p.parent();
            while let Some(c) = cur {
                if candidates.contains(c) {
                    return false; // a shallower candidate absorbs this one
                }
                if c == root {
                    break;
                }
                cur = c.parent();
            }
            true
        })
        .cloned()
        .collect();

    // Nearest ancestor-or-self model root for a directory (bounded by the library root).
    let nearest_root = |d: &Path| -> Option<PathBuf> {
        let mut cur: Option<&Path> = Some(d);
        while let Some(c) = cur {
            if roots.contains(c) {
                return Some(c.to_path_buf());
            }
            if c == root {
                break;
            }
            cur = c.parent();
        }
        None
    };

    let mut acc: BTreeMap<PathBuf, (Vec<ScannedFile>, i64)> = BTreeMap::new();
    for (dirp, (files, mt)) in dirs {
        if let Some(mr) = nearest_root(dirp) {
            let e = acc.entry(mr).or_insert_with(|| (Vec::new(), 0));
            e.0.extend(files.iter().map(|f| f.clone()));
            if *mt > e.1 {
                e.1 = *mt;
            }
        }
    }

    acc.into_iter()
        .filter(|(_, (files, _))| files.iter().any(|f| is_model_file(&f.ext)))
        .map(|(dir, (files, fingerprint))| GroupedModel { dir, files, fingerprint })
        .collect()
}

/// Deletion reconcile used by `do_scan`: remove every `models` row of this library
/// whose id was not seen on disk, and return how many were removed. Runs under the
/// caller's single DB lock, as one commit: search reads on its own connection and
/// must not see half a prune. The first error rolls everything back; the next scan
/// retries. `print_status` rows are deliberately left alone (see `write_print_status`).
fn reconcile_removed(conn: &Connection, lib_id: &str, seen: &HashSet<String>) -> rusqlite::Result<u32> {
    let tx = conn.unchecked_transaction()?;
    let ids: Vec<String> = tx
        .prepare("SELECT id FROM models WHERE library_id=?1")?
        .query_map(params![lib_id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut removed = 0u32;
    for id in ids.iter().filter(|id| !seen.contains(*id)) {
        tx.execute("DELETE FROM models WHERE id=?1", params![id])?;
        removed += 1;
    }
    tx.commit()?;
    Ok(removed)
}

/// Reconcile only if the scan still owns its work after obtaining the DB lock.
fn reconcile_scan(db: &Mutex<Connection>, lib_id: &str, seen: &HashSet<String>, cancel: &AtomicBool) -> rusqlite::Result<Option<u32>> {
    let conn = db.lock().map_err(|_| rusqlite::Error::InvalidQuery)?;
    if cancel.load(Ordering::SeqCst) { return Ok(None); }
    reconcile_removed(&conn, lib_id, seen).map(Some)
}

/// Write status and version independently unless this scan was stopped.
fn finish_scan_index(db: &Mutex<Connection>, lib_id: &str, watch_on: bool, cancel: &AtomicBool) -> bool {
    if let Ok(conn) = db.lock() {
        if cancel.load(Ordering::SeqCst) { return false; }
        if let Err(e) = conn.execute(
            "UPDATE libraries SET status=?2, last='just now' WHERE id=?1",
            params![lib_id, if watch_on { "watching" } else { "idle" }],
        ) { eprintln!("[scan] {lib_id}: couldn't write status: {e}"); }
        if let Err(e) = conn.execute(
            "INSERT INTO settings (key,value) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value=?2",
            params![format!("scan_version:{lib_id}"), SCAN_VERSION.to_string()],
        ) { eprintln!("[scan] {lib_id}: couldn't write scan version: {e}"); }
    } else {
        eprintln!("[scan] {lib_id}: couldn't finish index: database lock poisoned");
    }
    true
}

/// `rebuild_fts` as one commit, so that Quick Find's own connection never sees the
/// index between the delete and the inserts.
fn rebuild_fts_atomic(conn: &Connection) -> rusqlite::Result<()> {
    let tx = conn.unchecked_transaction()?;
    rebuild_fts(&tx)?;
    tx.commit()
}

/// Read the indexed model and file totals for one library.
fn library_totals(conn: &Connection, lib_id: &str) -> rusqlite::Result<(u32, u32)> {
    conn.query_row(
        "SELECT COUNT(*), COALESCE(SUM(file_count),0) FROM models WHERE library_id=?1",
        params![lib_id], |r| Ok((r.get(0)?, r.get(1)?)),
    )
}

struct Phase3Result {
    seen: HashSet<String>,
    changed: u32,
    written: u32,
    cancelled: bool,
}

/// Compute outside the DB lock and persist complete rows in short batches.
fn index_grouped_models(
    db: &Mutex<Connection>, lib_id: &str, root: &Path, models: Vec<GroupedModel>,
    existing: &HashMap<String, i64>, cancel: &AtomicBool, mut progress: impl FnMut(u32),
) -> Phase3Result {
    let mut seen = HashSet::new();
    let counters = Cell::new((0u32, 0u32));
    let mut batch = Vec::new();
    let mut changed = 0u32;
    let mut last_reload = 0u32;
    for gm in models {
        if cancel.load(Ordering::SeqCst) {
            return Phase3Result { seen, changed, written: counters.get().0, cancelled: true };
        }
        let id = format!("m{:x}", fnv1a(&gm.dir.to_string_lossy()));
        seen.insert(id.clone());
        if existing.get(&id) == Some(&gm.fingerprint) {
            continue;
        }
        changed += 1;
        batch.push(compute_record(root, &gm.dir, gm.fingerprint, gm.files));
        if batch.len() >= SCAN_BATCH {
            if cancel.load(Ordering::SeqCst) {
                return Phase3Result { seen, changed, written: counters.get().0, cancelled: true };
            }
            flush_batch(db, lib_id, &mut batch, &counters);
            if changed - last_reload >= 80 {
                last_reload = changed;
                progress(seen.len() as u32);
            }
        }
    }
    if cancel.load(Ordering::SeqCst) {
        return Phase3Result { seen, changed, written: counters.get().0, cancelled: true };
    }
    flush_batch(db, lib_id, &mut batch, &counters);
    Phase3Result { seen, changed, written: counters.get().0, cancelled: false }
}

/// Finish cancellation with current library totals and refresh the UI afterwards.
fn finish_cancelled_scan(app: &tauri::AppHandle, db: &Mutex<Connection>, lib_id: &str, changed: u32) {
    let counts = db.lock().ok().and_then(|conn| library_totals(&conn, lib_id).ok()).unwrap_or((0, 0));
    emit_progress(app, lib_id, counts.0, counts.1, true, true, "done", changed);
    let _ = app.emit("dataset-changed", ());
}

fn rebuild_written_fts(db: &Mutex<Connection>, written: u32) {
    if written > 0 {
        if let Ok(conn) = db.lock() {
            let _ = rebuild_fts_atomic(&conn);
        }
    }
}

/// Background-safe INCREMENTAL scan. Two-phase: walk the whole tree with NO DB lock
/// held (parallel worker threads), then group directories into models (a model
/// absorbs nested part/asset subfolders). Models whose subtree fingerprint matches
/// the stored value are kept as-is (no DB write, no thumbnail re-render); only
/// new/changed models are upserted, and models whose folders disappeared are
/// removed. Cancellable; surfaces read errors (permission) as an 'error' status.
pub fn do_scan(app: &tauri::AppHandle, lib_id: &str, root: &Path, cancel: Arc<AtomicBool>, force: bool) {
    let db = app.state::<Db>();

    // Up-front readability probe → clean 'error' status on permission failure
    // (vs. a folder that's simply readable but has no printable files = idle).
    let root_ok = std::fs::read_dir(root).is_ok();

    if let Ok(conn) = db.0.lock() {
        if !cancel.load(Ordering::SeqCst) {
            let _ = conn.execute("UPDATE libraries SET status='scanning' WHERE id=?1", params![lib_id]);
        }
    }
    if cancel.load(Ordering::SeqCst) {
        finish_cancelled_scan(app, &db.0, lib_id, 0);
        return;
    }
    emit_progress(app, lib_id, 0, 0, false, false, "scanning", 0);

    if !root_ok {
        if let Ok(conn) = db.0.lock() {
            if !cancel.load(Ordering::SeqCst) {
                let _ = conn.execute("UPDATE libraries SET status='error', last='just now' WHERE id=?1", params![lib_id]);
            }
        }
        if cancel.load(Ordering::SeqCst) {
            finish_cancelled_scan(app, &db.0, lib_id, 0);
            return;
        }
        eprintln!("[scan] {lib_id}: cannot read {} (permission?)", root.display());
        let counts = db.0.lock().ok().and_then(|conn| library_totals(&conn, lib_id).ok()).unwrap_or((0, 0));
        emit_progress(app, lib_id, counts.0, counts.1, true, false, "done", 0);
        let _ = app.emit("dataset-changed", ());
        return;
    }

    // Force a one-time full rebuild when the scan/grouping logic changes (the
    // incremental mtime fingerprint can't detect that grouping itself changed, so
    // an upgraded install would otherwise keep stale rows). Per-library marker.
    let ver_key = format!("scan_version:{lib_id}");
    let stored_ver: i64 = db.0.lock().ok()
        .and_then(|c| c.query_row("SELECT value FROM settings WHERE key=?1", params![ver_key], |r| r.get::<_, String>(0)).ok())
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let force = force || stored_ver != SCAN_VERSION;

    // Load existing fingerprints (model id → dir mtime) for incremental diffing.
    // A forced rescan starts from an empty map so every directory is reprocessed.
    let mut existing_map: HashMap<String, i64> = HashMap::new();
    if !force {
        if let Ok(conn) = db.0.lock() {
            if let Ok(mut st) = conn.prepare("SELECT id, dir_mtime FROM models WHERE library_id=?1") {
                if let Ok(rows) = st.query_map(params![lib_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))) {
                    for row in rows.flatten() { existing_map.insert(row.0, row.1); }
                }
            }
        }
    }
    let existing = Arc::new(existing_map);

    // ── Phase 1: collect the whole tree (parallel walk, no DB lock) ──
    let (tx, rx) = crossbeam_channel::unbounded::<(PathBuf, Vec<ScannedFile>, i64)>();
    let root_buf = root.to_path_buf();
    let cancel_walk = cancel.clone();
    let on_dir: Arc<dyn Fn(PathBuf, Vec<ScannedFile>, i64) + Send + Sync> =
        Arc::new(move |p, f, m| { let _ = tx.send((p, f, m)); });
    let walker = std::thread::spawn(move || {
        collect_tree(&root_buf, cancel_walk, WALK_THREADS, on_dir);
    });

    let mut dirs: BTreeMap<PathBuf, (Vec<ScannedFile>, i64)> = BTreeMap::new();
    let mut file_total = 0u32;
    while let Ok((p, files, mt)) = rx.recv() {
        if cancel.load(Ordering::SeqCst) {
            break;
        }
        file_total += files.len() as u32;
        dirs.insert(p, (files, mt));
        if dirs.len() % 64 == 0 {
            emit_progress(app, lib_id, 0, file_total, false, false, "scanning", 0);
        }
    }
    let _ = walker.join();

    if cancel.load(Ordering::SeqCst) {
        finish_cancelled_scan(app, &db.0, lib_id, 0);
        return;
    }

    // ── Phase 2: group directories into models (a model absorbs its subtree) ──
    let models = group_models(root, &dirs);

    // ── Phase 3: incremental upsert (skip models whose subtree is unchanged) ──
    let phase = index_grouped_models(&db.0, lib_id, root, models, &existing, &cancel, |seen| {
        emit_progress(app, lib_id, seen, file_total, false, false, "scanning", 0);
        let _ = app.emit("dataset-changed", ());
    });
    // Do not prune against a partial list, even if cancellation arrived just
    // after the final batch. Completed batches remain available and searchable.
    if phase.cancelled || cancel.load(Ordering::SeqCst) {
        rebuild_written_fts(&db.0, phase.written);
        finish_cancelled_scan(app, &db.0, lib_id, phase.written);
        return;
    }
    let seen = phase.seen;
    let changed = phase.changed;

    // Reconcile deletions: any DB model for this library not seen on disk is gone.
    let removed = match reconcile_scan(&db.0, lib_id, &seen, &cancel) {
        Ok(Some(n)) => n,
        Ok(None) => {
            rebuild_written_fts(&db.0, phase.written);
            finish_cancelled_scan(app, &db.0, lib_id, phase.written);
            return;
        }
        Err(e) => {
            eprintln!("[scan] {lib_id}: couldn't remove vanished models: {e}");
            0
        }
    };

    // Rebuild the Quick Find FTS index from the freshly-updated base tables.
    if let Ok(conn) = db.0.lock() {
        let _ = rebuild_fts_atomic(&conn);
    }

    let total = seen.len() as u32;
    let watch_on = db.0.lock().ok()
        .and_then(|c| c.query_row("SELECT watch FROM libraries WHERE id=?1", params![lib_id], |r| r.get::<_, i64>(0)).ok())
        .unwrap_or(0) != 0;
    if !finish_scan_index(&db.0, lib_id, watch_on, &cancel) {
        finish_cancelled_scan(app, &db.0, lib_id, phase.written);
        return;
    }
    eprintln!("[scan] {lib_id}: {total} models ({changed} new/changed, {removed} removed)");
    let _ = app.emit("dataset-changed", ());

    // Build the LOCAL downscaled-image cache last — the library is already
    // browsable, and folder-image thumbnails now fill in without the grid ever
    // streaming full-resolution originals off a (slow) network share. The progress
    // indicator stays up (phase "previews") until this finishes.
    let thumbs_on = db.0.lock().ok()
        .and_then(|c| c.query_row("SELECT thumbs FROM libraries WHERE id=?1", params![lib_id], |r| r.get::<_, i64>(0)).ok())
        .unwrap_or(1) != 0;
    if cancel.load(Ordering::SeqCst) {
        finish_cancelled_scan(app, &db.0, lib_id, changed);
        return;
    }
    if thumbs_on {
        emit_progress(app, lib_id, total, 0, false, false, "previews", 0);
        build_library_thumbs(app, lib_id, root, &cancel);
    }
    if cancel.load(Ordering::SeqCst) {
        finish_cancelled_scan(app, &db.0, lib_id, changed);
        return;
    }
    // Final tick → clears the indicator + fires the completion toast.
    let counts = db.0.lock().ok().and_then(|conn| library_totals(&conn, lib_id).ok()).unwrap_or((total, file_total));
    emit_progress(app, lib_id, counts.0, counts.1, true, false, "done", changed);
}

fn pending_key(lib_id: &str) -> String { format!("thumbs_pending:{lib_id}") }

fn set_thumbs_pending(conn: &Connection, lib_id: &str) -> rusqlite::Result<()> {
    conn.execute("INSERT INTO settings (key,value) VALUES (?1,'1') ON CONFLICT(key) DO UPDATE SET value='1'", params![pending_key(lib_id)])?;
    Ok(())
}

// A changed path is protected; a same-path rebuild can still be cleared.
// Clearing it sets the pending marker so it can be rebuilt again.
fn clear_checked_thumbs(db: &Mutex<Connection>, lib_id: &str, lost: &[(String, String)]) -> u32 {
    if lost.is_empty() { return 0; }
    let result = (|| -> rusqlite::Result<u32> {
        let mut conn = db.lock().map_err(|_| rusqlite::Error::InvalidQuery)?;
        let tx = conn.transaction()?;
        let mut cleared = 0;
        for (id, path) in lost {
            cleared += tx.execute("UPDATE models SET thumb=NULL WHERE id=?1 AND library_id=?2 AND thumb=?3", params![id, lib_id, path])? as u32;
        }
        if cleared > 0 { set_thumbs_pending(&tx, lib_id)?; }
        tx.commit()?;
        Ok(cleared)
    })();
    result.unwrap_or_else(|e| { eprintln!("[thumbs] {lib_id}: cannot clear lost previews: {e}"); 0 })
}

fn clear_lost_thumbs(db: &Mutex<Connection>, lib_id: &str) -> u32 {
    let rows: Vec<(String, String)> = match db.lock() {
        Ok(conn) => conn.prepare("SELECT id, thumb FROM models WHERE library_id=?1 AND thumb IS NOT NULL AND thumb<>''")
            .and_then(|mut st| st.query_map(params![lib_id], |r| Ok((r.get(0)?, r.get(1)?)))?.collect())
            .unwrap_or_default(),
        Err(_) => return 0,
    };
    let lost: Vec<_> = rows.into_iter().filter(|(_, path)| matches!(Path::new(path).try_exists(), Ok(false))).collect();
    clear_checked_thumbs(db, lib_id, &lost)
}

fn thumb_root_reachable(root: &Path) -> bool {
    std::fs::read_dir(root).ok().and_then(|mut entries| entries.next()).is_some_and(|entry| entry.is_ok())
}

fn should_repair_thumbs(pending: bool, cancelled: bool, reachable: impl FnOnce() -> bool) -> bool {
    pending && !cancelled && reachable()
}

fn finish_thumbs_pending(db: &Mutex<Connection>, lib_id: &str, cancelled: bool, reachable: bool, saved: bool) {
    if !cancelled && reachable && saved {
        if let Ok(conn) = db.lock() {
            let _ = conn.execute("DELETE FROM settings WHERE key=?1", params![pending_key(lib_id)]);
        }
    }
}

fn build_library_thumbs(app: &tauri::AppHandle, lib_id: &str, root: &Path, cancel: &Arc<AtomicBool>) {
    let db = app.state::<Db>();
    if let Ok(conn) = db.0.lock() { let _ = set_thumbs_pending(&conn, lib_id); }
    if clear_lost_thumbs(&db.0, lib_id) > 0 { let _ = app.emit("dataset-changed", ()); }
    let saved = generate_image_thumbs(app, lib_id, cancel);
    let reachable = thumb_root_reachable(root);
    finish_thumbs_pending(&db.0, lib_id, cancel.load(Ordering::SeqCst), reachable, saved);
}

/// Repair lost cached previews in the background, without scanning the library.
pub fn repair_thumbnails_at_startup(app: &tauri::AppHandle) {
    let db = app.state::<Db>();
    let libraries: Vec<(String, String, u32, u32)> = match db.0.lock() {
        Ok(conn) => conn.prepare("SELECT l.id, l.path, (SELECT COUNT(*) FROM models m WHERE m.library_id=l.id), (SELECT COALESCE(SUM(m.file_count),0) FROM models m WHERE m.library_id=l.id) FROM libraries l WHERE l.thumbs=1")
            .and_then(|mut st| st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect())
            .unwrap_or_default(),
        Err(_) => return,
    };
    for (id, path, total, file_total) in libraries {
        let flags = app.state::<ScanFlags>();
        let Some(cancel) = flags.try_claim(&id) else { continue; };
        if clear_lost_thumbs(&db.0, &id) > 0 { let _ = app.emit("dataset-changed", ()); }
        let pending = db.0.lock().ok().and_then(|conn| conn.query_row(
            "SELECT 1 FROM settings WHERE key=?1", params![pending_key(&id)], |r| r.get::<_, i64>(0),
        ).optional().ok()).flatten().is_some();
        let root = Path::new(&path);
        if should_repair_thumbs(pending, cancel.load(Ordering::SeqCst), || thumb_root_reachable(root)) {
            emit_progress(app, &id, total, 0, false, false, "previews", 0);
            build_library_thumbs(app, &id, root, &cancel);
            let counts = db.0.lock().ok().and_then(|conn| library_totals(&conn, &id).ok()).unwrap_or((total, file_total));
            emit_progress(app, &id, counts.0, counts.1, true, cancel.load(Ordering::SeqCst), "done", 0);
            let _ = app.emit("dataset-changed", ());
        }
        flags.release(&id, &cancel);
    }
}

/// Downscale each model's folder image (its `preview`) into the local thumbnail
/// cache so browsing never streams full-resolution images off a network share.
/// Only touches new/changed models (those with a `preview` but no cached `thumb`);
/// reads each source once, resizes to ≤512px, writes JPEG, points `thumb` at it.
/// Runs in the scan's background thread — gentle, cancellable, and incremental.
fn generate_image_thumbs(app: &tauri::AppHandle, lib_id: &str, cancel: &Arc<AtomicBool>) -> bool {
    use tauri::Manager;
    let db = app.state::<Db>();
    let dir = match app.path().app_cache_dir() {
        Ok(d) => d.join("thumbs"),
        Err(_) => return false,
    };
    if std::fs::create_dir_all(&dir).is_err() {
        return false;
    }
    let mut saved = true;
    let todo: Vec<(String, String)> = match db.0.lock() {
        Ok(conn) => match conn
            .prepare(
                "SELECT id, preview FROM models
                 WHERE library_id=?1 AND preview IS NOT NULL AND (thumb IS NULL OR thumb='')",
            )
            .and_then(|mut st| {
                st.query_map(params![lib_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                    .collect()
            }) {
                Ok(rows) => rows,
                Err(_) => return false,
            },
        Err(_) => return false,
    };

    let mut done = 0u32;
    for (id, src) in todo {
        if cancel.load(Ordering::SeqCst) {
            return false;
        }
        let out = dir.join(format!("{id}.jpg"));
        if let Ok(img) = image::open(Path::new(&src)) {
            if write_scaled(img, &out, 512).is_err() { saved = false; continue; }
            match db.0.lock() {
                Ok(conn) => if conn.execute(
                    "UPDATE models SET thumb=?2 WHERE id=?1",
                    params![id, out.to_string_lossy().to_string()],
                ).is_err() { saved = false; },
                Err(_) => saved = false,
            }
            done += 1;
            // Let the grid swap placeholders for real previews as they land, and
            // keep the indexing indicator's "Building previews… N" count moving.
            if done % 24 == 0 {
                let _ = app.emit("dataset-changed", ());
                emit_progress(app, lib_id, 0, done, false, false, "previews", 0);
            }
        }
    }
    if done > 0 {
        let _ = app.emit("dataset-changed", ());
    }

    // Embedded-thumbnail pass: models still without a cached preview → pull an
    // embedded thumbnail from a .3mf (reliable) or .blend (best-effort) so 3mf/
    // blend-only models get a real preview without rendering any mesh.
    let rows: Vec<(String, String, String)> = match db.0.lock() {
        Ok(conn) => match conn
            .prepare(
                "SELECT m.id, f.path, f.type FROM models m
                 JOIN files f ON f.model_id = m.id
                 WHERE m.library_id=?1 AND (m.thumb IS NULL OR m.thumb='')
                   AND f.type IN ('3mf','blend')",
            )
            .and_then(|mut st| {
                st.query_map(params![lib_id], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
                })?.collect()
            }) {
                Ok(rows) => rows,
                Err(_) => return false,
            },
        Err(_) => return false,
    };
    // One candidate per model, preferring a .3mf over a .blend.
    let mut by_model: BTreeMap<String, (Option<String>, Option<String>)> = BTreeMap::new();
    for (id, path, ty) in rows {
        let e = by_model.entry(id).or_insert((None, None));
        if ty == "3mf" {
            if e.0.is_none() { e.0 = Some(path); }
        } else if e.1.is_none() {
            e.1 = Some(path);
        }
    }
    let mut emb = 0u32;
    for (id, (mf3, blend)) in by_model {
        if cancel.load(Ordering::SeqCst) {
            break;
        }
        let png = mf3.as_deref().and_then(|p| extract_3mf_thumbnail(Path::new(p)))
            .or_else(|| blend.as_deref().and_then(|p| extract_blend_thumbnail(Path::new(p))));
        if let Some(bytes) = png {
            let out = dir.join(format!("{id}.jpg"));
            if let Ok(img) = image::load_from_memory(&bytes) {
                if write_scaled(img, &out, 512).is_err() { saved = false; continue; }
                match db.0.lock() {
                    Ok(conn) => if conn.execute("UPDATE models SET thumb=?2 WHERE id=?1", params![id, out.to_string_lossy().to_string()]).is_err() { saved = false; },
                    Err(_) => saved = false,
                }
                emb += 1;
                if emb % 24 == 0 {
                    let _ = app.emit("dataset-changed", ());
                    emit_progress(app, lib_id, 0, done + emb, false, false, "previews", 0);
                }
            }
        }
    }
    if emb > 0 {
        let _ = app.emit("dataset-changed", ());
    }

    // STL-render pass: models still without a cached preview but with a workable
    // STL part → rasterize it directly in Rust at index time (streaming, memory-
    // bounded — see thumbgen). This replaces the webview fallback for STL, which
    // had to fetch() the whole mesh over the network share to render one; OBJ
    // still falls back to the webview.
    let stl_candidates = match db.0.lock() {
        Ok(conn) => match stl_thumb_candidates(&conn, lib_id) { Ok(rows) => rows, Err(_) => return false },
        Err(_) => return false,
    };
    let mut stl = 0u32;
    for (id, path) in stl_candidates {
        if cancel.load(Ordering::SeqCst) {
            break;
        }
        // Render with NO db lock held — parsing/rasterizing a large mesh is the
        // slow step here, and the db mutex is global (held across it would
        // freeze the whole app for the rest of the library).
        if let Some((img, dims)) = thumbgen::render_stl_thumb(Path::new(&path), 512, cancel) {
            // Rendering a large mesh can take a while with no lock held (by
            // design — see above); a newer scan may have superseded this one
            // and already written a thumb for this model in the meantime.
            // Recheck cancellation before writing anything, and make the
            // UPDATE itself conditional on the row still lacking a thumb so a
            // slow, now-stale render can't clobber a newer one either way.
            if cancel.load(Ordering::SeqCst) {
                break;
            }
            let out = dir.join(format!("{id}.jpg"));
            if img.save(&out).is_ok() {
                match db.0.lock() {
                    Ok(conn) => if conn.execute(
                        "UPDATE models SET thumb=?2, dim_w=?3, dim_d=?4, dim_h=?5
                         WHERE id=?1 AND (thumb IS NULL OR thumb='')",
                        params![id, out.to_string_lossy().to_string(), dims.w, dims.d, dims.h],
                    ).is_err() { saved = false; },
                    Err(_) => saved = false,
                }
                stl += 1;
                if stl % 24 == 0 {
                    let _ = app.emit("dataset-changed", ());
                    emit_progress(app, lib_id, 0, done + emb + stl, false, false, "previews", 0);
                }
            } else {
                saved = false;
            }
        }
    }
    if stl > 0 {
        let _ = app.emit("dataset-changed", ());
    }
    eprintln!("[scan] {lib_id}: cached {done} folder-image + {emb} embedded + {stl} STL-rendered thumbnails");
    saved
}

/// One STL candidate per model still missing a cached preview: the smallest
/// `is_part` STL file belonging to it. Deliberately matches `workablePart` in
/// `src/three/thumbs.ts` (which also picks the smallest STL/OBJ part) so the
/// Rust pass and the webview fallback never pick different meshes for the same
/// model.
fn stl_thumb_candidates(conn: &Connection, lib_id: &str) -> rusqlite::Result<Vec<(String, String)>> {
    let rows: Vec<(String, String, i64)> = conn
        .prepare(
            "SELECT m.id, f.path, f.size FROM models m
             JOIN files f ON f.model_id = m.id
             WHERE m.library_id=?1 AND (m.thumb IS NULL OR m.thumb='')
               AND f.type='stl' AND f.is_part=1",
        )
        .and_then(|mut st| {
            st.query_map(params![lib_id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?))
            })?.collect()
        })?;
    let mut by_model: BTreeMap<String, (String, i64)> = BTreeMap::new();
    for (id, path, size) in rows {
        match by_model.get_mut(&id) {
            Some(e) if size < e.1 => *e = (path, size),
            Some(_) => {}
            None => {
                by_model.insert(id, (path, size));
            }
        }
    }
    Ok(by_model.into_iter().map(|(id, (path, _size))| (id, path)).collect())
}

fn write_scaled(img: image::DynamicImage, out: &Path, max: u32) -> Result<(), String> {
    let scaled = if img.width().max(img.height()) > max {
        img.thumbnail(max, max) // fast box-filter shrink — fine for previews
    } else {
        img
    };
    scaled.to_rgb8().save(out).map_err(|e| e.to_string()) // .jpg ext → JPEG
}

/// Pull the embedded preview PNG out of a `.3mf` (a zip). Slicer projects store a
/// plate render under `Metadata/`; prefer a descriptive name, else the largest PNG.
fn extract_3mf_thumbnail(path: &Path) -> Option<Vec<u8>> {
    use std::io::Read;
    let file = std::fs::File::open(path).ok()?;
    let mut zip = zip::ZipArchive::new(std::io::BufReader::new(file)).ok()?;
    let names: Vec<String> = (0..zip.len())
        .filter_map(|i| zip.by_index(i).ok().map(|f| f.name().to_string()))
        .filter(|n| n.to_lowercase().ends_with(".png"))
        .collect();
    if names.is_empty() {
        return None;
    }
    let lower = |n: &str| n.to_lowercase();
    let name = names.iter().find(|n| lower(n).ends_with("metadata/thumbnail.png"))
        .or_else(|| names.iter().find(|n| lower(n).contains("thumbnail")))
        .or_else(|| names.iter().find(|n| lower(n).contains("plate") && !lower(n).contains("small")))
        .or_else(|| names.iter().find(|n| lower(n).contains("plate")))
        .or_else(|| names.iter().find(|n| lower(n).contains("metadata/")))
        .or_else(|| names.first())?
        .clone();
    let mut entry = zip.by_name(&name).ok()?;
    let mut buf = Vec::new();
    entry.read_to_end(&mut buf).ok()?;
    if buf.is_empty() { None } else { Some(buf) }
}

/// Best-effort: pull the embedded thumbnail from an UNCOMPRESSED `.blend`. Blender
/// stores it in a `TEST` file-block (width, height, then RGBA). Compressed blends
/// (gzip/zstd) are skipped. Returns PNG bytes.
fn extract_blend_thumbnail(path: &Path) -> Option<Vec<u8>> {
    use std::io::Read;
    // The thumbnail block sits near the start; decode a bounded prefix so a giant
    // .blend (hundreds of MB) doesn't get slurped into memory. Handles uncompressed
    // and Blender's compressed saves (zstd in 4.x, gzip in older).
    const CAP: u64 = 48 * 1024 * 1024;
    let mut magic = [0u8; 4];
    std::fs::File::open(path).ok()?.read_exact(&mut magic).ok()?;
    let file = std::fs::File::open(path).ok()?;
    let mut data = Vec::new();
    if &magic == b"BLEN" {
        file.take(CAP).read_to_end(&mut data).ok()?;
    } else if magic == [0x28, 0xB5, 0x2F, 0xFD] {
        let mut dec = zstd::stream::read::Decoder::new(file).ok()?;
        let _ = dec.take(CAP).read_to_end(&mut data); // may stop mid-stream at CAP — fine
    } else if magic[0] == 0x1F && magic[1] == 0x8B {
        let mut dec = flate2::read::GzDecoder::new(file);
        let _ = dec.take(CAP).read_to_end(&mut data);
    } else {
        return None;
    }
    if data.len() < 12 || &data[0..7] != b"BLENDER" {
        return None;
    }
    let ptr = if data[7] == b'-' { 8 } else { 4 };
    let big = data[8] == b'V';
    let u32_at = |b: &[u8]| if big {
        u32::from_be_bytes([b[0], b[1], b[2], b[3]])
    } else {
        u32::from_le_bytes([b[0], b[1], b[2], b[3]])
    };
    let header_len = 4 + 4 + ptr + 4 + 4; // code + size + old_ptr + sdna + count
    let mut pos = 12;
    while pos + header_len <= data.len() {
        let code = &data[pos..pos + 4];
        let size = u32_at(&data[pos + 4..pos + 8]) as usize;
        let body = pos + header_len;
        if code == b"ENDB" {
            break;
        }
        if code == b"TEST" && body + 8 <= data.len() {
            let w = u32_at(&data[body..body + 4]);
            let h = u32_at(&data[body + 4..body + 8]);
            let px = (w as usize).checked_mul(h as usize)?.checked_mul(4)?;
            if w > 0 && h > 0 && w <= 2048 && h <= 2048 && body + 8 + px <= data.len() {
                let raw = data[body + 8..body + 8 + px].to_vec();
                let mut img = image::RgbaImage::from_raw(w, h, raw)?;
                image::imageops::flip_vertical_in_place(&mut img); // blend stores bottom-up
                let mut out = std::io::Cursor::new(Vec::new());
                image::DynamicImage::ImageRgba8(img).write_to(&mut out, image::ImageFormat::Png).ok()?;
                return Some(out.into_inner());
            }
            return None;
        }
        pos = body + size;
    }
    None
}

/// Clone helper so chunks can own their files for compute_record.
impl Clone for ScannedFile {
    fn clone(&self) -> Self {
        ScannedFile { name: self.name.clone(), ext: self.ext.clone(), size: self.size, path: self.path.clone() }
    }
}

fn file_name(p: &Path) -> String {
    p.file_name().and_then(|n| n.to_str()).unwrap_or("library").to_string()
}

// A tiny key/value table for pretty display names of creator/collection slugs.
fn remember_name(conn: &Connection, kind: &str, id: &str, name: &str) -> rusqlite::Result<()> {
    conn.execute(
        "CREATE TABLE IF NOT EXISTS names (kind TEXT, id TEXT, name TEXT, PRIMARY KEY(kind,id))",
        [],
    )?;
    conn.execute(
        "INSERT OR REPLACE INTO names (kind,id,name) VALUES (?1,?2,?3)",
        params![kind, id, name],
    )?;
    Ok(())
}

// `search_index::load_entries` applies this same precedence; change both together.
fn lookup_name(conn: &Connection, kind: &str, id: &str) -> String {
    // A user rename wins over the auto-derived name (and over a rescan rewriting it).
    if let Ok(n) = conn.query_row(
        "SELECT name FROM name_overrides WHERE kind=?1 AND id=?2",
        params![kind, id],
        |r| r.get::<_, String>(0),
    ) {
        if !n.trim().is_empty() {
            return n;
        }
    }
    conn.query_row(
        "SELECT name FROM names WHERE kind=?1 AND id=?2",
        params![kind, id],
        |r| r.get::<_, String>(0),
    )
    .unwrap_or_else(|_| prettify(id))
}

/// Persist a user's display-name edit for a creator/collection slug.
fn set_name_override(conn: &Connection, kind: &str, id: &str, name: &str) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO name_overrides (kind,id,name) VALUES (?1,?2,?3)",
        params![kind, id, name],
    )?;
    Ok(())
}

// ── dataset assembly ─────────────────────────────────────────────────────────
/// Build the **slim** grid dataset: every model with only card-facing fields. The
/// heavy `files`/`parts`/`extras`/`folder`/`desc` are left empty and hydrated on
/// demand by `get_model`. Per-model file/tag scans are replaced by two batched
/// GROUP BY queries, so this is O(queries)=~3 instead of the old 2×N (a big win on
/// multi-thousand-model libraries — and a much smaller IPC payload to the webview).
fn build_dataset(conn: &Connection) -> rusqlite::Result<Dataset> {
    let mut models: Vec<Model> = Vec::new();

    // Batched per-model file facts: distinct types (for client-side faceting) and
    // the printable-part count (for the card badge) — one query for the whole table.
    let mut agg: HashMap<String, (Vec<String>, u32)> = HashMap::new();
    {
        let mut astmt = conn.prepare(
            "SELECT model_id, group_concat(DISTINCT type),
                    SUM(CASE WHEN is_part THEN 1 ELSE 0 END)
             FROM files GROUP BY model_id",
        )?;
        let arows = astmt.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, i64>(2)?))
        })?;
        for row in arows.flatten() {
            let (mid, types, parts) = row;
            let tv: Vec<String> = types.map(|s| s.split(',').map(|x| x.to_string()).collect()).unwrap_or_default();
            agg.insert(mid, (tv, parts as u32));
        }
    }

    // Batched tags for all models in one query.
    let mut tagmap: HashMap<String, Vec<String>> = HashMap::new();
    {
        let mut tstmt = conn.prepare("SELECT model_id, tag FROM tags ORDER BY model_id, tag")?;
        let trows = tstmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        for row in trows.flatten() {
            tagmap.entry(row.0).or_default().push(row.1);
        }
    }

    // Batched user-set print statuses for all models in one query.
    let mut statusmap: HashMap<String, String> = HashMap::new();
    {
        let mut sstmt = conn.prepare("SELECT model_id, status FROM print_status")?;
        let srows = sstmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        for row in srows.flatten() {
            statusmap.insert(row.0, row.1);
        }
    }

    let mut stmt = conn.prepare(
        "SELECT id, name, creator, collection, geometry, color, license, source, source_url,
                supports, added, file_count, total_size, thumb,
                dim_w, dim_d, dim_h, preview, folder FROM models ORDER BY added DESC",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?,
            r.get::<_, String>(3)?, r.get::<_, String>(4)?, r.get::<_, String>(5)?,
            r.get::<_, String>(6)?, r.get::<_, String>(7)?, r.get::<_, String>(8)?,
            r.get::<_, i64>(9)? != 0, r.get::<_, String>(10)?,
            r.get::<_, i64>(11)? as u32, r.get::<_, i64>(12)? as u64,
            r.get::<_, Option<String>>(13)?,
            r.get::<_, i64>(14)? as u32, r.get::<_, i64>(15)? as u32, r.get::<_, i64>(16)? as u32,
            r.get::<_, Option<String>>(17)?, r.get::<_, String>(18)?,
        ))
    })?;

    for row in rows {
        let (id, name, creator, collection, geometry, color, license, source, source_url,
            supports, added, file_count, total_size, thumb, dim_w, dim_d, dim_h, preview, folder) = row?;

        let (file_types, parts_count) = agg.remove(&id).unwrap_or_default();
        let tags = tagmap.remove(&id).unwrap_or_default();
        let print_status = statusmap.remove(&id).unwrap_or_default();

        models.push(Model {
            id, name, creator, collection, geometry, color, tags,
            files: Vec::new(),       // slim — hydrated on demand via get_model
            license, source, source_url, supports, added, liked: false,
            desc: String::new(),     // slim
            // Folder path is kept (one small string) so search can match a model
            // by its descriptive folder name when the STL files + leaf folder are
            // generic (e.g. "Batman Helmet/part1.stl"). The heavy files/parts/extras
            // are still hydrated on demand.
            folder,
            parts: Vec::new(),       // slim
            extras: Vec::new(),      // slim
            print_time: None, filament: None, makes: None, volume: None,
            file_count, total_size,
            thumb,   // raw cache path; frontend resolves to an asset URL
            preview, // raw folder-image path; frontend resolves to an asset URL
            dim_w, dim_d, dim_h,
            file_types, parts_count, real: true, print_status,
        });
    }

    // creators
    let mut creators: Vec<Creator> = Vec::new();
    {
        let mut cmap: BTreeMap<String, u32> = BTreeMap::new();
        for m in &models {
            if !m.creator.is_empty() {
                *cmap.entry(m.creator.clone()).or_insert(0) += 1;
            }
        }
        for (cid, count) in cmap {
            let name = lookup_name(conn, "creator", &cid);
            creators.push(Creator {
                id: cid.clone(),
                name,
                handle: format!("@{}", cid),
                models: count,
                blurb: String::new(),
                tone: color_for(&cid),
            });
        }
    }

    // collections
    let mut collections: Vec<Collection> = Vec::new();
    {
        let mut comap: BTreeMap<String, (u32, String)> = BTreeMap::new();
        for m in &models {
            if !m.collection.is_empty() {
                let e = comap.entry(m.collection.clone()).or_insert((0, m.geometry.clone()));
                e.0 += 1;
            }
        }
        for (col_id, (count, cover)) in comap {
            let name = lookup_name(conn, "collection", &col_id);
            collections.push(Collection {
                id: col_id.clone(),
                name,
                blurb: String::new(),
                cover,
                tone: color_for(&col_id),
                count,
                members: None,
            });
        }
    }

    // user-defined collections (explicit membership; independent of folders)
    {
        let mut cstmt = conn.prepare("SELECT id, name FROM user_collections ORDER BY created, name")?;
        let ucs: Vec<(String, String)> = cstmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .filter_map(|x| x.ok())
            .collect();
        let mut mstmt = conn.prepare("SELECT model_id FROM collection_members WHERE collection_id=?1")?;
        for (cid, cname) in ucs {
            let members: Vec<String> = mstmt
                .query_map(params![cid], |r| r.get::<_, String>(0))?
                .filter_map(|x| x.ok())
                .collect();
            // Cover + count come from members that still exist in the index.
            let live: Vec<&Model> =
                members.iter().filter_map(|mid| models.iter().find(|m| &m.id == mid)).collect();
            let cover = live.first().map(|m| m.geometry.clone()).unwrap_or_else(|| "cube".to_string());
            collections.push(Collection {
                id: cid.clone(),
                name: cname,
                blurb: String::new(),
                cover,
                tone: color_for(&cid),
                count: live.len() as u32,
                members: Some(members),
            });
        }
    }

    // tags + licenses
    let mut all_tags: Vec<String> = models.iter().flat_map(|m| m.tags.clone()).collect();
    all_tags.sort();
    all_tags.dedup();
    let mut licenses: Vec<String> = models.iter().map(|m| m.license.clone()).collect();
    licenses.sort();
    licenses.dedup();

    let stats = Stats {
        models: models.len() as u32,
        files: models.iter().map(|m| m.file_count).sum(),
        creators: creators.len() as u32,
        collections: collections.len() as u32,
        filament: 0,
    };

    Ok(Dataset {
        creators,
        collections,
        models,
        all_tags,
        file_types: vec!["3mf".into(), "stl".into(), "step".into(), "obj".into(), "gcode".into()],
        licenses,
        stats,
    })
}

fn list_libs(conn: &Connection) -> rusqlite::Result<Vec<Library>> {
    let mut stmt = conn.prepare(
        "SELECT l.id, l.name, l.type, l.path, l.status, l.last,
            (SELECT COUNT(*) FROM models m WHERE m.library_id=l.id),
            (SELECT COALESCE(SUM(m.file_count),0) FROM models m WHERE m.library_id=l.id),
            -- Same marker do_scan checks to force its one-time rebuild: a missing
            -- or older scan_version means this library's rows are out of date.
            COALESCE((SELECT CAST(value AS INTEGER) FROM settings WHERE key='scan_version:'||l.id), 0) != ?1
         FROM libraries l ORDER BY l.name",
    )?;
    let rows = stmt.query_map(params![SCAN_VERSION], |r| {
        Ok(Library {
            id: r.get(0)?,
            name: r.get(1)?,
            source_type: r.get(2)?,
            path: r.get(3)?,
            status: r.get(4)?,
            last: r.get(5)?,
            models: r.get::<_, i64>(6)? as u32,
            files: r.get::<_, i64>(7)? as u32,
            stale: r.get(8)?,
        })
    })?;
    rows.collect()
}

// ── Tauri commands ───────────────────────────────────────────────────────────
#[tauri::command]
pub fn get_dataset(db: State<Db>) -> Result<Dataset, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    build_dataset(&conn).map_err(|e| e.to_string())
}

/// Hydrate one model with the heavy fields the grid omits (full files, parts,
/// extras, folder, desc) — fetched on demand when the detail view opens. Returns
/// None if the id is gone (e.g. removed by a rescan between grid load and click).
fn build_model_full(conn: &Connection, id: &str) -> rusqlite::Result<Option<Model>> {
    let mut mstmt = conn.prepare(
        "SELECT id, name, creator, collection, geometry, color, license, source, source_url,
                supports, added, descr, folder, file_count, total_size, thumb,
                dim_w, dim_d, dim_h, preview FROM models WHERE id=?1",
    )?;
    let mut rows = mstmt.query_map(params![id], |r| {
        Ok((
            r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?,
            r.get::<_, String>(3)?, r.get::<_, String>(4)?, r.get::<_, String>(5)?,
            r.get::<_, String>(6)?, r.get::<_, String>(7)?, r.get::<_, String>(8)?,
            r.get::<_, i64>(9)? != 0, r.get::<_, String>(10)?, r.get::<_, String>(11)?,
            r.get::<_, String>(12)?, r.get::<_, i64>(13)? as u32, r.get::<_, i64>(14)? as u64,
            r.get::<_, Option<String>>(15)?,
            r.get::<_, i64>(16)? as u32, r.get::<_, i64>(17)? as u32, r.get::<_, i64>(18)? as u32,
            r.get::<_, Option<String>>(19)?,
        ))
    })?;
    let row = match rows.next() {
        Some(r) => r?,
        None => return Ok(None),
    };
    let (id, name, creator, collection, geometry, color, license, source, source_url,
        supports, added, desc, folder, file_count, total_size, thumb, dim_w, dim_d, dim_h, preview) = row;

    // files → parts / extras (the per-model scan, run for a single model here).
    let mut fstmt = conn.prepare(
        "SELECT name, type, size, path, is_part, geometry, color FROM files WHERE model_id=?1",
    )?;
    let frows = fstmt.query_map(params![id], |r| {
        Ok((
            r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)? as u64,
            r.get::<_, String>(3)?, r.get::<_, i64>(4)? != 0,
            r.get::<_, String>(5)?, r.get::<_, String>(6)?,
        ))
    })?;
    let mut files: Vec<ModelFile> = Vec::new();
    let mut parts: Vec<Part> = Vec::new();
    let mut extras: Vec<ModelFile> = Vec::new();
    let mut file_types: Vec<String> = Vec::new();
    let mut pidx = 0;
    for fr in frows {
        let (fname, ftype, size, path, is_part, fgeo, fcol) = fr?;
        if !file_types.contains(&ftype) { file_types.push(ftype.clone()); }
        let mf = ModelFile { name: fname.clone(), ftype: ftype.clone(), size, path: Some(path) };
        files.push(mf.clone());
        if is_part {
            parts.push(Part { id: format!("{}-p{}", id, pidx), name: stem_of(&fname), geometry: fgeo, color: fcol, files: vec![mf] });
            pidx += 1;
        } else {
            extras.push(mf);
        }
    }
    let parts_count = parts.iter().filter(|p| !p.files.is_empty()).count() as u32;
    if parts.is_empty() {
        // safety: a model always has at least one part for the viewer
        parts.push(Part { id: format!("{}-p0", id), name: name.clone(), geometry: geometry.clone(), color: color.clone(), files: vec![] });
    }

    let tags: Vec<String> = conn
        .prepare("SELECT tag FROM tags WHERE model_id=?1 ORDER BY tag")?
        .query_map(params![id], |r| r.get::<_, String>(0))?
        .filter_map(|t| t.ok())
        .collect();

    let print_status = print_status_of(conn, &id);

    Ok(Some(Model {
        id, name, creator, collection, geometry, color, tags, files,
        license, source, source_url, supports, added, liked: false, desc, folder,
        parts, extras,
        print_time: None, filament: None, makes: None, volume: None,
        file_count, total_size, thumb, preview, dim_w, dim_d, dim_h,
        file_types, parts_count, real: true, print_status,
    }))
}

#[tauri::command]
pub fn get_model(db: State<Db>, id: String) -> Result<Option<Model>, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    build_model_full(&conn, &id).map_err(|e| e.to_string())
}

/// Rename a creator (persisted as an override that survives rescans). Returns the
/// rebuilt dataset; the creator id (its slug) is unchanged so navigation holds.
#[tauri::command]
pub fn rename_creator(db: State<Db>, id: String, name: String) -> Result<Dataset, String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err("Name can't be empty".into());
    }
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    set_name_override(&conn, "creator", &id, trimmed).map_err(|e| e.to_string())?;
    build_dataset(&conn).map_err(|e| e.to_string())
}

/// Create a user-defined collection. Returns (new id, rebuilt dataset).
#[tauri::command]
pub fn create_collection(db: State<Db>, name: String) -> Result<(String, Dataset), String> {
    let nm = name.trim();
    if nm.is_empty() {
        return Err("Name can't be empty".into());
    }
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    let n: i64 = conn
        .query_row("SELECT COUNT(*) FROM user_collections", [], |r| r.get(0))
        .unwrap_or(0);
    let id = format!("uc{:x}", fnv1a(&format!("{nm}|{n}")));
    conn.execute(
        "INSERT OR REPLACE INTO user_collections (id,name,created) VALUES (?1,?2,datetime('now'))",
        params![id, nm],
    )
    .map_err(|e| e.to_string())?;
    let ds = build_dataset(&conn).map_err(|e| e.to_string())?;
    Ok((id, ds))
}

/// Rename a user-defined collection (or a folder-derived one, via an override).
#[tauri::command]
pub fn rename_collection(db: State<Db>, id: String, name: String) -> Result<Dataset, String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err("Name can't be empty".into());
    }
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    // User collections store the name directly; folder ones use an override.
    let updated = conn
        .execute("UPDATE user_collections SET name=?2 WHERE id=?1", params![id, trimmed])
        .map_err(|e| e.to_string())?;
    if updated == 0 {
        set_name_override(&conn, "collection", &id, trimmed).map_err(|e| e.to_string())?;
    }
    build_dataset(&conn).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn add_to_collection(db: State<Db>, collection_id: String, model_id: String) -> Result<Dataset, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    conn.execute(
        "INSERT OR IGNORE INTO collection_members (collection_id,model_id) VALUES (?1,?2)",
        params![collection_id, model_id],
    )
    .map_err(|e| e.to_string())?;
    build_dataset(&conn).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn remove_from_collection(db: State<Db>, collection_id: String, model_id: String) -> Result<Dataset, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    conn.execute(
        "DELETE FROM collection_members WHERE collection_id=?1 AND model_id=?2",
        params![collection_id, model_id],
    )
    .map_err(|e| e.to_string())?;
    build_dataset(&conn).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn delete_collection(db: State<Db>, id: String) -> Result<Dataset, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    conn.execute("DELETE FROM collection_members WHERE collection_id=?1", params![id])
        .map_err(|e| e.to_string())?;
    conn.execute("DELETE FROM user_collections WHERE id=?1", params![id])
        .map_err(|e| e.to_string())?;
    build_dataset(&conn).map_err(|e| e.to_string())
}

/// The statuses a model can carry. "" clears it (no row).
const PRINT_STATUSES: [&str; 2] = ["queued", "printed"];

fn print_status_of(conn: &Connection, model_id: &str) -> String {
    conn.query_row("SELECT status FROM print_status WHERE model_id=?1", params![model_id], |r| r.get::<_, String>(0))
        .optional()
        .ok()
        .flatten()
        .unwrap_or_default()
}

/// Store (or, for "", clear) a model's print status. Kept in its own table so it
/// survives rescans, which delete and re-insert `models` rows. Rows are keyed by
/// model id and deliberately kept when the model disappears (a share that comes
/// back keeps its statuses); nothing prunes them yet.
fn write_print_status(conn: &Connection, model_id: &str, status: &str) -> Result<(), String> {
    if status.is_empty() {
        conn.execute("DELETE FROM print_status WHERE model_id=?1", params![model_id])
            .map_err(|e| e.to_string())?;
        return Ok(());
    }
    if !PRINT_STATUSES.contains(&status) {
        return Err(format!("Unknown print status '{status}'"));
    }
    conn.execute(
        "INSERT INTO print_status (model_id,status,updated) VALUES (?1,?2,datetime('now'))
         ON CONFLICT(model_id) DO UPDATE SET status=?2, updated=datetime('now')",
        params![model_id, status],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// Set a model's print status ("" | "queued" | "printed"). Returns the rebuilt dataset.
/// Synchronous, so Tauri runs it on the main thread, and it waits on the DB mutex
/// like the collection commands do (a scan's lock hold can delay it).
#[tauri::command]
pub fn set_print_status(db: State<Db>, model_id: String, status: String) -> Result<Dataset, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    write_print_status(&conn, &model_id, &status)?;
    build_dataset(&conn).map_err(|e| e.to_string())
}

// ── Project plates ───────────────────────────────────────────────────────────

/// Shown for every plates failure except a file that is gone; the detail goes to stderr.
const PLATES_READ_ERROR: &str = "Couldn't read this project's plates.";
const PLATES_MISSING_ERROR: &str = "That file is no longer on disk.";

// Why PLATES_READ: one project read at a time, process-wide. `write_scaled` truncates its
// output in place, so two jobs writing the same `<key>_<n>.jpg` could leave a torn file
// that a later cache hit would serve; and each job may hold up to one decompression
// budget in memory, so serialising them keeps that at one job's worth. Never held while
// the DB mutex is held, and the DB mutex is never taken while it is held.
static PLATES_READ: Mutex<()> = Mutex::new(());

type PlateReader<'a> = &'a dyn Fn(&Path) -> Result<plates::RawProject, plates::PlateError>;

/// Size and mtime (nanoseconds since the epoch, at whatever resolution the filesystem
/// reports) of a project file, the two inputs of its cache key and of the post-read
/// freshness check. A file that cannot be stat'ed is an error, never a `(0, 0)` key that
/// would collide. Filesystems with coarse mtimes (FAT 2 s, some network shares) can still
/// hide a same-size rewrite inside their granularity; that is the platform's limit.
fn plate_signature(path: &Path) -> Result<(u64, u128), plates::PlateError> {
    let meta = std::fs::metadata(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            plates::PlateError::Missing
        } else {
            plates::PlateError::Other
        }
    })?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .ok_or(plates::PlateError::Other)?;
    Ok((meta.len(), mtime))
}

/// Plates of a project file with their previews written to `cache_dir`, cached by
/// (path, size, mtime) so a repeat visit never reopens the project file, which matters
/// when the library is on a network share.
///
/// Only a clean success is cached: a read error writes nothing; a write error (cache
/// dir, preview or index) returns the result with that plate's `thumb: None` and writes
/// no index; a project that changed while it was read is returned with no previews and
/// writes nothing. Previews that are simply undecodable or over a limit are a stable
/// outcome and are cached as `thumb: None`. Previews and index go to a temp name and are
/// renamed into place, the
/// index last, so a reader never sees a half-written file. `printed` is always false
/// here; the caller overlays it from the DB.
fn cached_plates(path: &Path, cache_dir: &Path, reader: PlateReader) -> Result<PlatesResult, plates::PlateError> {
    let _read = PLATES_READ.lock().unwrap_or_else(|p| p.into_inner());
    let (size, mtime) = plate_signature(path)?;
    let key = plate_cache_key(&path.to_string_lossy(), size, mtime);
    let index = cache_dir.join(format!("{key}.json"));
    // A hit needs every preview it names; a deleted thumbnail makes it a miss.
    let hit = std::fs::read(&index)
        .ok()
        .and_then(|b| serde_json::from_slice::<PlatesResult>(&b).ok())
        .filter(|r| r.plates.iter().all(|p| p.thumb.as_ref().map_or(true, |t| Path::new(t).is_file())));
    if let Some(hit) = hit {
        return Ok(hit);
    }

    let raw = reader(path)?;
    // A project that changed while it was read is returned with no previews and writes
    // nothing (no JPEGs, no JSON): the key above names a stat that no longer holds, and
    // the next open rereads under the new one.
    let unchanged = plate_signature(path).ok() == Some((size, mtime));
    let dir_ready = unchanged && std::fs::create_dir_all(cache_dir).is_ok();
    let mut write_failed = !dir_ready;
    let mut rows = Vec::with_capacity(raw.plates.len());
    for rp in raw.plates {
        let mut thumb = None;
        if let Some(img) = rp
            .png
            .as_deref()
            .filter(|_| dir_ready)
            .and_then(|bytes| plates::decode_preview(bytes, &plates::PLATE_LIMITS))
        {
            let tmp = cache_dir.join(format!("{key}_{}.tmp.jpg", rp.index));
            let out = cache_dir.join(format!("{key}_{}.jpg", rp.index));
            let written = write_scaled(img, &tmp, plates::PLATE_LIMITS.thumb_px)
                .and_then(|_| std::fs::rename(&tmp, &out).map_err(|e| e.to_string()));
            match written {
                Ok(()) => thumb = Some(out.to_string_lossy().to_string()),
                Err(e) => {
                    eprintln!("[plates] preview {} not cached: {e}", rp.index);
                    let _ = std::fs::remove_file(&tmp);
                    write_failed = true;
                }
            }
        }
        rows.push(Plate { index: rp.index, name: rp.name, thumb, printed: false });
    }
    let result = PlatesResult {
        project: raw.project,
        plates: rows,
        truncated: raw.truncated,
        previews_skipped: raw.previews_skipped,
    };

    if !write_failed {
        let tmp = cache_dir.join(format!("{key}.tmp.json"));
        let written = serde_json::to_vec(&result)
            .map_err(|e| e.to_string())
            .and_then(|json| std::fs::write(&tmp, json).map_err(|e| e.to_string()))
            .and_then(|_| std::fs::rename(&tmp, &index).map_err(|e| e.to_string()));
        if let Err(e) = written {
            eprintln!("[plates] index not cached: {e}");
            let _ = std::fs::remove_file(&tmp);
        }
    }
    Ok(result)
}

fn printed_plates(conn: &Connection, path: &str) -> HashSet<u32> {
    conn.prepare("SELECT plate FROM plate_status WHERE file_path=?1")
        .and_then(|mut st| st.query_map(params![path], |r| r.get::<_, i64>(0)).map(|rows| rows.flatten().map(|n| n as u32).collect()))
        .unwrap_or_default()
}

fn write_plate_printed(conn: &Connection, path: &str, plate: u32, printed: bool) -> Result<(), String> {
    if printed {
        conn.execute(
            "INSERT OR IGNORE INTO plate_status (file_path,plate,printed_at) VALUES (?1,?2,datetime('now'))",
            params![path, plate],
        )
    } else {
        conn.execute("DELETE FROM plate_status WHERE file_path=?1 AND plate=?2", params![path, plate])
    }
    .map(|_| ())
    .map_err(|e| e.to_string())
}

/// The file must be one Trove indexed — plate commands never read or write state for
/// an arbitrary path from the webview.
pub(crate) fn require_indexed_file(conn: &Connection, path: &str) -> Result<(), String> {
    let known: bool = conn
        .query_row("SELECT 1 FROM files WHERE path=?1 LIMIT 1", params![path], |_| Ok(true))
        .optional()
        .map_err(|e| e.to_string())?
        .unwrap_or(false);
    if !known {
        return Err("That file isn't in the index.".into());
    }
    Ok(())
}

/// The blocking body of `get_plates`: index check, project read, printed overlay. The DB
/// mutex is held in two short scopes, never while the project file is open, and never
/// together with `PLATES_READ` (which `cached_plates` takes and releases inside).
fn load_plates(db: &Db, cache_dir: &Path, path: &str, reader: PlateReader) -> Result<PlatesResult, String> {
    {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        require_indexed_file(&conn, path)?;
    }
    let mut result = cached_plates(Path::new(path), cache_dir, reader).map_err(|e| match e {
        plates::PlateError::Missing => PLATES_MISSING_ERROR.to_string(),
        plates::PlateError::Other => PLATES_READ_ERROR.to_string(),
    })?;
    {
        // Ticks are snapshotted here, after the archive read: a tick written while the read
        // ran is included, one written after this point is not. The frontend overlays
        // writes newer than the request (U6 store), so a late result never undoes them.
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        let printed = printed_plates(&conn, path);
        for p in &mut result.plates {
            p.printed = printed.contains(&p.index);
        }
    }
    Ok(result)
}

/// The build plates of an indexed slicer project (.3mf), each with its preview and
/// whether the user ticked it off as printed. `project: false` for a file that isn't a
/// slicer project. Reads the project once, then serves from the cache.
// Why async + spawn_blocking: Tauri v2 runs a synchronous command on the main thread, and
// unzipping a large project there froze the window (the 2026-12-09 report). The command is
// async so it returns at once, and all the file work runs on the blocking pool.
#[tauri::command]
pub async fn get_plates(app: tauri::AppHandle, path: String) -> Result<PlatesResult, String> {
    let job = tauri::async_runtime::spawn_blocking(move || {
        let cache = app
            .path()
            .app_cache_dir()
            .map_err(|e| {
                eprintln!("get_plates: no cache dir: {e}");
                PLATES_READ_ERROR.to_string()
            })?
            .join("plates");
        let db = app.state::<Db>();
        load_plates(&db, &cache, &path, &plates::read_3mf_plates)
    });
    match job.await {
        Ok(result) => result,
        Err(e) => {
            eprintln!("get_plates join error: {e}");
            Err(PLATES_READ_ERROR.to_string())
        }
    }
}

/// What `set_plate_printed` accepts: a 1-based plate of an indexed `.3mf` file. It does
/// not open the archive to check that the plate exists (that would be archive I/O on the
/// DB-guarded path, and a project can be edited between the read and the tick), so an
/// in-range but absent plate number is stored harmlessly and never shown.
fn check_plate_write(conn: &Connection, path: &str, plate: u32) -> Result<(), String> {
    if plate == 0 {
        return Err("Plates are numbered from 1.".into());
    }
    require_indexed_file(conn, path)?;
    if !path.to_ascii_lowercase().ends_with(".3mf") {
        return Err("That file isn't a 3MF project.".into());
    }
    Ok(())
}

/// Tick a plate of a project file off as printed (or untick it).
#[tauri::command]
pub fn set_plate_printed(db: State<Db>, path: String, plate: u32, printed: bool) -> Result<(), String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    check_plate_write(&conn, &path, plate)?;
    write_plate_printed(&conn, &path, plate, printed)
}

#[tauri::command]
pub fn list_libraries(db: State<Db>) -> Result<Vec<Library>, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    list_libs(&conn).map_err(|e| e.to_string())
}

/// Spawn a background scan thread for a library. Returns immediately; progress
/// is reported via "scan-progress" events and completion via "dataset-changed".
fn spawn_scan(app: &tauri::AppHandle, lib_id: String, path: String, watch: bool, force: bool) {
    let cancel = app.state::<ScanFlags>().fresh(&lib_id);
    let app = app.clone();
    std::thread::spawn(move || {
        do_scan(&app, &lib_id, &PathBuf::from(&path), cancel.clone(), force);
        // Start watching only after a successful (non-cancelled) scan.
        if watch && !cancel.load(Ordering::SeqCst) {
            crate::watch::start(&app, &lib_id, &path);
        }
        app.state::<ScanFlags>().release(&lib_id, &cancel);
    });
}

#[tauri::command]
pub fn add_library(
    app: tauri::AppHandle,
    db: State<Db>,
    path: String,
    name: Option<String>,
    options: Option<ScanOptions>,
) -> Result<Vec<Library>, String> {
    let root = PathBuf::from(&path);
    if !root.is_dir() {
        return Err(format!("Not a folder: {path}"));
    }
    let mut opts = options.unwrap_or_default();
    // Network shares can't be reliably watched (phantom FSEvents loop), so never
    // enable watch for them — they refresh via manual Reindex.
    if is_network_path(&root) {
        // Say so: the user may have explicitly ticked "Watch for changes" in the
        // wizard, and silently ignoring it leaves "my NAS never updates" with no trace.
        eprintln!("[scan] {path}: network mount — auto-watch disabled, refresh with Reindex");
        opts.watch = false;
    }
    let lib_id = format!("l{:x}", fnv1a(&path));
    let lib_name = name.unwrap_or_else(|| prettify(&file_name(&root)));

    // Insert the library row in 'scanning' state and return RIGHT AWAY — the walk
    // happens on a background thread so the UI never blocks (the freeze fix).
    let libs = {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        conn.execute(
            "INSERT OR REPLACE INTO libraries (id,name,type,path,status,last,watch,organize,do_tags,thumbs)
             VALUES (?1,?2,'local',?3,'scanning','now',?4,?5,?6,?7)",
            params![lib_id, lib_name, path, opts.watch as i32, opts.organize as i32, opts.tags as i32, opts.thumbs as i32],
        )
        .map_err(|e| e.to_string())?;
        list_libs(&conn).map_err(|e| e.to_string())?
    };

    spawn_scan(&app, lib_id, path, opts.watch, false);
    Ok(libs)
}

#[tauri::command]
pub fn rescan_library(app: tauri::AppHandle, db: State<Db>, id: String, force: Option<bool>) -> Result<Vec<Library>, String> {
    let (path, watch): (String, i64) = {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        conn.execute("UPDATE libraries SET status='scanning' WHERE id=?1", params![id])
            .map_err(|e| e.to_string())?;
        conn.query_row("SELECT path, watch FROM libraries WHERE id=?1", params![id], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(|e| e.to_string())?
    };
    spawn_scan(&app, id, path, watch != 0, force.unwrap_or(false));
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    list_libs(&conn).map_err(|e| e.to_string())
}

/// Stop an in-flight scan for a library without removing it (the Stop button).
#[tauri::command]
pub fn cancel_scan(app: tauri::AppHandle, db: State<Db>, id: String) -> Result<(), String> {
    if !app.state::<ScanFlags>().cancel(&id, Some(Instant::now())) {
        if let Ok(conn) = db.0.lock() {
            let _ = conn.execute("UPDATE libraries SET status='idle', last='just now' WHERE id=?1", params![id]);
        }
    }
    Ok(())
}

#[tauri::command]
pub fn eject_library(app: tauri::AppHandle, db: State<Db>, id: String) -> Result<Vec<Library>, String> {
    // Cancel any in-flight scan and stop watching before removing.
    let flags = app.state::<ScanFlags>();
    flags.cancel(&id, None);
    flags.1.lock().unwrap().remove(&id);
    crate::watch::stop(&app, &id);
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    conn.execute("DELETE FROM libraries WHERE id=?1", params![id]).map_err(|e| e.to_string())?;
    list_libs(&conn).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn set_watch(app: tauri::AppHandle, db: State<Db>, id: String, on: bool) -> Result<Vec<Library>, String> {
    let path: String = {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        let status = if on { "watching" } else { "idle" };
        conn.execute(
            "UPDATE libraries SET watch=?2, status=?3 WHERE id=?1",
            params![id, on as i32, status],
        )
        .map_err(|e| e.to_string())?;
        conn.query_row("SELECT path FROM libraries WHERE id=?1", params![id], |r| r.get(0))
            .map_err(|e| e.to_string())?
    };
    if on {
        crate::watch::start(&app, &id, &path);
    } else {
        crate::watch::stop(&app, &id);
    }
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    list_libs(&conn).map_err(|e| e.to_string())
}

/// Dev helper: mount + scan a folder at boot (driven by TROVE_DEV_MOUNT) so the
/// full pipeline can be exercised without GUI interaction. No-op if already mounted.
pub fn dev_mount(app: &tauri::AppHandle, path: &str) {
    let root = PathBuf::from(path);
    if !root.is_dir() {
        eprintln!("[dev_mount] not a folder: {path}");
        return;
    }
    let lib_id = format!("l{:x}", fnv1a(&path.to_string()));
    let lib_name = prettify(&file_name(&root));
    let db = app.state::<Db>();
    if let Ok(conn) = db.0.lock() {
        // INSERT OR IGNORE (not REPLACE) so re-running keeps existing models +
        // fingerprints — exercises the real incremental rescan path across launches.
        let _ = conn.execute(
            "INSERT OR IGNORE INTO libraries (id,name,type,path,status,last,watch,organize,do_tags,thumbs)
             VALUES (?1,?2,'local',?3,'scanning','now',1,1,1,1)",
            params![lib_id, lib_name, path],
        );
    }
    // Use the real async path so the dev mount mirrors production (non-blocking).
    spawn_scan(app, lib_id, path.to_string(), true, false);
    eprintln!("[dev_mount] background scan started for {path}");
}

#[tauri::command]
pub fn save_thumb(
    app: tauri::AppHandle,
    db: State<Db>,
    model_id: String,
    data_url: String,
    dim_w: Option<u32>,
    dim_d: Option<u32>,
    dim_h: Option<u32>,
) -> Result<String, String> {
    use base64::Engine;
    use tauri::Manager;

    let b64 = data_url.split(',').nth(1).unwrap_or(&data_url);
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(b64.trim())
        .map_err(|e| e.to_string())?;

    let dir = app.path().app_cache_dir().map_err(|e| e.to_string())?.join("thumbs");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let path = dir.join(format!("{model_id}.png"));
    std::fs::write(&path, &bytes).map_err(|e| e.to_string())?;
    let path_str = path.to_string_lossy().to_string();

    let conn = db.0.lock().map_err(|e| e.to_string())?;
    // Persist the thumbnail path and, when supplied, the real mesh dimensions
    // (computed once during render) so cards/detail show W/D/H without reloading.
    conn.execute(
        "UPDATE models SET thumb=?2, dim_w=?3, dim_d=?4, dim_h=?5 WHERE id=?1",
        params![
            model_id, path_str,
            dim_w.unwrap_or(0), dim_d.unwrap_or(0), dim_h.unwrap_or(0)
        ],
    )
    .map_err(|e| e.to_string())?;
    Ok(path_str)
}

/// Rebuild the Quick Find FTS index from the base tables (run after a scan).
fn rebuild_fts(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM search_fts", [])?;
    // One row per file (file-name search) — ALL files, not just "printable"
    // parts. `is_part=0` is the "Project & source files" bucket (.blend, slicer
    // projects, archives); without this a user couldn't find a .blend by name.
    // `kind` stays 'file' either way so quick_search/quick_file_by_id (which
    // don't filter on is_part) keep working unchanged.
    conn.execute(
        "INSERT INTO search_fts (kind, ref_id, text)
         SELECT 'file', f.id, f.name FROM files f",
        [],
    )?;
    // One row per model: name + folder path (RELATIVE to its library root) +
    // tags. Indexing the absolute path pollutes every model with the library
    // root's own words — e.g. a library mounted at ~/Dropbox/3D Prints/ would
    // make "dropbox" and "prints" match every single model. `models.folder`
    // itself stays absolute (used for reveal-in-folder); only the indexed text
    // is stripped down to the part under the library root. The relative path
    // still lets Quick Find match a model by a descriptive ancestor folder
    // (e.g. "Batman Helmet") even when the model's own name + files are
    // generic. Path separators and _/- become spaces so "batman helmet"
    // matches a "Batman_Helmet" folder too. The CASE guard is defensive: if a
    // model's folder ever doesn't literally start with its library's stored
    // path (it always should — both are derived from the same scan-time root
    // string — but a stale row after e.g. a library path edit shouldn't be
    // impossible), fall back to the full folder rather than a garbled offset.
    conn.execute(
        "INSERT INTO search_fts (kind, ref_id, text)
         SELECT 'folder', m.id,
                m.name || ' ' ||
                REPLACE(REPLACE(REPLACE(
                    CASE WHEN SUBSTR(m.folder, 1, LENGTH(l.path)) = l.path
                         THEN SUBSTR(m.folder, LENGTH(l.path) + 1)
                         ELSE m.folder END,
                '/', ' '), '_', ' '), '-', ' ') || ' ' ||
                COALESCE((SELECT group_concat(t.tag,' ') FROM tags t WHERE t.model_id=m.id),'')
         FROM models m JOIN libraries l ON l.id = m.library_id",
        [],
    )?;
    Ok(())
}

/// Rebuild the FTS index once on startup when its indexed *content* has changed
/// (tracked by `fts_version`), so existing installs pick up new matching — e.g.
/// folder-path search — without the user having to manually reindex. Bump
/// FTS_VERSION whenever `rebuild_fts`'s indexed text changes.
pub fn migrate_fts_if_stale(conn: &Connection) {
    const FTS_VERSION: i64 = 2;
    let stored: i64 = conn
        .query_row("SELECT value FROM settings WHERE key='fts_version'", [], |r| r.get::<_, String>(0))
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    if stored == FTS_VERSION {
        return;
    }
    if rebuild_fts(conn).is_ok() {
        let _ = conn.execute(
            "INSERT INTO settings (key,value) VALUES ('fts_version',?1) ON CONFLICT(key) DO UPDATE SET value=?1",
            params![FTS_VERSION.to_string()],
        );
    }
}

/// Build an FTS5 MATCH expression from a user query, safe for the
/// trigram-tokenized `search_fts` table.
///
/// Splits the query on whitespace and requires every word (AND), each
/// individually quoted as its own FTS5 phrase. Quoting a word neutralizes any
/// `"`/`:`/`AND`/`NOT`/etc it contains (doubled `"` is the FTS5 escape for a
/// literal quote), so stray punctuation in one term can't break the query or
/// inject FTS syntax that leaks into how a sibling term is matched. ANDing
/// separately-quoted words (instead of quoting the whole query as one
/// phrase) also makes word order irrelevant, matching the Library search's
/// any-order behavior (src/data/dataset.ts applyFilters) — quoting the whole
/// query as one phrase demands that exact contiguous substring, so "helmet
/// batman" would miss a model that only contains "Batman Helmet".
///
/// Trigram can't represent a word under 3 chars at all: a quoted phrase
/// shorter than 3 chars tokenizes to zero trigrams, and an empty-token
/// phrase matches nothing — ever, not "matches everything" — so naively
/// ANDing a short word in would silently zero out every result (e.g. "V2
/// boat" → no hits). Words under 3 chars are therefore dropped from the AND
/// list; they can't narrow the trigram match anyway. If EVERY word is under
/// 3 chars, there's no usable per-word phrase, so fall back to quoting the
/// whole trimmed query as a single literal (contiguous, order-sensitive)
/// substring — that's still able to match, and matches the caller's
/// existing `use_fts` threshold (`quick_search` only reaches FTS once the
/// full query is >=3 chars, so this fallback phrase is always long enough
/// to tokenize).
fn fts_query(q: &str) -> String {
    let quote = |s: &str| format!("\"{}\"", s.replace('"', "\"\""));
    let long_words: Vec<String> = q.split_whitespace().filter(|w| w.chars().count() >= 3).map(quote).collect();
    if long_words.is_empty() {
        quote(q.trim())
    } else {
        long_words.join(" AND ")
    }
}

// Why async + spawn_blocking: Tauri v2 runs a synchronous command on the main thread, and a
// search can wait for the snapshot to be rebuilt. Neither search command takes `Db`: both
// read through `SearchIndex`, so they don't queue behind a scan's writes either.
#[tauri::command]
pub async fn quick_search(app: tauri::AppHandle, query: String) -> Result<QuickResults, String> {
    tauri::async_runtime::spawn_blocking(move || quick_search_in(&app.state::<SearchIndex>(), &query))
        .await
        .map_err(|e| e.to_string())?
}

/// Quick Find's two lists. Folders are the top of the model ranking; files are literal
/// matches only, so a typo never opens a guessed file. All rows are read in one read
/// transaction.
fn quick_search_in(index: &SearchIndex, query: &str) -> Result<QuickResults, String> {
    let q = query.trim().to_lowercase();
    // Trigram FTS needs ≥3 chars. Below that it's LIKE, or with nothing typed a few recent
    // files and folders (the launcher's resting state); neither builds a snapshot.
    if q.chars().count() < 3 {
        let like = (!q.is_empty()).then(|| format!("%{q}%"));
        return index.read(false, |_, conn| {
            let mut files: Vec<QuickFile> = Vec::new();
            let mut folders: Vec<QuickFolder> = Vec::new();
            collect_quick_files(conn, like.as_deref(), &mut files)?;
            collect_quick_folders(conn, like.as_deref(), &mut folders)?;
            Ok(QuickResults { files, folders })
        });
    }
    index.read(true, |snap, conn| {
        // Ten ids for five places: a model can vanish between ranking and reading.
        let hits = snap.map(|s| s.rank(&q, 10)).unwrap_or_default();
        let ids: Vec<&str> = hits.iter().map(|hit| hit.id).collect();
        // A broken file index must not cost the folders.
        let file_ids = quick_file_ids(conn, &q).unwrap_or_else(|e| {
            eprintln!("[quickfind] file search failed: {e}");
            Vec::new()
        });
        let mut files: Vec<QuickFile> = Vec::new();
        for id in file_ids {
            if let Some(f) = quick_file_by_id(conn, id).optional()? { files.push(f); }
        }
        Ok(QuickResults { files, folders: quick_folders(conn, &ids)? })
    })
}

/// Ids of the seven best files whose name matches `q` literally, best match first (FTS5's
/// bm25 `rank`). Kind and liveness are filtered before the limit: folder rows, and rows of
/// files that are gone (an eject doesn't rebuild the FTS table), must not take up places.
fn quick_file_ids(conn: &Connection, q: &str) -> rusqlite::Result<Vec<i64>> {
    let mut st = conn.prepare(
        "SELECT f.id FROM search_fts JOIN files f ON f.id = search_fts.ref_id JOIN models m ON m.id = f.model_id
         WHERE search_fts MATCH ?1 AND search_fts.kind = 'file' ORDER BY search_fts.rank LIMIT 7",
    )?;
    let ids = st.query_map(params![fts_query(q)], |r| r.get(0))?.collect();
    ids
}

/// The first five of `ids` that still have a model row, in order.
fn quick_folders(conn: &Connection, ids: &[&str]) -> rusqlite::Result<Vec<QuickFolder>> {
    let mut folders = Vec::new();
    for id in ids {
        if folders.len() == 5 { break; }
        if let Some(f) = quick_folder_by_id(conn, id).optional()? { folders.push(f); }
    }
    Ok(folders)
}

fn quick_file_by_id(conn: &Connection, id: i64) -> rusqlite::Result<QuickFile> {
    conn.query_row(
        "SELECT f.name, f.type, f.size, f.path, m.id, m.name, m.color, m.geometry, m.thumb, m.preview
         FROM files f JOIN models m ON f.model_id=m.id WHERE f.id=?1",
        params![id],
        |r| Ok(QuickFile {
            name: r.get(0)?, ftype: r.get(1)?, size: r.get::<_, i64>(2)? as u64, path: r.get(3)?,
            model_id: r.get(4)?, model_name: r.get(5)?, color: r.get(6)?, geometry: r.get(7)?,
            thumb: r.get(8)?, preview: r.get(9)?,
        }),
    )
}

fn quick_folder_by_id(conn: &Connection, id: &str) -> rusqlite::Result<QuickFolder> {
    let (mid, name, color, geometry, folder, thumb, preview): (String, String, String, String, String, Option<String>, Option<String>) =
        conn.query_row(
            "SELECT id, name, color, geometry, folder, thumb, preview FROM models WHERE id=?1",
            params![id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)),
        )?;
    let mut tst = conn.prepare("SELECT tag FROM tags WHERE model_id=?1 ORDER BY tag LIMIT 6")?;
    let tags: Vec<String> = tst.query_map(params![mid], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    let mut fst = conn.prepare("SELECT type FROM files WHERE model_id=?1 AND is_part=1")?;
    let mut file_types: Vec<String> = fst.query_map(params![mid], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    file_types.sort();
    file_types.dedup();
    let files = conn.query_row("SELECT COUNT(*) FROM files WHERE model_id=?1", params![mid], |r| r.get::<_, i64>(0))? as u32;
    Ok(QuickFolder { id: mid, name, color, geometry, thumb, preview, folder, files, file_types, tags })
}

fn collect_quick_files(conn: &Connection, like: Option<&str>, out: &mut Vec<QuickFile>) -> rusqlite::Result<()> {
    let sql = if like.is_some() {
        "SELECT f.id FROM files f WHERE f.is_part=1 AND lower(f.name) LIKE ?1
         ORDER BY (f.type='stl') DESC LIMIT 7"
    } else {
        "SELECT f.id FROM files f WHERE f.is_part=1 AND f.type='stl' LIMIT 4"
    };
    let mut st = conn.prepare(sql)?;
    let ids: Vec<i64> = if let Some(l) = like {
        st.query_map(params![l], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?
    } else {
        st.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?
    };
    for id in ids {
        if let Some(f) = quick_file_by_id(conn, id).optional()? { out.push(f); }
    }
    Ok(())
}

fn collect_quick_folders(conn: &Connection, like: Option<&str>, out: &mut Vec<QuickFolder>) -> rusqlite::Result<()> {
    let sql = if like.is_some() {
        "SELECT DISTINCT m.id FROM models m LEFT JOIN tags t ON t.model_id=m.id
         WHERE lower(m.name) LIKE ?1 OR lower(t.tag) LIKE ?1 LIMIT 5"
    } else {
        "SELECT id FROM models LIMIT 3"
    };
    let mut st = conn.prepare(sql)?;
    let ids: Vec<String> = if let Some(l) = like {
        st.query_map(params![l], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?
    } else {
        st.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?
    };
    for id in ids {
        if let Some(f) = quick_folder_by_id(conn, &id).optional()? { out.push(f); }
    }
    Ok(())
}

/// Model ids matching `query`, ranked best-first, for the Library/Search/
/// Collections screens (`applyFilters` in src/data/dataset.ts). Unlike
/// `quick_search` (display-ready rows for the launcher), the grid needs only an
/// ordered list of ids: it already holds the slim `Model` records client-side (see
/// `build_dataset`, which sends `files: Vec::new()`), so it can't search file names
/// locally — and shipping every file name to the client would undo the slim-payload
/// perf work (v2.1.0).
///
/// The ranking is `Snapshot::rank` (search.rs), the same one Quick Find takes its
/// folders from: name matches first, file names, folders, tags, creator and
/// collection behind them, one entry per model.
///
/// The frontend only calls this once the (trimmed) query is >=3 chars, and filters
/// client-side below that; the early return is a defensive mirror of the same gate.
///
/// Capped at 500 ids, comfortably above the grid's own `>150 cards` virtualization
/// threshold: a query broad enough to exceed it is better narrowed than paged.
fn search_model_ids_ranked(index: &SearchIndex, q: &str) -> Result<Vec<String>, String> {
    if q.chars().count() < 3 {
        return Ok(Vec::new());
    }
    let snap = index.snapshot()?;
    Ok(snap.rank(q, 500).into_iter().map(|hit| hit.id.to_owned()).collect())
}

#[tauri::command]
pub async fn search_model_ids(app: tauri::AppHandle, query: String) -> Result<Vec<String>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        search_model_ids_ranked(&app.state::<SearchIndex>(), query.trim().to_lowercase().as_str())
    })
    .await
    .map_err(|e| e.to_string())?
}

pub(crate) fn read_setting(conn: &Connection, key: &str) -> Result<Option<String>, String> {
    conn.query_row("SELECT value FROM settings WHERE key=?1", params![key], |r| r.get::<_, String>(0))
        .optional()
        .map_err(|e| e.to_string())
}

/// The unguarded writer, for the commands that own a reserved key. The webview's generic
/// `set_setting` goes through `write_setting_checked` instead.
pub(crate) fn write_setting(conn: &Connection, key: &str, value: &str) -> Result<(), String> {
    conn.execute(
        "INSERT INTO settings (key,value) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value=?2",
        params![key, value],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// Keys that hold a program choice are written only by the commands that validate them
/// (`launch::RESERVED_KEYS`), never through the generic setter.
fn write_setting_checked(conn: &Connection, key: &str, value: &str) -> Result<(), String> {
    if crate::launch::RESERVED_KEYS.contains(&key) {
        return Err("This setting is managed by Trove.".into());
    }
    write_setting(conn, key, value)
}

#[tauri::command]
pub fn get_setting(db: State<Db>, key: String) -> Result<Option<String>, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    read_setting(&conn, &key)
}

#[tauri::command]
pub fn set_setting(db: State<Db>, key: String, value: String) -> Result<(), String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    write_setting_checked(&conn, &key, &value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn library_totals_count_only_its_models_and_files() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE libraries (id TEXT PRIMARY KEY);
             CREATE TABLE models (library_id TEXT NOT NULL, file_count INTEGER NOT NULL);
             INSERT INTO libraries VALUES ('one'), ('two');
             INSERT INTO models VALUES ('one', 2), ('one', 3), ('two', 11);",
        ).unwrap();
        assert_eq!(library_totals(&conn, "one").unwrap(), (2, 5));
        assert_eq!(library_totals(&conn, "two").unwrap(), (1, 11));
        conn.execute("DELETE FROM models WHERE library_id='two'", []).unwrap();
        assert_eq!(library_totals(&conn, "two").unwrap(), (0, 0));
    }

    fn touch(p: &Path, bytes: usize) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, vec![0u8; bytes]).unwrap();
    }

    // Writes a tiny but valid (non-planar, non-degenerate) binary STL — a
    // 4-triangle tetrahedron — so thumbgen::render_stl_thumb has real triangle
    // data to parse and rasterize.
    fn write_binary_stl(p: &Path) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        let tris: [[[f32; 3]; 3]; 4] = [
            [[0.0, 0.0, 0.0], [10.0, 0.0, 0.0], [0.0, 10.0, 0.0]],
            [[0.0, 0.0, 0.0], [10.0, 0.0, 0.0], [0.0, 0.0, 10.0]],
            [[0.0, 0.0, 0.0], [0.0, 10.0, 0.0], [0.0, 0.0, 10.0]],
            [[10.0, 0.0, 0.0], [0.0, 10.0, 0.0], [0.0, 0.0, 10.0]],
        ];
        let mut bytes = vec![0u8; 80]; // header
        bytes.extend_from_slice(&(tris.len() as u32).to_le_bytes());
        for tri in &tris {
            for _ in 0..3 {
                bytes.extend_from_slice(&0f32.to_le_bytes()); // normal (unused by the parser)
            }
            for v in tri {
                for c in v {
                    bytes.extend_from_slice(&c.to_le_bytes());
                }
            }
            bytes.extend_from_slice(&[0u8; 2]); // attribute byte count
        }
        fs::write(p, bytes).unwrap();
    }

    // Run the live collector + grouper over a temp tree (mirrors do_scan phases 1–2).
    fn group(root: &Path) -> Vec<GroupedModel> {
        let dirs = std::sync::Arc::new(std::sync::Mutex::new(BTreeMap::new()));
        let d2 = dirs.clone();
        let on_dir: Arc<dyn Fn(PathBuf, Vec<ScannedFile>, i64) + Send + Sync> =
            Arc::new(move |p, f, m| { d2.lock().unwrap().insert(p, (f, m)); });
        collect_tree(root, Arc::new(AtomicBool::new(false)), 4, on_dir);
        let map = dirs.lock().unwrap().clone();
        group_models(root, &map)
    }

    #[test]
    fn groups_subtrees_and_containers() {
        let root = std::env::temp_dir().join(format!("trove_grp_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        // Model whose printables live in variant subfolders, images at the top
        // (Squirtle pattern) → must be ONE model, not "Life Sized"/"150mm".
        touch(&root.join("Squirtle/front.jpg"), 1000);
        touch(&root.join("Squirtle/Life Sized/body.stl"), 2000);
        touch(&root.join("Squirtle/150mm/body.stl"), 2000);
        // A container (tier) of two distinct models → each its own model.
        touch(&root.join("Tier/Goku Helmet/helmet.stl"), 1500);
        touch(&root.join("Tier/Goku Helmet/render.png"), 500);
        touch(&root.join("Tier/Vegeta Helmet/helmet.stl"), 1500);

        let models = group(&root);
        let names: Vec<String> = models.iter().map(|g| file_name(&g.dir)).collect();
        assert!(names.contains(&"Squirtle".to_string()), "got {names:?}");
        assert!(names.contains(&"Goku Helmet".to_string()), "got {names:?}");
        assert!(names.contains(&"Vegeta Helmet".to_string()), "got {names:?}");
        // The variant subfolders and the container are NOT their own models.
        assert!(!names.iter().any(|n| n == "Life Sized" || n == "150mm" || n == "Tier"), "got {names:?}");
        assert_eq!(models.len(), 3, "got {names:?}");

        // Squirtle absorbed both variant STLs + uses the top-level image as preview.
        let sq = models.iter().find(|g| file_name(&g.dir) == "Squirtle").unwrap();
        assert_eq!(sq.files.iter().filter(|f| is_printable(&f.ext)).count(), 2);
        assert!(pick_preview(&sq.files).unwrap().ends_with("front.jpg"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn library_is_stale_until_scanned_with_the_current_scan_version() {
        let root = std::env::temp_dir().join(format!("trove_test_stale_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let conn = crate::db::open(&root.join("test.db")).unwrap();
        conn.execute(
            "INSERT INTO libraries (id,name,type,path,status,last) VALUES ('lib','T','local',?1,'idle','')",
            params![root.to_string_lossy()],
        )
        .unwrap();
        let stale = |conn: &Connection| list_libs(conn).unwrap()[0].stale;
        let mark = |conn: &Connection, v: String| {
            conn.execute(
                "INSERT INTO settings (key,value) VALUES ('scan_version:lib',?1) ON CONFLICT(key) DO UPDATE SET value=?1",
                params![v],
            )
            .unwrap();
        };

        // Never finished a scan (no marker) — out of date.
        assert!(stale(&conn), "a library with no scan_version marker must be stale");
        // Scanned by an older release — the upgrade case the notice exists for.
        mark(&conn, (SCAN_VERSION - 1).to_string());
        assert!(stale(&conn), "an older scan_version must be stale");
        // A completed scan on this version clears it.
        mark(&conn, SCAN_VERSION.to_string());
        assert!(!stale(&conn), "the current scan_version must not be stale");
        // The marker is per library: a second, never-scanned library is still stale.
        conn.execute(
            "INSERT INTO libraries (id,name,type,path,status,last) VALUES ('lib2','U','local','/x','idle','')",
            [],
        )
        .unwrap();
        let libs = list_libs(&conn).unwrap();
        assert!(!libs.iter().find(|l| l.id == "lib").unwrap().stale);
        assert!(libs.iter().find(|l| l.id == "lib2").unwrap().stale);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn scans_folder_tree_into_dataset() {
        // unique temp root
        let root = std::env::temp_dir().join(format!("trove_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        // Creator/Model (depth 2, no collection)
        touch(&root.join("Studio Voxel/Low Poly Fox/fox.stl"), 2048);
        // Creator/Model with multiple parts + an extra (depth 2)
        touch(&root.join("Studio Voxel/Dice Set/d20.stl"), 1024);
        touch(&root.join("Studio Voxel/Dice Set/d6.stl"), 1024);
        touch(&root.join("Studio Voxel/Dice Set/readme.txt"), 100);
        // Creator/Collection/Model (depth 3)
        touch(&root.join("ForgeWorks/Functional/Wall Bracket/bracket.step"), 4096);

        let mut conn = crate::db::open(&root.join("test.db")).unwrap();
        conn.execute(
            "INSERT INTO libraries (id,name,type,path,status,last) VALUES ('lib','T','local',?1,'idle','')",
            params![root.to_string_lossy()],
        )
        .unwrap();

        let (models, files) = persist_scan(&mut conn, "lib", &root).unwrap();
        assert_eq!(models, 3, "expected 3 model folders");
        assert_eq!(files, 5, "expected 5 files total");

        let ds = build_dataset(&conn).unwrap();
        assert_eq!(ds.models.len(), 3);
        assert_eq!(ds.stats.models, 3);

        // creators: studio_voxel + forgeworks
        let creator_ids: Vec<&str> = ds.creators.iter().map(|c| c.id.as_str()).collect();
        assert!(creator_ids.contains(&"studio_voxel"), "creators: {:?}", creator_ids);
        assert!(creator_ids.contains(&"forgeworks"));

        // collection: functional (from depth-3 path)
        assert!(ds.collections.iter().any(|c| c.id == "functional"), "collections: {:?}",
            ds.collections.iter().map(|c| &c.id).collect::<Vec<_>>());

        // Dice Set → 2 printable parts + 1 extra, tagged multi-part. The grid
        // dataset is slim (parts/extras hydrated on demand), so the card-facing
        // facts live in parts_count/file_types; the heavy detail comes from get_model.
        let dice = ds.models.iter().find(|m| m.name == "Dice Set").expect("Dice Set model");
        assert!(dice.parts.is_empty(), "slim grid dataset omits parts");
        assert_eq!(dice.parts_count, 2, "dice parts_count");
        assert!(dice.real, "real on-disk model");
        assert!(dice.file_types.contains(&"stl".to_string()), "dice file_types: {:?}", dice.file_types);
        assert!(dice.tags.contains(&"multi-part".to_string()), "dice tags: {:?}", dice.tags);
        assert!(dice.tags.contains(&"stl".to_string()));

        // Hydration: get_model fills the heavy fields (full parts + extras).
        let dice_full = build_model_full(&conn, &dice.id).unwrap().expect("dice hydrates");
        assert_eq!(dice_full.parts.len(), 2, "dice parts (hydrated)");
        assert_eq!(dice_full.extras.len(), 1, "dice extras (readme.txt, hydrated)");

        // single-part model has 1 part, 0 extras, real file facts
        let fox = ds.models.iter().find(|m| m.name == "Low Poly Fox").expect("fox model");
        assert_eq!(fox.parts_count, 1);
        assert_eq!(fox.file_count, 1);
        assert_eq!(fox.total_size, 2048);
        assert!(fox.print_time.is_none(), "real models carry no print time");
        let fox_full = build_model_full(&conn, &fox.id).unwrap().expect("fox hydrates");
        assert_eq!(fox_full.parts.len(), 1);
        assert_eq!(fox_full.extras.len(), 0);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rename_override_and_user_collections() {
        let root = std::env::temp_dir().join(format!("trove_rc_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        touch(&root.join("Studio Voxel/Low Poly Fox/fox.stl"), 2048);
        touch(&root.join("Studio Voxel/Dice Set/d20.stl"), 1024);

        let mut conn = crate::db::open(&root.join("test.db")).unwrap();
        conn.execute(
            "INSERT INTO libraries (id,name,type,path,status,last) VALUES ('lib','T','local',?1,'idle','')",
            params![root.to_string_lossy()],
        )
        .unwrap();
        persist_scan(&mut conn, "lib", &root).unwrap();

        // Rename override beats the auto-derived name AND survives a rescan.
        set_name_override(&conn, "creator", "studio_voxel", "Voxel Labs").unwrap();
        let ds = build_dataset(&conn).unwrap();
        let c = ds.creators.iter().find(|c| c.id == "studio_voxel").unwrap();
        assert_eq!(c.name, "Voxel Labs", "override should win");
        persist_scan(&mut conn, "lib", &root).unwrap(); // rescan rewrites `names`
        let ds = build_dataset(&conn).unwrap();
        assert_eq!(
            ds.creators.iter().find(|c| c.id == "studio_voxel").unwrap().name,
            "Voxel Labs",
            "override must survive a rescan"
        );

        // A user collection with one member shows up with members + count.
        let fox_id = ds.models.iter().find(|m| m.name == "Low Poly Fox").unwrap().id.clone();
        conn.execute("INSERT INTO user_collections (id,name,created) VALUES ('uc1','Favorites','')", []).unwrap();
        conn.execute("INSERT INTO collection_members (collection_id,model_id) VALUES ('uc1',?1)", params![fox_id]).unwrap();
        let ds = build_dataset(&conn).unwrap();
        let uc = ds.collections.iter().find(|c| c.id == "uc1").expect("user collection present");
        assert_eq!(uc.name, "Favorites");
        assert_eq!(uc.count, 1);
        assert_eq!(uc.members.as_ref().unwrap(), &vec![fox_id]);
        // Folder-derived collections carry no explicit membership.
        assert!(ds.collections.iter().filter(|c| c.id != "uc1").all(|c| c.members.is_none()));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn generic_leaf_folder_names_after_meaningful_ancestor() {
        let root = std::env::temp_dir().join(format!("trove_genname_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);

        // Creator/Model/<generic export bucket> — the model's own files sit one
        // level below the meaningful name. Must be named "Batman Helmet", not
        // the bucket folder "STLs".
        touch(&root.join("Forge/Batman Helmet/STLs/part1.stl"), 64);
        // A normal Creator/Model tree (no generic leaf) is unaffected.
        touch(&root.join("Forge/Low Poly Fox/fox.stl"), 64);
        // Every segment down to the walk-up floor is generic — still must yield
        // a sane, non-empty name (the best available: the shallowest kept dir).
        touch(&root.join("Files/Parts/model.stl"), 64);

        let mut conn = crate::db::open(&root.join("test.db")).unwrap();
        conn.execute(
            "INSERT INTO libraries (id,name,type,path,status,last) VALUES ('lib','T','local',?1,'idle','')",
            params![root.to_string_lossy()],
        )
        .unwrap();

        let (models, _files) = persist_scan(&mut conn, "lib", &root).unwrap();
        // Grouping/model identity is untouched by the naming fix: still 3 model
        // folders (STLs/model/Files+Parts don't merge or split differently).
        assert_eq!(models, 3, "model count must be unchanged by the display-name fix");

        let ds = build_dataset(&conn).unwrap();
        let names: Vec<&str> = ds.models.iter().map(|m| m.name.as_str()).collect();

        let batman = ds.models.iter().find(|m| m.name == "Batman Helmet")
            .unwrap_or_else(|| panic!("expected a model named 'Batman Helmet', got {names:?}"));
        assert!(!names.iter().any(|n| n.eq_ignore_ascii_case("stls")), "generic leaf must not be the model name, got {names:?}");
        // Consuming the generic leaf shifts the hierarchy down a level: "Forge"
        // stays the creator, and the collection tier collapses to none (it would
        // otherwise duplicate "Batman Helmet" as both the collection AND the
        // model name).
        assert_eq!(batman.creator, "forge", "creator should still be Forge");
        assert_eq!(batman.collection, "", "collection tier collapses rather than duplicating the model name");

        // A normal Creator/Model tree (nothing generic) is unaffected.
        assert!(names.contains(&"Low Poly Fox"), "got {names:?}");

        // All-generic path: every ancestor is a bucket word, so there's nothing
        // meaningful to walk up to — still a sane, non-empty name.
        assert!(names.iter().all(|n| !n.is_empty()), "no model may end up with an empty name, got {names:?}");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn miniature_bucket_folders_name_after_the_model_not_the_bucket() {
        let root = std::env::temp_dir().join(format!("trove_minibucket_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);

        // The exact pattern this task targets: a support-state bucket one level
        // below the real model name.
        touch(&root.join("Creator/Dragon Bust/Presupported/bust.stl"), 64);
        // Sibling FDM/resin process buckets for the same underlying model.
        touch(&root.join("Creator/Elf Ranger/FDM/ranger.stl"), 64);
        touch(&root.join("Creator/Elf Ranger/Resin/ranger_resin.stl"), 64);
        // A slicer-project + sliced-output bucket pair.
        touch(&root.join("Creator/Owlbear/ChiTuBox/owlbear.stl"), 64);
        touch(&root.join("Creator/Owlbear/Sliced/owlbear.stl"), 64);
        // A deliberately-excluded realistic name: a whole terrain set titled
        // "Tiles" must keep its own name, not collapse into its parent.
        touch(&root.join("Creator/Tiles/floor_01.stl"), 64);

        let mut conn = crate::db::open(&root.join("test.db")).unwrap();
        conn.execute(
            "INSERT INTO libraries (id,name,type,path,status,last) VALUES ('lib','T','local',?1,'idle','')",
            params![root.to_string_lossy()],
        )
        .unwrap();

        persist_scan(&mut conn, "lib", &root).unwrap();
        let ds = build_dataset(&conn).unwrap();
        let names: Vec<&str> = ds.models.iter().map(|m| m.name.as_str()).collect();

        assert!(names.contains(&"Dragon Bust"), "Presupported bucket must not steal the name, got {names:?}");
        assert!(names.contains(&"Elf Ranger"), "FDM bucket must not steal the name, got {names:?}");
        assert!(names.contains(&"Elf Ranger"), "Resin bucket must not steal the name, got {names:?}"); // both siblings collapse to the same model name
        assert!(names.contains(&"Owlbear"), "ChiTuBox bucket must not steal the name, got {names:?}");
        assert!(names.contains(&"Owlbear"), "Sliced bucket must not steal the name, got {names:?}");
        // The excluded-word regression check: "Tiles" survives as its own name.
        assert!(names.contains(&"Tiles"), "Tiles is a legitimate content name and must survive, got {names:?}");

        let _ = fs::remove_dir_all(&root);
    }

    // Gated benchmark: set TROVE_BENCH_DIR to a real folder to compare the serial
    // vs parallel walkers. Skips in normal `cargo test`.
    //   TROVE_BENCH_DIR="/path/to/your/model/library" cargo test bench_walk -- --nocapture
    #[test]
    fn bench_walk() {
        use std::sync::atomic::AtomicUsize;
        use std::time::Instant;
        let dir = match std::env::var("TROVE_BENCH_DIR") {
            Ok(d) => std::path::PathBuf::from(d),
            Err(_) => return,
        };

        // TROVE_BENCH_MODE=serial|parallel runs a single COLD mode (so each can be
        // measured on a fresh folder); default runs both (cache-biased).
        let mode = std::env::var("TROVE_BENCH_MODE").unwrap_or_default();
        let files = Arc::new(AtomicUsize::new(0));

        let _ = &files;
        if mode != "parallel" {
            let never = AtomicBool::new(false);
            let t0 = Instant::now();
            let mut models = 0u32;
            let mut nfiles = 0u32;
            scan_stream(&dir, &never, &mut |rec| { models += 1; nfiles += rec.file_count; }, &mut |_| {});
            let t = t0.elapsed().as_secs_f64();
            eprintln!("[bench] SERIAL: {models} models, {nfiles} files in {:.2}s = {:.0} files/s",
                t, nfiles as f64 / t.max(0.001));
            if mode == "serial" { return; }
        }

        for threads in [8usize, 16, 32] {
            let cancel = Arc::new(AtomicBool::new(false));
            let cnt = Arc::new(AtomicUsize::new(0));
            let nf = Arc::new(AtomicUsize::new(0));
            let (c2, f2) = (cnt.clone(), nf.clone());
            let empty: Arc<HashMap<String, i64>> = Arc::new(HashMap::new());
            let t1 = Instant::now();
            scan_parallel(&dir, cancel, threads, empty,
                Arc::new(move |msg| if let ScanMsg::Model(rec) = msg {
                    c2.fetch_add(1, Ordering::Relaxed);
                    f2.fetch_add(rec.file_count as usize, Ordering::Relaxed);
                }));
            let t = t1.elapsed().as_secs_f64();
            eprintln!("[bench] PARALLEL x{threads}: {} models, {} files in {:.2}s = {:.0} files/s",
                cnt.load(Ordering::Relaxed), nf.load(Ordering::Relaxed), t, nf.load(Ordering::Relaxed) as f64 / t.max(0.001));
            if mode == "parallel" { return; }
        }
    }

    #[test]
    fn fts_quick_search_finds_files_and_folders() {
        let root = std::env::temp_dir().join(format!("trove_fts_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        touch(&root.join("Greeble Labs/Koi Flexi/koi_flexi.stl"), 64);
        touch(&root.join("Greeble Labs/Koi Flexi/koi_flexi.3mf"), 64);
        touch(&root.join("Forge/Bracket/wall_bracket.stl"), 64);
        // Descriptive ancestor folder ("Batman Helmet") with a generic leaf folder
        // + generic file — the model roots at "STLs"/"part1.stl".
        touch(&root.join("Props/Batman Helmet/STLs/part1.stl"), 64);

        let mut conn = crate::db::open(&root.join("fts.db")).unwrap();
        conn.execute(
            "INSERT INTO libraries (id,name,type,path,status,last) VALUES ('lib','T','local',?1,'idle','')",
            params![root.to_string_lossy()],
        ).unwrap();
        persist_scan(&mut conn, "lib", &root).unwrap();
        rebuild_fts(&conn).unwrap();

        // FTS (trigram) substring match on a file name.
        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM search_fts WHERE search_fts MATCH ?1", params![fts_query("koi")], |r| r.get(0))
            .unwrap();
        assert!(n >= 2, "expected koi file rows in FTS, got {n}");

        // LIKE-path file collection.
        let mut files = Vec::new();
        collect_quick_files(&conn, Some("%koi%"), &mut files).unwrap();
        assert!(files.iter().all(|f| f.name.to_lowercase().contains("koi")));
        assert!(files.iter().any(|f| f.ftype == "stl"));
        assert!(!files.is_empty());

        // Folder collection by tag/name.
        let mut folders = Vec::new();
        collect_quick_folders(&conn, Some("%bracket%"), &mut folders).unwrap();
        assert!(folders.iter().any(|f| f.name.to_lowercase().contains("bracket")), "folders: {:?}", folders.iter().map(|f| &f.name).collect::<Vec<_>>());

        // A descriptive ancestor folder ("Batman Helmet") is findable even though
        // the model name + file are generic — the folder PATH is in the FTS row.
        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM search_fts WHERE search_fts MATCH ?1", params![fts_query("batman")], |r| r.get(0))
            .unwrap();
        assert!(n >= 1, "expected 'batman' to match via the folder path, got {n}");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn fts_folder_relative_path_excludes_root_includes_own_folder() {
        // The library root itself carries a distinctive marker word that never
        // appears in any model's own name/relative-folder/tags.
        let root = std::env::temp_dir().join(format!("trove_zzzlibrootmarker_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        // Descriptive folder name, generic file — same pattern as the
        // "Batman Helmet" case above, just under a marked root.
        touch(&root.join("Dragon Statue/part1.stl"), 64);

        let mut conn = crate::db::open(&root.join("rel.db")).unwrap();
        conn.execute(
            "INSERT INTO libraries (id,name,type,path,status,last) VALUES ('lib','T','local',?1,'idle','')",
            params![root.to_string_lossy()],
        ).unwrap();
        persist_scan(&mut conn, "lib", &root).unwrap();
        rebuild_fts(&conn).unwrap();

        // (a) A word that ONLY appears in the library ROOT path must NOT match —
        // before the fix, the absolute folder (root + relative path) was indexed,
        // so every model in the library matched every word in the root path.
        let n: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM search_fts WHERE search_fts MATCH ?1",
                params![fts_query("zzzlibrootmarker")],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 0, "library root path word leaked into the folder index, got {n} rows");

        // (b) The model's own descriptive folder name still matches.
        let n: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM search_fts WHERE search_fts MATCH ?1",
                params![fts_query("dragon")],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 1, "expected the model's own folder name to still match, got {n}");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn fts_indexes_project_source_files_not_just_parts() {
        let root = std::env::temp_dir().join(format!("trove_blend_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        // Pair the project file with a printable — the point under test here is
        // that the .blend row itself (is_part=0) still gets indexed alongside a
        // part, not just that a `.blend`-only folder is recognized as a model at
        // all (see `blend_only_folder_is_a_model_and_searchable` for that).
        touch(&root.join("Workshop/prop.stl"), 64);
        touch(&root.join("Workshop/scene_render.blend"), 64);

        let mut conn = crate::db::open(&root.join("blend.db")).unwrap();
        conn.execute(
            "INSERT INTO libraries (id,name,type,path,status,last) VALUES ('lib','T','local',?1,'idle','')",
            params![root.to_string_lossy()],
        ).unwrap();
        persist_scan(&mut conn, "lib", &root).unwrap();
        rebuild_fts(&conn).unwrap();

        let n: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM search_fts WHERE search_fts MATCH ?1",
                params![fts_query("scene_render")],
                |r| r.get(0),
            )
            .unwrap();
        assert!(n >= 1, "expected the .blend project file to be findable by name, got {n}");

        // quick_search's FTS 'file' path resolves hits through quick_file_by_id,
        // which joins files→models with no is_part filter — confirm it resolves
        // a non-part file correctly rather than relying on that being incidental.
        let fid: i64 = conn
            .query_row("SELECT f.id FROM files f WHERE f.name='scene_render.blend'", [], |r| r.get(0))
            .unwrap();
        let qf = quick_file_by_id(&conn, fid).unwrap();
        assert_eq!(qf.name, "scene_render.blend");
        assert_eq!(qf.ftype, "blend");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn blend_only_folder_is_a_model_and_searchable() {
        // Regression test for v2.0.9: a folder holding ONLY a `.blend` file (no
        // printable mesh) is still indexed as a model — `group_models`/
        // `is_model_file` treat `.blend` as defining a model on its own. Before
        // `persist_scan` was made to drive the real `collect_tree`/`group_models`
        // phases, this test helper gated on `is_printable` only (via
        // `collect_model_dirs`) and silently dropped the folder, so this case
        // could never be exercised here even though production indexed it fine.
        let root = std::env::temp_dir().join(format!("trove_blendonly_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        touch(&root.join("Workshop/scene_render.blend"), 64);

        let mut conn = crate::db::open(&root.join("blendonly.db")).unwrap();
        conn.execute(
            "INSERT INTO libraries (id,name,type,path,status,last) VALUES ('lib','T','local',?1,'idle','')",
            params![root.to_string_lossy()],
        ).unwrap();
        let (models, files) = persist_scan(&mut conn, "lib", &root).unwrap();
        assert_eq!(models, 1, "a .blend-only folder must be indexed as a model");
        assert_eq!(files, 1);

        let ds = build_dataset(&conn).unwrap();
        assert_eq!(ds.models.len(), 1);
        let m = &ds.models[0];
        assert_eq!(m.name, "Workshop");
        assert!(m.file_types.contains(&"blend".to_string()), "file_types: {:?}", m.file_types);

        // Findable in the FTS index by filename, same as the printable-paired case.
        rebuild_fts(&conn).unwrap();
        let n: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM search_fts WHERE search_fts MATCH ?1",
                params![fts_query("scene_render")],
                |r| r.get(0),
            )
            .unwrap();
        assert!(n >= 1, "expected the .blend-only model's file to be findable by name, got {n}");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn incremental_skips_unchanged_changes_changed() {
        use std::sync::Mutex;
        let root = std::env::temp_dir().join(format!("trove_inc_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        touch(&root.join("Alpha/a.stl"), 10);
        touch(&root.join("Beta/b.stl"), 10);

        // Collect (id, name, dir_mtime) from Model msgs, and ids from Unchanged.
        let run = |existing: HashMap<String, i64>| {
            let models: Arc<Mutex<Vec<(String, String, i64)>>> = Arc::new(Mutex::new(Vec::new()));
            let unchanged: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
            let (m2, u2) = (models.clone(), unchanged.clone());
            scan_parallel(&root, Arc::new(AtomicBool::new(false)), 4, Arc::new(existing),
                Arc::new(move |msg| match msg {
                    ScanMsg::Model(r) => m2.lock().unwrap().push((r.id.clone(), r.name.clone(), r.dir_mtime)),
                    ScanMsg::Unchanged(id) => u2.lock().unwrap().push(id),
                }));
            let m = models.lock().unwrap().clone();
            let u = unchanged.lock().unwrap().clone();
            (m, u)
        };

        // 1) First scan (no fingerprints) → both are new Models.
        let (m1, u1) = run(HashMap::new());
        assert_eq!(m1.len(), 2, "first scan should find 2 models");
        assert_eq!(u1.len(), 0);

        // Build the correct fingerprint map from the first scan.
        let fp: HashMap<String, i64> = m1.iter().map(|(id, _, mt)| (id.clone(), *mt)).collect();

        // 2) Rescan with matching fingerprints → both Unchanged (skipped).
        let (m2, u2) = run(fp.clone());
        assert_eq!(m2.len(), 0, "unchanged rescan must write nothing");
        assert_eq!(u2.len(), 2);

        // 3) Corrupt Alpha's fingerprint → Alpha re-processed, Beta still skipped.
        let alpha_id = m1.iter().find(|(_, n, _)| n == "Alpha").unwrap().0.clone();
        let mut fp2 = fp.clone();
        fp2.insert(alpha_id.clone(), -1);
        let (m3, u3) = run(fp2);
        assert_eq!(m3.len(), 1, "only Alpha should re-process");
        assert_eq!(m3[0].1, "Alpha");
        assert_eq!(u3.len(), 1);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn print_status_persists_across_rescan() {
        let root = std::env::temp_dir().join(format!("trove_ps_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        touch(&root.join("Studio Voxel/Low Poly Fox/fox.stl"), 2048);
        touch(&root.join("Studio Voxel/Dice Set/d20.stl"), 1024);

        let mut conn = crate::db::open(&root.join("test.db")).unwrap();
        conn.execute(
            "INSERT INTO libraries (id,name,type,path,status,last) VALUES ('lib','T','local',?1,'idle','')",
            params![root.to_string_lossy()],
        )
        .unwrap();
        persist_scan(&mut conn, "lib", &root).unwrap();
        let ds = build_dataset(&conn).unwrap();
        assert!(ds.models.iter().all(|m| m.print_status.is_empty()), "no status by default");
        let fox_id = ds.models.iter().find(|m| m.name == "Low Poly Fox").unwrap().id.clone();

        write_print_status(&conn, &fox_id, "queued").unwrap();
        write_print_status(&conn, &fox_id, "printed").unwrap(); // overwrite, not a second row
        assert_eq!(
            write_print_status(&conn, &fox_id, "bogus"),
            Err("Unknown print status 'bogus'".to_string()),
            "unknown status is refused with the exact message"
        );

        // Rewrite sentinel: `persist_scan` deletes and re-inserts every model row,
        // so a planted name must be gone afterwards. This proves the rescan below
        // really rewrote the row before we check the status survived it.
        conn.execute("UPDATE models SET name='__stale__' WHERE id=?1", params![fox_id]).unwrap();
        persist_scan(&mut conn, "lib", &root).unwrap();
        let ds = build_dataset(&conn).unwrap();
        assert!(ds.models.iter().all(|m| m.name != "__stale__"), "the rescan must have rewritten the model row");
        let status = |name: &str| ds.models.iter().find(|m| m.name == name).unwrap().print_status.clone();
        assert_eq!(status("Low Poly Fox"), "printed");
        assert_eq!(status("Dice Set"), "");
        // The hydrated detail record agrees with the slim grid record.
        assert_eq!(build_model_full(&conn, &fox_id).unwrap().unwrap().print_status, "printed");

        write_print_status(&conn, &fox_id, "").unwrap();
        assert_eq!(print_status_of(&conn, &fox_id), "", "empty status clears the row");
        let rows: i64 = conn.query_row("SELECT COUNT(*) FROM print_status", [], |r| r.get(0)).unwrap();
        assert_eq!(rows, 0);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn print_status_row_stays_when_model_disappears() {
        let root = std::env::temp_dir().join(format!("trove_ps_gone_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        let conn = crate::db::open(&root.join("test.db")).unwrap();
        conn.execute(
            "INSERT INTO libraries (id,name,type,path,status,last) VALUES ('lib','T','local',?1,'idle','')",
            params![root.to_string_lossy()],
        )
        .unwrap();
        for (id, name) in [("m_gone", "Gone"), ("m_kept", "Kept")] {
            conn.execute(
                "INSERT INTO models (id,library_id,name,folder) VALUES (?1,'lib',?2,?2)",
                params![id, name],
            )
            .unwrap();
        }
        write_print_status(&conn, "m_gone", "queued").unwrap();

        // The live deletion reconcile, with a `seen` set that no longer has "m_gone".
        let seen: HashSet<String> = ["m_kept".to_string()].into_iter().collect();
        assert_eq!(reconcile_removed(&conn, "lib", &seen).unwrap(), 1);

        let models: i64 = conn.query_row("SELECT COUNT(*) FROM models WHERE id='m_gone'", [], |r| r.get(0)).unwrap();
        assert_eq!(models, 0, "the vanished model row is removed");
        let kept: i64 = conn.query_row("SELECT COUNT(*) FROM models WHERE id='m_kept'", [], |r| r.get(0)).unwrap();
        assert_eq!(kept, 1, "the seen model row stays");

        // Orphan policy: the status row is kept (a share that comes back keeps its statuses).
        let rows: i64 = conn.query_row("SELECT COUNT(*) FROM print_status", [], |r| r.get(0)).unwrap();
        assert_eq!(rows, 1, "the print_status row is kept for a vanished model");
        assert_eq!(print_status_of(&conn, "m_gone"), "queued");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn print_status_serde_contract() {
        let root = std::env::temp_dir().join(format!("trove_ps_serde_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        touch(&root.join("Studio Voxel/Low Poly Fox/fox.stl"), 2048);

        let mut conn = crate::db::open(&root.join("test.db")).unwrap();
        conn.execute(
            "INSERT INTO libraries (id,name,type,path,status,last) VALUES ('lib','T','local',?1,'idle','')",
            params![root.to_string_lossy()],
        )
        .unwrap();
        persist_scan(&mut conn, "lib", &root).unwrap();
        let ds = build_dataset(&conn).unwrap();
        let m = ds.models.iter().find(|m| m.name == "Low Poly Fox").unwrap();
        assert_eq!(m.print_status, "");

        // Serialised key is camelCase and present even when empty.
        let mut v = serde_json::to_value(m).unwrap();
        assert_eq!(v["printStatus"], serde_json::json!(""));
        assert!(v.get("print_status").is_none(), "no snake_case key");

        // A payload without the field (older frontend/cache) deserialises to "".
        v.as_object_mut().unwrap().remove("printStatus");
        let back: crate::model::Model = serde_json::from_value(v).unwrap();
        assert_eq!(back.print_status, "");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn legacy_db_upgrades_in_place_twice() {
        let root = std::env::temp_dir().join(format!("trove_legacy_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let dbp = root.join("legacy.db");

        // Recreate the base schema: open once, then drop the table this change adds
        // (IF EXISTS keeps setup from failing; the assertions below are what go red).
        {
            let conn = crate::db::open(&dbp).unwrap();
            conn.execute_batch("DROP TABLE IF EXISTS print_status; DROP TABLE IF EXISTS plate_status;").unwrap();
            // Foreign keys are ON, so `models` needs its `libraries` parent.
            conn.execute(
                "INSERT INTO libraries (id,name,type,path,status,last) VALUES ('lib','T','local','/legacy','idle','')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO models (id,library_id,name,folder) VALUES ('m_sentinel','lib','Sentinel','/legacy/Sentinel')",
                [],
            )
            .unwrap();
            conn.execute("INSERT INTO user_collections (id,name) VALUES ('c_sentinel','Sentinel set')", []).unwrap();
            conn.execute("INSERT INTO collection_members (collection_id,model_id) VALUES ('c_sentinel','m_sentinel')", []).unwrap();
        }

        // Upgrade in place, twice (the second open must be a no-op, not an error).
        drop(crate::db::open(&dbp).unwrap());
        let conn = crate::db::open(&dbp).unwrap();

        let has_table = |name: &str| -> bool {
            conn.query_row("SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1", params![name], |r| r.get::<_, i64>(0))
                .unwrap() == 1
        };
        assert!(has_table("print_status"), "print_status is created on open");
        assert!(has_table("plate_status"), "plate_status is created on open");
        let count = |sql: &str| -> i64 { conn.query_row(sql, [], |r| r.get(0)).unwrap() };
        assert_eq!(count("SELECT COUNT(*) FROM libraries WHERE id='lib'"), 1);
        assert_eq!(count("SELECT COUNT(*) FROM models WHERE id='m_sentinel' AND name='Sentinel'"), 1);
        assert_eq!(count("SELECT COUNT(*) FROM user_collections WHERE id='c_sentinel'"), 1);
        assert_eq!(count("SELECT COUNT(*) FROM collection_members WHERE collection_id='c_sentinel' AND model_id='m_sentinel'"), 1);

        drop(conn);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn scan_stream_emits_models_progressively() {
        let root = std::env::temp_dir().join(format!("trove_stream_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        // nested + flat model dirs, plus a non-model dir (only images)
        touch(&root.join("Helmet/front.stl"), 10);
        touch(&root.join("Helmet/back.stl"), 10);
        touch(&root.join("Saber/Stand/base.stl"), 10);     // nested model dir
        touch(&root.join("Saber/blade.3mf"), 10);          // model dir too
        touch(&root.join("Pictures/photo.jpg"), 10);       // NOT a model (no printable)

        let cancel = AtomicBool::new(false);
        let mut emitted: Vec<String> = Vec::new();
        let mut files_seen_calls = 0u32;
        let errors = scan_stream(
            &root,
            &cancel,
            &mut |rec| emitted.push(rec.name.clone()),
            &mut |_| files_seen_calls += 1,
        );
        emitted.sort();
        assert_eq!(errors, 0);
        // Model dirs: Helmet, Saber (blade.3mf), Saber/Stand (base.stl). Pictures excluded.
        // Names are the directory names (last path segment), prettified.
        assert_eq!(emitted, vec!["Helmet", "Saber", "Stand"], "got {:?}", emitted);
        let _ = files_seen_calls;
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn write_chunked_releases_lock_between_chunks() {
        use std::sync::Mutex;
        use std::time::{Duration, Instant};

        let root = std::env::temp_dir().join(format!("trove_chunk_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        // 450 model dirs (1 stl each) → 3 chunks of SCAN_CHUNK=200.
        for i in 0..450 {
            touch(&root.join(format!("Creator/Model {i}/part.stl")), 16);
        }
        let conn = crate::db::open(&root.join("c.db")).unwrap();
        conn.execute(
            "INSERT INTO libraries (id,name,type,path,status,last) VALUES ('lib','T','local',?1,'idle','')",
            params![root.to_string_lossy()],
        ).unwrap();
        let db = Mutex::new(conn);

        let never = AtomicBool::new(false);
        let entries: Vec<(PathBuf, Vec<ScannedFile>)> =
            collect_model_dirs(&root, &never, &mut |_| {}).into_iter().collect();
        assert_eq!(entries.len(), 450);

        // Record the model count visible to a concurrent reader after each chunk:
        // if the writer held the lock for the whole scan, we'd only ever see 0
        // until the end. Progressive counts prove the lock is released between chunks.
        let mut progress_counts: Vec<u32> = Vec::new();
        let (models, files) = write_chunked(&db, "lib", &root, &entries, &never, &mut |m, _f| {
            // A separate lock acquisition mid-scan must succeed quickly.
            let t = Instant::now();
            let visible: i64 = db.lock().unwrap()
                .query_row("SELECT COUNT(*) FROM models", [], |r| r.get(0)).unwrap();
            assert!(t.elapsed() < Duration::from_secs(2), "reader blocked too long mid-scan");
            progress_counts.push(visible as u32);
            let _ = m;
        });

        assert_eq!(models, 450);
        assert_eq!(files, 450);
        // 3 chunks → 3 progress steps with increasing visible counts.
        assert_eq!(progress_counts.len(), 3, "expected 3 chunks, got {:?}", progress_counts);
        assert_eq!(progress_counts, vec![200, 400, 450]);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn auto_tags_from_names() {
        let (tags, supports) = auto_tags(
            "articulated koi flexi PLA support-free",
            &["stl".into(), "3mf".into()],
            true,
        );
        assert!(tags.contains(&"articulated".to_string()));
        assert!(tags.contains(&"PLA".to_string()));
        assert!(tags.contains(&"support-free".to_string()));
        assert!(tags.contains(&"multi-part".to_string()));
        assert!(tags.contains(&"stl".to_string()));
        assert!(!supports, "support-free should not set supports");

        let (tags2, supports2) = auto_tags("dragon needs supports resin", &["stl".into()], false);
        assert!(supports2, "'supports' keyword sets supports");
        assert!(tags2.contains(&"supports".to_string()));
        assert!(tags2.contains(&"resin".to_string()));
        assert!(!tags2.contains(&"multi-part".to_string()));
    }

    #[test]
    fn pretty_and_slug_helpers() {
        assert_eq!(prettify("low_poly-fox"), "Low Poly Fox");
        assert_eq!(slug("Studio Voxel!"), "studio_voxel");
        assert_eq!(ext_of("model.STL"), "stl");
        assert_eq!(ext_of("part.stp"), "step");
        assert_eq!(iso_date(0), "1970-01-01");
    }

    #[test]
    fn generic_segment_matching() {
        // Bare words, case-insensitive.
        assert!(is_generic_segment("STLs"));
        assert!(is_generic_segment("stl"));
        assert!(is_generic_segment("Files"));
        assert!(is_generic_segment("PRINTABLES"));
        assert!(is_generic_segment("3MF"));
        // Underscore/dash spacing variants normalize the same way prettify() does.
        assert!(is_generic_segment("_STLs_"));
        assert!(is_generic_segment("-Files-"));
        // A real model name must never accidentally match.
        assert!(!is_generic_segment("Batman Helmet"));
        assert!(!is_generic_segment("Dungeon Wall Set"));
        assert!(!is_generic_segment("Squirtle"));
    }

    #[test]
    fn generic_segment_matching_miniature_buckets() {
        // Support-state buckets, ubiquitous in miniature/prop releases.
        assert!(is_generic_segment("Supported"));
        assert!(is_generic_segment("Unsupported"));
        assert!(is_generic_segment("UNSUPPORTED"));
        assert!(is_generic_segment("Supports"));
        // "presupported" (solid) and "pre-supported"/"pre_supported" (hyphen/
        // underscore, which normalize to a space like everything else) are
        // different normalized strings and both need to match.
        assert!(is_generic_segment("Presupported"));
        assert!(is_generic_segment("Pre-Supported"));
        assert!(is_generic_segment("pre_supported"));
        assert!(is_generic_segment("Pre Supported"));
        // Slicer-project / output / process buckets.
        assert!(is_generic_segment("ChiTuBox"));
        assert!(is_generic_segment("GCode"));
        assert!(is_generic_segment("Sliced"));
        assert!(is_generic_segment("FDM"));
        // Underscore/dash spacing variants still normalize like prettify().
        assert!(is_generic_segment("_Presupported_"));
        assert!(is_generic_segment("-Sliced-"));
        assert!(is_generic_segment("_FDM_"));

        // Realistic model/collection names that were deliberately EXCLUDED must
        // never be captured — capturing one would silently replace a correct
        // name with its parent folder's, which is worse than the bug this list
        // fixes. "Resin" and "Lys" are real, evocative words a creator could
        // title a piece with; "Tiles" is the name of WHAT a terrain/dungeon
        // tile set actually is, not an export bucket.
        assert!(!is_generic_segment("Resin"), "a collection literally named Resin must survive");
        assert!(!is_generic_segment("Lys"), "Lys (light, in Danish/Norwegian) is a plausible model title");
        assert!(!is_generic_segment("Tiles"), "Tiles names the content of a terrain set, not a pipeline stage");
    }

    // A real desktop's mountinfo: root ext4, a NAS reached through GVFS (how a
    // share actually shows up on Linux — `fuse.gvfsd-fuse`, never `cifs`), a
    // kernel CIFS mount, NFS, a local FUSE mount, and an escaped space.
    const MOUNTINFO: &str = concat!(
        "25 30 0:23 / /proc rw,nosuid,nodev,noexec,relatime shared:5 - proc proc rw\n",
        "667 1 259:2 / / rw,noatime shared:1 - ext4 /dev/nvme0n1p2 rw\n",
        "356 667 0:84 / /run/user/1000/gvfs rw,nosuid,relatime shared:650 - fuse.gvfsd-fuse gvfsd-fuse rw,user_id=1000\n",
        "400 667 0:99 / /mnt/nas rw,relatime shared:700 - cifs //192.168.1.10/media rw\n",
        "401 667 0:98 / /mnt/backup rw,relatime shared:701 - nfs4 10.0.0.5:/vol rw\n",
        "403 667 0:96 / /media/my\\040disk rw,relatime shared:703 - ext4 /dev/sdb1 rw\n",
        "404 667 0:95 / /opt/appimg rw,relatime shared:704 - fuse squashfuse rw\n",
    );

    #[test]
    fn mountinfo_resolves_the_containing_mount() {
        let ft = |p: &str| mount_fstype_for(Path::new(p), MOUNTINFO);
        // The case that bit us: a NAS mounted via GVFS, which statfs reports as
        // plain "fuse" and so a magic-number check would miss entirely.
        assert_eq!(
            ft("/run/user/1000/gvfs/smb-share:server=192.168.1.10,share=models"),
            Some("fuse.gvfsd-fuse")
        );
        assert_eq!(ft("/mnt/nas/props/helmet"), Some("cifs"));
        assert_eq!(ft("/mnt/backup"), Some("nfs4"));
        assert_eq!(ft("/opt/appimg/x"), Some("fuse"));
        // No specific mount contains it, so it falls through to root.
        assert_eq!(ft("/home/ada/models"), Some("ext4"));
        // Containment is component-wise: /mnt/nasty is not inside /mnt/nas.
        assert_eq!(ft("/mnt/nasty/x"), Some("ext4"));
        // Octal-escaped space in the mount point.
        assert_eq!(ft("/media/my disk/models"), Some("ext4"));
        assert_eq!(ft("relative/path"), None);
    }

    #[test]
    fn only_remote_filesystems_count_as_network() {
        for net in ["cifs", "smb3", "nfs", "nfs4", "fuse.gvfsd-fuse", "fuse.sshfs", "fuse.rclone"] {
            assert!(fstype_is_network(net), "{net} should be treated as network");
        }
        // Bare FUSE is local (AppImage, MTP, ntfs-3g) and must stay watchable.
        for local in ["ext4", "btrfs", "xfs", "tmpfs", "apfs", "fuse", "fuseblk", "fuse.portal"] {
            assert!(!fstype_is_network(local), "{local} should be treated as local");
        }
    }

    #[test]
    fn local_paths_are_not_flagged_as_network() {
        // Exercises the real is_network_path plumbing end to end (canonicalize +
        // read /proc + parse) against a directory that is definitely local.
        assert!(!is_network_path(&std::env::temp_dir()));
    }

    #[test]
    fn fts_query_matches_words_in_any_order() {
        // Same tree as fts_quick_search_finds_files_and_folders: a descriptive
        // ancestor folder ("Batman Helmet") with a generic leaf ("STLs/part1.stl").
        let root = std::env::temp_dir().join(format!("trove_fts_order_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        touch(&root.join("Forge Props/Batman Helmet/STLs/part1.stl"), 64);

        let mut conn = crate::db::open(&root.join("fts.db")).unwrap();
        conn.execute(
            "INSERT INTO libraries (id,name,type,path,status,last) VALUES ('lib','T','local',?1,'idle','')",
            params![root.to_string_lossy()],
        ).unwrap();
        persist_scan(&mut conn, "lib", &root).unwrap();
        rebuild_fts(&conn).unwrap();

        let count = |q: &str| -> i64 {
            conn.query_row("SELECT COUNT(*) FROM search_fts WHERE search_fts MATCH ?1", params![fts_query(q)], |r| r.get(0)).unwrap()
        };
        assert!(count("batman helmet") >= 1, "forward word order should match");
        // The defect: the old implementation quoted the whole query as ONE
        // phrase, which demands the literal contiguous substring "helmet
        // batman" — never present, since the folder is "Batman Helmet". ANDing
        // separately-quoted words fixes this.
        assert!(count("helmet batman") >= 1, "reverse word order should ALSO match (word-order independence)");
        assert_eq!(count("batman helmet"), count("helmet batman"), "order shouldn't change the hit count");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn fts_query_short_words_in_multiword_query() {
        // A word under 3 chars can't be represented by the trigram tokenizer
        // (zero trigrams => a quoted phrase for it matches nothing, ever). A
        // naive AND of it into a multi-word query would zero out every result,
        // so it's dropped instead — the longer word(s) still narrow the match.
        assert_eq!(fts_query("batman ab"), "\"batman\"", "short word dropped, long word kept");
        assert_eq!(fts_query("batman helmet"), "\"batman\" AND \"helmet\"");
        // Every word too short for trigram => no per-word phrase is possible;
        // fall back to quoting the whole trimmed query as one literal substring.
        assert_eq!(fts_query("ab cd"), "\"ab cd\"");
    }

    #[test]
    fn fts_query_punctuation_does_not_break_query_or_inject_syntax() {
        let root = std::env::temp_dir().join(format!("trove_fts_punct_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let conn = crate::db::open(&root.join("fts.db")).unwrap();
        conn.execute(
            "INSERT INTO search_fts (kind, ref_id, text) VALUES ('folder','m1','Cat\"s Cradle Toy')",
            [],
        ).unwrap();

        // A literal `"` in the query must not break MATCH parsing (it's FTS5's
        // own quote-escape char) and must not let column-filter or boolean
        // syntax (":", "OR", "NOT") leak out of its quoted phrase.
        let mut st = conn.prepare("SELECT COUNT(*) FROM search_fts WHERE search_fts MATCH ?1").unwrap();
        for q in ["cat\"s cradle", "bogus_col:cradle", "cradle OR nonexistentxyz"] {
            let n: rusqlite::Result<i64> = st.query_row(params![fts_query(q)], |r| r.get(0));
            assert!(n.is_ok(), "query {q:?} should not error, got {n:?}");
        }
        let n: i64 = st.query_row(params![fts_query("cat\"s cradle")], |r| r.get(0)).unwrap();
        assert!(n >= 1, "quoted embedded punctuation should still match the row");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn fts_rank_orders_by_relevance() {
        // Regression for the silent-cap defect: without ORDER BY rank, LIMIT
        // returns an arbitrary 200 rows in rowid order. Insert a short, exact
        // match LAST (worst rowid order) and a long, padded, weaker match
        // FIRST (best rowid order) — a rowid-ordered query would return the
        // weak match first; a rank-ordered one must not.
        let root = std::env::temp_dir().join(format!("trove_fts_rank_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let conn = crate::db::open(&root.join("fts.db")).unwrap();
        conn.execute(
            "INSERT INTO search_fts (kind, ref_id, text) VALUES
             ('folder','weak','Deeply Nested Container Folder With Many Extra Descriptive Words batman helmet padding padding padding padding'),
             ('folder','strong','Batman Helmet')",
            [],
        ).unwrap();

        let mut st = conn
            .prepare("SELECT ref_id FROM search_fts WHERE search_fts MATCH ?1 ORDER BY rank LIMIT 200")
            .unwrap();
        let ids: Vec<String> = st.query_map(params![fts_query("batman helmet")], |r| r.get(0)).unwrap().filter_map(|x| x.ok()).collect();
        assert_eq!(ids.first().map(String::as_str), Some("strong"),
            "the short, focused match should rank ahead of the long, padded one; got {ids:?}");

        let _ = fs::remove_dir_all(&root);
    }

    // ── search: one ranking, read through `SearchIndex` ──────────────────────

    /// A temp directory removed on drop, so a failing test leaves nothing behind.
    struct TempRoot(PathBuf);

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// A file-backed database with one library rooted in its own temp directory.
    /// `SearchIndex` reads through a second connection, so it can't be in memory.
    fn search_fixture(test: &str) -> (TempRoot, Connection, SearchIndex) {
        let root = TempRoot(std::env::temp_dir().join(format!("trove_{test}_{}", std::process::id())));
        let _ = fs::remove_dir_all(&root.0);
        fs::create_dir_all(&root.0).unwrap();
        let path = root.0.join("search.db");
        let conn = crate::db::open(&path).unwrap();
        conn.execute(
            "INSERT INTO libraries (id,name,type,path,status,last) VALUES ('lib','T','local',?1,'idle','')",
            params![root.0.to_string_lossy()],
        )
        .unwrap();
        (root, conn, SearchIndex::new(path))
    }

    /// A model row whose folder is `folder` under the library root.
    fn add_model(conn: &Connection, root: &TempRoot, id: &str, name: &str, added: &str, folder: &str) {
        conn.execute(
            "INSERT INTO models (id,library_id,name,folder,added) VALUES (?1,'lib',?2,?3,?4)",
            params![id, name, root.0.join(folder).to_string_lossy(), added],
        )
        .unwrap();
    }

    fn add_file(conn: &Connection, model_id: &str, name: &str) -> i64 {
        conn.execute(
            "INSERT INTO files (model_id,name,type,path,is_part) VALUES (?1,?2,'stl',?2,1)",
            params![model_id, name],
        )
        .unwrap();
        conn.last_insert_rowid()
    }

    fn scan_groups(root: &Path, count: usize) -> Vec<GroupedModel> {
        (0..count).map(|n| {
            let dir = root.join(format!("widget-{n:03}"));
            GroupedModel {
                files: vec![ScannedFile { name: "piece.stl".into(), ext: "stl".into(), size: 12, path: dir.join("piece.stl").to_string_lossy().into_owned() }],
                dir, fingerprint: 123,
            }
        }).collect()
    }

    fn scan_id(root: &Path, n: usize) -> String {
        format!("m{:x}", fnv1a(&root.join(format!("widget-{n:03}")).to_string_lossy()))
    }

    fn model_exists(db: &Mutex<Connection>, id: &str) -> bool {
        db.lock().unwrap().query_row("SELECT EXISTS(SELECT 1 FROM models WHERE id=?1)", params![id], |r| r.get(0)).unwrap()
    }

    fn has_pending(db: &Mutex<Connection>) -> bool {
        db.lock().unwrap().query_row("SELECT EXISTS(SELECT 1 FROM settings WHERE key=?1)", params![pending_key("lib")], |r| r.get(0)).unwrap()
    }

    #[test]
    fn flush_batch_sets_pending_marker() {
        let (root, conn, _) = search_fixture("flush_batch_pending");
        let db = Mutex::new(conn);
        let gm = scan_groups(&root.0, 1).pop().unwrap();
        let mut batch = vec![compute_record(&root.0, &gm.dir, gm.fingerprint, gm.files)];
        let counters = Cell::new((0, 0));
        flush_batch(&db, "lib", &mut batch, &counters);
        assert_eq!(counters.get().0, 1);
        assert!(model_exists(&db, &scan_id(&root.0, 0)));
        assert!(has_pending(&db));
    }

    #[test]
    fn phase3_already_cancelled_writes_nothing() {
        let (root, conn, _) = search_fixture("phase3_already_cancelled");
        add_model(&conn, &root, "old", "Old", "", "old");
        let db = Mutex::new(conn);
        let cancel = AtomicBool::new(true);
        let result = index_grouped_models(&db, "lib", &root.0, scan_groups(&root.0, 2), &HashMap::new(), &cancel, |_| panic!("unexpected progress"));
        assert!(result.cancelled);
        assert_eq!(result.changed, 0);
        assert_eq!(result.written, 0);
        assert!(!has_pending(&db));
        assert!(!model_exists(&db, &scan_id(&root.0, 0)));
        assert!(model_exists(&db, "old"));
    }

    #[test]
    fn phase3_cancel_after_batches_keeps_only_written_rows() {
        let (root, conn, _) = search_fixture("phase3_cancel_after_batches");
        add_model(&conn, &root, "old", "Old", "", "old");
        let db = Mutex::new(conn);
        let cancel = AtomicBool::new(false);
        let result = index_grouped_models(&db, "lib", &root.0, scan_groups(&root.0, 120), &HashMap::new(), &cancel, |_| cancel.store(true, Ordering::SeqCst));
        assert!(result.cancelled);
        assert_eq!(result.changed, 80);
        assert_eq!(result.written, 80);
        assert!(has_pending(&db));
        assert!(model_exists(&db, &scan_id(&root.0, 79)));
        assert!(!model_exists(&db, &scan_id(&root.0, 80)));
        assert!(model_exists(&db, "old"));
    }

    #[test]
    fn cancelled_reconcile_keeps_unseen_rows() {
        let (root, conn, _) = search_fixture("cancelled_reconcile");
        add_model(&conn, &root, "old", "Old", "", "old");
        let db = Mutex::new(conn);
        let cancel = AtomicBool::new(true);
        assert_eq!(reconcile_scan(&db, "lib", &HashSet::new(), &cancel).unwrap(), None);
        assert!(model_exists(&db, "old"));
        cancel.store(false, Ordering::SeqCst);
        assert_eq!(reconcile_scan(&db, "lib", &HashSet::new(), &cancel).unwrap(), Some(1));
        assert!(!model_exists(&db, "old"));
    }

    #[test]
    fn scan_finish_writes_status_and_version_only_when_not_cancelled() {
        let (_root, conn, _) = search_fixture("scan_finish_cancel");
        conn.execute("UPDATE libraries SET status='scanning' WHERE id='lib'", []).unwrap();
        conn.execute("INSERT INTO settings (key,value) VALUES ('scan_version:lib','-1')", []).unwrap();
        let db = Mutex::new(conn);
        let cancel = AtomicBool::new(true);
        assert!(!finish_scan_index(&db, "lib", true, &cancel));
        {
            let conn = db.lock().unwrap();
            assert_eq!(conn.query_row("SELECT status FROM libraries WHERE id='lib'", [], |r| r.get::<_, String>(0)).unwrap(), "scanning");
            assert_eq!(conn.query_row("SELECT value FROM settings WHERE key='scan_version:lib'", [], |r| r.get::<_, String>(0)).unwrap(), "-1");
        }
        cancel.store(false, Ordering::SeqCst);
        assert!(finish_scan_index(&db, "lib", true, &cancel));
        let conn = db.lock().unwrap();
        assert_eq!(conn.query_row("SELECT status FROM libraries WHERE id='lib'", [], |r| r.get::<_, String>(0)).unwrap(), "watching");
        assert_eq!(conn.query_row("SELECT value FROM settings WHERE key='scan_version:lib'", [], |r| r.get::<_, String>(0)).unwrap(), SCAN_VERSION.to_string());
    }

    #[test]
    fn scan_finish_keeps_status_when_version_write_fails() {
        let (_root, conn, _) = search_fixture("scan_finish_atomic");
        conn.execute("UPDATE libraries SET status='scanning' WHERE id='lib'", []).unwrap();
        conn.execute_batch("CREATE TRIGGER reject_scan_version BEFORE INSERT ON settings WHEN NEW.key='scan_version:lib' BEGIN SELECT RAISE(ABORT,'no'); END;").unwrap();
        let db = Mutex::new(conn);
        assert!(finish_scan_index(&db, "lib", true, &AtomicBool::new(false)));
        let conn = db.lock().unwrap();
        assert_eq!(conn.query_row("SELECT status FROM libraries WHERE id='lib'", [], |r| r.get::<_, String>(0)).unwrap(), "watching");
        assert_eq!(conn.query_row("SELECT COUNT(*) FROM settings WHERE key='scan_version:lib'", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
    }

    #[test]
    fn scan_finish_keeps_version_when_status_write_fails() {
        let (_root, conn, _) = search_fixture("scan_finish_status_error");
        conn.execute_batch("CREATE TRIGGER reject_status BEFORE UPDATE OF status ON libraries BEGIN SELECT RAISE(ABORT,'no'); END;").unwrap();
        let db = Mutex::new(conn);
        assert!(finish_scan_index(&db, "lib", true, &AtomicBool::new(false)));
        let conn = db.lock().unwrap();
        assert_eq!(conn.query_row("SELECT status FROM libraries WHERE id='lib'", [], |r| r.get::<_, String>(0)).unwrap(), "idle");
        assert_eq!(conn.query_row("SELECT value FROM settings WHERE key='scan_version:lib'", [], |r| r.get::<_, String>(0)).unwrap(), SCAN_VERSION.to_string());
    }

    #[test]
    fn scan_finish_poisoned_lock_is_not_cancellation() {
        let (_root, conn, _) = search_fixture("scan_finish_poison");
        let db = Mutex::new(conn);
        std::thread::scope(|s| { let _ = s.spawn(|| { let _guard = db.lock().unwrap(); panic!("poison"); }).join(); });
        assert!(finish_scan_index(&db, "lib", true, &AtomicBool::new(false)));
    }

    #[test]
    fn flush_batch_rolls_back_if_pending_marker_fails() {
        let (root, conn, _) = search_fixture("flush_marker_atomic");
        conn.execute_batch("CREATE TRIGGER reject_pending BEFORE INSERT ON settings WHEN NEW.key='thumbs_pending:lib' BEGIN SELECT RAISE(ABORT,'no'); END;").unwrap();
        let db = Mutex::new(conn);
        let gm = scan_groups(&root.0, 1).pop().unwrap();
        let mut batch = vec![compute_record(&root.0, &gm.dir, gm.fingerprint, gm.files)];
        let counters = Cell::new((0, 0));
        flush_batch(&db, "lib", &mut batch, &counters);
        assert_eq!(counters.get().0, 0);
        assert!(!model_exists(&db, &scan_id(&root.0, 0)));
        assert!(!has_pending(&db));
    }

    #[test]
    fn phase3_complete_skips_matching_fingerprint_and_counts_changes() {
        let (root, conn, _) = search_fixture("phase3_complete");
        let unchanged = scan_id(&root.0, 0);
        let changed = scan_id(&root.0, 1);
        add_model(&conn, &root, &unchanged, "Keep This Name", "", "widget-000");
        add_model(&conn, &root, &changed, "Replace This Name", "", "widget-001");
        let db = Mutex::new(conn);
        let existing = HashMap::from([(unchanged.clone(), 123), (changed.clone(), 12)]);
        let result = index_grouped_models(&db, "lib", &root.0, scan_groups(&root.0, 3), &existing, &AtomicBool::new(false), |_| {});
        assert!(!result.cancelled);
        assert_eq!(result.changed, 2);
        assert_eq!(result.written, 2);
        assert_eq!(result.seen.len(), 3);
        let conn = db.lock().unwrap();
        let names: Vec<String> = conn.prepare("SELECT name FROM models ORDER BY folder").unwrap().query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect();
        assert_eq!(names, ["Keep This Name", "Widget 001", "Widget 002"]);
    }

    #[test]
    fn search_model_ids_finds_by_file_name_only() {
        let (dir, mut conn, index) = search_fixture("search_model_ids_finds_by_file_name_only");
        // Neither the model's own leaf folder nor any ancestor contains the query
        // word — only the file name does. This is the exact gap the Library
        // screen's client-side substring search can't cover on real (slim) data.
        touch(&dir.0.join("Assorted/Bits/gronkulator.stl"), 64);
        touch(&dir.0.join("Greeble Labs/Koi Flexi/koi_flexi.stl"), 64);
        persist_scan(&mut conn, "lib", &dir.0).unwrap();

        let expected: String = conn
            .query_row("SELECT model_id FROM files WHERE name='gronkulator.stl'", [], |r| r.get(0))
            .unwrap();

        let ids = search_model_ids_ranked(&index, "gronkulator").unwrap();
        assert_eq!(ids, vec![expected], "[file-name] expected the file's owning model, got {ids:?}");
        assert!(search_model_ids_ranked(&index, "ko").unwrap().is_empty(), "[floor] two characters");
        assert!(!search_model_ids_ranked(&index, "koi").unwrap().is_empty(), "[floor/control] three characters");
    }

    #[test]
    fn search_model_ids_dedupes_multiple_file_hits_on_the_same_model() {
        let (dir, mut conn, index) = search_fixture("search_model_ids_dedupes_multiple_file_hits_on_the_same_model");
        // Three files in the SAME model match "dragon" — the model must appear
        // exactly once in the result.
        touch(&dir.0.join("Creatures/Wyrm/dragon_head.stl"), 64);
        touch(&dir.0.join("Creatures/Wyrm/dragon_body.stl"), 64);
        touch(&dir.0.join("Creatures/Wyrm/dragon_tail.stl"), 64);
        let (models, _files) = persist_scan(&mut conn, "lib", &dir.0).unwrap();
        assert_eq!(models, 1, "[dedupe/premise] the files should group into one model");

        let expected: String = conn.query_row("SELECT id FROM models LIMIT 1", [], |r| r.get(0)).unwrap();

        let ids = search_model_ids_ranked(&index, "dragon").unwrap();
        assert_eq!(ids, vec![expected], "[dedupe] expected exactly one id, got {ids:?}");
    }

    #[test]
    fn search_model_ids_preserves_rank_order() {
        let (dir, conn, index) = search_fixture("search_model_ids_preserves_rank_order");
        // Inserted and dated oldest-first from the best match down, so neither
        // newest-first nor last-inserted order gives the answer.
        add_model(&conn, &dir, "exact", "Batman Helmet", "2020-01-01", "one");
        add_model(&conn, &dir, "prefix", "Batman Helmet Stand", "2021-01-01", "two");
        add_model(&conn, &dir, "file", "Desk Stand", "2022-01-01", "three");
        add_file(&conn, "file", "batman_helmet.stl");

        let ids = search_model_ids_ranked(&index, "batman helmet").unwrap();
        assert_eq!(ids, ["exact", "prefix", "file"], "[order] expected best match first");
    }

    #[test]
    fn quick_find_folders_follow_the_model_ranking() {
        let (dir, conn, index) = search_fixture("quick_find_folders_follow_the_model_ranking");
        // Long folder paths make every 'folder' FTS row rank below the short file rows.
        let shelf = "Assorted desk accessories and spare parts kept for later";
        let models = [
            ("gizmo", "Gizmo", "2019-01-01"),
            ("holder", "Gizmo Holder", "2021-01-01"),
            ("big", "Big Gizmo", "2022-01-01"),
            ("alpha", "Widget Alpha", "2023-01-01"),
            ("beta", "Widget Beta", "2024-01-01"),
            ("gamma", "Widget Gamma", "2025-01-01"),
        ];
        for (id, name, added) in models {
            add_model(&conn, &dir, id, name, added, &format!("{shelf}/{name}"));
        }
        for i in 0..250 {
            add_file(&conn, models[1 + i % 5].0, &format!("gizmo_{i}.stl"));
        }
        rebuild_fts(&conn).unwrap();

        let kinds: Vec<String> = conn
            .prepare("SELECT kind FROM search_fts WHERE search_fts MATCH ?1 ORDER BY rank")
            .unwrap()
            .query_map(params![fts_query("gizmo")], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        // The three models with "gizmo" in their own text have folder rows too.
        let files = kinds.iter().filter(|k| *k == "file").count();
        assert_eq!((files, kinds.len() - files), (250, 3), "[folders/rows] premise");
        assert!(
            kinds.iter().take(200).all(|k| k == "file"),
            "[folders/premise] the first 200 rows by rank must hold no folder row"
        );

        let ranked = search_model_ids_ranked(&index, "gizmo").unwrap();
        assert_eq!(ranked.len(), 6, "[folders/matches] {ranked:?}");
        let folders: Vec<String> =
            quick_search_in(&index, "gizmo").unwrap().folders.into_iter().map(|f| f.id).collect();
        assert_eq!(folders.len(), 5, "[folders/five] {folders:?}");
        assert_eq!(folders, ranked[..5], "[folders/ranking]");
        assert_eq!(folders[0], "gizmo", "[folders/exact first]");
    }

    #[test]
    fn quick_folders_keeps_the_first_five_that_exist() {
        let (dir, conn, _index) = search_fixture("quick_folders_keeps_the_first_five_that_exist");
        // The 1st, 3rd and 4th have no row.
        let ids = ["gone-a", "z9", "gone-b", "gone-c", "b2", "y8", "c3", "x7", "d4", "e5"];
        for id in ids.iter().filter(|id| !id.starts_with("gone")) {
            add_model(&conn, &dir, id, id, "", id);
        }
        let gone: i64 = conn
            .query_row("SELECT COUNT(*) FROM models WHERE id LIKE 'gone%'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(gone, 0, "[exist/premise]");

        let found: Vec<String> = quick_folders(&conn, &ids).unwrap().into_iter().map(|f| f.id).collect();
        assert_eq!(found, ["z9", "b2", "y8", "c3", "x7"], "[exist/five]");
    }

    #[test]
    fn quick_file_ids_filters_before_the_limit() {
        let (dir, conn, _index) = search_fixture("quick_file_ids_filters_before_the_limit");
        add_model(&conn, &dir, "one", "Carrier", "", "Carrier");
        let index_row = |kind: &str, ref_id: rusqlite::types::Value, text: &str| {
            conn.execute(
                "INSERT INTO search_fts (kind, ref_id, text) VALUES (?1,?2,?3)",
                params![kind, ref_id, text],
            )
            .unwrap();
        };
        // Long names, so these rank below the short rows added beside them.
        let live_file = |token: &str, i: usize| {
            let name = format!("{token}_for_the_left_hand_side_of_the_workshop_shelf_{i}.stl");
            let id = add_file(&conn, "one", &name);
            index_row("file", id.into(), &name);
            id
        };

        // (a) Eight short folder rows outrank two live file rows.
        let live: Vec<i64> = (0..2).map(|i| live_file("gizmo", i)).collect();
        for i in 0..8 {
            index_row("folder", format!("m{i}").into(), "gizmo");
        }
        let kinds: Vec<String> = conn
            .prepare("SELECT kind FROM search_fts WHERE search_fts MATCH ?1 ORDER BY rank LIMIT 7")
            .unwrap()
            .query_map(params![fts_query("gizmo")], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(kinds, ["folder"; 7], "[files/kind premise]");
        let mut found = quick_file_ids(&conn, "gizmo").unwrap();
        found.sort();
        assert_eq!(found, live, "[files/kind]");

        // (b) 250 file rows whose `files` row is gone outrank seven live ones.
        let live: Vec<i64> = (0..7).map(|i| live_file("widget", i)).collect();
        for i in 0..250i64 {
            index_row("file", (100_000 + i).into(), "widget.stl");
        }
        let top: (i64, i64) = conn
            .query_row(
                "SELECT COUNT(*), COUNT(f.id) FROM (
                     SELECT ref_id FROM search_fts WHERE search_fts MATCH ?1 AND kind='file'
                     ORDER BY rank LIMIT 200) s
                 LEFT JOIN files f ON f.id = s.ref_id",
                params![fts_query("widget")],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(top, (200, 0), "[files/live premise]");
        let mut found = quick_file_ids(&conn, "widget").unwrap();
        found.sort();
        assert_eq!(found, live, "[files/live]");
    }

    #[test]
    fn quick_find_files_stay_literal() {
        let (dir, conn, index) = search_fixture("quick_find_files_stay_literal");
        add_model(&conn, &dir, "helmet", "Batman Helmet", "", "Batman Helmet");
        add_file(&conn, "helmet", "batman_helmet.stl");
        rebuild_fts(&conn).unwrap();

        let file: &[&str] = &["batman_helmet.stl"];
        let folder: &[&str] = &["Batman Helmet"];
        for (case, query, files, folders) in [
            ("typo", "batmn helmet", &[][..], folder),
            ("control", "batman helmet", file, folder),
            // Under three characters: the LIKE path, then the launcher's resting state.
            ("short", "ba", file, folder),
            ("resting", "", file, folder),
        ] {
            let found = quick_search_in(&index, query).unwrap();
            let names: Vec<&str> = found.files.iter().map(|f| f.name.as_str()).collect();
            assert_eq!(names, files, "[literal/{case} files]");
            let names: Vec<&str> = found.folders.iter().map(|f| f.name.as_str()).collect();
            assert_eq!(names, folders, "[literal/{case} folders]");
        }
    }

    #[test]
    fn quick_find_survives_a_failed_file_query() {
        let (dir, conn, index) = search_fixture("quick_find_survives_a_failed_file_query");
        add_model(&conn, &dir, "helmet", "Batman Helmet", "", "Batman Helmet");
        add_file(&conn, "helmet", "batman_helmet.stl");
        rebuild_fts(&conn).unwrap();
        let shape = || quick_search_in(&index, "batman").map(|r| (r.files.len(), r.folders.len()));
        assert_eq!(shape(), Ok((1, 1)), "[survives/control]");

        conn.execute("DROP TABLE search_fts", []).unwrap();
        assert_eq!(shape(), Ok((0, 1)), "[survives/files]");

        conn.execute("DROP TABLE tags", []).unwrap();
        assert!(shape().is_err(), "[survives/request]");
        assert!(quick_folders(&conn, &["helmet"]).is_err(), "[survives/lookup]");

        // Only the file-id query may fail softly: a file it finds whose row can't be read
        // fails the request. The snapshot load doesn't read `path`, so it still succeeds.
        let (dir, conn, index) = search_fixture("quick_find_survives_a_failed_file_query_row");
        add_model(&conn, &dir, "helmet", "Batman Helmet", "", "Batman Helmet");
        let file = add_file(&conn, "helmet", "batman_helmet.stl");
        rebuild_fts(&conn).unwrap();
        conn.execute("UPDATE files SET path = x'ff'", []).unwrap();
        let kind: String = conn
            .query_row("SELECT typeof(path) FROM files WHERE id=?1", params![file], |r| r.get(0))
            .unwrap();
        assert_eq!(kind, "blob", "[survives/file row premise]");
        assert!(index.snapshot().is_ok(), "[survives/file row snapshot]");
        assert_eq!(quick_file_ids(&conn, "batman"), Ok(vec![file]), "[survives/file row id]");
        assert!(quick_search_in(&index, "batman").is_err(), "[survives/file row]");
    }

    #[test]
    fn scan_writes_reach_search_without_a_rebuild_call() {
        let (dir, conn, index) = search_fixture("scan_writes_reach_search_without_a_rebuild_call");
        let db = Mutex::new(conn);
        let found = |q: &str| search_model_ids_ranked(&index, q).unwrap();
        let folder = dir.0.join("Greeble Labs/Gronkulator");
        let record = || {
            let path = folder.join("gronkulator.stl").to_string_lossy().to_string();
            let file = ScannedFile { name: "gronkulator.stl".into(), ext: "stl".into(), size: 1, path };
            compute_record(&dir.0, &folder, 0, vec![file])
        };
        let ModelRecord { id, creator_slug, .. } = record();
        let counters = Cell::new((0, 0));

        assert!(found("gronkulator").is_empty(), "[scan/absent]");
        flush_batch(&db, "lib", &mut vec![record()], &counters);
        assert_eq!(found("gronkulator"), [id.clone()], "[scan/batch]");

        assert!(found("zebramaker").is_empty(), "[scan/rename before]");
        set_name_override(&db.lock().unwrap(), "creator", &creator_slug, "Zebramaker").unwrap();
        assert_eq!(found("zebramaker"), [id.clone()], "[scan/rename]");

        assert_eq!(found("gronkulator"), [id.clone()], "[scan/prune before]");
        let removed = reconcile_removed(&db.lock().unwrap(), "lib", &HashSet::new());
        assert_eq!(removed, Ok(1), "[scan/prune count]");
        assert!(found("gronkulator").is_empty(), "[scan/prune]");

        // Adding the folder again replaces the library row, as `add_library` does.
        db.lock()
            .unwrap()
            .execute(
                "INSERT OR REPLACE INTO libraries (id,name,type,path,status,last) VALUES ('lib','T','local',?1,'scanning','now')",
                params![dir.0.to_string_lossy()],
            )
            .unwrap();
        flush_batch(&db, "lib", &mut vec![record()], &counters);
        assert_eq!(found("gronkulator"), [id.clone()], "[scan/eject before]");
        db.lock().unwrap().execute("DELETE FROM libraries WHERE id=?1", params!["lib"]).unwrap();
        assert!(found("gronkulator").is_empty(), "[scan/eject]");
    }

    #[test]
    fn prune_is_one_commit() {
        let (dir, conn, _index) = search_fixture("prune_is_one_commit");
        for id in ["first", "second", "third"] {
            add_model(&conn, &dir, id, id, "", id);
        }
        // The prune deletes in the order of its own SELECT.
        let order: Vec<String> = conn
            .prepare("SELECT id FROM models WHERE library_id=?1")
            .unwrap()
            .query_map(params!["lib"], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(order, ["first", "second", "third"], "[prune/order]");
        conn.execute_batch(
            "CREATE TRIGGER block_second BEFORE DELETE ON models WHEN OLD.id='second'
             BEGIN SELECT RAISE(ABORT, 'blocked'); END;",
        )
        .unwrap();
        let count = || -> i64 { conn.query_row("SELECT COUNT(*) FROM models", [], |r| r.get(0)).unwrap() };

        let failed = reconcile_removed(&conn, "lib", &HashSet::new());
        assert_eq!(count(), 3, "[prune/all remain]");
        assert!(failed.is_err(), "[prune/error] {failed:?}");

        conn.execute("DROP TRIGGER block_second", []).unwrap();
        assert_eq!(reconcile_removed(&conn, "lib", &HashSet::new()), Ok(3), "[prune/retry]");
        assert_eq!(count(), 0, "[prune/gone]");
    }

    #[test]
    fn fts_rebuild_keeps_old_rows_when_it_fails_half_way() {
        let (dir, conn, _index) = search_fixture("fts_rebuild_keeps_old_rows_when_it_fails_half_way");
        add_model(&conn, &dir, "one", "Carrier", "", "Carrier");
        add_file(&conn, "one", "gizmo.stl");
        rebuild_fts(&conn).unwrap();
        let hits = |q: &str| -> i64 {
            conn.query_row("SELECT COUNT(*) FROM search_fts WHERE search_fts MATCH ?1", params![fts_query(q)], |r| r.get(0))
                .unwrap()
        };
        assert_eq!((hits("gizmo"), hits("widget")), (1, 0), "[fts/seeded]");

        conn.execute("UPDATE files SET name='widget.stl'", []).unwrap();
        // The folder insert, the third statement, reads `tags`.
        conn.execute("DROP TABLE tags", []).unwrap();
        assert!(rebuild_fts_atomic(&conn).is_err(), "[fts/error]");
        assert_eq!(hits("gizmo"), 1, "[fts/old token]");
        assert_eq!(hits("widget"), 0, "[fts/new token]");

        conn.execute_batch("CREATE TABLE tags(model_id TEXT NOT NULL, tag TEXT NOT NULL, UNIQUE(model_id, tag));")
            .unwrap();
        rebuild_fts_atomic(&conn).unwrap();
        assert_eq!((hits("gizmo"), hits("widget")), (0, 1), "[fts/rebuilt]");
    }

    #[test]
    fn lost_thumbs_are_cleared_per_library_without_changing_dimensions_and_become_stl_candidates() {
        let (root, conn, _index) = search_fixture("lost_thumbs");
        let existing = root.0.join("exists.jpg");
        fs::write(&existing, b"image").unwrap();
        let lost = root.0.join("lost.jpg").to_string_lossy().to_string();
        conn.execute("INSERT INTO libraries (id,name,type,path) VALUES ('other','Other','local','other')", []).unwrap();
        for id in ["lost", "existing", "empty"] { add_model(&conn, &root, id, id, "", id); }
        conn.execute("INSERT INTO models (id,library_id,name,folder,thumb) VALUES ('other','other','Other','other',?1)", params![lost]).unwrap();
        conn.execute("UPDATE models SET thumb=?1,dim_w=11,dim_d=22,dim_h=33 WHERE id='lost'", params![lost]).unwrap();
        conn.execute("UPDATE models SET thumb=?1 WHERE id='existing'", params![existing.to_string_lossy()]).unwrap();
        conn.execute("UPDATE models SET thumb='' WHERE id='empty'", []).unwrap();
        add_file(&conn, "lost", "lost.stl");
        let db = Mutex::new(conn);
        assert_eq!(clear_lost_thumbs(&db, "lib"), 1);
        let conn = db.lock().unwrap();
        let row: (Option<String>, i64, i64, i64) = conn.query_row("SELECT thumb,dim_w,dim_d,dim_h FROM models WHERE id='lost'", [], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).unwrap();
        assert_eq!(row, (None, 11, 22, 33));
        for (id, expected) in [("existing", existing.to_string_lossy().to_string()), ("empty", String::new()), ("other", lost)] {
            let thumb: String = conn.query_row("SELECT thumb FROM models WHERE id=?1", params![id], |r| r.get(0)).unwrap();
            assert_eq!(thumb, expected);
        }
        assert_eq!(stl_thumb_candidates(&conn, "lib").unwrap()[0].0, "lost");
        let keys: Vec<String> = conn.prepare("SELECT key FROM settings WHERE key LIKE 'thumbs_pending:%'").unwrap().query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect();
        assert_eq!(keys, vec![pending_key("lib")]);
    }

    #[test]
    fn no_lost_thumbs_leaves_no_pending_marker() {
        let (root, conn, _index) = search_fixture("no_lost_thumbs");
        let existing = root.0.join("exists.jpg");
        fs::write(&existing, b"image").unwrap();
        add_model(&conn, &root, "one", "one", "", "one");
        conn.execute("UPDATE models SET thumb=?1", params![existing.to_string_lossy()]).unwrap();
        let db = Mutex::new(conn);
        assert_eq!(clear_lost_thumbs(&db, "lib"), 0);
        assert_eq!(db.lock().unwrap().query_row("SELECT COUNT(*) FROM settings WHERE key=?1", params![pending_key("lib")], |r| r.get::<_, i64>(0)).unwrap(), 0);
    }

    #[test]
    fn changed_thumb_after_check_is_not_cleared() {
        let (root, conn, _index) = search_fixture("changed_thumb_after_check");
        add_model(&conn, &root, "one", "one", "", "one");
        conn.execute("UPDATE models SET thumb='new' WHERE id='one'", []).unwrap();
        let db = Mutex::new(conn);
        assert_eq!(clear_checked_thumbs(&db, "lib", &[("one".into(), "old".into())]), 0);
        let conn = db.lock().unwrap();
        assert_eq!(conn.query_row("SELECT thumb FROM models WHERE id='one'", [], |r| r.get::<_, String>(0)).unwrap(), "new");
        assert_eq!(conn.query_row("SELECT COUNT(*) FROM settings WHERE key=?1", params![pending_key("lib")], |r| r.get::<_, i64>(0)).unwrap(), 0);
    }

    #[test]
    fn thumb_under_regular_file_is_kept_on_existence_error() {
        let (root, conn, _index) = search_fixture("thumb_check_error");
        let file = root.0.join("not_a_dir");
        fs::write(&file, b"x").unwrap();
        let thumb = file.join("thumb.jpg").to_string_lossy().to_string();
        assert!(Path::new(&thumb).try_exists().is_err());
        add_model(&conn, &root, "one", "one", "", "one");
        conn.execute("UPDATE models SET thumb=?1 WHERE id='one'", params![thumb]).unwrap();
        let db = Mutex::new(conn);
        assert_eq!(clear_lost_thumbs(&db, "lib"), 0);
        assert_eq!(db.lock().unwrap().query_row("SELECT thumb FROM models WHERE id='one'", [], |r| r.get::<_, String>(0)).unwrap(), thumb);
    }

    #[test]
    fn startup_repair_checks_root_only_when_pending_and_not_cancelled() {
        for (pending, cancelled, reachable, expected, calls) in [
            (false, false, true, false, 0), (true, true, true, false, 0),
            (true, false, false, false, 1), (true, false, true, true, 1),
        ] {
            let mut called = 0;
            assert_eq!(should_repair_thumbs(pending, cancelled, || { called += 1; reachable }), expected);
            assert_eq!(called, calls);
        }
    }

    #[test]
    fn watcher_events_are_ordered_against_stop() {
        let flags = ScanFlags::default();
        let base = Instant::now();
        let event = base + std::time::Duration::from_secs(1);
        let stop = base + std::time::Duration::from_secs(2);
        let after = base + std::time::Duration::from_secs(3);
        let WatchDecision::Claimed(first) = flags.watcher_decision("lib", event, true) else { panic!("no-stop event not claimed") };
        assert!(!flags.cancel("lib", Some(stop)));
        assert!(matches!(flags.watcher_decision("lib", after, true), WatchDecision::Retry));
        flags.release("lib", &first);
        assert!(matches!(flags.watcher_decision("lib", event, true), WatchDecision::Drop));
        assert!(matches!(flags.watcher_decision("lib", stop, true), WatchDecision::Drop));
        assert!(matches!(flags.watcher_decision("lib", after, true), WatchDecision::Claimed(_)));
        assert!(matches!(flags.watcher_decision("missing", after, false), WatchDecision::Drop));
    }

    #[test]
    fn stopping_repair_and_replacing_scan_do_not_record_stop() {
        let flags = ScanFlags::default();
        let base = Instant::now();
        let event = base + std::time::Duration::from_secs(1);
        let stop = base + std::time::Duration::from_secs(2);
        let repair = flags.try_claim("lib").unwrap();
        assert!(flags.cancel("lib", Some(stop)));
        flags.release("lib", &repair);
        assert!(matches!(flags.watcher_decision("lib", event, true), WatchDecision::Claimed(_)));
        let replacement = flags.fresh("other");
        let newer = flags.fresh("other");
        assert!(replacement.load(Ordering::SeqCst));
        flags.release("other", &newer);
        assert!(matches!(flags.watcher_decision("other", event, true), WatchDecision::Claimed(_)));
    }

    #[test]
    fn busy_watcher_keeps_latest_event_until_later_stop_discards_it() {
        let flags = ScanFlags::default();
        let base = Instant::now();
        let scan = flags.fresh("lib");
        let mut dirty = HashMap::new();
        crate::watch::remember_event(&mut dirty, "lib".into(), base + std::time::Duration::from_secs(1));
        assert!(matches!(flags.watcher_decision("lib", dirty["lib"], true), WatchDecision::Retry));
        crate::watch::remember_event(&mut dirty, "lib".into(), base + std::time::Duration::from_secs(3));
        crate::watch::remember_event(&mut dirty, "lib".into(), base + std::time::Duration::from_secs(2));
        assert_eq!(dirty["lib"], base + std::time::Duration::from_secs(3));
        assert!(!flags.cancel("lib", Some(base + std::time::Duration::from_secs(4))));
        assert!(matches!(flags.watcher_decision("lib", dirty["lib"], true), WatchDecision::Drop));
        flags.release("lib", &scan);
    }

    #[test]
    fn watcher_claim_is_exclusive_cancellable_and_replaceable() {
        let flags = ScanFlags::default();
        let event = Instant::now();
        let manual = flags.fresh("lib");
        assert!(matches!(flags.watcher_decision("lib", event, true), WatchDecision::Retry));
        assert!(!manual.load(Ordering::SeqCst));
        flags.release("lib", &manual);
        let WatchDecision::Claimed(watcher) = flags.watcher_decision("lib", event, true) else { panic!("not claimed") };
        assert!(!flags.cancel("lib", None));
        assert!(watcher.load(Ordering::SeqCst));
        flags.release("lib", &watcher);
        let WatchDecision::Claimed(watcher) = flags.watcher_decision("lib", event, true) else { panic!("not claimed") };
        let newer = flags.fresh("lib");
        assert!(watcher.load(Ordering::SeqCst));
        flags.release("lib", &watcher);
        assert!(matches!(flags.watcher_decision("lib", event, true), WatchDecision::Retry));
        assert!(!flags.cancel("lib", None));
        assert!(newer.load(Ordering::SeqCst));
        flags.release("lib", &newer);
        assert!(matches!(flags.watcher_decision("lib", event, true), WatchDecision::Claimed(_)));
    }

    #[test]
    fn cancel_reports_only_the_current_repair_flag() {
        let flags = ScanFlags::default();
        assert!(!flags.cancel("lib", None));
        let repair = flags.try_claim("lib").unwrap();
        assert!(flags.cancel("lib", None));
        assert!(repair.load(Ordering::SeqCst));
        flags.release("lib", &repair);
        let scan = flags.fresh("lib");
        assert!(!flags.cancel("lib", None));
        flags.release("lib", &scan);
        let repair = flags.try_claim("lib").unwrap();
        let scan = flags.fresh("lib");
        assert!(repair.load(Ordering::SeqCst));
        assert!(!flags.cancel("lib", None));
        flags.release("lib", &scan);
    }

    #[test]
    fn thumb_root_requires_a_readable_nonempty_directory() {
        let (root, _conn, _index) = search_fixture("thumb_root_reachable");
        let dir = root.0.join("mount");
        assert!(!thumb_root_reachable(&dir));
        fs::create_dir(&dir).unwrap();
        assert!(!thumb_root_reachable(&dir));
        fs::write(dir.join("file"), b"x").unwrap();
        assert!(thumb_root_reachable(&dir));
    }

    #[test]
    fn repair_flag_cannot_replace_existing_and_is_stopped_by_fresh_or_cancel() {
        let flags = ScanFlags::default();
        let first = flags.try_claim("lib").unwrap();
        assert!(flags.try_claim("lib").is_none());
        let second = flags.fresh("lib");
        assert!(first.load(Ordering::SeqCst));
        flags.release("lib", &first);
        assert!(flags.try_claim("lib").is_none());
        flags.release("lib", &second);
        let third = flags.try_claim("lib").unwrap();
        flags.cancel("lib", None);
        assert!(third.load(Ordering::SeqCst));
    }

    #[test]
    fn pending_marker_removed_only_for_complete_reachable_runs() {
        let (_root, conn, _index) = search_fixture("pending_marker_decisions");
        let db = Mutex::new(conn);
        for (cancelled, reachable, saved, expected) in [(true, true, true, 1), (false, false, true, 1), (false, true, false, 1), (false, true, true, 0)] {
            set_thumbs_pending(&db.lock().unwrap(), "lib").unwrap();
            finish_thumbs_pending(&db, "lib", cancelled, reachable, saved);
            let count: i64 = db.lock().unwrap().query_row("SELECT COUNT(*) FROM settings WHERE key=?1", params![pending_key("lib")], |r| r.get(0)).unwrap();
            assert_eq!(count, expected);
        }
    }

    #[test]
    fn stl_render_pass_populates_thumb_and_writes_jpg() {
        // Exercises the same query + render + persist steps the third pass in
        // generate_image_thumbs runs (that pass itself needs a live AppHandle,
        // which none of these tests construct — see the other tests in this
        // module for the same convention).
        let root = std::env::temp_dir().join(format!("trove_stlthumb_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        write_binary_stl(&root.join("Creatures/Wyrm/body.stl"));

        let mut conn = crate::db::open(&root.join("stl.db")).unwrap();
        conn.execute(
            "INSERT INTO libraries (id,name,type,path,status,last) VALUES ('lib','T','local',?1,'idle','')",
            params![root.to_string_lossy()],
        ).unwrap();
        let (models, _files) = persist_scan(&mut conn, "lib", &root).unwrap();
        assert_eq!(models, 1, "expected one model");

        let id: String = conn.query_row("SELECT id FROM models LIMIT 1", [], |r| r.get(0)).unwrap();
        let before: Option<String> = conn
            .query_row("SELECT thumb FROM models WHERE id=?1", params![id], |r| r.get(0))
            .unwrap();
        assert!(before.is_none(), "no thumb before the render pass");

        // Query step (db-locked in the real pass) — must pick the model's STL.
        let candidates = stl_thumb_candidates(&conn, "lib").unwrap();
        assert_eq!(candidates.len(), 1, "one STL candidate, got {candidates:?}");
        assert_eq!(candidates[0].0, id);

        // Render step (NOT db-locked in the real pass).
        let (img, dims) = thumbgen::render_stl_thumb(Path::new(&candidates[0].1), 512, &AtomicBool::new(false))
            .expect("valid binary STL should render");
        assert!(
            dims.w > 0 && dims.d > 0 && dims.h > 0,
            "expected a non-degenerate bbox, got w={} d={} h={}", dims.w, dims.d, dims.h
        );

        let cache = std::env::temp_dir().join(format!("trove_stlthumb_cache_{}", std::process::id()));
        let _ = fs::remove_dir_all(&cache);
        fs::create_dir_all(&cache).unwrap();
        let out = cache.join(format!("{id}.jpg"));
        img.save(&out).unwrap();

        // Persist step (db re-locked only for this UPDATE) — the SAME
        // conditional SQL the real pass uses (index.rs ~1309): the UPDATE
        // only fires while the row still lacks a thumb, so a slow render from
        // a scan that's since been superseded can't clobber a fresher one.
        conn.execute(
            "UPDATE models SET thumb=?2, dim_w=?3, dim_d=?4, dim_h=?5
             WHERE id=?1 AND (thumb IS NULL OR thumb='')",
            params![id, out.to_string_lossy().to_string(), dims.w, dims.d, dims.h],
        ).unwrap();

        let thumb: Option<String> = conn
            .query_row("SELECT thumb FROM models WHERE id=?1", params![id], |r| r.get(0))
            .unwrap();
        assert_eq!(thumb.as_deref(), Some(out.to_string_lossy().as_ref()));
        assert!(out.exists(), "jpg thumbnail should be written to the cache dir");

        // The guard itself: a second render for the same model (e.g. a
        // stale/superseded scan finishing late) must be a no-op once thumb
        // is already set — the row keeps the FIRST value, never the second.
        let other = cache.join(format!("{id}-other.jpg"));
        fs::write(&other, b"not a real jpg, just needs to exist on disk").unwrap();
        conn.execute(
            "UPDATE models SET thumb=?2, dim_w=?3, dim_d=?4, dim_h=?5
             WHERE id=?1 AND (thumb IS NULL OR thumb='')",
            params![id, other.to_string_lossy().to_string(), 999i64, 999i64, 999i64],
        ).unwrap();
        let thumb_after: Option<String> = conn
            .query_row("SELECT thumb FROM models WHERE id=?1", params![id], |r| r.get(0))
            .unwrap();
        assert_eq!(
            thumb_after.as_deref(), Some(out.to_string_lossy().as_ref()),
            "conditional UPDATE must be a no-op once thumb is already set — got {thumb_after:?}"
        );

        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&cache);
    }

    // ── project plates (U7) ──────────────────────────────────────────────────

    fn plate_png(w: u32, h: u32) -> Vec<u8> {
        let img = image::DynamicImage::ImageRgb8(image::RgbImage::from_fn(w, h, |x, y| image::Rgb([(x % 251) as u8, (y % 241) as u8, 90])));
        let mut out = std::io::Cursor::new(Vec::new());
        img.write_to(&mut out, image::ImageFormat::Png).unwrap();
        out.into_inner()
    }

    // A minimal multi-plate slicer project, like Bambu Studio writes: a config naming
    // plate 1, a 64x64 preview for plate 1 and a 600x300 one for plate 2. `pad` adds a
    // stored entry of that many bytes (so the file size can be changed by one byte);
    // `bad_third` adds a plate 3 whose preview is not an image.
    fn write_plate_project(p: &Path, pad: usize, bad_third: bool) {
        use std::io::Write;
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        let mut zip = zip::ZipWriter::new(fs::File::create(p).unwrap());
        let opt = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        let config = r#"<?xml version="1.0" encoding="UTF-8"?>
<config>
  <plate>
    <metadata key="plater_id" value="1"/>
    <metadata key="plater_name" value="01_hull &amp; keel"/>
  </plate>
</config>"#;
        zip.start_file("Metadata/model_settings.config", opt).unwrap();
        zip.write_all(config.as_bytes()).unwrap();
        zip.start_file("Metadata/plate_1.png", opt).unwrap();
        zip.write_all(&plate_png(64, 64)).unwrap();
        zip.start_file("Metadata/plate_2.png", opt).unwrap();
        zip.write_all(&plate_png(600, 300)).unwrap();
        if bad_third {
            zip.start_file("Metadata/plate_3.png", opt).unwrap();
            zip.write_all(b"not a png").unwrap();
        }
        if pad > 0 {
            zip.start_file("Metadata/pad.bin", opt).unwrap();
            zip.write_all(&vec![7u8; pad]).unwrap();
        }
        zip.finish().unwrap();
    }

    fn plate_key_of(p: &Path) -> String {
        let (size, mtime) = plate_signature(p).unwrap();
        plate_cache_key(&p.to_string_lossy(), size, mtime)
    }

    fn set_mtime(p: &Path, t: std::time::SystemTime) {
        fs::File::options().write(true).open(p).unwrap().set_modified(t).unwrap();
    }

    // Flip one byte of the project's padding entry (the file keeps its size and stays a
    // valid archive), then set its mtime.
    fn rewrite_same_size(p: &Path, mtime: std::time::SystemTime) {
        let mut bytes = fs::read(p).unwrap();
        let at = bytes.windows(16).position(|w| w.iter().all(|&b| b == 7)).expect("padding run");
        bytes[at] = 8;
        fs::write(p, &bytes).unwrap();
        set_mtime(p, mtime);
    }

    fn bump_mtime(p: &Path) {
        let m = fs::metadata(p).unwrap().modified().unwrap();
        fs::File::options().write(true).open(p).unwrap().set_modified(m + std::time::Duration::from_secs(3600)).unwrap();
    }

    // (path, size) of everything under `dir`, sorted.
    fn listing(dir: &Path) -> Vec<(PathBuf, u64)> {
        let mut v: Vec<(PathBuf, u64)> = WalkDir::new(dir)
            .into_iter()
            .flatten()
            .map(|e| (e.path().to_path_buf(), e.metadata().map(|m| m.len()).unwrap_or(0)))
            .collect();
        v.sort();
        v
    }

    fn cache_names(cache: &Path) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(cache)
            .map(|rd| rd.flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect())
            .unwrap_or_default();
        v.sort();
        v
    }

    #[test]
    fn plate_cache_key_is_hex_and_changes_with_size_or_mtime() {
        for path in ["/lib/Boat/boat.3mf", "/lib/../x y/ünï cødé 船.3mf", "C:\\lib\\a b.3mf", ""] {
            let k = plate_cache_key(path, 1234, 5678);
            assert!(!k.is_empty() && k.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')), "{path:?} → {k}");
        }
        let p = "/lib/Boat/boat.3mf";
        let k = plate_cache_key(p, 1234, 5678);
        assert_ne!(k, plate_cache_key(p, 1235, 5678), "size is part of the key");
        assert_ne!(k, plate_cache_key(p, 1234, 5679), "mtime is part of the key");
        assert_ne!(k, plate_cache_key("/lib/Boat/other.3mf", 1234, 5678), "path is part of the key");
        assert_ne!(k, format!("{:x}", fnv1a(&format!("{p}|1234|5678"))), "the format tag keeps it apart from the untagged hash");
    }

    #[test]
    fn project_plates_are_read_cached_and_ticked_off() {
        let root = std::env::temp_dir().join(format!("trove_plates_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let lib = root.join("lib");
        let cache = root.join("cache");
        let project = lib.join("Boat/boat.3mf");
        write_plate_project(&project, 0, false);

        let calls = Cell::new(0usize);
        let reader = |p: &Path| {
            calls.set(calls.get() + 1);
            plates::read_3mf_plates(p)
        };
        // Every call must leave the library folder exactly as it was.
        let call = |p: &Path| {
            let before = listing(&lib);
            let r = cached_plates(p, &cache, &reader);
            assert_eq!(before, listing(&lib), "the library is never written to");
            r
        };

        // First read: names from the config, previews as JPEG files in the cache dir.
        let first = call(&project).unwrap();
        assert_eq!(calls.get(), 1);
        assert!(first.project && !first.truncated && !first.previews_skipped);
        assert_eq!(first.plates.len(), 2);
        assert_eq!((first.plates[0].index, first.plates[0].name.as_str()), (1, "01_hull & keel"));
        assert_eq!((first.plates[1].index, first.plates[1].name.as_str()), (2, ""));
        let key = plate_key_of(&project);
        for p in &first.plates {
            let thumb = PathBuf::from(p.thumb.as_ref().expect("thumb"));
            assert_eq!(thumb, cache.join(format!("{key}_{}.jpg", p.index)));
            assert!(thumb.is_file() && !p.printed);
        }
        assert_eq!(image::image_dimensions(first.plates[0].thumb.as_ref().unwrap()).unwrap(), (64, 64));
        let (w, h) = image::image_dimensions(first.plates[1].thumb.as_ref().unwrap()).unwrap();
        assert_eq!((w, h), (512, 256), "the 600x300 preview is downscaled to 512 px");
        assert!(cache_names(&cache).iter().all(|n| !n.contains(".tmp.")), "no temp file left: {:?}", cache_names(&cache));
        assert!(cache.join(format!("{key}.json")).is_file());

        // Second read is a cache hit: the project is intact and the reader is not called.
        assert_eq!(call(&project).unwrap(), first);
        assert_eq!(calls.get(), 1, "second read is served from the cache");

        // A changed size misses; so does a changed mtime at the same size.
        write_plate_project(&project, 1, false);
        call(&project).unwrap();
        assert_eq!(calls.get(), 2, "size change misses");
        let key_before = plate_key_of(&project);
        bump_mtime(&project);
        assert_ne!(key_before, plate_key_of(&project));
        call(&project).unwrap();
        assert_eq!(calls.get(), 3, "mtime change at the same size misses");

        // A file that isn't a slicer project is an error and caches nothing.
        let plain = lib.join("Boat/plain.3mf");
        touch(&plain, 64);
        assert_eq!(call(&plain), Err(plates::PlateError::Other));
        assert_eq!(calls.get(), 4);
        assert!(!cache.join(format!("{}.json", plate_key_of(&plain))).exists());

        // A file that is gone is `Missing`, found by the stat (no `(0,0)` key, no reader call).
        let gone = lib.join("Boat/gone.3mf");
        assert_eq!(call(&gone), Err(plates::PlateError::Missing));
        assert_eq!(calls.get(), 4, "a missing file never reaches the reader");

        // The command body: index check, error strings, printed overlay.
        let conn = crate::db::open(&root.join("test.db")).unwrap();
        conn.execute("INSERT INTO libraries (id,name,type,path,status,last) VALUES ('lib','T','local','/x','idle','')", []).unwrap();
        conn.execute("INSERT INTO models (id,library_id,name,folder) VALUES ('m1','lib','Boat','/x/Boat')", []).unwrap();
        let path = project.to_string_lossy().to_string();
        for p in [&project, &plain, &gone] {
            conn.execute(
                "INSERT INTO files (model_id,name,type,path) VALUES ('m1','f','3mf',?1)",
                params![p.to_string_lossy().to_string()],
            )
            .unwrap();
        }
        assert!(require_indexed_file(&conn, &path).is_ok());
        assert_eq!(require_indexed_file(&conn, "/elsewhere/boat.3mf"), Err("That file isn't in the index.".to_string()));
        let db = Db(Mutex::new(conn));
        assert_eq!(
            load_plates(&db, &cache, "/elsewhere/boat.3mf", &reader).unwrap_err(),
            "That file isn't in the index."
        );
        assert_eq!(
            load_plates(&db, &cache, &gone.to_string_lossy(), &reader).unwrap_err(),
            "That file is no longer on disk."
        );
        assert_eq!(
            load_plates(&db, &cache, &plain.to_string_lossy(), &reader).unwrap_err(),
            "Couldn't read this project's plates."
        );

        // Ticking plates off persists per (file, plate), is idempotent and can be undone.
        {
            let conn = db.0.lock().unwrap();
            write_plate_printed(&conn, &path, 2, true).unwrap();
            write_plate_printed(&conn, &path, 2, true).unwrap();
            assert_eq!(printed_plates(&conn, &path), HashSet::from([2]));
            assert!(printed_plates(&conn, "/elsewhere/boat.3mf").is_empty());
        }
        let loaded = load_plates(&db, &cache, &path, &reader).unwrap();
        assert_eq!(loaded.plates.iter().map(|p| p.printed).collect::<Vec<_>>(), vec![false, true]);
        let cached_again = cached_plates(&project, &cache, &reader).unwrap();
        assert!(cached_again.plates.iter().all(|p| !p.printed), "the cache never stores the tick");
        {
            let conn = db.0.lock().unwrap();
            write_plate_printed(&conn, &path, 2, false).unwrap();
            assert!(printed_plates(&conn, &path).is_empty());
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn plate_cache_never_stores_a_failed_or_stale_write() {
        let root = std::env::temp_dir().join(format!("trove_plates_w_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let lib = root.join("lib");
        let cache = root.join("cache");
        let calls = Cell::new(0usize);
        let reader = |p: &Path| {
            calls.set(calls.get() + 1);
            plates::read_3mf_plates(p)
        };
        let json_of = |p: &Path| cache.join(format!("{}.json", plate_key_of(p)));
        let no_temp = || assert!(cache_names(&cache).iter().all(|n| !n.contains(".tmp.")), "{:?}", cache_names(&cache));

        // (a) A write error: the first preview's final path is a non-empty directory, so
        // the rename fails. The result still comes back, that plate without a thumb.
        let a = lib.join("a/a.3mf");
        write_plate_project(&a, 0, false);
        let blocker = cache.join(format!("{}_1.jpg", plate_key_of(&a)));
        fs::create_dir_all(&blocker).unwrap();
        fs::write(blocker.join("keep"), b"x").unwrap();
        let r = cached_plates(&a, &cache, &reader).unwrap();
        assert_eq!(calls.get(), 1);
        assert!(r.plates[0].thumb.is_none(), "the plate whose write failed has no thumb");
        assert!(r.plates[1].thumb.as_ref().is_some_and(|t| Path::new(t).is_file()));
        assert!(!json_of(&a).exists(), "a write error is never cached");
        no_temp();
        cached_plates(&a, &cache, &reader).unwrap();
        assert_eq!(calls.get(), 2, "not cached, so the next call reads again");
        // Once the obstacle is gone the same project caches normally.
        fs::remove_dir_all(&blocker).unwrap();
        let ok = cached_plates(&a, &cache, &reader).unwrap();
        assert_eq!(calls.get(), 3);
        assert!(ok.plates.iter().all(|p| p.thumb.is_some()) && json_of(&a).is_file());
        assert_eq!(cached_plates(&a, &cache, &reader).unwrap(), ok);
        assert_eq!(calls.get(), 3);
        no_temp();

        // (b) The project changes while it is read (size, then mtime only): the result is
        // returned with no previews, and nothing at all is written under the old key.
        let b = lib.join("b/b.3mf");
        write_plate_project(&b, 0, false);
        let key_b = plate_key_of(&b);
        let keyed = |key: &str| cache_names(&cache).into_iter().filter(|n| n.starts_with(key)).collect::<Vec<_>>();
        let grow = |p: &Path| {
            calls.set(calls.get() + 1);
            let r = plates::read_3mf_plates(p);
            use std::io::Write;
            fs::OpenOptions::new().append(true).open(p).unwrap().write_all(b"\0").unwrap();
            r
        };
        let changed = cached_plates(&b, &cache, &grow).unwrap();
        assert!(changed.project && changed.plates.len() == 2);
        assert!(changed.plates.iter().all(|p| p.thumb.is_none()), "changed mid-read: no previews");
        assert!(keyed(&key_b).is_empty(), "size changed mid-read: nothing written: {:?}", keyed(&key_b));
        let before = calls.get();
        let _ = cached_plates(&b, &cache, &reader);
        assert_eq!(calls.get(), before + 1);
        let b2 = lib.join("b2/b2.3mf");
        write_plate_project(&b2, 0, false);
        let key_b2 = plate_key_of(&b2);
        let touch_later = |p: &Path| {
            calls.set(calls.get() + 1);
            let r = plates::read_3mf_plates(p);
            bump_mtime(p);
            r
        };
        let touched = cached_plates(&b2, &cache, &touch_later).unwrap();
        assert!(touched.project && touched.plates.iter().all(|p| p.thumb.is_none()));
        assert!(keyed(&key_b2).is_empty(), "mtime changed mid-read: nothing written: {:?}", keyed(&key_b2));
        no_temp();

        // (b') Same size, same wall-clock second, different subsecond mtime: still a change,
        // both mid-read and between two calls.
        let t0 = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        let e = lib.join("e/e.3mf");
        write_plate_project(&e, 16, false);
        set_mtime(&e, t0 + std::time::Duration::from_millis(100));
        let key_e = plate_key_of(&e);
        let rewrite_mid_read = |p: &Path| {
            calls.set(calls.get() + 1);
            let r = plates::read_3mf_plates(p);
            rewrite_same_size(p, t0 + std::time::Duration::from_millis(900));
            r
        };
        let size_before = fs::metadata(&e).unwrap().len();
        let r = cached_plates(&e, &cache, &rewrite_mid_read).unwrap();
        assert_eq!(fs::metadata(&e).unwrap().len(), size_before, "the rewrite kept the size");
        assert_ne!(plate_key_of(&e), key_e, "a subsecond mtime change changes the key");
        assert!(r.plates.iter().all(|p| p.thumb.is_none()));
        assert!(keyed(&key_e).is_empty(), "same-size same-second rewrite mid-read: nothing written");
        let f = lib.join("f/f.3mf");
        write_plate_project(&f, 16, false);
        set_mtime(&f, t0 + std::time::Duration::from_millis(100));
        cached_plates(&f, &cache, &reader).unwrap();
        let n = calls.get();
        cached_plates(&f, &cache, &reader).unwrap();
        assert_eq!(calls.get(), n, "unchanged file is a hit");
        rewrite_same_size(&f, t0 + std::time::Duration::from_millis(900));
        cached_plates(&f, &cache, &reader).unwrap();
        assert_eq!(calls.get(), n + 1, "same-size same-second rewrite is not served from the cache");
        no_temp();

        // (c) A cached success whose thumbnail was deleted is a miss, and is rewritten.
        let c = lib.join("c/c.3mf");
        write_plate_project(&c, 0, false);
        let first = cached_plates(&c, &cache, &reader).unwrap();
        let n = calls.get();
        let second_thumb = PathBuf::from(first.plates[1].thumb.clone().unwrap());
        fs::remove_file(&second_thumb).unwrap();
        let again = cached_plates(&c, &cache, &reader).unwrap();
        assert_eq!(calls.get(), n + 1, "a missing thumbnail makes the hit a miss");
        assert!(second_thumb.is_file() && again.plates[1].thumb.is_some());
        cached_plates(&c, &cache, &reader).unwrap();
        assert_eq!(calls.get(), n + 1, "and the rewrite caches again");

        // (d) A preview that is not an image is a stable outcome: `thumb: None`, cached.
        let d = lib.join("d/d.3mf");
        write_plate_project(&d, 0, true);
        let n = calls.get();
        let r = cached_plates(&d, &cache, &reader).unwrap();
        assert_eq!(r.plates.len(), 3);
        assert!(r.plates[0].thumb.is_some() && r.plates[1].thumb.is_some() && r.plates[2].thumb.is_none());
        assert!(json_of(&d).is_file());
        assert_eq!(cached_plates(&d, &cache, &reader).unwrap(), r);
        assert_eq!(calls.get(), n + 1, "undecodable preview is cached, not re-read");
        no_temp();

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn plate_writes_validate_their_input() {
        let root = std::env::temp_dir().join(format!("trove_plate_in_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let conn = crate::db::open(&root.join("t.db")).unwrap();
        conn.execute("INSERT INTO libraries (id,name,type,path,status,last) VALUES ('lib','T','local','/x','idle','')", []).unwrap();
        conn.execute("INSERT INTO models (id,library_id,name,folder) VALUES ('m1','lib','Boat','/x/Boat')", []).unwrap();
        for p in ["/x/Boat/boat.3mf", "/x/Boat/UPPER.3MF", "/x/Boat/boat.stl", "/x/Boat/boat.3mf.txt"] {
            conn.execute("INSERT INTO files (model_id,name,type,path) VALUES ('m1','f','x',?1)", params![p]).unwrap();
        }
        assert_eq!(check_plate_write(&conn, "/x/Boat/boat.3mf", 1), Ok(()));
        assert_eq!(check_plate_write(&conn, "/x/Boat/UPPER.3MF", 3), Ok(()), "extension check ignores case");
        assert_eq!(check_plate_write(&conn, "/x/Boat/boat.3mf", 0), Err("Plates are numbered from 1.".to_string()));
        for p in ["/x/Boat/boat.stl", "/x/Boat/boat.3mf.txt"] {
            assert_eq!(check_plate_write(&conn, p, 1), Err("That file isn't a 3MF project.".to_string()), "{p}");
        }
        assert_eq!(check_plate_write(&conn, "/x/Boat/other.3mf", 1), Err("That file isn't in the index.".to_string()));
        drop(conn);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn reserved_keys_refused() {
        let root = std::env::temp_dir().join(format!("trove_test_reserved_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let conn = crate::db::open(&root.join("test.db")).unwrap();
        for key in ["slicer_app", "cad_program", "slicer_program"] {
            assert_eq!(
                write_setting_checked(&conn, key, "/evil/program"),
                Err("This setting is managed by Trove.".to_string()),
                "{key}"
            );
            assert_eq!(read_setting(&conn, key), Ok(None), "{key} must stay unwritten");
        }
        // Other keys, including quickfind's, still go through the generic setter.
        assert!(write_setting_checked(&conn, "quickfind_shortcut", "Alt+Space").is_ok());
        assert_eq!(read_setting(&conn, "quickfind_shortcut"), Ok(Some("Alt+Space".to_string())));
        // The owning commands use the unguarded writer.
        assert!(write_setting(&conn, "slicer_app", "orca").is_ok());
        assert_eq!(read_setting(&conn, "slicer_app"), Ok(Some("orca".to_string())));
        let _ = fs::remove_dir_all(&root);
    }
}
