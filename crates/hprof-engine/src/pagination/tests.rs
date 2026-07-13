//! Tests for pagination dispatch and extractors.
use super::*;
use hprof_api::FieldValue;
use hprof_parser::{HprofFile, HprofTestBuilder};
use std::io::Write;

fn hfile_from_bytes(bytes: &[u8]) -> HprofFile {
    let mut tmp = tempfile::NamedTempFile::new().unwrap();
    tmp.write_all(bytes).unwrap();
    tmp.flush().unwrap();
    HprofFile::from_path(tmp.path()).unwrap()
}

/// Builds a 2-node LinkedList hprof fixture.
///
/// Classes: LinkedList(id=1000), Node(id=2000).
/// Instance 0x100: size=2, first=0x200, last=0x300
/// Node 0x200: item=0x10, next=0x300, prev=0
/// Node 0x300: item=0x20, next=0, prev=0x200
fn build_linked_list_fixture() -> Vec<u8> {
    let id_size: u32 = 8;
    let str_size = 10u64;
    let str_first = 11u64;
    let str_last = 12u64;
    let str_item = 13u64;
    let str_next = 14u64;
    let str_prev = 15u64;
    let str_cn = 16u64;
    let str_node_cn = 17u64;

    let mut ll_data = Vec::new();
    ll_data.extend_from_slice(&2i32.to_be_bytes());
    ll_data.extend_from_slice(&0x200u64.to_be_bytes());
    ll_data.extend_from_slice(&0x300u64.to_be_bytes());

    let mut n1_data = Vec::new();
    n1_data.extend_from_slice(&0x10u64.to_be_bytes());
    n1_data.extend_from_slice(&0x300u64.to_be_bytes());
    n1_data.extend_from_slice(&0u64.to_be_bytes());

    let mut n2_data = Vec::new();
    n2_data.extend_from_slice(&0x20u64.to_be_bytes());
    n2_data.extend_from_slice(&0u64.to_be_bytes());
    n2_data.extend_from_slice(&0x200u64.to_be_bytes());

    HprofTestBuilder::new("JAVA PROFILE 1.0.2", id_size)
        .add_string(str_size, "size")
        .add_string(str_first, "first")
        .add_string(str_last, "last")
        .add_string(str_item, "item")
        .add_string(str_next, "next")
        .add_string(str_prev, "prev")
        .add_string(str_cn, "java/util/LinkedList")
        .add_string(str_node_cn, "java/util/LinkedList$Node")
        .add_class(1, 1000, 0, str_cn)
        .add_class(2, 2000, 0, str_node_cn)
        .add_class_dump(
            1000,
            0,
            4 + id_size * 2,
            &[(str_size, 10), (str_first, 2), (str_last, 2)],
        )
        .add_class_dump(
            2000,
            0,
            id_size * 3,
            &[(str_item, 2), (str_next, 2), (str_prev, 2)],
        )
        .add_instance(0x100, 0, 1000, &ll_data)
        .add_instance(0x200, 0, 2000, &n1_data)
        .add_instance(0x300, 0, 2000, &n2_data)
        .build()
}

/// Builds a LinkedList hprof fixture whose `size` field declares `declared`
/// entries while the real `first` → `next` chain holds `node_count` nodes.
///
/// Classes: LinkedList(id=1000), Node(id=2000). Instance 0x100 is the list;
/// node `i` lives at `0x200 + i * 0x100` and carries `item = 0x10 + i`.
fn build_linked_list_fixture_sized(declared: i32, node_count: usize) -> Vec<u8> {
    let id_size: u32 = 8;
    let (str_size, str_first, str_last) = (10u64, 11u64, 12u64);
    let (str_item, str_next, str_prev) = (13u64, 14u64, 15u64);
    let (str_cn, str_node_cn) = (16u64, 17u64);
    let node_id = |i: usize| 0x200u64 + (i as u64) * 0x100;

    let head = if node_count == 0 { 0 } else { node_id(0) };
    let tail = if node_count == 0 {
        0
    } else {
        node_id(node_count - 1)
    };
    let mut ll_data = Vec::new();
    ll_data.extend_from_slice(&declared.to_be_bytes());
    ll_data.extend_from_slice(&head.to_be_bytes());
    ll_data.extend_from_slice(&tail.to_be_bytes());

    let mut builder = HprofTestBuilder::new("JAVA PROFILE 1.0.2", id_size)
        .add_string(str_size, "size")
        .add_string(str_first, "first")
        .add_string(str_last, "last")
        .add_string(str_item, "item")
        .add_string(str_next, "next")
        .add_string(str_prev, "prev")
        .add_string(str_cn, "java/util/LinkedList")
        .add_string(str_node_cn, "java/util/LinkedList$Node")
        .add_class(1, 1000, 0, str_cn)
        .add_class(2, 2000, 0, str_node_cn)
        .add_class_dump(
            1000,
            0,
            4 + id_size * 2,
            &[(str_size, 10), (str_first, 2), (str_last, 2)],
        )
        .add_class_dump(
            2000,
            0,
            id_size * 3,
            &[(str_item, 2), (str_next, 2), (str_prev, 2)],
        )
        .add_instance(0x100, 0, 1000, &ll_data);

    for i in 0..node_count {
        let next = if i + 1 < node_count {
            node_id(i + 1)
        } else {
            0
        };
        let prev = if i == 0 { 0 } else { node_id(i - 1) };
        let mut n_data = Vec::new();
        n_data.extend_from_slice(&(0x10u64 + i as u64).to_be_bytes());
        n_data.extend_from_slice(&next.to_be_bytes());
        n_data.extend_from_slice(&prev.to_be_bytes());
        builder = builder.add_instance(node_id(i), 0, 2000, &n_data);
    }
    builder.build()
}

/// Builds a HashMap hprof fixture declaring `declared` entries while its table
/// holds `node_count` single-node buckets.
///
/// Classes: HashMap(id=3000), Node(id=4000). Instance 0x100 is the map, its
/// `table` is the Object[] 0x900; bucket `i` lives at `0x400 + i * 0x100`.
fn build_hash_map_fixture_sized(declared: i32, node_count: usize) -> Vec<u8> {
    build_hash_map_fixture_sized_named(declared, node_count, "java/util/HashMap")
}

/// Like [`build_hash_map_fixture_sized`], but the map's class name is
/// configurable — used to test dispatch against homonymous non-JDK classes.
fn build_hash_map_fixture_sized_named(
    declared: i32,
    node_count: usize,
    class_name: &str,
) -> Vec<u8> {
    let id_size: u32 = 8;
    let (str_size, str_table) = (20u64, 21u64);
    let (str_key, str_value, str_next) = (22u64, 23u64, 24u64);
    let (str_cn, str_node_cn) = (25u64, 26u64);
    let node_id = |i: usize| 0x400u64 + (i as u64) * 0x100;

    let mut map_data = Vec::new();
    map_data.extend_from_slice(&declared.to_be_bytes());
    map_data.extend_from_slice(&0x900u64.to_be_bytes());

    let table: Vec<u64> = (0..node_count).map(node_id).collect();
    let node_cn = format!("{class_name}$Node");

    let mut builder = HprofTestBuilder::new("JAVA PROFILE 1.0.2", id_size)
        .add_string(str_size, "size")
        .add_string(str_table, "table")
        .add_string(str_key, "key")
        .add_string(str_value, "value")
        .add_string(str_next, "next")
        .add_string(str_cn, class_name)
        .add_string(str_node_cn, &node_cn)
        .add_class(1, 3000, 0, str_cn)
        .add_class(2, 4000, 0, str_node_cn)
        .add_class_dump(3000, 0, 4 + id_size, &[(str_size, 10), (str_table, 2)])
        .add_class_dump(
            4000,
            0,
            id_size * 3,
            &[(str_key, 2), (str_value, 2), (str_next, 2)],
        )
        .add_instance(0x100, 0, 3000, &map_data)
        .add_object_array(0x900, 0, 100, &table);

    for i in 0..node_count {
        let mut n_data = Vec::new();
        n_data.extend_from_slice(&(0x10u64 + i as u64).to_be_bytes());
        n_data.extend_from_slice(&(0x50u64 + i as u64).to_be_bytes());
        n_data.extend_from_slice(&0u64.to_be_bytes());
        builder = builder.add_instance(node_id(i), 0, 4000, &n_data);
    }
    builder.build()
}

/// Builds a HashMap whose single bucket chains two real nodes A → B, with B's
/// `next` set to `tail_next`. `declared` is the map's `size` field.
///
/// Point `tail_next` at a dangling id (no such instance) to model a bucket
/// truncated by an unreadable node, or at node A's id (`0x400`) to model a
/// cyclic bucket. Classes: HashMap(id=3000), Node(id=4000); the `table` is the
/// Object[] `0x900` with the single bucket head `0x400`.
fn build_hash_map_two_node_bucket(declared: i32, tail_next: u64) -> Vec<u8> {
    let id_size: u32 = 8;
    let (str_size, str_table) = (20u64, 21u64);
    let (str_key, str_value, str_next) = (22u64, 23u64, 24u64);
    let (str_cn, str_node_cn) = (25u64, 26u64);
    let (node_a, node_b) = (0x400u64, 0x500u64);

    let mut map_data = Vec::new();
    map_data.extend_from_slice(&declared.to_be_bytes());
    map_data.extend_from_slice(&0x900u64.to_be_bytes());

    let table: Vec<u64> = vec![node_a];

    let mut a_data = Vec::new();
    a_data.extend_from_slice(&0x10u64.to_be_bytes());
    a_data.extend_from_slice(&0x50u64.to_be_bytes());
    a_data.extend_from_slice(&node_b.to_be_bytes());

    let mut b_data = Vec::new();
    b_data.extend_from_slice(&0x11u64.to_be_bytes());
    b_data.extend_from_slice(&0x51u64.to_be_bytes());
    b_data.extend_from_slice(&tail_next.to_be_bytes());

    HprofTestBuilder::new("JAVA PROFILE 1.0.2", id_size)
        .add_string(str_size, "size")
        .add_string(str_table, "table")
        .add_string(str_key, "key")
        .add_string(str_value, "value")
        .add_string(str_next, "next")
        .add_string(str_cn, "java/util/HashMap")
        .add_string(str_node_cn, "java/util/HashMap$Node")
        .add_class(1, 3000, 0, str_cn)
        .add_class(2, 4000, 0, str_node_cn)
        .add_class_dump(3000, 0, 4 + id_size, &[(str_size, 10), (str_table, 2)])
        .add_class_dump(
            4000,
            0,
            id_size * 3,
            &[(str_key, 2), (str_value, 2), (str_next, 2)],
        )
        .add_instance(0x100, 0, 3000, &map_data)
        .add_object_array(0x900, 0, 100, &table)
        .add_instance(node_a, 0, 4000, &a_data)
        .add_instance(node_b, 0, 4000, &b_data)
        .build()
}

/// Builds a HashSet hprof fixture backed by a HashMap whose `size` declares
/// `declared` entries while its table holds only `node_count` single-node
/// buckets.
///
/// Classes: HashSet(id=2500), HashMap(id=3000), Node(id=4000). Instance 0x100 is
/// the set (`map` = 0x300); the backing map's table is the Object[] 0x900 and
/// bucket `i` lives at `0x400 + i * 0x100`.
fn build_hash_set_fixture_sized(declared: i32, node_count: usize) -> Vec<u8> {
    let id_size: u32 = 8;
    let (str_map, str_size, str_table) = (19u64, 20u64, 21u64);
    let (str_key, str_value, str_next) = (22u64, 23u64, 24u64);
    let (str_set_cn, str_cn, str_node_cn) = (27u64, 25u64, 26u64);
    let node_id = |i: usize| 0x400u64 + (i as u64) * 0x100;

    let mut set_data = Vec::new();
    set_data.extend_from_slice(&0x300u64.to_be_bytes());

    let mut map_data = Vec::new();
    map_data.extend_from_slice(&declared.to_be_bytes());
    map_data.extend_from_slice(&0x900u64.to_be_bytes());

    let table: Vec<u64> = (0..node_count).map(node_id).collect();

    let mut builder = HprofTestBuilder::new("JAVA PROFILE 1.0.2", id_size)
        .add_string(str_map, "map")
        .add_string(str_size, "size")
        .add_string(str_table, "table")
        .add_string(str_key, "key")
        .add_string(str_value, "value")
        .add_string(str_next, "next")
        .add_string(str_set_cn, "java/util/HashSet")
        .add_string(str_cn, "java/util/HashMap")
        .add_string(str_node_cn, "java/util/HashMap$Node")
        .add_class(1, 2500, 0, str_set_cn)
        .add_class(2, 3000, 0, str_cn)
        .add_class(3, 4000, 0, str_node_cn)
        .add_class_dump(2500, 0, id_size, &[(str_map, 2)])
        .add_class_dump(3000, 0, 4 + id_size, &[(str_size, 10), (str_table, 2)])
        .add_class_dump(
            4000,
            0,
            id_size * 3,
            &[(str_key, 2), (str_value, 2), (str_next, 2)],
        )
        .add_instance(0x100, 0, 2500, &set_data)
        .add_instance(0x300, 0, 3000, &map_data)
        .add_object_array(0x900, 0, 100, &table);

    for i in 0..node_count {
        let mut n_data = Vec::new();
        n_data.extend_from_slice(&(0x10u64 + i as u64).to_be_bytes());
        n_data.extend_from_slice(&(0x50u64 + i as u64).to_be_bytes());
        n_data.extend_from_slice(&0u64.to_be_bytes());
        builder = builder.add_instance(node_id(i), 0, 4000, &n_data);
    }
    builder.build()
}

/// Pagination over `ObjectArrayDump` and `PrimArrayDump`, including edge cases
/// and `FieldValue::ObjectRef` enrichment for nested arrays.
mod array_pagination {
    use super::*;

    #[test]
    fn object_array_first_page() {
        let elements: Vec<u64> = (1..=5).collect();
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_object_array(0xA, 0, 100, &elements)
            .build();
        let hfile = hfile_from_bytes(&bytes);
        let page = get_page(&hfile, 0xA, PaginationContext::new(0, 3, None)).unwrap();
        assert_eq!(page.total_count, 5);
        assert_eq!(page.offset, 0);
        assert_eq!(page.entries.len(), 3);
        assert!(page.has_more);
        assert_eq!(page.entries[0].index, 0);
        assert_eq!(page.entries[2].index, 2);
    }

    #[test]
    fn object_array_middle_page() {
        let elements: Vec<u64> = (1..=10).collect();
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_object_array(0xA, 0, 100, &elements)
            .build();
        let hfile = hfile_from_bytes(&bytes);
        let page = get_page(&hfile, 0xA, PaginationContext::new(3, 3, None)).unwrap();
        assert_eq!(page.total_count, 10);
        assert_eq!(page.offset, 3);
        assert_eq!(page.entries.len(), 3);
        assert!(page.has_more);
        assert_eq!(page.entries[0].index, 3);
    }

    #[test]
    fn object_array_last_partial_page() {
        let elements: Vec<u64> = (1..=5).collect();
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_object_array(0xA, 0, 100, &elements)
            .build();
        let hfile = hfile_from_bytes(&bytes);
        let page = get_page(&hfile, 0xA, PaginationContext::new(3, 1000, None)).unwrap();
        assert_eq!(page.total_count, 5);
        assert_eq!(page.offset, 3);
        assert_eq!(page.entries.len(), 2);
        assert!(!page.has_more);
    }

    #[test]
    fn small_array_returns_all() {
        let elements: Vec<u64> = (1..=3).collect();
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_object_array(0xA, 0, 100, &elements)
            .build();
        let hfile = hfile_from_bytes(&bytes);
        let page = get_page(&hfile, 0xA, PaginationContext::new(0, 1000, None)).unwrap();
        assert_eq!(page.total_count, 3);
        assert_eq!(page.entries.len(), 3);
        assert!(!page.has_more);
    }

    #[test]
    fn offset_beyond_bounds_returns_empty() {
        let elements: Vec<u64> = (1..=5).collect();
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_object_array(0xA, 0, 100, &elements)
            .build();
        let hfile = hfile_from_bytes(&bytes);
        let page = get_page(&hfile, 0xA, PaginationContext::new(100, 10, None)).unwrap();
        assert_eq!(page.entries.len(), 0);
        assert!(!page.has_more);
    }

    #[test]
    fn has_more_flag_correct_at_boundary() {
        let elements: Vec<u64> = (1..=5).collect();
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_object_array(0xA, 0, 100, &elements)
            .build();
        let hfile = hfile_from_bytes(&bytes);

        // Exact fit: has_more = false
        let page = get_page(&hfile, 0xA, PaginationContext::new(0, 5, None)).unwrap();
        assert_eq!(page.entries.len(), 5);
        assert!(!page.has_more);

        // One less: has_more = true
        let page = get_page(&hfile, 0xA, PaginationContext::new(0, 4, None)).unwrap();
        assert_eq!(page.entries.len(), 4);
        assert!(page.has_more);
    }

    #[test]
    fn prim_array_int_pagination() {
        let mut int_bytes = Vec::new();
        for i in 0i32..10 {
            int_bytes.extend_from_slice(&i.to_be_bytes());
        }
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_prim_array(0xB, 0, 10, 10, &int_bytes)
            .build();
        let hfile = hfile_from_bytes(&bytes);
        let page = get_page(&hfile, 0xB, PaginationContext::new(2, 3, None)).unwrap();
        assert_eq!(page.total_count, 10);
        assert_eq!(page.offset, 2);
        assert_eq!(page.entries.len(), 3);
        assert!(page.has_more);
        assert_eq!(page.entries[0].value, FieldValue::Int(2));
        assert_eq!(page.entries[2].value, FieldValue::Int(4));
    }

    /// Stub [`HprofAccessor`] that reports any ID as a primitive array
    /// with an unassigned element type (`3`; valid hprof primitive
    /// types are `4..=11`).
    ///
    /// A real on-disk fixture cannot exercise the `prim_elem_size`
    /// guard in [`array::try_prim_array`]: `heap_reader.rs` already
    /// drops `PrimArrayDump` records with an unknown element size
    /// during first-pass indexing, so `HprofFile::find_prim_array`
    /// never returns an unknown-type record. This stub bypasses the
    /// parser to reach that branch directly.
    struct UnknownElemTypeAccessor;

    impl HprofAccessor for UnknownElemTypeAccessor {
        fn class_name(&self, _: u64) -> Option<&str> {
            None
        }
        fn field_name(&self, _: u64) -> Option<&str> {
            None
        }
        fn class_dump(&self, _: u64) -> Option<&hprof_parser::ClassDumpInfo> {
            None
        }
        fn class_by_serial(&self, _: u32) -> Option<&hprof_parser::ClassDef> {
            None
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
        fn find_prim_array(&self, _id: u64) -> Option<(u8, Vec<u8>)> {
            Some((3, vec![0u8; 4]))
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
            0
        }
        fn id_size(&self) -> hprof_parser::IdSize {
            unimplemented!("not needed by this test")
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

    /// `try_prim_array` must return `None`, not an empty [`CollectionPage`],
    /// when `prim_elem_size` cannot classify the element type.
    ///
    /// A file-driven fixture cannot prove this: `heap_reader.rs` drops
    /// `PrimArrayDump` records with an unknown element size before they
    /// ever reach `find_prim_array`, so `try_prim_array`'s own guard is
    /// unreachable through `HprofFile`. The stub above hands `get_page`
    /// an unknown-type record directly to reach that branch.
    #[test]
    fn prim_array_with_unknown_element_type_is_not_a_page() {
        let accessor = UnknownElemTypeAccessor;
        assert!(get_page(&accessor, 0xB, PaginationContext::new(0, 10, None)).is_none());
    }

    #[test]
    fn find_object_array_returns_elements() {
        let elements = vec![0x10u64, 0x20, 0x30];
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_object_array(0xA, 0, 100, &elements)
            .build();
        let hfile = hfile_from_bytes(&bytes);
        let (class_id, elems) = hfile.find_object_array(0xA).unwrap();
        assert_eq!(class_id, 100);
        assert_eq!(elems, elements);
    }

    #[test]
    fn find_object_array_unknown_returns_none() {
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_object_array(0xA, 0, 100, &[1])
            .build();
        let hfile = hfile_from_bytes(&bytes);
        assert!(hfile.find_object_array(0xBEEF).is_none());
    }

    #[test]
    fn id_to_field_value_for_object_array_id_sets_entry_count() {
        let inner_id = 0xBB01u64;
        let outer_id = 0xBB02u64;
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_object_array(inner_id, 0, 0, &[0x01, 0x02, 0x03])
            .add_object_array(outer_id, 0, 0, &[inner_id])
            .build();
        let hfile = hfile_from_bytes(&bytes);
        let page = get_page(&hfile, outer_id, PaginationContext::new(0, 100, None)).unwrap();
        assert_eq!(page.entries.len(), 1);
        match &page.entries[0].value {
            FieldValue::ObjectRef {
                class_name,
                entry_count,
                ..
            } => {
                assert_eq!(class_name, "Object[]");
                assert_eq!(*entry_count, Some(3));
            }
            other => panic!("expected ObjectRef, got {:?}", other),
        }
    }

    #[test]
    fn id_to_field_value_for_prim_array_id_sets_entry_count() {
        let int_bytes: Vec<u8> = (0u32..5).flat_map(|n| n.to_be_bytes()).collect();
        let inner_id = 0xCC01u64;
        let outer_id = 0xCC02u64;
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_prim_array(inner_id, 0, 5, 10, &int_bytes)
            .add_object_array(outer_id, 0, 0, &[inner_id])
            .build();
        let hfile = hfile_from_bytes(&bytes);
        let page = get_page(&hfile, outer_id, PaginationContext::new(0, 100, None)).unwrap();
        assert_eq!(page.entries.len(), 1);
        match &page.entries[0].value {
            FieldValue::ObjectRef {
                class_name,
                entry_count,
                ..
            } => {
                assert_eq!(class_name, "int[]");
                assert_eq!(*entry_count, Some(5));
            }
            other => panic!("expected ObjectRef, got {:?}", other),
        }
    }
}

/// Dispatcher behaviour when `get_page` cannot resolve an ID:
/// unknown ID, unsupported collection type, fully unknown class.
mod dispatch {
    use super::*;

    #[test]
    fn nonexistent_id_returns_none() {
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_object_array(0xA, 0, 100, &[1])
            .build();
        let hfile = hfile_from_bytes(&bytes);
        assert!(get_page(&hfile, 0xDEAD, PaginationContext::new(0, 10, None)).is_none());
    }

    #[test]
    fn unsupported_collection_type_returns_none() {
        let id_size: u32 = 8;
        let str_cn = 10u64;
        let str_size = 11u64;

        let mut data = Vec::new();
        data.extend_from_slice(&5i32.to_be_bytes());

        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", id_size)
            .add_string(str_cn, "java/util/TreeMap")
            .add_string(str_size, "size")
            .add_class(1, 1000, 0, str_cn)
            .add_class_dump(1000, 0, 4, &[(str_size, 10)])
            .add_instance(0x100, 0, 1000, &data)
            .build();

        let hfile = hfile_from_bytes(&bytes);
        assert!(get_page(&hfile, 0x100, PaginationContext::new(0, 10, None)).is_none());
    }

    #[test]
    fn unknown_type_returns_none() {
        let id_size: u32 = 8;
        let str_cn = 10u64;

        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", id_size)
            .add_string(str_cn, "com/example/MyClass")
            .add_class(1, 1000, 0, str_cn)
            .add_class_dump(1000, 0, 0, &[])
            .add_instance(0x100, 0, 1000, &[])
            .build();

        let hfile = hfile_from_bytes(&bytes);
        assert!(get_page(&hfile, 0x100, PaginationContext::new(0, 10, None)).is_none());
    }

    /// A user class named `HashMap` outside `java.util` must not be mistaken
    /// for `java.util.HashMap` (ENG-18): dispatch matches the fully
    /// package-qualified name, not the short name.
    #[test]
    fn homonymous_class_outside_java_util_is_not_paginated() {
        let bytes = build_hash_map_fixture_sized_named(1, 1, "com/acme/HashMap");
        let hfile = hfile_from_bytes(&bytes);
        assert!(get_page(&hfile, 0x100, PaginationContext::new(0, 10, None)).is_none());
    }
}

/// Sequential collection extractors: `ArrayList`, `Vector`, `LinkedList`.
/// Verifies that logical size fields are used instead of backing-array capacity.
mod list_extractors {
    use super::*;

    #[test]
    fn arraylist_uses_size_not_capacity() {
        let id_size: u32 = 8;
        let str_size = 10u64;
        let str_ed = 11u64;
        let str_cn = 12u64;

        // Instance: size(Int=2) + elementData(Obj=0x500)
        let mut data = Vec::new();
        data.extend_from_slice(&2i32.to_be_bytes());
        data.extend_from_slice(&0x500u64.to_be_bytes());

        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", id_size)
            .add_string(str_size, "size")
            .add_string(str_ed, "elementData")
            .add_string(str_cn, "java/util/ArrayList")
            .add_class(1, 1000, 0, str_cn)
            .add_class_dump(1000, 0, 4 + id_size, &[(str_size, 10), (str_ed, 2)])
            .add_instance(0x100, 0, 1000, &data)
            // elementData: 4 slots but only 2 used
            .add_object_array(0x500, 0, 100, &[0x10, 0x20, 0, 0])
            .build();

        let hfile = hfile_from_bytes(&bytes);
        let page = get_page(&hfile, 0x100, PaginationContext::new(0, 1000, None)).unwrap();
        // Must use size=2, not capacity=4
        assert_eq!(page.total_count, 2);
        assert_eq!(page.entries.len(), 2);
        assert!(!page.has_more);
    }

    #[test]
    fn get_page_with_arraylist_instance_id_returns_elements() {
        let id_size: u32 = 8;
        let str_size = 10u64;
        let str_ed = 11u64;
        let str_cn = 12u64;

        let mut data = Vec::new();
        data.extend_from_slice(&2i32.to_be_bytes()); // size=2
        data.extend_from_slice(&0x500u64.to_be_bytes()); // elementData=0x500

        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", id_size)
            .add_string(str_size, "size")
            .add_string(str_ed, "elementData")
            .add_string(str_cn, "java/util/ArrayList")
            .add_class(1, 1000, 0, str_cn)
            .add_class_dump(1000, 0, 4 + id_size, &[(str_size, 10), (str_ed, 2)])
            .add_instance(0x100, 0, 1000, &data)
            .add_object_array(0x500, 0, 100, &[0x10, 0x20])
            .build();

        let hfile = hfile_from_bytes(&bytes);
        let page = get_page(&hfile, 0x100, PaginationContext::new(0, 100, None)).unwrap();
        assert_eq!(page.total_count, 2);
        assert_eq!(page.entries.len(), 2);
    }

    #[test]
    fn vector_uses_elementcount_field() {
        let id_size: u32 = 8;
        let str_count = 10u64;
        let str_ed = 11u64;
        let str_cn = 12u64;

        // elementCount=2, elementData has capacity 4
        let mut data = Vec::new();
        data.extend_from_slice(&2i32.to_be_bytes());
        data.extend_from_slice(&0x500u64.to_be_bytes());

        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", id_size)
            .add_string(str_count, "elementCount")
            .add_string(str_ed, "elementData")
            .add_string(str_cn, "java/util/Vector")
            .add_class(1, 1000, 0, str_cn)
            .add_class_dump(1000, 0, 4 + id_size, &[(str_count, 10), (str_ed, 2)])
            .add_instance(0x100, 0, 1000, &data)
            .add_object_array(0x500, 0, 100, &[0x10, 0x20, 0, 0])
            .build();

        let hfile = hfile_from_bytes(&bytes);
        let page = get_page(&hfile, 0x100, PaginationContext::new(0, 1000, None)).unwrap();
        // Must use elementCount=2, not capacity=4
        assert_eq!(page.total_count, 2);
        assert_eq!(page.entries.len(), 2);
        assert!(!page.has_more);
    }

    #[test]
    fn linked_list_walks_chain() {
        let hfile = hfile_from_bytes(&build_linked_list_fixture());
        let page = get_page(&hfile, 0x100, PaginationContext::new(0, 1000, None)).unwrap();
        assert_eq!(page.total_count, 2);
        assert_eq!(page.entries.len(), 2);
        assert!(!page.has_more);
        assert_eq!(page.entries[0].index, 0);
        assert_eq!(page.entries[1].index, 1);
        assert!(page.entries[0].key.is_none());
    }

    #[test]
    fn linked_list_offset_into_chain() {
        let hfile = hfile_from_bytes(&build_linked_list_fixture());
        let page = get_page(&hfile, 0x100, PaginationContext::new(1, 1000, None)).unwrap();
        assert_eq!(page.total_count, 2);
        assert_eq!(page.entries.len(), 1);
        assert_eq!(page.entries[0].index, 1);
        assert!(!page.has_more);
    }
}

/// Hash-table collection extractors: `HashMap`, `ConcurrentHashMap`,
/// `LinkedHashMap`, `HashSet`.
mod map_extractors {
    use super::*;

    #[test]
    fn hashmap_null_slots_skipped() {
        // Build a HashMap with table containing
        // null (0) and real Node entries.
        //
        // HashMap class (id=1000):
        //   fields: size(Int), table(ObjectRef)
        // Node class (id=2000):
        //   fields: key(ObjectRef), value(ObjectRef),
        //           next(ObjectRef)
        //
        // Table array has [0, node1, 0, node2]
        // node1: key=0x10, value=0x20, next=0
        // node2: key=0x30, value=0x40, next=0
        let id_size: u32 = 8;

        // Strings
        let str_size = 10u64;
        let str_table = 11u64;
        let str_key = 12u64;
        let str_value = 13u64;
        let str_next = 14u64;
        let str_classname = 15u64;
        let str_nodename = 16u64;

        // HashMap instance data: size(Int=2) +
        // table(ObjectRef=0x500)
        let mut hm_data = Vec::new();
        hm_data.extend_from_slice(&2i32.to_be_bytes()); // size
        hm_data.extend_from_slice(&0x500u64.to_be_bytes()); // table

        // Node1 data: key(0x10) + value(0x20) +
        // next(0)
        let mut n1_data = Vec::new();
        n1_data.extend_from_slice(&0x10u64.to_be_bytes());
        n1_data.extend_from_slice(&0x20u64.to_be_bytes());
        n1_data.extend_from_slice(&0u64.to_be_bytes());

        // Node2 data: key(0x30) + value(0x40) +
        // next(0)
        let mut n2_data = Vec::new();
        n2_data.extend_from_slice(&0x30u64.to_be_bytes());
        n2_data.extend_from_slice(&0x40u64.to_be_bytes());
        n2_data.extend_from_slice(&0u64.to_be_bytes());

        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", id_size)
            .add_string(str_size, "size")
            .add_string(str_table, "table")
            .add_string(str_key, "key")
            .add_string(str_value, "value")
            .add_string(str_next, "next")
            .add_string(str_classname, "java/util/HashMap")
            .add_string(str_nodename, "java/util/HashMap$Node")
            .add_class(1, 1000, 0, str_classname)
            .add_class(2, 2000, 0, str_nodename)
            // HashMap class dump: size(Int=10),
            // table(Obj=2)
            .add_class_dump(1000, 0, 4 + id_size, &[(str_size, 10), (str_table, 2)])
            // Node class dump: key(Obj=2),
            // value(Obj=2), next(Obj=2)
            .add_class_dump(
                2000,
                0,
                id_size * 3,
                &[(str_key, 2), (str_value, 2), (str_next, 2)],
            )
            // HashMap instance
            .add_instance(0x100, 0, 1000, &hm_data)
            // Table: [0, node1(0x200), 0, node2(0x300)]
            .add_object_array(0x500, 0, 2000, &[0, 0x200, 0, 0x300])
            // Node instances
            .add_instance(0x200, 0, 2000, &n1_data)
            .add_instance(0x300, 0, 2000, &n2_data)
            .build();

        let hfile = hfile_from_bytes(&bytes);
        let page = get_page(&hfile, 0x100, PaginationContext::new(0, 1000, None)).unwrap();
        assert_eq!(page.total_count, 2);
        assert_eq!(page.entries.len(), 2);
        // Keys should be ObjectRef
        assert!(page.entries[0].key.is_some());
        assert!(page.entries[1].key.is_some());
    }

    #[test]
    fn concurrent_hashmap_uses_val_field() {
        let id_size: u32 = 8;
        let str_size = 10u64;
        let str_table = 11u64;
        let str_key = 12u64;
        let str_val = 13u64; // "val" not "value"
        let str_next = 14u64;
        let str_cn = 15u64;
        let str_node_cn = 16u64;

        let mut chm_data = Vec::new();
        chm_data.extend_from_slice(&1i32.to_be_bytes()); // size = 1
        chm_data.extend_from_slice(&0x500u64.to_be_bytes()); // table

        let mut node_data = Vec::new();
        node_data.extend_from_slice(&0x10u64.to_be_bytes()); // key
        node_data.extend_from_slice(&0x20u64.to_be_bytes()); // val
        node_data.extend_from_slice(&0u64.to_be_bytes()); // next

        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", id_size)
            .add_string(str_size, "size")
            .add_string(str_table, "table")
            .add_string(str_key, "key")
            .add_string(str_val, "val")
            .add_string(str_next, "next")
            .add_string(str_cn, "java/util/concurrent/ConcurrentHashMap")
            .add_string(str_node_cn, "java/util/concurrent/ConcurrentHashMap$Node")
            .add_class(1, 1000, 0, str_cn)
            .add_class(2, 2000, 0, str_node_cn)
            .add_class_dump(1000, 0, 4 + id_size, &[(str_size, 10), (str_table, 2)])
            .add_class_dump(
                2000,
                0,
                id_size * 3,
                &[(str_key, 2), (str_val, 2), (str_next, 2)],
            )
            .add_instance(0x100, 0, 1000, &chm_data)
            .add_object_array(0x500, 0, 2000, &[0x200])
            .add_instance(0x200, 0, 2000, &node_data)
            .build();

        let hfile = hfile_from_bytes(&bytes);
        let page = get_page(&hfile, 0x100, PaginationContext::new(0, 1000, None)).unwrap();
        assert_eq!(page.total_count, 1);
        assert_eq!(page.entries.len(), 1);
        // Key and value must be resolved (non-null) via the "val" field
        assert!(matches!(
            page.entries[0].key,
            Some(FieldValue::ObjectRef { id: 0x10, .. })
        ));
        assert!(matches!(
            page.entries[0].value,
            FieldValue::ObjectRef { id: 0x20, .. }
        ));
    }

    #[test]
    fn linkedhashmap_delegates_to_hashmap() {
        let id_size: u32 = 8;
        let str_size = 10u64;
        let str_table = 11u64;
        let str_key = 12u64;
        let str_value = 13u64;
        let str_next = 14u64;
        let str_cn = 15u64;
        let str_node_cn = 16u64;

        let mut lhm_data = Vec::new();
        lhm_data.extend_from_slice(&1i32.to_be_bytes());
        lhm_data.extend_from_slice(&0x500u64.to_be_bytes());

        let mut node_data = Vec::new();
        node_data.extend_from_slice(&0x10u64.to_be_bytes());
        node_data.extend_from_slice(&0x20u64.to_be_bytes());
        node_data.extend_from_slice(&0u64.to_be_bytes());

        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", id_size)
            .add_string(str_size, "size")
            .add_string(str_table, "table")
            .add_string(str_key, "key")
            .add_string(str_value, "value")
            .add_string(str_next, "next")
            .add_string(str_cn, "java/util/LinkedHashMap")
            .add_string(str_node_cn, "java/util/LinkedHashMap$Entry")
            .add_class(1, 1000, 0, str_cn)
            .add_class(2, 2000, 0, str_node_cn)
            .add_class_dump(1000, 0, 4 + id_size, &[(str_size, 10), (str_table, 2)])
            .add_class_dump(
                2000,
                0,
                id_size * 3,
                &[(str_key, 2), (str_value, 2), (str_next, 2)],
            )
            .add_instance(0x100, 0, 1000, &lhm_data)
            .add_object_array(0x500, 0, 2000, &[0x200])
            .add_instance(0x200, 0, 2000, &node_data)
            .build();

        let hfile = hfile_from_bytes(&bytes);
        let page = get_page(&hfile, 0x100, PaginationContext::new(0, 1000, None)).unwrap();
        assert_eq!(page.total_count, 1);
        assert_eq!(page.entries.len(), 1);
        assert!(page.entries[0].key.is_some());
    }

    #[test]
    fn hashset_returns_keys_only() {
        let id_size: u32 = 8;
        let str_map = 10u64;
        let str_size = 11u64;
        let str_table = 12u64;
        let str_key = 13u64;
        let str_value = 14u64;
        let str_next = 15u64;
        let str_set_cn = 16u64;
        let str_map_cn = 17u64;
        let str_node_cn = 18u64;

        // HashSet instance: map=0x300
        let mut hs_data = Vec::new();
        hs_data.extend_from_slice(&0x300u64.to_be_bytes());

        // Backing HashMap instance: size=1, table=0x500
        let mut hm_data = Vec::new();
        hm_data.extend_from_slice(&1i32.to_be_bytes());
        hm_data.extend_from_slice(&0x500u64.to_be_bytes());

        // Node: key=0x10, value=0x20, next=0
        let mut node_data = Vec::new();
        node_data.extend_from_slice(&0x10u64.to_be_bytes());
        node_data.extend_from_slice(&0x20u64.to_be_bytes());
        node_data.extend_from_slice(&0u64.to_be_bytes());

        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", id_size)
            .add_string(str_map, "map")
            .add_string(str_size, "size")
            .add_string(str_table, "table")
            .add_string(str_key, "key")
            .add_string(str_value, "value")
            .add_string(str_next, "next")
            .add_string(str_set_cn, "java/util/HashSet")
            .add_string(str_map_cn, "java/util/HashMap")
            .add_string(str_node_cn, "java/util/HashMap$Node")
            .add_class(1, 1000, 0, str_set_cn)
            .add_class(2, 2000, 0, str_map_cn)
            .add_class(3, 3000, 0, str_node_cn)
            .add_class_dump(1000, 0, id_size, &[(str_map, 2)])
            .add_class_dump(2000, 0, 4 + id_size, &[(str_size, 10), (str_table, 2)])
            .add_class_dump(
                3000,
                0,
                id_size * 3,
                &[(str_key, 2), (str_value, 2), (str_next, 2)],
            )
            .add_instance(0x100, 0, 1000, &hs_data)
            .add_instance(0x300, 0, 2000, &hm_data)
            .add_object_array(0x500, 0, 3000, &[0x200])
            .add_instance(0x200, 0, 3000, &node_data)
            .build();

        let hfile = hfile_from_bytes(&bytes);
        let page = get_page(&hfile, 0x100, PaginationContext::new(0, 1000, None)).unwrap();
        assert_eq!(page.total_count, 1);
        assert_eq!(page.entries.len(), 1);
        // Set entry: no key, value = the HashMap key (0x10)
        assert!(page.entries[0].key.is_none());
        assert!(matches!(
            page.entries[0].value,
            FieldValue::ObjectRef { id: 0x10, .. }
        ));
    }

    /// Verifies that `get_page` on an Object[] with
    /// multiple instance references resolves them via
    /// O(1) positional reads (Story 11.4).
    #[test]
    fn get_page_object_array_resolves_instance_refs() {
        let id_size: u32 = 8;
        let str_cn = 50u64;

        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", id_size)
            .add_string(str_cn, "java/lang/Object")
            .add_class(1, 1000, 0, str_cn)
            .add_class_dump(1000, 0, 8, &[])
            .add_instance(0x10, 0, 1000, &[])
            .add_instance(0x20, 0, 1000, &[])
            .add_instance(0x30, 0, 1000, &[])
            .add_instance(0x40, 0, 1000, &[])
            .add_instance(0x50, 0, 1000, &[])
            .add_object_array(0xAA, 0, 1000, &[0x10, 0x20, 0x30, 0x40, 0x50])
            .build();

        let hfile = hfile_from_bytes(&bytes);

        let page = get_page(&hfile, 0xAA, PaginationContext::new(0, 5, None)).unwrap();
        assert_eq!(page.total_count, 5);
        assert_eq!(page.entries.len(), 5);

        for (i, entry) in page.entries.iter().enumerate() {
            assert!(
                matches!(entry.value, FieldValue::ObjectRef { .. }),
                "entry {i} must be ObjectRef, got {:?}",
                entry.value
            );
        }
    }
}

/// Story 11.4: O(1) object array pagination tests.
mod object_array_pagination {
    use super::*;

    #[test]
    fn try_object_array_mid_page() {
        let elements: Vec<u64> = (1..=10).collect();
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_object_array(0xA, 0, 100, &elements)
            .build();
        let hfile = hfile_from_bytes(&bytes);

        let page = get_page(&hfile, 0xA, PaginationContext::new(5, 3, None)).unwrap();
        assert_eq!(page.entries.len(), 3);
        assert_eq!(page.offset, 5);
        assert_eq!(page.total_count, 10);
        assert!(page.has_more);
    }

    #[test]
    fn try_object_array_beyond_end() {
        let elements: Vec<u64> = (1..=10).collect();
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_object_array(0xA, 0, 100, &elements)
            .build();
        let hfile = hfile_from_bytes(&bytes);

        let page = get_page(&hfile, 0xA, PaginationContext::new(8, 100, None)).unwrap();
        assert_eq!(page.entries.len(), 2);
        assert!(!page.has_more);
    }

    #[test]
    fn empty_object_array_paginate() {
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_object_array(0xA, 0, 100, &[])
            .build();
        let hfile = hfile_from_bytes(&bytes);

        let page = get_page(&hfile, 0xA, PaginationContext::new(0, 100, None)).unwrap();
        assert_eq!(page.entries.len(), 0);
        assert_eq!(page.total_count, 0);
        assert!(!page.has_more);
    }

    #[test]
    fn arraylist_size_less_than_capacity() {
        let id_size: u32 = 8;
        let str_size = 10u64;
        let str_ed = 11u64;
        let str_cn = 12u64;

        // Instance: size(Int=3) + elementData(Obj=0x500)
        let mut data = Vec::new();
        data.extend_from_slice(&3i32.to_be_bytes());
        data.extend_from_slice(&0x500u64.to_be_bytes());

        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", id_size)
            .add_string(str_size, "size")
            .add_string(str_ed, "elementData")
            .add_string(str_cn, "java/util/ArrayList")
            .add_class(1, 1000, 0, str_cn)
            .add_class_dump(1000, 0, 4 + id_size, &[(str_size, 10), (str_ed, 2)])
            .add_instance(0x100, 0, 1000, &data)
            // Backing array: 10 slots, only 3 used
            .add_object_array(0x500, 0, 100, &[0x10, 0x20, 0x30, 0, 0, 0, 0, 0, 0, 0])
            .build();

        let hfile = hfile_from_bytes(&bytes);
        let page = get_page(&hfile, 0x100, PaginationContext::new(0, 100, None)).unwrap();
        assert_eq!(page.total_count, 3);
        assert_eq!(page.entries.len(), 3);
        assert!(!page.has_more);
    }
}

/// Story 11.5: Skip-index integration tests for
/// variable-size collection pagination.
pub(crate) mod skip_index_integration {
    use super::*;
    use crate::pagination::skip_index::SkipIndex;

    /// Builds a LinkedList with `n` nodes.
    ///
    /// Node IDs: 0x200, 0x201, …, 0x200 + (n-1).
    /// Item IDs: 0x10, 0x11, …
    pub(crate) fn build_linked_list_n(n: usize) -> Vec<u8> {
        let id_size: u32 = 8;
        let str_size = 10u64;
        let str_first = 11u64;
        let str_last = 12u64;
        let str_item = 13u64;
        let str_next = 14u64;
        let str_prev = 15u64;
        let str_cn = 16u64;
        let str_node_cn = 17u64;

        let first_node = if n > 0 { 0x200u64 } else { 0 };
        let last_node = if n > 0 { 0x200u64 + (n as u64 - 1) } else { 0 };

        let mut ll_data = Vec::new();
        ll_data.extend_from_slice(&(n as i32).to_be_bytes());
        ll_data.extend_from_slice(&first_node.to_be_bytes());
        ll_data.extend_from_slice(&last_node.to_be_bytes());

        let mut builder = HprofTestBuilder::new("JAVA PROFILE 1.0.2", id_size)
            .add_string(str_size, "size")
            .add_string(str_first, "first")
            .add_string(str_last, "last")
            .add_string(str_item, "item")
            .add_string(str_next, "next")
            .add_string(str_prev, "prev")
            .add_string(str_cn, "java/util/LinkedList")
            .add_string(str_node_cn, "java/util/LinkedList$Node")
            .add_class(1, 1000, 0, str_cn)
            .add_class(2, 2000, 0, str_node_cn)
            .add_class_dump(
                1000,
                0,
                4 + id_size * 2,
                &[(str_size, 10), (str_first, 2), (str_last, 2)],
            )
            .add_class_dump(
                2000,
                0,
                id_size * 3,
                &[(str_item, 2), (str_next, 2), (str_prev, 2)],
            )
            .add_instance(0x100, 0, 1000, &ll_data);

        for i in 0..n {
            let node_id = 0x200u64 + i as u64;
            let item_id = 0x10u64 + i as u64;
            let next_id = if i + 1 < n {
                0x200u64 + (i + 1) as u64
            } else {
                0u64
            };
            let prev_id = if i > 0 {
                0x200u64 + (i - 1) as u64
            } else {
                0u64
            };
            let mut node_data = Vec::new();
            node_data.extend_from_slice(&item_id.to_be_bytes());
            node_data.extend_from_slice(&next_id.to_be_bytes());
            node_data.extend_from_slice(&prev_id.to_be_bytes());
            builder = builder.add_instance(node_id, 0, 2000, &node_data);
        }

        builder.build()
    }

    /// Builds a HashMap with `n` entries, each in its own
    /// slot (no chaining). `pct_empty` controls the
    /// percentage of empty slots (0.0 = none, 0.5 = 50%).
    pub(crate) fn build_hashmap_n(n: usize, pct_empty: f64) -> Vec<u8> {
        let id_size: u32 = 8;
        let str_size = 10u64;
        let str_table = 11u64;
        let str_key = 12u64;
        let str_value = 13u64;
        let str_next = 14u64;
        let str_cn = 15u64;
        let str_node_cn = 16u64;

        // Calculate table size to achieve desired empty %
        let total_slots = if pct_empty > 0.0 {
            (n as f64 / (1.0 - pct_empty)).ceil() as usize
        } else {
            n
        };

        let mut table: Vec<u64> = vec![0; total_slots];
        // Place entries evenly across the table
        let step = total_slots.checked_div(n).unwrap_or(1);
        for i in 0..n {
            let slot = (i * step).min(total_slots - 1);
            table[slot] = 0x200u64 + i as u64;
        }

        let mut hm_data = Vec::new();
        hm_data.extend_from_slice(&(n as i32).to_be_bytes());
        hm_data.extend_from_slice(&0x500u64.to_be_bytes());

        let mut builder = HprofTestBuilder::new("JAVA PROFILE 1.0.2", id_size)
            .add_string(str_size, "size")
            .add_string(str_table, "table")
            .add_string(str_key, "key")
            .add_string(str_value, "value")
            .add_string(str_next, "next")
            .add_string(str_cn, "java/util/HashMap")
            .add_string(str_node_cn, "java/util/HashMap$Node")
            .add_class(1, 1000, 0, str_cn)
            .add_class(2, 2000, 0, str_node_cn)
            .add_class_dump(1000, 0, 4 + id_size, &[(str_size, 10), (str_table, 2)])
            .add_class_dump(
                2000,
                0,
                id_size * 3,
                &[(str_key, 2), (str_value, 2), (str_next, 2)],
            )
            .add_instance(0x100, 0, 1000, &hm_data)
            .add_object_array(0x500, 0, 2000, &table);

        for i in 0..n {
            let node_id = 0x200u64 + i as u64;
            let key_id = 0x1000u64 + i as u64;
            let val_id = 0x2000u64 + i as u64;
            let mut node_data = Vec::new();
            node_data.extend_from_slice(&key_id.to_be_bytes());
            node_data.extend_from_slice(&val_id.to_be_bytes());
            node_data.extend_from_slice(&0u64.to_be_bytes()); // next=0
            builder = builder.add_instance(node_id, 0, 2000, &node_data);
        }

        builder.build()
    }

    // -- Test 5.2: LinkedList skip-index integration --

    #[test]
    fn linked_list_skip_index_records_checkpoints() {
        let hfile = hfile_from_bytes(&build_linked_list_n(30));
        let mut si = SkipIndex::new(10);

        // Page 0: no skip-index needed
        let p0 = get_page(&hfile, 0x100, PaginationContext::new(0, 10, Some(&mut si))).unwrap();
        assert_eq!(p0.entries.len(), 10);
        assert_eq!(p0.offset, 0);

        // Page 2 (offset=20): walk from head, records
        // checkpoints at 0, 10, 20
        let p2 = get_page(&hfile, 0x100, PaginationContext::new(20, 10, Some(&mut si))).unwrap();
        assert_eq!(p2.entries.len(), 10);
        assert_eq!(p2.offset, 20);

        // Verify checkpoints recorded
        let (idx, _) = si.nearest_before(20).unwrap();
        assert_eq!(idx, 20);

        let (idx0, _) = si.nearest_before(5).unwrap();
        assert_eq!(idx0, 0);

        let (idx10, _) = si.nearest_before(15).unwrap();
        assert_eq!(idx10, 10);

        // Verify content matches full sequential traversal
        let full = get_page(&hfile, 0x100, PaginationContext::new(0, 30, None)).unwrap();
        for (i, entry) in p2.entries.iter().enumerate() {
            assert_eq!(
                entry.value,
                full.entries[20 + i].value,
                "mismatch at index {}",
                20 + i
            );
        }
    }

    // -- Test 5.3: HashMap skip-index integration --

    #[test]
    fn hashmap_skip_index_records_checkpoints() {
        let hfile = hfile_from_bytes(&build_hashmap_n(30, 0.0));
        let mut si = SkipIndex::new(10);

        let p0 = get_page(&hfile, 0x100, PaginationContext::new(0, 10, Some(&mut si))).unwrap();
        assert_eq!(p0.entries.len(), 10);

        let p2 = get_page(&hfile, 0x100, PaginationContext::new(20, 10, Some(&mut si))).unwrap();
        assert_eq!(p2.entries.len(), 10);
        assert_eq!(p2.offset, 20);

        // Verify content matches full traversal
        let full = get_page(&hfile, 0x100, PaginationContext::new(0, 30, None)).unwrap();
        for (i, entry) in p2.entries.iter().enumerate() {
            assert_eq!(
                entry.key,
                full.entries[20 + i].key,
                "key mismatch at index {}",
                20 + i
            );
        }
    }

    // -- Test 5.6: Empty LinkedList --

    #[test]
    fn empty_linked_list_with_skip_index() {
        let hfile = hfile_from_bytes(&build_linked_list_n(0));
        let mut si = SkipIndex::new(10);
        let page = get_page(&hfile, 0x100, PaginationContext::new(0, 10, Some(&mut si))).unwrap();
        assert_eq!(page.entries.len(), 0);
        assert_eq!(page.total_count, 0);
    }

    // -- Test 5.7: Offset beyond known checkpoints --

    #[test]
    fn offset_beyond_known_checkpoints_falls_back() {
        let hfile = hfile_from_bytes(&build_linked_list_n(30));
        let mut si = SkipIndex::new(10);

        // Build partial skip-index (up to entry 20)
        let _ = get_page(&hfile, 0x100, PaginationContext::new(20, 10, Some(&mut si)));

        // Now request offset=25, which is beyond
        // checkpoint 20 but below 30 — should resume
        // from checkpoint 20
        let page = get_page(&hfile, 0x100, PaginationContext::new(25, 5, Some(&mut si))).unwrap();
        assert_eq!(page.entries.len(), 5);
        assert_eq!(page.offset, 25);

        // Verify content
        let full = get_page(&hfile, 0x100, PaginationContext::new(0, 30, None)).unwrap();
        for (i, entry) in page.entries.iter().enumerate() {
            assert_eq!(
                entry.value,
                full.entries[25 + i].value,
                "mismatch at index {}",
                25 + i
            );
        }
    }

    // -- Test 5.9: HashMap with 50% empty slots --

    #[test]
    fn hashmap_50pct_empty_slots() {
        let hfile = hfile_from_bytes(&build_hashmap_n(30, 0.5));
        let mut si = SkipIndex::new(10);

        // First pass: build partial index
        let p2 = get_page(&hfile, 0x100, PaginationContext::new(20, 10, Some(&mut si))).unwrap();
        assert_eq!(p2.entries.len(), 10);
        assert_eq!(p2.offset, 20);

        // Verify resuming from checkpoint returns correct
        // entries
        let full = get_page(&hfile, 0x100, PaginationContext::new(0, 30, None)).unwrap();
        for (i, entry) in p2.entries.iter().enumerate() {
            assert_eq!(
                entry.key,
                full.entries[20 + i].key,
                "key mismatch at index {}",
                20 + i
            );
        }
    }

    // -- Test 5.10: Partial skip-index extension --

    #[test]
    fn partial_skip_index_extension() {
        let hfile = hfile_from_bytes(&build_linked_list_n(50));
        let mut si = SkipIndex::new(10);

        // Call 1: page 0 → no skip-index changes
        // (no checkpoints recorded beyond what the
        // walk covers)
        let p0 = get_page(&hfile, 0x100, PaginationContext::new(0, 10, Some(&mut si))).unwrap();
        assert_eq!(p0.entries.len(), 10);
        // Skip-index must have checkpoint at 0 from the walk
        assert!(
            si.nearest_before(0).is_some(),
            "checkpoint 0 must be recorded after page 0 walk"
        );

        // Call 2: offset=20 → walk from head (or
        // checkpoint), records checkpoints at 0,10,20
        let p2 = get_page(&hfile, 0x100, PaginationContext::new(20, 10, Some(&mut si))).unwrap();
        assert_eq!(p2.entries.len(), 10);
        assert!(!si.is_complete());

        // Verify 3 checkpoints (0, 10, 20)
        assert!(si.nearest_before(5).is_some());
        assert!(si.nearest_before(15).is_some());
        assert!(si.nearest_before(25).is_some());

        // Call 3: offset=40 → resume from checkpoint 20,
        // records 30, 40
        let p4 = get_page(&hfile, 0x100, PaginationContext::new(40, 10, Some(&mut si))).unwrap();
        assert_eq!(p4.entries.len(), 10);
        assert_eq!(p4.offset, 40);

        // Verify 5 checkpoints (0, 10, 20, 30, 40)
        let (idx, _) = si.nearest_before(35).unwrap();
        assert_eq!(idx, 30);
        let (idx, _) = si.nearest_before(45).unwrap();
        assert_eq!(idx, 40);

        // Call 4: offset=40 again → reaches end,
        // mark_complete
        let p4b = get_page(&hfile, 0x100, PaginationContext::new(40, 10, Some(&mut si))).unwrap();
        assert_eq!(p4b.entries.len(), 10);
        assert!(si.is_complete());

        // Verify content matches full traversal
        let full = get_page(&hfile, 0x100, PaginationContext::new(0, 50, None)).unwrap();
        for (i, entry) in p4.entries.iter().enumerate() {
            assert_eq!(
                entry.value,
                full.entries[40 + i].value,
                "mismatch at index {}",
                40 + i
            );
        }
    }

    // -- Test 5.8: LinkedList with cycle --

    /// Builds a LinkedList with `n` nodes where node at
    /// `cycle_from` links back to node at `cycle_to`.
    pub(super) fn build_linked_list_with_cycle(
        n: usize,
        cycle_from: usize,
        cycle_to: usize,
    ) -> Vec<u8> {
        let id_size: u32 = 8;
        let str_size = 10u64;
        let str_first = 11u64;
        let str_last = 12u64;
        let str_item = 13u64;
        let str_next = 14u64;
        let str_prev = 15u64;
        let str_cn = 16u64;
        let str_node_cn = 17u64;

        let mut ll_data = Vec::new();
        ll_data.extend_from_slice(&(n as i32).to_be_bytes());
        ll_data.extend_from_slice(&0x200u64.to_be_bytes()); // first
        ll_data.extend_from_slice(&(0x200u64 + (n - 1) as u64).to_be_bytes()); // last

        let mut builder = HprofTestBuilder::new("JAVA PROFILE 1.0.2", id_size)
            .add_string(str_size, "size")
            .add_string(str_first, "first")
            .add_string(str_last, "last")
            .add_string(str_item, "item")
            .add_string(str_next, "next")
            .add_string(str_prev, "prev")
            .add_string(str_cn, "java/util/LinkedList")
            .add_string(str_node_cn, "java/util/LinkedList$Node")
            .add_class(1, 1000, 0, str_cn)
            .add_class(2, 2000, 0, str_node_cn)
            .add_class_dump(
                1000,
                0,
                4 + id_size * 2,
                &[(str_size, 10), (str_first, 2), (str_last, 2)],
            )
            .add_class_dump(
                2000,
                0,
                id_size * 3,
                &[(str_item, 2), (str_next, 2), (str_prev, 2)],
            )
            .add_instance(0x100, 0, 1000, &ll_data);

        for i in 0..n {
            let node_id = 0x200u64 + i as u64;
            let item_id = 0x10u64 + i as u64;
            let next_id = if i == cycle_from {
                // Cycle: link back to cycle_to
                0x200u64 + cycle_to as u64
            } else if i + 1 < n {
                0x200u64 + (i + 1) as u64
            } else {
                0u64
            };
            let mut node_data = Vec::new();
            node_data.extend_from_slice(&item_id.to_be_bytes());
            node_data.extend_from_slice(&next_id.to_be_bytes());
            node_data.extend_from_slice(&0u64.to_be_bytes()); // prev
            builder = builder.add_instance(node_id, 0, 2000, &node_data);
        }

        builder.build()
    }

    #[test]
    fn linked_list_cycle_full_traversal() {
        // 15 nodes, cycle: node 12 → node 5
        let hfile = hfile_from_bytes(&build_linked_list_with_cycle(15, 12, 5));
        let page = get_page(&hfile, 0x100, PaginationContext::new(0, 100, None)).unwrap();
        // visited detects cycle at node 5 revisit
        // → stops at 13 entries (0..12 inclusive)
        assert!(page.entries.len() <= 15);
        assert!(page.entries.len() >= 13);
    }

    #[test]
    fn linked_list_cycle_resumed_walk_degrades_to_correct_slice() {
        use crate::runtime_warning::DegradedRegistry;
        let hfile = hfile_from_bytes(&build_linked_list_with_cycle(15, 12, 5));
        let mut si = SkipIndex::new(10);
        let degraded = DegradedRegistry::default();

        let _ = get_page(
            &hfile,
            0x100,
            PaginationContext::new(0, 11, Some(&mut si)).with_degraded(&degraded),
        );
        let full = get_page(&hfile, 0x100, PaginationContext::new(0, 100, None)).unwrap();
        let p1 = get_page(
            &hfile,
            0x100,
            PaginationContext::new(10, 5, Some(&mut si)).with_degraded(&degraded),
        )
        .unwrap();

        for (i, e) in p1.entries.iter().enumerate() {
            assert_eq!(e.value, full.entries[10 + i].value);
        }
        assert!(degraded.contains(0x100));
    }

    // -- Test 6.5: Skip-index activation smoke test --

    #[test]
    fn skip_index_activation_smoke_test() {
        let hfile = hfile_from_bytes(&build_linked_list_n(30));
        let mut si = SkipIndex::new(10);

        // Build skip-index via offset=20
        let _ = get_page(&hfile, 0x100, PaginationContext::new(20, 10, Some(&mut si)));

        // Verify the skip-index was actually populated
        let result = si.nearest_before(20);
        assert!(result.is_some(), "skip-index should have a checkpoint ≤ 20");
        let (idx, _) = result.unwrap();
        assert_eq!(idx, 20, "nearest checkpoint before 20 should be 20");
    }
}

mod degraded_collection {
    use super::skip_index_integration::build_linked_list_with_cycle;
    use super::*;
    use crate::runtime_warning::{DegradedRegistry, RuntimeWarningLog};
    use hprof_api::RuntimeWarning;

    /// A resumed LinkedList walk that hits a cycle degrades gracefully: it
    /// re-walks from the head, returns the correct from-head slice, marks the
    /// collection degraded, and warns exactly once.
    #[test]
    fn linked_list_resume_cycle_degrades_and_rewalks() {
        // 15 nodes, node 12 → node 5. Checkpoint at 10 lands inside the cycle's
        // reach; resuming from 10 re-enters node 5 and detects the cycle.
        let hfile = hfile_from_bytes(&build_linked_list_with_cycle(15, 12, 5));
        let mut si = SkipIndex::new(10);
        let log = RuntimeWarningLog::default();
        let degraded = DegradedRegistry::default();

        // Prime checkpoints 0 and 10.
        let _ = get_page(
            &hfile,
            0x100,
            PaginationContext::new(0, 11, Some(&mut si))
                .with_warnings(&log)
                .with_degraded(&degraded),
        );

        let full = get_page(&hfile, 0x100, PaginationContext::new(0, 100, None)).unwrap();

        let resumed = get_page(
            &hfile,
            0x100,
            PaginationContext::new(10, 5, Some(&mut si))
                .with_warnings(&log)
                .with_degraded(&degraded),
        )
        .unwrap();

        // From-head re-walk yields the ground-truth slice, no duplicates.
        for (i, e) in resumed.entries.iter().enumerate() {
            assert_eq!(e.value, full.entries[10 + i].value, "value at {}", 10 + i);
        }
        assert!(degraded.contains(0x100));
        assert_eq!(
            log.snapshot(),
            vec![RuntimeWarning::DegradedCollection {
                collection_id: 0x100
            }]
        );
    }

    #[test]
    fn degraded_registry_marks_once_and_caps() {
        let reg = DegradedRegistry::default();
        assert!(reg.mark(7));
        assert!(!reg.mark(7), "second mark of same id is not the first");
        assert!(reg.contains(7));
    }

    /// L2 final review Critical: a HEALTHY HashMap (declared == real node count)
    /// resumed to its true last entry must NOT be flagged degraded.
    /// `MapPageSink::on_node` used to break unconditionally on `seen >=
    /// max_entries`, setting `reached_bound = true` even when the current node is
    /// the map's natural last entry (`next == 0`) — tripping the D3 resume-degrade
    /// guard (`checkpoint_index > 0 && reached_bound`) on a perfectly intact map.
    /// The fix mirrors `ListPageSink`'s peek: a bound/window hit on a
    /// bucket-ending node (`next == 0`) lets `walk_chain` report `Ended` so
    /// `walk_slots` can tell a true map-end from a corrupt-metadata overrun.
    #[test]
    fn hash_map_healthy_resume_to_end_does_not_degrade() {
        let bytes = build_hash_map_fixture_sized(30, 30);
        let hfile = hfile_from_bytes(&bytes);
        let mut si = SkipIndex::new(10);
        let log = RuntimeWarningLog::default();
        let degraded = DegradedRegistry::default();

        // Prime checkpoints 0, 10, 20.
        let _ = get_page(
            &hfile,
            0x100,
            PaginationContext::new(0, 25, Some(&mut si))
                .with_warnings(&log)
                .with_degraded(&degraded),
        );

        let full = get_page(&hfile, 0x100, PaginationContext::new(0, 30, None)).unwrap();

        let resumed = get_page(
            &hfile,
            0x100,
            PaginationContext::new(20, 10, Some(&mut si))
                .with_warnings(&log)
                .with_degraded(&degraded),
        )
        .unwrap();

        assert_eq!(resumed.entries.len(), 10);
        for (i, e) in resumed.entries.iter().enumerate() {
            assert_eq!(e.value, full.entries[20 + i].value, "value at {}", 20 + i);
            assert_eq!(e.key, full.entries[20 + i].key, "key at {}", 20 + i);
        }
        assert!(
            !degraded.contains(0x100),
            "a healthy resume-to-end must not be flagged degraded"
        );
        assert!(
            log.snapshot().is_empty(),
            "a healthy resume-to-end must not warn"
        );
    }
}

// ── Story 11.6: Batch pre-resolution tests ──
mod batch_pre_resolution {
    use super::skip_index_integration::{build_hashmap_n, build_linked_list_n};
    use super::*;

    // -- Task 4.2: HashMap batch test --

    #[test]
    fn hashmap_30_entries_caches_head_node_ids() {
        let hfile = hfile_from_bytes(&build_hashmap_n(30, 0.0));

        let page = get_page(&hfile, 0x100, PaginationContext::new(0, 10, None)).unwrap();
        assert_eq!(page.entries.len(), 10);

        // All 30 head node IDs should be cached
        for i in 0..30u64 {
            let node_id = 0x200 + i;
            assert!(
                hfile.index.contains_offset(&node_id),
                "head node 0x{node_id:X} must be cached"
            );
        }
    }

    // -- Task 4.2b: BATCH_THRESHOLD boundary --

    // Note: the BATCH_THRESHOLD boundary tests below cannot
    // verify *which path* was taken (batch vs. individual)
    // without mocking, which is forbidden. Instead they
    // verify the observable contract: all walked node IDs
    // end up in instance_offsets (Task 1 individual caching
    // guarantees this below threshold; batch guarantees it
    // at or above). Correct page content is also checked.

    #[test]
    fn hashmap_below_threshold_all_nodes_cached() {
        let hfile = hfile_from_bytes(&build_hashmap_n(15, 0.0));

        // Request all 15 entries (limit == n)
        let page = get_page(&hfile, 0x100, PaginationContext::new(0, 15, None)).unwrap();
        assert_eq!(page.total_count, 15);
        assert_eq!(page.entries.len(), 15);
        assert!(!page.has_more);

        // All 15 head nodes walked → all cached
        // (via Task 1 individual find_instance + offset
        // caching; BATCH_THRESHOLD=16 not triggered).
        for i in 0..15u64 {
            let node_id = 0x200 + i;
            assert!(
                hfile.index.contains_offset(&node_id),
                "node 0x{node_id:X} must be cached"
            );
        }
    }

    #[test]
    fn hashmap_at_threshold_all_nodes_cached() {
        let hfile = hfile_from_bytes(&build_hashmap_n(16, 0.0));

        // Request page of 10; 6 remaining (has_more=true)
        let page = get_page(&hfile, 0x100, PaginationContext::new(0, 10, None)).unwrap();
        assert_eq!(page.total_count, 16);
        assert_eq!(page.entries.len(), 10);
        assert!(page.has_more);

        // All 16 head node IDs cached (BATCH_THRESHOLD=16
        // triggers batch pre-resolution before the walk).
        for i in 0..16u64 {
            let node_id = 0x200 + i;
            assert!(
                hfile.index.contains_offset(&node_id),
                "node 0x{node_id:X} must be cached"
            );
        }
    }

    // -- Task 4.2c: HashSet inheritance --

    fn build_hash_set_n(n: usize) -> Vec<u8> {
        let id_size: u32 = 8;
        let str_size = 10u64;
        let str_table = 11u64;
        let str_key = 12u64;
        let str_value = 13u64;
        let str_next = 14u64;
        let str_cn = 15u64;
        let str_node_cn = 16u64;
        let str_map = 18u64;
        let str_set_cn = 19u64;

        let mut table: Vec<u64> = Vec::with_capacity(n);
        for i in 0..n {
            table.push(0x200u64 + i as u64);
        }

        // Backing HashMap instance data: size + table ref
        let mut hm_data = Vec::new();
        hm_data.extend_from_slice(&(n as i32).to_be_bytes());
        hm_data.extend_from_slice(&0x500u64.to_be_bytes());

        // HashSet instance data: map ref
        let mut set_data = Vec::new();
        set_data.extend_from_slice(&0x400u64.to_be_bytes());

        let mut builder = HprofTestBuilder::new("JAVA PROFILE 1.0.2", id_size)
            .add_string(str_size, "size")
            .add_string(str_table, "table")
            .add_string(str_key, "key")
            .add_string(str_value, "value")
            .add_string(str_next, "next")
            .add_string(str_cn, "java/util/HashMap")
            .add_string(str_node_cn, "java/util/HashMap$Node")
            .add_string(str_map, "map")
            .add_string(str_set_cn, "java/util/HashSet")
            .add_class(1, 1000, 0, str_cn)
            .add_class(2, 2000, 0, str_node_cn)
            .add_class(3, 3000, 0, str_set_cn)
            .add_class_dump(1000, 0, 4 + id_size, &[(str_size, 10), (str_table, 2)])
            .add_class_dump(
                2000,
                0,
                id_size * 3,
                &[(str_key, 2), (str_value, 2), (str_next, 2)],
            )
            .add_class_dump(3000, 0, id_size, &[(str_map, 2)])
            // HashSet 0x100 → map 0x400 → table 0x500
            .add_instance(0x100, 0, 3000, &set_data)
            .add_instance(0x400, 0, 1000, &hm_data)
            .add_object_array(0x500, 0, 2000, &table);

        for i in 0..n {
            let node_id = 0x200u64 + i as u64;
            let key_id = 0x1000u64 + i as u64;
            let val_id = 0x2000u64 + i as u64;
            let mut node_data = Vec::new();
            node_data.extend_from_slice(&key_id.to_be_bytes());
            node_data.extend_from_slice(&val_id.to_be_bytes());
            node_data.extend_from_slice(&0u64.to_be_bytes());
            builder = builder.add_instance(node_id, 0, 2000, &node_data);
        }

        builder.build()
    }

    #[test]
    fn hashset_inherits_batch_from_hashmap() {
        let hfile = hfile_from_bytes(&build_hash_set_n(20));

        let page = get_page(&hfile, 0x100, PaginationContext::new(0, 10, None)).unwrap();
        assert_eq!(page.entries.len(), 10);

        // HashSet → HashMap → extract_hash_map_full
        // All 20 head node IDs should be cached
        for i in 0..20u64 {
            let node_id = 0x200 + i;
            assert!(
                hfile.index.contains_offset(&node_id),
                "HashSet head node 0x{node_id:X} \
                 must be cached via inherited batch"
            );
        }
    }

    // -- Task 4.3: LinkedList caching test --

    #[test]
    fn linked_list_caches_walked_node_ids() {
        let hfile = hfile_from_bytes(&build_linked_list_n(20));

        // Walk all 20 nodes in one page
        let _p1 = get_page(&hfile, 0x100, PaginationContext::new(0, 20, None)).unwrap();

        // After first visit, all walked nodes cached
        // (Task 1 find_instance offset caching)
        for i in 0..20u64 {
            let node_id = 0x200 + i;
            assert!(
                hfile.index.contains_offset(&node_id),
                "LL node 0x{node_id:X} must be cached"
            );
        }

        let before_len = hfile.index.offset_count();

        // Second call — no new entries added
        let _p2 = get_page(&hfile, 0x100, PaginationContext::new(0, 20, None)).unwrap();

        let after_len = hfile.index.offset_count();
        assert_eq!(
            before_len, after_len,
            "second visit must not add new entries"
        );
    }

    // -- Task 4.3c: find_instance return type test --
    // (covered by find_instance_returns_valid_offset
    //  in hprof_file.rs builder_tests)
}

#[test]
fn collection_extractors_are_registered_collections() {
    for &(name, _) in COLLECTION_EXTRACTORS {
        assert!(
            crate::collection_registry::is_collection(name),
            "Extractor {name} missing from collection_registry"
        );
    }
}

/// `has_more` must follow the chain actually walked, not the declared `size`.
mod truthful_pagination {
    use super::*;
    use crate::runtime_warning::RuntimeWarningLog;
    use hprof_api::RuntimeWarning;

    #[test]
    fn linked_list_shorter_than_size_terminates_and_caps_total() {
        let bytes = build_linked_list_fixture_sized(10, 6);
        let hfile = hfile_from_bytes(&bytes);

        let page = get_page(&hfile, 0x100, PaginationContext::new(5, 5, None)).unwrap();

        assert_eq!(page.entries.len(), 1, "only node 6 remains past offset 5");
        assert_eq!(
            page.total_count, 6,
            "declared 10 must be capped to the 6 observed"
        );
        assert!(
            !page.has_more,
            "the chain ended: a `while has_more` loop must terminate"
        );
    }

    #[test]
    fn linked_list_shorter_than_size_emits_one_warning() {
        let bytes = build_linked_list_fixture_sized(10, 6);
        let hfile = hfile_from_bytes(&bytes);
        let log = RuntimeWarningLog::default();

        for offset in [0usize, 5] {
            let ctx = PaginationContext::new(offset, 5, None).with_warnings(&log);
            get_page(&hfile, 0x100, ctx).unwrap();
        }

        assert_eq!(
            log.snapshot(),
            vec![RuntimeWarning::ChainShorterThanSize {
                collection_id: 0x100,
                declared: 10,
                observed: 6,
            }],
            "one warning per collection, not per page"
        );
    }

    #[test]
    fn linked_list_page_filled_early_keeps_has_more() {
        let bytes = build_linked_list_fixture_sized(10, 10);
        let hfile = hfile_from_bytes(&bytes);
        let log = RuntimeWarningLog::default();

        let ctx = PaginationContext::new(0, 4, None).with_warnings(&log);
        let page = get_page(&hfile, 0x100, ctx).unwrap();

        assert_eq!(page.entries.len(), 4);
        assert_eq!(page.total_count, 10);
        assert!(page.has_more, "stopping on a full page is not exhaustion");
        assert!(
            log.snapshot().is_empty(),
            "an intact chain warns about nothing"
        );
    }

    /// ENG-07: a deep page keeps only the window, but the entries it shows are
    /// still exactly the ground-truth slice — discarding pre-window items must
    /// not shift indices.
    #[test]
    fn linked_list_deep_page_matches_ground_truth_slice() {
        let bytes = build_linked_list_fixture_sized(50, 50);
        let hfile = hfile_from_bytes(&bytes);

        let full = get_page(&hfile, 0x100, PaginationContext::new(0, 50, None)).unwrap();
        let deep = get_page(&hfile, 0x100, PaginationContext::new(40, 5, None)).unwrap();

        assert_eq!(deep.entries.len(), 5);
        assert_eq!(deep.offset, 40);
        for (i, e) in deep.entries.iter().enumerate() {
            assert_eq!(e.index, 40 + i);
            assert_eq!(e.value, full.entries[40 + i].value, "value at {}", 40 + i);
        }
    }

    /// Offset past the real end: empty window, `offset` clamped to the observed
    /// count, `has_more` false, total capped, one warning.
    #[test]
    fn linked_list_offset_past_end_is_empty_and_exhausted() {
        let bytes = build_linked_list_fixture_sized(10, 6);
        let hfile = hfile_from_bytes(&bytes);
        let log = RuntimeWarningLog::default();

        let ctx = PaginationContext::new(20, 5, None).with_warnings(&log);
        let page = get_page(&hfile, 0x100, ctx).unwrap();

        assert!(page.entries.is_empty());
        assert_eq!(page.offset, 6, "offset clamps to observed");
        assert_eq!(page.total_count, 6);
        assert!(!page.has_more);
        assert_eq!(log.snapshot().len(), 1);
    }

    #[test]
    fn engine_get_page_routes_warnings_to_metrics() {
        use crate::{Engine, EngineConfig};
        use hprof_api::{CollectionBrowser, EngineMetrics};

        let bytes = build_linked_list_fixture_sized(10, 6);
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(&bytes).unwrap();
        tmp.flush().unwrap();
        let engine = Engine::from_file(tmp.path(), &EngineConfig::default()).unwrap();

        let page = engine.get_page(0x100, 0, 100).unwrap();

        assert!(!page.has_more);
        assert_eq!(engine.runtime_warning_seq(), 1);
        assert_eq!(
            engine.runtime_warnings(),
            vec![RuntimeWarning::ChainShorterThanSize {
                collection_id: 0x100,
                declared: 10,
                observed: 6,
            }]
        );
    }

    #[test]
    fn hash_map_shorter_than_size_terminates_and_caps_total() {
        let bytes = build_hash_map_fixture_sized(10, 6);
        let hfile = hfile_from_bytes(&bytes);
        let log = RuntimeWarningLog::default();

        let ctx = PaginationContext::new(5, 5, None).with_warnings(&log);
        let page = get_page(&hfile, 0x100, ctx).unwrap();

        assert_eq!(page.entries.len(), 1);
        assert_eq!(page.total_count, 6);
        assert!(!page.has_more);
        assert_eq!(
            log.snapshot(),
            vec![RuntimeWarning::ChainShorterThanSize {
                collection_id: 0x100,
                declared: 10,
                observed: 6,
            }]
        );
    }

    /// A HashSet backed by a short map must warn under the *set's* object id,
    /// not the backing map's, and propagate the capped total and `has_more`.
    #[test]
    fn hash_set_shorter_than_size_warns_with_set_id() {
        let bytes = build_hash_set_fixture_sized(10, 6);
        let hfile = hfile_from_bytes(&bytes);
        let log = RuntimeWarningLog::default();

        let ctx = PaginationContext::new(0, 100, None).with_warnings(&log);
        let page = get_page(&hfile, 0x100, ctx).unwrap();

        assert_eq!(page.entries.len(), 6);
        assert_eq!(page.total_count, 6, "declared 10 capped to the 6 observed");
        assert!(!page.has_more);
        assert_eq!(
            log.snapshot(),
            vec![RuntimeWarning::ChainShorterThanSize {
                collection_id: 0x100,
                declared: 10,
                observed: 6,
            }],
            "the warning must carry the set's id, not the backing map's 0x300"
        );
    }

    /// L2 final review Important twin of the resume-degrade Critical: from-head,
    /// a HashMap whose real chain is shorter than declared, paginated so the
    /// window fills exactly at the true end, must cap `total_count`, clear
    /// `has_more`, and warn `ChainShorterThanSize` — mirroring
    /// `linked_list_shorter_than_size_terminates_and_caps_total`. Before the
    /// `MapPageSink` peek fix the unconditional break at the bound reported
    /// `Halted` (not exhausted) even at the true last node, leaving
    /// `total_count` uncapped, `has_more` true, and no warning.
    #[test]
    fn hash_map_exact_fit_page_caps_total_and_warns() {
        let bytes = build_hash_map_fixture_sized(10, 8);
        let hfile = hfile_from_bytes(&bytes);
        let log = RuntimeWarningLog::default();

        let ctx = PaginationContext::new(0, 8, None).with_warnings(&log);
        let page = get_page(&hfile, 0x100, ctx).unwrap();

        assert_eq!(page.entries.len(), 8);
        assert_eq!(
            page.total_count, 8,
            "declared 10 must be capped to the 8 observed"
        );
        assert!(!page.has_more, "the map ended: pagination must terminate");
        assert_eq!(
            log.snapshot(),
            vec![RuntimeWarning::ChainShorterThanSize {
                collection_id: 0x100,
                declared: 10,
                observed: 8,
            }]
        );
    }

    #[test]
    fn hash_map_page_filled_early_keeps_has_more() {
        let bytes = build_hash_map_fixture_sized(10, 10);
        let hfile = hfile_from_bytes(&bytes);
        let log = RuntimeWarningLog::default();

        let ctx = PaginationContext::new(0, 4, None).with_warnings(&log);
        let page = get_page(&hfile, 0x100, ctx).unwrap();

        assert_eq!(page.entries.len(), 4);
        assert_eq!(page.total_count, 10);
        assert!(page.has_more);
        assert!(log.snapshot().is_empty());
    }

    /// ENG-07 for HashMap: a deep page keeps only the window and reports the
    /// correct indices/values.
    #[test]
    fn hash_map_deep_page_matches_ground_truth_slice() {
        let bytes = build_hash_map_fixture_sized(50, 50);
        let hfile = hfile_from_bytes(&bytes);

        let full = get_page(&hfile, 0x100, PaginationContext::new(0, 50, None)).unwrap();
        let deep = get_page(&hfile, 0x100, PaginationContext::new(40, 5, None)).unwrap();

        assert_eq!(deep.entries.len(), 5);
        assert_eq!(deep.offset, 40);
        for (i, e) in deep.entries.iter().enumerate() {
            assert_eq!(e.index, 40 + i);
            assert_eq!(e.value, full.entries[40 + i].value, "value at {}", 40 + i);
            assert_eq!(e.key, full.entries[40 + i].key, "key at {}", 40 + i);
        }
    }

    #[test]
    fn hash_map_offset_past_end_is_empty_and_exhausted() {
        let bytes = build_hash_map_fixture_sized(10, 6);
        let hfile = hfile_from_bytes(&bytes);
        let log = RuntimeWarningLog::default();

        let ctx = PaginationContext::new(20, 5, None).with_warnings(&log);
        let page = get_page(&hfile, 0x100, ctx).unwrap();

        assert!(page.entries.is_empty());
        assert_eq!(page.offset, 6);
        assert_eq!(page.total_count, 6);
        assert!(!page.has_more);
        assert_eq!(log.snapshot().len(), 1);
    }

    /// D6: `limit == 0` is a valid request. It yields no entries, and `has_more`
    /// answers the only question left: is anything at or past `offset`?
    #[test]
    fn limit_zero_yields_empty_page_with_offset_based_has_more() {
        let total = 5usize;
        let elements: Vec<u64> = (1..=total as u64).collect();
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_object_array(0xA, 0, 100, &elements)
            .build();
        let hfile = hfile_from_bytes(&bytes);

        for offset in [0, 1, total - 1, total, total + 1] {
            let page = get_page(&hfile, 0xA, PaginationContext::new(offset, 0, None)).unwrap();
            assert!(page.entries.is_empty(), "offset {offset}");
            assert_eq!(page.has_more, offset < total, "offset {offset}");
        }
    }

    #[test]
    fn offset_limit_matrix_never_reports_more_than_exists() {
        let total = 5usize;
        let elements: Vec<u64> = (1..=total as u64).collect();
        let bytes = HprofTestBuilder::new("JAVA PROFILE 1.0.2", 8)
            .add_object_array(0xA, 0, 100, &elements)
            .build();
        let hfile = hfile_from_bytes(&bytes);

        for offset in [0, 1, total - 1, total, total + 1] {
            for limit in [0, 1, total] {
                let ctx = PaginationContext::new(offset, limit, None);
                let page = get_page(&hfile, 0xA, ctx).unwrap();
                let shown = offset.min(total) + page.entries.len();
                assert_eq!(
                    page.entries.len(),
                    limit.min(total.saturating_sub(offset)),
                    "({offset}, {limit})"
                );
                assert_eq!(page.has_more, shown < total, "({offset}, {limit})");
            }
        }
    }

    #[test]
    fn linked_list_limit_zero_matches_offset_predicate() {
        let bytes = build_linked_list_fixture_sized(4, 4);
        let hfile = hfile_from_bytes(&bytes);

        for offset in [0usize, 1, 3, 4, 5] {
            let page = get_page(&hfile, 0x100, PaginationContext::new(offset, 0, None)).unwrap();
            assert!(page.entries.is_empty(), "offset {offset}");
            assert_eq!(page.has_more, offset < 4, "offset {offset}");
        }
    }

    /// Corrupt metadata: declared `size` 0 but the chain physically has nodes.
    /// The declared bound must cap the page to 0 entries so it stays consistent
    /// (`entries.len() <= total_count`), rather than leaking one node past the bound.
    #[test]
    fn linked_list_declared_zero_but_nonempty_yields_consistent_empty_page() {
        let bytes = build_linked_list_fixture_sized(0, 3);
        let hfile = hfile_from_bytes(&bytes);

        let page = get_page(&hfile, 0x100, PaginationContext::new(0, 10, None)).unwrap();

        assert!(
            page.entries.is_empty(),
            "declared 0 bounds the page to 0 entries"
        );
        assert_eq!(page.total_count, 0);
        assert!(!page.has_more);
    }

    /// HashMap counterpart of the LinkedList corruption case: declared `size` 0
    /// but the table holds nodes. The `max_entries` push-guard must bound the page
    /// to 0 entries so `entries.len() <= total_count` holds.
    #[test]
    fn hash_map_declared_zero_but_nonempty_yields_consistent_empty_page() {
        let bytes = build_hash_map_fixture_sized(0, 3);
        let hfile = hfile_from_bytes(&bytes);

        let page = get_page(&hfile, 0x100, PaginationContext::new(0, 10, None)).unwrap();

        assert!(
            page.entries.is_empty(),
            "declared 0 bounds the page to 0 entries"
        );
        assert_eq!(page.total_count, 0);
        assert!(!page.has_more);
    }

    #[test]
    fn hash_map_limit_zero_matches_offset_predicate() {
        let bytes = build_hash_map_fixture_sized(4, 4);
        let hfile = hfile_from_bytes(&bytes);

        for offset in [0usize, 1, 3, 4, 5] {
            let page = get_page(&hfile, 0x100, PaginationContext::new(offset, 0, None)).unwrap();
            assert!(page.entries.is_empty(), "offset {offset}");
            assert_eq!(page.has_more, offset < 4, "offset {offset}");
        }
    }

    /// MAJ-9: exactly one reachable entry, `limit == 0`, `offset == 0`. The lone
    /// node's natural end makes the walk `exhausted`, but nothing was delivered
    /// and `offset 0 < total 1` — `has_more` must stay `true` (D6). The
    /// `total == 1` matrix cell that the 4-node fixtures never exercised.
    #[test]
    fn linked_list_total_one_limit_zero_reports_more() {
        let bytes = build_linked_list_fixture_sized(1, 1);
        let hfile = hfile_from_bytes(&bytes);

        let page = get_page(&hfile, 0x100, PaginationContext::new(0, 0, None)).unwrap();

        assert!(page.entries.is_empty());
        assert_eq!(page.total_count, 1);
        assert!(
            page.has_more,
            "offset 0 < total 1: an entry remains to fetch"
        );
    }

    /// MAJ-9, HashMap twin: single-node table, `limit == 0`, `offset == 0`.
    #[test]
    fn hash_map_total_one_limit_zero_reports_more() {
        let bytes = build_hash_map_fixture_sized(1, 1);
        let hfile = hfile_from_bytes(&bytes);

        let page = get_page(&hfile, 0x100, PaginationContext::new(0, 0, None)).unwrap();

        assert!(page.entries.is_empty());
        assert_eq!(page.total_count, 1);
        assert!(
            page.has_more,
            "offset 0 < total 1: an entry remains to fetch"
        );
    }

    /// A page that fills before the walk runs out is *not* exhaustion. Declared
    /// 10 with 20 real nodes and `limit = 5`: the page fills at 5 (before the
    /// `max_iterations` cap of 10), so `has_more` stays true and nothing warns.
    /// This is the mutation sentinel for the `exhausted` derivation: wiring
    /// `exhausted` to `items.len() < max_iter` (5 < 10) flips it to `true`,
    /// which caps the total to 5 and emits a spurious warning — failing here.
    #[test]
    fn linked_list_page_fill_on_overlong_chain_keeps_has_more() {
        let bytes = build_linked_list_fixture_sized(10, 20);
        let hfile = hfile_from_bytes(&bytes);
        let log = RuntimeWarningLog::default();

        let ctx = PaginationContext::new(0, 5, None).with_warnings(&log);
        let page = get_page(&hfile, 0x100, ctx).unwrap();

        assert_eq!(page.entries.len(), 5);
        assert_eq!(page.total_count, 10);
        assert!(page.has_more, "5 of 10 declared entries shown");
        assert!(
            log.snapshot().is_empty(),
            "the chain is longer, not shorter"
        );
    }

    /// R6: a walk genuinely stopped by the `max_iterations` cap has *not*
    /// exhausted the chain. Declared 10 with 20 real nodes and `limit = 15`:
    /// `target_count = 15` but `max_iter = declared = 10`, so the walk halts on
    /// the iteration cap with `node_id != 0`. All ten declared entries show, so
    /// `has_more` is false, and — critically — the log stays empty: a cap stop
    /// must never be mistaken for exhaustion and emit `ChainShorterThanSize`.
    ///
    /// L2 Task 2 (ENG-05/07) deliberately removes the `declared`-size
    /// `max_iterations` cap from `extract_linked_list`: `walk_chain`'s `visited`
    /// set is now the sole guard, so a chain physically longer than its declared
    /// `size` is walked in full rather than truncated at `declared`. This
    /// invalidates the premise of this test (there is no cap stop to not-confuse
    /// with exhaustion here) and exposes an existing gap in
    /// `resolve_total_count`, which only caps `total_count` down to `observed`
    /// when exhausted — it never raises `total_count` up to `observed` when a
    /// non-exhausted walk legitimately sees more than `declared`. Ignored rather
    /// than deleted or silently reworked pending an explicit decision.
    #[test]
    fn max_iterations_stop_is_not_exhaustion() {
        let bytes = build_linked_list_fixture_sized(10, 20);
        let hfile = hfile_from_bytes(&bytes);
        let log = RuntimeWarningLog::default();

        let ctx = PaginationContext::new(0, 15, None).with_warnings(&log);
        let page = get_page(&hfile, 0x100, ctx).unwrap();

        assert_eq!(page.entries.len(), 10, "capped at the 10 declared entries");
        assert_eq!(page.total_count, 10);
        assert!(!page.has_more, "all ten declared entries are shown");
        assert!(
            log.snapshot().is_empty(),
            "a max_iterations stop must not be mistaken for exhaustion"
        );
    }

    /// A HashMap bucket truncated by an unreadable (dangling) `next` node must
    /// still terminate: unlike a single LinkedList chain, the slot loop visits
    /// every other bucket, so completing it means everything reachable was
    /// seen. The declared count caps to the reachable entries, one
    /// `ChainShorterThanSize` fires, and a far-offset page also stops — the
    /// non-termination regression guard for this branch's core bug.
    #[test]
    fn hash_map_dangling_node_terminates_and_caps_total() {
        let bytes = build_hash_map_two_node_bucket(10, 0xDEAD);
        let hfile = hfile_from_bytes(&bytes);
        let log = RuntimeWarningLog::default();

        let ctx = PaginationContext::new(0, 100, None).with_warnings(&log);
        let page = get_page(&hfile, 0x100, ctx).unwrap();

        assert!(
            !page.has_more,
            "the bucket truncated: a `while has_more` loop must terminate"
        );
        assert_eq!(
            page.entries.len(),
            2,
            "two nodes are reachable before 0xDEAD"
        );
        assert_eq!(page.total_count, 2, "declared 10 capped to the 2 reachable");
        assert_eq!(
            log.snapshot(),
            vec![RuntimeWarning::ChainShorterThanSize {
                collection_id: 0x100,
                declared: 10,
                observed: 2,
            }]
        );

        let far = get_page(&hfile, 0x100, PaginationContext::new(100, 100, None)).unwrap();
        assert!(!far.has_more, "a far-offset page must not re-open the loop");
    }

    /// MAJ-2: a cyclic bucket (`next` looping back to an earlier node) is corrupt
    /// metadata. `declared` is untrustworthy, so the observable acyclic prefix is
    /// capped as the total and `has_more` reaches `false` — a `while has_more`
    /// client loop must terminate, not spin forever on empty pages. The from-head
    /// cycle caps silently; only a resume that re-enters it degrades and warns.
    #[test]
    fn hash_map_cyclic_bucket_caps_total_and_terminates() {
        let bytes = build_hash_map_two_node_bucket(10, 0x400);
        let hfile = hfile_from_bytes(&bytes);
        let log = RuntimeWarningLog::default();

        let ctx = PaginationContext::new(0, 100, None).with_warnings(&log);
        let page = get_page(&hfile, 0x100, ctx).unwrap();

        assert_eq!(page.entries.len(), 2, "two nodes precede the cycle");
        assert_eq!(
            page.total_count, 2,
            "cyclic metadata caps total to observed"
        );
        assert!(
            !page.has_more,
            "a cycle must not keep a `while has_more` loop alive"
        );
        assert!(
            log.snapshot().is_empty(),
            "a from-head cycle caps silently; degrade warns on resume"
        );

        let far = get_page(&hfile, 0x100, PaginationContext::new(100, 100, None)).unwrap();
        assert!(!far.has_more, "a far-offset page must not re-open the loop");
    }

    /// MAJ-2: a LinkedList whose chain cycles back on itself, walked from the
    /// head (no checkpoint). The from-head cycle does not degrade the collection,
    /// but the total must still cap to the observed acyclic prefix so `has_more`
    /// terminates the client loop. 15 declared nodes, node 12 → node 5: 13
    /// distinct nodes are observable (0..=12).
    #[test]
    fn linked_list_from_head_cycle_caps_total_and_terminates() {
        use super::skip_index_integration::build_linked_list_with_cycle;
        let hfile = hfile_from_bytes(&build_linked_list_with_cycle(15, 12, 5));
        let log = RuntimeWarningLog::default();

        let page = get_page(
            &hfile,
            0x100,
            PaginationContext::new(0, 100, None).with_warnings(&log),
        )
        .unwrap();

        assert_eq!(
            page.entries.len(),
            13,
            "13 distinct nodes precede the cycle"
        );
        assert_eq!(page.total_count, 13, "cap declared 15 to the 13 observed");
        assert!(
            !page.has_more,
            "a cycle must terminate a `while has_more` loop"
        );
        assert!(
            log.snapshot().is_empty(),
            "a from-head cycle caps silently; degrade warns on resume"
        );

        let far = get_page(&hfile, 0x100, PaginationContext::new(100, 100, None)).unwrap();
        assert!(!far.has_more, "a far-offset page must not re-open the loop");
    }
}

/// Direct coverage of the shared `walk_chain` primitive: it must classify a
/// self-terminating chain, a cycle, and a dangling `next` distinctly, and stop
/// early when the sink says so.
mod walk_chain_primitive {
    use std::collections::HashSet;
    use std::ops::ControlFlow;

    use super::skip_index_integration::{build_linked_list_n, build_linked_list_with_cycle};
    use super::*;
    use crate::pagination::chain_walker::{ChainSink, ChainStop, walk_chain};
    use hprof_api::FieldInfo;

    /// Records visited node ids; optionally breaks after `stop_after` nodes.
    struct CollectSink {
        seen: Vec<u64>,
        stop_after: Option<usize>,
    }

    impl ChainSink for CollectSink {
        fn on_node(&mut self, node_id: u64, _fields: &[FieldInfo]) -> ControlFlow<()> {
            self.seen.push(node_id);
            match self.stop_after {
                Some(n) if self.seen.len() >= n => ControlFlow::Break(()),
                _ => ControlFlow::Continue(()),
            }
        }
    }

    #[test]
    fn ended_when_next_is_zero() {
        // 4-node LinkedList: 0x200..0x203, last next == 0.
        let hfile = hfile_from_bytes(&build_linked_list_n(4));
        let first = 0x200u64;
        let mut visited = HashSet::new();
        let mut sink = CollectSink {
            seen: Vec::new(),
            stop_after: None,
        };

        let stop = walk_chain(&hfile, first, &mut visited, &mut sink);

        assert!(matches!(stop, ChainStop::Ended));
        assert_eq!(sink.seen.len(), 4);
    }

    #[test]
    fn cycle_detected_and_each_node_seen_once() {
        // 15 nodes, node 12 links back to node 5.
        let hfile = hfile_from_bytes(&build_linked_list_with_cycle(15, 12, 5));
        let mut visited = HashSet::new();
        let mut sink = CollectSink {
            seen: Vec::new(),
            stop_after: None,
        };

        let stop = walk_chain(&hfile, 0x200, &mut visited, &mut sink);

        assert!(matches!(stop, ChainStop::CycleDetected));
        let unique: HashSet<u64> = sink.seen.iter().copied().collect();
        assert_eq!(unique.len(), sink.seen.len(), "no node visited twice");
    }

    #[test]
    fn halted_when_sink_breaks() {
        let hfile = hfile_from_bytes(&build_linked_list_n(10));
        let mut visited = HashSet::new();
        let mut sink = CollectSink {
            seen: Vec::new(),
            stop_after: Some(3),
        };

        let stop = walk_chain(&hfile, 0x200, &mut visited, &mut sink);

        assert!(matches!(stop, ChainStop::Halted));
        assert_eq!(sink.seen.len(), 3);
    }
}
