//! The contract between the hprof engine and its frontends, plus the primitives shared by
//! every crate of the workspace.
//!
//! Two families, deliberately in one crate:
//! - **Product contract** — [`NavigationEngine`] and its four sub-traits, and the view models
//!   they return ([`ThreadInfo`], [`FrameInfo`], [`FieldValue`], [`CollectionPage`]…).
//!   `hprof-tui` depends on *this* and nothing else; `hprof-engine` implements it.
//! - **Cross-cutting primitives** — [`MemoryBudget`], [`MemorySize`], and the progress
//!   observers, shared by `hprof-parser`, `hprof-engine` and `hprof-cli`.
//!
//! This crate has no external dependencies, and must keep it that way.

mod budget;
pub mod memory_size;
pub mod navigation;
pub mod progress;
pub mod runtime_warning;
pub mod view_model;

pub use budget::MemoryBudget;
pub use memory_size::{MemorySize, fxhashmap_memory_size};
pub use navigation::{
    CollectionBrowser, EngineMetrics, NavigationEngine, ObjectInspector, ThreadNavigation,
};
pub use progress::{NullProgressObserver, ParseProgressObserver, ProgressNotifier};
pub use runtime_warning::RuntimeWarning;
pub use view_model::{
    CollectionPage, EntryInfo, FieldInfo, FieldValue, FrameInfo, LineNumber, ThreadInfo,
    ThreadState, VariableInfo,
};

#[cfg(feature = "test-utils")]
pub use progress::{ProgressEvent, TestObserver};
