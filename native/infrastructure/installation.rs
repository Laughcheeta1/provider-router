//! Identify the installed entry point across versioned processes.

use std::{
    ffi::OsString,
    fs::{self, File},
    io,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use super::profile::{private_file, write_private};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const INSTALL_EXECUTABLE: &str = "PROVIDER_ROUTER_INSTALL_EXECUTABLE";

pub fn installation_executable() -> Result<PathBuf> {
    match std::env::var_os(INSTALL_EXECUTABLE) {
        Some(path) => Ok(path.into()),
        None => Ok(std::env::current_exe()?),
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct ProfileUse {
    pub(super) directory: OsString,
    pub(super) startup: Option<OsString>,
    pub(super) runtime: Option<OsString>,
}

pub(super) struct InstallationProfiles {
    path: PathBuf,
    pub(super) entries: Vec<ProfileUse>,
    _lock: File,
}

impl InstallationProfiles {
    pub(super) fn open() -> Result<Self> {
        let directory = dirs::config_dir()
            .context("Could not locate user configuration.")?
            .join("provider-router-installations");
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&directory)?;
        let lock = private_file(&directory.join("profiles.lock"))?;
        fs2::FileExt::lock_exclusive(&lock)?;
        let path = directory.join("profiles.json");
        let entries = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .context("Could not read Router installation profiles.")?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(error.into()),
        };
        Ok(Self {
            path,
            entries,
            _lock: lock,
        })
    }

    pub(super) fn entry(&mut self, directory: &Path) -> &mut ProfileUse {
        if let Some(index) = self
            .entries
            .iter()
            .position(|entry| entry.directory == directory.as_os_str())
        {
            return &mut self.entries[index];
        }
        self.entries.push(ProfileUse {
            directory: directory.as_os_str().to_owned(),
            startup: None,
            runtime: None,
        });
        self.entries.last_mut().expect("profile just added")
    }

    pub(super) fn save(&mut self) -> Result<()> {
        self.entries
            .retain(|entry| entry.startup.is_some() || entry.runtime.is_some());
        write_private(&self.path, &serde_json::to_vec(&self.entries)?)
    }
}

pub fn version_key(value: &str) -> Result<[u32; 3]> {
    let parts: Vec<u32> = value
        .split('.')
        .map(str::parse)
        .collect::<std::result::Result<_, _>>()?;
    let key: [u32; 3] = parts
        .try_into()
        .map_err(|_| anyhow::anyhow!("Invalid release version."))?;
    ensure!(
        format!("{}.{}.{}", key[0], key[1], key[2]) == value,
        "Invalid release version."
    );
    Ok(key)
}
