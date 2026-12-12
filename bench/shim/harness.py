import subprocess, sys, os
# Stands in for an agent harness: runs one shell command and captures its output through a pipe.
p = subprocess.run(["bash", "-c", sys.argv[1]], capture_output=True, stdin=subprocess.DEVNULL)
sys.stdout.buffer.write(p.stdout)
sys.stdout.buffer.write(("[exit %d]\n" % p.returncode).encode())
