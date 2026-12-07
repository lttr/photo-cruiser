# Notes: step 1 spike (2026-12-07)

Throwaway crate in `/tmp/photo-cruiser/video-spike` (iced 0.14 with the app's exact
features, `iced_video_player` 0.6.0, `gstreamer` 0.23). Run under `scripts/headless.sh`.

Clips:

- `fixtures/video/clip.mp4`: H.264, 160×120.
- `fixtures/video/portrait.MOV`: H.264, rotation 90.
- A generated 1080p30 HEVC + AAC clip, 3 s.

## Results

| Question | Answer |
|---|---|
| Builds against `iced::Renderer` (wgpu + tiny-skia fallback)? | Yes, no changes needed. |
| `Video: Send`? | Yes (compile-time assert). `Video::new` can run in a `Task`. |
| Draws under headless sway (pixman)? | Yes. wgpu gets an adapter there and the frames show in `window::screenshot`, so `just shot` can capture video. |
| Portrait rotation | **Not applied by the crate.** Its `playbin` has no `videoflip`. Our own pipeline with `videoflip video-direction=auto ! videoscale ! videoconvert ! appsink caps=NV12` through `Video::from_gst_pipeline` stands the clip upright, matching ffmpeg's poster. |
| Hardware decoding | HEVC picks `vah265dec` (VA). Audio: `avdec_aac` → `pulsesink`. 1080p30 plays in real time (3 s clip ends at 3.03 s). |
| `Video::new` time | 140–250 ms usually, **one run 2.2 s** on a tiny fixture. The crate allows up to 5 s. Must not block the UI thread. |
| Overlays over the video | A quad and static text in a later `stack` layer draw on top. |

## Real clip (Android, 2026-12-07)

`VID20260418082657.mp4`: HEVC Main, 1280×720, rotation −90, **variable frame rate**
(avg 29.2 fps), 9.7 s. Copied to `/tmp/photo-cruiser/video-spike/real.mp4`.

- **`Video::new` and `from_gst_pipeline` reject it: `Error::Framerate(0.0)`.** GStreamer
  reports a variable frame rate as `0/1` in the caps, and the crate refuses anything
  ≤ 0. The upstream main branch still has the check. The crate only stores the value
  (`framerate()`); nothing in playback uses it.
- Workaround tested: `videorate ! video/x-raw,framerate=30/1` before `videoscale` in
  our pipeline. The clip then opens in 250 ms, decodes on `vah265dec`, plays in real
  time (9.78 s for 9.75 s) and stands upright, matching ffmpeg's frame.

## Gotchas for the implementation

- **`VideoPlayer::size()` always returns `Shrink`**, even after `.width(Fill)`. In a
  `column` it collapses to native size. Wrapping it in `container(player).width(Fill).height(Fill)`
  (or a `stack` layer) makes it fill and fit correctly.
- **Sound leaves headless runs.** `pulsesink` plays on the real desktop even under
  `headless.sh`. Script mode and smoke tests must mute (`set_muted(true)`) or use
  `fakesink` for audio, or `just verify` beeps.
- Text that changes every frame was missing from `window::screenshot` in the spike, while
  static text showed. This is probably a screenshot timing quirk, not a video issue.
  Assert the overlay through `--dump-state`, not pixels.
- `on_error` hands over `&glib::Error`, so convert it to a string at once (it isn't
  `Clone`).
- The crate pins `gstreamer` 0.23. Our own pipeline code must use 0.23 too (one copy in
  the tree).
- The crate's `text-sink` (subtitles) is left out of our pipeline: subtitles are out of
  scope.

# Notes: steps 2–4 (2026-12-07)

Deviations from the spec, and why:

- `VideoProgress` carries `duration` too (the player knows it, the state doesn't), and
  `Playback` has a `ready` flag: false while the player opens, so the poster shows, the
  status says `video, starting…`, and script mode waits for it before the next step.
- Every exit goes through `State::sync_playback` (after each action, and in `App::update`
  after every message), and `Player::sync` drops the video when the state no longer wants
  it. So a stop doesn't depend on the right `Effect` coming back.
- `M` is Dehaze on photos; on a playing video it mutes (edits are off on videos anyway).
  `Shift+←/→` were plain `←/→` before; now they seek while a video plays.
- The menu's "Open in video player" shows on videos only (`menu::items`).
- `VideoPlayer` needs `.width(Fill).height(Fill)` itself *and* the `Fill` container: with
  only the container it drew at native size in the top-left corner.
- Script mode gives `playbin` a `fakesink sync=true` audio sink: no sound reaches the
  desktop, and the clock still runs in real time.
- A broken file fails in `from_gst_pipeline` with a bare state-change error; the notice
  says `GStreamer can't decode it`.
- The crate turns on iced's `image` feature (all of iced's image codecs). Unavoidable
  with this crate.

Checked headless: `portrait.MOV` and the real Android clip (`real.mp4`, HEVC VFR) play
upright, filling the view; a random-bytes `.mp4` keeps its poster with the notice.
Left for the user: sound and stopping it on leaving, in `just run`.
