//! Field decoding from raw `INSTANCE_DUMP` bytes using class hierarchy.
//!
//! [`decode_fields`] converts [`RawInstance`] bytes into [`FieldInfo`] values
//! by walking the super-class chain via [`HprofAccessor`] and interpreting
//! each field's bytes according to its declared type.

use std::io::Cursor;

use byteorder::{BigEndian, ReadBytesExt};
use hprof_parser::{
    IdSize, PRIM_TYPE_BOOLEAN, PRIM_TYPE_BYTE, PRIM_TYPE_CHAR, PRIM_TYPE_DOUBLE, PRIM_TYPE_FLOAT,
    PRIM_TYPE_INT, PRIM_TYPE_LONG, PRIM_TYPE_OBJECT_REF, PRIM_TYPE_SHORT, RawInstance, read_id,
};

use crate::engine::{FieldInfo, FieldValue};
use crate::hprof_accessor::HprofAccessor;

/// Decodes instance field bytes into a list of [`FieldInfo`] values.
///
/// Field order matches the HotSpot `INSTANCE_DUMP` byte layout:
/// subclass (leaf) fields first, superclass fields last.
/// A field whose declared type is not a recognized HPROF type code halts
/// decoding and reports a `RuntimeWarning::LostInstanceFields` via
/// [`HprofAccessor::report_lost_instance_fields`] (this field and every
/// field after it in the layout are dropped). Truncated data (a known type
/// running out of bytes) also halts decoding, but stays silent — this is
/// the pre-existing behavior.
///
/// Field names are resolved via [`HprofAccessor::field_name`],
/// backed by data preloaded during first-pass indexing.
///
/// Returns an empty `Vec` if the data is truncated or class info
/// is missing.
pub fn decode_fields(raw: &RawInstance, accessor: &dyn HprofAccessor) -> Vec<FieldInfo> {
    let mut ordered_defs: Vec<(u64, u8)> = Vec::new();
    collect_fields(raw.class_object_id, accessor, &mut ordered_defs);

    let id_size = accessor.id_size();
    let mut cursor = Cursor::new(raw.data.as_slice());
    let mut fields = Vec::with_capacity(ordered_defs.len());

    for (name_string_id, field_type) in ordered_defs {
        let name = accessor
            .field_name(name_string_id)
            .map(|s| s.to_string())
            .unwrap_or_else(|| format!("<field:{name_string_id}>"));

        match read_field_value(&mut cursor, field_type, id_size) {
            FieldRead::Value(value) => fields.push(FieldInfo { name, value }),
            FieldRead::UnknownType => {
                accessor.report_lost_instance_fields(raw.class_object_id, field_type);
                break;
            }
            FieldRead::Truncated => break,
        }
    }

    fields
}

/// Collects `(name_string_id, field_type)` pairs from the full class
/// hierarchy, leaf class first.
///
/// Uses an iterative walk with a visited set to guard against multi-node
/// cycles in corrupted heap metadata (e.g. A → B → A).
fn collect_fields(class_id: u64, accessor: &dyn HprofAccessor, out: &mut Vec<(u64, u8)>) {
    use std::collections::HashSet;

    let mut chain: Vec<u64> = Vec::new();
    let mut visited: HashSet<u64> = HashSet::new();
    let mut current = class_id;
    loop {
        if !visited.insert(current) {
            break;
        }
        let Some(info) = accessor.class_dump(current) else {
            break;
        };
        chain.push(current);
        let super_id = info.super_class_id;
        if super_id == 0 {
            break;
        }
        current = super_id;
    }

    for &cid in chain.iter() {
        if let Some(info) = accessor.class_dump(cid) {
            for field in &info.instance_fields {
                out.push((field.name_string_id, field.field_type));
            }
        }
    }
}

/// Outcome of decoding a single field's bytes.
enum FieldRead {
    /// Successfully decoded value.
    Value(FieldValue),
    /// A known type whose bytes ran out mid-field (truncated instance data).
    Truncated,
    /// The declared type code is not a recognized HPROF field type.
    UnknownType,
}

fn read_field_value(cursor: &mut Cursor<&[u8]>, type_code: u8, id_size: IdSize) -> FieldRead {
    use FieldRead::{Truncated, UnknownType, Value};

    // Maps an io read result to Value/Truncated, folding the repetitive `.ok()`.
    macro_rules! val {
        ($e:expr) => {
            match $e {
                Ok(v) => Value(v),
                Err(_) => Truncated,
            }
        };
    }

    match type_code {
        PRIM_TYPE_OBJECT_REF => match read_id(cursor, id_size) {
            Ok(0) => Value(FieldValue::Null),
            Ok(id) => Value(FieldValue::ObjectRef {
                id,
                class_name: String::new(),
                entry_count: None,
                inline_value: None,
            }),
            Err(_) => Truncated,
        },
        PRIM_TYPE_BOOLEAN => val!(cursor.read_u8().map(|b| FieldValue::Bool(b != 0))),
        PRIM_TYPE_CHAR => val!(cursor.read_u16::<BigEndian>().map(|code| {
            FieldValue::Char(char::from_u32(code as u32).unwrap_or(char::REPLACEMENT_CHARACTER))
        })),
        PRIM_TYPE_FLOAT => val!(cursor.read_f32::<BigEndian>().map(FieldValue::Float)),
        PRIM_TYPE_DOUBLE => val!(cursor.read_f64::<BigEndian>().map(FieldValue::Double)),
        PRIM_TYPE_BYTE => val!(cursor.read_i8().map(FieldValue::Byte)),
        PRIM_TYPE_SHORT => val!(cursor.read_i16::<BigEndian>().map(FieldValue::Short)),
        PRIM_TYPE_INT => val!(cursor.read_i32::<BigEndian>().map(FieldValue::Int)),
        PRIM_TYPE_LONG => val!(cursor.read_i64::<BigEndian>().map(FieldValue::Long)),
        _ => UnknownType,
    }
}

#[cfg(test)]
mod tests {
    use hprof_parser::{ClassDumpInfo, FieldDef, HprofStringRef, PreciseIndex};

    use super::*;

    struct TestAccessor {
        index: PreciseIndex,
    }

    impl HprofAccessor for TestAccessor {
        fn class_name(&self, class_object_id: u64) -> Option<&str> {
            self.index
                .class_names_by_id
                .get(&class_object_id)
                .map(|s| s.as_str())
        }
        fn field_name(&self, name_string_id: u64) -> Option<&str> {
            self.index
                .field_names
                .get(&name_string_id)
                .map(|s| s.as_str())
        }
        fn class_dump(&self, class_object_id: u64) -> Option<&hprof_parser::ClassDumpInfo> {
            self.index.class_dumps.get(&class_object_id)
        }
        fn class_by_serial(&self, class_serial: u32) -> Option<&hprof_parser::ClassDef> {
            self.index.classes.get(&class_serial)
        }
        fn id_size(&self) -> IdSize {
            IdSize::Eight
        }
        fn read_instance(&self, _: u64) -> Option<RawInstance> {
            None
        }
        fn find_object_array(&self, _: u64) -> Option<(u64, Vec<u64>)> {
            None
        }
        fn find_object_array_meta(&self, _: u64) -> Option<hprof_parser::ObjectArrayMeta> {
            None
        }
        fn read_object_array_element(
            &self,
            _meta: &hprof_parser::ObjectArrayMeta,
            _index: u32,
        ) -> Option<u64> {
            None
        }
        fn find_prim_array(&self, _: u64) -> Option<(u8, Vec<u8>)> {
            None
        }
        fn batch_find_instances(&self, _: &[u64]) -> hprof_parser::BatchResult {
            hprof_parser::BatchResult {
                instances: rustc_hash::FxHashMap::default(),
                offsets: rustc_hash::FxHashMap::default(),
            }
        }
        fn contains_offset(&self, _: &u64) -> bool {
            false
        }
        fn insert_offset_batch(&self, _: &rustc_hash::FxHashMap<u64, u64>) {}
        fn offset_capacity(&self) -> usize {
            self.index.offset_capacity()
        }
        fn thread_count(&self) -> usize {
            0
        }
        fn threads_iter(
            &self,
        ) -> Box<dyn Iterator<Item = (&u32, &hprof_parser::HprofThread)> + '_> {
            Box::new(std::iter::empty())
        }
        fn thread_by_serial(&self, _: u32) -> Option<&hprof_parser::HprofThread> {
            None
        }
        fn thread_object_id(&self, _: u32) -> Option<u64> {
            None
        }
        fn stack_trace_frame_ids(&self, _: u32) -> Option<&[u64]> {
            None
        }
        fn stack_frame(&self, _: u64) -> Option<&hprof_parser::StackFrame> {
            None
        }
        fn has_java_frame_roots(&self, _: u64) -> bool {
            false
        }
        fn java_frame_roots(&self, _: u64) -> Option<&[u64]> {
            None
        }
        fn resolve_hprof_string(&self, _: u64) -> Option<String> {
            None
        }
        fn index_memory_size(&self) -> usize {
            0
        }
    }

    fn make_accessor(
        class_id: u64,
        super_id: u64,
        fields: &[(u64, u8)],
        strings: &[(u64, &str)],
    ) -> TestAccessor {
        let mut index = PreciseIndex::new();
        index.class_dumps.insert(
            class_id,
            ClassDumpInfo {
                class_object_id: class_id,
                super_class_id: super_id,
                instance_size: 0,
                static_fields: vec![],
                instance_fields: fields
                    .iter()
                    .map(|&(name_id, ft)| FieldDef {
                        name_string_id: name_id,
                        field_type: ft,
                    })
                    .collect(),
                partial: false,
            },
        );
        let mut buf = Vec::new();
        for &(id, val) in strings {
            let offset = buf.len() as u64;
            buf.extend_from_slice(val.as_bytes());
            index.strings.insert(
                id,
                HprofStringRef {
                    id,
                    offset,
                    len: val.len() as u32,
                },
            );
        }
        for &(name_id, _) in fields {
            if let Some(sref) = index.strings.get(&name_id) {
                index.field_names.insert(name_id, sref.resolve(&buf));
            }
        }
        TestAccessor { index }
    }

    #[test]
    fn decode_fields_prefers_preloaded_field_name_cache() {
        let mut acc = make_accessor(100, 0, &[(1, 10)], &[(1, "from_strings")]);
        acc.index
            .field_names
            .insert(1, "from_field_names_cache".to_string());
        let raw = RawInstance {
            class_object_id: 100,
            data: 5i32.to_be_bytes().to_vec(),
        };

        let fields = decode_fields(&raw, &acc);

        assert_eq!(fields.len(), 1);
        assert_eq!(fields[0].name, "from_field_names_cache");
        assert_eq!(fields[0].value, FieldValue::Int(5));
    }

    #[test]
    fn decode_fields_missing_cache_entry_uses_placeholder_without_string_fallback() {
        let mut acc = make_accessor(100, 0, &[(1, 10)], &[(1, "from_strings")]);
        acc.index.field_names.clear();
        let raw = RawInstance {
            class_object_id: 100,
            data: 9i32.to_be_bytes().to_vec(),
        };

        let fields = decode_fields(&raw, &acc);

        assert_eq!(fields.len(), 1);
        assert_eq!(fields[0].name, "<field:1>");
        assert_eq!(fields[0].value, FieldValue::Int(9));
    }

    #[test]
    fn decode_fields_int_field_returns_field_info() {
        let acc = make_accessor(100, 0, &[(1, 10)], &[(1, "count")]);
        let raw = RawInstance {
            class_object_id: 100,
            data: 42i32.to_be_bytes().to_vec(),
        };
        let fields = decode_fields(&raw, &acc);
        assert_eq!(fields.len(), 1);
        assert_eq!(fields[0].name, "count");
        assert_eq!(fields[0].value, FieldValue::Int(42));
    }

    #[test]
    fn decode_fields_inherited_field_leaf_first_order() {
        let mut index = PreciseIndex::new();
        index.class_dumps.insert(
            50,
            ClassDumpInfo {
                class_object_id: 50,
                super_class_id: 0,
                instance_size: 0,
                static_fields: vec![],
                instance_fields: vec![FieldDef {
                    name_string_id: 1,
                    field_type: 10,
                }],
                partial: false,
            },
        );
        index.class_dumps.insert(
            100,
            ClassDumpInfo {
                class_object_id: 100,
                super_class_id: 50,
                instance_size: 0,
                static_fields: vec![],
                instance_fields: vec![FieldDef {
                    name_string_id: 2,
                    field_type: 10,
                }],
                partial: false,
            },
        );
        index.field_names.insert(1, "x".to_string());
        index.field_names.insert(2, "y".to_string());
        let acc = TestAccessor { index };

        let mut data = Vec::new();
        data.extend_from_slice(&3i32.to_be_bytes());
        data.extend_from_slice(&7i32.to_be_bytes());
        let raw = RawInstance {
            class_object_id: 100,
            data,
        };
        let fields = decode_fields(&raw, &acc);
        assert_eq!(fields.len(), 2);
        assert_eq!(fields[0].name, "y");
        assert_eq!(fields[0].value, FieldValue::Int(3));
        assert_eq!(fields[1].name, "x");
        assert_eq!(fields[1].value, FieldValue::Int(7));
    }

    #[test]
    fn decode_fields_object_ref_non_null_returns_object_ref() {
        let acc = make_accessor(100, 0, &[(1, 2)], &[(1, "ref")]);
        let id: u64 = 0xDEAD;
        let raw = RawInstance {
            class_object_id: 100,
            data: id.to_be_bytes().to_vec(),
        };
        let fields = decode_fields(&raw, &acc);
        assert_eq!(
            fields[0].value,
            FieldValue::ObjectRef {
                id: 0xDEAD,
                class_name: String::new(),
                entry_count: None,
                inline_value: None,
            }
        );
    }

    #[test]
    fn decode_fields_object_ref_zero_returns_null() {
        let acc = make_accessor(100, 0, &[(1, 2)], &[(1, "ref")]);
        let raw = RawInstance {
            class_object_id: 100,
            data: 0u64.to_be_bytes().to_vec(),
        };
        let fields = decode_fields(&raw, &acc);
        assert_eq!(fields[0].value, FieldValue::Null);
    }

    #[test]
    fn decode_fields_bool_true_returns_bool_true() {
        let acc = make_accessor(100, 0, &[(1, 4)], &[(1, "flag")]);
        let raw = RawInstance {
            class_object_id: 100,
            data: vec![1u8],
        };
        let fields = decode_fields(&raw, &acc);
        assert_eq!(fields[0].value, FieldValue::Bool(true));
    }

    #[test]
    fn decode_fields_long_field_returns_long_value() {
        let acc = make_accessor(100, 0, &[(1, 11)], &[(1, "timestamp")]);
        let val: i64 = i64::MAX;
        let raw = RawInstance {
            class_object_id: 100,
            data: val.to_be_bytes().to_vec(),
        };
        let fields = decode_fields(&raw, &acc);
        assert_eq!(fields[0].value, FieldValue::Long(i64::MAX));
    }

    #[test]
    fn decode_fields_truncated_data_returns_empty() {
        let acc = make_accessor(100, 0, &[(1, 10)], &[(1, "x")]);
        let raw = RawInstance {
            class_object_id: 100,
            data: vec![0u8, 1],
        };
        let fields = decode_fields(&raw, &acc);
        assert!(fields.is_empty());
    }

    #[test]
    fn decode_fields_unknown_type_keeps_prior_fields_and_stops() {
        // Layout leaf-first: [int "a"=1] (known), [type 42 "b"=2] (unknown),
        // [int "c"=3] (known).
        let acc = make_accessor(
            100,
            0,
            &[(1, 10), (2, 42), (3, 10)],
            &[(1, "a"), (2, "b"), (3, "c")],
        );
        let mut data = Vec::new();
        data.extend_from_slice(&5i32.to_be_bytes()); // a
        data.extend_from_slice(&9i32.to_be_bytes()); // never read: decoding stops on "b"
        let raw = RawInstance {
            class_object_id: 100,
            data,
        };

        let fields = decode_fields(&raw, &acc);

        // Only the field before the unknown type is kept; "b" and "c" are lost.
        assert_eq!(fields.len(), 1);
        assert_eq!(fields[0].name, "a");
        assert_eq!(fields[0].value, FieldValue::Int(5));
    }
}
