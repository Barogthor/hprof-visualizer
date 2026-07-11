//! Compile-proof tests for the `tree_walk` scaffolding: `TreeNode`,
//! `NodeKind` and `TreeVisitor` wire together correctly. `walk_tree` itself
//! is `todo!()` until Task 2.2 and is not exercised here.

use super::*;
use crate::views::stack_view::{FrameId, NavigationPathBuilder, VarIdx};

/// Trivial visitor counting how many nodes it has seen.
struct CountingVisitor {
    visits: usize,
}

impl TreeVisitor for CountingVisitor {
    fn visit(&mut self, _node: &TreeNode<'_>) {
        self.visits += 1;
    }
}

#[test]
fn visitor_receives_constructed_node() {
    let path = NavigationPathBuilder::new(FrameId(1), VarIdx(0)).build();
    let node = TreeNode {
        path,
        depth: 1,
        kind: NodeKind::NoFields,
        phase: ExpansionPhase::Expanded,
        object_id: Some(42),
        hidden: false,
    };

    let mut visitor = CountingVisitor { visits: 0 };
    visitor.visit(&node);

    assert_eq!(visitor.visits, 1);
}
