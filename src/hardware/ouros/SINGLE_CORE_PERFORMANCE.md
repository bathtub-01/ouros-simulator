# Single-core host performance, follow-up to combinational memoisation

This patch starts from the first combinational optimisation. It does not
change simulated clock frequency, clock-edge ordering, RAM access schedules,
GC policy, pointer representation, NoC, thread scheduler, statistics detail
levels, sample frequency, or the wall-time timer in main.rs.

## Core mux and wiring

The four core-local priority arbiters are stateless. Select the first valid
FIFO head directly and copy only the chosen payload into the consumer input.
FIFO heads are stable during the two wiring passes. Reuse the selected payload
in the second pass; recompute all ready signals at the previous assignment
points. All four ready values are sampled before any consumer input is
rewired, just as before. NI B is still lowest priority; its handshake is
checked against the local selection and DHeap B fire. The general arbiter
and NoC router implementations are unchanged.

Stable main DHeap, frozen overflow, Reducer spine/nested and ALU payloads
are assigned once per cycle, at their first original assignment points.
Reducer free addresses have already been wired before reading its outputs.
The second pass still rewires ready and valid. DHeap sub output remains live
because it depends on the current B handshake. Address consume, feedback,
GC requests, spark offer, CAM search/found and NI B commit are not hoisted
across their live dependencies. Test builds recompute valid payloads in both
passes to check the stability assumption.

Do not evaluate invalid Reducer spine and nested payloads. Do not copy an
invalid GC heap-read response or invalid DHeap split payload. Invalid data
may retain its preceding value: downstream consumers use the matching
valid/fire signal. This is a deliberate difference in don't-care wire values,
not a change to valid transactions. In particular the GC monitor is read only
on monitor_valid, the heap-read response only on heap_read_valid, and Ring
input data only on in_fire. Diagnostic text from invalid payload computation
is not an architectural output.

## GC monitor bank

The input and current banks remain distinct. All monitor input writers mark
their affected slots, and only these slots are copied at the existing child
clock boundary. A full-spine monitor write still overrides a coincident
big-dereference monitor write to the same slot. Mark still inhibits both
writes. The bank is private to GC; core instrumentation reads via monitors().
No GC root scan or reclaim operation is skipped. Register::commit_slot is an
opt-in method for this explicitly write-enabled bank; ordinary Register::tick
and existing stack/memory implementations are unchanged.

## Dereference

A non-overflowing result is built directly in its final App. Overflow builds
the same frozen prefix and active continuation, retaining atom order and
split pointer uniqueness. Dashing is fused with target copying, not applied
to caller prefix/suffix; newly allocated Ptr atoms retain their flags. Remote
sharing forces dashing just as the previous pre-dash path did. SEQ discards
the target. The old implementation is preserved under cfg(test) as an oracle.
No memory access or allocation address is changed.

## Working-set measurement

Every 500 cycles the same graph traversal begins from the same roots at the
same pre-edge point. Reuse a visited bitmap and DFS stack, count visited cells
rather than constructing a list solely to get its length. This intentionally
preserves the legacy working-set definition, including its limitations for
multi-core remote roots. Statistics recording remains enabled as before.

## Verification

The existing without_cache reference uses unconditional Reducer evaluation,
full monitor-bank copies, repeated selected-payload wiring and original
array-staging dereference. It is not a separate historical binary. New tests
compare direct dereference over all App/target lengths and pointer positions,
sharing flags, SEQ, monitor slot updates, priority mux readiness between passes,
and repeated working-set traversal. Existing cycle-by-cycle Fibonacci and
FISH tests are retained. Compare the actual previous binary's cycle counts,
statistics and final result as an independent check. Tests must still be run
with the repository's Rust/Verus toolchain; this source-only environment does
not provide it.
