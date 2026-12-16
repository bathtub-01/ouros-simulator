//! Mesh composition: each router local port connects to a PE's NI. The PE
//! dispatcher handles successful and failed random fishing. Raw App traffic
//! remains externally exposed; retry-FETCH is not implemented.

use crate::hardware::noc::network::Network;
use crate::hw_module::HwModule;

use super::network_interface::NetworkPayload;
use super::processing_element::ProcessingElement;

pub struct OurosMesh {
    pub network: Network<NetworkPayload>,
    /// Row-major order: `pes[y * width + x]` is located at `(x, y)`.
    pub pes: Vec<ProcessingElement>,
    width: usize,
    height: usize,
}

impl OurosMesh {
    /// `pes` must contain exactly one PE per router, in row-major order.
    pub fn new(width: usize, height: usize, mut pes: Vec<ProcessingElement>) -> Self {
        let network = Network::new(width, height);
        assert_eq!(pes.len(), width * height, "one PE per router is required");
        for (index, pe) in pes.iter().enumerate() {
            let coord = ((index % width) as u8, (index / width) as u8);
            assert_eq!(pe.coordinates(), coord, "PE coordinate mismatch");
        }
        for pe in &mut pes { pe.configure_mesh(width, height); }
        let mut mesh = Self {
            network,
            pes,
            width,
            height,
        };
        mesh.refresh_ni_router_outputs();
        mesh
    }

    /// Program completion is independent of idle fellows and their outstanding fish.
    pub fn done(&self) -> bool {
        self.pes.iter().any(|pe| pe.core.is_main() && pe.core.done())
    }

    fn index(&self, x: usize, y: usize) -> usize {
        assert!(x < self.width && y < self.height, "PE coordinate out of range");
        y * self.width + x
    }

    pub fn pe(&self, x: usize, y: usize) -> &ProcessingElement {
        &self.pes[self.index(x, y)]
    }

    pub fn pe_mut(&mut self, x: usize, y: usize) -> &mut ProcessingElement {
        let idx = self.index(x, y);
        &mut self.pes[idx]
    }

    fn refresh_ni_router_outputs(&mut self) {
        // Router outputs reflect *current* FIFO state. Make them visible to
        // the NI's core-side ready signal without waiting for another tick.
        for y in 0..self.height {
            for x in 0..self.width {
                let router = self.network.local_out(x, y);
                self.pes[y * self.width + x].link_router(router);
            }
        }
    }
}

impl HwModule for OurosMesh {
    fn update_local(&mut self) -> Result<(), String> {
        self.refresh_ni_router_outputs();
        // Capture the PE-to-router inputs for this same cycle. The NI's TX
        // stream is combinational; there is no extra TX FIFO or clock edge.
        for y in 0..self.height {
            for x in 0..self.width {
                self.network.input.local[y][x] =
                    self.pes[y * self.width + x].router_port();
            }
        }
        Ok(())
    }

    fn tick_children(&mut self) -> Result<(), String> {
        // Both subsystems see pre-edge snapshots: no PE observes a router
        // that has already advanced, and no router sees next-cycle NI data.
        for (i, pe) in self.pes.iter_mut().enumerate() {
            pe.tick().map_err(|err| format!("PE {i}: {err}"))?;
        }
        self.network.tick()?;
        self.refresh_ni_router_outputs();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hardware::ouros::network_interface::{NetworkFlit, NetworkPayload};
    use crate::hardware::ouros::program::{PackedAtom as Atom, Atom as SourceAtom, Program};
    use crate::hardware::ouros::config::APP_LENGTH;

    fn test_pe(x: u8, y: u8) -> ProcessingElement {
        let program = Program {
            heap_img: vec![vec![SourceAtom::Int(0)]],
            comb_img: vec![],
        };
        ProcessingElement::new((x, y), &program, 0, 64, 0.0)
    }

    #[test]
    fn sends_one_app_across_mesh_without_protocol_dispatch() {
        let mut mesh = OurosMesh::new(
            2, 2,
            vec![test_pe(0, 0), test_pe(1, 0), test_pe(0, 1), test_pe(1, 1)],
        );
        let message = NetworkFlit {
            source: (99, 99),
            dest: (1, 1),
            load: NetworkPayload::App([Atom::Int(123); APP_LENGTH]),
        };
        // Disable autonomous fishing to isolate the App transport test.
        for pe in &mut mesh.pes { pe.fishing.set_enabled(false); }
        assert!(mesh.pe(0, 0).core_network_port().tx_ready);
        mesh.pe_mut(0, 0).input.network.tx_valid = true;
        mesh.pe_mut(0, 0).input.network.tx_bits = message;
        mesh.tick().unwrap();
        mesh.pe_mut(0, 0).input.network.tx_valid = false;

        for _ in 0..64 {
            let received = mesh.pe(1, 1).core_network_port();
            if received.rx_valid {
                assert_eq!(received.rx_bits.source, (0, 0));
                assert_eq!(received.rx_bits.dest, (1, 1));
                assert_eq!(received.rx_bits.load, NetworkPayload::App([Atom::Int(123); APP_LENGTH]));
                mesh.pe_mut(1, 1).input.network.rx_ready = true;
                mesh.tick().unwrap();
                assert!(!mesh.pe(1, 1).core_network_port().rx_valid);
                return;
            }
            mesh.tick().unwrap();
        }
        panic!("App flit did not reach remote NI");
    }
}

#[cfg(test)]
mod fishing_mesh_tests {
    use super::*;
    use crate::hardware::ouros::config::FISH_RETRY_DELAY;
    use crate::hardware::ouros::program::{PackedAtom as Atom, Atom as SourceAtom, Program};

    fn pe(x: u8) -> ProcessingElement {
        let program = Program {
            heap_img: vec![vec![SourceAtom::Int(0)]],
            comb_img: vec![],
        };
        ProcessingElement::new_with_role((x, 0), &program, 0, 64, 0.0, false)
    }

    #[test]
    fn random_fish_fails_across_mesh_then_cools_down() {
        let mut mesh = OurosMesh::new(3, 1, vec![pe(0), pe(1), pe(2)]);
        // Only node 0 generates fish, but every PE responds and can forward.
        mesh.pe_mut(1, 0).fishing.set_enabled(false);
        mesh.pe_mut(2, 0).fishing.set_enabled(false);

        for _ in 0..512 {
            mesh.tick().unwrap();
            if mesh.pe(0, 0).fishing.stats.failures_received > 0 { break; }
        }
        assert_eq!(mesh.pe(0, 0).fishing.stats.launched, 1);
        assert_eq!(mesh.pe(0, 0).fishing.stats.failures_received, 1);
        assert!(!mesh.pe(0, 0).fishing.waiting_for_reply());
        let forwards = mesh.pe(1, 0).fishing.stats.forwarded
            + mesh.pe(2, 0).fishing.stats.forwarded;
        let failed = mesh.pe(1, 0).fishing.stats.failed_at_target
            + mesh.pe(2, 0).fishing.stats.failed_at_target;
        assert!(forwards > 0);
        assert_eq!(failed, 1);

        for _ in 0..FISH_RETRY_DELAY {
            mesh.tick().unwrap();
            assert_eq!(mesh.pe(0, 0).fishing.stats.launched, 1);
        }
        mesh.tick().unwrap();
        assert_eq!(mesh.pe(0, 0).fishing.stats.launched, 2);
    }

    #[test]
    fn two_pe_mesh_responds_without_forwarding() {
        let mut mesh = OurosMesh::new(2, 1, vec![pe(0), pe(1)]);
        mesh.pe_mut(1, 0).fishing.set_enabled(false);
        for _ in 0..256 {
            mesh.tick().unwrap();
            if mesh.pe(0, 0).fishing.stats.failures_received != 0 { break; }
        }
        assert_eq!(mesh.pe(0, 0).fishing.stats.failures_received, 1);
        assert_eq!(mesh.pe(1, 0).fishing.stats.forwarded, 0);
        assert_eq!(mesh.pe(1, 0).fishing.stats.failed_at_target, 1);
    }
}

#[cfg(test)]
mod successful_fishing_tests {
    use super::*;
    use crate::hardware::ouros::program::{AluOp, PackedAtom as Atom, Atom as SourceAtom, Program, GlobalAddr};

    fn setup(spark: Vec<Atom>) -> OurosMesh {
        let donor_program = Program {
            heap_img: vec![vec![SourceAtom::Int(0)], spark.into_iter().map(Atom::decode).collect(), vec![SourceAtom::Int(9)]],
            comb_img: vec![],
        };
        let receiver_program = Program { heap_img: vec![vec![SourceAtom::Int(0)]], comb_img: vec![] };
        let mut donor = ProcessingElement::new((0, 0), &donor_program, 0, 64, 0.0);
        donor.fishing.set_enabled(false);
        // A stale head followed by a real spark, as after GC/reuse.
        donor.core.spark_pool.input.offer_valid = true;
        donor.core.spark_pool.input.offer_bits = Atom::Ptr(0, false, false);
        donor.core.spark_pool.tick().unwrap();
        donor.core.spark_pool.input.offer_bits = Atom::Ptr(1, false, false);
        donor.core.spark_pool.tick().unwrap();
        donor.core.spark_pool.input.offer_valid = false;
        let receiver = ProcessingElement::new((1, 0), &receiver_program, 0, 64, 0.0);
        OurosMesh::new(2, 1, vec![donor, receiver])
    }

    fn transfer(mesh: &mut OurosMesh) -> usize {
        for _ in 0..512 {
            mesh.tick().unwrap();
            if mesh.pe(1, 0).fishing.stats.successes_received == 1 {
                assert_eq!(mesh.pe(0, 0).fishing.stats.successes_sent, 1);
                assert_eq!(mesh.pe(0, 0).core.spark_pool.len(), 0);
                assert!(!mesh.pe(0, 0).core.spark_pool.still_spark(1));
                assert!(!mesh.pe(1, 0).core.thread_zero_empty());
                assert!(!mesh.pe(1, 0).fishing.waiting_for_reply());
                let Some(GlobalAddr { pe, addr }) = mesh.pe(0, 0).core.dheap.heap_mem.ram[1][0].fetch_target() else {
                    panic!("source did not become a forwarding proxy");
                };
                assert_eq!(pe, (1, 0));
                assert_eq!(mesh.pe(1, 0).core.remote_count(addr), 1);
                mesh.pe_mut(1, 0).fishing.set_enabled(false);
                return addr;
            }
        }
        panic!("no fish success");
    }

    #[test]
    fn cached_and_uncached_fishing_match_every_event() {
        use crate::hardware::common::comb_cache::without_cache;
        let spark = vec![Atom::Prm(AluOp::Add, false),
            Atom::Ptr(2, false, false), Atom::Ptr(2, false, false)];
        let mut cached = setup(spark.clone());
        let mut reference = setup(spark);
        for pe in &mut cached.pes { pe.enable_fish_trace(); }
        for pe in &mut reference.pes { pe.enable_fish_trace(); }
        let mut saw_proxy = false;
        for cycle in 0..512 {
            cached.tick().unwrap();
            without_cache(|| reference.tick()).unwrap();
            for (a, b) in cached.pes.iter_mut().zip(reference.pes.iter_mut()) {
                let events = a.take_fish_trace();
                saw_proxy |= events.iter().any(|event| event.starts_with("PROXY_INSTALL"));
                assert_eq!(events, b.take_fish_trace(), "trace at cycle {cycle}");
                assert_eq!(a.core.dheap.heap_mem.ram, b.core.dheap.heap_mem.ram, "heap at cycle {cycle}");
                assert_eq!(a.fishing.reservation(), b.fishing.reservation());
                assert_eq!(a.core.thread_zero_empty(), b.core.thread_zero_empty());
                assert_eq!(a.fishing.stats.successes_received, b.fishing.stats.successes_received);
            }
            if cached.pe(1, 0).fishing.stats.successes_received == 1 {
                assert!(saw_proxy);
                return;
            }
        }
        panic!("no fish success");
    }

    #[test]
    fn tracing_observes_success_without_changing_transfer_timing() {
        let spark = vec![Atom::Prm(AluOp::Add, false),
            Atom::Ptr(2, false, false), Atom::Ptr(2, false, false)];
        let mut normal = setup(spark.clone());
        let mut traced = setup(spark);
        for pe in &mut traced.pes { pe.enable_fish_trace(); }
        for _ in 0..512 {
            normal.tick().unwrap();
            traced.tick().unwrap();
            for (a, b) in normal.pes.iter().zip(&traced.pes) {
                assert_eq!(a.fishing.stats.successes_received, b.fishing.stats.successes_received);
                assert_eq!(a.fishing.stats.successes_sent, b.fishing.stats.successes_sent);
                assert_eq!(a.fishing.reservation(), b.fishing.reservation());
                assert_eq!(a.core.spark_pool.len(), b.core.spark_pool.len());
                assert_eq!(a.core.thread_zero_empty(), b.core.thread_zero_empty());
            }
            if traced.pe(1, 0).fishing.stats.successes_received == 1 {
                let donor = traced.pe_mut(0, 0).take_fish_trace();
                let fellow = traced.pe_mut(1, 0).take_fish_trace();
                for prefix in ["SPARK_PROBE", "SPARK_REJECT", "SPARK_CLAIM", "RC_READ ",
                    "RC_READ_RESULT", "RC_WRITE", "MOVE_COMMIT", "TX FishSuccess"] {
                    assert!(donor.iter().any(|e| e.starts_with(prefix)), "missing {prefix}");
                }
                for prefix in ["FISH_LAUNCH", "TX FISH", "RX FishSuccess", "INSTALL_BEGIN",
                    "PROXY_INSTALL", "PARENT_INSTALL", "THREAD0_LAUNCH"] {
                    assert!(fellow.iter().any(|e| e.starts_with(prefix)), "missing {prefix}");
                }
                assert!(traced.pe_mut(1, 0).take_fish_trace().is_empty());
                assert!(normal.pe_mut(1, 0).take_fish_trace().is_empty());
                return;
            }
        }
        panic!("no fish success");
    }

    #[test]
    fn stolen_closed_redex_runs_to_whnf_on_thread_zero() {
        let mut mesh = setup(vec![Atom::Prm(AluOp::Add, false), Atom::Int(20), Atom::Int(22)]);
        let dst = transfer(&mut mesh);
        for _ in 0..128 {
            mesh.tick().unwrap();
            if mesh.pe(1, 0).core.thread_zero_empty() {
                assert_eq!(mesh.pe(1, 0).core.dheap.heap_mem.ram[dst][0], Atom::Int(42));
                assert!(!mesh.pe(1, 0).core.done(), "fellows never signal main completion");
                return;
            }
        }
        panic!("stolen redex did not finish");
    }

    #[test]
    fn repeated_child_uses_one_proxy_and_one_incoming_reference() {
        let mut mesh = setup(vec![Atom::Prm(AluOp::Add, false),
            Atom::Ptr(2, true, false), Atom::Ptr(2, false, false)]);
        let dst = transfer(&mut mesh);
        let node = mesh.pe(1, 0).core.dheap.heap_mem.ram[dst];
        let Some((local, false, false)) = node[1].ptr_parts() else { panic!("not a shared local pointer") };
        assert_eq!(node[2], node[1]);
        assert_eq!(mesh.pe(1, 0).core.dheap.heap_mem.ram[local][0],
            Atom::FetchMe(GlobalAddr { pe: (0, 0), addr: 2 }));
        assert_eq!(mesh.pe(0, 0).core.remote_count(2), 1);
        // No FETCH yet: a demanding stolen redex parks, rather than trying
        // to reduce a remote address as a local App.
        for _ in 0..32 { mesh.tick().unwrap(); }
        assert!(!mesh.pe(1, 0).core.thread_zero_empty());
    }
}

#[cfg(test)]
#[test]
fn only_main_kicks_and_terminates_both_collectors_supply_addresses() {
    use super::program::{PackedAtom as Atom, Atom as SourceAtom, Program};
    let program = Program { heap_img: vec![vec![SourceAtom::Int(42)]], comb_img: vec![] };
    let mut mesh = OurosMesh::new(2, 1, vec![
        ProcessingElement::new((0, 0), &program, 0, 64, 0.0),
        ProcessingElement::new((1, 0), &program, 0, 64, 0.0),
    ]);
    for pe in &mut mesh.pes { pe.fishing.set_enabled(false); }
    assert!(!mesh.done());
    for _ in 0..32 { mesh.tick().unwrap(); }
    assert!(mesh.pe(0, 0).core.ni_address().is_some());
    assert!(mesh.pe(1, 0).core.ni_address().is_some());
    assert_eq!(mesh.pe(1, 0).core.dheap.heap_mem.ram[0][0], Atom::Nop);
    // Even a broadcast start cannot make the fellow execute address zero.
    for pe in &mut mesh.pes { pe.input.start = true; }
    mesh.tick().unwrap();
    for pe in &mut mesh.pes { pe.input.start = false; }
    for _ in 0..64 {
        if mesh.done() { break; }
        mesh.tick().unwrap();
    }
    assert!(mesh.done());
    assert!(!mesh.pe(1, 0).core.done());
    assert!(mesh.pe(1, 0).core.thread_zero_empty());
}
