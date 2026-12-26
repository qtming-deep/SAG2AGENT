//! 技术库身份与精确版本号。
//!
//! 领域不变量：技术库身份必须同时包含生态与包名，版本必须是精确版本，
//! 不允许把版本范围或 `latest` 当作具体版本使用。

use std::{cmp::Ordering, fmt};

use semver::Version;
use serde::{Deserialize, Serialize};

use crate::error::DomainError;

/// 技术库所属的包生态（例如 `crates.io`、`pypi`、`npm`）。
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Ecosystem(String);

impl Ecosystem {
    /// 规范化的 `crates.io` 生态标识。
    pub const CRATES_IO: &'static str = "crates.io";

    /// 解析并规范化生态标识。
    ///
    /// 接受 `cargo`、`crates` 作为 `crates.io` 的别名，`python`、`pip` 作为 `pypi`
    /// 的别名，`js`、`javascript`、`node` 作为 `npm` 的别名；结果统一为小写。
    ///
    /// # Errors
    ///
    /// 当输入为空、超过 32 个字符或包含字母数字及 `.`、`-`、`_` 以外的字符时，
    /// 返回 [`DomainError::InvalidEcosystem`]。
    pub fn parse(raw: &str) -> Result<Self, DomainError> {
        let normalized = raw.trim().to_ascii_lowercase();
        let canonical = match normalized.as_str() {
            "cargo" | "crates" | "crates.io" => Self::CRATES_IO,
            "python" | "pip" | "pypi" => "pypi",
            "js" | "javascript" | "node" | "npm" => "npm",
            other => other,
        };
        if canonical.is_empty()
            || canonical.len() > 32
            || !canonical
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        {
            return Err(DomainError::InvalidEcosystem(raw.to_string()));
        }
        Ok(Self(canonical.to_string()))
    }

    /// 返回规范化的生态标识字符串。
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Ecosystem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// 技术库的规范身份：生态 + 规范化包名。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct LibraryId {
    /// 包生态。
    pub ecosystem: Ecosystem,
    /// 规范化（小写）的包名。
    pub name: String,
}

impl LibraryId {
    /// 从生态与包名构造规范身份。
    ///
    /// 包名会被去除首尾空白并转换为小写，使不同大小写写法指向同一技术库。
    ///
    /// # Errors
    ///
    /// 当包名为空、超过 128 个字符或包含字母数字及 `-`、`_`、`.`、`@`、`/`
    /// 以外的字符时，返回 [`DomainError::InvalidLibraryName`]。
    pub fn parse(ecosystem: Ecosystem, name: &str) -> Result<Self, DomainError> {
        let normalized = name.trim().to_lowercase();
        if normalized.is_empty() {
            return Err(DomainError::InvalidLibraryName(
                name.to_string(),
                "name must not be empty",
            ));
        }
        if normalized.chars().count() > 128 {
            return Err(DomainError::InvalidLibraryName(
                name.to_string(),
                "name must not exceed 128 characters",
            ));
        }
        if !normalized
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | '@' | '/'))
        {
            return Err(DomainError::InvalidLibraryName(
                name.to_string(),
                "name may only contain alphanumeric characters and '-', '_', '.', '@', '/'",
            ));
        }
        Ok(Self {
            ecosystem,
            name: normalized,
        })
    }

    /// 返回 `ecosystem:name` 形式的展示标识。
    #[must_use]
    pub fn display_id(&self) -> String {
        format!("{}:{}", self.ecosystem.as_str(), self.name)
    }
}

impl fmt::Display for LibraryId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.ecosystem.as_str(), self.name)
    }
}

/// 技术库的精确版本号。
///
/// MVP 阶段只接受精确版本（例如 `1.40.0`、`0.1.0-alpha.1`），拒绝 `^1.0`、
/// `~1.0`、`>=1.0`、`*` 等版本范围以及 `latest` 关键字。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ExactVersion(String);

impl ExactVersion {
    /// 解析精确版本号。
    ///
    /// # Errors
    ///
    /// 当输入为空、超过 64 个字符、等于 `latest`（不区分大小写）、包含版本范围字符
    /// 或包含字母数字及 `.`、`-`、`_`、`+` 以外的字符时，返回 [`DomainError::InvalidVersion`]。
    pub fn parse(raw: &str) -> Result<Self, DomainError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(DomainError::InvalidVersion(
                raw.to_string(),
                "version must not be empty",
            ));
        }
        if trimmed.len() > 64 {
            return Err(DomainError::InvalidVersion(
                raw.to_string(),
                "version must not exceed 64 characters",
            ));
        }
        if Self::is_latest_keyword(trimmed) {
            return Err(DomainError::InvalidVersion(
                raw.to_string(),
                "the 'latest' keyword is not an exact version",
            ));
        }
        if trimmed.chars().any(|c| {
            c.is_whitespace() || matches!(c, '^' | '~' | '*' | '<' | '>' | '=' | '|' | ',')
        }) {
            return Err(DomainError::InvalidVersion(
                raw.to_string(),
                "version ranges are not supported; provide an exact version",
            ));
        }
        if !trimmed
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '.' | '-' | '_' | '+'))
        {
            return Err(DomainError::InvalidVersion(
                raw.to_string(),
                "version may only contain alphanumeric characters and '.', '-', '_', '+'",
            ));
        }
        Ok(Self(trimmed.to_string()))
    }

    /// 返回精确版本号字符串。
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// 判断输入是否为 `latest` 关键字（去除首尾空白、不区分大小写）。
    #[must_use]
    pub fn is_latest_keyword(raw: &str) -> bool {
        raw.trim().eq_ignore_ascii_case("latest")
    }
}

impl fmt::Display for ExactVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// 比较两个 Cargo 兼容的语义版本并返回先后顺序。
///
/// 有效 `SemVer` 使用 Cargo 的完整预发布与构建元数据规则；历史非 `SemVer` 标签
/// 使用确定性的数字段/字典序兜底，避免把无效标签误判为有效发布版本。
#[must_use]
pub fn compare_versions(a: &str, b: &str) -> Ordering {
    match (Version::parse(a), Version::parse(b)) {
        (Ok(a_version), Ok(b_version)) => a_version.cmp(&b_version).then_with(|| a.cmp(b)),
        _ => compare_legacy_versions(a, b),
    }
}

fn compare_legacy_versions(a: &str, b: &str) -> Ordering {
    let (a_core, a_pre) = split_version(a);
    let (b_core, b_pre) = split_version(b);
    let core_order = compare_segments(a_core, b_core);
    if core_order != Ordering::Equal {
        return core_order;
    }
    match (a_pre, b_pre) {
        (None, None) => a.cmp(b),
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(a_pre), Some(b_pre)) => compare_segments(a_pre, b_pre).then_with(|| a.cmp(b)),
    }
}

/// 从候选版本中选择最新版本。
#[must_use]
pub fn select_latest_version<'a, I>(versions: I) -> Option<&'a str>
where
    I: IntoIterator<Item = &'a str>,
{
    versions.into_iter().max_by(|a, b| compare_versions(a, b))
}

/// 拆分版本号为（核心版本，预发布部分），并丢弃构建元数据。
fn split_version(version: &str) -> (&str, Option<&str>) {
    let without_build = version.split('+').next().unwrap_or(version);
    match without_build.split_once('-') {
        Some((core, pre)) => (core, Some(pre)),
        None => (without_build, None),
    }
}

/// 按 `.` 分段比较两个版本片段。
fn compare_segments(a: &str, b: &str) -> Ordering {
    let mut a_segments = a.split('.');
    let mut b_segments = b.split('.');
    loop {
        match (a_segments.next(), b_segments.next()) {
            (None, None) => return Ordering::Equal,
            (a_segment, b_segment) => {
                let a_segment = a_segment.unwrap_or("0");
                let b_segment = b_segment.unwrap_or("0");
                let order = match (a_segment.parse::<u64>(), b_segment.parse::<u64>()) {
                    (Ok(a_number), Ok(b_number)) => a_number.cmp(&b_number),
                    _ => a_segment.cmp(b_segment),
                };
                if order != Ordering::Equal {
                    return order;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ecosystem_normalizes_known_aliases() {
        assert_eq!(
            Ecosystem::parse(" Cargo ").unwrap().as_str(),
            Ecosystem::CRATES_IO
        );
        assert_eq!(
            Ecosystem::parse("crates").unwrap().as_str(),
            Ecosystem::CRATES_IO
        );
        assert_eq!(Ecosystem::parse("PyPI").unwrap().as_str(), "pypi");
        assert_eq!(Ecosystem::parse("Python").unwrap().as_str(), "pypi");
        assert_eq!(Ecosystem::parse("node").unwrap().as_str(), "npm");
        assert!(Ecosystem::parse("").is_err());
        assert!(Ecosystem::parse("bad eco").is_err());
    }

    #[test]
    fn library_id_normalizes_name() {
        let ecosystem = Ecosystem::parse("crates.io").unwrap();
        let id = LibraryId::parse(ecosystem, "  Tokio ").unwrap();
        assert_eq!(id.name, "tokio");
        assert_eq!(id.display_id(), "crates.io:tokio");
        assert!(LibraryId::parse(Ecosystem::parse("npm").unwrap(), "@scope/pkg").is_ok());
        assert!(LibraryId::parse(Ecosystem::parse("npm").unwrap(), "").is_err());
        assert!(LibraryId::parse(Ecosystem::parse("npm").unwrap(), "bad name").is_err());
    }

    #[test]
    fn exact_version_rejects_ranges_and_latest() {
        assert_eq!(ExactVersion::parse(" 1.40.0 ").unwrap().as_str(), "1.40.0");
        assert!(ExactVersion::parse("0.1.0-alpha.1").is_ok());
        assert!(ExactVersion::parse("1.0.0+build.5").is_ok());
        for invalid in [
            "",
            "latest",
            "LATEST",
            "^1.0",
            "~1.0",
            ">=1.0",
            "*",
            "1.0 || 2.0",
            "1.0, 2.0",
            "1 .0",
        ] {
            assert!(
                ExactVersion::parse(invalid).is_err(),
                "should reject {invalid:?}"
            );
        }
        assert!(ExactVersion::is_latest_keyword(" Latest "));
    }

    #[test]
    fn compare_versions_orders_numeric_and_prerelease() {
        assert_eq!(compare_versions("1.9.0", "1.10.0"), Ordering::Less);
        assert_eq!(compare_versions("1.40.0", "1.40.0"), Ordering::Equal);
        assert_eq!(compare_versions("1.0.0", "1.0.0-rc.1"), Ordering::Greater);
        assert_eq!(
            compare_versions("1.0.0-alpha.1", "1.0.0-alpha.2"),
            Ordering::Less
        );
        assert_eq!(
            compare_versions("1.0.0-alpha", "1.0.0-beta"),
            Ordering::Less
        );
        assert_eq!(compare_versions("2.0", "1.99.99"), Ordering::Greater);
    }

    #[test]
    fn compare_versions_uses_semver_prerelease_and_build_rules() {
        assert_eq!(
            compare_versions("1.0.0-beta.2", "1.0.0-beta.10"),
            Ordering::Less
        );
        assert_eq!(
            compare_versions("1.0.0+build.1", "1.0.0+build.2"),
            Ordering::Less
        );
    }

    #[test]
    fn select_latest_picks_highest_version() {
        let versions = ["1.2.0", "1.10.0", "1.9.3", "1.10.0-rc.1"];
        assert_eq!(select_latest_version(versions), Some("1.10.0"));
        let empty: [&str; 0] = [];
        assert_eq!(select_latest_version(empty), None);
    }
}
