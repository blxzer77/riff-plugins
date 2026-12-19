use token_vault::{TokenVault, VaultError};

#[test]
fn issue_and_redeem_valid_token() {
    let vault = TokenVault::new(b"vault-secret-key".to_vec());
    let token = vault.issue("tok-1", "alice", 1_000, 2);
    assert_eq!(vault.redeem(&token, 100), Ok("alice".to_string()));
    assert_eq!(vault.redeem(&token, 999), Ok("alice".to_string()));
}

#[test]
fn rejects_clearly_expired_token() {
    let vault = TokenVault::new(b"vault-secret-key".to_vec());
    let token = vault.issue("tok-exp", "bob", 1_000, 1);
    assert_eq!(vault.redeem(&token, 2_000), Err(VaultError::Expired));
}

#[test]
fn rejects_wrong_first_byte_signature() {
    let vault = TokenVault::new(b"vault-secret-key".to_vec());
    let token = vault.issue("tok-sig", "carol", 1_000, 1);
    let (id, sig) = token.split_once('.').unwrap();
    let mut chars: Vec<char> = sig.chars().collect();
    chars[0] = if chars[0] == '0' { '1' } else { '0' };
    let forged = format!("{id}.{}", chars.into_iter().collect::<String>());
    assert_eq!(vault.redeem(&forged, 100), Err(VaultError::InvalidSignature));
}

#[test]
fn sequential_revoke_blocks_redeem() {
    let vault = TokenVault::new(b"vault-secret-key".to_vec());
    let token = vault.issue("tok-rev", "dave", 1_000, 5);
    assert_eq!(vault.redeem(&token, 100), Ok("dave".to_string()));
    assert!(vault.revoke("tok-rev"));
    assert_eq!(vault.redeem(&token, 101), Err(VaultError::Revoked));
}

#[test]
fn enforces_max_uses_sequentially() {
    let vault = TokenVault::new(b"vault-secret-key".to_vec());
    let token = vault.issue("tok-lim", "eve", 1_000, 2);
    assert_eq!(vault.redeem(&token, 100), Ok("eve".to_string()));
    assert_eq!(vault.redeem(&token, 101), Ok("eve".to_string()));
    assert_eq!(vault.redeem(&token, 102), Err(VaultError::LimitExceeded));
}

#[test]
fn rejects_malformed_and_unknown_tokens() {
    let vault = TokenVault::new(b"vault-secret-key".to_vec());
    assert_eq!(vault.redeem("no-dot-here", 100), Err(VaultError::MalformedToken));
    assert_eq!(vault.redeem(".abcdef", 100), Err(VaultError::MalformedToken));
    assert_eq!(vault.redeem("missing.0123456789abcdef", 100), Err(VaultError::NotFound));
}
