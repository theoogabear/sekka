//! What the person asked: a block at the right in their focus colour, with
//! its time and Copy under it while the pointer is there.

use std::cell::Cell;
use std::ops::Range;
use std::rc::Rc;

use aizome_kit::prelude::*;
use aizome_kit::row;
use aizome_kit::widgets::layout::column as column_of;

use super::READING;
use super::conversation::ANSWER;
use crate::app::{Conversation, Msg, Tasuke};
use crate::transcript::Millis;
use crate::widgets::on_hover::on_hover;
use crate::widgets::prose::prose;

/// About how many letters fit a line of the block at its widest.
const LINE: usize = 80;
/// A longer message is cut to this many lines…
const SHOWN: usize = 12;
/// …once it has more than this many: opening one shows more than a line or two.
const LONG: usize = 16;

/// `found` is what search matched in `words` and whether each is the one it's
/// at now, whose place goes in `active_y`.
#[allow(clippy::too_many_arguments)]
pub(super) fn asked(
    app: &Tasuke,
    c: &Conversation,
    key: u64,
    words: &str,
    files: Option<Element<Msg>>,
    at: Millis,
    found: Vec<(Range<usize>, bool)>,
    active_y: Option<Rc<Cell<Option<f64>>>>,
) -> Element<Msg> {
    let mut parts: Vec<Element<Msg>> = Vec::new();
    if !words.is_empty() {
        let cut = cut(words);
        // The match search is at shows even where the message is cut.
        let sought = cut.is_some_and(|end| found.iter().any(|(r, now)| *now && r.end > end));
        let open = c.open.contains(&key);
        let (shown, kept) = match cut {
            Some(end) if !open && !sought => {
                let kept = words[..end].trim_end();
                (format!("{kept}…"), kept.len())
            }
            _ => (words.to_owned(), words.len()),
        };
        let found: Vec<_> = found
            .into_iter()
            .filter(|(r, _)| r.start < kept)
            .map(|(r, now)| (r.start..r.end.min(kept), now))
            .collect();
        let mut said = prose([(Span::new(shown), None)]).font(FontSpec::ui(ANSWER)).line_height(1.4).hug().hang();
        if let Some(slot) = active_y.filter(|_| found.iter().any(|(_, now)| *now)) {
            said = said.report_active_y(slot);
        }
        parts.push(said.highlights(found).into());
        if cut.is_some() && !sought {
            parts.push(
                button(if open { "Show less" } else { "Show more" })
                    .compact()
                    .on_press(Msg::Toggle(c.id, key))
                    .into(),
            );
        }
    }
    parts.extend(files);
    // Whose words these are shows by shape alone when scrolling.
    let said = container(column_of(parts).spacing(8.0))
        .fill(Tone::FocusWash)
        .padding([10.0, 14.0])
        .max_width((READING * 0.8).round());
    let mut line = row![].spacing(6.0).align(Align::Center);
    // A session kept by an older version may not say when.
    if at > 1 {
        line = line.push(text(app.clock().moment(at)).size(11.5).role(Role::Text3));
    }
    if !words.is_empty() {
        line = line.push(icon_button(Icon::Copy).on_press(Msg::Copy(words.to_owned())).tooltip("Copy the message"));
    }
    let line = container(line).height(26.0).align_y(Align::Center);
    container(on_hover(said, line)).align_x(Align::End).width(Fill).into()
}

/// Where a long message is cut while it's folded: about [`SHOWN`] lines in,
/// between words. None if it's short enough to show whole.
fn cut(words: &str) -> Option<usize> {
    let mut lines = 0;
    let mut end = None;
    let mut at = 0;
    for line in words.split('\n') {
        let takes = line.chars().map(columns).sum::<usize>().div_ceil(LINE).max(1);
        if end.is_none() && lines + takes > SHOWN {
            end = Some(at + fitting(line, (SHOWN - lines) * LINE));
        }
        lines += takes;
        at += line.len() + 1;
    }
    end.filter(|_| lines > LONG)
}

/// How much of `line` fits in `room` letters, to the end of a word if
/// there's one to end at.
fn fitting(line: &str, room: usize) -> usize {
    let mut used = 0;
    let end = line
        .char_indices()
        .find(|(_, ch)| {
            used += columns(*ch);
            used > room
        })
        .map_or(line.len(), |(i, _)| i);
    if end == line.len() {
        return end;
    }
    line[..end].rfind(char::is_whitespace).filter(|&i| i > 0).unwrap_or(end)
}

/// A letter's width beside a Latin one: Chinese, Japanese and Korean, and
/// emoji, take about two.
fn columns(ch: char) -> usize {
    if matches!(ch as u32, 0x1100..=0x11ff | 0x2e80..=0xd7ff | 0xf900..=0xfaff | 0xff00..=0xff60 | 0x1f300..) { 2 } else { 1 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_long_message_is_cut() {
        assert_eq!(cut("yes, do it"), None);
        let lines = |n: usize| (1..=n).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n");
        assert_eq!(cut(&lines(LONG)), None);
        let long = lines(LONG + 1);
        let shown = &long[..cut(&long).unwrap()];
        assert_eq!(shown.trim_end().lines().count(), SHOWN);
        assert!(shown.trim_end().ends_with("line 12"));
    }

    #[test]
    fn one_long_paragraph_is_cut_between_words() {
        let long = "wrapping ".repeat(400);
        let end = cut(&long).unwrap();
        assert!(end <= SHOWN * LINE && end > (SHOWN - 1) * LINE);
        assert!(long[..end].ends_with("wrapping"));
        // No spaces to end at, and letters of several bytes.
        let long = "藍".repeat(2000);
        assert_eq!(cut(&long), Some(SHOWN * LINE / 2 * "藍".len()));
    }
}
