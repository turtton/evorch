mod format;

#[cfg(unix)]
mod ancestors;
#[cfg(unix)]
mod case;
#[cfg(unix)]
mod fixture;
#[cfg(unix)]
mod git_entry;
#[cfg(unix)]
mod git_layout;
#[cfg(unix)]
mod limits;
#[cfg(unix)]
mod repository;
#[cfg(unix)]
mod root;
#[cfg(unix)]
mod rules;
#[cfg(unix)]
mod walk;

#[cfg(not(unix))]
mod unsupported;
