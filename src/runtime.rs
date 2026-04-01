use crate::stats::{ACTIVE_THREADS, DEFAULT_STACK_BYTES, THREAD_STACK_BYTES};
use std::thread;
use std::thread::JoinHandle;

pub fn spawn_worker_thread<F>(name: &str, f: F) -> JoinHandle<()>
where
    F: FnOnce() + Send + 'static,
{
    let thread_name = name.to_string();
    thread::Builder::new()
        .name(thread_name)
        .stack_size(DEFAULT_STACK_BYTES)
        .spawn(move || {
            ACTIVE_THREADS.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            THREAD_STACK_BYTES.fetch_add(DEFAULT_STACK_BYTES, std::sync::atomic::Ordering::AcqRel);
            f();
            THREAD_STACK_BYTES.fetch_sub(DEFAULT_STACK_BYTES, std::sync::atomic::Ordering::AcqRel);
            ACTIVE_THREADS.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
        })
        .expect("failed to spawn thread")
}
