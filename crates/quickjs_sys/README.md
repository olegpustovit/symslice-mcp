# QuickJS-NG bridge

Ported from Splice (MIT, see LICENSE). The vendor directory contains
QuickJS-NG v0.18.0 engine sources from the upstream tag archive, with two
local changes in quickjs.c. The sandbox build selects UTC for local date
operations, and the shim can distinguish a saturated-heap exception from
a JavaScript exception whose thrown value is null.

tarball https://github.com/quickjs-ng/quickjs/archive/refs/tags/v0.18.0.tar.gz
SHA-256 28bcd89aa3683fd2a946537e5ce3f11cc46b5cbf3383c7561aaef3df5ff9f1dd

The upstream MIT license is in vendor/LICENSE. The build uses cc and links
quickjs.c, libregexp.c, libunicode.c, dtoa.c and the local shim. It excludes
quickjs-libc, a module loader, qjs and qjsc.

Each run gets a fresh runtime, a bounded heap and native stack, and a cooperative
interrupt handler. The fixed date is 2026-01-01 at UTC midnight, and Math.random
uses a seeded xorshift. The host exposes only JSON calls and a bounded log.
