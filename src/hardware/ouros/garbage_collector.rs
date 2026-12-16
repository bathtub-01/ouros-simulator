use std::cmp::max;

use crate::hardware::common::{DualPortMem, Register, SinglePortMem};
use crate::hw_module::{HwInput, HwModule};

use super::config::{APP_LENGTH, CACHE_SIZE, DLV_GC, DLV_GC1, MAX_THREADS};
use super::program::{get_ptr, is_ptr, ActiveApp, App, PackedAtom as Atom};
use std::collections::VecDeque;

struct FixedFifo<T> {
    capacity: usize,
    data: VecDeque<T>,
}

impl<T: PartialEq> FixedFifo<T> {
    fn new(capacity: usize) -> Self {
        Self {
            capacity,
            data: VecDeque::with_capacity(capacity),
        }
    }

    fn push(&mut self, item: T) {
        if self.data.len() == self.capacity {
            self.data.pop_front(); // evict the oldest
        }
        self.data.push_back(item);
    }

    fn contains(&self, v: &T) -> bool {
        self.data.contains(v)
    }

    fn flush(&mut self) {
        self.data = VecDeque::with_capacity(self.capacity);
    }
}

#[derive(Default, Clone, Debug, PartialEq)]
// FIX: should we fix capitalisation of variant names?
enum CollectorState {
    #[default]
    Idle,
    Root,
    Mark,
    Sweep,
}

/// Root first enumerates program-image roots, then scans the remaining
/// remote-reference counts before entering Mark.
#[derive(Default, Clone, Debug, PartialEq)]
enum RootStage {
    #[default]
    Program,
    RemoteRefs,
}

#[derive(Default, Clone, Debug, PartialEq)]
enum CellState {
    #[default]
    Unmarked,
    Marked,
    FreeList,
    WorkList,
}

/// Basic cell of the GC bookkeeping memory
#[derive(Default, Clone, Debug)]
struct GCCell {
    state: CellState,
    ptr: usize,
}

fn no_ptr_cell(st: CellState) -> GCCell {
    GCCell { state: st, ptr: 0 }
}

#[derive(Clone, Copy, Debug)]
pub enum NiGcOp {
    /// Allocation feedback with an immediate incoming reference (reserved root)
    /// or a temporary root (child proxy).
    Allocate { addr: usize, incoming: bool },
    ReadRc(usize),
    WriteRc { addr: usize, count: u16 },
}

#[derive(Default)]
pub struct GbgCollectorInput {
    pub feedback_valid: bool,
    pub ni_op: Option<NiGcOp>,
    pub claim_active: bool,
    pub temporary_roots: Vec<usize>,
    pub feedback_bits: usize,
    pub deallocate_valid: bool,
    pub deallocate_bits: usize,
    pub addr_out_ready: bool,
    pub heap_read_bits: App,
    pub heap_read_valid: bool,
    pub monitor_valid: bool,
    pub monitor_bits: ActiveApp,
    pub monitor_big_drf_valid: bool,
    pub monitor_big_drf_bits: Atom,
    pub monitor_big_drf_stk: usize,
    pub monitor_unset_valid: bool,
    pub monitor_unset: usize,

}

impl HwInput for GbgCollectorInput {}

#[derive(Default)]
pub struct GbgCollectorStat {
    pub allocations: u32,
    pub feedbacks: u32,
    pub feedbacks_shadowed: u32,
    pub immediate_reuse: u32,           // gain from one-bit ref count
    pub m_request_per_cycle: Vec<bool>, // mutator request
    pub gc_rounds: u32,
    pub mark_cycles: u32,
    pub mark_cycles_move: [u32; 5],
    pub cache_hit: u32,
    pub cache_miss: u32,
    pub free_len: Vec<usize>,
    pub work_len: Vec<usize>,
}

pub struct GbgCollector {
    pub input: GbgCollectorInput,
    reg_collector: Register<CollectorState>,
    gc_mem: DualPortMem<GCCell>,
    /// One unsigned incoming remote-reference count per local heap address.
    /// Fish transfer creates counts; release of installed proxies is deferred.
    remote_ref_counts: SinglePortMem<u16>,
    // Synchronous one-bit mirror for the immediate-reclamation fast path.
    // Port A checks a pending deallocation; B mirrors an RC write.
    remote_pins: DualPortMem<bool>,
    has_remote_pins: bool,
    dealloc_probe: Option<usize>,
    dealloc_pin_bypass: Option<bool>,
    reg_root_stage: Register<RootStage>,
    /// Address whose count is currently held at remote_ref_counts.dout().
    reg_remote_scan_addr: Register<usize>,
    // A scan response is valid only if the tag RAM read was granted.
    root_read_pending: Register<bool>,
    reg_free_head: Register<usize>,
    reg_work_head: Register<usize>,
    reg_free_drawed: Register<bool>, // whether freelist was drawed in previous cycle
    reg_work_drawed: Register<bool>,
    reg_free_len: Register<usize>,
    reg_work_len: Register<usize>,
    reg_sweeper: Register<usize>,
    reg_bk_reader: Register<GCCell>,
    reg_heap_reader: Register<App>,
    reg_pre_gc: Register<bool>, // whet previous cycle is used by GC
    reg_move: Register<u8>,
    reg_work_on: Register<usize>, // to lock the worklist object for marking
    reg_app_idx: Register<usize>,
    reg_monitors: Register<[(bool, App); MAX_THREADS]>,
    monitor_dirty: [bool; MAX_THREADS],
    reg_monitor_idx: Register<usize>,
    const_sweep_from: usize,
    const_heap_size: usize,
    const_gc_at: f32,
    const_gc_threshold: usize,
    gc_cache: FixedFifo<usize>,
    stat: GbgCollectorStat,
    stat_detail_lv: u8,
}

impl GbgCollector {
    // FIX: does this function need a 3rd argument?
    pub fn new(heap_size: usize, free_from: usize, gc_at: f32) -> Self {
        Self {
            input: Default::default(),
            reg_collector: Default::default(),
            gc_mem: DualPortMem::new(heap_size),
            remote_ref_counts: SinglePortMem::new(heap_size),
            remote_pins: DualPortMem::new_clocked(heap_size),
            has_remote_pins: false,
            dealloc_probe: None,
            dealloc_pin_bypass: None,
            reg_root_stage: Default::default(),
            reg_remote_scan_addr: Default::default(),
            root_read_pending: Default::default(),
            reg_free_head: Register::init(free_from),
            reg_work_head: Default::default(),
            reg_free_drawed: Default::default(),
            reg_work_drawed: Default::default(),
            reg_free_len: Register::init(heap_size - free_from),
            reg_work_len: Default::default(),
            reg_sweeper: Default::default(),
            reg_bk_reader: Default::default(),
            reg_heap_reader: Default::default(),
            reg_pre_gc: Default::default(),
            reg_move: Default::default(),
            reg_work_on: Default::default(),
            reg_app_idx: Default::default(),
            reg_monitors: Default::default(),
            monitor_dirty: [false; MAX_THREADS],
            reg_monitor_idx: Default::default(),
            const_sweep_from: free_from,
            const_heap_size: heap_size,
            const_gc_at: gc_at,
            const_gc_threshold: (heap_size as f32 * gc_at) as usize,
            gc_cache: FixedFifo::new(CACHE_SIZE),
            stat: Default::default(),
            stat_detail_lv: Default::default(),
        }
    }

    /// setup the freelist before execution
    pub fn init_freelist(mut self) -> Self {
        let from = *self.reg_free_head.value();
        let heap_size = self.gc_mem.ram.len();
        let mut img: Vec<GCCell> = vec![Default::default(); heap_size];
        for i in from..heap_size {
            img[i] = GCCell {
                state: CellState::FreeList,
                ptr: i + 1,
            };
        }
        self.gc_mem.image(&img);
        self
    }

    /// Reclaimed address in the *current cycle*. Connect this signal to the
    /// spark pool's `unset` port. Sweep reclaims only Unmarked cells; a
    /// simultaneous mutator request stalls sweeping. Immediate deallocation
    /// is included as well, even if the address is directly reused.
    ///
    /// The predicate intentionally matches `update_local`/`step_sweep`.
    pub fn is_idle(&self) -> bool { *self.reg_collector.value() == CollectorState::Idle }

    #[cfg(test)]
    pub fn allocated(&self, addr: usize) -> bool {
        self.gc_mem.ram.get(addr).is_some_and(|c| c.state != CellState::FreeList)
    }

    #[cfg(test)]
    pub fn remote_count(&self, addr: usize) -> u16 { *self.remote_ref_counts.peek(addr) }

    pub fn rc_read_data(&self) -> u16 { *self.remote_ref_counts.dout() }

    fn temporary_pinned(&self, addr: usize) -> bool {
        self.input.temporary_roots.contains(&addr)
    }

    fn immediate_reclaim(&self) -> bool {
        self.deallocate_fire() && *self.reg_collector.value() != CollectorState::Mark
            && self.input.deallocate_bits != *self.reg_sweeper.value()
            && !self.temporary_pinned(self.input.deallocate_bits)
            && (!self.has_remote_pins || (self.dealloc_probe == Some(self.input.deallocate_bits)
                && !self.dealloc_pin_bypass.unwrap_or(*self.remote_pins.dout_a())))
            && !self.input.claim_active
            // A first pin (or a simultaneous pin increment) wins over
            // optional reclamation even before its mirror RAM is clocked.
            && !(match self.input.ni_op {
                Some(NiGcOp::Allocate { addr, incoming: true }) => addr == self.input.deallocate_bits,
                Some(NiGcOp::WriteRc { addr, count }) => count != 0 && addr == self.input.deallocate_bits,
                _ => false,
            })
    }

    pub fn spark_reclaim_addr(&self) -> Option<usize> {
        let state = self.reg_collector.value();
        if self.immediate_reclaim() {
            return Some(self.input.deallocate_bits);
        }
        if *state == CollectorState::Sweep && !self.mutator_request() {
            let read_out = if *self.reg_pre_gc.value() {
                self.gc_mem.dout_a()
            } else {
                self.reg_bk_reader.value()
            };
            if read_out.state == CellState::Unmarked && !self.temporary_pinned(*self.reg_sweeper.value()) {
                return Some(*self.reg_sweeper.value());
            }
        }
        None
    }

    pub fn detail(mut self, lv: u8) -> Self {
        self.stat_detail_lv = lv;
        self
    }

    fn push_to_freelist(&mut self, addr: usize, old_head: usize, use_port_a: bool) {
        self.reg_free_head.connect(&addr);
        let cell = GCCell {
            state: CellState::FreeList,
            ptr: old_head,
        };
        if use_port_a {
            self.gc_mem.write_a(addr, cell);
        } else {
            self.gc_mem.write_b(addr, cell);
        }
    }

    fn push_to_worklist(&mut self, addr: usize, old_head: usize) {
        self.reg_work_head.connect(&addr);
        self.gc_mem.write_b(
            addr,
            GCCell {
                state: CellState::WorkList,
                ptr: old_head,
            },
        );
    }

    /// draw an address from the freelist
    pub fn addr_out_bits(&self) -> usize {
        if self.immediate_reclaim() {
            self.input.deallocate_bits
        } else {
            if *self.reg_free_drawed.value() {
                self.gc_mem.dout_a().ptr
            } else {
                *self.reg_free_head.value()
            }
        }
    }

    pub fn feedback_ready(&self) -> bool {
        true
    }

    pub fn feedback_fire(&self) -> bool {
        self.input.feedback_valid && self.feedback_ready()
    }

    pub fn deallocate_ready(&self) -> bool {
        // Claim and Mark may discard this optional optimization. Otherwise
        // keep the FIFO head until its synchronous pin check has returned.
        self.input.claim_active || *self.reg_collector.value() == CollectorState::Mark
            || !self.has_remote_pins || !self.input.deallocate_valid
            || self.dealloc_probe == Some(self.input.deallocate_bits)
    }

    pub fn deallocate_fire(&self) -> bool {
        self.input.deallocate_valid && self.deallocate_ready()
    }

    pub fn addr_out_valid(&self) -> bool {
        *self.reg_free_len.value() > 0
    }

    pub fn addr_out_fire(&self) -> bool {
        self.addr_out_valid() && self.input.addr_out_ready
    }

    pub fn monitors(&self) -> &[(bool, App); MAX_THREADS] { self.reg_monitors.value() }

    pub fn get_stat(&self) -> &GbgCollectorStat {
        &self.stat
    }

    pub fn read_heap_req_valid(&self) -> bool {
        *self.reg_collector.value() == CollectorState::Mark
    }

    pub fn read_heap_req_addr(&self) -> usize {
        if *self.reg_move.value() == 0 {
            *self.reg_work_head.value()
        } else if *self.reg_move.value() == 1
            && self.input.heap_read_valid
            && !self.mutator_request()
        {
            let in_app = &self.input.heap_read_bits;
            if in_app.iter().any(is_ptr) {
                0
            } else {
                if *self.reg_work_drawed.value() {
                    self.gc_mem.dout_a().ptr
                } else {
                    *self.reg_work_head.value()
                }
            }
        } else if *self.reg_move.value() == 2 && !self.mutator_request() {
            let read_out = if *self.reg_pre_gc.value() {
                self.gc_mem.dout_a()
            } else {
                self.reg_bk_reader.value()
            };
            let mark_this = read_out.state == CellState::Unmarked;
            let current_app = self.reg_heap_reader.value();
            if self.more_ptr(current_app) {
                0
            } else {
                if mark_this {
                    get_ptr(&current_app[*self.reg_app_idx.value()])
                } else {
                    *self.reg_work_head.value()
                }
            }
        } else {
            *self.reg_work_on.value()
        }
    }

    /// whether there is a mutator request
    fn mutator_request(&self) -> bool {
        if self.input.ni_op.is_some() || self.input.claim_active { return true; }
        match self.reg_collector.value() {
            // MARK state ignores deallocate requests
            CollectorState::Mark => self.addr_out_fire() || self.feedback_fire(),
            _ => self.addr_out_fire() || self.input.deallocate_valid || self.feedback_fire(),
        }
    }

    fn free_len_minus_one(&mut self) {
        self.reg_free_len.connect(&(*self.reg_free_len.value() - 1));
    }

    fn free_len_plus_one(&mut self) {
        self.reg_free_len.connect(&(*self.reg_free_len.value() + 1));
    }

    fn work_len_minus_one(&mut self) {
        self.reg_work_len.connect(&(*self.reg_work_len.value() - 1));
    }

    fn work_len_plus_one(&mut self) {
        self.reg_work_len.connect(&(*self.reg_work_len.value() + 1));
    }

    /// stolen from `reducer.rs`
    fn more_ptr<const N: usize>(&self, app: &[Atom; N]) -> bool {
        let idx = *self.reg_app_idx.value() + 1;
        app.iter()
            .skip(idx)
            .any(|a| is_ptr(a) && !self.gc_cache.contains(&get_ptr(a)))
    }

    /// stolen from `reducer.rs`
    fn find_ptr<const N: usize>(&self, app: &[Atom; N]) -> usize {
        let idx = *self.reg_app_idx.value() + 1;
        idx + app
            .iter()
            .skip(idx)
            .position(|a| is_ptr(a) && !self.gc_cache.contains(&get_ptr(a)))
            .unwrap()
    }

    fn mark_read(&mut self, addr: usize) {
        if self.stat_detail_lv >= DLV_GC {
            if self.gc_cache.contains(&addr) {
                self.stat.cache_hit += 1;
            } else {
                self.stat.cache_miss += 1;
            }
        }
        self.gc_mem.read_a(addr);
        // self.gc_cache.push(addr);
    }

    fn consume_worklist(&mut self) {
        if *self.reg_work_len.value() == 0 {
            // pre read for SWEEP
            self.reg_sweeper.connect(&0);
            self.gc_mem.read_a(0);
            self.reg_pre_gc.connect(&true);
            self.reg_collector.connect(&CollectorState::Sweep);
        } else {
            // this is the ONLY operation to reduce worklist length
            let w_head: usize = if *self.reg_work_drawed.value() {
                self.gc_mem.dout_a().ptr
            } else {
                *self.reg_work_head.value()
            };
            // println!("marking: {}", w_head);
            self.gc_mem.write_a(w_head, no_ptr_cell(CellState::Marked));
            // self.gc_cache.push(w_head);
            self.reg_work_drawed.connect(&true); // next head will be read out by write_a
            self.work_len_minus_one();
            self.reg_work_on.connect(&w_head);
            self.reg_move.connect(&1);
            self.reg_app_idx.connect(&0);
        }
    }

    fn issue_root_read(&mut self, addr: usize, remote: bool) {
        self.gc_mem.read_a(addr);
        if remote { self.remote_ref_counts.read(addr); }
        self.reg_remote_scan_addr.connect(&addr);
        self.root_read_pending.connect(&true);
    }

    fn step_idle(&mut self) {
        if !self.mutator_request() && *self.reg_free_len.value() <= self.const_gc_threshold {
            self.reg_collector.connect(&CollectorState::Root);
            self.reg_work_head.connect(&0);
            self.reg_work_len.connect(&0);
            self.reg_sweeper.connect(&0);
            self.reg_monitor_idx.connect(&0);
            let remote = self.const_sweep_from == 0;
            self.reg_root_stage.connect(&if remote { RootStage::RemoteRefs } else { RootStage::Program });
            self.issue_root_read(0, remote);
        }
    }

    fn finish_root_phase(&mut self) {
        self.reg_collector.connect(&CollectorState::Mark);
        self.reg_move.connect(&0);
        self.reg_pre_gc.connect(&false);
        self.root_read_pending.connect(&false);
        self.gc_cache.flush();
    }

    fn step_root(&mut self) {
        // A mutator request may occupy A (free list) and/or change the tag
        // on B. Invalidate the pending tag result; re-read the SAME address
        // once both ports are available. No hidden tag lookup or stale data.
        if self.mutator_request() {
            self.root_read_pending.connect(&false);
            return;
        }
        let remote = *self.reg_root_stage.value() == RootStage::RemoteRefs;
        let addr = *self.reg_remote_scan_addr.value();
        if !*self.root_read_pending.value() {
            self.issue_root_read(addr, remote);
            return;
        }
        let root = !remote || *self.remote_ref_counts.dout() != 0 || self.temporary_pinned(addr);
        if root && self.gc_mem.dout_a().state == CellState::Unmarked {
            self.push_to_worklist(addr, *self.reg_work_head.value());
            self.work_len_plus_one();
        }
        // One tag read (and one RC read in the remote scan) can overlap
        // appending the preceding root on bookkeeping port B.
        if remote {
            if addr + 1 < self.const_heap_size {
                self.issue_root_read(addr + 1, true);
            } else {
                self.finish_root_phase();
            }
        } else if addr + 1 < self.const_sweep_from {
            self.issue_root_read(addr + 1, false);
        } else {
            // Program roots need not be visited again: the prefix is rooted.
            if self.const_sweep_from < self.const_heap_size {
                self.reg_root_stage.connect(&RootStage::RemoteRefs);
                self.issue_root_read(self.const_sweep_from, true);
            } else {
                self.finish_root_phase();
            }
        }
    }

    fn step_mark(&mut self) {
        if self.stat_detail_lv >= DLV_GC && !self.mutator_request() {
            self.stat.mark_cycles += 1;
            self.stat.mark_cycles_move[*self.reg_move.value() as usize] += 1;
        }
        // ========== defaults (update regs from previous demands) ==========
        self.reg_pre_gc.connect(&false);
        if *self.reg_pre_gc.value() {
            self.reg_bk_reader.connect(self.gc_mem.dout_a());
        }

        // ========== move-0 logic (pop a node from worklist) ==========
        if *self.reg_move.value() == 0 && !self.mutator_request() {
            self.consume_worklist();
        }

        // ========== move-1 logic (wait until main heap read success) ==========
        // TODO heap read does not have to sync with no-mutator-req
        if *self.reg_move.value() == 1 && self.input.heap_read_valid && !self.mutator_request() {
            // println!(
            //     // useful MARK log
            //     "work on: {} | app: {:?} | worklist len: {}",
            //     self.reg_work_on.value(),
            //     self.input.heap_read_bits,
            //     self.reg_work_len.value()
            // );

            // let real_worklist_head: usize = if *self.reg_work_drawed.value() {
            //     self.gc_mem.dout_a().ptr
            // } else {
            //     *self.reg_work_head.value()
            // };
            // let mut fl: Vec<usize> = Vec::new();

            // for i in 0..*self.reg_work_len.value() {
            //     if i == 0 {
            //         fl.push(real_worklist_head);
            //     } else {
            //         let fst = fl.last().unwrap();
            //         assert!(self.gc_mem.ram[*fst].state == CellState::WorkList);
            //         fl.push(self.gc_mem.ram[*fst].ptr);
            //     }
            // }
            // println!("worklist at this point: {:?}", fl);
            ///////////////////////////////////////////////
            let in_app = &self.input.heap_read_bits;
            // splition of move-0 and move-1 is needed because mutator requests can modify worklist
            if in_app.iter().any(is_ptr) {
                self.reg_heap_reader.connect(in_app);
                self.reg_move.connect(&2);
                // pre read for move-2
                let found = in_app.iter().position(is_ptr).unwrap();
                // println!("go to move-2, read on: {}", get_ptr(&in_app[found]));
                self.mark_read(get_ptr(&in_app[found]));
                // self.gc_mem.read_a(get_ptr(&in_app[found]));
                self.reg_app_idx.connect(&found);
                self.reg_pre_gc.connect(&true);
            } else {
                self.consume_worklist();
            }
        }

        // ========== move-2 logic (push one, read one) ==========
        if *self.reg_move.value() == 2 && !self.mutator_request() {
            let read_out = if *self.reg_pre_gc.value() {
                self.gc_mem.dout_a()
            } else {
                self.reg_bk_reader.value()
            };
            let current_app = self.reg_heap_reader.value();
            let mark_this = read_out.state == CellState::Unmarked;
            if mark_this {
                // push it to worklist
                self.push_to_worklist(
                    get_ptr(&current_app[*self.reg_app_idx.value()]),
                    *self.reg_work_head.value(),
                );
                self.work_len_plus_one();
            }

            let current_app = self.reg_heap_reader.value();
            if self.more_ptr(current_app) {
                // read the next PTR
                let found = self.find_ptr(current_app);
                self.mark_read(get_ptr(&current_app[found]));
                self.reg_app_idx.connect(&found);
                self.reg_pre_gc.connect(&true);
            } else if self
                .reg_monitors
                .value()
                .iter()
                .skip(*self.reg_monitor_idx.value())
                .any(|r| r.0)
            {
                // if there is a monitor yet to be handled, put it in reader and use move-2 logic
                let pick_monitor = self
                    .reg_monitors
                    .value()
                    .iter()
                    .skip(*self.reg_monitor_idx.value())
                    .position(|r| r.0)
                    .unwrap()
                    + *self.reg_monitor_idx.value();
                // self.reg_monitors.input[pick_monitor].0 = false;
                self.reg_monitor_idx.connect(&(pick_monitor + 1));
                let monitor_app = &self.reg_monitors.input[pick_monitor].1;
                if is_ptr(&monitor_app[0]) {
                    self.reg_pre_gc.connect(&true);
                    self.gc_mem.read_a(get_ptr(&monitor_app[0]));
                } else {
                    self.reg_pre_gc.connect(&false);
                    self.reg_bk_reader.connect(&no_ptr_cell(CellState::Marked));
                }
                self.reg_heap_reader.connect(monitor_app);
                self.reg_app_idx.connect(&0);
                self.reg_move.connect(&2);
            } else {
                // go back to move-0, handle the next worklist node
                if mark_this {
                    let w_head = get_ptr(&current_app[*self.reg_app_idx.value()]);
                    self.gc_mem.write_a(w_head, no_ptr_cell(CellState::Marked));
                    self.gc_mem.input.port_b.is_write = false;
                    // self.gc_cache.push(w_head);
                    self.reg_work_head
                        .connect(&self.reg_work_head.value().clone());
                    self.reg_work_len
                        .connect(&self.reg_work_len.value().clone());
                    self.reg_work_on.connect(&w_head);
                    self.reg_move.connect(&1);
                    self.reg_app_idx.connect(&0);
                } else if *self.reg_work_len.value() == 0 {
                    // pre read for SWEEP
                    self.reg_sweeper.connect(&0);
                    self.gc_mem.read_a(0);
                    self.reg_pre_gc.connect(&true);
                    self.reg_collector.connect(&CollectorState::Sweep);
                } else {
                    let w_head = *self.reg_work_head.value();
                    self.gc_mem.write_a(w_head, no_ptr_cell(CellState::Marked));
                    // self.gc_cache.push(w_head);
                    self.reg_work_drawed.connect(&true); // next head will be read out by write_a
                    self.work_len_minus_one();
                    self.reg_work_on.connect(&w_head);
                    self.reg_move.connect(&1);
                    self.reg_app_idx.connect(&0);
                }
            }
        }
    }

    fn step_sweep(&mut self) -> Result<(), String> {
        // ========== defaults (update regs from previous demands) ==========
        self.reg_pre_gc.connect(&false);
        if *self.reg_pre_gc.value() {
            self.reg_bk_reader.connect(self.gc_mem.dout_a());
        }

        // ========== sweep logic (push one, read one) ==========
        if !self.mutator_request() {
            let read_out = if *self.reg_pre_gc.value() {
                self.gc_mem.dout_a()
            } else {
                self.reg_bk_reader.value()
            };

            // if *self.reg_sweeper.value() == 156 {
            //     println!("sweep on 156: {:?}", self.gc_mem.ram[156]);
            // }

            // NOTE all cells below const_mark_from will be marked due to ROOT
            if read_out.state == CellState::Marked {
                // recover as Unmarked
                // self.gc_mem
                // .write_b(*self.reg_sweeper.value(), no_ptr_cell(CellState::Unmarked));
                self.gc_mem
                    .write_b(*self.reg_sweeper.value(), no_ptr_cell(CellState::Unmarked));
                // if *self.reg_sweeper.value() == 156 {
                //     println!("recover 156 as Unmarked");
                // }
            } else if read_out.state == CellState::Unmarked && !self.temporary_pinned(*self.reg_sweeper.value()) {
                // push it to freelist
                let old_head: usize = if *self.reg_free_drawed.value() {
                    self.gc_mem.dout_a().ptr
                } else {
                    *self.reg_free_head.value()
                };
                self.push_to_freelist(*self.reg_sweeper.value(), old_head, false);
                self.free_len_plus_one();
                // if *self.reg_sweeper.value() == 433 {
                //     println!("pushing 433 to freelist!, old head: {}", old_head);
                // }
                // Zero is a valid heap address on an initially empty PE.
                if self.const_sweep_from > 0 && old_head == 0 {
                    println!("old head is 0 when pushing to freelist!");
                }
            } else if read_out.state == CellState::WorkList {
                return Err("Broken WorkList! addr: {}".to_string()); // p_anic!("Broken WorkList! addr: {}", *self.reg_sweeper.value());
            }

            if *self.reg_sweeper.value() < self.const_heap_size - 1 {
                // sweep next cell
                let next = self.reg_sweeper.value() + 1;
                self.reg_sweeper.connect(&next);
                self.gc_mem.read_a(next);
                self.reg_pre_gc.connect(&true);
            } else {
                // go back to IDLE
                self.reg_collector.connect(&CollectorState::Idle);
            }
        }
        Ok(())
    }
}

impl HwModule for GbgCollector {
    fn update_local(&mut self) -> Result<(), String> {
        self.monitor_dirty = [false; MAX_THREADS];
        if *self.reg_collector.value() != CollectorState::Mark {
            // if self.input.monitor_unset_valid {
            //     self.reg_monitors.input[self.input.monitor_unset] = (false, Default::default());
            // }
            if self.input.monitor_big_drf_valid {
                self.monitor_dirty[self.input.monitor_big_drf_stk] = true;
                self.reg_monitors.input[self.input.monitor_big_drf_stk] = {
                    let mut app: [Atom; APP_LENGTH] = self.reg_monitors.value()
                        [self.input.monitor_big_drf_stk]
                        .1
                        .clone();
                    app[0] = self.input.monitor_big_drf_bits.clone();
                    (true, app)
                }
            }
            if self.input.monitor_valid {
                self.monitor_dirty[self.input.monitor_bits.stack_idx as usize] = true;
                self.reg_monitors.input[self.input.monitor_bits.stack_idx as usize] =
                    (true, self.input.monitor_bits.load.clone());
            }
        }

        let real_freelist_head: usize = if *self.reg_free_drawed.value() {
            self.gc_mem.dout_a().ptr
        } else {
            *self.reg_free_head.value()
        };
        let real_worklist_head: usize = if *self.reg_work_drawed.value() {
            self.gc_mem.dout_a().ptr
        } else {
            *self.reg_work_head.value()
        };
        // if real_freelist_head == 16 {
        //     println!(
        //         "real_freelist_head == 16-{:?}, read from: {}-{:?}, state: {:?}, len: {}, sweep: {}",
        //         self.gc_mem.ram[16],
        //         self.gc_mem.input.port_a.addr,
        //         self.gc_mem.ram[self.gc_mem.input.port_a.addr],
        //         self.reg_collector.value(),
        //         self.reg_free_len.value(),
        //         self.reg_sweeper.value(),
        //     );
        // }
        self.gc_mem.input.default_input();

        self.reg_free_drawed.connect(&false);
        self.reg_free_head.connect(&real_freelist_head);
        self.reg_work_drawed.connect(&false);
        self.reg_work_head.connect(&real_worklist_head);

        if self.immediate_reclaim() {
            if self.addr_out_fire() {
                self.gc_mem
                    .write_a(self.input.deallocate_bits, no_ptr_cell(CellState::FreeList));
            } else {
                self.push_to_freelist(self.input.deallocate_bits, real_freelist_head, true);
                self.free_len_plus_one();
            }
        } else {
            if self.addr_out_fire() {
                self.reg_free_drawed.connect(&true);
                self.gc_mem.read_a(real_freelist_head); // NOTE it's still a free addr
                self.free_len_minus_one();
            } else {
                /* nothing to do */
            }
        }

        if self.feedback_fire() {
            // if self.input.feedback_bits == 175 {
            //     println!(
            //         "feedback {} arrived GC, state: {:?}",
            //         self.input.feedback_bits,
            //         self.reg_collector.value()
            //     );
            // }
            let cell_state = match self.reg_collector.value() {
                CollectorState::Idle | CollectorState::Root => CellState::Unmarked,
                CollectorState::Mark => CellState::WorkList,
                CollectorState::Sweep => {
                    if self.input.feedback_bits < *self.reg_sweeper.value() {
                        CellState::Unmarked
                    } else {
                        CellState::Marked
                    }
                }
            };
            if cell_state == CellState::WorkList {
                // if self.input.feedback_bits == 156 {
                //     println!(
                //         "feedback: add {} to worklist, 156: {:?}",
                //         self.input.feedback_bits, self.gc_mem.ram[156]
                //     );
                //     let mut fl: Vec<usize> = Vec::new();
                //     fl.push(real_freelist_head);
                //     for _ in 0..*self.reg_free_len.value() {
                //         let fst = fl.last().unwrap();
                //         assert!(self.gc_mem.ram[*fst].state == CellState::FreeList);
                //         fl.push(self.gc_mem.ram[*fst].ptr);
                //     }
                //     println!("freelist at this point: {:?}", fl);
                // }
                self.reg_work_head.connect(&self.input.feedback_bits);
                self.work_len_plus_one();
            }
            self.gc_mem.write_b(
                self.input.feedback_bits,
                GCCell {
                    state: cell_state,
                    ptr: real_worklist_head,
                },
            );
        }

        // Start a pin lookup only if the FIFO head cannot yet be consumed.
        // No background sweep can advance while such a request is pending.
        self.remote_pins.input.default_input();
        if self.input.deallocate_valid && !self.deallocate_ready() {
            self.remote_pins.read_a(self.input.deallocate_bits);
            self.dealloc_probe = Some(self.input.deallocate_bits);
        } else {
            self.dealloc_probe = None;
        }

        // NI allocation shares the bookkeeping write port with allocation feedback.
        // The core grants only when that feedback stream is empty. RC RMW is
        // separate clocked read and write requests; Root scan owns the RC RAM outside Idle.
        self.remote_ref_counts.input.default_input();
        if let Some(op) = self.input.ni_op {
            let state = self.reg_collector.value().clone();
            match op {
                NiGcOp::Allocate { addr, incoming } => {
                    if self.feedback_fire() { return Err("NI/GC feedback collision".into()); }
                    // The address comes from the exclusive free-address grant.
                    if incoming {
                        if state != CollectorState::Idle { return Err("reservation RC write outside Idle".into()); }
                        self.remote_ref_counts.write(addr, 1);
                        self.remote_pins.write_b(addr, true);
                        self.has_remote_pins = true;
                    }
                    match state {
                        CollectorState::Root | CollectorState::Mark => {
                            self.push_to_worklist(addr, real_worklist_head);
                            self.work_len_plus_one();
                        }
                        CollectorState::Sweep if addr >= *self.reg_sweeper.value() =>
                            self.gc_mem.write_b(addr, no_ptr_cell(CellState::Marked)),
                        _ => self.gc_mem.write_b(addr, no_ptr_cell(CellState::Unmarked)),
                    }
                }
                NiGcOp::ReadRc(addr) => {
                    if state != CollectorState::Idle { return Err("RC read outside Idle".into()); }
                    self.remote_ref_counts.read(addr);
                }
                NiGcOp::WriteRc { addr, count } => {
                    if state != CollectorState::Idle { return Err("RC write outside Idle".into()); }
                    self.remote_ref_counts.write(addr, count);
                    self.remote_pins.write_b(addr, count != 0);
                    self.has_remote_pins |= count != 0;
                }
            }
        }

        // Pin lookup and mirror update may coincide. Explicit registered
        // forwarding makes the result independent of FPGA RAM collision mode.
        self.dealloc_pin_bypass = None;
        if self.remote_pins.input.port_a.enable && self.remote_pins.input.port_b.enable
            && self.remote_pins.input.port_a.addr == self.remote_pins.input.port_b.addr
        {
            self.dealloc_pin_bypass = Some(self.remote_pins.input.port_b.din);
            self.remote_pins.input.port_a.enable = false;
        }

        // background GC work
        match self.reg_collector.value() {
            CollectorState::Idle => self.step_idle(),
            CollectorState::Root => self.step_root(),
            CollectorState::Mark => self.step_mark(),
            CollectorState::Sweep => self.step_sweep()?,
        }

        // If mutator bookkeeping writes change the address of a stalled
        // Mark/Sweep tag lookup, forward the new tag into the existing
        // response register. This replaces the former asynchronous recheck.
        if self.mutator_request() && self.gc_mem.input.port_b.enable
            && self.gc_mem.input.port_b.is_write
        {
            let pending = match self.reg_collector.value() {
                CollectorState::Mark if *self.reg_move.value() == 2 => {
                    let atom = &self.reg_heap_reader.value()[*self.reg_app_idx.value()];
                    if is_ptr(atom) { Some(get_ptr(atom)) } else { None }
                }
                CollectorState::Sweep => Some(*self.reg_sweeper.value()),
                _ => None,
            };
            if pending == Some(self.gc_mem.input.port_b.addr) {
                self.reg_bk_reader.connect(&self.gc_mem.input.port_b.din.clone());
            }
        }

        if self.stat_detail_lv >= DLV_GC {
            if *self.reg_collector.value() == CollectorState::Idle
                && self.reg_collector.input == CollectorState::Root
            {
                self.stat.gc_rounds += 1;
            }
        }

        // print!("collector: {:?}", self.reg_collector.value());
        // let look_at = 175;
        // if self.addr_out_fire() && self.addr_out_bits() == look_at {
        //     println!(
        //         "emit {} as free addr!, {:?}, state: {:?}, dout: {}, reg_head: {}, dealloc: {}, sweep {}",
        //         look_at,
        //         self.gc_mem.ram[look_at],
        //         self.reg_collector.value(),
        //         self.gc_mem.dout_a().ptr,
        //         self.reg_free_head.value(),
        //         self.input.deallocate_bits,
        //         self.reg_sweeper.value()
        //     );
        // }
        // Only PEs with an initial program image reserve address zero.
        if self.const_sweep_from > 0 && self.addr_out_fire() && self.addr_out_bits() == 0 {
            println!(
                "emit 0 as free addr!, state: {:?}, dout: {}, reg_head: {}, dealloc: {}, sweep {}",
                self.reg_collector.value(),
                self.gc_mem.dout_a().ptr,
                self.reg_free_head.value(),
                self.input.deallocate_bits,
                self.reg_sweeper.value()
            );
        }
        Ok(())
    }

    fn update_stat(&mut self) -> std::result::Result<(), std::string::String> {
        // println!(
        //     "collector state: {:?}, worklist len: {}, worklist head: {}, freelist len: {}, freelist head: {}, monitor idx: {}",
        //     self.reg_collector.value(),
        //     self.reg_work_len.value(),
        //     self.reg_work_head.input,
        //     self.reg_free_len.value(),
        //     self.reg_free_head.input,
        //     self.reg_monitor_idx.value()
        // );

        if self.addr_out_fire() {
            self.stat.allocations += 1;
        }

        Ok(if self.stat_detail_lv >= DLV_GC1 {
            if self.immediate_reclaim() {
                self.stat.immediate_reuse += 1;
            }

            if self.feedback_fire() {
                self.stat.feedbacks += 1;
                if self.deallocate_fire() || self.addr_out_fire() {
                    self.stat.feedbacks_shadowed += 1;
                }
            }

            self.stat.m_request_per_cycle.push(self.mutator_request());

            self.stat.free_len.push(*self.reg_free_len.value());
            self.stat.work_len.push(*self.reg_work_len.value());
        })
    }

    fn tick_children(&mut self) -> std::result::Result<(), std::string::String> {
        self.reg_collector.tick()?;
        self.gc_mem.tick()?;
        self.remote_ref_counts.tick()?;
        self.remote_pins.tick()?;
        self.reg_root_stage.tick()?;
        self.reg_remote_scan_addr.tick()?;
        self.root_read_pending.tick()?;
        self.reg_free_head.tick()?;
        self.reg_work_head.tick()?;
        self.reg_free_drawed.tick()?;
        self.reg_work_drawed.tick()?;
        self.reg_free_len.tick()?;
        self.reg_work_len.tick()?;
        self.reg_sweeper.tick()?;
        self.reg_bk_reader.tick()?;
        self.reg_heap_reader.tick()?;
        self.reg_pre_gc.tick()?;
        self.reg_move.tick()?;
        self.reg_work_on.tick()?;
        self.reg_app_idx.tick()?;
        // Only monitor slots assigned during this edge can differ from
        // their current values. The input bank is private and all writers
        // above mark their slots. Preserve full-bank clocking in the oracle.
        if crate::hardware::common::comb_cache::enabled() {
            for (idx, dirty) in self.monitor_dirty.iter().enumerate() {
                if *dirty { self.reg_monitors.commit_slot(idx); }
            }
        } else {
            self.reg_monitors.tick()?;
        }
        self.reg_monitor_idx.tick()?;
        Ok(())
    }
}

#[cfg(test)]
mod spark_reclamation_tests {
    use super::*;

    #[test]
    fn empty_heap_can_emit_address_zero() {
        let mut fellow = GbgCollector::new(32, 0, 0.0).init_freelist();
        let mut main = GbgCollector::new(32, 3, 0.0).init_freelist();
        fellow.input.addr_out_ready = true;
        main.input.addr_out_ready = true;
        assert!(fellow.addr_out_fire());
        assert!(main.addr_out_fire());
        assert_eq!(fellow.addr_out_bits(), 0);
        assert_eq!(main.addr_out_bits(), 3);
        fellow.tick().unwrap();
        main.tick().unwrap();
        assert_eq!(fellow.addr_out_bits(), 1);
        assert_eq!(main.addr_out_bits(), 4);
    }

    #[test]
    fn immediate_reclamation_notifies_spark_pool() {
        let mut gc = GbgCollector::new(32, 1, 0.0).init_freelist();
        // Model an allocated cell by removing it from the free-list chain.
        gc.gc_mem.ram[11].ptr = 13;
        gc.gc_mem.ram[12].state = CellState::Unmarked;
        gc.reg_free_len.connect(&30);
        gc.reg_free_len.tick().unwrap();
        gc.input.deallocate_valid = true;
        gc.input.deallocate_bits = 12;
        assert_eq!(gc.spark_reclaim_addr(), Some(12));
        gc.tick().unwrap();
        assert_eq!(gc.gc_mem.ram[12].state, CellState::FreeList);
    }

    #[test]
    fn immediate_reclamation_invalidates_a_queued_hint() {
        use super::super::spark_pool::SparkPool;
        let mut gc = GbgCollector::new(32, 1, 0.0).init_freelist();
        gc.gc_mem.ram[11].ptr = 13;
        gc.gc_mem.ram[12].state = CellState::Unmarked;
        gc.reg_free_len.connect(&30);
        gc.reg_free_len.tick().unwrap();

        let mut pool = SparkPool::<4>::new(32);
        pool.input.offer_valid = true;
        pool.input.offer_bits = Atom::Ptr(12, false, false);
        pool.tick().unwrap();
        assert_eq!(pool.front_candidate(), Some(12));

        gc.input.deallocate_valid = true;
        gc.input.deallocate_bits = 12;
        let reclaim = gc.spark_reclaim_addr();
        assert_eq!(reclaim, Some(12));
        pool.input.offer_valid = false;
        pool.input.unset_valid = reclaim.is_some();
        pool.input.unset_bits = reclaim.unwrap_or(0);
        pool.tick().unwrap();
        gc.tick().unwrap();
        assert_eq!(gc.gc_mem.ram[12].state, CellState::FreeList);
        assert_eq!(pool.front_candidate(), None);
    }

    #[test]
    fn sweep_notifies_only_for_unmarked_cells() {
        let mut gc = GbgCollector::new(32, 1, 0.0).init_freelist();
        gc.reg_collector.connect(&CollectorState::Sweep);
        gc.reg_collector.tick().unwrap();
        gc.reg_sweeper.connect(&12);
        gc.reg_sweeper.tick().unwrap();
        gc.gc_mem.ram[11].ptr = 13;
        gc.gc_mem.ram[12].state = CellState::Unmarked;
        gc.reg_free_len.connect(&30);
        gc.reg_free_len.tick().unwrap();
        gc.reg_bk_reader.connect(&no_ptr_cell(CellState::Unmarked));
        gc.reg_bk_reader.tick().unwrap();
        assert_eq!(gc.spark_reclaim_addr(), Some(12));
        // A mutator request delays sweep and therefore its notification.
        gc.input.addr_out_ready = true;
        assert_eq!(gc.spark_reclaim_addr(), None);
        gc.input.addr_out_ready = false;
        gc.reg_bk_reader.connect(&no_ptr_cell(CellState::Marked));
        gc.reg_bk_reader.tick().unwrap();
        assert_eq!(gc.spark_reclaim_addr(), None);
    }

    #[test]
    fn sweep_reclamation_invalidates_a_queued_hint() {
        use super::super::spark_pool::SparkPool;
        let mut gc = GbgCollector::new(32, 1, 0.0).init_freelist();
        gc.gc_mem.ram[11].ptr = 13;
        gc.gc_mem.ram[12].state = CellState::Unmarked;
        gc.reg_free_len.connect(&30);
        gc.reg_free_len.tick().unwrap();
        gc.reg_collector.connect(&CollectorState::Sweep);
        gc.reg_collector.tick().unwrap();
        gc.reg_sweeper.connect(&12);
        gc.reg_sweeper.tick().unwrap();
        gc.reg_bk_reader.connect(&no_ptr_cell(CellState::Unmarked));
        gc.reg_bk_reader.tick().unwrap();

        let mut pool = SparkPool::<4>::new(32);
        pool.input.offer_valid = true;
        pool.input.offer_bits = Atom::Ptr(12, false, false);
        pool.tick().unwrap();
        assert_eq!(pool.front_candidate(), Some(12));

        let reclaim = gc.spark_reclaim_addr();
        assert_eq!(reclaim, Some(12));
        pool.input.offer_valid = false;
        pool.input.unset_valid = reclaim.is_some();
        pool.input.unset_bits = reclaim.unwrap_or(0);
        pool.tick().unwrap();
        gc.tick().unwrap();
        assert_eq!(gc.gc_mem.ram[12].state, CellState::FreeList);
        assert_eq!(pool.front(), Some(Atom::Ptr(12, false, false)));
        assert_eq!(pool.front_candidate(), None);
    }

    #[test]
    fn mark_has_no_spark_root_barrier() {
        let gc = GbgCollector::new(32, 1, 0.0).init_freelist();
        assert_eq!(gc.spark_reclaim_addr(), None);
    }
}

#[cfg(test)]
mod remote_ref_root_tests {
    use super::*;
    use std::collections::HashSet;

    fn run_root_phase(gc: &mut GbgCollector) {
        // The first tick enters Root from Idle.
        gc.tick().unwrap();
        assert_eq!(*gc.reg_collector.value(), CollectorState::Root);
        let mut cycles = 0;
        while *gc.reg_collector.value() == CollectorState::Root {
            gc.tick().unwrap();
            cycles += 1;
            assert!(cycles < 128, "root scan did not finish");
        }
        assert_eq!(*gc.reg_collector.value(), CollectorState::Mark);
    }

    fn worklist(gc: &GbgCollector) -> Vec<usize> {
        let mut nodes = Vec::new();
        let mut seen = HashSet::new();
        let mut addr = *gc.reg_work_head.value();
        for _ in 0..*gc.reg_work_len.value() {
            assert!(seen.insert(addr), "duplicate/cyclic GC worklist node {addr}");
            assert_eq!(gc.gc_mem.ram[addr].state, CellState::WorkList);
            nodes.push(addr);
            addr = gc.gc_mem.ram[addr].ptr;
        }
        nodes
    }

    #[test]
    fn remote_reference_counts_initialise_to_zero() {
        let mut gc = GbgCollector::new(16, 2, 1.0).init_freelist();
        for address in [0, 1, 5, 15] {
            gc.remote_ref_counts.read(address);
            gc.remote_ref_counts.tick().unwrap();
            assert_eq!(*gc.remote_ref_counts.dout(), 0);
        }
        run_root_phase(&mut gc);
        assert_eq!(worklist(&gc).len(), 2); // only the program image
    }

    #[test]
    fn remote_rc_root_scan_adds_live_cells_once_without_duplicating_program_roots() {
        let mut gc = GbgCollector::new(12, 3, 1.0).init_freelist();
        // Reserve 5 and 8 as allocated cells (remove both from the free chain).
        gc.gc_mem.ram[4].ptr = 6;
        gc.gc_mem.ram[7].ptr = 9;
        gc.gc_mem.ram[5].state = CellState::Unmarked;
        gc.gc_mem.ram[8].state = CellState::Unmarked;
        gc.reg_free_len.connect(&7);
        gc.reg_free_len.tick().unwrap();

        // Test-only memory image: no runtime increment/decrement protocol yet.
        let mut counts = vec![0u16; 12];
        counts[0] = 1; // already a permanent root
        counts[1] = 2; // already a permanent root
        counts[5] = 1;
        counts[8] = u16::MAX; // any nonzero count qualifies
        gc.remote_ref_counts.image(&counts);
        gc.remote_pins.image(&counts.iter().map(|&c| c != 0).collect());
        gc.has_remote_pins = counts.iter().any(|&c| c != 0);

        run_root_phase(&mut gc);
        let roots = worklist(&gc);
        assert_eq!(roots.len(), 5);
        assert_eq!(roots.iter().copied().collect::<HashSet<_>>(),
                   HashSet::from([0, 1, 2, 5, 8]));
    }

    #[test]
    fn root_scan_stall_reissues_tag_and_rc_read() {
        let mut gc = GbgCollector::new(8, 1, 1.0).init_freelist();
        gc.gc_mem.ram[2].ptr = 4; // remove allocated address 3
        gc.gc_mem.ram[3].state = CellState::Unmarked;
        gc.reg_free_len.connect(&6);
        gc.reg_free_len.tick().unwrap();
        let mut counts = vec![0u16; 8];
        counts[3] = 2;
        gc.remote_ref_counts.image(&counts);
        gc.remote_pins.image(&counts.iter().map(|&c| c != 0).collect());
        gc.has_remote_pins = counts.iter().any(|&c| c != 0);

        gc.tick().unwrap(); // Idle -> Root
        gc.tick().unwrap(); // consume program root 0, schedule read(1)
        for _ in 0..2 {
            gc.tick().unwrap(); // consume counts[1..2]
        }
        assert_eq!(*gc.reg_root_stage.value(), RootStage::RemoteRefs);
        assert_eq!(*gc.reg_remote_scan_addr.value(), 3);
        let len = *gc.reg_work_len.value();
        gc.input.addr_out_ready = true; // mutator takes priority over scan
        gc.tick().unwrap();
        assert_eq!(*gc.reg_remote_scan_addr.value(), 3);
        assert_eq!(*gc.reg_work_len.value(), len);
        gc.input.addr_out_ready = false;
        gc.tick().unwrap(); // re-issue tag + RC read for address 3
        assert_eq!(*gc.reg_work_len.value(), len);
        gc.tick().unwrap(); // consume count[3] exactly once
        assert_eq!(*gc.reg_work_len.value(), len + 1);
        while *gc.reg_collector.value() == CollectorState::Root {
            gc.tick().unwrap();
        }
        assert_eq!(worklist(&gc), vec![3, 0]);
    }

    #[test]
    fn remote_rc_root_survives_mark_and_sweep_without_local_reachability() {
        let mut gc = GbgCollector::new(8, 1, 1.0).init_freelist();
        gc.gc_mem.ram[2].ptr = 4; // remove cell 3 from free chain
        gc.gc_mem.ram[3].state = CellState::Unmarked;
        gc.reg_free_len.connect(&6);
        gc.reg_free_len.tick().unwrap();
        let mut counts = vec![0u16; 8];
        counts[3] = 1;
        gc.remote_ref_counts.image(&counts);
        gc.remote_pins.image(&counts.iter().map(|&c| c != 0).collect());
        gc.has_remote_pins = counts.iter().any(|&c| c != 0);
        run_root_phase(&mut gc);
        assert_eq!(worklist(&gc), vec![3, 0]);

        // Both roots are Apps without child pointers. Supply a valid read
        // response whenever the collector asks DHeap for a heap App.
        gc.input.heap_read_valid = true;
        gc.input.heap_read_bits = Default::default();
        let mut cycles = 0;
        while *gc.reg_collector.value() != CollectorState::Idle {
            gc.tick().unwrap();
            cycles += 1;
            assert!(cycles < 128, "GC round did not finish");
        }
        assert_eq!(gc.gc_mem.ram[3].state, CellState::Unmarked);
        assert_eq!(gc.gc_mem.ram[4].state, CellState::FreeList);
    }
}

#[cfg(test)]
mod fish_gc_barrier_tests {
    use super::*;

    #[test]
    fn clocked_rc_read_write_holds_idle_and_prevents_reclaim() {
        let mut gc = GbgCollector::new(16, 3, 1.0).init_freelist();
        gc.input.claim_active = true;
        gc.input.ni_op = Some(NiGcOp::ReadRc(2));
        gc.tick().unwrap();
        assert_eq!(gc.rc_read_data(), 0);
        assert!(gc.is_idle());
        gc.input.ni_op = Some(NiGcOp::WriteRc { addr: 2, count: gc.rc_read_data() + 1 });
        gc.tick().unwrap();
        assert_eq!(gc.remote_count(2), 1);
        assert!(gc.is_idle());
        gc.input.ni_op = None;
        gc.input.claim_active = false;
        gc.input.deallocate_valid = true;
        gc.input.deallocate_bits = 2;
        assert_eq!(gc.spark_reclaim_addr(), None);
        assert!(!gc.deallocate_ready());
        gc.tick().unwrap();
        assert!(gc.deallocate_ready());
        assert_eq!(gc.spark_reclaim_addr(), None);
        gc.tick().unwrap();
        assert!(gc.allocated(2));
    }

    #[test]
    fn active_gc_rejects_rc_access() {
        for state in [CollectorState::Root, CollectorState::Mark, CollectorState::Sweep] {
            let mut gc = GbgCollector::new(16, 3, 0.0).init_freelist();
            gc.reg_collector.connect(&state);
            gc.reg_collector.tick().unwrap();
            gc.input.ni_op = Some(NiGcOp::ReadRc(2));
            assert!(gc.tick().is_err());
        }
    }
}

#[cfg(test)]
mod clocked_metadata_collision_tests {
    use super::*;

    #[test]
    fn root_read_retries_after_ni_allocation_to_same_cell() {
        let mut gc = GbgCollector::new(8, 1, 1.0).init_freelist();
        // Model a free address already handed to the allocator, but whose
        // bookkeeping allocation has not yet committed.
        gc.gc_mem.ram[2].ptr = 4;
        gc.reg_free_len = Register::init(6);
        gc.tick().unwrap();
        for _ in 0..3 { gc.tick().unwrap(); }
        assert_eq!(*gc.reg_remote_scan_addr.value(), 3);
        assert!(*gc.root_read_pending.value());
        assert_eq!(*gc.reg_work_len.value(), 1);
        gc.input.temporary_roots = vec![3];
        gc.input.ni_op = Some(NiGcOp::Allocate { addr: 3, incoming: false });
        gc.tick().unwrap();
        assert!(!*gc.root_read_pending.value());
        assert_eq!(*gc.reg_work_len.value(), 2);
        gc.input.ni_op = None;
        gc.tick().unwrap(); // re-read 3
        assert!(*gc.root_read_pending.value());
        gc.tick().unwrap(); // sees WorkList, not old FreeList/Unmarked
        assert_eq!(*gc.reg_work_len.value(), 2);
        for _ in 0..16 {
            if *gc.reg_collector.value() == CollectorState::Mark { break; }
            gc.tick().unwrap();
        }
        assert_eq!(*gc.reg_collector.value(), CollectorState::Mark);
        assert_eq!(*gc.reg_work_len.value(), 2);
        assert_eq!(gc.gc_mem.ram[3].ptr, 0);
    }

    #[test]
    fn feedback_invalidates_buffered_mark_tag_without_async_read() {
        let mut gc = GbgCollector::new(8, 1, 0.0).init_freelist();
        gc.gc_mem.ram[2].ptr = 4;
        gc.gc_mem.ram[3].state = CellState::Unmarked;
        gc.reg_free_len = Register::init(6);
        gc.reg_collector = Register::init(CollectorState::Mark);
        gc.reg_move = Register::init(2);
        let mut app = App::default();
        app[0] = Atom::Ptr(3, false, false);
        gc.reg_heap_reader = Register::init(app);
        gc.reg_bk_reader = Register::init(no_ptr_cell(CellState::Unmarked));
        gc.input.feedback_valid = true;
        gc.input.feedback_bits = 3;
        gc.tick().unwrap();
        assert_eq!(gc.reg_bk_reader.value().state, CellState::WorkList);
        assert_eq!(*gc.reg_work_len.value(), 1);
        gc.input.feedback_valid = false;
        gc.tick().unwrap();
        assert_eq!(*gc.reg_work_len.value(), 0);
        assert_eq!(gc.gc_mem.ram[3].state, CellState::Marked);
        assert_eq!(*gc.reg_work_on.value(), 3);
    }

    #[test]
    fn ni_allocation_at_sweep_cursor_is_not_reclaimed() {
        let mut gc = GbgCollector::new(8, 1, 0.0).init_freelist();
        gc.gc_mem.ram[2].ptr = 4;
        gc.gc_mem.ram[3].state = CellState::Unmarked;
        gc.reg_free_len = Register::init(6);
        gc.reg_collector = Register::init(CollectorState::Sweep);
        gc.reg_sweeper = Register::init(3);
        gc.reg_bk_reader = Register::init(no_ptr_cell(CellState::Unmarked));
        gc.input.ni_op = Some(NiGcOp::Allocate { addr: 3, incoming: false });
        gc.tick().unwrap();
        assert_eq!(*gc.reg_sweeper.value(), 3);
        assert_eq!(gc.reg_bk_reader.value().state, CellState::Marked);
        gc.input.ni_op = None;
        assert_eq!(gc.spark_reclaim_addr(), None);
        gc.tick().unwrap();
        assert_eq!(gc.gc_mem.ram[3].state, CellState::Unmarked);
        assert_eq!(*gc.reg_sweeper.value(), 4);
    }

    #[test]
    fn first_pin_wins_over_optional_immediate_reclamation() {
        let mut gc = GbgCollector::new(8, 4, 0.0).init_freelist();
        gc.input.deallocate_bits = 3;
        gc.input.deallocate_valid = true;
        gc.input.ni_op = Some(NiGcOp::WriteRc { addr: 3, count: 1 });
        assert_eq!(gc.spark_reclaim_addr(), None);
        gc.tick().unwrap();
        assert_eq!(gc.remote_count(3), 1);
        assert!(gc.allocated(3));
    }

    #[test]
    fn pin_read_write_collision_uses_registered_bypass() {
        let mut gc = GbgCollector::new(8, 4, 0.0).init_freelist();
        gc.input.ni_op = Some(NiGcOp::WriteRc { addr: 1, count: 1 });
        gc.tick().unwrap();
        gc.input.deallocate_valid = true;
        gc.input.deallocate_bits = 3;
        gc.input.ni_op = Some(NiGcOp::WriteRc { addr: 3, count: 1 });
        assert!(!gc.deallocate_ready());
        gc.tick().unwrap();
        gc.input.ni_op = None;
        assert!(gc.deallocate_ready());
        assert_eq!(gc.spark_reclaim_addr(), None);
        gc.tick().unwrap();
        assert!(gc.allocated(3));
    }
}

#[test]
fn monitor_slot_commits_match_full_bank_clocking() {
    use crate::hardware::common::comb_cache::without_cache;
    let mut fast = GbgCollector::new(32, 1, 0.0).init_freelist();
    let mut reference = GbgCollector::new(32, 1, 0.0).init_freelist();
    for cycle in 0..12 {
        for gc in [&mut fast, &mut reference] {
            // Cover simultaneous writes to distinct slots, same-slot
            // priority of the spine write, and cycles with no writes.
            gc.input.monitor_big_drf_valid = cycle % 3 == 0;
            gc.input.monitor_big_drf_stk = cycle % MAX_THREADS;
            gc.input.monitor_big_drf_bits = Atom::Ptr(4, false, false);
            gc.input.monitor_valid = cycle % 3 != 2;
            let slot = if cycle % 2 == 0 { cycle % MAX_THREADS }
                       else { (cycle + 1) % MAX_THREADS };
            gc.input.monitor_bits = ActiveApp {
                stack_idx: slot as u8,
                load: [Atom::Int(cycle as i32); APP_LENGTH],
            };
        }
        fast.tick().unwrap();
        without_cache(|| reference.tick()).unwrap();
        assert_eq!(fast.monitors(), reference.monitors());
        assert_eq!(fast.reg_monitors.input, reference.reg_monitors.input);
    }
}
