//! EOF is the renderer's orderly stop signal even while the owner is blocked
//! in Hello, a control write, or a reply wait. Use independent socket handles
//! so stop never waits for the client's writer mutex or runs socket I/O on UI.

use std::{
    net::Shutdown,
    os::unix::net::UnixStream,
    sync::{Arc, Condvar, Mutex},
};

use super::Error;

#[derive(Default)]
pub(super) struct Interrupt {
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Default)]
struct State {
    stopping: bool,
    control: Option<UnixStream>,
}

impl Interrupt {
    pub fn register(self: &Arc<Self>, control: &UnixStream) -> Result<Registration, Error> {
        let control = control.try_clone().map_err(Error::start)?;
        let mut state = self.state.lock().unwrap();
        if state.stopping {
            return Err(Error::Cancelled);
        }
        debug_assert!(state.control.is_none(), "one helper generation per owner");
        state.control = Some(control);
        Ok(Registration(Arc::clone(self)))
    }

    pub fn signal(&self) {
        self.state.lock().unwrap().stopping = true;
        self.changed.notify_one();
    }

    pub fn relay(&self) {
        let control = self
            .changed
            .wait_while(self.state.lock().unwrap(), |state| !state.stopping)
            .unwrap()
            .control
            .take();
        if let Some(control) = control {
            // The client wakes outstanding requests and closes the frame
            // reader when it observes the control channel ending.
            let _ = control.shutdown(Shutdown::Both);
        }
    }
}

pub(super) struct Registration(Arc<Interrupt>);

impl Drop for Registration {
    fn drop(&mut self) {
        self.0.state.lock().unwrap().control.take();
    }
}
