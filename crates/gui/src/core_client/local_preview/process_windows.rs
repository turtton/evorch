//! The Windows preview uses the same renderer channels and stop relay as Linux.
use super::{
    Error,
    interrupt::{Interrupt, Registration},
};
use renderer_ipc::{ClientConfig, RendererClient, stdio_channels, windows::Helper};
use std::{path::Path, sync::Arc, time::Duration};

pub(super) enum Launcher {
    Installed,
}

pub(super) struct Generation {
    child: Helper,
    client: RendererClient,
    registration: Registration,
}

impl Launcher {
    pub fn start(
        &self,
        config_dir: &Path,
        config: ClientConfig,
        interrupt: &Arc<Interrupt>,
    ) -> Result<Generation, Error> {
        let channels = stdio_channels().map_err(Error::start)?;
        let registration = interrupt.register(&channels.control)?;
        let child = Helper::launch(config_dir, channels.helper_stdin, channels.helper_stdout)
            .map_err(Error::start)?;
        let result = RendererClient::connect(channels.control, channels.frames, config)
            .map_err(Error::start)
            .and_then(|(client, _)| child.confirm().map(|()| client).map_err(Error::start));
        match result {
            Ok(client) => Ok(Generation {
                child,
                client,
                registration,
            }),
            Err(error) => {
                drop(registration);
                retire(child)?;
                Err(error)
            }
        }
    }
}

impl Generation {
    pub fn client(&self) -> &RendererClient {
        &self.client
    }
    pub fn stop(self) -> Result<(), Error> {
        self.client.shutdown(Duration::from_secs(2));
        self.client.close();
        drop(self.registration);
        retire(self.child)
    }
}

fn retire(child: Helper) -> Result<(), Error> {
    child
        .stop()
        .map_err(|error| Error::CleanupUnconfirmed(error.to_string().into()))
}
