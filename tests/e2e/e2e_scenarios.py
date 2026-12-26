"""真实世界端到端验收（场景 A–H）。

使用最新 release 二进制、独立临时数据目录、真实 MCP stdio 调用以及
真实 Claude Code / Codex 宿主进程完成。结果写入 `target/e2e_results.json`。

用法：python tests/e2e/e2e_scenarios.py [--scenario A|B|C|D|E|F|G|H ...]
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
from pathlib import Path
from typing import Any

sys.path.insert(0, str(Path(__file__).resolve().parent))
from mcp_stdio_client import McpStdioClient  # noqa: E402

ROOT = Path(__file__).resolve().parents[2]
BINARY = ROOT / "target" / "release" / "sag2agent.exe"
RUN = ROOT / "target" / "e2e-run"
OUTPUT = ROOT / "target" / "e2e_results.json"


# --------------------------------------------------------------------------- helpers


def fresh_dir(name: str) -> Path:
    path = RUN / name
    if path.exists():
        shutil.rmtree(path)
    path.mkdir(parents=True)
    return path


def write_text(path: Path, text: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text, encoding="utf-8")


def run_cli(args: list[str], timeout: float = 300.0, env: dict[str, str] | None = None) -> dict:
    environment = os.environ.copy()
    if env:
        environment.update(env)
    start = time.perf_counter()
    completed = subprocess.run(
        [str(BINARY), *args],
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        timeout=timeout,
        env=environment,
    )
    return {
        "returncode": completed.returncode,
        "stdout": completed.stdout,
        "stderr": completed.stderr,
        "elapsed_ms": round((time.perf_counter() - start) * 1000.0, 1),
    }


def parse_json(text: str) -> Any:
    text = text.strip()
    if not text:
        return None
    try:
        return json.loads(text)
    except json.JSONDecodeError:
        return {"raw": text[:2000]}


def minimal_host_env() -> dict[str, str]:
    """构造真实宿主子进程的最小环境变量集合，剔除任何密钥/令牌类变量。"""
    sensitive_markers = ("KEY", "TOKEN", "SECRET", "PASSWORD", "CREDENTIAL")
    env: dict[str, str] = {}
    for name, value in os.environ.items():
        upper = name.upper()
        if upper.startswith("SAG2AGENT_"):
            continue
        if any(marker in upper for marker in sensitive_markers):
            continue
        env[name] = value
    return env


def write_cargo_project(directory: Path, package: str, version: str) -> Path:
    directory.mkdir(parents=True, exist_ok=True)
    write_text(
        directory / "Cargo.toml",
        f"""[package]
name = "e2e-project"
version = "0.1.0"
edition = "2021"

[dependencies]
{package} = "={version}"
""",
    )
    write_text(
        directory / "Cargo.lock",
        f"""version = 3

[[package]]
name = "e2e-project"
version = "0.1.0"
dependencies = ["{package}"]

[[package]]
name = "{package}"
version = "{version}"
source = "registry+https://github.com/rust-lang/crates.io-index"
""",
    )
    return directory


def write_python_project(directory: Path, package: str, version: str) -> Path:
    directory.mkdir(parents=True, exist_ok=True)
    write_text(
        directory / "requirements.txt",
        f"{package}=={version}\n",
    )
    write_text(
        directory / "pyproject.toml",
        f"""[project]
name = "e2e-python"
version = "0.1.0"
requires-python = ">=3.10"
dependencies = ["{package}=={version}"]
""",
    )
    return directory


def write_js_project(directory: Path, package: str, version: str) -> Path:
    directory.mkdir(parents=True, exist_ok=True)
    write_text(
        directory / "package.json",
        json.dumps(
            {"name": "e2e-js", "version": "1.0.0", "dependencies": {package: version}},
            indent=2,
        ),
    )
    write_text(
        directory / "package-lock.json",
        json.dumps(
            {
                "name": "e2e-js",
                "version": "1.0.0",
                "lockfileVersion": 3,
                "packages": {
                    "": {"name": "e2e-js", "dependencies": {package: version}},
                    f"node_modules/{package}": {"version": version},
                },
            },
            indent=2,
        ),
    )
    return directory


def db_scalar(database: Path, sql: str, params: tuple = ()) -> Any:
    connection = sqlite3.connect(str(database))
    try:
        row = connection.execute(sql, params).fetchone()
        return row[0] if row else None
    finally:
        connection.close()


def db_rows(database: Path, sql: str, params: tuple = ()) -> list:
    connection = sqlite3.connect(str(database))
    try:
        return connection.execute(sql, params).fetchall()
    finally:
        connection.close()


def db_exec(database: Path, sql: str, params: tuple = ()) -> int:
    connection = sqlite3.connect(str(database))
    try:
        cursor = connection.execute(sql, params)
        connection.commit()
        return cursor.rowcount
    finally:
        connection.close()


def query(client: McpStdioClient, **arguments: Any) -> dict:
    response = client.call_tool("query_docs", arguments, timeout=300.0)
    if not response["ok"]:
        return {"ok": False, "error": response["error"]}
    return {"ok": True, "data": response["data"]}


def read_doc(client: McpStdioClient, **arguments: Any) -> dict:
    response = client.call_tool("read_doc", arguments, timeout=120.0)
    if not response["ok"]:
        return {"ok": False, "error": response["error"]}
    return {"ok": True, "data": response["data"]}


def evidence_urls(data: dict) -> list[str]:
    return [item["source_url"] for item in data.get("evidence", [])]


def evidence_snapshots(data: dict) -> list[str]:
    return sorted({item["snapshot_id"] for item in data.get("evidence", [])})


class Recorder:
    def __init__(self) -> None:
        self.scenarios: dict[str, dict] = {}

    def record(self, name: str, ok: bool, **details: Any) -> None:
        self.scenarios[name] = {"ok": ok, **details}
        status = "PASS" if ok else "FAIL"
        print(f"[{status}] {name}")
        if not ok:
            print(json.dumps(details, ensure_ascii=False, indent=2)[:3000])


# --------------------------------------------------------------------------- scenarios


def scenario_a(rec: Recorder) -> None:
    data_dir = fresh_dir("data-a")
    project = write_cargo_project(RUN / "proj-rust-140", "tokio", "1.40.0")
    client = McpStdioClient(BINARY, data_dir, stderr_path=RUN / "logs" / "a-serve.log")
    client.start()
    try:
        init = client.initialize()
        tools = client.list_tools()
        tool_names = sorted(tool["name"] for tool in tools)
        started = time.perf_counter()
        result = query(
            client,
            query="How do I spawn a task that runs to completion in tokio?",
            project_root=str(project),
        )
        elapsed = round((time.perf_counter() - started) * 1000.0, 1)
        if not result["ok"]:
            rec.record("A_first_use", False, error=result["error"])
            return
        data = result["data"]
        evidence = data.get("evidence", [])
        read = (
            read_doc(
                client,
                document_id=evidence[0]["document_id"],
                section=evidence[0]["section"],
            )
            if evidence
            else {"ok": False, "error": "no evidence"}
        )
        read_data = read.get("data", {}) if read["ok"] else {}
        read_content = read_data.get("content", "") if read["ok"] else ""
        snippet = evidence[0]["content"].strip()[:80] if evidence else ""
        read_ok = bool(
            read["ok"]
            and read_data.get("status") == "success"
            and read_content
            and (snippet in read_content or len(read_content) > 200)
        )
        database = data_dir / "knowledge.db"
        checks = {
            "status_success": data.get("status") == "success",
            "library_tokio": data.get("library") == "tokio",
            "resolved_version_1_40_0": data.get("resolved_version") == "1.40.0",
            "version_match_exact": data.get("version_match") == "exact",
            "freshness_verified": data.get("freshness") == "verified",
            "retrieval_mode_bm25": data.get("retrieval_mode") == "bm25",
            "evidence_present": len(evidence) > 0,
            "evidence_urls_match_version": all("/1.40.0/" in url for url in evidence_urls(data)),
            "single_snapshot": len(evidence_snapshots(data)) == 1,
            "read_doc_ok": read_ok,
            "no_stray_stdout": not client.stray_stdout,
            "tools_only_two": tool_names == ["query_docs", "read_doc"],
            "db_snapshot_created": db_scalar(database, "SELECT COUNT(*) FROM snapshots") == 1,
            "db_source_recorded": db_scalar(database, "SELECT COUNT(*) FROM sources") == 1,
        }
        rec.record(
            "A_first_use",
            all(checks.values()),
            checks=checks,
            elapsed_ms=elapsed,
            server_info=init.get("serverInfo"),
            tool_names=tool_names,
            response={
                "status": data.get("status"),
                "library": data.get("library"),
                "resolved_version": data.get("resolved_version"),
                "version_match": data.get("version_match"),
                "freshness": data.get("freshness"),
                "retrieval_mode": data.get("retrieval_mode"),
                "evidence_count": len(evidence),
                "first_source_url": evidence[0]["source_url"] if evidence else None,
                "first_section": evidence[0]["section"] if evidence else None,
                "snapshot_id": evidence_snapshots(data)[0] if evidence else None,
            },
            read_doc={
                "status": read_data.get("status"),
                "snapshot_id": read_data.get("snapshot_id"),
                "content_chars": len(read_content),
            },
            database_bytes=database.stat().st_size if database.exists() else 0,
        )
        # 供 B/C/G/H 复用的项目与快照信息
        (RUN / "a-context.json").write_text(
            json.dumps(
                {
                    "data_dir": str(data_dir),
                    "project": str(project),
                    "snapshot_id": evidence_snapshots(data)[0] if evidence else None,
                    "source_url": evidence[0]["source_url"] if evidence else None,
                },
                indent=2,
            ),
            encoding="utf-8",
        )
    finally:
        client.close()


def load_a_context() -> dict:
    return json.loads((RUN / "a-context.json").read_text(encoding="utf-8"))


def scenario_b(rec: Recorder) -> None:
    context = load_a_context()
    data_dir = Path(context["data_dir"])
    project = context["project"]
    database = data_dir / "knowledge.db"
    before_checked = db_scalar(database, "SELECT last_checked_at FROM sources ORDER BY created_at LIMIT 1")
    before_snapshots = db_scalar(database, "SELECT COUNT(*) FROM snapshots")
    client = McpStdioClient(BINARY, data_dir, stderr_path=RUN / "logs" / "b-serve.log")
    client.start()
    try:
        client.initialize()
        latencies = []
        results = []
        questions = [
            "How do I spawn a task that runs to completion in tokio?",
            "What does tokio::spawn return?",
            "How do I use tokio::sync::mpsc channel?",
            "How do I sleep asynchronously in tokio?",
            "How do I shut down a tokio runtime gracefully?",
        ]
        for question in questions:
            start = time.perf_counter()
            result = query(client, query=question, project_root=project)
            elapsed = round((time.perf_counter() - start) * 1000.0, 1)
            latencies.append(elapsed)
            if result["ok"]:
                data = result["data"]
                results.append(
                    {
                        "status": data.get("status"),
                        "snapshot_id": evidence_snapshots(data)[0] if data.get("evidence") else None,
                        "freshness": data.get("freshness"),
                        "retrieval_mode": data.get("retrieval_mode"),
                        "elapsed_ms": elapsed,
                    }
                )
            else:
                results.append({"ok": False, "error": result["error"]})
        after_checked = db_scalar(database, "SELECT last_checked_at FROM sources ORDER BY created_at LIMIT 1")
        after_snapshots = db_scalar(database, "SELECT COUNT(*) FROM snapshots")
        checks = {
            "all_success": all(item.get("status") == "success" for item in results),
            "same_snapshot_reused": all(
                item.get("snapshot_id") == context["snapshot_id"] for item in results
            ),
            "snapshots_unchanged": before_snapshots == after_snapshots,
            "source_not_revalidated": before_checked == after_checked,
            "fast_hot_queries": all(item.get("elapsed_ms", 99999) < 2000 for item in results),
            "freshness_verified": all(item.get("freshness") == "verified" for item in results),
        }
        rec.record(
            "B_repeat_use",
            all(checks.values()),
            checks=checks,
            latencies_ms=latencies,
            results=results,
            source_last_checked_at_unchanged=before_checked == after_checked,
        )
    finally:
        client.close()


def scenario_c(rec: Recorder) -> None:
    data_dir = fresh_dir("data-c")
    proj140 = write_cargo_project(RUN / "proj-c-140", "tokio", "1.40.0")
    proj138 = write_cargo_project(RUN / "proj-c-138", "tokio", "1.38.0")
    client = McpStdioClient(BINARY, data_dir, stderr_path=RUN / "logs" / "c-serve.log")
    client.start()
    try:
        client.initialize()
        question = "How do I wait for all tasks in a JoinSet with join_all?"
        r140 = query(client, query=question, project_root=str(proj140))
        r138 = query(client, query=question, project_root=str(proj138))
        if not (r140["ok"] and r138["ok"]):
            rec.record("C_version_difference", False, r140=r140, r138=r138)
            return
        d140, d138 = r140["data"], r138["data"]
        text140 = "\n".join(item["content"] for item in d140.get("evidence", []))
        text138 = "\n".join(item["content"] for item in d138.get("evidence", []))
        checks = {
            "v140_resolved": d140.get("resolved_version") == "1.40.0",
            "v138_resolved": d138.get("resolved_version") == "1.38.0",
            "v140_urls": all("/1.40.0/" in url for url in evidence_urls(d140)),
            "v138_urls": all("/1.38.0/" in url for url in evidence_urls(d138)),
            "distinct_snapshots": bool(
                evidence_snapshots(d140)
                and evidence_snapshots(d138)
                and set(evidence_snapshots(d140)).isdisjoint(evidence_snapshots(d138))
            ),
            "v140_mentions_join_all": "join_all" in text140,
            "v138_does_not_claim_join_all": "join_all" not in text138,
            "v140_success": d140.get("status") == "success",
            "v138_status_recorded": d138.get("status") in {"success", "no_evidence", "partial"},
        }
        rec.record(
            "C_version_difference",
            all(checks.values()),
            checks=checks,
            v140={
                "status": d140.get("status"),
                "resolved_version": d140.get("resolved_version"),
                "snapshot_id": evidence_snapshots(d140),
                "evidence_count": len(d140.get("evidence", [])),
                "first_url": evidence_urls(d140)[0] if d140.get("evidence") else None,
                "mentions_join_all": "join_all" in text140,
            },
            v138={
                "status": d138.get("status"),
                "resolved_version": d138.get("resolved_version"),
                "snapshot_id": evidence_snapshots(d138),
                "evidence_count": len(d138.get("evidence", [])),
                "first_url": evidence_urls(d138)[0] if d138.get("evidence") else None,
                "mentions_join_all": "join_all" in text138,
                "message": d138.get("message"),
            },
        )
    finally:
        client.close()


def scenario_d(rec: Recorder) -> None:
    details: dict[str, Any] = {}
    checks: dict[str, bool] = {}

    # Python / PyPI
    py_data = fresh_dir("data-d-python")
    py_proj = write_python_project(RUN / "proj-d-python", "fastapi", "0.115.0")
    client = McpStdioClient(BINARY, py_data, stderr_path=RUN / "logs" / "d-python.log")
    client.start()
    try:
        client.initialize()
        result = query(
            client,
            query="How do I install FastAPI with standard dependencies using pip?",
            project_root=str(py_proj),
        )
        data = result.get("data", {}) if result["ok"] else {}
        text = "\n".join(item["content"] for item in data.get("evidence", []))
        checks["python_ok"] = bool(result["ok"] and data.get("status") == "success")
        checks["python_ecosystem"] = data.get("library") == "fastapi"
        checks["python_version"] = data.get("resolved_version") == "0.115.0"
        checks["python_pypi_source"] = any("pypi.org/project/fastapi/0.115.0" in url for url in evidence_urls(data))
        checks["python_answer_present"] = "fastapi[standard]" in text
        details["python"] = {
            "status": data.get("status"),
            "library": data.get("library"),
            "resolved_version": data.get("resolved_version"),
            "freshness": data.get("freshness"),
            "evidence_count": len(data.get("evidence", [])),
            "first_url": evidence_urls(data)[0] if data.get("evidence") else None,
            "answer_present": "fastapi[standard]" in text,
        }
    finally:
        client.close()

    # JavaScript / npm
    js_data = fresh_dir("data-d-js")
    js_proj = write_js_project(RUN / "proj-d-js", "zod", "3.23.8")
    client = McpStdioClient(BINARY, js_data, stderr_path=RUN / "logs" / "d-js.log")
    client.start()
    try:
        client.initialize()
        result = query(
            client,
            query="How do I customize the error path in zod?",
            project_root=str(js_proj),
        )
        data = result.get("data", {}) if result["ok"] else {}
        text = "\n".join(item["content"] for item in data.get("evidence", []))
        checks["js_ok"] = bool(result["ok"] and data.get("status") == "success")
        checks["js_ecosystem"] = data.get("library") == "zod"
        checks["js_version"] = data.get("resolved_version") == "3.23.8"
        checks["js_npm_source"] = any("registry.npmjs.org/zod/-/zod-3.23.8.tgz" in url for url in evidence_urls(data))
        checks["js_answer_present"] = "path" in text
        details["javascript"] = {
            "status": data.get("status"),
            "library": data.get("library"),
            "resolved_version": data.get("resolved_version"),
            "freshness": data.get("freshness"),
            "evidence_count": len(data.get("evidence", [])),
            "first_url": evidence_urls(data)[0] if data.get("evidence") else None,
            "answer_present": "path" in text,
        }
    finally:
        client.close()

    rec.record("D_cross_ecosystem", all(checks.values()), checks=checks, **details)


def scenario_e(rec: Recorder) -> None:
    details: dict[str, Any] = {}
    checks: dict[str, bool] = {}

    # E1: 无缓存离线
    offline_data = fresh_dir("data-e-offline")
    client = McpStdioClient(
        BINARY,
        offline_data,
        env={"SAG2AGENT_AUTO_ACQUIRE_ENABLED": "false"},
        stderr_path=RUN / "logs" / "e1-offline.log",
    )
    client.start()
    try:
        client.initialize()
        result = query(
            client,
            query="How do I spawn a task in tokio?",
            library="tokio",
            ecosystem="crates.io",
            version="1.40.0",
        )
        data = result.get("data", {}) if result["ok"] else {}
        checks["offline_no_cache_honest"] = bool(
            result["ok"] and data.get("status") == "no_evidence" and data.get("message")
        )
        details["offline_no_cache"] = {
            "status": data.get("status"),
            "message": data.get("message"),
            "evidence_count": len(data.get("evidence", [])),
        }
    finally:
        client.close()

    # E2: 有缓存离线
    context = load_a_context()
    client = McpStdioClient(
        BINARY,
        Path(context["data_dir"]),
        env={"SAG2AGENT_AUTO_ACQUIRE_ENABLED": "false"},
        stderr_path=RUN / "logs" / "e2-offline-cache.log",
    )
    client.start()
    try:
        client.initialize()
        result = query(
            client,
            query="How do I spawn a task that runs to completion in tokio?",
            library="tokio",
            ecosystem="crates.io",
            version="1.40.0",
        )
        data = result.get("data", {}) if result["ok"] else {}
        checks["offline_with_cache_ok"] = bool(
            result["ok"] and data.get("status") == "success" and data.get("freshness") == "unverified"
        )
        details["offline_with_cache"] = {
            "status": data.get("status"),
            "freshness": data.get("freshness"),
            "evidence_count": len(data.get("evidence", [])),
            "message": data.get("message"),
        }
    finally:
        client.close()

    # E3: 来源更新失败 → 保留旧快照并标记 stale
    # 先用真实 MCP 自动采集 tokio 1.40.0（docs.rs），再注入失效的 HTTP 校验器并过期检查时间，
    # 使 `sync` 的真实条件请求在发送前被拒绝（HttpError::InvalidValidator），验证旧快照保留与 stale 标记。
    stale_data = fresh_dir("data-e-stale")
    stale_project = write_cargo_project(RUN / "proj-e-stale", "tokio", "1.40.0")
    client = McpStdioClient(BINARY, stale_data, stderr_path=RUN / "logs" / "e3-acquire.log")
    client.start()
    try:
        client.initialize()
        acquired = query(
            client,
            query="How do I spawn a task that runs to completion in tokio?",
            project_root=str(stale_project),
        )
    finally:
        client.close()
    before_snapshot = db_scalar(
        stale_data / "knowledge.db",
        "SELECT current_snapshot_id FROM library_versions LIMIT 1",
    )
    before_docs = db_scalar(stale_data / "knowledge.db", "SELECT COUNT(*) FROM documents")
    injected = db_exec(
        stale_data / "knowledge.db",
        "UPDATE sources SET etag = 'bad' || char(10) || 'validator', "
        "last_checked_at = '2000-01-01T00:00:00Z' "
        "WHERE url LIKE 'https://docs.rs/crate/tokio/1.40.0/download'",
    )
    sync = run_cli(
        ["--data-dir", str(stale_data), "sync", "--library", "tokio", "--version", "1.40.0"],
        timeout=120,
    )
    sync_json = parse_json(sync["stdout"])
    after_snapshot = db_scalar(
        stale_data / "knowledge.db",
        "SELECT current_snapshot_id FROM library_versions LIMIT 1",
    )
    after_docs = db_scalar(stale_data / "knowledge.db", "SELECT COUNT(*) FROM documents")
    details["stale_sync"] = {
        "acquired_status": acquired.get("data", {}).get("status") if acquired.get("ok") else acquired.get("error"),
        "injected_rows": injected,
        "sync_returncode": sync["returncode"],
        "sync_output": sync_json,
        "snapshot_before": before_snapshot,
        "snapshot_after": after_snapshot,
        "documents_before": before_docs,
        "documents_after": after_docs,
    }
    checks["stale_sync_keeps_snapshot"] = bool(
        before_snapshot
        and sync["returncode"] == 0
        and before_snapshot == after_snapshot
        and before_docs == after_docs
    )
    checks["stale_sync_reports_stale"] = bool(
        isinstance(sync_json, dict)
        and sync_json.get("summary", {}).get("stale") == 1
    )
    client = McpStdioClient(BINARY, stale_data, stderr_path=RUN / "logs" / "e3-stale-query.log")
    client.start()
    try:
        client.initialize()
        result = query(
            client,
            query="How do I spawn a task that runs to completion in tokio?",
            library="tokio",
            ecosystem="crates.io",
            version="1.40.0",
        )
        data = result.get("data", {}) if result["ok"] else {}
        details["stale_query"] = {
            "status": data.get("status"),
            "freshness": data.get("freshness"),
            "evidence_count": len(data.get("evidence", [])),
            "message": data.get("message"),
            "snapshot_id": evidence_snapshots(data)[0] if data.get("evidence") else None,
        }
        checks["stale_query_uses_old_snapshot"] = bool(
            result["ok"]
            and data.get("status") == "success"
            and data.get("evidence")
            and evidence_snapshots(data)[0] == before_snapshot
        )
        checks["stale_freshness_reported"] = data.get("freshness") in {"stale", "unverified"}
    finally:
        client.close()

    # E4: 未在远程来源索引的本地文档执行 sync，必须如实失败且不破坏现有数据。
    missing_data = fresh_dir("data-e-missing")
    sample = missing_data / "fakelib.md"
    write_text(
        sample,
        "# Fakelib Guide\n\n## Widgets\n\nFakelib widgets provide deterministic widget configuration for tests.\n"
        "Widget retries use exponential backoff and bounded queues.\n",
    )
    ingest = run_cli(
        [
            "--data-dir",
            str(missing_data),
            "ingest",
            str(sample),
            "--library",
            "fakelib",
            "--version",
            "1.0.0",
            "--ecosystem",
            "crates.io",
        ]
    )
    missing_before = db_scalar(
        missing_data / "knowledge.db",
        "SELECT current_snapshot_id FROM library_versions LIMIT 1",
    )
    missing_sync = run_cli(
        ["--data-dir", str(missing_data), "sync", "--library", "fakelib", "--version", "1.0.0"],
        timeout=120,
    )
    missing_json = parse_json(missing_sync["stdout"])
    missing_after = db_scalar(
        missing_data / "knowledge.db",
        "SELECT current_snapshot_id FROM library_versions LIMIT 1",
    )
    details["missing_remote_sync"] = {
        "ingest_returncode": ingest["returncode"],
        "sync_returncode": missing_sync["returncode"],
        "sync_output": missing_json,
        "snapshot_before": missing_before,
        "snapshot_after": missing_after,
    }
    checks["missing_remote_sync_reports_failure"] = bool(
        ingest["returncode"] == 0
        and missing_sync["returncode"] != 0
        and isinstance(missing_json, dict)
        and missing_json.get("summary", {}).get("failed") == 1
        and missing_before == missing_after
    )
    doctor = run_cli(["--data-dir", str(missing_data), "doctor"])
    details["doctor"] = {
        "returncode": doctor["returncode"],
        "output": parse_json(doctor["stdout"]),
    }
    checks["doctor_ok"] = doctor["returncode"] == 0

    rec.record("E_real_failures", all(checks.values()), checks=checks, **details)


def read_env_file() -> dict[str, str]:
    path = ROOT / ".env"
    values: dict[str, str] = {}
    if not path.exists():
        return values
    for line in path.read_text(encoding="utf-8").splitlines():
        line = line.strip()
        if not line or line.startswith("#") or "=" not in line:
            continue
        key, _, value = line.partition("=")
        values[key.strip()] = value.strip().strip('"').strip("'")
    return values


def scenario_f(rec: Recorder) -> None:
    """真实 SAG2 + JEV：预算受限的小规模多跳检索，并与同一快照的 BM25 结果对照。

    优先使用本机已安装的 Ollama `tev1:0.8b` 真实决策模型（完全离线、零费用），
    仅当本地不可用且显式启用 SAG2AGENT_JEV_REMOTE_ENABLED=true 时读取 `.env` 中的远程 JEV 配置。
    """
    local_endpoint = os.environ.get(
        "SAG2AGENT_JEV_LOCAL_ENDPOINT", "http://localhost:11434/v1/systemone"
    )
    local_model = os.environ.get("SAG2AGENT_JEV_MODEL", "tev1:0.8b")
    local_ok = False
    try:
        with urllib.request.urlopen(local_endpoint.replace("/v1/systemone", "/api/tags"), timeout=3) as resp:
            tags = json.loads(resp.read().decode("utf-8", "replace"))
            local_ok = any(item.get("name") == local_model for item in tags.get("models", []))
    except Exception:  # noqa: BLE001
        local_ok = False
    if not local_ok and os.environ.get("SAG2AGENT_JEV_REMOTE_ENABLED", "").lower() != "true":
        raise RuntimeError("Local JEV unavailable. Remote evaluation requires explicit opt-in.")
    env_file = {} if local_ok else read_env_file()
    key = env_file.get("SAG2AGENT_JEV_API_KEY_ENV", "")
    model = env_file.get("SAG2AGENT_JEV_MODEL", "lingdt-decision-1.0")
    endpoint = env_file.get("SAG2AGENT_JEV_ENDPOINT", "https://jevmodel.org/v1/systemone")
    if local_ok:
        endpoint, model = local_endpoint, local_model
    context = load_a_context()
    data_dir = Path(context["data_dir"])
    details: dict[str, Any] = {
        "endpoint": endpoint,
        "model": model,
        "local_model": local_ok,
    }
    budget = {
        "SAG2AGENT_SAG2_CANDIDATE_LIMIT": "8",
        "SAG2AGENT_SAG2_SEED_LIMIT": "3",
        "SAG2AGENT_SAG2_TERM_LIMIT": "4",
        "SAG2AGENT_SAG2_PROTECTED_LIMIT": "3",
        "SAG2AGENT_SAG2_EXPANSION_ROUNDS": "0",
        "SAG2AGENT_SAG2_PER_TERM_LIMIT": "8",
        "SAG2AGENT_SAG2_FINAL_INCOMING_LIMIT": "8",
        "SAG2AGENT_SAG2_JUDGMENT_BUDGET": "8",
        "SAG2AGENT_SAG2_MODEL_BATCH_SIZE": "8",
    }
    details["budget"] = budget

    # 1. 直接探测 JEV 服务与免费余额（只发 1 个候选；不输出密钥）。
    probe_body = {
        "state": json.dumps(
            {"original_question": "probe", "previously_retrieved_evidence": []}
        ),
        "model": model,
        "questions": {
            "candidate_1": {
                "type": "noul",
                "instructions": {
                    "question": "Is this candidate necessary evidence?",
                    "candidate_title": "Probe",
                    "candidate_passage": "Probe passage.",
                },
                "criteria": {"true": "yes", "false": "no"},
            }
        },
    }
    if local_ok:
        request = urllib.request.Request(
            endpoint,
            data=json.dumps(probe_body).encode("utf-8"),
            headers={"Content-Type": "application/json"},
            method="POST",
        )
        try:
            with urllib.request.urlopen(request, timeout=30) as response:
                details["probe"] = {
                    "status": response.status,
                    "body": response.read().decode("utf-8", "replace")[:500],
                }
        except Exception as error:  # noqa: BLE001
            details["probe"] = {"error": str(error)}
        probe_ok = details["probe"].get("status") == 200
        env = {
            "SAG2AGENT_JEV_LOCAL_ENDPOINT": endpoint,
            "SAG2AGENT_JEV_MODEL": model,
            **budget,
        }
    else:
        request = urllib.request.Request(
            endpoint,
            data=json.dumps(probe_body).encode("utf-8"),
            headers={
                "Authorization": f"Bearer {key}",
                "Content-Type": "application/json",
                "Accept-Encoding": "identity",
            },
            method="POST",
        )
        try:
            with urllib.request.urlopen(request, timeout=30) as response:
                body = response.read().decode("utf-8", "replace")
                details["probe"] = {
                    "status": response.status,
                    "tokens_remaining": response.headers.get("x-tokens-remaining"),
                    "body": body[:500],
                }
        except urllib.error.HTTPError as error:
            body = error.read().decode("utf-8", "replace")
            details["probe"] = {
                "status": error.code,
                "tokens_remaining": error.headers.get("x-tokens-remaining"),
                "body": body[:500],
            }
        except Exception as error:  # noqa: BLE001
            details["probe"] = {"error": str(error)}
        probe_ok = details["probe"].get("status") == 200
        env = {
            "SAG2AGENT_JEV_REMOTE_ENABLED": "true",
            "SAG2AGENT_JEV_PROVIDER": "system-one",
            "SAG2AGENT_JEV_MODEL": model,
            "SAG2AGENT_JEV_ENDPOINT": endpoint,
            "SAG2AGENT_JEV_API_KEY": key,
            "SAG2AGENT_JEV_AUTH_SCHEME": "bearer",
            **budget,
        }

    question = "How do I spawn a task that runs to completion in tokio?"
    client = McpStdioClient(
        BINARY, data_dir, env=env, stderr_path=RUN / "logs" / "f-sag2.log"
    )
    client.start()
    try:
        client.initialize()
        start = time.perf_counter()
        result = query(
            client,
            query=question,
            library="tokio",
            ecosystem="crates.io",
            version="1.40.0",
        )
        elapsed = round((time.perf_counter() - start) * 1000.0, 1)
        data = result.get("data", {}) if result["ok"] else {}
        metrics = data.get("retrieval_metrics") or {}
        sag2_urls = evidence_urls(data)
        details["sag2_query"] = {
            "ok": result["ok"],
            "elapsed_ms": elapsed,
            "status": data.get("status"),
            "retrieval_mode": data.get("retrieval_mode"),
            "message": data.get("message"),
            "retrieval_metrics": metrics,
            "evidence_count": len(data.get("evidence", [])),
            "evidence_urls": sag2_urls[:8],
            "snapshot_ids": evidence_snapshots(data),
            "stray_stdout": client.stray_stdout[:5],
        }
    finally:
        client.close()

    # 2. 同一快照、同一问题的 BM25 对照（关闭 JEV）。
    bm25_client = McpStdioClient(
        BINARY,
        data_dir,
        env={"SAG2AGENT_JEV_REMOTE_ENABLED": "false"},
        stderr_path=RUN / "logs" / "f-bm25.log",
    )
    bm25_client.start()
    try:
        bm25_client.initialize()
        start = time.perf_counter()
        bm25_result = query(
            bm25_client,
            query=question,
            library="tokio",
            ecosystem="crates.io",
            version="1.40.0",
        )
        bm25_elapsed = round((time.perf_counter() - start) * 1000.0, 1)
        bm25_data = bm25_result.get("data", {}) if bm25_result["ok"] else {}
        bm25_urls = evidence_urls(bm25_data)
        details["bm25_query"] = {
            "ok": bm25_result["ok"],
            "elapsed_ms": bm25_elapsed,
            "status": bm25_data.get("status"),
            "retrieval_mode": bm25_data.get("retrieval_mode"),
            "evidence_count": len(bm25_data.get("evidence", [])),
            "evidence_urls": bm25_urls[:8],
            "top_url_shared": bool(set(sag2_urls[:3]) & set(bm25_urls[:3])),
        }
    finally:
        bm25_client.close()

    mode = details["sag2_query"].get("retrieval_mode")
    status = details["sag2_query"].get("status")
    evidence = details["sag2_query"].get("evidence_count", 0)
    message = details["sag2_query"].get("message") or ""
    judgments = metrics.get("judgments") or 0
    rounds = metrics.get("rounds") or 0
    requests = metrics.get("model_requests") or 0
    real_sag2_completed = bool(
        details["sag2_query"]["ok"]
        and mode == "sag2_jev"
        and status == "success"
        and evidence > 0
        and judgments > 0
        and rounds > 0
    )
    real_sag2_partial = bool(
        details["sag2_query"]["ok"]
        and mode == "sag2_jev"
        and status == "partial"
        and evidence > 0
        and bool(message)
        and judgments > 0
    )
    quota_fallback = bool(
        details["sag2_query"]["ok"]
        and mode == "bm25"
        and status in {"partial", "success"}
        and evidence > 0
        and bool(message)
        and any(
            token in message.lower()
            for token in ("quota", "402", "429", "unavailable", "insufficient")
        )
    )
    honest_outcome = real_sag2_completed or real_sag2_partial or quota_fallback
    details["outcome"] = (
        "real_sag2_completed"
        if real_sag2_completed
        else "real_sag2_partial"
        if real_sag2_partial
        else "blocked_quota_honest_bm25_fallback"
        if quota_fallback
        else "unexpected"
    )
    checks = {
        "probe_ok": probe_ok,
        "evidence_present": evidence > 0,
        "honest_outcome": honest_outcome,
        "not_disguised_as_sag2": not (
            mode == "sag2_jev" and status == "success" and judgments == 0
        ),
        "jev_metrics_recorded": bool(metrics) and requests > 0,
        "budget_respected": judgments <= 8,
        "bm25_comparison": bool(details["bm25_query"]["ok"])
        and details["bm25_query"].get("evidence_count", 0) > 0,
    }
    rec.record("F_real_sag2_jev", all(checks.values()), checks=checks, **details)


def scenario_g(rec: Recorder) -> None:
    context = load_a_context()
    client = McpStdioClient(
        BINARY, Path(context["data_dir"]), stderr_path=RUN / "logs" / "g-insufficient.log"
    )
    client.start()
    try:
        client.initialize()
        zero = query(
            client,
            query="xylophone zzzqqq plughquux",
            library="tokio",
            ecosystem="crates.io",
            version="1.40.0",
        )
        zero_data = zero.get("data", {}) if zero["ok"] else {}
        missing_doc = read_doc(client, document_id="doc_doesnotexist")
        missing_data = missing_doc.get("data", {}) if missing_doc["ok"] else {}
        wrong_snapshot = read_doc(
            client,
            document_id="doc_doesnotexist",
            snapshot_id="snap_doesnotexist",
        )
        wrong_data = wrong_snapshot.get("data", {}) if wrong_snapshot["ok"] else {}
        overlapping = query(
            client,
            query="How do I launch a rocket to Mars using tokio?",
            library="tokio",
            ecosystem="crates.io",
            version="1.40.0",
        )
        overlap_data = overlapping.get("data", {}) if overlapping["ok"] else {}
        checks = {
            "zero_match_no_evidence": bool(
                zero["ok"]
                and zero_data.get("status") == "no_evidence"
                and zero_data.get("evidence") == []
                and zero_data.get("message")
            ),
            "missing_document_no_evidence": bool(
                missing_doc["ok"] and missing_data.get("status") == "no_evidence"
            ),
            "wrong_snapshot_no_evidence": bool(
                wrong_snapshot["ok"] and wrong_data.get("status") == "no_evidence"
            ),
            "no_fabricated_answer_field": "answer" not in overlap_data,
        }
        rec.record(
            "G_insufficient_evidence",
            all(checks.values()),
            checks=checks,
            zero_match={
                "status": zero_data.get("status"),
                "message": zero_data.get("message"),
                "evidence_count": len(zero_data.get("evidence", [])),
            },
            missing_document={
                "status": missing_data.get("status"),
                "message": missing_data.get("message"),
            },
            wrong_snapshot={
                "status": wrong_data.get("status"),
                "message": wrong_data.get("message"),
            },
            lexical_overlap={
                "status": overlap_data.get("status"),
                "evidence_count": len(overlap_data.get("evidence", [])),
                "note": "BM25 无语义阈值：词汇重叠的域外问题会返回字面匹配证据，属于已知局限，未伪造答案字段。",
            },
        )
    finally:
        client.close()


def scenario_h(rec: Recorder) -> None:
    context = load_a_context()
    project = Path(context["project"])
    data_dir = Path(context["data_dir"])
    database = data_dir / "knowledge.db"
    details: dict[str, Any] = {}
    checks: dict[str, bool] = {}

    # --- Claude Code ---
    init = run_cli(
        [
            "--data-dir",
            str(data_dir),
            "init",
            "--host",
            "claude",
            "--scope",
            "project",
            "--project-root",
            str(project),
        ]
    )
    init_json = parse_json(init["stdout"])
    details["claude_init"] = {"returncode": init["returncode"], "output": init_json}
    mcp_config = project / ".mcp.json"
    checks["claude_config_created"] = bool(
        init["returncode"] == 0 and mcp_config.exists()
    )
    runs_before = db_scalar(database, "SELECT COUNT(*) FROM retrieval_runs")
    prompt = (
        "Use sag2agent query_docs and read_doc to find the exact tokio version in Cargo.lock "
        "and the API to spawn a task. Answer with API name and source URL."
    )
    # 使用系统临时目录中的隔离宿主配置目录，避免修改用户真实全局配置；同时在本次子进程
    # 中自动批准本项目的两个只读 MCP 工具，使真实宿主调用在无交互终端下可完成。
    # 临时目录在场景结束时删除，真实登录凭据不会留在仓库工作树中。
    host_tmp = Path(tempfile.mkdtemp(prefix="sag2agent-e2e-hosts-"))
    claude_home = host_tmp / "claude-home"
    claude_home.mkdir(parents=True, exist_ok=True)
    # 复制本机已登录的会话凭据到临时隔离目录（只读来源，不修改用户真实配置）
    for name in (".credentials.json",):
        source = Path.home() / ".claude" / name
        if source.exists():
            (claude_home / name).write_bytes(source.read_bytes())
    codex_home = host_tmp / "codex-home"
    codex_home.mkdir(parents=True, exist_ok=True)
    source_auth = Path.home() / ".codex" / "auth.json"
    if source_auth.exists():
        (codex_home / "auth.json").write_bytes(source_auth.read_bytes())
    agent_env = minimal_host_env()
    agent_env["CLAUDE_CONFIG_DIR"] = str(claude_home)
    agent_env.pop("CLAUDECODE", None)
    claude_start = time.perf_counter()
    try:
        completed = subprocess.run(
            [
                "claude",
                "-p",
                prompt,
                "--permission-mode",
                "bypassPermissions",
                "--mcp-config",
                str(mcp_config),
                "--strict-mcp-config",
                "--allowedTools",
                "mcp__sag2agent__query_docs,mcp__sag2agent__read_doc",
                "--output-format",
                "json",
                "--max-turns",
                "6",
            ],
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=300,
            cwd=str(project),
            env=agent_env,
            shell=(os.name == "nt"),
        )
        claude_elapsed = round((time.perf_counter() - claude_start) * 1000.0, 1)
        claude_json = parse_json(completed.stdout)
        result_text = claude_json.get("result", "") if isinstance(claude_json, dict) else ""
        runs_after = db_scalar(database, "SELECT COUNT(*) FROM retrieval_runs")
        checks["claude_ran"] = completed.returncode == 0 and bool(result_text)
        checks["claude_called_mcp"] = bool(runs_after and runs_before is not None and runs_after > runs_before)
        checks["claude_answered_with_version"] = bool(
            "1.40.0" in result_text or "docs.rs/tokio/1.40.0" in result_text
        )
        details["claude"] = {
            "returncode": completed.returncode,
            "elapsed_ms": claude_elapsed,
            "result": result_text[:2000],
            "is_error": claude_json.get("is_error") if isinstance(claude_json, dict) else None,
            "num_turns": claude_json.get("num_turns") if isinstance(claude_json, dict) else None,
            "total_cost_usd": claude_json.get("total_cost_usd") if isinstance(claude_json, dict) else None,
            "retrieval_runs_before": runs_before,
            "retrieval_runs_after": runs_after,
            "stderr_tail": completed.stderr[-500:],
        }
    except Exception as error:  # noqa: BLE001
        details["claude"] = {"error": str(error)}
        checks["claude_ran"] = False
        checks["claude_called_mcp"] = False
        checks["claude_answered_with_version"] = False

    # --- Codex ---
    runs_before = db_scalar(database, "SELECT COUNT(*) FROM retrieval_runs")
    agent_env["CODEX_HOME"] = str(codex_home)
    codex_start = time.perf_counter()
    binary_forward = str(BINARY).replace("\\", "/")
    data_forward = str(data_dir).replace("\\", "/")
    try:
        completed = subprocess.run(
            [
                "codex",
                "exec",
                "--json",
                "--skip-git-repo-check",
                "--approve-for-me",
                "-c",
                "approval_policy='never'",
                "-c",
                f'mcp_servers.sag2agent.command="{binary_forward}"',
                "-c",
                f'mcp_servers.sag2agent.args=["serve", "--data-dir", "{data_forward}"]',
                prompt,
            ],
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=360,
            cwd=str(project),
            env=agent_env,
            shell=(os.name == "nt"),
        )
        codex_elapsed = round((time.perf_counter() - codex_start) * 1000.0, 1)
        events = []
        for line in completed.stdout.splitlines():
            line = line.strip()
            if not line.startswith("{"):
                continue
            try:
                events.append(json.loads(line))
            except json.JSONDecodeError:
                continue
        final_text = "\n".join(
            event.get("item", {}).get("text", "")
            for event in events
            if event.get("type") == "item.completed"
            and event.get("item", {}).get("type") == "agent_message"
        )
        mcp_calls = [
            event
            for event in events
            if "mcp" in json.dumps(event).lower()
            and event.get("type") in {"item.started", "item.completed"}
        ]
        runs_after = db_scalar(database, "SELECT COUNT(*) FROM retrieval_runs")
        checks["codex_ran"] = completed.returncode == 0 and bool(final_text)
        checks["codex_called_mcp"] = bool(runs_after and runs_before is not None and runs_after > runs_before)
        checks["codex_answered_with_version"] = bool(
            "1.40.0" in final_text or "docs.rs/tokio/1.40.0" in final_text
        )
        details["codex"] = {
            "returncode": completed.returncode,
            "elapsed_ms": codex_elapsed,
            "final_text": final_text[:2000],
            "event_types": sorted({event.get("type", "?") for event in events}),
            "mcp_event_count": len(mcp_calls),
            "retrieval_runs_before": runs_before,
            "retrieval_runs_after": runs_after,
            "stderr_tail": completed.stderr[-600:],
        }
    except Exception as error:  # noqa: BLE001
        details["codex"] = {"error": str(error)}
        checks["codex_ran"] = False
        checks["codex_called_mcp"] = False
        checks["codex_answered_with_version"] = False

    shutil.rmtree(host_tmp, ignore_errors=True)
    rec.record("H_real_coding_agents", all(checks.values()), checks=checks, **details)


SCENARIOS = {
    "A": scenario_a,
    "B": scenario_b,
    "C": scenario_c,
    "D": scenario_d,
    "E": scenario_e,
    "F": scenario_f,
    "G": scenario_g,
    "H": scenario_h,
}


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--scenario", nargs="+", choices=SCENARIOS, default=list(SCENARIOS))
    args = parser.parse_args()
    if not BINARY.exists():
        raise SystemExit(f"missing release binary: {BINARY}")
    RUN.mkdir(parents=True, exist_ok=True)
    (RUN / "logs").mkdir(exist_ok=True)
    # 单次结果只包含本次执行，禁止把旧二进制的成功记录混入当前验收。
    recorder = Recorder()
    order = ["A", "B", "C", "D", "E", "F", "G", "H"]
    selected = [name for name in order if name in args.scenario]
    durations: dict[str, float] = {}
    for name in selected:
        started = time.perf_counter()
        try:
            SCENARIOS[name](recorder)
        except Exception as error:  # noqa: BLE001
            recorder.record(f"{name}_crashed", False, error=repr(error))
        durations[name] = round((time.perf_counter() - started) * 1000.0, 1)
    payload = {
        "generated_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "binary": str(BINARY.relative_to(ROOT)),
        "binary_bytes": BINARY.stat().st_size,
        "durations_ms": durations,
        "scenarios": recorder.scenarios,
    }
    OUTPUT.write_text(json.dumps(payload, ensure_ascii=False, indent=2), encoding="utf-8")
    failed = [name for name, item in recorder.scenarios.items() if not item.get("ok")]
    print(f"completed {len(selected)} scenarios; failed: {failed}")
    if failed:
        raise SystemExit(1)


if __name__ == "__main__":
    main()
