// Dereference Heap, also handles thread management:
//           +-----------------+
// addr  <-->|    Dereference  |===> out_main
// port_a ==>|                 |
// port_b ==>|       Heap      |===> out_sub
//           +-----------------+

use super::config::*;
use super::program::*;
use crate::hardware::common::memory::DualPortMemStat;
use crate::hardware::common::{DualPortMem, Register, Stack};
use crate::hardware::common::comb_cache::{EdgeMemo, Memo};
use crate::hardware::utils::fire;
use crate::hw_module::{HwInput, HwModule};
use std::cmp::max;
use std::fmt;

#[derive(Default)]
pub struct DrfHeapInput {
    pub start: bool,
    pub ni_lock_a: bool,
    pub ni_probe: Option<usize>,
    pub ni_owns_addr: bool,
    pub ni_install_b: bool,
    pub ni_forward: Option<FrozenApp>,
    pub ni_launch: Option<FrozenApp>,
    pub reserve_thread_zero: bool,
    pub remote_target_shared: bool,
    pub ni_pin_write: Option<(usize, bool)>,
    pub port_a_valid: bool,
    pub port_a_bits: ActiveApp,
    pub port_b_valid: bool,
    pub port_b_bits: FrozenApp,
    pub out_main_ready: bool,
    pub out_sub_ready: bool,
    pub found: bool,
    // GC signals
    pub free_addr: usize,
    pub free_addr_valid: bool,
    pub read_heap_req_valid: bool,
    pub read_heap_req_addr: usize,
}

impl HwInput for DrfHeapInput {}

type StackCell = (bool, usize);
type AddrStack = Stack<StackCell, ADDR_STK_SIZE>;
type FrameRecord = [usize; MAX_THREADS];
type FrameStack = Stack<FrameRecord, FRM_STK_SIZE>;

fn stack_cell_with(cell: Option<&StackCell>, p: impl FnOnce(&StackCell) -> bool) -> bool {
    match cell {
        Some(c) => p(c),
        None => false,
    }
}

fn find_more_dmder(address: usize) -> impl Fn(&AddrStack) -> bool {
    move |s| {
        stack_cell_with(s.top(), |(_, addr)| *addr == address)
            && stack_cell_with(s.second(), |(flag, _)| !*flag)
    }
}

fn find_new_frame(address: usize) -> impl Fn(&AddrStack) -> bool {
    move |s| {
        stack_cell_with(s.top(), |(_, addr)| *addr == address)
            && stack_cell_with(s.second(), |(flag, _)| *flag)
    }
}

fn find_free_stack(s: &AddrStack, target_addr: usize) -> bool {
    s.elements() == 0 || stack_cell_with(s.top(), |(flag, addr)| *flag && *addr == target_addr)
}

/// cancel all the unique PTRs in an app
fn dash_app(app: &App) -> App {
    let mut res = *app;
    for atom in res.iter_mut() {
        if let Atom::Ptr(p, _, false) = atom {
            *atom = Atom::Ptr(*p, false, false);
        }
    }
    res
}

enum HeapPort {
    A,
    B,
}

#[derive(Default, Clone, PartialEq, Debug)]
// FIX: should we fix capitalisation of variant names?
pub enum Stm {
    #[default]
    Idle,
    Whnf,
    Ia,
    Resume,
}

#[derive(Default)]
pub struct DrfHeapStat {
    active_threads: u8,
    pub work_threads: Vec<(u8, u8)>, // (occupied resources, active threads)
    pub busy_per_cycle: Vec<bool>,
    pub holder_contents: Vec<Option<ActiveApp>>,
    pub heap_stm: Vec<Stm>,
    pub serving_id: Vec<u8>,
    pub stm_cycles: [u32; 4],
    pub heap_update: u32,
    pub update_avoided: u32,
    pub gc_stall_cycles: u32,  // gc stall in total
    pub gc_current_stall: u32, // current contiguous stall
    pub gc_longest_stall: u32, // longest contiguous stall
}

/// branch conditions for `consume_next()`
#[derive(Debug, PartialEq)]
enum CONSUMEs {
    NoInput,
    /// input is an IA
    InputIA,
    /// input is an WHNF; demander found in any stacks
    InputWHNFWithDmder,
    /// input is an WHNF; no demander is found; different frame under the WHNF
    InputWHNFNoDmderNewFrame,
    /// input is an WHNF; no demander is found; the WHNF the only element on the stack
    InputWHNFNoDmderNoFrame,
}

/// branch conditions for the `WHNF` state
#[derive(Debug, PartialEq, Clone, Copy)]
enum WHNFs {
    MoreDmders,
    NewFrame,
    NoNewFrame,
}

/// branch conditions for the `IA` state, part 1
#[derive(PartialEq, Debug, Clone, Copy)]
enum IAs1 {
    NoExist,
    ExistWHNF,
    ExistIAWorkingNormal,
    ExistIAWorkingAtNewFrame,
    ExistIAFresh,
}

/// branch conditions for the `IA` state, part 2
#[derive(Debug, Clone, Copy)]
enum IAs2 {
    NextStrictArgLocal,
    NextStrictArgNewStk,
    NoMoreArgsCanEmit,
    NoMoreArgsNoEmit,
}

/// branch conditions for the `RESUME` state
#[derive(Clone, Copy)]
enum RESUMEs {
    TopInWHNF,
    TopInIA,
}

/// select the first pointer to deref, returns (arg position, pointer value)
fn select_1st_arg(app: &App) -> Result<(i32, usize), String> {
    match app[0] {
        Atom::Ptr(p, _, false) => Ok((0, p)),
        Atom::Prm(_, _) => match app[1] {
            Atom::Ptr(p, _, false) => Ok((1, p)),
            Atom::Nop => Err(String::from("unreachable")),
            _ => match app[2] {
                Atom::Ptr(p, _, false) => Ok((2, p)),
                _ => Err(String::from("unreachable")),
            },
        },
        Atom::Try | Atom::Seq => match app[1] {
            Atom::Ptr(p, _, false) => Ok((1, p)),
            _ => Err(format!("No Ptr here: {:?}", app)),
        },
        _ => Err(format!("app: {:?}", app)),
    }
}

/// select the next strict arg, returns (arg position, pointer value)
fn select_next_arg(app: &App, current: usize) -> Result<(usize, usize), String> {
    match app[2] {
        Atom::Ptr(p, _, false) => Ok((2, p)),
        _ => Err(String::from("unreachable")),
    }
}

fn vec_to_app(v: Vec<Atom>) -> App {
    assert!(v.len() <= APP_LENGTH);
    let mut res: App = std::array::from_fn(|_| Atom::Nop);
    v.iter().enumerate().for_each(|(i, a)| res[i] = *a);
    res
}

/// Dereference `app`'s PTR at position `arg_id`, with `target`
/// - when returning `(app, None)`, `app` is the deref result
/// - when returning `(app1, Some(app2))`,
///   `app1` is the deref result,
///   `app2` goes to port b
fn deref(app: &App, arg_id: usize, target: &App, free_addr: usize) -> (App, Option<App>) {
    deref_with_sharing(app, arg_id, target, free_addr, false)
}

/// Fuse target dashing and App construction. In the common no-overflow
/// case write straight into the final App, not a 16-Atom staging array.
/// The split case retains the original two-App layout.
fn deref_with_sharing(app: &App, arg_id: usize, target: &App, free_addr: usize,
                      remote_shared: bool) -> (App, Option<App>) {
    #[cfg(test)]
    if !crate::hardware::common::comb_cache::enabled() {
        return if remote_shared {
            deref_reference(app, arg_id, &dash_app(target), free_addr)
        } else {
            deref_reference(app, arg_id, target, free_addr)
        };
    }
    debug_assert!(is_ptr(&app[arg_id]));
    let app_len = app_length(app);
    if matches!(app[0], Atom::Seq) {
        // SEQ discards the evaluated first argument and its target entirely.
        return (slice_to_app(&app[2..app_len]), None);
    }
    let target_len = app_length(target);
    let unique = matches!(app[arg_id], Atom::Ptr(_, true, _)) && !remote_shared;
    let suffix = &app[arg_id + 1..app_len];
    let n = arg_id + target_len + suffix.len();
    let mut head = [Atom::Nop; APP_LENGTH];
    if n <= APP_LENGTH {
        head[..arg_id].copy_from_slice(&app[..arg_id]);
        let dest = &mut head[arg_id..arg_id + target_len];
        if unique {
            dest.copy_from_slice(&target[..target_len]);
        } else {
            for (dst, atom) in dest.iter_mut().zip(&target[..target_len]) {
                *dst = match *atom {
                    Atom::Ptr(p, _, false) => Atom::Ptr(p, false, false),
                    a => a,
                };
            }
        }
        head[arg_id + target_len..n].copy_from_slice(suffix);
        (head, None)
    } else {
        // At most 15 atoms. Build the frozen prefix and active continuation
        // directly. Only atoms originating in target have uniqueness erased.
        let mut tail = [Atom::Nop; APP_LENGTH];
        tail[0] = Atom::Ptr(free_addr, true, false);
        head[..arg_id].copy_from_slice(&app[..arg_id]);
        let mut pos = arg_id;
        for atom in &target[..target_len] {
            let value = if !unique {
                match *atom {
                    Atom::Ptr(p, _, false) => Atom::Ptr(p, false, false),
                    a => a,
                }
            } else { *atom };
            if pos < APP_LENGTH { head[pos] = value; }
            else { tail[1 + pos - APP_LENGTH] = value; }
            pos += 1;
        }
        for &atom in suffix {
            if pos < APP_LENGTH { head[pos] = atom; }
            else { tail[1 + pos - APP_LENGTH] = atom; }
            pos += 1;
        }
        (tail, Some(head))
    }
}

// The previous implementation is retained only as a test oracle.
#[cfg(test)]
fn deref_reference(app: &App, arg_id: usize, target: &App, free_addr: usize) -> (App, Option<App>) {
    debug_assert!(is_ptr(&app[arg_id]));

    // Seq(false) never touches target, handle first, skip dash_app entirely.
    // if let Atom::Seq = app[0] {
    //     let mut res = *app; // Copy, not clone — no alloc
    //     if arg_id == 1 {
    //         res[0] = Atom::Seq(true);
    //     }
    //     return (res, None);
    // }

    let unique = matches!(app[arg_id], Atom::Ptr(_, true, _));
    let dashed_storage; // holds owned value if needed
    let target_dashed: &App = if unique {
        target
    } else {
        dashed_storage = dash_app(target);
        &dashed_storage
    };
    let app_len = app_length(app);
    let target_len = app_length(target);

    // Write straight into a stack buffer with a cursor.
    let mut buf = [Atom::default(); 2 * APP_LENGTH];
    let mut n = 0;
    let mut push = |src: &[Atom]| {
        buf[n..n + src.len()].copy_from_slice(src);
        n += src.len();
    };

    match app[0] {
        Atom::Seq /*| Atom::Try*/ => {
            push(&app[2..app_len]);
        }
        _ => {
            push(&app[0..arg_id]);
            push(&target_dashed[0..target_len]);
            push(&app[arg_id + 1..app_len]);
        }
    }
    let res = &buf[..n];

    if n <= APP_LENGTH {
        (slice_to_app(res), None)
    } else {
        // write-back: prepend the pointer
        let mut wb = [Atom::default(); APP_LENGTH];
        wb[0] = Atom::Ptr(free_addr, true, false);
        wb[1..1 + (n - APP_LENGTH)].copy_from_slice(&res[APP_LENGTH..]);
        (
            slice_to_app(&wb[..1 + (n - APP_LENGTH)]),
            Some(slice_to_app(&res[0..APP_LENGTH])),
        )
    }
}

fn slice_to_app(s: &[Atom]) -> App {
    debug_assert!(s.len() <= APP_LENGTH);
    let mut a = [Atom::Nop; APP_LENGTH];
    a[..s.len()].copy_from_slice(s);
    a
}

#[test]
fn deref_spec() {
    use Atom::*;
    let app: App = [
        Ptr(0, true, false),
        Int(1),
        Ptr(2, true, false),
        Int(3),
        Nop,
        Nop,
        Nop,
        Nop,
    ];
    let target1: App = [
        Ptr(11, true, false),
        Ptr(22, true, false),
        Ptr(33, true, false),
        Ptr(44, true, false),
        Ptr(55, true, false),
        Nop,
        Nop,
        Nop,
    ];
    let target2: App = [
        Ptr(11, true, false),
        Ptr(22, true, false),
        Ptr(33, true, false),
        Ptr(44, true, false),
        Ptr(55, true, false),
        Ptr(66, true, false),
        Ptr(77, true, false),
        Nop,
    ];
    let res1: App = [
        Ptr(0, true, false),
        Int(1),
        Ptr(11, true, false),
        Ptr(22, true, false),
        Ptr(33, true, false),
        Ptr(44, true, false),
        Ptr(55, true, false),
        Int(3),
    ];
    let res2_1: App = [
        Ptr(11, true, false),
        Ptr(22, true, false),
        Ptr(33, true, false),
        Ptr(44, true, false),
        Ptr(55, true, false),
        Ptr(66, true, false),
        Ptr(77, true, false),
        Int(1),
    ];
    let res2_2: App = [
        Ptr(42, true, false),
        Ptr(2, true, false),
        Int(3),
        Nop,
        Nop,
        Nop,
        Nop,
        Nop,
    ];
    assert_eq!(deref(&app, 2, &target1, 42), (res1, None));
    assert_eq!(deref(&app, 0, &target2, 42), (res2_2, Some(res2_1)));
}

impl fmt::Display for Stm {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Stm::Idle => write!(f, "IDLE"),
            Stm::Whnf => write!(f, "WHNF"),
            Stm::Ia => write!(f, "IA"),
            Stm::Resume => write!(f, "RESUME"),
        }
    }
}

// These decodes depend on current register/stack/RAM-output state only,
// except for the live inputs explicitly carried by their keys. Stack/RAM
// commands issued in update_local do not alter those current values.
#[derive(Default)]
struct DHeapDecode {
    active: bool,
    whnfs: EdgeMemo<(), WHNFs>,
    ias1: EdgeMemo<(), IAs1>,
    ias2: EdgeMemo<(IAs1, bool), IAs2>,
    resumes: EdgeMemo<(), RESUMEs>,
    waited_by: EdgeMemo<usize, Option<usize>>,
    need_split: EdgeMemo<(), bool>,
}

struct DerefKey {
    app: App,
    arg_id: usize,
    target: App,
    free_addr: usize,
    remote_shared: bool,
}

pub struct DrfHeap {
    decode: DHeapDecode,
    deref_memo: Memo<DerefKey, (App, Option<App>)>,
    pub input: DrfHeapInput,
    stm: Register<Stm>,
    holder_in: Register<ActiveApp>,
    addr_holder: Register<usize>,
    ia_addr: Register<usize>,
    thread_stack: [AddrStack; MAX_THREADS],
    frame_stack: [FrameStack; MAX_THREADS],
    pub heap_mem: DualPortMem<App>,
    working_heap: DualPortMem<bool>,
    remote_pins: DualPortMem<bool>,
    remote_pin_bypass: Register<Option<bool>>,
    holder_out: (bool, ActiveApp), // output-reg: (valid, app)
    is_main: bool,
    main_running: bool,
    main_finished: bool,
    main_boot_pending: bool,
    working: Register<bool>,       // track whether the machine is working
    arg_id: Register<usize>,
    non_exist: Register<bool>,
    gc_read_granted: Register<bool>,
    reg_free_addr: Register<(bool, usize)>,
    stat: DrfHeapStat,
    stat_detail_lv: u8,
}

impl DrfHeap {
    pub fn new(heap_size: usize) -> Self {
        Self {
            decode: Default::default(),
            deref_memo: Default::default(),
            input: Default::default(),
            stm: Default::default(),
            holder_in: Default::default(),
            addr_holder: Default::default(),
            ia_addr: Default::default(),
            thread_stack: std::array::from_fn(|_| Stack::new()),
            frame_stack: std::array::from_fn(|_| Stack::new()),
            heap_mem: DualPortMem::new(heap_size),
            working_heap: DualPortMem::new(heap_size),
            remote_pins: DualPortMem::new_clocked(heap_size),
            remote_pin_bypass: Default::default(),
            holder_out: Default::default(),
            working: Default::default(),
            is_main: true,
            main_running: false,
            main_finished: false,
            main_boot_pending: false,
            stat: Default::default(),
            arg_id: Default::default(),
            non_exist: Default::default(),
            gc_read_granted: Default::default(),
            reg_free_addr: Default::default(),
            stat_detail_lv: Default::default(),
        }
    }

    /// Open a stable-current-state scope before OurosCore wires inputs.
    /// The cache is cleared before any child advances its state.
    pub(crate) fn begin_comb(&mut self) {
        self.decode.active = true;
        self.decode.whnfs.clear();
        self.decode.ias1.clear();
        self.decode.ias2.clear();
        self.decode.resumes.clear();
        self.decode.waited_by.clear();
        self.decode.need_split.clear();
    }

    /// Both main and overflow outputs, as well as step_ia, use the same
    /// dereference. Cache the pair across reads AND clock edges, but include
    /// actual RAM output, uniqueness bits, split address and remote pin in
    /// the key. No asynchronous heap inspection is involved.
    fn cached_deref(&self, app: &App, arg_id: usize, target: &App, free_addr: usize) -> (App, Option<App>) {
        let remote_shared = self.input.remote_target_shared;
        self.deref_memo.get_or_compute(
            |k| k.arg_id == arg_id && k.free_addr == free_addr
                && k.remote_shared == remote_shared && &k.app == app && &k.target == target,
            || {
                let value = deref_with_sharing(app, arg_id, target, free_addr, remote_shared);
                (DerefKey { app: *app, arg_id, target: *target, free_addr, remote_shared }, value)
            },
        )
    }

    pub fn role(mut self, is_main: bool) -> Self {
        self.is_main = is_main;
        self
    }

    pub fn ni_probe_data(&self) -> (App, bool) {
        (*self.heap_mem.dout_a(), *self.working_heap.dout_a())
    }

    /// When creating a `DrfHeap`, put a compiled program into the heap memory.
    pub fn program(mut self, prog: &Vec<Vec<Atom>>) -> Self {
        fn convert(atms: &Vec<Atom>) -> App {
            assert!(atms.len() <= APP_LENGTH);
            let mut app: App = std::array::from_fn(|_| Atom::Nop);
            for (i, atm) in atms.iter().enumerate() {
                app[i] = *atm;
            }
            app
        }
        // convert Vec<Vec<Atom>> to Vec<HeapCell>
        let img: Vec<App> = prog.iter().map(convert).collect();
        self.heap_mem.image(&img);
        self
    }

    /// Setup the detail level of stats, 0~lowest, 255~highest
    pub fn detail(mut self, lv: u8) -> Self {
        self.stat_detail_lv = lv;
        self.heap_mem.record_stat = lv >= DLV_MEM_USAGE;
        self
    }

    /// This check is only a candidate filter for future stealing, not an
    /// atomic claim. GC protection and ownership transfer are still needed.
    #[cfg(test)]
    pub fn spark_target_eligible(&self, addr: usize) -> bool {
        addr < self.heap_mem.ram.len()
            && !self.working_heap.ram[addr]
            && !is_whnf(&self.heap_mem.ram[addr])
            && !matches!(self.heap_mem.ram[addr][0], Atom::FetchMe(_))
    }

    pub fn port_a_fire(&self) -> bool {
        fire(self.input.port_a_valid, self.port_a_ready())
    }

    /// Non-strict `par` offer, committed together with DHeap port A's fire.
    pub fn spark_valid(&self) -> bool {
        self.port_a_fire() && is_saturated_par(&self.input.port_a_bits.load)
    }

    pub fn spark_bits(&self) -> Atom {
        self.input.port_a_bits.load[1]
    }

    pub fn port_b_fire(&self) -> bool {
        fire(self.input.port_b_valid, self.port_b_ready())
    }

    pub fn output_fire(&self) -> bool {
        fire(self.out_main_valid(), self.input.out_main_ready)
    }

    pub fn out_sub_fire(&self) -> bool {
        fire(self.out_sub_valid(), self.input.out_sub_ready)
    }

    pub fn ni_idle(&self) -> bool { *self.stm.value() == Stm::Idle && !self.main_boot_pending }

    pub fn ni_can_launch(&self) -> bool {
        self.ni_idle() && self.thread_zero_empty() && !self.holder_out.0
    }

    pub fn remote_target_shared(&self) -> bool {
        self.remote_pin_bypass.value().unwrap_or(*self.remote_pins.dout_a())
    }

    pub fn port_a_ready(&self) -> bool {
        if self.input.ni_lock_a { return false; }
        if self.holder_out.0 && !self.input.out_main_ready {
            return false;
        }
        let local_release: bool = match *self.stm.value() {
            Stm::Idle => true,
            Stm::Whnf => matches!(self.get_whnfs(), WHNFs::NoNewFrame),
            Stm::Ia => {
                let ias1 = self.get_ias1();
                match self.get_ias2(&ias1) {
                    IAs2::NoMoreArgsCanEmit | IAs2::NoMoreArgsNoEmit => !self.is_sensitive(&ias1),
                    _ => false,
                }
            }
            Stm::Resume => match self.get_resumes() {
                RESUMEs::TopInWHNF => false,
                RESUMEs::TopInIA => true,
            },
        };
        local_release && self.input.free_addr_valid
    }

    pub fn port_b_ready(&self) -> bool {
        let borrowed: bool = match *self.stm.value() {
            Stm::Idle => false,
            Stm::Whnf => match self.get_whnfs() {
                WHNFs::MoreDmders | WHNFs::NewFrame => false,
                WHNFs::NoNewFrame => !self.can_avoid_update(),
            },
            Stm::Ia => {
                let ias1 = self.get_ias1();
                match self.get_ias2(&ias1) {
                    IAs2::NoMoreArgsNoEmit => true,
                    // IAs2::NoMoreArgsCanEmit => ias1 == IAs1::ExistWHNF && self.need_split(),
                    _ => false,
                }
            }
            Stm::Resume => true,
        };
        !borrowed
    }

    pub fn out_main_valid(&self) -> bool {
        let derived: bool = {
            match *self.stm.value() {
                Stm::Idle => false,
                Stm::Whnf => true,
                Stm::Ia => {
                    let ias1 = self.get_ias1();
                    if ias1 == IAs1::ExistIAFresh {
                        return true;
                    }
                    matches!(self.get_ias2(&ias1), IAs2::NoMoreArgsCanEmit)
                }
                Stm::Resume => false,
            }
        };
        self.holder_out.0 || derived
    }

    pub fn out_main_bits(&self) -> Result<ActiveApp, String> {
        if self.holder_out.0 {
            return Ok(self.holder_out.1.clone());
        }

        match *self.stm.value() {
            Stm::Idle => Ok(Default::default()),
            Stm::Whnf => {
                let (deref_res, _) = self.gen_output_whnf()?;
                Ok(self.gen_active_app(deref_res))
            }
            Stm::Ia => {
                let ias1 = self.get_ias1();
                if ias1 == IAs1::ExistIAFresh {
                    return Ok(self.gen_active_app(self.dash_when_shared()));
                }
                match self.get_ias2(&ias1) {
                    IAs2::NoMoreArgsCanEmit => {
                        let (updated_dmder, _) = self.cached_deref(
                            &self.holder_in.value().load,
                            *self.arg_id.value(),
                            self.heap_mem.dout_a(),
                            // self.input.free_addr,
                            self.reg_free_addr.value().1,
                        );
                        Ok(self.gen_active_app(updated_dmder))
                    }
                    _ => Ok(Default::default()),
                }
            }
            Stm::Resume => Ok(Default::default()),
        }
    }

    pub fn out_sub_valid(&self) -> bool {
        self.port_b_fire() && self.waited_by().is_some()
    }

    pub fn out_sub_bits(&self) -> ActiveApp {
        let load = &self.input.port_b_bits.load;
        ActiveApp {
            stack_idx: self.find_dmder_stk(),
            load: dash_app(load),
        }
    }

    pub fn out_big_drf_valid(&self) -> bool {
        self.need_split()
    }

    pub fn out_big_drg_bits(&self) -> Result<FrozenApp, String> {
        let mk_frozen = |a: Option<App>| match a {
            Some(big) => FrozenApp {
                // heap_addr: self.input.free_addr,
                heap_addr: self.reg_free_addr.value().1,
                load: big,
            },
            None => Default::default(),
        };

        Ok(match *self.stm.value() {
            Stm::Whnf => mk_frozen(self.gen_output_whnf()?.1),
            Stm::Ia if self.get_ias1() == IAs1::ExistWHNF => {
                let dmder = &self.holder_in.value().load;
                let (_, obig) = self.cached_deref(
                    dmder,
                    *self.arg_id.value(),
                    self.heap_mem.dout_a(),
                    self.reg_free_addr.value().1,
                );
                mk_frozen(obig)
            }
            _ => Default::default(),
        })
    }

    /// Deallocate an address based on one-bit ref count
    pub fn dealloc_valid(&self) -> bool {
        // NOTE should do this *on return* or *on deref*?
        // ready signal does not block DHeap, giving up some chances is fine
        (*self.stm.value() == Stm::Whnf
            && self.get_whnfs() == WHNFs::NoNewFrame
            && self.can_avoid_update())
            || (*self.stm.value() == Stm::Ia
                && self.get_ias1() == IAs1::ExistIAFresh
                && self.can_forward())
    }

    /// Deallocate an address based on one-bit ref count
    pub fn dealloc_bits(&self) -> usize {
        *self.addr_holder.value()
    }

    /// Fishing watches thread 0's address-stack occupancy, not core-wide done.
    pub fn thread_zero_empty(&self) -> bool {
        self.thread_stack[0].elements() == 0
    }

    /// Only the main PE asserts program completion; worker idleness is separate.
    pub fn done(&self) -> bool {
        self.is_main && self.main_finished
    }

    /// search for the addr of the App, which is currently being read by DHeap
    pub fn search(&self) -> Result<usize, String> {
        if self.port_a_fire() && self.get_consumes()? == CONSUMEs::InputIA {
            let in_app = self.input.port_a_bits.load;
            // println!(
            //     "stack id : {} addr: {:?}",
            //     self.input.port_a_bits.stack_idx,
            //     self.thread_stack[self.input.port_a_bits.stack_idx as usize].top()
            // );
            // `par` never dereferences its first argument. Its continuation is
            // emitted as a new token rather than fetching any target here.
            if is_saturated_par(&in_app) {
                return Ok(0);
            }
            let (_, p) = select_1st_arg(&in_app)?;
            Ok(p)
        } else if *self.stm.value() == Stm::Ia {
            match self.get_ias2(&self.get_ias1()) {
                IAs2::NextStrictArgLocal | IAs2::NextStrictArgNewStk => {
                    let dmder = &self.holder_in.value().load;
                    let (_, p) = select_next_arg(dmder, 0)?;
                    Ok(p)
                }
                _ => Ok(0),
            }
        } else {
            Ok(0)
        }
    }

    /// feedback signal on when the free addr is used
    pub fn free_addr_feedback(&self) -> usize {
        self.reg_free_addr.value().1
    }

    pub fn get_stat(&self) -> &DrfHeapStat {
        &self.stat
    }

    pub fn get_mem_stat(&self) -> &DualPortMemStat {
        self.heap_mem.get_stat()
    }

    pub fn heap_read_valid(&self) -> bool {
        *self.gc_read_granted.value()
    }

    pub fn heap_read_bits(&self) -> &App {
        self.heap_mem.dout_b()
    }

    fn get_consumes(&self) -> Result<CONSUMEs, String> {
        if !self.port_a_fire() {
            Ok(CONSUMEs::NoInput)
        } else {
            let stk = &self.thread_stack[self.input.port_a_bits.stack_idx as usize];
            if is_whnf(&self.input.port_a_bits.load) {
                if self
                    .thread_stack
                    .iter()
                    .any(find_more_dmder(stk.top().unwrap().1))
                {
                    Ok(CONSUMEs::InputWHNFWithDmder)
                } else {
                    if stk.second().is_some() {
                        if stack_cell_with(stk.second(), |(flag, _)| !*flag) {
                            return Err("strange new frame!".to_string());
                        }
                        Ok(CONSUMEs::InputWHNFNoDmderNewFrame)
                    } else {
                        Ok(CONSUMEs::InputWHNFNoDmderNoFrame)
                    }
                }
            } else {
                Ok(CONSUMEs::InputIA)
            }
        }
    }

    fn get_whnfs(&self) -> WHNFs {
        self.decode.whnfs.get(self.decode.active, (), || self.compute_get_whnfs())
    }

    fn compute_get_whnfs(&self) -> WHNFs {
        if self
            .thread_stack
            .iter()
            .any(find_more_dmder(*self.addr_holder.value()))
        {
            WHNFs::MoreDmders
        } else {
            if self
                .thread_stack
                .iter()
                .any(find_new_frame(*self.addr_holder.value()))
            {
                WHNFs::NewFrame
            } else {
                WHNFs::NoNewFrame
            }
        }
    }

    fn get_ias1(&self) -> IAs1 {
        self.decode.ias1.get(self.decode.active, (), || self.compute_get_ias1())
    }

    fn compute_get_ias1(&self) -> IAs1 {
        let target = self.heap_mem.dout_a();
        let stk = &self.thread_stack[self.holder_in.value().stack_idx as usize];
        if *self.non_exist.value()
            || (matches!(target[0], Atom::FetchMe(_)) && !*self.working_heap.dout_a()) {
            // Until retry-FETCH is wired, a remote proxy is an unresolved
            // dependency. Park the local demander, never evaluate the proxy.
            IAs1::NoExist
        } else {
            if is_whnf(target) {
                IAs1::ExistWHNF
            } else {
                if !*self.working_heap.dout_a() {
                    IAs1::ExistIAFresh
                } else {
                    if stack_cell_with(stk.top(), |(flag, _)| !*flag) {
                        IAs1::ExistIAWorkingNormal
                    } else {
                        IAs1::ExistIAWorkingAtNewFrame
                    }
                }
            }
        }
    }

    fn get_ias2(&self, s1: &IAs1) -> IAs2 {
        self.decode.ias2.get(self.decode.active, (*s1, self.input.reserve_thread_zero), || self.compute_ias2(s1))
    }

    fn compute_ias2(&self, s1: &IAs1) -> IAs2 {
        let ia = &self.holder_in.value().load;
        let target_in_whnf = !*self.non_exist.value() && is_whnf(self.heap_mem.dout_a());
        // if let None = self.frame_stack[self.holder_in.value().stack_idx as usize].top() {
        //     println!(
        //         "Sick. holder_in: {:?}, \n stack: {:?} \n frame_stk: {:?}",
        //         self.holder_in.value(),
        //         self.thread_stack[self.holder_in.value().stack_idx as usize].mem,
        //         self.frame_stack[self.holder_in.value().stack_idx as usize].mem
        //     );
        // }
        let frame_record = self.frame_stack[self.holder_in.value().stack_idx as usize]
            .top()
            .unwrap();
        let idle_stack: bool = self
            .thread_stack
            .iter()
            .enumerate()
            .any(|(idx, s)| !(idx == 0 && self.input.reserve_thread_zero)
                && find_free_stack(s, frame_record[idx]));
        let local_stack: bool = *s1 == IAs1::ExistWHNF || *s1 == IAs1::ExistIAWorkingAtNewFrame; // NOTE
        let more_strict_args: bool = {
            match ia[0] {
                Atom::Ptr(_, _, _) | Atom::Seq => false,
                Atom::Prm(_, _) => *self.arg_id.value() == 1 && is_ptr(&ia[2]),
                Atom::Try => *self.arg_id.value() == 1 && *s1 != IAs1::ExistWHNF,
                // more on this to support strict args in the future
                _ => unreachable!(),
            }
        };

        if more_strict_args && local_stack {
            IAs2::NextStrictArgLocal
        } else if more_strict_args && idle_stack {
            IAs2::NextStrictArgNewStk
        } else {
            if (is_ptr(&ia[0])
                || (is_prm(&ia[0]) && (is_int(&ia[1]) || is_int(&ia[2])))
                || is_seq(&ia[0])
                || (is_try(&ia[0]) && *self.arg_id.value() == 1))
                && target_in_whnf
            {
                IAs2::NoMoreArgsCanEmit
            } else {
                IAs2::NoMoreArgsNoEmit // TRY second should go here; what if the 2nd is in compute? We can use meta data to improve PRM/SEQ/TRY?
            }
        }
    }

    fn get_resumes(&self) -> RESUMEs {
        self.decode.resumes.get(self.decode.active, (), || self.compute_get_resumes())
    }

    fn compute_get_resumes(&self) -> RESUMEs {
        let top = self.heap_mem.dout_a();
        if is_whnf(top) {
            RESUMEs::TopInWHNF
        } else {
            RESUMEs::TopInIA
        }
    }

    /// check whether the app on port b is being waited by any thread
    fn waited_by(&self) -> Option<usize> {
        self.decode.waited_by.get(self.decode.active, self.input.port_b_bits.heap_addr, || self.compute_waited_by())
    }

    fn compute_waited_by(&self) -> Option<usize> {
        let addr = self.input.port_b_bits.heap_addr;
        let a_thread = self.holder_in.value().stack_idx as usize;
        if *self.stm.value() == Stm::Ia
            && self.get_ias1() == IAs1::NoExist
            && *self.addr_holder.value() == addr
        {
            Some(a_thread)
        } else {
            self.thread_stack
                .iter()
                .position(|s| stack_cell_with(s.top(), |(_, a)| *a == addr))
        }
    }

    /// preparations in each `update_local`
    fn update_prepare(&mut self) {
        // always give default inputs at the beginning of a cycle
        self.heap_mem.input.default_input();
        self.working_heap.input.default_input();
        self.remote_pins.input.default_input();
        for stk in &mut self.thread_stack {
            stk.input.default_input();
        }
        for stk in &mut self.frame_stack {
            stk.input.default_input();
        }

        // clear holder when output fires
        if self.output_fire() {
            self.holder_out.0 = false;
        }
    }

    /// read the pointed target
    fn read_target(&mut self, p: usize) {
        self.heap_mem.read_a(p);
        self.working_heap.read_a(p);
        self.addr_holder.connect(&p);
    }

    /// write the incoming app
    fn write_incoming(&mut self, p: HeapPort) {
        let current_stk = &mut self.thread_stack[self.input.port_a_bits.stack_idx as usize];
        let addr = current_stk.top().unwrap().1;
        let cell = dash_app(&self.input.port_a_bits.load);
        current_stk.pop();
        match p {
            HeapPort::A => self.heap_mem.write_a(addr, cell),
            HeapPort::B => self.heap_mem.write_b(addr, cell),
        }
        self.working_heap.write_a(addr, false); // for future re-allocation
    }

    /// write the incoming WHNF
    fn write_whnf(&mut self, p: HeapPort) {
        let addr = *self.addr_holder.value();
        let cell = dash_app(&self.holder_in.value().load);
        match p {
            HeapPort::A => self.heap_mem.write_a(addr, cell),
            HeapPort::B => self.heap_mem.write_b(addr, cell),
        }
        self.working_heap.write_b(addr, false); // for future re-allocation
    }

    /// when sub port is firing, find which stack is demanding the app
    fn find_dmder_stk(&self) -> u8 {
        if let Some(i) = self.waited_by() {
            i as u8
        } else {
            0
        }
    }

    /// find the stack that satisfies `p`, pop the stack and read the second item
    fn find_pop_read(&mut self, p: impl Fn(&AddrStack) -> bool, pop_frame: bool) {
        if let Some((stk_id, stack)) = self.thread_stack.iter_mut().enumerate().find(|(_, s)| p(s))
        {
            stack.pop();
            // if pop_frame {
            //     self.frame_stack[stk_id].pop();
            //     if stk_id == 3 {
            //         println!("frame stk 3 popped. P1");
            //     }
            // }
            self.heap_mem.read_a(stack.second().unwrap().1);
            self.holder_in.input.stack_idx = stk_id as u8;
        } else {
            unreachable!()
        }
    }

    /// select first arg from `app` and read it
    fn select_1st_arg_read(&mut self, app: &App) -> Result<(), String> {
        let (arg_id, p) = select_1st_arg(app)?;
        self.read_target(p);
        self.arg_id.connect(&(arg_id as usize));
        Ok(())
    }

    /// select next arg from `app` and read it
    fn select_next_arg_read(&mut self, app: &App) -> Result<(), String> {
        let (arg_id, p) = select_next_arg(app, *self.arg_id.value())?;
        self.read_target(p);
        self.arg_id.connect(&arg_id);
        Ok(())
    }

    /// push the target, set its working flag
    fn push_target(&mut self, new_frame: bool) {
        let current_stk = &mut self.thread_stack[self.holder_in.value().stack_idx as usize];
        self.working_heap.write_b(*self.addr_holder.value(), true);
        current_stk.push((new_frame, *self.addr_holder.value()));
    }

    /// ''sensitive'' cases:
    /// 1. we push an item to wait for an app, but that app is returning in this cycle
    /// 2. we ride on an idle stack, but the old waited app is returning in this cycle
    fn is_sensitive(&self, s1: &IAs1) -> bool {
        let sensitive1 = *s1 == IAs1::ExistIAWorkingNormal;
        let sensitive2 = *s1 == IAs1::ExistIAFresh || *s1 == IAs1::NoExist;
        if self.input.ni_lock_a || !self.input.port_a_valid { return false; }
        let Some(&(_, returning_app)) = self.thread_stack[self.input.port_a_bits.stack_idx as usize].top() else {
            return false;
        };
        let current_stk = &self.thread_stack[self.holder_in.value().stack_idx as usize];
        let same1 = returning_app == *self.addr_holder.value();
        let same2 = stack_cell_with(current_stk.top(), |(_, addr)| *addr == returning_app);
        (sensitive1 && same1) || (sensitive2 && same2)
    }

    /// take shortcuts, unless 'sensitive cases' are encountered
    fn step_to_next(&mut self, s1: &IAs1) -> Result<(), String> {
        if self.is_sensitive(s1) {
            self.stm.connect(&Stm::Idle);
        } else {
            self.consume_next()?;
        }

        Ok(())
    }

    fn gen_output_whnf(&self) -> Result<(App, Option<App>), String> {
        let dmder = self.heap_mem.dout_a();
        let target = &self.holder_in.value().load;
        // println!("addr: {}", self.heap_mem.input.port_a.addr); // use this for GC debugging
        let (arg_id, _) = select_1st_arg(dmder)?;
        // deref(dmder, arg_id, target, self.input.free_addr)

        Ok(self.cached_deref(
            dmder,
            usize::try_from(arg_id).map_err(|e| e.to_string())?,
            target,
            self.reg_free_addr.value().1,
        ))
    }

    fn gen_active_app(&self, app: App) -> ActiveApp {
        ActiveApp {
            stack_idx: self.holder_in.value().stack_idx,
            load: app,
        }
    }

    fn gen_frame_record(&self) -> FrameRecord {
        let father_stk_id = self.holder_in.value().stack_idx as usize;
        let mut res = *self.frame_stack[father_stk_id].top().unwrap();
        res[father_stk_id] = self.addr_holder.input;
        res
    }

    /// if currently in a new frame & not pushing, cancel the new frame
    fn cancel_new_frame(&mut self, s1: &IAs1) {
        match s1 {
            IAs1::ExistWHNF | IAs1::ExistIAWorkingAtNewFrame => {
                let stk_idx = self.holder_in.value().stack_idx as usize;
                let stk = &self.thread_stack[stk_idx];
                // problem 1: this empty stack should also be cancelled
                if stack_cell_with(stk.top(), |(flag, _)| *flag) {
                    self.frame_stack[stk_idx].pop();
                    // if stk_idx == 3 {
                    //     println!(
                    //         "ias1: {:?} holder: {:?} frame stk 3 popped. P2, stack-top: {:?}",
                    //         s1,
                    //         self.holder_in.value(),
                    //         self.thread_stack[stk_idx].top()
                    //     );
                    // }
                }
            }
            _ => {}
        }
    }

    pub fn need_split(&self) -> bool {
        self.decode.need_split.get(self.decode.active, (), || self.compute_need_split())
    }

    fn compute_need_split(&self) -> bool {
        match self.stm.value() {
            Stm::Idle => false,
            Stm::Whnf => {
                let dmder = self.heap_mem.dout_a();
                let target = &self.holder_in.value().load;
                app_length(dmder) + app_length(target) - 1 > APP_LENGTH
            }
            Stm::Ia => match self.get_ias1() {
                IAs1::ExistWHNF => {
                    let dmder = &self.holder_in.value().load;
                    let target = self.heap_mem.dout_a();
                    app_length(dmder) + app_length(target) - 1 > APP_LENGTH
                }
                _ => false,
            },
            Stm::Resume => false,
        }
    }

    /// request a free addr from the addr box
    pub fn free_addr_req(&self) -> bool {
        !self.input.ni_owns_addr && (self.need_split() || !self.reg_free_addr.value().0)
    }

    /// for GC stats
    fn stalled(&self) -> bool {
        let local_release: bool = match *self.stm.value() {
            Stm::Idle => true,
            Stm::Whnf => matches!(self.get_whnfs(), WHNFs::NoNewFrame),
            Stm::Ia => {
                let ias1 = self.get_ias1();
                match self.get_ias2(&ias1) {
                    IAs2::NoMoreArgsCanEmit | IAs2::NoMoreArgsNoEmit => !self.is_sensitive(&ias1),
                    _ => false,
                }
            }
            Stm::Resume => match self.get_resumes() {
                RESUMEs::TopInWHNF => false,
                RESUMEs::TopInIA => true,
            },
        };
        local_release && !self.input.free_addr_valid
    }

    /// if the resolved pointer is unique, update can be avoided
    fn can_avoid_update(&self) -> bool {
        if self.input.remote_target_shared { return false; }
        // return false;
        match self.heap_mem.dout_a()[0] {
            Atom::Ptr(_, true, _) => true,
            Atom::Prm(_, _) => match &self.heap_mem.dout_a()[1] {
                Atom::Ptr(_, unique, _) => *unique,
                _ => matches!(&self.heap_mem.dout_a()[2], Atom::Ptr(_, true, _)),
            },
            Atom::Seq => match &self.heap_mem.dout_a()[1] {
                Atom::Ptr(_, unique, _) => *unique,
                _ => false,
            },
            _ => false,
        }
    }

    fn dash_when_shared(&self) -> App {
        let dmder = &self.holder_in.value().load;
        let target = self.heap_mem.dout_a();
        if !self.input.remote_target_shared && is_unique_ptr(&dmder[*self.arg_id.value()]) {
            *target
        } else {
            dash_app(target)
        }
    }

    fn can_forward(&self) -> bool {
        !self.input.remote_target_shared && app_length(&self.holder_in.value().load) == 1
            && matches!(self.holder_in.value().load[0], Atom::Ptr(_, true, _))
    }

    /// consumes the next task; must not use heap port b!
    fn consume_next(&mut self) -> Result<(), String> {
        let in_app = self.input.port_a_bits.load;
        self.holder_in.connect(&ActiveApp {
            stack_idx: self.input.port_a_bits.stack_idx,
            load: in_app,
        });

        // Saturated `par a b` is non-strict in `a`: it offers `a` to the
        // bounded pool and immediately continues as `b`. The offer itself is
        // driven by spark_valid(), i.e. only when port A actually fires.
        if self.spark_valid() {
            self.holder_out = (
                true,
                ActiveApp {
                    stack_idx: self.input.port_a_bits.stack_idx,
                    load: par_continuation(&in_app),
                },
            );
            self.stm.connect(&Stm::Idle);
            return Ok(());
        }

        match self.get_consumes()? {
            CONSUMEs::NoInput => self.stm.connect(&Stm::Idle),
            CONSUMEs::InputIA => {
                self.select_1st_arg_read(&in_app)?;
                self.ia_addr.connect(
                    &self.thread_stack[self.input.port_a_bits.stack_idx as usize]
                        .top()
                        .unwrap()
                        .1,
                );
                self.stm.connect(&Stm::Ia);
            }
            CONSUMEs::InputWHNFWithDmder => {
                let current_stk = &self.thread_stack[self.input.port_a_bits.stack_idx as usize];
                let current_top = current_stk.top().unwrap().1;
                self.find_pop_read(find_more_dmder(current_top), false);
                self.addr_holder.connect(&current_top);
                self.stm.connect(&Stm::Whnf);
            }
            CONSUMEs::InputWHNFNoDmderNewFrame => {
                let current_stk = &mut self.thread_stack[self.input.port_a_bits.stack_idx as usize];
                let current_top = current_stk.top().unwrap().1;
                current_stk.pop();
                self.heap_mem.read_a(current_stk.second().unwrap().1);
                self.addr_holder.connect(&current_top);
                self.frame_stack[self.input.port_a_bits.stack_idx as usize].pop();
                // if self.input.port_a_bits.stack_idx as usize == 3 {
                //     println!("frame stk 3 popped. P3");
                // }
                self.stm.connect(&Stm::Resume);
            }
            CONSUMEs::InputWHNFNoDmderNoFrame => {
                self.frame_stack[self.input.port_a_bits.stack_idx as usize].pop();
                // if self.input.port_a_bits.stack_idx as usize == 3 {
                //     println!("frame stk 3 popped. P4");
                // }
                self.write_incoming(HeapPort::A);
                if !self.main_running && self.thread_stack.iter().map(|s| s.elements()).sum::<usize>() == 1 {
                    self.working.connect(&false);
                }
                self.stm.connect(&Stm::Idle);
            }
        }
        Ok(())
    }

    fn step_whnf(&mut self) -> Result<(), String> {
        let whnf_addr = *self.addr_holder.value();

        match self.get_whnfs() {
            WHNFs::MoreDmders => {
                self.find_pop_read(find_more_dmder(whnf_addr), false);
                self.stm.connect(&Stm::Whnf);
            }
            WHNFs::NewFrame => {
                // don't need to write WHNF here, since RESUME will do
                self.find_pop_read(find_new_frame(whnf_addr), true);
                self.stm.connect(&Stm::Resume);
                self.stat.heap_update += 1;
            }
            WHNFs::NoNewFrame => {
                if let Some((stk_id, stack)) = self
                    .thread_stack
                    .iter_mut()
                    .enumerate()
                    .find(|(_, s)| stack_cell_with(s.top(), |(_, addr)| *addr == whnf_addr))
                {
                    // pop when the whnf is the last item on that stack
                    stack.pop();
                    self.frame_stack[stk_id].pop();
                    // if stk_id == 3 {
                    //     println!("frame stk 3 popped. P5");
                    // }
                }

                /*
                NOTE problem here: upon WHNF's return, we don't update the demander on heap.
                If we deallocate the WHNF, a pointer to that WHNF is still on heap..

                This should be fine, as free cells in marking will be ignored..
                 */
                if self.can_avoid_update() {
                    /* update avoided */
                    self.stat.update_avoided += 1;
                    self.working_heap.write_b(whnf_addr, false); // for future re-allocation
                } else {
                    self.stat.heap_update += 1;
                    self.write_whnf(HeapPort::B);
                }
                self.consume_next()?;
            }
        }
        Ok(())
    }

    fn step_ia(&mut self) -> Result<(), String> {
        let dmder = &self.holder_in.value().load;
        let mut updated_dmder = *dmder;
        let ias1 = self.get_ias1();

        match ias1 {
            IAs1::NoExist => {
                self.push_target(false);
            }
            IAs1::ExistWHNF => {
                let (deref_res, _) = self.cached_deref(dmder, *self.arg_id.value(), self.heap_mem.dout_a(), self.reg_free_addr.value().1);
                updated_dmder = deref_res;
                self.holder_in.input.load = updated_dmder;
            }
            IAs1::ExistIAWorkingNormal => {
                // change this to `self.push_target(false);` will disable stack riding
                self.push_target(true);
                // if self.holder_in.value().stack_idx == 3 {
                //     println!(
                //         "push new_frame when ias2: {:?}, holder: {:?}",
                //         self.getIAs2(&ias1),
                //         self.holder_in.value()
                //     );
                // }
            }
            IAs1::ExistIAWorkingAtNewFrame => { /* do nothing here */ }
            IAs1::ExistIAFresh => {
                if !self.can_forward() {
                    self.push_target(false);
                }
            }
        }

        match self.get_ias2(&ias1) {
            IAs2::NextStrictArgNewStk => {
                let current_idx = self.holder_in.value().stack_idx as usize;
                self.select_next_arg_read(&updated_dmder)?;
                let frame_record = self.frame_stack[current_idx].top().unwrap();
                if let Some((stk_id, _)) = self
                    .thread_stack
                    .iter()
                    .enumerate()
                    .find(|(idx, s)| !(*idx == 0 && self.input.reserve_thread_zero)
                        && find_free_stack(s, frame_record[*idx]))
                {
                    // FIXME: ensure using a new stack
                    if stk_id as u8 == self.holder_in.value().stack_idx {
                        return Err("GOT YA!".to_string());
                    }
                    self.holder_in.input.stack_idx = stk_id as u8;
                    self.frame_stack[stk_id].push(self.gen_frame_record());
                };
            }
            IAs2::NextStrictArgLocal => {
                self.select_next_arg_read(&updated_dmder)?;
            }
            IAs2::NoMoreArgsNoEmit => {
                self.cancel_new_frame(&ias1);
                self.heap_mem.write_b(*self.ia_addr.value(), updated_dmder);
                self.step_to_next(&ias1)?;
            }
            IAs2::NoMoreArgsCanEmit => {
                self.cancel_new_frame(&ias1);
                self.step_to_next(&ias1)?;
            }
        }
        Ok(())
    }

    fn step_resume(&mut self) -> Result<(), String> {
        self.write_whnf(HeapPort::B);
        match self.get_resumes() {
            RESUMEs::TopInWHNF => {
                let current_stk = &mut self.thread_stack[self.holder_in.value().stack_idx as usize];
                let whnf_addr = current_stk.top().unwrap().1;
                let dmder_addr = current_stk.second().unwrap().1;
                self.holder_in.input.load = *self.heap_mem.dout_a();
                current_stk.pop();
                self.heap_mem.read_a(dmder_addr);
                self.addr_holder.connect(&whnf_addr);
                self.stm.connect(&Stm::Whnf);
            }
            RESUMEs::TopInIA => {
                self.consume_next()?;
            }
        }
        Ok(())
    }

    fn handle_port_a(&mut self) -> Result<(), String> {
        if self.holder_out.0 && !self.input.out_main_ready {
            return Ok(());
        }

        match *self.stm.value() {
            Stm::Idle => self.consume_next(),
            Stm::Whnf => self.step_whnf(),
            Stm::Ia => self.step_ia(),
            Stm::Resume => self.step_resume(),
        }
    }

    fn handle_port_b(&mut self) {
        if self.port_b_fire() {
            let addr = self.input.port_b_bits.heap_addr;
            let app = self.input.port_b_bits.load;
            self.heap_mem.write_b(addr, app);
            if self.input.ni_install_b {
                self.working_heap.write_b(addr, false);
            }

            // if addr == 4060 {
            //     if let Some(3) = self.waited_by() {
            //         println!("4060 from sub emit: {:?}", self.input.port_b_bits);
            //     }
            // }
        }
    }
}

impl HwModule for DrfHeap {
    fn update_local(&mut self) -> Result<(), String> {
        self.update_prepare();
        self.gc_read_granted.connect(&false);

        // A stopped core still services frozen writes, free-address staging and
        // GC reads. Only main completion has the original stop semantics.
        let was_working = *self.working.value();
        if was_working && !self.main_running && self.ni_idle()
            && self.thread_stack.iter().all(|s| s.elements() == 0)
            && !self.holder_out.0 {
            self.working.connect(&false);
        }
        if self.is_main && self.input.start && !was_working && !self.main_finished {
            if !self.thread_zero_empty() || self.input.reserve_thread_zero {
                return Err("main start conflicts with thread-0 ownership".into());
            }
            self.main_running = true;
            self.working.connect(&true);
            self.thread_stack[0].push((false, 0));
            self.frame_stack[0].push(Default::default());
            self.working_heap.write_a(0, true);
            self.heap_mem.read_a(0);
            self.main_boot_pending = true;
        } else if self.main_boot_pending {
            self.holder_out = (true, ActiveApp { stack_idx: 0, load: *self.heap_mem.dout_a() });
            self.main_boot_pending = false;
        }
        // stop main, but never mistake a stolen job for main
        if was_working && self.main_running && self.port_a_fire() {
            // if its main in WHNF
            if self.thread_stack[0].elements() == 1
                && self.input.port_a_bits.stack_idx == 0
                && is_whnf(&self.input.port_a_bits.load)
            {
                self.working.connect(&false);
                self.main_running = false;
                self.main_finished = true;
                return Ok(());
            }
        }
        self.non_exist.connect(&self.input.found);

        if was_working { self.handle_port_a()?; }
        self.handle_port_b();

        if let Some(addr) = self.input.ni_probe {
            if !self.input.ni_lock_a || !self.ni_idle() {
                return Err("NI probe without idle A grant".into());
            }
            self.heap_mem.read_a(addr);
            self.working_heap.read_a(addr);
        }
        if let Some(fwd) = self.input.ni_forward.clone() {
            if !self.input.ni_lock_a || !self.ni_idle() {
                return Err("NI forwarding write without idle A grant".into());
            }
            self.heap_mem.write_a(fwd.heap_addr, fwd.load);
            self.working_heap.write_a(fwd.heap_addr, false);
        }
        if let Some(job) = self.input.ni_launch.clone() {
            if !self.input.ni_lock_a || !self.ni_can_launch() {
                return Err("NI launch without free thread 0 and idle A".into());
            }
            self.working.connect(&true);
            self.thread_stack[0].push((false, job.heap_addr));
            self.frame_stack[0].push(Default::default());
            self.working_heap.write_a(job.heap_addr, true);
            self.holder_out = (true, ActiveApp { stack_idx: 0, load: dash_app(&job.load) });
        }

        // when port b is not locally used, grant it to GC usage
        if self.port_b_ready() && !self.input.port_b_valid && self.input.read_heap_req_valid {
            self.gc_read_granted.connect(&true);
            self.heap_mem.read_b(self.input.read_heap_req_addr);
            // println!("read {} for GC", self.input.read_heap_req_addr);
        }

        // if self.heap_read_valid() {
        //     println!("readout {:?} for GC", self.heap_read_bits());
        // }

        if !self.input.ni_owns_addr && (!self.reg_free_addr.value().0 || self.need_split()) {
            self.reg_free_addr
                .connect(&(self.input.free_addr_valid, self.input.free_addr));
        }

        // In parallel with the next addr_holder value, fetch its pin bit.
        // This is not necessarily the same address as the main heap RAM read
        // (e.g. WHNF completion reads the demander).
        self.remote_pin_bypass.connect(&None);
        if let Some((addr, pinned)) = self.input.ni_pin_write {
            self.remote_pins.write_b(addr, pinned);
            if addr == self.addr_holder.input {
                self.remote_pin_bypass.connect(&Some(pinned));
            } else {
                self.remote_pins.read_a(self.addr_holder.input);
            }
        } else {
            self.remote_pins.read_a(self.addr_holder.input);
        }

        // if self.out_big_drf_valid() && self.out_big_drg_bits().heap_addr == 0 {
        //     println!(
        //         "DHeap emit big drf app with addr 0!, in free addr: {}, valid: {}",
        //         self.input.free_addr, self.input.free_addr_valid
        //     );
        // }
        if self.stat_detail_lv >= DLV_GC {
            if self.stalled() {
                self.stat.gc_stall_cycles += 1;
                self.stat.gc_current_stall += 1;
            } else {
                self.stat.gc_longest_stall =
                    max(self.stat.gc_longest_stall, self.stat.gc_current_stall);
                self.stat.gc_current_stall = 0;
            }
        }
        Ok(())
    }

    fn update_stat(&mut self) -> std::result::Result<(), std::string::String> {
        // if self.dealloc_valid() && self.dealloc_bits() == 4077 {
        //     println!("deallocate 65!");
        // }
        // if self.heap_mem.input.port_a.addr == 0 && self.heap_mem.input.port_a.is_write {
        //     println!("a write 0: {:?}", self.heap_mem.input.port_a.din);
        // }
        // if self.heap_mem.input.port_b.addr == 0 && self.heap_mem.input.port_b.is_write {
        //     println!(
        //         "b write 0: {:?}, port_b ready: {}, port_b in: {:?}",
        //         self.heap_mem.input.port_b.din,
        //         self.port_b_ready(),
        //         self.input.port_b_bits.load
        //     );
        // }

        // let look_at_1 = 67960;
        // let look_at_2 = 67748;
        // println!(
        //     "addr-{} | working: {} | {:?} | addr-{} | working: {} | {:?}",
        //     look_at_1,
        //     self.working_heap.ram[look_at_1],
        //     self.heap_mem.ram[look_at_1],
        //     look_at_2,
        //     self.working_heap.ram[look_at_2],
        //     self.heap_mem.ram[look_at_2]
        // );

        // println!("stack: {:?}", self.thread_stack[0].mem);

        if self.stat_detail_lv >= DLV_FULL_LOG {
            if self.holder_out.0 {
                self.stat
                    .holder_contents
                    .push(Some(self.holder_out.1.clone()));
            } else if self.output_fire() {
                self.stat.holder_contents.push(Some(self.out_main_bits()?));
            } else {
                self.stat.holder_contents.push(None);
            }

            self.stat.heap_stm.push(self.stm.value().clone());
            self.stat.serving_id.push(self.holder_in.value().stack_idx);
        }

        if self.stat_detail_lv >= DLV_THREADS {
            let occupied = self
                .thread_stack
                .iter()
                .filter(|stk| stk.elements() != 0)
                .count();
            if self.port_a_fire() {
                self.stat.active_threads -= 1;
            }
            if self.output_fire() {
                self.stat.active_threads += 1;
            }
            if self.out_sub_fire() {
                self.stat.active_threads += 1;
            }
            self.stat.work_threads.push((
                occupied as u8,
                self.stat.active_threads + if *self.stm.value() != Stm::Idle { 1 } else { 0 },
            ));
        }

        if self.stat_detail_lv >= DLV_BUSY_RATE {
            if *self.stm.value() != Stm::Idle {
                self.stat.busy_per_cycle.push(true);
            } else {
                self.stat.busy_per_cycle.push(false);
            }
        }
        if self.stat_detail_lv >= DLV_STM_DIST {
            match *self.stm.value() {
                Stm::Idle => self.stat.stm_cycles[0] += 1,
                Stm::Whnf => self.stat.stm_cycles[1] += 1,
                Stm::Ia => self.stat.stm_cycles[2] += 1,
                Stm::Resume => self.stat.stm_cycles[3] += 1,
            }
        }
        Ok(())
    }

    fn tick_children(&mut self) -> std::result::Result<(), std::string::String> {
        self.decode.active = false;
        self.stm.tick()?;
        for stk in &mut self.thread_stack {
            stk.tick()?
        }
        for stk in &mut self.frame_stack {
            stk.tick()?
        }
        self.heap_mem.tick()?;
        self.working_heap.tick()?;
        self.remote_pins.tick()?;
        self.remote_pin_bypass.tick()?;
        self.working.tick()?;
        self.holder_in.tick()?;
        self.arg_id.tick()?;
        self.addr_holder.tick()?;
        self.ia_addr.tick()?;
        self.non_exist.tick()?;
        self.gc_read_granted.tick()?;
        self.reg_free_addr.tick()
    }
}

#[cfg(test)]
mod par_tests {
    use super::*;

    #[test]
    fn spark_candidate_rejects_working_or_whnf_heap_cells() {
        let mut dh = DrfHeap::new(32);
        dh.heap_mem.ram[11] = [Atom::Prm(AluOp::Add, false), Atom::Int(1), Atom::Int(2),
                               Atom::Nop, Atom::Nop, Atom::Nop, Atom::Nop, Atom::Nop];
        assert!(dh.spark_target_eligible(11));
        dh.working_heap.ram[11] = true;
        assert!(!dh.spark_target_eligible(11));
        dh.working_heap.ram[11] = false;
        dh.heap_mem.ram[11] = [Atom::Int(3), Atom::Nop, Atom::Nop, Atom::Nop,
                               Atom::Nop, Atom::Nop, Atom::Nop, Atom::Nop];
        assert!(!dh.spark_target_eligible(11));
        assert!(!dh.spark_target_eligible(100));
    }

    #[test]
    fn par_reduction_uses_normal_port_a_handshake() {
        let mut dh = DrfHeap::new(32);
        dh.working.connect(&true);
        dh.working.tick().unwrap();
        dh.thread_stack[0].push((false, 0));
        dh.frame_stack[0].push(Default::default());
        dh.input.free_addr_valid = true;
        dh.input.port_a_valid = true;
        dh.input.port_a_bits = ActiveApp {
            stack_idx: 0,
            load: [Atom::Par, Atom::Ptr(11, false, false), Atom::Int(42),
                   Atom::Nop, Atom::Nop, Atom::Nop, Atom::Nop, Atom::Nop],
        };
        // GC does not lock port A for spark rooting anymore.
        assert!(dh.port_a_ready());
        assert!(dh.port_b_ready());
        assert!(dh.spark_valid());
        assert_eq!(dh.spark_bits(), Atom::Ptr(11, false, false));
        dh.tick().unwrap();
        assert!(dh.out_main_valid());
        assert_eq!(dh.out_main_bits().unwrap().load,
                   [Atom::Int(42), Atom::Nop, Atom::Nop, Atom::Nop,
                    Atom::Nop, Atom::Nop, Atom::Nop, Atom::Nop]);
        // A held continuation cannot be overwritten by another accepted par.
        assert!(!dh.port_a_ready());
        assert!(dh.port_b_ready());
    }
}

#[cfg(test)]
#[test]
fn ni_probe_returns_clocked_heap_and_working_bit() {
    let mut dh = DrfHeap::new(32).role(false);
    let node = [Atom::Prm(AluOp::Add, false), Atom::Int(20), Atom::Int(22),
        Atom::Nop, Atom::Nop, Atom::Nop, Atom::Nop, Atom::Nop];
    dh.heap_mem.ram[7] = node;
    dh.working_heap.ram[7] = true;
    dh.input.ni_lock_a = true;
    dh.input.ni_probe = Some(7);
    assert_ne!(dh.ni_probe_data(), (node, true));
    dh.tick().unwrap();
    assert_eq!(dh.ni_probe_data(), (node, true));
    dh.input.ni_probe = Some(8);
    dh.tick().unwrap();
    assert_eq!(dh.ni_probe_data(), (App::default(), false));
}

#[cfg(test)]
#[test]
fn remote_pin_lookup_forwards_simultaneous_write_at_next_edge() {
    let mut dh = DrfHeap::new(16);
    // addr_holder initially addresses zero; pin lookup and RC mirror write
    // both target that cell. The result must not change until the edge.
    dh.input.ni_pin_write = Some((0, true));
    assert!(!dh.remote_target_shared());
    dh.tick().unwrap();
    assert!(dh.remote_target_shared());
    dh.input.ni_pin_write = Some((0, false));
    assert!(dh.remote_target_shared());
    dh.tick().unwrap();
    assert!(!dh.remote_target_shared());
}

#[cfg(test)]
mod comb_cache_tests {
    use super::*;

    #[test]
    fn ia_decode_observes_reservation_changes_without_an_edge() {
        let mut dh = DrfHeap::new(64);
        dh.stm = Register::init(Stm::Ia);
        let mut app = App::default();
        app[..3].copy_from_slice(&[Atom::Prm(AluOp::Add, false),
            Atom::Ptr(10, false, false), Atom::Ptr(11, false, false)]);
        dh.holder_in = Register::init(ActiveApp { stack_idx: 1, load: app });
        dh.arg_id = Register::init(1);
        dh.non_exist = Register::init(true);
        dh.frame_stack[1].mem.push([0; MAX_THREADS]);
        for idx in 1..MAX_THREADS { dh.thread_stack[idx].mem.push((false, idx + 20)); }
        dh.begin_comb();
        let s1 = dh.get_ias1();
        assert_eq!(s1, IAs1::NoExist);
        assert!(matches!(dh.get_ias2(&s1), IAs2::NextStrictArgNewStk));
        dh.input.reserve_thread_zero = true;
        assert!(matches!(dh.get_ias2(&s1), IAs2::NoMoreArgsNoEmit));
        dh.input.reserve_thread_zero = false;
        assert!(matches!(dh.get_ias2(&s1), IAs2::NextStrictArgNewStk));
    }

    #[test]
    fn waiter_cache_tracks_b_address() {
        let mut dh = DrfHeap::new(64);
        dh.thread_stack[1].mem.push((false, 10));
        dh.thread_stack[2].mem.push((false, 11));
        dh.begin_comb();
        dh.input.port_b_bits.heap_addr = 10;
        assert_eq!(dh.waited_by(), Some(1));
        dh.input.port_b_bits.heap_addr = 11;
        assert_eq!(dh.waited_by(), Some(2));
        dh.input.port_b_bits.heap_addr = 12;
        assert_eq!(dh.waited_by(), None);
    }

    #[test]
    fn deref_memo_tracks_split_address_and_remote_pin() {
        let mut dh = DrfHeap::new(64);
        let app = [Atom::Ptr(1, true, false), Atom::Int(1), Atom::Int(2), Atom::Int(3),
            Atom::Int(4), Atom::Int(5), Atom::Int(6), Atom::Int(7)];
        let mut target = App::default();
        target[0] = Atom::Ptr(2, true, false);
        target[1] = Atom::Int(8);
        let first = dh.cached_deref(&app, 0, &target, 30);
        assert_eq!(first.0[0], Atom::Ptr(30, true, false));
        assert_eq!(first.1.unwrap()[0], Atom::Ptr(2, true, false));
        let second = dh.cached_deref(&app, 0, &target, 31);
        assert_eq!(second.0[0], Atom::Ptr(31, true, false));
        dh.input.remote_target_shared = true;
        let third = dh.cached_deref(&app, 0, &target, 31);
        assert_eq!(third.1.unwrap()[0], Atom::Ptr(2, false, false));
        // This key must survive a new clock scope without becoming stale.
        dh.begin_comb();
        assert_eq!(dh.cached_deref(&app, 0, &target, 31), third);
        target[1] = Atom::Int(9);
        assert_ne!(dh.cached_deref(&app, 0, &target, 31), third);
    }
}

#[test]
fn direct_deref_matches_original_for_all_lengths_and_sharing() {
    for app_len in 1..=APP_LENGTH {
        for target_len in 0..=APP_LENGTH {
            for arg_id in 0..app_len {
                for unique in [false, true] {
                    for remote_shared in [false, true] {
                        let mut app = [Atom::Nop; APP_LENGTH];
                        let mut target = [Atom::Nop; APP_LENGTH];
                        for (i, slot) in app[..app_len].iter_mut().enumerate() {
                            *slot = Atom::Int(i as i32);
                        }
                        app[arg_id] = Atom::Ptr(31, unique, false);
                        for (i, slot) in target[..target_len].iter_mut().enumerate() {
                            *slot = match i % 3 {
                                0 => Atom::Ptr(i + 40, true, false),
                                1 => Atom::Ptr(i + 40, true, true),
                                _ => Atom::Int(i as i32),
                            };
                        }
                        let expected = if remote_shared {
                            deref_reference(&app, arg_id, &dash_app(&target), 99)
                        } else { deref_reference(&app, arg_id, &target, 99) };
                        assert_eq!(deref_with_sharing(&app, arg_id, &target, 99, remote_shared), expected);
                    }
                }
            }
        }
    }
    let app = [Atom::Seq, Atom::Ptr(12, false, false), Atom::Int(7),
               Atom::Ptr(14, true, false), Atom::Nop, Atom::Nop, Atom::Nop, Atom::Nop];
    let target = [Atom::Int(11); APP_LENGTH];
    assert_eq!(deref_with_sharing(&app, 1, &target, 99, true),
               deref_reference(&app, 1, &dash_app(&target), 99));
}
