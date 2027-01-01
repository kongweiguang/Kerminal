//! Unit tests for end-to-end encrypted envelopes, key derivation, and recovery codes.
//!
//! @author kongweiguang

use super::*;

fn fast_params() -> KdfParameters {
    KdfParameters {
        memory_kib: MIN_ARGON2_MEMORY_KIB,
        iterations: 1,
        parallelism: 1,
    }
}

#[test]
fn envelope_roundtrip_and_wrong_passphrase_rejected() {
    let mut raw_key = [0_u8; 32];
    raw_key[0] = 42;
    let dek = WrappedVaultDek {
        key_id: "workspace-default".to_owned(),
        created_at: "2026-11-30T00:00:00Z".to_owned(),
        master_key: Zeroizing::new(BASE64.encode(raw_key)),
    };
    let (envelope, keys) =
        create_key_envelope("correct-passphrase-123", &dek, fast_params()).expect("create");
    let (opened, opened_keys) =
        open_key_envelope("correct-passphrase-123", &envelope).expect("open");
    assert_eq!(opened.key_id, dek.key_id);
    assert_eq!(opened.master_key.as_str(), dek.master_key.as_str());

    let frame = encrypt_payload(&keys, b"manifest:v1", b"hello sync").expect("encrypt");
    let decrypted = decrypt_payload(&opened_keys, b"manifest:v1", &frame).expect("decrypt");
    assert_eq!(decrypted, b"hello sync");

    // Mismatched AAD binding must be rejected.
    assert!(decrypt_payload(&opened_keys, b"blob:other", &frame).is_err());
    // Wrong passphrases must be rejected.
    assert!(open_key_envelope("wrong-passphrase-999", &envelope).is_err());

    // Atomic envelope rewrap (passphrase change): the old passphrase is invalidated immediately, and the payload key decrypted with the new passphrase decrypts existing ciphertext frames seamlessly.
    let rewrapped = rewrap_key_envelope(
        "new-strong-passphrase-456",
        &opened,
        &opened_keys,
        fast_params(),
    )
    .expect("rewrap");
    assert!(open_key_envelope("correct-passphrase-123", &rewrapped).is_err());
    let (reopened_dek, reopened_keys) =
        open_key_envelope("new-strong-passphrase-456", &rewrapped).expect("reopen");
    assert_eq!(reopened_dek.master_key.as_str(), dek.master_key.as_str());
    let decrypted_after_rotate =
        decrypt_payload(&reopened_keys, b"manifest:v1", &frame).expect("decrypt after rotate");
    assert_eq!(decrypted_after_rotate, b"hello sync");
}

#[test]
fn recovery_code_has_expected_structure_and_entropy() {
    let a = generate_recovery_code().expect("code a");
    let b = generate_recovery_code().expect("code b");
    assert_ne!(a.as_str(), b.as_str());
    assert!(a.starts_with("KRM1-"));
    assert_eq!(a.len(), 34); // KRM1 + 6 * (-XXXX)
    assert!(!a.contains('I') && !a.contains('L') && !a.contains('O') && !a.contains('U'));
}
