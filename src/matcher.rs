use crate::moonshot_common::looks_like_regex;
use crate::moonshot_matcher::MoonshotMatcher;
use aho_corasick::AhoCorasickBuilder;
use regex::bytes::Regex;
use std::io;

/// Cheap-to-clone per-worker pattern (a `String` + `bool`).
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
            // Validate by compiling; the scanner builds its own via `MoonshotMatcher::new`.
            let _ = Regex::new(&effective_pattern)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
        } else {
            // Validate by building; the scanner uses `memmem::Finder` for literal scans.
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

    /// Whole-buffer vectorized scanner companion to the per-line matcher;
    /// see `src/moonshot_matcher.rs` for details.
    pub fn to_moonshot(&self) -> io::Result<MoonshotMatcher> {
        MoonshotMatcher::new(&self.pattern, self.ignore_case)
    }
}
