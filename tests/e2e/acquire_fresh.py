"""在全新数据目录中通过真实 MCP stdio 自动采集 9 个库的精确版本文档。

用途：
1. 为性能基准准备"真实产品路径"生成的热缓存数据库（不混入 eval harness 写入的快照）。
2. 记录首次自动采集的延迟与结果，作为跨生态自动采集的端到端证据。

用法：python tests/e2e/acquire_fresh.py [data_dir] [output_json]
"""

from __future__ import annotations

import json
import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from mcp_stdio_client import McpStdioClient  # noqa: E402

ROOT = Path(__file__).resolve().parents[2]
BINARY = ROOT / "target" / "release" / "sag2agent.exe"

# 每个库选取一道来自评测集的真实问题，确保采集后立即验证检索可用。
TARGETS = [
    ("crates.io", "tokio", "1.40.0"),
    ("crates.io", "serde", "1.0.228"),
    ("crates.io", "axum", "0.7.9"),
    ("pypi", "pydantic", "2.10.0"),
    ("pypi", "httpx", "0.27.0"),
    ("pypi", "fastapi", "0.115.0"),
    ("npm", "zod", "3.23.8"),
    ("npm", "react", "18.3.1"),
    ("npm", "typescript", "5.6.3"),
]


def load_question(library: str) -> str:
    for name in ("questions_rust.json", "questions_python.json", "questions_js.json"):
        payload = json.loads((ROOT / "docs" / "test" / "eval" / name).read_text(encoding="utf-8"))
        for question in payload["questions"]:
            if question["library"] == library and question["answerable"]:
                return question["question"]
    raise SystemExit(f"no question for {library}")


def main() -> None:
    data_dir = Path(sys.argv[1]) if len(sys.argv) > 1 else ROOT / "target" / "perf-clean"
    output = (
        Path(sys.argv[2]) if len(sys.argv) > 2 else ROOT / "target" / "fresh_acquisition.json"
    )
    data_dir.mkdir(parents=True, exist_ok=True)
    database = data_dir / "knowledge.db"
    if database.exists():
        raise SystemExit(f"data dir already has a database: {database} (remove it first)")
    client = McpStdioClient(
        BINARY, data_dir, stderr_path=ROOT / "target" / "perf-clean-serve.log"
    )
    client.start()
    records = []
    try:
        client.initialize()
        for ecosystem, library, version in TARGETS:
            question = load_question(library)
            start = time.perf_counter()
            response = client.call_tool(
                "query_docs",
                {
                    "query": question,
                    "library": library,
                    "ecosystem": ecosystem,
                    "version": version,
                },
                timeout=300.0,
            )
            elapsed = (time.perf_counter() - start) * 1000.0
            record = {
                "ecosystem": ecosystem,
                "library": library,
                "version": version,
                "elapsed_ms": round(elapsed, 1),
                "ok": response["ok"],
            }
            if response["ok"]:
                data = response["data"]
                evidence = data.get("evidence") or []
                record.update(
                    {
                        "status": data.get("status"),
                        "resolved_version": data.get("resolved_version"),
                        "version_match": data.get("version_match"),
                        "freshness": data.get("freshness"),
                        "retrieval_mode": data.get("retrieval_mode"),
                        "evidence_count": len(evidence),
                        "snapshot_id": evidence[0]["snapshot_id"] if evidence else None,
                        "source_url": evidence[0]["source_url"] if evidence else None,
                    }
                )
            else:
                record["error"] = response.get("error")
            records.append(record)
            print(json.dumps(record, ensure_ascii=False))
        # 第二次查询验证热缓存复用。
        warm = []
        for ecosystem, library, version in TARGETS:
            question = load_question(library)
            start = time.perf_counter()
            response = client.call_tool(
                "query_docs",
                {
                    "query": question,
                    "library": library,
                    "ecosystem": ecosystem,
                    "version": version,
                },
                timeout=120.0,
            )
            elapsed = (time.perf_counter() - start) * 1000.0
            warm.append(round(elapsed, 1))
        result = {
            "data_dir": str(data_dir),
            "database": str(database),
            "database_bytes": database.stat().st_size if database.exists() else 0,
            "stray_stdout_lines": client.stray_stdout,
            "cold_queries": records,
            "warm_queries_ms": warm,
        }
        output.write_text(json.dumps(result, ensure_ascii=False, indent=2), encoding="utf-8")
        print("warm_ms", warm)
    finally:
        client.close()


if __name__ == "__main__":
    main()
