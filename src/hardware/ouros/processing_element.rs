//! PE protocol dispatcher: one in-flight FISH per requester, a bounded
//! single-App claim/unpack transaction, and one TX skid register in Fishing.

use crate::hardware::noc::router::{RouterPortIn, RouterPortOut};
use crate::hw_module::{HwInput, HwModule};
use std::fmt;

use super::fishing::Fishing;
use super::network_interface::{
    CoreNetworkInput, CoreNetworkOutput, NetworkFlit, NetworkInterface, NetworkPayload,
};
use super::ouros_core::{OurosCore, OurosCoreInput};
use super::garbage_collector::NiGcOp;
use super::program::{App, PackedAtom as Atom, Atom as SourceAtom, FrozenApp, GlobalAddr, Program, is_whnf};

/// The source owns the App until its children are accounted for and the
/// forwarding write and durable reply are committed on the same edge.
struct Claim {
    root: usize,
    node: App,
    children: Vec<usize>,
    next: usize,
    counts: Vec<u16>,
    rc_pending: bool,
}

/// A single received App stays at the NI RX head throughout unpacking.
/// `proxies` is bounded by APP_LENGTH and doubles as a temporary root set.
/// The rewritten parent is retained for activation after the B write.
struct Install {
    dst: usize,
    src: GlobalAddr,
    node: App,
    proxies: Vec<(usize, usize)>,
    parent_pending: Option<App>,
    parent_written: Option<App>,
}

// Host-side instrumentation only. No event is consulted by the protocol.
// The CLI drains these per-edge events after a successful complete mesh tick.
fn record(trace: &mut Option<Vec<String>>, args: fmt::Arguments<'_>) {
    if let Some(events) = trace { events.push(args.to_string()); }
}

fn packet_desc(packet: &NetworkFlit) -> String {
    match &packet.load {
        NetworkPayload::Fish { origin, return_addr, age } => format!(
            "FISH origin={origin:?}:{return_addr} age={age} sender={:?} target={:?}",
            packet.source, packet.dest),
        NetworkPayload::FishFailed { return_addr } => format!(
            "FishFailed origin={:?}:{return_addr} sender={:?}", packet.dest, packet.source),
        NetworkPayload::FishSuccess { dst, src, .. } => format!(
            "FishSuccess src={:?}:{} dst={:?}:{dst}", src.pe, src.addr, packet.dest),
        NetworkPayload::App(_) => "App".into(),
    }
}

fn proxy(target: GlobalAddr) -> App {
    let mut app = App::default();
    app[0] = Atom::FetchMe(target);
    app
}

fn distinct_children(app: &App) -> Vec<usize> {
    let mut children = Vec::new();
    for atom in app {
        if let Some((addr, _, _)) = atom.ptr_parts() {
            if !children.contains(&addr) { children.push(addr); }
        }
    }
    children
}

#[derive(Default)]
pub struct ProcessingElementInput {
    pub start: bool,
    /// Non-fishing protocol stub, retained for future FETCH/PUT and App tests.
    pub network: CoreNetworkInput,
}

impl HwInput for ProcessingElementInput {}

pub struct ProcessingElement {
    pub input: ProcessingElementInput,
    pub core: OurosCore,
    pub ni: NetworkInterface,
    pub fishing: Fishing,
    claim: Option<Claim>,
    probe: Option<usize>,
    start_pending: bool,
    raw_tx_held: bool, // lock the external stream across router backpressure
    install: Option<Install>,
    fish_trace: Option<Vec<String>>,
}

impl ProcessingElement {
    pub fn new(
        coord: (u8, u8),
        program: &Program,
        detail_lv: u8,
        heap_size: usize,
        gc_at: f32,
    ) -> Self {
        if coord == (0, 0) {
            Self::new_with_role(coord, program, detail_lv, heap_size, gc_at, true)
        } else {
            // All PEs have the code ROM, but only main owns the initial graph.
            let fellow = Program { heap_img: Vec::new(), comb_img: program.comb_img.clone() };
            Self::new_with_role(coord, &fellow, detail_lv, heap_size, gc_at, false)
        }
    }

    pub fn new_with_role(
        coord: (u8, u8), program: &Program, detail_lv: u8,
        heap_size: usize, gc_at: f32, is_main: bool,
    ) -> Self {
        Self {
            input: Default::default(),
            core: OurosCore::new_with_role(program, detail_lv, heap_size, gc_at, is_main),
            ni: NetworkInterface::new(coord),
            fishing: Fishing::new(coord),
            claim: None,
            probe: None,
            start_pending: false,
            raw_tx_held: false,
            install: None,
            fish_trace: None,
        }
    }

    /// Disabled by default; enable only in a tracing/test driver.
    pub fn enable_fish_trace(&mut self) { self.fish_trace = Some(Vec::new()); }

    pub fn take_fish_trace(&mut self) -> Vec<String> {
        self.fish_trace.as_mut().map(std::mem::take).unwrap_or_default()
    }

    pub fn coordinates(&self) -> (u8, u8) { self.ni.coordinates() }

    pub fn configure_mesh(&mut self, width: usize, height: usize) {
        self.fishing.configure_mesh(width, height);
    }

    pub fn link_router(&mut self, port: RouterPortOut<NetworkPayload>) {
        self.ni.input.router = port;
    }

    /// Internal fish/control traffic takes TX priority. It is held stable by
    /// the fishing skid register while the router's input FIFO is full.
    fn selects_fish_tx(&self) -> bool {
        !self.raw_tx_held && self.fishing.pending_tx().is_some()
    }

    fn selected_tx(&self) -> (bool, NetworkFlit) {
        if self.selects_fish_tx() {
            (true, self.fishing.pending_tx().unwrap().clone())
        } else {
            (self.input.network.tx_valid, self.input.network.tx_bits.clone())
        }
    }

    /// Current combinational PE -> router signals, before the clock edge.
    pub fn router_port(&self) -> RouterPortIn<NetworkPayload> {
        let mut port = self.ni.router_port();
        let (valid, mut bits) = self.selected_tx();
        bits.source = self.coordinates();
        port.in_valid = valid;
        port.in_bits = bits;
        port
    }

    /// Non-fishing protocol-facing stream. Fish/Failed are consumed by the
    /// dispatcher, not exposed as executable Apps on this stream.
    pub fn core_network_port(&self) -> CoreNetworkOutput {
        let mut port = self.ni.core_port();
        if self.selects_fish_tx() { port.tx_ready = false; }
        if port.rx_valid && !matches!(&port.rx_bits.load, NetworkPayload::App(_)) {
            port.rx_valid = false;
        }
        port
    }
}

impl ProcessingElement {
    /// Schedule one source-side step. A is locked before checking idle;
    /// B remains available to ordinary frozen writes and GC reads.
    fn serve_fish(&mut self, origin: (u8, u8), return_addr: usize, tx_available: bool)
        -> Result<(bool, Option<(usize, App)>), String>
    {
        if let Some(claim) = &mut self.claim {
            self.core.input.ni_lock_a = true;
            self.core.input.ni_claim_active = true;
            // Read all counts before writing any: a saturated count rejects
            // the optional spark without a partially committed transfer.
            if claim.counts.len() < claim.children.len() {
                if claim.rc_pending {
                    let count = self.core.ni_rc_data();
                    let child = claim.children[claim.counts.len()];
                    record(&mut self.fish_trace, format_args!("RC_READ_RESULT addr={child} count={count}"));
                    if count == u16::MAX {
                        record(&mut self.fish_trace, format_args!("CLAIM_ABORT root={} RC saturated at {child}", claim.root));
                        self.claim = None;
                        return Ok((true, None));
                    }
                    claim.counts.push(count + 1);
                    claim.rc_pending = false;
                }
                // Pipeline successive synchronous reads where possible.
                if claim.counts.len() < claim.children.len() {
                    let child = claim.children[claim.counts.len()];
                    if !self.core.ni_write_outstanding(child) && !self.core.ni_feedback_outstanding(child) {
                        self.core.input.ni_gc_op = Some(NiGcOp::ReadRc(child));
                        claim.rc_pending = true;
                    }
                    return Ok((false, None));
                }
            }
            if claim.next < claim.children.len() {
                self.core.input.ni_gc_op = Some(NiGcOp::WriteRc {
                    addr: claim.children[claim.next], count: claim.counts[claim.next],
                });
                claim.next += 1;
                return Ok((false, None));
            }
            if !tx_available { return Ok((false, None)); }
            self.core.input.ni_forward = Some(FrozenApp {
                heap_addr: claim.root,
                load: proxy(GlobalAddr { pe: origin, addr: return_addr }),
            });
            let result = (claim.root, claim.node);
            self.claim = None;
            return Ok((true, Some(result)));
        }

        if !tx_available { return Ok((false, None)); }
        // A registered RAM response belongs to the head popped on the
        // preceding edge. On rejection, issue the next head in this cycle.
        if let Some(root) = self.probe.take() {
            self.core.input.ni_lock_a = true;
            self.core.input.ni_claim_active = true;
            let (node, working) = self.core.ni_probe_data();
            let rejection = if !self.core.spark_pool.probe_valid() { Some("stale hint") }
                else if working { Some("under evaluation") }
                else if is_whnf(&node) { Some("WHNF") }
                else if node[0] == Atom::Nop || node[0].is_fetch() { Some("empty/remote root") }
                else if node.iter().any(|a| super::program::is_new(a) || a.is_fetch()) {
                    Some("unpublished child or remote reference")
                } else { None };
            if let Some(reason) = rejection {
                record(&mut self.fish_trace, format_args!("SPARK_REJECT root={root} reason={reason}"));
            } else {
                let children = distinct_children(&node);
                record(&mut self.fish_trace, format_args!(
                    "SPARK_CLAIM root={root} origin={origin:?}:{return_addr} children={children:?} app={node:?}"));
                self.core.input.ni_clear_spark = Some(root);
                self.claim = Some(Claim {
                    root, node, children, next: 0, counts: Vec::new(), rc_pending: false,
                });
                return Ok((false, None));
            }
        }

        let Some((root, _, _)) = self.core.spark_pool.front().and_then(Atom::ptr_parts) else {
            record(&mut self.fish_trace, format_args!("NO_SPARK origin={origin:?}:{return_addr} (pool empty)"));
            return Ok((true, None));
        };
        // Idle-only, including the probe itself. Never pin a graph after
        // sweep has begun. Leave unexamined hints queued if GC is busy.
        if !self.core.ni_gc_idle() {
            record(&mut self.fish_trace, format_args!("NO_SPARK origin={origin:?}:{return_addr} (GC busy; hints retained)"));
            return Ok((true, None));
        }
        self.core.input.ni_lock_a = true;
        if !self.core.ni_idle() { return Ok((false, None)); }
        // The normal frozen-App producer CAM prevents probing a cell before
        // its write has committed. Do not occupy A while waiting for it.
        if self.core.ni_write_outstanding(root) || self.core.ni_feedback_outstanding(root) {
            self.core.input.ni_lock_a = false;
            self.core.input.ni_claim_active = false;
            return Ok((false, None));
        }
        // Drain any older immediate-reclaim/feedback events before reserving
        // the graph. Do not inhibit GC until the events have drained.
        if !self.core.ni_can_gc() || !self.core.ni_claim_ready() {
            self.core.input.ni_claim_active = false;
            return Ok((false, None));
        }
        self.core.input.ni_claim_active = true;
        self.core.input.ni_probe = Some(root);
        self.core.input.ni_pop_spark = true;
        self.probe = Some(root);
        Ok((false, None))
    }

    fn allocate_for_ni(&mut self, addr: usize, load: App, incoming: bool) {
        self.core.input.ni_lock_a = true;
        self.core.input.ni_alloc = true;
        self.core.input.ni_gc_op = Some(NiGcOp::Allocate { addr, incoming });
        self.core.input.ni_write = Some(FrozenApp { heap_addr: addr, load });
    }

    /// Allocate one proxy per distinct source address, through the sole DHeap
    /// AddrBox slot. Only after all B writes commit is the parent published.
    fn receive_success(&mut self, dst: usize, src: GlobalAddr, node: App) -> Result<bool, String> {
        if self.fishing.reservation() != Some(dst) {
            return Err("fish success does not match a pinned reservation".into());
        }
        if is_whnf(&node) || node[0].is_fetch() {
            return Err("fish success must carry fresh work".into());
        }
        if self.install.is_none() {
            record(&mut self.fish_trace, format_args!("INSTALL_BEGIN src={:?}:{} dst={dst} app={node:?}", src.pe, src.addr));
        }
        let mut install = self.install.take().unwrap_or_else(|| Install {
            dst, src, node, proxies: Vec::new(), parent_pending: None, parent_written: None,
        });
        if install.dst != dst || install.src != src || install.node != node {
            return Err("NI RX head changed during fish installation".into());
        }
        self.core.input.ni_temporary_roots.extend(install.proxies.iter().map(|&(_, local)| local));
        // Observe the preceding edge's actual B handshake. A parent may
        // wait behind local frozen writes; never launch on a mere valid.
        if install.parent_pending.is_some() && self.core.ni_b_committed() {
            install.parent_written = install.parent_pending.take();
        }
        if let Some(local) = install.parent_written {
            // Thread 0 has been reserved since launch. A launch is a local
            // start sideband, not an uncontextualized network ActiveApp.
            self.core.input.ni_lock_a = true;
            if self.core.ni_can_launch() {
                self.core.input.ni_launch = Some(FrozenApp {
                    heap_addr: dst, load: local,
                });
                return Ok(true);
            }
        } else if let Some(remote) = distinct_children(&node).into_iter()
            .find(|remote| !install.proxies.iter().any(|&(p, _)| p == *remote)) {
            self.core.input.ni_lock_a = true;
            if let Some(local) = self.core.ni_address() {
                self.allocate_for_ni(local, proxy(GlobalAddr { pe: src.pe, addr: remote }), false);
                self.core.input.ni_temporary_roots.push(local);
                install.proxies.push((remote, local));
            }
            // If no address is currently available, let DHeap A run while
            // the collector/allocator refills the slot (no grant held).
            else if self.core.ni_idle() { self.core.input.ni_lock_a = false; }
        } else {
            // The rewritten parent is a held, lowest-priority B input.
            // No A lock or address-slot grant is needed for this write.
            let local = install.parent_pending.unwrap_or_else(|| {
                let mut local = node;
                for atom in &mut local {
                    if let Some((remote, _, _)) = atom.ptr_parts() {
                        let addr = install.proxies.iter().find(|&&(p, _)| p == remote).unwrap().1;
                        *atom = Atom::Ptr(addr, false, false);
                    }
                }
                local
            });
            self.core.input.ni_write = Some(FrozenApp { heap_addr: dst, load: local });
            install.parent_pending = Some(local);
        }
        self.install = Some(install);
        Ok(false)
    }
}

impl HwModule for ProcessingElement {
    fn update_local(&mut self) -> Result<(), String> {
        self.start_pending |= self.input.start && self.core.is_main();
        let start = self.start_pending && self.probe.is_none() && self.claim.is_none()
            && self.core.ni_idle();
        if start { self.start_pending = false; }
        self.core.input = OurosCoreInput {
            start,
            reserve_thread_zero: self.fishing.waiting_for_reply(),
            ..Default::default()
        };
        // Observe the actual router -> NI RX FIFO handshake, not a repeated
        // valid level on a stalled dispatcher head.
        if self.fish_trace.is_some() && self.ni.input.router.out_valid
            && self.ni.router_port().out_ready
            && !matches!(&self.ni.input.router.out_bits.load, NetworkPayload::App(_)) {
            record(&mut self.fish_trace, format_args!("RX {}", packet_desc(&self.ni.input.router.out_bits)));
        }
        let ni_output = self.ni.core_port();
        let incoming = ni_output.rx_valid.then(|| ni_output.rx_bits.clone());
        let fish_selected = self.selects_fish_tx();
        let fish_tx_fire = fish_selected && ni_output.tx_ready;
        let tx_available = self.fishing.tx_available(fish_tx_fire);
        // Capture old-cycle TX before advance potentially replaces the skid.
        let (tx_valid, tx_bits) = self.selected_tx();
        if self.raw_tx_held && !tx_valid {
            return Err("raw NI TX dropped valid under backpressure".into());
        }
        self.raw_tx_held = !fish_selected && tx_valid && !ni_output.tx_ready;
        let mut launch = None;
        let mut claimed = None;
        let mut fish_rx = None;
        let mut rx_ready = false;
        if let Some(packet) = incoming.as_ref() {
            match &packet.load {
                NetworkPayload::Fish { origin, return_addr, .. } => {
                    if !self.core.input.start {
                        let (ready, result) = self.serve_fish(*origin, *return_addr, tx_available)?;
                        rx_ready = ready;
                        claimed = result;
                    }
                }
                NetworkPayload::FishFailed { return_addr } => {
                    if self.fishing.reservation() == Some(*return_addr) {
                        if self.core.ni_gc_idle() {
                            // Reservation is exactly one until a successful reply.
                            self.core.input.ni_gc_op = Some(NiGcOp::WriteRc { addr: *return_addr, count: 0 });
                            rx_ready = true;
                        }
                    } else { rx_ready = true; }
                }
                NetworkPayload::FishSuccess { dst, src, node } => {
                    if src.pe != packet.source { return Err("fish success source mismatch".into()); }
                    rx_ready = self.receive_success(*dst, *src, *node)?;
                }
                NetworkPayload::App(_) => { rx_ready = self.input.network.rx_ready; }
            }
            if rx_ready && !matches!(&packet.load, NetworkPayload::App(_)) {
                fish_rx = Some(packet.clone());
            }
        } else if !self.core.is_main() && self.core.ni_gc_idle() && self.fishing.can_launch(self.core.thread_zero_empty(), false, fish_tx_fire) {
            self.core.input.ni_lock_a = true;
            if let Some(addr) = self.core.ni_address() {
                self.allocate_for_ni(addr, App::default(), true);
                self.core.input.reserve_thread_zero = true;
                launch = Some(addr);
            } else if self.core.ni_idle() { self.core.input.ni_lock_a = false; }
        }
        if self.fish_trace.is_some() {
            if fish_tx_fire {
                record(&mut self.fish_trace, format_args!("TX {}", packet_desc(&tx_bits)));
            }
            if let Some(packet) = &fish_rx {
                match &packet.load {
                    NetworkPayload::FishFailed { return_addr } => {
                        let matched = self.fishing.reservation() == Some(*return_addr);
                        record(&mut self.fish_trace, format_args!("FAILURE_CONSUMED addr={return_addr} matched={matched}"));
                    }
                    NetworkPayload::FishSuccess { dst, .. } => {
                        record(&mut self.fish_trace, format_args!("SUCCESS_CONSUMED addr={dst}"));
                    }
                    _ => {}
                }
            }
        }
        self.ni.input.core = CoreNetworkInput { tx_valid, tx_bits, rx_ready };
        let before = self.fishing.stats;
        self.fishing.advance(fish_tx_fire, fish_rx, launch, claimed);
        if self.fish_trace.is_some() {
            let after = self.fishing.stats;
            let kind = if after.launched != before.launched { Some("FISH_LAUNCH") }
                else if after.forwarded != before.forwarded { Some("FISH_FORWARD") }
                else if after.failed_at_target != before.failed_at_target { Some("FISH_FAIL") }
                else if after.successes_sent != before.successes_sent { Some("MOVE_REPLY_QUEUED") }
                else { None };
            if let (Some(kind), Some(packet)) = (kind, self.fishing.pending_tx()) {
                record(&mut self.fish_trace, format_args!("{kind} {}", packet_desc(packet)));
            }
        }
        Ok(())
    }

    fn tick_children(&mut self) -> Result<(), String> {
        let offered_before = self.core.spark_pool.offered;
        let dropped_before = self.core.spark_pool.dropped;
        self.core.tick()?;
        self.ni.tick()?;
        // Inspect committed signals/counters after the edge. Never read heap
        // RAM or issue an extra hardware operation for tracing.
        if self.fish_trace.is_some() {
            let pool = &self.core.spark_pool;
            if pool.offered != offered_before {
                record(&mut self.fish_trace, format_args!("SPARK_OFFER atom={:?} queued={} pool={}",
                    pool.input.offer_bits, pool.dropped == dropped_before, pool.len()));
            }
            let input = &self.core.input;
            if let Some(root) = input.ni_probe {
                record(&mut self.fish_trace, format_args!("SPARK_PROBE root={root} (RAM read issued)"));
            }
            if let Some(op) = input.ni_gc_op {
                match op {
                    NiGcOp::ReadRc(addr) => record(&mut self.fish_trace, format_args!("RC_READ addr={addr}")),
                    NiGcOp::WriteRc { addr, count } => record(&mut self.fish_trace, format_args!("RC_WRITE addr={addr} count={count}")),
                    NiGcOp::Allocate { addr, incoming } => record(&mut self.fish_trace, format_args!("ALLOC addr={addr} incoming_rc={}", u8::from(incoming))),
                }
            }
            if let Some(app) = &input.ni_forward {
                record(&mut self.fish_trace, format_args!("MOVE_COMMIT root={} forwarding={:?}", app.heap_addr, app.load[0]));
            }
            if let Some(app) = input.ni_write.as_ref().filter(|_| self.core.ni_b_committed()) {
                if input.ni_alloc {
                    if let Some(target) = app.load[0].fetch_target() {
                        record(&mut self.fish_trace, format_args!("PROXY_INSTALL local={} target={:?}:{}", app.heap_addr, target.pe, target.addr));
                    }
                } else {
                    record(&mut self.fish_trace, format_args!("PARENT_INSTALL addr={} app={:?}", app.heap_addr, app.load));
                }
            }
            if let Some(app) = &input.ni_launch {
                record(&mut self.fish_trace, format_args!("THREAD0_LAUNCH addr={} occupied={}", app.heap_addr, !self.core.thread_zero_empty()));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod claim_timing_tests {
    use super::*;
    use super::super::program::AluOp;

    #[test]
    fn busy_gc_leaves_hint_queued_without_probe() {
        let program = Program { heap_img: vec![vec![SourceAtom::Prm(AluOp::Add, false),
            SourceAtom::Int(1), SourceAtom::Int(2)]], comb_img: vec![] };
        let mut pe = ProcessingElement::new_with_role((0, 0), &program, 0, 32, 1.0, true);
        pe.core.spark_pool.input.offer_valid = true;
        pe.core.spark_pool.input.offer_bits = Atom::Ptr(0, false, false);
        pe.core.spark_pool.tick().unwrap();
        pe.core.spark_pool.input.offer_valid = false;
        for _ in 0..64 {
            pe.tick().unwrap();
            if !pe.core.ni_gc_idle() { break; }
        }
        assert!(!pe.core.ni_gc_idle());
        pe.core.input = Default::default();
        assert_eq!(pe.serve_fish((1, 0), 9, true).unwrap(), (true, None));
        assert_eq!(pe.core.spark_pool.len(), 1);
        assert!(pe.core.input.ni_probe.is_none());
        assert!(!pe.core.input.ni_lock_a);
    }
}

#[cfg(test)]
#[test]
fn pending_fish_reply_does_not_preempt_blocked_raw_tx() {
    let program = Program { heap_img: vec![vec![SourceAtom::Int(0)]], comb_img: vec![] };
    let mut pe = ProcessingElement::new((0, 0), &program, 0, 32, 0.0);
    pe.configure_mesh(2, 1);
    let raw = NetworkPayload::App([Atom::Int(7); super::config::APP_LENGTH]);
    pe.input.network.tx_valid = true;
    pe.input.network.tx_bits = NetworkFlit { source: (0, 0), dest: (1, 0), load: raw.clone() };
    pe.link_router(RouterPortOut {
        in_ready: false,
        out_valid: true,
        out_bits: NetworkFlit { source: (1, 0), dest: (0, 0),
            load: NetworkPayload::Fish { origin: (1, 0), return_addr: 9, age: 0 } },
    });
    pe.tick().unwrap(); // blocked raw TX; FISH enters RX FIFO
    pe.ni.input.router.out_valid = false;
    pe.tick().unwrap(); // dispatcher queues FishFailed
    assert!(pe.fishing.pending_tx().is_some());
    assert_eq!(pe.router_port().in_bits.load, raw);
    pe.ni.input.router.in_ready = true;
    assert!(pe.core_network_port().tx_ready);
    pe.tick().unwrap(); // accept the raw packet, not the queued fish reply
    pe.input.network.tx_valid = false;
    assert_eq!(pe.router_port().in_bits.load, NetworkPayload::FishFailed { return_addr: 9 });
    pe.tick().unwrap();
    assert!(pe.fishing.pending_tx().is_none());
}
