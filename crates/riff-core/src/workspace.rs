//! Workspace content digest, Git diff inspection, glob matching, risk-tier
//! classification, and diff-level anti-test-weakening checks.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Prefixes excluded from `workspace_digest` so writing verification evidence,
/// ephemeral task contracts, or build caches never invalidates the receipt just written.
const EXCLUDED_PREFIXES: &[&str] = &[
    ".riff/evidence/",
    ".riff/tmp/",
    ".git/",
    ".workspace/",
    "target/",
    "node_modules/",
    ".pytest_cache/",
    "__pycache__/",
    ".venv/",
];

pub fn is_excluded_rel_path(rel: &str) -> bool {
    let normalized = rel.trim_start_matches("./").replace('\\', "/");
    if normalized == ".riff/evidence"
        || normalized == ".riff/tmp"
        || normalized == ".riff/task-contract.toml"
        || normalized == ".git"
        || normalized == ".workspace"
        || normalized == "target"
        || normalized == "node_modules"
        || normalized == ".pytest_cache"
        || normalized == "__pycache__"
        || normalized == ".venv"
    {
        return true;
    }
    if EXCLUDED_PREFIXES
        .iter()
        .any(|prefix| normalized.starts_with(prefix))
    {
        return true;
    }
    normalized.contains("/__pycache__/") || normalized.ends_with("/__pycache__")
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceSnapshot {
    pub root: PathBuf,
    pub is_git: bool,
    pub git_head: Option<String>,
    pub git_tree: Option<String>,
    pub digest: String,
    /// Every non-excluded changed or untracked path relative to `root`.
    pub changed_paths: Vec<String>,
    /// Untracked non-ignored paths (`??`).
    pub untracked_paths: Vec<String>,
    /// Tracked paths carrying unstaged worktree edits (`Y != ' '` in porcelain).
    pub unstaged_tracked_paths: Vec<String>,
    /// Paths carrying both staged and unstaged changes (`MM`, `AM`, etc.).
    pub partially_staged_paths: Vec<String>,
}

/// Resolves the canonical Git worktree root containing `start`, or `start`
/// itself when outside Git.
pub fn resolve_workspace_root(start: &Path) -> PathBuf {
    let canonical_start = std::fs::canonicalize(start).unwrap_or_else(|_| start.to_path_buf());
    // Walk up from `start`: stop at the nearest directory owning `.riff/` or `.git`
    // so nested monorepo subprojects and non-git directories inside an outer repo
    // never escape to an unrelated ancestor Git root.
    let mut cursor: Option<&Path> = Some(canonical_start.as_path());
    while let Some(dir) = cursor {
        if dir.join(".riff").is_dir() || dir.join(".git").exists() {
            return dir.to_path_buf();
        }
        cursor = dir.parent();
    }
    if let Ok(out) = git_cmd(&canonical_start, &["rev-parse", "--show-toplevel"])
        && out.status.success()
    {
        let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !text.is_empty() {
            let p = PathBuf::from(text);
            return std::fs::canonicalize(&p).unwrap_or(p);
        }
    }
    canonical_start
}

/// Resolves the `.git` metadata directory for a Git repository or linked worktree
/// containing `start`, returning `None` for non-git workspaces (including nested
/// gitignored directories such as `target/` or `.workspace/`).
pub fn resolve_git_dir(start: &Path) -> Option<PathBuf> {
    let root = resolve_workspace_root(start);
    let direct_dot_git = root.join(".git");
    if direct_dot_git.exists() {
        return parse_dot_git_entry(&root, &direct_dot_git);
    }

    // For a nested monorepo subproject owning `.riff/` without its own `.git`,
    // walk up only if the workspace is not gitignored by an enclosing repository.
    let mut cursor = root.parent();
    while let Some(dir) = cursor {
        let dot_git = dir.join(".git");
        if dot_git.exists() {
            if git_cmd(&root, &["check-ignore", "-q", "."])
                .ok()
                .is_some_and(|o| o.status.success())
            {
                return None;
            }
            return parse_dot_git_entry(dir, &dot_git);
        }
        cursor = dir.parent();
    }
    None
}

fn parse_dot_git_entry(repo_dir: &Path, dot_git: &Path) -> Option<PathBuf> {
    if dot_git.is_dir() {
        return Some(std::fs::canonicalize(dot_git).unwrap_or_else(|_| dot_git.to_path_buf()));
    }
    if dot_git.is_file() {
        let raw = std::fs::read_to_string(dot_git).ok()?;
        let line = raw
            .lines()
            .find_map(|l| l.trim().strip_prefix("gitdir:"))?
            .trim();
        if line.is_empty() {
            return None;
        }
        let target = Path::new(line);
        let joined = if target.is_absolute() {
            target.to_path_buf()
        } else {
            repo_dir.join(target)
        };
        return Some(std::fs::canonicalize(&joined).unwrap_or(joined));
    }
    None
}

/// Resolves Git's shared common directory (`commondir`) for `workspace_root`.
///
/// For a primary repository this is `<repo>/.git`. For a secondary linked worktree
/// (`.git` file pointing to `.../.git/worktrees/<name>` with `<gitdir>/commondir`),
/// this resolves to the shared `<repo>/.git` directory so sibling worktrees can
/// recognize they belong to the same repository. Returns `None` outside Git.
pub fn resolve_git_common_dir(workspace_root: &Path) -> Option<PathBuf> {
    let git_dir = resolve_git_dir(workspace_root)?;
    let commondir_file = git_dir.join("commondir");
    if commondir_file.is_file()
        && let Ok(raw) = std::fs::read_to_string(&commondir_file)
    {
        let rel = raw.trim();
        if !rel.is_empty() {
            let candidate = Path::new(rel);
            let resolved = if candidate.is_absolute() {
                candidate.to_path_buf()
            } else {
                git_dir.join(candidate)
            };
            return Some(std::fs::canonicalize(&resolved).unwrap_or(resolved));
        }
    }
    Some(git_dir)
}

/// Reads the current checked-out Git branch name directly from `<gitdir>/HEAD`
/// (`<0.1ms`, zero subprocesses). Returns `None` outside Git or on detached HEAD.
pub fn read_git_branch(start: &Path) -> Option<String> {
    let git_dir = resolve_git_dir(start)?;
    let head = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let trimmed = head.trim();
    let ref_target = trimmed.strip_prefix("ref:")?.trim();
    let branch = ref_target.strip_prefix("refs/heads/")?.trim();
    if branch.is_empty() {
        None
    } else {
        Some(branch.to_string())
    }
}

/// Validates that no path component of `rel_path` (neither intermediate directories
/// nor the leaf file, including dangling symlinks) under `root` is a symlink, and
/// that `rel_path` contains no `..` or absolute components.
pub fn ensure_no_symlink_components(root: &Path, rel_path: &Path) -> Result<PathBuf, String> {
    use std::path::Component;
    if rel_path.is_absolute() {
        return Err(format!(
            "refusing absolute path `{}` outside workspace `{}`",
            rel_path.display(),
            root.display()
        ));
    }
    let mut cursor = root.to_path_buf();
    for comp in rel_path.components() {
        match comp {
            Component::CurDir => continue,
            Component::Normal(seg) => {
                cursor.push(seg);
                match std::fs::symlink_metadata(&cursor) {
                    Ok(meta) if meta.file_type().is_symlink() => {
                        return Err(format!(
                            "refusing symlink path component `{}` inside workspace",
                            cursor.display()
                        ));
                    }
                    Ok(_) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => {
                        return Err(format!("cannot inspect `{}`: {e}", cursor.display()));
                    }
                }
            }
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "path `{}` cannot traverse outside workspace `{}`",
                    rel_path.display(),
                    root.display()
                ));
            }
        }
    }
    Ok(cursor)
}

/// Ensures an existing or candidate path resolves strictly inside `workspace_root`
/// (rejecting `..` traversal and symlinks that point outside `workspace_root`).
pub fn ensure_confined_path(workspace_root: &Path, candidate: &Path) -> Result<PathBuf, String> {
    let canon_root = std::fs::canonicalize(workspace_root)
        .map_err(|e| format!("cannot canonicalize workspace root: {e}"))?;
    let joined = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        canon_root.join(candidate)
    };
    if let Ok(canon_target) = std::fs::canonicalize(&joined) {
        if !canon_target.starts_with(&canon_root) {
            return Err(format!(
                "path `{}` escapes workspace root `{}`",
                candidate.display(),
                canon_root.display()
            ));
        }
        return Ok(canon_target);
    }
    // Target does not exist yet: canonicalize the deepest existing ancestor and
    // verify the remaining suffix has no parent-dir escapes or symlinks.
    let mut ancestor = joined.as_path();
    let mut suffix_parts = Vec::new();
    while !ancestor.exists() {
        let Some(name) = ancestor.file_name() else {
            return Err(format!(
                "path `{}` has no existing ancestor inside workspace",
                candidate.display()
            ));
        };
        if name == ".." {
            return Err(format!(
                "path `{}` escapes workspace root",
                candidate.display()
            ));
        }
        suffix_parts.push(name.to_os_string());
        ancestor = ancestor.parent().ok_or_else(|| {
            format!(
                "path `{}` escapes workspace root `{}`",
                candidate.display(),
                canon_root.display()
            )
        })?;
    }
    let canon_ancestor = std::fs::canonicalize(ancestor)
        .map_err(|e| format!("cannot canonicalize `{}`: {e}", ancestor.display()))?;
    if !canon_ancestor.starts_with(&canon_root) {
        return Err(format!(
            "path `{}` escapes workspace root `{}`",
            candidate.display(),
            canon_root.display()
        ));
    }
    let mut rebuilt = canon_ancestor;
    for part in suffix_parts.into_iter().rev() {
        rebuilt.push(part);
        if let Ok(meta) = std::fs::symlink_metadata(&rebuilt)
            && meta.file_type().is_symlink()
        {
            return Err(format!(
                "refusing symlink `{}` escaping workspace validation",
                rebuilt.display()
            ));
        }
    }
    Ok(rebuilt)
}

pub fn validate_git_ref(raw: &str) -> Result<&str, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("git base_ref cannot be empty".into());
    }
    if trimmed.starts_with('-') {
        return Err(format!(
            "invalid git base_ref `{trimmed}`: must not start with `-`"
        ));
    }
    if trimmed
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || c == '\0')
    {
        return Err(format!(
            "invalid git base_ref `{trimmed}`: must not contain whitespace or control characters"
        ));
    }
    Ok(trimmed)
}

fn git_cmd(cwd: &Path, args: &[&str]) -> std::io::Result<std::process::Output> {
    Command::new("git")
        .arg("--no-optional-locks")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .output()
}

/// Computes a fast, staging-invariant content digest (`ws-sha256:<hex>`).
///
/// Running `git add` after `riff verify` leaves `digest` unchanged because
/// file content/metadata—not raw `porcelain_status`—is hashed. Mutating a
/// single byte in any tracked or untracked non-ignored file immediately alters
/// `digest`.
pub fn compute_digest(start: &Path) -> Result<WorkspaceSnapshot, String> {
    let root = resolve_workspace_root(start);
    let git_toplevel = git_cmd(&root, &["rev-parse", "--show-toplevel"])
        .ok()
        .filter(|o| o.status.success())
        .map(|o| PathBuf::from(String::from_utf8_lossy(&o.stdout).trim()))
        .map(|p| std::fs::canonicalize(&p).unwrap_or(p));

    let Some(toplevel) = git_toplevel else {
        return compute_non_git_digest(root, false, None);
    };
    let Ok(sub_rel_path) = root.strip_prefix(&toplevel) else {
        return compute_non_git_digest(root, false, None);
    };
    let sub_prefix = {
        let s = sub_rel_path.to_string_lossy().replace('\\', "/");
        if s.is_empty() || s == "." {
            String::new()
        } else {
            format!("{}/", s.trim_matches('/'))
        }
    };

    // If a nested `.riff/` directory lives inside a gitignored path (such as
    // `target/` or `.workspace/`), treat it as an isolated non-git workspace
    // rather than an empty slice of the parent Git repository.
    if !sub_prefix.is_empty()
        && git_cmd(&root, &["check-ignore", "-q", "."])
            .ok()
            .is_some_and(|o| o.status.success())
    {
        return compute_non_git_digest(root, false, None);
    }

    let git_head = git_cmd(&root, &["rev-parse", "HEAD"])
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty());

    let tree_spec = if sub_prefix.is_empty() {
        "HEAD^{tree}".to_string()
    } else {
        format!("HEAD^{{tree}}:{}", sub_prefix.trim_end_matches('/'))
    };
    let git_tree = git_cmd(&root, &["rev-parse", "--verify", &tree_spec])
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            if !sub_prefix.is_empty() && git_head.is_some() {
                Some(format!("SUBPROJECT_UNTRACKED:{sub_prefix}"))
            } else {
                None
            }
        });

    let status_args: &[&str] = if sub_prefix.is_empty() {
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--no-renames",
        ]
    } else {
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--no-renames",
            "--",
            ".",
        ]
    };
    let status_out =
        git_cmd(&root, status_args).map_err(|e| format!("failed to run git status: {e}"))?;

    if !status_out.status.success() {
        return Err(format!(
            "git status failed: {}",
            String::from_utf8_lossy(&status_out.stderr).trim()
        ));
    }

    let mut changed_set = BTreeSet::new();
    let mut untracked_set = BTreeSet::new();
    let mut unstaged_tracked_set = BTreeSet::new();
    let mut partially_staged_set = BTreeSet::new();

    for record in status_out.stdout.split(|b| *b == 0) {
        if record.len() < 4 || record[2] != b' ' {
            continue;
        }
        let x = record[0] as char;
        let y = record[1] as char;
        let raw_rel = String::from_utf8_lossy(&record[3..]).replace('\\', "/");
        let rel = if sub_prefix.is_empty() {
            raw_rel
        } else if let Some(stripped) = raw_rel.strip_prefix(&sub_prefix) {
            stripped.to_string()
        } else {
            continue;
        };
        if rel.is_empty() || is_excluded_rel_path(&rel) {
            continue;
        }
        changed_set.insert(rel.clone());
        if x == '?' && y == '?' {
            untracked_set.insert(rel);
        } else {
            if y != ' ' && y != '?' && y != '!' {
                unstaged_tracked_set.insert(rel.clone());
            }
            if x != ' ' && x != '?' && x != '!' && y != ' ' && y != '?' && y != '!' {
                partially_staged_set.insert(rel);
            }
        }
    }

    // Unborn repository (no HEAD commit yet): walk non-excluded files on disk
    // while keeping git status classifications.
    let Some(tree_oid) = git_tree.clone() else {
        let mut snap = compute_non_git_digest(root, true, git_head)?;
        snap.changed_paths = changed_set.into_iter().collect();
        snap.untracked_paths = untracked_set.into_iter().collect();
        snap.unstaged_tracked_paths = unstaged_tracked_set.into_iter().collect();
        snap.partially_staged_paths = partially_staged_set.into_iter().collect();
        return Ok(snap);
    };

    let mut hasher = Sha256::new();
    hasher.update(b"riff-ws-v1\0git-tree\0");
    hasher.update(tree_oid.as_bytes());
    hasher.update(b"\0");

    for rel in &changed_set {
        hash_path_entry(&mut hasher, &root, rel)?;
    }

    let hex = hex_encode(&hasher.finalize());
    Ok(WorkspaceSnapshot {
        root,
        is_git: true,
        git_head,
        git_tree,
        digest: format!("ws-sha256:{hex}"),
        changed_paths: changed_set.into_iter().collect(),
        untracked_paths: untracked_set.into_iter().collect(),
        unstaged_tracked_paths: unstaged_tracked_set.into_iter().collect(),
        partially_staged_paths: partially_staged_set.into_iter().collect(),
    })
}

fn compute_non_git_digest(
    root: PathBuf,
    is_git: bool,
    git_head: Option<String>,
) -> Result<WorkspaceSnapshot, String> {
    let mut paths = BTreeSet::new();
    collect_walk_paths(&root, &root, &mut paths)?;
    let mut hasher = Sha256::new();
    hasher.update(b"riff-ws-v1\0walk\0");
    for rel in &paths {
        hash_path_entry(&mut hasher, &root, rel)?;
    }
    let hex = hex_encode(&hasher.finalize());
    Ok(WorkspaceSnapshot {
        root,
        is_git,
        git_head,
        git_tree: None,
        digest: format!("ws-sha256:{hex}"),
        changed_paths: paths.into_iter().collect(),
        untracked_paths: Vec::new(),
        unstaged_tracked_paths: Vec::new(),
        partially_staged_paths: Vec::new(),
    })
}

fn collect_walk_paths(
    root: &Path,
    current: &Path,
    out: &mut BTreeSet<String>,
) -> Result<(), String> {
    let entries = std::fs::read_dir(current)
        .map_err(|e| format!("cannot read {}: {e}", current.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| e.to_string())?;
        let path = entry.path();
        let rel = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        if is_excluded_rel_path(&rel) {
            continue;
        }
        let meta = std::fs::symlink_metadata(&path)
            .map_err(|e| format!("cannot stat {}: {e}", path.display()))?;
        if meta.file_type().is_symlink() || meta.file_type().is_file() {
            out.insert(rel);
        } else if meta.file_type().is_dir() {
            // Never recurse into nested `.git` directories; record them as gitlink markers.
            if path.join(".git").exists() {
                out.insert(rel);
            } else {
                collect_walk_paths(root, &path, out)?;
            }
        }
    }
    Ok(())
}

fn hash_path_entry(hasher: &mut Sha256, root: &Path, rel: &str) -> Result<(), String> {
    let full = root.join(rel);
    match std::fs::symlink_metadata(&full) {
        Ok(meta) if meta.file_type().is_symlink() => {
            let target = std::fs::read_link(&full)
                .map_err(|e| format!("cannot read symlink {}: {e}", full.display()))?;
            hasher.update(b"SYMLINK\0");
            hasher.update(rel.as_bytes());
            hasher.update(b"\0");
            hasher.update(target.to_string_lossy().as_bytes());
            hasher.update(b"\0");
        }
        Ok(meta) if meta.file_type().is_file() => {
            let bytes =
                std::fs::read(&full).map_err(|e| format!("cannot read {}: {e}", full.display()))?;
            let file_hash = Sha256::digest(&bytes);
            let exec = is_executable(&meta);
            hasher.update(b"FILE\0");
            hasher.update(rel.as_bytes());
            hasher.update(if exec { b"\x01\0" } else { b"\x00\0" });
            hasher.update(file_hash);
            hasher.update(b"\0");
        }
        Ok(meta) if meta.file_type().is_dir() => {
            let sub_head = git_cmd(&full, &["rev-parse", "HEAD"])
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .unwrap_or_else(|| "DIR".to_string());
            hasher.update(b"GITLINK\0");
            hasher.update(rel.as_bytes());
            hasher.update(b"\0");
            hasher.update(sub_head.as_bytes());
            hasher.update(b"\0");
        }
        Ok(_) => {
            hasher.update(b"SPECIAL\0");
            hasher.update(rel.as_bytes());
            hasher.update(b"\0");
        }
        Err(_) => {
            hasher.update(b"TOMBSTONE\0");
            hasher.update(rel.as_bytes());
            hasher.update(b"\0");
        }
    }
    Ok(())
}

#[cfg(unix)]
fn is_executable(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_executable(_meta: &std::fs::Metadata) -> bool {
    false
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex_encode(&Sha256::digest(bytes))
}

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Returns all changed (committed since `base_ref` + staged + unstaged + untracked)
/// non-excluded paths relative to `root`, plus unified diff text against `base_ref`.
pub fn diff_against_base(root: &Path, base_ref: &str) -> Result<(Vec<String>, String), String> {
    let valid_ref = validate_git_ref(base_ref)?;
    let snap = compute_digest(root)?;
    let mut paths: BTreeSet<String> = snap.changed_paths.into_iter().collect();

    if snap.is_git {
        let toplevel = git_cmd(&snap.root, &["rev-parse", "--show-toplevel"])
            .ok()
            .filter(|o| o.status.success())
            .map(|o| PathBuf::from(String::from_utf8_lossy(&o.stdout).trim()))
            .map(|p| std::fs::canonicalize(&p).unwrap_or(p));
        let sub_prefix = toplevel
            .as_deref()
            .and_then(|top| snap.root.strip_prefix(top).ok())
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .filter(|s| !s.is_empty() && s != ".")
            .map(|s| format!("{}/", s.trim_matches('/')))
            .unwrap_or_default();

        // Unborn repository (no commits yet) with default "HEAD" has no diff baseline.
        if snap.git_head.is_none() && valid_ref == "HEAD" {
            return Ok((paths.into_iter().collect(), String::new()));
        }

        let commit_spec = format!("{valid_ref}^{{commit}}");
        let rev_out = git_cmd(
            &snap.root,
            &["rev-parse", "--verify", "--end-of-options", &commit_spec],
        )
        .map_err(|e| format!("failed to run git rev-parse for `{valid_ref}`: {e}"))?;
        if !rev_out.status.success() {
            return Err(format!(
                "invalid or unknown git base_ref `{valid_ref}`: {}",
                String::from_utf8_lossy(&rev_out.stderr).trim()
            ));
        }
        let oid = String::from_utf8_lossy(&rev_out.stdout).trim().to_string();

        let names_out = git_cmd(
            &snap.root,
            &[
                "diff",
                "--name-only",
                "--no-renames",
                "--end-of-options",
                &oid,
                "--",
                ".",
            ],
        )
        .map_err(|e| format!("failed to run git diff --name-only: {e}"))?;
        if !names_out.status.success() {
            return Err(format!(
                "git diff --name-only failed for `{valid_ref}`: {}",
                String::from_utf8_lossy(&names_out.stderr).trim()
            ));
        }
        for line in String::from_utf8_lossy(&names_out.stdout).lines() {
            let raw_rel = line.trim().replace('\\', "/");
            let rel = if sub_prefix.is_empty() {
                raw_rel
            } else if let Some(stripped) = raw_rel.strip_prefix(&sub_prefix) {
                stripped.to_string()
            } else {
                continue;
            };
            if !rel.is_empty() && !is_excluded_rel_path(&rel) {
                paths.insert(rel);
            }
        }

        let diff_out = git_cmd(
            &snap.root,
            &[
                "diff",
                "--no-renames",
                "--unified=0",
                "--end-of-options",
                &oid,
                "--",
                ".",
            ],
        )
        .map_err(|e| format!("failed to run git diff: {e}"))?;
        if !diff_out.status.success() {
            return Err(format!(
                "git diff failed for `{valid_ref}`: {}",
                String::from_utf8_lossy(&diff_out.stderr).trim()
            ));
        }
        let raw_diff = String::from_utf8_lossy(&diff_out.stdout).into_owned();
        let diff_text = if sub_prefix.is_empty() {
            raw_diff
        } else {
            raw_diff
                .lines()
                .map(|line| {
                    if let Some(rest) = line.strip_prefix(&format!("--- a/{sub_prefix}")) {
                        format!("--- a/{rest}")
                    } else if let Some(rest) = line.strip_prefix(&format!("+++ b/{sub_prefix}")) {
                        format!("+++ b/{rest}")
                    } else {
                        line.to_string()
                    }
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        return Ok((paths.into_iter().collect(), diff_text));
    }

    Ok((paths.into_iter().collect(), String::new()))
}

// ════════════════════════════════════════════════════════════
// Glob matching (supports `*`, `**`, `?`, `/` path separators)
// ════════════════════════════════════════════════════════════

pub fn glob_matches(pattern: &str, path: &str) -> bool {
    let pat = pattern.trim_start_matches("./").replace('\\', "/");
    let candidate = path.trim_start_matches("./").replace('\\', "/");
    let mut regex_src = String::from("^");
    let chars: Vec<char> = pat.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '*' && i + 1 < chars.len() && chars[i + 1] == '*' {
            if i + 2 < chars.len() && chars[i + 2] == '/' {
                regex_src.push_str("(?:.*/)?");
                i += 3;
            } else {
                regex_src.push_str(".*");
                i += 2;
            }
        } else if chars[i] == '*' {
            regex_src.push_str("[^/]*");
            i += 1;
        } else if chars[i] == '?' {
            regex_src.push_str("[^/]");
            i += 1;
        } else {
            regex_src.push_str(&regex::escape(&chars[i].to_string()));
            i += 1;
        }
    }
    regex_src.push('$');
    Regex::new(&regex_src).is_ok_and(|re| re.is_match(&candidate))
}

// ════════════════════════════════════════════════════════════
// Anti-test-weakening diff scanner
// ════════════════════════════════════════════════════════════

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WeakeningFinding {
    pub file: String,
    pub kind: String,
    pub detail: String,
}

pub fn is_test_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase().replace('\\', "/");
    lower.starts_with("tests/")
        || lower.starts_with("test/")
        || lower.starts_with("__tests__/")
        || lower.contains("/tests/")
        || lower.contains("/test/")
        || lower.contains("/__tests__/")
        || lower.ends_with("_test.rs")
        || lower.ends_with("_test.go")
        || lower.ends_with("_test.py")
        || lower.contains("/test_")
        || lower.starts_with("test_")
        || lower.ends_with(".test.ts")
        || lower.ends_with(".test.tsx")
        || lower.ends_with(".test.js")
        || lower.ends_with(".spec.ts")
        || lower.ends_with(".spec.js")
}

/// Scans a unified diff for added skip/ignore annotations and net assertion
/// deletions across test files.
///
/// Skip/ignore annotations are reported per file immediately. Assertion count
/// reductions are evaluated as a net total across all test files in the diff so
/// moving or splitting tests between files does not trigger false positives;
/// when the net assertion count across the diff drops, each test file with a
/// net removal is reported.
pub fn scan_diff_for_test_weakening(diff_text: &str) -> Vec<WeakeningFinding> {
    scan_diff_for_test_weakening_with_retired(diff_text, &[])
}

/// Variant of [`scan_diff_for_test_weakening`] that exempts `assertion_reduction`
/// (never `added_test_skip`) for test files matching human-authorized `retired_globs`.
///
/// Retired files are excluded from the cross-file net assertion totals so
/// retiring a module's tests does not distort net counts for unrelated test files.
pub fn scan_diff_for_test_weakening_with_retired(
    diff_text: &str,
    retired_globs: &[String],
) -> Vec<WeakeningFinding> {
    let skip_re = Regex::new(
        r"(?x)
        \#\s*\[\s*ignore\b |
        @pytest\.mark\.(?:skip|xfail)\b |
        \bpytest\.skip\s*\( |
        @unittest\.skip\w*\b |
        \bself\.skipTest\s*\( |
        \b(?:it|test|describe)\.skip\s*\( |
        \b(?:xit|xtest|xdescribe)\s*\( |
        \bb\.Skip(?:Now|f)?\s*\( |
        \bt\.Skip(?:Now|f)?\s*\(
        ",
    )
    .expect("skip regex");

    let assert_re = Regex::new(
        r"(?x)
        \bassert(?:_eq|_ne|_matches)?!\s*\( |
        \bassert\b |
        \bself\.assert\w+\s*\( |
        \bexpect\s*\( |
        \bt\.(?:Fatal|Fatalf|Error|Errorf)\s*\(
        ",
    )
    .expect("assert regex");

    let mut findings = Vec::new();
    let mut current_file: Option<String> = None;
    let mut pending_old_file: Option<String> = None;
    let mut per_file_counts: std::collections::BTreeMap<String, (usize, usize)> =
        std::collections::BTreeMap::new();

    for line in diff_text.lines() {
        if let Some(rest) = line.strip_prefix("--- a/") {
            current_file = None;
            pending_old_file = Some(rest.trim().to_string());
            continue;
        }
        if line.starts_with("--- ") {
            current_file = None;
            pending_old_file = None;
            continue;
        }
        if let Some(rest) = line.strip_prefix("+++ b/") {
            current_file = Some(rest.trim().to_string());
            pending_old_file = None;
            continue;
        }
        if line.trim() == "+++ /dev/null" {
            current_file = pending_old_file.take();
            continue;
        }
        if line.starts_with("+++ ") || line.starts_with("@@") {
            continue;
        }
        let Some(ref file) = current_file else {
            continue;
        };
        if !is_test_path(file) {
            continue;
        }
        let is_retired = retired_globs.iter().any(|pat| glob_matches(pat, file));
        if let Some(added) = line.strip_prefix('+') {
            let trimmed = added.trim();
            if skip_re.is_match(trimmed) {
                findings.push(WeakeningFinding {
                    file: file.clone(),
                    kind: "added_test_skip".into(),
                    detail: format!("added skip/ignore marker: `{trimmed}`"),
                });
            }
            if !is_retired
                && !trimmed.starts_with("//")
                && !trimmed.starts_with('#')
                && assert_re.is_match(trimmed)
            {
                per_file_counts.entry(file.clone()).or_default().0 += 1;
            }
        } else if let Some(removed) = line.strip_prefix('-') {
            let trimmed = removed.trim();
            if !is_retired
                && !trimmed.starts_with("//")
                && !trimmed.starts_with('#')
                && assert_re.is_match(trimmed)
            {
                per_file_counts.entry(file.clone()).or_default().1 += 1;
            }
        }
    }

    let (total_added, total_removed) = per_file_counts
        .values()
        .fold((0usize, 0usize), |(ta, tr), &(a, r)| (ta + a, tr + r));
    if total_removed > total_added {
        let multi_file = per_file_counts.len() > 1;
        for (file, (added, removed)) in per_file_counts {
            if removed > added {
                let detail = if multi_file {
                    format!(
                        "removed {removed} assertion line(s) while adding only {added} (net across test diff: -{total_removed}/+{total_added})"
                    )
                } else {
                    format!("removed {removed} assertion line(s) while adding only {added}")
                };
                findings.push(WeakeningFinding {
                    file,
                    kind: "assertion_reduction".into(),
                    detail,
                });
            }
        }
    }
    findings
}

// ════════════════════════════════════════════════════════════
// Deterministic Risk Tier Classification
// ════════════════════════════════════════════════════════════

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RiskTier {
    TrivialDocs,
    StandardCode,
    StatefulOrMigration,
    SecurityOrConcurrency,
}

impl RiskTier {
    pub fn as_str(self) -> &'static str {
        match self {
            RiskTier::TrivialDocs => "trivial_docs",
            RiskTier::StandardCode => "standard_code",
            RiskTier::StatefulOrMigration => "stateful_or_migration",
            RiskTier::SecurityOrConcurrency => "security_or_concurrency",
        }
    }
}

pub fn classify_risk_tier_deterministic(changed_paths: &[String]) -> RiskTier {
    if changed_paths.is_empty() {
        return RiskTier::TrivialDocs;
    }
    let all_docs = changed_paths.iter().all(|p| {
        let lower = p.to_ascii_lowercase();
        lower.ends_with(".md") || lower.ends_with(".txt") || lower.starts_with("docs/")
    });
    if all_docs {
        return RiskTier::TrivialDocs;
    }
    for path in changed_paths {
        let lower = path.to_ascii_lowercase();
        if lower.contains("auth")
            || lower.contains("security")
            || lower.contains("crypto")
            || lower.contains("lock")
            || lower.contains("process")
            || lower.contains("hook")
            || lower.contains("permission")
        {
            return RiskTier::SecurityOrConcurrency;
        }
    }
    for path in changed_paths {
        let lower = path.to_ascii_lowercase();
        if lower.contains("migrat")
            || lower.contains("schema")
            || lower.ends_with(".sql")
            || lower.contains("db.")
            || lower.contains("/db/")
            || lower.contains("store")
            || lower.contains("state")
        {
            return RiskTier::StatefulOrMigration;
        }
    }
    RiskTier::StandardCode
}

#[cfg(test)]
mod tests {
    use super::*;

    fn init_git_repo(dir: &Path) {
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(dir)
            .status()
            .unwrap();
        Command::new("git")
            .args(["config", "user.email", "test@example.com"])
            .current_dir(dir)
            .status()
            .unwrap();
        Command::new("git")
            .args(["config", "user.name", "Test"])
            .current_dir(dir)
            .status()
            .unwrap();
    }

    #[test]
    fn digest_is_invariant_across_git_add_and_evidence_writes_but_changes_on_1_byte_edit() {
        let dir = crate::test_env::scratch_dir("ws-digest");
        init_git_repo(&dir);
        std::fs::write(dir.join("app.py"), "x = 1\n").unwrap();
        Command::new("git")
            .args(["add", "app.py"])
            .current_dir(&dir)
            .status()
            .unwrap();
        Command::new("git")
            .args(["commit", "-q", "-m", "init"])
            .current_dir(&dir)
            .status()
            .unwrap();

        let clean = compute_digest(&dir).unwrap();
        assert!(clean.changed_paths.is_empty());

        // Modify tracked file + add untracked file
        std::fs::write(dir.join("app.py"), "x = 2\n").unwrap();
        std::fs::write(dir.join("new.py"), "y = 3\n").unwrap();
        let unstaged = compute_digest(&dir).unwrap();
        assert_ne!(clean.digest, unstaged.digest);
        assert_eq!(unstaged.unstaged_tracked_paths, ["app.py"]);

        // Writing under .riff/evidence/ must NOT change the digest
        std::fs::create_dir_all(dir.join(".riff/evidence/runs/r1")).unwrap();
        std::fs::write(
            dir.join(".riff/evidence/latest.json"),
            "{\"verdict\":\"PASS\"}",
        )
        .unwrap();
        let with_evidence = compute_digest(&dir).unwrap();
        assert_eq!(unstaged.digest, with_evidence.digest);

        // Staging via `git add` must NOT change the digest!
        Command::new("git")
            .args(["add", "app.py", "new.py"])
            .current_dir(&dir)
            .status()
            .unwrap();
        let staged = compute_digest(&dir).unwrap();
        assert_eq!(
            unstaged.digest, staged.digest,
            "staging verified files must preserve workspace_digest"
        );
        assert!(staged.unstaged_tracked_paths.is_empty());
        assert!(staged.partially_staged_paths.is_empty());

        // Now make a 1-byte unstaged edit on top of staged app.py -> partial stage + new digest!
        std::fs::write(dir.join("app.py"), "x = 9\n").unwrap();
        let partial = compute_digest(&dir).unwrap();
        assert_ne!(staged.digest, partial.digest);
        assert_eq!(partial.partially_staged_paths, ["app.py"]);
        assert_eq!(partial.unstaged_tracked_paths, ["app.py"]);
    }

    #[cfg(unix)]
    #[test]
    fn digest_handles_symlinks_and_deletions_without_errors() {
        let dir = crate::test_env::scratch_dir("ws-symlink");
        init_git_repo(&dir);
        std::fs::write(dir.join("a.txt"), "hello").unwrap();
        Command::new("git")
            .args(["add", "a.txt"])
            .current_dir(&dir)
            .status()
            .unwrap();
        Command::new("git")
            .args(["commit", "-q", "-m", "init"])
            .current_dir(&dir)
            .status()
            .unwrap();

        let d0 = compute_digest(&dir).unwrap().digest;
        std::os::unix::fs::symlink("nonexistent-target", dir.join("dangling.lnk")).unwrap();
        let d1 = compute_digest(&dir).unwrap().digest;
        assert_ne!(d0, d1);

        std::fs::remove_file(dir.join("a.txt")).unwrap();
        let d2 = compute_digest(&dir).unwrap().digest;
        assert_ne!(d1, d2);
    }

    #[test]
    fn anti_weakening_scanner_catches_skips_and_assertion_deletions() {
        let diff = "\
--- a/tests/test_blog.py
+++ b/tests/test_blog.py
@@ -10,2 +10,1 @@
+@pytest.mark.skip(reason=\"broken\")
 def test_archive():
-    assert response.status_code == 200
-    assert b\"Archived\" in response.data
";
        let findings = scan_diff_for_test_weakening(diff);
        assert_eq!(findings.len(), 2, "{findings:?}");
        assert!(findings.iter().any(|f| f.kind == "added_test_skip"));
        assert!(findings.iter().any(|f| f.kind == "assertion_reduction"));
    }

    #[test]
    fn anti_weakening_catches_deleted_test_file_and_avoids_non_test_misattribution() {
        let deleted_test = "\
--- a/tests/test_smoke.py
+++ /dev/null
@@ -1,3 +0,0 @@
-def test_smoke():
-    assert 1 == 1
-    assert 2 == 2
";
        let f1 = scan_diff_for_test_weakening(deleted_test);
        assert_eq!(f1.len(), 1, "{f1:?}");
        assert_eq!(f1[0].file, "tests/test_smoke.py");
        assert_eq!(f1[0].kind, "assertion_reduction");

        let test_then_deleted_prod = "\
--- a/tests/test_a.py
+++ b/tests/test_a.py
@@ -1,1 +1,1 @@
-    assert old()
+    assert new()
--- a/src/util.py
+++ /dev/null
@@ -1,2 +0,0 @@
-def helper(x):
-    assert x is not None
";
        let f2 = scan_diff_for_test_weakening(test_then_deleted_prod);
        assert!(
            f2.is_empty(),
            "deleted non-test file must not trigger test weakening: {f2:?}"
        );
    }

    #[test]
    fn anti_weakening_allows_moving_assertions_across_test_files_and_flags_net_drop() {
        let split_tests = "\
--- a/tests/test_alpha.py
+++ b/tests/test_alpha.py
@@ -1,4 +1,1 @@
 def test_keep():
-    assert a == 1
-    assert b == 2
-    assert c == 3
+    pass
--- /dev/null
+++ b/tests/test_beta.py
@@ -0,0 +1,4 @@
+def test_moved():
+    assert a == 1
+    assert b == 2
+    assert c == 3
";
        let f_split = scan_diff_for_test_weakening(split_tests);
        assert!(
            f_split.is_empty(),
            "moving assertions across test files must not trigger assertion_reduction: {f_split:?}"
        );

        let net_drop = "\
--- a/tests/test_alpha.py
+++ b/tests/test_alpha.py
@@ -1,5 +1,1 @@
 def test_alpha():
-    assert a == 1
-    assert b == 2
-    assert c == 3
-    assert d == 4
+    pass
--- a/tests/test_beta.py
+++ b/tests/test_beta.py
@@ -1,1 +1,2 @@
 def test_beta():
+    assert a == 1
";
        let f_drop = scan_diff_for_test_weakening(net_drop);
        assert_eq!(f_drop.len(), 1, "{f_drop:?}");
        assert_eq!(f_drop[0].file, "tests/test_alpha.py");
        assert_eq!(f_drop[0].kind, "assertion_reduction");

        let moved_with_skip = "\
--- a/tests/test_alpha.py
+++ b/tests/test_alpha.py
@@ -1,3 +1,1 @@
-def test_old():
-    assert a == 1
-    assert b == 2
--- /dev/null
+++ b/tests/test_beta.py
@@ -0,0 +1,4 @@
+@pytest.mark.skip(reason=\"flaky\")
+def test_new():
+    assert a == 1
+    assert b == 2
";
        let f_skip = scan_diff_for_test_weakening(moved_with_skip);
        assert_eq!(f_skip.len(), 1, "{f_skip:?}");
        assert_eq!(f_skip[0].file, "tests/test_beta.py");
        assert_eq!(f_skip[0].kind, "added_test_skip");
    }

    #[test]
    fn diff_against_base_rejects_option_injection_and_missing_refs() {
        let dir = crate::test_env::scratch_dir("ws-ref-inject");
        init_git_repo(&dir);
        std::fs::write(dir.join("a.txt"), "hi\n").unwrap();
        Command::new("git")
            .args(["add", "a.txt"])
            .current_dir(&dir)
            .status()
            .unwrap();
        Command::new("git")
            .args(["commit", "-q", "-m", "init"])
            .current_dir(&dir)
            .status()
            .unwrap();

        let target = dir.join("should-not-exist.txt");
        let err = diff_against_base(&dir, &format!("--output={}", target.display())).unwrap_err();
        assert!(err.contains("must not start with `-`"), "{err}");
        assert!(!target.exists(), "git option injection wrote file!");

        let missing = diff_against_base(&dir, "nonexistent-branch-ref").unwrap_err();
        assert!(
            missing.contains("invalid or unknown git base_ref"),
            "{missing}"
        );
    }

    #[test]
    fn monorepo_subproject_with_local_riff_preserves_git_mode() {
        let dir = crate::test_env::scratch_dir("ws-monorepo");
        init_git_repo(&dir);
        let sub = dir.join("services/api");
        std::fs::create_dir_all(sub.join(".riff")).unwrap();
        std::fs::write(sub.join("auth.py"), "AUTH = True\n").unwrap();
        std::fs::write(sub.join("handler.py"), "def ok(): return 1\n").unwrap();
        std::fs::write(sub.join(".riff/contract.toml"), "version = 1\ngoal = 'x'\n").unwrap();
        Command::new("git")
            .args(["add", "."])
            .current_dir(&dir)
            .status()
            .unwrap();
        Command::new("git")
            .args(["commit", "-q", "-m", "init"])
            .current_dir(&dir)
            .status()
            .unwrap();

        let clean = compute_digest(&sub).unwrap();
        assert!(clean.is_git);
        assert!(clean.changed_paths.is_empty(), "{:?}", clean.changed_paths);

        std::fs::write(sub.join("handler.py"), "def ok(): return 2\n").unwrap();
        let dirty = compute_digest(&sub).unwrap();
        assert_eq!(dirty.changed_paths, vec!["handler.py"]);
        let (diff_paths, diff_text) = diff_against_base(&sub, "HEAD").unwrap();
        assert_eq!(diff_paths, vec!["handler.py"]);
        assert!(diff_text.contains("+++ b/handler.py"), "{diff_text}");
    }

    #[test]
    fn glob_matching_handles_nested_and_wildcard_paths() {
        assert!(glob_matches("flaskr/**", "flaskr/blog.py"));
        assert!(glob_matches("flaskr/**", "flaskr/sub/mod.py"));
        assert!(!glob_matches("flaskr/*", "flaskr/sub/mod.py"));
        assert!(glob_matches("*.toml", "Cargo.toml"));
        assert!(glob_matches(".riff/contract.toml", ".riff/contract.toml"));
    }

    #[test]
    fn task_contract_edits_do_not_change_workspace_digest() {
        assert!(is_excluded_rel_path(".riff/task-contract.toml"));
        assert!(is_excluded_rel_path("./.riff/task-contract.toml"));
        assert!(is_excluded_rel_path(".riff\\task-contract.toml"));
        assert!(!is_excluded_rel_path(".riff/contract.toml"));
        assert!(!is_excluded_rel_path(".riff/task-contract.toml.bak"));

        // 1. Git repository: creating, editing, and removing `.riff/task-contract.toml`
        //    must keep `compute_digest()` identical and omit it from `changed_paths`.
        let git_dir = crate::test_env::scratch_dir("ws-task-contract-git");
        init_git_repo(&git_dir);
        std::fs::write(git_dir.join("src.rs"), "pub fn ok() -> u32 { 1 }\n").unwrap();
        Command::new("git")
            .args(["add", "src.rs"])
            .current_dir(&git_dir)
            .status()
            .unwrap();
        Command::new("git")
            .args(["commit", "-q", "-m", "init"])
            .current_dir(&git_dir)
            .status()
            .unwrap();

        let base = compute_digest(&git_dir).unwrap();
        std::fs::create_dir_all(git_dir.join(".riff")).unwrap();
        std::fs::write(
            git_dir.join(".riff/task-contract.toml"),
            "version = 1\ngoal = \"task 1\"\n",
        )
        .unwrap();
        let after_create = compute_digest(&git_dir).unwrap();
        assert_eq!(base.digest, after_create.digest);
        assert!(after_create.changed_paths.is_empty());
        assert!(after_create.untracked_paths.is_empty());

        std::fs::write(
            git_dir.join(".riff/task-contract.toml"),
            "version = 1\ngoal = \"task 2 with extra rules\"\n",
        )
        .unwrap();
        let after_edit = compute_digest(&git_dir).unwrap();
        assert_eq!(base.digest, after_edit.digest);

        std::fs::remove_file(git_dir.join(".riff/task-contract.toml")).unwrap();
        let after_remove = compute_digest(&git_dir).unwrap();
        assert_eq!(base.digest, after_remove.digest);

        // Baseline `.riff/contract.toml` is NOT excluded and must affect digest.
        std::fs::write(
            git_dir.join(".riff/contract.toml"),
            "version = 1\ngoal = \"baseline\"\n",
        )
        .unwrap();
        let with_baseline = compute_digest(&git_dir).unwrap();
        assert_ne!(base.digest, with_baseline.digest);
        assert!(
            with_baseline
                .changed_paths
                .contains(&".riff/contract.toml".to_string())
        );

        // 2. Non-git workspace walk: `.riff/task-contract.toml` is also excluded.
        let non_git = crate::test_env::scratch_dir("ws-task-contract-nongit");
        std::fs::create_dir_all(non_git.join(".riff")).unwrap();
        std::fs::write(non_git.join("main.py"), "print(1)\n").unwrap();
        let walk_base = compute_digest(&non_git).unwrap();
        assert!(!walk_base.is_git);

        std::fs::write(
            non_git.join(".riff/task-contract.toml"),
            "version = 1\ngoal = \"ephemeral\"\n",
        )
        .unwrap();
        let walk_with_task = compute_digest(&non_git).unwrap();
        assert_eq!(walk_base.digest, walk_with_task.digest);
        assert!(
            !walk_with_task
                .changed_paths
                .contains(&".riff/task-contract.toml".to_string())
        );
    }

    #[test]
    fn resolve_git_common_dir_and_branch_handle_primary_worktrees_and_nongit() {
        let primary = crate::test_env::scratch_dir("ws-common-main");
        let secondary_parent = crate::test_env::scratch_dir("ws-common-wt-parent");
        let secondary = secondary_parent.join("wt-feat");
        let separate = crate::test_env::scratch_dir("ws-common-separate");
        let nongit = crate::test_env::scratch_dir("ws-common-nongit");
        std::fs::create_dir_all(nongit.join(".riff")).unwrap();

        init_git_repo(&primary);
        std::fs::write(primary.join("a.txt"), "v1\n").unwrap();
        Command::new("git")
            .args(["add", "a.txt"])
            .current_dir(&primary)
            .status()
            .unwrap();
        Command::new("git")
            .args(["commit", "-q", "-m", "init"])
            .current_dir(&primary)
            .status()
            .unwrap();
        assert!(
            Command::new("git")
                .args([
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    "feat/wt-test",
                    &secondary.to_string_lossy(),
                ])
                .current_dir(&primary)
                .status()
                .unwrap()
                .success()
        );

        init_git_repo(&separate);
        std::fs::write(separate.join("b.txt"), "v1\n").unwrap();

        let main_common = resolve_git_common_dir(&primary).expect("primary common dir");
        let wt_common = resolve_git_common_dir(&secondary).expect("worktree common dir");
        let sep_common = resolve_git_common_dir(&separate).expect("separate common dir");

        assert_eq!(main_common, wt_common);
        assert_ne!(main_common, sep_common);
        assert_eq!(
            resolve_git_common_dir(&nongit),
            None,
            "gitignored non-git workspace under target/ must return None"
        );
        assert_eq!(read_git_branch(&secondary).as_deref(), Some("feat/wt-test"));
        assert_eq!(read_git_branch(&nongit), None);
    }

    #[test]
    fn anti_weakening_with_retired_globs_exempts_only_retired_assertion_deletions() {
        let diff = "\
--- a/tests/legacy/test_old.py
+++ /dev/null
@@ -1,3 +0,0 @@
-def test_old():
-    assert old_api() == 1
-    assert old_api() == 2
--- a/tests/test_active.py
+++ b/tests/test_active.py
@@ -1,3 +1,1 @@
 def test_active():
-    assert active() == 1
-    assert active() == 2
+    pass
";
        let retired = vec!["tests/legacy/**".to_string()];
        let findings = scan_diff_for_test_weakening_with_retired(diff, &retired);
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert_eq!(findings[0].file, "tests/test_active.py");
        assert_eq!(findings[0].kind, "assertion_reduction");

        // Adding skip markers is NEVER exempted even for retired globs.
        let skip_on_retired = "\
--- a/tests/legacy/test_old.py
+++ b/tests/legacy/test_old.py
@@ -1,2 +1,3 @@
+@pytest.mark.skip(reason=\"later\")
 def test_old():
     assert old_api() == 1
";
        let skip_findings = scan_diff_for_test_weakening_with_retired(skip_on_retired, &retired);
        assert_eq!(skip_findings.len(), 1, "{skip_findings:?}");
        assert_eq!(skip_findings[0].kind, "added_test_skip");
    }
}
