//! Helpers for extracting values from decoded field lists.

use crate::engine::{FieldInfo, FieldValue};

/// Returns the value of the first field matching `name`,
/// or `None` if no such field exists.
pub(crate) fn field_value(fields: &[FieldInfo], name: &str) -> Option<FieldValue> {
    fields
        .iter()
        .find(|f| f.name == name)
        .map(|f| f.value.clone())
}

/// Extracts an object reference ID from the named field.
///
/// Returns `Some(id)` if the field exists and is
/// `ObjectRef`, otherwise `None`.
pub(crate) fn extract_obj_ref_id(fields: &[FieldInfo], name: &str) -> Option<u64> {
    match field_value(fields, name) {
        Some(FieldValue::ObjectRef { id, .. }) => Some(id),
        _ => None,
    }
}

/// Extracts an `i32` from the named field.
///
/// Returns `None` if the field is missing or not `Int`.
pub(crate) fn extract_int(fields: &[FieldInfo], name: &str) -> Option<i32> {
    match field_value(fields, name) {
        Some(FieldValue::Int(v)) => Some(v),
        _ => None,
    }
}

/// Searches for a collection size field using the
/// standard Java collection field names.
///
/// Tries `size`, then `elementCount`, then `count`.
/// Supports both `Int` and `Long` field values.
/// Returns `None` if no matching numeric field is found.
/// Negative values are clamped to 0.
pub(crate) fn find_collection_size(fields: &[FieldInfo]) -> Option<u64> {
    for name in ["size", "elementCount", "count"] {
        match field_value(fields, name) {
            Some(FieldValue::Int(v)) => return Some(v.max(0) as u64),
            Some(FieldValue::Long(v)) => return Some(v.max(0) as u64),
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_collection_size_prefers_size() {
        let fields = vec![
            FieldInfo {
                name: "size".to_string(),
                value: FieldValue::Int(10),
            },
            FieldInfo {
                name: "elementCount".to_string(),
                value: FieldValue::Int(20),
            },
        ];
        assert_eq!(find_collection_size(&fields), Some(10));
    }

    #[test]
    fn find_collection_size_falls_back_to_element_count() {
        let fields = vec![FieldInfo {
            name: "elementCount".to_string(),
            value: FieldValue::Int(5),
        }];
        assert_eq!(find_collection_size(&fields), Some(5));
    }

    #[test]
    fn find_collection_size_falls_back_to_count() {
        let fields = vec![FieldInfo {
            name: "count".to_string(),
            value: FieldValue::Int(3),
        }];
        assert_eq!(find_collection_size(&fields), Some(3));
    }

    #[test]
    fn find_collection_size_returns_none_if_missing() {
        let fields = vec![FieldInfo {
            name: "data".to_string(),
            value: FieldValue::Int(1),
        }];
        assert!(find_collection_size(&fields).is_none());
    }

    #[test]
    fn find_collection_size_clamps_negative() {
        let fields = vec![FieldInfo {
            name: "size".to_string(),
            value: FieldValue::Int(-5),
        }];
        assert_eq!(find_collection_size(&fields), Some(0));
    }

    #[test]
    fn find_collection_size_supports_long() {
        let fields = vec![FieldInfo {
            name: "count".to_string(),
            value: FieldValue::Long(9),
        }];
        assert_eq!(find_collection_size(&fields), Some(9));
    }

    #[test]
    fn find_collection_size_clamps_negative_long() {
        let fields = vec![FieldInfo {
            name: "size".to_string(),
            value: FieldValue::Long(-2),
        }];
        assert_eq!(find_collection_size(&fields), Some(0));
    }

    fn sample_fields() -> Vec<FieldInfo> {
        vec![
            FieldInfo {
                name: "size".to_string(),
                value: FieldValue::Int(42),
            },
            FieldInfo {
                name: "next".to_string(),
                value: FieldValue::ObjectRef {
                    id: 0x100,
                    class_name: String::new(),
                    entry_count: None,
                    inline_value: None,
                },
            },
            FieldInfo {
                name: "key".to_string(),
                value: FieldValue::Null,
            },
        ]
    }

    #[test]
    fn field_value_returns_matching_field() {
        let fields = sample_fields();
        let v = field_value(&fields, "size");
        assert_eq!(v, Some(FieldValue::Int(42)));
    }

    #[test]
    fn field_value_returns_none_for_missing() {
        let fields = sample_fields();
        assert!(field_value(&fields, "nonexistent").is_none());
    }

    #[test]
    fn extract_obj_ref_id_returns_id() {
        let fields = sample_fields();
        assert_eq!(extract_obj_ref_id(&fields, "next"), Some(0x100));
    }

    #[test]
    fn extract_obj_ref_id_returns_none_for_missing() {
        let fields = sample_fields();
        assert!(extract_obj_ref_id(&fields, "missing").is_none());
    }

    #[test]
    fn extract_obj_ref_id_returns_none_for_non_ref() {
        let fields = sample_fields();
        assert!(extract_obj_ref_id(&fields, "size").is_none());
    }

    #[test]
    fn extract_int_returns_value() {
        let fields = sample_fields();
        assert_eq!(extract_int(&fields, "size"), Some(42));
    }

    #[test]
    fn extract_int_returns_none_for_ref() {
        let fields = sample_fields();
        assert!(extract_int(&fields, "next").is_none());
    }
}
