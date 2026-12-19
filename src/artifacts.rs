//! Artifact construction helper with streaming SHA-256.

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::error::SdkError;
use crate::models::Artifact;

const CHUNK_SIZE: usize = 1024 * 1024;

pub fn sha256_file(path: impl AsRef<Path>) -> Result<String, SdkError> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; CHUNK_SIZE];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex::encode(hasher.finalize()))
}

pub(crate) fn absolute_path(path: &Path) -> Result<PathBuf, SdkError> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Ok(std::env::current_dir()?.join(path))
    }
}

pub(crate) fn artifact_for_file(
    role: &str,
    path: &Path,
    media_type: &str,
    metadata: Map<String, Value>,
) -> Result<Artifact, SdkError> {
    let metadata_fs = std::fs::metadata(path)?;
    if !metadata_fs.is_file() {
        return Err(SdkError::invalid(format!(
            "expected a file for artifact `{role}`: {}",
            path.display()
        )));
    }
    let absolute = absolute_path(path)?;
    let digest = sha256_file(path)?;
    Ok(Artifact {
        role: role.to_string(),
        path: absolute,
        media_type: media_type.to_string(),
        bytes: Some(metadata_fs.len()),
        sha256: Some(digest),
        metadata,
    })
}

pub(crate) fn artifact_for_existing(
    role: &str,
    path: &Path,
    media_type: &str,
) -> Result<Option<Artifact>, SdkError> {
    if !path.exists() {
        return Ok(None);
    }
    artifact_for_file(role, path, media_type, Map::new()).map(Some)
}

pub(crate) fn artifact_for_dir(
    role: &str,
    path: &Path,
    metadata: Map<String, Value>,
) -> Result<Artifact, SdkError> {
    if !path.is_dir() {
        return Err(SdkError::not_found(format!(
            "directory not found: {}",
            path.display()
        )));
    }
    Ok(Artifact {
        role: role.to_string(),
        path: absolute_path(path)?,
        media_type: "inode/directory".to_string(),
        bytes: None,
        sha256: None,
        metadata,
    })
}
