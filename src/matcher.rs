use crate::moonshot_common::looks_like_regex;
use crate::moonshot_matcher::MoonshotMatcher;
use aho_corasick::{AhoCorasick, AhoCorasickBuilder};
use regex::bytes::Regex;
use std::io;

#[derive(Clone)]
pub enum ThreadMatcher {
    Literal {
        ac: AhoCorasick,
        pattern: String,
        ignore_case: bool,
    },
    Regex {
        re: Regex,
        pattern: String,
        ignore_case: bool,
    },
}

impl ThreadMatcher {
    pub fn from_pattern(pattern: &str, ignore_case: bool) -> io::Result<Self> {
        if looks_like_regex(pattern) {
            let effective_pattern = if ignore_case {
                format!("(?i:{pattern})")
            } else {
                pattern.to_string()
            };
            let re = Regex::new(&effective_pattern)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
            Ok(Self::Regex {
                re,
                pattern: pattern.to_string(),
                ignore_case,
            })
        } else {
            let ac = AhoCorasickBuilder::new()
                .ascii_case_insensitive(ignore_case)
                .build([pattern.as_bytes()])
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
            Ok(Self::Literal {
                ac,
                pattern: pattern.to_string(),
                ignore_case,
            })
        }
    }

    pub fn find_span(&self, bytes: &[u8]) -> Option<(usize, usize)> {
        match self {
            Self::Literal { ac, .. } => ac.find(bytes).map(|m| (m.start(), m.end())),
            Self::Regex { re, .. } => re.find(bytes).map(|m| (m.start(), m.end())),
        }
    }

    /// Build a [`MoonshotMatcher`] from the same pattern and
    /// `ignore_case` flag this `ThreadMatcher` was constructed with.
    /// The returned matcher is the whole-buffer vectorized scanner
    /// companion to the per-line `ThreadMatcher`; see
    /// `src/moonshot_matcher.rs` for details.
    pub fn to_moonshot(&self) -> io::Result<MoonshotMatcher> {
        let (pattern, ignore_case) = match self {
            Self::Literal {
                pattern,
                ignore_case,
                ..
            } => (pattern.as_str(), *ignore_case),
            Self::Regex {
                pattern,
                ignore_case,
                ..
            } => (pattern.as_str(), *ignore_case),
        };
        MoonshotMatcher::new(pattern, ignore_case)
    }
}
