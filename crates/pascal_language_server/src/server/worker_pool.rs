//! Threads which answer requests, the most urgent first.

use std::{
    any::Any,
    collections::VecDeque,
    io,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::Arc,
    thread,
};

use parking_lot::{Condvar, Mutex};

use super::STACK_SIZE;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Priority {
    /// Nobody waits for it: diagnostics and warming up caches.
    Background,
    Normal,
    /// The user looks at the cursor and waits: completion, signature help, hover.
    Immediate,
}

type Task = Box<dyn FnOnce() + Send>;

#[derive(Default)]
struct Queue {
    immediate: VecDeque<Task>,
    normal: VecDeque<Task>,
    background: VecDeque<Task>,
    /// How many threads are busy with each kind.
    running_normal: usize,
    running_background: usize,
    is_closed: bool,
}

struct Shared {
    queue: Mutex<Queue>,
    is_available: Condvar,
    /// One thread is always left for more urgent tasks.
    maximum_normal: usize,
    maximum_background: usize,
}

pub struct WorkerPool {
    shared: Arc<Shared>,
}

impl WorkerPool {
    pub fn new(thread_count: usize) -> io::Result<Self> {
        let thread_count = thread_count.max(3);
        let shared = Arc::new(Shared {
            queue: Mutex::default(),
            is_available: Condvar::new(),
            maximum_normal: thread_count - 1,
            maximum_background: thread_count - 2,
        });
        for index in 0..thread_count {
            let shared = shared.clone();
            thread::Builder::new()
                .name(format!("worker {index}"))
                .stack_size(STACK_SIZE)
                .spawn(move || shared.run())?;
        }
        Ok(Self { shared })
    }

    pub fn spawn(&self, priority: Priority, task: impl FnOnce() + Send + 'static) {
        let mut queue = self.shared.queue.lock();
        match priority {
            Priority::Background => &mut queue.background,
            Priority::Normal => &mut queue.normal,
            Priority::Immediate => &mut queue.immediate,
        }
        .push_back(Box::new(task));
        drop(queue);
        self.shared.is_available.notify_one();
    }
}

impl Drop for WorkerPool {
    /// Does not wait: a task may take long, and nobody needs its result any more.
    fn drop(&mut self) {
        let mut queue = self.shared.queue.lock();
        queue.is_closed = true;
        queue.immediate.clear();
        queue.normal.clear();
        queue.background.clear();
        drop(queue);
        self.shared.is_available.notify_all();
    }
}

impl Shared {
    fn next(&self) -> Option<(Priority, Task)> {
        let mut queue = self.queue.lock();
        loop {
            if queue.is_closed {
                return None;
            }
            if let Some(task) = queue.immediate.pop_front() {
                return Some((Priority::Immediate, task));
            }
            let running = queue.running_normal + queue.running_background;
            if running < self.maximum_normal
                && let Some(task) = queue.normal.pop_front()
            {
                queue.running_normal += 1;
                return Some((Priority::Normal, task));
            }
            if running < self.maximum_normal
                && queue.running_background < self.maximum_background
                && let Some(task) = queue.background.pop_front()
            {
                queue.running_background += 1;
                return Some((Priority::Background, task));
            }
            self.is_available.wait(&mut queue);
        }
    }

    fn run(&self) {
        while let Some((priority, task)) = self.next() {
            if let Err(message) = catch_panic(task) {
                log::error!("a task failed: {message}");
            }
            let mut queue = self.queue.lock();
            match priority {
                Priority::Background => queue.running_background -= 1,
                Priority::Normal => queue.running_normal -= 1,
                Priority::Immediate => continue,
            }
            drop(queue);
            // A task may have been held back while this one was running.
            self.is_available.notify_one();
        }
    }
}

/// One wrong assumption about some source file must not end the server. What is shared between
/// requests consists of caches, which are filled in one step.
pub fn catch_panic<T>(run: impl FnOnce() -> T) -> Result<T, String> {
    catch_unwind(AssertUnwindSafe(run)).map_err(|payload| panic_message(&*payload))
}

fn panic_message(payload: &(dyn Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_owned()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "unknown panic".to_owned()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;

    #[test]
    fn urgent_tasks_do_not_wait_for_others() {
        let pool = WorkerPool::new(3).unwrap();
        let (release, blocked) = mpsc::channel::<()>();
        let blocked = Arc::new(Mutex::new(blocked));
        for index in 0..10 {
            let blocked = blocked.clone();
            let priority = if index % 2 == 0 {
                Priority::Background
            } else {
                Priority::Normal
            };
            pool.spawn(priority, move || {
                blocked.lock().recv().ok();
            });
        }
        let (sender, receiver) = mpsc::channel();
        pool.spawn(Priority::Immediate, move || sender.send(()).unwrap());
        receiver.recv().unwrap();
        drop(release);
    }

    #[test]
    fn panics_do_not_end_the_threads() {
        let pool = WorkerPool::new(3).unwrap();
        for _ in 0..20 {
            pool.spawn(Priority::Normal, || panic!("expected by the test"));
        }
        let (sender, receiver) = mpsc::channel();
        for _ in 0..10 {
            let sender = sender.clone();
            pool.spawn(Priority::Background, move || sender.send(()).unwrap());
        }
        for _ in 0..10 {
            receiver.recv().unwrap();
        }
    }
}
