use std::sync::atomic::AtomicUsize;

pub static MAPPED_BYTES: AtomicUsize = AtomicUsize::new(0);
pub static THREAD_STACK_BYTES: AtomicUsize = AtomicUsize::new(0);
pub static ACTIVE_THREADS: AtomicUsize = AtomicUsize::new(0);
pub static TASKS_PROCESSED: AtomicUsize = AtomicUsize::new(0);
pub static PENDING_DIR_TASKS: AtomicUsize = AtomicUsize::new(0);
pub static PENDING_FILE_TASKS: AtomicUsize = AtomicUsize::new(0);

pub const DISCOVERY_THREADS: usize = 8;
pub const SMALL_FILE_THRESHOLD: usize = 64 * 1024;
#[allow(dead_code)]
pub const CHUNK_TARGET_SIZE: usize = 512 * 1024;
pub const MAX_OPEN_DIRS: usize = 256;
pub const DEFAULT_STACK_BYTES: usize = 2 * 1024 * 1024;
