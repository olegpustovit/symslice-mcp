"""Runs inside one SWE-bench container: each command with real tools, then with the shim on PATH.
With SORTED_RG=1 the real rg is a wrapper adding --sort=path (both arms), so rg output order is deterministic."""
import json, os, re, subprocess, sys, time

HEADER = re.compile(rb"^## .+ > .+ L\d+-\d+$")
base = os.environ["PATH"]
rgdir = "/opt/rg"
if os.environ.get("SORTED_RG") == "1":
    rgdir = "/tmp/rgsorted"
    os.makedirs(rgdir, exist_ok=True)
    with open(rgdir + "/rg", "w") as f:
        f.write('#!/bin/sh\nexec /opt/rg/rg --sort=path "$@"\n')
    os.chmod(rgdir + "/rg", 0o755)
paths = {"real": rgdir + ":" + base, "shim": "/opt/ss/bin:" + rgdir + ":" + base}

# CAPTURE=1: stdout goes to a file like Claude Code's Bash tool, with SYMSLICE_SHIM_HEADERS=1 set.
CAPTURE = os.environ.get("CAPTURE") == "1"
capture = "/tmp/claude-0/-workspace-testbed/replay/tasks/b0replay.output"
os.makedirs(os.path.dirname(capture), exist_ok=True)

def run(command, which):
    env = dict(os.environ, PATH=paths[which], SYMSLICE_INDEX_DIR="/tmp/ssidx")
    if CAPTURE:
        env["SYMSLICE_SHIM_HEADERS"] = "1"
    started = time.time()
    with open(capture, "wb") as sink:
        p = subprocess.run(["timeout", "60", "bash", "-c", command], stdout=sink if CAPTURE else subprocess.PIPE,
                           stderr=subprocess.PIPE, stdin=subprocess.DEVNULL, cwd="/workspace/testbed", env=env)
    elapsed = time.time() - started
    stdout = open(capture, "rb").read() if CAPTURE else p.stdout
    return stdout, p.stderr, p.returncode, elapsed

out = []
for command in json.load(open(sys.argv[1])):
    real = run(command, "real")
    shim = run(command, "shim")
    lines = shim[0].split(b"\n")
    stripped = b"\n".join(l for l in lines if not HEADER.match(l))
    headers = len(lines) - len(stripped.split(b"\n"))
    row = {"command": command, "exit_real": real[2], "exit_shim": shim[2], "same_stdout": stripped == real[0],
           "same_stderr": shim[1] == real[1], "headers": headers, "real_s": real[3], "shim_s": shim[3],
           "bytes_real": len(real[0]), "bytes_shim": len(shim[0])}
    if not row["same_stdout"]:
        again = run(command, "real")
        row["real_deterministic"] = again[0] == real[0]
        row["same_sorted"] = sorted(stripped.split(b"\n")) == sorted(real[0].split(b"\n"))
        row["diff_sample"] = [real[0][:300].decode("utf-8", "replace"), stripped[:300].decode("utf-8", "replace")]
        row["full"] = [real[0][:20000].decode("utf-8", "replace"), shim[0][:20000].decode("utf-8", "replace")]
    if not row["same_stderr"]:
        row["stderr_sample"] = [real[1][:200].decode("utf-8", "replace"), shim[1][:200].decode("utf-8", "replace")]
    out.append(row)
json.dump(out, sys.stdout)
