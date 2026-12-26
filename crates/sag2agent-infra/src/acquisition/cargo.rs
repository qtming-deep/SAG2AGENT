//! Cargo workspace and lockfile resolver.
//!
//! Resolution is limited to the requested project root. Workspace members are expanded only from
//! that root, symlinked members and parent traversals are rejected, and the lockfile is never
//! rewritten. The lockfile is authoritative for an installed dependency version.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

use semver::{Version, VersionReq};
use toml::Value as TomlValue;

const MAX_MANIFEST_BYTES: u64 = 2 * 1024 * 1024;
const MAX_LOCKFILE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_WORKSPACE_MEMBERS: usize = 512;

/// A crate selected from the project's Cargo manifest and lockfile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedCrate {
    /// Canonical package name from Cargo.lock.
    pub package_name: String,
    /// Dependency key used in the project's manifest, when this is a dependency.
    pub dependency_alias: Option<String>,
    /// Exact version recorded by Cargo.lock.
    pub version: String,
    /// Whether this is a normal direct dependency of a workspace package.
    pub direct: bool,
    /// Whether selection came from a unique name mentioned in the query.
    pub inferred_from_query: bool,
}

/// Cargo project inspection and exact dependency resolution.
#[derive(Debug, Default, Clone, Copy)]
pub struct CargoProjectResolver;

impl CargoProjectResolver {
    /// Resolve a dependency against manifests and the in-root Cargo.lock.
    ///
    /// An explicit name can match a renamed dependency alias, package name, or a transitive
    /// crates.io package. Without an explicit name, only normal direct dependencies are inferred;
    /// a unique name in the query wins, otherwise a single available direct dependency is required.
    ///
    /// # Errors
    ///
    /// Returns a clear error for an invalid/out-of-bound root, missing or invalid lockfile,
    /// unsupported workspace pattern, missing crate, or multiple plausible exact versions.
    pub fn resolve(
        &self,
        project_root: &Path,
        requested_library: Option<&str>,
        query: &str,
    ) -> Result<ResolvedCrate, String> {
        self.resolve_for_version(project_root, requested_library, None, query)
    }

    /// Resolve a dependency and use an explicit version or `SemVer` requirement to filter lockfile entries.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid/out-of-bound root, malformed manifests or lockfile,
    /// unsupported workspace patterns, an invalid requirement, no matching package, or ambiguity.
    pub fn resolve_for_version(
        &self,
        project_root: &Path,
        requested_library: Option<&str>,
        requested_version: Option<&str>,
        query: &str,
    ) -> Result<ResolvedCrate, String> {
        let version_filter = VersionFilter::parse(requested_version)?;
        let root = canonical_project_root(project_root)?;
        let root_manifest = read_bounded_text(&root, &root.join("Cargo.toml"), MAX_MANIFEST_BYTES)?;
        let root_value = parse_toml(&root_manifest, "Cargo.toml")?;
        let lock_contents = read_bounded_text(&root, &root.join("Cargo.lock"), MAX_LOCKFILE_BYTES)
            .map_err(|error| {
                format!("Cargo.lock must exist inside the authorized project root: {error}")
            })?;
        let locked_packages = parse_locked_packages(&parse_toml(&lock_contents, "Cargo.lock")?)?;
        let direct_dependencies = load_direct_dependencies(&root, &root_value, &locked_packages)?;

        if let Some(requested) = requested_library
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            let direct_matches = direct_dependencies
                .iter()
                .filter(|candidate| {
                    candidate.dependency.alias.eq_ignore_ascii_case(requested)
                        || candidate
                            .dependency
                            .package_name
                            .eq_ignore_ascii_case(requested)
                })
                .collect::<Vec<_>>();
            if !direct_matches.is_empty() {
                return choose_direct(requested, direct_matches, false, &version_filter);
            }
            let transitive = locked_packages
                .iter()
                .filter(|package| {
                    package.name.eq_ignore_ascii_case(requested)
                        && is_crates_io(package.source.as_deref())
                })
                .map(|package| ResolvedCrate {
                    package_name: package.name.clone(),
                    dependency_alias: None,
                    version: package.version.to_string(),
                    direct: false,
                    inferred_from_query: false,
                })
                .collect::<Vec<_>>();
            return choose_unique(requested, transitive, false, &version_filter);
        }

        let query_matches = direct_dependencies
            .iter()
            .filter(|candidate| {
                candidate.dependency.kind == DependencyKind::Normal
                    && contains_name(query, &candidate.dependency.alias)
            })
            .collect::<Vec<_>>();
        if !query_matches.is_empty() {
            return choose_direct("query", query_matches, true, &version_filter);
        }

        let mut unique = BTreeMap::new();
        for candidate in direct_dependencies {
            if !is_crates_io(candidate.dependency.source.as_deref()) {
                continue;
            }
            for version in candidate.versions {
                unique.insert(
                    (candidate.dependency.package_name.clone(), version.clone()),
                    ResolvedCrate {
                        package_name: candidate.dependency.package_name.clone(),
                        dependency_alias: Some(candidate.dependency.alias.clone()),
                        version,
                        direct: true,
                        inferred_from_query: false,
                    },
                );
            }
        }
        choose_unique(
            "project dependencies",
            unique.into_values().collect(),
            false,
            &version_filter,
        )
    }
}

fn load_direct_dependencies(
    root: &Path,
    root_value: &TomlValue,
    locked_packages: &[LockedPackage],
) -> Result<Vec<DirectDependency>, String> {
    let workspace_dependencies = root_value
        .get("workspace")
        .and_then(|value| value.get("dependencies"))
        .and_then(TomlValue::as_table);
    let package_manifests = workspace_manifests(root, root_value)?;
    let mut direct_dependencies = Vec::new();
    for path in &package_manifests {
        let content = read_bounded_text(root, path, MAX_MANIFEST_BYTES)?;
        let value = parse_toml(&content, "workspace member Cargo.toml")?;
        let package = value
            .get("package")
            .and_then(TomlValue::as_table)
            .ok_or_else(|| format!("workspace member has no [package]: {}", path.display()))?;
        let package_name = package
            .get("name")
            .and_then(TomlValue::as_str)
            .ok_or_else(|| format!("workspace member has no package.name: {}", path.display()))?;
        let package_version = package_version(package, root_value)?;
        let lock_package = locked_packages.iter().find(|locked| {
            locked.name == package_name
                && locked.version.to_string() == package_version
                && locked.source.is_none()
        });
        let Some(lock_package) = lock_package else {
            return Err(format!(
                "workspace package {package_name}@{package_version} is not present in the in-root Cargo.lock"
            ));
        };
        let dependencies = package_dependencies(&value, workspace_dependencies)?;
        for dependency in dependencies {
            if dependency.kind == DependencyKind::Normal {
                let versions =
                    resolve_locked_dependency(&dependency, lock_package, locked_packages);
                direct_dependencies.push(DirectDependency {
                    dependency,
                    versions,
                });
            }
        }
    }
    Ok(direct_dependencies)
}

#[derive(Debug, Clone)]
enum VersionFilter {
    Any,
    Exact(String),
    Requirement(semver::VersionReq),
}

impl VersionFilter {
    fn parse(requested: Option<&str>) -> Result<Self, String> {
        let Some(value) = requested.map(str::trim).filter(|value| !value.is_empty()) else {
            return Ok(Self::Any);
        };
        if value.eq_ignore_ascii_case("latest") {
            return Ok(Self::Any);
        }
        if semver::Version::parse(value).is_ok() {
            return Ok(Self::Exact(value.to_string()));
        }
        semver::VersionReq::parse(value)
            .map(Self::Requirement)
            .map_err(|_| {
                format!("version '{value}' is not a valid exact version or SemVer requirement")
            })
    }

    fn matches(&self, version: &str) -> bool {
        match self {
            Self::Any => true,
            Self::Exact(expected) => expected == version,
            Self::Requirement(requirement) => semver::Version::parse(version)
                .is_ok_and(|candidate| requirement.matches(&candidate)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DependencyKind {
    Normal,
    Dev,
    Build,
}

#[derive(Debug, Clone)]
struct ManifestDependency {
    alias: String,
    package_name: String,
    requirement: Option<String>,
    source: Option<String>,
    kind: DependencyKind,
}

struct DirectDependency {
    dependency: ManifestDependency,
    versions: Vec<String>,
}

struct LockedPackage {
    name: String,
    version: Version,
    source: Option<String>,
    dependencies: Vec<LockDependency>,
}

struct LockDependency {
    alias: Option<String>,
    package_name: String,
    version: Option<Version>,
}

fn canonical_project_root(path: &Path) -> Result<PathBuf, String> {
    let root = fs::canonicalize(path)
        .map_err(|error| format!("cannot resolve project root {}: {error}", path.display()))?;
    if !root.is_dir() {
        return Err("project_root must be a directory".to_string());
    }
    let manifest = root.join("Cargo.toml");
    if !manifest.is_file() {
        return Err(format!(
            "project root has no Cargo.toml: {}",
            root.display()
        ));
    }
    Ok(root)
}

fn read_bounded_text(root: &Path, path: &Path, maximum_bytes: u64) -> Result<String, String> {
    let canonical = fs::canonicalize(path)
        .map_err(|error| format!("cannot resolve {}: {error}", path.display()))?;
    if !canonical.starts_with(root) {
        return Err(format!(
            "path escapes authorized project root: {}",
            path.display()
        ));
    }
    let metadata = fs::metadata(&canonical)
        .map_err(|error| format!("cannot inspect {}: {error}", path.display()))?;
    if !metadata.is_file() || metadata.len() > maximum_bytes {
        return Err(format!(
            "file is not regular or exceeds the {maximum_bytes}-byte limit"
        ));
    }
    fs::read_to_string(canonical)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))
}

fn parse_toml(source: &str, label: &str) -> Result<TomlValue, String> {
    toml::from_str(source).map_err(|error| format!("invalid {label}: {error}"))
}

fn workspace_manifests(root: &Path, root_manifest: &TomlValue) -> Result<Vec<PathBuf>, String> {
    let mut manifests = BTreeSet::new();
    if root_manifest.get("package").is_some() {
        manifests.insert(root.join("Cargo.toml"));
    }
    let Some(workspace) = root_manifest.get("workspace").and_then(TomlValue::as_table) else {
        if manifests.is_empty() {
            return Err("Cargo.toml must define [package] or [workspace]".to_string());
        }
        return Ok(manifests.into_iter().collect());
    };
    // 虚拟 workspace 允许省略 `members`（此时仅根目录自身参与解析），
    // 同时存在 `[package]` 时也不需要显式 `members`。
    let members = workspace.get("members").and_then(TomlValue::as_array);
    let excluded = workspace
        .get("exclude")
        .and_then(TomlValue::as_array)
        .into_iter()
        .flatten()
        .filter_map(TomlValue::as_str)
        .collect::<Vec<_>>();
    for member in members.into_iter().flatten().filter_map(TomlValue::as_str) {
        for path in expand_member_pattern(root, member)? {
            let relative = path
                .strip_prefix(root)
                .map_err(|_| "workspace member escaped project root".to_string())?
                .to_string_lossy()
                .replace('\\', "/");
            if excluded
                .iter()
                .any(|pattern| wildcard_match(pattern, &relative))
            {
                continue;
            }
            if manifests.len() >= MAX_WORKSPACE_MEMBERS {
                return Err(format!(
                    "workspace exceeds {MAX_WORKSPACE_MEMBERS} packages"
                ));
            }
            let manifest = path.join("Cargo.toml");
            let canonical = fs::canonicalize(&manifest).map_err(|error| {
                format!(
                    "cannot resolve workspace member {}: {error}",
                    manifest.display()
                )
            })?;
            if !canonical.starts_with(root) {
                return Err(format!(
                    "workspace member escapes project root: {}",
                    manifest.display()
                ));
            }
            if !canonical.is_file() {
                return Err(format!(
                    "workspace member has no Cargo.toml: {}",
                    manifest.display()
                ));
            }
            manifests.insert(canonical);
        }
    }
    if manifests.is_empty() {
        return Err("Cargo workspace has no package members inside project_root".to_string());
    }
    Ok(manifests.into_iter().collect())
}

fn expand_member_pattern(root: &Path, pattern: &str) -> Result<Vec<PathBuf>, String> {
    let pattern_path = Path::new(pattern);
    if pattern_path.components().any(|component| {
        matches!(
            component,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    }) {
        return Err(format!(
            "workspace member path escapes project root: {pattern}"
        ));
    }
    let segments = pattern_path
        .components()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    if segments.is_empty() || segments.iter().any(|segment| segment == "**") {
        return Err(format!("unsupported workspace member pattern: {pattern}"));
    }
    let mut paths = vec![root.to_path_buf()];
    for segment in segments {
        let mut next = Vec::new();
        for path in paths {
            if segment.contains('*') || segment.contains('?') {
                for entry in fs::read_dir(&path).map_err(|error| {
                    format!(
                        "cannot list workspace directory {}: {error}",
                        path.display()
                    )
                })? {
                    let entry = entry
                        .map_err(|error| format!("cannot inspect workspace member: {error}"))?;
                    let file_type = entry
                        .file_type()
                        .map_err(|error| format!("cannot inspect workspace member: {error}"))?;
                    if file_type.is_symlink() || !file_type.is_dir() {
                        continue;
                    }
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if wildcard_match(&segment, &name) {
                        next.push(entry.path());
                    }
                }
            } else {
                let child = path.join(&segment);
                let metadata = fs::symlink_metadata(&child).map_err(|error| {
                    format!(
                        "cannot inspect workspace member {}: {error}",
                        child.display()
                    )
                })?;
                if metadata.file_type().is_symlink() {
                    return Err(format!(
                        "workspace member may not be a symlink: {}",
                        child.display()
                    ));
                }
                if metadata.is_dir() {
                    next.push(child);
                }
            }
        }
        paths = next;
    }
    if paths.is_empty() {
        return Err(format!(
            "workspace member pattern matched no directories: {pattern}"
        ));
    }
    Ok(paths)
}

fn wildcard_match(pattern: &str, value: &str) -> bool {
    let pattern = pattern.as_bytes();
    let value = value.as_bytes();
    let (mut p, mut v, mut star, mut retry) = (0, 0, None, 0);
    while v < value.len() {
        if p < pattern.len() && (pattern[p] == b'?' || pattern[p] == value[v]) {
            p += 1;
            v += 1;
        } else if p < pattern.len() && pattern[p] == b'*' {
            star = Some(p);
            p += 1;
            retry = v;
        } else if let Some(star_position) = star {
            p = star_position + 1;
            retry += 1;
            v = retry;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == b'*' {
        p += 1;
    }
    p == pattern.len()
}

fn package_version(package: &toml::Table, root: &TomlValue) -> Result<String, String> {
    let version = package
        .get("version")
        .and_then(TomlValue::as_str)
        .filter(|version| *version != "workspace")
        .or_else(|| {
            package
                .get("version")
                .and_then(TomlValue::as_table)
                .and_then(|value| value.get("workspace"))
                .and_then(TomlValue::as_bool)
                .filter(|inherited| *inherited)
                .and_then(|_| root.get("workspace"))
                .and_then(|workspace| workspace.get("package"))
                .and_then(|package| package.get("version"))
                .and_then(TomlValue::as_str)
        })
        .ok_or_else(|| {
            "workspace package version is not a string or workspace-inherited".to_string()
        })?;
    Version::parse(version)
        .map(|version| version.to_string())
        .map_err(|error| format!("invalid workspace package version {version}: {error}"))
}

fn package_dependencies(
    manifest: &TomlValue,
    workspace_dependencies: Option<&toml::map::Map<String, TomlValue>>,
) -> Result<Vec<ManifestDependency>, String> {
    let mut dependencies = Vec::new();
    collect_dependency_table(
        manifest.get("dependencies"),
        DependencyKind::Normal,
        workspace_dependencies,
        &mut dependencies,
    )?;
    collect_dependency_table(
        manifest.get("dev-dependencies"),
        DependencyKind::Dev,
        workspace_dependencies,
        &mut dependencies,
    )?;
    collect_dependency_table(
        manifest.get("build-dependencies"),
        DependencyKind::Build,
        workspace_dependencies,
        &mut dependencies,
    )?;
    if let Some(targets) = manifest.get("target").and_then(TomlValue::as_table) {
        for target in targets.values().filter_map(TomlValue::as_table) {
            collect_dependency_table(
                target.get("dependencies"),
                DependencyKind::Normal,
                workspace_dependencies,
                &mut dependencies,
            )?;
            collect_dependency_table(
                target.get("dev-dependencies"),
                DependencyKind::Dev,
                workspace_dependencies,
                &mut dependencies,
            )?;
            collect_dependency_table(
                target.get("build-dependencies"),
                DependencyKind::Build,
                workspace_dependencies,
                &mut dependencies,
            )?;
        }
    }
    Ok(dependencies)
}

fn collect_dependency_table(
    table: Option<&TomlValue>,
    kind: DependencyKind,
    workspace_dependencies: Option<&toml::map::Map<String, TomlValue>>,
    output: &mut Vec<ManifestDependency>,
) -> Result<(), String> {
    let Some(table) = table.and_then(TomlValue::as_table) else {
        return Ok(());
    };
    for (alias, specification) in table {
        let is_workspace = specification
            .get("workspace")
            .and_then(TomlValue::as_bool)
            .unwrap_or(false);
        let inherited = if is_workspace {
            Some(
                workspace_dependencies
                    .and_then(|dependencies| dependencies.get(alias))
                    .ok_or_else(|| format!("workspace dependency {alias} is missing"))?,
            )
        } else {
            None
        };
        let package_name = inherited
            .and_then(|value| value.get("package"))
            .or_else(|| specification.get("package"))
            .and_then(TomlValue::as_str)
            .unwrap_or(alias)
            .to_string();
        let requirement = inherited
            .and_then(|value| {
                value
                    .get("version")
                    .and_then(TomlValue::as_str)
                    .or_else(|| value.as_str())
            })
            .or_else(|| specification.get("version").and_then(TomlValue::as_str))
            .or_else(|| specification.as_str())
            .map(str::to_string);
        let source = inherited
            .and_then(|value| value.get("path"))
            .or_else(|| specification.get("path"))
            .map(|_| "path".to_string())
            .or_else(|| {
                inherited
                    .and_then(|value| value.get("git"))
                    .or_else(|| specification.get("git"))
                    .map(|_| "git".to_string())
            })
            .or_else(|| {
                inherited
                    .and_then(|value| value.get("registry"))
                    .or_else(|| specification.get("registry"))
                    .and_then(TomlValue::as_str)
                    .map(str::to_string)
            });
        output.push(ManifestDependency {
            alias: alias.clone(),
            package_name,
            requirement,
            source,
            kind,
        });
    }
    Ok(())
}

fn parse_locked_packages(lockfile: &TomlValue) -> Result<Vec<LockedPackage>, String> {
    let packages = lockfile
        .get("package")
        .and_then(TomlValue::as_array)
        .ok_or_else(|| "Cargo.lock has no package array".to_string())?;
    packages
        .iter()
        .map(|package| {
            let name = package
                .get("name")
                .and_then(TomlValue::as_str)
                .ok_or_else(|| "Cargo.lock package has no name".to_string())?
                .to_string();
            let version_text = package
                .get("version")
                .and_then(TomlValue::as_str)
                .ok_or_else(|| format!("Cargo.lock package {name} has no version"))?;
            let version = Version::parse(version_text)
                .map_err(|error| format!("invalid Cargo.lock version {version_text}: {error}"))?;
            let dependencies = package
                .get("dependencies")
                .and_then(TomlValue::as_array)
                .into_iter()
                .flatten()
                .filter_map(TomlValue::as_str)
                .map(parse_lock_dependency)
                .collect();
            Ok(LockedPackage {
                name,
                version,
                source: package
                    .get("source")
                    .and_then(TomlValue::as_str)
                    .map(str::to_string),
                dependencies,
            })
        })
        .collect()
}

fn parse_lock_dependency(text: &str) -> LockDependency {
    let mut parts = text.split_whitespace();
    let first = parts.next().unwrap_or_default();
    let (alias, package_name, version_part) = if let Some(alias) = first.strip_suffix(':') {
        (
            Some(alias.to_string()),
            parts.next().unwrap_or_default().to_string(),
            parts.next(),
        )
    } else if let Some((alias, package_name)) = first.split_once(':') {
        (
            Some(alias.to_string()),
            package_name.to_string(),
            parts.next(),
        )
    } else {
        (None, first.to_string(), parts.next())
    };
    let version = version_part.and_then(|value| Version::parse(value).ok());
    LockDependency {
        alias,
        package_name,
        version,
    }
}

fn resolve_locked_dependency(
    dependency: &ManifestDependency,
    owner: &LockedPackage,
    locked_packages: &[LockedPackage],
) -> Vec<String> {
    if !is_crates_io(dependency.source.as_deref()) {
        return Vec::new();
    }
    let requirement = dependency
        .requirement
        .as_deref()
        .and_then(|requirement| VersionReq::parse(requirement).ok());
    let references = owner
        .dependencies
        .iter()
        .filter(|reference| {
            reference.package_name == dependency.package_name
                && reference
                    .alias
                    .as_ref()
                    .is_none_or(|alias| alias == &dependency.alias)
        })
        .collect::<Vec<_>>();
    let mut matches = locked_packages
        .iter()
        .filter(|package| {
            package.name == dependency.package_name
                && is_crates_io(package.source.as_deref())
                && requirement
                    .as_ref()
                    .is_none_or(|requirement| requirement.matches(&package.version))
                && (references.is_empty()
                    || references.iter().any(|reference| {
                        reference
                            .version
                            .as_ref()
                            .is_none_or(|version| version == &package.version)
                    }))
        })
        .map(|package| package.version.to_string())
        .collect::<Vec<_>>();
    matches.sort_by(|left, right| Version::parse(left).ok().cmp(&Version::parse(right).ok()));
    matches.dedup();
    matches
}

fn is_crates_io(source: Option<&str>) -> bool {
    source.is_none_or(|source| {
        source.contains("github.com/rust-lang/crates.io-index")
            || source.contains("index.crates.io")
    })
}

fn contains_name(query: &str, name: &str) -> bool {
    let query = query.to_lowercase();
    let name = name.to_lowercase();
    query.match_indices(&name).any(|(offset, _)| {
        let before = query[..offset].chars().next_back();
        let after = query[offset + name.len()..].chars().next();
        before.is_none_or(|character| !character.is_alphanumeric() && character != '-')
            && after.is_none_or(|character| !character.is_alphanumeric() && character != '-')
    })
}

fn choose_direct(
    requested: &str,
    candidates: Vec<&DirectDependency>,
    inferred_from_query: bool,
    version_filter: &VersionFilter,
) -> Result<ResolvedCrate, String> {
    let mut resolved = Vec::new();
    for candidate in candidates {
        if !is_crates_io(candidate.dependency.source.as_deref()) {
            continue;
        }
        for version in &candidate.versions {
            if version_filter.matches(version) {
                resolved.push(ResolvedCrate {
                    package_name: candidate.dependency.package_name.clone(),
                    dependency_alias: Some(candidate.dependency.alias.clone()),
                    version: version.clone(),
                    direct: true,
                    inferred_from_query,
                });
            }
        }
    }
    choose_unique(requested, resolved, inferred_from_query, version_filter)
}

fn choose_unique(
    requested: &str,
    mut candidates: Vec<ResolvedCrate>,
    inferred_from_query: bool,
    version_filter: &VersionFilter,
) -> Result<ResolvedCrate, String> {
    candidates.retain(|candidate| version_filter.matches(&candidate.version));
    candidates.sort_by(|left, right| {
        (&left.package_name, &left.version, &left.dependency_alias).cmp(&(
            &right.package_name,
            &right.version,
            &right.dependency_alias,
        ))
    });
    candidates.dedup_by(|left, right| {
        left.package_name == right.package_name && left.version == right.version
    });
    match candidates.as_slice() {
        [candidate] => {
            let mut candidate = candidate.clone();
            candidate.inferred_from_query = inferred_from_query;
            Ok(candidate)
        }
        [] => Err(format!("no locked crates.io package matched {requested}")),
        _ => {
            let versions = candidates
                .iter()
                .map(|candidate| format!("{}@{}", candidate.package_name, candidate.version))
                .collect::<Vec<_>>()
                .join(", ");
            Err(format!(
                "crate resolution is ambiguous for {requested}: {versions}"
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_workspace_inherited_renamed_dependency_from_lockfile() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let package_directory = root.join("crates").join("app");
        fs::create_dir_all(&package_directory).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nresolver = \"3\"\nmembers = [\"crates/*\"]\n\n[workspace.dependencies]\nruntime = { package = \"tokio\", version = \"^1\" }\n",
        )
        .unwrap();
        fs::write(
            package_directory.join("Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\nruntime = { workspace = true }\n",
        )
        .unwrap();
        fs::write(
            root.join("Cargo.lock"),
            "version = 4\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\ndependencies = [\"tokio 1.40.0\"]\n\n[[package]]\nname = \"tokio\"\nversion = \"1.40.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\nchecksum = \"0000000000000000000000000000000000000000000000000000000000000000\"\n",
        )
        .unwrap();

        let resolved = CargoProjectResolver
            .resolve(root, Some("runtime"), "")
            .unwrap();

        assert_eq!(resolved.package_name, "tokio");
        assert_eq!(resolved.dependency_alias.as_deref(), Some("runtime"));
        assert_eq!(resolved.version, "1.40.0");
        assert!(resolved.direct);
    }

    #[test]
    fn explicit_version_filters_locked_versions_without_guessing() {
        let candidates = vec![
            ResolvedCrate {
                package_name: "tokio".to_string(),
                dependency_alias: Some("runtime".to_string()),
                version: "1.40.0".to_string(),
                direct: true,
                inferred_from_query: false,
            },
            ResolvedCrate {
                package_name: "tokio".to_string(),
                dependency_alias: Some("runtime".to_string()),
                version: "1.41.0".to_string(),
                direct: true,
                inferred_from_query: false,
            },
        ];
        let exact = choose_unique(
            "runtime",
            candidates.clone(),
            false,
            &VersionFilter::parse(Some("1.40.0")).unwrap(),
        )
        .unwrap();
        assert_eq!(exact.version, "1.40.0");
        assert!(
            choose_unique(
                "runtime",
                candidates.clone(),
                false,
                &VersionFilter::parse(Some("^1.40")).unwrap(),
            )
            .unwrap_err()
            .contains("ambiguous")
        );
        assert!(
            choose_unique(
                "runtime",
                candidates,
                false,
                &VersionFilter::parse(Some("^2.0")).unwrap(),
            )
            .unwrap_err()
            .contains("no locked")
        );
    }

    #[test]
    fn resolves_virtual_workspace_without_explicit_members() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\n\n[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\ntokio = \"=1.40.0\"\n",
        )
        .unwrap();
        fs::write(
            root.join("Cargo.lock"),
            "version = 4\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\ndependencies = [\"tokio\"]\n\n[[package]]\nname = \"tokio\"\nversion = \"1.40.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n",
        )
        .unwrap();
        let resolved = CargoProjectResolver
            .resolve_for_version(root, None, None, "tokio")
            .unwrap();
        assert_eq!(resolved.version, "1.40.0");
    }

    #[test]
    fn rejects_workspace_member_escape_before_reading_it() {
        let directory = tempfile::tempdir().unwrap();
        let error = expand_member_pattern(directory.path(), "../outside").unwrap_err();
        assert!(error.contains("escapes project root"));
    }

    #[test]
    fn wildcard_matching_handles_workspace_member_patterns() {
        assert!(wildcard_match("crates/*", "crates/tokio"));
        assert!(wildcard_match("tok?o", "tokio"));
        assert!(!wildcard_match("crates/*", "examples/tokio"));
    }

    #[test]
    fn lock_dependency_parser_preserves_renamed_alias_and_exact_version() {
        let dependency = parse_lock_dependency(
            "tokio_runtime: tokio 1.40.0 (registry+https://github.com/rust-lang/crates.io-index)",
        );
        assert_eq!(dependency.alias.as_deref(), Some("tokio_runtime"));
        assert_eq!(dependency.package_name, "tokio");
        assert_eq!(dependency.version.unwrap().to_string(), "1.40.0");
    }

    #[test]
    fn query_name_inference_requires_name_boundaries() {
        assert!(contains_name("Use tokio for async tasks", "tokio"));
        assert!(!contains_name("mytokiohelper", "tokio"));
    }

    #[test]
    fn dependency_resolution_does_not_guess_between_locked_versions() {
        let dependency = ManifestDependency {
            alias: "tokio".to_string(),
            package_name: "tokio".to_string(),
            requirement: Some("^1".to_string()),
            source: None,
            kind: DependencyKind::Normal,
        };
        let owner = LockedPackage {
            name: "app".to_string(),
            version: Version::parse("0.1.0").unwrap(),
            source: None,
            dependencies: vec![
                parse_lock_dependency("tokio 1.40.0"),
                parse_lock_dependency("tokio 1.41.0"),
            ],
        };
        let packages = vec![
            LockedPackage {
                name: "tokio".to_string(),
                version: Version::parse("1.40.0").unwrap(),
                source: Some("registry+https://github.com/rust-lang/crates.io-index".to_string()),
                dependencies: Vec::new(),
            },
            LockedPackage {
                name: "tokio".to_string(),
                version: Version::parse("1.41.0").unwrap(),
                source: Some("registry+https://github.com/rust-lang/crates.io-index".to_string()),
                dependencies: Vec::new(),
            },
        ];
        assert_eq!(
            resolve_locked_dependency(&dependency, &owner, &packages).len(),
            2
        );
    }
}
