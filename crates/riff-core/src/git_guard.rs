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

use std::collections::{BTreeMap, VecDeque};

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

fn is_remote_mirror_config_key(cfg_key: &str) -> bool {
    let Some(rest) = cfg_key.strip_prefix("remote.") else {
        return false;
    };
    let Some(remote_name) = rest.strip_suffix(".mirror") else {
        return false;
    };
    !remote_name.is_empty() && !remote_name.contains('=')
}

fn is_git_config_truthy(val: &str) -> bool {
    let lower = val.trim().to_ascii_lowercase();
    if matches!(lower.as_str(), "" | "false" | "no" | "off" | "0") {
        return false;
    }
    if matches!(lower.as_str(), "true" | "yes" | "on") {
        return true;
    }
    if let Ok(n) = lower.parse::<i64>() {
        return n != 0;
    }
    true
}

fn extract_push_destination(refspec: &str) -> &str {
    let cleaned = refspec.strip_prefix('+').unwrap_or(refspec);
    match cleaned.split_once(':') {
        None => cleaned,
        Some((src, dst)) => {
            if dst.is_empty() {
                src
            } else {
                dst
            }
        }
    }
}

fn has_dynamic_shell_expansion(s: &str) -> bool {
    if s.contains("__SUB__") || s.contains("${") || s.contains("$(") || s.contains('`') {
        return true;
    }
    let bytes = s.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'$'
            && let Some(&next) = bytes.get(i + 1)
            && (next.is_ascii_alphanumeric()
                || matches!(next, b'_' | b'*' | b'@' | b'#' | b'?' | b'-' | b'$' | b'!'))
        {
            return true;
        }
    }
    false
}

fn wildcard_pattern_matches(pattern: &str, text: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == text;
    }
    let mut rest = text;
    if let Some(first) = parts.first() {
        match rest.strip_prefix(first) {
            Some(r) => rest = r,
            None => return false,
        }
    }
    let last = parts.last().copied().unwrap_or("");
    if !rest.ends_with(last) {
        return false;
    }
    rest = &rest[..rest.len() - last.len()];
    for middle in &parts[1..parts.len() - 1] {
        match rest.find(middle) {
            Some(pos) => rest = &rest[pos + middle.len()..],
            None => return false,
        }
    }
    true
}

fn wildcard_matches_protected_branch(dst: &str) -> bool {
    ["main", "master", "refs/heads/main", "refs/heads/master"]
        .iter()
        .any(|candidate| wildcard_pattern_matches(dst, candidate))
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

#[derive(Clone, Debug)]
struct PendingHeredoc {
    delimiter: String,
    strip_tabs: bool,
    is_quoted: bool,
}

fn parse_heredoc_delimiter(
    src: &[char],
    start_idx: usize,
    stop_char: Option<char>,
    strip_tabs: bool,
) -> (Option<PendingHeredoc>, usize) {
    let mut j = start_idx;
    while j < src.len() && matches!(src[j], ' ' | '\t') {
        j += 1;
    }
    let mut delimiter = String::new();
    let mut is_quoted = false;
    let mut has_word = false;

    while j < src.len() {
        let c = src[j];
        if stop_char == Some(c) {
            break;
        }
        if matches!(
            c,
            ' ' | '\t' | '\r' | '\n' | ';' | '&' | '|' | '(' | ')' | '>' | '<'
        ) {
            break;
        }
        has_word = true;
        if c == '\\' && j + 1 < src.len() {
            is_quoted = true;
            delimiter.push(src[j + 1]);
            j += 2;
            continue;
        }
        if c == '$' && src.get(j + 1) == Some(&'\'') {
            is_quoted = true;
            j += 2;
            while j < src.len() {
                let qch = src[j];
                if qch == '\\' && j + 1 < src.len() {
                    let esc = src[j + 1];
                    match esc {
                        'n' => delimiter.push('\n'),
                        't' => delimiter.push('\t'),
                        'r' => delimiter.push('\r'),
                        other => delimiter.push(other),
                    }
                    j += 2;
                    continue;
                }
                j += 1;
                if qch == '\'' {
                    break;
                }
                delimiter.push(qch);
            }
            continue;
        }
        if c == '$' && src.get(j + 1) == Some(&'"') {
            is_quoted = true;
            j += 2;
            while j < src.len() {
                let qch = src[j];
                if qch == '\\' && j + 1 < src.len() {
                    let next = src[j + 1];
                    if matches!(next, '"' | '\\' | '$' | '`') {
                        delimiter.push(next);
                    } else {
                        delimiter.push(qch);
                        delimiter.push(next);
                    }
                    j += 2;
                    continue;
                }
                j += 1;
                if qch == '"' {
                    break;
                }
                delimiter.push(qch);
            }
            continue;
        }
        if c == '\'' {
            is_quoted = true;
            j += 1;
            while j < src.len() {
                let qch = src[j];
                j += 1;
                if qch == '\'' {
                    break;
                }
                delimiter.push(qch);
            }
            continue;
        }
        if c == '"' {
            is_quoted = true;
            j += 1;
            while j < src.len() {
                let qch = src[j];
                if qch == '\\' && j + 1 < src.len() {
                    let next = src[j + 1];
                    if matches!(next, '"' | '\\' | '$' | '`') {
                        delimiter.push(next);
                    } else {
                        delimiter.push(qch);
                        delimiter.push(next);
                    }
                    j += 2;
                    continue;
                }
                j += 1;
                if qch == '"' {
                    break;
                }
                delimiter.push(qch);
            }
            continue;
        }
        delimiter.push(c);
        j += 1;
    }

    let pending = has_word.then_some(PendingHeredoc {
        delimiter,
        strip_tabs,
        is_quoted,
    });
    (pending, j)
}

fn line_matches_heredoc_delimiter(line: &[char], hd: &PendingHeredoc) -> bool {
    let mut start = 0;
    let mut end = line.len();
    if end > start && line[end - 1] == '\r' {
        end -= 1;
    }
    if hd.strip_tabs {
        while start < end && line[start] == '\t' {
            start += 1;
        }
    }
    let slice = &line[start..end];
    let mut delim_chars = hd.delimiter.chars();
    for &ch in slice {
        if delim_chars.next() != Some(ch) {
            return false;
        }
    }
    delim_chars.next().is_none()
}

/// Consumes lines of a heredoc starting at `start_idx` until a line matching
/// `hd.delimiter` or EOF, returning `(body_start, body_end, after_delimiter)`.
fn consume_heredoc_body_range(
    src: &[char],
    start_idx: usize,
    hd: &PendingHeredoc,
) -> (usize, usize, usize) {
    let body_start = start_idx;
    let mut pos = start_idx;
    while pos < src.len() {
        let line_start = pos;
        let mut line_end = pos;
        while line_end < src.len() && src[line_end] != '\n' {
            line_end += 1;
        }
        let next_pos = if line_end < src.len() {
            line_end + 1
        } else {
            src.len()
        };
        if line_matches_heredoc_delimiter(&src[line_start..line_end], hd) {
            return (body_start, line_start, next_pos);
        }
        pos = next_pos;
    }
    (body_start, src.len(), src.len())
}

fn fold_unquoted_heredoc_body(body: &[char], out: &mut String) {
    let mut k = 0;
    while k < body.len() {
        let ch = body[k];
        if ch == '\\' && k + 1 < body.len() {
            let next = body[k + 1];
            if matches!(next, '$' | '`' | '\\' | '\n') {
                out.push(ch);
                out.push(next);
                k += 2;
                continue;
            }
            out.push(ch);
            k += 1;
            continue;
        }
        if ch == '$' && body.get(k + 1) == Some(&'(') {
            out.push_str("$(");
            k = fold_segment(body, k + 2, Some(')'), out, None);
            continue;
        }
        if ch == '`' {
            out.push('`');
            k = fold_segment(body, k + 1, Some('`'), out, None);
            continue;
        }
        out.push(ch);
        k += 1;
    }
}

fn drain_folded_heredocs(
    chars: &[char],
    mut i: usize,
    pending_heredocs: &mut VecDeque<PendingHeredoc>,
    out: &mut String,
) -> usize {
    while let Some(hd) = pending_heredocs.pop_front() {
        let (body_start, body_end, after_delim) = consume_heredoc_body_range(chars, i, &hd);
        if hd.is_quoted {
            for &c in &chars[body_start..after_delim] {
                out.push(c);
            }
        } else {
            fold_unquoted_heredoc_body(&chars[body_start..body_end], out);
            for &c in &chars[body_end..after_delim] {
                out.push(c);
            }
        }
        i = after_delim;
    }
    i
}

fn fold_segment(
    chars: &[char],
    start_idx: usize,
    stop_char: Option<char>,
    out: &mut String,
    inherited_heredocs: Option<&mut VecDeque<PendingHeredoc>>,
) -> usize {
    let mut in_single = false;
    let mut in_ansi_single = false;
    let mut in_double = false;
    let mut in_comment = false;
    let mut at_word_start = true;
    let mut pending_heredocs: VecDeque<PendingHeredoc> = VecDeque::new();
    let mut i = start_idx;

    while i < chars.len() {
        let ch = chars[i];
        if in_comment {
            out.push(ch);
            i += 1;
            if ch == '\n' {
                in_comment = false;
                at_word_start = true;
                if !pending_heredocs.is_empty() {
                    i = drain_folded_heredocs(chars, i, &mut pending_heredocs, out);
                }
            }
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
        if in_double {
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
                    i += 2;
                    continue;
                }
            }
            if ch == '"' {
                out.push(ch);
                in_double = false;
                i += 1;
                continue;
            }
            if ch == '$' && chars.get(i + 1) == Some(&'(') {
                out.push_str("$(");
                i = fold_segment(chars, i + 2, Some(')'), out, None);
                continue;
            }
            if ch == '`' {
                out.push('`');
                i = fold_segment(chars, i + 1, Some('`'), out, None);
                continue;
            }
            out.push(ch);
            i += 1;
            continue;
        }

        // Unquoted context
        if stop_char == Some(ch) {
            out.push(ch);
            if let Some(parent) = inherited_heredocs {
                parent.extend(pending_heredocs);
            }
            return i + 1;
        }
        if at_word_start && ch == '#' {
            in_comment = true;
            out.push(ch);
            i += 1;
            continue;
        }
        if ch == '$' && chars.get(i + 1) == Some(&'\'') {
            out.push_str("$'");
            in_ansi_single = true;
            at_word_start = false;
            i += 2;
            continue;
        }
        if ch == '$' && chars.get(i + 1) == Some(&'"') {
            out.push_str("$\"");
            in_double = true;
            at_word_start = false;
            i += 2;
            continue;
        }
        if ch == '\'' {
            out.push(ch);
            in_single = true;
            at_word_start = false;
            i += 1;
            continue;
        }
        if ch == '"' {
            out.push(ch);
            in_double = true;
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
        if ch == '$' && chars.get(i + 1) == Some(&'(') {
            out.push_str("$(");
            at_word_start = false;
            i = fold_segment(chars, i + 2, Some(')'), out, None);
            continue;
        }
        if ch == '`' {
            out.push('`');
            at_word_start = false;
            i = fold_segment(chars, i + 1, Some('`'), out, None);
            continue;
        }
        if ch == '(' {
            out.push('(');
            at_word_start = false;
            i = fold_segment(chars, i + 1, Some(')'), out, Some(&mut pending_heredocs));
            continue;
        }
        if ch == '<' && chars.get(i + 1) == Some(&'<') && chars.get(i + 2) != Some(&'<') {
            let (strip_tabs, op_len) = if chars.get(i + 2) == Some(&'-') {
                (true, 3)
            } else {
                (false, 2)
            };
            let (hd_opt, next_idx) =
                parse_heredoc_delimiter(chars, i + op_len, stop_char, strip_tabs);
            for &c in &chars[i..next_idx] {
                out.push(c);
            }
            if let Some(hd) = hd_opt {
                pending_heredocs.push_back(hd);
            }
            at_word_start = false;
            i = next_idx;
            continue;
        }
        out.push(ch);
        i += 1;
        if ch == '\n' {
            at_word_start = true;
            if !pending_heredocs.is_empty() {
                i = drain_folded_heredocs(chars, i, &mut pending_heredocs, out);
            }
        } else {
            at_word_start = matches!(ch, ' ' | '\t' | '\r' | ';' | '&' | '|' | '(' | ')');
        }
    }

    if let Some(parent) = inherited_heredocs {
        parent.extend(pending_heredocs);
    }
    i
}

/// Fold backslash-newline line continuations outside single-quoted strings
/// (`'...'` and `$'...'`), comments, and heredoc bodies.
fn fold_line_continuations(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len());
    fold_segment(&chars, 0, None, &mut out, None);
    out
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum QuoteKind {
    Single,
    AnsiSingle,
    Double,
}

fn scan_unquoted_heredoc_body(body: &[char], commands: &mut Vec<Vec<String>>) {
    let mut k = 0;
    while k < body.len() {
        let ch = body[k];
        if ch == '\\' && k + 1 < body.len() {
            let next = body[k + 1];
            if matches!(next, '$' | '`' | '\\' | '\n') {
                k += 2;
                continue;
            }
            k += 1;
            continue;
        }
        if ch == '$' && body.get(k + 1) == Some(&'(') {
            let (sub_cmds, next_idx) = parse_shell_segment_inner(body, k + 2, Some(')'), None);
            commands.extend(sub_cmds);
            k = next_idx;
            continue;
        }
        if ch == '`' {
            let (sub_cmds, next_idx) = parse_shell_segment_inner(body, k + 1, Some('`'), None);
            commands.extend(sub_cmds);
            k = next_idx;
            continue;
        }
        k += 1;
    }
}

/// Recursively tokenize a shell command segment up to `stop_char` (`None`,
/// `Some(')')`, or `` Some('`') ``), stripping comments, IO redirections, and
/// heredoc bodies while extracting nested `$(...)`, `` `...` ``, and `(...)`
/// subshells in order.
fn parse_shell_segment(
    src: &[char],
    start_idx: usize,
    stop_char: Option<char>,
) -> (Vec<Vec<String>>, usize) {
    parse_shell_segment_inner(src, start_idx, stop_char, None)
}

fn parse_shell_segment_inner(
    src: &[char],
    start_idx: usize,
    stop_char: Option<char>,
    inherited_heredocs: Option<&mut VecDeque<PendingHeredoc>>,
) -> (Vec<Vec<String>>, usize) {
    let mut commands: Vec<Vec<String>> = Vec::new();
    let mut current: Vec<String> = Vec::new();
    let mut token = String::new();
    let mut in_token = false;
    let mut quote: Option<QuoteKind> = None;
    let mut pending_heredocs: VecDeque<PendingHeredoc> = VecDeque::new();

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
            if let Some(parent) = inherited_heredocs {
                parent.extend(pending_heredocs);
            }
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

        if ch == ';' {
            flush_command(&mut in_token, &mut token, &mut current, &mut commands);
            i += 1;
            continue;
        }

        if ch == '\n' {
            flush_command(&mut in_token, &mut token, &mut current, &mut commands);
            i += 1;
            while let Some(hd) = pending_heredocs.pop_front() {
                let (body_start, body_end, after_delim) = consume_heredoc_body_range(src, i, &hd);
                if !hd.is_quoted {
                    scan_unquoted_heredoc_body(&src[body_start..body_end], &mut commands);
                }
                i = after_delim;
            }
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
            let (sub_cmds, next_idx) =
                parse_shell_segment_inner(src, i + 1, Some(')'), Some(&mut pending_heredocs));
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
            if ch == '<' && src.get(i + 1) == Some(&'<') && src.get(i + 2) != Some(&'<') {
                let (strip_tabs, op_len) = if src.get(i + 2) == Some(&'-') {
                    (true, 3)
                } else {
                    (false, 2)
                };
                let (hd_opt, next_idx) =
                    parse_heredoc_delimiter(src, i + op_len, stop_char, strip_tabs);
                if let Some(hd) = hd_opt {
                    pending_heredocs.push_back(hd);
                }
                i = next_idx;
                continue;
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
    if let Some(parent) = inherited_heredocs {
        parent.extend(pending_heredocs);
    }
    (commands, i)
}

pub fn tokenize_shell_commands(input: &str) -> Vec<Vec<String>> {
    let folded = fold_line_continuations(input);
    let chars: Vec<char> = folded.chars().collect();
    parse_shell_segment(&chars, 0, None).0
}

/// Quotes a string as a single POSIX shell argument (`'...'`, escaping embedded
/// single quotes as `'\''`).
pub fn shell_quote_posix(raw: &str) -> String {
    format!("'{}'", raw.replace('\'', "'\\''"))
}

fn format_canonical_shell_token(token: &str) -> String {
    if !token.is_empty()
        && !token.starts_with('~')
        && token.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'-' | b'_' | b'.' | b'/' | b':' | b'@' | b'+' | b'=' | b',' | b'%'
                )
        })
    {
        token.to_string()
    } else {
        shell_quote_posix(token)
    }
}

/// Returns `true` only when a line-continuation-folded command is a single
/// simple shell command with no control operators, redirections, heredocs,
/// comments, expansions, unquoted globs, unclosed quotes, or unsupported
/// ANSI-C escapes — meaning token-level canonicalization is lossless.
fn is_canonicalizable_simple_command(folded: &str) -> bool {
    let chars: Vec<char> = folded.chars().collect();
    let mut quote: Option<QuoteKind> = None;
    let mut at_word_start = true;
    let mut i = 0;

    while i < chars.len() {
        let ch = chars[i];
        match quote {
            Some(QuoteKind::Single) => {
                if ch == '\'' {
                    quote = None;
                }
                i += 1;
                continue;
            }
            Some(QuoteKind::AnsiSingle) => {
                if ch == '\\' {
                    if i + 1 >= chars.len() {
                        return false;
                    }
                    let esc = chars[i + 1];
                    if matches!(
                        esc,
                        'x' | 'u' | 'U' | 'c' | '0'..='7' | 'a' | 'b' | 'e' | 'E' | 'f' | 'v'
                    ) {
                        return false;
                    }
                    i += 2;
                    continue;
                }
                if ch == '\'' {
                    quote = None;
                }
                i += 1;
                continue;
            }
            Some(QuoteKind::Double) => {
                if ch == '\\' {
                    if i + 1 >= chars.len() {
                        return false;
                    }
                    i += 2;
                    continue;
                }
                if ch == '$' || ch == '`' {
                    return false;
                }
                if ch == '"' {
                    quote = None;
                }
                i += 1;
                continue;
            }
            None => {}
        }

        if matches!(ch, ' ' | '\t' | '\r') {
            at_word_start = true;
            i += 1;
            continue;
        }
        if matches!(
            ch,
            ';' | '&'
                | '|'
                | '('
                | ')'
                | '{'
                | '}'
                | '<'
                | '>'
                | '\n'
                | '#'
                | '`'
                | '*'
                | '?'
                | '['
                | ']'
        ) {
            return false;
        }
        if at_word_start && ch == '~' {
            return false;
        }
        if ch == '$' {
            if chars.get(i + 1) == Some(&'\'') {
                quote = Some(QuoteKind::AnsiSingle);
                at_word_start = false;
                i += 2;
                continue;
            }
            return false;
        }
        if ch == '\\' {
            if i + 1 >= chars.len() {
                return false;
            }
            at_word_start = false;
            i += 2;
            continue;
        }
        if ch == '\'' {
            quote = Some(QuoteKind::Single);
            at_word_start = false;
            i += 1;
            continue;
        }
        if ch == '"' {
            quote = Some(QuoteKind::Double);
            at_word_start = false;
            i += 1;
            continue;
        }
        at_word_start = false;
        i += 1;
    }

    quote.is_none()
}

/// Canonicalizes a shell command for deterministic approval digest binding:
/// folds backslash-newline line continuations, unquotes cosmetic quoting/escapes
/// on simple single commands while preserving argument boundaries (single-quoting
/// arguments containing whitespace or shell metacharacters), and falls back to
/// whitespace-collapsed line-continuation-folded text for compound/redirected/
/// expanded commands so redirections, chaining, and expansions never collide.
pub fn canonicalize_shell_command(cmd: &str) -> String {
    let folded = fold_line_continuations(cmd);
    if folded.trim().is_empty() {
        return String::new();
    }
    if is_canonicalizable_simple_command(&folded) {
        let parsed = tokenize_shell_commands(&folded);
        if parsed.len() == 1 && !parsed[0].is_empty() {
            return parsed[0]
                .iter()
                .map(|t| format_canonical_shell_token(t))
                .collect::<Vec<_>>()
                .join(" ");
        }
    }
    folded.split_whitespace().collect::<Vec<_>>().join(" ")
}

const MAX_SURFACE_UNWRAP_DEPTH: usize = 6;
const MAX_COMMAND_SURFACES: usize = 128;

fn push_unique_surface(out: &mut Vec<String>, surface: String) {
    if surface.is_empty() || out.len() >= MAX_COMMAND_SURFACES {
        return;
    }
    if !out.iter().any(|existing| existing == &surface) {
        out.push(surface);
    }
}

fn extract_shell_c_script(argv: &[String], shell_idx: usize) -> Option<&str> {
    let mut j = shell_idx + 1;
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
            continue;
        }
        if let Some(script) = opt.strip_prefix("--command=") {
            return Some(script);
        }
        if opt == "-o" || opt == "+o" {
            j += 2;
            continue;
        }
        if (opt.starts_with('-') || opt.starts_with('+')) && !opt.starts_with("--") && opt.len() > 1
        {
            if opt[1..].contains('c') {
                has_command_flag = true;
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
    if has_command_flag {
        argv.get(j).map(String::as_str)
    } else {
        None
    }
}

fn collect_shell_command_surfaces(cmd: &str, out: &mut Vec<String>, depth: usize) {
    if cmd.trim().is_empty()
        || depth > MAX_SURFACE_UNWRAP_DEPTH
        || out.len() >= MAX_COMMAND_SURFACES
    {
        return;
    }
    let commands = tokenize_shell_commands(cmd);
    for argv in &commands {
        if argv.is_empty() {
            continue;
        }
        push_unique_surface(out, argv.join(" "));

        let mut idx = 0;
        let mut is_query_only = false;
        while idx < argv.len() {
            let head = argv[idx].as_str();
            if is_env_assignment(head) || SHELL_CLAUSE_KEYWORDS.contains(&head) {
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
                    if is_command_query_flag(opt) {
                        is_query_only = true;
                        break;
                    }
                }
                if is_query_only {
                    break;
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
                        if let Some(inner) = split_cmd {
                            collect_shell_command_surfaces(inner, out, depth + 1);
                        }
                        idx += if eq.is_some() { 1 } else { 2 };
                        continue;
                    }
                    if let Some(rest) = opt.strip_prefix("-S")
                        && !rest.is_empty()
                    {
                        collect_shell_command_surfaces(rest, out, depth + 1);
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
                    idx += 1;
                }
                continue;
            }
            break;
        }

        if is_query_only || idx >= argv.len() {
            continue;
        }
        if idx > 0 {
            push_unique_surface(out, argv[idx..].join(" "));
        }
        let base = base_command_name(&argv[idx]);
        if base == "eval" {
            let script = argv[idx + 1..].join(" ");
            collect_shell_command_surfaces(&script, out, depth + 1);
        } else if SHELL_NAMES.contains(&base)
            && let Some(script) = extract_shell_c_script(argv, idx)
        {
            collect_shell_command_surfaces(script, out, depth + 1);
        }
    }
}

/// Derives unquoted, line-continuation-folded `argv.join(" ")` command surfaces
/// from `cmd`, including bounded unwrapping of `sh`/`bash`/`zsh` `-c` and `eval`
/// payloads, command wrappers (`env`, `sudo`, `timeout`, etc.), and subshells.
pub fn extract_shell_command_surfaces(cmd: &str) -> Vec<String> {
    let mut surfaces = Vec::new();
    collect_shell_command_surfaces(cmd, &mut surfaces, 0);
    surfaces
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
/// Preserves the tracked branch on file-restore invocations such as
/// `git checkout HEAD -- <pathspec>`.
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
            if matches!(
                arg,
                "-c" | "-C" | "--create" | "--force-create" | "--orphan"
            ) {
                state.branch = normalize_ref_to_branch(rest.get(i + 1).map(String::as_str));
                return;
            }
            if let Some(name) = arg
                .strip_prefix("--create=")
                .or_else(|| arg.strip_prefix("--force-create="))
                .or_else(|| arg.strip_prefix("--orphan="))
            {
                state.branch = normalize_ref_to_branch(Some(name));
                return;
            }
            if let Some(name) = arg
                .strip_prefix("-c")
                .or_else(|| arg.strip_prefix("-C"))
                .filter(|s| !s.is_empty())
            {
                state.branch = normalize_ref_to_branch(Some(name));
                return;
            }
            if arg == "--conflict" {
                i += 2;
                continue;
            }
            if arg.starts_with('-') {
                i += 1;
                continue;
            }
            if arg != "-" && arg != "HEAD" && arg != "@" {
                state.branch = normalize_ref_to_branch(Some(arg));
            }
            return;
        }
        return;
    }

    if sub == "checkout" {
        let dash_idx = rest.iter().position(|a| a == "--");
        if let Some(idx) = dash_idx
            && (idx == 0 || idx + 1 < rest.len())
        {
            return;
        }
        let pre_dash = match dash_idx {
            Some(idx) => &rest[..idx],
            None => rest,
        };
        if pre_dash.iter().any(|a| {
            matches!(a.as_str(), "-p" | "--patch" | "--ours" | "--theirs")
                || a == "--pathspec-from-file"
                || a.starts_with("--pathspec-from-file=")
        }) {
            return;
        }
        let mut i = 0;
        while i < pre_dash.len() {
            let arg = pre_dash[i].as_str();
            if arg == "--detach" {
                state.branch = None;
                return;
            }
            if matches!(arg, "-b" | "-B" | "--orphan") {
                state.branch = normalize_ref_to_branch(pre_dash.get(i + 1).map(String::as_str));
                return;
            }
            if let Some(name) = arg.strip_prefix("--orphan=") {
                state.branch = normalize_ref_to_branch(Some(name));
                return;
            }
            if let Some(name) = arg
                .strip_prefix("-b")
                .or_else(|| arg.strip_prefix("-B"))
                .filter(|s| !s.is_empty())
            {
                state.branch = normalize_ref_to_branch(Some(name));
                return;
            }
            if matches!(
                arg,
                "--conflict" | "-U" | "--unified" | "--inter-hunk-context"
            ) {
                i += 2;
                continue;
            }
            if arg.starts_with('-') {
                i += 1;
                continue;
            }
            if arg != "-" && arg != "HEAD" && arg != "@" {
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
    let mut configured_push_default_mirror = false;
    let mut configured_push_default_matching = false;
    let mut configured_remote_mirror: BTreeMap<String, bool> = BTreeMap::new();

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

        if let Some(pair) = cfg_pair {
            if let Some((raw_key, raw_val)) = pair.split_once('=') {
                let cfg_key = raw_key.trim().to_ascii_lowercase();
                let cfg_val = raw_val.trim();
                if !cfg_key.is_empty() {
                    if is_remote_push_config_key(&cfg_key) && !cfg_val.is_empty() {
                        configured_push_specs.push(cfg_val.to_string());
                    } else if cfg_key == "push.default" {
                        configured_push_default_mirror = cfg_val.eq_ignore_ascii_case("mirror");
                        configured_push_default_matching = cfg_val.eq_ignore_ascii_case("matching");
                    } else if is_remote_mirror_config_key(&cfg_key) {
                        configured_remote_mirror.insert(cfg_key, is_git_config_truthy(cfg_val));
                    }
                }
            } else {
                let cfg_key = pair.trim().to_ascii_lowercase();
                if is_remote_mirror_config_key(&cfg_key) {
                    configured_remote_mirror.insert(cfg_key, true);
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

    if configured_push_default_mirror {
        return Some("Riff safety guard: 'git -c push.default=mirror push' is blocked.".into());
    }
    if let Some((key, _)) = configured_remote_mirror
        .iter()
        .find(|(_, enabled)| **enabled)
    {
        return Some(format!(
            "Riff safety guard: 'git -c {key}=true push' is blocked (mirror push can overwrite or delete protected branches)."
        ));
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
        if configured_push_default_matching {
            return Some(
                "Riff safety guard: 'git -c push.default=matching push' is blocked because it may push protected branches main/master; push an explicit feature branch instead."
                    .into(),
            );
        }
        if let Some(ref branch) = state.branch {
            if has_dynamic_shell_expansion(branch) {
                return Some(format!(
                    "Riff safety guard: push from dynamic/unresolvable branch ('{branch}') is blocked; push an explicit literal feature branch instead."
                ));
            }
            if is_protected_branch(branch) {
                return Some(format!(
                    "Riff safety guard: direct push while checked out on protected branch '{branch}' is blocked; switch to and push a feature branch instead."
                ));
            }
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
        if spec == ":" {
            return Some(
                "Riff safety guard: matching push refspec (':') is blocked because it may push protected branches main/master; push an explicit feature branch instead."
                    .into(),
            );
        }
        let dst = extract_push_destination(spec);
        if has_dynamic_shell_expansion(dst) {
            return Some(format!(
                "Riff safety guard: dynamic push target refspec ('{spec}') is blocked; pass an explicit, statically verifiable target branch name instead."
            ));
        }
        if dst.contains('*') && wildcard_matches_protected_branch(dst) {
            return Some(format!(
                "Riff safety guard: wildcard push refspec ('{spec}') is blocked because it may overwrite protected branches main/master; push an explicit feature branch instead."
            ));
        }
        let is_colon_delete = spec.starts_with(':') && spec.len() > 1;
        if let Some(branch) = extract_push_target_branch(spec, state.branch.as_deref()) {
            if has_dynamic_shell_expansion(&branch) {
                return Some(format!(
                    "Riff safety guard: dynamic push target ('{spec}' -> '{branch}') is blocked; push an explicit literal feature branch instead."
                ));
            }
            if is_protected_branch(&branch) {
                return Some(if has_delete_flag || is_colon_delete {
                    format!("Riff safety guard: deleting protected branch '{branch}' is blocked.")
                } else {
                    format!(
                        "Riff safety guard: direct push to protected branch '{branch}' is blocked; push a feature branch instead."
                    )
                });
            }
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

/// Strictly conservative classifier for shell commands that are unambiguously
/// read-only. Any redirection, command chaining, subshell, env assignment,
/// quoting/escape bypass, or unrecognized binary returns `false` so callers
/// treat it as potentially mutating.
pub fn is_read_only_shell_command(cmd: &str) -> bool {
    is_readonly_shell_command_impl(cmd)
}

/// Strict read-only security boundary for the Autonomy Governor's emergency
/// `kill_switch = true` mode. Tokenizes pipeline segments with full quote and
/// escape stripping, refuses ANY leading `VAR=...` environment assignment
/// (`GIT_EXTERNAL_DIFF=`, `LD_PRELOAD=`, etc.), refuses command-executing or
/// file-writing flags (`find -exec`/`-delete`, `git diff --output`, `git grep
/// -O`/`--open-files-in-pager`, `rg --pre`/`--pre-glob`, `sort -o*`/
/// `--compress-program`, `bat --pager`, `tree -o*`, `fd -x`/`-X`/`--exec*`),
/// and restricts `riff` strictly to non-mutating subcommands (`doctor`,
/// `version`/`--version`/`-V`/`--help`/`-h`, `policy status`, `verify
/// status|bundle`, `insights` without `export`/`--out`, `web` without
/// `--save`/`-o`/`--out`).
pub fn is_kill_switch_safe_read_only_command(cmd: &str) -> bool {
    is_readonly_shell_command_impl(cmd)
}

fn is_readonly_shell_command_impl(cmd: &str) -> bool {
    let Some(segments) = parse_readonly_pipeline_segments(cmd) else {
        return false;
    };
    segments
        .iter()
        .all(|tokens| is_readonly_tokenized_segment(tokens))
}

fn parse_readonly_pipeline_segments(cmd: &str) -> Option<Vec<Vec<String>>> {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return Some(Vec::new());
    }
    if trimmed.contains('>')
        || trimmed.contains('<')
        || trimmed.contains('`')
        || trimmed.contains("$(")
        || trimmed.contains(';')
        || trimmed.contains('&')
        || trimmed.contains('\n')
        || trimmed.contains('\r')
    {
        return None;
    }

    let raw_segments = split_unquoted_pipes(trimmed)?;
    if raw_segments.is_empty() {
        return None;
    }

    let mut parsed_segments = Vec::with_capacity(raw_segments.len());
    for seg in raw_segments {
        let mut cmds = tokenize_shell_commands(&seg);
        if cmds.len() != 1 || cmds[0].is_empty() {
            return None;
        }
        parsed_segments.push(cmds.remove(0));
    }
    Some(parsed_segments)
}

fn split_unquoted_pipes(input: &str) -> Option<Vec<String>> {
    let chars: Vec<char> = input.chars().collect();
    let mut segments = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;

    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if escaped {
            current.push(ch);
            escaped = false;
            i += 1;
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            }
            current.push(ch);
            i += 1;
            continue;
        }
        if in_double {
            if ch == '\\' {
                current.push(ch);
                escaped = true;
                i += 1;
                continue;
            }
            if ch == '"' {
                in_double = false;
            }
            current.push(ch);
            i += 1;
            continue;
        }
        // Unquoted context: refuse ANSI-C `$'...'` escapes (could smuggle hex/octal
        // flag encodings like `$'\x2ddelete'`) and unquoted subshell parens `(`/`)`.
        if ch == '$' && chars.get(i + 1) == Some(&'\'') {
            return None;
        }
        if ch == '\\' {
            current.push(ch);
            escaped = true;
            i += 1;
            continue;
        }
        if ch == '\'' {
            in_single = true;
            current.push(ch);
            i += 1;
            continue;
        }
        if ch == '"' {
            in_double = true;
            current.push(ch);
            i += 1;
            continue;
        }
        if ch == '(' || ch == ')' {
            return None;
        }
        if ch == '|' {
            let trimmed = current.trim();
            if trimmed.is_empty() {
                return None;
            }
            segments.push(trimmed.to_string());
            current.clear();
            i += 1;
            continue;
        }
        current.push(ch);
        i += 1;
    }

    if in_single || in_double || escaped {
        return None;
    }
    let trimmed = current.trim();
    if trimmed.is_empty() {
        return None;
    }
    segments.push(trimmed.to_string());
    Some(segments)
}

fn is_readonly_tokenized_segment(tokens: &[String]) -> bool {
    let Some(first) = tokens.first() else {
        return false;
    };
    // Refuse ANY leading `VAR=...` environment assignment (`GIT_EXTERNAL_DIFF=`,
    // `LD_PRELOAD=`, `PAGER=`, `RIPGREP_CONFIG_PATH=`, etc.).
    if is_env_assignment(first) {
        return false;
    }
    let bin = first.as_str();
    let args = &tokens[1..];

    match bin {
        "git" => is_readonly_git_command(args),
        "riff" => is_readonly_riff_command(args),
        "env" => args.is_empty(),
        "rg" => !has_rg_unsafe_flag(args),
        "tree" => !has_tree_unsafe_flag(args),
        "sort" => !has_sort_unsafe_flag(args),
        "find" => !args.iter().any(|arg| {
            matches!(
                arg.as_str(),
                "-delete"
                    | "-exec"
                    | "-execdir"
                    | "-ok"
                    | "-okdir"
                    | "-fprint"
                    | "-fprint0"
                    | "-fprintf"
                    | "-fls"
            )
        }),
        "fd" => !has_fd_unsafe_flag(args),
        "bat" => !args
            .iter()
            .take_while(|a| a.as_str() != "--")
            .any(|a| a == "--pager" || a.starts_with("--pager=")),
        "date" => !args
            .iter()
            .take_while(|a| a.as_str() != "--")
            .any(|a| a == "-s" || a.starts_with("-s") || a == "--set" || a.starts_with("--set=")),
        "grep" | "egrep" | "fgrep" | "ls" | "ll" | "la" | "cat" | "head" | "tail" | "wc"
        | "pwd" | "which" | "type" | "file" | "stat" | "readlink" | "realpath" | "basename"
        | "dirname" | "echo" | "printf" | "true" | "false" | "test" | "[" | "cut" | "tr" | "nl"
        | "du" | "df" | "free" | "uname" | "whoami" | "id" | "printenv" | "ps" | "pgrep" => true,
        _ => false,
    }
}

fn has_rg_unsafe_flag(args: &[String]) -> bool {
    for arg in args {
        let a = arg.as_str();
        if a == "--" {
            break;
        }
        if a == "--pre"
            || a.starts_with("--pre=")
            || a == "--pre-glob"
            || a.starts_with("--pre-glob=")
        {
            return true;
        }
    }
    false
}

fn has_tree_unsafe_flag(args: &[String]) -> bool {
    for arg in args {
        let a = arg.as_str();
        if a == "--" {
            break;
        }
        if a == "-o" || a.starts_with("-o") || a == "--output" || a.starts_with("--output=") {
            return true;
        }
        if a.starts_with('-') && !a.starts_with("--") && a.len() > 1 {
            for ch in a[1..].chars() {
                if ch == 'o' {
                    return true;
                }
                if matches!(ch, 'L' | 'P' | 'I' | 'T' | 'H') {
                    break;
                }
            }
        }
    }
    false
}

fn has_sort_unsafe_flag(args: &[String]) -> bool {
    for arg in args {
        let a = arg.as_str();
        if a == "--" {
            break;
        }
        if a == "-o"
            || a.starts_with("-o")
            || a == "--output"
            || a.starts_with("--output=")
            || a == "--compress-program"
            || a.starts_with("--compress-program=")
        {
            return true;
        }
        if a.starts_with('-') && !a.starts_with("--") && a.len() > 1 {
            for ch in a[1..].chars() {
                if ch == 'o' {
                    return true;
                }
                if matches!(ch, 'k' | 't' | 'T' | 'S') {
                    break;
                }
            }
        }
    }
    false
}

fn has_fd_unsafe_flag(args: &[String]) -> bool {
    for arg in args {
        let a = arg.as_str();
        if a == "--" {
            break;
        }
        if a == "-x"
            || a == "-X"
            || a == "--exec"
            || a.starts_with("--exec=")
            || a == "--exec-batch"
            || a.starts_with("--exec-batch=")
        {
            return true;
        }
        if a.starts_with('-') && !a.starts_with("--") && a.len() > 1 {
            for ch in a[1..].chars() {
                if ch == 'x' || ch == 'X' {
                    return true;
                }
                if matches!(ch, 'd' | 't' | 'e' | 'E' | 'c' | 'j' | 'S' | 'o') {
                    break;
                }
            }
        }
    }
    false
}

fn is_readonly_git_command(args: &[String]) -> bool {
    let mut i = 0;
    while i < args.len() && args[i].starts_with('-') {
        let arg = args[i].as_str();
        if arg == "--" {
            return false;
        }
        if arg == "-c"
            || arg.starts_with("-c")
            || arg == "--config-env"
            || arg.starts_with("--config-env=")
            || arg == "--exec-path"
            || arg.starts_with("--exec-path=")
        {
            return false;
        }
        if matches!(
            arg,
            "-C" | "--git-dir" | "--work-tree" | "--namespace" | "--super-prefix"
        ) {
            i += 2;
        } else {
            i += 1;
        }
    }
    let Some(sub) = args.get(i).map(String::as_str) else {
        return false;
    };
    if !matches!(
        sub,
        "status"
            | "diff"
            | "log"
            | "show"
            | "rev-parse"
            | "ls-files"
            | "blame"
            | "describe"
            | "shortlog"
            | "grep"
            | "cat-file"
            | "merge-base"
    ) {
        return false;
    }
    for arg in &args[i + 1..] {
        let a = arg.as_str();
        if a == "--" {
            break;
        }
        if a == "-o" || a == "--output" || a.starts_with("--output=") || a == "--ext-diff" {
            return false;
        }
        if sub == "grep" {
            if a == "-O"
                || a.starts_with("-O")
                || a == "--open-files-in-pager"
                || a.starts_with("--open-files-in-pager=")
            {
                return false;
            }
            if a.starts_with('-') && !a.starts_with("--") && a.len() > 1 {
                for ch in a[1..].chars() {
                    if ch == 'O' {
                        return false;
                    }
                    if matches!(ch, 'e' | 'f' | 'm' | 'A' | 'B' | 'C') {
                        break;
                    }
                }
            }
        }
    }
    true
}

fn has_riff_out_flag(args: &[String]) -> bool {
    args.iter()
        .any(|a| a == "--out" || a.starts_with("--out=") || a == "-o" || a.starts_with("-o"))
}

fn is_readonly_riff_command(args: &[String]) -> bool {
    let Some(sub) = args.first().map(String::as_str) else {
        return true;
    };
    let rest = &args[1..];
    match sub {
        "doctor" | "version" | "--version" | "-V" | "--help" | "-h" => true,
        "policy" => matches!(
            rest.first().map(String::as_str),
            Some("status" | "--help" | "-h")
        ),
        "verify" => {
            matches!(
                rest.first().map(String::as_str),
                Some("status" | "bundle" | "--help" | "-h")
            ) && !has_riff_out_flag(rest)
        }
        "contract" => matches!(rest.first().map(String::as_str), Some("--help" | "-h")),
        "insights" => !rest.iter().any(|a| a == "export") && !has_riff_out_flag(rest),
        "web" => {
            !matches!(rest.first().map(String::as_str), Some("reset"))
                && !rest
                    .iter()
                    .any(|a| a == "--save" || a.starts_with("--save="))
                && !has_riff_out_flag(rest)
        }
        _ => false,
    }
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

    #[test]
    fn handles_heredocs_without_quote_bypass_or_false_blocks() {
        // Bypass prevented: apostrophe inside quoted heredoc must NOT swallow following unsafe commands.
        for cmd in [
            "git commit -m \"$(cat <<'EOF'\nFix user's session timeout\nEOF\n)\" && git push --force origin feat/x",
            "cat <<'EOF' > NOTES.md\nDon't forget\nEOF\ngit commit --no-verify -m \"wip\"",
            "git commit -m \"$(cat <<'EOF'\nFix \"broken quote\nEOF\n)\" && git \\\n  push --force origin feat/x",
            "cat <<-EOF\n\tDon't forget\n\tEOF\ngit commit --no-verify -m \"wip\"",
            // Unquoted heredoc still scans unescaped command substitutions.
            "cat <<EOF > NOTES.md\nDon't forget $(git push --force origin feat/x)\nEOF",
            "cat <<EOF > NOTES.md\nHello `git push --force origin feat/x`\nEOF",
            "cat <<EOF > NOTES.md\nHello $(git \\\n  push --force origin feat/x)\nEOF",
            // Here-string `<<<` stays single-word and still inspects command substitutions.
            "cat <<< \"$(git push --force origin feat/x)\"",
        ] {
            let reason = inspect_git_command(cmd, Some("feat/x"));
            assert!(reason.is_some(), "expected denial for `{cmd}`");
        }

        // False block prevented: prose inside heredoc mentioning forbidden commands is ALLOWED.
        for cmd in [
            "git commit -m \"$(cat <<'EOF'\nNever run:\ngit push --force origin main\nEOF\n)\"",
            "cat <<'EOF' > docs/CONTRIBUTING.md\nNever run:\ngit push --force\nEOF",
            "cat <<'EOF' > docs/CONTRIBUTING.md\nExample: $(git push --force origin main)\nEOF",
            "cat <<EOF > docs/CONTRIBUTING.md\nNever run:\ngit push --force origin main\nEOF",
            "cat <<EOF > docs/CONTRIBUTING.md\nEscaped: \\$(git push --force) and \\`git push -f\\`\nEOF",
            "cat <<< 'git push --force origin main'",
        ] {
            let reason = inspect_git_command(cmd, Some("main"));
            assert!(
                reason.is_none(),
                "expected allow for `{cmd}`, got {reason:?}"
            );
        }
    }

    #[test]
    fn blocks_remote_mirror_config_and_wildcard_or_matching_push_refspecs() {
        for cmd in [
            "git -c remote.origin.mirror=true push origin",
            "git -c remote.origin.mirror=1 push origin",
            "git -c remote.upstream.mirror=yes push upstream",
            "git -c remote.origin.mirror push origin",
            "git push origin refs/heads/*:refs/heads/*",
            "git push origin 'refs/heads/*'",
            "git push origin 'refs/*:refs/*'",
            "git push origin '*:*'",
            "git push origin 'refs/heads/m*:refs/heads/m*'",
            "git push origin :",
            "git -c remote.origin.push=refs/heads/*:refs/heads/* push origin",
            "git -c remote.origin.push=: push origin",
        ] {
            let reason = inspect_git_command(cmd, Some("feat/x"));
            assert!(reason.is_some(), "expected denial for `{cmd}`");
        }

        // Benign non-mirror config and non-protected wildcard refspecs are allowed.
        for cmd in [
            "git -c remote.origin.mirror=false push origin feat/x",
            "git -c remote.origin.mirror=0 push origin feat/x",
            "git -c remote.origin.mirror=true status",
            "git push origin 'refs/heads/feat/*:refs/heads/feat/*'",
            "git push origin 'refs/tags/*:refs/tags/*'",
        ] {
            let reason = inspect_git_command(cmd, Some("feat/x"));
            assert!(
                reason.is_none(),
                "expected allow for `{cmd}`, got {reason:?}"
            );
        }
    }

    #[test]
    fn preserves_tracked_branch_across_checkout_file_restore_with_treeish() {
        for cmd in [
            "git switch main && git checkout HEAD -- README.md && git push origin HEAD",
            "git checkout HEAD -- README.md && git push origin HEAD",
            "git checkout feat/x -- README.md && git push origin HEAD",
            "git checkout -f origin/main -- src/lib.rs && git push",
        ] {
            let reason = inspect_git_command(cmd, Some("main"));
            assert!(reason.is_some(), "expected denial for `{cmd}`");
        }

        // Switching to a feature branch without `-- <pathspec>` still updates tracked branch.
        assert!(
            inspect_git_command("git checkout feat/x && git push origin HEAD", Some("main"))
                .is_none()
        );
    }

    #[test]
    fn blocks_dynamic_push_target_refspecs_while_allowing_dynamic_source_to_static_feature() {
        for cmd in [
            "branch=main; git push origin HEAD:\"$branch\"",
            "branch=main; git push origin HEAD:$branch",
            "branch=main; git push origin HEAD:\"${branch}\"",
            "branch=main; git push origin \"$branch\"",
            "branch=main; git push origin :\"$branch\"",
            "branch=main; git push origin --delete \"$branch\"",
            "git push origin HEAD:$(echo main)",
            "git push origin \"HEAD:$(echo main)\"",
            "git push origin HEAD:`echo main`",
            "git push origin \"refs/heads/$branch\"",
            "git push origin \"$branch:\"",
        ] {
            let reason = inspect_git_command(cmd, Some("feat/x"));
            assert!(reason.is_some(), "expected denial for `{cmd}`");
        }

        // Dynamic source pushing to an explicit, statically verifiable feature branch is allowed.
        for cmd in [
            "git push origin \"$sha\":feat/x",
            "git push origin \"$(git rev-parse HEAD):feat/x\"",
            "git push origin \"$(git rev-parse HEAD):refs/tags/v1.0.0\"",
        ] {
            let reason = inspect_git_command(cmd, Some("main"));
            assert!(
                reason.is_none(),
                "expected allow for `{cmd}`, got {reason:?}"
            );
        }
    }

    #[test]
    fn blocks_dynamic_tracked_branch_and_attached_switch_checkout_flags() {
        for cmd in [
            "branch=main; git switch \"$branch\" && git push origin HEAD",
            "git switch \"$branch\" && git push",
            "git switch \"$(echo main)\" && git push",
            "git switch \"$(echo main)\" && git push origin HEAD",
            "git switch --force-create=main && git push origin HEAD",
            "git switch --create=main && git push origin HEAD",
            "git switch --orphan=main && git push origin HEAD",
            "git switch -Cmain && git push origin HEAD",
            "git switch -cmain && git push origin HEAD",
            "git checkout -bmain && git push origin HEAD",
            "git checkout -Bmain && git push origin HEAD",
            "git checkout --orphan=main && git push origin HEAD",
        ] {
            let reason = inspect_git_command(cmd, Some("feat/x"));
            assert!(reason.is_some(), "expected denial for `{cmd}`");
        }

        // Switching to a dynamic branch then pushing to an explicit static feature branch is allowed.
        assert!(
            inspect_git_command(
                "git switch \"$branch\" && git push origin HEAD:feat/x",
                Some("main")
            )
            .is_none()
        );
        // Attached create flags targeting a feature branch are allowed.
        for cmd in [
            "git switch --force-create=feat/new && git push origin HEAD",
            "git switch -Cfeat/new && git push origin HEAD",
            "git checkout -bfeat/new && git push origin HEAD",
        ] {
            let reason = inspect_git_command(cmd, Some("main"));
            assert!(
                reason.is_none(),
                "expected allow for `{cmd}`, got {reason:?}"
            );
        }
    }

    #[test]
    fn shared_cross_host_shell_guard_vectors_pass() {
        #[derive(serde::Deserialize)]
        struct VectorSuite {
            git_guard_cases: Vec<GitGuardVector>,
            read_only_shell_cases: Vec<ReadOnlyVector>,
            kill_switch_cases: Vec<KillSwitchVector>,
        }

        #[derive(serde::Deserialize)]
        struct GitGuardVector {
            label: String,
            cmd: String,
            current_branch: Option<String>,
            expect_blocked: bool,
        }

        #[derive(serde::Deserialize)]
        struct ReadOnlyVector {
            label: String,
            cmd: String,
            expect_read_only: bool,
        }

        #[derive(serde::Deserialize)]
        struct KillSwitchVector {
            label: String,
            cmd: String,
            expect_allowed: bool,
        }

        let fixture_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/shell_guard_vectors.json");
        let raw = std::fs::read_to_string(&fixture_path)
            .unwrap_or_else(|e| panic!("cannot read {}: {e}", fixture_path.display()));
        let suite: VectorSuite = serde_json::from_str(&raw)
            .unwrap_or_else(|e| panic!("invalid JSON in {}: {e}", fixture_path.display()));

        assert!(
            suite.git_guard_cases.len() >= 24,
            "expected >=24 git_guard_cases, got {}",
            suite.git_guard_cases.len()
        );
        assert!(
            suite.read_only_shell_cases.len() >= 12,
            "expected >=12 read_only_shell_cases, got {}",
            suite.read_only_shell_cases.len()
        );
        assert!(
            suite.kill_switch_cases.len() >= 20,
            "expected >=20 kill_switch_cases, got {}",
            suite.kill_switch_cases.len()
        );

        for case in &suite.git_guard_cases {
            let reason = inspect_git_command(&case.cmd, case.current_branch.as_deref());
            let actual_blocked = reason.is_some();
            assert_eq!(
                actual_blocked, case.expect_blocked,
                "git_guard_case `{}` failed for cmd=`{}` branch={:?}: reason={reason:?}",
                case.label, case.cmd, case.current_branch
            );
        }

        for case in &suite.read_only_shell_cases {
            let actual = is_read_only_shell_command(&case.cmd);
            assert_eq!(
                actual, case.expect_read_only,
                "read_only_shell_case `{}` failed for cmd=`{}`",
                case.label, case.cmd
            );
        }

        for case in &suite.kill_switch_cases {
            let actual = is_kill_switch_safe_read_only_command(&case.cmd);
            assert_eq!(
                actual, case.expect_allowed,
                "kill_switch_case `{}` failed for cmd=`{}`",
                case.label, case.cmd
            );
        }
    }
}
