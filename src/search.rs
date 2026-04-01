use crate::ignore_filter::{is_probably_binary_file, should_ignore_path};
use crate::matcher::ThreadMatcher;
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

    pub fn path_for(&self, mmap: &Arc<Mmap>) -> Option<PathBuf> {
        let key = Arc::as_ptr(mmap) as usize;
        let guard = self.map.lock().expect("mapping registry lock poisoned");
        guard.get(&key).map(|holder| holder.path.clone())
    }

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
    if ctx.cli.no_mmap || file_size < SMALL_FILE_THRESHOLD {
        let _ = search_small_file(&path, matcher, &ctx.tx);
        PENDING_FILE_TASKS.fetch_sub(1, Ordering::AcqRel);
        return;
    }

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

    let mmap = Arc::new(mmap);
    let ranges = split_line_aligned_ranges(mmap.len(), ctx.cli.threads.max(1), mmap.as_ref());
    if ranges.is_empty() {
        MAPPED_BYTES.fetch_sub(file_size, Ordering::AcqRel);
        ctx.budget_sync.notify_all();
        PENDING_FILE_TASKS.fetch_sub(1, Ordering::AcqRel);
        return;
    }

    ctx.mapping_registry.insert(
        Arc::clone(&mmap),
        file_size,
        path.clone(),
        ranges.len(),
        ctx.budget_sync.clone(),
    );

    let extra = ranges.len().saturating_sub(1);
    if extra > 0 {
        PENDING_FILE_TASKS.fetch_add(extra, Ordering::AcqRel);
    }

    let mut first_done = false;
    for range in ranges {
        if !first_done {
            first_done = true;
            // Execute the first chunk inline to reduce queue overhead for hot workers.
            handle_chunk_search(Arc::clone(&mmap), range, matcher, ctx);
            PENDING_FILE_TASKS.fetch_sub(1, Ordering::AcqRel);
        } else {
            ctx.file_injector
                .push(Task::ChunkSearch(Arc::clone(&mmap), range));
        }
    }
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

pub fn trim_newline(line: &[u8]) -> &[u8] {
    if line.ends_with(b"\r\n") {
        &line[..line.len().saturating_sub(2)]
    } else if line.ends_with(b"\n") || line.ends_with(b"\r") {
        &line[..line.len().saturating_sub(1)]
    } else {
        line
    }
}
