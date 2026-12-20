//! Artifact construction helper with configurable streaming SHA-256.

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::error::SdkError;
use crate::models::Artifact;

const CHUNK_SIZE: usize = 1024 * 1024;

/// Controls whether the SDK computes SHA-256 digests for file artifacts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ArtifactHashMode {
    /// Always compute SHA-256 for file artifacts (default, backwards compatible).
    #[default]
    Always,
    /// Keep upstream-supplied hashes; compute SHA-256 only when missing.
    MissingOnly,
    /// Skip SDK-side file hashing (preserves any hash already reported by the tool).
    Skip,
}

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

pub fn absolute_path(path: &Path) -> Result<PathBuf, SdkError> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Ok(std::env::current_dir()?.join(path))
    }
}

pub fn artifact_for_file(
    role: &str,
    path: &Path,
    media_type: &str,
    metadata: Map<String, Value>,
) -> Result<Artifact, SdkError> {
    artifact_for_file_with_mode(role, path, media_type, metadata, ArtifactHashMode::Always)
}

pub fn artifact_for_file_with_mode(
    role: &str,
    path: &Path,
    media_type: &str,
    metadata: Map<String, Value>,
    hash_mode: ArtifactHashMode,
) -> Result<Artifact, SdkError> {
    let metadata_fs = std::fs::metadata(path)?;
    if !metadata_fs.is_file() {
        return Err(SdkError::invalid(format!(
            "expected a file for artifact `{role}`: {}",
            path.display()
        )));
    }
    let absolute = absolute_path(path)?;
    let sha256 = match hash_mode {
        ArtifactHashMode::Always | ArtifactHashMode::MissingOnly => Some(sha256_file(path)?),
        ArtifactHashMode::Skip => None,
    };
    Ok(Artifact {
        role: role.to_string(),
        path: absolute,
        media_type: media_type.to_string(),
        bytes: Some(metadata_fs.len()),
        sha256,
        metadata,
    })
}

pub fn artifact_for_existing(
    role: &str,
    path: &Path,
    media_type: &str,
) -> Result<Option<Artifact>, SdkError> {
    artifact_for_existing_with_mode(role, path, media_type, ArtifactHashMode::Always)
}

pub fn artifact_for_existing_with_mode(
    role: &str,
    path: &Path,
    media_type: &str,
    hash_mode: ArtifactHashMode,
) -> Result<Option<Artifact>, SdkError> {
    if !path.exists() {
        return Ok(None);
    }
    artifact_for_file_with_mode(role, path, media_type, Map::new(), hash_mode).map(Some)
}

pub fn artifact_for_dir(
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn artifact_hash_mode_controls_sha256_computation() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "paperforge-sdk-hash-mode-{}-{nanos}.txt",
            std::process::id()
        ));
        std::fs::write(&path, b"hello paperforge").unwrap();

        let expected = sha256_file(&path).unwrap();
        let always = artifact_for_file_with_mode(
            "doc",
            &path,
            "text/plain",
            Map::new(),
            ArtifactHashMode::Always,
        )
        .unwrap();
        assert_eq!(always.sha256.as_deref(), Some(expected.as_str()));
        assert_eq!(always.bytes, Some(16));

        let missing_only = artifact_for_file_with_mode(
            "doc",
            &path,
            "text/plain",
            Map::new(),
            ArtifactHashMode::MissingOnly,
        )
        .unwrap();
        assert_eq!(missing_only.sha256.as_deref(), Some(expected.as_str()));

        let skipped = artifact_for_file_with_mode(
            "doc",
            &path,
            "text/plain",
            Map::new(),
            ArtifactHashMode::Skip,
        )
        .unwrap();
        assert_eq!(skipped.sha256, None);
        assert_eq!(skipped.bytes, Some(16));

        let existing_skipped =
            artifact_for_existing_with_mode("doc", &path, "text/plain", ArtifactHashMode::Skip)
                .unwrap()
                .unwrap();
        assert_eq!(existing_skipped.sha256, None);

        let _ = std::fs::remove_file(&path);
        assert!(artifact_for_existing_with_mode(
            "doc",
            &path,
            "text/plain",
            ArtifactHashMode::Always,
        )
        .unwrap()
        .is_none());
    }
}
