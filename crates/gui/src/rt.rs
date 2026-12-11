//! What the shared connection code asks of the async runtime that differs between the desktop and
//! a browser tab: pausing and giving up on a wait.
//!
//! The desktop passes it to tokio unchanged. tokio's timer does not run in a browser (its time
//! source panics on wasm32-unknown-unknown), so there it is built on the page's `setTimeout`.

#[cfg(not(target_arch = "wasm32"))]
pub use tokio::time::timeout;

/// Only the browser connection loop pauses, and its tests run on the desktop.
#[cfg(test)]
pub use tokio::time::sleep;

#[cfg(target_arch = "wasm32")]
pub use browser::{sleep, timeout};

#[cfg(target_arch = "wasm32")]
mod browser {
    use std::future::Future;
    use std::pin::pin;
    use std::task::Poll;
    use std::time::Duration;

    use wasm_bindgen::JsCast;
    use wasm_bindgen::prelude::Closure;

    /// `duration` passed before the awaited future finished.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
    #[error("deadline has elapsed")]
    pub struct Elapsed;

    /// Completes after `duration`. A zero duration is complete at once, as in tokio.
    pub async fn sleep(duration: Duration) {
        if duration.is_zero() {
            return;
        }
        let Some(window) = web_sys::window() else {
            // No page to ask for a timer (a worker without a window): the wait cannot be made.
            tracing::warn!("sleep: no window to set a timer on");
            return;
        };
        let (fire, fired) = tokio::sync::oneshot::channel::<()>();
        let callback = Closure::once_into_js(move || {
            let _ = fire.send(());
        });
        let millis = i32::try_from(duration.as_millis()).unwrap_or(i32::MAX);
        if window
            .set_timeout_with_callback_and_timeout_and_arguments_0(callback.unchecked_ref(), millis)
            .is_err()
        {
            tracing::warn!("sleep: the timer was refused");
            return;
        }
        let _ = fired.await;
    }

    /// `future`'s output, or [`Elapsed`] once `duration` has passed. The future is polled first, so
    /// a zero `duration` still gives it one poll.
    pub async fn timeout<F: Future>(duration: Duration, future: F) -> Result<F::Output, Elapsed> {
        let mut future = pin!(future);
        let mut deadline = pin!(sleep(duration));
        std::future::poll_fn(|cx| {
            if let Poll::Ready(output) = future.as_mut().poll(cx) {
                return Poll::Ready(Ok(output));
            }
            match deadline.as_mut().poll(cx) {
                Poll::Ready(()) => Poll::Ready(Err(Elapsed)),
                Poll::Pending => Poll::Pending,
            }
        })
        .await
    }
}
