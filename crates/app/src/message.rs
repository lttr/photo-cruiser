use crate::action::Action;
use crate::script;
use crate::state::{IoDone, Loaded};
use photo_cruiser_core::Point;
use photo_cruiser_core::crop::MouseKind;
use photo_cruiser_core::loader::{Job, SizeJob, ThumbJob};
use std::path::PathBuf;

#[derive(Clone, Debug)]
pub enum Message {
    /// Everything user-visible goes through an [`Action`].
    Action(Action),
    /// `Ctrl+O` / menu: show the folder picker (interactive only, not an `Action`).
    OpenDialog,
    FolderPicked(Option<PathBuf>),
    /// Menu, palette: ask for the folder to copy the bucket into (interactive only).
    CopyBucketDialog,
    CopyBucketPicked(Option<PathBuf>),
    /// Redraw tick while a fade runs or a dragged preview waits to be rendered.
    Frame,
    /// The image with this id is on the GPU (`None`: the upload failed).
    Uploaded(iced_runtime::core::image::Id, Option<iced_runtime::image::Allocation>),
    /// The window was resized (maybe into or out of full screen).
    Resized(iced::window::Id),
    /// The window's real mode after a resize: full screen or not.
    WindowMode(bool),
    /// The window's scale factor (at start and after a resize).
    ScaleFactor(f32),
    /// A sidecar write or save finished.
    Io(IoDone),
    /// The window's close button: quit (after saving).
    CloseRequested,
    /// A background decode finished.
    Decoded(Job, Loaded),
    /// A photo's original (for showing it without colour edits) finished decoding.
    Original(crate::state::OriginalJob, Loaded),
    /// The info panel's fields of a photo were read.
    Info(PathBuf, Result<Vec<photo_cruiser_core::info::Field>, String>),
    /// A grid thumbnail finished.
    Thumb(ThumbJob, Loaded),
    /// Photo sizes probed (`None`: unreadable, or the probe thread died).
    Sizes(SizeJob, Vec<Option<(u32, u32)>>),
    /// Ratings and times taken read ([`crate::state::rating_job`]).
    Ratings(crate::state::RatingJob, Vec<(i8, Option<u64>)>),
    /// The image / grid area has a new size (reported by the overlay when it draws).
    Body(iced::Size),
    /// The grid was scrolled to this vertical offset.
    GridScrolled(f32),
    /// A folder tree listing was read.
    TreeListed(photo_cruiser_core::tree::Target, Result<Vec<photo_cruiser_core::tree::Dir>, String>),
    /// The folder tree was scrolled to this vertical offset.
    TreeScrolled(f32),
    /// Mouse press/move/release over the image: source pixel (unclamped), grab tolerance
    /// in source pixels.
    Crop(MouseKind, Point, f32),
    /// The custom aspect field was edited.
    AspectInput(String),
    /// A video was opened for playing (or couldn't be).
    VideoReady(PathBuf, Result<crate::video_player::Opened, String>),
    /// The playing video shows a new frame.
    VideoFrame,
    /// Script-mode internal steps.
    Script(script::Event),
}

impl From<Action> for Message {
    fn from(a: Action) -> Self {
        Message::Action(a)
    }
}
