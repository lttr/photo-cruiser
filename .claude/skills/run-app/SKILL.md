---
name: run-app
description: Launch and drive Photo Cruiser (the iced GUI `photo-cruiser` and the `pcr` CLI) to see a change working in the real app. Use when asked to run, start, drive, screenshot or try the app, to reproduce a GUI bug, or to see what a given folder, photo or crop looks like.
---

# Run and drive Photo Cruiser

`.cargo/config.toml` sets `PKG_CONFIG=/usr/bin/pkg-config` (needed for libheif), so plain `cargo` works.

## Hard rules

- **Never** use `wtype`, `xdotool`, `ydotool` or any other OS input injection, and **never** take a desktop screenshot. Drive the GUI only through script mode, below.
- Your own runs are headless: wrap every GUI command in `scripts/headless.sh` (`just shot` and `just verify` already do). A visible window is only for when the user asks to see the app; see "Interactive run".
- Script mode exits on its own. Kill any window you start without a script (`just run`) as soon as you've finished with it, unless the user is using it.
- Real photos are read-only inputs from outside the repo. Ask the user where to take them from, and never copy them into the repo.

## CLI (fastest; no window)

```bash
cargo build --workspace                     # target/debug/{pcr,photo-cruiser}
target/debug/pcr list fixtures --json [--probe]
target/debug/pcr info fixtures/img5.HEIC --json
target/debug/pcr render fixtures/img5.HEIC --crop 10,20,100,50 [--max-side N] -o /tmp/photo-cruiser/x.png
target/debug/pcr export <file> --edits e.json -o /tmp/photo-cruiser/x.jpg --quality 90
```

With `--json`, errors also print `{"error": {"kind", "message"}}` to stdout. Exit codes: 0 ok, 1 usage, 2 I/O or encode, 3 decode or bad edits. Look at the PNG you rendered with the Read tool.

## GUI: script mode (the way to drive the real window)

```bash
scripts/headless.sh target/debug/photo-cruiser <dir> --script steps.json --shot /tmp/photo-cruiser/<name>.png --dump-state /tmp/photo-cruiser/<name>.json [--timeout 30] [--max-side 4096] [--transition 120]
# or: just shot <script> <dir> <name>
```

`scripts/headless.sh` starts a private headless sway (1600×1000 output, own runtime dir), points the app at it with `WAYLAND_DISPLAY`, and tears it down afterwards. The window is real (real wgpu, real compositor), just not on the desktop, and the in-app screenshot is identical. It passes the app's exit code through. `PC_HEADLESS=0` makes it a no-op.

A folder opens in the grid of thumbnails (`view: "grid"`); a file opens in the photo view. It opens the real window and applies each action, waiting until the image and its neighbours have decoded (and, in the grid, the visible thumbnails) before the next step. Then it uploads the current image to the GPU and takes an in-app `window::screenshot`, writes the state JSON, and exits. Exit codes: 0 ok (rejected actions and broken images are recorded in `errors`, not as failures), 1 runtime failure, 2 bad args or script, 3 timeout.

Put scripts and outputs in `/tmp/photo-cruiser/` (`mkdir -p` it), never in the repo. A script is a JSON array of actions:

```json
[
  {"action": "open", "path": "/abs/dir/or/file.jpg"},
  {"action": "next"}, {"action": "prev"},
  {"action": "goto", "index": 3},
  {"action": "up"}, {"action": "down"},
  {"action": "show_photo"}, {"action": "show_photo", "index": 3}, {"action": "show_grid"},
  {"action": "toggle_names"}, {"action": "next_layout"}, {"action": "set_layout", "layout": "justified"},
  {"action": "toggle_crop"},
  {"action": "set_crop", "x": 40, "y": 30, "w": 200, "h": 150},
  {"action": "clear_crop"}, {"action": "exit_crop"},
  {"action": "toggle_edits_panel"}, {"action": "remove_edit", "index": 0}, {"action": "toggle_info_panel"}, {"action": "copy_info", "index": 0}, {"action": "open_info_link", "index": 0},
  {"action": "quit"}
]
```

- `goto` is 0-based. In the grid, `next`/`prev`/`goto`/`up`/`down` move the selection; `up`/`down` move by a row (the column count depends on the window width) and do nothing in the photo view.
- File names are hidden at start (status line `i / N`, no grid labels); `toggle_names` (key `N`) shows them (`name · i / N`).
- `next_layout` (key `Z`) cycles the grid: `small` → `big` (cells twice as big, thumbnails decoded again at 512 px) → `justified` (rows of photos 4 px apart at their aspect ratio, about as high as the big cells, names over the photos; every photo's size is probed first) → `small`. `set_layout` picks one. The interactive app remembers the layout and `toggle_names` in `~/.config/photo-cruiser/settings.json`; script mode always starts small, names hidden, and never writes that file.
- `show_photo` opens the current photo (or `index`); `show_grid` goes back. `toggle_crop`/`set_crop` from the grid switch to the photo view.
- `set_crop` takes source pixels (after orientation), turns crop mode on, and is clamped to the image. On a straightened photo, crop mode shows the whole straightened photo and the coordinates are in its frame (same size as the photo).
- Edits are saved when the script leaves the photo or ends, so the next run on the same folder starts from them. For a script that edits, copy the photos to a fresh folder under `/tmp/photo-cruiser/` for every run.
- While Straighten (`open_tool` `straighten`, key `Q`) is open, the image area shows the whole photo (no crop), turned in the preview; the crop comes back when it closes.
- `toggle_info_panel` (key `I`) shows a lightness histogram of what the image area shows (the grid: the selected thumbnail) and the current photo's name and up to 15 EXIF fields; for a video its name, time taken, camera, length, size, frame rate, audio, bit rate, location and file (the same as `pcr info`). `copy_info` copies field `index` to the clipboard, as a click on it does. A field with a link (Location, marked with an external-link icon) opens it instead on a click: `open_info_link` opens mapy.com on the spot via `xdg-open`. Script mode never launches the browser; it only sets the status `opened the map in the browser`. Panels are closed at every start.
- `toggle_edits_panel` (key `Shift+E`) shows the current photo's edits on the right, in stack order. `remove_edit` drops one op by its stack index (undoable).
- `zoom_in`/`zoom_out` (keys `+`/`-`, the wheel) zoom the photo view by √2 at its centre; `zoom_actual` (key `1`, double-click) toggles fit ↔ actual pixels; `zoom_fit` (`Esc` while zoomed) shows it whole. `set_zoom` takes `scale` (× fit) and the photo point `x`, `y` (0–1) to centre, clamped to the edges; a drag pans. Another photo, crop mode or turning resets it. The state's `zoom` is `{scale, x, y}`; the status line shows `zoom N%` (of actual pixels).
- Tools: `{"action": "open_tool", "tool": "sharpen"}` opens a one-slider tool (JSON tool names as in `pcr render --help`) and applies its opening value; `set_adjust` (`value`), `auto_adjust` (back to the opening value, the slider's double-click), `neutral_adjust` (no change) and `cancel_tool` (Esc) drive it. The state's `edits` (the stack), `tool` (`{tool, value, opening, dragging}`), `preview` and `dirty` show the result; `scripts/*.json` (e.g. `sharpen.json`) are working examples.
- Palette: `toggle_palette`, `{"action": "palette_query", "query": "sharp"}`, `palette_activate` (Enter on the first match). Shoot after the query to see the matching rows with their keys.
- `quit` ends the script early; the shot and state files are still written.

The state JSON has these fields: `folder`, `count`, `index` (0-based), `position` (`"i / N"`), `file`, `view` (`grid`|`photo`), `mode` (`browse`|`crop`), `fullscreen`, `menu` (menu open), `help` (shortcuts panel open), `names` (file names shown), `layout` (`small`|`big`|`justified`), `edits_panel`, `info_panel`, `info` (the info panel's fields, `"Label: value"`, while it shows), `crop` (`{x,y,w,h}` or null), `zoom` (`{scale,x,y}`, scale 1: whole photo), `title`, `status`, `loading`, `display` (`sharp`|`preview`|`previous`|`none`: what the image area shows for the current index), `errors`, `window`, `shot`, `video` (the current entry is a video), `played` (videos handed to the system's player), `playback` (the video playing in the photo view: `path`, `playing`, `position`, `duration`, `muted`, `ended`, `ready`; null otherwise).

Videos: `play` plays the current one in the photo view; script mode waits until it has its player and plays it without sound (a `fakesink`, so nothing reaches the desktop). Then `toggle_pause`, `seek` (`by` seconds), `seek_to` (`at`), `toggle_mute`; any way off it stops it. `open_in_player` would hand it to the system's player, which script mode never starts.

Read the PNG with the Read tool to see the window. Mouse drags and keyboard input can't be scripted; they're covered by the `iced_test` suite (`crates/app/src/tests.rs`), which is the place to add interaction checks.

## Interactive run (for the user)

When the user asks to open, show or launch the app for them, open a visible window on their desktop:

- `just run [dir]` for them to use (keys: → ← ↑ ↓ Enter C F/F11 N I Shift+E Esc Ctrl+O). Start it in the background and leave it open; they close it. Kill it only if they ask.
- `PC_HEADLESS=0 just shot <script> <dir> <name>` to show them a scripted state. The window closes by itself after the shot.

Never open a visible window for your own checks.

## Inputs

- `fixtures/`: 9 synthetic photos in all formats, including an EXIF-rotated JPEG and a broken file. Regenerate them with `just fixtures`.
- Real photos: ask the user where to take them from, and copy the ones you use to `/tmp/photo-cruiser/`. For local checks only.
