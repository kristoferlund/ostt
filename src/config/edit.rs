//! In-place edits of `ostt.toml`.
//!
//! OSTT changes only the keys it manages; everything else in the file, including
//! the user's comments and formatting, is written back as it was read.

use std::fs;
use std::path::Path;

use anyhow::Context;
use indexmap::IndexMap;
use toml_edit::{value, Array, DocumentMut, Item, Table, Value};

/// Applies `edit` to the config file and writes the result back. Other ostt
/// processes wait their turn, so `edit` must take what it changes from the
/// document, or read it itself, not from an earlier load.
pub(crate) fn edit_config_file(
    edit: impl FnOnce(&mut DocumentMut) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    edit_config_file_at(&crate::app_dirs::config_path()?, edit)
}

/// [`edit_config_file`] for a given path; a missing file starts empty.
pub(crate) fn edit_config_file_at(
    path: &Path,
    edit: impl FnOnce(&mut DocumentMut) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let _lock = crate::app_dirs::lock_for_edit(path);
    let content = match fs::read_to_string(path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error.into()),
    };
    let mut doc: DocumentMut = content
        .parse()
        .with_context(|| format!("{} is not valid TOML", path.display()))?;
    edit(&mut doc)?;
    let edited = doc.to_string();
    if edited != content {
        crate::app_dirs::write_private_preserving_symlink(path, edited.as_bytes())?;
    }
    Ok(())
}

/// Sets `[transcription]` provider and model, or removes them for `None`.
/// Other keys in the section are kept.
pub(crate) fn set_selected_model(
    doc: &mut DocumentMut,
    selection: Option<(&str, &str)>,
) -> anyhow::Result<()> {
    match selection {
        Some((provider_id, model_id)) => {
            let transcription = table_mut(doc, "transcription", false)?;
            set_string(transcription, "provider", provider_id);
            set_string(transcription, "model", model_id);
        }
        None => {
            if let Some(transcription) = existing_table_mut(doc, "transcription")? {
                transcription.remove("provider");
                transcription.remove("model");
            }
            remove_if_empty(doc, "transcription");
        }
    }
    Ok(())
}

/// Makes `[transcription].keywords` hold exactly `keywords`, in a new list one
/// per line so it is easy to edit by hand. Words already in the file keep their
/// place, layout and comments; new words are appended in order. An empty list
/// removes the key.
pub(crate) fn set_keywords(doc: &mut DocumentMut, keywords: &[String]) -> anyhow::Result<()> {
    if keywords.is_empty() {
        if let Some(transcription) = existing_table_mut(doc, "transcription")? {
            transcription.remove("keywords");
        }
        remove_if_empty(doc, "transcription");
        return Ok(());
    }
    let transcription = table_mut(doc, "transcription", false)?;
    let mut array = transcription
        .get("keywords")
        .and_then(Item::as_array)
        .cloned()
        .unwrap_or_default();
    update_keyword_array(&mut array, keywords);
    set_value(transcription, "keywords", array.into());
    Ok(())
}

fn update_keyword_array(array: &mut Array, keywords: &[String]) {
    // The list as its words and the text before each: line breaks,
    // indentation, and comments, where one behind a word belongs to the text
    // before the next. `tail` is the text after the last word.
    let mut words: Vec<(String, Value)> = Vec::new();
    let mut tail = String::new();
    for value in array.iter() {
        let text = |raw: Option<&toml_edit::RawString>| {
            raw.and_then(|raw| raw.as_str())
                .unwrap_or_default()
                .to_string()
        };
        let before = tail + &text(value.decor().prefix());
        tail = text(value.decor().suffix());
        words.push((before, value.clone()));
    }
    tail += array.trailing().as_str().unwrap_or_default();

    let mut new: Vec<&str> = keywords.iter().map(String::as_str).collect();
    let mut index = 0;
    while index < words.len() {
        let word = words[index].1.as_str().map(str::trim);
        if let Some(found) = new.iter().position(|keyword| Some(*keyword) == word) {
            new.remove(found);
            index += 1;
            continue;
        }
        let (before, _) = words.remove(index);
        match words.get_mut(index) {
            Some((after, _)) => *after = text_without_word(&before, after, false),
            None => tail = text_without_word(&before, &tail, true),
        }
    }

    if words.is_empty() && !tail.contains('\n') {
        tail = "\n".to_string();
    }
    for keyword in new {
        let indent = words
            .last()
            .and_then(|(before, _)| before.rsplit_once('\n'))
            .map(|(_, indent)| indent.to_string());
        let before = match (tail.rsplit_once('\n'), indent) {
            (Some((comments, closing)), indent) => {
                let indent = indent.unwrap_or_else(|| "    ".to_string());
                let before = format!("{comments}\n{indent}");
                tail = format!("\n{closing}");
                before
            }
            (None, Some(indent)) => format!("\n{indent}"),
            (None, None) => " ".to_string(),
        };
        words.push((before, keyword.into()));
    }

    array.clear();
    for (before, mut value) in words {
        *value.decor_mut() = toml_edit::Decor::new(before, "");
        array.push_formatted(value);
    }
    if tail.contains('\n') {
        array.set_trailing_comma(true);
    }
    array.set_trailing(tail);
}

/// The text left between two words, or after the last, when the word between
/// `before` and `after` is removed. A word that starts its line takes the rest
/// of the line along, with the comment on it; other comments stay.
fn text_without_word(before: &str, after: &str, last: bool) -> String {
    match (before.rsplit_once('\n'), after.find('\n')) {
        (Some((above, _)), Some(line_end)) => format!("{above}{}", &after[line_end..]),
        (Some((above, _)), None) if last && above.contains('#') => format!("{above}\n"),
        (_, None) if !last => before.to_string(),
        _ => after.to_string(),
    }
}

/// Makes `[text.replace]` hold exactly `rules`. Rules already in the file keep
/// their place and comments; new rules are appended in order.
pub(crate) fn set_replace_rules(
    doc: &mut DocumentMut,
    rules: &IndexMap<String, String>,
) -> anyhow::Result<()> {
    if rules.is_empty() {
        if let Some(text) = existing_table_mut(doc, "text")? {
            text.remove("replace");
        }
        remove_if_empty(doc, "text");
        return Ok(());
    }

    // An implicit [text] is not printed when it only holds [text.replace].
    let text = table_mut(doc, "text", true)?;
    let replace = text
        .entry("replace")
        .or_insert_with(|| Item::Table(Table::new()))
        .as_table_mut()
        .context("'text.replace' in ostt.toml must be a table; edit it by hand")?;
    let stale: Vec<String> = replace
        .iter()
        .map(|(source, _)| source.to_string())
        .filter(|source| !rules.contains_key(source))
        .collect();
    for source in stale {
        replace.remove(&source);
    }
    for (source, target) in rules {
        set_string(replace, source, target);
    }
    Ok(())
}

/// Sets `[process.actions.<id>]` to `definition`. An action that is there
/// already is an error without `replace`; with it, only the keys that differ
/// change, so the comments and layout of the others stay.
pub(crate) fn set_process_action(
    doc: &mut DocumentMut,
    id: &str,
    mut definition: Table,
    replace: bool,
) -> anyhow::Result<()> {
    if let Some(mut inputs) = definition.remove("inputs") {
        inputs.make_value();
        if let Some(array) = inputs.as_array_mut() {
            one_per_line(array);
        }
        // Anew, as its key is still laid out as a table header.
        definition.insert("inputs", inputs);
    }
    // Comments after the last table are the document's, and would end up below
    // the new one, as if they were its own.
    let trailing = doc.trailing().as_str().unwrap_or_default().to_string();
    let actions = table_mut(doc, "process", true)?
        .entry("actions")
        .or_insert_with(|| {
            let mut table = Table::new();
            table.set_implicit(true);
            Item::Table(table)
        })
        .as_table_mut()
        .context("'process.actions' in ostt.toml must hold a [process.actions.<id>] table for each action; edit it by hand")?;
    if actions.contains_key(id) && !replace {
        anyhow::bail!("Process action '{id}' already exists. Use --replace to change it.");
    }
    let Some(existing) = actions.get_mut(id).and_then(Item::as_table_mut) else {
        let newline = if trailing.is_empty() || trailing.ends_with('\n') {
            "\n"
        } else {
            "\n\n"
        };
        definition
            .decor_mut()
            .set_prefix(format!("{trailing}{newline}"));
        definition.set_position(usize::MAX);
        actions.insert(id, Item::Table(definition));
        doc.set_trailing("");
        return Ok(());
    };
    existing.retain(|key, _| definition.contains_key(key));
    for (key, item) in definition {
        let same = existing
            .get(&key)
            .is_some_and(|old| plain_item(old) == plain_item(&item));
        if same {
            continue;
        }
        if let Ok(new) = item.into_value() {
            set_value(existing, &key, new);
        }
    }
    Ok(())
}

/// The item without its formatting, to compare: `[[x.inputs]]` tables hold the
/// same as an `inputs` array.
fn plain_item(item: &Item) -> Option<toml::Table> {
    let mut table = Table::new();
    table.insert("item", item.clone());
    DocumentMut::from(table).to_string().parse().ok()
}

fn one_per_line(array: &mut Array) {
    for value in array.iter_mut() {
        value.decor_mut().set_prefix("\n  ");
        value.decor_mut().set_suffix("");
    }
    array.set_trailing("\n");
    array.set_trailing_comma(true);
}

fn set_string(table: &mut Table, key: &str, new: &str) {
    set_value(table, key, new.into());
}

/// Sets a value. An existing key keeps its position, the comments above it and
/// any trailing comment; `Table::insert` would replace all of them.
fn set_value(table: &mut Table, key: &str, mut new: Value) {
    match table.get_mut(key).and_then(Item::as_value_mut) {
        Some(existing) => {
            *new.decor_mut() = existing.decor().clone();
            *existing = new;
        }
        None => {
            table.insert(key, value(new));
        }
    }
}

fn table_mut<'a>(
    doc: &'a mut DocumentMut,
    name: &str,
    implicit: bool,
) -> anyhow::Result<&'a mut Table> {
    doc.entry(name)
        .or_insert_with(|| {
            let mut table = Table::new();
            table.set_implicit(implicit);
            Item::Table(table)
        })
        .as_table_mut()
        .with_context(|| format!("'{name}' in ostt.toml must be a table; edit it by hand"))
}

fn existing_table_mut<'a>(
    doc: &'a mut DocumentMut,
    name: &str,
) -> anyhow::Result<Option<&'a mut Table>> {
    match doc.get_mut(name) {
        None => Ok(None),
        Some(item) => item
            .as_table_mut()
            .map(Some)
            .with_context(|| format!("'{name}' in ostt.toml must be a table; edit it by hand")),
    }
}

fn remove_if_empty(doc: &mut DocumentMut, name: &str) {
    if doc
        .get(name)
        .and_then(Item::as_table)
        .is_some_and(Table::is_empty)
    {
        doc.remove(name);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edited(content: &str, edit: impl FnOnce(&mut DocumentMut)) -> String {
        let mut doc: DocumentMut = content.parse().unwrap();
        edit(&mut doc);
        doc.to_string()
    }

    fn rules(entries: &[(&str, &str)]) -> IndexMap<String, String> {
        entries
            .iter()
            .map(|(source, target)| (source.to_string(), target.to_string()))
            .collect()
    }

    const CONFIG: &str = r#"config_version = "0.0.29"
# My audio setup
[audio]
device = "default"

[transcription]
# Switched for meetings
provider = "deepgram"
model = "nova-3" # cheapest for long calls

[text.replace]
# Brand spelling
"ostt" = "OSTT"
"api" = "API"

[popup]
width = 90 # wide enough for the waveform
"#;

    /// Selecting a model used to rewrite the whole [transcription] section,
    /// deleting comments and any other keys the user kept there.
    #[test]
    fn selecting_a_model_changes_only_provider_and_model() {
        let updated = edited(CONFIG, |doc| {
            set_selected_model(doc, Some(("parakeet", "parakeet-ultra"))).unwrap()
        });
        assert_eq!(
            updated,
            CONFIG
                .replace("\"deepgram\"", "\"parakeet\"")
                .replace("\"nova-3\"", "\"parakeet-ultra\"")
        );
    }

    #[test]
    fn selecting_a_model_without_a_transcription_section_adds_one() {
        let updated = edited("[audio]\ndevice = \"default\"\n", |doc| {
            set_selected_model(doc, Some(("whisper", "base"))).unwrap()
        });
        let config: toml::Table = updated.parse().unwrap();
        assert_eq!(
            config["transcription"]["provider"].as_str(),
            Some("whisper")
        );
        assert_eq!(config["transcription"]["model"].as_str(), Some("base"));
        assert!(updated.starts_with("[audio]\ndevice = \"default\"\n"));
    }

    #[test]
    fn clearing_the_selection_keeps_other_transcription_keys() {
        let content =
            "[transcription]\nprovider = \"deepgram\"\nmodel = \"nova-3\"\nkeywords = [\"OSTT\"]\n";
        let updated = edited(content, |doc| set_selected_model(doc, None).unwrap());
        assert_eq!(updated, "[transcription]\nkeywords = [\"OSTT\"]\n");

        let updated = edited(
            "[transcription]\nprovider = \"a\"\nmodel = \"b\"\n",
            |doc| set_selected_model(doc, None).unwrap(),
        );
        assert_eq!(updated, "");
    }

    #[test]
    fn keywords_are_written_one_per_line_next_to_the_selection() {
        let updated = edited(CONFIG, |doc| {
            set_keywords(doc, &["OSTT".to_string(), "Rödeby".to_string()]).unwrap()
        });
        assert!(
            updated.contains(
                "model = \"nova-3\" # cheapest for long calls\nkeywords = [\n    \"OSTT\",\n    \"Rödeby\",\n]\n"
            ),
            "{updated}"
        );
        assert!(updated.contains("# Switched for meetings\nprovider = \"deepgram\""));

        // Selecting a model must not drop the keywords stored beside it.
        let reselected = edited(&updated, |doc| {
            set_selected_model(doc, Some(("whisper", "base"))).unwrap()
        });
        let config: toml::Table = reselected.parse().unwrap();
        assert_eq!(
            config["transcription"]["keywords"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
    }

    /// Users group and annotate their keywords; the list used to be rebuilt
    /// on every change, without the comments in it.
    #[test]
    fn changing_keywords_keeps_the_comments_in_the_list() {
        let commented = "[transcription]\nkeywords = [\n  # people\n  \"Anna\", # boss\n  \"Bo\",\n  # tools\n  \"ostt\", # this\n]\n";
        let change = |content: &str, keywords: &[&str]| {
            let keywords: Vec<String> = keywords.iter().map(ToString::to_string).collect();
            let updated = edited(content, |doc| set_keywords(doc, &keywords).unwrap());
            let config: toml::Table = updated.parse().unwrap();
            let saved: Vec<&str> = config["transcription"]["keywords"]
                .as_array()
                .unwrap()
                .iter()
                .map(|keyword| keyword.as_str().unwrap())
                .collect();
            assert_eq!(saved, keywords, "{updated}");
            updated
        };

        // A new word goes last, after the comment on the line before it.
        assert_eq!(
            change(commented, &["Anna", "Bo", "ostt", "api"]),
            commented.replace("# this\n", "# this\n  \"api\",\n")
        );
        // A removed word takes the comment behind it along, and no other.
        assert_eq!(
            change(commented, &["Bo", "ostt"]),
            commented.replace("  \"Anna\", # boss\n", "")
        );
        assert_eq!(
            change(commented, &["Anna", "ostt"]),
            commented.replace("  \"Bo\",\n", "")
        );
        assert_eq!(
            change(commented, &["Anna", "Bo"]),
            commented.replace("  \"ostt\", # this\n", "")
        );

        // Lists on one line, without a last comma, or with a comma-less comment.
        let inline = "[transcription]\nkeywords = [\"a\", \"b\"]\n";
        assert_eq!(
            change(inline, &["a", "b", "c"]),
            inline.replace("\"b\"", "\"b\", \"c\"")
        );
        assert_eq!(change(inline, &["b"]), inline.replace("\"a\", ", ""));
        assert_eq!(change(inline, &["a"]), inline.replace(", \"b\"", ""));
        let no_comma = "[transcription]\nkeywords = [\n  \"a\",\n  \"b\" # last\n]\n";
        assert_eq!(
            change(no_comma, &["a", "b", "c", "d"]),
            no_comma.replace("\"b\" # last\n", "\"b\", # last\n  \"c\",\n  \"d\",\n")
        );
        change(no_comma, &["a"]);
        change(
            "[transcription]\nkeywords = [\"a\", # x\n \"b\", \"c\" # y\n , \"d\"]\n",
            &["a", "d", "e"],
        );
        change(
            "[transcription]\nkeywords = [\n # none yet\n]\n",
            &["a", "b"],
        );
    }

    #[test]
    fn an_empty_keyword_list_removes_the_key_but_not_the_selection() {
        let content = "[transcription]\nprovider = \"a\"\nmodel = \"b\"\nkeywords = [\"x\"]\n";
        let updated = edited(content, |doc| set_keywords(doc, &[]).unwrap());
        assert_eq!(
            updated,
            "[transcription]\nprovider = \"a\"\nmodel = \"b\"\n"
        );
    }

    /// Saving rules used to delete all of [text] and rewrite it, losing the
    /// comments next to rules the user kept.
    #[test]
    fn saving_replace_rules_keeps_kept_rules_with_their_comments() {
        let updated = edited(CONFIG, |doc| {
            set_replace_rules(doc, &rules(&[("ostt", "OSTT"), ("k8s", "Kubernetes")])).unwrap()
        });
        assert!(
            updated.contains("# Brand spelling\n\"ostt\" = \"OSTT\"\n"),
            "{updated}"
        );
        assert!(updated.contains("k8s = \"Kubernetes\"\n"), "{updated}");
        assert!(!updated.contains("\"api\""), "{updated}");
        assert!(updated.contains("# Switched for meetings"));
        assert!(updated.contains("width = 90 # wide enough for the waveform"));
    }

    #[test]
    fn changing_a_rule_target_keeps_its_place() {
        let updated = edited(CONFIG, |doc| {
            set_replace_rules(doc, &rules(&[("ostt", "Ostt"), ("api", "API")])).unwrap()
        });
        assert!(updated.contains("# Brand spelling\n\"ostt\" = \"Ostt\"\n\"api\" = \"API\"\n"));
    }

    #[test]
    fn first_replace_rule_adds_a_text_replace_section_without_an_empty_text_header() {
        let updated = edited("[audio]\ndevice = \"default\"\n", |doc| {
            set_replace_rules(doc, &rules(&[("ostt", "OSTT")])).unwrap()
        });
        assert!(
            updated.contains("[text.replace]\nostt = \"OSTT\"\n"),
            "{updated}"
        );
        assert!(!updated.contains("[text]\n"), "{updated}");
    }

    #[test]
    fn removing_every_rule_removes_the_section_and_nothing_else() {
        let updated = edited(CONFIG, |doc| {
            set_replace_rules(doc, &IndexMap::new()).unwrap()
        });
        assert!(!updated.contains("[text"), "{updated}");
        assert!(updated.contains("[transcription]\n# Switched for meetings"));
        assert!(updated.contains("[popup]"));
    }

    #[test]
    fn rules_with_quotes_and_backslashes_round_trip() {
        let tricky = rules(&[("say \"hi\"", r"C:\path")]);
        let updated = edited("", |doc| set_replace_rules(doc, &tricky).unwrap());
        let config: crate::config::OsttConfig =
            toml::from_str(&format!("[audio]\ndevice = \"default\"\n{updated}")).unwrap();
        assert_eq!(config.text.replace, tricky);
    }
}
