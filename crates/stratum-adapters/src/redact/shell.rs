//! Finds where secrets end that are written as shell words, also when the command is
//! inside JSON that could not be decoded as a whole, such as a printed line of a log.
use super::LONGEST_COOKIE as LONGEST_QUOTE;
use regex::{bytes, Regex};
use std::{collections::HashMap, ops::Range, sync::LazyLock};

/// What ends an unquoted value after `NAME=`, which may also be part of JSON or a URL.
pub(super) const VALUE: &[u8] = b";&";
/// The same after a colon. A quote after a comma then begins the next field.
pub(super) const FIELD: &[u8] = b"&;";
/// What ends an unquoted argument.
const ARGUMENT: &[u8] = b";&|<>()`";

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Quote {
    Single,
    /// The number of backslashes before the quotes. JSON inside text has at least one.
    Double(usize),
    /// `$'..'`, where a backslash can escape a quote.
    Ansi,
}

pub(super) struct Words<'a> {
    text: &'a [u8],
    /// The last search for each kind of quote. Without them, text with many unclosed
    /// quotes would take quadratic time.
    closings: HashMap<Quote, Search>,
    /// The same for the end of the line.
    line: Range<usize>,
    /// The quotes that are open at a place in its line.
    before: (usize, Open),
}

#[derive(Clone, Copy, Default)]
struct Open {
    /// Whether the line has an odd number of `'` and of `"`.
    odd: [bool; 2],
    /// The same for `\"`, `\\\"` and so on, since the last `"` without a backslash.
    escaped: u64,
    /// The quote that is open if quotes inside other quotes do not count.
    outer: Option<u8>,
}

/// The text that was searched, and the closing quote if it ends with one.
struct Search {
    text: Range<usize>,
    found: Option<Range<usize>>,
}

impl<'a> Words<'a> {
    pub(super) fn new(text: &'a str) -> Self {
        Self {
            text: text.as_bytes(),
            closings: HashMap::new(),
            line: 0..0,
            before: (0, Open::default()),
        }
    }

    /// The end of the word at `start`. It joins quoted parts, escaped characters and
    /// lines that end in a backslash. Where a quote is ambiguous, the longer word wins.
    pub(super) fn end(&mut self, start: usize, stops: &[u8]) -> usize {
        self.word(start, stops, true, stops == ARGUMENT)
    }

    /// `first` is whether nothing but line breaks came so far. In a `command`, a quote
    /// after other letters is no apostrophe.
    pub(super) fn word(
        &mut self,
        start: usize,
        stops: &[u8],
        mut first: bool,
        command: bool,
    ) -> usize {
        let text = self.text;
        let mut at = start;
        // The word is in JSON inside text, where quotes have this many backslashes.
        let mut level = None;
        // After an unquoted part, a quote is more likely an apostrophe, except in a command.
        let mut plain = false;
        while let Some(&byte) = text.get(at) {
            let slashes = text[at..].iter().take_while(|b| **b == b'\\').count();
            let next = at + slashes;
            let quote = match &text[next..] {
                [b'"', ..]
                    if slashes == 0
                        || slashes % 2 == 1
                            && (first
                                || level.map_or(
                                    stops == ARGUMENT || self.in_string(start),
                                    |level| level == slashes,
                                )) =>
                {
                    Some((Quote::Double(slashes), 1))
                }
                [b'$', b'"', ..] if slashes == 0 => Some((Quote::Double(0), 2)),
                [b'$', b'\\', ..] if slashes == 0 => {
                    let more = text[at + 1..].iter().take_while(|b| **b == b'\\').count();
                    let double = text.get(at + 1 + more) == Some(&b'"') && more % 2 == 1;
                    double.then_some((Quote::Double(more), more + 2))
                }
                [b'\'', ..] if slashes == 0 => Some((Quote::Single, 1)),
                [b'$', b'\'', ..] if slashes == 0 => Some((Quote::Ansi, 2)),
                _ => None,
            };
            if let Some((quote, length)) = quote {
                let inside = match quote {
                    Quote::Double(0) | Quote::Single | Quote::Ansi => at + length,
                    Quote::Double(_) => at + slashes + length,
                };
                // Otherwise it closes a string that holds the whole word.
                let around = match quote {
                    Quote::Double(slashes @ 1..) => self.in_escaped(start, slashes),
                    _ => self.quoted(start, text[inside - 1]),
                };
                if !first && around && !self.continues(inside) {
                    return at;
                }
                // `it's` in prose, unless the quote closes in the same line.
                let contraction = !command
                    && quote == Quote::Single
                    && !first
                    && CONTRACTION.is_match(&text[inside..text.len().min(inside + 3)]);
                let line = self.line(inside);
                match self.closing(inside, quote) {
                    Some(close)
                        if close.start <= line
                            || (!plain || quote == Quote::Ansi)
                                && !contraction
                                && (command
                                    || first
                                    || quote != Quote::Single
                                    || !self.apostrophe(close.start)) =>
                    {
                        if let Quote::Double(slashes @ 1..) = quote {
                            level = Some(slashes);
                        }
                        // The string around the word ended before its quote closed.
                        if close.is_empty() {
                            return close.start;
                        }
                        at = close.end;
                        (first, plain) = (false, false);
                    }
                    // A word that was cut off ends with the line.
                    _ if first => return line,
                    // The quote is longer than what is searched.
                    None if stops != FIELD
                        && !contraction
                        && text.len() - inside > LONGEST_QUOTE =>
                    {
                        return line
                    }
                    _ => at = inside,
                }
                continue;
            }
            if slashes > 0 {
                let line = match &text[next..] {
                    [b'\r', b'\n', ..] => 2,
                    [b'\n' | b'\r', ..] => 1,
                    _ => 0,
                };
                at = match text.get(next + line) {
                    // The backslashes escape each other.
                    _ if line > 0 && slashes % 2 == 0 => return next,
                    // The value can begin on the next line.
                    Some(_) if line > 0 && first => {
                        let blank = |b: &&u8| b.is_ascii_whitespace();
                        next + line + text[next + line..].iter().take_while(blank).count()
                    }
                    Some(b) if line > 0 && b.is_ascii_whitespace() => return at,
                    Some(_) if line > 0 => next + line,
                    None => return text.len(),
                    // The backslashes escape each other, unless JSON doubled them.
                    Some(b)
                        if slashes % 2 == 0
                            && b.is_ascii_whitespace()
                            && !self.quoted(start, b'"') =>
                    {
                        return next
                    }
                    Some(b'"' | b'\'') if !first && !self.continues(next + 1) => return at,
                    // A line break in JSON.
                    Some(b'n' | b'r' | b't') if level == Some(slashes) => return at,
                    Some(_) => next + 1,
                };
                first &= line > 0;
                // `'it'\''s'` goes on with a quote.
                plain = false;
                continue;
            }
            let wide_space = text[at..].starts_with("\u{3000}".as_bytes());
            // These separate fields, but `NAME=a,b` is one word.
            let field = stops != ARGUMENT
                && matches!(byte, b',' | b'}')
                && match text.get(at + 1) {
                    Some(quote @ (b'"' | b'\'')) => stops == FIELD || self.quoted(start, *quote),
                    Some(b'\\') if stops == VALUE => !self.continues(at + 1),
                    Some(b'\\') => true,
                    _ => !self.continues(at + 1),
                };
            if byte.is_ascii_whitespace() || stops.contains(&byte) || wide_space || field {
                return at;
            }
            at += 1;
            (first, plain) = (false, stops == FIELD);
        }
        text.len()
    }

    /// Whether a single quote looks like the apostrophe in `user's` or `users'`.
    fn apostrophe(&self, at: usize) -> bool {
        let letter = |b: Option<&u8>| b.is_some_and(u8::is_ascii_alphanumeric);
        letter(self.text.get(at + 1)) || at > 0 && matches!(self.text[at - 1], b's' | b'S')
    }

    /// The end of a value for `Opened`, and what has to follow the mask.
    pub(super) fn end_inside(&mut self, start: usize, open: &Opened) -> Option<(usize, String)> {
        let close = self.closing(start, open.quote)?;
        if close.is_empty() || !open.lines && close.start > self.line(start) {
            return None;
        }
        // In a command, brackets and commas are ordinary letters.
        let joined = open.lines
            && matches!(&self.text[close.end..], [a, b, ..]
                if b",:{}[]".contains(a)
                    && !b.is_ascii_whitespace()
                    && (!b",\"'\\]})".contains(b) || *a == b':' && matches!(b, b'\'' | b'"')));
        if !joined && !self.continues(close.end) {
            return Some((close.start, String::new()));
        }
        let closing = String::from_utf8_lossy(&self.text[close.clone()]).into_owned();
        Some((self.word(close.end, ARGUMENT, false, true), closing))
    }

    /// Whether a word can go on at `at`, right after a quote.
    fn continues(&self, at: usize) -> bool {
        let rest = &self.text[at..];
        let breaks = matches!(rest, [b'\\', b'n' | b'r' | b't', ..]);
        !breaks
            && rest
                .first()
                .is_some_and(|b| !b.is_ascii_whitespace() && !b",;:&|<>(){}[]`".contains(b))
    }

    /// Whether the line has an open quote of this kind before `at`. Where it depends on
    /// whether one kind of quote is inside the other, there is none.
    fn quoted(&mut self, at: usize, quote: u8) -> bool {
        let open = self.open(at);
        open.odd[usize::from(quote == b'"')] && open.outer == Some(quote)
    }

    /// Whether `at` is in a string in double quotes, such as JSON.
    fn in_string(&mut self, at: usize) -> bool {
        self.open(at).odd[1]
    }

    /// How many strings in double quotes are around `at`, up to three.
    pub(super) fn depth(&mut self, at: usize) -> u32 {
        u32::from(self.in_string(at))
            + u32::from(self.in_escaped(at, 1))
            + u32::from(self.in_escaped(at, 3))
    }

    /// Whether a quote with this many backslashes is open within such a string.
    fn in_escaped(&mut self, at: usize, slashes: usize) -> bool {
        let open = self.open(at);
        open.odd[1] && slashes < 64 && open.escaped & 1 << slashes != 0
    }

    fn open(&mut self, at: usize) -> Open {
        let (mut from, mut open) = (self.before.0, self.before.1);
        if at < from {
            // Words are nearly always read in order.
            (from, open) = (at.saturating_sub(4096), Open::default());
        }
        let mut slashes = 0;
        for (i, &byte) in self.text[from..at].iter().enumerate() {
            match byte {
                b'\\' => {
                    slashes += 1;
                    continue;
                }
                b'\r' | b'\n' => open = Open::default(),
                b'"' if slashes % 2 == 1 && slashes < 64 => open.escaped ^= 1 << slashes,
                b'\'' | b'"' if slashes % 2 == 0 => {
                    if byte == b'"' {
                        open.escaped = 0;
                    }
                    open.odd[usize::from(byte == b'"')] ^= true;
                    // Not the apostrophe in a word.
                    let letter = from + i > 0 && self.text[from + i - 1].is_ascii_alphanumeric();
                    open.outer = match open.outer {
                        None if byte == b'"' || !letter => Some(byte),
                        Some(outer) if outer == byte => None,
                        outer => outer,
                    };
                }
                _ => {}
            }
            slashes = 0;
        }
        self.before = (at, open);
        open
    }

    fn line(&mut self, at: usize) -> usize {
        if !self.line.contains(&at) {
            // Going back, only the part before the known line is new.
            let (limit, end) = match at < self.line.start {
                true => (self.line.start, self.line.end),
                false => (self.text.len(), self.text.len()),
            };
            let found = self.text[at..limit]
                .iter()
                .position(|b| matches!(b, b'\r' | b'\n'));
            self.line = at..found.map_or(end, |found| at + found);
        }
        self.line.end
    }

    /// The closing quote with its backslashes. It is empty where a string around the
    /// word ends first.
    fn closing(&mut self, start: usize, quote: Quote) -> Option<Range<usize>> {
        let limit = self.text.len().min(start + LONGEST_QUOTE);
        let mut search = match self.closings.remove(&quote) {
            Some(known) if known.text.contains(&start) => known,
            _ => Search {
                text: start..start,
                found: None,
            },
        };
        if search
            .found
            .as_ref()
            .is_some_and(|found| found.start < start)
        {
            search = Search {
                text: start..start,
                found: None,
            };
        }
        if search.found.is_none() && search.text.end < limit {
            search.found = self.search(search.text.start, search.text.end, limit, quote);
            search.text.end = search.found.as_ref().map_or(limit, |found| found.end);
        }
        let found = search.found.clone();
        self.closings.insert(quote, search);
        found.filter(|found| found.end - start <= LONGEST_QUOTE)
    }

    fn search(
        &self,
        begin: usize,
        start: usize,
        limit: usize,
        quote: Quote,
    ) -> Option<Range<usize>> {
        let before = self.text[begin..start].iter().rev();
        let mut slashes = before.take_while(|b| **b == b'\\').count();
        for (i, &byte) in self.text[start..limit].iter().enumerate() {
            let at = start + i;
            let closes = match (quote, byte) {
                (_, b'\\') => {
                    slashes += 1;
                    continue;
                }
                (Quote::Single, b'\'') => Some(at..at + 1),
                // JSON doubles the backslashes, so an even number can escape one too.
                (Quote::Ansi, b'\'')
                    if slashes == 0 || slashes % 2 == 0 && !self.continues(at + 1) =>
                {
                    Some(at..at + 1)
                }
                (Quote::Double(0), b'"') if slashes % 2 == 0 => Some(at..at + 1),
                // Each backslash before it is itself escaped.
                (Quote::Double(level @ 1..), b'"')
                    if slashes >= level && (slashes - level) % (2 * level + 2) == 0 =>
                {
                    Some(at - level..at + 1)
                }
                (Quote::Double(level @ 1..), b'"') if slashes < level => {
                    Some(at - slashes..at - slashes)
                }
                _ => None,
            };
            if closes.is_some() {
                return closes;
            }
            slashes = 0;
        }
        None
    }

    /// The start of the next word of the same command.
    fn next(&mut self, mut at: usize) -> Option<usize> {
        let begin = at;
        let in_string = self.in_string(at);
        loop {
            match &self.text[at..] {
                [b' ' | b'\t' | b'<' | b'>', ..] => at += 1,
                [b'\\', b'\n', ..] => at += 2,
                [b'\\', b'\r', b'\n', ..] => at += 3,
                // A tab, or a backslash and a line break, in JSON.
                [b'\\', rest @ ..] if in_string && json_space(rest).is_some() => {
                    at += 1 + json_space(rest).unwrap();
                }
                []
                | [b'\r' | b'\n' | b';' | b'&' | b'|' | b'(' | b')' | b'`', ..]
                | [b'\\', b'n' | b'r', ..] => return None,
                // A quote right after a word closes a string that holds the command.
                _ => return (at > begin).then_some(at),
            }
        }
    }
}

/// The quote that opens right before a name.
pub(super) struct Opened {
    quote: Quote,
    /// Whether it can close on a later line.
    lines: bool,
}

// Where a name belongs to a command.
static TAKES_NAMES: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:\b(?:env|export|declare|typeset|local|readonly|setenv)\b[^\r\n;&|]*|(?:\s-[eDH]|--env|--build-arg|--header)[\s=]*)\z").unwrap()
});
// Where a quote begins other text.
static STRING: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:\A|[:,\[{](?:\s|\\+[nrt])*|\s-[a-z]*c\s+(?:--\s+)?|\beval\s+)\z").unwrap()
});
fn tail(text: &str) -> &str {
    &text[text.floor_char_boundary(text.len().saturating_sub(256))..]
}

/// Finds a quote that opens right before the name at `name`.
pub(super) fn opened(input: &str, name: usize) -> Option<Opened> {
    let before = tail(&input[..name]);
    let part = |c: char| c.is_alphanumeric() || matches!(c, '_' | '-' | '.');
    let before = before.trim_end_matches(part);
    let (before, quote) = if let Some(before) = before.strip_suffix('\'') {
        match before.strip_suffix('$') {
            Some(before) => (before, Quote::Ansi),
            None => (before, Quote::Single),
        }
    } else {
        let outer = before.strip_suffix('"')?;
        let before = outer.trim_end_matches('\\');
        (before, Quote::Double(outer.len() - before.len()))
    };
    // A quote after a backslash, or one that is itself escaped, opens nothing.
    let escaped = match quote {
        Quote::Double(slashes) => slashes > 0 && slashes % 2 == 0,
        _ => before.ends_with('\\'),
    };
    let before = before.trim_end_matches('$');
    let lines = TAKES_NAMES.is_match(before);
    let attached = before.ends_with(|c: char| c.is_alphanumeric()) && !lines;
    (!escaped && !attached && !STRING.is_match(before)).then_some(Opened { quote, lines })
}

/// Whether the name is probably part of a command, where a quote is never an apostrophe.
pub(super) fn in_command(input: &str, name: Range<usize>) -> bool {
    let before = tail(&input[..name.start]);
    let word = &input[name];
    word.starts_with("--")
        || before.ends_with("--")
        || TAKES_NAMES.is_match(before.trim_end_matches(['"', '\'', '\\']))
        || !word.bytes().any(|b| b.is_ascii_lowercase())
}

/// The length of a whitespace character that is written as an escape.
pub(super) fn escaped_space(text: &[u8]) -> Option<usize> {
    let slashes = text.iter().take_while(|b| **b == b'\\').count();
    (slashes > 0 && matches!(text.get(slashes), Some(b'n' | b'r' | b't'))).then_some(slashes + 1)
}

static CONTRACTION: LazyLock<bytes::Regex> =
    LazyLock::new(|| bytes::Regex::new(r"(?i-u)\A(?:[stmd]|re|ve|ll)(?:[^a-z0-9]|\z)").unwrap());

/// The length of an escaped space in JSON, without its first backslash.
fn json_space(rest: &[u8]) -> Option<usize> {
    let slashes = 1 + rest.iter().take_while(|b| **b == b'\\').count();
    match rest.get(slashes - 1) {
        Some(b't') => Some(slashes),
        Some(b'n') if slashes % 3 == 0 => Some(slashes),
        _ => None,
    }
}

// Programs that take a password as an argument without a name that gives it away.
static COMMANDS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)",
        boundary!(),
        r#"(sshpass|mysql[a-z]*|mariadb(?:-[a-z]+)*|curl)(?:\.exe)?\\*["']?([\ \t]|\\\r?\n|\\+t|(?:\\\\\\)+n)"#
    ))
    .unwrap()
});

// `docker run --name mysql -p3306:3306` publishes a port.
static CONTAINER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"--(?:name|hostname|network)(?:=|[\ \t]+)\\*["']?\z"#).unwrap());
pub(super) static PORTS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A(?:[\d.]+:)?\d+:\d+\z").unwrap());

// Flags without a value can precede `u` in the same argument.
pub(super) static CURL_USER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)\A(?:-[0-46#:aBfgGhiIjJklLMnNOpqRsSvVZ]*[uU]|--(?:proxy-)?user(?:=|\z))(.*)\z")
        .unwrap()
});

// Here `b` would take the `u` as its value, and the next word is probably a mistake. It is
// hidden unless it is a URL.
pub(super) static BUNDLED_USER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\A-[0-46#:aBfgGhiIjJklLMnNOpqRsSvVZ]*b[a-zA-Z0-9#:]*[uU]\z").unwrap()
});

/// Whether this can be a user with a password and is no URL.
pub(super) fn is_user(word: &str) -> bool {
    word.contains(':') && !word.contains("://")
}

/// The passwords in the arguments of some programs.
pub(super) fn arguments(input: &str, words: &mut Words) -> Vec<Range<usize>> {
    let mut found = vec![];
    collect(input, words, 0..input.len(), 0, &mut found);
    found
}

/// Leaves out quotes with backslashes around the whole word. JSON needs them.
pub(super) fn inside_json_quotes(input: &str, word: Range<usize>) -> Range<usize> {
    let text = &input[word.clone()];
    let slashes = text.len() - text.trim_start_matches('\\').len();
    if slashes > 0 && text[slashes..].starts_with('"') {
        return inside(input, word, slashes + 1);
    }
    word
}

/// Leaves out the first `length` bytes, which are a quote, and the same at the end.
fn inside(input: &str, word: Range<usize>, length: usize) -> Range<usize> {
    let text = &input[word.clone()];
    let quote = text[..length].trim_start_matches('$');
    match text[length..].strip_suffix(quote) {
        // Another number of backslashes would make it another quote.
        Some(value)
            if !quote.is_empty()
                && (value.len() - value.trim_end_matches('\\').len()) % (2 * quote.len()) == 0 =>
        {
            word.start + length..word.end - quote.len()
        }
        _ => word,
    }
}

fn collect(
    input: &str,
    words: &mut Words,
    range: Range<usize>,
    depth: usize,
    found: &mut Vec<Range<usize>>,
) {
    let mut from = range.start;
    while let Some(command) = COMMANDS.captures_at(&input[..range.end], from) {
        let name = command[1].to_ascii_lowercase();
        from = command.get(0).unwrap().end();
        let before = &input[..command.get(1).unwrap().start()];
        let tail = before.floor_char_boundary(before.len().saturating_sub(64));
        let container = CONTAINER.is_match(&before[tail..]);
        // The next argument holds a secret.
        let mut expected = false;
        let mut skipped = false;
        // The same, but it can also be a URL.
        let mut bundled = false;
        let mut next = words.next(command.get(2).unwrap().start());
        while let Some(start) = next.filter(|start| *start < range.end) {
            let mut end = words.end(start, ARGUMENT).min(range.end);
            if end <= start {
                break;
            }
            // A flag in JSON can end with an escaped space. A value may go on.
            if !expected
                && !bundled
                && !input[start..].starts_with(['\\', '"', '\'', '$'])
                && words.in_string(start)
            {
                let text = &input.as_bytes()[start..end];
                let mut at = 0;
                while let Some(slash) = text[at..].iter().position(|b| *b == b'\\') {
                    at += slash;
                    if json_space(&text[at + 1..]).is_some() {
                        end = start + at;
                        break;
                    }
                    at += text[at..].iter().take_while(|b| **b == b'\\').count();
                }
            }
            let word = &input[start..end];
            from = end;
            next = words.next(end);
            // The flag itself can be inside the quotes.
            let bare = word.trim_start_matches(['\\', '"', '\'', '$']);
            let flag = end - bare.len();
            if std::mem::take(&mut skipped) {
                continue;
            }
            if std::mem::take(&mut expected) {
                // Without a colon, curl asks for the password. `$'..'` can hide one.
                if name != "curl" || word.contains(':') || word.contains("$'") {
                    found.push(inside_json_quotes(input, start..end));
                }
                continue;
            }
            if std::mem::take(&mut bundled) && is_user(word) {
                found.push(inside_json_quotes(input, start..end));
                continue;
            }
            let mut attached = None;
            match name.as_str() {
                "curl" => {
                    if let Some(value) = CURL_USER.captures(bare).and_then(|c| c.get(1)) {
                        expected = value
                            .as_str()
                            .trim_end_matches(['\\', '"', '\''])
                            .is_empty();
                        attached = (!expected && value.as_str().contains([':', '$']))
                            .then_some(flag + value.start());
                    } else {
                        bundled = BUNDLED_USER.is_match(bare.trim_end_matches(['\\', '"', '\'']));
                    }
                }
                "sshpass" => match bare.trim_end_matches(['\\', '"', '\'']) {
                    "-p" => expected = true,
                    "-f" | "-d" | "-P" => skipped = true,
                    _ if bare.starts_with("-p") => attached = Some(flag + 2),
                    _ if bare.starts_with('-') => {}
                    // This is the command that it runs.
                    _ => {
                        from = start;
                        break;
                    }
                },
                _ => {
                    let value = bare.strip_prefix("-p").unwrap_or_default();
                    attached = (!value.trim_end_matches(['\\', '"', '\'']).is_empty()
                        && !(container && PORTS.is_match(value)))
                    .then_some(flag + 2);
                }
            }
            if let Some(value) = attached {
                // `-p"a b"`, where quotes in JSON only count at the start of a word.
                if flag == start {
                    let end = words.end(value, ARGUMENT).clamp(end, range.end);
                    found.push(inside_json_quotes(input, value..end));
                    from = end;
                    next = words.next(end);
                    continue;
                }
                // The quotes around a flag and its value stay. Otherwise all is hidden.
                let secret = match inside(input, start..end, flag - start) {
                    word if word.start == flag => value..word.end,
                    word => word,
                };
                found.push(secret);
            } else if depth < 4 && word.contains([' ', '\t']) {
                // Another command, such as in `$(..)` inside quotes.
                collect(input, words, start..end, depth + 1, found);
            }
        }
    }
}
