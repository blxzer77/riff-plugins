//! Content-addressed WebFetch snapshots and local range reads.
//!
//! The body is durable, globally scoped under `$RIFF_HOME`, and never
//! overwritten when a page changes. A URL → latest hash index under
//! `$RIFF_HOME/url-index/` (one file per URL) lets a `riff web fetch` in a
//! later process find it immediately.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};

use super::fetcher::FetchedPage;

const INDEX_TTL: Duration = Duration::from_secs(15 * 60);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotMetadata {
    pub url: String,
    pub final_url: String,
    pub redirects: Vec<String>,
    pub status: u16,
    pub content_type: String,
    pub fetched_at: DateTime<Utc>,
    pub fetched_by: String,
    pub sha256: String,
    pub bytes: usize,
    pub provider_format: Option<String>,
    pub freshness: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub hash: String,
    pub metadata: SnapshotMetadata,
    pub text: String,
    pub path: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderSnapshotInput {
    pub url: String,
    pub final_url: String,
    pub status: u16,
    pub content_type: String,
    pub fetched_at: DateTime<Utc>,
    pub fetched_by: String,
    pub text: String,
    pub provider_format: String,
    pub freshness: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RangeSpec {
    Chars { start: usize, end: Option<usize> },
    Section(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectedRange {
    pub text: String,
    pub start: usize,
    pub end: usize,
    pub total: usize,
    pub section: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RangeError {
    Invalid,
    OutOfBounds(usize),
    SectionNotFound {
        requested: String,
        headings: Vec<String>,
    },
}

impl std::fmt::Display for RangeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid => f.write_str("range_invalid"),
            Self::OutOfBounds(total) => write!(f, "range_out_of_bounds: page has {total} chars"),
            Self::SectionNotFound { headings, .. } => {
                if headings.is_empty() {
                    f.write_str("section_not_found")
                } else {
                    write!(f, "section_not_found; headings: {}", headings.join(", "))
                }
            }
        }
    }
}

impl std::error::Error for RangeError {}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct UrlIndexEntry {
    hash: String,
    fetched_at: DateTime<Utc>,
}

fn url_index_dir() -> PathBuf {
    crate::home::riff_home().join("url-index")
}

fn url_index_path(normalized: &str) -> PathBuf {
    url_index_dir().join(sha256_hex(normalized.as_bytes()))
}

fn read_index_entry(normalized: &str) -> Option<UrlIndexEntry> {
    let bytes = std::fs::read(url_index_path(normalized)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn write_index_entry(normalized: &str, entry: &UrlIndexEntry) -> std::io::Result<()> {
    let dir = url_index_dir();
    ensure_private_dir(&dir)?;
    let path = url_index_path(normalized);
    let temp = dir.join(format!(".tmp-{}", uuid::Uuid::new_v4().simple()));
    std::fs::write(
        &temp,
        serde_json::to_vec(entry).map_err(std::io::Error::other)?,
    )?;
    set_private_file_permissions(&temp);
    std::fs::rename(&temp, path)
}

pub fn snapshots_root() -> PathBuf {
    crate::home::riff_home().join("web-snapshots")
}

pub fn save_direct(page: &FetchedPage) -> Result<Snapshot, std::io::Error> {
    let hash = sha256_hex(&page.raw_body);
    let metadata = SnapshotMetadata {
        url: page.original_url.clone(),
        final_url: page.final_url.clone(),
        redirects: page.redirects.iter().map(|hop| hop.to.clone()).collect(),
        status: page.status,
        content_type: page.content_type.clone(),
        fetched_at: page.fetched_at,
        fetched_by: "riff".to_string(),
        sha256: hash.clone(),
        bytes: page.raw_body.len(),
        provider_format: None,
        freshness: None,
    };
    save(metadata, page.text.clone(), &page.original_url, &hash)
}

pub fn save_provider(input: ProviderSnapshotInput) -> Result<Snapshot, std::io::Error> {
    let hash = sha256_hex(input.text.as_bytes());
    let metadata = SnapshotMetadata {
        url: input.url.clone(),
        final_url: input.final_url,
        redirects: Vec::new(),
        status: input.status,
        content_type: input.content_type,
        fetched_at: input.fetched_at,
        fetched_by: input.fetched_by,
        sha256: hash.clone(),
        bytes: input.text.len(),
        provider_format: Some(input.provider_format),
        freshness: input.freshness,
    };
    save(metadata, input.text, &input.url, &hash)
}

fn save(
    metadata: SnapshotMetadata,
    text: String,
    index_url: &str,
    hash: &str,
) -> Result<Snapshot, std::io::Error> {
    let root = snapshots_root();
    ensure_private_dir(&root)?;
    let hash_dir = root.join(&hash[..2]);
    ensure_private_dir(&hash_dir)?;
    let path = hash_dir.join(format!("{hash}.md"));
    if !path.exists() {
        let temp = hash_dir.join(format!(".{hash}.tmp-{}", uuid::Uuid::new_v4().simple()));
        std::fs::write(&temp, serialize_snapshot(&metadata, &text))?;
        set_private_file_permissions(&temp);
        std::fs::rename(&temp, &path)?;
        set_private_file_permissions(&path);
    }
    let _ = write_index_entry(
        &normalize_index_url(index_url),
        &UrlIndexEntry {
            hash: hash.to_string(),
            fetched_at: metadata.fetched_at,
        },
    );
    Ok(Snapshot {
        hash: hash.to_string(),
        metadata,
        text,
        path,
    })
}

/// Latest snapshot for a URL, only while the 15-minute index entry is fresh.
pub fn lookup_latest(url: &str) -> Option<Snapshot> {
    let entry = read_index_entry(&normalize_index_url(url))?;
    let age = Utc::now().signed_duration_since(entry.fetched_at);
    if age < chrono::Duration::zero() || age.to_std().ok()? > INDEX_TTL {
        return None;
    }
    read(&entry.hash).ok()
}

/// Latest snapshot for a URL regardless of age (a `range` continuation reads
/// the snapshot for as long as the file exists, and does not count against the
/// fetch budget).
pub fn lookup_any(url: &str) -> Option<Snapshot> {
    let key = normalize_index_url(url);
    match read_index_entry(&key).and_then(|entry| read(&entry.hash).ok()) {
        Some(snapshot) => Some(snapshot),
        None => find_latest_on_disk(&key),
    }
}

fn find_latest_on_disk(normalized: &str) -> Option<Snapshot> {
    let root = snapshots_root();
    let mut newest: Option<(std::time::SystemTime, String)> = None;
    for prefix in std::fs::read_dir(root).ok()? {
        let prefix = prefix.ok()?;
        if !prefix.file_type().ok()?.is_dir() || prefix.file_name() == "tmp" {
            continue;
        }
        for file in std::fs::read_dir(prefix.path()).ok()? {
            let file = file.ok()?;
            let name = file.file_name();
            let Some(hash) = name.to_str().and_then(|name| name.strip_suffix(".md")) else {
                continue;
            };
            let Ok(content) = std::fs::read_to_string(file.path()) else {
                continue;
            };
            let Some((metadata, _)) = parse_snapshot(&content) else {
                continue;
            };
            if normalize_index_url(&metadata.url) != normalized
                && normalize_index_url(&metadata.final_url) != normalized
            {
                continue;
            }
            let modified = file
                .metadata()
                .and_then(|metadata| metadata.modified())
                .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            if newest.as_ref().is_none_or(|(best, _)| modified > *best) {
                newest = Some((modified, hash.to_string()));
            }
        }
    }
    let (_, hash) = newest?;
    read(&hash).ok()
}

/// Test seam: make an index entry look `age` old.
#[cfg(test)]
pub fn age_index_entry_for_tests(url: &str, age: chrono::Duration) {
    let key = normalize_index_url(url);
    if let Some(mut entry) = read_index_entry(&key) {
        entry.fetched_at = Utc::now() - age;
        write_index_entry(&key, &entry).unwrap();
    }
}

pub fn read(hash: &str) -> Result<Snapshot, std::io::Error> {
    if hash.len() < 2 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid snapshot hash",
        ));
    }
    let path = snapshots_root().join(&hash[..2]).join(format!("{hash}.md"));
    let content = std::fs::read_to_string(&path)?;
    let (metadata, text) = parse_snapshot(&content).ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid snapshot metadata")
    })?;
    Ok(Snapshot {
        hash: hash.to_string(),
        metadata,
        text,
        path,
    })
}

/// Forgets every URL → snapshot pointer; the snapshots stay.
pub fn clear_index() {
    let _ = std::fs::remove_dir_all(url_index_dir());
}

pub fn cleanup_retention(days: u32) -> Result<usize, std::io::Error> {
    let root = snapshots_root();
    if !root.exists() {
        return Ok(0);
    }
    let cutoff = std::time::SystemTime::now()
        .checked_sub(Duration::from_secs(u64::from(days) * 24 * 60 * 60))
        .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
    let mut removed = 0;
    for prefix in std::fs::read_dir(&root)? {
        let prefix = prefix?;
        if !prefix.file_type()?.is_dir() || prefix.file_name() == "tmp" {
            continue;
        }
        for file in std::fs::read_dir(prefix.path())? {
            let file = file?;
            if !file.file_type()?.is_file() {
                continue;
            }
            if file
                .metadata()?
                .modified()
                .is_ok_and(|modified| modified < cutoff)
            {
                std::fs::remove_file(file.path())?;
                removed += 1;
            }
        }
    }
    Ok(removed)
}

pub fn parse_range(spec: Option<&str>) -> Result<Option<RangeSpec>, RangeError> {
    let Some(spec) = spec.filter(|spec| !spec.is_empty()) else {
        return Ok(None);
    };
    if let Some(chars) = spec.strip_prefix("chars:") {
        let (start, end) = chars.split_once('-').ok_or(RangeError::Invalid)?;
        let start = start.parse::<usize>().map_err(|_| RangeError::Invalid)?;
        let end = if end.is_empty() {
            None
        } else {
            Some(end.parse::<usize>().map_err(|_| RangeError::Invalid)?)
        };
        if end.is_some_and(|end| start > end) {
            return Err(RangeError::Invalid);
        }
        return Ok(Some(RangeSpec::Chars { start, end }));
    }
    if let Some(section) = spec.strip_prefix('#').filter(|value| !value.is_empty()) {
        return Ok(Some(RangeSpec::Section(section.to_string())));
    }
    Err(RangeError::Invalid)
}

pub fn select_range(
    text: &str,
    spec: Option<&RangeSpec>,
    max_chars: usize,
) -> Result<SelectedRange, RangeError> {
    let chars = text.chars().collect::<Vec<_>>();
    let total = chars.len();
    let (start, end, section) = match spec {
        None => (0, total, None),
        Some(RangeSpec::Chars { start, end }) => {
            if *start >= total && total != 0 {
                return Err(RangeError::OutOfBounds(total));
            }
            if *start > total {
                return Err(RangeError::OutOfBounds(total));
            }
            let end = end.unwrap_or(total).min(total);
            (*start, end, None)
        }
        Some(RangeSpec::Section(requested)) => section_bounds(text, requested)?,
    };
    let capped_end = start.saturating_add(max_chars).min(end);
    Ok(SelectedRange {
        text: chars[start..capped_end].iter().collect(),
        start,
        end: capped_end,
        total,
        section,
    })
}

/// Strips inline Markdown link targets (`[Label](url)` → `Label`), permalink
/// anchor glyphs (`§`, `¶`), and decorative emphasis/code wrappers so rustdoc
/// (`## [§](...)Fairness`) and Sphinx (`## Task groups[¶](...)`) headings match
/// `--range '#fairness'` / `--range '#task-groups'` cleanly.
fn clean_heading_title(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('#').trim();
    let mut out = String::with_capacity(trimmed.len());
    let chars: Vec<char> = trimmed.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '['
            && let Some(close_bracket) = chars[i + 1..].iter().position(|&c| c == ']')
        {
            let close_idx = i + 1 + close_bracket;
            if chars.get(close_idx + 1) == Some(&'(')
                && let Some(close_paren) = chars[close_idx + 2..].iter().position(|&c| c == ')')
            {
                let label: String = chars[i + 1..close_idx].iter().collect();
                let label_trimmed = label.trim();
                if !matches!(label_trimmed, "§" | "¶" | "#" | "🔗") {
                    out.push_str(&label);
                }
                i = close_idx + 2 + close_paren + 1;
                continue;
            }
        }
        if !matches!(chars[i], '`' | '*' | '§' | '¶') {
            out.push(chars[i]);
        }
        i += 1;
    }
    let collapsed = out.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        trimmed.to_string()
    } else {
        collapsed
    }
}

fn setext_underline_level(line: &str) -> Option<usize> {
    let trimmed = line.trim();
    if trimmed.len() < 3 {
        return None;
    }
    if trimmed.bytes().all(|b| b == b'=') {
        Some(1)
    } else if trimmed.bytes().all(|b| b == b'-') {
        Some(2)
    } else {
        None
    }
}

fn section_bounds(
    text: &str,
    requested: &str,
) -> Result<(usize, usize, Option<String>), RangeError> {
    let mut headings = Vec::new();
    let mut candidates: Vec<(String, String, usize, usize)> = Vec::new();
    let mut char_offset = 0usize;
    let mut prev_line: Option<(String, usize)> = None;
    let mut in_fence = false;
    let mut in_frontmatter = false;

    for (line_idx, line) in text.split_inclusive('\n').enumerate() {
        let without_newline = line.trim_end_matches(['\r', '\n']);
        let trimmed = without_newline.trim();
        if line_idx == 0 && trimmed == "---" {
            in_frontmatter = true;
            char_offset += line.chars().count();
            continue;
        }
        if in_frontmatter {
            if trimmed == "---" || trimmed == "..." || trimmed.is_empty() {
                in_frontmatter = false;
            }
            prev_line = None;
            char_offset += line.chars().count();
            continue;
        }
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            prev_line = None;
            char_offset += line.chars().count();
            continue;
        }
        if !in_fence {
            // Rustdoc `<details class="toggle top-doc" open>` wraps section
            // headings inside blockquote lines (`> ## [§](...)Fairness`);
            // strip optional leading `> ` prefixes when matching ATX headings.
            let heading_line = without_newline.trim_start_matches(['>', ' ']);
            let bytes = heading_line.as_bytes();
            let level = bytes.iter().take_while(|byte| **byte == b'#').count();
            if (1..=6).contains(&level) && bytes.get(level) == Some(&b' ') {
                let title = clean_heading_title(&heading_line[level + 1..]);
                headings.push(title.clone());
                candidates.push((slug(&title), title, level, char_offset));
                prev_line = None;
                char_offset += line.chars().count();
                continue;
            }
            if let Some(setext_level) = setext_underline_level(without_newline)
                && let Some((prev_text, prev_offset)) = prev_line.take()
            {
                let title = clean_heading_title(&prev_text);
                if !title.is_empty() {
                    headings.push(title.clone());
                    candidates.push((slug(&title), title, setext_level, prev_offset));
                    char_offset += line.chars().count();
                    continue;
                }
            }
            if !trimmed.is_empty() && setext_underline_level(without_newline).is_none() {
                prev_line = Some((trimmed.to_string(), char_offset));
            } else {
                prev_line = None;
            }
        }
        char_offset += line.chars().count();
    }

    let requested_clean = clean_heading_title(requested);
    let requested_slug = slug(&requested_clean);
    let selected = candidates
        .iter()
        .find(|(candidate, _, _, _)| candidate == &requested_slug)
        .or_else(|| {
            let lowered = requested_clean.to_lowercase();
            candidates
                .iter()
                .find(|(_, title, _, _)| title.to_lowercase().contains(&lowered))
        });
    let Some((_, title, level, start)) = selected else {
        return Err(RangeError::SectionNotFound {
            requested: requested.to_string(),
            headings: headings.into_iter().take(30).collect(),
        });
    };
    let end = candidates
        .iter()
        .filter(|(_, _, other_level, other_start)| *other_start > *start && *other_level <= *level)
        .map(|(_, _, _, other_start)| *other_start)
        .next()
        .unwrap_or_else(|| text.chars().count());
    Ok((*start, end, Some(title.clone())))
}

fn slug(value: &str) -> String {
    let mut result = String::new();
    let mut pending_dash = false;
    for character in value.chars().flat_map(char::to_lowercase) {
        if character.is_alphanumeric() {
            if pending_dash && !result.is_empty() {
                result.push('-');
            }
            pending_dash = false;
            result.push(character);
        } else if !result.is_empty() {
            pending_dash = true;
        }
    }
    result
}

fn normalize_index_url(url: &str) -> String {
    let Ok(mut parsed) = reqwest::Url::parse(url) else {
        return url.to_string();
    };
    if parsed.scheme() == "http" && parsed.port().is_none() {
        let _ = parsed.set_scheme("https");
    }
    parsed.set_fragment(None);
    parsed.to_string()
}

fn sha256_hex(value: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(value);
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn serialize_snapshot(metadata: &SnapshotMetadata, text: &str) -> String {
    let redirects = serde_json::to_string(&metadata.redirects).unwrap_or_else(|_| "[]".to_string());
    let provider_format = metadata.provider_format.as_deref().unwrap_or("");
    let freshness = metadata.freshness.as_deref().unwrap_or("");
    format!(
        "url: {}\nfinal_url: {}\nredirects: {}\nstatus: {}\ncontent_type: {}\nfetched_at: {}\nfetched_by: {}\nsha256: {}\nbytes: {}\nprovider_format: {}\nfreshness: {}\n\n{}",
        header_value(&metadata.url),
        header_value(&metadata.final_url),
        redirects,
        metadata.status,
        header_value(&metadata.content_type),
        metadata.fetched_at.to_rfc3339(),
        header_value(&metadata.fetched_by),
        metadata.sha256,
        metadata.bytes,
        header_value(provider_format),
        header_value(freshness),
        text,
    )
}

fn header_value(value: &str) -> String {
    value.replace('\n', "%0A").replace('\r', "%0D")
}

fn parse_snapshot(value: &str) -> Option<(SnapshotMetadata, String)> {
    let (header, text) = value.split_once("\n\n")?;
    let mut fields = HashMap::new();
    for line in header.lines() {
        let (key, value) = line.split_once(": ")?;
        fields.insert(key, value);
    }
    let redirects = serde_json::from_str(fields.get("redirects")?).ok()?;
    Some((
        SnapshotMetadata {
            url: fields.get("url")?.to_string(),
            final_url: fields.get("final_url")?.to_string(),
            redirects,
            status: fields.get("status")?.parse().ok()?,
            content_type: fields.get("content_type")?.to_string(),
            fetched_at: fields.get("fetched_at")?.parse().ok()?,
            fetched_by: fields.get("fetched_by")?.to_string(),
            sha256: fields.get("sha256")?.to_string(),
            bytes: fields.get("bytes")?.parse().ok()?,
            provider_format: non_empty(fields.get("provider_format").copied()),
            freshness: non_empty(fields.get("freshness").copied()),
        },
        text.to_string(),
    ))
}

fn non_empty(value: Option<&str>) -> Option<String> {
    value.filter(|value| !value.is_empty()).map(str::to_string)
}

fn ensure_private_dir(path: &Path) -> Result<(), std::io::Error> {
    std::fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn set_private_file_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_unicode_ranges_without_splitting_scalars() {
        let spec = parse_range(Some("chars:1-3")).unwrap().unwrap();
        let selected = select_range("a🙂中b", Some(&spec), 40).unwrap();
        assert_eq!(selected.text, "🙂中");
        assert_eq!(selected.total, 4);
    }

    #[test]
    fn range_errors_are_named_and_half_open() {
        assert_eq!(parse_range(Some("chars:4-2")), Err(RangeError::Invalid));
        let spec = parse_range(Some("chars:10-")).unwrap().unwrap();
        assert_eq!(
            select_range("abc", Some(&spec), 20),
            Err(RangeError::OutOfBounds(3))
        );
        assert_eq!(parse_range(Some("chars:nope")), Err(RangeError::Invalid));
    }

    #[test]
    fn section_selection_matches_atx_setext_and_anchor_linked_headings() {
        let page = "# Intro\nintro text\n## [API Reference](#api-reference)\napi text\n### Detail\ndetail\n## Next\nnext";
        let spec = parse_range(Some("#api-reference")).unwrap().unwrap();
        let selected = select_range(page, Some(&spec), 100).unwrap();
        assert_eq!(
            selected.text,
            "## [API Reference](#api-reference)\napi text\n### Detail\ndetail\n"
        );
        assert_eq!(selected.section.as_deref(), Some("API Reference"));

        let setext_page = "Top Heading\n===========\ntop\nSub Section\n-----------\nsub body\nNext Sub\n--------\ntail";
        let setext_spec = parse_range(Some("#sub-section")).unwrap().unwrap();
        let setext_selected = select_range(setext_page, Some(&setext_spec), 100).unwrap();
        assert_eq!(setext_selected.text, "Sub Section\n-----------\nsub body\n");

        let frontmatter_page =
            "---\ntitle: Guide\ndescription: Frontmatter line\n---\n# Real Intro\nbody\n";
        let missing = select_range(
            frontmatter_page,
            Some(&RangeSpec::Section("nope".into())),
            100,
        )
        .unwrap_err();
        assert_eq!(
            missing,
            RangeError::SectionNotFound {
                requested: "nope".into(),
                headings: vec!["Real Intro".into()],
            }
        );

        // Rustdoc `<details>` blockquote headings and Sphinx `¶` anchors.
        let rustdoc_page = "> ## [§](https://docs.rs/tokio#fairness)Fairness\n> fair body\n> ## [§](https://docs.rs/tokio#panics)Panics\n> panic body\n";
        let rustdoc_spec = parse_range(Some("#fairness")).unwrap().unwrap();
        let rustdoc_sel = select_range(rustdoc_page, Some(&rustdoc_spec), 200).unwrap();
        assert_eq!(rustdoc_sel.section.as_deref(), Some("Fairness"));
        assert!(rustdoc_sel.text.contains("fair body"));
        assert!(!rustdoc_sel.text.contains("panic body"));
    }

    #[test]
    fn section_not_found_lists_at_most_thirty_headings() {
        let page = (0..40).map(|i| format!("# H{i}\n")).collect::<String>();
        let spec = RangeSpec::Section("missing".to_string());
        let error = select_range(&page, Some(&spec), 100).unwrap_err();
        assert!(
            matches!(error, RangeError::SectionNotFound { headings, .. } if headings.len() == 30)
        );
    }

    fn with_config_home<T>(name: &str, run: impl FnOnce(&std::path::Path) -> T) -> T {
        let _lock = crate::test_env::TEST_ENV_LOCK.lock().unwrap();
        let dir = crate::test_env::scratch_root().join(format!(
            "riff-snapshot-{name}-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let guard = crate::test_env::HomeGuard::set(&dir);
        clear_index();
        let result = run(&dir);
        drop(guard);
        let _ = std::fs::remove_dir_all(&dir);
        result
    }

    fn page(body: &str) -> FetchedPage {
        FetchedPage {
            original_url: "https://example.com/doc".to_string(),
            final_url: "https://example.com/doc".to_string(),
            redirects: Vec::new(),
            status: 200,
            content_type: "text/html".to_string(),
            fetched_at: Utc::now(),
            raw_body: body.as_bytes().to_vec(),
            text: body.to_string(),
        }
    }

    #[test]
    fn snapshots_are_content_addressed_and_change_creates_a_new_version() {
        with_config_home("versions", |root| {
            let first = save_direct(&page("version one")).unwrap();
            let same = save_direct(&page("version one")).unwrap();
            let second = save_direct(&page("version two")).unwrap();
            assert_eq!(first.hash, same.hash);
            assert_ne!(first.hash, second.hash);
            assert!(first.path.exists() && second.path.exists());
            let reread = read(&first.hash).unwrap();
            assert_eq!(reread.text, "version one");
            assert_eq!(reread.metadata.fetched_by, "riff");
            let hash_dir = root.join("web-snapshots").join(&first.hash[..2]);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let dir_mode = std::fs::metadata(root.join("web-snapshots"))
                    .unwrap()
                    .permissions()
                    .mode();
                assert_eq!(dir_mode & 0o777, 0o700);
                let file_mode = std::fs::metadata(hash_dir.join(format!("{}.md", first.hash)))
                    .unwrap()
                    .permissions()
                    .mode();
                assert_eq!(file_mode & 0o777, 0o600);
            }
        });
    }

    #[test]
    fn the_url_index_expires_after_fifteen_minutes_but_range_reads_do_not() {
        with_config_home("ttl", |_root| {
            let snapshot = save_direct(&page("body")).unwrap();
            assert_eq!(
                lookup_latest("https://example.com/doc").unwrap().hash,
                snapshot.hash
            );
            age_index_entry_for_tests("https://example.com/doc", chrono::Duration::minutes(16));
            assert!(lookup_latest("https://example.com/doc").is_none());
            assert_eq!(
                lookup_any("https://example.com/doc").unwrap().hash,
                snapshot.hash
            );
        });
    }

    #[test]
    fn a_range_read_finds_the_snapshot_after_the_index_is_gone() {
        with_config_home("restart", |_root| {
            let snapshot = save_direct(&page("persisted body")).unwrap();
            clear_index();
            let found = lookup_any("https://example.com/doc").expect("disk scan finds the file");
            assert_eq!(found.hash, snapshot.hash);
            assert_eq!(found.text, "persisted body");
            assert!(lookup_any("https://example.com/other").is_none());
        });
    }

    #[test]
    fn provider_snapshots_record_fetched_by_and_freshness() {
        with_config_home("provider", |_root| {
            let snapshot = save_provider(ProviderSnapshotInput {
                url: "https://example.com/doc".to_string(),
                final_url: "https://example.com/final".to_string(),
                status: 403,
                content_type: "text/markdown".to_string(),
                fetched_at: Utc::now(),
                fetched_by: "firecrawl".to_string(),
                text: "# Firecrawl body".to_string(),
                provider_format: "markdown".to_string(),
                freshness: Some("live".to_string()),
            })
            .unwrap();
            let reread = read(&snapshot.hash).unwrap();
            assert_eq!(reread.metadata.fetched_by, "firecrawl");
            assert_eq!(reread.metadata.final_url, "https://example.com/final");
            assert_eq!(reread.metadata.status, 403);
            assert_eq!(reread.metadata.provider_format.as_deref(), Some("markdown"));
            assert_eq!(reread.metadata.freshness.as_deref(), Some("live"));
            assert_eq!(reread.text, "# Firecrawl body");
        });
    }

    #[test]
    fn retention_removes_files_older_than_the_window_only() {
        with_config_home("retention", |_root| {
            let snapshot = save_direct(&page("old")).unwrap();
            let old = std::time::SystemTime::now() - Duration::from_secs(40 * 24 * 60 * 60);
            let file = std::fs::File::options()
                .write(true)
                .open(&snapshot.path)
                .unwrap();
            file.set_modified(old).unwrap();
            drop(file);
            let fresh = save_direct(&page("new")).unwrap();
            assert_eq!(cleanup_retention(30).unwrap(), 1);
            assert!(!snapshot.path.exists());
            assert!(fresh.path.exists());
            assert_eq!(cleanup_retention(30).unwrap(), 0);
        });
    }

    #[test]
    fn invalid_hashes_are_rejected_before_any_path_is_built() {
        with_config_home("hash", |_root| {
            for hash in ["", "a", "../etc/passwd", "zz", "ab/cd"] {
                assert!(read(hash).is_err(), "{hash}");
            }
        });
    }

    #[test]
    fn snapshot_serialization_round_trips_metadata_and_text() {
        let metadata = SnapshotMetadata {
            url: "https://example.com".to_string(),
            final_url: "https://example.com/docs".to_string(),
            redirects: vec!["https://example.com/docs".to_string()],
            status: 200,
            content_type: "text/html".to_string(),
            fetched_at: Utc::now(),
            fetched_by: "riff".to_string(),
            sha256: "a".repeat(64),
            bytes: 12,
            provider_format: None,
            freshness: None,
        };
        let encoded = serialize_snapshot(&metadata, "# title\nbody");
        let (decoded, text) = parse_snapshot(&encoded).unwrap();
        assert_eq!(decoded, metadata);
        assert_eq!(text, "# title\nbody");
    }
}
