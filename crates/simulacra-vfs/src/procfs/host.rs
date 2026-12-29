//! Files a host adds to `/proc`, for state only the host knows.

use std::collections::BTreeMap;
use std::sync::Arc;

use simulacra_types::{VfsError, VirtualFs};

use super::{PROC_ENTRIES, ProcFs, proc_tail};

/// The content of one host file, produced afresh on every read.
///
/// Called on the reading agent's blocking thread. Listing and stat never call
/// it, so `/proc` stays browsable when the host cannot answer.
pub trait HostProcFile: Send + Sync + 'static {
    fn read(&self) -> Result<Vec<u8>, VfsError>;
}

/// Host files by their name directly under `/proc`.
pub type HostProcFiles = BTreeMap<String, Arc<dyn HostProcFile>>;

impl<V: VirtualFs> ProcFs<V> {
    /// Sets the host files of this `/proc`. A name that is not one plain segment, or that
    /// `/proc` already uses, is refused.
    pub fn with_host_files(mut self, files: HostProcFiles) -> Result<Self, VfsError> {
        for name in files.keys() {
            if name.is_empty() || name == "." || name == ".." || name.contains('/') {
                return Err(VfsError::Io(format!("{name:?} cannot name a /proc file")));
            }
            if PROC_ENTRIES.contains(&name.as_str()) {
                return Err(VfsError::AlreadyExists(format!("/proc/{name}")));
            }
        }
        self.host = files;
        Ok(self)
    }

    pub(super) fn host_file(&self, path: &str) -> Option<&Arc<dyn HostProcFile>> {
        self.host.get(proc_tail(path)?)
    }

    pub(super) fn root_entries(&self) -> Vec<String> {
        let mut names: Vec<String> = PROC_ENTRIES
            .iter()
            .map(|name| name.to_string())
            .chain(self.host.keys().cloned())
            .collect();
        names.sort();
        names
    }
}
