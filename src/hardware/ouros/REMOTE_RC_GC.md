# Incoming remote-reference roots

Each local collector owns one synchronous single-port `u16` count per heap
cell. A nonzero incoming count is a root. Ordinary local PTRs are distinct
from global FetchMe references. FISH pre-credits the reserved destination
with count one, then the donor increments each distinct child before
replacing the source with a forwarding cell. FishFailed clears the known
provisional count.

## Clocked access and ownership

- Root scanning owns the RC memory outside Idle. No FISH claim or RC mutation
  starts in Root, Mark, or Sweep. The donor holds Idle throughout validation,
  count preflight/update, and forwarding commit. Allocation feedback and
  free-address staging can continue. Immediate reclaim is suppressed during
  this bounded exclusive transaction; outstanding deallocation notifications
  are drained before the initial probe.
- `ReadRc(addr)` issues a synchronous RAM read. The next cycle's output can
  be captured while another address is read. `WriteRc { addr, count }`
  commits one count at an edge. All candidate increments are preflighted
  before writes, preserving the overflow check without a combinational peek.
- Receiver reservation and cancellation write their protocol-known counts
  (1 and 0) while Idle. Child proxy allocation does not write the RC memory;
  it retains the existing phase-dependent GC allocation barrier. Temporary
  proxy roots remain protected until the parent B write and launch commit.

## Local one-bit reference-count optimisation

DHeap and the collector each hold a synchronous one-bit pin mirror
(`remoteRC != 0`). These are explicit RAMs, not extra asynchronous read ports
on the count memory. Every RC write updates both mirrors on the same edge.
DHeap reads the pin associated with its next `addr_holder` in parallel with
its existing memory operations. This preserves the timing of its local
shared/unique-pointer decisions. GC uses a separate clocked pin probe for
an immediate-deallocation FIFO head once remote pins have been created;
that optional event is held until the bit is available. Before any remote
reference has been created, the original immediate-reclaim path is retained.
Coincident mirror read/write uses explicit registered forwarding, not a
part-specific cross-port collision mode. A new positive pin also defeats a
same-edge optional reclamation. GC marking sees all remote roots via its RC
scan, and no new remote roots can be established during that collection. Sweep therefore only needs the
existing temporary-root safeguard, not a combinational remote-count lookup.

This uses two extra one-bit-per-cell RAM banks, trading modest metadata
storage for preserving the single-port count RAM and independent timing of
DHeap and GC. The root scan remains O(heap size). It reads the bookkeeping tag through
port A and the count through the independent single-port RC RAM in the same
cycle, then uses those registered outputs on the next cycle. Program-image
roots require only the tag read; their RC counts need not be scanned again.
A competing mutator request invalidates the pending tag response and the
collector reissues the same address when the ports are available. An
allocation write that changes a stalled Mark/Sweep tag lookup forwards its
new tag into the response register. During Sweep, allocation at the current
cursor is treated as not yet swept, including NI allocations.

Network RELEASE is deferred, so successful migration counts conservatively
retain cells. Distributed cycles remain uncollected. The older Root/Mark
new-remote-root barrier design is intentionally not used for FISH in this
revision; it can be revisited when the full retry-FETCH protocol is added.
