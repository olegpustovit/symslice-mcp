# /// script
# requires-python = ">=3.11"
# dependencies = []
# ///
"""Interrupt Django's staged cold ingest after 80% of source files, then use stdio."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory
from time import monotonic, sleep

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from mcp_stdio import Session

SCRATCH = Path.home() / "scratch"
PROBE = "django/urls/resolvers.py"
CALLS = [
    ("outline", {"view": "file", "path": PROBE}),
    ("search", {"mode": "keyword", "query": "URLResolver", "scope": PROBE, "limit": 4}),
    ("read", {"refs": [f"{PROBE}::URLResolver#class"], "max_tokens": 2400}),
    ("references", {"kind": "symbol", "ref": f"{PROBE}::URLResolver#class", "limit": 20}),
]


def sample(binary, repo, env):
    start = monotonic()
    with Session([str(binary)], repo, env) as mcp:
        while monotonic() - start < 120:
            reply, _ = mcp.call(*CALLS[0])
            if reply.get("index") != "building":
                break
            sleep(0.25)
        else:
            raise TimeoutError("index never became ready")
        answers = {tool: mcp.call(tool, args)[0]["data"] for tool, args in CALLS}
        assert answers["outline"]["symbols"] and answers["search"]["rows"] and answers["read"]["items"], answers
        return {key: hashlib.sha256(json.dumps(value, sort_keys=True).encode()).hexdigest()
                for key, value in answers.items()}


def interrupt(binary, repo, env, log):
    with log.open("wb") as writer, log.open("r", errors="replace") as reader:
        process = subprocess.Popen([binary, "--log-format", "json", "ingest", repo, "--domains", "code"], stdout=subprocess.DEVNULL,
            stderr=writer, env={**env, "SYMSLICE_INGEST_DIAGNOSTICS": "1", "RUST_LOG": "warn,symslice_engine::indexing::ingest_diagnostics=debug,symslice_language_support::scm_engine::extract=debug"})
        start = monotonic()
        pending = ""
        try:
            while process.poll() is None and monotonic() - start < 100:
                lines = (pending + reader.read()).split("\n")
                pending = lines.pop()
                for line in lines:
                    fields = json.loads(line).get("fields", {})
                    total, processed = fields.get("candidate_files", 0), fields.get("files", 0)
                    if total and processed / total >= 0.8:
                        process.kill()
                        process.wait()
                        return {"files_observed": processed, "candidate_files": total,
                                "seconds_to_kill": monotonic() - start, "returncode": process.returncode}
                sleep(0.03)
            raise RuntimeError("could not interrupt at the requested progress")
        finally:
            if process.poll() is None:
                process.kill()
                process.wait()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--fixture", type=Path, default=SCRATCH / "symslice-perf-repos" / "django")
    args = parser.parse_args()
    binary = args.binary.resolve()
    env = {k: v for k, v in os.environ.items() if not k.startswith("SYMSLICE_")}
    env.update(RUST_LOG="warn", SYMSLICE_SESSION_MEMORY="off")
    with TemporaryDirectory(prefix="symslice-recover-", dir=SCRATCH) as scratch:
        root = Path(scratch)
        repo = root / "django"
        subprocess.run(["git", "clone", "--quiet", "--shared", args.fixture, repo], check=True)
        fixture = subprocess.check_output(["git", "-C", repo, "rev-parse", "HEAD"], text=True).strip()
        report = {"fixture_commit": fixture, "binary_sha256": hashlib.sha256(binary.read_bytes()).hexdigest(),
                  "clean_answer_hashes": sample(binary, repo, {**env, "SYMSLICE_INDEX_DIR": str(root / "clean")}),
                  "trials": []}
        for trial in range(3):
            settings = {**env, "SYMSLICE_INDEX_DIR": str(root / f"trial-{trial}")}
            row = interrupt(binary, repo, settings, root / f"ingest-{trial}.log")
            start = monotonic()
            row["answer_hashes"] = sample(binary, repo, settings)
            row["recovery_seconds"] = monotonic() - start
            row["matches_clean"] = row["answer_hashes"] == report["clean_answer_hashes"]
            report["trials"].append(row)
            args.output.write_text(json.dumps(report, indent=2) + "\n")
            print(trial + 1, row, flush=True)
    return not all(row["matches_clean"] for row in report["trials"])


if __name__ == "__main__":
    raise SystemExit(main())
