// Top level module of the Ouros core.

use std::cmp::max;

use crate::hardware::common::fifo::FIFOStat;
use crate::hardware::common::memory::DualPortMemStat;
use crate::hardware::common::{Fifo, Ring};
use crate::hardware::common::comb_cache::enabled as fast_comb;
use crate::hw_module::{HwInput, HwModule};

use super::addr_box::AddrBox;
use super::alu::{Alu, AluStat};
use super::config::*;
use super::deref_heap_new::{DrfHeap, DrfHeapStat};
use super::garbage_collector::{GbgCollector, GbgCollectorStat, NiGcOp};
use super::program::*;
use super::program::{PackedAtom as Atom, Atom as SourceAtom};
use super::reducer::{Reducer, ReducerStat};
use super::spark_pool::SparkPool;

#[derive(Clone, Copy)]
enum DESTs {
    ToDHeap,
    ToALU,
    ToReducer,
}

// fn is_lit_seq(app: &App) -> bool {
//     match app[0] {
//         Atom::Seq(true) => is_lit_atom(&app[2]),
//         _ => false,
//     }
// }

fn get_dests(app: &App) -> DESTs {
    if is_prm(&app[0]) && is_int(&app[1]) && is_int(&app[2]) {
        DESTs::ToALU
    } else if (is_comb(&app[0]) || is_con(&app[0])) && !is_whnf(app) {
        DESTs::ToReducer
    } else {
        // NOTE [Seq, 1, x] also goes to DHeap...
        DESTs::ToDHeap
    }
}

#[derive(Default)]
pub struct OurosCoreInput {
    pub start: bool,
    pub ni_lock_a: bool,
    pub ni_probe: Option<usize>,
    pub ni_alloc: bool,
    pub ni_gc_op: Option<NiGcOp>,
    pub ni_claim_active: bool,
    pub ni_temporary_roots: Vec<usize>,
    pub ni_write: Option<FrozenApp>,
    pub ni_forward: Option<FrozenApp>,
    pub ni_launch: Option<FrozenApp>,
    pub reserve_thread_zero: bool,
    pub ni_pop_spark: bool,
    pub ni_clear_spark: Option<usize>,
}

impl HwInput for OurosCoreInput {}

// #[derive(Default)]
pub struct OurosCoreStat<'a> {
    pub dheap_stat: &'a DrfHeapStat,
    pub reducer_stat: &'a ReducerStat,
    pub alu_stat: &'a AluStat,
    pub fifos_stat: [&'a FIFOStat; 13],
    pub mem_stat: &'a DualPortMemStat,
    pub gc_stat: &'a GbgCollectorStat,
    pub peak_workset_size: usize,
}

pub struct OurosCore {
    pub heap_size: usize,
    is_main: bool,
    cycle_ctr: u32,
    peak_workset_size: usize,
    workset_scratch: WorksetScratch,
    free_from: usize,
    // Registered receipt of the previous edge's NI B handshake.
    ni_b_committed: bool,
    pub input: OurosCoreInput,
    pub dheap: DrfHeap,
    gc: GbgCollector,
    abox: AddrBox,
    reducer: Reducer,
    alu: Alu,
    pub spark_pool: SparkPool<SPARK_POOL_SIZE>,

    buffers_dealloc: Fifo<usize, 2, false>,
    buffers_free_addr: Fifo<usize, 2, false>,
    buffers_feedback: Fifo<usize, 2, false>,

    buffers_dheap_a_0: Fifo<ActiveApp, BUFFER_SIZE, false>,
    buffers_dheap_a_1: Fifo<ActiveApp, BUFFER_SIZE, false>,
    buffers_dheap_a_2: Fifo<ActiveApp, BUFFER_SIZE, false>,
    buffers_dheap_a_3: Fifo<ActiveApp, BUFFER_SIZE, false>,

    buffers_dheap_b_0: Fifo<FrozenApp, BUFFER_SIZE, false>,
    buffers_dheap_b_1: Fifo<FrozenApp, BUFFER_SIZE, false>,

    rings_dheap_b_0: Ring<usize, BUFFER_SIZE>,
    rings_dheap_b_1: Ring<usize, BUFFER_SIZE>,

    buffers_reducer_0: Fifo<ActiveApp, BUFFER_SIZE, false>,
    buffers_reducer_1: Fifo<ActiveApp, BUFFER_SIZE, false>,
    buffers_reducer_2: Fifo<ActiveApp, BUFFER_SIZE, false>,
    buffers_reducer_3: Fifo<ActiveApp, BUFFER_SIZE, false>,

    buffers_alu_0: Fifo<ActiveApp, BUFFER_SIZE, false>,
    buffers_alu_1: Fifo<ActiveApp, BUFFER_SIZE, false>,
    buffers_alu_2: Fifo<ActiveApp, BUFFER_SIZE, false>,
}

impl OurosCore {
    pub fn new(prog: &Program, detail_lv: u8, heap_size: usize, gc_at: f32) -> Self {
        Self::new_with_role(prog, detail_lv, heap_size, gc_at, true)
    }

    /// All PEs initialize their collector and allocator; only main starts main.
    /// The caller supplies the local heap image (normally empty on fellows).
    pub fn new_with_role(prog: &Program, detail_lv: u8, heap_size: usize, gc_at: f32, is_main: bool) -> Self {
        let buffer_usage: bool = detail_lv >= DLV_BUFFER_USAGE;
        Self {
            heap_size,
            is_main,
            cycle_ctr: 0,
            peak_workset_size: 0,
            workset_scratch: WorksetScratch::new(heap_size),
            free_from: prog.heap_img.len(),
            ni_b_committed: false,
            input: Default::default(),
            dheap: DrfHeap::new(heap_size)
                .role(is_main)
                .program(&prog.heap_img)
                .detail(detail_lv),
            gc: GbgCollector::new(heap_size, prog.heap_img.len(), gc_at)
                .init_freelist()
                .detail(detail_lv),
            abox: AddrBox::new(),
            reducer: Reducer::new(PROG_SIZE)
                .program(&prog.comb_img)
                .detail(detail_lv),
            alu: Alu::new().detail(detail_lv),
            spark_pool: SparkPool::new(heap_size),

            buffers_dealloc: Fifo::new(),
            buffers_free_addr: Fifo::new(),
            buffers_feedback: Fifo::new(),

            buffers_dheap_a_0: Fifo::new().record_stat(buffer_usage),
            buffers_dheap_a_1: Fifo::new().record_stat(buffer_usage),
            buffers_dheap_a_2: Fifo::new().record_stat(buffer_usage),
            buffers_dheap_a_3: Fifo::new().record_stat(buffer_usage),

            buffers_dheap_b_0: Fifo::new().record_stat(buffer_usage),
            buffers_dheap_b_1: Fifo::new().record_stat(buffer_usage),

            rings_dheap_b_0: Ring::new(),
            rings_dheap_b_1: Ring::new(),

            buffers_reducer_0: Fifo::new().record_stat(buffer_usage),
            buffers_reducer_1: Fifo::new().record_stat(buffer_usage),
            buffers_reducer_2: Fifo::new().record_stat(buffer_usage),
            buffers_reducer_3: Fifo::new().record_stat(buffer_usage),

            buffers_alu_0: Fifo::new().record_stat(buffer_usage),
            buffers_alu_1: Fifo::new().record_stat(buffer_usage),
            buffers_alu_2: Fifo::new().record_stat(buffer_usage),
        }
    }

    /// Candidate-only check for future work stealing. It is intentionally
    /// *not* an atomic claim; migrating requires GC and ownership barriers.
    #[cfg(test)]
    pub fn spark_front_stealable(&self) -> bool {
        match self.spark_pool.front_candidate() {
            Some(addr) => self.dheap.spark_target_eligible(addr),
            None => false,
        }
    }

    /// Candidate-only test: skip invalid hints in the FIFO. Does not claim
    /// or protect an App; success will need GC barriers and ownership transfer.
    #[cfg(test)]
    pub fn has_stealable_spark_candidate(&self) -> bool {
        (0..self.spark_pool.len()).any(|i| self.spark_pool.candidate_at(i)
            .is_some_and(|addr| self.dheap.spark_target_eligible(addr)))
    }

    pub fn is_main(&self) -> bool { self.is_main }

    /// NI may take A only after the current multi-cycle operation drains.
    pub fn ni_idle(&self) -> bool { self.dheap.ni_idle() }
    pub fn ni_can_launch(&self) -> bool { self.dheap.ni_can_launch() }
    pub fn ni_can_gc(&self) -> bool { !self.buffers_feedback.out_valid() }
    pub fn ni_gc_idle(&self) -> bool { self.gc.is_idle() }
    pub fn ni_rc_data(&self) -> u16 { self.gc.rc_read_data() }
    pub fn ni_probe_data(&self) -> (App, bool) { self.dheap.ni_probe_data() }
    #[cfg(test)]
    pub fn remote_count(&self, addr: usize) -> u16 { self.gc.remote_count(addr) }
    pub fn ni_claim_ready(&self) -> bool {
        !self.buffers_dealloc.out_valid() && !self.dheap.dealloc_valid()
    }

    // Atomic allocation needs both a B write and the A/AddrBox grant.
    // Parent publication uses the independent B handshake instead.
    pub fn ni_can_write(&self) -> bool {
        self.ni_idle() && !self.buffers_dheap_b_0.out_valid()
            && !self.buffers_dheap_b_1.out_valid()
    }

    pub fn ni_b_committed(&self) -> bool { self.ni_b_committed }

    pub fn ni_address(&self) -> Option<usize> {
        let idx = CONSUMERS - 1;
        if self.ni_idle() && self.ni_can_gc() && self.ni_can_write()
            && self.abox.consume_addr_valid()[idx] {
            Some(self.abox.consume_addr_bits()[idx])
        } else { None }
    }

    pub fn ni_write_outstanding(&self, addr: usize) -> bool {
        self.reducer.found_at(addr, self.abox.consume_addr_bits()[0])
            // Use the existing registered address CAMs, not the FIFO
            // payload storage. Unlike the local dereference CAM, do not
            // mask a same-cycle B dequeue: wait for its write to commit.
            || self.rings_dheap_b_0.reg_bank.iter().any(|&(valid, a)| valid && a == addr)
            || self.rings_dheap_b_1.reg_bank.iter().any(|&(valid, a)| valid && a == addr)
    }

    /// Allocation metadata must have reached GC before publishing a remote
    /// root. These are bounded register banks (AddrBox and feedback FIFO).
    pub fn ni_feedback_outstanding(&self, addr: usize) -> bool {
        self.abox.feedback_pending_at(addr)
            || self.buffers_feedback.queue.iter().any(|&a| a == addr)
    }

    pub fn thread_zero_empty(&self) -> bool {
        self.dheap.thread_zero_empty()
    }

    pub fn done(&self) -> bool {
        self.dheap.done()
    }

    pub fn get_stat(&self) -> OurosCoreStat {
        OurosCoreStat {
            dheap_stat: self.dheap.get_stat(),
            reducer_stat: self.reducer.get_stat(),
            alu_stat: self.alu.get_stat(),
            fifos_stat: [
                self.buffers_alu_0.get_stat(),
                self.buffers_alu_1.get_stat(),
                self.buffers_alu_2.get_stat(),
                self.buffers_dheap_a_0.get_stat(),
                self.buffers_dheap_a_1.get_stat(),
                self.buffers_dheap_a_2.get_stat(),
                self.buffers_dheap_a_3.get_stat(),
                self.buffers_dheap_b_0.get_stat(),
                self.buffers_dheap_b_1.get_stat(),
                self.buffers_reducer_0.get_stat(),
                self.buffers_reducer_1.get_stat(),
                self.buffers_reducer_2.get_stat(),
                self.buffers_reducer_3.get_stat(),
            ],
            mem_stat: self.dheap.get_mem_stat(),
            gc_stat: self.gc.get_stat(),
            peak_workset_size: self.peak_workset_size,
        }
    }
}

/// A priority mux has no clocked state. Select directly from the FIFO heads,
/// rather than copying every head into a separate simulated arbiter input bank.
/// Ready is sampled anew at its original wiring point on BOTH passes. Heads
/// and selected payload cannot change until the FIFO clocks.
#[inline]
fn wire_priority<T: Clone + Default, const N: usize, const A: usize, const P: bool>(
    mut buffers: [&mut Fifo<T, N, P>; A],
    ready: bool,
    first_pass: bool,
    select: &mut Option<usize>,
    sink: &mut T,
) -> bool {
    if first_pass || !fast_comb() {
        *select = buffers.iter().position(|b| b.out_valid());
        if let Some(i) = *select {
            *sink = buffers[i].dout().expect("selected FIFO head").clone();
        }
    }
    for (i, b) in buffers.iter_mut().enumerate() {
        b.input.out_ready = ready && *select == Some(i);
    }
    select.is_some()
}

impl HwModule for OurosCore {
    fn update_local(&mut self) -> Result<(), String> {
        let _span = tracy_client::span!("ouros: update_local");
        /*
        NOTE: there is an assignment ring in the circuit, the order of
        assigning inputs matters and might be buggy here.
        Keep this in mind if anything strange occurs in the future..
         */
        // The state-only decode caches can survive both wiring passes and
        // child next-state calculation. They expire before child clocks.
        self.dheap.begin_comb();
        self.reducer.begin_comb();
        // set default inputs (for conditionally linked ports)
        self.buffers_dheap_a_0.input.default_input();
        self.buffers_dheap_a_1.input.default_input();
        self.buffers_dheap_a_2.input.default_input();
        self.buffers_dheap_a_3.input.default_input();
        self.buffers_reducer_0.input.default_input();
        self.buffers_reducer_1.input.default_input();
        self.buffers_reducer_2.input.default_input();
        self.buffers_reducer_3.input.default_input();
        self.buffers_alu_0.input.default_input();
        self.buffers_alu_1.input.default_input();
        self.buffers_alu_2.input.default_input();

        // connect start signal
        self.dheap.input.start = self.input.start;
        // Queued sparks are disposable hints, not GC roots. No GC lock is
        // needed on DHeap A or the FIFO. The collector only invalidates
        // flags for addresses it actually reclaims this cycle.
        self.spark_pool.input.pop_ready = self.input.ni_pop_spark;
        self.spark_pool.input.claim_clear = self.input.ni_clear_spark;
        self.dheap.input.ni_lock_a = self.input.ni_lock_a;
        self.dheap.input.ni_probe = self.input.ni_probe;
        self.spark_pool.input.probe_addr = self.input.ni_probe;
        self.dheap.input.ni_owns_addr = self.input.ni_alloc;
        self.dheap.input.ni_forward = self.input.ni_forward.clone();
        self.dheap.input.ni_launch = self.input.ni_launch.clone();
        self.dheap.input.reserve_thread_zero = self.input.reserve_thread_zero;
        self.dheap.input.remote_target_shared = self.dheap.remote_target_shared();
        self.gc.input.ni_op = self.input.ni_gc_op;
        self.dheap.input.ni_pin_write = match self.input.ni_gc_op {
            Some(NiGcOp::Allocate { addr, incoming: true }) => Some((addr, true)),
            Some(NiGcOp::WriteRc { addr, count }) => Some((addr, count != 0)),
            _ => None,
        };
        self.gc.input.claim_active = self.input.ni_claim_active;
        self.gc.input.temporary_roots = self.input.ni_temporary_roots.clone();
        if self.input.ni_alloc && (!self.input.ni_lock_a || !self.ni_idle() || !self.ni_can_gc()) {
            return Err("NI allocation without idle A and GC grant".into());
        }
        // NI writes are the lowest-priority third B input. Only allocation
        // is an atomic transaction requiring a pre-existing B/A/GC grant;
        // a parent write holds valid until the independent B port accepts.
        if self.input.ni_alloc && (self.input.ni_write.is_none() || !self.ni_can_write()) {
            return Err("NI allocation without B grant".into());
        }
        // These signals depend ONLY on current registers, stack tops and
        // synchronous RAM output registers, plus NI ownership/pin inputs
        // assigned above. None depends on signals assigned in the two
        // passes below. Capture once; this is a host local, not a new flop.
        let dheap_main = self.dheap.out_main_bits()?;
        let dheap_dest = self.dheap.out_main_valid().then(|| get_dests(&dheap_main.load));
        let dheap_big = self.dheap.out_big_drg_bits()?;
        let dheap_split = self.dheap.need_split();
        let dheap_dealloc = (self.dheap.dealloc_valid(), self.dheap.dealloc_bits());
        let dheap_free_req = self.dheap.free_addr_req();
        let dheap_free_feedback = self.dheap.free_addr_feedback();
        let dheap_heap_read_valid = self.dheap.heap_read_valid();
        let free_addr_bits = self.abox.consume_addr_bits();
        let free_addr_valid = self.abox.consume_addr_valid();

        // this 'kind of' fixes the ring problem
        let mut dheap_a_select = None;
        let mut dheap_b_select = None;
        let mut reducer_select = None;
        let mut alu_select = None;
        let mut spine_dest = None;
        let mut alu_to_dheap = false;
        for pass in 0..2 {
            let refresh_payload = pass == 0 || !fast_comb();
            // Do NOT cache the entire wiring pass: ready, free-address,
            // port A/B, found, etc. may change during a pass.
            // gc control signals
            self.buffers_dealloc.input.din = dheap_dealloc.1;
            self.buffers_dealloc.input.in_valid = dheap_dealloc.0;
            self.buffers_free_addr.input.din = self.gc.addr_out_bits();
            self.buffers_free_addr.input.in_valid = self.gc.addr_out_valid();
            self.buffers_feedback.input.din = self.abox.feedback_bits();
            self.buffers_feedback.input.in_valid = self.abox.feedback_valid();

            self.gc.input.deallocate_bits = *self.buffers_dealloc.dout().unwrap_or(&0);
            self.gc.input.deallocate_valid = self.buffers_dealloc.out_valid();
            self.gc.input.addr_out_ready = self.buffers_free_addr.in_ready();

            self.gc.input.feedback_bits = *self.buffers_feedback.dout().unwrap_or(&0);
            self.gc.input.feedback_valid = self.buffers_feedback.out_valid();

            self.abox.input.free_addr_bits = *self.buffers_free_addr.dout().unwrap_or(&0);
            self.abox.input.free_addr_valid = self.buffers_free_addr.out_valid();
            self.abox.input.addr_consume[CONSUMERS - 1] = self.input.ni_alloc || dheap_free_req;
            self.abox.input.addr_consume[0..CONSUMERS - 1]
                .copy_from_slice(&self.reducer.consume_demands());
            self.abox.input.dheap_feedback_valid = dheap_split;
            self.abox.input.dheap_feedback_bits = dheap_free_feedback;
            self.dheap.input.free_addr = free_addr_bits[CONSUMERS - 1];
            self.dheap.input.free_addr_valid = free_addr_valid[CONSUMERS - 1];
            self.reducer
                .input
                .free_addrs
                .copy_from_slice(&free_addr_bits[0..CONSUMERS - 1]);
            self.reducer
                .input
                .free_addrs_valid
                .copy_from_slice(&free_addr_valid[0..CONSUMERS - 1]);

            self.buffers_dealloc.input.out_ready = self.gc.deallocate_ready();
            self.buffers_free_addr.input.out_ready = self.abox.addr_request();
            self.buffers_feedback.input.out_ready = self.gc.feedback_ready();

            self.gc.input.heap_read_valid = dheap_heap_read_valid;
            if (pass == 0 && dheap_heap_read_valid) || !fast_comb() {
                self.gc.input.heap_read_bits = *self.dheap.heap_read_bits();
            }
            self.dheap.input.read_heap_req_valid = self.gc.read_heap_req_valid();
            self.dheap.input.read_heap_req_addr = self.gc.read_heap_req_addr();

            self.gc.input.monitor_valid = self.reducer.spine_valid();
            // Spine bits depend on current Reducer registers and the free
            // address bits just assigned, NOT on ready or its next input.
            // GC and the output FIFO consume spine bits only when valid.
            // Keep the old unconditional evaluation in the test reference.
            if refresh_payload && (self.gc.input.monitor_valid || !fast_comb()) {
                let spine = self.reducer.spine_bits();
                spine_dest = self.gc.input.monitor_valid.then(|| get_dests(&spine.load));
                self.gc.input.monitor_bits = spine;
            }
            self.gc.input.monitor_big_drf_valid = dheap_split;
            self.gc.input.monitor_big_drf_stk = dheap_main.stack_idx as usize;
            self.gc.input.monitor_big_drf_bits = dheap_main.load[0];
            self.gc.input.monitor_unset_valid = self.dheap.port_a_fire();
            self.gc.input.monitor_unset = self.dheap.input.port_a_bits.stack_idx as usize;

            // Spark insertion is driven by the normal DHeap A handshake.
            // Invalid/non-pointer offers and full FIFO offers are lossy.
            self.spark_pool.input.offer_valid = self.dheap.spark_valid();
            self.spark_pool.input.offer_bits = self.dheap.spark_bits();

            // Preserve the original ordering: compute all four ready signals
            // before assigning any of the new consumer input payloads.
            let a_ready = self.dheap.port_a_ready();
            let b_ready = self.dheap.port_b_ready();
            let reducer_ready = self.reducer.in_ready();
            let alu_ready = self.alu.input_ready();

            self.dheap.input.port_a_valid = wire_priority(
                [&mut self.buffers_dheap_a_0, &mut self.buffers_dheap_a_1,
                 &mut self.buffers_dheap_a_2, &mut self.buffers_dheap_a_3],
                a_ready, pass == 0, &mut dheap_a_select,
                &mut self.dheap.input.port_a_bits,
            );
            self.dheap.input.port_b_valid = wire_priority(
                [&mut self.buffers_dheap_b_0, &mut self.buffers_dheap_b_1],
                b_ready, pass == 0, &mut dheap_b_select,
                &mut self.dheap.input.port_b_bits,
            );
            let ni_b_selected = dheap_b_select.is_none() && self.input.ni_write.is_some();
            self.dheap.input.ni_install_b = ni_b_selected && self.input.ni_alloc;
            if ni_b_selected {
                self.dheap.input.port_b_valid = true;
                if pass == 0 || !fast_comb() {
                    self.dheap.input.port_b_bits = self.input.ni_write.as_ref().unwrap().clone();
                }
            }
            self.reducer.input.in_valid = wire_priority(
                [&mut self.buffers_reducer_0, &mut self.buffers_reducer_1,
                 &mut self.buffers_reducer_2, &mut self.buffers_reducer_3],
                reducer_ready, pass == 0, &mut reducer_select, &mut self.reducer.input.in_app,
            );
            self.alu.input.input_valid = wire_priority(
                [&mut self.buffers_alu_0, &mut self.buffers_alu_1, &mut self.buffers_alu_2],
                alu_ready, pass == 0, &mut alu_select, &mut self.alu.input.input_bits,
            );

            if let Some(dest) = dheap_dest {
                match dest {
                    DESTs::ToDHeap => {
                        self.buffers_dheap_a_0.input.in_valid = true;
                        if refresh_payload { self.buffers_dheap_a_0.input.din = dheap_main.clone(); }
                        self.dheap.input.out_main_ready = self.buffers_dheap_a_0.in_ready();
                    }
                    DESTs::ToALU => {
                        self.buffers_alu_1.input.in_valid = true;
                        if refresh_payload { self.buffers_alu_1.input.din = dheap_main.clone(); }
                        self.dheap.input.out_main_ready = self.buffers_alu_1.in_ready();
                    }
                    DESTs::ToReducer => {
                        self.buffers_reducer_1.input.in_valid = true;
                        if refresh_payload { self.buffers_reducer_1.input.din = dheap_main.clone(); }
                        self.dheap.input.out_main_ready = self.buffers_reducer_1.in_ready();
                    }
                }
            }

            if self.dheap.out_sub_valid() {
                let sub_out = self.dheap.out_sub_bits();
                match get_dests(&sub_out.load) {
                    DESTs::ToDHeap => {
                        self.buffers_dheap_a_3.input.in_valid = true;
                        self.buffers_dheap_a_3.input.din = sub_out;
                        self.dheap.input.out_sub_ready = self.buffers_dheap_a_3.in_ready();
                    }
                    DESTs::ToALU => {
                        self.buffers_alu_2.input.in_valid = true;
                        self.buffers_alu_2.input.din = sub_out;
                        self.dheap.input.out_sub_ready = self.buffers_alu_2.in_ready();
                    }
                    DESTs::ToReducer => {
                        self.buffers_reducer_3.input.in_valid = true;
                        self.buffers_reducer_3.input.din = sub_out;
                        self.dheap.input.out_sub_ready = self.buffers_reducer_3.in_ready();
                    }
                }
            }

            self.reducer.input.app_ready = self.buffers_dheap_b_0.in_ready();
            self.buffers_dheap_b_0.input.in_valid = self.reducer.app_valid();
            if refresh_payload && (self.buffers_dheap_b_0.input.in_valid || !fast_comb()) {
                self.buffers_dheap_b_0.input.din = self.reducer.app_bits();
            }

            self.buffers_dheap_b_1.input.in_valid = dheap_split;
            if refresh_payload && (dheap_split || !fast_comb()) {
                self.buffers_dheap_b_1.input.din = dheap_big.clone();
            }
            if let Some(dest) = spine_dest {
                match dest {
                    DESTs::ToDHeap => {
                        self.buffers_dheap_a_1.input.in_valid = true;
                        if refresh_payload { self.buffers_dheap_a_1.input.din = self.gc.input.monitor_bits.clone(); }
                        self.reducer.input.spine_ready = self.buffers_dheap_a_1.in_ready();
                    }
                    DESTs::ToALU => {
                        self.buffers_alu_0.input.in_valid = true;
                        if refresh_payload { self.buffers_alu_0.input.din = self.gc.input.monitor_bits.clone(); }
                        self.reducer.input.spine_ready = self.buffers_alu_0.in_ready();
                    }
                    DESTs::ToReducer => {
                        self.buffers_reducer_0.input.in_valid = true;
                        if refresh_payload { self.buffers_reducer_0.input.din = self.gc.input.monitor_bits.clone(); }
                        self.reducer.input.spine_ready = self.buffers_reducer_0.in_ready();
                    }
                }
            }

            if self.alu.output_valid() {
                // ALU data is independent of ready. The selected FIFO head
                // and optional pipeline register do not change between passes.
                if refresh_payload {
                    let alu_out = self.alu.output_bits()?;
                    alu_to_dheap = is_whnf(&alu_out.load);
                    if alu_to_dheap {
                        self.buffers_dheap_a_2.input.din = alu_out;
                    } else {
                        self.buffers_reducer_2.input.din = alu_out;
                    }
                }
                if !alu_to_dheap {
                    self.buffers_reducer_2.input.in_valid = true;
                    self.alu.input.output_ready = self.buffers_reducer_2.in_ready();
                } else {
                    self.buffers_dheap_a_2.input.in_valid = true;
                    self.alu.input.output_ready = self.buffers_dheap_a_2.in_ready();
                }
            }

            // when dheap reads an app, search whether that app is still outstanding
            let search = self.dheap.search()?;
            self.reducer.input.search = search;
            self.rings_dheap_b_0.input.search = search;
            self.rings_dheap_b_0.input.in_fire = self.buffers_dheap_b_0.in_fire();
            self.rings_dheap_b_0.input.din = self.buffers_dheap_b_0.input.din.heap_addr;
            self.rings_dheap_b_0.input.out_fire = self.buffers_dheap_b_0.out_fire();
            self.rings_dheap_b_1.input.search = search;
            self.rings_dheap_b_1.input.in_fire = self.buffers_dheap_b_1.in_fire();
            self.rings_dheap_b_1.input.din = self.buffers_dheap_b_1.input.din.heap_addr;
            self.rings_dheap_b_1.input.out_fire = self.buffers_dheap_b_1.out_fire();
            self.dheap.input.found = self.reducer.found()
                || self.rings_dheap_b_0.found()
                || self.rings_dheap_b_1.found();

            // Under tests, check the dependency contract for hoisted values
            // at every wiring pass, using uncached evaluation of the decode.
            #[cfg(test)]
            crate::hardware::common::comb_cache::without_cache(|| {
                let main = self.dheap.out_main_bits().unwrap();
                assert_eq!((main.stack_idx, main.load), (dheap_main.stack_idx, dheap_main.load));
                assert_eq!(self.dheap.out_main_valid(), dheap_dest.is_some());
                let big = self.dheap.out_big_drg_bits().unwrap();
                assert_eq!((big.heap_addr, big.load), (dheap_big.heap_addr, dheap_big.load));
                assert_eq!(self.dheap.need_split(), dheap_split);
                assert_eq!(self.dheap.dealloc_valid(), dheap_dealloc.0);
                assert_eq!(self.dheap.free_addr_req(), dheap_free_req);
                assert_eq!(self.abox.consume_addr_bits(), free_addr_bits);
                assert_eq!(self.abox.consume_addr_valid(), free_addr_valid);
                if self.gc.input.monitor_valid {
                    let spine = self.reducer.spine_bits();
                    let wired = &self.gc.input.monitor_bits;
                    assert_eq!((spine.stack_idx, spine.load), (wired.stack_idx, wired.load));
                }
                if self.reducer.app_valid() {
                    let app = self.reducer.app_bits();
                    let wired = &self.buffers_dheap_b_0.input.din;
                    assert_eq!((app.heap_addr, app.load), (wired.heap_addr, wired.load));
                }
                if self.alu.output_valid() {
                    let app = self.alu.output_bits().unwrap();
                    let wired = if alu_to_dheap { &self.buffers_dheap_a_2.input.din }
                                else { &self.buffers_reducer_2.input.din };
                    assert_eq!(alu_to_dheap, is_whnf(&app.load));
                    assert_eq!((app.stack_idx, app.load), (wired.stack_idx, wired.load));
                }
            });
        }

        // Validate the actual edge, not a previous-cycle ready signal. The
        // pending NI register is retired only for an accepted B operation.
        self.ni_b_committed = self.input.ni_write.is_some()
            && dheap_b_select.is_none() && self.dheap.port_b_fire();
        if self.input.ni_alloc && !self.ni_b_committed {
            return Err("NI allocation B write did not fire".into());
        }
        if self.input.ni_alloc && (!self.abox.consume_addr_valid()[CONSUMERS - 1]
            || !self.abox.input.addr_consume[CONSUMERS - 1]) {
            return Err("NI address grant did not fire".into());
        }
        let reclaimed = self.gc.spark_reclaim_addr();
        self.spark_pool.input.unset_valid = reclaimed.is_some();
        self.spark_pool.input.unset_bits = reclaimed.unwrap_or(0);

        self.cycle_ctr += 1;
        if self.cycle_ctr == 500 {
            let count = self.workset_scratch.count(
                &self.dheap.heap_mem.ram,
                self.free_from,
                self.gc.monitors(),
            );
            #[cfg(test)]
            assert_eq!(count, traverse(&self.dheap.heap_mem.ram, self.heap_size,
                self.free_from, self.gc.monitors()).len());
            self.peak_workset_size = max(count, self.peak_workset_size);
            self.cycle_ctr = 0;
        }
        Ok(())
    }

    fn tick_children(&mut self) -> std::result::Result<(), std::string::String> {
        let _span = tracy_client::span!("ouros_core: tick_children");
        self.dheap.tick()?;
        self.reducer.tick()?;
        self.alu.tick()?;
        self.spark_pool.tick()?;
        self.gc.tick()?;
        self.abox.tick()?;

        self.buffers_dealloc.tick()?;
        self.buffers_free_addr.tick()?;
        self.buffers_feedback.tick()?;

        self.buffers_dheap_a_0.tick()?;
        self.buffers_dheap_a_1.tick()?;
        self.buffers_dheap_a_2.tick()?;
        self.buffers_dheap_a_3.tick()?;

        self.buffers_dheap_b_0.tick()?;
        self.buffers_dheap_b_1.tick()?;

        self.rings_dheap_b_0.tick()?;
        self.rings_dheap_b_1.tick()?;

        self.buffers_reducer_0.tick()?;
        self.buffers_reducer_1.tick()?;
        self.buffers_reducer_2.tick()?;
        self.buffers_reducer_3.tick()?;

        self.buffers_alu_0.tick()?;
        self.buffers_alu_1.tick()?;
        self.buffers_alu_2.tick()
    }
}

/// Host-only scratch space for the existing 500-cycle working-set sample.
/// Reset the visited bitmap and reuse the DFS stack; no address result list
/// is needed because the sole consumer uses its length.
struct WorksetScratch {
    visited: Vec<bool>,
    stack: Vec<usize>,
}
impl WorksetScratch {
    fn new(size: usize) -> Self {
        Self { visited: vec![false; size], stack: Vec::new() }
    }
    fn count(&mut self, ram: &[App], free_from: usize,
             monitors: &[(bool, App); MAX_THREADS]) -> usize {
        self.visited.fill(false);
        self.stack.clear();
        let mut count = 0;
        for i in 0..free_from {
            self.visited[i] = true;
            self.stack.push(i);
        }
        for (valid, app) in monitors {
            if *valid {
                for atom in app {
                    if let Some((p, _, _)) = atom.ptr_parts() {
                        if !self.visited[p] {
                            self.visited[p] = true;
                            self.stack.push(p);
                        }
                    }
                }
            }
        }
        while let Some(addr) = self.stack.pop() {
            count += 1;
            for atom in &ram[addr] {
                if let Some((p, _, _)) = atom.ptr_parts() {
                    if !self.visited[p] {
                        self.visited[p] = true;
                        self.stack.push(p);
                    }
                }
            }
        }
        count
    }
}

///////////////////// helper function for heap graph traversal /////////////////////
/// Original working-set implementation, retained as a test oracle.
#[cfg(test)]
fn traverse(
    ram: &Vec<App>,
    size: usize,
    free_from: usize,
    monitors: &[(bool, App); MAX_THREADS],
) -> Vec<usize> {
    let mut visited: Vec<bool> = vec![false; size];
    let mut traverse_stk: Vec<usize> = Vec::new();
    let mut res: Vec<usize> = Vec::new();

    // push all roots
    for i in 0..free_from {
        traverse_stk.push(i);
        visited[i] = true;
    }

    for m in monitors {
        if m.0 {
            for atm in &m.1 {
                if is_ptr(atm) && !visited[get_ptr(atm)] {
                    traverse_stk.push(get_ptr(atm));
                    visited[get_ptr(atm)] = true;
                }
            }
        }
    }

    while !traverse_stk.is_empty() {
        let work_on = traverse_stk.pop().unwrap();
        let app = &ram[work_on];
        res.push(work_on);
        for atm in app {
            if is_ptr(atm) && !visited[get_ptr(atm)] {
                // if get_ptr(atm) == 175 {
                //     println!("{} reachable from {}", get_ptr(atm), work_on);
                // }
                traverse_stk.push(get_ptr(atm));
                visited[get_ptr(atm)] = true;
            }
        }
    }

    res
}

// /// Quickly test whether the machine terminates and produces
// /// correct results on some small programs.
// #[test]
// fn ouros_core_spec() {
//     use super::benchmarks::*;
//     use Atom::*;
//     // [(program, result)]
//     let progs = [
//         (&BOOL_AND, COM(2, 1)),
//         (&BOOL_NEST, COM(2, 1)),
//         (&ALU_OP, INT(162)),
//         // (&MAP_Y, INT(1275)),
//         // (&DEADLOCK, INT(29380)),
//         // (&USE_SEQ, INT(10)),
//     ];

//     for (p, r) in progs {
//         let mut ouros = OurosCore::new(p, 0);
//         let mut cycle: i32 = 0;

//         ouros.tick();

//         // kick start the machine
//         ouros.input.start = true;
//         ouros.tick();
//         ouros.input.start = false;

//         loop {
//             assert!(cycle < 10_000);
//             if ouros.done() {
//                 break;
//             }
//             ouros.tick();
//             cycle += 1;
//         }

//         let res = &ouros.dheap.input.port_a_bits.load[0];
//         assert_eq!(*res, r);
//         eprintln! {"passed!"};
//     }
// }

#[cfg(test)]
mod spark_integration_tests {
    use super::*;

    fn simple_par_program() -> Program {
        Program {
            heap_img: vec![
                vec![SourceAtom::Par, SourceAtom::Ptr(1, false, false), SourceAtom::Int(42)],
                vec![SourceAtom::Prm(AluOp::Add, false), SourceAtom::Int(1), SourceAtom::Int(2)],
            ],
            comb_img: vec![],
        }
    }

    #[test]
    fn par_hint_does_not_evaluate_spark_or_change_main_result() {
        let mut core = OurosCore::new(&simple_par_program(), 0, 64, 0.0);
        core.tick().unwrap();
        core.input.start = true;
        core.tick().unwrap();
        core.input.start = false;
        for _ in 0..200 {
            if core.done() { break; }
            core.tick().unwrap();
        }
        assert!(core.done(), "main must terminate without evaluating the spark");
        assert_eq!(core.spark_pool.front(), Some(Atom::Ptr(1, false, false)));
        assert_eq!(core.dheap.heap_mem.ram[1][0], Atom::Prm(AluOp::Add, false));
    }

    #[test]
    fn par_offer_is_not_blocked_by_gc_root_phase() {
        // A literal root address is reachable, so its par target may become
        // a disposable hint without the collector scanning the FIFO.
        let mut core = OurosCore::new(&simple_par_program(), 0, 64, 1.0);
        core.tick().unwrap();
        core.input.start = true;
        core.tick().unwrap();
        core.input.start = false;
        for _ in 0..500 {
            if core.done() { break; }
            core.tick().unwrap();
        }
        assert!(core.done());
        assert_eq!(core.spark_pool.front(), Some(Atom::Ptr(1, false, false)));
        // The target may have been reclaimed since it is only a hint.
    }

    #[test]
    fn candidate_requires_unmarked_spark_nonworking_and_nonwhnf() {
        let mut core = OurosCore::new(&simple_par_program(), 0, 64, 0.0);
        // The program image leaves cell 1 as an unevaluated PRM.
        core.spark_pool.input.offer_valid = true;
        core.spark_pool.input.offer_bits = Atom::Ptr(1, false, false);
        core.spark_pool.tick().unwrap();
        core.spark_pool.input.offer_valid = false;
        assert!(core.spark_front_stealable());

        core.dheap.heap_mem.ram[1] = [Atom::Int(10), Atom::Nop, Atom::Nop, Atom::Nop,
                                      Atom::Nop, Atom::Nop, Atom::Nop, Atom::Nop];
        assert!(!core.spark_front_stealable(), "WHNF is not stealable");
        core.dheap.heap_mem.ram[1] = [Atom::Prm(AluOp::Add, false), Atom::Int(1), Atom::Int(2),
                                          Atom::Nop, Atom::Nop, Atom::Nop, Atom::Nop, Atom::Nop];
        assert!(core.spark_front_stealable());

        core.spark_pool.input.unset_valid = true;
        core.spark_pool.input.unset_bits = 1;
        core.spark_pool.tick().unwrap();
        assert!(!core.spark_front_stealable(), "reclaimed spark must be invalid");
    }

}

#[cfg(test)]
#[test]
fn ni_parent_b_write_waits_for_local_frozen_write() {
    let program = Program { heap_img: vec![], comb_img: vec![] };
    let mut core = OurosCore::new_with_role(&program, 0, 32, 0.0, false);
    let mut local = App::default();
    local[0] = Atom::Int(7);
    let mut incoming = App::default();
    incoming[0] = Atom::Int(8);
    // Test fixture: one ordinary B-buffer entry at the start of the cycle.
    core.buffers_dheap_b_0.queue.push_back(FrozenApp { heap_addr: 3, load: local });
    core.rings_dheap_b_0.input.in_fire = true;
    core.rings_dheap_b_0.input.din = 3;
    core.rings_dheap_b_0.tick().unwrap();
    core.input.ni_write = Some(FrozenApp { heap_addr: 4, load: incoming });
    core.tick().unwrap();
    assert!(!core.ni_b_committed());
    assert_eq!(core.dheap.heap_mem.ram[3], local);
    assert_eq!(core.dheap.heap_mem.ram[4], App::default());
    // The NI holds the identical request. A is not locked for publication.
    assert!(!core.input.ni_lock_a);
    core.tick().unwrap();
    assert!(core.ni_b_committed());
    assert_eq!(core.dheap.heap_mem.ram[4], incoming);
    core.input.ni_write = None;
    core.tick().unwrap();
    assert!(!core.ni_b_committed());
}

#[cfg(test)]
mod combinational_equivalence_tests {
    use super::*;
    use crate::hardware::common::comb_cache::without_cache;
    use crate::hardware::ouros::benchmarks::FIB;

    fn compare_cycle(a: &OurosCore, b: &OurosCore, cycle: usize) {
        macro_rules! check {
            ($($field:ident).+) => { assert_eq!(a.$($field).+, b.$($field).+, "{} at cycle {}", stringify!($($field).+), cycle); }
        }
        macro_rules! active_fifo {
            ($fifo:ident) => {
                assert_eq!(a.$fifo.queue.len(), b.$fifo.queue.len(), "{} at cycle {}", stringify!($fifo), cycle);
                for (left, right) in a.$fifo.queue.iter().zip(&b.$fifo.queue) {
                    assert_eq!((left.stack_idx, left.load), (right.stack_idx, right.load), "{} at cycle {}", stringify!($fifo), cycle);
                }
            }
        }
        macro_rules! frozen_fifo {
            ($fifo:ident) => {
                assert_eq!(a.$fifo.queue.len(), b.$fifo.queue.len());
                for (left, right) in a.$fifo.queue.iter().zip(&b.$fifo.queue) {
                    assert_eq!((left.heap_addr, left.load), (right.heap_addr, right.load));
                }
            }
        }
        check!(dheap.input.port_a_valid);
        check!(dheap.input.port_a_bits.stack_idx);
        check!(dheap.input.port_a_bits.load);
        check!(dheap.input.port_b_valid);
        check!(dheap.input.port_b_bits.heap_addr);
        check!(dheap.input.port_b_bits.load);
        check!(dheap.input.out_main_ready);
        check!(dheap.input.out_sub_ready);
        check!(dheap.input.found);
        check!(dheap.input.free_addr_valid);
        check!(dheap.input.free_addr);
        check!(dheap.input.read_heap_req_valid);
        check!(dheap.input.read_heap_req_addr);
        check!(reducer.input.free_addrs);
        check!(reducer.input.free_addrs_valid);
        check!(reducer.input.app_ready);
        check!(reducer.input.spine_ready);
        check!(alu.input.output_ready);
        check!(gc.input.deallocate_bits);
        check!(gc.input.deallocate_valid);
        check!(gc.input.addr_out_ready);
        check!(gc.input.feedback_bits);
        check!(gc.input.feedback_valid);
        check!(gc.input.monitor_valid);
        if a.gc.input.monitor_valid {
            check!(gc.input.monitor_bits.load);
            check!(gc.input.monitor_bits.stack_idx);
        }
        assert_eq!(a.gc.monitors(), b.gc.monitors());
        check!(gc.input.monitor_big_drf_valid);
        check!(gc.input.monitor_big_drf_bits);
        check!(gc.input.monitor_big_drf_stk);
        check!(abox.input.addr_consume);
        check!(buffers_dealloc.queue);
        check!(buffers_free_addr.queue);
        check!(buffers_feedback.queue);
        check!(rings_dheap_b_0.reg_bank);
        check!(rings_dheap_b_1.reg_bank);
        active_fifo!(buffers_dheap_a_0);
        active_fifo!(buffers_dheap_a_1);
        active_fifo!(buffers_dheap_a_2);
        active_fifo!(buffers_dheap_a_3);
        active_fifo!(buffers_reducer_0);
        active_fifo!(buffers_reducer_1);
        active_fifo!(buffers_reducer_2);
        active_fifo!(buffers_reducer_3);
        active_fifo!(buffers_alu_0);
        active_fifo!(buffers_alu_1);
        active_fifo!(buffers_alu_2);
        frozen_fifo!(buffers_dheap_b_0);
        frozen_fifo!(buffers_dheap_b_1);
        assert_eq!(a.dheap.heap_mem.dout_a(), b.dheap.heap_mem.dout_a());
        assert_eq!(a.dheap.heap_mem.dout_b(), b.dheap.heap_mem.dout_b());
        assert_eq!(a.done(), b.done(), "completion at cycle {cycle}");
        assert_eq!(a.get_stat().gc_stat.allocations, b.get_stat().gc_stat.allocations);
        assert_eq!(a.get_stat().gc_stat.gc_rounds, b.get_stat().gc_stat.gc_rounds);
        assert_eq!(a.get_stat().reducer_stat.reductions, b.get_stat().reducer_stat.reductions);
        assert_eq!(a.get_stat().alu_stat.reductions, b.get_stat().alu_stat.reductions);
        if cycle % 64 == 0 || a.done() {
            assert_eq!(a.dheap.heap_mem.ram, b.dheap.heap_mem.ram, "heap at cycle {cycle}");
        }
    }

    fn run_fib(heap_size: usize, gc_at: f32) {
        let mut prog = Program { heap_img: FIB.heap_img.clone(), comb_img: FIB.comb_img.clone() };
        prog.heap_img[0][1] = SourceAtom::Int(10);
        let mut cached = OurosCore::new(&prog, DLV_GC1, heap_size, gc_at);
        let mut reference = OurosCore::new(&prog, DLV_GC1, heap_size, gc_at);
        for cycle in 0..100_000 {
            cached.input.start = cycle == 1;
            reference.input.start = cycle == 1;
            cached.tick().unwrap();
            without_cache(|| reference.tick()).unwrap();
            compare_cycle(&cached, &reference, cycle);
            if cached.done() {
                assert_eq!(cached.dheap.input.port_a_bits.load[0], Atom::Int(89));
                let a = cached.get_stat(); let b = reference.get_stat();
                assert_eq!(a.gc_stat.free_len, b.gc_stat.free_len);
                assert_eq!(a.gc_stat.work_len, b.gc_stat.work_len);
                assert_eq!(a.dheap_stat.work_threads, b.dheap_stat.work_threads);
                assert_eq!(a.peak_workset_size, b.peak_workset_size);
                return;
            }
        }
        panic!("fib did not terminate");
    }

    #[test]
    fn cached_and_uncached_fib_match_each_cycle() { run_fib(1024, 0.0); }

    #[test]
    fn cached_and_uncached_fib_with_gc_match_each_cycle() { run_fib(256, 0.5); }
}

#[test]
fn direct_priority_mux_rewires_ready_without_recopying_payload() {
    let mut a = Fifo::<u32, 4, false>::new();
    let mut b = Fifo::<u32, 4, false>::new();
    a.queue.push_back(11);
    b.queue.push_back(22);
    let mut select = None;
    let mut sink = 0;
    assert!(wire_priority([&mut a, &mut b], false, true, &mut select, &mut sink));
    assert_eq!(sink, 11);
    assert!(!a.input.out_ready && !b.input.out_ready);
    assert!(wire_priority([&mut a, &mut b], true, false, &mut select, &mut sink));
    assert_eq!(sink, 11);
    assert!(a.input.out_ready && !b.input.out_ready);
    a.tick().unwrap();
    b.tick().unwrap();
    assert!(wire_priority([&mut a, &mut b], true, true, &mut select, &mut sink));
    assert_eq!(sink, 22);
    assert!(!a.input.out_ready && b.input.out_ready);
}

#[test]
fn workset_scratch_reuses_storage_without_retaining_visited_marks() {
    let mut heap = vec![App::default(); 8];
    let mut roots = [(false, App::default()); MAX_THREADS];
    heap[0][0] = Atom::Ptr(2, false, false);
    heap[2][0] = Atom::Ptr(0, false, false);
    roots[0] = (true, [Atom::Ptr(4, false, false); APP_LENGTH]);
    let mut scratch = WorksetScratch::new(heap.len());
    assert_eq!(scratch.count(&heap, 1, &roots), traverse(&heap, 8, 1, &roots).len());
    assert_eq!(scratch.count(&heap, 1, &roots), 3);
    heap[0][0] = Atom::Int(7);
    roots[0].0 = false;
    assert_eq!(scratch.count(&heap, 1, &roots), traverse(&heap, 8, 1, &roots).len());
    assert_eq!(scratch.count(&heap, 1, &roots), 1);
}
