//! Differential harness: proves the heap sub-record decoders agree.
//!
//! `HeapSubRecordIter` (the reference decoder) and
//! `scan_segment_for_objects` (the targeted scanner) must
//! see the same objects at the same byte offsets for any
//! input — valid, truncated, or corrupt. Any divergence is
//! a byte-consumption bug in one of them (PAR-02, PAR-03).

#![cfg(test)]

use std::collections::HashSet;

use crate::format::IdSize;
use crate::heap_reader::{HeapSubRecord, HeapSubRecordIter};
use crate::indexer::first_pass::offset_lookup::scan_segment_for_objects;

/// Every object ID the corpus builders emit as a record
/// identity. Kept explicit (not a numeric range) so a
/// future corpus ID cannot silently fall outside the
/// differential comparison and shrink coverage on both
/// sides at once.
const CORPUS_IDS: &[u64] = &[0x01, 0x11, 0x50, 0x51, 0x99];

/// The sentinel object ID appended after a corpus record;
/// reaching it proves the decoder consumed the record
/// under test cleanly.
const SENTINEL_ID: u64 = 0x99;

/// Appends `value` as an object ID of width `id_size`.
fn push_id(buf: &mut Vec<u8>, value: u64, id_size: IdSize) {
    match id_size {
        IdSize::Four => buf.extend_from_slice(&(value as u32).to_be_bytes()),
        IdSize::Eight => buf.extend_from_slice(&value.to_be_bytes()),
    }
}

/// `INSTANCE_DUMP` with an empty field block.
fn instance(id: u64, class_id: u64, id_size: IdSize) -> Vec<u8> {
    let mut b = vec![0x21];
    push_id(&mut b, id, id_size);
    b.extend_from_slice(&0u32.to_be_bytes()); // stack_serial
    push_id(&mut b, class_id, id_size);
    b.extend_from_slice(&0u32.to_be_bytes()); // num_bytes
    b
}

/// `PRIM_ARRAY_DUMP` of `num` elements of `elem_type`.
fn prim_array(id: u64, elem_type: u8, num: u32, elem_size: usize, id_size: IdSize) -> Vec<u8> {
    let mut b = vec![0x23];
    push_id(&mut b, id, id_size);
    b.extend_from_slice(&0u32.to_be_bytes()); // stack_serial
    b.extend_from_slice(&num.to_be_bytes());
    b.push(elem_type);
    b.extend(std::iter::repeat_n(0u8, num as usize * elem_size));
    b
}

/// `OBJECT_ARRAY_DUMP` of `num` null elements.
fn object_array(id: u64, class_id: u64, num: u32, id_size: IdSize) -> Vec<u8> {
    let mut b = vec![0x22];
    push_id(&mut b, id, id_size);
    b.extend_from_slice(&0u32.to_be_bytes()); // stack_serial
    b.extend_from_slice(&num.to_be_bytes());
    push_id(&mut b, class_id, id_size);
    b.extend(std::iter::repeat_n(0u8, num as usize * id_size.as_usize()));
    b
}

/// `CLASS_DUMP` with empty constant pool and no fields.
fn class_dump(id: u64, id_size: IdSize) -> Vec<u8> {
    let mut b = vec![0x20];
    push_id(&mut b, id, id_size); // class_object_id
    b.extend_from_slice(&0u32.to_be_bytes()); // stack_trace_serial
    push_id(&mut b, 0, id_size); // super_class_id
    for _ in 0..5 {
        push_id(&mut b, 0, id_size); // 5 reserved refs
    }
    b.extend_from_slice(&0u32.to_be_bytes()); // instance_size
    b.extend_from_slice(&0u16.to_be_bytes()); // cp_count
    b.extend_from_slice(&0u16.to_be_bytes()); // static_fields_count
    b.extend_from_slice(&0u16.to_be_bytes()); // instance_fields_count
    b
}

/// `CLASS_DUMP` with one constant-pool entry, one static
/// field (object ref) and two instance-field declarations —
/// exercises the loops where `parse_class_dump` and
/// `skip_class_dump_body` historically diverged (PAR-10).
fn class_dump_rich(id: u64, id_size: IdSize) -> Vec<u8> {
    let mut b = vec![0x20];
    push_id(&mut b, id, id_size); // class_object_id
    b.extend_from_slice(&0u32.to_be_bytes()); // stack_trace_serial
    push_id(&mut b, 0, id_size); // super_class_id
    for _ in 0..5 {
        push_id(&mut b, 0, id_size); // 5 reserved refs
    }
    b.extend_from_slice(&0u32.to_be_bytes()); // instance_size
    b.extend_from_slice(&1u16.to_be_bytes()); // cp_count = 1
    b.extend_from_slice(&0u16.to_be_bytes()); // cp index
    b.push(10); // PRIM_TYPE_INT
    b.extend_from_slice(&0u32.to_be_bytes()); // cp value (4 bytes)
    b.extend_from_slice(&1u16.to_be_bytes()); // static_fields_count = 1
    push_id(&mut b, 0x42, id_size); // name_string_id
    b.push(2); // PRIM_TYPE_OBJECT_REF
    push_id(&mut b, 0, id_size); // value (id-sized)
    b.extend_from_slice(&2u16.to_be_bytes()); // instance_fields_count = 2
    push_id(&mut b, 0x43, id_size);
    b.push(8); // PRIM_TYPE_BYTE
    push_id(&mut b, 0x44, id_size);
    b.push(2); // PRIM_TYPE_OBJECT_REF
    b
}

/// `CLASS_DUMP` whose single static field has an unknown
/// type (`0x03`): `parse_static_fields` cannot size the
/// value, so the record is `partial` with the cursor left
/// mid-record. Both decoders must stop here after Task 2.2.
fn class_dump_partial(id: u64, id_size: IdSize) -> Vec<u8> {
    let mut b = vec![0x20];
    push_id(&mut b, id, id_size); // class_object_id
    b.extend_from_slice(&0u32.to_be_bytes()); // stack_trace_serial
    push_id(&mut b, 0, id_size); // super_class_id
    for _ in 0..5 {
        push_id(&mut b, 0, id_size); // 5 reserved refs
    }
    b.extend_from_slice(&0u32.to_be_bytes()); // instance_size
    b.extend_from_slice(&0u16.to_be_bytes()); // cp_count = 0
    b.extend_from_slice(&1u16.to_be_bytes()); // static_fields_count = 1
    push_id(&mut b, 0x42, id_size); // static name_string_id
    b.push(0x03); // unknown static type -> partial parse
    b
}

/// A GC root sub-record: tag, object_id, then `extra` bytes.
fn gc_root(tag: u8, extra: &[u8], id_size: IdSize) -> Vec<u8> {
    let mut b = vec![tag];
    push_id(&mut b, 0x11, id_size);
    b.extend_from_slice(extra);
    b
}

/// The reference decoder's view of `(object_id, tag_offset)`
/// for the object kinds `scan_segment_for_objects` reports.
fn iter_object_offsets(data: &[u8], id_size: IdSize, targets: &HashSet<u64>) -> Vec<(u64, u64)> {
    let mut iter = HeapSubRecordIter::new(data, id_size);
    let mut found = Vec::new();
    while let Some(record) = iter.next() {
        let id = match record {
            HeapSubRecord::Instance { id, .. } => id,
            HeapSubRecord::PrimArray { id, .. } => id,
            HeapSubRecord::ObjectArray { id, .. } => id,
            _ => continue,
        };
        if targets.contains(&id) {
            found.push((id, iter.tag_position()));
        }
    }
    found
}

/// Asserts both decoders report identical `(id, offset)`
/// pairs for `data`. Returns the agreed pairs so the caller
/// can assert the sentinel was reached (an empty-vs-empty
/// match is not agreement — see P2-9). `case` names the
/// corpus entry.
fn assert_decoders_agree(case: &str, data: &[u8], id_size: IdSize) -> Vec<(u64, u64)> {
    let targets: HashSet<u64> = CORPUS_IDS.iter().copied().collect();
    let from_iter = iter_object_offsets(data, id_size, &targets);
    let from_scan = scan_segment_for_objects(data, 0, data.len(), id_size, &targets);
    assert_eq!(
        from_iter, from_scan,
        "decoders disagree on {case} at {id_size:?}: \
         iterator saw {from_iter:?}, scanner saw {from_scan:?}"
    );
    from_iter
}

/// Asserts the sentinel object appears in `pairs` — proves
/// both decoders walked past the record under test instead
/// of both silently stopping (which would satisfy `[]==[]`).
fn assert_sentinel_reached(case: &str, pairs: &[(u64, u64)]) {
    assert!(
        pairs.iter().any(|&(id, _)| id == SENTINEL_ID),
        "{case}: sentinel 0x{SENTINEL_ID:X} never reached — a shared \
         decoder bug can pass agreement on an empty result"
    );
}

/// Object-bearing sub-records: the kinds
/// `scan_segment_for_objects` reports.
fn object_corpus(id_size: IdSize) -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("instance", instance(0x50, 0x01, id_size)),
        ("prim_array_byte", prim_array(0x50, 8, 3, 1, id_size)),
        ("prim_array_long", prim_array(0x50, 11, 2, 8, id_size)),
        ("object_array", object_array(0x50, 0x01, 2, id_size)),
    ]
}

/// Sub-records both decoders already refuse identically
/// when truncated: neither reports an object from a
/// partial GC root or complete CLASS_DUMP.
fn non_object_corpus(id_size: IdSize) -> Vec<(&'static str, Vec<u8>)> {
    let id = id_size.as_usize();
    vec![
        ("class_dump", class_dump(0x50, id_size)),
        ("class_dump_rich", class_dump_rich(0x50, id_size)),
        ("gc_root_jni_global", gc_root(0x01, &vec![0u8; id], id_size)),
        ("gc_root_jni_local", gc_root(0x02, &[0u8; 8], id_size)),
        ("gc_root_java_frame", gc_root(0x03, &[0u8; 8], id_size)),
        ("gc_root_native_stack", gc_root(0x04, &[0u8; 4], id_size)),
        ("gc_root_sticky_class", gc_root(0x05, &[], id_size)),
        ("gc_root_thread_block", gc_root(0x06, &[0u8; 4], id_size)),
        ("gc_root_monitor_used", gc_root(0x07, &[], id_size)),
        ("gc_root_thread_obj", gc_root(0x08, &[0u8; 8], id_size)),
        ("gc_root_interned_string", gc_root(0x09, &[], id_size)),
        ("gc_root_unknown_ff", gc_root(0xFF, &[], id_size)),
    ]
}

/// Every sub-tag, for the sentinel test.
fn corpus(id_size: IdSize) -> Vec<(&'static str, Vec<u8>)> {
    let mut all = object_corpus(id_size);
    all.extend(non_object_corpus(id_size));
    all
}

#[test]
fn decoders_agree_on_every_sub_tag_followed_by_sentinel() {
    for id_size in [IdSize::Four, IdSize::Eight] {
        for (case, body) in corpus(id_size) {
            let mut data = body;
            data.extend(instance(SENTINEL_ID, 0x51, id_size));
            let agreed = assert_decoders_agree(&format!("{case}+sentinel"), &data, id_size);
            assert_sentinel_reached(case, &agreed);
        }
    }
}

#[test]
fn decoders_agree_on_truncated_non_object_records() {
    for id_size in [IdSize::Four, IdSize::Eight] {
        for (case, body) in non_object_corpus(id_size) {
            for cut in 1..body.len() {
                let truncated = &body[..cut];
                assert_decoders_agree(&format!("{case}+truncated@{cut}"), truncated, id_size);
            }
        }
    }
}

#[test]
fn decoders_agree_on_unassigned_sub_tag() {
    for id_size in [IdSize::Four, IdSize::Eight] {
        let mut data = vec![0xAB];
        data.extend(instance(SENTINEL_ID, 0x51, id_size));
        assert_decoders_agree("unassigned_tag", &data, id_size);
    }
}

/// PAR-02: `elem_type = 2` (`PRIM_TYPE_OBJECT_REF`) is not a
/// primitive element type. After Task 2.2 both decoders reject
/// it via `prim_array_elem_size` and stop, so neither reaches
/// the sentinel that follows.
#[test]
fn decoders_agree_on_prim_array_with_object_ref_elem_type() {
    for id_size in [IdSize::Four, IdSize::Eight] {
        let mut data = prim_array(0x50, 2, 2, id_size.as_usize(), id_size);
        data.extend(instance(SENTINEL_ID, 0x51, id_size));
        let agreed = assert_decoders_agree("prim_array_elem_type_2", &data, id_size);
        assert!(
            agreed.is_empty(),
            "both decoders must stop before the sentinel"
        );
    }
}

/// PAR-03: an object is only reported once its record parses
/// completely. After Task 2.2 the scanner is a filter over the
/// iterator, so both refuse a partially-readable object record.
#[test]
fn decoders_agree_on_truncated_object_records() {
    for id_size in [IdSize::Four, IdSize::Eight] {
        for (case, body) in object_corpus(id_size) {
            for cut in 1..body.len() {
                let truncated = &body[..cut];
                assert_decoders_agree(&format!("{case}+truncated@{cut}"), truncated, id_size);
            }
        }
    }
}

/// Partial `CLASS_DUMP`: the iterator stops after yielding it
/// (`stopped` flag), the scanner stops with it (deleted
/// `skip_class_dump_body`). Neither reaches the trailing
/// sentinel, so both return an empty object list.
#[test]
fn decoders_agree_on_partial_class_dump() {
    for id_size in [IdSize::Four, IdSize::Eight] {
        let mut data = class_dump_partial(0x50, id_size);
        data.extend(instance(SENTINEL_ID, 0x51, id_size));
        let agreed = assert_decoders_agree("partial_class_dump", &data, id_size);
        assert!(
            agreed.is_empty(),
            "a partial class dump must stop both decoders before the sentinel"
        );
    }
}
