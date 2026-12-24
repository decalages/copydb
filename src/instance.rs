//! Keeps the app from running twice, which would run scheduled jobs twice.
//!
//! The first one holds a lock and listens on a local port. Opening the app
//! again connects to that port, which makes the first one show its window.

use std::{
    fs::{self, File, TryLockError},
    net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream},
    path::Path,
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result};

pub struct Instance {
    /// Absent if the port could not be opened; the lock alone still works.
    pub listener: Option<TcpListener>,
    _lock: File,
}

/// Returns `None` when the app already runs with this configuration folder,
/// after trying for as long as `patience`.
pub fn claim(folder: &Path, patience: Duration) -> Result<Option<Instance>> {
    let path = folder.join("app.lock");
    let lock = File::create(&path).with_context(|| format!("cannot create {}", path.display()))?;
    let start = Instant::now();
    loop {
        match lock.try_lock() {
            Ok(()) => break,
            Err(TryLockError::WouldBlock) if start.elapsed() < patience => {
                thread::sleep(Duration::from_millis(100));
            }
            Err(TryLockError::WouldBlock) => return Ok(None),
            // Some network folders have no locks. Running is more useful.
            Err(TryLockError::Error(_)) => break,
        }
    }
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).ok();
    let port = listener.as_ref().and_then(|listener| listener.local_addr().ok()).map_or(0, |a| a.port());
    fs::write(folder.join("app.port"), port.to_string()).ok();
    Ok(Some(Instance { listener, _lock: lock }))
}

/// Asks the running app to show its window.
pub fn show_running(folder: &Path) -> Result<()> {
    // It may have started just now and not have written its port yet.
    for _ in 0..20 {
        let port = fs::read_to_string(folder.join("app.port")).ok().and_then(|text| text.trim().parse().ok());
        if let Some(port) = port.filter(|port| *port != 0) {
            let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
            if TcpStream::connect_timeout(&address, Duration::from_millis(500)).is_ok() {
                return Ok(());
            }
        }
        thread::sleep(Duration::from_millis(100));
    }
    anyhow::bail!("Copydb is already running")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs_once_per_folder() {
        let folder = std::env::temp_dir().join(format!("copydb-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&folder).unwrap();
        let first = claim(&folder, Duration::ZERO).unwrap().unwrap();
        assert!(claim(&folder, Duration::from_millis(150)).unwrap().is_none());
        show_running(&folder).unwrap();
        first.listener.as_ref().unwrap().accept().unwrap();
        drop(first);
        assert!(claim(&folder, Duration::ZERO).unwrap().is_some());
        fs::remove_dir_all(&folder).unwrap();
    }
}
