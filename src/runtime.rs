use std::{
    future::Future,
    pin::Pin,
    sync::OnceLock,
    task::{Context, Poll},
};

use tokio::{
    runtime::{Builder, Runtime},
    task::JoinHandle,
};

static RUNTIME: OnceLock<Runtime> = OnceLock::new();

pub fn init() -> std::io::Result<()> {
    let runtime = Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("resonance-io")
        .enable_all()
        .build()?;
    RUNTIME.get_or_init(|| runtime);
    Ok(())
}

fn runtime() -> &'static Runtime {
    RUNTIME.get_or_init(|| {
        Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("the tokio runtime starts")
    })
}

#[derive(Debug, thiserror::Error)]
#[error("background task stopped")]
pub struct IoStopped;

pub struct Io<T>(JoinHandle<T>);

impl<T> Future for Io<T> {
    type Output = Result<T, IoStopped>;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.0).poll(cx).map_err(|_| IoStopped)
    }
}

impl<T> Drop for Io<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub fn io<T: Send + 'static>(future: impl Future<Output = T> + Send + 'static) -> Io<T> {
    Io(runtime().spawn(future))
}

pub fn detach(future: impl Future<Output = ()> + Send + 'static) {
    runtime().spawn(future);
}
