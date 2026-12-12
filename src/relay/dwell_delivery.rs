use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

use fs2::FileExt as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::file_lock::LockedFile;

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Disposition {
    Attempted,
    Delivered,
}

/// The steward and relay share the reservation even when they read different ticks.
pub(crate) struct DwellDelivery {
    path: PathBuf,
    receipts: BTreeMap<String, Disposition>,
    _lock: LockedFile,
}

impl DwellDelivery {
    pub(crate) fn lock(state_dir: &Path, repo: &str) -> io::Result<Self> {
        let root = state_dir.join("relay").join("dwell-delivery");
        fs::create_dir_all(&root)?;
        let slug = format!("{:x}", Sha256::digest(repo.to_ascii_lowercase()));
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(root.join(format!("{slug}.lock")))?;
        lock.try_lock_exclusive()?;
        let lock = LockedFile::new(lock);
        let path = root.join(format!("{slug}.json"));
        let receipts = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => BTreeMap::new(),
            Err(error) => return Err(error),
        };
        Ok(Self {
            path,
            receipts,
            _lock: lock,
        })
    }

    pub(crate) fn has_attempt(&self, key: &str) -> bool {
        self.receipts.contains_key(key)
    }

    pub(crate) fn update(
        &mut self,
        keys: &[String],
        disposition: Option<Disposition>,
    ) -> io::Result<()> {
        let mut receipts = self.receipts.clone();
        for key in keys {
            if let Some(disposition) = disposition {
                receipts.insert(key.clone(), disposition);
            } else {
                receipts.remove(key);
            }
        }
        crate::durable_file::replace_json(&self.path, &receipts, false)?;
        self.receipts = receipts;
        Ok(())
    }
}
