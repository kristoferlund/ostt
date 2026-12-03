//! Dialog declarations; focus, values, and modal lifetime belong to the command.
//!
//! Every dialog shares one look: the title, the body, and one centered
//! `<Action>` button.

use ratatui::{
    layout::{Constraint, Layout},
    widgets::{Paragraph, Wrap},
};
use ratcn::{color::dim, runtime::DeclareCtx, Button, Dialog, DialogStyle, Input};

const DIALOG_OUTER_WIDTH: u16 = 70;
const DIALOG_INNER_WIDTH: usize = (DIALOG_OUTER_WIDTH - 4) as usize;

/// A dialog whose `body_height` rows of body are declared by `body`.
pub(crate) fn dialog<S: 'static, M: 'static>(
    title: impl Into<String>,
    body_height: u16,
    body: impl FnOnce(&mut DeclareCtx<'_, S, M>) + 'static,
    action: &str,
    on_press: impl Fn() -> M + 'static,
) -> Dialog<S, M> {
    let button = Button::new(format!("<{action}>")).on_press(on_press);
    Dialog::new()
        .style(|theme| {
            let style = DialogStyle::from_theme(theme);
            let bg = dim(theme.secondary_foreground, theme.background, 95);
            DialogStyle {
                background: bg,
                border: theme.border,
                ..style
            }
        })
        .title(title)
        .outer_width(DIALOG_OUTER_WIDTH)
        .content(body_height, body)
        .footer(1, move |ctx| {
            let button_area = ctx
                .area()
                .centered_horizontally(Constraint::Length(button.width()));
            ctx.component("accept", button, button_area);
        })
}

/// A dialog that shows centered, word-wrapped `text`.
pub(crate) fn message_dialog<S: 'static, M: 'static>(
    title: impl Into<String>,
    text: String,
    action: &str,
    on_press: impl Fn() -> M + 'static,
) -> Dialog<S, M> {
    let wrapped = wrap_dialog_lines(&text, DIALOG_INNER_WIDTH);
    let height = wrapped.len().max(1) as u16;
    let wrapped_text = wrapped.join("\n");
    dialog(
        title,
        height,
        move |ctx| {
            ctx.paint_widget(
                Paragraph::new(wrapped_text)
                    .centered()
                    .wrap(Wrap { trim: false }),
                ctx.area(),
            )
        },
        action,
        on_press,
    )
}

fn wrap_dialog_lines(text: &str, max_width: usize) -> Vec<String> {
    let max_width = max_width.max(1);
    let mut out = Vec::new();
    for raw_line in text.split('\n') {
        if raw_line.is_empty() {
            out.push(String::new());
            continue;
        }
        let mut current = String::new();
        let mut current_len = 0usize;
        for word in raw_line.split_whitespace() {
            let word_len = word.chars().count();
            if current_len == 0 {
                if word_len <= max_width {
                    current.push_str(word);
                    current_len = word_len;
                } else {
                    push_hard_wrapped(&mut out, word, max_width);
                }
            } else if current_len + 1 + word_len <= max_width {
                current.push(' ');
                current.push_str(word);
                current_len += 1 + word_len;
            } else {
                out.push(std::mem::take(&mut current));
                current_len = 0;
                if word_len <= max_width {
                    current.push_str(word);
                    current_len = word_len;
                } else {
                    push_hard_wrapped(&mut out, word, max_width);
                }
            }
        }
        if !current.is_empty() {
            out.push(current);
        }
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

fn push_hard_wrapped(out: &mut Vec<String>, word: &str, max_width: usize) {
    let mut chunk = String::new();
    let mut count = 0usize;
    for ch in word.chars() {
        if count == max_width {
            out.push(std::mem::take(&mut chunk));
            count = 0;
        }
        chunk.push(ch);
        count += 1;
    }
    if !chunk.is_empty() {
        out.push(chunk);
    }
}

/// A dialog with centered `instructions` above borderless fields, each with an
/// optional label line. Inputs are declared as `input-0`, `input-1`, ….
pub(crate) fn form_dialog<S: 'static, M: 'static>(
    title: impl Into<String>,
    instructions: &'static str,
    fields: Vec<(&'static str, Input<S, M>)>,
    action: &str,
    on_press: impl Fn() -> M + 'static,
) -> Dialog<S, M> {
    let wrapped_instructions = if instructions.is_empty() {
        Vec::new()
    } else {
        wrap_dialog_lines(instructions, DIALOG_INNER_WIDTH)
    };
    let instructions_height = match wrapped_instructions.len() as u16 {
        0 => 0,
        lines => lines + 1,
    };
    let instructions_text = wrapped_instructions.join("\n");
    // Instructions, then per field: a blank row between fields, the label
    // (if any) and the input.
    let mut rows = vec![instructions_height];
    for (index, (label, _)) in fields.iter().enumerate() {
        if index > 0 {
            rows.push(1);
        }
        rows.extend([u16::from(!label.is_empty()), 1]);
    }
    let height = rows.iter().sum();
    let constraints: Vec<_> = rows.into_iter().map(Constraint::Length).collect();
    dialog(
        title,
        height,
        move |ctx| {
            let areas = Layout::vertical(constraints).split(ctx.area());
            ctx.paint_widget(
                Paragraph::new(instructions_text)
                    .centered()
                    .wrap(Wrap { trim: false }),
                areas[0],
            );
            for (index, (label, input)) in fields.into_iter().enumerate() {
                let row = 1 + index * 3;
                ctx.paint_widget(Paragraph::new(label), areas[row]);
                ctx.component(format!("input-{index}"), input, areas[row + 1]);
            }
        },
        action,
        on_press,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrap_dialog_lines_wraps_long_messages_and_preserves_blank_lines() {
        let offline =
            "Could not load remote registry; custom URL entry is still available with [c]";
        let lines = wrap_dialog_lines(offline, DIALOG_INNER_WIDTH);
        assert_eq!(lines.len(), 2);
        assert!(lines
            .iter()
            .all(|line| line.chars().count() <= DIALOG_INNER_WIDTH));

        let multi = "Activated \"handy-computer/very-long-custom-streaming-model-repository-name-gguf\".\n\nStart daemon now?";
        let lines = wrap_dialog_lines(multi, DIALOG_INNER_WIDTH);
        assert!(lines
            .iter()
            .all(|line| line.chars().count() <= DIALOG_INNER_WIDTH));
        assert!(lines.iter().any(String::is_empty));
        assert_eq!(lines.last().map(String::as_str), Some("Start daemon now?"));
    }
}
