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


## Cycle trace and statistics

`fish-test` now enables the PE's host-side event recorder. The other modes
are unchanged. The CLI drains the records after each complete mesh tick.
Every line includes the completed-tick count and the PE coordinate. Lines
with the same cycle number are simultaneous hardware events, printed in PE
and event-record order, not a sequential sub-cycle execution schedule.

- `FISH_LAUNCH`, `FISH_FORWARD`, `FISH_FAIL`, `MOVE_REPLY_QUEUED`:
  controller decisions and pending-TX creation. `origin` plus its reserved
  local address identifies an outstanding attempt; the same address can be
  reused by later attempts.
- `TX`, `RX`: accepted router input and NI RX FIFO handshakes respectively.
  These are endpoint events, not individual physical router hops.
- `SPARK_OFFER`, `SPARK_PROBE`, `SPARK_REJECT`, `SPARK_CLAIM`, `NO_SPARK`,
  `CLAIM_ABORT`: pool insertion, synchronous read issue, validation result
  and rejection reason, or empty/busy/saturated cases.
- `RC_READ`, `RC_READ_RESULT`, `RC_WRITE`, `ALLOC`: clocked reference
  accounting and address allocation. `ALLOC incoming_rc=1` reserves the
  destination; `incoming_rc=0` allocates a child proxy.
- `MOVE_COMMIT`, `INSTALL_BEGIN`, `PROXY_INSTALL`, `PARENT_INSTALL`,
  `THREAD0_LAUNCH`: source forwarding cell, unpacking and destination
  activation. `FAILURE_CONSUMED` and `SUCCESS_CONSUMED` identify replies
  accepted by the dispatcher, rather than raw network arrival.

The final summary reports per-PE spark and fish counters, outstanding
reservation and pending TX status on either success or failure. `moves`
counts donor commits, not necessarily transmitted packets; `installed`
counts fellow launches. The trace records only existing signals, controller
choices and counters. It does not issue additional simulated RAM accesses,
consume RNG state, or modify scheduling. It is disabled by default for PEs.

Address zero is valid on an initially empty heap. The GC's legacy zero-address
warnings are retained for PEs with a nonempty program image, not fellows with
an empty heap. No free-list layout or allocation semantics are changed.

To save the trace, use e.g.:

```sh
cargo run --bin ouros-simulator --release -- --mode=fish-test --prog-name=FIBPAR 2>&1 | tee fish-trace.log
```
