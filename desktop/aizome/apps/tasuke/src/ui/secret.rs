//! The box above the composer where a password or key is typed for a command
//! that waits for it.

use aizome_kit::prelude::*;
use aizome_kit::row;
use aizome_kit::widgets::layout::column;

use crate::app::Msg;
use crate::secret::{SecretAsk, Typed};

pub(super) fn ask(a: &SecretAsk) -> Element<Msg> {
    let id = a.id;
    let heading = if a.sudo { "Your password, to run this as administrator" } else { "A command needs a secret" };
    let about = if a.sudo {
        "It goes to sudo. The model never sees it."
    } else {
        "This isn't a system password box: what you type goes to the command above. Don't use your computer's password."
    };
    let field = text_field(&a.typed)
        .password()
        .placeholder(if a.sudo { "Password".to_owned() } else { a.prompt.clone() })
        .on_change(move |s| Msg::SecretTyped(id, Typed(s)))
        .on_submit(Msg::SecretSend(id))
        .error(a.again.then(|| "That password didn't work. Try again.".to_owned()))
        .width(Fill)
        .id("secret-field");
    let mut parts = vec![
        row![
            icon(Icon::Lock).size(16.0).role(Role::Accent),
            text(heading).size(14.0).weight(650.0).width(Fill),
        ]
        .spacing(8.0)
        .align(Align::Center)
        .into(),
    ];
    if !a.sudo {
        parts.push(text(a.prompt.clone()).size(13.0).wrap().line_height(1.4).width(Fill).into());
    }
    // A long command scrolls, so the box and its buttons stay on the page.
    let command = super::cards::code_box(&a.command);
    parts.push(if a.command.len() > 400 { scroll(command).height(120.0).width(Fill).into() } else { command });
    parts.push(
        row![
            field,
            button(if a.sudo { "Run" } else { "Give it" })
                .primary()
                .enabled(!a.typed.is_empty())
                .on_press(Msg::SecretSend(id))
                .id("secret-send"),
            button("Refuse").on_press(Msg::SecretRefuse(id)).id("secret-refuse"),
        ]
        .spacing(8.0)
        .width(Fill)
        .into(),
    );
    parts.push(text(about).size(11.5).role(Role::Text3).wrap().line_height(1.4).width(Fill).into());
    container(column(parts).spacing(10.0).width(Fill))
        .padding([14.0, 16.0])
        .fill(Tone::Chrome)
        .border(Edge::Focus)
        .width(Fill)
        .into()
}
