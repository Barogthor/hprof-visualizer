//! Single source of truth for supported Java collection types.
//!
//! Both entry-count detection (`object_metadata`) and pagination dispatch
//! (`pagination::COLLECTION_EXTRACTORS`, a subset) key off the
//! **package-qualified** class name, so a user class that merely shares a
//! simple name with a JDK collection (`com.acme.HashMap`) is not mistaken for
//! one.

/// Returns `true` if `class_name` (a package-qualified class name, e.g.
/// `java.util.HashMap`) is a known JDK collection type.
///
/// Case-**sensitive** comparison: Java class names are case-sensitive, and this
/// must agree exactly with the case-sensitive pagination dispatch
/// (`pagination::match_extractor`) so a detected collection is always one the
/// dispatch can paginate. The parser normalises `/` to `.` (`record_scan.rs`),
/// so names arrive dotted.
pub(crate) fn is_collection(class_name: &str) -> bool {
    COLLECTION_CLASSES.contains(&class_name)
}

/// All recognised Java collection package-qualified class names.
///
/// This is the single source of truth. Types listed here but absent from
/// `pagination::COLLECTION_EXTRACTORS` are detected for entry-count display
/// but not yet paginated.
const COLLECTION_CLASSES: &[&str] = &[
    "java.util.HashMap",
    "java.util.LinkedHashMap",
    "java.util.TreeMap",
    "java.util.concurrent.ConcurrentHashMap",
    "java.util.Hashtable",
    "java.util.ArrayList",
    "java.util.LinkedList",
    "java.util.Vector",
    "java.util.ArrayDeque",
    "java.util.HashSet",
    "java.util.LinkedHashSet",
    "java.util.TreeSet",
    "java.util.concurrent.CopyOnWriteArrayList",
    "java.util.PriorityQueue",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_collection_matches_qualified_jdk_types() {
        assert!(is_collection("java.util.HashMap"));
        assert!(is_collection("java.util.ArrayList"));
        assert!(is_collection("java.util.LinkedList"));
        assert!(is_collection("java.util.HashSet"));
        assert!(is_collection("java.util.concurrent.ConcurrentHashMap"));
    }

    #[test]
    fn is_collection_is_case_sensitive() {
        // Java class names are case-sensitive; `java.util.hashmap` is a
        // different (nonexistent) class from `java.util.HashMap`. Matching must
        // agree exactly with the case-sensitive pagination dispatch.
        assert!(!is_collection("java.util.hashmap"));
        assert!(!is_collection("JAVA.UTIL.ARRAYLIST"));
    }

    #[test]
    fn is_collection_rejects_short_names_and_user_collisions() {
        // Bare short names no longer match — dispatch is package-qualified.
        assert!(!is_collection("HashMap"));
        assert!(!is_collection("ArrayList"));
        // A user class sharing a JDK simple name is not a collection.
        assert!(!is_collection("com.acme.HashMap"));
        assert!(!is_collection("String"));
        assert!(!is_collection(""));
    }
}
