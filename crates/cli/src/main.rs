//! `pcr`: command-line front end for Photo Cruiser.
//!
//! `--json` output is pretty-printed JSON on stdout, one document per invocation; field
//! names are stable. Errors always go to stderr as a human message; with `--json` stdout
//! additionally gets `{"error": {"kind": ..., "message": ...}}`.
//!
//! Exit codes: 0 ok, 1 usage, 2 I/O (missing files, write/encode failures, unsupported
//! output extension, a read-only folder or a taken name on save, missing `photo-cruiser`
//! binary, no ffmpeg for a video), 3 decode (corrupt or unsupported input image, invalid
//! edits JSON, a crop that is empty after clamping to the image, an animated or 16-bit
//! image or a video on save), 4 some
//! photos of an `export` failed (the others are exported; see the report).

mod skill;

use clap::{CommandFactory, Parser, Subcommand};
use photo_cruiser_core::adjust;
use photo_cruiser_core::bucket::{self, Bucket};
use photo_cruiser_core::catalog;
use photo_cruiser_core::export::{self, OutFormat};
use photo_cruiser_core::export_batch;
use photo_cruiser_core::info::Field;
use photo_cruiser_core::rating;
use photo_cruiser_core::render::{self, RenderOpts};
use photo_cruiser_core::store::{self, PhotoEdits};
use photo_cruiser_core::taken;
use photo_cruiser_core::{EditStack, Error, Folder, Op, Probe, Rect, Tool};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

const AFTER_HELP: &str = "\
--json prints pretty JSON to stdout; on failure {\"error\": {\"kind\", \"message\"}}.
Exit codes: 0 ok, 1 usage, 2 I/O (incl. encode, unsupported output format, read-only
folder, name taken, export output taken or not empty, no ffmpeg), 3 decode (incl. unsupported input, invalid edits
JSON, crop outside the image, animated or 16-bit image, editing a video), 4 export failed for some photos (see the report).";

#[derive(Parser)]
#[command(name = "pcr", version, about = "Photo Cruiser command line", after_help = AFTER_HELP)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// List the photos of a folder in display order, with 0-based indices.
    List {
        dir: PathBuf,
        /// Also read format, size and orientation of each entry (errors are per entry).
        #[arg(long)]
        probe: bool,
        /// Only the starred photos (XMP rating 1 or more); indices stay those of the whole folder.
        #[arg(long)]
        starred: bool,
        #[arg(long)]
        json: bool,
    },
    /// Format, displayed size, EXIF orientation and full decode time of a photo, and the
    /// fields of the app's info panel (camera, exposure, date taken, ...).
    Info {
        file: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Render a photo with edits to PNG or JPEG (chosen by the output extension). Starts
    /// from the original (the backup, if the photo was saved) with the photo's own edits.
    Render {
        file: PathBuf,
        /// Edit stack JSON (`{"version": 1, "ops": [...]}`), instead of the photo's own edits.
        #[arg(long, conflicts_with = "no_edits")]
        edits: Option<PathBuf>,
        /// Ignore the photo's own edits.
        #[arg(long)]
        no_edits: bool,
        /// Crop `x,y,w,h` in source pixels, appended after the edits. Clamped to the
        /// image; a crop fully outside it is an `empty_crop` error.
        #[arg(long, value_parser = parse_crop)]
        crop: Option<Rect>,
        /// A one-slider tool `TOOL[=VALUE]` (e.g. `exposure=0.5`), set after the edits and
        /// `--crop`. Without a value: the value the app opens the tool at (auto, measured
        /// on the cropped photo). Repeatable. Tools: straighten (turn by degrees, clockwise
        /// positive, -45..45, empty corners cut off; opens at the angle that levels the
        /// photo's lines, measured on the whole photo; the crop is a part of the straightened
        /// photo), levels (auto levels strength, 0..2,
        /// opens at 0.5), warmth (+ warmer / − cooler, 1 = 100 mired, -2..2, opens at grey-world
        /// white balance), dehaze (remove haze, 0..1, opens at 0.2), exposure (EV, -2..2),
        /// shadows_highlights (lift shadows, pull back highlights, 0..1, opens at 0.22),
        /// local_contrast (bring out detail, 1..2 = 100..200%, 1 changes nothing, opens at
        /// 1.25), contrast (S-curve, 1..2, 1 changes nothing, opens at 1.2), colour (×
        /// darktable's "basic colorfulness: standard", 0..2, opens at 1), sharpen (unsharp
        /// mask amount, 0..1, opens at 0.5), vignette (− darker / + brighter corners of the
        /// cropped frame, -1..1, opens at -0.5).
        #[arg(long, value_name = "TOOL[=VALUE]", value_parser = parse_adjust)]
        adjust: Vec<(Tool, Option<f32>)>,
        /// Downscale the result so its longer side is at most N.
        #[arg(long, value_name = "N", value_parser = clap::value_parser!(u32).range(1..))]
        max_side: Option<u32>,
        #[arg(short, long)]
        output: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Export photos and folders with their edits applied, as archive JPEGs (mozjpeg,
    /// quality 92, longest side at most 4032 px) with EXIF, colour profile, star and file time
    /// kept. Edited photos render once from their original. Unedited JPEGs within the size
    /// limit are copied unless re-encoding makes them at least 20 % smaller. `-o` is a file
    /// for exactly one photo and an output ending in `.jpg`, `.jpeg` or `.png` (it must not
    /// exist); otherwise a folder, created if missing, empty if it exists. One folder goes
    /// straight into it with its sub-folders; with several inputs each folder becomes
    /// `OUT/<folder name>/` and each photo goes into `OUT/`. Hidden folders are skipped.
    Export {
        /// Photos and folders.
        #[arg(required = true, value_name = "INPUT")]
        inputs: Vec<PathBuf>,
        /// The output file or folder.
        #[arg(short, long, value_name = "OUT")]
        output: PathBuf,
        /// Only starred photos, also the ones named directly.
        #[arg(long)]
        starred: bool,
        /// Leave the star out of the exported photos (rating 0); the photos keep theirs.
        #[arg(long)]
        no_star: bool,
        /// JPEG quality 1-100 (default: the archive preset, 92).
        #[arg(long, value_parser = clap::value_parser!(u8).range(1..=100))]
        quality: Option<u8>,
        /// Scale photos down to this longer side; 0 keeps every photo's size.
        #[arg(long, value_name = "N", default_value_t = export_batch::MAX_SIDE)]
        max_side: u32,
        /// Edit stack JSON, instead of the photo's own edits. Only with exactly one photo.
        #[arg(long, conflicts_with = "no_edits")]
        edits: Option<PathBuf>,
        /// Ignore the photos' own edits: export their originals.
        #[arg(long)]
        no_edits: bool,
        #[arg(long)]
        json: bool,
    },
    /// A photo's edits: the current stack, the saved one, dirty, and the backup.
    Edits {
        file: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Render the photo's edits (or `--edits`, which become its edits) into the photo file.
    /// The original is kept in `.photo-cruiser/originals/`.
    Save {
        file: PathBuf,
        #[arg(long)]
        edits: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Restore the original photo and drop its edits.
    Revert {
        file: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Star photos (XMP `xmp:Rating` 1), reject them with `--reject` (rating -1: exporting
    /// their folder leaves them out), or clear either with `--off` (rating 0). JPEG and
    /// WebP get it in the file (only the XMP packet changes), other formats in a
    /// `<photo>.xmp` sidecar.
    Star {
        #[arg(required = true)]
        files: Vec<PathBuf>,
        #[arg(long, conflicts_with = "reject")]
        off: bool,
        #[arg(long)]
        reject: bool,
        #[arg(long)]
        json: bool,
    },
    /// The bucket: photos and videos picked from any folders (`\` in the app), kept in
    /// `$XDG_STATE_HOME/photo-cruiser/bucket.json` (else `~/.local/state/…`), shared with
    /// the app. Without a subcommand: list it, in the order added.
    Bucket {
        #[command(subcommand)]
        action: Option<BucketCmd>,
        #[arg(long, global = true)]
        json: bool,
    },
    /// Launch the GUI (`photo-cruiser` next to this binary); further args are passed through.
    App {
        dir: PathBuf,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Print a Claude Code skill (SKILL.md) that teaches an agent to use pcr: the files,
    /// the edits format and every command.
    Skill {
        /// Write `<DIR>/SKILL.md` instead (e.g. `~/.claude/skills/pcr`), creating DIR.
        #[arg(short, long, value_name = "DIR")]
        output: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum BucketCmd {
    /// Put files into the bucket (ones in it already stay where they are).
    Add {
        #[arg(required = true)]
        files: Vec<PathBuf>,
    },
    /// Take files out of the bucket (the files stay).
    Remove {
        #[arg(required = true)]
        files: Vec<PathBuf>,
    },
    /// Copy every file in the bucket into a folder (created if missing): byte for byte,
    /// with the file time and a star sidecar. Never overwrites: a file already there with
    /// the same content is skipped, another of the same name gets ` (2)`. Exit code 4 if
    /// some failed (the others are copied).
    Copy {
        #[arg(short, long, value_name = "DIR")]
        output: PathBuf,
    },
    /// Take everything out of the bucket (the files stay).
    Empty,
}

/// A failure with its exit code and machine-readable kind.
#[derive(Debug)]
struct Fail {
    code: u8,
    kind: &'static str,
    message: String,
}

impl Fail {
    fn new(code: u8, kind: &'static str, message: impl ToString) -> Self {
        Fail { code, kind, message: message.to_string().trim().to_string() }
    }
}

impl From<Error> for Fail {
    fn from(e: Error) -> Self {
        let code = match e {
            Error::Io { .. }
            | Error::Encode { .. }
            | Error::UnsupportedOutput { .. }
            | Error::ReadOnly { .. }
            | Error::NameTaken { .. }
            | Error::NoFfmpeg { .. }
            | Error::NotEmpty { .. } => 2,
            Error::Unsupported { .. }
            | Error::Decode { .. }
            | Error::Edits(_)
            | Error::EmptyCrop(_)
            | Error::Animated { .. }
            | Error::Video { .. }
            | Error::HighBitDepth { .. }
            | Error::StaleEdits { .. } => 3,
        };
        Fail::new(code, e.kind(), e)
    }
}

fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(e) if !e.use_stderr() => {
            // --help / --version
            let _ = e.print();
            return ExitCode::SUCCESS;
        }
        Err(e) => {
            let _ = e.print();
            if std::env::args().any(|a| a == "--json") {
                let text = e.to_string();
                let msg = text.lines().next().unwrap_or_default().trim_start_matches("error: ");
                print_json(&error_json(&Fail::new(1, "usage", msg)));
            }
            return ExitCode::from(1);
        }
    };
    let json = match &cli.cmd {
        Cmd::List { json, .. }
        | Cmd::Info { json, .. }
        | Cmd::Star { json, .. }
        | Cmd::Render { json, .. }
        | Cmd::Export { json, .. }
        | Cmd::Edits { json, .. }
        | Cmd::Save { json, .. }
        | Cmd::Revert { json, .. }
        | Cmd::Skill { json, .. }
        | Cmd::Bucket { json, .. } => *json,
        Cmd::App { .. } => false,
    };
    match run(cli.cmd) {
        Ok(code) => code,
        Err(f) => {
            eprintln!("pcr: {}", f.message);
            if json {
                print_json(&error_json(&f));
            }
            ExitCode::from(f.code)
        }
    }
}

fn run(cmd: Cmd) -> Result<ExitCode, Fail> {
    match cmd {
        Cmd::List { dir, probe, starred, json } => list(&dir, probe, starred, json)?,
        Cmd::Star { files, off, reject, json } => star(
            &files,
            if reject {
                -1
            } else if off {
                0
            } else {
                1
            },
            json,
        )?,
        Cmd::Info { file, json } => info(&file, json)?,
        Cmd::Render { file, edits, no_edits, crop, adjust, max_side, output, json } => {
            let mut stack = stack_for(&file, edits.as_deref(), no_edits)?;
            if let Some(r) = crop {
                stack.ops.push(Op::Crop(r));
            }
            write_rendered(&file, &stack, &adjust, max_side, &output, 90, json)?
        }
        Cmd::Export { inputs, output, starred, no_star, quality, max_side, edits, no_edits, json } => {
            let edits = match (edits, no_edits) {
                (Some(path), _) => match &inputs[..] {
                    [photo] if !photo.is_dir() => export_batch::Edits::Stack(read_edits(&path)?),
                    _ => return Err(Fail::new(1, "usage", "--edits needs exactly one photo as input")),
                },
                (None, true) => export_batch::Edits::None,
                (None, false) => export_batch::Edits::Own,
            };
            let defaults = export_batch::Options::default();
            let opts = export_batch::Options {
                starred,
                no_star,
                quality: quality.unwrap_or(defaults.quality),
                max_side: (max_side > 0).then_some(max_side),
                edits,
                ..defaults
            };
            return export(&inputs, &output, &opts, json);
        }
        Cmd::Edits { file, json } => show_edits(&file, json)?,
        Cmd::Save { file, edits, json } => {
            let stack = match edits {
                Some(path) => {
                    let stack = read_edits(&path)?;
                    store::store_stack(&file, &stack)?;
                    stack
                }
                None => load_edits(&file)?.map(|e| e.stack).unwrap_or_default(),
            };
            print_report(&store::save(&file, &stack)?, json);
        }
        Cmd::Revert { file, json } => print_report(&store::revert(&file)?, json),
        Cmd::App { dir, args } => return app(&dir, &args),
        Cmd::Bucket { action, json } => return bucket_cmd(action, json),
        Cmd::Skill { output, json } => write_skill(output.as_deref(), json)?,
    }
    Ok(ExitCode::SUCCESS)
}

#[derive(Serialize)]
struct ListJson<'a> {
    folder: &'a Path,
    count: usize,
    entries: &'a [ListEntry<'a>],
}

/// One `list` entry; `probe` fields are flattened in when `--probe` is given.
#[derive(Serialize)]
struct ListEntry<'a> {
    index: usize,
    name: &'a str,
    path: &'a Path,
    /// What the folder is ordered by: when it was taken, else the time in its name.
    taken: Option<String>,
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    probe: Option<ProbeResult>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum ProbeResult {
    Ok(Probe),
    Err { error: ErrorJson },
}

#[derive(Serialize)]
struct ErrorJson {
    kind: &'static str,
    message: String,
}

#[derive(Serialize)]
struct InfoJson<'a> {
    path: &'a Path,
    #[serde(flatten)]
    probe: Probe,
    /// XMP rating: 0 none, 1-5 stars, -1 rejected.
    rating: i8,
    star: bool,
    rejected: bool,
    decode_ms: f64,
    fields: Vec<Field>,
}

fn list(dir: &Path, probe: bool, starred: bool, json: bool) -> Result<(), Fail> {
    let mut folder = Folder::open(dir)?;
    // The app's order: by the time taken. One read of each file for its time and rating.
    let read: HashMap<PathBuf, (Option<i8>, Option<u64>)> = folder
        .entries
        .iter()
        .map(|e| {
            let (rating, taken) = match rating::read_with_taken(&e.path) {
                Ok((r, t)) => (Some(r), t),
                Err(_) => (None, taken::read(&e.path)),
            };
            (e.path.clone(), (rating, taken))
        })
        .collect();
    catalog::sort_by_taken(&mut folder.entries, |e| read[&e.path].1);
    let now = taken::now();
    let entries: Vec<ListEntry> = folder
        .entries
        .iter()
        .enumerate()
        .filter(|(_, e)| !starred || read[&e.path].0.is_some_and(rating::is_starred))
        .map(|(index, e)| ListEntry {
            index,
            name: &e.name,
            path: &e.path,
            taken: taken::checked(&e.name, read[&e.path].1, now).map(taken::format),
            probe: probe.then(|| match photo_cruiser_core::probe(&e.path) {
                Ok(p) => ProbeResult::Ok(p),
                Err(err) => {
                    ProbeResult::Err { error: ErrorJson { kind: err.kind(), message: err.to_string() } }
                }
            }),
        })
        .collect();
    if json {
        print_json(&ListJson { folder: &folder.path, count: entries.len(), entries: &entries });
        return Ok(());
    }
    for e in &entries {
        match &e.probe {
            None => println!("{}\t{}", e.index, e.name),
            Some(ProbeResult::Ok(p)) => println!(
                "{}\t{}\t{}\t{}x{}\torientation {}",
                e.index, e.name, p.format, p.width, p.height, p.orientation
            ),
            Some(ProbeResult::Err { error }) => println!("{}\t{}\terror: {}", e.index, e.name, error.message),
        }
    }
    Ok(())
}

fn info(file: &Path, json: bool) -> Result<(), Fail> {
    let probe = photo_cruiser_core::probe(file)?;
    let t = Instant::now();
    photo_cruiser_core::decode(file)?;
    let decode_ms = (t.elapsed().as_secs_f64() * 1e5).round() / 100.0;
    let fields = photo_cruiser_core::info::fields(file)?;
    let rating = rating::read(file)?;
    let star = rating::is_starred(rating);
    let rejected = rating::is_rejected(rating);
    if json {
        print_json(&InfoJson { path: file, probe, rating, star, rejected, decode_ms, fields });
    } else {
        println!("path: {}", file.display());
        println!("format: {}", probe.format);
        println!("size: {}x{}", probe.width, probe.height);
        println!("orientation: {}", probe.orientation);
        println!("star: {star} (rating {rating})");
        println!("rejected: {rejected}");
        println!("decode: {decode_ms} ms");
        for f in &fields {
            println!("{}: {}", f.label.to_lowercase(), f.value);
        }
    }
    Ok(())
}

fn write_rendered(
    file: &Path,
    edits: &EditStack,
    adjust: &[(Tool, Option<f32>)],
    max_side: Option<u32>,
    output: &Path,
    quality: u8,
    json: bool,
) -> Result<(), Fail> {
    // Check the output extension before the (possibly slow) decode.
    let format = OutFormat::from_path(output, quality)?;
    let src = photo_cruiser_core::decode(&store::original(file))?;
    let mut edits = edits.clone();
    for (tool, value) in adjust {
        let value = match value {
            Some(v) => *v,
            None => adjust::opening(&src, &edits, *tool)?,
        };
        edits.set_adjust(*tool, Some(value));
    }
    let img = render::render(&src, &edits, RenderOpts { max_side })?;
    // EXIF and the colour profile go along, made upright.
    let original = store::original(file);
    let meta = export::saved_metadata(&original, img.width(), img.height())?;
    let encoding = match format {
        // The original's colour resolution: 4:2:2 stays 4:2:2, a PNG gets 4:4:4.
        OutFormat::Jpeg { quality } => export::Encoding::Archive {
            quality,
            sampling: photo_cruiser_core::decode::chroma_sampling(&original)?,
        },
        OutFormat::Png => export::Encoding::Png,
    };
    export::write(&img, output, &encoding, &meta)?;
    let (width, height) = img.dimensions();
    if json {
        print_json(&RenderJson { path: output, width, height, ops: &edits.ops });
    } else {
        println!("{} {width}x{height}", output.display());
    }
    Ok(())
}

#[derive(Serialize)]
struct RenderJson<'a> {
    path: &'a Path,
    width: u32,
    height: u32,
    /// The edits rendered (with `--crop` and `--adjust` values filled in).
    ops: &'a [Op],
}

fn read_edits(path: &Path) -> Result<EditStack, Fail> {
    Ok(EditStack::load(path)?)
}

/// The photo's sidecar. Stale edits (the photo changed elsewhere) are a warning.
fn load_edits(file: &Path) -> Result<Option<PhotoEdits>, Fail> {
    match store::load(file) {
        Err(e @ Error::StaleEdits { .. }) => {
            eprintln!("pcr: warning: {e}");
            Ok(None)
        }
        res => Ok(res?),
    }
}

/// `--edits`, else (unless `--no-edits`) the photo's own.
fn stack_for(file: &Path, edits: Option<&Path>, no_edits: bool) -> Result<EditStack, Fail> {
    match edits {
        Some(path) => read_edits(path),
        None if no_edits => Ok(EditStack::default()),
        None => Ok(load_edits(file)?.map(|e| e.stack).unwrap_or_default()),
    }
}

#[derive(Serialize)]
struct EditsJson<'a> {
    path: &'a Path,
    ops: &'a [Op],
    /// `null` if never saved.
    saved: Option<&'a [Op]>,
    dirty: bool,
    backup: Option<PathBuf>,
}

fn show_edits(file: &Path, json: bool) -> Result<(), Fail> {
    if !file.is_file() {
        return Err(Error::io(file, std::io::ErrorKind::NotFound.into()).into());
    }
    let edits = load_edits(file)?.unwrap_or_default();
    let out = EditsJson {
        path: file,
        ops: &edits.stack.ops,
        saved: edits.saved.as_ref().map(|s| s.ops.as_slice()),
        dirty: edits.dirty(),
        backup: store::backup(file),
    };
    if json {
        print_json(&out);
        return Ok(());
    }
    let ops = |ops: &[Op]| serde_json::to_string(ops).expect("ops serialise");
    println!("ops: {}", ops(out.ops));
    println!("saved: {}", out.saved.map_or("never".into(), ops));
    println!("dirty: {}", out.dirty);
    println!("backup: {}", out.backup.map_or("none".into(), |b| b.display().to_string()));
    Ok(())
}

#[derive(Serialize)]
struct StarJson<'a> {
    path: &'a Path,
    star: bool,
    rejected: bool,
    /// XMP rating written: 1 starred, 0 neither, -1 rejected.
    rating: i8,
    /// Written (false: it had that rating already).
    changed: bool,
}

/// Give each file `rating` (1 star, 0 none, -1 rejected); stops at the first failure.
fn star(files: &[PathBuf], rating: i8, json: bool) -> Result<(), Fail> {
    let mut out = Vec::new();
    for path in files {
        let changed = rating::set(path, rating)?;
        if !json {
            let what = match rating {
                1 => "starred",
                -1 => "rejected",
                _ => "cleared",
            };
            println!("{} {}", path.display(), if changed { what } else { "unchanged" });
        }
        let (star, rejected) = (rating::is_starred(rating), rating::is_rejected(rating));
        out.push(StarJson { path, star, rejected, rating, changed });
    }
    if json {
        print_json(&json!({ "photos": out }));
    }
    Ok(())
}

fn bucket_cmd(action: Option<BucketCmd>, json: bool) -> Result<ExitCode, Fail> {
    let file = bucket::default_file().ok_or_else(|| Fail::new(2, "io", "no home folder for the bucket"))?;
    let mut b = Bucket::load(&file)?;
    let full = |p: &Path| p.canonicalize().map_err(|e| Fail::from(Error::io(p, e)));
    let mut code = ExitCode::SUCCESS;
    match action {
        None => {}
        Some(BucketCmd::Add { files }) => {
            for f in &files {
                let f = full(f)?;
                if !b.contains(&f) {
                    b.toggle(&f);
                }
            }
            b.save(&file)?;
        }
        Some(BucketCmd::Remove { files }) => {
            for f in &files {
                let f = f.canonicalize().unwrap_or_else(|_| f.clone());
                if b.contains(&f) {
                    b.toggle(&f);
                }
            }
            b.save(&file)?;
        }
        Some(BucketCmd::Empty) => {
            b = Bucket::default();
            b.save(&file)?;
        }
        Some(BucketCmd::Copy { output }) => {
            let r = bucket::copy(&b.paths, &output)?;
            for (p, e) in &r.failed {
                eprintln!("pcr: cannot copy {}: {e}", p.display());
            }
            if !r.failed.is_empty() {
                code = ExitCode::from(4);
            }
            if json {
                print_json(&r);
            } else {
                println!(
                    "copied {} to {}, {} there already, {} failed",
                    r.copied.len(),
                    output.display(),
                    r.present.len(),
                    r.failed.len()
                );
            }
            return Ok(code);
        }
    }
    if json {
        print_json(&json!({ "file": file, "count": b.len(), "paths": b.paths }));
    } else {
        for p in &b.paths {
            println!("{}", p.display());
        }
    }
    Ok(code)
}

fn print_report(r: &store::SaveReport, json: bool) {
    if json {
        print_json(r);
    } else if r.action == "saved" {
        println!(
            "{} {}x{} {} ({}, {} bytes)",
            r.path.display(),
            r.width,
            r.height,
            r.format,
            r.quality,
            r.bytes
        );
    } else {
        println!("{} {}", r.path.display(), r.action);
    }
}

/// Run the GUI binary that sits next to `pcr`, forwarding args and exit code.
fn app(dir: &Path, args: &[String]) -> Result<ExitCode, Fail> {
    let exe = std::env::current_exe().map_err(|e| Fail::new(2, "io", e))?;
    let gui = exe.with_file_name(format!("photo-cruiser{}", std::env::consts::EXE_SUFFIX));
    if !gui.is_file() {
        return Err(Fail::new(
            2,
            "io",
            format!("{} not found; build it with `cargo build -p photo-cruiser-app`", gui.display()),
        ));
    }
    let status = std::process::Command::new(&gui)
        .arg(dir)
        .args(args)
        .status()
        .map_err(|e| Fail::new(2, "io", format!("{}: {e}", gui.display())))?;
    Ok(ExitCode::from(status.code().map_or(1, |c| c.clamp(0, 255) as u8)))
}

fn write_skill(dir: Option<&Path>, json: bool) -> Result<(), Fail> {
    let text = skill::markdown(&mut Cli::command());
    let Some(dir) = dir else {
        if json {
            print_json(&json!({"skill": text}));
        } else {
            print!("{text}");
        }
        return Ok(());
    };
    let path = dir.join("SKILL.md");
    std::fs::create_dir_all(dir)
        .and_then(|()| std::fs::write(&path, &text))
        .map_err(|e| Fail::from(Error::io(&path, e)))?;
    if json {
        print_json(&json!({"path": path, "bytes": text.len()}));
    } else {
        println!("{}", path.display());
    }
    Ok(())
}

/// `x,y,w,h` in source pixels; `w` and `h` must be positive.
fn parse_crop(s: &str) -> Result<Rect, String> {
    let v: Vec<f32> =
        s.split(',').map(|p| p.trim().parse::<f32>()).collect::<Result<_, _>>().map_err(|e| e.to_string())?;
    match v[..] {
        [x, y, w, h] if v.iter().all(|n| n.is_finite()) && w > 0.0 && h > 0.0 => Ok(Rect::new(x, y, w, h)),
        _ => Err("expected x,y,w,h with w,h > 0".into()),
    }
}

/// `exposure` or `exposure=0.5`.
fn parse_adjust(s: &str) -> Result<(Tool, Option<f32>), String> {
    let (name, value) = match s.split_once('=') {
        Some((n, v)) => (n, Some(v.trim().parse::<f32>().map_err(|e| format!("{v:?}: {e}"))?)),
        None => (s, None),
    };
    match value {
        Some(v) if !v.is_finite() => Err(format!("{v}: not a number")),
        _ => Ok((name.trim().parse()?, value)),
    }
}

fn export(
    inputs: &[PathBuf],
    output: &Path,
    opts: &export_batch::Options,
    json: bool,
) -> Result<ExitCode, Fail> {
    // Own edits changed by another program are ignored, with the warning other commands give.
    if let (export_batch::Edits::Own, [photo]) = (&opts.edits, inputs)
        && photo.is_file()
    {
        load_edits(photo)?;
    }
    let r = export_batch::export(inputs, output, opts)?;
    if json {
        print_json(&r);
    } else {
        for f in &r.files {
            match &f.error {
                Some(e) => println!("failed\t{}\t{}", f.source.display(), e.message),
                None => println!(
                    "{}\t{}\t{}x{} {}\t{} bytes\t{}",
                    f.action,
                    f.output.display(),
                    f.width,
                    f.height,
                    f.sampling,
                    f.bytes,
                    f.reason
                ),
            }
        }
        let mb = |b: u64| b as f64 / 1e6;
        println!(
            "{} photos: {} encoded, {} copied, {} failed; {:.1} MB -> {:.1} MB in {:.1} s",
            r.count,
            r.encoded,
            r.copied,
            r.failed,
            mb(r.source_bytes),
            mb(r.bytes),
            r.ms / 1000.0
        );
        if !r.rejected.is_empty() {
            let n = r.rejected.len();
            println!("{n} rejected photo{} left out", if n == 1 { "" } else { "s" });
        }
    }
    if !r.unreadable.is_empty() {
        eprintln!("pcr: warning: {}", unreadable_summary(&r.unreadable));
    }
    if r.failed > 0 {
        eprintln!("pcr: {} of {} photos failed", r.failed, r.count);
        return Ok(ExitCode::from(4));
    }
    Ok(ExitCode::SUCCESS)
}

/// `3 files not exported, pcr can't read them: 2 .mov, 1 .tif`, most common first.
fn unreadable_summary(files: &[PathBuf]) -> String {
    let mut by_ext: Vec<(String, usize)> = Vec::new();
    for f in files {
        let name = f.file_name().unwrap_or_default().to_string_lossy();
        let ext = catalog::extension(&name).map_or("no extension".to_string(), |e| format!(".{e}"));
        match by_ext.iter_mut().find(|(e, _)| *e == ext) {
            Some((_, n)) => *n += 1,
            None => by_ext.push((ext, 1)),
        }
    }
    by_ext.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let kinds: Vec<String> = by_ext.iter().map(|(e, n)| format!("{n} {e}")).collect();
    let noun = if files.len() == 1 { "file" } else { "files" };
    format!("{} {noun} not exported, pcr can't read them: {}", files.len(), kinds.join(", "))
}

fn error_json(f: &Fail) -> Value {
    json!({"error": ErrorJson { kind: f.kind, message: f.message.clone() }})
}

fn print_json(v: &impl Serialize) {
    println!("{}", serde_json::to_string_pretty(v).expect("JSON value serialises"));
}
