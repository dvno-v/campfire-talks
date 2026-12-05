//! Turning message text into what the UI draws: safe markup for formatting,
//! links, mentions, and spoilers; plus names, colours, and dates.

use chrono::{DateTime, Local, TimeZone};

/// Colours for avatars, picked by name so a person keeps theirs everywhere.
const TONES: [u32; 8] = [
    0xd9574a, 0xe07b30, 0xc99a2e, 0x5fae63, 0x3f9e94, 0x4f8ccf, 0x8a6fca, 0xc4609a,
];

pub fn tone(name: &str) -> slint::Color {
    let hash = name.to_lowercase().bytes().fold(0u32, |hash, byte| {
        hash.wrapping_mul(31).wrapping_add(u32::from(byte))
    });
    slint::Color::from_argb_encoded(0xff00_0000 | TONES[hash as usize % TONES.len()])
}

/// Up to two letters: the starts of the first two words of a name, where
/// '.', '_', and '-' also separate words.
pub fn initials(name: &str) -> String {
    let letters: String = name
        .split(|c: char| c.is_whitespace() || matches!(c, '.' | '_' | '-'))
        .filter_map(|word| word.chars().find(|c| c.is_alphanumeric()))
        .take(2)
        .flat_map(char::to_uppercase)
        .collect();
    if letters.is_empty() {
        "?".into()
    } else {
        letters
    }
}

fn local(timestamp: i64) -> Option<DateTime<Local>> {
    Local.timestamp_opt(timestamp, 0).single()
}

pub fn clock(timestamp: i64) -> String {
    local(timestamp).map_or_else(String::new, |time| time.format("%H:%M").to_string())
}

/// "Today", "Yesterday", or a full date.
pub fn day(timestamp: i64) -> String {
    let Some(time) = local(timestamp) else {
        return String::new();
    };
    let today = Local::now().date_naive();
    let date = time.date_naive();
    if date == today {
        "Today".into()
    } else if Some(date) == today.pred_opt() {
        "Yesterday".into()
    } else {
        time.format("%A, %-d %B %Y").to_string()
    }
}

pub fn same_day(a: i64, b: i64) -> bool {
    match (local(a), local(b)) {
        (Some(a), Some(b)) => a.date_naive() == b.date_naive(),
        _ => false,
    }
}

/// A time for a message header: "14:05" today, "Yesterday at 14:05", or a date.
pub fn moment(timestamp: i64) -> String {
    let Some(time) = local(timestamp) else {
        return String::new();
    };
    let today = Local::now().date_naive();
    let date = time.date_naive();
    if date == today {
        time.format("%H:%M").to_string()
    } else if Some(date) == today.pred_opt() {
        time.format("Yesterday at %H:%M").to_string()
    } else {
        time.format("%-d %b %Y, %H:%M").to_string()
    }
}

pub fn full_time(timestamp: i64) -> String {
    local(timestamp).map_or_else(String::new, |time| {
        time.format("%A, %-d %B %Y at %H:%M").to_string()
    })
}

pub fn short_date(timestamp: i64) -> String {
    local(timestamp).map_or_else(String::new, |time| time.format("%-d %b %Y").to_string())
}

/// How long ago, roughly: "just now", "5 minutes ago", "3 days ago".
pub fn ago(timestamp: i64, now: i64) -> String {
    let seconds = (now - timestamp).max(0);
    let (amount, unit) = match seconds {
        0..60 => return "just now".into(),
        60..3600 => (seconds / 60, "minute"),
        3600..86_400 => (seconds / 3600, "hour"),
        _ => (seconds / 86_400, "day"),
    };
    format!("{amount} {unit}{} ago", if amount == 1 { "" } else { "s" })
}

/// A wait such as "30 seconds", "minute", or "2 hours", to follow "every".
pub fn interval(seconds: u32) -> String {
    let (amount, unit) = match seconds {
        0..60 => (seconds, "second"),
        60..3600 => (seconds / 60, "minute"),
        _ => (seconds / 3600, "hour"),
    };
    if amount == 1 {
        unit.into()
    } else {
        format!("{amount} {unit}s")
    }
}

pub fn bytes(count: u64) -> String {
    const UNITS: [&str; 4] = ["bytes", "KB", "MB", "GB"];
    let mut value = count as f64;
    let mut unit = 0;
    while value >= 1000.0 && unit < UNITS.len() - 1 {
        value /= 1000.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{count} bytes")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// Split off the longest emoji at the start of `text`, if it starts with one.
pub fn leading_emoji(text: &str) -> Option<&str> {
    // Emoji sequences are at most a dozen or so characters long.
    let mut ends: Vec<usize> = text
        .char_indices()
        .map(|(index, _)| index)
        .skip(1)
        .take(16)
        .collect();
    ends.push(text.len());
    ends.into_iter()
        .rev()
        .map(|end| &text[..end])
        .find(|candidate| emojis::get(candidate).is_some())
}

/// Messages made of one to six emoji and nothing else are drawn large.
pub fn is_jumbo(body: &str) -> bool {
    let mut rest = body.trim();
    let mut count = 0;
    while !rest.is_empty() {
        let Some(emoji) = leading_emoji(rest) else {
            return false;
        };
        count += 1;
        rest = rest[emoji.len()..].trim_start();
    }
    (1..=6).contains(&count)
}

/// Safe markup for a message: everything the person typed is escaped, then
/// a small set of formatting is applied on purpose.
pub struct Rendered {
    pub markup: String,
    pub has_spoiler: bool,
}

pub struct Mentions<'a> {
    /// Lowercased usernames that exist on the server.
    pub known: &'a dyn Fn(&str) -> bool,
}

pub fn render(body: &str, mentions: &Mentions<'_>, reveal: bool) -> Rendered {
    let mut out = Renderer {
        out: String::with_capacity(body.len() * 2),
        has_spoiler: false,
        mentions,
        reveal,
    };
    for (index, line) in body.split('\n').enumerate() {
        if index > 0 {
            // A hard line break.
            out.out.push_str("\\\n");
        }
        out.line(line);
    }
    Rendered {
        markup: out.out,
        has_spoiler: out.has_spoiler,
    }
}

struct Renderer<'a, 'b> {
    out: String,
    has_spoiler: bool,
    mentions: &'a Mentions<'b>,
    reveal: bool,
}

/// Inline markers, longest first.
const MARKERS: [&str; 5] = ["||", "**", "~~", "`", "*"];

impl Renderer<'_, '_> {
    fn line(&mut self, line: &str) {
        // Leading spaces would start a code block; keep them as spaces.
        let trimmed = line.trim_start_matches(' ');
        for _ in 0..line.len() - trimmed.len() {
            self.out.push('\u{a0}');
        }
        self.inline(trimmed, true);
    }

    fn inline(&mut self, text: &str, allow_spoiler: bool) {
        let mut rest = text;
        while !rest.is_empty() {
            if let Some((marker, inner, after)) = next_span(rest)
                && (marker != "||" || allow_spoiler)
            {
                self.literal(&rest[..rest.len() - after.len() - inner.len() - 2 * marker.len()]);
                match marker {
                    "`" => {
                        self.out.push('`');
                        // Inside code, only backticks are special; we never
                        // emit them because the span ends at the next one.
                        self.out.push_str(inner);
                        self.out.push('`');
                    }
                    "||" => {
                        self.has_spoiler = true;
                        if self.reveal {
                            self.out.push_str("<font color=\"#b5a798\">");
                            self.inline(inner, false);
                            self.out.push_str("</font>");
                        } else {
                            self.out.push_str("<font color=\"#4a3d32\">");
                            for c in inner.chars() {
                                self.out.push(if c == ' ' { ' ' } else { '█' });
                            }
                            self.out.push_str("</font>");
                        }
                    }
                    "**" | "~~" | "*" => {
                        self.out.push_str(marker);
                        self.inline(inner, allow_spoiler);
                        self.out.push_str(marker);
                    }
                    _ => unreachable!(),
                }
                rest = after;
            } else {
                self.literal(rest);
                rest = "";
            }
        }
    }

    /// Plain text with links and mentions picked out.
    fn literal(&mut self, text: &str) {
        let mut rest = text;
        while !rest.is_empty() {
            let link = ["https://", "http://"]
                .iter()
                .filter_map(|scheme| rest.find(scheme))
                .min();
            let mention = find_mention(rest, self.mentions);
            match (link, mention) {
                (Some(start), mention) if mention.is_none_or(|(at, _)| start < at) => {
                    self.escaped(&rest[..start]);
                    let url = link_at(&rest[start..]);
                    self.out.push('[');
                    self.escaped(url);
                    self.out.push_str("](<");
                    self.out.push_str(url);
                    self.out.push_str(">)");
                    rest = &rest[start + url.len()..];
                }
                (_, Some((start, length))) => {
                    self.escaped(&rest[..start]);
                    self.out.push_str("<font color=\"#f59b55\">**");
                    self.escaped(&rest[start..start + length]);
                    self.out.push_str("**</font>");
                    rest = &rest[start + length..];
                }
                _ => {
                    self.escaped(rest);
                    rest = "";
                }
            }
        }
    }

    fn escaped(&mut self, text: &str) {
        for c in text.chars() {
            if c.is_ascii_punctuation() {
                self.out.push('\\');
            }
            self.out.push(c);
        }
    }
}

/// A message as plain text on one line, for notifications and reply quotes:
/// formatting marks are dropped and spoilers stay hidden. A `||` that never
/// closes, as in a quote cut short, hides the rest too.
pub fn plain(body: &str) -> String {
    let mut out = String::with_capacity(body.len());
    for (index, line) in body.split('\n').enumerate() {
        if index > 0 {
            out.push(' ');
        }
        plain_inline(line, &mut out);
    }
    out
}

fn plain_inline(text: &str, out: &mut String) {
    let mut rest = text;
    while !rest.is_empty() {
        let Some((marker, inner, after)) = next_span(rest) else {
            match rest.find("||") {
                Some(start) => {
                    out.push_str(&rest[..start]);
                    out.push_str(SPOILER);
                }
                None => out.push_str(rest),
            }
            return;
        };
        let before = &rest[..rest.len() - after.len() - inner.len() - 2 * marker.len()];
        plain_inline(before, out);
        match marker {
            "||" => out.push_str(SPOILER),
            "`" => out.push_str(inner),
            _ => plain_inline(inner, out),
        }
        rest = after;
    }
}

const SPOILER: &str = "(spoiler)";

/// At most `max` characters of `text`, with "…" if it was longer.
pub fn excerpt(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((end, _)) => format!("{}…", text[..end].trim_end()),
        None => text.to_owned(),
    }
}

/// The first well-formed span `marker inner marker` in `text`, as
/// (marker, inner, text after the span). Markers must hug their content.
fn next_span(text: &str) -> Option<(&'static str, &str, &str)> {
    let mut best: Option<(usize, &'static str, &str, &str)> = None;
    for marker in MARKERS {
        let mut from = 0;
        while let Some(found) = text[from..].find(marker) {
            let start = from + found;
            if best.is_some_and(|(at, ..)| at <= start) {
                break;
            }
            let content_start = start + marker.len();
            // "**" contains "*": don't read the first star of a "**" as "*".
            let doubled = marker == "*" && text[content_start..].starts_with('*');
            if let Some(length) = text[content_start..].find(marker)
                && length > 0
                && !doubled
            {
                let inner = &text[content_start..content_start + length];
                let hugs = marker == "`" || (!inner.starts_with(' ') && !inner.ends_with(' '));
                if hugs {
                    let after = &text[content_start + length + marker.len()..];
                    best = Some((start, marker, inner, after));
                    break;
                }
            }
            from = start + marker.len();
        }
    }
    best.map(|(_, marker, inner, after)| (marker, inner, after))
}

/// A link runs to the next space; closing punctuation at its end belongs to
/// the sentence.
fn link_at(text: &str) -> &str {
    let end = text
        .find(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"' | '`' | '|'))
        .unwrap_or(text.len());
    text[..end].trim_end_matches(['.', ',', '!', '?', ':', ';', ')', ']', '\'', '*', '~'])
}

/// Where the first `@name` of a known member (or `@everyone`) starts, and its
/// length.
fn find_mention(text: &str, mentions: &Mentions<'_>) -> Option<(usize, usize)> {
    let mut from = 0;
    while let Some(found) = text[from..].find('@') {
        let start = from + found;
        let preceded = text[..start]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_alphanumeric());
        let name: String = text[start + 1..]
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
            .collect();
        let name = name.trim_end_matches('.');
        let lower = name.to_ascii_lowercase();
        if !preceded && !name.is_empty() && (lower == "everyone" || (mentions.known)(&lower)) {
            return Some((start, name.len() + 1));
        }
        from = start + 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn markup(body: &str) -> String {
        let known = |name: &str| name == "birch";
        render(body, &Mentions { known: &known }, false).markup
    }

    #[test]
    fn plain_text_is_escaped() {
        assert_eq!(
            markup("1. <b>hi</b> & #tag"),
            "1\\. \\<b\\>hi\\<\\/b\\> \\& \\#tag"
        );
        assert_eq!(markup("    indented"), "\u{a0}\u{a0}\u{a0}\u{a0}indented");
        assert_eq!(markup("two\nlines"), "two\\\nlines");
    }

    #[test]
    fn formatting_applies_only_when_well_formed() {
        assert_eq!(markup("**bold** and *it*"), "**bold** and *it*");
        assert_eq!(markup("2 * 3 * 4"), "2 \\* 3 \\* 4");
        assert_eq!(markup("`a*b*`"), "`a*b*`");
        assert_eq!(markup("~~gone~~"), "~~gone~~");
        assert_eq!(markup("**unclosed"), "\\*\\*unclosed");
    }

    #[test]
    fn links_and_mentions() {
        assert_eq!(
            markup("see https://example.com/a_b."),
            "see [https\\:\\/\\/example\\.com\\/a\\_b](<https://example.com/a_b>)\\."
        );
        assert_eq!(
            markup("hi @Birch and @nobody"),
            "hi <font color=\"#f59b55\">**\\@Birch**</font> and \\@nobody"
        );
        assert_eq!(markup("mail me@birch.com"), "mail me\\@birch\\.com");
    }

    #[test]
    fn spoilers_hide_until_revealed() {
        let known = |_: &str| false;
        let hidden = render("it was ||the butler||", &Mentions { known: &known }, false);
        assert!(hidden.has_spoiler);
        assert!(!hidden.markup.contains("butler"));
        let shown = render("it was ||the butler||", &Mentions { known: &known }, true);
        assert!(shown.markup.contains("butler"));
    }

    #[test]
    fn plain_text_drops_formatting_and_hides_spoilers() {
        assert_eq!(plain("**board games** tonight"), "board games tonight");
        assert_eq!(plain("it was ||the butler||!"), "it was (spoiler)!");
        assert_eq!(plain("**||the butler||**"), "(spoiler)");
        assert_eq!(plain("it was ||the butl"), "it was (spoiler)");
        assert_eq!(plain("two\nlines"), "two lines");
        assert_eq!(plain("`a*b*` and ~~gone~~"), "a*b* and gone");
        assert_eq!(plain("2 * 3 * 4"), "2 * 3 * 4");
        assert_eq!(plain("<a href=x>hi</a>"), "<a href=x>hi</a>");
        assert_eq!(excerpt("abcdef", 3), "abc…");
        assert_eq!(excerpt("abc", 3), "abc");
        assert_eq!(excerpt("ab cd", 3), "ab…");
    }

    #[test]
    fn jumbo_emoji() {
        assert!(is_jumbo("😂"));
        assert!(is_jumbo(" 👍🏽 ❤️ "));
        assert!(!is_jumbo("ok 👍"));
        assert!(!is_jumbo("😂😂😂😂😂😂😂"));
        assert!(!is_jumbo("123"));
    }

    #[test]
    fn names() {
        assert_eq!(initials("Friday Night Crew"), "FN");
        assert_eq!(initials("ann.e_2"), "AE");
        assert_eq!(initials("  "), "?");
        assert_eq!(tone("Birch"), tone("birch"));
        assert_eq!(bytes(1_500_000), "1.5 MB");
        assert_eq!(ago(100, 100 + 7200), "2 hours ago");
        assert_eq!(interval(30), "30 seconds");
        assert_eq!(interval(60), "minute");
        assert_eq!(interval(90), "minute");
        assert_eq!(interval(600), "10 minutes");
        assert_eq!(interval(3600), "hour");
        assert_eq!(interval(7200), "2 hours");
    }
}
