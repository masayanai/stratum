//! Shared shell invocation detection for adapter hints and indexed lineage.
use crate::{normalize_cwd, project_key, HarnessKind, SpawnHint};
use serde_json::Value;

impl SpawnHint {
    /// Parse a shell string or an argv array without evaluating the command.
    /// Launches that another command runs are not reported here.
    pub fn from_shell(
        command: Option<&str>,
        arguments: &Value,
        base: Option<&str>,
    ) -> Option<Self> {
        ShellLaunch::parse(command, arguments, base).map(|launch| launch.hint)
    }
}

/// A headless launch found in a shell command.
pub struct ShellLaunch {
    pub hint: SpawnHint,
    pub continues: Continues,
    /// Another command receives the launch as arguments and may run it elsewhere.
    pub wrapped: bool,
}

impl ShellLaunch {
    /// The first launch that the shell runs itself.
    pub fn parse(command: Option<&str>, arguments: &Value, base: Option<&str>) -> Option<Self> {
        ShellCommand::parse(command, arguments, base)?
            .launches
            .into_iter()
            .find(|launch| !launch.wrapped)
    }
}

/// What a shell command starts, as far as its text shows. Nothing is evaluated,
/// and files that it names are never opened.
#[derive(Default)]
pub struct ShellCommand {
    pub launches: Vec<ShellLaunch>,
    /// File names of the shell scripts it runs.
    pub scripts: Vec<String>,
    /// File names and text of the shell scripts it writes with here-documents.
    pub written: Vec<(String, String)>,
    /// Project directories that it runs in or mentions.
    pub projects: Vec<String>,
}

impl ShellCommand {
    pub fn parse(command: Option<&str>, arguments: &Value, base: Option<&str>) -> Option<Self> {
        let cwd = arguments["workdir"]
            .as_str()
            .or(arguments["cwd"].as_str())
            .or(arguments["working_directory"].as_str())
            .unwrap_or(".");
        let value = arguments.get("command").or_else(|| arguments.get("cmd"));
        let argv = value
            .and_then(Value::as_array)
            .map(|items| shell_words::join(items.iter().filter_map(Value::as_str)));
        let cmd = command
            .or_else(|| value.and_then(Value::as_str))
            .or(argv.as_deref())?;
        Some(Self::from_text(cmd, normalize_cwd(base, cwd)))
    }

    /// Parse the text of a script or command that starts in `cwd`.
    pub fn from_text(text: &str, cwd: Option<String>) -> Self {
        let mut found = Self::default();
        found.mention(cwd.as_deref());
        found.walk(text, cwd, 0);
        found
    }

    fn mention(&mut self, path: Option<&str>) {
        if let Some(root) = path.and_then(project_root) {
            if !self.projects.contains(&root) {
                self.projects.push(root);
            }
        }
    }

    fn run_script(&mut self, path: &str, cwd: Option<&str>, segment: &str) {
        let name = file_name(path);
        if !name.is_empty() && !name.contains(['$', '*', '`']) && literal(segment, path) {
            if !self.scripts.iter().any(|s| s == name) {
                self.scripts.push(name.into());
            }
            self.mention(normalize_cwd(cwd, path).as_deref());
        }
    }

    fn walk(&mut self, text: &str, mut cwd: Option<String>, depth: usize) {
        if depth > MAX_NESTING {
            return;
        }
        let (segments, documents) = segments(text);
        // A subshell cannot change the directory of what follows it.
        let mut outer = Vec::new();
        for segment in segments {
            if segment == "(" {
                outer.push(cwd.clone());
                continue;
            }
            if segment == ")" {
                cwd = outer.pop().unwrap_or(cwd);
                continue;
            }
            // POSIX shell splitting otherwise consumes separators in unquoted
            // Windows executables, cd arguments and --cwd paths.
            let segment =
                if segment.contains(r":\") || segment.contains(r"..\") || segment.contains(r"\\?\")
                {
                    segment.replace('\\', "/")
                } else {
                    segment
                };
            let Ok(words) = shell_words::split(&segment) else {
                continue;
            };
            for word in &words {
                for part in std::iter::once(word.as_str()).chain(word.split('=').skip(1)) {
                    if let Some(path) = absolute(part).filter(|_| literal(&segment, part)) {
                        self.mention(normalize_cwd(None, &path).as_deref());
                    }
                }
            }
            let document = words
                .iter()
                .find_map(|w| w.strip_prefix(DOCUMENT)?.parse::<usize>().ok())
                .and_then(|i| documents.get(i));
            let mut args = words.as_slice();
            // Skip what precedes the command: keywords, assignments, and
            // programs that run the rest of their arguments in place.
            while let Some(word) = args.first() {
                if matches!(
                    word.as_str(),
                    "if" | "then"
                        | "else"
                        | "elif"
                        | "do"
                        | "while"
                        | "until"
                        | "!"
                        | "{"
                        | "}"
                        | "time"
                        | "command"
                        | "exec"
                        | "[REDACTED]"
                ) {
                    args = &args[1..];
                } else if RUNNERS.contains(&program(word)) {
                    args = runner_command(&args[1..]);
                } else if word.contains('=') && !word.starts_with('-') {
                    // `out=$(...)` runs its substitution.
                    if let Some(inner) = word
                        .split_once("$(")
                        .filter(|_| !segment.contains("'$("))
                        .and_then(|(_, rest)| rest.rsplit_once(')'))
                    {
                        self.walk(inner.0, cwd.clone(), depth + 1);
                    }
                    args = &args[1..];
                } else {
                    break;
                }
            }
            let Some((word, args)) = args.split_first() else {
                continue;
            };
            let exe = program(word);
            if exe == "cat" || exe == "tee" {
                let path = written_path(exe, args).filter(|path| literal(&segment, path));
                if let (Some(text), Some(path)) = (document, path) {
                    self.written.push((file_name(path).into(), text.clone()));
                }
                continue;
            }
            if exe == "cd" {
                let Some(dir) = args.iter().rfind(|s| !s.starts_with('-')) else {
                    continue;
                };
                cwd = normalize_cwd(cwd.as_deref(), &home_variable(dir))
                    .filter(|_| literal(&segment, dir));
                self.mention(cwd.as_deref());
                continue;
            }
            if SHELLS.contains(&exe) {
                if args
                    .first()
                    .is_some_and(|s| s.starts_with('-') && s.ends_with('c'))
                {
                    if let Some(inner) = args.get(1) {
                        self.walk(inner, cwd.clone(), depth + 1);
                    }
                } else if let Some(path) = args
                    .iter()
                    .find(|s| !s.starts_with(['-', '<', '>', '+']) && !s.starts_with(DOCUMENT))
                {
                    self.run_script(path, cwd.as_deref(), &segment);
                } else if let Some(text) = document {
                    self.walk(text, cwd.clone(), depth + 1);
                }
                continue;
            }
            if is_script(word) {
                self.run_script(word, cwd.as_deref(), &segment);
                continue;
            }
            if let Some(harness) = headless(exe, args) {
                self.launch(harness, args, cwd.as_deref(), &segment, false);
            } else if let Some((harness, args)) = dispatched(exe, args, &segment) {
                self.launch(harness, &args, cwd.as_deref(), &segment, true);
            } else if !HARNESSES.contains(&exe) && !INERT.contains(&exe) {
                // `dispatch reviewer codex exec ...` passes a whole command on.
                let passed = (0..args.len()).find_map(|at| {
                    let rest = &args[at + 1..];
                    Some((headless(program(&args[at]), rest)?, rest))
                });
                if let Some((harness, rest)) = passed {
                    self.launch(harness, rest, cwd.as_deref(), &segment, true);
                }
            }
        }
    }

    fn launch(
        &mut self,
        harness: HarnessKind,
        args: &[String],
        cwd: Option<&str>,
        segment: &str,
        wrapped: bool,
    ) {
        if asks_for_help(args) {
            return;
        }
        let dir = option(args, &["-C", "--cd", "--cwd", "--dir"]);
        let cwd = match dir {
            Some(dir) => normalize_cwd(cwd, dir).filter(|_| literal(segment, dir)),
            None => cwd.map(str::to_owned),
        };
        self.mention(cwd.as_deref());
        let (native_id, continues) = requested_id(harness, args);
        let native_id = native_id.filter(|id| literal(segment, id));
        let model = option(args, &["-m", "--model"]).filter(|name| literal(segment, name));
        self.launches.push(ShellLaunch {
            hint: SpawnHint {
                harness,
                cwd,
                model: model.map(str::to_owned),
                // CLIs accept UUIDs in any case and log them in lowercase.
                native_id: native_id.map(|id| match is_uuid(id) {
                    true => id.to_ascii_lowercase(),
                    false => id.to_owned(),
                }),
                prompt: None,
            },
            continues,
            wrapped,
        });
    }
}

/// Whether a word was written in one piece. Joining quoted parts could reveal a
/// secret that masking did not see. An escaped space does not split a word.
fn literal(segment: &str, word: &str) -> bool {
    segment.contains(word) || segment.replace("\\ ", " ").contains(word)
}

const MAX_NESTING: usize = 8;
// Marks where a here-document was. Control characters never start a real word.
const DOCUMENT: &str = "\u{1}";
const LAUNCHER: &str = "record_dispatch_grant.py";
/// Options of `uv run` that take the next word as their value.
const UV_VALUES: &[&str] = &[
    "--project",
    "--directory",
    "--python",
    "-p",
    "--with",
    "--extra",
    "--group",
    "--package",
    "--env-file",
];
const HARNESSES: &[&str] = &["codex", "claude", "opencode", "pi", "dsh", "grok"];
const SHELLS: &[&str] = &["sh", "bash", "zsh", "dash", "source", "."];
/// Programs that run their arguments in the same directory.
const RUNNERS: &[&str] = &[
    "env",
    "nohup",
    "timeout",
    "nice",
    "ionice",
    "setsid",
    "stdbuf",
    "sudo",
    "caffeinate",
];
/// Commands whose arguments are text or patterns, not a command to run.
const INERT: &[&str] = &[
    "echo", "printf", "grep", "egrep", "fgrep", "rg", "ag", "git", "gh", "sed", "awk", "find",
    "ls", "man", "which", "type", "whereis", "test", "[", "[[", "for", "case", "function",
    "export", "alias", "set", "local", "read", "kill", "pkill", "pgrep", "ps", "ssh", "docker",
    "podman", "head", "tail", "less", "jq", "cp", "mv", "rm", "mkdir", "touch", "chmod", "ln",
    "brew", "apt", "npm", "pnpm", "cargo", "pip", "uv",
];

/// Options of `RUNNERS` that take a separate value.
const RUNNER_VALUES: &[&str] = &[
    "-k",
    "-s",
    "-n",
    "-c",
    "-u",
    "-g",
    "-C",
    "--kill-after",
    "--signal",
    "--adjustment",
    "--class",
    "--classdata",
    "--unset",
    "--chdir",
    "--user",
    "--group",
];

/// The command that `env`, `timeout` and similar programs run.
fn runner_command(args: &[String]) -> &[String] {
    let mut at = 0;
    while let Some(arg) = args.get(at) {
        // The duration of `timeout`, or a detached number such as `nice -n 5`.
        let number = arg.trim_end_matches(['s', 'm', 'h', 'd']);
        let number = !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit() || b == b'.');
        if !arg.starts_with('-') && !number {
            break;
        }
        at += 1 + usize::from(RUNNER_VALUES.contains(&arg.as_str()));
    }
    args.get(at..).unwrap_or_default()
}

fn file_name(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

fn program(word: &str) -> &str {
    let name = file_name(word);
    name.strip_suffix(".exe").unwrap_or(name)
}

pub fn is_script(path: &str) -> bool {
    [".sh", ".bash", ".zsh"]
        .iter()
        .any(|ext| path.ends_with(ext))
}

fn home_variable(path: &str) -> String {
    for home in ["$HOME", "${HOME}"] {
        if let Some(rest) = path.strip_prefix(home) {
            if rest.is_empty() || rest.starts_with('/') {
                return format!("~{rest}");
            }
        }
    }
    path.into()
}

fn absolute(word: &str) -> Option<String> {
    let path = home_variable(word.trim_start_matches(['<', '>']));
    (path.starts_with('/') || path.starts_with("~/") || path.get(1..3) == Some(":/"))
        .then_some(path)
}

fn written_path<'a>(exe: &str, args: &'a [String]) -> Option<&'a str> {
    let redirect = args.iter().enumerate().find_map(|(i, arg)| {
        let rest = arg.strip_prefix('>')?.trim_start_matches(['>', '|']);
        if rest.is_empty() {
            args.get(i + 1).map(String::as_str)
        } else {
            Some(rest)
        }
    });
    let operand = || {
        args.iter()
            .map(String::as_str)
            .find(|s| !s.starts_with(['-', '<', '>']) && !s.starts_with(DOCUMENT))
    };
    match exe {
        "tee" => operand(),
        _ => redirect,
    }
}

/// The directory that identifies a project: two levels below a home directory or
/// a mount point, such as `~/work/app`. Shorter paths are shared by unrelated work.
pub fn project_root(path: &str) -> Option<String> {
    let path = project_key(path);
    let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let drive = usize::from(parts.first().is_some_and(|s| s.ends_with(':')));
    let shared = match parts.get(drive..)? {
        [home, _, ..]
            if home.eq_ignore_ascii_case("home") || home.eq_ignore_ascii_case("users") =>
        {
            2
        }
        ["root" | "tmp" | "mnt" | "media" | "Volumes" | "opt" | "srv" | "var", ..] => 1,
        _ if path.starts_with("//") => 2,
        _ => 0,
    };
    let root = parts.get(..drive + shared + 2)?;
    if root.iter().any(|s| s.contains(['$', '*', '{', '`'])) {
        return None;
    }
    let prefix = &path[..path.len() - path.trim_start_matches('/').len()];
    Some(format!("{prefix}{}", root.join("/")))
}

/// Split at operators outside quotes. In particular, quoted examples in
/// echo/printf and prompt strings must never become an invocation. Comments are
/// dropped, and here-documents are returned separately.
fn segments(text: &str) -> (Vec<String>, Vec<String>) {
    let mut out = vec![String::new()];
    let mut documents: Vec<String> = Vec::new();
    let mut pending: Vec<(String, bool)> = Vec::new();
    let mut quote = None;
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        let current = out.last_mut().unwrap();
        let next = &rest[c.len_utf8()..];
        if c == '\\' && quote != Some('\'') {
            // A continued line is one command.
            if let Some(joined) = next.strip_prefix("\r\n").or(next.strip_prefix('\n')) {
                current.push(' ');
                rest = joined;
                continue;
            }
            current.push(c);
            rest = next;
            if let Some(escaped) = next.chars().next() {
                current.push(escaped);
                rest = &next[escaped.len_utf8()..];
            }
            continue;
        }
        if quote.is_some() || matches!(c, '\'' | '"') {
            if quote == Some(c) {
                quote = None;
            } else if quote.is_none() {
                quote = Some(c);
            }
            current.push(c);
            rest = next;
            continue;
        }
        let word_start = current.is_empty() || current.ends_with(char::is_whitespace);
        if c == '#' && word_start {
            rest = &rest[rest.find('\n').unwrap_or(rest.len())..];
            continue;
        }
        if let Some(string) = rest.strip_prefix("<<<") {
            current.push_str(" <<< ");
            rest = string;
            continue;
        }
        if let Some(after) = rest.strip_prefix("<<") {
            if let Some((word, dash, after)) = delimiter(after) {
                current.push_str(&format!(" {DOCUMENT}{} ", documents.len() + pending.len()));
                pending.push((word, dash));
                rest = after;
                continue;
            }
        }
        match c {
            '\n' => {
                rest = next;
                for (word, dash) in pending.drain(..) {
                    let (body, after) = here_document(rest, &word, dash);
                    documents.push(body.into());
                    rest = after;
                }
                out.push(String::new());
                continue;
            }
            // `2>&1` and `&>file` redirect. They do not end the command.
            '&' if current.ends_with('>') || next.starts_with('>') => current.push(c),
            // An array only holds words.
            '(' if current.ends_with('=') => {
                rest = &next[next.find(')').map_or(next.len(), |end| end + 1)..];
                continue;
            }
            '(' | ')' => out.extend([c.to_string(), String::new()]),
            ';' | '&' | '|' => out.push(String::new()),
            _ => current.push(c),
        }
        rest = next;
    }
    out.retain(|s| !s.trim().is_empty());
    (out, documents)
}

/// The word after `<<`, whether it strips tabs, and the text that follows.
fn delimiter(text: &str) -> Option<(String, bool, &str)> {
    let (dash, text) = match text.strip_prefix('-') {
        Some(text) => (true, text),
        None => (false, text),
    };
    let text = text.trim_start_matches([' ', '\t']);
    let end = text
        .find(|c: char| c.is_whitespace() || matches!(c, ';' | '&' | '|' | '<' | '>' | '(' | ')'))
        .unwrap_or(text.len());
    let word: String = text[..end]
        .chars()
        .filter(|c| !matches!(c, '\'' | '"' | '\\'))
        .collect();
    // `1 << 2` is arithmetic.
    (word.starts_with(|c: char| c.is_alphabetic() || c == '_')).then(|| (word, dash, &text[end..]))
}

/// Split at the closing line. A document without one, as in a clipped log, runs to
/// the end of the text, exactly as a shell would read it.
fn here_document<'a>(text: &'a str, word: &str, dash: bool) -> (&'a str, &'a str) {
    let mut at = 0;
    for line in text.split_inclusive('\n') {
        let end = line.trim_end_matches(['\r', '\n']);
        let end = if dash {
            end.trim_start_matches('\t')
        } else {
            end
        };
        if end == word {
            return (&text[..at], &text[at + line.len()..]);
        }
        at += line.len();
    }
    (text, "")
}

fn option<'a>(args: &'a [String], keys: &[&str]) -> Option<&'a str> {
    args.iter().enumerate().find_map(|(i, arg)| {
        if keys.contains(&arg.as_str()) {
            args.get(i + 1).map(String::as_str)
        } else {
            let (key, value) = arg.split_once('=')?;
            keys.contains(&key).then_some(value)
        }
    })
}

/// The arguments for the shared launcher of agent-harness, if this command runs it:
/// `python3 launcher.py run record_dispatch_grant.py -- ARGUMENT...`, or without the
/// part up to `run`. A variable can hold the path of Python or of the script.
fn launcher_arguments<'a>(exe: &'a str, args: &'a [String]) -> Option<&'a [String]> {
    let python = |exe: &str| exe.starts_with("python");
    let (mut script, mut args) = (exe, args);
    if exe == "uv" && args.first().is_some_and(|s| s == "run") {
        let starts =
            |s: &String| python(program(s)) || s.starts_with('$') || file_name(s) == LAUNCHER;
        let at = args.iter().position(starts)?;
        // Only options and their values come before the program, and maybe `--`.
        let before = |i: usize| match args[i].as_str() {
            "--" => i + 1 == at,
            arg => arg.starts_with('-') || UV_VALUES.contains(&args[i - 1].as_str()),
        };
        if !(1..at).all(before) {
            return None;
        }
        (script, args) = (program(&args[at]), &args[at + 1..]);
    }
    if python(script) || script.starts_with('$') {
        // After `-c` and `-m`, no script follows.
        let inline = |s: &String| !s.starts_with("--") && s.contains(['c', 'm']);
        let mut at = 0;
        while let Some(option) = args.get(at).filter(|s| s.starts_with('-')) {
            if python(script) && inline(option) {
                return None;
            }
            at += if option == "-X" || option == "-W" {
                2
            } else {
                1
            };
        }
        if let Some(path) = args.get(at) {
            if python(script) || path.ends_with(".py") {
                (script, args) = (file_name(path), &args[at + 1..]);
            }
        }
    }
    let variable = script.starts_with('$');
    match args {
        [run, name, rest @ ..]
            if run == "run"
                && file_name(name) == LAUNCHER
                && (variable || script.ends_with(".py")) =>
        {
            Some(rest)
        }
        _ if script == LAUNCHER => Some(args),
        _ if variable && option(args, &["--argv-json"]).is_some() => Some(args),
        _ => None,
    }
}

/// Whether the launcher starts something. Without `--launch`, it only checks its
/// arguments. A variable can hold that option, if it is not a value or a file.
fn starts_worker(args: &[String]) -> bool {
    let takes_value = |s: &String| {
        s.starts_with("--") && s != "--" && !s.contains('=') || s.ends_with(['<', '>'])
    };
    let launch = args.iter().enumerate().any(|(i, arg)| {
        arg == "--launch" || arg.starts_with('$') && (i == 0 || !takes_value(&args[i - 1]))
    });
    launch && !args.iter().any(|s| s == "--dry-run")
}

/// A launch by the shared launcher or by its shell function `dispatch_worker ACTOR CLI
/// BINARY ARGUMENT...`, with the arguments for the CLI.
fn dispatched(exe: &str, args: &[String], segment: &str) -> Option<(HarnessKind, Vec<String>)> {
    let cli = |name: &str| match name {
        "codex" => Some(HarnessKind::Codex),
        "grok" => Some(HarnessKind::Grok),
        _ => None,
    };
    if exe == "dispatch_worker" {
        let [_, name, _, passed @ ..] = args else {
            return None;
        };
        return Some((cli(name)?, passed.to_vec()));
    }
    let args = launcher_arguments(exe, args).filter(|args| starts_worker(args))?;
    let harness = cli(option(args, &["--cli"])?)?;
    let mut passed = Vec::new();
    if let Some(model) = option(args, &["--model"]) {
        passed.extend(["--model".into(), model.to_owned()]);
    }
    // Masking saw the JSON as it is written. Decoding an escape could reveal a secret.
    let argv: Vec<String> = option(args, &["--argv-json"])
        .filter(|json| segment.contains(json) && !json.contains('\\'))
        .and_then(|json| serde_json::from_str(json).ok())
        .unwrap_or_default();
    // The launcher adds this if it is missing.
    if harness == HarnessKind::Codex && argv.first().is_none_or(|s| s != "exec") {
        passed.push("exec".into());
    }
    passed.extend(argv);
    Some((harness, passed))
}

/// Options after a bare `--` belong to the prompt.
fn asks_for_help(args: &[String]) -> bool {
    args.first().is_some_and(|s| s == "help")
        || args
            .iter()
            .take_while(|s| *s != "--")
            .any(|s| matches!(s.as_str(), "--help" | "-h" | "--version" | "-V"))
}

/// `codex exec` options that take a separate value.
const CODEX_VALUES: &[&str] = &[
    "-c",
    "--config",
    "-C",
    "--cd",
    "-i",
    "--image",
    "-m",
    "--model",
    "-o",
    "--output-last-message",
    "-p",
    "--profile",
    "-s",
    "--sandbox",
    "--add-dir",
    "--approvals-reviewer",
    "--color",
    "--cyber-access-program",
    "--disable",
    "--effort",
    "--enable",
    "--env",
    "--local-provider",
    "--output-schema",
    "--reasoning-summary",
    "--remote",
    "--remote-auth-token-env",
    "--service-tier",
    "--thread-source",
    "--verbosity",
    "--web-search",
];

/// Splits at the first `codex exec` argument that is neither an option nor its value.
fn codex_operand(args: &[String]) -> Option<(&str, &[String])> {
    let mut at = 0;
    while let Some(arg) = args.get(at) {
        if !arg.starts_with('-') || arg == "-" {
            return Some((arg, &args[at + 1..]));
        }
        at += 1 + usize::from(CODEX_VALUES.contains(&arg.as_str()));
    }
    None
}

/// Which sessions a launch may legitimately continue.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Continues {
    /// The command starts a session, so its child cannot be older.
    #[default]
    Nothing,
    /// The command names the session in `SpawnHint::native_id`.
    Named,
    /// The command resumes a session without giving its ID.
    Any,
}

/// Whether this has the form of a UUID, which most harnesses use as session ID.
pub fn is_uuid(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

/// The session a command names itself, either to create or to resume it.
/// Short flags differ per CLI: `codex exec -s` selects a sandbox.
fn requested_id(harness: HarnessKind, args: &[String]) -> (Option<&str>, Continues) {
    let end = args.iter().position(|s| s == "--").unwrap_or(args.len());
    let args = &args[..end];
    let has = |flags: &[&str]| args.iter().any(|s| flags.contains(&s.as_str()));
    let (id, resumes) = match harness {
        // Codex assigns new IDs itself and only accepts one to resume.
        HarnessKind::Codex => {
            let exec = args.iter().position(|s| s == "exec");
            let resume = exec
                .and_then(|exec| codex_operand(&args[exec + 1..]))
                .filter(|(command, _)| *command == "resume");
            (
                resume
                    .and_then(|(_, rest)| codex_operand(rest))
                    .map(|(id, _)| id)
                    .filter(|id| is_uuid(id)),
                resume.is_some(),
            )
        }
        HarnessKind::OpenCode => (
            option(args, &["--session", "-s"]),
            has(&["--continue", "-c"]),
        ),
        HarnessKind::ClaudeCode => (
            option(args, &["--session-id", "--session"])
                .or_else(|| option(args, &["--resume", "-r"]).filter(|id| is_uuid(id))),
            has(&["--resume", "-r", "--continue", "-c"])
                || args.iter().any(|s| s.starts_with("--resume=")),
        ),
        HarnessKind::Grok => (
            option(args, &["--session-id", "-s"])
                .or_else(|| option(args, &["--resume", "-r"]).filter(|id| is_uuid(id))),
            has(&["--resume", "-r", "--continue", "-c", "--fork"])
                || (args.iter()).any(|s| s.starts_with("--resume=") || s.starts_with("--fork=")),
        ),
        _ => (
            option(args, &["--session-id", "--session"]),
            has(&["--continue", "-c", "--resume", "-r"]),
        ),
    };
    let id = id.filter(|id| !id.is_empty());
    if matches!(harness, HarnessKind::ClaudeCode | HarnessKind::Grok) {
        let grok = harness == HarnessKind::Grok;
        let created = option(
            args,
            if grok {
                &["--session-id", "-s"]
            } else {
                &["--session-id"]
            },
        );
        // A fork gets a new ID, but its log may repeat older messages.
        let forks = grok
            && args
                .iter()
                .any(|s| s == "--fork" || s.starts_with("--fork="));
        if forks || (resumes && has(&["--fork-session"])) {
            return (created, Continues::Any);
        }
        // Both CLIs refuse to reuse an ID given for a new session.
        if created.is_some() {
            return (created, Continues::Nothing);
        }
    }
    if harness == HarnessKind::OpenCode && has(&["--fork"]) {
        return (None, Continues::Any);
    }
    let continues = match (id, resumes) {
        (Some(_), _) => Continues::Named,
        (None, true) => Continues::Any,
        (None, false) => Continues::Nothing,
    };
    (id, continues)
}

fn headless(exe: &str, args: &[String]) -> Option<HarnessKind> {
    let has = |flag: &str| args.iter().any(|s| s == flag);
    Some(match exe {
        "codex" if has("exec") => HarnessKind::Codex,
        "claude" if has("-p") || has("--print") => HarnessKind::ClaudeCode,
        "opencode" if has("run") => HarnessKind::OpenCode,
        "pi" if has("-p") || has("--print") || option(args, &["--mode"]) == Some("json") => {
            HarnessKind::Pi
        }
        "grok"
            if has("-p")
                || has("--single")
                || option(args, &["--single", "--prompt-file", "--prompt-json"]).is_some() =>
        {
            HarnessKind::Grok
        }
        "dsh" if option(args, &["--profile"]) == Some("headless") => HarnessKind::DeepseekHarness,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str) -> ShellCommand {
        ShellCommand::from_text(text, Some("/work/app".into()))
    }

    fn launches(text: &str) -> Vec<(HarnessKind, bool)> {
        read(text)
            .launches
            .iter()
            .map(|l| (l.hint.harness, l.wrapped))
            .collect()
    }

    #[test]
    fn finds_launches_behind_prefixes_and_inside_compound_commands() {
        for text in [
            "timeout 600 codex exec -",
            "timeout -k 5 600 nohup codex exec - > out.txt 2>&1 &",
            "nice -n 10 env -u TOKEN MODE=1 codex exec -",
            "(cd sub && codex exec - < brief.md)",
            "if codex exec -; then echo ok; fi",
            "out=$(codex exec --json -)",
            "out=\"$(codex exec --json -)\"",
            "codex \\\n  exec \\\n  --json -",
            "# don't stop here\ncodex exec -",
            "echo \"it's\" # it's\ncodex exec -",
            "bash <<'EOF'\ncodex exec -\nEOF",
            "bash -c 'timeout 5 codex exec -'",
        ] {
            assert_eq!(launches(text), [(HarnessKind::Codex, false)], "{text}");
        }
    }

    #[test]
    fn finds_launches_passed_to_another_command() {
        for text in [
            "dispatch reviewer codex codex exec --sandbox read-only -",
            "timeout -s KILL 5m dispatch reviewer codex exec -",
            "(unset -v TOKEN && dispatch reviewer codex codex exec \\\n --sandbox read-only - < \"$BRIEF\")",
            "python3 launcher.py --for x -- codex exec -",
        ] {
            assert_eq!(launches(text), [(HarnessKind::Codex, true)], "{text}");
            // The adapters only count launches that the shell runs itself.
            assert!(SpawnHint::from_shell(Some(text), &Value::Null, None).is_none());
        }
        assert_eq!(
            launches("dispatch claude -p go"),
            [(HarnessKind::ClaudeCode, true)]
        );
    }

    #[test]
    fn finds_launches_by_the_shared_launcher() {
        use HarnessKind::{Codex, Grok};
        let run = "python3 scripts/harness_launcher.py run record_dispatch_grant.py --";
        for (text, harness) in [
            (format!("{run} --actor worker-reviewer --cli grok --binary grok --model grok-4.7 --brief \"$BRIEF\" \"${{INPUTS[@]}}\" $MODE --argv-json \"$ARGV\" < /dev/null > \"$LOG\" 2> \"$OUT\""), Grok),
            (format!("X=0 {run} --cli codex --binary codex \\\n --launch --argv-json '[\"exec\",\"-\"]' < brief.md"), Codex),
            ("timeout 3600 python3 -B \"$LAUNCH\" --launch --cli=codex --argv-json \"$A\"".into(), Codex),
            ("\"$PY\" -B scripts/harness_launcher.py run record_dispatch_grant.py -- --cli grok $MODE".into(), Grok),
            ("python3 -X dev -W error record_dispatch_grant.py --cli codex --launch".into(), Codex),
            ("uv run -- python -B record_dispatch_grant.py --cli codex --launch".into(), Codex),
            ("env -u TOKEN uv run --locked --project x python scripts/record_dispatch_grant.py --launch --cli grok --flags '-x'".into(), Grok),
            ("/opt/ah/record_dispatch_grant.py --cli codex --launch --argv-json '[]'".into(), Codex),
            ("out=$(python3 scripts/record_dispatch_grant.py --policy p --cli codex --launch --argv-json '[]')".into(), Codex),
            ("dispatch_worker worker-reviewer codex codex exec --sandbox read-only - < \"$BRIEF\"".into(), Codex),
            ("HOOKS=0 dispatch_worker worker-reviewer grok grok \\\n --sandbox read-only --prompt-file \"$BRIEF\"".into(), Grok),
            ("(unset -v TOKEN && dispatch_worker worker-reviewer grok $(readlink -f x) --prompt-file y)".into(), Grok),
        ] {
            assert_eq!(launches(&text), [(harness, true)], "{text}");
            assert!(SpawnHint::from_shell(Some(&text), &Value::Null, None).is_none());
        }
        for text in [
            // Its function in the shell, where the CLI is a variable.
            "dispatch_worker() {\n python3 l.py run record_dispatch_grant.py -- --cli \"$cli\" --launch --argv-json \"$a\"\n}",
            "python3 scripts/record_dispatch_grant.py --cli grok --argv-json '[]'",
            "python3 scripts/record_dispatch_grant.py --cli grok --dry-run --argv-json \"$A\"",
            "python3 scripts/record_dispatch_grant.py --cli cursor-agent --launch --argv-json '[]'",
            "python3 scripts/record_dispatch_grant.py --launch --argv-json '[]'",
            "grep -rn record_dispatch_grant.py --cli grok --launch .",
            "git log -S --argv-json --cli grok --launch",
            "uv sync record_dispatch_grant.py --cli grok --launch",
            "python3 other.py --cli grok --launch",
            "python3 other.py --cli grok --launch --argv-json '[]'",
            "python3 -c 'print(1)' record_dispatch_grant.py --cli codex --launch --argv-json '[]'",
            "python3 -Bc 'print(1)' record_dispatch_grant.py --cli codex --launch",
            "python3 lint.py record_dispatch_grant.py --cli codex --launch --argv-json '[]'",
            "python3 -m py_compile record_dispatch_grant.py --cli codex --launch",
            "uv run -- echo python3 record_dispatch_grant.py --cli grok --launch",
            "uv run --locked echo python3 record_dispatch_grant.py --cli grok --launch",
            "uv run --locked ruff check record_dispatch_grant.py --cli codex --launch",
            "uv run ruff check record_dispatch_grant.py --cli codex --launch",
            "wc -l record_dispatch_grant.py --cli codex --launch",
            // No `--launch`, and these variables hold values.
            "python3 record_dispatch_grant.py --cli grok --argv-json \"$ARGV\" < \"$BRIEF\" > \"$LOG\"",
            "dispatch_worker worker-reviewer grok",
            "echo dispatch_worker worker-reviewer grok grok",
            "dispatch_worker worker-reviewer agy agy --prompt x",
            "dispatch_worker",
            "cmd=(python3 record_dispatch_grant.py --cli grok --launch)",
        ] {
            assert_eq!(launches(text), [], "{text}");
        }
    }

    #[test]
    fn the_shared_launcher_passes_on_model_directory_and_session() {
        let id = "00000000-0000-4000-8000-00000000000a";
        let launch = |argv: &str| {
            let text = format!(
                "python3 record_dispatch_grant.py --cli codex --model tiny --launch --argv-json '{argv}'"
            );
            let hint = &read(&text).launches[0];
            (hint.hint.clone(), hint.continues)
        };
        let (hint, continues) = launch(r#"["--cd","/srv/a/b","-"]"#);
        assert_eq!(hint.model.as_deref(), Some("tiny"));
        assert_eq!(hint.cwd.as_deref(), Some("/srv/a/b"));
        assert_eq!((hint.native_id, continues), (None, Continues::Nothing));
        for argv in [
            format!(r#"["exec","resume","{id}","-"]"#),
            format!(r#"["resume","{id}","-"]"#),
        ] {
            let (hint, continues) = launch(&argv);
            assert_eq!(hint.native_id.as_deref(), Some(id));
            assert_eq!(continues, Continues::Named);
        }
        // A word in pieces, or an escape, could hide a secret that masking did not see.
        let text = r#"python3 record_dispatch_grant.py --cli codex --launch --argv-json '["--model","sk-\u00312345678","--","xsk-12345678"]'"#;
        assert_eq!(read(text).launches[0].hint.model, None);
        let text = r#"python3 record_dispatch_grant.py --cli codex --launch --model "to"ken --argv-json '["-C","/srv/a/to\u006ben"]'"#;
        assert!(!format!("{:?}", read(text).launches[0].hint).contains("token"));
    }

    #[test]
    fn text_about_launches_is_not_a_launch() {
        for text in [
            "echo codex exec",
            "timeout 5 echo codex exec -",
            "sudo -u me grep -r codex exec .",
            "example='$(codex exec --json -)'; printf '%s' \"$example\"",
            "grep -rn codex exec .",
            "git log --grep codex exec",
            "pkill -f codex exec",
            "ARGS=(codex exec --json)",
            "dispatch codex exec --help",
            "dispatch 'codex exec'",
            "cat > run.sh <<'EOF'\ncodex exec -\nEOF",
            "cat > notes.md <<EOF\ncodex exec -\nclaude -p\nEOF\nls",
            "cat <<-END > run.sh\n\tcodex exec -\n\tEND\ntrue",
            "echo $((1 << 2)); ls",
            "# codex exec -",
        ] {
            assert_eq!(launches(text), [], "{text}");
        }
    }

    #[test]
    fn separates_scripts_that_are_run_from_those_written_or_read() {
        let text = concat!(
            "cat > /home/me/jobs/one/run-a.sh <<'EOF'\ncodex exec -\nEOF\n",
            "tee run-b.sh <<EOF >/dev/null\nclaude -p\nEOF\n",
            "cat run-c.sh; chmod +x run-d.sh\n",
            "bash /home/me/jobs/one/run-a.sh c1 && ./run-e.sh; source lib/env.sh\n",
            "nohup ~/jobs/one/run-f.sh & bash $DIR/run-g.sh; bash run-$i.sh; bash -x run-h.sh"
        );
        let found = read(text);
        assert_eq!(
            found.scripts,
            ["run-a.sh", "run-e.sh", "env.sh", "run-f.sh", "run-g.sh", "run-h.sh"]
        );
        assert_eq!(
            found.written,
            [
                ("run-a.sh".into(), "codex exec -\n".into()),
                ("run-b.sh".into(), "claude -p\n".into())
            ]
        );
        assert!(found.launches.is_empty());
    }

    #[test]
    fn a_subshell_keeps_its_directory_to_itself() {
        for (text, dir) in [
            ("(cd ../other && echo ready); codex exec -", "/work/app"),
            ("x=$(cd ../other; pwd); codex exec -", "/work/app"),
            ("(cd ../other; (cd x); codex exec -)", "/work/other"),
            ("cd ../other; (true); codex exec -", "/work/other"),
            (
                "case a in a) cd ../other;; esac; codex exec -",
                "/work/other",
            ),
        ] {
            let found = read(text);
            assert_eq!(found.launches[0].hint.cwd.as_deref(), Some(dir), "{text}");
        }
    }

    #[test]
    fn joined_quotes_never_reveal_a_name_that_masking_missed() {
        for text in [
            "bash /srv/a/b/run-\"to\"ken.sh",
            "cat > /srv/a/run-\"to\"ken.sh <<E\ncodex exec -\nE",
            "cd /srv/a/\"to\"ken && dispatch codex exec -",
            "codex exec -C /srv/a/\"to\"ken -",
            "MODE=/srv/a/\"to\"ken true",
            "codex exec -m \"to\"ken -",
            "dispatch opencode run -s \"to\"ken go",
        ] {
            let found = read(text);
            let stored = format!("{:?}{:?}{:?}", found.scripts, found.written, found.projects);
            assert!(!stored.contains("token"), "{stored}");
            let hints: Vec<_> = found.launches.iter().map(|l| &l.hint).collect();
            assert!(!format!("{hints:?}").contains("token"), "{text}");
        }
        let spaced = read("codex -C /srv/a/client\\ app exec -");
        let dir = spaced.launches[0].hint.cwd.as_deref();
        assert_eq!(dir, Some("/srv/a/client app"));
        // Quotes around a whole name are common and harmless.
        assert_eq!(read("bash \"/srv/a/b/run.sh\"").scripts, ["run.sh"]);
    }

    #[test]
    fn projects_need_two_levels_below_shared_directories() {
        for (path, root) in [
            ("/home/me/jobs/one/wt/src", Some("/home/me/jobs/one")),
            ("/Users/me/work/app", Some("/Users/me/work/app")),
            ("C:/Users/me/work/app/src", Some("C:/Users/me/work/app")),
            ("/tmp/session/build/x", Some("/tmp/session/build")),
            ("/work/app/src", Some("/work/app")),
            ("//host/share/work/app/src", Some("//host/share/work/app")),
            ("/home/me/jobs/$NAME/wt", None),
            ("/home/me/jobs", None),
            ("/home/me", None),
            ("/tmp/session", None),
            ("/", None),
            ("", None),
        ] {
            assert_eq!(project_root(path).as_deref(), root, "{path}");
        }
        let text = "J=/home/me/jobs/one; cd /srv/a/b && run --in=/home/me/jobs/two/x > /home/me/jobs/three/log";
        let mut projects = read(text).projects;
        projects.sort();
        assert_eq!(
            projects,
            [
                "/home/me/jobs/one",
                "/home/me/jobs/three",
                "/home/me/jobs/two",
                "/srv/a/b",
                "/work/app"
            ]
        );
    }

    #[test]
    fn malformed_text_never_panics_or_hangs() {
        let nested = "bash -c ".repeat(200);
        let long = "x=$(".repeat(5000);
        for text in [
            "<<",
            "<<EOF",
            "a <<'",
            "'",
            "\\",
            "((((",
            "x=(",
            "日本語 <<語\n",
            &nested,
            &long,
        ] {
            read(text);
        }
    }
}
