use aho_corasick::{AhoCorasick, AhoCorasickBuilder};
use regex::bytes::Regex;
use std::io;

#[derive(Clone)]
pub enum ThreadMatcher {
    Literal(AhoCorasick),
    Regex(Regex),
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
            Ok(Self::Regex(re))
        } else {
            let ac = AhoCorasickBuilder::new()
                .ascii_case_insensitive(ignore_case)
                .build([pattern.as_bytes()])
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
            Ok(Self::Literal(ac))
        }
    }

    pub fn find_span(&self, bytes: &[u8]) -> Option<(usize, usize)> {
        match self {
            Self::Literal(ac) => ac.find(bytes).map(|m| (m.start(), m.end())),
            Self::Regex(re) => re.find(bytes).map(|m| (m.start(), m.end())),
        }
    }
}

pub fn looks_like_regex(pattern: &str) -> bool {
    pattern.bytes().any(|b| {
        matches!(
            b,
            b'.' | b'^'
                | b'$'
                | b'*'
                | b'+'
                | b'?'
                | b'('
                | b')'
                | b'['
                | b']'
                | b'{'
                | b'}'
                | b'|'
                | b'\\'
        )
    })
}
