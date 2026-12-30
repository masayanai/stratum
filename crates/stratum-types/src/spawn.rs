//! Shared shell invocation detection for adapter hints and indexed lineage.
use crate::{normalize_cwd, HarnessKind, SpawnHint};
use serde_json::Value;

impl SpawnHint {
    /// Parse a shell string or an argv array without evaluating the command.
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
}

impl ShellLaunch {
    pub fn parse(command: Option<&str>, arguments: &Value, base: Option<&str>) -> Option<Self> {
        let cwd = arguments["workdir"]
            .as_str()
            .or(arguments["cwd"].as_str())
            .unwrap_or(".");
        let value = arguments.get("command").or_else(|| arguments.get("cmd"));
        let argv = value
            .and_then(Value::as_array)
            .map(|items| shell_words::join(items.iter().filter_map(Value::as_str)));
        let cmd = command
            .or_else(|| value.and_then(Value::as_str))
            .or(argv.as_deref())?;
        headless(cmd, normalize_cwd(base, cwd))
    }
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

fn is_uuid(id: &&str) -> bool {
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
                    .filter(is_uuid),
                resume.is_some(),
            )
        }
        HarnessKind::OpenCode => (
            option(args, &["--session", "-s"]),
            has(&["--continue", "-c"]),
        ),
        HarnessKind::ClaudeCode => (
            option(args, &["--session-id", "--session"])
                .or_else(|| option(args, &["--resume", "-r"]).filter(is_uuid)),
            has(&["--resume", "-r", "--continue", "-c"])
                || args.iter().any(|s| s.starts_with("--resume=")),
        ),
        _ => (
            option(args, &["--session-id", "--session"]),
            has(&["--continue", "-c", "--resume", "-r"]),
        ),
    };
    let id = id.filter(|id| !id.is_empty());
    if harness == HarnessKind::ClaudeCode {
        let created = option(args, &["--session-id"]);
        // A fork gets a new ID, but its log may repeat older messages.
        if resumes && has(&["--fork-session"]) {
            return (created, Continues::Any);
        }
        // Claude refuses to reuse an ID given for a new session.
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

fn headless(cmd: &str, mut cwd: Option<String>) -> Option<ShellLaunch> {
    // Split operators only outside quotes. In particular, quoted examples in
    // echo/printf and prompt strings must never become an invocation.
    let mut quote = None;
    let mut escaped = false;
    for segment in cmd.split(|c| {
        if escaped {
            escaped = false;
            return false;
        }
        if c == '\\' && quote != Some('\'') {
            escaped = true;
            return false;
        }
        if Some(c) == quote {
            quote = None;
        } else if quote.is_none() && matches!(c, '\'' | '"') {
            quote = Some(c);
        }
        quote.is_none() && matches!(c, ';' | '&' | '|' | '\n')
    }) {
        // POSIX shell splitting otherwise consumes separators in unquoted
        // Windows executables, cd arguments and --cwd paths.
        let windows;
        let segment =
            if segment.contains(r":\") || segment.contains(r"..\") || segment.contains(r"\\?\") {
                windows = segment.replace('\\', "/");
                &windows
            } else {
                segment
            };
        let words = shell_words::split(segment).ok()?;
        let mut args = words.as_slice();
        while args.first().is_some_and(|w| {
            matches!(w.as_str(), "env" | "command" | "exec" | "[REDACTED]") || w.contains('=')
        }) {
            args = &args[1..];
        }
        let Some((exe, args)) = args.split_first() else {
            continue;
        };
        let exe = exe.rsplit(['/', '\\']).next()?;
        let exe = exe.strip_suffix(".exe").unwrap_or(exe);
        let has = |flag: &str| args.iter().any(|s| s == flag);
        let harness = match exe {
            "cd" => {
                cwd = normalize_cwd(cwd.as_deref(), args.last()?);
                continue;
            }
            "sh" | "bash" | "zsh"
                if args
                    .first()
                    .is_some_and(|s| s.starts_with('-') && s.ends_with('c')) =>
            {
                return headless(args.get(1)?, cwd);
            }
            "codex" if has("exec") => HarnessKind::Codex,
            "claude" if has("-p") || has("--print") => HarnessKind::ClaudeCode,
            "opencode" if has("run") => HarnessKind::OpenCode,
            "pi" if has("-p") || has("--print") || option(args, &["--mode"]) == Some("json") => {
                HarnessKind::Pi
            }
            "dsh" if option(args, &["--profile"]) == Some("headless") => {
                HarnessKind::DeepseekHarness
            }
            _ => continue,
        };
        if asks_for_help(args) {
            continue;
        }
        if let Some(dir) = option(args, &["-C", "--cd", "--cwd", "--dir"]) {
            cwd = normalize_cwd(cwd.as_deref(), dir);
        }
        let (native_id, continues) = requested_id(harness, args);
        return Some(ShellLaunch {
            hint: SpawnHint {
                harness,
                cwd,
                model: option(args, &["-m", "--model"]).map(str::to_owned),
                // CLIs accept UUIDs in any case and log them in lowercase.
                native_id: native_id.map(|id| match is_uuid(&id) {
                    true => id.to_ascii_lowercase(),
                    false => id.to_owned(),
                }),
                prompt: None,
            },
            continues,
        });
    }
    None
}
