//! The emoji picker's contents, search, skin tones, and the suggestions
//! shown while typing `:shortcode` or `@name`.

use emojis::{Emoji, Group, SkinTone};

pub const COLUMNS: usize = 8;
const SUGGESTIONS: usize = 6;
pub const DEFAULT_QUICK: [&str; 3] = ["👍", "❤️", "😂"];

pub struct Section {
    pub header: String,
    pub emoji: Vec<(String, String)>,
}

fn group_name(group: Group) -> &'static str {
    match group {
        Group::SmileysAndEmotion => "SMILEYS",
        Group::PeopleAndBody => "PEOPLE",
        Group::AnimalsAndNature => "ANIMALS AND NATURE",
        Group::FoodAndDrink => "FOOD AND DRINK",
        Group::TravelAndPlaces => "TRAVEL AND PLACES",
        Group::Activities => "ACTIVITIES",
        Group::Objects => "OBJECTS",
        Group::Symbols => "SYMBOLS",
        Group::Flags => "FLAGS",
    }
}

/// 0 is the default yellow; 1–5 are light to dark.
pub fn tone(index: i32) -> Option<SkinTone> {
    match index {
        1 => Some(SkinTone::Light),
        2 => Some(SkinTone::MediumLight),
        3 => Some(SkinTone::Medium),
        4 => Some(SkinTone::MediumDark),
        5 => Some(SkinTone::Dark),
        _ => None,
    }
}

fn toned(emoji: &'static Emoji, skin: Option<SkinTone>) -> &'static str {
    skin.and_then(|skin| emoji.with_skin_tone(skin))
        .unwrap_or(emoji)
        .as_str()
}

fn listed(emoji: &'static Emoji) -> bool {
    // Skin-tone variants are reached through the tone choice instead.
    emoji
        .skin_tone()
        .is_none_or(|tone| tone == SkinTone::Default)
}

/// Every emoji, grouped, with recently used ones first.
pub fn sections(recent: &[String], skin: i32) -> Vec<Section> {
    let skin = tone(skin);
    let mut sections = Vec::new();
    if !recent.is_empty() {
        sections.push(Section {
            header: "RECENTLY USED".into(),
            emoji: recent
                .iter()
                .map(|emoji| {
                    let name = emojis::get(emoji).map_or("", Emoji::name).to_owned();
                    (emoji.clone(), name)
                })
                .collect(),
        });
    }
    for group in Group::iter() {
        sections.push(Section {
            header: group_name(group).into(),
            emoji: group
                .emojis()
                .filter(|emoji| listed(emoji))
                .map(|emoji| (toned(emoji, skin).to_owned(), emoji.name().to_owned()))
                .collect(),
        });
    }
    sections
}

/// Emoji whose name or shortcode contains every word of `query`.
pub fn search(query: &str, skin: i32) -> Vec<Section> {
    let words: Vec<String> = query
        .split_whitespace()
        .map(|word| word.trim_matches(':').to_lowercase())
        .filter(|word| !word.is_empty())
        .collect();
    if words.is_empty() {
        return Vec::new();
    }
    let skin = tone(skin);
    let found: Vec<(String, String)> = emojis::iter()
        .filter(|emoji| listed(emoji))
        .filter(|emoji| {
            words.iter().all(|word| {
                emoji.name().contains(word.as_str())
                    || emoji.shortcodes().any(|code| code.contains(word.as_str()))
            })
        })
        .map(|emoji| (toned(emoji, skin).to_owned(), emoji.name().to_owned()))
        .collect();
    if found.is_empty() {
        return Vec::new();
    }
    vec![Section {
        header: String::new(),
        emoji: found,
    }]
}

/// Put an emoji at the front of the recently used list.
pub fn remember(recent: &mut Vec<String>, emoji: &str) {
    recent.retain(|existing| existing != emoji);
    recent.insert(0, emoji.to_owned());
    recent.truncate(24);
}

/// The quick reactions offered on hover: the most recently used, topped up
/// with the defaults.
pub fn quick(recent: &[String]) -> Vec<String> {
    let mut quick: Vec<String> = recent.iter().take(3).cloned().collect();
    for default in DEFAULT_QUICK {
        if quick.len() < 3 && !quick.iter().any(|emoji| emoji == default) {
            quick.push(default.into());
        }
    }
    quick
}

pub struct Suggestion {
    pub label: String,
    pub detail: String,
    pub replacement: String,
    pub emoji: bool,
}

/// The word being typed at the end of the draft, if it starts with `marker`.
fn trailing_word(draft: &str, marker: char) -> Option<(&str, &str)> {
    // Spaces such as U+00A0 or U+3000 take more than one byte.
    let start = draft
        .char_indices()
        .rfind(|(_, c)| c.is_whitespace())
        .map_or(0, |(at, c)| at + c.len_utf8());
    let word = &draft[start..];
    let rest = word.strip_prefix(marker)?;
    Some((&draft[..start], rest))
}

/// Completions for `:smi` (emoji) or `@bi` (members) at the end of a draft.
pub fn suggestions(draft: &str, members: &[String], skin: i32) -> Vec<Suggestion> {
    if let Some((before, partial)) = trailing_word(draft, ':')
        && partial.chars().count() >= 2
        && !partial.contains(':')
    {
        let partial = partial.to_lowercase();
        let skin = tone(skin);
        let mut found: Vec<(usize, &'static Emoji, &'static str)> = emojis::iter()
            .filter(|emoji| listed(emoji))
            .filter_map(|emoji| {
                emoji
                    .shortcodes()
                    .filter_map(|code| {
                        let rank = if code == partial {
                            0
                        } else if code.starts_with(partial.as_str()) {
                            1
                        } else if code.contains(partial.as_str()) {
                            2
                        } else {
                            return None;
                        };
                        Some((rank * 100 + code.len(), emoji, code))
                    })
                    .min_by_key(|(rank, ..)| *rank)
            })
            .collect();
        found.sort_by_key(|(rank, ..)| *rank);
        return found
            .into_iter()
            .take(SUGGESTIONS)
            .map(|(_, emoji, code)| {
                let glyph = toned(emoji, skin);
                Suggestion {
                    label: glyph.into(),
                    detail: format!(":{code}:"),
                    replacement: format!("{before}{glyph} "),
                    emoji: true,
                }
            })
            .collect();
    }
    if let Some((before, partial)) = trailing_word(draft, '@') {
        let partial = partial.to_lowercase();
        let mut names: Vec<&String> = members
            .iter()
            .filter(|name| name.to_lowercase().starts_with(&partial))
            .collect();
        names.sort_by_key(|name| name.to_lowercase());
        let mut found: Vec<Suggestion> = names
            .into_iter()
            .take(SUGGESTIONS)
            .map(|name| Suggestion {
                label: format!("@{name}"),
                detail: String::new(),
                replacement: format!("{before}@{name} "),
                emoji: false,
            })
            .collect();
        if "everyone".starts_with(&partial) && found.len() < SUGGESTIONS {
            found.push(Suggestion {
                label: "@everyone".into(),
                detail: "Notify everyone here".into(),
                replacement: format!("{before}@everyone "),
                emoji: false,
            });
        }
        return found;
    }
    Vec::new()
}

/// Emoticons people type, and the shortcode of the emoji each becomes. Only
/// ones that rarely mean anything else: no `B)` (a list item) or `D:` (a
/// drive).
const EMOTICONS: [(&str, &str); 37] = [
    (":)", "slightly_smiling_face"),
    (":-)", "slightly_smiling_face"),
    ("=)", "slightly_smiling_face"),
    (":D", "smiley"),
    (":-D", "smiley"),
    ("=D", "smiley"),
    ("xD", "laughing"),
    ("XD", "laughing"),
    (";)", "wink"),
    (";-)", "wink"),
    (":(", "slightly_frowning_face"),
    (":-(", "slightly_frowning_face"),
    ("=(", "slightly_frowning_face"),
    (":'(", "cry"),
    (":')", "smiling_face_with_tear"),
    ("T_T", "sob"),
    (":P", "stuck_out_tongue"),
    (":p", "stuck_out_tongue"),
    (":-P", "stuck_out_tongue"),
    (":-p", "stuck_out_tongue"),
    (";P", "stuck_out_tongue_winking_eye"),
    (";p", "stuck_out_tongue_winking_eye"),
    (":O", "open_mouth"),
    (":o", "open_mouth"),
    (":-O", "open_mouth"),
    (":-o", "open_mouth"),
    (":|", "neutral_face"),
    (":-|", "neutral_face"),
    ("-_-", "expressionless"),
    (":/", "confused"),
    (":-/", "confused"),
    (":*", "kissing"),
    (":-*", "kissing"),
    (">:(", "angry"),
    ("^_^", "blush"),
    ("<3", "heart"),
    ("</3", "broken_heart"),
];

/// Turn what people type into emoji as a message is sent: complete
/// `:shortcodes:`, and emoticons such as `:D` or `<3` standing on their own.
/// Text between backticks is code and stays as typed.
pub fn expand(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for (index, line) in text.split('\n').enumerate() {
        if index > 0 {
            out.push('\n');
        }
        // Code spans as the message renderer finds them: from a backtick to
        // the next one on the same line, with something in between.
        let mut rest = line;
        loop {
            let span = rest.find('`').and_then(|open| {
                let length = rest[open + 1..].find('`')?;
                Some((open, open + 1 + length + 1, length))
            });
            match span {
                Some((open, close, length)) if length > 0 => {
                    out.push_str(&emoticons(&shortcodes(&rest[..open])));
                    out.push_str(&rest[open..close]);
                    rest = &rest[close..];
                }
                Some((open, ..)) => {
                    out.push_str(&emoticons(&shortcodes(&rest[..=open])));
                    rest = &rest[open + 1..];
                }
                None => {
                    out.push_str(&emoticons(&shortcodes(rest)));
                    break;
                }
            }
        }
    }
    out
}

/// Replace complete `:shortcodes:` with their emoji, as people often type
/// them out in full.
fn shortcodes(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(':') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let code_end =
            after.find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '+' | '-')));
        match code_end {
            Some(end) if end > 0 && after[end..].starts_with(':') => {
                if let Some(emoji) = emojis::get_by_shortcode(&after[..end]) {
                    out.push_str(emoji.as_str());
                    rest = &after[end + 1..];
                    continue;
                }
                out.push(':');
                rest = after;
            }
            _ => {
                out.push(':');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// Replace emoticons that are a word of their own, allowing the punctuation
/// that ends a sentence after them.
fn emoticons(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for piece in text.split_inclusive(char::is_whitespace) {
        let word = piece.trim_end_matches(char::is_whitespace);
        let space = &piece[word.len()..];
        let bare = word.trim_end_matches(['.', ',', '!', '?']);
        let found = [word, bare].into_iter().find_map(|candidate| {
            EMOTICONS
                .iter()
                .find(|(emoticon, _)| *emoticon == candidate)
                .and_then(|(_, code)| emojis::get_by_shortcode(code))
                .map(|emoji| (candidate.len(), emoji.as_str()))
        });
        match found {
            Some((length, emoji)) => {
                out.push_str(emoji);
                out.push_str(&word[length..]);
            }
            None => out.push_str(word),
        }
        out.push_str(space);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortcode_suggestions() {
        let found = suggestions("so :jo", &[], 0);
        assert!(!found.is_empty());
        assert_eq!(found[0].label, "😂");
        assert_eq!(found[0].replacement, "so 😂 ");
        assert!(suggestions("time 10:3", &[], 0).is_empty());
        assert!(suggestions("plain words", &[], 0).is_empty());
    }

    #[test]
    fn wide_spaces_end_a_word() {
        assert_eq!(
            trailing_word("hi\u{a0}:smi", ':'),
            Some(("hi\u{a0}", "smi"))
        );
        assert_eq!(trailing_word("\u{3000}@bi", '@'), Some(("\u{3000}", "bi")));
        assert_eq!(trailing_word("x\u{3000}", ':'), None);
        assert!(suggestions("so\u{3000}:jo", &[], 0).iter().any(|s| s.emoji));
        assert!(suggestions("\u{a0}", &[], 0).is_empty());
    }

    #[test]
    fn mention_suggestions() {
        let members = vec![
            "birch".to_string(),
            "Bianca".to_string(),
            "cedar".to_string(),
        ];
        let found = suggestions("hey @bi", &members, 0);
        let labels: Vec<&str> = found.iter().map(|s| s.label.as_str()).collect();
        assert_eq!(labels, ["@Bianca", "@birch"]);
        assert_eq!(found[1].replacement, "hey @birch ");
    }

    #[test]
    fn complete_shortcodes_expand() {
        assert_eq!(
            expand("nice :+1: at 10:30 :nope:"),
            "nice 👍 at 10:30 :nope:"
        );
    }

    #[test]
    fn emoticons_become_emoji() {
        assert_eq!(expand(":D"), "😃");
        assert_eq!(expand("hi :) see you :P"), "hi 🙂 see you 😛");
        assert_eq!(expand("thanks <3, bye :(!"), "thanks ❤️, bye 🙁!");
        assert_eq!(
            expand("two\nlines :D\n:'(  spaced"),
            "two\nlines 😃\n😢  spaced"
        );
        // Only on their own: not in words, links, times, or lists.
        assert_eq!(
            expand("a:D https://example.com/:P 10:30 B) 1<3 :Dx"),
            "a:D https://example.com/:P 10:30 B) 1<3 :Dx"
        );
        // Code stays as typed, on either side of it.
        assert_eq!(expand("`:D` and :D `:+1:`:+1:"), "`:D` and 😃 `:+1:`👍");
        // A lone backtick isn't code.
        assert_eq!(expand("` :D"), "` 😃");
        assert_eq!(expand("`` :D"), "`` 😃");
    }

    #[test]
    fn every_emoticon_has_an_emoji() {
        for (emoticon, code) in EMOTICONS {
            assert!(
                emojis::get_by_shortcode(code).is_some(),
                "{emoticon} → {code}"
            );
        }
    }

    #[test]
    fn skin_tones_and_recent() {
        let sections = sections(&["🔥".into()], 3);
        assert_eq!(sections[0].header, "RECENTLY USED");
        let people = sections.iter().find(|s| s.header == "PEOPLE").unwrap();
        assert!(people.emoji.iter().any(|(emoji, _)| emoji == "👍🏽"));
        let mut recent = vec!["a".to_string(), "b".to_string()];
        remember(&mut recent, "b");
        assert_eq!(recent, ["b", "a"]);
        assert_eq!(quick(&["🔥".into()]), ["🔥", "👍", "❤️"]);
        assert!(!search("thumbs", 0).is_empty());
    }
}
