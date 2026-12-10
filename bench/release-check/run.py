# /// script
# requires-python = ">=3.11"
# dependencies = []
# ///
"""Run isolated cold ingests and source-checked stdio calls on Linux."""

import argparse
from contextlib import closing
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import platform
import runpy
import sqlite3
import subprocess
import sys
from tempfile import TemporaryDirectory
from time import perf_counter, sleep

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent))
from mcp_stdio import Session

ladder = runpy.run_path(str(HERE.parent / "ladder"))
CASES = {
    "aho-corasick": ("Rust", ".rs", "src/ahocorasick.rs", "AhoCorasick", "find overlapping matches", "find_overlapping_iter"),
    "ripgrep": ("Rust", ".rs", "crates/searcher/src/searcher/mod.rs", "Searcher", "search a reader byte by byte for matching lines", "search_reader"),
    "django": ("Python", ".py", "django/urls/resolvers.py", "URLResolver", "resolve an incoming URL path", "resolve"),
    "kubernetes": ("Go", ".go", "pkg/scheduler/scheduler.go", "Scheduler", "schedule a pending pod", "ScheduleOne"),
    "click": ("Python", ".py", "src/click/core.py", "Context", "store the state of a command invocation", "Context"),
    "pflag": ("Go", ".go", "flag.go", "FlagSet", "define and parse command line flags", "FlagSet"),
    "uuid": ("Go", ".go", "uuid.go", "UUID", "generate a random version 4 UUID", "NewV4"),
    "ky": ("TypeScript", ".ts", "source/core/Ky.ts", "Ky", "retry an HTTP request with backoff", "retry"),
    "jsoup": ("Java", ".java", "src/main/java/org/jsoup/nodes/Node.java", "Node", "select elements using a CSS query", "select"),
    "cjson": ("C", ".c", "cJSON.c", "cJSON_IsString", "test whether a JSON value is a string", "cJSON_IsString"),
}
PROBE = "releaseVisibilityProbe"
EDITS = {
    ".rs": f"fn {PROBE}() {{}}",
    ".py": f"def {PROBE}(): pass",
    ".go": f"func {PROBE}() {{}}",
    ".ts": f"function {PROBE}() {{}}",
    ".java": f"class {PROBE} {{}}",
    ".c": f"static void {PROBE}(void) {{}}",
}
DEADLINES = {"search": 5000, "outline": 5000, "read": 3000,
             "references": 5000, "impact": 15000, "health": 15000}


def require(condition, message):
    if not condition:
        raise ValueError(message)


def source_lines(repo, path):
    return (repo / path).read_text(errors="replace").splitlines()


def search_rows(data):
    return [(data["files"][row[0]], row) for row in data.get("rows", [])]


def run_calls(row, mcp, repo, largest_indexed, case):
    language, suffix, path, symbol, question, target = case
    ladder["ready_outline"](mcp, path)
    found = {}

    def call(label, tool, args, validate):
        entry = row["calls"][label] = {"tool": tool, "args": args, "deadline_ms": DEADLINES[tool]}
        try:
            reply, elapsed = mcp.call(tool, args)
            entry.update(ms=elapsed, warnings=reply.get("warnings", []))
            require(elapsed <= DEADLINES[tool] + 50, "stdio deadline exceeded")
            require(reply.get("index") != "building", "index still building")
            entry.update(status="ok", evidence=validate(reply["data"]))
        except Exception as error:
            entry.update(status="error", reason=str(error)[:400])

    def exact(data):
        hit = next((r for p, r in search_rows(data) if p == path and r[3] == symbol), None)
        require(hit, f"missing exact definition {path}::{symbol}")
        found["ref"] = hit[5]
        return {"file": path, "line": hit[1], "id": hit[5]}

    def natural(data):
        hits = search_rows(data)
        match = next(((p, r) for p, r in hits if target.casefold() in r[5].split("::", 1)[-1].casefold()), None)
        require(match, f"expected {target} among {[r[3] for _, r in hits]}")
        p, r = match
        require((repo / p).is_file() and 0 < r[1] <= len(source_lines(repo, p)), "bad NL source span")
        return {"file": p, "line": r[1], "name": r[3], "rank": hits.index(match) + 1}

    def outline(data):
        symbols = data.get("symbols", [])
        require(symbols, f"no symbols in {data}")
        lines = source_lines(repo, data["path"])
        require(all(0 < item[0] <= item[1] <= len(lines) for item in symbols), "outline span outside file")
        return {"file": data["path"], "rows": len(symbols), "first": symbols[0]}

    def read(data):
        items = data.get("items", [])
        require(len(items) == 1 and not data.get("errors"), f"invalid symbol read: {data.keys()}")
        item = items[0]
        start, end = item["lines"]
        text = item["text"].strip()
        original = "\n".join(source_lines(repo, path)[start - 1:end]).strip()
        require(symbol in text and (text in original or item.get("truncated") and text.splitlines()[0] in original),
                f"symbol text differs from {path}:{start}-{end}: {text[:150]!r} vs {original[:150]!r}")
        return {"file": path, "lines": [start, end], "first_line": text.splitlines()[0]}

    def references(data):
        observed = []
        for file, hits in data["files"].items():
            lines = source_lines(repo, file)
            for line, col, kind, *_ in hits:
                require(0 < line <= len(lines), f"invalid reference span {file}:{line}")
                if kind != "def" and symbol in lines[line - 1]:
                    observed.append([file, line, col, kind])
        require(data.get("identifier") == symbol and observed,
                "no source-confirmed use among primary references")
        return {"confirmed_uses": len(observed), "sample": observed[:3]}

    def impact(data):
        files = [str(Path(directory) / file) for directory, names in data.get("files", {}).items() for file in names]
        require(data.get("identifier") == symbol and files and all((repo / p).is_file() for p in files),
                f"no confirmed affected files: {data}")
        return {"files": len(files), "sample": files[:3], "references": data.get("references")}

    def health(data):
        require(data.get("status") != "computing" and len(data) > 2, f"incomplete health: {data}")
        return {"keys": sorted(data)}

    call("keyword", "search", {"mode": "keyword", "query": symbol, "scope": path, "limit": 10}, exact)
    call("natural", "search", {"mode": "nl", "query": question, "limit": 12}, natural)
    largest = row["largest_tracked_source"]["path"]
    call("largest_outline", "outline", {"view": "file", "path": largest, "max_tokens": 2400}, outline)
    if largest != largest_indexed:
        largest_call = row["calls"]["largest_outline"]
        if largest_call.get("warnings") == ["NOT_INDEXED_PATH"]:
            ignored = subprocess.run(["git", "-C", repo, "check-ignore", "--no-index", "-v", largest],
                                     capture_output=True, text=True).stdout.strip()
            if ignored or row["largest_tracked_source"]["bytes"] > 1024 * 1024:
                largest_call.update(status="excluded", reason=ignored or "exceeds the 1 MiB source cap")
        call("largest_indexed_outline", "outline", {"view": "file", "path": largest_indexed, "max_tokens": 2400}, outline)
    ref = found.get("ref", f"{path}::{symbol}")
    call("read", "read", {"refs": [ref], "max_tokens": 10000}, read)
    call("references", "references", {"kind": "symbol", "ref": ref, "limit": 40}, references)
    call("impact", "impact", {"analysis": "blast_radius", "ref": ref, "limit": 40}, impact)
    row["health_warmup"] = ladder["warm_query"](mcp, "health", "health", {"analysis": "repo_health"})
    call("health", "health", {"analysis": "repo_health"}, health)


def observe_edit(mcp, repo, db, path, suffix):
    file = repo / path
    amended = file.read_bytes() + f"\n{EDITS[suffix]}\n".encode()
    with sqlite3.connect(f"file:{db}?mode=ro", uri=True, timeout=1) as conn:
        start = perf_counter()
        file.write_bytes(amended)
        while perf_counter() - start < 15:
            if conn.execute("SELECT 1 FROM symbols WHERE file_path=? AND name=?", (path, PROBE)).fetchone():
                data, milliseconds = mcp.call("search", {"mode": "keyword", "query": PROBE, "scope": path})
                require(any(p == path and r[3] == PROBE for p, r in search_rows(data["data"])), "edit missing over MCP")
                return {"seconds": perf_counter() - start, "query_ms": milliseconds}
            sleep(0.01)
    raise ValueError("new definition never published within 15 s")


def measure(source, name, binary, scratch, row):
    language, suffix, path, *_ = case = CASES[name]
    git = ladder["git"]
    commit = git(source, "rev-parse", "HEAD")
    row.update(language=language, commit=commit, origin=git(source, "remote", "get-url", "origin"), calls={})
    with TemporaryDirectory(prefix=f"release-{name}-", dir=scratch) as root:
        root = Path(root)
        repo = root / name
        subprocess.run(["git", "clone", "--quiet", "--shared", "--no-checkout", source, repo], check=True)
        git(repo, "checkout", "--quiet", "--detach", commit)
        tracked = (p for p in git(repo, "ls-files", "-z").split("\0") if p.endswith(suffix))
        size, largest = max(((repo / p).stat().st_size, p) for p in tracked if (repo / p).is_file())
        row["largest_tracked_source"] = {"path": largest, "bytes": size}
        index = root / "index"
        env = {k: v for k, v in os.environ.items() if not k.startswith("SYMSLICE_")}
        env.update(SYMSLICE_INDEX_DIR=str(index), SYMSLICE_SESSION_MEMORY="off", RUST_LOG="warn")
        command = [str(binary)]
        if name == "kubernetes":
            command[:0] = ["prlimit", "--as=4294967296", "--"]
        row.update(ladder["ingest"](command, repo, env, root / "time.txt", 240))
        if row["status"] != "ok":
            return
        row["index_bytes"] = sum(p.stat().st_size for p in index.rglob("*") if p.is_file())
        db = next(index.rglob("index.sqlite3"))
        with closing(sqlite3.connect(f"file:{db}?mode=ro&immutable=1", uri=True)) as conn:
            indexed = conn.execute("SELECT file_path FROM files ORDER BY size_bytes DESC, file_path")
            largest_indexed = next(p for (p,) in indexed if p.endswith(suffix))
        with Session([str(binary)], repo, env) as mcp:
            listed, _ = mcp.rpc("tools/list", {})
            require({t["name"] for t in listed["tools"]} == set(DEADLINES), "tool discovery differs")
            run_calls(row, mcp, repo, largest_indexed, case)
            row["edit"] = observe_edit(mcp, repo, db, path, suffix)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("names", nargs="*", metavar="REPO")
    parser.add_argument("--repos", type=Path, default=ladder["REPOS"])
    args = parser.parse_args()
    binary = args.binary.resolve()
    stamp = ladder["runtime_build_stamp"](binary)
    report = {"binary_sha256": hashlib.sha256(binary.read_bytes()).hexdigest(),
              "commit": ladder["git"](HERE, "rev-parse", stamp),
              "recorded_at_utc": datetime.now(timezone.utc).isoformat(), "machine": platform.platform(),
              "rayon_threads": os.environ.get("RAYON_NUM_THREADS"), "repos": {}}
    for name in args.names or CASES:
        row = report["repos"][name] = {}
        try:
            measure(args.repos / name, name, binary, ladder["SCRATCH"], row)
        except Exception as error:
            row.update(status="error", reason=str(error)[:500])
        args.output.write_text(json.dumps(report, indent=2) + "\n")
        print(name, row.get("status"), row.get("reason", ""),
              {k: v.get("reason") for k, v in row.get("calls", {}).items() if v["status"] != "ok"}, flush=True)
    return any(row["status"] != "ok" or any(call["status"] == "error" for call in row["calls"].values())
               for row in report["repos"].values())


if __name__ == "__main__":
    sys.exit(main())
