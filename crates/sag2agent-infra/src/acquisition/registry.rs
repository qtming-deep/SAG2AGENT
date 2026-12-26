//! crates.io sparse-index version discovery.

use reqwest::Url;
use semver::Version;
use serde_json::Value;

use super::http::SafeHttpClient;
use sag2agent_core::domain::library::ExactVersion;

const MAX_INDEX_BYTES: usize = 4 * 1024 * 1024;

/// Sparse-index lookup failure with accurate missing-package semantics.
#[derive(Debug, thiserror::Error)]
pub enum CratesIndexError {
    /// The crate has no non-yanked published version.
    #[error("{0}")]
    NotFound(String),
    /// Input is not a valid crates.io crate name.
    #[error("{0}")]
    InvalidRequest(String),
    /// The index or its response could not be used.
    #[error("{0}")]
    Unavailable(String),
}

/// Query the official crates.io sparse index and choose the highest non-yanked stable release.
#[derive(Debug, Default, Clone, Copy)]
pub struct CratesIndexClient;

impl CratesIndexClient {
    /// Resolve a crate name to its latest non-yanked stable exact version.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid crate names, unavailable index data, or an index with no
    /// non-yanked stable versions.
    pub async fn latest_stable_version(
        &self,
        name: &str,
    ) -> Result<ExactVersion, CratesIndexError> {
        let normalized = name.trim().to_ascii_lowercase();
        if normalized.is_empty()
            || normalized.len() > 64
            || !normalized.bytes().all(|byte| {
                byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-' || byte == b'_'
            })
        {
            return Err(CratesIndexError::InvalidRequest(
                "crate name is not valid for the crates.io index".to_string(),
            ));
        }
        let path = sparse_index_path(&normalized);
        let url = Url::parse(&format!("https://index.crates.io/{path}")).map_err(|_| {
            CratesIndexError::Unavailable("cannot construct crates.io index URL".to_string())
        })?;
        let response = SafeHttpClient
            .get(&url, "index.crates.io", None, None, MAX_INDEX_BYTES)
            .await
            .map_err(|error| {
                CratesIndexError::Unavailable(format!("crates.io index is unavailable: {error}"))
            })?;
        if response.status == reqwest::StatusCode::NOT_FOUND {
            return Err(CratesIndexError::NotFound(format!(
                "crate '{normalized}' was not found in the crates.io index"
            )));
        }
        if !response.status.is_success() {
            return Err(CratesIndexError::Unavailable(format!(
                "crates.io index returned HTTP {}",
                response.status
            )));
        }
        let text = std::str::from_utf8(&response.body).map_err(|_| {
            CratesIndexError::Unavailable("crates.io index was not valid UTF-8".to_string())
        })?;
        let mut stable = Vec::new();
        let mut prerelease = Vec::new();
        for line in text.lines().filter(|line| !line.trim().is_empty()) {
            let record: Value = serde_json::from_str(line).map_err(|_| {
                CratesIndexError::Unavailable(
                    "crates.io index contained an invalid record".to_string(),
                )
            })?;
            if record
                .get("yanked")
                .and_then(Value::as_bool)
                .unwrap_or(true)
            {
                continue;
            }
            let Some(version_text) = record.get("vers").and_then(Value::as_str) else {
                continue;
            };
            let Ok(version) = Version::parse(version_text) else {
                continue;
            };
            if version.pre.is_empty() {
                stable.push(version);
            } else {
                prerelease.push(version);
            }
        }
        let selected = stable
            .into_iter()
            .max()
            .or_else(|| prerelease.into_iter().max())
            .ok_or_else(|| {
                CratesIndexError::NotFound(format!(
                    "crate '{normalized}' has no non-yanked published version"
                ))
            })?;
        ExactVersion::parse(&selected.to_string()).map_err(|error| {
            CratesIndexError::Unavailable(format!("invalid version in crates.io index: {error}"))
        })
    }
}

/// Compute the sparse-index path for a normalized package name.
#[must_use]
pub fn sparse_index_path(name: &str) -> String {
    match name.len() {
        1 => format!("1/{name}"),
        2 => format!("2/{name}"),
        3 => format!("3/{}/{}", &name[..1], name),
        _ => format!("{}/{}/{}", &name[..2], &name[2..4], name),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sparse_index_path_matches_crates_io_layout() {
        assert_eq!(sparse_index_path("a"), "1/a");
        assert_eq!(sparse_index_path("ab"), "2/ab");
        assert_eq!(sparse_index_path("abc"), "3/a/abc");
        assert_eq!(sparse_index_path("tokio"), "to/ki/tokio");
    }
}
