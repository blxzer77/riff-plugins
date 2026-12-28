//! Mechanical route-coverage guard (`[route_coverage]`): compares source-level
//! discovered routes against routes **actually navigated** during the current
//! run using static-first, unidirectional, non-empty `:param` matching, plus
//! bounded, FIFO-safe `routes_file` loading.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::OpenOptions;
use std::io::Read;
use std::path::Path;
use std::time::Duration;

use riff_core::workspace::ensure_confined_path;

use crate::browser::report::{BrowserProbeReport, RouteCoverageReport};
use crate::harness::{RouteCoverageSpec, interpolate_with_secrets};
use crate::process::run_command_bounded;

pub const MAX_ROUTES_FILE_BYTES: u64 = 1024 * 1024;
pub const MAX_ROUTES_PER_PROBE: usize = 500;

/// Loads raw route targets from a workspace-confined `routes_file`, preserving
/// query strings, hash routes (`/#/admin`), and absolute URLs for real browser
/// navigation. Refuses symlinks, FIFOs/special files, files > 1 MiB, and
/// oversized route lists (> 500 entries).
pub fn load_routes_file_raw(workspace_root: &Path, rel_path: &str) -> Result<Vec<String>, String> {
    let full = ensure_confined_path(workspace_root, Path::new(rel_path))?;

    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // O_NONBLOCK prevents blocking indefinitely if a FIFO was placed inside the repo.
        opts.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    }

    let mut file = opts
        .open(&full)
        .map_err(|e| format!("cannot open routes_file `{rel_path}`: {e}"))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("cannot stat routes_file `{rel_path}`: {e}"))?;
    if !meta.is_file() {
        return Err(format!(
            "routes_file `{rel_path}` must be a regular file (refused special file/FIFO/dir)"
        ));
    }
    if meta.len() > MAX_ROUTES_FILE_BYTES {
        return Err(format!(
            "routes_file `{rel_path}` ({} bytes) exceeds limit of {MAX_ROUTES_FILE_BYTES} bytes",
            meta.len()
        ));
    }

    let mut buf = Vec::with_capacity(meta.len().min(MAX_ROUTES_FILE_BYTES) as usize);
    let mut limited = (&mut file).take(MAX_ROUTES_FILE_BYTES + 1);
    limited
        .read_to_end(&mut buf)
        .map_err(|e| format!("cannot read routes_file `{rel_path}`: {e}"))?;
    if buf.len() as u64 > MAX_ROUTES_FILE_BYTES {
        return Err(format!(
            "routes_file `{rel_path}` exceeded limit of {MAX_ROUTES_FILE_BYTES} bytes"
        ));
    }
    let raw = String::from_utf8(buf)
        .map_err(|e| format!("routes_file `{rel_path}` is not valid UTF-8: {e}"))?;
    let routes =
        parse_raw_routes(&raw).map_err(|e| format!("invalid routes_file `{rel_path}`: {e}"))?;
    if routes.len() > MAX_ROUTES_PER_PROBE {
        return Err(format!(
            "routes_file `{rel_path}` declares {} routes (limit {MAX_ROUTES_PER_PROBE})",
            routes.len()
        ));
    }
    Ok(routes)
}

/// Parses raw route strings (preserving query, hash, and absolute URLs) from
/// either a JSON string array or newline-delimited lines.
pub fn parse_raw_routes(raw: &str) -> Result<Vec<String>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    if trimmed.starts_with('[') {
        let parsed: Vec<String> = serde_json::from_str(trimmed)
            .map_err(|e| format!("expected JSON array of route strings: {e}"))?;
        return Ok(parsed
            .into_iter()
            .map(|r| r.trim().to_string())
            .filter(|r| !r.is_empty())
            .collect());
    }
    let mut out = Vec::new();
    for line in trimmed.lines() {
        let l = line.trim();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        out.push(l.to_string());
    }
    Ok(out)
}

/// Parses discovered routes for `[route_coverage]`, normalizing each to its
/// canonical path comparison key.
pub fn parse_discovered_routes(raw: &str) -> Result<Vec<String>, String> {
    let entries = parse_raw_routes(raw)?;
    if entries.len() > MAX_ROUTES_PER_PROBE * 4 {
        return Err(format!(
            "route_coverage discovery_cmd returned {} routes (limit {})",
            entries.len(),
            MAX_ROUTES_PER_PROBE * 4
        ));
    }
    Ok(entries
        .into_iter()
        .map(|r| normalize_coverage_key(&r))
        .filter(|r| !r.is_empty())
        .collect())
}

/// Normalizes a route or full URL to its canonical coverage comparison key.
/// Preserves SPA hash routes (`/#/admin` -> `/#/admin`) so hash-routed pages do
/// not collapse onto `/`, strips query strings, collapses duplicate slashes,
/// and removes trailing slashes on non-root paths.
pub fn normalize_coverage_key(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed == "*" || trimmed == "/*" {
        return "*".into();
    }

    let (path_raw, hash_route) = if let Ok(url) = url::Url::parse(trimmed) {
        let frag = url
            .fragment()
            .filter(|f| f.starts_with('/'))
            .map(|f| f.split('?').next().unwrap_or(f).to_string());
        (url.path().to_string(), frag)
    } else if let Some((before_hash, after_hash)) = trimmed.split_once('#') {
        let frag = after_hash.starts_with('/').then(|| {
            after_hash
                .split('?')
                .next()
                .unwrap_or(after_hash)
                .to_string()
        });
        let p = before_hash.split('?').next().unwrap_or(before_hash);
        (p.to_string(), frag)
    } else {
        (
            trimmed.split('?').next().unwrap_or(trimmed).to_string(),
            None,
        )
    };

    let norm_path = clean_path_slashes(&path_raw);
    if let Some(hr) = hash_route {
        let norm_hash = clean_path_slashes(&hr);
        if norm_path == "/" {
            return format!("/#{norm_hash}");
        }
        return format!("{norm_path}#{norm_hash}");
    }
    norm_path
}

fn clean_path_slashes(raw: &str) -> String {
    let mut collapsed = String::with_capacity(raw.len() + 1);
    let mut prev_slash = false;
    for ch in raw.chars() {
        if ch == '/' {
            if !prev_slash {
                collapsed.push('/');
            }
            prev_slash = true;
        } else {
            collapsed.push(ch);
            prev_slash = false;
        }
    }
    if !collapsed.starts_with('/') {
        collapsed.insert(0, '/');
    }
    if collapsed.len() > 1 && collapsed.ends_with('/') {
        collapsed.pop();
    }
    collapsed
}

fn route_segments(norm: &str) -> Vec<&str> {
    if norm == "/" {
        return Vec::new();
    }
    norm.trim_start_matches('/').split('/').collect()
}

fn is_param_segment(seg: &str) -> bool {
    (seg.starts_with(':') && seg.len() > 1)
        || (seg.starts_with('{') && seg.ends_with('}') && seg.len() > 2)
}

fn is_dynamic_template(norm: &str) -> bool {
    route_segments(norm).into_iter().any(is_param_segment)
}

/// Unidirectional match: `template` (discovered route) matched by concrete
/// `actual` (navigated path). Rejects wildcards in `actual` and requires every
/// `:param`/`{param}` position to match a non-empty concrete segment.
fn template_matches_concrete(template: &str, actual: &str) -> bool {
    if actual.contains('*') || is_dynamic_template(actual) {
        return false;
    }
    if template == actual {
        return true;
    }
    let t_segs = route_segments(template);
    let a_segs = route_segments(actual);
    if t_segs.len() != a_segs.len() {
        return false;
    }
    t_segs.iter().zip(a_segs.iter()).all(|(ts, as_)| {
        if is_param_segment(ts) {
            !as_.is_empty()
        } else {
            ts == as_
        }
    })
}

/// Unidirectional ignore rule match: `ignore_pattern` may be exact, `:param`,
/// or a trailing `/*` prefix rule matching `discovered`.
fn ignore_matches_discovered(discovered: &str, ignore_pattern: &str) -> bool {
    let d = normalize_coverage_key(discovered);
    let ig = normalize_coverage_key(ignore_pattern);
    if d.is_empty() || ig.is_empty() {
        return false;
    }
    if d == ig {
        return true;
    }
    if let Some(prefix) = ig.strip_suffix("/*") {
        let p = if prefix.is_empty() { "/" } else { prefix };
        return d == p || d.starts_with(&format!("{p}/"));
    }
    let d_segs = route_segments(&d);
    let i_segs = route_segments(&ig);
    if d_segs.len() != i_segs.len() {
        return false;
    }
    d_segs
        .iter()
        .zip(i_segs.iter())
        .all(|(ds, is_)| ds == is_ || (is_param_segment(is_) && !ds.is_empty()))
}

/// Collects concrete routes **actually landed on** in the current run from
/// executed `BrowserProbeReport`s (never re-reading mutable `routes_file` from
/// disk, never counting failed/unnavigated requests, and using the confirmed
/// post-redirect `landed_url` so `/admin -> /login` never claims `/admin`).
pub fn collect_executed_covered_routes(reports: &[BrowserProbeReport]) -> BTreeSet<String> {
    let mut covered = BTreeSet::new();
    for rep in reports {
        for r in &rep.routes {
            if let Some(ref landed) = r.landed_url {
                let key = normalize_coverage_key(landed);
                if !key.is_empty() && !key.contains('*') {
                    covered.insert(key);
                }
            }
        }
        for u in &rep.visited_urls {
            let key = normalize_coverage_key(u);
            if !key.is_empty() && !key.contains('*') {
                covered.insert(key);
            }
        }
    }
    covered
}

/// Computes strict static-first coverage diff between `discovered` routes,
/// concrete `covered` routes, and `ignore_routes`.
///
/// Static siblings (e.g. `/users/new`) never satisfy a dynamic sibling template
/// (e.g. `/users/:id`), `/` never satisfies `/:slug`, and wildcards on the
/// covered side are ignored.
pub fn compute_route_coverage(
    discovered: &[String],
    covered: &BTreeSet<String>,
    ignore_routes: &[String],
) -> RouteCoverageReport {
    let mut unique_discovered = BTreeSet::new();
    for r in discovered {
        let n = normalize_coverage_key(r);
        if !n.is_empty() && n != "*" {
            unique_discovered.insert(n);
        }
    }

    let concrete_covered: BTreeSet<String> = covered
        .iter()
        .map(|c| normalize_coverage_key(c))
        .filter(|c| !c.is_empty() && !c.contains('*') && !is_dynamic_template(c))
        .collect();

    let static_discovered: BTreeSet<&String> = unique_discovered
        .iter()
        .filter(|r| !is_dynamic_template(r))
        .collect();

    let mut covered_count = 0usize;
    let mut ignored_count = 0usize;
    let mut uncovered_routes = Vec::new();

    for route in &unique_discovered {
        let is_covered = if !is_dynamic_template(route) {
            concrete_covered.contains(route)
        } else {
            // Dynamic route requires a concrete navigated path that matches its
            // template AND is not claimed by a static sibling route in discovery.
            concrete_covered.iter().any(|cand| {
                !static_discovered.contains(cand) && template_matches_concrete(route, cand)
            })
        };

        if is_covered {
            covered_count += 1;
        } else if ignore_routes
            .iter()
            .any(|ign| ignore_matches_discovered(route, ign))
        {
            ignored_count += 1;
        } else {
            uncovered_routes.push(route.clone());
        }
    }

    RouteCoverageReport {
        discovered_count: unique_discovered.len(),
        covered_count,
        ignored_count,
        uncovered_routes,
    }
}

/// Executes `[route_coverage].discovery_cmd` and validates coverage strictly
/// against concrete routes visited during this run.
pub fn run_route_coverage_check(
    spec: &RouteCoverageSpec,
    executed_reports: &[BrowserProbeReport],
    workspace_root: &Path,
    scratch_dir: &Path,
    vars: &BTreeMap<String, String>,
    secrets: &mut Vec<String>,
    default_timeout: Duration,
) -> Result<RouteCoverageReport, String> {
    let cwd = match spec.cwd.as_deref() {
        Some(rel) => {
            let expanded = interpolate_with_secrets(rel, vars, secrets);
            ensure_confined_path(workspace_root, Path::new(&expanded))?
        }
        None => workspace_root.to_path_buf(),
    };
    let expanded_cmd = interpolate_with_secrets(&spec.discovery_cmd, vars, secrets);
    let timeout = spec
        .timeout_ms
        .map(Duration::from_millis)
        .unwrap_or(default_timeout.min(Duration::from_secs(30)));
    let out = run_command_bounded(
        &expanded_cmd,
        &cwd,
        vars,
        scratch_dir,
        "route-coverage",
        timeout,
    )?;
    if out.timed_out {
        return Err(format!(
            "route_coverage discovery_cmd timed out after {}ms",
            timeout.as_millis()
        ));
    }
    if out.exit_code != Some(0) {
        return Err(format!(
            "route_coverage discovery_cmd failed (exit {:?}): {}",
            out.exit_code,
            out.stderr.trim()
        ));
    }
    let discovered = parse_discovered_routes(&out.stdout)?;
    if discovered.is_empty() {
        return Err("route_coverage discovery_cmd returned zero routes".into());
    }
    let covered = collect_executed_covered_routes(executed_reports);
    Ok(compute_route_coverage(
        &discovered,
        &covered,
        &spec.ignore_routes,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coverage_normalization_preserves_hash_routes_and_strips_queries() {
        assert_eq!(normalize_coverage_key("/"), "/");
        assert_eq!(normalize_coverage_key("/login/"), "/login");
        assert_eq!(
            normalize_coverage_key("http://127.0.0.1:3000/a/b/?x=1#sec"),
            "/a/b"
        );
        assert_eq!(
            normalize_coverage_key("http://127.0.0.1:3000/#/admin/users?tab=1"),
            "/#/admin/users"
        );
        assert_eq!(normalize_coverage_key("/#/billing/"), "/#/billing");
    }

    #[test]
    fn static_sibling_root_and_wildcards_never_satisfy_dynamic_routes() {
        let discovered = vec![
            "/".into(),
            "/:slug".into(),
            "/users/new".into(),
            "/users/:id".into(),
            "/share/:token".into(),
        ];
        // Visiting only `/` and `/users/new` (plus an attempted wildcard `/users/*`)
        // MUST NOT satisfy `/:slug` or `/users/:id`.
        let covered: BTreeSet<String> = [
            "/".into(),
            "/users/new".into(),
            "/users/*".into(),
            "/share/demo-123".into(),
        ]
        .into_iter()
        .collect();

        let report = compute_route_coverage(&discovered, &covered, &[]);
        assert_eq!(report.discovered_count, 5);
        assert_eq!(report.covered_count, 3); // `/`, `/users/new`, `/share/:token`
        assert_eq!(report.uncovered_routes, vec!["/:slug", "/users/:id"]);

        // Once a real concrete dynamic sample `/users/42` and `/about` are visited, both pass.
        let mut covered2 = covered;
        covered2.insert("/users/42".into());
        covered2.insert("/about".into());
        let report2 = compute_route_coverage(&discovered, &covered2, &[]);
        assert!(report2.uncovered_routes.is_empty(), "{report2:?}");
    }

    #[cfg(unix)]
    #[test]
    fn load_routes_file_raw_rejects_fifo_without_blocking() {
        let ws = riff_core::test_env::scratch_dir("routes-fifo");
        let fifo = ws.join("routes.fifo");
        let c_path = std::ffi::CString::new(fifo.to_string_lossy().as_bytes()).unwrap();
        let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "mkfifo failed");
        let err = load_routes_file_raw(&ws, "routes.fifo")
            .expect_err("FIFO routes_file must fail immediately");
        assert!(
            err.contains("regular file") || err.contains("cannot open"),
            "{err}"
        );
    }
}
