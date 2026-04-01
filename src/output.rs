use crate::types::MatchResult;
use crossbeam_channel::Receiver;
use std::collections::HashMap;
use std::io::{self, Write};
use std::path::PathBuf;

pub fn collector_loop(rx: Receiver<MatchResult>, count_mode: bool) {
    let mut out = io::stdout().lock();
    if count_mode {
        let mut counts: HashMap<PathBuf, usize> = HashMap::new();
        while let Ok(hit) = rx.recv() {
            *counts.entry(hit.path).or_insert(0) += 1;
        }
        for (path, count) in counts {
            let _ = writeln!(out, "{}:{}", path.display(), count);
        }
        return;
    }

    while let Ok(hit) = rx.recv() {
        let (prefix, matched, suffix, clipped_left, clipped_right) =
            make_excerpt(&hit.line, hit.match_start, hit.match_end, 28);
        let _ = write!(
            out,
            "\x1b[36m{}\x1b[0m:\x1b[33m{}\x1b[0m:\x1b[35m{}\x1b[0m ",
            hit.path.display(),
            hit.line_number,
            hit.column
        );
        if clipped_left {
            let _ = write!(out, "…");
        }
        let _ = write!(out, "{}\x1b[1;31m{}\x1b[0m{}", prefix, matched, suffix);
        if clipped_right {
            let _ = write!(out, "…");
        }
        let _ = writeln!(out);
    }
}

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
