//! A bound pipe name belongs to all its live instances. Keep one listener
//! across simulated restarts so an old session can finish writing while its
//! successor admits a new connection. Never unlink or rebind a pipe path.
use super::{Shared, register};
use std::{
    io,
    path::PathBuf,
    sync::{Arc, Mutex},
};
use tokio::task::JoinHandle;

#[derive(Clone)]
pub struct Endpoint(Arc<Owner>);

struct Owner {
    path: PathBuf,
    route: Mutex<Route>,
}

#[derive(Default)]
struct Route {
    task: Option<JoinHandle<()>>,
    generation: Option<Arc<Shared>>,
    next: usize,
}

impl Endpoint {
    pub fn new(path: PathBuf) -> Self {
        Self(Arc::new(Owner {
            path,
            route: Mutex::new(Route::default()),
        }))
    }

    pub(super) fn activate(&self, generation: Arc<Shared>) {
        let mut route = self.0.route.lock().unwrap();
        assert!(route.generation.is_none());
        route.next = 0;
        route.generation = Some(generation);
        if let Some(task) = &route.task {
            assert!(!task.is_finished());
            return;
        }
        let mut listener = core_instance::bind_private_socket(&self.0.path).unwrap();
        let weak = Arc::downgrade(&self.0);
        route.task = Some(tokio::spawn(async move {
            loop {
                let stream = listener.accept().await.expect("test pipe accept");
                let Some(owner) = weak.upgrade() else { return };
                let mut route = owner.route.lock().unwrap();
                route.next += 1;
                if let Some(generation) = &route.generation {
                    // No stop can slip between choosing this generation and
                    // recording its connection in the list that stop drains.
                    register(stream, generation, route.next);
                }
            }
        }));
    }

    pub(super) fn deactivate(&self, generation: &Arc<Shared>) {
        let mut route = self.0.route.lock().unwrap();
        if route
            .generation
            .as_ref()
            .is_some_and(|g| Arc::ptr_eq(g, generation))
        {
            route.generation = None;
        }
    }

    pub fn no_core(&self) -> bool {
        let route = self.0.route.lock().unwrap();
        match &route.task {
            // This test has never started a Core. Require actual absence.
            None => {
                matches!(core_instance::connect_pipe(&self.0.path), Err(e) if e.kind() == io::ErrorKind::NotFound)
            }
            Some(task) => !task.is_finished() && route.generation.is_none(),
        }
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        let route = self.route.get_mut().unwrap_or_else(|e| e.into_inner());
        if let Some(task) = route.task.take() {
            task.abort();
        }
        if let Some(generation) = route.generation.take() {
            let mut sessions = generation
                .connections
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for (_, _, task) in sessions.drain(..) {
                task.abort();
            }
        }
    }
}
