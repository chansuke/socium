//! What a passing `run_command` says about earlier edits, read from its
//! arguments. Only names are known here, so a program not listed counts as
//! a check: a project's own test script can have any name.

use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum CommandKind {
    /// Shows, moves, or rewrites files, or installs something: passing or
    /// failing, it says nothing about the code.
    Other,
    /// An interpreter running a script: a check unless it changed code.
    Script,
    Check,
}

/// Programs that check nothing, whatever their arguments.
const OTHER_PROGRAMS: &[&str] = &[
    "true", "false", ":", "echo", "printf", "ls", "tree", "cat", "head", "tail", "less", "more",
    "wc", "grep", "egrep", "fgrep", "rg", "find", "fd", "sed", "awk", "sort", "uniq", "cut", "tr",
    "diff", "cmp", "jq", "stat", "file", "du", "df", "pwd", "cd", "mkdir", "rmdir", "rm", "mv",
    "cp", "ln", "touch", "chmod", "tee", "xargs", "which", "type", "date", "sleep", "export",
    "set", "unset", "source", ".", "[", "test", "basename", "dirname", "realpath", "readlink",
    "id", "uname", "exit", "git", "patch",
];

/// Programs that rewrite code to a style, and check it only with `--check`.
const FORMATTERS: &[&str] = &["black", "isort", "prettier", "rustfmt", "gofmt"];

/// Subcommands that check nothing, of programs whose others do.
const OTHER_SUBCOMMANDS: &[(&[&str], &[&str])] = &[
    (
        &["cargo"],
        &[
            "fmt", "new", "init", "add", "remove", "update", "metadata", "tree", "clean", "search",
            "fetch",
        ],
    ),
    (
        &["npm", "pnpm", "yarn", "bun"],
        &["install", "i", "ci", "add", "remove", "init", "ls", "list"],
    ),
    (
        &["pip", "pip3", "uv", "poetry"],
        &[
            "install", "add", "remove", "sync", "lock", "list", "show", "freeze",
        ],
    ),
    (&["go"], &["fmt", "mod", "get", "env", "list", "version"]),
];

const INTERPRETERS: &[&str] = &[
    "python", "python3", "node", "deno", "bun", "perl", "ruby", "sh", "bash", "zsh", "dash",
];

const SHELLS: &[&str] = &["sh", "bash", "zsh", "dash"];

/// Programs that run the command after their own options.
const WRAPPERS: &[&str] = &["env", "timeout", "nice", "nohup", "time", "command", "exec"];

/// Shell words that a command can follow.
const SHELL_KEYWORDS: &[&str] = &[
    "if", "then", "else", "elif", "do", "while", "until", "!", "{", "(",
];

/// Shell words that no command follows.
const SHELL_CLOSERS: &[&str] = &["fi", "done", "}", ")", "for", "case", "esac"];

pub(crate) fn command_kind(input: &Value) -> CommandKind {
    let argv = input["command"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect::<Vec<_>>();
    words_kind(&argv)
}

fn words_kind(words: &[String]) -> CommandKind {
    let mut words = words;
    loop {
        let Some(first) = words.first() else {
            return CommandKind::Other;
        };
        let assignment = first
            .split_once('=')
            .is_some_and(|(name, _)| is_variable(name));
        if assignment || SHELL_KEYWORDS.contains(&first.as_str()) {
            words = &words[1..];
        } else if WRAPPERS.contains(&program_name(first)) {
            let own = words[1..]
                .iter()
                .take_while(|word| {
                    word.starts_with('-') || word.starts_with(|c: char| c.is_ascii_digit())
                })
                .count();
            words = &words[1 + own..];
        } else {
            break;
        }
    }
    let program = program_name(&words[0]);
    let arguments = &words[1..];
    let has = |wanted: &str| arguments.iter().any(|argument| argument == wanted);
    if OTHER_PROGRAMS.contains(&program)
        || SHELL_CLOSERS.contains(&program)
        || (arguments.len() == 1 && (has("--version") || has("--help") || has("-V")))
    {
        return CommandKind::Other;
    }
    if FORMATTERS.contains(&program) && !has("--check") {
        return CommandKind::Other;
    }
    let subcommand = arguments
        .iter()
        .find(|argument| !argument.starts_with(['-', '+']));
    if let Some(subcommand) = subcommand
        && !has("--check")
        && OTHER_SUBCOMMANDS.iter().any(|(programs, subcommands)| {
            programs.contains(&program) && subcommands.contains(&subcommand.as_str())
        })
    {
        return CommandKind::Other;
    }
    if SHELLS.contains(&program)
        && let Some(position) = arguments
            .iter()
            .position(|argument| is_inline_shell_option(argument))
    {
        return arguments
            .get(position + 1)
            .map_or(CommandKind::Other, |script| script_kind(script));
    }
    if INTERPRETERS.contains(&program) {
        // `python -m pytest`, `node --test`, `deno test`, `bun test`.
        let runs_tests =
            has("-m") || has("--test") || subcommand.is_some_and(|word| word == "test");
        return if runs_tests {
            CommandKind::Check
        } else {
            CommandKind::Script
        };
    }
    CommandKind::Check
}

fn program_name(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}

fn is_variable(name: &str) -> bool {
    !name.is_empty()
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !name.starts_with(|c: char| c.is_ascii_digit())
}

/// `-c`, or options joined with it such as `-lc` and `-euc`.
fn is_inline_shell_option(argument: &str) -> bool {
    argument.starts_with('-') && !argument.starts_with("--") && argument.ends_with('c')
}

/// The most telling of a shell script's commands.
fn script_kind(script: &str) -> CommandKind {
    shell_commands(&without_heredocs(script))
        .iter()
        .map(|words| words_kind(words))
        .max()
        .unwrap_or(CommandKind::Other)
}

/// `script` without the bodies of its here-documents, which are data.
fn without_heredocs(script: &str) -> String {
    let mut kept = Vec::new();
    let mut lines = script.lines();
    while let Some(line) = lines.next() {
        kept.push(line);
        let Some((_, after)) = line.split_once("<<") else {
            continue;
        };
        // `<<<` takes a word, not a body.
        if after.starts_with('<') {
            continue;
        }
        let delimiter = after
            .trim_start_matches('-')
            .trim_start()
            .chars()
            .filter(|c| !matches!(c, '\'' | '"' | '\\'))
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect::<String>();
        if !delimiter.is_empty() {
            lines
                .by_ref()
                .take_while(|body| body.trim() != delimiter)
                .for_each(drop);
        }
    }
    kept.join("\n")
}

/// Splits a script into the words of its commands at unquoted operators.
/// Expansions are not followed.
fn shell_commands(script: &str) -> Vec<Vec<String>> {
    let mut commands = vec![Vec::new()];
    let mut word = String::new();
    let mut quoted = None;
    let mut in_word = false;
    let mut chars = script.chars().peekable();
    let mut previous = ' ';
    while let Some(c) = chars.next() {
        let before = std::mem::replace(&mut previous, c);
        if let Some(quote) = quoted {
            if c == quote {
                quoted = None;
            } else {
                word.push(c);
            }
            continue;
        }
        // `2>&1` and `&>` redirect; they do not end the command.
        let redirects = c == '&' && (before == '>' || chars.peek() == Some(&'>'));
        match c {
            '\'' | '"' => {
                quoted = Some(c);
                in_word = true;
            }
            '\\' => {
                if let Some(next) = chars.next()
                    && next != '\n'
                {
                    word.push(next);
                    in_word = true;
                }
            }
            '#' if !in_word => while chars.next_if(|next| *next != '\n').is_some() {},
            _ if c.is_whitespace() || (matches!(c, ';' | '|' | '&') && !redirects) => {
                if in_word && let Some(command) = commands.last_mut() {
                    command.push(std::mem::take(&mut word));
                }
                in_word = false;
                if c == '\n' || !c.is_whitespace() {
                    commands.push(Vec::new());
                }
            }
            _ => {
                word.push(c);
                in_word = true;
            }
        }
    }
    if in_word && let Some(command) = commands.last_mut() {
        command.push(word);
    }
    commands
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_command_is_a_check_unless_its_program_is_known_not_to_be() {
        use CommandKind::{Check, Other, Script};
        for (command, expected) in [
            ("cargo test --workspace", Check),
            ("cargo +nightly test", Check),
            ("cargo fmt --all", Other),
            ("cargo fmt --all --check", Check),
            ("npm run build", Check),
            ("npm install", Other),
            ("./scripts/verify", Check),
            ("timeout 60 pytest -q", Check),
            ("env RUST_LOG=debug cargo test", Check),
            ("python3 -m pytest", Check),
            ("node --test", Check),
            ("python3 fix.py", Script),
            ("bash run_tests.sh", Script),
            ("black src", Other),
            ("black --check src", Check),
            ("/usr/bin/sed -i s/a/b/ lib.rs", Other),
            ("git status", Other),
            ("rustc --version", Other),
            ("true", Other),
        ] {
            let argv = command.split_whitespace().collect::<Vec<_>>();
            assert_eq!(
                command_kind(&json!({ "command": argv })),
                expected,
                "{command}"
            );
        }
        assert_eq!(command_kind(&json!({})), Other);
    }

    #[test]
    fn a_shell_script_is_judged_by_the_commands_in_it() {
        use CommandKind::{Check, Other, Script};
        for (script, expected) in [
            ("cd app && FOO=1 cargo test 2>&1 | tail -20", Check),
            ("sed -i 's/a/b/' lib.rs; cat lib.rs", Other),
            ("grep 'a | cargo test' lib.rs 2>&1", Other),
            ("ls # then cargo test", Other),
            ("cat > lib.py <<'EOF'\nrun(1)\nEOF\nls", Other),
            ("cat > lib.py <<EOF\nrun(1)\nEOF\npytest", Check),
            ("if [ -f x ]; then pytest; fi", Check),
            ("for f in *.rs; do cat $f; done", Other),
            ("python fix.py && ls", Script),
            ("", Other),
        ] {
            for option in ["-c", "-lc"] {
                assert_eq!(
                    command_kind(&json!({"command": ["bash", option, script]})),
                    expected,
                    "{script}"
                );
            }
        }
    }
}
