/// Freeze Tokio time across external IO without idle auto-advance.
pub struct ManualClock(std::sync::mpsc::Sender<()>);

impl ManualClock {
    pub async fn pause() -> Self {
        let (release, hold) = std::sync::mpsc::channel();
        let (started, observed) = tokio::sync::oneshot::channel();
        tokio::task::spawn_blocking(move || {
            started.send(()).unwrap();
            let _ = hold.recv();
        });
        observed.await.unwrap();
        tokio::time::pause();
        Self(release)
    }
}

impl Drop for ManualClock {
    fn drop(&mut self) {
        tokio::time::resume();
        let _ = self.0.send(());
    }
}
