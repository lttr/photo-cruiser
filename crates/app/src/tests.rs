//! Tests.
//!
//! - `update_*`: the [`State`] model driven by [`Action`]s directly, decodes run
//!   synchronously. No iced runtime.
//! - The rest: headless end-to-end tests with `iced_test`. The real program
//!   (boot/update/view/title/theme) runs in an `Emulator`, which executes Tasks on the
//!   app's executor, so decoding is real, on threads. Mouse input (menu clicks,
//!   drags) goes through `Emulator::run` with `Instruction`s: raw iced mouse events
//!   dispatched through the real widget tree. Keys: iced_test has no arrow keys in its
//!   instructions, so they are tapped on a `Simulator` built on the emulator's current
//!   view; the messages the canvas publishes are fed to `Emulator::update`.
//!   Not covered: winit (OS events → iced events) and the window surface — that is what
//!   script mode (`just shot`) is for.

use crate::action::Action;
use crate::app::{self, Config};
use crate::crop_overlay::Modes;
use crate::grid::Layout;
use crate::message::Message;
use crate::settings::Settings;
use crate::state::{
    Display, Effect, Mode, State, VideoCmd, View, decode_job, io_job, original_job, rating_job, size_job,
    thumb_job,
};
use iced::futures::channel::mpsc;
use iced::keyboard::{Key, key::Named};
use iced::mouse::Button;
use iced::{Point, Program, Rectangle, Size};
use iced_test::emulator::{self, Emulator};
use iced_test::instruction::{self, Interaction, Keyboard, Mouse, Target};
use iced_test::selector::{self, Candidate};
use iced_test::{Instruction, Simulator};
use photo_cruiser_core::geom::{PixelRect, fit_rect};
use photo_cruiser_core::loader::Kind;
use photo_cruiser_core::{Folder, Rect, Tool};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const SIZE: Size = Size::new(1000.0, 750.0);
/// The headless wgpu backend caps textures at 2048 px.
const TEST_MAX_SIDE: u32 = 2048;
const TIMEOUT: Duration = Duration::from_secs(20);

/// A copy of `fixtures/` for this test (each test runs on its own thread): leaving an
/// edited photo saves it, and nothing may ever be saved into `fixtures/`.
fn fixtures() -> PathBuf {
    thread_local! {
        static COPY: tempfile::TempDir = {
            let dir = tempfile::tempdir().unwrap();
            copy_dir(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures"), dir.path());
            dir
        };
    }
    COPY.with(|d| d.path().canonicalize().unwrap())
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap().flatten() {
        let target = to.join(e.file_name());
        if e.file_type().unwrap().is_dir() {
            copy_dir(&e.path(), &target);
        } else {
            std::fs::copy(e.path(), target).unwrap();
        }
    }
}

fn names() -> Vec<String> {
    Folder::open(fixtures()).unwrap().entries.into_iter().map(|e| e.name).collect()
}

// ---------------------------------------------------------------------------------------
// Pure update tests

/// Run decodes (and grid thumbnails, size probes) synchronously until the loader is idle.
fn settle(s: &mut State) {
    while let Some((job, paths)) = s.next_size_job() {
        s.finish_sizes(&job, &size_job(&paths));
    }
    loop {
        while let Some(io) = s.next_io() {
            s.finish_io(io_job(io));
        }
        while let Some(load) = s.next_job() {
            let r = decode_job(&load, s.max_side);
            s.finish(load.job, r);
        }
        while let Some((job, path)) = s.next_thumb_job() {
            s.finish_thumb(job, thumb_job(&path, job.side));
        }
        while let Some(job) = s.next_original_job() {
            let r = original_job(&job);
            s.finish_original(job, r);
        }
        while let Some(job) = s.next_rating_job() {
            let r = rating_job(&job.paths);
            s.finish_ratings(&job, &r);
        }
        while let Some(target) = s.tree.next_job() {
            let r = crate::state::tree_job(&target);
            s.finish_tree(target, r);
        }
        while let Some(path) = s.next_info_job() {
            let r = photo_cruiser_core::info::fields(&path).map_err(|e| e.to_string());
            s.finish_info(path, r);
        }
        s.sync_histogram();
        if s.is_idle() {
            break;
        }
    }
}

/// No fades: they would make `is_idle` time-dependent. File names on (most checks read
/// them from the status line).
fn opened(path: &Path) -> State {
    let mut s = State::new(TEST_MAX_SIDE, Duration::ZERO);
    s.names = true;
    assert_eq!(s.apply(&Action::Open { path: path.into() }), Effect::None);
    settle(&mut s);
    s
}

/// `jpeg` with EXIF `DateTimeOriginal` `taken` (`2026:08:15 10:00:00`).
fn with_taken(jpeg: &[u8], taken: &str) -> Vec<u8> {
    let mut tiff = b"II*\0".to_vec();
    tiff.extend(8u32.to_le_bytes());
    // IFD0: the pointer to the EXIF IFD, at 26; that one's DateTimeOriginal, at 44.
    for (tag, typ, count, value) in [(0x8769u16, 4u16, 1u32, 26u32), (0x9003, 2, 20, 44)] {
        tiff.extend(1u16.to_le_bytes());
        tiff.extend(tag.to_le_bytes());
        tiff.extend(typ.to_le_bytes());
        tiff.extend(count.to_le_bytes());
        tiff.extend(value.to_le_bytes());
        tiff.extend(0u32.to_le_bytes());
    }
    tiff.extend(taken.as_bytes());
    tiff.push(0);
    let mut seg = vec![0xFF, 0xE1];
    seg.extend(((2 + 6 + tiff.len()) as u16).to_be_bytes());
    seg.extend(b"Exif\0\0");
    seg.extend(tiff);
    [&jpeg[..2], &seg, &jpeg[2..]].concat()
}

fn listed(s: &State) -> Vec<String> {
    s.folder.as_ref().unwrap().entries.iter().map(|e| e.name.clone()).collect()
}

/// A folder takes the order its photos were taken in once the times are read (the current
/// photo stays current); the next visit starts in that order. A tool open holds it back.
#[test]
fn update_order_by_time_taken() {
    let dir = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let jpeg = std::fs::read(fixtures().join("img2.jpg")).unwrap();
    for (name, taken) in [("DSC_0001.jpg", "12"), ("DSC_0002.jpg", "11"), ("DSC_0003.jpg", "10")] {
        std::fs::write(dir.path().join(name), with_taken(&jpeg, &format!("2026:01:01 {taken}:00:00")))
            .unwrap();
    }
    std::fs::write(dir.path().join("IMG20260101090000.jpg"), &jpeg).unwrap(); // no EXIF: its name
    std::fs::write(dir.path().join("DSC_0004.jpg"), with_taken(&jpeg, "0000:00:00 00:00:00")).unwrap();
    let by_name = ["IMG20260101090000.jpg", "DSC_0001.jpg", "DSC_0002.jpg", "DSC_0003.jpg", "DSC_0004.jpg"];
    let taken = ["IMG20260101090000.jpg", "DSC_0003.jpg", "DSC_0002.jpg", "DSC_0001.jpg", "DSC_0004.jpg"];

    let mut s = State::new(TEST_MAX_SIDE, Duration::ZERO);
    s.taken_cache = Some(cache.path().to_path_buf());
    s.apply(&Action::Open { path: dir.path().join("DSC_0001.jpg") });
    assert_eq!(listed(&s), by_name, "before the times are read: by the time in the name");
    assert_eq!(s.index, 1);
    // A tool open holds the order back; closing it applies it.
    s.apply(&Action::OpenTool { tool: Tool::Exposure });
    settle(&mut s);
    assert_eq!(listed(&s), by_name, "not under an open tool");
    s.apply(&Action::CancelTool);
    assert_eq!(listed(&s), taken);
    assert_eq!(s.current_path(), Some(dir.path().join("DSC_0001.jpg").as_path()), "the same photo");
    assert_eq!(s.index, 3);
    assert!(s.errors.is_empty(), "{:?}", s.errors);

    // The next visit: in that order at once.
    let mut s = State::new(TEST_MAX_SIDE, Duration::ZERO);
    s.taken_cache = Some(cache.path().to_path_buf());
    s.apply(&Action::Open { path: dir.path().into() });
    assert_eq!(listed(&s), taken, "from the cache");
    // Without a cache (script mode, tests): by name until read.
    let mut s = State::new(TEST_MAX_SIDE, Duration::ZERO);
    s.apply(&Action::Open { path: dir.path().into() });
    assert_eq!(listed(&s), by_name);
    settle(&mut s);
    assert_eq!(listed(&s), taken);
}

#[test]
fn update_browse_and_goto_bounds() {
    let mut s = opened(&fixtures());
    assert_eq!((s.len(), s.index, s.position()), (9, 0, "1 / 9".into()));
    assert_eq!(s.status(), "img1.png · 1 / 9");
    assert_eq!(s.title(), format!("PhotoCruiser: {}", crate::state::tilde(&fixtures())));
    s.apply(&Action::Prev);
    assert_eq!(s.index, 0);
    s.apply(&Action::Goto { index: 8 });
    settle(&mut s);
    assert_eq!(s.current_name(), Some("img12-broken.jpg"));
    assert!(s.current().unwrap().as_ref().is_err_and(|e| e.contains("damaged")), "{:?}", s.current());
    s.apply(&Action::Next); // clamps
    assert_eq!(s.index, 8);
    assert!(s.errors.is_empty());
    s.apply(&Action::Goto { index: 9 }); // out of range: rejected, logged
    assert_eq!(s.index, 8);
    assert_eq!(s.errors.len(), 1, "{:?}", s.errors);
    // The broken current image is reported in the dump, not as a crash.
    let dump = s.dump(None, None);
    assert_eq!(dump.errors.len(), 2);
    assert_eq!(s.apply(&Action::Quit), Effect::Quit);
}

#[test]
fn update_crop_aspect() {
    use photo_cruiser_core::crop::Aspect;
    let mut s = opened(&fixtures()); // img1.png, 320×240
    assert_eq!(
        (s.crop.aspect, s.crop_ratio()),
        (Aspect::Original, Some(4.0 / 3.0)),
        "the photo's by default"
    );
    s.apply(&Action::SetCrop(Rect::new(0.0, 0.0, 200.0, 200.0)));
    s.apply(&Action::SetAspect { aspect: Aspect::Ratio { w: 16.0, h: 9.0 } });
    let px = s.crop_pixels().unwrap();
    assert!((px.w as f32 / px.h as f32 - 16.0 / 9.0).abs() < 0.02, "{px}");
    s.apply(&Action::SwapAspect);
    assert_eq!(s.crop_ratio(), Some(9.0 / 16.0));
    s.apply(&Action::ToggleCustomAspect);
    assert_eq!(s.aspect_input.as_deref(), Some(""), "field opens empty for a preset");
    s.apply(&Action::Next);
    assert_eq!(s.aspect_input, None, "any other action closes it");
    let v = serde_json::to_value(s.dump(None, None)).unwrap();
    assert_eq!((v["aspect"].as_str(), v["aspect_swapped"].as_bool()), (Some("16:9"), Some(true)));
    s.apply(&Action::NextAspect);
    assert_eq!(s.crop.aspect, Aspect::Original, "a preset after the last one wraps");
    // The ratio follows each photo: img3 is portrait.
    s.apply(&Action::Goto { index: 2 });
    settle(&mut s);
    assert_eq!(s.crop_ratio(), Some(4.0 / 3.0), "swapped: portrait photo, landscape crop");
}

#[test]
fn update_set_crop_clamps_and_modes() {
    let mut s = opened(&fixtures()); // img1.png, 320×240
    s.apply(&Action::SetCrop(Rect::new(300.0, 200.0, 100.0, 100.0)));
    assert_eq!(s.mode, Mode::Crop, "set_crop turns crop mode on");
    assert_eq!(s.crop_pixels(), Some(PixelRect { x: 300, y: 200, w: 20, h: 40 }));
    assert_eq!(s.status(), "img1.png · 1 / 9 · crop 20×40 @ 300,200");
    s.apply(&Action::ClearCrop);
    assert_eq!((s.mode, s.crop_pixels()), (Mode::Crop, None));
    s.apply(&Action::SetCrop(Rect::new(500.0, 0.0, 10.0, 10.0))); // fully outside
    assert_eq!(s.crop_pixels(), None);
    assert_eq!(s.errors.len(), 1);
    s.apply(&Action::SetCrop(Rect::new(10.0, 10.0, 50.0, 50.0)));
    s.apply(&Action::Next); // navigation drops the selection, keeps the mode, preselects
    assert_eq!((s.mode, s.crop_pixels()), (Mode::Crop, Some(PixelRect { x: 0, y: 0, w: 320, h: 240 })));
    s.apply(&Action::ToggleCrop);
    assert_eq!(s.mode, Mode::Browse);
    assert!(s.stack().is_empty(), "applying all of the photo is no crop");
    s.apply(&Action::SetCrop(Rect::new(0.0, 0.0, 5.0, 5.0)));
    s.apply(&Action::ExitCrop);
    assert_eq!((s.mode, s.crop_pixels()), (Mode::Browse, None));

    // EXIF-rotated: crop space is the displayed (oriented) 240×320.
    s.apply(&Action::Goto { index: 2 });
    settle(&mut s);
    s.apply(&Action::SetCrop(Rect::new(0.0, 0.0, 1000.0, 1000.0)));
    assert_eq!(s.crop_pixels(), Some(PixelRect { x: 0, y: 0, w: 240, h: 320 }));

    // Broken image: no crop possible.
    s.apply(&Action::Goto { index: 8 });
    settle(&mut s);
    let before = s.errors.len();
    s.apply(&Action::SetCrop(Rect::new(0.0, 0.0, 10.0, 10.0)));
    assert_eq!(s.errors.len(), before + 1);
}

#[test]
fn update_fullscreen_toggle_and_exit() {
    let mut s = opened(&fixtures());
    assert_eq!(s.apply(&Action::ExitFullscreen), Effect::None, "already windowed");
    assert_eq!(s.apply(&Action::ToggleFullscreen), Effect::Fullscreen(true));
    s.apply(&Action::SetCrop(Rect::new(10.0, 10.0, 50.0, 50.0)));
    s.apply(&Action::Next);
    s.apply(&Action::Open { path: fixtures() });
    assert!(s.fullscreen, "browsing, crop and open keep full screen");
    assert_eq!(s.apply(&Action::ExitFullscreen), Effect::Fullscreen(false));
    assert!(!s.fullscreen);
    assert_eq!(s.apply(&Action::ToggleFullscreen), Effect::Fullscreen(true));
    assert_eq!(s.apply(&Action::ToggleFullscreen), Effect::Fullscreen(false));
}

#[test]
fn update_open_resets() {
    let mut s = opened(&fixtures());
    s.apply(&Action::Goto { index: 3 });
    s.apply(&Action::SetCrop(Rect::new(1.0, 1.0, 10.0, 10.0)));
    s.apply(&Action::Open { path: fixtures().join("subdir") });
    settle(&mut s);
    assert_eq!((s.len(), s.index, s.mode, s.crop_pixels()), (1, 0, Mode::Browse, None));
    assert_eq!(s.title(), format!("PhotoCruiser: {}", crate::state::tilde(&fixtures().join("subdir"))));
    assert_eq!(s.status(), "nested.jpg · 1 / 1");

    // A file path opens its folder at that file.
    s.apply(&Action::Open { path: fixtures().join("img9.webp") });
    settle(&mut s);
    assert_eq!((s.len(), s.current_name()), (9, Some("img9.webp")));

    // Empty and missing folders: messages, no panic.
    let empty = std::env::temp_dir().join(format!("photo-cruiser-empty-{}", std::process::id()));
    std::fs::create_dir_all(&empty).unwrap();
    s.apply(&Action::Open { path: empty.clone() });
    settle(&mut s);
    assert_eq!((s.len(), s.status(), s.position()), (0, String::new(), "0 / 0".into()));
    std::fs::remove_dir(&empty).unwrap();
    s.apply(&Action::Open { path: "/nonexistent/photo-cruiser".into() });
    assert!(s.folder_error.is_some());
    assert!(s.errors.last().unwrap().contains("Cannot open folder"));
}

#[test]
fn update_previous_photo_stays_until_decoded() {
    let mut s = opened(&fixtures());
    assert_eq!(s.display(), Display::Sharp);
    // Neighbour: preloaded, shown at once.
    s.apply(&Action::Next);
    assert_eq!((s.display(), s.shown.as_ref().unwrap().index), (Display::Sharp, 1));
    // Far jump: the previous photo stays (no blank, no "Loading…") until it's decoded.
    s.apply(&Action::Goto { index: 6 });
    assert_eq!((s.display(), s.shown.as_ref().unwrap().index), (Display::Previous, 1));
    assert!(s.dump(None, None).loading);
    settle(&mut s);
    assert_eq!((s.display(), s.shown.as_ref().unwrap().index), (Display::Sharp, 6));
    // A broken photo shows its error instead.
    s.apply(&Action::Goto { index: 8 });
    settle(&mut s);
    assert_eq!(s.display(), Display::None);
}

#[test]
fn update_embedded_preview_then_sharp() {
    let dir = fixtures().join("previews"); // letterbox.jpg, rounded.jpg, thumb-exif6.jpg, thumb.HEIC
    let mut s = opened(&dir);
    for (index, preview_size) in [(2, (240, 320)), (3, (320, 240))] {
        s.apply(&Action::Open { path: dir.clone() });
        s.apply(&Action::Goto { index });
        // The preview job comes first and gets its own slot.
        let load = s.next_job().unwrap();
        let (job, path) = (load.job, load.path.clone());
        assert_eq!((job.index, job.kind), (index, Kind::Preview));
        s.finish(job, decode_job(&load, s.max_side));
        assert_eq!(s.display(), Display::Preview, "{path:?}");
        assert!(s.picture().is_none(), "no crop on a preview");
        assert_eq!(s.loader.preview(index).unwrap().as_ref().unwrap().source, preview_size);
        settle(&mut s);
        assert_eq!(s.display(), Display::Sharp);
        assert_eq!(s.picture().unwrap().source, preview_size);
    }
    // Aspect mismatch: no preview, the previous photo stays instead.
    s.apply(&Action::Goto { index: 0 });
    let load = s.next_job().unwrap();
    assert_eq!(load.job.kind, Kind::Preview);
    s.finish(load.job, decode_job(&load, s.max_side));
    assert_eq!(s.display(), Display::Previous);
}

#[test]
fn update_fades_except_when_flipping_quickly() {
    let mut s = opened(&fixtures());
    s.transition = Duration::from_millis(100);
    s.apply(&Action::Next); // preloaded: fades in at once
    assert!(s.fade_progress().is_some());
    assert!(!s.is_idle(), "script mode waits for the fade");
    std::thread::sleep(Duration::from_millis(120));
    assert!(s.fade_progress().is_none());
    settle(&mut s);
    // Two switches in quick succession (held key): the second one is instant.
    s.apply(&Action::Prev);
    s.apply(&Action::Next);
    assert_eq!(s.display(), Display::Sharp);
    assert!(s.fade.is_none());
    // Zero transition: never.
    std::thread::sleep(Duration::from_millis(250));
    s.transition = Duration::ZERO;
    s.apply(&Action::Prev);
    assert!(s.fade.is_none());
}

#[test]
fn update_grid_view() {
    let mut s = opened(&fixtures());
    assert_eq!(s.view, View::Grid, "a folder opens in the grid");
    // Visible thumbnails are loaded; the broken file's is an error.
    assert!((0..8).all(|i| s.thumbs.get(i).is_some_and(|t| t.is_ok())));
    assert!(s.thumbs.get(8).unwrap().is_err());
    assert_eq!(s.dump(None, None).view, View::Grid);

    s.body = Some(Size::new(850.0, 700.0)); // 4 columns: rows 0–3, 4–7, 8
    assert_eq!(s.grid().rows[0].items.len(), 4);
    s.apply(&Action::Down);
    s.apply(&Action::Next);
    assert_eq!(s.index, 5);
    s.apply(&Action::Down); // into the short last row
    assert_eq!(s.index, 8);
    s.apply(&Action::Down); // no row below
    assert_eq!(s.index, 8);
    s.apply(&Action::Up);
    s.apply(&Action::Up);
    assert_eq!(s.index, 0);
    s.apply(&Action::Up);
    assert_eq!(s.index, 0);

    // Enter opens the selection; row moves do nothing there; Esc goes back.
    s.apply(&Action::Goto { index: 2 });
    s.apply(&Action::ShowPhoto { index: None });
    assert_eq!((s.view, s.index), (View::Photo, 2));
    s.apply(&Action::Down);
    assert_eq!(s.index, 2);
    s.apply(&Action::ShowGrid);
    assert_eq!((s.view, s.index), (View::Grid, 2));
    s.apply(&Action::ShowPhoto { index: Some(6) });
    assert_eq!((s.view, s.index), (View::Photo, 6));
    s.apply(&Action::ShowGrid);
    s.apply(&Action::ShowPhoto { index: Some(9) });
    assert_eq!((s.view, s.index, s.errors.len()), (View::Grid, 6, 1));

    // Crop from the grid crops the current photo; back in the grid, crop mode is off.
    s.apply(&Action::ToggleCrop);
    assert_eq!((s.view, s.mode), (View::Photo, Mode::Crop));
    s.apply(&Action::ShowGrid);
    assert_eq!((s.view, s.mode, s.crop_pixels()), (View::Grid, Mode::Browse, None));

    // No thumbnails load while a single photo shows.
    s.apply(&Action::Open { path: fixtures() });
    s.apply(&Action::ShowPhoto { index: None });
    assert!(s.next_thumb_job().is_none());
    // A file opens in the photo view.
    s.apply(&Action::Open { path: fixtures().join("img2.jpg") });
    assert_eq!((s.view, s.index), (View::Photo, 1));

    // Moving past the visible rows asks the grid to scroll; the newly visible thumbnails load.
    s.apply(&Action::Open { path: fixtures() });
    settle(&mut s);
    s.body = Some(Size::new(850.0, 260.0)); // about one row
    assert_eq!(s.scroll.take(), Some(0.0), "opening scrolls to the top");
    s.apply(&Action::Down);
    s.apply(&Action::Down);
    let y = s.scroll.take().expect("scrolls");
    assert_eq!(s.grid_offset, y);
    assert!(s.visible().contains(&8), "{:?}", s.visible());
    s.apply(&Action::Up);
    s.apply(&Action::Up);
    assert_eq!(s.scroll.take(), Some(0.0));
}

#[test]
fn dump_json_shape() {
    let mut s = opened(&fixtures());
    s.apply(&Action::SetCrop(Rect::new(40.4, 30.0, 200.0, 150.0)));
    let v = serde_json::to_value(s.dump(None, Some(Path::new("/tmp/x.png")))).unwrap();
    assert_eq!(v["count"], 9);
    assert_eq!(v["index"], 0);
    assert_eq!(v["position"], "1 / 9");
    assert_eq!(v["mode"], "crop");
    assert_eq!(v["crop"], serde_json::json!({"x": 40, "y": 30, "w": 200, "h": 150}));
    assert_eq!(v["loading"], false);
    assert_eq!(v["display"], "sharp");
    assert_eq!(v["shot"], "/tmp/x.png");
    assert!(v["file"].as_str().unwrap().ends_with("img1.png"));
    assert!(v["window"].is_null());
}

// ---------------------------------------------------------------------------------------
// iced_test end-to-end

struct Harness<P: Program<Message = Message> + 'static> {
    prog: P,
    emu: Emulator<P>,
    rx: mpsc::Receiver<emulator::Event<P>>,
}

/// Opened on the fixtures, in the grid, file names on (`N`).
fn grid_harness() -> Harness<impl Program<Message = Message, State = app::App>> {
    let mut h = bare_harness();
    h.keys(Key::Character("n".into()), 1);
    h
}

/// Opened on the fixtures, in the grid, as at start.
fn bare_harness() -> Harness<impl Program<Message = Message, State = app::App>> {
    let cfg = Config {
        folder: Some(fixtures()),
        max_side: TEST_MAX_SIDE,
        transition: Duration::ZERO,
        script: None,
        settings: None,
        cache: None,
        bucket: None,
    };
    Harness::new(app::application(cfg))
}

/// Opened on the fixtures, showing the first photo (Enter in the grid).
fn harness() -> Harness<impl Program<Message = Message, State = app::App>> {
    let mut h = grid_harness();
    h.keys(Key::Named(Named::Enter), 1);
    h
}

impl<P: Program<Message = Message> + 'static> Harness<P> {
    fn new(prog: P) -> Self {
        let (tx, rx) = mpsc::channel(100);
        let emu = Emulator::new(tx, &prog, emulator::Mode::Zen, SIZE);
        let mut h = Harness { prog, emu, rx };
        h.until_ready(); // boot task: decode current and neighbours
        // What the overlay reports on its first redraw in the real window.
        let body = h.bounds("body").unwrap().size();
        h.emu.update(&h.prog, Message::Body(body));
        h
    }

    /// Process emulator events; returns true when a `Ready` arrived.
    fn pump(&mut self) -> bool {
        let mut ready = false;
        while let Ok(ev) = self.rx.try_recv() {
            match ev {
                emulator::Event::Action(a) => self.emu.perform(&self.prog, a),
                emulator::Event::Ready => ready = true,
                emulator::Event::Failed(i) => panic!("instruction failed: {i}"),
            }
        }
        ready
    }

    /// Click the text `name` where it shows, waiting until it does (a scroll to it may
    /// still be on its way).
    fn click_text(&mut self, name: &str) {
        let start = Instant::now();
        loop {
            let target = Some(Target::Text(name.into()));
            let click = Interaction::Mouse(Mouse::Click { button: Button::Left, target });
            self.emu.run(&self.prog, Instruction::Interact(click));
            // Done (`Ready`) or not found (`Failed`, then try again).
            loop {
                match self.rx.try_recv() {
                    Ok(emulator::Event::Action(a)) => self.emu.perform(&self.prog, a),
                    Ok(emulator::Event::Ready) => return,
                    Ok(emulator::Event::Failed(_)) => break,
                    Err(_) => {
                        assert!(start.elapsed() < TIMEOUT, "timeout clicking {name:?}");
                        std::thread::sleep(Duration::from_millis(2));
                    }
                }
            }
            assert!(start.elapsed() < TIMEOUT, "timeout waiting for {name:?} to show");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn until_ready(&mut self) {
        let start = Instant::now();
        while !self.pump() {
            assert!(start.elapsed() < TIMEOUT, "timeout waiting for Ready");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Pump until `cond` holds (checked on the current view).
    fn until(&mut self, what: &str, cond: impl Fn(&mut Self) -> bool) {
        let start = Instant::now();
        while !cond(self) {
            assert!(start.elapsed() < TIMEOUT, "timeout waiting for {what}; status {:?}", self.status());
            std::thread::sleep(Duration::from_millis(5));
            self.pump();
        }
    }

    fn sim(&self) -> Simulator<'_, Message, P::Theme, P::Renderer> {
        let settings = iced::Settings { default_font: crate::theme::get().font, ..Default::default() };
        Simulator::with_size(settings, SIZE, self.emu.view(&self.prog))
    }

    /// The status bar text (`name — i / N ...`).
    fn status(&self) -> String {
        let pick = |c: Candidate<'_>| match c {
            Candidate::Text { content, .. } if content.contains(" / ") => Some(content.to_owned()),
            _ => None,
        };
        self.sim().find(pick).unwrap_or_default()
    }

    fn has_text(&self, needle: &str) -> bool {
        let pick = |c: Candidate<'_>| match c {
            Candidate::Text { content, .. } if content.contains(needle) => Some(()),
            _ => None,
        };
        self.sim().find(pick).is_ok()
    }

    /// The open tool's value, as the panel shows it (`+0.52 EV`).
    fn ev(&self) -> String {
        let pick = |c: Candidate<'_>| match c {
            Candidate::Text { content, .. } if content.ends_with(" EV") => Some(content.to_owned()),
            _ => None,
        };
        self.sim().find(pick).unwrap_or_default()
    }

    /// Centre of the first text widget showing exactly `needle`.
    fn text_center(&self, needle: &str) -> Point {
        let pick = |c: Candidate<'_>| match c {
            Candidate::Text { content, bounds, .. } if content == needle => Some(bounds.center()),
            _ => None,
        };
        self.sim().find(pick).unwrap_or_else(|_| panic!("no text {needle:?}"))
    }

    fn click_menu_button(&mut self) {
        let target = Some(Target::Point(self.bounds("menu-button").expect("menu button").center()));
        self.run(Interaction::Mouse(Mouse::Click { button: Button::Left, target }));
    }

    fn bounds(&self, id: &'static str) -> Option<Rectangle> {
        self.sim().find(selector::id(id)).ok().map(|t| t.bounds())
    }

    /// Tap `key` `times` times through the widget tree, then apply the published messages.
    fn keys(&mut self, key: Key, times: usize) {
        let messages: Vec<Message> = {
            let mut sim = self.sim();
            for _ in 0..times {
                sim.tap_key(key.clone());
            }
            sim.into_messages().collect()
        };
        assert_eq!(messages.len(), times, "key {key:?} produced {messages:?}");
        for m in messages {
            self.emu.update(&self.prog, m);
        }
    }

    fn run(&mut self, i: Interaction) {
        self.emu.run(&self.prog, Instruction::Interact(i));
        self.until_ready();
    }

    /// Left-button drag from `a` to `b` (window coordinates) via the emulator.
    fn drag(&mut self, a: Point, b: Point) {
        let mid = Point::new((a.x + b.x) / 2.0, (a.y + b.y) / 2.0);
        self.run(Interaction::Mouse(Mouse::Press { button: Button::Left, target: Some(Target::Point(a)) }));
        self.run(Interaction::Mouse(Mouse::Move(Target::Point(mid))));
        self.run(Interaction::Mouse(Mouse::Move(Target::Point(b))));
        self.run(Interaction::Mouse(Mouse::Release { button: Button::Left, target: Some(Target::Point(b)) }));
    }

    /// Where the current image (source size `img`) is drawn, in window coordinates.
    fn fit(&self, img: (u32, u32)) -> Rect {
        let b = self.bounds("body").unwrap();
        fit_rect(Rect::new(b.x, b.y, b.width, b.height), img.into())
    }

    /// Render the current view with `Simulator::snapshot` and return its pixels.
    /// Not `Emulator::screenshot`: it draws a single frame (big images upload
    /// asynchronously in iced_wgpu, so they'd be missing) and it consumes the emulator's
    /// UI cache. The snapshot is at scale factor 2; pixels are only reachable through
    /// `Snapshot::matches_image`, which writes `<stem>-<renderer>.png` if missing.
    fn snapshot(&self, name: &str) -> image::RgbaImage {
        let theme = self.emu.theme(&self.prog).unwrap();
        let mut sim = self.sim();
        sim.snapshot(&theme).unwrap(); // queues the texture upload
        std::thread::sleep(Duration::from_millis(300));
        let snap = sim.snapshot(&theme).unwrap();
        let dir = std::env::temp_dir().join(format!("photo-cruiser-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(snap.matches_image(dir.join("shot.png")).unwrap());
        let file = std::fs::read_dir(&dir).unwrap().next().unwrap().unwrap().path();
        let img = image::open(&file).unwrap().into_rgba8();
        std::fs::remove_dir_all(&dir).unwrap();
        img
    }
}

/// Parse `crop W×H @ X,Y` out of the status line.
fn parse_crop(status: &str) -> [f32; 4] {
    let s = status.split("crop ").nth(1).unwrap_or_else(|| panic!("no crop in {status:?}"));
    let n: Vec<f32> = s.split(['×', ' ', '@', ',']).filter_map(|t| t.parse().ok()).collect();
    [n[0], n[1], n[2], n[3]]
}

fn assert_close(got: [f32; 4], want: [f32; 4]) {
    assert!(got.iter().zip(want).all(|(a, b)| (a - b).abs() <= 2.0), "got {got:?}, want ~{want:?}");
}

/// Mean of R, G, B over a 10×10 patch around `p` (logical px; snapshots are at scale 2).
fn mean(img: &image::RgbaImage, p: Point) -> f32 {
    let (cx, cy) = (p.x as u32 * 2, p.y as u32 * 2);
    let px: Vec<f32> = (cx - 5..cx + 5)
        .flat_map(|x| (cy - 5..cy + 5).map(move |y| (x, y)))
        .flat_map(|(x, y)| img.get_pixel(x, y).0[..3].to_vec())
        .map(f32::from)
        .collect();
    px.iter().sum::<f32>() / px.len() as f32
}

#[test]
fn browse_all_fixtures() {
    let names = names();
    assert_eq!(names.len(), 9);
    let mut h = harness();
    for (i, name) in names.iter().enumerate() {
        if i > 0 {
            h.keys(Key::Named(Named::ArrowRight), 1);
        }
        let want = format!("{name} · {} / 9", i + 1);
        if name.contains("broken") {
            // Shows its error (in place of the image), not "Loading…".
            h.until(&want, |h| h.status() == want && h.has_text("damaged or incomplete"));
            assert!(h.bounds("message").is_some());
            assert!(h.bounds("photo").is_none());
        } else {
            h.until(&want, |h| h.status() == want && h.bounds("photo").is_some());
        }
    }
    let (state, window) = h.emu.into_state();
    assert_eq!(
        Program::title(&h.prog, &state, window),
        format!("PhotoCruiser: {}", crate::state::tilde(&fixtures()))
    );
}

#[test]
fn clamping_at_both_ends() {
    let mut h = harness();
    h.until("first", |h| h.status() == "img1.png · 1 / 9" && h.bounds("photo").is_some());
    h.keys(Key::Named(Named::ArrowLeft), 3);
    assert_eq!(h.status(), "img1.png · 1 / 9");
    // 30 × → in one burst (like a held key): clamps at 9, stale decodes are dropped.
    h.keys(Key::Named(Named::ArrowRight), 30);
    assert_eq!(h.status(), "img12-broken.jpg · 9 / 9");
    h.until("broken shown", |h| h.has_text("damaged or incomplete"));
    h.keys(Key::Named(Named::ArrowLeft), 1);
    h.until("img11", |h| h.status() == "img11.bmp · 8 / 9" && h.bounds("photo").is_some());
}

#[test]
fn crop_draw_move_resize_dim_and_esc() {
    let mut h = harness();
    h.until("img1 shown", |h| h.bounds("photo").is_some());
    // Through the menu: open it, pick "Crop" by its text.
    h.click_menu_button();
    assert!(h.bounds("menu").is_some(), "menu open");
    let target = Some(Target::Text("Crop".into()));
    h.run(Interaction::Mouse(Mouse::Click { button: Button::Left, target }));
    assert!(h.status().contains("crop 320×240 @ 0,0"), "all of it preselected: {}", h.status());
    assert!(h.bounds("menu").is_none(), "picking an item closes the menu");
    let before = h.snapshot("nocrop");

    let (w, hh) = (320.0, 240.0); // img1.png
    let fit = h.fit((320, 240));
    let at = |fx: f32, fy: f32| Point::new(fit.x + fx * fit.w, fit.y + fy * fit.h);
    h.drag(at(0.2, 0.2), at(0.6, 0.6)); // draw 0.2..0.6
    assert_close(parse_crop(&h.status()), [0.4 * w, 0.4 * hh, 0.2 * w, 0.2 * hh]);
    h.drag(at(0.4, 0.4), at(0.5, 0.45)); // move by +0.1, +0.05
    assert_close(parse_crop(&h.status()), [0.4 * w, 0.4 * hh, 0.3 * w, 0.25 * hh]);
    // Resize the bottom-right corner: keeps the photo's 4:3, the larger side wins.
    h.drag(at(0.7, 0.65), at(0.8, 0.85));
    assert_close(parse_crop(&h.status()), [0.6 * w, 0.6 * hh, 0.3 * w, 0.25 * hh]);

    // 50% dim outside the selection (sRGB blending via `web-colors`), untouched inside.
    let after = h.snapshot("crop");
    for (fx, fy) in [(0.1, 0.1), (0.95, 0.5), (0.5, 0.95)] {
        let ratio = mean(&after, at(fx, fy)) / mean(&before, at(fx, fy));
        assert!((ratio - 0.5).abs() < 0.04, "outside at ({fx},{fy}) not dimmed to ~50%: {ratio}");
    }
    let inside = mean(&after, at(0.55, 0.7)) / mean(&before, at(0.55, 0.7));
    assert!((inside - 1.0).abs() < 0.02, "inside changed: {inside}");

    // Free (a footer button): the corner follows the cursor.
    h.run(Interaction::Mouse(Mouse::Click {
        button: Button::Left,
        target: Some(Target::Text("Free".into())),
    }));
    h.drag(at(0.9, 0.85), at(0.8, 0.95));
    assert_close(parse_crop(&h.status()), [0.5 * w, 0.7 * hh, 0.3 * w, 0.25 * hh]);

    // Esc leaves crop mode.
    h.keys(Key::Named(Named::Escape), 1);
    assert_eq!(h.status(), "img1.png · 1 / 9");
}

#[test]
fn crop_aspect_presets_custom_and_swap() {
    let mut h = harness();
    h.until("img1 shown", |h| h.bounds("photo").is_some());
    assert!(h.bounds("aspects").is_none(), "aspect buttons only while cropping");
    h.keys(Key::Character("c".into()), 1);
    assert!(h.bounds("aspects").is_some() && h.has_text("Landscape"));
    let fit = h.fit((320, 240));
    let at = |fx: f32, fy: f32| Point::new(fit.x + fx * fit.w, fit.y + fy * fit.h);
    h.drag(at(0.1, 0.1), at(0.6, 0.3));
    assert_close(parse_crop(&h.status()), [160.0, 120.0, 32.0, 24.0]);

    // `R` twice: original → free → 1:1, the selection reshaped around its centre.
    h.keys(Key::Character("r".into()), 2);
    let [cw, ch, ..] = parse_crop(&h.status());
    assert!((cw - ch).abs() <= 1.0, "{}", h.status());
    assert!(!h.has_text("Landscape"), "no orientation for a square");

    // Custom 2:1, typed into the field; `X` turns it portrait.
    let target = Some(Target::Text("Custom…".into()));
    h.run(Interaction::Mouse(Mouse::Click { button: Button::Left, target }));
    assert!(h.bounds("aspect-input").is_some());
    h.run(Interaction::Keyboard(Keyboard::Typewrite("2:1".into())));
    h.run(Interaction::Keyboard(Keyboard::Type(instruction::Key::Enter)));
    assert!(h.bounds("aspect-panel").is_none() && h.has_text("2:1…"), "{}", h.status());
    let [cw, ch, ..] = parse_crop(&h.status());
    assert!((cw / ch - 2.0).abs() < 0.05, "{}", h.status());
    h.keys(Key::Character("x".into()), 1);
    let [cw, ch, ..] = parse_crop(&h.status());
    assert!((ch / cw - 2.0).abs() < 0.05, "{}", h.status());
    assert!(h.has_text("Portrait"));

    // Esc closes the field without changing anything.
    h.run(Interaction::Mouse(Mouse::Click {
        button: Button::Left,
        target: Some(Target::Text("2:1…".into())),
    }));
    h.keys(Key::Named(Named::Escape), 1);
    assert!(h.bounds("aspect-panel").is_none());
    assert!(h.status().contains("crop "), "still cropping: {}", h.status());
}

#[test]
fn crop_drag_past_edge_is_clamped() {
    let mut h = harness();
    h.keys(Key::Named(Named::ArrowRight), 2); // img3-exif6.jpg: displayed 240×320
    h.until("img3 shown", |h| h.status().starts_with("img3-exif6.jpg") && h.bounds("photo").is_some());
    h.keys(Key::Character("c".into()), 1);
    let fit = h.fit((240, 320));
    h.drag(
        Point::new(fit.x + fit.w / 2.0, fit.y + fit.h / 2.0),
        Point::new(SIZE.width - 1.0, SIZE.height - 1.0),
    );
    assert_close(parse_crop(&h.status()), [120.0, 160.0, 120.0, 160.0]);
    // Arrow keys apply the selection; the next photo gets all of it preselected.
    h.keys(Key::Named(Named::ArrowLeft), 1);
    assert!(h.status().contains("crop 320×240 @ 0,0"), "{}", h.status());
}

#[test]
fn fullscreen_hides_bars_and_keys() {
    let mut h = harness();
    h.until("img1 shown", |h| h.bounds("photo").is_some());
    let windowed = h.bounds("body").unwrap();
    assert!(windowed.height < SIZE.height && h.bounds("menu-button").is_some());

    h.keys(Key::Character("f".into()), 1);
    assert_eq!(h.bounds("body").unwrap(), Rectangle::with_size(SIZE), "image area fills the window");
    assert!(h.bounds("menu-button").is_none() && h.status().is_empty(), "footer hidden");
    h.keys(Key::Named(Named::ArrowRight), 1); // keys still work
    h.keys(Key::Named(Named::F11), 1);
    assert_eq!(h.status(), "img2.jpg · 2 / 9");

    h.keys(Key::Named(Named::F11), 1);
    assert!(h.bounds("menu-button").is_none());

    // Crop in full screen: its footer shows; Esc leaves crop mode first, then full screen.
    h.keys(Key::Character("c".into()), 1);
    assert!(h.bounds("apply").is_some(), "the crop's footer shows in full screen");
    let fit = h.fit((320, 240)); // img2.jpg, all of it preselected
    h.drag(Point::new(fit.x, fit.y), Point::new(fit.x + fit.w / 2.0, fit.y + fit.h / 2.0)); // its corner
    h.keys(Key::Named(Named::F11), 1);
    assert_close(parse_crop(&h.status()), [160.0, 120.0, 160.0, 120.0]);
    h.keys(Key::Named(Named::F11), 1);
    h.keys(Key::Named(Named::Escape), 1);
    assert!(h.bounds("menu-button").is_none(), "first Esc only leaves crop mode, and its footer");
    h.keys(Key::Named(Named::Escape), 1);
    assert!(h.bounds("grid-area").is_some(), "the next Esc: the grid, still in full screen");
    assert!(h.bounds("menu-button").is_none());
    h.keys(Key::Named(Named::Escape), 1);
    assert!(h.bounds("menu-button").is_some(), "Esc in the grid leaves full screen");
    h.keys(Key::Named(Named::Enter), 1);
    h.until("img2 shown", |h| h.bounds("photo").is_some());

    // Switched on, the panels and a tool's footer stay in full screen.
    h.keys(Key::Character("f".into()), 1);
    for a in [Action::ToggleInfoPanel, Action::ToggleEditsPanel, Action::ToggleTree] {
        h.emu.update(&h.prog, a.into());
    }
    h.until("panels", |h| {
        ["info-panel", "edits-panel", "tree-panel"].iter().all(|id| h.bounds(id).is_some())
    });
    assert!(h.bounds("menu-button").is_none(), "no footer without a tool");
    h.keys(Key::Character("e".into()), 1);
    h.until("tool footer", |h| h.bounds("tool-slider").is_some() && h.bounds("menu-button").is_some());
    assert!(h.bounds("body").unwrap().height < SIZE.height, "the footer takes its room");
}

#[test]
fn menu_hidden_by_default_and_closes() {
    let mut h = harness();
    h.until("img1 shown", |h| h.bounds("photo").is_some());
    assert!(h.bounds("menu").is_none() && !h.has_text("Open folder"), "no menu or toolbar by default");
    let full = h.bounds("body").unwrap();
    assert!(full.height > SIZE.height - 40.0, "image area takes all but the footer: {full:?}");

    h.click_menu_button();
    assert!(h.has_text("Open folder") && h.has_text("Full screen"));
    h.keys(Key::Named(Named::Escape), 1);
    assert!(h.bounds("menu").is_none(), "Esc closes it");

    h.click_menu_button();
    h.click_menu_button();
    assert!(h.bounds("menu").is_none(), "the button toggles it");
    h.keys(Key::Named(Named::F10), 1);
    assert!(h.bounds("menu").is_some(), "F10 opens it");
    h.keys(Key::Named(Named::F10), 1);
    assert!(h.bounds("menu").is_none(), "F10 closes it");

    h.click_menu_button();
    let target = Some(Target::Point(full.center()));
    h.run(Interaction::Mouse(Mouse::Click { button: Button::Left, target }));
    assert!(h.bounds("menu").is_none(), "a click outside closes it");
    assert_eq!(h.status(), "img1.png · 1 / 9");

    h.click_menu_button();
    h.keys(Key::Named(Named::ArrowRight), 1);
    assert!(h.bounds("menu").is_none(), "any action closes it");
    assert_eq!(h.status(), "img2.jpg · 2 / 9");
}

#[test]
fn shortcuts_panel() {
    let mut h = harness();
    h.until("img1 shown", |h| h.bounds("photo").is_some());
    assert!(h.bounds("help").is_none());
    h.keys(Key::Character("?".into()), 1);
    assert!(h.has_text("Keyboard shortcuts") && h.has_text("Next / previous photo"));
    h.keys(Key::Named(Named::Escape), 1);
    assert!(h.bounds("help").is_none(), "Esc closes it");
    h.keys(Key::Named(Named::F1), 1);
    assert!(h.bounds("help").is_some(), "F1 opens it");
    h.keys(Key::Named(Named::F1), 1);
    assert!(h.bounds("help").is_none(), "F1 closes it");

    h.click_menu_button();
    let target = Some(Target::Text("Keyboard shortcuts".into()));
    h.run(Interaction::Mouse(Mouse::Click { button: Button::Left, target }));
    assert!(h.bounds("help").is_some() && h.bounds("menu").is_none(), "opens from the menu");
    let target = Some(Target::Point(Point::new(5.0, 5.0)));
    h.run(Interaction::Mouse(Mouse::Click { button: Button::Left, target }));
    assert!(h.bounds("help").is_none(), "a click outside closes it");
}

#[test]
fn menu_keyboard() {
    let mut h = harness();
    h.until("img1 shown", |h| h.bounds("photo").is_some());
    h.keys(Key::Named(Named::F10), 1);
    let first = h.bounds("menu-focus").expect("F10 focuses the first item");
    h.keys(Key::Named(Named::ArrowDown), 1);
    let second = h.bounds("menu-focus").unwrap();
    assert!(second.y > first.y, "↓ moves down");
    h.keys(Key::Named(Named::ArrowUp), 2);
    let last = h.bounds("menu-focus").unwrap();
    assert!(last.y > second.y, "↑ from the first item wraps to the last");
    h.keys(Key::Named(Named::ArrowDown), 1);
    assert_eq!(h.bounds("menu-focus").unwrap().y, first.y, "↓ from the last wraps to the first");
    h.keys(Key::Named(Named::End), 1);
    assert_eq!(h.bounds("menu-focus").unwrap().y, last.y, "End");
    h.keys(Key::Named(Named::Home), 1);
    assert_eq!(h.bounds("menu-focus").unwrap().y, first.y, "Home");
    assert_eq!(h.status(), "img1.png · 1 / 9", "the photo doesn't change");

    // Open folder, All photos, Crop: Enter picks it and closes the menu.
    h.keys(Key::Named(Named::ArrowDown), 2);
    h.keys(Key::Named(Named::Enter), 1);
    assert!(h.bounds("menu").is_none() && h.status().contains("crop "), "{}", h.status());

    // Opened with the mouse: nothing focused until ↓ / ↑, or the mouse is over an item.
    h.click_menu_button();
    assert!(h.bounds("menu-focus").is_none());
    h.keys(Key::Named(Named::Enter), 1);
    assert!(h.bounds("menu").is_some(), "Enter with nothing focused does nothing");
    h.keys(Key::Named(Named::ArrowUp), 1);
    h.keys(Key::Named(Named::Space), 1);
    assert!(h.bounds("about").is_some(), "↑ focuses the last item (About), Space picks it");
}

#[test]
fn about_panel() {
    let mut h = harness();
    h.until("img1 shown", |h| h.bounds("photo").is_some());
    let about = || Some(Target::Text("About Photo Cruiser".into()));
    h.click_menu_button();
    h.run(Interaction::Mouse(Mouse::Click { button: Button::Left, target: about() }));
    assert!(h.bounds("about").is_some() && h.bounds("menu").is_none(), "opens from the menu");
    assert!(h.has_text(&format!("Version {}", env!("CARGO_PKG_VERSION"))));
    h.keys(Key::Named(Named::Escape), 1);
    assert!(h.bounds("about").is_none(), "Esc closes it");
    h.click_menu_button();
    h.run(Interaction::Mouse(Mouse::Click { button: Button::Left, target: about() }));
    let target = Some(Target::Point(Point::new(5.0, 5.0)));
    h.run(Interaction::Mouse(Mouse::Click { button: Button::Left, target }));
    assert!(h.bounds("about").is_none(), "a click outside closes it");
}

#[test]
fn grid_click_keys_and_back() {
    let mut h = grid_harness();
    assert!(h.bounds("grid").is_some() && h.bounds("photo").is_none());
    assert_eq!(h.status(), "img1.png · 1 / 9");
    assert!(h.bounds("selected").unwrap().contains(h.text_center("img1.png")));

    // A click on a thumbnail opens that photo.
    let target = Some(Target::Text("img3-exif6.jpg".into()));
    h.run(Interaction::Mouse(Mouse::Click { button: Button::Left, target }));
    h.until("img3 shown", |h| h.status() == "img3-exif6.jpg · 3 / 9" && h.bounds("photo").is_some());
    assert!(h.bounds("grid").is_none());

    // Esc: back to the grid, on the same photo.
    h.keys(Key::Named(Named::Escape), 1);
    assert!(h.bounds("grid").is_some() && h.bounds("photo").is_none());
    assert!(h.bounds("selected").unwrap().contains(h.text_center("img3-exif6.jpg")));

    // 4 columns at this size: ↓ is +4, ↑ is −4; Enter opens the selection.
    h.keys(Key::Named(Named::ArrowDown), 1);
    assert_eq!(h.status(), "img10.gif · 7 / 9");
    h.keys(Key::Named(Named::ArrowRight), 1);
    h.keys(Key::Character("k".into()), 1);
    assert_eq!(h.status(), "img4.AVIF · 4 / 9");
    assert!(h.bounds("selected").unwrap().contains(h.text_center("img4.AVIF")));
    h.keys(Key::Named(Named::Enter), 1);
    h.until("img4 shown", |h| h.bounds("photo").is_some());
    assert_eq!(h.status(), "img4.AVIF · 4 / 9");
}

#[test]
fn names_hidden_by_default_and_toggled_with_n() {
    let mut s = State::new(TEST_MAX_SIDE, Duration::ZERO);
    s.apply(&Action::Open { path: fixtures() });
    assert_eq!((s.names, s.status()), (false, "1 / 9".into()));
    s.apply(&Action::ToggleNames);
    assert_eq!(s.status(), "img1.png · 1 / 9");
    assert!(s.dump(None, None).names);

    let mut h = bare_harness();
    assert_eq!(h.status(), "1 / 9");
    assert!(!h.has_text("img1.png") && !h.has_text("img2.jpg"), "no names in the grid");
    let cell = h.bounds("selected").unwrap();
    h.keys(Key::Character("n".into()), 1);
    assert_eq!(h.status(), "img1.png · 1 / 9");
    assert!(h.has_text("img2.jpg"), "grid labels shown");
    assert!(h.bounds("selected").unwrap().height > cell.height, "cells make room for the name");
    h.keys(Key::Character("n".into()), 1);
    h.keys(Key::Named(Named::Enter), 1);
    h.until("img1 shown", |h| h.bounds("photo").is_some());
    assert_eq!(h.status(), "1 / 9", "photo view: no name either");
    h.keys(Key::Character("n".into()), 1);
    assert_eq!(h.status(), "img1.png · 1 / 9");
}

#[test]
fn justified_thumbnails_wait_for_sizes_on_screen() {
    let mut s = State::new(TEST_MAX_SIDE, Duration::ZERO);
    s.layout = Layout::Justified;
    s.apply(&Action::Open { path: fixtures() });
    // Thumbnails landing one by one would reflow the rows under them each time.
    assert!(s.next_thumb_job().is_none(), "no thumbnail before the sizes on screen");
    let (job, paths) = s.next_size_job().unwrap();
    assert!(job.items.contains(&0));
    s.finish_sizes(&job, &size_job(&paths));
    while let Some((job, paths)) = s.next_size_job() {
        s.finish_sizes(&job, &size_job(&paths));
    }
    let rows = s.grid();
    let (job, path) = s.next_thumb_job().expect("thumbnails once the sizes are known");
    s.finish_thumb(job, thumb_job(&path, job.side));
    settle(&mut s);
    assert_eq!(s.grid(), rows, "thumbnails don't move anything");
}

#[test]
fn layouts_cycled_with_z() {
    let mut s = opened(&fixtures());
    let small = s.thumbs.get(1).unwrap().as_ref().unwrap().handle.clone();
    s.apply(&Action::NextLayout);
    assert_eq!((s.layout, s.dump(None, None).layout), (Layout::Big, Layout::Big));
    // Re-decoded bigger; the small ones stay until then.
    assert!(!s.is_idle());
    assert_eq!(s.thumbs.get(1).unwrap().as_ref().unwrap().handle, small);
    settle(&mut s);
    let big = s.thumbs.get(1).unwrap().as_ref().unwrap().handle.clone();
    assert_ne!(big, small);

    // Justified: same thumbnails, but every size is probed first.
    s.apply(&Action::NextLayout);
    assert_eq!(s.layout, Layout::Justified);
    assert!(!s.is_idle() && s.next_thumb_job().is_none());
    settle(&mut s);
    assert_eq!(s.thumbs.get(1).unwrap().as_ref().unwrap().handle, big);
    assert_eq!((s.sizes.get(2), s.sizes.get(8)), (Some((240, 320)), None), "oriented; broken");
    let g = s.grid();
    let width = |i: usize| {
        let r = &g.rows[g.row_of(i).unwrap()];
        r.widths[i - r.items.start]
    };
    assert!(width(2) < width(1), "the portrait photo is narrower");
    assert_eq!(g.rows.iter().map(|r| r.items.len()).sum::<usize>(), 9);
    s.apply(&Action::Down);
    assert_eq!(s.index, g.rows[1].items.start);
    settle(&mut s);

    // Back to small: the big thumbnails do, nothing to decode.
    s.apply(&Action::NextLayout);
    assert_eq!(s.layout, Layout::Small);
    assert!(s.next_thumb_job().is_none() && s.is_idle());
    s.apply(&Action::SetLayout { layout: Layout::Justified });
    assert_eq!(s.layout, Layout::Justified);

    let mut h = bare_harness();
    let image = |r: Rectangle| (r.width - 12.0, r.height - 12.0);
    let cell = image(h.bounds("selected").unwrap());
    h.keys(Key::Character("z".into()), 1);
    assert_eq!(image(h.bounds("selected").unwrap()), (2.0 * cell.0, 2.0 * cell.1));
    h.keys(Key::Character("z".into()), 1);
    // Once sizes are probed, the selected photo (4:3) and, two to the right, the portrait
    // one are shown at their aspect ratios.
    // No cell padding: the cell is the photo.
    let aspect = |h: &mut Harness<_>| {
        let r = h.bounds("selected").unwrap();
        r.width / r.height
    };
    h.until("sizes probed", |h| (aspect(h) - 4.0 / 3.0).abs() < 0.01);
    assert_eq!(h.bounds("selected").unwrap().position(), Point::new(4.0, 4.0));
    h.keys(Key::Named(Named::ArrowRight), 2);
    assert!((aspect(&mut h) - 3.0 / 4.0).abs() < 0.01);
    h.keys(Key::Character("z".into()), 1);
    h.keys(Key::Named(Named::ArrowLeft), 2);
    assert_eq!(image(h.bounds("selected").unwrap()), cell);
}

#[test]
fn layout_and_names_remembered_in_settings_panels_not() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.json");
    let with_settings = || {
        let cfg = Config {
            folder: Some(fixtures()),
            max_side: TEST_MAX_SIDE,
            transition: Duration::ZERO,
            script: None,
            settings: Some(path.clone()),
            cache: None,
            bucket: None,
        };
        Harness::new(app::application(cfg))
    };
    let mut h = with_settings();
    let small = h.bounds("selected").unwrap();
    assert!(!path.exists(), "nothing written until something changes");
    h.keys(Key::Character("z".into()), 1);
    h.keys(Key::Character("n".into()), 1);
    assert!(h.bounds("edits-panel").is_none());
    h.keys(Key::Character("E".into()), 1);
    assert_eq!(Settings::load(&path), Settings { layout: Layout::Big, names: true });
    // A new run starts big, with names, but no panel open.
    let h = with_settings();
    assert!(h.bounds("selected").unwrap().width > small.width);
    assert!(h.bounds("edits-panel").is_none());
    assert!(h.status().starts_with("img1.png · "), "{}", h.status());
}

#[test]
fn update_tilde() {
    use crate::state::tilde;
    let home = PathBuf::from(std::env::var_os("HOME").unwrap());
    assert_eq!(tilde(&home.join("Pictures/x")), "~/Pictures/x");
    assert_eq!(tilde(&home), "~");
    assert_eq!(tilde(Path::new("/tmp/x")), "/tmp/x");
}

#[test]
fn question_mark_uses_the_shifted_key() {
    use crate::crop_overlay::key_message;
    use iced::keyboard::Modifiers;
    // What winit sends for Shift+/ on a US layout: `key` without Shift, `modified_key` with it.
    let (slash, question) = (Key::Character("/".into()), Key::Character("?".into()));
    let msg = key_message(&slash, &question, Modifiers::SHIFT, Modes::default());
    assert!(matches!(msg, Some(Message::Action(Action::ToggleHelp))), "{msg:?}");
    assert!(key_message(&slash, &slash, Modifiers::empty(), Modes::default()).is_none());
}

#[test]
fn vim_keys() {
    let mut h = harness();
    h.until("img1 shown", |h| h.bounds("photo").is_some());
    h.keys(Key::Character("l".into()), 2);
    assert_eq!(h.status(), "img3-exif6.jpg · 3 / 9");
    h.keys(Key::Character("j".into()), 1);
    h.keys(Key::Character("h".into()), 1);
    h.keys(Key::Character("k".into()), 1);
    assert!(h.status().ends_with("2 / 9"), "{}", h.status());
    h.keys(Key::Character("G".into()), 1);
    assert!(h.status().ends_with("9 / 9"), "{}", h.status());
    h.keys(Key::Character("g".into()), 1);
    assert!(h.status().ends_with("1 / 9"), "{}", h.status());
    h.keys(Key::Named(Named::End), 1);
    assert!(h.status().ends_with("9 / 9"), "{}", h.status());
    h.keys(Key::Named(Named::Home), 1);
    assert!(h.status().ends_with("1 / 9"), "{}", h.status());
}

#[test]
fn shifted_g_is_last() {
    use crate::crop_overlay::key_message;
    use iced::keyboard::Modifiers;
    let (g, big_g) = (Key::Character("g".into()), Key::Character("G".into()));
    let msg = |k, m, mods| key_message(k, m, mods, Modes::default());
    assert!(matches!(msg(&g, &big_g, Modifiers::SHIFT), Some(Message::Action(Action::Last))));
    assert!(matches!(msg(&g, &g, Modifiers::empty()), Some(Message::Action(Action::First))));
    assert!(msg(&g, &g, Modifiers::CTRL).is_none(), "Ctrl+G is not a shortcut");
}

#[test]
fn i_is_info_shift_e_edits() {
    use crate::crop_overlay::key_message;
    use iced::keyboard::Modifiers;
    let (e, big_e, i) = (Key::Character("e".into()), Key::Character("E".into()), Key::Character("i".into()));
    let msg = |k, m, mods| key_message(k, m, mods, Modes::default());
    assert!(matches!(msg(&i, &i, Modifiers::empty()), Some(Message::Action(Action::ToggleInfoPanel))));
    assert!(matches!(msg(&e, &big_e, Modifiers::SHIFT), Some(Message::Action(Action::ToggleEditsPanel))));
    assert!(matches!(
        msg(&e, &e, Modifiers::empty()),
        Some(Message::Action(Action::OpenTool { tool: photo_cruiser_core::Tool::Exposure }))
    ));
}

#[test]
fn q_does_not_quit() {
    use crate::crop_overlay::key_message;
    let q = Key::Character("q".into());
    // It opens Straighten; nothing quits on a single key.
    assert!(matches!(
        key_message(&q, &q, iced::keyboard::Modifiers::empty(), Modes::default()),
        Some(Message::Action(Action::OpenTool { tool: photo_cruiser_core::Tool::Straighten }))
    ));
}

// ---------------------------------------------------------------------------------------
// The star

#[test]
fn star_keys() {
    use crate::crop_overlay::key_message;
    use crate::crop_overlay::physical_message;
    use iced::keyboard::Modifiers;
    use iced::keyboard::key::{Code, Physical};
    let act = |m: Option<Message>| match m {
        Some(Message::Action(a)) => Some(a),
        _ => None,
    };
    // By position: the `1` key types `+` on a Czech layout.
    let one = Physical::Code(Code::Digit1);
    let (photo, grid) = (Modes::default(), Modes { grid: true, ..Modes::default() });
    let at = |mods, m| act(physical_message(&one, mods, m).expect("the 1 key is matched by position"));
    assert_eq!(at(Modifiers::empty(), photo), Some(Action::ToggleStar));
    assert_eq!(at(Modifiers::CTRL, grid), Some(Action::ToggleStarredOnly));
    assert_eq!(at(Modifiers::SHIFT, photo), Some(Action::ZoomActual));
    assert_eq!(at(Modifiers::SHIFT, grid), None);
    assert_eq!(at(Modifiers::empty(), Modes { palette: true, ..photo }), None, "typed into the palette");
    assert!(physical_message(&Physical::Code(Code::Digit2), Modifiers::empty(), photo).is_none());
    // Without a known position: by what was typed.
    let (c1, bang, other) =
        (Key::Character("1".into()), Key::Character("!".into()), Key::Character("§".into()));
    let typed = |k, m, mods| act(key_message(k, m, mods, photo));
    assert_eq!(typed(&c1, &c1, Modifiers::empty()), Some(Action::ToggleStar));
    assert_eq!(typed(&c1, &c1, Modifiers::CTRL), Some(Action::ToggleStarredOnly));
    assert_eq!(typed(&c1, &bang, Modifiers::SHIFT), Some(Action::ZoomActual));
    assert_eq!(typed(&other, &other, Modifiers::SHIFT), None, "Shift + an unbound key");
}

#[test]
fn update_star_writes_the_file_and_moves_on() {
    use photo_cruiser_core::rating;
    let dir = tempfile::tempdir().unwrap();
    copy_dir(&fixtures(), dir.path());
    let mut s = opened(dir.path());
    assert!(s.ratings_read(), "every photo's star is read at open");
    assert_eq!(s.star(), Some(false));
    s.apply(&Action::ShowPhoto { index: Some(1) }); // img2.jpg
    settle(&mut s);
    s.apply(&Action::ToggleStar);
    assert_eq!(s.index, 1, "stays on the photo");
    settle(&mut s);
    let jpg = dir.path().join("img2.jpg");
    assert_eq!(rating::read(&jpg).unwrap(), 1);
    assert_eq!(s.status(), "img2.jpg · 2 / 9 · starred");
    assert_eq!(s.dump(None, None).star, Some(true));
    // Again: the star goes.
    s.apply(&Action::ToggleStar);
    settle(&mut s);
    assert_eq!(rating::read(&jpg).unwrap(), 0);
    assert_eq!(s.index, 1);
    // HEIC: a sidecar. The last photo stays current.
    s.apply(&Action::Goto { index: 4 });
    s.apply(&Action::ToggleStar);
    s.apply(&Action::Last);
    s.apply(&Action::ToggleStar);
    settle(&mut s);
    assert_eq!(s.index, 8);
    assert!(dir.path().join("img5.HEIC.xmp").is_file());
    assert_eq!(rating::read(&dir.path().join("img5.HEIC")).unwrap(), 1);
    assert!(s.errors.iter().all(|e| !e.contains("star")), "{:?}", s.errors);
    // Read back by a new session.
    let s = opened(dir.path());
    let starred: Vec<_> = (0..s.len()).filter(|i| s.starred(*i)).collect();
    assert_eq!(starred, [4, 8]);
}

#[test]
fn reject_keys() {
    use crate::crop_overlay::key_message;
    use iced::keyboard::Modifiers;
    let (x, big_x) = (Key::Character("x".into()), Key::Character("X".into()));
    let act = |k, m, mods, modes| match key_message(k, m, mods, modes) {
        Some(Message::Action(a)) => Some(a),
        _ => None,
    };
    let (photo, grid, crop) = (
        Modes::default(),
        Modes { grid: true, ..Modes::default() },
        Modes { crop: true, ..Modes::default() },
    );
    for m in [photo, grid, crop] {
        assert_eq!(act(&x, &big_x, Modifiers::SHIFT, m), Some(Action::ToggleReject));
    }
    assert_eq!(act(&x, &x, Modifiers::empty(), photo), None, "plain X doesn't reject");
    assert_eq!(act(&x, &x, Modifiers::empty(), grid), None);
    assert_eq!(act(&x, &x, Modifiers::empty(), crop), Some(Action::SwapAspect));
    for m in [photo, grid, crop] {
        assert_eq!(act(&x, &big_x, Modifiers::CTRL | Modifiers::SHIFT, m), Some(Action::ToggleHideRejected));
    }
    assert_eq!(act(&x, &x, Modifiers::CTRL, photo), None, "Ctrl+X is not taken");
}

#[test]
fn update_reject_writes_the_file_and_replaces_the_star() {
    use photo_cruiser_core::rating;
    let dir = tempfile::tempdir().unwrap();
    copy_dir(&fixtures(), dir.path());
    let mut s = opened(dir.path());
    s.apply(&Action::ShowPhoto { index: Some(1) }); // img2.jpg
    settle(&mut s);
    s.apply(&Action::ToggleStar);
    s.apply(&Action::ToggleReject);
    assert_eq!(s.index, 1, "stays on the photo");
    settle(&mut s);
    let jpg = dir.path().join("img2.jpg");
    assert_eq!(rating::read(&jpg).unwrap(), -1);
    assert_eq!(s.status(), "img2.jpg · 2 / 9 · rejected");
    let d = s.dump(None, None);
    assert_eq!((d.star, d.rejected), (Some(false), Some(true)));
    assert!(s.rejected_at(1) && !s.starred(1));
    // Starring takes the reject away.
    s.apply(&Action::ToggleStar);
    settle(&mut s);
    assert_eq!((rating::read(&jpg).unwrap(), s.rejected()), (1, Some(false)));
    // Rejected again, then not: rating 0.
    s.apply(&Action::ToggleReject);
    s.apply(&Action::ToggleReject);
    settle(&mut s);
    assert_eq!(rating::read(&jpg).unwrap(), 0);
    // HEIC: a sidecar; read back by a new session.
    s.apply(&Action::Goto { index: 4 });
    s.apply(&Action::ToggleReject);
    settle(&mut s);
    assert!(s.errors.is_empty(), "{:?}", s.errors);
    let s = opened(dir.path());
    let rejected: Vec<_> = (0..s.len()).filter(|i| s.rejected_at(*i)).collect();
    assert_eq!(rejected, [4]);
}

#[test]
fn update_starred_only() {
    let dir = tempfile::tempdir().unwrap();
    copy_dir(&fixtures(), dir.path());
    for name in ["img2.jpg", "img5.HEIC", "img9.webp"] {
        photo_cruiser_core::rating::star(&dir.path().join(name), true).unwrap();
    }
    let mut s = State::new(TEST_MAX_SIDE, Duration::ZERO);
    s.names = true;
    s.apply(&Action::Open { path: dir.path().join("img3-exif6.jpg") });
    // Turned on before the stars are read: it waits for them.
    s.apply(&Action::ToggleStarredOnly);
    assert_eq!((s.starred_only, s.filtered, s.len()), (true, false, 9));
    assert!(s.status().ends_with(" — reading stars…"), "{}", s.status());
    settle(&mut s);
    assert!(s.filtered);
    let names: Vec<_> = s.folder.as_ref().unwrap().entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, ["img2.jpg", "img5.HEIC", "img9.webp"]);
    // img3 isn't starred: the next starred one is current.
    assert_eq!(s.current_name(), Some("img5.HEIC"));
    assert_eq!(s.status(), "img5.HEIC · 2 / 3 starred");
    assert!(s.picture().is_some(), "the photo shows");
    // Unstarred, it stays listed until the filter is turned on again.
    s.apply(&Action::ToggleStar);
    settle(&mut s);
    assert_eq!(s.status(), "img5.HEIC · 2 / 3 starred · star removed");
    s.apply(&Action::ToggleStarredOnly);
    settle(&mut s);
    assert_eq!((s.len(), s.current_name()), (9, Some("img5.HEIC")), "all again, same photo");
    s.apply(&Action::ToggleStarredOnly);
    settle(&mut s);
    assert_eq!((s.len(), s.current_name()), (2, Some("img9.webp")));
    // The switch holds for the next folder too.
    let other = tempfile::tempdir().unwrap();
    copy_dir(&fixtures(), other.path());
    photo_cruiser_core::rating::star(&other.path().join("img1.png"), true).unwrap();
    s.apply(&Action::Open { path: other.path().into() });
    settle(&mut s);
    assert_eq!((s.len(), s.starred_only, s.filtered), (1, true, true));
    assert_eq!(s.current_name(), Some("img1.png"));
    s.apply(&Action::ToggleStarredOnly);
    s.apply(&Action::Open { path: dir.path().into() });
    settle(&mut s);
    assert_eq!((s.len(), s.starred_only), (9, false));
    assert!(s.errors.is_empty(), "{:?}", s.errors);
}

#[test]
fn update_hide_rejected() {
    let dir = tempfile::tempdir().unwrap();
    copy_dir(&fixtures(), dir.path());
    photo_cruiser_core::rating::star(&dir.path().join("img2.jpg"), true).unwrap();
    for name in ["img3-exif6.jpg", "img5.HEIC"] {
        photo_cruiser_core::rating::reject(&dir.path().join(name), true).unwrap();
    }
    let mut s = State::new(TEST_MAX_SIDE, Duration::ZERO);
    s.names = true;
    s.apply(&Action::Open { path: dir.path().join("img3-exif6.jpg") });
    // Turned on before the ratings are read: it waits for them.
    s.apply(&Action::ToggleHideRejected);
    assert_eq!((s.hide_rejected, s.rejected_hidden, s.len()), (true, false, 9));
    assert!(s.status().ends_with(" — reading stars…"), "{}", s.status());
    settle(&mut s);
    assert!(s.rejected_hidden);
    let names: Vec<_> = s.folder.as_ref().unwrap().entries.iter().map(|e| e.name.clone()).collect();
    assert_eq!(names.len(), 7);
    assert!(!names.iter().any(|n| n == "img3-exif6.jpg" || n == "img5.HEIC"), "{names:?}");
    // img3 is rejected: the next one listed is current.
    assert_eq!(s.current_name(), Some("img4.AVIF"));
    assert!(s.position().ends_with(" / 7 not rejected"), "{}", s.position());
    // Rejected now, it stays listed until a filter is switched again.
    s.apply(&Action::ToggleReject);
    settle(&mut s);
    assert_eq!((s.len(), s.current_name()), (7, Some("img4.AVIF")));
    assert!(s.status().contains(" · rejected"), "{}", s.status());
    // With "starred only" too: only the starred one.
    s.apply(&Action::ToggleStarredOnly);
    settle(&mut s);
    assert_eq!((s.len(), s.position()), (1, "1 / 1 starred".to_string()));
    s.apply(&Action::ToggleStarredOnly);
    settle(&mut s);
    assert_eq!(s.len(), 6, "img4 is left out now");
    // The switch holds for the next folder; off again lists all.
    s.apply(&Action::Open { path: dir.path().into() });
    settle(&mut s);
    assert_eq!((s.len(), s.rejected_hidden), (6, true));
    s.apply(&Action::ToggleHideRejected);
    settle(&mut s);
    assert_eq!((s.len(), s.hide_rejected, s.rejected_hidden), (9, false, false));
    assert!(s.errors.is_empty(), "{:?}", s.errors);
}

#[test]
fn update_star_follows_a_converted_photo() {
    let dir = tempfile::tempdir().unwrap();
    copy_dir(&fixtures(), dir.path());
    let mut s = opened(dir.path());
    s.apply(&Action::ShowPhoto { index: Some(4) }); // img5.HEIC
    settle(&mut s);
    s.apply(&Action::SetCrop(Rect::new(0.0, 0.0, 100.0, 100.0)));
    s.apply(&Action::Save);
    s.apply(&Action::ToggleStar);
    settle(&mut s);
    assert_eq!((s.current_name(), s.star()), (Some("img5.jpg"), Some(true)));
    assert_eq!(photo_cruiser_core::rating::read(&dir.path().join("img5.jpg")).unwrap(), 1);
    assert!(s.errors.is_empty(), "{:?}", s.errors);
}

#[test]
fn star_in_the_grid_and_photo_view() {
    let mut h = grid_harness();
    h.until("grid", |h| h.status() == "img1.png · 1 / 9");
    h.keys(Key::Character("1".into()), 1);
    h.until("starred", |h| h.status().starts_with("img1.png · 1 / 9 · starred"));
    h.keys(Key::Named(Named::Enter), 1);
    h.until("photo with its star", |h| h.bounds("photo").is_some() && h.bounds("star").is_some());
    h.keys(Key::Character("1".into()), 1);
    h.until("unstarred", |h| h.status().starts_with("img1.png · 1 / 9") && h.bounds("star").is_none());
}

// ---------------------------------------------------------------------------------------
// Edits: apply, undo, save (on the temp copy of the fixtures)

fn probe_size(p: &Path) -> (u32, u32) {
    let p = photo_cruiser_core::probe(p).unwrap();
    (p.width, p.height)
}

fn crop_ops(x: f32, y: f32, w: f32, h: f32) -> Vec<photo_cruiser_core::Op> {
    vec![photo_cruiser_core::Op::Crop(Rect::new(x, y, w, h))]
}

#[test]
fn update_apply_save_undo_revert() {
    let mut s = opened(&fixtures());
    s.apply(&Action::ShowPhoto { index: Some(1) }); // img2.jpg, 320×240
    settle(&mut s);
    let photo = s.current_path().unwrap().to_path_buf();
    let input = std::fs::read(&photo).unwrap();
    s.apply(&Action::ToggleCrop);
    s.apply(&Action::SetCrop(Rect::new(20.0, 10.0, 200.0, 150.0)));
    assert!(s.stack().is_empty(), "a selection is a draft");
    s.apply(&Action::ApplyCrop);
    assert_eq!((s.mode, s.stack().ops, s.dirty()), (Mode::Browse, crop_ops(20.0, 10.0, 200.0, 150.0), true));
    settle(&mut s);
    assert_eq!(s.picture().unwrap().source, (200, 150), "the cropped photo shows");
    let sidecar = photo.parent().unwrap().join(".photo-cruiser/edits/img2.jpg.json");
    assert!(sidecar.exists(), "edits written at once");
    assert_eq!(probe_size(&photo), (320, 240), "not saved while on the photo");

    // Crop mode shows the whole original, the crop selected.
    s.apply(&Action::ToggleCrop);
    assert_eq!(s.crop.selection, Some(Rect::new(20.0, 10.0, 200.0, 150.0)));
    settle(&mut s);
    assert_eq!(s.picture().unwrap().source, (320, 240));
    s.apply(&Action::ExitCrop);

    // Leaving saves.
    s.apply(&Action::Next);
    assert_eq!(s.saving(), [photo.as_path()]);
    assert!(s.status().ends_with("— saving…"), "{}", s.status());
    settle(&mut s);
    assert_eq!(probe_size(&photo), (200, 150));
    s.apply(&Action::Prev);
    settle(&mut s);
    let v = serde_json::to_value(s.dump(None, None)).unwrap();
    assert_eq!((v["dirty"].as_bool(), v["edits"][0]["w"].as_f64()), (Some(false), Some(200.0)));
    assert_eq!(v["saved"][0]["w"].as_f64(), Some(200.0));
    assert!(v["backup"].as_str().unwrap().ends_with(".photo-cruiser/originals/img2.jpg"));
    assert_eq!(s.picture().unwrap().source, (200, 150), "rendered from the backup, cropped once");

    // Undo works across the save; redo.
    s.apply(&Action::Undo);
    assert_eq!((s.stack().ops.len(), s.dirty()), (0, true));
    s.apply(&Action::Redo);
    assert_eq!((s.stack().ops.len(), s.dirty()), (1, false));

    // Revert: the original, byte for byte, at once.
    s.apply(&Action::Revert);
    settle(&mut s);
    assert_eq!(std::fs::read(&photo).unwrap(), input);
    assert!(!s.dirty() && s.stack().is_empty() && !sidecar.exists());
    assert_eq!(s.picture().unwrap().source, (320, 240));
    assert!(s.errors.is_empty(), "{:?}", s.errors);
}

#[test]
fn update_draft_applied_on_leaving_dropped_by_esc() {
    let mut s = opened(&fixtures());
    s.apply(&Action::ShowPhoto { index: Some(1) });
    settle(&mut s);
    s.apply(&Action::SetCrop(Rect::new(0.0, 0.0, 100.0, 100.0)));
    s.apply(&Action::ExitCrop);
    assert!(s.stack().is_empty() && !s.dirty(), "Esc drops the draft");
    // Draw and press →: applied and saved, crop mode stays for the next photo.
    s.apply(&Action::SetCrop(Rect::new(0.0, 0.0, 100.0, 100.0)));
    let photo = s.current_path().unwrap().to_path_buf();
    s.apply(&Action::Next);
    assert_eq!(
        (s.mode, s.crop.selection),
        (Mode::Crop, Some(Rect::new(0.0, 0.0, 240.0, 320.0))),
        "preselected"
    );
    settle(&mut s);
    assert_eq!(probe_size(&photo), (100, 100));
    // A square preselection, left untouched: leaving doesn't apply it.
    s.apply(&Action::SetAspect { aspect: photo_cruiser_core::crop::Aspect::Ratio { w: 1.0, h: 1.0 } });
    assert_eq!(s.crop.selection, Some(Rect::new(0.0, 40.0, 240.0, 240.0)));
    let img3 = s.current_path().unwrap().to_path_buf();
    // Back in crop mode on it: its crop is the selection; Esc keeps the applied crop.
    s.apply(&Action::Prev);
    assert!(s.edits.get(&img3).is_none_or(|p| p.edits.stack.is_empty()), "not applied");
    assert_eq!(s.crop.selection, Some(Rect::new(0.0, 0.0, 100.0, 100.0)));
    s.apply(&Action::ExitCrop);
    assert_eq!(s.stack().ops, crop_ops(0.0, 0.0, 100.0, 100.0));
}

#[test]
fn update_rotate_with_crop() {
    use photo_cruiser_core::Op;
    let mut s = opened(&fixtures());
    s.apply(&Action::ShowPhoto { index: Some(1) }); // img2.jpg, 320×240
    settle(&mut s);
    let photo = s.current_path().unwrap().to_path_buf();
    s.apply(&Action::RotateRight);
    settle(&mut s);
    assert_eq!((s.picture().unwrap().source, s.dirty()), ((240, 320), true));

    // Crop mode shows the turned original; the top strip of it is the original's left one.
    s.apply(&Action::SetCrop(Rect::new(0.0, 0.0, 240.0, 100.0)));
    settle(&mut s);
    assert_eq!(s.picture().unwrap().source, (240, 320));
    s.apply(&Action::ApplyCrop);
    let crop = Op::Crop(Rect::new(0.0, 0.0, 100.0, 240.0));
    assert_eq!(s.stack().ops, [crop.clone(), Op::Rotate { quarters: 1 }]);
    settle(&mut s);
    assert_eq!(s.picture().unwrap().source, (240, 100));
    s.apply(&Action::ToggleCrop);
    assert_eq!(s.crop.selection, Some(Rect::new(0.0, 0.0, 240.0, 100.0)), "selected as shown");

    // A draft turns with the photo.
    s.apply(&Action::RotateLeft);
    assert_eq!(s.crop.selection, Some(Rect::new(0.0, 0.0, 100.0, 240.0)));
    assert_eq!(s.stack().ops, [crop]);
    s.apply(&Action::RotateLeft);
    assert_eq!(s.crop.selection, Some(Rect::new(0.0, 220.0, 240.0, 100.0)));
    s.apply(&Action::ApplyCrop);

    // Leaving saves; from the backup, the photo is cropped and turned once.
    s.apply(&Action::Next);
    settle(&mut s);
    assert_eq!(probe_size(&photo), (240, 100));
    s.apply(&Action::Prev);
    settle(&mut s);
    assert_eq!(s.picture().unwrap().source, (240, 100));
    s.apply(&Action::ToggleCrop);
    assert_eq!(s.crop.selection, Some(Rect::new(0.0, 220.0, 240.0, 100.0)));
    assert!(s.errors.is_empty(), "{:?}", s.errors);
}

#[test]
fn update_rotate_in_the_grid_saves_at_once() {
    let mut s = opened(&fixtures());
    s.apply(&Action::Goto { index: 1 });
    let photo = s.current_path().unwrap().to_path_buf();
    let input = std::fs::read(&photo).unwrap();
    s.apply(&Action::RotateLeft);
    assert_eq!(s.view, View::Grid);
    settle(&mut s);
    assert_eq!((probe_size(&photo), s.dirty()), ((240, 320), false));
    // Turning back (or undoing) restores the original.
    s.apply(&Action::RotateRight);
    settle(&mut s);
    assert_eq!(std::fs::read(&photo).unwrap(), input);
    s.apply(&Action::Undo);
    settle(&mut s);
    assert_eq!(probe_size(&photo), (240, 320));
    assert!(s.errors.is_empty(), "{:?}", s.errors);
}

#[test]
fn rotate_keys() {
    use crate::crop_overlay::key_message;
    use iced::keyboard::Modifiers;
    // Shift+R / Shift+L turn; plain `l` is still the next photo.
    for (c, action) in [("r", Action::RotateRight), ("l", Action::RotateLeft)] {
        let (key, shifted) = (Key::Character(c.into()), Key::Character(c.to_uppercase().into()));
        let msg = key_message(&key, &shifted, Modifiers::SHIFT, Modes::default());
        assert!(matches!(&msg, Some(Message::Action(a)) if *a == action), "{c}: {msg:?}");
    }
    let l = Key::Character("l".into());
    let msg = key_message(&l, &l, Modifiers::empty(), Modes::default());
    assert!(matches!(msg, Some(Message::Action(Action::Next))), "{msg:?}");
    let r = Key::Character("r".into());
    assert!(key_message(&r, &r, Modifiers::empty(), Modes::default()).is_none());
    let u = Key::Character("u".into());
    let msg = key_message(&u, &u, Modifiers::empty(), Modes::default());
    assert!(matches!(msg, Some(Message::Action(Action::Undo))), "u is undo: {msg:?}");
}

#[test]
fn update_quit_waits_for_saves() {
    let mut s = opened(&fixtures());
    s.apply(&Action::ShowPhoto { index: Some(1) });
    settle(&mut s);
    s.apply(&Action::SetCrop(Rect::new(0.0, 0.0, 100.0, 100.0)));
    assert_eq!(s.apply(&Action::Quit), Effect::None, "saves first");
    assert!(s.quitting);
    assert_eq!(s.status(), "Saving 1 photo…");
    while let Some(io) = s.next_io() {
        s.finish_io(io_job(io));
    }
    assert!(s.io_idle());
    assert_eq!(probe_size(&fixtures().join("img2.jpg")), (100, 100));
    // Nothing to save: quits at once.
    assert_eq!(s.apply(&Action::Quit), Effect::Quit);
}

#[test]
fn update_saves_edits_left_from_a_crash() {
    let photo = fixtures().join("img2.jpg");
    let stack = photo_cruiser_core::EditStack::default()
        .with(photo_cruiser_core::Op::Crop(Rect::new(0.0, 0.0, 64.0, 48.0)));
    photo_cruiser_core::store::store_stack(&photo, &stack).unwrap();
    let mut s = State::new(TEST_MAX_SIDE, Duration::ZERO);
    s.apply(&Action::Open { path: fixtures() });
    assert_eq!(s.saving(), [photo.as_path()]);
    assert!(s.status().ends_with("— saving 1 photo edited last time"), "{}", s.status());
    settle(&mut s);
    assert_eq!(probe_size(&photo), (64, 48));
    assert!(!s.status().contains("saving"), "{}", s.status());
}

#[test]
fn update_failed_save_stays_dirty() {
    let mut s = opened(&fixtures().join("save")); // anim.gif first
    s.apply(&Action::ShowPhoto { index: Some(0) });
    settle(&mut s);
    assert_eq!(s.current_name(), Some("anim.gif"));
    s.apply(&Action::SetCrop(Rect::new(0.0, 0.0, 10.0, 10.0)));
    s.apply(&Action::Save);
    settle(&mut s);
    assert!(s.dirty());
    assert!(s.status().contains("— not saved: "), "{}", s.status());
    assert!(s.errors.last().unwrap().contains("animated images can't be edited"), "{:?}", s.errors);
    assert!(s.save_failed.contains_key(s.current_path().unwrap()));
}

#[test]
fn update_converted_photo_keeps_its_place() {
    let mut s = opened(&fixtures());
    s.apply(&Action::ShowPhoto { index: Some(4) }); // img5.HEIC
    settle(&mut s);
    s.apply(&Action::SetCrop(Rect::new(0.0, 0.0, 100.0, 100.0)));
    s.apply(&Action::Save);
    settle(&mut s);
    assert_eq!((s.index, s.current_name()), (4, Some("img5.jpg")));
    assert!(!s.dirty());
    assert_eq!(s.picture().unwrap().source, (100, 100));
    s.apply(&Action::Revert);
    settle(&mut s);
    assert_eq!(s.current_name(), Some("img5.HEIC"));
    assert!(s.errors.is_empty(), "{:?}", s.errors);
}

#[test]
fn edit_keys() {
    use crate::crop_overlay::key_message;
    use iced::keyboard::Modifiers;
    let z = Key::Character("z".into());
    let crop = Modes { crop: true, ..Modes::default() };
    let action = |k: &Key, mods, m| match key_message(k, k, mods, m) {
        Some(Message::Action(a)) => a,
        other => panic!("{other:?}"),
    };
    assert_eq!(action(&z, Modifiers::CTRL, Modes::default()), Action::Undo);
    assert_eq!(action(&z, Modifiers::CTRL | Modifiers::SHIFT, Modes::default()), Action::Redo);
    assert_eq!(action(&Key::Character("y".into()), Modifiers::CTRL, Modes::default()), Action::Redo);
    assert_eq!(action(&Key::Character("s".into()), Modifiers::CTRL, Modes::default()), Action::Save);
    assert_eq!(action(&Key::Named(Named::Enter), Modifiers::empty(), crop), Action::ApplyCrop);
    assert_eq!(action(&z, Modifiers::empty(), Modes::default()), Action::NextLayout, "plain Z unchanged");
}

#[test]
fn enter_applies_arrow_saves_failed_dot() {
    let mut h = harness(); // img1.png
    h.keys(Key::Named(Named::ArrowRight), 1); // img2.jpg
    h.until("img2", |h| h.status().starts_with("img2.jpg") && h.bounds("photo").is_some());
    h.keys(Key::Character("c".into()), 1);
    assert!(h.bounds("apply").is_some(), "Apply button in crop mode");
    let fit = h.fit((320, 240));
    h.drag(Point::new(fit.x + 10.0, fit.y + 10.0), Point::new(fit.x + fit.w / 2.0, fit.y + fit.h / 2.0));
    h.keys(Key::Named(Named::Enter), 1);
    assert!(!h.status().contains("crop"), "applied, crop mode left: {}", h.status());
    h.until("cropped photo shown", |h| h.bounds("photo").is_some() && h.bounds("apply").is_none());
    h.keys(Key::Named(Named::ArrowRight), 1);
    let photo = fixtures().join("img2.jpg");
    h.until("saved", |h| !h.status().contains("saving") && probe_size(&photo).0 < 320);
}

#[test]
fn failed_save_dot_in_grid() {
    let cfg = Config {
        folder: Some(fixtures().join("save")), // anim.gif first
        max_side: TEST_MAX_SIDE,
        transition: Duration::ZERO,
        script: None,
        settings: None,
        cache: None,
        bucket: None,
    };
    let mut h = Harness::new(app::application(cfg));
    h.keys(Key::Named(Named::Enter), 1);
    h.until("anim.gif", |h| h.bounds("photo").is_some());
    h.keys(Key::Character("c".into()), 1);
    let fit = h.fit((64, 48));
    h.drag(Point::new(fit.x + 10.0, fit.y + 10.0), Point::new(fit.x + fit.w / 2.0, fit.y + fit.h / 2.0));
    h.keys(Key::Named(Named::Escape), 1); // drops the draft, leaves crop mode
    assert!(h.bounds("failed").is_none());
    h.keys(Key::Character("c".into()), 1);
    h.drag(Point::new(fit.x + 10.0, fit.y + 10.0), Point::new(fit.x + fit.w / 2.0, fit.y + fit.h / 2.0));
    h.emu.update(&h.prog, Action::Save.into()); // Ctrl+S (keys with modifiers: see `edit_keys`)
    h.until("save failed", |h| h.status().contains("not saved: "));
    h.keys(Key::Named(Named::Escape), 1); // back to the grid (Save left crop mode)
    h.until("grid with a dot", |h| h.bounds("failed").is_some());
}

fn palette_labels(s: &State) -> Vec<String> {
    crate::palette::filtered(s).into_iter().map(|c| c.label).collect()
}

#[test]
fn update_palette_lists_what_can_be_done_sorted() {
    let mut s = opened(&fixtures()); // grid, img1.png
    s.apply(&Action::TogglePalette);
    let grid = palette_labels(&s);
    assert!(grid.is_sorted_by_key(|l| l.to_lowercase()), "alphabetical: {grid:?}");
    for l in ["Open photo", "Next photo", "Last photo", "Crop", "Big thumbnails", "Open folder…", "Quit"] {
        assert!(grid.contains(&l.into()), "{l} in {grid:?}");
    }
    for l in ["All photos", "Previous photo", "Small thumbnails", "Undo", "Save", "Apply crop"] {
        assert!(!grid.contains(&l.into()), "{l} not in {grid:?}");
    }

    // Typing filters (every word, any case) and focuses the first row; ↓/↑ wrap.
    s.apply(&Action::PaletteQuery { query: "PHO".into() });
    let want = ["About Photo Cruiser", "Last photo", "Next photo", "Open photo"];
    assert_eq!(palette_labels(&s), want.map(String::from), "no First / Previous on the first photo");
    s.apply(&Action::PaletteQuery { query: "photo n".into() });
    assert_eq!(palette_labels(&s), ["Next photo", "Open photo"].map(String::from));
    s.apply(&Action::PalettePrev);
    assert_eq!(s.palette.as_ref().unwrap().focus, 1);
    s.apply(&Action::PaletteNext);
    assert_eq!(s.palette.as_ref().unwrap().focus, 0);
    s.apply(&Action::PaletteQuery { query: "zzz".into() });
    assert!(palette_labels(&s).is_empty());
    s.apply(&Action::PaletteNext);
    assert_eq!(s.palette.as_ref().unwrap().focus, 0, "nothing to move to");

    // Any other action closes it.
    s.apply(&Action::Next);
    assert!(s.palette.is_none());

    // Photo view, cropping: the crop's actions; after applying: undo, save, reset.
    s.apply(&Action::ShowPhoto { index: Some(1) }); // img2.jpg
    settle(&mut s);
    s.apply(&Action::SetCrop(Rect::new(20.0, 10.0, 200.0, 150.0)));
    s.apply(&Action::TogglePalette);
    let crop = palette_labels(&s);
    for l in ["All photos", "Apply crop", "Cancel crop", "Aspect ratio free", "Aspect ratio 1:1", "Save"] {
        assert!(crop.contains(&l.into()), "{l} in {crop:?}");
    }
    assert!(!crop.contains(&"Aspect ratio original".into()), "the aspect in use");
    assert!(!crop.contains(&"Crop".into()) && !crop.contains(&"Open photo".into()));
    s.apply(&Action::ApplyCrop);
    s.apply(&Action::TogglePalette);
    let edited = palette_labels(&s);
    for l in ["Crop", "Exposure", "Auto levels", "Undo", "Save", "Reset edits", "Revert to original"] {
        assert!(edited.contains(&l.into()), "{l} in {edited:?}");
    }
    assert!(!edited.contains(&"Redo".into()));
    s.apply(&Action::TogglePalette);
    assert!(s.palette.is_none(), "Ctrl+K again closes it");
}

#[test]
fn palette_keys() {
    use crate::crop_overlay::key_message;
    use iced::keyboard::Modifiers;
    let k = Key::Character("k".into());
    let m = key_message(&k, &k, Modifiers::CTRL, Modes::default());
    assert!(matches!(m, Some(Message::Action(Action::TogglePalette))), "{m:?}");
    let open = Modes { palette: true, ..Modes::default() };
    assert!(
        key_message(&Key::Character("c".into()), &k, Modifiers::empty(), open).is_none(),
        "keys go to the field"
    );
}

#[test]
fn palette_type_move_and_pick() {
    let mut h = harness(); // img1.png
    h.until("img1 shown", |h| h.bounds("photo").is_some());
    h.emu.update(&h.prog, Action::TogglePalette.into());
    assert!(h.bounds("palette").is_some() && h.has_text("Keyboard shortcuts"));
    // The field's focus comes as a task.
    std::thread::sleep(Duration::from_millis(50));
    h.pump();

    // Typed into the field; ↓ moves the focus, Enter picks it.
    h.run(Interaction::Keyboard(Keyboard::Typewrite("photo".into())));
    assert!(!h.has_text("Keyboard shortcuts") && h.has_text("All photos"), "filtered");
    assert!(h.bounds("palette-focus").unwrap().contains(h.text_center("About Photo Cruiser")));
    h.keys(Key::Named(Named::ArrowDown), 2);
    assert!(h.bounds("palette-focus").unwrap().contains(h.text_center("Last photo")));
    h.keys(Key::Named(Named::Enter), 1);
    assert!(h.bounds("palette").is_none());
    h.until("last photo", |h| h.status().contains("9 / 9"));

    // Esc closes it; so does a click outside; a click on a row picks it.
    h.emu.update(&h.prog, Action::TogglePalette.into());
    h.keys(Key::Named(Named::Escape), 1);
    assert!(h.bounds("palette").is_none() && h.bounds("grid").is_none(), "Esc only closes the palette");
    h.emu.update(&h.prog, Action::TogglePalette.into());
    let target = Some(Target::Point(Point::new(5.0, 700.0)));
    h.run(Interaction::Mouse(Mouse::Click { button: Button::Left, target }));
    assert!(h.bounds("palette").is_none(), "a click outside closes it");
    h.emu.update(&h.prog, Action::TogglePalette.into());
    let target = Some(Target::Text("Keyboard shortcuts".into()));
    h.run(Interaction::Mouse(Mouse::Click { button: Button::Left, target }));
    assert!(h.bounds("palette").is_none() && h.bounds("help").is_some());
}

fn exposure(s: &State) -> Option<f32> {
    s.stack().adjust(photo_cruiser_core::Tool::Exposure)
}

#[test]
fn update_exposure_opens_at_auto_drags_live_and_saves_on_leaving() {
    use photo_cruiser_core::EditStack;
    use photo_cruiser_core::{Tool, adjust, render};
    let mut s = opened(&fixtures());
    s.apply(&Action::ShowPhoto { index: Some(1) }); // img2.jpg: white and blue checks
    settle(&mut s);
    let photo = s.current_path().unwrap().to_path_buf();
    s.apply(&Action::OpenTool { tool: Tool::Exposure });
    let opening = s.tool.as_ref().unwrap().opening.expect("the photo is loaded");
    let src = photo_cruiser_core::decode(&photo).unwrap();
    assert_eq!(opening, adjust::opening(&src, &EditStack::default(), Tool::Exposure).unwrap(), "as pcr");
    assert!(opening < -0.5, "bright photo comes out darker: {opening}");
    assert_eq!((exposure(&s), s.dirty()), (Some(opening), true), "applied at once");
    assert!(s.preview.is_some());
    s.apply(&Action::TogglePalette);
    let labels = palette_labels(&s);
    for l in ["Exposure: done", "Exposure: cancel", "Exposure: no change"] {
        assert!(labels.contains(&l.into()), "{l} in {labels:?}");
    }
    assert!(!labels.contains(&"Exposure".into()), "already open");
    assert!(!labels.contains(&"Exposure: auto".into()), "already at auto");
    s.apply(&Action::ClosePalette);
    assert!(s.tool.is_some());

    // Dragging only changes the preview; the release is one step.
    s.apply(&Action::DragAdjust { value: 0.3 });
    s.apply(&Action::DragAdjust { value: 0.5 });
    assert_eq!(exposure(&s), Some(opening));
    let v = serde_json::to_value(s.dump(None, None)).unwrap();
    assert_eq!((v["tool"]["value"].as_f64(), v["tool"]["dragging"].as_bool()), (Some(0.5), Some(true)));
    assert_eq!(v["preview"], true);
    s.apply(&Action::SetAdjust { value: 0.5 });
    assert_eq!(exposure(&s), Some(0.5));
    s.apply(&Action::Undo);
    assert_eq!(exposure(&s), Some(opening), "undo: the opening value");
    assert!(s.tool.is_some(), "undo keeps the tool open");
    s.apply(&Action::Undo);
    assert_eq!(exposure(&s), None, "undo again: as before the tool opened");
    s.apply(&Action::Redo);
    s.apply(&Action::SetAdjust { value: 1.0 });
    s.apply(&Action::AutoAdjust);
    assert_eq!(exposure(&s), Some(opening), "auto: the opening value");
    // No change: 0 EV, the photo as it was, one undoable step.
    s.apply(&Action::NeutralAdjust);
    assert_eq!((exposure(&s), s.tool.as_ref().unwrap().value(&s.stack())), (None, 0.0));
    assert!(s.stack().is_empty() && !s.dirty(), "as it was");
    s.apply(&Action::TogglePalette);
    let labels = palette_labels(&s);
    assert!(labels.contains(&"Exposure: auto".into()) && !labels.contains(&"Exposure: no change".into()));
    s.apply(&Action::Undo);
    assert_eq!(exposure(&s), Some(opening), "undo: back to auto");
    assert!(s.tool.is_some());
    // Esc drops what the tool did.
    s.apply(&Action::CancelTool);
    assert!(s.tool.is_none() && s.stack().is_empty() && !s.dirty());
    settle(&mut s);

    // Crop, then the tool measures the cropped photo; a value already set is kept.
    let crop = Rect::new(0.0, 0.0, 40.0, 40.0); // a corner with the red square
    s.apply(&Action::SetCrop(crop));
    s.apply(&Action::OpenTool { tool: Tool::Exposure });
    assert_eq!(s.mode, Mode::Browse, "the crop is applied");
    assert_eq!(s.tool.as_ref().unwrap().opening, None, "waits for the cropped photo");
    settle(&mut s);
    let cropped = s.tool.as_ref().unwrap().opening.unwrap();
    let crop_stack = EditStack::default().with(photo_cruiser_core::Op::Crop(crop));
    assert_eq!(cropped, adjust::opening(&src, &crop_stack, Tool::Exposure).unwrap());
    assert_ne!(cropped, opening);
    s.apply(&Action::DragAdjust { value: 1.25 });
    s.apply(&Action::CloseTool);
    assert_eq!(exposure(&s), Some(1.25), "closing keeps a dragged value");
    s.apply(&Action::OpenTool { tool: Tool::Exposure });
    settle(&mut s);
    assert_eq!(exposure(&s), Some(1.25), "reopened: the value stays");
    // Turning the photo closes the tool.
    s.apply(&Action::RotateRight);
    assert!(s.tool.is_none());
    s.apply(&Action::Undo);

    // Leaving saves it, rendered like pcr renders it.
    s.apply(&Action::OpenTool { tool: Tool::Exposure });
    s.apply(&Action::Next);
    assert!(s.tool.is_none() && s.preview.is_none());
    settle(&mut s);
    let saved = image::open(&photo).unwrap().into_rgba8();
    let stack = crop_stack.clone().with(photo_cruiser_core::Op::Adjust { tool: Tool::Exposure, value: 1.25 });
    let want = render::render(&src, &stack, Default::default()).unwrap();
    assert_eq!(saved.dimensions(), want.dimensions());
    let diffs: Vec<u8> = saved
        .pixels()
        .zip(want.pixels())
        .flat_map(|(a, b)| (0..3).map(move |c| a.0[c].abs_diff(b.0[c])))
        .collect();
    let mean = diffs.iter().map(|d| f64::from(*d)).sum::<f64>() / diffs.len() as f64;
    assert!(
        mean < 2.0,
        "saved as rendered, up to the JPEG re-encode: mean diff {mean}, max {:?}",
        diffs.iter().max()
    );
    assert!(s.errors.is_empty(), "{:?}", s.errors);
}

#[test]
fn update_levels_opens_at_half_on_the_crop() {
    use photo_cruiser_core::{EditStack, Op, Tool};
    let levels = |s: &State| s.stack().adjust(Tool::Levels);
    let mut s = opened(&fixtures().join("adjust")); // document.jpg
    s.apply(&Action::ShowPhoto { index: Some(0) });
    settle(&mut s);
    let page = Rect::new(60.0, 0.0, 260.0, 240.0);
    s.apply(&Action::SetCrop(page));
    s.apply(&Action::OpenTool { tool: Tool::Levels });
    settle(&mut s);
    assert_eq!(s.tool.as_ref().unwrap().opening, Some(0.5));
    assert_eq!((levels(&s), s.dirty(), s.preview.is_some()), (Some(0.5), true, true));
    let crop = EditStack::default().with(Op::Crop(page));
    s.apply(&Action::Undo);
    assert_eq!(s.stack(), crop, "opening is one step");
    s.apply(&Action::Redo);
    s.apply(&Action::SetAdjust { value: 2.0 });
    s.apply(&Action::AutoAdjust);
    assert_eq!(levels(&s), Some(0.5), "auto: strength 0.5");
    s.apply(&Action::NeutralAdjust);
    assert_eq!(s.stack(), crop, "no change: strength 0");
    s.apply(&Action::Undo);
    assert_eq!(levels(&s), Some(0.5));
    s.apply(&Action::SetAdjust { value: 0.0 });
    assert_eq!(s.stack(), crop, "strength 0 is no step");
    s.apply(&Action::SetAdjust { value: 1.5 });
    s.apply(&Action::CancelTool);
    assert!(s.tool.is_none() && s.stack() == crop, "Esc: as before the tool opened");
    assert!(s.errors.is_empty(), "{:?}", s.errors);
}

/// Show photo `index` of `dir`, open `tool` there and check its fixed `opening`: applied
/// as one undoable step, back on a double-click after moving to `moved`, its neutral value
/// is no step, and Esc after setting `last` leaves the stack as it was.
fn check_fixed_opening(dir: &Path, index: usize, tool: Tool, opening: f32, moved: f32, last: f32) {
    use photo_cruiser_core::EditStack;
    let value = |s: &State| s.stack().adjust(tool);
    let mut s = opened(dir);
    s.apply(&Action::ShowPhoto { index: Some(index) });
    settle(&mut s);
    s.apply(&Action::OpenTool { tool });
    settle(&mut s);
    assert_eq!(s.tool.as_ref().unwrap().opening, Some(opening), "{tool:?}");
    assert_eq!((value(&s), s.dirty(), s.preview.is_some()), (Some(opening), true, true), "{tool:?}");
    s.apply(&Action::Undo);
    assert_eq!(s.stack(), EditStack::default(), "{tool:?}: opening is one step");
    s.apply(&Action::Redo);
    s.apply(&Action::SetAdjust { value: moved });
    s.apply(&Action::AutoAdjust);
    assert_eq!(value(&s), Some(opening), "{tool:?}: double-click goes back to the opening");
    s.apply(&Action::NeutralAdjust);
    assert_eq!(s.stack(), EditStack::default(), "{tool:?}: neutral is no step");
    s.apply(&Action::SetAdjust { value: last });
    s.apply(&Action::CancelTool);
    assert!(
        s.tool.is_none() && s.stack() == EditStack::default(),
        "{tool:?}: Esc: as before the tool opened"
    );
    assert!(s.errors.is_empty(), "{tool:?}: {:?}", s.errors);
}

#[test]
fn update_colour_opens_at_one() {
    check_fixed_opening(&fixtures(), 0, Tool::Colour, 1.0, 1.7, 1.5);
}

#[test]
fn update_warmth_opens_at_grey_world() {
    use photo_cruiser_core::{EditStack, Tool};
    let warmth = |s: &State| s.stack().adjust(Tool::Warmth);
    let mut s = opened(&fixtures().join("adjust"));
    s.apply(&Action::ShowPhoto { index: Some(1) }); // warm-cast.jpg
    settle(&mut s);
    s.apply(&Action::OpenTool { tool: Tool::Warmth });
    settle(&mut s);
    let opening = s.tool.as_ref().unwrap().opening.unwrap();
    assert!(opening < -0.5, "a warm cast opens cooler: {opening}");
    assert_eq!((warmth(&s), s.dirty(), s.preview.is_some()), (Some(opening), true, true));
    s.apply(&Action::Undo);
    assert_eq!(s.stack(), EditStack::default(), "opening is one step");
    s.apply(&Action::Redo);
    s.apply(&Action::SetAdjust { value: 1.2 });
    s.apply(&Action::AutoAdjust);
    assert_eq!(warmth(&s), Some(opening), "double-click: auto");
    s.apply(&Action::NeutralAdjust);
    assert_eq!(s.stack(), EditStack::default(), "0 is no step");
    s.apply(&Action::SetAdjust { value: 0.5 });
    s.apply(&Action::CancelTool);
    assert!(s.tool.is_none() && s.stack() == EditStack::default(), "Esc: as before the tool opened");
    assert!(s.errors.is_empty(), "{:?}", s.errors);
}

#[test]
fn update_shadows_highlights_opens_at_half_medium() {
    check_fixed_opening(&fixtures().join("adjust"), 2, Tool::ShadowsHighlights, 0.22, 0.9, 0.65); // window.jpg
}

#[test]
fn update_local_contrast_opens_at_125() {
    check_fixed_opening(&fixtures().join("adjust"), 2, Tool::LocalContrast, 1.25, 1.8, 2.0); // window.jpg
}

#[test]
fn update_contrast_opens_at_1_2() {
    check_fixed_opening(&fixtures().join("adjust"), 2, Tool::Contrast, 1.2, 1.8, 2.0); // window.jpg
}

#[test]
fn update_sharpen_opens_at_half() {
    check_fixed_opening(&fixtures().join("adjust"), 2, Tool::Sharpen, 0.5, 0.9, 1.0); // window.jpg
}

#[test]
fn update_dehaze_opens_at_0_2() {
    check_fixed_opening(&fixtures().join("adjust"), 3, Tool::Dehaze, 0.2, 0.7, 1.0); // woods-haze.jpg
}

#[test]
fn update_vignette_opens_at_minus_half() {
    let s = opened(&fixtures().join("adjust"));
    let row =
        crate::palette::filtered(&s).into_iter().find(|c| c.label == "Vignette").expect("in the palette");
    assert_eq!(row.keys, "V");
    assert!(matches!(row.message, Message::Action(Action::OpenTool { tool: Tool::Vignette })));
    check_fixed_opening(&fixtures().join("adjust"), 2, Tool::Vignette, -0.5, 0.7, -1.0); // window.jpg
}

#[test]
fn update_straighten_opens_level_and_keeps_the_crop() {
    use photo_cruiser_core::straighten::fit_scale;
    use photo_cruiser_core::{EditStack, Op, Rect, Tool};
    let size = |h: &iced::widget::image::Handle| match h {
        iced::widget::image::Handle::Rgba { width, height, .. } => (*width, *height),
        _ => panic!("not rgba"),
    };
    let mut s = opened(&fixtures().join("straighten")); // horizon.jpg, turned 3.4° clockwise
    s.apply(&Action::ShowPhoto { index: Some(0) });
    settle(&mut s);
    // A crop made before straightening.
    let house = Rect::new(170.0, 10.0, 130.0, 150.0);
    s.apply(&Action::SetCrop(house));
    s.apply(&Action::ApplyCrop);
    settle(&mut s);
    let cropped = EditStack::default().with(Op::Crop(house));
    assert_eq!(s.stack(), cropped);

    s.apply(&Action::OpenTool { tool: Tool::Straighten });
    settle(&mut s);
    let opening = s.tool.as_ref().unwrap().opening.unwrap();
    assert!((opening + 3.4).abs() <= 0.5, "opens at {opening}");
    assert_eq!((s.stack().adjust(Tool::Straighten), s.dirty()), (Some(opening), true));
    // While it's open, the whole photo shows, turned and cut in the preview.
    assert_eq!(s.picture().unwrap().source, (320, 240), "the whole photo");
    let preview = size(&s.preview.as_ref().unwrap().handle);
    let k = fit_scale(320.0, 240.0, opening);
    assert_eq!(preview, ((320.0 * k).round() as u32, (240.0 * k).round() as u32));
    s.apply(&Action::Undo);
    assert_eq!(s.stack(), cropped, "opening is one step");
    s.apply(&Action::Redo);
    s.apply(&Action::SetAdjust { value: 12.0 });
    s.apply(&Action::AutoAdjust);
    assert_eq!(s.stack().adjust(Tool::Straighten), Some(opening), "double-click: auto");
    s.apply(&Action::NeutralAdjust);
    assert_eq!(s.stack(), cropped, "0° is no step");
    s.apply(&Action::SetAdjust { value: 30.0 });
    s.apply(&Action::CancelTool);
    assert!(s.tool.is_none() && s.stack() == cropped, "Esc: as before the tool opened");
    settle(&mut s);
    assert_eq!(s.picture().unwrap().source, (130, 150), "the crop is back");

    // Done: the crop shows straightened, at the photo's resolution.
    s.apply(&Action::OpenTool { tool: Tool::Straighten });
    settle(&mut s);
    s.apply(&Action::CloseTool);
    settle(&mut s);
    let p = s.picture().unwrap();
    assert_eq!(p.source, (130, 150));
    assert_eq!(size(&p.handle), ((130.0 * k).round() as u32, (150.0 * k).round() as u32));

    // A crop made after: on the straightened photo, which crop mode shows whole.
    s.apply(&Action::ToggleCrop);
    settle(&mut s);
    assert_eq!(s.picture().unwrap().source, (320, 240));
    let (w, h) = size(&s.picture().unwrap().handle);
    assert_eq!((w, h), ((320.0 * k).round() as u32, (240.0 * k).round() as u32), "straightened");
    s.apply(&Action::SetCrop(Rect::new(0.0, 100.0, 320.0, 140.0)));
    s.apply(&Action::ApplyCrop);
    settle(&mut s);
    assert_eq!(s.stack().crop(), Some(Rect::new(0.0, 100.0, 320.0, 140.0)));
    assert_eq!(s.stack().adjust(Tool::Straighten), Some(opening));
    assert_eq!(size(&s.picture().unwrap().handle), ((320.0 * k).round() as u32, (140.0 * k).round() as u32));
    assert!(s.errors.is_empty(), "{:?}", s.errors);
}

#[test]
fn tool_keys() {
    use crate::crop_overlay::key_message;
    use iced::keyboard::Modifiers;
    use photo_cruiser_core::Tool;
    let tool = Modes { tool: true, ..Modes::default() };
    let action = |k: Key, m| match key_message(&k, &k, Modifiers::empty(), m) {
        Some(Message::Action(a)) => a,
        other => panic!("{other:?}"),
    };
    for t in Tool::ALL {
        let k = crate::adjust_panel::key(t).to_lowercase();
        assert_eq!(action(Key::Character(k.into()), Modes::default()), Action::OpenTool { tool: t }, "{t:?}");
    }
    assert_eq!(
        key_message(
            &Key::Character("y".into()),
            &Key::Character("y".into()),
            Modifiers::empty(),
            Modes::default()
        )
        .map(|_| ()),
        None,
        "Y is free"
    );
    assert_eq!(action(Key::Named(Named::Escape), tool), Action::CancelTool);
    let shift_a =
        |m| key_message(&Key::Character("a".into()), &Key::Character("A".into()), Modifiers::SHIFT, m);
    assert!(matches!(shift_a(tool), Some(Message::Action(Action::AutoAdjust))));
    assert!(matches!(
        shift_a(Modes::default()),
        Some(Message::Action(Action::OpenTool { tool: Tool::Levels }))
    ));
    assert_eq!(action(Key::Character("0".into()), tool), Action::NeutralAdjust);
    // Czech layout: the key under 0 is `é`, with Shift `0`.
    let shifted =
        key_message(&Key::Character("é".into()), &Key::Character("0".into()), Modifiers::SHIFT, tool);
    assert!(matches!(shifted, Some(Message::Action(Action::NeutralAdjust))), "{shifted:?}");
    assert_eq!(
        key_message(
            &Key::Character("0".into()),
            &Key::Character("0".into()),
            Modifiers::empty(),
            Modes::default()
        )
        .map(|_| ()),
        None,
        "no tool: nothing"
    );
    let crop = Modes { crop: true, ..Modes::default() };
    assert_eq!(action(Key::Character("r".into()), crop), Action::NextAspect, "crop: R is the aspect");
    assert_eq!(
        action(Key::Character("a".into()), crop),
        Action::OpenTool { tool: Tool::Levels },
        "A: only levels"
    );
    let shift_r =
        key_message(&Key::Character("r".into()), &Key::Character("R".into()), Modifiers::SHIFT, crop);
    assert!(matches!(shift_r, Some(Message::Action(Action::RotateRight))), "crop: Shift+R still turns");
    assert_eq!(action(Key::Named(Named::Enter), tool), Action::CloseTool);
    let help = Modes { help: true, ..tool };
    assert_eq!(action(Key::Named(Named::Escape), help), Action::ToggleHelp, "panels close first");
}

#[test]
fn tool_step_keys() {
    use crate::crop_overlay::{key_message, key_release_message};
    use iced::keyboard::Modifiers;
    let tool = Modes { tool: true, ..Modes::default() };
    let on = |k: Key, mods, m| match key_message(&k, &k, mods, m) {
        Some(Message::Action(a)) => a,
        other => panic!("{other:?}"),
    };
    let step = |steps, fine| Action::StepAdjust { steps, fine };
    let none = Modifiers::empty();
    assert_eq!(on(Key::Character("k".into()), none, tool), step(1, false));
    assert_eq!(on(Key::Character("j".into()), none, tool), step(-1, false));
    assert_eq!(on(Key::Named(Named::ArrowUp), none, tool), step(1, false));
    assert_eq!(on(Key::Named(Named::ArrowDown), Modifiers::ALT, tool), step(-1, true));
    assert_eq!(on(Key::Character("k".into()), Modifiers::ALT, tool), step(1, true));
    assert_eq!(on(Key::Character("k".into()), Modifiers::CTRL, tool), Action::TogglePalette, "Ctrl+K stays");
    assert_eq!(on(Key::Character("l".into()), none, tool), Action::Next, "left / right still move");
    assert_eq!(on(Key::Character("j".into()), none, Modes::default()), Action::Next, "no tool: the photo");
    assert_eq!(on(Key::Character("j".into()), none, Modes { menu: true, ..tool }), Action::MenuNext);
    // The release sets the value, but only while there is one to set (it would close the menu).
    let off = |k: &str, m| key_release_message(&Key::Character(k.into()), &Key::Character(k.into()), m);
    assert!(off("k", tool).is_none());
    let adjusting = Modes { adjusting: true, ..tool };
    assert!(matches!(off("k", adjusting), Some(Message::Action(Action::EndAdjust))));
    assert!(off("x", adjusting).is_none());

    // Through the widget tree: k held (repeats) moves the slider live, its release is one step.
    let mut h = harness(); // img1.png
    h.until("img1 shown", |h| h.bounds("photo").is_some());
    h.keys(Key::Character("e".into()), 1);
    h.until("slider", |h| h.bounds("tool-slider").is_some());
    h.emu.update(&h.prog, Action::SetAdjust { value: 0.5 }.into());
    let press = |h: &mut Harness<_>, event| {
        let messages: Vec<Message> = {
            let mut sim = h.sim();
            sim.simulate([event]);
            sim.into_messages().collect()
        };
        assert_eq!(messages.len(), 1, "{messages:?}");
        h.emu.update(&h.prog, messages[0].clone());
    };
    let k = || Key::Character("k".into());
    for _ in 0..3 {
        press(&mut h, iced_test::simulator::press_key(k(), None));
    }
    assert_eq!(h.ev(), "+0.80 EV");
    press(&mut h, iced_test::simulator::release_key(k()));
    assert_eq!(h.ev(), "+0.80 EV");
    h.emu.update(&h.prog, Action::Undo.into());
    assert_eq!(h.ev(), "+0.50 EV", "three steps, one undo");
    h.emu.update(&h.prog, Action::StepAdjust { steps: -1, fine: true }.into());
    h.emu.update(&h.prog, Action::EndAdjust.into());
    assert_eq!(h.ev(), "+0.49 EV");
    assert!(h.bounds("tool").is_some(), "the tool stays open");
}

#[test]
fn exposure_slider_drag_and_double_click() {
    let mut h = harness(); // img1.png
    h.until("img1 shown", |h| h.bounds("photo").is_some());
    h.keys(Key::Character("e".into()), 1);
    h.until("slider", |h| h.bounds("tool-slider").is_some());
    let opening = h.ev();
    // Dragged to the right end: +2 EV, live, then set on release.
    let b = h.bounds("tool-slider").unwrap();
    h.drag(Point::new(b.center_x(), b.center_y()), Point::new(b.x + b.width + 40.0, b.center_y()));
    assert_eq!(h.ev(), "+2.00 EV");
    // Double-click: back to the opening value.
    let target = Some(Target::Point(Point::new(b.x + 20.0, b.center_y())));
    h.run(Interaction::Mouse(Mouse::Click { button: Button::Left, target: target.clone() }));
    h.run(Interaction::Mouse(Mouse::Click { button: Button::Left, target }));
    assert_eq!(h.ev(), opening);
    // The panel's two resets: No change (0 EV), then Auto (the opening value).
    let click = |h: &mut Harness<_>, id| {
        let target = Some(Target::Point(h.bounds(id).unwrap().center()));
        h.run(Interaction::Mouse(Mouse::Click { button: Button::Left, target }));
    };
    click(&mut h, "tool-neutral");
    assert_eq!(h.ev(), "+0.00 EV");
    click(&mut h, "tool-auto");
    assert_eq!(h.ev(), opening);
    h.keys(Key::Character("0".into()), 1);
    assert_eq!(h.ev(), "+0.00 EV");
    h.keys(Key::Character("A".into()), 1); // Shift+A: what the simulator sends for it
    assert_eq!(h.ev(), opening);
    h.keys(Key::Named(Named::Enter), 1);
    assert!(h.bounds("tool").is_none(), "Enter: done");
}

#[test]
fn update_drag_preview_paced_last_value_always_rendered() {
    use crate::state::PREVIEW_EVERY;
    use photo_cruiser_core::Tool;
    let mut s = opened(&fixtures());
    s.apply(&Action::ShowPhoto { index: Some(1) });
    settle(&mut s);
    s.apply(&Action::OpenTool { tool: Tool::Exposure });
    let t0 = Instant::now();
    let shows = |s: &State| s.preview.as_ref().unwrap().stack.adjust(Tool::Exposure);
    let at = |s: &mut State, ms: u64| s.clock = Some(t0 + Duration::from_millis(ms));
    at(&mut s, 0);
    s.apply(&Action::DragAdjust { value: 0.3 });
    assert_eq!((shows(&s), s.preview_pending()), (Some(0.3), false), "the first move renders at once");
    at(&mut s, 10);
    s.apply(&Action::DragAdjust { value: 0.4 });
    at(&mut s, 50);
    s.apply(&Action::DragAdjust { value: 0.5 });
    assert_eq!((shows(&s), s.preview_pending()), (Some(0.3), true), "too soon: waits");
    assert_eq!(s.tool.as_ref().unwrap().value(&s.stack()), 0.5, "the slider follows at once");
    at(&mut s, 99);
    s.tick();
    assert_eq!(shows(&s), Some(0.3));
    // The drag rests: the next frame after PREVIEW_EVERY renders the last value.
    s.clock = Some(t0 + PREVIEW_EVERY);
    s.tick();
    assert_eq!((shows(&s), s.preview_pending()), (Some(0.5), false));
    at(&mut s, 120);
    s.apply(&Action::DragAdjust { value: 0.7 });
    assert_eq!(shows(&s), Some(0.5));
    // The release renders at once, whatever the time.
    s.apply(&Action::SetAdjust { value: 0.8 });
    assert_eq!((shows(&s), s.preview_pending()), (Some(0.8), false));
}

#[test]
fn update_tool_images_never_blank_or_stale() {
    use photo_cruiser_core::Tool;
    let mut s = State::new(TEST_MAX_SIDE, Duration::from_millis(120));
    s.apply(&Action::Open { path: fixtures() });
    s.apply(&Action::ShowPhoto { index: Some(1) });
    settle(&mut s);
    let id = |h: Option<&iced::widget::image::Handle>| h.map(|h| h.id());
    let photo = id(s.main_handle());
    assert!(s.underlay().is_none());
    // Opening: the preview replaces the photo; the photo stays under it until uploaded.
    s.apply(&Action::OpenTool { tool: Tool::Exposure });
    let first = id(s.main_handle());
    assert_ne!(first, photo);
    assert_eq!(id(s.underlay()), photo);
    // A new preview while the first isn't uploaded yet: still the photo underneath.
    s.apply(&Action::SetAdjust { value: 0.5 });
    let second = id(s.main_handle());
    assert_eq!(id(s.underlay()), photo);
    // Uploaded: nothing underneath; the next one goes over the uploaded one.
    assert!(!s.uploaded(first.unwrap()), "not the main image any more");
    assert!(s.uploaded(second.unwrap()));
    assert!(s.underlay().is_none());
    s.apply(&Action::SetAdjust { value: 0.8 });
    assert_eq!(id(s.underlay()), second);
    assert!(s.uploaded(id(s.main_handle()).unwrap()));
    let last = id(s.main_handle());
    // Done: the preview stays until the photo is reloaded with the edits, then the reload
    // shows without a fade from the photo as it was before, over the preview.
    s.apply(&Action::CloseTool);
    assert_eq!(id(s.main_handle()), last, "preview kept while reloading");
    settle(&mut s);
    assert!(s.preview.is_none());
    assert!(s.fade.is_none(), "no fade from the unedited photo");
    assert_eq!(id(s.main_handle()), id(s.picture().map(|p| &p.handle)));
    assert_eq!(id(s.underlay()), last, "the preview stays under it until it is uploaded");
    // Another photo: never under this one.
    s.apply(&Action::Next);
    settle(&mut s);
    assert!(s.underlay().is_none());
}

#[test]
fn update_hold_to_see_the_original() {
    use photo_cruiser_core::Tool;
    let mut s = opened(&fixtures());
    s.apply(&Action::ShowPhoto { index: Some(1) }); // img2.jpg, 320×240
    settle(&mut s);
    // Unedited: it already is the original; nothing to fetch.
    s.apply(&Action::ShowOriginal { on: true });
    assert!(s.original && s.original_handle().is_none() && s.original_ready().is_none());
    // Only cropped: the colours are the original's; nothing to fetch.
    s.apply(&Action::SetCrop(Rect::new(0.0, 0.0, 100.0, 80.0)));
    s.apply(&Action::ApplyCrop);
    settle(&mut s);
    s.apply(&Action::ShowOriginal { on: true });
    settle(&mut s);
    assert!(s.original_handle().is_none() && s.original_ready().is_none(), "crop only");
    // Cropped and brightened: the original is fetched ahead, cropped, without the colours.
    s.apply(&Action::OpenTool { tool: Tool::Exposure });
    s.apply(&Action::SetAdjust { value: 1.5 });
    settle(&mut s);
    assert!(!s.original, "any other action ends it");
    let ready = s.original_ready().expect("fetched ahead").id();
    s.apply(&Action::ShowOriginal { on: true });
    assert_eq!(s.original_handle().map(|h| h.id()), Some(ready), "shows at once");
    assert_eq!(s.image_handle().map(|h| h.id()), Some(ready), "on top");
    assert!(s.tool.is_some(), "with the tool open");
    assert!(s.status().contains("original"), "{}", s.status());
    let v = serde_json::to_value(s.dump(None, None)).unwrap();
    assert_eq!(v["original"], true);
    let iced::widget::image::Handle::Rgba { width, height, .. } = s.original_handle().unwrap() else {
        panic!()
    };
    assert_eq!((*width, *height), (100, 80), "cropped like the photo");
    s.apply(&Action::ShowOriginal { on: false });
    assert!(s.original_handle().is_none());
    assert_eq!(s.stack().adjust(Tool::Exposure), Some(1.5), "the edits are untouched");
    s.apply(&Action::ShowOriginal { on: true });
    s.apply(&Action::DragAdjust { value: 0.2 });
    assert!(s.original_handle().is_none(), "anything else ends it");
    // Not in crop mode, not in the grid.
    s.apply(&Action::ToggleCrop);
    s.apply(&Action::ShowOriginal { on: true });
    assert!(!s.original);
    s.apply(&Action::ShowGrid);
    s.apply(&Action::ShowOriginal { on: true });
    assert!(!s.original);
    // Saved: the original comes from the backup.
    settle(&mut s);
    s.apply(&Action::ShowPhoto { index: Some(1) });
    settle(&mut s);
    assert!(s.backup().is_some());
    s.apply(&Action::ShowOriginal { on: true });
    settle(&mut s);
    let iced::widget::image::Handle::Rgba { width, .. } = s.original_handle().unwrap() else { panic!() };
    assert_eq!(*width, 100, "from the backup, cropped once (not the saved crop cropped again)");
    assert!(s.errors.is_empty(), "{:?}", s.errors);
}

#[test]
fn original_key_and_button_held() {
    use crate::crop_overlay::{key_message, key_release_message};
    use iced::keyboard::Modifiers;
    let photo = Modes::default();
    let on =
        |k: &str, m| key_message(&Key::Character(k.into()), &Key::Character(k.into()), Modifiers::empty(), m);
    for k in ["o", "O"] {
        assert!(matches!(on(k, photo), Some(Message::Action(Action::ShowOriginal { on: true }))), "{k}");
    }
    assert!(
        on("o", Modes { grid: true, ..photo }).is_none() && on("o", Modes { crop: true, ..photo }).is_none()
    );
    let off = |k: &str, m| key_release_message(&Key::Character(k.into()), &Key::Character(k.into()), m);
    assert!(off("o", photo).is_none(), "a release while not held: nothing (it would close the menu)");
    let held = Modes { original: true, ..photo };
    assert!(matches!(off("o", held), Some(Message::Action(Action::ShowOriginal { on: false }))));
    assert!(off("x", held).is_none());

    // Through the widget tree: an exposed photo, then O down / up and the footer button.
    let mut h = harness(); // img1.png
    h.until("img1 shown", |h| h.bounds("photo").is_some());
    h.keys(Key::Character("e".into()), 1);
    h.until("slider", |h| h.bounds("tool-slider").is_some());
    h.emu.update(&h.prog, Action::SetAdjust { value: 2.0 }.into());
    h.until("Original button", |h| h.bounds("original-button").is_some());
    let centre = h.bounds("body").unwrap().center();
    let edited = mean(&h.snapshot("edited"), centre);
    let press = |h: &mut Harness<_>, event| {
        let messages: Vec<Message> = {
            let mut sim = h.sim();
            sim.simulate([event]);
            sim.into_messages().collect()
        };
        assert_eq!(messages.len(), 1, "{messages:?}");
        h.emu.update(&h.prog, messages[0].clone());
    };
    press(&mut h, iced_test::simulator::press_key(Key::Character("o".into()), None));
    h.until("the original", |h| h.has_text("original colours"));
    let original = mean(&h.snapshot("original"), centre);
    assert!(original < edited - 20.0, "the original is darker than +2 EV: {original} vs {edited}");
    press(&mut h, iced_test::simulator::release_key(Key::Character("o".into())));
    assert!(!h.has_text("original colours"), "{}", h.status());
    assert!((mean(&h.snapshot("again"), centre) - edited).abs() < 2.0, "edits back on release");
    // The footer button: down shows it, up anywhere (here: over the photo) ends it.
    let b = h.bounds("original-button").unwrap().center();
    h.run(Interaction::Mouse(Mouse::Press { button: Button::Left, target: Some(Target::Point(b)) }));
    assert!(h.has_text("original colours"));
    h.run(Interaction::Mouse(Mouse::Move(Target::Point(centre))));
    h.run(Interaction::Mouse(Mouse::Release { button: Button::Left, target: Some(Target::Point(centre)) }));
    assert!(!h.has_text("original colours"));
    assert!(h.bounds("tool").is_some(), "the tool stays open");
}

#[test]
fn update_remove_edit() {
    use photo_cruiser_core::{Op, Tool};
    let mut s = opened(&fixtures());
    s.apply(&Action::ShowPhoto { index: Some(1) }); // img2.jpg
    settle(&mut s);
    s.apply(&Action::SetCrop(Rect::new(0.0, 0.0, 200.0, 100.0)));
    s.apply(&Action::ApplyCrop);
    s.apply(&Action::RotateRight);
    s.apply(&Action::OpenTool { tool: Tool::Exposure });
    settle(&mut s);
    s.apply(&Action::DragAdjust { value: 1.0 });
    let crop = Op::Crop(Rect::new(0.0, 0.0, 200.0, 100.0));
    let exposure = Op::Adjust { tool: Tool::Exposure, value: 1.0 };

    // A dragged value is kept, the tool closed, the crop gone.
    s.apply(&Action::RemoveEdit { index: 0 });
    assert_eq!(s.stack().ops, [Op::Rotate { quarters: 1 }, exposure.clone()]);
    assert!(s.tool.is_none());
    s.apply(&Action::Undo);
    assert_eq!(s.stack().ops, [crop, Op::Rotate { quarters: 1 }, exposure]);

    // In crop mode: leaves it.
    s.apply(&Action::ToggleCrop);
    s.apply(&Action::RemoveEdit { index: 2 });
    assert_eq!((s.mode, s.stack().ops.len()), (Mode::Browse, 2));
    settle(&mut s);
    assert_eq!(s.picture().unwrap().source, (100, 200), "re-rendered without exposure");

    s.apply(&Action::RemoveEdit { index: 5 });
    assert_eq!(s.stack().ops.len(), 2);
    assert_eq!(s.errors, ["remove_edit 5: out of range (2 edits)"]);
}

#[test]
fn edits_panel_lists_opens_and_removes() {
    use photo_cruiser_core::Tool;
    let mut h = harness(); // img1.png
    h.until("img1 shown", |h| h.bounds("photo").is_some());
    let wide = h.bounds("body").unwrap().width;
    h.keys(Key::Character("E".into()), 1);
    assert!(h.bounds("body").unwrap().width < wide, "the panel takes room from the image");
    assert!(h.has_text("No edits"));

    h.emu.update(&h.prog, Action::RotateRight.into());
    h.emu.update(&h.prog, Action::OpenTool { tool: Tool::Exposure }.into());
    h.until("slider", |h| h.bounds("tool-slider").is_some());
    h.emu.update(&h.prog, Action::SetAdjust { value: 0.5 }.into());
    h.emu.update(&h.prog, Action::CloseTool.into());
    h.until("both listed", |h| h.bounds("edit-1").is_some());
    assert!(h.has_text("90° right") && h.has_text("+0.50 EV") && !h.has_text("No edits"));
    assert!(h.has_text("Not saved to the file yet"));

    // A click on the Exposure row opens the tool.
    let row = h.text_center("Exposure");
    h.run(Interaction::Mouse(Mouse::Click { button: Button::Left, target: Some(Target::Point(row)) }));
    h.until("tool open", |h| h.bounds("tool").is_some());

    // × removes the turn.
    let x = h.bounds("remove-edit-0").unwrap().center();
    h.run(Interaction::Mouse(Mouse::Click { button: Button::Left, target: Some(Target::Point(x)) }));
    assert!(!h.has_text("90° right") && h.has_text("+0.50 EV"));
    assert!(h.bounds("edit-1").is_none());

    // Shown in the grid too (the selected photo's edits); hidden again with `Shift+E`.
    h.keys(Key::Named(Named::Escape), 1);
    h.until("grid", |h| h.bounds("grid").is_some());
    assert!(h.has_text("+0.50 EV"));
    h.keys(Key::Character("E".into()), 1);
    assert!(h.bounds("edits-panel").is_none());
}

#[test]
fn update_info_fields_and_histogram() {
    use photo_cruiser_core::Tool;
    let mut s = opened(&fixtures());
    assert!(s.histogram().is_none() && s.current_info().is_none(), "nothing read while the panel is off");
    s.apply(&Action::ToggleInfoPanel);
    let img1 = s.current_path().unwrap().to_path_buf();
    assert_eq!(s.next_info_job(), Some(img1.clone()));
    assert_eq!(s.next_info_job(), None, "one at a time");
    assert!(!s.is_idle(), "waits for the fields");
    s.finish_info(
        img1,
        photo_cruiser_core::info::fields(&fixtures().join("img1.png")).map_err(|e| e.to_string()),
    );
    settle(&mut s);
    assert!(s.dump(None, None).info.contains(&"Size: 320 × 240".to_string()));
    assert!(s.histogram().is_some(), "of the grid's thumbnail");

    // The photo view: of what shows, the tool's preview while one is open.
    s.apply(&Action::ShowPhoto { index: Some(1) });
    settle(&mut s);
    let before = s.histogram().unwrap().clone();
    s.apply(&Action::OpenTool { tool: Tool::Exposure });
    settle(&mut s);
    s.apply(&Action::SetAdjust { value: 2.0 });
    settle(&mut s);
    let after = s.histogram().unwrap();
    let mean = |h: &photo_cruiser_core::info::Histogram| {
        let n: u64 = h.0.iter().map(|v| *v as u64).sum();
        h.0.iter().enumerate().map(|(i, v)| i as u64 * *v as u64).sum::<u64>() as f64 / n as f64
    };
    assert!(mean(after) > mean(&before) + 20.0, "{} → {}", mean(&before), mean(after));
    assert!(s.dump(None, None).info.iter().any(|f| f.starts_with("File: JPEG")));

    s.apply(&Action::ToggleInfoPanel);
    settle(&mut s);
    assert!(s.histogram().is_none() && s.dump(None, None).info.is_empty());
}

#[test]
fn update_open_info_link() {
    use crate::state::Effect;
    use photo_cruiser_core::info::Field;
    let mut s = opened(&fixtures());
    s.apply(&Action::ToggleInfoPanel);
    let img1 = s.current_path().unwrap().to_path_buf();
    assert_eq!(s.next_info_job(), Some(img1.clone()));
    let url = "https://mapy.com/fnc/v1/showmap?mapset=basic&center=14.4,50.1&zoom=16&marker=true";
    let fields = vec![
        Field { label: "Location", value: "50.1° N, 14.4° E".into(), link: Some(url.into()) },
        Field { label: "Size", value: "320 × 240".into(), link: None },
    ];
    s.finish_info(img1, Ok(fields));
    let open: Action = serde_json::from_str(r#"{"action":"open_info_link","index":0}"#).unwrap();
    assert_eq!(s.apply(&open), Effect::Open(url.into()));
    assert_eq!(s.notice.as_deref(), Some("opened the map in the browser"));
    assert_eq!(s.apply(&Action::OpenInfoLink { index: 1 }), Effect::None, "Size has no link");
    s.apply(&Action::ToggleInfoPanel);
    assert_eq!(s.apply(&Action::OpenInfoLink { index: 0 }), Effect::None, "only with the panel open");
}

#[test]
fn info_panel_shows_histogram_and_fields() {
    let mut h = harness(); // img1.png
    h.until("img1 shown", |h| h.bounds("photo").is_some());
    assert!(h.bounds("info-panel").is_none());
    let wide = h.bounds("body").unwrap().width;
    h.keys(Key::Character("i".into()), 1);
    h.until("fields read", |h| h.has_text("320 × 240"));
    assert!(h.bounds("body").unwrap().width < wide, "the panel takes room from the image");
    assert!(h.bounds("histogram").unwrap().height >= 90.0);
    assert!(h.has_text("PNG · "));
    // A click on a field copies its value.
    let at = h.bounds("info-0").unwrap().center();
    h.run(Interaction::Mouse(Mouse::Click { button: Button::Left, target: Some(Target::Point(at)) }));
    assert!(h.status().ends_with("— copied name"), "{}", h.status());
    // Both panels at once: info on the far right.
    h.keys(Key::Character("E".into()), 1);
    assert!(h.bounds("edits-panel").unwrap().x < h.bounds("info-panel").unwrap().x);
    h.keys(Key::Character("i".into()), 1);
    assert!(h.bounds("info-panel").is_none() && h.bounds("edits-panel").is_some());
}

// ---------------------------------------------------------------------------------------
// Zoom

#[test]
fn update_zoom_steps_clamps_and_resets() {
    use photo_cruiser_core::zoom::STEP;
    let mut s = opened(&fixtures()); // img1.png, 320×240
    s.body = Some(Size::new(1000.0, 700.0));
    let set = |s: &mut State, scale: f32| s.apply(&Action::SetZoom { scale, x: 0.5, y: 0.5 });
    s.apply(&Action::ZoomIn);
    assert!(s.zoom.is_fit(), "not in the grid");
    s.apply(&Action::ShowPhoto { index: None });
    settle(&mut s);
    s.apply(&Action::ZoomIn);
    assert!((s.zoom.scale - STEP).abs() < 1e-4, "{:?}", s.zoom);
    // Fit is 700 / 240 = 2.92 view px per photo px.
    assert_eq!(s.status(), "img1.png · 1 / 9 · zoom 412%");
    s.apply(&Action::ZoomOut);
    assert!(s.zoom.is_fit());
    assert_eq!(s.status(), "img1.png · 1 / 9");
    // At most 8 view px per photo px, or 4× fit; the centre kept off the edges.
    s.apply(&Action::SetZoom { scale: 100.0, x: 0.0, y: 0.0 });
    let z = s.zoom;
    assert_eq!(z.scale, 4.0, "{z:?}");
    assert!(z.x > 0.0 && z.y > 0.0 && (z.y - 1.0 / (2.0 * z.scale)).abs() < 1e-3, "{z:?}");
    s.apply(&Action::ZoomActual);
    assert!(s.zoom.is_fit(), "zoomed: back to fit");
    s.apply(&Action::ZoomActual);
    assert!(s.zoom.is_fit(), "smaller than the view: fit already shows it bigger than 1:1");

    // A tool and its edits keep the zoom; turning, another photo, crop and the grid don't.
    set(&mut s, 2.0);
    s.apply(&Action::OpenTool { tool: photo_cruiser_core::Tool::Exposure });
    settle(&mut s);
    s.apply(&Action::SetAdjust { value: 1.0 });
    s.apply(&Action::CloseTool);
    assert_eq!(s.zoom.scale, 2.0);
    s.apply(&Action::RotateRight);
    assert!(s.zoom.is_fit(), "turned");
    set(&mut s, 2.0);
    s.apply(&Action::Next);
    assert!(s.zoom.is_fit(), "next photo");
    settle(&mut s);
    set(&mut s, 2.0);
    s.apply(&Action::ToggleCrop);
    assert!(s.zoom.is_fit(), "crop");
    s.apply(&Action::ZoomIn);
    assert!(s.zoom.is_fit(), "no zoom while cropping");
    s.apply(&Action::ExitCrop);
    set(&mut s, 2.0);
    s.apply(&Action::ZoomFit);
    assert!(s.zoom.is_fit());
    set(&mut s, 2.0);
    s.apply(&Action::ShowGrid);
    assert!(s.zoom.is_fit(), "grid");
    assert!(s.errors.is_empty(), "{:?}", s.errors);
}

#[test]
fn zoom_keys() {
    use crate::crop_overlay::key_message;
    use iced::keyboard::Modifiers;
    let photo = Modes::default();
    let on = |k: Key, m| match key_message(&k, &k, Modifiers::empty(), m) {
        Some(Message::Action(a)) => Some(a),
        _ => None,
    };
    let c = |s: &str| Key::Character(s.into());
    assert_eq!(on(c("+"), photo), Some(Action::ZoomIn));
    assert_eq!(on(c("="), photo), Some(Action::ZoomIn));
    assert_eq!(on(c("-"), photo), Some(Action::ZoomOut));
    assert_eq!(on(c("!"), photo), Some(Action::ZoomActual), "typed `!`: Shift+1 on US");
    assert_eq!(on(c("1"), photo), Some(Action::ToggleStar));
    for m in [Modes { grid: true, ..photo }, Modes { crop: true, ..photo }] {
        assert!(on(c("+"), m).is_none() && on(c("-"), m).is_none() && on(c("!"), m).is_none());
    }
    let esc = Key::Named(Named::Escape);
    let zoomed = Modes { zoomed: true, ..photo };
    assert_eq!(on(esc.clone(), zoomed), Some(Action::ZoomFit));
    assert_eq!(on(esc.clone(), Modes { tool: true, ..zoomed }), Some(Action::CancelTool));
    // Full screen or not: from a photo to the grid; from the grid, out of full screen.
    assert_eq!(on(esc.clone(), Modes { grid: true, ..photo }), Some(Action::ExitFullscreen));
    assert_eq!(on(esc, photo), Some(Action::ShowGrid));
}

/// The wheel zooms at the pointer, a drag moves the photo, a double-click shows it whole.
#[test]
fn zoom_wheel_drag_and_double_click() {
    use iced::mouse::{Event as MouseEvent, ScrollDelta};
    let mut h = harness(); // img1.png, a gradient
    h.until("img1 shown", |h| h.bounds("photo").is_some());
    let fit = h.fit((320, 240));
    let at = |fx: f32, fy: f32| Point::new(fit.x + fx * fit.w, fit.y + fy * fit.h);
    let before = h.snapshot("fit");
    let wheel = |h: &mut Harness<_>, p: Point, y: f32| {
        let messages: Vec<Message> = {
            let mut sim = h.sim();
            sim.point_at(p);
            sim.simulate([iced::Event::Mouse(MouseEvent::WheelScrolled {
                delta: ScrollDelta::Lines { x: 0.0, y },
            })]);
            sim.into_messages().collect()
        };
        assert_eq!(messages.len(), 1, "{messages:?}");
        h.emu.update(&h.prog, messages[0].clone());
    };
    // Two notches at (0.3, 0.6): ×2, and that point stays where it was.
    let p = at(0.3, 0.6);
    wheel(&mut h, p, 2.0);
    assert!(h.status().contains("· zoom "), "{}", h.status());
    let zoomed = h.snapshot("zoomed");
    assert!((mean(&zoomed, p) - mean(&before, p)).abs() < 3.0, "the point under the pointer stays");
    let q = at(0.9, 0.6);
    assert!((mean(&zoomed, q) - mean(&before, q)).abs() > 10.0, "elsewhere it shows another part");

    // Drag 200 px to the left: what was there is now under the pointer's end.
    let b = h.bounds("body").unwrap();
    let (from, to) =
        (Point::new(b.center_x() + 100.0, b.center_y()), Point::new(b.center_x() - 100.0, b.center_y()));
    h.drag(from, to);
    let dragged = h.snapshot("dragged");
    assert!((mean(&dragged, to) - mean(&zoomed, from)).abs() < 3.0, "the photo moved with the pointer");

    // Double-click: the whole photo again.
    let target = Some(Target::Point(b.center()));
    h.run(Interaction::Mouse(Mouse::Click { button: Button::Left, target: target.clone() }));
    h.run(Interaction::Mouse(Mouse::Click { button: Button::Left, target }));
    assert_eq!(h.status(), "img1.png · 1 / 9");
    assert!((mean(&h.snapshot("whole"), q) - mean(&before, q)).abs() < 3.0);
}

#[test]
fn update_draws_the_copy_for_the_size_on_screen() {
    let dir = tempfile::tempdir().unwrap();
    image::RgbaImage::from_fn(2000, 1500, |x, y| image::Rgba([(x ^ y) as u8, 0, 0, 255]))
        .save(dir.path().join("big.png"))
        .unwrap();
    let mut s = opened(dir.path());
    s.apply(&Action::ShowPhoto { index: None });
    settle(&mut s);
    let width = |h: Option<&iced::widget::image::Handle>| match h {
        Some(iced::widget::image::Handle::Rgba { width, .. }) => *width,
        _ => 0,
    };
    // Fits at 1000×750: the first halving, no shrinking on the GPU at all.
    s.set_body(Size::new(1000.0, 750.0));
    assert_eq!(width(s.main_handle()), 1000);
    s.set_body(Size::new(400.0, 300.0));
    assert_eq!(width(s.main_handle()), 500);
    // HiDPI: twice the pixels.
    s.set_scale(2.0);
    assert_eq!(width(s.main_handle()), 1000);
    s.set_scale(1.0);
    s.set_body(Size::new(1000.0, 750.0));
    // The previous copy stays underneath until the next one is on the GPU.
    let fit = s.main_handle().map(|h| h.id());
    assert!(s.uploaded(fit.unwrap()));
    s.apply(&Action::ZoomActual);
    assert_eq!(width(s.main_handle()), 2000);
    assert_eq!(s.underlay().map(|h| h.id()), fit);
    assert!(s.uploaded(s.main_handle().unwrap().id()));
    assert!(s.underlay().is_none());
}

#[test]
fn update_photo_from_grid_starts_from_background() {
    let mut s = opened(&fixtures());
    s.transition = Duration::from_millis(100);
    s.apply(&Action::ShowGrid);
    // Not decoded yet: the background, not the photo shown before.
    s.apply(&Action::ShowPhoto { index: Some(6) });
    assert_eq!(s.display(), Display::None);
    assert!(s.fade.is_none());
    settle(&mut s);
    assert_eq!((s.display(), s.shown.as_ref().unwrap().index), (Display::Sharp, 6));
    // Already decoded: shown at once, faded in from the background.
    s.apply(&Action::ShowGrid);
    std::thread::sleep(Duration::from_millis(250));
    s.apply(&Action::ShowPhoto { index: None });
    assert_eq!(s.display(), Display::Sharp);
    assert!(s.fade_progress().is_some_and(|(from, _)| from.is_none()));
}

#[test]
fn update_folder_tree_moves_and_opens_folders() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    for sub in ["a", "b", "b/inner"] {
        std::fs::create_dir(root.join(sub)).unwrap();
    }
    std::fs::copy(fixtures().join("img1.png"), root.join("a/img1.png")).unwrap();
    std::fs::copy(fixtures().join("img2.jpg"), root.join("b/img2.jpg")).unwrap();
    let mut s = opened(&root.join("a"));
    assert_eq!(s.apply(&Action::TreeFirst), Effect::None);
    assert_eq!(s.errors.len(), 1, "hidden: rejected");
    s.apply(&Action::ToggleTree);
    settle(&mut s);
    assert!(s.tree_panel && !s.tree_focus, "Alt+` only shows it");
    assert_eq!(s.tree.cursor(), Some(root.join("a").as_path()), "on the open folder");
    s.apply(&Action::FocusTree);
    assert!(s.tree_panel && s.tree_focus);
    let rows = s.tree.rows();
    let at = s.tree.cursor_row(&rows).unwrap();
    assert_eq!(rows[at - 1].path, root, "its parent expanded above it");
    assert_eq!(rows[at + 1].path, root.join("b"));
    // Keys keep the cursor in the middle of the panel, as far as the list's ends allow.
    let centred = |s: &State| {
        use crate::state::{TREE_PAD, TREE_ROW};
        let rows = s.tree.rows();
        let i = s.tree.cursor_row(&rows).unwrap() as f32;
        let height = s.body_size().height;
        let end = (2.0 * TREE_PAD + rows.len() as f32 * TREE_ROW - height).max(0.0);
        let want = (TREE_PAD + i * TREE_ROW + TREE_ROW / 2.0 - height / 2.0).clamp(0.0, end);
        (s.tree_offset - want).abs() < 0.5
    };
    assert!(centred(&s), "opened on the open folder");
    // Down, Enter: that folder opens in the grid, which gets the keyboard.
    s.apply(&Action::TreeMove { rows: 1 });
    assert!(centred(&s), "after a step");
    s.apply(&Action::TreeOpen { index: None });
    settle(&mut s);
    assert_eq!(s.folder.as_ref().unwrap().path, root.join("b"));
    assert_eq!((s.len(), s.view, s.tree_focus), (1, View::Grid, false));
    s.apply(&Action::FocusTree);
    // Into it, then back out to its parent.
    s.apply(&Action::TreeExpand);
    settle(&mut s);
    s.apply(&Action::TreeExpand);
    assert_eq!(s.tree.cursor(), Some(root.join("b/inner").as_path()));
    s.apply(&Action::TreeCollapse);
    s.apply(&Action::TreeCollapse);
    assert_eq!(s.tree.cursor(), Some(root.join("b").as_path()));
    s.apply(&Action::TreeCollapse);
    assert_eq!(s.tree.cursor(), Some(root.as_path()));
    // A click on a row opens it.
    let a = s.tree.rows().iter().position(|r| r.path == root.join("a")).unwrap();
    s.apply(&Action::TreeOpen { index: Some(a) });
    settle(&mut s);
    assert_eq!(s.folder.as_ref().unwrap().path, root.join("a"));
    // Esc gives the keyboard back; Alt+` takes it again, then hides the tree.
    s.apply(&Action::LeaveTree);
    assert!(s.tree_panel && !s.tree_focus);
    s.apply(&Action::FocusTree);
    assert!(s.tree_focus);
    s.apply(&Action::ShowPhoto { index: None });
    assert!(!s.tree_focus, "a photo opened: the keyboard is the photos'");
    s.apply(&Action::ToggleTree);
    assert!(!s.tree_panel && !s.tree_focus);
    // Shown again: still on the open folder.
    s.apply(&Action::ToggleTree);
    settle(&mut s);
    assert_eq!(s.tree.cursor(), Some(root.join("a").as_path()));
    assert!(!s.tree_focus);
    // Ctrl+E: the cursor back on the open folder, with the keyboard.
    s.apply(&Action::FocusTree);
    s.apply(&Action::TreeMove { rows: 1 });
    s.apply(&Action::LeaveTree);
    s.apply(&Action::FocusTree);
    assert_eq!(s.tree.cursor(), Some(root.join("a").as_path()));
    assert!(s.tree_focus);
    // Hidden: Ctrl+E shows it too.
    s.apply(&Action::ToggleTree);
    s.apply(&Action::FocusTree);
    settle(&mut s);
    assert!(s.tree_panel && s.tree_focus);
    assert_eq!(s.tree.cursor(), Some(root.join("a").as_path()));
    let dump = s.dump(None, None);
    assert!(dump.tree && dump.tree_focus);
    assert!(dump.tree_rows.iter().any(|r| r.trim() == "b"), "{:?}", dump.tree_rows);
}

#[test]
fn folder_tree_keys() {
    use crate::crop_overlay::{key_message, physical_message};
    use iced::keyboard::Modifiers;
    use iced::keyboard::key::{Code, Physical};
    let act = |m: Option<Message>| match m {
        Some(Message::Action(a)) => Some(a),
        _ => None,
    };
    // By position: left of `1` (`;` on a Czech layout), with Alt only.
    let key = Physical::Code(Code::Backquote);
    let photo = Modes::default();
    let focused = Modes { tree: true, ..photo };
    let at = |mods, m| physical_message(&key, mods, m).map(act);
    assert_eq!(at(Modifiers::ALT, photo), Some(Some(Action::ToggleTree)));
    assert_eq!(at(Modifiers::ALT, focused), Some(Some(Action::ToggleTree)));
    assert_eq!(at(Modifiers::ALT, Modes { palette: true, ..photo }), Some(None));
    assert_eq!(at(Modifiers::empty(), photo), None);
    assert_eq!(at(Modifiers::ALT | Modifiers::CTRL, photo), None);
    // Without a known position: by what was typed.
    let typed =
        |c: &str, mods, m| act(key_message(&Key::Character(c.into()), &Key::Character(c.into()), mods, m));
    assert_eq!(typed(";", Modifiers::ALT, photo), Some(Action::ToggleTree));
    assert_eq!(typed("`", Modifiers::ALT, photo), Some(Action::ToggleTree));
    // Ctrl+E: the open folder in the tree, with the keyboard, from anywhere.
    for m in [photo, focused] {
        assert_eq!(typed("e", Modifiers::CTRL, m), Some(Action::FocusTree));
    }
    // The tree's keys while it has the keyboard; the photos' otherwise.
    let named = |n, m| act(key_message(&Key::Named(n), &Key::Named(n), Modifiers::empty(), m));
    assert_eq!(named(Named::ArrowDown, focused), Some(Action::TreeMove { rows: 1 }));
    assert_eq!(named(Named::PageUp, focused), Some(Action::TreeMove { rows: -crate::state::TREE_PAGE }));
    assert_eq!(named(Named::ArrowRight, focused), Some(Action::TreeExpand));
    assert_eq!(named(Named::ArrowLeft, focused), Some(Action::TreeCollapse));
    assert_eq!(named(Named::Enter, focused), Some(Action::TreeOpen { index: None }));
    assert_eq!(named(Named::Escape, focused), Some(Action::LeaveTree));
    assert_eq!(named(Named::Escape, Modes { help: true, ..focused }), Some(Action::ToggleHelp));
    assert_eq!(named(Named::ArrowRight, photo), Some(Action::Next));
    assert_eq!(typed("G", Modifiers::SHIFT, focused), Some(Action::TreeLast));
    assert_eq!(typed("k", Modifiers::empty(), focused), Some(Action::TreeMove { rows: -1 }));
    assert_eq!(typed("1", Modifiers::empty(), focused), Some(Action::ToggleStar), "other keys still work");
}

/// The real window: `Ctrl+E` shows the tree on the open folder; a click on another
/// folder opens it.
#[test]
fn folder_tree_in_the_window() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    for (sub, photos) in [("a", &["img1.png"][..]), ("b", &["img1.png", "img2.jpg"])] {
        std::fs::create_dir(root.join(sub)).unwrap();
        for p in photos {
            std::fs::copy(fixtures().join(p), root.join(sub).join(p)).unwrap();
        }
    }
    let cfg = Config {
        folder: Some(root.join("a")),
        max_side: TEST_MAX_SIDE,
        transition: Duration::ZERO,
        script: None,
        settings: None,
        cache: None,
        bucket: None,
    };
    let mut h = Harness::new(app::application(cfg));
    assert!(h.bounds("tree-panel").is_none(), "hidden at start");
    h.keys(Key::Character("e".into()), 1);
    assert!(h.bounds("tree-panel").is_none(), "plain E is Exposure");
    h.emu.update(&h.prog, Action::CancelTool.into());
    h.emu.update(&h.prog, Action::FocusTree.into());
    let shows = |h: &mut Harness<_>, name: &str| {
        let pick =
            |c: Candidate<'_>| matches!(c, Candidate::Text { content, .. } if content == name).then_some(());
        h.sim().find(pick).is_ok()
    };
    h.until("the tree on the open folder", |h| h.bounds("tree-cursor").is_some() && shows(h, "b"));
    let (tree, body) = (h.bounds("tree-panel").unwrap(), h.bounds("body").unwrap());
    assert!(tree.x + tree.width <= body.x, "left of the photos");
    // By its text: where it shows, with the tree scrolled to the open folder.
    h.click_text("b");
    h.until("folder b open", |h| h.status().contains("1 / 2"));
    // The tree has the keyboard: ↑ moves its cursor, the folder stays.
    h.keys(Key::Named(Named::ArrowUp), 1);
    h.keys(Key::Named(Named::Escape), 1);
    h.keys(Key::Named(Named::ArrowRight), 1);
    assert!(h.status().contains("2 / 2"), "Esc: the keys are the photos' again; {}", h.status());
    // Enter on a folder hands the keys to its grid: the next Enter shows the photo.
    h.emu.update(&h.prog, Action::ShowGrid.into());
    h.emu.update(&h.prog, Action::FocusTree.into());
    h.until("tree cursor", |h| h.bounds("tree-cursor").is_some());
    h.keys(Key::Named(Named::Enter), 1);
    assert!(h.bounds("tree-cursor").is_none(), "the tree let go of the keys");
    h.keys(Key::Named(Named::Enter), 1);
    h.until("the photo", |h| h.bounds("photo").is_some());
}

#[test]
fn update_videos_play_and_are_never_edited() {
    let dir = fixtures().join("video");
    let mut s = opened(&dir);
    s.apply(&Action::SetLayout { layout: Layout::Small });
    settle(&mut s);
    let entries: Vec<_> = s.folder.as_ref().unwrap().entries.iter().map(|e| e.name.clone()).collect();
    assert_eq!(entries, ["clip.mp4", "photo.jpg", "portrait.MOV"]);
    assert!(s.is_video() && s.is_video_at(2) && !s.is_video_at(1));
    assert!((0..3).all(|i| s.thumbs.get(i).is_some_and(|t| t.is_ok())), "posters as thumbnails");
    assert!(s.status().contains("video, Enter plays it"), "{}", s.status());

    // "Open in video player" hands it to the system's player; nothing plays here.
    let clip = dir.join("clip.mp4");
    assert_eq!(s.apply(&Action::OpenInPlayer), Effect::Open(clip.to_string_lossy().into()));
    assert_eq!((s.view, &s.playback), (View::Grid, &None));
    assert_eq!(s.dump(None, None).played, [clip.display().to_string()]);

    // A click on a video in the grid plays it in the photo view.
    let portrait = dir.join("portrait.MOV");
    assert_eq!(s.apply(&Action::Play { index: Some(2) }), Effect::Video(VideoCmd::Start(portrait.clone())));
    assert_eq!((s.index, s.view), (2, View::Photo));
    assert!(s.playback.as_ref().is_some_and(|p| p.path == portrait && p.playing && !p.ready));
    assert_eq!(s.dump(None, None).played.len(), 1, "the system player isn't involved");
    s.apply(&Action::VideoFailed { reason: "test".into() });

    // Its poster in the photo view, upright.
    s.apply(&Action::ShowPhoto { index: None });
    settle(&mut s);
    assert_eq!(s.picture().unwrap().source, (120, 160));

    // Edits only say they can't be done.
    for a in [
        Action::RotateRight,
        Action::ToggleCrop,
        Action::OpenTool { tool: Tool::Exposure },
        Action::Save,
        Action::ShowOriginal { on: true },
    ] {
        s.notice = None;
        s.apply(&a);
        settle(&mut s);
        assert!(s.stack().is_empty() && s.mode == Mode::Browse && s.tool.is_none(), "{a:?}");
        assert_eq!(s.notice.as_deref(), Some("videos can't be edited"), "{a:?}");
    }
    assert!(!dir.join(".photo-cruiser").exists(), "no sidecar for a video");
    let labels: Vec<_> = crate::palette::commands(&s).into_iter().map(|c| c.label).collect();
    assert!(labels.contains(&"Play video".to_string()) && !labels.iter().any(|l| l.starts_with("Crop")));
    assert!(labels.contains(&"Open in video player".to_string()));
    let menu: Vec<_> = crate::menu::items(&s).into_iter().map(|i| i.label(&s)).collect();
    assert!(menu.contains(&"Open in video player"), "{menu:?}");

    // The star works (in a sidecar).
    s.apply(&Action::ToggleStar);
    settle(&mut s);
    assert_eq!(photo_cruiser_core::rating::read(&portrait).unwrap(), 1);

    // A photo doesn't play.
    s.apply(&Action::Goto { index: 1 });
    assert_eq!(s.apply(&Action::Play { index: None }), Effect::None);
    assert!(s.errors.last().unwrap().contains("not a video"));
    assert_eq!(s.apply(&Action::OpenInPlayer), Effect::None);
    assert!(!s.status().contains("video"));
    assert!(!crate::menu::items(&s).contains(&crate::menu::Item::OpenInPlayer), "on a video only");
}

/// The photo view on `clip.mp4` (index 0 of `fixtures/video`), playing, its player ready.
fn playing_clip() -> (State, PathBuf) {
    let dir = fixtures().join("video");
    let mut s = opened(&dir);
    settle(&mut s);
    let clip = dir.join("clip.mp4");
    assert_eq!(s.apply(&Action::Play { index: None }), Effect::Video(VideoCmd::Start(clip.clone())));
    assert_eq!(s.view, View::Photo);
    assert!(s.playback_loading());
    assert!(s.status().contains("video, starting"), "{}", s.status());
    // The player's first report: it has the video.
    assert_eq!(s.apply(&Action::VideoProgress { position: 0.0, duration: 2.0 }), Effect::None);
    assert!(!s.playback_loading());
    (s, clip)
}

#[test]
fn update_video_plays_pauses_seeks_and_mutes() {
    let (mut s, clip) = playing_clip();
    // Reports round to 0.1 s and leave the menu open.
    s.apply(&Action::ToggleMenu);
    s.apply(&Action::VideoProgress { position: 1.234, duration: 2.0 });
    assert!(s.menu, "a report doesn't close the menu");
    s.apply(&Action::CloseMenu);
    let p = s.playback.clone().unwrap();
    assert_eq!(
        (p.path, p.playing, p.position, p.duration, p.muted, p.ended),
        (clip, true, 1.2, 2.0, false, false)
    );
    assert!(s.status().ends_with("video, playing 1.2 s / 2.0 s"), "{}", s.status());

    assert_eq!(s.apply(&Action::TogglePause), Effect::Video(VideoCmd::Pause(true)));
    assert!(s.status().ends_with("video, paused"), "{}", s.status());
    assert_eq!(s.apply(&Action::TogglePause), Effect::Video(VideoCmd::Pause(false)));
    assert!(s.playback.as_ref().unwrap().playing);

    // Seeks stay within the video.
    assert_eq!(s.apply(&Action::Seek { by: 5.0 }), Effect::Video(VideoCmd::SeekTo(2.0)));
    assert_eq!(s.apply(&Action::Seek { by: -5.0 }), Effect::Video(VideoCmd::SeekTo(0.0)));
    assert_eq!(s.apply(&Action::SeekTo { at: 0.75 }), Effect::Video(VideoCmd::SeekTo(0.8)));
    assert_eq!(s.playback.as_ref().unwrap().position, 0.8);

    assert_eq!(s.apply(&Action::ToggleMute), Effect::Video(VideoCmd::Mute(true)));
    assert!(s.status().contains(", muted"), "{}", s.status());
    assert_eq!(s.apply(&Action::ToggleMute), Effect::Video(VideoCmd::Mute(false)));

    // Not zoomed while it plays.
    s.apply(&Action::ZoomIn);
    assert!(s.zoom.is_fit());

    // Play again: from the start, same player.
    assert_eq!(s.apply(&Action::Play { index: None }), Effect::Video(VideoCmd::Restart));
    assert_eq!(s.playback.as_ref().unwrap().position, 0.0);
    let dump = serde_json::to_value(s.dump(None, None)).unwrap();
    assert_eq!(dump["playback"]["playing"], true);
    assert!(dump["playback"]["path"].as_str().unwrap().ends_with("clip.mp4"));
}

#[test]
fn update_video_ends_on_its_last_frame_and_plays_again() {
    let (mut s, _) = playing_clip();
    s.apply(&Action::VideoEnded);
    let p = s.playback.clone().unwrap();
    assert!(p.ended && !p.playing && p.position == 2.0, "{p:?}");
    assert!(s.status().contains("video, ended"), "{}", s.status());
    // Space (pause) on an ended video plays it again, as Enter does.
    assert_eq!(s.apply(&Action::TogglePause), Effect::Video(VideoCmd::Restart));
    assert!(s.playback.as_ref().is_some_and(|p| p.playing && !p.ended));
    // Ended, a seek plays on from there.
    s.apply(&Action::VideoEnded);
    assert_eq!(s.apply(&Action::SeekTo { at: 1.0 }), Effect::Video(VideoCmd::SeekTo(1.0)));
    assert!(s.playback.as_ref().is_some_and(|p| p.playing && !p.ended));
}

#[test]
fn update_every_way_off_a_video_stops_it() {
    let leave: [(&str, &[Action]); 6] = [
        ("next", &[Action::Next]),
        ("prev", &[Action::Last, Action::Prev]),
        ("grid", &[Action::ShowGrid]),
        ("goto", &[Action::Goto { index: 1 }]),
        ("another folder", &[Action::Open { path: fixtures() }]),
        ("another video", &[Action::Play { index: Some(2) }]),
    ];
    for (what, actions) in leave {
        let (mut s, _) = playing_clip();
        let effects: Vec<_> = actions.iter().map(|a| s.apply(a)).collect();
        let stopped = effects.contains(&Effect::Video(VideoCmd::Stop));
        match what {
            "another video" => {
                let portrait = fixtures().join("video/portrait.MOV");
                assert_eq!(effects, [Effect::Video(VideoCmd::Start(portrait.clone()))]);
                assert_eq!(s.playback.as_ref().map(|p| &p.path), Some(&portrait));
            }
            _ => assert!(stopped && s.playback.is_none(), "{what}: {effects:?}"),
        }
        assert!(!s.status().contains("playing"), "{what}: {}", s.status());
    }
    // Panels, full screen and the menu don't leave it.
    let (mut s, _) = playing_clip();
    for a in [Action::ToggleInfoPanel, Action::ToggleFullscreen, Action::ToggleMenu, Action::ToggleHelp] {
        s.apply(&a);
        assert!(s.playback.is_some(), "{a:?}");
    }
}

#[test]
fn update_video_that_cant_play_keeps_its_poster() {
    let (mut s, _) = playing_clip();
    assert_eq!(
        s.apply(&Action::VideoFailed { reason: "no decoder for hevc".into() }),
        Effect::Video(VideoCmd::Stop)
    );
    assert!(s.playback.is_none() && s.view == View::Photo && s.index == 0);
    let notice = s.notice.clone().unwrap();
    assert!(
        notice.starts_with("can't play here: no decoder for hevc;")
            && notice.contains("Open in video player")
    );
    assert!(s.status().contains("video, Enter plays it"), "{}", s.status());
    assert!(s.picture().is_some(), "the poster shows");
    // Nothing opened on its own; the system player is still there.
    assert!(s.dump(None, None).played.is_empty());
    assert!(matches!(s.apply(&Action::OpenInPlayer), Effect::Open(_)));
    // A late report for a video no longer playing changes nothing.
    s.apply(&Action::VideoProgress { position: 1.0, duration: 2.0 });
    s.apply(&Action::VideoEnded);
    assert!(s.playback.is_none());
}

#[test]
fn enter_and_space_play_a_video() {
    use crate::crop_overlay::key_message;
    use iced::keyboard::Modifiers;
    let on = |k: Named, m: Modes| match key_message(&Key::Named(k), &Key::Named(k), Modifiers::empty(), m) {
        Some(Message::Action(a)) => Some(a),
        _ => None,
    };
    let video = Modes { video: true, ..Modes::default() };
    let play = Some(Action::Play { index: None });
    assert_eq!(on(Named::Enter, video), play);
    assert_eq!(on(Named::Space, video), play);
    assert_eq!(on(Named::Enter, Modes { grid: true, ..video }), play, "from the grid at once");
    assert_eq!(
        on(Named::Enter, Modes { grid: true, ..Modes::default() }),
        Some(Action::ShowPhoto { index: None })
    );
    assert_eq!(on(Named::Space, Modes::default()), None);

    // Playing: Space pauses, Enter starts over, Shift+arrows seek, M mutes (not Dehaze).
    let playing = Modes { playing: true, ..video };
    assert_eq!(on(Named::Space, playing), Some(Action::TogglePause));
    assert_eq!(on(Named::Enter, playing), play);
    let with = |key: Key, mods: Modifiers, m: Modes| match key_message(&key, &key, mods, m) {
        Some(Message::Action(a)) => Some(a),
        _ => None,
    };
    let right = Key::Named(Named::ArrowRight);
    assert_eq!(with(right.clone(), Modifiers::SHIFT, playing), Some(Action::Seek { by: 5.0 }));
    assert_eq!(
        with(Key::Named(Named::ArrowLeft), Modifiers::SHIFT, playing),
        Some(Action::Seek { by: -5.0 })
    );
    assert_eq!(with(right.clone(), Modifiers::empty(), playing), Some(Action::Next), "plain → leaves it");
    assert_eq!(with(right, Modifiers::SHIFT, video), Some(Action::Next), "not playing: as before");
    let m = Key::Character("m".into());
    assert_eq!(with(m.clone(), Modifiers::empty(), playing), Some(Action::ToggleMute));
    assert_eq!(with(m, Modifiers::empty(), Modes::default()), Some(Action::OpenTool { tool: Tool::Dehaze }));
}

#[test]
fn play_button_click_plays_the_video() {
    let cfg = Config {
        folder: Some(fixtures().join("video")),
        max_side: TEST_MAX_SIDE,
        transition: Duration::ZERO,
        script: None,
        settings: None,
        cache: None,
        bucket: None,
    };
    let mut h = Harness::new(app::application(cfg));
    // Into the photo view by the photo, then back to the video.
    h.keys(Key::Named(Named::ArrowRight), 1);
    h.keys(Key::Named(Named::Enter), 1);
    h.until("photo.jpg shown", |h| h.status().starts_with("2 / 3") && h.bounds("photo").is_some());
    assert!(h.bounds("play").is_none(), "no play button on a photo");
    h.keys(Key::Named(Named::ArrowLeft), 1);
    h.until("clip.mp4 shown", |h| h.status().starts_with("1 / 3 · video") && h.bounds("photo").is_some());
    let play = h.bounds("play").expect("play button");
    assert!(!h.status().contains("playing"));
    h.run(Interaction::Mouse(Mouse::Click {
        button: Button::Left,
        target: Some(Target::Point(play.center())),
    }));
    // In the photo view, in place of the poster (no pipeline in tests: it stays starting).
    h.until("playing", |h| h.status().contains("video, starting"));
    assert!(h.bounds("play").is_none(), "no play button while it plays");
    assert!(h.bounds("video-bar").is_some(), "the progress bar");
    // Leaving it stops it.
    h.keys(Key::Named(Named::ArrowRight), 1);
    h.until("stopped", |h| h.status().starts_with("2 / 3") && !h.status().contains("video"));
    assert!(h.bounds("video-bar").is_none());
}

#[test]
fn update_bucket_across_folders_shown_and_copied() {
    let root = fixtures();
    let mut s = opened(&root);
    let img2 = root.join("img2.jpg");
    let at =
        |s: &State, p: &Path| s.folder.as_ref().unwrap().entries.iter().position(|e| e.path == p).unwrap();
    s.apply(&Action::Goto { index: at(&s, &img2) });
    s.apply(&Action::ToggleBucket);
    assert!(s.in_bucket() && s.status().contains("in bucket"), "{}", s.status());
    // Another folder: a video goes in too.
    s.apply(&Action::Open { path: root.join("video") });
    settle(&mut s);
    let clip = root.join("video").join("clip.mp4");
    s.apply(&Action::Goto { index: at(&s, &clip) });
    s.apply(&Action::ToggleBucket);
    assert_eq!(s.bucket.paths, [img2.clone(), clip.clone()]);
    // In and out again: out.
    s.apply(&Action::Goto { index: 0 });
    s.apply(&Action::ToggleBucket);
    s.apply(&Action::ToggleBucket);
    assert_eq!(s.bucket.len(), 2);

    s.apply(&Action::ShowBucket);
    settle(&mut s);
    assert!(s.bucket_view && s.view == View::Grid);
    assert_eq!(s.title(), "PhotoCruiser: Bucket");
    let mut listed: Vec<_> = s.folder.as_ref().unwrap().entries.iter().map(|e| e.path.clone()).collect();
    listed.sort();
    assert_eq!(listed, [img2.clone(), clip.clone()]);
    assert_eq!(s.position(), format!("{} / 2 in bucket", s.index + 1));
    assert!(s.dump(None, None).folder.is_none());

    // Taken out while the bucket shows: still listed until it is shown again.
    s.apply(&Action::Goto { index: 0 });
    s.apply(&Action::ToggleBucket);
    assert!(s.status().contains("out of the bucket"), "{}", s.status());
    assert_eq!((s.len(), s.bucket.len()), (2, 1));
    s.apply(&Action::ToggleBucket);

    // Copied, after an edit of a photo in the bucket is saved: the copy has it.
    s.apply(&Action::Goto { index: at(&s, &img2) });
    s.apply(&Action::ShowPhoto { index: None });
    settle(&mut s);
    let (w, h) = image::image_dimensions(&img2).unwrap();
    assert_ne!(w, h);
    s.apply(&Action::RotateRight);
    let out = tempfile::tempdir().unwrap();
    let to = out.path().join("picked");
    s.apply(&Action::CopyBucket { to: to.clone() });
    settle(&mut s);
    assert!(s.errors.is_empty(), "{:?}", s.errors);
    let copied = image::image_dimensions(to.join("img2.jpg")).unwrap();
    assert_eq!(copied, (h, w), "the saved file, turned");
    assert!(to.join("clip.mp4").is_file());
    assert!(s.status().contains("copied 2 files to"), "{}", s.status());
    // Again: nothing new.
    s.apply(&Action::CopyBucket { to: to.clone() });
    settle(&mut s);
    assert!(
        s.status().contains("copied 0 files") && s.status().contains("2 there already"),
        "{}",
        s.status()
    );

    // Closed: back in the folder it was shown from, on the same file, in the same view.
    s.apply(&Action::CloseBucket);
    settle(&mut s);
    assert!(!s.bucket_view && s.view == View::Grid);
    assert_eq!(s.open_dir(), Some(root.join("video").as_path()));
    assert_eq!(
        s.current_path(),
        Some(root.join("video").join(&s.folder.as_ref().unwrap().entries[0].name).as_path())
    );
    // From the photo view: back to it, on that photo.
    s.apply(&Action::Goto { index: at(&s, &clip) });
    s.apply(&Action::ShowPhoto { index: None });
    s.apply(&Action::ShowBucket);
    settle(&mut s);
    s.apply(&Action::ShowBucket);
    assert!(s.bucket_view, "shown again: still the bucket");
    s.apply(&Action::CloseBucket);
    settle(&mut s);
    assert!(!s.bucket_view && s.view == View::Photo);
    assert_eq!(s.current_path(), Some(clip.as_path()));
    assert_eq!(s.apply(&Action::CloseBucket), Effect::None);

    // Opening a folder leaves the bucket view; emptying keeps the files.
    s.apply(&Action::ShowBucket);
    s.apply(&Action::Open { path: root.clone() });
    settle(&mut s);
    assert!(!s.bucket_view && s.title() != "PhotoCruiser: Bucket");
    s.apply(&Action::EmptyBucket);
    assert!(s.bucket.is_empty() && img2.is_file());
    s.apply(&Action::ShowBucket);
    assert_eq!(s.len(), 0);
    assert!(s.apply(&Action::CopyBucket { to }) == Effect::None && !s.errors.is_empty());
}

#[test]
fn bucket_keys() {
    use crate::crop_overlay::{key_message, physical_message};
    use iced::keyboard::Modifiers;
    use iced::keyboard::key::{Code, Physical};
    let typed = |mods| {
        key_message(&Key::Character("\\".into()), &Key::Character("\\".into()), mods, Modes::default())
    };
    assert!(matches!(typed(Modifiers::empty()), Some(Message::Action(Action::ToggleBucket))));
    assert!(matches!(typed(Modifiers::CTRL), Some(Message::Action(Action::ShowBucket))));
    let grid = Modes { grid: true, ..Modes::default() };
    let at = |mods, m| physical_message(&Physical::Code(Code::Backslash), mods, m);
    assert!(matches!(at(Modifiers::empty(), grid), Some(Some(Message::Action(Action::ToggleBucket)))));
    assert!(matches!(at(Modifiers::CTRL, grid), Some(Some(Message::Action(Action::ShowBucket)))));
    assert!(matches!(at(Modifiers::empty(), Modes { palette: true, ..grid }), Some(None)));
    // In the bucket: Ctrl+\ closes it, Esc too (in the grid, after full screen).
    let bucket = Modes { bucket: true, ..grid };
    assert!(matches!(at(Modifiers::CTRL, bucket), Some(Some(Message::Action(Action::CloseBucket)))));
    let esc = |m| key_message(&Key::Named(Named::Escape), &Key::Named(Named::Escape), Modifiers::empty(), m);
    assert!(matches!(esc(bucket), Some(Message::Action(Action::CloseBucket))));
    let full = Modes { fullscreen: true, ..bucket };
    assert!(matches!(esc(full), Some(Message::Action(Action::ExitFullscreen))));
    assert!(matches!(esc(Modes { grid: false, ..bucket }), Some(Message::Action(Action::ShowGrid))));
}
