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

fn resolve_git_worktree_and_dir(start: &Path) -> Option<(PathBuf, PathBuf)> {
    let root = resolve_workspace_root(start);
    let direct_dot_git = root.join(".git");
    if direct_dot_git.exists() {
        return parse_dot_git_entry(&root, &direct_dot_git).map(|gd| (root, gd));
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
            let wt_root = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
            return parse_dot_git_entry(dir, &dot_git).map(|gd| (wt_root, gd));
        }
        cursor = dir.parent();
    }
    None
}

/// Resolves the `.git` metadata directory for a Git repository or linked worktree
/// containing `start`, returning `None` for non-git workspaces (including nested
/// gitignored directories such as `target/` or `.workspace/`).
pub fn resolve_git_dir(start: &Path) -> Option<PathBuf> {
    resolve_git_worktree_and_dir(start).map(|(_, gd)| gd)
}

/// Resolves the normalized relative path of `workspace_root` from its enclosing
/// Git worktree root (`""` when the workspace IS the worktree root, `"sub/pkg"`
/// for an independent nested `.riff/` subproject). Returns `None` outside Git.
pub fn resolve_git_worktree_rel_path(workspace_root: &Path) -> Option<String> {
    let root = resolve_workspace_root(workspace_root);
    let (wt_root, _) = resolve_git_worktree_and_dir(&root)?;
    let rel = root.strip_prefix(&wt_root).ok()?;
    let normalized = rel
        .to_string_lossy()
        .replace('\\', "/")
        .trim_matches('/')
        .to_string();
    if normalized == "." {
        Some(String::new())
    } else {
        Some(normalized)
    }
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
    let mut current_file_deleted = false;
    let mut pending_old_file: Option<String> = None;
    let mut per_file_counts: std::collections::BTreeMap<String, (usize, usize)> =
        std::collections::BTreeMap::new();

    for line in diff_text.lines() {
        if line.starts_with("diff --git ") {
            current_file = None;
            current_file_deleted = false;
            pending_old_file = None;
            continue;
        }
        if let Some(rest) = line.strip_prefix("--- a/") {
            current_file = None;
            current_file_deleted = false;
            pending_old_file = Some(rest.trim().to_string());
            continue;
        }
        if line.starts_with("--- ") {
            current_file = None;
            current_file_deleted = false;
            pending_old_file = None;
            continue;
        }
        if let Some(rest) = line.strip_prefix("+++ b/") {
            current_file = Some(rest.trim().to_string());
            current_file_deleted = false;
            pending_old_file = None;
            continue;
        }
        if line.trim() == "+++ /dev/null" {
            current_file = pending_old_file.take();
            current_file_deleted = current_file.is_some();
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
        let is_retired_deletion =
            current_file_deleted && retired_globs.iter().any(|pat| glob_matches(pat, file));
        if let Some(added) = line.strip_prefix('+') {
            let trimmed = added.trim();
            if skip_re.is_match(trimmed) {
                findings.push(WeakeningFinding {
                    file: file.clone(),
                    kind: "added_test_skip".into(),
                    detail: format!("added skip/ignore marker: `{trimmed}`"),
                });
            }
            if !is_retired_deletion
                && !trimmed.starts_with("//")
                && !trimmed.starts_with('#')
                && assert_re.is_match(trimmed)
            {
                per_file_counts.entry(file.clone()).or_default().0 += 1;
            }
        } else if let Some(removed) = line.strip_prefix('-') {
            let trimmed = removed.trim();
            if !is_retired_deletion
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
// Zero-token hollow-test diff scanner
// ════════════════════════════════════════════════════════════

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HollowTestLang {
    Python,
    Rust,
    JsTs,
    Go,
}

fn hollow_test_lang(file: &str) -> Option<HollowTestLang> {
    let lower = file.to_ascii_lowercase();
    if lower.ends_with(".py") {
        Some(HollowTestLang::Python)
    } else if lower.ends_with(".rs") {
        Some(HollowTestLang::Rust)
    } else if lower.ends_with(".ts")
        || lower.ends_with(".tsx")
        || lower.ends_with(".js")
        || lower.ends_with(".jsx")
        || lower.ends_with(".mjs")
        || lower.ends_with(".cjs")
    {
        Some(HollowTestLang::JsTs)
    } else if lower.ends_with(".go") {
        Some(HollowTestLang::Go)
    } else {
        None
    }
}

#[derive(Debug)]
struct AddedTestBlock {
    name: String,
    lang: HollowTestLang,
    body_lines: Vec<String>,
    /// True for tests whose attribute itself is a behavioral assertion (`#[should_panic]`).
    has_behavioral_marker: bool,
}

/// Scans a unified diff for newly added test functions in test files that are
/// "hollow":
/// - `hollow_test_no_assertions`: added test body contains zero assertions;
/// - `hollow_test_presence_only`: added test body contains ONLY presence checks
///   (`is not None`, `!= null`, `toBeDefined()`, `toBeTruthy()`, etc.) with no
///   value or behavior assertions;
/// - `hollow_test_tautology`: added test body contains a tautological assertion
///   (`assert True`, `assert!(true)`, `expect(true).toBe(true)`, `assert_eq!(1, 1)`).
///
/// Only newly added test blocks (`+` lines with test markers) in test files
/// (`is_test_path`) are inspected; fixtures, helpers without test markers,
/// comments, and header-only renames are ignored to minimize false positives.
pub fn scan_diff_for_hollow_tests(diff_text: &str) -> Vec<WeakeningFinding> {
    let mut findings = Vec::new();
    let mut current_file: Option<String> = None;
    let mut hunk_added: Vec<&str> = Vec::new();

    for line in diff_text.lines() {
        if line.starts_with("--- ") {
            flush_hollow_hunk(current_file.as_deref(), &hunk_added, &mut findings);
            hunk_added.clear();
            current_file = None;
            continue;
        }
        if let Some(rest) = line.strip_prefix("+++ b/") {
            flush_hollow_hunk(current_file.as_deref(), &hunk_added, &mut findings);
            hunk_added.clear();
            current_file = Some(rest.trim().to_string());
            continue;
        }
        if line.starts_with("+++ ") || line.starts_with("@@") {
            flush_hollow_hunk(current_file.as_deref(), &hunk_added, &mut findings);
            hunk_added.clear();
            if line.starts_with("+++ ") {
                current_file = None;
            }
            continue;
        }
        if let Some(added) = line.strip_prefix('+') {
            hunk_added.push(added);
        } else if line.starts_with(' ') {
            // Unmodified context line ends any purely-added block so partial edits
            // to existing tests are never misclassified as newly added empty tests.
            flush_hollow_hunk(current_file.as_deref(), &hunk_added, &mut findings);
            hunk_added.clear();
        }
    }
    flush_hollow_hunk(current_file.as_deref(), &hunk_added, &mut findings);
    findings
}

fn flush_hollow_hunk(file: Option<&str>, added: &[&str], out: &mut Vec<WeakeningFinding>) {
    let Some(file) = file else {
        return;
    };
    if added.is_empty() || !is_test_path(file) {
        return;
    }
    let Some(lang) = hollow_test_lang(file) else {
        return;
    };
    let blocks = match lang {
        HollowTestLang::Python => extract_python_added_tests(added),
        HollowTestLang::Rust => extract_rust_added_tests(added),
        HollowTestLang::JsTs => extract_jsts_added_tests(added),
        HollowTestLang::Go => extract_go_added_tests(added),
    };
    for block in blocks {
        analyze_hollow_test_block(file, &block, out);
    }
}

fn indent_width(line: &str) -> usize {
    line.chars()
        .take_while(|c| *c == ' ' || *c == '\t')
        .map(|c| if c == '\t' { 4 } else { 1 })
        .sum()
}

fn extract_python_added_tests(added: &[&str]) -> Vec<AddedTestBlock> {
    static PY_TEST_DEF: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let def_re = PY_TEST_DEF.get_or_init(|| {
        Regex::new(r"^\s*(?:async\s+)?def\s+(test_[A-Za-z0-9_]*)\s*\(").expect("py test def")
    });

    let mut blocks = Vec::new();
    let mut i = 0;
    while i < added.len() {
        let line = added[i];
        let trimmed = line.trim();
        let Some(caps) = def_re.captures(line) else {
            i += 1;
            continue;
        };
        // Skip pytest fixtures even if named `test_*`.
        let mut is_fixture = false;
        let mut back = i;
        while back > 0 {
            back -= 1;
            let prev = added[back].trim();
            if prev.is_empty() || prev.starts_with('#') {
                continue;
            }
            if prev.starts_with('@') {
                if prev.contains("fixture") {
                    is_fixture = true;
                    break;
                }
                continue;
            }
            break;
        }
        if is_fixture {
            i += 1;
            continue;
        }

        let name = caps[1].to_string();
        let def_indent = indent_width(line);

        // Handle one-liner `def test_x(): pass` or `def test_x(): assert True`.
        let mut explicit_empty_body = false;
        let mut body_lines = Vec::new();
        if let Some((_, after_colon)) = trimmed.split_once("):") {
            let inline = after_colon.trim();
            if !inline.is_empty() && !inline.starts_with('#') {
                if inline != "pass" && inline != "..." {
                    body_lines.push(inline.to_string());
                }
                blocks.push(AddedTestBlock {
                    name,
                    lang: HollowTestLang::Python,
                    body_lines,
                    has_behavioral_marker: false,
                });
                i += 1;
                continue;
            }
        }

        // Advance past multi-line parameter list until the line ending with `:`.
        let mut j = i + 1;
        let mut header_closed = trimmed.ends_with(':')
            || trimmed
                .split('#')
                .next()
                .is_some_and(|c| c.trim_end().ends_with(':'));
        while !header_closed && j < added.len() {
            let t = added[j].trim();
            let code_part = t.split('#').next().unwrap_or(t).trim_end();
            if code_part.ends_with(':') {
                header_closed = true;
            }
            j += 1;
        }

        while j < added.len() {
            let raw = added[j];
            let t = raw.trim();
            if t.is_empty() || t.starts_with('#') {
                j += 1;
                continue;
            }
            if indent_width(raw) <= def_indent {
                break;
            }
            if t == "pass" || t == "..." {
                explicit_empty_body = true;
            } else {
                body_lines.push(t.to_string());
            }
            j += 1;
        }

        if !body_lines.is_empty() || explicit_empty_body {
            blocks.push(AddedTestBlock {
                name,
                lang: HollowTestLang::Python,
                body_lines,
                has_behavioral_marker: false,
            });
        }
        i = j;
    }
    blocks
}

fn net_brace_delta(line: &str) -> isize {
    let mut delta = 0isize;
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if in_single {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'\'' {
                in_single = false;
            }
            i += 1;
            continue;
        }
        if in_double {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_double = false;
            }
            i += 1;
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            break;
        }
        match b {
            b'"' => in_double = true,
            b'\'' => {
                // Only treat single-quote as a quote when another `'` follows on this line
                // so Rust lifetimes (`'a`) never eat braces.
                if bytes[i + 1..].contains(&b'\'') {
                    in_single = true;
                }
            }
            b'{' => delta += 1,
            b'}' => delta -= 1,
            _ => {}
        }
        i += 1;
    }
    delta
}

fn extract_rust_added_tests(added: &[&str]) -> Vec<AddedTestBlock> {
    static RS_TEST_ATTR: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let attr_re = RS_TEST_ATTR.get_or_init(|| {
        Regex::new(r"^\s*#\[\s*(?:(?:tokio|async_std|actix_rt|sqlx)::)?test\b|^\s*#\[\s*rstest\b")
            .expect("rs test attr")
    });
    static RS_FN_DEF: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let fn_re = RS_FN_DEF.get_or_init(|| {
        Regex::new(r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?fn\s+([A-Za-z0-9_]+)\b")
            .expect("rs fn def")
    });

    let mut blocks = Vec::new();
    let mut i = 0;
    while i < added.len() {
        if !attr_re.is_match(added[i]) {
            i += 1;
            continue;
        }
        let mut has_should_panic = false;
        let mut j = i + 1;
        while j < added.len() {
            let t = added[j].trim();
            if t.is_empty() || t.starts_with("//") {
                j += 1;
                continue;
            }
            if t.starts_with("#[") {
                if t.contains("should_panic") {
                    has_should_panic = true;
                }
                j += 1;
                continue;
            }
            break;
        }
        if j >= added.len() {
            break;
        }
        let Some(caps) = fn_re.captures(added[j]) else {
            i = j;
            continue;
        };
        let name = caps[1].to_string();
        let (body_lines, explicit_empty_body, next_idx) = extract_brace_body(added, j);
        if !body_lines.is_empty() || explicit_empty_body {
            blocks.push(AddedTestBlock {
                name,
                lang: HollowTestLang::Rust,
                body_lines,
                has_behavioral_marker: has_should_panic,
            });
        }
        i = next_idx.max(j + 1);
    }
    blocks
}

fn extract_jsts_added_tests(added: &[&str]) -> Vec<AddedTestBlock> {
    static JS_TEST_CALL: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let call_re = JS_TEST_CALL.get_or_init(|| {
        Regex::new(r#"^\s*(?:it|test)(?:\.only)?\s*\(\s*(['"`])([^'"`]{1,80})['"`]"#)
            .expect("js test call")
    });

    let mut blocks = Vec::new();
    let mut i = 0;
    while i < added.len() {
        let Some(caps) = call_re.captures(added[i]) else {
            i += 1;
            continue;
        };
        let name = caps[2].to_string();
        let (body_lines, explicit_empty_body, next_idx) = extract_brace_body(added, i);
        if !body_lines.is_empty() || explicit_empty_body {
            blocks.push(AddedTestBlock {
                name,
                lang: HollowTestLang::JsTs,
                body_lines,
                has_behavioral_marker: false,
            });
        }
        i = next_idx.max(i + 1);
    }
    blocks
}

fn extract_go_added_tests(added: &[&str]) -> Vec<AddedTestBlock> {
    static GO_TEST_FN: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let fn_re = GO_TEST_FN.get_or_init(|| {
        Regex::new(r"^\s*func\s+(Test[A-Z0-9_][A-Za-z0-9_]*)\s*\(").expect("go test fn")
    });

    let mut blocks = Vec::new();
    let mut i = 0;
    while i < added.len() {
        let Some(caps) = fn_re.captures(added[i]) else {
            i += 1;
            continue;
        };
        let name = caps[1].to_string();
        if name == "TestMain" {
            i += 1;
            continue;
        }
        let (body_lines, explicit_empty_body, next_idx) = extract_brace_body(added, i);
        if !body_lines.is_empty() || explicit_empty_body {
            blocks.push(AddedTestBlock {
                name,
                lang: HollowTestLang::Go,
                body_lines,
                has_behavioral_marker: false,
            });
        }
        i = next_idx.max(i + 1);
    }
    blocks
}

fn extract_brace_body(added: &[&str], header_idx: usize) -> (Vec<String>, bool, usize) {
    let mut depth = 0isize;
    let mut opened = false;
    let mut body_lines = Vec::new();
    let mut explicit_empty_body = false;

    let mut j = header_idx;
    while j < added.len() {
        let line = added[j];
        let trimmed = line.trim();
        let before_depth = depth;
        let delta = net_brace_delta(line);

        if !opened {
            if let Some(open_pos) = line.find('{') {
                opened = true;
                depth += delta;
                let after_open = &line[open_pos + 1..];
                if depth <= 0 {
                    // Single-line `{ ... }` body.
                    let inner = after_open
                        .rsplit_once('}')
                        .map(|(head, _)| head.trim())
                        .unwrap_or("");
                    if inner.is_empty() || inner.starts_with("//") {
                        explicit_empty_body = true;
                    } else {
                        body_lines.push(inner.to_string());
                    }
                    return (body_lines, explicit_empty_body, j + 1);
                } else {
                    let tail = after_open.trim();
                    if !tail.is_empty() && !tail.starts_with("//") {
                        body_lines.push(tail.to_string());
                    }
                }
            } else if j > header_idx + 4 {
                // Signature never opened a `{` in this hunk -> header-only edit.
                return (Vec::new(), false, header_idx + 1);
            }
        } else {
            depth += delta;
            if depth <= 0 {
                if let Some((before_close, _)) = trimmed.rsplit_once('}') {
                    let content = before_close.trim();
                    if !content.is_empty() && !content.starts_with("//") {
                        body_lines.push(content.to_string());
                    }
                }
                if body_lines.is_empty() && before_depth > 0 {
                    explicit_empty_body = true;
                }
                return (body_lines, explicit_empty_body, j + 1);
            }
            if !trimmed.is_empty()
                && !trimmed.starts_with("//")
                && !trimmed.starts_with("/*")
                && !trimmed.starts_with('*')
            {
                body_lines.push(trimmed.to_string());
            }
        }
        j += 1;
    }

    // Hunk ended before closing `}`: if we collected body statements, still inspect them;
    // if zero body lines were added (e.g. header-only rename), skip.
    (body_lines, explicit_empty_body, j)
}

fn strip_inline_comment(line: &str, lang: HollowTestLang) -> &str {
    let bytes = line.as_bytes();
    let mut quote: Option<u8> = None;
    let mut escaped = false;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' => quote = Some(b'"'),
            b'\'' if lang != HollowTestLang::Rust => quote = Some(b'\''),
            b'#' if lang == HollowTestLang::Python => return line[..i].trim(),
            b'/' if lang != HollowTestLang::Python
                && i + 1 < bytes.len()
                && bytes[i + 1] == b'/' =>
            {
                return line[..i].trim();
            }
            _ => {}
        }
        i += 1;
    }
    line.trim()
}

fn is_tautology_assertion(code: &str, lang: HollowTestLang) -> bool {
    static PY_TAUT_TRUE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let py_true = PY_TAUT_TRUE.get_or_init(|| {
        Regex::new(r"^(?:assert\s+(?:True|not\s+False)\s*(?:,.*)?$|self\.assertTrue\s*\(\s*True\s*(?:,.*)?\)|self\.assertFalse\s*\(\s*False\s*(?:,.*)?\))").expect("py taut true")
    });
    static EQ_LIT_RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let eq_lit = EQ_LIT_RE.get_or_init(|| {
        Regex::new(
            r#"(?:^|\bassert\s+|\bassert!\s*\(\s*)(-?\d+|True|False|true|false|"[^"]*"|'[^']*')\s*===?\s*(-?\d+|True|False|true|false|"[^"]*"|'[^']*')\s*(?:[,;)\s]|$)"#,
        )
        .expect("eq lit")
    });
    static RS_TAUT_TRUE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let rs_true = RS_TAUT_TRUE.get_or_init(|| {
        Regex::new(r"\b(?:debug_)?assert!\s*\(\s*true\s*(?:,|\))").expect("rs true")
    });
    static RS_ASSERT_EQ_LIT: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let rs_eq_lit = RS_ASSERT_EQ_LIT.get_or_init(|| {
        Regex::new(
            r#"\b(?:debug_)?assert_eq!\s*\(\s*(-?\d+|true|false|"[^"]*")\s*,\s*(-?\d+|true|false|"[^"]*")\s*(?:,|\))"#,
        )
        .expect("rs eq lit")
    });
    static PY_UNITTEST_EQ_LIT: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let py_unit_eq = PY_UNITTEST_EQ_LIT.get_or_init(|| {
        Regex::new(
            r#"\bself\.assertEqual\s*\(\s*(-?\d+|True|False|"[^"]*"|'[^']*')\s*,\s*(-?\d+|True|False|"[^"]*"|'[^']*')\s*(?:,|\))"#,
        )
        .expect("py unit eq")
    });
    static JS_EXPECT_LIT: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let js_expect_lit = JS_EXPECT_LIT.get_or_init(|| {
        Regex::new(
            r#"\bexpect\s*\(\s*(-?\d+|true|false|"[^"]*"|'[^']*')\s*\)\s*\.\s*(?:toBe|toEqual|toStrictEqual)\s*\(\s*(-?\d+|true|false|"[^"]*"|'[^']*')\s*\)"#,
        )
        .expect("js expect lit")
    });
    static JS_ASSERT_TRUE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let js_assert_true = JS_ASSERT_TRUE.get_or_init(|| {
        Regex::new(r"\bassert(?:\.ok)?\s*\(\s*true\s*(?:,|\))|\bexpect\s*\(\s*true\s*\)\s*\.\s*toBeTruthy\s*\(\s*\)")
            .expect("js assert true")
    });

    match lang {
        HollowTestLang::Python => {
            if py_true.is_match(code) {
                return true;
            }
            if let Some(c) = eq_lit.captures(code)
                && c[1] == c[2]
            {
                return true;
            }
            if let Some(c) = py_unit_eq.captures(code)
                && c[1] == c[2]
            {
                return true;
            }
            false
        }
        HollowTestLang::Rust => {
            if rs_true.is_match(code) {
                return true;
            }
            if let Some(c) = rs_eq_lit.captures(code)
                && c[1] == c[2]
            {
                return true;
            }
            if let Some(c) = eq_lit.captures(code)
                && c[1] == c[2]
            {
                return true;
            }
            false
        }
        HollowTestLang::JsTs => {
            if js_assert_true.is_match(code) {
                return true;
            }
            if let Some(c) = js_expect_lit.captures(code)
                && c[1] == c[2]
            {
                return true;
            }
            false
        }
        HollowTestLang::Go => {
            static GO_TAUT_TRUE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
            let go_true = GO_TAUT_TRUE.get_or_init(|| {
                Regex::new(r"\b(?:assert|require)\.True\s*\([^,]+,\s*true\s*(?:,|\))")
                    .expect("go taut true")
            });
            static GO_TAUT_EQ: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
            let go_eq = GO_TAUT_EQ.get_or_init(|| {
                Regex::new(
                    r#"\b(?:assert|require)\.Equal\s*\([^,]+,\s*(-?\d+|true|false|"[^"]*")\s*,\s*(-?\d+|true|false|"[^"]*")\s*(?:,|\))"#,
                )
                .expect("go taut eq")
            });
            if go_true.is_match(code) {
                return true;
            }
            if let Some(c) = go_eq.captures(code)
                && c[1] == c[2]
            {
                return true;
            }
            false
        }
    }
}

fn is_presence_only_assertion(code: &str, lang: HollowTestLang) -> bool {
    static PY_PRESENCE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let py_presence = PY_PRESENCE.get_or_init(|| {
        Regex::new(
            r"^(?:assert\s+[^,]+?\s+(?:is\s+not\s+None|!=\s*None)\s*(?:,.*)?$|self\.assertIsNotNone\s*\()",
        )
        .expect("py presence")
    });
    static JS_PRESENCE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let js_presence = JS_PRESENCE.get_or_init(|| {
        Regex::new(
            r"(?:\bexpect\s*\([^)]+\)\s*\.(?:toBeDefined|toBeTruthy)\s*\(\s*\)|\bexpect\s*\([^)]+\)\s*\.not\.(?:toBeNull|toBeUndefined)\s*\(\s*\)|\b(?:expect|assert)\s*\([^)]*(?:!==?\s*(?:null|undefined))\s*\))",
        )
        .expect("js presence")
    });
    static RS_PRESENCE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let rs_presence = RS_PRESENCE.get_or_init(|| {
        Regex::new(r"^\s*(?:debug_)?assert!\s*\([^,;&|]+\.is_some\(\)\s*(?:,.*)?\)\s*;?$")
            .expect("rs presence")
    });
    static GO_PRESENCE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let go_presence = GO_PRESENCE
        .get_or_init(|| Regex::new(r"\b(?:assert|require)\.NotNil\s*\(").expect("go presence"));

    match lang {
        HollowTestLang::Python => {
            // Compound assertions (`assert x is not None and x.id == 1`) check real behavior.
            if code.contains(" and ") || code.contains("==") {
                return false;
            }
            py_presence.is_match(code)
        }
        HollowTestLang::JsTs => {
            if code.contains("&&") || code.contains("==") {
                return false;
            }
            js_presence.is_match(code)
        }
        HollowTestLang::Rust => rs_presence.is_match(code),
        HollowTestLang::Go => go_presence.is_match(code),
    }
}

fn is_any_assertion_line(code: &str, lang: HollowTestLang) -> bool {
    static PY_ASSERT: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let py_assert = PY_ASSERT.get_or_init(|| {
        Regex::new(
            r"(?:\bassert\b|\bself\.assert\w+\s*\(|\bpytest\.(?:raises|warns|approx|fail)\s*\(|\bassert_called\w*\s*\()",
        )
        .expect("py assert")
    });
    static RS_ASSERT: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let rs_assert = RS_ASSERT.get_or_init(|| {
        Regex::new(
            r"(?:\b(?:debug_)?assert(?:_eq|_ne|_matches)?!\s*\(|\bpanic!\s*\(|\bunwrap_err\s*\(|\bexpect_err\s*\()",
        )
        .expect("rs assert")
    });
    static JS_ASSERT: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let js_assert = JS_ASSERT.get_or_init(|| {
        Regex::new(r"(?:\bexpect\s*\(|\bassert(?:\.\w+)?\s*\(|\bshould\.)").expect("js assert")
    });
    static GO_ASSERT: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let go_assert = GO_ASSERT.get_or_init(|| {
        Regex::new(
            r"(?:\b[tb]\.(?:Fatal|Fatalf|Error|Errorf|Fail|FailNow)\s*\(|\b(?:assert|require)\.\w+\s*\()",
        )
        .expect("go assert")
    });

    match lang {
        HollowTestLang::Python => py_assert.is_match(code),
        HollowTestLang::Rust => rs_assert.is_match(code),
        HollowTestLang::JsTs => js_assert.is_match(code),
        HollowTestLang::Go => go_assert.is_match(code),
    }
}

fn analyze_hollow_test_block(file: &str, block: &AddedTestBlock, out: &mut Vec<WeakeningFinding>) {
    let mut total_assertions = 0usize;
    let mut presence_only_assertions = 0usize;
    let mut tautologies: Vec<String> = Vec::new();

    for raw in &block.body_lines {
        let code = strip_inline_comment(raw, block.lang);
        if code.is_empty() {
            continue;
        }
        if is_tautology_assertion(code, block.lang) {
            total_assertions += 1;
            tautologies.push(code.to_string());
        } else if is_any_assertion_line(code, block.lang) {
            total_assertions += 1;
            if is_presence_only_assertion(code, block.lang) {
                presence_only_assertions += 1;
            }
        }
    }

    if !tautologies.is_empty() {
        out.push(WeakeningFinding {
            file: file.to_string(),
            kind: "hollow_test_tautology".into(),
            detail: format!(
                "test `{}` contains tautological assertion `{}`",
                block.name, tautologies[0]
            ),
        });
    }

    if total_assertions == 0 && !block.has_behavioral_marker {
        out.push(WeakeningFinding {
            file: file.to_string(),
            kind: "hollow_test_no_assertions".into(),
            detail: format!(
                "added test `{}` has zero assertions in its body",
                block.name
            ),
        });
    } else if total_assertions > 0
        && tautologies.is_empty()
        && presence_only_assertions == total_assertions
        && !block.has_behavioral_marker
    {
        out.push(WeakeningFinding {
            file: file.to_string(),
            kind: "hollow_test_presence_only".into(),
            detail: format!(
                "added test `{}` has only presence-only assertion(s) without value/behavior checks",
                block.name
            ),
        });
    }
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

        // Still-existing file matching `retired_globs` (`+++ b/...`, NOT `+++ /dev/null`)
        // MUST remain flagged when its assertions are removed!
        let weakened_existing_retired = "\
--- a/tests/legacy/test_old.py
+++ b/tests/legacy/test_old.py
@@ -1,3 +1,2 @@
 def test_old():
-    assert old_api() == 1
-    assert old_api() == 2
+    pass
";
        let existing_findings =
            scan_diff_for_test_weakening_with_retired(weakened_existing_retired, &retired);
        assert_eq!(existing_findings.len(), 1, "{existing_findings:?}");
        assert_eq!(existing_findings[0].file, "tests/legacy/test_old.py");
        assert_eq!(existing_findings[0].kind, "assertion_reduction");
    }

    #[test]
    fn resolve_git_worktree_rel_path_distinguishes_root_and_nested_subprojects() {
        use crate::test_env::scratch_dir;

        let primary = scratch_dir("wt-relpath-primary");
        let sub = primary.join("services/payments");
        let wt_parent = scratch_dir("wt-relpath-parent");
        let secondary = wt_parent.join("feat-sub");
        let nongit = scratch_dir("wt-relpath-nongit");
        std::fs::create_dir_all(nongit.join(".riff")).unwrap();

        init_git_repo(&primary);
        std::fs::create_dir_all(primary.join(".riff")).unwrap();
        std::fs::create_dir_all(sub.join(".riff")).unwrap();
        std::fs::write(primary.join(".riff/verify.toml"), "version = 1\n").unwrap();
        std::fs::write(sub.join(".riff/verify.toml"), "version = 1\n").unwrap();
        std::fs::write(primary.join("README.md"), "root\n").unwrap();
        std::fs::write(sub.join("README.md"), "sub\n").unwrap();
        Command::new("git")
            .args(["add", "."])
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
                    "feat/relpath",
                    &secondary.to_string_lossy(),
                ])
                .current_dir(&primary)
                .status()
                .unwrap()
                .success()
        );

        assert_eq!(resolve_git_worktree_rel_path(&primary).as_deref(), Some(""));
        assert_eq!(
            resolve_git_worktree_rel_path(&secondary).as_deref(),
            Some("")
        );
        assert_eq!(
            resolve_git_worktree_rel_path(&sub).as_deref(),
            Some("services/payments")
        );
        assert_eq!(
            resolve_git_worktree_rel_path(&secondary.join("services/payments")).as_deref(),
            Some("services/payments")
        );
        assert_eq!(resolve_git_worktree_rel_path(&nongit), None);
    }

    #[test]
    fn hollow_test_scanner_catches_no_assertions_presence_only_and_tautologies_across_languages() {
        let diff = "\
--- /dev/null
+++ b/tests/test_hollow.py
@@ -0,0 +1,22 @@
+@pytest.fixture
+def test_user_fixture():
+    return {\"id\": 1}
+
+def helper_build_payload():
+    return {\"ok\": True}
+
+def test_zero_assert():
+    result = compute(42)
+    _ = result
+
+def test_presence_only():
+    result = compute(42)
+    assert result is not None
+
+def test_tautology():
+    assert True
+
+def test_real_value():
+    result = compute(42)
+    assert result is not None
+    assert result.total == 42
--- /dev/null
+++ b/tests/auth.test.ts
@@ -0,0 +1,14 @@
+function makeUser() {
+  return { id: 1 };
+}
+it(\"checks nothing\", () => {
+  const x = run();
+});
+it(\"presence only\", () => {
+  const x = run();
+  expect(x).toBeDefined();
+});
+it(\"tautology\", () => {
+  expect(true).toBe(true);
+});
+it(\"real check\", () => {
+  const x = run();
+  expect(x).toBeDefined();
+  expect(x.status).toBe(200);
+});
--- /dev/null
+++ b/tests/unit_test.rs
@@ -0,0 +1,18 @@
+fn helper_setup() -> i32 { 1 }
+#[test]
+fn empty_rust_test() {
+    let _ = helper_setup();
+}
+#[test]
+fn tautology_rust_test() {
+    assert!(true);
+    assert_eq!(1, 1);
+}
+#[test]
+#[should_panic(expected = \"boom\")]
+fn panic_behavior_test() {
+    panic_now();
+}
+#[test]
+fn real_rust_test() {
+    assert_eq!(helper_setup(), 1);
+}
";
        let findings = scan_diff_for_hollow_tests(diff);
        let kinds: Vec<(&str, &str)> = findings
            .iter()
            .map(|f| (f.file.as_str(), f.kind.as_str()))
            .collect();

        assert!(
            kinds.contains(&("tests/test_hollow.py", "hollow_test_no_assertions")),
            "{findings:?}"
        );
        assert!(
            kinds.contains(&("tests/test_hollow.py", "hollow_test_presence_only")),
            "{findings:?}"
        );
        assert!(
            kinds.contains(&("tests/test_hollow.py", "hollow_test_tautology")),
            "{findings:?}"
        );
        assert!(
            kinds.contains(&("tests/auth.test.ts", "hollow_test_no_assertions")),
            "{findings:?}"
        );
        assert!(
            kinds.contains(&("tests/auth.test.ts", "hollow_test_presence_only")),
            "{findings:?}"
        );
        assert!(
            kinds.contains(&("tests/auth.test.ts", "hollow_test_tautology")),
            "{findings:?}"
        );
        assert!(
            kinds.contains(&("tests/unit_test.rs", "hollow_test_no_assertions")),
            "{findings:?}"
        );
        assert!(
            kinds.contains(&("tests/unit_test.rs", "hollow_test_tautology")),
            "{findings:?}"
        );
        // Fixtures, helpers, should_panic, and tests with real assertions must NOT be flagged!
        assert_eq!(
            findings.len(),
            8,
            "unexpected extra/missing findings: {findings:?}"
        );
        assert!(
            !findings.iter().any(|f| f.detail.contains("fixture")
                || f.detail.contains("helper")
                || f.detail.contains("real")
                || f.detail.contains("panic_behavior")),
            "{findings:?}"
        );
    }

    #[test]
    fn hollow_test_scanner_ignores_header_only_renames_non_tests_and_pytest_raises() {
        let benign = "\
--- a/tests/test_existing.py
+++ b/tests/test_existing.py
@@ -1,1 +1,1 @@
-def test_old_name():
+def test_new_name():
@@ -10,0 +11,3 @@
+def test_raises_error():
+    with pytest.raises(ValueError):
+        parse_bad()
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,0 +2,4 @@
+#[test]
+fn prod_path_not_test_file() {
+    assert!(true);
+}
";
        let findings = scan_diff_for_hollow_tests(benign);
        assert!(
            findings.is_empty(),
            "benign rename, pytest.raises, and non-test paths must not flag: {findings:?}"
        );
    }
}
