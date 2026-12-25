//! Bridge between the immediate-mode UI and the tokio runtime.
//!
//! UI code never blocks: it calls [`spawn`] to run a future on the shared
//! runtime and keeps the returned [`Task`], polling it every frame. When the
//! future completes the UI is asked to repaint.

use std::future::Future;
use std::sync::OnceLock;

use tokio::sync::oneshot;

static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();

pub fn init() {
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .thread_name("sqlvanta-worker")
            // The futures of the SQL Server driver do not fit in the default 2 MB of an unoptimised build.
            .thread_stack_size(8 << 20)
            .enable_all()
            .build()
            .expect("failed to start the async runtime")
    });
}

pub fn handle() -> tokio::runtime::Handle {
    init();
    RUNTIME.get().expect("runtime").handle().clone()
}

/// A value being computed in the background.
pub struct Task<T> {
    rx: Option<oneshot::Receiver<T>>,
    value: Option<T>,
}

impl<T> Default for Task<T> {
    fn default() -> Self {
        Self { rx: None, value: None }
    }
}

impl<T: Send + 'static> Task<T> {
    /// Check for completion. Returns true when a value is available.
    pub fn poll(&mut self) -> bool {
        if let Some(rx) = &mut self.rx {
            match rx.try_recv() {
                Ok(v) => {
                    self.value = Some(v);
                    self.rx = None;
                }
                Err(oneshot::error::TryRecvError::Empty) => {}
                Err(oneshot::error::TryRecvError::Closed) => self.rx = None,
            }
        }
        self.value.is_some()
    }

    pub fn is_running(&self) -> bool {
        self.rx.is_some()
    }

    /// Still working; collects a finished value, to be taken later.
    pub fn working(&mut self) -> bool {
        !self.poll() && self.is_running()
    }

    /// Take the finished value, if any.
    pub fn take(&mut self) -> Option<T> {
        self.poll();
        self.value.take()
    }

    pub fn idle() -> Self {
        Self::default()
    }
}

/// Run `fut` on the runtime and request a repaint of `ctx` when it is done.
pub fn spawn<F>(ctx: &egui::Context, fut: F) -> Task<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    let (tx, rx) = oneshot::channel();
    let ctx = ctx.clone();
    handle().spawn(async move {
        let v = fut.await;
        let _ = tx.send(v);
        ctx.request_repaint();
    });
    Task { rx: Some(rx), value: None }
}

/// Fire and forget.
pub fn detach<F>(fut: F)
where
    F: Future<Output = ()> + Send + 'static,
{
    handle().spawn(fut);
}
