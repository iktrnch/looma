//! A daemon lock plus a shared open file description inherited by children.
//! An expired database heartbeat alone is never authority to start a writer.
use crate::domain::{Fault, Result};
use std::{fs::File, os::fd::AsRawFd, path::Path, sync::OnceLock};
static CHILDREN: OnceLock<File> = OnceLock::new();

pub fn acquire(database: &Path) -> anyhow::Result<File> {
    let open = |suffix: &str| {
        let mut path = database.as_os_str().to_owned();
        path.push(suffix);
        File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)
    };
    let daemon = open(".lock")?;
    daemon
        .try_lock()
        .map_err(|_| anyhow::anyhow!("another instance holds the lock"))?;
    let children = open(".children")?;
    children
        .try_lock()
        .map_err(|_| anyhow::anyhow!("a child process may still be running"))?;
    CHILDREN
        .set(children)
        .map_err(|_| anyhow::anyhow!("guard already installed"))?;
    Ok(daemon)
}
pub fn protect(cmd: &mut tokio::process::Command) -> Result<()> {
    if let Some(file) = CHILDREN.get() {
        let fd = file.as_raw_fd();
        if fd < 3 {
            return Err(Fault::Block("invalid supervisor fd".into()));
        }
        // SAFETY: fcntl is async-signal-safe. The process-wide File lives until exit.
        unsafe {
            cmd.pre_exec(move || {
                if nix::libc::fcntl(fd, nix::libc::F_SETFD, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    Ok(())
}
pub fn child_fd() -> Option<i32> {
    CHILDREN.get().map(AsRawFd::as_raw_fd)
}
