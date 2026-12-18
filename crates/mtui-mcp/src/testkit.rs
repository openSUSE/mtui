//! Helpers the crate's unit tests share.

/// A client value carrying an escape sequence, a newline and far more text
/// than any refusal should quote back.
pub(crate) fn hostile_text() -> String {
    format!("a\u{1b}[31mb\nFORGED {}", "y".repeat(5000))
}

/// `refusal` quotes [`hostile_text`] on one line, without the escape, and cut.
pub(crate) fn assert_cleaned_and_bounded(refusal: &str) {
    assert!(!refusal.contains('\u{1b}'), "escape kept: {refusal:?}");
    assert!(!refusal.contains('\n'), "newline kept: {refusal:?}");
    assert!(
        refusal.contains(mtui_types::sanitize::TRUNCATION_MARK),
        "not cut: {} bytes",
        refusal.len()
    );
    assert!(refusal.len() < 1000, "unbounded: {} bytes", refusal.len());
}
