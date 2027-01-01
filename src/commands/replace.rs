use crate::config::OsttConfig;
use crate::ui::components::list::{clamp_selection, selection_list};
use crate::ui::components::modal::form_dialog;
use crate::ui::session::{self, Chrome, Routed};
use anyhow::Result;
use ratatui::layout::Rect;
use ratcn::{
    runtime::{CellOffset, DeclareCtx, Event, FocusState, KeyCode, ModalState, Ratcn},
    Input, InputState,
};

const FORM: &str = "replace";

pub async fn handle_replace() -> Result<()> {
    let config = OsttConfig::load().map_err(|err| anyhow::anyhow!(err.to_string()))?;
    run(config)
}

struct State {
    focus: FocusState,
    modals: ModalState,
    form_offset: CellOffset,
    config: OsttConfig,
    rules: Vec<String>,
    selected: Option<usize>,
    source_input: InputState,
    target_input: InputState,
}

impl State {
    fn new(config: OsttConfig) -> Self {
        let mut state = Self {
            focus: FocusState::default(),
            modals: ModalState::default(),
            form_offset: CellOffset::default(),
            config,
            rules: Vec::new(),
            selected: None,
            source_input: InputState::default(),
            target_input: InputState::default(),
        };
        state.refresh_rules();
        state
    }

    fn refresh_rules(&mut self) {
        self.rules = self
            .config
            .text
            .replace
            .iter()
            .map(|(source, target)| format!("{source} → {target}"))
            .collect();
        clamp_selection(&mut self.selected, self.rules.len());
    }

    fn close_form(&mut self) {
        self.modals.close(&mut self.focus);
        self.source_input = InputState::default();
        self.target_input = InputState::default();
    }
}

enum Msg {
    Focus(FocusState),
    Select(usize),
    Source(InputState),
    Target(InputState),
    FormMoved(CellOffset),
    Open,
    Next,
    Add,
    Delete,
    Dismiss,
}

fn runtime() -> Ratcn<State, Msg> {
    Ratcn::new()
        .focus(|state: &State| &state.focus, Msg::Focus)
        .modals(|state| &state.modals)
}

/// Every return restores the terminal.
fn run(config: OsttConfig) -> Result<()> {
    let mut state = State::new(config);
    let mut session = session::open()?;
    let mut ratcn = runtime();
    loop {
        session::draw(
            &mut session,
            &mut ratcn,
            &state,
            chrome(&state),
            |ctx, body| declare(ctx, body, &state),
        )?;
        let Some(event) = session::next_event(&mut session, None)? else {
            continue;
        };
        let msg = match session::route(&mut session, &mut ratcn, &state, event)? {
            Routed::Msg(msg) => msg,
            Routed::Ignored(event) if session::is_cancel(&event) => break,
            Routed::Ignored(Event::Key(key)) => match key.code {
                KeyCode::Char('a') => Msg::Open,
                KeyCode::Char('x') | KeyCode::Delete => Msg::Delete,
                _ => continue,
            },
            Routed::Ignored(_) | Routed::Redraw => continue,
            Routed::Quit => break,
        };
        if let Some((source, target)) = update(&mut state, msg)? {
            state.config.text.replace = save_replace_rule(source, target)?;
            state.refresh_rules();
        }
    }
    Ok(())
}

/// A rule to save, by its Find text: the new replacement, or `None` to delete it.
type RuleChange = (String, Option<String>);

/// Returns the change that needs saving, if any. Unlike keywords, which take
/// their manager, saving here writes the real config path, so `run` does it.
fn update(state: &mut State, msg: Msg) -> Result<Option<RuleChange>> {
    match msg {
        Msg::Focus(focus) => state.focus = focus,
        Msg::Select(index) => state.selected = Some(index),
        Msg::Source(input) => state.source_input = input,
        Msg::Target(input) => state.target_input = input,
        Msg::FormMoved(offset) => state.form_offset = offset,
        Msg::Open => {
            state.form_offset = CellOffset::default();
            state.modals.open(FORM, &mut state.focus)?;
        }
        Msg::Next => state.focus = FocusState::intent([FORM, "input-1"]),
        Msg::Add => {
            let source = state.source_input.value().trim().to_string();
            if source.is_empty() {
                return Ok(None);
            }
            let target = state.target_input.value().trim().to_string();
            let rules = &mut state.config.text.replace;
            rules.insert(source.clone(), target.clone());
            state.refresh_rules();
            state.close_form();
            return Ok(Some((source, Some(target))));
        }
        Msg::Delete => {
            let rules = &mut state.config.text.replace;
            let removed = state.selected.and_then(|i| rules.shift_remove_index(i));
            if let Some((source, _)) = removed {
                state.refresh_rules();
                return Ok(Some((source, None)));
            }
        }
        Msg::Dismiss => state.close_form(),
    }
    Ok(None)
}

fn chrome(state: &State) -> Chrome<'static> {
    Chrome {
        title: Some("Replace"),
        footer: if state.modals.is_open(FORM) {
            "↵ next/add, tab switch, esc cancel"
        } else {
            "↑↓ select, x/del delete, a add, esc/q exit"
        },
        toasts: None,
    }
}

fn declare(ctx: &mut DeclareCtx<'_, State, Msg>, body: Rect, state: &State) {
    ctx.component(
        "list",
        selection_list(
            &state.rules,
            1,
            |s: &State| s.selected,
            Msg::Select,
            Msg::Select,
        ),
        body,
    );
    if state.modals.is_open(FORM) {
        let fields = vec![
            (
                "Find",
                Input::new()
                    .value(|s: &State| &s.source_input, Msg::Source)
                    .on_submit(|| Msg::Next),
            ),
            (
                "Replace",
                Input::new()
                    .value(|s: &State| &s.target_input, Msg::Target)
                    .on_submit(|| Msg::Add),
            ),
        ];
        let form = form_dialog("New replace", "", fields, ctx.area().width, "Add", || {
            Msg::Add
        })
        .offset(state.form_offset)
        .on_offset_change(Msg::FormMoved)
        .on_dismiss(|| Msg::Dismiss);
        ctx.modal(FORM, form, ctx.area());
    }
}

/// Saves one change to the rules as they are in the file now, and returns them:
/// the file can have been edited since this screen read it.
fn save_replace_rule(
    source: String,
    target: Option<String>,
) -> Result<indexmap::IndexMap<String, String>> {
    let mut rules = indexmap::IndexMap::new();
    crate::config::edit::edit_config_file(|doc| {
        let config = OsttConfig::load().map_err(|err| anyhow::anyhow!(err.to_string()))?;
        rules = config.text.replace;
        match target {
            Some(target) => rules.insert(source, target),
            None => rules.shift_remove(&source),
        };
        crate::config::edit::set_replace_rules(doc, &rules)
    })?;
    Ok(rules)
}

#[cfg(test)]
mod tests {
    use super::*;
    use indexmap::IndexMap;
    use ratcn::runtime::EventResult;

    fn replace_rules(entries: &[(&str, &str)]) -> IndexMap<String, String> {
        entries
            .iter()
            .map(|(source, target)| (source.to_string(), target.to_string()))
            .collect()
    }

    /// Enter on Find moves to Replace instead of saving a rule with an empty
    /// replacement; Enter there saves.
    #[test]
    fn enter_advances_from_find_to_replace_before_adding() {
        let mut state = State::new(OsttConfig::default());
        update(&mut state, Msg::Open).unwrap();
        let mut ratcn = runtime();
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 30)).unwrap();
        let mut paint = |state: &State, ratcn: &mut Ratcn<State, Msg>| {
            terminal
                .draw(|frame| {
                    session::render(
                        frame,
                        ratcn,
                        state,
                        &ratcn::Theme::default_dark(),
                        chrome(state),
                        |ctx, body| declare(ctx, body, state),
                    )
                })
                .unwrap();
        };
        paint(&state, &mut ratcn);
        assert!(matches!(
            ratcn.handle_event(KeyCode::Enter, &state),
            EventResult::Emit(Msg::Next)
        ));
        assert!(update(&mut state, Msg::Next).unwrap().is_none());
        paint(&state, &mut ratcn);
        assert!(matches!(
            ratcn.handle_event(KeyCode::Enter, &state),
            EventResult::Emit(Msg::Add)
        ));
    }

    /// A rule with a Find text is added, reported for saving, and the form closes.
    #[test]
    fn add_with_find_inserts_the_rule_and_closes_the_form() {
        let mut state = State::new(OsttConfig::default());
        update(&mut state, Msg::Open).unwrap();
        update(&mut state, Msg::Source(InputState::new("api"))).unwrap();
        update(&mut state, Msg::Target(InputState::new("API"))).unwrap();

        assert_eq!(
            update(&mut state, Msg::Add).unwrap(),
            Some(("api".to_string(), Some("API".to_string())))
        );
        assert_eq!(state.config.text.replace, replace_rules(&[("api", "API")]));
        assert_eq!(state.rules, ["api → API"]);
        assert!(!state.modals.is_open(FORM));
    }

    /// Delete must remove the selected rule and report it for saving, and the
    /// selection must stay on an existing rule.
    #[test]
    fn delete_removes_the_selected_rule_and_keeps_selection_in_range() {
        let mut config = OsttConfig::default();
        config.text.replace = replace_rules(&[("api", "API"), ("ostt", "OSTT")]);
        let mut state = State::new(config);
        state.selected = Some(1);

        assert_eq!(
            update(&mut state, Msg::Delete).unwrap(),
            Some(("ostt".to_string(), None))
        );
        assert_eq!(state.config.text.replace, replace_rules(&[("api", "API")]));
        assert_eq!(state.rules, ["api → API"]);
        assert_eq!(state.selected, Some(0));
    }

    /// The screen can stay open while the config is edited elsewhere. Saving
    /// used to write back every rule as it was when the screen opened.
    #[test]
    fn saving_a_rule_keeps_rules_changed_since_the_screen_opened() {
        let _guard = crate::transcription::local_models::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("XDG_CONFIG_HOME");
        std::env::set_var("XDG_CONFIG_HOME", dir.path());
        let path = crate::app_dirs::config_path().unwrap();
        let config = "[audio]\n[text.replace]\none = \"1\"\nelsewhere = \"2\"\n";
        std::fs::write(path, config).unwrap();

        let deleted = save_replace_rule("one".to_string(), None);
        let added = save_replace_rule("three".to_string(), Some("3".to_string()));
        let saved = OsttConfig::load().map(|config| config.text.replace);
        match previous {
            Some(previous) => std::env::set_var("XDG_CONFIG_HOME", previous),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }

        assert_eq!(deleted.unwrap(), replace_rules(&[("elsewhere", "2")]));
        let rules = replace_rules(&[("elsewhere", "2"), ("three", "3")]);
        assert_eq!(added.unwrap(), rules);
        assert_eq!(saved.unwrap(), rules);
    }

    /// Cancelling the form closes it and forgets what was typed.
    #[test]
    fn dismiss_closes_the_form_and_clears_both_inputs() {
        let mut state = State::new(OsttConfig::default());
        update(&mut state, Msg::Open).unwrap();
        update(&mut state, Msg::Source(InputState::new("api"))).unwrap();
        update(&mut state, Msg::Target(InputState::new("API"))).unwrap();

        assert!(update(&mut state, Msg::Dismiss).unwrap().is_none());
        assert!(!state.modals.is_open(FORM));
        assert_eq!(state.source_input.value(), "");
        assert_eq!(state.target_input.value(), "");
    }

    /// An empty Find adds nothing, so nothing is written to the config, and
    /// the form stays open with the typed text so the user can finish it.
    #[test]
    fn add_without_find_changes_nothing_and_keeps_the_form() {
        let mut state = State::new(OsttConfig::default());
        update(&mut state, Msg::Open).unwrap();
        update(&mut state, Msg::Target(InputState::new("API"))).unwrap();

        assert!(update(&mut state, Msg::Add).unwrap().is_none());
        assert!(state.config.text.replace.is_empty());
        assert!(state.modals.is_open(FORM));
        assert_eq!(state.target_input.value(), "API");
    }
}
