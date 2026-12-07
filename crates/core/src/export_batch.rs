//! Export photos and folders: each photo as a JPEG at archive quality (or one PNG), with
//! its edits applied. The one export entry point, [`export`]; `pcr export` is a thin
//! front end over it.
//!
//! - The output is a **file** when the input is exactly one photo and the output ends in
//!   `.jpg`, `.jpeg` or `.png`; it must not exist. Otherwise it is a **folder**, new or
//!   empty. A single folder input goes straight into it with the same sub-folders; with
//!   several inputs each folder becomes `<output>/<folder name>/` and each photo lands in
//!   the output folder itself.
//! - Edited photos render from the untouched original ([`store::original`]) with their
//!   current edit stack, so they go through one lossy step.
//! - Unedited JPEGs are copied byte for byte, unless the archive encoding is at least
//!   [`Options::min_saving`] smaller (a high-quality camera JPEG), or the photo is bigger
//!   than [`Options::max_side`]; then that is written.
//! - Everything else (HEIC, PNG, WebP, …) is encoded.
//! - Videos are copied byte for byte under their own names, with the file time; their star
//!   goes into an `.xmp` sidecar next to the copy. Nothing else applies to them.
//! - Photos bigger than [`Options::max_side`] are scaled down (Lanczos).
//! - Chroma sampling follows the original (4:2:2 stays 4:2:2, PNG gets 4:4:4).
//! - ICC and EXIF (patched like Save does), the star and the file time carry over;
//!   [`Options::no_star`] clears the rating in the exported photos instead.
//! - Rejected photos ([`rating::is_rejected`]) in the input folders are left out; a
//!   rejected photo given directly is exported.
//!
//! Nothing is ever overwritten. One photo failing doesn't stop the others; it is listed in
//! the report. So are the files in the input folders that are neither photos pcr can read
//! nor videos (TIFF, RAW, …), which aren't exported at all.
//!
//! The defaults ([`Options::default`]) and why: the README's "Export and archive" table, with
//! the measurements in `.aiwork/2026-11-17_batch-export/research.md`.

use crate::catalog::{self, Folder, natural_cmp};
use crate::decode::{self, Format};
use crate::export::{self, Encoding};
use crate::render::{self, RenderOpts};
use crate::{EditStack, Error, Result, rating, store};
use image::RgbaImage;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Instant, SystemTime};

#[derive(Clone, Debug)]
pub struct Options {
    /// Only photos with a star, also the ones given directly.
    pub starred: bool,
    /// Leave the star out: the exported photos get rating 0 (the photos keep theirs).
    pub no_star: bool,
    /// JPEG quality of the archive encoding.
    pub quality: u8,
    /// An unedited JPEG is re-encoded only if that saves at least this share of its size
    /// (0.2 = 20 %); otherwise it is copied.
    pub min_saving: f64,
    /// Photos with a longer side than this are scaled down to it; `None` keeps the size.
    pub max_side: Option<u32>,
    /// Which edits to apply.
    pub edits: Edits,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            starred: false,
            no_star: false,
            quality: export::ARCHIVE_QUALITY,
            min_saving: MIN_SAVING,
            max_side: Some(MAX_SIDE),
            edits: Edits::Own,
        }
    }
}

/// The edits a photo is exported with.
#[derive(Clone, Debug, Default)]
pub enum Edits {
    /// Each photo's own (its sidecar), rendered from its original.
    #[default]
    Own,
    /// None: the original as it is.
    None,
    /// This stack, on the original, for every photo (meant for a single photo).
    Stack(EditStack),
}

/// Default [`Options::max_side`]: the long side of 12 MP phone photos (4032×3024), so they
/// keep every pixel; only bigger ones are scaled. Enough for a 5K screen and an A4 print
/// at 300 ppi.
pub const MAX_SIDE: u32 = 4032;

/// See [`Options::min_saving`].
pub const MIN_SAVING: f64 = 0.2;

/// A decoded 24 MP photo with its render takes a few hundred MB; more workers than this
/// mostly add memory.
const MAX_WORKERS: usize = 8;

#[derive(Clone, Debug, Serialize)]
pub struct Report {
    /// The inputs, as absolute paths, in the order given.
    pub inputs: Vec<PathBuf>,
    /// The output file or folder, as given.
    pub output: PathBuf,
    /// Photos looked at (after the star filter, without the rejected ones).
    pub count: usize,
    pub encoded: usize,
    pub copied: usize,
    pub failed: usize,
    /// Of the photos exported (originals, as read).
    pub source_bytes: u64,
    pub bytes: u64,
    pub ms: f64,
    pub files: Vec<FileReport>,
    /// Files in the input folders that are neither photos pcr can read nor videos (TIFF,
    /// RAW, documents), so nothing was exported for them. Hidden files and [`COMPANIONS`] aren't
    /// listed.
    pub unreadable: Vec<PathBuf>,
    /// Rejected photos in the input folders, left out (never with `starred`: those aren't
    /// starred anyway).
    pub rejected: Vec<PathBuf>,
}

#[derive(Clone, Debug, Serialize)]
pub struct FileReport {
    pub source: PathBuf,
    pub output: PathBuf,
    /// `encoded`, `copied` or `failed`.
    pub action: &'static str,
    /// Why: `edited`, `converted` (not a JPEG, or written as PNG), `resized` (unedited JPEG
    /// bigger than `max_side`), `smaller` (re-encoded unedited JPEG), `original` (copied:
    /// re-encoding wouldn't save enough), `video` (copied). Empty when failed.
    pub reason: &'static str,
    /// Scaled down to `max_side`.
    pub resized: bool,
    pub width: u32,
    pub height: u32,
    /// Chroma sampling of the output, kept from the original: `4:2:0`, `4:2:2`, `4:4:4`
    /// (a PNG is always `4:4:4`).
    pub sampling: &'static str,
    /// The output name differs from the planned one because another photo has it.
    pub renamed: bool,
    pub source_bytes: u64,
    pub bytes: u64,
    pub ms: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<FileError>,
}

#[derive(Clone, Debug, Serialize)]
pub struct FileError {
    pub kind: &'static str,
    pub message: String,
}

/// One photo to export.
#[derive(Clone, Debug)]
struct Job {
    source: PathBuf,
    output: PathBuf,
    renamed: bool,
    /// Write a PNG instead of a JPEG.
    png: bool,
}

/// An input, checked and made absolute.
enum Input {
    Photo(PathBuf),
    Folder(PathBuf),
}

impl Input {
    fn path(&self) -> &Path {
        match self {
            Input::Photo(p) | Input::Folder(p) => p,
        }
    }
}

/// Whether `output` names a file for `inputs`: exactly one photo, and an output ending in
/// `.jpg`, `.jpeg` or `.png` (or one video, and an output with a video extension). Then it
/// says whether that is a PNG.
pub fn file_output(inputs: &[PathBuf], output: &Path) -> Option<bool> {
    let [input] = inputs else { return None };
    if input.is_dir() {
        return None;
    }
    let name = output.file_name()?.to_string_lossy();
    if catalog::is_video(input) {
        return catalog::is_video_name(&name).then_some(false);
    }
    match catalog::extension(&name)?.as_str() {
        "jpg" | "jpeg" => Some(false),
        "png" => Some(true),
        _ => None,
    }
}

/// Export `inputs` (photos and folders, recursively) into `output`: a new file for one
/// photo (see [`file_output`]), else a folder that must not exist or be empty. Errors only
/// for the whole run (missing inputs, bad output); a photo that fails is in the report.
pub fn export(inputs: &[PathBuf], output: &Path, opts: &Options) -> Result<Report> {
    let t0 = Instant::now();
    if inputs.is_empty() {
        return Err(Error::io(output, std::io::Error::other("nothing to export")));
    }
    let mut checked = Vec::new();
    for input in inputs {
        let abs = std::fs::canonicalize(input).map_err(|e| Error::io(input, e))?;
        checked.push(match abs.is_dir() {
            true => Input::Folder(abs),
            false => Input::Photo(abs),
        });
    }

    let (mut photos, mut unreadable, mut rejected) = (Vec::new(), Vec::new(), Vec::new());
    let jobs = match file_output(inputs, output) {
        Some(png) => {
            check_file_output(output)?;
            photos.push((checked[0].path().to_path_buf(), PathBuf::new()));
            filter_starred(&mut photos, opts);
            let job = |(source, _)| Job { source, output: output.to_path_buf(), renamed: false, png };
            photos.into_iter().map(job).collect()
        }
        None => {
            check_output(output)?;
            std::fs::create_dir_all(output).map_err(|e| Error::io(output, e))?;
            let output_abs = std::fs::canonicalize(output).map_err(|e| Error::io(output, e))?;
            if checked.iter().any(|i| matches!(i, Input::Folder(f) if *f == output_abs)) {
                return Err(Error::NotEmpty { path: output.to_path_buf() });
            }
            if let [Input::Folder(dir)] = &checked[..] {
                // One folder: its contents go straight into the output.
                walk(dir, Path::new(""), &output_abs, &mut photos, &mut unreadable)?;
                skip_rejected(&mut photos, 0, opts, &mut rejected);
            } else {
                let mut taken = HashSet::new();
                for input in &checked {
                    match input {
                        Input::Photo(p) => photos.push((p.clone(), PathBuf::new())),
                        Input::Folder(dir) => {
                            let name = dir.file_name().map_or("folder".into(), |n| n.to_string_lossy());
                            let rel = unique_name(&name, "", &mut taken);
                            let from = photos.len();
                            walk(dir, Path::new(&rel), &output_abs, &mut photos, &mut unreadable)?;
                            skip_rejected(&mut photos, from, opts, &mut rejected);
                        }
                    }
                }
            }
            filter_starred(&mut photos, opts);
            plan(output, &photos)
        }
    };

    // One photo per CPU core, at most [`MAX_WORKERS`].
    let workers =
        std::thread::available_parallelism().map_or(1, |n| n.get()).min(MAX_WORKERS).min(jobs.len().max(1));
    let next = AtomicUsize::new(0);
    let results: Mutex<Vec<Option<FileReport>>> = Mutex::new(vec![None; jobs.len()]);
    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(job) = jobs.get(i) else { break };
                    let r = export_one(job, opts);
                    results.lock().unwrap_or_else(|e| e.into_inner())[i] = Some(r);
                }
            });
        }
    });
    let files: Vec<FileReport> =
        results.into_inner().unwrap_or_else(|e| e.into_inner()).into_iter().flatten().collect();

    let count = |action| files.iter().filter(|f| f.action == action).count();
    let done = || files.iter().filter(|f| f.action != "failed");
    Ok(Report {
        inputs: checked.into_iter().map(|i| i.path().to_path_buf()).collect(),
        output: output.to_path_buf(),
        count: files.len(),
        encoded: count("encoded"),
        copied: count("copied"),
        failed: count("failed"),
        source_bytes: done().map(|f| f.source_bytes).sum(),
        bytes: done().map(|f| f.bytes).sum(),
        ms: ms(t0),
        files,
        unreadable,
        rejected,
    })
}

fn filter_starred(photos: &mut Vec<(PathBuf, PathBuf)>, opts: &Options) {
    if opts.starred {
        photos.retain(|(p, _)| rating::read(p).is_ok_and(rating::is_starred));
    }
}

/// Leave out the rejected photos of `photos[from..]` (one folder's), into `rejected`.
fn skip_rejected(
    photos: &mut Vec<(PathBuf, PathBuf)>,
    from: usize,
    opts: &Options,
    rejected: &mut Vec<PathBuf>,
) {
    if opts.starred {
        return;
    }
    let folder = photos.split_off(from);
    for (p, rel) in folder {
        match rating::read(&p).is_ok_and(rating::is_rejected) {
            true => rejected.push(p),
            false => photos.push((p, rel)),
        }
    }
}

/// An output file must not exist; its folder must.
fn check_file_output(output: &Path) -> Result<()> {
    if output.symlink_metadata().is_ok() {
        return Err(Error::NameTaken { path: output.to_path_buf() });
    }
    check_parent(output)
}

fn check_parent(output: &Path) -> Result<()> {
    let parent = output.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    match parent.is_dir() {
        true => Ok(()),
        false => Err(Error::io(parent, std::io::Error::from(std::io::ErrorKind::NotFound))),
    }
}

/// An output folder must be missing or empty.
fn check_output(output: &Path) -> Result<()> {
    match std::fs::read_dir(output) {
        Ok(mut entries) => match entries.next() {
            None => Ok(()),
            Some(_) => Err(Error::NotEmpty { path: output.to_path_buf() }),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => check_parent(output),
        Err(e) if e.kind() == std::io::ErrorKind::NotADirectory => {
            Err(Error::NotEmpty { path: output.to_path_buf() })
        }
        Err(e) => Err(Error::io(output, e)),
    }
}

/// The photos under `dir` in natural order, each folder's photos before its sub-folders,
/// each with its folder relative to the output (`rel`, then the sub-folders). Hidden
/// entries (`.photo-cruiser/` too), folder symlinks and `skip` (the output, if it lies
/// inside) are left out. Other files go to `unreadable`, except [`COMPANIONS`].
fn walk(
    dir: &Path,
    rel: &Path,
    skip: &Path,
    out: &mut Vec<(PathBuf, PathBuf)>,
    unreadable: &mut Vec<PathBuf>,
) -> Result<()> {
    out.extend(Folder::open(dir)?.entries.into_iter().map(|e| (e.path, rel.to_path_buf())));
    let mut subdirs: Vec<(String, PathBuf)> = Vec::new();
    let mut files: Vec<(String, PathBuf)> = Vec::new();
    for e in std::fs::read_dir(dir).map_err(|e| Error::io(dir, e))?.filter_map(|e| e.ok()) {
        let name = e.file_name().to_string_lossy().into_owned();
        let path = e.path();
        if name.starts_with('.') || path == skip {
            continue;
        }
        match e.file_type() {
            Ok(t) if t.is_dir() => subdirs.push((name, path)),
            Ok(_) if path.is_file() && !catalog::is_listed_name(&name) => {
                let ext = catalog::extension(&name).unwrap_or_default();
                if !COMPANIONS.contains(&ext.as_str()) {
                    files.push((name, path));
                }
            }
            _ => {}
        }
    }
    files.sort_by(|a, b| natural_cmp(&a.0, &b.0));
    unreadable.extend(files.into_iter().map(|(_, p)| p));
    subdirs.sort_by(|a, b| natural_cmp(&a.0, &b.0));
    for (name, sub) in subdirs {
        walk(&sub, &rel.join(name), skip, out, unreadable)?;
    }
    Ok(())
}

/// Files that belong to a photo and aren't missed when they're not exported: XMP sidecars
/// (the star carries over into the JPEG) and Apple's edit files.
const COMPANIONS: &[&str] = &["xmp", "aae"];

/// `stem` + `ext` (with its dot, or empty), or `stem (2)`, `stem (3)`, … if `taken` has it
/// already (case-insensitive); the name returned is added to `taken`.
fn unique_name(stem: &str, ext: &str, taken: &mut HashSet<String>) -> String {
    let mut name = format!("{stem}{ext}");
    let mut n = 1;
    while taken.contains(&name.to_lowercase()) {
        n += 1;
        name = format!("{stem} ({n}){ext}");
    }
    taken.insert(name.to_lowercase());
    name
}

/// Output paths: `output/<rel>/`, JPEG and video names kept, other formats as `<stem>.jpg`.
/// A name taken already (case-insensitive) gets ` (2)`, ` (3)`, …: JPEGs and videos keep
/// their own names first, then the converted photos are named, each in walk order.
fn plan(output: &Path, photos: &[(PathBuf, PathBuf)]) -> Vec<Job> {
    let mut taken: HashMap<PathBuf, HashSet<String>> = HashMap::new();
    let mut jobs: Vec<Option<Job>> = vec![None; photos.len()];
    for jpegs_first in [true, false] {
        for (i, (photo, rel)) in photos.iter().enumerate() {
            let name = photo.file_name().unwrap_or_default().to_string_lossy();
            let ext = catalog::extension(&name).unwrap_or_default();
            let keeps_name = matches!(ext.as_str(), "jpg" | "jpeg") || catalog::is_video_name(&name);
            if keeps_name != jpegs_first {
                continue;
            }
            let stem = Path::new(&*name).file_stem().unwrap_or_default().to_string_lossy().into_owned();
            // A JPEG or video keeps its extension as written (`.JPG`, `.jpeg`, `.MOV`).
            let ext = match keeps_name {
                true => name.rsplit('.').next().unwrap_or("jpg").to_string(),
                false => "jpg".to_string(),
            };
            let out_name = unique_name(&stem, &format!(".{ext}"), taken.entry(rel.clone()).or_default());
            let renamed = out_name != format!("{stem}.{ext}");
            let output = output.join(rel).join(out_name);
            jobs[i] = Some(Job { source: photo.clone(), output, renamed, png: false });
        }
    }
    jobs.into_iter().flatten().collect()
}

fn export_one(job: &Job, opts: &Options) -> FileReport {
    let t0 = Instant::now();
    let mut report = FileReport {
        source: job.source.clone(),
        output: job.output.clone(),
        action: "failed",
        reason: "",
        renamed: job.renamed,
        resized: false,
        width: 0,
        height: 0,
        sampling: "",
        source_bytes: 0,
        bytes: 0,
        ms: 0.0,
        error: None,
    };
    match write_one(job, opts, &mut report) {
        Ok(()) => {}
        Err(e) => {
            report.action = "failed";
            report.reason = "";
            report.bytes = 0;
            report.error = Some(FileError { kind: e.kind(), message: e.to_string() });
        }
    }
    report.ms = ms(t0);
    report
}

fn write_one(job: &Job, opts: &Options, report: &mut FileReport) -> Result<()> {
    let photo = &job.source;
    if catalog::is_video(photo) {
        return copy_video(job, opts, report);
    }
    // Edits changed by another program since our save are ignored, as everywhere: the
    // photo file then counts as the original.
    let (original, stack) = match &opts.edits {
        Edits::Own => match store::load(photo) {
            Ok(Some(edits)) => (store::original(photo), edits.stack),
            Ok(None) | Err(Error::StaleEdits { .. }) => (photo.clone(), EditStack::default()),
            Err(e) => return Err(e),
        },
        Edits::None => (store::original(photo), EditStack::default()),
        Edits::Stack(stack) => (store::original(photo), stack.clone()),
    };
    let star = match opts.no_star {
        true => 0,
        false => rating::read(photo).unwrap_or(0),
    };
    let src_meta = std::fs::metadata(&original).map_err(|e| Error::io(&original, e))?;
    report.source_bytes = src_meta.len();
    let mtime = src_meta.modified().ok();
    let format = decode::probe(&original)?.format;

    let dir = job.output.parent().expect("output has a folder");
    std::fs::create_dir_all(dir).map_err(|e| Error::io(dir, e))?;
    let name = job.output.file_name().unwrap_or_default().to_string_lossy();
    let tmp = dir.join(format!(".{name}.pc-tmp"));

    let written = (|| {
        let sampling = decode::chroma_sampling(&original)?;
        let encoding = match job.png {
            true => Encoding::Png,
            false => Encoding::Archive { quality: opts.quality, sampling },
        };
        let out = encode(&original, &stack, &encoding, opts.max_side)?;
        (report.width, report.height, report.resized) = (out.width, out.height, out.resized);
        report.sampling = export::sampling_name(if job.png { (1, 1) } else { sampling });
        let unedited_jpeg = !job.png && format == Format::Jpeg && stack.is_empty();
        let copy = unedited_jpeg
            && !out.resized
            && (out.bytes.len() as f64) > report.source_bytes as f64 * (1.0 - opts.min_saving);
        if copy {
            std::fs::copy(&original, &tmp).map_err(|e| Error::io(&tmp, e))?;
            report.action = "copied";
            report.reason = "original";
        } else {
            export::write_bytes(&tmp, &out.bytes)?;
            report.action = "encoded";
            report.reason = match (stack.is_empty(), format) {
                (false, _) => "edited",
                (true, _) if job.png => "converted",
                (true, Format::Jpeg) if out.resized => "resized",
                (true, Format::Jpeg) => "smaller",
                (true, _) => "converted",
            };
        }
        // Before the rename: a photo whose star can't be written fails, with nothing left
        // behind, since `--starred` chose it for the star. A PNG takes it in a sidecar,
        // named after the PNG, so that is written after the rename.
        match job.png {
            true => Ok(()),
            false => rating::try_carry(&tmp, star),
        }
    })();
    let written = written
        .and_then(|()| std::fs::rename(&tmp, &job.output).map_err(|e| Error::io(&tmp, e)))
        .and_then(|()| if job.png { rating::try_carry(&job.output, star) } else { Ok(()) });
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Some(t) = mtime {
        set_mtime(&job.output, t);
    }
    report.bytes = std::fs::metadata(&job.output).map_err(|e| Error::io(&job.output, e))?.len();
    Ok(())
}

/// A video: a byte-for-byte copy, its star in a sidecar next to it.
fn copy_video(job: &Job, opts: &Options, report: &mut FileReport) -> Result<()> {
    let video = &job.source;
    let star = match opts.no_star {
        true => 0,
        false => rating::read(video).unwrap_or(0),
    };
    let meta = std::fs::metadata(video).map_err(|e| Error::io(video, e))?;
    report.source_bytes = meta.len();
    // The size is only for the report: without ffprobe the copy still happens.
    if let Ok(p) = decode::probe(video) {
        (report.width, report.height) = (p.width, p.height);
    }
    let dir = job.output.parent().expect("output has a folder");
    std::fs::create_dir_all(dir).map_err(|e| Error::io(dir, e))?;
    let name = job.output.file_name().unwrap_or_default().to_string_lossy();
    let tmp = dir.join(format!(".{name}.pc-tmp"));
    let copied = {
        let _one = crate::source::one_at_a_time(video);
        std::fs::copy(video, &tmp).map(drop).map_err(|e| Error::io(&tmp, e))
    };
    let done = copied
        .and_then(|()| std::fs::rename(&tmp, &job.output).map_err(|e| Error::io(&tmp, e)))
        .and_then(|()| rating::try_carry(&job.output, star));
    if let Err(e) = done {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Ok(t) = meta.modified() {
        set_mtime(&job.output, t);
    }
    (report.action, report.reason) = ("copied", "video");
    report.bytes = std::fs::metadata(&job.output).map_err(|e| Error::io(&job.output, e))?.len();
    Ok(())
}

struct Encoded {
    bytes: Vec<u8>,
    width: u32,
    height: u32,
    resized: bool,
}

/// `original` rendered with `stack`, scaled to `max_side`, encoded with its metadata.
fn encode(original: &Path, stack: &EditStack, encoding: &Encoding, max_side: Option<u32>) -> Result<Encoded> {
    let src = decode::decode(original)?;
    let mut img = render::render(&src, stack, RenderOpts::default())?;
    let resized = match max_side.filter(|&m| m > 0 && img.width().max(img.height()) > m) {
        Some(m) => {
            img = downscale(&img, m);
            true
        }
        None => false,
    };
    let (width, height) = img.dimensions();
    let meta = export::saved_metadata(original, width, height)?;
    let bytes = export::encode_to_vec(&img, encoding, &meta).map_err(|e| Error::encode(original, e))?;
    Ok(Encoded { bytes, width, height, resized })
}

/// Longer side `max_side`, Lanczos: sharper than the quick filter the app's previews use.
fn downscale(img: &RgbaImage, max_side: u32) -> RgbaImage {
    let (w, h) = img.dimensions();
    let k = max_side as f64 / w.max(h) as f64;
    let (nw, nh) = (((w as f64 * k).round() as u32).max(1), ((h as f64 * k).round() as u32).max(1));
    image::imageops::resize(img, nw, nh, image::imageops::FilterType::Lanczos3)
}

fn set_mtime(path: &Path, t: SystemTime) {
    let _ = std::fs::File::options().write(true).open(path).and_then(|f| f.set_modified(t));
}

fn ms(t0: Instant) -> f64 {
    (t0.elapsed().as_secs_f64() * 1e5).round() / 100.0
}
