//! Stack frame panel: frame list with inline local variable tree.
//!
//! [`StackState`] manages frame selection and expand/collapse of local vars.
//! [`StackView`] is a [`StatefulWidget`] rendering the current state.

mod expansion;
mod format;
mod gen_map;
mod state;
mod types;
mod widget;

pub use state::{ExpandTarget, StackState};
pub use types::{
    ChunkOffset, ChunkState, CollectionChunks, CollectionId, EntryIdx, ExpansionPhase, FieldIdx,
    FrameId, NavigationPath, NavigationPathBuilder, PathSegment, RenderCursor, StaticFieldIdx,
    ThreadId, VarIdx,
};
pub use widget::StackView;

pub(crate) use format::{
    compute_chunk_ranges, field_value_style, format_entry_value_text, format_field_value_display,
    format_frame_label, format_frame_label_short, format_object_ref_collapsed,
};
pub(crate) use types::{FAILED_LABEL_SEP, STATIC_FIELDS_RENDER_LIMIT};

impl StackState {
    pub(crate) fn format_entry_line(
        entry: &hprof_engine::EntryInfo,
        indent: &str,
        value_phase: Option<&ExpansionPhase>,
        show_object_ids: bool,
    ) -> String {
        format::format_entry_line(entry, indent, value_phase, show_object_ids)
    }
}

#[cfg(test)]
mod tests;
