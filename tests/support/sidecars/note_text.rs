// Shared Unicode scalar truncation for the notes fixtures, in a separate file so acceptance tests can compile and verify it directly.
// @author kongweiguang

const MAX_NOTE_TEXT: usize = 32_000;

/// Truncate by Unicode scalars rather than UTF-16 code units, avoiding cutting surrogate pairs into lone surrogates;
/// The fixture matches the host protocol limit, and over-long content only affects this instance's draft.
fn note_text(value: Option<&str>) -> String {
    let Some(value) = value else {
        return String::new();
    };
    let mut result = String::new();
    for character in value.chars().take(MAX_NOTE_TEXT) {
        result.push(character);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Boundary input must keep complete supplementary-plane characters; over-long input is truncated to 32000 scalars.
    #[test]
    fn truncates_at_unicode_scalar_boundary() {
        let exact = format!("{}🙂", "😀".repeat(MAX_NOTE_TEXT - 1));
        let over = format!("{}猫🙂", "😀".repeat(MAX_NOTE_TEXT - 1));
        assert_eq!(note_text(None), "");
        assert_eq!(note_text(Some(&exact)), exact);
        let truncated = note_text(Some(&over));
        assert_eq!(truncated.chars().count(), MAX_NOTE_TEXT);
        assert_eq!(truncated.chars().last(), Some('猫'));
        assert!(truncated.chars().all(|character| character.len_utf8() <= 4));
    }
}