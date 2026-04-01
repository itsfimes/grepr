use crate::types::Task;
use crossbeam_deque::{Injector, Steal, Stealer, Worker};

pub fn pop_task(
    local: &Worker<Task>,
    injector: &Injector<Task>,
    stealers: &[Stealer<Task>],
) -> Option<Task> {
    if let Some(task) = local.pop() {
        return Some(task);
    }

    match injector.steal_batch_and_pop(local) {
        Steal::Success(task) => return Some(task),
        Steal::Retry => return None,
        Steal::Empty => {}
    }

    for stealer in stealers {
        match stealer.steal() {
            Steal::Success(task) => return Some(task),
            Steal::Retry => continue,
            Steal::Empty => {}
        }
    }

    None
}
