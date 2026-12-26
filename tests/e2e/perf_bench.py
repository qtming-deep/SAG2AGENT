"""SAG2Agent-MCP release 二进制性能基准。

测量项（对应 NFR-01 / 总体技术方案性能目标）：
1. 冷启动 `status`：初始化完成后进程冷启动耗时。
2. 冷启动 `serve` + MCP initialize 握手耗时。
3. 热缓存 BM25 检索延迟（真实 MCP stdio `query_docs` 往返，含自动采集缓存检查）。
4. 进程内检索延迟（通过 --eval-results 指定 eval_harness 结果，可选对比）。
5. `read_doc` 延迟。
6. CLI `search` 延迟。
7. 空闲 RSS 与检索后 RSS。

输出 `target/perf_results.json`，包含硬件/系统/toolchain/语料描述。
"""

from __future__ import annotations

import json
import os
import platform
import shutil
import sqlite3
import statistics
import subprocess
import sys
import time
from pathlib import Path

import psutil

sys.path.insert(0, str(Path(__file__).resolve().parent))
from mcp_stdio_client import McpStdioClient  # noqa: E402

ROOT = Path(__file__).resolve().parents[2]
BINARY = ROOT / "target" / "release" / "sag2agent.exe"
EVAL_DB = ROOT / "target" / "eval-corpus" / "eval.db"
PERF_DATA_DIR = ROOT / "target" / "perf-data"
PERF_DB = PERF_DATA_DIR / "knowledge.db"
QUESTIONS = [
    ROOT / "docs" / "test" / "eval" / "questions_rust.json",
    ROOT / "docs" / "test" / "eval" / "questions_python.json",
    ROOT / "docs" / "test" / "eval" / "questions_js.json",
]
OUTPUT = ROOT / "target" / "perf_results.json"


def percentile(sorted_values: list[float], p: float) -> float:
    if not sorted_values:
        return 0.0
    index = min(len(sorted_values) - 1, max(0, round((p / 100.0) * (len(sorted_values) - 1))))
    return sorted_values[index]


def summarize(latencies_ms: list[float]) -> dict[str, float]:
    values = sorted(latencies_ms)
    return {
        "count": len(values),
        "min_ms": round(values[0], 3),
        "mean_ms": round(statistics.fmean(values), 3),
        "median_ms": round(statistics.median(values), 3),
        "p95_ms": round(percentile(values, 95), 3),
        "p99_ms": round(percentile(values, 99), 3),
        "max_ms": round(values[-1], 3),
    }


def prepare_database() -> None:
    """仅当使用默认 perf-data 目录且库不存在时，从 eval 数据库复制一份。

    传入 `--data-dir target/perf-clean` 时直接使用该目录中由真实自动采集
    路径生成的 `knowledge.db`，不做任何复制。
    """
    if PERF_DB.exists():
        return
    if PERF_DATA_DIR.resolve() != (ROOT / "target" / "perf-data").resolve():
        raise SystemExit(f"missing database: {PERF_DB}")
    if not EVAL_DB.exists():
        raise SystemExit(f"missing eval database: {EVAL_DB}")
    PERF_DATA_DIR.mkdir(parents=True, exist_ok=True)
    shutil.copy2(EVAL_DB, PERF_DB)
    for suffix in ("-wal", "-shm"):
        sidecar = EVAL_DB.with_name(EVAL_DB.name + suffix)
        if sidecar.exists():
            shutil.copy2(sidecar, PERF_DB.with_name(PERF_DB.name + suffix))


def load_snapshots() -> dict[tuple[str, str, str], dict[str, str]]:
    connection = sqlite3.connect(str(PERF_DB))
    rows = connection.execute(
        """
        SELECT l.ecosystem, l.name, lv.version, lv.current_snapshot_id
        FROM library_versions lv JOIN libraries l ON l.id = lv.library_id
        WHERE lv.current_snapshot_id IS NOT NULL
        """
    ).fetchall()
    connection.close()
    return {
        (ecosystem, library, version): {"snapshot_id": snapshot_id}
        for ecosystem, library, version, snapshot_id in rows
    }


def load_questions(snapshots: dict[tuple[str, str, str], dict[str, str]]) -> list[dict]:
    selected = []
    for path in QUESTIONS:
        payload = json.loads(path.read_text(encoding="utf-8"))
        for question in payload["questions"]:
            key = (question["ecosystem"], question["library"], question["version"])
            if key in snapshots:
                selected.append(question)
    # 用全部可答题轮转，避免单题热点偏差。
    return selected


def measure_cold_status(runs: int = 12) -> dict:
    latencies = []
    for _ in range(runs):
        start = time.perf_counter()
        completed = subprocess.run(
            [str(BINARY), "--data-dir", str(PERF_DATA_DIR), "status"],
            capture_output=True,
            text=True,
            encoding="utf-8",
            timeout=60,
        )
        elapsed = (time.perf_counter() - start) * 1000.0
        if completed.returncode != 0:
            raise RuntimeError(f"status failed: {completed.stderr}")
        latencies.append(elapsed)
    return summarize(latencies)


def measure_cold_serve_initialize(runs: int = 8) -> dict:
    latencies = []
    for index in range(runs):
        client = McpStdioClient(
            BINARY, PERF_DATA_DIR, stderr_path=ROOT / "target" / "perf-data" / f"serve-{index}.log"
        )
        start = time.perf_counter()
        client.start()
        client.initialize()
        elapsed = (time.perf_counter() - start) * 1000.0
        latencies.append(elapsed)
        client.close()
    return summarize(latencies)


def measure_mcp_queries(questions: list[dict], total: int = 120) -> dict:
    client = McpStdioClient(
        BINARY, PERF_DATA_DIR, stderr_path=ROOT / "target" / "perf-data" / "serve-query.log"
    )
    client.start()
    try:
        client.initialize()
        tools = client.list_tools()
        tool_names = sorted(tool["name"] for tool in tools)
        # 预热（打开连接、OS 文件缓存、SQLite 页缓存）。
        for question in questions[:8]:
            client.call_tool(
                "query_docs",
                {
                    "query": question["question"],
                    "library": question["library"],
                    "ecosystem": question["ecosystem"],
                    "version": question["version"],
                },
            )
        latencies = []
        statuses: dict[str, int] = {}
        modes: dict[str, int] = {}
        first_evidence = None
        for index in range(total):
            question = questions[index % len(questions)]
            start = time.perf_counter()
            response = client.call_tool(
                "query_docs",
                {
                    "query": question["question"],
                    "library": question["library"],
                    "ecosystem": question["ecosystem"],
                    "version": question["version"],
                },
            )
            elapsed = (time.perf_counter() - start) * 1000.0
            if not response["ok"]:
                raise RuntimeError(f"query_docs failed: {response}")
            data = response["data"]
            latencies.append(elapsed)
            status = data.get("status", "unknown")
            statuses[status] = statuses.get(status, 0) + 1
            mode = data.get("retrieval_mode", "unknown")
            modes[mode] = modes.get(mode, 0) + 1
            if first_evidence is None and data.get("evidence"):
                first_evidence = data["evidence"][0]

        read_latencies = []
        if first_evidence is not None:
            for _ in range(30):
                start = time.perf_counter()
                response = client.call_tool(
                    "read_doc",
                    {
                        "document_id": first_evidence["document_id"],
                        "section": first_evidence["section"],
                    },
                )
                elapsed = (time.perf_counter() - start) * 1000.0
                if not response["ok"]:
                    raise RuntimeError(f"read_doc failed: {response}")
                read_latencies.append(elapsed)
        rss_after_queries = read_rss(client.process.pid) if client.process else None
        return {
            "tools": tool_names,
            "query_latency": summarize(latencies),
            "read_doc_latency": summarize(read_latencies),
            "statuses": statuses,
            "retrieval_modes": modes,
            "rss_after_queries_mb": rss_after_queries,
            "stray_stdout_lines": client.stray_stdout[:5],
        }
    finally:
        client.close()


def read_rss(pid: int) -> float:
    process = psutil.Process(pid)
    return round(process.memory_info().rss / (1024 * 1024), 2)


def measure_idle_rss() -> dict:
    client = McpStdioClient(
        BINARY, PERF_DATA_DIR, stderr_path=ROOT / "target" / "perf-data" / "serve-idle.log"
    )
    client.start()
    try:
        client.initialize()
        time.sleep(0.5)
        rss_startup = read_rss(client.process.pid)
        time.sleep(3.0)
        rss_idle = read_rss(client.process.pid)
        return {"after_initialize_mb": rss_startup, "after_3s_idle_mb": rss_idle}
    finally:
        client.close()


def measure_cli_search(questions: list[dict], runs: int = 20) -> dict:
    latencies = []
    for index in range(runs):
        question = questions[index % len(questions)]
        start = time.perf_counter()
        completed = subprocess.run(
            [
                str(BINARY),
                "--data-dir",
                str(PERF_DATA_DIR),
                "search",
                question["question"],
                "--library",
                question["library"],
                "--ecosystem",
                question["ecosystem"],
                "--version",
                question["version"],
                "--limit",
                "8",
            ],
            capture_output=True,
            text=True,
            encoding="utf-8",
            timeout=60,
        )
        elapsed = (time.perf_counter() - start) * 1000.0
        if completed.returncode != 0:
            raise RuntimeError(f"cli search failed: {completed.stderr}")
        latencies.append(elapsed)
    return summarize(latencies)


def toolchain_version() -> str:
    try:
        result = subprocess.run(
            ["rustc", "--version"], capture_output=True, text=True, timeout=20
        )
        return result.stdout.strip()
    except OSError:
        return "unknown"


def main() -> None:
    global PERF_DATA_DIR, PERF_DB, OUTPUT
    import argparse

    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--data-dir", default=str(PERF_DATA_DIR))
    parser.add_argument("--eval-results", type=Path, help="同语料的 BM25 评测结果")
    parser.add_argument("--output", default=str(OUTPUT))
    args = parser.parse_args()
    PERF_DATA_DIR = Path(args.data_dir).resolve()
    PERF_DB = PERF_DATA_DIR / "knowledge.db"
    OUTPUT = Path(args.output).resolve()
    if not BINARY.exists():
        raise SystemExit(f"missing release binary: {BINARY}")
    prepare_database()
    snapshots = load_snapshots()
    questions = load_questions(snapshots)
    if not questions:
        raise SystemExit("no eval questions matched snapshots")
    connection = sqlite3.connect(str(PERF_DB))
    chunks = connection.execute("SELECT COUNT(*) FROM chunks").fetchone()[0]
    documents = connection.execute("SELECT COUNT(*) FROM documents").fetchone()[0]
    connection.close()

    results = {
        "generated_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "environment": {
            "os": platform.platform(),
            "machine": platform.machine(),
            "processor": platform.processor(),
            "cpu_count": os.cpu_count(),
            "python": platform.python_version(),
            "toolchain": toolchain_version(),
            "binary": str(BINARY.relative_to(ROOT)),
            "binary_bytes": BINARY.stat().st_size,
            "database_bytes": PERF_DB.stat().st_size,
            "corpus_documents": documents,
            "corpus_chunks": chunks,
            "query_pool": len(questions),
        },
        "cold_start_status": measure_cold_status(),
        "cold_start_serve_initialize": measure_cold_serve_initialize(),
        "mcp_stdio": measure_mcp_queries(questions),
        "idle_rss": measure_idle_rss(),
        "cli_search": measure_cli_search(questions),
    }
    # 可选：引用 eval_harness 的进程内检索延迟作对照。
    if args.eval_results is not None:
        payload = json.loads(args.eval_results.read_text(encoding="utf-8"))
        bm25 = payload.get("modes", {}).get("bm25", {}).get("summary", {})
        if "latency_ms" in bm25:
            results["in_process_eval_harness_bm25_latency"] = bm25["latency_ms"]
    OUTPUT.write_text(json.dumps(results, ensure_ascii=False, indent=2), encoding="utf-8")
    print(json.dumps(results, ensure_ascii=False, indent=2))


if __name__ == "__main__":
    main()
