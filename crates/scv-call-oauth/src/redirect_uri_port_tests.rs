use super::is_valid_redirect_uri;

#[test]
fn redirect_uri_rejects_port_zero() {
    assert!(!is_valid_redirect_uri("https://example.com:0/callback"));
    assert!(!is_valid_redirect_uri("http://localhost:0/callback"));
    assert!(!is_valid_redirect_uri("http://127.0.0.1:0/callback"));
    assert!(!is_valid_redirect_uri("http://[::1]:0/callback"));
    assert!(!is_valid_redirect_uri("https://example.com:00/callback"));
    assert!(is_valid_redirect_uri("https://example.com:443/callback"));
    assert!(is_valid_redirect_uri("http://localhost:1/callback"));
    assert!(is_valid_redirect_uri("http://[::1]:65535/callback"));
}
