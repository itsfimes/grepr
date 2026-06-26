use crate::ignore_filter::{is_probably_binary_file, should_ignore_path};
use crate::matcher::ThreadMatcher;
use crate::moonshot_common::{LineIndex, trim_newline};
use crate::moonshot_matcher::MoonshotMatcher;
use crate::scheduler::pop_task;
use crate::stats::{
    CHUNK_TARGET_SIZE, MAPPED_BYTES, PENDING_DIR_TASKS, PENDING_FILE_TASKS, SMALL_FILE_THRESHOLD,
    TASKS_PROCESSED,
};
use crate::types::{MatchResult, Task};
use crossbeam_channel::Sender;
use crossbeam_deque::{Injector, Stealer, Worker};
use ignore::gitignore::Gitignore;
use memchr::{memchr, memchr_iter};
use memmap2::{Advice, Mmap};
use std::borrow::Cow;
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufRead, BufReader};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

#[derive(Clone)]
pub struct BudgetSync {
    pub inner: Arc<(Mutex<()>, Condvar)>,
}

impl BudgetSync {
    pub fn new() -> Self {
        Self {
            inner: Arc::new((Mutex::new(()), Condvar::new())),
        }
    }

    pub fn notify_all(&self) {
        let (_, cv) = &*self.inner;
        cv.notify_all();
    }
}

#[allow(dead_code)]
struct MappingHolder {
    mmap: Arc<Mmap>,
    size: usize,
    path: PathBuf,
    remaining_chunks: usize,
    budget_sync: BudgetSync,
}

impl Drop for MappingHolder {
    fn drop(&mut self) {
        let _ = Arc::strong_count(&self.mmap);
        MAPPED_BYTES.fetch_sub(self.size, Ordering::AcqRel);
        self.budget_sync.notify_all();
    }
}

#[derive(Clone)]
pub struct MappingRegistry {
    map: Arc<Mutex<HashMap<usize, MappingHolder>>>,
}

impl MappingRegistry {
    pub fn new() -> Self {
        Self {
            map: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    #[allow(dead_code)]
    pub fn insert(
        &self,
        mmap: Arc<Mmap>,
        size: usize,
        path: PathBuf,
        remaining_chunks: usize,
        budget_sync: BudgetSync,
    ) {
        let key = Arc::as_ptr(&mmap) as usize;
        let holder = MappingHolder {
            mmap: Arc::clone(&mmap),
            size,
            path,
            remaining_chunks,
            budget_sync,
        };
        let mut guard = self.map.lock().expect("mapping registry lock poisoned");
        guard.insert(key, holder);
    }

    #[allow(dead_code)]
    pub fn path_for(&self, mmap: &Arc<Mmap>) -> Option<PathBuf> {
        let key = Arc::as_ptr(mmap) as usize;
        let guard = self.map.lock().expect("mapping registry lock poisoned");
        guard.get(&key).map(|holder| holder.path.clone())
    }

    #[allow(dead_code)]
    pub fn mark_chunk_complete(&self, mmap: &Arc<Mmap>) {
        let key = Arc::as_ptr(mmap) as usize;
        let mut guard = self.map.lock().expect("mapping registry lock poisoned");
        let mut should_remove = false;
        if let Some(holder) = guard.get_mut(&key) {
            if holder.remaining_chunks > 1 {
                holder.remaining_chunks -= 1;
            } else {
                should_remove = true;
            }
        }
        if should_remove {
            guard.remove(&key);
        }
    }
}

#[allow(dead_code)]
struct ChunkDropRelease {
    mmap: Arc<Mmap>,
    registry: MappingRegistry,
}

impl ChunkDropRelease {
    fn new(mmap: Arc<Mmap>, registry: MappingRegistry) -> Self {
        Self { mmap, registry }
    }
}

impl Drop for ChunkDropRelease {
    fn drop(&mut self) {
        self.registry.mark_chunk_complete(&self.mmap);
    }
}

#[derive(Clone)]
pub struct SearchContext {
    pub file_injector: Arc<Injector<Task>>,
    pub ram_budget_bytes: usize,
    pub budget_sync: BudgetSync,
    pub mapping_registry: MappingRegistry,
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
                Task::ChunkSearch(mmap, range) => {
                    TASKS_PROCESSED.fetch_add(1, Ordering::Relaxed);
                    handle_chunk_search(mmap, range, &matcher, &ctx);
                    PENDING_FILE_TASKS.fetch_sub(1, Ordering::AcqRel);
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

/// RAII guard that releases a reserved mmap budget on drop.  Held by
/// the whole-buffer moonshot scan path for the lifetime of the
/// per-file scan so the budget is released on every exit path
/// (success or early failure).
struct MmapBudgetGuard {
    size: usize,
    sync: BudgetSync,
}

impl Drop for MmapBudgetGuard {
    fn drop(&mut self) {
        MAPPED_BYTES.fetch_sub(self.size, Ordering::AcqRel);
        self.sync.notify_all();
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

    let metadata = match std::fs::metadata(&path) {
        Ok(m) => m,
        Err(_) => {
            PENDING_FILE_TASKS.fetch_sub(1, Ordering::AcqRel);
            return;
        }
    };

    let file_size = metadata.len() as usize;

    // Read the whole file into memory, or mmap it for large files.
    // The mmap path reserves a RAM budget; `mmap_guard` releases it on
    // every exit path (RAII).  Manual releases before
    // `mmap_guard = Some(...)` cover the open/map failure cases where
    // the guard has not yet been constructed.
    let owned: OwnedFile;
    let mmap_guard: Option<MmapBudgetGuard>;

    if ctx.cli.no_mmap || file_size < SMALL_FILE_THRESHOLD {
        match std::fs::read(&path) {
            Ok(data) => {
                owned = OwnedFile::Read(data);
                mmap_guard = None;
            }
            Err(_) => {
                PENDING_FILE_TASKS.fetch_sub(1, Ordering::AcqRel);
                return;
            }
        }
    } else {
        if reserve_mmap_budget(file_size, ctx.ram_budget_bytes, &ctx.budget_sync).is_err() {
            PENDING_FILE_TASKS.fetch_sub(1, Ordering::AcqRel);
            return;
        }
        let file = match File::open(&path) {
            Ok(f) => f,
            Err(_) => {
                MAPPED_BYTES.fetch_sub(file_size, Ordering::AcqRel);
                ctx.budget_sync.notify_all();
                PENDING_FILE_TASKS.fetch_sub(1, Ordering::AcqRel);
                return;
            }
        };
        let mmap = match unsafe { Mmap::map(&file) } {
            Ok(mm) => mm,
            Err(_) => {
                MAPPED_BYTES.fetch_sub(file_size, Ordering::AcqRel);
                ctx.budget_sync.notify_all();
                PENDING_FILE_TASKS.fetch_sub(1, Ordering::AcqRel);
                return;
            }
        };
        let _ = mmap.advise(Advice::Sequential);
        owned = OwnedFile::Mmap(Arc::new(mmap));
        mmap_guard = Some(MmapBudgetGuard {
            size: file_size,
            sync: ctx.budget_sync.clone(),
        });
    }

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
            drop(mmap_guard);
            PENDING_FILE_TASKS.fetch_sub(1, Ordering::AcqRel);
            return;
        }
    };

    if let Some(filter) = moonshot.rare_byte_filter()
        && !filter.matches(&scan_buf)
    {
        drop(mmap_guard);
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
            path: path.clone(),
            line_number,
            column: local_start + 1,
            match_start: local_start,
            match_end: local_end,
            line: line.to_vec(),
        });
    }

    drop(mmap_guard);
    PENDING_FILE_TASKS.fetch_sub(1, Ordering::AcqRel);
}

pub fn reserve_mmap_budget(
    file_size: usize,
    budget: usize,
    budget_sync: &BudgetSync,
) -> io::Result<()> {
    if file_size > budget {
        return Err(io::Error::other(format!(
            "file size {} exceeds RAM budget {}",
            file_size, budget
        )));
    }

    loop {
        let current = MAPPED_BYTES.load(Ordering::Acquire);
        let Some(next) = current.checked_add(file_size) else {
            return Err(io::Error::other("mapped bytes overflow"));
        };
        if next <= budget {
            if MAPPED_BYTES
                .compare_exchange(current, next, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return Ok(());
            }
            continue;
        }

        // Condvar wait avoids busy polling while respecting a strict RAM ceiling.
        let (lock, cv) = &*budget_sync.inner;
        let mut guard = lock.lock().expect("budget lock poisoned");
        while MAPPED_BYTES
            .load(Ordering::Acquire)
            .checked_add(file_size)
            .is_none_or(|sum| sum > budget)
        {
            guard = cv.wait(guard).expect("budget condvar wait poisoned");
        }
    }
}

#[allow(dead_code)]
pub fn search_small_file(
    path: &Path,
    matcher: &ThreadMatcher,
    tx: &Sender<MatchResult>,
) -> io::Result<()> {
    let file = File::open(path)?;
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let mut line_number = 1_u64;

    loop {
        line.clear();
        let read = reader.read_until(b'\n', &mut line)?;
        if read == 0 {
            break;
        }
        let normalized = trim_newline(&line);
        if let Some((start, end)) = matcher.find_span(normalized) {
            let _ = tx.send(MatchResult {
                path: path.to_path_buf(),
                line_number,
                column: start + 1,
                match_start: start,
                match_end: end,
                line: normalized.to_vec(),
            });
        }
        line_number += 1;
    }
    Ok(())
}

#[allow(dead_code)]
pub fn split_line_aligned_ranges(
    file_size: usize,
    search_threads: usize,
    mmap: &Mmap,
) -> Vec<Range<usize>> {
    if file_size == 0 {
        return Vec::new();
    }

    let mut chunks = (file_size / CHUNK_TARGET_SIZE).max(1);
    chunks = chunks.min(search_threads.max(1));

    if chunks == 1 {
        return vec![0..file_size];
    }

    let data = mmap.as_ref();
    let mut boundaries = Vec::with_capacity(chunks + 1);
    boundaries.push(0);

    for i in 1..chunks {
        let approx = i * file_size / chunks;
        if approx >= file_size {
            continue;
        }
        // Shift split to the next newline so each chunk owns whole lines.
        let split = if let Some(pos) = memchr(b'\n', &data[approx..]) {
            (approx + pos + 1).min(file_size)
        } else {
            file_size
        };
        if split > *boundaries.last().unwrap_or(&0) {
            boundaries.push(split);
        }
    }

    if *boundaries.last().unwrap_or(&0) != file_size {
        boundaries.push(file_size);
    }

    let mut ranges = Vec::new();
    for pair in boundaries.windows(2) {
        if pair[0] < pair[1] {
            ranges.push(pair[0]..pair[1]);
        }
    }
    if ranges.is_empty() {
        ranges.push(0..file_size);
    }
    ranges
}

#[allow(dead_code)]
pub fn handle_chunk_search(
    mmap: Arc<Mmap>,
    range: Range<usize>,
    matcher: &ThreadMatcher,
    ctx: &SearchContext,
) {
    let _release_guard = ChunkDropRelease::new(Arc::clone(&mmap), ctx.mapping_registry.clone());

    if range.start >= range.end || range.end > mmap.len() {
        return;
    }

    let all = mmap.as_ref();
    let data = &all[range.clone()];
    let mut line_start = 0usize;
    let mut line_number = 1_u64 + memchr_iter(b'\n', &all[..range.start]).count() as u64;
    let path = ctx
        .mapping_registry
        .path_for(&mmap)
        .unwrap_or_else(|| PathBuf::from("<mmap>"));

    for idx in memchr_iter(b'\n', data) {
        let line = trim_newline(&data[line_start..=idx]);
        if let Some((start, end)) = matcher.find_span(line) {
            let _ = ctx.tx.send(MatchResult {
                path: path.clone(),
                line_number,
                column: start + 1,
                match_start: start,
                match_end: end,
                line: line.to_vec(),
            });
        }
        line_start = idx + 1;
        line_number += 1;
    }

    if line_start < data.len() {
        let line = trim_newline(&data[line_start..]);
        if let Some((start, end)) = matcher.find_span(line) {
            let _ = ctx.tx.send(MatchResult {
                path,
                line_number,
                column: start + 1,
                match_start: start,
                match_end: end,
                line: line.to_vec(),
            });
        }
    }
}
