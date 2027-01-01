use indexmap::IndexMap;
use regex::Regex;

pub(crate) fn apply_replace(
    text: &str,
    replace_rules: &IndexMap<String, String>,
) -> anyhow::Result<String> {
    if replace_rules.is_empty() {
        return Ok(text.to_string());
    }

    let ends_word = Regex::new(r"[\p{Alphabetic}\p{N}_]\p{M}*$")?;
    let rules = replace_rules
        .iter()
        .map(|(source, target)| {
            if source.trim().is_empty() {
                anyhow::bail!("Text replace source must not be empty.");
            }
            Ok(Rule {
                matcher: Regex::new(&format!(r"(?i)^{}", regex::escape(source)))?,
                target,
                starts_word: source.chars().next().is_some_and(is_word_char),
                // Accents written as their own characters belong to the letter.
                ends_word: ends_word.is_match(source),
            })
        })
        .collect::<anyhow::Result<Vec<_>>>()?;

    let mut output = String::with_capacity(text.len());
    let mut index = 0;
    while index < text.len() {
        if let Some((target, end)) = find_replace(text, index, &rules) {
            output.push_str(target);
            index = end;
            continue;
        }

        let next = next_char_boundary(text, index);
        output.push_str(&text[index..next]);
        index = next;
    }

    Ok(output)
}

struct Rule<'a> {
    matcher: Regex,
    target: &'a str,
    /// Whether the source starts and ends in a letter or digit. On such a side
    /// it must not match inside a larger word; a sign or space can follow or
    /// precede a word directly.
    starts_word: bool,
    ends_word: bool,
}

fn find_replace<'a>(text: &str, index: usize, rules: &[Rule<'a>]) -> Option<(&'a str, usize)> {
    let rest = &text[index..];
    let left_boundary = is_left_boundary(text, index);
    for rule in rules {
        if rule.starts_word && !left_boundary {
            continue;
        }
        let Some(found) = rule.matcher.find(rest) else {
            continue;
        };
        let end = index + found.end();
        if !rule.ends_word || is_right_boundary(text, end) {
            return Some((rule.target, end));
        }
    }
    None
}

fn is_left_boundary(text: &str, index: usize) -> bool {
    index == 0 || !text[..index].chars().next_back().is_some_and(is_word_char)
}

fn is_right_boundary(text: &str, index: usize) -> bool {
    index == text.len() || !text[index..].chars().next().is_some_and(is_word_char)
}

fn is_word_char(ch: char) -> bool {
    ch == '_' || ch.is_alphanumeric()
}

fn next_char_boundary(text: &str, index: usize) -> usize {
    index + text[index..].chars().next().map_or(0, char::len_utf8)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn replace_rules(entries: &[(&str, &str)]) -> IndexMap<String, String> {
        entries
            .iter()
            .map(|(from, to)| (from.to_string(), to.to_string()))
            .collect()
    }

    #[test]
    fn applies_literal_case_insensitive_replace() {
        let result = apply_replace(
            "open ai api is useful",
            &replace_rules(&[("api", "API"), ("open ai", "OpenAI")]),
        )
        .unwrap();

        assert_eq!(result, "OpenAI API is useful");
    }

    #[test]
    fn avoids_replacing_inside_larger_words() {
        let result = apply_replace("capital api", &replace_rules(&[("api", "API")])).unwrap();

        assert_eq!(result, "capital API");
    }

    #[test]
    fn applies_phrases_before_punctuation() {
        let result =
            apply_replace("Vox type.", &replace_rules(&[("vox type", "Voxtype")])).unwrap();

        assert_eq!(result, "Voxtype.");
    }

    #[test]
    fn uses_config_order_for_overlapping_replace_rules() {
        let result = apply_replace(
            "open ai api",
            &replace_rules(&[("open ai", "OpenAI"), ("open ai api", "OpenAI API")]),
        )
        .unwrap();

        assert_eq!(result, "OpenAI api");
    }

    #[test]
    fn does_not_reprocess_replace_output() {
        let result =
            apply_replace("ostt", &replace_rules(&[("ostt", "api"), ("api", "API")])).unwrap();

        assert_eq!(result, "api");
    }

    /// A boundary keeps a rule out of larger words, so it only matters where the
    /// rule itself ends in a letter or digit. Dictated signs often follow a
    /// word directly.
    #[test]
    fn replaces_signs_and_spaces_next_to_a_word() {
        let rules = replace_rules(&[
            (" comma", ","),
            ("(tm)", "™"),
            (".net", ".NET"),
            ("new line ", "\n"),
        ]);
        for (text, expected) in [
            ("hello comma world", "hello, world"),
            ("ostt(tm) works", "ostt™ works"),
            ("asp.net", "asp.NET"),
            ("first new line second", "first \nsecond"),
            // The side that is a letter still needs a boundary.
            ("hello commander", "hello commander"),
            ("asp.network", "asp.network"),
            ("renew line up", "renew line up"),
        ] {
            assert_eq!(apply_replace(text, &rules).unwrap(), expected);
        }
    }

    /// An accent written as its own character belongs to the letter before it.
    #[test]
    fn a_word_ending_in_a_combining_accent_is_still_a_word() {
        let rules = replace_rules(&[("cafe\u{301}", "X"), ("தமிழ்", "Y")]);
        for text in ["cafe\u{301}teria", "தமிழ்நாடு"] {
            assert_eq!(apply_replace(text, &rules).unwrap(), text);
        }
        assert_eq!(apply_replace("cafe\u{301} தமிழ்.", &rules).unwrap(), "X Y.");
    }

    #[test]
    fn uses_unicode_aware_boundaries() {
        let result = apply_replace("räksmörgås api", &replace_rules(&[("api", "API")])).unwrap();

        assert_eq!(result, "räksmörgås API");
    }
}
