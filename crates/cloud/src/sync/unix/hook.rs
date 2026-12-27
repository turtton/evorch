//! Points where a test can inject a fault or a concurrent change. Outside tests they do
//! nothing.

pub(crate) use imp::*;

#[cfg(not(test))]
mod imp {
    use std::io;

    use crate::sync::unix::case::CaseMode;

    pub(crate) fn case_mode() -> Option<CaseMode> {
        None
    }

    pub(crate) fn before_open(_path: &[u8]) {}

    pub(crate) fn read_fault(_path: &[u8]) -> io::Result<()> {
        Ok(())
    }

    pub(crate) fn added_pattern_line(_path: &[u8]) {}
}

#[cfg(test)]
mod imp {
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use std::io;

    use crate::sync::unix::case::CaseMode;

    /// What the walk of the current thread meets. Paths are relative to the root.
    #[derive(Default)]
    pub(crate) struct Hooks {
        /// Runs once, after the name of this path was judged or listed and before it is opened
        /// or looked up.
        pub(crate) before_open: Option<(String, Box<dyn FnOnce()>)>,
        /// Reading this path fails.
        pub(crate) fail_read: Option<String>,
        /// Runs before every read of the content of a file.
        pub(crate) on_chunk: Option<Box<dyn FnMut()>>,
        /// Lines handed to the matchers, by ignore file; each once, however many matchers.
        pub(crate) pattern_lines: BTreeMap<String, u64>,
        /// Takes the place of what the volume of the root answers.
        pub(crate) case_mode: Option<CaseMode>,
    }

    thread_local! {
        static HOOKS: RefCell<Hooks> = RefCell::new(Hooks::default());
    }

    pub(crate) fn with<T>(change: impl FnOnce(&mut Hooks) -> T) -> T {
        HOOKS.with_borrow_mut(change)
    }

    pub(crate) fn case_mode() -> Option<CaseMode> {
        with(|hooks| hooks.case_mode)
    }

    pub(crate) fn before_open(path: &[u8]) {
        let run = with(|hooks| {
            hooks
                .before_open
                .take_if(|(wanted, _)| wanted.as_bytes() == path)
        });
        if let Some((_, run)) = run {
            run();
        }
    }

    pub(crate) fn read_fault(path: &[u8]) -> io::Result<()> {
        with(|hooks| {
            if let Some(chunk) = hooks.on_chunk.as_mut() {
                chunk();
            }
            match &hooks.fail_read {
                // EIO, which needs no particular permission to happen.
                Some(wanted) if wanted.as_bytes() == path => {
                    Err(io::Error::other("injected read fault"))
                }
                _ => Ok(()),
            }
        })
    }

    pub(crate) fn added_pattern_line(path: &[u8]) {
        let path = String::from_utf8_lossy(path).into_owned();
        with(|hooks| *hooks.pattern_lines.entry(path).or_default() += 1);
    }
}
