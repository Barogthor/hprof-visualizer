//! Single source of truth for supported Java collection
//! types.
//!
//! Entry-count detection (`object_metadata`) keys off this
//! registry by short name. Pagination dispatch matches
//! package-qualified names in `pagination::COLLECTION_EXTRACTORS`
//! (a subset), cross-checked against this registry by test.

/// Returns `true` if `short_name` (the part after the
/// last `.` in a fully qualified class name) matches a
/// known collection type.
///
/// Case-insensitive comparison.
pub(crate) fn is_collection(short_name: &str) -> bool {
    COLLECTION_SUFFIXES
        .iter()
        .any(|&s| short_name.eq_ignore_ascii_case(s))
}

/// All recognised Java collection short class names.
///
/// This is the single source of truth. Types listed here
/// but not in `pagination::COLLECTION_EXTRACTORS` are
/// detected for entry-count display but not yet
/// paginated.
const COLLECTION_SUFFIXES: &[&str] = &[
    "HashMap",
    "LinkedHashMap",
    "TreeMap",
    "ConcurrentHashMap",
    "Hashtable",
    "ArrayList",
    "LinkedList",
    "Vector",
    "ArrayDeque",
    "HashSet",
    "LinkedHashSet",
    "TreeSet",
    "CopyOnWriteArrayList",
    "PriorityQueue",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_collection_matches_known_types() {
        assert!(is_collection("HashMap"));
        assert!(is_collection("ArrayList"));
        assert!(is_collection("LinkedList"));
        assert!(is_collection("HashSet"));
        assert!(is_collection("ConcurrentHashMap"));
    }

    #[test]
    fn is_collection_case_insensitive() {
        assert!(is_collection("hashmap"));
        assert!(is_collection("ARRAYLIST"));
    }

    #[test]
    fn is_collection_rejects_unknown() {
        assert!(!is_collection("WeirdMap"));
        assert!(!is_collection("String"));
        assert!(!is_collection(""));
    }
}
