use anyhow::{Context, Result, anyhow};
use std::path::PathBuf;

fn project() -> Result<directories::ProjectDirs> {
    directories::ProjectDirs::from("dev", "anybridge", "anybridge").ok_or_else(|| anyhow!("cannot determine home directory"))
}

pub fn data_dir() -> Result<PathBuf> {
    Ok(project()?.data_dir().to_path_buf())
}

pub fn config_file() -> Result<PathBuf> {
    Ok(project()?.config_dir().join("config.toml"))
}

/// `$XDG_RUNTIME_DIR/anybridge/anybridged.sock`. The runtime dir is per-user and 0700.
pub fn socket_path() -> Result<PathBuf> {
    let rt = std::env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is not set")?;
    Ok(PathBuf::from(rt).join("anybridge").join("anybridged.sock"))
}
