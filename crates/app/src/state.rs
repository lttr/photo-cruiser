//! The app model: folder, index, loader, what is on screen, crop, mode, grid or single
//! photo view. Plain data +
//! [`Action`] handling, no iced runtime, so it can be driven directly in tests (decode
//! synchronously with [`decode_job`] and feed results to [`State::finish`]).
//!
//! Switching never blanks the image area: until the new photo is decoded, its embedded
//! preview is shown, or else the previous photo stays. Each change of the shown image
//! cross-fades over [`State::transition`], except while the user is flipping through
//! quickly (a held arrow key), where fades would only add lag.
//!
//! Opening a folder shows the grid of all its photos; the grid's selection is the current
//! index, so the photo view opens on it and returns to it. Thumbnails load only while the
//! grid shows, visible ones first. The justified layout also needs every photo's size:
//! those are probed (headers only) in the background, the layout settling as they come.
//!
//! Edits: each photo shows `render(original, stack)`. A crop drawn in crop mode is a
//! draft until applied (Enter, Apply, or leaving the photo). Crop mode shows the whole
//! original, turned like the photo: the selection is on the turned original, the stack's
//! crop on the original itself. Every change of a stack is
//! written to the photo's sidecar, and leaving a dirty photo saves it; both run on one
//! background worker, in order ([`State::next_io`]). No prompts: quitting waits for the
//! saves.

use crate::action::Action;
use crate::grid;
use crate::menu;
use crate::palette::{self, Palette};
use iced::widget::image::Handle;
use image::RgbaImage;
use photo_cruiser_core::adjust::{self, Tool};
use photo_cruiser_core::bucket::{self, Bucket, CopyReport};
use photo_cruiser_core::catalog;
use photo_cruiser_core::crop::{Aspect, CropTool, MouseKind};
use photo_cruiser_core::geom::PixelRect;
use photo_cruiser_core::info::{Field, Histogram};
use photo_cruiser_core::levels;
use photo_cruiser_core::loader::{Job, Kind, Loader, SizeJob, Sizes, ThumbJob, Thumbs};
use photo_cruiser_core::rating;
use photo_cruiser_core::source::{self, Priority};
use photo_cruiser_core::store::{self, PhotoEdits, SaveReport};
use photo_cruiser_core::taken;
use photo_cruiser_core::tree::{self, Dir, Target, Tree};
use photo_cruiser_core::video::duration_text;
use photo_cruiser_core::zoom::{self, Zoom};
use photo_cruiser_core::{EditStack, Entry, Error, Folder, History, Op, Point, Rect, Size};
use serde::Serialize;
use std::collections::{HashMap, VecDeque};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Longest side of the displayed (GPU) image. Real GPUs take 8192+; 4096 keeps uploads
/// small. Crop coordinates are unaffected (always source pixels).
pub const DEFAULT_MAX_SIDE: u32 = 4096;

/// Default cross-fade between shown images. Short enough not to feel like lag.
pub const DEFAULT_TRANSITION: Duration = Duration::from_millis(120);

/// Selections closer together than this count as flipping through (no fades).
const RAPID: Duration = Duration::from_millis(200);

/// A decoded image ready for display.
#[derive(Clone, Debug)]
pub struct Picture {
    pub handle: Handle,
    /// Full-resolution size of what is shown (after orientation and crop), in source pixels.
    pub source: (u32, u32),
    /// The decoded pixels per source pixel (below 1: downscaled for the screen), whatever
    /// the geometry; what radii in pixels are scaled by.
    pub scale: f32,
    /// The image before its adjustments, if it has any (else the handle's pixels are).
    pub base: Option<Arc<RgbaImage>>,
    /// The handle's pixels halved again and again, largest first ([`levels`]).
    pub smaller: Arc<[Handle]>,
}

impl Picture {
    /// `d` as decoded, without edits.
    fn unedited(d: photo_cruiser_core::Decoded) -> Picture {
        let (w, h) = d.image.dimensions();
        Picture {
            source: d.source_size(),
            scale: d.pixel_scale(),
            handle: Handle::from_rgba(w, h, d.image.into_raw()),
            base: None,
            smaller: Arc::new([]),
        }
    }

    pub fn source_size(&self) -> Size {
        self.source.into()
    }

    /// The pixels with the geometry applied but no adjustments.
    pub fn unadjusted(&self) -> Option<RgbaImage> {
        if let Some(base) = &self.base {
            return Some((**base).clone());
        }
        match &self.handle {
            Handle::Rgba { width, height, pixels, .. } => {
                RgbaImage::from_raw(*width, *height, pixels.to_vec())
            }
            _ => None,
        }
    }
}

pub type Loaded = Result<Picture, String>;

/// A decode failure for the UI: the reason in plain words. The full error, with the path
/// and the decoder's message, goes to stderr.
fn failed(e: Error) -> String {
    eprintln!("photo-cruiser: {}", e.to_string().trim_end());
    e.reason()
}

/// `img` halved again and again, as handles (see [`photo_cruiser_core::levels`]).
fn smaller(img: &RgbaImage) -> Arc<[Handle]> {
    levels::halvings(img)
        .into_iter()
        .map(|l| {
            let (w, h) = l.dimensions();
            Handle::from_rgba(w, h, l.into_raw())
        })
        .collect()
}

/// The handle to draw an image `w` physical pixels wide: the smallest of `full` and its
/// `smaller` copies that is at least that wide (so the GPU shrinks it at most 2:1).
pub fn pick<'a>(full: &'a Handle, smaller: &'a [Handle], w: f32) -> &'a Handle {
    let width = |h: &Handle| match h {
        Handle::Rgba { width, .. } => *width as f32,
        _ => 0.0,
    };
    smaller.iter().rev().find(|h| width(h) >= w).unwrap_or(full)
}

/// Decode a photo's original file (its backup, once saved) for showing it without its
/// colour edits, at most `side` px. The geometry (crop, turn, straighten) stays, so the
/// colours compare at a glance.
#[derive(Clone, Debug, PartialEq)]
pub struct OriginalJob {
    pub index: usize,
    pub path: PathBuf,
    pub side: u32,
    pub geometry: EditStack,
}

/// Run an [`OriginalJob`] (blocking).
pub fn original_job(job: &OriginalJob) -> Loaded {
    let d = photo_cruiser_core::decode::decode_max_side(&job.path, Some(job.side)).map_err(failed)?;
    if job.geometry.is_empty() {
        return Ok(Picture::unedited(d));
    }
    let img = photo_cruiser_core::render::render(&d, &job.geometry, Default::default()).map_err(failed)?;
    let (w, h) = img.dimensions();
    Ok(Picture {
        source: d.source_size(),
        scale: d.pixel_scale(),
        handle: Handle::from_rgba(w, h, img.into_raw()),
        base: None,
        smaller: Arc::new([]),
    })
}

/// The current photo's original, without its colour edits (what holding `O` shows).
#[derive(Clone, Debug)]
struct Original {
    job: OriginalJob,
    /// `None` while it decodes.
    image: Option<Loaded>,
}

/// A loader job: the photo (or its original, for a full decode) and the edits to render.
#[derive(Clone, Debug)]
pub struct LoadJob {
    pub job: Job,
    pub path: PathBuf,
    pub stack: EditStack,
}

/// Run a loader job (blocking): decode, then render the edits. Errors become strings for
/// the UI; a preview job for a photo without an embedded preview, or with edits (the
/// preview would show it unedited), is an `Err` too (never shown).
pub fn decode_job(load: &LoadJob, max_side: u32) -> Loaded {
    // The photo on screen (or next to it): its file is read before any other on gvfs.
    source::with_priority(Priority::High, || decode_job_now(load, max_side))
}

fn decode_job_now(load: &LoadJob, max_side: u32) -> Loaded {
    let msg = failed;
    let d = match load.job.kind {
        Kind::Full => photo_cruiser_core::decode::decode_max_side(&load.path, Some(max_side)).map_err(msg)?,
        Kind::Preview if !load.stack.is_empty() => return Err("edited: no preview".into()),
        Kind::Preview => {
            photo_cruiser_core::embedded_preview(&load.path).map_err(msg)?.ok_or("no embedded preview")?
        }
    };
    let full = d.source_size();
    let (w, h) = match load.stack.crop().and_then(|r| r.to_pixels(full)) {
        Some(px) => (px.w, px.h),
        None => full,
    };
    let source = if load.stack.rotation() % 2 == 1 { (h, w) } else { (w, h) };
    let geometry = load.stack.geometry();
    let scale = d.pixel_scale();
    let img = match geometry.is_empty() {
        true => d.image,
        false => photo_cruiser_core::render::render(&d, &geometry, Default::default()).map_err(msg)?,
    };
    // Same as rendering the whole stack, keeping the image before the adjustments.
    // Straightening is geometry, done above.
    let (img, base) = match load.stack.has_tones() {
        false => (img, None),
        true => {
            let mut adjusted = img.clone();
            adjust::apply_all(&mut adjusted, &load.stack, scale);
            (adjusted, Some(Arc::new(img)))
        }
    };
    let (w, h) = img.dimensions();
    let smaller = smaller(&img);
    Ok(Picture { source, scale, handle: Handle::from_rgba(w, h, img.into_raw()), base, smaller })
}

/// The edits of one photo this session: the sidecar's content and the undo history.
#[derive(Clone, Debug, Default)]
pub struct PhotoState {
    pub edits: PhotoEdits,
    pub history: History,
}

/// Background file work, one at a time and in order. The stack is read when the job
/// starts, so a photo queued twice is written once, with its latest edits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Queued {
    /// Write the photo's stack to its sidecar.
    Store(PathBuf),
    /// Save the photo (render its edits into the file).
    Save(PathBuf),
    /// Write the photo's star ([`State::ratings`]) into its file or XMP sidecar.
    Star(PathBuf),
    /// Copy the bucket's files into this folder ([`Action::CopyBucket`]), after the saves
    /// queued before it.
    CopyBucket(PathBuf),
}

/// A started [`Queued`] job.
#[derive(Clone, Debug)]
pub enum Io {
    Store(PathBuf, EditStack),
    Save(PathBuf, EditStack),
    Star(PathBuf, i8),
    /// The files, the target folder.
    CopyBucket(Vec<PathBuf>, PathBuf),
}

#[derive(Clone, Debug)]
pub enum IoDone {
    Stored(PathBuf, Result<(), String>),
    Saved(PathBuf, Result<SaveReport, String>),
    Starred(PathBuf, Result<(), String>),
    CopiedBucket(PathBuf, Result<CopyReport, String>),
}

/// Run an [`Io`] job (blocking).
pub fn io_job(io: Io) -> IoDone {
    let msg = |e: Error| e.to_string();
    match io {
        Io::Store(path, stack) => {
            let r = store::store_stack(&path, &stack).map_err(msg);
            IoDone::Stored(path, r)
        }
        Io::Save(path, stack) => {
            let r = store::save(&path, &stack).map_err(msg);
            IoDone::Saved(path, r)
        }
        Io::Star(path, r) => {
            let done = rating::set(&path, r).map(|_| ()).map_err(msg);
            IoDone::Starred(path, done)
        }
        Io::CopyBucket(paths, to) => {
            let r = bucket::copy(&paths, &to).map_err(msg);
            IoDone::CopiedBucket(to, r)
        }
    }
}

/// Photos per rating job: small, so a network share answers soon.
const RATING_CHUNK: usize = 16;

/// Read the ratings and times taken of some photos ([`State::next_rating_job`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RatingJob {
    pub generation: u64,
    pub paths: Vec<PathBuf>,
}

/// Read the ratings and times taken of a [`RatingJob`]'s photos (blocking); rating 0 for
/// unreadable ones.
pub fn rating_job(paths: &[PathBuf]) -> Vec<(i8, Option<u64>)> {
    // Like the sizes: after what shows, on gvfs.
    source::with_priority(Priority::Low, || {
        paths.iter().map(|p| rating::read_with_taken(p).unwrap_or_else(|_| (0, taken::read(p)))).collect()
    })
}

/// Decode a grid thumbnail of `path` (blocking).
/// Read a folder tree listing (off the UI thread: a share may be slow).
pub fn tree_job(target: &Target) -> Result<Vec<Dir>, String> {
    match target {
        Target::Roots => Ok(tree::roots()),
        Target::Dir(path) => tree::subdirs(path).map_err(|e| e.to_string().trim_end().to_string()),
    }
}

pub fn thumb_job(path: &Path, side: u32) -> Loaded {
    let d = photo_cruiser_core::thumbnail(path, side).map_err(failed)?;
    Ok(Picture::unedited(d))
}

/// Probe the displayed sizes of `paths` (blocking); `None` for unreadable ones.
pub fn size_job(paths: &[PathBuf]) -> Vec<Option<(u32, u32)>> {
    // Only for the grid's layout: after everything else on gvfs.
    source::with_priority(Priority::Low, || size_job_now(paths))
}

fn size_job_now(paths: &[PathBuf]) -> Vec<Option<(u32, u32)>> {
    paths.iter().map(|p| photo_cruiser_core::probe(p).ok().map(|p| (p.width, p.height))).collect()
}

/// The image area's size before the overlay has reported it (the default window minus
/// the footer).
/// Height of a row of the folder tree, and the space above its first row.
pub const TREE_ROW: f32 = 30.0;
pub const TREE_PAD: f32 = 8.0;
/// Rows `PgUp` / `PgDn` move the tree's cursor.
pub const TREE_PAGE: i32 = 10;

const DEFAULT_BODY: iced::Size = iced::Size::new(1100.0, 815.0);

/// The image in the image area. It may lag behind the current index (the previous photo
/// stays until the new one, or its preview, is decoded).
#[derive(Clone, Debug)]
pub struct Shown {
    pub index: usize,
    pub handle: Handle,
    /// [`Picture::smaller`].
    pub smaller: Arc<[Handle]>,
    /// Full decode, not an embedded preview.
    pub sharp: bool,
}

/// A cross-fade from `from` (as it was drawn; `None`: the background) to [`State::shown`].
#[derive(Clone, Debug)]
pub struct Fade {
    pub from: Option<Handle>,
    pub start: Instant,
}

/// What the image area shows, relative to the current index (in the state dump).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Display {
    /// Nothing (no image yet, an error or a message).
    None,
    /// The current photo, fully decoded.
    Sharp,
    /// The current photo's embedded preview.
    Preview,
    /// Still the previous photo; the current one is decoding.
    Previous,
}

/// What the image area shows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum View {
    /// Thumbnails of every photo in the folder; the current one is selected.
    #[default]
    Grid,
    /// The current photo, large.
    Photo,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    #[default]
    Browse,
    Crop,
}

/// The open one-slider tool ([`adjust`]). While it is open the image area shows a live
/// [`Preview`] at screen size: dragging the slider re-renders only that, never the photo.
#[derive(Clone, Debug)]
pub struct ToolPanel {
    pub tool: Tool,
    /// The photo it is open on.
    pub index: usize,
    /// The value it opened at; `None` until the photo is loaded (then it is applied).
    pub opening: Option<f32>,
    /// The stack before the tool opened (`Esc` goes back to it).
    pub before: EditStack,
    /// The slider's value while it is dragged (not in the stack yet).
    pub drag: Option<f32>,
    /// The photo at screen size, with its geometry but no adjustments: the preview's
    /// source and what the opening value was measured on (so on the cropped photo; for
    /// Straighten, see [`EditStack::geometry_for`]).
    base: Option<Arc<RgbaImage>>,
    /// `base`'s pixels per full-size pixel (the decoded photo's scale times the shrink to
    /// screen size): what radii in pixels are scaled by.
    scale: f32,
    /// The geometry `base` was made with; a change closes the tool.
    geometry: EditStack,
    /// When the preview was last rendered while dragging (for [`PREVIEW_EVERY`]).
    rendered_at: Option<Instant>,
}

impl ToolPanel {
    /// The value the slider shows.
    pub fn value(&self, stack: &EditStack) -> f32 {
        self.drag.or(stack.adjust(self.tool)).unwrap_or(self.tool.neutral())
    }
}

/// The adjusted photo at screen size, shown instead of the loaded image while a tool is
/// open, and after that until the photo is reloaded with the new edits.
#[derive(Clone, Debug)]
pub struct Preview {
    pub index: usize,
    /// What it shows (with the dragged value).
    pub stack: EditStack,
    pub handle: Handle,
}

/// While the slider is dragged, the preview is rendered at most this often; the value
/// the drag rests on (or is released at) is always rendered ([`State::tick`]).
pub const PREVIEW_EVERY: Duration = Duration::from_millis(100);

/// An image drawn under the image area's top image until that one is on the GPU.
///
/// The renderer uploads big images (over 2 MB) on a worker thread and draws nothing for
/// them until the upload is done; images not drawn in a frame are dropped from the GPU.
/// So every new image (a re-rendered preview, the reload after closing a tool) would show
/// the background for a frame or more: a blink. The image it replaces stays underneath
/// until the runtime reports the new one allocated ([`State::uploaded`]). Only for the
/// same photo with the same shape: it must cover exactly what the new image covers.
#[derive(Clone, Debug)]
struct Underlay {
    handle: Handle,
    index: usize,
    geometry: EditStack,
}

/// A video playing in the photo view ([`Action::Play`]). Plain data: the shell's player
/// (`video_player.rs`) follows it and reports back with the `Video*` feedback actions.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Playback {
    pub path: PathBuf,
    /// Playing, not paused, not ended.
    pub playing: bool,
    /// Seconds, rounded to 0.1.
    pub position: f64,
    /// Seconds; 0 until the player knows.
    pub duration: f64,
    pub muted: bool,
    /// It played to the end and stays on its last frame.
    pub ended: bool,
    /// The player has the video (until then the poster shows).
    pub ready: bool,
}

/// What the video player must do ([`Effect::Video`]).
#[derive(Clone, Debug, PartialEq)]
pub enum VideoCmd {
    /// Build a player for this video and play it from the start.
    Start(PathBuf),
    /// The same video again from the start.
    Restart,
    Pause(bool),
    /// Seconds from the start (a keyframe near it: fast).
    SeekTo(f64),
    Mute(bool),
    /// Free the player.
    Stop,
}

/// What the runtime must do after an action, beyond scheduling decodes.
#[derive(Clone, Debug, PartialEq)]
pub enum Effect {
    None,
    Quit,
    /// Put the window into (`true`) or out of full screen.
    Fullscreen(bool),
    /// Put this text on the clipboard.
    Copy(String),
    /// Open this URL or file in its default app (the web browser, the video player).
    Open(String),
    Video(VideoCmd),
}

#[derive(Debug)]
pub struct State {
    /// The folder, with the photos the filters let through ([`State::starred_only`],
    /// [`State::hide_rejected`]).
    pub folder: Option<Folder>,
    /// Every photo of the folder.
    pub all: Vec<Entry>,
    /// Show only the starred photos (`Ctrl+1`). Applied once every rating is read.
    pub starred_only: bool,
    /// `folder` holds only the starred photos: the filter is applied.
    pub filtered: bool,
    /// Leave the rejected photos out (`Ctrl+Shift+X`). Applied once every rating is read.
    pub hide_rejected: bool,
    /// `folder` holds no rejected photos: [`State::hide_rejected`] is applied.
    pub rejected_hidden: bool,
    /// The photos' ratings ([`photo_cruiser_core::rating`]) as far as they are read or set, by path.
    pub ratings: HashMap<PathBuf, i8>,
    /// Ratings of an older folder are dropped.
    ratings_generation: u64,
    /// A [`RatingJob`] is running.
    ratings_running: bool,
    /// When each photo was taken ([`taken::read`]), read with its rating, by path. The
    /// folder is put in this order once every photo's is read ([`State::sync_order`]).
    taken: HashMap<PathBuf, Option<u64>>,
    /// The times taken in the open folder as of the last visit, by name: its order until
    /// they are read again.
    taken_cached: HashMap<String, Option<u64>>,
    /// Where the times taken are kept between runs ([`taken::cache_file`]); the interactive
    /// app only.
    pub taken_cache: Option<PathBuf>,
    /// The bucket ([`photo_cruiser_core::bucket`]): photos and videos from any folders
    /// (`\`). The app loads and keeps it; script mode and tests start empty.
    pub bucket: Bucket,
    /// The bucket shows in place of a folder ([`Action::ShowBucket`]).
    pub bucket_view: bool,
    /// What showed before the bucket: the current file (or the folder when it was empty)
    /// and whether the grid showed. [`Action::CloseBucket`] goes back to it.
    bucket_from: Option<(PathBuf, bool)>,
    /// The folder could not be read.
    pub folder_error: Option<String>,
    pub index: usize,
    pub loader: Loader<Loaded>,
    pub view: View,
    pub thumbs: Thumbs<Loaded>,
    /// Photo sizes, for the justified layout.
    pub sizes: Sizes,
    /// Size of the image / grid area, as last reported by the overlay.
    pub body: Option<iced::Size>,
    /// The window's scale factor: physical pixels per view unit.
    pub scale: f32,
    /// Vertical scroll position of the grid.
    pub grid_offset: f32,
    /// A scroll position the runtime should move the grid to (taken by the app).
    pub scroll: Option<f32>,
    pub crop: CropTool,
    pub mode: Mode,
    /// Full screen: no status line. The runtime mirrors it to the window.
    pub fullscreen: bool,
    /// The menu (Open folder, Crop, Full screen) is showing.
    pub menu: bool,
    /// The focused menu item (keyboard or mouse), an index into [`menu::items`].
    pub menu_focus: Option<usize>,
    /// The keyboard shortcuts panel is showing.
    pub help: bool,
    /// The About panel is showing.
    pub about: bool,
    /// The custom aspect ratio field is showing, with this text.
    pub aspect_input: Option<String>,
    /// The command palette (`Ctrl+K`) is showing.
    pub palette: Option<Palette>,
    /// File names are shown (status line, grid labels). Off by default; remembered between runs.
    pub names: bool,
    /// How the grid arranges thumbnails. Small at first start, then remembered.
    pub layout: grid::Layout,
    /// The edits panel shows on the right (`Shift+E`). Closed at every start.
    pub edits_panel: bool,
    /// The info panel shows on the right (`I`). Closed at every start.
    pub info_panel: bool,
    /// The folder tree on the left ([`Action::ToggleTree`]): its folders, cursor.
    pub tree: Tree,
    /// The folder tree shows. Hidden at every start.
    pub tree_panel: bool,
    /// The folder tree has the keyboard.
    pub tree_focus: bool,
    /// Vertical scroll position of the tree.
    pub tree_offset: f32,
    /// A scroll position the runtime should move the tree to (taken by the app).
    pub tree_scroll: Option<f32>,
    /// The info panel's fields of the photos shown with it, by path ([`State::next_info_job`]).
    pub info: HashMap<PathBuf, Result<Vec<Field>, String>>,
    /// The photo whose fields are being read.
    info_running: Option<PathBuf>,
    /// The lightness histogram of [`State::histogram_source`], by its image id.
    histogram: Option<(iced_runtime::core::image::Id, Histogram)>,
    pub max_side: u32,
    /// Rejected actions and folder errors, oldest first.
    pub errors: Vec<String>,
    pub shown: Option<Shown>,
    pub fade: Option<Fade>,
    /// Cross-fade duration; zero disables fades.
    pub transition: Duration,
    /// The last two selections (for detecting rapid flipping).
    selected_at: [Option<Instant>; 2],
    /// `PC_TRACE=1`: log switch latency and decode times to stderr.
    trace: bool,
    /// When the current index was selected, until its sharp image is shown.
    waiting_since: Option<Instant>,
    /// Start of each decode in flight.
    job_started: Vec<(Job, Instant)>,
    /// Edits of the photos shown this session, by path.
    pub edits: HashMap<PathBuf, PhotoState>,
    /// Sidecar writes and saves waiting for the worker, and the one it runs.
    pub queue: VecDeque<Queued>,
    pub running: Option<Queued>,
    /// Photos whose last save failed, with the error (a dot in the grid).
    pub save_failed: HashMap<PathBuf, String>,
    /// The stack each loaded (or loading) full image was rendered with.
    displayed: HashMap<usize, EditStack>,
    /// Quit was asked for: exit once the queue is done.
    pub quitting: bool,
    /// A one-line notice for the status line (saving edits left from last time).
    pub notice: Option<String>,
    /// Videos sent to the system's video player ([`Action::OpenInPlayer`]), for the dump.
    played: Vec<PathBuf>,
    /// The video playing in the photo view. Cleared by every way off it
    /// ([`State::sync_playback`]).
    pub playback: Option<Playback>,
    /// The open one-slider tool.
    pub tool: Option<ToolPanel>,
    pub preview: Option<Preview>,
    /// The original is held to be seen (`O`, the footer's Original button).
    pub original: bool,
    /// How far the photo view is zoomed in ([`Zoom::FIT`]: the whole photo).
    pub zoom: Zoom,
    /// The current photo's original file, decoded (or decoding) for that. Fetched ahead
    /// for an edited photo, so holding the key shows it at once.
    original_image: Option<Original>,
    /// Fixed time for tests (the preview's pacing); `None`: the real clock.
    pub clock: Option<Instant>,
    /// The image area's top image as last seen: photo index, display geometry, handle.
    top: Option<Underlay>,
    /// What shows under the top image until it is uploaded.
    under: Option<Underlay>,
}

impl State {
    pub fn new(max_side: u32, transition: Duration) -> Self {
        State {
            folder: None,
            all: Vec::new(),
            starred_only: false,
            filtered: false,
            hide_rejected: false,
            rejected_hidden: false,
            ratings: HashMap::new(),
            ratings_generation: 0,
            ratings_running: false,
            taken: HashMap::new(),
            taken_cached: HashMap::new(),
            taken_cache: None,
            bucket: Bucket::default(),
            bucket_view: false,
            bucket_from: None,
            folder_error: None,
            index: 0,
            loader: Loader::default(),
            view: View::Grid,
            thumbs: Thumbs::default(),
            sizes: Sizes::default(),
            body: None,
            scale: 1.0,
            grid_offset: 0.0,
            scroll: None,
            crop: CropTool::default(),
            mode: Mode::Browse,
            fullscreen: false,
            menu: false,
            menu_focus: None,
            help: false,
            about: false,
            aspect_input: None,
            palette: None,
            names: false,
            layout: grid::Layout::default(),
            edits_panel: false,
            info_panel: false,
            tree: Tree::default(),
            tree_panel: false,
            tree_focus: false,
            tree_offset: 0.0,
            tree_scroll: None,
            info: HashMap::new(),
            info_running: None,
            histogram: None,
            max_side,
            errors: Vec::new(),
            shown: None,
            fade: None,
            transition,
            selected_at: [None; 2],
            trace: std::env::var_os("PC_TRACE").is_some_and(|v| v != "0"),
            waiting_since: None,
            job_started: Vec::new(),
            edits: HashMap::new(),
            queue: VecDeque::new(),
            running: None,
            save_failed: HashMap::new(),
            displayed: HashMap::new(),
            quitting: false,
            notice: None,
            played: Vec::new(),
            playback: None,
            tool: None,
            preview: None,
            original: false,
            zoom: Zoom::FIT,
            original_image: None,
            clock: None,
            top: None,
            under: None,
        }
    }

    pub fn now(&self) -> Instant {
        self.clock.unwrap_or_else(Instant::now)
    }

    pub fn len(&self) -> usize {
        self.folder.as_ref().map_or(0, Folder::len)
    }

    pub fn current_path(&self) -> Option<&Path> {
        Some(&self.folder.as_ref()?.entries.get(self.index)?.path)
    }

    /// The current entry is a video (played, never edited).
    pub fn is_video(&self) -> bool {
        self.current_path().is_some_and(catalog::is_video)
    }

    pub fn is_video_at(&self, index: usize) -> bool {
        self.folder.as_ref().and_then(|f| f.entries.get(index)).is_some_and(|e| catalog::is_video(&e.path))
    }

    pub fn current_name(&self) -> Option<&str> {
        Some(&self.folder.as_ref()?.entries.get(self.index)?.name)
    }

    /// The decode result for the current index, if finished.
    pub fn current(&self) -> Option<&Loaded> {
        self.current_path()?;
        self.loader.get(self.index)
    }

    pub fn picture(&self) -> Option<&Picture> {
        self.current()?.as_ref().ok()
    }

    /// Nothing decoding, the photos around the current one loaded, no fade running, in the
    /// grid every visible thumbnail loaded, and for the justified layout every size probed.
    pub fn is_idle(&self) -> bool {
        let side = self.layout.thumb_side();
        let thumbs = self.view != View::Grid || self.thumbs.is_idle(self.visible(), self.len(), side);
        let sizes = self.layout != grid::Layout::Justified || self.sizes.is_done();
        let original = self.original_image.as_ref().is_some_and(|o| o.image.is_none());
        let info = !self.info_panel || self.current_path().is_none() || self.current_info().is_some();
        self.loader.is_idle(self.index, self.len())
            && info
            && self.ratings_read()
            && !original
            && self.fade_progress().is_none()
            && thumbs
            && sizes
            && self.io_idle()
            && self.tree.is_idle()
    }

    /// No sidecar write or save queued or running.
    pub fn io_idle(&self) -> bool {
        self.queue.is_empty() && self.running.is_none()
    }

    pub fn body_size(&self) -> iced::Size {
        self.body.unwrap_or(DEFAULT_BODY)
    }

    /// The grid's rows at the current size. Photos of unknown size count as 3:2.
    pub fn grid(&self) -> grid::Grid {
        let aspect = |i| self.sizes.get(i).map_or(grid::DEFAULT_ASPECT, |(w, h)| w as f32 / h.max(1) as f32);
        grid::Grid::new(self.layout, self.body_size().width, self.names, self.len(), aspect)
    }

    /// Indices of the photos in the grid rows on screen.
    pub fn visible(&self) -> Range<usize> {
        self.grid().visible(self.grid_offset, self.body_size().height)
    }

    /// In the grid, scroll so the current photo is fully visible.
    fn reveal(&mut self) {
        if self.view == View::Grid
            && let Some(y) = self.grid().reveal(self.index, self.grid_offset, self.body_size().height)
        {
            self.grid_offset = y;
            self.scroll = Some(y);
        }
    }

    pub fn display(&self) -> Display {
        match &self.shown {
            None => Display::None,
            Some(s) if s.index != self.index => Display::Previous,
            Some(s) if s.sharp => Display::Sharp,
            Some(_) => Display::Preview,
        }
    }

    /// The running fade: the image fading out (`None`: the background) and the progress
    /// (0..1, eased).
    pub fn fade_progress(&self) -> Option<(Option<&Handle>, f32)> {
        let f = self.fade.as_ref()?;
        let t = f.start.elapsed().as_secs_f32() / self.transition.as_secs_f32();
        (t < 1.0).then_some((f.from.as_ref(), t * t * (3.0 - 2.0 * t)))
    }

    /// Show the best image available for the current index (sharp, else preview; else
    /// keep what is shown), fading from the old one unless the user is flipping quickly.
    fn refresh(&mut self) {
        let target = match (self.current(), self.loader.preview(self.index)) {
            (Some(Ok(p)), _) => (p.handle.clone(), p.smaller.clone(), true),
            (Some(Err(_)), _) => {
                (self.shown, self.fade) = (None, None);
                return;
            }
            (None, Some(Ok(p))) => (p.handle.clone(), p.smaller.clone(), false),
            (None, _) => return,
        };
        let (handle, smaller, sharp) = target;
        if self.shown.as_ref().is_some_and(|s| s.index == self.index && s.handle.id() == handle.id()) {
            return;
        }
        if self.trace
            && let Some(t) = self.waiting_since
        {
            let ms = t.elapsed().as_secs_f64() * 1000.0;
            let what = if sharp { "sharp" } else { "preview" };
            eprintln!("trace: switch {}: {what} shown after {ms:.0} ms", self.trace_name(self.index));
            if sharp {
                self.waiting_since = None;
            }
        }
        let rapid = match self.selected_at {
            [Some(last), Some(before)] => last - before < RAPID && last.elapsed() < RAPID,
            _ => false,
        };
        // Under a tool's preview (open, or waiting for this reload) the image is the same
        // state: fading from the photo as it was before would flash that state.
        let covered = self.preview.as_ref().is_some_and(|p| p.index == self.index);
        // Nothing shown yet (a folder just opened, a photo opened from the grid): fade in
        // from the background.
        let fades = !rapid && !covered && !self.transition.is_zero();
        self.fade = fades.then(|| Fade { from: self.shown_handle().cloned(), start: Instant::now() });
        self.shown = Some(Shown { index: self.index, handle, smaller, sharp });
    }

    pub(crate) fn error(&mut self, msg: String) {
        eprintln!("photo-cruiser: {msg}");
        self.errors.push(msg);
    }

    fn error_effect(&mut self, msg: &str) -> Effect {
        self.error(msg.into());
        Effect::None
    }

    pub fn apply(&mut self, action: &Action) -> Effect {
        // The player's reports: they leave the menu, panels and palette as they are.
        if let Some(effect) = self.video_feedback(action) {
            return effect;
        }
        let was_open = self.menu;
        self.menu = match action {
            Action::ToggleMenu => !self.menu,
            Action::MenuFocus { .. } => true,
            Action::MenuNext | Action::MenuPrev | Action::MenuActivate => self.menu,
            _ => false,
        };
        if !self.menu || !was_open {
            self.menu_focus = None;
        }
        self.help = matches!(action, Action::ToggleHelp) && !self.help;
        self.about = matches!(action, Action::ToggleAbout) && !self.about;
        self.aspect_input = match (action, &self.aspect_input) {
            (Action::ToggleCustomAspect, None) => {
                Some(if self.crop.aspect.is_preset() { String::new() } else { self.crop.aspect.to_string() })
            }
            _ => None,
        };
        self.palette = match action {
            Action::TogglePalette if self.palette.is_none() => Some(Palette::default()),
            Action::PaletteQuery { .. }
            | Action::PaletteFocus { .. }
            | Action::PaletteNext
            | Action::PalettePrev
            | Action::PaletteActivate => self.palette.take(),
            _ => None,
        };
        // Only while it is held: anything else ends it (a key released elsewhere).
        if !matches!(action, Action::ShowOriginal { .. }) {
            self.original = false;
        }
        let before = self.zoom_key();
        let from_grid = self.view == View::Grid;
        let mut effect = self.act(action);
        if self.sync_playback() && effect == Effect::None {
            effect = Effect::Video(VideoCmd::Stop);
        }
        if matches!(
            action,
            Action::TreeMove { .. }
                | Action::TreeFirst
                | Action::TreeLast
                | Action::TreeExpand
                | Action::TreeCollapse
                | Action::TreeOpen { index: None }
        ) {
            // Keys keep the cursor in the middle; a click leaves the rows under the mouse.
            self.reveal_tree_cursor(true);
        } else if matches!(action, Action::TreeToggle { .. } | Action::TreeOpen { index: Some(_) }) {
            self.reveal_tree_cursor(false);
        }
        // Into the photo view from the grid: start from the background, not from the photo
        // shown last time (that would flash up until the new one is decoded).
        if from_grid && self.view == View::Photo {
            (self.shown, self.fade) = (None, None);
            self.refresh();
        }
        // Another photo, crop mode or a new shape: the whole photo again.
        if self.zoom_key() != before {
            self.zoom = Zoom::FIT;
        }
        self.sync_display();
        self.sync_tool();
        self.sync_under();
        effect
    }

    /// Time passed (a frame while [`State::preview_pending`]): render the preview of a
    /// drag that has rested for [`PREVIEW_EVERY`].
    pub fn tick(&mut self) {
        self.sync_tool();
        self.sync_under();
    }

    /// A dragged value isn't rendered yet: the runtime should [`State::tick`].
    pub fn preview_pending(&self) -> bool {
        let Some(p @ ToolPanel { drag: Some(v), base: Some(_), .. }) = &self.tool else { return false };
        let mut stack = self.stack();
        stack.set_adjust(p.tool, Some(*v));
        self.preview.as_ref().is_none_or(|pr| pr.index != self.index || pr.stack != stack)
    }

    /// The image area's main image: the tool's preview, else the shown photo (its fade's
    /// target).
    pub fn main_handle(&self) -> Option<&Handle> {
        match &self.preview {
            Some(p) if p.index == self.index => Some(&p.handle),
            _ => self.shown_handle(),
        }
    }

    /// What draws [`State::shown`]: its copy for the size it shows at.
    pub fn shown_handle(&self) -> Option<&Handle> {
        let s = self.shown.as_ref()?;
        let Handle::Rgba { width, height, .. } = &s.handle else { return Some(&s.handle) };
        let body = self.body_size();
        let bounds = Rect::new(0.0, 0.0, body.width, body.height);
        let r = self.zoom.rect(bounds, Size::new(*width as f32, *height as f32));
        Some(pick(&s.handle, &s.smaller, r.w * self.scale))
    }

    /// A folder tree listing was read; the cursor's row is kept in view as it moves
    /// (onto the open folder as the folders above it are read).
    pub fn finish_tree(&mut self, target: Target, result: Result<Vec<Dir>, String>) {
        let row = |t: &Tree| t.cursor_row(&t.rows());
        let before = row(&self.tree);
        self.tree.finish(target, result);
        if row(&self.tree) != before {
            self.reveal_tree_cursor(true);
        }
    }

    /// Shows the hidden folder tree on the open folder (the keyboard stays where it is).
    fn show_tree(&mut self) {
        self.tree_panel = true;
        self.tree.refresh();
        if let Some(f) = self.open_dir().map(Path::to_path_buf) {
            self.tree.reveal(&f);
        }
        // The scrollable is new (at the top).
        self.tree_offset = 0.0;
        self.reveal_tree_cursor(true);
    }

    /// Scroll the folder tree so the cursor's row shows: in the middle if `center` (keys
    /// and jumps; as far as the list's ends allow), else as little as needed (a click).
    fn reveal_tree_cursor(&mut self, center: bool) {
        let rows = self.tree.rows();
        let Some(i) = self.tree.cursor_row(&rows) else { return };
        let top = TREE_PAD + i as f32 * TREE_ROW;
        let height = self.body_size().height;
        let end = (2.0 * TREE_PAD + rows.len() as f32 * TREE_ROW - height).max(0.0);
        let shows =
            top - TREE_PAD >= self.tree_offset && top + TREE_ROW + TREE_PAD <= self.tree_offset + height;
        let y = if center {
            (top + TREE_ROW / 2.0 - height / 2.0).clamp(0.0, end)
        } else if shows {
            return;
        } else if top - TREE_PAD < self.tree_offset {
            top - TREE_PAD
        } else if top + TREE_ROW + TREE_PAD > self.tree_offset + height {
            top + TREE_ROW + TREE_PAD - height
        } else {
            return;
        };
        if y == self.tree_offset {
            return;
        }
        self.tree_offset = y.max(0.0);
        self.tree_scroll = Some(self.tree_offset);
    }

    /// The image area has a new size (the copy drawn may change).
    pub fn set_body(&mut self, size: iced::Size) {
        self.body = Some(size);
        self.sync_under();
    }

    /// The window's scale factor changed (the copy drawn may change).
    pub fn set_scale(&mut self, scale: f32) {
        self.scale = scale;
        self.sync_under();
    }

    /// The image under the main one while that is being uploaded (see [`Underlay`]).
    pub fn underlay(&self) -> Option<&Handle> {
        let u = self.under.as_ref()?;
        let same = self.view == View::Photo
            && u.index == self.index
            && u.geometry == self.display_stack(self.index).geometry()
            && self.shown.as_ref().is_some_and(|s| s.index == self.index);
        same.then_some(&u.handle)
    }

    /// The main image changed: the one it replaces goes underneath, unless an earlier one
    /// (the last known to be on the GPU) is still there.
    fn sync_under(&mut self) {
        let id = self.main_handle().map(Handle::id);
        if self.top.as_ref().map(|t| t.handle.id()) == id {
            return;
        }
        let old = self.top.take();
        if self.underlay().is_none() {
            self.under = old;
        }
        self.top = self.main_handle().cloned().map(|handle| Underlay {
            handle,
            index: self.index,
            geometry: self.display_stack(self.index).geometry(),
        });
        if self.underlay().is_none() {
            self.under = None;
        }
    }

    /// The renderer has image `id` on the GPU: if it is the main image, nothing needs to
    /// show under it any more (returns whether it is).
    pub fn uploaded(&mut self, id: iced_runtime::core::image::Id) -> bool {
        let main = self.main_handle().is_some_and(|h| h.id() == id);
        if main {
            self.under = None;
        }
        main
    }

    fn act(&mut self, action: &Action) -> Effect {
        if self.is_video() && edits(action) {
            self.notice = Some("videos can't be edited".into());
            return Effect::None;
        }
        match action {
            Action::Open { path } => {
                self.leave();
                self.open(path);
                if self.tree_panel
                    && let Some(f) = self.open_dir().map(Path::to_path_buf)
                {
                    self.tree.reveal(&f);
                    self.reveal_tree_cursor(true);
                }
            }
            Action::Next => {
                if self.index + 1 < self.len() {
                    self.select(self.index + 1);
                }
            }
            Action::Prev => {
                if self.index > 0 {
                    self.select(self.index - 1);
                }
            }
            Action::Up | Action::Down if self.view == View::Photo => {}
            Action::Up | Action::Down => {
                if let Some(i) = self.grid().vertical(self.index, *action == Action::Down) {
                    self.select(i);
                }
            }
            Action::ShowPhoto { index } => match index {
                Some(i) if *i >= self.len() => {
                    self.error(format!("show_photo {i}: out of range ({} images)", self.len()));
                }
                _ => {
                    self.view = View::Photo;
                    self.tree_focus = false;
                    if let Some(i) = index {
                        self.select(*i);
                    }
                }
            },
            Action::Play { index: Some(i) } if *i >= self.len() => {
                self.error(format!("play {i}: out of range ({} images)", self.len()));
            }
            Action::Play { index } => {
                if let Some(i) = index {
                    self.select(*i);
                }
                let Some(path) = self.current_path().filter(|p| catalog::is_video(p)).map(Path::to_path_buf)
                else {
                    return self.error_effect("play: not a video");
                };
                return self.play(path);
            }
            Action::OpenInPlayer => {
                let Some(path) = self.current_path().filter(|p| catalog::is_video(p)).map(Path::to_path_buf)
                else {
                    return self.error_effect("open_in_player: not a video");
                };
                // Not both at once.
                self.playback = None;
                self.notice = Some("playing in the video player".into());
                self.played.push(path.clone());
                return Effect::Open(path.to_string_lossy().into_owned());
            }
            Action::TogglePause => match &mut self.playback {
                Some(p) if p.ended => {
                    let path = p.path.clone();
                    return self.play(path);
                }
                Some(p) => {
                    p.playing = !p.playing;
                    return Effect::Video(VideoCmd::Pause(!p.playing));
                }
                None => {}
            },
            Action::Seek { by } => {
                if let Some(p) = &self.playback {
                    return self.seek_to(p.position + by);
                }
            }
            Action::SeekTo { at } => return self.seek_to(*at),
            Action::ToggleMute => {
                if let Some(p) = &mut self.playback {
                    p.muted = !p.muted;
                    return Effect::Video(VideoCmd::Mute(p.muted));
                }
            }
            Action::VideoProgress { .. } | Action::VideoEnded | Action::VideoFailed { .. } => {}
            // A playing video isn't zoomed.
            Action::ZoomIn
            | Action::ZoomOut
            | Action::ZoomFit
            | Action::ZoomActual
            | Action::SetZoom { .. }
                if self.playback.is_some() => {}
            Action::ShowGrid => {
                self.leave();
                self.view = View::Grid;
                self.mode = Mode::Browse;
                self.crop.clear();
                // The grid's scrollable is new (at the top): bring the current photo into view.
                self.grid_offset = 0.0;
                self.reveal();
            }
            Action::First if self.len() > 0 => self.select(0),
            Action::Last if self.len() > 0 => self.select(self.len() - 1),
            Action::First | Action::Last => {}
            Action::Goto { index } => {
                if *index < self.len() {
                    self.select(*index);
                } else {
                    self.error(format!("goto {index}: out of range ({} images)", self.len()));
                }
            }
            Action::ToggleCrop if self.mode == Mode::Crop => self.apply_crop(),
            Action::ToggleCrop => {
                self.view = View::Photo;
                self.mode = Mode::Crop;
                self.select_crop();
            }
            Action::ApplyCrop => self.apply_crop(),
            Action::Undo | Action::Redo => {
                (self.mode, self.crop.selection) = (Mode::Browse, None);
                let Some(path) = self.current_path().map(Path::to_path_buf) else { return Effect::None };
                let p = self.edits.entry(path.clone()).or_default();
                let changed = match action {
                    Action::Undo => p.history.undo(&mut p.edits.stack),
                    _ => p.history.redo(&mut p.edits.stack),
                };
                if changed {
                    self.stored(path);
                }
            }
            Action::OpenTool { tool } => self.open_tool(*tool),
            Action::DragAdjust { value } => match &mut self.tool {
                Some(p) => p.drag = Some(p.tool.clamp(*value)),
                None => self.error("drag_adjust: no tool is open".into()),
            },
            Action::SetAdjust { value } => self.set_adjust(*value),
            Action::StepAdjust { steps, fine } => {
                let stack = self.stack();
                match &mut self.tool {
                    // Opening: no value to step from yet.
                    Some(p) if p.opening.is_some() => {
                        p.drag = Some(p.tool.step(p.value(&stack), *steps, *fine))
                    }
                    Some(_) => {}
                    None => self.error("step_adjust: no tool is open".into()),
                }
            }
            Action::EndAdjust => {
                if let Some(v) = self.tool.as_ref().and_then(|p| p.drag) {
                    self.set_adjust(v);
                }
            }
            Action::AutoAdjust => {
                if let Some(v) = self.tool.as_ref().and_then(|p| p.opening) {
                    self.set_adjust(v);
                }
            }
            Action::NeutralAdjust => match &self.tool {
                Some(p) => self.set_adjust(p.tool.neutral()),
                None => self.error("neutral_adjust: no tool is open".into()),
            },
            Action::ZoomIn | Action::ZoomOut | Action::ZoomFit | Action::ZoomActual => {
                let Some((bounds, source)) = self.zoom_geometry() else { return Effect::None };
                let c = bounds.center();
                self.zoom = match action {
                    Action::ZoomIn => self.zoom.by(bounds, source, zoom::STEP, c),
                    Action::ZoomOut => self.zoom.by(bounds, source, 1.0 / zoom::STEP, c),
                    Action::ZoomActual => self.zoom.toggle_actual(bounds, source, c),
                    _ => Zoom::FIT,
                };
            }
            Action::SetZoom { scale, x, y } => {
                if let Some((bounds, source)) = self.zoom_geometry() {
                    self.zoom = Zoom { scale: *scale, x: *x, y: *y }.clamped(bounds, source);
                }
            }
            Action::CloseTool => self.close_tool(),
            Action::ShowOriginal { on } => {
                self.original =
                    *on && self.view == View::Photo && self.mode == Mode::Browse && self.len() > 0;
            }
            Action::CancelTool => {
                if let Some(p) = self.tool.take() {
                    self.change_stack(p.before);
                    self.sync_order();
                }
            }
            Action::RotateRight => self.rotate(1),
            Action::RotateLeft => self.rotate(-1),
            Action::ResetEdits => {
                (self.mode, self.crop.selection) = (Mode::Browse, None);
                self.change_stack(EditStack::default());
            }
            Action::RemoveEdit { index } => {
                let n = self.stack().ops.len();
                if *index < n {
                    (self.mode, self.crop.selection) = (Mode::Browse, None);
                    self.close_tool();
                    let mut stack = self.stack();
                    stack.ops.remove(*index);
                    self.change_stack(stack);
                } else {
                    self.error(format!("remove_edit {index}: out of range ({n} edits)"));
                }
            }
            Action::ToggleStar => {
                let Some(path) = self.current_path().map(Path::to_path_buf) else {
                    return self.error_effect("toggle_star: no photo");
                };
                let r = match self.ratings.get(&path) {
                    Some(r) => *r,
                    None => rating::read(&path).unwrap_or(0),
                };
                self.ratings.insert(path.clone(), if rating::is_starred(r) { 0 } else { 1 });
                self.enqueue(Queued::Star(path));
            }
            Action::ToggleReject => {
                let Some(path) = self.current_path().map(Path::to_path_buf) else {
                    return self.error_effect("toggle_reject: no photo");
                };
                let r = match self.ratings.get(&path) {
                    Some(r) => *r,
                    None => rating::read(&path).unwrap_or(0),
                };
                self.ratings.insert(path.clone(), if rating::is_rejected(r) { 0 } else { -1 });
                self.enqueue(Queued::Star(path));
            }
            Action::ToggleStarredOnly => {
                self.starred_only = !self.starred_only;
                self.sync_filter();
            }
            Action::ToggleHideRejected => {
                self.hide_rejected = !self.hide_rejected;
                self.sync_filter();
            }
            Action::ToggleBucket => {
                let Some(path) = self.current_path().map(Path::to_path_buf) else {
                    return self.error_effect("toggle_bucket: no photo");
                };
                self.bucket.toggle(&path);
            }
            Action::ShowBucket => {
                self.leave();
                if !self.bucket_view {
                    let from = self.current_path().or(self.open_dir()).map(Path::to_path_buf);
                    self.bucket_from = from.map(|p| (p, self.view == View::Grid));
                }
                self.open_bucket();
            }
            Action::CloseBucket => {
                if !self.bucket_view {
                    return Effect::None;
                }
                self.leave();
                let Some((path, grid)) = self.bucket_from.take() else {
                    return self.error_effect("close_bucket: no folder to go back to");
                };
                self.open(&path);
                if grid && self.view == View::Photo {
                    return self.apply(&Action::ShowGrid);
                }
            }
            Action::CopyBucket { to } => {
                if self.bucket.is_empty() {
                    return self.error_effect("copy_bucket: the bucket is empty");
                }
                // The photo on screen first: its edits go along.
                if self.dirty()
                    && let Some(path) = self.current_path().map(Path::to_path_buf)
                {
                    self.queue_save(path);
                }
                let n = self.bucket.len();
                self.notice = Some(format!("copying {n} file{} to {}…", plural(n), tilde(to)));
                self.enqueue(Queued::CopyBucket(to.clone()));
            }
            Action::EmptyBucket => {
                let n = self.bucket.len();
                self.bucket = Bucket::default();
                self.notice = Some(format!("bucket emptied ({n} file{})", plural(n)));
            }
            Action::ToggleEditsPanel => self.edits_panel = !self.edits_panel,
            Action::ToggleInfoPanel => self.info_panel = !self.info_panel,
            Action::ToggleTree if self.tree_panel => (self.tree_panel, self.tree_focus) = (false, false),
            Action::ToggleTree => self.show_tree(),
            Action::FocusTree => {
                if self.tree_panel {
                    if let Some(f) = self.open_dir().map(Path::to_path_buf) {
                        self.tree.reveal(&f);
                    }
                    self.reveal_tree_cursor(true);
                } else {
                    self.show_tree();
                }
                self.tree_focus = true;
            }
            Action::TreeMove { .. }
            | Action::TreeFirst
            | Action::TreeLast
            | Action::TreeExpand
            | Action::TreeCollapse
            | Action::TreeToggle { .. }
            | Action::TreeOpen { .. }
                if !self.tree_panel =>
            {
                return self.error_effect("the folder tree is hidden (toggle_tree shows it)");
            }
            Action::TreeMove { rows } => self.tree.move_by(*rows as isize),
            Action::TreeFirst => self.tree.first(),
            Action::TreeLast => self.tree.last(),
            Action::TreeExpand => self.tree.expand(),
            Action::TreeCollapse => self.tree.collapse(),
            Action::TreeToggle { index } => self.tree.toggle(*index),
            Action::TreeOpen { index } => {
                // A click keeps the keyboard in the tree; Enter hands it to the photos, so
                // the next Enter shows the current one.
                self.tree_focus = index.is_some();
                if let Some(i) = index {
                    self.tree.select(*i);
                }
                let open = self.open_dir();
                if let Some(path) = self.tree.cursor().filter(|p| Some(*p) != open).map(Path::to_path_buf) {
                    self.leave();
                    self.open(&path);
                }
            }
            Action::LeaveTree => self.tree_focus = false,
            Action::CopyInfo { index } => {
                let field = match self.current_info() {
                    Some(Ok(fields)) if self.info_panel => fields.get(*index).cloned(),
                    _ => None,
                };
                match field {
                    Some(f) => {
                        self.notice = Some(format!("copied {}", f.label.to_lowercase()));
                        return Effect::Copy(f.value);
                    }
                    None => self.error(format!("copy_info {index}: no such field")),
                }
            }
            Action::OpenInfoLink { index } => {
                let link = match self.current_info() {
                    Some(Ok(fields)) if self.info_panel => fields.get(*index).and_then(|f| f.link.clone()),
                    _ => None,
                };
                match link {
                    Some(url) => {
                        self.notice = Some("opened the map in the browser".into());
                        return Effect::Open(url);
                    }
                    None => self.error(format!("open_info_link {index}: no such link")),
                }
            }
            Action::Revert => {
                (self.mode, self.crop.selection) = (Mode::Browse, None);
                self.change_stack(EditStack::default());
                if let Some(path) = self.current_path().map(Path::to_path_buf) {
                    self.save_now(path);
                }
            }
            Action::Save => {
                self.apply_crop();
                if let Some(path) = self.current_path().map(Path::to_path_buf) {
                    self.queue_save(path);
                }
            }
            Action::SetCrop(rect) => match self.picture().map(Picture::source_size) {
                Some(size) => {
                    self.view = View::Photo;
                    self.mode = Mode::Crop;
                    self.crop.set(*rect, size);
                    if self.crop.selection.is_none() {
                        self.error(format!("set_crop {rect:?}: empty after clamping to the image"));
                    }
                }
                None => self.error("set_crop: no image is shown".into()),
            },
            Action::ClearCrop => self.crop.clear(),
            // Drops the draft; the applied crop stays.
            Action::ExitCrop => {
                self.mode = Mode::Browse;
                self.crop.clear();
            }
            Action::SetAspect { aspect } => self.crop.set_aspect(*aspect, self.crop_space()),
            Action::NextAspect => self.crop.set_aspect(self.crop.aspect.next(), self.crop_space()),
            Action::SwapAspect => self.crop.swap(self.crop_space()),
            Action::ToggleFullscreen => {
                self.fullscreen = !self.fullscreen;
                return Effect::Fullscreen(self.fullscreen);
            }
            Action::ExitFullscreen if self.fullscreen => {
                self.fullscreen = false;
                return Effect::Fullscreen(false);
            }
            Action::ExitFullscreen => {}
            Action::ToggleNames => {
                self.names = !self.names;
                // Rows change height: keep the current photo in view.
                self.reveal();
            }
            Action::NextLayout | Action::SetLayout { .. } => {
                self.layout = match action {
                    Action::SetLayout { layout } => *layout,
                    _ => self.layout.next(),
                };
                // Rows and columns change: keep the current photo in view.
                self.reveal();
            }
            Action::MenuFocus { index } => self.menu_focus = Some((*index).min(menu::items(self).len() - 1)),
            Action::MenuNext | Action::MenuPrev if self.menu => {
                let n = menu::items(self).len();
                self.menu_focus = Some(match (self.menu_focus, *action == Action::MenuNext) {
                    (None, true) => 0,
                    (None, false) => n - 1,
                    (Some(i), true) => (i + 1) % n,
                    (Some(i), false) => (i + n - 1) % n,
                });
            }
            Action::PaletteQuery { query } => {
                if let Some(p) = &mut self.palette {
                    *p = Palette { query: query.clone(), ..Palette::default() };
                }
            }
            Action::PaletteFocus { index } => {
                let n = palette::filtered(self).len();
                if let Some(p) = &mut self.palette {
                    p.focus(*index, n);
                }
            }
            Action::PaletteNext | Action::PalettePrev => {
                let n = palette::filtered(self).len();
                if let Some(p) = self.palette.as_mut().filter(|_| n > 0) {
                    let i = if *action == Action::PaletteNext { p.focus + 1 } else { p.focus + n - 1 };
                    p.focus(i % n, n);
                }
            }
            // `MenuActivate` and `PaletteActivate` are picked up by the app, which knows the
            // items' messages.
            Action::ToggleMenu
            | Action::TogglePalette
            | Action::ClosePalette
            | Action::PaletteActivate
            | Action::CloseMenu
            | Action::MenuNext
            | Action::MenuPrev
            | Action::MenuActivate
            | Action::ToggleHelp
            | Action::ToggleAbout
            | Action::ToggleCustomAspect => {}
            Action::Quit => {
                self.leave();
                if !self.io_idle() {
                    self.quitting = true;
                    return Effect::None;
                }
                return Effect::Quit;
            }
        }
        Effect::None
    }

    /// The current photo's stack (empty if it has no edits).
    pub fn stack(&self) -> EditStack {
        self.current_path().map(|p| self.stack_of(p)).unwrap_or_default()
    }

    fn stack_of(&self, path: &Path) -> EditStack {
        self.edits.get(path).map(|p| p.edits.stack.clone()).unwrap_or_default()
    }

    /// The backup of the current photo's original, if it was saved.
    pub fn backup(&self) -> Option<&Path> {
        self.current_path().and_then(|p| self.edits.get(p)?.edits.backup.as_deref())
    }

    /// The current photo's edits differ from what its file was saved with.
    pub fn dirty(&self) -> bool {
        self.current_path().and_then(|p| self.edits.get(p)).is_some_and(|p| p.edits.dirty())
    }

    /// Read a photo's sidecar the first time it is needed. Stale edits are a warning.
    fn load_edits(&mut self, path: &Path) {
        if self.edits.contains_key(path) {
            return;
        }
        let edits = match store::load(path) {
            Ok(e) => e.unwrap_or_default(),
            Err(e) => {
                self.error(e.to_string());
                PhotoEdits::default()
            }
        };
        self.edits.insert(path.to_path_buf(), PhotoState { edits, history: History::default() });
    }

    /// Make `stack` the current photo's (undoable) and write it to the sidecar.
    fn change_stack(&mut self, stack: EditStack) {
        let Some(path) = self.current_path().map(Path::to_path_buf) else { return };
        self.load_edits(&path);
        let p = self.edits.get_mut(&path).expect("loaded");
        if p.history.change(&mut p.edits.stack, stack) {
            self.stored(path);
        }
    }

    /// A photo's stack changed: write the sidecar. In the grid, which shows the photos'
    /// files, save it too.
    fn stored(&mut self, path: PathBuf) {
        self.enqueue(Queued::Store(path.clone()));
        if self.view == View::Grid {
            self.queue_save(path);
        }
    }

    /// Turn the current photo by `quarters` × 90° clockwise (negative: counter-clockwise).
    /// A draft crop turns with it.
    fn rotate(&mut self, quarters: i32) {
        let mut stack = self.stack();
        let old = stack.rotation();
        stack.rotate(quarters);
        if let (Mode::Crop, Some(sel)) = (self.mode, self.crop.selection) {
            let turn = quarters.rem_euclid(4) as u8;
            self.crop.selection = self.original_size().map(|size| sel.rotate(turn, size.rotate(old)));
        }
        self.change_stack(stack);
    }

    /// The current photo's original size (oriented, before edits), read from its file.
    fn original_size(&self) -> Option<Size> {
        let path = self.current_path()?;
        let backup = self.edits.get(path).and_then(|p| p.edits.backup.as_deref());
        let p = photo_cruiser_core::probe(backup.unwrap_or(path)).ok()?;
        Some((p.width, p.height).into())
    }

    /// The whole original shows in crop mode, with the applied crop selected, else the
    /// preselection.
    fn select_crop(&mut self) {
        self.crop.clear();
        self.crop.selection = self.crop_selection();
        if self.crop.selection.is_none() {
            self.crop.preselect(self.crop_space());
        }
    }

    /// The size of the space crop selections are in: the current photo's turned original
    /// (zero without a photo).
    fn crop_space(&self) -> Size {
        match self.original_size() {
            Some(size) => size.rotate(self.stack().rotation()),
            None => self.image_size(),
        }
    }

    /// The current photo's crop as a selection on its turned original.
    fn crop_selection(&self) -> Option<Rect> {
        let stack = self.stack();
        match (stack.crop()?, stack.rotation()) {
            (crop, 0) => Some(crop),
            (crop, q) => Some(crop.rotate(q, self.original_size()?)),
        }
    }

    /// Apply the crop mode's draft selection (if any) and leave crop mode.
    fn apply_crop(&mut self) {
        if self.mode == Mode::Crop {
            self.apply_draft();
            self.mode = Mode::Browse;
            self.crop.clear();
        }
    }

    /// Leave crop mode for something else (a tool): like [`State::apply_crop`], but an
    /// untouched preselection isn't applied.
    fn leave_crop(&mut self) {
        if self.mode == Mode::Crop {
            self.leave_draft();
            self.mode = Mode::Browse;
            self.crop.clear();
        }
    }

    /// Make the draft selection the current photo's crop; a selection of the whole photo
    /// removes the crop.
    fn apply_draft(&mut self) {
        if let (Mode::Crop, Some(sel)) = (self.mode, self.crop.selection) {
            let mut stack = self.stack();
            let Some(size) = self.original_size() else { return };
            let q = stack.rotation();
            let turned = size.rotate(q);
            let whole = sel.x < 0.5
                && sel.y < 0.5
                && sel.right() > turned.width - 0.5
                && sel.bottom() > turned.height - 0.5;
            stack.set_crop((!whole).then(|| if q == 0 { sel } else { sel.rotate(4 - q, turned) }));
            self.change_stack(stack);
        }
    }

    /// Leaving the photo applies the draft selection, but not an untouched preselection.
    fn leave_draft(&mut self) {
        if !self.crop.preselected {
            self.apply_draft();
        }
    }

    /// Open `tool` on the current photo (see [`Action::OpenTool`]); [`State::sync_tool`]
    /// finishes opening it once the photo shows with its current edits.
    fn open_tool(&mut self, tool: Tool) {
        if self.current_path().is_none() {
            return self.error("open_tool: no photo".into());
        }
        self.leave_crop();
        self.view = View::Photo;
        if self.tool.as_ref().is_some_and(|p| p.tool == tool && p.index == self.index) {
            return;
        }
        self.close_tool();
        let before = self.stack();
        let geometry = before.geometry_for(tool);
        self.tool = Some(ToolPanel {
            tool,
            index: self.index,
            opening: None,
            before,
            drag: None,
            base: None,
            scale: 1.0,
            geometry,
            rendered_at: None,
        });
    }

    /// Set the open tool's value as one undoable step.
    fn set_adjust(&mut self, value: f32) {
        let mut stack = self.stack();
        let Some(p) = &mut self.tool else { return self.error("set_adjust: no tool is open".into()) };
        p.drag = None;
        stack.set_adjust(p.tool, Some(value));
        self.change_stack(stack);
    }

    /// Close the tool, keeping a value still being dragged.
    fn close_tool(&mut self) {
        if let Some(v) = self.tool.as_ref().and_then(|p| p.drag) {
            self.set_adjust(v);
        }
        if self.tool.take().is_some() {
            // An order held back while the tool was open.
            self.sync_order();
        }
    }

    /// Keep the tool and its preview in step with the photo: close the tool when the
    /// photo, its shape or the view changed; finish opening it once the photo shows;
    /// re-render the preview when the values changed; drop a preview no longer needed.
    fn sync_tool(&mut self) {
        if let Some(p) = &self.tool {
            let same_shape = p.base.is_none() || p.geometry == self.stack().geometry_for(p.tool);
            if p.index != self.index || self.view != View::Photo || self.mode != Mode::Browse || !same_shape {
                self.close_tool();
            }
        }
        if self.tool.as_ref().is_some_and(|p| p.base.is_none())
            && let Some((base, scale)) = self.preview_base()
        {
            let stack = self.stack();
            let Some(p) = &mut self.tool else { return };
            let opening = p.tool.opening(&base);
            (p.base, p.scale, p.opening, p.geometry) =
                (Some(Arc::new(base)), scale, Some(opening), stack.geometry_for(p.tool));
            if stack.adjust(p.tool).is_none() {
                self.set_adjust(opening);
                self.sync_display();
            }
        }
        let mut stack = self.stack();
        let now = self.now();
        match &self.tool {
            Some(ToolPanel { tool, drag, base: Some(base), scale, rendered_at, .. }) => {
                if let Some(v) = drag {
                    stack.set_adjust(*tool, Some(*v));
                }
                // While dragging, at most every PREVIEW_EVERY; a release renders at once.
                let wait = drag.is_some() && rendered_at.is_some_and(|t| now < t + PREVIEW_EVERY);
                if !wait && self.preview.as_ref().is_none_or(|pr| pr.index != self.index || pr.stack != stack)
                {
                    let t0 = Instant::now();
                    let img = adjust::preview(base, &stack, *tool, *scale);
                    let (w, h) = img.dimensions();
                    let handle = Handle::from_rgba(w, h, img.into_raw());
                    if self.trace {
                        let ms = t0.elapsed().as_secs_f64() * 1000.0;
                        eprintln!("trace: preview {w}x{h} rendered in {ms:.1} ms");
                    }
                    self.preview = Some(Preview { index: self.index, stack, handle });
                    let dragging = drag.is_some();
                    if let Some(p) = &mut self.tool {
                        p.rendered_at = dragging.then_some(now);
                    }
                }
            }
            // Opening: the photo shows as it is.
            Some(_) => {}
            None => {
                if self
                    .preview
                    .as_ref()
                    .is_some_and(|pr| pr.index != self.index || pr.stack != stack || self.picture().is_some())
                {
                    self.preview = None;
                }
            }
        }
    }

    /// The current photo, loaded with its current geometry, at screen size without
    /// adjustments, and its pixels per full-size pixel: the decoded photo's scale times
    /// the shrink to screen size. Not by its size against `source`: for Straighten, it is
    /// the whole photo.
    fn preview_base(&self) -> Option<(RgbaImage, f32)> {
        let picture = self.picture()?;
        let img = picture.unadjusted()?;
        let body = self.body_size();
        let (w, h) = img.dimensions();
        let px = self.preview_scale();
        let k = (body.width * px / w as f32).min(body.height * px / h as f32);
        Some(match k < 1.0 {
            true => {
                let (nw, nh) =
                    (((w as f32 * k).round() as u32).max(1), ((h as f32 * k).round() as u32).max(1));
                (image::imageops::thumbnail(&img, nw, nh), picture.scale * nw as f32 / w as f32)
            }
            false => (img, picture.scale),
        })
    }

    /// The preview's base is at most the image area's size times this: the display's
    /// pixels per logical pixel, so it is sharp and no bigger. A tool re-renders it on
    /// every slider move, so each pixel more costs time.
    fn preview_scale(&self) -> f32 {
        self.scale.max(1.0)
    }

    /// The image area's top image (script mode puts it on the GPU before the shot).
    pub fn image_handle(&self) -> Option<&Handle> {
        self.original_handle().or(self.main_handle())
    }

    /// Play the current video in the photo view, from the start (again, if it plays).
    fn play(&mut self, path: PathBuf) -> Effect {
        (self.view, self.mode, self.tree_focus) = (View::Photo, Mode::Browse, false);
        self.crop.clear();
        self.close_tool();
        self.zoom = Zoom::FIT;
        self.notice = None;
        if let Some(p) = self.playback.as_mut().filter(|p| p.path == path && p.ready) {
            (p.playing, p.ended, p.position) = (true, false, 0.0);
            return Effect::Video(VideoCmd::Restart);
        }
        self.playback = Some(Playback {
            path: path.clone(),
            playing: true,
            position: 0.0,
            duration: 0.0,
            muted: false,
            ended: false,
            ready: false,
        });
        Effect::Video(VideoCmd::Start(path))
    }

    /// Jump to `at` seconds (kept within the video); an ended video plays on from there.
    fn seek_to(&mut self, at: f64) -> Effect {
        let Some(p) = self.playback.as_mut().filter(|p| p.ready) else { return Effect::None };
        let end = if p.duration > 0.0 { p.duration } else { f64::INFINITY };
        let at = round_tenth(at.clamp(0.0, end));
        if p.ended {
            (p.ended, p.playing) = (false, true);
        }
        p.position = at;
        Effect::Video(VideoCmd::SeekTo(at))
    }

    /// The player's reports ([`Action::VideoProgress`], …); `None` for any other action.
    fn video_feedback(&mut self, action: &Action) -> Option<Effect> {
        match action {
            Action::VideoProgress { position, duration } => {
                if let Some(p) = &mut self.playback {
                    p.ready = true;
                    p.position = round_tenth(*position);
                    if *duration > 0.0 {
                        p.duration = round_tenth(*duration);
                    }
                }
            }
            Action::VideoEnded => {
                if let Some(p) = &mut self.playback {
                    (p.playing, p.ended) = (false, true);
                    p.position = p.position.max(p.duration);
                }
            }
            Action::VideoFailed { reason } => {
                // The poster stays; nothing opens on its own.
                let p = self.playback.take()?;
                eprintln!("photo-cruiser: can't play {}: {reason}", p.path.display());
                self.notice = Some(format!(
                    "can't play here: {reason}; \"Open in video player\" in the menu plays it there"
                ));
                return Some(Effect::Video(VideoCmd::Stop));
            }
            _ => return None,
        }
        Some(Effect::None)
    }

    /// Stop the video when it is no longer the one shown: another photo, the grid, another
    /// folder. Every way off it ends here, so none can leave it playing. Returns whether it
    /// stopped.
    pub fn sync_playback(&mut self) -> bool {
        let shown = self.view == View::Photo
            && self.playback.as_ref().is_some_and(|p| self.current_path() == Some(p.path.as_path()));
        let stop = self.playback.is_some() && !shown;
        if stop {
            self.playback = None;
        }
        stop
    }

    /// The video asked to play has no player yet (script mode waits for it).
    pub fn playback_loading(&self) -> bool {
        self.playback.as_ref().is_some_and(|p| !p.ready)
    }

    /// Leaving the current photo: a draft crop is applied (crop mode stays on, for the
    /// next photo), an open tool closed, a dirty photo saved.
    fn leave(&mut self) {
        if self.view != View::Photo {
            return;
        }
        self.leave_draft();
        self.close_tool();
        if self.dirty()
            && let Some(path) = self.current_path().map(Path::to_path_buf)
        {
            self.queue_save(path);
        }
    }

    fn enqueue(&mut self, job: Queued) {
        if !self.queue.contains(&job) {
            self.queue.push_back(job);
        }
    }

    /// Save a dirty photo in the background.
    fn queue_save(&mut self, path: PathBuf) {
        if self.edits.get(&path).is_some_and(|p| p.edits.dirty()) {
            self.enqueue(Queued::Save(path));
        }
    }

    /// Save before anything else queued.
    fn save_now(&mut self, path: PathBuf) {
        let job = Queued::Save(path);
        self.queue.retain(|q| *q != job);
        self.queue.push_front(job);
    }

    /// Paths of the photos queued for saving (and the one being saved).
    pub fn saving(&self) -> Vec<&Path> {
        self.running
            .iter()
            .chain(&self.queue)
            .filter_map(|q| match q {
                Queued::Save(p) => Some(p.as_path()),
                Queued::Store(_) | Queued::Star(_) | Queued::CopyBucket(_) => None,
            })
            .collect()
    }

    /// The next sidecar write or save to run, when the worker is free. The stack is the
    /// photo's latest.
    pub fn next_io(&mut self) -> Option<Io> {
        if self.running.is_some() {
            return None;
        }
        let job = self.queue.pop_front()?;
        let io = match &job {
            Queued::Store(p) => Io::Store(p.clone(), self.stack_of(p)),
            Queued::Save(p) => Io::Save(p.clone(), self.stack_of(p)),
            Queued::Star(p) => Io::Star(p.clone(), self.ratings.get(p).copied().unwrap_or(0)),
            Queued::CopyBucket(to) => Io::CopyBucket(self.bucket.paths.clone(), to.clone()),
        };
        self.running = Some(job);
        Some(io)
    }

    pub fn finish_io(&mut self, done: IoDone) {
        self.running = None;
        let mut notice = None;
        match done {
            IoDone::Stored(_, Ok(())) => {}
            IoDone::Stored(path, Err(e)) => {
                self.error(format!("cannot keep the edits of {}: {e}", path.display()))
            }
            IoDone::Saved(path, Err(e)) => {
                self.error(format!("cannot save: {e}"));
                self.save_failed.insert(path, e);
            }
            IoDone::Saved(path, Ok(report)) => self.saved(path, report),
            IoDone::Starred(_, Ok(())) => {}
            IoDone::Starred(path, Err(e)) => {
                // Read again what the file has.
                self.ratings.remove(&path);
                self.error(format!("cannot rate: {e}"));
            }
            IoDone::CopiedBucket(to, Err(e)) => {
                self.error(format!("cannot copy the bucket: {e}"));
                notice = Some(format!("bucket not copied to {}", tilde(&to)));
            }
            IoDone::CopiedBucket(to, Ok(report)) => notice = Some(self.copied(&to, report)),
        }
        if self.io_idle() {
            self.notice = None;
        }
        if notice.is_some() {
            self.notice = notice;
        }
        self.sync_display();
        self.sync_under();
    }

    /// The bucket was copied: the errors to the log, a notice of what happened.
    fn copied(&mut self, to: &Path, report: CopyReport) -> String {
        for (path, e) in &report.failed {
            self.error(format!("cannot copy {}: {e}", path.display()));
        }
        let n = report.copied.len();
        let mut s = format!("copied {n} file{} to {}", plural(n), tilde(to));
        if !report.present.is_empty() {
            s += &format!(", {} there already", report.present.len());
        }
        if !report.failed.is_empty() {
            s += &format!(", {} failed", report.failed.len());
        }
        s
    }

    /// A save finished: the photo may have a new name, its cached images are reloaded,
    /// and the sidecar's record of the save is taken over.
    fn saved(&mut self, path: PathBuf, report: SaveReport) {
        self.save_failed.remove(&path);
        if report.action == "unchanged" {
            return;
        }
        let new = report.path;
        // A new file: its size and format may have changed.
        self.info.remove(&path);
        self.info.remove(&new);
        let index = self.folder.as_ref().and_then(|f| f.entries.iter().position(|e| e.path == path));
        let mut p = self.edits.remove(&path).unwrap_or_default();
        if new != path {
            let name = new.file_name().unwrap_or_default().to_string_lossy().into_owned();
            let entries =
                self.folder.iter_mut().flat_map(|f| f.entries.iter_mut()).chain(self.all.iter_mut());
            for e in entries.filter(|e| e.path == path) {
                (e.name, e.path) = (name.clone(), new.clone());
            }
            self.queue.retain(|q| !matches!(q, Queued::Store(p) | Queued::Save(p) if *p == path));
            for q in &mut self.queue {
                if *q == Queued::Star(path.clone()) {
                    *q = Queued::Star(new.clone());
                }
            }
            if let Some(r) = self.ratings.remove(&path) {
                self.ratings.insert(new.clone(), r);
            }
            self.bucket.renamed(&path, &new);
        }
        match store::load(&new) {
            Ok(on_disk) => {
                let on_disk = on_disk.unwrap_or_default();
                if on_disk.stack != p.edits.stack {
                    // Changed while it was saving: keep the newer stack in the sidecar.
                    self.enqueue(Queued::Store(new.clone()));
                }
                p.edits = PhotoEdits { stack: p.edits.stack, ..on_disk };
            }
            Err(e) => self.error(e.to_string()),
        }
        self.edits.insert(new, p);
        if let Some(i) = index {
            self.loader.invalidate(i);
            self.thumbs.invalidate(i);
            self.sizes.unset(i);
            self.displayed.remove(&i);
            if self.original_image.as_ref().is_some_and(|o| o.job.index == i) {
                self.original_image = None;
            }
        }
    }

    /// The current photo, if the info panel shows and its fields aren't read yet (one at a
    /// time). Run [`photo_cruiser_core::info::fields`] on it, then [`State::finish_info`].
    pub fn next_info_job(&mut self) -> Option<PathBuf> {
        if !self.info_panel || self.info_running.is_some() {
            return None;
        }
        let path = self.current_path()?;
        if self.info.contains_key(path) {
            return None;
        }
        self.info_running = Some(path.to_path_buf());
        self.info_running.clone()
    }

    pub fn finish_info(&mut self, path: PathBuf, fields: Result<Vec<Field>, String>) {
        self.info_running = None;
        self.info.insert(path, fields);
    }

    /// The current photo's info fields (`None` while they're read).
    pub fn current_info(&self) -> Option<&Result<Vec<Field>, String>> {
        self.info.get(self.current_path()?)
    }

    /// What the histogram is of: the image as shown (the tool's preview, the original
    /// while it is held), or in the grid the selected photo's thumbnail.
    fn histogram_source(&self) -> Option<&Handle> {
        match self.view {
            View::Grid => self.thumbs.get(self.index)?.as_ref().ok().map(|p| &p.handle),
            View::Photo => {
                self.image_handle().filter(|_| self.shown.as_ref().is_some_and(|s| s.index == self.index))
            }
        }
    }

    /// The histogram of what the image area shows, if it is known ([`State::sync_histogram`]).
    pub fn histogram(&self) -> Option<&Histogram> {
        let (id, h) = self.histogram.as_ref()?;
        (self.histogram_source()?.id() == *id).then_some(h)
    }

    /// Count the histogram of a new image, while the info panel shows (the runtime calls
    /// it after every update).
    pub fn sync_histogram(&mut self) {
        if !self.info_panel {
            self.histogram = None;
            return;
        }
        let Some(source) = self.histogram_source() else { return };
        if self.histogram.as_ref().is_some_and(|(id, _)| *id == source.id()) {
            return;
        }
        if let Handle::Rgba { id, pixels, .. } = source {
            self.histogram = Some((*id, Histogram::of(pixels)));
        }
    }

    /// The original-decode the current photo needs: while it is held, or ahead of time for
    /// an edited photo once its own image is loaded. Call until `None`.
    pub fn next_original_job(&mut self) -> Option<OriginalJob> {
        if self.view != View::Photo || self.mode != Mode::Browse {
            return None;
        }
        let photo = self.current_path()?.to_path_buf();
        let shown = self.display_stack(self.index);
        if !shown.has_tones() || !(self.original || self.current().is_some()) {
            return None;
        }
        let path = self.edits.get(&photo).and_then(|p| p.edits.backup.clone()).unwrap_or(photo);
        let body = self.body_size();
        let side = ((body.width.max(body.height) * self.preview_scale()) as u32).min(self.max_side);
        let job = OriginalJob { index: self.index, path, side, geometry: shown.geometry() };
        if self.original_image.as_ref().is_some_and(|o| o.job == job) {
            return None;
        }
        self.original_image = Some(Original { job: job.clone(), image: None });
        Some(job)
    }

    pub fn finish_original(&mut self, job: OriginalJob, result: Loaded) {
        if let Some(o) = self.original_image.as_mut().filter(|o| o.job == job) {
            o.image = Some(result);
        }
    }

    /// The current photo's original, decoded (held or not).
    pub fn original_ready(&self) -> Option<&Handle> {
        match &self.original_image.as_ref().filter(|o| o.job.index == self.index)?.image {
            Some(Ok(p)) => Some(&p.handle),
            _ => None,
        }
    }

    /// The original, while it is held and decoded (a photo without colour edits shows as
    /// it is).
    pub fn original_handle(&self) -> Option<&Handle> {
        let o = self.original_image.as_ref().filter(|o| self.original && o.job.index == self.index)?;
        let edited = self.stack().has_tones();
        match &o.image {
            Some(Ok(p)) if edited && self.view == View::Photo && self.mode == Mode::Browse => Some(&p.handle),
            _ => None,
        }
    }

    /// What photo `index` should show: its edits, but the whole original while it is
    /// being cropped or straightened.
    fn display_stack(&self, index: usize) -> EditStack {
        let Some(path) = self.folder.as_ref().and_then(|f| f.entries.get(index)).map(|e| &e.path) else {
            return EditStack::default();
        };
        let mut stack = self.stack_of(path);
        if index == self.index && self.mode == Mode::Crop {
            stack.set_crop(None);
        }
        // Straightening shows the whole photo, unturned: the preview turns it.
        match self.tool.as_ref().filter(|p| p.index == index) {
            Some(p) => stack.shown_with(p.tool),
            None => stack,
        }
    }

    /// Reload the images whose edits (or crop mode) changed since they were rendered.
    /// The old image stays on screen until the new one is ready.
    fn sync_display(&mut self) {
        let changed: Vec<usize> =
            self.displayed.iter().filter(|(i, s)| self.display_stack(**i) != **s).map(|(i, _)| *i).collect();
        for i in changed {
            self.displayed.remove(&i);
            self.loader.invalidate(i);
        }
    }

    fn select(&mut self, index: usize) {
        if index != self.index {
            self.leave();
            self.notice = None;
            // Coming back to a photo that failed tries it again (a network share may be back).
            if self.loader.get(index).is_some_and(|r| r.is_err()) {
                self.loader.invalidate(index);
            }
        }
        let now = Instant::now();
        self.selected_at = [Some(now), self.selected_at[0]];
        self.index = index;
        self.crop.clear();
        if let Some(path) = self.current_path().map(Path::to_path_buf) {
            self.load_edits(&path);
            if self.mode == Mode::Crop {
                self.select_crop();
            }
        }
        self.waiting_since = self.trace.then_some(now);
        self.refresh();
        self.reveal();
    }

    fn trace_name(&self, index: usize) -> String {
        let name = self.folder.as_ref().and_then(|f| f.entries.get(index)).map_or("?", |e| e.name.as_str());
        format!("{} ({name})", index + 1)
    }

    /// Open a folder (in the grid), or a file's folder positioned on that file (in the photo
    /// view). Resets everything except the error log, full screen, "starred only" and "hide
    /// rejected" (switches for every folder, applied once the new folder's ratings are read).
    fn open(&mut self, path: &Path) {
        let path = source::local_path(path);
        let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        let (dir, file) = match path.is_file() {
            true => (path.parent().map_or_else(|| path.clone(), Path::to_path_buf), Some(path.clone())),
            false => (path.clone(), None),
        };
        self.loader.reset();
        self.thumbs.reset();
        self.sizes.reset(0);
        self.displayed.clear();
        self.ratings.clear();
        self.ratings_generation += 1;
        self.ratings_running = false;
        self.taken.clear();
        self.taken_cached = match &self.taken_cache {
            Some(root) => taken::load_cache(&taken::cache_file(root, &dir)),
            None => HashMap::new(),
        };
        self.all.clear();
        self.filtered = false;
        self.rejected_hidden = false;
        self.bucket_view = false;
        self.bucket_from = None;
        self.view = if file.is_some() { View::Photo } else { View::Grid };
        self.grid_offset = 0.0;
        self.scroll = Some(0.0);
        (self.shown, self.fade) = (None, None);
        self.crop.clear();
        self.mode = Mode::Browse;
        self.index = 0;
        self.folder_error = None;
        match Folder::open(&dir) {
            Ok(mut folder) => {
                // The order of the last visit, until the times taken are read again.
                let cached = &self.taken_cached;
                catalog::sort_by_taken(&mut folder.entries, |e| cached.get(&e.name).copied().flatten());
                if let Some(file) = file {
                    self.index = folder.entries.iter().position(|e| e.path == file).unwrap_or(0);
                }
                self.sizes.reset(folder.len());
                self.all = folder.entries.clone();
                self.folder = Some(folder);
                if let Some(path) = self.current_path().map(Path::to_path_buf) {
                    self.load_edits(&path);
                }
                // Edits left unsaved last time (the app was killed): save them now.
                let left = store::dirty_photos(&dir);
                if !left.is_empty() {
                    let n = left.len();
                    self.notice =
                        Some(format!("saving {n} photo{} edited last time", if n == 1 { "" } else { "s" }));
                    for path in left {
                        self.load_edits(&path);
                        self.queue_save(path);
                    }
                }
            }
            Err(e) => {
                let msg = format!("Cannot open folder: {e}");
                self.folder = Some(Folder { path: dir, entries: Vec::new() });
                self.folder_error = Some(msg.clone());
                self.error(msg);
            }
        }
    }

    /// Show the bucket's photos and videos in the grid, like a folder: by the time taken
    /// once that is read, else in the order they were added. Files gone since (deleted,
    /// a share not mounted) are left out, with a notice; they stay in the bucket.
    fn open_bucket(&mut self) {
        self.loader.reset();
        self.thumbs.reset();
        self.displayed.clear();
        self.ratings.clear();
        self.ratings_generation += 1;
        self.ratings_running = false;
        self.taken.clear();
        self.taken_cached = HashMap::new();
        self.filtered = false;
        self.rejected_hidden = false;
        self.bucket_view = true;
        self.view = View::Grid;
        self.grid_offset = 0.0;
        self.scroll = Some(0.0);
        (self.shown, self.fade) = (None, None);
        self.crop.clear();
        self.mode = Mode::Browse;
        self.index = 0;
        self.folder_error = None;
        let (entries, gone): (Vec<_>, Vec<_>) = self
            .bucket
            .paths
            .iter()
            .map(|p| Entry {
                name: p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
                path: p.clone(),
            })
            .partition(|e| e.path.is_file());
        if !gone.is_empty() {
            let n = gone.len();
            self.notice = Some(format!("{n} file{} in the bucket can't be found", plural(n)));
        }
        self.sizes.reset(entries.len());
        self.all = entries.clone();
        self.folder = Some(Folder { path: PathBuf::new(), entries });
        if let Some(path) = self.current_path().map(Path::to_path_buf) {
            self.load_edits(&path);
        }
    }

    /// The open folder; `None` while the bucket shows.
    pub fn open_dir(&self) -> Option<&Path> {
        self.folder.as_ref().filter(|_| !self.bucket_view).map(|f| f.path.as_path())
    }

    /// The current photo is in the bucket.
    pub fn in_bucket(&self) -> bool {
        self.current_path().is_some_and(|p| self.bucket.contains(p))
    }

    /// The photo at `index` is in the bucket.
    pub fn in_bucket_at(&self, index: usize) -> bool {
        self.folder.as_ref().and_then(|f| f.entries.get(index)).is_some_and(|e| self.bucket.contains(&e.path))
    }

    /// What zoom depends on: the photo, the view, crop mode and the photo's shape.
    fn zoom_key(&self) -> (usize, View, Mode, EditStack) {
        (self.index, self.view, self.mode, self.display_stack(self.index).geometry())
    }

    /// The image area (from 0, 0) and the current photo's source size, if zoom applies: one
    /// photo shows, not in crop mode.
    fn zoom_geometry(&self) -> Option<(Rect, Size)> {
        let ok = self.view == View::Photo && self.mode == Mode::Browse;
        let source = self.picture().map(Picture::source_size).filter(|_| ok)?;
        let body = self.body_size();
        Some((Rect::new(0.0, 0.0, body.width, body.height), source))
    }

    /// While zoomed in: how big the photo shows, in percent of its actual pixels.
    pub fn zoom_percent(&self) -> Option<f32> {
        let (bounds, source) = self.zoom_geometry().filter(|_| !self.zoom.is_fit())?;
        Some(self.zoom.map(bounds, source).scale * 100.0)
    }

    /// Source size of the current photo (zero without one).
    fn image_size(&self) -> Size {
        self.picture().map(Picture::source_size).unwrap_or_default()
    }

    /// The crop's width / height on the current photo; `None` for a free crop.
    pub fn crop_ratio(&self) -> Option<f32> {
        self.crop.aspect.ratio(self.image_size(), self.crop.swapped)
    }

    /// Mouse event for the crop tool (ignored outside crop mode or without an image).
    pub fn crop_mouse(&mut self, kind: MouseKind, p: Point, tol: f32) {
        if self.mode != Mode::Crop {
            return;
        }
        if let Some(size) = self.picture().map(Picture::source_size) {
            self.crop.mouse(kind, p, tol, size);
        }
    }

    /// The next decode to start, with the file to decode (the original, for a full
    /// decode) and the edits to render, while a loader slot is free. Call until `None`.
    pub fn next_job(&mut self) -> Option<LoadJob> {
        let job = self.loader.next_job(self.index, self.len())?;
        if self.trace {
            self.job_started.push((job, Instant::now()));
        }
        let photo = self.folder.as_ref()?.entries.get(job.index)?.path.clone();
        self.load_edits(&photo);
        let stack = self.display_stack(job.index);
        let path = match (job.kind, &self.edits[&photo].edits.backup) {
            (Kind::Full, Some(backup)) => backup.clone(),
            _ => photo,
        };
        if job.kind == Kind::Full {
            self.displayed.insert(job.index, stack.clone());
        }
        Some(LoadJob { job, path, stack })
    }

    /// The next grid thumbnail to decode (`job.side` is the side to decode at), while the
    /// grid shows and a slot is free. Call until `None`.
    pub fn next_thumb_job(&mut self) -> Option<(ThumbJob, PathBuf)> {
        if self.view != View::Grid {
            return None;
        }
        let visible = self.visible();
        // Justified rows reflow as sizes come in: thumbnails wait for those on screen, so
        // they appear in place instead of jumping around as each one lands.
        if self.layout == grid::Layout::Justified && !self.sizes.probed(visible.clone()) {
            return None;
        }
        let job = self.thumbs.next_job(visible, self.len(), self.layout.thumb_side())?;
        let path = self.folder.as_ref()?.entries.get(job.index)?.path.clone();
        Some((job, path))
    }

    pub fn finish_thumb(&mut self, job: ThumbJob, result: Loaded) {
        // The thumbnail knows its photo's size: no need to wait for the probe.
        let source = result.as_ref().ok().map(|p| p.source);
        if self.thumbs.finish(job, result)
            && let Some(size) = source
            && self.sizes.get(job.index).is_none()
        {
            self.sizes.set(job.index, size);
        }
    }

    /// The next chunk of photo sizes to probe, while the justified layout is on and a slot
    /// is free. Call until `None`.
    pub fn next_size_job(&mut self) -> Option<(SizeJob, Vec<PathBuf>)> {
        if self.layout != grid::Layout::Justified {
            return None;
        }
        let job = self.sizes.next_job(self.visible())?;
        let entries = &self.folder.as_ref()?.entries[job.items.clone()];
        let paths = entries.iter().map(|e| e.path.clone()).collect();
        Some((job, paths))
    }

    /// The justified rows reflow as sizes come in: a current photo on screen stays there.
    pub fn finish_sizes(&mut self, job: &SizeJob, results: &[Option<(u32, u32)>]) {
        let shown = self.visible().contains(&self.index);
        if self.sizes.finish(job, results) && shown {
            self.reveal();
        }
    }

    /// Every photo's rating is known.
    pub fn ratings_read(&self) -> bool {
        self.all.iter().all(|e| self.ratings.contains_key(&e.path))
    }

    /// The current photo is starred (`None` while its rating is read).
    pub fn star(&self) -> Option<bool> {
        self.current_path().and_then(|p| self.ratings.get(p)).map(|r| rating::is_starred(*r))
    }

    /// The current photo is rejected (`None` while its rating is read).
    pub fn rejected(&self) -> Option<bool> {
        self.current_path().and_then(|p| self.ratings.get(p)).map(|r| rating::is_rejected(*r))
    }

    /// Photo `index` (of [`State::folder`]) is starred, as far as known.
    pub fn starred(&self, index: usize) -> bool {
        self.rating_at(index).is_some_and(rating::is_starred)
    }

    /// Photo `index` (of [`State::folder`]) is rejected, as far as known.
    pub fn rejected_at(&self, index: usize) -> bool {
        self.rating_at(index).is_some_and(rating::is_rejected)
    }

    fn rating_at(&self, index: usize) -> Option<i8> {
        let path = self.folder.as_ref().and_then(|f| f.entries.get(index)).map(|e| &e.path);
        path.and_then(|p| self.ratings.get(p)).copied()
    }

    /// The next photos whose ratings to read (those on screen first, then in order), one
    /// job at a time. Run [`rating_job`], then [`State::finish_ratings`].
    pub fn next_rating_job(&mut self) -> Option<RatingJob> {
        if self.ratings_running {
            return None;
        }
        let shown = self.folder.as_ref().map(|f| {
            let v = self.visible();
            let v = v.start.min(f.len())..v.end.min(f.len());
            let at = self.index.min(f.len().saturating_sub(1))..(self.index + 1).min(f.len());
            f.entries[at].iter().chain(&f.entries[v]).collect::<Vec<_>>()
        });
        // A rating set by a star key isn't read, but the time taken still is.
        let unknown = |e: &&Entry| !self.taken.contains_key(&e.path);
        let mut paths: Vec<PathBuf> = Vec::new();
        for e in shown.unwrap_or_default().into_iter().chain(&self.all).filter(unknown) {
            if !paths.contains(&e.path) {
                paths.push(e.path.clone());
            }
            if paths.len() == RATING_CHUNK {
                break;
            }
        }
        if paths.is_empty() {
            return None;
        }
        self.ratings_running = true;
        Some(RatingJob { generation: self.ratings_generation, paths })
    }

    /// Ratings and times taken read. A rating set meanwhile (the star toggled) stays. Once
    /// all are known, the folder takes the order they were taken in, and a waiting filter
    /// applies.
    pub fn finish_ratings(&mut self, job: &RatingJob, results: &[(i8, Option<u64>)]) {
        if job.generation != self.ratings_generation {
            return;
        }
        self.ratings_running = false;
        for (p, (r, t)) in job.paths.iter().zip(results) {
            self.ratings.entry(p.clone()).or_insert(*r);
            self.taken.insert(p.clone(), *t);
        }
        self.sync_order();
        self.sync_filter();
    }

    /// Once every photo's time taken is read: remember the times for the next visit, and
    /// put the folder in their order ([`catalog::sort_by_taken`]); the current photo stays
    /// current. Not while a tool is open on a photo: then when it closes.
    fn sync_order(&mut self) {
        if self.all.is_empty() || !self.all.iter().all(|e| self.taken.contains_key(&e.path)) {
            return;
        }
        let times: HashMap<String, Option<u64>> =
            self.all.iter().map(|e| (e.name.clone(), self.taken[&e.path])).collect();
        if times != self.taken_cached {
            if let (Some(root), Some(f)) = (&self.taken_cache, self.open_dir()) {
                // Only the next visit's first order depends on it: an error is no matter.
                let _ = taken::save_cache(&taken::cache_file(root, f), &times);
            }
            self.taken_cached = times;
        }
        if self.tool.is_some() {
            return;
        }
        let mut sorted = self.all.clone();
        catalog::sort_by_taken(&mut sorted, |e| self.taken[&e.path]);
        if sorted != self.all {
            self.all = sorted;
            self.relist(self.filtered, self.rejected_hidden);
        }
    }

    /// Make the folder's list match [`State::starred_only`] and [`State::hide_rejected`]
    /// (once every rating is known). The current photo stays current if it is still listed,
    /// else the next one listed is. Thumbnails and sizes are kept; a photo unstarred or
    /// rejected while a filter is on stays listed until a filter is switched again.
    fn sync_filter(&mut self) {
        let want = (self.starred_only, self.hide_rejected);
        if (self.filtered, self.rejected_hidden) == want || (self.reading_ratings() && !self.ratings_read()) {
            return;
        }
        self.relist(want.0, want.1);
    }

    /// A filter waits for the ratings to be read.
    fn reading_ratings(&self) -> bool {
        (self.starred_only && !self.filtered) || (self.hide_rejected && !self.rejected_hidden)
    }

    /// List [`State::all`] again: only the starred photos if `filtered`, without the
    /// rejected ones if `no_rejected`. The current photo stays current if it is still
    /// listed, else the next one listed is.
    fn relist(&mut self, filtered: bool, no_rejected: bool) {
        let Some(old) = self.folder.as_ref().map(|f| f.entries.clone()) else { return };
        self.leave();
        self.close_tool();
        (self.filtered, self.rejected_hidden) = (filtered, no_rejected);
        let rating = |e: &Entry| self.ratings.get(&e.path).copied();
        let entries: Vec<Entry> = self
            .all
            .iter()
            .filter(|e| !filtered || rating(e).is_some_and(rating::is_starred))
            .filter(|e| !no_rejected || !rating(e).is_some_and(rating::is_rejected))
            .cloned()
            .collect();
        let new_at: HashMap<&Path, usize> =
            entries.iter().enumerate().map(|(i, e)| (e.path.as_path(), i)).collect();
        let to = |i: usize| old.get(i).and_then(|e| new_at.get(e.path.as_path()).copied());
        // The current photo, else the first listed after it, else the last.
        let current = old.get(self.index).map(|e| e.path.as_path());
        let from = current.and_then(|c| self.all.iter().position(|e| e.path == c)).unwrap_or(0);
        let index = self.all[from.min(self.all.len())..]
            .iter()
            .find_map(|e| new_at.get(e.path.as_path()).copied())
            .unwrap_or(entries.len().saturating_sub(1));
        self.thumbs.remap(to);
        self.sizes.remap(entries.len(), to);
        if let Some(sh) = &mut self.shown {
            match to(sh.index) {
                Some(i) => sh.index = i,
                None => (self.shown, self.fade) = (None, None),
            }
        }
        self.loader.reset();
        self.displayed.clear();
        (self.original_image, self.preview, self.top, self.under) = (None, None, None, None);
        if let Some(f) = &mut self.folder {
            f.entries = entries;
        }
        self.index = index;
        self.crop.clear();
        if let Some(path) = self.current_path().map(Path::to_path_buf) {
            self.load_edits(&path);
            if self.mode == Mode::Crop {
                self.select_crop();
            }
        }
        self.refresh();
        self.grid_offset = 0.0;
        self.scroll = Some(0.0);
        self.reveal();
    }

    pub fn finish(&mut self, job: Job, result: Loaded) {
        let fresh = self.loader.finish(job, result);
        if self.trace {
            let started = self.job_started.iter().position(|(j, _)| *j == job);
            let took = started.map_or(0.0, |i| self.job_started.remove(i).1.elapsed().as_secs_f64() * 1000.0);
            let what = match (fresh, job.kind, self.loader.preview(job.index)) {
                (false, ..) => "dropped stale",
                (true, Kind::Full, _) => "decoded",
                (true, Kind::Preview, Some(Ok(_))) => "preview read",
                (true, Kind::Preview, _) => "no preview in",
            };
            eprintln!("trace: {what} {} in {took:.0} ms", self.trace_name(job.index));
        }
        if fresh && job.index == self.index {
            self.refresh();
            self.sync_tool();
        }
        self.sync_under();
    }

    /// Integer source-pixel selection.
    pub fn crop_pixels(&self) -> Option<PixelRect> {
        self.crop.selection?.to_pixels(self.picture()?.source)
    }

    pub fn title(&self) -> String {
        match &self.folder {
            Some(_) if self.bucket_view => "PhotoCruiser: Bucket".into(),
            Some(f) => format!("PhotoCruiser: {}", tilde(&f.path)),
            None => "PhotoCruiser".into(),
        }
    }

    /// `[name · ]i / N[ · crop W×H @ X,Y]` (the name only while names are shown); empty
    /// without a current file.
    pub fn status(&self) -> String {
        let Some(name) = self.current_name() else {
            return match self.reading_ratings() {
                true => "Reading stars…".into(),
                false => String::new(),
            };
        };
        let mut s = match self.names {
            true => format!("{name} · {}", self.position()),
            false => self.position(),
        };
        if self.quitting {
            let n = self.saving().len();
            return format!("Saving {n} photo{}…", if n == 1 { "" } else { "s" });
        }
        match (self.star(), self.filtered) {
            (Some(true), false) => s += " · starred",
            (Some(false), true) => s += " · star removed",
            _ => {}
        }
        if self.rejected() == Some(true) {
            s += " · rejected";
        }
        match (self.in_bucket(), self.bucket_view) {
            (true, false) => s += " · in bucket",
            (false, true) => s += " · out of the bucket",
            _ => {}
        }
        match &self.playback {
            Some(p) if !p.ready => s += " · video, starting…",
            Some(p) if p.ended => s += " · video, ended, Enter plays it again",
            Some(p) if p.playing => {
                s += &format!(
                    " · video, playing {} / {}",
                    duration_text(p.position),
                    duration_text(p.duration)
                );
            }
            Some(_) => s += " · video, paused",
            None if self.is_video() => s += " · video, Enter plays it",
            None => {}
        }
        if self.playback.as_ref().is_some_and(|p| p.muted) {
            s += ", muted";
        }
        if self.original_handle().is_some() {
            s += " · original colours, without colour edits";
        }
        if let Some(pct) = self.zoom_percent() {
            s += &format!(" · zoom {pct:.0}%");
        }
        if let Some(px) = self.crop_pixels() {
            s += &format!(" · crop {px}");
        } else if self.mode == Mode::Crop {
            s += " · crop: drag on the image (Esc to leave)";
        }
        if self.reading_ratings() {
            s += " — reading stars…";
        }
        if let Some(e) = self.current_path().and_then(|p| self.save_failed.get(p)) {
            s += &format!(" — not saved: {e}");
        } else if let Some(notice) = &self.notice {
            s += &format!(" — {notice}");
        } else if !self.saving().is_empty() {
            s += " — saving…";
        }
        s
    }

    /// `i / N`, 1-based (`0 / 0` when empty); `i / N starred` while only starred photos
    /// show, `i / N not rejected` while the rejected ones are hidden.
    pub fn position(&self) -> String {
        let i = if self.len() == 0 { 0 } else { self.index + 1 };
        let starred = match (self.filtered, self.rejected_hidden) {
            (true, _) => " starred",
            (false, true) => " not rejected",
            (false, false) => "",
        };
        let bucket = if self.bucket_view { " in bucket" } else { "" };
        format!("{i} / {}{starred}{bucket}", self.len())
    }

    /// Machine-readable snapshot (script mode `--dump-state`).
    pub fn dump(&self, window: Option<WindowSize>, shot: Option<&Path>) -> Dump {
        let mut errors = self.errors.clone();
        if let Some(Err(e)) = self.current() {
            errors.push(e.clone());
        }
        Dump {
            video: self.is_video(),
            played: self.played.iter().map(|p| p.display().to_string()).collect(),
            playback: self.playback.clone(),
            folder: self.open_dir().map(|f| f.display().to_string()),
            bucket_view: self.bucket_view,
            bucket: self.bucket.paths.iter().map(|p| p.display().to_string()).collect(),
            in_bucket: self.in_bucket(),
            count: self.len(),
            index: self.index,
            position: self.position(),
            file: self.current_path().map(|p| p.display().to_string()),
            view: self.view,
            mode: self.mode,
            fullscreen: self.fullscreen,
            menu: self.menu,
            menu_focus: self.menu_focus,
            help: self.help,
            about: self.about,
            aspect: self.crop.aspect,
            aspect_swapped: self.crop.swapped,
            aspect_input: self.aspect_input.clone(),
            palette: self.palette.clone(),
            palette_items: match self.palette {
                Some(_) => palette::filtered(self).into_iter().map(|c| c.label).collect(),
                None => Vec::new(),
            },
            names: self.names,
            layout: self.layout,
            edits_panel: self.edits_panel,
            info_panel: self.info_panel,
            tree: self.tree_panel,
            tree_focus: self.tree_focus,
            tree_cursor: self.tree.cursor().map(|p| p.display().to_string()),
            tree_rows: match self.tree_panel {
                true => {
                    self.tree.rows().iter().map(|r| format!("{}{}", "  ".repeat(r.depth), r.name)).collect()
                }
                false => Vec::new(),
            },
            info: match self.current_info() {
                Some(Ok(fields)) if self.info_panel => {
                    fields.iter().map(|f| format!("{}: {}", f.label, f.value)).collect()
                }
                _ => Vec::new(),
            },
            crop: self.crop_pixels(),
            title: self.title(),
            status: self.status(),
            loading: self.current_path().is_some() && self.current().is_none(),
            display: self.display(),
            edits: self.stack().ops,
            tool: self.tool.as_ref().map(|p| ToolDump {
                tool: p.tool,
                value: p.value(&self.stack()),
                opening: p.opening,
                dragging: p.drag.is_some(),
            }),
            preview: self.preview.as_ref().is_some_and(|p| p.index == self.index),
            underlay: self.underlay().is_some(),
            original: self.original_handle().is_some(),
            zoom: self.zoom,
            star: self.star(),
            rejected: self.rejected(),
            starred_only: self.starred_only,
            filtered: self.filtered,
            hide_rejected: self.hide_rejected,
            rejected_hidden: self.rejected_hidden,
            dirty: self.dirty(),
            saved: self
                .current_path()
                .and_then(|p| self.edits.get(p))
                .and_then(|p| p.edits.saved.clone())
                .map(|s| s.ops),
            saving: self.saving().iter().map(|p| p.display().to_string()).collect(),
            backup: self.backup().map(|b| b.display().to_string()),
            errors,
            window,
            shot: shot.map(|p| p.display().to_string()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct WindowSize {
    pub width: f32,
    pub height: f32,
}

/// The `--dump-state` JSON.
#[derive(Debug, Serialize)]
pub struct Dump {
    /// The current entry is a video.
    pub video: bool,
    /// Videos sent to the video player, in order (script mode doesn't start it).
    pub played: Vec<String>,
    /// The video playing in the photo view.
    pub playback: Option<Playback>,
    /// The open folder (`null` while the bucket shows).
    pub folder: Option<String>,
    /// The bucket shows in place of a folder.
    pub bucket_view: bool,
    /// The bucket's files, in the order they were added.
    pub bucket: Vec<String>,
    /// The current photo is in the bucket.
    pub in_bucket: bool,
    pub count: usize,
    /// 0-based.
    pub index: usize,
    /// `i / N`, 1-based.
    pub position: String,
    pub file: Option<String>,
    pub view: View,
    pub mode: Mode,
    pub fullscreen: bool,
    pub menu: bool,
    pub menu_focus: Option<usize>,
    pub help: bool,
    pub about: bool,
    /// The crop's aspect: `original`, `free`, `W:H`.
    pub aspect: Aspect,
    /// The aspect turned portrait ↔ landscape.
    pub aspect_swapped: bool,
    /// The custom aspect field's text, while it shows.
    pub aspect_input: Option<String>,
    /// The command palette, while it shows.
    pub palette: Option<Palette>,
    /// Its rows (the commands matching its query).
    pub palette_items: Vec<String>,
    pub names: bool,
    pub layout: grid::Layout,
    /// The edits panel shows.
    pub edits_panel: bool,
    /// The info panel shows.
    pub info_panel: bool,
    /// The folder tree shows / has the keyboard.
    pub tree: bool,
    pub tree_focus: bool,
    /// The folder under the tree's cursor.
    pub tree_cursor: Option<String>,
    /// The tree's rows as they show: names, indented two spaces a level.
    pub tree_rows: Vec<String>,
    /// Its fields of the current photo (`"Label: value"`), once read.
    pub info: Vec<String>,
    /// Integer source pixels.
    pub crop: Option<PixelRect>,
    pub title: String,
    pub status: String,
    /// The current image is still decoding.
    pub loading: bool,
    pub display: Display,
    /// The current photo's edit stack.
    pub edits: Vec<Op>,
    /// The open one-slider tool.
    pub tool: Option<ToolDump>,
    /// The image area shows the tool's live preview.
    pub preview: bool,
    /// The image the main one replaced still shows under it: the main one isn't
    /// confirmed on the GPU yet (no blank frames while it uploads).
    pub underlay: bool,
    /// The original colours show, without colour edits (held: `show_original`).
    pub original: bool,
    /// How far the photo is zoomed in (scale 1: the whole photo).
    pub zoom: Zoom,
    /// It is starred (`null` while its rating is read).
    pub star: Option<bool>,
    /// It is rejected (`null` while its rating is read).
    pub rejected: Option<bool>,
    /// Only starred photos are asked for (`starred_only`) / listed (`filtered`).
    pub starred_only: bool,
    pub filtered: bool,
    /// Rejected photos are asked to be left out (`hide_rejected`) / are left out
    /// (`rejected_hidden`).
    pub hide_rejected: bool,
    pub rejected_hidden: bool,
    /// Its edits differ from what its file was saved with.
    pub dirty: bool,
    /// The stack its file was saved with (`null`: never saved).
    pub saved: Option<Vec<Op>>,
    /// Photos queued for saving.
    pub saving: Vec<String>,
    /// The backup of its original, if it was saved.
    pub backup: Option<String>,
    pub errors: Vec<String>,
    /// Logical size of the window (from the screenshot or `window::size`).
    pub window: Option<WindowSize>,
    pub shot: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ToolDump {
    pub tool: Tool,
    /// What the slider shows.
    pub value: f32,
    /// The value it opened at (`null` while the photo loads).
    pub opening: Option<f32>,
    pub dragging: bool,
}

/// Actions that change or show a photo's edits: nothing to do on a video.
fn edits(action: &Action) -> bool {
    matches!(
        action,
        Action::ToggleCrop
            | Action::SetCrop(_)
            | Action::ApplyCrop
            | Action::OpenTool { .. }
            | Action::DragAdjust { .. }
            | Action::SetAdjust { .. }
            | Action::StepAdjust { .. }
            | Action::AutoAdjust
            | Action::NeutralAdjust
            | Action::RotateRight
            | Action::RotateLeft
            | Action::ResetEdits
            | Action::RemoveEdit { .. }
            | Action::Revert
            | Action::Save
            | Action::Undo
            | Action::Redo
            | Action::ShowOriginal { on: true }
    )
}

/// `"s"` unless `n` is 1.
fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

/// To 0.1 (a video's position: the dump doesn't churn with every frame).
fn round_tenth(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}

/// `path` for display, with the home directory shortened to `~`.
pub fn tilde(path: &Path) -> String {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    match home.as_deref().and_then(|h| path.strip_prefix(h).ok()) {
        Some(rest) if rest.as_os_str().is_empty() => "~".into(),
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}
