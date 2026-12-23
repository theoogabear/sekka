//! Flow layout: places children left-to-right and wraps to the next line when
//! the available width would be exceeded.

use aizome_kit::Element;
use aizome_kit::layout::{Constraints, Point, Size};
use aizome_kit::widget::{LayoutCx, Widget};

/// Flow `children` across rows, separated by `h_gap` horizontally and `v_gap`
/// vertically.
pub fn wrap<Msg>(children: Vec<Element<Msg>>, h_gap: f64, v_gap: f64) -> Element<Msg> {
    Element::new(Wrap { h_gap, v_gap }, children)
}

struct Wrap {
    h_gap: f64,
    v_gap: f64,
}

impl Widget for Wrap {
    fn name(&self) -> &'static str {
        "wrap"
    }

    fn layout(&mut self, cx: &mut LayoutCx, bc: Constraints) -> Size {
        let count = cx.child_count();
        if count == 0 {
            return bc.constrain(Size::ZERO);
        }
        let max_w = if bc.max.width.is_finite() { bc.max.width } else { f64::INFINITY };
        let child_bc = Constraints { min: Size::ZERO, max: Size::new(max_w, f64::INFINITY) };

        let mut rows: Vec<(f64, Vec<(usize, f64, Size)>)> = Vec::new();
        let mut cur_row: Vec<(usize, f64, Size)> = Vec::new();
        let mut x = 0.0;
        let mut row_h: f64 = 0.0;
        let mut used_w: f64 = 0.0;

        for i in 0..count {
            let sz = cx.layout_child(i, child_bc);
            if !cur_row.is_empty() && x + sz.width > max_w + 0.5 {
                used_w = used_w.max((x - self.h_gap).max(0.0));
                rows.push((row_h, std::mem::take(&mut cur_row)));
                x = 0.0;
                row_h = 0.0;
            }
            cur_row.push((i, x, sz));
            x += sz.width + self.h_gap;
            row_h = row_h.max(sz.height);
        }
        if !cur_row.is_empty() {
            used_w = used_w.max((x - self.h_gap).max(0.0));
            rows.push((row_h, cur_row));
        }

        let mut y = 0.0;
        for (ri, (rh, items)) in rows.into_iter().enumerate() {
            if ri > 0 {
                y += self.v_gap;
            }
            for (idx, cx_x, sz) in items {
                let cy = y + ((rh - sz.height) / 2.0).round();
                cx.place_child(idx, Point::new(cx_x, cy));
            }
            y += rh;
        }

        let total_w = if bc.max.width.is_finite() { bc.max.width } else { used_w };
        bc.constrain(Size::new(total_w, y))
    }
}
