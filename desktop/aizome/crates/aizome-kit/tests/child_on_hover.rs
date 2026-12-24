//! A child drawn only while the pointer, or Tab's focus, is in its parent
//! ([`Widget::child_on_hover`]), from real rendered pixels: what's redrawn
//! as it comes and goes must match the window drawn whole.

use aizome_kit::prelude::*;
use aizome_kit::sidestep_ui::{Modifiers, NamedKey};
use aizome_kit::testing::Harness;
use aizome_kit::widget::Widget;

struct Row;

impl Widget for Row {
    fn name(&self) -> &'static str {
        "hover-row"
    }

    fn layout(&mut self, cx: &mut aizome_kit::widget::LayoutCx, bc: aizome_kit::layout::Constraints) -> Size {
        let a = cx.layout_child(0, bc.loosen());
        let b = cx.layout_child(1, bc.loosen());
        cx.place_child(0, Point::ZERO);
        cx.place_child(1, Point::new(0.0, a.height));
        Size::new(a.width.max(b.width), a.height + b.height)
    }

    fn hit(&self) -> bool {
        true
    }

    fn child_on_hover(&self) -> Option<usize> {
        Some(1)
    }
}

struct Probe;

impl Program for Probe {
    type Msg = ();
    fn info(&self) -> AppInfo {
        AppInfo::new("org.aizome.HoverProbe", "Hover Probe", "Test")
    }
    fn launched(&mut self, cx: &mut Cx<()>) {
        cx.open_window(WindowSpec::new("Hover Probe").size(300.0, 200.0));
    }
    fn update(&mut self, _: (), _: &mut Cx<()>) {}
    fn view(&self, _: WindowKey) -> Element<()> {
        let what = container(space(40.0)).width(120.0).height(40.0).fill(Tone::Sunk);
        let extra = button("Extra").on_press(()).id("extra").width(120.0).height(30.0);
        container(Element::new(Row, vec![what.into(), extra.into()])).padding(20.0).into()
    }
}

#[test]
fn it_shows_for_the_pointer_and_for_tab_and_redraws_exactly() {
    let mut h = Harness::new(Probe);
    let w = h.window();
    let pixels = |h: &mut Harness<Probe>| h.render_rgba(w, 1.0).2;
    let exact = |h: &mut Harness<Probe>| assert_eq!(h.check_frame(w).differs, 0.0, "redrawn exactly");
    let rest = pixels(&mut h);
    exact(&mut h);

    // Over the first child, then the extra one, which stays as it's reached.
    h.move_to(w, Point::new(40.0, 40.0));
    exact(&mut h);
    let over = pixels(&mut h);
    assert_ne!(over, rest, "it shows");
    h.move_to(w, Point::new(40.0, 75.0));
    exact(&mut h);
    assert_ne!(pixels(&mut h), rest, "and stays under the pointer");
    h.move_to(w, Point::new(280.0, 180.0));
    exact(&mut h);
    assert_eq!(pixels(&mut h), rest, "it goes with the pointer");
    h.move_to(w, Point::new(40.0, 40.0));
    h.leave(w);
    exact(&mut h);
    assert_eq!(pixels(&mut h), rest, "and as the pointer leaves the window");

    h.named(w, NamedKey::Tab, Modifiers::default());
    exact(&mut h);
    assert_ne!(pixels(&mut h), rest, "Tab reaches it");
}
