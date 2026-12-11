//! The time source of the browser area. Time comes from a [`Clock`] so that
//! tests move it by hand.
use std::sync::Arc;
use web_time::Instant;

#[derive(Clone)]
pub(super) struct Clock(Arc<dyn Fn() -> Instant + Send + Sync>);

impl Clock {
    pub fn system() -> Self {
        Self(Arc::new(Instant::now))
    }
    #[cfg(test)]
    pub fn from_fn(f: impl Fn() -> Instant + Send + Sync + 'static) -> Self {
        Self(Arc::new(f))
    }
    pub fn now(&self) -> Instant {
        (self.0)()
    }
}
