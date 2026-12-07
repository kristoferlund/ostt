//! The grouped model list. Section and group headers are rows of their own,
//! disabled so the cursor skips them and the selection only lands on models.

use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::Paragraph;
use ratcn::runtime::DeclareCtx;
use ratcn::{List, ListItem};

use crate::ui::components::list::list_style;

use super::format_bytes;
use super::types::{ModelEntry, ModelTab, State};
use super::Msg;

/// Every row is keyed by its position, since list values must be unique and
/// a group name can head more than one run. Header text rides in the label.
#[derive(Clone, PartialEq)]
enum Row {
    Blank(usize),
    Group(usize),
    /// Index into `State::entries`.
    Model(usize),
}

/// Entries for `tab`, preceded by group headers wherever the group changes.
/// Only model rows are enabled, so the cursor skips the headers.
fn rows(entries: &[ModelEntry], tab: ModelTab) -> Vec<ListItem<Row>> {
    fn header(rows: &mut Vec<ListItem<Row>>, row: fn(usize) -> Row, label: &str) {
        rows.push(ListItem::new(row(rows.len()), label).disabled(true));
    }
    let mut rows = Vec::new();
    let mut current_group = None;
    for (index, entry) in entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| ModelTab::for_entry(entry) == tab)
    {
        let group = group_label(entry);
        if current_group != Some(group) {
            if current_group.is_some() {
                header(&mut rows, Row::Blank, "");
            }
            header(&mut rows, Row::Group, group);
            header(&mut rows, Row::Blank, "");
            current_group = Some(group);
        }
        rows.push(ListItem::new(Row::Model(index), ""));
    }
    rows
}

fn entry_index(row: Row) -> usize {
    match row {
        Row::Model(index) => index,
        _ => unreachable!("header rows are disabled"),
    }
}

pub(super) fn declare(ctx: &mut DeclareCtx<'_, State, Msg>, body: Rect) {
    let theme = *ctx.theme;
    let tab = ctx.state().tab;
    let items = rows(&ctx.state().entries, tab);
    if items.is_empty() {
        let message = match tab {
            ModelTab::Local => {
                "No local models available.\nPress [c] to download a custom model."
            }
            ModelTab::LocalStreaming => {
                "No streaming local models available.\nPress [c] to download a custom GGUF model."
            }
            ModelTab::Cloud => {
                "No cloud models configured.\nRun 'ostt auth' to connect a cloud provider, or add an [http.<name>] profile in ostt.toml."
            }
        };
        ctx.paint_widget(
            Paragraph::new(message).style(Style::default().fg(theme.muted_foreground)),
            body,
        );
        return;
    }

    let list = List::new(items)
        .item_focus(
            |state: &State| state.selected.map(Row::Model),
            |row, _| Msg::Select(entry_index(row)),
        )
        .selection(
            |state: &State| state.selected.map(Row::Model),
            |row| Msg::Activate(entry_index(row)),
        )
        .style(list_style)
        .paint_item(move |state: &State, row| match row.value {
            Row::Blank(_) => Text::default(),
            Row::Group(_) => header(
                row.label,
                Style::default()
                    .fg(theme.secondary_foreground)
                    .bg(theme.secondary),
            ),
            Row::Model(index) => model_row(&state.entries[*index], row.selected),
        });
    ctx.component("models", list, body);
}

fn header(label: &str, style: Style) -> Text<'static> {
    Text::from(Span::styled(format!(" {label} "), style))
}

/// Text without a style of its own takes the list's row colors.
fn model_row(entry: &ModelEntry, is_selected: bool) -> Text<'static> {
    let active_marker = if entry.is_active { "◉" } else { "○" };
    let description = entry.description.trim();

    let mut spans = vec![Span::raw(format!(" {active_marker} "))];

    if entry.is_downloaded
        && crate::transcription::TranscriptionProvider::is_local_id(&entry.provider_id)
    {
        let (pill_fg, pill_bg) = if is_selected {
            (Color::Black, Color::LightGreen)
        } else {
            (Color::Black, Color::Green)
        };
        spans.push(Span::styled(
            " dl ",
            Style::default().fg(pill_fg).bg(pill_bg),
        ));
        spans.push(Span::raw(" "));
    }

    let details = if crate::transcription::TranscriptionProvider::is_local_id(&entry.provider_id) {
        let size = format_bytes(u64::from(entry.size_mb) * 1024 * 1024);
        if description.is_empty() {
            format!(
                "{}  {}/{}  {}",
                entry.name, entry.provider_id, entry.id, size
            )
        } else {
            format!(
                "{}  {}/{}  {}  {}",
                entry.name, entry.provider_id, entry.id, size, description
            )
        }
    } else if description.is_empty() {
        format!("{}  {}/{}", entry.name, entry.provider_id, entry.id)
    } else {
        format!(
            "{}  {}/{}  {}",
            entry.name, entry.provider_id, entry.id, description
        )
    };

    spans.push(Span::raw(details));

    Text::from(Line::from(spans))
}

fn group_label(entry: &ModelEntry) -> &str {
    entry.group_id.as_deref().unwrap_or_else(|| {
        if crate::transcription::TranscriptionProvider::is_local_id(&entry.provider_id) {
            if entry.streaming {
                "Local streaming"
            } else {
                "Local models"
            }
        } else if entry.provider_id == "command" || entry.provider_id == "http" {
            "Custom models"
        } else {
            "Cloud models"
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(provider_id: &str, id: &str, group_id: Option<&str>, streaming: bool) -> ModelEntry {
        ModelEntry {
            id: id.to_string(),
            provider_id: provider_id.to_string(),
            name: id.to_string(),
            description: String::new(),
            size_mb: 1,
            is_downloaded: false,
            is_active: false,
            is_available_in_registry: true,
            languages: Vec::new(),
            url: String::new(),
            recommended_hardware: None,
            category: None,
            sha256: None,
            group_id: group_id.map(str::to_string),
            streaming,
        }
    }

    /// Tabs partition models into Local (incl. command/*), Local Streaming, and
    /// Cloud (incl. http/*), and only model rows are selectable.
    #[test]
    fn tabs_partition_entries_and_only_models_are_selectable() {
        let entries = [
            entry("command", "my-cmd", Some("Custom models"), false),
            entry("http", "my-http", Some("Custom models"), false),
            entry("openai", "cloud", Some("OpenAI"), false),
            entry("whisper", "local", Some("ggerganov"), false),
            entry("parakeet", "nemotron", Some("parakeet"), true),
            entry("moonshine", "moon-tiny", Some("moonshine"), true),
            entry("voxtral", "vox-q4", Some("voxtral"), true),
        ];

        let render = |tab: ModelTab| -> Vec<String> {
            rows(&entries, tab)
                .into_iter()
                .map(|item| {
                    let row = match item.value() {
                        Row::Blank(_) => String::new(),
                        Row::Group(_) => format!("group {}", item.label()),
                        Row::Model(index) => format!("model {}", entries[*index].id),
                    };
                    if item.is_disabled() {
                        row
                    } else {
                        format!("{row} (selectable)")
                    }
                })
                .collect()
        };

        assert_eq!(
            render(ModelTab::Local),
            [
                "group Custom models",
                "",
                "model my-cmd (selectable)",
                "",
                "group ggerganov",
                "",
                "model local (selectable)",
            ]
        );
        assert_eq!(
            render(ModelTab::LocalStreaming),
            [
                "group parakeet",
                "",
                "model nemotron (selectable)",
                "",
                "group moonshine",
                "",
                "model moon-tiny (selectable)",
                "",
                "group voxtral",
                "",
                "model vox-q4 (selectable)",
            ]
        );
        assert_eq!(
            render(ModelTab::Cloud),
            [
                "group Custom models",
                "",
                "model my-http (selectable)",
                "",
                "group OpenAI",
                "",
                "model cloud (selectable)",
            ]
        );
    }

    /// The list identifies rows by value, so a group heading two separate runs
    /// must not produce two rows that answer to the same identity.
    #[test]
    fn a_group_heading_two_runs_still_gives_every_row_its_own_value() {
        let entries = [
            entry("openai", "a1", Some("A"), false),
            entry("openai", "b1", Some("B"), false),
            entry("openai", "a2", Some("A"), false),
        ];
        let rows = rows(&entries, ModelTab::Cloud);
        for (i, first) in rows.iter().enumerate() {
            for second in &rows[i + 1..] {
                assert!(first.value() != second.value());
            }
        }
    }
}
