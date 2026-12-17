use super::*;

#[test]
fn callback_policy() {
    for url in [
        "http://example.com",
        "https://a@example.com",
        "https://127.1",
        "https://10.2.3.4",
        "https://169.254.169.254",
        "https://192.0.2.1",
        "https://198.51.100.1",
        "https://203.0.113.1",
        "https://[::1]",
        "https://[::ffff:127.0.0.1]",
        "https://[2001:db8::1]",
        "https://[fc00::1]",
    ] {
        assert!(callback(url).is_err(), "{url}");
    }
    assert!(callback("https://example.com/hook").is_ok());
}

#[test]
fn rfc4231_signature() {
    assert_eq!(
        signature(&[0x0b; 20], b"Hi There"),
        "v1,sDRMYdjbOFNcqK/OrwvxK4gdwgDJgz2nJuk3bC4yz/c="
    );
}
