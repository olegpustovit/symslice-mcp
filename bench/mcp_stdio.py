"""Bounded stdio MCP client shared by the ladder and search scorer."""

import json
from queue import Queue
import subprocess
from threading import Thread
from time import perf_counter


class McpToolError(RuntimeError):
    def __init__(self, tool, arguments, payload):
        super().__init__(f"{tool} {arguments}: {payload}")
        self.code = payload.get("error", {}).get("code")


class Session:
    def __init__(self, command, repo, env):
        self.process = subprocess.Popen(
            [*command, "serve", "--workspace", str(repo)],
            env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
        )
        self.responses = Queue()
        self.request_id = 0

        def read():
            for line in self.process.stdout:
                self.responses.put(line)
            self.responses.put(b"")

        self.reader = Thread(target=read, daemon=True)
        self.reader.start()

    def __enter__(self):
        try:
            self.rpc("initialize", {
                "protocolVersion": "2024-11-05", "capabilities": {},
                "clientInfo": {"name": "symslice-bench", "version": "1"},
            })
            self.rpc("notifications/initialized", {}, notify=True)
        except BaseException:
            self.__exit__()
            raise
        return self

    def __exit__(self, *_):
        self.process.stdin.close()
        try:
            self.process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            self.process.kill()
            self.process.wait()
        self.reader.join(timeout=1)
        self.process.stdout.close()

    def rpc(self, method, params, notify=False):
        message = {"jsonrpc": "2.0", "method": method, "params": params}
        if not notify:
            self.request_id += 1
            message["id"] = self.request_id
        start = perf_counter()
        self.process.stdin.write(json.dumps(message).encode() + b"\n")
        self.process.stdin.flush()
        if notify:
            return None
        while True:
            raw = self.responses.get(timeout=max(0, 30 - (perf_counter() - start)))
            if not raw:
                raise RuntimeError(f"MCP exited with {self.process.wait(timeout=1)}")
            response = json.loads(raw)
            if response.get("id") == self.request_id:
                return response["result"], (perf_counter() - start) * 1000

    def call(self, name, arguments):
        result, milliseconds = self.rpc("tools/call", {"name": name, "arguments": arguments})
        payload = json.loads(result["content"][0]["text"])
        if result.get("isError") or not payload["ok"]:
            raise McpToolError(name, arguments, payload)
        return payload, milliseconds
