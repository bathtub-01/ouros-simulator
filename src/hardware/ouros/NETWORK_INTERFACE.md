# Network interface and FISH

## Protocol

- `Fish { origin, return_addr, age }`: the origin PE has reserved a local
  heap address. Age counts unsuccessful probes, not router hops.
- `FishFailed { return_addr }`: cancel the matching reservation and begin
  the existing retry cooldown.
- `FishSuccess { dst, src, node }`: FISH-specific PUT(MOVE), not retry-FETCH
  PUT_FRESH. The packet contains exactly one source-local App.
- `App(App)` remains raw external transport traffic and is not executed.

The NI retains its RX FIFO and no TX FIFO. `Fishing` owns one pending TX
register and at most one outstanding request. Router round-robin selection
is held across backpressure and advances only on fire. An already blocked
raw App TX retains its mux grant until accepted; pending fish control TX
cannot preempt it. The original random routing,
origin exclusion and failed-probe age policy are unchanged.

## Donor: idle-only, synchronous claim

Sparks are address-based hints. There is no allocation generation; an old
FIFO entry can select a newly sparked App at the same address. The FIFO uses
an enabled synchronous two-port RAM (head read, tail write); its read-output
register and an explicit empty/pop-last enqueue bypass supply the head. The `still_spark` bit is cleared on reclaim or successful
validation; retiring an invalid FIFO entry alone does not clear that bit.

1. If the spark FIFO is empty or GC is not Idle, forward/fail the FISH
   without probing or consuming any hints.
2. Lock DHeap A, wait for its FSM to reach Idle and settle outstanding
   writes/reclamation/feedback. B and the Reducer remain independently
   serviceable. An unpublished candidate is not read from old RAM contents.
3. In one cycle issue physical heap A, working-bit A and still-spark A
   reads for the registered FIFO head; retire it into the probe register.
   Hold the collector in Idle (prevent a new collection and immediate
   reclamation). Next cycle classify the synchronous outputs. Reject
   invalid, working, WHNF, proxy, or not-yet-published Apps. On rejection,
   the next head can be issued on that same edge.
4. Retain a validated App in the claim register and clear its spark bit.
   Deduplicate its child addresses (bounded by App length). Issue one
   remote-RC RAM read per cycle, consuming the previous response on the
   next cycle. Preflight all counts before any increment, so overflow can
   discard the optional spark without partial accounting. Then write one
   incremented count per cycle. GC remains Idle and DHeap A exclusive
   through the transaction; no extra claim root scan is needed.
5. After all writes commit, install the forwarding cell through heap A and
   publish FishSuccess in the durable pending-TX register on the same edge.
   The pre-pinned receiver reservation protects the reverse reference.
   Release A and the GC idle hold; the pending TX register retains the
   response under router backpressure.

The existing producer CAM and pending feedback/deallocation checks are
combinational checks over bounded pipeline/FIFO state, not RAM reads. Both
heap publication and the corresponding GC allocation feedback must commit
before a child RC is incremented. The NI uses the current AddrBox slot for
the Reducer's Special-state check, not the previous cycle's input wires.

## Fisherman

Only fellows originate FISH. A reservation borrows the DHeap AddrBox slot
once A is locked and Idle. Initialize the reserved cell through B and set its
known-zero incoming count to one through the RC RAM write port while GC is
Idle. Thread 0 is reserved until the reply. On failure, the known provisional
count is cleared by one clocked write, also in Idle. GC subsequently reclaims
unused reservations. These two writes do not need an RMW because the old
count is known by protocol invariant.

The success handler holds the RX head during unpacking. Allocate at most one
proxy per distinct remote child per cycle using only the DHeap address slot,
write proxies via B, and keep temporary roots until the parent is installed.
Rewrite every transferred PTR into a local shared PTR. Hold the rewritten
parent at the lowest-priority B input, without locking A or borrowing its
AddrBox slot. Wait for an actual B handshake; the following cycle observes
its registered receipt and may launch from the retained parent register,
without a direct heap read. Only new allocations reset the working bit;
the reserved parent is already non-working. The local launch sideband establishes the
thread-0 stack/frame/working state and emits a normal ActiveApp. Completion
writes back WHNF and pops thread 0, allowing further fishing.

## Roles and startup

`ProcessingElement::new` assigns (0,0) as main, with the supplied heap and
code images. Fellows start with an empty heap and the same code image.
`new_with_role(..., is_main)` permits explicit role and local image selection.
Both roles initialize GC free lists and stage free addresses before any
execution. Only main accepts `start`, reads heap address zero synchronously,
and emits the initial thread-0 token on the following edge. Only main can
assert `done`; a fellow's empty thread 0 is an idle status, not termination.
`OurosMesh::done` observes the main completion signal. `OurosCore::new`
continues to construct a standalone main core.

## Remaining scope

- Retry FETCH/WAIT/PUT_REF/PUT_FRESH/PUT_WHNF and network RELEASE remain
  unimplemented. A demanded FetchMe parks the local thread. Successful
  moves retain remote counts conservatively until RELEASE exists.
- Local-spark scheduling and guided fishing remain separate milestones.
- See `MULTICORE_TIMING.md` for the clock-level contract and audit scope.
  The new protocol and RC/GC control paths no longer inspect RAM contents
  combinationally; initialization, tests and profiling remain host-side.
- Source-only update: tests were not compiled or executed in the editing
  environment (no Cargo manifest or Rust/Verus toolchain).
