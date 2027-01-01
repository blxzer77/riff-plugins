//! `.riff/verify.toml` declarative verification manifest, loopback safety
//! validation, `${VAR}` environment interpolation, and stack auto-detection.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fmt;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};
use url::Url;

use riff_core::redact::{is_credential_key, is_credential_path, redact_text};
use riff_core::settings::BrowserSettings;
use riff_core::workspace::{
    ensure_no_symlink_components, resolve_git_common_dir, resolve_git_worktree_rel_path,
    resolve_workspace_root, sha256_hex,
};

use crate::browser::{BrowserProfileSpec, FlowStep, ScreenshotPolicy};

pub const VERIFY_REL_PATH: &str = ".riff/verify.toml";
pub const VAULT_VERIFY_FILENAME: &str = "verify.toml";
pub const VAULT_HELPERS_DIRNAME: &str = "helpers";

/// Top-level helper script extensions copied from `.riff/` into
/// `$RIFF_HOME/harnesses/<repo-key>/helpers/` during `riff verify vault sync`.
pub const SAFE_VAULT_HELPER_EXTENSIONS: &[&str] =
    &["mjs", "js", "cjs", "ts", "sh", "py", "sql", "tla", "cfg"];

pub fn verify_toml_path(workspace_root: &Path) -> PathBuf {
    workspace_root.join(VERIFY_REL_PATH)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HarnessSource {
    Local,
    Vault,
    SiblingMain,
}

impl HarnessSource {
    pub fn as_str(self) -> &'static str {
        match self {
            HarnessSource::Local => "local",
            HarnessSource::Vault => "vault",
            HarnessSource::SiblingMain => "sibling_main",
        }
    }
}

impl fmt::Display for HarnessSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedFile {
    pub path: PathBuf,
    pub source: HarnessSource,
}

fn sanitize_vault_label(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in raw.chars() {
        let c = ch.to_ascii_lowercase();
        if c.is_ascii_alphanumeric() || c == '_' {
            out.push(c);
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
        if out.len() >= 40 {
            break;
        }
    }
    out.trim_matches(|c| c == '-' || c == '_').to_string()
}

/// Computes the deterministic host-side vault key (`<sanitized-name>-<hash16>`)
/// for `workspace_root`.
///
/// For Git repositories (including every linked worktree), the key is derived
/// solely from the canonical `git_common_dir` and `worktree_rel_path`, so the
/// main checkout and all linked worktrees map to the exact same vault directory.
/// For non-Git workspaces, the key hashes the canonical workspace root path.
pub fn repo_vault_key(workspace_root: &Path) -> Option<String> {
    if workspace_root.as_os_str().is_empty() {
        return None;
    }
    let root = resolve_workspace_root(workspace_root);
    if let Some(common_dir) = resolve_git_common_dir(&root) {
        let rel_path = resolve_git_worktree_rel_path(&root).unwrap_or_default();
        let repo_name = if common_dir.file_name() == Some(OsStr::new(".git")) {
            common_dir
                .parent()
                .and_then(|p| p.file_name())
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default()
        } else {
            let raw = common_dir
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            raw.strip_suffix(".git").unwrap_or(&raw).to_string()
        };
        let label_raw = if rel_path.is_empty() {
            repo_name
        } else {
            format!("{repo_name}-{}", rel_path.replace('/', "-"))
        };
        let prefix = sanitize_vault_label(&label_raw);
        let material = format!("git\0{}\0{rel_path}", common_dir.to_string_lossy());
        let hash16 = &sha256_hex(material.as_bytes())[..16];
        return Some(if prefix.is_empty() {
            hash16.to_string()
        } else {
            format!("{prefix}-{hash16}")
        });
    }

    let canonical = std::fs::canonicalize(&root).unwrap_or(root);
    let name = canonical
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let prefix = sanitize_vault_label(&name);
    let material = format!("dir\0{}", canonical.to_string_lossy());
    let hash16 = &sha256_hex(material.as_bytes())[..16];
    Some(if prefix.is_empty() {
        hash16.to_string()
    } else {
        format!("{prefix}-{hash16}")
    })
}

/// Returns `$RIFF_HOME/harnesses/<repo_vault_key>` for `workspace_root`.
pub fn repo_vault_dir(workspace_root: &Path) -> Option<PathBuf> {
    let key = repo_vault_key(workspace_root)?;
    Some(riff_core::home::harnesses_dir().join(key))
}

/// If `workspace_root` is a linked Git worktree whose shared `git_common_dir`
/// is `<main_repo>/.git` (and `<main_repo>/<rel_path>` differs from
/// `workspace_root`), returns `(main_repo, rel_path, main_ws)`.
pub(crate) fn sibling_main_workspace_root(
    workspace_root: &Path,
) -> Option<(PathBuf, String, PathBuf)> {
    let root = resolve_workspace_root(workspace_root);
    let common_dir = resolve_git_common_dir(&root)?;
    if common_dir.file_name() != Some(OsStr::new(".git")) {
        return None;
    }
    let main_repo_raw = common_dir.parent()?;
    if !main_repo_raw.is_dir() {
        return None;
    }
    let main_repo =
        std::fs::canonicalize(main_repo_raw).unwrap_or_else(|_| main_repo_raw.to_path_buf());
    let rel_path = resolve_git_worktree_rel_path(&root).unwrap_or_default();
    let main_ws_raw = if rel_path.is_empty() {
        main_repo.clone()
    } else {
        main_repo.join(&rel_path)
    };
    if !main_ws_raw.is_dir() {
        return None;
    }
    let main_ws = std::fs::canonicalize(&main_ws_raw).unwrap_or(main_ws_raw);
    if main_ws == root {
        return None;
    }
    Some((main_repo, rel_path, main_ws))
}

fn is_path_tracked_in_git(repo_dir: &Path, rel_path: &str) -> bool {
    Command::new("git")
        .arg("--no-optional-locks")
        .arg("-C")
        .arg(repo_dir)
        .args(["ls-files", "--error-unmatch", "--", rel_path])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Returns `true` iff `local_rel` is tracked in `workspace_root`'s Git index
/// (e.g. modified or unstaged `rm`) OR present in `HEAD` (catching staged
/// `git rm`). Returns `false` for non-Git workspaces or untracked/gitignored
/// paths.
pub(crate) fn is_path_tracked_in_index_or_head(workspace_root: &Path, local_rel: &str) -> bool {
    let root = resolve_workspace_root(workspace_root);
    if resolve_git_common_dir(&root).is_none() {
        return false;
    }
    if is_path_tracked_in_git(&root, local_rel) {
        return true;
    }
    let rel_path = resolve_git_worktree_rel_path(&root).unwrap_or_default();
    let repo_rel = if rel_path.is_empty() {
        local_rel.to_string()
    } else {
        format!("{rel_path}/{local_rel}")
    };
    let spec = format!("HEAD:{repo_rel}");
    Command::new("git")
        .arg("--no-optional-locks")
        .arg("-C")
        .arg(&root)
        .args(["cat-file", "-e", &spec])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Resolves a `.riff/<file>` with strict precedence:
/// 1. **Local**: `<workspace_root>/<local_rel>`
/// 2. **Vault**: `$RIFF_HOME/harnesses/<repo_vault_key>/<vault_filename>`
/// 3. **SiblingMain**: `<main_repo>/<worktree_rel_path>/<local_rel>` when
///    `workspace_root` is a linked worktree and the file is kept out of Git
///    (untracked/gitignored) in `<main_repo>`.
pub(crate) fn resolve_workspace_riff_file(
    workspace_root: &Path,
    local_rel: &str,
    vault_filename: &str,
) -> Option<ResolvedFile> {
    let root = resolve_workspace_root(workspace_root);

    // 1. Local workspace file wins whenever present.
    let local_path = root.join(local_rel);
    if local_path.is_file() {
        return Some(ResolvedFile {
            path: local_path,
            source: HarnessSource::Local,
        });
    }

    // If the file is tracked in this worktree's index or HEAD (e.g. deleted via
    // `rm` or `git rm`), never silently fall back to Vault or SiblingMain so
    // trust and contract-lock checks fail closed on deletion.
    if is_path_tracked_in_index_or_head(&root, local_rel) {
        return None;
    }

    // 2. Host-side vault (`$RIFF_HOME/harnesses/<repo_vault_key>/`).
    if let Some(vault_dir) = repo_vault_dir(&root) {
        let vault_path = vault_dir.join(vault_filename);
        if vault_path.is_file() {
            return Some(ResolvedFile {
                path: vault_path,
                source: HarnessSource::Vault,
            });
        }
    }

    // 3. Linked-worktree fallback to main checkout for clean-git (untracked/ignored) `.riff/`.
    if let Some((main_repo, rel_path, main_ws)) = sibling_main_workspace_root(&root) {
        let sibling_path = main_ws.join(local_rel);
        if sibling_path.is_file() {
            let repo_rel = if rel_path.is_empty() {
                local_rel.to_string()
            } else {
                format!("{rel_path}/{local_rel}")
            };
            if !is_path_tracked_in_git(&main_repo, &repo_rel) {
                return Some(ResolvedFile {
                    path: sibling_path,
                    source: HarnessSource::SiblingMain,
                });
            }
        }
    }

    None
}

/// Reads a resolved harness or contract file while enforcing symlink safety.
pub(crate) fn read_resolved_file(
    workspace_root: &Path,
    local_rel: &str,
    resolved: &ResolvedFile,
) -> Result<Vec<u8>, String> {
    let root = resolve_workspace_root(workspace_root);
    match resolved.source {
        HarnessSource::Local => {
            let safe = ensure_no_symlink_components(&root, Path::new(local_rel))?;
            std::fs::read(&safe).map_err(|e| format!("cannot read `{}`: {e}", safe.display()))
        }
        HarnessSource::Vault => {
            if let Some(parent) = resolved.path.parent()
                && let Ok(meta) = std::fs::symlink_metadata(parent)
                && meta.file_type().is_symlink()
            {
                return Err(format!(
                    "refusing symlink vault directory `{}`",
                    parent.display()
                ));
            }
            let meta = std::fs::symlink_metadata(&resolved.path)
                .map_err(|e| format!("cannot inspect `{}`: {e}", resolved.path.display()))?;
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "refusing symlink vault file `{}`",
                    resolved.path.display()
                ));
            }
            std::fs::read(&resolved.path)
                .map_err(|e| format!("cannot read `{}`: {e}", resolved.path.display()))
        }
        HarnessSource::SiblingMain => {
            let (_, _, main_ws) = sibling_main_workspace_root(&root).ok_or_else(|| {
                format!(
                    "cannot verify sibling main workspace for `{}`",
                    resolved.path.display()
                )
            })?;
            let safe = ensure_no_symlink_components(&main_ws, Path::new(local_rel))?;
            std::fs::read(&safe).map_err(|e| format!("cannot read `{}`: {e}", safe.display()))
        }
    }
}

/// Resolves the active `verify.toml` for `workspace_root` using strict
/// precedence: Local > Vault > SiblingMain.
pub fn resolve_verify_toml(workspace_root: &Path) -> Option<ResolvedFile> {
    resolve_workspace_riff_file(workspace_root, VERIFY_REL_PATH, VAULT_VERIFY_FILENAME)
}

/// Returns `true` iff `name` is a non-secret, single-component top-level helper
/// script filename eligible for Vault helper sync.
///
/// Explicitly rejects hidden dotfiles, `*.env*` files, `*.json`, `*.log`,
/// path separators, and any extension outside [`SAFE_VAULT_HELPER_EXTENSIONS`].
pub fn is_safe_vault_helper_filename(name: &str) -> bool {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.starts_with('.')
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
    {
        return false;
    }
    let lower = name.to_ascii_lowercase();
    if lower == "evidence"
        || lower == "tmp"
        || lower.ends_with(".json")
        || lower.ends_with(".log")
        || lower.contains(".env")
        || lower.starts_with("env.")
    {
        return false;
    }
    let Some(ext) = Path::new(name).extension().and_then(|e| e.to_str()) else {
        return false;
    };
    let ext_lower = ext.to_ascii_lowercase();
    SAFE_VAULT_HELPER_EXTENSIONS.contains(&ext_lower.as_str())
}

/// Atomically writes `bytes` to `dest` with mode `0600` (or `0700` when
/// `executable` is `true`) on Unix, using an exclusive `O_NOFOLLOW` temp file.
fn write_private_file_atomic_mode(
    dest: &Path,
    bytes: &[u8],
    executable: bool,
) -> Result<(), String> {
    use std::fs::OpenOptions;
    use std::io::Write;

    let parent = dest
        .parent()
        .ok_or_else(|| format!("destination `{}` has no parent directory", dest.display()))?;
    let base_name = dest
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("helper");
    let tmp = parent.join(format!(
        ".{base_name}.{}.tmp",
        uuid::Uuid::new_v4().simple()
    ));

    #[cfg(unix)]
    let target_mode: u32 = if executable { 0o700 } else { 0o600 };
    #[cfg(not(unix))]
    let _ = executable;

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(target_mode).custom_flags(libc::O_NOFOLLOW);
    }

    let mut file = opts
        .open(&tmp)
        .map_err(|e| format!("create temp file {}: {e}", tmp.display()))?;
    if let Err(e) = file.write_all(bytes).and_then(|()| file.flush()) {
        drop(file);
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("write temp file {}: {e}", tmp.display()));
    }
    drop(file);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(target_mode))
        {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("set permissions on {}: {e}", tmp.display()));
        }
    }

    if let Err(e) = std::fs::rename(&tmp, dest) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("commit {}: {e}", dest.display()));
    }
    Ok(())
}

/// Copies non-secret top-level helper scripts from `<workspace_root>/.riff/`
/// into `<vault_dir>/helpers/`, preserving the owner executable bit (`0600` or
/// `0700` on Unix) and skipping `evidence/`, `tmp/`, `*.json`, `*.log`,
/// `*.env*`, subdirectories, and symlinks.
///
/// Prunes stale files in `<vault_dir>/helpers/` that are no longer present in
/// `.riff/`, and returns the sorted list of synced helper filenames.
pub fn sync_vault_helpers(workspace_root: &Path, vault_dir: &Path) -> Result<Vec<String>, String> {
    use std::io::Read;

    let root = resolve_workspace_root(workspace_root);
    let riff_dir = ensure_no_symlink_components(&root, Path::new(".riff"))?;
    let mut helpers_to_sync: BTreeMap<String, (Vec<u8>, bool)> = BTreeMap::new();

    if riff_dir.is_dir() {
        let entries = std::fs::read_dir(&riff_dir)
            .map_err(|e| format!("cannot read `{}`: {e}", riff_dir.display()))?;
        for entry in entries {
            let entry = entry.map_err(|e| format!("cannot inspect `.riff` entry: {e}"))?;
            let path = entry.path();
            let meta = match std::fs::symlink_metadata(&path) {
                Ok(m) => m,
                Err(_) => continue,
            };
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            if !is_safe_vault_helper_filename(&name) {
                continue;
            }

            let mut open_opts = std::fs::OpenOptions::new();
            open_opts.read(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                open_opts.custom_flags(libc::O_NOFOLLOW);
            }
            let mut file = match open_opts.open(&path) {
                Ok(f) => f,
                Err(_) => continue,
            };
            let fd_meta = file
                .metadata()
                .map_err(|e| format!("cannot stat `{}`: {e}", path.display()))?;
            if !fd_meta.is_file() {
                continue;
            }
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)
                .map_err(|e| format!("cannot read helper `{}`: {e}", path.display()))?;
            #[cfg(unix)]
            let executable = {
                use std::os::unix::fs::PermissionsExt;
                fd_meta.permissions().mode() & 0o111 != 0
            };
            #[cfg(not(unix))]
            let executable = false;
            helpers_to_sync.insert(name, (bytes, executable));
        }
    }

    let helpers_dir = vault_dir.join(VAULT_HELPERS_DIRNAME);
    if let Ok(meta) = std::fs::symlink_metadata(&helpers_dir)
        && meta.file_type().is_symlink()
    {
        return Err(format!(
            "refusing symlink vault helpers directory `{}`",
            helpers_dir.display()
        ));
    }

    if helpers_to_sync.is_empty() {
        if helpers_dir.is_dir()
            && let Ok(existing) = std::fs::read_dir(&helpers_dir)
        {
            for entry in existing.flatten() {
                let path = entry.path();
                if let Ok(meta) = std::fs::symlink_metadata(&path)
                    && (meta.file_type().is_file() || meta.file_type().is_symlink())
                {
                    let _ = std::fs::remove_file(&path);
                }
            }
            let _ = std::fs::remove_dir(&helpers_dir);
        }
        return Ok(Vec::new());
    }

    riff_core::home::ensure_private_dir(&helpers_dir).map_err(|e| {
        format!(
            "cannot create vault helpers dir `{}`: {e}",
            helpers_dir.display()
        )
    })?;

    for (name, (bytes, executable)) in &helpers_to_sync {
        let dest = helpers_dir.join(name);
        if let Ok(meta) = std::fs::symlink_metadata(&dest)
            && meta.file_type().is_symlink()
        {
            let _ = std::fs::remove_file(&dest);
        }
        write_private_file_atomic_mode(&dest, bytes, *executable)?;
    }

    // Prune stale helper files removed from `.riff/`.
    if let Ok(existing) = std::fs::read_dir(&helpers_dir) {
        for entry in existing.flatten() {
            let path = entry.path();
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            if !helpers_to_sync.contains_key(&name)
                && let Ok(meta) = std::fs::symlink_metadata(&path)
                && (meta.file_type().is_file() || meta.file_type().is_symlink())
            {
                let _ = std::fs::remove_file(&path);
            }
        }
    }

    Ok(helpers_to_sync.into_keys().collect())
}

/// Resolves the `RIFF_HARNESS_DIR` directory exported to probes and services.
///
/// - `Local` / `SiblingMain`: parent directory of the resolved `verify.toml`
///   (i.e. `.riff/`).
/// - `Vault`: `$RIFF_HOME/harnesses/<repo-key>/helpers` when that non-symlink
///   directory exists and contains at least one helper file; otherwise the
///   vault harness parent directory `$RIFF_HOME/harnesses/<repo-key>`.
pub fn resolve_harness_dir(resolved: &ResolvedFile) -> Option<PathBuf> {
    let parent = resolved.path.parent()?.to_path_buf();
    if resolved.source == HarnessSource::Vault {
        let helpers_dir = parent.join(VAULT_HELPERS_DIRNAME);
        if let Ok(meta) = std::fs::symlink_metadata(&helpers_dir)
            && !meta.file_type().is_symlink()
            && meta.file_type().is_dir()
            && let Ok(mut entries) = std::fs::read_dir(&helpers_dir)
            && entries.any(|entry| {
                entry.ok().is_some_and(|e| {
                    std::fs::symlink_metadata(e.path())
                        .ok()
                        .is_some_and(|m| m.file_type().is_file())
                })
            })
        {
            return Some(helpers_dir);
        }
    }
    Some(parent)
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteCoverageSpec {
    /// Deterministic command whose stdout emits a JSON array of routes or
    /// newline-delimited paths starting with `/`.
    pub discovery_cmd: String,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub ignore_routes: Vec<String>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub tier: Option<ProbeTier>,
    #[serde(default)]
    pub always_run: Option<bool>,
}

impl RouteCoverageSpec {
    pub fn effective_tier(&self) -> ProbeTier {
        self.tier.unwrap_or(ProbeTier::Full)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObservabilitySourceKind {
    BrowserReport,
    LogFile,
    Command,
    HttpJson,
}

impl ObservabilitySourceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ObservabilitySourceKind::BrowserReport => "browser_report",
            ObservabilitySourceKind::LogFile => "log_file",
            ObservabilitySourceKind::Command => "command",
            ObservabilitySourceKind::HttpJson => "http_json",
        }
    }
}

impl fmt::Display for ObservabilitySourceKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObservabilitySourceSpec {
    pub id: String,
    pub kind: ObservabilitySourceKind,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub cmd: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub auth_header: Option<String>,
    #[serde(default)]
    pub auth_env: Option<String>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub max_bytes: Option<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DownstreamCanarySpec {
    pub name: String,
    pub repo_dir: String,
    pub cmd: String,
    #[serde(default)]
    pub pack_cmd: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub when_changed: Vec<String>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerifyManifest {
    pub version: u32,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    #[serde(default)]
    pub max_parallel_probes: Option<usize>,
    /// Optional minimum available host memory in GiB (checked via Linux
    /// `/proc/meminfo` `MemAvailable`) before launching probes.
    #[serde(default)]
    pub min_free_mem_gb: Option<u64>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub services: Vec<ServiceSpec>,
    #[serde(default)]
    pub browser_profiles: Vec<BrowserProfileSpec>,
    #[serde(default)]
    pub route_coverage: Option<RouteCoverageSpec>,
    #[serde(default)]
    pub observability: Vec<ObservabilitySourceSpec>,
    #[serde(default)]
    pub downstream_canaries: Vec<DownstreamCanarySpec>,
    #[serde(default)]
    pub probes: Vec<ProbeSpec>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceSpec {
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Allocate an unused loopback port and export it under this env var name
    /// (e.g. `"PORT"`), making `${PORT}` available in service and probe fields.
    #[serde(default)]
    pub auto_port_var: Option<String>,
    /// Optional fixed loopback port declared for this service. If already
    /// occupied before launch, `riff verify` fails fast non-destructively
    /// rather than killing an external process.
    #[serde(default)]
    pub port: Option<u16>,
    /// Loopback HTTP URL polled for 2xx/3xx readiness.
    #[serde(default)]
    pub ready_url: Option<String>,
    /// Loopback TCP `host:port` polled for socket readiness.
    #[serde(default)]
    pub ready_tcp: Option<String>,
    #[serde(default)]
    pub ready_timeout_ms: Option<u64>,
    /// Optional path globs scoping when changes affect this service.
    #[serde(default)]
    pub when_changed: Vec<String>,
    /// Optional env var name (e.g. `RIFF_TARGET_URL`). When set and non-empty
    /// at run time, this managed service is skipped so probes can target an
    /// already-running local or host-allowlisted remote URL.
    #[serde(default)]
    pub skip_if_env_set: Option<String>,
}

impl ServiceSpec {
    pub(crate) fn referenced_env_vars(&self) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        extract_placeholder_vars(&self.command, &mut out);
        if let Some(ref cwd) = self.cwd {
            extract_placeholder_vars(cwd, &mut out);
        }
        for val in self.env.values() {
            extract_placeholder_vars(val, &mut out);
        }
        if let Some(ref url) = self.ready_url {
            extract_placeholder_vars(url, &mut out);
        }
        if let Some(ref tcp) = self.ready_tcp {
            extract_placeholder_vars(tcp, &mut out);
        }
        out
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProbeTier {
    #[default]
    Fast,
    Full,
}

impl ProbeTier {
    pub fn parse_str(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "fast" => Ok(ProbeTier::Fast),
            "full" => Ok(ProbeTier::Full),
            other => Err(format!(
                "unknown tier `{other}` (expected `fast` or `full`)"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            ProbeTier::Fast => "fast",
            ProbeTier::Full => "full",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ProbeSpec {
    Command {
        id: String,
        cmd: String,
        #[serde(default)]
        cwd: Option<String>,
        #[serde(default)]
        env: BTreeMap<String, String>,
        #[serde(default)]
        expect_exit: Option<i32>,
        #[serde(default)]
        stdout_contains: Vec<String>,
        #[serde(default)]
        stdout_not_contains: Vec<String>,
        #[serde(default)]
        stderr_not_contains: Vec<String>,
        #[serde(default)]
        timeout_ms: Option<u64>,
        #[serde(default)]
        when_changed: Vec<String>,
        #[serde(default)]
        always_run: Option<bool>,
        #[serde(default)]
        parallel: Option<bool>,
        #[serde(default)]
        depends_on: Vec<String>,
        #[serde(default)]
        uses_services: Vec<String>,
        #[serde(default)]
        tier: Option<ProbeTier>,
        #[serde(default)]
        heavy: bool,
        #[serde(default)]
        remediation: Option<String>,
        #[serde(default)]
        max_duration_ms: Option<u64>,
        /// Opt-in per-probe content-addressed caching (defaults to `false` so
        /// stateful/impure commands never silently return stale results).
        #[serde(default)]
        cache: Option<bool>,
        /// Explicit file/glob input closure for cache keying. When `cache = true`
        /// and `inputs` is empty, falls back to `when_changed`, and if both are
        /// empty, keys on the full `workspace_digest`.
        #[serde(default)]
        inputs: Vec<String>,
    },
    Http {
        id: String,
        url: String,
        #[serde(default)]
        method: Option<String>,
        #[serde(default)]
        headers: BTreeMap<String, String>,
        #[serde(default)]
        body: Option<String>,
        #[serde(default)]
        form: BTreeMap<String, String>,
        #[serde(default)]
        cookie_jar: Option<String>,
        #[serde(default)]
        follow_redirects: Option<bool>,
        #[serde(default)]
        expect_status: Option<u16>,
        #[serde(default)]
        body_contains: Vec<String>,
        #[serde(default)]
        body_not_contains: Vec<String>,
        #[serde(default)]
        json_pointer_equals: BTreeMap<String, serde_json::Value>,
        #[serde(default)]
        timeout_ms: Option<u64>,
        #[serde(default)]
        when_changed: Vec<String>,
        #[serde(default)]
        always_run: Option<bool>,
        #[serde(default)]
        parallel: Option<bool>,
        #[serde(default)]
        depends_on: Vec<String>,
        #[serde(default)]
        uses_services: Vec<String>,
        #[serde(default)]
        tier: Option<ProbeTier>,
        #[serde(default)]
        heavy: bool,
        #[serde(default)]
        remediation: Option<String>,
        #[serde(default)]
        max_duration_ms: Option<u64>,
    },
    Tcp {
        id: String,
        addr: String,
        #[serde(default)]
        send: Option<String>,
        #[serde(default)]
        expect_contains: Option<String>,
        #[serde(default)]
        timeout_ms: Option<u64>,
        #[serde(default)]
        when_changed: Vec<String>,
        #[serde(default)]
        always_run: Option<bool>,
        #[serde(default)]
        parallel: Option<bool>,
        #[serde(default)]
        depends_on: Vec<String>,
        #[serde(default)]
        uses_services: Vec<String>,
        #[serde(default)]
        tier: Option<ProbeTier>,
        #[serde(default)]
        heavy: bool,
        #[serde(default)]
        remediation: Option<String>,
        #[serde(default)]
        max_duration_ms: Option<u64>,
    },
    File {
        id: String,
        path: String,
        #[serde(default)]
        exists: Option<bool>,
        #[serde(default)]
        non_empty: Option<bool>,
        #[serde(default)]
        contains: Vec<String>,
        #[serde(default)]
        not_contains: Vec<String>,
        #[serde(default)]
        json_pointer_equals: BTreeMap<String, serde_json::Value>,
        #[serde(default)]
        when_changed: Vec<String>,
        #[serde(default)]
        always_run: Option<bool>,
        #[serde(default)]
        parallel: Option<bool>,
        #[serde(default)]
        depends_on: Vec<String>,
        #[serde(default)]
        uses_services: Vec<String>,
        #[serde(default)]
        tier: Option<ProbeTier>,
        #[serde(default)]
        heavy: bool,
        #[serde(default)]
        remediation: Option<String>,
        #[serde(default)]
        max_duration_ms: Option<u64>,
    },
    Sqlite {
        id: String,
        db_path: String,
        sql: String,
        #[serde(default)]
        expect_contains: Vec<String>,
        #[serde(default)]
        expect_equals: Option<String>,
        #[serde(default)]
        when_changed: Vec<String>,
        #[serde(default)]
        always_run: Option<bool>,
        #[serde(default)]
        parallel: Option<bool>,
        #[serde(default)]
        depends_on: Vec<String>,
        #[serde(default)]
        uses_services: Vec<String>,
        #[serde(default)]
        tier: Option<ProbeTier>,
        #[serde(default)]
        heavy: bool,
        #[serde(default)]
        remediation: Option<String>,
        #[serde(default)]
        max_duration_ms: Option<u64>,
    },
    RestartService {
        id: String,
        service: String,
        #[serde(default)]
        when_changed: Vec<String>,
        #[serde(default)]
        always_run: Option<bool>,
        #[serde(default)]
        parallel: Option<bool>,
        #[serde(default)]
        depends_on: Vec<String>,
        #[serde(default)]
        uses_services: Vec<String>,
        #[serde(default)]
        tier: Option<ProbeTier>,
        #[serde(default)]
        heavy: bool,
        #[serde(default)]
        remediation: Option<String>,
        #[serde(default)]
        max_duration_ms: Option<u64>,
    },
    BrowserDom {
        id: String,
        url: String,
        #[serde(default)]
        wait_ms: Option<u64>,
        /// Optional JavaScript expression/async IIFE evaluated via CDP after load.
        /// May mutate the DOM, trigger UI interactions, and return a string/JSON summary.
        #[serde(default)]
        eval_js: Option<String>,
        /// Reload the page after `eval_js` and wait for load before evaluating
        /// `post_reload_js` and `expect_contains` (proves client-side persistence!).
        #[serde(default)]
        reload_after_eval: Option<bool>,
        #[serde(default)]
        post_reload_js: Option<String>,
        #[serde(default)]
        expect_contains: Vec<String>,
        #[serde(default)]
        expect_not_contains: Vec<String>,
        #[serde(default)]
        forbid_console_errors: Option<bool>,
        #[serde(default)]
        timeout_ms: Option<u64>,
        #[serde(default)]
        when_changed: Vec<String>,
        #[serde(default)]
        always_run: Option<bool>,
        #[serde(default)]
        parallel: Option<bool>,
        #[serde(default)]
        depends_on: Vec<String>,
        #[serde(default)]
        uses_services: Vec<String>,
        #[serde(default)]
        tier: Option<ProbeTier>,
        #[serde(default)]
        heavy: bool,
        #[serde(default)]
        remediation: Option<String>,
        #[serde(default)]
        max_duration_ms: Option<u64>,
    },
    BrowserSweep {
        id: String,
        #[serde(default)]
        base_url: Option<String>,
        #[serde(default)]
        profile: Option<String>,
        #[serde(default)]
        routes: Vec<String>,
        #[serde(default)]
        routes_file: Option<String>,
        #[serde(default)]
        concurrency: Option<usize>,
        #[serde(default)]
        wait_ms: Option<u64>,
        #[serde(default)]
        network_idle_ms: Option<u64>,
        #[serde(default)]
        wait_for_selector: Option<String>,
        #[serde(default)]
        min_text_len: Option<usize>,
        #[serde(default)]
        forbid_console_errors: Option<bool>,
        #[serde(default)]
        forbid_http_status_gte: Option<u16>,
        #[serde(default)]
        forbid_failed_requests: Option<bool>,
        #[serde(default)]
        ignore_url_patterns: Vec<String>,
        #[serde(default)]
        forbid_text: Vec<String>,
        #[serde(default)]
        expect_contains: Vec<String>,
        #[serde(default)]
        check_canvas_non_blank: Option<bool>,
        #[serde(default)]
        max_request_ms: Option<u64>,
        #[serde(default)]
        forbid_stuck_text: Vec<String>,
        #[serde(default)]
        check_no_overlap: bool,
        #[serde(default)]
        check_no_clipped_overflow: bool,
        #[serde(default)]
        forbid_empty_cards: bool,
        #[serde(default)]
        visual_check_cmd: Option<String>,
        #[serde(default)]
        screenshot_on: Option<ScreenshotPolicy>,
        #[serde(default)]
        viewport_width: Option<u32>,
        #[serde(default)]
        viewport_height: Option<u32>,
        #[serde(default)]
        per_route_timeout_ms: Option<u64>,
        #[serde(default)]
        timeout_ms: Option<u64>,
        #[serde(default)]
        when_changed: Vec<String>,
        #[serde(default)]
        always_run: Option<bool>,
        #[serde(default)]
        parallel: Option<bool>,
        #[serde(default)]
        depends_on: Vec<String>,
        #[serde(default)]
        uses_services: Vec<String>,
        #[serde(default)]
        tier: Option<ProbeTier>,
        #[serde(default)]
        heavy: bool,
        #[serde(default)]
        remediation: Option<String>,
        #[serde(default)]
        max_duration_ms: Option<u64>,
    },
    BrowserFlow {
        id: String,
        #[serde(default)]
        base_url: Option<String>,
        #[serde(default)]
        profile: Option<String>,
        #[serde(default)]
        fresh_context: Option<bool>,
        #[serde(default)]
        steps: Vec<FlowStep>,
        #[serde(default)]
        cleanup_steps: Vec<FlowStep>,
        #[serde(default)]
        forbid_console_errors: Option<bool>,
        #[serde(default)]
        forbid_http_status_gte: Option<u16>,
        #[serde(default)]
        forbid_failed_requests: Option<bool>,
        #[serde(default)]
        ignore_url_patterns: Vec<String>,
        #[serde(default)]
        max_request_ms: Option<u64>,
        #[serde(default)]
        forbid_stuck_text: Vec<String>,
        #[serde(default)]
        check_no_overlap: bool,
        #[serde(default)]
        check_no_clipped_overflow: bool,
        #[serde(default)]
        forbid_empty_cards: bool,
        #[serde(default)]
        visual_check_cmd: Option<String>,
        #[serde(default)]
        screenshot_on: Option<ScreenshotPolicy>,
        #[serde(default)]
        viewport_width: Option<u32>,
        #[serde(default)]
        viewport_height: Option<u32>,
        #[serde(default)]
        timeout_ms: Option<u64>,
        #[serde(default)]
        when_changed: Vec<String>,
        #[serde(default)]
        always_run: Option<bool>,
        #[serde(default)]
        parallel: Option<bool>,
        #[serde(default)]
        depends_on: Vec<String>,
        #[serde(default)]
        uses_services: Vec<String>,
        #[serde(default)]
        tier: Option<ProbeTier>,
        #[serde(default)]
        heavy: bool,
        #[serde(default)]
        remediation: Option<String>,
        #[serde(default)]
        max_duration_ms: Option<u64>,
    },
    Tla {
        id: String,
        spec: String,
        config: String,
        #[serde(default)]
        workers: Option<u32>,
        #[serde(default)]
        timeout_ms: Option<u64>,
        #[serde(default)]
        when_changed: Vec<String>,
        #[serde(default)]
        always_run: Option<bool>,
        #[serde(default)]
        parallel: Option<bool>,
        #[serde(default)]
        depends_on: Vec<String>,
        #[serde(default)]
        uses_services: Vec<String>,
        #[serde(default)]
        tier: Option<ProbeTier>,
        #[serde(default)]
        heavy: bool,
        #[serde(default)]
        remediation: Option<String>,
        #[serde(default)]
        max_duration_ms: Option<u64>,
    },
    #[serde(rename = "mutation")]
    Mutation {
        id: String,
        cmd: String,
        #[serde(default)]
        cwd: Option<String>,
        #[serde(default)]
        env: BTreeMap<String, String>,
        #[serde(default)]
        timeout_secs: Option<u64>,
        #[serde(default)]
        timeout_ms: Option<u64>,
        /// Optional minimum mutation kill rate in `0.0..=1.0` (e.g. `0.8` = 80%).
        /// When omitted, pass/fail relies on the command exit code.
        #[serde(default)]
        min_kill_rate: Option<f64>,
        #[serde(default)]
        when_changed: Vec<String>,
        #[serde(default)]
        always_run: Option<bool>,
        #[serde(default)]
        parallel: Option<bool>,
        #[serde(default)]
        depends_on: Vec<String>,
        #[serde(default)]
        uses_services: Vec<String>,
        #[serde(default)]
        tier: Option<ProbeTier>,
        #[serde(default)]
        heavy: bool,
        #[serde(default)]
        remediation: Option<String>,
        #[serde(default)]
        max_duration_ms: Option<u64>,
    },
}

impl ProbeSpec {
    pub fn id(&self) -> &str {
        match self {
            ProbeSpec::Command { id, .. }
            | ProbeSpec::Http { id, .. }
            | ProbeSpec::Tcp { id, .. }
            | ProbeSpec::File { id, .. }
            | ProbeSpec::Sqlite { id, .. }
            | ProbeSpec::RestartService { id, .. }
            | ProbeSpec::BrowserDom { id, .. }
            | ProbeSpec::BrowserSweep { id, .. }
            | ProbeSpec::BrowserFlow { id, .. }
            | ProbeSpec::Tla { id, .. }
            | ProbeSpec::Mutation { id, .. } => id,
        }
    }

    pub fn kind_name(&self) -> &'static str {
        match self {
            ProbeSpec::Command { .. } => "command",
            ProbeSpec::Http { .. } => "http",
            ProbeSpec::Tcp { .. } => "tcp",
            ProbeSpec::File { .. } => "file",
            ProbeSpec::Sqlite { .. } => "sqlite",
            ProbeSpec::RestartService { .. } => "restart_service",
            ProbeSpec::BrowserDom { .. } => "browser_dom",
            ProbeSpec::BrowserSweep { .. } => "browser_sweep",
            ProbeSpec::BrowserFlow { .. } => "browser_flow",
            ProbeSpec::Tla { .. } => "tla",
            ProbeSpec::Mutation { .. } => "mutation",
        }
    }

    pub fn when_changed(&self) -> &[String] {
        match self {
            ProbeSpec::Command { when_changed, .. }
            | ProbeSpec::Http { when_changed, .. }
            | ProbeSpec::Tcp { when_changed, .. }
            | ProbeSpec::File { when_changed, .. }
            | ProbeSpec::Sqlite { when_changed, .. }
            | ProbeSpec::RestartService { when_changed, .. }
            | ProbeSpec::BrowserDom { when_changed, .. }
            | ProbeSpec::BrowserSweep { when_changed, .. }
            | ProbeSpec::BrowserFlow { when_changed, .. }
            | ProbeSpec::Tla { when_changed, .. }
            | ProbeSpec::Mutation { when_changed, .. } => when_changed,
        }
    }

    pub fn always_run(&self) -> Option<bool> {
        match self {
            ProbeSpec::Command { always_run, .. }
            | ProbeSpec::Http { always_run, .. }
            | ProbeSpec::Tcp { always_run, .. }
            | ProbeSpec::File { always_run, .. }
            | ProbeSpec::Sqlite { always_run, .. }
            | ProbeSpec::RestartService { always_run, .. }
            | ProbeSpec::BrowserDom { always_run, .. }
            | ProbeSpec::BrowserSweep { always_run, .. }
            | ProbeSpec::BrowserFlow { always_run, .. }
            | ProbeSpec::Tla { always_run, .. }
            | ProbeSpec::Mutation { always_run, .. } => *always_run,
        }
    }

    pub fn parallel(&self) -> Option<bool> {
        match self {
            ProbeSpec::Command { parallel, .. }
            | ProbeSpec::Http { parallel, .. }
            | ProbeSpec::Tcp { parallel, .. }
            | ProbeSpec::File { parallel, .. }
            | ProbeSpec::Sqlite { parallel, .. }
            | ProbeSpec::RestartService { parallel, .. }
            | ProbeSpec::BrowserDom { parallel, .. }
            | ProbeSpec::BrowserSweep { parallel, .. }
            | ProbeSpec::BrowserFlow { parallel, .. }
            | ProbeSpec::Tla { parallel, .. }
            | ProbeSpec::Mutation { parallel, .. } => *parallel,
        }
    }

    pub fn depends_on(&self) -> &[String] {
        match self {
            ProbeSpec::Command { depends_on, .. }
            | ProbeSpec::Http { depends_on, .. }
            | ProbeSpec::Tcp { depends_on, .. }
            | ProbeSpec::File { depends_on, .. }
            | ProbeSpec::Sqlite { depends_on, .. }
            | ProbeSpec::RestartService { depends_on, .. }
            | ProbeSpec::BrowserDom { depends_on, .. }
            | ProbeSpec::BrowserSweep { depends_on, .. }
            | ProbeSpec::BrowserFlow { depends_on, .. }
            | ProbeSpec::Tla { depends_on, .. }
            | ProbeSpec::Mutation { depends_on, .. } => depends_on,
        }
    }

    pub fn uses_services(&self) -> &[String] {
        match self {
            ProbeSpec::Command { uses_services, .. }
            | ProbeSpec::Http { uses_services, .. }
            | ProbeSpec::Tcp { uses_services, .. }
            | ProbeSpec::File { uses_services, .. }
            | ProbeSpec::Sqlite { uses_services, .. }
            | ProbeSpec::RestartService { uses_services, .. }
            | ProbeSpec::BrowserDom { uses_services, .. }
            | ProbeSpec::BrowserSweep { uses_services, .. }
            | ProbeSpec::BrowserFlow { uses_services, .. }
            | ProbeSpec::Tla { uses_services, .. }
            | ProbeSpec::Mutation { uses_services, .. } => uses_services,
        }
    }

    pub fn tier(&self) -> ProbeTier {
        self.explicit_tier().unwrap_or_default()
    }

    pub fn explicit_tier(&self) -> Option<ProbeTier> {
        match self {
            ProbeSpec::Command { tier, .. }
            | ProbeSpec::Http { tier, .. }
            | ProbeSpec::Tcp { tier, .. }
            | ProbeSpec::File { tier, .. }
            | ProbeSpec::Sqlite { tier, .. }
            | ProbeSpec::RestartService { tier, .. }
            | ProbeSpec::BrowserDom { tier, .. }
            | ProbeSpec::BrowserSweep { tier, .. }
            | ProbeSpec::BrowserFlow { tier, .. }
            | ProbeSpec::Tla { tier, .. }
            | ProbeSpec::Mutation { tier, .. } => *tier,
        }
    }

    pub fn heavy(&self) -> bool {
        match self {
            ProbeSpec::Command { heavy, .. }
            | ProbeSpec::Http { heavy, .. }
            | ProbeSpec::Tcp { heavy, .. }
            | ProbeSpec::File { heavy, .. }
            | ProbeSpec::Sqlite { heavy, .. }
            | ProbeSpec::RestartService { heavy, .. }
            | ProbeSpec::BrowserDom { heavy, .. }
            | ProbeSpec::BrowserSweep { heavy, .. }
            | ProbeSpec::BrowserFlow { heavy, .. }
            | ProbeSpec::Tla { heavy, .. }
            | ProbeSpec::Mutation { heavy, .. } => *heavy,
        }
    }

    pub fn remediation(&self) -> Option<&str> {
        let raw = match self {
            ProbeSpec::Command { remediation, .. }
            | ProbeSpec::Http { remediation, .. }
            | ProbeSpec::Tcp { remediation, .. }
            | ProbeSpec::File { remediation, .. }
            | ProbeSpec::Sqlite { remediation, .. }
            | ProbeSpec::RestartService { remediation, .. }
            | ProbeSpec::BrowserDom { remediation, .. }
            | ProbeSpec::BrowserSweep { remediation, .. }
            | ProbeSpec::BrowserFlow { remediation, .. }
            | ProbeSpec::Tla { remediation, .. }
            | ProbeSpec::Mutation { remediation, .. } => remediation.as_deref(),
        };
        raw.map(str::trim).filter(|s| !s.is_empty())
    }

    pub fn max_duration_ms(&self) -> Option<u64> {
        match self {
            ProbeSpec::Command {
                max_duration_ms, ..
            }
            | ProbeSpec::Http {
                max_duration_ms, ..
            }
            | ProbeSpec::Tcp {
                max_duration_ms, ..
            }
            | ProbeSpec::File {
                max_duration_ms, ..
            }
            | ProbeSpec::Sqlite {
                max_duration_ms, ..
            }
            | ProbeSpec::RestartService {
                max_duration_ms, ..
            }
            | ProbeSpec::BrowserDom {
                max_duration_ms, ..
            }
            | ProbeSpec::BrowserSweep {
                max_duration_ms, ..
            }
            | ProbeSpec::BrowserFlow {
                max_duration_ms, ..
            }
            | ProbeSpec::Tla {
                max_duration_ms, ..
            }
            | ProbeSpec::Mutation {
                max_duration_ms, ..
            } => *max_duration_ms,
        }
    }

    pub fn browser_profile_name(&self) -> Option<&str> {
        match self {
            ProbeSpec::BrowserSweep { profile, .. } | ProbeSpec::BrowserFlow { profile, .. } => {
                profile.as_deref()
            }
            _ => None,
        }
    }

    /// Returns `true` iff this probe explicitly opted into content-addressed
    /// caching (`cache = true` on a `Command` probe).
    pub fn cache_enabled(&self) -> bool {
        match self {
            ProbeSpec::Command { cache, .. } => cache.unwrap_or(false),
            _ => false,
        }
    }

    /// Returns the effective glob/file input closure for cache keying:
    /// explicit `inputs` if non-empty, otherwise falls back to `when_changed`
    /// (empty slice means fall back to full `workspace_digest`).
    pub fn cache_inputs(&self) -> &[String] {
        match self {
            ProbeSpec::Command {
                inputs,
                when_changed,
                ..
            } => {
                if !inputs.is_empty() {
                    inputs
                } else {
                    when_changed
                }
            }
            _ => &[],
        }
    }

    pub(crate) fn referenced_env_vars(&self) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        match self {
            ProbeSpec::Command {
                cmd,
                cwd,
                env,
                stdout_contains,
                stdout_not_contains,
                stderr_not_contains,
                ..
            } => {
                extract_placeholder_vars(cmd, &mut out);
                if let Some(cwd) = cwd {
                    extract_placeholder_vars(cwd, &mut out);
                }
                for val in env.values() {
                    extract_placeholder_vars(val, &mut out);
                }
                for s in stdout_contains
                    .iter()
                    .chain(stdout_not_contains)
                    .chain(stderr_not_contains)
                {
                    extract_placeholder_vars(s, &mut out);
                }
            }
            ProbeSpec::Http {
                url,
                headers,
                body,
                form,
                body_contains,
                body_not_contains,
                ..
            } => {
                extract_placeholder_vars(url, &mut out);
                for val in headers.values().chain(form.values()) {
                    extract_placeholder_vars(val, &mut out);
                }
                if let Some(body) = body {
                    extract_placeholder_vars(body, &mut out);
                }
                for s in body_contains.iter().chain(body_not_contains) {
                    extract_placeholder_vars(s, &mut out);
                }
            }
            ProbeSpec::Tcp {
                addr,
                send,
                expect_contains,
                ..
            } => {
                extract_placeholder_vars(addr, &mut out);
                if let Some(send) = send {
                    extract_placeholder_vars(send, &mut out);
                }
                if let Some(expect) = expect_contains {
                    extract_placeholder_vars(expect, &mut out);
                }
            }
            ProbeSpec::File {
                path,
                contains,
                not_contains,
                ..
            } => {
                extract_placeholder_vars(path, &mut out);
                for s in contains.iter().chain(not_contains) {
                    extract_placeholder_vars(s, &mut out);
                }
            }
            ProbeSpec::Sqlite {
                db_path,
                sql,
                expect_contains,
                expect_equals,
                ..
            } => {
                extract_placeholder_vars(db_path, &mut out);
                extract_placeholder_vars(sql, &mut out);
                for s in expect_contains {
                    extract_placeholder_vars(s, &mut out);
                }
                if let Some(eq) = expect_equals {
                    extract_placeholder_vars(eq, &mut out);
                }
            }
            ProbeSpec::RestartService { .. } => {}
            ProbeSpec::BrowserDom {
                url,
                eval_js,
                post_reload_js,
                expect_contains,
                expect_not_contains,
                ..
            } => {
                extract_placeholder_vars(url, &mut out);
                if let Some(js) = eval_js {
                    extract_placeholder_vars(js, &mut out);
                }
                if let Some(js) = post_reload_js {
                    extract_placeholder_vars(js, &mut out);
                }
                for s in expect_contains.iter().chain(expect_not_contains) {
                    extract_placeholder_vars(s, &mut out);
                }
            }
            ProbeSpec::BrowserSweep {
                base_url,
                routes,
                routes_file,
                wait_for_selector,
                ignore_url_patterns,
                forbid_text,
                expect_contains,
                forbid_stuck_text,
                visual_check_cmd,
                ..
            } => {
                if let Some(b) = base_url {
                    extract_placeholder_vars(b, &mut out);
                }
                if let Some(rf) = routes_file {
                    extract_placeholder_vars(rf, &mut out);
                }
                if let Some(sel) = wait_for_selector {
                    extract_placeholder_vars(sel, &mut out);
                }
                if let Some(cmd) = visual_check_cmd {
                    extract_placeholder_vars(cmd, &mut out);
                }
                for s in routes
                    .iter()
                    .chain(ignore_url_patterns)
                    .chain(forbid_text)
                    .chain(expect_contains)
                    .chain(forbid_stuck_text)
                {
                    extract_placeholder_vars(s, &mut out);
                }
            }
            ProbeSpec::BrowserFlow {
                base_url,
                steps,
                cleanup_steps,
                ignore_url_patterns,
                forbid_stuck_text,
                visual_check_cmd,
                ..
            } => {
                if let Some(b) = base_url {
                    extract_placeholder_vars(b, &mut out);
                }
                if let Some(cmd) = visual_check_cmd {
                    extract_placeholder_vars(cmd, &mut out);
                }
                for s in ignore_url_patterns.iter().chain(forbid_stuck_text) {
                    extract_placeholder_vars(s, &mut out);
                }
                for step in steps.iter().chain(cleanup_steps) {
                    extract_flow_step_vars(step, &mut out);
                }
            }
            ProbeSpec::Tla { spec, config, .. } => {
                extract_placeholder_vars(spec, &mut out);
                extract_placeholder_vars(config, &mut out);
            }
            ProbeSpec::Mutation { cmd, cwd, env, .. } => {
                extract_placeholder_vars(cmd, &mut out);
                if let Some(cwd) = cwd {
                    extract_placeholder_vars(cwd, &mut out);
                }
                for val in env.values() {
                    extract_placeholder_vars(val, &mut out);
                }
            }
        }
        out
    }
}

pub(crate) fn extract_profile_vars(profile: &BrowserProfileSpec, out: &mut BTreeSet<String>) {
    if let Some(ref b) = profile.base_url {
        extract_placeholder_vars(b, out);
    }
    for v in profile
        .headers
        .values()
        .chain(profile.local_storage.values())
    {
        extract_placeholder_vars(v, out);
    }
    for c in &profile.cookies {
        extract_placeholder_vars(&c.value, out);
        if let Some(ref u) = c.url {
            extract_placeholder_vars(u, out);
        }
    }
    if let Some(ref login) = profile.login_http {
        extract_placeholder_vars(&login.url, out);
        for v in login.headers.values().chain(login.form.values()) {
            extract_placeholder_vars(v, out);
        }
        if let Some(ref body) = login.body {
            extract_placeholder_vars(body, out);
        }
    }
    for step in &profile.login_steps {
        extract_flow_step_vars(step, out);
    }
}

fn extract_flow_step_vars(step: &FlowStep, out: &mut BTreeSet<String>) {
    match step {
        FlowStep::Goto { url, .. } => extract_placeholder_vars(url, out),
        FlowStep::Click { selector, .. } => extract_placeholder_vars(selector, out),
        FlowStep::Fill {
            selector, value, ..
        }
        | FlowStep::Select {
            selector, value, ..
        } => {
            extract_placeholder_vars(selector, out);
            extract_placeholder_vars(value, out);
        }
        FlowStep::Press { key, selector, .. } => {
            extract_placeholder_vars(key, out);
            if let Some(s) = selector {
                extract_placeholder_vars(s, out);
            }
        }
        FlowStep::WaitFor {
            selector,
            text,
            not_text,
            url_contains,
            ..
        } => {
            for s in [selector, text, not_text, url_contains]
                .into_iter()
                .flatten()
            {
                extract_placeholder_vars(s, out);
            }
        }
        FlowStep::Reload { .. } | FlowStep::Screenshot { .. } => {}
        FlowStep::AssertText { text, selector } | FlowStep::AssertNotText { text, selector } => {
            extract_placeholder_vars(text, out);
            if let Some(s) = selector {
                extract_placeholder_vars(s, out);
            }
        }
        FlowStep::AssertSelector { selector, .. } => extract_placeholder_vars(selector, out),
        FlowStep::AssertUrl {
            contains,
            equals,
            not_contains,
        } => {
            for s in [contains, equals, not_contains].into_iter().flatten() {
                extract_placeholder_vars(s, out);
            }
        }
        FlowStep::AssertCanvasNonBlank { selector } => {
            if let Some(s) = selector {
                extract_placeholder_vars(s, out);
            }
        }
        FlowStep::Eval {
            js,
            expect_contains,
            expect_equals,
        } => {
            extract_placeholder_vars(js, out);
            for s in [expect_contains, expect_equals].into_iter().flatten() {
                extract_placeholder_vars(s, out);
            }
        }
    }
}

/// Finds the matching closing `}` for a `${` opening at `open_brace_idx`,
/// supporting nested `${...}` expressions (e.g. `${env:TARGET:-http://127.0.0.1:${PORT}}`).
fn find_matching_brace(input: &str, open_brace_idx: usize) -> Option<usize> {
    let bytes = input.as_bytes();
    let mut depth = 0usize;
    let mut i = open_brace_idx;
    while i < bytes.len() {
        match bytes[i] {
            b'{' => depth += 1,
            b'}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

pub(crate) fn extract_placeholder_vars(input: &str, out: &mut BTreeSet<String>) {
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'$'
            && i + 1 < bytes.len()
            && bytes[i + 1] == b'{'
            && let Some(end_idx) = find_matching_brace(input, i + 1)
        {
            let expr = &input[i + 2..end_idx];
            if let Some(env_rest) = expr.strip_prefix("env:") {
                if let Some((var_name, fallback)) = env_rest.split_once(":-") {
                    if !var_name.trim().is_empty() {
                        out.insert(var_name.trim().to_string());
                    }
                    extract_placeholder_vars(fallback, out);
                } else if !env_rest.trim().is_empty() {
                    out.insert(env_rest.trim().to_string());
                }
            } else if !expr.is_empty() {
                out.insert(expr.to_string());
            }
            i = end_idx + 1;
            continue;
        }
        let ch = input[i..].chars().next().unwrap();
        i += ch.len_utf8();
    }
}

pub fn parse_manifest(text: &str) -> Result<VerifyManifest, String> {
    let manifest: VerifyManifest =
        toml::from_str(text).map_err(|e| format!("invalid `.riff/verify.toml`: {e}"))?;
    validate_manifest(&manifest)?;
    Ok(manifest)
}

pub fn validate_manifest(manifest: &VerifyManifest) -> Result<(), String> {
    if manifest.version != 1 {
        return Err(format!(
            "unsupported `.riff/verify.toml` version {} (expected 1)",
            manifest.version
        ));
    }
    if manifest.probes.is_empty() {
        return Err("`.riff/verify.toml` must define at least one `[[probes]]` entry".into());
    }

    let mut auto_port_vars = BTreeSet::new();
    let mut service_names = BTreeSet::new();
    for svc in &manifest.services {
        if svc.name.trim().is_empty() {
            return Err("service `name` cannot be empty".into());
        }
        if !service_names.insert(svc.name.as_str()) {
            return Err(format!("duplicate service name `{}`", svc.name));
        }
        if let Some(ref cwd) = svc.cwd {
            validate_relative_path(cwd, &format!("service `{}` cwd", svc.name))?;
        }
        if let Some(ref port_var) = svc.auto_port_var {
            validate_env_key(port_var, &format!("service `{}` auto_port_var", svc.name))?;
            if !auto_port_vars.insert(port_var.to_ascii_uppercase()) {
                return Err(format!("duplicate auto_port_var `{port_var}`"));
            }
        }
        if svc.port == Some(0) {
            return Err(format!("service `{}` `port` must be >= 1", svc.name));
        }
        for key in svc.env.keys() {
            validate_env_key(key, &format!("service `{}` env", svc.name))?;
        }
        if let Some(ref skip_var) = svc.skip_if_env_set {
            let trimmed = skip_var.trim();
            if trimmed.is_empty() || trimmed.contains('=') || trimmed.contains('\0') {
                return Err(format!(
                    "service `{}` has invalid `skip_if_env_set` env var `{skip_var}`",
                    svc.name
                ));
            }
        }
    }

    let mut profile_names = BTreeSet::new();
    for prof in &manifest.browser_profiles {
        if prof.name.trim().is_empty() {
            return Err("browser_profile `name` cannot be empty".into());
        }
        if !profile_names.insert(prof.name.as_str()) {
            return Err(format!("duplicate browser_profile name `{}`", prof.name));
        }
        if !prof.headers.is_empty() && prof.base_url.is_none() {
            return Err(format!(
                "browser_profile `{}` sets `headers` and must declare `base_url` to scope allowed header origins",
                prof.name
            ));
        }
        for (idx, step) in prof.login_steps.iter().enumerate() {
            step.validate(&format!(
                "browser_profile `{}` login_steps[{idx}]",
                prof.name
            ))?;
        }
    }

    if let Some(ref cov) = manifest.route_coverage {
        if cov.discovery_cmd.trim().is_empty() {
            return Err("`[route_coverage].discovery_cmd` cannot be empty".into());
        }
        if let Some(ref cwd) = cov.cwd {
            validate_relative_path(cwd, "route_coverage cwd")?;
        }
    }

    for key in manifest.env.keys() {
        validate_env_key(key, "manifest [env]")?;
        if auto_port_vars.contains(&key.to_ascii_uppercase()) {
            return Err(format!(
                "manifest [env] key `{key}` collides with a service `auto_port_var`"
            ));
        }
    }

    let mut probe_ids = BTreeSet::new();
    for probe in &manifest.probes {
        if probe.id().trim().is_empty() {
            return Err("probe `id` cannot be empty".into());
        }
        if probe.id() == "route_coverage" {
            return Err(
                "probe id `route_coverage` is reserved for the synthetic `[route_coverage]` check"
                    .into(),
            );
        }
        if !probe_ids.insert(probe.id()) {
            return Err(format!("duplicate probe id `{}`", probe.id()));
        }
        if matches!(probe.max_duration_ms(), Some(0)) {
            return Err(format!(
                "probe `{}` `max_duration_ms` must be > 0",
                probe.id()
            ));
        }
        match probe {
            ProbeSpec::Command {
                cwd,
                env,
                id,
                inputs,
                ..
            } => {
                if let Some(cwd) = cwd {
                    validate_relative_path(cwd, &format!("probe `{id}` cwd"))?;
                }
                for key in env.keys() {
                    validate_env_key(key, &format!("probe `{id}` env"))?;
                }
                for glob in inputs {
                    if glob.trim().is_empty() {
                        return Err(format!(
                            "probe `{id}` `inputs` cannot contain empty strings"
                        ));
                    }
                    validate_relative_path(glob, &format!("probe `{id}` inputs"))?;
                }
            }
            ProbeSpec::Mutation {
                id,
                cmd,
                cwd,
                env,
                timeout_secs,
                timeout_ms,
                min_kill_rate,
                ..
            } => {
                if cmd.trim().is_empty() {
                    return Err(format!("mutation probe `{id}` `cmd` cannot be empty"));
                }
                if let Some(cwd) = cwd {
                    validate_relative_path(cwd, &format!("probe `{id}` cwd"))?;
                }
                for key in env.keys() {
                    validate_env_key(key, &format!("probe `{id}` env"))?;
                }
                if matches!(timeout_secs, Some(0)) || matches!(timeout_ms, Some(0)) {
                    return Err(format!("mutation probe `{id}` timeouts must be > 0"));
                }
                if let Some(rate) = *min_kill_rate
                    && (!rate.is_finite() || !(0.0..=1.0).contains(&rate))
                {
                    return Err(format!(
                        "mutation probe `{id}` `min_kill_rate` must be between 0.0 and 1.0 (got {rate})"
                    ));
                }
            }
            ProbeSpec::RestartService { id, service, .. } => {
                if !service_names.contains(service.as_str()) {
                    return Err(format!(
                        "probe `{id}` references unknown service `{service}`"
                    ));
                }
            }
            ProbeSpec::Tla {
                id, spec, config, ..
            } => {
                validate_relative_path(spec, &format!("probe `{id}` spec"))?;
                validate_relative_path(config, &format!("probe `{id}` config"))?;
            }
            ProbeSpec::BrowserDom {
                id,
                expect_contains,
                expect_not_contains,
                ..
            } => {
                if expect_contains.iter().any(String::is_empty) {
                    return Err(format!(
                        "browser_dom probe `{id}` cannot contain empty strings in `expect_contains`"
                    ));
                }
                if expect_not_contains.iter().any(String::is_empty) {
                    return Err(format!(
                        "browser_dom probe `{id}` cannot contain empty strings in `expect_not_contains`"
                    ));
                }
            }
            ProbeSpec::BrowserSweep {
                id,
                profile,
                routes,
                routes_file,
                concurrency,
                per_route_timeout_ms,
                timeout_ms,
                forbid_text,
                expect_contains,
                max_request_ms,
                forbid_stuck_text,
                visual_check_cmd,
                ..
            } => {
                if let Some(prof_name) = profile
                    && !profile_names.contains(prof_name.as_str())
                {
                    return Err(format!(
                        "probe `{id}` references unknown browser_profile `{prof_name}`"
                    ));
                }
                if let Some(rf) = routes_file {
                    validate_relative_path(rf, &format!("probe `{id}` routes_file"))?;
                }
                if matches!(concurrency, Some(0)) {
                    return Err(format!(
                        "browser_sweep probe `{id}` concurrency must be >= 1"
                    ));
                }
                if matches!(per_route_timeout_ms, Some(0)) || matches!(timeout_ms, Some(0)) {
                    return Err(format!("browser_sweep probe `{id}` timeouts must be > 0"));
                }
                if matches!(max_request_ms, Some(0)) {
                    return Err(format!(
                        "browser_sweep probe `{id}` `max_request_ms` must be > 0"
                    ));
                }
                if expect_contains.iter().any(String::is_empty) {
                    return Err(format!(
                        "browser_sweep probe `{id}` cannot contain empty strings in `expect_contains`"
                    ));
                }
                if forbid_text.iter().any(String::is_empty) {
                    return Err(format!(
                        "browser_sweep probe `{id}` cannot contain empty strings in `forbid_text`"
                    ));
                }
                if forbid_stuck_text.iter().any(String::is_empty) {
                    return Err(format!(
                        "browser_sweep probe `{id}` cannot contain empty strings in `forbid_stuck_text`"
                    ));
                }
                if visual_check_cmd
                    .as_deref()
                    .is_some_and(|s| s.trim().is_empty())
                {
                    return Err(format!(
                        "browser_sweep probe `{id}` `visual_check_cmd` cannot be empty"
                    ));
                }
                if routes.is_empty() && routes_file.is_none() {
                    return Err(format!(
                        "browser_sweep probe `{id}` must specify `routes` or `routes_file`"
                    ));
                }
            }
            ProbeSpec::BrowserFlow {
                id,
                profile,
                steps,
                cleanup_steps,
                timeout_ms,
                max_request_ms,
                forbid_stuck_text,
                visual_check_cmd,
                ..
            } => {
                if let Some(prof_name) = profile
                    && !profile_names.contains(prof_name.as_str())
                {
                    return Err(format!(
                        "probe `{id}` references unknown browser_profile `{prof_name}`"
                    ));
                }
                if matches!(timeout_ms, Some(0)) {
                    return Err(format!("browser_flow probe `{id}` timeout_ms must be > 0"));
                }
                if matches!(max_request_ms, Some(0)) {
                    return Err(format!(
                        "browser_flow probe `{id}` `max_request_ms` must be > 0"
                    ));
                }
                if forbid_stuck_text.iter().any(String::is_empty) {
                    return Err(format!(
                        "browser_flow probe `{id}` cannot contain empty strings in `forbid_stuck_text`"
                    ));
                }
                if visual_check_cmd
                    .as_deref()
                    .is_some_and(|s| s.trim().is_empty())
                {
                    return Err(format!(
                        "browser_flow probe `{id}` `visual_check_cmd` cannot be empty"
                    ));
                }
                if steps.is_empty() {
                    return Err(format!(
                        "browser_flow probe `{id}` must specify at least one step"
                    ));
                }
                for (idx, step) in steps.iter().enumerate() {
                    step.validate(&format!("browser_flow `{id}` steps[{idx}]"))?;
                }
                for (idx, step) in cleanup_steps.iter().enumerate() {
                    step.validate(&format!("browser_flow `{id}` cleanup_steps[{idx}]"))?;
                }
            }
            _ => {}
        }
        for svc_name in probe.uses_services() {
            if !service_names.contains(svc_name.as_str()) {
                return Err(format!(
                    "probe `{}` references unknown service `{svc_name}` in `uses_services`",
                    probe.id()
                ));
            }
        }
    }

    let id_to_idx: BTreeMap<&str, usize> = manifest
        .probes
        .iter()
        .enumerate()
        .map(|(i, p)| (p.id(), i))
        .collect();
    for probe in &manifest.probes {
        for dep in probe.depends_on() {
            if dep == probe.id() {
                return Err(format!(
                    "probe `{}` has a cyclic `depends_on` reference to itself",
                    probe.id()
                ));
            }
            if !id_to_idx.contains_key(dep.as_str()) {
                return Err(format!(
                    "probe `{}` depends on unknown probe `{dep}`",
                    probe.id()
                ));
            }
        }
    }
    detect_depends_on_cycle(&manifest.probes, &id_to_idx)?;

    let mut obs_ids = BTreeSet::new();
    for src in &manifest.observability {
        validate_observability_source(src)?;
        if !obs_ids.insert(src.id.as_str()) {
            return Err(format!("duplicate observability source id `{}`", src.id));
        }
    }

    let mut canary_names = BTreeSet::new();
    for canary in &manifest.downstream_canaries {
        validate_downstream_canary(canary)?;
        if !canary_names.insert(canary.name.as_str()) {
            return Err(format!(
                "duplicate downstream canary name `{}`",
                canary.name
            ));
        }
    }

    Ok(())
}

/// Returns `true` iff `name` is a valid RFC 7230 HTTP header name (token chars only).
pub fn is_valid_http_header_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
}

/// Returns `true` iff `name` is a strict POSIX environment variable identifier
/// (`[A-Za-z_][A-Za-z0-9_]*`).
pub fn is_valid_env_var_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Rejects observability commands that attempt to interpolate host secrets,
/// embed literal credentials, dump environment tables, or read credential files.
pub fn validate_observability_command(cmd: &str, scope: &str) -> Result<(), String> {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return Err(format!("{scope} `cmd` cannot be empty"));
    }
    if trimmed.contains("${env:") {
        return Err(format!(
            "{scope} `cmd` cannot use `${{env:...}}` interpolation (prevents shell/env secret leakage)"
        ));
    }
    if redact_text(trimmed) != trimmed {
        return Err(format!(
            "{scope} `cmd` appears to embed a literal credential or secret"
        ));
    }

    static ENV_DUMP_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let env_dump_re = ENV_DUMP_RE.get_or_init(|| {
        regex::Regex::new(
            r"(?i)(?:(?:^|[;&|(]\s*)(?:printenv|(?:export|declare)\s+-[px]|env(?:\s*$|\s*[;&|)>]))|/proc/[^/\s]+/environ)",
        )
        .expect("observability env-dump regex")
    });
    if env_dump_re.is_match(trimmed) {
        return Err(format!(
            "{scope} `cmd` cannot dump process environment variables"
        ));
    }

    for token in trimmed.split(|c: char| {
        c.is_whitespace() || matches!(c, ';' | '|' | '&' | '<' | '>' | '(' | ')' | '`' | '=')
    }) {
        let cleaned = token.trim_matches(|c| matches!(c, '\'' | '"'));
        if !cleaned.is_empty() && is_credential_path(cleaned) {
            return Err(format!(
                "{scope} `cmd` references credential-bearing path `{cleaned}`"
            ));
        }
    }
    Ok(())
}

/// Static URL validation for `[[observability]]` `http_json` sources at manifest
/// parse time (before host-side `verify.browser.allowedHosts` is consulted).
pub fn validate_observability_url_static(raw: &str, scope: &str) -> Result<(), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("{scope} `url` cannot be empty"));
    }
    if redact_text(trimmed) != trimmed {
        return Err(format!(
            "{scope} `url` appears to embed a literal credential or secret (use `auth_env` instead)"
        ));
    }
    if trimmed.contains("${") {
        // Disallow `${env:...}` inside query parameters or URL userinfo.
        if let Some((_, query)) = trimmed.split_once('?')
            && query.contains("${env:")
        {
            return Err(format!(
                "{scope} `url` cannot interpolate `${{env:...}}` into query parameters (use `auth_env` header instead)"
            ));
        }
        return Ok(());
    }
    let parsed =
        Url::parse(trimmed).map_err(|e| format!("{scope} has invalid URL `{raw}`: {e}"))?;
    match parsed.scheme() {
        "http" | "https" => {}
        other => {
            return Err(format!(
                "{scope} URL `{raw}` uses unsupported scheme `{other}` (only http/https allowed)"
            ));
        }
    }
    if parsed.host_str().is_none() {
        return Err(format!("{scope} URL `{raw}` has no host"));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(format!(
            "{scope} URL `{raw}` must not embed credentials in userinfo (use `auth_env` instead)"
        ));
    }
    for (k, _) in parsed.query_pairs() {
        if is_credential_key(&k) {
            return Err(format!(
                "{scope} URL `{raw}` must not pass credential query parameter `{k}` (use `auth_env` header instead)"
            ));
        }
    }
    Ok(())
}

/// Runtime URL validator for read-only `http_json` observability sources.
///
/// Enforces:
/// - `http` or `https` scheme only
/// - no embedded URL userinfo credentials or credential query parameters
/// - target host must be loopback (`127.0.0.1`, `localhost`, `[::1]`) OR
///   explicitly listed in host-side `$RIFF_HOME/config.json` `verify.browser.allowedHosts`
pub fn validate_observability_url(raw: &str, settings: &BrowserSettings) -> Result<Url, String> {
    validate_observability_url_static(raw, "observability http_json")?;
    let trimmed = raw.trim();
    if trimmed.contains("${") {
        return Err(format!(
            "observability http_json URL `{raw}` contains unresolved placeholder"
        ));
    }
    let parsed =
        Url::parse(trimmed).map_err(|e| format!("invalid observability URL `{raw}`: {e}"))?;
    let Some(host) = parsed.host_str() else {
        return Err(format!("observability URL `{raw}` has no host"));
    };
    if is_loopback_host(host) {
        return Ok(parsed);
    }
    let port = parsed.port_or_known_default();
    if !settings.is_host_allowed(host, port) {
        return Err(format!(
            "observability URL `{raw}` targets non-loopback host `{host}` (port {port:?}) not listed in `$RIFF_HOME/config.json` `verify.browser.allowedHosts`"
        ));
    }
    Ok(parsed)
}

fn validate_observability_source(src: &ObservabilitySourceSpec) -> Result<(), String> {
    if src.id.trim().is_empty() {
        return Err("observability source `id` cannot be empty".into());
    }
    let scope = format!("observability source `{}` ({})", src.id, src.kind);
    if matches!(src.timeout_ms, Some(0)) {
        return Err(format!("{scope} `timeout_ms` must be > 0"));
    }
    if matches!(src.max_bytes, Some(0)) {
        return Err(format!("{scope} `max_bytes` must be > 0"));
    }
    if let Some(ref header) = src.auth_header {
        if src.kind != ObservabilitySourceKind::HttpJson {
            return Err(format!(
                "{scope} cannot set `auth_header` (only supported for `http_json`)"
            ));
        }
        if !is_valid_http_header_name(header) {
            return Err(format!(
                "{scope} has invalid `auth_header` `{header}` (must be a bare HTTP header name such as `Authorization`, never a header value or secret)"
            ));
        }
    }
    if let Some(ref env_name) = src.auth_env {
        if src.kind != ObservabilitySourceKind::HttpJson {
            return Err(format!(
                "{scope} cannot set `auth_env` (only supported for `http_json`)"
            ));
        }
        if !is_valid_env_var_name(env_name) {
            return Err(format!(
                "{scope} has invalid `auth_env` `{env_name}` (must be a bare env var identifier `[A-Za-z_][A-Za-z0-9_]*`)"
            ));
        }
        validate_env_key(env_name, &format!("{scope} auth_env"))?;
    }

    match src.kind {
        ObservabilitySourceKind::BrowserReport => {
            if src.cmd.is_some() || src.url.is_some() {
                return Err(format!("{scope} cannot set `cmd` or `url`"));
            }
            if let Some(ref rel) = src.path {
                if rel.trim().is_empty() {
                    return Err(format!("{scope} `path` cannot be empty"));
                }
                validate_relative_path(rel, &format!("{scope} path"))?;
                if is_credential_path(rel) {
                    return Err(format!("{scope} refuses credential-bearing path `{rel}`"));
                }
            }
        }
        ObservabilitySourceKind::LogFile => {
            if src.cmd.is_some() || src.url.is_some() {
                return Err(format!("{scope} cannot set `cmd` or `url`"));
            }
            let Some(ref rel) = src.path else {
                return Err(format!("{scope} requires `path`"));
            };
            if rel.trim().is_empty() {
                return Err(format!("{scope} `path` cannot be empty"));
            }
            validate_relative_path(rel, &format!("{scope} path"))?;
            if is_credential_path(rel) {
                return Err(format!("{scope} refuses credential-bearing path `{rel}`"));
            }
        }
        ObservabilitySourceKind::Command => {
            if src.path.is_some() || src.url.is_some() {
                return Err(format!("{scope} cannot set `path` or `url`"));
            }
            let Some(ref cmd) = src.cmd else {
                return Err(format!("{scope} requires `cmd`"));
            };
            validate_observability_command(cmd, &scope)?;
        }
        ObservabilitySourceKind::HttpJson => {
            if src.path.is_some() || src.cmd.is_some() {
                return Err(format!("{scope} cannot set `path` or `cmd`"));
            }
            let Some(ref url) = src.url else {
                return Err(format!("{scope} requires `url`"));
            };
            validate_observability_url_static(url, &scope)?;
        }
    }
    Ok(())
}

fn validate_downstream_canary(canary: &DownstreamCanarySpec) -> Result<(), String> {
    if canary.name.trim().is_empty() {
        return Err("downstream canary `name` cannot be empty".into());
    }
    let scope = format!("downstream canary `{}`", canary.name);
    if canary.repo_dir.trim().is_empty() || canary.repo_dir.contains('\0') {
        return Err(format!("{scope} `repo_dir` cannot be empty or contain NUL"));
    }
    if canary.cmd.trim().is_empty() {
        return Err(format!("{scope} `cmd` cannot be empty"));
    }
    if canary
        .pack_cmd
        .as_deref()
        .is_some_and(|s| s.trim().is_empty())
    {
        return Err(format!("{scope} `pack_cmd` cannot be empty"));
    }
    if matches!(canary.timeout_ms, Some(0)) {
        return Err(format!("{scope} `timeout_ms` must be > 0"));
    }
    for key in canary.env.keys() {
        validate_env_key(key, &format!("{scope} env"))?;
    }
    if canary.when_changed.iter().any(|g| g.trim().is_empty()) {
        return Err(format!(
            "{scope} `when_changed` cannot contain empty strings"
        ));
    }
    Ok(())
}

fn detect_depends_on_cycle(
    probes: &[ProbeSpec],
    id_to_idx: &BTreeMap<&str, usize>,
) -> Result<(), String> {
    // 0 = unvisited, 1 = visiting (on recursion stack), 2 = visited
    let mut state = vec![0u8; probes.len()];
    let mut stack: Vec<usize> = Vec::new();

    fn dfs(
        u: usize,
        probes: &[ProbeSpec],
        id_to_idx: &BTreeMap<&str, usize>,
        state: &mut [u8],
        stack: &mut Vec<usize>,
    ) -> Result<(), String> {
        state[u] = 1;
        stack.push(u);
        for dep in probes[u].depends_on() {
            if let Some(&v) = id_to_idx.get(dep.as_str()) {
                if state[v] == 1 {
                    let cycle_start = stack.iter().position(|&n| n == v).unwrap_or(0);
                    let mut chain: Vec<&str> = stack[cycle_start..]
                        .iter()
                        .map(|&i| probes[i].id())
                        .collect();
                    chain.push(probes[v].id());
                    return Err(format!(
                        "circular `depends_on` dependency detected: {}",
                        chain.join(" -> ")
                    ));
                }
                if state[v] == 0 {
                    dfs(v, probes, id_to_idx, state, stack)?;
                }
            }
        }
        stack.pop();
        state[u] = 2;
        Ok(())
    }

    for i in 0..probes.len() {
        if state[i] == 0 {
            dfs(i, probes, id_to_idx, &mut state, &mut stack)?;
        }
    }
    Ok(())
}

/// Rejects dangerous dynamic-loader / shell-hook / reserved riff environment variables
/// inside `.riff/verify.toml` so harnesses cannot hijack process loading or riff state.
pub fn validate_env_key(key: &str, scope: &str) -> Result<(), String> {
    let trimmed = key.trim();
    if trimmed.is_empty() || trimmed.contains('=') || trimmed.contains('\0') {
        return Err(format!("invalid env var name `{key}` in {scope}"));
    }
    let upper = trimmed.to_ascii_uppercase();
    let forbidden_exact = [
        "BASH_ENV",
        "ENV",
        "PROMPT_COMMAND",
        "GIT_SSH_COMMAND",
        "GIT_EXEC_PATH",
        "GIT_TEMPLATE_DIR",
        "JAVA_TOOL_OPTIONS",
        "_JAVA_OPTIONS",
        "NODE_OPTIONS",
        "PYTHONSTARTUP",
        "RIFF_HOME",
        "RIFF_VERIFY_SCRATCH",
        "RIFF_WORKSPACE_ROOT",
        "RIFF_HARNESS_DIR",
        "RIFF_VERIFY_RUN",
        "RIFF_TARGET_URL",
        "RIFF_CHROME_BIN",
        "RIFF_BROWSER_MODE",
        "RIFF_CDP_URL",
        "RIFF_CANARY_PACKAGE_DIR",
        "RIFF_UPSTREAM_ROOT",
        "RIFF_OBSERVE_READONLY",
        "TLA2TOOLS",
    ];
    if upper.starts_with("LD_")
        || upper.starts_with("DYLD_")
        || forbidden_exact.contains(&upper.as_str())
    {
        return Err(format!(
            "forbidden or reserved environment variable `{key}` in {scope}"
        ));
    }
    Ok(())
}

pub fn validate_relative_path(rel: &str, label: &str) -> Result<(), String> {
    let path = Path::new(rel);
    if path.is_absolute() {
        return Err(format!(
            "{label} `{rel}` must be relative to workspace root"
        ));
    }
    for comp in path.components() {
        if matches!(comp, std::path::Component::ParentDir) {
            return Err(format!(
                "{label} `{rel}` cannot escape workspace root with `..`"
            ));
        }
    }
    Ok(())
}

/// Validates that an HTTP or Browser probe target points strictly to loopback
/// (`127.0.0.1`, `localhost`, `[::1]`) so untrusted manifests cannot trigger SSRF.
pub fn validate_loopback_url(raw: &str) -> Result<Url, String> {
    let parsed = Url::parse(raw).map_err(|e| format!("invalid URL `{raw}`: {e}"))?;
    match parsed.scheme() {
        "http" | "https" => {}
        other => {
            return Err(format!(
                "probe URL `{raw}` uses unsupported scheme `{other}` (only loopback http/https allowed)"
            ));
        }
    }
    let Some(host) = parsed.host_str() else {
        return Err(format!("probe URL `{raw}` has no host"));
    };
    if !is_loopback_host(host) {
        return Err(format!(
            "probe URL `{raw}` targets non-loopback host `{host}` (probes may only contact 127.0.0.1, localhost, or [::1])"
        ));
    }
    Ok(parsed)
}

pub fn validate_loopback_tcp_addr(raw: &str) -> Result<String, String> {
    // Use non-special `tcp://` scheme so `Url::port()` does not strip default port 80.
    let url = Url::parse(&format!("tcp://{raw}"))
        .map_err(|e| format!("invalid TCP address `{raw}`: {e}"))?;
    let Some(host) = url.host_str() else {
        return Err(format!("TCP address `{raw}` has no host"));
    };
    let Some(port) = url.port() else {
        return Err(format!("TCP address `{raw}` has no port"));
    };
    if !is_loopback_host(host) {
        return Err(format!(
            "TCP probe `{raw}` targets non-loopback host `{host}` (only 127.0.0.1, localhost, or [::1] allowed)"
        ));
    }
    Ok(format!("{host}:{port}"))
}

pub fn is_loopback_host(host: &str) -> bool {
    let trimmed = host.trim_start_matches('[').trim_end_matches(']');
    if trimmed.eq_ignore_ascii_case("localhost") {
        return true;
    }
    trimmed.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// Interpolates `${VAR}` placeholders from `vars` (leaves unknown placeholders intact).
/// Also expands `${env:VAR}` and `${env:VAR:-fallback}` (checking `vars` first,
/// then host `std::env::var`) without recording secrets.
pub fn interpolate(input: &str, vars: &BTreeMap<String, String>) -> String {
    let mut ignored = Vec::new();
    interpolate_with_secrets(input, vars, &mut ignored)
}

/// Records sensitive components from a URL string (userinfo password and
/// query values >= 4 chars) without redacting bare `http(s)://host[:port]` origins.
pub fn record_url_secret_components(raw: &str, secrets: &mut Vec<String>) {
    let Ok(url) = Url::parse(raw) else {
        return;
    };
    if let Some(pass) = url.password()
        && pass.len() >= 4
        && !secrets.iter().any(|s| s == pass)
    {
        secrets.push(pass.to_string());
    }
    for (_, qval) in url.query_pairs() {
        if qval.len() >= 4 && !secrets.iter().any(|s| s == qval.as_ref()) {
            secrets.push(qval.into_owned());
        }
    }
}

fn is_bare_http_origin(raw: &str) -> bool {
    let Ok(url) = Url::parse(raw) else {
        return false;
    };
    matches!(url.scheme(), "http" | "https")
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
        && (url.path().is_empty() || url.path() == "/")
}

/// Interpolates `${VAR}`, `${env:VAR}`, and `${env:VAR:-fallback}`, recording
/// host environment values read via `${env:...}` into `secrets` so receipts,
/// probe logs, and browser reports automatically redact them. Bare `http(s)://host[:port]`
/// origins (including `RIFF_TARGET_URL`) keep their origin readable while still
/// recording any embedded URL password or query-value secrets.
pub fn interpolate_with_secrets(
    input: &str,
    vars: &BTreeMap<String, String>,
    secrets: &mut Vec<String>,
) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'$'
            && i + 1 < bytes.len()
            && bytes[i + 1] == b'{'
            && let Some(end_idx) = find_matching_brace(input, i + 1)
        {
            let expr = &input[i + 2..end_idx];
            if let Some(env_rest) = expr.strip_prefix("env:") {
                let (var_name, fallback) = match env_rest.split_once(":-") {
                    Some((k, fb)) => (k.trim(), Some(fb)),
                    None => (env_rest.trim(), None),
                };
                let resolved = vars
                    .get(var_name)
                    .filter(|v| !v.is_empty())
                    .cloned()
                    .or_else(|| {
                        std::env::var(var_name)
                            .ok()
                            .filter(|v| !v.is_empty())
                            .inspect(|val| {
                                record_url_secret_components(val, secrets);
                                let skip_whole = var_name.eq_ignore_ascii_case("RIFF_TARGET_URL")
                                    || is_bare_http_origin(val);
                                if !skip_whole && val.len() >= 4 && !secrets.contains(val) {
                                    secrets.push(val.clone());
                                }
                            })
                    });
                if let Some(val) = resolved {
                    out.push_str(&val);
                } else if let Some(fb) = fallback {
                    out.push_str(&interpolate_with_secrets(fb, vars, secrets));
                } else {
                    out.push_str(&input[i..=end_idx]);
                }
            } else if let Some(val) = vars.get(expr) {
                out.push_str(val);
            } else {
                out.push_str(&input[i..=end_idx]);
            }
            i = end_idx + 1;
            continue;
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Auto-detects the repository stack and generates a starter `.riff/verify.toml`.
pub fn detect_starter_manifest(workspace_root: &Path) -> String {
    detect_starter_manifest_with_options(workspace_root, false)
}

/// Auto-detects the repository stack and generates a starter `.riff/verify.toml`,
/// optionally appending deterministic stack-appropriate architecture-fitness probes.
pub fn detect_starter_manifest_with_options(workspace_root: &Path, with_fitness: bool) -> String {
    if workspace_root.join("Cargo.toml").exists() {
        let mut out = r#"version = 1
timeout_secs = 180

[[probes]]
id = "cargo-test"
kind = "command"
cmd = "cargo test --workspace -j 4 -- --test-threads=4"
expect_exit = 0
"#
        .to_string();
        if with_fitness {
            out.push_str(
                r#"
[[probes]]
id = "arch-rust-fmt"
kind = "command"
cmd = "cargo fmt --all --check"
expect_exit = 0
when_changed = ["**/*.rs", "Cargo.toml"]
parallel = true
tier = "fast"
remediation = "Run `cargo fmt --all` to restore canonical Rust formatting."

[[probes]]
id = "arch-rust-workspace"
kind = "command"
cmd = "cargo check --workspace --all-targets"
expect_exit = 0
when_changed = ["**/*.rs", "Cargo.toml", "Cargo.lock"]
tier = "fast"
remediation = "Fix workspace dependency cycles or broken compilation targets reported by `cargo check --workspace --all-targets`."
"#,
            );
        }
        return out;
    }
    if workspace_root.join("go.mod").exists() {
        let mut out = r#"version = 1
timeout_secs = 120

[[probes]]
id = "go-test"
kind = "command"
cmd = "go test ./..."
expect_exit = 0
"#
        .to_string();
        if with_fitness {
            out.push_str(
                r#"
[[probes]]
id = "arch-go-vet"
kind = "command"
cmd = "go vet ./..."
expect_exit = 0
when_changed = ["**/*.go", "go.mod"]
parallel = true
tier = "fast"
remediation = "Fix static analysis and package-boundary issues reported by `go vet ./...`."
"#,
            );
        }
        return out;
    }
    if workspace_root.join("pyproject.toml").exists()
        || workspace_root.join("pytest.ini").exists()
        || workspace_root.join("setup.py").exists()
    {
        let mut out = r#"version = 1
timeout_secs = 120

[[probes]]
id = "pytest"
kind = "command"
cmd = "python3 -m pytest -q"
expect_exit = 0
"#
        .to_string();
        if with_fitness {
            out.push_str(&detect_python_fitness_probes(workspace_root));
        }
        return out;
    }
    if workspace_root.join("package.json").exists() {
        let mut out = r#"version = 1
timeout_secs = 120

[[probes]]
id = "npm-test"
kind = "command"
cmd = "npm test"
expect_exit = 0
"#
        .to_string();
        if with_fitness {
            out.push_str(&detect_node_fitness_probes(workspace_root));
        }
        return out;
    }
    r#"version = 1
timeout_secs = 60

[[probes]]
id = "smoke"
kind = "command"
cmd = "echo 'configure real verification probes in .riff/verify.toml'"
expect_exit = 0
"#
    .to_string()
}

fn detect_python_fitness_probes(workspace_root: &Path) -> String {
    let pyproject_text = std::fs::read_to_string(workspace_root.join("pyproject.toml"))
        .unwrap_or_default()
        .to_ascii_lowercase();

    let has_import_linter = workspace_root.join(".importlinter").exists()
        || pyproject_text.contains("[tool.importlinter]")
        || pyproject_text.contains("import-linter")
        || pyproject_text.contains("import_linter");
    let has_ruff = workspace_root.join("ruff.toml").exists()
        || workspace_root.join(".ruff.toml").exists()
        || pyproject_text.contains("[tool.ruff]")
        || pyproject_text.contains("ruff");

    let mut out = String::new();
    if has_ruff || !has_import_linter {
        out.push_str(
            r#"
[[probes]]
id = "arch-python-ruff"
kind = "command"
cmd = "ruff check ."
expect_exit = 0
when_changed = ["**/*.py", "pyproject.toml"]
parallel = true
tier = "fast"
remediation = "Fix lint and import-hygiene violations reported by `ruff check .`."
"#,
        );
    }
    if has_import_linter {
        out.push_str(
            r#"
[[probes]]
id = "arch-python-import-linter"
kind = "command"
cmd = "lint-imports"
expect_exit = 0
when_changed = ["**/*.py", "pyproject.toml", ".importlinter"]
parallel = true
tier = "fast"
remediation = "Fix layer-boundary violations reported by `lint-imports`."
"#,
        );
    }
    out
}

fn detect_node_fitness_probes(workspace_root: &Path) -> String {
    let pm = if workspace_root.join("pnpm-lock.yaml").exists() {
        "pnpm"
    } else if workspace_root.join("yarn.lock").exists() {
        "yarn"
    } else if workspace_root.join("bun.lock").exists() || workspace_root.join("bun.lockb").exists()
    {
        "bun"
    } else {
        "npm"
    };

    let pkg_json: Option<serde_json::Value> =
        std::fs::read_to_string(workspace_root.join("package.json"))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok());

    let scripts = pkg_json
        .as_ref()
        .and_then(|v| v.get("scripts"))
        .and_then(|v| v.as_object());

    for candidate in [
        "fitness",
        "lint:architecture",
        "lint:arch",
        "arch",
        "depcruise",
        "check:deps",
    ] {
        if scripts.is_some_and(|s| s.contains_key(candidate)) {
            let cmd = if pm == "pnpm" && candidate == "fitness" {
                "pnpm fitness".to_string()
            } else {
                format!("{pm} run {candidate}")
            };
            return format!(
                r#"
[[probes]]
id = "arch-node-fitness"
kind = "command"
cmd = "{cmd}"
expect_exit = 0
when_changed = ["src/**", "package.json"]
parallel = true
tier = "fast"
remediation = "Fix architecture-fitness violations reported by `{cmd}`."
"#
            );
        }
    }

    let depcruise_config = [
        ".dependency-cruiser.js",
        ".dependency-cruiser.cjs",
        ".dependency-cruiser.mjs",
        ".dependency-cruiser.json",
    ]
    .into_iter()
    .find(|name| workspace_root.join(name).exists());

    let has_depcruise_dep = pkg_json.as_ref().is_some_and(|v| {
        ["devDependencies", "dependencies"].iter().any(|section| {
            v.get(*section)
                .and_then(|m| m.as_object())
                .is_some_and(|m| m.contains_key("dependency-cruiser"))
        })
    });

    if let Some(cfg) = depcruise_config {
        return format!(
            r#"
[[probes]]
id = "arch-node-depcruise"
kind = "command"
cmd = "npx --no-install depcruise --config {cfg} src"
expect_exit = 0
when_changed = ["src/**", "{cfg}", "package.json"]
parallel = true
tier = "fast"
remediation = "Fix module dependency or cycle violations reported by `depcruise`."
"#
        );
    }

    if has_depcruise_dep {
        return r#"
[[probes]]
id = "arch-node-depcruise"
kind = "command"
cmd = "npx --no-install depcruise --validate src"
expect_exit = 0
when_changed = ["src/**", "package.json"]
parallel = true
tier = "fast"
remediation = "Fix module dependency or cycle violations reported by `depcruise`."
"#
        .to_string();
    }

    if workspace_root.join("tsconfig.json").exists() {
        return r#"
[[probes]]
id = "arch-node-depcruise"
kind = "command"
cmd = "npx --no-install tsc --noEmit"
expect_exit = 0
when_changed = ["src/**", "tsconfig.json", "package.json"]
parallel = true
tier = "fast"
remediation = "Fix TypeScript boundary/type errors (or install `dependency-cruiser` and configure a `fitness` script)."
"#
        .to_string();
    }

    r#"
[[probes]]
id = "arch-node-depcruise"
kind = "command"
cmd = "npx --no-install depcruise src"
expect_exit = 0
when_changed = ["src/**", "package.json"]
parallel = true
tier = "fast"
remediation = "Install `dependency-cruiser` or add a `fitness` script in `package.json` to enforce module boundaries."
"#
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_validator_allows_localhost_and_rejects_external_or_private_lan_hosts() {
        assert!(validate_loopback_url("http://127.0.0.1:8080/health").is_ok());
        assert!(validate_loopback_url("http://localhost:3000/").is_ok());
        assert!(validate_loopback_url("http://[::1]:5000/api").is_ok());

        assert!(validate_loopback_url("https://example.com/hook").is_err());
        assert!(validate_loopback_url("http://10.144.0.3:8080/admin").is_err());
        assert!(validate_loopback_url("http://169.254.169.254/latest/meta-data").is_err());
        assert!(validate_loopback_url("file:///etc/passwd").is_err());
        assert!(validate_loopback_tcp_addr("192.168.1.1:6379").is_err());
        assert!(validate_loopback_tcp_addr("127.0.0.1:6379").is_ok());
        assert_eq!(
            validate_loopback_tcp_addr("127.0.0.1:80").unwrap(),
            "127.0.0.1:80"
        );
    }

    #[test]
    fn manifest_rejects_dangerous_and_reserved_env_vars() {
        for bad in [
            "LD_PRELOAD",
            "DYLD_INSERT_LIBRARIES",
            "BASH_ENV",
            "RIFF_HOME",
            "GIT_SSH_COMMAND",
        ] {
            let src = format!(
                "version = 1\n[env]\n{bad} = \"x\"\n[[probes]]\nid = \"p\"\nkind = \"command\"\ncmd = \"true\"\n"
            );
            assert!(parse_manifest(&src).is_err(), "{bad} should be rejected");
        }
    }

    #[test]
    fn manifest_interpolation_and_validation_work() {
        let mut vars = BTreeMap::new();
        vars.insert("PORT".into(), "43123".into());
        assert_eq!(
            interpolate("http://127.0.0.1:${PORT}/items", &vars),
            "http://127.0.0.1:43123/items"
        );

        let toml_src = r#"
version = 1
[[services]]
name = "api"
command = "python3 -m http.server ${PORT}"
auto_port_var = "PORT"
ready_url = "http://127.0.0.1:${PORT}/"

[[probes]]
id = "check-root"
kind = "http"
url = "http://127.0.0.1:${PORT}/"
expect_status = 200

[[probes]]
id = "restart-api"
kind = "restart_service"
service = "api"
"#;
        let parsed = parse_manifest(toml_src).unwrap();
        assert_eq!(parsed.services.len(), 1);
        assert_eq!(parsed.probes.len(), 2);
        assert_eq!(parsed.max_parallel_probes, None);
        assert!(parsed.services[0].when_changed.is_empty());
        assert_eq!(parsed.probes[0].tier(), ProbeTier::Fast);
        assert!(parsed.probes[0].when_changed().is_empty());
        assert!(parsed.probes[0].depends_on().is_empty());
        assert!(parsed.probes[0].uses_services().is_empty());
        assert_eq!(parsed.probes[0].always_run(), None);
        assert_eq!(parsed.probes[0].parallel(), None);
    }

    #[test]
    fn manifest_parses_incremental_and_parallel_fields_across_variants() {
        let toml_src = r#"
version = 1
max_parallel_probes = 3
min_free_mem_gb = 4

[[services]]
name = "api"
command = "python3 -m http.server ${PORT}"
auto_port_var = "PORT"
when_changed = ["backend/**"]

[[probes]]
id = "lint"
kind = "command"
cmd = "true"
when_changed = ["backend/**/*.py"]
always_run = false
parallel = true
tier = "fast"

[[probes]]
id = "check-api"
kind = "http"
url = "http://127.0.0.1:${PORT}/health"
depends_on = ["lint"]
uses_services = ["api"]
tier = "full"
heavy = true
always_run = true
"#;
        let parsed = parse_manifest(toml_src).unwrap();
        assert_eq!(parsed.max_parallel_probes, Some(3));
        assert_eq!(parsed.min_free_mem_gb, Some(4));
        assert_eq!(parsed.services[0].when_changed, vec!["backend/**"]);
        assert_eq!(parsed.probes[0].when_changed(), &["backend/**/*.py"]);
        assert_eq!(parsed.probes[0].always_run(), Some(false));
        assert_eq!(parsed.probes[0].parallel(), Some(true));
        assert_eq!(parsed.probes[0].tier(), ProbeTier::Fast);
        assert!(!parsed.probes[0].heavy());
        assert_eq!(parsed.probes[1].depends_on(), &["lint"]);
        assert_eq!(parsed.probes[1].uses_services(), &["api"]);
        assert_eq!(parsed.probes[1].tier(), ProbeTier::Full);
        assert!(parsed.probes[1].heavy());
        assert_eq!(parsed.probes[1].always_run(), Some(true));
    }

    #[test]
    fn manifest_rejects_unknown_depends_on_cycles_and_unknown_uses_services() {
        let unknown_dep = r#"
version = 1
[[probes]]
id = "a"
kind = "command"
cmd = "true"
depends_on = ["missing"]
"#;
        let err = parse_manifest(unknown_dep).unwrap_err();
        assert!(err.contains("unknown probe `missing`"), "{err}");

        let self_cycle = r#"
version = 1
[[probes]]
id = "a"
kind = "command"
cmd = "true"
depends_on = ["a"]
"#;
        let err = parse_manifest(self_cycle).unwrap_err();
        assert!(err.contains("cyclic `depends_on`"), "{err}");

        let three_cycle = r#"
version = 1
[[probes]]
id = "a"
kind = "command"
cmd = "true"
depends_on = ["b"]

[[probes]]
id = "b"
kind = "command"
cmd = "true"
depends_on = ["c"]

[[probes]]
id = "c"
kind = "command"
cmd = "true"
depends_on = ["a"]
"#;
        let err = parse_manifest(three_cycle).unwrap_err();
        assert!(err.contains("circular `depends_on`"), "{err}");

        let unknown_svc = r#"
version = 1
[[probes]]
id = "a"
kind = "command"
cmd = "true"
uses_services = ["ghost"]
"#;
        let err = parse_manifest(unknown_svc).unwrap_err();
        assert!(
            err.contains("unknown service `ghost` in `uses_services`"),
            "{err}"
        );
    }

    #[test]
    fn manifest_validates_browser_profiles_sweep_flow_route_coverage_and_nested_env_interpolation()
    {
        let valid = r#"
version = 1

[[services]]
name = "app"
command = "node server.js"
auto_port_var = "APP_PORT"
skip_if_env_set = "RIFF_TARGET_URL"

[[browser_profiles]]
name = "admin"
base_url = "${env:RIFF_TARGET_URL:-http://127.0.0.1:${APP_PORT}}"

[route_coverage]
discovery_cmd = "node scripts/routes.mjs"
ignore_routes = ["/share/:token"]

[[probes]]
id = "sweep-admin"
kind = "browser_sweep"
profile = "admin"
routes = ["/admin/overview"]
concurrency = 4
tier = "fast"

[[probes]]
id = "flow-admin"
kind = "browser_flow"
profile = "admin"
steps = [
  { action = "goto", url = "/admin/overview" },
  { action = "assert_text", text = "Overview" }
]
"#;
        let parsed = parse_manifest(valid).unwrap();
        assert_eq!(parsed.browser_profiles.len(), 1);
        assert!(parsed.route_coverage.is_some());
        assert_eq!(parsed.probes[0].kind_name(), "browser_sweep");
        assert_eq!(parsed.probes[1].kind_name(), "browser_flow");

        let mut vars = BTreeMap::new();
        vars.insert("APP_PORT".into(), "45678".into());
        let mut secrets = Vec::new();
        assert_eq!(
            interpolate_with_secrets(
                "${env:RIFF_UNSET_TARGET_FOR_TEST:-http://127.0.0.1:${APP_PORT}}/app",
                &vars,
                &mut secrets
            ),
            "http://127.0.0.1:45678/app"
        );
        vars.insert("RIFF_TARGET_URL".into(), "http://127.0.0.1:9999".into());
        assert_eq!(
            interpolate_with_secrets(
                "${env:RIFF_TARGET_URL:-http://127.0.0.1:${APP_PORT}}/app",
                &vars,
                &mut secrets
            ),
            "http://127.0.0.1:9999/app"
        );

        let unknown_profile = r#"
version = 1
[[probes]]
id = "bad-sweep"
kind = "browser_sweep"
profile = "ghost"
routes = ["/"]
"#;
        assert!(
            parse_manifest(unknown_profile)
                .unwrap_err()
                .contains("unknown browser_profile `ghost`")
        );

        let empty_sweep = r#"
version = 1
[[probes]]
id = "empty-sweep"
kind = "browser_sweep"
"#;
        assert!(
            parse_manifest(empty_sweep)
                .unwrap_err()
                .contains("must specify `routes` or `routes_file`")
        );

        let empty_flow = r#"
version = 1
[[probes]]
id = "empty-flow"
kind = "browser_flow"
"#;
        assert!(
            parse_manifest(empty_flow)
                .unwrap_err()
                .contains("must specify at least one step")
        );
    }

    #[test]
    fn mutation_probe_remediation_and_max_duration_ms_parse_and_validate() {
        let valid = r#"
version = 1

[[probes]]
id = "unit-fast"
kind = "command"
cmd = "cargo test --lib"
remediation = "Run `cargo test --lib -- --nocapture` and inspect the failing unit assertion."
max_duration_ms = 5000

[[probes]]
id = "diff-mutants"
kind = "mutation"
cmd = "cargo mutants --in-diff git-diff.patch"
cwd = "crates/core"
timeout_secs = 180
min_kill_rate = 0.8
when_changed = ["crates/core/src/**"]
tier = "full"
heavy = true
remediation = "Add targeted assertions covering surviving mutants reported in `mutants.out/missed.txt`."
max_duration_ms = 120000
"#;
        let m = parse_manifest(valid).expect("valid mutation + remediation manifest");
        assert_eq!(m.probes.len(), 2);
        assert_eq!(m.probes[0].max_duration_ms(), Some(5000));
        assert!(m.probes[0].remediation().unwrap().contains("nocapture"));
        assert_eq!(m.probes[1].kind_name(), "mutation");
        assert_eq!(m.probes[1].tier(), ProbeTier::Full);
        assert!(m.probes[1].heavy());
        assert_eq!(m.probes[1].max_duration_ms(), Some(120000));
        assert!(m.probes[1].remediation().unwrap().contains("missed.txt"));

        // Invalid min_kill_rate > 1.0 or max_duration_ms = 0 must fail validation.
        assert!(
            parse_manifest(
                r#"
version = 1
[[probes]]
id = "bad-rate"
kind = "mutation"
cmd = "echo ok"
min_kill_rate = 1.5
"#
            )
            .unwrap_err()
            .contains("min_kill_rate")
        );
        assert!(
            parse_manifest(
                r#"
version = 1
[[probes]]
id = "zero-budget"
kind = "command"
cmd = "echo ok"
max_duration_ms = 0
"#
            )
            .unwrap_err()
            .contains("max_duration_ms")
        );
    }

    #[test]
    fn probe_spec_rejects_unknown_fields_across_all_variants() {
        let cases: &[(&str, &str, &str)] = &[
            (
                "http_expect_body_contains_array",
                "expect_body_contains",
                r#"
version = 1
[[probes]]
id = "api-health"
kind = "http"
url = "http://127.0.0.1:8080/health"
expect_status = 200
expect_body_contains = ["ok"]
"#,
            ),
            (
                "http_expect_body_contains_scalar",
                "expect_body_contains",
                r#"
version = 1
[[probes]]
id = "api-health"
kind = "http"
url = "http://127.0.0.1:8080/health"
expect_status = 200
expect_body_contains = "ok"
"#,
            ),
            (
                "http_expect_body_contains_before_kind",
                "expect_body_contains",
                r#"
version = 1
[[probes]]
id = "api-health"
expect_body_contains = ["ok"]
kind = "http"
url = "http://127.0.0.1:8080/health"
"#,
            ),
            (
                "http_unknown_subtable",
                "expect_headers",
                r#"
version = 1
[[probes]]
id = "api-health"
kind = "http"
url = "http://127.0.0.1:8080/health"
[probes.expect_headers]
Content-Type = "application/json"
"#,
            ),
            (
                "http_cross_variant_cmd",
                "cmd",
                r#"
version = 1
[[probes]]
id = "api-health"
kind = "http"
url = "http://127.0.0.1:8080/health"
cmd = "echo wrong-variant"
"#,
            ),
            (
                "command_unknown_field",
                "expect_stdout",
                r#"
version = 1
[[probes]]
id = "unit"
kind = "command"
cmd = "echo ok"
expect_stdout = "ok"
"#,
            ),
            (
                "tcp_unknown_field",
                "expect_body",
                r#"
version = 1
[[probes]]
id = "redis"
kind = "tcp"
addr = "127.0.0.1:6379"
expect_body = "PONG"
"#,
            ),
            (
                "file_unknown_field",
                "expect_contains",
                r#"
version = 1
[[probes]]
id = "artifact"
kind = "file"
path = "README.md"
expect_contains = ["riff"]
"#,
            ),
            (
                "sqlite_unknown_field",
                "query",
                r#"
version = 1
[[probes]]
id = "db"
kind = "sqlite"
db_path = "app.db"
sql = "SELECT 1"
query = "SELECT 2"
"#,
            ),
            (
                "restart_service_unknown_field",
                "timeout_ms",
                r#"
version = 1
[[services]]
name = "api"
command = "true"
[[probes]]
id = "restart"
kind = "restart_service"
service = "api"
timeout_ms = 5000
"#,
            ),
            (
                "browser_dom_unknown_field",
                "body_contains",
                r#"
version = 1
[[probes]]
id = "dom"
kind = "browser_dom"
url = "http://127.0.0.1:8080/"
body_contains = ["hello"]
"#,
            ),
            (
                "browser_sweep_unknown_field",
                "url",
                r#"
version = 1
[[probes]]
id = "sweep"
kind = "browser_sweep"
routes = ["/"]
url = "http://127.0.0.1:8080/"
"#,
            ),
            (
                "browser_flow_unknown_field",
                "routes",
                r#"
version = 1
[[probes]]
id = "flow"
kind = "browser_flow"
routes = ["/"]
steps = [{ action = "goto", url = "http://127.0.0.1:8080/" }]
"#,
            ),
            (
                "tla_unknown_field",
                "timeout_secs",
                r#"
version = 1
[[probes]]
id = "spec"
kind = "tla"
spec = "specs/App.tla"
config = "specs/App.cfg"
timeout_secs = 60
"#,
            ),
            (
                "mutation_unknown_field_expect_exit",
                "expect_exit",
                r#"
version = 1
[[probes]]
id = "mut"
kind = "mutation"
cmd = "cargo mutants"
expect_exit = 0
"#,
            ),
            (
                "mutation_unknown_field_kill_rate",
                "kill_rate",
                r#"
version = 1
[[probes]]
id = "mut"
kind = "mutation"
cmd = "cargo mutants"
kill_rate = 0.8
"#,
            ),
        ];

        for (label, bad_field, toml_src) in cases {
            let err = match parse_manifest(toml_src) {
                Ok(parsed) => panic!(
                    "case `{label}` must reject unknown field `{bad_field}`, but parsed: {parsed:?}"
                ),
                Err(err) => err,
            };
            assert!(
                err.contains("unknown field"),
                "case `{label}` error should mention `unknown field`, got: {err}"
            );
            assert!(
                err.contains(&format!("`{bad_field}`")),
                "case `{label}` error should identify `{bad_field}`, got: {err}"
            );
            assert!(
                err.contains("expected one of"),
                "case `{label}` error should list expected fields, got: {err}"
            );
            if label.starts_with("http_") {
                assert!(
                    err.contains("`body_contains`"),
                    "case `{label}` error should guide author to valid HTTP field `body_contains`, got: {err}"
                );
            }
        }

        let unknown_kind = r#"
version = 1
[[probes]]
id = "bogus"
kind = "graphql"
url = "http://127.0.0.1:8080/graphql"
"#;
        let err = parse_manifest(unknown_kind).unwrap_err();
        assert!(
            err.contains("unknown variant") && err.contains("`graphql`"),
            "unknown probe kind should report unknown variant, got: {err}"
        );

        let missing_kind = r#"
version = 1
[[probes]]
id = "missing-kind"
cmd = "true"
"#;
        let err = parse_manifest(missing_kind).unwrap_err();
        assert!(
            err.contains("missing field `kind`"),
            "missing probe kind should report missing `kind`, got: {err}"
        );
    }

    #[test]
    fn manifest_rejects_unknown_fields_on_all_nested_schema_types() {
        let cases: &[(&str, &str, &str)] = &[
            (
                "verify_manifest_root",
                "unknown_top_level",
                r#"
version = 1
unknown_top_level = true
[[probes]]
id = "p"
kind = "command"
cmd = "true"
"#,
            ),
            (
                "service_spec",
                "health_url",
                r#"
version = 1
[[services]]
name = "api"
command = "true"
health_url = "http://127.0.0.1:8080/health"
[[probes]]
id = "p"
kind = "command"
cmd = "true"
"#,
            ),
            (
                "route_coverage_spec",
                "cmd",
                r#"
version = 1
[route_coverage]
discovery_cmd = "echo /"
cmd = "echo /"
[[probes]]
id = "p"
kind = "command"
cmd = "true"
"#,
            ),
            (
                "browser_profile_spec",
                "auth_header",
                r#"
version = 1
[[browser_profiles]]
name = "user"
auth_header = "Bearer tok"
[[probes]]
id = "p"
kind = "command"
cmd = "true"
"#,
            ),
            (
                "profile_cookie_spec",
                "same_site",
                r#"
version = 1
[[browser_profiles]]
name = "user"
cookies = [{ name = "sid", value = "abc", same_site = "Strict" }]
[[probes]]
id = "p"
kind = "command"
cmd = "true"
"#,
            ),
            (
                "profile_login_http_spec",
                "expect_body_contains",
                r#"
version = 1
[[browser_profiles]]
name = "user"
[browser_profiles.login_http]
url = "http://127.0.0.1:8080/login"
expect_body_contains = ["ok"]
[[probes]]
id = "p"
kind = "command"
cmd = "true"
"#,
            ),
            (
                "profile_login_steps_flow_step",
                "bogus_step_key",
                r#"
version = 1
[[browser_profiles]]
name = "user"
login_steps = [{ action = "goto", url = "http://127.0.0.1:8080/login", bogus_step_key = true }]
[[probes]]
id = "p"
kind = "command"
cmd = "true"
"#,
            ),
            (
                "browser_flow_step",
                "wait_after_ms",
                r##"
version = 1
[[probes]]
id = "flow"
kind = "browser_flow"
steps = [{ action = "click", selector = "#submit", wait_after_ms = 100 }]
"##,
            ),
            (
                "observability_source_spec",
                "unknown_obs_key",
                r#"
version = 1
[[observability]]
id = "logs"
kind = "log_file"
path = "logs/app.log"
unknown_obs_key = true
[[probes]]
id = "p"
kind = "command"
cmd = "true"
"#,
            ),
            (
                "downstream_canary_spec",
                "unknown_canary_key",
                r#"
version = 1
[[downstream_canaries]]
name = "app"
repo_dir = "../app"
cmd = "npm test"
unknown_canary_key = true
[[probes]]
id = "p"
kind = "command"
cmd = "true"
"#,
            ),
        ];

        for (label, bad_field, toml_src) in cases {
            let err = match parse_manifest(toml_src) {
                Ok(parsed) => panic!(
                    "case `{label}` must reject unknown field `{bad_field}`, but parsed: {parsed:?}"
                ),
                Err(err) => err,
            };
            assert!(
                err.contains("unknown field") && err.contains(&format!("`{bad_field}`")),
                "case `{label}` should report unknown field `{bad_field}`, got: {err}"
            );
        }
    }

    #[test]
    fn manifest_accepts_all_probe_variants_and_nested_tables_without_false_rejection() {
        let full_manifest = r#"
version = 1
timeout_secs = 180
max_parallel_probes = 2
min_free_mem_gb = 1

[env]
APP_MODE = "test"

[[services]]
name = "api"
command = "python3 -m http.server ${PORT}"
cwd = "."
auto_port_var = "PORT"
ready_url = "http://127.0.0.1:${PORT}/health"
ready_timeout_ms = 5000
when_changed = ["src/**"]
skip_if_env_set = "RIFF_TARGET_URL"

[services.env]
LOG_LEVEL = "info"

[[browser_profiles]]
name = "user"
base_url = "http://127.0.0.1:${PORT}"
headers = { "X-Profile" = "user" }
local_storage = { theme = "dark" }
cookies = [{ name = "sid", value = "tok123", url = "http://127.0.0.1:${PORT}/", http_only = true, secure = false }]
login_steps = [
  { action = "goto", url = "/login", wait_ms = 100 },
  { action = "assert_text", text = "Sign in" },
]

[browser_profiles.login_http]
url = "http://127.0.0.1:${PORT}/api/login"
method = "POST"
expect_status = 200
headers = { "Content-Type" = "application/json" }
body = '{"user":"demo"}'
local_storage_from_json = { token = "/token" }
timeout_ms = 3000

[route_coverage]
discovery_cmd = "echo /"
cwd = "."
ignore_routes = ["/internal/*"]
timeout_ms = 5000
tier = "full"
always_run = false

[[probes]]
id = "p-cmd"
kind = "command"
cmd = "echo hello"
cwd = "."
expect_exit = 0
stdout_contains = ["hello"]
stdout_not_contains = ["error"]
stderr_not_contains = ["panic"]
timeout_ms = 5000
when_changed = ["src/**"]
always_run = false
parallel = true
tier = "fast"
heavy = false
remediation = "check command output"
max_duration_ms = 5000

[probes.env]
EXTRA = "1"

[[probes]]
id = "p-http"
kind = "http"
url = "http://127.0.0.1:${PORT}/api/items"
method = "POST"
body = '{"name":"widget"}'
cookie_jar = "default"
follow_redirects = false
expect_status = 200
body_contains = ["widget"]
body_not_contains = ["traceback"]
timeout_ms = 5000
depends_on = ["p-cmd"]
uses_services = ["api"]
tier = "fast"

[probes.headers]
Accept = "application/json"

[probes.json_pointer_equals]
"/status" = "ok"
"/count" = 2
"/nested/active" = true
"/tags" = ["a", "b"]

[[probes]]
id = "p-tcp"
kind = "tcp"
addr = "127.0.0.1:${PORT}"
send = "PING\r\n"
expect_contains = "PONG"
timeout_ms = 2000
uses_services = ["api"]

[[probes]]
id = "p-file"
kind = "file"
path = "out/result.json"
exists = true
non_empty = true
contains = ["ok"]
not_contains = ["FAIL"]

[probes.json_pointer_equals]
"/version" = 1

[[probes]]
id = "p-sqlite"
kind = "sqlite"
db_path = "data/app.db"
sql = "SELECT count(*) FROM items"
expect_contains = ["1"]
expect_equals = "1"

[[probes]]
id = "p-restart"
kind = "restart_service"
service = "api"
depends_on = ["p-http"]

[[probes]]
id = "p-dom"
kind = "browser_dom"
url = "http://127.0.0.1:${PORT}/"
wait_ms = 100
eval_js = "document.title"
reload_after_eval = true
post_reload_js = "document.title"
expect_contains = ["App"]
expect_not_contains = ["Error"]
forbid_console_errors = true
timeout_ms = 10000

[[probes]]
id = "p-sweep"
kind = "browser_sweep"
base_url = "http://127.0.0.1:${PORT}"
profile = "user"
routes = ["/", "/about"]
concurrency = 2
wait_ms = 100
network_idle_ms = 200
wait_for_selector = "main"
min_text_len = 5
forbid_console_errors = true
forbid_http_status_gte = 400
forbid_failed_requests = true
ignore_url_patterns = ["favicon.ico"]
forbid_text = ["404"]
expect_contains = ["Home"]
check_canvas_non_blank = false
max_request_ms = 1500
forbid_stuck_text = ["Loading..."]
check_no_overlap = true
check_no_clipped_overflow = true
forbid_empty_cards = true
visual_check_cmd = "echo visual-ok"
screenshot_on = "failure"
viewport_width = 1280
viewport_height = 720
per_route_timeout_ms = 5000
timeout_ms = 20000

[[probes]]
id = "p-flow"
kind = "browser_flow"
base_url = "http://127.0.0.1:${PORT}"
profile = "user"
fresh_context = true
steps = [
  { action = "goto", url = "/" },
  { action = "assert_url", contains = "/" },
]
cleanup_steps = [
  { action = "reload" },
]
forbid_console_errors = true
forbid_http_status_gte = 400
forbid_failed_requests = true
max_request_ms = 2000
forbid_stuck_text = ["Please wait"]
check_no_overlap = true
check_no_clipped_overflow = true
forbid_empty_cards = true
visual_check_cmd = "echo flow-visual-ok"
screenshot_on = "never"
viewport_width = 1280
viewport_height = 720
timeout_ms = 20000

[[probes]]
id = "p-tla"
kind = "tla"
spec = "specs/Counter.tla"
config = "specs/Counter.cfg"
workers = 2
timeout_ms = 30000

[[probes]]
id = "p-mutation"
kind = "mutation"
cmd = "cargo mutants"
cwd = "."
timeout_secs = 120
min_kill_rate = 0.85
tier = "full"
heavy = true
"#;
        let parsed = parse_manifest(full_manifest).expect("all 11 valid probe variants must parse");
        let kinds: Vec<&str> = parsed.probes.iter().map(ProbeSpec::kind_name).collect();
        assert_eq!(
            kinds,
            vec![
                "command",
                "http",
                "tcp",
                "file",
                "sqlite",
                "restart_service",
                "browser_dom",
                "browser_sweep",
                "browser_flow",
                "tla",
                "mutation",
            ]
        );
        match &parsed.probes[1] {
            ProbeSpec::Http {
                headers,
                body_contains,
                json_pointer_equals,
                ..
            } => {
                assert_eq!(
                    headers.get("Accept").map(String::as_str),
                    Some("application/json")
                );
                assert_eq!(body_contains, &["widget"]);
                assert_eq!(
                    json_pointer_equals.get("/status"),
                    Some(&serde_json::json!("ok"))
                );
                assert_eq!(
                    json_pointer_equals.get("/count"),
                    Some(&serde_json::json!(2))
                );
                assert_eq!(
                    json_pointer_equals.get("/nested/active"),
                    Some(&serde_json::json!(true))
                );
                assert_eq!(
                    json_pointer_equals.get("/tags"),
                    Some(&serde_json::json!(["a", "b"]))
                );
            }
            other => panic!("expected Http probe, got {other:?}"),
        }

        // Verify JSON round-trip succeeds identically with deny_unknown_fields enabled.
        let as_json = serde_json::to_string(&parsed).expect("serialize VerifyManifest to JSON");
        let from_json: VerifyManifest =
            serde_json::from_str(&as_json).expect("deserialize VerifyManifest from JSON");
        assert_eq!(from_json, parsed);
    }

    #[test]
    fn repo_vault_key_is_deterministic_shared_across_worktrees_and_collision_free() {
        use riff_core::test_env::{TEST_ENV_LOCK, TempHome, scratch_dir};

        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("harness-vault-key");

        let main_a = scratch_dir("vault-key-a").join("My App!");
        let main_b = scratch_dir("vault-key-b").join("My App!");
        let wt_parent = scratch_dir("vault-key-wts");
        let wt1 = wt_parent.join("totally-different-branch-name");
        let wt2 = wt_parent.join("another-wt");
        let non_git = scratch_dir("vault-key-nongit").join("plain dir");

        std::fs::create_dir_all(main_a.join("src")).unwrap();
        std::fs::create_dir_all(&main_b).unwrap();
        std::fs::create_dir_all(non_git.join(".riff")).unwrap();

        for repo in [&main_a, &main_b] {
            std::fs::write(repo.join("README.md"), "# hi\n").unwrap();
            for args in [
                vec!["init", "-q"],
                vec!["config", "user.email", "t@example.com"],
                vec!["config", "user.name", "T"],
                vec!["add", "."],
                vec!["commit", "-q", "-m", "init"],
            ] {
                assert!(
                    Command::new("git")
                        .args(&args)
                        .current_dir(repo)
                        .status()
                        .unwrap()
                        .success()
                );
            }
        }
        for (branch, dest) in [("feat/wt1", &wt1), ("feat/wt2", &wt2)] {
            assert!(
                Command::new("git")
                    .args([
                        "worktree",
                        "add",
                        "-q",
                        "-b",
                        branch,
                        &dest.to_string_lossy(),
                    ])
                    .current_dir(&main_a)
                    .status()
                    .unwrap()
                    .success()
            );
        }

        let key_main = repo_vault_key(&main_a).expect("main_a vault key");
        let key_sub = repo_vault_key(&main_a.join("src")).expect("subdir vault key");
        let key_wt1 = repo_vault_key(&wt1).expect("wt1 vault key");
        let key_wt2 = repo_vault_key(&wt2).expect("wt2 vault key");
        let key_b = repo_vault_key(&main_b).expect("main_b vault key");
        let key_non_git = repo_vault_key(&non_git).expect("non-git vault key");

        // Same repository (main checkout, subdirectory, and every linked worktree) => identical key!
        assert_eq!(key_main, key_sub);
        assert_eq!(key_main, key_wt1);
        assert_eq!(key_main, key_wt2);
        // Human-readable sanitized prefix + 16 hex hash chars, safe path characters only.
        assert!(key_main.starts_with("my-app-"), "got {key_main}");
        let suffix = key_main.strip_prefix("my-app-").unwrap();
        assert_eq!(suffix.len(), 16);
        assert!(suffix.bytes().all(|b| b.is_ascii_hexdigit()));
        assert!(
            key_main
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        );

        // Distinct repo with the exact same directory basename => different hash16!
        assert!(key_b.starts_with("my-app-"), "got {key_b}");
        assert_ne!(key_main, key_b);

        // Non-git directory => deterministic path-safe key.
        assert!(key_non_git.starts_with("plain-dir-"), "got {key_non_git}");
        assert_eq!(key_non_git, repo_vault_key(&non_git).unwrap());
        assert_eq!(repo_vault_key(Path::new("")), None);
    }

    #[test]
    fn resolve_verify_toml_enforces_local_vault_sibling_precedence_and_git_tracking_guard() {
        use riff_core::test_env::{TEST_ENV_LOCK, TempHome, scratch_dir};

        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("harness-resolve-order");

        let main_wt = scratch_dir("resolve-order-main");
        let wt_parent = scratch_dir("resolve-order-wts");
        let wt1 = wt_parent.join("wt1");

        std::fs::write(main_wt.join("app.rs"), "pub fn ok() {}\n").unwrap();
        for args in [
            vec!["init", "-q"],
            vec!["config", "user.email", "t@example.com"],
            vec!["config", "user.name", "T"],
            vec!["add", "app.rs"],
            vec!["commit", "-q", "-m", "init"],
        ] {
            assert!(
                Command::new("git")
                    .args(&args)
                    .current_dir(&main_wt)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        assert!(
            Command::new("git")
                .args([
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    "feat/resolve",
                    &wt1.to_string_lossy(),
                ])
                .current_dir(&main_wt)
                .status()
                .unwrap()
                .success()
        );

        // 0. Nothing configured anywhere -> None.
        assert_eq!(resolve_verify_toml(&main_wt), None);
        assert_eq!(resolve_verify_toml(&wt1), None);

        // 1. Clean-git untracked `.riff/verify.toml` in main checkout ->
        //    main resolves Local, linked worktree resolves SiblingMain!
        std::fs::create_dir_all(main_wt.join(".riff")).unwrap();
        let main_verify = main_wt.join(".riff/verify.toml");
        std::fs::write(
            &main_verify,
            "version = 1\n[[probes]]\nid = \"main\"\nkind = \"command\"\ncmd = \"true\"\n",
        )
        .unwrap();
        let r_main = resolve_verify_toml(&main_wt).expect("main local");
        assert_eq!(r_main.source, HarnessSource::Local);
        assert_eq!(
            r_main.path,
            std::fs::canonicalize(&main_verify).unwrap_or(main_verify.clone())
        );

        let r_wt_sib = resolve_verify_toml(&wt1).expect("wt1 sibling_main");
        assert_eq!(r_wt_sib.source, HarnessSource::SiblingMain);
        assert_eq!(
            r_wt_sib.path,
            std::fs::canonicalize(&main_verify).unwrap_or(main_verify.clone())
        );

        // 2. Adding a Vault file -> Vault takes precedence over SiblingMain in wt1,
        //    while main_wt's Local file still takes precedence over Vault!
        let vault_dir = repo_vault_dir(&main_wt).expect("vault dir");
        riff_core::home::ensure_private_dir(&vault_dir).unwrap();
        let vault_verify = vault_dir.join(VAULT_VERIFY_FILENAME);
        std::fs::write(
            &vault_verify,
            "version = 1\n[[probes]]\nid = \"vault\"\nkind = \"command\"\ncmd = \"true\"\n",
        )
        .unwrap();

        let r_wt_vault = resolve_verify_toml(&wt1).expect("wt1 vault");
        assert_eq!(r_wt_vault.source, HarnessSource::Vault);
        assert_eq!(r_wt_vault.path, vault_verify);

        let r_main_local = resolve_verify_toml(&main_wt).expect("main stays local");
        assert_eq!(r_main_local.source, HarnessSource::Local);

        // 3. Local override in wt1 -> Local takes precedence over BOTH Vault and SiblingMain!
        std::fs::create_dir_all(wt1.join(".riff")).unwrap();
        let wt1_local = wt1.join(".riff/verify.toml");
        std::fs::write(
            &wt1_local,
            "version = 1\n[[probes]]\nid = \"local\"\nkind = \"command\"\ncmd = \"true\"\n",
        )
        .unwrap();
        let r_wt_local = resolve_verify_toml(&wt1).expect("wt1 local override");
        assert_eq!(r_wt_local.source, HarnessSource::Local);
        assert_eq!(
            r_wt_local.path,
            std::fs::canonicalize(&wt1_local).unwrap_or(wt1_local.clone())
        );

        // 4. Removing wt1 local override + Vault -> falls back to SiblingMain.
        std::fs::remove_file(&wt1_local).unwrap();
        assert_eq!(
            resolve_verify_toml(&wt1).unwrap().source,
            HarnessSource::Vault
        );
        std::fs::remove_file(&vault_verify).unwrap();
        assert_eq!(
            resolve_verify_toml(&wt1).unwrap().source,
            HarnessSource::SiblingMain
        );

        // 5. Once `.riff/verify.toml` IS tracked in Git in main_wt, SiblingMain does NOT
        //    shadow a missing local file in a linked worktree (preserving legacy-branch
        //    and deletion-detection semantics).
        assert!(
            Command::new("git")
                .args(["add", ".riff/verify.toml"])
                .current_dir(&main_wt)
                .status()
                .unwrap()
                .success()
        );
        assert_eq!(resolve_verify_toml(&wt1), None);
    }

    #[test]
    fn deleted_tracked_harness_never_falls_back_to_vault_or_sibling_main() {
        use riff_core::test_env::{TEST_ENV_LOCK, TempHome, scratch_dir};

        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("vault-deleted-tracked");
        let base = scratch_dir("vault-deleted-tracked-repo");
        let main_wt = base.join("main");
        let wt1 = base.join("wt1");
        std::fs::create_dir_all(&main_wt).unwrap();

        let git = |dir: &Path, args: &[&str]| {
            assert!(
                Command::new("git")
                    .args(args)
                    .current_dir(dir)
                    .status()
                    .unwrap()
                    .success(),
                "git {args:?} failed"
            );
        };

        git(&main_wt, &["init", "-q"]);
        git(&main_wt, &["config", "user.email", "t@example.com"]);
        git(&main_wt, &["config", "user.name", "T"]);
        std::fs::write(main_wt.join("README.md"), "hi\n").unwrap();
        git(&main_wt, &["add", "."]);
        git(&main_wt, &["commit", "-q", "-m", "init"]);

        // Scenario A: Main checkout has untracked `.riff/verify.toml`, while linked
        // worktree `wt1`'s branch commits `.riff/verify.toml` and `.riff/contract.toml`.
        git(
            &main_wt,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feat/tracked",
                &wt1.to_string_lossy(),
            ],
        );
        std::fs::create_dir_all(main_wt.join(".riff")).unwrap();
        let verify_body =
            "version = 1\n[[probes]]\nid = \"ok\"\nkind = \"command\"\ncmd = \"true\"\n";
        let contract_body = "version = 1\ngoal = \"stay locked\"\n";
        std::fs::write(main_wt.join(".riff/verify.toml"), verify_body).unwrap();
        std::fs::write(main_wt.join(".riff/contract.toml"), contract_body).unwrap();

        std::fs::create_dir_all(wt1.join(".riff")).unwrap();
        std::fs::write(wt1.join(".riff/verify.toml"), verify_body).unwrap();
        std::fs::write(wt1.join(".riff/contract.toml"), contract_body).unwrap();
        git(&wt1, &["add", ".riff/verify.toml", ".riff/contract.toml"]);
        git(&wt1, &["commit", "-q", "-m", "track riff"]);

        // Populate Vault too so BOTH Vault and SiblingMain exist as tempting fallbacks.
        let vault_dir = repo_vault_dir(&wt1).expect("vault dir");
        riff_core::home::ensure_private_dir(&vault_dir).unwrap();
        std::fs::write(vault_dir.join(VAULT_VERIFY_FILENAME), verify_body).unwrap();
        std::fs::write(
            vault_dir.join(crate::contract::VAULT_CONTRACT_FILENAME),
            contract_body,
        )
        .unwrap();

        // Unstaged deletion (`rm`) in wt1 must NOT fall back to Vault or SiblingMain.
        std::fs::remove_file(wt1.join(".riff/verify.toml")).unwrap();
        std::fs::remove_file(wt1.join(".riff/contract.toml")).unwrap();
        assert_eq!(resolve_verify_toml(&wt1), None);
        assert_eq!(crate::contract::resolve_contract_toml(&wt1), None);

        // Staged deletion (`git rm`) in wt1 must ALSO return None (HEAD still tracks them).
        git(
            &wt1,
            &["rm", "-q", ".riff/verify.toml", ".riff/contract.toml"],
        );
        assert_eq!(resolve_verify_toml(&wt1), None);
        assert_eq!(crate::contract::resolve_contract_toml(&wt1), None);
    }

    #[test]
    fn command_probe_cache_and_inputs_parse_validate_and_fallback_to_when_changed() {
        let toml_text = r#"
version = 1

[[probes]]
id = "default-cmd"
kind = "command"
cmd = "echo default"

[[probes]]
id = "explicit-inputs"
kind = "command"
cmd = "echo explicit"
cache = true
inputs = ["src/**", "Cargo.toml"]
when_changed = ["other/**"]

[[probes]]
id = "fallback-when-changed"
kind = "command"
cmd = "echo fallback"
cache = true
when_changed = ["crates/**"]

[[probes]]
id = "full-digest"
kind = "command"
cmd = "echo full"
cache = true

[[probes]]
id = "file-probe"
kind = "file"
path = "Cargo.toml"
"#;
        let parsed = parse_manifest(toml_text).expect("manifest parses cleanly");
        assert!(!parsed.probes[0].cache_enabled());
        assert!(parsed.probes[0].cache_inputs().is_empty());

        assert!(parsed.probes[1].cache_enabled());
        assert_eq!(parsed.probes[1].cache_inputs(), &["src/**", "Cargo.toml"]);

        assert!(parsed.probes[2].cache_enabled());
        assert_eq!(parsed.probes[2].cache_inputs(), &["crates/**"]);

        assert!(parsed.probes[3].cache_enabled());
        assert!(parsed.probes[3].cache_inputs().is_empty());

        assert!(!parsed.probes[4].cache_enabled());
        assert!(parsed.probes[4].cache_inputs().is_empty());

        // Round-trip through JSON with deny_unknown_fields enabled.
        let as_json = serde_json::to_string(&parsed).unwrap();
        let from_json: VerifyManifest = serde_json::from_str(&as_json).unwrap();
        assert_eq!(from_json, parsed);

        // Reject invalid `inputs` entries and reserved `RIFF_HARNESS_DIR` override.
        for bad in [
            "version = 1\n[[probes]]\nid = \"p\"\nkind = \"command\"\ncmd = \"true\"\ninputs = [\"\"]\n",
            "version = 1\n[[probes]]\nid = \"p\"\nkind = \"command\"\ncmd = \"true\"\ninputs = [\"../escape\"]\n",
            "version = 1\n[[probes]]\nid = \"p\"\nkind = \"command\"\ncmd = \"true\"\ninputs = [\"/etc/passwd\"]\n",
            "version = 1\n[env]\nRIFF_HARNESS_DIR = \"/tmp/evil\"\n[[probes]]\nid = \"p\"\nkind = \"command\"\ncmd = \"true\"\n",
        ] {
            assert!(parse_manifest(bad).is_err(), "expected error for:\n{bad}");
        }
    }

    #[test]
    fn vault_helper_sync_filters_preserves_exec_bit_prunes_stale_and_resolves_harness_dir() {
        use riff_core::test_env::{TEST_ENV_LOCK, TempHome, scratch_dir};

        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("harness-helper-sync");

        for ok in [
            "smoke.mjs",
            "check.js",
            "lib.cjs",
            "script.ts",
            "run.sh",
            "verify.py",
            "schema.sql",
            "Spec.tla",
            "Spec.cfg",
        ] {
            assert!(is_safe_vault_helper_filename(ok), "should allow {ok}");
        }
        for bad in [
            "",
            ".",
            "..",
            ".env",
            ".env.local",
            "prod.env",
            "prod.env.sh",
            "secrets.env.mjs",
            "env.sh",
            ".hidden.sh",
            "verify.toml",
            "contract.toml",
            "state.json",
            "run.log",
            "evidence",
            "tmp",
            "sub/smoke.mjs",
        ] {
            assert!(!is_safe_vault_helper_filename(bad), "should reject {bad}");
        }

        let ws = scratch_dir("helper-sync-ws");
        let riff_dir = ws.join(".riff");
        std::fs::create_dir_all(riff_dir.join("evidence")).unwrap();
        std::fs::create_dir_all(riff_dir.join("tmp")).unwrap();
        std::fs::create_dir_all(riff_dir.join("nested")).unwrap();

        std::fs::write(riff_dir.join("verify.toml"), "version = 1\n").unwrap();
        std::fs::write(riff_dir.join("smoke.mjs"), "console.log('ok');\n").unwrap();
        std::fs::write(riff_dir.join("run.sh"), "#!/bin/sh\necho ok\n").unwrap();
        std::fs::write(riff_dir.join(".env"), "SECRET=123\n").unwrap();
        std::fs::write(riff_dir.join("prod.env.sh"), "export SECRET=123\n").unwrap();
        std::fs::write(riff_dir.join("state.json"), "{}\n").unwrap();
        std::fs::write(riff_dir.join("debug.log"), "log\n").unwrap();
        std::fs::write(riff_dir.join("evidence/latest.json"), "{}\n").unwrap();
        std::fs::write(riff_dir.join("tmp/temp.mjs"), "temp\n").unwrap();
        std::fs::write(riff_dir.join("nested/sub.mjs"), "nested\n").unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::{PermissionsExt, symlink};
            std::fs::set_permissions(
                riff_dir.join("run.sh"),
                std::fs::Permissions::from_mode(0o755),
            )
            .unwrap();
            std::fs::set_permissions(
                riff_dir.join("smoke.mjs"),
                std::fs::Permissions::from_mode(0o644),
            )
            .unwrap();
            symlink("/etc/hosts", riff_dir.join("symlink.mjs")).unwrap();
        }

        let vault_dir = repo_vault_dir(&ws).expect("vault dir");
        riff_core::home::ensure_private_dir(&vault_dir).unwrap();
        std::fs::write(vault_dir.join(VAULT_VERIFY_FILENAME), "version = 1\n").unwrap();

        let synced = sync_vault_helpers(&ws, &vault_dir).unwrap();
        assert_eq!(synced, vec!["run.sh", "smoke.mjs"]);

        let helpers_dir = vault_dir.join(VAULT_HELPERS_DIRNAME);
        assert!(helpers_dir.join("smoke.mjs").is_file());
        assert!(helpers_dir.join("run.sh").is_file());
        assert!(!helpers_dir.join(".env").exists());
        assert!(!helpers_dir.join("prod.env.sh").exists());
        assert!(!helpers_dir.join("state.json").exists());
        assert!(!helpers_dir.join("debug.log").exists());
        assert!(!helpers_dir.join("symlink.mjs").exists());
        assert!(!helpers_dir.join("evidence").exists());
        assert!(!helpers_dir.join("tmp").exists());
        assert!(!helpers_dir.join("nested").exists());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let sh_mode = std::fs::metadata(helpers_dir.join("run.sh"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            let mjs_mode = std::fs::metadata(helpers_dir.join("smoke.mjs"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(sh_mode, 0o700, "executable helper must be 0700");
            assert_eq!(mjs_mode, 0o600, "non-executable helper must be 0600");
        }

        // `resolve_harness_dir` points to vault `helpers/` when Vault-hosted and helpers exist.
        let vault_resolved = ResolvedFile {
            path: vault_dir.join(VAULT_VERIFY_FILENAME),
            source: HarnessSource::Vault,
        };
        assert_eq!(
            resolve_harness_dir(&vault_resolved),
            Some(helpers_dir.clone())
        );

        let local_resolved = ResolvedFile {
            path: riff_dir.join("verify.toml"),
            source: HarnessSource::Local,
        };
        assert_eq!(resolve_harness_dir(&local_resolved), Some(riff_dir.clone()));

        // Removing all helper scripts and re-syncing prunes `helpers/` and falls back to vault parent.
        std::fs::remove_file(riff_dir.join("smoke.mjs")).unwrap();
        std::fs::remove_file(riff_dir.join("run.sh")).unwrap();
        let synced_empty = sync_vault_helpers(&ws, &vault_dir).unwrap();
        assert!(synced_empty.is_empty());
        assert!(!helpers_dir.exists());
        assert_eq!(resolve_harness_dir(&vault_resolved), Some(vault_dir));
    }

    #[test]
    fn browser_visual_fields_observability_and_downstream_canaries_parse_and_validate() {
        let valid = r#"
version = 1

[[observability]]
id = "browser"
kind = "browser_report"

[[observability]]
id = "api-log"
kind = "log_file"
path = "logs/api.log"
max_bytes = 4096

[[observability]]
id = "journal"
kind = "command"
cmd = "tail -n 20 logs/api.log"
timeout_ms = 3000

[[observability]]
id = "langfuse"
kind = "http_json"
url = "http://127.0.0.1:3000/api/public/v2/observations"
auth_header = "Authorization"
auth_env = "LANGFUSE_AUTH_HEADER"
timeout_ms = 5000
max_bytes = 6000

[[downstream_canaries]]
name = "web-app"
repo_dir = "../web-app"
pack_cmd = "pnpm pack --pack-destination \"$RIFF_CANARY_PACKAGE_DIR\""
cmd = "pnpm test"
when_changed = ["packages/sdk/**"]
timeout_ms = 120000

[downstream_canaries.env]
CI = "1"

[[probes]]
id = "sweep"
kind = "browser_sweep"
routes = ["/"]
max_request_ms = 1500
forbid_stuck_text = ["Loading...", "正在读取三维文件"]
check_no_overlap = true
check_no_clipped_overflow = true
forbid_empty_cards = true
visual_check_cmd = "node scripts/check-visual.mjs"

[[probes]]
id = "flow"
kind = "browser_flow"
steps = [{ action = "goto", url = "/" }]
max_request_ms = 2000
forbid_stuck_text = ["Spinner"]
check_no_overlap = true
check_no_clipped_overflow = false
forbid_empty_cards = true
visual_check_cmd = "node scripts/check-flow.mjs"
"#;
        let parsed = parse_manifest(valid).expect("valid Phase 3 manifest");
        assert_eq!(parsed.observability.len(), 4);
        assert_eq!(
            parsed.observability[0].kind,
            ObservabilitySourceKind::BrowserReport
        );
        assert_eq!(
            parsed.observability[1].kind,
            ObservabilitySourceKind::LogFile
        );
        assert_eq!(
            parsed.observability[2].kind,
            ObservabilitySourceKind::Command
        );
        assert_eq!(
            parsed.observability[3].kind,
            ObservabilitySourceKind::HttpJson
        );
        assert_eq!(parsed.downstream_canaries.len(), 1);
        assert_eq!(parsed.downstream_canaries[0].name, "web-app");

        // JSON round-trip with deny_unknown_fields.
        let as_json = serde_json::to_string(&parsed).unwrap();
        let from_json: VerifyManifest = serde_json::from_str(&as_json).unwrap();
        assert_eq!(from_json, parsed);

        // Validate security & schema rejections.
        let invalid_cases = [
            // Browser visual field errors
            r#"version = 1
[[probes]]
id = "s"
kind = "browser_sweep"
routes = ["/"]
max_request_ms = 0"#,
            r#"version = 1
[[probes]]
id = "s"
kind = "browser_sweep"
routes = ["/"]
forbid_stuck_text = [""]"#,
            r#"version = 1
[[probes]]
id = "f"
kind = "browser_flow"
steps = [{ action = "goto", url = "/" }]
visual_check_cmd = "   ""#,
            // Observability secret / shell leakage rejections
            r#"version = 1
[[observability]]
id = "bad-cmd-env"
kind = "command"
cmd = "echo ${env:SECRET_TOKEN}"
[[probes]]
id = "p"
kind = "command"
cmd = "true""#,
            r#"version = 1
[[observability]]
id = "bad-cmd-dump"
kind = "command"
cmd = "printenv"
[[probes]]
id = "p"
kind = "command"
cmd = "true""#,
            r#"version = 1
[[observability]]
id = "bad-cmd-dotenv"
kind = "command"
cmd = "cat .env"
[[probes]]
id = "p"
kind = "command"
cmd = "true""#,
            r#"version = 1
[[observability]]
id = "bad-log-cred"
kind = "log_file"
path = ".env.local"
[[probes]]
id = "p"
kind = "command"
cmd = "true""#,
            r#"version = 1
[[observability]]
id = "bad-http-userinfo"
kind = "http_json"
url = "http://user:supersecret@127.0.0.1:3000/api"
[[probes]]
id = "p"
kind = "command"
cmd = "true""#,
            r#"version = 1
[[observability]]
id = "bad-http-query-secret"
kind = "http_json"
url = "http://127.0.0.1:3000/api?api_key=abc12345"
[[probes]]
id = "p"
kind = "command"
cmd = "true""#,
            r#"version = 1
[[observability]]
id = "bad-auth-header"
kind = "http_json"
url = "http://127.0.0.1:3000/api"
auth_header = "Authorization: Bearer rawsecret"
[[probes]]
id = "p"
kind = "command"
cmd = "true""#,
            r#"version = 1
[[observability]]
id = "bad-auth-env"
kind = "http_json"
url = "http://127.0.0.1:3000/api"
auth_env = "BAD=VALUE"
[[probes]]
id = "p"
kind = "command"
cmd = "true""#,
            // Downstream canary validation errors
            r#"version = 1
[[downstream_canaries]]
name = "c1"
repo_dir = "../c1"
cmd = "true"
[downstream_canaries.env]
RIFF_CANARY_PACKAGE_DIR = "/tmp/hijack"
[[probes]]
id = "p"
kind = "command"
cmd = "true""#,
            r#"version = 1
[[downstream_canaries]]
name = "dup"
repo_dir = "../a"
cmd = "true"
[[downstream_canaries]]
name = "dup"
repo_dir = "../b"
cmd = "true"
[[probes]]
id = "p"
kind = "command"
cmd = "true""#,
        ];

        for bad in invalid_cases {
            assert!(
                parse_manifest(bad).is_err(),
                "expected validation error for:\n{bad}"
            );
        }

        // Runtime URL allowlist checks.
        let default_settings = BrowserSettings::default();
        assert!(
            validate_observability_url("http://127.0.0.1:3000/health", &default_settings).is_ok()
        );
        assert!(
            validate_observability_url("https://langfuse.internal:3000/api", &default_settings)
                .is_err()
        );
        let allowlisted = BrowserSettings {
            allowed_hosts: Some(vec!["langfuse.internal:3000".into()]),
            ..BrowserSettings::default()
        };
        assert!(
            validate_observability_url("https://langfuse.internal:3000/api", &allowlisted).is_ok()
        );
        assert!(
            validate_observability_url("https://langfuse.internal:9999/api", &allowlisted).is_err()
        );
    }

    #[test]
    fn detect_starter_manifest_with_options_preserves_default_and_scaffolds_fitness_probes() {
        use riff_core::test_env::scratch_dir;

        // 1. Rust stack
        let rust_ws = scratch_dir("starter-rust");
        std::fs::write(rust_ws.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        let rust_plain = detect_starter_manifest(&rust_ws);
        assert_eq!(
            rust_plain,
            detect_starter_manifest_with_options(&rust_ws, false)
        );
        assert_eq!(parse_manifest(&rust_plain).unwrap().probes.len(), 1);
        let rust_fit = detect_starter_manifest_with_options(&rust_ws, true);
        let rust_parsed = parse_manifest(&rust_fit).unwrap();
        assert_eq!(rust_parsed.probes.len(), 3);
        assert!(rust_fit.contains("cargo fmt --all --check"));
        assert!(rust_fit.contains("cargo check --workspace --all-targets"));

        // 2. Node/TS with pnpm + fitness script
        let node_pnpm = scratch_dir("starter-node-pnpm");
        std::fs::write(node_pnpm.join("pnpm-lock.yaml"), "").unwrap();
        std::fs::write(
            node_pnpm.join("package.json"),
            r#"{"name":"app","scripts":{"test":"vitest","fitness":"depcruise src"}}"#,
        )
        .unwrap();
        let node_pnpm_fit = detect_starter_manifest_with_options(&node_pnpm, true);
        let parsed = parse_manifest(&node_pnpm_fit).unwrap();
        assert_eq!(parsed.probes.len(), 2);
        assert!(node_pnpm_fit.contains("pnpm fitness"), "{node_pnpm_fit}");

        // 3. Node/TS with .dependency-cruiser.cjs
        let node_dc = scratch_dir("starter-node-depcruise");
        std::fs::write(node_dc.join("package.json"), r#"{"name":"app"}"#).unwrap();
        std::fs::write(
            node_dc.join(".dependency-cruiser.cjs"),
            "module.exports = {};",
        )
        .unwrap();
        let node_dc_fit = detect_starter_manifest_with_options(&node_dc, true);
        let parsed = parse_manifest(&node_dc_fit).unwrap();
        assert_eq!(parsed.probes.len(), 2);
        assert!(
            node_dc_fit.contains("npx --no-install depcruise --config .dependency-cruiser.cjs src"),
            "{node_dc_fit}"
        );

        // 4. Python with ruff + import-linter
        let py_ws = scratch_dir("starter-python");
        std::fs::write(
            py_ws.join("pyproject.toml"),
            "[tool.ruff]\nline-length = 100\n[tool.importlinter]\nroot_package = \"app\"\n",
        )
        .unwrap();
        let py_plain = detect_starter_manifest(&py_ws);
        assert_eq!(parse_manifest(&py_plain).unwrap().probes.len(), 1);
        let py_fit = detect_starter_manifest_with_options(&py_ws, true);
        let parsed = parse_manifest(&py_fit).unwrap();
        assert_eq!(parsed.probes.len(), 3);
        assert!(py_fit.contains("ruff check ."), "{py_fit}");
        assert!(py_fit.contains("lint-imports"), "{py_fit}");
    }
}
