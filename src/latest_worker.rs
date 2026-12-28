//! One active task and at most one queued task; only the newest result reaches the UI.
use std::sync::{
    Arc, Condvar, Mutex,
    atomic::{AtomicBool, Ordering},
};

#[cfg_attr(test, derive(Default))]
pub struct Cancellation(AtomicBool);

impl Cancellation {
    #[cfg(test)]
    pub fn cancelled() -> Self {
        Self(AtomicBool::new(true))
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

type Task<R> = Box<dyn FnOnce(&Cancellation) -> R + Send>;

struct State<R> {
    queued: Option<(Arc<Cancellation>, Task<R>)>,
    result: Option<R>,
    closed: bool,
}

pub struct LatestWorker<R> {
    shared: Arc<(Mutex<State<R>>, Condvar)>,
    current: Option<Arc<Cancellation>>,
}

impl<R: Send + 'static> LatestWorker<R> {
    pub fn new(ctx: egui::Context) -> Self {
        let shared = Arc::new((Mutex::new(State { queued: None, result: None, closed: false }), Condvar::new()));
        let worker = Arc::clone(&shared);
        std::thread::spawn(move || {
            let (lock, wake) = &*worker;
            loop {
                let mut state = wake.wait_while(lock.lock().unwrap(), |s| s.queued.is_none() && !s.closed).unwrap();
                if state.closed {
                    return;
                }
                let (cancel, task): (Arc<Cancellation>, Task<R>) = state.queued.take().unwrap();
                drop(state);
                if cancel.is_cancelled() {
                    continue;
                }
                let result = task(&cancel);
                let mut state = lock.lock().unwrap();
                if !cancel.is_cancelled() && !state.closed {
                    state.result = Some(result);
                    drop(state);
                    ctx.request_repaint();
                }
            }
        });
        Self { shared, current: None }
    }

    pub fn submit(&mut self, task: impl FnOnce(&Cancellation) -> R + Send + 'static) {
        let (lock, wake) = &*self.shared;
        let mut state = lock.lock().unwrap();
        if let Some(cancel) = &self.current {
            cancel.0.store(true, Ordering::Relaxed);
        }
        let cancel = Arc::new(Cancellation(AtomicBool::new(false)));
        state.result = None;
        state.queued = Some((Arc::clone(&cancel), Box::new(task)));
        self.current = Some(cancel);
        wake.notify_one();
    }

    pub fn is_busy(&self) -> bool {
        self.current.is_some()
    }

    pub fn take_result(&mut self) -> Option<R> {
        let result = self.shared.0.lock().unwrap().result.take();
        if result.is_some() {
            self.current = None;
        }
        result
    }

    pub fn cancel(&mut self) {
        let mut state = self.shared.0.lock().unwrap();
        if let Some(cancel) = self.current.take() {
            cancel.0.store(true, Ordering::Relaxed);
        }
        state.queued = None;
        state.result = None;
    }
}

impl<R> Drop for LatestWorker<R> {
    fn drop(&mut self) {
        let (lock, wake) = &*self.shared;
        let mut state = lock.lock().unwrap();
        if let Some(cancel) = &self.current {
            cancel.0.store(true, Ordering::Relaxed);
        }
        state.closed = true;
        state.queued = None;
        wake.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::mpsc, time::{Duration, Instant}};

    #[test]
    fn only_latest_queued_job_can_publish() {
        let mut worker = LatestWorker::new(egui::Context::default());
        let (started_tx, started_rx) = mpsc::channel();
        let (finish_tx, finish_rx) = mpsc::channel();
        let (cancelled_tx, cancelled_rx) = mpsc::channel();
        worker.submit(move |cancel| {
            started_tx.send(()).unwrap();
            finish_rx.recv().unwrap();
            cancelled_tx.send(cancel.is_cancelled()).unwrap();
            1
        });
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        worker.submit(|_| 2);
        worker.submit(|_| 3);
        finish_tx.send(()).unwrap();
        assert!(cancelled_rx.recv_timeout(Duration::from_secs(2)).unwrap());
        let deadline = Instant::now() + Duration::from_secs(2);
        let result = loop {
            if let Some(result) = worker.take_result() {
                break result;
            }
            assert!(Instant::now() < deadline, "worker did not return a result");
            std::thread::sleep(Duration::from_millis(1));
        };
        assert_eq!(result, 3);
        assert!(!worker.is_busy());
    }
}
