//! Additional argument forms.
use super::shell::{escaped_space, is_user, Words, BUNDLED_USER, CURL_USER, PORTS};
use regex::Regex;
use serde_json::Value;
use std::{borrow::Cow, ops::Range, sync::LazyLock};

// The programs of `shell::COMMANDS`, as a whole word.
macro_rules! program {
    () => {
        r"(sshpass|mysql[a-z]*|mariadb(?:-[a-z]+)*|curl)(?:\.exe)?"
    };
}

static PROGRAM: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(concat!(r"(?is)\A(?:.*[/\\])?", program!(), r"\z")).unwrap());
static FLAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\A--(?:api[_-]?key|password|token|secret|cookie)\z").unwrap()
});
static NAMED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?ix)\A(?:-[a-z]|[\w.-]*?(?-u:\b))(?:",
        names!(),
        r")="
    ))
    .unwrap()
});
static HEADER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\A(?:(?:proxy-)?authorization|(?:set-)?cookie2?)\s*:\s*").unwrap()
});
static ASSIGNMENT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\A[A-Za-z_]\w*=").unwrap());
/// Unlike a line of text.
static PLAIN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\A[\w./~+@:=\\-]+\z").unwrap());
static PLAIN_FIND: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\A(?:/\S*/)?find\z").unwrap());
/// The next word is a command of its own.
static RUNS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\A-[a-z]*c\z").unwrap());

/// What the next word is.
#[derive(Clone, Copy, PartialEq)]
enum Next {
    Any,
    Skipped,
    Command,
    Secret,
    /// Only with a colon, or else curl asks for the password.
    User,
    /// Only with a `=`, or else it is a file.
    Cookie,
}

/// Returns the items that hold a secret, and where it starts in each.
fn secrets(words: &[&str], program: Option<&str>) -> Vec<(usize, usize)> {
    let find = |word: &str| PROGRAM.captures(word).map(|c| c[1].to_ascii_lowercase());
    let command = program.is_some()
        || words.len() > 1 && PLAIN.is_match(words[0])
        || words.iter().all(|word| ASSIGNMENT.is_match(word));
    // The programs so far. A later one does not end the others, because its name can also
    // be a value. Only `sshpass` ends with the command that it runs.
    let (mut sshpass, mut mysql, mut curl) = (false, false, false);
    let start_program = |name: Option<String>, flags: [&mut bool; 3]| match name.as_deref() {
        Some("sshpass") => *flags[0] = true,
        Some("curl") => *flags[2] = true,
        Some(_) => *flags[1] = true,
        None => {}
    };
    start_program(
        program.and_then(find),
        [&mut sshpass, &mut mysql, &mut curl],
    );
    let searches = words.first().is_some_and(|word| PLAIN_FIND.is_match(word));
    let mut found = vec![];
    let mut next = Next::Any;
    let mut container = false;
    for (i, &word) in words.iter().enumerate() {
        let before = if i > 0 { words[i - 1] } else { "" };
        let after = |pattern: &Regex| pattern.find(word).map(|found| found.end());
        let secret = match std::mem::replace(&mut next, Next::Any) {
            Next::Skipped => None,
            Next::Secret => Some(0),
            Next::User if word.contains(':') => Some(0),
            Next::Cookie if word.contains('=') => Some(0),
            Next::User | Next::Cookie => None,
            Next::Command => {
                if word == "--" {
                    next = Next::Command;
                }
                None
            }
            Next::Any if FLAG.is_match(word) => {
                next = Next::Secret;
                None
            }
            Next::Any if command && RUNS.is_match(word) && !curl => {
                next = Next::Command;
                None
            }
            Next::Any
                if sshpass
                    && (word.starts_with("-p") || !curl && matches!(word, "-f" | "-d" | "-P")) =>
            {
                match word {
                    "-p" => {
                        next = Next::Secret;
                        None
                    }
                    "-f" | "-d" | "-P" => {
                        next = Next::Skipped;
                        None
                    }
                    _ => Some(2),
                }
            }
            Next::Any => {
                let name = find(word);
                // `find` takes names of files, which can be the same.
                let file = i > 0 && searches && !before.starts_with("-exec");
                if name.is_some() && !file {
                    // `docker run --name mysql -p3306:3306` publishes a port.
                    container |= matches!(before, "--name" | "--hostname" | "--network");
                    sshpass = false;
                    start_program(name, [&mut sshpass, &mut mysql, &mut curl]);
                    continue;
                }
                sshpass &= word.starts_with('-');
                let value = word.strip_prefix("-p").unwrap_or_default();
                let user = CURL_USER.captures(word).and_then(|user| user.get(1));
                if command && (NAMED.is_match(word) || HEADER.is_match(word)) {
                    after(&NAMED).or_else(|| after(&HEADER))
                } else if mysql && !value.is_empty() && !(container && PORTS.is_match(value)) {
                    Some(2)
                } else if !curl {
                    None
                } else if word == "-b" {
                    next = Next::Cookie;
                    None
                } else if word.starts_with("-b") {
                    word.contains('=').then_some(2)
                } else if let Some(user) = user {
                    if user.is_empty() {
                        next = Next::User;
                    }
                    user.as_str().contains(':').then_some(user.start())
                } else {
                    let user = BUNDLED_USER.is_match(before) && is_user(word);
                    user.then_some(0)
                }
            }
        };
        if let Some(start) = secret.filter(|start| *start < word.len()) {
            found.push((i, start));
        }
    }
    found
}

/// Masks decoded items. `program` is what gets them, if it is known.
pub(super) fn mask_words(items: &mut [Value], program: Option<&str>) {
    let words: Vec<Cow<str>> = items
        .iter()
        .map(|item| match item {
            Value::String(word) => word.as_str().into(),
            Value::Number(word) => word.to_string().into(),
            _ => "".into(),
        })
        .collect();
    let words: Vec<&str> = words.iter().map(AsRef::as_ref).collect();
    let masked: Vec<_> = secrets(&words, program)
        .into_iter()
        .map(|(i, start)| (i, format!("{}{}", &words[i][..start], super::MASK)))
        .collect();
    for (i, word) in masked {
        items[i] = Value::String(word);
    }
}

// Where items begin. The backslashes show how deep they are in other strings.
static BEGIN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"[\[(](?:\s|\\+[nrt])*[A-Za-z]{0,2}(?:(\\*)"|')"#).unwrap());
/// What can be in front of them.
static BEFORE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?x)["']([\w./+:\\-]*\w)\\*["'](?:\s|\\+[nrt])*,(?:\s|\\+[nrt])*&?\z"#).unwrap()
});

// Other fields between the two that matter.
macro_rules! fields {
    () => {
        r#"(?:\s|\\+[nrt])*,(?:\s|\\+[nrt])*
        (?:\\*["'][\w-]+\\*["']\s*:\s*(?:"(?:\\.|[^"\\])*"|\\*["'][^"'\\]*\\*["']|[\w.-]+|\{(?:"(?:\\.|[^"\\])*"|[^{}]|\{(?:"(?:\\.|[^"\\])*"|[^{}])*\})*\}|\[(?:[^\[\]]|\[[^\[\]]*\])*\])
            (?:\s|\\+[nrt])*,(?:\s|\\+[nrt])*)*"#
    };
}
macro_rules! program_field {
    () => {
        r#"\\*["'](?:command|cmd|program|executable)\\*["']\s*:\s*\\*["']([\w./+:\\-]*\w)\\*["']"#
    };
}
static FIELD_BEFORE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        "(?ix)",
        program_field!(),
        fields!(),
        r#"\\*["'](?:args|argv|arguments)\\*["']\s*:\s*\z"#
    ))
    .unwrap()
});
static FIELD_BEHIND: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?ix)\A(?:\s|\\+[nrt])*[\])]",
        fields!(),
        program_field!()
    ))
    .unwrap()
});

/// Strings deeper than this are not searched, which keeps the time linear.
const DEEPEST: usize = 128;

/// The same in undecoded text, with the quote that a mask needs.
pub(super) fn quoted_words(input: &str) -> Vec<(Range<usize>, &str)> {
    let mut found = vec![];
    // How far the words were read, for each number of backslashes.
    let mut read = [0; DEEPEST];
    let mut strings = Words::new(input);
    let mut at = 0;
    while let Some(begin) = BEGIN.captures_at(input, at) {
        let open = begin.get(0).unwrap();
        at = open.start() + 1;
        let level = begin.get(1).map_or(0, |slashes| slashes.len());
        if level >= DEEPEST || level > 0 && level % 2 == 0 || open.start() < read[level] {
            continue;
        }
        let (words, end) = read_words(input, at, level, strings.depth(open.start()));
        read[level] = end;
        let before = &input[..open.start()];
        let tail = before.floor_char_boundary(before.len().saturating_sub(512));
        let head = &input[end..];
        let head = &head[..head.floor_char_boundary(512)];
        let program = BEFORE
            .captures(&before[tail..])
            .or_else(|| FIELD_BEFORE.captures(&before[tail..]))
            .or_else(|| FIELD_BEHIND.captures(head))
            .map(|c| c.get(1).unwrap());
        let text: Vec<&str> = words.iter().map(|(word, _)| &input[word.clone()]).collect();
        for (i, start) in secrets(&text, program.map(|program| program.as_str())) {
            let (word, quote) = &words[i];
            found.push((word.start + start..word.end, *quote));
        }
    }
    found
}

/// Reads items. Returns where each is, what it needs around a mask, and the end.
fn read_words(
    input: &str,
    mut at: usize,
    level: usize,
    depth: u32,
) -> (Vec<(Range<usize>, &str)>, usize) {
    let text = input.as_bytes();
    let space = |mut at: usize| {
        while let Some(length) = match text.get(at) {
            Some(b) if b.is_ascii_whitespace() => Some(1),
            Some(b'\\') => escaped_space(&text[at..]),
            _ => None,
        } {
            at += length;
        }
        at
    };
    let mut words = vec![];
    // What a number needs around its mask to stay valid.
    let mut quote = "";
    loop {
        at = space(at);
        let prefix = text[at..]
            .iter()
            .take(3)
            .take_while(|b| b.is_ascii_alphabetic());
        let open = at + prefix.count();
        let slashes = text[open..].iter().take_while(|b| **b == b'\\').count();
        match text.get(open + slashes) {
            Some(b'"') if slashes == level => {
                quote = &input[open..=open + slashes];
                let start = open + slashes + 1;
                let (end, next) = closing(text, start, b'"', level, 0);
                words.push((start..end, ""));
                at = next;
            }
            Some(b'\'') if slashes == 0 => {
                let (end, next) = closing(text, open + 1, b'\'', 0, depth);
                words.push((open + 1..end, ""));
                at = next;
            }
            _ => {
                let length = text[at..]
                    .iter()
                    .position(|b| b",[]()\"'\\\r\n".contains(b))
                    .unwrap_or(text.len() - at);
                let word = input[at..at + length].trim_end();
                // A name in a program is no secret.
                let number = word.starts_with(|c: char| c.is_ascii_digit());
                let end = at + if number { word.len() } else { 0 };
                words.push((at..end, quote));
                at += length;
            }
        }
        at = space(at);
        if text.get(at) != Some(&b',') {
            return (words, at);
        }
        at += 1;
    }
}

/// The end of an item, and where the text goes on. One that was cut off ends with its
/// line, or with the string around it.
fn closing(text: &[u8], start: usize, quote: u8, level: usize, depth: u32) -> (usize, usize) {
    let mut slashes = 0;
    for (i, &byte) in text[start..].iter().enumerate() {
        let at = start + i;
        match byte {
            b'\\' => {
                slashes += 1;
                continue;
            }
            b'\r' | b'\n' => return (at - slashes, at - slashes),
            b'"' if quote == b'"' && slashes < level => return (at - slashes, at - slashes),
            b'"' if quote == b'"' && (slashes - level).is_multiple_of(2 * level + 2) => {
                return (at - level, at + 1)
            }
            // Each string around it doubles the backslash that escapes this quote.
            b'\''
                if quote == b'\''
                    && (slashes == 0
                        || slashes.is_multiple_of(2 << depth) && ends(text, at + 1)) =>
            {
                return (at, at + 1)
            }
            _ => {}
        }
        slashes = 0;
    }
    (text.len(), text.len())
}

/// Whether what follows a quote shows that it closed an item.
fn ends(text: &[u8], at: usize) -> bool {
    let rest = text[at..].iter().find(|b| !matches!(b, b' ' | b'\t'));
    rest.is_none_or(|b| b",])".contains(b))
}
