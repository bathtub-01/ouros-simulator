# 2x2 FISH smoke test

Compile `FibPar.hs` with the project's MicroHs compiler and replace
`src/hardware/ouros/benchmarks/fibpar.rs` with the generated Rust image.
The exported static must be `FIBPAR: LazyLock<Program>`, as in the other
benchmarks. The supplied stub is deliberately empty and is rejected by the
runner. The compiled image must contain an `Atom::Par`.

Run from the existing simulator repository (with its Cargo manifest):

```sh
cargo run --release -- --mode=fish-test
```

The optional `--prog-name=FIBPAR` is equivalent. This mode is separate from
the single-core benchmark and GC suites. It creates a 2x2 mesh, with main at
(0,0) and three fellows, each with 16K heap cells and the usual GC threshold.
All four cores use their ordinary GC/free-list and NoC tick paths. Only the
main receives the startup pulse. Sparks originate in the compiled program,
not from test-time writes to the spark pool or heap.

After each complete mesh tick, the runner checks whether a fellow's
`successes_received` counter is nonzero. This counter is incremented when
`receive_success` has scheduled `ni_launch`, not on raw NI packet arrival.
It also checks that thread 0 is occupied and that the fishing reservation has
been consumed. It then returns the intentional `FishTestSucceeded` simulation
error, which is reported by the existing top-level error reporting path.
This stops the entire simulation before evaluation can require a remote FETCH.

The test reports a failure if main completes without a successful steal, the
cycle limit (100,000 mesh ticks, including startup) is reached, or a simulator
error occurs. Timeout reports include per-PE fish statistics and spark counts.
As with the existing CLI, reported errors do not alter the process exit code;
look for `FISH TEST PASSED` (not just a successful process exit). This is a
manual smoke test, not a complete distributed evaluation or a timing audit.
