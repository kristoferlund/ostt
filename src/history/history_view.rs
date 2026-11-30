//! Transcription history with one command-owned ratcn runtime.

use crate::history::TranscriptionEntry;
use crate::ui::components::list::{clamp_selection, selection_list};
use crate::ui::session::{self, Chrome, Routed};
use anyhow::Result;
use ratatui::style::Style;
use ratatui::text::{Line, Text};
use ratcn::{
    color::dim,
    runtime::{FocusState, Ratcn},
    Theme, Toast, ToasterState,
};

/// How far the date is blended from `muted_foreground` toward the background.
/// The theme's muted color can sit close to the body text on dark terminals,
/// so the date is dimmed further to read as secondary.
const DATE_DIM_PERCENT: u16 = 20;

/// The `(date, transcription)` styles for a row. The cursor row's highlight
/// already lowers contrast, so its date keeps the theme's muted color.
fn row_styles(theme: &Theme, focused: bool) -> (Style, Style) {
    let date = if focused {
        theme.muted_foreground
    } else {
        dim(theme.muted_foreground, theme.background, DATE_DIM_PERCENT)
    };
    (
        Style::default().fg(date),
        Style::default().fg(theme.foreground),
    )
}

#[derive(Default)]
struct State {
    focus: FocusState,
    selected: Option<usize>,
    toasts: ToasterState<'static>,
}

enum Msg {
    Focus(FocusState),
    Select(usize),
    Copy(usize),
}

/// Interactive history view for transcription entries. Every return restores
/// the terminal before clipboard/output work. A copy is confirmed with a toast,
/// and the view closes once it expires.
pub fn run(entries: Vec<TranscriptionEntry>) -> Result<Option<String>> {
    let rows: Vec<String> = entries
        .iter()
        .map(|entry| {
            format!(
                "{}\n{}",
                entry.created_at.format("%Y-%m-%d %H:%M:%S"),
                entry.text
            )
        })
        .collect();
    let mut state = State::default();
    clamp_selection(&mut state.selected, rows.len());
    let mut session = session::open()?;
    let mut ratcn = Ratcn::new().focus(|state: &State| &state.focus, Msg::Focus);
    let mut copied = None;
    loop {
        state.toasts.prune_expired(session::now());
        if copied.is_some() && state.toasts.is_empty() {
            break;
        }
        let chrome = Chrome {
            title: Some("History"),
            footer: "↑↓ select, ↵ copy, esc/q exit",
            toasts: Some(&state.toasts),
        };
        session::draw(&mut session, &mut ratcn, &state, chrome, |ctx, body| {
            let theme = *ctx.theme;
            let list = selection_list(&rows, 2, |s: &State| s.selected, Msg::Select, Msg::Copy)
                .paint_item(move |_, row| {
                    let (created_at, text) = row.label.split_once('\n').unwrap_or((row.label, ""));
                    let (date, transcription) = row_styles(&theme, row.focused);
                    Text::from(vec![
                        Line::styled(created_at.to_string(), date),
                        Line::styled(
                            text.lines().next().unwrap_or_default().to_string(),
                            transcription,
                        ),
                    ])
                });
            ctx.component("list", list, body);
        })?;
        let timeout = state.toasts.time_until_next_expiry(session::now());
        let Some(event) = session::next_event(&mut session, timeout)? else {
            continue;
        };
        match session::route(&mut session, &mut ratcn, &state, event)? {
            Routed::Msg(Msg::Focus(focus)) => state.focus = focus,
            Routed::Msg(Msg::Select(index)) => state.selected = Some(index),
            Routed::Msg(Msg::Copy(index)) => {
                state.selected = Some(index);
                copied = Some(entries[index].text.clone());
                session::toast(&mut state.toasts, Toast::success("Copied to clipboard!"));
            }
            Routed::Ignored(event) if session::is_cancel(&event) => break,
            Routed::Quit => break,
            Routed::Ignored(_) | Routed::Redraw => {}
        }
    }
    Ok(copied)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::Color;
    use ratcn::color::contrast;

    fn themes() -> Vec<Theme> {
        let mut themes = Theme::presets().to_vec();
        for (background, foreground) in [
            (Color::Rgb(28, 29, 33), Color::Rgb(220, 220, 220)),
            (Color::Rgb(26, 27, 38), Color::Rgb(192, 202, 245)),
            (Color::Rgb(253, 246, 227), Color::Rgb(101, 123, 131)),
        ] {
            themes.push(Theme::adaptive(background, foreground, None));
        }
        themes
    }

    /// The date reads as secondary to the transcription but stays legible in
    /// every theme; the cursor row keeps the theme's own muted color.
    #[test]
    fn date_is_quieter_than_the_transcription_but_readable() {
        for theme in themes() {
            let (date, text) = row_styles(&theme, false);
            // Named terminal colors carry no channels to measure or blend.
            let (Some(date), Some(text)) = (
                contrast(date.fg.unwrap(), theme.background),
                contrast(text.fg.unwrap(), theme.background),
            ) else {
                continue;
            };
            println!("{}: date {date:.2} text {text:.2}", theme.name);
            assert!(date < text, "{}", theme.name);
            assert!(date >= 3.0, "{}: {date:.2}", theme.name);

            let (date, _) = row_styles(&theme, true);
            assert_eq!(date.fg, Some(theme.muted_foreground), "{}", theme.name);
        }
    }
}
