//! Video playback in the photo view: the only file that names `iced_video_player` and
//! GStreamer. [`crate::state::Playback`] says what should play; [`Player`] follows it,
//! carries out [`VideoCmd`]s and reports back through the `Video*` actions.
//!
//! Our own `playbin` pipeline, not the crate's: `videoflip` stands portrait clips upright
//! (the crate's doesn't rotate), and `videorate` gives phone clips, which have a variable
//! frame rate, a fixed one (the crate rejects a rate of 0). Opening takes 0.1–2 s, so it
//! runs off the UI thread.

use crate::action::Action;
use crate::message::Message;
use crate::state::{Playback, VideoCmd};
use crate::theme;
use gstreamer as gst;
use gstreamer::prelude::*;
use iced::mouse::{self, Button, Cursor};
use iced::widget::canvas::{self, Event, Frame, Geometry};
use iced::widget::{canvas as canvas_widget, column, container, row, text};
use iced::{Color, ContentFit, Element, Fill, Rectangle, Renderer, Task, Theme};
use iced_video_player::{Video, VideoPlayer};
use photo_cruiser_core::video::{self, DEFAULT_FPS, duration_text};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// A [`Video`] in a message ([`Message::VideoReady`]): messages must be `Clone`, a video
/// isn't. The first to take it owns it.
#[derive(Clone)]
pub struct Opened(Arc<Mutex<Option<Video>>>);

impl std::fmt::Debug for Opened {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Opened(Video)")
    }
}

pub struct Player {
    /// The video playing, with its path.
    video: Option<(PathBuf, Video)>,
    /// Being opened.
    opening: Option<PathBuf>,
    /// No sound at all (script mode: `pulsesink` would play on the real desktop even in
    /// the headless session).
    silent: bool,
}

impl Player {
    pub fn new(silent: bool) -> Self {
        Player { video: None, opening: None, silent }
    }

    /// The video for `path`, if it is ready.
    fn video(&self, path: &Path) -> Option<&Video> {
        self.video.as_ref().filter(|(p, _)| p == path).map(|(_, v)| v)
    }

    /// Carry out a command. Starting opens the video off the UI thread; the result comes
    /// back as [`Message::VideoReady`].
    pub fn command(&mut self, cmd: VideoCmd) -> Task<Message> {
        match cmd {
            VideoCmd::Start(path) => {
                self.video = None;
                self.opening = Some(path.clone());
                // Unit tests build no pipeline: the state is what they check.
                if cfg!(test) {
                    return Task::none();
                }
                let silent = self.silent;
                let p = path.clone();
                Task::perform(crate::app::on_thread(move || open(&p, silent)), move |r| {
                    let r = r.unwrap_or_else(|| Err("the video thread panicked".into()));
                    Message::VideoReady(path.clone(), r.map(|v| Opened(Arc::new(Mutex::new(Some(v))))))
                })
            }
            VideoCmd::Stop => {
                (self.video, self.opening) = (None, None);
                Task::none()
            }
            cmd => {
                let Some((_, v)) = &mut self.video else { return Task::none() };
                let result = match cmd {
                    VideoCmd::Restart => v.restart_stream(),
                    VideoCmd::Pause(paused) => {
                        v.set_paused(paused);
                        Ok(())
                    }
                    VideoCmd::SeekTo(at) => {
                        // Ended, it is paused at the end: play on from there.
                        let to = Duration::from_secs_f64(at.max(0.0));
                        if v.eos() {
                            v.restart_stream().and_then(|()| v.seek(to, false))
                        } else {
                            v.seek(to, false)
                        }
                    }
                    VideoCmd::Mute(muted) => {
                        v.set_muted(muted || self.silent);
                        Ok(())
                    }
                    VideoCmd::Start(_) | VideoCmd::Stop => Ok(()),
                };
                match result {
                    Ok(()) => Task::none(),
                    Err(e) => Task::done(Action::VideoFailed { reason: e.to_string() }.into()),
                }
            }
        }
    }

    /// A video was opened (or failed to). Kept only if it is still the one asked for;
    /// returns the report for the state.
    pub fn ready(
        &mut self,
        path: PathBuf,
        result: Result<Opened, String>,
        wanted: Option<&Playback>,
    ) -> Option<Action> {
        if self.opening.as_ref() != Some(&path) || wanted.is_none_or(|p| p.path != path) {
            return None; // Dropped: stops it.
        }
        self.opening = None;
        let video = match result.map(|o| o.0.lock().ok().and_then(|mut v| v.take())) {
            Ok(Some(v)) => v,
            Ok(None) => return None,
            Err(reason) => return Some(Action::VideoFailed { reason }),
        };
        let mut video = video;
        // What happened while it opened.
        if let Some(p) = wanted {
            video.set_muted(p.muted || self.silent);
            if !p.playing {
                video.set_paused(true);
            }
        }
        let duration = video.duration().as_secs_f64();
        self.video = Some((path, video));
        Some(Action::VideoProgress { position: 0.0, duration })
    }

    /// Free the player when the state no longer wants its video (any way off it).
    pub fn sync(&mut self, wanted: Option<&Playback>) {
        let keep = |p: &Path| wanted.is_some_and(|w| w.path == p);
        if self.video.as_ref().is_some_and(|(p, _)| !keep(p)) {
            self.video = None;
        }
        if self.opening.as_deref().is_some_and(|p| !keep(p)) {
            self.opening = None;
        }
    }

    /// A new frame shows: where the video is now, if that is news for the state.
    pub fn progress(&self, wanted: Option<&Playback>) -> Option<Action> {
        let p = wanted?;
        let v = self.video(&p.path)?;
        let (position, duration) = (v.position().as_secs_f64(), v.duration().as_secs_f64());
        let shown = |x: f64| (x * 10.0).round() / 10.0;
        let news = shown(position) != p.position || (duration > 0.0 && shown(duration) != p.duration);
        news.then_some(Action::VideoProgress { position, duration })
    }

    /// The playing video, fitted like a photo; `None` while it opens (the poster shows).
    pub fn view(&self, playback: &Playback) -> Option<Element<'_, Message>> {
        let v = self.video(&playback.path)?;
        let player = VideoPlayer::new(v)
            .width(Fill)
            .height(Fill)
            .content_fit(ContentFit::Contain)
            .on_new_frame(Message::VideoFrame)
            .on_end_of_stream(Action::VideoEnded.into())
            .on_error(|e| Action::VideoFailed { reason: e.to_string() }.into());
        // Its size is always `Shrink` (its width and height only feed its layout): the
        // container makes it fill and fit.
        Some(container(player).width(Fill).height(Fill).into())
    }
}

/// Build the pipeline and start it (blocking: up to the crate's 5 s for the stream's caps).
fn open(path: &Path, silent: bool) -> Result<Video, String> {
    let path = path.canonicalize().map_err(|e| e.to_string())?;
    let uri = url::Url::from_file_path(&path).map_err(|()| format!("not a file path: {}", path.display()))?;
    // The clip's average rate, rounded: 30 for a 29.2 fps phone clip.
    let fps = video::info(&path).map_or(DEFAULT_FPS, |i| i.fps).round().max(1.0) as u32;
    gst::init().map_err(|e| format!("GStreamer: {e}"))?;
    let playbin = gst::ElementFactory::make("playbin")
        .property("uri", uri.as_str())
        .build()
        .map_err(|_| "GStreamer's playbin is missing (gstreamer1.0-plugins-base)".to_string())?;
    let sink = gst::parse::bin_from_description(
        &format!(
            "videoflip video-direction=auto ! videorate ! video/x-raw,framerate={fps}/1 ! videoscale \
             ! videoconvert ! appsink name=iced_video drop=true caps=video/x-raw,format=NV12,pixel-aspect-ratio=1/1"
        ),
        true,
    )
    .map_err(|e| format!("GStreamer: {e}"))?;
    playbin.set_property("video-sink", &sink);
    if silent {
        let quiet = gst::ElementFactory::make("fakesink")
            .property("sync", true)
            .build()
            .map_err(|e| e.to_string())?;
        playbin.set_property("audio-sink", &quiet);
    }
    let appsink = sink
        .by_name("iced_video")
        .and_then(|e| e.downcast::<gstreamer_app::AppSink>().ok())
        .ok_or("GStreamer: no appsink")?;
    let pipeline = playbin.downcast::<gst::Pipeline>().map_err(|_| "GStreamer: playbin isn't a pipeline")?;
    let mut video = Video::from_gst_pipeline(pipeline, appsink, None).map_err(|e| match e {
        // A state change fails with no detail; the bus has it.
        iced_video_player::Error::StateChange(_) => "GStreamer can't decode it".to_string(),
        e => e.to_string(),
    })?;
    if silent {
        video.set_muted(true);
    }
    Ok(video)
}

/// At the bottom of the picture: a thin progress bar (a click there seeks) and the time.
pub fn bar(p: &Playback) -> Element<'_, Message> {
    let time = match p.duration {
        d if d > 0.0 => format!("{} / {}", duration_text(p.position), duration_text(d)),
        _ => duration_text(p.position),
    };
    let progress =
        canvas_widget(Progress { position: p.position, duration: p.duration }).width(Fill).height(14);
    let content =
        row![container(progress).width(Fill).id("video-progress"), text(time).size(13).color(Color::WHITE)]
            .spacing(12)
            .align_y(iced::Center);
    let strip = container(content).padding([4, 14]).width(Fill).style(theme::scrim);
    container(column![strip]).height(Fill).align_bottom(Fill).id("video-bar").into()
}

/// The progress bar: position / duration, a click seeks there.
struct Progress {
    position: f64,
    duration: f64,
}

impl canvas::Program<Message> for Progress {
    type State = ();

    fn update(
        &self,
        _: &mut (),
        event: &Event,
        bounds: Rectangle,
        cursor: Cursor,
    ) -> Option<canvas::Action<Message>> {
        let Event::Mouse(mouse::Event::ButtonPressed(Button::Left)) = event else { return None };
        let pos = cursor.position_over(bounds)?;
        if self.duration <= 0.0 {
            return Some(canvas::Action::capture());
        }
        let at = f64::from((pos.x - bounds.x) / bounds.width.max(1.0)) * self.duration;
        Some(canvas::Action::publish(Action::SeekTo { at }.into()).and_capture())
    }

    fn draw(&self, _: &(), renderer: &Renderer, _: &Theme, bounds: Rectangle, _: Cursor) -> Vec<Geometry> {
        let mut frame = Frame::new(renderer, bounds.size());
        let (h, y) = (4.0, (bounds.height - 4.0) / 2.0);
        frame.fill_rectangle(
            iced::Point::new(0.0, y),
            iced::Size::new(bounds.width, h),
            Color::from_rgba(1.0, 1.0, 1.0, 0.3),
        );
        let done =
            if self.duration > 0.0 { (self.position / self.duration).clamp(0.0, 1.0) as f32 } else { 0.0 };
        frame.fill_rectangle(iced::Point::new(0.0, y), iced::Size::new(bounds.width * done, h), Color::WHITE);
        vec![frame.into_geometry()]
    }

    fn mouse_interaction(&self, _: &(), bounds: Rectangle, cursor: Cursor) -> mouse::Interaction {
        match cursor.is_over(bounds) {
            true => mouse::Interaction::Pointer,
            false => mouse::Interaction::default(),
        }
    }
}
