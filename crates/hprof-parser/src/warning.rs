//! Typed, severity-aware parse warnings.
//!
//! Replaces the former `Vec<String>` warning channel
//! (PAR-06). Each variant carries exactly the fields its
//! [`Display`] needs to reproduce the pre-refactor message
//! verbatim, so nothing downstream that shows a warning
//! string changes wording. [`WarningSink`] caps warnings
//! *per variant*, so benign noise can never evict a
//! [`Severity::Critical`] data-loss signal.

use std::fmt;

use rustc_hash::FxHashMap;

use crate::tags::RecordTag;

/// How much a warning matters. `Critical` marks data loss
/// and is capped far more generously than benign warnings
/// (see [`MAX_CRITICAL_WARNINGS_PER_CATEGORY`]), so a benign
/// flood can never evict it, but a forged flood of criticals
/// is still bounded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    /// Data was lost or the stream desynchronised.
    Critical,
    /// A tolerated anomaly; indexing continued.
    Warning,
    /// Informational rollup (e.g. suppressed count).
    Info,
}

/// A non-fatal anomaly recorded during indexing.
///
/// The enum is `#[non_exhaustive]`: downstream crates must
/// not match it exhaustively (they format via [`Display`]).
/// New variants are added in-crate by later hardening tasks.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ParseWarning {
    /// Record header EOF (`record_scan.rs`).
    HeaderTruncated,
    /// A record's payload window runs past the file end.
    PayloadExceedsFile {
        tag: RecordTag,
        end: usize,
        file_size: usize,
    },
    /// A record's declared length overflows `usize`.
    PayloadLengthOverflow { tag: RecordTag, length: u32 },
    /// A record parsed but left trailing bytes unread.
    RecordExtraBytes {
        tag: RecordTag,
        offset: u64,
        consumed: u64,
        total: u32,
    },
    /// A known record type failed to parse.
    RecordParseFailed { tag: RecordTag, offset: u64 },
    /// A `CLASS_DUMP` parsed partially (unknown field type).
    PartialClassDump { offset: usize, class_object_id: u64 },
    /// A heap segment ended mid-record or on an unknown tag.
    HeapSegmentTruncated { offset: usize, bytes_unread: usize },
    /// A field name string id was absent from STRING records.
    MissingFieldNameString { name_string_id: u64 },
    /// A candidate segment had no entry point to jump to.
    MissingSegmentEntryPoint { segment_index: usize },
    /// Target object IDs were absent from every filter.
    ObjectIdsNotFound { count: usize, lowest: u64 },
    /// A BinaryFuse8 segment filter failed to build.
    SegmentFilterBuildFailed {
        segment_index: usize,
        id_count: usize,
        error: String,
    },
    /// A `LOAD_CLASS` had no matching `CLASS_DUMP`.
    ValidationLoadClassWithoutClassDump { class_object_id: u64 },
    /// A `super_class_id` cycle among class IDs.
    ValidationSuperClassCycle { class_ids: Vec<u64> },
    /// A string ref's offset/length was out of bounds (PAR-12).
    OutOfBoundsString { string_id: u64 },
    /// A class name string id was absent from STRING records (PAR-16).
    MissingClassNameString {
        class_object_id: u64,
        name_string_id: u64,
    },
    /// A thread-resolution round matched none of its fields (PAR-09).
    NoThreadFieldMatch { round: u8, fields: String },
    /// Rollup: warnings suppressed by the per-category cap.
    WarningsSuppressed { count: u64 },
}

impl ParseWarning {
    /// Returns this warning's [`Severity`].
    pub fn severity(&self) -> Severity {
        match self {
            ParseWarning::PayloadExceedsFile { .. }
            | ParseWarning::PayloadLengthOverflow { .. }
            | ParseWarning::PartialClassDump { .. }
            | ParseWarning::HeapSegmentTruncated { .. } => Severity::Critical,
            ParseWarning::WarningsSuppressed { .. } => Severity::Info,
            _ => Severity::Warning,
        }
    }
}

impl fmt::Display for ParseWarning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ParseWarning::HeaderTruncated => write!(f, "EOF mid-header"),
            ParseWarning::PayloadExceedsFile {
                tag,
                end,
                file_size,
            } => {
                write!(
                    f,
                    "record {tag} payload end {end} exceeds file size {file_size}"
                )
            }
            ParseWarning::PayloadLengthOverflow { tag, length } => {
                write!(f, "record {tag} payload length overflow: {length}")
            }
            ParseWarning::RecordExtraBytes {
                tag,
                offset,
                consumed,
                total,
            } => write!(
                f,
                "record {tag} at offset {offset}: parsed OK but consumed {consumed} of \
                 {total} bytes (extra bytes ignored)"
            ),
            ParseWarning::RecordParseFailed { tag, offset } => {
                write!(
                    f,
                    "record {tag} at offset {offset}: parse failed (truncated?)"
                )
            }
            ParseWarning::PartialClassDump {
                offset,
                class_object_id,
            } => write!(
                f,
                "CLASS_DUMP at absolute offset {offset} parsed partially for \
                 class_object_id=0x{class_object_id:x}; field metadata is incomplete"
            ),
            ParseWarning::HeapSegmentTruncated {
                offset,
                bytes_unread,
            } => write!(
                f,
                "heap segment truncated or unknown sub-tag at absolute offset {offset}: \
                 {bytes_unread} bytes unread"
            ),
            ParseWarning::MissingFieldNameString { name_string_id } => {
                write!(
                    f,
                    "field name string id {name_string_id} missing from STRING records"
                )
            }
            ParseWarning::MissingSegmentEntryPoint { segment_index } => {
                write!(
                    f,
                    "no entry point for segment {segment_index}; skipping filter lookup"
                )
            }
            ParseWarning::ObjectIdsNotFound { count, lowest } => write!(
                f,
                "{count} object ID(s) not found in any segment filter (lowest: 0x{lowest:X})"
            ),
            ParseWarning::SegmentFilterBuildFailed {
                segment_index,
                id_count,
                error,
            } => write!(
                f,
                "segment {segment_index}: BinaryFuse8 build failed ({id_count} IDs): {error}"
            ),
            ParseWarning::ValidationLoadClassWithoutClassDump { class_object_id } => write!(
                f,
                "validation: LOAD_CLASS class_object_id 0x{class_object_id:x} has no matching \
                 CLASS_DUMP sub-record"
            ),
            ParseWarning::ValidationSuperClassCycle { class_ids } => {
                let ids: Vec<String> = class_ids.iter().map(|id| format!("0x{id:x}")).collect();
                write!(
                    f,
                    "validation: super_class_id cycle detected among class IDs: [{}]",
                    ids.join(", ")
                )
            }
            ParseWarning::OutOfBoundsString { string_id } => write!(
                f,
                "string id {string_id} has an out-of-bounds offset/length; content unavailable"
            ),
            ParseWarning::MissingClassNameString {
                class_object_id,
                name_string_id,
            } => write!(
                f,
                "class name string id {name_string_id} for class 0x{class_object_id:x} missing \
                 from STRING records"
            ),
            ParseWarning::NoThreadFieldMatch { round, fields } => write!(
                f,
                "thread resolution round {round} matched none of the expected fields [{fields}]; \
                 thread names may be unresolved (JDK layout mismatch?)"
            ),
            ParseWarning::WarningsSuppressed { count } => {
                write!(f, "{count} additional warning(s) suppressed")
            }
        }
    }
}

/// Maximum benign warnings kept per [`ParseWarning`] variant
/// before the rest of that category are counted as suppressed.
/// [`Severity::Critical`] variants use the higher
/// [`MAX_CRITICAL_WARNINGS_PER_CATEGORY`] instead.
pub(crate) const MAX_WARNINGS_PER_CATEGORY: usize = 32;

/// Per-variant cap for [`Severity::Critical`] warnings. Far
/// above any legitimate dump's critical count, but bounded so a
/// forged file of millions of malformed segments cannot amplify
/// memory without limit (B-2).
pub(crate) const MAX_CRITICAL_WARNINGS_PER_CATEGORY: usize = 256;

/// Accumulates warnings with a per-variant cap.
///
/// Keeps at most [`MAX_WARNINGS_PER_CATEGORY`] warnings of
/// each benign variant, or [`MAX_CRITICAL_WARNINGS_PER_CATEGORY`]
/// for critical ones, tallying the overflow so callers can emit
/// a single rollup.
#[derive(Debug, Default)]
pub(crate) struct WarningSink {
    warnings: Vec<ParseWarning>,
    counts: FxHashMap<std::mem::Discriminant<ParseWarning>, usize>,
    suppressed: u64,
}

impl WarningSink {
    /// Pushes `w`, respecting the per-variant cap.
    pub(crate) fn push(&mut self, w: ParseWarning) {
        let cap = if w.severity() == Severity::Critical {
            MAX_CRITICAL_WARNINGS_PER_CATEGORY
        } else {
            MAX_WARNINGS_PER_CATEGORY
        };
        let disc = std::mem::discriminant(&w);
        let count = self.counts.entry(disc).or_insert(0);
        if *count < cap {
            *count += 1;
            self.warnings.push(w);
        } else {
            self.suppressed += 1;
        }
    }

    /// Pushes every warning in `iter`.
    pub(crate) fn extend(&mut self, iter: impl IntoIterator<Item = ParseWarning>) {
        for w in iter {
            self.push(w);
        }
    }

    /// Folds another sink in, preserving its suppressed tally.
    pub(crate) fn merge(&mut self, other: WarningSink) {
        self.suppressed += other.suppressed;
        self.extend(other.warnings);
    }

    /// Borrows the kept warnings as a slice.
    #[cfg(test)]
    pub(crate) fn as_slice(&self) -> &[ParseWarning] {
        &self.warnings
    }

    /// Consumes the sink, returning the kept warnings and the
    /// suppressed count (the caller appends the rollup).
    pub(crate) fn into_parts(self) -> (Vec<ParseWarning>, u64) {
        (self.warnings, self.suppressed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn critical_survives_150_benign_and_benign_dedups_to_cap() {
        let mut sink = WarningSink::default();
        for id in 0..150u64 {
            sink.push(ParseWarning::MissingFieldNameString { name_string_id: id });
        }
        sink.push(ParseWarning::HeapSegmentTruncated {
            offset: 4096,
            bytes_unread: 8,
        });
        let (warnings, suppressed) = sink.into_parts();

        let benign = warnings
            .iter()
            .filter(|w| matches!(w, ParseWarning::MissingFieldNameString { .. }))
            .count();
        assert_eq!(
            benign, MAX_WARNINGS_PER_CATEGORY,
            "benign variant capped per category"
        );
        assert_eq!(suppressed, (150 - MAX_WARNINGS_PER_CATEGORY) as u64);
        assert!(
            warnings
                .iter()
                .any(|w| matches!(w, ParseWarning::HeapSegmentTruncated { .. })),
            "the single critical warning must survive 150 benign ones"
        );
    }

    #[test]
    fn critical_warnings_are_bounded_under_flood() {
        let mut sink = WarningSink::default();
        // 10_000 malformed-segment criticals of ONE variant.
        for offset in 0..10_000usize {
            sink.push(ParseWarning::HeapSegmentTruncated {
                offset,
                bytes_unread: 2,
            });
        }
        let (kept, suppressed) = sink.into_parts();
        assert_eq!(
            kept.len(),
            MAX_CRITICAL_WARNINGS_PER_CATEGORY,
            "critical warnings of one variant must be capped, not unbounded"
        );
        assert_eq!(
            suppressed,
            (10_000 - MAX_CRITICAL_WARNINGS_PER_CATEGORY) as u64
        );
    }

    #[test]
    fn severity_classifies_data_loss_as_critical() {
        assert_eq!(
            ParseWarning::PartialClassDump {
                offset: 0,
                class_object_id: 1
            }
            .severity(),
            Severity::Critical
        );
        assert_eq!(
            ParseWarning::MissingFieldNameString { name_string_id: 1 }.severity(),
            Severity::Warning
        );
    }

    #[test]
    fn display_reproduces_legacy_strings_verbatim() {
        use crate::tags::RecordTag::LoadClass;
        // Pins each of the 13 pre-existing variants to today's
        // exact warning string, so the PAR-06 "TUI/CLI unchanged"
        // guarantee cannot silently drift in wording.
        let cases: Vec<(ParseWarning, &str)> = vec![
            (ParseWarning::HeaderTruncated, "EOF mid-header"),
            (
                ParseWarning::PayloadExceedsFile {
                    tag: LoadClass,
                    end: 40,
                    file_size: 32,
                },
                "record LOAD_CLASS(0x02) payload end 40 exceeds file size 32",
            ),
            (
                ParseWarning::PayloadLengthOverflow {
                    tag: LoadClass,
                    length: 4096,
                },
                "record LOAD_CLASS(0x02) payload length overflow: 4096",
            ),
            (
                ParseWarning::RecordExtraBytes {
                    tag: LoadClass,
                    offset: 8,
                    consumed: 5,
                    total: 12,
                },
                "record LOAD_CLASS(0x02) at offset 8: parsed OK but consumed 5 of 12 \
                 bytes (extra bytes ignored)",
            ),
            (
                ParseWarning::RecordParseFailed {
                    tag: LoadClass,
                    offset: 8,
                },
                "record LOAD_CLASS(0x02) at offset 8: parse failed (truncated?)",
            ),
            (
                ParseWarning::PartialClassDump {
                    offset: 16,
                    class_object_id: 0x100,
                },
                "CLASS_DUMP at absolute offset 16 parsed partially for \
                 class_object_id=0x100; field metadata is incomplete",
            ),
            (
                ParseWarning::HeapSegmentTruncated {
                    offset: 4096,
                    bytes_unread: 8,
                },
                "heap segment truncated or unknown sub-tag at absolute offset 4096: 8 bytes unread",
            ),
            (
                ParseWarning::MissingFieldNameString { name_string_id: 7 },
                "field name string id 7 missing from STRING records",
            ),
            (
                ParseWarning::MissingSegmentEntryPoint { segment_index: 3 },
                "no entry point for segment 3; skipping filter lookup",
            ),
            (
                ParseWarning::ObjectIdsNotFound {
                    count: 2,
                    lowest: 0x777,
                },
                "2 object ID(s) not found in any segment filter (lowest: 0x777)",
            ),
            (
                ParseWarning::SegmentFilterBuildFailed {
                    segment_index: 1,
                    id_count: 5,
                    error: "too many keys".to_string(),
                },
                "segment 1: BinaryFuse8 build failed (5 IDs): too many keys",
            ),
            (
                ParseWarning::ValidationLoadClassWithoutClassDump {
                    class_object_id: 0xA,
                },
                "validation: LOAD_CLASS class_object_id 0xa has no matching CLASS_DUMP sub-record",
            ),
            (
                ParseWarning::ValidationSuperClassCycle {
                    class_ids: vec![0x1, 0x2],
                },
                "validation: super_class_id cycle detected among class IDs: [0x1, 0x2]",
            ),
        ];
        for (w, expected) in cases {
            assert_eq!(format!("{w}"), expected, "Display drifted for {w:?}");
        }
    }
}
