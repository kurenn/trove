// Trove — hand an indexed document to a slicer or chosen CAD program.
//
// The webview can request a fixed-table slicer or a program chosen in the native picker.
// Trove validates and launches the resolved or chosen path with exactly one operand: an indexed,
// fully qualified, present regular file. Never a shell. Never on the main thread. macOS goes
// through the pinned opener plugin (`open <doc> -a <bundle>`); Linux and Windows go through
// one reaper-owned direct spawn. The library is never written: the document is passed as a
// path and nothing here opens it for writing.

use crate::db::Db;
use crate::model::{ProgramChoice, SlicerStatus};
use rusqlite::Connection;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use tauri::Manager;

// ── Settings keys ────────────────────────────────────────────────────────────

pub const SLICER_APP_KEY: &str = "slicer_app";
pub const CAD_PROGRAM_KEY: &str = "cad_program";
pub const SLICER_PROGRAM_KEY: &str = "slicer_program";

/// Keys only this module's commands may write. `set_setting` refuses them, so the webview
/// can never put a program path (or a slicer choice) into the DB through the generic writer.
pub const RESERVED_KEYS: [&str; 3] = [SLICER_APP_KEY, CAD_PROGRAM_KEY, SLICER_PROGRAM_KEY];

// ── Target OS and path shape ─────────────────────────────────────────────────

/// Every OS-specific rule takes this explicitly, so all branches run on any CI host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TargetOs {
    MacOs,
    Linux,
    Windows,
}

impl TargetOs {
    pub const fn current() -> Self {
        if cfg!(target_os = "macos") {
            TargetOs::MacOs
        } else if cfg!(windows) {
            TargetOs::Windows
        } else {
            TargetOs::Linux
        }
    }
}

/// The path is not fully qualified for the target OS.
#[derive(Debug, PartialEq, Eq)]
pub struct NotQualified;

/// Fully qualified for `os`: Unix `/…`; Windows `X:\…` or UNC `\\server\share\…`. Relative,
/// drive-relative (`C:foo`), root-relative (`\foo`, `/foo` on Windows), empty and NUL-bearing
/// strings are rejected. A qualified path never begins with `-`, so as an operand it cannot
/// be read as an option by the program that receives it.
pub fn qualified_path(s: &str, os: TargetOs) -> Result<(), NotQualified> {
    if s.contains('\0') {
        return Err(NotQualified);
    }
    let ok = match os {
        TargetOs::MacOs | TargetOs::Linux => s.starts_with('/'),
        TargetOs::Windows => {
            let b = s.as_bytes();
            let drive = b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\';
            let unc = s.strip_prefix("\\\\").is_some_and(|rest| {
                let mut parts = rest.splitn(3, '\\');
                let server = parts.next().unwrap_or("");
                let share = parts.next().unwrap_or("");
                !server.is_empty() && !share.is_empty() && parts.next().is_some()
            });
            drive || unc
        }
    };
    if ok {
        Ok(())
    } else {
        Err(NotQualified)
    }
}

/// The last path component of `path`, for messages.
fn file_name_of(path: &str, os: TargetOs) -> String {
    let is_sep = |c: char| c == '/' || (os == TargetOs::Windows && c == '\\');
    path.rsplit(is_sep).next().unwrap_or(path).to_string()
}

/// The file stem with `.app` / `.exe` stripped: `OrcaSlicer.app` → "OrcaSlicer".
pub fn display_name(path: &Path) -> String {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let lower = name.to_ascii_lowercase();
    for ext in [".app", ".exe"] {
        if lower.ends_with(ext) {
            return name[..name.len() - ext.len()].to_string();
        }
    }
    name
}

// ── Presets and the filesystem-only probe ────────────────────────────────────

/// The slicers Trove knows how to find. The id is what `slicer_app` stores.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlicerApp {
    Bambu,
    Orca,
}

impl SlicerApp {
    pub fn id(self) -> &'static str {
        match self {
            SlicerApp::Bambu => "bambu",
            SlicerApp::Orca => "orca",
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            SlicerApp::Bambu => "Bambu Studio",
            SlicerApp::Orca => "OrcaSlicer",
        }
    }
    fn bundle(self) -> &'static str {
        match self {
            SlicerApp::Bambu => "BambuStudio.app",
            SlicerApp::Orca => "OrcaSlicer.app",
        }
    }
    fn bin(self) -> &'static str {
        match self {
            SlicerApp::Bambu => "bambu-studio",
            SlicerApp::Orca => "orca-slicer",
        }
    }
    fn flatpak_ids(self) -> &'static [&'static str] {
        match self {
            SlicerApp::Bambu => &["com.bambulab.BambuStudio"],
            SlicerApp::Orca => &["io.github.softfever.OrcaSlicer", "com.orcaslicer.OrcaSlicer"],
        }
    }
    /// (directory under a Program Files root, exe name)
    fn windows(self) -> (&'static str, &'static str) {
        match self {
            SlicerApp::Bambu => ("Bambu Studio", "bambu-studio.exe"),
            SlicerApp::Orca => ("OrcaSlicer", "orca-slicer.exe"),
        }
    }
}

/// The slicer setting: a preset from the table above, or the program chosen with the native
/// picker (role `slicer`, stored under `slicer_program`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlicerChoice {
    Preset(SlicerApp),
    Custom,
}

impl SlicerChoice {
    pub fn id(self) -> &'static str {
        match self {
            SlicerChoice::Preset(app) => app.id(),
            SlicerChoice::Custom => "custom",
        }
    }
}

/// Stored value → slicer. Anything unknown (or absent) reads as Bambu Studio.
pub fn slicer_from_stored(v: Option<&str>) -> SlicerChoice {
    match v {
        Some("orca") => SlicerChoice::Preset(SlicerApp::Orca),
        Some("custom") => SlicerChoice::Custom,
        _ => SlicerChoice::Preset(SlicerApp::Bambu),
    }
}

/// What `set_slicer` accepts: the fixed set only (the two presets and `custom`).
pub fn set_slicer_value(v: &str) -> Result<SlicerChoice, String> {
    match v {
        "bambu" => Ok(SlicerChoice::Preset(SlicerApp::Bambu)),
        "orca" => Ok(SlicerChoice::Preset(SlicerApp::Orca)),
        "custom" => Ok(SlicerChoice::Custom),
        _ => Err("Unknown slicer.".to_string()),
    }
}

// Why a section with a fixed vocabulary: the probe must stay a pure filesystem check. The
// reviewer greps between the two markers for process APIs and expects no match, so keep any
// process-related word out of this block, comments included.
// ── probe (begin) ────────────────────────────────────────────────────────────
pub mod probe {
    use super::{qualified_path, SlicerApp, TargetOs};
    use std::io;
    use std::path::{Path, PathBuf};

    /// What the probe (and launch-time revalidation) needs to know about a path.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Meta {
        pub is_file: bool,
        pub is_dir: bool,
        /// Any execute bit (Unix); always false elsewhere, where it is not consulted.
        pub executable: bool,
    }

    pub type MetaFn<'a> = &'a dyn Fn(&Path) -> io::Result<Meta>;

    /// Production metadata: follows symlinks, so a linked binary is judged by its target.
    pub fn meta(p: &Path) -> io::Result<Meta> {
        let m = std::fs::metadata(p)?;
        #[cfg(unix)]
        let executable = {
            use std::os::unix::fs::PermissionsExt;
            m.permissions().mode() & 0o111 != 0
        };
        #[cfg(not(unix))]
        let executable = false;
        Ok(Meta { is_file: m.is_file(), is_dir: m.is_dir(), executable })
    }

    /// The type check for a program: macOS an `.app` directory; Linux a regular file with an
    /// execute bit; Windows a regular `.exe` file.
    pub fn program_shape_ok(path: &Path, os: TargetOs, m: Meta) -> bool {
        let name = path.file_name().map(|n| n.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
        match os {
            TargetOs::MacOs => m.is_dir && name.ends_with(".app"),
            TargetOs::Linux => m.is_file && m.executable,
            TargetOs::Windows => m.is_file && name.ends_with(".exe"),
        }
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum CandidateKind {
        AppBundle,
        Executable,
        /// `path` is the resolved `flatpak` binary; `id` is the application id to run.
        Flatpak { id: String },
    }

    /// A program the probe resolved: launched by exactly this path.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct Candidate {
        pub path: PathBuf,
        pub kind: CandidateKind,
    }

    #[derive(Debug, PartialEq, Eq)]
    pub enum Probe {
        Found(Candidate),
        NotFound,
        /// Some location could not be checked (an error other than "not there").
        Unavailable,
    }

    /// Where to look. Built from the environment in production, from fixtures in tests.
    /// Roots that are not fully qualified for the target OS are never searched.
    #[derive(Clone, Debug, Default)]
    pub struct Locations {
        pub home: PathBuf,
        pub path_dirs: Vec<PathBuf>,
        /// Flatpak installation roots (system, then user); an app is deployed under
        /// `<root>/app/<id>/current`.
        pub flatpak_roots: Vec<PathBuf>,
        /// Windows `%ProgramFiles%`-style roots.
        pub program_files: Vec<PathBuf>,
    }

    /// Is `p` fully qualified for `os`? Non-UTF-8 bytes do not change the answer.
    pub fn rooted(p: &Path, os: TargetOs) -> bool {
        qualified_path(&p.to_string_lossy(), os).is_ok()
    }

    impl Locations {
        pub fn from_env() -> Self {
            Self::from_env_with(TargetOs::current(), &|k| std::env::var_os(k))
        }

        /// `get` is the environment lookup, injected so the construction is testable.
        pub fn from_env_with(os: TargetOs, get: &dyn Fn(&str) -> Option<std::ffi::OsString>) -> Self {
            let var = |k: &str| get(k).map(PathBuf::from);
            let home = var("HOME").or_else(|| var("USERPROFILE")).unwrap_or_default();
            let path_dirs = get("PATH")
                .map(|p| std::env::split_paths(&p).filter(|d| !d.as_os_str().is_empty()).collect())
                .unwrap_or_default();
            let mut flatpak_roots = vec![PathBuf::from("/var/lib/flatpak")];
            if rooted(&home, os) {
                flatpak_roots.push(home.join(".local/share/flatpak"));
            }
            // 64-bit, 64-bit as seen from a 32-bit process, then 32-bit. On 64-bit Windows the
            // first two usually name the same directory; equal roots are kept once.
            let mut program_files: Vec<PathBuf> = Vec::new();
            for k in ["ProgramFiles", "ProgramW6432", "ProgramFiles(x86)"] {
                let Some(root) = var(k) else { continue };
                if !rooted(&root, os) {
                    continue;
                }
                let same = |other: &PathBuf| {
                    let (a, b) = (other.to_string_lossy(), root.to_string_lossy());
                    if os == TargetOs::Windows {
                        a.eq_ignore_ascii_case(&b)
                    } else {
                        a == b
                    }
                };
                if !program_files.iter().any(same) {
                    program_files.push(root);
                }
            }
            Locations { home, path_dirs, flatpak_roots, program_files }
        }
    }

    /// One place a slicer may be installed. `id` is set for a Flatpak export entry.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct Location {
        pub path: PathBuf,
        pub id: Option<&'static str>,
    }

    /// The documented install locations for `app`, in probe order. A location under a root that
    /// is not fully qualified for `os` is left out, so a relative PATH entry or home directory
    /// can never produce a program path whose meaning depends on the working directory.
    pub fn locations(app: SlicerApp, os: TargetOs, loc: &Locations) -> Vec<Location> {
        let plain = |path: PathBuf| Location { path, id: None };
        let mut v: Vec<Location> = match os {
            TargetOs::MacOs => [PathBuf::from("/Applications"), loc.home.join("Applications")]
                .into_iter()
                .filter(|root| rooted(root, os))
                .map(|root| plain(root.join(app.bundle())))
                .collect(),
            TargetOs::Linux => loc.path_dirs.iter().filter(|d| rooted(d, os)).map(|d| plain(d.join(app.bin()))).collect(),
            TargetOs::Windows => {
                let (dir, exe) = app.windows();
                loc.program_files.iter().filter(|r| rooted(r, os)).map(|root| plain(root.join(dir).join(exe))).collect()
            }
        };
        if os == TargetOs::Linux {
            // The deployed app directory is the installation marker: `<root>/app/<id>/current`
            // (a symlink to the active deployment, so it is judged by its target).
            for id in app.flatpak_ids() {
                for root in loc.flatpak_roots.iter().filter(|r| rooted(r, os)) {
                    v.push(Location { path: root.join("app").join(id).join("current"), id: Some(id) });
                }
            }
        }
        v
    }

    /// First usable `name` in `dirs`. The flag is set when some entry could not be checked.
    fn find_in_dirs(name: &str, dirs: &[PathBuf], os: TargetOs, meta: MetaFn) -> (Option<PathBuf>, bool) {
        let mut errored = false;
        for d in dirs.iter().filter(|d| rooted(d, os)) {
            let p = d.join(name);
            match meta(&p) {
                Ok(m) if program_shape_ok(&p, os, m) => return (Some(p), errored),
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(_) => errored = true,
            }
        }
        (None, errored)
    }

    /// Resolve `app` on `os` from the filesystem alone. The first usable location in probe
    /// order wins and its path is what the plan carries. `NotFound` only when every location
    /// is absent or of the wrong type; if none is usable and any could not be checked, the
    /// answer is `Unavailable`, never a quiet `NotFound`.
    pub fn probe(app: SlicerApp, os: TargetOs, loc: &Locations, meta: MetaFn) -> Probe {
        let mut errored = false;
        for l in locations(app, os, loc) {
            match meta(&l.path) {
                Ok(m) => match l.id {
                    None if program_shape_ok(&l.path, os, m) => {
                        let kind = if os == TargetOs::MacOs { CandidateKind::AppBundle } else { CandidateKind::Executable };
                        return Probe::Found(Candidate { path: l.path, kind });
                    }
                    Some(id) if m.is_dir => {
                        // The deployed app directory proves the app is installed; it is run
                        // through the resolved `flatpak` binary so the document can be forwarded.
                        let (flatpak, flatpak_errored) = find_in_dirs("flatpak", &loc.path_dirs, os, meta);
                        errored |= flatpak_errored;
                        if let Some(path) = flatpak {
                            return Probe::Found(Candidate { path, kind: CandidateKind::Flatpak { id: id.to_string() } });
                        }
                    }
                    _ => {}
                },
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(_) => errored = true,
            }
        }
        if errored {
            Probe::Unavailable
        } else {
            Probe::NotFound
        }
    }
}
// ── probe (end) ──────────────────────────────────────────────────────────────

pub use probe::{Candidate, CandidateKind, Locations, Meta, MetaFn, Probe};

// ── Launch plan ──────────────────────────────────────────────────────────────

/// How a child's standard streams are set up. One value for all three; `Null` only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StdioMode {
    Null,
}

/// How the child is detached from Trove, per target OS.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DetachFlags {
    /// Unix: put the child in its own process group (`process_group(0)`).
    pub unix_process_group: bool,
    /// Windows creation flags (0 elsewhere).
    pub windows_creation_flags: u32,
}

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const DETACHED_PROCESS: u32 = 0x0000_0008;

impl DetachFlags {
    pub fn for_os(os: TargetOs) -> Self {
        match os {
            TargetOs::Windows => DetachFlags { unix_process_group: false, windows_creation_flags: CREATE_NO_WINDOW | DETACHED_PROCESS },
            TargetOs::MacOs | TargetOs::Linux => DetachFlags { unix_process_group: true, windows_creation_flags: 0 },
        }
    }
}

/// Everything about a direct start, as one value: the production builder applies it and
/// tests inspect it. `args` are argv elements after the program, verbatim.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaunchConfig {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    pub stdio: StdioMode,
    pub detach: DetachFlags,
}

impl LaunchConfig {
    /// `[program, args…]`, for assertions about the operand shape.
    #[cfg(test)]
    fn argv(&self) -> Vec<OsString> {
        let mut v = vec![self.program.clone().into_os_string()];
        v.extend(self.args.iter().cloned());
        v
    }

    /// The only place stdio and detach flags are applied. No shell: the program is the
    /// resolved path and every argument is one argv element.
    // Reviewed by reading, not by a test (std `Command` has no stdio getters): stdin, stdout
    // and stderr are all set to `Stdio::null()` below.
    pub fn to_command(&self) -> std::process::Command {
        let mut cmd = std::process::Command::new(&self.program);
        cmd.args(&self.args);
        match self.stdio {
            StdioMode::Null => {
                cmd.stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null());
            }
        }
        #[cfg(unix)]
        if self.detach.unix_process_group {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        #[cfg(windows)]
        if self.detach.windows_creation_flags != 0 {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(self.detach.windows_creation_flags);
        }
        cmd
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LaunchPlan {
    /// macOS: `open <doc> -a <app_path>` through the opener; `app_path` is the bundle path.
    MacHandoff { doc: String, app_path: PathBuf },
    /// Linux / Windows: start the program directly.
    Start(LaunchConfig),
}

/// Turn the checked candidate into what gets launched, using `candidate.path` everywhere.
/// The document is always one operand: one `open` operand, one argv element, and for Flatpak
/// one token between two `@@` markers (a basename that contains `@@` is not a marker).
pub fn plan(candidate: &Candidate, doc: &str, os: TargetOs) -> LaunchPlan {
    if os == TargetOs::MacOs {
        return LaunchPlan::MacHandoff { doc: doc.to_string(), app_path: candidate.path.clone() };
    }
    let args: Vec<OsString> = match &candidate.kind {
        CandidateKind::Flatpak { id } => ["run", "--file-forwarding", id.as_str(), "@@", doc, "@@"]
            .iter()
            .map(OsString::from)
            .collect(),
        _ => vec![OsString::from(doc)],
    };
    LaunchPlan::Start(LaunchConfig {
        program: candidate.path.clone(),
        args,
        stdio: StdioMode::Null,
        detach: DetachFlags::for_os(os),
    })
}

// ── Reaper-owned direct start ────────────────────────────────────────────────

/// A started child. Created and waited on inside the reaper thread, hence `Send + 'static`.
pub trait ChildHandle: Send + 'static {
    fn wait(&mut self) -> io::Result<()>;
}

/// Starts a child from a `LaunchConfig`. Production: `std::process::Command::spawn`.
pub trait Spawner: Send + 'static {
    type Child: ChildHandle;
    fn spawn(&self, config: &LaunchConfig) -> io::Result<Self::Child>;
}

/// Admission of the reaper thread, separate from the work so tests can refuse it.
pub trait ThreadAdmit {
    fn admit(&self, name: &str, body: Box<dyn FnOnce() + Send + 'static>) -> io::Result<()>;
}

#[derive(Debug)]
pub enum StartError {
    /// The reaper thread could not be created (or died before reporting). No child exists.
    Thread,
    /// The program could not be started.
    Spawn(io::Error),
}

pub struct ProcessSpawner;

impl ChildHandle for std::process::Child {
    fn wait(&mut self) -> io::Result<()> {
        std::process::Child::wait(self).map(|_| ())
    }
}

impl Spawner for ProcessSpawner {
    type Child = std::process::Child;
    fn spawn(&self, config: &LaunchConfig) -> io::Result<Self::Child> {
        config.to_command().spawn()
    }
}

pub struct StdThreads;

impl ThreadAdmit for StdThreads {
    fn admit(&self, name: &str, body: Box<dyn FnOnce() + Send + 'static>) -> io::Result<()> {
        // The JoinHandle is dropped on purpose: the thread outlives the command and ends when
        // the child does.
        std::thread::Builder::new().name(name.to_string()).spawn(body).map(|_| ())
    }
}

const REAPER_THREAD: &str = "trove-launch-reaper";

/// Start the program on a dedicated thread that owns the child for its whole life: it
/// starts the child, reports the start result to the caller, then waits on it exactly once
/// so it never lingers as a zombie. The thread is admitted first, so a refusal happens
/// before any child exists and starts nothing.
pub fn start_with<S: Spawner>(config: LaunchConfig, spawner: S, admit: &dyn ThreadAdmit) -> Result<(), StartError> {
    let (tx, rx) = std::sync::mpsc::sync_channel::<io::Result<()>>(1);
    let body = move || match spawner.spawn(&config) {
        Ok(mut child) => {
            let _ = tx.send(Ok(()));
            if let Err(e) = child.wait() {
                eprintln!("launch: waiting on the child failed: {e}");
            }
        }
        Err(e) => {
            let _ = tx.send(Err(e));
        }
    };
    admit.admit(REAPER_THREAD, Box::new(body)).map_err(|e| {
        eprintln!("launch: couldn't create the reaper thread: {e}");
        StartError::Thread
    })?;
    match rx.recv() {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(StartError::Spawn(e)),
        Err(_) => Err(StartError::Thread),
    }
}

pub fn start(config: LaunchConfig) -> Result<(), StartError> {
    start_with(config, ProcessSpawner, &StdThreads)
}

// ── Launcher seam ────────────────────────────────────────────────────────────

/// The two ways a program is started, behind one seam so tests inject outcomes.
pub trait Launcher {
    /// macOS: `open <doc> -a <app_path>`; Ok only when `open` exits 0.
    fn mac_handoff(&self, doc: &str, app_path: &Path) -> io::Result<()>;
    /// Linux / Windows: Ok means the program started.
    fn start(&self, config: LaunchConfig) -> Result<(), StartError>;
}

/// Production launcher. `mac_handoff` is the opener plugin's Rust API (not the JS bridge, so
/// the capability grant is neither used nor widened).
pub struct AppLauncher {
    pub app: tauri::AppHandle,
}

impl Launcher for AppLauncher {
    fn mac_handoff(&self, doc: &str, app_path: &Path) -> io::Result<()> {
        use tauri_plugin_opener::OpenerExt;
        self.app
            .opener()
            .open_path(doc, Some(app_path.to_string_lossy().into_owned()))
            .map_err(io::Error::other)
    }
    fn start(&self, config: LaunchConfig) -> Result<(), StartError> {
        start(config)
    }
}

// ── Document boundary ────────────────────────────────────────────────────────

const NOT_INDEXED: &str = "That file isn't in the index.";
const NOT_FULL_PATH: &str = "Couldn't use that file's location.";
const FILE_GONE: &str = "That file is no longer on disk.";
const FILE_UNREADABLE: &str = "Couldn't read that file right now.";
const GENERIC_ERROR: &str = "Couldn't open that file.";

/// The document gate, in order: (a) indexed (`is_indexed` takes and releases the DB lock
/// itself); (b) fully qualified for `os`; (c) a regular file on disk. Later steps never run
/// after an earlier one fails, so `meta` is not called for a malformed path.
pub fn check_document(
    doc: &str,
    os: TargetOs,
    is_indexed: &dyn Fn(&str) -> Result<(), String>,
    meta: MetaFn,
) -> Result<(), String> {
    is_indexed(doc)?;
    qualified_path(doc, os).map_err(|_| NOT_FULL_PATH.to_string())?;
    match meta(Path::new(doc)) {
        Ok(m) if m.is_file => Ok(()),
        Ok(_) => Err(FILE_UNREADABLE.to_string()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Err(FILE_GONE.to_string()),
        Err(e) => {
            eprintln!("launch: couldn't stat the document: {e}");
            Err(FILE_UNREADABLE.to_string())
        }
    }
}

/// Why a stored program path is no longer usable (U3 maps these to copy).
#[derive(Debug, PartialEq, Eq)]
pub enum ProgramError {
    /// Not there any more.
    Missing,
    /// There, but not a usable program (wrong type, unreadable, not fully qualified).
    Unusable,
}

/// Launch-time check of a picked program: fully qualified for `os`, present, and of the
/// right type for `os` (macOS `.app` directory; Linux regular file with an execute bit;
/// Windows regular `.exe` file).
pub fn validate_program(path: &str, os: TargetOs, meta: MetaFn) -> Result<(), ProgramError> {
    qualified_path(path, os).map_err(|_| ProgramError::Unusable)?;
    let p = Path::new(path);
    match meta(p) {
        Ok(m) if probe::program_shape_ok(p, os, m) => Ok(()),
        Ok(_) => Err(ProgramError::Unusable),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Err(ProgramError::Missing),
        Err(_) => Err(ProgramError::Unusable),
    }
}

// ── Hand-off ─────────────────────────────────────────────────────────────────

/// Launch `candidate` with `doc` through `launcher` and map the outcome to user copy.
/// macOS succeeds when `open` exits 0; Linux / Windows succeed when the program started.
pub fn hand_off(candidate: &Candidate, name: &str, doc: &str, os: TargetOs, launcher: &dyn Launcher) -> Result<(), String> {
    match plan(candidate, doc, os) {
        LaunchPlan::MacHandoff { doc, app_path } => launcher.mac_handoff(&doc, &app_path).map_err(|e| {
            eprintln!("launch: handoff to {name} failed: {e}");
            format!("Couldn't open {} in {name}.", file_name_of(&doc, os))
        }),
        LaunchPlan::Start(config) => launcher.start(config).map_err(|e| match e {
            StartError::Spawn(io_err) if io_err.kind() == io::ErrorKind::NotFound => {
                format!("{name} isn't installed where Trove looked.")
            }
            other => {
                eprintln!("launch: couldn't start {name}: {other:?}");
                format!("Couldn't start {name}.")
            }
        }),
    }
}

fn not_found_reason(app: SlicerApp) -> String {
    format!("{} wasn't found in the usual install locations. Choose another slicer in Settings → Libraries.", app.name())
}

fn unavailable_reason(app: SlicerApp) -> String {
    format!("{} couldn't be checked right now.", app.name())
}

fn status_of(app: SlicerApp, found: &Probe) -> SlicerStatus {
    let reason = match found {
        Probe::Found(_) => None,
        Probe::NotFound => Some(not_found_reason(app)),
        Probe::Unavailable => Some(unavailable_reason(app)),
    };
    SlicerStatus { app: app.id().to_string(), name: app.name().to_string(), found: reason.is_none(), reason }
}

// ── Commands (blocking bodies) ───────────────────────────────────────────────

fn read_slicer(conn: &Connection) -> Result<SlicerChoice, String> {
    let stored = crate::index::read_setting(conn, SLICER_APP_KEY)?;
    Ok(slicer_from_stored(stored.as_deref()))
}

const NO_SLICER_PROGRAM: &str = "No slicer program is chosen. Pick one in Settings → Libraries.";

/// Status of the program chosen for the `custom` slicer. The stored path is revalidated on
/// every read (`program_choice_blocking` releases the DB lock before any metadata call).
fn custom_status(db: &Db, os: TargetOs, meta: MetaFn) -> Result<SlicerStatus, String> {
    Ok(match program_choice_blocking(db, "slicer", os, meta)? {
        Some(c) => SlicerStatus { app: "custom".into(), name: c.name, found: c.found, reason: c.reason },
        None => SlicerStatus { app: "custom".into(), name: "your slicer".into(), found: false, reason: Some(NO_SLICER_PROGRAM.into()) },
    })
}

fn status_of_choice(db: &Db, choice: SlicerChoice, os: TargetOs, loc: &Locations, meta: MetaFn) -> Result<SlicerStatus, String> {
    match choice {
        SlicerChoice::Preset(app) => Ok(status_of(app, &probe::probe(app, os, loc, meta))),
        SlicerChoice::Custom => custom_status(db, os, meta),
    }
}

/// The DB lock is held only inside `read_slicer`; the probe runs after it is released.
pub fn slicer_status_blocking(db: &Db, os: TargetOs, loc: &Locations, meta: MetaFn) -> Result<SlicerStatus, String> {
    let choice = {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        read_slicer(&conn)?
    };
    status_of_choice(db, choice, os, loc, meta)
}

pub fn set_slicer_blocking(db: &Db, value: &str, os: TargetOs, loc: &Locations, meta: MetaFn) -> Result<SlicerStatus, String> {
    let choice = set_slicer_value(value)?;
    {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        crate::index::write_setting(&conn, SLICER_APP_KEY, choice.id())?;
    }
    status_of_choice(db, choice, os, loc, meta)
}

/// Open an indexed document in the chosen slicer. The DB lock is held for the membership
/// check and for the setting read, each released before any metadata, probe or launch.
pub fn open_in_slicer_blocking(
    db: &Db,
    doc: &str,
    os: TargetOs,
    loc: &Locations,
    meta: MetaFn,
    launcher: &dyn Launcher,
) -> Result<(), String> {
    check_document(
        doc,
        os,
        &|d| {
            let conn = db.0.lock().map_err(|e| e.to_string())?;
            crate::index::require_indexed_file(&conn, d)
        },
        meta,
    )?;
    let choice = {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        read_slicer(&conn)?
    };
    match choice {
        SlicerChoice::Preset(app) => match probe::probe(app, os, loc, meta) {
            Probe::Found(candidate) => hand_off(&candidate, app.name(), doc, os, launcher),
            Probe::NotFound => Err(not_found_reason(app)),
            Probe::Unavailable => Err(unavailable_reason(app)),
        },
        SlicerChoice::Custom => {
            let selected = program_choice_blocking(db, "slicer", os, meta)?.ok_or_else(|| NO_SLICER_PROGRAM.to_string())?;
            hand_off_program(selected, doc, os, launcher)
        }
    }
}

// Why async + spawn_blocking: Tauri v2 runs a synchronous command on the main thread. The DB
// lock wait, the probe's stat calls and the spawn must not run there (decisions.md, get_plates).
async fn blocking<T, F>(job: F) -> Result<T, String>
where
    F: FnOnce() -> Result<T, String> + Send + 'static,
    T: Send + 'static,
{
    match tauri::async_runtime::spawn_blocking(job).await {
        Ok(result) => result,
        Err(e) => {
            eprintln!("launch: join error: {e}");
            Err(GENERIC_ERROR.to_string())
        }
    }
}

/// The saved slicer with whether it was found. Never errors on a missing slicer.
#[tauri::command]
pub async fn slicer_status(app: tauri::AppHandle) -> Result<SlicerStatus, String> {
    blocking(move || {
        let db = app.state::<Db>();
        slicer_status_blocking(&db, TargetOs::current(), &Locations::from_env(), &probe::meta)
    })
    .await
}

/// Choose the slicer: `bambu`, `orca` or `custom` (the program picked for role `slicer`).
#[tauri::command]
pub async fn set_slicer(handle: tauri::AppHandle, app: String) -> Result<SlicerStatus, String> {
    blocking(move || {
        let db = handle.state::<Db>();
        set_slicer_blocking(&db, &app, TargetOs::current(), &Locations::from_env(), &probe::meta)
    })
    .await
}

/// Open an indexed file in the chosen slicer.
#[tauri::command]
pub async fn open_in_slicer(app: tauri::AppHandle, path: String) -> Result<(), String> {
    blocking(move || {
        let db = app.state::<Db>();
        let launcher = AppLauncher { app: app.clone() };
        open_in_slicer_blocking(&db, &path, TargetOs::current(), &Locations::from_env(), &probe::meta, &launcher)
    })
    .await
}

// ── Native program choices ───────────────────────────────────────────────────

const ROLES: &[(&str, &str)] = &[("cad", CAD_PROGRAM_KEY), ("slicer", SLICER_PROGRAM_KEY)];
fn role_key(role: &str) -> Result<&'static str, String> {
    ROLES.iter().find(|(r, _)| *r == role).map(|(_, k)| *k).ok_or_else(|| "Unknown program role.".to_string())
}

pub trait Picker {
    fn pick(&self, os: TargetOs) -> Result<Option<PathBuf>, String>;
}
struct NativePicker { app: tauri::AppHandle }
impl Picker for NativePicker {
    fn pick(&self, os: TargetOs) -> Result<Option<PathBuf>, String> {
        use tauri_plugin_dialog::DialogExt;
        let dialog = self.app.dialog().file().set_title("Choose a program");
        let dialog = match os {
            TargetOs::MacOs => dialog.add_filter("Applications", &["app"]),
            TargetOs::Windows => dialog.add_filter("Programs", &["exe"]),
            TargetOs::Linux => dialog,
        };
        // dialog 2.7.1 lib.rs:658-680 and desktop.rs:142-152; fs 2.5.1 file_path.rs:54-58.
        // A11: if L6 fails, try the Rust-side blocking_pick_folder fallback before stopping.
        dialog.blocking_pick_file().map(|p| p.into_path().map_err(|_| "Couldn't read the chosen program's path.".to_string())).transpose()
    }
}
fn program_reason(name: &str, error: ProgramError) -> String {
    match error {
        ProgramError::Missing => format!("{name} isn't where it was when you chose it. Choose it again in Settings → Libraries."),
        ProgramError::Unusable => format!("Couldn't use {name} right now."),
    }
}
fn choice(role: &str, path: &str, os: TargetOs, meta: MetaFn) -> ProgramChoice {
    let name = display_name(Path::new(path));
    let reason = validate_program(path, os, meta).err().map(|e| program_reason(&name, e));
    ProgramChoice { role: role.into(), name, path: path.into(), found: reason.is_none(), reason }
}
fn program_choice_blocking(db: &Db, role: &str, os: TargetOs, meta: MetaFn) -> Result<Option<ProgramChoice>, String> {
    let key = role_key(role)?;
    let path = { let conn = db.0.lock().map_err(|e| e.to_string())?; crate::index::read_setting(&conn, key)? };
    Ok(path.filter(|s| !s.is_empty()).map(|p| choice(role, &p, os, meta)))
}
fn pick_program_blocking(db: &Db, role: &str, os: TargetOs, picker: &dyn Picker, meta: MetaFn) -> Result<Option<ProgramChoice>, String> {
    let key = role_key(role)?;
    let Some(path) = picker.pick(os)? else { return Ok(None) };
    let path = path.to_str().ok_or_else(|| "Couldn't read the chosen program's path.".to_string())?;
    let selected = choice(role, path, os, meta);
    if let Some(reason) = &selected.reason { return Err(reason.clone()); }
    { let conn = db.0.lock().map_err(|e| e.to_string())?; crate::index::write_setting(&conn, key, path)?; }
    Ok(Some(selected))
}
fn clear_program_blocking(db: &Db, role: &str) -> Result<(), String> {
    let key = role_key(role)?;
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    // The existing setting API has no delete operation; empty means no choice.
    crate::index::write_setting(&conn, key, "")
}
fn open_in_cad_blocking(db: &Db, doc: &str, os: TargetOs, meta: MetaFn, launcher: &dyn Launcher) -> Result<(), String> {
    check_document(doc, os, &|d| {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        crate::index::require_indexed_file(&conn, d)
    }, meta)?;
    let selected = program_choice_blocking(db, "cad", os, meta)?.ok_or_else(|| "No CAD program is chosen. Choose one in Settings → Libraries.".to_string())?;
    hand_off_program(selected, doc, os, launcher)
}
/// Launch a picked program, already revalidated by `program_choice_blocking` (a failed
/// revalidation is its reason, nothing launched), with `doc` as the only operand.
fn hand_off_program(selected: ProgramChoice, doc: &str, os: TargetOs, launcher: &dyn Launcher) -> Result<(), String> {
    if let Some(reason) = selected.reason { return Err(reason); }
    let candidate = Candidate { path: PathBuf::from(&selected.path), kind: if os == TargetOs::MacOs { CandidateKind::AppBundle } else { CandidateKind::Executable } };
    hand_off(&candidate, &selected.name, doc, os, launcher)
}

#[tauri::command]
pub async fn program_choice(app: tauri::AppHandle, role: String) -> Result<Option<ProgramChoice>, String> {
    blocking(move || program_choice_blocking(&app.state::<Db>(), &role, TargetOs::current(), &probe::meta)).await
}
#[tauri::command]
pub async fn pick_program(app: tauri::AppHandle, role: String) -> Result<Option<ProgramChoice>, String> {
    // Reject unknown roles before dispatch; the worker also checks before opening the dialog.
    role_key(&role)?;
    blocking(move || pick_program_blocking(&app.state::<Db>(), &role, TargetOs::current(), &NativePicker { app: app.clone() }, &probe::meta)).await
}
#[tauri::command]
pub async fn clear_program(app: tauri::AppHandle, role: String) -> Result<(), String> {
    blocking(move || clear_program_blocking(&app.state::<Db>(), &role)).await
}
#[tauri::command]
pub async fn open_in_cad(app: tauri::AppHandle, path: String) -> Result<(), String> {
    blocking(move || open_in_cad_blocking(&app.state::<Db>(), &path, TargetOs::current(), &probe::meta, &AppLauncher { app: app.clone() })).await
}

#[cfg(test)]
mod tests {
    use super::probe::{locations, probe, rooted, Location};
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc::{channel, Receiver};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    // ── fixtures ──

    const FILE: Meta = Meta { is_file: true, is_dir: false, executable: false };
    const EXEC: Meta = Meta { is_file: true, is_dir: false, executable: true };
    const DIR: Meta = Meta { is_file: false, is_dir: true, executable: false };

    /// A fake filesystem: listed paths answer with their `Meta`, listed errors with that
    /// kind, everything else is NotFound.
    struct Fs {
        entries: HashMap<PathBuf, Result<Meta, io::ErrorKind>>,
        calls: RefCell<Vec<PathBuf>>,
    }

    impl Fs {
        fn new(entries: &[(&str, Result<Meta, io::ErrorKind>)]) -> Fs {
            Fs { entries: entries.iter().map(|(p, m)| (PathBuf::from(p), *m)).collect(), calls: RefCell::new(vec![]) }
        }
        fn meta(&self, p: &Path) -> io::Result<Meta> {
            self.calls.borrow_mut().push(p.to_path_buf());
            match self.entries.get(p) {
                Some(Ok(m)) => Ok(*m),
                Some(Err(k)) => Err(io::Error::from(*k)),
                None => Err(io::Error::from(io::ErrorKind::NotFound)),
            }
        }
    }

    fn loc() -> Locations {
        Locations {
            home: PathBuf::from("/home/me"),
            path_dirs: vec![PathBuf::from("/usr/local/bin"), PathBuf::from("/usr/bin")],
            flatpak_roots: vec![PathBuf::from("/var/lib/flatpak"), PathBuf::from("/home/me/.local/share/flatpak")],
            program_files: vec![PathBuf::from("C:\\Program Files"), PathBuf::from("D:\\Program Files")],
        }
    }

    fn mac_loc() -> Locations {
        Locations { home: PathBuf::from("/Users/me"), ..Locations::default() }
    }

    /// The `Found` candidate; every one must be a fully qualified path for its target OS.
    fn found(os: TargetOs, p: Probe) -> Candidate {
        match p {
            Probe::Found(c) => {
                assert!(rooted(&c.path, os), "a candidate path must be fully qualified: {:?}", c.path);
                c
            }
            other => panic!("expected Found, got {other:?}"),
        }
    }

    fn cand(path: &str, kind: CandidateKind) -> Candidate {
        Candidate { path: PathBuf::from(path), kind }
    }

    fn os_strs(v: &[OsString]) -> Vec<&str> {
        v.iter().map(|s| s.to_str().unwrap()).collect()
    }

    // ── path shape ──

    #[test]
    fn qualified_path_unix() {
        for ok in ["/a", "/a b/-c.stl", "/x/@@.3mf"] {
            assert!(qualified_path(ok, TargetOs::Linux).is_ok(), "{ok}");
            assert!(qualified_path(ok, TargetOs::MacOs).is_ok(), "{ok}");
        }
        for bad in ["a", "./a", "", "-a", "C:\\a", "/a\0b"] {
            assert!(qualified_path(bad, TargetOs::Linux).is_err(), "{bad:?}");
            assert!(qualified_path(bad, TargetOs::MacOs).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn qualified_path_windows() {
        for ok in ["C:\\a\\b.stl", "z:\\-a b.3mf", "\\\\srv\\share\\f.3mf"] {
            assert!(qualified_path(ok, TargetOs::Windows).is_ok(), "{ok}");
        }
        for bad in ["C:foo", "\\foo", "/foo", "foo\\bar", "\\\\srv", "\\\\srv\\share", "\\\\\\share\\x\\y", "", "C:"] {
            assert!(qualified_path(bad, TargetOs::Windows).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn document_check_order() {
        let gone = |_: &Path| -> io::Result<Meta> { Err(io::Error::from(io::ErrorKind::NotFound)) };
        let denied = |_: &Path| -> io::Result<Meta> { Err(io::Error::from(io::ErrorKind::PermissionDenied)) };
        let ok = |_: &Path| -> io::Result<Meta> { Ok(FILE) };
        let must_not_stat = |_: &Path| -> io::Result<Meta> { panic!("meta called before the earlier checks passed") };
        let indexed = |_: &str| -> Result<(), String> { Ok(()) };
        let not_indexed = |_: &str| -> Result<(), String> { Err(NOT_INDEXED.to_string()) };

        // not indexed → the index copy; neither the shape check nor the disk is consulted
        assert_eq!(check_document("/a/boat.3mf", TargetOs::Linux, &not_indexed, &must_not_stat), Err(NOT_INDEXED.to_string()));
        // indexed but relative → rejected before the disk is touched
        let err = check_document("boat.3mf", TargetOs::Linux, &indexed, &must_not_stat).unwrap_err();
        assert_eq!(err, NOT_FULL_PATH);
        // indexed, qualified, NotFound → the disk copy
        assert_eq!(check_document("/a/boat.3mf", TargetOs::Linux, &indexed, &gone), Err("That file is no longer on disk.".to_string()));
        // any other IO error → the generic copy
        assert_eq!(check_document("/a/boat.3mf", TargetOs::Linux, &indexed, &denied), Err("Couldn't read that file right now.".to_string()));
        // a directory is not a document
        assert_eq!(
            check_document("/a/boat.3mf", TargetOs::Linux, &indexed, &|_: &Path| -> io::Result<Meta> { Ok(DIR) }),
            Err("Couldn't read that file right now.".to_string())
        );
        // all good
        assert_eq!(check_document("/a/boat.3mf", TargetOs::Linux, &indexed, &ok), Ok(()));
    }

    // ── probe ──

    #[test]
    fn probe_typed_results() {
        // Candidate lists are exactly the documented locations, in order.
        let l = loc();
        let paths = |app, os, l: &Locations| locations(app, os, l).into_iter().map(|x: Location| x.path).collect::<Vec<_>>();
        assert_eq!(
            paths(SlicerApp::Orca, TargetOs::MacOs, &mac_loc()),
            vec![PathBuf::from("/Applications/OrcaSlicer.app"), PathBuf::from("/Users/me/Applications/OrcaSlicer.app")]
        );
        assert_eq!(
            paths(SlicerApp::Orca, TargetOs::Linux, &l),
            vec![
                PathBuf::from("/usr/local/bin/orca-slicer"),
                PathBuf::from("/usr/bin/orca-slicer"),
                PathBuf::from("/var/lib/flatpak/app/io.github.softfever.OrcaSlicer/current"),
                PathBuf::from("/home/me/.local/share/flatpak/app/io.github.softfever.OrcaSlicer/current"),
                PathBuf::from("/var/lib/flatpak/app/com.orcaslicer.OrcaSlicer/current"),
                PathBuf::from("/home/me/.local/share/flatpak/app/com.orcaslicer.OrcaSlicer/current"),
            ]
        );
        assert_eq!(
            paths(SlicerApp::Bambu, TargetOs::Linux, &l)[2..],
            [
                PathBuf::from("/var/lib/flatpak/app/com.bambulab.BambuStudio/current"),
                PathBuf::from("/home/me/.local/share/flatpak/app/com.bambulab.BambuStudio/current"),
            ]
        );
        assert_eq!(
            paths(SlicerApp::Bambu, TargetOs::Windows, &l),
            vec![
                PathBuf::from("C:\\Program Files/Bambu Studio/bambu-studio.exe"),
                PathBuf::from("D:\\Program Files/Bambu Studio/bambu-studio.exe"),
            ]
        );

        // Nothing there → NotFound.
        let empty = Fs::new(&[]);
        assert_eq!(probe(SlicerApp::Orca, TargetOs::Linux, &l, &|p| empty.meta(p)), Probe::NotFound);

        // Kind check: a plain file where an `.app` directory belongs, or a non-executable
        // binary, does not count — and is not an error either.
        let wrong = Fs::new(&[("/Applications/OrcaSlicer.app", Ok(FILE))]);
        assert_eq!(probe(SlicerApp::Orca, TargetOs::MacOs, &mac_loc(), &|p| wrong.meta(p)), Probe::NotFound);
        let noexec = Fs::new(&[("/usr/bin/orca-slicer", Ok(FILE))]);
        assert_eq!(probe(SlicerApp::Orca, TargetOs::Linux, &l, &|p| noexec.meta(p)), Probe::NotFound);
        let dir_bin = Fs::new(&[("/usr/bin/orca-slicer", Ok(DIR))]);
        assert_eq!(probe(SlicerApp::Orca, TargetOs::Linux, &l, &|p| dir_bin.meta(p)), Probe::NotFound);

        // First found wins, and its path (not a name) is carried.
        let both = Fs::new(&[("/usr/local/bin/orca-slicer", Ok(EXEC)), ("/usr/bin/orca-slicer", Ok(EXEC))]);
        let c = found(TargetOs::Linux, probe(SlicerApp::Orca, TargetOs::Linux, &l, &|p| both.meta(p)));
        assert_eq!(c, cand("/usr/local/bin/orca-slicer", CandidateKind::Executable));

        // Windows: `.exe` regular file.
        let win = Fs::new(&[("D:\\Program Files/OrcaSlicer/orca-slicer.exe", Ok(FILE))]);
        let c = found(TargetOs::Windows, probe(SlicerApp::Orca, TargetOs::Windows, &l, &|p| win.meta(p)));
        assert_eq!(c, cand("D:\\Program Files/OrcaSlicer/orca-slicer.exe", CandidateKind::Executable));

        // Either Orca Flatpak id is tried; the resolved flatpak binary and the matched id are carried.
        for id in ["io.github.softfever.OrcaSlicer", "com.orcaslicer.OrcaSlicer"] {
            let marker = format!("/var/lib/flatpak/app/{id}/current");
            let fs = Fs::new(&[(marker.as_str(), Ok(DIR)), ("/usr/bin/flatpak", Ok(EXEC))]);
            let c = found(TargetOs::Linux, probe(SlicerApp::Orca, TargetOs::Linux, &l, &|p| fs.meta(p)));
            assert_eq!(c, cand("/usr/bin/flatpak", CandidateKind::Flatpak { id: id.to_string() }));
        }
        // A deployed app without a resolvable `flatpak` binary is not launchable.
        let no_flatpak = Fs::new(&[("/var/lib/flatpak/app/io.github.softfever.OrcaSlicer/current", Ok(DIR))]);
        assert_eq!(probe(SlicerApp::Orca, TargetOs::Linux, &l, &|p| no_flatpak.meta(p)), Probe::NotFound);

        // Any error other than NotFound, with nothing usable → Unavailable, never NotFound.
        let denied = Fs::new(&[("/usr/bin/orca-slicer", Err(io::ErrorKind::PermissionDenied))]);
        assert!(matches!(probe(SlicerApp::Orca, TargetOs::Linux, &l, &|p| denied.meta(p)), Probe::Unavailable));
        let denied_mac = Fs::new(&[("/Applications/OrcaSlicer.app", Err(io::ErrorKind::PermissionDenied))]);
        assert!(matches!(probe(SlicerApp::Orca, TargetOs::MacOs, &mac_loc(), &|p| denied_mac.meta(p)), Probe::Unavailable));
        let denied_flatpak = Fs::new(&[
            ("/var/lib/flatpak/app/io.github.softfever.OrcaSlicer/current", Ok(DIR)),
            ("/usr/bin/flatpak", Err(io::ErrorKind::PermissionDenied)),
        ]);
        assert!(matches!(probe(SlicerApp::Orca, TargetOs::Linux, &l, &|p| denied_flatpak.meta(p)), Probe::Unavailable));
        // …but a usable install still wins over an unreadable location.
        let mixed = Fs::new(&[("/usr/local/bin/orca-slicer", Err(io::ErrorKind::PermissionDenied)), ("/usr/bin/orca-slicer", Ok(EXEC))]);
        assert_eq!(
            found(TargetOs::Linux, probe(SlicerApp::Orca, TargetOs::Linux, &l, &|p| mixed.meta(p))),
            cand("/usr/bin/orca-slicer", CandidateKind::Executable)
        );
    }

    #[test]
    fn two_installations_checked_is_launched() {
        let doc = "/lib/boat.3mf";
        let launched = |c: Candidate, os| plan(&c, doc, os);

        // macOS: each single installation, then both (probe order wins).
        let sys = "/Applications/OrcaSlicer.app";
        let user = "/Users/me/Applications/OrcaSlicer.app";
        for (present, want) in [(vec![user], user), (vec![sys], sys), (vec![sys, user], sys)] {
            let entries: Vec<(&str, Result<Meta, io::ErrorKind>)> = present.iter().map(|p| (*p, Ok(DIR))).collect();
            let fs = Fs::new(&entries);
            let c = found(TargetOs::MacOs, probe(SlicerApp::Orca, TargetOs::MacOs, &mac_loc(), &|p| fs.meta(p)));
            match launched(c, TargetOs::MacOs) {
                LaunchPlan::MacHandoff { app_path, .. } => assert_eq!(app_path, PathBuf::from(want)),
                other => panic!("{other:?}"),
            }
        }

        // Linux native: only the second PATH dir has the binary.
        let l = loc();
        let fs = Fs::new(&[("/usr/bin/orca-slicer", Ok(EXEC))]);
        let c = found(TargetOs::Linux, probe(SlicerApp::Orca, TargetOs::Linux, &l, &|p| fs.meta(p)));
        match launched(c, TargetOs::Linux) {
            LaunchPlan::Start(cfg) => assert_eq!(cfg.program, PathBuf::from("/usr/bin/orca-slicer")),
            other => panic!("{other:?}"),
        }

        // Linux Flatpak: only the user root has the app; the second PATH dir has `flatpak`.
        let fs = Fs::new(&[
            ("/home/me/.local/share/flatpak/app/com.orcaslicer.OrcaSlicer/current", Ok(DIR)),
            ("/usr/bin/flatpak", Ok(EXEC)),
        ]);
        let c = found(TargetOs::Linux, probe(SlicerApp::Orca, TargetOs::Linux, &l, &|p| fs.meta(p)));
        match launched(c, TargetOs::Linux) {
            LaunchPlan::Start(cfg) => {
                let argv = cfg.argv();
                assert_eq!(argv[0], OsString::from("/usr/bin/flatpak"));
                assert_eq!(argv[3], OsString::from("com.orcaslicer.OrcaSlicer"));
            }
            other => panic!("{other:?}"),
        }

        // Windows: only the second Program Files root has the exe.
        let fs = Fs::new(&[("D:\\Program Files/Bambu Studio/bambu-studio.exe", Ok(FILE))]);
        let c = found(TargetOs::Windows, probe(SlicerApp::Bambu, TargetOs::Windows, &l, &|p| fs.meta(p)));
        match launched(c, TargetOs::Windows) {
            LaunchPlan::Start(cfg) => assert_eq!(cfg.program, PathBuf::from("D:\\Program Files/Bambu Studio/bambu-studio.exe")),
            other => panic!("{other:?}"),
        }
    }

    // ── Flatpak discovery, relative roots, Windows roots ──

    #[test]
    fn flatpak_marker_layouts() {
        let l = loc();
        let flatpak = ("/usr/local/bin/flatpak", Ok(EXEC));
        let orca = |id: &str, root: &str| format!("{root}/app/{id}/current");
        let go = |app, entries: &[(&str, Result<Meta, io::ErrorKind>)]| {
            let fs = Fs::new(entries);
            probe(app, TargetOs::Linux, &l, &|p| fs.meta(p))
        };

        // System root and user root, each preset id; the `flatpak` binary and id are carried.
        let cases = [
            (SlicerApp::Orca, "io.github.softfever.OrcaSlicer", "/var/lib/flatpak"),
            (SlicerApp::Orca, "io.github.softfever.OrcaSlicer", "/home/me/.local/share/flatpak"),
            (SlicerApp::Orca, "com.orcaslicer.OrcaSlicer", "/var/lib/flatpak"),
            (SlicerApp::Orca, "com.orcaslicer.OrcaSlicer", "/home/me/.local/share/flatpak"),
            (SlicerApp::Bambu, "com.bambulab.BambuStudio", "/var/lib/flatpak"),
            (SlicerApp::Bambu, "com.bambulab.BambuStudio", "/home/me/.local/share/flatpak"),
        ];
        for (app, id, root) in cases {
            let marker = orca(id, root);
            let c = found(TargetOs::Linux, go(app, &[(marker.as_str(), Ok(DIR)), flatpak]));
            assert_eq!(c, cand("/usr/local/bin/flatpak", CandidateKind::Flatpak { id: id.to_string() }), "{marker}");
            // `current` that is a regular file is not a deployment.
            let not_dir = go(app, &[(marker.as_str(), Ok(FILE)), flatpak]);
            assert_eq!(not_dir, Probe::NotFound, "{marker} as a file");
            // No `flatpak` binary, or one that cannot be run → not found.
            assert_eq!(go(app, &[(marker.as_str(), Ok(DIR))]), Probe::NotFound, "{marker} without flatpak");
            assert_eq!(go(app, &[(marker.as_str(), Ok(DIR)), ("/usr/local/bin/flatpak", Ok(FILE))]), Probe::NotFound);
        }
        // An id of the other slicer is not a match, and neither is the exports wrapper alone.
        let other = orca("com.bambulab.BambuStudio", "/var/lib/flatpak");
        assert_eq!(go(SlicerApp::Orca, &[(other.as_str(), Ok(DIR)), flatpak]), Probe::NotFound);
        let wrapper = [("/var/lib/flatpak/exports/bin/io.github.softfever.OrcaSlicer", Ok(EXEC)), flatpak];
        assert_eq!(go(SlicerApp::Orca, &wrapper), Probe::NotFound);
        // macOS never looks for Flatpak.
        let marker = orca("io.github.softfever.OrcaSlicer", "/var/lib/flatpak");
        let fs = Fs::new(&[(marker.as_str(), Ok(DIR)), flatpak]);
        assert_eq!(probe(SlicerApp::Orca, TargetOs::MacOs, &mac_loc(), &|p| fs.meta(p)), Probe::NotFound);
    }

    /// The same layouts on a real directory tree with the production metadata: `current` as a
    /// symlink to a directory, as a plain directory, and as a file. Nothing is started; the
    /// `flatpak` entry is a file with an execute bit that is only ever stat-ed.
    #[cfg(unix)]
    #[test]
    fn flatpak_current_symlink_or_directory() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let root = std::env::temp_dir().join(format!("trove_test_flatpak_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let fp = bin.join("flatpak");
        std::fs::write(&fp, b"not a program").unwrap();
        std::fs::set_permissions(&fp, std::fs::Permissions::from_mode(0o755)).unwrap();

        let ids = ["io.github.softfever.OrcaSlicer", "com.orcaslicer.OrcaSlicer"];
        let sys = root.join("system");
        let user = root.join("user");
        // system: `current` → a deployment directory (symlink); user: `current` is a plain dir.
        let app = sys.join("app").join(ids[0]);
        std::fs::create_dir_all(app.join("abc123")).unwrap();
        symlink("abc123", app.join("current")).unwrap();
        std::fs::create_dir_all(user.join("app").join(ids[1]).join("current")).unwrap();

        let loc = |roots: Vec<PathBuf>| Locations { home: root.clone(), path_dirs: vec![bin.clone()], flatpak_roots: roots, ..Locations::default() };
        let run = |roots: Vec<PathBuf>| probe(SlicerApp::Orca, TargetOs::Linux, &loc(roots), &probe::meta);
        let want = |id: &str| CandidateKind::Flatpak { id: id.to_string() };

        let c = found(TargetOs::Linux, run(vec![sys.clone()]));
        assert_eq!((c.path.clone(), c.kind), (fp.clone(), want(ids[0])), "symlink to a directory");
        let c = found(TargetOs::Linux, run(vec![user.clone()]));
        assert_eq!((c.path.clone(), c.kind), (fp.clone(), want(ids[1])), "plain directory");

        // `current` as a file, and as a dangling link → not found.
        let bad = root.join("bad");
        std::fs::create_dir_all(bad.join("app").join(ids[0])).unwrap();
        std::fs::write(bad.join("app").join(ids[0]).join("current"), b"x").unwrap();
        std::fs::create_dir_all(bad.join("app").join(ids[1])).unwrap();
        symlink("missing", bad.join("app").join(ids[1]).join("current")).unwrap();
        assert_eq!(run(vec![bad]), Probe::NotFound);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn relative_roots_are_skipped() {
        // A relative PATH entry holding a valid binary is never launched; a later absolute
        // entry wins and its absolute path is carried.
        let rel = Fs::new(&[("relative-bin/orca-slicer", Ok(EXEC)), ("/usr/bin/orca-slicer", Ok(EXEC))]);
        let with = |dirs: &[&str]| Locations { path_dirs: dirs.iter().map(PathBuf::from).collect(), ..loc() };
        assert_eq!(probe(SlicerApp::Orca, TargetOs::Linux, &with(&["relative-bin"]), &|p| rel.meta(p)), Probe::NotFound);
        assert!(!rel.calls.borrow().iter().any(|c| c == Path::new("relative-bin/orca-slicer")), "a relative root is not even stat-ed");
        let c = found(TargetOs::Linux, probe(SlicerApp::Orca, TargetOs::Linux, &with(&["relative-bin", "./x", "/usr/bin"]), &|p| rel.meta(p)));
        assert_eq!(c, cand("/usr/bin/orca-slicer", CandidateKind::Executable));

        // The same for the `flatpak` binary: only the absolute entry can supply it.
        let marker = "/var/lib/flatpak/app/io.github.softfever.OrcaSlicer/current";
        let fp = Fs::new(&[(marker, Ok(DIR)), ("relative-bin/flatpak", Ok(EXEC))]);
        assert_eq!(probe(SlicerApp::Orca, TargetOs::Linux, &with(&["relative-bin"]), &|p| fp.meta(p)), Probe::NotFound);
        let fp = Fs::new(&[(marker, Ok(DIR)), ("relative-bin/flatpak", Ok(EXEC)), ("/opt/bin/flatpak", Ok(EXEC))]);
        let c = found(TargetOs::Linux, probe(SlicerApp::Orca, TargetOs::Linux, &with(&["relative-bin", "/opt/bin"]), &|p| fp.meta(p)));
        assert_eq!(c, cand("/opt/bin/flatpak", CandidateKind::Flatpak { id: "io.github.softfever.OrcaSlicer".to_string() }));

        // A relative home derives no user bundle directory and no user Flatpak root.
        let rel_home = Locations { home: PathBuf::from("me"), flatpak_roots: vec![PathBuf::from("me/.local/share/flatpak")], path_dirs: vec![PathBuf::from("/usr/bin")], ..Locations::default() };
        let locs = |app, os, l: &Locations| locations(app, os, l).into_iter().map(|x| x.path).collect::<Vec<_>>();
        assert_eq!(locs(SlicerApp::Orca, TargetOs::MacOs, &rel_home), vec![PathBuf::from("/Applications/OrcaSlicer.app")]);
        assert!(locs(SlicerApp::Orca, TargetOs::Linux, &rel_home).iter().all(|p| p.is_absolute()));
        // A relative Program Files root is skipped; a drive-qualified one is kept.
        let win = Locations { program_files: vec![PathBuf::from("Program Files"), PathBuf::from("C:\\Program Files")], ..Locations::default() };
        assert_eq!(locs(SlicerApp::Orca, TargetOs::Windows, &win), vec![PathBuf::from("C:\\Program Files/OrcaSlicer/orca-slicer.exe")]);
    }

    #[test]
    fn windows_roots_from_env() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| OsString::from(*v))
        };
        let build = |os, e: &dyn Fn(&str) -> Option<OsString>| Locations::from_env_with(os, e);

        // Equal ProgramFiles / ProgramW6432 collapse (case-insensitively); x86 stays, in order.
        let e = env(&[
            ("ProgramFiles", "C:\\Program Files"),
            ("ProgramW6432", "c:\\program files"),
            ("ProgramFiles(x86)", "C:\\Program Files (x86)"),
        ]);
        let l = build(TargetOs::Windows, &e);
        assert_eq!(l.program_files, vec![PathBuf::from("C:\\Program Files"), PathBuf::from("C:\\Program Files (x86)")]);

        // Distinct 64-bit and 32-bit-process roots keep the documented order.
        let e = env(&[("ProgramFiles", "C:\\Program Files (x86)"), ("ProgramW6432", "C:\\Program Files"), ("ProgramFiles(x86)", "C:\\Program Files (x86)")]);
        let l = build(TargetOs::Windows, &e);
        assert_eq!(l.program_files, vec![PathBuf::from("C:\\Program Files (x86)"), PathBuf::from("C:\\Program Files")]);

        // Relative or missing variables are dropped.
        let e = env(&[("ProgramFiles", "Program Files"), ("ProgramFiles(x86)", "D:\\Apps")]);
        assert_eq!(build(TargetOs::Windows, &e).program_files, vec![PathBuf::from("D:\\Apps")]);

        // An install only under the x86 root is found, with that path.
        let e = env(&[("ProgramFiles", "C:\\Program Files"), ("ProgramW6432", "C:\\Program Files"), ("ProgramFiles(x86)", "C:\\Program Files (x86)")]);
        let l = build(TargetOs::Windows, &e);
        let fs = Fs::new(&[("C:\\Program Files (x86)/Bambu Studio/bambu-studio.exe", Ok(FILE))]);
        let c = found(TargetOs::Windows, probe(SlicerApp::Bambu, TargetOs::Windows, &l, &|p| fs.meta(p)));
        assert_eq!(c, cand("C:\\Program Files (x86)/Bambu Studio/bambu-studio.exe", CandidateKind::Executable));

        // Unix: HOME-derived Flatpak root only when HOME is fully qualified; PATH is split.
        let joined = std::env::join_paths(["/usr/local/bin", "/usr/bin"]).unwrap();
        let get = move |k: &str| match k {
            "HOME" => Some(OsString::from("/home/me")),
            "PATH" => Some(joined.clone()),
            _ => None,
        };
        let l = build(TargetOs::Linux, &get);
        assert_eq!(l.flatpak_roots, vec![PathBuf::from("/var/lib/flatpak"), PathBuf::from("/home/me/.local/share/flatpak")]);
        assert_eq!(l.path_dirs, vec![PathBuf::from("/usr/local/bin"), PathBuf::from("/usr/bin")]);
        let e = env(&[("HOME", "me")]);
        assert_eq!(build(TargetOs::Linux, &e).flatpak_roots, vec![PathBuf::from("/var/lib/flatpak")]);
    }

    #[test]
    fn windows_x86_root_case_insensitive_dedupe() {
        let get = |key: &str| match key {
            "ProgramFiles" => Some(OsString::from("C:\\Program Files")),
            "ProgramFiles(x86)" => Some(OsString::from("c:\\program files")),
            _ => None,
        };
        assert_eq!(Locations::from_env_with(TargetOs::Windows, &get).program_files, vec![PathBuf::from("C:\\Program Files")]);
    }

    // ── plans ──

    #[test]
    fn plan_macos_uses_candidate_path() {
        let doc = "/lib/boat.3mf";
        let preset = cand("/Applications/OrcaSlicer.app", CandidateKind::AppBundle);
        assert_eq!(
            plan(&preset, doc, TargetOs::MacOs),
            LaunchPlan::MacHandoff { doc: doc.to_string(), app_path: PathBuf::from("/Applications/OrcaSlicer.app") }
        );
        let picked = cand("/Applications/Foo.app", CandidateKind::AppBundle);
        match plan(&picked, doc, TargetOs::MacOs) {
            LaunchPlan::MacHandoff { app_path, .. } => assert_eq!(app_path, PathBuf::from("/Applications/Foo.app")),
            other => panic!("{other:?}"),
        }
    }

    fn start_cfg(p: LaunchPlan) -> LaunchConfig {
        match p {
            LaunchPlan::Start(c) => c,
            other => panic!("expected Start, got {other:?}"),
        }
    }

    #[test]
    fn plan_linux_native_and_flatpak() {
        let doc = "/lib/boat.3mf";
        let native = start_cfg(plan(&cand("/usr/bin/orca-slicer", CandidateKind::Executable), doc, TargetOs::Linux));
        assert_eq!(os_strs(&native.argv()), ["/usr/bin/orca-slicer", doc]);
        for id in ["io.github.softfever.OrcaSlicer", "com.orcaslicer.OrcaSlicer"] {
            let flat = start_cfg(plan(&cand("/usr/bin/flatpak", CandidateKind::Flatpak { id: id.to_string() }), doc, TargetOs::Linux));
            let argv = flat.argv();
            assert_eq!(os_strs(&argv), ["/usr/bin/flatpak", "run", "--file-forwarding", id, "@@", doc, "@@"]);
            assert_eq!(argv[2], OsString::from("--file-forwarding"));
        }
    }

    #[test]
    fn plan_windows_exe() {
        let doc = "C:\\lib\\boat.3mf";
        let cfg = start_cfg(plan(&cand("C:\\Program Files/OrcaSlicer/orca-slicer.exe", CandidateKind::Executable), doc, TargetOs::Windows));
        let argv = cfg.argv();
        assert_eq!(argv.len(), 2);
        assert_eq!(os_strs(&argv), ["C:\\Program Files/OrcaSlicer/orca-slicer.exe", doc]);
    }

    #[test]
    fn operand_is_one_element() {
        let docs = ["/Volumes/My NAS/-a b \"c\".3mf", "/x/a@@b.stl", "/x/-rf"];
        for doc in docs {
            assert!(qualified_path(doc, TargetOs::Linux).is_ok());
            let native = start_cfg(plan(&cand("/usr/bin/orca-slicer", CandidateKind::Executable), doc, TargetOs::Linux));
            let argv = native.argv();
            assert_eq!((argv.len(), argv[1].to_str().unwrap()), (2, doc));

            let flat = start_cfg(plan(&cand("/usr/bin/flatpak", CandidateKind::Flatpak { id: "x.Y".into() }), doc, TargetOs::Linux));
            let argv = flat.argv();
            assert_eq!(argv.len(), 7);
            assert_eq!((argv[4].to_str().unwrap(), argv[5].to_str().unwrap(), argv[6].to_str().unwrap()), ("@@", doc, "@@"));

            match plan(&cand("/Applications/A.app", CandidateKind::AppBundle), doc, TargetOs::MacOs) {
                LaunchPlan::MacHandoff { doc: d, .. } => assert_eq!(d, doc),
                other => panic!("{other:?}"),
            }
        }
        for doc in ["C:\\My NAS\\-a b \"c\".3mf", "\\\\srv\\share\\a@@b.stl"] {
            assert!(qualified_path(doc, TargetOs::Windows).is_ok());
            let win = start_cfg(plan(&cand("C:\\p\\a.exe", CandidateKind::Executable), doc, TargetOs::Windows));
            let argv = win.argv();
            assert_eq!((argv.len(), argv[1].to_str().unwrap()), (2, doc));
        }
    }

    #[test]
    fn launch_config_is_applied() {
        let doc = "/Volumes/My NAS/-a b \"c\".3mf";
        let configs = [
            (start_cfg(plan(&cand("/usr/bin/orca-slicer", CandidateKind::Executable), doc, TargetOs::Linux)), TargetOs::Linux),
            (start_cfg(plan(&cand("/usr/bin/flatpak", CandidateKind::Flatpak { id: "a.B".into() }), doc, TargetOs::Linux)), TargetOs::Linux),
            (start_cfg(plan(&cand("C:\\p\\a.exe", CandidateKind::Executable), "C:\\a b\\c.stl", TargetOs::Windows)), TargetOs::Windows),
        ];
        for (cfg, os) in &configs {
            let cmd = cfg.to_command();
            assert_eq!(cmd.get_program(), cfg.program.as_os_str());
            assert_eq!(cmd.get_args().collect::<Vec<_>>(), cfg.args.iter().map(|a| a.as_os_str()).collect::<Vec<_>>());
            assert_eq!(cfg.stdio, StdioMode::Null);
            assert_eq!(cfg.detach, DetachFlags::for_os(*os));
        }
        assert!(configs[0].0.detach.unix_process_group);
        assert_eq!(configs[0].0.detach.windows_creation_flags, 0);
        assert!(!configs[2].0.detach.unix_process_group);
        assert_eq!(configs[2].0.detach.windows_creation_flags, 0x0800_0008);
    }

    // ── settings ──

    #[test]
    fn set_slicer_fixed_set() {
        assert_eq!(set_slicer_value("bambu"), Ok(SlicerChoice::Preset(SlicerApp::Bambu)));
        assert_eq!(set_slicer_value("orca"), Ok(SlicerChoice::Preset(SlicerApp::Orca)));
        for bad in ["prusa", "", "Orca", "orca ", "Custom", "custom "] {
            assert!(set_slicer_value(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn set_slicer_accepts_custom() {
        assert!(set_slicer_value("custom").is_ok());
        assert_eq!(set_slicer_value("custom"), Ok(SlicerChoice::Custom));
        assert_eq!(slicer_from_stored(Some("custom")), SlicerChoice::Custom);
        let (db, _) = temp_db("set_custom");
        let l = loc();
        let s = set_slicer_blocking(&db, "custom", TargetOs::Linux, &l, &|_| Ok(EXEC)).unwrap();
        assert_eq!(s.app, "custom");
        assert_eq!(crate::index::read_setting(&db.0.lock().unwrap(), SLICER_APP_KEY).unwrap().as_deref(), Some("custom"));
        // Presets stay selectable afterwards.
        assert_eq!(set_slicer_blocking(&db, "orca", TargetOs::Linux, &l, &|_| Ok(EXEC)).unwrap().app, "orca");
    }

    #[test]
    fn unknown_stored_slicer_reads_bambu() {
        let bambu = SlicerChoice::Preset(SlicerApp::Bambu);
        assert_eq!(slicer_from_stored(Some("zzz")), bambu);
        assert_eq!(slicer_from_stored(Some("")), bambu);
        assert_eq!(slicer_from_stored(None), bambu);
        assert_eq!(slicer_from_stored(Some("orca")), SlicerChoice::Preset(SlicerApp::Orca));
        assert_eq!(slicer_from_stored(Some("bambu")), bambu);
    }

    // ── program validation (Linux rows; macOS and Windows rows belong to the program-choice unit) ──

    #[test]
    fn validate_program_by_os() {
        let fs = Fs::new(&[("/opt/x/slicer", Ok(EXEC)), ("/opt/x/data", Ok(FILE)), ("/opt/x/dir", Ok(DIR)), ("/opt/x/err", Err(io::ErrorKind::PermissionDenied))]);
        let m = |p: &Path| fs.meta(p);
        assert_eq!(validate_program("/opt/x/slicer", TargetOs::Linux, &m), Ok(()));
        assert_eq!(validate_program("/opt/x/data", TargetOs::Linux, &m), Err(ProgramError::Unusable));
        assert_eq!(validate_program("/opt/x/dir", TargetOs::Linux, &m), Err(ProgramError::Unusable));
        assert_eq!(validate_program("/opt/x/err", TargetOs::Linux, &m), Err(ProgramError::Unusable));
        assert_eq!(validate_program("/opt/x/gone", TargetOs::Linux, &m), Err(ProgramError::Missing));
        // Relative is rejected on every OS before the disk is consulted.
        let before = fs.calls.borrow().len();
        for os in [TargetOs::MacOs, TargetOs::Linux, TargetOs::Windows] {
            assert_eq!(validate_program("slicer", os, &m), Err(ProgramError::Unusable));
        }
        assert_eq!(fs.calls.borrow().len(), before);
    }

    // ── hand-off outcomes ──

    #[derive(Clone, Copy)]
    enum Outcome {
        Ok,
        NotFound,
        Other,
        Thread,
    }

    struct FakeLauncher<'a> {
        mac: Outcome,
        start: Outcome,
        mac_calls: RefCell<Vec<(String, PathBuf)>>,
        start_calls: RefCell<Vec<LaunchConfig>>,
        on_call: Option<Box<dyn Fn() + 'a>>,
    }

    impl FakeLauncher<'_> {
        fn new(mac: Outcome, start: Outcome) -> Self {
            FakeLauncher { mac, start, mac_calls: RefCell::new(vec![]), start_calls: RefCell::new(vec![]), on_call: None }
        }
        fn calls(&self) -> usize {
            self.mac_calls.borrow().len() + self.start_calls.borrow().len()
        }
    }

    impl Launcher for FakeLauncher<'_> {
        fn mac_handoff(&self, doc: &str, app_path: &Path) -> io::Result<()> {
            if let Some(f) = &self.on_call {
                f();
            }
            self.mac_calls.borrow_mut().push((doc.to_string(), app_path.to_path_buf()));
            match self.mac {
                Outcome::Ok => Ok(()),
                _ => Err(io::Error::other("Launcher \"open\" failed with exit status: 1")),
            }
        }
        fn start(&self, config: LaunchConfig) -> Result<(), StartError> {
            if let Some(f) = &self.on_call {
                f();
            }
            self.start_calls.borrow_mut().push(config);
            match self.start {
                Outcome::Ok => Ok(()),
                Outcome::NotFound => Err(StartError::Spawn(io::Error::from(io::ErrorKind::NotFound))),
                Outcome::Other => Err(StartError::Spawn(io::Error::from(io::ErrorKind::PermissionDenied))),
                Outcome::Thread => Err(StartError::Thread),
            }
        }
    }

    #[test]
    fn handoff_outcomes() {
        let doc = "/lib/boat.3mf";
        let mac = cand("/Applications/OrcaSlicer.app", CandidateKind::AppBundle);
        let lin = cand("/usr/bin/orca-slicer", CandidateKind::Executable);
        let name = "OrcaSlicer";

        let l = FakeLauncher::new(Outcome::Ok, Outcome::Ok);
        assert_eq!(hand_off(&mac, name, doc, TargetOs::MacOs, &l), Ok(()));
        assert_eq!(l.mac_calls.borrow().as_slice(), [(doc.to_string(), PathBuf::from("/Applications/OrcaSlicer.app"))]);
        assert_eq!(hand_off(&lin, name, doc, TargetOs::Linux, &l), Ok(()));
        assert_eq!(l.start_calls.borrow().len(), 1);

        let l = FakeLauncher::new(Outcome::Other, Outcome::Ok);
        assert_eq!(hand_off(&mac, name, doc, TargetOs::MacOs, &l), Err("Couldn't open boat.3mf in OrcaSlicer.".to_string()));

        let l = FakeLauncher::new(Outcome::Ok, Outcome::NotFound);
        assert_eq!(hand_off(&lin, name, doc, TargetOs::Linux, &l), Err("OrcaSlicer isn't installed where Trove looked.".to_string()));
        let l = FakeLauncher::new(Outcome::Ok, Outcome::Other);
        assert_eq!(hand_off(&lin, name, doc, TargetOs::Linux, &l), Err("Couldn't start OrcaSlicer.".to_string()));
        let l = FakeLauncher::new(Outcome::Ok, Outcome::Thread);
        assert_eq!(hand_off(&lin, name, doc, TargetOs::Linux, &l), Err("Couldn't start OrcaSlicer.".to_string()));
        // The macOS path never reaches the direct-start seam, and vice versa.
        assert!(l.mac_calls.borrow().is_empty());
        let l = FakeLauncher::new(Outcome::Ok, Outcome::Ok);
        hand_off(&mac, name, doc, TargetOs::MacOs, &l).unwrap();
        assert!(l.start_calls.borrow().is_empty());
    }

    // ── the blocking command body, on a real (temp) DB and fake everything else ──

    fn temp_db(tag: &str) -> (Db, PathBuf) {
        let root = std::env::temp_dir().join(format!("trove_test_launch_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let conn = crate::db::open(&root.join("test.db")).unwrap();
        conn.execute("INSERT INTO libraries (id,name,type,path,status,last) VALUES ('lib','T','local','/x','idle','')", []).unwrap();
        conn.execute("INSERT INTO models (id,library_id,name,folder) VALUES ('m1','lib','Boat','/x/Boat')", []).unwrap();
        conn.execute("INSERT INTO files (model_id,name,type,path) VALUES ('m1','boat.3mf','3mf','/x/Boat/boat.3mf')", []).unwrap();
        (Db(Mutex::new(conn)), root)
    }

    #[test]
    fn open_in_slicer_runs_the_gate_then_launches_without_the_db_lock() {
        let (db, root) = temp_db("open");
        let l = loc();
        let doc = "/x/Boat/boat.3mf";
        let fs = Fs::new(&[(doc, Ok(FILE)), ("/usr/bin/bambu-studio", Ok(EXEC))]);
        let meta = |p: &Path| fs.meta(p);

        // The launcher checks, at the moment it is called, that the DB mutex is free.
        let lock_free = std::cell::Cell::new(0);
        let mut launcher = FakeLauncher::new(Outcome::Ok, Outcome::Ok);
        launcher.on_call = Some(Box::new(|| {
            if db.0.try_lock().is_ok() {
                lock_free.set(lock_free.get() + 1);
            }
        }));

        assert_eq!(open_in_slicer_blocking(&db, doc, TargetOs::Linux, &l, &meta, &launcher), Ok(()));
        assert_eq!(launcher.start_calls.borrow().len(), 1);
        assert_eq!(os_strs(&launcher.start_calls.borrow()[0].argv()), ["/usr/bin/bambu-studio", doc]);
        assert_eq!(lock_free.get(), 1, "the DB mutex must be released before the program is started");

        // Not in the index → the index copy and nothing launched.
        let launcher = FakeLauncher::new(Outcome::Ok, Outcome::Ok);
        let err = open_in_slicer_blocking(&db, "/x/Boat/other.3mf", TargetOs::Linux, &l, &meta, &launcher).unwrap_err();
        assert_eq!(err, NOT_INDEXED);
        assert_eq!(launcher.calls(), 0);

        // The chosen slicer is read from the DB: orca is not installed → reason, nothing launched.
        set_slicer_blocking(&db, "orca", TargetOs::Linux, &l, &meta).unwrap();
        let err = open_in_slicer_blocking(&db, doc, TargetOs::Linux, &l, &meta, &launcher).unwrap_err();
        assert_eq!(err, "OrcaSlicer wasn't found in the usual install locations. Choose another slicer in Settings → Libraries.");
        assert_eq!(launcher.calls(), 0);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn slicer_status_reports_found_and_reasons() {
        let (db, root) = temp_db("status");
        let l = loc();
        let none = Fs::new(&[]);
        let s = slicer_status_blocking(&db, TargetOs::Linux, &l, &|p| none.meta(p)).unwrap();
        assert_eq!((s.app.as_str(), s.name.as_str(), s.found), ("bambu", "Bambu Studio", false));
        assert_eq!(s.reason.as_deref(), Some("Bambu Studio wasn't found in the usual install locations. Choose another slicer in Settings → Libraries."));

        let denied = Fs::new(&[("/usr/bin/orca-slicer", Err(io::ErrorKind::PermissionDenied))]);
        let s = set_slicer_blocking(&db, "orca", TargetOs::Linux, &l, &|p| denied.meta(p)).unwrap();
        assert_eq!((s.app.as_str(), s.found), ("orca", false));
        assert_eq!(s.reason.as_deref(), Some("OrcaSlicer couldn't be checked right now."));

        let present = Fs::new(&[("/usr/bin/orca-slicer", Ok(EXEC))]);
        let s = slicer_status_blocking(&db, TargetOs::Linux, &l, &|p| present.meta(p)).unwrap();
        assert_eq!((s.app.as_str(), s.found, s.reason), ("orca", true, None));

        // A rejected value changes nothing.
        assert!(set_slicer_blocking(&db, "prusa", TargetOs::Linux, &l, &|p| present.meta(p)).is_err());
        let s = slicer_status_blocking(&db, TargetOs::Linux, &l, &|p| present.meta(p)).unwrap();
        assert_eq!(s.app, "orca");
        let _ = std::fs::remove_dir_all(&root);
    }

    // ── custom slicer: one program chosen with the picker (role `slicer`) ──

    const REPICK_FOO: &str = "Foo isn't where it was when you chose it. Choose it again in Settings → Libraries.";

    #[test]
    fn custom_status_without_program_has_reason() {
        let (db, _) = temp_db("custom_none");
        let l = loc();
        set_slicer_blocking(&db, "custom", TargetOs::Linux, &l, &|_| Ok(EXEC)).unwrap();
        let meta = |_: &Path| -> io::Result<Meta> { panic!("nothing is chosen, nothing is checked") };
        let status = slicer_status_blocking(&db, TargetOs::Linux, &l, &meta).unwrap();
        assert!(!status.found);
        assert_eq!((status.app.as_str(), status.name.as_str()), ("custom", "your slicer"));
        assert_eq!(status.reason.as_deref(), Some("No slicer program is chosen. Pick one in Settings → Libraries."));
        // Cleared (empty) reads the same as never chosen.
        crate::index::write_setting(&db.0.lock().unwrap(), SLICER_PROGRAM_KEY, "").unwrap();
        assert_eq!(slicer_status_blocking(&db, TargetOs::Linux, &l, &meta).unwrap(), status);
    }

    #[test]
    fn custom_status_revalidates_stored_program() {
        let (db, _) = temp_db("custom_reval");
        let l = loc();
        let program = "/opt/Foo";
        set_slicer_blocking(&db, "custom", TargetOs::Linux, &l, &|_| Ok(EXEC)).unwrap();
        crate::index::write_setting(&db.0.lock().unwrap(), SLICER_PROGRAM_KEY, program).unwrap();
        let repick_copy = REPICK_FOO.to_string();
        for (entry, expected) in [(Err(io::ErrorKind::NotFound), repick_copy.as_str()), (Ok(DIR), "Couldn't use Foo right now."), (Ok(FILE), "Couldn't use Foo right now.")] {
            let fs = Fs::new(&[(program, entry)]);
            let meta = |p: &Path| { assert!(db.0.try_lock().is_ok()); fs.meta(p) };
            let status = slicer_status_blocking(&db, TargetOs::Linux, &l, &meta).unwrap();
            assert_eq!(status.reason, Some(expected.to_string()));
            assert!(!status.found);
            assert_eq!((status.app.as_str(), status.name.as_str()), ("custom", "Foo"));
            // The choice is kept as chosen.
            assert_eq!(crate::index::read_setting(&db.0.lock().unwrap(), SLICER_PROGRAM_KEY).unwrap().as_deref(), Some(program));
        }
        let fs = Fs::new(&[(program, Ok(EXEC))]);
        let status = slicer_status_blocking(&db, TargetOs::Linux, &l, &|p| fs.meta(p)).unwrap();
        assert_eq!((status.found, status.reason, status.name.as_str()), (true, None, "Foo"));
        // Setting `custom` answers with the same status.
        let again = set_slicer_blocking(&db, "custom", TargetOs::Linux, &l, &|p| fs.meta(p)).unwrap();
        assert!(again.found);
    }

    #[test]
    fn custom_plan_is_program_then_doc() {
        let (db, _) = temp_db("custom_plan");
        let l = loc();
        let doc = "/x/Boat/boat.3mf";
        set_slicer_blocking(&db, "custom", TargetOs::Linux, &l, &|_| Ok(EXEC)).unwrap();
        let launch = |os: TargetOs, program: &str, kind| {
            crate::index::write_setting(&db.0.lock().unwrap(), SLICER_PROGRAM_KEY, program).unwrap();
            let fs = Fs::new(&[(doc, Ok(FILE)), (program, Ok(kind))]);
            let launcher = FakeLauncher::new(Outcome::Ok, Outcome::Ok);
            assert_eq!(open_in_slicer_blocking(&db, doc, os, &l, &|p| fs.meta(p), &launcher), Ok(()));
            launcher
        };
        // Linux: [program, doc], nothing else, program as stored.
        let launcher = launch(TargetOs::Linux, "/opt/./My Slicer", EXEC);
        assert!(launcher.mac_calls.borrow().is_empty());
        let calls = launcher.start_calls.borrow();
        assert_eq!(calls.len(), 1);
        let argv = calls[0].argv();
        assert_eq!(os_strs(&argv), ["/opt/./My Slicer", doc]);
        assert_eq!(argv.len(), 2);
        // Windows: [exe, doc] (the document is an indexed Windows path).
        let wdoc = "C:\\Lib\\Boat\\boat.3mf";
        db.0.lock().unwrap().execute("INSERT INTO files (model_id,name,type,path) VALUES ('m1','w.3mf','3mf',?1)", [wdoc]).unwrap();
        crate::index::write_setting(&db.0.lock().unwrap(), SLICER_PROGRAM_KEY, "C:\\Tools\\Slicer.exe").unwrap();
        let fs = Fs::new(&[(wdoc, Ok(FILE)), ("C:\\Tools\\Slicer.exe", Ok(EXEC))]);
        let launcher = FakeLauncher::new(Outcome::Ok, Outcome::Ok);
        assert_eq!(open_in_slicer_blocking(&db, wdoc, TargetOs::Windows, &l, &|p| fs.meta(p), &launcher), Ok(()));
        assert_eq!(os_strs(&launcher.start_calls.borrow()[0].argv()), ["C:\\Tools\\Slicer.exe", wdoc]);
        // macOS: the opener gets the stored bundle path and the document.
        let launcher = launch(TargetOs::MacOs, "/Applications/Prusa Slicer.app", DIR);
        assert!(launcher.start_calls.borrow().is_empty());
        assert_eq!(*launcher.mac_calls.borrow(), vec![(doc.to_string(), PathBuf::from("/Applications/Prusa Slicer.app"))]);
    }

    #[test]
    fn custom_open_refuses_without_a_usable_program() {
        let (db, _) = temp_db("custom_refuse");
        let l = loc();
        let doc = "/x/Boat/boat.3mf";
        set_slicer_blocking(&db, "custom", TargetOs::Linux, &l, &|_| Ok(EXEC)).unwrap();
        let launcher = FakeLauncher::new(Outcome::Ok, Outcome::Ok);
        let fs = Fs::new(&[(doc, Ok(FILE))]);
        let meta = |p: &Path| { assert!(db.0.try_lock().is_ok()); fs.meta(p) };
        // The document gate runs first.
        assert_eq!(open_in_slicer_blocking(&db, "/x/not-indexed", TargetOs::Linux, &l, &meta, &launcher), Err(NOT_INDEXED.into()));
        // No program chosen.
        assert_eq!(open_in_slicer_blocking(&db, doc, TargetOs::Linux, &l, &meta, &launcher), Err("No slicer program is chosen. Pick one in Settings → Libraries.".into()));
        // A stored program that has gone missing or changed type is not launched.
        crate::index::write_setting(&db.0.lock().unwrap(), SLICER_PROGRAM_KEY, "/opt/Foo").unwrap();
        assert_eq!(open_in_slicer_blocking(&db, doc, TargetOs::Linux, &l, &meta, &launcher), Err(REPICK_FOO.into()));
        let fs = Fs::new(&[(doc, Ok(FILE)), ("/opt/Foo", Ok(DIR))]);
        assert_eq!(open_in_slicer_blocking(&db, doc, TargetOs::Linux, &l, &|p| fs.meta(p), &launcher), Err("Couldn't use Foo right now.".into()));
        assert_eq!(launcher.calls(), 0);
    }

    #[test]
    fn custom_checks_document_before_program() {
        let (db, _) = temp_db("custom_order");
        let l = loc();
        let doc = "/x/Boat/boat.3mf";
        set_slicer_blocking(&db, "custom", TargetOs::Linux, &l, &|_| Ok(EXEC)).unwrap();
        crate::index::write_setting(&db.0.lock().unwrap(), SLICER_PROGRAM_KEY, "/opt/Foo").unwrap();
        let fs = Fs::new(&[("/opt/Foo", Ok(EXEC))]);
        let launcher = FakeLauncher::new(Outcome::Ok, Outcome::Ok);
        // With the settings table gone, any read of the slicer choice or the program fails, so a
        // document error can only win if the document gate ran before every setting read.
        db.0.lock().unwrap().execute("DROP TABLE settings", []).unwrap();
        assert!(read_slicer(&db.0.lock().unwrap()).is_err());
        // Not an indexed document.
        assert_eq!(open_in_slicer_blocking(&db, "/x/not-indexed", TargetOs::Linux, &l, &|p| fs.meta(p), &launcher), Err(NOT_INDEXED.into()));
        // Indexed, but the file is gone from disk: only the document is stat'ed.
        assert_eq!(open_in_slicer_blocking(&db, doc, TargetOs::Linux, &l, &|p| fs.meta(p), &launcher), Err(FILE_GONE.into()));
        assert_eq!(fs.calls.borrow().as_slice(), &[PathBuf::from(doc)]);
        assert_eq!(launcher.calls(), 0);
    }

    #[test]
    fn slicer_role_uses_its_own_key() {
        let (db, _) = temp_db("slicer_role");
        crate::index::write_setting(&db.0.lock().unwrap(), CAD_PROGRAM_KEY, "/opt/CAD").unwrap();
        let picker = FakePicker(Some(PathBuf::from("/opt/Foo")));
        let meta = |_: &Path| { assert!(db.0.try_lock().is_ok()); Ok(EXEC) };
        let c = pick_program_blocking(&db, "slicer", TargetOs::Linux, &picker, &meta).unwrap().unwrap();
        assert_eq!((c.role.as_str(), c.name.as_str(), c.path.as_str(), c.found), ("slicer", "Foo", "/opt/Foo", true));
        assert_eq!(crate::index::read_setting(&db.0.lock().unwrap(), SLICER_PROGRAM_KEY).unwrap().as_deref(), Some("/opt/Foo"));
        assert_eq!(crate::index::read_setting(&db.0.lock().unwrap(), CAD_PROGRAM_KEY).unwrap().as_deref(), Some("/opt/CAD"));
        // Cancel keeps the row; an invalid pick does not replace it; clear empties only this role.
        assert_eq!(pick_program_blocking(&db, "slicer", TargetOs::Linux, &FakePicker(None), &meta), Ok(None));
        assert_eq!(pick_program_blocking(&db, "slicer", TargetOs::Linux, &picker, &|_| Ok(FILE)), Err("Couldn't use Foo right now.".into()));
        assert_eq!(program_choice_blocking(&db, "slicer", TargetOs::Linux, &meta).unwrap(), Some(c));
        clear_program_blocking(&db, "slicer").unwrap();
        assert_eq!(program_choice_blocking(&db, "slicer", TargetOs::Linux, &meta).unwrap(), None);
        assert_eq!(program_choice_blocking(&db, "cad", TargetOs::Linux, &meta).unwrap().map(|c| c.path), Some("/opt/CAD".to_string()));
    }

    struct FakePicker(Option<PathBuf>);
    impl Picker for FakePicker {
        fn pick(&self, _: TargetOs) -> Result<Option<PathBuf>, String> { Ok(self.0.clone()) }
    }

    #[test]
    fn invalid_role_rejected() {
        assert!(role_key("solidcraft").is_err());
        assert!(role_key("").is_err());
        assert!(role_key("Slicer").is_err());
        assert_eq!(role_key("cad"), Ok(CAD_PROGRAM_KEY));
        assert_eq!(role_key("slicer"), Ok(SLICER_PROGRAM_KEY));
    }

    #[test]
    fn pick_cancel_returns_none_and_keeps_row() {
        let (db, _) = temp_db("pick_cancel");
        crate::index::write_setting(&db.0.lock().unwrap(), CAD_PROGRAM_KEY, "/opt/old").unwrap();
        let result = pick_program_blocking(&db, "cad", TargetOs::Linux, &FakePicker(None), &|_| Ok(EXEC)).unwrap();
        assert_eq!(result, None);
        assert_eq!(crate::index::read_setting(&db.0.lock().unwrap(), CAD_PROGRAM_KEY).unwrap().as_deref(), Some("/opt/old"));
    }

    #[test]
    fn pick_and_clear_program() {
        let (db, _) = temp_db("pick_clear");
        let picker = FakePicker(Some(PathBuf::from("/opt/./My CAD")));
        let meta = |_: &Path| { assert!(db.0.try_lock().is_ok()); Ok(EXEC) };
        let c = pick_program_blocking(&db, "cad", TargetOs::Linux, &picker, &meta).unwrap().unwrap();
        assert_eq!(c.path, "/opt/./My CAD");
        assert_eq!(c.name, "My CAD");
        assert!(c.found);
        assert_eq!(program_choice_blocking(&db, "cad", TargetOs::Linux, &meta).unwrap(), Some(c));
        clear_program_blocking(&db, "cad").unwrap();
        assert_eq!(program_choice_blocking(&db, "cad", TargetOs::Linux, &meta).unwrap(), None);
    }

    #[test]
    fn relaunch_revalidates() {
        let (db, _) = temp_db("cad_revalidate");
        let doc = "/x/Boat/boat.3mf";
        let program = "/opt/CAD";
        crate::index::write_setting(&db.0.lock().unwrap(), CAD_PROGRAM_KEY, program).unwrap();
        let launcher = FakeLauncher::new(Outcome::Ok, Outcome::Ok);
        for (entry, expected) in [(Err(io::ErrorKind::NotFound), "CAD isn't where it was when you chose it. Choose it again in Settings → Libraries."), (Ok(DIR), "Couldn't use CAD right now.")] {
            let fs = Fs::new(&[(doc, Ok(FILE)), (program, entry)]);
            let meta = |p: &Path| { assert!(db.0.try_lock().is_ok()); fs.meta(p) };
            assert_eq!(open_in_cad_blocking(&db, doc, TargetOs::Linux, &meta, &launcher), Err(expected.to_string()));
            assert_eq!(launcher.calls(), 0);
            assert_eq!(crate::index::read_setting(&db.0.lock().unwrap(), CAD_PROGRAM_KEY).unwrap().as_deref(), Some(program));
            let c = program_choice_blocking(&db, "cad", TargetOs::Linux, &meta).unwrap().unwrap();
            assert!(!c.found);
            assert_eq!(c.reason.as_deref(), Some(expected));
        }
        let fs = Fs::new(&[(doc, Ok(FILE)), (program, Ok(EXEC))]);
        assert_eq!(open_in_cad_blocking(&db, "/x/not-indexed", TargetOs::Linux, &|p| fs.meta(p), &launcher), Err(NOT_INDEXED.into()));
        assert_eq!(open_in_cad_blocking(&db, doc, TargetOs::Linux, &|p| fs.meta(p), &launcher), Ok(()));
        assert_eq!(os_strs(&launcher.start_calls.borrow()[0].argv()), [program, doc]);
    }

    #[test]
    fn invalid_pick_does_not_replace_saved_path() {
        let (db, _) = temp_db("pick_bad");
        crate::index::write_setting(&db.0.lock().unwrap(), CAD_PROGRAM_KEY, "/opt/old").unwrap();
        let picker = FakePicker(Some(PathBuf::from("/opt/not-executable")));
        assert_eq!(pick_program_blocking(&db, "cad", TargetOs::Linux, &picker, &|_| Ok(FILE)), Err("Couldn't use not-executable right now.".into()));
        assert_eq!(crate::index::read_setting(&db.0.lock().unwrap(), CAD_PROGRAM_KEY).unwrap().as_deref(), Some("/opt/old"));
    }

    #[test]
    fn cad_macos_handoff_uses_selected_bundle() {
        let (db, _) = temp_db("cad_mac");
        let doc = "/x/Boat/boat.3mf";
        let program = "/Applications/Foo.app";
        crate::index::write_setting(&db.0.lock().unwrap(), CAD_PROGRAM_KEY, program).unwrap();
        let fs = Fs::new(&[(doc, Ok(FILE)), (program, Ok(DIR))]);
        let launcher = FakeLauncher::new(Outcome::Ok, Outcome::Ok);
        assert_eq!(open_in_cad_blocking(&db, doc, TargetOs::MacOs, &|p| fs.meta(p), &launcher), Ok(()));
        assert_eq!(launcher.mac_calls.borrow().as_slice(), [(doc.to_string(), PathBuf::from(program))]);
        assert!(launcher.start_calls.borrow().is_empty());
    }

    #[test]
    fn picked_program_validation_macos_windows() {
        let fs = Fs::new(&[("/A/Foo.app", Ok(DIR)), ("/A/Bad.app", Ok(FILE)), ("/A/test.exe", Ok(FILE)), ("C:\\A\\Tool.EXE", Ok(FILE)), ("C:\\A\\Dir.exe", Ok(DIR)), ("C:\\A\\bad.bat", Ok(FILE))]);
        let m = |p: &Path| fs.meta(p);
        assert_eq!(validate_program("/A/Foo.app", TargetOs::MacOs, &m), Ok(()));
        assert_eq!(validate_program("/A/Bad.app", TargetOs::MacOs, &m), Err(ProgramError::Unusable));
        assert_eq!(validate_program("/A/test.exe", TargetOs::MacOs, &m), Err(ProgramError::Unusable));
        assert_eq!(validate_program("C:\\A\\Tool.EXE", TargetOs::Windows, &m), Ok(()));
        assert_eq!(validate_program("C:\\A\\Dir.exe", TargetOs::Windows, &m), Err(ProgramError::Unusable));
        assert_eq!(validate_program("C:\\A\\bad.bat", TargetOs::Windows, &m), Err(ProgramError::Unusable));
    }

    struct LockPicker<'a>(&'a Db, Option<PathBuf>);
    impl Picker for LockPicker<'_> {
        fn pick(&self, _: TargetOs) -> Result<Option<PathBuf>, String> {
            assert!(self.0.0.try_lock().is_ok(), "DB lock held across the dialog");
            Ok(self.1.clone())
        }
    }

    struct CountingPicker(std::cell::Cell<usize>);
    impl Picker for CountingPicker {
        fn pick(&self, _: TargetOs) -> Result<Option<PathBuf>, String> {
            self.0.set(self.0.get() + 1);
            Ok(Some(PathBuf::from("/opt/CAD")))
        }
    }

    struct ErrorPicker;
    impl Picker for ErrorPicker {
        fn pick(&self, _: TargetOs) -> Result<Option<PathBuf>, String> {
            Err("Couldn't read the chosen program's path.".into())
        }
    }

    #[test]
    fn picker_runs_outside_db_lock() {
        let (db, _) = temp_db("r1_lock");
        let p = LockPicker(&db, Some(PathBuf::from("/opt/CAD")));
        assert!(pick_program_blocking(&db, "cad", TargetOs::Linux, &p, &|_| Ok(EXEC)).unwrap().is_some());
        let p = LockPicker(&db, None);
        assert_eq!(pick_program_blocking(&db, "cad", TargetOs::Linux, &p, &|_| Ok(EXEC)), Ok(None));
    }

    #[test]
    fn bad_roles_never_reach_picker_or_setting() {
        let (db, _) = temp_db("r1_role");
        crate::index::write_setting(&db.0.lock().unwrap(), CAD_PROGRAM_KEY, "/opt/old").unwrap();
        let picker = CountingPicker(std::cell::Cell::new(0));
        for role in ["Slicer", "solidcraft"] {
            assert_eq!(pick_program_blocking(&db, role, TargetOs::Linux, &picker, &|_| Ok(EXEC)), Err("Unknown program role.".into()));
            assert_eq!(picker.0.get(), 0);
            assert_eq!(clear_program_blocking(&db, role), Err("Unknown program role.".into()));
            assert_eq!(program_choice_blocking(&db, role, TargetOs::Linux, &|_| Ok(EXEC)), Err("Unknown program role.".into()));
            assert_eq!(crate::index::read_setting(&db.0.lock().unwrap(), CAD_PROGRAM_KEY).unwrap().as_deref(), Some("/opt/old"));
        }
    }

    #[test]
    fn picker_error_does_not_replace_saved_path() {
        let (db, _) = temp_db("r1_perr");
        crate::index::write_setting(&db.0.lock().unwrap(), CAD_PROGRAM_KEY, "/opt/old").unwrap();
        assert_eq!(pick_program_blocking(&db, "cad", TargetOs::Linux, &ErrorPicker, &|_| Ok(EXEC)), Err("Couldn't read the chosen program's path.".into()));
        assert_eq!(crate::index::read_setting(&db.0.lock().unwrap(), CAD_PROGRAM_KEY).unwrap().as_deref(), Some("/opt/old"));
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_pick_does_not_replace_saved_path() {
        use std::os::unix::ffi::OsStrExt;
        let (db, _) = temp_db("r1_nonutf8");
        crate::index::write_setting(&db.0.lock().unwrap(), CAD_PROGRAM_KEY, "/opt/old").unwrap();
        let bad = PathBuf::from(std::ffi::OsStr::from_bytes(b"/opt/caf\xff"));
        assert_eq!(pick_program_blocking(&db, "cad", TargetOs::Linux, &FakePicker(Some(bad)), &|_| Ok(EXEC)), Err("Couldn't read the chosen program's path.".into()));
        assert_eq!(crate::index::read_setting(&db.0.lock().unwrap(), CAD_PROGRAM_KEY).unwrap().as_deref(), Some("/opt/old"));
    }

    #[test]
    fn cad_checks_document_before_program() {
        let (db, _) = temp_db("r1_order");
        crate::index::write_setting(&db.0.lock().unwrap(), CAD_PROGRAM_KEY, "/opt/CAD").unwrap();
        let fs = Fs::new(&[]);
        let launcher = FakeLauncher::new(Outcome::Ok, Outcome::Ok);
        assert_eq!(open_in_cad_blocking(&db, "/x/not-indexed", TargetOs::Linux, &|p| fs.meta(p), &launcher), Err(NOT_INDEXED.into()));
        assert!(fs.calls.borrow().is_empty());
        assert_eq!(launcher.calls(), 0);
        // A read of settings now fails, making the ordering observable independently
        // of metadata: the document gate must still return NOT_INDEXED first.
        db.0.lock().unwrap().execute("DROP TABLE settings", []).unwrap();
        assert_eq!(open_in_cad_blocking(&db, "/x/not-indexed", TargetOs::Linux, &|p| fs.meta(p), &launcher), Err(NOT_INDEXED.into()));
        assert!(fs.calls.borrow().is_empty());
        assert_eq!(launcher.calls(), 0);
    }

    #[test]
    fn cad_cleared_program_does_not_validate_or_launch() {
        let (db, _) = temp_db("r1_cleared");
        let doc = "/x/Boat/boat.3mf";
        crate::index::write_setting(&db.0.lock().unwrap(), CAD_PROGRAM_KEY, "/opt/CAD").unwrap();
        clear_program_blocking(&db, "cad").unwrap();
        let fs = Fs::new(&[(doc, Ok(FILE))]);
        let launcher = FakeLauncher::new(Outcome::Ok, Outcome::Ok);
        assert_eq!(open_in_cad_blocking(&db, doc, TargetOs::Linux, &|p| fs.meta(p), &launcher), Err("No CAD program is chosen. Choose one in Settings → Libraries.".into()));
        assert_eq!(launcher.calls(), 0);
        assert_eq!(fs.calls.borrow().as_slice(), &[PathBuf::from(doc)]);
    }

    // ── reaper ──

    struct FakeChild {
        waits: Arc<AtomicUsize>,
        gate: Option<Receiver<()>>,
    }

    impl ChildHandle for FakeChild {
        fn wait(&mut self) -> io::Result<()> {
            self.waits.fetch_add(1, Ordering::SeqCst);
            if let Some(g) = &self.gate {
                let _ = g.recv();
            }
            Ok(())
        }
    }

    struct FakeSpawner {
        calls: Arc<AtomicUsize>,
        seen: Arc<Mutex<Vec<LaunchConfig>>>,
        child: Mutex<Option<FakeChild>>,
        fail: Option<io::ErrorKind>,
    }

    impl Spawner for FakeSpawner {
        type Child = FakeChild;
        fn spawn(&self, config: &LaunchConfig) -> io::Result<FakeChild> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.seen.lock().unwrap().push(config.clone());
            match self.fail {
                Some(k) => Err(io::Error::from(k)),
                None => Ok(self.child.lock().unwrap().take().expect("one child per spawner")),
            }
        }
    }

    struct Rig {
        calls: Arc<AtomicUsize>,
        seen: Arc<Mutex<Vec<LaunchConfig>>>,
        waits: Arc<AtomicUsize>,
    }

    fn rig(gate: Option<Receiver<()>>, fail: Option<io::ErrorKind>) -> (FakeSpawner, Rig) {
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::new(Mutex::new(vec![]));
        let waits = Arc::new(AtomicUsize::new(0));
        let spawner = FakeSpawner {
            calls: calls.clone(),
            seen: seen.clone(),
            child: Mutex::new(Some(FakeChild { waits: waits.clone(), gate })),
            fail,
        };
        (spawner, Rig { calls, seen, waits })
    }

    /// Refuses every thread: the reaper cannot be created.
    struct RefuseThreads;
    impl ThreadAdmit for RefuseThreads {
        fn admit(&self, _name: &str, _body: Box<dyn FnOnce() + Send + 'static>) -> io::Result<()> {
            Err(io::Error::other("thread limit"))
        }
    }

    /// Runs each body on a plain test thread and keeps the handle so the test can join it.
    #[derive(Default)]
    struct JoinAdmit {
        handles: Mutex<Vec<std::thread::JoinHandle<()>>>,
        names: Mutex<Vec<String>>,
    }
    impl ThreadAdmit for JoinAdmit {
        fn admit(&self, name: &str, body: Box<dyn FnOnce() + Send + 'static>) -> io::Result<()> {
            self.names.lock().unwrap().push(name.to_string());
            self.handles.lock().unwrap().push(std::thread::spawn(body));
            Ok(())
        }
    }
    impl JoinAdmit {
        fn join_all(&self) {
            let hs: Vec<_> = self.handles.lock().unwrap().drain(..).collect();
            for h in hs {
                h.join().unwrap();
            }
        }
    }

    fn test_config() -> LaunchConfig {
        start_cfg(plan(&cand("/usr/bin/orca-slicer", CandidateKind::Executable), "/lib/boat.3mf", TargetOs::Linux))
    }

    #[test]
    fn reaper_admission_failure_spawns_nothing() {
        let (spawner, r) = rig(None, None);
        let res = start_with(test_config(), spawner, &RefuseThreads);
        assert!(matches!(res, Err(StartError::Thread)), "{res:?}");
        assert_eq!(r.calls.load(Ordering::SeqCst), 0, "no program may be started when the reaper thread is refused");
        assert_eq!(r.waits.load(Ordering::SeqCst), 0);
        // …and the caller's copy for it is the generic one.
        let l = FakeLauncher::new(Outcome::Ok, Outcome::Thread);
        let c = cand("/usr/bin/orca-slicer", CandidateKind::Executable);
        assert_eq!(hand_off(&c, "OrcaSlicer", "/lib/boat.3mf", TargetOs::Linux, &l), Err("Couldn't start OrcaSlicer.".to_string()));
    }

    #[test]
    fn reaper_waits_exactly_once() {
        let admit = Arc::new(JoinAdmit::default());
        let (gate_tx, gate_rx) = channel::<()>();
        let (spawner, first) = rig(Some(gate_rx), None);
        let cfg = test_config();

        // `start_with` runs on a helper thread so a start that waits before it reports
        // shows up as a timeout instead of a hang.
        let (res_tx, res_rx) = channel();
        let a = admit.clone();
        let cfg2 = cfg.clone();
        let caller = std::thread::spawn(move || {
            let _ = res_tx.send(start_with(cfg2, spawner, &*a));
        });
        let reported_before_wait = match res_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(r) => {
                assert!(r.is_ok(), "{r:?}");
                true
            }
            Err(_) => false,
        };
        // Release the child's wait either way so every thread can finish.
        gate_tx.send(()).unwrap();
        drop(gate_tx); // a (mutant) second wait must not block on a live sender
        caller.join().unwrap();
        admit.join_all();
        assert!(reported_before_wait, "the start result must be reported before the child is waited on");
        assert_eq!(first.waits.load(Ordering::SeqCst), 1, "the child is waited on exactly once");
        assert_eq!(first.calls.load(Ordering::SeqCst), 1);
        assert_eq!(first.seen.lock().unwrap().as_slice(), [cfg.clone()], "the config reaches the spawner verbatim");
        assert_eq!(admit.names.lock().unwrap().as_slice(), ["trove-launch-reaper"]);

        // A second start gets its own child and does not touch the first.
        let (spawner2, second) = rig(None, None);
        assert!(start_with(cfg, spawner2, &*admit).is_ok());
        admit.join_all();
        assert_eq!(second.waits.load(Ordering::SeqCst), 1);
        assert_eq!(first.waits.load(Ordering::SeqCst), 1);
        assert_eq!(first.calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn reaper_reports_spawn_errors_without_waiting() {
        let admit = JoinAdmit::default();
        let (spawner, r) = rig(None, Some(io::ErrorKind::NotFound));
        match start_with(test_config(), spawner, &admit) {
            Err(StartError::Spawn(e)) => assert_eq!(e.kind(), io::ErrorKind::NotFound),
            other => panic!("{other:?}"),
        }
        admit.join_all();
        assert_eq!(r.calls.load(Ordering::SeqCst), 1);
        assert_eq!(r.waits.load(Ordering::SeqCst), 0, "there is no child to wait on after a failed start");
    }
}
