//! Bounded reader for the build plates of a slicer project (`.3mf`): plate
//! numbers, names and preview PNGs, read from a file in the user's library.
//!
//! Why this is bounded. Reading a project is a synchronous unzip. Run on the
//! UI thread, a large project froze the window (the 2026-12-09 freeze), so
//! every read here has a size limit. Separately, a `.3mf` in a library is
//! untrusted input: nobody checked that its central directory, entries or
//! images are sane, so the reader must not trust what the archive claims.
//!
//! How the limits hold:
//! - `zip_preflight` is a fast reject. It reads the end of the file and
//!   refuses archives whose end-of-central-directory (EOCD) and zip64
//!   records claim more entries or directory bytes than the limits allow.
//!   It is not a complete check: zip 9 searches a slightly larger tail
//!   and can find an EOCD the preflight never looked at. It may also scan
//!   forward through file bytes to find a claimed central directory.
//! - The byte-limited reader is the bound. Both archive-opening attempts
//!   read through `CappedReader` under one construction cap; the entry count
//!   is checked afterward.
//! - Entry reads (config, previews) go through `read_bounded`: one per-entry
//!   limit and one budget shared by the whole request.
//! - Preview images are decoded under dimension and allocation limits.
//!
//! The read cap bounds bytes read during construction, not all memory
//! reserved from a candidate's claims. A hard file-length or allocation bound
//! is a separate decision.
//!
//! The module is pure: no Tauri, database, cache or file writes. It is not
//! called from the app until the plates command is added.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::path::Path;
use std::rc::Rc;

// Far above any real slicer project; limits what the zip crate allocates for entries.
const PLATE_MAX_ENTRIES: u64 = 4096;
// 4,096 entries at about 2 KB of name and extra data each; real directories are a few KB.
const PLATE_MAX_CD_BYTES: u64 = 8 * 1024 * 1024;
// `model_settings.config` is a few hundred plates of XML at most; 8 MiB leaves headroom.
const PLATE_MAX_CONFIG: u64 = 8 * 1024 * 1024;
// Plate previews are a few hundred KB; 4 MiB per preview is generous.
const PLATE_MAX_PNG: u64 = 4 * 1024 * 1024;
// Memory and time one request may spend decompressing: the config plus 64 previews.
const PLATE_MAX_TOTAL: u64 = 48 * 1024 * 1024;
// The most plates one project page lists; the lowest plate numbers win.
const PLATE_MAX_PLATES: usize = 64;
// Far larger than any slicer preview (cached thumbnails are 512 px).
const PLATE_MAX_PREVIEW_DIM: u32 = 4096;
// One 4096 x 4096 RGBA image (64 MiB), so the dimension limit and this one agree.
const PLATE_MAX_DECODE_ALLOC: u64 = 64 * 1024 * 1024;
// Cached thumbnails fit in 512 px: sharp in the detail panel, small on disk.
const PLATE_THUMB_PX: u32 = 512;

// Last EOCD candidate position: a 22-byte EOCD plus a 65,535-byte comment.
const EOCD_SCAN_BYTES: u64 = 65_557;
// The scanned tail also holds the 20-byte zip64 locator before the EOCD.
const TAIL_BYTES: u64 = EOCD_SCAN_BYTES + 20;
// Zip64 end record: a 12-byte header plus 44 fixed bytes.
const ZIP64_RECORD_MIN: u64 = 56;
// Longest accepted span from a zip64 record to its locator: the fixed record
// plus the largest extensible data sector a tail can hold.
const ZIP64_SPAN_MAX: u64 = ZIP64_RECORD_MIN + 65_535;
// Zip 9 scans the tail and parses each candidate EOCD comment once; its constructor
// reads central headers but no local headers. On maximal-comment test archives
// with a full directory, construction reads 132,121 bytes beyond `cd_bytes`
// for zip32 and 197,732 for zip64, of 327,777 allowed. Zip can also scan
// forward for a directory. The slack was sized for zip 2 and is kept.
const ARCHIVE_READ_SLACK: u64 = 256 * 1024;

/// Every limit the reader applies; `PLATE_LIMITS` holds the production values
/// and tests build smaller ones.
#[derive(Clone, Copy, Debug)]
pub(crate) struct PlateLimits {
    /// Most entries an archive may declare.
    pub entries: u64,
    /// Most bytes the central directory may declare.
    pub cd_bytes: u64,
    /// Most decompressed bytes of the plates config.
    pub config: u64,
    /// Most decompressed bytes of one preview.
    pub png: u64,
    /// Most decompressed bytes for the whole request.
    pub total: u64,
    /// Most plate rows returned.
    pub plates: usize,
    /// Widest or tallest preview that is decoded.
    pub preview_dim: u32,
    /// Most memory the image decoder may allocate.
    pub decode_alloc: u64,
    /// Longest side of a cached thumbnail.
    pub thumb_px: u32,
}

/// The limits the app runs with.
pub(crate) const PLATE_LIMITS: PlateLimits = PlateLimits {
    entries: PLATE_MAX_ENTRIES,
    cd_bytes: PLATE_MAX_CD_BYTES,
    config: PLATE_MAX_CONFIG,
    png: PLATE_MAX_PNG,
    total: PLATE_MAX_TOTAL,
    plates: PLATE_MAX_PLATES,
    preview_dim: PLATE_MAX_PREVIEW_DIM,
    decode_alloc: PLATE_MAX_DECODE_ALLOC,
    thumb_px: PLATE_THUMB_PX,
};

#[cfg(test)]
const SMALL: PlateLimits = PlateLimits {
    entries: 8,
    cd_bytes: 4096,
    config: 8192,
    png: 16384,
    total: 40960,
    plates: 4,
    ..PLATE_LIMITS
};

#[derive(Debug)]
pub(crate) struct RawPlate {
    pub index: u32,
    pub name: String,
    /// The preview image, or `None` when the plate has none or it could not be read.
    pub png: Option<Vec<u8>>,
}

/// What `read_3mf_plates_with` found in a project file.
#[derive(Debug)]
pub(crate) struct RawProject {
    /// The file has a plates config or at least one plate preview.
    pub project: bool,
    /// Rows in ascending plate order, at most `limits.plates`.
    pub plates: Vec<RawPlate>,
    /// Decompressed bytes charged to the request budget.
    pub consumed: u64,
    /// More plate rows exist than `limits.plates`.
    pub truncated: bool,
    /// The budget ran out before every preview was read.
    pub previews_skipped: bool,
}

/// Why a project could not be read.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PlateError {
    /// The file does not exist.
    Missing,
    /// Unreadable, not a zip, over a limit, or a failed config read.
    Other,
}

/// Entry count and central-directory size the end of a zip file claims.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ZipStats {
    pub entries: u64,
    pub cd_size: u64,
}

/// Why `zip_preflight` refused a file.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PreflightError {
    TooManyEntries,
    CentralDirectoryTooLarge,
    Malformed,
}

fn le16(b: &[u8], p: usize) -> u16 {
    u16::from_le_bytes([b[p], b[p + 1]])
}

fn le32(b: &[u8], p: usize) -> u32 {
    u32::from_le_bytes(b[p..p + 4].try_into().unwrap())
}

fn le64(b: &[u8], p: usize) -> u64 {
    u64::from_le_bytes(b[p..p + 8].try_into().unwrap())
}

/// Bytes `[from, to)` of the file.
fn read_span(r: &mut (impl Read + Seek), from: u64, to: u64) -> io::Result<Vec<u8>> {
    r.seek(SeekFrom::Start(from))?;
    let mut bytes = vec![0; (to - from) as usize];
    r.read_exact(&mut bytes)?;
    Ok(bytes)
}

/// The end of the file, kept in memory; `base` is the file offset of `bytes[0]`.
struct Window {
    base: u64,
    bytes: Vec<u8>,
}

impl Window {
    fn slice(&self, from: u64, to: u64) -> &[u8] {
        &self.bytes[(from - self.base) as usize..(to - self.base) as usize]
    }
}

/// Max entries and central-directory size of a zip64 end record found at the
/// start of `record` (which runs to the end of the span before the locator).
fn zip64_record(record: &[u8]) -> Result<(u64, u64), PreflightError> {
    if (record.len() as u64) < ZIP64_RECORD_MIN {
        return Err(PreflightError::Malformed);
    }
    let size = le64(record, 4);
    let fits = size.checked_add(12).is_some_and(|end| end <= record.len() as u64);
    if size < 44 || !fits {
        return Err(PreflightError::Malformed);
    }
    Ok((le64(record, 24).max(le64(record, 32)), le64(record, 40)))
}

/// Fast reject for oversized or malformed archives, before the zip crate sees
/// the file. Looks at every EOCD candidate in the last 65,557 bytes and, for
/// each, the zip64 locator before it and every zip64 end record between the
/// record's offset and the locator; the largest entry count and directory
/// size claimed wins. A 0xFFFF / 0xFFFFFFFF field is a "see zip64" marker, not
/// a count, when a zip64 record backs it. A zip64 record that does not end
/// before its locator, or that lies further back than 56 + 65,535 bytes,
/// is `Malformed`.
///
/// This is not the bound: the crate may still pick an EOCD this never read
/// (see the module docs), which `CappedReader` catches.
fn zip_preflight(
    r: &mut (impl Read + Seek),
    limits: &PlateLimits,
) -> Result<ZipStats, PreflightError> {
    let malformed = |_| PreflightError::Malformed;
    let len = r.seek(SeekFrom::End(0)).map_err(malformed)?;
    let base = len.saturating_sub(TAIL_BYTES);
    let mut win = Window {
        base,
        bytes: read_span(r, base, len).map_err(malformed)?,
    };
    let mut entries = 0u64;
    let mut cd_size = 0u64;
    let mut found = false;
    for pos in len.saturating_sub(EOCD_SCAN_BYTES)..len.saturating_sub(3) {
        if win.slice(pos, pos + 4) != b"PK\x05\x06" {
            continue;
        }
        found = true;
        if pos + 22 > len {
            return Err(PreflightError::Malformed);
        }
        let eocd = win.slice(pos, pos + 22);
        let disk = le16(eocd, 8);
        let total = le16(eocd, 10);
        let size = le32(eocd, 12);
        let mut has64 = false;
        if pos >= 20 && win.slice(pos - 20, pos - 16) == b"PK\x06\x07" {
            let locator_pos = pos - 20;
            let record_pos = le64(win.slice(locator_pos, pos), 8);
            let span_len = locator_pos
                .checked_sub(record_pos)
                .filter(|n| (ZIP64_RECORD_MIN..=ZIP64_SPAN_MAX).contains(n))
                .ok_or(PreflightError::Malformed)?;
            if record_pos < win.base {
                let base = len.saturating_sub(TAIL_BYTES + ZIP64_SPAN_MAX);
                let mut bytes = read_span(r, base, win.base).map_err(malformed)?;
                bytes.extend_from_slice(&win.bytes);
                win = Window { base, bytes };
            }
            let span = win.slice(record_pos, locator_pos);
            if &span[..4] != b"PK\x06\x06" {
                return Err(PreflightError::Malformed);
            }
            for at in 0..span_len as usize - 3 {
                if &span[at..at + 4] == b"PK\x06\x06" {
                    let (n, size) = zip64_record(&span[at..])?;
                    entries = entries.max(n);
                    cd_size = cd_size.max(size);
                }
            }
            has64 = true;
        }
        if !has64 || disk != u16::MAX {
            entries = entries.max(disk as u64);
        }
        if !has64 || total != u16::MAX {
            entries = entries.max(total as u64);
        }
        if !has64 || size != u32::MAX {
            cd_size = cd_size.max(size as u64);
        }
    }
    if !found {
        return Err(PreflightError::Malformed);
    }
    if entries > limits.entries {
        return Err(PreflightError::TooManyEntries);
    }
    if cd_size > limits.cd_bytes {
        return Err(PreflightError::CentralDirectoryTooLarge);
    }
    Ok(ZipStats { entries, cd_size })
}

/// Shared byte cap for reads of the archive file: `limit` stays at `u64::MAX`
/// until `arm` sets it, and `lift` removes it again.
#[derive(Debug)]
struct ReadCap {
    limit: Cell<u64>,
    used: Cell<u64>,
}

impl ReadCap {
    fn new() -> Rc<Self> {
        Rc::new(ReadCap {
            limit: Cell::new(u64::MAX),
            used: Cell::new(0),
        })
    }

    /// Starts counting from zero against `limit`.
    fn arm(&self, limit: u64) {
        self.used.set(0);
        self.limit.set(limit);
    }

    /// Removes the limit; the count keeps running.
    fn lift(&self) {
        self.limit.set(u64::MAX);
    }
}

/// `Read + Seek` wrapper that counts the bytes read and fails every read once
/// the shared cap is used up. It wraps the `BufReader`, so it counts what the
/// zip crate reads, not buffer refills (each seek makes a refill: counting
/// those would charge a legitimate 3,000-entry archive about 48 MB).
struct CappedReader<R> {
    inner: R,
    cap: Rc<ReadCap>,
}

impl<R: Read> Read for CappedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let left = self.cap.limit.get().saturating_sub(self.cap.used.get());
        if left == 0 && !buf.is_empty() {
            return Err(io::Error::other("archive read cap exceeded"));
        }
        let want = buf.len().min(usize::try_from(left).unwrap_or(usize::MAX));
        let n = self.inner.read(&mut buf[..want])?;
        self.cap.used.set(self.cap.used.get() + n as u64);
        Ok(n)
    }
}

impl<R: Seek> Seek for CappedReader<R> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.inner.seek(pos)
    }
}

// Both attempts share one underlying reader, including any armed read cap.
pub(crate) struct SharedZipReader<R>(Rc<RefCell<R>>);

impl<R> Clone for SharedZipReader<R> {
    fn clone(&self) -> Self { Self(Rc::clone(&self.0)) }
}

impl<R: Read> Read for SharedZipReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> { self.0.borrow_mut().read(buf) }
}

impl<R: Seek> Seek for SharedZipReader<R> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> { self.0.borrow_mut().seek(pos) }
}

// Try Known(0) first: zip 9 can guess the wrong directory start and reject valid
// archives with ZIP64 records and real values in the classic end record.
// Fall back to detection for archives with bytes in front.
pub(crate) fn open_zip<R: Read + Seek>(reader: R) -> zip::result::ZipResult<zip::ZipArchive<SharedZipReader<R>>> {
    let reader = SharedZipReader(Rc::new(RefCell::new(reader)));
    let config = zip::read::Config { archive_offset: zip::read::ArchiveOffset::Known(0), ..Default::default() };
    zip::ZipArchive::with_config(config, reader.clone()).or_else(|_| zip::ZipArchive::new(reader))
}

type PlateArchive = zip::ZipArchive<SharedZipReader<CappedReader<BufReader<File>>>>;

/// Bytes both archive-opening attempts may read in total: the directory, the
/// tail it searches for the EOCD, a zip64 record and the measured slack.
fn construction_cap(limits: &PlateLimits) -> u64 {
    limits
        .cd_bytes
        .saturating_add(TAIL_BYTES)
        .saturating_add(ZIP64_RECORD_MIN)
        .saturating_add(ARCHIVE_READ_SLACK)
}

/// Decompressed bytes still allowed for the request, and bytes charged so far.
#[derive(Debug)]
struct Budget {
    remaining: u64,
    consumed: u64,
}

/// Result of one bounded entry read.
#[derive(Debug, PartialEq, Eq)]
enum ReadOutcome {
    /// The whole entry, within its own limit and the budget.
    Kept(Vec<u8>),
    /// The entry is longer than its own limit; its bytes were charged and dropped.
    OverCap,
    /// The entry used up the budget; the caller stops reading.
    Exhausted,
}

/// Reads at most `per_cap + 1` bytes of `entry` (and never more than the
/// budget has left) and charges every byte read to the budget, kept or not.
/// More than `per_cap` bytes is `OverCap`; reading exactly what the budget had
/// left is `Exhausted`.
fn read_bounded(
    entry: impl Read,
    per_cap: u64,
    budget: &mut Budget,
) -> io::Result<ReadOutcome> {
    let mut buf = Vec::new();
    let result = entry
        .take(per_cap.saturating_add(1).min(budget.remaining))
        .read_to_end(&mut buf);
    let read = buf.len() as u64;
    let remaining = budget.remaining;
    budget.consumed += read;
    budget.remaining = remaining.saturating_sub(read);
    result?;
    if read > per_cap {
        Ok(ReadOutcome::OverCap)
    } else if read == remaining {
        Ok(ReadOutcome::Exhausted)
    } else {
        Ok(ReadOutcome::Kept(buf))
    }
}

#[cfg(test)]
thread_local! {
    static ARCHIVES_CONSTRUCTED: Cell<usize> = const { Cell::new(0) };
}

/// Opens the project file as a zip archive and returns it with the bytes
/// both archive-opening attempts read. Preflight runs first; both attempts share
/// `construction_cap`, and an archive with more than `limits.entries`
/// entries is refused even if the crate built it. The cap is lifted once the
/// archive exists: entry reads have their own bounds.
fn open_archive(
    path: &Path,
    limits: &PlateLimits,
) -> Result<(PlateArchive, u64), PlateError> {
    let file = File::open(path).map_err(|e| {
        if e.kind() == io::ErrorKind::NotFound {
            PlateError::Missing
        } else {
            PlateError::Other
        }
    })?;
    let cap = ReadCap::new();
    let mut reader = CappedReader {
        inner: BufReader::new(file),
        cap: Rc::clone(&cap),
    };
    zip_preflight(&mut reader, limits).map_err(|e| {
        eprintln!("[plates] {}: rejected before opening ({e:?})", path.display());
        PlateError::Other
    })?;
    cap.arm(construction_cap(limits));
    let zip = open_zip(reader).map_err(|e| {
        eprintln!("[plates] {}: cannot open archive ({e})", path.display());
        PlateError::Other
    })?;
    let construction_bytes = cap.used.get();
    cap.lift();
    #[cfg(test)]
    ARCHIVES_CONSTRUCTED.with(|n| n.set(n.get() + 1));
    if zip.len() as u64 > limits.entries {
        eprintln!(
            "[plates] {}: {} entries, over the limit of {}",
            path.display(),
            zip.len(),
            limits.entries
        );
        return Err(PlateError::Other);
    }
    Ok((zip, construction_bytes))
}

/// Reads a slicer project's plates: number, name and preview PNG bytes for up
/// to `limits.plates` plates in ascending order. Names come from
/// `Metadata/model_settings.config`; every `plate_N.png` also makes a row, and
/// `plate_N_small.png` replaces the preview of a plate that already has a row.
///
/// Every decompressed byte is charged to one budget of `limits.total`. A
/// config that cannot be read is an error; a preview that cannot be read only
/// leaves that plate without an image. A file that is not a zip, or is over a
/// limit, is `Err(PlateError::Other)`.
pub(crate) fn read_3mf_plates_with(
    path: &Path,
    limits: &PlateLimits,
) -> Result<RawProject, PlateError> {
    let (mut zip, _) = open_archive(path, limits)?;
    // `open_archive` already refused more than `limits.entries`; the take is a second guard.
    let names: Vec<String> = zip
        .file_names()
        .take(limits.entries.min(usize::MAX as u64) as usize)
        .filter_map(|name| name.ok().map(|name| name.into_owned()))
        .collect();
    let cfg = names
        .iter()
        .find(|n| n.to_lowercase().ends_with("metadata/model_settings.config"));
    let mut budget = Budget {
        remaining: limits.total,
        consumed: 0,
    };
    let mut rows = BTreeMap::<u32, String>::new();
    if let Some(name) = cfg {
        let entry = zip.by_name(name).map_err(|_| PlateError::Other)?;
        let outcome = read_bounded(entry, limits.config, &mut budget)
            .map_err(|_| PlateError::Other)?;
        if let ReadOutcome::Kept(bytes) = outcome {
            if let Ok(xml) = std::str::from_utf8(&bytes) {
                rows.extend(parse_plates_config(xml));
            }
        }
    }
    let mut pngs = BTreeMap::<u32, String>::new();
    for name in &names {
        if let Some(i) = plate_png_index(name) {
            pngs.insert(i, name.clone());
            rows.entry(i).or_default();
        }
    }
    let project = cfg.is_some() || !pngs.is_empty();
    let truncated = rows.len() > limits.plates;
    for name in &names {
        let lower = name.to_lowercase();
        let small = lower
            .strip_suffix("_small.png")
            .and_then(|p| plate_png_index(&format!("{p}.png")));
        if let Some(i) = small {
            if rows.contains_key(&i) {
                pngs.insert(i, name.clone());
            }
        }
    }
    let mut previews_skipped = false;
    let mut plates = Vec::new();
    for (index, name) in rows.into_iter().take(limits.plates) {
        let png = match pngs.get(&index) {
            None => None,
            Some(_) if budget.remaining == 0 => {
                previews_skipped = true;
                None
            }
            Some(entry_name) => {
                // A preview that fails to read (bad CRC, unsupported method)
                // only loses its own image; the bytes it read stay charged.
                let outcome = zip
                    .by_name(entry_name)
                    .ok()
                    .and_then(|entry| read_bounded(entry, limits.png, &mut budget).ok());
                match outcome {
                    Some(ReadOutcome::Kept(bytes)) if !bytes.is_empty() => Some(bytes),
                    Some(ReadOutcome::Exhausted) => {
                        previews_skipped = true;
                        None
                    }
                    _ => None,
                }
            }
        };
        plates.push(RawPlate { index, name, png });
    }
    Ok(RawProject {
        project,
        plates,
        consumed: budget.consumed,
        truncated,
        previews_skipped,
    })
}

/// `read_3mf_plates_with` under the production limits.
pub(crate) fn read_3mf_plates(path: &Path) -> Result<RawProject, PlateError> {
    read_3mf_plates_with(path, &PLATE_LIMITS)
}

/// Decodes a preview PNG under the dimension and allocation limits; `None` for
/// anything that is not a decodable image within them.
pub(crate) fn decode_preview(
    bytes: &[u8],
    limits: &PlateLimits,
) -> Option<image::DynamicImage> {
    let mut reader = image::ImageReader::new(io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let mut bounds = image::Limits::default();
    bounds.max_image_width = Some(limits.preview_dim);
    bounds.max_image_height = Some(limits.preview_dim);
    bounds.max_alloc = Some(limits.decode_alloc);
    reader.limits(bounds);
    reader.decode().ok()
}

/// Value of `<metadata key="KEY" value="…"/>` inside an XML fragment — enough
/// for the flat key/value config a slicer project carries, without an XML parser.
fn xml_meta(fragment: &str, key: &str) -> Option<String> {
    let at = fragment.find(&format!("key=\"{key}\""))?;
    let rest = &fragment[at..];
    let v = rest.find("value=\"")? + "value=\"".len();
    let end = rest[v..].find('"')?;
    Some(
        rest[v..v + end]
            .replace("&quot;", "\"")
            .replace("&apos;", "'")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&amp;", "&"),
    )
}

/// (plate number, name) for every `<plate>` in a project's
/// `Metadata/model_settings.config` (Bambu Studio / OrcaSlicer), in file order.
fn parse_plates_config(xml: &str) -> Vec<(u32, String)> {
    xml.split("<plate>")
        .skip(1)
        .filter_map(|seg| {
            let seg = seg.split("</plate>").next().unwrap_or(seg);
            // Only the plate's own metadata — stop before its object instances.
            let head = seg.split("<model_instance>").next().unwrap_or(seg);
            let id = xml_meta(head, "plater_id")?.trim().parse().ok()?;
            Some((id, xml_meta(head, "plater_name").unwrap_or_default().trim().to_string()))
        })
        .collect()
}

/// Plate number from a preview entry name: `Metadata/plate_3.png` → 3. The
/// `_small`, `no_light`, `top_` and `pick_` variants are not plate previews.
fn plate_png_index(entry: &str) -> Option<u32> {
    let lower = entry.to_lowercase();
    let file = lower.rsplit('/').next()?;
    file.strip_prefix("plate_")?.strip_suffix(".png")?.parse().ok()
}

#[cfg(test)]
pub(crate) fn plain_zip64_picture() -> Vec<u8> {
    let mut bytes = std::io::Cursor::new(Vec::new());
    let image = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(1, 1, image::Rgb([20, 40, 60])));
    image.write_to(&mut bytes, image::ImageFormat::Png).unwrap();
    bytes.into_inner()
}

#[cfg(test)]
pub(crate) fn plain_zip64_project() -> Vec<u8> {
    use std::io::{Cursor, Write};
    let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    writer.start_file("Metadata/model_settings.config", options).unwrap();
    writer.write_all(b"<plate><metadata key=\"plater_id\" value=\"1\"/><metadata key=\"plater_name\" value=\"boat\"/></plate>").unwrap();
    writer.start_file("Metadata/plate_1.png", options).unwrap();
    writer.write_all(&plain_zip64_picture()).unwrap();
    let bytes = writer.finish().unwrap().into_inner();
    let end = bytes.len() - 22;
    let size = u32::from_le_bytes(bytes[end + 12..end + 16].try_into().unwrap()) as u64;
    let offset = u32::from_le_bytes(bytes[end + 16..end + 20].try_into().unwrap()) as u64;
    let mut out = bytes[..end].to_vec();
    out.extend(0x06064b50u32.to_le_bytes());
    out.extend(44u64.to_le_bytes());
    out.extend([45u8, 0, 45, 0]);
    out.extend([0u8; 8]);
    out.extend(2u64.to_le_bytes());
    out.extend(2u64.to_le_bytes());
    out.extend(size.to_le_bytes());
    out.extend(offset.to_le_bytes());
    out.extend(0x07064b50u32.to_le_bytes());
    out.extend(0u32.to_le_bytes());
    out.extend((end as u64).to_le_bytes());
    out.extend(1u32.to_le_bytes());
    out.extend(&bytes[end..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Write};

    fn zip_entries(n: usize) -> Vec<u8> {
        let mut z = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for i in 0..n {
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored);
            z.start_file(format!("file{i}"), options).unwrap();
        }
        z.finish().unwrap().into_inner()
    }

    /// An end-of-central-directory record with every count field set explicitly.
    fn eocd_full(disk: u16, total: u16, size: u32, offset: u32, comment: &[u8]) -> Vec<u8> {
        let mut b = vec![0u8; 22];
        b[..4].copy_from_slice(b"PK\x05\x06");
        b[8..10].copy_from_slice(&disk.to_le_bytes());
        b[10..12].copy_from_slice(&total.to_le_bytes());
        b[12..16].copy_from_slice(&size.to_le_bytes());
        b[16..20].copy_from_slice(&offset.to_le_bytes());
        b[20..22].copy_from_slice(&(comment.len() as u16).to_le_bytes());
        b.extend_from_slice(comment);
        b
    }

    fn eocd(count: u16, size: u32, comment: &[u8]) -> Vec<u8> {
        eocd_full(count, count, size, 0, comment)
    }

    /// A zip64 end record claiming `count` entries and a `size`-byte directory.
    fn rec64(count: u64, size: u64, record_size: u64) -> Vec<u8> {
        let mut b = vec![0u8; 56];
        b[..4].copy_from_slice(b"PK\x06\x06");
        b[4..12].copy_from_slice(&record_size.to_le_bytes());
        b[24..32].copy_from_slice(&count.to_le_bytes());
        b[32..40].copy_from_slice(&count.to_le_bytes());
        b[40..48].copy_from_slice(&size.to_le_bytes());
        b
    }

    /// A zip64 end locator pointing at the record at `record_pos`.
    fn locator(record_pos: u64) -> Vec<u8> {
        let mut b = vec![0u8; 20];
        b[..4].copy_from_slice(b"PK\x06\x07");
        b[8..16].copy_from_slice(&record_pos.to_le_bytes());
        b[16..20].copy_from_slice(&1u32.to_le_bytes());
        b
    }

    fn zip64(count16: u16, size32: u32, count64: u64, size64: u64) -> Vec<u8> {
        let mut b = rec64(count64, size64, 44);
        b.extend(locator(0));
        b.extend(eocd(count16, size32, &[]));
        b
    }

    fn preflight(b: Vec<u8>, l: &PlateLimits) -> Result<ZipStats, PreflightError> {
        zip_preflight(&mut Cursor::new(b), l)
    }

    fn constructed() -> usize {
        ARCHIVES_CONSTRUCTED.with(|n| n.get())
    }

    fn reset_constructed() {
        ARCHIVES_CONSTRUCTED.with(|n| n.set(0));
    }

    #[test]
    fn zip_preflight_rejects_oversized_and_garbage() {
        // (a) SMALL.
        assert_eq!(preflight(zip_entries(9), &SMALL), Err(PreflightError::TooManyEntries));
        assert_eq!(preflight(zip_entries(7), &SMALL).unwrap().entries, 7);
        // (b1,b2) FULL.
        assert_eq!(
            preflight(zip64(u16::MAX, u32::MAX, 5000, 1000), &PLATE_LIMITS),
            Err(PreflightError::TooManyEntries)
        );
        assert_eq!(
            preflight(zip64(u16::MAX, u32::MAX, 10, 1000), &PLATE_LIMITS),
            Ok(ZipStats { entries: 10, cd_size: 1000 })
        );
        assert_eq!(
            preflight(zip64(10, 1000, 5000, 1000), &PLATE_LIMITS),
            Err(PreflightError::TooManyEntries)
        );
        // (b3,b3',b4) FULL: every candidate, including inside comments.
        assert!(preflight(eocd(10, 1000, &eocd(60000, 1000, &[])), &PLATE_LIMITS).is_err());
        let mut before = eocd(60000, 1000, &[]);
        before.extend(eocd(10, 1000, &[]));
        assert!(preflight(before, &PLATE_LIMITS).is_err());
        assert_eq!(preflight(eocd(10, 1000, &[7; 30]), &PLATE_LIMITS).unwrap().entries, 10);
        // (c,d) SMALL.
        assert_eq!(
            preflight(eocd(1, 4097, &[]), &SMALL),
            Err(PreflightError::CentralDirectoryTooLarge)
        );
        assert_eq!(preflight(vec![7; 100], &SMALL), Err(PreflightError::Malformed));
        let mut cut = eocd(1, 1, &[]);
        cut.truncate(12);
        assert_eq!(preflight(cut, &SMALL), Err(PreflightError::Malformed));
        let mut bad64 = zip64(10, 1000, 10, 1000);
        bad64[4..12].copy_from_slice(&u64::MAX.to_le_bytes());
        assert_eq!(preflight(bad64, &PLATE_LIMITS), Err(PreflightError::Malformed));
        // (e) SMALL: reject before constructing the archive on this test thread.
        let f = fixture(&zip_entries(9));
        reset_constructed();
        assert!(matches!(read_3mf_plates_with(&f.0, &SMALL), Err(PlateError::Other)));
        assert_eq!(constructed(), 0);
    }

    #[test]
    fn zip64_record_must_end_before_locator() {
        // The record's declared extent fits inside the file (the comment is
        // long enough) but runs past its own locator.
        let mut b = rec64(10, 1000, 1000);
        b.extend(locator(0));
        b.extend(eocd(u16::MAX, u32::MAX, &[0; 2000]));
        assert_eq!(preflight(b, &PLATE_LIMITS), Err(PreflightError::Malformed));
    }

    #[test]
    fn zip64_forward_record_is_parsed_too() {
        // A benign 3-entry record at the locator's offset, then a real 9-entry
        // record before the locator: the zip crate can pick either.
        let mut b = rec64(3, 100, 44);
        b.extend([0u8; 8]);
        b.extend(rec64(9, 100, 44));
        b.extend(locator(0));
        b.extend(eocd(u16::MAX, u32::MAX, &[]));
        assert_eq!(preflight(b.clone(), &SMALL), Err(PreflightError::TooManyEntries));
        assert_eq!(preflight(b, &PLATE_LIMITS), Ok(ZipStats { entries: 9, cd_size: 100 }));
        // Control without the second record.
        let mut c = rec64(3, 100, 44);
        c.extend(locator(0));
        c.extend(eocd(u16::MAX, u32::MAX, &[]));
        assert_eq!(preflight(c, &SMALL), Ok(ZipStats { entries: 3, cd_size: 100 }));
    }

    #[test]
    fn zip64_span_is_bounded() {
        // Record 70,000 bytes before its locator: longer than the extensible
        // data a tail can carry.
        let mut b = rec64(3, 100, 44);
        b.extend(vec![0u8; 70_000]);
        b.extend(locator(0));
        b.extend(eocd(u16::MAX, u32::MAX, &[]));
        assert_eq!(preflight(b, &PLATE_LIMITS), Err(PreflightError::Malformed));
        // At the limit, the record before the tail window is still found.
        let mut b = vec![0u8; 100];
        let record_pos = b.len() as u64;
        b.extend(rec64(3, 100, 44));
        b.extend(vec![0u8; ZIP64_SPAN_MAX as usize - 56]);
        b.extend(locator(record_pos));
        b.extend(eocd(u16::MAX, u32::MAX, &[]));
        assert_eq!(preflight(b, &PLATE_LIMITS), Ok(ZipStats { entries: 3, cd_size: 100 }));
    }

    struct Fixture(std::path::PathBuf);

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn fixture(bytes: &[u8]) -> Fixture {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "trove-plates-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::File::create(&path).unwrap().write_all(bytes).unwrap();
        Fixture(path)
    }

    fn project_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut z = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (name, data) in entries {
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored);
            z.start_file(*name, options).unwrap();
            z.write_all(data).unwrap();
        }
        z.finish().unwrap().into_inner()
    }

    /// Nine real entries, then zeros, then a final EOCD the zip crate rejects
    /// (central directory offset past the file) but the preflight reads as
    /// harmless. Its real EOCD is `gap + 44` bytes before the file end.
    fn far_eocd_zip(gap: usize) -> Vec<u8> {
        let mut v = zip_entries(9);
        v.extend(vec![0u8; gap]);
        v.extend(eocd_full(1, 1, 1, 0xFFFF_0000, &[]));
        v
    }

    /// A zip with 4,096 entries whose central directory is exactly
    /// `PLATE_MAX_CD_BYTES` (46 header + 2,002 name bytes per entry) and the
    /// longest comment a zip can carry.
    fn worst_case_zip() -> Vec<u8> {
        let names: Vec<String> = (0..PLATE_MAX_ENTRIES)
            .map(|i| format!("{i:05}{}", "n".repeat(1997)))
            .collect();
        let entries: Vec<_> = names.iter().map(|n| (n.as_str(), &b"x"[..])).collect();
        let mut v = project_zip(&entries);
        let at = v.len() - 2;
        v[at..].copy_from_slice(&u16::MAX.to_le_bytes());
        v.extend(vec![b'c'; u16::MAX as usize]);
        v
    }

    /// `worst_case_zip` rewritten with a zip64 end record carrying the largest
    /// extensible data the preflight accepts, then a locator and a saturated EOCD.
    fn worst_case_zip64() -> Vec<u8> {
        let z = worst_case_zip();
        let eocd_at = z.len() - u16::MAX as usize - 22;
        let cd_size = le32(&z, eocd_at + 12) as u64;
        let cd_off = le32(&z, eocd_at + 16) as u64;
        let extensible = vec![0u8; 65_535];
        let mut v = z[..eocd_at].to_vec();
        let record_pos = v.len() as u64;
        let mut record = rec64(PLATE_MAX_ENTRIES, cd_size, 44 + extensible.len() as u64);
        record[48..56].copy_from_slice(&cd_off.to_le_bytes());
        v.extend(record);
        v.extend(extensible);
        v.extend(locator(record_pos));
        v.extend(eocd_full(u16::MAX, u16::MAX, u32::MAX, u32::MAX, &[b'c'; u16::MAX as usize]));
        v
    }

    #[test]
    fn worst_case_normal_archive_builds_under_the_read_cap() {
        let cap = construction_cap(&PLATE_LIMITS);
        for bytes in [worst_case_zip(), worst_case_zip64()] {
            assert_eq!(
                preflight(bytes.clone(), &PLATE_LIMITS),
                Ok(ZipStats { entries: 4096, cd_size: PLATE_MAX_CD_BYTES })
            );
            let f = fixture(&bytes);
            let (zip, used) = open_archive(&f.0, &PLATE_LIMITS).unwrap();
            assert_eq!(zip.len(), 4096);
            assert!(used < cap, "used {used} of cap {cap}");
        }
    }

    #[test]
    fn span_must_start_with_a_zip64_record() {
        // A locator that points at 8 bytes of filler before a real record: the
        // zip crate would find the record, but the locator is not honest.
        let mut b = vec![0u8; 8];
        b.extend(rec64(9, 100, 44));
        b.extend(locator(0));
        b.extend(eocd(u16::MAX, u32::MAX, &[]));
        assert_eq!(preflight(b, &SMALL), Err(PreflightError::Malformed));
        // A locator that points at nothing but filler.
        let mut b = vec![0u8; 64];
        b.extend(locator(0));
        b.extend(eocd(u16::MAX, u32::MAX, &[]));
        assert_eq!(preflight(b, &SMALL), Err(PreflightError::Malformed));
    }

    #[test]
    fn forward_directory_scan_is_stopped_by_the_read_cap() {
        // A bogus zero directory offset and size makes zip 9 scan forward.
        let gap = construction_cap(&SMALL) as usize + 1000;
        let mut bytes = vec![0u8; gap];
        bytes.extend(zip_entries(1));
        let e = bytes.len() - 22;
        bytes[e + 12..e + 20].fill(0);
        assert_eq!(preflight(bytes.clone(), &SMALL).unwrap().entries, 1);
        let f = fixture(&bytes);
        reset_constructed();
        assert!(matches!(read_3mf_plates_with(&f.0, &SMALL), Err(PlateError::Other)));
        assert_eq!(constructed(), 0);
        let file = File::open(&f.0).unwrap();
        assert_eq!(zip::ZipArchive::new(BufReader::new(file)).unwrap().len(), 1);

        // A real EOCD well outside zip 9's search window is not reached.
        let far = far_eocd_zip(gap);
        assert!(zip::ZipArchive::new(Cursor::new(far)).is_err());
    }

    #[test]
    fn far_eocd_within_cap_is_stopped_by_the_entry_count() {
        // At 65,560 bytes from the end, the real EOCD is outside preflight's
        // window but inside zip 9's search window. The post-check refuses it.
        let gap = 65_560 - 44;
        assert!(gap as u64 + 1000 < construction_cap(&SMALL));
        let bytes = far_eocd_zip(gap);
        assert_eq!(preflight(bytes.clone(), &SMALL).unwrap().entries, 1);
        let f = fixture(&bytes);
        reset_constructed();
        assert!(matches!(read_3mf_plates_with(&f.0, &SMALL), Err(PlateError::Other)));
        assert_eq!(constructed(), 1);
        // Same bytes, limits that allow nine entries: it is a normal archive.
        let roomy = PlateLimits { entries: 9, ..SMALL };
        assert!(read_3mf_plates_with(&f.0, &roomy).is_ok());
    }

    #[test]
    fn forward_zip64_record_is_rejected_before_construction() {
        // 9 real entries, a benign decoy record at the locator's offset, and
        // the real record after it.
        let z = zip_entries(9);
        let base = &z[..z.len() - 22];
        let cd_off = le32(&z, z.len() - 22 + 16) as u64;
        let cd_size = le32(&z, z.len() - 22 + 12) as u64;
        let mut v = vec![0u8; 64];
        v.extend_from_slice(base);
        let decoy_pos = v.len() as u64;
        let mut decoy = rec64(3, cd_size, 44);
        decoy[48..56].copy_from_slice(&cd_off.to_le_bytes());
        v.extend(decoy);
        v.extend([0u8; 8]);
        let mut real = rec64(9, cd_size, 44);
        real[48..56].copy_from_slice(&cd_off.to_le_bytes());
        v.extend(real);
        v.extend(locator(decoy_pos));
        v.extend(eocd_full(u16::MAX, u16::MAX, u32::MAX, u32::MAX, &[]));
        assert_eq!(preflight(v.clone(), &SMALL), Err(PreflightError::TooManyEntries));
        let f = fixture(&v);
        reset_constructed();
        assert!(matches!(read_3mf_plates_with(&f.0, &SMALL), Err(PlateError::Other)));
        assert_eq!(constructed(), 0);
    }

    #[test]
    fn normal_archive_builds_under_the_read_cap() {
        let bytes = project_zip(&[
            ("Metadata/model_settings.config", b"<config/>"),
            ("Metadata/plate_1.png", b"png"),
        ]);
        let f = fixture(&bytes);
        for limits in [&SMALL, &PLATE_LIMITS] {
            assert!(read_3mf_plates_with(&f.0, limits).is_ok());
            let (_, used) = open_archive(&f.0, limits).unwrap();
            assert!(used > 0, "construction reads the file");
            assert!(used < construction_cap(limits), "used {used} of cap");
        }
        // The longest comment a zip can carry is parsed once per EOCD candidate.
        let mut long_comment = bytes.clone();
        let at = long_comment.len() - 2;
        long_comment[at..].copy_from_slice(&u16::MAX.to_le_bytes());
        long_comment.extend(vec![b'c'; u16::MAX as usize]);
        let f = fixture(&long_comment);
        let (_, used) = open_archive(&f.0, &SMALL).unwrap();
        assert!(used < construction_cap(&SMALL), "used {used} of cap");
    }

    #[test]
    fn entry_reads_are_not_limited_by_the_construction_cap() {
        // The cap applies to archive construction only: a preview bigger than
        // the whole construction cap still reads (entry reads have their own
        // per-entry and total bounds).
        let png = vec![9u8; construction_cap(&SMALL) as usize + 4096];
        let f = fixture(&project_zip(&[("Metadata/plate_1.png", &png)]));
        let limits = PlateLimits { png: 1 << 20, total: 2 << 20, ..SMALL };
        let p = read_3mf_plates_with(&f.0, &limits).unwrap();
        assert_eq!(p.plates[0].png.as_ref().map(Vec::len), Some(png.len()));
    }

    #[test]
    fn read_cap_fails_every_read_once_used_up() {
        let cap = ReadCap::new();
        let mut r = CappedReader {
            inner: Cursor::new(vec![7u8; 100]),
            cap: Rc::clone(&cap),
        };
        let mut buf = [0u8; 8];
        // Unarmed: unlimited.
        assert_eq!(r.read(&mut buf).unwrap(), 8);
        cap.arm(10);
        assert_eq!(r.read(&mut buf).unwrap(), 8);
        assert_eq!(r.read(&mut buf).unwrap(), 2, "the read is trimmed to the cap");
        assert!(r.read(&mut buf).is_err());
        assert!(r.read(&mut buf).is_err(), "stays failed");
        assert_eq!(cap.used.get(), 10);
        cap.lift();
        assert_eq!(r.read(&mut buf).unwrap(), 8);
    }

    #[test]
    fn truncated_counts_every_plate_row() {
        fn config(n: u32) -> String {
            (1..=n)
                .map(|i| {
                    format!(
                        "<plate><metadata key=\"plater_id\" value=\"{i}\"/><metadata key=\"plater_name\" value=\"p{i}\"/></plate>"
                    )
                })
                .collect()
        }
        let truncated = |entries: &[(&str, &[u8])]| {
            let f = fixture(&project_zip(entries));
            let p = read_3mf_plates_with(&f.0, &SMALL).unwrap();
            (p.plates.len(), p.truncated)
        };
        // Six plates listed by the config, no previews: SMALL keeps four.
        let six = config(6);
        let cfg = ("Metadata/model_settings.config", six.as_bytes());
        assert_eq!(truncated(&[cfg]), (4, true));
        // One row more than `plates`: the smallest case that is truncated.
        let five = config(5);
        let cfg5 = ("Metadata/model_settings.config", five.as_bytes());
        assert_eq!(truncated(&[cfg5]), (4, true));
        // Exactly four rows: nothing was dropped.
        let four = config(4);
        let cfg4 = ("Metadata/model_settings.config", four.as_bytes());
        assert_eq!(truncated(&[cfg4]), (4, false));
        // Config rows and preview-only rows are counted together, once each:
        // plates 1-3 from the config, 3-6 from previews = 6 rows.
        let three = config(3);
        let cfg3 = ("Metadata/model_settings.config", three.as_bytes());
        let mix: [(&str, &[u8]); 5] = [
            cfg3,
            ("Metadata/plate_3.png", b"3"),
            ("Metadata/plate_4.png", b"4"),
            ("Metadata/plate_5.png", b"5"),
            ("Metadata/plate_6.png", b"6"),
        ];
        assert_eq!(truncated(&mix), (4, true));
        assert_eq!(truncated(&mix[..3]), (4, false));
    }

    #[test]
    fn a_corrupt_preview_costs_only_that_plate() {
        let mut z = project_zip(&[
            ("Metadata/plate_1.png", b"ABCDEFGHIJ"),
            ("Metadata/plate_2.png", b"fine"),
        ]);
        let at = z.windows(10).position(|w| w == b"ABCDEFGHIJ").unwrap();
        z[at + 2] ^= 0xFF; // the stored bytes no longer match their CRC
        let f = fixture(&z);
        let p = read_3mf_plates_with(&f.0, &SMALL).unwrap();
        assert!(p.project);
        assert_eq!(p.plates.len(), 2);
        assert!(p.plates[0].png.is_none());
        assert_eq!(p.plates[1].png.as_deref(), Some(&b"fine"[..]));
        assert_eq!(p.consumed, 10 + 4, "the corrupt entry's bytes stay charged");
    }

    #[test]
    fn plain_zip64_deflated_project_reads_plate_and_preview() {
        let f = fixture(&plain_zip64_project());
        let project = read_3mf_plates_with(&f.0, &SMALL).unwrap();
        assert_eq!(project.plates[0].name, "boat");
        assert_eq!(project.plates[0].png.as_deref(), Some(plain_zip64_picture().as_slice()));
    }

    #[test]
    fn prefixed_project_uses_offset_fallback() {
        let mut bytes = b"foreign".to_vec();
        bytes.extend(project_zip(&[("Metadata/model_settings.config", b"<plate><metadata key=\"plater_id\" value=\"1\"/><metadata key=\"plater_name\" value=\"boat\"/></plate>")]));
        let f = fixture(&bytes);
        assert_eq!(read_3mf_plates_with(&f.0, &SMALL).unwrap().plates[0].name, "boat");
    }

    #[test]
    fn cp437_folder_settings_are_read() {
        let config = b"<plate><metadata key=\"plater_id\" value=\"1\"/><metadata key=\"plater_name\" value=\"boat\"/></plate>";
        let mut bytes = project_zip(&[("x/Metadata/model_settings.config", config)]);
        let placeholder = b"x/Metadata/model_settings.config";
        let positions: Vec<_> = bytes.windows(placeholder.len()).enumerate()
            .filter_map(|(i, w)| (w == placeholder).then_some(i)).collect();
        assert_eq!(positions.len(), 2);
        for i in positions { bytes[i] = 0x82; } // CP437 é, in both headers
        let f = fixture(&bytes);
        let project = read_3mf_plates_with(&f.0, &SMALL).unwrap();
        assert_eq!(project.plates[0].name, "boat");
    }

    #[test]
    fn only_used_local_headers_need_to_be_readable() {
        let config = b"<plate><metadata key=\"plater_id\" value=\"1\"/><metadata key=\"plater_name\" value=\"boat\"/></plate>";
        let mut bytes = project_zip(&[("unused", b"x"), ("Metadata/model_settings.config", config)]);
        bytes[0] = 0;
        let f = fixture(&bytes);
        assert_eq!(read_3mf_plates_with(&f.0, &SMALL).unwrap().plates[0].name, "boat");

        let mut bytes = project_zip(&[("Metadata/model_settings.config", config)]);
        bytes[0] = 0;
        let f = fixture(&bytes);
        assert!(matches!(read_3mf_plates_with(&f.0, &SMALL), Err(PlateError::Other)));
    }

    #[test]
    fn a_corrupt_config_is_an_error() {
        let mut z = project_zip(&[
            ("Metadata/model_settings.config", b"<config>ABCDEFGHIJ</config>"),
            ("Metadata/plate_1.png", b"fine"),
        ]);
        let at = z.windows(10).position(|w| w == b"ABCDEFGHIJ").unwrap();
        z[at + 2] ^= 0xFF;
        let f = fixture(&z);
        assert!(matches!(read_3mf_plates_with(&f.0, &SMALL), Err(PlateError::Other)));
    }

    #[test]
    fn plate_count_and_entry_caps() {
        let entries: Vec<(String, Vec<u8>)> = (1..=6)
            .rev()
            .map(|i| (format!("Metadata/plate_{i}.png"), vec![i as u8]))
            .collect();
        let refs: Vec<_> = entries.iter().map(|(n, b)| (n.as_str(), b.as_slice())).collect();
        let f = fixture(&project_zip(&refs));
        let p = read_3mf_plates_with(&f.0, &SMALL).unwrap();
        assert_eq!(p.plates.iter().map(|p| p.index).collect::<Vec<_>>(), vec![1, 2, 3, 4]);
        assert!(p.truncated);
        let f = fixture(&project_zip(&refs[..3]));
        assert!(!read_3mf_plates_with(&f.0, &SMALL).unwrap().truncated);
    }

    #[test]
    fn project_flag_and_errors() {
        let f = fixture(&project_zip(&[("data", b"hello")]));
        let p = read_3mf_plates_with(&f.0, &SMALL).unwrap();
        assert!(!p.project && p.plates.is_empty() && !p.truncated && !p.previews_skipped);
        let f = fixture(&project_zip(&[("Metadata/model_settings.config", b"<config/>")]));
        assert!(read_3mf_plates_with(&f.0, &SMALL).unwrap().project);
        let f = fixture(b"not a zip");
        assert!(matches!(read_3mf_plates_with(&f.0, &SMALL), Err(PlateError::Other)));
    }

    #[test]
    fn plate_reads_charge_one_budget() {
        let mut cfg = b"<plate><metadata key=\"plater_id\" value=\"1\"/><metadata key=\"plater_name\" value=\"one\"/></plate><plate><metadata key=\"plater_id\" value=\"2\"/><metadata key=\"plater_name\" value=\"two\"/></plate><!--".to_vec();
        cfg.resize(4093, b'x');
        cfg.extend_from_slice(b"-->");
        let (a, b, c, d) = (vec![1; 10240], vec![2; 20480], vec![3; 20480], vec![4; 1024]);
        let f = fixture(&project_zip(&[
            ("Metadata/model_settings.config", &cfg),
            ("Metadata/plate_1.png", &a),
            ("Metadata/plate_2.png", &b),
            ("Metadata/plate_3.png", &c),
            ("Metadata/plate_4.png", &d),
        ]));
        let limits = PlateLimits { entries: 64, plates: 64, ..SMALL };
        let p = read_3mf_plates_with(&f.0, &limits).unwrap();
        assert_eq!(p.consumed, 40960);
        assert_eq!(p.plates.len(), 4);
        assert_eq!(
            p.plates.iter().map(|p| p.png.is_some()).collect::<Vec<_>>(),
            vec![true, false, false, false]
        );
        assert_eq!(p.plates[0].name, "one");
        assert_eq!(p.plates[1].name, "two");
        assert!(p.previews_skipped);
        assert!(!p.truncated);
    }

    #[test]
    fn bounded_budget_arithmetic() {
        let mut b = Budget { remaining: 40 * 1024, consumed: 0 };
        assert!(matches!(
            read_bounded(Cursor::new(vec![0; 4096]), 8192, &mut b).unwrap(),
            ReadOutcome::Kept(_)
        ));
        assert!(matches!(
            read_bounded(Cursor::new(vec![0; 10240]), 16384, &mut b).unwrap(),
            ReadOutcome::Kept(_)
        ));
        assert_eq!(
            read_bounded(Cursor::new(vec![0; 20480]), 16384, &mut b).unwrap(),
            ReadOutcome::OverCap
        );
        let result = read_bounded(Cursor::new(vec![0; 20480]), 16384, &mut b).unwrap();
        assert_eq!(b.consumed, 40 * 1024);
        assert_eq!(result, ReadOutcome::Exhausted);
        assert_eq!(b.remaining, 0);
    }

    #[test]
    fn read_bounded_per_entry_boundary() {
        let mut b = Budget { remaining: 1 << 20, consumed: 0 };
        let exact = read_bounded(Cursor::new(vec![0; 100]), 100, &mut b).unwrap();
        assert!(matches!(exact, ReadOutcome::Kept(_)), "exactly per_cap is kept");
        let over = read_bounded(Cursor::new(vec![0; 101]), 100, &mut b).unwrap();
        assert_eq!(over, ReadOutcome::OverCap);
        assert_eq!(b.consumed, 201, "the byte past the cap is charged");
        // The budget ends exactly where the entry does, below per_cap.
        let mut b = Budget { remaining: 50, consumed: 0 };
        let all = read_bounded(Cursor::new(vec![0; 50]), 100, &mut b).unwrap();
        assert_eq!(all, ReadOutcome::Exhausted);
        let mut b = Budget { remaining: 51, consumed: 0 };
        let spare = read_bounded(Cursor::new(vec![0; 50]), 100, &mut b).unwrap();
        assert!(matches!(spare, ReadOutcome::Kept(_)));
        // Nothing left, and a per_cap that would overflow when incremented.
        let mut b = Budget { remaining: 0, consumed: 0 };
        let none = read_bounded(Cursor::new(vec![0; 5]), 100, &mut b).unwrap();
        assert_eq!(none, ReadOutcome::Exhausted);
        let mut b = Budget { remaining: 10, consumed: 0 };
        let huge = read_bounded(Cursor::new(vec![0; 20]), u64::MAX, &mut b).unwrap();
        assert_eq!(huge, ReadOutcome::Exhausted);
        assert_eq!(b.consumed, 10);
    }

    #[test]
    fn zip64_record_after_a_fake_candidate_still_counts() {
        // A fake zip32 EOCD (60,000 entries) first, then an honest zip64 archive.
        let mut v = eocd(60000, 0, &[]);
        v.extend(rec64(10, 1000, 44));
        v.extend(locator(22));
        v.extend(eocd_full(u16::MAX, u16::MAX, u32::MAX, 0, &[]));
        assert_eq!(preflight(v, &PLATE_LIMITS), Err(PreflightError::TooManyEntries));
    }

    #[test]
    fn zip64_record_needs_its_fixed_fields() {
        // 43 is one byte short of the fixed fields a zip64 end record carries.
        let mut v = rec64(10, 1000, 43);
        v.extend(locator(0));
        v.extend(eocd(u16::MAX, u32::MAX, &[]));
        assert_eq!(preflight(v, &PLATE_LIMITS), Err(PreflightError::Malformed));
        let mut v = rec64(10, 1000, 44);
        v.extend(locator(0));
        v.extend(eocd(u16::MAX, u32::MAX, &[]));
        assert!(preflight(v, &PLATE_LIMITS).is_ok());
    }

    #[test]
    fn archive_counter_counts_successful_opens() {
        let f = fixture(&project_zip(&[("data", b"hello")]));
        reset_constructed();
        read_3mf_plates_with(&f.0, &SMALL).unwrap();
        assert_eq!(constructed(), 1);
    }

    #[test]
    fn small_preview_is_preferred_but_never_adds_a_plate() {
        let f = fixture(&project_zip(&[
            ("Metadata/plate_1.png", b"FULLFULL"),
            ("Metadata/plate_1_small.png", b"sm"),
            ("Metadata/plate_5_small.png", b"orphan"),
        ]));
        let p = read_3mf_plates_with(&f.0, &SMALL).unwrap();
        assert_eq!(p.plates.len(), 1);
        assert_eq!(p.plates[0].png.as_deref(), Some(&b"sm"[..]));
    }

    #[test]
    fn config_and_preview_caps_are_separate() {
        // config 8192 > png 4096: a 6,000-byte config is kept, a 6,000-byte
        // preview is dropped.
        let limits = PlateLimits { config: 8192, png: 4096, ..SMALL };
        let mut cfg = br#"<plate><metadata key="plater_id" value="1"/><metadata key="plater_name" value="one"/></plate><!--"#.to_vec();
        cfg.resize(5997, b'x');
        cfg.extend_from_slice(b"-->");
        assert_eq!(cfg.len(), 6000);
        let f = fixture(&project_zip(&[
            ("Metadata/model_settings.config", &cfg),
            ("Metadata/plate_1.png", &[7u8; 6000]),
        ]));
        let p = read_3mf_plates_with(&f.0, &limits).unwrap();
        assert_eq!(p.plates[0].name, "one");
        assert!(p.plates[0].png.is_none());
        assert_eq!(p.consumed, 6000 + 4097);
    }

    #[test]
    fn decode_preview_respects_limits() {
        fn png(width: u32, height: u32) -> Vec<u8> {
            let image = image::DynamicImage::ImageLuma8(image::GrayImage::new(width, height));
            let mut out = Cursor::new(Vec::new());
            image.write_to(&mut out, image::ImageFormat::Png).unwrap();
            out.into_inner()
        }
        assert!(decode_preview(&png(4200, 100), &PLATE_LIMITS).is_none(), "too wide");
        assert!(decode_preview(&png(100, 4200), &PLATE_LIMITS).is_none(), "too tall");
        assert!(decode_preview(b"not a png", &PLATE_LIMITS).is_none());
        let image = decode_preview(&png(600, 300), &PLATE_LIMITS).unwrap();
        assert_eq!((image.width(), image.height()), (600, 300));
    }

    #[test]
    fn decode_preview_respects_the_alloc_limit() {
        // 1000x1000 RGBA is 4 MB decoded: within the dimension limits, over a
        // 1 MiB allocation limit.
        let image = image::DynamicImage::ImageRgba8(image::RgbaImage::new(1000, 1000));
        let mut out = Cursor::new(Vec::new());
        image.write_to(&mut out, image::ImageFormat::Png).unwrap();
        let bytes = out.into_inner();
        assert!(decode_preview(&bytes, &PLATE_LIMITS).is_some());
        let tight = PlateLimits { decode_alloc: 1 << 20, ..PLATE_LIMITS };
        assert!(decode_preview(&bytes, &tight).is_none());
    }

    #[test]
    fn limits_defaults() {
        assert_eq!(PLATE_LIMITS.entries, 4096);
        assert_eq!(PLATE_LIMITS.cd_bytes, 8 * 1024 * 1024);
        assert_eq!(PLATE_LIMITS.config, 8 * 1024 * 1024);
        assert_eq!(PLATE_LIMITS.png, 4 * 1024 * 1024);
        assert_eq!(PLATE_LIMITS.total, 48 * 1024 * 1024);
        assert_eq!(PLATE_LIMITS.plates, 64);
        assert_eq!(PLATE_LIMITS.preview_dim, 4096);
        assert_eq!(PLATE_LIMITS.decode_alloc, 64 * 1024 * 1024);
        assert_eq!(PLATE_LIMITS.thumb_px, 512);
    }

    #[test]
    fn plate_preview_names() {
        assert_eq!(plate_png_index("Metadata/plate_3.png"), Some(3));
        assert_eq!(plate_png_index("Metadata/plate_3_small.png"), None);
        assert_eq!(plate_png_index("Metadata/plate_3"), None);
        assert_eq!(plate_png_index("Metadata/top_3.png"), None);
    }

    #[test]
    fn plate_config_parsing() {
        let xml = r#"<plate><metadata key="plater_id" value="1"/><metadata key="plater_name" value="01_hull &amp; keel"/></plate><plate><metadata key="plater_id" value="2"/><metadata key="plater_name" value=""/></plate><plate><metadata key="plater_id" value="3"/><model_instance><metadata key="plater_name" value="leaked"/></model_instance></plate>"#;
        assert_eq!(
            parse_plates_config(xml),
            vec![(1, "01_hull & keel".into()), (2, "".into()), (3, "".into())]
        );
    }
}
