#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.10"
# dependencies = []
# ///
"""Usage: run_corpus.py BINARY CORPUS_JSON OUT_JSON [JOBS]. Replays every instance's commands in its image."""
import json, os, subprocess, sys
from concurrent.futures import ThreadPoolExecutor

binary, corpus, out_path = sys.argv[1:4]
jobs = int(sys.argv[4]) if len(sys.argv) > 4 else 4
here = os.path.dirname(os.path.abspath(__file__))
rg = os.path.expanduser("~/scratch/jcm-tools/rg/rg")
corpus = json.load(open(corpus))
os.makedirs(f"{here}/cmds", exist_ok=True)

os.makedirs(f"{here}/rows", exist_ok=True)

def replay(item):
    instance, spec = item
    done = f"{here}/rows/{instance}.json"
    if os.path.exists(done):
        return instance, json.load(open(done))
    cmds = f"{here}/cmds/{instance}.json"
    json.dump(spec["commands"], open(cmds, "w"))
    setup = ("mkdir -p /workspace /opt/ss/bin && ln -sfn /testbed /workspace/testbed && "
             "ln -s /opt/ss/symslice-mcp /opt/ss/bin/rg && ln -s /opt/ss/symslice-mcp /opt/ss/bin/grep && "
             "cd /testbed && (git -c safe.directory='*' rev-parse >/dev/null 2>&1 || git init -q) && "
             "PY=$(command -v python3 || echo /opt/miniconda3/bin/python) && exec $PY /opt/ss/replay.py /opt/ss/cmds.json")
    p = subprocess.run(["docker", "run", "--rm", "--network", "none", "--pull=never", "--entrypoint", "/bin/bash",
                        "-e", f"SORTED_RG={os.environ.get('SORTED_RG', '')}", "-e", f"CAPTURE={os.environ.get('CAPTURE', '')}",
                        "-v", f"{binary}:/opt/ss/symslice-mcp:ro", "-v", f"{rg}:/opt/rg/rg:ro",
                        "-v", f"{here}/replay.py:/opt/ss/replay.py:ro", "-v", f"{cmds}:/opt/ss/cmds.json:ro",
                        spec["image"], "-c", setup], capture_output=True, text=True, timeout=3600)
    try:
        rows = json.loads(p.stdout)
    except ValueError:
        print(instance, "FAILED", p.stderr[-500:], file=sys.stderr)
        return instance, []
    json.dump(rows, open(done, "w"))
    print(instance, len(rows), file=sys.stderr, flush=True)
    return instance, rows

with ThreadPoolExecutor(jobs) as pool:
    results = dict(pool.map(replay, corpus.items()))
json.dump(results, open(out_path, "w"))
