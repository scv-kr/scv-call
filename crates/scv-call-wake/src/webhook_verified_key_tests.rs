use super::*;

#[test]
fn verification_cache_hash_includes_the_field_separator() {
    let expected = Sha256::digest(b"fixture-id\0fixture-key");
    assert_eq!(
        verified_key("fixture-id", "fixture-key"),
        format!("{expected:x}")
    );
}
