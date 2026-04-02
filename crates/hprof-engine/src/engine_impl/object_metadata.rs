//! Object metadata resolution: class name, entry count,
//! inline value for object references.
//!
//! Centralises the instance -> Object[] -> prim[] fallback
//! chain used by both `Engine::enrich_object_ref_parts`
//! and `pagination::id_to_field_value`.

use hprof_parser::{
    IdSize, PRIM_TYPE_BOOLEAN, PRIM_TYPE_BYTE,
    PRIM_TYPE_CHAR, PRIM_TYPE_DOUBLE, PRIM_TYPE_FLOAT,
    PRIM_TYPE_INT, PRIM_TYPE_LONG, PRIM_TYPE_OBJECT_REF,
    PRIM_TYPE_SHORT, RawInstance,
};

use crate::hprof_accessor::HprofAccessor;

use crate::engine::FieldValue;
use crate::field_utils::{
    extract_obj_ref_id, field_value, find_collection_size,
};

/// Resolved metadata for an object reference.
pub(crate) struct ObjectMetadata {
    pub class_name: String,
    pub entry_count: Option<u64>,
    pub inline_value: Option<String>,
}

/// Returns the entry count for known collection types,
/// or `None` for plain objects.
///
/// Detects collection type by matching the short class
/// name (after last `.`) against
/// [`super::COLLECTION_CLASS_SUFFIXES`]. Then searches the
/// immediate class hierarchy for an `Int` or `Long` field
/// named `size`, `elementCount`, or `count`.
pub(crate) fn collection_entry_count(
    raw: &RawInstance,
    accessor: &dyn HprofAccessor,
) -> Option<u64> {
    let class_name = accessor.class_name(raw.class_object_id)?;
    let short_name = class_name.rsplit('.').next().unwrap_or(class_name);
    if !super::COLLECTION_CLASS_SUFFIXES
        .iter()
        .any(|&s| short_name.eq_ignore_ascii_case(s))
    {
        return None;
    }

    let fields = crate::resolver::decode_fields(raw, accessor);
    find_collection_size(&fields)
}

/// Returns the byte size of a field given its type code.
pub(crate) fn field_byte_size(type_code: u8, id_size: IdSize) -> usize {
    match type_code {
        PRIM_TYPE_OBJECT_REF => id_size.as_usize(),
        PRIM_TYPE_BOOLEAN | PRIM_TYPE_BYTE => 1,
        PRIM_TYPE_CHAR | PRIM_TYPE_SHORT => 2,
        PRIM_TYPE_FLOAT | PRIM_TYPE_INT => 4,
        PRIM_TYPE_DOUBLE | PRIM_TYPE_LONG => 8,
        _ => 0,
    }
}

/// Returns a human-readable type name for a primitive
/// array element type code.
pub(crate) fn prim_array_type_name(elem_type: u8) -> &'static str {
    match elem_type {
        PRIM_TYPE_BOOLEAN => "boolean",
        PRIM_TYPE_CHAR => "char",
        PRIM_TYPE_FLOAT => "float",
        PRIM_TYPE_DOUBLE => "double",
        PRIM_TYPE_BYTE => "byte",
        PRIM_TYPE_SHORT => "short",
        PRIM_TYPE_INT => "int",
        PRIM_TYPE_LONG => "long",
        _ => "unknown",
    }
}

/// Resolves an inline display value for wrapper types
/// (`String`, `Integer`, `Boolean`, ...).
///
/// Returns `Some("\"text\"")` for strings,
/// `Some("42")` for boxed primitives, `None` for other
/// classes.
pub(crate) fn resolve_inline_value(
    class_name: &str,
    accessor: &dyn HprofAccessor,
    object_id: u64,
) -> Option<String> {
    if class_name == "java.lang.String" {
        let raw = accessor.read_instance(object_id)?;
        let fields =
            crate::resolver::decode_fields(&raw, accessor);
        let value_id =
            extract_obj_ref_id(&fields, "value")
                .filter(|id| *id != 0)?;
        let (elem_type, bytes) =
            accessor.find_prim_array(value_id)?;
        let s = decode_prim_array_as_string(
            elem_type, &bytes,
        );
        return Some(format!(
            "\"{}\"",
            truncate_inline(s)
        ));
    }
    if !matches!(
        class_name,
        "java.lang.Boolean"
            | "java.lang.Byte"
            | "java.lang.Short"
            | "java.lang.Integer"
            | "java.lang.Long"
            | "java.lang.Float"
            | "java.lang.Double"
            | "java.lang.Character"
    ) {
        return None;
    }
    let raw = accessor.read_instance(object_id)?;
    let fields =
        crate::resolver::decode_fields(&raw, accessor);
    field_value(&fields, "value").map(|v| match &v {
        FieldValue::Bool(b) => b.to_string(),
        FieldValue::Char(c) => format!("'{c}'"),
        FieldValue::Byte(n) => n.to_string(),
        FieldValue::Short(n) => n.to_string(),
        FieldValue::Int(n) => n.to_string(),
        FieldValue::Long(n) => n.to_string(),
        FieldValue::Float(n) => format!("{n}"),
        FieldValue::Double(n) => format!("{n}"),
        _ => "?".to_string(),
    })
}

/// Truncates a string for inline display (max 80 chars).
pub(crate) fn truncate_inline(s: String) -> String {
    if s.chars().count() <= 80 {
        s
    } else {
        let end = s.char_indices().nth(78).map(|(i, _)| i).unwrap_or(s.len());
        format!("{}..", &s[..end])
    }
}

/// Decodes a flat primitive array as a Java String.
///
/// - `elem_type == 5` (char, UTF-16BE): interprets bytes
///   as big-endian `u16` pairs, converts each to `char`
///   via `char::from_u32`, uses replacement char
///   `\u{FFFD}` on invalid code units.
/// - `elem_type == 8` (byte, Latin-1): interprets each
///   byte as an ISO-8859-1 character.
/// - Any other type: returns a non-fatal placeholder.
pub(crate) fn decode_prim_array_as_string(elem_type: u8, bytes: &[u8]) -> String {
    match elem_type {
        5 => {
            let units: Vec<u16> = bytes
                .chunks_exact(2)
                .map(|c| u16::from_be_bytes([c[0], c[1]]))
                .collect();
            String::from_utf16_lossy(&units).to_string()
        }
        8 => bytes.iter().map(|&b| b as char).collect(),
        _ => {
            format!("<prim_array type={elem_type}>")
        }
    }
}

/// Resolves display metadata for any object ID.
///
/// Tries, in order:
/// 1. Instance -> class name + entry count + inline value
/// 2. Object array -> `Object[]` + element count
/// 3. Primitive array -> `type[]` + element count
/// 4. Fallback -> `Object` with no extra info
pub(crate) fn resolve_object_metadata(
    accessor: &dyn HprofAccessor,
    object_id: u64,
) -> ObjectMetadata {
    // 1. Instance
    if let Some(raw) = accessor.read_instance(object_id) {
        let class_name = accessor
            .class_name(raw.class_object_id)
            .map(|s| s.to_string())
            .unwrap_or_else(|| "Object".to_string());
        let entry_count =
            collection_entry_count(&raw, accessor);
        let inline_value = resolve_inline_value(
            &class_name, accessor, object_id,
        );
        return ObjectMetadata {
            class_name,
            entry_count,
            inline_value,
        };
    }
    // 2. Object array
    if let Some(meta) =
        accessor.find_object_array_meta(object_id)
    {
        return ObjectMetadata {
            class_name: "Object[]".to_string(),
            entry_count: Some(meta.num_elements as u64),
            inline_value: None,
        };
    }
    // 3. Primitive array
    if let Some((etype, bytes)) =
        accessor.find_prim_array(object_id)
    {
        let type_name = prim_array_type_name(etype);
        let esz =
            field_byte_size(etype, accessor.id_size());
        let cnt =
            if esz > 0 { bytes.len() / esz } else { 0 };
        return ObjectMetadata {
            class_name: format!("{type_name}[]"),
            entry_count: Some(cnt as u64),
            inline_value: None,
        };
    }
    // 4. Fallback
    ObjectMetadata {
        class_name: "Object".to_string(),
        entry_count: None,
        inline_value: None,
    }
}
