//! Field decoding and value extraction from raw
//! `INSTANCE_DUMP` bytes.
//!
//! - [`field_decoder`] — decodes a `RawInstance` into
//!   `Vec<FieldInfo>` using the class hierarchy.
//! - [`field_utils`] — helpers for extracting typed
//!   values from decoded field lists.

pub(crate) mod field_decoder;
pub(crate) mod field_utils;

pub(crate) use field_decoder::decode_fields;
pub(crate) use field_utils::{extract_int, extract_obj_ref_id, field_value, find_collection_size};
