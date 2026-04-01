use ignore::gitignore::{Gitignore, GitignoreBuilder};
use ignore::Match as IgnoreMatch;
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
        let gitignore_path = root.join(".gitignore");
        if gitignore_path.exists() {
            let _ = builder.add(gitignore_path);
        }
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

    for gi in gitignore {
        if matches!(
            gi.matched_path_or_any_parents(path, is_dir),
            IgnoreMatch::Ignore(_)
        ) {
            return true;
        }
    }
    false
}

pub fn is_probably_binary_file(path: &Path) -> bool {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(_) => return false,
    };
    let mut reader = BufReader::new(file);
    let mut probe = [0_u8; 8192];
    let read = match reader.read(&mut probe) {
        Ok(n) => n,
        Err(_) => return false,
    };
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
