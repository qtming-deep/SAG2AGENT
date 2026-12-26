//! `npm` 与 `PyPI` 官方注册表精确版本文档提取。
//!
//! 仅使用官方注册表返回的精确版本文档元数据与发行包内容，不猜测文档站点 URL。

use std::io::Read;

use flate2::read::GzDecoder;
use sag2agent_core::domain::chunking::{ChunkingConfig, chunk_document};
use sag2agent_core::domain::document::{DocumentFormat, RawDocument};
use sag2agent_core::ports::parser::DocumentProcessor;
use sag2agent_core::ports::repository::PreparedDocument;

use crate::parser::DocumentParser;

/// `npm` 官方注册表主机。
pub const NPM_REGISTRY_HOST: &str = "registry.npmjs.org";
/// `PyPI` 官方 JSON API 主机。
pub const PYPI_HOST: &str = "pypi.org";

const MAX_TARBALL_BYTES: usize = 32 * 1024 * 1024;
const MAX_TARBALL_UNCOMPRESSED_BYTES: u64 = 64 * 1024 * 1024;
const MAX_TARBALL_ENTRIES: usize = 20_000;
const MAX_README_BYTES: u64 = 4 * 1024 * 1024;
const MAX_DOCUMENT_BYTES: usize = 4 * 1024 * 1024;

/// 注册表精确版本元数据读取或文档提取失败。
#[derive(Debug, thiserror::Error)]
pub enum RegistryDocsError {
    /// 注册表明确不存在该包或版本。
    #[error("{0}")]
    NotFound(String),
    /// 注册表元数据不符合预期结构。
    #[error("{0}")]
    Invalid(String),
    /// 注册表内容无法提供可索引的官方文档。
    #[error("{0}")]
    NoDocumentation(String),
    /// 文档处理失败。
    #[error("{0}")]
    Processing(String),
}

/// npm 精确版本元数据中的必要字段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NpmVersionMetadata {
    /// 注册表报告的精确版本号。
    pub version: String,
    /// 官方注册表给出的发行包下载地址。
    pub tarball: String,
}

/// 解析 npm 精确版本元数据 JSON。
///
/// # Errors
///
/// 元数据缺少版本号或发行包地址时返回 [`RegistryDocsError::Invalid`]。
pub fn parse_npm_metadata(body: &[u8]) -> Result<NpmVersionMetadata, RegistryDocsError> {
    let value: serde_json::Value = serde_json::from_slice(body).map_err(|_| {
        RegistryDocsError::Invalid("npm registry returned invalid JSON".to_string())
    })?;
    let version = value
        .get("version")
        .and_then(serde_json::Value::as_str)
        .filter(|version| !version.trim().is_empty())
        .ok_or_else(|| RegistryDocsError::Invalid("npm metadata has no version".to_string()))?;
    let tarball = value
        .get("dist")
        .and_then(|dist| dist.get("tarball"))
        .and_then(serde_json::Value::as_str)
        .filter(|tarball| tarball.starts_with("https://"))
        .ok_or_else(|| RegistryDocsError::Invalid("npm metadata has no tarball".to_string()))?;
    Ok(NpmVersionMetadata {
        version: version.to_string(),
        tarball: tarball.to_string(),
    })
}

/// 解析 `PyPI` 精确版本 JSON 中的版本号与项目描述。
///
/// # Errors
///
/// JSON 缺少 `info` 或版本号时返回 [`RegistryDocsError::Invalid`]。
pub fn parse_pypi_metadata(body: &[u8]) -> Result<(String, String), RegistryDocsError> {
    let value: serde_json::Value = serde_json::from_slice(body)
        .map_err(|_| RegistryDocsError::Invalid("PyPI returned invalid JSON".to_string()))?;
    let info = value.get("info").ok_or_else(|| {
        RegistryDocsError::Invalid("PyPI metadata has no info object".to_string())
    })?;
    let version = info
        .get("version")
        .and_then(serde_json::Value::as_str)
        .filter(|version| !version.trim().is_empty())
        .ok_or_else(|| RegistryDocsError::Invalid("PyPI metadata has no version".to_string()))?;
    let description = info
        .get("description")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_string();
    Ok((version.to_string(), description))
}

/// 从 npm 发行包（gzip tar）中提取根 README 并转换为可索引文档。
///
/// 只读取内存中的 tar 条目，不写入磁盘；拒绝绝对路径、`..`、链接与超限条目。
///
/// # Errors
///
/// 归档损坏、条目不安全或超过预算时返回 [`RegistryDocsError::Invalid`]；缺少 README
/// 或解析失败时返回 [`RegistryDocsError::NoDocumentation`] / [`RegistryDocsError::Processing`]。
pub fn parse_npm_tarball(
    tarball: &[u8],
    package: &str,
    version: &str,
    tarball_url: &str,
    chunking: &ChunkingConfig,
) -> Result<Vec<PreparedDocument>, RegistryDocsError> {
    if tarball.len() > MAX_TARBALL_BYTES {
        return Err(RegistryDocsError::Invalid(format!(
            "npm tarball exceeds the {MAX_TARBALL_BYTES}-byte limit"
        )));
    }
    let decoder = GzDecoder::new(tarball);
    let mut archive = tar::Archive::new(decoder);
    let entries = archive
        .entries()
        .map_err(|_| RegistryDocsError::Invalid("npm tarball is unreadable".to_string()))?;
    let mut count = 0_usize;
    let mut total_uncompressed = 0_u64;
    let mut readme: Option<(String, Vec<u8>)> = None;
    for entry in entries {
        let mut entry = entry.map_err(|_| {
            RegistryDocsError::Invalid("npm tarball entry is unreadable".to_string())
        })?;
        count += 1;
        if count > MAX_TARBALL_ENTRIES {
            return Err(RegistryDocsError::Invalid(
                "npm tarball has too many entries".to_string(),
            ));
        }
        let entry_type = entry.header().entry_type();
        if entry_type.is_symlink() || entry_type.is_hard_link() || !entry_type.is_file() {
            continue;
        }
        let path = entry
            .path()
            .map_err(|_| {
                RegistryDocsError::Invalid("npm tarball entry path is invalid".to_string())
            })?
            .to_string_lossy()
            .into_owned();
        if !safe_relative_path(&path) {
            return Err(RegistryDocsError::Invalid(
                "npm tarball contains an unsafe path".to_string(),
            ));
        }
        let size = entry.header().size().unwrap_or(0);
        total_uncompressed = total_uncompressed.saturating_add(size);
        if total_uncompressed > MAX_TARBALL_UNCOMPRESSED_BYTES {
            return Err(RegistryDocsError::Invalid(
                "npm tarball exceeds the uncompressed size limit".to_string(),
            ));
        }
        if readme.is_none() && is_root_readme(&path) {
            let mut bytes = Vec::new();
            entry
                .by_ref()
                .take(MAX_README_BYTES + 1)
                .read_to_end(&mut bytes)
                .map_err(|_| RegistryDocsError::Invalid("npm README is unreadable".to_string()))?;
            if bytes.len() as u64 > MAX_README_BYTES {
                return Err(RegistryDocsError::Invalid(
                    "npm README exceeds the size limit".to_string(),
                ));
            }
            if !bytes.is_empty() {
                readme = Some((path, bytes));
            }
        }
    }
    let Some((path, bytes)) = readme else {
        return Err(RegistryDocsError::NoDocumentation(format!(
            "npm package {package}@{version} has no root README"
        )));
    };
    let content = String::from_utf8_lossy(&bytes).into_owned();
    build_markdown_document(
        &content,
        &format!("{tarball_url}#{path}"),
        &format!("{package} {version}"),
        chunking,
    )
}

/// 将 `PyPI` 项目描述转换为可索引文档。
///
/// # Errors
///
/// 描述为空或解析后没有可索引内容时返回 [`RegistryDocsError::NoDocumentation`]。
pub fn parse_pypi_description(
    description: &str,
    package: &str,
    version: &str,
    chunking: &ChunkingConfig,
) -> Result<Vec<PreparedDocument>, RegistryDocsError> {
    if description.trim().is_empty() {
        return Err(RegistryDocsError::NoDocumentation(format!(
            "PyPI project {package}@{version} has no description"
        )));
    }
    if description.len() > MAX_DOCUMENT_BYTES {
        return Err(RegistryDocsError::Invalid(
            "PyPI description exceeds the size limit".to_string(),
        ));
    }
    build_markdown_document(
        description,
        &format!("https://pypi.org/project/{package}/{version}/"),
        &format!("{package} {version}"),
        chunking,
    )
}

fn build_markdown_document(
    content: &str,
    source_url: &str,
    fallback_title: &str,
    chunking: &ChunkingConfig,
) -> Result<Vec<PreparedDocument>, RegistryDocsError> {
    let raw_document = RawDocument {
        source_url: source_url.to_string(),
        format: DocumentFormat::Markdown,
        content: content.to_string(),
        title_hint: None,
        fallback_title: fallback_title.to_string(),
    };
    let parsed = DocumentParser
        .process(&raw_document)
        .map_err(|error| RegistryDocsError::Processing(error.to_string()))?;
    let chunks = chunk_document(&parsed, chunking);
    if chunks.is_empty() || parsed.normalized_content.trim().is_empty() {
        return Err(RegistryDocsError::NoDocumentation(
            "registry documentation produced no indexable content".to_string(),
        ));
    }
    Ok(vec![PreparedDocument {
        source_url: raw_document.source_url,
        format: DocumentFormat::Markdown,
        raw_content: raw_document.content,
        title: parsed.title,
        normalized_content: parsed.normalized_content,
        chunks,
        processing_fingerprint: chunking.fingerprint(),
    }])
}

fn safe_relative_path(path: &str) -> bool {
    !path.starts_with('/')
        && !path.contains('\\')
        && !path.contains('\0')
        && path
            .split('/')
            .all(|component| !component.is_empty() && component != ".." && component != ".")
}

fn is_root_readme(path: &str) -> bool {
    let Some(file_name) = path.strip_prefix("package/") else {
        return false;
    };
    if file_name.contains('/') {
        return false;
    }
    let lower = file_name.to_ascii_lowercase();
    if lower == "readme" {
        return true;
    }
    let extension = std::path::Path::new(&lower)
        .extension()
        .and_then(|extension| extension.to_str());
    matches!(extension, Some("md" | "markdown" | "txt" | "rst"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::GzEncoder;

    fn tarball_raw(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        {
            let mut builder = tar::Builder::new(&mut encoder);
            for (path, data) in entries {
                let mut header = tar::Header::new_gnu();
                header.set_size(data.len() as u64);
                header.set_mode(0o644);
                {
                    let raw = header.as_mut_bytes();
                    raw[..path.len()].copy_from_slice(path.as_bytes());
                }
                header.set_cksum();
                builder
                    .append(&header, *data)
                    .expect("append raw test entry");
            }
            builder.finish().expect("finish test tarball");
        }
        encoder.finish().expect("finish gzip")
    }

    fn tarball(entries: &[(&str, &[u8])]) -> Vec<u8> {
        tarball_raw(entries)
    }

    #[test]
    fn extracts_root_readme_and_ignores_nested_or_non_readme_files() {
        let archive = tarball(&[
            ("package/package.json", b"{}"),
            ("package/docs/README.md", b"# nested"),
            ("package/README.md", b"# Zod\n\nSchema validation guide."),
        ]);
        let documents = parse_npm_tarball(
            &archive,
            "zod",
            "3.23.8",
            "https://registry.npmjs.org/zod/-/zod-3.23.8.tgz",
            &ChunkingConfig::default(),
        )
        .unwrap();
        assert_eq!(documents.len(), 1);
        assert!(
            documents[0]
                .normalized_content
                .contains("Schema validation")
        );
        assert!(documents[0].source_url.ends_with("#package/README.md"));
    }

    #[test]
    fn rejects_path_traversal_and_missing_readme() {
        let raw = tarball_raw(&[("../evil.md", b"x")]);
        assert!(
            parse_npm_tarball(
                &raw,
                "pkg",
                "1.0.0",
                "https://registry.npmjs.org/pkg/-/pkg-1.0.0.tgz",
                &ChunkingConfig::default()
            )
            .is_err()
        );

        let archive = tarball(&[("package/index.js", b"module.exports = {}")]);
        assert!(matches!(
            parse_npm_tarball(
                &archive,
                "pkg",
                "1.0.0",
                "https://registry.npmjs.org/pkg/-/pkg-1.0.0.tgz",
                &ChunkingConfig::default()
            ),
            Err(RegistryDocsError::NoDocumentation(_))
        ));
    }

    #[test]
    fn parses_npm_and_pypi_metadata_shapes() {
        let npm = parse_npm_metadata(
            br#"{"version":"3.23.8","dist":{"tarball":"https://registry.npmjs.org/zod/-/zod-3.23.8.tgz"}}"#,
        )
        .unwrap();
        assert_eq!(npm.version, "3.23.8");
        assert_eq!(
            npm.tarball,
            "https://registry.npmjs.org/zod/-/zod-3.23.8.tgz"
        );
        assert!(parse_npm_metadata(br#"{"version":"1.0.0","dist":{}}"#).is_err());

        let (version, description) = parse_pypi_metadata(
            br##"{"info":{"version":"0.115.0","description":"# FastAPI\n\nDocs."}}"##,
        )
        .unwrap();
        assert_eq!(version, "0.115.0");
        let documents = parse_pypi_description(
            &description,
            "fastapi",
            "0.115.0",
            &ChunkingConfig::default(),
        )
        .unwrap();
        assert_eq!(
            documents[0].source_url,
            "https://pypi.org/project/fastapi/0.115.0/"
        );
        assert!(documents[0].normalized_content.contains("FastAPI"));
    }
}
