//! The folder tree on the left (`` Alt+` ``): the rows of [`photo_cruiser_core::tree::Tree`],
//! indented, each with an arrow to expand / collapse it. A click on a row opens its
//! folder. The open folder is bold, on an accent-tinted background; the cursor is framed
//! while the tree has the keyboard, and keys keep it in the middle of the panel. Widget ids: `tree-panel`, `tree` (its scrollable), `tree-cursor`
//! (the cursor's row), `tree-row-<i>`.

use crate::action::Action;
use crate::message::Message;
use crate::state::{State, TREE_PAD, TREE_ROW};
use crate::theme;
use iced::mouse::Cursor;
use iced::widget::canvas::{self, Frame, Geometry, Path};
use iced::widget::{button, canvas as canvas_widget, column, container, row, scrollable, space, text};
use iced::{Center, Color, Element, Fill, Point, Rectangle, Renderer, Theme};
use photo_cruiser_core::tree::Kids;

/// Width of the panel.
const WIDTH: f32 = 300.0;
/// Indent per level.
const INDENT: f32 = 16.0;
/// Side of the arrow's button.
const ARROW: f32 = 18.0;

pub fn view(s: &State) -> Element<'_, Message> {
    let rows = s.tree.rows();
    let cursor = s.tree.cursor_row(&rows).filter(|_| s.tree_focus);
    let open = s.folder.as_ref().map(|f| f.path.as_path());
    let dim = theme::dim(&Theme::Dark).color.unwrap_or(Color::WHITE);
    let items = rows.into_iter().enumerate().map(|(i, r)| {
        let is_open = open == Some(r.path.as_path());
        let arrow: Element<_> = match (&r.kids, r.expanded) {
            (Kids::None, _) => space().width(ARROW).into(),
            (Kids::Failed(_), _) => container(text("!").size(12).style(theme::dim)).center_x(ARROW).into(),
            (_, expanded) => button(
                canvas_widget(Arrow { expanded, color: if is_open { theme::on_accent() } else { dim } })
                    .width(8)
                    .height(8),
            )
            .padding((ARROW - 8.0) / 2.0)
            .style(theme::flat(false))
            .on_press(Action::TreeToggle { index: i }.into())
            .into(),
        };
        let mut name = text(r.name).size(14).wrapping(text::Wrapping::None);
        name = match &r.kids {
            _ if is_open => name.font(bold()),
            Kids::Failed(_) => name.style(theme::dim),
            _ => name,
        };
        let content = row![space().width(r.depth as f32 * INDENT), arrow, name].spacing(4).align_y(Center);
        let item = button(container(content).height(Fill).align_y(Center).clip(true))
            .padding([0, 8])
            .width(Fill)
            .height(TREE_ROW)
            .style(theme::tree_row(is_open, cursor == Some(i)))
            .on_press(Action::TreeOpen { index: Some(i) }.into());
        let id = if cursor == Some(i) { "tree-cursor".to_string() } else { format!("tree-row-{i}") };
        container(item).id(id).into()
    });
    let list: Element<_> = match s.tree.roots() {
        None => container(text("Reading…").size(13).style(theme::dim)).padding([4, 8]).into(),
        Some(_) => column(items).into(),
    };
    // Room on the right for the scrollbar.
    let list = container(list).padding(iced::Padding::from([TREE_PAD, 8.0]).right(14.0));
    let bar = scrollable::Scrollbar::new().width(6).scroller_width(6).margin(3);
    let content = scrollable(list)
        .id("tree")
        .direction(scrollable::Direction::Vertical(bar))
        .style(theme::slim_scroll)
        .on_scroll(|v| Message::TreeScrolled(v.absolute_offset().y));
    let panel = container(content.height(Fill)).width(WIDTH).height(Fill).style(theme::bar);
    let divider = container(space()).width(1).height(Fill).style(theme::divider);
    container(row![panel, divider]).id("tree-panel").into()
}

fn bold() -> iced::Font {
    iced::Font { weight: iced::font::Weight::Bold, ..theme::get().font }
}

/// A small filled triangle: right (collapsed) or down (expanded), drawn so it doesn't
/// depend on the font's glyphs.
struct Arrow {
    expanded: bool,
    color: Color,
}

impl canvas::Program<Message> for Arrow {
    type State = ();

    fn draw(&self, _: &(), renderer: &Renderer, _: &Theme, bounds: Rectangle, _: Cursor) -> Vec<Geometry> {
        let mut frame = Frame::new(renderer, bounds.size());
        let (w, h) = (bounds.width, bounds.height);
        let points = match self.expanded {
            true => [Point::new(0.0, h * 0.2), Point::new(w, h * 0.2), Point::new(w / 2.0, h * 0.9)],
            false => [Point::new(w * 0.2, 0.0), Point::new(w * 0.9, h / 2.0), Point::new(w * 0.2, h)],
        };
        let path = Path::new(|p| {
            p.move_to(points[0]);
            p.line_to(points[1]);
            p.line_to(points[2]);
            p.close();
        });
        frame.fill(&path, self.color);
        vec![frame.into_geometry()]
    }
}
