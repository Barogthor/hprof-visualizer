//! User-facing message strings shared across more than one render site.
//!
//! Only duplicated literals and genuine "messages" live here. Formatting
//! fragments (toggles, entry labels, count suffixes) stay at their render site:
//! they have no meaning apart from it, and indirecting them buys nothing.

/// Expansion of an object failed — shown inline on the failed row.
pub(crate) const FAILED_TO_RESOLVE_OBJECT: &str = "Failed to resolve object";

/// A go-to-pin walk hit an object the engine cannot resolve.
pub(crate) const FAILED_TO_NAVIGATE: &str = "Failed to navigate — object not resolvable";

/// Fallback class name when the engine has none.
pub(crate) const UNKNOWN_CLASS: &str = "Object";

/// The favorites panel needs at least `MIN_WIDTH_FAVORITES_PANEL` columns.
pub(crate) const TERMINAL_TOO_NARROW: &str = "Terminal too narrow (< 120 cols)";

/// A pinned snapshot hit the object cap while being captured.
pub(crate) const PARTIAL_SNAPSHOT: &str = "  [!] partial snapshot — too many objects";

/// The pinned context moved under the walk; it restarts from the top.
pub(crate) const PIN_CONTEXT_CHANGED: &str = "Pin context changed, retrying...";

/// A background worker died before delivering its result.
pub(crate) const WORKER_DISCONNECTED: &str = "Worker thread disconnected";

/// Escape cancels an in-flight go-to-pin navigation.
pub(crate) const CANCEL_NAVIGATION: &str = "Cancel navigation";

/// No frames to display in the stack panel.
pub(crate) const NO_FRAMES: &str = "(no frames)";

/// An expanded object has no fields.
pub(crate) const NO_FIELDS: &str = "(no fields)";

/// A frame has no local variables.
pub(crate) const NO_LOCALS: &str = "(no locals)";

/// The thread list has no entries to show.
pub(crate) const NO_THREADS: &str = "No threads";

/// The favorites panel has no pinned items.
pub(crate) const NO_FAVORITES: &str = "(no favorites)";

/// Hint shown in the thread list search field when idle.
pub(crate) const PRESS_SLASH_TO_SEARCH: &str = "Press / to search";

/// Placeholder row shown while a chunk or object is still loading.
pub(crate) const LOADING_ROW: &str = "~ Loading...";
