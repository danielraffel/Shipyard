/// Whether `value` is a complete lowercase hexadecimal Git object ID.
pub(crate) fn is_full_object_id(value: &str) -> bool {
    matches!(value.len(), 40 | 64)
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

#[cfg(test)]
mod tests {
    use super::is_full_object_id;

    #[test]
    fn accepts_only_complete_lowercase_ids() {
        assert!(is_full_object_id(&"a".repeat(40)));
        assert!(is_full_object_id(&"b".repeat(64)));
        assert!(!is_full_object_id(&"A".repeat(40)));
        assert!(!is_full_object_id(&"g".repeat(40)));
        assert!(!is_full_object_id(&"a".repeat(39)));
    }
}
