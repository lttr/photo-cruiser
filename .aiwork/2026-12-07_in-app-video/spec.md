---
status: in-progress
references:
  - https://github.com/jazzfool/iced_video_player
  - https://docs.rs/crate/iced_video_player/0.6.0/source/
  - "COSMIC's player uses the same crate: https://github.com/pop-os/cosmic-player/blob/master/Cargo.toml"
---

# Spec: play videos inside Photo Cruiser

A video plays in the photo view, in place of its poster, with sound. Today `Enter`,
`Space` or the play button hand it to the system's video player, which costs a window
switch and a close for every clip. Going through a folder of mixed photos and clips
should feel like one stream.

Out of scope, decided on purpose: editing or trimming videos, exporting anything but a
copy, a timeline with thumbnails, playback speed, subtitles, playing in the grid, a
self-contained (bundled decoder) build. The system player stays available as an action.

## Engine: `iced_video_player` 0.6 (GStreamer)

- It supports iced 0.14 (`iced ^0.14`, `iced_wgpu ^0.14`). Licence MIT OR Apache-2.0.
- GStreamer `playbin` decodes. Hardware decoding comes through the VA plugin when it is
  installed. An `appsink` hands over NV12 frames, and a wgpu primitive converts them to
  RGB on the GPU. GStreamer's clock keeps sound (PipeWire/Pulse) and picture in sync.
- Alternatives rejected:
  - FFmpeg bindings + `cpal` mean writing our own player (sync, seek, sound): weeks of
    work.
  - libmpv only renders through OpenGL, so it doesn't fit iced's wgpu.
  - Pure-Rust decoders are young (0.x) and slow.
- New system packages to build: `libgstreamer1.0-dev` and
  `libgstreamer-plugins-base1.0-dev`. To decode H.264/HEVC reliably at runtime:
  `gstreamer1.0-libav`, next to the installed good/bad/ugly/vaapi plugins.
- Posters, video info and export keep using the `ffmpeg`/`ffprobe` programs. There's no
  reason to move them.

API facts that shape the design (0.6.0 source; docs.rs failed to build its docs):

- `Video::new(&url::Url) -> Result<Video, Error>` waits up to 5 s for the stream's caps.
  `Video` is `Send` but not `Clone`.
- `Video::from_gst_pipeline(pipeline, appsink, None)` takes our own pipeline. We need it,
  because the crate's `playbin` doesn't rotate (see `notes.md`).
- `set_paused`, `seek(impl Into<Position>, accurate: bool)`, `position()`, `duration()`,
  `set_volume`, `set_muted`, `restart_stream()`, `eos()`.
- `VideoPlayer::new(&video)` is the widget, with `.content_fit`, `.on_end_of_stream(Message)`,
  `.on_new_frame(Message)` and `.on_error(Fn(&glib::Error) -> Message)`. It only produces
  messages while it is in the view tree, on redraw.
- The widget builds against our `iced::Renderer` and draws under headless sway.
- Its `size()` always reports `Shrink`, so it must sit in a `container(…).width(Fill).height(Fill)`.

## Behaviour

- **Play:** `Enter`, `Space`, the play button or a click on a video in the grid starts
  it in the photo view, in place of its poster, fitted like a photo. A clip that ends
  stops on its last frame. Pressing Play again restarts it.
- **While it plays:**
  - `Space` or a click on the picture pauses and resumes.
  - `Shift+←` and `Shift+→` seek 5 s (not accurate: keyframe, fast).
  - `M` mutes.
  - Plain `←`/`→`, `Esc` (to the grid), the folder tree and every other way off the video
    **stop** it and free the player. No confirmation, nothing to save.
- **Overlay:** at the bottom of the picture, a thin progress bar and `0:12 / 1:05`. It
  uses `video::duration_text` and shows only while the video is current. A click on the
  bar seeks there.
- **Status line:** `video, playing 0:12 / 1:05` or `video, paused`. Today's
  `video, Enter plays it` stays for a video that isn't playing.
- **System player:** `Action::OpenInPlayer` (palette and menu only, no key: "Open in video player") does
  what `Play` does today.
- **Fallback:** if GStreamer is missing, can't build the pipeline, or `on_error` fires,
  the poster stays, a notice says `can't play here: <reason>; "Open in video player" in the
  menu plays it there`, and the error goes to the log. Nothing is opened on its own.

## Where the code goes

`core` gains only `fps` in `video::Info` (from `ffprobe`), no new dependency. Playback is a GUI
concern, so `pcr` gains no dependency.

- **`crates/app/src/state.rs`: playback as plain data.**
  - Add `playback: Option<Playback>` with
    `Playback { path, playing: bool, position: f64, duration: f64, muted: bool, ended: bool }`.
  - `Action::Play` sets it up and returns `Effect::Video(VideoCmd::Start(path))`.
  - Pause, seek and mute update the fields and return `Effect::Video(VideoCmd::…)`.
  - `select()`/`leave()` and switching to the grid clear it and return `VideoCmd::Stop`.
    Every exit goes through one place, so none can leave sound playing.
  - The shell reports back through actions: `VideoProgress { position }` (rounded to
    0.1 s, so the dump doesn't churn), `VideoEnded`, `VideoFailed { reason }`.
  - `State` never touches GStreamer, so the state tests and `iced_test` exercise the whole
    flow without decoding a frame.
- **`crates/app/src/action.rs`:** `Play` keeps its name, and its doc changes to "in the
  photo view". Add `TogglePause`, `Seek { by: f64 }`, `SeekTo { at: f64 }`, `ToggleMute`,
  `OpenInPlayer`, and the three feedback actions above (serde, like all actions).
- **`crates/app/src/video_player.rs` (new): the only file that names `iced_video_player`.**
  It holds `Option<iced_video_player::Video>` together with its path, turns `VideoCmd` into
  calls on it, and builds the widget for `view.rs`. `app.rs` owns it next to `State`.
  - It builds its own pipeline: `playbin` with
    `video-sink="videoflip video-direction=auto ! videorate ! video/x-raw,framerate=N/1 ! videoscale ! videoconvert ! appsink caps=NV12"`.
  - `videoflip` stands portrait clips upright. `videorate` is needed because phones
    record a variable frame rate, which the crate rejects (`Error::Framerate(0.0)`).
    `N` is the clip's average rate rounded (30 for a 29.2 fps phone clip, 60 for a 60 fps
    one). It comes from `ffprobe`: add `fps` to `video::Info` in `core` (`avg_frame_rate`),
    with a fallback of 30.
  - `Video::new` runs in a `Task`, because it took up to 2.2 s in the spike. The result
    comes back as `Message::VideoReady(path, Result<Video>)`, and a result for a path
    that is no longer current is dropped.
  - Add `gstreamer` and `gstreamer-app` at 0.23, the versions the crate pins.
- **`crates/app/src/view.rs`:** shows the player widget instead of `zoom_image` while
  `playback` is set and the player has a video, and adds the overlay bar. Zoom is off for
  a playing video.
- **`crates/app/src/crop_overlay.rs`:** adds the keys above. Before binding them, check
  that `Shift+←/→` and `M` are free in the photo view.
- **`crates/app/src/app.rs`:** carries out `Effect::Video`, and maps `on_new_frame`,
  `on_end_of_stream` and `on_error` to the feedback actions. Unit tests build no pipeline
  (`cfg!(test)`). Script mode (`just shot`, `just verify`) builds it but **muted**,
  because `pulsesink` plays on the real desktop even under `headless.sh`.
- **`--dump-state`:** adds `playback` (path, playing, position, duration, muted, ended).

## Steps

1. ~~Spike~~: done, see `notes.md`. Everything checked works: renderer, headless
   drawing, rotation (with our own pipeline), VA hardware decoding, overlays.
   A real Android clip (HEVC, portrait, variable frame rate) plays upright with VA
   decoding once `videorate` fixes the frame rate.
2. Add the state, actions and effect, with state tests: play, pause, seek, mute, leave
   stops, end, failure keeps the poster.
3. Add `video_player.rs`, the view, the overlay and the keys.
4. Update the help (`crop_overlay` key list), the palette and menu entries, the `pcr`
   skill only if it mentions playing, and the `CLAUDE.md` layout line for `video`
   ("played in the app; the system player on request").

## Done when

- `just verify` passes. The video smoke test asserts `playback` in the state dump after
  `Play`, then after `TogglePause` and `Next`. A `just shot` of a playing
  `portrait.MOV` shows it upright. `just verify` makes no sound.
- A real portrait phone clip plays upright with sound in `just run`, and leaving it
  stops the sound immediately. The user checks this; agents don't open visible windows.
- Without GStreamer at runtime (or with a broken file), the poster and the notice show,
  and "Open in video player" (palette, menu) still opens the system player.
- `cargo tree -p photo-cruiser-core` and `-p photo-cruiser-cli` show no `gstreamer`.

## Decisions

- The system player is reachable only through the palette and the menu, with no key.
- Videos start with sound on: playing is an explicit action. `M` mutes.
