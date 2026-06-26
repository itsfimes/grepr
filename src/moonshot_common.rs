use std::collections::HashMap;
use std::io::{self, Write};
use std::path::PathBuf;

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

/// A match result produced by scanning a file.
#[derive(Debug, Clone)]
pub struct Match {
    pub path: PathBuf,
    pub line_number: u64,
    pub column: usize,
    pub match_start: usize,
    pub match_end: usize,
    pub line: Vec<u8>,
}

// ---------------------------------------------------------------------------
// Line helpers
// ---------------------------------------------------------------------------

/// Strip trailing newline bytes (`\r\n`, `\n`, or `\r`) from a byte slice.
pub fn trim_newline(line: &[u8]) -> &[u8] {
    if line.ends_with(b"\r\n") {
        &line[..line.len().saturating_sub(2)]
    } else if line.ends_with(b"\n") || line.ends_with(b"\r") {
        &line[..line.len().saturating_sub(1)]
    } else {
        line
    }
}

/// Given a byte offset inside `data`, return `(line_start, line_end)`
/// where:
/// - `line_start` is the first byte of the line (after the previous `\n`,
///   or 0).
/// - `line_end` is one past the last byte of the line (before the next
///   `\n`, or `data.len()`).
///
/// The returned span excludes the trailing newline.
///
/// Per-call cost is O(N) (the [`LineIndex`] is built on demand);
/// callers that need to resolve many offsets should build the index
/// once via [`LineIndex::build`] and reuse it.  Output is
/// byte-for-byte identical to a linear scan.
#[allow(dead_code)]
pub fn find_line_bounds(data: &[u8], offset: usize) -> (usize, usize) {
    LineIndex::build(data).line_bounds(offset)
}

/// Given a sorted list of newline offsets (from `build_newline_index`),
/// return the 1-based line number for the given byte offset.
///
/// Uses `partition_point` (binary search) — O(log n).
#[allow(dead_code)]
pub fn line_number_for_offset(newline_offsets: &[usize], offset: usize) -> u64 {
    let idx = newline_offsets.partition_point(|&nl| nl < offset);
    (idx as u64) + 1
}

// ---------------------------------------------------------------------------
// LineIndex (M3)
// ---------------------------------------------------------------------------
//
// Pre-built index of every `\n` position in a buffer.  Both
// `line_number` and `line_bounds` resolve in O(log L) via
// `partition_point`, independent of line length.  Build is O(N) via
// `memchr::memchr_iter`.
//
// The Phase 1 line-cache research report
// (`./moonshot/research_m3_line_cache.md` §12) recommends a streaming
// `LineCursor` as "strictly better" for sequential, ordered scans.
// We ship the prebuilt index here because (1) the task spec mandates
// the `LineIndex` API and (2) the index handles random-access
// queries a future chunked / parallel scanner would need.  The
// trade-off is documented in `./moonshot/notepads/grepr-m2-m3/
// learnings.md`.

/// A precomputed, sorted index of every `\n` byte in a buffer.
///
/// O(log L) `line_number` and `line_bounds` lookups via
/// `partition_point`; O(N) build via `memchr::memchr_iter`.  The
/// build asserts the newline offsets are strictly sorted (debug
/// builds only) as a regression guard.
#[derive(Debug, Clone)]
pub struct LineIndex {
    newlines: Vec<usize>,
    data_len: usize,
}

impl LineIndex {
    /// Build a `LineIndex` from a byte slice.  O(N).
    pub fn build(data: &[u8]) -> Self {
        let newlines: Vec<usize> = memchr::memchr_iter(b'\n', data).collect();
        debug_assert!(
            newlines.windows(2).all(|w| w[0] < w[1]),
            "LineIndex::build: newline offsets must be strictly sorted"
        );
        Self {
            newlines,
            data_len: data.len(),
        }
    }

    /// Build a `LineIndex` from a pre-collected sorted slice of
    /// newline offsets.  The slice is asserted to be strictly sorted
    /// in debug builds.  Useful for callers that already have a
    /// `Vec<usize>` of newlines and want to avoid the re-scan.
    #[allow(dead_code)]
    pub fn from_newlines(newlines: Vec<usize>, data_len: usize) -> Self {
        debug_assert!(
            newlines.windows(2).all(|w| w[0] < w[1]),
            "LineIndex::from_newlines: input must be strictly sorted"
        );
        Self { newlines, data_len }
    }

    /// Number of newline bytes the index covers.
    #[allow(dead_code)]
    pub fn newline_count(&self) -> usize {
        self.newlines.len()
    }

    /// Number of lines in the source buffer.  `0` for an empty
    /// buffer; at least 1 for a non-empty buffer.
    #[allow(dead_code)]
    pub fn line_count(&self) -> u64 {
        if self.data_len == 0 {
            0
        } else {
            (self.newlines.len() as u64) + 1
        }
    }

    /// Length of the source buffer at build time.
    #[allow(dead_code)]
    pub fn data_len(&self) -> usize {
        self.data_len
    }

    /// Return the 1-based line number for a byte `offset` in the
    /// source buffer.  O(log L).  Offsets at or past the buffer
    /// length clamp to the last line.
    #[inline]
    pub fn line_number(&self, offset: usize) -> u64 {
        let offset = offset.min(self.data_len);
        let idx = self.newlines.partition_point(|&nl| nl < offset);
        (idx as u64) + 1
    }

    /// Return `(line_start, line_end)` for the line containing
    /// `offset`.  O(log L).
    ///
    /// - `line_start` is the offset of the first byte of the line
    ///   (one past the previous `\n`, or 0 for the first line).
    /// - `line_end` is the offset of the next `\n` (or `data_len()`
    ///   for the final unterminated line).
    ///
    /// The span excludes the trailing newline.  An offset at a `\n`
    /// byte is treated as belonging to the **preceding** line
    /// (`line_end` equals that offset), matching the original
    /// `find_line_bounds` semantics.
    #[inline]
    pub fn line_bounds(&self, offset: usize) -> (usize, usize) {
        let offset = offset.min(self.data_len);
        // `count` is the number of newlines strictly before
        // `offset`; that is also the index of the first newline at
        // or after `offset` (slice is strictly sorted).
        let count = self.newlines.partition_point(|&nl| nl < offset);
        let line_start = if count == 0 {
            0
        } else {
            self.newlines[count - 1] + 1
        };
        let line_end = if count == self.newlines.len() {
            self.data_len
        } else {
            self.newlines[count]
        };
        (line_start, line_end)
    }
}

// ---------------------------------------------------------------------------
// Rare-byte heuristic (for literal substring acceleration)
// ---------------------------------------------------------------------------

use memchr::memmem;

/// Static frequency table approximating how common each byte is in
/// English source code.  Lower = rarer.
static BYTE_FREQ: [u8; 256] = build_byte_freq();

const fn build_byte_freq() -> [u8; 256] {
    let mut table = [128u8; 256];

    // Space
    table[b' ' as usize] = 1;

    // Lowercase letters (English letter-frequency order)
    table[b'e' as usize] = 2;
    table[b't' as usize] = 3;
    table[b'a' as usize] = 4;
    table[b'o' as usize] = 5;
    table[b'i' as usize] = 6;
    table[b'n' as usize] = 7;
    table[b's' as usize] = 8;
    table[b'r' as usize] = 9;
    table[b'h' as usize] = 10;
    table[b'l' as usize] = 11;
    table[b'd' as usize] = 12;
    table[b'c' as usize] = 13;
    table[b'u' as usize] = 14;
    table[b'm' as usize] = 15;
    table[b'f' as usize] = 16;
    table[b'p' as usize] = 17;
    table[b'g' as usize] = 18;
    table[b'w' as usize] = 19;
    table[b'y' as usize] = 20;
    table[b'b' as usize] = 21;
    table[b'v' as usize] = 22;
    table[b'k' as usize] = 23;
    table[b'x' as usize] = 24;
    table[b'q' as usize] = 25;
    table[b'j' as usize] = 26;
    table[b'z' as usize] = 27;

    // Digits (roughly common, but less than letters)
    table[b'0' as usize] = 30;
    table[b'1' as usize] = 31;
    table[b'2' as usize] = 32;
    table[b'3' as usize] = 33;
    table[b'4' as usize] = 34;
    table[b'5' as usize] = 35;
    table[b'6' as usize] = 36;
    table[b'7' as usize] = 37;
    table[b'8' as usize] = 38;
    table[b'9' as usize] = 39;

    // Whitespace and common punctuation
    table[b'\t' as usize] = 40;
    table[b'\n' as usize] = 41;
    table[b'\r' as usize] = 42;
    table[b'.' as usize] = 43;
    table[b',' as usize] = 44;
    table[b';' as usize] = 45;
    table[b':' as usize] = 46;
    table[b'!' as usize] = 47;
    table[b'?' as usize] = 48;
    table[b'"' as usize] = 49;
    table[b'\'' as usize] = 50;
    table[b'(' as usize] = 51;
    table[b')' as usize] = 52;
    table[b'[' as usize] = 53;
    table[b']' as usize] = 54;
    table[b'{' as usize] = 55;
    table[b'}' as usize] = 56;
    table[b'<' as usize] = 57;
    table[b'>' as usize] = 58;
    table[b'/' as usize] = 59;
    table[b'\\' as usize] = 60;
    table[b'|' as usize] = 61;
    table[b'&' as usize] = 62;
    table[b'%' as usize] = 63;
    table[b'$' as usize] = 64;
    table[b'#' as usize] = 65;
    table[b'@' as usize] = 66;
    table[b'`' as usize] = 67;
    table[b'~' as usize] = 68;
    table[b'^' as usize] = 69;
    table[b'_' as usize] = 70;
    table[b'+' as usize] = 71;
    table[b'=' as usize] = 72;
    table[b'-' as usize] = 73;
    table[b'*' as usize] = 74;

    table
}

/// Return the byte in `pattern` with the lowest frequency in typical
/// English / source-code text.  Returns `None` when the pattern is empty.
pub fn rare_byte_of(pattern: &[u8]) -> Option<u8> {
    pattern
        .iter()
        .copied()
        .min_by_key(|&b| BYTE_FREQ[b as usize])
}

// ---------------------------------------------------------------------------
// 2-byte n-gram rare-byte negative filter (M2)
// ---------------------------------------------------------------------------
//
// This is the upgrade of the original single-byte rare-byte short-circuit
// (see `rare_byte_of` above) to a 2-byte n-gram probe.  Rationale:
//
//   * The single-byte probe is very cheap (one `memchr` over the buffer),
//     but its *false-negative rate* is zero: it rejects only buffers
//     missing the rare byte.  The false-*positive* rate (buffers that
//     pass the gate but don't contain the full pattern) is high for
//     common-byte patterns or buffers rich in the rare byte.
//
//   * A 2-byte n-gram probe has the same soundness property (any match
//     of the pattern in the data must contain every adjacent 2-gram of
//     the pattern as a substring), but is **more selective**: it rejects
//     buffers that happen to contain the rare byte but never both rare
//     bytes adjacently.  For text-like workloads, a rare 2-gram (e.g.
//     "qz", "zj", "kx") is exponentially rarer than either byte alone.
//
//   * Cost: a `memchr::memmem` 2-byte substring scan is implemented as
//     the same SIMD loop `memchr` uses for single-byte search — a few
//     instructions per 32-byte vector on AVX2.  For most patterns the
//     2-byte probe is only marginally more expensive than the 1-byte
//     probe and pays for itself in the matcher it avoids running on
//     false-positive buffers.
//
//   * For patterns of length < 2 (1 byte) the filter falls back to the
//     single-byte rare-byte probe.  For an empty pattern the filter is
//     disabled.
//
// We deliberately pick the **rarest adjacent 2-gram** of the pattern
// (the pair of adjacent bytes with the lowest sum of `BYTE_FREQ`),
// not the two globally-rarest bytes.  Picking the rarest adjacent
// pair is what makes the probe sound: the signature is guaranteed to
// appear as a substring of any match, because it appears in the
// pattern itself.  Picking two non-adjacent rare bytes would be
// unsound for patterns like "quiz" (rare bytes 'z' and 'q' are at
// positions 2 and 0; their concatenation "zq" or "qz" never appears
// in any data that contains "quiz").
//
// Algorithm:
//   1. If `pattern.len() < 2`, fall back to a single-byte probe (the
//      rarest byte in the pattern).
//   2. Otherwise, scan every adjacent 2-byte window in the pattern and
//      select the one with the lowest `BYTE_FREQ[b0] + BYTE_FREQ[b1]`.
//      Ties are broken by the **leftmost** position (lowest `i`),
//      yielding a deterministic, reproducible signature.
//   3. The probe is satisfied if the buffer contains the chosen
//      2-gram as a substring.

/// A precomputed 2-byte n-gram (or single-byte) negative filter for a
/// literal pattern.
///
/// Use [`RareByteFilter::from_pattern`] to build one from a byte slice
/// and [`RareByteFilter::matches`] to test a buffer.  Calling
/// `matches` returns `true` when the buffer might contain a match
/// (gate passes) and `false` when it provably does not (gate rejects).
///
/// The filter is **sound with zero false negatives**: if the pattern
/// appears in `data`, the filter's signature is a substring of the
/// pattern (a 2-gram or a single byte), so it must also appear in any
/// match in `data`, and `matches` will return `true`.  The filter may
/// return `true` for buffers that do not contain the pattern (false
/// positives) — the matcher will simply find no matches.  Empty
/// `data` always rejects (the 2-gram cannot fit) and an empty pattern
/// produces no filter at all.
#[derive(Debug, Clone, Copy)]
#[allow(dead_code)] // ngram2/rare_byte accessors are used by tests and may be used by downstream debug code
pub struct RareByteFilter {
    /// 2-byte n-gram signature; `None` for very short patterns (≤ 1
    /// byte), in which case `rare_byte` is used instead.
    ngram2: Option<[u8; 2]>,
    /// Single-byte fallback for length-1 patterns.  `None` whenever
    /// `ngram2` is set, or when the pattern is empty.
    rare_byte: Option<u8>,
}

impl RareByteFilter {
    /// Build a `RareByteFilter` from a literal pattern.  Returns
    /// `None` only when `pattern` is empty; otherwise returns a
    /// filter with either a 2-byte n-gram probe (for length ≥ 2) or a
    /// 1-byte probe (for length == 1).  The filter is `Copy` so it
    /// can live in a `MoonshotScanner` without a heap allocation.
    pub fn from_pattern(pattern: &[u8]) -> Option<Self> {
        if pattern.is_empty() {
            return None;
        }

        if pattern.len() >= 2 {
            // Pick the adjacent 2-gram with the lowest sum of
            // BYTE_FREQ.  Strict `<` means ties resolve to the
            // leftmost window, which keeps the signature deterministic
            // and independent of any future changes to BYTE_FREQ.
            let mut best_score: u32 = u32::MAX;
            let mut best_gram: [u8; 2] = [pattern[0], pattern[1]];
            for w in pattern.windows(2) {
                let score = (BYTE_FREQ[w[0] as usize] as u32) + (BYTE_FREQ[w[1] as usize] as u32);
                if score < best_score {
                    best_score = score;
                    best_gram = [w[0], w[1]];
                }
            }
            return Some(Self {
                ngram2: Some(best_gram),
                rare_byte: None,
            });
        }

        // pattern.len() == 1: single-byte probe of the rarest byte.
        let rare_byte = rare_byte_of(pattern);
        Some(Self {
            ngram2: None,
            rare_byte,
        })
    }

    /// Returns the 2-byte n-gram signature, if any.  Useful for
    /// tests and debugging.
    #[allow(dead_code)] // used by tests and may be used by downstream debug code
    pub fn ngram2(&self) -> Option<[u8; 2]> {
        self.ngram2
    }

    /// Returns the single-byte fallback, if any.
    #[allow(dead_code)] // used by tests and may be used by downstream debug code
    pub fn rare_byte(&self) -> Option<u8> {
        self.rare_byte
    }

    /// Returns `true` if `data` might contain a match of the original
    /// pattern (i.e. the gate **passes**), and `false` if the gate
    /// **rejects** the data (the pattern cannot appear in `data`).
    ///
    /// Empty `data` always rejects: a 2-byte n-gram cannot fit, and
    /// the single-byte probe returns `None` for empty data.  This
    /// means callers don't need a separate length check.
    pub fn matches(&self, data: &[u8]) -> bool {
        if data.is_empty() {
            return false;
        }
        if let Some([b0, b1]) = self.ngram2 {
            // memmem is SIMD-accelerated; building a fresh Finder
            // per call is allocation-free and keeps the filter Copy.
            return memmem::Finder::new(&[b0, b1])
                .find_iter(data)
                .next()
                .is_some();
        }
        if let Some(b) = self.rare_byte {
            return memchr::memchr(b, data).is_some();
        }
        // Unreachable: from_pattern only returns a filter with at
        // least one of {ngram2, rare_byte} set.
        true
    }
}

// ---------------------------------------------------------------------------
// Output writing
// ---------------------------------------------------------------------------

/// Write a single match to `out`.
///
/// *Count mode* (`count_only = true`): no-op per match.  Call
/// [`write_counts`] separately to emit the aggregated `path:count` lines.
///
/// *Normal mode*: prints `path:line:col: …prefix…MATCHED…suffix…`
/// with ANSI colors (cyan path, yellow line, magenta col, bold-red matched
/// text) and a 28-byte radius excerpt with `…` clipping markers.
pub fn write_match<W: Write>(out: &mut W, m: &Match, count_only: bool) -> io::Result<()> {
    if count_only {
        return Ok(());
    }

    let (prefix, matched, suffix, clipped_left, clipped_right) =
        make_excerpt(&m.line, m.match_start, m.match_end, 28);

    write!(
        out,
        "\x1b[36m{}\x1b[0m:\x1b[33m{}\x1b[0m:\x1b[35m{}\x1b[0m ",
        m.path.display(),
        m.line_number,
        m.column
    )?;

    if clipped_left {
        write!(out, "…")?;
    }
    write!(out, "{}\x1b[1;31m{}\x1b[0m{}", prefix, matched, suffix)?;
    if clipped_right {
        write!(out, "…")?;
    }
    writeln!(out)
}

/// Emit aggregated `path:count` lines (for count mode).
#[allow(dead_code)] // kept for tests; production scanners write a single line directly
pub fn write_counts<W: Write>(out: &mut W, counts: &HashMap<PathBuf, usize>) -> io::Result<()> {
    // Sort paths for deterministic output.
    let mut paths: Vec<&PathBuf> = counts.keys().collect();
    paths.sort();
    for path in paths {
        let count = counts[path];
        writeln!(out, "{}:{}", path.display(), count)?;
    }
    Ok(())
}

/// Create a human-readable excerpt around a match span with a configurable
/// radius (in bytes).  Returns `(prefix, matched, suffix, clipped_left, clipped_right)`.
pub fn make_excerpt(
    line: &[u8],
    match_start: usize,
    match_end: usize,
    radius: usize,
) -> (String, String, String, bool, bool) {
    let safe_start = match_start.min(line.len());
    let safe_end = match_end.min(line.len()).max(safe_start);
    let view_start = safe_start.saturating_sub(radius);
    let view_end = (safe_end + radius).min(line.len());

    let clipped_left = view_start > 0;
    let clipped_right = view_end < line.len();

    let prefix = String::from_utf8_lossy(&line[view_start..safe_start]).into_owned();
    let matched = String::from_utf8_lossy(&line[safe_start..safe_end]).into_owned();
    let suffix = String::from_utf8_lossy(&line[safe_end..view_end]).into_owned();
    (prefix, matched, suffix, clipped_left, clipped_right)
}

// ---------------------------------------------------------------------------
// Pattern analysis
// ---------------------------------------------------------------------------

/// Returns `true` if `pattern` contains unescaped regex metacharacters
/// (`.` `^` `$` `*` `+` `?` `(` `)` `[` `]` `{` `}` `|`).  Treats a
/// backslash as escaping the next character.
pub fn looks_like_regex(pattern: &str) -> bool {
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            // Skip the escaped character entirely.
            let _ = chars.next();
            continue;
        }
        if matches!(
            c,
            '.' | '^' | '$' | '*' | '+' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '|'
        ) {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod looks_like_regex_tests {
    use super::looks_like_regex;

    #[test]
    fn test_looks_like_regex_plain_literals() {
        assert!(!looks_like_regex("hello"));
        assert!(!looks_like_regex("foo bar"));
        assert!(!looks_like_regex("1234"));
        assert!(!looks_like_regex("/usr/local/bin"));
    }

    #[test]
    fn test_looks_like_regex_empty_string() {
        assert!(!looks_like_regex(""));
    }

    #[test]
    fn test_looks_like_regex_every_metacharacter() {
        for meta in [
            ".", "^", "$", "*", "+", "?", "(", ")", "[", "]", "{", "}", "|",
        ] {
            assert!(
                looks_like_regex(meta),
                "metacharacter {meta:?} should be detected"
            );
        }
    }

    #[test]
    fn test_looks_like_regex_escaped_metacharacter_is_literal() {
        // Backslash must suppress the metacharacter that follows.
        assert!(!looks_like_regex("a\\.b"));
        assert!(!looks_like_regex("foo\\$bar"));
        assert!(!looks_like_regex("\\(hello\\)"));
        assert!(!looks_like_regex("\\[a-z\\]"));
    }

    #[test]
    fn test_looks_like_regex_trailing_backslash() {
        // A trailing backslash has nothing to escape and the
        // pattern resolves as literal.
        assert!(!looks_like_regex("a\\"));
    }

    #[test]
    fn test_looks_like_regex_mixed() {
        assert!(looks_like_regex("foo|bar"));
        assert!(looks_like_regex("a.b"));
        assert!(looks_like_regex("^start"));
        assert!(looks_like_regex("end$"));
        assert!(looks_like_regex("(group)"));
        assert!(looks_like_regex("[a-z]+"));
        assert!(looks_like_regex("a{3,5}"));
        assert!(looks_like_regex("colou?r"));
        // An escaped meta elsewhere does not demote a real one.
        assert!(looks_like_regex("foo\\.bar|baz"));
    }

    #[test]
    fn test_looks_like_regex_double_backslash_is_literal() {
        // `\\` is an escape for a backslash character; no
        // metacharacter follows.
        assert!(!looks_like_regex("a\\\\b"));
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_trim_newline() {
        assert_eq!(trim_newline(b"hello\n"), b"hello");
        assert_eq!(trim_newline(b"hello\r\n"), b"hello");
        assert_eq!(trim_newline(b"hello\r"), b"hello");
        assert_eq!(trim_newline(b"hello"), b"hello");
        assert_eq!(trim_newline(b""), b"");
        assert_eq!(trim_newline(b"\n"), b"");
        assert_eq!(trim_newline(b"\r\n"), b"");
    }

    #[test]
    fn test_find_line_bounds() {
        let data = b"abc\ndef\nghi";
        // Indices:   a=0 b=1 c=2 \n=3 d=4 e=5 f=6 \n=7 g=8 h=9 i=10

        // Line 1: "abc"  (0..3)
        assert_eq!(find_line_bounds(data, 0), (0, 3));
        assert_eq!(find_line_bounds(data, 2), (0, 3));
        assert_eq!(find_line_bounds(data, 3), (0, 3)); // at the \n of line 1

        // Line 2: "def"  (4..7)
        assert_eq!(find_line_bounds(data, 4), (4, 7));
        assert_eq!(find_line_bounds(data, 6), (4, 7));
        assert_eq!(find_line_bounds(data, 7), (4, 7)); // at the \n of line 2

        // Line 3: "ghi"  (8..11)
        assert_eq!(find_line_bounds(data, 8), (8, 11));
        assert_eq!(find_line_bounds(data, 10), (8, 11));

        // Past-the-end
        assert_eq!(find_line_bounds(data, 11), (8, 11));
    }

    #[test]
    fn test_line_number_for_offset() {
        let newlines = vec![3usize, 7, 11];
        // newlines at positions 3, 7, 11
        // line 1: 0..3, line 2: 4..7, line 3: 8..11, line 4: 12..

        assert_eq!(line_number_for_offset(&newlines, 0), 1);
        assert_eq!(line_number_for_offset(&newlines, 2), 1);
        assert_eq!(line_number_for_offset(&newlines, 3), 1); // at \n → still line 1

        assert_eq!(line_number_for_offset(&newlines, 4), 2);
        assert_eq!(line_number_for_offset(&newlines, 6), 2);
        assert_eq!(line_number_for_offset(&newlines, 7), 2); // at \n → still line 2

        assert_eq!(line_number_for_offset(&newlines, 8), 3);
        assert_eq!(line_number_for_offset(&newlines, 10), 3);
        assert_eq!(line_number_for_offset(&newlines, 11), 3); // at \n → still line 3

        assert_eq!(line_number_for_offset(&newlines, 12), 4);
        assert_eq!(line_number_for_offset(&newlines, 100), 4);
    }

    // -------------------------------------------------------------------
    // RareByteFilter (M2)
    // -------------------------------------------------------------------

    #[test]
    fn test_rare_byte_filter_empty_pattern_is_none() {
        assert!(RareByteFilter::from_pattern(b"").is_none());
    }

    #[test]
    fn test_rare_byte_filter_length_one_uses_rare_byte() {
        let f = RareByteFilter::from_pattern(b"z").unwrap();
        assert!(f.ngram2().is_none());
        assert_eq!(f.rare_byte(), Some(b'z'));
        assert!(f.matches(b"some z data"));
        assert!(!f.matches(b"no rare byte here"));
        assert!(!f.matches(b""));
    }

    #[test]
    fn test_rare_byte_filter_picks_rarest_adjacent_2gram() {
        // "function" — adjacent 2-grams and their BYTE_FREQ sums:
        //   fu(30), un(21), nc(20), ct(16), ti(9), io(11), on(12).
        // Rarest is "ti" at sum 9.
        let f = RareByteFilter::from_pattern(b"function").unwrap();
        assert_eq!(f.ngram2(), Some([b't', b'i']));
        assert!(f.rare_byte().is_none());

        assert!(f.matches(b"...ti..."));
        assert!(f.matches(b"the action is in motion"));
        assert!(!f.matches(b"funcshun but no rare pair in this whole buffer"));
        assert!(f.matches(b"function"));
        assert!(!f.matches(b"funcshun"));
    }

    #[test]
    fn test_rare_byte_filter_all_identical_bytes() {
        // "aaaa" — only 2-gram is "aa" (sum 4+4=8).
        let f = RareByteFilter::from_pattern(b"aaaa").unwrap();
        assert_eq!(f.ngram2(), Some([b'a', b'a']));
        assert!(f.matches(b"caat caat"));
        assert!(f.matches(b"aaaa"));
        assert!(!f.matches(b"bbcc"));
        assert!(!f.matches(b"a"));
    }

    #[test]
    fn test_rare_byte_filter_quiz_unsound_concept_avoided() {
        // Regression guard: we pick the rarest *adjacent* 2-gram, not
        // the two globally-rarest bytes concatenated.  For "quiz",
        // 'z'(27) and 'q'(25) are the two rarest bytes, but they
        // appear at positions 2 and 0 — never adjacent.  Adjacent
        // 2-grams: qu(39), ui(20), iz(31); rarest is "ui" at sum 20.
        let f = RareByteFilter::from_pattern(b"quiz").unwrap();
        assert_eq!(f.ngram2(), Some([b'u', b'i']));
        assert!(f.matches(b"a quiz answer"));
        // Buffer containing 'z' and 'q' but not "ui" must be
        // rejected by the gate — the matcher would also reject it,
        // but this assertion specifically validates that the
        // 2-gram probe is what catches the absence.
        assert!(!f.matches(b"qz qz qz qz"));
    }

    #[test]
    fn test_rare_byte_filter_short_buffer_rejected() {
        let f = RareByteFilter::from_pattern(b"function").unwrap();
        assert!(!f.matches(b""));
        assert!(!f.matches(b"x"));
    }

    #[test]
    fn test_rare_byte_filter_sound_against_actual_match() {
        // Soundness: any buffer that contains the pattern must
        // contain the 2-gram and thus pass the gate.
        let f = RareByteFilter::from_pattern(b"function").unwrap();
        assert!(f.matches(b"function"));
        assert!(f.matches(b"xxx function yyy"));
        assert!(f.matches(b"function at the start"));
        assert!(f.matches(b"at the end: function"));
        assert!(f.matches(b"the ti substring is here"));
        assert!(f.matches(b"ti ti ti ti"));
    }

    #[test]
    fn test_rare_byte_filter_soundness_randomized() {
        // Property: for every non-empty pattern and every buffer
        // that contains it, `matches` must return `true`.  This is
        // the core soundness contract — the filter must never
        // produce a false negative.
        //
        // Iterate 2000 times: pick a pattern length 1..=8, draw
        // bytes from a small ASCII alphabet (a mix of common and
        // rare bytes so the 2-gram probe is exercised), and embed
        // the pattern at a random position inside a random buffer.
        let mut rng_state: u64 = 0xDEAD_BEEF_CAFE_BABE;
        let mut next = || -> usize {
            rng_state = rng_state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (rng_state >> 33) as usize
        };
        let alphabet: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789 ,.;";

        for _ in 0..2000 {
            let pat_len = 1 + next() % 8; // 1..=8
            let pattern: Vec<u8> = (0..pat_len)
                .map(|_| alphabet[next() % alphabet.len()])
                .collect();

            // Build a buffer 0..=256 bytes and embed the pattern at
            // a random position.
            let buf_len = next() % 256;
            let mut buf = vec![b'.'; buf_len];
            if buf_len >= pat_len {
                let pos = next() % (buf_len - pat_len + 1);
                buf[pos..pos + pat_len].copy_from_slice(&pattern);
            } else {
                // Buffer too short to embed the pattern: use the
                // pattern itself as the buffer.
                buf = pattern.clone();
            }

            let f = RareByteFilter::from_pattern(&pattern)
                .expect("non-empty pattern must produce a filter");
            assert!(
                f.matches(&buf),
                "false negative: pattern={:?} buf={:?}",
                String::from_utf8_lossy(&pattern),
                String::from_utf8_lossy(&buf)
            );
        }
    }

    #[test]
    fn test_rare_byte_filter_soundness_boundary_positions() {
        // The pattern must be found regardless of where in the
        // buffer it appears.  Cover start, end, and full-overlap
        // positions explicitly.
        let f = RareByteFilter::from_pattern(b"function").unwrap();
        // Pattern at start.
        assert!(f.matches(b"function and more"));
        // Pattern at end (no trailing newline).
        assert!(f.matches(b"prefix function"));
        // Pattern equals buffer.
        assert!(f.matches(b"function"));
        // Pattern with one byte of padding on each side.
        assert!(f.matches(b"xfunctionx"));
        // Buffer of exactly pattern length.
        assert!(f.matches(b"function"));
    }

    #[test]
    fn test_rare_byte_filter_handles_pattern_at_boundary() {
        let f = RareByteFilter::from_pattern(b"zz").unwrap();
        assert_eq!(f.ngram2(), Some([b'z', b'z']));
        assert!(f.matches(b"zzabc"));
        assert!(f.matches(b"abczz"));
        assert!(!f.matches(b"zabc"));
        assert!(!f.matches(b"abc"));
    }

    // -------------------------------------------------------------------
    // LineIndex (M3)
    // -------------------------------------------------------------------

    /// Brute-force reference: walk the data and return the 1-based
    /// line number for `offset`.  Used as the oracle for the
    /// `LineIndex` tests below.
    fn brute_line_number(data: &[u8], offset: usize) -> u64 {
        let offset = offset.min(data.len());
        let mut line: u64 = 1;
        for &b in &data[..offset] {
            if b == b'\n' {
                line += 1;
            }
        }
        line
    }

    /// Brute-force reference: walk backward and forward to find the
    /// line bounds.  Matches the original `find_line_bounds` semantics.
    fn brute_line_bounds(data: &[u8], offset: usize) -> (usize, usize) {
        let offset = offset.min(data.len());
        let line_start = match data[..offset].iter().rposition(|&b| b == b'\n') {
            Some(p) => p + 1,
            None => 0,
        };
        let line_end = match data[offset..].iter().position(|&b| b == b'\n') {
            Some(p) => offset + p,
            None => data.len(),
        };
        (line_start, line_end)
    }

    #[test]
    fn test_line_index_empty_buffer() {
        let idx = LineIndex::build(b"");
        assert_eq!(idx.newline_count(), 0);
        assert_eq!(idx.data_len(), 0);
        assert_eq!(idx.line_count(), 0);
        assert_eq!(idx.line_number(0), 1);
        assert_eq!(idx.line_bounds(0), (0, 0));
    }

    #[test]
    fn test_line_index_no_newlines() {
        // Pathological 1: a 10 MB single-line file with zero newlines.
        // Build must complete and all offsets must report line 1.
        let data = vec![b'x'; 10 * 1024 * 1024];
        let idx = LineIndex::build(&data);
        assert_eq!(idx.newline_count(), 0);
        assert_eq!(idx.data_len(), 10 * 1024 * 1024);
        assert_eq!(idx.line_count(), 1);
        assert_eq!(idx.line_number(0), 1);
        assert_eq!(idx.line_number(data.len() / 2), 1);
        assert_eq!(idx.line_number(data.len() - 1), 1);
        // Out-of-range offsets clamp to the last (only) line.
        assert_eq!(idx.line_number(data.len()), 1);
        assert_eq!(idx.line_number(usize::MAX), 1);
        // Bounds: the whole buffer is one line.
        assert_eq!(idx.line_bounds(0), (0, data.len()));
        assert_eq!(idx.line_bounds(data.len() - 1), (0, data.len()));
        assert_eq!(idx.line_bounds(data.len()), (0, data.len()));
    }

    #[test]
    fn test_line_index_matches_brute_force_many_lines() {
        // Synthetic 100 K-line file, mixed line lengths.  Brute force
        // every offset against the partition_point result.
        let mut data = Vec::new();
        for i in 0..100_000usize {
            // Vary line length 1..=16 to exercise every offset bucket.
            let line_len = (i % 16) + 1;
            data.extend(std::iter::repeat_n(b'a', line_len));
            data.push(b'\n');
        }
        let idx = LineIndex::build(&data);
        assert_eq!(idx.newline_count(), 100_000);
        assert_eq!(idx.line_count(), 100_001); // 100 K newlines + 1 trailing

        // Spot-check 200 random offsets.
        let mut rng_state: u64 = 0x9E37_79B9_7F4A_7C15;
        for _ in 0..200 {
            rng_state = rng_state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let off = (rng_state as usize) % data.len();
            let exp_ln = brute_line_number(&data, off);
            let exp_lb = brute_line_bounds(&data, off);
            assert_eq!(
                idx.line_number(off),
                exp_ln,
                "line_number mismatch at offset {off}"
            );
            assert_eq!(
                idx.line_bounds(off),
                exp_lb,
                "line_bounds mismatch at offset {off}"
            );
        }
        // Exhaustive: every offset in a short prefix.
        for off in 0..data.len().min(2000) {
            assert_eq!(idx.line_number(off), brute_line_number(&data, off));
            assert_eq!(idx.line_bounds(off), brute_line_bounds(&data, off));
        }
    }

    #[test]
    fn test_line_index_crlf_preserves_semantics() {
        // The moonshot scanner counts `b'\n'` only; `\r` is part of
        // the line body.  A line ending in `\r\n` should still be
        // treated as a single line whose `line_end` excludes the
        // `\n` and whose body includes the `\r`.
        let data = b"abc\r\ndef\r\nghi";
        let idx = LineIndex::build(data);
        // Newlines at 4 and 9 (the `\n` bytes after each `\r`).
        assert_eq!(idx.newline_count(), 2);
        assert_eq!(idx.line_count(), 3);

        // The offset of the `\r` in "abc\r\n" is 3; the offset of
        // the `\n` is 4.  Both belong to line 1.
        assert_eq!(idx.line_number(3), 1); // \r of line 1
        assert_eq!(idx.line_number(4), 1); // \n of line 1
        assert_eq!(idx.line_number(5), 2); // 'd' of line 2
        assert_eq!(idx.line_number(9), 2); // \n of line 2
        assert_eq!(idx.line_number(10), 3); // 'g' of line 3

        // Line body for line 1 includes the `\r` but not the `\n`.
        assert_eq!(idx.line_bounds(3), (0, 4));
        assert_eq!(idx.line_bounds(4), (0, 4));
        // Line 3 is the final unterminated line; line_end == data.len()
        // (13 bytes total for "abc\r\ndef\r\nghi").
        assert_eq!(idx.line_number(12), 3); // 'i' of line 3
        assert_eq!(idx.line_bounds(12), (10, 13));
        assert_eq!(idx.line_bounds(10), (10, 13));
    }

    #[test]
    fn test_line_index_final_unterminated_line() {
        // "abc\ndef" (no trailing newline) → 2 lines.
        let data = b"abc\ndef";
        let idx = LineIndex::build(data);
        assert_eq!(idx.newline_count(), 1);
        assert_eq!(idx.line_count(), 2);
        assert_eq!(idx.line_number(0), 1);
        assert_eq!(idx.line_number(2), 1);
        assert_eq!(idx.line_number(3), 1); // at \n
        assert_eq!(idx.line_number(4), 2);
        assert_eq!(idx.line_number(7), 2);
        // The final line's bounds extend to data.len() even though
        // there's no terminator.
        assert_eq!(idx.line_bounds(7), (4, 7));
        assert_eq!(idx.line_bounds(4), (4, 7));
    }

    #[test]
    fn test_line_index_from_newlines_and_metadata() {
        // Verify the `from_newlines` constructor and the
        // metadata accessors (`newline_count`, `line_count`,
        // `data_len`).
        let data = b"a\nbb\nccc";
        let newlines: Vec<usize> = memchr::memchr_iter(b'\n', data).collect();
        let idx = LineIndex::from_newlines(newlines, data.len());
        assert_eq!(idx.newline_count(), 2);
        assert_eq!(idx.line_count(), 3);
        // "a\nbb\nccc" is 8 bytes (1 + 1 + 2 + 1 + 3).
        assert_eq!(idx.data_len(), 8);
        assert_eq!(idx.line_number(0), 1);
        assert_eq!(idx.line_number(4), 2);
        assert_eq!(idx.line_number(7), 3);
    }

    #[test]
    #[should_panic(expected = "must be strictly sorted")]
    #[cfg(debug_assertions)]
    fn test_line_index_from_newlines_rejects_unsorted_debug() {
        // An out-of-order newlines slice must be rejected in debug
        // builds (sortness is the contract).
        let bad = vec![5usize, 1, 9];
        let _ = LineIndex::from_newlines(bad, 100);
    }

    #[test]
    fn test_line_index_many_short_lines_round_trip() {
        // "Many-lines" round-trip: 1 M one-byte lines.  Brute-force
        // every 1000th offset and a handful of mid-line positions
        // to keep the test fast.
        let mut data = Vec::with_capacity(2_000_000);
        for _ in 0..1_000_000 {
            data.push(b'x');
            data.push(b'\n');
        }
        let idx = LineIndex::build(&data);
        assert_eq!(idx.newline_count(), 1_000_000);
        assert_eq!(idx.line_count(), 1_000_001);

        // Brute-force the first 200 lines fully and the rest
        // sampled at every 10_000th line.
        for ln in 1..=200u64 {
            let start = ((ln - 1) * 2) as usize;
            let end = start + 1;
            assert_eq!(idx.line_number(start), ln);
            assert_eq!(idx.line_number(end), ln);
            assert_eq!(idx.line_bounds(start), (start, end));
        }
        for ln in (201..=1_000_000u64).step_by(10_000) {
            let start = ((ln - 1) * 2) as usize;
            assert_eq!(idx.line_number(start), ln);
        }
    }

    #[test]
    fn test_line_index_out_of_range_clamp_multi_line() {
        // Multi-line buffer, 3 lines, 11 bytes.
        let data = b"abc\ndef\nghi";
        let idx = LineIndex::build(data);
        // One past the last byte clamps to the last line.
        assert_eq!(idx.line_number(data.len()), 3);
        assert_eq!(idx.line_bounds(data.len()), (8, 11));
        // Arbitrarily-large offsets clamp identically.
        assert_eq!(idx.line_number(usize::MAX), 3);
        assert_eq!(idx.line_bounds(usize::MAX), (8, 11));
    }

    // -------------------------------------------------------------------
    // make_excerpt / write_match / write_counts
    // -------------------------------------------------------------------

    fn build_match(line: &[u8], line_number: u64, match_start: usize, match_end: usize) -> Match {
        Match {
            path: std::path::PathBuf::from("/tmp/example.txt"),
            line_number,
            column: match_start + 1,
            match_start,
            match_end,
            line: line.to_vec(),
        }
    }

    #[test]
    fn test_make_excerpt_short_line() {
        // Line shorter than 2*radius: no clipping on either side.
        let line = b"hello world";
        let (prefix, matched, suffix, clip_l, clip_r) = make_excerpt(line, 6, 11, 28);
        assert_eq!(prefix, "hello ");
        assert_eq!(matched, "world");
        assert_eq!(suffix, "");
        assert!(!clip_l);
        assert!(!clip_r);
    }

    #[test]
    fn test_make_excerpt_left_clip() {
        let line = b"abcdefghijklmnopqrstuvwxyz0123456789ABCDEF match here";
        let line_str = std::str::from_utf8(line).unwrap();
        let match_start = line_str.find("match").unwrap();
        let match_end = match_start + "match".len();
        let (prefix, matched, suffix, clip_l, clip_r) =
            make_excerpt(line, match_start, match_end, 5);
        assert!(clip_l);
        assert!(!clip_r);
        // The view starts 5 bytes before the match; the prefix
        // spans bytes [view_start, match_start).
        assert_eq!(prefix, "CDEF ");
        assert_eq!(matched, "match");
        assert_eq!(suffix, " here");
    }

    #[test]
    fn test_make_excerpt_right_clip() {
        let line = b"match here followed by a very long suffix that should be clipped";
        let (prefix, matched, suffix, clip_l, clip_r) = make_excerpt(line, 0, 5, 3);
        assert!(!clip_l);
        assert!(clip_r);
        assert_eq!(prefix, "");
        assert_eq!(matched, "match");
        assert_eq!(suffix, " he");
    }

    #[test]
    fn test_make_excerpt_match_at_end() {
        let line = b"the match";
        let (prefix, matched, suffix, clip_l, clip_r) = make_excerpt(line, 4, 9, 28);
        assert_eq!(prefix, "the ");
        assert_eq!(matched, "match");
        assert_eq!(suffix, "");
        assert!(!clip_l);
        assert!(!clip_r);
    }

    #[test]
    fn test_make_excerpt_empty_match_span_clamps() {
        // An empty match span (start == end) returns the empty
        // matched string with safe clamping on both sides.
        let line = b"hello world";
        let (prefix, matched, suffix, clip_l, clip_r) = make_excerpt(line, 5, 5, 28);
        assert_eq!(prefix, "hello");
        assert_eq!(matched, "");
        assert_eq!(suffix, " world");
        assert!(!clip_l);
        assert!(!clip_r);
    }

    #[test]
    fn test_make_excerpt_match_end_past_line_clamps() {
        // A match that would extend past the line must be clamped
        // safely (no panic, no out-of-bounds slice).
        let line = b"abc";
        let (prefix, matched, suffix, _clip_l, _clip_r) = make_excerpt(line, 1, 999, 28);
        assert_eq!(prefix, "a");
        assert_eq!(matched, "bc");
        assert_eq!(suffix, "");
    }

    #[test]
    fn test_make_excerpt_multibyte_utf8_lossy() {
        // Multi-byte UTF-8 in the line body uses `from_utf8_lossy`
        // replacement characters.  The output is a valid String.
        let line = "héllo wörld".as_bytes();
        let m_start = "héllo ".len();
        let m_end = m_start + "wörld".len();
        let (_p, matched, _s, _cl, _cr) = make_excerpt(line, m_start, m_end, 28);
        // The matched text contains either the original bytes
        // (re-encoded as UTF-8) or U+FFFD replacement
        // characters; either way, it must be a valid `String`
        // and contain at least the ASCII portion intact.
        assert!(matched.starts_with("w") || matched.starts_with('\u{FFFD}'));
    }

    #[test]
    fn test_write_match_count_mode_is_noop() {
        let mut buf = Vec::new();
        let m = build_match(b"hello", 1, 0, 5);
        write_match(&mut buf, &m, true).unwrap();
        assert!(buf.is_empty());
    }

    #[test]
    fn test_write_match_emits_path_line_col_and_excerpt() {
        let mut buf = Vec::new();
        let m = build_match(b"hello world", 7, 6, 11);
        write_match(&mut buf, &m, false).unwrap();
        let s = String::from_utf8(buf).unwrap();
        // The line and column are colored via ANSI escapes; assert
        // the structural pieces and the literal text.
        assert!(s.contains("/tmp/example.txt"));
        assert!(s.contains("7")); // line number
        assert!(s.contains("world")); // matched text
        assert!(s.ends_with('\n'));
    }

    #[test]
    fn test_write_counts_sorts_and_emits_per_path() {
        let mut counts: HashMap<PathBuf, usize> = HashMap::new();
        counts.insert(PathBuf::from("/b.txt"), 5);
        counts.insert(PathBuf::from("/a.txt"), 3);
        counts.insert(PathBuf::from("/c.txt"), 1);
        let mut buf = Vec::new();
        write_counts(&mut buf, &counts).unwrap();
        let s = String::from_utf8(buf).unwrap();
        // Sorted alphabetically.
        let mut lines = s.lines();
        assert_eq!(lines.next(), Some("/a.txt:3"));
        assert_eq!(lines.next(), Some("/b.txt:5"));
        assert_eq!(lines.next(), Some("/c.txt:1"));
    }

    #[test]
    fn test_write_counts_empty_map_emits_nothing() {
        let counts: HashMap<PathBuf, usize> = HashMap::new();
        let mut buf = Vec::new();
        write_counts(&mut buf, &counts).unwrap();
        assert!(buf.is_empty());
    }
}
