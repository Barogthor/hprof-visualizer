//! Background task spawning for object-expansion and collection-page work.
//!
//! Production runs jobs on a bounded pool ([`ThreadPoolSpawner`], four
//! workers); tests run them deterministically via [`ManualSpawner`]. A [`Job`]
//! is a type-erased closure that owns its own result channel, so [`TaskSpawner`]
//! is agnostic to the result type and stays object-safe. Dropping a
//! [`JobHandle`] cancels its job: a not-yet-started job is skipped, a running
//! job completes and its result is discarded (its receiver is already gone).

use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;

/// Number of production pool workers. Batch jobs run on at most
/// `EXPANSION_WORKERS - 1`, reserving one worker for interactive work.
pub const EXPANSION_WORKERS: usize = 4;

/// Scheduling tier of a spawned job.
///
/// `Interactive` jobs (cursor expansion, a page requested by navigation) are
/// served before `Batch` jobs (the progressive `BatchExpand` fan-out) and are
/// never blocked by the batch concurrency cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobPriority {
    Interactive,
    Batch,
}

/// A unit of background work: a closure that owns its result channel and
/// performs the send itself.
pub type Job = Box<dyn FnOnce() + Send + 'static>;

/// A queued job plus its shared cancel flag and tier.
struct QueuedJob {
    run: Job,
    cancelled: Arc<AtomicBool>,
    priority: JobPriority,
}

/// Handle to a spawned job. Dropping it, or calling [`JobHandle::cancel`],
/// requests cancellation.
pub struct JobHandle {
    cancelled: Arc<AtomicBool>,
}

impl JobHandle {
    /// Requests cancellation of the job.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    /// Returns whether cancellation has been requested.
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    /// A standalone handle not tied to any spawner, for hand-built pending
    /// entries in tests. Never cancelled unless explicitly dropped/cancelled.
    #[cfg(test)]
    pub(crate) fn detached() -> JobHandle {
        JobHandle {
            cancelled: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl Drop for JobHandle {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }
}

/// Spawns background jobs. Implemented by the production pool and the test
/// double.
pub trait TaskSpawner: Send + Sync {
    /// Submits `job` at `priority` and returns a handle controlling its
    /// cancellation.
    fn spawn(&self, job: Job, priority: JobPriority) -> JobHandle;
}

/// Two-level job queue with a batch concurrency cap. Pure state, no threads —
/// the admission policy is unit-tested here directly.
struct PoolQueue {
    interactive: VecDeque<QueuedJob>,
    batch: VecDeque<QueuedJob>,
    batch_running: usize,
}

impl PoolQueue {
    fn new() -> Self {
        PoolQueue {
            interactive: VecDeque::new(),
            batch: VecDeque::new(),
            batch_running: 0,
        }
    }

    fn push(&mut self, job: QueuedJob) {
        match job.priority {
            JobPriority::Interactive => self.interactive.push_back(job),
            JobPriority::Batch => self.batch.push_back(job),
        }
    }

    /// Returns the next job a free worker may run: an interactive job if any,
    /// otherwise a batch job only while fewer than `cap` batch jobs run.
    /// Increments `batch_running` when it hands out a batch job. Returns `None`
    /// when nothing is currently runnable (queue empty, or only batch jobs
    /// while at the cap).
    fn take_next(&mut self, cap: usize) -> Option<QueuedJob> {
        if let Some(job) = self.interactive.pop_front() {
            return Some(job);
        }
        if self.batch_running < cap
            && let Some(job) = self.batch.pop_front()
        {
            self.batch_running += 1;
            return Some(job);
        }
        None
    }

    /// Records that a batch job finished, freeing a batch slot.
    fn finish_batch(&mut self) {
        self.batch_running -= 1;
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.interactive.len() + self.batch.len()
    }
}

/// Test double: jobs are queued, then run inline one at a time on
/// [`ManualSpawner::release_next`], interactive before batch. Cancelled jobs
/// are consumed without running. No threads, no timing — deterministic.
/// Test-only: never constructed by production code (`App::new` always builds
/// a [`ThreadPoolSpawner`]); only `App::with_spawner` in unit tests uses it.
#[cfg(test)]
pub struct ManualSpawner {
    queue: Mutex<PoolQueue>,
}

#[cfg(test)]
impl ManualSpawner {
    /// Creates an empty manual spawner.
    pub fn new() -> Self {
        ManualSpawner {
            queue: Mutex::new(PoolQueue::new()),
        }
    }

    /// Runs the next queued job (interactive first). A cancelled job is
    /// dropped without running. Returns `true` if a job was consumed, `false`
    /// if the queue was empty.
    pub fn release_next(&self) -> bool {
        // Cap `usize::MAX`: the manual spawner runs jobs one at a time, so the
        // batch concurrency cap never binds — only the ordering matters.
        let job = self.queue.lock().unwrap().take_next(usize::MAX);
        match job {
            Some(job) => {
                if !job.cancelled.load(Ordering::SeqCst) {
                    (job.run)();
                }
                true
            }
            None => false,
        }
    }

    /// Runs every queued job in priority order.
    pub fn release_all(&self) {
        while self.release_next() {}
    }

    /// Number of jobs currently queued.
    pub fn queued_len(&self) -> usize {
        self.queue.lock().unwrap().len()
    }
}

#[cfg(test)]
impl Default for ManualSpawner {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
impl TaskSpawner for ManualSpawner {
    fn spawn(&self, job: Job, priority: JobPriority) -> JobHandle {
        let cancelled = Arc::new(AtomicBool::new(false));
        self.queue.lock().unwrap().push(QueuedJob {
            run: job,
            cancelled: Arc::clone(&cancelled),
            priority,
        });
        JobHandle { cancelled }
    }
}

/// Shared state between the pool's workers.
struct PoolShared {
    queue: Mutex<PoolQueue>,
    signal: Condvar,
    shutdown: AtomicBool,
}

/// Production spawner: [`EXPANSION_WORKERS`] long-lived worker threads pulling
/// from a shared two-level queue. Batch jobs run on at most
/// `EXPANSION_WORKERS - 1` workers, reserving one for interactive work.
pub struct ThreadPoolSpawner {
    shared: Arc<PoolShared>,
    workers: Vec<JoinHandle<()>>,
}

impl ThreadPoolSpawner {
    /// Starts the worker pool.
    pub fn new() -> Self {
        let shared = Arc::new(PoolShared {
            queue: Mutex::new(PoolQueue::new()),
            signal: Condvar::new(),
            shutdown: AtomicBool::new(false),
        });
        let workers = (0..EXPANSION_WORKERS)
            .map(|_| {
                let shared = Arc::clone(&shared);
                std::thread::spawn(move || worker_loop(&shared))
            })
            .collect();
        ThreadPoolSpawner { shared, workers }
    }
}

/// Pulls and runs jobs until shutdown. Blocks on the condvar while nothing is
/// runnable (queue empty, or only batch jobs while at the cap).
fn worker_loop(shared: &PoolShared) {
    loop {
        let job = {
            let mut queue = shared.queue.lock().unwrap();
            loop {
                if shared.shutdown.load(Ordering::SeqCst) {
                    return;
                }
                if let Some(job) = queue.take_next(EXPANSION_WORKERS - 1) {
                    break job;
                }
                queue = shared.signal.wait(queue).unwrap();
            }
        };
        let is_batch = job.priority == JobPriority::Batch;
        if !job.cancelled.load(Ordering::SeqCst) {
            // A panicking engine call (a pathological dump reaching
            // `expand_object`/`get_page`) must cost this job, not this worker:
            // the pool is fixed-size and never rebuilt, so an escaping panic
            // would shrink capacity for the rest of the session — and skip the
            // `finish_batch` below, shrinking the batch cap on top. The user
            // still learns of the failure through the existing path: the job's
            // result channel is dropped with the closure, so the poll reads
            // `Disconnected` and marks the node failed.
            if catch_unwind(AssertUnwindSafe(job.run)).is_err() {
                dbg_log!("worker: job panicked; worker retained, result channel dropped");
            }
        }
        if is_batch {
            let mut queue = shared.queue.lock().unwrap();
            queue.finish_batch();
            // A freed batch slot may admit a withheld batch job.
            shared.signal.notify_all();
        }
    }
}

impl Default for ThreadPoolSpawner {
    fn default() -> Self {
        Self::new()
    }
}

impl TaskSpawner for ThreadPoolSpawner {
    fn spawn(&self, job: Job, priority: JobPriority) -> JobHandle {
        let cancelled = Arc::new(AtomicBool::new(false));
        {
            let mut queue = self.shared.queue.lock().unwrap();
            queue.push(QueuedJob {
                run: job,
                cancelled: Arc::clone(&cancelled),
                priority,
            });
        }
        self.shared.signal.notify_one();
        JobHandle { cancelled }
    }
}

impl Drop for ThreadPoolSpawner {
    fn drop(&mut self) {
        self.shared.shutdown.store(true, Ordering::SeqCst);
        self.shared.signal.notify_all();
        // Workers are detached: a worker mid-job (e.g. a slow engine call at
        // process exit) must not block Drop. Idle workers wake and exit via
        // the shutdown flag.
        self.workers.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(priority: JobPriority) -> QueuedJob {
        QueuedJob {
            run: Box::new(|| {}),
            cancelled: Arc::new(AtomicBool::new(false)),
            priority,
        }
    }

    #[test]
    fn take_next_serves_interactive_before_batch() {
        let mut q = PoolQueue::new();
        q.push(job(JobPriority::Batch));
        q.push(job(JobPriority::Interactive));
        assert_eq!(q.take_next(3).unwrap().priority, JobPriority::Interactive);
        assert_eq!(q.take_next(3).unwrap().priority, JobPriority::Batch);
    }

    #[test]
    fn take_next_withholds_batch_at_cap_but_still_serves_interactive() {
        let mut q = PoolQueue::new();
        for _ in 0..5 {
            q.push(job(JobPriority::Batch));
        }
        // Cap = 3: three batch jobs are handed out, then batch is withheld.
        assert!(q.take_next(3).is_some());
        assert!(q.take_next(3).is_some());
        assert!(q.take_next(3).is_some());
        assert!(q.take_next(3).is_none(), "4th batch withheld at cap");
        // An interactive job jumps ahead even while batch is at the cap.
        q.push(job(JobPriority::Interactive));
        assert_eq!(q.take_next(3).unwrap().priority, JobPriority::Interactive);
        assert!(q.take_next(3).is_none(), "batch still withheld");
        // Freeing a batch slot re-admits a batch job.
        q.finish_batch();
        assert_eq!(q.take_next(3).unwrap().priority, JobPriority::Batch);
    }

    #[test]
    fn take_next_none_on_empty() {
        let mut q = PoolQueue::new();
        assert!(q.take_next(3).is_none());
    }

    #[test]
    fn manual_spawner_release_next_runs_queued_job_and_reports_progress() {
        let spawner = ManualSpawner::new();
        let ran = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&ran);
        let _h = spawner.spawn(
            Box::new(move || flag.store(true, Ordering::SeqCst)),
            JobPriority::Interactive,
        );
        assert_eq!(spawner.queued_len(), 1);
        assert!(
            !ran.load(Ordering::SeqCst),
            "job must not run until released"
        );
        assert!(spawner.release_next(), "release_next runs one job");
        assert!(ran.load(Ordering::SeqCst), "job ran after release");
        assert!(!spawner.release_next(), "queue drained");
    }

    #[test]
    fn manual_spawner_releases_interactive_before_batch() {
        let spawner = ManualSpawner::new();
        let order = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let o1 = Arc::clone(&order);
        let o2 = Arc::clone(&order);
        let _b = spawner.spawn(
            Box::new(move || o1.lock().unwrap().push("batch")),
            JobPriority::Batch,
        );
        let _i = spawner.spawn(
            Box::new(move || o2.lock().unwrap().push("interactive")),
            JobPriority::Interactive,
        );
        spawner.release_all();
        assert_eq!(*order.lock().unwrap(), vec!["interactive", "batch"]);
    }

    #[test]
    fn manual_spawner_skips_a_cancelled_job() {
        let spawner = ManualSpawner::new();
        let ran = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&ran);
        let handle = spawner.spawn(
            Box::new(move || flag.store(true, Ordering::SeqCst)),
            JobPriority::Batch,
        );
        handle.cancel();
        assert!(
            spawner.release_next(),
            "a queued job is consumed even if cancelled"
        );
        assert!(!ran.load(Ordering::SeqCst), "cancelled job must not run");
    }

    #[test]
    fn thread_pool_runs_a_submitted_job_and_delivers_its_result() {
        use std::sync::mpsc;
        use std::time::Duration;
        let spawner = ThreadPoolSpawner::new();
        let (tx, rx) = mpsc::channel();
        let _h = spawner.spawn(
            Box::new(move || {
                let _ = tx.send(7u32);
            }),
            JobPriority::Interactive,
        );
        // Blocks until a worker runs the job — deterministic, no polling.
        let got = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("pool must run the job within the failure bound");
        assert_eq!(got, 7);
    }

    /// A panicking engine call must not cost the pool a worker. The pool is
    /// fixed-size and never rebuilt, so an unguarded panic would shrink capacity
    /// permanently — and, for a batch job, leak its `batch_running` slot, which
    /// shrinks the batch cap on top. Eight panicking batch jobs (twice the pool,
    /// more than twice the batch cap) exercise both damages: if either happened,
    /// the ninth job would never run.
    #[test]
    fn thread_pool_survives_panicking_jobs_without_leaking_batch_slots() {
        use std::sync::mpsc;
        use std::time::Duration;
        let spawner = ThreadPoolSpawner::new();
        // Silence the default hook: these panics are the fixture, not a failure.
        let previous_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let panickers: Vec<JobHandle> = (0..8)
            .map(|_| {
                spawner.spawn(
                    Box::new(|| panic!("engine blew up on a pathological dump")),
                    JobPriority::Batch,
                )
            })
            .collect();

        let (tx, rx) = mpsc::channel();
        let _survivor = spawner.spawn(
            Box::new(move || {
                let _ = tx.send(7u32);
            }),
            JobPriority::Batch,
        );
        let got = rx.recv_timeout(Duration::from_secs(5));
        std::panic::set_hook(previous_hook);
        drop(panickers);

        assert_eq!(
            got,
            Ok(7),
            "a job submitted after eight panics must still run: the workers \
             survive the panics and the batch slots are freed"
        );
    }

    #[test]
    fn thread_pool_skips_a_job_cancelled_before_it_starts() {
        use std::sync::mpsc;
        use std::time::Duration;
        let spawner = ThreadPoolSpawner::new();
        // Occupy all workers with jobs that block until released, so the
        // target job cannot start before we cancel it.
        let (gate_tx, gate_rx) = mpsc::channel::<()>();
        let gate_rx = Arc::new(Mutex::new(gate_rx));
        let (started_tx, started_rx) = mpsc::channel();
        let mut occupiers = Vec::new();
        for _ in 0..EXPANSION_WORKERS {
            let g = Arc::clone(&gate_rx);
            let s = started_tx.clone();
            occupiers.push(spawner.spawn(
                Box::new(move || {
                    let _ = s.send(());
                    let _ = g.lock().unwrap().recv(); // block until gated
                }),
                JobPriority::Interactive,
            ));
        }
        for _ in 0..EXPANSION_WORKERS {
            started_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("all workers must pick up an occupier");
        }
        // Submit the target and cancel it before any worker is free.
        let (done_tx, done_rx) = mpsc::channel();
        let target = spawner.spawn(
            Box::new(move || {
                let _ = done_tx.send(());
            }),
            JobPriority::Interactive,
        );
        target.cancel();
        // Release the occupiers; a worker becomes free and must skip the
        // cancelled target.
        for _ in 0..EXPANSION_WORKERS {
            let _ = gate_tx.send(());
        }
        drop(occupiers);
        // The target's result must never arrive: the pool drops the cancelled
        // closure (and with it `done_tx`), so the channel disconnects.
        // `Disconnected` is the proof of the skip; a `Timeout` would mean a
        // stuck pool and fails the assertion readably.
        assert_eq!(
            done_rx.recv_timeout(Duration::from_secs(5)),
            Err(mpsc::RecvTimeoutError::Disconnected),
            "cancelled job must not run"
        );
    }
}
