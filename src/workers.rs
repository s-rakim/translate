//! A small fixed-size thread pool for blocking network calls.

use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

type Job = Box<dyn FnOnce() + Send + 'static>;

pub struct Workers {
    sender: Mutex<Option<Sender<Job>>>,
    /// Jobs queued or running.
    busy: Arc<(Mutex<usize>, Condvar)>,
}

impl Workers {
    pub fn new(count: usize, name: &str) -> Self {
        let (sender, receiver) = channel::<Job>();
        let receiver = Arc::new(Mutex::new(receiver));
        let busy = Arc::new((Mutex::new(0usize), Condvar::new()));
        for i in 0..count.max(1) {
            let receiver: Arc<Mutex<Receiver<Job>>> = receiver.clone();
            let busy = busy.clone();
            thread::Builder::new()
                .name(format!("{name}-{i}"))
                .spawn(move || loop {
                    let job = match receiver.lock() {
                        Ok(rx) => rx.recv(),
                        Err(_) => return,
                    };
                    let Ok(job) = job else { return }; // pool dropped
                    // A panicking job must not take the worker down with it.
                    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(job)).is_err() {
                        log::error!("a background job panicked");
                    }
                    let (count, cv) = &*busy;
                    let mut n = count.lock().expect("lock");
                    *n -= 1;
                    cv.notify_all();
                })
                .expect("spawn worker");
        }
        Workers { sender: Mutex::new(Some(sender)), busy }
    }

    pub fn submit(&self, job: impl FnOnce() + Send + 'static) {
        let guard = self.sender.lock().expect("lock");
        let Some(sender) = guard.as_ref() else { return };
        *self.busy.0.lock().expect("lock") += 1;
        if sender.send(Box::new(job)).is_err() {
            let mut n = self.busy.0.lock().expect("lock");
            *n -= 1;
        }
    }

    /// Block until every queued job is done, or `timeout` passes.
    pub fn wait_idle(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let (count, cv) = &*self.busy;
        let mut n = count.lock().expect("lock");
        while *n > 0 {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            n = cv.wait_timeout(n, left).expect("lock").0;
        }
        true
    }

    /// Stop taking jobs; running ones finish on their own.
    pub fn shutdown(&self) {
        self.sender.lock().expect("lock").take();
    }
}

impl Drop for Workers {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn runs_jobs_and_survives_a_panic() {
        let w = Workers::new(2, "t");
        let n = Arc::new(AtomicUsize::new(0));
        w.submit(|| panic!("boom"));
        for _ in 0..10 {
            let n = n.clone();
            w.submit(move || {
                n.fetch_add(1, Ordering::SeqCst);
            });
        }
        assert!(w.wait_idle(Duration::from_secs(5)));
        assert_eq!(n.load(Ordering::SeqCst), 10);
    }
}
