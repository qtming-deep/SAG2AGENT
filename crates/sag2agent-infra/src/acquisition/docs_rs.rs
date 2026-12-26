//! Exact-version docs.rs archive validation and in-memory HTML extraction.

use std::io::{Cursor, Read};

use reqwest::Url;
use sag2agent_core::domain::chunking::{ChunkingConfig, chunk_document};
use sag2agent_core::domain::document::{DocumentFormat, RawDocument};
use sag2agent_core::ports::parser::DocumentProcessor;
use sag2agent_core::ports::repository::PreparedDocument;
use zip::ZipArchive;

use crate::parser::DocumentParser;

const MAX_ARCHIVE_BYTES: usize = 64 * 1024 * 1024;
const MAX_ARCHIVE_ENTRIES: usize = 10_000;
const MAX_TOTAL_UNCOMPRESSED_BYTES: u64 = 128 * 1024 * 1024;
const MAX_ENTRY_BYTES: u64 = 16 * 1024 * 1024;
const MAX_PAGE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_DOCUMENT_PAGES: usize = 2_000;
const MAX_COMPRESSION_RATIO: u64 = 100;
const COMPRESSION_RATIO_SLACK: u64 = 1024 * 1024;

/// Safe failure while validating or processing an official docs.rs archive.
#[derive(Debug, thiserror::Error)]
pub enum ArchiveError {
    /// Compressed archive exceeds the hard input budget.
    #[error("documentation archive exceeds the {limit}-byte limit")]
    TooLarge {
        /// Maximum compressed archive length.
        limit: usize,
    },
    /// ZIP metadata or layout is invalid or unsafe.
    #[error("documentation archive is invalid: {0}")]
    Invalid(String),
    /// Archive does not contain an unambiguous rustdoc library root.
    #[error("documentation archive has no unambiguous rustdoc library root")]
    MissingLibraryRoot,
    /// No usable HTML documentation pages were found.
    #[error("documentation archive contains no usable HTML documentation pages")]
    NoPages,
    /// The entry's content could not be processed as HTML.
    #[error("documentation archive page could not be processed")]
    Processing,
}

/// Validate the optional `Content-Disposition` filename against the requested package version.
///
/// # Errors
///
/// Returns [`ArchiveError::Invalid`] if the server advertises a different archive filename.
pub fn validate_archive_filename(
    content_disposition: Option<&str>,
    package: &str,
    version: &str,
) -> Result<(), ArchiveError> {
    let Some(header) = content_disposition else {
        return Ok(());
    };
    let expected = format!("rustdoc-{package}-{version}.zip");
    let advertised = header.split(';').map(str::trim).find_map(|part| {
        let (name, value) = part.split_once('=')?;
        name.eq_ignore_ascii_case("filename")
            .then(|| value.trim().trim_matches('"'))
    });
    if advertised.is_some_and(|filename| filename != expected) {
        return Err(ArchiveError::Invalid(
            "archive filename does not match the requested crate version".to_string(),
        ));
    }
    Ok(())
}

/// Parse the crate's rustdoc HTML pages directly from a bounded archive in memory.
///
/// No entry is extracted to disk. All archive names are validated before mapping page paths to
/// canonical exact-version docs.rs URLs.
///
/// # Errors
///
/// Returns [`ArchiveError`] for malformed/unsafe ZIP data, decompression budget violations,
/// ambiguous library roots, or parser failures.
pub fn parse_docs_archive(
    archive_bytes: &[u8],
    package: &str,
    version: &str,
    chunking: &ChunkingConfig,
) -> Result<Vec<PreparedDocument>, ArchiveError> {
    if archive_bytes.len() > MAX_ARCHIVE_BYTES {
        return Err(ArchiveError::TooLarge {
            limit: MAX_ARCHIVE_BYTES,
        });
    }
    let mut archive = ZipArchive::new(Cursor::new(archive_bytes))
        .map_err(|_| ArchiveError::Invalid("ZIP central directory is unreadable".to_string()))?;
    if archive.is_empty() || archive.len() > MAX_ARCHIVE_ENTRIES {
        return Err(ArchiveError::Invalid(
            "ZIP entry count is outside the allowed range".to_string(),
        ));
    }
    let compressed_size = u64::try_from(archive_bytes.len())
        .map_err(|_| ArchiveError::Invalid("ZIP size is out of range".to_string()))?;
    let roots = validate_archive_entries(&mut archive, compressed_size)?;
    let root = select_library_root(roots, package)?;
    let page_names = selected_page_names(&mut archive, &root)?;
    parse_archive_pages(
        &mut archive,
        &page_names,
        package,
        version,
        &root,
        *chunking,
    )
}

fn validate_archive_entries<R: Read + std::io::Seek>(
    archive: &mut ZipArchive<R>,
    compressed_size: u64,
) -> Result<std::collections::BTreeSet<String>, ArchiveError> {
    let mut total_uncompressed = 0_u64;
    let mut roots = std::collections::BTreeSet::new();
    for index in 0..archive.len() {
        let entry = archive
            .by_index(index)
            .map_err(|_| ArchiveError::Invalid("ZIP entry metadata is unreadable".to_string()))?;
        let name = entry
            .name()
            .map_err(|_| ArchiveError::Invalid("ZIP entry name is unreadable".to_string()))?;
        if name.contains('\\')
            || name.contains('\0')
            || entry.enclosed_name().is_none()
            || entry.is_symlink()
        {
            return Err(ArchiveError::Invalid(
                "ZIP contains an unsafe path or link entry".to_string(),
            ));
        }
        if entry.size() > MAX_ENTRY_BYTES {
            return Err(ArchiveError::Invalid(
                "ZIP entry exceeds the per-entry decompression limit".to_string(),
            ));
        }
        total_uncompressed = total_uncompressed
            .checked_add(entry.size())
            .ok_or_else(|| ArchiveError::Invalid("ZIP uncompressed size overflow".to_string()))?;
        if total_uncompressed > MAX_TOTAL_UNCOMPRESSED_BYTES {
            return Err(ArchiveError::Invalid(
                "ZIP exceeds the total decompression limit".to_string(),
            ));
        }
        let mut components = name.split('/');
        if let (Some(root), Some("all.html"), None) =
            (components.next(), components.next(), components.next())
            && is_rust_identifier(root)
        {
            roots.insert(root.to_string());
        }
    }
    if total_uncompressed
        > compressed_size
            .saturating_mul(MAX_COMPRESSION_RATIO)
            .saturating_add(COMPRESSION_RATIO_SLACK)
    {
        return Err(ArchiveError::Invalid(
            "ZIP compression ratio exceeds the allowed limit".to_string(),
        ));
    }
    Ok(roots)
}

fn select_library_root(
    roots: std::collections::BTreeSet<String>,
    package: &str,
) -> Result<String, ArchiveError> {
    let expected = package.replace('-', "_");
    if roots.contains(&expected) {
        return Ok(expected);
    }
    if roots.len() == 1 {
        return roots
            .into_iter()
            .next()
            .ok_or(ArchiveError::MissingLibraryRoot);
    }
    Err(ArchiveError::MissingLibraryRoot)
}

fn selected_page_names<R: Read + std::io::Seek>(
    archive: &mut ZipArchive<R>,
    root: &str,
) -> Result<Vec<String>, ArchiveError> {
    let prefix = format!("{root}/");
    let mut page_names = Vec::new();
    let mut selected_uncompressed = 0_u64;
    for index in 0..archive.len() {
        let entry = archive
            .by_index(index)
            .map_err(|_| ArchiveError::Invalid("ZIP entry metadata is unreadable".to_string()))?;
        let name = entry
            .name()
            .map_err(|_| ArchiveError::Invalid("ZIP entry name is unreadable".to_string()))?;
        if name.starts_with(&prefix) && has_html_extension(&name) && !entry.is_dir() {
            if entry.size() > MAX_PAGE_BYTES {
                return Err(ArchiveError::Invalid(
                    "rustdoc page exceeds the per-page size limit".to_string(),
                ));
            }
            selected_uncompressed = selected_uncompressed
                .checked_add(entry.size())
                .ok_or_else(|| ArchiveError::Invalid("page size overflow".to_string()))?;
            page_names.push(name.to_string());
            if page_names.len() > MAX_DOCUMENT_PAGES
                || selected_uncompressed > MAX_TOTAL_UNCOMPRESSED_BYTES
            {
                return Err(ArchiveError::Invalid(
                    "rustdoc page count or total size exceeds the allowed limit".to_string(),
                ));
            }
        }
    }
    if page_names.is_empty() {
        return Err(ArchiveError::NoPages);
    }
    page_names.sort();
    Ok(page_names)
}

fn parse_archive_pages<R: Read + std::io::Seek>(
    archive: &mut ZipArchive<R>,
    page_names: &[String],
    package: &str,
    version: &str,
    root: &str,
    chunking: ChunkingConfig,
) -> Result<Vec<PreparedDocument>, ArchiveError> {
    let prefix = format!("{root}/");
    let parser = DocumentParser;
    let mut documents = Vec::with_capacity(page_names.len());
    for name in page_names {
        let relative_path = name
            .strip_prefix(&prefix)
            .ok_or(ArchiveError::MissingLibraryRoot)?;
        let entry = archive
            .by_name(name)
            .map_err(|_| ArchiveError::Invalid("rustdoc page is unreadable".to_string()))?;
        let capacity = usize::try_from(entry.size())
            .map_err(|_| ArchiveError::Invalid("page size is out of range".to_string()))?;
        let mut raw_bytes = Vec::with_capacity(capacity);
        entry
            .take(MAX_PAGE_BYTES + 1)
            .read_to_end(&mut raw_bytes)
            .map_err(|_| ArchiveError::Invalid("rustdoc page decompression failed".to_string()))?;
        if raw_bytes.len() as u64 > MAX_PAGE_BYTES {
            return Err(ArchiveError::Invalid(
                "rustdoc page exceeds the per-page size limit".to_string(),
            ));
        }
        let raw_content = String::from_utf8_lossy(&raw_bytes).into_owned();
        if raw_content.trim().is_empty() {
            continue;
        }
        let fallback_title = relative_path
            .rsplit('/')
            .next()
            .and_then(|filename| filename.strip_suffix(".html"))
            .filter(|name| !name.is_empty())
            .unwrap_or(root)
            .replace(['_', '-'], " ");
        let source_url = rustdoc_page_url(package, version, root, relative_path)?;
        let raw_document = RawDocument {
            source_url,
            format: DocumentFormat::Html,
            content: raw_content,
            title_hint: None,
            fallback_title,
        };
        let parsed = parser
            .process(&raw_document)
            .map_err(|_| ArchiveError::Processing)?;
        let chunks = chunk_document(&parsed, &chunking);
        if chunks.is_empty() || parsed.normalized_content.trim().is_empty() {
            continue;
        }
        documents.push(PreparedDocument {
            source_url: raw_document.source_url,
            format: DocumentFormat::Html,
            raw_content: raw_document.content,
            title: parsed.title,
            normalized_content: parsed.normalized_content,
            chunks,
            processing_fingerprint: chunking.fingerprint(),
        });
    }
    if documents.is_empty() {
        return Err(ArchiveError::NoPages);
    }
    Ok(documents)
}

fn has_html_extension(path: &str) -> bool {
    path.rsplit_once('.')
        .is_some_and(|(_, extension)| extension.eq_ignore_ascii_case("html"))
}

fn rustdoc_page_url(
    package: &str,
    version: &str,
    library: &str,
    relative_path: &str,
) -> Result<String, ArchiveError> {
    let mut url = Url::parse("https://docs.rs/")
        .map_err(|_| ArchiveError::Invalid("cannot construct canonical docs.rs URL".to_string()))?;
    let mut segments = url.path_segments_mut().map_err(|()| {
        ArchiveError::Invalid("cannot construct canonical docs.rs URL".to_string())
    })?;
    segments.push(package);
    segments.push(version);
    segments.push(library);
    for segment in relative_path.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(ArchiveError::Invalid(
                "unsafe rustdoc page path".to_string(),
            ));
        }
        segments.push(segment);
    }
    drop(segments);
    Ok(url.to_string())
}

fn is_rust_identifier(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        && value
            .as_bytes()
            .first()
            .is_some_and(|first| first.is_ascii_alphabetic() || *first == b'_')
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::write::SimpleFileOptions;

    fn archive(entries: &[(&str, &str)]) -> Vec<u8> {
        let cursor = Cursor::new(Vec::new());
        let mut writer = zip::ZipWriter::new(cursor);
        for (name, body) in entries {
            writer
                .start_file(*name, SimpleFileOptions::default())
                .unwrap();
            writer.write_all(body.as_bytes()).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    #[test]
    fn validates_requested_archive_filename() {
        assert!(
            validate_archive_filename(
                Some("attachment; filename=\"rustdoc-tokio-1.40.0.zip\""),
                "tokio",
                "1.40.0"
            )
            .is_ok()
        );
        assert!(
            validate_archive_filename(
                Some("attachment; filename=\"rustdoc-tokio-1.41.0.zip\""),
                "tokio",
                "1.40.0"
            )
            .is_err()
        );
    }

    #[test]
    fn parses_rustdoc_pages_without_extracting_paths_to_disk() {
        let archive = archive(&[
            (
                "tokio/all.html",
                "<html><head><title>tokio - Rust</title></head><body><main><h1>All Items</h1><p>Tokio provides asynchronous runtime components.</p></main></body></html>",
            ),
            (
                "tokio/runtime/index.html",
                "<html><body><nav>sidebar noise</nav><main><h1>Runtime</h1><p>The <code>Runtime</code> manages asynchronous tasks.</p></main></body></html>",
            ),
            (
                "x86_64-unknown-linux-gnu/tokio/all.html",
                "<html><body><main><h1>Target copy</h1></main></body></html>",
            ),
        ]);
        let documents =
            parse_docs_archive(&archive, "tokio", "1.40.0", &ChunkingConfig::default()).unwrap();
        assert_eq!(documents.len(), 2);
        assert!(documents.iter().all(|document| {
            document
                .source_url
                .starts_with("https://docs.rs/tokio/1.40.0/tokio/")
        }));
        assert!(documents.iter().any(|document| {
            document.source_url.ends_with("runtime/index.html")
                && document.normalized_content.contains("manages")
                && document.normalized_content.contains("asynchronous tasks")
                && !document.normalized_content.contains("sidebar noise")
        }));
    }

    #[test]
    fn rejects_archive_paths_and_ambiguous_library_roots() {
        let traversal = archive(&[("../tokio/all.html", "<main>bad</main>")]);
        assert!(
            parse_docs_archive(&traversal, "tokio", "1.40.0", &ChunkingConfig::default()).is_err()
        );
        let ambiguous = archive(&[
            ("first/all.html", "<main>first</main>"),
            ("second/all.html", "<main>second</main>"),
        ]);
        assert!(matches!(
            parse_docs_archive(&ambiguous, "other", "1.0.0", &ChunkingConfig::default()),
            Err(ArchiveError::MissingLibraryRoot)
        ));
    }
}
