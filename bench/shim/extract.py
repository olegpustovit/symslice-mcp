#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.10"
# dependencies = []
# ///
"""Extract read-only grep/rg shell commands from dev-i0/i1 agent transcripts, grouped by instance."""
import glob, json, os, re, subprocess, sys, collections

RESULTS = os.path.expanduser("~/projects/symslice-wt/jcm/bench/agent-pilot/results")
TOOL = re.compile(r"(^|[;&|(\s`\"'])(rg|grep)\s")
UNSAFE = re.compile(r"sed\s+-i|(^|[^0-9&])>\s*(?!/dev/null)[^&>]|\brm\b|\bmv\b|\bcp\b|python|pytest|pip\b|"
                    r"git\s+(apply|checkout|stash|reset|commit|add|clean|restore)|apply_patch|\btee\b|"
                    r"\btouch\b|\bmkdir\b|<<|\bperl\b|\bchmod\b|\bln\b|\bpatch\b|\bsymslice\b")
instance_of = {}
for rows in glob.glob(f"{RESULTS}/dev-i[01]*.jsonl"):
    for row in open(rows):
        try:
            row = json.loads(row)
        except ValueError:
            continue
        if "id" in row and "instance" in row:
            instance_of[row["id"]] = row["instance"]
images = set(subprocess.run(["docker", "images", "--format", "{{.Repository}}"], capture_output=True, text=True).stdout.split())
by_instance = collections.defaultdict(list)
seen = set()
total = 0
for run in sorted(glob.glob(f"{RESULTS}/dev-i[01]*")):
    path = os.path.join(run, "transcript.jsonl")
    if not os.path.isfile(path):
        continue
    meta = os.path.basename(run)
    instance = instance_of.get(meta)
    if instance is None:
        continue
    for line in open(path):
        try:
            event = json.loads(line)
        except ValueError:
            continue
        commands = []
        item = event.get("item") or {}
        if event.get("type") == "item.completed" and item.get("type") == "command_execution":
            commands.append(item["command"])
        for block in (event.get("message") or {}).get("content") or []:
            if isinstance(block, dict) and block.get("type") == "tool_use" and block.get("name") == "Bash":
                commands.append(block["input"].get("command", ""))
        for command in commands:
            if not TOOL.search(command):
                continue
            total += 1
            if UNSAFE.search(command) or (instance, command) in seen:
                continue
            seen.add((instance, command))
            by_instance[instance].append(command)
image_of = lambda i: "swebench/sweb.eval.x86_64." + i.replace("__", "_1776_")
usable = {i: c for i, c in by_instance.items() if image_of(i) in images}
print(f"grep/rg commands {total}; read-only unique {sum(map(len, by_instance.values()))} in {len(by_instance)} instances; "
      f"with local image {sum(map(len, usable.values()))} in {len(usable)} instances", file=sys.stderr)
json.dump({i: {"image": image_of(i), "commands": c} for i, c in usable.items()}, open(sys.argv[1], "w"), indent=1)
