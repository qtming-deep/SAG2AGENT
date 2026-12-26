//! npm 与 Python 项目锁文件精确依赖版本解析。
//!
//! 只读取项目根目录内的清单与锁文件，不执行任何外部命令或安装脚本；
//! 锁文件存在时以其记录的精确版本为唯一依据，绝不把 semver 范围当作精确版本。

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use semver::{Version, VersionReq};

const MAX_MANIFEST_BYTES: u64 = 4 * 1024 * 1024;
const MAX_LOCKFILE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_WORKSPACE_MEMBERS: usize = 512;

/// 从项目清单或锁文件解析出的精确依赖版本。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedDependency {
    /// 锁文件中记录的规范包名（npm 别名已还原真实包名；PyPI 已按 PEP 503 归一化）。
    pub package_name: String,
    /// 清单中使用的依赖键名（与真实包名不同时为非空）。
    pub dependency_alias: Option<String>,
    /// 锁文件记录的精确版本。
    pub version: String,
    /// 是否为清单直接声明的依赖。
    pub direct: bool,
}

/// 统一解析项目的精确包名与版本，返回规范 `(ecosystem, package_name, version)`。
///
/// 支持 `crates.io`、`npm`、`pypi`；未指定生态时根据项目根目录存在的清单推断。
///
/// # Errors
///
/// 生态不受支持或对应锁文件解析失败时返回错误说明。
pub fn resolve_project_package(
    requested_ecosystem: Option<&str>,
    project_root: &Path,
    requested_library: Option<&str>,
    requested_version: Option<&str>,
    query: &str,
) -> Result<(String, String, String), String> {
    let ecosystem = detect_ecosystem(requested_ecosystem, project_root)?;
    let (package_name, version) = match ecosystem.as_str() {
        "crates.io" => {
            let filter = requested_version
                .map(str::trim)
                .filter(|value| !value.is_empty() && !value.eq_ignore_ascii_case("latest"));
            let resolved = crate::acquisition::CargoProjectResolver.resolve_for_version(
                project_root,
                requested_library,
                filter,
                query,
            )?;
            (resolved.package_name, resolved.version)
        }
        "npm" => {
            let resolved = NpmProjectResolver.resolve(
                project_root,
                requested_library,
                requested_version,
                query,
            )?;
            (resolved.package_name, resolved.version)
        }
        "pypi" => {
            let resolved = PythonProjectResolver.resolve(
                project_root,
                requested_library,
                requested_version,
                query,
            )?;
            (resolved.package_name, resolved.version)
        }
        other => return Err(format!("unsupported project ecosystem '{other}'")),
    };
    Ok((ecosystem, package_name, version))
}

/// 根据显式生态或项目根目录清单文件推断规范生态。
///
/// # Errors
///
/// 显式生态字符串非法时返回错误。
pub fn detect_ecosystem(
    requested_ecosystem: Option<&str>,
    project_root: &Path,
) -> Result<String, String> {
    if let Some(explicit) = requested_ecosystem
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return sag2agent_core::domain::library::Ecosystem::parse(explicit)
            .map(|eco| eco.as_str().to_string())
            .map_err(|error| error.to_string());
    }
    if project_root.join("Cargo.toml").is_file() {
        return Ok("crates.io".to_string());
    }
    if project_root.join("package.json").is_file() {
        return Ok("npm".to_string());
    }
    if project_root.join("pyproject.toml").is_file()
        || fs::read_dir(project_root)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .any(|entry| {
                let name = entry.file_name().to_string_lossy().to_string();
                is_requirements_file(&name)
            })
    {
        return Ok("pypi".to_string());
    }
    Ok("crates.io".to_string())
}

/// PEP 503 包名归一化：转小写并将连续 `[-_.]` 归一化为单个 `-`。
#[must_use]
pub fn normalize_pep503(name: &str) -> String {
    let mut normalized = String::with_capacity(name.len());
    let mut in_separator = false;
    for ch in name.chars() {
        if matches!(ch, '-' | '_' | '.') {
            if !in_separator {
                normalized.push('-');
                in_separator = true;
            }
        } else {
            normalized.push(ch.to_ascii_lowercase());
            in_separator = false;
        }
    }
    normalized
}

fn validate_root(project_root: &Path) -> Result<PathBuf, String> {
    if project_root.as_os_str().is_empty() || !project_root.is_dir() {
        return Err("project_root does not exist or is not a directory".to_string());
    }
    fs::canonicalize(project_root).map_err(|_| "project_root cannot be canonicalized".to_string())
}

fn read_bounded(path: &Path, max_bytes: u64) -> Result<String, String> {
    let metadata = fs::metadata(path)
        .map_err(|_| format!("missing required project file {}", path.display()))?;
    if metadata.len() > max_bytes {
        return Err(format!(
            "project file {} exceeds the byte limit",
            path.display()
        ));
    }
    fs::read_to_string(path).map_err(|_| format!("cannot read {}", path.display()))
}

fn within_root(root: &Path, candidate: &Path) -> bool {
    fs::canonicalize(candidate).is_ok_and(|resolved| resolved.starts_with(root))
}

/// 判断文件名是否为 `requirements*.txt`（扩展名大小写不敏感）。
fn is_requirements_file(name: &str) -> bool {
    name.starts_with("requirements")
        && Path::new(name)
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("txt"))
}

/// 从锁文件记录中筛出匹配请求的 npm 依赖候选：`(真实包名, alias, 版本, 是否直接依赖)`。
fn collect_npm_candidates(
    locked: &BTreeMap<String, BTreeSet<String>>,
    declared: &BTreeMap<String, String>,
    explicit: Option<&str>,
    lower_query: &str,
) -> Vec<(String, Option<String>, String, bool)> {
    // 从锁定键或 package-lock 记录中解析真实包名：alias 映射优先来自清单中的 `npm:` 说明。
    let mut candidates: Vec<(String, Option<String>, String, bool)> = Vec::new();
    for (key, versions) in locked {
        let real_name = alias_target(declared, key).unwrap_or_else(|| key.clone());
        let alias = (key != &real_name).then(|| key.clone());
        let direct = declared.contains_key(key);
        let matches_name = match explicit {
            Some(name) => {
                key.eq_ignore_ascii_case(name)
                    || real_name.eq_ignore_ascii_case(name)
                    || declared
                        .get(key)
                        .and_then(|spec| spec.strip_prefix("npm:"))
                        .and_then(|rest| {
                            rest.rfind('@')
                                .map(|at| rest[..at].to_string())
                                .or(Some(rest.to_string()))
                        })
                        .is_some_and(|aliased| aliased.eq_ignore_ascii_case(name))
            }
            None => {
                direct
                    && real_name.len() >= 3
                    && query_words_match(lower_query, &real_name.to_ascii_lowercase())
            }
        };
        if !matches_name {
            continue;
        }
        for version in versions {
            candidates.push((real_name.clone(), alias.clone(), version.clone(), direct));
        }
    }
    candidates
}

/// npm 项目（`package.json` + `package-lock.json` / `pnpm-lock.yaml` / `yarn.lock`）解析器。
#[derive(Debug, Default, Clone, Copy)]
pub struct NpmProjectResolver;

impl NpmProjectResolver {
    /// 解析项目依赖的精确版本。
    ///
    /// # Errors
    ///
    /// 清单或锁文件非法、依赖未锁定、显式版本过滤无匹配，或锁定多个精确版本时返回错误。
    pub fn resolve(
        &self,
        project_root: &Path,
        requested_library: Option<&str>,
        requested_version: Option<&str>,
        query: &str,
    ) -> Result<ResolvedDependency, String> {
        let root = validate_root(project_root)?;
        let manifest_text = read_bounded(&root.join("package.json"), MAX_MANIFEST_BYTES)?;
        let manifest: serde_json::Value = serde_json::from_str(&manifest_text)
            .map_err(|_| "package.json is not valid JSON".to_string())?;
        let mut declared = BTreeMap::<String, String>::new();
        collect_package_deps(&manifest, &mut declared);
        for member in workspace_members(&root, &manifest) {
            if let Ok(text) = read_bounded(&member.join("package.json"), MAX_MANIFEST_BYTES)
                && let Ok(value) = serde_json::from_str::<serde_json::Value>(&text)
            {
                collect_package_deps(&value, &mut declared);
            }
        }

        let lock_path = ["package-lock.json", "pnpm-lock.yaml", "yarn.lock"]
            .iter()
            .map(|name| root.join(name))
            .find(|path| path.is_file())
            .ok_or_else(|| {
                "no npm lockfile found (expected package-lock.json, pnpm-lock.yaml, or yarn.lock)"
                    .to_string()
            })?;
        let lock_name = lock_path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        let lock_text = read_bounded(&lock_path, MAX_LOCKFILE_BYTES)?;
        // 锁定键：包在依赖图中的位置键 -> 记录版本列表。
        let mut locked: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        match lock_name {
            "package-lock.json" => parse_npm_package_lock(&lock_text, &mut locked)?,
            "pnpm-lock.yaml" => parse_pnpm_lock(&lock_text, &mut locked)?,
            _ => parse_yarn_lock(&lock_text, &mut locked)?,
        }

        let explicit = requested_library.map(str::trim).filter(|v| !v.is_empty());
        let lower_query = query.to_ascii_lowercase();
        let mut candidates = collect_npm_candidates(&locked, &declared, explicit, &lower_query);
        let req = parse_semver_filter(requested_version)?;
        candidates.retain(|(_, _, version, _)| {
            req.as_ref()
                .is_none_or(|filter| version_matches_req(version, filter))
        });
        candidates.sort();
        candidates.dedup();
        if candidates.is_empty() {
            return Err(format!(
                "no locked npm dependency '{}' matching '{}'",
                requested_library.unwrap_or("<inferred>"),
                requested_version.unwrap_or("*")
            ));
        }
        let names: BTreeSet<&str> = candidates.iter().map(|item| item.0.as_str()).collect();
        if names.len() != 1 {
            return Err(format!(
                "multiple npm dependencies match ({}); pass an explicit library name",
                names.into_iter().collect::<Vec<_>>().join(", ")
            ));
        }
        let versions: BTreeSet<&str> = candidates.iter().map(|item| item.2.as_str()).collect();
        if versions.len() != 1 {
            return Err(format!(
                "npm dependency has multiple locked versions: {}; pass an exact version",
                versions.into_iter().collect::<Vec<_>>().join(", ")
            ));
        }
        let (package_name, dependency_alias, version, direct) = candidates.remove(0);
        Ok(ResolvedDependency {
            package_name,
            dependency_alias,
            version,
            direct,
        })
    }
}

fn query_words_match(lower_query: &str, needle: &str) -> bool {
    if let Some(name) = needle
        .strip_prefix('@')
        .and_then(|s| s.split('/').next_back())
        && query_words_match(lower_query, name)
    {
        return true;
    }
    lower_query
        .split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '-' && ch != '@' && ch != '/')
        .any(|word| word == needle)
}

fn version_matches_req(version: &str, req: &VersionReq) -> bool {
    if let Ok(parsed) = Version::parse(version) {
        return req.matches(&parsed);
    }
    false
}

fn parse_semver_filter(raw: Option<&str>) -> Result<Option<VersionReq>, String> {
    let Some(raw) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    if raw.eq_ignore_ascii_case("latest") {
        return Ok(None);
    }
    let text = if raw
        .chars()
        .all(|ch| ch.is_ascii_digit() || matches!(ch, '.' | '-' | '+'))
    {
        format!("={raw}")
    } else {
        raw.to_string()
    };
    VersionReq::parse(&text)
        .map(Some)
        .map_err(|_| format!("'{raw}' is not a valid semver requirement"))
}

fn collect_package_deps(manifest: &serde_json::Value, declared: &mut BTreeMap<String, String>) {
    for section in [
        "dependencies",
        "devDependencies",
        "optionalDependencies",
        "peerDependencies",
    ] {
        if let Some(object) = manifest.get(section).and_then(|value| value.as_object()) {
            for (name, spec) in object {
                if let Some(spec) = spec.as_str() {
                    declared
                        .entry(name.clone())
                        .or_insert_with(|| spec.to_string());
                }
            }
        }
    }
}

fn alias_target(declared: &BTreeMap<String, String>, key: &str) -> Option<String> {
    let spec = declared.get(key)?;
    let rest = spec.strip_prefix("npm:")?;
    let end = if let Some(after_at) = rest.strip_prefix('@') {
        after_at.find('@').map_or(rest.len(), |index| index + 1)
    } else {
        rest.find('@').unwrap_or(rest.len())
    };
    let name = &rest[..end];
    (!name.is_empty()).then(|| name.to_string())
}

fn workspace_members(root: &Path, manifest: &serde_json::Value) -> Vec<PathBuf> {
    let patterns: Vec<String> = manifest
        .get("workspaces")
        .and_then(|workspaces| {
            workspaces.as_array().cloned().or_else(|| {
                workspaces
                    .get("packages")
                    .and_then(|packages| packages.as_array().cloned())
            })
        })
        .into_iter()
        .flatten()
        .filter_map(|value| value.as_str().map(ToString::to_string))
        .collect();
    let mut members = Vec::new();
    for pattern in patterns {
        if pattern.starts_with('/') || pattern.contains("..") || pattern.contains('\\') {
            continue;
        }
        let candidate = root.join(&pattern);
        if pattern.ends_with("/*") {
            let parent = root.join(pattern.trim_end_matches("/*"));
            if let Ok(entries) = fs::read_dir(parent) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.is_dir()
                        && path.join("package.json").is_file()
                        && within_root(root, &path)
                        && !members.contains(&path)
                    {
                        members.push(path);
                    }
                    if members.len() >= MAX_WORKSPACE_MEMBERS {
                        return members;
                    }
                }
            }
        } else if candidate.join("package.json").is_file() && within_root(root, &candidate) {
            members.push(candidate);
        }
    }
    members
}

fn insert_locked(locked: &mut BTreeMap<String, BTreeSet<String>>, key: &str, version: &str) {
    if !version.is_empty() && !version.starts_with("link:") && !version.starts_with("workspace:") {
        locked
            .entry(key.to_string())
            .or_default()
            .insert(version.to_string());
    }
}

fn parse_npm_package_lock(
    text: &str,
    locked: &mut BTreeMap<String, BTreeSet<String>>,
) -> Result<(), String> {
    let value: serde_json::Value = serde_json::from_str(text)
        .map_err(|_| "package-lock.json is not valid JSON".to_string())?;
    if let Some(packages) = value
        .get("packages")
        .and_then(|packages| packages.as_object())
    {
        let mut root_level = BTreeMap::<String, BTreeSet<String>>::new();
        let mut nested = BTreeMap::<String, BTreeSet<String>>::new();
        for (location, entry) in packages {
            let Some(name_start) = location.rfind("node_modules/") else {
                continue;
            };
            let key = &location[name_start + "node_modules/".len()..];
            if key.is_empty() || key.contains("node_modules") {
                continue;
            }
            if let Some(version) = entry.get("version").and_then(|v| v.as_str()) {
                let target = if location.starts_with("node_modules/")
                    && !location["node_modules/".len()..].contains("node_modules/")
                {
                    &mut root_level
                } else {
                    &mut nested
                };
                insert_locked(target, key, version);
            }
        }
        // 项目根目录的 Node 解析以顶层 `node_modules/<name>` 为准；仅在没有顶层条目时回退嵌套版本。
        for (key, versions) in root_level {
            for version in versions {
                insert_locked(locked, &key, &version);
            }
        }
        for (key, versions) in nested {
            if locked.contains_key(&key) {
                continue;
            }
            for version in versions {
                insert_locked(locked, &key, &version);
            }
        }
    }
    if locked.is_empty()
        && let Some(dependencies) = value.get("dependencies").and_then(|d| d.as_object())
    {
        for (key, entry) in dependencies {
            if let Some(version) = entry.get("version").and_then(|v| v.as_str()) {
                insert_locked(locked, key, version);
            }
        }
    }
    if locked.is_empty() {
        return Err("package-lock.json contains no locked packages".to_string());
    }
    Ok(())
}

fn parse_pnpm_lock(
    text: &str,
    locked: &mut BTreeMap<String, BTreeSet<String>>,
) -> Result<(), String> {
    let value: serde_json::Value =
        noyalib::from_str(text).map_err(|_| "pnpm-lock.yaml is not valid YAML".to_string())?;
    let mut found_section = false;
    for section in ["packages", "snapshots"] {
        if let Some(object) = value.get(section).and_then(|v| v.as_object()) {
            found_section = true;
            for (raw_key, entry) in object {
                let key = raw_key.trim_start_matches('/');
                let explicit_version = entry
                    .get("version")
                    .and_then(|v| v.as_str())
                    .filter(|v| !v.starts_with("link:") && !v.starts_with("workspace:"));
                if let Some(version) = explicit_version {
                    let name = pnpm_name_from_key(key).unwrap_or_else(|| key.to_string());
                    insert_locked(locked, &name, version);
                } else if let Some((name, version)) = split_pnpm_key(key) {
                    insert_locked(locked, &name, &version);
                }
            }
        }
    }
    if locked.is_empty() {
        let reason = if found_section {
            "no resolvable package versions"
        } else {
            "no packages section"
        };
        return Err(format!("pnpm-lock.yaml contains {reason}"));
    }
    Ok(())
}

fn pnpm_name_from_key(key: &str) -> Option<String> {
    split_pnpm_key(key).map(|(name, _)| name)
}

fn split_pnpm_key(key: &str) -> Option<(String, String)> {
    // 支持 `name@1.2.3`、`@scope/name@1.2.3`、`name/1.2.3`、`@scope/name/1.2.3`，剥离 peer 后缀 `(…)`。
    let clean = key.split('(').next().unwrap_or(key);
    if let Some(at) = clean.rfind('@').filter(|index| *index > 0) {
        let name = clean[..at].trim_start_matches('/');
        let version: String = clean[at + 1..]
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+'))
            .collect();
        if !name.is_empty() && version.chars().next().is_some_and(|c| c.is_ascii_digit()) {
            return Some((name.to_string(), version));
        }
    }
    if let Some((name, tail)) = clean.rsplit_once('/')
        && tail.chars().next().is_some_and(|c| c.is_ascii_digit())
    {
        let version: String = tail
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+'))
            .collect();
        if !name.is_empty() && !version.is_empty() {
            return Some((name.trim_start_matches('/').to_string(), version));
        }
    }
    None
}

fn parse_yarn_lock(
    text: &str,
    locked: &mut BTreeMap<String, BTreeSet<String>>,
) -> Result<(), String> {
    let mut current_keys: Vec<String> = Vec::new();
    let mut flush = |keys: &mut Vec<String>, version: Option<&str>| {
        if let Some(version) = version {
            for raw in keys.iter() {
                let cleaned = raw.trim().trim_matches('"');
                let Some(at) = cleaned.rfind('@').filter(|index| *index > 0) else {
                    continue;
                };
                let name = &cleaned[..at];
                let spec = &cleaned[at + 1..];
                if spec.starts_with("workspace:") || spec.starts_with("link:") {
                    continue;
                }
                insert_locked(locked, name, version);
            }
        }
        keys.clear();
    };
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if !line.starts_with(' ') && !line.starts_with('\t') {
            flush(&mut current_keys, None);
            let body = trimmed.trim_end_matches(':');
            let mut in_quote = false;
            let mut current = String::new();
            for ch in body.chars() {
                if ch == '"' {
                    in_quote = !in_quote;
                    current.push(ch);
                } else if ch == ',' && !in_quote {
                    current_keys.push(current.trim().to_string());
                    current.clear();
                } else {
                    current.push(ch);
                }
            }
            if !current.trim().is_empty() {
                current_keys.push(current.trim().to_string());
            }
        } else if let Some(rest) = trimmed.strip_prefix("version ") {
            flush(&mut current_keys, Some(rest.trim().trim_matches('"')));
        } else if let Some(rest) = trimmed.strip_prefix("version:") {
            flush(&mut current_keys, Some(rest.trim().trim_matches('"')));
        }
    }
    flush(&mut current_keys, None);
    if locked.is_empty() {
        return Err("yarn.lock contains no locked package versions".to_string());
    }
    Ok(())
}

/// 读取 `uv.lock` 或 `poetry.lock` 中锁定的 Python 包版本列表。
fn read_python_lock(root: &Path) -> Result<Vec<(String, String)>, String> {
    let mut locked = Vec::<(String, String)>::new();
    for lock_file in ["uv.lock", "poetry.lock"] {
        let path = root.join(lock_file);
        if !path.is_file() {
            continue;
        }
        let text = read_bounded(&path, MAX_LOCKFILE_BYTES)?;
        let value: toml::Value =
            toml::from_str(&text).map_err(|_| format!("{lock_file} is not valid TOML"))?;
        if let Some(packages) = value.get("package").and_then(|p| p.as_array()) {
            for package in packages {
                let name = package.get("name").and_then(|n| n.as_str()).unwrap_or("");
                let version = package
                    .get("version")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if !name.is_empty() && !version.is_empty() {
                    locked.push((normalize_pep503(name), version.to_string()));
                }
            }
        }
        if !locked.is_empty() {
            break;
        }
    }
    Ok(locked)
}

/// Python 项目（`pyproject.toml` + `uv.lock` / `poetry.lock` / `requirements*.txt`）解析器。
#[derive(Debug, Default, Clone, Copy)]
pub struct PythonProjectResolver;

impl PythonProjectResolver {
    /// 解析 Python 项目依赖的精确版本（优先 `uv.lock`，其次 `poetry.lock`，最后 `requirements*.txt` 的 `==` 钉版）。
    ///
    /// # Errors
    ///
    /// 依赖未声明、只有版本范围而未锁定、或存在多个精确版本时返回错误。
    pub fn resolve(
        &self,
        project_root: &Path,
        requested_library: Option<&str>,
        requested_version: Option<&str>,
        query: &str,
    ) -> Result<ResolvedDependency, String> {
        let root = validate_root(project_root)?;
        let mut declared = BTreeMap::<String, String>::new();
        if root.join("pyproject.toml").is_file() {
            let text = read_bounded(&root.join("pyproject.toml"), MAX_MANIFEST_BYTES)?;
            let value: toml::Value = toml::from_str(&text)
                .map_err(|_| "pyproject.toml is not valid TOML".to_string())?;
            collect_pyproject_deps(&value, &mut declared);
        }
        let mut requirement_pins = Vec::<(String, String)>::new();
        if let Ok(entries) = fs::read_dir(&root) {
            for entry in entries.flatten() {
                let file_name = entry.file_name().to_string_lossy().to_string();
                if is_requirements_file(&file_name)
                    && let Ok(text) = read_bounded(&entry.path(), MAX_LOCKFILE_BYTES)
                {
                    for line in text.lines() {
                        if let Some((name, spec)) = parse_requirement_line(line) {
                            if let Some(version) = spec.strip_prefix("==").map(str::trim)
                                && !version.contains('*')
                                && !version.is_empty()
                            {
                                requirement_pins.push((name.clone(), version.to_string()));
                            }
                            declared.entry(name).or_insert(spec);
                        }
                    }
                }
            }
        }

        let mut locked = read_python_lock(&root)?;
        if locked.is_empty() {
            locked = requirement_pins;
        }
        if locked.is_empty() {
            return Err(
                "no uv.lock, poetry.lock, or pinned requirements.txt found for Python project"
                    .to_string(),
            );
        }

        let explicit = requested_library.map(str::trim).filter(|v| !v.is_empty());
        let lower_query = query.to_ascii_lowercase();
        let mut versions = BTreeSet::<String>::new();
        let mut matched_names = BTreeSet::<String>::new();
        for (name, version) in &locked {
            let is_declared = declared.contains_key(name);
            let matches_name = match explicit {
                Some(requested) => name == &normalize_pep503(requested),
                None => {
                    is_declared && name.len() >= 3 && query_words_match(&lower_query, name.as_str())
                }
            };
            if matches_name
                && requested_version
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .is_none_or(|filter| pypi_version_matches_filter(version, filter))
            {
                matched_names.insert(name.clone());
                versions.insert(version.clone());
            }
        }

        if versions.is_empty() || matched_names.len() != 1 {
            let label = requested_library.unwrap_or("<inferred>");
            return Err(format!(
                "cannot uniquely resolve a locked Python version for '{label}' (matched versions: {})",
                versions.into_iter().collect::<Vec<_>>().join(", ")
            ));
        }
        let package_name = matched_names.into_iter().next().unwrap_or_default();
        let version = versions.into_iter().next().unwrap_or_default();
        let direct = declared.contains_key(&package_name);
        Ok(ResolvedDependency {
            package_name,
            dependency_alias: None,
            version,
            direct,
        })
    }
}

fn pypi_version_matches_filter(version: &str, filter: &str) -> bool {
    let filter = filter.trim();
    if filter.is_empty() || filter.eq_ignore_ascii_case("latest") {
        return true;
    }
    let Some(candidate) = Pep440Key::parse(version) else {
        return filter.split(',').any(|clause| {
            let clause = clause.trim();
            clause == version
                || clause.strip_prefix("==").is_some_and(|prefix| {
                    prefix
                        .trim()
                        .strip_suffix(".*")
                        .is_some_and(|stem| version.starts_with(&format!("{stem}.")))
                })
        });
    };
    filter.split(',').all(|clause| {
        let clause = clause.trim();
        if clause.is_empty() || clause == version {
            return true;
        }
        if let Some(rest) = clause.strip_prefix("==") {
            let rest = rest.trim();
            if let Some(stem) = rest.strip_suffix(".*") {
                return Pep440Key::parse(stem)
                    .is_some_and(|prefix| candidate.has_release_prefix(&prefix));
            }
            return Pep440Key::parse(rest).is_some_and(|other| candidate.equals_padded(&other));
        }
        if let Some(rest) = clause.strip_prefix("!=") {
            return Pep440Key::parse(rest.trim())
                .is_some_and(|other| !candidate.equals_padded(&other));
        }
        if let Some(rest) = clause.strip_prefix("~=") {
            let Some(base) = Pep440Key::parse(rest.trim()) else {
                return false;
            };
            if base.release.len() < 2 {
                return false;
            }
            let mut upper_release = base.release[..base.release.len() - 1].to_vec();
            if let Some(last) = upper_release.last_mut() {
                *last = last.saturating_add(1);
            }
            let upper = Pep440Key {
                epoch: base.epoch,
                release: normalize_release(upper_release.clone()),
                raw_release: upper_release,
                order: (0, 0, 1, 0),
            };
            return candidate >= base && candidate < upper;
        }
        for (op, matches) in [(">=", 0u8), ("<=", 1), (">", 2), ("<", 3)] {
            if let Some(rest) = clause.strip_prefix(op) {
                let Some(other) = Pep440Key::parse(rest.trim()) else {
                    return false;
                };
                return match matches {
                    0 => candidate >= other,
                    1 => candidate <= other,
                    2 => candidate > other,
                    _ => candidate < other,
                };
            }
        }
        false
    })
}

/// PEP 440 版本的可比较键，覆盖 epoch、release 与 dev/a/b/rc/final/post 的相对顺序。
#[derive(Debug, Clone, PartialEq, Eq)]
struct Pep440Key {
    epoch: u64,
    /// 去尾零的 release，用于排序（`1.0 == 1.0.0`）。
    release: Vec<u64>,
    /// 原始 release 段，用于 `==X.Y.*` 前缀匹配。
    raw_release: Vec<u64>,
    /// 后缀顺序键：`(phase, phase_num, dev_flag, dev_num)`。
    /// `phase`：`dev-only=0`、`a=1`、`b=2`、`rc=3`、`final=4`、`post=5`；
    /// `dev_flag` 使同 `phase` 下 `.devN` 排在正式版之前。
    order: (u8, u64, u8, u64),
}

fn normalize_release(mut release: Vec<u64>) -> Vec<u64> {
    while release.len() > 1 && release.last() == Some(&0) {
        release.pop();
    }
    release
}

impl Pep440Key {
    fn parse(raw: &str) -> Option<Self> {
        let lower = raw.trim().to_ascii_lowercase();
        let lower = lower.strip_prefix('v').unwrap_or(&lower);
        if lower.is_empty() {
            return None;
        }
        let (epoch, rest) = match lower.split_once('!') {
            Some((epoch, rest)) => (epoch.parse::<u64>().ok()?, rest),
            None => (0, lower),
        };
        let mut raw_release = Vec::new();
        let mut cursor = 0usize;
        let bytes = rest.as_bytes();
        while cursor < bytes.len() {
            let start = cursor;
            while cursor < bytes.len() && bytes[cursor].is_ascii_digit() {
                cursor += 1;
            }
            if cursor == start {
                break;
            }
            raw_release.push(rest[start..cursor].parse::<u64>().ok()?);
            if cursor < bytes.len() && bytes[cursor] == b'.' {
                cursor += 1;
            } else {
                break;
            }
        }
        if raw_release.is_empty() {
            return None;
        }
        let suffix = rest[cursor..].trim_start_matches(['.', '-', '_']);
        let (pre, post, dev) = parse_pep440_suffix(suffix)?;
        let order = match (pre, post, dev) {
            (None, None, Some(dev)) => (0, 0, 1, dev),
            (Some((kind, num)), post, dev) => {
                let phase = if post.is_some() { 5 } else { kind };
                let phase_num = post.unwrap_or(num);
                let (dev_flag, dev_num) = match dev {
                    Some(dev) if post.is_none() => (1, dev),
                    Some(dev) => (1, dev),
                    None => (2, 0),
                };
                (phase, phase_num, dev_flag, dev_num)
            }
            (None, Some(post), dev) => {
                let (dev_flag, dev_num) = match dev {
                    Some(dev) => (1, dev),
                    None => (2, 0),
                };
                (5, post, dev_flag, dev_num)
            }
            (None, None, None) => (4, 0, 2, 0),
        };
        Some(Self {
            epoch,
            release: normalize_release(raw_release.clone()),
            raw_release,
            order,
        })
    }

    /// PEP 440 的零填充相等：`==1` 与 `1.0.0` 相等，`==1.0` 不匹配 `1.0.post1`。
    fn equals_padded(&self, other: &Self) -> bool {
        if self.epoch != other.epoch || self.order != other.order {
            return false;
        }
        let width = self.release.len().max(other.release.len());
        (0..width).all(|index| {
            self.release.get(index).copied().unwrap_or(0)
                == other.release.get(index).copied().unwrap_or(0)
        })
    }

    fn has_release_prefix(&self, prefix: &Self) -> bool {
        self.epoch == prefix.epoch
            && self.raw_release.len() >= prefix.raw_release.len()
            && self.raw_release[..prefix.raw_release.len()] == prefix.raw_release[..]
    }
}

impl Ord for Pep440Key {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.epoch
            .cmp(&other.epoch)
            .then_with(|| self.release.cmp(&other.release))
            .then_with(|| self.order.cmp(&other.order))
    }
}

impl PartialOrd for Pep440Key {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// PEP 440 后缀解析结果：`(pre_release, post, dev)`。
type Pep440Suffix = (Option<(u8, u64)>, Option<u64>, Option<u64>);

/// 解析 PEP 440 后缀，返回 `(pre_release, post, dev)`。
///
/// `pre_release` 为 `(phase, number)`：a=1、b=2、rc=3。
fn parse_pep440_suffix(suffix: &str) -> Option<Pep440Suffix> {
    let mut pre = None;
    let mut post = None;
    let mut dev = None;
    let mut working = suffix;
    while !working.is_empty() {
        let rest = working.trim_start_matches(['.', '-', '_']);
        if rest.is_empty() {
            break;
        }
        // 未知后缀（例如 local version `+cpu`）无法可靠范围比较，交由调用方回退。
        let (kind, number, tail) = parse_pep440_token(rest)?;
        match kind {
            Pep440Token::Pre(phase) => pre = Some((phase, number)),
            Pep440Token::Post => post = Some(number),
            Pep440Token::Dev => dev = Some(number),
        }
        working = tail;
    }
    Some((pre, post, dev))
}

/// PEP 440 版本后缀的三种语义：预发布阶段、post 版本、dev 版本。
enum Pep440Token {
    /// 预发布阶段（`a=1`、`b=2`、`rc=3`）。
    Pre(u8),
    /// `.postN` / `.revN`。
    Post,
    /// `.devN`。
    Dev,
}

/// 解析一个 PEP 440 后缀片段，返回（语义、序号、剩余文本）。
fn parse_pep440_token(rest: &str) -> Option<(Pep440Token, u64, &str)> {
    let (kind, tail) = if let Some(tail) = rest.strip_prefix("post") {
        (Pep440Token::Post, tail)
    } else if let Some(tail) = rest.strip_prefix("rev") {
        (Pep440Token::Post, tail)
    } else if let Some(tail) = rest.strip_prefix("dev") {
        (Pep440Token::Dev, tail)
    } else if let Some(tail) = rest.strip_prefix("rc") {
        (Pep440Token::Pre(3), tail)
    } else if let Some(tail) = rest.strip_prefix("alpha") {
        (Pep440Token::Pre(1), tail)
    } else if let Some(tail) = rest.strip_prefix('a') {
        (Pep440Token::Pre(1), tail)
    } else if let Some(tail) = rest.strip_prefix("beta") {
        (Pep440Token::Pre(2), tail)
    } else {
        let tail = rest.strip_prefix('b')?;
        (Pep440Token::Pre(2), tail)
    };
    let (number, tail) = split_leading_digits(tail);
    Some((kind, number.unwrap_or(0), tail))
}

fn split_leading_digits(text: &str) -> (Option<u64>, &str) {
    let end = text
        .find(|ch: char| !ch.is_ascii_digit())
        .unwrap_or(text.len());
    if end == 0 {
        return (None, text);
    }
    (text[..end].parse::<u64>().ok(), &text[end..])
}

fn collect_pyproject_deps(value: &toml::Value, declared: &mut BTreeMap<String, String>) {
    if let Some(array) = value
        .get("project")
        .and_then(|p| p.get("dependencies"))
        .and_then(|d| d.as_array())
    {
        for item in array.iter().filter_map(|v| v.as_str()) {
            if let Some((name, spec)) = parse_requirement_line(item) {
                declared.insert(name, spec);
            }
        }
    }
    if let Some(optional) = value
        .get("project")
        .and_then(|p| p.get("optional-dependencies"))
        .and_then(|o| o.as_table())
    {
        for group in optional.values().filter_map(|g| g.as_array()) {
            for item in group.iter().filter_map(|v| v.as_str()) {
                if let Some((name, spec)) = parse_requirement_line(item) {
                    declared.entry(name).or_insert(spec);
                }
            }
        }
    }
    if let Some(poetry) = value
        .get("tool")
        .and_then(|t| t.get("poetry"))
        .and_then(|p| p.get("dependencies"))
        .and_then(|d| d.as_table())
    {
        for (name, spec) in poetry {
            if name.eq_ignore_ascii_case("python") {
                continue;
            }
            let key = normalize_pep503(name);
            let constraint = spec
                .as_str()
                .map(ToString::to_string)
                .or_else(|| {
                    spec.get("version")
                        .and_then(|v| v.as_str())
                        .map(ToString::to_string)
                })
                .unwrap_or_default();
            declared.insert(key, constraint);
        }
    }
}

fn parse_requirement_line(line: &str) -> Option<(String, String)> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') || line.starts_with('-') {
        return None;
    }
    let end = line
        .find(|ch: char| !ch.is_ascii_alphanumeric() && ch != '-' && ch != '_' && ch != '.')
        .unwrap_or(line.len());
    if end == 0 {
        return None;
    }
    let name = normalize_pep503(&line[..end]);
    let mut rest = line[end..].trim_start();
    if rest.starts_with('[') {
        rest = rest
            .split_once(']')
            .map_or("", |(_, tail)| tail.trim_start());
    }
    let spec = rest.split(';').next().unwrap_or("").trim().to_string();
    Some((name, spec))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn write_fixture(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (name, content) in files {
            let path = dir.path().join(name);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(path, content).unwrap();
        }
        dir
    }

    #[test]
    fn pep503_normalization_matches_python_packaging_rules() {
        assert_eq!(normalize_pep503("Pydantic"), "pydantic");
        assert_eq!(normalize_pep503("typing_extensions"), "typing-extensions");
        assert_eq!(normalize_pep503("Foo._-Bar"), "foo-bar");
    }

    #[test]
    fn npm_package_lock_resolves_scoped_and_aliased_versions() {
        let dir = write_fixture(&[
            (
                "package.json",
                r#"{"dependencies":{"my-zod":"npm:zod@^3.0.0","@types/node":"^20.0.0"}}"#,
            ),
            (
                "package-lock.json",
                r#"{"lockfileVersion":3,"packages":{
                    "node_modules/my-zod":{"version":"3.23.8"},
                    "node_modules/@types/node":{"version":"20.11.0"},
                    "node_modules/foo/node_modules/my-zod":{"version":"3.21.0"}
                }}"#,
            ),
        ]);
        let resolver = NpmProjectResolver;
        let dependency = resolver.resolve(dir.path(), Some("zod"), None, "").unwrap();
        assert_eq!(dependency.package_name, "zod");
        assert_eq!(dependency.dependency_alias.as_deref(), Some("my-zod"));

        // 顶层 my-zod 解析到根目录版本 3.23.8；嵌套 3.21.0 不影响根级 Node 解析结果。
        let root_alias = resolver
            .resolve(dir.path(), Some("my-zod"), None, "")
            .unwrap();
        assert_eq!(root_alias.version, "3.23.8");
        let pinned = resolver
            .resolve(dir.path(), Some("my-zod"), Some("3.23.8"), "")
            .unwrap();
        assert_eq!(pinned.version, "3.23.8");
        assert!(
            resolver
                .resolve(dir.path(), Some("my-zod"), Some("3.21.0"), "")
                .is_err()
        );

        let types = resolver
            .resolve(dir.path(), Some("@types/node"), None, "")
            .unwrap();
        assert_eq!(types.version, "20.11.0");
        assert!(types.dependency_alias.is_none());
    }

    #[test]
    fn npm_pnpm_and_yarn_lockfiles_and_workspaces_are_supported() {
        let pnpm = write_fixture(&[
            ("package.json", r#"{"workspaces":["packages/*"]}"#),
            (
                "packages/app/package.json",
                r#"{"dependencies":{"zod":"^3.0.0"}}"#,
            ),
            (
                "pnpm-lock.yaml",
                "lockfileVersion: '9.0'\npackages:\n  zod@3.23.8:\n    resolution: {integrity: sha512-x}\n",
            ),
        ]);
        let resolved = NpmProjectResolver
            .resolve(pnpm.path(), Some("zod"), None, "")
            .unwrap();
        assert_eq!(resolved.version, "3.23.8");

        let yarn = write_fixture(&[
            (
                "package.json",
                r#"{"dependencies":{"@zod/core":"^3.0.0","zod":"^3.0.0"}}"#,
            ),
            (
                "yarn.lock",
                "\"@zod/core@^3.0.0\", \"zod@^3.0.0\":\n  version \"3.23.8\"\n  resolved \"https://registry.yarnpkg.com/zod/-/zod-3.23.8.tgz\"\n",
            ),
        ]);
        let resolved = NpmProjectResolver
            .resolve(yarn.path(), Some("@zod/core"), None, "")
            .unwrap();
        assert_eq!(resolved.version, "3.23.8");

        let inferred = NpmProjectResolver
            .resolve(yarn.path(), None, None, "How does zod validate?")
            .unwrap();
        assert_eq!(inferred.package_name, "zod");

        let no_lock = write_fixture(&[("package.json", r#"{"dependencies":{"zod":"^3.0.0"}}"#)]);
        assert!(
            NpmProjectResolver
                .resolve(no_lock.path(), Some("zod"), None, "")
                .is_err()
        );
    }

    #[test]
    fn python_version_filters_follow_pep440_ordering() {
        assert!(pypi_version_matches_filter("2.10.0", "2.10.0"));
        assert!(pypi_version_matches_filter("2.10.0", "==2.10.0"));
        assert!(pypi_version_matches_filter("2.10.0", ">=2,<3"));
        assert!(!pypi_version_matches_filter("3.0.0", ">=2,<3"));
        assert!(pypi_version_matches_filter("2.10.0", "~=2.10"));
        assert!(!pypi_version_matches_filter("2.9.9", "~=2.10"));
        // `~=2.9` 等价于 `>=2.9, ==2.*`，因此 2.10.0 命中。
        assert!(pypi_version_matches_filter("2.10.0", "~=2.9"));
        assert!(pypi_version_matches_filter("0.115.0", "==0.115.*"));
        assert!(!pypi_version_matches_filter("0.1150.0", "==0.115.*"));
        // pre-release 排序：2.0.0rc1 < 2.0.0，且 alpha < beta < rc < final < post。
        assert!(pypi_version_matches_filter("2.0.0rc1", "<2.0.0"));
        assert!(pypi_version_matches_filter("2.0.0", ">2.0.0rc1"));
        assert!(pypi_version_matches_filter("2.0.0b2", ">2.0.0b1"));
        assert!(pypi_version_matches_filter("2.0.0b1", ">2.0.0a5"));
        assert!(pypi_version_matches_filter("2.0.0.post1", ">2.0.0"));
        assert!(pypi_version_matches_filter("2.0.0.dev1", "<2.0.0a1"));
        assert!(pypi_version_matches_filter("1.0.0", "==1"));
        assert!(pypi_version_matches_filter("1.0.0", "!=2.0"));
        // 未知后缀不参与范围猜测。
        assert!(!pypi_version_matches_filter("1.0.0+cpu", ">=1.0"));
        assert!(pypi_version_matches_filter("1.0.0+cpu", "1.0.0+cpu"));
    }

    #[test]
    fn unified_project_resolution_reports_ecosystem_and_package() {
        let npm = write_fixture(&[
            ("package.json", r#"{"dependencies":{"zod":"^3.0.0"}}"#),
            (
                "package-lock.json",
                r#"{"lockfileVersion":3,"packages":{"node_modules/zod":{"version":"3.23.8"}}}"#,
            ),
        ]);
        assert_eq!(
            resolve_project_package(None, npm.path(), Some("zod"), None, "").unwrap(),
            ("npm".to_string(), "zod".to_string(), "3.23.8".to_string())
        );
        // 显式生态覆盖目录推断，Python 生态别名必须规范化。
        assert_eq!(
            resolve_project_package(Some("node"), npm.path(), Some("zod"), None, "")
                .unwrap()
                .0,
            "npm"
        );

        let python = write_fixture(&[
            ("requirements.txt", "FastAPI==0.115.0\n"),
            (
                "pyproject.toml",
                "[project]\nname = \"demo\"\ndependencies = [\"fastapi==0.115.0\"]\n",
            ),
        ]);
        assert_eq!(
            resolve_project_package(Some("pip"), python.path(), Some("fastapi"), None, "").unwrap(),
            (
                "pypi".to_string(),
                "fastapi".to_string(),
                "0.115.0".to_string()
            )
        );
        assert!(
            resolve_project_package(Some("maven"), python.path(), Some("fastapi"), None, "")
                .is_err()
        );
    }

    #[test]
    fn npm_workspace_glob_never_escapes_project_root() {
        let dir = write_fixture(&[
            (
                "package.json",
                r#"{"workspaces":["../outside/*","packages/*"]}"#,
            ),
            (
                "packages/app/package.json",
                r#"{"dependencies":{"zod":"^3.0.0"}}"#,
            ),
            (
                "package-lock.json",
                r#"{"lockfileVersion":3,"packages":{"node_modules/zod":{"version":"3.23.8"}}}"#,
            ),
        ]);
        let resolved = NpmProjectResolver
            .resolve(dir.path(), Some("zod"), None, "")
            .unwrap();
        assert_eq!(resolved.version, "3.23.8");
    }

    #[test]
    fn python_uv_poetry_and_requirements_resolution() {
        let uv = write_fixture(&[
            (
                "pyproject.toml",
                "[project]\nname = \"demo\"\nversion = \"0.1.0\"\ndependencies = [\"Pydantic>=2,<3\", \"httpx>=0.27\"]\n",
            ),
            (
                "uv.lock",
                "version = 1\n[[package]]\nname = \"pydantic\"\nversion = \"2.10.0\"\n[[package]]\nname = \"typing-extensions\"\nversion = \"4.12.0\"\n",
            ),
        ]);
        let resolved = PythonProjectResolver
            .resolve(uv.path(), Some("Pydantic"), None, "")
            .unwrap();
        assert_eq!(resolved.package_name, "pydantic");
        assert_eq!(resolved.version, "2.10.0");
        assert!(resolved.direct);

        let inferred = PythonProjectResolver
            .resolve(uv.path(), None, None, "How does pydantic validate models?")
            .unwrap();
        assert_eq!(inferred.version, "2.10.0");

        let poetry = write_fixture(&[
            (
                "pyproject.toml",
                "[tool.poetry.dependencies]\npython = \"^3.11\"\nrequests = \"^2.28\"\n",
            ),
            (
                "poetry.lock",
                "[[package]]\nname = \"requests\"\nversion = \"2.28.2\"\n",
            ),
        ]);
        let resolved = PythonProjectResolver
            .resolve(poetry.path(), Some("requests"), None, "")
            .unwrap();
        assert_eq!(resolved.version, "2.28.2");

        let reqs = write_fixture(&[("requirements.txt", "fastapi==0.115.0\nuvicorn>=0.20\n")]);
        assert_eq!(
            PythonProjectResolver
                .resolve(reqs.path(), Some("fastapi"), None, "")
                .unwrap()
                .version,
            "0.115.0"
        );
        // 未锁定的范围约束必须报错，不能把范围当精确版本。
        assert!(
            PythonProjectResolver
                .resolve(reqs.path(), Some("uvicorn"), None, "")
                .is_err()
        );
    }
}
