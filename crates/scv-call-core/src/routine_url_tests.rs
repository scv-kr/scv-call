use super::*;

#[test]
fn public_ip_rejects_deprecated_six_to_four_relay_prefix() {
    assert!(!is_public_ip("192.88.99.1".parse().unwrap()));
    assert!(is_public_ip("192.88.100.1".parse().unwrap()));
}

#[test]
fn routine_url_rejects_port_zero() {
    assert!(parse_routine_url("https://8.8.8.8:0/hook").is_err());
    assert!(parse_routine_url("https://[2606:4700:4700::1111]:0/hook").is_err());
    assert_eq!(
        parse_routine_url("https://8.8.8.8:443/hook").unwrap().port,
        443
    );
}
