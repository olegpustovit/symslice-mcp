# /// script
# requires-python = ">=3.11"
# dependencies = []
# ///
"""Exercise the installed Claude Code and Codex CLIs against a disposable ripgrep clone."""

import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager, ExitStack, suppress
import hashlib
import json
import os
from pathlib import Path
from queue import Queue
import shutil
import signal
import subprocess
from tempfile import TemporaryDirectory
from threading import Thread
from time import monotonic, sleep
import uuid

SCRATCH = Path.home() / "scratch"
SOURCE = "crates/core/main.rs"


def command(args, cwd, env=None):
    return subprocess.check_output(args, cwd=cwd, env=env, text=True, timeout=30).strip()


class Wire:
    def __init__(self, process, binary):
        self.process = process
        self.binary = binary
        self.queue = Queue()
        self.next_id = 0
        self.pending = []

        def read():
            for line in process.stdout:
                with suppress(ValueError):
                    self.queue.put(json.loads(line))
            self.queue.put(None)

        self.reader = Thread(target=read, daemon=True)
        self.reader.start()

    def send(self, message):
        self.process.stdin.write(json.dumps(message) + "\n")
        self.process.stdin.flush()

    def until(self, predicate, timeout=35, keep=False):
        for index, event in enumerate(self.pending):
            if predicate(event):
                return self.pending.pop(index)
        end = monotonic() + timeout
        while monotonic() < end:
            event = self.queue.get(timeout=max(0, end - monotonic()))
            if event is None:
                raise RuntimeError(f"client closed stdout, exit={self.process.poll()}")
            if predicate(event):
                return event
            if keep:
                self.pending.append(event)
        raise TimeoutError("expected client event did not arrive")

    def rpc(self, method, params):
        self.next_id += 1
        id_ = self.next_id
        self.send({"id": id_, "method": method, "params": params})
        reply = self.until(lambda m: m.get("id") == id_ and "method" not in m, keep=True)
        if "error" in reply:
            raise RuntimeError(str(reply["error"])[:500])
        return reply["result"]

    def control(self, subtype, **fields):
        id_ = str(uuid.uuid4())
        self.send({"type": "control_request", "request_id": id_, "request": {"subtype": subtype, **fields}})
        reply = self.until(lambda m: m.get("response", {}).get("request_id") == id_, keep=True)["response"]
        if reply["subtype"] != "success":
            raise RuntimeError(str(reply.get("error"))[:500])
        return reply.get("response", {})

    def server_pid(self):
        for _ in range(50):
            for children in Path(f"/proc/{self.process.pid}/task").glob("*/children"):
                with suppress(FileNotFoundError):
                    for child in children.read_text().split():
                        with suppress(FileNotFoundError):
                            if Path(os.readlink(f"/proc/{child}/exe")) == self.binary:
                                return int(child)
            sleep(0.1)
        raise RuntimeError("could not find the registered Symslice child")

    @contextmanager
    def pause_server(self):
        pid = self.server_pid()
        os.kill(pid, signal.SIGSTOP)
        try:
            yield
        finally:
            with suppress(ProcessLookupError):
                os.kill(pid, signal.SIGCONT)


@contextmanager
def start(args, cwd, env, binary, stderr):
    with stderr.open("w") as log:
        process = subprocess.Popen(args, cwd=cwd, env=env, text=True, stdin=subprocess.PIPE,
                                   stdout=subprocess.PIPE, stderr=log, start_new_session=True)
        wire = Wire(process, binary)
        try:
            yield wire
        finally:
            process.stdin.close()
            try:
                process.wait(timeout=4)
            except subprocess.TimeoutExpired:
                os.killpg(process.pid, signal.SIGKILL)
                process.wait()
            wire.reader.join(timeout=1)
            process.stdout.close()


def prompt():
    return (f"Call ONLY Symslice outline with view=file, path={SOURCE}, fresh=true. "
            "Give its main function's exact signature and line. Do not use any other tool or previous result.")


def user(wire):
    wire.send({"type": "user", "uuid": str(uuid.uuid4()), "parent_tool_use_id": None,
               "session_id": "", "message": {"role": "user", "content": [{"type": "text", "text": prompt()}]}})


def blocks(event):
    return event.get("message", {}).get("content", [])


def check_outline(payload, repo):
    line, *_, ref, signature = next(r for r in payload["data"]["symbols"] if r[2] == "main#function")
    source = (repo / SOURCE).read_text().splitlines()[line - 1].strip()
    assert source.rstrip("{").rstrip() == signature, (source, signature)
    return {"file": SOURCE, "line": line, "signature": signature}


def claude_outline(wire, repo):
    user(wire)
    response = wire.until(lambda event: any(
        b.get("type") == "tool_result" and any(SOURCE in c.get("text", "") for c in b.get("content", [])
                                                if isinstance(c, dict)) for b in blocks(event))
        or event.get("type") == "result")
    for block in blocks(response):
        for part in block.get("content", []) if block.get("type") == "tool_result" else []:
            if SOURCE in part.get("text", ""):
                value = check_outline(json.loads(part["text"]), repo)
                result = wire.until(lambda event: event.get("type") == "result")
                assert not result.get("is_error"), result.get("subtype")
                value["answer"] = result.get("result", "")[:400]
                return value
    raise RuntimeError(f"Claude yielded no outline: {response.get('subtype')}")


def codex_outline(wire, thread, repo):
    response = wire.rpc("mcpServer/tool/call", {"threadId": thread, "server": "symslice", "tool": "outline",
        "arguments": {"view": "file", "path": SOURCE, "fresh": True}})
    return check_outline(json.loads(response["content"][0]["text"]), repo)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--fixture", type=Path, default=SCRATCH / "symslice-perf-repos" / "ripgrep")
    args = parser.parse_args()
    binary = args.binary.resolve()
    report = {"binary": {"sha256": hashlib.sha256(binary.read_bytes()).hexdigest()}}

    def check(label, probe):
        start_at = monotonic()
        try:
            report[label] = {"status": "ok", "evidence": probe()}
        except Exception as error:
            report[label] = {"status": "error", "reason": str(error)[:500] or type(error).__name__}
        report[label]["seconds"] = monotonic() - start_at
        args.output.write_text(json.dumps(report, indent=2) + "\n")
        print(label, report[label], flush=True)

    with TemporaryDirectory(prefix="symslice-real-clients-", dir=SCRATCH) as scratch, ExitStack() as stack:
        root = Path(scratch)
        repo = root / "ripgrep"
        command(["git", "clone", "--quiet", "--shared", str(args.fixture), str(repo)], root)
        cwd = repo / "crates/core"
        current = command(["git", "rev-parse", "HEAD"], repo)
        old = command(["git", "rev-parse", "refs/tags/13.0.0^{commit}"], repo)
        report["fixtures"] = {"head": current, "old_tag": old,
            "changed_paths": len(command(["git", "diff", "--name-only", old, current], repo).splitlines())}
        common = {k: v for k, v in os.environ.items() if not k.startswith("SYMSLICE_")}
        common.update(SYMSLICE_INDEX_DIR=str(root / "index"), RUST_LOG="warn")
        claude_env = {**common, "CLAUDE_CONFIG_DIR": str(root / "claude")}
        claude_env.pop("CLAUDECODE", None)
        codex_env = {**common, "CODEX_HOME": str(root / "codex")}
        codex_env.pop("CODEX_CONFIG", None)
        for folder, credential in [("claude", ".credentials.json"), ("codex", "auth.json")]:
            (root / folder).mkdir(mode=0o700)
            original = Path.home() / f".{folder}" / credential
            if original.is_file():
                shutil.copyfile(original, root / folder / credential)
                (root / folder / credential).chmod(0o600)
        report["versions"] = {name: command([name, "--version"], cwd, env) for name, env in
                              [("claude", claude_env), ("codex", codex_env)]}
        command(["claude", "mcp", "add", "--transport", "stdio", "--scope", "user", "symslice", "--", str(binary)], cwd, claude_env)
        command(["codex", "mcp", "add", "symslice", "--", str(binary)], cwd, codex_env)
        claude = stack.enter_context(start(["claude", "-p", "--verbose", "--input-format", "stream-json",
            "--output-format", "stream-json", "--allowed-tools", "mcp__symslice__outline"],
            cwd, claude_env, binary, root / "claude.stderr"))
        claude.control("initialize")
        codex = stack.enter_context(start(["codex", "app-server", "-c",
            'mcp_servers.symslice.default_tools_approval_mode="approve"'], cwd, codex_env, binary, root / "codex.stderr"))
        codex.rpc("initialize", {"clientInfo": {"name": "symslice_release_check", "version": "1"},
                                 "capabilities": {"experimentalApi": True}})
        codex.send({"method": "initialized"})

        def codex_thread():
            return codex.rpc("thread/start", {"cwd": str(cwd), "approvalPolicy": "never"})["thread"]["id"]

        thread = codex_thread()

        def both():
            with ThreadPoolExecutor(2) as pool:
                lhs = pool.submit(claude_outline, claude, repo)
                rhs = pool.submit(codex_outline, codex, thread, repo)
                return {"claude": lhs.result(), "codex": rhs.result()}

        check("subfolder_and_concurrent_clients", both)

        def start_codex_question():
            return codex.rpc("turn/start", {"threadId": thread,
                "input": [{"type": "text", "text": prompt()}]})["turn"]["id"]

        def codex_question():
            turn = start_codex_question()
            event = codex.until(lambda ev: ev.get("method") == "item/completed"
                and ev["params"].get("turnId") == turn and ev["params"]["item"].get("type") == "mcpToolCall")
            item = event["params"]["item"]
            assert item.get("status") == "completed", item.get("error")
            answer = check_outline(json.loads(item["result"]["content"][0]["text"]), repo)
            end = codex.until(lambda ev: ev.get("method") == "turn/completed"
                and ev["params"]["turn"].get("id") == turn)["params"]["turn"]
            assert end["status"] == "completed", end["status"]
            return answer

        check("codex_model_question", codex_question)

        def cancel_claude():
            with claude.pause_server():
                user(claude)
                claude.until(lambda ev: any(b.get("name") == "mcp__symslice__outline" for b in blocks(ev)))
                claude.control("interrupt")
            end = claude.until(lambda ev: ev.get("type") == "result")
            return {"interrupted_turn": end.get("subtype"), "recovery": claude_outline(claude, repo)}

        def cancel_codex():
            with codex.pause_server():
                turn = start_codex_question()
                codex.until(lambda ev: ev.get("method") == "item/started"
                            and ev["params"].get("turnId") == turn
                            and ev["params"]["item"].get("type") == "mcpToolCall")
                codex.rpc("turn/interrupt", {"threadId": thread, "turnId": turn})
            end = codex.until(lambda ev: ev.get("method") == "turn/completed"
                and ev["params"]["turn"].get("id") == turn)["params"]["turn"]
            assert end["status"] == "interrupted", end["status"]
            return {"interrupted_turn": end["status"], "recovery": codex_outline(codex, thread, repo)}

        check("claude_cancel", cancel_claude)
        check("codex_cancel", cancel_codex)

        def restart_claude():
            previous = claude.server_pid()
            os.kill(previous, signal.SIGTERM)
            sleep(0.3)
            claude.control("mcp_reconnect", serverName="symslice")
            assert claude.server_pid() != previous
            return claude_outline(claude, repo)

        def restart_codex():
            previous = codex.server_pid()
            os.kill(previous, signal.SIGTERM)
            sleep(0.3)
            codex.rpc("config/mcpServer/reload", {})
            try:
                value = codex_outline(codex, thread, repo)
            except Exception as error:
                return {"same_thread_error": str(error)[:300],
                        "fresh_thread": codex_outline(codex, codex_thread(), repo)}
            assert codex.server_pid() != previous
            return value

        check("claude_restart_same_session", restart_claude)
        check("codex_restart", restart_codex)
        command(["git", "switch", "-c", "release-rebase", old], repo)
        check("branch_switch", both)
        (repo / "release-rebase-probe.txt").write_text("release check\n")
        command(["git", "add", "release-rebase-probe.txt"], repo)
        command(["git", "-c", "user.name=Release probe", "-c", "user.email=release@example.invalid",
                 "commit", "-m", "Release fixture commit"], repo)
        command(["git", "-c", "user.name=Release probe", "-c", "user.email=release@example.invalid",
                 "rebase", "--onto", current, old], repo)
        check("large_rebase", both)
    return any(item.get("status") == "error" for item in report.values())


if __name__ == "__main__":
    raise SystemExit(main())
