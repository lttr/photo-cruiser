//! The iced program: boot, update, title. Behaviour lives in [`State`]; this glues it to
//! the runtime (decode threads, dialogs, script mode).

use crate::action::Action;
use crate::message::Message;
use crate::script::{self, Runner, ScriptConfig};
use crate::settings::Settings;
use crate::state::{
    DEFAULT_MAX_SIDE, DEFAULT_TRANSITION, Effect, Loaded, State, decode_job, io_job, original_job,
    rating_job, size_job, thumb_job, tree_job,
};
use crate::video_player::Player;
use crate::{menu, palette, theme, view};
use iced::widget::operation::AbsoluteOffset;
use iced::{Subscription, Task, window};
use photo_cruiser_core::bucket::Bucket;
use std::path::PathBuf;
use std::time::Duration;

pub const APP_ID: &str = "com.lukastrumm.PhotoCruiser";
pub const WINDOW_SIZE: iced::Size = iced::Size::new(1100.0, 850.0);
/// The app icon, rendered from the SVG (`resources/icons/hicolor/scalable/apps/`).
const ICON_PNG: &[u8] =
    include_bytes!("../../../resources/icons/hicolor/256x256/apps/com.lukastrumm.PhotoCruiser.png");

/// The icon as RGBA pixels: width, height, data.
fn icon_rgba() -> (u32, u32, Vec<u8>) {
    let img = image::load_from_memory_with_format(ICON_PNG, image::ImageFormat::Png)
        .expect("bundled icon is a valid PNG")
        .into_rgba8();
    (img.width(), img.height(), img.into_raw())
}

#[derive(Clone, Debug)]
pub struct Config {
    pub folder: Option<PathBuf>,
    /// Longest side of the displayed image (GPU texture).
    pub max_side: u32,
    /// Cross-fade between images; zero disables it.
    pub transition: Duration,
    pub script: Option<ScriptConfig>,
    /// Settings file to start from and keep up to date (`None`: defaults, nothing saved).
    pub settings: Option<PathBuf>,
    /// The cache folder (times taken, [`photo_cruiser_core::taken`]); the interactive app only.
    pub cache: Option<PathBuf>,
    /// The bucket file to start from and keep up to date ([`photo_cruiser_core::bucket`];
    /// `None`: an empty bucket, nothing saved).
    pub bucket: Option<PathBuf>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            folder: None,
            max_side: DEFAULT_MAX_SIDE,
            transition: DEFAULT_TRANSITION,
            script: None,
            settings: None,
            cache: None,
            bucket: None,
        }
    }
}

/// The iced application (also driven headlessly by the tests).
pub fn application(cfg: Config) -> iced::Application<impl iced::Program<State = App, Message = Message>> {
    iced::application(move || App::new(cfg.clone()), App::update, view::view)
        .title(App::title)
        .subscription(App::subscription)
        .theme(|_: &App| theme::theme())
        .default_font(theme::get().font)
        .window(window_settings())
        // Closing the window quits like `Quit`: after the queued saves.
        .exit_on_close_request(false)
        // MSAA (iced's default) makes the canvas' 50% black dim ~67% in the real wgpu
        // window (white → 85 instead of 128); iced_test's headless renderer has no MSAA,
        // so only script-mode shots show it. The overlay is axis-aligned: no AA needed.
        .antialiasing(false)
}

fn window_settings() -> window::Settings {
    let (w, h, rgba) = icon_rgba();
    window::Settings {
        size: WINDOW_SIZE,
        // Used on X11 and Windows; Wayland takes the icon from the desktop entry (app id).
        icon: window::icon::from_rgba(rgba, w, h).ok(),
        #[cfg(target_os = "linux")]
        platform_specific: window::settings::PlatformSpecific {
            application_id: APP_ID.into(),
            ..Default::default()
        },
        ..Default::default()
    }
}

pub struct App {
    pub state: State,
    pub script: Option<Runner>,
    /// `PC_RESUME_FILE` (set by `just dev`): the current photo's path is written here, so a
    /// restarted app can reopen it.
    resume: Option<PathBuf>,
    resumed: Option<PathBuf>,
    /// The settings file and what it holds.
    settings: Option<(PathBuf, Settings)>,
    /// The bucket file and what it holds.
    bucket: Option<(PathBuf, Bucket)>,
    /// The app icon, shown in the About panel.
    pub icon: iced::widget::image::Handle,
    /// The main image last asked to be put on the GPU.
    uploading: Option<iced_runtime::core::image::Id>,
    allocation: Option<iced_runtime::image::Allocation>,
    /// Keeps the current photo's original on the GPU, ready to be shown.
    original_allocation: Option<iced_runtime::image::Allocation>,
    /// Plays [`State::playback`].
    pub player: Player,
}

impl App {
    pub fn new(cfg: Config) -> (Self, Task<Message>) {
        let settings = cfg.settings.map(|path| {
            let s = Settings::load(&path);
            (path, s)
        });
        let mut app = App {
            state: State::new(cfg.max_side, cfg.transition),
            // Script mode runs headless for checks: no sound on the user's desktop.
            player: Player::new(cfg.script.is_some()),
            script: cfg.script.map(Runner::new),
            resume: std::env::var_os("PC_RESUME_FILE").map(PathBuf::from),
            resumed: None,
            uploading: None,
            allocation: None,
            original_allocation: None,
            settings,
            bucket: None,
            icon: {
                let (w, h, rgba) = icon_rgba();
                iced::widget::image::Handle::from_rgba(w, h, rgba)
            },
        };
        app.state.taken_cache = cfg.cache;
        if let Some(path) = cfg.bucket {
            match Bucket::load(&path) {
                Ok(b) => {
                    app.state.bucket = b.clone();
                    app.bucket = Some((path, b));
                }
                // Never written over: it holds a pick the user made.
                Err(e) => app.state.error(format!("the bucket is not kept this time: {e}")),
            }
        }
        if let Some((_, s)) = &app.settings {
            (app.state.layout, app.state.names) = (s.layout, s.names);
        }
        if let Some(folder) = cfg.folder {
            app.state.apply(&Action::Open { path: folder });
        }
        let start = if app.script.is_some() { script::start() } else { Task::none() };
        let load = app.load_next();
        let scale = window::latest().and_then(window::scale_factor).map(Message::ScaleFactor);
        (app, Task::batch([load, start, scale]))
    }

    pub fn title(&self) -> String {
        self.state.title()
    }

    /// Redraw every frame while a fade runs or a dragged preview waits ([`State::tick`]);
    /// watch resizes for full-screen changes.
    pub fn subscription(&self) -> Subscription<Message> {
        let frames = match self.state.fade_progress().is_some() || self.state.preview_pending() {
            true => window::frames().map(|_| Message::Frame),
            false => Subscription::none(),
        };
        Subscription::batch([
            frames,
            window::resize_events().map(|(id, _)| Message::Resized(id)),
            window::close_requests().map(|_| Message::CloseRequested),
        ])
    }

    pub fn update(&mut self, message: Message) -> Task<Message> {
        let task = match message {
            Message::Action(action) => self.apply(&action),
            Message::OpenDialog => {
                (self.state.menu, self.state.help, self.state.about) = (false, false, false);
                self.state.palette = None;
                let dialog = rfd::AsyncFileDialog::new().set_title("Open photo folder").pick_folder();
                return Task::perform(dialog, |h| Message::FolderPicked(h.map(|h| h.path().into())));
            }
            Message::FolderPicked(Some(path)) => {
                self.state.apply(&Action::Open { path });
                Task::none()
            }
            Message::FolderPicked(None) => Task::none(),
            Message::CopyBucketDialog => {
                (self.state.menu, self.state.help, self.state.about) = (false, false, false);
                self.state.palette = None;
                let n = self.state.bucket.len();
                let title = format!("Copy the bucket's {n} file{} to folder", if n == 1 { "" } else { "s" });
                let dialog = rfd::AsyncFileDialog::new().set_title(title).pick_folder();
                return Task::perform(dialog, |h| Message::CopyBucketPicked(h.map(|h| h.path().into())));
            }
            Message::CopyBucketPicked(Some(to)) => self.apply(&Action::CopyBucket { to }),
            Message::CopyBucketPicked(None) => Task::none(),
            Message::CloseRequested => self.apply(&Action::Quit),
            Message::Io(done) => {
                self.state.finish_io(done);
                if self.state.quitting && self.state.io_idle() {
                    return iced::exit();
                }
                Task::none()
            }
            Message::Decoded(job, result) => {
                self.state.finish(job, result);
                Task::none()
            }
            Message::Original(job, result) => {
                self.state.finish_original(job, result);
                // Onto the GPU now, so holding the key shows it at once.
                if let Some(h) = self.state.original_ready().cloned() {
                    let id = h.id();
                    return iced_runtime::image::allocate(h).map(move |r| Message::Uploaded(id, r.ok()));
                }
                Task::none()
            }
            Message::Info(path, fields) => {
                self.state.finish_info(path, fields);
                Task::none()
            }
            Message::Thumb(job, result) => {
                self.state.finish_thumb(job, result);
                Task::none()
            }
            Message::Sizes(job, sizes) => {
                self.state.finish_sizes(&job, &sizes);
                Task::none()
            }
            Message::Ratings(job, ratings) => {
                self.state.finish_ratings(&job, &ratings);
                Task::none()
            }
            Message::Body(size) => {
                self.state.set_body(size);
                Task::none()
            }
            Message::GridScrolled(y) => {
                self.state.grid_offset = y;
                Task::none()
            }
            Message::TreeListed(target, dirs) => {
                self.state.finish_tree(target, dirs);
                Task::none()
            }
            Message::TreeScrolled(y) => {
                self.state.tree_offset = y;
                Task::none()
            }
            Message::Frame => {
                self.state.tick();
                Task::none()
            }
            Message::Uploaded(id, allocation) => {
                if let Some(a) = allocation {
                    if self.state.uploaded(id) {
                        // Keeps it on the GPU while it is the main image.
                        self.allocation = Some(a);
                    } else if self.state.original_ready().is_some_and(|h| h.id() == id) {
                        self.original_allocation = Some(a);
                    }
                }
                Task::none()
            }
            // The window manager may change the mode itself; every resize re-reads it.
            // (A new scale factor comes with a resize too.)
            Message::Resized(id) => {
                return Task::batch([
                    window::mode(id).map(|m| Message::WindowMode(m == window::Mode::Fullscreen)),
                    window::scale_factor(id).map(Message::ScaleFactor),
                ]);
            }
            Message::ScaleFactor(scale) => {
                self.state.set_scale(scale);
                Task::none()
            }
            Message::WindowMode(on) => {
                self.state.fullscreen = on;
                Task::none()
            }
            Message::AspectInput(text) => {
                if self.state.aspect_input.is_some() {
                    self.state.aspect_input = Some(text);
                }
                Task::none()
            }
            Message::Crop(kind, p, tol) => {
                self.state.crop_mouse(kind, p, tol);
                Task::none()
            }
            Message::VideoReady(path, result) => {
                match self.player.ready(path, result, self.state.playback.as_ref()) {
                    Some(report) => self.apply(&report),
                    None => Task::none(),
                }
            }
            Message::VideoFrame => match self.player.progress(self.state.playback.as_ref()) {
                Some(report) => self.apply(&report),
                None => Task::none(),
            },
            Message::Script(event) => script::update(self, event),
        };
        // Off the video in any way (also without an action: a filter, a reload): stop it.
        self.state.sync_playback();
        self.player.sync(self.state.playback.as_ref());
        self.state.sync_histogram();
        self.write_resume();
        self.write_settings();
        self.write_bucket();
        let scroll = match self.state.scroll.take() {
            Some(y) => iced::widget::operation::scroll_to("grid", AbsoluteOffset { x: None, y: Some(y) }),
            None => Task::none(),
        };
        let tree_scroll = match self.state.tree_scroll.take() {
            Some(y) => iced::widget::operation::scroll_to("tree", AbsoluteOffset { x: None, y: Some(y) }),
            None => Task::none(),
        };
        Task::batch([task, scroll, tree_scroll, self.load_next(), self.run_io(), self.upload()])
    }

    /// Ask the renderer to put a new main image on the GPU and to say when it is there
    /// (see [`crate::state`]'s underlay).
    fn upload(&mut self) -> Task<Message> {
        let Some(handle) = self.state.main_handle().cloned() else { return Task::none() };
        let id = handle.id();
        if self.uploading == Some(id) {
            return Task::none();
        }
        (self.uploading, self.allocation) = (Some(id), None);
        iced_runtime::image::allocate(handle).map(move |r| Message::Uploaded(id, r.ok()))
    }

    fn write_resume(&mut self) {
        let (Some(file), Some(current)) = (&self.resume, self.state.current_path()) else { return };
        if self.resumed.as_deref() != Some(current) {
            let _ = std::fs::write(file, current.as_os_str().as_encoded_bytes());
            self.resumed = Some(current.to_path_buf());
        }
    }

    /// Save the settings when they changed.
    fn write_settings(&mut self) {
        let Some((path, saved)) = &mut self.settings else { return };
        let now = Settings { layout: self.state.layout, names: self.state.names };
        if now != *saved {
            if let Err(e) = now.save(path) {
                eprintln!("photo-cruiser: cannot save {}: {e}", path.display());
            }
            *saved = now;
        }
    }

    /// Save the bucket when it changed.
    fn write_bucket(&mut self) {
        let Some((path, saved)) = &mut self.bucket else { return };
        if self.state.bucket != *saved {
            if let Err(e) = self.state.bucket.save(path) {
                eprintln!("photo-cruiser: cannot save the bucket: {e}");
            }
            *saved = self.state.bucket.clone();
        }
    }

    /// Apply an action and carry out its [`Effect`] (decodes are scheduled by `update`).
    pub fn apply(&mut self, action: &Action) -> Task<Message> {
        if *action == Action::MenuActivate {
            let s = &self.state;
            return match s.menu_focus.filter(|_| s.menu) {
                Some(i) => match menu::items(s).get(i) {
                    Some(item) => self.update(item.message(s)),
                    None => Task::none(),
                },
                None => Task::none(),
            };
        }
        if *action == Action::PaletteActivate {
            let s = &self.state;
            let pick = s.palette.as_ref().and_then(|p| palette::filtered(s).into_iter().nth(p.focus));
            return match pick {
                Some(c) => {
                    self.state.palette = None;
                    self.update(c.message)
                }
                None => Task::none(),
            };
        }
        match self.state.apply(action) {
            Effect::None if self.state.aspect_input.is_some() => {
                iced::widget::operation::focus("aspect-input")
            }
            Effect::None if self.state.palette.is_some() => iced::widget::operation::focus("palette-input"),
            Effect::Quit => iced::exit(),
            Effect::Fullscreen(on) => set_fullscreen(on),
            Effect::Copy(text) => iced::clipboard::write(text),
            // Script mode runs headless for checks: it must not reach the user's browser.
            // Tests neither (the video player or browser would open on the desktop).
            Effect::Open(_) if self.script.is_some() || cfg!(test) => Task::none(),
            Effect::Open(url) => {
                match std::process::Command::new("xdg-open").arg(&url).spawn() {
                    // Reaped off the UI thread: xdg-open waits for the browser to take it.
                    Ok(mut child) => drop(std::thread::spawn(move || child.wait())),
                    Err(e) => self.state.notice = Some(format!("can't open {url}: {e}")),
                }
                Task::none()
            }
            Effect::Video(cmd) => self.player.command(cmd),
            Effect::None => Task::none(),
        }
    }

    /// Start decodes for every free loader slot (preview and current first, then neighbours),
    /// thumbnails for every free thumbnail slot, and size probes for the justified layout.
    fn load_next(&mut self) -> Task<Message> {
        let max_side = self.state.max_side;
        let mut tasks: Vec<_> = std::iter::from_fn(|| self.state.next_job())
            .map(|load| {
                let job = load.job;
                let decode = move || decode_job(&load, max_side);
                Task::perform(on_thread(decode), move |r| Message::Decoded(job, r.unwrap_or_else(panicked)))
            })
            .collect();
        tasks.extend(std::iter::from_fn(|| self.state.next_original_job()).map(|job| {
            let j = job.clone();
            Task::perform(on_thread(move || original_job(&j)), move |r| {
                Message::Original(job.clone(), r.unwrap_or_else(panicked))
            })
        }));
        tasks.extend(std::iter::from_fn(|| self.state.next_thumb_job()).map(|(job, path)| {
            let decode = move || thumb_job(&path, job.side);
            Task::perform(on_thread(decode), move |r| Message::Thumb(job, r.unwrap_or_else(panicked)))
        }));
        tasks.extend(self.state.next_info_job().map(|path| {
            let p = path.clone();
            let read = move || {
                photo_cruiser_core::info::fields(&p).map_err(|e| e.to_string().trim_end().to_string())
            };
            Task::perform(on_thread(read), move |r| {
                Message::Info(path.clone(), r.unwrap_or_else(|| Err("info thread panicked".into())))
            })
        }));
        tasks.extend(self.state.next_rating_job().map(|job| {
            let paths = job.paths.clone();
            let n = paths.len();
            Task::perform(on_thread(move || rating_job(&paths)), move |r| {
                Message::Ratings(job.clone(), r.unwrap_or_else(|| vec![(0, None); n]))
            })
        }));
        tasks.extend(std::iter::from_fn(|| self.state.next_size_job()).map(|(job, paths)| {
            let n = paths.len();
            Task::perform(on_thread(move || size_job(&paths)), move |r| {
                Message::Sizes(job.clone(), r.unwrap_or_else(|| vec![None; n]))
            })
        }));
        tasks.extend(std::iter::from_fn(|| self.state.tree.next_job()).map(|target| {
            let t = target.clone();
            Task::perform(on_thread(move || tree_job(&t)), move |r| {
                Message::TreeListed(
                    target.clone(),
                    r.unwrap_or_else(|| Err("listing thread panicked".into())),
                )
            })
        }));
        Task::batch(tasks)
    }
}

impl App {
    /// Start the next sidecar write or save, if the worker is free.
    fn run_io(&mut self) -> Task<Message> {
        let Some(io) = self.state.next_io() else { return Task::none() };
        let fallback = io.clone();
        Task::perform(on_thread(move || io_job(io)), move |r| {
            Message::Io(r.unwrap_or_else(|| match fallback.clone() {
                crate::state::Io::Store(p, _) => {
                    crate::state::IoDone::Stored(p, Err("worker panicked".into()))
                }
                crate::state::Io::Save(p, _) => crate::state::IoDone::Saved(p, Err("worker panicked".into())),
                crate::state::Io::Star(p, _) => {
                    crate::state::IoDone::Starred(p, Err("worker panicked".into()))
                }
                crate::state::Io::CopyBucket(_, to) => {
                    crate::state::IoDone::CopiedBucket(to, Err("worker panicked".into()))
                }
            }))
        })
    }
}

fn set_fullscreen(on: bool) -> Task<Message> {
    let mode = if on { window::Mode::Fullscreen } else { window::Mode::Windowed };
    window::latest().and_then(move |id| window::set_mode(id, mode))
}

/// Decode on a fresh OS thread so neither the UI nor the executor block on it. `None` if
/// the thread panicked.
pub(crate) async fn on_thread<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let (tx, rx) = iced::futures::channel::oneshot::channel();
    std::thread::spawn(move || tx.send(work()));
    rx.await.ok()
}

fn panicked() -> Loaded {
    Err("decoder thread panicked".into())
}
