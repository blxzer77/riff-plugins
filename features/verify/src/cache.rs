//! Content-addressed per-probe cache for opt-in `Command` probes (`cache = true`).
//!
//! Entries live under `$RIFF_HOME/cache/probes/<repo_vault_key>/<key_sha256>.json`
//! (`0600` atomic writes, `0700` directories on Unix) so passing static probes
//! (`lint`, `typecheck`, `unit`) are shared safely across repeated runs AND
//! across sibling Git worktrees whenever their declared input closure, probe
//! definition, and resolved environment match.
//!
//! Safety invariants:
//! - Strictly opt-in (`cache = true` on `ProbeSpec::Command`); default is `false`.
//! - Failures, `BLOCKED`, and skipped probes are NEVER cached.
//! - When `inputs` and `when_changed` are both empty, keys fall back to the full
//!   `workspace_digest` so stale hits can never occur.
//! - When any explicit glob matches zero files, an `"<empty>"` sentinel AND
//!   `workspace_digest` are mixed into the key so typos or empty globs never
//!   produce stale hits.
//! - Bounded retention lazily prunes entries older than 14 days or exceeding
//!   500 entries per repository on write.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::OpenOptions;
use std::io;
use std::path::{Path, PathBuf};

use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use riff_core::home::{ensure_private_dir, ensure_probe_cache_dir, probe_cache_dir};
use riff_core::state::unix_now;
use riff_core::workspace::{
    ensure_no_symlink_components, is_excluded_rel_path, resolve_workspace_root,
};

use crate::browser::{scrub_text, write_private_file_atomic};
use crate::evidence::ProbeReceipt;
use crate::harness::{
    ProbeSpec, is_safe_vault_helper_filename, repo_vault_key, validate_relative_path,
};
use crate::process::resolve_env_map;

pub const CACHE_SCHEMA_VERSION: u32 = 1;
pub const MAX_CACHE_AGE_SECS: u64 = 14 * 24 * 60 * 60;
pub const MAX_ENTRIES_PER_REPO: usize = 500;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProbeCacheEntry {
    pub schema_version: u32,
    pub key: String,
    pub cached_at_unix: u64,
    pub probe_id: String,
    pub summary: String,
    pub duration_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProbeCacheStatus {
    pub workspace_root: String,
    pub repo_key: String,
    pub cache_dir: String,
    pub exists: bool,
    pub entry_count: usize,
    pub total_bytes: u64,
}

/// Returns `$RIFF_HOME/cache/probes/<repo_vault_key>` for `workspace_root`.
pub fn repo_probe_cache_dir(workspace_root: &Path) -> Option<PathBuf> {
    let key = repo_vault_key(workspace_root)?;
    Some(probe_cache_dir().join(key))
}

fn is_valid_hex_key(key: &str) -> bool {
    key.len() == 64 && key.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn feed_len_prefixed(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

fn compile_glob_regex(pattern: &str) -> Result<Regex, String> {
    let pat = pattern.trim_start_matches("./").replace('\\', "/");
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
    Regex::new(&regex_src).map_err(|e| format!("invalid cache input glob `{pattern}`: {e}"))
}

#[cfg(unix)]
fn canonical_file_mode(meta: &std::fs::Metadata) -> &'static str {
    use std::os::unix::fs::PermissionsExt;
    if meta.permissions().mode() & 0o100 != 0 {
        "100755"
    } else {
        "100644"
    }
}

#[cfg(not(unix))]
fn canonical_file_mode(_meta: &std::fs::Metadata) -> &'static str {
    "100644"
}

fn read_symlink_target_bytes(path: &Path) -> Result<Vec<u8>, String> {
    let target = std::fs::read_link(path)
        .map_err(|e| format!("cannot read symlink `{}`: {e}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Ok(target.as_os_str().as_bytes().to_vec())
    }
    #[cfg(not(unix))]
    {
        Ok(target.to_string_lossy().into_owned().into_bytes())
    }
}

fn sha256_file_nofollow(path: &Path) -> Result<(&'static str, [u8; 32]), String> {
    let mut open_opts = OpenOptions::new();
    open_opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open_opts.custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = open_opts
        .open(path)
        .map_err(|e| format!("cannot open `{}`: {e}", path.display()))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("cannot stat `{}`: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("`{}` is not a regular file", path.display()));
    }
    let mode = canonical_file_mode(&meta);
    let mut hasher = Sha256::new();
    io::copy(&mut file, &mut hasher)
        .map_err(|e| format!("cannot hash `{}`: {e}", path.display()))?;
    let digest: [u8; 32] = hasher.finalize().into();
    Ok((mode, digest))
}

fn check_no_symlink_ancestors(root: &Path, rel: &Path) -> Result<(), String> {
    if let Some(parent) = rel.parent()
        && !parent.as_os_str().is_empty()
    {
        ensure_no_symlink_components(root, parent)?;
    }
    Ok(())
}

fn walk_glob_dir(
    root: &Path,
    dir: &Path,
    depth: usize,
    max_depth: Option<usize>,
    matcher: &Regex,
    out: &mut BTreeSet<String>,
) -> Result<usize, String> {
    let mut matched = 0usize;
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(format!("cannot read `{}`: {e}", dir.display())),
    };
    for entry in entries {
        let entry = entry.map_err(|e| format!("cannot iterate `{}`: {e}", dir.display()))?;
        let path = entry.path();
        let rel = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        if rel.is_empty() || is_excluded_rel_path(&rel) {
            continue;
        }
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("cannot stat `{}`: {e}", path.display())),
        };
        if meta.file_type().is_symlink() || meta.file_type().is_file() {
            if matcher.is_match(&rel) {
                out.insert(rel);
                matched += 1;
            }
        } else if meta.file_type().is_dir() {
            if path.join(".git").exists() {
                continue;
            }
            if max_depth.is_none_or(|limit| depth + 1 < limit) {
                matched += walk_glob_dir(root, &path, depth + 1, max_depth, matcher, out)?;
            }
        }
    }
    Ok(matched)
}

fn expand_glob_files(
    root: &Path,
    raw_glob: &str,
    out: &mut BTreeSet<String>,
) -> Result<usize, String> {
    let norm = raw_glob.trim().trim_start_matches("./").replace('\\', "/");
    if norm.is_empty() {
        return Err("cache input glob cannot be empty".into());
    }
    validate_relative_path(&norm, "cache input glob")?;

    // Fast path for exact literal paths (no wildcard characters).
    if !norm.contains('*') && !norm.contains('?') {
        if is_excluded_rel_path(&norm) {
            return Ok(0);
        }
        let rel_path = Path::new(&norm);
        check_no_symlink_ancestors(root, rel_path)?;
        let full = root.join(rel_path);
        return match std::fs::symlink_metadata(&full) {
            Ok(meta) if meta.file_type().is_file() || meta.file_type().is_symlink() => {
                out.insert(norm);
                Ok(1)
            }
            Ok(_) => Ok(0),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                Ok(0)
            }
            Err(e) => Err(format!("cannot stat `{}`: {e}", full.display())),
        };
    }

    let matcher = compile_glob_regex(&norm)?;
    let segments: Vec<&str> = norm.split('/').collect();
    let first_wildcard_idx = segments
        .iter()
        .position(|s| s.contains('*') || s.contains('?'))
        .unwrap_or(segments.len());

    let prefix_segments = &segments[..first_wildcard_idx];
    let remainder = &segments[first_wildcard_idx..];
    let max_depth = if remainder.len() == 1 && !remainder[0].contains("**") {
        Some(1)
    } else {
        None
    };

    let start_dir = if prefix_segments.is_empty() {
        root.to_path_buf()
    } else {
        let prefix = prefix_segments.join("/");
        if is_excluded_rel_path(&prefix) {
            return Ok(0);
        }
        let safe_prefix = ensure_no_symlink_components(root, Path::new(&prefix))?;
        match std::fs::symlink_metadata(&safe_prefix) {
            Ok(meta) if meta.file_type().is_dir() => safe_prefix,
            Ok(_) => return Ok(0),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                return Ok(0);
            }
            Err(e) => return Err(format!("cannot stat `{}`: {e}", safe_prefix.display())),
        }
    };

    walk_glob_dir(root, &start_dir, 0, max_depth, &matcher, out)
}

/// Computes a deterministic SHA-256 fingerprint of a probe's resolved
/// environment, referenced host environment variables, `riff` crate version,
/// and (when `RIFF_HARNESS_DIR` is referenced) safe helper script contents.
///
/// Ephemeral per-run / per-worktree path variables (`RIFF_VERIFY_SCRATCH`,
/// `RIFF_WORKSPACE_ROOT`, `RIFF_HARNESS_DIR`) are normalized to symbolic tokens
/// so identical probes share cache hits across repeated runs and sibling Git
/// worktrees. Because only the SHA-256 hex digest is returned, secret values
/// are never persisted to disk.
pub fn build_env_fingerprint(
    probe: &ProbeSpec,
    manifest_env: &BTreeMap<String, String>,
    base_vars: &BTreeMap<String, String>,
    harness_dir: Option<&Path>,
) -> String {
    let mut cache_base = base_vars.clone();
    if cache_base.contains_key("RIFF_VERIFY_SCRATCH") {
        cache_base.insert("RIFF_VERIFY_SCRATCH".into(), "<RIFF_VERIFY_SCRATCH>".into());
    }
    if cache_base.contains_key("RIFF_WORKSPACE_ROOT") {
        cache_base.insert("RIFF_WORKSPACE_ROOT".into(), "<RIFF_WORKSPACE_ROOT>".into());
    }
    if cache_base.contains_key("RIFF_HARNESS_DIR") {
        cache_base.insert("RIFF_HARNESS_DIR".into(), "<RIFF_HARNESS_DIR>".into());
    }

    let empty_env = BTreeMap::new();
    let (probe_env, cmd_text) = match probe {
        ProbeSpec::Command { env, cmd, .. } => (env, cmd.as_str()),
        _ => (&empty_env, ""),
    };

    let after_manifest = resolve_env_map(&cache_base, manifest_env);
    let resolved_probe_env = resolve_env_map(&after_manifest, probe_env);
    let referenced = probe.referenced_env_vars();

    let mut hasher = Sha256::new();
    hasher.update(b"riff-probe-env-fp-v1\0");
    feed_len_prefixed(&mut hasher, env!("CARGO_PKG_VERSION").as_bytes());

    for (k, v) in &resolved_probe_env {
        hasher.update(b"VAR\0");
        feed_len_prefixed(&mut hasher, k.as_bytes());
        feed_len_prefixed(&mut hasher, v.as_bytes());
    }

    for var_name in &referenced {
        if resolved_probe_env.contains_key(var_name) {
            continue;
        }
        hasher.update(b"HOST\0");
        feed_len_prefixed(&mut hasher, var_name.as_bytes());
        match std::env::var(var_name) {
            Ok(val) => {
                hasher.update(b"\x01");
                feed_len_prefixed(&mut hasher, val.as_bytes());
            }
            Err(_) => {
                hasher.update(b"\x00");
            }
        }
    }

    // If the command references RIFF_HARNESS_DIR (either via `${RIFF_HARNESS_DIR}`
    // or shell `$RIFF_HARNESS_DIR`), fold the content hashes of safe top-level
    // helper scripts in `harness_dir` so editing a helper script busts the cache.
    let uses_harness_dir =
        referenced.contains("RIFF_HARNESS_DIR") || cmd_text.contains("RIFF_HARNESS_DIR");
    if uses_harness_dir && let Some(hdir) = harness_dir {
        hasher.update(b"HARNESS_HELPERS\0");
        let mut helper_names = BTreeSet::new();
        if let Ok(meta) = std::fs::symlink_metadata(hdir)
            && !meta.file_type().is_symlink()
            && meta.file_type().is_dir()
            && let Ok(entries) = std::fs::read_dir(hdir)
        {
            for entry in entries.flatten() {
                if let Some(name) = entry.file_name().to_str().map(str::to_string)
                    && is_safe_vault_helper_filename(&name)
                {
                    helper_names.insert(name);
                }
            }
        }
        for name in helper_names {
            let full = hdir.join(&name);
            if let Ok((mode, digest)) = sha256_file_nofollow(&full) {
                hasher.update(b"HELPER\0");
                feed_len_prefixed(&mut hasher, name.as_bytes());
                feed_len_prefixed(&mut hasher, mode.as_bytes());
                hasher.update(digest);
            }
        }
    }

    hex_encode(&hasher.finalize())
}

/// Computes a deterministic SHA-256 content-addressed cache key for a probe.
///
/// - When `input_globs` is non-empty: expands matching non-excluded workspace
///   files (symlink-safe, sorted) and hashes `(rel_path, file_mode, sha256_bytes)`
///   together with `probe_spec_json` and `env_fingerprint`. If any glob matches
///   zero files, mixes an `"<empty>"` sentinel AND `workspace_digest` into the
///   key so stale cache hits never happen.
/// - When `input_globs` is empty: hashes `(probe_spec_json, workspace_digest,
///   env_fingerprint)`.
pub fn probe_cache_key(
    workspace_root: &Path,
    probe_spec_json: &str,
    input_globs: &[String],
    workspace_digest: &str,
    env_fingerprint: &str,
) -> Result<String, String> {
    let root =
        std::fs::canonicalize(workspace_root).unwrap_or_else(|_| workspace_root.to_path_buf());
    let mut hasher = Sha256::new();
    hasher.update(b"riff-probe-cache-key-v1\0");
    feed_len_prefixed(&mut hasher, probe_spec_json.as_bytes());
    feed_len_prefixed(&mut hasher, env_fingerprint.as_bytes());

    if input_globs.is_empty() {
        hasher.update(b"FULL_WS\0");
        feed_len_prefixed(&mut hasher, workspace_digest.as_bytes());
        return Ok(hex_encode(&hasher.finalize()));
    }

    hasher.update(b"GLOB_INPUTS\0");
    let mut matched_files: BTreeSet<String> = BTreeSet::new();
    let mut empty_globs: BTreeSet<String> = BTreeSet::new();

    for raw_glob in input_globs {
        let count = expand_glob_files(&root, raw_glob, &mut matched_files)?;
        if count == 0 {
            let norm = raw_glob.trim().trim_start_matches("./").replace('\\', "/");
            empty_globs.insert(norm);
        }
    }

    for rel in &matched_files {
        let full = root.join(rel);
        let meta = std::fs::symlink_metadata(&full)
            .map_err(|e| format!("cannot stat input `{}`: {e}", full.display()))?;
        if meta.file_type().is_symlink() {
            let target_bytes = read_symlink_target_bytes(&full)?;
            let target_digest: [u8; 32] = Sha256::digest(&target_bytes).into();
            hasher.update(b"SYMLINK\0");
            feed_len_prefixed(&mut hasher, rel.as_bytes());
            feed_len_prefixed(&mut hasher, b"120000");
            hasher.update(target_digest);
        } else {
            let (mode, file_digest) = sha256_file_nofollow(&full)?;
            hasher.update(b"FILE\0");
            feed_len_prefixed(&mut hasher, rel.as_bytes());
            feed_len_prefixed(&mut hasher, mode.as_bytes());
            hasher.update(file_digest);
        }
    }

    if !empty_globs.is_empty() {
        hasher.update(b"EMPTY_GLOBS\0");
        for glob in &empty_globs {
            feed_len_prefixed(&mut hasher, glob.as_bytes());
            feed_len_prefixed(&mut hasher, b"<empty>");
        }
        // Also mix in `workspace_digest` so an unmatched glob can never produce
        // a stale cache hit after unrelated files are edited.
        feed_len_prefixed(&mut hasher, workspace_digest.as_bytes());
    }

    Ok(hex_encode(&hasher.finalize()))
}

/// Looks up a valid, non-expired cached passing entry for `(workspace_root, probe_id, key)`.
pub fn lookup(workspace_root: &Path, probe_id: &str, key: &str) -> Option<ProbeCacheEntry> {
    lookup_at(
        workspace_root,
        probe_id,
        key,
        unix_now(),
        MAX_CACHE_AGE_SECS,
    )
}

fn lookup_at(
    workspace_root: &Path,
    probe_id: &str,
    key: &str,
    now_unix: u64,
    max_age_secs: u64,
) -> Option<ProbeCacheEntry> {
    if !is_valid_hex_key(key) {
        return None;
    }
    let repo_dir = repo_probe_cache_dir(workspace_root)?;
    if let Ok(dir_meta) = std::fs::symlink_metadata(&repo_dir) {
        if dir_meta.file_type().is_symlink() || !dir_meta.file_type().is_dir() {
            return None;
        }
    } else {
        return None;
    }

    let path = repo_dir.join(format!("{key}.json"));
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return None;
    }
    let bytes = std::fs::read(&path).ok()?;
    let entry: ProbeCacheEntry = serde_json::from_slice(&bytes).ok()?;
    if entry.schema_version != CACHE_SCHEMA_VERSION
        || entry.key != key
        || entry.probe_id != probe_id
    {
        return None;
    }
    if now_unix.saturating_sub(entry.cached_at_unix) > max_age_secs {
        let _ = std::fs::remove_file(&path);
        return None;
    }
    Some(entry)
}

/// Atomically stores a passing, non-blocked, non-skipped `Command` probe receipt
/// in `$RIFF_HOME/cache/probes/<repo_vault_key>/<key_sha256>.json` (`0600`) and
/// lazily enforces bounded retention (14 days / 500 entries per repository).
///
/// Returns `Ok(true)` if an entry was written, or `Ok(false)` if the receipt is
/// ineligible for caching (failed, blocked, skipped, or non-command).
pub fn store(
    workspace_root: &Path,
    key: &str,
    receipt: &ProbeReceipt,
    extra_secrets: &[String],
) -> Result<bool, String> {
    store_with_limits(
        workspace_root,
        key,
        receipt,
        extra_secrets,
        unix_now(),
        MAX_CACHE_AGE_SECS,
        MAX_ENTRIES_PER_REPO,
    )
}

fn store_with_limits(
    workspace_root: &Path,
    key: &str,
    receipt: &ProbeReceipt,
    extra_secrets: &[String],
    now_unix: u64,
    max_age_secs: u64,
    max_entries: usize,
) -> Result<bool, String> {
    if !receipt.passed || receipt.blocked || receipt.skipped || receipt.kind != "command" {
        return Ok(false);
    }
    if !is_valid_hex_key(key) {
        return Err(format!("invalid probe cache key `{key}`"));
    }
    let repo_dir = repo_probe_cache_dir(workspace_root).ok_or_else(|| {
        format!(
            "cannot compute cache key for workspace `{}`",
            workspace_root.display()
        )
    })?;

    ensure_probe_cache_dir().map_err(|e| format!("cannot create probe cache dir: {e}"))?;
    if let Ok(meta) = std::fs::symlink_metadata(&repo_dir)
        && meta.file_type().is_symlink()
    {
        return Err(format!(
            "refusing symlink probe cache directory `{}`",
            repo_dir.display()
        ));
    }
    ensure_private_dir(&repo_dir).map_err(|e| {
        format!(
            "cannot create repo probe cache dir `{}`: {e}",
            repo_dir.display()
        )
    })?;

    let clean_summary = scrub_text(&receipt.summary, extra_secrets);
    let entry = ProbeCacheEntry {
        schema_version: CACHE_SCHEMA_VERSION,
        key: key.to_string(),
        cached_at_unix: now_unix,
        probe_id: receipt.id.clone(),
        summary: clean_summary,
        duration_ms: receipt.duration_ms,
    };
    let bytes = serde_json::to_vec_pretty(&entry)
        .map_err(|e| format!("serialize probe cache entry: {e}"))?;
    let filename = format!("{key}.json");
    let dest = repo_dir.join(&filename);
    if let Ok(meta) = std::fs::symlink_metadata(&dest)
        && meta.file_type().is_symlink()
    {
        let _ = std::fs::remove_file(&dest);
    }
    write_private_file_atomic(&dest, &bytes)?;

    prune_repo_cache_with_limits(
        &repo_dir,
        now_unix,
        max_age_secs,
        max_entries,
        Some(&filename),
    );
    Ok(true)
}

fn prune_repo_cache_with_limits(
    repo_dir: &Path,
    now_unix: u64,
    max_age_secs: u64,
    max_entries: usize,
    keep_filename: Option<&str>,
) {
    let Ok(entries) = std::fs::read_dir(repo_dir) else {
        return;
    };
    let mut survivors: Vec<(u64, String, PathBuf)> = Vec::new();

    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if !name.ends_with(".json") {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            continue;
        }
        let cached_at = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice::<ProbeCacheEntry>(&b).ok())
            .map(|e| e.cached_at_unix)
            .unwrap_or(0);

        let is_kept = keep_filename == Some(name.as_str());
        if !is_kept && now_unix.saturating_sub(cached_at) > max_age_secs {
            let _ = std::fs::remove_file(&path);
            continue;
        }
        survivors.push((cached_at, name, path));
    }

    if survivors.len() <= max_entries {
        return;
    }

    survivors.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let mut remaining = survivors.len();
    for (_, name, path) in survivors {
        if remaining <= max_entries {
            break;
        }
        if keep_filename == Some(name.as_str()) {
            continue;
        }
        if std::fs::remove_file(&path).is_ok() {
            remaining = remaining.saturating_sub(1);
        }
    }
}

/// Inspects the per-probe cache directory for `workspace_root`'s repository.
pub fn cache_status(workspace_root: &Path) -> Result<ProbeCacheStatus, String> {
    let root = resolve_workspace_root(workspace_root);
    let repo_key = repo_vault_key(&root).ok_or_else(|| {
        format!(
            "cannot compute repository cache key for `{}`",
            root.display()
        )
    })?;
    let cache_dir = probe_cache_dir().join(&repo_key);
    let mut exists = false;
    let mut entry_count = 0usize;
    let mut total_bytes = 0u64;

    if let Ok(dir_meta) = std::fs::symlink_metadata(&cache_dir) {
        if dir_meta.file_type().is_symlink() {
            return Err(format!(
                "refusing symlink probe cache directory `{}`",
                cache_dir.display()
            ));
        }
        if dir_meta.file_type().is_dir() {
            exists = true;
            let entries = std::fs::read_dir(&cache_dir)
                .map_err(|e| format!("cannot read `{}`: {e}", cache_dir.display()))?;
            for entry in entries.flatten() {
                let path = entry.path();
                let file_name = entry.file_name();
                let Some(name) = file_name.to_str() else {
                    continue;
                };
                if !name.ends_with(".json") {
                    continue;
                }
                if let Ok(meta) = std::fs::symlink_metadata(&path)
                    && !meta.file_type().is_symlink()
                    && meta.file_type().is_file()
                {
                    entry_count += 1;
                    total_bytes = total_bytes.saturating_add(meta.len());
                }
            }
        }
    }

    Ok(ProbeCacheStatus {
        workspace_root: root.display().to_string(),
        repo_key,
        cache_dir: cache_dir.display().to_string(),
        exists,
        entry_count,
        total_bytes,
    })
}

/// Removes all cached probe entries for `workspace_root`'s repository, returning
/// `(cache_dir, removed_entries, freed_bytes)`.
pub fn clear_repo_cache(workspace_root: &Path) -> Result<(PathBuf, usize, u64), String> {
    let root = resolve_workspace_root(workspace_root);
    let repo_key = repo_vault_key(&root).ok_or_else(|| {
        format!(
            "cannot compute repository cache key for `{}`",
            root.display()
        )
    })?;
    let cache_dir = probe_cache_dir().join(&repo_key);
    let mut removed_entries = 0usize;
    let mut freed_bytes = 0u64;

    if let Ok(dir_meta) = std::fs::symlink_metadata(&cache_dir) {
        if dir_meta.file_type().is_symlink() {
            return Err(format!(
                "refusing symlink probe cache directory `{}`",
                cache_dir.display()
            ));
        }
        if dir_meta.file_type().is_dir() {
            let entries = std::fs::read_dir(&cache_dir)
                .map_err(|e| format!("cannot read `{}`: {e}", cache_dir.display()))?;
            for entry in entries.flatten() {
                let path = entry.path();
                let file_name = entry.file_name();
                let Some(name) = file_name.to_str() else {
                    continue;
                };
                if !name.ends_with(".json") {
                    continue;
                }
                if let Ok(meta) = std::fs::symlink_metadata(&path)
                    && !meta.file_type().is_symlink()
                    && meta.file_type().is_file()
                {
                    let len = meta.len();
                    if std::fs::remove_file(&path).is_ok() {
                        removed_entries += 1;
                        freed_bytes = freed_bytes.saturating_add(len);
                    }
                }
            }
            let _ = std::fs::remove_dir(&cache_dir);
        }
    }

    Ok((cache_dir, removed_entries, freed_bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use riff_core::test_env::{TEST_ENV_LOCK, TempHome, scratch_dir};
    use riff_core::workspace::glob_matches;

    fn sample_passing_receipt(id: &str, summary: &str, duration_ms: u64) -> ProbeReceipt {
        ProbeReceipt {
            id: id.into(),
            kind: "command".into(),
            passed: true,
            blocked: false,
            skipped: false,
            skip_reason: None,
            duration_ms,
            summary: summary.into(),
            stderr_excerpt: None,
            artifacts: Vec::new(),
            remediation: None,
            max_duration_ms: None,
            latency_budget_exceeded: false,
        }
    }

    #[test]
    fn compiled_glob_regex_matches_workspace_glob_matches_semantics() {
        let cases = [
            ("src/**", "src/lib.rs"),
            ("src/**", "src/a/b/c.rs"),
            ("src/**", "README.md"),
            ("src/**/*.rs", "src/lib.rs"),
            ("src/**/*.rs", "src/sub/mod.rs"),
            ("src/**/*.rs", "src/sub/mod.txt"),
            ("*.toml", "Cargo.toml"),
            ("*.toml", "sub/Cargo.toml"),
            ("./src/?/a.txt", "src/x/a.txt"),
            ("./src/?/a.txt", "src/xy/a.txt"),
        ];
        for (pat, path) in cases {
            let re = compile_glob_regex(pat).unwrap();
            assert_eq!(
                re.is_match(path),
                glob_matches(pat, path),
                "mismatch for pattern `{pat}` against `{path}`"
            );
        }
    }

    #[test]
    fn probe_cache_key_is_deterministic_sensitive_to_content_mode_and_empty_globs() {
        let ws = scratch_dir("cache-key-ws");
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::create_dir_all(ws.join("target")).unwrap();
        std::fs::write(ws.join("src/lib.rs"), "pub fn f() -> u32 { 1 }\n").unwrap();
        std::fs::write(ws.join("README.md"), "# initial\n").unwrap();
        std::fs::write(ws.join("target/ignored.rs"), "ignored\n").unwrap();

        let spec_json = r#"{"kind":"command","id":"unit","cmd":"echo ok"}"#;
        let globs = vec!["src/**".to_string()];

        // 1. Deterministic for identical inputs; unrelated README.md edit does not change key.
        let k1 = probe_cache_key(&ws, spec_json, &globs, "ws-sha256:aaa", "env-1").unwrap();
        assert!(is_valid_hex_key(&k1));
        std::fs::write(ws.join("README.md"), "# changed docs\n").unwrap();
        let k2 = probe_cache_key(&ws, spec_json, &globs, "ws-sha256:bbb", "env-1").unwrap();
        assert_eq!(k1, k2, "unrelated README.md must not bust `src/**` key");

        // 2. Editing 1 byte in `src/lib.rs` immediately busts key.
        std::fs::write(ws.join("src/lib.rs"), "pub fn f() -> u32 { 2 }\n").unwrap();
        let k3 = probe_cache_key(&ws, spec_json, &globs, "ws-sha256:bbb", "env-1").unwrap();
        assert_ne!(k1, k3, "1-byte edit in matched input must bust cache key");

        // 3. Changing executable bit on Unix busts key.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let p = ws.join("src/lib.rs");
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            let k_exec = probe_cache_key(&ws, spec_json, &globs, "ws-sha256:bbb", "env-1").unwrap();
            assert_ne!(k3, k_exec, "changing file mode must bust cache key");
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        }

        // 4. Changing env_fingerprint or probe_spec_json busts key.
        let k_env = probe_cache_key(&ws, spec_json, &globs, "ws-sha256:bbb", "env-2").unwrap();
        assert_ne!(k3, k_env);
        let k_spec = probe_cache_key(
            &ws,
            r#"{"kind":"command","id":"unit","cmd":"echo ok2"}"#,
            &globs,
            "ws-sha256:bbb",
            "env-1",
        )
        .unwrap();
        assert_ne!(k3, k_spec);

        // 5. Empty input_globs falls back to full workspace_digest.
        let k_ws1 = probe_cache_key(&ws, spec_json, &[], "ws-sha256:111", "env-1").unwrap();
        let k_ws2 = probe_cache_key(&ws, spec_json, &[], "ws-sha256:222", "env-1").unwrap();
        assert_ne!(k_ws1, k_ws2);

        // 6. Glob matching zero files mixes in `<empty>` sentinel + workspace_digest
        //    so stale cache hits never happen when workspace changes.
        let missing_globs = vec!["nonexistent/**".to_string()];
        let k_empty1 =
            probe_cache_key(&ws, spec_json, &missing_globs, "ws-sha256:111", "env-1").unwrap();
        let k_empty2 =
            probe_cache_key(&ws, spec_json, &missing_globs, "ws-sha256:222", "env-1").unwrap();
        assert_ne!(
            k_empty1, k_empty2,
            "zero-matching glob must bust when workspace_digest changes"
        );
        let other_missing = vec!["other_missing/**".to_string()];
        let k_empty_other =
            probe_cache_key(&ws, spec_json, &other_missing, "ws-sha256:111", "env-1").unwrap();
        assert_ne!(k_empty1, k_empty_other);
    }

    #[test]
    fn probe_cache_key_is_symlink_safe() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            let ws = scratch_dir("cache-symlink-ws");
            let outside = scratch_dir("cache-symlink-outside");
            std::fs::write(outside.join("secret.txt"), "top-secret-v1").unwrap();
            std::fs::create_dir_all(ws.join("src")).unwrap();
            std::fs::write(ws.join("src/a.rs"), "fn a() {}\n").unwrap();

            // Dangling symlink and symlink to external file inside `src/` are hashed
            // by symlink target without following outside the workspace.
            symlink(outside.join("secret.txt"), ws.join("src/ext_link.rs")).unwrap();
            symlink(outside.join("missing.rs"), ws.join("src/dangling.rs")).unwrap();

            let spec = r#"{"kind":"command","id":"p","cmd":"true"}"#;
            let globs = vec!["src/**".to_string()];
            let k1 = probe_cache_key(&ws, spec, &globs, "ws-sha256:1", "env").unwrap();
            // Mutating the external file does NOT crash or leak external content;
            // we never follow symlinks outside workspace.
            std::fs::write(outside.join("secret.txt"), "top-secret-v2").unwrap();
            let k2 = probe_cache_key(&ws, spec, &globs, "ws-sha256:1", "env").unwrap();
            assert_eq!(k1, k2);

            // Symlinked directory prefix must be rejected (fail-closed -> no cache).
            symlink(&outside, ws.join("linked_dir")).unwrap();
            let err = probe_cache_key(
                &ws,
                spec,
                &["linked_dir/**".to_string()],
                "ws-sha256:1",
                "env",
            )
            .unwrap_err();
            assert!(err.contains("symlink"), "unexpected error: {err}");
        }
    }

    #[test]
    fn store_lookup_rejects_failures_enforces_0600_scrubs_secrets_and_prunes_retention() {
        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("cache-store-prune");
        let ws = scratch_dir("cache-store-ws");
        std::fs::create_dir_all(ws.join(".riff")).unwrap();

        let key_ok = riff_core::workspace::sha256_hex(b"key-ok");
        let key_fail = riff_core::workspace::sha256_hex(b"key-fail");

        // 1. Failing, blocked, skipped, and non-command receipts are NEVER cached.
        let mut fail_rec = sample_passing_receipt("p1", "failed", 12);
        fail_rec.passed = false;
        assert!(!store(&ws, &key_fail, &fail_rec, &[]).unwrap());

        let mut blocked_rec = sample_passing_receipt("p1", "blocked", 12);
        blocked_rec.blocked = true;
        assert!(!store(&ws, &key_fail, &blocked_rec, &[]).unwrap());

        let mut skipped_rec = sample_passing_receipt("p1", "skipped", 0);
        skipped_rec.skipped = true;
        assert!(!store(&ws, &key_fail, &skipped_rec, &[]).unwrap());

        let mut http_rec = sample_passing_receipt("p1", "http 200", 5);
        http_rec.kind = "http".into();
        assert!(!store(&ws, &key_fail, &http_rec, &[]).unwrap());

        assert!(lookup(&ws, "p1", &key_fail).is_none());

        // 2. Passing Command probe is stored atomically with 0600 and scrubbed secrets.
        let pass_rec = sample_passing_receipt(
            "p1",
            "exit 0 (token=SUPER_SECRET_1234 extra=MY_CUSTOM_VAL_9999)",
            42,
        );
        assert!(store(&ws, &key_ok, &pass_rec, &["MY_CUSTOM_VAL_9999".into()]).unwrap());

        let repo_dir = repo_probe_cache_dir(&ws).unwrap();
        let entry_path = repo_dir.join(format!("{key_ok}.json"));
        assert!(entry_path.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&entry_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "cache entry must be 0600, got {mode:o}");
        }

        let hit = lookup(&ws, "p1", &key_ok).expect("cache hit");
        assert_eq!(hit.probe_id, "p1");
        assert_eq!(hit.duration_ms, 42);
        assert!(!hit.summary.contains("SUPER_SECRET_1234"));
        assert!(!hit.summary.contains("MY_CUSTOM_VAL_9999"));
        assert!(hit.summary.contains("<redacted>"));
        assert!(hit.summary.contains("[REDACTED]"));
        // Mismatched probe_id must never hit!
        assert!(lookup(&ws, "other-probe", &key_ok).is_none());

        // 3. Status and clear report accurate counts & bytes.
        let st = cache_status(&ws).unwrap();
        assert!(st.exists);
        assert_eq!(st.entry_count, 1);
        assert!(st.total_bytes > 0);

        // 4. Retention pruning evicts expired (>14d) entries and caps count to max_entries.
        let now = 2_000_000_000u64;
        let old_key = riff_core::workspace::sha256_hex(b"old-expired");
        let old_rec = sample_passing_receipt("p1", "old", 1);
        store_with_limits(
            &ws,
            &old_key,
            &old_rec,
            &[],
            now - MAX_CACHE_AGE_SECS - 10,
            MAX_CACHE_AGE_SECS,
            500,
        )
        .unwrap();
        assert!(repo_dir.join(format!("{old_key}.json")).is_file());

        // Writing 4 fresh entries with max_entries=3 prunes both the expired entry AND oldest excess!
        let mut fresh_keys = Vec::new();
        for idx in 0..4u64 {
            let k = riff_core::workspace::sha256_hex(format!("fresh-{idx}").as_bytes());
            let r = sample_passing_receipt("p1", &format!("run-{idx}"), 10);
            store_with_limits(&ws, &k, &r, &[], now + idx, MAX_CACHE_AGE_SECS, 3).unwrap();
            fresh_keys.push(k);
        }
        assert!(
            !repo_dir.join(format!("{old_key}.json")).exists(),
            "expired entry >14d must be pruned"
        );
        let st_after = cache_status(&ws).unwrap();
        assert_eq!(
            st_after.entry_count, 3,
            "count must be capped to max_entries=3"
        );
        // The newest 3 entries (fresh-1, fresh-2, fresh-3) must survive.
        for k in &fresh_keys[1..] {
            assert!(
                lookup_at(&ws, "p1", k, now + 10, MAX_CACHE_AGE_SECS).is_some(),
                "expected {k} to survive retention pruning"
            );
        }

        // 5. Clear removes everything cleanly.
        let (_dir, removed, freed) = clear_repo_cache(&ws).unwrap();
        assert_eq!(removed, 3);
        assert!(freed > 0);
        let st_cleared = cache_status(&ws).unwrap();
        assert_eq!(st_cleared.entry_count, 0);
        assert_eq!(st_cleared.total_bytes, 0);
    }
}
