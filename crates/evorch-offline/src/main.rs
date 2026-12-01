//! `evorch-offline`: the executable behind `evorch maintenance` (all but `backfill-events`),
//! `evorch inspect`, `evorch eval clean` and `evorch benchmark`. It takes the same command
//! line `evorch` was given (`evorch-offline maintenance vacuum --db ...`); `evorch` replaces
//! itself with this program, so arguments, standard streams, signals and exit status are the
//! ones of the original invocation.

use std::process::ExitCode;

use tracing_subscriber::{
    EnvFilter,
    filter::FilterExt,
    layer::{Layer, SubscriberExt},
    util::SubscriberInitExt,
};

fn main() -> ExitCode {
    // This process opens databases and starts the benchmark's runtime, so it is a caller of
    // the process guard: its own executable is bound to the installed bundle before anything
    // else happens, and a missing or mismatching bundle stops it here (no variable
    // overrides this).
    if sandbox::owned::bind_installed("offline").is_err() {
        eprintln!("evorch: process guard bundle validation failed");
        return ExitCode::FAILURE;
    }
    tracing_subscriber::registry()
        .with(logging_layer(
            EnvFilter::from_default_env(),
            std::io::stderr,
        ))
        .init();
    // Panicking runs then report where they panicked, not only the payload.
    runtime::panic_capture::install();

    evorch_offline::cli::dispatch(std::env::args().skip(1).collect())
}

fn logging_layer<W>(filter: EnvFilter, writer: W) -> impl Layer<tracing_subscriber::Registry>
where
    W: for<'writer> tracing_subscriber::fmt::MakeWriter<'writer> + Send + Sync + 'static,
{
    tracing_subscriber::fmt::layer()
        .with_writer(writer)
        .with_filter(
            filter.and(tracing_subscriber::filter::filter_fn(|metadata| {
                !metadata.target().starts_with("chromiumoxide::conn")
            })),
        )
}

#[cfg(test)]
mod tests {
    use std::{
        io::{self, Write},
        sync::{Arc, Mutex},
    };

    use super::logging_layer;
    use tracing_subscriber::{EnvFilter, layer::SubscriberExt};

    #[derive(Clone, Default)]
    struct Buffer(Arc<Mutex<Vec<u8>>>);

    impl<'writer> tracing_subscriber::fmt::MakeWriter<'writer> for Buffer {
        type Writer = Self;

        fn make_writer(&'writer self) -> Self::Writer {
            self.clone()
        }
    }

    impl Write for Buffer {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0
                .lock()
                .expect("log buffer lock")
                .extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn capture_cdp_trace(rust_log: &str) -> String {
        let output = Buffer::default();
        let subscriber = tracing_subscriber::registry()
            .with(logging_layer(EnvFilter::new(rust_log), output.clone()));

        tracing::subscriber::with_default(subscriber, || {
            tracing::event!(
                target: "chromiumoxide::conn",
                tracing::Level::TRACE,
                "harmless fixed dialog text"
            );
        });

        String::from_utf8(output.0.lock().expect("log buffer lock").clone())
            .expect("formatted logs are UTF-8")
    }

    #[test]
    fn chromiumoxide_connection_trace_is_suppressed_with_target_directive() {
        let logs = capture_cdp_trace("chromiumoxide=trace");

        assert!(
            !logs.contains("harmless fixed dialog text"),
            "CDP trace unexpectedly reached the formatter: {logs}"
        );
    }

    #[test]
    fn chromiumoxide_connection_trace_is_suppressed_with_global_trace() {
        let logs = capture_cdp_trace("trace");

        assert!(
            !logs.contains("harmless fixed dialog text"),
            "CDP trace unexpectedly reached the formatter: {logs}"
        );
    }
}
