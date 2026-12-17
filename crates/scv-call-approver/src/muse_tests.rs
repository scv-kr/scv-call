use super::*;

#[test]
fn site_urls() {
    assert!(is_site_url("https://muse.ai/thread/abc"));
    assert!(is_site_url("https://www.muse.ai/"));
    assert!(!is_site_url("https://muse.ai.evil.com/"));
    assert!(!is_site_url("http://muse.ai/"));
    assert!(!is_site_url("https://notmuse.ai/"));
    assert!(!is_site_url("https://evil.com\\.muse.ai/"));
    assert!(!is_site_url("https://user@muse.ai/"));
    assert!(!is_site_url("https://muse.ai:8443/"));
    assert!(!is_site_url("not a url"));
}

#[test]
fn click_script_embeds_expected_as_literal() {
    let script = click_script(2, "a\"b\n</script>");
    assert!(script.ends_with(r#"})(2, "a\"b\n</script>")"#));
}
