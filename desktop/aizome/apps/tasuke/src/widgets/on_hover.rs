//! Something with a line under it that shows while the pointer is over
//! either, or Tab has reached the line: a message, and what can be done
//! with it. The line keeps its room, so nothing moves.

use aizome_kit::Element;
use aizome_kit::layout::{Constraints, Point, Size};
use aizome_kit::widget::{LayoutCx, Widget};

/// `content`, and `line` under it at the right.
pub fn on_hover<Msg>(content: impl Into<Element<Msg>>, line: impl Into<Element<Msg>>) -> Element<Msg> {
    Element::new(OnHover, vec![content.into(), line.into()])
}

struct OnHover;

impl Widget for OnHover {
    fn name(&self) -> &'static str {
        "on-hover"
    }

    fn layout(&mut self, cx: &mut LayoutCx, bc: Constraints) -> Size {
        let content = cx.layout_child(0, bc.loosen());
        let line = cx.layout_child(1, bc.loosen());
        let size = bc.constrain(Size::new(content.width.max(line.width), content.height + line.height));
        cx.place_child(0, Point::new(size.width - content.width, 0.0));
        cx.place_child(1, Point::new(size.width - line.width, content.height));
        size
    }

    // So the room between the two counts as over it.
    fn hit(&self) -> bool {
        true
    }

    fn hover_paints(&self) -> bool {
        false
    }

    fn child_on_hover(&self) -> Option<usize> {
        Some(1)
    }
}
