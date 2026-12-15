//! Layout: the folder tree (`` Alt+` ``, `Ctrl+E`, [`crate::tree_panel`]), the image area (the grid
//! of thumbnails, or one image with the crop overlay stacked over it), the info (`I`) and edits (`Shift+E`) panels right of it, then a footer with the status line and the menu button. The menu
//! opens upwards from the button, over the image. Full screen shows only the image area.
//! Widget ids used by tests: `photo` (the current photo, sharp), `preview` (its embedded
//! preview, or still the previous photo while it decodes), `message` (error / empty),
//! `grid` (the thumbnails' scrollable), `selected` (the current photo's grid cell),
//! `body` (the image area), `menu-button`, `menu`, `menu-focus` (its focused item),
//! `help` (shortcuts panel), `about`, `aspects` (the crop's aspect buttons in the footer),
//! `aspect-panel` and `aspect-input` (the custom aspect field), `apply` (the crop's
//! Apply button), `failed` (the dot on a grid cell whose save failed), `palette`,
//! `palette-input` and `palette-focus` (the command palette, its field, its focused row), `tool`,
//! `tool-slider`, `tool-auto` and `tool-neutral` (the open tool's panel in the footer, its
//! slider, its Auto and No change buttons), `original-button` (press and hold: the original),
//! `edits-panel` (the current photo's edits, right of the image area), `edit-<i>` and
//! `remove-edit-<i>` (its rows and their remove buttons), `info-panel` and `histogram` (the
//! current photo's histogram and EXIF fields), `star` (the photo view's star, top right),
//! `play` (a video's play button), `video-bar` and `video-progress` (the playing video's
//! bar at the bottom, and its progress bar).

use crate::action::Action;
use crate::adjust_panel::{Hold, Slider};
use crate::app::App;
use crate::crop_overlay::{Modes, Overlay, SHORTCUTS};
use crate::grid::LABEL;
use crate::histogram::Chart;
use crate::link_icon::LinkIcon;
use crate::menu;
use crate::message::Message;
use crate::palette;
use crate::star;
use crate::state::{Display, Mode, State, ToolPanel, View, tilde};
use crate::theme;
use crate::zoom_image::zoom_image;
use iced::alignment::Horizontal;
use iced::widget::{
    button, canvas, column, container, image, mouse_area, opaque, row, scrollable, space, stack, text,
    text_input,
};
use iced::{Center, Color, ContentFit, Element, Fill};
use photo_cruiser_core::Op;
use photo_cruiser_core::crop::Aspect;

const BG: Color = Color::from_rgb(0x11 as f32 / 255.0, 0x11 as f32 / 255.0, 0x11 as f32 / 255.0);

pub fn view(app: &App) -> Element<'_, Message> {
    let s = &app.state;
    let current = s.current();
    let content: Element<_> = match (&s.folder, current) {
        (None, _) => text("Open a folder with photos (Ctrl+O)").size(20).into(),
        (Some(_), _) if s.folder_error.is_some() => {
            text(s.folder_error.clone().unwrap_or_default()).size(20).into()
        }
        (Some(_), _) if s.filtered && s.len() == 0 => {
            text("No starred photos yet. Ctrl+1 shows all photos.").size(20).into()
        }
        (Some(_), _) if s.rejected_hidden && s.len() == 0 && !s.all.is_empty() => {
            text("Every photo here is rejected. Ctrl+Shift+X shows them.").size(20).into()
        }
        (Some(_), _) if s.bucket_view && s.len() == 0 => {
            text("The bucket is empty. \\ on a photo puts it in.").size(20).into()
        }
        (Some(f), _) if f.is_empty() => text(format!("No images in {}", tilde(&f.path))).size(20).into(),
        (Some(_), _) if s.view == View::Grid => grid(s),
        // A video playing: the player, in place of its poster (that shows while it opens).
        (Some(_), _) if let Some(player) = s.playback.as_ref().and_then(|p| app.player.view(p)) => player,
        (Some(_), Some(Err(e))) => column![
            text(format!("Can't show {}", s.current_name().unwrap_or("this photo"))).size(20),
            text(e.clone()).size(15).color(Color::from_rgb(0.6, 0.6, 0.6)),
        ]
        .spacing(8)
        .align_x(Center)
        .into(),
        (Some(_), _) => match &s.shown {
            Some(shown) => {
                let drawn = s.shown_handle().unwrap_or(&shown.handle);
                let img = |h: &image::Handle, opacity: f32| -> Element<'_, Message> {
                    if !s.zoom.is_fit() {
                        return zoom_image(h.clone(), s.zoom, opacity).into();
                    }
                    image(h.clone())
                        .content_fit(ContentFit::Contain)
                        .width(Fill)
                        .height(Fill)
                        .opacity(opacity)
                        .into()
                };
                // Underneath: the image the main one replaced, until that is uploaded.
                let mut layers = stack![];
                if let Some(under) = s.underlay() {
                    layers = layers.push(img(under, 1.0));
                }
                layers = match (&s.preview, s.fade_progress()) {
                    // The open tool's live preview.
                    (Some(p), _) if p.index == s.index => layers.push(img(&p.handle, 1.0)),
                    (_, Some((Some(from), t))) => layers.push(img(from, 1.0 - t)).push(img(drawn, t)),
                    (_, Some((None, t))) => layers.push(img(drawn, t)),
                    _ => layers.push(img(drawn, 1.0)),
                };
                // Held: the original over it all (the edited image stays drawn, so it is
                // still on the GPU when let go).
                if let Some(original) = s.original_handle() {
                    layers = layers.push(img(original, 1.0));
                }
                layers.into()
            }
            // First image of a folder still decoding: nothing to show yet.
            None => space().into(),
        },
    };
    let id = match s.display() {
        _ if s.view == View::Grid => "grid-area",
        Display::Sharp => "photo",
        Display::Preview | Display::Previous => "preview",
        Display::None => "message",
    };
    // The overlay is always present: it also handles the keyboard shortcuts.
    let grid = s.view == View::Grid;
    let overlay = canvas(Overlay {
        modes: Modes {
            menu: s.menu,
            help: s.help,
            about: s.about,
            input: s.aspect_input.is_some(),
            palette: s.palette.is_some(),
            crop: s.mode == Mode::Crop,
            tool: s.tool.is_some(),
            adjusting: s.tool.as_ref().is_some_and(|p| p.drag.is_some()),
            original: s.original,
            grid,
            video: s.is_video(),
            playing: s.playback.is_some(),
            zoomed: !s.zoom.is_fit(),
            tree: s.tree_panel && s.tree_focus,
            bucket: s.bucket_view,
            fullscreen: s.fullscreen,
        },
        selection: s.crop.selection,
        image: s.picture().map(|p| p.source_size()),
        zoom: s.zoom,
        body: s.body,
    })
    .width(Fill)
    .height(Fill);
    let bg = if s.fullscreen { Color::BLACK } else { BG };
    let content = container(content).center(Fill).id(id);
    // The photo's star or reject mark, top right (in full screen too).
    let shown = !grid && s.current().is_some_and(|r| r.is_ok());
    let mark = match (s.star(), s.rejected()) {
        (Some(true), _) => Some((star::star(24), "star")),
        (_, Some(true)) => Some((star::rejected(24), "rejected")),
        _ => None,
    };
    let content: Element<_> = match mark.filter(|_| shown) {
        Some((mark, id)) => {
            let badge = container(mark).padding(14).width(Fill).align_right(Fill);
            stack![content, container(badge).id(id)].into()
        }
        None => content.into(),
    };
    // In the bucket: its mark, top left.
    let content: Element<_> = match shown && s.in_bucket() {
        true => {
            let badge = container(star::bucket(24)).padding(14).width(Fill).align_left(Fill);
            stack![content, container(badge).id("bucket")].into()
        }
        false => content,
    };
    // In the grid the overlay goes underneath: it only needs the keys, the cells the mouse.
    let mut layers = if grid { stack![overlay, content] } else { stack![content, overlay] };
    // A video playing: its progress bar and time at the bottom, above the overlay so that
    // the bar gets the click.
    if let Some(p) = s.playback.as_ref().filter(|_| !grid) {
        layers = layers.push(crate::video_player::bar(p));
    }
    // A video not playing: a play button over its poster (or over the error, if it has
    // none), above the overlay so that it gets the click.
    if !grid && s.is_video() && s.playback.as_ref().is_none_or(|p| p.ended) {
        let play = button(star::play(96))
            .padding(0)
            .style(|_, _| button::Style::default())
            .on_press(Action::Play { index: None }.into());
        layers = layers.push(container(container(play).id("play")).center(Fill));
    }
    let body_area = container(layers)
        .id("body")
        .style(move |_| container::Style::default().background(bg).color(Color::WHITE));
    let mut footer = row![text(s.status()).size(13).width(Fill)].align_y(Center);
    if s.mode == Mode::Crop && !grid {
        footer = footer.push(aspects(s));
        let apply = button(text("Apply").size(13))
            .padding([3, 10])
            .style(theme::flat(true))
            .on_press_maybe(s.crop.selection.map(|_| Action::ApplyCrop.into()));
        footer = footer.push(container(apply).padding([0, 8]).id("apply"));
    }
    // Press and hold to see the photo without its edits.
    if !grid && s.mode == Mode::Browse && (s.tool.is_some() || !s.stack().is_empty()) {
        let label = container(text("Original").size(13)).padding([3, 10]).style(theme::held(s.original));
        let hold = stack![label, canvas(Hold).width(Fill).height(Fill)];
        footer = footer.push(container(hold).padding([0, 8]).id("original-button"));
    }
    if let (Some(p), false) = (&s.tool, grid) {
        footer = footer.push(tool_panel(s, p));
    }
    let footer = footer.push(
        container(
            button(hamburger())
                .padding([7, 8])
                .style(theme::flat(s.menu))
                .on_press(Action::ToggleMenu.into()),
        )
        .id("menu-button"),
    );
    let mut body = row![];
    if s.tree_panel {
        body = body.push(crate::tree_panel::view(s));
    }
    let mut body = body.push(body_area);
    if s.edits_panel {
        body = body.push(edits_panel(s));
    }
    if s.info_panel {
        body = body.push(info_panel(s));
    }
    // Full screen keeps what is switched on (the panels) and the footer while it holds a
    // tool or the crop's controls; otherwise the photo fills the screen.
    let footer_shown = !s.fullscreen || (!grid && (s.tool.is_some() || s.mode == Mode::Crop));
    let mut main = column![body];
    if footer_shown {
        main = main.push(
            container(footer).padding(iced::Padding::from([2, 4]).left(12)).width(Fill).style(theme::bar),
        );
    }
    if let Some(p) = &s.palette {
        return stack![main, command_palette(s, p)].into();
    }
    if s.help {
        let rows = SHORTCUTS.iter().map(|(keys, what)| {
            row![text(*keys).width(150).style(theme::dim), text(*what)].spacing(16).into()
        });
        let panel =
            container(column![text("Keyboard shortcuts").size(18), column(rows).spacing(8)].spacing(16))
                .padding(24)
                .style(theme::menu)
                .id("help");
        let layer = container(opaque(panel)).center(Fill);
        return stack![main, mouse_area(layer).on_press(Action::ToggleHelp.into())].into();
    }
    if s.about {
        let panel = container(
            column![
                image(app.icon.clone()).width(96).height(96),
                text("Photo Cruiser").size(22),
                text(format!("Version {}", env!("CARGO_PKG_VERSION"))).style(theme::dim),
                text("Fast photo browser and editor"),
            ]
            .spacing(8)
            .align_x(Center),
        )
        .padding([24, 40])
        .style(theme::menu)
        .id("about");
        let layer = container(opaque(panel)).center(Fill);
        return stack![main, mouse_area(layer).on_press(Action::ToggleAbout.into())].into();
    }
    if let Some(input) = &s.aspect_input {
        let parsed = input.parse::<Aspect>().ok().filter(|a| *a != Aspect::Original);
        let field = text_input("e.g. 7:5 or 2.35", input)
            .id("aspect-input")
            .on_input(Message::AspectInput)
            .on_submit_maybe(parsed.map(|aspect| Action::SetAspect { aspect }.into()))
            .width(180);
        let hint = match parsed {
            _ if input.trim().is_empty() => "Width:height, Enter to use it",
            Some(_) => "Enter to use it",
            None => "Not a ratio: try 7:5 or 2.35",
        };
        let panel = container(
            column![text("Custom aspect ratio").size(18), field, text(hint).size(12).style(theme::dim)]
                .spacing(12),
        )
        .padding(24)
        .style(theme::menu)
        .id("aspect-panel");
        let layer = container(opaque(panel)).center(Fill);
        return stack![main, mouse_area(layer).on_press(Action::ToggleCustomAspect.into())].into();
    }
    if !s.menu {
        return main.into();
    }

    let item = |i: usize, item: menu::Item| -> Element<'_, Message> {
        let content = row![text(item.label(s)).width(Fill), text(item.keys(s)).size(12).style(theme::dim)]
            .spacing(24)
            .align_y(Center);
        let focused = s.menu_focus == Some(i);
        let button = button(content)
            .padding([6, 12])
            .width(Fill)
            .style(theme::flat(focused))
            .on_press(item.message(s));
        let item = container(mouse_area(button).on_enter(Action::MenuFocus { index: i }.into()));
        if focused { item.id("menu-focus").into() } else { item.into() }
    };
    let menu =
        container(column(menu::items(s).into_iter().enumerate().map(|(i, it)| item(i, it))).width(220))
            .padding(4)
            .style(theme::menu)
            .id("menu");
    // A click anywhere outside the menu closes it (and goes no further).
    let layer = container(opaque(menu)).align_right(Fill).align_bottom(Fill).padding([42, 6]);
    stack![main, mouse_area(layer).on_press(Action::CloseMenu.into())].into()
}

/// The palette's layer: the field and the rows matching it, near the top of the window;
/// a click outside closes it. The [`palette::Keys`] layer on top takes its keys.
fn command_palette<'a>(s: &'a State, p: &'a palette::Palette) -> Element<'a, Message> {
    let field = text_input("Type an action", &p.query)
        .id("palette-input")
        .on_input(|query| Action::PaletteQuery { query }.into())
        .padding([6, 10]);
    let items = palette::filtered(s);
    let total = items.len();
    let rows = items.into_iter().enumerate().skip(p.top).take(palette::VISIBLE).map(|(i, c)| {
        let content = row![text(c.label).width(Fill), text(c.keys).size(12).style(theme::dim)]
            .spacing(24)
            .align_y(Center);
        let focused = i == p.focus;
        let button =
            button(content).padding([6, 12]).width(Fill).style(theme::flat(focused)).on_press(c.message);
        let row = container(mouse_area(button).on_enter(Action::PaletteFocus { index: i }.into()));
        if focused { row.id("palette-focus").into() } else { row.into() }
    });
    let mut list = column(rows);
    if total == 0 {
        list = list.push(container(text("No matching action").style(theme::dim)).padding([6, 12]));
    }
    let hidden = total.saturating_sub(p.top + palette::VISIBLE);
    if hidden > 0 {
        list =
            list.push(container(text(format!("{hidden} more")).size(12).style(theme::dim)).padding([4, 12]));
    }
    let panel =
        container(column![field, list].spacing(4).width(440)).padding(6).style(theme::menu).id("palette");
    let layer = container(opaque(panel)).align_x(Center).width(Fill).height(Fill).padding([80, 0]);
    let keys = canvas(palette::Keys).width(Fill).height(Fill);
    stack![mouse_area(layer).on_press(Action::ClosePalette.into()), keys].into()
}

/// Every photo of the folder as a thumbnail, in the rows of [`State::grid`], the current
/// one highlighted. A click opens the photo. Square cells frame the thumbnail with padding
/// (the selection shows there) and put the name under it; unpadded (justified) cells
/// fill with the photo and draw the selection and the name over it.
fn grid<'a>(s: &'a State) -> Element<'a, Message> {
    let Some(folder) = &s.folder else { return space().into() };
    let g = s.grid();
    let m = g.margins;
    let below = s.layout.label_below();
    let label = if s.names && below { LABEL } else { 0.0 };
    let cell = |i: usize, w: f32, h: f32| -> Element<'a, Message> {
        let (image_w, image_h) = (w - 2.0 * m.cell, h - 2.0 * m.cell - label);
        let fit = if below { ContentFit::Contain } else { ContentFit::Cover };
        let thumb: Element<_> = match s.thumbs.get(i) {
            // A rejected photo is dimmed.
            Some(Ok(p)) => image(p.handle.clone())
                .content_fit(fit)
                .opacity(if s.rejected_at(i) { 0.35 } else { 1.0 })
                .width(Fill)
                .height(Fill)
                .into(),
            // The name too when names are hidden: it is the only clue which file this is.
            Some(Err(e)) => {
                let mut c = column![].spacing(4).align_x(Center).padding(8);
                if !s.names {
                    c = c.push(text(folder.entries[i].name.as_str()).size(13).align_x(Horizontal::Center));
                }
                c.push(text(e.as_str()).size(11).style(theme::dim).align_x(Horizontal::Center)).into()
            }
            None => space().into(),
        };
        let selected = i == s.index;
        let name = || text(folder.entries[i].name.as_str()).size(12).wrapping(text::Wrapping::None);
        let thumb = container(thumb).center_x(image_w).center_y(image_h);
        let content: Element<_> = if below {
            let mut content = column![thumb];
            if s.names {
                content = content
                    .push(container(name()).center_x(image_w).height(LABEL).align_bottom(LABEL).clip(true));
            }
            content.into()
        } else {
            let mut layers = stack![thumb];
            if s.names {
                let strip = container(name()).padding([2, 6]).width(Fill).clip(true).style(theme::scrim);
                layers = layers.push(container(strip).height(Fill).align_bottom(Fill));
            }
            if selected {
                layers = layers.push(container(space()).width(Fill).height(Fill).style(theme::frame));
            }
            layers.into()
        };
        // The star, or the mark of a rejected photo.
        let starred = s.starred(i);
        let content: Element<_> = match starred || s.rejected_at(i) {
            true => {
                // On the picture's top right corner (a square cell shows it whole, with bars).
                let (dx, dy) = match s.thumbs.get(i) {
                    Some(Ok(p)) if below => {
                        let (w, h) = (p.source.0.max(1) as f32, p.source.1.max(1) as f32);
                        let k = (image_w / w).min(image_h / h);
                        ((image_w - w * k) / 2.0, (image_h - h * k) / 2.0)
                    }
                    _ => (0.0, 0.0),
                };
                let side = if s.layout == crate::grid::Layout::Small { 18 } else { 22 };
                let mark = if starred { star::star(side) } else { star::rejected(side) };
                let badge = container(mark)
                    .padding(iced::Padding { top: dy + 5.0, right: dx + 5.0, bottom: 0.0, left: 0.0 })
                    .width(image_w)
                    .height(image_h)
                    .align_right(image_w)
                    .align_top(image_h);
                stack![content, badge].into()
            }
            false => content,
        };
        // In the bucket: its mark on the picture's top left corner.
        let content: Element<_> = match s.in_bucket_at(i) {
            true => {
                let (dx, dy) = match s.thumbs.get(i) {
                    Some(Ok(p)) if below => {
                        let (w, h) = (p.source.0.max(1) as f32, p.source.1.max(1) as f32);
                        let k = (image_w / w).min(image_h / h);
                        ((image_w - w * k) / 2.0, (image_h - h * k) / 2.0)
                    }
                    _ => (0.0, 0.0),
                };
                let side = if s.layout == crate::grid::Layout::Small { 18 } else { 22 };
                let badge = container(star::bucket(side))
                    .padding(iced::Padding { top: dy + 5.0, left: dx + 5.0, bottom: 0.0, right: 0.0 })
                    .width(image_w)
                    .height(image_h)
                    .align_left(image_w)
                    .align_top(image_h);
                stack![content, badge].into()
            }
            false => content,
        };
        // A video: the play button in the middle of its picture.
        let video = s.is_video_at(i);
        let content: Element<_> = match video {
            true => {
                let side = if s.layout == crate::grid::Layout::Small { 36 } else { 48 };
                stack![content, container(star::play(side)).center_x(image_w).center_y(image_h)].into()
            }
            false => content,
        };
        let failed = s.save_failed.contains_key(&folder.entries[i].path);
        let content: Element<_> = match failed {
            true => {
                let dot = container(space()).width(12).height(12).style(theme::failed).id("failed");
                stack![content, container(dot).padding(6).width(Fill).align_right(Fill)].into()
            }
            false => content,
        };
        let cell =
            button(content).padding(m.cell).width(w).height(h).style(theme::cell(selected, below)).on_press(
                match video {
                    true => Action::Play { index: Some(i) }.into(),
                    false => Action::ShowPhoto { index: Some(i) }.into(),
                },
            );
        let cell = container(cell);
        if selected { cell.id("selected").into() } else { cell.into() }
    };
    let rows = g
        .rows
        .into_iter()
        .map(|r| row(r.items.zip(r.widths).map(|(i, w)| cell(i, w, r.h))).spacing(m.gap).into());
    // Square cells are centred; justified rows start on the left (the scrollbar's on the right).
    let side = if below { Horizontal::Center } else { Horizontal::Left };
    scrollable(container(column(rows).spacing(m.gap)).padding(m.pad).width(Fill).align_x(side))
        .id("grid")
        .on_scroll(|v| Message::GridScrolled(v.absolute_offset().y))
        .width(Fill)
        .height(Fill)
        .into()
}

/// The crop's aspect choices: the presets, a custom ratio, and portrait / landscape
/// (for a fixed, non-square ratio).
fn aspects(s: &State) -> Element<'_, Message> {
    let current = s.crop.aspect;
    let choice = |label: String, active: bool, message: Message| -> Element<'_, Message> {
        button(text(label).size(13)).padding([3, 8]).style(theme::flat(active)).on_press(message).into()
    };
    let mut buttons: Vec<_> = Aspect::PRESETS
        .into_iter()
        .map(|a| {
            let label = match a {
                Aspect::Original => "Original".into(),
                Aspect::Free => "Free".into(),
                _ => a.to_string(),
            };
            choice(label, a == current, Action::SetAspect { aspect: a }.into())
        })
        .collect();
    let custom = if current.is_preset() { "Custom…".into() } else { format!("{current}…") };
    buttons.push(choice(custom, !current.is_preset(), Action::ToggleCustomAspect.into()));
    if let Some(r) = s.crop_ratio().filter(|r| (r - 1.0).abs() > 1e-3) {
        let label = if r > 1.0 { "Landscape" } else { "Portrait" };
        buttons.push(text("·").style(theme::dim).into());
        buttons.push(choice(label.into(), false, Action::SwapAspect.into()));
    }
    container(row(buttons).spacing(2).align_y(Center)).padding([0, 8]).id("aspects").into()
}

/// The open tool: its name, slider, value and a Done button.
fn tool_panel<'a>(s: &'a State, p: &'a ToolPanel) -> Element<'a, Message> {
    let value = p.value(&s.stack());
    let slider: Element<_> = match p.opening {
        Some(opening) => {
            let slider = canvas(Slider { tool: p.tool, value, opening: Some(opening) }).width(260).height(24);
            container(slider).id("tool-slider").into()
        }
        None => text("loading…").size(13).style(theme::dim).width(260).into(),
    };
    let done = button(text("Done").size(13))
        .padding([3, 10])
        .style(theme::flat(true))
        .on_press(Action::CloseTool.into());
    // The two resets, each greyed out while the slider is already there.
    let reset = |label: &'static str, to: Option<f32>, action: Action, id: &'static str| {
        let b = button(text(label).size(13))
            .padding([3, 8])
            .style(theme::flat(false))
            .on_press_maybe(to.filter(|v| *v != value).map(|_| action.into()));
        container(b).id(id)
    };
    let auto = reset("Auto", p.opening, Action::AutoAdjust, "tool-auto");
    let neutral =
        reset("No change", p.opening.map(|_| p.tool.neutral()), Action::NeutralAdjust, "tool-neutral");
    let content = row![
        text(p.tool.label()).size(13),
        slider,
        text(p.tool.format(value)).size(13).width(64),
        row![auto, neutral].spacing(2),
        done,
    ]
    .spacing(10)
    .align_y(Center);
    container(content).padding([0, 8]).id("tool").into()
}

/// The current photo's edits in the order they apply. A click on a row opens what made
/// it (the crop, the tool); `×` removes it. Under them, whether the file has them.
fn edits_panel(s: &State) -> Element<'_, Message> {
    let stack = s.stack();
    let open = s.tool.as_ref().map(|p| p.tool);
    let rows = stack.ops.iter().enumerate().map(|(i, op)| {
        let (open_it, active) = match op {
            Op::Crop(_) => (Some(Action::ToggleCrop), s.mode == Mode::Crop),
            Op::Rotate { .. } => (None, false),
            Op::Adjust { tool, .. } => (Some(Action::OpenTool { tool: *tool }), open == Some(*tool)),
        };
        let content = column![text(op.label()).size(13), text(op.detail()).size(12).style(theme::dim)];
        // Nothing to open (a turn): not a button, which would look disabled.
        let item: Element<_> = match open_it {
            Some(action) => button(content)
                .padding([4, 8])
                .width(Fill)
                .style(theme::flat(active))
                .on_press(action.into())
                .into(),
            None => container(content).padding([4, 8]).width(Fill).into(),
        };
        let remove = button(text("×").size(15))
            .padding([2, 8])
            .style(theme::flat(false))
            .on_press(Action::RemoveEdit { index: i }.into());
        let remove = container(remove).id(format!("remove-edit-{i}"));
        container(row![item, remove].align_y(Center)).id(format!("edit-{i}")).into()
    });
    let mut list = column(rows).spacing(2);
    if stack.is_empty() {
        list = list.push(container(text("No edits").size(13).style(theme::dim)).padding([4, 8]));
    }
    let saved = s.current_path().and_then(|p| s.edits.get(p)).and_then(|p| p.edits.saved.as_ref());
    let state = match (s.dirty(), saved) {
        _ if s.current_path().is_none() => None,
        (true, _) => Some("Not saved to the file yet"),
        (false, Some(_)) => Some("Saved to the file"),
        (false, None) => None,
    };
    let mut notes = column![].spacing(4);
    if let Some(state) = state {
        notes = notes.push(text(state).size(12).style(theme::dim));
    }
    if s.backup().is_some() {
        notes = notes.push(text("Original kept in a backup").size(12).style(theme::dim));
    }
    let content = column![
        container(text("Edits").size(15)).padding([0, 8]),
        scrollable(list).height(Fill),
        container(notes).padding([0, 8]),
    ]
    .spacing(8);
    container(content).padding([12, 6]).width(240).height(Fill).style(theme::bar).id("edits-panel").into()
}

/// The lightness histogram of what shows, then the current photo's main EXIF fields.
fn info_panel(s: &State) -> Element<'_, Message> {
    let chart = canvas(Chart(s.histogram().map(|h| h.heights()))).width(Fill).height(90);
    let note = |t: &str| container(text(t.to_string()).size(12).style(theme::dim)).padding([0, 8]).into();
    let fields: Element<_> = match s.current_info() {
        _ if s.current_path().is_none() => note("No photo"),
        None => note("Reading…"),
        Some(Err(e)) => note(e),
        Some(Ok(fields)) => {
            // A click copies the value (iced text can't be selected), or opens its link
            // (Location: the map), marked by the icon.
            let rows = fields.iter().enumerate().map(|(i, f)| {
                let mut content = row![
                    text(f.label).size(12).width(92).style(theme::dim),
                    text(f.value.as_str()).size(12).width(Fill),
                ]
                .spacing(8)
                .align_y(Center);
                if f.link.is_some() {
                    let tint = theme::dim(&iced::Theme::Dark).color.unwrap_or(Color::WHITE);
                    content = content.push(canvas(LinkIcon(tint)).width(12).height(12));
                }
                let action = match f.link {
                    Some(_) => Action::OpenInfoLink { index: i },
                    None => Action::CopyInfo { index: i },
                };
                let copy = button(content)
                    .padding([3, 8])
                    .width(Fill)
                    .style(theme::flat(false))
                    .on_press(action.into());
                container(copy).id(format!("info-{i}")).into()
            });
            column(rows).into()
        }
    };
    let content = column![
        container(text("Info").size(15)).padding([0, 8]),
        container(chart).padding([0, 8]).id("histogram"),
        scrollable(fields).height(Fill),
    ]
    .spacing(10);
    container(content).padding([12, 6]).width(320).height(Fill).style(theme::bar).id("info-panel").into()
}

/// Three bars: the menu icon (drawn, so it doesn't depend on the font's glyphs).
fn hamburger<'a>() -> Element<'a, Message> {
    let bar = || container(space()).width(14).height(2).style(theme::icon);
    column![bar(), bar(), bar()].spacing(3).into()
}
