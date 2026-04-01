use crate::ignore_filter::should_ignore_path;
use crate::scheduler::pop_task;
use crate::stats::{PENDING_DIR_TASKS, PENDING_FILE_TASKS, TASKS_PROCESSED};
use crate::types::Task;
use crossbeam_deque::{Injector, Stealer, Worker};
use ignore::gitignore::Gitignore;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

pub fn discovery_loop(
    local: Worker<Task>,
    stealers: Vec<Stealer<Task>>,
    dir_injector: Arc<Injector<Task>>,
    file_injector: Arc<Injector<Task>>,
    open_dir_semaphore: Arc<(Mutex<usize>, Condvar)>,
    gitignore: Arc<Vec<Gitignore>>,
    respect_gitignore: bool,
) {
    loop {
        if let Some(task) = pop_task(&local, &dir_injector, &stealers) {
            match task {
                Task::ScanDir(path) => {
                    TASKS_PROCESSED.fetch_add(1, Ordering::Relaxed);
                    handle_scan_dir(
                        path,
                        &dir_injector,
                        &file_injector,
                        &open_dir_semaphore,
                        &gitignore,
                        respect_gitignore,
                    );
                    PENDING_DIR_TASKS.fetch_sub(1, Ordering::AcqRel);
                }
                other => {
                    file_injector.push(other);
                }
            }
            continue;
        }

        if PENDING_DIR_TASKS.load(Ordering::Acquire) == 0 {
            break;
        }
        thread::sleep(Duration::from_millis(1));
    }
}

pub fn handle_scan_dir(
    path: std::path::PathBuf,
    dir_injector: &Injector<Task>,
    file_injector: &Injector<Task>,
    open_dir_semaphore: &(Mutex<usize>, Condvar),
    gitignore: &[Gitignore],
    respect_gitignore: bool,
) {
    let permit = acquire_dir_permit(open_dir_semaphore);
    let read_dir = std::fs::read_dir(&path);
    if let Ok(entries) = read_dir {
        for entry in entries.flatten() {
            let child = entry.path();
            let is_dir = child.is_dir();
            if should_ignore_path(&child, is_dir, gitignore, respect_gitignore) {
                continue;
            }
            if is_dir {
                PENDING_DIR_TASKS.fetch_add(1, Ordering::AcqRel);
                dir_injector.push(Task::ScanDir(child));
            } else if child.is_file() {
                PENDING_FILE_TASKS.fetch_add(1, Ordering::AcqRel);
                file_injector.push(Task::SearchFile(child));
            }
        }
    }
    release_dir_permit(open_dir_semaphore, permit);
}

pub fn acquire_dir_permit(open_dir_semaphore: &(Mutex<usize>, Condvar)) -> usize {
    let (lock, cv) = open_dir_semaphore;
    let mut slots = lock.lock().expect("directory semaphore lock poisoned");
    while *slots == 0 {
        slots = cv
            .wait(slots)
            .expect("directory semaphore condvar wait poisoned");
    }
    *slots -= 1;
    1
}

pub fn release_dir_permit(open_dir_semaphore: &(Mutex<usize>, Condvar), permit: usize) {
    let (lock, cv) = open_dir_semaphore;
    let mut slots = lock.lock().expect("directory semaphore lock poisoned");
    *slots += permit;
    cv.notify_one();
}
