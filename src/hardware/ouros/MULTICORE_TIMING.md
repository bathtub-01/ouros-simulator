# Multi-core simulator timing contract

Scope: the additions for mesh transport, NI/FISH, spark hints, remote RC,
remote-root collection and their interfaces to the original core. The
source baseline is the fish-smoke-test archive plus the fish-trace update.
This is a simulator-side timing audit, not a claim of equivalence to an
RTL implementation that does not yet exist.

The PE interface matrix v2 is the arbitration contract. The later decisions
(no allocation epochs, Idle-only FISH claims, distinct main/fellow roles)
take precedence over older design notes. FETCH and RELEASE are not added.

## Clock convention

All observations use the state before an edge; `tick()` commits the edge.
A trace cycle number is the number of completed mesh ticks. A RAM request
issued at edge n produces a registered output observable after edge n;
logic consuming that output and committing another operation does so at
edge n+1. Simultaneous trace events need not be a causal sequence.

## Storage and arbitration

| Resource | RTL contract represented by the simulator |
| --- | --- |
| Spark FIFO | Enabled synchronous read/write RAM, separate head-read/tail-write ports. Registered head output, empty/pop-last enqueue bypass. Full FIFO may accept simultaneous pop and offer. No combinational storage indexing in the protocol. |
| stillSpark | Two clocked ports: A offer/claim clear/probe (exclusive), B GC reclaim clear. Clear overrides same-address offer or probe; explicit bypass avoids ambiguous collisions. |
| Heap/working RAM A | Lock DHeap input A, await FSM Idle, then issue the clocked probe or forwarding write. Ordinary B traffic is not locked. No heap result from a newly issued read in the same cycle. |
| Outstanding writes | Existing bounded address CAMs and Reducer registers. NI waits for actual heap write and allocation feedback publication; a same-edge dequeue is not a committed write yet. |
| Incoming RC | Single-port synchronous u16 RAM. One read or write per edge. GC root scan owns it outside Idle. No claim while GC active. |
| Pin mirrors | Two independent enabled synchronous one-bit dual-port banks, one at DHeap and one at GC. RC writes update both mirrors. Explicit registered bypass for a read coinciding with a mirror write to the same address. |
| GC tag RAM | Root scans issue a physical port-A tag read, alongside an RC read for non-program cells; port B appends at most one worklist cell. Mutator work takes priority. Reissue an interrupted scan address; forward a mutator tag write into a stalled Mark/Sweep response. |
| AddrBox | NI borrows only the DHeap slot, after locking A and waiting for Idle. An allocation grants one address, one B write and one bookkeeping feedback on the same edge. Existing seven Reducer slots are unchanged. |
| Parent install | Held low-priority B request, independent of A and of address allocation. Receiver advances only on the registered receipt of an actual B fire. Reserved parent's working bit is already false. |
| Router/NI FIFOs | Existing bounded non-fall-through register FIFOs. All inter-router and PE signals sampled from pre-edge state. Round-robin grant remains stable while blocked. Priority advances only when accepted. NI has RX FIFO and one protocol pending-TX register; no added TX FIFO. |

The bounded child-address deduplication, temporary-root membership checks,
and selection logic are combinational comparisons over at most APP_LENGTH
entries. These are not heap walks or hidden RAM ports. The RNG step and
64-bit target modulo are combinational in this version (routing policy is
unchanged). RTL must implement these same combinational operations or
introduce corresponding FSM stages in both models.

## Ideal timing, excluding stalls

### Donor

1. Acquire A after any in-flight operation drains; verify GC Idle and
   outstanding deallocation/feedback safety.
2. At edge n issue heap A, working A and flag A reads; pop FIFO head.
3. At n+1 validate the registered results. Rejection can issue the next
   probe on this edge. Acceptance registers the App and clears stillSpark.
4. At n+2 issue the first child RC read, if any. Subsequent reads may issue
   on consecutive edges. Capture one returned count per edge. Once all
   counts have passed overflow checks, write one increment per edge; the
   last read response can drive the first write on that edge.
5. At the edge after the final RC write (or directly after claim for a
   pointer-free App), write the forwarding cell and commit the durable
   FishSuccess TX register. Release the A/GC hold after this edge.
6. Router acceptance can occur on a following edge; TX valid/bits remain
   stable until accepted.

### Receiver

- Reserve the root with known incoming RC=1 before FISH transmission.
- Each distinct child consumes at most one exclusive AddrBox grant, one
  proxy B write and one allocation-barrier operation per edge. The proxy
  address mapping remains in the installation registers.
- After all proxies commit, present the rewritten parent to B. Normal
  frozen writes and internal heap-B operations can delay this request;
  preserve valid/bits and the temporary roots until B fire.
- At the next edge after parent fire, launch thread 0 if its context and
  DHeap A are available. Success is counted only for this launch.

### Root scan and immediate reclamation

- Idle -> Root issues the first tag read, plus RC read when starting at a
  fellow's empty program prefix. Every subsequent uncontended scan edge
  consumes the previous response and issues the next address. Permanent
  program-image roots are scanned once through tags; only the remaining
  addresses need the RC scan. No duplicate worklist insertion.
- A conflicting mutator edge discards the pending scan tag. When the ports
  are available the collector reissues the same address and waits one edge
  before consuming it. This is explicit timing, not an asynchronous retry.
- The optional immediate-reclaim request stays at its FIFO head while a
  synchronous pin lookup runs (after any remote pin has been created).
  A same-address positive RC write wins over reclamation. The collector
  suppresses optional reclaim throughout an exclusive donor claim.
- If allocation feedback or NI allocation updates the tag of an interrupted
  Mark/Sweep lookup, forward the updated tag. At the current sweep cursor,
  allocation is still in the unswept region because the allocation stalls
  sweep that edge. Mark it so that sweep does not reclaim it afterward.

## What was intentionally not changed

- Stacks, existing single-core memory access schedules, reducer/ALU
  evaluation, original FIFO sizes, and normal local dereference policy.
  The only Reducer edit passes current AddrBox slot 0 to the new NI CAM
  query; the original local query uses its normal input wire.
- Existing RAM primitive `DualPortMem::new` preserves legacy single-core
  behaviour. New metadata banks use `new_clocked`, which holds the output
  on disable. RTL should configure legacy memories' same-port write/read
  behaviour to match their existing contract; new banks avoid ambiguous
  cross-port read/write collisions explicitly.
- RAM initialization through `image()`/constructors represents an initial
  RAM image, not a multi-cycle runtime reset walk. If the RTL performs a
  runtime initialization walk, it must be modeled explicitly in both.
- Host-only test fixtures, statistics (including peak working-set
  traversal), and trace strings may observe memory or registers without
  creating simulated accesses. No such observation drives protocol/GC
  control. No actual hardware RAM read is added for a statistic.

## Regression coverage and verification status

Added tests for enabled RAM output hold; spark FIFO wrap/full-pop-offer and
flag-clear forwarding; Root scan reissue after free-list traffic and NI tag
writes; stalled Mark tag forwarding; Sweep allocation at its cursor; first
positive pin/reclaim collision; coincident pin reads and writes; NI parent B
backpressure; raw TX/FISH mux lock; router arbitration under backpressure.
Existing transfer, repeated-pointer, role and FISH-trace tests remain.

The source-only archive lacks a Cargo manifest, and no Rust/Verus toolchain
is available in the editing environment. These are authored regression
tests, not executed results. Run `cargo test --bin ouros-simulator` in the
complete repository, then the existing 2x2 `fish-test` with the compiled
FIBPAR image. Exact RTL equivalence must subsequently be established by
cycle-by-cycle differential simulation against the agreed RAM/arbiter
configuration, including concurrent mutator/collector traffic.
