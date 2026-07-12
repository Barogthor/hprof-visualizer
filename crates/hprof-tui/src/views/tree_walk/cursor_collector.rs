//! [`CursorCollector`] — the cursor consumer of [`walk_tree`](super::walk_tree).
//!
//! Maps each visited [`TreeNode`] to exactly one [`RenderCursor`], reproducing
//! the output the nine legacy `emit_*` functions produced row-for-row. It is
//! the first [`TreeVisitor`] wired onto the unified walker (TUI-04/05).

use super::{NodeKind, TreeNode, TreeVisitor};
use crate::views::stack_view::{ChunkOffset, RenderCursor};

/// Accumulates one [`RenderCursor`] per visited node, in traversal order.
pub(crate) struct CursorCollector {
    items: Vec<RenderCursor>,
}

impl CursorCollector {
    /// Creates an empty collector.
    pub(crate) fn new() -> Self {
        Self { items: Vec::new() }
    }

    /// Consumes the collector, returning the accumulated cursors.
    pub(crate) fn into_items(self) -> Vec<RenderCursor> {
        self.items
    }
}

impl TreeVisitor for CursorCollector {
    /// Maps one node to one [`RenderCursor`]. Interactive rows
    /// (`Frame`/`Var`/`Field`/`Static`/`Entry`/`NoLocals`) become
    /// [`RenderCursor::At`]; inert rows keep their distinct cursor variants.
    fn visit(&mut self, node: &TreeNode<'_>) {
        let path = node.path.clone();
        let cursor = match &node.kind {
            NodeKind::Frame { .. }
            | NodeKind::Var(..)
            | NodeKind::Field(..)
            | NodeKind::Static(..)
            | NodeKind::Entry(..)
            | NodeKind::NoLocals => RenderCursor::At(path),
            NodeKind::NoFields => RenderCursor::InfoRow(path),
            NodeKind::Overflow { .. } => RenderCursor::OverflowRow(path),
            // A navigable cyclic ref (under a collection-entry object) is an
            // interactive `At` row; a plain/static one is an inert marker.
            NodeKind::Cyclic {
                navigable: true, ..
            } => RenderCursor::At(path),
            NodeKind::Cyclic {
                navigable: false, ..
            } => RenderCursor::CyclicNode(path),
            NodeKind::Loading => RenderCursor::LoadingNode(path),
            NodeKind::StaticHeader => RenderCursor::SectionHeader(path),
            NodeKind::ChunkHeader { offset, .. } => {
                RenderCursor::ChunkSection(path, ChunkOffset(*offset))
            }
            NodeKind::NoFrames => RenderCursor::NoFrames,
        };
        self.items.push(cursor);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::cursor_command::ChunkKind;
    use crate::views::stack_view::{ExpansionPhase, FrameId, NavigationPathBuilder, VarIdx};
    use hprof_engine::{EntryInfo, FieldInfo, FieldValue, VariableInfo, VariableValue};

    fn a_var() -> VariableInfo {
        VariableInfo {
            index: 0,
            value: VariableValue::Null,
        }
    }

    fn a_field() -> FieldInfo {
        FieldInfo {
            name: "f".to_string(),
            value: FieldValue::Int(1),
        }
    }

    fn an_entry() -> EntryInfo {
        EntryInfo {
            index: 0,
            key: None,
            value: FieldValue::Int(1),
        }
    }

    /// Runs a single node through the collector and returns its one cursor.
    fn collect_one(kind: NodeKind<'_>) -> RenderCursor {
        let path = NavigationPathBuilder::new(FrameId(1), VarIdx(0)).build();
        let node = TreeNode {
            path,
            depth: 1,
            kind,
            phase: ExpansionPhase::Expanded,
            object_id: None,
            hidden: false,
        };
        let mut collector = CursorCollector::new();
        collector.visit(&node);
        let mut items = collector.into_items();
        assert_eq!(items.len(), 1, "one node must map to exactly one cursor");
        items.pop().unwrap()
    }

    #[test]
    fn interactive_kinds_map_to_at() {
        let var = a_var();
        let field = a_field();
        let entry = an_entry();
        let cases = [
            collect_one(NodeKind::Frame {
                frame_id: 1,
                expanded: true,
            }),
            collect_one(NodeKind::Var(&var, 0)),
            collect_one(NodeKind::Field(&field, 0, 1)),
            collect_one(NodeKind::Static(&field, 0)),
            collect_one(NodeKind::Entry(&entry)),
            collect_one(NodeKind::NoLocals),
        ];
        for cursor in cases {
            assert!(matches!(cursor, RenderCursor::At(_)), "got {cursor:?}");
        }
    }

    #[test]
    fn inert_kinds_map_to_distinct_cursors() {
        assert!(matches!(
            collect_one(NodeKind::NoFields),
            RenderCursor::InfoRow(_)
        ));
        assert!(matches!(
            collect_one(NodeKind::Overflow { hidden: 3 }),
            RenderCursor::OverflowRow(_)
        ));
        let field = a_field();
        assert!(matches!(
            collect_one(NodeKind::Cyclic {
                field: &field,
                parent_object_id: 7,
                navigable: false,
            }),
            RenderCursor::CyclicNode(_)
        ));
        assert!(matches!(
            collect_one(NodeKind::Loading),
            RenderCursor::LoadingNode(_)
        ));
        assert!(matches!(
            collect_one(NodeKind::StaticHeader),
            RenderCursor::SectionHeader(_)
        ));
        assert!(matches!(
            collect_one(NodeKind::NoFrames),
            RenderCursor::NoFrames
        ));
    }

    #[test]
    fn navigable_cyclic_maps_to_at() {
        let field = a_field();
        let cursor = collect_one(NodeKind::Cyclic {
            field: &field,
            parent_object_id: 7,
            navigable: true,
        });
        assert!(matches!(cursor, RenderCursor::At(_)), "got {cursor:?}");
    }

    #[test]
    fn chunk_header_carries_offset() {
        let cursor = collect_one(NodeKind::ChunkHeader {
            offset: 100,
            limit: 50,
            state: ChunkKind::Loaded,
        });
        match cursor {
            RenderCursor::ChunkSection(_, offset) => assert_eq!(offset.0, 100),
            other => panic!("expected ChunkSection, got {other:?}"),
        }
    }

    #[test]
    fn collector_preserves_visit_order() {
        let path_a = NavigationPathBuilder::new(FrameId(1), VarIdx(0)).build();
        let path_b = NavigationPathBuilder::new(FrameId(2), VarIdx(0)).build();
        let mut collector = CursorCollector::new();
        for (path, kind) in [
            (path_a.clone(), NodeKind::NoLocals),
            (path_b.clone(), NodeKind::NoFields),
        ] {
            let node = TreeNode {
                path,
                depth: 1,
                kind,
                phase: ExpansionPhase::Expanded,
                object_id: None,
                hidden: false,
            };
            collector.visit(&node);
        }
        let items = collector.into_items();
        assert_eq!(
            items,
            vec![RenderCursor::At(path_a), RenderCursor::InfoRow(path_b)]
        );
    }
}
