use super::filter_response_headers;
use reqwest::header::{HeaderMap, HeaderValue};

#[test]
fn forwarded_oauth_and_presence_response_headers_keep_their_values() {
    let policy = [
        ("cache-control", "no-store"),
        ("pragma", "no-cache"),
        ("content-security-policy", "frame-ancestors 'none'"),
        ("x-frame-options", "DENY"),
        ("referrer-policy", "no-referrer"),
        ("x-content-type-options", "nosniff"),
    ];
    let mut local = HeaderMap::new();
    for (name, value) in policy {
        local.insert(name, HeaderValue::from_static(value));
    }
    let forwarded = filter_response_headers(&local);
    for (name, value) in policy {
        assert_eq!(
            forwarded.get(name).map(String::as_str),
            Some(value),
            "{name}"
        );
    }
}
