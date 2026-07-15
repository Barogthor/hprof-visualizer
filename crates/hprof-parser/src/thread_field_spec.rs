//! JDK-version-dependent thread field names, injected by the
//! caller so the binary parser holds no standard-library
//! versioning knowledge (PAR-09).

/// Field names the thread-resolution rounds look for.
///
/// Round 1 harvests object refs whose field name is in
/// `name_fields` (JDK <19: `name`; JDK 19+: `holder`).
/// Round 2 harvests refs named in `value_fields` from the
/// String instance (`value`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadFieldSpec {
    /// Fields on a `Thread` carrying the name / holder ref.
    ///
    /// The **first** entry is treated as the field that holds
    /// the `String` name: round 2 only follows refs whose field
    /// name equals `name_fields[0]`. Order matters — put the
    /// name-bearing field first (e.g. `["name", "holder"]`, not
    /// `["holder", "name"]`), or the name will not be pre-cached
    /// and a spurious `NoThreadFieldMatch { round: 2 }` fires.
    pub name_fields: Vec<String>,
    /// Fields on a `String` carrying the backing array ref.
    pub value_fields: Vec<String>,
}

impl Default for ThreadFieldSpec {
    /// The HotSpot defaults exercised before this task:
    /// `name`/`holder` then `value`.
    fn default() -> Self {
        Self {
            name_fields: vec!["name".to_string(), "holder".to_string()],
            value_fields: vec!["value".to_string()],
        }
    }
}

impl ThreadFieldSpec {
    /// Borrows `name_fields` as `&[&str]` for `extract_obj_refs`.
    pub(crate) fn name_fields_refs(&self) -> Vec<&str> {
        self.name_fields.iter().map(String::as_str).collect()
    }

    /// Borrows `value_fields` as `&[&str]` for `extract_obj_refs`.
    pub(crate) fn value_fields_refs(&self) -> Vec<&str> {
        self.value_fields.iter().map(String::as_str).collect()
    }
}
