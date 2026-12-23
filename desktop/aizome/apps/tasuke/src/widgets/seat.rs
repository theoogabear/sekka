//! Where the composer sits: in the middle of a new conversation, between
//! the greeting and the things to ask, and at the window's foot once
//! something is sent. It's the same child in both, so its caret and focus
//! outlive the move. The page says where it put it (a [`Seat`]), for the
//! panels that open from the composer, which are laid over the page.

use std::cell::Cell;
use std::rc::Rc;

use aizome_kit::Element;
use aizome_kit::layout::{Constraints, Point, Size};
use aizome_kit::widget::{LayoutCx, Widget};

/// The composer's bottom edge, from the top of the page. Made anew with
/// each view: the page fills it in, then what's laid over the page reads it.
#[derive(Clone, Default)]
pub struct Seat(Rc<Cell<f64>>);

/// The composer's height with nothing typed. The page is balanced around
/// this rather than its height now, so a growing draft grows downward.
const RESTING: f64 = 118.0;

/// How much of the spare height goes over the greeting. Under half: the
/// middle to the eye is above the true one.
const OVER: f64 = 0.42;

/// What's kept of the things to ask, to scroll, when a draft is tall.
const KEPT: f64 = 56.0;

/// `composer` at the foot, `body` filling the page over it.
pub fn docked<Msg>(header: Element<Msg>, body: Element<Msg>, composer: Element<Msg>, seat: &Seat) -> Element<Msg> {
    Element::new(Page { seat: seat.clone() }, vec![header, body, composer])
}

/// `composer` mid-page. `above` and `below` scroll: they give up their
/// height before it does.
pub fn centered<Msg>(
    header: Element<Msg>,
    above: Element<Msg>,
    composer: Element<Msg>,
    below: Element<Msg>,
    seat: &Seat,
) -> Element<Msg> {
    Element::new(Page { seat: seat.clone() }, vec![header, above, composer, below])
}

struct Page {
    seat: Seat,
}

impl Widget for Page {
    fn name(&self) -> &'static str {
        "conversation-page"
    }

    fn layout(&mut self, cx: &mut LayoutCx, bc: Constraints) -> Size {
        let or = |v: f64, other: f64| if v.is_finite() { v } else { other };
        let size = Size::new(or(bc.max.width, 900.0), or(bc.max.height, 600.0));
        let tall = |max: f64| Constraints { min: Size::new(size.width, 0.0), max: Size::new(size.width, max) };
        let exactly = |height: f64| Constraints::tight(Size::new(size.width, height));

        let top = cx.layout_child(0, tall(size.height)).height;
        cx.place_child(0, Point::ZERO);
        let composer = cx.layout_child(2, tall((size.height - top).max(0.0))).height;
        let room = (size.height - top - composer).max(0.0);

        let (start, above) = if cx.child_count() > 3 {
            let above = cx.layout_child(1, tall(f64::INFINITY)).height;
            let below = cx.layout_child(3, tall(f64::INFINITY)).height;
            let above = above.min((room - below.min(KEPT)).max(0.0));
            let spare = size.height - top - above - RESTING - below;
            let start = (spare * OVER).min(room - above - below).max(0.0).round();
            let under = top + start + above + composer;
            cx.layout_child(3, exactly((size.height - under).max(0.0)));
            cx.place_child(3, Point::new(0.0, under));
            (start, above)
        } else {
            (0.0, room)
        };
        cx.layout_child(1, exactly(above));
        cx.place_child(1, Point::new(0.0, top + start));
        cx.place_child(2, Point::new(0.0, top + start + above));
        self.seat.0.set(top + start + above + composer);
        size
    }
}

/// From the composer's bottom edge up to the top of its controls, and to
/// just under its box: where a panel's near edge goes.
const CONTROLS: f64 = 58.0;
const UNDER: f64 = 8.0;
/// The least room between a panel and the page's edges.
const EDGE: f64 = 8.0;
/// A panel is offered this much even if it then covers the composer.
const ENOUGH: f64 = 420.0;

/// `panel` opening from the composer in `seat`, on the side with more
/// room. That's the page's doing and not the panel's, so one whose height
/// changes (the model picker's) stays on its side.
pub fn beside<Msg>(panel: Element<Msg>, seat: &Seat) -> Element<Msg> {
    Element::new(Beside { seat: seat.clone() }, vec![panel])
}

struct Beside {
    seat: Seat,
}

impl Widget for Beside {
    fn name(&self) -> &'static str {
        "beside-composer"
    }

    fn layout(&mut self, cx: &mut LayoutCx, bc: Constraints) -> Size {
        let size = bc.max;
        let bottom = self.seat.0.get();
        let (over, under) = (bottom - CONTROLS, bottom - UNDER);
        let room = (over - EDGE).max(size.height - under - EDGE);
        let most = room.max(ENOUGH).min(size.height - 2.0 * EDGE).max(0.0);
        let child = Constraints { min: Size::new(size.width, 0.0), max: Size::new(size.width, most) };
        let height = cx.layout_child(0, child).height;
        let y = if over - EDGE >= size.height - under - EDGE { over - height } else { under };
        cx.place_child(0, Point::new(0.0, y.min(size.height - EDGE - height).max(EDGE)));
        size
    }
}
