#!/usr/bin/env python3
from pathlib import Path
import tomllib

root = Path(__file__).resolve().parents[2]
lock = root / 'Cargo.lock'
names = []
for line in lock.read_text(encoding='utf-8').splitlines():
    if line.startswith('name = '):
        names.append(line.split('"')[1])

direct = {}
for cargo in sorted(root.rglob('Cargo.toml')):
    if 'target' in cargo.parts:
        continue
    pkg = tomllib.loads(cargo.read_text(encoding='utf-8'))
    if 'package' not in pkg:
        continue
    crate = pkg['package']['name']
    for dep in pkg.get('dependencies', {}):
        if dep not in direct:
            direct[dep] = f'{crate} production dependency'

lines = ['# One row per Cargo.lock package.', '']
for n in sorted(set(names)):
    reason = direct.get(n, 'transitive via dependency graph')
    lines.append(f'{n} # {reason}')

out = root / 'scripts/build-gate/deps.allow'
out.write_text('\n'.join(lines) + '\n', encoding='utf-8')
print(f'wrote {len(set(names))} packages to {out}')
