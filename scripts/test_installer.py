# /// script
# requires-python = ">=3.11"
# dependencies = []
# ///
"""Black-box installer tests, with offline release downloads and real native binary option."""
import argparse
import hashlib
import os
from pathlib import Path
import platform
import shutil
import subprocess
import tarfile
import tempfile
import tomllib

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument('--binary', type=Path)
args = parser.parse_args()
installer = Path(__file__).resolve().parents[1] / 'install.sh'
version = tomllib.loads((installer.parent / 'Cargo.toml').read_text())['package']['version']
system = {'Linux': 'unknown-linux-gnu', 'Darwin': 'apple-darwin'}[platform.system()]
machine = {'x86_64': 'x86_64', 'aarch64': 'aarch64', 'arm64': 'aarch64'}[platform.machine()]
archive_name = f'symslice-mcp-v{version}-{machine}-{system}.tar.gz'
with tempfile.TemporaryDirectory(prefix='symslice-installer-') as tmp:
    root = Path(tmp)
    downloads = root / 'downloads'
    downloads.mkdir()
    payload = root / 'symslice-mcp'
    if args.binary:
        shutil.copyfile(args.binary.resolve(), payload)
    else:
        payload.write_text('#!/bin/sh\nprintf "%s %s\\n" "${0##*/}" "' + version + '"\n')
    payload.chmod(0o755)
    archive = downloads / archive_name
    with tarfile.open(archive, 'w:gz') as bundle:
        bundle.add(payload, arcname='symslice-mcp')
    digest = hashlib.sha256(archive.read_bytes()).hexdigest()
    checksum = downloads / f'{archive_name}.sha256'
    checksum.write_text(f'{digest}  {archive_name}\n')
    mock_bin = root / 'mock-bin'
    mock_bin.mkdir()
    # Only the network boundary is replaced. All extraction, hash checking,
    # version validation, staging and replacement use the actual installer.
    (mock_bin / 'curl').write_text('''#!/bin/sh
set -eu
for arg do
  case "$arg" in
    https://github.com/olegpustovit/symslice-mcp/releases/download/"$TEST_TAG"/*) url=$arg ;;
  esac
  if [ "${previous:-}" = -o ]; then destination=$arg; fi
  previous=$arg
done
[ -n "${url:-}" ]
cp "$TEST_DOWNLOADS/${url##*/}" "$destination"
''')
    (mock_bin / 'curl').chmod(0o755)
    calls = root / 'agent-calls'
    for agent in ('claude', 'codex'):
        (mock_bin / agent).write_text(f'#!/bin/sh\nprintf "{agent} %s\\n" "$*" >> "$AGENT_CALLS"\n')
        (mock_bin / agent).chmod(0o755)
    destination = root / 'install path with spaces'
    env = {**os.environ, 'PATH': f'{mock_bin}{os.pathsep}{os.environ["PATH"]}',
           'TEST_DOWNLOADS': str(downloads), 'SYMSLICE_INSTALL_DIR': str(destination),
           'AGENT_CALLS': str(calls), 'TEST_TAG': f'v{version}'}
    def install(*version):
        return subprocess.run(['sh', str(installer), *version], env=env, text=True, capture_output=True, timeout=20)

    result = install()
    assert result.returncode == 0, result.stderr
    installed = destination / 'symslice-mcp'
    assert installed.read_bytes() == payload.read_bytes()
    alias = destination / 'symslice'
    assert alias.is_symlink() and alias.resolve() == installed
    assert subprocess.check_output([str(installed), '--version'], text=True).strip() == f'symslice-mcp {version}'
    assert subprocess.check_output([str(alias), '--version'], text=True).strip() == f'symslice {version}'
    assert install().returncode == 0
    # An update corrupted in transit must fail without removing the working binary.
    registered = calls.read_text().splitlines()
    assert f'claude mcp add --transport stdio --scope user symslice -- {installed}' in registered, registered
    assert f'codex mcp add symslice -- {installed}' in registered, registered
    before = installed.read_bytes()
    archive.write_bytes(archive.read_bytes() + b'corrupt-download')
    result = install()
    assert result.returncode != 0, 'corrupt download accepted'
    assert installed.read_bytes() == before, 'failed update replaced existing binary'
    result = install('../untrusted')
    assert result.returncode != 0, 'invalid version accepted'
    assert installed.read_bytes() == before
    assert alias.resolve() == installed
    env['SYMSLICE_INSTALL_DIR'] = 'relative/path'
    assert install().returncode != 0, 'relative installation path accepted'
    print('PASS: native install, path with spaces, checksum tampering, failed-update preservation, invalid inputs, agent registration')
