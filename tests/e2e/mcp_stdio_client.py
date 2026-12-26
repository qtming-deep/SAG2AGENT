"""最小 MCP stdio 客户端，用于真实进程级端到端与性能验证。

只依赖标准库：通过换行分隔的 JSON-RPC 与 `sag2agent serve` 通信，
记录任何污染 stdout 的非 JSON 行，供测试断言使用。
"""

from __future__ import annotations

import json
import os
import queue
import subprocess
import threading
import time
from pathlib import Path
from typing import Any


class McpError(RuntimeError):
    """协议层或进程层错误。"""


class McpStdioClient:
    """以子进程方式启动 MCP Server 并完成 JSON-RPC 交互。"""

    def __init__(
        self,
        binary: str | os.PathLike[str],
        data_dir: str | os.PathLike[str],
        env: dict[str, str] | None = None,
        stderr_path: str | os.PathLike[str] | None = None,
        cwd: str | os.PathLike[str] | None = None,
    ) -> None:
        self.binary = str(binary)
        self.data_dir = str(data_dir)
        self.env = env
        self.stderr_path = str(stderr_path) if stderr_path else None
        self.cwd = str(cwd) if cwd else None
        self.process: subprocess.Popen[str] | None = None
        self._lines: queue.Queue[str | None] = queue.Queue()
        self._next_id = 1
        self.stray_stdout: list[str] = []
        self._stderr_handle = None
        self._reader: threading.Thread | None = None

    def start(self) -> None:
        environment = os.environ.copy()
        # 测试默认关闭真实 JEV 远端调用，除非显式传入。
        environment.setdefault("SAG2AGENT_JEV_REMOTE_ENABLED", "false")
        if self.env:
            environment.update(self.env)
        if self.stderr_path:
            Path(self.stderr_path).parent.mkdir(parents=True, exist_ok=True)
            self._stderr_handle = open(self.stderr_path, "w", encoding="utf-8")
            stderr_target = self._stderr_handle
        else:
            stderr_target = subprocess.DEVNULL
        creationflags = 0
        if os.name == "nt":
            creationflags = getattr(subprocess, "CREATE_NO_WINDOW", 0)
        self.process = subprocess.Popen(
            [self.binary, "--data-dir", self.data_dir, "serve"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=stderr_target,
            text=True,
            encoding="utf-8",
            errors="replace",
            bufsize=1,
            env=environment,
            cwd=self.cwd,
            creationflags=creationflags,
        )
        self._reader = threading.Thread(target=self._read_stdout, daemon=True)
        self._reader.start()

    def _read_stdout(self) -> None:
        assert self.process is not None and self.process.stdout is not None
        for line in self.process.stdout:
            self._lines.put(line)
        self._lines.put(None)

    def _send(self, payload: dict[str, Any]) -> None:
        assert self.process is not None and self.process.stdin is not None
        self.process.stdin.write(json.dumps(payload, ensure_ascii=False) + "\n")
        self.process.stdin.flush()

    def notify(self, method: str, params: dict[str, Any] | None = None) -> None:
        payload: dict[str, Any] = {"jsonrpc": "2.0", "method": method}
        if params is not None:
            payload["params"] = params
        self._send(payload)

    def request(
        self,
        method: str,
        params: dict[str, Any] | None = None,
        timeout: float = 120.0,
    ) -> dict[str, Any]:
        request_id = self._next_id
        self._next_id += 1
        payload: dict[str, Any] = {"jsonrpc": "2.0", "id": request_id, "method": method}
        if params is not None:
            payload["params"] = params
        self._send(payload)
        deadline = time.perf_counter() + timeout
        while True:
            remaining = deadline - time.perf_counter()
            if remaining <= 0:
                raise McpError(f"timed out waiting for response to {method}")
            try:
                line = self._lines.get(timeout=remaining)
            except queue.Empty as error:
                raise McpError(f"timed out waiting for response to {method}") from error
            if line is None:
                raise McpError(f"server closed stdout while waiting for {method}")
            stripped = line.strip()
            if not stripped:
                continue
            try:
                message = json.loads(stripped)
            except json.JSONDecodeError:
                self.stray_stdout.append(stripped)
                continue
            if message.get("id") == request_id:
                if "error" in message:
                    return {"error": message["error"]}
                return {"result": message.get("result", {})}
            # 服务端通知或其它响应，忽略。
            continue

    def initialize(self, timeout: float = 60.0) -> dict[str, Any]:
        response = self.request(
            "initialize",
            {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "sag2agent-e2e", "version": "1.0.0"},
            },
            timeout=timeout,
        )
        if "error" in response:
            raise McpError(f"initialize failed: {response['error']}")
        self.notify("notifications/initialized")
        return response["result"]

    def list_tools(self, timeout: float = 30.0) -> list[dict[str, Any]]:
        response = self.request("tools/list", {}, timeout=timeout)
        if "error" in response:
            raise McpError(f"tools/list failed: {response['error']}")
        return response["result"].get("tools", [])

    def call_tool(
        self, name: str, arguments: dict[str, Any], timeout: float = 180.0
    ) -> dict[str, Any]:
        """调用工具并返回解析后的结构化结果。

        返回 ``{"ok": True, "data": ...}`` 或 ``{"ok": False, "error": ...}``。
        """
        response = self.request(
            "tools/call", {"name": name, "arguments": arguments}, timeout=timeout
        )
        if "error" in response:
            return {"ok": False, "error": response["error"]}
        result = response["result"]
        if result.get("isError"):
            return {"ok": False, "error": result}
        if "structuredContent" in result and result["structuredContent"] is not None:
            return {"ok": True, "data": result["structuredContent"]}
        content = result.get("content") or []
        for item in content:
            if item.get("type") == "text":
                try:
                    return {"ok": True, "data": json.loads(item.get("text", ""))}
                except json.JSONDecodeError:
                    return {"ok": True, "data": {"text": item.get("text", "")}}
        return {"ok": True, "data": result}

    def close(self) -> None:
        process = self.process
        if process is not None:
            try:
                if process.stdin is not None:
                    process.stdin.close()
            except OSError:
                pass
            try:
                process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                process.terminate()
                try:
                    process.wait(timeout=3)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait(timeout=3)
        if self._stderr_handle is not None:
            self._stderr_handle.close()
            self._stderr_handle = None
