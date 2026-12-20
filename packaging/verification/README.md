# Guarded XeLaTeX qualification

`build-guarded-xelatex.sh` builds a separate XeLaTeX candidate using the pinned
Debian source and development archives listed in the script. Supply the
authenticated academic runtime root filesystem for linking. The build directory
must be new. The script prints the candidate's digest after checking its dynamic
library links.

```sh
packaging/verification/build-guarded-xelatex.sh \
  /path/to/inputs /path/to/academic/rootfs target/guarded-xelatex
```

With `HLATEX_GUARD_RETAINED_PREAMBLE=1`, the guard rejects the six instrumented
timer and random-state operations before a checkpointed pass can return an
artifact. Its exit status is 86. A verifier must handle that status by running a
clean pass with stock XeLaTeX.

The compiled guard is one input to checkpoint qualification. Verified reuse
also depends on exact source, feedback, and execution identity, complete
admission and restore checks, and clean fallback on rejected or incomplete
turns. The Patras release command in the [compatibility fixture
guide](../../tests/fixtures/compatibility/README.md) checks desktop latency and
the exported PDF. The academic native tests check serial build parity for
changes to source and bibliography data.
