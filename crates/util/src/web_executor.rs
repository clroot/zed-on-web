//! Substitutes for blocking on futures, which browsers don't allow on their main thread.
//!
//! These poll without waiting to be woken, so they only suit computations whose sole reason to be
//! pending is that they yield to others.

use std::{
    future::Future,
    pin::{Pin, pin},
    time::Duration,
};

use futures::FutureExt as _;
use web_time::Instant;

/// Runs a computation to its end.
pub fn run<F: Future>(computation: F) -> F::Output {
    let mut computation = pin!(computation);
    loop {
        if let Some(output) = computation.as_mut().now_or_never() {
            return output;
        }
    }
}

/// Runs a computation for about as long as `timeout`, and returns it if it needs more time.
pub fn run_with_timeout<F: Future>(
    timeout: Duration,
    computation: F,
) -> Result<F::Output, Pin<Box<F>>> {
    let deadline = Instant::now() + timeout;
    let mut computation = Box::pin(computation);
    loop {
        if let Some(output) = computation.as_mut().now_or_never() {
            return Ok(output);
        }
        if Instant::now() >= deadline {
            return Err(computation);
        }
    }
}
