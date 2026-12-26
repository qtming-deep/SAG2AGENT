#!/usr/bin/env python3
"""构建检索评测语料：从官方来源下载并整理为可复现的本地语料清单。

用法：
    python tests/eval/build_corpus.py [--out target/eval-corpus]

产出：
    <out>/manifest.json   语料清单（每个库/版本一份条目，含每份文档的 source_url、格式与本地路径）
    <out>/files/...       文档原始内容（HTML 或 Markdown）

设计约束：
- 仅从官方来源获取：docs.rs 版本化归档、GitHub 指定 tag 的 codeload 归档/raw 文件、
  官方文档站点的版本化页面。所有下载都按 URL 缓存到 `target/eval-corpus-cache/`，重跑不会重复下载。
- 语料中的 source_url 与 `docs/test/eval/questions_*.json` 的 gold_docs.source_url 精确一致，
  便于评测时按 URL 与文本片段判定证据相关性。
- 不修改任何评估题集，也不写入用户配置或全局目录。
"""

from __future__ import annotations

import argparse
import hashlib
import io
import json
import re
import sys
import tarfile
import time
import urllib.error
import urllib.request
import zipfile
from pathlib import Path

USER_AGENT = "SAG2Agent-MCP/0.1 eval-corpus-builder"
REPO_ROOT = Path(__file__).resolve().parents[2]
CACHE_DIR = REPO_ROOT / "target" / "eval-corpus-cache"
DEFAULT_OUT = REPO_ROOT / "target" / "eval-corpus"

# Rust：docs.rs 版本化归档（与 infra 的 docs_rs 归档解析规则一致）。
RUST_CRATES = [
    ("tokio", "1.40.0"),
    ("serde", "1.0.228"),
    ("axum", "0.7.9"),
]

# Rust：版本 tag 下的 CHANGELOG（官方 GitHub blob URL 作为 source_url）。
RUST_GITHUB_DOCS = [
    (
        "tokio",
        "1.40.0",
        "https://raw.githubusercontent.com/tokio-rs/tokio/tokio-1.40.0/tokio/CHANGELOG.md",
        "https://github.com/tokio-rs/tokio/blob/tokio-1.40.0/tokio/CHANGELOG.md",
    ),
    (
        "axum",
        "0.7.9",
        "https://raw.githubusercontent.com/tokio-rs/axum/axum-v0.7.9/axum/CHANGELOG.md",
        "https://github.com/tokio-rs/axum/blob/axum-v0.7.9/axum/CHANGELOG.md",
    ),
]

# Python：官方 GitHub tag 归档中的文档（PyPI sdist 不含完整 docs/）。
PYTHON_GITHUB = [
    {
        "library": "pydantic",
        "version": "2.10.0",
        "owner": "pydantic",
        "repo": "pydantic",
        "tag": "v2.10.0",
        "prefixes": ("docs/",),
        "root_files": ("HISTORY.md", "README.md"),
    },
    {
        "library": "httpx",
        "version": "0.27.0",
        "owner": "encode",
        "repo": "httpx",
        "tag": "0.27.0",
        "prefixes": ("docs/",),
        "root_files": ("CHANGELOG.md", "README.md"),
    },
    {
        "library": "fastapi",
        "version": "0.115.0",
        "owner": "fastapi",
        "repo": "fastapi",
        "tag": "0.115.0",
        "prefixes": ("docs/en/docs/",),
        "root_files": ("README.md",),
    },
]

ZOD = {
    "library": "zod",
    "version": "3.23.8",
    "owner": "colinhacks",
    "repo": "zod",
    "tag": "v3.23.8",
}

# React 18 官方版本化文档站（18.react.dev）。
REACT_VERSION = "18.3.1"
REACT_PATHS = [
    "reference/react-dom/client/createRoot",
    "reference/react-dom/client/hydrateRoot",
    "reference/react-dom/components/common",
    "reference/react-dom/components/form",
    "reference/react-dom/components/input",
    "reference/react-dom/components/select",
    "reference/react-dom/components/textarea",
    "reference/react-dom/createPortal",
    "reference/react-dom/flushSync",
    "reference/react-dom/hooks/useFormStatus",
    "reference/react-dom/server/renderToPipeableStream",
    "reference/react-dom/server/renderToStaticMarkup",
    "reference/react-dom/server/renderToString",
    "reference/react/Children",
    "reference/react/Component",
    "reference/react/Fragment",
    "reference/react/Profiler",
    "reference/react/PureComponent",
    "reference/react/StrictMode",
    "reference/react/Suspense",
    "reference/react/act",
    "reference/react/apis",
    "reference/react/cloneElement",
    "reference/react/components",
    "reference/react/createContext",
    "reference/react/createElement",
    "reference/react/forwardRef",
    "reference/react/hooks",
    "reference/react/isValidElement",
    "reference/react/lazy",
    "reference/react/legacy",
    "reference/react/memo",
    "reference/react/startTransition",
    "reference/react/useActionState",
    "reference/react/useCallback",
    "reference/react/useContext",
    "reference/react/useDebugValue",
    "reference/react/useDeferredValue",
    "reference/react/useEffect",
    "reference/react/useId",
    "reference/react/useImperativeHandle",
    "reference/react/useInsertionEffect",
    "reference/react/useLayoutEffect",
    "reference/react/useMemo",
    "reference/react/useReducer",
    "reference/react/useRef",
    "reference/react/useState",
    "reference/react/useSyncExternalStore",
    "reference/react/useTransition",
]

# TypeScript：官方手册页面（站点为当前版本手册，仅 release notes 为 5.6 版本化页面）。
TS_VERSION = "5.6.3"
TS_HANDBOOK_STEMS = [
    "basic-types",
    "classes",
    "conditional-types",
    "declaration-merging",
    "enums",
    "everyday-types",
    "functions",
    "generics",
    "indexed-access-types",
    "keyof-types",
    "literal-types",
    "mapped-types",
    "modules",
    "narrowing",
    "objects",
    "template-literal-types",
    "type-declarations",
    "typeof-types",
    "types-from-types",
    "unions-and-intersections",
]
TS_RELEASE_NOTES_URL = (
    "https://www.typescriptlang.org/docs/handbook/release-notes/typescript-5-6.html"
)


def fetch(url: str, timeout: float = 60.0) -> bytes:
    """下载 URL 并按 URL 哈希缓存到本地；网络错误最多重试 3 次。"""
    digest = hashlib.sha256(url.encode("utf-8")).hexdigest()[:24]
    cached = CACHE_DIR / digest
    if cached.is_file():
        return cached.read_bytes()
    request = urllib.request.Request(url, headers={"User-Agent": USER_AGENT})
    last_error: Exception | None = None
    for attempt in range(3):
        try:
            with urllib.request.urlopen(request, timeout=timeout) as response:
                body = response.read()
            CACHE_DIR.mkdir(parents=True, exist_ok=True)
            cached.write_bytes(body)
            return body
        except urllib.error.HTTPError as error:
            raise RuntimeError(f"download failed: {url}: HTTP {error.code}") from error
        except (urllib.error.URLError, TimeoutError, ConnectionError, OSError) as error:
            last_error = error
            time.sleep(1.5 * (attempt + 1))
    raise RuntimeError(f"download failed after retries: {url}: {last_error}") from last_error


def fetch_optional(url: str) -> bytes | None:
    """下载 URL；404 时返回 None。"""
    try:
        return fetch(url)
    except RuntimeError as error:
        if "HTTP 404" in str(error):
            return None
        raise


def slug(value: str) -> str:
    return re.sub(r"[^A-Za-z0-9._-]+", "_", value)


class CorpusBuilder:
    def __init__(self, out_dir: Path) -> None:
        self.out_dir = out_dir
        self.files_root = out_dir / "files"
        self.libraries: list[dict] = []

    def write_document(
        self,
        library: dict,
        source_url: str,
        fmt: str,
        name: str,
        content: bytes,
    ) -> None:
        relative = Path("files") / library["ecosystem"] / library["library"] / library["version"] / name
        target = self.out_dir / relative
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_bytes(content)
        library["documents"].append(
            {"source_url": source_url, "format": fmt, "path": relative.as_posix()}
        )

    def add_rust_crate(self, crate: str, version: str) -> None:
        library = {
            "ecosystem": "crates.io",
            "library": crate,
            "version": version,
            "source_url": f"https://docs.rs/{crate}/{version}/{crate.replace('-', '_')}/",
            "fidelity": "version-pinned docs.rs archive",
            "documents": [],
        }
        archive_url = f"https://docs.rs/crate/{crate}/{version}/download"
        body = fetch(archive_url)
        root = crate.replace("-", "_")
        with zipfile.ZipFile(io.BytesIO(body)) as archive:
            names = sorted(archive.namelist())
            if f"{root}/all.html" not in names:
                raise RuntimeError(f"{crate} {version}: archive has no {root}/all.html")
            pages = [
                name
                for name in names
                if name.startswith(f"{root}/") and name.endswith(".html")
            ]
            for entry in pages[:2000]:
                relative = entry[len(root) + 1 :]
                content = archive.read(entry)
                self.write_document(
                    library,
                    f"https://docs.rs/{crate}/{version}/{root}/{relative}",
                    "html",
                    f"{slug(relative)}",
                    content,
                )
        for doc_crate, doc_version, raw_url, source_url in RUST_GITHUB_DOCS:
            if doc_crate == crate and doc_version == version:
                content = fetch(raw_url)
                self.write_document(
                    library, source_url, "markdown", f"github-{slug(source_url.rsplit('/', 1)[-1])}", content
                )
        self.libraries.append(library)

    def add_python_library(self, spec: dict) -> None:
        library = {
            "ecosystem": "pypi",
            "library": spec["library"],
            "version": spec["version"],
            "source_url": f"https://github.com/{spec['owner']}/{spec['repo']}/tree/{spec['tag']}",
            "fidelity": "version-pinned GitHub tag archive (official docs directory)",
            "documents": [],
        }
        archive_url = (
            f"https://codeload.github.com/{spec['owner']}/{spec['repo']}/tar.gz/refs/tags/{spec['tag']}"
        )
        body = fetch(archive_url, timeout=120.0)
        with tarfile.open(fileobj=io.BytesIO(body), mode="r:gz") as archive:
            members = sorted(
                (member for member in archive.getmembers() if member.isfile()),
                key=lambda member: member.name,
            )
            for member in members:
                parts = member.name.split("/", 1)
                if len(parts) != 2:
                    continue
                path = parts[1]
                selected = path.startswith(spec["prefixes"]) or path in spec["root_files"]
                if not selected or not path.endswith((".md", ".markdown")):
                    continue
                extracted = archive.extractfile(member)
                if extracted is None:
                    continue
                content = extracted.read()
                source_url = (
                    f"https://github.com/{spec['owner']}/{spec['repo']}/blob/{spec['tag']}/{path}"
                )
                self.write_document(library, source_url, "markdown", slug(path), content)
        self.libraries.append(library)

    def add_zod(self) -> None:
        library = {
            "ecosystem": "npm",
            "library": ZOD["library"],
            "version": ZOD["version"],
            "source_url": f"https://raw.githubusercontent.com/{ZOD['owner']}/{ZOD['repo']}/{ZOD['tag']}/README.md",
            "fidelity": "version-pinned GitHub tag archive (package root Markdown)",
            "documents": [],
        }
        archive_url = (
            f"https://codeload.github.com/{ZOD['owner']}/{ZOD['repo']}/tar.gz/refs/tags/{ZOD['tag']}"
        )
        body = fetch(archive_url, timeout=120.0)
        with tarfile.open(fileobj=io.BytesIO(body), mode="r:gz") as archive:
            for member in sorted(archive.getmembers(), key=lambda item: item.name):
                if not member.isfile():
                    continue
                parts = member.name.split("/", 1)
                if len(parts) != 2:
                    continue
                path = parts[1]
                if "/" in path or not path.endswith(".md"):
                    continue
                extracted = archive.extractfile(member)
                if extracted is None:
                    continue
                source_url = (
                    f"https://raw.githubusercontent.com/{ZOD['owner']}/{ZOD['repo']}/{ZOD['tag']}/{path}"
                )
                self.write_document(library, source_url, "markdown", slug(path), extracted.read())
        self.libraries.append(library)

    def add_react(self) -> None:
        library = {
            "ecosystem": "npm",
            "library": "react",
            "version": REACT_VERSION,
            "source_url": "https://18.react.dev/reference/react",
            "fidelity": "official React 18 versioned documentation site (18.react.dev)",
            "documents": [],
        }
        for path in REACT_PATHS:
            url = f"https://18.react.dev/{path}"
            content = fetch_optional(url)
            if content is None:
                print(f"warning: react page unavailable, skipped: {url}", file=sys.stderr)
                continue
            self.write_document(library, url, "html", f"{slug(path)}.html", content)
        self.libraries.append(library)

    def add_typescript(self) -> None:
        library = {
            "ecosystem": "npm",
            "library": "typescript",
            "version": TS_VERSION,
            "source_url": TS_RELEASE_NOTES_URL,
            "fidelity": "current typescriptlang.org handbook (not version-pinned) + 5.6 release notes",
            "documents": [],
        }
        for stem in TS_HANDBOOK_STEMS:
            url = f"https://www.typescriptlang.org/docs/handbook/2/{stem}.html"
            content = fetch_optional(url)
            if content is None:
                url = f"https://www.typescriptlang.org/docs/handbook/{stem}.html"
                content = fetch(url)
            self.write_document(library, url, "html", f"handbook-{stem}.html", content)
        content = fetch(TS_RELEASE_NOTES_URL)
        self.write_document(
            library, TS_RELEASE_NOTES_URL, "html", "release-notes-5-6.html", content
        )
        self.libraries.append(library)

    def write_manifest(self) -> None:
        manifest = {
            "corpus_version": 1,
            "generated_by": "tests/eval/build_corpus.py",
            "libraries": self.libraries,
        }
        self.out_dir.mkdir(parents=True, exist_ok=True)
        (self.out_dir / "manifest.json").write_text(
            json.dumps(manifest, ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
        )
        total = sum(len(library["documents"]) for library in self.libraries)
        print(f"wrote {self.out_dir / 'manifest.json'}: {len(self.libraries)} libraries, {total} documents")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", type=Path, default=DEFAULT_OUT)
    args = parser.parse_args()
    out_dir = args.out if args.out.is_absolute() else REPO_ROOT / args.out
    builder = CorpusBuilder(out_dir)
    for crate, version in RUST_CRATES:
        builder.add_rust_crate(crate, version)
    for spec in PYTHON_GITHUB:
        builder.add_python_library(spec)
    builder.add_zod()
    builder.add_react()
    builder.add_typescript()
    builder.write_manifest()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
