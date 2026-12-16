# NoC host simulation optimisation

This change follows the packed-Atom update. It does not change the NoC
architecture, packet format, coordinate system, buffer depth, routing policy,
round-robin ordering or the number of simulated cycles. No changes to generic
FIFO/arbiter modules, PE dispatch, NI, GC, statistics, or single-core logic.

## Host representation

- Each router owns five inline, two-entry input FIFOs. The original port order
  is North, South, West, East, Local. They remain non-pipelined: pre-edge
  occupancy determines acceptance; a full FIFO cannot refill on a pop edge;
  no empty-FIFO fall-through. An enqueue stages one clone of the accepted
  input and moves it to the FIFO at the edge.
- Output arbiters no longer own packet vectors. One five-bit request mask per
  output selects an input FIFO index in the original round-robin order.
  Priority advances to selected+1 (mod 5) only on a valid/ready transfer;
  blocked outputs hold their chosen index, including while new contenders
  arrive. The selected-index cache has no simulated clock latency.
- A FIFO head changes only on a pop or a push into an empty FIFO. All route
  masks and selections are refreshed immediately after such an edge. With
  no head change, there can be no successful output transfer or priority
  change; setting a held selection does not change the selected index.
  An enqueue behind a head changes ready but not routing. Ready is always
  derived from current occupancy. Empty arbiters and FIFOs without transfers
  need no host state writes at commit.
- The network connects horizontal and vertical pairs in place with safe
  disjoint mutable borrows. The old cardinal-output snapshot vector is gone.
  Reading an output does not depend on input assignments, so all connections
  see the same pre-edge state; **all wiring completes before the first router
  tick**. No link bypasses the FIFO or makes a packet traverse extra hops.
  Local injection bounds are still checked on valid input; absent perimeter
  links remain invalid and never ready.
- Valid packets alone are copied into input wires; only accepted packets
  are copied into the enqueue staging slots. Invalid internal data wires may
  retain stale bits; no consumer may use invalid payloads. Public output
  snapshots retain the original default payload when invalid. The public
  `Router`, `Network`, `Packet`, and ready/valid port API is unchanged.

For ordinary inline NoC payloads (including `NetworkPayload`), the router
and mesh stepping paths no longer allocate heap storage. A caller-defined
payload with an allocating `Clone` or `Default` can still allocate. Traffic
generators, trace/statistics collectors, and error paths are not covered by
this guarantee. Every router still advances once per mesh cycle; this is
not event-driven time advancement, and no parallel stepping is introduced.

## Regression checks

`router_reference.rs` is the exact previous router implementation (apart
from sharing the public packet types); it is compiled only in test builds.
The new mesh differential test uses the previous snapshot wiring schedule
and compares every cardinal and local port after every simulated edge:
ready, valid, and all fields of valid packets. Includes 1x1, 1x5, 5x1, 4x3,
and 8x8 meshes, wide payloads, deterministic random/hotspot contention,
backpressure and eventual drain. The original property tests and FISH tests
remain. Additional checks cover full FIFO pop/push timing and no payload
cloning on idle cycles even with stale invalid input bits.

## Measuring host performance

Build and run the same workload on the old and new release binaries with
identical seeds, mesh size, traffic, compiler settings and host conditions.
For example (copy each binary to a different name before rebuilding):

```
/usr/bin/time -f 'wall=%e s peak_RSS=%M KiB' ./noc_eval_before \
  --width 8 --height 8 --packets 1000000 --rates 0.02,0.20 \
  --pattern both --seed 1 --out-dir /tmp/noc-before
/usr/bin/time -f 'wall=%e s peak_RSS=%M KiB' ./noc_eval_after \
  --width 8 --height 8 --packets 1000000 --rates 0.02,0.20 \
  --pattern both --seed 1 --out-dir /tmp/noc-after
diff -r /tmp/noc-before /tmp/noc-after
```

This includes traffic generation and CSV output, so it measures full driver
wall time, not isolated router tick throughput. Compare existing cycle,
latency, throughput and packet statistics as well as wall time. The FISH
smoke test should retain its exact trace/cycle count for the same program
and initial state. No Rust tests or performance measurements were run in
the authoring environment (toolchain and Cargo manifest unavailable).
