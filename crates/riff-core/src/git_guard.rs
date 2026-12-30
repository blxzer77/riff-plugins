//! Shell-aware universal Git safety guard.
//!
//! Enforces mechanical safety boundaries across all host PreToolUse / `tool_call`
//! hooks independent of `.riff/verify.toml` or `.riff/contract.toml`:
//! - Blocks force pushes (`--force`, `-f`, `--force-with-lease`,
//!   `--force-if-includes`, `--mirror`, `-c push.default=mirror`, `+refspec`).
//! - Blocks `--all` / `--branches` pushes that could update protected branches.
//! - Blocks direct push to or deletion of protected branches (`main`, `master`),
//!   tracking `git checkout` / `git switch` across chained commands (`&&`, `;`,
//!   `|`, `$(...)`, `` `...` ``, subshells, `sh -c`, `eval`, `env`, `sudo`, etc.).
//! - Blocks `--no-verify` (and `git commit -n`) hook bypasses on `commit`,
//!   `merge`, `cherry-pick`, `am`, `rebase`, and `push`.

const PROTECTED_BRANCHES: &[&str] = &["main", "master"];

const FORCE_PUSH_LONG_FLAGS: &[&str] = &[
    "--force",
    "--force-with-lease",
    "--force-if-includes",
    "--mirror",
];

const GIT_GLOBAL_OPTS_WITH_VALUE: &[&str] = &[
    "-C",
    "-c",
    "--git-dir",
    "--work-tree",
    "--namespace",
    "--super-prefix",
    "--config-env",
    "--exec-path",
];

const PUSH_LONG_OPTS_WITH_VALUE: &[&str] = &["--repo", "--receive-pack", "--exec", "--push-option"];

const COMMIT_LONG_OPTS_WITH_VALUE: &[&str] = &[
    "--message",
    "--file",
    "--reuse-message",
    "--reedit-message",
    "--fixup",
    "--squash",
    "--author",
    "--date",
    "--cleanup",
    "--template",
    "--pathspec-from-file",
];

const SUDO_OPTS_WITH_VALUE: &[&str] = &[
    "-C",
    "-D",
    "-g",
    "-h",
    "-p",
    "-R",
    "-r",
    "-T",
    "-t",
    "-U",
    "-u",
    "--user",
    "--group",
    "--chdir",
    "--chroot",
    "--host",
    "--prompt",
    "--role",
    "--type",
    "--other-user",
    "--command-timeout",
    "--close-from",
];

const ENV_OPTS_WITH_VALUE: &[&str] = &[
    "-u",
    "-C",
    "-P",
    "-S",
    "--unset",
    "--chdir",
    "--alt-path",
    "--split-string",
];

const SHELL_NAMES: &[&str] = &["sh", "bash", "zsh", "dash", "ksh", "ash"];

const SHELL_CLAUSE_KEYWORDS: &[&str] = &[
    "if", "then", "elif", "else", "fi", "while", "until", "do", "done", "{", "}", "!", "coproc",
];

struct GuardState {
    branch: Option<String>,
}

/// Normalize a ref or branch name (`refs/heads/main` -> `main`), returning
/// `None` for non-branch refs (`HEAD`, `@`, tags, remotes, notes).
fn normalize_ref_to_branch(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() || trimmed == "HEAD" || trimmed == "@" {
        return None;
    }
    if trimmed.starts_with("refs/tags/")
        || trimmed.starts_with("refs/remotes/")
        || trimmed.starts_with("refs/notes/")
    {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix("refs/heads/") {
        if rest.is_empty() {
            return None;
        }
        return Some(rest.to_string());
    }
    Some(trimmed.to_string())
}

fn is_protected_branch(branch: &str) -> bool {
    PROTECTED_BRANCHES.contains(&branch)
}

fn is_env_assignment(word: &str) -> bool {
    let Some((name, _)) = word.split_once('=') else {
        return false;
    };
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn is_remote_push_config_key(cfg_key: &str) -> bool {
    let Some(rest) = cfg_key.strip_prefix("remote.") else {
        return false;
    };
    let Some(remote_name) = rest.strip_suffix(".push") else {
        return false;
    };
    !remote_name.is_empty() && !remote_name.contains('=')
}

fn is_command_query_flag(opt: &str) -> bool {
    let Some(rest) = opt.strip_prefix('-') else {
        return false;
    };
    if rest.is_empty() {
        return false;
    }
    for b in rest.bytes() {
        if b == b'v' || b == b'V' {
            return true;
        }
        if !b.is_ascii_alphabetic() {
            return false;
        }
    }
    false
}

/// Fold backslash-newline line continuations outside single-quoted strings
/// (`'...'` and `$'...'`) and comments.
fn fold_line_continuations(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len());
    let mut in_single = false;
    let mut in_ansi_single = false;
    let mut in_double = false;
    let mut in_comment = false;
    let mut at_word_start = true;
    let mut i = 0;

    while i < chars.len() {
        let ch = chars[i];
        if in_comment {
            out.push(ch);
            if ch == '\n' {
                in_comment = false;
                at_word_start = true;
            }
            i += 1;
            continue;
        }
        if in_single {
            out.push(ch);
            if ch == '\'' {
                in_single = false;
            }
            i += 1;
            continue;
        }
        if in_ansi_single {
            out.push(ch);
            if ch == '\\' && i + 1 < chars.len() {
                out.push(chars[i + 1]);
                i += 2;
                continue;
            }
            if ch == '\'' {
                in_ansi_single = false;
            }
            i += 1;
            continue;
        }
        if !in_double && at_word_start && ch == '#' {
            in_comment = true;
            out.push(ch);
            i += 1;
            continue;
        }
        if !in_double && ch == '$' && chars.get(i + 1) == Some(&'\'') {
            out.push_str("$'");
            in_ansi_single = true;
            at_word_start = false;
            i += 2;
            continue;
        }
        if !in_double && ch == '\'' {
            out.push(ch);
            in_single = true;
            at_word_start = false;
            i += 1;
            continue;
        }
        if ch == '"' {
            out.push(ch);
            in_double = !in_double;
            at_word_start = false;
            i += 1;
            continue;
        }
        if ch == '\\' {
            if chars.get(i + 1) == Some(&'\n') {
                i += 2;
                continue;
            }
            if chars.get(i + 1) == Some(&'\r') && chars.get(i + 2) == Some(&'\n') {
                i += 3;
                continue;
            }
            if i + 1 < chars.len() {
                out.push(ch);
                out.push(chars[i + 1]);
                at_word_start = false;
                i += 2;
                continue;
            }
        }
        out.push(ch);
        at_word_start =
            !in_double && matches!(ch, ' ' | '\t' | '\r' | '\n' | ';' | '&' | '|' | '(' | ')');
        i += 1;
    }

    out
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum QuoteKind {
    Single,
    AnsiSingle,
    Double,
}

/// Recursively tokenize a shell command segment up to `stop_char` (`None`,
/// `Some(')')`, or `` Some('`') ``), stripping comments and IO redirections and
/// extracting nested `$(...)`, `` `...` ``, and `(...)` subshells in order.
fn parse_shell_segment(
    src: &[char],
    start_idx: usize,
    stop_char: Option<char>,
) -> (Vec<Vec<String>>, usize) {
    let mut commands: Vec<Vec<String>> = Vec::new();
    let mut current: Vec<String> = Vec::new();
    let mut token = String::new();
    let mut in_token = false;
    let mut quote: Option<QuoteKind> = None;

    let flush_token = |in_token: &mut bool, token: &mut String, current: &mut Vec<String>| {
        if *in_token {
            current.push(std::mem::take(token));
            *in_token = false;
        }
    };
    let flush_command = |in_token: &mut bool,
                         token: &mut String,
                         current: &mut Vec<String>,
                         commands: &mut Vec<Vec<String>>| {
        if *in_token {
            current.push(std::mem::take(token));
            *in_token = false;
        }
        if !current.is_empty() {
            commands.push(std::mem::take(current));
        }
    };

    let consume_redirection_target = |mut j: usize, commands: &mut Vec<Vec<String>>| -> usize {
        while j < src.len() && matches!(src[j], ' ' | '\t') {
            j += 1;
        }
        let mut rq: Option<QuoteKind> = None;
        while j < src.len() {
            let c = src[j];
            match rq {
                Some(QuoteKind::Single) => {
                    if c == '\'' {
                        rq = None;
                    }
                    j += 1;
                    continue;
                }
                Some(QuoteKind::AnsiSingle) => {
                    if c == '\\' && j + 1 < src.len() {
                        j += 2;
                        continue;
                    }
                    if c == '\'' {
                        rq = None;
                    }
                    j += 1;
                    continue;
                }
                Some(QuoteKind::Double) => {
                    if c == '\\' && j + 1 < src.len() {
                        j += 2;
                        continue;
                    }
                    if c == '"' {
                        rq = None;
                        j += 1;
                        continue;
                    }
                    if c == '$' && src.get(j + 1) == Some(&'(') {
                        let (sub_cmds, next_idx) = parse_shell_segment(src, j + 2, Some(')'));
                        commands.extend(sub_cmds);
                        j = next_idx;
                        continue;
                    }
                    if c == '`' {
                        let (sub_cmds, next_idx) = parse_shell_segment(src, j + 1, Some('`'));
                        commands.extend(sub_cmds);
                        j = next_idx;
                        continue;
                    }
                    j += 1;
                    continue;
                }
                None => {}
            }

            if stop_char == Some(c) {
                break;
            }
            if matches!(
                c,
                ' ' | '\t' | '\r' | '\n' | ';' | '&' | '|' | '(' | ')' | '>' | '<'
            ) {
                break;
            }
            if c == '\\' && j + 1 < src.len() {
                j += 2;
                continue;
            }
            if c == '$' && src.get(j + 1) == Some(&'\'') {
                rq = Some(QuoteKind::AnsiSingle);
                j += 2;
                continue;
            }
            if c == '$' && src.get(j + 1) == Some(&'"') {
                rq = Some(QuoteKind::Double);
                j += 2;
                continue;
            }
            if c == '\'' {
                rq = Some(QuoteKind::Single);
                j += 1;
                continue;
            }
            if c == '"' {
                rq = Some(QuoteKind::Double);
                j += 1;
                continue;
            }
            if c == '$' && src.get(j + 1) == Some(&'(') {
                let (sub_cmds, next_idx) = parse_shell_segment(src, j + 2, Some(')'));
                commands.extend(sub_cmds);
                j = next_idx;
                continue;
            }
            if c == '`' {
                let (sub_cmds, next_idx) = parse_shell_segment(src, j + 1, Some('`'));
                commands.extend(sub_cmds);
                j = next_idx;
                continue;
            }
            j += 1;
        }
        j
    };

    let mut i = start_idx;
    while i < src.len() {
        let ch = src[i];

        match quote {
            Some(QuoteKind::Single) => {
                if ch == '\'' {
                    quote = None;
                } else {
                    token.push(ch);
                }
                i += 1;
                continue;
            }
            Some(QuoteKind::AnsiSingle) => {
                if ch == '\\' && i + 1 < src.len() {
                    let esc = src[i + 1];
                    match esc {
                        'n' => token.push('\n'),
                        't' => token.push('\t'),
                        'r' => token.push('\r'),
                        other => token.push(other),
                    }
                    i += 2;
                    continue;
                }
                if ch == '\'' {
                    quote = None;
                } else {
                    token.push(ch);
                }
                i += 1;
                continue;
            }
            Some(QuoteKind::Double) => {
                if stop_char == Some('`') && ch == '\\' && src.get(i + 1) == Some(&'`') {
                    token.push('`');
                    i += 2;
                    continue;
                }
                if ch == '\\' && i + 1 < src.len() {
                    let next = src[i + 1];
                    if matches!(next, '"' | '\\' | '$' | '`') {
                        token.push(next);
                    } else {
                        token.push(ch);
                        token.push(next);
                    }
                    i += 2;
                    continue;
                }
                if ch == '"' {
                    quote = None;
                    i += 1;
                    continue;
                }
                if ch == '$' && src.get(i + 1) == Some(&'(') {
                    let (sub_cmds, next_idx) = parse_shell_segment(src, i + 2, Some(')'));
                    commands.extend(sub_cmds);
                    token.push_str("__SUB__");
                    i = next_idx;
                    continue;
                }
                if ch == '`' {
                    let (sub_cmds, next_idx) = parse_shell_segment(src, i + 1, Some('`'));
                    commands.extend(sub_cmds);
                    token.push_str("__SUB__");
                    i = next_idx;
                    continue;
                }
                token.push(ch);
                i += 1;
                continue;
            }
            None => {}
        }

        // Unquoted context
        if stop_char == Some(ch) {
            flush_command(&mut in_token, &mut token, &mut current, &mut commands);
            return (commands, i + 1);
        }

        if !in_token && ch == '#' {
            while i < src.len() && src[i] != '\n' {
                i += 1;
            }
            continue;
        }

        if ch == '\\' && i + 1 < src.len() {
            if stop_char == Some('`') && matches!(src[i + 1], '`' | '$' | '\\') {
                i += 1;
                continue;
            }
            in_token = true;
            token.push(src[i + 1]);
            i += 2;
            continue;
        }

        if ch == '$' && src.get(i + 1) == Some(&'\'') {
            in_token = true;
            quote = Some(QuoteKind::AnsiSingle);
            i += 2;
            continue;
        }
        if ch == '$' && src.get(i + 1) == Some(&'"') {
            in_token = true;
            quote = Some(QuoteKind::Double);
            i += 2;
            continue;
        }
        if ch == '\'' {
            in_token = true;
            quote = Some(QuoteKind::Single);
            i += 1;
            continue;
        }
        if ch == '"' {
            in_token = true;
            quote = Some(QuoteKind::Double);
            i += 1;
            continue;
        }

        if matches!(ch, ' ' | '\t' | '\r') {
            flush_token(&mut in_token, &mut token, &mut current);
            i += 1;
            continue;
        }

        if ch == ';' || ch == '\n' {
            flush_command(&mut in_token, &mut token, &mut current, &mut commands);
            i += 1;
            continue;
        }

        if ch == '$' && src.get(i + 1) == Some(&'(') {
            in_token = true;
            let (sub_cmds, next_idx) = parse_shell_segment(src, i + 2, Some(')'));
            commands.extend(sub_cmds);
            token.push_str("__SUB__");
            i = next_idx;
            continue;
        }

        if ch == '`' {
            in_token = true;
            let (sub_cmds, next_idx) = parse_shell_segment(src, i + 1, Some('`'));
            commands.extend(sub_cmds);
            token.push_str("__SUB__");
            i = next_idx;
            continue;
        }

        if ch == '(' {
            flush_command(&mut in_token, &mut token, &mut current, &mut commands);
            let (sub_cmds, next_idx) = parse_shell_segment(src, i + 1, Some(')'));
            commands.extend(sub_cmds);
            i = next_idx;
            continue;
        }
        if ch == ')' {
            flush_command(&mut in_token, &mut token, &mut current, &mut commands);
            i += 1;
            continue;
        }
        if !in_token && (ch == '{' || ch == '}') {
            let next = src.get(i + 1).copied();
            if next.is_none()
                || matches!(next, Some(' ' | '\t' | '\r' | '\n' | ';' | '&' | '|' | ')'))
            {
                flush_command(&mut in_token, &mut token, &mut current, &mut commands);
                i += 1;
                continue;
            }
        }

        // IO redirections: `&>` / `&>>` (stdout+stderr) and `[fd]>...` / `[fd]<...`
        if ch == '&' && src.get(i + 1) == Some(&'>') {
            flush_token(&mut in_token, &mut token, &mut current);
            let op_len = if src.get(i + 2) == Some(&'>') { 3 } else { 2 };
            i = consume_redirection_target(i + op_len, &mut commands);
            continue;
        }
        if ch == '>' || ch == '<' {
            if in_token && !token.is_empty() && token.bytes().all(|b| b.is_ascii_digit()) {
                token.clear();
                in_token = false;
            } else {
                flush_token(&mut in_token, &mut token, &mut current);
            }
            let next = src.get(i + 1).copied();
            let op_len = if ch == '>' && matches!(next, Some('>' | '&' | '|')) {
                2
            } else if ch == '<' && matches!(next, Some('<' | '&' | '>')) {
                if matches!(src.get(i + 2), Some('<' | '-')) {
                    3
                } else {
                    2
                }
            } else {
                1
            };
            i = consume_redirection_target(i + op_len, &mut commands);
            continue;
        }

        if (ch == '&' && src.get(i + 1) == Some(&'&'))
            || (ch == '|' && src.get(i + 1) == Some(&'|'))
            || (ch == '|' && src.get(i + 1) == Some(&'&'))
        {
            flush_command(&mut in_token, &mut token, &mut current, &mut commands);
            i += 2;
            continue;
        }
        if ch == '|' || ch == '&' {
            flush_command(&mut in_token, &mut token, &mut current, &mut commands);
            i += 1;
            continue;
        }

        in_token = true;
        token.push(ch);
        i += 1;
    }

    flush_command(&mut in_token, &mut token, &mut current, &mut commands);
    (commands, i)
}

fn tokenize_shell_commands(input: &str) -> Vec<Vec<String>> {
    let folded = fold_line_continuations(input);
    let chars: Vec<char> = folded.chars().collect();
    parse_shell_segment(&chars, 0, None).0
}

/// Resolve a git push refspec (`HEAD:main`, `refs/heads/main`, `main`, `HEAD`,
/// `@`, `HEAD:`) to its target remote branch name, using `active_branch` when
/// the target refers to HEAD.
fn extract_push_target_branch(refspec: &str, active_branch: Option<&str>) -> Option<String> {
    let cleaned = refspec.strip_prefix('+').unwrap_or(refspec);
    if cleaned.is_empty() {
        return None;
    }
    let Some((src, dst)) = cleaned.split_once(':') else {
        if cleaned == "HEAD" || cleaned == "@" {
            return active_branch.map(str::to_string);
        }
        return normalize_ref_to_branch(Some(cleaned));
    };
    if dst.is_empty() {
        if src.is_empty() || src == "HEAD" || src == "@" {
            return active_branch.map(str::to_string);
        }
        return normalize_ref_to_branch(Some(src));
    }
    if dst == "HEAD" || dst == "@" {
        return active_branch.map(str::to_string);
    }
    normalize_ref_to_branch(Some(dst))
}

/// Update tracked `state.branch` when a command runs `git checkout` or `git switch`.
fn update_tracked_branch_from_git(sub: &str, rest: &[String], state: &mut GuardState) {
    if sub == "switch" {
        let mut i = 0;
        while i < rest.len() {
            let arg = rest[i].as_str();
            if arg == "--" {
                break;
            }
            if arg == "-d" || arg == "--detach" {
                state.branch = None;
                return;
            }
            if matches!(arg, "-c" | "-C" | "--create" | "--force-create") {
                state.branch = normalize_ref_to_branch(rest.get(i + 1).map(String::as_str));
                return;
            }
            if arg.starts_with('-') {
                i += 1;
                continue;
            }
            if arg != "-" {
                state.branch = normalize_ref_to_branch(Some(arg));
            }
            return;
        }
        return;
    }

    if sub == "checkout" {
        if let Some(dash_idx) = rest.iter().position(|a| a == "--")
            && dash_idx == 0
        {
            return;
        }
        let mut i = 0;
        while i < rest.len() {
            let arg = rest[i].as_str();
            if arg == "--" {
                return;
            }
            if arg == "--detach" {
                state.branch = None;
                return;
            }
            if matches!(arg, "-b" | "-B" | "--orphan") {
                state.branch = normalize_ref_to_branch(rest.get(i + 1).map(String::as_str));
                return;
            }
            if arg.starts_with('-') {
                i += 1;
                continue;
            }
            if arg != "-" {
                state.branch = normalize_ref_to_branch(Some(arg));
            }
            return;
        }
    }
}

fn base_command_name(bin: &str) -> &str {
    match bin.rfind('/') {
        Some(pos) => &bin[pos + 1..],
        None => bin,
    }
}

fn check_single_argv(argv: &[String], state: &mut GuardState, depth: usize) -> Option<String> {
    if depth > 6 {
        return None;
    }
    let mut idx = 0;

    // Peel leading `VAR=val` assignments and command wrappers (`env`, `command`,
    // `sudo`, `nohup`, `nice`, `stdbuf`, `timeout`, `exec`, `builtin`, `time`).
    while idx < argv.len() {
        let head = argv[idx].as_str();
        if is_env_assignment(head) {
            idx += 1;
            continue;
        }
        if SHELL_CLAUSE_KEYWORDS.contains(&head) {
            idx += 1;
            continue;
        }
        let base = base_command_name(head);
        if base == "builtin" {
            idx += 1;
            if argv.get(idx).map(String::as_str) == Some("--") {
                idx += 1;
            }
            continue;
        }
        if base == "exec" {
            idx += 1;
            while idx < argv.len() && argv[idx].starts_with('-') {
                let opt = argv[idx].as_str();
                if opt == "--" {
                    idx += 1;
                    break;
                }
                if opt == "-a" {
                    idx += 2;
                    continue;
                }
                idx += 1;
            }
            continue;
        }
        if base == "command" {
            idx += 1;
            while idx < argv.len() && argv[idx].starts_with('-') {
                let opt = argv[idx].as_str();
                idx += 1;
                if opt == "--" {
                    break;
                }
                // `command -v git` / `command -V git` only queries PATH.
                if is_command_query_flag(opt) {
                    return None;
                }
            }
            continue;
        }
        if base == "env" {
            idx += 1;
            while idx < argv.len() {
                let opt = argv[idx].as_str();
                if opt == "--" {
                    idx += 1;
                    break;
                }
                if is_env_assignment(opt) {
                    idx += 1;
                    continue;
                }
                if !opt.starts_with('-') {
                    break;
                }
                let eq = opt.find('=');
                let opt_name = match eq {
                    Some(pos) => &opt[..pos],
                    None => opt,
                };
                if opt_name == "-S" || opt_name == "--split-string" {
                    let split_cmd = match eq {
                        Some(pos) => Some(&opt[pos + 1..]),
                        None => argv.get(idx + 1).map(String::as_str),
                    };
                    if let Some(cmd) = split_cmd
                        && !cmd.is_empty()
                        && let Some(inner) = inspect_shell_with_state(cmd, state, depth + 1)
                    {
                        return Some(inner);
                    }
                    idx += if eq.is_some() { 1 } else { 2 };
                    continue;
                }
                if let Some(rest) = opt.strip_prefix("-S")
                    && !rest.is_empty()
                {
                    if let Some(inner) = inspect_shell_with_state(rest, state, depth + 1) {
                        return Some(inner);
                    }
                    idx += 1;
                    continue;
                }
                if eq.is_none() && ENV_OPTS_WITH_VALUE.contains(&opt_name) {
                    idx += 2;
                    continue;
                }
                idx += 1;
            }
            continue;
        }
        if base == "sudo" {
            idx += 1;
            while idx < argv.len() && argv[idx].starts_with('-') {
                let opt = argv[idx].as_str();
                if opt == "--" {
                    idx += 1;
                    break;
                }
                let eq = opt.find('=');
                let opt_name = match eq {
                    Some(pos) => &opt[..pos],
                    None => opt,
                };
                if eq.is_none() && SUDO_OPTS_WITH_VALUE.contains(&opt_name) {
                    idx += 2;
                    continue;
                }
                idx += 1;
            }
            continue;
        }
        if base == "nohup" || base == "time" {
            idx += 1;
            continue;
        }
        if base == "nice" {
            idx += 1;
            while idx < argv.len() && argv[idx].starts_with('-') {
                let opt = argv[idx].as_str();
                if opt == "--" {
                    idx += 1;
                    break;
                }
                if opt == "-n" || opt == "--adjustment" {
                    idx += 2;
                    continue;
                }
                idx += 1;
            }
            continue;
        }
        if base == "stdbuf" {
            idx += 1;
            while idx < argv.len() && argv[idx].starts_with('-') {
                let opt = argv[idx].as_str();
                if opt == "--" {
                    idx += 1;
                    break;
                }
                if matches!(opt, "-i" | "-o" | "-e" | "--input" | "--output" | "--error") {
                    idx += 2;
                    continue;
                }
                idx += 1;
            }
            continue;
        }
        if base == "timeout" {
            idx += 1;
            while idx < argv.len() && argv[idx].starts_with('-') {
                let opt = argv[idx].as_str();
                if opt == "--" {
                    idx += 1;
                    break;
                }
                if matches!(opt, "-k" | "-s" | "--kill-after" | "--signal") {
                    idx += 2;
                    continue;
                }
                idx += 1;
            }
            if idx < argv.len() {
                idx += 1; // skip duration argument
            }
            continue;
        }
        break;
    }

    if idx >= argv.len() {
        return None;
    }
    let bin = argv[idx].as_str();
    let base = base_command_name(bin);

    // Recurse into `eval ...` and `sh`/`bash`/`zsh` `-c <script>`.
    if base == "eval" {
        let script = argv[idx + 1..].join(" ");
        return inspect_shell_with_state(&script, state, depth + 1);
    }
    if SHELL_NAMES.contains(&base) {
        let mut j = idx + 1;
        let mut has_command_flag = false;
        while j < argv.len() {
            let opt = argv[j].as_str();
            if opt == "--" {
                j += 1;
                break;
            }
            if opt == "--command" {
                has_command_flag = true;
                j += 1;
                break;
            }
            if let Some(script) = opt.strip_prefix("--command=") {
                return inspect_shell_with_state(script, state, depth + 1);
            }
            if opt == "-o" || opt == "+o" {
                j += 2;
                continue;
            }
            if (opt.starts_with('-') || opt.starts_with('+'))
                && !opt.starts_with("--")
                && opt.len() > 1
            {
                if opt[1..].contains('c') {
                    has_command_flag = true;
                    j += 1;
                    break;
                }
                j += 1;
                continue;
            }
            if opt.starts_with("--") {
                j += 1;
                continue;
            }
            break;
        }
        if has_command_flag && j < argv.len() {
            return inspect_shell_with_state(&argv[j], state, depth + 1);
        }
        return None;
    }

    if base != "git" {
        return None;
    }
    idx += 1;

    let mut configured_push_specs: Vec<String> = Vec::new();
    let mut configured_mirror = false;

    // Advance past global `git` flags (`-C dir`, `-c k=v`, `--no-pager`, etc.).
    while idx < argv.len() {
        let arg = argv[idx].as_str();
        if arg == "--" {
            return None;
        }
        if !arg.starts_with('-') {
            break;
        }

        let mut cfg_pair: Option<&str> = None;
        if arg == "-c" && idx + 1 < argv.len() {
            cfg_pair = Some(argv[idx + 1].as_str());
            idx += 2;
        } else if let Some(rest) = arg.strip_prefix("-c")
            && !rest.is_empty()
            && !arg.starts_with("--")
        {
            cfg_pair = Some(rest);
            idx += 1;
        } else {
            let eq = arg.find('=');
            let flag_name = match eq {
                Some(pos) => &arg[..pos],
                None => arg,
            };
            if eq.is_none() && GIT_GLOBAL_OPTS_WITH_VALUE.contains(&flag_name) {
                idx += 2;
            } else {
                idx += 1;
            }
        }

        if let Some(pair) = cfg_pair
            && let Some((raw_key, raw_val)) = pair.split_once('=')
        {
            let cfg_key = raw_key.trim().to_ascii_lowercase();
            let cfg_val = raw_val.trim();
            if !cfg_key.is_empty() {
                if is_remote_push_config_key(&cfg_key) && !cfg_val.is_empty() {
                    configured_push_specs.push(cfg_val.to_string());
                } else if cfg_key == "push.default" && cfg_val.eq_ignore_ascii_case("mirror") {
                    configured_mirror = true;
                }
            }
        }
    }

    if idx >= argv.len() {
        return None;
    }
    let sub = argv[idx].as_str();
    let rest = &argv[idx + 1..];

    if sub == "checkout" || sub == "switch" {
        update_tracked_branch_from_git(sub, rest, state);
        return None;
    }

    if matches!(sub, "commit" | "merge" | "cherry-pick" | "am" | "rebase") {
        let mut i = 0;
        while i < rest.len() {
            let arg = rest[i].as_str();
            if arg == "--" {
                break;
            }
            if arg == "--no-verify" {
                return Some(format!(
                    "Riff safety guard: '{bin} {sub} --no-verify' is blocked (never bypass verification hooks)."
                ));
            }
            if sub == "commit" {
                if arg.starts_with("--") {
                    let eq = arg.find('=');
                    let flag_name = match eq {
                        Some(pos) => &arg[..pos],
                        None => arg,
                    };
                    if eq.is_none() && COMMIT_LONG_OPTS_WITH_VALUE.contains(&flag_name) {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    continue;
                }
                if arg.starts_with('-') && arg.len() >= 2 {
                    let chars: Vec<char> = arg.chars().collect();
                    let mut consumed_next = false;
                    for (k, &ch) in chars.iter().enumerate().skip(1) {
                        if ch == 'n' {
                            return Some(format!(
                                "Riff safety guard: '{bin} commit {arg}' is blocked (never bypass verification hooks with -n/--no-verify)."
                            ));
                        }
                        if matches!(ch, 'm' | 'c' | 'C' | 'F' | 't') {
                            if k == chars.len() - 1 {
                                consumed_next = true;
                            }
                            break;
                        }
                    }
                    i += if consumed_next { 2 } else { 1 };
                    continue;
                }
            }
            i += 1;
        }
        return None;
    }

    if sub != "push" {
        return None;
    }

    if configured_mirror {
        return Some("Riff safety guard: 'git -c push.default=mirror push' is blocked.".into());
    }

    let mut positionals: Vec<&str> = Vec::new();
    let mut after_double_dash = false;
    let mut has_delete_flag = false;

    let mut i = 0;
    while i < rest.len() {
        let arg = rest[i].as_str();
        if !after_double_dash && arg == "--" {
            after_double_dash = true;
            i += 1;
            continue;
        }
        if !after_double_dash && arg.starts_with("--") {
            let eq = arg.find('=');
            let flag_name = match eq {
                Some(pos) => &arg[..pos],
                None => arg,
            };
            if FORCE_PUSH_LONG_FLAGS.contains(&flag_name) {
                return Some(format!(
                    "Riff safety guard: force push ('{arg}') is blocked."
                ));
            }
            if flag_name == "--no-verify" {
                return Some(
                    "Riff safety guard: 'git push --no-verify' is blocked (never bypass pre-push hooks)."
                        .into(),
                );
            }
            if flag_name == "--all" || flag_name == "--branches" {
                return Some(format!(
                    "Riff safety guard: 'git push {flag_name}' is blocked because it may push protected branches main/master; push an explicit feature branch instead."
                ));
            }
            if flag_name == "--delete" {
                has_delete_flag = true;
            }
            if eq.is_none() && PUSH_LONG_OPTS_WITH_VALUE.contains(&flag_name) {
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        if !after_double_dash && arg.starts_with('-') && arg.len() >= 2 {
            let chars: Vec<char> = arg.chars().collect();
            let mut consumed_next = false;
            for (k, &ch) in chars.iter().enumerate().skip(1) {
                if ch == 'f' {
                    return Some(format!(
                        "Riff safety guard: force push ('{arg}') is blocked."
                    ));
                }
                if ch == 'd' {
                    has_delete_flag = true;
                    continue;
                }
                if ch == 'o' {
                    if k == chars.len() - 1 {
                        consumed_next = true;
                    }
                    break;
                }
            }
            i += if consumed_next { 2 } else { 1 };
            continue;
        }
        positionals.push(arg);
        i += 1;
    }

    // Positionals of `git push`: `[<repository> [<refspec>...]]`
    let explicit_specs: &[&str] = if positionals.len() >= 2 {
        &positionals[1..]
    } else {
        &[]
    };

    if configured_push_specs.is_empty() && explicit_specs.is_empty() {
        if let Some(ref branch) = state.branch
            && is_protected_branch(branch)
        {
            return Some(format!(
                "Riff safety guard: direct push while checked out on protected branch '{branch}' is blocked; switch to and push a feature branch instead."
            ));
        }
        return None;
    }

    for spec in configured_push_specs
        .iter()
        .map(String::as_str)
        .chain(explicit_specs.iter().copied())
    {
        if spec.starts_with('+') {
            return Some(format!(
                "Riff safety guard: force-push refspec ('{spec}') is blocked."
            ));
        }
        let is_colon_delete = spec.starts_with(':') && spec.len() > 1;
        if let Some(branch) = extract_push_target_branch(spec, state.branch.as_deref())
            && is_protected_branch(&branch)
        {
            return Some(if has_delete_flag || is_colon_delete {
                format!("Riff safety guard: deleting protected branch '{branch}' is blocked.")
            } else {
                format!(
                    "Riff safety guard: direct push to protected branch '{branch}' is blocked; push a feature branch instead."
                )
            });
        }
    }

    None
}

fn inspect_shell_with_state(command: &str, state: &mut GuardState, depth: usize) -> Option<String> {
    if command.is_empty() || depth > 6 {
        return None;
    }
    let commands = tokenize_shell_commands(command);
    for argv in &commands {
        if let Some(denial) = check_single_argv(argv, state, depth) {
            return Some(denial);
        }
    }
    None
}

/// Inspects a raw shell command string for unsafe Git mutations.
///
/// Returns `Some(reason)` if the command must be blocked, or `None` if safe.
/// `session_branch` should be the workspace's current checked-out Git branch
/// (e.g. `"main"` or `"feat/auth"`), if known.
pub fn inspect_git_command(command: &str, session_branch: Option<&str>) -> Option<String> {
    if command.trim().is_empty() {
        return None;
    }
    let mut state = GuardState {
        branch: normalize_ref_to_branch(session_branch),
    };
    inspect_shell_with_state(command, &mut state, 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_force_pushes_mirror_all_branches_and_refspec_plus() {
        for cmd in [
            "git push --force",
            "git push -f",
            "git push -uf origin feat/x",
            "git push --force-with-lease origin feat/x",
            "git push --force-with-lease=feat/x:abc origin feat/x",
            "git push --force-if-includes origin feat/x",
            "git push --mirror origin",
            "git -c push.default=mirror push origin",
            "git push --all",
            "git push --branches",
            "git push origin +feat/x",
            "git push origin +HEAD:feat/x",
            "git -c remote.origin.push=+refs/heads/feat:refs/heads/feat push origin",
            "/usr/bin/git push -f origin feat/x",
        ] {
            let reason = inspect_git_command(cmd, Some("feat/x"));
            assert!(reason.is_some(), "expected denial for `{cmd}`");
        }
    }

    #[test]
    fn blocks_protected_branch_push_and_delete_while_allowing_feature_pushes() {
        for cmd in [
            "git push origin main",
            "git push origin master",
            "git push origin HEAD:main",
            "git push origin feat:refs/heads/master",
            "git push origin :main",
            "git push origin --delete master",
            "git push origin -d main",
            "git push",
            "git push origin",
            "git push origin HEAD",
            "git push origin @",
            "git push origin HEAD:",
        ] {
            let reason = inspect_git_command(cmd, Some("main"));
            assert!(reason.is_some(), "expected denial on main for `{cmd}`");
        }

        // Benign pushes to feature branches or tags are allowed.
        for cmd in [
            "git push origin feat/auth",
            "git push -u origin feat/auth",
            "git push origin HEAD:feat/auth",
            "git push origin refs/tags/v1.0.0",
            "git push origin --delete feat/old",
            "git push origin :feat/old",
        ] {
            let reason = inspect_git_command(cmd, Some("main"));
            assert!(
                reason.is_none(),
                "expected allow for `{cmd}`, got {reason:?}"
            );
        }

        // Bare push while checked out on a feature branch is allowed.
        assert!(inspect_git_command("git push", Some("feat/auth")).is_none());
        assert!(inspect_git_command("git push origin HEAD", Some("feat/auth")).is_none());
    }

    #[test]
    fn tracks_checkout_and_switch_across_compound_commands() {
        // Switching from feature -> main before push is blocked.
        assert!(
            inspect_git_command("git checkout main && git push", Some("feat/x")).is_some(),
            "checkout main && push must be blocked"
        );
        assert!(
            inspect_git_command("git switch master; git push origin HEAD", Some("feat/x"))
                .is_some(),
            "switch master; push HEAD must be blocked"
        );

        // Switching from main -> new feature branch before push is allowed.
        assert!(
            inspect_git_command(
                "git checkout -b feat/new && git push -u origin HEAD",
                Some("main")
            )
            .is_none()
        );
        assert!(inspect_git_command("git switch -c feat/new && git push", Some("main")).is_none());

        // File checkout `git checkout -- file.rs` does NOT clear protected branch `main`.
        assert!(inspect_git_command("git checkout -- file.rs && git push", Some("main")).is_some());
    }

    #[test]
    fn blocks_no_verify_and_short_n_bypasses_without_false_positives_on_messages() {
        for cmd in [
            "git commit --no-verify -m 'wip'",
            "git commit -n -m 'wip'",
            "git commit -anm 'wip'",
            "git commit -am 'wip' --no-verify",
            "git merge --no-verify feat/x",
            "git cherry-pick --no-verify abc123",
            "git am --no-verify patch.mbox",
            "git rebase --no-verify origin/main",
            "git push --no-verify origin feat/x",
            "git -C /tmp/repo commit --no-verify -m 'x'",
        ] {
            assert!(
                inspect_git_command(cmd, Some("feat/x")).is_some(),
                "expected denial for `{cmd}`"
            );
        }

        // Benign commits (including messages mentioning forbidden flags or unicode) are allowed.
        for cmd in [
            "git commit -m 'do not pass --no-verify or git push --force'",
            "git commit -am '修复: add guard for -n and --no-verify'",
            "git commit -m '--no-verify'",
            "git add app.py && git commit -m 'update'",
            "echo 'git push --force'",
            "command -v git",
        ] {
            let reason = inspect_git_command(cmd, Some("feat/x"));
            assert!(
                reason.is_none(),
                "expected allow for `{cmd}`, got {reason:?}"
            );
        }
    }

    #[test]
    fn unwraps_wrappers_subshells_quotes_and_line_continuations() {
        for cmd in [
            "FOO=1 env git push -f origin feat/x",
            "sudo -u root git push --force origin feat/x",
            "timeout 30 git push origin main",
            "sh -c 'git push --force origin feat/x'",
            "bash -lc \"git commit --no-verify -m hi\"",
            "eval 'git push origin main'",
            "echo $(git push --force origin feat/x)",
            "echo `git push -f origin feat/x`",
            "git \\\n  push \\\n  --force origin feat/x",
            "env -S 'git push --force origin feat/x'",
            "if true; then git push origin main; fi",
        ] {
            assert!(
                inspect_git_command(cmd, Some("feat/x")).is_some(),
                "expected wrapper denial for `{cmd}`"
            );
        }

        // Comments are ignored.
        assert!(inspect_git_command("# git push --force\ngit status", Some("main")).is_none());
    }
}
