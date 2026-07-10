//! Centralized binary reader for hprof data.
//!
//! [`RecordReader`] wraps a `Cursor<&[u8]>` with an
//! [`IdSize`] context, providing typed read methods
//! for all hprof primitive types. All parsing in the
//! crate goes through this struct — callers never
//! manipulate raw cursors or pass `id_size` around.

use byteorder::{BigEndian, ReadBytesExt};
use std::io::Cursor;

use crate::format::IdSize;
use crate::java_types::value_byte_size;
use crate::java_types::{
    PRIM_TYPE_BOOLEAN, PRIM_TYPE_BYTE, PRIM_TYPE_CHAR, PRIM_TYPE_DOUBLE, PRIM_TYPE_FLOAT,
    PRIM_TYPE_INT, PRIM_TYPE_LONG, PRIM_TYPE_OBJECT_REF, PRIM_TYPE_SHORT,
};
use crate::{ClassDumpInfo, FieldDef, HprofError, StaticFieldDef, StaticValue};

/// Parsed body of an `INSTANCE_DUMP` sub-record
/// (after the sub-tag byte `0x21`).
pub struct InstanceDumpBody<'a> {
    pub object_id: u64,
    pub class_object_id: u64,
    /// Raw field bytes, ordered by class hierarchy.
    pub field_data: &'a [u8],
}

/// Wraps a cursor over raw bytes with id_size context.
pub struct RecordReader<'a> {
    cursor: Cursor<&'a [u8]>,
    id_size: IdSize,
}

impl<'a> RecordReader<'a> {
    /// Creates a new reader over `data` with the given
    /// `id_size`.
    pub fn new(data: &'a [u8], id_size: IdSize) -> Self {
        Self {
            cursor: Cursor::new(data),
            id_size,
        }
    }

    /// Returns the id_size.
    #[inline]
    pub fn id_size(&self) -> IdSize {
        self.id_size
    }

    /// Returns the current byte position.
    #[inline]
    pub fn position(&self) -> u64 {
        self.cursor.position()
    }

    /// Sets the current byte position.
    #[inline]
    pub fn set_position(&mut self, pos: u64) {
        self.cursor.set_position(pos);
    }

    /// Returns the number of bytes remaining.
    #[inline]
    pub fn remaining(&self) -> u64 {
        let len = self.cursor.get_ref().len() as u64;
        len.saturating_sub(self.cursor.position())
    }

    /// Reads a `u8`.
    #[inline]
    pub fn read_u8(&mut self) -> Option<u8> {
        self.cursor.read_u8().ok()
    }

    /// Reads a big-endian `u16`.
    #[inline]
    pub fn read_u16(&mut self) -> Option<u16> {
        self.cursor.read_u16::<BigEndian>().ok()
    }

    /// Reads a big-endian `u32`.
    #[inline]
    pub fn read_u32(&mut self) -> Option<u32> {
        self.cursor.read_u32::<BigEndian>().ok()
    }

    /// Reads a big-endian `u64`.
    #[inline]
    pub fn read_u64(&mut self) -> Option<u64> {
        self.cursor.read_u64::<BigEndian>().ok()
    }

    /// Reads a big-endian `i32`.
    #[inline]
    pub fn read_i32(&mut self) -> Option<i32> {
        self.cursor.read_i32::<BigEndian>().ok()
    }

    /// Reads an object ID (4 or 8 bytes depending on
    /// `id_size`), returned as `u64`.
    #[inline]
    pub fn read_id(&mut self) -> Option<u64> {
        self.read_id_result().ok()
    }

    /// Reads an object ID, returning a typed error on
    /// truncation. Use this when the caller needs to
    /// produce a detailed warning message.
    #[inline]
    pub fn read_id_result(&mut self) -> Result<u64, HprofError> {
        match self.id_size {
            IdSize::Four => self
                .cursor
                .read_u32::<BigEndian>()
                .map(|v| v as u64)
                .map_err(|_| HprofError::TruncatedRecord),
            IdSize::Eight => self
                .cursor
                .read_u64::<BigEndian>()
                .map_err(|_| HprofError::TruncatedRecord),
        }
    }

    /// Advances the cursor by `n` bytes. Returns `false`
    /// if out of bounds (cursor unchanged).
    #[inline]
    pub fn skip(&mut self, n: usize) -> bool {
        let pos = self.cursor.position() as usize;
        let new_pos = match pos.checked_add(n) {
            Some(p) => p,
            None => return false,
        };
        if new_pos > self.cursor.get_ref().len() {
            return false;
        }
        self.cursor.set_position(new_pos as u64);
        true
    }

    /// Returns a zero-copy slice of `n` bytes at the
    /// current position, advancing the cursor.
    /// Returns `None` if fewer than `n` bytes remain.
    #[inline]
    pub fn read_bytes(&mut self, n: usize) -> Option<&'a [u8]> {
        let pos = self.cursor.position() as usize;
        let end = pos.checked_add(n)?;
        let data = *self.cursor.get_ref();
        if end > data.len() {
            return None;
        }
        self.cursor.set_position(end as u64);
        Some(&data[pos..end])
    }

    // -- top-level record parsing methods --

    /// Reads a record header: tag (`u8`), time offset
    /// (`u32`, discarded), and payload length (`u32`).
    pub fn parse_record_header(&mut self) -> Option<crate::RecordHeader> {
        let tag = self.read_u8()?;
        let _time_offset = self.read_u32()?;
        let length = self.read_u32()?;
        Some(crate::RecordHeader { tag, length })
    }

    /// Advances past the payload described by `header`.
    /// Returns `false` if there are not enough bytes.
    pub fn skip_record(&mut self, header: &crate::RecordHeader) -> bool {
        self.skip(header.length as usize)
    }

    /// Parses a `LOAD_CLASS` record body into a
    /// [`ClassDef`](crate::ClassDef).
    pub fn parse_load_class(&mut self) -> Option<crate::ClassDef> {
        let class_serial = self.read_u32()?;
        let class_object_id = self.read_id()?;
        let stack_trace_serial = self.read_u32()?;
        let class_name_string_id = self.read_id()?;
        Some(crate::ClassDef {
            class_serial,
            class_object_id,
            stack_trace_serial,
            class_name_string_id,
        })
    }

    /// Parses a `STACK_FRAME` record body into a
    /// [`StackFrame`](crate::StackFrame).
    pub fn parse_stack_frame(&mut self) -> Option<crate::StackFrame> {
        let frame_id = self.read_id()?;
        let method_name_string_id = self.read_id()?;
        let method_sig_string_id = self.read_id()?;
        let source_file_string_id = self.read_id()?;
        let class_serial = self.read_u32()?;
        let line_number = self.read_i32()?;
        Some(crate::StackFrame {
            frame_id,
            method_name_string_id,
            method_sig_string_id,
            source_file_string_id,
            class_serial,
            line_number,
        })
    }

    /// Parses a `STACK_TRACE` record body into a
    /// [`StackTrace`](crate::StackTrace).
    ///
    /// Validates that `num_frames * id_size` bytes remain
    /// before reading frame IDs.
    pub fn parse_stack_trace(&mut self) -> Option<crate::StackTrace> {
        let stack_trace_serial = self.read_u32()?;
        let thread_serial = self.read_u32()?;
        let num_frames = self.read_u32()?;
        let required = (num_frames as u64).checked_mul(self.id_size.as_u32() as u64)?;
        if required > self.remaining() {
            return None;
        }
        let mut frame_ids = Vec::with_capacity(num_frames as usize);
        for _ in 0..num_frames {
            frame_ids.push(self.read_id()?);
        }
        Some(crate::StackTrace {
            stack_trace_serial,
            thread_serial,
            frame_ids,
        })
    }

    /// Parses a `START_THREAD` record body into an
    /// [`HprofThread`](crate::HprofThread).
    ///
    /// The `group_name_string_id` and
    /// `group_parent_name_string_id` fields default to
    /// `0` when absent.
    pub fn parse_start_thread(&mut self) -> Option<crate::HprofThread> {
        let thread_serial = self.read_u32()?;
        let object_id = self.read_id()?;
        let stack_trace_serial = self.read_u32()?;
        let name_string_id = self.read_id()?;
        let group_name_string_id = self.read_id().unwrap_or(0);
        let group_parent_name_string_id = self.read_id().unwrap_or(0);
        Some(crate::HprofThread {
            thread_serial,
            object_id,
            stack_trace_serial,
            name_string_id,
            group_name_string_id,
            group_parent_name_string_id,
        })
    }

    /// Parses a `STRING_IN_UTF8` record body into an
    /// [`HprofStringRef`](crate::HprofStringRef).
    ///
    /// `payload_length` is the total record payload size.
    /// `record_body_start` is the file offset where the
    /// payload begins (used to compute the string offset).
    pub fn parse_string_ref(
        &mut self,
        payload_length: u32,
        record_body_start: u64,
    ) -> Option<crate::HprofStringRef> {
        if payload_length < self.id_size.as_u32() {
            return None;
        }
        let id = self.read_id()?;
        let content_len = payload_length - self.id_size.as_u32();
        let offset = record_body_start + self.id_size.as_u32() as u64;
        if !self.skip(content_len as usize) {
            return None;
        }
        Some(crate::HprofStringRef {
            id,
            offset,
            len: content_len,
        })
    }
    /// Reads a static field value based on type code.
    pub fn read_static_value(&mut self, type_code: u8) -> Option<StaticValue> {
        match type_code {
            PRIM_TYPE_OBJECT_REF => Some(StaticValue::ObjectRef(self.read_id()?)),
            PRIM_TYPE_BOOLEAN => Some(StaticValue::Bool(self.read_u8()? != 0)),
            PRIM_TYPE_CHAR => {
                let code = self.read_u16()?;
                Some(StaticValue::Char(
                    char::from_u32(code as u32).unwrap_or(char::REPLACEMENT_CHARACTER),
                ))
            }
            PRIM_TYPE_FLOAT => Some(StaticValue::Float(
                self.cursor.read_f32::<BigEndian>().ok()?,
            )),
            PRIM_TYPE_DOUBLE => Some(StaticValue::Double(
                self.cursor.read_f64::<BigEndian>().ok()?,
            )),
            PRIM_TYPE_BYTE => Some(StaticValue::Byte(self.cursor.read_i8().ok()?)),
            PRIM_TYPE_SHORT => Some(StaticValue::Short(
                self.cursor.read_i16::<BigEndian>().ok()?,
            )),
            PRIM_TYPE_INT => Some(StaticValue::Int(self.cursor.read_i32::<BigEndian>().ok()?)),
            PRIM_TYPE_LONG => Some(StaticValue::Long(self.cursor.read_i64::<BigEndian>().ok()?)),
            _ => None,
        }
    }

    /// Parses an `INSTANCE_DUMP` sub-record body (after
    /// the sub-tag byte `0x21`).
    pub fn parse_instance_dump_body(&mut self) -> Option<InstanceDumpBody<'a>> {
        let object_id = self.read_id()?;
        let _stack_serial = self.read_u32()?;
        let class_object_id = self.read_id()?;
        let num_bytes = self.read_u32()? as usize;
        let field_data = self.read_bytes(num_bytes)?;
        Some(InstanceDumpBody {
            object_id,
            class_object_id,
            field_data,
        })
    }

    /// Parses a `CLASS_DUMP` sub-record body (after the
    /// sub-tag byte).
    pub fn parse_class_dump(&mut self) -> Option<ClassDumpInfo> {
        let class_object_id = self.read_id()?;
        let _stack_trace_serial = self.read_u32()?;
        let super_class_id = self.read_id()?;
        if !self.skip(5 * self.id_size.as_usize()) {
            return None;
        }
        let instance_size = self.read_u32()?;

        let cp_count = self.read_u16()?;
        for _ in 0..cp_count {
            let _index = self.read_u16()?;
            let cp_type = self.read_u8()?;
            let val_size = value_byte_size(cp_type, self.id_size);
            if val_size == 0 {
                return None;
            }
            if !self.skip(val_size) {
                return None;
            }
        }

        let static_count = self.read_u16()?;
        let (static_fields, static_complete) = self.parse_static_fields(static_count);

        if !static_complete {
            return Some(ClassDumpInfo {
                class_object_id,
                super_class_id,
                instance_size,
                static_fields: vec![],
                instance_fields: vec![],
                partial: true,
            });
        }

        let field_count = self.read_u16()?;
        let mut instance_fields = Vec::with_capacity(field_count as usize);
        for _ in 0..field_count {
            let name_string_id = self.read_id()?;
            let field_type = self.read_u8()?;
            instance_fields.push(FieldDef {
                name_string_id,
                field_type,
            });
        }

        Some(ClassDumpInfo {
            class_object_id,
            super_class_id,
            instance_size,
            static_fields,
            instance_fields,
            partial: false,
        })
    }

    /// Skips past a `CLASS_DUMP` sub-record body
    /// (after the sub-tag byte) without allocating.
    ///
    /// Returns `true` on success, `false` on truncation
    /// or an unknown static-field type.
    pub fn skip_class_dump_body(&mut self) -> bool {
        // class_object_id + stack_serial + super_class_id
        // + 5 refs + instance_size
        let fixed = 2 * self.id_size.as_usize() + 4 + 5 * self.id_size.as_usize() + 4;
        if !self.skip(fixed) {
            return false;
        }
        // Constant pool
        let Some(cp_count) = self.read_u16() else {
            return false;
        };
        for _ in 0..cp_count {
            if self.read_u16().is_none() {
                return false;
            }
            let Some(cp_type) = self.read_u8() else {
                return false;
            };
            let val_size = value_byte_size(cp_type, self.id_size);
            if val_size == 0 {
                return false;
            }
            if !self.skip(val_size) {
                return false;
            }
        }
        // Static fields
        let Some(static_count) = self.read_u16() else {
            return false;
        };
        for _ in 0..static_count {
            // name_string_id + type
            if !self.skip(self.id_size.as_usize()) {
                return false;
            }
            let Some(ft) = self.read_u8() else {
                return false;
            };
            let sz = value_byte_size(ft, self.id_size);
            if sz == 0 || !self.skip(sz) {
                return false;
            }
        }
        // Instance fields
        let Some(field_count) = self.read_u16() else {
            return false;
        };
        let per_field = self.id_size.as_usize() + 1;
        self.skip(field_count as usize * per_field)
    }

    /// Parses `count` static field entries.
    ///
    /// Returns `(fields, complete)` where `complete` is `false` when
    /// parsing was cut short by an unknown type or truncated data.
    fn parse_static_fields(&mut self, count: u16) -> (Vec<StaticFieldDef>, bool) {
        let mut fields = Vec::with_capacity(count as usize);
        for _ in 0..count {
            let Some(name_string_id) = self.read_id() else {
                return (fields, false);
            };
            let Some(field_type) = self.read_u8() else {
                return (fields, false);
            };
            match self.read_static_value(field_type) {
                Some(v) => fields.push(StaticFieldDef {
                    name_string_id,
                    value: v,
                }),
                None => return (fields, false),
            }
        }
        (fields, true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_u8_returns_byte() {
        let data = [0x42];
        let mut r = RecordReader::new(&data, IdSize::Four);
        assert_eq!(r.read_u8(), Some(0x42));
        assert_eq!(r.position(), 1);
    }

    #[test]
    fn read_u8_empty_returns_none() {
        let data = [];
        let mut r = RecordReader::new(&data, IdSize::Four);
        assert_eq!(r.read_u8(), None);
    }

    #[test]
    fn read_u32_big_endian() {
        let data = 0x01020304u32.to_be_bytes();
        let mut r = RecordReader::new(&data, IdSize::Four);
        assert_eq!(r.read_u32(), Some(0x01020304));
        assert_eq!(r.position(), 4);
    }

    #[test]
    fn read_id_four_byte() {
        let data = 0x0A0B0C0Du32.to_be_bytes();
        let mut r = RecordReader::new(&data, IdSize::Four);
        assert_eq!(r.read_id(), Some(0x0A0B0C0D));
        assert_eq!(r.position(), 4);
    }

    #[test]
    fn read_id_eight_byte() {
        let data = 0x0102030405060708u64.to_be_bytes();
        let mut r = RecordReader::new(&data, IdSize::Eight);
        assert_eq!(r.read_id(), Some(0x0102030405060708));
        assert_eq!(r.position(), 8);
    }

    #[test]
    fn read_id_insufficient_bytes_returns_none() {
        let data = [0x01, 0x02];
        let mut r = RecordReader::new(&data, IdSize::Four);
        assert_eq!(r.read_id(), None);
    }

    #[test]
    fn skip_advances_cursor() {
        let data = [0u8; 10];
        let mut r = RecordReader::new(&data, IdSize::Four);
        assert!(r.skip(5));
        assert_eq!(r.position(), 5);
    }

    #[test]
    fn skip_overflow_returns_false() {
        let data = [0u8; 4];
        let mut r = RecordReader::new(&data, IdSize::Four);
        r.set_position(1);
        assert!(!r.skip(usize::MAX));
        assert_eq!(r.position(), 1);
    }

    #[test]
    fn skip_past_end_returns_false() {
        let data = [0u8; 4];
        let mut r = RecordReader::new(&data, IdSize::Four);
        assert!(!r.skip(5));
        assert_eq!(r.position(), 0);
    }

    #[test]
    fn read_bytes_returns_slice() {
        let data = [1, 2, 3, 4, 5];
        let mut r = RecordReader::new(&data, IdSize::Four);
        r.set_position(1);
        assert_eq!(r.read_bytes(3), Some([2, 3, 4].as_slice()));
        assert_eq!(r.position(), 4);
    }

    #[test]
    fn read_bytes_past_end_returns_none() {
        let data = [1, 2];
        let mut r = RecordReader::new(&data, IdSize::Four);
        assert_eq!(r.read_bytes(3), None);
        assert_eq!(r.position(), 0);
    }

    #[test]
    fn remaining_returns_correct_count() {
        let data = [0u8; 10];
        let mut r = RecordReader::new(&data, IdSize::Four);
        assert_eq!(r.remaining(), 10);
        r.set_position(7);
        assert_eq!(r.remaining(), 3);
    }

    #[test]
    fn id_size_accessor() {
        let r = RecordReader::new(&[], IdSize::Eight);
        assert_eq!(r.id_size(), IdSize::Eight);
    }

    #[test]
    fn parse_record_header_valid() {
        let mut data = vec![0x01];
        data.extend_from_slice(&0u32.to_be_bytes());
        data.extend_from_slice(&10u32.to_be_bytes());
        let mut r = RecordReader::new(&data, IdSize::Four);
        let h = r.parse_record_header().unwrap();
        assert_eq!(h.tag, 0x01);
        assert_eq!(h.length, 10);
        assert_eq!(r.position(), 9);
    }

    #[test]
    fn parse_record_header_truncated() {
        let data = [0x01, 0x00];
        let mut r = RecordReader::new(&data, IdSize::Four);
        assert!(r.parse_record_header().is_none());
    }

    #[test]
    fn parse_load_class_valid() {
        let id_size = IdSize::Eight;
        let mut data = Vec::new();
        data.extend_from_slice(&1u32.to_be_bytes());
        data.extend_from_slice(&100u64.to_be_bytes());
        data.extend_from_slice(&2u32.to_be_bytes());
        data.extend_from_slice(&200u64.to_be_bytes());
        let mut r = RecordReader::new(&data, id_size);
        let c = r.parse_load_class().unwrap();
        assert_eq!(c.class_serial, 1);
        assert_eq!(c.class_object_id, 100);
        assert_eq!(c.stack_trace_serial, 2);
        assert_eq!(c.class_name_string_id, 200);
    }

    #[test]
    fn parse_stack_frame_valid() {
        let id_size = IdSize::Eight;
        let mut data = Vec::new();
        data.extend_from_slice(&1u64.to_be_bytes());
        data.extend_from_slice(&2u64.to_be_bytes());
        data.extend_from_slice(&3u64.to_be_bytes());
        data.extend_from_slice(&4u64.to_be_bytes());
        data.extend_from_slice(&5u32.to_be_bytes());
        data.extend_from_slice(&42i32.to_be_bytes());
        let mut r = RecordReader::new(&data, id_size);
        let f = r.parse_stack_frame().unwrap();
        assert_eq!(f.frame_id, 1);
        assert_eq!(f.method_name_string_id, 2);
        assert_eq!(f.method_sig_string_id, 3);
        assert_eq!(f.source_file_string_id, 4);
        assert_eq!(f.class_serial, 5);
        assert_eq!(f.line_number, 42);
    }

    #[test]
    fn parse_stack_trace_valid() {
        let id_size = IdSize::Eight;
        let mut data = Vec::new();
        data.extend_from_slice(&10u32.to_be_bytes());
        data.extend_from_slice(&1u32.to_be_bytes());
        data.extend_from_slice(&2u32.to_be_bytes());
        data.extend_from_slice(&0xAAu64.to_be_bytes());
        data.extend_from_slice(&0xBBu64.to_be_bytes());
        let mut r = RecordReader::new(&data, id_size);
        let t = r.parse_stack_trace().unwrap();
        assert_eq!(t.stack_trace_serial, 10);
        assert_eq!(t.thread_serial, 1);
        assert_eq!(t.frame_ids, vec![0xAA, 0xBB]);
    }

    #[test]
    fn parse_stack_trace_truncated_frames() {
        let id_size = IdSize::Eight;
        let mut data = Vec::new();
        data.extend_from_slice(&10u32.to_be_bytes());
        data.extend_from_slice(&1u32.to_be_bytes());
        data.extend_from_slice(&5u32.to_be_bytes());
        data.extend_from_slice(&0xAAu64.to_be_bytes());
        let mut r = RecordReader::new(&data, id_size);
        assert!(r.parse_stack_trace().is_none());
    }

    #[test]
    fn parse_start_thread_full() {
        let id_size = IdSize::Eight;
        let mut data = Vec::new();
        data.extend_from_slice(&1u32.to_be_bytes());
        data.extend_from_slice(&0xA0u64.to_be_bytes());
        data.extend_from_slice(&2u32.to_be_bytes());
        data.extend_from_slice(&0xB0u64.to_be_bytes());
        data.extend_from_slice(&0xC0u64.to_be_bytes());
        data.extend_from_slice(&0xD0u64.to_be_bytes());
        let mut r = RecordReader::new(&data, id_size);
        let t = r.parse_start_thread().unwrap();
        assert_eq!(t.thread_serial, 1);
        assert_eq!(t.object_id, 0xA0);
        assert_eq!(t.name_string_id, 0xB0);
        assert_eq!(t.group_name_string_id, 0xC0);
        assert_eq!(t.group_parent_name_string_id, 0xD0);
    }

    #[test]
    fn parse_start_thread_optional_group_fields() {
        let id_size = IdSize::Eight;
        let mut data = Vec::new();
        data.extend_from_slice(&1u32.to_be_bytes());
        data.extend_from_slice(&0xA0u64.to_be_bytes());
        data.extend_from_slice(&2u32.to_be_bytes());
        data.extend_from_slice(&0xB0u64.to_be_bytes());
        let mut r = RecordReader::new(&data, id_size);
        let t = r.parse_start_thread().unwrap();
        assert_eq!(t.group_name_string_id, 0);
        assert_eq!(t.group_parent_name_string_id, 0);
    }

    #[test]
    fn parse_string_ref_valid() {
        let id_size = IdSize::Eight;
        let mut data = Vec::new();
        data.extend_from_slice(&42u64.to_be_bytes());
        data.extend_from_slice(b"hello");
        let payload_len = data.len() as u32;
        let mut r = RecordReader::new(&data, id_size);
        let s = r.parse_string_ref(payload_len, 100).unwrap();
        assert_eq!(s.id, 42);
        assert_eq!(s.offset, 100 + 8);
        assert_eq!(s.len, 5);
    }

    fn push_id(buf: &mut Vec<u8>, id: u64, id_size: IdSize) {
        if id_size == IdSize::Eight {
            buf.extend_from_slice(&id.to_be_bytes());
        } else {
            buf.extend_from_slice(&(id as u32).to_be_bytes());
        }
    }

    fn make_minimal_class_dump(id_size: IdSize) -> Vec<u8> {
        let mut body = Vec::new();
        push_id(&mut body, 100, id_size);
        body.extend_from_slice(&0u32.to_be_bytes());
        push_id(&mut body, 50, id_size);
        for _ in 0..5 {
            push_id(&mut body, 0, id_size);
        }
        body.extend_from_slice(&16u32.to_be_bytes());
        body.extend_from_slice(&0u16.to_be_bytes());
        body
    }

    #[test]
    fn parse_class_dump_minimal() {
        let id_size = IdSize::Eight;
        let mut body = make_minimal_class_dump(id_size);
        body.extend_from_slice(&0u16.to_be_bytes());
        body.extend_from_slice(&1u16.to_be_bytes());
        push_id(&mut body, 20, id_size);
        body.push(10); // INT

        let mut r = RecordReader::new(&body, id_size);
        let info = r.parse_class_dump().unwrap();
        assert_eq!(info.class_object_id, 100);
        assert_eq!(info.super_class_id, 50);
        assert_eq!(info.instance_size, 16);
        assert_eq!(info.instance_fields.len(), 1);
        assert_eq!(info.instance_fields[0].name_string_id, 20);
    }

    #[test]
    fn parse_class_dump_with_static_int() {
        use crate::StaticValue;
        let id_size = IdSize::Eight;
        let mut body = make_minimal_class_dump(id_size);
        body.extend_from_slice(&1u16.to_be_bytes());
        push_id(&mut body, 10, id_size);
        body.push(10); // INT
        body.extend_from_slice(&42i32.to_be_bytes());
        body.extend_from_slice(&0u16.to_be_bytes());

        let mut r = RecordReader::new(&body, id_size);
        let info = r.parse_class_dump().unwrap();
        assert_eq!(info.static_fields.len(), 1);
        assert_eq!(info.static_fields[0].value, StaticValue::Int(42));
    }

    #[test]
    fn parse_class_dump_with_static_fields_returns_correct_count_and_values() {
        use crate::StaticValue;
        let id_size = IdSize::Eight;
        let mut body = make_minimal_class_dump(id_size);

        body.extend_from_slice(&2u16.to_be_bytes()); // static_fields_count

        // static int field: value = 42
        push_id(&mut body, 10, id_size);
        body.push(10); // PRIM_TYPE_INT
        body.extend_from_slice(&42i32.to_be_bytes());

        // static object ref field: value = 0xDEAD
        push_id(&mut body, 11, id_size);
        body.push(2); // PRIM_TYPE_OBJECT_REF
        push_id(&mut body, 0xDEAD, id_size);

        body.extend_from_slice(&1u16.to_be_bytes()); // instance_fields_count
        push_id(&mut body, 20, id_size);
        body.push(10); // PRIM_TYPE_INT

        let mut r = RecordReader::new(&body, id_size);
        let parsed = r.parse_class_dump().expect("class dump should parse");

        assert_eq!(parsed.static_fields.len(), 2);
        assert_eq!(parsed.static_fields[0].name_string_id, 10);
        assert_eq!(parsed.static_fields[0].value, StaticValue::Int(42));
        assert_eq!(parsed.static_fields[1].name_string_id, 11);
        assert_eq!(
            parsed.static_fields[1].value,
            StaticValue::ObjectRef(0xDEAD)
        );
    }

    #[test]
    fn parse_class_dump_no_static_fields_returns_empty_vec() {
        let id_size = IdSize::Eight;
        let mut body = make_minimal_class_dump(id_size);
        body.extend_from_slice(&0u16.to_be_bytes()); // static_fields_count
        body.extend_from_slice(&1u16.to_be_bytes()); // instance_fields_count
        push_id(&mut body, 20, id_size);
        body.push(10); // PRIM_TYPE_INT

        let mut r = RecordReader::new(&body, id_size);
        let parsed = r.parse_class_dump().expect("class dump should parse");
        assert!(parsed.static_fields.is_empty());
    }

    #[test]
    fn parse_class_dump_unknown_static_field_type_returns_partial_info() {
        let id_size = IdSize::Eight;
        let mut body = make_minimal_class_dump(id_size);
        body.extend_from_slice(&1u16.to_be_bytes()); // static_fields_count
        push_id(&mut body, 10, id_size);
        body.push(0x03); // unknown field type
        body.extend_from_slice(&0u16.to_be_bytes()); // instance_fields_count

        let mut r = RecordReader::new(&body, id_size);
        let info = r
            .parse_class_dump()
            .expect("partial ClassDumpInfo must be returned, not None");
        assert_eq!(info.class_object_id, 100);
        assert_eq!(info.super_class_id, 50);
        assert!(
            info.static_fields.is_empty(),
            "static_fields must be empty on unknown type"
        );
        assert!(
            info.instance_fields.is_empty(),
            "instance_fields must be empty"
        );
        assert!(info.partial, "partial must be true on truncated parse");
    }

    #[test]
    fn parse_class_dump_clean_parse_is_not_partial() {
        let id_size = IdSize::Eight;
        let mut body = make_minimal_class_dump(id_size);
        body.extend_from_slice(&1u16.to_be_bytes()); // static_fields_count
        push_id(&mut body, 10, id_size);
        body.push(10); // PRIM_TYPE_INT
        body.extend_from_slice(&99i32.to_be_bytes());
        body.extend_from_slice(&0u16.to_be_bytes()); // instance_fields_count

        let mut r = RecordReader::new(&body, id_size);
        let info = r.parse_class_dump().expect("clean class dump should parse");
        assert!(!info.partial, "clean parse must not be partial");
        assert_eq!(info.static_fields.len(), 1);
    }

    /// Builds a minimal `CLASS_DUMP` body (8-byte IDs) with `cp_count=1`
    /// and an out-of-table constant-pool type (0x63), shared by the
    /// `parse_class_dump` and `skip_class_dump_body` abort tests.
    fn class_dump_with_unknown_cp_type() -> Vec<u8> {
        let mut buf = Vec::new();
        buf.extend_from_slice(&1u64.to_be_bytes()); // class_object_id
        buf.extend_from_slice(&0u32.to_be_bytes()); // stack_trace_serial
        buf.extend_from_slice(&0u64.to_be_bytes()); // super_class_id
        buf.extend_from_slice(&[0u8; 5 * 8]); // 5 reserved refs
        buf.extend_from_slice(&0u32.to_be_bytes()); // instance_size
        buf.extend_from_slice(&1u16.to_be_bytes()); // cp_count = 1
        buf.extend_from_slice(&0u16.to_be_bytes()); // cp index
        buf.push(0x63); // unknown cp_type
        buf.extend_from_slice(&0u16.to_be_bytes()); // static_fields_count
        buf.extend_from_slice(&0u16.to_be_bytes()); // instance_fields_count
        buf
    }

    #[test]
    fn class_dump_unknown_constant_pool_type_is_rejected() {
        let id_size = IdSize::Eight;
        let buf = class_dump_with_unknown_cp_type();

        let mut r = RecordReader::new(&buf, id_size);
        assert!(
            r.parse_class_dump().is_none(),
            "unknown constant-pool type must abort, not skip(0)"
        );
    }

    #[test]
    fn skip_class_dump_body_unknown_constant_pool_type_is_rejected() {
        let id_size = IdSize::Eight;
        let buf = class_dump_with_unknown_cp_type();

        let mut r = RecordReader::new(&buf, id_size);
        assert!(
            !r.skip_class_dump_body(),
            "unknown constant-pool type must abort scan, not skip(0)"
        );
    }
}
