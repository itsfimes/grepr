// ---------------------------------------------------------------------------
// Integration tests for the grepr release binary.
//
// These tests build `target/release/grepr` and run it against small
// fixture files in a temp directory.  They exercise the merged
// moonshot default scan path through the public CLI entry points
// (literal, `-i`, regex via implicit detection, `-c`, dedup,
// cross-line rejection, binary-skip, no-trailing-newline, multiple
// files).
//
// Run with:
//     cargo build --release
//     cargo test --release --test integration
//
// The release binary at `target/release/grepr` must exist before
// these tests run.
// ---------------------------------------------------------------------------

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// A uniquely-named temp directory that removes itself on drop.
struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new() -> Self {
        let id = COUNTER.fetch_add(1, Ordering::SeqCst);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path =
            std::env::temp_dir().join(format!("grepr_it_{}_{}_{}", std::process::id(), id, nanos));
        fs::create_dir_all(&path).expect("create tempdir");
        Self { path }
    }

    fn write(&self, name: &str, content: &[u8]) -> PathBuf {
        let p = self.path.join(name);
        fs::write(&p, content).expect("write fixture");
        p
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn grepr_binary() -> PathBuf {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/release/grepr");
    if !path.exists() {
        panic!(
            "release binary not found at {}\nrun `cargo build --release` first",
            path.display()
        );
    }
    path
}

/// Run the grepr binary with the given args.  Returns (stdout, stderr, exit_code).
fn run(args: &[&str], cwd: &Path) -> (String, String, i32) {
    let output = Command::new(grepr_binary())
        .args(args)
        .current_dir(cwd)
        .output()
        .expect("run grepr");
    (
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
        output.status.code().unwrap_or(-1),
    )
}

/// Strip ANSI CSI escape sequences (e.g. color codes) so tests can
/// assert on plain text.
fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut iter = s.chars().peekable();
    while let Some(c) = iter.next() {
        if c == '\x1b' && iter.peek() == Some(&'[') {
            iter.next();
            for nc in iter.by_ref() {
                if nc.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn basename(path: &Path) -> &str {
    path.file_name()
        .and_then(|n| n.to_str())
        .expect("path must have a UTF-8 basename")
}

#[test]
fn literal_match_finds_lines_containing_pattern() {
    let dir = TempDir::new();
    let file = dir.write("a.txt", b"foo\nbar foo\nbaz\nfoo bar baz\n");
    let name = basename(&file);
    let (stdout, _, code) = run(&["foo", file.to_str().unwrap()], &dir.path);
    assert_eq!(code, 0, "exit code should be 0");
    let plain = strip_ansi(&stdout);
    let lines: Vec<&str> = plain.lines().collect();

    // Three lines contain `foo`: line 1 (col 1), line 2 (col 5),
    // line 4 (col 1).  Line 3 has no match.
    assert_eq!(lines.len(), 3, "expected 3 output lines in: {plain:?}");
    assert!(
        lines[0].contains(&format!("{name}:1:")) && lines[0].contains("foo"),
        "expected line 1 match in: {plain:?}"
    );
    assert!(
        lines[1].contains(&format!("{name}:2:")) && lines[1].contains("foo"),
        "expected line 2 match in: {plain:?}"
    );
    assert!(
        lines[2].contains(&format!("{name}:4:")) && lines[2].contains("foo"),
        "expected line 4 match in: {plain:?}"
    );
}

#[test]
fn ignore_case_literal_matches_mixed_case() {
    let dir = TempDir::new();
    let file = dir.write("mix.txt", b"FOO bar\nbaz Foo\nqux FoObar\n");
    let name = basename(&file);
    let (stdout, _, code) = run(&["-i", "foo", file.to_str().unwrap()], &dir.path);
    assert_eq!(code, 0);
    let plain = strip_ansi(&stdout);
    let lines: Vec<&str> = plain.lines().collect();

    // All three lines contain a case-insensitive `foo`.
    assert_eq!(lines.len(), 3, "expected 3 matches in: {plain:?}");
    for (i, n) in [1u64, 2, 3].iter().enumerate() {
        assert!(
            lines[i].contains(&format!("{name}:{n}:")),
            "expected line {n} match in: {plain:?}"
        );
    }
}

#[test]
fn case_sensitive_literal_does_not_match_wrong_case() {
    let dir = TempDir::new();
    let file = dir.write("cs.txt", b"FOO\nfoo\nFOObar\n");
    let name = basename(&file);
    let (stdout, _, code) = run(&["foo", file.to_str().unwrap()], &dir.path);
    assert_eq!(code, 0);
    let plain = strip_ansi(&stdout);
    let lines: Vec<&str> = plain.lines().collect();
    // Only the second line is the literal "foo".
    assert_eq!(lines.len(), 1, "expected exactly one match in: {plain:?}");
    assert!(
        lines[0].contains(&format!("{name}:2:")),
        "expected line 2 match in: {plain:?}"
    );
}

#[test]
fn regex_match_implicit_dot_metachar() {
    let dir = TempDir::new();
    let file = dir.write("r.txt", b"foo\nfOo\nfao\nfxo\nf9o\nbar\nbaz\n");
    let name = basename(&file);
    let (stdout, _, code) = run(&["f.o", file.to_str().unwrap()], &dir.path);
    assert_eq!(code, 0);
    let plain = strip_ansi(&stdout);
    let lines: Vec<&str> = plain.lines().collect();

    // `f.o` is implicitly a regex (the `.` is a metacharacter).  It
    // matches "foo", "fOo", "fao", "fxo", "f9o" — five lines.
    assert_eq!(lines.len(), 5, "expected 5 matches in: {plain:?}");
    for n in 1..=5u64 {
        assert!(
            lines.iter().any(|l| l.contains(&format!("{name}:{n}:"))),
            "expected line {n} match in: {plain:?}"
        );
    }
    assert!(
        !lines.iter().any(|l| l.contains(&format!("{name}:6:"))),
        "bar should not match: {plain:?}"
    );
}

#[test]
fn count_mode_literal() {
    let dir = TempDir::new();
    let file = dir.write("c.txt", b"foo\nfoo\nbar foo\nbaz\n");
    let name = basename(&file);
    let (stdout, _, code) = run(&["-c", "foo", file.to_str().unwrap()], &dir.path);
    assert_eq!(code, 0);
    let plain = strip_ansi(&stdout);
    let lines: Vec<&str> = plain.lines().collect();
    assert_eq!(lines.len(), 1, "expected one count line in: {plain:?}");
    assert!(
        lines[0].ends_with(&format!("{name}:3")),
        "expected count of 3 in: {plain:?}"
    );
}

#[test]
fn count_mode_ignore_case() {
    let dir = TempDir::new();
    let file = dir.write("ci.txt", b"FOO\nfoo\nFOObar\n");
    let name = basename(&file);
    let (stdout, _, code) = run(&["-c", "-i", "foo", file.to_str().unwrap()], &dir.path);
    assert_eq!(code, 0);
    let plain = strip_ansi(&stdout);
    let lines: Vec<&str> = plain.lines().collect();
    assert_eq!(lines.len(), 1, "expected one count line in: {plain:?}");
    assert!(
        lines[0].ends_with(&format!("{name}:3")),
        "expected count of 3 in: {plain:?}"
    );
}

#[test]
fn count_mode_regex() {
    let dir = TempDir::new();
    let file = dir.write("cr.txt", b"foo\nfao\nfxo\nf9o\nbar\n");
    let name = basename(&file);
    let (stdout, _, code) = run(&["-c", "f.o", file.to_str().unwrap()], &dir.path);
    assert_eq!(code, 0);
    let plain = strip_ansi(&stdout);
    let lines: Vec<&str> = plain.lines().collect();
    // `f.o` matches four lines.
    assert_eq!(lines.len(), 1, "expected one count line in: {plain:?}");
    assert!(
        lines[0].ends_with(&format!("{name}:4")),
        "expected count of 4 in: {plain:?}"
    );
}

#[test]
fn multiple_matches_on_one_line_collapse_to_one() {
    let dir = TempDir::new();
    let file = dir.write("m.txt", b"foo foo foo\nbar\nfoo foo\n");
    let name = basename(&file);
    // Count mode shows one match per line, regardless of how many
    // times the pattern appears within a line.
    let (stdout, _, code) = run(&["-c", "foo", file.to_str().unwrap()], &dir.path);
    assert_eq!(code, 0);
    let plain = strip_ansi(&stdout);
    let lines: Vec<&str> = plain.lines().collect();
    assert_eq!(lines.len(), 1, "expected one count line in: {plain:?}");
    assert!(
        lines[0].ends_with(&format!("{name}:2")),
        "expected count of 2 in: {plain:?}"
    );

    // In non-count mode, line 1 (with three matches) is reported as
    // a single output line, and line 3 (with two matches) is also
    // reported as a single output line.  So we should see exactly
    // two output lines, one per matching input line.
    let (stdout2, _, _) = run(&["foo", file.to_str().unwrap()], &dir.path);
    let plain2 = strip_ansi(&stdout2);
    let lines2: Vec<&str> = plain2.lines().collect();
    assert_eq!(
        lines2.len(),
        2,
        "expected one output line per matching line: {plain2:?}"
    );
    assert!(lines2[0].contains(&format!("{name}:1:")));
    assert!(lines2[1].contains(&format!("{name}:3:")));
}

#[test]
fn cross_line_pattern_is_rejected() {
    let dir = TempDir::new();
    let file = dir.write("x.txt", b"foo\nbar\nqux\n");
    let name = basename(&file);
    // Pattern is the 7-byte literal "foo<LF>bar" — no single line in
    // the input contains the whole pattern, so the match is
    // rejected by the cross-line guard.
    let pattern = "foo\nbar";
    let (stdout, _, code) = run(&[pattern, file.to_str().unwrap()], &dir.path);
    assert_eq!(code, 0);
    let plain = strip_ansi(&stdout);
    assert!(
        plain.is_empty(),
        "cross-line pattern must not produce any output, got: {plain:?}"
    );

    // Count mode also reports no matches.
    let (stdout2, _, code2) = run(&["-c", pattern, file.to_str().unwrap()], &dir.path);
    assert_eq!(code2, 0);
    let plain2 = strip_ansi(&stdout2);
    assert!(
        !plain2.contains(name),
        "cross-line pattern must not be counted, got: {plain2:?}"
    );
}

#[test]
fn binary_file_with_nul_byte_does_not_crash() {
    let dir = TempDir::new();
    // File contains a NUL byte (the binary-file marker).
    let file = dir.write("bin.dat", b"hello\x00world\nfoo bar\n");
    let name = basename(&file);

    // With `--skip-binary`: file is skipped, no output.
    let (stdout, _, code) = run(
        &["--skip-binary", "hello", file.to_str().unwrap()],
        &dir.path,
    );
    assert_eq!(code, 0, "must not crash on binary file with --skip-binary");
    let plain = strip_ansi(&stdout);
    assert!(
        plain.is_empty(),
        "binary file should be skipped under --skip-binary, got: {plain:?}"
    );

    // Without `--skip-binary`: file is still scanned normally.  The
    // program must not crash even if the file looks binary.
    let (stdout2, _, code2) = run(&["hello", file.to_str().unwrap()], &dir.path);
    assert_eq!(code2, 0, "must not crash on binary file");
    let plain2 = strip_ansi(&stdout2);
    assert!(
        !plain2.is_empty() && plain2.contains(name),
        "without --skip-binary the file should be scanned, got: {plain2:?}"
    );
}

#[test]
fn empty_pattern_does_not_crash() {
    let dir = TempDir::new();
    let file = dir.write("e.txt", b"alpha\nbeta\n");
    let name = basename(&file);
    let (stdout, stderr, code) = run(&["", file.to_str().unwrap()], &dir.path);
    assert_eq!(code, 0, "empty pattern must not crash, stderr: {stderr:?}");
    // The program processes the file (empty pattern matches at every
    // position, dedup'd to one per line).  The file path must
    // appear in the output.
    let plain = strip_ansi(&stdout);
    assert!(
        plain.contains(name),
        "expected file path in output for empty pattern: {plain:?}"
    );
}

#[test]
fn no_trailing_newline_still_matches() {
    let dir = TempDir::new();
    // "foo bar" (7 bytes, no trailing newline).
    let file = dir.write("nt.txt", b"foo bar");
    let name = basename(&file);
    let (stdout, _, code) = run(&["foo", file.to_str().unwrap()], &dir.path);
    assert_eq!(code, 0);
    let plain = strip_ansi(&stdout);
    let lines: Vec<&str> = plain.lines().collect();
    assert_eq!(lines.len(), 1, "expected 1 match in: {plain:?}");
    assert!(
        lines[0].contains(&format!("{name}:1:")) && lines[0].contains("foo"),
        "expected match on unterminated final line: {plain:?}"
    );

    // Count mode also reports 1.
    let (stdout2, _, _) = run(&["-c", "foo", file.to_str().unwrap()], &dir.path);
    let plain2 = strip_ansi(&stdout2);
    let lines2: Vec<&str> = plain2.lines().collect();
    assert_eq!(lines2.len(), 1, "expected one count line in: {plain2:?}");
    assert!(
        lines2[0].ends_with(&format!("{name}:1")),
        "expected count 1 for unterminated line: {plain2:?}"
    );
}

#[test]
fn multiple_files_count_mode_lists_each_path() {
    let dir = TempDir::new();
    let a = dir.write("alpha.txt", b"foo\nbar\n");
    let b = dir.write("beta.txt", b"foo foo\nqux\n");
    let an = basename(&a);
    let bn = basename(&b);
    let (stdout, _, code) = run(
        &["-c", "foo", a.to_str().unwrap(), b.to_str().unwrap()],
        &dir.path,
    );
    assert_eq!(code, 0);
    let plain = strip_ansi(&stdout);
    let lines: Vec<&str> = plain.lines().collect();
    // Order is non-deterministic (HashMap-backed count collector);
    // assert that both expected lines are present.
    let found_a = lines.iter().any(|l| l.contains(an) && l.ends_with(":1"));
    let found_b = lines.iter().any(|l| l.contains(bn) && l.ends_with(":1"));
    assert!(found_a, "expected per-file count for {an} in: {plain:?}");
    assert!(found_b, "expected per-file count for {bn} in: {plain:?}");
}

#[test]
fn multiple_files_non_count_mode_lists_each_path() {
    let dir = TempDir::new();
    let a = dir.write("alpha.txt", b"foo\nbar\n");
    let b = dir.write("beta.txt", b"foo\nqux\n");
    let an = basename(&a);
    let bn = basename(&b);
    let (stdout, _, code) = run(
        &["foo", a.to_str().unwrap(), b.to_str().unwrap()],
        &dir.path,
    );
    assert_eq!(code, 0);
    let plain = strip_ansi(&stdout);
    let lines: Vec<&str> = plain.lines().collect();
    // Each file contributes one output line.  Both paths must
    // appear.
    assert!(
        lines.iter().any(|l| l.contains(an)),
        "{an} path missing: {plain:?}"
    );
    assert!(
        lines.iter().any(|l| l.contains(bn)),
        "{bn} path missing: {plain:?}"
    );
}

/// Verify the bounded channel (capacity 1024) does not deadlock under
/// load.  Generates enough matches to fill the channel many times
/// over.  If the drain pattern were broken, the test would hang and
/// the timeout would fire.
#[test]
fn test_bounded_channel_does_not_deadlock() {
    use std::process::Command;
    use std::sync::mpsc;
    use std::time::Duration;

    let dir = TempDir::new();
    // Create 1500 files, each with 3 lines containing "function".
    // This produces 1500 * 3 = 4500 matches — about 4.4x the
    // channel capacity (1024).  The channel must fill, drain, and
    // refill many times without deadlock.
    let file_count: usize = 1500;
    let matches_per_file: usize = 3;
    for i in 0..file_count {
        let name = format!("f{i:05}.txt");
        let content = "function a\nfunction b\nfunction c\nother text\n";
        dir.write(&name, content.as_bytes());
    }

    let binary = grepr_binary();
    let dir_str = dir.path.to_str().unwrap().to_string();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let output = Command::new(&binary)
            .args(["-c", "function", &dir_str])
            .output()
            .expect("run grepr");
        let _ = tx.send(output);
    });

    // Wait up to 120 seconds.
    let output = rx
        .recv_timeout(Duration::from_secs(120))
        .expect("grepr deadlocked or exceeded 120s timeout — bounded channel has a drain pattern bug");
    assert!(
        output.status.success(),
        "grepr failed: {:?}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut total: usize = 0;
    for line in stdout.lines() {
        if let Some((_, count_str)) = line.rsplit_once(':') {
            if let Ok(n) = count_str.trim().parse::<usize>() {
                total += n;
            }
        }
    }
    let expected = file_count * matches_per_file;
    assert!(
        total > 1024,
        "expected > 1024 matches (channel capacity), got {total}"
    );
    assert_eq!(
        total, expected,
        "expected {expected} matches ({file_count} files x {matches_per_file} matches/file), got {total}"
    );
}
