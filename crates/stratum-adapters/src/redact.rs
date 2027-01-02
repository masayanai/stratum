//! Apply before deriving summaries, previews, search text or lazy payloads.
use regex::Regex;
use serde_json::Value;
use std::{borrow::Cow, ops::Range, path::Path, sync::LazyLock};

// The start of a word. In JSON and in `$'..'`, an escape such as `\n` can precede it, and
// in a URL `%3D`. Their last character would otherwise count as a part of the word.
macro_rules! boundary {
    () => {
        r"(?:(?-u:\b)|\\(?:[abefnrtv0]|x[0-9a-f]{1,2}|u[0-9a-f]{1,8}|[0-7]{1,3})|%[0-9a-f]{2})"
    };
}

// Names whose value is a secret, for patterns with the `x` flag.
macro_rules! names {
    () => {
        r#"[a-z0-9_]*(?:password|passwd)|sshpass
            |(?:[a-z0-9_]+_)?(?:mysql_pwd|api[_-]?key|(?:access[_-]?|refresh[_-]?|auth[_-]?|private[_-]?)?token
                |(?:client[_-]?)?secret|secret_access_key|secret[_-]?key|credential(?:[_-]?id)?|authorization|cookies?)"#
    };
}

mod forms;
mod shell;

const MASK: &str = "[REDACTED]";

pub fn is_sensitive(path: &Path) -> bool {
    // Real xAI keys are far longer than a name such as `xai-inference`, which
    // must not hide a project's logs.
    let text = path.to_string_lossy();
    text.split("xai-")
        .skip(1)
        .any(|rest| rest.chars().take_while(char::is_ascii_alphanumeric).count() >= 40)
        || contains_secret(&text.replace("xai-", "-"))
        || text.split(['/', '\\']).any(|part| {
            let name = part.to_ascii_lowercase();
            [
                "auth.json",
                ".credentials.yaml",
                ".credentials.json",
                "service.json",
                ".env",
            ]
            .iter()
            .any(|base| {
                name == *base
                    || name
                        .strip_prefix(base)
                        .is_some_and(|tail| tail.starts_with(['.', '-']))
            })
        })
}

// Mask the entire block first. An assignment can consume the opening
// delimiter, and clipped previews may be missing the closing one.
static PEM: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)-----BEGIN\s[^-\r\n]*PRIVATE\sKEY(?:\sBLOCK)?-----.*?(?:-----END\s[^-\r\n]*PRIVATE\sKEY(?:\sBLOCK)?-----|\z)").unwrap()
});

static PEM_END: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)-----END\s[^-\r\n]*PRIVATE\sKEY(?:\sBLOCK)?-----").unwrap());

/// Hides the rest of a private key that began in an earlier block of the same output.
/// Call this for each block in order, before masking it. `open` carries the state and
/// starts as false. Returns the block's new text if it had to change.
pub(crate) fn rest_of_key(block: &str, open: &mut bool) -> Option<String> {
    let mut shown = block;
    let mut hidden = None;
    if *open {
        let end = PEM_END.find(block).map(|end| end.end());
        *open = end.is_none();
        shown = &block[end.unwrap_or(block.len())..];
        // What remains of a JSON block would no longer be masked by its keys.
        let json = block.trim_start().starts_with(['{', '[', '"']);
        hidden = Some(format!("{MASK}{}", if json { "" } else { shown }));
    }
    // A block without an end was already searched for one.
    if !*open {
        *open = PEM
            .find_iter(shown)
            .last()
            .is_some_and(|key| !PEM_END.is_match(key.as_str()));
    }
    hidden
}

/// Applies `rest_of_key` to the texts in a list of content blocks.
pub(crate) fn rest_of_keys(items: &mut [Value]) {
    let mut open = false;
    for item in items {
        let text = match item {
            Value::String(text) => Some(text),
            Value::Object(block) => match block.get_mut("text") {
                Some(Value::String(text)) => Some(text),
                _ => None,
            },
            _ => None,
        };
        if let Some(text) = text {
            if let Some(hidden) = rest_of_key(text, &mut open) {
                *text = hidden;
            }
        }
    }
}

fn contains_secret(input: &str) -> bool {
    matches!(mask(input), Cow::Owned(_))
}

// The pairs of a cookie header, for patterns with the `x` flag.
macro_rules! cookie_pairs {
    () => {
        r#"[^\s=;,"'\\]+=(?:"(?:\\.|[^"\\\r\n])*"|\\+"(?:[^"\\\r\n]|\\+[^"\\\r\n])*\\+"|[^;\r\n"'\\]*)
            (?:;[\ \t]*[^=;\r\n"'\\]*(?:=(?:"(?:\\.|[^"\\\r\n])*"|\\+"(?:[^"\\\r\n]|\\+[^"\\\r\n])*\\+"|[^;\r\n"'\\]*))?)*"#
    };
}

// Each of these is searched for on its own, so that one cannot hide another. The ASCII
// boundaries keep searches fast on long multilingual tool output. The first capture is
// what stays in front of a secret.

// Cookie headers hold several pairs, so mask through the last one. After an unquoted
// `COOKIE=`, the value ends at a space.
static COOKIES: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        "(?ix)(",
        boundary!(),
        r#"(?:set-|[a-z0-9_]+_)?cookies?2?\\*["']?\s*(?::\s*\\*["']?|=\s*\\*["']))"#,
        cookie_pairs!(),
    ))
    .unwrap()
});

// The value goes on through the end of its shell word. `PGPASSWORD` has no separator.
static ASSIGNED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        "(?ix)(",
        boundary!(),
        "(?P<name>",
        names!(),
        r#")(?-u:\b)\\*["']?\s*[:=]\s*
        |--(?:api-key|password|token|secret|cookie)\s+)"#,
    ))
    .unwrap()
});
static ASSIGNED_VALUE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?is)\A(?:"(?:\\.|[^"\\])*"|'[^']*'|(?:(?:bearer|basic)\s+)?["']?[^\s,;}"'&]+)"#)
        .unwrap()
});

// Can precede a secret. Part of the additional forms.
static SCHEME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\A(?:bearer|basic|token|api-?key|key|oauth|digest|negotiate|ntlm|ssws|splunk|genie-?key|sso-key|dpop|hmac)[\ \t]+").unwrap()
});

// More values after the first one.
static PARAMETERS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?x)\A(?:[\ \t]*=[\ \t]*(?:"(?:\\.|[^"\\\r\n])*"|\\+"[^"\\\r\n]*\\+"|[^\s,"'\\]*))?
        (?:[\ \t]*,[\ \t]*[\w*-]+[\ \t]*=[\ \t]*(?:"(?:\\.|[^"\\\r\n])*"|\\+"[^"\\\r\n]*\\+"|[^\s,"'\\]*))*"#,
    )
    .unwrap()
});

static BEARER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        "(?i)(",
        boundary!(),
        r")(?:bearer)\s+[a-z0-9._~+/=-]+"
    ))
    .unwrap()
});

static TOKENS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        "(?ix)(",
        boundary!(),
        r")(?:(?:sk-|rk-|key-|glpat-|hf_)[a-z0-9_-]{8,}|gh[pousr]_[a-z0-9_]{8,}|github_pat_[a-z0-9_]+|[sr]k_(?:live|test|prod)_[a-z0-9]{8,}
            |xox[baprs]-[a-z0-9-]+|AKIA[A-Z0-9]{16}|AIza[a-z0-9_-]{30,}|eyJ[a-z0-9_-]+\.[a-z0-9_-]+\.[a-z0-9_-]+)",
    ))
    .unwrap()
});

// No boundary: other text can precede the key directly. The second capture keeps quotes
// balanced.
static XAI_KEYS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)()xai-(["']{0,2})[a-z0-9_-]{8,}"#).unwrap());

// Credentials in URLs, between the scheme and the `@` before the host. Slashes
// can be escaped, as some programs do in JSON. This is a
// separate search because an unfinished password would otherwise be rescanned
// after every other match on the same line.
static URLS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?ix)
    # A password may contain an unescaped `@`, and in database URLs also a `/`.
    # Excluding `?` there keeps a port apart from an `@` in the query.
    ((?:postgres|mysql|mariadb|mongodb|redis|amqp)[a-z0-9+]*:\\*/\\*/)[^\s:/"'`<>\\]*:[^\s?"'`<>\\]*(@)
    |(:\\*/\\*/)[^\s:/"'`<>\\]*:[^\s/"'`<>\\]*(@)
    # Git hosts accept a token alone in place of the user name.
    |(https?:\\*/\\*/)[^\s/?\#"'`<>\\]+(@)
        "#,
    )
    .unwrap()
});

// The same, percent-encoded inside another URL. `%2F` ends the host.
static ENCODED_URLS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(%3A%2F%2F)(?:[a-z0-9._~!$*+'()-]|%[013-9a-f][0-9a-f]|%2[0-9a-e])*(%40)")
        .unwrap()
});

// Where curl takes cookies: as a value of its own, or in a header. Many programs
// have a `-b` flag. For curl it can hold cookies. A line can end in a backslash
// before the value.
static CURL_COOKIE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?x)\s(?:
        (-b|--cookie(?:=|\s|\\\r?\n))(?:\s|\\\r?\n)*
        |(?:-H|--header)=?(?:\s|\\\r?\n)*(?i:
            (\$?["'])(?:set-)?cookie2?\s*(?::|\\(?:x3a|u0{0,2}3a|0?72))\s*
            |(?:set-)?cookie2?\s*:((?:\\[\ \t])*)))"#,
    )
    .unwrap()
});

// Text that only looks like shell input, such as a command inside clipped JSON, can
// use quotes in ways that a shell would not. Mask at least what these match there.
static CURL_VALUE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?xmR)\A(?:
        # More text can follow a closing quote directly, but not a new command. An
        # unclosed quote ends with the line, or crafted text would be rescanned.
        (?:"[^"=\r\n]+=(?:\\.|[^"\\\r\n])*\\?(?:"|$)|'[^'=\r\n]+=[^'\r\n]*(?:'|$))
            (?:\\+'|[^\s"';&|<>()`]|"(?:\\.|[^"\\\r\n])*\\?(?:"|$)|'[^'\r\n]*(?:'|$))*
        # An escaped single quote opens nothing.
        |[^\s"'=]+=(?:\\+'|[^\s"']|"(?:\\.|[^"\\\r\n])*\\?(?:"|$)|'[^'\r\n]*(?:'|$))+)"#,
    )
    .unwrap()
});
static COOKIE_PAIRS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(concat!(r"(?ix)\A", cookie_pairs!())).unwrap());

/// Masks the cookies of curl commands, through the end of the shell word they are in.
fn mask_curl(input: &str) -> Option<String> {
    let mut words = ShellWords {
        text: input.as_bytes(),
        closings: [0; 3],
    };
    let mut output = String::new();
    let mut copied = 0;
    let mut at = 0;
    while let Some(found) = CURL_COOKIE.captures_at(input, at) {
        // An escaped space after `Cookie:` belongs to the value.
        let space = found.get(3).filter(|space| !space.is_empty());
        let start = space.map_or(found.get(0).unwrap().end(), |space| space.start());
        let quote = found.get(2).map(|quote| quote.as_str());
        let inside = quote.and_then(|quote| Quote::opening(quote.as_bytes()));
        let (word, closed) = words.end(start, inside.map(|(quote, _)| quote));
        let rest = &input[start..];
        let looser = |pattern: &Regex| pattern.find(rest).map_or(0, |value| start + value.end());
        let (secret, other) = match found.get(1).map(|flag| flag.as_str()) {
            // Without a `=`, this is the name of a cookie file. An escape can hide it.
            Some("-b") => {
                let value = &input[start..word];
                let pair = value.contains('=') || value.contains("$'");
                (pair, looser(&CURL_VALUE))
            }
            Some(_) => (true, looser(&CURL_VALUE)),
            // This space also proves that the value ends with the word.
            None if space.is_some() => (true, 0),
            None => (true, looser(&COOKIE_PAIRS)),
        };
        let end = if secret {
            word.max(other)
        } else {
            other.max(start)
        };
        if end > start {
            output.push_str(&input[copied..start]);
            output.push_str(MASK);
            if let Some(quote) = quote.filter(|_| closed && end == word) {
                output.push_str(quote.trim_start_matches('$'));
            }
            copied = end;
        }
        at = end.max(word);
    }
    (copied > 0).then(|| output + &input[copied..])
}

#[derive(Clone, Copy)]
enum Quote {
    Single,
    Double,
    /// `$'..'`, where a backslash can escape a quote.
    Ansi,
}

impl Quote {
    /// The quote that opens at the start of `text`, and its length.
    fn opening(text: &[u8]) -> Option<(Self, usize)> {
        Some(match text {
            [b'\'', ..] => (Self::Single, 1),
            [b'"', ..] => (Self::Double, 1),
            [b'$', b'\'', ..] => (Self::Ansi, 2),
            [b'$', b'"', ..] => (Self::Double, 2),
            _ => return None,
        })
    }
}

/// Common servers accept no longer cookie headers. A quote that closes later probably
/// belongs to other text, after a command that was cut off.
const LONGEST_COOKIE: usize = 16 * 1024;

/// Finds the ends of shell words. A word joins quoted parts, escaped characters and
/// lines that end in a backslash.
struct ShellWords<'a> {
    text: &'a [u8],
    /// The end of the last string that was searched for, for each kind of quote. A
    /// quote of that kind before it would be escaped, so a string that begins there
    /// ends at the same place. Repeated searches could take quadratic time.
    closings: [usize; 3],
}

impl ShellWords<'_> {
    /// Returns the end of the word, and whether all its quotes are closed. The word
    /// can begin inside a quote.
    fn end(&mut self, mut at: usize, inside: Option<Quote>) -> (usize, bool) {
        let text = self.text;
        // After an unquoted start, a missing quote is more likely than a new command.
        let bare = inside.is_none() && Quote::opening(&text[at..]).is_none();
        let mut open = inside;
        loop {
            if let Some(quote) = open {
                let Some(end) = self.closing(at, quote) else {
                    // An unclosed quote ends with the line.
                    let line = text[at..]
                        .iter()
                        .position(|b| matches!(b, b'\r' | b'\n'))
                        .unwrap_or(text.len() - at);
                    return (at + line, false);
                };
                at = end;
            }
            open = None;
            if let Some((quote, length)) = Quote::opening(&text[at..]) {
                at += length;
                open = Some(quote);
                continue;
            }
            let length = match text.get(at) {
                Some(b'\\') => self.escape(at),
                Some(b';' | b'&' | b'|' | b'<' | b'>' | b'(' | b')' | b'`') if !bare => 0,
                Some(b) if !b.is_ascii_whitespace() => 1,
                _ => 0,
            };
            if length == 0 {
                return (at, true);
            }
            at += length;
        }
    }

    /// Whether these backslashes are only one, which JSON doubled once or more often. That
    /// needs a string in double quotes around it.
    fn doubled(&self, at: usize, slashes: usize) -> bool {
        if slashes < 2 || !slashes.is_power_of_two() {
            return false;
        }
        let (mut inside, mut escaped) = (false, false);
        for &byte in &self.text[at.saturating_sub(4096)..at] {
            inside = !matches!(byte, b'\r' | b'\n') && inside ^ (byte == b'"' && !escaped);
            escaped = byte == b'\\' && !escaped;
        }
        inside
    }

    fn closing(&mut self, start: usize, quote: Quote) -> Option<usize> {
        if self.closings[quote as usize] <= start {
            let mut at = start;
            self.closings[quote as usize] = loop {
                match self.text.get(at) {
                    Some(b'\\') if matches!(quote, Quote::Ansi) => {
                        let rest = &self.text[at..];
                        let slashes = rest.iter().take_while(|b| **b == b'\\').count();
                        let escapes = slashes % 2 == 1
                            || rest.get(slashes) == Some(&b'\'') && self.doubled(at, slashes);
                        at += slashes + usize::from(escapes);
                        continue;
                    }
                    Some(b'\\') if !matches!(quote, Quote::Single) => at += 1,
                    Some(b'"') if matches!(quote, Quote::Double) => break at + 1,
                    Some(b'\'') if !matches!(quote, Quote::Double) => break at + 1,
                    Some(_) => {}
                    None => break usize::MAX,
                }
                at += 1;
            };
        }
        Some(self.closings[quote as usize]).filter(|end| end - start <= LONGEST_COOKIE)
    }

    /// The length of the backslashes at `at` and what they escape, or zero if they
    /// only lead to the next line and a new word begins there.
    fn escape(&self, at: usize) -> usize {
        let text = &self.text[at..];
        let slashes = text.iter().take_while(|b| **b == b'\\').count();
        let line = match &text[slashes..] {
            [b'\r', b'\n', ..] => 2,
            [b'\r' | b'\n', ..] => 1,
            _ => 0,
        };
        match text.get(slashes + line) {
            next if line > 0 => match next.is_none_or(u8::is_ascii_whitespace) {
                true => 0,
                false => slashes + line,
            },
            Some(b'\'') if self.doubled(at, slashes) => slashes + 1,
            // The backslashes only escape each other.
            Some(b'"' | b'\'') if slashes % 2 == 0 => slashes,
            // Before a space their number says little, since JSON doubles them.
            Some(_) => slashes + 1,
            None => slashes,
        }
    }
}

fn mask(input: &str) -> Cow<'_, str> {
    fn apply(text: &mut Cow<'_, str>, pattern: &Regex, kept: &str) {
        if let Cow::Owned(masked) = pattern.replace_all(text, kept) {
            *text = Cow::Owned(masked);
        }
    }
    let mut text = Cow::Borrowed(input);
    apply(&mut text, &PEM, MASK);
    apply(&mut text, &URLS, "${1}${3}${5}[REDACTED]${2}${4}${6}");
    apply(&mut text, &ENCODED_URLS, "${1}[REDACTED]${2}");
    if input.contains("curl") {
        if let Some(masked) = mask_curl(&text) {
            text = Cow::Owned(masked);
        }
    }
    if let Some(masked) = mask_secrets(&text) {
        text = Cow::Owned(masked);
    }
    text
}

/// Masks cookies, assigned values, tokens, and passwords in the arguments of some
/// programs. Where two of them overlap, all of both is hidden.
fn mask_secrets(input: &str) -> Option<String> {
    let mut words = shell::Words::new(input);
    // What to replace, and what to put in front of the mask and behind it.
    let mut secrets: Vec<(Range<usize>, [Cow<str>; 2])> = vec![];
    for pattern in [&COOKIES, &TOKENS, &XAI_KEYS] {
        secrets.extend(pattern.captures_iter(input).map(|found| {
            let whole = found.get(0).unwrap();
            let start = found.get(1).map_or(whole.start(), |kept| kept.end());
            let quotes = found.get(2).map_or("", |quotes| quotes.as_str());
            (start..whole.end(), ["".into(), quotes.into()])
        }));
    }
    // `Bearer` can also end what follows another one.
    let mut at = 0;
    while let Some(found) = BEARER.captures_at(input, at) {
        let start = found.get(1).unwrap().end();
        secrets.push((start..found.get(0).unwrap().end(), Default::default()));
        at = start + "bearer".len();
    }
    // How far the two ways to read a value have come, so that no text is read often.
    let (mut at, mut matched, mut covered, mut enclosed) = (0, 0, 0, 0);
    while let Some(found) = ASSIGNED.captures_at(input, at) {
        // The value can hold the name of another secret, whose value goes further.
        at = found.get(0).unwrap().end();
        // A plain value inside another one ends with it. Only these can go further.
        let further = |prefix: &str| {
            let start = input.as_bytes()[at..].get(..prefix.len());
            start.is_some_and(|start| start.eq_ignore_ascii_case(prefix.as_bytes()))
        };
        let name = found.name("name");
        let header = found[1].trim_end().ends_with(':')
            && name.is_some_and(|name| {
                name.as_str()
                    .to_ascii_lowercase()
                    .ends_with("authorization")
            });
        let scheme = SCHEME.find(&input[at..]).filter(|_| header);
        if at < matched
            && scheme.is_none()
            && !["'", "\"", "bearer", "basic"].into_iter().any(further)
        {
            continue;
        }
        let Some(value) = ASSIGNED_VALUE.find(&input[at..]) else {
            continue;
        };
        let mut secret = at..at + value.end();
        matched = matched.max(secret.end);
        if at >= covered {
            // After a colon, the value is more likely a field or prose than a command.
            let stops = match found[1].trim_end().ends_with(':') {
                true => shell::FIELD,
                false => shell::VALUE,
            };
            let command = name.is_none_or(|name| shell::in_command(input, name.range()));
            let end = match &scheme {
                // The value can begin with another name, which is read on its own.
                Some(scheme) => {
                    let end = words.word(at + scheme.end(), stops, false, command);
                    PARAMETERS
                        .find(&input[end..])
                        .map_or(end, |more| end + more.end())
                }
                None => {
                    covered = words.word(at, stops, true, command);
                    covered
                }
            };
            // The pattern also takes the backslashes of a closing quote.
            let more = input.get(end..secret.end).unwrap_or_default();
            if end > at && more.bytes().all(|b| b == b'\\') {
                secret = shell::inside_json_quotes(input, at..end);
            }
        }
        // An additional form, see `shell::opened`.
        let mut closing = String::new();
        if let Some(name) =
            name.filter(|_| at >= enclosed && (header || found[1].trim_end().ends_with('=')))
        {
            let open = shell::opened(input, name.start());
            if let Some((end, quote)) = open.and_then(|open| words.end_inside(at, &open)) {
                enclosed = end;
                if end >= secret.end {
                    (secret.end, closing) = (end, quote);
                }
            }
        }
        // A number in JSON inside text becomes a string, so that it stays valid.
        let key = found.get(1).unwrap().as_str().trim_end();
        let key = key.strip_suffix(':').map_or("", str::trim_end);
        let quote = &key[key.trim_end_matches('"').trim_end_matches('\\').len()..];
        let value = &input[secret.clone()];
        let bare = secret.start == at && !value.starts_with(['"', '\'', '\\', '$']);
        let quote = if bare && quote.starts_with('\\') {
            quote
        } else {
            ""
        };
        let behind = match closing.is_empty() {
            true => quote.into(),
            false => closing.into(),
        };
        secrets.push((secret, [quote.into(), behind]));
    }
    let arguments = shell::arguments(input, &mut words);
    secrets.extend(
        arguments
            .into_iter()
            .map(|secret| (secret, Default::default())),
    );
    for (secret, quote) in forms::quoted_words(input) {
        secrets.push((secret, [quote.into(), quote.into()]));
    }
    secrets.sort_by_key(|(secret, _)| secret.start);

    let mut output = String::new();
    let mut copied = 0;
    let mut secrets = secrets.into_iter().peekable();
    while let Some((mut secret, [front, mut behind])) = secrets.next() {
        while let Some((next, [_, quotes])) = secrets.next_if(|(next, _)| next.start < secret.end) {
            if next.end > secret.end {
                (secret.end, behind) = (
                    next.end,
                    if front.is_empty() {
                        quotes
                    } else {
                        front.clone()
                    },
                );
            }
        }
        output.push_str(&input[copied..secret.start]);
        for part in [&front, MASK, &behind] {
            output.push_str(part);
        }
        copied = secret.end;
    }
    (copied > 0).then(|| output + &input[copied..])
}

static HOME: LazyLock<Regex> = LazyLock::new(|| {
    // The optional separator lets a Windows profile contain spaces. Keep
    // that separator when replacing the profile portion of the path.
    Regex::new(r#"(?i:(?:[\\/]{2}\?[\\/])?[a-z]:[\\/]+users[\\/]+(?:[^\\/\r\n"':]+([\\/]|$)|[^\\/\s"':]+))|/(?:Users|home)/[^/\s"':]+"#).unwrap()
});

pub fn text(input: &str) -> String {
    clean(input, false, 0)
}

// Tool arguments and nested payloads are often JSON encoded inside a string.
// Redact decoded fields so escaping stays valid when the JSON is exported.
fn clean(input: &str, hide_home: bool, depth: usize) -> String {
    if input.trim_start().starts_with(['{', '[', '"']) {
        // Each string decode restarts serde_json's own nesting counter.
        if depth >= 128 || !crate::hf_dataset::fits_json_budget(input.as_bytes()) {
            return MASK.to_owned();
        }
        if let Ok(mut decoded) = serde_json::from_str::<Value>(input) {
            sanitize(&mut decoded, hide_home, depth + 1);
            return decoded.to_string();
        }
    }
    let masked = mask(input);
    if hide_home {
        HOME.replace_all(&masked, "~$1").into_owned()
    } else {
        masked.into_owned()
    }
}

pub fn value(v: &mut Value) {
    sanitize(v, false, 0);
}

/// Scrub a previously indexed session, including all loaded lazy payloads.
/// The caller must load the complete session and replace the old key/index
/// entries transactionally. Preflight the old-to-new key map (a summary-only
/// ParsedSession suffices), reject duplicate destinations or unrelated owners,
/// and remap lineage from the original keys before rebuilding FTS/analytics.
/// Never upsert a changed key over another owner during a partial migration.
pub fn parsed_session(session: &mut stratum_types::ParsedSession) -> anyhow::Result<()> {
    use crate::hf_dataset::{cleaned_native_id, full_text, scrub_dates, set_native_id, valid_date};
    use stratum_types::{EventKind, HarnessKind};

    let hf = session.summary.harness == HarnessKind::HfDataset;
    let native_id = hf.then(|| cleaned_native_id(&session.summary));
    // Process one record at a time so a large session does not need a
    // second complete copy. The wire form covers spawn hints and raw JSON.
    macro_rules! scrub {
        ($item:expr) => {{
            let mut encoded = serde_json::to_value(&$item)?;
            value(&mut encoded);
            $item = serde_json::from_value(encoded)?;
        }};
    }
    scrub!(session.summary);
    // Restore clipped text before sanitizing. A clipped JSON string or PEM
    // body is not necessarily recognizable in isolation.
    if hf {
        let raw: std::collections::HashMap<_, _> = session
            .payloads
            .iter()
            .filter_map(|p| p.raw.as_ref().map(|v| (p.event_index, v)))
            .collect();
        for event in &mut session.events {
            let (content, reasoning) = match &mut event.kind {
                EventKind::UserPrompt { content }
                | EventKind::AssistantOutput { content }
                | EventKind::SystemOrState {
                    detail: content, ..
                } => (content, false),
                EventKind::Reasoning { content, .. } => (content, true),
                _ => continue,
            };
            if let std::borrow::Cow::Owned(full) = full_text(
                content,
                raw.get(&event.index).copied(),
                HarnessKind::HfDataset,
                reasoning,
            ) {
                *content = full;
            }
        }
    }
    for payload in &mut session.payloads {
        scrub!(*payload);
        if hf {
            if let Some(raw) = &mut payload.raw {
                scrub_dates(raw, &["timestamp", "timestamp_ms", "started_at_ms"]);
            }
        }
    }
    for edge in &mut session.edges {
        scrub!(*edge);
    }
    let payloads: std::collections::HashMap<_, _> = session
        .payloads
        .iter()
        .map(|payload| (payload.event_index, payload))
        .collect();
    for event in &mut session.events {
        scrub!(*event);
        event.timestamp_ms = event.timestamp_ms.filter(|&ms| valid_date(ms));
        if let Some(payload) = payloads.get(&event.index) {
            // A clipped JSON preview may end inside an escaped credential.
            // Rebuild it from the already cleaned full value.
            match &mut event.kind {
                EventKind::ToolCall {
                    arguments_preview, ..
                } => {
                    if let Some(args) = &payload.arguments {
                        *arguments_preview = stratum_types::preview(args);
                    }
                }
                EventKind::ToolResult {
                    output_preview,
                    output_byte_len,
                    diff_preview,
                    has_more,
                    ..
                } => {
                    if let Some(output) = &payload.output {
                        *output_preview = stratum_types::preview(output);
                        *output_byte_len = output.len();
                        *has_more = output.len() > output_preview.len();
                    }
                    if let Some(diff) = &payload.diff {
                        *diff_preview = Some(stratum_types::preview(diff));
                        *has_more |= diff.len() > stratum_types::PREVIEW_BYTES;
                    }
                }
                _ => {}
            }
        }
    }
    if let Some(native_id) = native_id {
        set_native_id(session, native_id);
        if !valid_date(session.summary.started_at_ms) {
            session.summary.started_at_ms = 0;
        }
        session.summary.ended_at_ms = session.summary.ended_at_ms.filter(|&ms| valid_date(ms));
        session.summary.duration_ms = session
            .summary
            .ended_at_ms
            .map(|end| end.saturating_sub(session.summary.started_at_ms).max(0));
    }
    Ok(())
}

pub(crate) fn export(v: &mut Value) {
    sanitize(v, true, 0);
}

fn sanitize(v: &mut Value, hide_home: bool, depth: usize) {
    match v {
        Value::Object(map) => {
            match map.get("type").and_then(Value::as_str) {
                Some("session-owner") => {
                    map.clear();
                    return;
                }
                Some("api-request-blob") => {
                    map.remove("message");
                }
                _ => {}
            }
            map.retain(|key, item| {
                if contains_secret(key) {
                    return false;
                }
                let key = key.to_ascii_lowercase().replace('-', "_");
                if key.starts_with("session_owner.")
                    || matches!(
                        key.as_str(),
                        "api_request_route.credential"
                            | "api_request_blob.message"
                            | "credential"
                            | "credentialid"
                            | "credential_id"
                            | "authorization"
                            | "signature"
                    )
                {
                    return false;
                }
                if matches!(
                    key.as_str(),
                    "apikey"
                        | "api_key"
                        | "token"
                        | "authtoken"
                        | "secret_key"
                        | "secret_access_key"
                        | "secretaccesskey"
                        | "secretkey"
                        | "sshpass"
                        | "mysql_pwd"
                        | "clientsecret"
                        | "accesstoken"
                        | "refreshtoken"
                        | "secret"
                        | "private_key"
                ) || [
                    "_api_key",
                    "_token",
                    "_secret",
                    "_secret_access_key",
                    // Without a separator, as in `sessionCookie`.
                    "cookie",
                    "cookies",
                    "password",
                    "passwd",
                    "_mysql_pwd",
                ]
                .iter()
                .any(|suffix| key.ends_with(suffix))
                {
                    *item = Value::String(MASK.into());
                }
                true
            });
            // Recorded HTTP headers can be lists of names and values.
            let header = map.get("name").and_then(Value::as_str);
            if header.is_some_and(|name| {
                name.eq_ignore_ascii_case("cookie") || name.eq_ignore_ascii_case("set-cookie")
            }) {
                if let Some(value) = map.get_mut("value") {
                    *value = Value::String(MASK.into());
                }
            }
            // Additional forms, see `forms`.
            let program = ["command", "cmd", "program", "executable"]
                .iter()
                .find_map(|key| map.get(*key)?.as_str().map(str::to_owned));
            for key in ["args", "argv", "arguments"] {
                if let Some(Value::Array(items)) = map.get_mut(key) {
                    forms::mask_words(items, program.as_deref());
                }
            }
            map.values_mut()
                .for_each(|item| sanitize(item, hide_home, depth + 1));
        }
        Value::Array(items) => {
            rest_of_keys(items);
            forms::mask_words(items, None);
            items
                .iter_mut()
                .for_each(|item| sanitize(item, hide_home, depth + 1))
        }
        Value::String(s)
            if hide_home || s.trim_start().starts_with(['{', '[', '"']) || contains_secret(s) =>
        {
            *s = clean(s, hide_home, depth)
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn redacts_assigned_pem_and_nested_encoded_keys_idempotently() {
        let block =
            "-----BEGIN RSA PRIVATE KEY-----\r\nprivate-body\r\n-----END RSA PRIVATE KEY-----";
        let nested = json!({"secret_access_key":"hidden key","safe":"visible"});
        let mut data = json!([
            {"secret_access_key":"hidden structured", "AWS_SECRET_ACCESS_KEY":"hidden aws"},
            {"args":serde_json::to_string(&nested.to_string()).unwrap()},
            format!("TOKEN={block} after"),
            format!("password=\"{block}\" after"),
            format!("--secret {block} after"),
            "-----BEGIN PRIVATE KEY-----\nprivate-body…",
        ]);
        value(&mut data);
        let once = data.clone();
        value(&mut data);
        assert_eq!(once, data);
        assert_eq!(data[0]["secret_access_key"], MASK);
        assert_eq!(data[2], "TOKEN=[REDACTED] after");
        assert_eq!(data[3], "password=[REDACTED] after");
        assert_eq!(data[4], "--secret [REDACTED] after");
        for sensitive in ["private-body", "hidden", "PRIVATE KEY"] {
            assert!(!data.to_string().contains(sensitive));
        }
        let encoded: String = serde_json::from_str(data[1]["args"].as_str().unwrap()).unwrap();
        let decoded: Value = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, json!({"secret_access_key":MASK,"safe":"visible"}));
        export(&mut data);
        assert_eq!(data, once);
    }

    #[test]
    fn windows_profiles_and_cross_platform_credential_paths() {
        let mut data = json!([
            r"\\?\C:\Users\Alex Doe\repo",
            "c:/users/alex/repo",
            r"D:\Users\Alex\src"
        ]);
        export(&mut data);
        assert_eq!(data, json!([r"~\repo", "~/repo", r"~\src"]));
        assert!(is_sensitive(Path::new(r"C:\repo\.env.local")));
    }

    #[test]
    fn redacts_xai_keys_inside_json_and_urls() {
        let key = "xai-hidden0123456789";
        let mut data = json!({
            "note": format!("use {key} here"),
            "encoded": format!(r#"{{"args":["{key}"]}}"#),
            "url": format!("https://api.example.com/v1?k={key}&page=2"),
        });
        value(&mut data);
        assert!(!data.to_string().contains("hidden"), "{data}");
        assert_eq!(
            data["url"],
            "https://api.example.com/v1?k=[REDACTED]&page=2"
        );
        for (input, expected) in [
            // Clipped JSON stays text, so an escape can precede the key.
            (
                format!(r#"{{"out":"line\n{key}"#),
                r#"{"out":"line\n[REDACTED]"#,
            ),
            (
                format!("https://example.com/?next=%3Fk%3D{key}"),
                "https://example.com/?next=%3Fk%3D[REDACTED]",
            ),
            (
                format!("{key}-Cookie: sid=hidden1"),
                "[REDACTED]: [REDACTED]",
            ),
            (
                "curl -H \"X-Key: xai-\"hidden0123 u".into(),
                "curl -H \"X-Key: [REDACTED]\" u",
            ),
            ("the xai-org account".into(), "the xai-org account"),
        ] {
            assert_eq!(text(&input), expected);
        }
        let long = format!("/logs/xai-{}.jsonl", "a1".repeat(40));
        assert!(is_sensitive(Path::new(&long)));
        assert!(is_sensitive(Path::new(&long.to_uppercase())));
        assert!(!is_sensitive(Path::new(
            "/logs/-work-xai-inference/a.jsonl"
        )));
        assert!(!is_sensitive(Path::new(
            "/logs/-work-xai-inference-service-with-a-very-long-project-name/a.jsonl"
        )));
        assert!(is_sensitive(Path::new(
            "/logs/xai-cache-sk-hidden1234/a.jsonl"
        )));
        assert!(is_sensitive(Path::new(
            "/logs/rollout-fooxai-sk-hidden1234.jsonl"
        )));
        assert!(is_sensitive(Path::new(
            "/logs/xai-cache-AKIAABCDEFGHIJKLMNOP/a.jsonl"
        )));
    }

    #[test]
    fn redacts_credentials_in_urls_only() {
        for (input, expected) in [
            (
                "postgresql://app:hidden@db:5432/main",
                "postgresql://[REDACTED]@db:5432/main",
            ),
            (
                "postgresql+psycopg2://app:hid/den@h@db/main?ssl=1",
                "postgresql+psycopg2://[REDACTED]@db/main?ssl=1",
            ),
            (
                r#"response={"dsn":"postgres:\/\/app:hidden@db\/main"}"#,
                r#"response={"dsn":"postgres:\/\/[REDACTED]@db\/main"}"#,
            ),
            ("redis://:hidden@cache/0", "redis://[REDACTED]@cache/0"),
            (
                "mongodb+srv://a:hidden@h1:1,h2:2/x",
                "mongodb+srv://[REDACTED]@h1:1,h2:2/x",
            ),
            (
                "git clone https://bot:hid@den@example.com/a.git",
                "git clone https://[REDACTED]@example.com/a.git",
            ),
            (
                "https://hidden@example.com/a.git",
                "https://[REDACTED]@example.com/a.git",
            ),
            (
                "ftp://me:hid?den#1@example.com",
                "ftp://[REDACTED]@example.com",
            ),
            (
                "https://p.example/?u=https%3A%2F%2Fbot%3Ahidden%40git.example%2Fa",
                "https://p.example/?u=https%3A%2F%2F[REDACTED]%40git.example%2Fa",
            ),
            (
                "https://p.example/?u=https%3A%2F%2Fa%3Ahid(den)'s%40db.example",
                "https://p.example/?u=https%3A%2F%2F[REDACTED]%40db.example",
            ),
            (
                r#"psql \"postgres://a:hidden@h/d\" -c x"#,
                r#"psql \"postgres://[REDACTED]@h/d\" -c x"#,
            ),
        ] {
            assert_eq!(text(input), expected);
            // Masked text can be masked again, for example on export.
            assert_eq!(text(expected), expected);
            let mut data = json!({"items": [input]});
            value(&mut data);
            assert_eq!(data["items"][0], expected);
        }
        for plain in [
            "http://localhost:4873/@scope/pkg",
            "postgres://db:5432/main?application_name=a@b",
            "ssh://git@example.com/a.git",
            "https://example.com/a?mail=b@c.example",
            "https://example.com?mail=b@c.example",
            "git@example.com:a/b.git",
            "https://p.example/?u=https%3A%2F%2Fgit.example%2Fa%3Fm%3Db%40c",
            "https://medium.example/@author",
        ] {
            assert_eq!(text(plain), plain);
        }
    }

    #[test]
    fn masking_stays_linear_on_a_line_without_spaces() {
        let line = "postgres://u:pxai-abcdefgh/https%3A%2F%2Fu%3Ap%40h/".repeat(20_000);
        let start = std::time::Instant::now();
        assert!(!text(&line).contains("abcdefgh"));
        // About a second in a debug build. Quadratic scanning takes minutes.
        assert!(start.elapsed().as_secs() < 30);
    }

    #[test]
    fn redacts_cookies_in_headers_flags_and_json() {
        for (input, expected) in [
            (
                "Cookie: sid=hidden1; theme=hidden2\r\nHost: example.com",
                "Cookie: [REDACTED]\r\nHost: example.com",
            ),
            (
                "Set-Cookie: sid=\"hidden 1\"; Path=/; HttpOnly\nx",
                "Set-Cookie: [REDACTED]\nx",
            ),
            (
                "curl -H 'Cookie: a=hidden1; b=hidden2' https://example.com",
                "curl -H 'Cookie: [REDACTED]' https://example.com",
            ),
            (
                r#"curl -H "cookie: a=hidden1; b=hidden2" "https://example.com""#,
                r#"curl -H "cookie: [REDACTED]" "https://example.com""#,
            ),
            (
                "curl --cookie 'a=hidden1; b=hidden2' -b 'c=hidden3; d=hidden4' -b e=hidden5 u",
                "curl --cookie [REDACTED] -b [REDACTED] -b [REDACTED] u",
            ),
            (
                r#"Cookie: a="hidden1\hidden2"; b=hidden3"#,
                "Cookie: [REDACTED]",
            ),
            (
                r#"curl -H "Cookie: a=\"hidden1\\hidden2\"; b=hidden3" https://example.com"#,
                r#"curl -H "Cookie: [REDACTED]" https://example.com"#,
            ),
            (
                r#"curl -H "Cookie: a=\"hidden1\"; b=hidden2" https://example.com"#,
                r#"curl -H "Cookie: [REDACTED]" https://example.com"#,
            ),
            (
                r#"-d "{\"Cookie\": \"a=hidden1; b=hidden2\"}""#,
                r#"-d "{\"Cookie\": \"[REDACTED]\"}""#,
            ),
            (
                "curl -ba=hidden1 -b b='hidden 2' -b c=\"hidden 3\"hidden4 u",
                "curl -b[REDACTED] -b [REDACTED] -b [REDACTED] u",
            ),
            (
                "curl -b 'sid=hidden1;'theme=hidden2 -b \"a=hidden3;\"'b=hidden4' u",
                "curl -b [REDACTED] -b [REDACTED] u",
            ),
            (
                "curl -b 'sid=hidden1';echo ok && curl -b \"a=hidden2\"|wc",
                "curl -b [REDACTED];echo ok && curl -b [REDACTED]|wc",
            ),
            (
                r#"$(curl -b 'a=hidden1;'"b=hidden2\" hidden3") curl -b 'a=hidden4'>out"#,
                "$(curl -b [REDACTED]) curl -b [REDACTED]>out",
            ),
            (
                "curl -b 'a=hidden1\r\ncurl -b a=\"hidden2 \\\nok",
                "curl -b [REDACTED]\r\ncurl -b [REDACTED]\nok",
            ),
            (
                r#"curl -b "sid=\"hidden1\"; theme=hidden2" u"#,
                "curl -b [REDACTED] u",
            ),
            ("COOKIE=sid=hidden1 npm test", "COOKIE=[REDACTED] npm test"),
            (
                "SESSION_COOKIE=hidden1 run",
                "SESSION_COOKIE=[REDACTED] run",
            ),
        ] {
            assert_eq!(text(input), expected);
            assert_eq!(text(expected), expected);
        }
        let mut data = json!({
            "headers": {"Cookie": "a=hidden", "set-cookie": ["b=hidden"], "Accept": "*/*"},
            "cookies": [{"name": "sid", "value": "hidden"}],
            "sessionCookie": "c=hidden; d=hidden",
            "body": r#"{"cookie":"a=hidden"}"#,
            "har": [{"name": "Cookie", "value": "a=hidden"}],
            "remotes": {"https://bot:hidden@example.com": 1, "https%3A%2F%2Fb%3Ahidden%40h": 2},
        });
        value(&mut data);
        assert!(!data.to_string().contains("hidden"), "{data}");
        assert_eq!(data["headers"]["Accept"], "*/*");
        for plain in [
            "git checkout -b feature=cleanup",
            "curl --cookie-jar jar.txt -b jar.txt u",
            "Clear your cookies, then retry",
        ] {
            assert_eq!(text(plain), plain);
        }
    }

    #[test]
    fn redacts_curl_cookies_through_the_end_of_the_shell_word() {
        for (input, expected) in [
            // Escaped spaces.
            (
                r"curl -b sid=hidden1\ hidden2\;\ b=hidden3 u",
                "curl -b [REDACTED] u",
            ),
            (
                r"curl --cookie sid=hidden1\ hidden2 --cookie=a='hidden 3' u",
                "curl --cookie [REDACTED] --cookie=[REDACTED] u",
            ),
            (
                r"curl -H Cookie:\ a=hidden1\;\ b=hidden2 https://example.com",
                "curl -H Cookie:[REDACTED] https://example.com",
            ),
            // Line breaks: inside quotes, and escaped within and before a word.
            (
                "curl -b 'a=hidden1;\n b=hidden2' \\\n  -H 'Accept: */*' u",
                "curl -b [REDACTED] \\\n  -H 'Accept: */*' u",
            ),
            (
                "curl -b \"a=hidden1;\r\nb=hidden2\" u",
                "curl -b [REDACTED] u",
            ),
            (
                "curl -b a=hidden1\\\nhidden2 -b \\\r\n  b=hidden3\\\r\nhidden4 u",
                "curl -b [REDACTED] -b \\\r\n  [REDACTED] u",
            ),
            (
                "curl -b 'a=hidden1'\\\n  -o out u",
                "curl -b [REDACTED]\n  -o out u",
            ),
            (
                "curl -H 'Cookie: a=hidden1;\n b=hidden2' -H \"cookie: c=hidden3\\\nhidden4\" u",
                "curl -H 'Cookie: [REDACTED]' -H \"cookie: [REDACTED]\" u",
            ),
            (
                "curl --header \\\n 'Cookie: a=hidden1;\nb=hidden2' u",
                "curl --header \\\n 'Cookie: [REDACTED]' u",
            ),
            // ANSI-C quotes.
            (
                r"curl -b $'a=hidden1\'hidden2; b=hidden3\n' u",
                "curl -b [REDACTED] u",
            ),
            (
                r"curl --cookie $'a=hidden1\' hidden2' u",
                "curl --cookie [REDACTED] u",
            ),
            (
                r"curl -H $'Cookie: a=hidden1\'hidden2;\tb=hidden3' u",
                "curl -H $'Cookie: [REDACTED]' u",
            ),
            (
                r"curl -b a=hidden1$'\x20 hidden2'\ hidden3 u",
                "curl -b [REDACTED] u",
            ),
            // An escape can hide what makes it a cookie.
            (
                r"curl -b a=hidden1\'hidden2 u and text",
                "curl -b [REDACTED] u and text",
            ),
            (
                r"curl -b $'a\x3dhidden1 hidden2' -H $'Cookie\x3a a=hidden3 b' u",
                r"curl -b [REDACTED] -H $'Cookie\x3a [REDACTED]' u",
            ),
            // The usual way to put a single quote in a single-quoted string.
            (
                r"curl -b 'a=it'\''s hidden1; b=hidden2' u",
                "curl -b [REDACTED] u",
            ),
            (
                r#"curl -H 'Cookie: a=hidden1'\''hidden2'"; b=hidden3" u"#,
                "curl -H 'Cookie: [REDACTED]' u",
            ),
            // Not valid shell input, but masked before and still is.
            (
                r#"curl -H "Cookie: a="hidden 1"; b=hidden2" u"#,
                r#"curl -H "Cookie: [REDACTED]" u"#,
            ),
            (
                "curl -H Cookie: a=hidden1; b=hidden2",
                "curl -H Cookie: [REDACTED]",
            ),
            (
                "curl -H 'Cookie: a=hidden1; b=hidden2\nnext line",
                "curl -H 'Cookie: [REDACTED]\nnext line",
            ),
        ] {
            assert_eq!(text(input), expected);
            assert_eq!(text(expected), expected);
        }
        for plain in [
            "curl -b 'my jar.txt' -H 'Accept: a=b' u",
            "curl -b $JAR \\\n  -d a=b u",
            "curl -b \\\n  jar.txt 'https://example.com/?a=b'",
            "curl -H 'X-Cookie-Policy: a=b' u",
        ] {
            assert_eq!(text(plain), plain);
        }
    }

    #[test]
    fn redacts_assigned_values_through_the_end_of_the_shell_word() {
        for (input, expected) in [
            (r"PASSWORD=$'hid\'den 1' run", "PASSWORD=[REDACTED] run"),
            (r"TOKEN=hidden1\ hidden2\;x run", "TOKEN=[REDACTED] run"),
            (r"password='it'\''s hidden' x", "password=[REDACTED] x"),
            ("--password \\\n  hidden1 x", "--password [REDACTED] x"),
            ("PGPASSWORD=hidden psql", "PGPASSWORD=[REDACTED] psql"),
            ("TOKEN=hid\" den\" run", "TOKEN=[REDACTED] run"),
            (
                "echo \"TOKEN=hidden\" \"run\"",
                "echo \"TOKEN=[REDACTED]\" \"run\"",
            ),
            (r"TOKEN=hidden\\ --dry-run", "TOKEN=[REDACTED] --dry-run"),
            (
                "TOKEN='hid\"den' TOKEN=hid\" den\" run",
                "TOKEN=[REDACTED] TOKEN=[REDACTED] run",
            ),
            ("PGPASSWORD=hid,den} psql", "PGPASSWORD=[REDACTED]} psql"),
            (r"TOKEN=hid,\ den run", "TOKEN=[REDACTED] run"),
            (
                r#"out {"cmd":"TOKEN=hid\"den 1\" run","b":true}"#,
                r#"out {"cmd":"TOKEN=[REDACTED] run","b":true}"#,
            ),
            (
                r#"out {"cmd":"echo \"TOKEN=hidden\" \"run\""}"#,
                r#"out {"cmd":"echo \"TOKEN=[REDACTED]\" \"run\""}"#,
            ),
            ("TOKEN=hid'den\nhidden'hidden run", "TOKEN=[REDACTED] run"),
            (
                "token=it's fine\na\nusers' b",
                "token=[REDACTED] fine\na\nusers' b",
            ),
            (
                "token=it's fine\na\nuser's b",
                "token=[REDACTED] fine\na\nuser's b",
            ),
            ("TOKEN=hid,'den 1' run", "TOKEN=[REDACTED] run"),
            ("TOKEN=hid\"den\nhidden 1\" run", "TOKEN=[REDACTED] run"),
            (
                r"$'a\U0000000aghp_hidden12345'",
                r"$'a\U0000000a[REDACTED]'",
            ),
            (
                r#"out "{\"password\":\"hidden\\\\\"}""#,
                r#"out "{\"password\":\"[REDACTED]\"}""#,
            ),
            (
                r#"out {"a":"TOKEN=hidden","b":1,"token":123,"c":"d"}"#,
                r#"out {"a":"TOKEN=[REDACTED]","b":1,"token":[REDACTED],"c":"d"}"#,
            ),
            ("f(token=hidden, b=1)", "f(token=[REDACTED], b=1)"),
            ("TOKEN=hidden\\\\\nprintf x", "TOKEN=[REDACTED]\nprintf x"),
            (
                r#"out "{\"password\":123,\"b\":\"c\"}""#,
                r#"out "{\"password\":\"[REDACTED]\",\"b\":\"c\"}""#,
            ),
            // The first value holds the name of another secret.
            (
                "PGPASSWORD=Cookie: hidden",
                "PGPASSWORD=[REDACTED] [REDACTED]",
            ),
            (
                r#"a.jsonl:3:{"cmd":"TOKEN=\"hid den\" run","b":"c"}"#,
                r#"a.jsonl:3:{"cmd":"TOKEN=\"[REDACTED]\" run","b":"c"}"#,
            ),
            (
                r#"out {"cmd":"TOKEN='hid den'","b":"c"}"#,
                r#"out {"cmd":"TOKEN=[REDACTED]","b":"c"}"#,
            ),
            (
                r#"out "{\"password\":\"hid den\",\"b\":\"c\"}""#,
                r#"out "{\"password\":\"[REDACTED]\",\"b\":\"c\"}""#,
            ),
            (r"a\nghp_hidden12345 b", r"a\n[REDACTED] b"),
            (r"a\ntoken=hidden b", r"a\ntoken=[REDACTED] b"),
            ("a%3Dsk-hidden12345", "a%3D[REDACTED]"),
        ] {
            assert_eq!(text(input), expected);
            assert_eq!(text(expected), expected);
        }
        let mut data = json!({"PGPASSWORD": "hidden", "SSHPASS": "hidden", "MYSQL_PWD": "hidden"});
        value(&mut data);
        assert!(!data.to_string().contains("hidden"));
        // Text behind a value stays.
        for (input, rest) in [
            (
                "password: don't tell them\nit's new",
                " tell them\nit's new",
            ),
            (r#"{"token":"a","x":"y z"#, r#","x":"y z"#),
            ("token = 'a'\nlet x = 'b'", "\nlet x = 'b'"),
        ] {
            assert!(text(input).ends_with(rest), "{}", text(input));
        }
    }

    #[test]
    fn redacts_passwords_in_arguments_of_known_programs() {
        for (input, expected) in [
            (
                "sshpass -p 'hid den' ssh -p 22 h",
                "sshpass -p [REDACTED] ssh -p 22 h",
            ),
            (
                "sshpass \\\n-p hidden ssh h",
                "sshpass \\\n-p [REDACTED] ssh h",
            ),
            (
                r#"out {"cmd":"curl -b a=hidden1\\'hidden2 u","b":"c"}"#,
                r#"out {"cmd":"curl -b [REDACTED] u","b":"c"}"#,
            ),
            (
                r#"out {"cmd":"curl -b 'a=hidden1'\\''hidden 2' u","b":"c"}"#,
                r#"out {"cmd":"curl -b [REDACTED] u","b":"c"}"#,
            ),
            (
                r#"out {"cmd":"curl -sbu a:hidden\\\nhidden u"}"#,
                r#"out {"cmd":"curl -sbu [REDACTED] u"}"#,
            ),
            ("curl -sMu a:hidden u", "curl -sMu [REDACTED] u"),
            (
                "curl -sbu a:hidden https://a:1/b",
                "curl -sbu [REDACTED] https://a:1/b",
            ),
            ("mysql $-phidden d", "mysql [REDACTED] d"),
            (
                r#"out {"cmd":"curl\t-u a:hidden\tu"}"#,
                r#"out {"cmd":"curl\t-u [REDACTED]"}"#,
            ),
            (
                r#"out {"cmd":"curl \\\n  -s\t-u \\\n a:hidden u"}"#,
                r#"out {"cmd":"curl \\\n  -s\t-u \\\n [REDACTED] u"}"#,
            ),
            ("mysql -p1234:5678 d", "mysql -p[REDACTED] d"),
            ("mysql \"-phid den\" d", "mysql \"-p[REDACTED]\" d"),
            (
                "sshpass -phidden mysql -phidden d",
                "sshpass -p[REDACTED] mysql -p[REDACTED] d",
            ),
            (
                "mysql -u a -p\"hid den\" d < in.sql",
                "mysql -u a -p[REDACTED] d < in.sql",
            ),
            (
                "bash -c 'mysqldump -phidden d' && x -p1",
                "bash -c 'mysqldump -p[REDACTED] d' && x -p1",
            ),
            (
                "curl -sSu a:hidden -o f u | sh -u a:b",
                "curl -sSu [REDACTED] -o f u | sh -u a:b",
            ),
            (
                "curl --user=a:hidden --proxy-user 'b:hidden' u",
                "curl --user=[REDACTED] --proxy-user [REDACTED] u",
            ),
            (
                "curl -d \"$(mysql -phidden d)\" -u a:hidden u",
                "curl -d \"$(mysql -p[REDACTED] d)\" -u [REDACTED] u",
            ),
            (
                r#"out {"cmd":"mysql -p\"hid den\" d","b":"c"}"#,
                r#"out {"cmd":"mysql -p\"[REDACTED]\" d","b":"c"}"#,
            ),
        ] {
            assert_eq!(text(input), expected);
            assert_eq!(text(expected), expected);
        }
        for plain in [
            "mysql -u root -p db",
            "curl -u user https://example.com",
            "curl -Xu https://example.com:80/a",
            "curl -ou localhost:8080/health",
            "curl -ou '[::1]:8080/health'",
            "docker run --name mysql -p3306:3306 mysql:8",
            "docker run -p80:80 mysql",
            "ssh -p 22 host; grep -p x; mkdir -pv a:b",
            "curl -o out -fsSL https://example.com/a:b",
            "sshpass -f file ssh -p 22 host",
            "the mysql manual says -p asks",
        ] {
            assert_eq!(text(plain), plain);
        }
    }

    #[test]
    fn redacts_additional_argument_forms() {
        for (input, expected) in [
            (
                r#"run(["sshpass", "-p", "hid den", "ssh", "-p", "22"])"#,
                r#"run(["sshpass", "-p", "[REDACTED]", "ssh", "-p", "22"])"#,
            ),
            (
                "run(['tool', '--token', 'hid\\'den, 1', '--dry-run'])",
                "run(['tool', '--token', '[REDACTED]', '--dry-run'])",
            ),
            (
                r#"out {"argv":["/usr/bin/mysql","-phid \"den","db"],"b":1}"#,
                r#"out {"argv":["/usr/bin/mysql","-p[REDACTED]","db"],"b":1}"#,
            ),
            (
                r#"out {"a":"[\"curl\",\n \"-u\", \"a:hid \\\"den\", \"u\"]"}"#,
                r#"out {"a":"[\"curl\",\n \"-u\", \"[REDACTED]\", \"u\"]"}"#,
            ),
            (
                r#"spawn("sshpass", ["-p", "hidden", "ssh"])"#,
                r#"spawn("sshpass", ["-p", "[REDACTED]", "ssh"])"#,
            ),
            (
                r#"x {"command": "mysql", "args": ["-phid den"]}"#,
                r#"x {"command": "mysql", "args": ["-p[REDACTED]"]}"#,
            ),
            (
                r#"x ["env", "PASSWORD=hid den", "psql"]"#,
                r#"x ["env", "PASSWORD=[REDACTED]", "psql"]"#,
            ),
            (
                r#"x ["tool", "--password", 12345, "b"]"#,
                r#"x ["tool", "--password", "[REDACTED]", "b"]"#,
            ),
            (
                r#"x ["sshpass","-p","hid den"#,
                r#"x ["sshpass","-p","[REDACTED]"#,
            ),
            (
                "curl -H 'Authorization: token hidden' u",
                "curl -H 'Authorization: [REDACTED]' u",
            ),
            (
                "curl -H \"Authorization: Digest username=a, response=hidden\" u",
                "curl -H \"Authorization: [REDACTED]\" u",
            ),
            (
                r"curl -H Authorization:\ token\ hidden u",
                "curl -H Authorization:[REDACTED] u",
            ),
            (
                "Authorization: token hidden\nnext",
                "Authorization: [REDACTED]\nnext",
            ),
            (
                "h = \"Authorization: token \" + token\nf(\"b\")",
                "h = \"Authorization: [REDACTED]\" + token\nf(\"b\")",
            ),
            (
                "Authorization: Digest username=\"hid\", nc=1, response=\"hidden\"\nb",
                "Authorization: [REDACTED]\nb",
            ),
            (
                r#"out {"args":["-phidden"],"command":"mysql"}"#,
                r#"out {"args":["-p[REDACTED]"],"command":"mysql"}"#,
            ),
            (
                "Authorization: Digest username=\"hid\" , response = \"hid\\\"den\" b",
                "Authorization: [REDACTED] b",
            ),
            (
                r#"out {"args":["-phidden"],"cwd":"/a","env":{"A":"b"},"command":"mysql"}"#,
                r#"out {"args":["-p[REDACTED]"],"cwd":"/a","env":{"A":"b"},"command":"mysql"}"#,
            ),
            (
                r#"out {"command":"mysql","cwd":"/a","n":1,"args":["-phidden"]}"#,
                r#"out {"command":"mysql","cwd":"/a","n":1,"args":["-p[REDACTED]"]}"#,
            ),
            (
                "Authorization: Digest username = \"hid\" , response=\"hidden\" b",
                "Authorization: [REDACTED] b",
            ),
            (
                r#"out {"args":["-phidden"],"stdio":["pipe","a"],"Command":"mysql"}"#,
                r#"out {"args":["-p[REDACTED]"],"stdio":["pipe","a"],"Command":"mysql"}"#,
            ),
            (
                r#"x ["mysql","curl","-phidden"] ["sshpass","-v","mysql","-phidden"]"#,
                r#"x ["mysql","curl","-p[REDACTED]"] ["sshpass","-v","mysql","-p[REDACTED]"]"#,
            ),
            (
                r#"x ["curl","-o","sshpass","-u","a:hidden","u"]"#,
                r#"x ["curl","-o","sshpass","-u","[REDACTED]","u"]"#,
            ),
            (
                r#"out {"args":["-phidden"],"options":{"env":{"A":"b"}},"command":"mysql"}"#,
                r#"out {"args":["-p[REDACTED]"],"options":{"env":{"A":"b"}},"command":"mysql"}"#,
            ),
            (
                "env \"PASSWORD=hid den\":'hidden 2' run",
                "env \"PASSWORD=[REDACTED]\" run",
            ),
            (
                r#"x ["kubectl","exec","mysql","--","sshpass","-v","-p","hidden","ssh"]"#,
                r#"x ["kubectl","exec","mysql","--","sshpass","-v","-p","[REDACTED]","ssh"]"#,
            ),
            (
                r#"out {"args":["-phidden"],"o":{"env":{"A":"{\"b\":true}"}},"command":"mysql"}"#,
                r#"out {"args":["-p[REDACTED]"],"o":{"env":{"A":"{\"b\":true}"}},"command":"mysql"}"#,
            ),
            (
                "curl -sbu user:12345/hidden https://example.com",
                "curl -sbu [REDACTED] https://example.com",
            ),
            (
                "env \"PASSWORD=hid den\":\"hidden 2\" run",
                "env \"PASSWORD=[REDACTED]\" run",
            ),
            (
                r#"x ["kubectl","exec","sshpass","--","curl","-p","-u","a:hidden","u"]"#,
                r#"x ["kubectl","exec","sshpass","--","curl","-p","-u","[REDACTED]","u"]"#,
            ),
            (
                "curl -sbu user:12345 https://example.com",
                "curl -sbu [REDACTED] https://example.com",
            ),
            (
                "env \"PASSWORD=hid den\"]_hidden run",
                "env \"PASSWORD=[REDACTED]\" run",
            ),
            (
                r#"out "\"['tool','--token','hid\\\\',den']\"""#,
                r#"out "\"['tool','--token','[REDACTED]']\"""#,
            ),
            (
                r#"x ["mysql","-h","curl","-phidden"]"#,
                r#"x ["mysql","-h","curl","-p[REDACTED]"]"#,
            ),
            (
                r#"out "['tool', '--token', 'hid\\',den']""#,
                r#"out "['tool', '--token', '[REDACTED]']""#,
            ),
            (
                "env \"PASSWORD=hid den\",_hidden run",
                "env \"PASSWORD=[REDACTED]\" run",
            ),
            (
                "env \"PASSWORD=hid den\",hidden run",
                "env \"PASSWORD=[REDACTED]\" run",
            ),
            (
                "bash -c -- \"TOKEN=hidden run\"",
                "bash -c -- \"TOKEN=[REDACTED] run\"",
            ),
            ("a sk_live_hidden12345 b", "a [REDACTED] b"),
            (
                "a\n-----BEGIN PGP PRIVATE KEY BLOCK-----\nVersion: 1\n\nhidden\n=abcd\n-----END PGP PRIVATE KEY BLOCK-----\nb",
                "a\n[REDACTED]\nb",
            ),
            (
                "env \"PASSWORD=hid den\" run \"x\"",
                "env \"PASSWORD=[REDACTED]\" run \"x\"",
            ),
            (
                "env 'PASSWORD=hid\nden' run",
                "env 'PASSWORD=[REDACTED]' run",
            ),
            (
                "docker run -e \"DB_PASSWORD=hid den\"' hidden' i",
                "docker run -e \"DB_PASSWORD=[REDACTED]\" i",
            ),
            (
                "tool \"--password=hid den\" x",
                "tool \"--password=[REDACTED]\" x",
            ),
            (
                r#"out {"cmd":"env \"TOKEN=hid den\" run","b":"c"}"#,
                r#"out {"cmd":"env \"TOKEN=[REDACTED]\" run","b":"c"}"#,
            ),
            (
                "bash -c \"TOKEN=hidden run it\"",
                "bash -c \"TOKEN=[REDACTED] run it\"",
            ),
            ("TOKEN=hid's\nhidden' run", "TOKEN=[REDACTED] run"),
            (
                "export token=hid's\nhidden' run",
                "export token=[REDACTED] run",
            ),
            (
                "status token=O'Connor\ncopied file\nusers'notes done",
                "status token=[REDACTED]\ncopied file\nusers'notes done",
            ),
            (
                "token=O'Connor\ncopied file\nthe users' notes",
                "token=[REDACTED]\ncopied file\nthe users' notes",
            ),
        ] {
            assert_eq!(text(input), expected);
            assert_eq!(text(expected), expected);
        }
        let mut data = json!({
            "a": ["sshpass", "-p", "hid den", "ssh", "-p", "22"],
            "b": {"command": "mysql", "args": ["-phid den", "db"]},
            "c": ["docker", "run", "-e", "TOKEN=hid den", "i"],
            "d": ["tool", "--token", 12345],
            "e": ["PASSWORD=hid den", "PATH=/bin"],
            "f": ["curl", "-H", "Cookie: a=hid\"den hidden", "-b", "a=hid den", "u"],
            "g": json!(["sshpass", "-phid den"]).to_string(),
        });
        value(&mut data);
        let shown = data.to_string();
        assert!(
            !["hid", "den", "12345"]
                .iter()
                .any(|part| shown.contains(part)),
            "{shown}"
        );
        assert_eq!(data["a"][5], "22");
        let once = data.clone();
        value(&mut data);
        assert_eq!(data, once);
        for plain in [
            r#"["docker", "run", "--name", "mysql", "-p3306:3306"]"#,
            r#"x ["bash", "-lc", "make it", "-p", "b"] ("a", "b")"#,
            r#"x ["find", "mysql", "-print"]"#,
            r#"x ["sshpass", "-f", "file", "ssh", "-p", "22"]"#,
            r#"x ["curl", "-u", "user", "-b", "jar.txt", "u"]"#,
            "pk_live_abcdefghijk task_live_abcdefghijk",
            "the authorization: see token docs",
        ] {
            let kept = text(plain);
            if plain.starts_with("the") {
                assert!(kept.ends_with("token docs"), "{kept}");
            } else {
                let compact = |text: &str| text.replace(", ", ",");
                assert_eq!(compact(&kept), compact(plain));
            }
        }
    }

    #[test]
    fn masking_additional_argument_forms_stays_linear() {
        for part in [
            "[\"a\",",
            "[\"a",
            "[",
            "['a\\\\' ",
            "(\"--token\",",
            "[\\\"a\",[\"b\",",
            "env \"token=a ",
            "env \"token=a\"b",
            "'token=\"token=a'b",
            "authorization: token ",
            "[ \\n",
            "[\\",
        ] {
            let line = part.repeat(40_000);
            let start = std::time::Instant::now();
            text(&line);
            assert!(start.elapsed().as_secs() < 20, "{part}");
        }
    }

    #[test]
    fn masking_shell_words_stays_linear() {
        // Quotes of ever more backslashes, none of which closes.
        let mut text_with_quotes: String = (0..2048)
            .map(|i| format!("token={}\"a\n", "\\".repeat(2 * i + 1)))
            .collect();
        text_with_quotes += &"x".repeat(8 << 20);
        let start = std::time::Instant::now();
        text(&text_with_quotes);
        assert!(start.elapsed().as_secs() < 20);
        // A quote that is longer than what is searched hides the rest of its line.
        let long = format!("TOKEN=a\"{} hidden\" run\nb", "a".repeat(LONGEST_COOKIE));
        assert_eq!(text(&long), "TOKEN=[REDACTED]\nb");
        let start = std::time::Instant::now();
        text(&format!(
            "out {{\"cmd\":\"curl a{}x\"}}",
            "\\".repeat(8 << 20)
        ));
        assert!(start.elapsed().as_secs() < 20);
        for part in [
            "token='a ",
            "token=token=a\"",
            "token=",
            "token:",
            "\"token=a\\\"",
            "\"curl\\t",
            "\\",
            "curl \\\\\\n",
            "bearer ",
            "token='token=\"",
            "token=a\" \"",
            "token=a'b\"c\\\"d ",
            "token=\\\"a ",
            "token=$'a\\' ",
            "curl 'a ",
            "curl \"curl 'b\" ",
            "mysql -p\"a ",
            "sshpass \\\"curl -u ",
            "token=a\\\\\n",
        ] {
            let line = part.repeat(40_000);
            let start = std::time::Instant::now();
            text(&line);
            assert!(start.elapsed().as_secs() < 20, "{part}");
        }
    }

    #[test]
    fn a_cut_off_curl_command_does_not_hide_the_text_after_it() {
        let log = "progress: copied file\n".repeat(10_000);
        let input = format!("curl -b 'sid=hidden\n{log}status: job's done");
        let expected = format!("curl -b [REDACTED]\n{log}status: job's done");
        assert_eq!(text(&input), expected);
    }

    #[test]
    fn masking_curl_cookies_stays_linear() {
        for part in [
            "curl -b 'a ",
            "curl -b \"a\\\" ",
            "curl -H \"Cookie: ",
            "curl -b $'a=b\n",
            "curl -b a=\\\"\n",
            "curl -H Cookie:a=b\\",
            "\"curl -b a=\\\\'b ",
            "\"curl -b $'a=\\\\'b ",
            "curl -b \"a=\\\"\n",
        ] {
            let line = part.repeat(40_000);
            let start = std::time::Instant::now();
            text(&line);
            assert!(start.elapsed().as_secs() < 20, "{part}");
        }
    }

    #[test]
    fn redacts_private_keys_that_continue_in_the_next_block() {
        let begin = "log\n-----BEGIN PRIVATE KEY-----\nhidden1";
        let end = "hidden3\n-----END PRIVATE KEY-----\nafter";
        for (mut blocks, expected) in [
            (
                json!([{"type": "text", "text": begin}, {"type": "image", "id": "kept"},
                    {"type": "text", "text": "hidden2"}, {"type": "text", "text": end},
                    {"type": "text", "text": "last"}]),
                json!([{"type": "text", "text": "log\n[REDACTED]"}, {"type": "image", "id": "kept"},
                    {"type": "text", "text": "[REDACTED]"}, {"type": "text", "text": "[REDACTED]\nafter"},
                    {"type": "text", "text": "last"}]),
            ),
            // JSON blocks, with the key inside a string of each.
            (
                json!([
                    json!({"out": begin}).to_string(),
                    json!({"out": "hidden2"}).to_string(),
                    json!({"out": end, "password": "hidden4"}).to_string(),
                    r#"{"ok":true}"#
                ]),
                json!([
                    r#"{"out":"log\n[REDACTED]"}"#,
                    "[REDACTED]",
                    "[REDACTED]",
                    r#"{"ok":true}"#
                ]),
            ),
            // An array inside JSON, where an escape hides the first mark.
            (
                json!([
                    r#"["\u002d----BEGIN PRIVATE KEY-----\nhidden1","hidden2\n-----END PRIVATE KEY-----"]"#
                ]),
                json!([r#"["[REDACTED]","[REDACTED]"]"#]),
            ),
            // The block that ends one key begins another.
            (
                json!([begin, format!("{end}\n{begin}"), end]),
                json!([
                    "log\n[REDACTED]",
                    "[REDACTED]\nafter\nlog\n[REDACTED]",
                    "[REDACTED]\nafter"
                ]),
            ),
            // Complete keys and other lists stay as they were.
            (
                json!([format!("{begin}\n{end}"), "next", {"text": 1}, 2]),
                json!(["log\n[REDACTED]\nafter", "next", {"text": 1}, 2]),
            ),
        ] {
            value(&mut blocks);
            assert_eq!(blocks, expected);
            value(&mut blocks);
            assert_eq!(blocks, expected);
        }
    }

    #[test]
    fn redacts_tokens_adjacent_to_multilingual_text_and_pem_blocks() {
        let clean = text("確認用sk-hidden123456 を確認\n-----BEGIN PRIVATE KEY-----\nhidden\n-----END PRIVATE KEY-----");
        assert!(!clean.contains("hidden"));
        assert!(clean.starts_with("確認用[REDACTED]"));
    }

    #[test]
    fn nested_and_inline_credentials_are_removed() {
        let mut data = json!([
            {"type":"api-request-route","credential":{"id":"hidden"}},
            {"type":"session-owner","accountUuid":"hidden"},
            {"type":"api-request-blob","message":"hidden"},
            {"credentialID":"hidden","name":"visible","access_token":"hidden"},
            "API_KEY='hidden value' GITHUB_TOKEN=hidden Authorization: Bearer hidden",
            "Authorization: Basic hidden",
            "sk-proj-hidden0000 ghp_hidden12345 --password hidden Bearer hidden",
            r#"{"apiKey":"hidden"}"#,
        ]);
        value(&mut data);
        assert!(!data.to_string().contains("hidden"));
        assert_eq!(data[3]["name"], "visible");
        for name in [
            "auth.json",
            ".credentials.yaml",
            "service.json",
            ".env",
            ".env.local",
            "AUTH.JSON.bak-1",
            "rollout-sk-proj-hidden1234.jsonl",
        ] {
            assert!(is_sensitive(Path::new(name)));
        }
    }
    #[test]
    fn redacts_text_and_removes_opencode_credentials() {
        let mut record = json!({
            "credentialID": "credential-fixture-id",
            "command": "TOKEN=sk-fixture123456 bearer abcdefghijkl",
            "nested": {"authorization": "Bearer fixture-token"}
        });
        value(&mut record);
        assert!(record.get("credentialID").is_none());
        let encoded = record.to_string();
        assert!(!encoded.contains("sk-fixture123456"));
        assert!(!encoded.contains("abcdefghijkl"));
        assert!(!encoded.contains("fixture-token"));
        assert!(is_sensitive(Path::new("service.json")));
    }

    #[test]
    fn recursively_redacts_structured_and_json_encoded_secrets() {
        let mut record = json!({
            "token": "opaque-token",
            "nested": {
                "secret_key": "opaque-secret-key",
                "accessToken": "opaque-access-token"
            },
            "arguments": "{\"password\":\"opaque-password\",\"credentialID\":\"private-example\",\"nested\":{\"token\":\"opaque-nested-token\"}}",
            "items": ["{\"auth_token\":\"opaque-array-token\"}"]
        });
        value(&mut record);
        let encoded = record.to_string();
        for secret in [
            "opaque-token",
            "opaque-secret-key",
            "opaque-access-token",
            "opaque-password",
            "private-example",
            "opaque-nested-token",
            "opaque-array-token",
        ] {
            assert!(!encoded.contains(secret), "leaked {secret}: {encoded}");
        }
        assert_eq!(record["token"], "[REDACTED]");
        assert_eq!(record["nested"]["secret_key"], "[REDACTED]");
        let arguments: Value = serde_json::from_str(record["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(arguments["password"], "[REDACTED]");
        assert!(arguments.get("credentialID").is_none());
        assert_eq!(arguments["nested"]["token"], "[REDACTED]");
        let malformed = text("{\"password\":\"opaque-unparsed\"");
        assert!(malformed.contains("[REDACTED]"));
        assert!(!malformed.contains("opaque-unparsed"));
    }
}
