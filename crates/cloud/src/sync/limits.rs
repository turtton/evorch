//! The bounds of one enumeration. Every value is provisional (ADR 0056).

const KIB: u64 = 1024;
const MIB: u64 = 1024 * KIB;

/// What one enumeration may hold and read. Exceeding a bound refuses the enumeration, except
/// for the two bounds of the excluded list, which only cut that list short.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Files of the manifest.
    pub max_entries: u64,
    /// Content bytes of all files.
    pub max_total_bytes: u64,
    /// Content bytes of one file, applied to the size before the read and to the bytes read.
    pub max_file_bytes: u64,
    /// Bytes of one relative path of the manifest.
    pub max_path_bytes: u64,
    /// Directories below the root on one path. It also bounds the descriptors held open.
    pub max_depth: u64,
    /// Names held for all directories the walk is inside of.
    pub max_pending_names: u64,
    /// Names read in total, excluded ones included.
    pub max_visited_names: u64,
    /// Bytes of all manifest paths.
    pub max_path_bytes_total: u64,
    /// Bytes of one ignore file.
    pub max_rule_file_bytes: u64,
    /// Lines of one ignore file that are neither blank nor a comment.
    pub max_rule_file_patterns: u64,
    /// Bytes of all ignore files whose rules apply at the same time.
    pub max_rule_bytes_held: u64,
    /// Patterns of all ignore files whose rules apply at the same time.
    pub max_rule_patterns_held: u64,
    /// Entries of the excluded list; the counts stay exact.
    pub max_listed_excluded: u64,
    /// Path bytes of the excluded list.
    pub max_listed_excluded_bytes: u64,
}

impl Limits {
    pub const PROVISIONAL: Self = Self {
        max_entries: 100_000,
        max_total_bytes: 2 * 1024 * MIB,
        max_file_bytes: 256 * MIB,
        max_path_bytes: 4096,
        max_depth: 128,
        max_pending_names: 100_000,
        max_visited_names: 1_000_000,
        max_path_bytes_total: 32 * MIB,
        max_rule_file_bytes: 512 * KIB,
        max_rule_file_patterns: 5_000,
        max_rule_bytes_held: 2 * MIB,
        max_rule_patterns_held: 20_000,
        max_listed_excluded: 10_000,
        max_listed_excluded_bytes: 4 * MIB,
    };
}

/// The bound that refused an enumeration: the field of [`Limits`] of the same name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LimitKind {
    Entries,
    TotalBytes,
    FileBytes,
    PathBytes,
    Depth,
    PendingNames,
    VisitedNames,
    PathBytesTotal,
    RuleFileBytes,
    RuleFilePatterns,
    RuleBytesHeld,
    RulePatternsHeld,
}
