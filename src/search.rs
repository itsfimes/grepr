use crate::ignore_filter::{is_probably_binary_file, should_ignore_path};
use crate::matcher::ThreadMatcher;
use crate::moonshot_common::{LineIndex, trim_newline};
use crate::moonshot_matcher::MoonshotMatcher;
use crate::scheduler::pop_task;
use crate::stats::{PENDING_DIR_TASKS, PENDING_FILE_TASKS, SMALL_FILE_THRESHOLD, TASKS_PROCESSED};
use crate::types::{MatchResult, Task};
use crossbeam_channel::Sender;
use crossbeam_deque::{Injector, Stealer, Worker};
use ignore::gitignore::Gitignore;
use memmap2::{Advice, Mmap, UncheckedAdvice};
use std::borrow::Cow;
use std::fs::File;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;

#[derive(Clone)]
pub struct SearchContext {
    pub file_injector: Arc<Injector<Task>>,
    pub tx: Sender<MatchResult>,
    pub cli: crate::types::Cli,
    pub gitignore: Arc<Vec<Gitignore>>,
}

pub fn search_loop(
    local: Worker<Task>,
    stealers: Vec<Stealer<Task>>,
    matcher: ThreadMatcher,
    ctx: SearchContext,
    dir_injector: Arc<Injector<Task>>,
) {
    loop {
        if let Some(task) = pop_task(&local, &ctx.file_injector, &stealers) {
            match task {
                Task::SearchFile(path) => {
                    TASKS_PROCESSED.fetch_add(1, Ordering::Relaxed);
                    handle_search_file(path, &matcher, &ctx);
                }
                other => {
                    dir_injector.push(other);
                }
            }
            continue;
        }

        let pending_files = PENDING_FILE_TASKS.load(Ordering::Acquire);
        let pending_dirs = PENDING_DIR_TASKS.load(Ordering::Acquire);
        if pending_files == 0 && pending_dirs == 0 {
            break;
        }
        thread::sleep(Duration::from_millis(1));
    }
}

/// Either an in-memory read of the file (`std::fs::read`) or a
/// memory-mapped file.  `as_slice` returns the underlying bytes
/// without copying; the lifetime of the returned `&[u8]` is tied to
/// `&self` (the `Mmap` must remain alive for the duration of the
/// borrow).
enum OwnedFile {
    Read(Vec<u8>),
    Mmap(Arc<Mmap>),
}

impl OwnedFile {
    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Read(v) => v.as_slice(),
            Self::Mmap(m) => m.as_ref(),
        }
    }
}

pub fn handle_search_file(path: PathBuf, matcher: &ThreadMatcher, ctx: &SearchContext) {
    if should_ignore_path(
        &path,
        false,
        ctx.gitignore.as_ref(),
        ctx.cli.respect_gitignore,
    ) {
        PENDING_FILE_TASKS.fetch_sub(1, Ordering::AcqRel);
        return;
    }
    if ctx.cli.skip_binary && is_probably_binary_file(&path) {
        PENDING_FILE_TASKS.fetch_sub(1, Ordering::AcqRel);
        return;
    }

    let path = std::sync::Arc::new(path);

    let metadata = match std::fs::metadata(&*path) {
        Ok(m) => m,
        Err(_) => {
            PENDING_FILE_TASKS.fetch_sub(1, Ordering::AcqRel);
            return;
        }
    };

    let file_size = metadata.len() as usize;

    // Read the whole file into memory, or mmap it for large files.
    // The moonshot path runs the whole-buffer scan over `owned`
    // regardless of which arm produced it.
    let owned: OwnedFile = if ctx.cli.no_mmap || file_size < SMALL_FILE_THRESHOLD {
        match std::fs::read(&*path) {
            Ok(data) => OwnedFile::Read(data),
            Err(_) => {
                PENDING_FILE_TASKS.fetch_sub(1, Ordering::AcqRel);
                return;
            }
        }
    } else {
        let file = match File::open(&*path) {
            Ok(f) => f,
            Err(_) => {
                PENDING_FILE_TASKS.fetch_sub(1, Ordering::AcqRel);
                return;
            }
        };
        let mmap = match unsafe { Mmap::map(&file) } {
            Ok(mm) => mm,
            Err(_) => {
                PENDING_FILE_TASKS.fetch_sub(1, Ordering::AcqRel);
                return;
            }
        };
        let _ = mmap.advise(Advice::Sequential);
        OwnedFile::Mmap(Arc::new(mmap))
    };

    let original_slice: &[u8] = owned.as_slice();

    let line_index = LineIndex::build(original_slice);

    // For `-i` mode, build a lowercased copy for the MoonshotMatcher.
    // Lowercasing is byte-by-byte and preserves length, so every
    // offset in the lowercased buffer is also a valid offset in the
    // original buffer — the single `LineIndex` is shared between the
    // scan and the line-content extraction.
    let scan_buf: Cow<[u8]> = if ctx.cli.ignore_case {
        Cow::Owned(
            original_slice
                .iter()
                .map(|b| b.to_ascii_lowercase())
                .collect(),
        )
    } else {
        Cow::Borrowed(original_slice)
    };

    let moonshot: MoonshotMatcher = match matcher.to_moonshot() {
        Ok(m) => m,
        Err(_) => {
            PENDING_FILE_TASKS.fetch_sub(1, Ordering::AcqRel);
            return;
        }
    };

    if let Some(filter) = moonshot.rare_byte_filter()
        && !filter.matches(&scan_buf)
    {
        PENDING_FILE_TASKS.fetch_sub(1, Ordering::AcqRel);
        return;
    }

    let hits = moonshot.find_iter(&scan_buf, &line_index);

    for (start, end) in hits {
        let (line_start, line_end) = line_index.line_bounds(start);
        let line = trim_newline(&original_slice[line_start..line_end]);
        let line_number = line_index.line_number(start);
        let local_start = start - line_start;
        let local_end = end - line_start;
        let _ = ctx.tx.send(MatchResult {
            path: Arc::clone(&path),
            line_number,
            column: local_start + 1,
            match_start: local_start,
            match_end: local_end,
            line: line.to_vec(),
        });
    }

    PENDING_FILE_TASKS.fetch_sub(1, Ordering::AcqRel);

    // Release mmap pages from the process's RSS promptly. The mmap is
    // exclusively owned by this thread (no Arc clones were made) and is
    // file-backed, so dropping pages is safe — they will be repopulated
    // from the file if needed before the mmap is dropped.
    if let OwnedFile::Mmap(ref mmap) = owned {
        // SAFETY: The mmap is file-backed (created via Mmap::map(&file))
        // and is exclusively owned by this function (no Arc::clone was
        // made and the mmap is dropped at the end of this scope).
        // MADV_DONTNEED on a file-backed mapping tells the kernel to
        // drop the pages from the process's RSS; subsequent access
        // (which won't happen here because the mmap is dropped
        // immediately after) would repopulate from the file.
        let _ = unsafe {
            mmap.unchecked_advise_range(UncheckedAdvice::DontNeed, 0, mmap.len())
        };
    }
}
