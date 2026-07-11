//! [`ObjectInspector`] implementation for [`Engine`].

use crate::cache::lru::{EVICTION_TARGET, EVICTION_TRIGGER};
use crate::engine::{EngineMetrics, FieldInfo, ObjectInspector};
use crate::hprof_accessor::HprofAccessor;
use crate::resolvers::extract_obj_ref_id;

use super::Engine;
use super::decode_prim_array_as_string;

impl ObjectInspector for Engine {
    fn expand_object(&self, object_id: u64) -> Option<std::sync::Arc<[FieldInfo]>> {
        // Fast path: cache hit returns an Arc clone (refcount bump), MRU-promoted.
        if let Some(fields) = self.object_cache.get(object_id) {
            return Some(fields);
        }
        // Miss: decode outside the lock, then get-or-insert under a single lock.
        // A racing thread may have inserted meanwhile — get_or_insert returns
        // its entry and 0 bytes, so we credit nothing and skip eviction.
        let decoded: std::sync::Arc<[FieldInfo]> =
            std::sync::Arc::from(self.decode_object_fields(object_id)?);
        let (fields, mem) = self.object_cache.get_or_insert(object_id, decoded);
        if mem > 0 {
            self.memory_counter.add(mem);
            while self.memory_usage_ratio() >= EVICTION_TRIGGER {
                if let Some(freed) = self.object_cache.evict_lru() {
                    self.memory_counter.subtract(freed);
                    if self.memory_usage_ratio() < EVICTION_TARGET {
                        break;
                    }
                } else {
                    break; // cache empty
                }
            }
        }
        Some(fields)
    }

    fn class_of_object(&self, object_id: u64) -> Option<u64> {
        let Some(raw) = HprofAccessor::read_instance(self, object_id) else {
            dbg_log!("class_of_object(0x{:X}) -> <none>", object_id);
            return None;
        };
        dbg_log!(
            "class_of_object(0x{:X}) -> class=0x{:X}",
            object_id,
            raw.class_object_id
        );
        Some(raw.class_object_id)
    }

    fn get_static_fields(&self, class_object_id: u64) -> Vec<FieldInfo> {
        let Some(class_dump) = self.class_dump(class_object_id) else {
            dbg_log!(
                "get_static_fields(class=0x{:X}) \
                 -> class_dump missing",
                class_object_id
            );
            return Vec::new();
        };

        dbg_log!(
            "get_static_fields(class=0x{:X}) \
             -> raw_static_fields={}",
            class_object_id,
            class_dump.static_fields.len()
        );

        let fields: Vec<FieldInfo> = class_dump
            .static_fields
            .iter()
            .map(|f| FieldInfo {
                name: self.resolve_name(f.name_string_id),
                value: self.static_value_to_field_value(&f.value),
            })
            .collect();
        dbg_log!(
            "get_static_fields(class=0x{:X}) \
             -> resolved_static_fields={}",
            class_object_id,
            fields.len()
        );
        fields
    }

    fn resolve_string(&self, object_id: u64) -> Option<String> {
        let raw = HprofAccessor::read_instance(self, object_id)?;
        let fields = crate::resolvers::decode_fields(&raw, self);
        let value_id = extract_obj_ref_id(&fields, "value").filter(|id| *id != 0)?;
        let (elem_type, bytes) = self.find_prim_array(value_id)?;
        Some(decode_prim_array_as_string(elem_type, &bytes))
    }
}
