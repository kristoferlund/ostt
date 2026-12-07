//! Dialog declarations; focus, values, and modal lifetime belong to the command.
//!
//! Every dialog shares one look: the title, the body, and one centered
//! `<Action>` button.

use ratatui::{
    layout::{Constraint, Layout},
    widgets::Paragraph,
};
use ratcn::{
    color::dim, runtime::DeclareCtx, text_width::wrap_to_width, Button, Dialog, DialogStyle, Input,
};

const DIALOG_OUTER_WIDTH: u16 = 70;

/// The width inside a dialog declared in an area `area_width` cells wide:
/// ratcn narrows the dialog to fit the area, and its border and padding take
/// two cells on each side.
fn inner_width(area_width: u16) -> usize {
    usize::from(DIALOG_OUTER_WIDTH.min(area_width).saturating_sub(4))
}

/// A dialog whose `body_height` rows of body are declared by `body`.
pub(crate) fn dialog<S: 'static, M: 'static>(
    title: impl Into<String>,
    body_height: u16,
    body: impl FnOnce(&mut DeclareCtx<'_, S, M>) + 'static,
    action: &str,
    on_press: impl Fn() -> M + 'static,
) -> Dialog<S, M> {
    base_dialog(title, action, on_press).content(body_height, body)
}

/// A dialog that shows `text`, word-wrapped to the width the dialog gets.
pub(crate) fn message_dialog<S: 'static, M: 'static>(
    title: impl Into<String>,
    text: String,
    action: &str,
    on_press: impl Fn() -> M + 'static,
) -> Dialog<S, M> {
    base_dialog(title, action, on_press).description(keep_indentation(&text))
}

/// The look every dialog shares, with its `<action>` button.
fn base_dialog<S: 'static, M: 'static>(
    title: impl Into<String>,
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
                description_foreground: theme.foreground,
                ..style
            }
        })
        .title(title)
        .outer_width(DIALOG_OUTER_WIDTH)
        .footer(1, move |ctx| {
            let button_area = ctx
                .area()
                .centered_horizontally(Constraint::Length(button.width()));
            ctx.component("accept", button, button_area);
        })
}

/// `text` with each line's leading spaces made non-breaking, which ratcn's
/// wrapping would otherwise trim, so indented error output stays indented.
fn keep_indentation(text: &str) -> String {
    text.split('\n')
        .map(|line| {
            let body = line.trim_start_matches(' ');
            "\u{a0}".repeat(line.len() - body.len()) + body
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// A dialog with centered `instructions` above borderless fields, each with an
/// optional label line, to be declared in an area `area_width` cells wide.
/// Inputs are declared as `input-0`, `input-1`, ….
pub(crate) fn form_dialog<S: 'static, M: 'static>(
    title: impl Into<String>,
    instructions: &'static str,
    fields: Vec<(&'static str, Input<S, M>)>,
    area_width: u16,
    action: &str,
    on_press: impl Fn() -> M + 'static,
) -> Dialog<S, M> {
    // A form's body declares inputs, so ratcn needs its height up front
    // rather than measuring it: the instructions are wrapped here.
    let wrapped_instructions = if instructions.is_empty() {
        Vec::new()
    } else {
        wrap_to_width(instructions, inner_width(area_width))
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
            ctx.paint_widget(Paragraph::new(instructions_text).centered(), areas[0]);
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
    use ratatui::{backend::TestBackend, Terminal};
    use ratcn::{runtime::Ratcn, Theme};

    /// The rows of the dialog `build` makes for a `width`-column terminal,
    /// drawn on one, with borders and non-breaking spaces as spaces.
    fn render(width: u16, build: impl Fn(u16) -> Dialog<(), ()>) -> Vec<String> {
        let mut ratcn: Ratcn<(), ()> = Ratcn::new();
        let mut terminal = Terminal::new(TestBackend::new(width, 30)).unwrap();
        terminal
            .draw(|frame| {
                ratcn.render(frame, frame.area(), &(), &Theme::default_dark(), |ctx| {
                    ctx.modal("dialog", build(ctx.area().width), ctx.area());
                });
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
                    .replace(['│', '\u{a0}'], " ")
                    .trim_end()
                    .to_string()
            })
            .collect()
    }

    fn render_message(text: &str, width: u16) -> Vec<String> {
        render(width, |_| {
            message_dialog("Start Daemon", text.to_string(), "Start", || ())
        })
    }

    /// Whether `rows` show all of `text`, however it is wrapped.
    fn shows(rows: &[String], text: &str) -> bool {
        let squeeze = |text: &str| text.split_whitespace().collect::<String>();
        squeeze(&rows.concat()).contains(&squeeze(text))
    }

    // A dialog is never wider than the terminal, so text wrapped for a wide
    // one would be cut off, question and all, in a narrow terminal.
    #[test]
    fn message_dialog_wraps_to_the_width_it_gets() {
        let text = "Activated \"handy-computer/very-long-custom-streaming-model-repository-name-gguf\".\n\nStreaming works best with the daemon running\nso the model stays loaded for instant startup.\n\nStart daemon now?";
        for width in [50, 100] {
            let rows = render_message(text, width);
            assert!(
                shows(&rows, text),
                "text cut off at {width} columns:\n{}",
                rows.join("\n")
            );
            let question = rows
                .iter()
                .position(|row| row.contains("Start daemon now?"))
                .expect("question shown");
            assert!(
                rows[question + 1..]
                    .iter()
                    .any(|row| row.contains("<Start>")),
                "the button follows the text at {width} columns"
            );
        }
    }

    #[test]
    fn message_dialog_keeps_indentation() {
        let rows = render_message("Failed:\n    indented detail", 80);
        let failed = rows.iter().find(|row| row.contains("Failed:")).unwrap();
        let detail = rows.iter().find(|row| row.contains("indented")).unwrap();
        assert_eq!(
            detail.find("indented").unwrap(),
            failed.find("Failed:").unwrap() + 4
        );
    }

    #[test]
    fn form_dialog_wraps_instructions_to_the_width_it_gets() {
        let instructions = "Paste a Hugging Face model page or a direct model file URL.\nSupported: Whisper, Parakeet, Moonshine, Voxtral, and Cohere Transcribe 2 (.gguf, ggml-*.bin).";
        for width in [40, 50, 100] {
            let rows = render(width, |area_width| {
                form_dialog(
                    "Custom",
                    instructions,
                    vec![("Label", Input::new())],
                    area_width,
                    "Next",
                    || (),
                )
            });
            let screen = rows.join("\n");
            for line in instructions.lines() {
                assert!(
                    shows(&rows, line),
                    "instructions cut off at {width} columns:\n{screen}"
                );
            }
            let instructions_end = rows.iter().rposition(|row| row.contains("bin).")).unwrap();
            let label = rows.iter().position(|row| row.contains("Label")).unwrap();
            assert!(
                instructions_end < label,
                "instructions overlap the field at {width} columns:\n{screen}"
            );
        }
    }
}
