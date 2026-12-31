//! Credential redaction and state digests.
//!
//! Matched credential spans are replaced with [`REDACTED`] (`<redacted>`) before
//! diagnostic excerpts, telemetry bundles, or receipts reach disk.

use std::sync::OnceLock;

use regex::Regex;
use serde_json::Value;
use sha2::{Digest, Sha256};

pub const REDACTED: &str = "<redacted>";

struct Rules {
    private_key: Regex,
    token_prefixed: Regex,
    github_token: Regex,
    aws_access_key: Regex,
    jwt: Regex,
    bearer: Regex,
    assignment: Regex,
}

fn rules() -> &'static Rules {
    static RULES: OnceLock<Rules> = OnceLock::new();
    RULES.get_or_init(|| Rules {
        private_key: Regex::new(
            r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----[\s\S]*?-----END [A-Z0-9 ]*PRIVATE KEY-----",
        )
        .expect("private-key rule"),
        token_prefixed: Regex::new(r"\b(?:sk|rk|pk)[-_](?:live_|test_|proj_)?[A-Za-z0-9_-]{16,}\b")
            .expect("prefixed-token rule"),
        github_token: Regex::new(
            r"\b(?:gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|glpat-[A-Za-z0-9_-]{16,})\b",
        )
        .expect("github-token rule"),
        aws_access_key: Regex::new(r"\b(?:AKIA|ASIA|ABIA|ACCA)[A-Z2-7]{16}\b")
            .expect("aws-key rule"),
        jwt: Regex::new(r"\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\b")
            .expect("jwt rule"),
        bearer: Regex::new(r"(?i)\bBearer\s+[A-Za-z0-9._~+/-]{12,}=*")
            .expect("bearer rule"),
        // Bare `pass` matches only as a standalone or separator-delimited
        // identifier (`pass=`, `db_pass:`, `smtp-pass=`), not English words like
        // `passes:` or `bypass:`.
        assignment: Regex::new(
            r#"(?i)\b(?:[A-Z0-9_.-]*(?:api[_-]?key|access[_-]?(?:key|token)|auth(?:orization)?[_-]?token|token|secret|pass(?:word|wd|phrase)|credentials?|client[_-]?secret|private[_-]?key)[A-Z0-9_.-]*|(?:[A-Z0-9_.-]*[_.-])?pass[0-9]*(?:[_.-][A-Z0-9_.-]*)?)\b["']?\s*[=:]\s*["']?[^\s"',;]{8,}["']?"#,
        )
        .expect("assignment rule"),
    })
}

/// Replace every credential-shaped span in `text` with [`REDACTED`].
pub fn redact_text(text: &str) -> String {
    let rules = rules();
    let mut out = text.to_string();
    for rule in [
        &rules.private_key,
        &rules.token_prefixed,
        &rules.github_token,
        &rules.aws_access_key,
        &rules.jwt,
        &rules.bearer,
        &rules.assignment,
    ] {
        out = rule.replace_all(&out, REDACTED).into_owned();
    }
    out
}

/// Redact every string inside a JSON value, in place.
pub fn redact_value(value: &mut Value) {
    match value {
        Value::String(text) => {
            let redacted = redact_text(text);
            if redacted != *text {
                *text = redacted;
            }
        }
        Value::Array(items) => {
            for item in items {
                redact_value(item);
            }
        }
        Value::Object(map) => {
            for (key, item) in map.iter_mut() {
                if is_credential_key(key) && item.is_string() {
                    *item = Value::String(REDACTED.to_string());
                    continue;
                }
                redact_value(item);
            }
        }
        _ => {}
    }
}

/// Key names that mark their value as a credential.
pub fn is_credential_key(key: &str) -> bool {
    static KEY: OnceLock<Regex> = OnceLock::new();
    KEY.get_or_init(|| {
        Regex::new(
            r"(?i)(api[_-]?key|access[_-]?(key|token)|auth(?:orization)?[_-]?token|token|secret|pass(?:word|wd|phrase)|credentials?|client[_-]?secret|private[_-]?key)",
        )
        .expect("credential-key rule")
    })
    .is_match(key)
}

fn canonicalize_json(value: &Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.iter().map(canonicalize_json).collect()),
        Value::Object(map) => {
            let sorted: std::collections::BTreeMap<&String, Value> =
                map.iter().map(|(k, v)| (k, canonicalize_json(v))).collect();
            let mut out = serde_json::Map::with_capacity(sorted.len());
            for (k, v) in sorted {
                out.insert(k.clone(), v);
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

/// SHA-256 (lowercase hex) of the canonical serialized state plus its byte length.
pub fn state_digest(state: &Value) -> (String, usize) {
    let canonical = canonicalize_json(state);
    let bytes = serde_json::to_vec(&canonical).unwrap_or_default();
    let digest = Sha256::digest(&bytes);
    let hex = digest
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    (hex, bytes.len())
}

/// Whether a path is credential-bearing and must never enter persisted state.
pub fn is_credential_path(path: &str) -> bool {
    let file_name = path
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(path)
        .to_ascii_lowercase();
    file_name == ".env"
        || file_name.starts_with(".env.")
        || file_name.ends_with(".pem")
        || file_name.ends_with(".key")
        || file_name.starts_with("id_rsa")
        || file_name.starts_with("id_ed25519")
        || file_name.starts_with("id_ecdsa")
        || file_name.starts_with("credentials")
        || file_name == ".netrc"
        || file_name == ".npmrc"
        || file_name == ".pypirc"
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn prefixed_tokens_aws_keys_and_jwts_are_redacted() {
        for secret in [
            "sk-proj-abcdefghijklmnopqrstuvwxyz012345",
            "sk-ant-api03-abcdefghijklmnopqrstuvwxyz",
            "ghp_abcdefghijklmnopqrstuvwxyz0123456789",
            "github_pat_11ABCDEFG0123456789_abcdefghijklmnop",
            "AKIAIOSFODNN7EXAMPLE",
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U", // gitleaks:allow -- RFC 7519 sample token
        ] {
            let text = format!("before {secret} after");
            let redacted = redact_text(&text);
            assert!(
                !redacted.contains(secret),
                "secret survived redaction: {redacted}"
            );
            assert!(redacted.contains(REDACTED), "{redacted}");
            assert!(redacted.starts_with("before "), "context preserved");
            assert!(redacted.ends_with(" after"), "context preserved");
        }
    }

    #[test]
    fn private_key_blocks_are_redacted_as_a_whole() {
        let text = "key:\n-----BEGIN OPENSSH PRIVATE KEY-----\nAAAAbbbbCCCC\nddddEEEE\n-----END OPENSSH PRIVATE KEY-----\ndone";
        let redacted = redact_text(text);
        assert!(!redacted.contains("AAAAbbbbCCCC"));
        assert!(!redacted.contains("BEGIN OPENSSH"));
        assert_eq!(redacted, format!("key:\n{REDACTED}\ndone"));
    }

    #[test]
    fn bearer_headers_and_assignments_are_redacted() {
        let text = "Authorization: Bearer abcdefghijklmnopqrstuvwxyz\nexport GITHUB_TOKEN=supersecretvalue123\n{\"api_key\": \"abcdef1234567890\"}";
        let redacted = redact_text(text);
        assert!(!redacted.contains("abcdefghijklmnopqrstuvwxyz"));
        assert!(!redacted.contains("supersecretvalue123"));
        assert!(!redacted.contains("abcdef1234567890"));
        assert!(redacted.contains(REDACTED));
    }

    #[test]
    fn ordinary_prose_and_codes_are_left_alone() {
        for text in [
            "The token bucket refills every second.",
            "fn get_token(&self) -> Option<String> { self.token.clone() }",
            "sk-learn is a Python library",
            "password reset flow is broken",
            "const API_KEY_ENV: &str = \"ANTHROPIC_API_KEY\";",
            "until `riff verify` passes: verification receipt is stale",
            "bypass: disabled_for_local_dev",
            "passed: all_unit_tests",
        ] {
            assert_eq!(redact_text(text), text, "changed: {text}");
        }
    }

    #[test]
    fn password_passwd_and_pass_assignments_are_redacted() {
        for secret_line in [
            "password=secretvalue",
            "passwd: secretvalue",
            "pass=secretvalue",
            "pass: secretvalue",
            "DB_PASS=secretvalue",
            "smtp-pass: secretvalue",
            "passphrase=mysecretphrase",
        ] {
            let redacted = redact_text(secret_line);
            assert_eq!(
                redacted, REDACTED,
                "not redacted: {secret_line} -> {redacted}"
            );
        }
    }

    #[test]
    fn values_are_redacted_recursively_but_keys_are_kept() {
        let mut value = json!({
            "messages": [
                {"text": "use sk-proj-abcdefghijklmnopqrstuvwxyz012345 here"},
                {"token": "plain"},
            ],
            "api_key": "abcdef1234567890", // gitleaks:allow -- synthetic redaction fixture
        });
        redact_value(&mut value);
        assert!(
            !value
                .to_string()
                .contains("abcdefghijklmnopqrstuvwxyz012345")
        );
        assert!(!value.to_string().contains("abcdef1234567890"));
        assert_eq!(value["api_key"], REDACTED);
    }

    #[test]
    fn state_digest_is_deterministic_and_credential_paths_are_detected() {
        let (a, len_a) = state_digest(&json!({"a": 1, "b": 2}));
        let (b, len_b) = state_digest(&json!({"b": 2, "a": 1}));
        assert_eq!((a.len(), a, len_a), (64, b, len_b));

        for path in [
            ".env",
            "config/.env.production",
            "~/.ssh/id_ed25519",
            "keys/server.pem",
            "tls.key",
            "credentials.json",
            "/home/u/.npmrc",
        ] {
            assert!(is_credential_path(path), "{path}");
        }
        for path in ["src/main.rs", "Cargo.toml", "README.md"] {
            assert!(!is_credential_path(path), "{path}");
        }
    }
}
