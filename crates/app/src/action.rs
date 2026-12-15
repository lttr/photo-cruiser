//! The single entry point for behaviour. Keyboard, menu items, scripts and tests
//! all produce [`Action`]s; [`crate::state::State::apply`] interprets them.
//!
//! JSON form (internally tagged): `{"action": "next"}`, `{"action": "goto", "index": 3}`,
//! `{"action": "set_crop", "x": 40, "y": 30, "w": 200, "h": 150}`,
//! `{"action": "open", "path": "fixtures"}`, `{"action": "show_photo", "index": 2}`,
//! `{"action": "set_aspect", "aspect": "16:9"}`, `{"action": "palette_query", "query": "crop"}`,
//! `{"action": "open_tool", "tool": "exposure"}`, `{"action": "set_adjust", "value": 0.5}`,
//! `{"action": "remove_edit", "index": 0}`, `{"action": "set_zoom", "scale": 2, "x": 0.3, "y": 0.6}`.

use crate::grid::Layout;
use photo_cruiser_core::crop::Aspect;
use photo_cruiser_core::{Rect, Tool};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Action {
    /// Open a folder (or a file: its folder, positioned on that file).
    Open {
        path: PathBuf,
    },
    Next,
    Prev,
    First,
    Last,
    /// Jump to a 0-based index. Out of range is an error (index unchanged).
    Goto {
        index: usize,
    },
    /// Grid: the photo one row up / down (`↑`/`↓`, `k`/`j`). Ignored in the photo view.
    Up,
    Down,
    /// Show one photo (`Enter` or a click in the grid): `index`, or the current one.
    ShowPhoto {
        #[serde(default)]
        index: Option<usize>,
    },
    /// Play a video in the photo view, in place of its poster, from the start: `index` (it
    /// becomes the current one), or the current one (`Enter` or `Space` on a video, a click
    /// on a video in the grid or on the photo view's play button). Playing already: from
    /// the start again. Every way off it stops it. Videos are never edited; edit actions on
    /// one only say so.
    Play {
        #[serde(default)]
        index: Option<usize>,
    },
    /// Pause / resume the playing video (`Space`, a click on it). Ended: play it again.
    TogglePause,
    /// Move the playing video `by` seconds, negative: back (`Shift+→`, `Shift+←`: 5 s). Jumps
    /// to a keyframe near it (fast, not exact).
    Seek {
        by: f64,
    },
    /// Move the playing video to `at` seconds from its start (a click on its progress bar).
    SeekTo {
        at: f64,
    },
    /// Sound off / on for the playing video (`M`). Each video starts with sound.
    ToggleMute,
    /// Play the current video in the system's video player (palette, menu).
    OpenInPlayer,
    /// The video player's reports, not for scripts: where it is (`position`, `duration` in
    /// seconds; the first one says it has the video), …
    VideoProgress {
        position: f64,
        #[serde(default)]
        duration: f64,
    },
    /// … that it played to the end, …
    VideoEnded,
    /// … or that it can't play it. The poster stays, with a notice.
    VideoFailed {
        reason: String,
    },
    /// Back to the grid of all photos (`Esc` in the photo view). Leaves crop mode.
    ShowGrid,
    /// Enter/leave crop mode (`C`). Entering shows the whole original with the applied crop
    /// selected; leaving applies the selection. From the grid: crops the current photo.
    ToggleCrop,
    /// Set the selection (a draft) in source pixels (clamped to the image); turns crop mode on.
    SetCrop(Rect),
    /// Drop the selection, stay in crop mode.
    ClearCrop,
    /// Leave crop mode, dropping the draft (`Esc`). The applied crop stays.
    ExitCrop,
    /// Apply the selection as the photo's crop and leave crop mode (`Enter`, footer
    /// "Apply"). Leaving the photo with a selection applies it too.
    ApplyCrop,
    /// Step through the current photo's edits (`Ctrl+Z`, `u`; `Ctrl+Shift+Z`, `Ctrl+Y`).
    Undo,
    Redo,
    /// Turn the current photo 90° clockwise (`Shift+R`) / counter-clockwise (`Shift+L`). In the grid
    /// it is saved at once.
    RotateRight,
    RotateLeft,
    /// Open a one-slider tool on the current photo (`Q`: straighten, `E`: exposure, `A`: auto levels, `W`: warmth, `M`: dehaze, `T`: shadows & highlights, `D`: local contrast, `B`: contrast, `S`: colour, `P`: sharpen, `V`: vignette;
    /// palette). It applies the tool's opening value (auto, for this photo) as one undoable
    /// step, once the photo is loaded. A tool already in the stack keeps its value. Closes when you leave the photo,
    /// crop or turn it. Straighten shows the whole photo while it is open; the crop
    /// comes back when it closes.
    OpenTool {
        tool: Tool,
    },
    /// Move the open tool's slider: live preview only, the stack is unchanged.
    DragAdjust {
        value: f32,
    },
    /// Set the open tool's value (slider released): one undoable step.
    SetAdjust {
        value: f32,
    },
    /// Move the open tool's slider by `steps` (negative: down) of 0.1, or 0.01 if `fine`
    /// (`k`/`↑`, `j`/`↓`; with `Alt`: fine). Like a drag: live preview only, until
    /// [`Action::EndAdjust`] (the key's release) makes it one undoable step.
    StepAdjust {
        steps: i32,
        #[serde(default)]
        fine: bool,
    },
    /// Set the value being dragged or stepped as one undoable step (the step key
    /// released). Nothing if there is none.
    EndAdjust,
    /// Back to the tool's auto value for this photo, the one it opened at (`A`, footer
    /// "Auto", palette, double-click on the slider): one undoable step.
    #[serde(alias = "reset_adjust")]
    AutoAdjust,
    /// Set the open tool to its neutral value, the photo as it was: Exposure 0 EV, Levels 0,
    /// Warmth 0, Dehaze 0, Shadows & highlights 0, Local contrast 100%, Contrast 1, Colour 0, Sharpen 0, Vignette 0, Straighten 0° (`0`, footer "No change", palette): one undoable step.
    NeutralAdjust,
    /// Show the photo's original, without any edits (uncropped, unturned), while it is held
    /// (`O` down / up, the footer's Original button). Any other action ends it.
    /// Photo view only, not in crop mode.
    ShowOriginal {
        on: bool,
    },
    /// Zoom into / out of the photo by one step, at the view's centre (`+` or `=`, `-`).
    /// Photo view only, not in crop mode. Leaving the photo, cropping or turning it shows
    /// it whole again.
    ZoomIn,
    ZoomOut,
    /// The whole photo again (`Esc` while zoomed).
    ZoomFit,
    /// Whole photo ↔ actual pixels, one photo pixel per screen pixel (`Shift+1`; double-click:
    /// at the pointer).
    ZoomActual,
    /// Zoom to `scale` × the whole photo, with the photo point (`x`, `y`, fractions of its
    /// width and height) at the view's centre, as far as the photo's edges allow (mouse
    /// wheel, drag).
    SetZoom {
        scale: f32,
        #[serde(default = "half")]
        x: f32,
        #[serde(default = "half")]
        y: f32,
    },
    /// Close the tool, keeping its value (`Enter`, footer "Done").
    CloseTool,
    /// Close the tool and drop what it did since it opened (`Esc`; undoable).
    CancelTool,
    /// Remove all edits of the current photo (menu; undoable). Saved when you leave it.
    ResetEdits,
    /// Remove the current photo's edit at `index` in its stack (the edits panel's `×`;
    /// undoable). Leaves crop mode and closes the tool.
    RemoveEdit {
        index: usize,
    },
    /// Star the current photo, or take its star away (`1`, menu). It stays current. Written at once into the photo's XMP (`xmp:Rating` 1 or 0; a `.xmp` sidecar for
    /// formats other than JPEG and WebP). Pressing it again on the photo undoes it.
    ToggleStar,
    /// Reject the current photo, or take the reject away (`Shift+X`, menu): the odd photo
    /// out of a set to keep, which exporting its folder leaves out. Written at once like the
    /// star (`xmp:Rating` -1 or 0); rejecting takes the star away. It stays current.
    ToggleReject,
    /// Show only the starred photos / all photos again (`Ctrl+1`, menu). Waits until every
    /// photo's star is read. Off whenever a folder is opened.
    ToggleStarredOnly,
    /// Leave the rejected photos out / list them again (`Ctrl+Shift+X`, menu). Waits until
    /// every photo's rating is read. Holds for every folder opened.
    ToggleHideRejected,
    /// Put the current photo or video into the bucket, or take it out (`\`, menu): a pick
    /// across folders ([`photo_cruiser_core::bucket`]), kept between runs. It stays current.
    ToggleBucket,
    /// Show the bucket's photos and videos in the grid, in place of a folder (`Ctrl+\`,
    /// menu). Browsing, starring and editing work as in a folder; one taken out of the
    /// bucket stays listed until the bucket is shown again. Opening a folder leaves it.
    ShowBucket,
    /// Leave the bucket for the folder it was shown from, on the photo or video that was
    /// current there, in the same view (`Ctrl+\` or `Esc` in the bucket, menu).
    CloseBucket,
    /// Copy every file in the bucket into the folder `to` (created if missing), after the
    /// saves queued before (menu "Copy bucket to…" asks for the folder). Byte for byte,
    /// with the file time and a star sidecar; a file already there is skipped, another of
    /// the same name gets ` (2)`. The bucket stays as it is.
    CopyBucket {
        to: PathBuf,
    },
    /// Take everything out of the bucket (menu). The files stay where they are.
    EmptyBucket,
    /// Show/hide the edits panel on the right: the current photo's edits, in order
    /// (`Shift+E`, menu). Closed at every start.
    ToggleEditsPanel,
    /// Show/hide the info panel on the right: a lightness histogram of what shows and the
    /// photo's main EXIF fields (`I`, menu). Closed at every start.
    ToggleInfoPanel,
    /// Show the folder tree on the left, or hide it (`` Alt+` ``: the key left of `1`,
    /// `Alt+;` on a Czech layout; menu). It shows the open folder; the keyboard stays with
    /// the photos. Hidden at every start.
    ToggleTree,
    /// The open folder in the folder tree, with the keyboard (`Ctrl+E`): shows the tree if
    /// it is hidden and puts its cursor on the open folder.
    FocusTree,
    /// The tree's cursor `rows` down (negative: up) (`↓`/`↑`, `j`/`k`, `PgDn`/`PgUp`).
    TreeMove {
        rows: i32,
    },
    /// The tree's cursor onto the first / last row (`Home`/`End`, `g`/`G`).
    TreeFirst,
    TreeLast,
    /// Expand the cursor's folder; expanded already: onto its first subfolder (`→`, `l`).
    TreeExpand,
    /// Collapse the cursor's folder; collapsed already: onto its parent (`←`, `h`).
    TreeCollapse,
    /// Expand / collapse the folder of row `index` (a click on its arrow).
    TreeToggle {
        index: usize,
    },
    /// Open the folder of row `index`, or of the cursor (`Enter`, `Space`, a click on the
    /// row). The tree keeps the keyboard.
    TreeOpen {
        #[serde(default)]
        index: Option<usize>,
    },
    /// The keyboard back to the photos; the tree stays (`Esc`, `Tab`).
    LeaveTree,
    /// Copy the value of the info panel's field `index` to the clipboard (a click on it).
    CopyInfo {
        index: usize,
    },
    /// Open the web link of the info panel's field `index` in the browser (a click on a
    /// field that has one: Location opens mapy.com on the spot).
    OpenInfoLink {
        index: usize,
    },
    /// Back to the original file now: `reset_edits`, then `save` (menu).
    Revert,
    /// Save the current photo now (`Ctrl+S`, menu). Leaving a photo saves it anyway.
    Save,
    /// The shape the crop keeps: `"original"` (the photo's, the default), `"free"`, `"W:H"`
    /// or a number (footer buttons). A selection is reshaped to it.
    SetAspect {
        aspect: Aspect,
    },
    /// The next preset aspect (`R` in crop mode).
    NextAspect,
    /// Turn the crop aspect portrait ↔ landscape (`X`, footer).
    SwapAspect,
    /// Show/hide the field for a custom aspect ratio (footer "Custom…"). Any other action
    /// closes it.
    ToggleCustomAspect,
    /// Full screen on/off (`F11`, `F`): hides the footer (status line and menu).
    ToggleFullscreen,
    /// Leave full screen (`Esc` outside crop mode).
    ExitFullscreen,
    /// Show/hide the menu (`F10`, footer button). Any other action closes it.
    ToggleMenu,
    /// Hide the menu (`Esc`, click outside it).
    CloseMenu,
    /// Focus this menu item (`Home`/`End`, mouse over it), opening the menu if needed
    /// (`F10`, `Menu` key: the first item).
    MenuFocus {
        index: usize,
    },
    /// Focus the next / previous menu item, wrapping around (`↓`/`↑`, `j`/`k`, `Tab`/`Shift+Tab`).
    /// Ignored while the menu is closed.
    MenuNext,
    MenuPrev,
    /// Pick the focused menu item (`Enter`, `Space`).
    MenuActivate,
    /// Show/hide the command palette (`Ctrl+K`): every action that does something now,
    /// sorted by name. Any other action closes it.
    TogglePalette,
    /// Hide the palette (`Esc`, click outside it).
    ClosePalette,
    /// The palette's search text (typing): shows only the actions whose name has every
    /// word of it, focuses the first.
    PaletteQuery {
        query: String,
    },
    /// Focus this palette row (mouse over it).
    PaletteFocus {
        index: usize,
    },
    /// Focus the next / previous palette row, wrapping around (`↓`/`↑`, `Tab`/`Shift+Tab`).
    PaletteNext,
    PalettePrev,
    /// Do the focused palette row's action (`Enter`).
    PaletteActivate,
    /// Show/hide file names in the status line and the grid (`N`, menu). Off at first start, then remembered.
    ToggleNames,
    /// Grid: the next layout, small → big thumbnails → justified (`Z`, menu). Small at first start, then remembered.
    NextLayout,
    /// Grid: this layout (`"small"`, `"big"`, `"justified"`).
    SetLayout {
        layout: Layout,
    },
    /// Show/hide the keyboard shortcuts (`?`, `F1`, menu). Any other action closes it.
    ToggleHelp,
    /// Show/hide the About panel (menu). Any other action closes it.
    ToggleAbout,
    Quit,
}

fn half() -> f32 {
    0.5
}

/// Parse a script: a JSON array of actions.
pub fn parse_script(json: &str) -> Result<Vec<Action>, serde_json::Error> {
    serde_json::from_str(json)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_format() {
        let steps = parse_script(
            r#"[{"action":"next"},{"action":"goto","index":2},{"action":"toggle_crop"},
                {"action":"set_crop","x":40,"y":30,"w":200,"h":150},{"action":"open","path":"/tmp"},
                {"action":"clear_crop"},{"action":"exit_crop"},{"action":"toggle_fullscreen"},
                {"action":"exit_fullscreen"},{"action":"prev"},{"action":"quit"},
                {"action":"toggle_menu"},{"action":"close_menu"},{"action":"toggle_help"},
                {"action":"first"},{"action":"last"},{"action":"up"},{"action":"down"},
                {"action":"show_photo"},{"action":"show_photo","index":3},{"action":"show_grid"},{"action":"toggle_names"},
                {"action":"next_layout"},{"action":"set_layout","layout":"justified"},{"action":"toggle_about"},
                {"action":"menu_focus","index":2},{"action":"menu_next"},{"action":"menu_prev"},{"action":"menu_activate"},
                {"action":"set_aspect","aspect":"16:9"},{"action":"set_aspect","aspect":"free"},{"action":"next_aspect"},
                {"action":"swap_aspect"},{"action":"toggle_custom_aspect"},{"action":"apply_crop"},
                {"action":"undo"},{"action":"redo"},{"action":"reset_edits"},{"action":"revert"},{"action":"save"},
                {"action":"toggle_palette"},{"action":"palette_query","query":"crop"},{"action":"palette_focus","index":1},
                {"action":"palette_next"},{"action":"palette_prev"},{"action":"palette_activate"},{"action":"close_palette"},
                {"action":"rotate_right"},{"action":"rotate_left"},{"action":"open_tool","tool":"exposure"},
                {"action":"drag_adjust","value":0.5},{"action":"set_adjust","value":-1},{"action":"reset_adjust"},
                {"action":"auto_adjust"},{"action":"neutral_adjust"},
                {"action":"close_tool"},{"action":"cancel_tool"},
                {"action":"step_adjust","steps":-2},{"action":"step_adjust","steps":1,"fine":true},{"action":"end_adjust"},
                {"action":"toggle_edits_panel"},{"action":"remove_edit","index":1},{"action":"toggle_info_panel"},{"action":"copy_info","index":3},
                {"action":"zoom_in"},{"action":"zoom_out"},{"action":"zoom_fit"},{"action":"zoom_actual"},
                {"action":"set_zoom","scale":2,"x":0.25,"y":0.75},{"action":"set_zoom","scale":3},
                {"action":"toggle_star"},{"action":"toggle_starred_only"},{"action":"toggle_reject"},{"action":"toggle_hide_rejected"},
                {"action":"toggle_tree"},{"action":"tree_move","rows":-1},{"action":"tree_first"},{"action":"tree_last"},
                {"action":"tree_expand"},{"action":"tree_collapse"},{"action":"tree_toggle","index":2},
                {"action":"tree_open"},{"action":"tree_open","index":1},{"action":"leave_tree"},{"action":"focus_tree"},
                {"action":"toggle_pause"},{"action":"seek","by":-5},{"action":"seek_to","at":2.5},{"action":"toggle_mute"},
                {"action":"open_in_player"},{"action":"video_progress","position":1.2,"duration":3},{"action":"video_ended"},
                {"action":"video_failed","reason":"no decoder"},{"action":"toggle_bucket"},{"action":"show_bucket"},
                {"action":"copy_bucket","to":"/tmp/out"},{"action":"empty_bucket"},{"action":"close_bucket"}]"#,
        )
        .unwrap();
        assert_eq!(steps[1], Action::Goto { index: 2 });
        assert_eq!(steps[3], Action::SetCrop(Rect::new(40.0, 30.0, 200.0, 150.0)));
        assert_eq!(steps[7], Action::ToggleFullscreen);
        assert_eq!(steps[11], Action::ToggleMenu);
        assert_eq!(steps[14], Action::First);
        assert_eq!(steps[18], Action::ShowPhoto { index: None });
        assert_eq!(steps[19], Action::ShowPhoto { index: Some(3) });
        assert_eq!(steps[21], Action::ToggleNames);
        assert_eq!(steps[22], Action::NextLayout);
        assert_eq!(steps[23], Action::SetLayout { layout: Layout::Justified });
        assert_eq!(steps[24], Action::ToggleAbout);
        assert_eq!(steps[25], Action::MenuFocus { index: 2 });
        assert_eq!(steps[28], Action::MenuActivate);
        assert_eq!(steps[29], Action::SetAspect { aspect: Aspect::Ratio { w: 16.0, h: 9.0 } });
        assert_eq!(steps[30], Action::SetAspect { aspect: Aspect::Free });
        assert_eq!(steps[33], Action::ToggleCustomAspect);
        assert_eq!(steps[34], Action::ApplyCrop);
        assert_eq!(steps[38], Action::Revert);
        assert_eq!(steps[41], Action::PaletteQuery { query: "crop".into() });
        assert_eq!(steps[45], Action::PaletteActivate);
        assert_eq!(steps[47], Action::RotateRight);
        assert_eq!(steps[49], Action::OpenTool { tool: Tool::Exposure });
        assert_eq!(steps[51], Action::SetAdjust { value: -1.0 });
        assert_eq!(steps[52], Action::AutoAdjust, "the old name still parses");
        assert_eq!((&steps[53], &steps[54]), (&Action::AutoAdjust, &Action::NeutralAdjust));
        assert_eq!(steps[57], Action::StepAdjust { steps: -2, fine: false });
        assert_eq!(steps[58], Action::StepAdjust { steps: 1, fine: true });
        assert_eq!((&steps[60], &steps[61]), (&Action::ToggleEditsPanel, &Action::RemoveEdit { index: 1 }));
        assert_eq!(steps[62], Action::ToggleInfoPanel);
        assert_eq!(steps[63], Action::CopyInfo { index: 3 });
        assert_eq!((&steps[64], &steps[67]), (&Action::ZoomIn, &Action::ZoomActual));
        assert_eq!(steps[68], Action::SetZoom { scale: 2.0, x: 0.25, y: 0.75 });
        assert_eq!(steps[69], Action::SetZoom { scale: 3.0, x: 0.5, y: 0.5 });
        assert_eq!((&steps[70], &steps[71]), (&Action::ToggleStar, &Action::ToggleStarredOnly));
        assert_eq!(steps[72], Action::ToggleReject);
        assert_eq!(steps[73], Action::ToggleHideRejected);
        assert_eq!(steps[75], Action::TreeMove { rows: -1 });
        assert_eq!(steps[80], Action::TreeToggle { index: 2 });
        assert_eq!(
            (&steps[81], &steps[82]),
            (&Action::TreeOpen { index: None }, &Action::TreeOpen { index: Some(1) })
        );
        assert_eq!(steps[84], Action::FocusTree);
        assert_eq!((&steps[85], &steps[86]), (&Action::TogglePause, &Action::Seek { by: -5.0 }));
        assert_eq!((&steps[87], &steps[89]), (&Action::SeekTo { at: 2.5 }, &Action::OpenInPlayer));
        assert_eq!(steps[90], Action::VideoProgress { position: 1.2, duration: 3.0 });
        assert_eq!(steps[92], Action::VideoFailed { reason: "no decoder".into() });
        assert_eq!((&steps[93], &steps[94]), (&Action::ToggleBucket, &Action::ShowBucket));
        assert_eq!(steps[95], Action::CopyBucket { to: "/tmp/out".into() });
        assert_eq!(steps[96], Action::EmptyBucket);
        assert_eq!(steps[97], Action::CloseBucket);
        assert_eq!(steps.len(), 98);
        let json = serde_json::to_string(&Action::SetCrop(Rect::new(1.0, 2.0, 3.0, 4.0))).unwrap();
        assert_eq!(json, r#"{"action":"set_crop","x":1.0,"y":2.0,"w":3.0,"h":4.0}"#);
        assert!(parse_script(r#"[{"action":"jump"}]"#).is_err());
        assert!(parse_script(r#"[{"action":"set_aspect","aspect":"wide"}]"#).is_err());
    }
}
