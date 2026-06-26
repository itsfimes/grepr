use ignore::Match as IgnoreMatch;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use memchr::memchr;
use std::fs::File;
use std::io::{self, BufReader, Read};
use std::path::{Path, PathBuf};

pub fn build_gitignore_matchers(paths: &[PathBuf], enabled: bool) -> io::Result<Vec<Gitignore>> {
    if !enabled {
        return Ok(vec![Gitignore::empty()]);
    }

    let mut matchers = Vec::new();
    for path in paths {
        let root = if path.is_dir() {
            path.clone()
        } else if let Some(parent) = path.parent() {
            parent.to_path_buf()
        } else {
            std::env::current_dir()?
        };
        let mut builder = GitignoreBuilder::new(&root);
        let _ = builder.add(root.join(".gitignore"));
        let matcher = builder
            .build()
            .map_err(|e| io::Error::other(format!("failed to build .gitignore matcher: {e}")))?;
        matchers.push(matcher);
    }

    if matchers.is_empty() {
        matchers.push(Gitignore::empty());
    }
    Ok(matchers)
}

pub fn should_ignore_path(
    path: &Path,
    is_dir: bool,
    gitignore: &[Gitignore],
    enabled: bool,
) -> bool {
    if !enabled {
        return false;
    }

    gitignore.iter().any(|gi| {
        matches!(
            gi.matched_path_or_any_parents(path, is_dir),
            IgnoreMatch::Ignore(_)
        )
    })
}

pub fn is_probably_binary_file(path: &Path) -> bool {
    let Ok(file) = File::open(path) else { return false };
    let mut reader = BufReader::new(file);
    let mut probe = [0_u8; 8192];
    let Ok(read) = reader.read(&mut probe) else { return false };
    if read == 0 {
        return false;
    }

    let bytes = &probe[..read];
    if memchr(b'\0', bytes).is_some() {
        return true;
    }

    let control = bytes
        .iter()
        .filter(|&&b| (b < 0x09) || (b > 0x0D && b < 0x20))
        .count();
    control * 100 / bytes.len() > 30
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn tmp_file(name: &str, bytes: &[u8]) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "grepr_iftest_{}_{:?}",
            std::process::id(),
            name
        ));
        let _ = std::fs::remove_file(&dir);
        let mut f = File::create(&dir).expect("create");
        f.write_all(bytes).expect("write");
        dir
    }

    #[test]
    fn binary_detection_finds_nul_byte() {
        let p = tmp_file("nul", b"hello\x00world\n");
        assert!(is_probably_binary_file(&p));
    }

    #[test]
    fn binary_detection_finds_high_control_ratio() {
        let p = tmp_file("ctl", &[0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08]);
        assert!(is_probably_binary_file(&p));
    }

    #[test]
    fn binary_detection_accepts_normal_text() {
        let p = tmp_file("text", b"the quick brown fox\njumps over\n");
        assert!(!is_probably_binary_file(&p));
    }

    #[test]
    fn binary_detection_accepts_tab_newline_cr() {
        let p = tmp_file("ws", b"a\tb\nc\x0bd\x0ce\rf\n");
        assert!(!is_probably_binary_file(&p));
    }

    #[test]
    fn binary_detection_empty_file_is_not_binary() {
        let p = tmp_file("empty", b"");
        assert!(!is_probably_binary_file(&p));
    }

    #[test]
    fn binary_detection_missing_file_is_not_binary() {
        let p = PathBuf::from("/tmp/grepr_iftest_does_not_exist_xyz_12345");
        assert!(!is_probably_binary_file(&p));
    }

    #[test]
    fn should_ignore_path_disabled_returns_false() {
        let gi = Gitignore::empty();
        let p = Path::new("Cargo.toml");
        assert!(!should_ignore_path(p, false, std::slice::from_ref(&gi), false));
    }

    #[test]
    fn should_ignore_path_empty_matchers_returns_false() {
        let p = Path::new("Cargo.toml");
        assert!(!should_ignore_path(p, false, &[], true));
    }

    #[test]
    fn build_matchers_disabled_returns_single_empty() {
        let matchers =
            build_gitignore_matchers(&[PathBuf::from(".")], false).expect("build");
        assert_eq!(matchers.len(), 1);
    }

    #[test]
    fn build_matchers_empty_paths_enabled_returns_single_empty() {
        let matchers = build_gitignore_matchers(&[], true).expect("build");
        assert_eq!(matchers.len(), 1);
    }
}
