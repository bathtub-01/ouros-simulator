// Top level module of the Ouros core.

use std::cmp::max;

use crate::hardware::common::fifo::FIFOStat;
use crate::hardware::common::memory::DualPortMemStat;
use crate::hardware::common::{Fifo, PArbiter, RArbiter, Ring};
use crate::hw_module::{HwInput, HwModule};

use super::addr_box::AddrBox;
use super::alu::{Alu, AluStat};
use super::config::*;
use super::deref_heap_new::{DrfHeap, DrfHeapStat};
use super::garbage_collector::{GbgCollector, GbgCollectorStat, NiGcOp};
use super::program::*;
use super::reducer::{Reducer, ReducerStat};
use super::spark_pool::SparkPool;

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
    } else if !is_whnf(app) && (is_comb(&app[0]) || is_con(&app[0])) {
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
    arbiter_dheap_a: PArbiter<ActiveApp, 4>,

    buffers_dheap_b_0: Fifo<FrozenApp, BUFFER_SIZE, false>,
    buffers_dheap_b_1: Fifo<FrozenApp, BUFFER_SIZE, false>,
    arbiter_dheap_b: PArbiter<FrozenApp, 2>,

    rings_dheap_b_0: Ring<usize, BUFFER_SIZE>,
    rings_dheap_b_1: Ring<usize, BUFFER_SIZE>,

    buffers_reducer_0: Fifo<ActiveApp, BUFFER_SIZE, false>,
    buffers_reducer_1: Fifo<ActiveApp, BUFFER_SIZE, false>,
    buffers_reducer_2: Fifo<ActiveApp, BUFFER_SIZE, false>,
    buffers_reducer_3: Fifo<ActiveApp, BUFFER_SIZE, false>,
    arbiter_reducer: PArbiter<ActiveApp, 4>,

    buffers_alu_0: Fifo<ActiveApp, BUFFER_SIZE, false>,
    buffers_alu_1: Fifo<ActiveApp, BUFFER_SIZE, false>,
    buffers_alu_2: Fifo<ActiveApp, BUFFER_SIZE, false>,
    arbiter_alu: PArbiter<ActiveApp, 3>,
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
            arbiter_dheap_a: PArbiter::new(),

            buffers_dheap_b_0: Fifo::new().record_stat(buffer_usage),
            buffers_dheap_b_1: Fifo::new().record_stat(buffer_usage),
            arbiter_dheap_b: PArbiter::new(),

            rings_dheap_b_0: Ring::new(),
            rings_dheap_b_1: Ring::new(),

            buffers_reducer_0: Fifo::new().record_stat(buffer_usage),
            buffers_reducer_1: Fifo::new().record_stat(buffer_usage),
            buffers_reducer_2: Fifo::new().record_stat(buffer_usage),
            buffers_reducer_3: Fifo::new().record_stat(buffer_usage),
            arbiter_reducer: PArbiter::new(),

            buffers_alu_0: Fifo::new().record_stat(buffer_usage),
            buffers_alu_1: Fifo::new().record_stat(buffer_usage),
            buffers_alu_2: Fifo::new().record_stat(buffer_usage),
            arbiter_alu: PArbiter::new(),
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

fn assign_some<T: Clone>(sink: &mut T, source: Option<&T>) {
    match source {
        None => {}
        Some(v) => {
            *sink = v.clone();
        }
    }
}

/// Connect input buffers of the arbiter
fn buffers_arbiter<T: Clone + Default, const N: usize, const A: usize, const P: bool>(
    buffers: [&mut Fifo<T, N, P>; A],
    arbiter: &mut PArbiter<T, A>,
) {
    // first handle arbiter's inputs
    arbiter.input.link(|input| {
        for (i, b) in buffers.iter().enumerate() {
            assign_some(&mut input.in_bits[i], b.dout());
            input.in_valid[i] = b.out_valid();
        }
    });
    let select = arbiter.select();
    for (i, b) in buffers.into_iter().enumerate() {
        b.input.out_ready = arbiter.in_ready(i, select);
    }
}

impl HwModule for OurosCore {
    fn update_local(&mut self) -> Result<(), String> {
        let _span = tracy_client::span!("ouros: update_local");
        /*
        NOTE: there is an assignment ring in the circuit, the order of
        assigning inputs matters and might be buggy here.
        Keep this in mind if anything strange occurs in the future..
         */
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
        // this 'kind of' fixes the ring problem
        for _ in 0..2 {
            // gc control signals
            self.buffers_dealloc.input.din = self.dheap.dealloc_bits();
            self.buffers_dealloc.input.in_valid = self.dheap.dealloc_valid();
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
            self.abox.input.addr_consume[CONSUMERS - 1] = self.input.ni_alloc || self.dheap.free_addr_req();
            self.abox.input.addr_consume[0..CONSUMERS - 1]
                .copy_from_slice(&self.reducer.consume_demands());
            self.abox.input.dheap_feedback_valid = self.dheap.need_split();
            self.abox.input.dheap_feedback_bits = self.dheap.free_addr_feedback();
            let free_addr_bits = self.abox.consume_addr_bits();
            let free_addr_valid = self.abox.consume_addr_valid();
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

            self.gc.input.heap_read_valid = self.dheap.heap_read_valid();
            self.gc.input.heap_read_bits = *self.dheap.heap_read_bits();
            self.dheap.input.read_heap_req_valid = self.gc.read_heap_req_valid();
            self.dheap.input.read_heap_req_addr = self.gc.read_heap_req_addr();

            self.gc.input.monitor_valid = self.reducer.spine_valid();
            self.gc.input.monitor_bits = self.reducer.spine_bits();
            self.gc.input.monitor_big_drf_valid = self.dheap.out_big_drf_valid();
            self.gc.input.monitor_big_drf_stk = self.dheap.out_main_bits()?.stack_idx as usize;
            self.gc.input.monitor_big_drf_bits = self.dheap.out_main_bits()?.load[0];
            self.gc.input.monitor_unset_valid = self.dheap.port_a_fire();
            self.gc.input.monitor_unset = self.dheap.input.port_a_bits.stack_idx as usize;

            // Spark insertion is driven by the normal DHeap A handshake.
            // Invalid/non-pointer offers and full FIFO offers are lossy.
            self.spark_pool.input.offer_valid = self.dheap.spark_valid();
            self.spark_pool.input.offer_bits = self.dheap.spark_bits();

            // connect arbiters as components' input (arbiter first)
            self.arbiter_dheap_a.input.out_ready = self.dheap.port_a_ready();
            self.arbiter_dheap_b.input.out_ready = self.dheap.port_b_ready();
            self.arbiter_reducer.input.out_ready = self.reducer.in_ready();
            self.arbiter_alu.input.out_ready = self.alu.input_ready();

            // connect buffers to arbiters
            buffers_arbiter(
                [
                    &mut self.buffers_dheap_a_0,
                    &mut self.buffers_dheap_a_1,
                    &mut self.buffers_dheap_a_2,
                    &mut self.buffers_dheap_a_3,
                ],
                &mut self.arbiter_dheap_a,
            );
            buffers_arbiter(
                [&mut self.buffers_dheap_b_0, &mut self.buffers_dheap_b_1],
                &mut self.arbiter_dheap_b,
            );
            buffers_arbiter(
                [
                    &mut self.buffers_reducer_0,
                    &mut self.buffers_reducer_1,
                    &mut self.buffers_reducer_2,
                    &mut self.buffers_reducer_3,
                ],
                &mut self.arbiter_reducer,
            );
            buffers_arbiter(
                [
                    &mut self.buffers_alu_0,
                    &mut self.buffers_alu_1,
                    &mut self.buffers_alu_2,
                ],
                &mut self.arbiter_alu,
            );

            // connect arbiters as components' input
            self.dheap.input.link(|input| {
                input.port_a_valid = self.arbiter_dheap_a.out_valid();
                match self.arbiter_dheap_a.out_bits(self.arbiter_dheap_a.select()) {
                    None => {}
                    Some(v) => {
                        input.port_a_bits = v.clone();
                    }
                }
                input.port_b_valid = self.arbiter_dheap_b.out_valid();
                match self.arbiter_dheap_b.out_bits(self.arbiter_dheap_b.select()) {
                    None => {}
                    Some(v) => {
                        input.port_b_bits = v.clone();
                    }
                }
            });

            let ni_b_selected = !self.arbiter_dheap_b.out_valid() && self.input.ni_write.is_some();
            // Only newly allocated cells need a working-bit reset. A
            // reserved parent is already non-working; omitting that reset
            // avoids conflict with A's independent working-bit port B use.
            self.dheap.input.ni_install_b = ni_b_selected && self.input.ni_alloc;
            if ni_b_selected {
                self.dheap.input.port_b_valid = true;
                self.dheap.input.port_b_bits = self.input.ni_write.as_ref().unwrap().clone();
            }

            self.reducer.input.link(|input| {
                input.in_valid = self.arbiter_reducer.out_valid();
                match self.arbiter_reducer.out_bits(self.arbiter_reducer.select()) {
                    None => {}
                    Some(v) => {
                        input.in_app = v.clone();
                    }
                }
            });
            self.alu.input.link(|input| {
                input.input_valid = self.arbiter_alu.out_valid();
                match self.arbiter_alu.out_bits(self.arbiter_alu.select()) {
                    None => {}
                    Some(v) => {
                        input.input_bits = v.clone();
                    }
                }
            });

            if self.dheap.out_main_valid() {
                match get_dests(&self.dheap.out_main_bits()?.load) {
                    DESTs::ToDHeap => {
                        self.buffers_dheap_a_0.input.in_valid = true;
                        self.buffers_dheap_a_0.input.din = self.dheap.out_main_bits()?.clone();
                        self.dheap.input.out_main_ready = self.buffers_dheap_a_0.in_ready();
                    }
                    DESTs::ToALU => {
                        self.buffers_alu_1.input.in_valid = true;
                        self.buffers_alu_1.input.din = self.dheap.out_main_bits()?.clone();
                        self.dheap.input.out_main_ready = self.buffers_alu_1.in_ready();
                    }
                    DESTs::ToReducer => {
                        self.buffers_reducer_1.input.in_valid = true;
                        self.buffers_reducer_1.input.din = self.dheap.out_main_bits()?.clone();
                        self.dheap.input.out_main_ready = self.buffers_reducer_1.in_ready();
                    }
                }
            }

            if self.dheap.out_sub_valid() {
                match get_dests(&self.dheap.out_sub_bits().load) {
                    DESTs::ToDHeap => {
                        self.buffers_dheap_a_3.input.in_valid = true;
                        self.buffers_dheap_a_3.input.din = self.dheap.out_sub_bits().clone();
                        self.dheap.input.out_sub_ready = self.buffers_dheap_a_3.in_ready();
                    }
                    DESTs::ToALU => {
                        self.buffers_alu_2.input.in_valid = true;
                        self.buffers_alu_2.input.din = self.dheap.out_sub_bits().clone();
                        self.dheap.input.out_sub_ready = self.buffers_alu_2.in_ready();
                    }
                    DESTs::ToReducer => {
                        self.buffers_reducer_3.input.in_valid = true;
                        self.buffers_reducer_3.input.din = self.dheap.out_sub_bits().clone();
                        self.dheap.input.out_sub_ready = self.buffers_reducer_3.in_ready();
                    }
                }
            }

            self.reducer.input.app_ready = self.buffers_dheap_b_0.in_ready();
            self.buffers_dheap_b_0.input.in_valid = self.reducer.app_valid();
            self.buffers_dheap_b_0.input.din = self.reducer.app_bits().clone();

            self.buffers_dheap_b_1.input.in_valid = self.dheap.out_big_drf_valid();
            self.buffers_dheap_b_1.input.din = self.dheap.out_big_drg_bits()?;

            let out_spine = &self.reducer.spine_bits();
            if self.reducer.spine_valid() {
                match get_dests(&out_spine.load) {
                    DESTs::ToDHeap => {
                        self.buffers_dheap_a_1.input.in_valid = true;
                        self.buffers_dheap_a_1.input.din = out_spine.clone();
                        self.reducer.input.spine_ready = self.buffers_dheap_a_1.in_ready();
                    }
                    DESTs::ToALU => {
                        self.buffers_alu_0.input.in_valid = true;
                        self.buffers_alu_0.input.din = out_spine.clone();
                        self.reducer.input.spine_ready = self.buffers_alu_0.in_ready();
                    }
                    DESTs::ToReducer => {
                        self.buffers_reducer_0.input.in_valid = true;
                        self.buffers_reducer_0.input.din = out_spine.clone();
                        self.reducer.input.spine_ready = self.buffers_reducer_0.in_ready();
                    }
                }
            }

            if self.alu.output_valid() {
                if !is_whnf(&self.alu.output_bits()?.load) {
                    self.buffers_reducer_2.input.in_valid = true;
                    self.buffers_reducer_2.input.din = self.alu.output_bits()?;
                    self.alu.input.output_ready = self.buffers_reducer_2.in_ready();
                } else {
                    self.buffers_dheap_a_2.input.in_valid = true;
                    self.buffers_dheap_a_2.input.din = self.alu.output_bits()?;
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
        }

        // Validate the actual edge, not a previous-cycle ready signal. The
        // pending NI register is retired only for an accepted B operation.
        self.ni_b_committed = self.input.ni_write.is_some()
            && !self.arbiter_dheap_b.out_valid() && self.dheap.port_b_fire();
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
            let work_set = traverse(
                &self.dheap.heap_mem.ram,
                self.heap_size,
                self.free_from,
                self.gc.reg_monitors.value(),
            );
            self.peak_workset_size = max(work_set.len(), self.peak_workset_size);
            self.cycle_ctr = 0;
            // if work_set.len() > 100 && work_set.len() < 200 {
            //     println!("======== live set ========");
            //     work_set.sort();
            //     for addr in work_set {
            //         println!("{}: {:?}", addr, self.dheap.heap_mem.ram[addr]);
            //     }
            // }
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
        self.arbiter_dheap_a.tick()?;

        self.buffers_dheap_b_0.tick()?;
        self.buffers_dheap_b_1.tick()?;
        self.arbiter_dheap_b.tick()?;

        self.rings_dheap_b_0.tick()?;
        self.rings_dheap_b_1.tick()?;

        self.buffers_reducer_0.tick()?;
        self.buffers_reducer_1.tick()?;
        self.buffers_reducer_2.tick()?;
        self.buffers_reducer_3.tick()?;
        self.arbiter_reducer.tick()?;

        self.buffers_alu_0.tick()?;
        self.buffers_alu_1.tick()?;
        self.buffers_alu_2.tick()?;
        self.arbiter_alu.tick()
    }
}

///////////////////// helper function for heap graph traversal /////////////////////
/// traverse the heap and return all reachable addrs from the roots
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
                vec![Atom::Par, Atom::Ptr(1, false, false), Atom::Int(42)],
                vec![Atom::Prm(AluOp::Add, false), Atom::Int(1), Atom::Int(2)],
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
