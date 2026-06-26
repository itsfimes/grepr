mod discovery;
mod ignore_filter;
mod matcher;
mod moonshot_common;
mod moonshot_matcher;
mod output;
mod runtime;
mod scheduler;
mod search;
mod stats;
mod types;

use clap::Parser;
use crossbeam_deque::{Injector, Stealer, Worker};
use ignore::gitignore::Gitignore;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;

use crate::discovery::discovery_loop;
use crate::ignore_filter::{build_gitignore_matchers, should_ignore_path};
use crate::matcher::ThreadMatcher;
use crate::output::collector_loop;
use crate::runtime::spawn_worker_thread;
use crate::search::{BudgetSync, MappingRegistry, SearchContext, search_loop};
use crate::stats::{
    DISCOVERY_THREADS, MAPPED_BYTES, MAX_OPEN_DIRS, PENDING_DIR_TASKS, PENDING_FILE_TASKS,
    TASKS_PROCESSED,
};
use crate::types::{Cli, MatchResult, Task};

fn main() -> io::Result<()> {
    let cli = Cli::parse();
    let search_threads = cli.threads.max(1);
    let ram_budget_bytes = cli
        .ram_budget
        .saturating_mul(1024)
        .saturating_mul(1024)
        .saturating_mul(1024);

    let dir_injector = Arc::new(Injector::<Task>::new());
    let file_injector = Arc::new(Injector::<Task>::new());

    let dir_workers: Vec<Worker<Task>> =
        (0..DISCOVERY_THREADS).map(|_| Worker::new_fifo()).collect();
    let dir_stealers: Vec<Stealer<Task>> = dir_workers.iter().map(Worker::stealer).collect();

    let search_workers: Vec<Worker<Task>> =
        (0..search_threads).map(|_| Worker::new_fifo()).collect();
    let search_stealers: Vec<Stealer<Task>> = search_workers.iter().map(Worker::stealer).collect();

    let open_dir_semaphore = Arc::new((Mutex::new(MAX_OPEN_DIRS), Condvar::new()));
    let budget_sync = BudgetSync::new();
    let mapping_registry = MappingRegistry::new();
    let gitignore = Arc::new(build_gitignore_matchers(&cli.paths, cli.respect_gitignore)?);

    seed_initial_tasks(
        &cli.paths,
        &dir_injector,
        &file_injector,
        gitignore.as_ref(),
        cli.respect_gitignore,
    )?;

    let (tx, rx) = crossbeam_channel::unbounded::<MatchResult>();
    let collector_handle = spawn_worker_thread("collector", move || collector_loop(rx, cli.count));

    let discovery_handles = spawn_discovery_pool(
        Arc::clone(&dir_injector),
        dir_workers,
        dir_stealers,
        Arc::clone(&file_injector),
        Arc::clone(&open_dir_semaphore),
        Arc::clone(&gitignore),
        cli.respect_gitignore,
    );

    let search_ctx = SearchContext {
        file_injector: Arc::clone(&file_injector),
        ram_budget_bytes,
        budget_sync: budget_sync.clone(),
        mapping_registry: mapping_registry.clone(),
        tx: tx.clone(),
        cli: cli.clone(),
        gitignore,
    };

    let search_handles = spawn_search_pool(
        search_workers,
        search_stealers,
        search_ctx,
        Arc::clone(&dir_injector),
    )?;

    drop(tx);

    for handle in discovery_handles {
        let _ = handle.join();
    }
    for handle in search_handles {
        let _ = handle.join();
    }
    let _ = collector_handle.join();

    if cli.debug_stats {
        eprintln!(
            "debug: mapped_bytes={}",
            MAPPED_BYTES.load(Ordering::Acquire)
        );
        eprintln!(
            "debug: active_threads={}",
            stats::ACTIVE_THREADS.load(Ordering::Acquire)
        );
        eprintln!(
            "debug: thread_stack_bytes={}",
            stats::THREAD_STACK_BYTES.load(Ordering::Acquire)
        );
        eprintln!(
            "debug: tasks_processed={}",
            TASKS_PROCESSED.load(Ordering::Acquire)
        );
        eprintln!(
            "debug: pending_dir_tasks={}",
            PENDING_DIR_TASKS.load(Ordering::Acquire)
        );
        eprintln!(
            "debug: pending_file_tasks={}",
            PENDING_FILE_TASKS.load(Ordering::Acquire)
        );
    }

    Ok(())
}

fn seed_initial_tasks(
    paths: &[PathBuf],
    dir_injector: &Injector<Task>,
    file_injector: &Injector<Task>,
    gitignore: &[Gitignore],
    respect_gitignore: bool,
) -> io::Result<()> {
    for path in paths {
        if should_ignore_path(path, path.is_dir(), gitignore, respect_gitignore) {
            continue;
        }
        if path.is_dir() {
            PENDING_DIR_TASKS.fetch_add(1, Ordering::AcqRel);
            dir_injector.push(Task::ScanDir(path.clone()));
        } else if path.is_file() {
            PENDING_FILE_TASKS.fetch_add(1, Ordering::AcqRel);
            file_injector.push(Task::SearchFile(path.clone()));
        } else if std::fs::metadata(path).is_err() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("path not found: {}", path.display()),
            ));
        }
    }
    Ok(())
}

fn spawn_discovery_pool(
    dir_injector: Arc<Injector<Task>>,
    workers: Vec<Worker<Task>>,
    stealers: Vec<Stealer<Task>>,
    file_injector: Arc<Injector<Task>>,
    open_dir_semaphore: Arc<(Mutex<usize>, Condvar)>,
    gitignore: Arc<Vec<Gitignore>>,
    respect_gitignore: bool,
) -> Vec<JoinHandle<()>> {
    workers
        .into_iter()
        .enumerate()
        .map(|(idx, worker)| {
            let local_stealers = stealers.clone();
            let dir_injector = Arc::clone(&dir_injector);
            let file_injector = Arc::clone(&file_injector);
            let open_dir_semaphore = Arc::clone(&open_dir_semaphore);
            let gitignore = Arc::clone(&gitignore);
            spawn_worker_thread(&format!("discovery-{idx}"), move || {
                discovery_loop(
                    worker,
                    local_stealers,
                    dir_injector,
                    file_injector,
                    open_dir_semaphore,
                    gitignore,
                    respect_gitignore,
                )
            })
        })
        .collect()
}

fn spawn_search_pool(
    workers: Vec<Worker<Task>>,
    stealers: Vec<Stealer<Task>>,
    ctx: SearchContext,
    dir_injector: Arc<Injector<Task>>,
) -> io::Result<Vec<JoinHandle<()>>> {
    workers
        .into_iter()
        .enumerate()
        .map(|(idx, worker)| {
            let local_stealers = stealers.clone();
            let ctx_clone = ctx.clone();
            let matcher = ThreadMatcher::from_pattern(&ctx.cli.pattern, ctx.cli.ignore_case)?;
            let dir_injector = Arc::clone(&dir_injector);
            Ok(spawn_worker_thread(&format!("search-{idx}"), move || {
                search_loop(worker, local_stealers, matcher, ctx_clone, dir_injector)
            }))
        })
        .collect()
}
