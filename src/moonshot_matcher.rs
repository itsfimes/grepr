// ---------------------------------------------------------------------------
// Moonshot matcher (grepr main integration)
//
// Mirrors the `moonshot::MoonshotMatcher` / `RegexFinder` pair from
// the prototype in `./moonshot/grepr-moonshot/src/moonshot.rs`, but
// structured as a per-matcher component to be reused by `search.rs`:
//
//   * `MoonshotMatcher::new(pattern, ignore_case)` builds either a
//     `memmem::Finder` (literal) or a `regex::bytes::Regex` plus an
//     optional HIR-derived substring prefilter (regex).
//   * `MoonshotMatcher::find_iter(data, line_index)` is a
//     `find_iter`-style scan that returns absolute byte offsets,
//     rejects cross-line matches, and enforces one-match-per-line.
//   * `MoonshotMatcher::rare_byte_filter()` exposes the 2-byte
//     n-gram negative filter so callers can short-circuit before
//     invoking `find_iter`.
//
// The soundness properties of the prototype prefilter are preserved:
//
//   * For `-i` regex mode, the effective `(?i:...)` regex is built
//     from the wrapped pattern, but the rare-byte prefilter is
//     extracted from the *original* (unwrapped) pattern —
//     `(?i:...)` makes the HIR contain `Class` nodes for every
//     literal character and defeats literal extraction.  Pulling
//     the prefilter from the original keeps the 2-byte gate active.
//
//   * For `-i` literal mode, the needle is ASCII-lowercased and
//     the rare-byte filter is built from the same lowercased bytes
//     so it operates on the same byte stream the finder scans
//     (after the consumer has lowercased the buffer).
//
// Cross-line rejection mirrors the prototype:
//
//   * Literal: a match whose `start + needle_len > line_end` is
//     rejected (it would span a newline).
//   * Regex: a match whose `end > line_end` is rejected and
//     position advances to `start + 1` (not `end`) so same-line
//     matches starting between `start` and `end` are not skipped.
// ---------------------------------------------------------------------------

use crate::moonshot_common::{LineIndex, RareByteFilter, looks_like_regex};
use memchr::memmem;
use regex::bytes::Regex;
use regex_syntax::Parser;
use regex_syntax::hir::{Hir, HirKind, Literal};
use std::io;

/// Minimum prefilter literal length (in bytes) worth bothering with.
/// Shorter prefilters produce too many candidates to be useful.
const MIN_PREFILTER_LEN: usize = 2;

// ---------------------------------------------------------------------------
// RegexFinder
// ---------------------------------------------------------------------------

/// A compiled regex plus an optional literal-substring prefilter.
///
/// The prefilter is a byte sequence that the regex *requires* to
/// appear in any match.  When present, it acts as a cheap gate: if
/// `memmem::Finder` cannot find the prefilter in the buffer, the
/// regex cannot match either, and `find_iter` returns no hits
/// without invoking the regex engine.
///
/// `prefilter_pattern` carries the prefilter's *original* bytes
/// (already lowercased for `-i` mode).  It is kept alongside the
/// `memmem::Finder` so callers can build a [`RareByteFilter`] from
/// the same bytes the gate operates on.
pub struct RegexFinder {
    /// The compiled regex.
    pub regex: Regex,
    /// Optional `memmem` prefilter, if a required literal substring
    /// of length >= [`MIN_PREFILTER_LEN`] was extracted.
    pub prefilter: Option<memmem::Finder<'static>>,
    /// The prefilter's pattern as a `Vec<u8>` (kept so callers can
    /// build a `RareByteFilter` from the same bytes the gate uses).
    pub prefilter_pattern: Option<Vec<u8>>,
}

impl RegexFinder {
    /// Build a `RegexFinder` from a regex pattern string, attempting
    /// to extract a required literal prefilter via `regex_syntax`.
    pub fn new(pattern: &str) -> Result<Self, regex::Error> {
        let regex = Regex::new(pattern)?;
        let prefilter_str = extract_prefilter(pattern);
        let prefilter_bytes: Option<Vec<u8>> = prefilter_str.map(|s| s.into_bytes());
        let prefilter = prefilter_bytes
            .as_deref()
            .filter(|s| s.len() >= MIN_PREFILTER_LEN)
            .map(|s| memmem::Finder::new(s).into_owned());
        Ok(Self {
            regex,
            prefilter,
            prefilter_pattern: prefilter_bytes,
        })
    }
}

// ---------------------------------------------------------------------------
// MoonshotMatcher
// ---------------------------------------------------------------------------

/// Either a literal substring matcher (`memmem::Finder`) or a
/// regex matcher (`RegexFinder`).  Built once per scanner and
/// shared across files.
pub enum MoonshotMatcher {
    /// Case-sensitive or case-insensitive literal substring matcher.
    /// The needle is the *lowercased* bytes for `-i` mode; the
    /// consumer is responsible for providing a lowercased buffer.
    Literal(memmem::Finder<'static>),
    /// Regex matcher with optional literal prefilter.
    Regex(RegexFinder),
}

impl MoonshotMatcher {
    /// Build a moonshot matcher from a `pattern`.  When
    /// `ignore_case` is `true`:
    ///   * regex patterns are wrapped in `(?i:...)`,
    ///   * literal patterns have their needle ASCII-lowercased.
    ///
    /// In both modes the consumer must ASCII-lowercase the buffer
    /// before passing it to [`find_iter`](Self::find_iter) when
    /// `ignore_case` is `true`.
    pub fn new(pattern: &str, ignore_case: bool) -> io::Result<Self> {
        if looks_like_regex(pattern) {
            let effective = if ignore_case {
                format!("(?i:{pattern})")
            } else {
                pattern.to_string()
            };
            let regex = Regex::new(&effective)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;

            // Build the substring prefilter and rare-byte filter
            // signature from the *original* (non-`(?i:...)`)
            // pattern.  The wrapper turns literal characters into
            // `Class` HIR nodes, defeating `extract_prefilter`; the
            // original pattern yields a real required-literal byte
            // string.  Lowercase the result for `-i` so the prefilter
            // matches the lowercased buffer the consumer will scan.
            let prefilter_str = extract_prefilter(pattern);
            let prefilter_bytes: Option<Vec<u8>> = prefilter_str.map(|s| {
                if ignore_case {
                    s.to_ascii_lowercase().into_bytes()
                } else {
                    s.into_bytes()
                }
            });
            let prefilter = prefilter_bytes
                .as_deref()
                .filter(|s| s.len() >= MIN_PREFILTER_LEN)
                .map(|s| memmem::Finder::new(s).into_owned());

            Ok(Self::Regex(RegexFinder {
                regex,
                prefilter,
                prefilter_pattern: prefilter_bytes,
            }))
        } else {
            // Literal mode: ASCII-lowercase the needle for `-i`
            // matching.  The rare-byte filter is built from the
            // same lowercased bytes so it operates on the same
            // byte stream the finder scans.
            let needle: Vec<u8> = if ignore_case {
                pattern
                    .as_bytes()
                    .iter()
                    .map(|b| b.to_ascii_lowercase())
                    .collect()
            } else {
                pattern.as_bytes().to_vec()
            };
            let finder = memmem::Finder::new(needle.as_slice()).into_owned();
            Ok(Self::Literal(finder))
        }
    }

    /// Return the 2-byte n-gram (or single-byte) rare-byte negative
    /// filter for this matcher.  Callers can use it to short-circuit
    /// before invoking [`find_iter`](Self::find_iter).
    ///
    /// The filter is built from the same bytes the underlying
    /// scanner operates on (the lowercased needle for `-i` literal
    /// mode, the lowercased prefilter for `-i` regex mode).
    pub fn rare_byte_filter(&self) -> Option<RareByteFilter> {
        match self {
            Self::Literal(finder) => RareByteFilter::from_pattern(finder.needle()),
            Self::Regex(rf) => rf
                .prefilter_pattern
                .as_deref()
                .and_then(RareByteFilter::from_pattern),
        }
    }

    /// Scan `data` for matches and return their absolute byte
    /// offsets as `(start, end)` pairs.
    ///
    /// Behaviour:
    ///   * **Literal mode** uses `memmem::Finder::find_iter` and
    ///     rejects hits where `start + needle_len > line_end` (the
    ///     match would span a `\n`).
    ///   * **Regex mode** first applies the optional `memmem`
    ///     substring prefilter as a gate (no hits if the prefilter
    ///     is absent in the buffer), then uses
    ///     `regex::Regex::find_at` with manual position advance
    ///     that moves to `start + 1` after a cross-line rejection
    ///     so same-line matches starting between `start` and `end`
    ///     are not skipped.
    ///   * Both branches enforce grep's "at most one match per
    ///     line" semantics by tracking the last emitted line
    ///     start.
    ///
    /// For `-i` mode the buffer must be the ASCII-lowercased copy
    /// of the original data; both the literal and the regex branch
    /// operate on the same byte stream.
    pub fn find_iter(&self, data: &[u8], line_index: &LineIndex) -> Vec<(usize, usize)> {
        match self {
            Self::Literal(finder) => {
                let needle_len = finder.needle().len();
                let mut hits: Vec<(usize, usize)> = Vec::new();
                let mut last_line_start: Option<usize> = None;
                for offset in finder.find_iter(data) {
                    let (line_start, line_end) = line_index.line_bounds(offset);
                    // Reject literal matches that would span a
                    // newline.  Per-line grep never produces
                    // cross-line literal matches.
                    if offset + needle_len > line_end {
                        continue;
                    }
                    if Some(line_start) == last_line_start {
                        continue;
                    }
                    last_line_start = Some(line_start);
                    hits.push((offset, offset + needle_len));
                }
                hits
            }
            Self::Regex(rf) => {
                // Optional substring prefilter gate: if the regex
                // requires a literal substring that the buffer
                // doesn't contain, skip the regex entirely.
                if let Some(prefilter) = &rf.prefilter
                    && prefilter.find_iter(data).next().is_none()
                {
                    return Vec::new();
                }
                let mut hits: Vec<(usize, usize)> = Vec::new();
                let mut last_line_start: Option<usize> = None;
                // Manual loop with `find_at`: when a cross-line
                // match is rejected, advance to `start + 1` (not
                // `end`) so same-line matches starting between
                // `start` and `end` are not skipped by the
                // non-overlapping-iteration guarantee.
                let mut pos = 0;
                while pos < data.len() {
                    let Some(hit) = rf.regex.find_at(data, pos) else {
                        break;
                    };
                    let start = hit.start();
                    let end = hit.end();
                    let (line_start, line_end) = line_index.line_bounds(start);
                    if end > line_end {
                        pos = start + 1;
                        continue;
                    }
                    if Some(line_start) == last_line_start {
                        pos = end;
                        continue;
                    }
                    last_line_start = Some(line_start);
                    hits.push((start, end));
                    pos = end;
                }
                hits
            }
        }
    }
}

// ---------------------------------------------------------------------------
// HIR-based required-literal extraction
// ---------------------------------------------------------------------------

/// Try to extract a required literal substring from a regex pattern.
///
/// The extracted literal is one that the regex *must* contain in
/// every match (or in every match up to a repetition's minimum
/// count).  This is a *sound* over-approximation: a prefilter hit
/// that the regex doesn't accept is impossible, but the extractor
/// may miss some patterns that still have a useful prefilter.
///
/// Strategy: parse the pattern with `regex_syntax::Parser`, walk
/// the resulting HIR, and concatenate every `Literal` we encounter
/// along a top-level `Concat` spine.  The walk stops at the first
/// non-literal descendant, so the result is always sound — a
/// prefilter gate that fires "no candidate" is always a true
/// negative.
pub fn extract_prefilter(pattern: &str) -> Option<String> {
    if let Ok(hir) = Parser::new().parse(pattern)
        && let Some(lit) = first_required_literal(&hir)
        && !lit.is_empty()
    {
        return Some(lit);
    }
    None
}

/// Walk the HIR and extract a *required prefix*: bytes that every
/// match of the regex must begin with.  The walk stops at the
/// first non-literal descendant, so the result is always sound.
pub fn first_required_literal(hir: &Hir) -> Option<String> {
    let mut buf: Vec<u8> = Vec::new();
    extract_prefix(hir, &mut buf);
    if buf.is_empty() {
        None
    } else {
        Some(String::from_utf8_lossy(&buf).into_owned())
    }
}

/// Recursive helper for [`first_required_literal`].  Concatenates
/// the literal bytes of `hir` into `buf` as long as the prefix
/// remains a sound required substring of every match.
pub fn extract_prefix(hir: &Hir, buf: &mut Vec<u8>) {
    match hir.kind() {
        HirKind::Literal(Literal(bytes)) => {
            buf.extend_from_slice(bytes);
        }
        HirKind::Empty => {}
        HirKind::Capture(cap) => extract_prefix(&cap.sub, buf),
        HirKind::Concat(parts) => {
            for part in parts {
                if !is_literal_extractable(part) {
                    break;
                }
                extract_prefix(part, buf);
            }
        }
        HirKind::Repetition(rep) if rep.min >= 1 => {
            if is_literal_extractable(&rep.sub) {
                let saved = buf.len();
                extract_prefix(&rep.sub, buf);
                let unit_len = buf.len() - saved;
                for _ in 1..rep.min {
                    let snapshot = buf[saved..saved + unit_len].to_vec();
                    buf.extend_from_slice(&snapshot);
                }
            }
        }
        HirKind::Repetition(_) | HirKind::Class(_) | HirKind::Look(_) | HirKind::Alternation(_) => {
        }
    }
}

/// Predicate: is the literal-prefix walk sound to descend into
/// `hir`?  Conservative — returns `false` for any node that could
/// fail to contribute a required literal byte to every match.
pub fn is_literal_extractable(hir: &Hir) -> bool {
    match hir.kind() {
        HirKind::Literal(_) | HirKind::Empty => true,
        HirKind::Capture(cap) => is_literal_extractable(&cap.sub),
        HirKind::Concat(parts) => parts.iter().all(is_literal_extractable),
        HirKind::Repetition(rep) => rep.min >= 1 && is_literal_extractable(&rep.sub),
        HirKind::Class(_) | HirKind::Look(_) | HirKind::Alternation(_) => false,
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // -------------------------------------------------------------------
    // HIR extraction
    // -------------------------------------------------------------------

    #[test]
    fn test_extract_prefilter_hir() {
        // A pure literal pattern: HIR is a single Literal.
        assert_eq!(extract_prefilter("hello"), Some("hello".to_string()));
        // Alternation: HIR cannot extract a required literal.
        assert_eq!(extract_prefilter("foo|bar"), None);
        // Class at the start: HIR cannot extract a required literal.
        assert_eq!(extract_prefilter("\\d+abc"), None);
    }

    #[test]
    fn test_extract_prefilter_case_insensitive_returns_none() {
        // `(?i:...)` wraps every literal in a Class node; the
        // extractor cannot recover a required byte string.
        assert_eq!(extract_prefilter("(?i:hello)"), None);
        assert_eq!(extract_prefilter("(?i:Error[0-9]+)"), None);
    }

    #[test]
    fn test_extract_prefilter_concat_with_repetition() {
        assert_eq!(extract_prefilter("foo{2}"), Some("fooo".to_string()));
        assert_eq!(extract_prefilter("a*foo"), None);
        assert_eq!(extract_prefilter("abc[0-9]+xyz"), Some("abc".to_string()));
    }

    // -------------------------------------------------------------------
    // Construction
    // -------------------------------------------------------------------

    #[test]
    fn test_new_literal_compiles_to_finder() {
        let m = MoonshotMatcher::new("foo", false).unwrap();
        assert!(matches!(m, MoonshotMatcher::Literal(_)));
    }

    #[test]
    fn test_new_regex_compiles_to_regex_finder() {
        let m = MoonshotMatcher::new("foo[0-9]+", false).unwrap();
        match m {
            MoonshotMatcher::Regex(rf) => {
                assert!(rf.prefilter.is_some());
                assert_eq!(rf.prefilter_pattern.as_deref(), Some(&b"foo"[..]));
            }
            _ => panic!("expected Regex variant"),
        }
    }

    #[test]
    fn test_new_ignore_case_literal_lowercases_needle() {
        let m = MoonshotMatcher::new("FooBar", true).unwrap();
        match m {
            MoonshotMatcher::Literal(f) => assert_eq!(f.needle(), b"foobar"),
            _ => panic!("expected Literal"),
        }
    }

    #[test]
    fn test_new_ignore_case_regex_wraps_in_ignore_flag() {
        // The effective regex is wrapped in `(?i:...)`; the prefilter
        // is built from the *original* pattern (lowercased).
        let m = MoonshotMatcher::new("Error[0-9]+", true).unwrap();
        match m {
            MoonshotMatcher::Regex(rf) => {
                assert!(rf.prefilter.is_some());
                assert_eq!(rf.prefilter_pattern.as_deref(), Some(&b"error"[..]));
            }
            _ => panic!("expected Regex"),
        }
    }

    // -------------------------------------------------------------------
    // find_iter — literal mode
    // -------------------------------------------------------------------

    #[test]
    fn test_find_iter_literal_basic() {
        let m = MoonshotMatcher::new("foo", false).unwrap();
        let data = b"foo bar\nbaz foo\nqux\n";
        let idx = LineIndex::build(data);
        let hits = m.find_iter(data, &idx);
        assert_eq!(hits, vec![(0, 3), (12, 15)]);
    }

    #[test]
    fn test_find_iter_literal_one_per_line() {
        let m = MoonshotMatcher::new("a", false).unwrap();
        // Multiple `a`s on the same line must collapse to a single
        // match (grep's one-match-per-line semantics).
        let data = b"ababab\ncd\n";
        let idx = LineIndex::build(data);
        let hits = m.find_iter(data, &idx);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0], (0, 1));
    }

    #[test]
    fn test_find_iter_literal_cross_line_rejected() {
        // A literal match that would span a `\n` must be rejected.
        let m = MoonshotMatcher::new("foo\nbar", false).unwrap();
        let data = b"foo\nbar\nqux\n";
        let idx = LineIndex::build(data);
        let hits = m.find_iter(data, &idx);
        assert!(hits.is_empty(), "cross-line literal must be rejected");
    }

    #[test]
    fn test_find_iter_literal_ignore_case() {
        let m = MoonshotMatcher::new("FOO", true).unwrap();
        let original = b"foo bar\nBAZ foo\nqux\n".to_vec();
        let lowered: Vec<u8> = original.iter().map(|b| b.to_ascii_lowercase()).collect();
        let idx = LineIndex::build(&lowered);
        let hits = m.find_iter(&lowered, &idx);
        assert_eq!(hits, vec![(0, 3), (12, 15)]);
    }

    // -------------------------------------------------------------------
    // find_iter — regex mode
    // -------------------------------------------------------------------

    #[test]
    fn test_find_iter_regex_basic() {
        let m = MoonshotMatcher::new(r"f[oO]+", false).unwrap();
        let data = b"foo bar\nfooo\nqux\nfO";
        let idx = LineIndex::build(data);
        let hits = m.find_iter(data, &idx);
        // Three matches: line 1, line 2, line 4 (line 3 has none).
        // The 4th line has no trailing `\n`; matches there still
        // count.
        assert_eq!(hits.len(), 3);
    }

    #[test]
    fn test_find_iter_regex_cross_line_rejected() {
        let m = MoonshotMatcher::new("foo.bar", false).unwrap();
        let data = b"fooXbar\nqux\n";
        let idx = LineIndex::build(data);
        let hits = m.find_iter(data, &idx);
        // The match is contained in a single line so it counts.
        assert_eq!(hits.len(), 1);
    }

    #[test]
    fn test_find_iter_regex_rejects_dotall_cross_line() {
        let m = MoonshotMatcher::new("(?s)foo.bar", false).unwrap();
        let data = b"foo\nbar\nqux\n";
        let idx = LineIndex::build(data);
        let hits = m.find_iter(data, &idx);
        assert!(hits.is_empty(), "dotall cross-line must be rejected");
    }

    #[test]
    fn test_find_iter_regex_same_line_after_cross_line_reject() {
        // Regression guard: `(?s)a..b` matches cross-line at
        // [0, 4) (which is rejected) and same-line at [2, 6)
        // (which is kept).  Advancing position to `start + 1`
        // after a cross-line reject must not skip the same-line
        // match.
        let m = MoonshotMatcher::new("(?s)a..b", false).unwrap();
        let data = b"a\nabxb\n";
        let idx = LineIndex::build(data);
        let hits = m.find_iter(data, &idx);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0], (2, 6));
    }

    #[test]
    fn test_find_iter_regex_substring_prefilter_gate() {
        // The regex requires "needle" but the buffer has none; the
        // substring prefilter gate must short-circuit to no hits
        // without ever invoking the regex.
        let m = MoonshotMatcher::new("needle[0-9]+", false).unwrap();
        let data = b"haystack only\nlines\n";
        let idx = LineIndex::build(data);
        let hits = m.find_iter(data, &idx);
        assert!(hits.is_empty());
    }

    #[test]
    fn test_find_iter_regex_no_prefilter_alt() {
        // `cat|dog` has no required literal prefix; the prefilter is
        // `None` and the scan runs the full regex.
        let m = MoonshotMatcher::new("cat|dog", false).unwrap();
        let data = b"cat\ndog\nbird\n";
        let idx = LineIndex::build(data);
        let hits = m.find_iter(data, &idx);
        assert_eq!(hits.len(), 2);
    }

    // -------------------------------------------------------------------
    // rare_byte_filter accessor
    // -------------------------------------------------------------------

    #[test]
    fn test_rare_byte_filter_literal() {
        let m = MoonshotMatcher::new("xyz", false).unwrap();
        let f = m.rare_byte_filter().unwrap();
        // "xyz" → 2-grams xy(44), yz(47); rarest is xy.
        assert_eq!(f.ngram2(), Some([b'x', b'y']));
    }

    #[test]
    fn test_rare_byte_filter_regex_from_original_pattern() {
        let m = MoonshotMatcher::new("error[0-9]+", false).unwrap();
        let f = m.rare_byte_filter().unwrap();
        // BYTE_FREQ: e=2, r=9, o=5, r=9.  Sums: er=11, rr=18, ro=14, or=14.
        // Rarest is "er" (sum 11).
        assert_eq!(f.ngram2(), Some([b'e', b'r']));
    }

    #[test]
    fn test_rare_byte_filter_ignore_case_lowercases_signature() {
        let m = MoonshotMatcher::new("XyzQ", true).unwrap();
        let f = m.rare_byte_filter().unwrap();
        // Lowercased needle is "xyzq"; adjacent 2-grams xy(44),
        // yz(47), zq(54); rarest is xy.
        assert_eq!(f.ngram2(), Some([b'x', b'y']));
    }
}
