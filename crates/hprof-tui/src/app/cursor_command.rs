//! Translation of a stack-panel cursor into an executable command.
//!
//! Two pure functions decouple *what node the cursor is on* from *what a
//! key press should do*: [`classify_cursor`] resolves a [`CursorNode`] from
//! the [`StackState`] (calling the existing `selected_*` selectors once), and
//! [`command_for`] maps a `(CursorNode, Intent)` pair to an optional
//! [`NodeCommand`]. `App::execute` is the only impure part. The mapping is a
//! frozen contract: L4's unified walker must keep this module's table green.

use crate::views::stack_view::{
    ChunkState, ExpansionPhase, NavigationPath, PathSegment, RenderCursor, StackState,
};

/// Discriminant of [`crate::views::stack_view::ChunkState`] without its
/// payload, so a [`CursorNode`] stays cheap to build and compare.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ChunkKind {
    Collapsed,
    Loaded,
    Loading,
}

/// The semantic node the stack cursor currently sits on.
///
/// Resolved once by [`classify_cursor`]; carries any already-looked-up id so
/// there is no second lookup in the command layer (TUI-12).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CursorNode {
    /// A stack frame header. `expanded` is `is_expanded(fid)`.
    Frame { fid: u64, expanded: bool },
    /// A collection value. `cid` is its object id, `open` iff a chunk map exists.
    Collection {
        cid: u64,
        entry_count: u64,
        open: bool,
        path: NavigationPath,
    },
    /// An expandable object reference at `path` with its current `phase`.
    Object {
        oid: u64,
        phase: ExpansionPhase,
        path: NavigationPath,
    },
    /// A chunk section header inside a paginated collection.
    Chunk {
        cid: u64,
        offset: usize,
        limit: usize,
        state: ChunkKind,
    },
    /// A collapsible `[static fields]` section header.
    StaticSection {
        path: NavigationPath,
        expanded: bool,
    },
    /// Any non-actionable row (cyclic, overflow, loading, failed, no frames,
    /// or an `At` row with no resolvable id).
    Inert,
}

/// The user's directional intent. `Expand`=Right, `Collapse`=Left, `Toggle`=Enter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Intent {
    Expand,
    #[allow(dead_code)]
    Collapse,
    #[allow(dead_code)]
    Toggle,
}

/// A resolved action for `App::execute` to perform. Pure data — no engine calls.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NodeCommand {
    ExpandFrame(u64),
    CollapseFrame(u64),
    StartObject {
        oid: u64,
        path: NavigationPath,
    },
    /// `recursive` selects `collapse_object_recursive` + prefix purge (var /
    /// collection-entry) vs `collapse_object` + object-id purge (field).
    CollapseObject {
        oid: u64,
        path: NavigationPath,
        recursive: bool,
    },
    StartCollection {
        cid: u64,
        entry_count: u64,
        path: NavigationPath,
    },
    CollapseCollection {
        cid: u64,
        path: NavigationPath,
    },
    LoadChunk {
        cid: u64,
        offset: usize,
        limit: usize,
    },
    ToggleChunk {
        cid: u64,
        offset: usize,
    },
    ToggleStaticSection(NavigationPath),
    NavigateToParent,
}

/// Whether collapsing an object at `path` recurses (var / collection-entry) or
/// stays shallow (field / static-field). Preserves the existing divergence.
fn object_collapse_recursive(path: &NavigationPath) -> bool {
    !matches!(
        path.segments().last(),
        Some(PathSegment::Field(_)) | Some(PathSegment::StaticField(_))
    )
}

/// Maps a `Frame` cursor + [`Intent`] to its command, or `None` for a no-op.
fn frame_command(fid: u64, expanded: bool, intent: Intent) -> Option<NodeCommand> {
    use NodeCommand as C;
    match intent {
        Intent::Expand => (!expanded).then_some(C::ExpandFrame(fid)),
        Intent::Collapse => expanded.then_some(C::CollapseFrame(fid)),
        Intent::Toggle => Some(if expanded {
            C::CollapseFrame(fid)
        } else {
            C::ExpandFrame(fid)
        }),
    }
}

/// Maps a `Collection` cursor + [`Intent`] to its command, or `None`.
fn collection_command(
    cid: u64,
    entry_count: u64,
    open: bool,
    path: NavigationPath,
    intent: Intent,
) -> Option<NodeCommand> {
    use NodeCommand as C;
    match intent {
        Intent::Expand => (entry_count != 0 && !open).then_some(C::StartCollection {
            cid,
            entry_count,
            path,
        }),
        Intent::Collapse => Some(if open {
            C::CollapseCollection { cid, path }
        } else {
            C::NavigateToParent
        }),
        Intent::Toggle => {
            if entry_count == 0 {
                None
            } else if open {
                Some(C::CollapseCollection { cid, path })
            } else {
                Some(C::StartCollection {
                    cid,
                    entry_count,
                    path,
                })
            }
        }
    }
}

/// Maps an `Object` cursor + [`Intent`] to its command, or `None`.
fn object_command(
    oid: u64,
    phase: ExpansionPhase,
    path: NavigationPath,
    intent: Intent,
) -> Option<NodeCommand> {
    use NodeCommand as C;
    let recursive = object_collapse_recursive(&path);
    match intent {
        Intent::Expand => {
            matches!(phase, ExpansionPhase::Collapsed).then_some(C::StartObject { oid, path })
        }
        Intent::Collapse => Some(match phase {
            ExpansionPhase::Expanded => C::CollapseObject {
                oid,
                path,
                recursive,
            },
            _ => C::NavigateToParent,
        }),
        Intent::Toggle => match phase {
            ExpansionPhase::Collapsed => Some(C::StartObject { oid, path }),
            ExpansionPhase::Expanded => Some(C::CollapseObject {
                oid,
                path,
                recursive,
            }),
            ExpansionPhase::Failed | ExpansionPhase::Loading => None,
        },
    }
}

/// Maps a `Chunk` cursor + [`Intent`] to its command, or `None`.
fn chunk_command(
    cid: u64,
    offset: usize,
    limit: usize,
    state: ChunkKind,
    intent: Intent,
) -> Option<NodeCommand> {
    use NodeCommand as C;
    match intent {
        Intent::Expand => {
            matches!(state, ChunkKind::Collapsed).then_some(C::LoadChunk { cid, offset, limit })
        }
        Intent::Collapse => Some(C::NavigateToParent),
        Intent::Toggle => match state {
            ChunkKind::Collapsed => Some(C::LoadChunk { cid, offset, limit }),
            ChunkKind::Loaded => Some(C::ToggleChunk { cid, offset }),
            ChunkKind::Loading => None,
        },
    }
}

/// Maps a `StaticSection` cursor + [`Intent`] to its command, or `None`.
fn static_section_command(
    path: NavigationPath,
    expanded: bool,
    intent: Intent,
) -> Option<NodeCommand> {
    use NodeCommand as C;
    match intent {
        Intent::Expand => (!expanded).then_some(C::ToggleStaticSection(path)),
        Intent::Collapse => Some(if expanded {
            C::ToggleStaticSection(path)
        } else {
            C::NavigateToParent
        }),
        Intent::Toggle => Some(C::ToggleStaticSection(path)),
    }
}

/// Maps a `(CursorNode, Intent)` to the command to run, or `None` for a no-op.
///
/// Pure: no engine, no `App`. Delegates each node kind to a small helper; the
/// full table is exercised by this module's tests and is the contract L4 must
/// preserve.
pub(crate) fn command_for(node: CursorNode, intent: Intent) -> Option<NodeCommand> {
    use CursorNode as N;
    match node {
        N::Frame { fid, expanded } => frame_command(fid, expanded, intent),
        N::Collection {
            cid,
            entry_count,
            open,
            path,
        } => collection_command(cid, entry_count, open, path, intent),
        N::Object { oid, phase, path } => object_command(oid, phase, path, intent),
        N::Chunk {
            cid,
            offset,
            limit,
            state,
        } => chunk_command(cid, offset, limit, state, intent),
        N::StaticSection { path, expanded } => static_section_command(path, expanded, intent),
        N::Inert => match intent {
            Intent::Collapse => Some(NodeCommand::NavigateToParent),
            Intent::Expand | Intent::Toggle => None,
        },
    }
}

/// Resolves the [`CursorNode`] under the cursor by calling the existing
/// `selected_*` selectors once. Pure read of [`StackState`].
pub(crate) fn classify_cursor(s: &StackState) -> CursorNode {
    match s.cursor().clone() {
        RenderCursor::At(path) => classify_at(s, path),
        RenderCursor::ChunkSection(..) => classify_chunk(s),
        RenderCursor::SectionHeader(path) => {
            let expanded = s.is_static_section_expanded(&path);
            CursorNode::StaticSection { path, expanded }
        }
        RenderCursor::NoFrames
        | RenderCursor::LoadingNode(_)
        | RenderCursor::FailedNode(_)
        | RenderCursor::CyclicNode(_)
        | RenderCursor::OverflowRow(_) => CursorNode::Inert,
    }
}

/// Classifies an `At(path)` cursor by segment depth: frame (1), var (2), or
/// a deeper field/entry node.
fn classify_at(s: &StackState, path: NavigationPath) -> CursorNode {
    match path.segments().len() {
        1 => match s.selected_frame_id() {
            Some(fid) => CursorNode::Frame {
                fid,
                expanded: s.is_expanded(fid),
            },
            None => CursorNode::Inert,
        },
        2 => classify_var(s, path),
        _ => classify_deep(s, path),
    }
}

/// Classifies a depth-2 `At(path)` cursor (a local variable) as a
/// `Collection` or `Object`, or `Inert` if nothing is selected.
fn classify_var(s: &StackState, path: NavigationPath) -> CursorNode {
    let Some(oid) = s.selected_object_id() else {
        return CursorNode::Inert;
    };
    if let Some(entry_count) = s.selected_var_entry_count() {
        let open = s.collection_chunks_map().contains_key(&oid);
        return CursorNode::Collection {
            cid: oid,
            entry_count,
            open,
            path,
        };
    }
    CursorNode::Object {
        oid,
        phase: s.expansion_state_for_path(&path),
        path,
    }
}

/// Classifies a depth-3+ `At(path)` cursor by its last path segment
/// (field, static field, or collection entry).
fn classify_deep(s: &StackState, path: NavigationPath) -> CursorNode {
    match path.segments().last() {
        Some(PathSegment::Field(_)) => classify_ref(
            s,
            path,
            s.selected_field_collection_info(),
            s.selected_field_ref_id(),
        ),
        Some(PathSegment::StaticField(_)) => classify_ref(
            s,
            path,
            s.selected_static_field_collection_info(),
            s.selected_static_field_ref_id(),
        ),
        Some(PathSegment::CollectionEntry(_, _)) => classify_entry(s, path),
        _ => CursorNode::Inert,
    }
}

/// Classifies a field/static-field cursor as a `Collection` (if it holds
/// one) or an `Object` reference, or `Inert` if neither resolves.
fn classify_ref(
    s: &StackState,
    path: NavigationPath,
    coll_info: Option<(u64, u64)>,
    ref_id: Option<u64>,
) -> CursorNode {
    if let Some((cid, entry_count)) = coll_info {
        let open = s.collection_chunks_map().contains_key(&cid);
        return CursorNode::Collection {
            cid,
            entry_count,
            open,
            path,
        };
    }
    match ref_id {
        Some(oid) => CursorNode::Object {
            oid,
            phase: s.expansion_state_for_path(&path),
            path,
        },
        None => CursorNode::Inert,
    }
}

/// Classifies a `CollectionEntry` cursor as a nested `Collection` or `Object`.
fn classify_entry(s: &StackState, path: NavigationPath) -> CursorNode {
    let Some(oid) = s.selected_collection_entry_ref_id() else {
        return CursorNode::Inert;
    };
    if let Some(entry_count) = s.selected_collection_entry_count() {
        let open = s.collection_chunks_map().contains_key(&oid);
        return CursorNode::Collection {
            cid: oid,
            entry_count,
            open,
            path,
        };
    }
    CursorNode::Object {
        oid,
        phase: s.expansion_state_for_path(&path),
        path,
    }
}

/// Classifies a `ChunkSection` cursor by looking up its chunk state.
fn classify_chunk(s: &StackState) -> CursorNode {
    let Some((cid, offset, limit)) = s.selected_chunk_info() else {
        return CursorNode::Inert;
    };
    let state = match s.chunk_state(cid, offset) {
        Some(ChunkState::Collapsed) => ChunkKind::Collapsed,
        Some(ChunkState::Loaded(_)) => ChunkKind::Loaded,
        Some(ChunkState::Loading) => ChunkKind::Loading,
        None => return CursorNode::Inert,
    };
    CursorNode::Chunk {
        cid,
        offset,
        limit,
        state,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::views::stack_view::{FrameId, NavigationPathBuilder, VarIdx};

    fn var_path() -> NavigationPath {
        NavigationPathBuilder::new(FrameId(1), VarIdx(0)).build()
    }

    fn field_path() -> NavigationPath {
        use crate::views::stack_view::FieldIdx;
        NavigationPathBuilder::new(FrameId(1), VarIdx(0))
            .field(FieldIdx(0))
            .build()
    }

    fn entry_path() -> NavigationPath {
        use crate::views::stack_view::{CollectionId, EntryIdx};
        NavigationPathBuilder::new(FrameId(1), VarIdx(0))
            .collection_entry(CollectionId(9), EntryIdx(0))
            .build()
    }

    #[test]
    fn frame_commands() {
        let e = |ex| CursorNode::Frame {
            fid: 7,
            expanded: ex,
        };
        assert_eq!(
            command_for(e(false), Intent::Expand),
            Some(NodeCommand::ExpandFrame(7))
        );
        assert_eq!(command_for(e(true), Intent::Expand), None);
        assert_eq!(
            command_for(e(true), Intent::Collapse),
            Some(NodeCommand::CollapseFrame(7))
        );
        assert_eq!(command_for(e(false), Intent::Collapse), None);
        assert_eq!(
            command_for(e(false), Intent::Toggle),
            Some(NodeCommand::ExpandFrame(7))
        );
        assert_eq!(
            command_for(e(true), Intent::Toggle),
            Some(NodeCommand::CollapseFrame(7))
        );
    }

    #[test]
    fn collection_commands() {
        let n = |ec, open| CursorNode::Collection {
            cid: 3,
            entry_count: ec,
            open,
            path: var_path(),
        };
        let start = NodeCommand::StartCollection {
            cid: 3,
            entry_count: 5,
            path: var_path(),
        };
        let coll = NodeCommand::CollapseCollection {
            cid: 3,
            path: var_path(),
        };
        assert_eq!(
            command_for(n(5, false), Intent::Expand),
            Some(start.clone())
        );
        assert_eq!(command_for(n(0, false), Intent::Expand), None);
        assert_eq!(command_for(n(5, true), Intent::Expand), None);
        assert_eq!(
            command_for(n(5, true), Intent::Collapse),
            Some(coll.clone())
        );
        assert_eq!(
            command_for(n(5, false), Intent::Collapse),
            Some(NodeCommand::NavigateToParent)
        );
        assert_eq!(command_for(n(5, false), Intent::Toggle), Some(start));
        assert_eq!(command_for(n(5, true), Intent::Toggle), Some(coll));
        assert_eq!(command_for(n(0, false), Intent::Toggle), None);
    }

    #[test]
    fn object_commands_and_recursion() {
        let obj = |ph, p: NavigationPath| CursorNode::Object {
            oid: 4,
            phase: ph,
            path: p,
        };
        // Expand: only Collapsed starts.
        assert_eq!(
            command_for(obj(ExpansionPhase::Collapsed, var_path()), Intent::Expand),
            Some(NodeCommand::StartObject {
                oid: 4,
                path: var_path()
            })
        );
        assert_eq!(
            command_for(obj(ExpansionPhase::Expanded, var_path()), Intent::Expand),
            None
        );
        assert_eq!(
            command_for(obj(ExpansionPhase::Loading, var_path()), Intent::Expand),
            None
        );
        // Collapse recursion: var & entry recursive, field non-recursive.
        assert_eq!(
            command_for(obj(ExpansionPhase::Expanded, var_path()), Intent::Collapse),
            Some(NodeCommand::CollapseObject {
                oid: 4,
                path: var_path(),
                recursive: true
            })
        );
        assert_eq!(
            command_for(
                obj(ExpansionPhase::Expanded, entry_path()),
                Intent::Collapse
            ),
            Some(NodeCommand::CollapseObject {
                oid: 4,
                path: entry_path(),
                recursive: true
            })
        );
        assert_eq!(
            command_for(
                obj(ExpansionPhase::Expanded, field_path()),
                Intent::Collapse
            ),
            Some(NodeCommand::CollapseObject {
                oid: 4,
                path: field_path(),
                recursive: false
            })
        );
        // Collapse on non-expanded → navigate to parent.
        for ph in [
            ExpansionPhase::Collapsed,
            ExpansionPhase::Loading,
            ExpansionPhase::Failed,
        ] {
            assert_eq!(
                command_for(obj(ph, var_path()), Intent::Collapse),
                Some(NodeCommand::NavigateToParent)
            );
        }
        // Toggle.
        assert_eq!(
            command_for(obj(ExpansionPhase::Collapsed, var_path()), Intent::Toggle),
            Some(NodeCommand::StartObject {
                oid: 4,
                path: var_path()
            })
        );
        assert_eq!(
            command_for(obj(ExpansionPhase::Expanded, field_path()), Intent::Toggle),
            Some(NodeCommand::CollapseObject {
                oid: 4,
                path: field_path(),
                recursive: false
            })
        );
        assert_eq!(
            command_for(obj(ExpansionPhase::Failed, var_path()), Intent::Toggle),
            None
        );
        assert_eq!(
            command_for(obj(ExpansionPhase::Loading, var_path()), Intent::Toggle),
            None
        );
    }

    #[test]
    fn chunk_commands() {
        let n = |st| CursorNode::Chunk {
            cid: 8,
            offset: 100,
            limit: 50,
            state: st,
        };
        let load = NodeCommand::LoadChunk {
            cid: 8,
            offset: 100,
            limit: 50,
        };
        assert_eq!(
            command_for(n(ChunkKind::Collapsed), Intent::Expand),
            Some(load.clone())
        );
        assert_eq!(command_for(n(ChunkKind::Loaded), Intent::Expand), None);
        assert_eq!(command_for(n(ChunkKind::Loading), Intent::Expand), None);
        assert_eq!(
            command_for(n(ChunkKind::Collapsed), Intent::Collapse),
            Some(NodeCommand::NavigateToParent)
        );
        assert_eq!(
            command_for(n(ChunkKind::Collapsed), Intent::Toggle),
            Some(load)
        );
        assert_eq!(
            command_for(n(ChunkKind::Loaded), Intent::Toggle),
            Some(NodeCommand::ToggleChunk {
                cid: 8,
                offset: 100
            })
        );
        assert_eq!(command_for(n(ChunkKind::Loading), Intent::Toggle), None);
    }

    #[test]
    fn static_section_and_inert_commands() {
        let sec = |ex| CursorNode::StaticSection {
            path: field_path(),
            expanded: ex,
        };
        let toggle = NodeCommand::ToggleStaticSection(field_path());
        assert_eq!(
            command_for(sec(false), Intent::Expand),
            Some(toggle.clone())
        );
        assert_eq!(command_for(sec(true), Intent::Expand), None);
        assert_eq!(
            command_for(sec(true), Intent::Collapse),
            Some(toggle.clone())
        );
        assert_eq!(
            command_for(sec(false), Intent::Collapse),
            Some(NodeCommand::NavigateToParent)
        );
        assert_eq!(
            command_for(sec(false), Intent::Toggle),
            Some(toggle.clone())
        );
        assert_eq!(command_for(sec(true), Intent::Toggle), Some(toggle));
        assert_eq!(command_for(CursorNode::Inert, Intent::Expand), None);
        assert_eq!(
            command_for(CursorNode::Inert, Intent::Collapse),
            Some(NodeCommand::NavigateToParent)
        );
        assert_eq!(command_for(CursorNode::Inert, Intent::Toggle), None);
    }
}
