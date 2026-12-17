use super::format_warning;

#[test]
fn warning_escapes_control_and_bidi_characters_and_bounds_width() {
    let raw = "task t\nfake\r\x1b[31m\u{202e}rtl\u{061c}\u{2028}\u{2029}";
    let line = format_warning("cannot record activity", raw);
    assert!(!line.contains('\n'));
    assert!(!line.contains('\r'));
    assert!(!line.contains('\x1b'));
    assert!(!line.contains('\u{202e}'));
    assert!(!line.contains('\u{061c}'));
    assert!(!line.contains('\u{2028}'));
    assert!(!line.contains('\u{2029}'));
    assert!(line.contains("\\u{1b}"), "{line}");
    assert!(line.chars().count() <= 512, "{line}");

    let long = "x".repeat(1000);
    let line = format_warning("cannot record activity", &long);
    assert!(line.ends_with("..."), "{line}");
    assert!(line.chars().count() <= 512, "{line}");
}
