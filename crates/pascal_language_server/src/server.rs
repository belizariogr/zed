//! The language server, which talks over standard input and output.
//!
//! One thread reads messages and one writes them. The main loop owns the state of the server: it is
//! the only one that changes the workspace, and it never waits for an answer. Requests run on a pool
//! of worker threads under the read lock of the workspace. A change cancels all of them, which they
//! notice at their next [`check_cancelled`](crate::workspace::Workspace::check_cancelled). They then
//! start again, unless the document they are about is the one that has changed.
//!
//! Projects are loaded on a thread of their own. Until the first model is there, all requests and
//! changes of documents wait. Later the old model continues to answer until it is replaced.

pub mod capabilities;
pub mod connection;
mod logging;
mod main_loop;
mod parent_process;
mod requests;
#[cfg(test)]
mod tests;
mod worker_pool;

use std::io;

use anyhow::Result;

use crate::project::settings::SystemEnvironment;

/// Deeply nested source code is walked recursively. The memory is only reserved, not used.
const STACK_SIZE: usize = 32 * 1024 * 1024;

/// Serves the editor until it closes standard input. Only messages of the protocol are written to
/// standard output, everything else goes to standard error.
pub fn run_stdio() -> Result<()> {
    logging::initialize();
    let threads = rayon::ThreadPoolBuilder::new()
        .stack_size(STACK_SIZE)
        .thread_name(|index| format!("rayon {index}"));
    if let Err(error) = threads.build_global() {
        log::debug!("rayon has been set up already: {error}");
    }
    main_loop::serve(io::stdin(), io::stdout(), SystemEnvironment::current())
}
