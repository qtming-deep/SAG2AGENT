//! Trusted, bounded knowledge acquisition adapters.

pub mod cargo;
pub mod docs_rs;
pub mod http;
pub mod project;
pub mod registry;
pub mod registry_docs;
pub mod service;

pub use cargo::{CargoProjectResolver, ResolvedCrate};
pub use docs_rs::{ArchiveError, parse_docs_archive, validate_archive_filename};
pub use http::{HttpError, HttpResponse, SafeHttpClient, is_public_ip};
pub use project::{
    NpmProjectResolver, PythonProjectResolver, ResolvedDependency, detect_ecosystem,
    normalize_pep503, resolve_project_package,
};
pub use registry::{CratesIndexClient, CratesIndexError, sparse_index_path};
pub use registry_docs::{
    NPM_REGISTRY_HOST, PYPI_HOST, RegistryDocsError, parse_npm_metadata, parse_npm_tarball,
    parse_pypi_description, parse_pypi_metadata,
};
pub use service::{
    AcquisitionError, AcquisitionResult, AutomaticKnowledgeAcquirer, docs_rs_archive_url,
    source_url_for,
};
