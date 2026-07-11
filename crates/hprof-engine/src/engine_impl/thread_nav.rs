//! [`ThreadNavigation`] implementation for [`Engine`].

use hprof_parser::jvm_to_java;

use crate::engine::{
    FieldValue, FrameInfo, LineNumber, ThreadInfo, ThreadNavigation, VariableInfo,
};
use crate::hprof_accessor::HprofAccessor;

use super::Engine;
use super::resolve_object_metadata;

impl ThreadNavigation for Engine {
    fn list_threads(&self) -> Vec<ThreadInfo> {
        let mut threads: Vec<ThreadInfo> = self
            .threads_iter()
            .map(|(_, t)| {
                let meta = self.thread_meta(t.thread_serial);
                ThreadInfo {
                    thread_serial: t.thread_serial,
                    name: meta.name,
                    state: meta.state,
                }
            })
            .collect();
        threads.sort_by_key(|t| t.thread_serial);
        threads
    }

    fn select_thread(&self, thread_serial: u32) -> Option<ThreadInfo> {
        self.thread_by_serial(thread_serial).map(|t| {
            let meta = self.thread_meta(t.thread_serial);
            ThreadInfo {
                thread_serial: t.thread_serial,
                name: meta.name,
                state: meta.state,
            }
        })
    }

    fn get_stack_frames(&self, thread_serial: u32) -> Vec<FrameInfo> {
        let trace_serial = self
            .thread_by_serial(thread_serial)
            .map(|t| t.stack_trace_serial);
        let Some(trace_serial) = trace_serial else {
            return vec![];
        };
        let Some(frame_ids) = self.stack_trace_frame_ids(trace_serial) else {
            return vec![];
        };
        frame_ids
            .iter()
            .filter_map(|&fid| self.stack_frame(fid))
            .map(|sf| {
                let method_name = self.resolve_name(sf.method_name_string_id);
                let class_name = self
                    .class_by_serial(sf.class_serial)
                    .map(|c| {
                        let raw = self.resolve_name(c.class_name_string_id);
                        jvm_to_java(&raw)
                    })
                    .unwrap_or_else(|| format!("<class:{}>", sf.class_serial));
                let source_file = self.resolve_name(sf.source_file_string_id);
                let source_file = if source_file.starts_with("<unknown:") {
                    String::new()
                } else {
                    source_file
                };
                let has_variables = self.has_java_frame_roots(sf.frame_id);
                FrameInfo {
                    frame_id: sf.frame_id,
                    method_name,
                    class_name,
                    source_file,
                    line: LineNumber::from_raw(sf.line_number),
                    has_variables,
                }
            })
            .collect()
    }

    fn get_local_variables(&self, frame_id: u64) -> Vec<VariableInfo> {
        let Some(ids) = self.java_frame_roots(frame_id) else {
            return vec![];
        };
        ids.iter()
            .enumerate()
            .map(|(idx, &object_id)| VariableInfo {
                index: idx,
                value: if object_id == 0 {
                    FieldValue::Null
                } else {
                    let meta = resolve_object_metadata(self, object_id);
                    FieldValue::ObjectRef {
                        id: object_id,
                        class_name: meta.class_name,
                        entry_count: meta.entry_count,
                        inline_value: meta.inline_value,
                    }
                },
            })
            .collect()
    }
}
