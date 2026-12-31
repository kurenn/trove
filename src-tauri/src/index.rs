// Filesystem indexer: walk a mounted folder, group printable files into model
// folders, persist to SQLite, and assemble the Dataset the frontend consumes.

use crate::db::Db;
use crate::model::*;
use crate::plates;
use crate::search_index::SearchIndex;
use crate::thumbgen;
use rusqlite::types::ValueRef;
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use std::cell::Cell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Instant, UNIX_EPOCH};
use tauri::{Emitter, Manager, State};
use walkdir::WalkDir;

/// Per-library cancellation flags so a scan can be stopped (e.g. on eject) and
/// so a new scan supersedes an in-flight one for the same library. One job holds a
/// library at a time. Its flag is set when it is stopped or replaced, and the job
/// rechecks it inside the database lock before each write (`lock_for_write`), except
/// the search rebuild.
/// The map lock is never held while waiting for the database.
#[derive(Default)]
pub struct ScanFlags(Mutex<HashMap<String, (Arc<AtomicBool>, Claim)>>, Mutex<HashMap<String, Instant>>);

/// What holds a library.
#[derive(Clone, Copy, PartialEq)]
enum Claim {
    /// A scan, asked for by the user or by the folder watcher.
    Ordinary,
    /// A picture repair, which gives way to an edit.
    Repair,
    /// A change to how a library is grouped, which keeps scans and other edits out.
    Edit,
}

pub(crate) enum WatchDecision { Claimed(Arc<AtomicBool>), Retry, Drop }

/// Releases a claim when dropped, so that no exit, a panic included, leaves the library
/// claimed. A claim that was replaced is left to its successor.
struct Release<'a> {
    flags: &'a ScanFlags,
    id: &'a str,
    flag: Arc<AtomicBool>,
}

impl Drop for Release<'_> {
    fn drop(&mut self) {
        self.flags.release(self.id, &self.flag);
    }
}

/// Closes a picture repair's progress indicator if the repair unwinds while it is open,
/// with the totals the repair started with. It is declared after the repair's `Release`,
/// so it is dropped first, while the claim is still there for `events` to check.
struct CloseOnUnwind<'a> {
    events: &'a dyn Fn(ScanEvent),
    id: &'a str,
    totals: (u32, u32),
    open: bool,
}

impl Drop for CloseOnUnwind<'_> {
    fn drop(&mut self) {
        if self.open {
            let (models, files) = self.totals;
            // A panic that escaped from here, during another, would abort the app.
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                emit_progress(self.events, self.id, models, files, true, false, "done", 0)
            }));
        }
    }
}

/// Why a library can't be changed right now.
#[derive(Clone, Copy, Debug, PartialEq)]
enum EditRefusal { Scanning, Editing }

impl EditRefusal {
    fn message(&self) -> &'static str {
        match self {
            EditRefusal::Scanning => "Trove is scanning this library. Try again when it finishes, or stop the scan first.",
            EditRefusal::Editing => "Trove is already changing this library. Try again when it finishes.",
        }
    }
}

impl ScanFlags {
    /// Claim a library for an edit. A scan or another edit keeps it; a picture repair is
    /// stopped and replaced, and `events` closes its progress indicator for it.
    fn claim_edit(&self, id: &str, events: &dyn Fn(ScanEvent)) -> Result<Arc<AtomicBool>, EditRefusal> {
        let mut map = self.0.lock().unwrap();
        match map.get(id) {
            Some((_, Claim::Ordinary)) => return Err(EditRefusal::Scanning),
            Some((_, Claim::Edit)) => return Err(EditRefusal::Editing),
            Some((repair, Claim::Repair)) => {
                repair.store(true, Ordering::SeqCst);
                // Under the map lock, so that no progress of the repair can follow it.
                emit_progress(events, id, 0, 0, true, false, "previews", 0);
            }
            None => {}
        }
        let flag = Arc::new(AtomicBool::new(false));
        map.insert(id.to_string(), (flag.clone(), Claim::Edit));
        Ok(flag)
    }
    /// Run `publish` only while `flag` is still the claim on `id`. Nothing can replace the
    /// job while it runs; a stopped job that was not replaced still publishes.
    fn while_current(&self, id: &str, flag: &Arc<AtomicBool>, publish: impl FnOnce()) {
        let map = self.claims_after_panic();
        if map.get(id).map_or(false, |(current, _)| Arc::ptr_eq(current, flag)) {
            publish();
        }
    }
    /// Cancel any running scan for `id` and hand back a fresh flag for a new one.
    fn fresh(&self, id: &str) -> Arc<AtomicBool> {
        let mut map = self.0.lock().unwrap();
        if let Some((old, _)) = map.get(id) {
            old.store(true, Ordering::SeqCst);
        }
        let flag = Arc::new(AtomicBool::new(false));
        map.insert(id.to_string(), (flag.clone(), Claim::Ordinary));
        flag
    }
    /// Claim an idle library for a picture repair, without superseding anything.
    fn try_claim(&self, id: &str) -> Option<Arc<AtomicBool>> {
        self.claim_idle(id, Claim::Repair)
    }
    /// Compare the Stop time and claim under the same active-map lock as Stop.
    pub(crate) fn watcher_decision(&self, id: &str, event: Instant, exists: bool) -> WatchDecision {
        let mut map = self.0.lock().unwrap();
        if !exists || self.1.lock().unwrap().get(id).map_or(false, |stop| event <= *stop) { return WatchDecision::Drop; }
        if map.contains_key(id) { return WatchDecision::Retry; }
        let flag = Arc::new(AtomicBool::new(false));
        map.insert(id.to_string(), (flag.clone(), Claim::Ordinary));
        WatchDecision::Claimed(flag)
    }
    fn claim_idle(&self, id: &str, claim: Claim) -> Option<Arc<AtomicBool>> {
        let mut map = self.0.lock().unwrap();
        if map.contains_key(id) { return None; }
        let flag = Arc::new(AtomicBool::new(false));
        map.insert(id.to_string(), (flag.clone(), claim));
        Some(flag)
    }
    pub(crate) fn release(&self, id: &str, flag: &Arc<AtomicBool>) {
        let mut map = self.claims_after_panic();
        if map.get(id).map_or(false, |(current, _)| Arc::ptr_eq(current, flag)) {
            map.remove(id);
        }
    }
    /// The claim map, even after a panic while it was held: each change to it is a single
    /// insert or remove, so it is never left half made. For what also runs while a panic
    /// unwinds, where a second one would abort the app.
    fn claims_after_panic(&self) -> MutexGuard<'_, HashMap<String, (Arc<AtomicBool>, Claim)>> {
        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    /// Stop whatever holds `id`. Only a scan records `stop`, which makes the watcher drop
    /// earlier events. True when the holder was not a scan.
    fn cancel(&self, id: &str, stop: Option<Instant>) -> bool {
        let map = self.0.lock().unwrap();
        if let Some((f, claim)) = map.get(id) {
            f.store(true, Ordering::SeqCst);
            if let (Claim::Ordinary, Some(time)) = (*claim, stop) {
                self.1.lock().unwrap().entry(id.to_string()).and_modify(|old| *old = (*old).max(time)).or_insert(time);
            }
            *claim != Claim::Ordinary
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

/// What a scan or a picture repair tells the window. They take the sink as an argument,
/// so that they run without one.
enum ScanEvent {
    Progress(ScanProgress),
    DatasetChanged,
}

fn app_events(app: &tauri::AppHandle) -> impl Fn(ScanEvent) + '_ {
    move |event| match event {
        ScanEvent::Progress(progress) => { let _ = app.emit("scan-progress", progress); }
        ScanEvent::DatasetChanged => { let _ = app.emit("dataset-changed", ()); }
    }
}

fn emit_progress(events: &dyn Fn(ScanEvent), lib_id: &str, models: u32, files: u32, done: bool, cancelled: bool, phase: &str, changed: u32) {
    events(ScanEvent::Progress(
        ScanProgress { lib_id: lib_id.to_string(), models, files, done, cancelled, phase: phase.to_string(), changed },
    ));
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
    try_mtime_secs(p).unwrap_or(0)
}

/// When `path` last changed, in whole seconds; an error if the filesystem won't say.
fn try_mtime_secs(p: &Path) -> std::io::Result<i64> {
    let modified = std::fs::metadata(p)?.modified()?;
    Ok(modified.duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0))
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

/// The record of a folder model. See `compute_keyed_record`.
fn compute_record(root: &Path, dir: &Path, mtime: i64, files: Vec<ScannedFile>) -> ModelRecord {
    compute_keyed_record(root, ModelKey { dir, stem: None }, mtime, files)
}

/// Compute a model record for a folder model or a file model (pure CPU/FS read; no DB).
/// `mtime` is the folder's modification time (epoch secs) — used both for the
/// "added" date and as the incremental-rescan change fingerprint.
fn compute_keyed_record(root: &Path, key: ModelKey<'_>, mtime: i64, files: Vec<ScannedFile>) -> ModelRecord {
    let dir = key.dir;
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
    // A file model is named by its stem, as one more segment that is never dropped.
    named.extend(key.stem);

    let (creator_name, collection_name, model_name) = match named.len() {
        0 => ("Uncategorized".to_string(), String::new(), prettify(&file_name(root))),
        1 => ("Uncategorized".to_string(), String::new(), prettify(named[0])),
        2 => (prettify(named[0]), String::new(), prettify(named[1])),
        _ => (prettify(named[0]), prettify(named[1]), prettify(named[named.len() - 1])),
    };

    let folder = dir.to_string_lossy().to_string();
    let model_id = key.id();
    // File models share their folder, so their looks come from their own id.
    let look = if key.stem.is_some() { &model_id } else { &folder };
    let (geometry, color) = (geometry_for(look), color_for(look));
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
        geometry,
        color,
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

/// Insert one computed record (call inside a transaction). A scan lets a tag that
/// can't be written go; `insert_record_strict` fails instead.
fn insert_record(conn: &Connection, lib_id: &str, rec: &ModelRecord) -> rusqlite::Result<()> {
    insert_rows(conn, lib_id, rec, false)
}

/// `insert_record` for a change that must be all or nothing: every error is returned.
fn insert_record_strict(conn: &Connection, lib_id: &str, rec: &ModelRecord) -> rusqlite::Result<()> {
    insert_rows(conn, lib_id, rec, true)
}

fn insert_rows(conn: &Connection, lib_id: &str, rec: &ModelRecord, strict: bool) -> rusqlite::Result<()> {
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
        let tag = conn.execute("INSERT OR IGNORE INTO tags (model_id, tag) VALUES (?1,?2)", params![rec.id, t]);
        if strict {
            tag?;
        }
    }
    Ok(())
}

/// Synchronous full scan into the given connection. Deletes the library's old
/// models first, then inserts the newly grouped models in one transaction.
/// Walks with `collect_tree`, like the live scanner, but groups with
/// `group_models`, which applies no split choices. Used by tests; the live app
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

/// The database writes a job makes while another job may take its work over.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Publish { Rows, LostThumbs, Pending, PendingDone, ImageThumb, EmbeddedThumb, StlThumb, Edit }

/// Lock the database for one of those writes, unless the job has lost its work by the
/// time it holds the lock. A job that writes first is overwritten by its replacement, and
/// one that comes second sees that it was replaced.
fn lock_for_write<'a>(db: &'a Mutex<Connection>, cancel: &AtomicBool, _write: Publish) -> Option<MutexGuard<'a, Connection>> {
    #[cfg(test)]
    tests::before_write(_write);
    let conn = db.lock().ok()?;
    (!cancel.load(Ordering::SeqCst)).then_some(conn)
}

/// Upsert a batch of changed/new records in one short transaction (lock released
/// after). DELETE-by-id first so a changed model fully replaces its prior rows
/// (files/tags cascade); for a new model the delete is a harmless no-op.
fn flush_batch(db: &Mutex<Connection>, lib_id: &str, batch: &mut Vec<ModelRecord>, counters: &Cell<(u32, u32)>, cancel: &AtomicBool) {
    if batch.is_empty() {
        return;
    }
    if let Some(mut conn) = lock_for_write(db, cancel, Publish::Rows) {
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

/// What a walk couldn't read. Empty when nothing it came across failed to read.
#[derive(Debug, Default)]
struct WalkReport {
    /// Paths below the root that the walk had the name of and then couldn't read: a folder
    /// whose listing failed, or an entry whose details couldn't be read. One that is gone
    /// by then is here too, because a drive that drops out looks the same. A path can
    /// appear twice.
    unreadable: Vec<PathBuf>,
    /// Failures that no such path stands for: the root itself, a listing that broke off
    /// without naming an entry, the time of a folder that holds files.
    errors: Vec<WalkError>,
}

#[derive(Debug, PartialEq)]
struct WalkError {
    path: Option<PathBuf>,
    kind: std::io::ErrorKind,
}

impl WalkReport {
    /// Record a failure to read `path` while walking `root`. Below the root every kind
    /// counts, "not found" included: the walk had the path's name, so only a comparison
    /// with what is indexed can tell whether anything is missing.
    fn note(&mut self, root: &Path, path: Option<&Path>, kind: std::io::ErrorKind) {
        match path {
            Some(path) if path != root => self.unreadable.push(path.to_path_buf()),
            _ => self.errors.push(WalkError { path: path.map(Path::to_path_buf), kind }),
        }
    }
}

fn walk_error_kind(error: &jwalk::Error) -> std::io::ErrorKind {
    error.io_error().map_or(std::io::ErrorKind::Other, |e| e.kind())
}

/// The time of a folder that holds files, as the walk reads it.
fn walked_mtime(dir: &Path) -> std::io::Result<i64> {
    #[cfg(test)]
    if tests::untimed(dir) {
        return Err(std::io::ErrorKind::PermissionDenied.into());
    }
    try_mtime_secs(dir)
}

/// PARALLEL tree collector: walk `root`, emitting (dir, loose-files, dir-mtime) for
/// every directory that holds at least one file. Used by the two-phase grouping
/// scan (collect the whole tree → group into models), so a model whose printables
/// live in nested subfolders is recognized as ONE model rather than fragmenting.
/// Whatever fails to read, something gone since it was listed included, is left out of the
/// walk, or given a time of zero, and reported.
fn collect_tree(
    root: &Path,
    cancel: Arc<AtomicBool>,
    threads: usize,
    on_dir: Arc<dyn Fn(PathBuf, Vec<ScannedFile>, i64) + Send + Sync>,
) -> WalkReport {
    let cancel_cl = cancel.clone();
    let report = Arc::new(Mutex::new(WalkReport::default()));
    let (report_cl, root_cl) = (report.clone(), root.to_path_buf());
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
                #[cfg(test)]
                tests::before_details(&dirent.path());
                let md = match dirent.metadata() {
                    Ok(m) => m,
                    Err(e) => {
                        report_cl.lock().unwrap().note(&root_cl, Some(&dirent.path()), walk_error_kind(&e));
                        continue;
                    }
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
                let mtime = walked_mtime(dir_path).unwrap_or_else(|e| {
                    let error = WalkError { path: Some(dir_path.to_path_buf()), kind: e.kind() };
                    report_cl.lock().unwrap().errors.push(error);
                    0
                });
                on_dir(dir_path.to_path_buf(), files, mtime);
            }
            #[cfg(test)]
            tests::after_listing(dir_path);
        });
    for item in walk {
        if cancel.load(Ordering::SeqCst) {
            break;
        }
        match item {
            Ok(entry) => {
                if let Some(e) = &entry.read_children_error {
                    report.lock().unwrap().note(root, Some(&entry.path()), walk_error_kind(e));
                } else if entry.depth == 0 && entry.read_children_path.is_none() {
                    // The root is not a folder.
                    report.lock().unwrap().note(root, Some(root), std::io::ErrorKind::Other);
                }
            }
            Err(e) => report.lock().unwrap().note(root, e.path(), walk_error_kind(&e)),
        }
    }
    let report = std::mem::take(&mut *report.lock().unwrap());
    report
}

/// What a model is identified by: the folder it is listed from and, for a file model of a
/// split folder, the exact stem its files share. A scan's seen/skip check and the stored
/// record both take the id from here.
#[derive(Clone, Copy)]
struct ModelKey<'a> {
    dir: &'a Path,
    stem: Option<&'a str>,
}

impl ModelKey<'_> {
    fn id(&self) -> String {
        let folder = self.dir.to_string_lossy();
        match self.stem {
            None => format!("m{:x}", fnv1a(&folder)),
            // A NUL can't be part of a path, so no folder's id comes from the same input.
            Some(stem) => format!("f{:x}", fnv1a(&format!("{folder}\0{stem}"))),
        }
    }
}

/// A grouped model and, when it is a file model, its stem.
struct SplitModel {
    model: GroupedModel,
    stem: Option<String>,
}

impl SplitModel {
    fn key(&self) -> ModelKey<'_> {
        ModelKey { dir: &self.model.dir, stem: self.stem.as_deref() }
    }
}

impl From<GroupedModel> for SplitModel {
    fn from(model: GroupedModel) -> Self {
        SplitModel { model, stem: None }
    }
}

/// How a split choice names a folder: its components below the library root joined by
/// `/`, so `""` is the root itself. `None` for a folder outside the root or with a name
/// that isn't UTF-8.
fn choice_key(library_root: &Path, dir: &Path) -> Option<String> {
    let rel = dir.strip_prefix(library_root).ok()?;
    let parts: Option<Vec<&str>> = rel.components().map(|c| c.as_os_str().to_str()).collect();
    parts.map(|p| p.join("/"))
}

/// Group collected directories into models. A directory is a **model root** when it
/// directly holds loose media (a printable OR an image); a directory of only
/// subfolders is a container (creator/tier/category) whose children are models in
/// their own right. Every directory's files are attributed to its nearest
/// ancestor-or-self model root, so a model absorbs its whole subtree (nested STL
/// folders → parts, any image → preview). Models with no printable are dropped.
///
/// A folder named in `choices` is never a model root, so its subfolders group by the
/// same rule and its own loose files become one file model per stem. Below another
/// model root the choice has no effect: that model keeps everything.
fn group_split(
    library_root: &Path,
    dirs: &BTreeMap<PathBuf, (Vec<ScannedFile>, i64)>,
    choices: &HashSet<String>,
) -> Vec<SplitModel> {
    let root = library_root;
    let chosen = |dir: &Path| !choices.is_empty() && choice_key(root, dir).is_some_and(|k| choices.contains(&k));
    // A "candidate" directly holds loose media: a model file (printable or .blend)
    // or an image.
    let candidates: HashSet<PathBuf> = dirs
        .iter()
        .filter(|(p, (files, _))| files.iter().any(|f| is_model_file(&f.ext) || is_image(&f.ext)) && !chosen(p))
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
    let mut loose: Vec<SplitModel> = Vec::new();
    for (dirp, (files, mt)) in dirs {
        if let Some(mr) = nearest_root(dirp) {
            let e = acc.entry(mr).or_insert_with(|| (Vec::new(), 0));
            e.0.extend(files.iter().map(|f| f.clone()));
            if *mt > e.1 {
                e.1 = *mt;
            }
        } else if chosen(dirp) {
            loose.extend(file_models(dirp, files, *mt));
        }
    }

    let mut models: Vec<SplitModel> = acc
        .into_iter()
        .filter(|(_, (files, _))| files.iter().any(|f| is_model_file(&f.ext)))
        .map(|(dir, (files, fingerprint))| GroupedModel { dir, files, fingerprint }.into())
        .collect();
    models.append(&mut loose);
    models
}

/// One model per exact stem among a split folder's own files, for each stem that has a
/// model file. `Hook.stl`, `Hook.3mf` and `Hook.jpg` are one model; other files are not
/// listed. The folder's modification time is each model's date and fingerprint.
fn file_models(dir: &Path, files: &[ScannedFile], mtime: i64) -> impl Iterator<Item = SplitModel> {
    let dir = dir.to_path_buf();
    let mut by_stem: BTreeMap<String, Vec<ScannedFile>> = BTreeMap::new();
    for file in files {
        by_stem.entry(stem_of(&file.name)).or_default().push(file.clone());
    }
    by_stem
        .into_iter()
        .filter(|(_, files)| files.iter().any(|f| is_model_file(&f.ext)))
        .map(move |(stem, files)| SplitModel {
            model: GroupedModel { dir: dir.clone(), files, fingerprint: mtime },
            stem: Some(stem),
        })
}

/// Grouping with nothing split.
fn group_models(root: &Path, dirs: &BTreeMap<PathBuf, (Vec<ScannedFile>, i64)>) -> Vec<GroupedModel> {
    group_split(root, dirs, &HashSet::new()).into_iter().map(|m| m.model).collect()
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
    db: &Mutex<Connection>, lib_id: &str, root: &Path, models: Vec<impl Into<SplitModel>>,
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
        let SplitModel { model: GroupedModel { dir, files, fingerprint }, stem } = gm.into();
        let key = ModelKey { dir: &dir, stem: stem.as_deref() };
        let id = key.id();
        seen.insert(id.clone());
        if existing.get(&id) == Some(&fingerprint) {
            continue;
        }
        changed += 1;
        batch.push(compute_keyed_record(root, key, fingerprint, files));
        if batch.len() >= SCAN_BATCH {
            if cancel.load(Ordering::SeqCst) {
                return Phase3Result { seen, changed, written: counters.get().0, cancelled: true };
            }
            flush_batch(db, lib_id, &mut batch, &counters, cancel);
            if changed - last_reload >= 80 {
                last_reload = changed;
                progress(seen.len() as u32);
            }
        }
    }
    if cancel.load(Ordering::SeqCst) {
        return Phase3Result { seen, changed, written: counters.get().0, cancelled: true };
    }
    flush_batch(db, lib_id, &mut batch, &counters, cancel);
    Phase3Result { seen, changed, written: counters.get().0, cancelled: false }
}

/// Finish cancellation with current library totals and refresh the UI afterwards.
fn finish_cancelled_scan(events: &dyn Fn(ScanEvent), db: &Mutex<Connection>, lib_id: &str, changed: u32) {
    let counts = db.lock().ok().and_then(|conn| library_totals(&conn, lib_id).ok()).unwrap_or((0, 0));
    emit_progress(events, lib_id, counts.0, counts.1, true, true, "done", changed);
    events(ScanEvent::DatasetChanged);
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
    let events = app_events(app);

    // Up-front readability probe → clean 'error' status on permission failure
    // (vs. a folder that's simply readable but has no printable files = idle).
    let root_ok = std::fs::read_dir(root).is_ok();

    if let Ok(conn) = db.0.lock() {
        if !cancel.load(Ordering::SeqCst) {
            let _ = conn.execute("UPDATE libraries SET status='scanning' WHERE id=?1", params![lib_id]);
        }
    }
    if cancel.load(Ordering::SeqCst) {
        finish_cancelled_scan(&events, &db.0, lib_id, 0);
        return;
    }
    emit_progress(&events, lib_id, 0, 0, false, false, "scanning", 0);

    if !root_ok {
        let reason = format!("cannot read {} (permission?)", root.display());
        fail_scan(&db.0, lib_id, &cancel, &events, &reason);
        return;
    }

    let Some(Indexed { total, files: file_total, changed }) = scan_tree(&db.0, lib_id, root, force, &cancel, &events) else {
        return;
    };

    // Build the LOCAL downscaled-image cache last — the library is already
    // browsable, and folder-image thumbnails now fill in without the grid ever
    // streaming full-resolution originals off a (slow) network share. The progress
    // indicator stays up (phase "previews") until this finishes.
    let thumbs_on = db.0.lock().ok()
        .and_then(|c| c.query_row("SELECT thumbs FROM libraries WHERE id=?1", params![lib_id], |r| r.get::<_, i64>(0)).ok())
        .unwrap_or(1) != 0;
    if cancel.load(Ordering::SeqCst) {
        finish_cancelled_scan(&events, &db.0, lib_id, changed);
        return;
    }
    if thumbs_on {
        emit_progress(&events, lib_id, total, 0, false, false, "previews", 0);
        build_library_thumbs(&db.0, lib_id, root, &cancel, &thumb_root_reachable, &app_thumbs(app), &events);
    }
    if cancel.load(Ordering::SeqCst) {
        finish_cancelled_scan(&events, &db.0, lib_id, changed);
        return;
    }
    // Final tick → clears the indicator + fires the completion toast.
    let counts = db.0.lock().ok().and_then(|conn| library_totals(&conn, lib_id).ok()).unwrap_or((total, file_total));
    emit_progress(&events, lib_id, counts.0, counts.1, true, false, "done", changed);
}

/// Walk a library that can be listed and bring its index up to date. `None` means the scan
/// ended early and has reported it.
fn scan_tree(
    db: &Mutex<Connection>,
    lib_id: &str,
    root: &Path,
    force: bool,
    cancel: &Arc<AtomicBool>,
    events: &dyn Fn(ScanEvent),
) -> Option<Indexed> {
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
            emit_progress(events, lib_id, 0, file_total, false, false, "scanning", 0);
        }
    }
    let _ = walker.join();

    if cancel.load(Ordering::SeqCst) {
        finish_cancelled_scan(events, db, lib_id, 0);
        return None;
    }

    scan_index(db, lib_id, root, &dirs, force, cancel, events)
}

/// End a scan that can't go on: 'error' status and the totals already indexed. The
/// index is not written and nothing is pruned.
fn fail_scan(db: &Mutex<Connection>, lib_id: &str, cancel: &AtomicBool, events: &dyn Fn(ScanEvent), reason: &str) {
    if let Ok(conn) = db.lock() {
        if !cancel.load(Ordering::SeqCst) {
            let _ = conn.execute("UPDATE libraries SET status='error', last='just now' WHERE id=?1", params![lib_id]);
        }
    }
    if cancel.load(Ordering::SeqCst) {
        finish_cancelled_scan(events, db, lib_id, 0);
        return;
    }
    eprintln!("[scan] {lib_id}: {reason}");
    let counts = db.lock().ok().and_then(|conn| library_totals(&conn, lib_id).ok()).unwrap_or((0, 0));
    emit_progress(events, lib_id, counts.0, counts.1, true, false, "done", 0);
    events(ScanEvent::DatasetChanged);
}

/// What a finished index pass leaves for the rest of the scan.
struct Indexed {
    total: u32,
    /// Files the walk found.
    files: u32,
    changed: u32,
}

/// The folders the user split in one library.
fn read_choices(conn: &Connection, lib_id: &str) -> rusqlite::Result<HashSet<String>> {
    conn.prepare("SELECT rel_path FROM split_folders WHERE library_id=?1")?
        .query_map(params![lib_id], |r| r.get(0))?
        .collect()
}

/// What an index pass takes from the database: the choices and, unless everything is to
/// be rewritten, the stored fingerprints (model id → folder mtime). Read in one lock hold,
/// so that both describe the same index.
fn scan_snapshot(db: &Mutex<Connection>, lib_id: &str, force: bool) -> rusqlite::Result<(HashSet<String>, HashMap<String, i64>)> {
    let conn = db.lock().map_err(|_| rusqlite::Error::InvalidQuery)?;
    let choices = read_choices(&conn, lib_id)?;

    // Force a one-time full rebuild when the scan/grouping logic changes (the
    // incremental mtime fingerprint can't detect that grouping itself changed, so
    // an upgraded install would otherwise keep stale rows). Per-library marker.
    let ver_key = format!("scan_version:{lib_id}");
    let stored_ver: i64 = conn
        .query_row("SELECT value FROM settings WHERE key=?1", params![ver_key], |r| r.get::<_, String>(0))
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let force = force || stored_ver != SCAN_VERSION;

    // Load existing fingerprints (model id → dir mtime) for incremental diffing.
    // A forced rescan starts from an empty map so every directory is reprocessed.
    let mut existing: HashMap<String, i64> = HashMap::new();
    if !force {
        if let Ok(mut st) = conn.prepare("SELECT id, dir_mtime FROM models WHERE library_id=?1") {
            if let Ok(rows) = st.query_map(params![lib_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))) {
                for row in rows.flatten() { existing.insert(row.0, row.1); }
            }
        }
    }
    Ok((choices, existing))
}

/// Everything a scan does with a walked tree: group it, write what changed, prune what
/// vanished and record the result. `None` means the pass ended early and has reported it.
fn scan_index(
    db: &Mutex<Connection>,
    lib_id: &str,
    root: &Path,
    dirs: &BTreeMap<PathBuf, (Vec<ScannedFile>, i64)>,
    force: bool,
    cancel: &AtomicBool,
    events: &dyn Fn(ScanEvent),
) -> Option<Indexed> {
    let file_total: u32 = dirs.values().map(|(files, _)| files.len() as u32).sum();

    // The job is already registered, so no edit can begin; one that was replaced has
    // either committed, and is read here, or will never commit.
    let (choices, existing) = match scan_snapshot(db, lib_id, force) {
        Ok(snapshot) => snapshot,
        // Grouping without the choices would undo them, so this ends like an unreadable folder.
        Err(e) => {
            fail_scan(db, lib_id, cancel, events, &format!("couldn't read split folders: {e}"));
            return None;
        }
    };

    // ── Phase 2: group directories into models (a model absorbs its subtree) ──
    let models = group_split(root, dirs, &choices);

    // ── Phase 3: incremental upsert (skip models whose subtree is unchanged) ──
    let phase = index_grouped_models(db, lib_id, root, models, &existing, cancel, |seen| {
        emit_progress(events, lib_id, seen, file_total, false, false, "scanning", 0);
        events(ScanEvent::DatasetChanged);
    });
    // Do not prune against a partial list, even if cancellation arrived just
    // after the final batch. Completed batches remain available and searchable.
    if phase.cancelled || cancel.load(Ordering::SeqCst) {
        rebuild_written_fts(db, phase.written);
        finish_cancelled_scan(events, db, lib_id, phase.written);
        return None;
    }
    let seen = phase.seen;
    let changed = phase.changed;

    // Reconcile deletions: any DB model for this library not seen on disk is gone.
    let removed = match reconcile_scan(db, lib_id, &seen, cancel) {
        Ok(Some(n)) => n,
        Ok(None) => {
            rebuild_written_fts(db, phase.written);
            finish_cancelled_scan(events, db, lib_id, phase.written);
            return None;
        }
        Err(e) => {
            eprintln!("[scan] {lib_id}: couldn't remove vanished models: {e}");
            0
        }
    };

    // Rebuild the Quick Find FTS index from the freshly-updated base tables.
    if let Ok(conn) = db.lock() {
        let _ = rebuild_fts_atomic(&conn);
    }

    let total = seen.len() as u32;
    let watch_on = db.lock().ok()
        .and_then(|c| c.query_row("SELECT watch FROM libraries WHERE id=?1", params![lib_id], |r| r.get::<_, i64>(0)).ok())
        .unwrap_or(0) != 0;
    if !finish_scan_index(db, lib_id, watch_on, cancel) {
        finish_cancelled_scan(events, db, lib_id, phase.written);
        return None;
    }
    eprintln!("[scan] {lib_id}: {total} models ({changed} new/changed, {removed} removed)");
    events(ScanEvent::DatasetChanged);
    Some(Indexed { total, files: file_total, changed })
}

fn pending_key(lib_id: &str) -> String { format!("thumbs_pending:{lib_id}") }

fn set_thumbs_pending(conn: &Connection, lib_id: &str) -> rusqlite::Result<()> {
    conn.execute("INSERT INTO settings (key,value) VALUES (?1,'1') ON CONFLICT(key) DO UPDATE SET value='1'", params![pending_key(lib_id)])?;
    Ok(())
}

// A changed path is protected; a same-path rebuild can still be cleared.
// Clearing it sets the pending marker so it can be rebuilt again.
fn clear_checked_thumbs(db: &Mutex<Connection>, lib_id: &str, lost: &[(String, String)], cancel: &AtomicBool) -> u32 {
    if lost.is_empty() { return 0; }
    let result = (|| -> rusqlite::Result<u32> {
        let Some(mut conn) = lock_for_write(db, cancel, Publish::LostThumbs) else { return Ok(0) };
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

fn clear_lost_thumbs(db: &Mutex<Connection>, lib_id: &str, cancel: &AtomicBool) -> u32 {
    let rows: Vec<(String, String)> = match db.lock() {
        Ok(conn) => conn.prepare("SELECT id, thumb FROM models WHERE library_id=?1 AND thumb IS NOT NULL AND thumb<>''")
            .and_then(|mut st| st.query_map(params![lib_id], |r| Ok((r.get(0)?, r.get(1)?)))?.collect())
            .unwrap_or_default(),
        Err(_) => return 0,
    };
    let lost: Vec<_> = rows.into_iter().filter(|(_, path)| matches!(Path::new(path).try_exists(), Ok(false))).collect();
    clear_checked_thumbs(db, lib_id, &lost, cancel)
}

fn thumb_root_reachable(root: &Path) -> bool {
    std::fs::read_dir(root).ok().and_then(|mut entries| entries.next()).is_some_and(|entry| entry.is_ok())
}

fn should_repair_thumbs(pending: bool, cancelled: bool, reachable: impl FnOnce() -> bool) -> bool {
    pending && !cancelled && reachable()
}

fn finish_thumbs_pending(db: &Mutex<Connection>, lib_id: &str, cancel: &AtomicBool, reachable: bool, saved: bool) {
    if reachable && saved {
        if let Some(conn) = lock_for_write(db, cancel, Publish::PendingDone) {
            let _ = conn.execute("DELETE FROM settings WHERE key=?1", params![pending_key(lib_id)]);
        }
    }
}

/// Fills the picture cache for one library; returns whether every picture was saved.
type RenderThumbs<'a> = &'a dyn Fn(&Mutex<Connection>, &str, &AtomicBool, &dyn Fn(ScanEvent)) -> bool;

/// The app's picture renderer, writing into its cache directory.
fn app_thumbs(app: &tauri::AppHandle) -> impl Fn(&Mutex<Connection>, &str, &AtomicBool, &dyn Fn(ScanEvent)) -> bool + '_ {
    move |db, lib_id, cancel, events| match app.path().app_cache_dir() {
        Ok(cache) => generate_image_thumbs(db, &cache.join("thumbs"), lib_id, cancel, events),
        Err(_) => false,
    }
}

fn build_library_thumbs(
    db: &Mutex<Connection>,
    lib_id: &str,
    root: &Path,
    cancel: &AtomicBool,
    reach: &dyn Fn(&Path) -> bool,
    render: RenderThumbs,
    events: &dyn Fn(ScanEvent),
) {
    if let Some(conn) = lock_for_write(db, cancel, Publish::Pending) { let _ = set_thumbs_pending(&conn, lib_id); }
    if clear_lost_thumbs(db, lib_id, cancel) > 0 { events(ScanEvent::DatasetChanged); }
    let saved = render(db, lib_id, cancel, events);
    let reachable = reach(root);
    finish_thumbs_pending(db, lib_id, cancel, reachable, saved);
}

/// Repair lost cached previews in the background, without scanning the library.
pub fn repair_thumbnails_at_startup(app: &tauri::AppHandle) {
    let db = app.state::<Db>();
    let flags = app.state::<ScanFlags>();
    let libraries: Vec<String> = match db.0.lock() {
        Ok(conn) => conn.prepare("SELECT id FROM libraries WHERE thumbs=1")
            .and_then(|mut st| st.query_map([], |r| r.get(0))?.collect())
            .unwrap_or_default(),
        Err(_) => return,
    };
    for id in libraries {
        repair_library(&db.0, &id, &flags, &thumb_root_reachable, &app_thumbs(app), &app_events(app));
    }
}

/// Bring one library's cached pictures up to date, if it is idle. Says nothing when
/// there is nothing to repair.
fn repair_library(
    db: &Mutex<Connection>,
    id: &str,
    flags: &ScanFlags,
    reach: &dyn Fn(&Path) -> bool,
    render: RenderThumbs,
    events: &dyn Fn(ScanEvent),
) {
    let Some(claim) = flags.try_claim(id) else { return };
    let claim = Release { flags, id, flag: claim };
    let cancel = &*claim.flag;
    // An edit that takes over closes this repair's indicator, so no progress may follow.
    let events = &|event: ScanEvent| match event {
        ScanEvent::Progress(_) => flags.while_current(id, &claim.flag, || events(event)),
        ScanEvent::DatasetChanged => events(event),
    };
    let library: Option<(String, u32, u32)> = db.lock().ok().and_then(|conn| conn.query_row(
        "SELECT l.path, (SELECT COUNT(*) FROM models m WHERE m.library_id=l.id), (SELECT COALESCE(SUM(m.file_count),0) FROM models m WHERE m.library_id=l.id) FROM libraries l WHERE l.id=?1 AND l.thumbs=1",
        params![id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    ).ok());
    let Some((path, total, file_total)) = library else { return };
    if clear_lost_thumbs(db, id, cancel) > 0 { events(ScanEvent::DatasetChanged); }
    let pending = db.lock().ok().and_then(|conn| conn.query_row(
        "SELECT 1 FROM settings WHERE key=?1", params![pending_key(id)], |r| r.get::<_, i64>(0),
    ).optional().ok()).flatten().is_some();
    let root = Path::new(&path);
    if should_repair_thumbs(pending, cancel.load(Ordering::SeqCst), || reach(root)) {
        let mut indicator = CloseOnUnwind { events, id, totals: (total, file_total), open: false };
        emit_progress(events, id, total, 0, false, false, "previews", 0);
        indicator.open = true;
        build_library_thumbs(db, id, root, cancel, reach, render, events);
        let counts = db.lock().ok().and_then(|conn| library_totals(&conn, id).ok()).unwrap_or((total, file_total));
        indicator.open = false;
        emit_progress(events, id, counts.0, counts.1, true, cancel.load(Ordering::SeqCst), "done", 0);
        events(ScanEvent::DatasetChanged);
    }
}

/// Downscale each model's folder image (its `preview`) into the local thumbnail
/// cache so browsing never streams full-resolution images off a network share.
/// Only touches new/changed models (those with a `preview` but no cached `thumb`);
/// reads each source once, resizes to ≤512px, writes JPEG, points `thumb` at it.
/// Runs in the scan's background thread — gentle, cancellable, and incremental.
fn generate_image_thumbs(db: &Mutex<Connection>, dir: &Path, lib_id: &str, cancel: &AtomicBool, events: &dyn Fn(ScanEvent)) -> bool {
    if std::fs::create_dir_all(dir).is_err() {
        return false;
    }
    let mut saved = true;
    let todo: Vec<(String, String)> = match db.lock() {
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
            match lock_for_write(db, cancel, Publish::ImageThumb) {
                Some(conn) => if conn.execute(
                    "UPDATE models SET thumb=?2 WHERE id=?1 AND library_id=?3",
                    params![id, out.to_string_lossy().to_string(), lib_id],
                ).is_err() { saved = false; },
                None => saved = false,
            }
            done += 1;
            // Let the grid swap placeholders for real previews as they land, and
            // keep the indexing indicator's "Building previews… N" count moving.
            if done % 24 == 0 {
                events(ScanEvent::DatasetChanged);
                emit_progress(events, lib_id, 0, done, false, false, "previews", 0);
            }
        }
    }
    if done > 0 {
        events(ScanEvent::DatasetChanged);
    }

    // Embedded-thumbnail pass: models still without a cached preview → pull an
    // embedded thumbnail from a .3mf (reliable) or .blend (best-effort) so 3mf/
    // blend-only models get a real preview without rendering any mesh.
    let rows: Vec<(String, String, String)> = match db.lock() {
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
                match lock_for_write(db, cancel, Publish::EmbeddedThumb) {
                    Some(conn) => if conn.execute("UPDATE models SET thumb=?2 WHERE id=?1 AND library_id=?3", params![id, out.to_string_lossy().to_string(), lib_id]).is_err() { saved = false; },
                    None => saved = false,
                }
                emb += 1;
                if emb % 24 == 0 {
                    events(ScanEvent::DatasetChanged);
                    emit_progress(events, lib_id, 0, done + emb, false, false, "previews", 0);
                }
            }
        }
    }
    if emb > 0 {
        events(ScanEvent::DatasetChanged);
    }

    // STL-render pass: models still without a cached preview but with a workable
    // STL part → rasterize it directly in Rust at index time (streaming, memory-
    // bounded — see thumbgen). This replaces the webview fallback for STL, which
    // had to fetch() the whole mesh over the network share to render one; OBJ
    // still falls back to the webview.
    let stl_candidates = match db.lock() {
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
                match lock_for_write(db, cancel, Publish::StlThumb) {
                    Some(conn) => if conn.execute(
                        "UPDATE models SET thumb=?2, dim_w=?3, dim_d=?4, dim_h=?5
                         WHERE id=?1 AND library_id=?6 AND (thumb IS NULL OR thumb='')",
                        params![id, out.to_string_lossy().to_string(), dims.w, dims.d, dims.h, lib_id],
                    ).is_err() { saved = false; },
                    None => saved = false,
                }
                stl += 1;
                if stl % 24 == 0 {
                    events(ScanEvent::DatasetChanged);
                    emit_progress(events, lib_id, 0, done + emb + stl, false, false, "previews", 0);
                }
            } else {
                saved = false;
            }
        }
    }
    if stl > 0 {
        events(ScanEvent::DatasetChanged);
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
    let mut zip = crate::plates::open_zip(std::io::BufReader::new(file)).ok()?;
    let names: Vec<String> = (0..zip.len())
        .filter_map(|i| zip.by_index(i).ok().and_then(|f| f.name().ok().map(|name| name.into_owned())))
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
/// The key is the stored path through the leaf stem. Cut text rather than using
/// `std::path` because Windows paths can also be read on other systems.
fn part_key<'a>(path: &'a str, name: &str) -> &'a str {
    let Some(prefix) = path.strip_suffix(name) else { return path };
    match name.rfind('.') {
        Some(dot) if dot > 0 => &path[..prefix.len() + dot],
        _ => path,
    }
}

fn format_rank(kind: &str) -> u8 {
    match kind {
        "stl" => 0, "obj" => 1, "3mf" => 2, "step" | "stp" => 3, _ => 4,
    }
}

fn compare_part_files(a: &ModelFile, b: &ModelFile) -> std::cmp::Ordering {
    format_rank(&a.ftype).cmp(&format_rank(&b.ftype))
        .then_with(|| a.size.cmp(&b.size))
        .then_with(|| a.name.cmp(&b.name))
}

fn file_facts(conn: &Connection) -> rusqlite::Result<HashMap<String, (Vec<String>, u32)>> {
    // Batched distinct types for client-side faceting; counts are filled below.
    let mut agg: HashMap<String, (Vec<String>, u32)> = HashMap::new();
    {
        let mut astmt = conn.prepare(
            "SELECT model_id, group_concat(DISTINCT type)
             FROM files GROUP BY model_id",
        )?;
        let arows = astmt.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
        })?;
        for row in arows.flatten() {
            let (mid, types) = row;
            let tv: Vec<String> = types.map(|s| s.split(',').map(|x| x.to_string()).collect()).unwrap_or_default();
            agg.insert(mid, (tv, 0));
        }
    }
    {
        let mut stmt = conn.prepare("SELECT model_id,path,name FROM files WHERE is_part<>0 ORDER BY model_id")?;
        let mut rows = stmt.query([])?;
        let mut current = String::new();
        let mut keys = HashSet::new();
        while let Some(row) = rows.next()? {
            let mid = row.get_ref(0)?.as_str()?;
            let path = row.get_ref(1)?.as_str()?;
            let name = row.get_ref(2)?.as_str()?;
            if mid != current {
                if let Some(facts) = agg.get_mut(&current) { facts.1 = keys.len() as u32; }
                keys.clear();
                current.clear();
                current.push_str(mid);
            }
            keys.insert(part_key(path, name).to_owned());
        }
        if let Some(facts) = agg.get_mut(&current) { facts.1 = keys.len() as u32; }
    }
    Ok(agg)
}

/// Build the slim grid with batched file facts and tags, without per-model queries.
/// Files, parts and extras are empty here and filled by `get_model`.
fn build_dataset(conn: &Connection) -> rusqlite::Result<Dataset> {
    let mut models: Vec<Model> = Vec::new();
    let mut agg = file_facts(conn)?;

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
            file_types, parts_count, real: true, print_status, split_preview: None, split_of: None,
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

// ── splitting and regrouping folders ─────────────────────────────────────────
// What a split or regroup tells the user when it can't be done. The window shows these
// as they are.
const FOLDER_UNREADABLE: &str = "Trove can't read this folder right now. Check that the drive is connected and that Trove can read the folder, then try again.";
const INDEX_CHANGED: &str = "The index changed. Scan this library, then try again.";
const TOO_FEW_MODELS: &str = "This folder no longer splits into more than one model.";
const LISTED_ELSEWHERE: &str = "Another library already lists part of this folder, so Trove can't change it here.";
const EDIT_STOPPED: &str = "Trove was busy with this library. Try again.";
const UPDATE_FAILED: &str = "Trove couldn't update this folder.";

/// The folder a key names under the library root, spelled as a walk of the root spells it:
/// the root untouched for `""`, and one component pushed at a time below it.
fn folder_path(root: &Path, rel: &str) -> Result<PathBuf, &'static str> {
    let mut dir = root.to_path_buf();
    if rel.is_empty() {
        return Ok(dir);
    }
    for name in rel.split('/') {
        let mut parts = Path::new(name).components();
        // Exactly one plain name: nothing that climbs, restarts or says nothing.
        let plain = matches!(parts.next(), Some(Component::Normal(part)) if part == name) && parts.next().is_none();
        if !plain {
            return Err(INDEX_CHANGED);
        }
        // Stands for bytes that could not be decoded, so the real name is not known.
        if name.contains('\u{FFFD}') {
            return Err(UPDATE_FAILED);
        }
        dir.push(name);
    }
    Ok(dir)
}

/// The details of `path`, of a link itself unless `follow`.
fn folder_stat(path: &Path, follow: bool) -> std::io::Result<std::fs::Metadata> {
    #[cfg(test)]
    if tests::unstatable(path) {
        return Err(std::io::ErrorKind::PermissionDenied.into());
    }
    if follow { std::fs::metadata(path) } else { std::fs::symlink_metadata(path) }
}

/// Whether the folder is there to be read: `false` only when the filesystem says it is not
/// found. The library root may be a link. Nothing below it is followed, as a scan follows
/// nothing there.
fn folder_is_there(root: &Path, dir: &Path) -> Result<bool, &'static str> {
    let below = dir.strip_prefix(root).map_err(|_| INDEX_CHANGED)?;
    let mut at = root.to_path_buf();
    let mut steps: Vec<(PathBuf, bool)> = vec![];
    for part in below.components() {
        at.push(part);
        steps.push((at.clone(), false));
    }
    if steps.is_empty() {
        steps.push((at, true));
    }
    for (path, follow) in steps {
        match folder_stat(&path, follow) {
            Ok(found) if found.is_dir() => {}
            Ok(found) if found.is_symlink() => return Err(INDEX_CHANGED),
            Ok(_) => return Err(FOLDER_UNREADABLE),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(_) => return Err(FOLDER_UNREADABLE),
        }
    }
    Ok(true)
}

/// Which change a split or regroup asks for.
#[derive(Clone, Copy)]
enum FolderEdit<'a> {
    /// List the parts of this folder model, by its id.
    Split(&'a str),
    /// Take back the choice made for this folder, by its key.
    Regroup(&'a str),
}

/// What an edit decides on, read before the walk and again before it writes.
#[derive(Debug, PartialEq)]
struct EditArea {
    root: String,
    /// The chosen folder below the root.
    rel: String,
    /// A folder above it is listed as one model.
    owned_above: bool,
    choices: HashSet<String>,
}

/// Read what an edit of one library's folder starts from. The folder comes from the index:
/// the model being split, or a split the library has stored.
fn read_edit_area(conn: &Connection, lib_id: &str, edit: FolderEdit) -> Result<EditArea, &'static str> {
    let failed = |_: rusqlite::Error| UPDATE_FAILED;
    let root: String = conn
        .query_row("SELECT path FROM libraries WHERE id=?1", params![lib_id], |r| r.get(0))
        .optional()
        .map_err(failed)?
        .ok_or(INDEX_CHANGED)?;
    let choices = read_choices(conn, lib_id).map_err(failed)?;
    let root_path = Path::new(&root);
    let (rel, dir) = match edit {
        FolderEdit::Split(model_id) => {
            let folder: String = conn
                .query_row("SELECT folder FROM models WHERE id=?1 AND library_id=?2", params![model_id, lib_id], |r| r.get(0))
                .optional()
                .map_err(failed)?
                // A folder model's id starts with `m`; a file model can't be split.
                .filter(|_| model_id.starts_with('m'))
                .ok_or(INDEX_CHANGED)?;
            let rel = choice_key(root_path, Path::new(&folder)).ok_or(INDEX_CHANGED)?;
            let dir = folder_path(root_path, &rel)?;
            // Spelled any other way, the walk would not list what was indexed.
            if dir.as_os_str() != folder.as_str() {
                return Err(UPDATE_FAILED);
            }
            (rel, dir)
        }
        FolderEdit::Regroup(rel) => {
            if !choices.contains(rel) {
                return Err(INDEX_CHANGED);
            }
            (rel.to_string(), folder_path(root_path, rel)?)
        }
    };
    let owned_above = folder_model_above(conn, lib_id, &dir).map_err(failed)?;
    Ok(EditArea { root, rel, owned_above, choices })
}

/// Whether a folder above `dir` is listed as one model, which then holds `dir`'s files.
fn folder_model_above(conn: &Connection, lib_id: &str, dir: &Path) -> rusqlite::Result<bool> {
    let mut statement = conn.prepare("SELECT folder FROM models WHERE library_id=?1 AND id LIKE 'm%'")?;
    let mut rows = statement.query(params![lib_id])?;
    while let Some(row) = rows.next()? {
        let folder: String = row.get(0)?;
        let above = Path::new(&folder);
        if dir != above && dir.starts_with(above) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether the choice `key` is for the folder `rel` or for one inside it.
fn within(rel: &str, key: &str) -> bool {
    rel.is_empty() || key.strip_prefix(rel).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// Folders found by a walk, with their own files and modification time.
type Walked = BTreeMap<PathBuf, (Vec<ScannedFile>, i64)>;

/// What an edit is going to write, decided from the disk with no lock held.
struct EditPlan {
    /// `None`: only the choice is forgotten and the index stays as it is.
    records: Option<Vec<ModelRecord>>,
    /// Paths the walk had the name of and couldn't read.
    unreadable: Vec<PathBuf>,
}

/// Stop an edit whose claim was flagged.
fn check_edit(cancel: &AtomicBool) -> Result<(), &'static str> {
    if cancel.load(Ordering::SeqCst) { Err(EDIT_STOPPED) } else { Ok(()) }
}

/// Walk the chosen folder as a scan would. A walk that fails outright is an error.
fn walk_folder(dir: &Path, cancel: &Arc<AtomicBool>) -> Result<(Walked, WalkReport), &'static str> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        #[cfg(test)]
        tests::edit_step("walk");
        #[cfg(test)]
        tests::during_edit_walk(dir);
        let found = Arc::new(Mutex::new(Walked::new()));
        let sink = found.clone();
        let report = collect_tree(dir, cancel.clone(), WALK_THREADS, Arc::new(move |p, f, m| {
            sink.lock().unwrap().insert(p, (f, m));
        }));
        #[cfg(test)]
        let report = tests::after_edit_walk(dir, report);
        let dirs = std::mem::take(&mut *found.lock().unwrap());
        (dirs, report)
    }))
    .map_err(|_| FOLDER_UNREADABLE)
}

/// Whether enough of the library can be read to believe that a folder is missing or holds
/// no model: the root lists something, which an unmounted drive's folder doesn't, and the
/// nearest folder above that is still there can be listed.
fn library_can_be_read(root: &Path, dir: &Path) -> bool {
    let root_lists = std::fs::read_dir(root).is_ok_and(|mut entries| matches!(entries.next(), Some(Ok(_))));
    if !root_lists || dir == root {
        return root_lists;
    }
    for above in dir.ancestors().skip(1) {
        match folder_stat(above, above == root) {
            Ok(_) => return std::fs::read_dir(above).is_ok(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return false,
        }
    }
    false
}

/// The records an edit writes: the folders found below the chosen one, grouped as the
/// choices will be once it is done.
fn records_to_write(area: &EditArea, splitting: bool, dirs: &Walked, cancel: &AtomicBool) -> Result<Vec<ModelRecord>, &'static str> {
    let root = Path::new(&area.root);
    let mut choices = area.choices.clone();
    if splitting {
        choices.insert(area.rel.clone());
    } else {
        choices.retain(|key| !within(&area.rel, key));
    }
    let mut records = Vec::new();
    #[cfg(test)]
    tests::edit_step("group");
    for mut listed in group_split(root, dirs, &choices) {
        check_edit(cancel)?;
        let files = std::mem::take(&mut listed.model.files);
        records.push(compute_keyed_record(root, listed.key(), listed.model.fingerprint, files));
    }
    Ok(records)
}

/// Read the folder from disk and group it as the new choices say.
fn plan_edit(area: &EditArea, edit: FolderEdit, cancel: &Arc<AtomicBool>) -> Result<EditPlan, &'static str> {
    let root = Path::new(&area.root);
    let dir = folder_path(root, &area.rel)?;
    let splitting = matches!(edit, FolderEdit::Split(_));
    let there = folder_is_there(root, &dir)?;
    let (dirs, unreadable) = if there {
        let (dirs, report) = walk_folder(&dir, cancel)?;
        // A stopped walk returns what it had, so check before believing any of it.
        check_edit(cancel)?;
        if !report.errors.is_empty() {
            return Err(FOLDER_UNREADABLE);
        }
        (dirs, report.unreadable)
    } else {
        (Walked::new(), vec![])
    };

    let holds_a_model = dirs.values().any(|(files, _)| files.iter().any(|f| is_model_file(&f.ext)));
    if !holds_a_model && !library_can_be_read(root, &dir) {
        return Err(FOLDER_UNREADABLE);
    }
    if splitting {
        if !there {
            return Err(INDEX_CHANGED);
        }
        // A folder listed whole above this one holds these files already.
        if holds_a_model && area.owned_above {
            return Err(INDEX_CHANGED);
        }
    } else if !holds_a_model || area.owned_above {
        // Nothing to list from here: only the choice goes.
        return Ok(EditPlan { records: None, unreadable });
    }

    let records = records_to_write(area, splitting, &dirs, cancel)?;
    Ok(EditPlan { records: Some(records), unreadable })
}

/// Whether the library has an indexed file at or below one of `paths`.
fn indexed_below(conn: &Connection, lib_id: &str, paths: &[PathBuf]) -> rusqlite::Result<bool> {
    if paths.is_empty() {
        return Ok(false);
    }
    // Match the index's lossy spelling; collisions safely refuse an edit. Compare whole
    // components, so that `A` doesn't cover `AB`.
    let paths: HashSet<PathBuf> = paths.iter().map(|path| PathBuf::from(path.to_string_lossy().as_ref())).collect();
    let mut statement = conn.prepare("SELECT f.path FROM files f JOIN models m ON m.id=f.model_id WHERE m.library_id=?1")?;
    let mut rows = statement.query(params![lib_id])?;
    while let Some(row) = rows.next()? {
        let file: String = row.get(0)?;
        if Path::new(&file).ancestors().any(|at| paths.contains(at)) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Delete this library's models at or below `dir`, and return their ids and their files'.
fn delete_models_below(conn: &Connection, lib_id: &str, dir: &Path) -> rusqlite::Result<(HashSet<String>, HashSet<i64>)> {
    let models: Vec<(String, String)> = conn
        .prepare("SELECT id, folder FROM models WHERE library_id=?1")?
        .query_map(params![lib_id], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let (mut ids, mut files) = (HashSet::new(), HashSet::new());
    let mut files_of = conn.prepare("SELECT id FROM files WHERE model_id=?1")?;
    for (id, folder) in models {
        if !Path::new(&folder).starts_with(dir) {
            continue;
        }
        for file in files_of.query_map(params![id], |r| r.get(0))? {
            files.insert(file?);
        }
        conn.execute("DELETE FROM models WHERE id=?1 AND library_id=?2", params![id, lib_id])?;
        ids.insert(id);
    }
    Ok((ids, files))
}

/// Delete the search rows of the given models and files, in one pass over the search
/// table, which has no index on what a row points at.
fn delete_search_rows(conn: &Connection, models: &HashSet<String>, files: &HashSet<i64>) -> rusqlite::Result<()> {
    let mut stale: Vec<i64> = Vec::new();
    {
        let mut statement = conn.prepare("SELECT rowid, kind, ref_id FROM search_fts")?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            // A file row holds its id as a number, a model row as text.
            let gone = match (row.get_ref(1)?.as_str()?, row.get_ref(2)?) {
                ("file", ValueRef::Integer(id)) => files.contains(&id),
                ("folder", ValueRef::Text(id)) => std::str::from_utf8(id).is_ok_and(|id| models.contains(id)),
                _ => false,
            };
            if gone {
                stale.push(row.get(0)?);
            }
        }
    }
    let mut delete = conn.prepare("DELETE FROM search_fts WHERE rowid=?1")?;
    for row in stale {
        delete.execute(params![row])?;
    }
    Ok(())
}

/// Write a planned edit in one commit, or nothing.
fn commit_edit(
    db: &Mutex<Connection>,
    cancel: &AtomicBool,
    lib_id: &str,
    edit: FolderEdit,
    area: &EditArea,
    plan: &EditPlan,
) -> Result<SplitChange, &'static str> {
    let failed = |_: rusqlite::Error| UPDATE_FAILED;
    let Some(mut conn) = lock_for_write(db, cancel, Publish::Edit) else {
        check_edit(cancel)?;
        return Err(UPDATE_FAILED);
    };
    #[cfg(test)]
    tests::after_edit_check();
    let tx = conn.transaction().map_err(failed)?;
    // The walk ran with no lock held, so the index may have changed under it.
    if read_edit_area(&tx, lib_id, edit)? != *area {
        return Err(INDEX_CHANGED);
    }
    // Before anything is deleted: what could not be read must hold nothing that is indexed.
    if indexed_below(&tx, lib_id, &plan.unreadable).map_err(failed)? {
        return Err(FOLDER_UNREADABLE);
    }
    let splitting = matches!(edit, FolderEdit::Split(_));
    if splitting && plan.records.as_ref().map_or(0, Vec::len) < 2 {
        return Err(TOO_FEW_MODELS);
    }

    if splitting {
        tx.execute("INSERT OR IGNORE INTO split_folders (library_id, rel_path) VALUES (?1,?2)", params![lib_id, area.rel])
            .map_err(failed)?;
    } else {
        for key in area.choices.iter().filter(|key| within(&area.rel, key)) {
            tx.execute("DELETE FROM split_folders WHERE library_id=?1 AND rel_path=?2", params![lib_id, key])
                .map_err(failed)?;
        }
    }
    let mut change = SplitChange { lib: lib_id.to_string(), rel: area.rel.clone(), outcome: "forgotten", models: 0, model_id: None };
    let Some(records) = &plan.records else {
        tx.commit().map_err(failed)?;
        return Ok(change);
    };

    let dir = folder_path(Path::new(&area.root), &area.rel)?;
    for record in records {
        let owner: Option<String> = tx
            .query_row("SELECT library_id FROM models WHERE id=?1", params![record.id], |r| r.get(0))
            .optional()
            .map_err(failed)?;
        if owner.is_some_and(|owner| owner != lib_id) {
            return Err(LISTED_ELSEWHERE);
        }
    }
    let (old_models, old_files) = delete_models_below(&tx, lib_id, &dir).map_err(failed)?;
    for record in records {
        insert_record_strict(&tx, lib_id, record).map_err(failed)?;
    }
    delete_search_rows(&tx, &old_models, &old_files).map_err(failed)?;
    let ids: Vec<&str> = records.iter().map(|record| record.id.as_str()).collect();
    add_search_rows(&tx, Some(&ids)).map_err(failed)?;
    set_thumbs_pending(&tx, lib_id).map_err(failed)?;
    tx.commit().map_err(failed)?;

    change.outcome = "done";
    change.models = records.len() as u32;
    if !splitting && records.len() == 1 {
        change.model_id = Some(records[0].id.clone());
    }
    Ok(change)
}

/// An edit's claim. Dropped on every way out, a panic included, it frees the library and
/// then, unless the claim was flagged, has the library's pictures brought up to date: a
/// repair that gave way to the edit, or skipped the library while it was held, is due.
struct EditClaim<'a> {
    flags: &'a ScanFlags,
    id: &'a str,
    flag: Arc<AtomicBool>,
    repair: &'a dyn Fn(),
}

impl Drop for EditClaim<'_> {
    fn drop(&mut self) {
        // Released first: a repair only takes a free library, and once the claim is gone
        // no stop or rescan can flag it.
        self.flags.release(self.id, &self.flag);
        if !self.flag.load(Ordering::SeqCst) {
            (self.repair)();
        }
    }
}

/// Split or regroup one folder. `repair` starts the picture repair that follows.
fn edit_folder(
    db: &Mutex<Connection>,
    flags: &ScanFlags,
    lib_id: &str,
    edit: FolderEdit,
    events: &dyn Fn(ScanEvent),
    repair: &dyn Fn(),
) -> Result<SplitChange, &'static str> {
    let flag = flags.claim_edit(lib_id, events).map_err(|refusal| refusal.message())?;
    let claim = EditClaim { flags, id: lib_id, flag, repair };
    // Each lock is let go before the next step: nothing is walked or grouped under it.
    let area = {
        let conn = db.lock().map_err(|_| UPDATE_FAILED)?;
        read_edit_area(&conn, lib_id, edit)?
    };
    let plan = plan_edit(&area, edit, &claim.flag)?;
    commit_edit(db, &claim.flag, lib_id, edit, &area, &plan)
}

/// Run an edit off the main thread. One that fails outright is reported like any other.
async fn off_the_main_thread(
    job: impl FnOnce() -> Result<SplitChange, &'static str> + Send + 'static,
) -> Result<SplitChange, String> {
    match tauri::async_runtime::spawn_blocking(job).await {
        Ok(result) => result.map_err(str::to_string),
        Err(e) => {
            eprintln!("[split] edit join error: {e}");
            Err(UPDATE_FAILED.to_string())
        }
    }
}

/// Bring one library's pictures up to date in the background, if it is idle.
fn repair_in_background(app: &tauri::AppHandle, lib_id: &str) {
    let (app, lib_id) = (app.clone(), lib_id.to_string());
    tauri::async_runtime::spawn_blocking(move || {
        let db = app.state::<Db>();
        let flags = app.state::<ScanFlags>();
        repair_library(&db.0, &lib_id, &flags, &thumb_root_reachable, &app_thumbs(&app), &app_events(&app));
    });
}

/// `edit_folder` as the app runs it.
fn edit_in_app(app: &tauri::AppHandle, lib_id: &str, edit: FolderEdit) -> Result<SplitChange, &'static str> {
    let db = app.state::<Db>();
    let flags = app.state::<ScanFlags>();
    edit_folder(&db.0, &flags, lib_id, edit, &app_events(app), &|| repair_in_background(app, lib_id))
}

// ── Tauri commands ───────────────────────────────────────────────────────────

/// List the parts of one folder model as models of their own.
// Why async + spawn_blocking: Tauri v2 runs a synchronous command on the main thread, and
// this walks a folder, which on a network share can take a long time.
#[tauri::command]
pub async fn split_folder(app: tauri::AppHandle, lib: String, model_id: String) -> Result<SplitChange, String> {
    off_the_main_thread(move || edit_in_app(&app, &lib, FolderEdit::Split(&model_id))).await
}

/// Take back one split, or only forget it when there is nothing to list from the folder.
// Off the main thread for the same reason as `split_folder`.
#[tauri::command]
pub async fn regroup_folder(app: tauri::AppHandle, lib: String, rel: String) -> Result<SplitChange, String> {
    off_the_main_thread(move || edit_in_app(&app, &lib, FolderEdit::Regroup(&rel))).await
}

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
        "SELECT name, type, size, path, is_part, geometry, color FROM files WHERE model_id=?1 ORDER BY id",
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
    let mut indices: HashMap<String, usize> = HashMap::new();
    for fr in frows {
        let (fname, ftype, size, path, is_part, fgeo, fcol) = fr?;
        if !file_types.contains(&ftype) { file_types.push(ftype.clone()); }
        let key = part_key(&path, &fname).to_owned();
        let mf = ModelFile { name: fname.clone(), ftype: ftype.clone(), size, path: Some(path) };
        files.push(mf.clone());
        if is_part {
            if let Some(&idx) = indices.get(&key) {
                let part = &mut parts[idx];
                let at = part.files.partition_point(|f| compare_part_files(f, &mf).is_le());
                if at == 0 { part.geometry = fgeo; part.color = fcol; }
                part.files.insert(at, mf);
            } else {
                let idx = parts.len();
                indices.insert(key, idx);
                parts.push(Part { id: format!("{}-p{}", id, idx), name: stem_of(&fname), geometry: fgeo, color: fcol, files: vec![mf] });
            }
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
        file_types, parts_count, real: true, print_status, split_preview: None, split_of: None,
    }))
}

/// `get_model`'s answer: the model, with what it has to do with splitting.
fn model_with_split(db: &Mutex<Connection>, id: &str) -> Result<Option<Model>, String> {
    let (mut model, context) = {
        let conn = db.lock().map_err(|e| e.to_string())?;
        let Some(model) = build_model_full(&conn, id).map_err(|e| e.to_string())? else { return Ok(None) };
        let context = read_split_context(&conn, &model).map_err(|e| e.to_string())?;
        (model, context)
    };
    // Counting groups the model's files, which is done with the database free.
    if let Some(context) = context {
        model.split_preview = split_preview(&context, &model);
        model.split_of = context.split_of;
    }
    Ok(Some(model))
}

/// What `get_model` reads about splitting, under the lock that reads the model's files.
struct SplitContext {
    lib: String,
    root: String,
    choices: HashSet<String>,
    split_of: Option<SplitLink>,
}

fn read_split_context(conn: &Connection, model: &Model) -> rusqlite::Result<Option<SplitContext>> {
    let library: Option<(String, String, String)> = conn
        .query_row(
            "SELECT l.id, l.path, l.name FROM libraries l JOIN models m ON m.library_id=l.id WHERE m.id=?1",
            params![model.id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((lib, root, name)) = library else { return Ok(None) };
    let choices = read_choices(conn, &lib)?;
    let split_of = nearest_split(conn, &lib, Path::new(&root), model, &choices)?.map(|rel| split_link(&lib, &name, &rel));
    Ok(Some(SplitContext { lib, root, choices, split_of }))
}

/// The key of the nearest split a model is listed from: a choice for a folder above the
/// model's own or, for a file model, for its own. A split under a folder that is listed
/// whole lists nothing, so it is passed over.
fn nearest_split(
    conn: &Connection,
    lib_id: &str,
    root: &Path,
    model: &Model,
    choices: &HashSet<String>,
) -> rusqlite::Result<Option<String>> {
    if choices.is_empty() {
        return Ok(None);
    }
    let above = if model.id.starts_with('f') { 0 } else { 1 };
    for dir in Path::new(&model.folder).ancestors().skip(above) {
        // Nothing above the library root is a choice.
        let Some(rel) = choice_key(root, dir) else { break };
        if choices.contains(&rel) && !folder_model_above(conn, lib_id, dir)? {
            return Ok(Some(rel));
        }
    }
    Ok(None)
}

/// A split folder by its key, named after itself or, for the root, after its library.
fn split_link(lib_id: &str, library_name: &str, rel: &str) -> SplitLink {
    let name = if rel.is_empty() { library_name } else { rel.rsplit('/').next().unwrap_or(rel) };
    SplitLink { lib: lib_id.to_string(), rel: rel.to_string(), name: name.to_string() }
}

/// What splitting a folder model would list, counted from its indexed files. `None` when
/// it isn't a folder model that could be split, or would list fewer than two.
fn split_preview(context: &SplitContext, model: &Model) -> Option<SplitPreview> {
    if !model.id.starts_with('m') {
        return None;
    }
    let root = Path::new(&context.root);
    let rel = choice_key(root, Path::new(&model.folder))?;
    // As a split would: it refuses a folder it can't spell back from its key.
    if context.choices.contains(&rel) || folder_path(root, &rel).ok()?.as_os_str() != model.folder.as_str() {
        return None;
    }
    let mut dirs = Walked::new();
    for file in &model.files {
        let path = file.path.as_deref()?;
        let (files, _) = dirs.entry(Path::new(path).parent()?.to_path_buf()).or_default();
        files.push(ScannedFile { name: file.name.clone(), ext: file.ftype.clone(), size: file.size, path: path.to_string() });
    }
    let mut choices = context.choices.clone();
    choices.insert(rel);
    let listed = group_split(root, &dirs, &choices);
    if listed.len() < 2 {
        return None;
    }
    let shown: usize = listed.iter().map(|m| m.model.files.len()).sum();
    Some(SplitPreview {
        lib: context.lib.clone(),
        models: listed.len() as u32,
        hidden: model.files.len().saturating_sub(shown) as u32,
    })
}

/// Every split the user has made in the libraries there are.
fn split_links(conn: &Connection) -> rusqlite::Result<Vec<SplitLink>> {
    let mut statement = conn.prepare(
        "SELECT s.library_id, l.name, s.rel_path FROM split_folders s JOIN libraries l ON l.id=s.library_id
         ORDER BY l.name, s.rel_path",
    )?;
    let links = statement
        .query_map([], |r| Ok(split_link(&r.get::<_, String>(0)?, &r.get::<_, String>(1)?, &r.get::<_, String>(2)?)))?
        .collect();
    links
}

/// One split folder as its screen shows it, from the index alone.
fn split_folder_view(conn: &Connection, lib_id: &str, rel: &str) -> rusqlite::Result<SplitFolder> {
    let mut view = SplitFolder { lib: lib_id.into(), rel: rel.into(), name: String::new(), state: "gone", inner: 0, members: vec![] };
    let library: Option<(String, String)> = conn
        .query_row("SELECT path, name FROM libraries WHERE id=?1", params![lib_id], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    let choices = read_choices(conn, lib_id)?;
    let Some((root, library_name)) = library.filter(|_| choices.contains(rel)) else { return Ok(view) };
    view.name = split_link(lib_id, &library_name, rel).name;
    view.state = "active";
    view.inner = choices.iter().filter(|key| key.as_str() != rel && within(rel, key)).count() as u32;
    // A key that names no folder lists nothing; it can still be seen.
    let Ok(dir) = folder_path(Path::new(&root), rel) else { return Ok(view) };
    if folder_model_above(conn, lib_id, &dir)? {
        view.state = "dormant";
    }
    let models: Vec<(String, String)> = conn
        .prepare("SELECT id, folder FROM models WHERE library_id=?1")?
        .query_map(params![lib_id], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut files_of = conn.prepare("SELECT path, type FROM files WHERE model_id=?1 ORDER BY path")?;
    for (id, folder) in models {
        if !Path::new(&folder).starts_with(&dir) {
            continue;
        }
        // Twins share a folder, so a file model is shown by its first model file.
        let (kind, shown) = if id.starts_with('f') {
            let mut files = files_of.query(params![id])?;
            let mut shown = folder;
            while let Some(file) = files.next()? {
                if is_model_file(&file.get::<_, String>(1)?) {
                    shown = file.get(0)?;
                    break;
                }
            }
            ("file", shown)
        } else {
            ("folder", folder)
        };
        let below = choice_key(&dir, Path::new(&shown)).unwrap_or(shown);
        let rel = if below.is_empty() { ".".to_string() } else { below };
        view.members.push(SplitMember { id, rel, kind });
    }
    view.members.sort_by(|a, b| (&a.rel, &a.id).cmp(&(&b.rel, &b.id)));
    Ok(view)
}

#[tauri::command]
pub fn get_model(db: State<Db>, id: String) -> Result<Option<Model>, String> {
    model_with_split(&db.0, &id)
}

/// The split folders of every library.
#[tauri::command]
pub fn list_split_folders(db: State<Db>) -> Result<Vec<SplitLink>, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    split_links(&conn).map_err(|e| e.to_string())
}

/// One split folder and the models listed from it.
#[tauri::command]
pub fn get_split_folder(db: State<Db>, lib: String, rel: String) -> Result<SplitFolder, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    split_folder_view(&conn, &lib, &rel).map_err(|e| e.to_string())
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
    stop_library(&db.0, &app.state::<ScanFlags>(), &id, Instant::now());
    Ok(())
}

/// Stop whatever is working on a library. A scan stopped, or nothing to stop, leaves the
/// row idle; stopping a picture repair or an edit leaves its status alone.
fn stop_library(db: &Mutex<Connection>, flags: &ScanFlags, id: &str, at: Instant) {
    if !flags.cancel(id, Some(at)) {
        if let Ok(conn) = db.lock() {
            let _ = conn.execute("UPDATE libraries SET status='idle', last='just now' WHERE id=?1", params![id]);
        }
    }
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
    add_search_rows(conn, None)
}

/// Add the search rows of the models with these ids and of their files, or with `None`
/// those of every model. The ids are bound as one JSON array, so there can be any number
/// of them; an empty list adds nothing.
fn add_search_rows(conn: &Connection, model_ids: Option<&[&str]>) -> rusqlite::Result<()> {
    let ids = model_ids
        .map(serde_json::to_string)
        .transpose()
        .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
    let (files_of, model_of) = match ids {
        Some(_) => (
            "WHERE f.model_id IN (SELECT value FROM json_each(?1))",
            "WHERE m.id IN (SELECT value FROM json_each(?1))",
        ),
        None => ("", ""),
    };
    // One row per file (file-name search) — ALL files, not just "printable"
    // parts. `is_part=0` is the "Project & source files" bucket (.blend, slicer
    // projects, archives); without this a user couldn't find a .blend by name.
    // `kind` stays 'file' either way so quick_search/quick_file_by_id (which
    // don't filter on is_part) keep working unchanged.
    conn.execute(
        &format!(
            "INSERT INTO search_fts (kind, ref_id, text)
             SELECT 'file', f.id, f.name FROM files f {files_of}"
        ),
        rusqlite::params_from_iter(&ids),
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
        &format!(
            "INSERT INTO search_fts (kind, ref_id, text)
             SELECT 'folder', m.id,
                    m.name || ' ' ||
                    REPLACE(REPLACE(REPLACE(
                        CASE WHEN SUBSTR(m.folder, 1, LENGTH(l.path)) = l.path
                             THEN SUBSTR(m.folder, LENGTH(l.path) + 1)
                             ELSE m.folder END,
                    '/', ' '), '_', ' '), '-', ' ') || ' ' ||
                    COALESCE((SELECT group_concat(t.tag,' ') FROM tags t WHERE t.model_id=m.id),'')
             FROM models m JOIN libraries l ON l.id = m.library_id {model_of}"
        ),
        rusqlite::params_from_iter(&ids),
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

    /// The grouping, record and insert code as released in 2.4.0, copied unchanged, so that a
    /// library with no stored choice can be compared with what that release wrote.
    mod released {
        use super::super::{
            auto_tags, color_for, file_name, fnv1a, geometry_for, is_generic_segment, is_image,
            is_model_file, is_printable, iso_date, pick_preview, prettify, remember_name, slug,
            GroupedModel, ModelRecord, ScannedFile,
        };
        use rusqlite::{params, Connection};
        use std::collections::{BTreeMap, HashSet};
        use std::path::{Path, PathBuf};

        /// Group, compute and insert `dirs` exactly as that release did.
        pub(super) fn index(conn: &Connection, lib_id: &str, root: &Path, dirs: &BTreeMap<PathBuf, (Vec<ScannedFile>, i64)>) {
            for gm in group_models(root, dirs) {
                let rec = compute_record(root, &gm.dir, gm.fingerprint, gm.files);
                insert_record(conn, lib_id, &rec).unwrap();
            }
        }

// copy:begin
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
// copy:end
// copy:begin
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
// copy:end
    }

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
    fn same_folder_formats_share_a_part_and_extras_stay_separate() {
        let (_temp, root, db) = scan_fixture("format_parts");
        tree(&root, &["model/arm.stl", "model/arm.3mf", "model/arm.step", "model/base.stl", "model/sub/arm.stl"]);
        scan(&db, &root, false).unwrap();
        {
            let conn = db.lock().unwrap();
            let dataset = build_dataset(&conn).unwrap();
            assert_eq!(dataset.models.len(), 1);
            let card = &dataset.models[0];
            assert_eq!(card.parts_count, 3);
            assert_eq!(build_model_full(&conn, &card.id).unwrap().unwrap().parts_count, 3);
        }
        tree(&root, &["model/arm.png", "model/arm.blend"]);
        scan(&db, &root, true).unwrap();
        let conn = db.lock().unwrap();
        let dataset = build_dataset(&conn).unwrap();
        assert_eq!(dataset.models.len(), 1);
        let card = &dataset.models[0];
        assert_eq!(card.file_count, 7);
        let full = build_model_full(&conn, &card.id).unwrap().unwrap();
        assert_eq!(full.files.len(), 7);
        assert_eq!(full.extras.len(), 2);
        assert!(full.parts.iter().flat_map(|p| &p.files).all(|f| !f.name.ends_with(".png") && !f.name.ends_with(".blend")));
        assert_eq!(card.parts_count, 3, "card must count distinct parts");
        assert_eq!(full.parts_count, 3, "page must count distinct parts");
        assert_eq!(full.parts.iter().map(|p| p.files.len()).sum::<usize>(), 5);
    }

    #[test]
    fn distinct_stems_and_versions_remain_distinct() {
        let (_temp, root, db) = scan_fixture("distinct_stems");
        tree(&root, &["model/Arm.stl", "model/Arm.obj", "model/arm.stl", "model/arm.obj", "model/arm_v1.stl", "model/arm_v2.stl", "model/arm (2).stl", "model/arm.gcode.3mf"]);
        scan(&db, &root, false).unwrap();
        let conn = db.lock().unwrap();
        let ds = build_dataset(&conn).unwrap();
        let full = build_model_full(&conn, &ds.models[0].id).unwrap().unwrap();
        let mut names: Vec<_> = full.parts.iter().map(|p| p.name.as_str()).collect();
        names.sort();
        assert_eq!(names, vec!["Arm", "arm", "arm (2)", "arm.gcode", "arm_v1", "arm_v2"]);
        assert_eq!(ds.models[0].parts_count, 6);
    }

    #[test]
    fn part_key_obeys_leaf_boundaries_on_any_host() {
        let cases = [
            ("x", "x", "x"), (".x", ".x", ".x"), ("x.", "x.", "x"),
            (".x.y", ".x.y", ".x"), ("x.a.b", "x.a.b", "x.a"),
            ("d.v/x", "x", "d.v/x"), ("d.v/y", "y", "d.v/y"),
            (r"C:\d.v\猫.a.stl", "猫.a.stl", r"C:\d.v\猫.a"),
            (r"C:\d.v\猫.a.obj", "猫.a.obj", r"C:\d.v\猫.a"),
            ("d.v/other.stl", "wrong.stl", "d.v/other.stl"),
        ];
        assert_eq!(cases.len(), 10);
        let failures: Vec<_> = cases.iter().filter_map(|(path, name, expected)| {
            let actual = part_key(path, name);
            (actual != *expected).then(|| format!("{path}: expected {expected}, got {actual}"))
        }).collect();
        assert!(failures.is_empty(), "{}", failures.join("; "));
    }

    fn insert_format_row(conn: &Connection, model: &str, name: &str, kind: &str, size: i64, path: &str, part: bool) {
        conn.execute("INSERT INTO files (model_id,name,type,size,path,is_part,geometry,color) VALUES (?1,?2,?3,?4,?5,?6,?2,?2)", params![model, name, kind, size, path, part]).unwrap();
    }

    #[test]
    fn counts_are_per_model_and_empty_models_count_zero() {
        let (_temp, _root, db) = scan_fixture("format_counts");
        let conn = db.lock().unwrap();
        for id in ["a", "b", "c", "z"] {
            conn.execute("INSERT INTO models (id,library_id,name,folder) VALUES (?1,'lib',?1,?1)", params![id]).unwrap();
        }
        insert_format_row(&conn, "a", "x.stl", "stl", 1, "/d/x.stl", true);
        insert_format_row(&conn, "z", "x.stl", "stl", 1, "/d/x.stl", true);
        insert_format_row(&conn, "a", "x.obj", "obj", 1, "/d/x.obj", true);
        insert_format_row(&conn, "z", "x.obj", "obj", 1, "/d/x.obj", true);
        insert_format_row(&conn, "a", "y.stl", "stl", 1, "/d/y.stl", true);
        insert_format_row(&conn, "c", "note.txt", "txt", 1, "/d/note.txt", false);
        let ds = build_dataset(&conn).unwrap();
        for (id, count) in [("a", 2), ("b", 0), ("c", 0), ("z", 1)] {
            let card = ds.models.iter().find(|m| m.id == id).unwrap();
            let full = build_model_full(&conn, id).unwrap().unwrap();
            assert_eq!(card.parts_count, count, "card {id}");
            assert_eq!(full.parts_count, count, "page {id}");
            if count == 0 { assert_eq!(full.parts[0].files.len(), 0); }
        }
    }

    #[test]
    fn folders_differing_only_in_case_stay_separate() {
        let (_temp, _root, db) = scan_fixture("format_folder_case");
        let conn = db.lock().unwrap();
        conn.execute("INSERT INTO models (id,library_id,name,folder) VALUES ('m','lib','m','/d')", []).unwrap();
        insert_format_row(&conn, "m", "x.stl", "stl", 1, "/d/A/x.stl", true);
        insert_format_row(&conn, "m", "x.obj", "obj", 1, "/d/a/x.obj", true);
        assert_eq!(build_dataset(&conn).unwrap().models[0].parts_count, 2);
        assert_eq!(build_model_full(&conn, "m").unwrap().unwrap().parts_count, 2);
    }

    #[test]
    fn an_unreadable_part_row_fails_the_grid() {
        let (_temp, _root, db) = scan_fixture("format_bad_row");
        let conn = db.lock().unwrap();
        conn.execute("INSERT INTO models (id,library_id,name,folder) VALUES ('m','lib','m','/d')", []).unwrap();
        conn.execute("INSERT INTO files (model_id,name,type,path,is_part) VALUES ('m','x.stl','stl',x'ff',1)", []).unwrap();
        assert!(build_dataset(&conn).is_err());
    }

    #[test]
    fn part_members_sort_by_format_size_and_name() {
        let (_temp, _root, db) = scan_fixture("format_order");
        let conn = db.lock().unwrap();
        conn.execute("INSERT INTO models (id,library_id,name,folder) VALUES ('m','lib','m','/d')", []).unwrap();
        for (name, kind, size) in [("x.foo", "foo", 1), ("x.stp", "stp", 1), ("x.step", "step", 1), ("x.3mf", "3mf", 1), ("x.OBJ", "obj", 9), ("x.obj", "obj", 1), ("x.stl", "stl", 9), ("x.STL", "stl", 2), ("x.Stl", "stl", 2)] {
            insert_format_row(&conn, "m", name, kind, size, &format!("/d/{name}"), true);
        }
        let full = build_model_full(&conn, "m").unwrap().unwrap();
        assert_eq!(full.parts.len(), 1);
        let part = &full.parts[0];
        assert_eq!(part.files.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(), vec!["x.STL", "x.Stl", "x.stl", "x.obj", "x.OBJ", "x.3mf", "x.step", "x.stp", "x.foo"]);
        assert_eq!(part.color, "x.STL");
        assert_eq!(part.geometry, "x.STL");
    }

    #[test]
    fn same_type_members_are_not_discarded() {
        let (_temp, _root, db) = scan_fixture("format_duplicates");
        let conn = db.lock().unwrap();
        conn.execute("INSERT INTO models (id,library_id,name,folder) VALUES ('m','lib','m','/d')", []).unwrap();
        for (name, size) in [("x.STL", 9), ("x.stl", 2), ("x.Stl", 2)] {
            insert_format_row(&conn, "m", name, "stl", size, &format!("/d/{name}"), true);
        }
        let full = build_model_full(&conn, "m").unwrap().unwrap();
        assert_eq!(full.parts.len(), 1);
        let files = &full.parts[0].files;
        assert_eq!(files.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(), vec!["x.Stl", "x.stl", "x.STL"]);
        assert_eq!(files.iter().map(|f| (f.size, f.ftype.as_str())).collect::<Vec<_>>(), vec![(2, "stl"), (2, "stl"), (9, "stl")]);
        assert_eq!(files.iter().map(|f| f.path.as_deref().unwrap()).collect::<Vec<_>>(), vec!["/d/x.Stl", "/d/x.stl", "/d/x.STL"]);
        let native_path = &stl_thumb_candidates(&conn, "lib").unwrap()[0].1;
        let native_size = u64::try_from(conn.query_row("SELECT size FROM files WHERE path=?1", params![native_path], |r| r.get::<_, i64>(0)).unwrap()).unwrap();
        assert_eq!(native_size, files[0].size);
    }

    #[test]
    fn hydration_order_does_not_depend_on_sqlite_unordered_reads() {
        let (_temp, _root, db) = scan_fixture("format_stable_order");
        let conn = db.lock().unwrap();
        conn.execute("INSERT INTO models (id,library_id,name,folder,file_count,total_size) VALUES ('m','lib','m','/d',4,10)", []).unwrap();
        for (name, kind, size, part) in [("b.obj", "obj", 1, true), ("b.stl", "stl", 3, true), ("a.stl", "stl", 2, true), ("note.txt", "txt", 4, false)] {
            insert_format_row(&conn, "m", name, kind, size, &format!("/d/{name}"), part);
        }
        for reverse in [false, true] {
            conn.pragma_update(None, "reverse_unordered_selects", reverse).unwrap();
            let full = build_model_full(&conn, "m").unwrap().unwrap();
            assert_eq!(full.parts.iter().map(|p| (p.id.as_str(), p.name.as_str())).collect::<Vec<_>>(), vec![("m-p0", "b"), ("m-p1", "a")]);
            assert_eq!(full.files.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(), vec!["b.obj", "b.stl", "a.stl", "note.txt"]);
            assert_eq!(full.extras[0].name, "note.txt");
            assert_eq!((full.file_count, full.total_size), (4, 10));
            let card = build_dataset(&conn).unwrap().models.into_iter().find(|m| m.id == "m").unwrap();
            for t in [&full.file_types, &card.file_types] { let mut t = t.clone(); t.sort(); assert_eq!(t, ["obj", "stl", "txt"]); }
            assert!(card.parts.is_empty() && card.files.is_empty() && card.extras.is_empty());
        }
    }

    #[test]
    fn flat_files_remain_searchable_and_keep_split_preview() {
        let (_temp, root, db) = scan_fixture("format_search");
        tree(&root, &["model/arm.stl", "model/arm.obj"]);
        scan(&db, &root, false).unwrap();
        {
            let conn = db.lock().unwrap();
            let card = build_dataset(&conn).unwrap().models.remove(0);
            let full = build_model_full(&conn, &card.id).unwrap().unwrap();
            assert_eq!(full.parts_count, 1);
            assert!(full.tags.iter().any(|tag| tag == "multi-part"));
            assert_eq!(full.files.len(), 2);
            rebuild_fts(&conn).unwrap();
            for name in ["arm.stl", "arm.obj"] {
                let ids = quick_file_ids(&conn, name).unwrap();
                assert!(ids.iter().any(|id| quick_file_by_id(&conn, *id).unwrap().path.ends_with(name)));
            }
        }
        tree(&root, &["model/base.stl"]);
        scan(&db, &root, true).unwrap();
        let conn = db.lock().unwrap();
        let card = build_dataset(&conn).unwrap().models.remove(0);
        let full = build_model_full(&conn, &card.id).unwrap().unwrap();
        assert_eq!(full.files.len(), 3);
        let context = read_split_context(&conn, &full).unwrap().unwrap();
        assert_eq!(split_preview(&context, &full).unwrap().models, 2);
        assert_eq!(full.parts_count, 2);
    }

    fn formats_probe(path: &Path, timing_gate: bool, report: &mut Vec<String>) -> Result<(), &'static str> {
        use std::time::Instant;
        let fail = |_: rusqlite::Error| "database error";
        let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(fail)?;
        let dataset = build_dataset(&conn).map_err(fail)?;
        if dataset.models.is_empty() { return Err("empty database"); }
        let model_count = usize::try_from(conn.query_row("SELECT count(*) FROM models", [], |r| r.get::<_, i64>(0)).map_err(fail)?).map_err(|_| "invalid model count")?;
        if dataset.models.len() != model_count { return Err("model coverage mismatch"); }
        let mut search_rows = HashMap::<(i64, String), usize>::new();
        {
            let mut stmt = conn.prepare("SELECT CAST(ref_id AS INTEGER),text FROM search_fts WHERE kind='file'").map_err(fail)?;
            let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).map_err(fail)?;
            for row in rows { *search_rows.entry(row.map_err(fail)?).or_default() += 1; }
        }
        let mut checked_files = 0usize;
        for card in &dataset.models {
            let full = build_model_full(&conn, &card.id).map_err(fail)?.ok_or("missing model")?;
            let mut stmt = conn.prepare("SELECT id,name,type,size,path,is_part FROM files WHERE model_id=?1 ORDER BY id").map_err(fail)?;
            let rows = stmt.query_map(params![card.id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, i64>(3)?, r.get::<_, String>(4)?, r.get::<_, bool>(5)?))).map_err(fail)?;
            let mut expected = BTreeMap::<(String, String), Vec<(String, String, u64, String)>>::new();
            let mut flat = Vec::new();
            let mut extra = Vec::new();
            let mut types = HashSet::new();
            let mut bytes = 0u64;
            for row in rows {
                let (id, name, kind, size, path, is_part) = row.map_err(fail)?;
                let size = u64::try_from(size).map_err(|_| "invalid file size")?;
                if search_rows.remove(&(id, name.clone())) != Some(1) { return Err("search mismatch"); }
                if quick_file_by_id(&conn, id).map_err(fail)?.path != path { return Err("file resolution mismatch"); }
                bytes += size;
                types.insert(kind.clone());
                flat.push((name.clone(), kind.clone(), size, path.clone()));
                if is_part {
                    let folder = path.strip_suffix(&name).ok_or("path mismatch")?.to_owned();
                    expected.entry((folder, stem_of(&name))).or_default().push((name, kind, size, path));
                } else { extra.push((name, kind, size, path)); }
            }
            checked_files += flat.len();
            let tuples = |files: &[ModelFile]| -> Vec<(String, String, u64, String)> {
                files.iter().map(|f| (f.name.clone(), f.ftype.clone(), f.size, f.path.clone().unwrap_or_default())).collect()
            };
            if tuples(&full.files) != flat || tuples(&full.extras) != extra || card.file_count as usize != flat.len()
                || full.file_count as usize != flat.len() || full.total_size != bytes || card.total_size != bytes
                || full.file_types.iter().cloned().collect::<HashSet<_>>() != types
                || card.file_types.iter().cloned().collect::<HashSet<_>>() != types {
                return Err("file facts mismatch");
            }
            let mut actual = BTreeMap::<(String, String), Vec<(String, String, u64, String)>>::new();
            for part in &full.parts {
                for file in &part.files {
                    let path = file.path.as_deref().ok_or("missing path")?;
                    let folder = path.strip_suffix(&file.name).ok_or("path mismatch")?.to_owned();
                    actual.entry((folder, stem_of(&file.name))).or_default().push((file.name.clone(), file.ftype.clone(), file.size, path.to_owned()));
                }
                if !part.files.is_empty() {
                    let first = &part.files[0];
                    let folder = first.path.as_deref().ok_or("missing path")?.strip_suffix(&first.name).ok_or("path mismatch")?;
                    if part.files.iter().any(|f| f.path.as_deref().and_then(|p| p.strip_suffix(&f.name)) != Some(folder) || stem_of(&f.name) != stem_of(&first.name)) { return Err("group mismatch"); }
                }
            }
            for v in expected.values_mut() { v.sort(); }
            for v in actual.values_mut() { v.sort(); }
            if actual != expected || card.parts_count as usize != expected.len() || full.parts_count as usize != expected.len()
                || full.parts.iter().filter(|p| !p.files.is_empty()).count() != expected.len() { return Err("part count mismatch"); }
        }
        let file_count = usize::try_from(conn.query_row("SELECT count(*) FROM files", [], |r| r.get::<_, i64>(0)).map_err(fail)?).map_err(|_| "invalid file count")?;
        if checked_files == 0 || checked_files != file_count { return Err("file coverage mismatch"); }
        let sql = [
            "SELECT model_id,group_concat(DISTINCT type),SUM(CASE WHEN is_part THEN 1 ELSE 0 END) FROM files GROUP BY model_id",
            "SELECT model_id,group_concat(DISTINCT type),COUNT(DISTINCT CASE WHEN is_part THEN rtrim(path,replace(path,'.','')) END) FROM files GROUP BY model_id",
        ];
        let read_sql = |query: &str| -> rusqlite::Result<HashMap<String, (Vec<String>, u32)>> {
            let mut stmt = conn.prepare(query)?;
            let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, u32>(2)?)))?;
            let mut out = HashMap::new();
            for row in rows { let (id, types, count) = row?; out.insert(id, (types.map(|s| s.split(',').map(str::to_owned).collect()).unwrap_or_default(), count)); }
            Ok(out)
        };
        let mut times = [Vec::new(), Vec::new(), Vec::new()];
        let _ = read_sql(sql[0]).map_err(fail)?;
        let _ = read_sql(sql[1]).map_err(fail)?;
        let _ = file_facts(&conn).map_err(fail)?;
        for _ in 0..5 {
            let at = Instant::now(); let _ = read_sql(sql[0]).map_err(fail)?; times[0].push(at.elapsed().as_secs_f64() * 1000.0);
            let at = Instant::now(); let b = read_sql(sql[1]).map_err(fail)?; times[1].push(at.elapsed().as_secs_f64() * 1000.0);
            let at = Instant::now(); let c = file_facts(&conn).map_err(fail)?; times[2].push(at.elapsed().as_secs_f64() * 1000.0);
            if b != c { return Err("aggregation mismatch"); }
        }
        for t in &mut times { t.sort_by(|a, b| a.total_cmp(b)); }
        let at = Instant::now(); let _ = build_dataset(&conn).map_err(fail)?; let dataset_ms = at.elapsed().as_secs_f64() * 1000.0;
        let (a, b, c) = (times[0][2], times[1][2], times[2][2]);
        let slow = c - a >= b - a;
        report.push(format!("models={} files={} A_ms={a:.4} B_ms={b:.4} C_ms={c:.4} dataset_ms={dataset_ms:.4}", dataset.models.len(), checked_files));
        report.push(format!("C-A>=B-A: {}", u8::from(slow)));
        if timing_gate && slow { return Err("timing gate"); }
        Ok(())
    }

    #[test]
    #[ignore = "needs TROVE_FORMATS_PROBE_DB"]
    fn formats_probe_private() {
        let hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(|info| {
            if let Some(location) = info.location() {
                eprintln!("panic at {}:{}", location.file(), location.line());
            } else {
                eprintln!("panic at unknown location");
            }
        }));
        let mut report = Vec::new();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let path = std::env::var_os("TROVE_FORMATS_PROBE_DB").ok_or("missing input")?;
            formats_probe(Path::new(&path), true, &mut report)
        })).unwrap_or(Err("panic"));
        std::panic::set_hook(hook);
        for line in report { println!("{line}"); }
        if let Err(reason) = result { panic!("probe failed: {reason}"); }
    }

    #[test]
    fn formats_probe_validates_counts_and_missing_input() {
        let (temp, root, db) = scan_fixture("formats_probe");
        tree(&root, &["model/sentinel.stl", "model/sentinel.obj", "model/other.stl", "model/note.txt"]);
        scan(&db, &root, false).unwrap();
        { let conn = db.lock().unwrap(); rebuild_fts(&conn).unwrap(); }
        let path = temp.0.join("index.db");
        let mut report = Vec::new();
        assert!(formats_probe(&path, false, &mut report).is_ok());
        assert!(!report.iter().any(|line| line.contains("sentinel") || line.contains("index.db") || line.contains("library")));
        let damaged = temp.0.join("damaged.db");
        duplicate(&path, &damaged).unwrap();
        { let conn = Connection::open(&damaged).unwrap(); conn.execute("UPDATE models SET file_count=file_count+1", []).unwrap(); }
        assert_eq!(formats_probe(&damaged, false, &mut Vec::new()), Err("file facts mismatch"));
        let missing = temp.0.join("missing.db");
        assert_eq!(formats_probe(&missing, false, &mut Vec::new()), Err("database error"));
        assert!(!missing.exists());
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
        flush_batch(&db, "lib", &mut batch, &counters, &AtomicBool::new(false));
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
        flush_batch(&db, "lib", &mut batch, &counters, &AtomicBool::new(false));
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
        flush_batch(&db, "lib", &mut vec![record()], &counters, &AtomicBool::new(false));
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
        flush_batch(&db, "lib", &mut vec![record()], &counters, &AtomicBool::new(false));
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
        assert_eq!(clear_lost_thumbs(&db, "lib", &AtomicBool::new(false)), 1);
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
        assert_eq!(clear_lost_thumbs(&db, "lib", &AtomicBool::new(false)), 0);
        assert_eq!(db.lock().unwrap().query_row("SELECT COUNT(*) FROM settings WHERE key=?1", params![pending_key("lib")], |r| r.get::<_, i64>(0)).unwrap(), 0);
    }

    #[test]
    fn changed_thumb_after_check_is_not_cleared() {
        let (root, conn, _index) = search_fixture("changed_thumb_after_check");
        add_model(&conn, &root, "one", "one", "", "one");
        conn.execute("UPDATE models SET thumb='new' WHERE id='one'", []).unwrap();
        let db = Mutex::new(conn);
        assert_eq!(clear_checked_thumbs(&db, "lib", &[("one".into(), "old".into())], &AtomicBool::new(false)), 0);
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
        assert_eq!(clear_lost_thumbs(&db, "lib", &AtomicBool::new(false)), 0);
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
        assert!(matches!(flags.watcher_decision("other", base, true), WatchDecision::Claimed(_)));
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
            finish_thumbs_pending(&db, "lib", &AtomicBool::new(cancelled), reachable, saved);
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

    #[test]
    fn plain_zip64_thumbnail_is_read() {
        let root = TempRoot(std::env::temp_dir().join(format!("trove_plain_zip64_{}", std::process::id())));
        fs::create_dir_all(&root.0).unwrap();
        let path = root.0.join("project.3mf");
        fs::write(&path, crate::plates::plain_zip64_project()).unwrap();
        assert_eq!(extract_3mf_thumbnail(&path).as_deref(), Some(crate::plates::plain_zip64_picture().as_slice()));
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

    // ── splitting folders ────────────────────────────────────────────────────

    type WriteHook = Box<dyn FnMut(Publish)>;

    thread_local! {
        static BEFORE_WRITE: std::cell::RefCell<Option<WriteHook>> = const { std::cell::RefCell::new(None) };
    }

    /// Called by `lock_for_write` just before it takes the database.
    pub(super) fn before_write(write: Publish) {
        BEFORE_WRITE.with(|hook| if let Some(hook) = hook.borrow_mut().as_mut() { hook(write) });
    }

    struct Hooked;
    impl Drop for Hooked {
        fn drop(&mut self) { BEFORE_WRITE.with(|hook| *hook.borrow_mut() = None); }
    }

    /// Run `hook` before each guarded write made on this thread while the result lives.
    fn before_each_write(hook: impl FnMut(Publish) + 'static) -> Hooked {
        BEFORE_WRITE.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
        Hooked
    }

    fn library_db(path: &Path, root: &Path) -> Mutex<Connection> {
        let conn = crate::db::open(path).unwrap();
        conn.execute(
            "INSERT OR IGNORE INTO libraries (id,name,type,path,status,last) VALUES ('lib','T','local',?1,'idle','')",
            params![root.to_string_lossy()],
        )
        .unwrap();
        Mutex::new(conn)
    }

    /// A library folder and, beside it, a database that knows it as `lib`.
    fn scan_fixture(test: &str) -> (TempRoot, PathBuf, Mutex<Connection>) {
        let temp = TempRoot(std::env::temp_dir().join(format!("trove_{test}_{}", std::process::id())));
        let _ = fs::remove_dir_all(&temp.0);
        let root = temp.0.join("library");
        fs::create_dir_all(&root).unwrap();
        let db = library_db(&temp.0.join("index.db"), &root);
        (temp, root, db)
    }

    /// Write each file under `root`; the sizes differ so that no preview choice is a tie.
    fn tree(root: &Path, files: &[&str]) {
        for (n, file) in files.iter().enumerate() {
            touch(&root.join(file), 10 + n);
        }
    }

    fn walk_dirs(root: &Path) -> BTreeMap<PathBuf, (Vec<ScannedFile>, i64)> {
        let dirs = Arc::new(Mutex::new(BTreeMap::new()));
        let found = dirs.clone();
        collect_tree(root, Arc::new(AtomicBool::new(false)), 4, Arc::new(move |p, f, m| {
            found.lock().unwrap().insert(p, (f, m));
        }));
        let dirs = dirs.lock().unwrap().clone();
        dirs
    }

    /// Every stored column of every model, file, tag and name row.
    fn dump(db: &Mutex<Connection>) -> Vec<String> {
        let conn = db.lock().unwrap();
        let mut out = Vec::new();
        for sql in [
            "SELECT * FROM models ORDER BY id",
            "SELECT * FROM files ORDER BY id",
            "SELECT * FROM tags ORDER BY model_id, tag",
            "SELECT * FROM names ORDER BY kind, id",
        ] {
            // `names` is created with the first model.
            let Ok(mut st) = conn.prepare(sql) else { continue };
            let width = st.column_count();
            let rows = st
                .query_map([], |r| {
                    (0..width).map(|i| r.get::<_, rusqlite::types::Value>(i)).collect::<rusqlite::Result<Vec<_>>>()
                })
                .unwrap();
            for row in rows {
                out.push(format!("{sql}: {:?}", row.unwrap()));
            }
        }
        out
    }

    /// Index walked directories into a fresh database, as a forced scan does.
    fn index_now(db: &Mutex<Connection>, root: &Path, dirs: &BTreeMap<PathBuf, (Vec<ScannedFile>, i64)>) {
        index_grouped_models(db, "lib", root, group_models(root, dirs), &HashMap::new(), &AtomicBool::new(false), |_| {});
    }

    #[test]
    fn a_library_without_choices_is_indexed_exactly_as_released() {
        let cases: [(&str, &[&str], usize); 6] = [
            ("root beside folders", &["loose.stl", "cover.jpg", "A/a.stl", "Creator/B/b.stl"], 1),
            ("buckets", &[
                "Forge/Batman Helmet/STLs/part1.stl",
                "Forge/Dragon Bust/Presupported/bust.stl",
                "Files/Parts/model.stl",
                "STL/x.stl",
            ], 4),
            ("images only", &[
                "Gallery/pic.jpg",
                "Gallery/sub/deeper.png",
                "Model/m.stl",
                "Shots/Images/a.jpg",
                "Shots/Images/notes.txt",
            ], 1),
            ("nested", &[
                "Squirtle/front.jpg",
                "Squirtle/Life Sized/body.stl",
                "Squirtle/150mm/body.stl",
                "Tier/Goku Helmet/helmet.stl",
                "Tier/Goku Helmet/render.png",
                "Tier/Vegeta Helmet/helmet.stl",
                "Creator/Collection/Model/x.step",
                "Creator/notes.txt",
                "Sources/only.blend",
                "Sources/Supported/print-in-place PETG.3mf",
            ], 5),
            ("twins", &[
                "A/Twin/t.stl",
                "A/Twin/t.jpg",
                "B/Twin/t.stl",
                "B/Twin/t.jpg",
                "C/Twin (file)/t.stl",
            ], 3),
            ("empty", &[], 0),
        ];
        assert_eq!(cases.len(), 6);
        let mut failures = Vec::new();
        for (case, files, models) in cases {
            let (temp, root, db) = scan_fixture(&format!("released_{}", case.replace(' ', "_")));
            tree(&root, files);
            let before = library_db(&temp.0.join("released.db"), &root);
            let dirs = walk_dirs(&root);
            released::index(&before.lock().unwrap(), "lib", &root, &dirs);
            index_now(&db, &root, &dirs);

            let (expected, got) = (dump(&before), dump(&db));
            let count = expected.iter().filter(|row| row.starts_with("SELECT * FROM models")).count();
            if count != models {
                failures.push(format!("{case}: the released code listed {count} models, expected {models}"));
            }
            if got != expected {
                let missing: Vec<_> = expected.iter().filter(|row| !got.contains(row)).collect();
                let extra: Vec<_> = got.iter().filter(|row| !expected.contains(row)).collect();
                failures.push(format!("{case}: differs. missing {missing:#?} extra {extra:#?}"));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    fn choices(rels: &[&str]) -> HashSet<String> {
        rels.iter().map(|rel| rel.to_string()).collect()
    }

    /// What a grouping lists, one line per model (folder, stem, creator / collection / name,
    /// files), mapped to the model's id.
    fn listed(root: &Path, dirs: &BTreeMap<PathBuf, (Vec<ScannedFile>, i64)>, chosen: &[&str]) -> BTreeMap<String, String> {
        group_split(root, dirs, &choices(chosen))
            .into_iter()
            .map(|m| {
                let stem = m.stem.clone().unwrap_or_else(|| "-".to_string());
                let rec = compute_keyed_record(root, m.key(), m.model.fingerprint, m.model.files.clone());
                let folder = Path::new(&rec.folder).strip_prefix(root).unwrap().to_string_lossy().into_owned();
                let mut names: Vec<&str> = rec.files.iter().map(|f| f.name.as_str()).collect();
                names.sort();
                let line = format!(
                    "{folder} | {stem} | {} / {} / {} | {}",
                    rec.creator_name,
                    rec.collection_name,
                    rec.name,
                    names.join(", ")
                );
                (line, rec.id)
            })
            .collect()
    }

    #[test]
    fn a_chosen_folder_is_listed_by_stem_and_subfolder() {
        let cases: [(&str, &[&str], &[&str], &[&str]); 8] = [
            (
                "loose files and subfolders",
                &[
                    "Pack/cover.jpg", "Pack/readme.txt", "Pack/Hook.stl", "Pack/Hook.3mf", "Pack/Hook.jpg",
                    "Pack/hook.jpg", "Pack/Hook.v2.stl", "Pack/Scene.blend", "Pack/Stand.stl",
                    "Pack/Stand/Stand.stl", "Pack/Stand (file)/s.stl", "Pack/Images/shot.png",
                    "Pack/STL/part.stl", "Pack/Extras/Arms/left.stl",
                ],
                &["Pack"],
                &[
                    "Pack | Hook | Pack /  / Hook | Hook.3mf, Hook.jpg, Hook.stl",
                    "Pack | Hook.v2 | Pack /  / Hook.v2 | Hook.v2.stl",
                    "Pack | Scene | Pack /  / Scene | Scene.blend",
                    "Pack | Stand | Pack /  / Stand | Stand.stl",
                    "Pack/Stand | - | Pack /  / Stand | Stand.stl",
                    "Pack/Stand (file) | - | Pack /  / Stand (file) | s.stl",
                    "Pack/STL | - | Uncategorized /  / Pack | part.stl",
                    "Pack/Extras/Arms | - | Pack / Extras / Arms | left.stl",
                ],
            ),
            (
                "the library root",
                &["Hook.stl", "Clip.stl", "cover.jpg", "notes.txt", "Arms/left.stl", "Arms/right.stl"],
                &[""],
                &[
                    " | Clip | Uncategorized /  / Clip | Clip.stl",
                    " | Hook | Uncategorized /  / Hook | Hook.stl",
                    "Arms | - | Uncategorized /  / Arms | left.stl, right.stl",
                ],
            ),
            (
                "a choice inside a choice",
                &["Pack/Duo/a.stl", "Pack/Duo/b.stl", "Pack/Duo/In/c.stl", "Pack/top.stl"],
                &["Pack", "Pack/Duo"],
                &[
                    "Pack | top | Pack /  / Top | top.stl",
                    "Pack/Duo | a | Pack / Duo / A | a.stl",
                    "Pack/Duo | b | Pack / Duo / B | b.stl",
                    "Pack/Duo/In | - | Pack / Duo / In | c.stl",
                ],
            ),
            (
                "a choice below a model is dormant",
                &["Box/box.stl", "Box/Inner/x.stl", "Box/Inner/y.stl"],
                &["Box/Inner"],
                &["Box | - | Uncategorized /  / Box | box.stl, x.stl, y.stl"],
            ),
            (
                "a stem that reads like a bucket",
                &["Widget/STL/STL.stl"],
                &["Widget/STL"],
                &["Widget/STL | STL | Widget /  / STL | STL.stl"],
            ),
            (
                "trailing buckets are dropped before the stem",
                &["Maker/Thing/Files/Supported/k.stl", "STL/q.stl"],
                &["Maker/Thing/Files/Supported", "STL"],
                &[
                    "Maker/Thing/Files/Supported | k | Maker / Thing / K | k.stl",
                    "STL | q | STL /  / Q | q.stl",
                ],
            ),
            (
                "a chosen folder without loose model files",
                &["Shelf/front.jpg", "Shelf/STL one/a.stl", "Shelf/STL two/b.stl"],
                &["Shelf"],
                &[
                    "Shelf/STL one | - | Shelf /  / STL One | a.stl",
                    "Shelf/STL two | - | Shelf /  / STL Two | b.stl",
                ],
            ),
            (
                "choices that name no folder",
                &["Pack/a.stl", "Pack/b.stl"],
                &["pack", "Pac", "Pack/a.stl", "Gone"],
                &["Pack | - | Uncategorized /  / Pack | a.stl, b.stl"],
            ),
        ];
        assert_eq!(cases.len(), 8);
        let mut failures = Vec::new();
        for (n, (case, files, chosen, expected)) in cases.into_iter().enumerate() {
            let (_temp, root, _db) = scan_fixture(&format!("shapes_{n}"));
            tree(&root, files);
            let got: Vec<String> = listed(&root, &walk_dirs(&root), chosen).into_keys().collect();
            let mut expected: Vec<String> = expected.iter().map(|s| s.to_string()).collect();
            expected.sort();
            if got != expected {
                failures.push(format!("{case}: got {got:#?}"));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn a_file_model_is_identified_by_folder_and_stem() {
        let (_temp, root, _db) = scan_fixture("file_model_identity");
        tree(&root, &["Pack/Hook.stl", "Pack/Hook.jpg", "Pack/Clip.stl", "Pack/Arms/left.stl"]);
        let dirs = walk_dirs(&root);
        let pack = root.join("Pack");
        let folder = pack.to_string_lossy().to_string();
        let records: Vec<ModelRecord> = group_split(&root, &dirs, &choices(&["Pack"]))
            .into_iter()
            .map(|m| compute_keyed_record(&root, m.key(), m.model.fingerprint, m.model.files.clone()))
            .collect();

        let hook = records.iter().find(|r| r.name == "Hook").expect("Hook is listed");
        let id = format!("f{:x}", fnv1a(&format!("{folder}\0Hook")));
        assert_eq!(hook.id, id);
        assert_eq!(hook.folder, folder, "a file model keeps its real folder");
        assert_eq!((&hook.geometry, &hook.color), (&geometry_for(&id), &color_for(&id)));
        assert_eq!((hook.dir_mtime, &hook.added), (dirs[&pack].1, &iso_date(dirs[&pack].1)));
        assert_eq!(hook.preview.as_deref(), Some(pack.join("Hook.jpg").to_string_lossy().as_ref()));

        let arms = records.iter().find(|r| r.name == "Arms").expect("Arms is listed");
        let arms_folder = pack.join("Arms").to_string_lossy().to_string();
        assert_eq!(arms.id, format!("m{:x}", fnv1a(&arms_folder)));
        assert_eq!(arms.geometry, geometry_for(&arms_folder));

        // New neighbours don't change what the old ones are called.
        let before = listed(&root, &dirs, &["Pack"]);
        tree(&root, &["Pack/Aaa.stl", "Pack/Zed/z.stl"]);
        let after = listed(&root, &walk_dirs(&root), &["Pack"]);
        assert_eq!(after.len(), before.len() + 2);
        for (line, id) in &before {
            assert_eq!(after.get(line), Some(id), "{line}");
        }
    }

    #[test]
    fn a_tag_that_cannot_be_written_fails_only_the_strict_insert() {
        let (_temp, root, db) = scan_fixture("strict_tags");
        tree(&root, &["Pack/a_supported.stl", "Pack/b.stl"]);
        let dirs = walk_dirs(&root);
        let pack = root.join("Pack");
        let rec = compute_record(&root, &pack, dirs[&pack].1, dirs[&pack].0.clone());
        assert!(!rec.tags.is_empty());
        let conn = db.lock().unwrap();
        conn.execute_batch("CREATE TRIGGER no_tags BEFORE INSERT ON tags BEGIN SELECT RAISE(ABORT, 'no tags'); END").unwrap();
        assert!(insert_record_strict(&conn, "lib", &rec).is_err());
        conn.execute("DELETE FROM models", []).unwrap();
        assert!(insert_record(&conn, "lib", &rec).is_ok(), "a scan keeps the model without its tag");
    }

    type Log = std::rc::Rc<std::cell::RefCell<Vec<String>>>;

    /// A sink for scan events that keeps each one as the window would receive it.
    fn sink(log: &Log) -> impl Fn(ScanEvent) {
        let log = log.clone();
        move |event| {
            log.borrow_mut().push(match event {
                ScanEvent::Progress(progress) => serde_json::to_string(&progress).unwrap(),
                ScanEvent::DatasetChanged => "dataset-changed".to_string(),
            })
        }
    }

    fn recorder() -> (Log, impl Fn(ScanEvent)) {
        let log = Log::default();
        let events = sink(&log);
        (log, events)
    }

    fn done(models: u32, files: u32, cancelled: bool, phase: &str, changed: u32) -> String {
        format!(r#"{{"libId":"lib","models":{models},"files":{files},"done":true,"cancelled":{cancelled},"phase":"{phase}","changed":{changed}}}"#)
    }

    /// Walk the library and run the index pass of a scan that is not stopped.
    fn scan(db: &Mutex<Connection>, root: &Path, force: bool) -> Option<Indexed> {
        scan_index(db, "lib", root, &walk_dirs(root), force, &AtomicBool::new(false), &|_| {})
    }

    /// Each stored model as `folder | name | files`, the folder relative to the library.
    fn stored(db: &Mutex<Connection>, root: &Path) -> Vec<String> {
        let conn = db.lock().unwrap();
        let mut st = conn.prepare("SELECT m.folder, m.name, f.name FROM models m JOIN files f ON f.model_id=m.id").unwrap();
        let mut models: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for row in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))).unwrap() {
            let (folder, name, file) = row.unwrap();
            let folder = Path::new(&folder).strip_prefix(root).unwrap().to_string_lossy().into_owned();
            models.entry(format!("{folder} | {name}")).or_default().push(file);
        }
        models
            .into_iter()
            .map(|(model, mut files)| {
                files.sort();
                format!("{model} | {}", files.join(", "))
            })
            .collect()
    }

    fn choose(db: &Mutex<Connection>, rel: &str) {
        db.lock().unwrap().execute("INSERT INTO split_folders (library_id, rel_path) VALUES ('lib', ?1)", params![rel]).unwrap();
    }

    /// Count every write to `models` from here on.
    fn count_model_writes(db: &Mutex<Connection>) {
        db.lock().unwrap().execute_batch(
            "CREATE TABLE model_writes (n INTEGER);
             CREATE TRIGGER write_insert AFTER INSERT ON models BEGIN INSERT INTO model_writes VALUES (1); END;
             CREATE TRIGGER write_update AFTER UPDATE ON models BEGIN INSERT INTO model_writes VALUES (1); END;
             CREATE TRIGGER write_delete AFTER DELETE ON models BEGIN INSERT INTO model_writes VALUES (1); END;",
        )
        .unwrap();
    }

    fn model_writes(db: &Mutex<Connection>) -> i64 {
        db.lock().unwrap().query_row("SELECT COUNT(*) FROM model_writes", [], |r| r.get(0)).unwrap()
    }

    fn status(db: &Mutex<Connection>) -> String {
        db.lock().unwrap().query_row("SELECT status FROM libraries WHERE id='lib'", [], |r| r.get(0)).unwrap()
    }

    const PACK: [&str; 4] = ["Pack/A/a.stl", "Pack/Hook.stl", "Pack/Hook.jpg", "Pack/cover.jpg"];
    const PACK_WHOLE: [&str; 1] = ["Pack | Pack | Hook.jpg, Hook.stl, a.stl, cover.jpg"];
    const PACK_SPLIT: [&str; 2] = ["Pack | Hook | Hook.jpg, Hook.stl", "Pack/A | A | a.stl"];

    #[test]
    fn a_scan_honors_stored_choices_and_keeps_them_across_eject() {
        let (_temp, root, db) = scan_fixture("stored_choices");
        tree(&root, &PACK);
        // A choice made in another library says nothing about this one.
        db.lock().unwrap().execute("INSERT INTO split_folders (library_id, rel_path) VALUES ('other', 'Pack')", []).unwrap();
        scan(&db, &root, false).unwrap();
        assert_eq!(stored(&db, &root), PACK_WHOLE);

        choose(&db, "Pack");
        let forced = scan(&db, &root, true).unwrap();
        assert_eq!((forced.total, forced.changed), (2, 2));
        assert_eq!(stored(&db, &root), PACK_SPLIT);

        count_model_writes(&db);
        let unforced = scan(&db, &root, false).unwrap();
        assert_eq!((unforced.total, unforced.changed), (2, 0));
        assert_eq!(model_writes(&db), 0, "an unchanged split library is not rewritten");

        // Eject, then add the same folder again.
        db.lock().unwrap().execute("DELETE FROM libraries WHERE id='lib'", []).unwrap();
        db.lock().unwrap().execute(
            "INSERT INTO libraries (id,name,type,path,status,last) VALUES ('lib','T','local',?1,'idle','')",
            params![root.to_string_lossy()],
        ).unwrap();
        assert!(stored(&db, &root).is_empty());
        scan(&db, &root, false).unwrap();
        assert_eq!(stored(&db, &root), PACK_SPLIT);
    }

    #[test]
    fn a_scan_honors_a_choice_committed_after_it_registered() {
        let (_temp, root, db) = scan_fixture("late_choice");
        tree(&root, &PACK);
        // Enough folders for the walk to report progress, which is where the commit lands.
        for n in 0..70 {
            tree(&root, &[&format!("Other/M{n}/m.stl")]);
        }
        scan(&db, &root, false).unwrap();
        assert!(stored(&db, &root).contains(&PACK_WHOLE[0].to_string()));

        // An edit passes its last check, a scan takes the library over, the edit commits.
        let flags = ScanFlags::default();
        let edit = flags.claim_edit("lib", &|_| {}).unwrap();
        let cancel = flags.fresh("lib");
        assert!(edit.load(Ordering::SeqCst));
        let committed = Cell::new(false);
        scan_tree(&db, "lib", &root, false, &cancel, &|event| {
            if matches!(event, ScanEvent::Progress(_)) && !committed.replace(true) {
                choose(&db, "Pack");
            }
        })
        .unwrap();
        assert!(committed.get());
        let stored = stored(&db, &root);
        assert!(PACK_SPLIT.iter().all(|line| stored.contains(&line.to_string())), "{stored:?}");
        assert!(!stored.contains(&PACK_WHOLE[0].to_string()), "{stored:?}");
    }

    #[test]
    fn a_scan_that_cannot_read_the_choices_writes_and_prunes_nothing() {
        let (_temp, root, db) = scan_fixture("unreadable_choices");
        tree(&root, &PACK);
        choose(&db, "Pack");
        scan(&db, &root, false).unwrap();
        // A change that any completed scan would write and prune.
        fs::remove_file(root.join("Pack/A/a.stl")).unwrap();
        tree(&root, &["New/n.stl"]);
        db.lock().unwrap().execute_batch("ALTER TABLE split_folders RENAME TO moved").unwrap();
        for force in [false, true] {
            let before = dump(&db);
            let (log, events) = recorder();
            assert!(scan_index(&db, "lib", &root, &walk_dirs(&root), force, &AtomicBool::new(false), &events).is_none());
            assert_eq!(dump(&db), before, "force {force}");
            assert_eq!(status(&db), "error", "force {force}");
            assert_eq!(*log.borrow(), [done(2, 3, false, "done", 0), "dataset-changed".to_string()], "force {force}");
        }

        // Stopped as well: the stop wins, and no status is written.
        db.lock().unwrap().execute("UPDATE libraries SET status='idle'", []).unwrap();
        let (log, events) = recorder();
        assert!(scan_index(&db, "lib", &root, &walk_dirs(&root), false, &AtomicBool::new(true), &events).is_none());
        assert_eq!(status(&db), "idle");
        assert_eq!(*log.borrow(), [done(2, 3, true, "done", 0), "dataset-changed".to_string()]);
    }

    #[test]
    fn a_scan_splits_a_folder_that_the_released_app_listed_whole() {
        let cases: [(&str, bool, &[&str], &[&str]); 3] = [
            ("loose file models", false, &PACK, &PACK_SPLIT),
            ("only subfolders", false, &["Pack/A/a.stl", "Pack/B/b.stl", "Pack/cover.jpg"], &["Pack/A | A | a.stl", "Pack/B | B | b.stl"]),
            ("cover deleted since", true, &["Pack/A/a.stl", "Pack/B/b.stl", "Pack/cover.jpg"], &["Pack/A | A | a.stl", "Pack/B | B | b.stl"]),
        ];
        assert_eq!(cases.len(), 3);
        for (n, (case, drop_cover, files, expected)) in cases.into_iter().enumerate() {
            let (_temp, root, db) = scan_fixture(&format!("downgrade_{n}"));
            tree(&root, files);
            choose(&db, "Pack");
            // What 2.4.0, which knows no choices, leaves behind: the folder whole, at this
            // scan version, with the fingerprint its own walk computed.
            released::index(&db.lock().unwrap(), "lib", &root, &walk_dirs(&root));
            db.lock().unwrap().execute(
                "INSERT INTO settings (key,value) VALUES ('scan_version:lib', ?1)",
                params![SCAN_VERSION.to_string()],
            ).unwrap();
            assert_eq!(stored(&db, &root).len(), 1, "{case}");
            if drop_cover {
                fs::remove_file(root.join("Pack/cover.jpg")).unwrap();
            }
            scan(&db, &root, false).unwrap();
            assert_eq!(stored(&db, &root), expected, "{case}");
        }
    }

    #[test]
    fn a_batch_cancelled_while_it_waits_for_the_database_writes_nothing() {
        for count in [1usize, 45] {
            let (_temp, root, db) = scan_fixture(&format!("late_batch_{count}"));
            for n in 0..count {
                tree(&root, &[&format!("M{n}/m.stl")]);
            }
            let dirs = walk_dirs(&root);
            let cancel = Arc::new(AtomicBool::new(false));
            let writes = std::rc::Rc::new(Cell::new(0));
            let (stop, seen) = (cancel.clone(), writes.clone());
            // Stopped after every earlier check, right before the batch takes the database.
            let _hook = before_each_write(move |write| {
                if write == Publish::Rows {
                    seen.set(seen.get() + 1);
                    stop.store(true, Ordering::SeqCst);
                }
            });
            let (log, events) = recorder();
            assert!(scan_index(&db, "lib", &root, &dirs, false, &cancel, &events).is_none());
            assert_eq!(writes.get(), 1, "{count} models");
            assert!(stored(&db, &root).is_empty(), "{count} models");
            assert!(!has_pending(&db), "{count} models");
            assert_eq!(*log.borrow(), [done(0, 0, true, "done", 0), "dataset-changed".to_string()]);
        }
    }

    const CLOSED_REPAIR: &str = r#"{"libId":"lib","models":0,"files":0,"done":true,"cancelled":false,"phase":"previews","changed":0}"#;

    #[test]
    fn claims_keep_scans_repairs_and_edits_apart() {
        let flags = std::rc::Rc::new(ScanFlags::default());
        let log = Log::default();
        // The closing event is sent while the claim map is held, so that nothing the
        // displaced repair publishes can follow it.
        let events = {
            let (flags, send) = (flags.clone(), sink(&log));
            move |event| {
                assert!(flags.0.try_lock().is_err(), "an event left the claim map unlocked");
                send(event)
            }
        };
        let stopped = |flag: &Arc<AtomicBool>| flag.load(Ordering::SeqCst);

        // An edit of an idle library; a second one is refused as an edit.
        let edit = flags.claim_edit("lib", &events).unwrap();
        assert_eq!(flags.claim_edit("lib", &events).err(), Some(EditRefusal::Editing));
        assert!(!stopped(&edit));
        // The watcher retries and the startup repair skips.
        let event = Instant::now();
        assert!(matches!(flags.watcher_decision("lib", event, true), WatchDecision::Retry));
        assert!(flags.try_claim("lib").is_none());
        // Stop and eject stop it, without a watcher cutoff.
        assert!(flags.cancel("lib", Some(event)));
        assert!(stopped(&edit));
        assert!(flags.cancel("lib", None));
        flags.release("lib", &edit);
        let WatchDecision::Claimed(watched) = flags.watcher_decision("lib", event, true) else { panic!("an edit's Stop must not drop later events") };
        assert!(log.borrow().is_empty());

        // A scan is refused as a scan, and keeps running.
        assert_eq!(flags.claim_edit("lib", &events).err(), Some(EditRefusal::Scanning));
        assert!(!stopped(&watched));
        flags.release("lib", &watched);
        let manual = flags.fresh("lib");
        assert_eq!(flags.claim_edit("lib", &events).err(), Some(EditRefusal::Scanning));
        assert!(!stopped(&manual));
        flags.release("lib", &manual);
        assert!(log.borrow().is_empty());

        // An edit takes over from a repair and closes its indicator, once.
        let repair = flags.try_claim("lib").unwrap();
        assert!(matches!(flags.watcher_decision("lib", Instant::now(), true), WatchDecision::Retry));
        let edit = flags.claim_edit("lib", &events).unwrap();
        assert!(stopped(&repair));
        assert!(!stopped(&edit));
        assert_eq!(*log.borrow(), [CLOSED_REPAIR]);
        flags.release("lib", &repair);
        assert_eq!(flags.claim_edit("lib", &events).err(), Some(EditRefusal::Editing), "the old release changes nothing");

        // A new scan replaces an edit.
        let manual = flags.fresh("lib");
        assert!(stopped(&edit));
        flags.release("lib", &edit);
        assert_eq!(flags.claim_edit("lib", &events).err(), Some(EditRefusal::Scanning));
        flags.release("lib", &manual);
        assert_eq!(log.borrow().len(), 1);

        assert_eq!(EditRefusal::Scanning.message(), "Trove is scanning this library. Try again when it finishes, or stop the scan first.");
        assert_eq!(EditRefusal::Editing.message(), "Trove is already changing this library. Try again when it finishes.");
    }

    #[test]
    fn stop_writes_idle_and_a_watcher_cutoff_for_scans_only() {
        let (_temp, _root, db) = scan_fixture("stop_status");
        let cases: [(&str, &str, bool); 4] = [
            ("idle", "idle", false),
            ("scan", "idle", true),
            ("repair", "watching", false),
            ("edit", "watching", false),
        ];
        assert_eq!(cases.len(), 4);
        let mut failures = Vec::new();
        for (case, after, cutoff) in cases {
            let flags = ScanFlags::default();
            db.lock().unwrap().execute("UPDATE libraries SET status='watching' WHERE id='lib'", []).unwrap();
            let event = Instant::now();
            let claim = match case {
                "scan" => Some(flags.fresh("lib")),
                "repair" => flags.try_claim("lib"),
                "edit" => flags.claim_edit("lib", &|_| {}).ok(),
                _ => None,
            };
            stop_library(&db, &flags, "lib", Instant::now());
            if status(&db) != after {
                failures.push(format!("{case}: status {}", status(&db)));
            }
            if let Some(claim) = claim {
                if !claim.load(Ordering::SeqCst) {
                    failures.push(format!("{case}: not stopped"));
                }
                flags.release("lib", &claim);
            }
            let dropped = matches!(flags.watcher_decision("lib", event, true), WatchDecision::Drop);
            if dropped != cutoff {
                failures.push(format!("{case}: earlier events dropped: {dropped}"));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    const REPAIR_STARTED: &str = r#"{"libId":"lib","models":1,"files":0,"done":false,"cancelled":false,"phase":"previews","changed":0}"#;

    /// A library with one indexed model and a cached picture for it, which is missing from
    /// disk when `lost`; `pending` is the marker that a picture repair is still due.
    fn repair_fixture(test: &str, lost: bool, pending: bool) -> (TempRoot, Mutex<Connection>) {
        let (temp, root, db) = scan_fixture(test);
        tree(&root, &["M/m.stl"]);
        scan(&db, &root, false).unwrap();
        let cached = temp.0.join("cached.jpg");
        if !lost {
            fs::write(&cached, b"jpg").unwrap();
        }
        db.lock().unwrap().execute("UPDATE models SET thumb=?1", params![cached.to_string_lossy()]).unwrap();
        if !pending {
            db.lock().unwrap().execute("DELETE FROM settings WHERE key=?1", params![pending_key("lib")]).unwrap();
        }
        assert_eq!(has_pending(&db), pending);
        (temp, db)
    }

    fn has_thumb(db: &Mutex<Connection>) -> bool {
        db.lock().unwrap().query_row("SELECT thumb IS NOT NULL FROM models", [], |r| r.get(0)).unwrap()
    }

    fn idle(flags: &ScanFlags) -> bool {
        flags.try_claim("lib").map(|claim| flags.release("lib", &claim)).is_some()
    }

    #[test]
    fn a_repair_renders_only_what_is_pending_or_lost() {
        // (case, picture lost, marker, set up, drive reachable, pictures saved)
        // → (rendered, has a picture, marker, events)
        type Row = (&'static str, bool, bool, &'static str, bool, bool, bool, bool, bool, Vec<String>);
        let started = REPAIR_STARTED.to_string();
        let finished = done(1, 1, false, "done", 0);
        let changed = "dataset-changed".to_string();
        let ran = || vec![started.clone(), finished.clone(), changed.clone()];
        let rows: Vec<Row> = vec![
            ("lost cache, no marker", true, false, "", true, true, true, false, false, [vec![changed.clone()], ran()].concat()),
            ("marker", false, true, "", true, true, true, true, false, ran()),
            ("nothing to do", false, false, "", true, true, false, true, false, vec![]),
            ("previews off", true, true, "UPDATE libraries SET thumbs=0", true, true, false, true, true, vec![]),
            ("library gone", true, true, "gone", true, true, false, true, true, vec![]),
            ("unreachable", false, true, "", false, true, false, true, true, vec![]),
            ("unreachable, lost cache", true, false, "", false, true, false, false, true, vec![changed.clone()]),
            ("failed save", false, true, "", true, false, true, true, true, ran()),
            ("a scan holds it", true, true, "busy", true, true, false, true, true, vec![]),
        ];
        assert_eq!(rows.len(), 9);
        let mut failures = Vec::new();
        for (n, (case, lost, pending, setup, reachable, saved, rendered, pictured, marker, expected)) in rows.into_iter().enumerate() {
            let (_temp, db) = repair_fixture(&format!("repair_row_{n}"), lost, pending);
            let flags = ScanFlags::default();
            let scanning = (setup == "busy").then(|| flags.fresh("lib"));
            let id = if setup == "gone" { "gone" } else { "lib" };
            if setup.starts_with("UPDATE") {
                db.lock().unwrap().execute(setup, []).unwrap();
            }
            let calls = Cell::new(0);
            let (log, send) = recorder();
            // Progress goes out while the claim map is held, and never with the database.
            let events = |event| {
                assert!(db.try_lock().is_ok(), "{case}: an event left with the database held");
                if matches!(event, ScanEvent::Progress(_)) {
                    assert!(flags.0.try_lock().is_err(), "{case}: progress left the claim map unlocked");
                }
                send(event)
            };
            repair_library(&db, id, &flags, &|_| reachable, &|_, _, _, _| {
                calls.set(calls.get() + 1);
                saved
            }, &events);
            let got = (calls.get() == 1, has_thumb(&db), has_pending(&db), log.borrow().clone());
            if got != (rendered, pictured, marker, expected.clone()) {
                failures.push(format!("{case}: got {got:?}, expected {:?}", (rendered, pictured, marker, expected)));
            }
            match scanning {
                Some(scan) => {
                    if idle(&flags) || scan.load(Ordering::SeqCst) {
                        failures.push(format!("{case}: the scan lost its claim"));
                    }
                }
                None => if !idle(&flags) { failures.push(format!("{case}: left claimed")) },
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn a_replaced_repair_writes_and_reports_nothing_more() {
        // Where an edit takes over: just before a write, or while pictures render.
        let points = [Some(Publish::LostThumbs), Some(Publish::Pending), Some(Publish::PendingDone), None];
        let mut failures = Vec::new();
        assert_eq!(points.len(), 4);
        for (n, point) in points.into_iter().enumerate() {
            let lost = point == Some(Publish::LostThumbs);
            let (temp, db) = repair_fixture(&format!("replaced_repair_{n}"), lost, !lost);
            let flags = std::rc::Rc::new(ScanFlags::default());
            let log = Log::default();
            let fired = std::rc::Rc::new(Cell::new(0));
            let _hook = {
                let (flags, log, fired) = (flags.clone(), log.clone(), fired.clone());
                let path = temp.0.join("index.db");
                before_each_write(move |write| {
                    if Some(write) == point {
                        fired.set(fired.get() + 1);
                        if write == Publish::Pending {
                            // The successor has finished the work: the marker must not come back.
                            Connection::open(&path).unwrap()
                                .execute("DELETE FROM settings WHERE key=?1", params![pending_key("lib")])
                                .unwrap();
                        }
                        flags.claim_edit("lib", &sink(&log)).unwrap();
                    }
                })
            };
            repair_library(&db, "lib", &flags, &|_| true, &|_, _, _, events| {
                if point.is_none() {
                    fired.set(fired.get() + 1);
                    flags.claim_edit("lib", &sink(&log)).unwrap();
                    emit_progress(events, "lib", 0, 24, false, false, "previews", 0);
                }
                true
            }, &sink(&log));

            let expected_log: Vec<&str> = match point {
                Some(Publish::LostThumbs) => vec![CLOSED_REPAIR],
                _ => vec![REPAIR_STARTED, CLOSED_REPAIR, "dataset-changed"],
            };
            if fired.get() != 1 {
                failures.push(format!("{point:?}: taken over {} times", fired.get()));
            }
            if *log.borrow() != expected_log {
                failures.push(format!("{point:?}: events {:?}", log.borrow()));
            }
            let (pictured, marker) = (has_thumb(&db), has_pending(&db));
            let expected_marker = matches!(point, Some(Publish::PendingDone) | None);
            if !pictured || marker != expected_marker {
                failures.push(format!("{point:?}: picture {pictured}, marker {marker}"));
            }
            if flags.claim_edit("lib", &|_| {}).err() != Some(EditRefusal::Editing) {
                failures.push(format!("{point:?}: the edit lost its claim"));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn a_stopped_repair_still_closes_its_indicator() {
        let (_temp, db) = repair_fixture("stopped_repair", false, true);
        let flags = ScanFlags::default();
        let (log, events) = recorder();
        let event = Instant::now();
        repair_library(&db, "lib", &flags, &|_| true, &|_, _, _, _| {
            flags.cancel("lib", Some(Instant::now()));
            true
        }, &events);
        assert_eq!(*log.borrow(), [REPAIR_STARTED.to_string(), done(1, 1, true, "done", 0), "dataset-changed".to_string()]);
        assert!(has_pending(&db), "a stopped repair is still due");
        assert!(matches!(flags.watcher_decision("lib", event, true), WatchDecision::Claimed(_)));
    }

    #[test]
    fn a_repair_that_panics_leaves_the_library_free() {
        // (case, what takes the repair over before its renderer panics)
        let cases = ["nothing", "stop", "edit", "scan"];
        assert_eq!(cases.len(), 4);
        let mut failures = Vec::new();
        for case in cases {
            let (_temp, db) = repair_fixture(&format!("panicking_repair_{case}"), false, true);
            let flags = ScanFlags::default();
            let (log, events) = recorder();
            let successor = std::cell::RefCell::new(None);
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                repair_library(&db, "lib", &flags, &|_| true, &|_, _, _, _| {
                    *successor.borrow_mut() = match case {
                        "stop" => {
                            flags.cancel("lib", Some(Instant::now()));
                            None
                        }
                        "edit" => flags.claim_edit("lib", &sink(&log)).ok(),
                        "scan" => Some(flags.fresh("lib")),
                        _ => None,
                    };
                    panic!("renderer")
                }, &events);
            }));
            assert!(outcome.is_err(), "{case}: no panic");

            let closing = match case {
                "edit" => Some(CLOSED_REPAIR.to_string()),
                "scan" => None,
                _ => Some(done(1, 1, false, "done", 0)),
            };
            let expected: Vec<String> = std::iter::once(REPAIR_STARTED.to_string()).chain(closing).collect();
            if *log.borrow() != expected {
                failures.push(format!("{case}: events {:?}", log.borrow()));
            }
            match successor.borrow().as_ref() {
                // The successor keeps its claim.
                Some(claim) => {
                    if claim.load(Ordering::SeqCst) || idle(&flags) {
                        failures.push(format!("{case}: the successor lost its claim"));
                    }
                }
                None => {
                    if !idle(&flags) {
                        failures.push(format!("{case}: still claimed"));
                    }
                }
            }
            if !has_pending(&db) {
                failures.push(format!("{case}: the repair is no longer due"));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    /// A panic while an event is sent happens with the claim map held, which poisons it;
    /// a second panic while the first unwinds would abort the whole test run.
    #[test]
    fn a_repair_whose_events_panic_still_frees_the_library() {
        // (case, whether the closing event panics too)
        let cases = [("progress panics", false), ("closing panics too", true)];
        assert_eq!(cases.len(), 2);
        let mut failures = Vec::new();
        for (n, (case, again)) in cases.into_iter().enumerate() {
            let (_temp, db) = repair_fixture(&format!("panicking_events_{n}"), false, true);
            let flags = ScanFlags::default();
            let (log, send) = recorder();
            let sent = Cell::new(0);
            let events = |event| {
                if matches!(event, ScanEvent::Progress(_)) {
                    sent.set(sent.get() + 1);
                    // The first opens the indicator, the second comes from the renderer.
                    if sent.get() == 2 || (again && sent.get() > 2) {
                        panic!("window");
                    }
                }
                send(event)
            };
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                repair_library(&db, "lib", &flags, &|_| true, &|_, _, _, events| {
                    emit_progress(events, "lib", 0, 24, false, false, "previews", 0);
                    true
                }, &events);
            }));
            assert!(outcome.is_err(), "{case}: no panic");

            let mut expected = vec![REPAIR_STARTED.to_string()];
            if !again {
                expected.push(done(1, 1, false, "done", 0));
            }
            if sent.get() != 3 || *log.borrow() != expected {
                failures.push(format!("{case}: {} sent, events {:?}", sent.get(), log.borrow()));
            }
            if !flags.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).is_empty() {
                failures.push(format!("{case}: still claimed"));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn picture_writes_reach_only_the_job_and_library_that_asked() {
        let mut failures = Vec::new();
        let mut cases = 0;
        for write in [Publish::ImageThumb, Publish::EmbeddedThumb, Publish::StlThumb] {
            // Just before the write, the model moves to another library, or the job is replaced.
            for moved in [true, false] {
                cases += 1;
                let (temp, root, db) = scan_fixture(&format!("picture_write_{cases}"));
                match write {
                    Publish::ImageThumb => {
                        tree(&root, &["M/m.3mf"]);
                        fs::write(root.join("M/cover.png"), plate_png(4, 4)).unwrap();
                    }
                    Publish::EmbeddedThumb => write_plate_project(&root.join("M/m.3mf"), 0, false),
                    _ => write_binary_stl(&root.join("M/m.stl")),
                }
                scan(&db, &root, false).unwrap();
                db.lock().unwrap().execute(
                    "INSERT INTO libraries (id,name,type,path,status,last) VALUES ('other','O','local','/o','idle','')",
                    [],
                ).unwrap();
                let cancel = Arc::new(AtomicBool::new(false));
                let fired = std::rc::Rc::new(Cell::new(0));
                let _hook = {
                    let (cancel, fired, path) = (cancel.clone(), fired.clone(), temp.0.join("index.db"));
                    before_each_write(move |at| {
                        if at == write {
                            fired.set(fired.get() + 1);
                            if moved {
                                Connection::open(&path).unwrap().execute("UPDATE models SET library_id='other'", []).unwrap();
                            } else {
                                cancel.store(true, Ordering::SeqCst);
                            }
                        }
                    })
                };
                generate_image_thumbs(&db, &temp.0.join("thumbs"), "lib", &cancel, &|_| {});
                let pictured = has_thumb(&db);
                if fired.get() != 1 || pictured {
                    failures.push(format!("{write:?}, moved {moved}: {} writes, picture stored: {pictured}", fired.get()));
                }
            }
        }
        assert_eq!(cases, 6);
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    /// Directories whose modification time `collect_tree` is made to fail to read. Shared,
    /// because it reads them on its own threads.
    static UNTIMED: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

    pub(super) fn untimed(dir: &Path) -> bool {
        UNTIMED.lock().unwrap().iter().any(|untimed| untimed == dir)
    }

    /// Entries that are removed while `collect_tree` walks: a file just before its details
    /// are read, a folder once its parent has been listed and before it is listed itself.
    static VANISHING: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

    pub(super) fn before_details(path: &Path) {
        if VANISHING.lock().unwrap().iter().any(|gone| gone == path) && path.is_file() {
            fs::remove_file(path).unwrap();
        }
    }

    pub(super) fn after_listing(dir: &Path) {
        for gone in VANISHING.lock().unwrap().iter() {
            if gone.parent() == Some(dir) && gone.is_dir() {
                fs::remove_dir_all(gone).unwrap();
            }
        }
    }

    fn walked(root: &Path) -> (Vec<String>, WalkReport) {
        let found = Arc::new(Mutex::new(Vec::new()));
        let sink = found.clone();
        let base = root.to_path_buf();
        let report = collect_tree(root, Arc::new(AtomicBool::new(false)), 4, Arc::new(move |dir, files, mtime| {
            let dir = dir.strip_prefix(&base).unwrap_or(&dir).to_string_lossy().into_owned();
            let timed = if mtime > 0 { "" } else { " untimed" };
            sink.lock().unwrap().push(format!("{dir}: {}{timed}", files.len()));
        }));
        let mut found = found.lock().unwrap().clone();
        found.sort();
        (found, report)
    }

    #[cfg(unix)]
    #[test]
    fn a_walk_reports_what_it_could_not_read() {
        use std::io::ErrorKind::{NotFound, Other, PermissionDenied};
        use std::os::unix::fs::{symlink, PermissionsExt};

        let mode = |path: &Path, mode| fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        // (case, root below the fixture, directory whose mode is taken away and that mode,
        //  directories walked, unreadable paths, errors as (path, kind); "" is the root)
        type Row = (&'static str, &'static str, Option<(&'static str, u32)>, &'static [&'static str], &'static [&'static str], Vec<(&'static str, std::io::ErrorKind)>);
        const WHOLE: [&str; 3] = [": 1", "listed: 2", "locked: 1"];
        let rows: Vec<Row> = vec![
            ("read whole", "", None, &WHOLE, &[], vec![]),
            ("folder that can't be listed", "", Some(("locked", 0o000)), &[": 1", "listed: 2"], &["locked"], vec![]),
            ("entries that can't be read", "", Some(("listed", 0o444)), &[": 1", "locked: 1"], &["listed/b.stl", "listed/c.stl"], vec![]),
            ("root that can't be listed", "", Some(("", 0o000)), &[], &[], vec![("", PermissionDenied)]),
            ("missing root", "gone", None, &[], &[], vec![("", NotFound)]),
            ("root that is a file", "a.stl", None, &[], &[], vec![("", Other)]),
            ("linked root", "../link", None, &WHOLE, &[], vec![]),
        ];
        assert_eq!(rows.len(), 7);
        let mut failures = Vec::new();
        for (n, (case, below, taken, dirs, unreadable, errors)) in rows.into_iter().enumerate() {
            let (temp, root, _db) = scan_fixture(&format!("walk_report_{n}"));
            tree(&root, &["a.stl", "listed/b.stl", "listed/c.stl", "locked/d.stl"]);
            symlink(&root, temp.0.join("link")).unwrap();
            let walk_root = if below.is_empty() { root.clone() } else if below == "../link" { temp.0.join("link") } else { root.join(below) };
            let locked = taken.map(|(rel, bits)| {
                let path = if rel.is_empty() { root.clone() } else { root.join(rel) };
                mode(&path, bits);
                path
            });
            // Permissions don't stop the superuser, so these rows would prove nothing.
            let superuser = taken.is_some() && {
                let probe = temp.0.join("probe");
                fs::create_dir(&probe).unwrap();
                mode(&probe, 0o000);
                let listed = fs::read_dir(&probe).is_ok();
                mode(&probe, 0o755);
                listed
            };
            let (found, report) = walked(&walk_root);
            if let Some(path) = &locked {
                mode(path, 0o755);
            }
            if superuser {
                eprintln!("skipped, running as superuser: {case}");
                continue;
            }
            let mut got_unreadable = report.unreadable.clone();
            got_unreadable.sort();
            let want_unreadable: Vec<PathBuf> = unreadable.iter().map(|rel| walk_root.join(rel)).collect();
            let want_errors: Vec<WalkError> = errors.iter().map(|(_, kind)| WalkError { path: Some(walk_root.clone()), kind: *kind }).collect();
            // A root that is a file is walked as its parent's only entry.
            let dirs_match = below == "a.stl" || found == dirs;
            if !dirs_match || got_unreadable != want_unreadable || report.errors != want_errors {
                failures.push(format!("{case}: walked {found:?}, unreadable {got_unreadable:?}, errors {:?}", report.errors));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn a_walk_reports_an_untimed_folder_and_a_listing_that_broke_off() {
        use std::io::ErrorKind::{NotFound, Other, PermissionDenied};
        let (_temp, root, _db) = scan_fixture("walk_untimed");
        tree(&root, &["a.stl", "M/b.stl"]);
        UNTIMED.lock().unwrap().push(root.join("M"));
        let (found, report) = walked(&root);
        // A scan goes on with a time of zero, as before.
        assert_eq!(found, [": 1", "M: 1 untimed"]);
        assert_eq!(report.errors, [WalkError { path: Some(root.join("M")), kind: PermissionDenied }]);
        assert!(report.unreadable.is_empty());

        let mut report = WalkReport::default();
        report.note(&root, None, Other);
        report.note(&root, Some(&root.join("vanished")), NotFound);
        report.note(&root, Some(&root.join("denied")), PermissionDenied);
        assert_eq!(report.errors, [WalkError { path: None, kind: Other }]);
        // The walk had both names, so neither counts as absent.
        assert_eq!(report.unreadable, [root.join("vanished"), root.join("denied")]);
    }

    #[test]
    fn a_walk_reports_what_vanished_after_it_was_named() {
        // (case, what is removed during the walk, directories walked)
        let cases: [(&str, &str, &[&str]); 2] = [
            ("entry gone before its details are read", "M/gone.stl", &[": 1", "M/Sub: 1", "M: 1"]),
            ("folder gone before it is listed", "M/Sub", &[": 1", "M: 2"]),
        ];
        assert_eq!(cases.len(), 2);
        let mut failures = Vec::new();
        for (n, (case, gone, dirs)) in cases.into_iter().enumerate() {
            let (_temp, root, _db) = scan_fixture(&format!("walk_vanished_{n}"));
            tree(&root, &["a.stl", "M/b.stl", "M/gone.stl", "M/Sub/c.stl"]);
            VANISHING.lock().unwrap().push(root.join(gone));
            let (found, report) = walked(&root);
            assert!(!root.join(gone).exists(), "{case}: nothing was removed");
            if found != dirs || report.unreadable != [root.join(gone)] || !report.errors.is_empty() {
                failures.push(format!("{case}: walked {found:?}, unreadable {:?}, errors {:?}", report.unreadable, report.errors));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn split_choices_table_is_added_on_upgrade_and_kept() {
        let (temp, _root, db) = scan_fixture("split_table");
        let path = temp.0.join("index.db");
        // As a database written before the table existed.
        db.lock().unwrap().execute_batch("DROP TABLE IF EXISTS split_folders").unwrap();
        drop(db);
        let conn = crate::db::open(&path).unwrap();
        conn.execute("INSERT INTO split_folders (library_id, rel_path) VALUES ('lib', 'Pack')", []).unwrap();
        assert!(conn.execute("INSERT INTO split_folders (library_id, rel_path) VALUES ('lib', 'Pack')", []).is_err());
        drop(conn);
        let conn = crate::db::open(&path).unwrap();
        conn.execute("DELETE FROM libraries WHERE id='lib'", []).unwrap();
        let kept: String = conn.query_row("SELECT rel_path FROM split_folders WHERE library_id='lib'", [], |r| r.get(0)).unwrap();
        assert_eq!(kept, "Pack", "a choice outlives its library row");
    }

    /// Paths whose details the look for a chosen folder is made to fail to read.
    static UNSTATABLE: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

    pub(super) fn unstatable(path: &Path) -> bool {
        UNSTATABLE.lock().unwrap().iter().any(|failing| failing == path)
    }

    /// Folders whose walk, made by an edit, loses a listing without naming an entry.
    static BROKEN_WALKS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
    /// Folders whose walk, made by an edit, fails outright.
    static FAILING_WALKS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

    pub(super) fn during_edit_walk(dir: &Path) {
        let fails = FAILING_WALKS.lock().unwrap().iter().any(|failing| failing == dir);
        assert!(!fails, "walk");
    }

    pub(super) fn after_edit_walk(dir: &Path, mut report: WalkReport) -> WalkReport {
        if BROKEN_WALKS.lock().unwrap().iter().any(|broken| broken == dir) {
            report.errors.push(WalkError { path: None, kind: std::io::ErrorKind::Other });
        }
        report
    }

    thread_local! {
        static AFTER_CHECK: std::cell::RefCell<Option<Box<dyn FnMut()>>> = const { std::cell::RefCell::new(None) };
    }

    /// Called by an edit that holds the database and has seen that it still owns the library.
    pub(super) fn after_edit_check() {
        AFTER_CHECK.with(|hook| if let Some(hook) = hook.borrow_mut().as_mut() { hook() });
    }

    struct Checked;
    impl Drop for Checked {
        fn drop(&mut self) { AFTER_CHECK.with(|hook| *hook.borrow_mut() = None); }
    }

    fn after_each_check(hook: impl FnMut() + 'static) -> Checked {
        AFTER_CHECK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
        Checked
    }

    /// A database an edit is watched against, and at each step reached whether it was free.
    type Watch = (Arc<Mutex<Connection>>, Vec<(&'static str, bool)>);

    thread_local! {
        static WATCH: std::cell::RefCell<Option<Watch>> = const { std::cell::RefCell::new(None) };
    }

    /// Called by an edit at the steps it must take without holding the database.
    pub(super) fn edit_step(step: &'static str) {
        WATCH.with(|watch| {
            if let Some((db, seen)) = watch.borrow_mut().as_mut() {
                seen.push((step, db.try_lock().is_ok()));
            }
        });
    }

    struct Watching;
    impl Watching {
        /// The steps reached since the last call.
        fn take(&self) -> Vec<(&'static str, bool)> {
            WATCH.with(|watch| watch.borrow_mut().as_mut().map_or_else(Vec::new, |(_, seen)| std::mem::take(seen)))
        }
    }
    impl Drop for Watching {
        fn drop(&mut self) { WATCH.with(|watch| *watch.borrow_mut() = None); }
    }

    /// Watch `db` through the edits made on this thread while the result lives.
    fn watch(db: Arc<Mutex<Connection>>) -> Watching {
        WATCH.with(|watch| *watch.borrow_mut() = Some((db, Vec::new())));
        Watching
    }

    // ── split and regroup ────────────────────────────────────────────────────

    /// A library on disk that has been scanned once.
    fn indexed(test: &str, files: &[&str]) -> (TempRoot, PathBuf, Mutex<Connection>) {
        let (temp, root, db) = scan_fixture(test);
        tree(&root, files);
        scan(&db, &root, false).unwrap();
        (temp, root, db)
    }

    /// The id of the folder model at `rel`.
    fn folder_id(root: &Path, rel: &str) -> String {
        ModelKey { dir: &folder_path(root, rel).unwrap(), stem: None }.id()
    }

    /// The id of the file model for `stem` in the split folder at `rel`.
    fn file_model_id(root: &Path, rel: &str, stem: &str) -> String {
        ModelKey { dir: &folder_path(root, rel).unwrap(), stem: Some(stem) }.id()
    }

    /// An edit with nothing else going on.
    fn edit(db: &Mutex<Connection>, what: FolderEdit) -> Result<SplitChange, &'static str> {
        edit_folder(db, &ScanFlags::default(), "lib", what, &|_| {}, &|| {})
    }

    fn split(db: &Mutex<Connection>, root: &Path, rel: &str) -> Result<SplitChange, &'static str> {
        edit(db, FolderEdit::Split(&folder_id(root, rel)))
    }

    fn regroup(db: &Mutex<Connection>, rel: &str) -> Result<SplitChange, &'static str> {
        edit(db, FolderEdit::Regroup(rel))
    }

    fn changed(rel: &str, models: u32, model_id: Option<String>) -> SplitChange {
        SplitChange { lib: "lib".into(), rel: rel.into(), outcome: "done", models, model_id }
    }

    fn forgotten(rel: &str) -> SplitChange {
        SplitChange { lib: "lib".into(), rel: rel.into(), outcome: "forgotten", models: 0, model_id: None }
    }

    /// Every row of every table, the search rows included.
    fn everything(db: &Mutex<Connection>) -> Vec<String> {
        let conn = db.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let tables: Vec<String> = conn
            .prepare("SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'search_fts_%' AND name NOT LIKE 'sqlite_%' ORDER BY name")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(tables.len() >= 11, "{tables:?}");
        let mut out = Vec::new();
        for table in tables {
            let mut st = conn.prepare(&format!("SELECT rowid, * FROM {table} ORDER BY rowid")).unwrap();
            let width = st.column_count();
            let rows = st
                .query_map([], |r| {
                    (0..width).map(|i| r.get::<_, rusqlite::types::Value>(i)).collect::<rusqlite::Result<Vec<_>>>()
                })
                .unwrap();
            for row in rows {
                out.push(format!("{table}: {:?}", row.unwrap()));
            }
        }
        out
    }

    fn chosen(db: &Mutex<Connection>) -> Vec<String> {
        let conn = db.lock().unwrap();
        let mut st = conn.prepare("SELECT rel_path FROM split_folders WHERE library_id='lib' ORDER BY rel_path").unwrap();
        let rows = st.query_map([], |r| r.get(0)).unwrap().collect::<rusqlite::Result<_>>().unwrap();
        rows
    }

    /// The index as it would be in any database: rows without their row numbers, and each
    /// search row with what it points at.
    fn portable(db: &Mutex<Connection>) -> Vec<String> {
        let conn = db.lock().unwrap();
        let mut out = Vec::new();
        for sql in [
            "SELECT * FROM models",
            "SELECT model_id, name, type, size, path, is_part, geometry, color FROM files",
            "SELECT * FROM tags",
            "SELECT * FROM names WHERE (kind='creator' AND id IN (SELECT creator FROM models)) OR (kind='collection' AND id IN (SELECT collection FROM models))",
            "SELECT s.kind, f.model_id, f.path, s.text FROM search_fts s JOIN files f ON s.kind='file' AND f.id=s.ref_id",
            "SELECT s.kind, m.id, s.text FROM search_fts s JOIN models m ON s.kind='folder' AND m.id=s.ref_id",
            "SELECT COUNT(*) FROM search_fts",
            "SELECT * FROM split_folders",
        ] {
            let mut st = conn.prepare(sql).unwrap();
            let width = st.column_count();
            let rows = st
                .query_map([], |r| {
                    (0..width).map(|i| r.get::<_, rusqlite::types::Value>(i)).collect::<rusqlite::Result<Vec<_>>>()
                })
                .unwrap();
            let mut rows: Vec<String> = rows.map(|row| format!("{sql}: {:?}", row.unwrap())).collect();
            rows.sort();
            out.append(&mut rows);
        }
        out
    }

    /// Every search row as kind, typed id and text, sorted.
    fn search_rows(conn: &Connection) -> Vec<String> {
        let mut statement = conn.prepare("SELECT kind, ref_id, text FROM search_fts").unwrap();
        let mut rows: Vec<String> = statement
            .query_map([], |r| {
                Ok(format!("{} {:?} {}", r.get::<_, String>(0)?, r.get::<_, rusqlite::types::Value>(1)?, r.get::<_, String>(2)?))
            })
            .unwrap()
            .map(|row| row.unwrap())
            .collect();
        rows.sort();
        rows
    }

    /// What is wrong with the search rows: every live file and model has exactly one, under
    /// its own type of value, and no row is left over.
    fn search_faults(db: &Mutex<Connection>) -> Vec<String> {
        let conn = db.lock().unwrap();
        let list = |sql: &str| -> Vec<String> {
            let mut st = conn.prepare(sql).unwrap();
            let mut rows: Vec<String> = st
                .query_map([], |r| {
                    Ok(format!("{:?} {:?}", r.get::<_, rusqlite::types::Value>(0)?, r.get::<_, rusqlite::types::Value>(1)?))
                })
                .unwrap()
                .map(|row| row.unwrap())
                .collect();
            rows.sort();
            rows
        };
        let want = list("SELECT 'file', id FROM files UNION ALL SELECT 'folder', id FROM models");
        let got = list("SELECT kind, ref_id FROM search_fts");
        if want == got {
            return Vec::new();
        }
        vec![format!("search rows: {} for {} live rows. missing {:?}, extra {:?}", got.len(), want.len(),
            want.iter().filter(|row| !got.contains(row)).collect::<Vec<_>>(),
            got.iter().filter(|row| !want.contains(row)).collect::<Vec<_>>())]
    }

    /// The index a forced scan writes for this library with these choices.
    fn forced(temp: &TempRoot, root: &Path, rels: &[&str]) -> Vec<String> {
        let path = temp.0.join("forced.db");
        let _ = fs::remove_file(&path);
        let db = library_db(&path, root);
        for rel in rels {
            choose(&db, rel);
        }
        scan(&db, root, true).unwrap();
        portable(&db)
    }

    #[test]
    fn a_split_or_regroup_writes_what_a_forced_scan_writes() {
        let cases: [(&str, &str, &[&str], u32); 2] = [
            ("nested", "Creator/Series", &[
                "Creator/Series/cover.jpg",
                "Creator/Series/Hook_supported.stl",
                "Creator/Series/Hook_supported.3mf",
                "Creator/Series/notes.txt",
                "Creator/Series/Scene.blend",
                "Creator/Series/Dragon PLA/STLs/body.stl",
                "Creator/Series/Dragon PLA/render.png",
                "Creator/Series/STL/part.stl",
                "Creator/Series/Set/Tiles/a.stl",
                "Creator/Series/Set/Tiles/b.obj",
                "Creator/Other/o.stl",
            ], 5),
            ("the library root", "", &["cover.jpg", "Hook.stl", "Hook.jpg", "Arms/left.stl", "Arms/right.stl"], 2),
        ];
        assert_eq!(cases.len(), 2);
        let mut failures = Vec::new();
        for (n, (case, rel, files, members)) in cases.into_iter().enumerate() {
            let (temp, root, db) = indexed(&format!("parity_{n}"), files);
            let whole = portable(&db);

            let done = split(&db, &root, rel);
            if done != Ok(changed(rel, members, None)) {
                failures.push(format!("{case}: split returned {done:?}"));
                continue;
            }
            let (want, got) = (forced(&temp, &root, &[rel]), portable(&db));
            if got != want {
                failures.push(format!("{case}: after split. missing {:#?} extra {:#?}",
                    want.iter().filter(|row| !got.contains(row)).collect::<Vec<_>>(),
                    got.iter().filter(|row| !want.contains(row)).collect::<Vec<_>>()));
            }
            if !has_pending(&db) {
                failures.push(format!("{case}: no pictures pending"));
            }

            let done = regroup(&db, rel);
            if done != Ok(changed(rel, 1, Some(folder_id(&root, rel)))) {
                failures.push(format!("{case}: regroup returned {done:?}"));
                continue;
            }
            let (want, got) = (forced(&temp, &root, &[]), portable(&db));
            if got != want || got != whole {
                failures.push(format!("{case}: after regroup. missing {:#?} extra {:#?}",
                    want.iter().filter(|row| !got.contains(row)).collect::<Vec<_>>(),
                    got.iter().filter(|row| !want.contains(row)).collect::<Vec<_>>()));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[cfg(unix)]
    fn set_mode(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    /// Permissions don't stop the superuser, so rows that take them away would prove nothing.
    #[cfg(unix)]
    fn superuser(temp: &TempRoot) -> bool {
        let probe = temp.0.join("probe");
        fs::create_dir(&probe).unwrap();
        set_mode(&probe, 0o000);
        let listed = fs::read_dir(&probe).is_ok();
        set_mode(&probe, 0o755);
        fs::remove_dir(&probe).unwrap();
        listed
    }

    /// Makes a failure in the library for one row; returns what to give its mode back to.
    type Break = fn(&TempRoot, &Path) -> Vec<PathBuf>;

    #[cfg(unix)]
    #[test]
    fn a_folder_that_cannot_be_read_whole_is_left_as_it_is() {
        const FILES: [&str; 7] = [
            "Top/Pack/cover.jpg", "Top/Pack/Hook.stl", "Top/Pack/A/a.stl", "Top/Pack/B/deep/b.stl", "Top/other.txt", "Keep/k.stl",
            "Top/Pack/A/renders/r.png",
        ];
        const F: &str = "Top/Pack";
        // (case, what goes wrong, whether permissions are what stops the reading)
        let cases: [(&str, Break, bool); 17] = [
            ("indexed pictures that can't be listed", |_, root| {
                set_mode(&root.join(F).join("A/renders"), 0o000);
                vec![root.join(F).join("A/renders")]
            }, true),
            ("empty mount", |temp, root| {
                fs::rename(root, temp.0.join("away")).unwrap();
                fs::create_dir(root).unwrap();
                vec![]
            }, false),
            ("no mount", |temp, root| {
                fs::rename(root, temp.0.join("away")).unwrap();
                vec![]
            }, false),
            ("folder that can't be listed", |_, root| {
                set_mode(&root.join(F), 0o000);
                vec![root.join(F)]
            }, true),
            ("folder whose details can't be read", |_, root| {
                UNSTATABLE.lock().unwrap().push(root.join(F));
                vec![]
            }, false),
            ("folder with files and no readable time", |_, root| {
                UNTIMED.lock().unwrap().push(root.join(F).join("A"));
                vec![]
            }, false),
            ("listing that broke off", |_, root| {
                BROKEN_WALKS.lock().unwrap().push(root.join(F));
                vec![]
            }, false),
            ("walk that failed", |_, root| {
                FAILING_WALKS.lock().unwrap().push(root.join(F));
                vec![]
            }, false),
            ("a file where the folder was", |temp, root| {
                fs::rename(root.join(F), temp.0.join("away")).unwrap();
                fs::write(root.join(F), b"x").unwrap();
                vec![]
            }, false),
            ("indexed folder that can't be listed", |_, root| {
                set_mode(&root.join(F).join("A"), 0o000);
                vec![root.join(F).join("A")]
            }, true),
            ("indexed file whose details can't be read", |_, root| {
                set_mode(&root.join(F).join("A"), 0o444);
                vec![root.join(F).join("A")]
            }, true),
            ("folder above indexed files whose details can't be read", |_, root| {
                set_mode(&root.join(F).join("B"), 0o444);
                vec![root.join(F).join("B")]
            }, true),
            ("missing, under a folder that can't be listed", |temp, root| {
                fs::rename(root.join(F), temp.0.join("away")).unwrap();
                set_mode(&root.join("Top"), 0o111);
                vec![root.join("Top")]
            }, true),
            ("empty, under a folder that can't be listed", |temp, root| {
                fs::rename(root.join(F), temp.0.join("away")).unwrap();
                fs::create_dir(root.join(F)).unwrap();
                set_mode(&root.join("Top"), 0o111);
                vec![root.join("Top")]
            }, true),
            ("a root that can't be listed", |_, root| {
                set_mode(root, 0o111);
                vec![root.to_path_buf()]
            }, true),
            ("indexed file that vanishes during the walk", |_, root| {
                VANISHING.lock().unwrap().push(root.join(F).join("A/a.stl"));
                vec![]
            }, false),
            ("indexed folder that vanishes during the walk", |_, root| {
                VANISHING.lock().unwrap().push(root.join(F).join("B"));
                vec![]
            }, false),
        ];
        assert_eq!(cases.len(), 17);
        let mut failures = Vec::new();
        for (n, (case, broken, permissions)) in cases.into_iter().enumerate() {
            for splitting in [true, false] {
                let (temp, root, db) = indexed(&format!("unreadable_{n}_{splitting}"), &FILES);
                if !splitting {
                    split(&db, &root, F).unwrap();
                }
                if permissions && superuser(&temp) {
                    eprintln!("skipped, running as superuser: {case}");
                    continue;
                }
                // A root that can't be listed, or an empty one, matters only where the
                // folder has nothing to show for itself.
                if case == "a root that can't be listed" {
                    fs::rename(root.join(F), temp.0.join("gone")).unwrap();
                }
                let restore = broken(&temp, &root);
                let before = everything(&db);
                let got = if splitting { split(&db, &root, F) } else { regroup(&db, F) };
                for path in restore {
                    set_mode(&path, 0o755);
                }
                if got != Err(FOLDER_UNREADABLE) || everything(&db) != before {
                    failures.push(format!("{case}, splitting {splitting}: {got:?}, unchanged {}", everything(&db) == before));
                }
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn unreadable_non_utf8_paths_are_compared_as_indexed() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        const F: &str = "Top/Pack";
        let cases = ["indexed folder", "indexed file", "indexed deep folder", "new folder"];
        let mut failures = Vec::new();
        for (n, case) in cases.into_iter().enumerate() {
            for splitting in [true, false] {
                let (temp, root, db) = scan_fixture(&format!("non_utf8_{n}_{splitting}"));
                assert!(!superuser(&temp), "this test needs a user that permissions stop");
                tree(&root, &["Top/Pack/cover.jpg", "Top/Pack/Hook.stl", "Top/Pack/A/a.stl", "Top/Pack/B/b.stl"]);
                let cafe = root.join(F).join(OsStr::from_bytes(b"Caf\xe9"));
                let file = root.join(F).join("FileOnly").join(OsStr::from_bytes(b"caf\xe9.stl"));
                let target = match n {
                    0 => cafe.join("piece.stl"),
                    1 => file.clone(),
                    2 => cafe.join("deep/piece.stl"),
                    _ => cafe.join("piece.stl"),
                };
                if n != 3 {
                    fs::create_dir_all(target.parent().unwrap()).unwrap();
                    fs::write(&target, b"x").unwrap();
                }
                scan(&db, &root, false).unwrap();
                if !splitting {
                    split(&db, &root, F).unwrap();
                }
                let stored = target.to_string_lossy().into_owned();
                assert!(stored.contains('\u{fffd}'));
                let present: bool = db.lock().unwrap().query_row(
                    "SELECT EXISTS(SELECT 1 FROM files WHERE path=?1)", params![stored], |r| r.get(0),
                ).unwrap();
                assert_eq!(present, n != 3, "{case}, splitting {splitting}: indexed path");
                if n == 3 {
                    fs::create_dir_all(target.parent().unwrap()).unwrap();
                    fs::write(&target, b"x").unwrap();
                }
                let locked = match n {
                    0 | 3 => cafe,
                    1 => file.parent().unwrap().to_path_buf(),
                    _ => cafe.join("deep"),
                };
                set_mode(&locked, if n == 1 { 0o444 } else { 0o000 });
                let before = everything(&db);
                let got = if splitting { split(&db, &root, F) } else { regroup(&db, F) };
                set_mode(&locked, 0o755);
                let unchanged = everything(&db) == before;
                let expected = if splitting { changed(F, 3, None) } else { changed(F, 1, Some(folder_id(&root, F))) };
                if (n != 3 && (got != Err(FOLDER_UNREADABLE) || !unchanged))
                    || (n == 3 && got != Ok(expected)) {
                    failures.push(format!("{case}, splitting {splitting}: {got:?}, unchanged {unchanged}"));
                }
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[cfg(unix)]
    #[test]
    fn something_unreadable_that_is_not_indexed_is_left_out() {
        const F: &str = "Pack";
        const FILES: [&str; 4] = ["Pack/cover.jpg", "Pack/Hook.stl", "Pack/A/a.stl", "PackB/b.stl"];
        let cases: [(&str, &str, u32); 4] = [
            ("a new folder that can't be listed", "Pack/New", 0o000),
            ("a new entry whose details can't be read", "Pack/New", 0o444),
            // Their names begin like indexed ones without holding them.
            ("a folder named like the start of an indexed one", "Pack/Hook", 0o000),
            ("a folder named like the start of an indexed folder", "Pack/A.old", 0o000),
        ];
        assert_eq!(cases.len(), 4);
        let mut failures = Vec::new();
        for (n, (case, locked, mode)) in cases.into_iter().enumerate() {
            let (temp, root, db) = indexed(&format!("unindexed_{n}"), &FILES);
            assert!(!superuser(&temp), "this test needs a user that permissions stop");
            // A file and a folder inside, so that without details it fails for both.
            fs::create_dir_all(root.join(locked).join("sub")).unwrap();
            fs::write(root.join(locked).join("x.txt"), b"x").unwrap();
            fs::write(root.join(locked).join("sub/y.txt"), b"y").unwrap();
            set_mode(&root.join(locked), mode);
            let first = split(&db, &root, F);
            let second = regroup(&db, F);
            set_mode(&root.join(locked), 0o755);
            if first != Ok(changed(F, 2, None)) || second != Ok(changed(F, 1, Some(folder_id(&root, F)))) {
                failures.push(format!("{case}: {first:?}, {second:?}"));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_folder_is_compared_by_whole_names() {
        // `A` is empty as far as the index knows; `AB` beside it is not.
        let (temp, root, db) = indexed("whole_names", &["Pack/cover.jpg", "Pack/AB/a.stl", "Pack/AC/c.stl"]);
        assert!(!superuser(&temp), "this test needs a user that permissions stop");
        fs::create_dir(root.join("Pack/A")).unwrap();
        set_mode(&root.join("Pack/A"), 0o000);
        let got = split(&db, &root, "Pack");
        set_mode(&root.join("Pack/A"), 0o755);
        assert_eq!(got, Ok(changed("Pack", 2, None)));
    }

    #[cfg(unix)]
    #[test]
    fn indexed_files_that_cannot_be_read_keep_a_split_from_being_forgotten() {
        // (case, whether a folder above holds the files as one model again)
        let cases = [("nothing else to list", false), ("held by a folder above", true)];
        assert_eq!(cases.len(), 2);
        let mut failures = Vec::new();
        for (n, (case, dormant)) in cases.into_iter().enumerate() {
            let (temp, root, db) = indexed(&format!("no_forget_{n}"), &["Top/Pack/cover.jpg", "Top/Pack/A/a.stl", "Top/Pack/B/b.stl"]);
            assert!(!superuser(&temp), "this test needs a user that permissions stop");
            split(&db, &root, "Top/Pack").unwrap();
            if dormant {
                tree(&root, &["Top/cover.jpg"]);
                scan(&db, &root, false).unwrap();
            }
            // Every model file below the folder is out of reach, so none is seen.
            let locked = [root.join("Top/Pack/A"), root.join("Top/Pack/B")];
            locked.iter().for_each(|path| set_mode(path, 0o000));
            let before = everything(&db);
            let got = regroup(&db, "Top/Pack");
            locked.iter().for_each(|path| set_mode(path, 0o755));
            if got != Err(FOLDER_UNREADABLE) || everything(&db) != before {
                failures.push(format!("{case}: {got:?}, unchanged {}", everything(&db) == before));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn every_unreadable_path_is_compared_with_the_index() {
        let (_temp, root, db) = indexed("every_path", &["Pack/A/a.stl"]);
        let conn = db.lock().unwrap();
        let at = |rel: &str| folder_path(&root, rel).unwrap();
        // The indexed one is neither first nor last.
        assert!(indexed_below(&conn, "lib", &[at("Pack/New"), at("Pack/A"), at("Pack/Other")]).unwrap());
        assert!(!indexed_below(&conn, "lib", &[at("Pack/New"), at("Pack/Other")]).unwrap());
    }

    #[test]
    fn a_folder_that_is_gone_or_holds_too_little_is_not_split() {
        // (case, what is left of the folder, the message)
        type Left = &'static [&'static str];
        let cases: [(&str, Option<Left>, &str); 6] = [
            ("gone", None, INDEX_CHANGED),
            ("empty", Some(&[]), TOO_FEW_MODELS),
            ("pictures only", Some(&["cover.jpg", "A/a.png"]), TOO_FEW_MODELS),
            ("one model", Some(&["cover.jpg", "A/a.stl"]), TOO_FEW_MODELS),
            ("one file model", Some(&["cover.jpg", "Hook.stl", "Hook.3mf"]), TOO_FEW_MODELS),
            ("nothing a model is made of", Some(&["notes.txt"]), TOO_FEW_MODELS),
        ];
        assert_eq!(cases.len(), 6);
        let mut failures = Vec::new();
        for (n, (case, left, message)) in cases.into_iter().enumerate() {
            let (temp, root, db) = indexed(&format!("too_little_{n}"), &["Pack/cover.jpg", "Pack/A/a.stl", "Pack/B/b.stl", "Keep/k.stl"]);
            fs::rename(root.join("Pack"), temp.0.join("away")).unwrap();
            if let Some(files) = left {
                fs::create_dir(root.join("Pack")).unwrap();
                tree(&root.join("Pack"), files);
            }
            let before = everything(&db);
            let got = split(&db, &root, "Pack");
            if got != Err(message) || everything(&db) != before {
                failures.push(format!("{case}: {got:?}, unchanged {}", everything(&db) == before));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn a_split_of_a_folder_that_is_gone_is_forgotten_and_nothing_else() {
        // (case, what is left of the folder, whether a folder above is listed whole)
        type Left = &'static [&'static str];
        let cases: [(&str, Option<Left>, bool); 7] = [
            ("gone", None, false),
            ("empty", Some(&[]), false),
            ("pictures only", Some(&["cover.jpg", "A/a.png"]), false),
            ("dormant and gone", None, true),
            ("dormant and empty", Some(&[]), true),
            ("dormant and whole", Some(&["cover.jpg", "A/a.stl", "B/b.stl"]), true),
            ("its parent gone too", None, false),
        ];
        assert_eq!(cases.len(), 7);
        let mut failures = Vec::new();
        for (n, (case, left, dormant)) in cases.into_iter().enumerate() {
            let (temp, root, db) = indexed(&format!("forget_{n}"), &["Top/Pack/cover.jpg", "Top/Pack/A/a.stl", "Top/Pack/B/b.stl", "Keep/k.stl"]);
            split(&db, &root, "Top/Pack").unwrap();
            // Choices inside it go with it; one beside it that shares its first letters stays.
            choose(&db, "Top/Pack/A");
            choose(&db, "Top/PackB");
            if dormant {
                tree(&root, &["Top/cover.jpg"]);
                scan(&db, &root, false).unwrap();
            }
            fs::rename(root.join("Top/Pack"), temp.0.join("away")).unwrap();
            if let Some(files) = left {
                fs::create_dir(root.join("Top/Pack")).unwrap();
                tree(&root.join("Top/Pack"), files);
            }
            if case == "its parent gone too" {
                fs::remove_dir(root.join("Top")).unwrap();
            }
            // Another library with choices under the same keys.
            add_library_row(&db, "other", &temp.0.join("other"));
            db.lock().unwrap()
                .execute("INSERT INTO split_folders (library_id, rel_path) VALUES ('other','Top/Pack'), ('other','Top/Pack/A')", [])
                .unwrap();
            // Every row but this library's choices: the other library's are all among them.
            let without_choices = |db| -> Vec<String> {
                everything(db).into_iter()
                    .filter(|row| !(row.starts_with("split_folders") && row.contains("Text(\"lib\")")))
                    .collect()
            };
            let before = without_choices(&db);
            let got = regroup(&db, "Top/Pack");
            if got != Ok(forgotten("Top/Pack")) || chosen(&db) != ["Top/PackB"] || without_choices(&db) != before {
                failures.push(format!("{case}: {got:?}, choices {:?}, other rows unchanged {}", chosen(&db), without_choices(&db) == before));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn an_edit_walks_and_groups_with_the_database_free() {
        let (_temp, root, db) = indexed("edit_unlocked", &["Pack/cover.jpg", "Pack/A/a.stl", "Pack/B/b.stl"]);
        let db = Arc::new(db);
        let watching = watch(db.clone());
        let free = [("walk", true), ("group", true)];
        assert_eq!(split(&db, &root, "Pack"), Ok(changed("Pack", 2, None)));
        assert_eq!(watching.take(), free, "split");
        assert_eq!(regroup(&db, "Pack"), Ok(changed("Pack", 1, Some(folder_id(&root, "Pack")))));
        assert_eq!(watching.take(), free, "regroup");
    }

    #[test]
    fn a_picture_beside_model_folders_can_be_split_and_regrouped() {
        let (_temp, root, db) = indexed("loose_picture", &["Pack/cover.jpg", "Pack/A/a.stl", "Pack/B/b.stl"]);
        assert_eq!(split(&db, &root, "Pack"), Ok(changed("Pack", 2, None)));
        assert_eq!(stored(&db, &root), ["Pack/A | A | a.stl", "Pack/B | B | b.stl"]);
        assert_eq!(regroup(&db, "Pack"), Ok(changed("Pack", 1, Some(folder_id(&root, "Pack")))));
        assert_eq!(stored(&db, &root), ["Pack | Pack | a.stl, b.stl, cover.jpg"]);
        assert!(chosen(&db).is_empty());
    }

    #[test]
    fn a_blender_file_anywhere_inside_keeps_a_regroup_from_only_forgetting() {
        let (_temp, root, db) = indexed("blend_only", &["Pack/cover.jpg", "Pack/A/a.stl", "Pack/B/b.stl"]);
        split(&db, &root, "Pack").unwrap();
        for gone in ["Pack/A/a.stl", "Pack/B/b.stl"] {
            fs::remove_file(root.join(gone)).unwrap();
        }
        tree(&root, &["Pack/A/sub/scene.blend"]);
        assert_eq!(regroup(&db, "Pack"), Ok(changed("Pack", 1, Some(folder_id(&root, "Pack")))));
        assert_eq!(stored(&db, &root), ["Pack | Pack | cover.jpg, scene.blend"]);
    }

    /// Add a folder model row, as a damaged or out-of-date index could hold.
    fn plant(db: &Mutex<Connection>, lib: &str, folder: &str) -> String {
        let id = ModelKey { dir: Path::new(folder), stem: None }.id();
        db.lock().unwrap().execute(
            "INSERT INTO models (id,library_id,name,folder) VALUES (?1,?2,'planted',?3)",
            params![id, lib, folder],
        ).unwrap();
        id
    }

    fn add_library_row(db: &Mutex<Connection>, id: &str, path: &Path) {
        db.lock().unwrap().execute(
            "INSERT INTO libraries (id,name,type,path,status,last) VALUES (?1,?1,'local',?2,'idle','')",
            params![id, path.to_string_lossy()],
        ).unwrap();
    }

    #[test]
    fn only_a_folder_model_or_a_stored_choice_of_this_library_is_changed() {
        let (_temp, root, db) = indexed("targets", &["Pack/cover.jpg", "Pack/Hook.stl", "Pack/A/a.stl", "Pack/B/b.stl", "Plain/Hook.stl"]);
        add_library_row(&db, "other", &root.join("elsewhere"));
        let theirs = plant(&db, "other", &root.join("elsewhere/x").to_string_lossy());
        let folder = |rel: &str| format!("{}/{rel}", root.display());
        let outside = plant(&db, "lib", &format!("{}/../outside", root.display()));
        let beyond = plant(&db, "lib", "/somewhere/else");
        let doubled = plant(&db, "lib", &folder("Plain//sub"));
        let dotted = plant(&db, "lib", &folder("Plain/./sub"));
        let lost = plant(&db, "lib", &folder("Pl\u{FFFD}in"));
        for rel in ["..", "Pack/../Pack", "Pl\u{FFFD}in"] {
            choose(&db, rel);
        }
        db.lock().unwrap().execute("INSERT INTO split_folders (library_id, rel_path) VALUES ('other', 'Pack')", []).unwrap();
        let file_model = file_model_id(&root, "Pack", "Hook");
        db.lock().unwrap().execute(
            "INSERT INTO models (id,library_id,name,folder) VALUES (?1,'lib','Hook',?2)",
            params![file_model, folder("Pack")],
        ).unwrap();

        let cases: [(&str, &str, FolderEdit, &str); 13] = [
            ("another library's model", "lib", FolderEdit::Split(&theirs), INDEX_CHANGED),
            ("a model that is gone", "lib", FolderEdit::Split("m0"), INDEX_CHANGED),
            ("a library that is gone", "none", FolderEdit::Split(&theirs), INDEX_CHANGED),
            ("a file model", "lib", FolderEdit::Split(&file_model), INDEX_CHANGED),
            ("a folder that climbs out", "lib", FolderEdit::Split(&outside), INDEX_CHANGED),
            ("a folder outside the library", "lib", FolderEdit::Split(&beyond), INDEX_CHANGED),
            ("a doubled separator", "lib", FolderEdit::Split(&doubled), UPDATE_FAILED),
            ("a dot in the path", "lib", FolderEdit::Split(&dotted), UPDATE_FAILED),
            ("a name that lost bytes", "lib", FolderEdit::Split(&lost), UPDATE_FAILED),
            ("a choice that was never made", "lib", FolderEdit::Regroup("Pack"), INDEX_CHANGED),
            ("a key that climbs out", "lib", FolderEdit::Regroup(".."), INDEX_CHANGED),
            ("a key that climbs back", "lib", FolderEdit::Regroup("Pack/../Pack"), INDEX_CHANGED),
            ("a key that lost bytes", "lib", FolderEdit::Regroup("Pl\u{FFFD}in"), UPDATE_FAILED),
        ];
        assert_eq!(cases.len(), 13);
        let mut failures = Vec::new();
        for (case, lib, what, message) in cases {
            let before = everything(&db);
            let got = edit_folder(&db, &ScanFlags::default(), lib, what, &|_| {}, &|| {});
            if got != Err(message) || everything(&db) != before {
                failures.push(format!("{case}: {got:?}, unchanged {}", everything(&db) == before));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn a_model_another_library_lists_is_not_taken_from_it() {
        let (_temp, root, db) = indexed("foreign", &["Pack/cover.jpg", "Pack/A/a.stl", "Pack/B/b.stl"]);
        // A second library inside this one, which lists the folder model at Pack/A that a
        // split would list here.
        add_library_row(&db, "inner", &root.join("Pack/A"));
        let inner = root.join("Pack/A");
        scan_index(&db, "inner", &inner, &walk_dirs(&inner), false, &AtomicBool::new(false), &|_| {}).unwrap();
        let before = everything(&db);
        assert_eq!(split(&db, &root, "Pack"), Err(LISTED_ELSEWHERE));
        assert_eq!(everything(&db), before);
    }

    #[test]
    fn files_that_another_library_also_lists_do_not_stop_an_edit() {
        let (_temp, root, db) = indexed("shared_paths", &["Top/Pack/cover.jpg", "Top/Pack/A/a.stl", "Top/Pack/B/b.stl"]);
        // A library above this one, which lists the same files as one model of its own.
        add_library_row(&db, "outer", root.parent().unwrap());
        tree(&root, &["cover.jpg"]);
        let outer = root.parent().unwrap().to_path_buf();
        let dirs: BTreeMap<_, _> = walk_dirs(&root);
        scan_index(&db, "outer", &outer, &dirs, false, &AtomicBool::new(false), &|_| {}).unwrap();
        fs::remove_file(root.join("cover.jpg")).unwrap();
        let theirs = |db: &Mutex<Connection>| -> Vec<String> {
            let conn = db.lock().unwrap();
            let mut st = conn.prepare("SELECT m.folder || ' ' || f.path FROM models m JOIN files f ON f.model_id=m.id WHERE m.library_id='outer' ORDER BY f.id").unwrap();
            let rows = st.query_map([], |r| r.get(0)).unwrap().collect::<rusqlite::Result<_>>().unwrap();
            rows
        };
        let before = theirs(&db);
        assert_eq!(before.len(), 4);
        assert_eq!(split(&db, &root, "Top/Pack"), Ok(changed("Top/Pack", 2, None)));
        assert_eq!(theirs(&db), before);
        assert!(search_faults(&db).is_empty());
    }

    #[test]
    fn another_librarys_models_and_choices_inside_the_folder_stay() {
        let (_temp, root, db) = indexed("their_rows", &["Pack/cover.jpg", "Pack/A/a.stl", "Pack/A/deep/d.stl", "Pack/B/b.stl"]);
        // A library inside the folder. No split of the outer one lists its folder.
        let inner = root.join("Pack/A/deep");
        add_library_row(&db, "inner", &inner);
        scan_index(&db, "inner", &inner, &walk_dirs(&inner), false, &AtomicBool::new(false), &|_| {}).unwrap();
        // It has choices of its own, under keys the edits below also use.
        db.lock().unwrap().execute("INSERT INTO split_folders (library_id, rel_path) VALUES ('inner','Pack'), ('inner','Pack/A')", []).unwrap();
        let theirs = || -> Vec<String> {
            everything(&db).into_iter().filter(|row| row.contains("Text(\"inner\")")).collect()
        };
        let files_of_theirs = || stored_pairs(&db.lock().unwrap(), "inner").unwrap();
        let (rows, files) = (theirs(), files_of_theirs());
        assert_eq!(files.len(), 1);

        assert_eq!(split(&db, &root, "Pack"), Ok(changed("Pack", 2, None)));
        assert_eq!((theirs(), files_of_theirs()), (rows.clone(), files.clone()), "after split");
        assert_eq!(regroup(&db, "Pack"), Ok(changed("Pack", 1, Some(folder_id(&root, "Pack")))));
        assert_eq!((theirs(), files_of_theirs()), (rows, files), "after regroup");
        assert_eq!(search_faults(&db), Vec::<String>::new());
    }

    /// Makes one write of the next edit fail.
    const FAILING_WRITES: [(&str, &str); 5] = [
        ("the second file", "CREATE TABLE last_file AS SELECT MAX(id) AS id FROM files;
            CREATE TRIGGER fail BEFORE INSERT ON files WHEN EXISTS (SELECT 1 FROM files WHERE id > (SELECT id FROM last_file))
            BEGIN SELECT RAISE(ABORT, 'file'); END"),
        ("a tag", "CREATE TRIGGER fail BEFORE INSERT ON tags BEGIN SELECT RAISE(ABORT, 'tag'); END"),
        ("a search row", "CREATE TRIGGER fail BEFORE INSERT ON search_fts_content BEGIN SELECT RAISE(ABORT, 'search'); END"),
        ("the pictures marker", "CREATE TRIGGER fail BEFORE INSERT ON settings WHEN NEW.key='thumbs_pending:lib'
            BEGIN SELECT RAISE(ABORT, 'marker'); END"),
        ("an old model", "CREATE TRIGGER fail BEFORE DELETE ON models BEGIN SELECT RAISE(ABORT, 'delete'); END"),
    ];

    #[test]
    fn an_edit_that_cannot_finish_changes_nothing() {
        let mut failures = Vec::new();
        let mut cases = 0;
        for (write, trigger) in FAILING_WRITES {
            for splitting in [true, false] {
                cases += 1;
                let (_temp, root, db) = indexed(&format!("rollback_{cases}"), &["Pack/cover.jpg", "Pack/Hook_supported.stl", "Pack/A/a.stl", "Pack/B/b.stl"]);
                if !splitting {
                    split(&db, &root, "Pack").unwrap();
                }
                db.lock().unwrap().execute("DELETE FROM settings WHERE key='thumbs_pending:lib'", []).unwrap();
                db.lock().unwrap().execute_batch(trigger).unwrap();
                let before = everything(&db);
                let got = if splitting { split(&db, &root, "Pack") } else { regroup(&db, "Pack") };
                if got != Err(UPDATE_FAILED) || everything(&db) != before {
                    failures.push(format!("{write}, splitting {splitting}: {got:?}, unchanged {}", everything(&db) == before));
                }
            }
        }
        assert_eq!(cases, 10);
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn what_the_user_set_on_a_folder_comes_back_with_it() {
        let (_temp, root, db) = indexed("returning", &["cover.jpg", "notes.txt", "old.txt", "Hook.stl", "Arms/left.stl"]);
        let id = folder_id(&root, "");
        {
            let conn = db.lock().unwrap();
            write_print_status(&conn, &id, "printed").unwrap();
            conn.execute("INSERT INTO user_collections (id,name) VALUES ('c','Mine')", []).unwrap();
            conn.execute("INSERT INTO collection_members (collection_id,model_id) VALUES ('c',?1)", params![id]).unwrap();
            set_name_override(&conn, "creator", "uncategorized", "Loose").unwrap();
            conn.execute("UPDATE models SET thumb='/cache/t.jpg', dim_w=1, dim_d=2, dim_h=3 WHERE id=?1", params![id]).unwrap();
        }
        assert_eq!(split(&db, &root, ""), Ok(changed("", 2, None)));
        fs::remove_file(root.join("old.txt")).unwrap();
        assert_eq!(regroup(&db, ""), Ok(changed("", 1, Some(id.clone()))));

        let model = build_model_full(&db.lock().unwrap(), &id).unwrap().expect("the same id");
        assert_eq!(model.print_status, "printed");
        assert_eq!((model.dim_w, model.dim_d, model.dim_h, model.thumb), (0, 0, 0, None));
        assert!(model.preview.unwrap().ends_with("cover.jpg"));
        let mut names: Vec<&str> = model.files.iter().map(|f| f.name.as_str()).collect();
        names.sort();
        assert_eq!(names, ["Hook.stl", "cover.jpg", "left.stl", "notes.txt"]);
        let conn = db.lock().unwrap();
        let member: String = conn.query_row("SELECT model_id FROM collection_members WHERE collection_id='c'", [], |r| r.get(0)).unwrap();
        assert_eq!(member, id);
        assert_eq!(lookup_name(&conn, "creator", "uncategorized"), "Loose");
    }

    #[test]
    fn what_the_user_set_on_a_listed_part_is_kept_through_a_regroup() {
        let (_temp, root, db) = indexed("parts_kept", &["Pack/cover.jpg", "Pack/Hook.stl", "Pack/A/a.stl"]);
        split(&db, &root, "Pack").unwrap();
        let parts = [file_model_id(&root, "Pack", "Hook"), folder_id(&root, "Pack/A")];
        {
            let conn = db.lock().unwrap();
            conn.execute("INSERT INTO user_collections (id,name) VALUES ('c','Mine')", []).unwrap();
            for id in &parts {
                write_print_status(&conn, id, "printed").unwrap();
                conn.execute("INSERT INTO collection_members (collection_id,model_id) VALUES ('c',?1)", params![id]).unwrap();
            }
        }
        let set = || -> Vec<String> {
            everything(&db).into_iter()
                .filter(|row| row.starts_with("print_status") || row.starts_with("collection_members"))
                .collect()
        };
        let before = set();
        assert_eq!(before.len(), 4);

        regroup(&db, "Pack").unwrap();
        assert_eq!(set(), before);
        split(&db, &root, "Pack").unwrap();
        assert_eq!(set(), before);
        for id in &parts {
            assert_eq!(build_model_full(&db.lock().unwrap(), id).unwrap().expect("the same id").print_status, "printed");
        }
    }

    #[test]
    fn splits_nest_and_regrouping_takes_the_inner_ones_too() {
        const FILES: [&str; 8] = [
            "A/cover.jpg", "A/x.stl", "A/In/cover.jpg", "A/In/y.stl", "A/In/Sub/z.stl",
            "AB/cover.jpg", "AB/w.stl", "AB/Sub/v.stl",
        ];
        let (temp, root, db) = indexed("nesting", &FILES);
        split(&db, &root, "AB").unwrap();
        assert_eq!(split(&db, &root, "A"), Ok(changed("A", 2, None)));
        assert_eq!(split(&db, &root, "A/In"), Ok(changed("A/In", 2, None)));
        assert_eq!(chosen(&db), ["A", "A/In", "AB"]);
        assert_eq!(portable(&db), forced(&temp, &root, &["A", "A/In", "AB"]));

        let inner = folder_id(&root, "A/In");
        assert_eq!(regroup(&db, "A/In"), Ok(changed("A/In", 1, Some(inner))));
        assert!(search_faults(&db).is_empty());
        // The same file models come back under the ids they had.
        assert_eq!(split(&db, &root, "A/In"), Ok(changed("A/In", 2, None)));
        assert_eq!(search_faults(&db), Vec::<String>::new());
        assert_eq!(view(&db, "A").inner, 1);

        assert_eq!(regroup(&db, "A"), Ok(changed("A", 1, Some(folder_id(&root, "A")))));
        assert_eq!(chosen(&db), ["AB"]);
        assert_eq!(portable(&db), forced(&temp, &root, &["AB"]));
        assert_eq!(search_faults(&db), Vec::<String>::new());
    }

    #[test]
    fn a_renamed_split_folder_is_forgotten_with_the_splits_inside_it() {
        let (_temp, root, db) = indexed("renamed", &["A/cover.jpg", "A/In/y.stl", "A/In/cover.jpg", "A/w.stl", "AB/cover.jpg", "AB/w.stl", "AB/Sub/v.stl"]);
        split(&db, &root, "A").unwrap();
        choose(&db, "A/In");
        choose(&db, "AB");
        fs::rename(root.join("A"), root.join("Moved")).unwrap();
        let rows = |db| -> Vec<String> {
            everything(db).into_iter().filter(|row| !row.starts_with("split_folders")).collect()
        };
        let before = rows(&db);
        assert_eq!(regroup(&db, "A"), Ok(forgotten("A")));
        assert_eq!(chosen(&db), ["AB"]);
        assert_eq!(rows(&db), before);
    }

    #[test]
    fn a_folder_that_a_stopped_scan_left_half_done_is_replaced_whole() {
        let (temp, root, db) = indexed("half_done", &["Pack/cover.jpg", "Pack/Hook.stl", "Pack/A/a.stl", "Keep/k.stl"]);
        split(&db, &root, "Pack").unwrap();
        // The whole folder's row beside the split ones, sharing their files.
        let pack = root.join("Pack");
        let dirs = walk_dirs(&pack);
        let files: Vec<ScannedFile> = dirs.values().flat_map(|(files, _)| files.iter().cloned()).collect();
        insert_record(&db.lock().unwrap(), "lib", &compute_record(&root, &pack, dirs[&pack].1, files)).unwrap();
        assert_eq!(regroup(&db, "Pack"), Ok(changed("Pack", 1, Some(folder_id(&root, "Pack")))));
        assert_eq!(portable(&db), forced(&temp, &root, &[]));
    }

    #[test]
    fn search_follows_each_split_and_regroup() {
        let (temp, root, db) = indexed("search_rows", &["Pack/cover.jpg", "Pack/zebrafish.stl", "Pack/other.stl", "Pack/A/aardvark.stl", "Pack/B/b.stl"]);
        // A second library, whose rows the edits of the first leave alone.
        let other = temp.0.join("other");
        tree(&other, &["Walrus/walrus.stl"]);
        add_library_row(&db, "other", &other);
        scan_index(&db, "other", &other, &walk_dirs(&other), false, &AtomicBool::new(false), &|_| {}).unwrap();
        // Each row's kind, typed id and text are those of a rebuild of the same database.
        let as_rebuilt = |when: &str| {
            let mut conn = db.lock().unwrap();
            let kept = search_rows(&conn);
            let tx = conn.transaction().unwrap();
            rebuild_fts(&tx).unwrap();
            assert_eq!(kept, search_rows(&tx), "{when}");
            // Dropped, so the rebuild is rolled back and later steps see the edits' rows.
        };
        let index = SearchIndex::new(temp.0.join("index.db"));
        let owner = |term: &str| {
            let ranked = search_model_ids_ranked(&index, term).unwrap();
            let files = quick_search_in(&index, term).unwrap().files;
            (ranked, files.iter().map(|f| f.model_id.clone()).collect::<Vec<_>>())
        };
        let whole = folder_id(&root, "Pack");
        let loose = file_model_id(&root, "Pack", "zebrafish");
        let below = folder_id(&root, "Pack/A");
        assert_eq!(owner("zebrafish"), (vec![whole.clone()], vec![whole.clone()]));

        for round in ["split", "regroup", "split again"] {
            let (zebrafish, aardvark) = if round == "regroup" {
                regroup(&db, "Pack").unwrap();
                (&whole, &whole)
            } else {
                split(&db, &root, "Pack").unwrap();
                (&loose, &below)
            };
            assert_eq!(owner("zebrafish"), (vec![zebrafish.clone()], vec![zebrafish.clone()]), "{round}");
            assert_eq!(owner("aardvark"), (vec![aardvark.clone()], vec![aardvark.clone()]), "{round}");
            assert_eq!(search_faults(&db), Vec::<String>::new(), "{round}");
            as_rebuilt(round);
        }

        // With the cover gone a regroup leaves the same subfolder models, under the same ids.
        fs::remove_file(root.join("Pack/cover.jpg")).unwrap();
        fs::remove_file(root.join("Pack/zebrafish.stl")).unwrap();
        fs::remove_file(root.join("Pack/other.stl")).unwrap();
        assert_eq!(regroup(&db, "Pack"), Ok(changed("Pack", 2, None)));
        assert_eq!(search_faults(&db), Vec::<String>::new());
        as_rebuilt("regroup under the same ids");
        assert_eq!(owner("aardvark"), (vec![below.clone()], vec![below]));
    }

    #[test]
    fn an_empty_list_of_ids_adds_no_search_rows() {
        let (_temp, _root, db) = indexed("no_ids", &["Pack/A/a.stl"]);
        let conn = db.lock().unwrap();
        let before = search_rows(&conn);
        assert!(!before.is_empty());
        add_search_rows(&conn, Some(&[])).unwrap();
        assert_eq!(search_rows(&conn), before);
    }

    #[test]
    fn an_edit_reads_the_index_again_before_it_writes() {
        // (case, whether a split, what changes between the walk and the write)
        type Change = fn(&Connection, &Path);
        let cases: [(&str, bool, Change); 8] = [
            ("the library moved", true, |conn, _| {
                conn.execute("UPDATE libraries SET path=path || '-moved' WHERE id='lib'", []).unwrap();
            }),
            ("the library was removed", true, |conn, _| {
                conn.execute("DELETE FROM libraries WHERE id='lib'", []).unwrap();
            }),
            ("the model was removed", true, |conn, _| {
                conn.execute("DELETE FROM models", []).unwrap();
            }),
            ("the model moved", true, |conn, root| {
                conn.execute("UPDATE models SET folder=?1", params![root.join("Else").to_string_lossy()]).unwrap();
            }),
            ("a folder above became one model", true, |conn, root| {
                let folder = root.to_string_lossy().into_owned();
                let id = ModelKey { dir: root, stem: None }.id();
                conn.execute("INSERT INTO models (id,library_id,name,folder) VALUES (?1,'lib','top',?2)", params![id, folder]).unwrap();
            }),
            ("the choice was removed", false, |conn, _| {
                conn.execute("DELETE FROM split_folders", []).unwrap();
            }),
            ("a choice was made inside", false, |conn, _| {
                conn.execute("INSERT INTO split_folders (library_id, rel_path) VALUES ('lib','Top/Pack/A')", []).unwrap();
            }),
            ("a folder above became one model, regrouping", false, |conn, root| {
                let folder = root.to_string_lossy().into_owned();
                let id = ModelKey { dir: root, stem: None }.id();
                conn.execute("INSERT INTO models (id,library_id,name,folder) VALUES (?1,'lib','top',?2)", params![id, folder]).unwrap();
            }),
        ];
        assert_eq!(cases.len(), 8);
        let mut failures = Vec::new();
        for (n, (case, splitting, change)) in cases.into_iter().enumerate() {
            let (temp, root, db) = indexed(&format!("revalidate_{n}"), &["Top/Pack/cover.jpg", "Top/Pack/A/a.stl", "Top/Pack/B/b.stl"]);
            if !splitting {
                split(&db, &root, "Top/Pack").unwrap();
            }
            let other = temp.0.join("index.db");
            let after_change = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
            let got = {
                let (seen, there, path) = (after_change.clone(), root.clone(), other.clone());
                let _hook = before_each_write(move |write| {
                    if write == Publish::Edit {
                        let conn = crate::db::open(&path).unwrap();
                        change(&conn, &there);
                        *seen.borrow_mut() = everything(&Mutex::new(conn));
                    }
                });
                if splitting { split(&db, &root, "Top/Pack") } else { regroup(&db, "Top/Pack") }
            };
            let unchanged = everything(&db) == *after_change.borrow();
            if got != Err(INDEX_CHANGED) || !unchanged {
                failures.push(format!("{case}: {got:?}, unchanged {unchanged}"));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn split_and_regroup_answers_reach_the_window_in_camel_case() {
        assert_eq!(
            serde_json::to_string(&changed("A/B", 1, Some("m1".into()))).unwrap(),
            r#"{"lib":"lib","rel":"A/B","outcome":"done","models":1,"modelId":"m1"}"#
        );
        assert_eq!(serde_json::to_string(&forgotten("")).unwrap(), r#"{"lib":"lib","rel":"","outcome":"forgotten","models":0}"#);
        assert_eq!(TOO_FEW_MODELS, "This folder no longer splits into more than one model.");
        assert_eq!(LISTED_ELSEWHERE, "Another library already lists part of this folder, so Trove can't change it here.");
        assert_eq!(EDIT_STOPPED, "Trove was busy with this library. Try again.");
        assert_eq!(FOLDER_UNREADABLE, "Trove can't read this folder right now. Check that the drive is connected and that Trove can read the folder, then try again.");
        assert_eq!(INDEX_CHANGED, "The index changed. Scan this library, then try again.");
        assert_eq!(UPDATE_FAILED, "Trove couldn't update this folder.");
    }

    // ── splitting while other jobs run ───────────────────────────────────────

    const SCANNING: &str = "Trove is scanning this library. Try again when it finishes, or stop the scan first.";
    const EDITING: &str = "Trove is already changing this library. Try again when it finishes.";
    const BUSY: &str = "Trove was busy with this library. Try again.";
    const SPLITTABLE: [&str; 3] = ["Pack/cover.jpg", "Pack/A/a.stl", "Pack/B/b.stl"];

    /// An edit of `lib` under these flags, with `repair` for its hand-over.
    fn edit_under(db: &Mutex<Connection>, flags: &ScanFlags, what: FolderEdit, repair: &dyn Fn()) -> Result<SplitChange, &'static str> {
        edit_folder(db, flags, "lib", what, &|_| {}, repair)
    }

    #[test]
    fn every_edit_that_claimed_the_library_frees_it_and_hands_over_to_a_repair() {
        // (case, set up, what is asked, what it returns or `None` for a panic)
        type Setup = fn(&Path, &Mutex<Connection>);
        let cases: [(&str, Setup, &str, Option<Result<SplitChange, &str>>); 7] = [
            ("split", |_, _| {}, "split", Some(Ok(changed("Pack", 2, None)))),
            ("forgotten", |root, db| {
                choose(db, "gone");
                assert!(!root.join("gone").exists());
            }, "forget", Some(Ok(forgotten("gone")))),
            ("refused before the walk", |_, _| {}, "regroup", Some(Err(INDEX_CHANGED))),
            ("refused after the walk", |root, _| fs::remove_file(root.join("Pack/A/a.stl")).unwrap(), "split", Some(Err(TOO_FEW_MODELS))),
            ("refused by the drive", |root, _| fs::rename(root, root.with_extension("away")).unwrap(), "split", Some(Err(FOLDER_UNREADABLE))),
            ("a write that failed", |_, db| {
                db.lock().unwrap().execute_batch(FAILING_WRITES[1].1).unwrap();
            }, "split", Some(Err(UPDATE_FAILED))),
            ("a panic", |_, _| {}, "panic", None),
        ];
        assert_eq!(cases.len(), 7);
        let mut failures = Vec::new();
        for (n, (case, setup, asked, want)) in cases.into_iter().enumerate() {
            let (_temp, root, db) = indexed(&format!("handover_{n}"), &SPLITTABLE);
            setup(&root, &db);
            let before = everything(&db);
            let flags = ScanFlags::default();
            let handed: std::cell::RefCell<Vec<bool>> = Default::default();
            let repair = || handed.borrow_mut().push(idle(&flags));
            let id = folder_id(&root, "Pack");
            let what = match asked {
                "forget" => FolderEdit::Regroup("gone"),
                "regroup" => FolderEdit::Regroup("Pack"),
                _ => FolderEdit::Split(&id),
            };
            let got = {
                let _hook = (asked == "panic").then(|| before_each_write(|write| {
                    if write == Publish::Edit { panic!("write") }
                }));
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| edit_under(&db, &flags, what, &repair))).ok()
            };
            // The hand-over comes once, with the library already free.
            if got != want || *handed.borrow() != [true] || !idle(&flags) {
                failures.push(format!("{case}: {got:?}, handed over {:?}, free {}", handed.borrow(), idle(&flags)));
            }
            if !matches!(got, Some(Ok(_))) && everything(&db) != before {
                failures.push(format!("{case}: something changed"));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn an_edit_that_panics_is_reported_as_one_that_failed() {
        let got = tauri::async_runtime::block_on(off_the_main_thread(|| panic!("edit")));
        assert_eq!(got, Err(UPDATE_FAILED.to_string()));
        let got = tauri::async_runtime::block_on(off_the_main_thread(|| Err(TOO_FEW_MODELS)));
        assert_eq!(got, Err(TOO_FEW_MODELS.to_string()));
    }

    #[test]
    fn a_busy_library_is_not_edited() {
        let (_temp, root, db) = indexed("busy_library", &SPLITTABLE);
        let id = folder_id(&root, "Pack");
        let cases: [(&str, fn(&ScanFlags) -> Arc<AtomicBool>, &str); 2] = [
            ("a scan", |flags| flags.fresh("lib"), SCANNING),
            ("another edit", |flags| flags.claim_edit("lib", &|_| {}).unwrap(), EDITING),
        ];
        assert_eq!(cases.len(), 2);
        let mut failures = Vec::new();
        for (case, hold, message) in cases {
            let flags = ScanFlags::default();
            let holder = hold(&flags);
            let before = everything(&db);
            let handed = Cell::new(0);
            let got = edit_under(&db, &flags, FolderEdit::Split(&id), &|| handed.set(handed.get() + 1));
            let kept = !holder.load(Ordering::SeqCst) && !idle(&flags);
            if got != Err(message) || handed.get() != 0 || !kept || everything(&db) != before {
                failures.push(format!("{case}: {got:?}, handed over {}, holder kept {kept}", handed.get()));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    /// What Eject does to the claim and the database.
    fn eject(flags: &ScanFlags, conn: &Connection) {
        flags.cancel("lib", None);
        conn.execute("DELETE FROM libraries WHERE id='lib'", []).unwrap();
    }

    #[test]
    fn a_job_that_arrives_before_an_edit_writes_stops_it() {
        let cases = ["rescan", "stop", "eject", "second edit"];
        assert_eq!(cases.len(), 4);
        let mut failures = Vec::new();
        for case in cases {
            let (temp, root, db) = indexed(&format!("before_the_write_{case}").replace(' ', "_"), &SPLITTABLE);
            let flags = Arc::new(ScanFlags::default());
            let seen: std::rc::Rc<std::cell::RefCell<Vec<String>>> = Default::default();
            let after: std::rc::Rc<std::cell::RefCell<Vec<String>>> = Default::default();
            let handed = Cell::new(0);
            let id = folder_id(&root, "Pack");
            let got = {
                let (held, seen, after, path) = (flags.clone(), seen.clone(), after.clone(), temp.0.join("index.db"));
                let _hook = before_each_write(move |write| {
                    if write != Publish::Edit {
                        return;
                    }
                    let conn = crate::db::open(&path).unwrap();
                    match case {
                        "rescan" => {
                            held.fresh("lib");
                        }
                        "stop" => {
                            let stopped = held.cancel("lib", Some(Instant::now()));
                            seen.borrow_mut().push(format!("stop left the status alone: {stopped}"));
                        }
                        "eject" => eject(&held, &conn),
                        _ => seen.borrow_mut().push(format!("{:?}", held.claim_edit("lib", &|_| {}).map_err(|no| no.message()))),
                    }
                    *after.borrow_mut() = everything(&Mutex::new(conn));
                });
                edit_under(&db, &flags, FolderEdit::Split(&id), &|| handed.set(handed.get() + 1))
            };
            let (want, told, handed_want) = match case {
                "rescan" => (Err(BUSY), vec![], 0),
                "stop" => (Err(BUSY), vec!["stop left the status alone: true".to_string()], 0),
                "eject" => (Err(BUSY), vec![], 0),
                _ => (Ok(changed("Pack", 2, None)), vec![format!("Err({EDITING:?})")], 1),
            };
            if got != want || *seen.borrow() != told || handed.get() != handed_want {
                failures.push(format!("{case}: {got:?}, {:?}, handed over {}", seen.borrow(), handed.get()));
            }
            if got.is_err() && everything(&db) != *after.borrow() {
                failures.push(format!("{case}: the edit changed something"));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn a_job_that_arrives_after_an_edit_checked_sees_what_it_wrote() {
        let cases = ["rescan", "stop", "eject", "second edit"];
        assert_eq!(cases.len(), 4);
        let mut failures = Vec::new();
        for case in cases {
            let (_temp, root, db) = indexed(&format!("after_the_check_{case}").replace(' ', "_"), &SPLITTABLE);
            let db = Arc::new(db);
            let flags = Arc::new(ScanFlags::default());
            let seen: std::rc::Rc<std::cell::RefCell<Vec<String>>> = Default::default();
            let snapshot: std::rc::Rc<std::cell::RefCell<Option<std::sync::mpsc::Receiver<HashSet<String>>>>> = Default::default();
            let handed = Cell::new(0);
            let id = folder_id(&root, "Pack");
            let got = {
                let (db_there, held, seen, snapshot) = (db.clone(), flags.clone(), seen.clone(), snapshot.clone());
                let _hook = after_each_check(move || match case {
                    "rescan" => {
                        held.fresh("lib");
                        // The scan that was just registered reads the index, and has to wait for it.
                        let (send, receive) = std::sync::mpsc::channel();
                        let db = db_there.clone();
                        std::thread::spawn(move || send.send(scan_snapshot(&db, "lib", false).unwrap().0));
                        *snapshot.borrow_mut() = Some(receive);
                    }
                    "stop" => {
                        let stopped = held.cancel("lib", Some(Instant::now()));
                        seen.borrow_mut().push(format!("stop left the status alone: {stopped}"));
                    }
                    "eject" => {
                        held.cancel("lib", None);
                    }
                    _ => seen.borrow_mut().push(format!("{:?}", held.claim_edit("lib", &|_| {}).map_err(|no| no.message()))),
                });
                edit_under(&db, &flags, FolderEdit::Split(&id), &|| handed.set(handed.get() + 1))
            };
            // A flagged claim leaves the pictures to whoever flagged it.
            let (told, handed_want) = match case {
                "stop" => (vec!["stop left the status alone: true".to_string()], 0),
                "second edit" => (vec![format!("Err({EDITING:?})")], 1),
                _ => (vec![], 0),
            };
            if got != Ok(changed("Pack", 2, None)) || *seen.borrow() != told || handed.get() != handed_want {
                failures.push(format!("{case}: {got:?}, {:?}, handed over {}", seen.borrow(), handed.get()));
            }
            if let Some(read) = snapshot.borrow_mut().take() {
                let choices = read.recv_timeout(std::time::Duration::from_secs(10)).expect("the snapshot");
                if !choices.contains("Pack") {
                    failures.push(format!("{case}: the scan read {choices:?}"));
                }
            }
            if case == "eject" {
                eject(&flags, &db.lock().unwrap());
                if chosen(&db) != ["Pack"] {
                    failures.push(format!("{case}: choices {:?}", chosen(&db)));
                }
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn a_folder_that_loses_its_cover_after_a_regroup_lists_its_subfolders_again() {
        let (_temp, root, db) = indexed("cover_removed", &SPLITTABLE);
        split(&db, &root, "Pack").unwrap();
        regroup(&db, "Pack").unwrap();
        fs::remove_file(root.join("Pack/cover.jpg")).unwrap();
        scan(&db, &root, false).unwrap();
        assert_eq!(stored(&db, &root), ["Pack/A | A | a.stl", "Pack/B | B | b.stl"]);
        assert!(chosen(&db).is_empty());
    }

    #[test]
    fn a_repair_that_gave_way_to_an_edit_runs_after_it() {
        // (case, pictures pending, a repair holds the library when the edit starts,
        //  another job takes the library before the hand-over) → (events, still pending)
        let started_and_done = || vec![REPAIR_STARTED.to_string(), done(1, 1, false, "done", 0)];
        let cases: [(&str, bool, bool, bool, Vec<String>, bool); 4] = [
            ("took over a repair", true, true, false,
                std::iter::once(CLOSED_REPAIR.to_string()).chain(started_and_done()).collect(), false),
            ("kept a startup repair out", true, false, false, started_and_done(), false),
            ("nothing pending", false, false, false, vec![], false),
            ("another job came first", true, false, true, vec![], true),
        ];
        assert_eq!(cases.len(), 4);
        let mut failures = Vec::new();
        for (n, (case, pending, held, taken, want, still_pending)) in cases.into_iter().enumerate() {
            let (temp, db) = repair_fixture(&format!("handed_over_{n}"), false, pending);
            let root = temp.0.join("library");
            let flags = ScanFlags::default();
            let (log, events) = recorder();
            let render = |_: &Mutex<Connection>, _: &str, _: &AtomicBool, _: &dyn Fn(ScanEvent)| true;
            let running = held.then(|| flags.try_claim("lib").unwrap());
            let id = folder_id(&root, "M");
            // The startup repair comes by while the edit holds the library.
            let skipped = std::rc::Rc::new(Cell::new(false));
            let got = {
                let repair = || {
                    if taken {
                        flags.fresh("lib");
                    }
                    repair_library(&db, "lib", &flags, &|_| true, &render, &events);
                };
                if !held {
                    let claimed = flags.claim_edit("lib", &|_| {}).unwrap();
                    repair_library(&db, "lib", &flags, &|_| true, &render, &events);
                    skipped.set(log.borrow().is_empty());
                    flags.release("lib", &claimed);
                }
                // The folder holds one model, so the split is refused.
                edit_folder(&db, &flags, "lib", FolderEdit::Split(&id), &events, &repair)
            };
            let told: Vec<String> = log.borrow().iter().filter(|event| *event != "dataset-changed").cloned().collect();
            if got != Err(TOO_FEW_MODELS) || told != want || has_pending(&db) != still_pending {
                failures.push(format!("{case}: {got:?}, events {:?}, pending {}", log.borrow(), has_pending(&db)));
            }
            if !held && !skipped.get() {
                failures.push(format!("{case}: the startup repair did not give way"));
            }
            if running.is_some_and(|flag| !flag.load(Ordering::SeqCst)) {
                failures.push(format!("{case}: the repair was not stopped"));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    // ── what the window reads about splits ───────────────────────────────────

    fn hydrated(db: &Mutex<Connection>, id: &str) -> Model {
        model_with_split(db, id).unwrap().expect("the model")
    }

    fn preview(models: u32, hidden: u32) -> Option<SplitPreview> {
        Some(SplitPreview { lib: "lib".into(), models, hidden })
    }

    fn link(rel: &str, name: &str) -> Option<SplitLink> {
        Some(SplitLink { lib: "lib".into(), rel: rel.into(), name: name.into() })
    }

    #[test]
    fn a_folder_model_says_what_splitting_it_would_list() {
        // Listed after a split: `Hook` with its three files, `A` and `B`. Not listed: the
        // cover and the notes.
        let (_temp, root, db) = indexed("preview", &[
            "Pack/cover.jpg", "Pack/notes.txt", "Pack/Hook.stl", "Pack/Hook.3mf", "Pack/Hook.jpg", "Pack/A/a.stl", "Pack/B/b.stl",
            "Single/cover.jpg", "Single/A/a.stl",
            "Chosen/cover.jpg", "Chosen/A/a.stl", "Chosen/B/b.stl",
            "Plain/cover.jpg", "Plain/A/a.stl", "Plain/B/b.stl",
        ]);
        choose(&db, "Chosen");
        // The same files under a folder spelled another way, and as a file model.
        let respelled = plant(&db, "lib", &format!("{}//Plain", root.display()));
        let file_model = file_model_id(&root, "Plain", "cover");
        {
            let conn = db.lock().unwrap();
            conn.execute("INSERT INTO models (id,library_id,name,folder) VALUES (?1,'lib','x',?2)",
                params![file_model, folder_path(&root, "Plain").unwrap().to_string_lossy()]).unwrap();
            for id in [&respelled, &file_model] {
                conn.execute("INSERT INTO files (model_id,name,type,size,path,is_part,geometry,color)
                    SELECT ?1,name,type,size,path,is_part,geometry,color FROM files WHERE model_id=?2",
                    params![id, folder_id(&root, "Plain")]).unwrap();
            }
        }
        let cases: [(&str, String, Option<SplitPreview>); 6] = [
            ("parts and subfolders", folder_id(&root, "Pack"), preview(3, 2)),
            ("plain", folder_id(&root, "Plain"), preview(2, 1)),
            ("one model", folder_id(&root, "Single"), None),
            ("already chosen", folder_id(&root, "Chosen"), None),
            ("spelled another way", respelled, None),
            ("a file model", file_model, None),
        ];
        assert_eq!(cases.len(), 6);
        let mut failures = Vec::new();
        for (case, id, want) in cases {
            let model = hydrated(&db, &id);
            if model.split_preview != want {
                failures.push(format!("{case}: {:?}", model.split_preview));
            }
            // Nothing to say, nothing in the JSON.
            let json = serde_json::to_string(&model).unwrap();
            if json.contains("splitPreview") != want.is_some() || json.contains("splitOf") {
                failures.push(format!("{case}: {json}"));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
        assert!(serde_json::to_string(&hydrated(&db, &folder_id(&root, "Pack"))).unwrap()
            .contains(r#""splitPreview":{"lib":"lib","models":3,"hidden":2}"#));
        // The preview is what the split then does.
        assert_eq!(split(&db, &root, "Pack"), Ok(changed("Pack", 3, None)));
    }

    #[test]
    fn a_split_takes_what_is_on_disk_not_what_the_preview_counted() {
        let (_temp, root, db) = indexed("disk_counts", &["Grown/cover.jpg", "Grown/A/a.stl", "Grown/B/b.stl",
            "Shrunk/cover.jpg", "Shrunk/A/a.stl", "Shrunk/B/b.stl"]);
        tree(&root, &["Grown/C/c.stl"]);
        fs::remove_file(root.join("Shrunk/B/b.stl")).unwrap();
        for rel in ["Grown", "Shrunk"] {
            assert_eq!(hydrated(&db, &folder_id(&root, rel)).split_preview, preview(2, 1), "{rel}");
        }
        assert_eq!(split(&db, &root, "Grown"), Ok(changed("Grown", 3, None)));
        assert_eq!(split(&db, &root, "Shrunk"), Err(TOO_FEW_MODELS));
    }

    #[test]
    fn a_folder_model_left_beside_its_stored_choice_can_be_split_again() {
        let (_temp, root, db) = indexed("chosen_again", &["Pack/cover.jpg", "Pack/A/a.stl", "Pack/B/b.stl"]);
        choose(&db, "Pack");
        assert_eq!(split(&db, &root, "Pack"), Ok(changed("Pack", 2, None)));
        assert_eq!(chosen(&db), ["Pack"]);
    }

    #[test]
    fn a_listed_model_names_the_nearest_split_it_came_from() {
        let (_temp, root, db) = indexed("split_of", &["cover.jpg", "Loose.stl", "Pack/cover.jpg", "Pack/Hook.stl", "Pack/In/cover.jpg", "Pack/In/Key.stl", "Pack/In/Sub/s.stl",
            "Pack/B/b.stl", "Plain/cover.jpg", "Plain/p.stl"]);
        for rel in ["", "Pack", "Pack/In"] {
            split(&db, &root, rel).unwrap();
        }
        let cases: [(&str, String, Option<SplitLink>); 6] = [
            ("a file of the library root", file_model_id(&root, "", "Loose"), link("", "T")),
            ("a folder below the root", folder_id(&root, "Plain"), link("", "T")),
            ("a file of a split folder", file_model_id(&root, "Pack", "Hook"), link("Pack", "Pack")),
            ("a folder in a split folder", folder_id(&root, "Pack/B"), link("Pack", "Pack")),
            ("a file of a split inside a split", file_model_id(&root, "Pack/In", "Key"), link("Pack/In", "In")),
            ("a folder two splits down", folder_id(&root, "Pack/In/Sub"), link("Pack/In", "In")),
        ];
        assert_eq!(cases.len(), 6);
        let mut failures = Vec::new();
        for (case, id, want) in cases {
            let got = hydrated(&db, &id).split_of;
            if got != want {
                failures.push(format!("{case}: {got:?}"));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
        let json = serde_json::to_string(&hydrated(&db, &file_model_id(&root, "Pack", "Hook"))).unwrap();
        assert!(json.contains(r#""splitOf":{"lib":"lib","rel":"Pack","name":"Pack"}"#), "{json}");

        // A folder model is not listed from its own choice.
        choose(&db, "Pack/B");
        assert_eq!(hydrated(&db, &folder_id(&root, "Pack/B")).split_of, link("Pack", "Pack"));
        // With `Pack` listed whole again, the split inside it lists nothing.
        plant(&db, "lib", &folder_path(&root, "Pack").unwrap().to_string_lossy());
        assert_eq!(hydrated(&db, &file_model_id(&root, "Pack/In", "Key")).split_of, link("Pack", "Pack"));

        // The dataset is as it was.
        let dataset = serde_json::to_string(&build_dataset(&db.lock().unwrap()).unwrap()).unwrap();
        assert!(!dataset.contains("splitOf") && !dataset.contains("splitPreview"), "{dataset}");
    }

    fn member(id: String, rel: &str, kind: &'static str) -> SplitMember {
        SplitMember { id, rel: rel.into(), kind }
    }

    fn view(db: &Mutex<Connection>, rel: &str) -> SplitFolder {
        split_folder_view(&db.lock().unwrap(), "lib", rel).unwrap()
    }

    fn folder_of(rel: &str, name: &str, state: &'static str, inner: u32, members: Vec<SplitMember>) -> SplitFolder {
        SplitFolder { lib: "lib".into(), rel: rel.into(), name: name.into(), state, inner, members }
    }

    #[test]
    fn a_split_folder_shows_its_state_and_members() {
        let (_temp, root, db) = indexed("split_view", &[
            "Top/Pack/cover.jpg", "Top/Pack/Stand.stl", "Top/Pack/Stand.3mf", "Top/Pack/Stand.jpg", "Top/Pack/Stand/s.stl",
            // Two file models of one folder, each shown by its own file.
            "Top/Pack/Key.stl",
            "Top/Pack/In/Deep/d.stl", "Top/Pack/In/cover.jpg", "Top/Pack/In/k.stl", "Top/PackB/cover.jpg", "Top/PackB/b.stl",
        ]);
        split(&db, &root, "Top/Pack").unwrap();
        split(&db, &root, "Top/Pack/In").unwrap();
        choose(&db, "Top/PackB");
        let pack = || vec![
            member(file_model_id(&root, "Top/Pack/In", "k"), "In/k.stl", "file"),
            member(folder_id(&root, "Top/Pack/In/Deep"), "In/Deep", "folder"),
            member(file_model_id(&root, "Top/Pack", "Key"), "Key.stl", "file"),
            member(folder_id(&root, "Top/Pack/Stand"), "Stand", "folder"),
            member(file_model_id(&root, "Top/Pack", "Stand"), "Stand.3mf", "file"),
        ];
        let mut want = pack();
        want.sort_by(|a, b| a.rel.cmp(&b.rel));
        assert_eq!(view(&db, "Top/Pack"), folder_of("Top/Pack", "Pack", "active", 1, want.clone()));

        // A folder model standing at the split folder itself.
        let own = plant(&db, "lib", &folder_path(&root, "Top/Pack").unwrap().to_string_lossy());
        assert_eq!(view(&db, "Top/Pack").members[0], member(own.clone(), ".", "folder"));
        db.lock().unwrap().execute("DELETE FROM models WHERE id=?1", params![own]).unwrap();

        // Emptied, it is still a split to take back.
        db.lock().unwrap().execute("DELETE FROM models", []).unwrap();
        assert_eq!(view(&db, "Top/Pack"), folder_of("Top/Pack", "Pack", "active", 1, vec![]));

        // A folder above listed whole.
        plant(&db, "lib", &folder_path(&root, "Top").unwrap().to_string_lossy());
        assert_eq!(view(&db, "Top/Pack"), folder_of("Top/Pack", "Pack", "dormant", 1, vec![]));

        // The root: every other split is inside it.
        choose(&db, "");
        assert_eq!((view(&db, "").name, view(&db, "").inner, view(&db, "").state), ("T".to_string(), 3, "active"));

        assert_eq!(view(&db, "Top"), folder_of("Top", "", "gone", 0, vec![]));
        db.lock().unwrap().execute("DELETE FROM libraries WHERE id='lib'", []).unwrap();
        assert_eq!(view(&db, "Top/Pack"), folder_of("Top/Pack", "", "gone", 0, vec![]));
        assert_eq!(
            serde_json::to_string(&folder_of("A", "A", "active", 0, vec![member("f1".into(), "x.stl", "file")])).unwrap(),
            r#"{"lib":"lib","rel":"A","name":"A","state":"active","inner":0,"members":[{"id":"f1","rel":"x.stl","kind":"file"}]}"#
        );
    }

    #[test]
    fn the_list_of_splits_covers_the_libraries_there_are() {
        let (_temp, root, db) = scan_fixture("split_list");
        add_library_row(&db, "aaa", &root.join("other"));
        for rel in ["B/C", ""] {
            choose(&db, rel);
        }
        {
            let conn = db.lock().unwrap();
            conn.execute("INSERT INTO split_folders (library_id, rel_path) VALUES ('aaa','Z'), ('ejected','Y')", []).unwrap();
        }
        let links = split_links(&db.lock().unwrap()).unwrap();
        assert_eq!(
            serde_json::to_string(&links).unwrap(),
            r#"[{"lib":"lib","rel":"","name":"T"},{"lib":"lib","rel":"B/C","name":"C"},{"lib":"aaa","rel":"Z","name":"Z"}]"#
        );
    }

    // ── timing on a copy of an index ─────────────────────────────────────────

    /// Longest a split or regroup may hold the database, for one folder and for a library
    /// whose files are all below one folder.
    const FOLDER_LIMIT_MS: f64 = 1_000.0;
    const LIBRARY_LIMIT_MS: f64 = 5_000.0;

    /// One library of an index, with the walk its file rows stand for.
    struct Invented {
        id: String,
        root: PathBuf,
        dirs: Walked,
    }

    /// Copy a database, with what is still in its write-ahead log, to new files. The one
    /// given is only read.
    fn duplicate(from: &Path, to: &Path) -> Result<(), &'static str> {
        let copy = |from: &Path, to: &Path| -> std::io::Result<()> {
            std::io::copy(&mut fs::File::open(from)?, &mut fs::File::create(to)?).map(drop)
        };
        let log = |db: &Path| {
            let mut name = db.as_os_str().to_owned();
            name.push("-wal");
            PathBuf::from(name)
        };
        let failed = |_: std::io::Error| "the database can't be copied";
        copy(from, to).map_err(failed)?;
        if log(from).exists() {
            copy(&log(from), &log(to)).map_err(failed)?;
        }
        Ok(())
    }

    fn open_copy(path: &Path) -> Result<Connection, &'static str> {
        crate::db::open(path).map_err(|_| "the database can't be read")
    }

    /// Walks invented from the file rows: each library's files by the folder they are in,
    /// with a made-up folder time. Also returns how many files lie outside their library.
    fn invented_walks(conn: &Connection) -> rusqlite::Result<(Vec<Invented>, usize)> {
        let libraries: Vec<(String, String)> = conn
            .prepare("SELECT id, path FROM libraries ORDER BY id")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let mut statement = conn.prepare(
            "SELECT f.path, f.name, f.type, f.size FROM files f JOIN models m ON m.id=f.model_id
             WHERE m.library_id=?1 ORDER BY f.path, f.id",
        )?;
        let (mut invented, mut outside) = (Vec::new(), 0);
        for (id, root) in libraries {
            let root = PathBuf::from(root);
            let mut dirs = Walked::new();
            let mut seen = HashSet::new();
            let mut rows = statement.query(params![id])?;
            while let Some(row) = rows.next()? {
                let file = ScannedFile {
                    path: row.get(0)?,
                    name: row.get(1)?,
                    ext: row.get(2)?,
                    size: row.get::<_, i64>(3)? as u64,
                };
                // A walk names a file once, however many models hold it.
                if !seen.insert(file.path.clone()) {
                    continue;
                }
                match Path::new(&file.path).parent().filter(|dir| dir.starts_with(&root)) {
                    Some(dir) => dirs.entry(dir.to_path_buf()).or_insert_with(|| (vec![], 1_700_000_000)).0.push(file),
                    None => outside += 1,
                }
            }
            if !dirs.is_empty() {
                invented.push(Invented { id, root, dirs });
            }
        }
        Ok((invented, outside))
    }

    /// What a library with no stored choice lists for a walk.
    fn whole_records(root: &Path, dirs: &Walked) -> Result<Vec<ModelRecord>, &'static str> {
        let area = EditArea { root: root.to_string_lossy().into_owned(), rel: String::new(), owned_above: false, choices: HashSet::new() };
        records_to_write(&area, false, dirs, &AtomicBool::new(false))
    }

    fn record_pairs<'a>(records: impl IntoIterator<Item = &'a ModelRecord>) -> Vec<(String, String)> {
        let mut pairs: Vec<(String, String)> = records
            .into_iter()
            .flat_map(|record| record.files.iter().map(|file| (file.path.clone(), record.id.clone())))
            .collect();
        pairs.sort();
        pairs
    }

    fn add_probe_library(conn: &Connection, id: &str, root: &Path) -> rusqlite::Result<usize> {
        conn.execute(
            "INSERT INTO libraries (id,name,type,path,status,last) VALUES (?1,'probe','local',?2,'idle','')",
            params![id, root.to_string_lossy()],
        )
    }

    /// Replace a library's index with `records` and no choice, as a scan would leave it,
    /// and drop the libraries that overlap it, so that an edit meets no foreign model.
    fn normalize(conn: &mut Connection, lib_id: &str, root: &Path, records: &[ModelRecord]) -> rusqlite::Result<()> {
        let tx = conn.transaction()?;
        let others: Vec<(String, String)> = tx
            .prepare("SELECT id, path FROM libraries WHERE id<>?1")?
            .query_map(params![lib_id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        for (other, path) in others {
            if Path::new(&path).starts_with(root) || root.starts_with(&path) {
                tx.execute("DELETE FROM libraries WHERE id=?1", params![other])?;
            }
        }
        tx.execute("DELETE FROM models WHERE library_id=?1", params![lib_id])?;
        tx.execute("DELETE FROM split_folders WHERE library_id=?1", params![lib_id])?;
        for record in records {
            tx.execute("DELETE FROM models WHERE id=?1", params![record.id])?;
            insert_record_strict(&tx, lib_id, record)?;
        }
        rebuild_fts(&tx)?;
        tx.commit()
    }

    /// Whether a library holds exactly these files under these owners, and the search table
    /// one row for every file and model.
    fn fixture_holds(path: &Path, lib_id: &str, want: &[(String, String)]) -> Result<(), &'static str> {
        let db = Mutex::new(open_copy(path)?);
        let got = stored_pairs(&db.lock().unwrap(), lib_id).map_err(|_| "the database can't be read")?;
        if got != want {
            return Err("a file is missing, extra or owned twice");
        }
        if !search_faults(&db).is_empty() {
            return Err("a search row is missing, left over or doubled");
        }
        Ok(())
    }

    /// One edit of a fixture: the records are prepared first, then the write is timed from
    /// taking the database to giving it back. `walked` is what lies below the folder. A path
    /// that could not be read, holding nothing indexed, makes the write check for it.
    fn timed_edit(path: &Path, lib_id: &str, edit: FolderEdit, walked: &Walked) -> Result<(f64, usize), &'static str> {
        let db = Mutex::new(open_copy(path)?);
        let area = read_edit_area(&db.lock().unwrap(), lib_id, edit)?;
        let dir = folder_path(Path::new(&area.root), &area.rel)?;
        let cancel = AtomicBool::new(false);
        let records = records_to_write(&area, matches!(edit, FolderEdit::Split(_)), walked, &cancel)?;
        let listed = records.len();
        let plan = EditPlan { records: Some(records), unreadable: vec![dir.join("probe-unreadable")] };
        let started = Instant::now();
        commit_edit(&db, &cancel, lib_id, edit, &area, &plan)?;
        Ok((started.elapsed().as_secs_f64() * 1000.0, listed))
    }

    /// Split the folder at `rel` in a fixture and regroup it, checking the index after each.
    /// Returns how many the split listed and the two times.
    fn round_trip(path: &Path, lib: &Invented, rel: &str) -> Result<(usize, f64, f64), &'static str> {
        let dir = folder_path(&lib.root, rel)?;
        let below: Walked = lib.dirs.iter()
            .filter(|(at, _)| at.starts_with(&dir))
            .map(|(at, (files, mtime))| {
                let files = files.iter()
                    .map(|f| ScannedFile { name: f.name.clone(), ext: f.ext.clone(), size: f.size, path: f.path.clone() })
                    .collect();
                (at.clone(), (files, *mtime))
            })
            .collect();
        let whole = whole_records(&lib.root, &lib.dirs)?;
        let folder = ModelKey { dir: &dir, stem: None }.id();
        let area = EditArea { root: lib.root.to_string_lossy().into_owned(), rel: rel.to_string(), owned_above: false, choices: HashSet::new() };
        let parts = records_to_write(&area, true, &below, &AtomicBool::new(false))?;
        let split_pairs = record_pairs(whole.iter().filter(|record| record.id != folder).chain(&parts));

        let (split_ms, listed) = timed_edit(path, &lib.id, FolderEdit::Split(&folder), &below)?;
        fixture_holds(path, &lib.id, &split_pairs)?;
        let (regroup_ms, _) = timed_edit(path, &lib.id, FolderEdit::Regroup(rel), &below)?;
        fixture_holds(path, &lib.id, &record_pairs(&whole))?;
        Ok((listed, split_ms, regroup_ms))
    }

    /// Check a copy of an index and time the slowest edits on it. `report` gets counts and
    /// times, never a name or a path.
    fn probe(input: Option<std::ffi::OsString>, report: &mut Vec<String>) -> Result<(), &'static str> {
        let source = PathBuf::from(input.ok_or("TROVE_SPLIT_PROBE_DB is not set")?);
        let temp = TempRoot(std::env::temp_dir().join(format!("trove_probe_{}_{}", std::process::id(), fnv1a(&source.to_string_lossy()))));
        let _ = fs::remove_dir_all(&temp.0);
        fs::create_dir_all(&temp.0).map_err(|_| "no room for the copies")?;
        let read = |_: rusqlite::Error| "the database can't be read";

        let copy = temp.0.join("copy.db");
        duplicate(&source, &copy)?;
        let conn = open_copy(&copy)?;
        let (libraries, outside) = invented_walks(&conn).map_err(read)?;
        if libraries.is_empty() {
            return Err("no indexed files");
        }
        let files: usize = libraries.iter().flat_map(|lib| lib.dirs.values()).map(|(files, _)| files.len()).sum();
        report.push(format!("libraries={} files={files} outside_root={outside}", libraries.len()));

        // The released grouping and this one, on the same walks.
        let (mut released_models, mut current_models, mut identical) = (0, 0, true);
        // Against what the index holds now. It may be older or half scanned: counts only.
        let (mut stored_models, mut only_stored, mut only_computed, mut differing, mut two_owners) = (0, 0, 0, 0, 0);
        for (n, lib) in libraries.iter().enumerate() {
            let base = open_copy(&temp.0.join(format!("released_{n}.db")))?;
            base.execute_batch("BEGIN").map_err(read)?;
            add_probe_library(&base, &lib.id, &lib.root).map_err(read)?;
            released::index(&base, &lib.id, &lib.root, &lib.dirs);
            let current = whole_records(&lib.root, &lib.dirs)?;
            let ids = |conn: &Connection| -> rusqlite::Result<HashSet<String>> {
                conn.prepare("SELECT id FROM models WHERE library_id=?1")?
                    .query_map(params![lib.id], |r| r.get(0))?
                    .collect()
            };
            let released_ids = ids(&base).map_err(read)?;
            let current_ids: HashSet<String> = current.iter().map(|record| record.id.clone()).collect();
            let pairs = record_pairs(&current);
            identical &= released_ids == current_ids && stored_pairs(&base, &lib.id).map_err(read)? == pairs;
            released_models += released_ids.len();
            current_models += current_ids.len();

            let stored_ids = ids(&conn).map_err(read)?;
            let stored = stored_pairs(&conn, &lib.id).map_err(read)?;
            stored_models += stored_ids.len();
            only_stored += stored_ids.difference(&current_ids).count();
            only_computed += current_ids.difference(&stored_ids).count();
            let (stored_set, computed_set): (HashSet<_>, HashSet<_>) = (stored.iter().collect(), pairs.iter().collect());
            differing += stored_set.symmetric_difference(&computed_set).count();
            let mut owned: HashMap<&str, usize> = HashMap::new();
            for (path, _) in &stored {
                *owned.entry(path).or_default() += 1;
            }
            two_owners += owned.values().filter(|&&owners| owners > 1).count();
        }
        let same = if identical { "yes" } else { "no" };
        report.push(format!("no-choice grouping: released_models={released_models} current_models={current_models} identical={same}"));
        report.push(format!(
            "stored index: models={stored_models} only_stored={only_stored} only_computed={only_computed} owner_pairs_differing={differing} paths_with_two_owners={two_owners}"
        ));
        if !identical {
            return Err("the grouping differs from the released one");
        }

        // The folder model with the most files that lists two or more once split.
        let mut largest: Option<(usize, usize, String)> = None;
        for (n, lib) in libraries.iter().enumerate() {
            for record in whole_records(&lib.root, &lib.dirs)? {
                if largest.as_ref().is_some_and(|(size, _, _)| *size >= record.files.len()) {
                    continue;
                }
                let dir = Path::new(&record.folder);
                let Some(rel) = choice_key(&lib.root, dir) else { continue };
                // A split refuses a folder it can't spell back from its key.
                if folder_path(&lib.root, &rel).map_or(true, |spelled| spelled.as_os_str() != record.folder.as_str()) {
                    continue;
                }
                let area = EditArea { root: lib.root.to_string_lossy().into_owned(), rel: rel.clone(), owned_above: false, choices: HashSet::from([rel.clone()]) };
                let below: BTreeMap<PathBuf, (Vec<ScannedFile>, i64)> = record.files.iter().fold(BTreeMap::new(), |mut dirs, f| {
                    let at = Path::new(&f.path).parent().unwrap_or(dir).to_path_buf();
                    let file = ScannedFile { name: f.name.clone(), ext: f.ext.clone(), size: f.size, path: f.path.clone() };
                    dirs.entry(at).or_insert_with(|| (vec![], 1_700_000_000)).0.push(file);
                    dirs
                });
                if group_split(&lib.root, &below, &area.choices).len() >= 2 {
                    largest = Some((record.files.len(), n, rel));
                }
            }
        }
        let (size, n, rel) = largest.ok_or("no folder model lists two or more once split")?;
        let lib = &libraries[n];
        let fixture = temp.0.join("folder.db");
        duplicate(&source, &fixture)?;
        normalize(&mut open_copy(&fixture)?, &lib.id, &lib.root, &whole_records(&lib.root, &lib.dirs)?)
            .map_err(|_| "a fixture can't be written")?;
        let (listed, split_ms, regroup_ms) = round_trip(&fixture, lib, &rel)?;
        report.push(format!("largest folder: files={size} listed_after_split={listed} split_ms={split_ms:.1} regroup_ms={regroup_ms:.1}"));

        // Every file below one folder with a picture of its own: the largest edit possible.
        let all = PathBuf::from("/trove-probe");
        let mut dirs = Walked::new();
        for (n, lib) in libraries.iter().enumerate() {
            for (at, (files, mtime)) in &lib.dirs {
                let below = at.strip_prefix(&lib.root).map_err(|_| "a folder is outside its library")?;
                let at = all.join(n.to_string()).join(below);
                let moved = files.iter()
                    .map(|f| ScannedFile { name: f.name.clone(), ext: f.ext.clone(), size: f.size, path: at.join(&f.name).to_string_lossy().into_owned() })
                    .collect();
                dirs.insert(at, (moved, *mtime));
            }
        }
        let cover = ScannedFile { name: "cover.jpg".into(), ext: "jpg".into(), size: 1, path: all.join("cover.jpg").to_string_lossy().into_owned() };
        dirs.entry(all.clone()).or_insert_with(|| (vec![], 1_700_000_000)).0.push(cover);
        let everything = Invented { id: "trove-probe".into(), root: all, dirs };
        let records = whole_records(&everything.root, &everything.dirs)?;
        if records.len() != 1 {
            return Err("the invented folder is not listed as one model");
        }
        let size = records[0].files.len();
        let fixture = temp.0.join("library.db");
        duplicate(&source, &fixture)?;
        {
            let mut conn = open_copy(&fixture)?;
            conn.execute_batch("DELETE FROM libraries; DELETE FROM split_folders").map_err(read)?;
            add_probe_library(&conn, &everything.id, &everything.root).map_err(read)?;
            normalize(&mut conn, &everything.id, &everything.root, &records).map_err(|_| "a fixture can't be written")?;
        }
        let (listed, library_split_ms, library_regroup_ms) = round_trip(&fixture, &everything, "")?;
        report.push(format!(
            "whole library: files={size} listed_after_split={listed} split_ms={library_split_ms:.1} regroup_ms={library_regroup_ms:.1}"
        ));

        if split_ms.max(regroup_ms) > FOLDER_LIMIT_MS || library_split_ms.max(library_regroup_ms) > LIBRARY_LIMIT_MS {
            return Err("an edit held the database too long");
        }
        Ok(())
    }

    /// Run on a private copy of a real index: `TROVE_SPLIT_PROBE_DB` names the database,
    /// which is copied and never opened in place. Prints counts and times only.
    #[test]
    #[ignore = "needs TROVE_SPLIT_PROBE_DB"]
    fn split_probe_private() {
        // A panic's message can carry a path or a name from the index: say only where it was.
        let hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(|info| {
            if let Some(at) = info.location() {
                eprintln!("probe stopped at {}:{}", at.file(), at.line());
            }
        }));
        let mut report = Vec::new();
        let verdict = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            probe(std::env::var_os("TROVE_SPLIT_PROBE_DB"), &mut report)
        }))
        .unwrap_or(Err("a step panicked"));
        std::panic::set_hook(hook);
        for line in &report {
            println!("{line}");
        }
        if let Err(why) = verdict {
            println!("probe failed: {why}");
            panic!("probe failed");
        }
    }

    /// Each file's path and owning model, as one library stores them.
    fn stored_pairs(conn: &Connection, lib_id: &str) -> rusqlite::Result<Vec<(String, String)>> {
        let mut pairs: Vec<(String, String)> = conn
            .prepare("SELECT f.path, f.model_id FROM files f JOIN models m ON m.id=f.model_id WHERE m.library_id=?1")?
            .query_map(params![lib_id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        pairs.sort();
        Ok(pairs)
    }

    /// An index of two libraries, one with a folder to split.
    fn probe_source(test: &str) -> (TempRoot, PathBuf, Mutex<Connection>) {
        let (temp, root, db) = indexed(test, &["Pack/cover.jpg", "Pack/Hook.stl", "Pack/A/a.stl", "Pack/B/b.stl", "Other/o.stl"]);
        let second = temp.0.join("second");
        tree(&second, &["Kit/k.stl", "Kit/l.stl"]);
        add_library_row(&db, "second", &second);
        scan_index(&db, "second", &second, &walk_dirs(&second), false, &AtomicBool::new(false), &|_| {}).unwrap();
        (temp, root, db)
    }

    /// The database's files as they are on disk.
    fn source_bytes(temp: &TempRoot) -> (Vec<u8>, Vec<u8>) {
        (fs::read(temp.0.join("index.db")).unwrap(), fs::read(temp.0.join("index.db-wal")).unwrap())
    }

    #[test]
    fn the_probe_reports_counts_and_times_for_an_invented_index() {
        let (temp, root, db) = probe_source("probe_report");
        // A second owner for one file, as a stopped scan can leave.
        let a = root.join("Pack/A");
        let dirs = walk_dirs(&a);
        let files: Vec<ScannedFile> = dirs.values().flat_map(|(files, _)| files.iter().cloned()).collect();
        insert_record(&db.lock().unwrap(), "lib", &compute_record(&root, &a, dirs[&a].1, files)).unwrap();
        let before = source_bytes(&temp);
        assert!(!before.1.is_empty(), "the rows are still in the log");

        let mut report = Vec::new();
        let verdict = probe(Some(temp.0.join("index.db").into()), &mut report);
        assert_eq!(verdict, Ok(()), "{report:#?}");
        // Seen with `--nocapture`.
        println!("{}", report.join("\n"));
        let counts: Vec<&str> = report.iter().map(|line| line.split(" split_ms=").next().unwrap()).collect();
        assert_eq!(counts, [
            "libraries=2 files=7 outside_root=0",
            "no-choice grouping: released_models=3 current_models=3 identical=yes",
            "stored index: models=4 only_stored=1 only_computed=0 owner_pairs_differing=1 paths_with_two_owners=1",
            "largest folder: files=4 listed_after_split=3",
            "whole library: files=8 listed_after_split=3",
        ]);
        for line in &report[3..] {
            assert!(line.contains(" split_ms=") && line.contains(" regroup_ms="), "{line}");
        }
        let root = temp.0.to_string_lossy().into_owned();
        assert!(report.iter().all(|line| !line.contains(&root) && !line.contains("Pack")), "{report:#?}");
        // The index it was given is only read.
        assert_eq!(source_bytes(&temp), before);
    }

    #[test]
    fn the_probe_fails_without_an_index_it_can_read() {
        let (temp, _root, _db) = scan_fixture("probe_input");
        fs::write(temp.0.join("notes.db"), b"not a database, only some text that is long enough to be read as a header").unwrap();
        drop(crate::db::open(&temp.0.join("empty.db")).unwrap());
        let cases: [(&str, Option<PathBuf>, &str); 4] = [
            ("not set", None, "TROVE_SPLIT_PROBE_DB is not set"),
            ("missing", Some(temp.0.join("absent.db")), "the database can't be copied"),
            ("not a database", Some(temp.0.join("notes.db")), "the database can't be read"),
            ("nothing indexed", Some(temp.0.join("empty.db")), "no indexed files"),
        ];
        assert_eq!(cases.len(), 4);
        let mut failures = Vec::new();
        for (case, input, message) in cases {
            let got = probe(input.map(Into::into), &mut Vec::new());
            if got != Err(message) {
                failures.push(format!("{case}: {got:?}"));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn the_probe_catches_a_file_with_two_owners_or_a_stray_search_row() {
        let (temp, root, db) = indexed("probe_checks", &["Pack/cover.jpg", "Pack/A/a.stl", "Pack/B/b.stl"]);
        let path = temp.0.join("index.db");
        let want = stored_pairs(&db.lock().unwrap(), "lib").unwrap();
        assert_eq!(fixture_holds(&path, "lib", &want), Ok(()));

        let search = "a search row is missing, left over or doubled";
        db.lock().unwrap().execute_batch("INSERT INTO search_fts (kind, ref_id, text) SELECT kind, ref_id, text FROM search_fts LIMIT 1").unwrap();
        assert_eq!(fixture_holds(&path, "lib", &want), Err(search));
        rebuild_fts(&db.lock().unwrap()).unwrap();

        let a = root.join("Pack/A");
        let dirs = walk_dirs(&a);
        let files: Vec<ScannedFile> = dirs.values().flat_map(|(files, _)| files.iter().cloned()).collect();
        insert_record(&db.lock().unwrap(), "lib", &compute_record(&root, &a, dirs[&a].1, files)).unwrap();
        rebuild_fts(&db.lock().unwrap()).unwrap();
        assert_eq!(fixture_holds(&path, "lib", &want), Err("a file is missing, extra or owned twice"));
    }

    #[test]
    fn a_folder_key_is_rebuilt_as_the_walk_spells_it() {
        let (_temp, root, _db) = scan_fixture("rebuilt_folders");
        tree(&root, &["a.stl", "A/b.stl", "A/B/c.stl", "Creator/Series/x y/d.stl"]);
        let slashed = PathBuf::from(format!("{}/", root.display()));
        let mut failures = Vec::new();
        let mut checked = 0;
        for library in [root.clone(), slashed] {
            for dir in walk_dirs(&library).keys() {
                checked += 1;
                let rel = choice_key(&library, dir).unwrap();
                let rebuilt = folder_path(&library, &rel).map(|path| path.into_os_string());
                if rebuilt.as_deref() != Ok(dir.as_os_str()) {
                    failures.push(format!("{rel:?}: walked {dir:?}, rebuilt {rebuilt:?}"));
                }
            }
        }
        assert_eq!(checked, 8);
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn a_folder_key_that_leaves_the_library_or_lost_its_name_is_refused() {
        let cases: [(&str, &str); 10] = [
            ("..", INDEX_CHANGED),
            ("A/..", INDEX_CHANGED),
            ("A/../../B", INDEX_CHANGED),
            ("/etc", INDEX_CHANGED),
            ("A//B", INDEX_CHANGED),
            ("./A", INDEX_CHANGED),
            ("A/.", INDEX_CHANGED),
            ("A/", INDEX_CHANGED),
            ("lost\u{FFFD}name", UPDATE_FAILED),
            ("A/lost\u{FFFD}", UPDATE_FAILED),
        ];
        assert_eq!(cases.len(), 10);
        let mut failures = Vec::new();
        for (rel, message) in cases {
            let got = folder_path(Path::new("/library"), rel);
            if got != Err(message) {
                failures.push(format!("{rel:?}: {got:?}"));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_is_looked_for_without_following_links_below_the_library() {
        use std::os::unix::fs::symlink;
        let (temp, root, _db) = scan_fixture("linked_folders");
        tree(&root, &["A/B/c.stl", "file.stl"]);
        symlink(root.join("A"), root.join("link")).unwrap();
        symlink(&root, temp.0.join("linked-root")).unwrap();
        let linked_root = temp.0.join("linked-root");
        let cases: [(&str, &Path, &str, Result<bool, &str>); 9] = [
            ("the root", &root, "", Ok(true)),
            ("a folder", &root, "A/B", Ok(true)),
            ("a linked root", &linked_root, "", Ok(true)),
            ("below a linked root", &linked_root, "A/B", Ok(true)),
            ("gone", &root, "A/gone", Ok(false)),
            ("gone with its parent", &root, "gone/B", Ok(false)),
            ("a link", &root, "link", Err(INDEX_CHANGED)),
            ("through a link", &root, "link/B", Err(INDEX_CHANGED)),
            ("a file in its place", &root, "file.stl", Err(FOLDER_UNREADABLE)),
        ];
        assert_eq!(cases.len(), 9);
        let mut failures = Vec::new();
        for (case, library, rel, want) in cases {
            let got = folder_is_there(library, &folder_path(library, rel).unwrap());
            if got != want {
                failures.push(format!("{case}: {got:?}"));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }
}
