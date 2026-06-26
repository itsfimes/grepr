use crate::moonshot_common::looks_like_regex;
use crate::moonshot_matcher::MoonshotMatcher;
use aho_corasick::AhoCorasickBuilder;
use regex::bytes::Regex;
use std::io;

/// Validate `pattern` for the moonshot scanner.
///
/// Returns `Ok(pattern)` if the pattern is well-formed for both
/// the literal and regex matchers the moonshot pipeline can route
/// to.  Throws an `io::Error` of kind `InvalidInput` for any
/// compile-time failure.
///
/// The `pattern` and `ignore_case` flags are intentionally
/// thread-cheap to clone (a `String` and a `bool`) so the moonshot
/// scanner can be built per worker without sharing compilation
/// state.
#[derive(Clone)]
pub struct ThreadMatcher {
    pub pattern: String,
    pub ignore_case: bool,
}

impl ThreadMatcher {
    pub fn from_pattern(pattern: &str, ignore_case: bool) -> io::Result<Self> {
        if looks_like_regex(pattern) {
            let effective_pattern = if ignore_case {
                format!("(?i:{pattern})")
            } else {
                pattern.to_string()
            };
            // Validate by compiling the regex; the compiled `Regex`
            // is discarded because the moonshot scanner compiles
            // its own copy via `MoonshotMatcher::new`.
            let _ = Regex::new(&effective_pattern)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
        } else {
            // Validate by building the AhoCorasick automaton; the
            // built `AhoCorasick` is discarded because the
            // moonshot scanner uses `memmem::Finder` for literal
            // scans.
            let _ = AhoCorasickBuilder::new()
                .ascii_case_insensitive(ignore_case)
                .build([pattern.as_bytes()])
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
        }
        Ok(Self {
            pattern: pattern.to_string(),
            ignore_case,
        })
    }

    /// Build a [`MoonshotMatcher`] from the same pattern and
    /// `ignore_case` flag this `ThreadMatcher` was constructed with.
    /// The returned matcher is the whole-buffer vectorized scanner
    /// companion to the per-line `ThreadMatcher`; see
    /// `src/moonshot_matcher.rs` for details.
    pub fn to_moonshot(&self) -> io::Result<MoonshotMatcher> {
        MoonshotMatcher::new(&self.pattern, self.ignore_case)
    }
}
