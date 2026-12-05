//! Input rules shared by the server, which enforces them, and the apps, which
//! check input before sending so people see problems immediately.

use crate::{
    CHANNEL_NAME_MAX, DEVICE_LABEL_MAX, GIF_TAG_MAX_CHARS, GIF_TAGS_MAX, GROUP_NAME_MAX_CHARS,
    MESSAGE_MAX_CHARS, PASSWORD_MAX, PASSWORD_MIN, SEARCH_QUERY_MAX_CHARS, SERVER_NAME_MAX,
    TOPIC_MAX_CHARS, USERNAME_MAX, USERNAME_MIN,
};

/// A rule was broken; the text explains it to a person.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct Invalid(pub &'static str);

type Checked<T> = Result<T, Invalid>;

/// Longest GIF tag input looked at, before splitting it into tags: eight
/// tags of 24 characters leave plenty of room for separators.
const GIF_TAGS_INPUT_MAX_BYTES: usize = 1024;

/// Characters that turn the direction of the text around them: embeddings,
/// overrides, and isolates. They can make text read differently from how it
/// is stored, so they are refused everywhere people type.
pub fn is_bidi_control(c: char) -> bool {
    matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

/// Invisible characters with no place in a name or a one-line text: the
/// direction controls above, direction marks, zero-width spaces, line
/// separators, fillers that look like nothing, and other formatting codes.
/// The joiners and variation selectors emoji are built from stay allowed.
pub fn is_invisible(c: char) -> bool {
    is_bidi_control(c)
        || matches!(
            c,
            '\u{00AD}'
                | '\u{034F}'
                | '\u{061C}'
                | '\u{115F}'
                | '\u{1160}'
                | '\u{17B4}'
                | '\u{17B5}'
                | '\u{180E}'
                | '\u{200B}'
                | '\u{200E}'
                | '\u{200F}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{2060}'..='\u{2064}'
                | '\u{206A}'..='\u{206F}'
                | '\u{3164}'
                | '\u{FEFF}'
                | '\u{FFA0}'
                | '\u{FFF9}'..='\u{FFFB}'
                | '\u{1D173}'..='\u{1D17A}'
                | '\u{E0001}'
        )
}

/// Control or invisible characters in a one-line text such as a topic.
fn has_hidden(text: &str) -> bool {
    text.chars().any(|c| c.is_control() || is_invisible(c))
}

pub fn username(raw: &str) -> Checked<String> {
    let name = raw.trim();
    let valid = (USERNAME_MIN..=USERNAME_MAX).contains(&name.len())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'));
    if valid {
        Ok(name.to_owned())
    } else {
        Err(Invalid(
            "Usernames are 2–32 characters: letters, digits, '_', '-' or '.'.",
        ))
    }
}

pub fn password(password: &str) -> Checked<()> {
    let length = password.chars().count();
    if length < PASSWORD_MIN {
        Err(Invalid("Passwords need at least 12 characters."))
    } else if length > PASSWORD_MAX {
        Err(Invalid("That password is too long."))
    } else {
        Ok(())
    }
}

/// Lowercases and joins words with '-': "Game Night" becomes "game-night".
pub fn channel_name(raw: &str) -> Checked<String> {
    let name = raw
        .trim()
        .trim_start_matches('#')
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("-");
    let valid = (1..=CHANNEL_NAME_MAX).contains(&name.len())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_'));
    if valid {
        Ok(name)
    } else {
        Err(Invalid(
            "Channel names are 1–32 characters: letters, digits, '-' or '_'.",
        ))
    }
}

pub fn topic(raw: &str) -> Checked<String> {
    let topic = raw.trim();
    if topic.chars().count() > TOPIC_MAX_CHARS || has_hidden(topic) {
        Err(Invalid(
            "Topics are one line of at most 200 characters, with no invisible characters.",
        ))
    } else {
        Ok(topic.to_owned())
    }
}

pub fn group_name(raw: &str) -> Checked<String> {
    let name = raw.trim();
    if name.chars().count() > GROUP_NAME_MAX_CHARS || has_hidden(name) {
        Err(Invalid(
            "Group names are one line of at most 40 characters, with no invisible characters.",
        ))
    } else {
        Ok(name.to_owned())
    }
}

pub fn server_name(raw: &str) -> Checked<String> {
    let name = raw.trim();
    if name.is_empty() || name.chars().count() > SERVER_NAME_MAX || has_hidden(name) {
        Err(Invalid(
            "Server names are 1–40 characters on one line, with no invisible characters.",
        ))
    } else {
        Ok(name.to_owned())
    }
}

/// Trailing whitespace is dropped. A message may be empty only when it
/// carries attachments. Newlines and tabs are fine, as are the invisible
/// joiners emoji need and the marks right-to-left writing uses, but not
/// other control characters or direction overrides.
pub fn message_body(raw: &str, has_attachments: bool) -> Checked<String> {
    let body = raw.trim_end();
    if body.trim().is_empty() && !has_attachments {
        return Err(Invalid("The message is empty."));
    }
    if body.chars().count() > MESSAGE_MAX_CHARS {
        return Err(Invalid("Messages can be at most 4000 characters."));
    }
    let hidden = |c: char| (c.is_control() && c != '\n' && c != '\t') || is_bidi_control(c);
    if body.chars().any(hidden) {
        return Err(Invalid("The message contains hidden control characters."));
    }
    Ok(body.to_owned())
}

pub fn device_label(raw: &str) -> String {
    let label: String = raw
        .chars()
        .filter(|c| !c.is_control() && !is_invisible(*c))
        .take(DEVICE_LABEL_MAX)
        .collect();
    label.trim().to_owned()
}

/// Reactions must be a single emoji the shared emoji list knows.
pub fn reaction(raw: &str) -> Checked<&str> {
    if raw.len() <= 64 && emojis::get(raw).is_some() {
        Ok(raw)
    } else {
        Err(Invalid("Reactions must be a single emoji."))
    }
}

/// Lowercase, deduplicated tags of letters, digits, and '-'.
pub fn gif_tags(raw: &[String]) -> Checked<Vec<String>> {
    let count = Invalid("Give a GIF 1–8 tags so people can find it.");
    // Anything longer can't be eight short tags; refusing it early keeps the
    // work below small whatever is sent.
    if raw.len() > GIF_TAGS_INPUT_MAX_BYTES
        || raw.iter().map(String::len).sum::<usize>() > GIF_TAGS_INPUT_MAX_BYTES
    {
        return Err(count);
    }
    let mut tags: Vec<String> = Vec::new();
    for tag in raw.iter().flat_map(|tag| tag.split([',', ' '])) {
        let tag = tag.trim().trim_start_matches('#').to_lowercase();
        if tag.is_empty() {
            continue;
        }
        if tag.chars().count() > GIF_TAG_MAX_CHARS
            || !tag.chars().all(|c| c.is_alphanumeric() || c == '-')
        {
            return Err(Invalid(
                "Tags are single words of letters, digits, or '-', up to 24 characters.",
            ));
        }
        if !tags.contains(&tag) {
            if tags.len() == GIF_TAGS_MAX {
                return Err(count);
            }
            tags.push(tag);
        }
    }
    if tags.is_empty() {
        return Err(count);
    }
    Ok(tags)
}

pub fn search_query(raw: &str) -> Checked<String> {
    let query = raw.trim();
    if query.is_empty() || query.chars().count() > SEARCH_QUERY_MAX_CHARS {
        return Err(Invalid("Search for 1–100 characters."));
    }
    Ok(query.to_owned())
}

/// Usernames mentioned with `@name` in a message, lowercased.
pub fn mentions(body: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut rest = body;
    while let Some(at) = rest.find('@') {
        let preceded_by_word = rest[..at]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_alphanumeric());
        rest = &rest[at + 1..];
        let name: String = rest
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
            .collect();
        let name = name.trim_end_matches('.');
        if !preceded_by_word && name.len() >= USERNAME_MIN {
            let name = name.to_ascii_lowercase();
            if !found.contains(&name) {
                found.push(name);
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_names_are_normalized() {
        assert_eq!(
            channel_name("  Game Night ").ok(),
            Some("game-night".into())
        );
        assert_eq!(channel_name("#memes").ok(), Some("memes".into()));
        assert!(channel_name("").is_err());
        assert!(channel_name("no/slashes").is_err());
        assert!(channel_name(&"x".repeat(33)).is_err());
    }

    #[test]
    fn usernames_are_validated() {
        assert_eq!(username(" ann.e_2 ").ok(), Some("ann.e_2".into()));
        assert!(username("a").is_err());
        assert!(username("has space").is_err());
        assert!(username("émile").is_err());
    }

    #[test]
    fn message_bodies() {
        assert_eq!(message_body("hi  \n", false).ok(), Some("hi".into()));
        assert!(message_body("   ", false).is_err());
        assert_eq!(message_body("", true).ok(), Some(String::new()));
        assert!(message_body("bell\u{7}", false).is_err());
        assert!(message_body("tab\tand\nnewline", false).is_ok());
    }

    #[test]
    fn reactions_are_single_emoji() {
        assert!(reaction("👍").is_ok());
        assert!(reaction("👍🏽").is_ok());
        assert!(reaction("❤️").is_ok());
        assert!(reaction("👍👍").is_err());
        assert!(reaction("lol").is_err());
        assert!(reaction("").is_err());
    }

    #[test]
    fn gif_tags_are_cleaned() {
        assert_eq!(
            gif_tags(&["Cat, #funny cat".into()]).ok(),
            Some(vec!["cat".into(), "funny".into()])
        );
        assert!(gif_tags(&[]).is_err());
        assert!(gif_tags(&["no/slash".into()]).is_err());
        let eight = "a b c d e f g h a b".to_string();
        assert_eq!(gif_tags(&[eight]).map(|tags| tags.len()), Ok(8));
        assert!(gif_tags(&["a b c d e f g h i".into()]).is_err());
        // A huge request is refused without looking at every word.
        let flood = (0..200_000).map(|n| format!("{n} ")).collect::<String>();
        assert!(gif_tags(&[flood]).is_err());
        assert!(gif_tags(&vec![String::new(); 100_000]).is_err());
    }

    #[test]
    fn direction_overrides_and_invisible_characters_are_refused() {
        // "photo" + right-to-left override: shown as "photo" reversed.
        assert!(topic("photo\u{202E}gpj.exe").is_err());
        assert!(group_name("team\u{2067}x").is_err());
        assert!(server_name("Fire\u{200B}").is_err());
        assert!(topic("one\u{2028}two").is_err(), "one line only");
        assert!(group_name("\u{3164}").is_err(), "a blank-looking filler");
        assert!(message_body("hi \u{202D}there", false).is_err());
        assert!(message_body("x\u{2069}", false).is_err());
        assert_eq!(device_label("Phone\u{202E}"), "Phone");
        // Emoji built with joiners and variation selectors are fine.
        let family = "👨\u{200D}👩\u{200D}👧";
        assert!(topic(family).is_ok());
        assert!(group_name("❤\u{FE0F} crew").is_ok());
        assert!(message_body(family, false).is_ok());
        // Right-to-left writing keeps its marks in messages.
        assert!(message_body("שלום\u{200F} world", false).is_ok());
    }

    #[test]
    fn mentions_are_found() {
        assert_eq!(
            mentions("hey @Ann and @bob.k, mail me@example.com @a @ann"),
            vec!["ann", "bob.k"]
        );
    }
}
