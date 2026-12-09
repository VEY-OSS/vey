/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::num::NonZeroUsize;
use std::sync::Mutex;

const DEFAULT_MAX_THREADS: usize = 4;
const DEFAULT_THREAD_NAME_PREFIX: &str = "openssl-async";

/// Configuration for the internal pinned-thread pool used when OpenSSL
/// `ASYNC_JOB` operations (external private keys or hardware async engines such
/// as QAT) are driven from a multi-threaded Tokio runtime.
///
/// On a `current_thread` Tokio runtime (and on BoringSSL / AWS-LC where no
/// `ASYNC_JOB` fiber is used), handshakes run inline on the caller's thread
/// without initializing or touching this pool.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AsyncJobPoolConfig {
    thread_number: NonZeroUsize,
    thread_name_prefix: String,
    thread_stack_size: Option<usize>,
    async_job_max_size: usize,
    async_job_init_size: usize,
}

impl Default for AsyncJobPoolConfig {
    fn default() -> Self {
        Self::new()
    }
}

impl AsyncJobPoolConfig {
    pub fn new() -> Self {
        let default_threads = std::thread::available_parallelism()
            .map(|n| n.get().min(DEFAULT_MAX_THREADS))
            .unwrap_or(1);
        AsyncJobPoolConfig {
            thread_number: NonZeroUsize::new(default_threads).unwrap_or(NonZeroUsize::MIN),
            thread_name_prefix: DEFAULT_THREAD_NAME_PREFIX.to_string(),
            thread_stack_size: None,
            async_job_max_size: 0,
            async_job_init_size: 0,
        }
    }

    pub fn thread_number(&self) -> NonZeroUsize {
        self.thread_number
    }

    pub fn set_thread_number(&mut self, num: NonZeroUsize) {
        self.thread_number = num;
    }

    pub fn thread_name_prefix(&self) -> &str {
        &self.thread_name_prefix
    }

    pub fn set_thread_name_prefix(&mut self, prefix: impl Into<String>) {
        self.thread_name_prefix = prefix.into();
    }

    pub fn thread_stack_size(&self) -> Option<usize> {
        self.thread_stack_size
    }

    pub fn set_thread_stack_size(&mut self, size: usize) {
        self.thread_stack_size = Some(size);
    }

    pub fn async_job_max_size(&self) -> usize {
        self.async_job_max_size
    }

    pub fn set_async_job_max_size(&mut self, size: usize) {
        self.async_job_max_size = size;
    }

    pub fn async_job_init_size(&self) -> usize {
        self.async_job_init_size
    }

    pub fn set_async_job_init_size(&mut self, size: usize) {
        self.async_job_init_size = size;
    }
}

struct ConfigState {
    config: Option<AsyncJobPoolConfig>,
    initialized: bool,
}

static CONFIG_STATE: Mutex<ConfigState> = Mutex::new(ConfigState {
    config: None,
    initialized: false,
});

/// Configure the global OpenSSL async-job worker pool before it is lazily
/// initialized.
///
/// Returns `Err(config)` if the pool has already been started.
pub fn set_async_job_pool_config(config: AsyncJobPoolConfig) -> Result<(), AsyncJobPoolConfig> {
    let mut state = CONFIG_STATE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if state.initialized {
        return Err(config);
    }
    state.config = Some(config);
    Ok(())
}

/// Return the active (or pending) configuration for the OpenSSL async-job
/// worker pool.
pub fn async_job_pool_config() -> AsyncJobPoolConfig {
    let state = CONFIG_STATE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    state.config.clone().unwrap_or_default()
}

/// Return whether the global OpenSSL async-job worker pool has been started.
pub fn is_async_job_pool_initialized() -> bool {
    let state = CONFIG_STATE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    state.initialized
}

#[cfg(not(any(libressl, boringssl, awslc)))]
mod imp {
    #[cfg(not(feature = "async-job"))]
    use std::collections::VecDeque;
    #[cfg(feature = "async-job")]
    use std::future::Future;
    use std::panic::{self, AssertUnwindSafe};
    #[cfg(feature = "async-job")]
    use std::pin::Pin;
    #[cfg(not(feature = "async-job"))]
    use std::sync::Condvar;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, OnceLock, mpsc};
    use std::thread::{self, JoinHandle, Thread, ThreadId};

    use openssl::ssl::{SslMode, SslRef};
    use tokio::runtime::{Handle, RuntimeFlavor};
    #[cfg(feature = "async-job")]
    use tokio::sync::mpsc as tokio_mpsc;

    use super::{AsyncJobPoolConfig, CONFIG_STATE};
    use crate::ffi;

    struct Completion<R> {
        done: AtomicBool,
        caller: Thread,
        result: Mutex<Option<thread::Result<R>>>,
    }

    impl<R> Completion<R> {
        fn new(caller: Thread) -> Self {
            Completion {
                done: AtomicBool::new(false),
                caller,
                result: Mutex::new(None),
            }
        }
    }

    struct TaskPayload<F, R> {
        f: Option<F>,
        caller_handle: Option<Handle>,
        completion: Arc<Completion<R>>,
    }

    struct SyncTask {
        run: unsafe fn(*mut ()),
        data: *mut (),
    }

    // SAFETY: `SyncTask` transfers ownership of `F: Send` and `Handle` to the
    // pinned worker thread while the caller thread blocks until `done` is set.
    unsafe impl Send for SyncTask {}

    impl SyncTask {
        fn execute(self) {
            // SAFETY: `data` points to the caller's live `TaskPayload<F, R>`
            // which remains valid until `completion.done` becomes true.
            unsafe { (self.run)(self.data) };
        }
    }

    unsafe fn run_task<F, R>(data: *mut ())
    where
        F: FnOnce() -> R + Send,
        R: Send,
    {
        // Extract everything from the caller's stack frame before running `f`
        // so we never touch `data` again after this block.
        let (f, caller_handle, completion) = {
            let payload = unsafe { &mut *data.cast::<TaskPayload<F, R>>() };
            (
                payload.f.take().expect("sync task executed twice"),
                payload.caller_handle.take(),
                payload.completion.clone(),
            )
        };

        let result = panic::catch_unwind(AssertUnwindSafe(|| {
            let _guard = caller_handle.as_ref().map(Handle::enter);
            f()
        }));

        {
            let mut slot = completion
                .result
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *slot = Some(result);
        }
        completion.done.store(true, Ordering::Release);
        completion.caller.unpark();
    }

    #[cfg(not(feature = "async-job"))]
    struct WorkerQueue {
        tasks: Mutex<(VecDeque<SyncTask>, bool)>,
        condvar: Condvar,
    }

    #[cfg(not(feature = "async-job"))]
    impl WorkerQueue {
        fn new() -> Self {
            WorkerQueue {
                tasks: Mutex::new((VecDeque::new(), false)),
                condvar: Condvar::new(),
            }
        }

        fn push(&self, task: SyncTask) -> bool {
            let mut guard = self
                .tasks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if guard.1 {
                return false;
            }
            guard.0.push_back(task);
            drop(guard);
            self.condvar.notify_one();
            true
        }

        fn close(&self) {
            let mut guard = self
                .tasks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.1 = true;
            drop(guard);
            self.condvar.notify_all();
        }
    }

    #[cfg(feature = "async-job")]
    enum WorkerMsg {
        Sync(SyncTask),
        Drain(Pin<Box<dyn Future<Output = ()> + Send>>),
    }

    struct Worker {
        thread_id: ThreadId,
        #[cfg(not(feature = "async-job"))]
        queue: Arc<WorkerQueue>,
        #[cfg(feature = "async-job")]
        sender: Mutex<Option<tokio_mpsc::UnboundedSender<WorkerMsg>>>,
        join_handle: Mutex<Option<JoinHandle<()>>>,
    }

    impl Worker {
        fn spawn(index: usize, config: &AsyncJobPoolConfig) -> Arc<Self> {
            let mut builder =
                thread::Builder::new().name(format!("{}#{index}", config.thread_name_prefix));
            if let Some(stack_size) = config.thread_stack_size {
                builder = builder.stack_size(stack_size);
            }

            let max_size = config.async_job_max_size;
            let init_size = config.async_job_init_size;
            let (ready_tx, ready_rx) = mpsc::sync_channel::<ThreadId>(1);

            #[cfg(not(feature = "async-job"))]
            {
                let queue = Arc::new(WorkerQueue::new());
                let worker_queue = queue.clone();
                let join_handle = builder
                    .spawn(move || {
                        init_openssl_async_thread(max_size, init_size);
                        let _ = ready_tx.send(thread::current().id());

                        loop {
                            let task = {
                                let mut guard = worker_queue
                                    .tasks
                                    .lock()
                                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                                loop {
                                    if let Some(task) = guard.0.pop_front() {
                                        break Some(task);
                                    }
                                    if guard.1 {
                                        break None;
                                    }
                                    guard = worker_queue
                                        .condvar
                                        .wait(guard)
                                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                                }
                            };
                            match task {
                                Some(task) => task.execute(),
                                None => break,
                            }
                        }

                        cleanup_openssl_async_thread();
                    })
                    .expect("failed to spawn openssl async worker thread");

                let thread_id = ready_rx
                    .recv()
                    .expect("openssl async worker thread exited during startup");

                Arc::new(Worker {
                    thread_id,
                    queue,
                    join_handle: Mutex::new(Some(join_handle)),
                })
            }

            #[cfg(feature = "async-job")]
            {
                let (tx, mut rx) = tokio_mpsc::unbounded_channel::<WorkerMsg>();
                let join_handle = builder
                    .spawn(move || {
                        init_openssl_async_thread(max_size, init_size);

                        let rt = tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()
                            .expect("failed to build openssl async worker runtime");
                        let local = tokio::task::LocalSet::new();

                        let _ = ready_tx.send(thread::current().id());

                        rt.block_on(local.run_until(async move {
                            while let Some(msg) = rx.recv().await {
                                handle_worker_msg(msg);
                                while let Ok(msg) = rx.try_recv() {
                                    handle_worker_msg(msg);
                                }
                            }
                        }));
                        // Drive any remaining in-flight hardware drain tasks to completion
                        // before tearing down this thread's OpenSSL ASYNC_JOB pool.
                        rt.block_on(local);

                        cleanup_openssl_async_thread();
                    })
                    .expect("failed to spawn openssl async worker thread");

                let thread_id = ready_rx
                    .recv()
                    .expect("openssl async worker thread exited during startup");

                Arc::new(Worker {
                    thread_id,
                    sender: Mutex::new(Some(tx)),
                    join_handle: Mutex::new(Some(join_handle)),
                })
            }
        }

        fn run<F, R>(&self, f: F) -> R
        where
            F: FnOnce() -> R + Send,
            R: Send,
        {
            if thread::current().id() == self.thread_id {
                return f();
            }

            let completion = Arc::new(Completion::<R>::new(thread::current()));
            let mut payload = TaskPayload {
                f: Some(f),
                caller_handle: Handle::try_current().ok(),
                completion: completion.clone(),
            };
            let task = SyncTask {
                run: run_task::<F, R>,
                data: (&mut payload as *mut TaskPayload<F, R>).cast(),
            };

            #[cfg(not(feature = "async-job"))]
            let sent = self.queue.push(task);
            #[cfg(feature = "async-job")]
            let sent = {
                let guard = self
                    .sender
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                guard
                    .as_ref()
                    .is_some_and(|tx| tx.send(WorkerMsg::Sync(task)).is_ok())
            };

            if !sent {
                // Worker pool is shutting down; run inline as a last resort.
                let f = payload.f.take().expect("task closure missing");
                return f();
            }

            while !completion.done.load(Ordering::Acquire) {
                thread::park();
            }

            let result = completion
                .result
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take()
                .expect("worker finished without storing result");
            match result {
                Ok(v) => v,
                Err(panic_payload) => panic::resume_unwind(panic_payload),
            }
        }

        #[cfg(feature = "async-job")]
        fn spawn_drain<Fut>(&self, fut: Fut) -> bool
        where
            Fut: Future<Output = ()> + Send + 'static,
        {
            let guard = self
                .sender
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard
                .as_ref()
                .is_some_and(|tx| tx.send(WorkerMsg::Drain(Box::pin(fut))).is_ok())
        }

        fn shutdown(&self) {
            #[cfg(not(feature = "async-job"))]
            self.queue.close();
            #[cfg(feature = "async-job")]
            {
                let mut guard = self
                    .sender
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                guard.take();
            }

            if let Some(handle) = self
                .join_handle
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take()
            {
                let _ = handle.join();
            }
        }
    }

    #[cfg(feature = "async-job")]
    fn handle_worker_msg(msg: WorkerMsg) {
        match msg {
            WorkerMsg::Sync(task) => task.execute(),
            WorkerMsg::Drain(fut) => {
                tokio::task::spawn_local(fut);
            }
        }
    }

    fn init_openssl_async_thread(max_size: usize, init_size: usize) {
        unsafe {
            let _ = ffi::ASYNC_init_thread(max_size, init_size);
        }
    }

    fn cleanup_openssl_async_thread() {
        unsafe {
            ffi::ASYNC_cleanup_thread();
        }
    }

    pub(crate) struct AsyncJobPool {
        workers: Vec<Arc<Worker>>,
        next: AtomicUsize,
    }

    impl AsyncJobPool {
        pub(crate) fn new(config: &AsyncJobPoolConfig) -> Self {
            let count = config.thread_number.get();
            let mut workers = Vec::with_capacity(count);
            for i in 0..count {
                workers.push(Worker::spawn(i, config));
            }
            AsyncJobPool {
                workers,
                next: AtomicUsize::new(0),
            }
        }

        pub(crate) fn acquire(&self) -> AsyncWorkerHandle {
            let idx = self.next.fetch_add(1, Ordering::Relaxed) % self.workers.len();
            AsyncWorkerHandle {
                worker: self.workers[idx].clone(),
            }
        }

        #[cfg(test)]
        pub(crate) fn worker_count(&self) -> usize {
            self.workers.len()
        }
    }

    impl Drop for AsyncJobPool {
        fn drop(&mut self) {
            for worker in &self.workers {
                worker.shutdown();
            }
        }
    }

    static GLOBAL_POOL: OnceLock<AsyncJobPool> = OnceLock::new();

    fn global_pool() -> &'static AsyncJobPool {
        if let Some(pool) = GLOBAL_POOL.get() {
            return pool;
        }

        let mut state = CONFIG_STATE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let config = state.config.clone().unwrap_or_default();
        let pool = GLOBAL_POOL.get_or_init(|| AsyncJobPool::new(&config));
        state.initialized = true;
        pool
    }

    #[derive(Clone)]
    pub(crate) struct AsyncWorkerHandle {
        worker: Arc<Worker>,
    }

    impl AsyncWorkerHandle {
        pub(crate) fn is_current_thread_runtime() -> bool {
            Handle::try_current().is_ok_and(|h| h.runtime_flavor() == RuntimeFlavor::CurrentThread)
        }

        pub(crate) fn for_ssl(ssl: &SslRef) -> Option<Self> {
            let is_async = (ssl.mode() & SslMode::ASYNC) == SslMode::ASYNC;
            if is_async && !Self::is_current_thread_runtime() {
                Some(global_pool().acquire())
            } else {
                None
            }
        }

        #[cfg(feature = "async-job")]
        pub(crate) fn for_current_runtime() -> Option<Self> {
            if !Self::is_current_thread_runtime() {
                Some(global_pool().acquire())
            } else {
                None
            }
        }

        #[inline]
        pub(crate) fn run<F, R>(&self, f: F) -> R
        where
            F: FnOnce() -> R + Send,
            R: Send,
        {
            self.worker.run(f)
        }

        #[cfg(feature = "async-job")]
        pub(crate) fn spawn_drain<Fut>(&self, fut: Fut) -> bool
        where
            Fut: Future<Output = ()> + Send + 'static,
        {
            self.worker.spawn_drain(fut)
        }

        #[cfg(test)]
        pub(crate) fn thread_id(&self) -> ThreadId {
            self.worker.thread_id
        }
    }

    #[cfg(test)]
    mod tests {
        use std::collections::HashSet;
        use std::num::NonZeroUsize;

        use super::*;

        #[test]
        fn pool_respects_configured_thread_count_and_prefix() {
            let mut cfg = AsyncJobPoolConfig::new();
            cfg.set_thread_number(NonZeroUsize::new(2).unwrap());
            cfg.set_thread_name_prefix("test-ossl-async");

            let pool = AsyncJobPool::new(&cfg);
            assert_eq!(pool.worker_count(), 2);

            let mut tids = HashSet::new();
            let mut names = HashSet::new();
            for _ in 0..8 {
                let handle = pool.acquire();
                let (tid, name) = handle.run(|| {
                    (
                        thread::current().id(),
                        thread::current().name().unwrap_or_default().to_string(),
                    )
                });
                assert_eq!(tid, handle.thread_id());
                assert!(
                    name.starts_with("test-ossl-async#"),
                    "unexpected worker thread name: {name}"
                );
                tids.insert(tid);
                names.insert(name);
            }
            assert_eq!(tids.len(), 2);
            assert_eq!(names.len(), 2);
        }

        #[test]
        fn worker_reentrant_run_does_not_deadlock() {
            let mut cfg = AsyncJobPoolConfig::new();
            cfg.set_thread_number(NonZeroUsize::new(1).unwrap());
            let pool = AsyncJobPool::new(&cfg);
            let h = pool.acquire();
            let h2 = h.clone();
            let v = h.run(|| h2.run(|| 42));
            assert_eq!(v, 42);
        }
    }
}

#[cfg(not(any(libressl, boringssl, awslc)))]
pub(crate) use imp::AsyncWorkerHandle;
