//! A slow question answered on a thread: reading an image's header, listing a
//! folder. The window asks with `spawn` and looks again on later frames.

use std::sync::mpsc::{channel, Receiver, TryRecvError};

pub struct Task<T> {
    rx: Receiver<T>,
}

impl<T: Send + 'static> Task<T> {
    pub fn spawn(f: impl FnOnce() -> T + Send + 'static) -> Self {
        let (tx, rx) = channel();
        // A panic in `f` drops the sender, which `poll` reports below.
        std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        Task { rx }
    }

    /// `None` while it runs. `Err` when the thread ended without an answer.
    pub fn poll(&self) -> Option<Result<T, String>> {
        match self.rx.try_recv() {
            Ok(v) => Some(Ok(v)),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(Err("the task ended without an answer".into())),
        }
    }
}
