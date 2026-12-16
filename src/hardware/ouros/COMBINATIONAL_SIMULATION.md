# Combinational simulation optimisation

This change is host-side only. `HwModule::tick` still executes `update_stat`,
`update_local`, and `tick_children` in the same order. No simulated register,
RAM latency, FIFO capacity, arbitration priority, clock boundary, NI grant,
GC phase, or statistics level is changed. The two ordered wiring passes in
`OurosCore::update_local` remain; this is **not** a new fixed-point solver.

## Cache contract

`common/comb_cache.rs` provides two bounded (one-entry) cache types:

- `Memo<K,V>`: compare all dependencies with the last key. The result can
  survive clock edges. Construct the stored key only on a miss. Both valid
  and invalid results are evaluated as before, including errors.
- `EdgeMemo<K,V>`: small decode results derived from stable current state,
  with explicit keys for live input dependencies. The core opens a scope
  before wiring; DHeap and Reducer close it before their children clock.
  The standalone components use ordinary evaluation when no scope is open.

Caches are per instance. `Cell`/`RefCell` require no locks or unsafe code;
exclusive `&mut` PE stepping can still run on different host threads.
These cache types are `Send` when their contents are `Send`, but are not
`Sync`. Do not share a component's getters concurrently. No Rayon changes
are included.

Do not memoize arbitrary getters by cycle number. Public inputs can be
assigned more than once within a clock cycle. Do not mutate current register
values, RAM output registers or stack contents behind an active edge scope.
Normal next-state commands (`connect`, RAM read/write commands, stack
push/pop commands) do not change those current values before their edge.

## Dependencies

| Calculation | Current-state dependencies | Live-input key / invalidation |
|---|---|---|
| DHeap WHNF branch, IA stage 1, resume, split | Current FSM/holder, stack tops, RAM output registers, argument index, non-exist register | Edge scope; no live input |
| DHeap IA stage 2 | Current holder/argument index, frame/stack tops, RAM output, non-exist | IA stage 1 and `reserve_thread_zero` |
| DHeap waiting thread | Current stacks/holder/FSM, IA stage 1 | B heap address |
| DHeap dereference pair (main + overflow) | Actual demander and target Apps (including all PTR flags), selected argument, split address | `remote_target_shared`; exact value key across edges |
| Reducer big-spine and nested-app scans | Current FSM, input holder, code RAM output, saved spine, index | Edge scope; no live input |
| Reducer address demand count | Current FSM/code/holder | `app_ready` (Special/Y) |
| Reducer spine and frozen output | Current register/code state | All `free_addrs` bits; scoped |
| Reducer instantiation | Template, actual argument App, effective address bank, big-spine offset | Exact value key across edges |
| ALU result | Full incoming App and stack index | Exact value key across edges; ready/valid remain live |
| Router route/arbiter input bundles | Registered FIFO heads | Refresh after a pop or enqueue into an empty FIFO; ready and RR priority/held selection remain live |

DHeap's holder-out valid/bits can change during its local update; these are
NOT covered by the DHeap decode cache. Ready, fire, search, `found`, spark
validity and GC immediate reclamation are not frozen in an edge cache.

## Core wiring

The following outputs have no dependency on the assignments made inside the
two-pass loop and are captured once after top-level NI inputs are assigned:
DHeap main App and destination, overflow App/split, deallocation, free-address
request/feedback, GC heap-read output, AddrBox registered address bits/valid.
The FIFO heads/priority selection cannot change before the edge, so each
core input arbiter captures them once. Both passes still calculate and drive
ready with their then-current values. Reducer spine bits can be reused from
its GC monitor assignment to routing within a pass; neither intervening
`in_app` nor readiness assignments affect these bits.

Specifically keep GC free-list output and feedback, AddrBox feedback/ready,
Reducer `app_ready`-dependent requests, DHeap A/B ready/fire, NI B selection,
spark offers, and search/CAM masking at their existing assignment points.

The router refresh condition is based on pre-edge FIFO handshakes, not input
valid alone. It refreshes derived head bundles after the FIFO and arbiter
edges only if at least one head might have changed. A push behind an occupied,
unconsumed head does not change route or data. FIFO occupancy is still queried
live; round-robin priority and held grant are never frozen by this cache.

Other combinational changes: compute Reducer address demand count once before
building its bit vector; compute AddrBox shift enables using one prefix OR
instead of repeated prefix scans; remove duplicate output getter calls at
individual routing/monitor assignment sites; short-circuit non-combinator
routing before scanning WHNF length; construct ALU error strings lazily.
No statistics, general allocation, packet representation, or parallel
scheduling optimisation has been performed.

## Validation

`without_cache` is test-only, thread-local, panic-safe, and disables the memo
lookups, second-pass FIFO selection reuse, and router refresh elision. It is
not a second simulator or the untouched historical baseline: the hoisted
core values are independently recomputed/asserted at the end of each wiring
pass in test builds. New tests exercise live-input mutation without an edge,
split address/remote pin changes, template address changes, cached vs
uncached Fibonacci (with/without GC pressure), router backpressure, and
per-edge FISH event/heap comparisons including child-proxy installation.

Run:

```sh
cargo test --bin ouros-simulator
cargo test --bin noc_eval
cargo run --bin ouros-simulator --release -- --mode=all --num-threads=1
cargo run --bin ouros-simulator --release -- --mode=fish-test --prog-name=FIBPAR
```

Compare the actual historical baseline and optimised release runs with the
same benchmark images, heap sizes, stat detail, compiler flags and host
thread count. Compare cycle counts, reductions, allocations, peak working
set and FISH trace, then host elapsed time (median of repetitions). No speedup
or RTL-equivalence claim is made until those results have been checked.
