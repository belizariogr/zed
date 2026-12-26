//! Notices when the editor is gone although nobody has closed standard input, which happens when
//! another process has inherited the other end of the pipe.

#[cfg(unix)]
use std::{thread, time::Duration};

#[cfg(unix)]
const INTERVAL: Duration = Duration::from_secs(3);

/// Calls `on_exit` once when the process ends. On Windows, handles are not inherited by accident, so
/// the end of standard input is enough there.
#[cfg(unix)]
pub fn watch(process_id: u32, on_exit: impl FnOnce() + Send + 'static) {
    let is_parent = std::os::unix::process::parent_id() == process_id;
    if !is_parent && !is_running(process_id) {
        // Behind a container or a remote connection, the number belongs to another system.
        return;
    }
    let result = thread::Builder::new()
        .name("parent process".to_owned())
        .spawn(move || {
            loop {
                thread::sleep(INTERVAL);
                let is_alive = if is_parent {
                    std::os::unix::process::parent_id() == process_id
                } else {
                    is_running(process_id)
                };
                if !is_alive {
                    on_exit();
                    return;
                }
            }
        });
    if let Err(error) = result {
        log::warn!("failed to watch the editor: {error}");
    }
}

#[cfg(windows)]
pub fn watch(_: u32, _: impl FnOnce() + Send + 'static) {}

/// Only known on systems with a process file system. Without one, only a parent can be watched.
#[cfg(unix)]
fn is_running(process_id: u32) -> bool {
    std::path::Path::new("/proc")
        .join(process_id.to_string())
        .exists()
}
