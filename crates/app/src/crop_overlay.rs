//! Transparent canvas stacked over the image area. It draws the crop dimming and is the
//! app's input layer: keys and mouse events become [`Message`]s here (a widget, not an
//! `event::listen` subscription, so `iced_test` can drive it). The crop state machine
//! itself is `photo_cruiser_core::crop::CropTool`, in source pixels. It also reports the
//! area's size, which the grid layout needs ([`Message::Body`]). Outside crop mode the mouse
//! zooms the photo: the wheel, a double-click (actual pixels) and dragging it around.

use crate::action::Action;
use crate::adjust_panel;
use crate::message::Message;
use crate::state::TREE_PAGE;
use iced::keyboard::key::{Code, Named, Physical};
use iced::keyboard::{self, Key};
use iced::mouse::{self, Button, Cursor, Interaction};
use iced::widget::canvas::{self, Event, Frame, Geometry, Stroke};
use iced::{Color, Rectangle, Renderer, Theme};
use photo_cruiser_core::crop::{Hit, MouseKind, hit};
use photo_cruiser_core::geom::ViewMap;
use photo_cruiser_core::zoom::{self, Zoom};
use photo_cruiser_core::{Point, Rect, Size, Tool};
use std::time::{Duration, Instant};

/// Grab distance around the selection edges, in logical window pixels.
pub const EDGE: f32 = 8.0;

/// What decides the meaning of a key.
#[derive(Clone, Copy, Debug, Default)]
pub struct Modes {
    /// The menu, the shortcuts or the About panel is open (`Esc` closes it first).
    pub menu: bool,
    pub help: bool,
    pub about: bool,
    /// The custom aspect field has the keyboard (only `Esc` is ours).
    pub input: bool,
    /// The command palette shows: its own layer takes the keys ([`crate::palette::Keys`]).
    pub palette: bool,
    pub crop: bool,
    /// A one-slider tool is open (`Enter` closes it, `Esc` cancels it).
    pub tool: bool,
    /// Its slider has a value not set yet (dragged, or stepped with a key still down).
    pub adjusting: bool,
    /// The original is held to be seen (its key's release ends it).
    pub original: bool,
    /// The grid shows (not a single photo).
    pub grid: bool,
    /// The current entry is a video (`Enter` and `Space` play it).
    pub video: bool,
    /// It plays in the photo view: `Space` and a click pause it, `Shift+←/→` seek, `M`
    /// mutes; the mouse doesn't zoom.
    pub playing: bool,
    /// The photo is zoomed in (`Esc` shows it whole first).
    pub zoomed: bool,
    /// The folder tree has the keyboard: arrows, `Enter` and `Esc` are its.
    pub tree: bool,
    /// The bucket shows: `Ctrl+\` and `Esc` (in the grid, not in full screen) close it.
    pub bucket: bool,
    pub fullscreen: bool,
}

/// What the overlay needs to know; rebuilt on every `view`.
pub struct Overlay {
    pub modes: Modes,
    /// Selection in source pixels.
    pub selection: Option<Rect>,
    /// Source size of the shown image, if any.
    pub image: Option<Size>,
    pub zoom: Zoom,
    /// The area's size as the state knows it; a different one is reported.
    pub body: Option<iced::Size>,
}

fn rect(r: Rectangle) -> Rect {
    Rect::new(r.x, r.y, r.width, r.height)
}

impl Overlay {
    fn active(&self) -> bool {
        self.modes.crop && !self.modes.grid
    }

    /// The mouse zooms: one photo shows, not being cropped.
    fn zoomable(&self) -> bool {
        !self.modes.crop && !self.modes.grid && !self.modes.playing && self.image.is_some()
    }

    /// The mouse over the photo outside crop mode: wheel, double-click, drag.
    fn zoom_mouse(
        &self,
        state: &mut OverlayState,
        event: &Event,
        bounds: Rectangle,
        cursor: Cursor,
    ) -> Option<canvas::Action<Message>> {
        let (view, img) = (Rect::with_size(Size::new(bounds.width, bounds.height)), self.image?);
        let local = |p: iced::Point| Point::new(p.x - bounds.x, p.y - bounds.y);
        let zoom = match event {
            Event::Mouse(mouse::Event::WheelScrolled { delta }) => {
                let at = local(cursor.position_over(bounds)?);
                let steps = match delta {
                    mouse::ScrollDelta::Lines { y, .. } => *y,
                    mouse::ScrollDelta::Pixels { y, .. } => *y / WHEEL_PIXELS,
                };
                // Several wheel events before the view caught up: go on from the last one.
                let from = state.wheel.filter(|(seen, _)| *seen == self.zoom).map_or(self.zoom, |(_, z)| z);
                let z = from.by(view, img, zoom::STEP.powf(steps), at);
                state.wheel = Some((self.zoom, z));
                z
            }
            Event::Mouse(mouse::Event::ButtonPressed(Button::Left)) => {
                let pos = cursor.position_over(bounds)?;
                let double = state.click.is_some_and(|(t, p)| t.elapsed() < DOUBLE && p.distance(pos) < EDGE);
                // A third press starts over.
                state.click = if double { None } else { Some((Instant::now(), pos)) };
                if !double {
                    state.drag = (!self.zoom.is_fit()).then_some((pos, self.zoom));
                    return state.drag.map(|_| canvas::Action::capture());
                }
                state.drag = None;
                self.zoom.toggle_actual(view, img, local(pos))
            }
            Event::Mouse(mouse::Event::CursorMoved { position }) => {
                let (from, z) = state.drag?;
                z.pan(view, img, position.x - from.x, position.y - from.y)
            }
            Event::Mouse(mouse::Event::ButtonReleased(Button::Left)) => {
                state.drag.take()?;
                return Some(canvas::Action::capture());
            }
            _ => return None,
        };
        let action = Action::SetZoom { scale: zoom.scale, x: zoom.x, y: zoom.y };
        Some(canvas::Action::publish(action.into()).and_capture())
    }

    fn map(&self, bounds: Rectangle) -> Option<ViewMap> {
        Some(ViewMap::new(rect(bounds), self.image?))
    }

    /// Window position → (source pixel, grab tolerance in source pixels).
    fn to_source(&self, bounds: Rectangle, pos: iced::Point) -> Option<(Point, f32)> {
        let m = self.map(bounds)?;
        Some((m.to_source(Point::new(pos.x, pos.y)), m.len_to_source(EDGE)))
    }
}

#[derive(Default)]
pub struct OverlayState {
    pressed: bool,
    last: iced::Point,
    /// Dragging the zoomed photo: where the press was and the zoom then.
    drag: Option<(iced::Point, Zoom)>,
    /// The last press, to see a double-click.
    click: Option<(Instant, iced::Point)>,
    /// The zoom shown at the last wheel event, and the one it asked for.
    wheel: Option<(Zoom, Zoom)>,
}

/// `Shift+→` / `Shift+←` move a playing video this many seconds.
pub const SEEK: f64 = 5.0;

/// Two presses closer than this in time (and [`EDGE`] in space) are a double-click.
const DOUBLE: Duration = Duration::from_millis(400);
/// Touchpad scrolling: this many pixels are one zoom step.
const WHEEL_PIXELS: f32 = 60.0;

/// Every shortcut, for the shortcuts panel. Keep in sync with [`key_message`].
pub const SHORTCUTS: &[(&str, &str)] = &[
    ("→  ←   l  h", "Next / previous photo"),
    ("↓  ↑   j  k", "Grid: row down / up; photo: next / previous; tool: slider down / up"),
    ("Alt+↓  Alt+↑", "Tool: slider down / up in fine steps (also Alt+J, Alt+K)"),
    ("Home  End   g  G", "First / last photo"),
    ("Enter", "Grid: open the photo; crop: apply; tool: done"),
    ("Enter  Space", "Video: play it (Enter while it plays: from the start)"),
    ("Space   click", "Video: pause / resume"),
    ("Shift+→  Shift+←", "Video: 5 s forward / back (a click on the bar: there)"),
    ("1", "Star on / off: a photo to keep"),
    ("Shift+X", "Reject on / off: the odd photo out, left out when the folder is exported"),
    ("Ctrl+1", "Only the starred photos / all photos, in every folder"),
    ("Ctrl+Shift+X", "Hide / show the rejected photos, in every folder"),
    ("\\", "Bucket on / off: pick photos and videos from any folders (copy them all from the menu)"),
    ("Ctrl+\\", "Show the bucket's photos and videos, or close it (also Esc)"),
    ("Ctrl+K", "Find an action by name"),
    ("Ctrl+O", "Open folder"),
    (
        "Ctrl+E",
        "Folder tree on the open folder: ↑ ↓ move, → ← expand / collapse, Enter open (the photos get the keys), Esc back to the photos",
    ),
    ("Alt+`  (Czech: Alt+;)", "Folder tree on / off"),
    ("C", "Crop on / off"),
    ("Q", "Straighten: level the horizon, corners cut off (opens at auto)"),
    ("E", "Exposure (opens at auto)"),
    ("T", "Shadows & highlights: lift shadows, pull back highlights (opens at 0.22)"),
    ("D", "Local contrast: bring out detail (opens at 125%)"),
    ("B", "Contrast: an S-curve, darker shadows, brighter highlights (opens at 1.2)"),
    ("P", "Sharpen: crisper edges and detail (opens at 0.5)"),
    ("W", "Warmth: white balance, warmer / cooler (opens at auto)"),
    ("M", "Dehaze: remove haze (opens at 0.2); video: sound off / on"),
    ("S", "Colour: more in the shadows, less in the highlights (opens at 1×)"),
    ("V", "Vignette: darker / brighter corners (opens at -0.50)"),
    ("A", "Auto levels, for documents (opens at strength 1; 2: whiter paper)"),
    ("Shift+A", "Tool: back to auto (or double-click the slider)"),
    ("0", "Tool: no change (the photo as it was)"),
    ("Shift+R  Shift+L", "Turn right / left"),
    ("Ctrl+Z  u", "Undo"),
    ("Ctrl+Shift+Z  Ctrl+Y", "Redo"),
    ("Ctrl+S", "Save now (leaving a photo saves it)"),
    ("R", "Crop: next aspect ratio (original, free, 1:1, 3:2, …)"),
    ("X", "Crop: portrait / landscape"),
    ("O  (hold)", "Show the original colours, without colour edits (crop and turn stay)"),
    ("+  -   wheel", "Zoom in / out (drag to move around)"),
    ("Shift+1   double-click", "Zoom: whole photo / actual pixels"),
    ("F  F11", "Full screen on / off"),
    ("N", "File names on / off"),
    ("I", "Info panel on / off: histogram and camera settings"),
    ("Shift+E", "Edits panel on / off: the photo's edits, in order"),
    ("Z", "Grid: small / big thumbnails / justified"),
    ("F10", "Menu: ↑ ↓ Home End to move, Enter to pick"),
    ("?  F1", "Keyboard shortcuts"),
    (
        "Esc",
        "Close menu, cancel the tool, drop the crop selection, zoom out, back to the grid, leave full screen",
    ),
];

/// `key` ignores Shift, `modified` doesn't (Shift+/ is `/` and `?`): symbols like `?` are
/// matched on `modified`. `Esc` closes the menu or panel, then leaves crop mode, then goes
/// back from the photo to the grid (in full screen too), then leaves full screen.
/// Keys matched by where they are, not by what they type: the `1` key is the one left of
/// `2` on every layout (on a Czech one it types `+`). `None`: not such a key, see
/// [`key_message`].
pub fn physical_message(physical: &Physical, mods: keyboard::Modifiers, m: Modes) -> Option<Option<Message>> {
    match physical {
        Physical::Code(Code::Digit1) => Some(if m.palette || m.input { None } else { one_key(mods, m) }),
        // Right of `]` on a US layout (also matched by what it types, see [`key_message`]).
        Physical::Code(Code::Backslash) if !mods.alt() && !mods.logo() && !mods.shift() => {
            Some((!m.palette && !m.input).then(|| bucket_key(mods, m)))
        }
        // Left of `1`: `` ` `` on a US layout, `;` on a Czech one.
        Physical::Code(Code::Backquote) if tree_key(mods) => {
            Some((!m.palette && !m.input).then(|| Action::ToggleTree.into()))
        }
        _ => None,
    }
}

/// `\`: the current photo into / out of the bucket; `Ctrl+\`: show the bucket, or close it.
fn bucket_key(mods: keyboard::Modifiers, m: Modes) -> Message {
    match mods.control() {
        true if m.bucket => Action::CloseBucket.into(),
        true => Action::ShowBucket.into(),
        false => Action::ToggleBucket.into(),
    }
}

/// `Alt` and nothing else: with the key left of `1`, the folder tree.
fn tree_key(mods: keyboard::Modifiers) -> bool {
    mods.alt() && !mods.control() && !mods.shift() && !mods.logo()
}

/// The folder tree's keys, while it has the keyboard.
fn tree_message(key: &Key, modified: &Key, mods: keyboard::Modifiers, m: Modes) -> Option<Action> {
    if mods.control() || mods.alt() || mods.logo() {
        return None;
    }
    // Vim keys by what was typed (g vs G).
    if let Key::Character(c) = modified {
        return match c.as_str() {
            "j" => Some(Action::TreeMove { rows: 1 }),
            "k" => Some(Action::TreeMove { rows: -1 }),
            "l" => Some(Action::TreeExpand),
            "h" => Some(Action::TreeCollapse),
            "g" => Some(Action::TreeFirst),
            "G" => Some(Action::TreeLast),
            _ => None,
        };
    }
    Some(match key {
        Key::Named(Named::ArrowDown) => Action::TreeMove { rows: 1 },
        Key::Named(Named::ArrowUp) => Action::TreeMove { rows: -1 },
        Key::Named(Named::PageDown) => Action::TreeMove { rows: TREE_PAGE },
        Key::Named(Named::PageUp) => Action::TreeMove { rows: -TREE_PAGE },
        Key::Named(Named::ArrowRight) => Action::TreeExpand,
        Key::Named(Named::ArrowLeft) => Action::TreeCollapse,
        Key::Named(Named::Home) => Action::TreeFirst,
        Key::Named(Named::End) => Action::TreeLast,
        Key::Named(Named::Enter | Named::Space) => Action::TreeOpen { index: None },
        // Panels first: `Esc` closes them.
        Key::Named(Named::Escape) if !m.help && !m.about => Action::LeaveTree,
        Key::Named(Named::Tab) => Action::LeaveTree,
        _ => return None,
    })
}

/// The `1` key: star (`1`), only the starred photos (`Ctrl+1`), actual pixels (`Shift+1`).
fn one_key(mods: keyboard::Modifiers, m: Modes) -> Option<Message> {
    if mods.alt() || mods.logo() {
        return None;
    }
    match (mods.control(), mods.shift()) {
        (true, false) => Some(Action::ToggleStarredOnly.into()),
        (false, true) if !m.grid && !m.crop => Some(Action::ZoomActual.into()),
        (false, false) => Some(Action::ToggleStar.into()),
        _ => None,
    }
}

pub fn key_message(key: &Key, modified: &Key, mods: keyboard::Modifiers, m: Modes) -> Option<Message> {
    let plain = !mods.control() && !mods.alt() && !mods.logo();
    let (down, up) = if m.grid { (Action::Down, Action::Up) } else { (Action::Next, Action::Prev) };
    if m.palette {
        return None;
    }
    if m.input {
        return matches!(key, Key::Named(Named::Escape)).then_some(Action::ToggleCustomAspect.into());
    }
    if m.menu && plain {
        let action = match key {
            Key::Named(Named::ArrowDown) => Some(Action::MenuNext),
            Key::Named(Named::ArrowUp) => Some(Action::MenuPrev),
            Key::Named(Named::Tab) if mods.shift() => Some(Action::MenuPrev),
            Key::Named(Named::Tab) => Some(Action::MenuNext),
            Key::Named(Named::Home) => Some(Action::MenuFocus { index: 0 }),
            // The state keeps it to the last item.
            Key::Named(Named::End) => Some(Action::MenuFocus { index: usize::MAX }),
            Key::Named(Named::Enter | Named::Space) => Some(Action::MenuActivate),
            Key::Character(c) if c == "j" => Some(Action::MenuNext),
            Key::Character(c) if c == "k" => Some(Action::MenuPrev),
            _ => None,
        };
        if let Some(action) = action {
            return Some(action.into());
        }
    }
    if m.tree
        && !m.menu
        && let Some(action) = tree_message(key, modified, mods, m)
    {
        return Some(action.into());
    }
    // `` Alt+` `` / `Alt+;`, when where the key is isn't known (tests).
    if let (true, Key::Character(c)) = (tree_key(mods), modified)
        && (c == "`" || c == ";")
    {
        return Some(Action::ToggleTree.into());
    }
    // A tool open: up / down move its slider instead of the photo, Alt in fine steps.
    // (Not Ctrl: Ctrl+K is the palette.)
    if m.tool && !m.menu && !mods.control() && !mods.logo() && !mods.shift() {
        let steps = match key {
            Key::Named(Named::ArrowUp) => Some(1),
            Key::Named(Named::ArrowDown) => Some(-1),
            Key::Character(c) if c == "k" => Some(1),
            Key::Character(c) if c == "j" => Some(-1),
            _ => None,
        };
        if let Some(steps) = steps {
            return Some(Action::StepAdjust { steps, fine: mods.alt() }.into());
        }
    }
    // The `1` key, when where it is isn't known (tests): `1`, or `!` (Shift+1 on US).
    if let Key::Character(c) = modified {
        match c.as_str() {
            "1" => return one_key(mods, m),
            "!" => return one_key(mods | keyboard::Modifiers::SHIFT, m),
            _ => {}
        }
    }
    // `\` typed, wherever it is on the layout.
    if let Key::Character(c) = modified
        && c == "\\"
        && !mods.alt()
        && !mods.logo()
    {
        return Some(bucket_key(mods, m));
    }
    // Symbols and vim keys (g vs G) by what was typed.
    if let (true, Key::Character(c)) = (plain, modified) {
        let action = match c.as_str() {
            "?" => Some(Action::ToggleHelp),
            "l" => Some(Action::Next),
            "h" => Some(Action::Prev),
            "j" => Some(down.clone()),
            "k" => Some(up.clone()),
            "g" => Some(Action::First),
            "G" => Some(Action::Last),
            "u" => Some(Action::Undo),
            "R" => Some(Action::RotateRight),
            "L" => Some(Action::RotateLeft),
            "E" => Some(Action::ToggleEditsPanel),
            "X" => Some(Action::ToggleReject),
            "A" if m.tool => Some(Action::AutoAdjust),
            "+" | "=" if !m.grid && !m.crop => Some(Action::ZoomIn),
            "-" if !m.grid && !m.crop => Some(Action::ZoomOut),
            _ => None,
        };
        if let Some(action) = action {
            return Some(action.into());
        }
    }
    Some(match key {
        Key::Named(Named::ArrowRight | Named::ArrowLeft) if m.playing && mods.shift() && plain => {
            let by = if *key == Key::Named(Named::ArrowRight) { SEEK } else { -SEEK };
            Action::Seek { by }.into()
        }
        Key::Named(Named::Space) if m.playing => Action::TogglePause.into(),
        Key::Character(c) if plain && m.playing && c.eq_ignore_ascii_case("m") => Action::ToggleMute.into(),
        Key::Named(Named::ArrowRight) => Action::Next.into(),
        Key::Named(Named::ArrowLeft) => Action::Prev.into(),
        Key::Named(Named::ArrowDown) => down.into(),
        Key::Named(Named::ArrowUp) => up.into(),
        Key::Named(Named::Home) => Action::First.into(),
        Key::Named(Named::End) => Action::Last.into(),
        Key::Named(Named::Enter | Named::Space) if m.video && !m.crop && !m.tool => {
            Action::Play { index: None }.into()
        }
        Key::Named(Named::Enter) if m.grid => Action::ShowPhoto { index: None }.into(),
        Key::Named(Named::Enter) if m.crop => Action::ApplyCrop.into(),
        Key::Named(Named::Enter) if m.tool => Action::CloseTool.into(),
        Key::Named(Named::Escape) if m.menu => Action::CloseMenu.into(),
        Key::Named(Named::Escape) if m.help => Action::ToggleHelp.into(),
        Key::Named(Named::Escape) if m.about => Action::ToggleAbout.into(),
        Key::Named(Named::Escape) if m.tool => Action::CancelTool.into(),
        Key::Named(Named::Escape) if m.crop => Action::ExitCrop.into(),
        Key::Named(Named::Escape) if m.zoomed => Action::ZoomFit.into(),
        // From a photo to the grid, in full screen too; from the grid, out of full screen,
        // then out of the bucket.
        Key::Named(Named::Escape) if m.grid && m.bucket && !m.fullscreen => Action::CloseBucket.into(),
        Key::Named(Named::Escape) if m.grid => Action::ExitFullscreen.into(),
        Key::Named(Named::Escape) => Action::ShowGrid.into(),
        Key::Named(Named::F11) => Action::ToggleFullscreen.into(),
        Key::Named(Named::F10 | Named::ContextMenu) if !m.menu => Action::MenuFocus { index: 0 }.into(),
        Key::Named(Named::F10 | Named::ContextMenu) => Action::ToggleMenu.into(),
        Key::Named(Named::F1) => Action::ToggleHelp.into(),
        Key::Character(c) if mods.control() && c.eq_ignore_ascii_case("k") => Action::TogglePalette.into(),
        Key::Character(c) if mods.control() && c.eq_ignore_ascii_case("o") => Message::OpenDialog,
        Key::Character(c) if mods.control() && c.eq_ignore_ascii_case("e") => Action::FocusTree.into(),
        Key::Character(c) if mods.control() && c.eq_ignore_ascii_case("s") => Action::Save.into(),
        Key::Character(c) if mods.control() && mods.shift() && c.eq_ignore_ascii_case("z") => {
            Action::Redo.into()
        }
        Key::Character(c) if mods.control() && c.eq_ignore_ascii_case("z") => Action::Undo.into(),
        Key::Character(c) if mods.control() && c.eq_ignore_ascii_case("y") => Action::Redo.into(),
        Key::Character(c) if mods.control() && mods.shift() && c.eq_ignore_ascii_case("x") => {
            Action::ToggleHideRejected.into()
        }
        Key::Character(c) if plain && c.eq_ignore_ascii_case("c") => Action::ToggleCrop.into(),
        // A tool's shortcut ([`adjust_panel::key`]) opens it.
        Key::Character(c)
            if plain
                && let Some(tool) =
                    Tool::ALL.into_iter().find(|t| c.eq_ignore_ascii_case(adjust_panel::key(*t))) =>
        {
            Action::OpenTool { tool }.into()
        }
        // Shift+R (turn right) is matched above, on the typed `R`.
        Key::Character(c) if plain && m.crop && c.eq_ignore_ascii_case("r") => Action::NextAspect.into(),
        // `0` typed or the key under it (Czech layout: `é`, Shift gives `0`).
        Key::Character(c) if plain && m.tool && (c == "0" || modified.as_ref() == Key::Character("0")) => {
            Action::NeutralAdjust.into()
        }
        Key::Character(c) if plain && m.crop && c.eq_ignore_ascii_case("x") => Action::SwapAspect.into(),
        Key::Character(c) if plain && c.eq_ignore_ascii_case("f") => Action::ToggleFullscreen.into(),
        Key::Character(c) if plain && c.eq_ignore_ascii_case("n") => Action::ToggleNames.into(),
        Key::Character(c) if plain && c.eq_ignore_ascii_case("i") => Action::ToggleInfoPanel.into(),
        Key::Character(c) if plain && c.eq_ignore_ascii_case("z") => Action::NextLayout.into(),
        Key::Character(c) if plain && !m.grid && !m.crop && c.eq_ignore_ascii_case("o") => {
            Action::ShowOriginal { on: true }.into()
        }
        _ => return None,
    })
}

/// A key let go: releasing `O` ends showing the original; releasing a tool's step
/// key sets the stepped value.
pub fn key_release_message(key: &Key, modified: &Key, m: Modes) -> Option<Message> {
    let original = |k: &Key| matches!(k, Key::Character(c) if c.eq_ignore_ascii_case("o"));
    let step = matches!(key, Key::Named(Named::ArrowUp | Named::ArrowDown))
        || matches!(key, Key::Character(c) if c.eq_ignore_ascii_case("j") || c.eq_ignore_ascii_case("k"));
    if m.adjusting && step {
        return Some(Action::EndAdjust.into());
    }
    (m.original && (original(key) || original(modified))).then(|| Action::ShowOriginal { on: false }.into())
}

impl canvas::Program<Message> for Overlay {
    type State = OverlayState;

    fn update(
        &self,
        state: &mut OverlayState,
        event: &Event,
        bounds: Rectangle,
        cursor: Cursor,
    ) -> Option<canvas::Action<Message>> {
        let (kind, pos) = match event {
            // Held: the key repeats, but it is already showing.
            Event::Keyboard(keyboard::Event::KeyPressed { repeat: true, .. }) if self.modes.original => {
                return None;
            }
            Event::Keyboard(keyboard::Event::KeyPressed {
                key,
                modified_key,
                physical_key,
                modifiers,
                ..
            }) => {
                let msg = physical_message(physical_key, *modifiers, self.modes)
                    .unwrap_or_else(|| key_message(key, modified_key, *modifiers, self.modes));
                return msg.map(canvas::Action::publish);
            }
            Event::Keyboard(keyboard::Event::KeyReleased { key, modified_key, .. }) => {
                return key_release_message(key, modified_key, self.modes).map(canvas::Action::publish);
            }
            // The window lost the keyboard: the release may never come.
            Event::Window(iced::window::Event::Unfocused) if self.modes.original => {
                return Some(canvas::Action::publish(Action::ShowOriginal { on: false }.into()));
            }
            Event::Window(iced::window::Event::Unfocused) if self.modes.adjusting => {
                return Some(canvas::Action::publish(Action::EndAdjust.into()));
            }
            Event::Window(iced::window::Event::RedrawRequested(_)) if self.body != Some(bounds.size()) => {
                return Some(canvas::Action::publish(Message::Body(bounds.size())));
            }
            // A click on the playing video pauses / resumes it.
            Event::Mouse(mouse::Event::ButtonPressed(Button::Left))
                if self.modes.playing && !self.modes.grid =>
            {
                cursor.position_over(bounds)?;
                return Some(canvas::Action::publish(Action::TogglePause.into()).and_capture());
            }
            _ if self.zoomable() => {
                state.pressed = false;
                return self.zoom_mouse(state, event, bounds, cursor);
            }
            _ if !self.active() => {
                (state.pressed, state.drag) = (false, None);
                return None;
            }
            Event::Mouse(mouse::Event::ButtonPressed(Button::Left)) => {
                (MouseKind::Press, cursor.position_over(bounds)?)
            }
            Event::Mouse(mouse::Event::CursorMoved { position }) if state.pressed => {
                (MouseKind::Move, *position)
            }
            Event::Mouse(mouse::Event::ButtonReleased(Button::Left)) if state.pressed => {
                (MouseKind::Release, cursor.position().unwrap_or(state.last))
            }
            _ => return None,
        };
        state.pressed = kind != MouseKind::Release;
        state.last = pos;
        let (p, tol) = self.to_source(bounds, pos)?;
        Some(canvas::Action::publish(Message::Crop(kind, p, tol)).and_capture())
    }

    fn draw(
        &self,
        _state: &OverlayState,
        renderer: &Renderer,
        _theme: &Theme,
        bounds: Rectangle,
        _cursor: Cursor,
    ) -> Vec<Geometry> {
        let (Some(sel), Some(img), true) = (self.selection, self.image, self.active()) else { return vec![] };
        let mut frame = Frame::new(renderer, bounds.size());
        let m = ViewMap::new(Rect::with_size(Size::new(bounds.width, bounds.height)), img);
        let (fit, s) = (m.fit, m.rect_to_view(sel));
        // 50% black in sRGB space (needs iced's `web-colors` feature).
        let dim = Color::from_rgba(0.0, 0.0, 0.0, 0.5);
        for (x, y, w, h) in [
            (fit.x, fit.y, fit.w, s.y - fit.y),                    // above
            (fit.x, s.bottom(), fit.w, fit.bottom() - s.bottom()), // below
            (fit.x, s.y, s.x - fit.x, s.h),                        // left
            (s.right(), s.y, fit.right() - s.right(), s.h),        // right
        ] {
            if w > 0.0 && h > 0.0 {
                frame.fill_rectangle(iced::Point::new(x, y), iced::Size::new(w, h), dim);
            }
        }
        let border = Stroke::default().with_color(Color::from_rgba(1.0, 1.0, 1.0, 0.85)).with_width(1.0);
        frame.stroke_rectangle(iced::Point::new(s.x, s.y), iced::Size::new(s.w, s.h), border);
        vec![frame.into_geometry()]
    }

    fn mouse_interaction(&self, state: &OverlayState, bounds: Rectangle, cursor: Cursor) -> Interaction {
        if self.zoomable() && !self.zoom.is_fit() && cursor.is_over(bounds) {
            return if state.drag.is_some() { Interaction::Grabbing } else { Interaction::Grab };
        }
        let Some((p, tol)) = cursor
            .position_over(bounds)
            .filter(|_| self.active())
            .and_then(|pos| self.to_source(bounds, pos))
        else {
            return Interaction::default();
        };
        let inside = self.image.is_some_and(|img| Rect::with_size(img).contains(p));
        match hit(self.selection, p, tol) {
            Hit::New if inside => Interaction::Crosshair,
            Hit::New => Interaction::default(),
            Hit::Move => Interaction::Grab,
            Hit::Resize { left, right, top, bottom } => match (left || right, top || bottom) {
                (true, false) => Interaction::ResizingHorizontally,
                (false, true) => Interaction::ResizingVertically,
                _ if (left && top) || (right && bottom) => Interaction::ResizingDiagonallyDown,
                _ => Interaction::ResizingDiagonallyUp,
            },
        }
    }
}
