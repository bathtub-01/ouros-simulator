// Reducer for combinators:
//          +-----------------+===> spine
// addr <-->| >               |
// input ==>|     Reducer     |
//          |                 |
//          +-----------------+===> app

use std::array;
use std::cmp::max;

use super::alu::compute;
use super::program::*;
use crate::hardware::common::{Register, SinglePortMem};
use crate::hardware::common::comb_cache::{EdgeMemo, Memo};
use crate::hardware::ouros::config::*;
use crate::hardware::ouros::program::{ActiveApp, App, Atom, FrozenApp};
use crate::hardware::utils::fire;
use crate::hw_module::{HwInput, HwModule};

fn dash_atom(atom: &Atom) -> Atom {
    match atom {
        Atom::Ptr(p, _, false) => Atom::Ptr(*p, false, false),
        _ => *atom,
    }
}

#[derive(Default, Clone, PartialEq, Debug)]
// FIX: should we fix capitalisation of variant names?
enum Stm {
    #[default]
    Idle,
    Spine,
    App,
    Special,
}

#[derive(Default)]
pub struct ReducerInput {
    pub in_valid: bool,
    pub in_app: ActiveApp,
    pub spine_ready: bool,
    pub app_ready: bool,
    pub free_addrs: [usize; CONSUMERS_REDUCER],
    pub free_addrs_valid: [bool; CONSUMERS_REDUCER],
    pub search: usize, // for `exist` searching
}

impl HwInput for ReducerInput {}

#[derive(Default)]
pub struct ReducerStat {
    pub busy_cycles: u32,
    pub busy_per_cycle: Vec<bool>,
    pub holder_contents: Vec<Option<ActiveApp>>,
    pub reductions: u32,
    pub blocked_cycles: u32,
    pub gc_stall_cycles: u32,  // gc stall in total
    pub gc_current_stall: u32, // current contiguous stall
    pub gc_longest_stall: u32, // longest contiguous stall
    pub nested_with_ptr: u32,
    pub nested_no_ptr: u32,
}

#[derive(Default)]
struct ReducerDecode {
    active: bool,
    big_spine: EdgeMemo<(), bool>,
    consumed: EdgeMemo<bool, usize>,
    more_comb: EdgeMemo<(), bool>,
    more_spine: EdgeMemo<(), bool>,
    spine: Memo<[usize; CONSUMERS_REDUCER], ActiveApp>,
    app: Memo<[usize; CONSUMERS_REDUCER], FrozenApp>,
}

struct InstKey {
    template: App,
    args: App,
    addresses: [usize; CONSUMERS_REDUCER],
    offset: usize,
}

pub struct Reducer {
    decode: ReducerDecode,
    inst_memo: Memo<InstKey, App>,
    pub input: ReducerInput,
    comb_table: SinglePortMem<App>,
    reg_in: Register<ActiveApp>,
    pub reg_spine: Register<App>,
    addr_regs: [Register<usize>; CONSUMERS_REDUCER],
    reg_arity: Register<u8>,
    reg_stm: Register<Stm>,
    reg_idx: Register<usize>,
    reg_app_mask: Register<bool>,          // to handle blocked SPECIAL
    reg_big_spine_pending: Register<bool>, // for app output
    reg_big_spine_used: Register<bool>,    // for new addr picking
    stat: ReducerStat,
    stat_detail_lv: u8,
}

impl Reducer {
    pub fn new(size: usize) -> Self {
        Self {
            decode: Default::default(),
            inst_memo: Default::default(),
            input: Default::default(),
            comb_table: SinglePortMem::new(size),
            stat: Default::default(),
            stat_detail_lv: Default::default(),
            reg_in: Default::default(),
            addr_regs: Default::default(),
            reg_spine: Default::default(),
            reg_stm: Default::default(),
            reg_idx: Default::default(),
            reg_arity: Default::default(),
            reg_app_mask: Default::default(),
            reg_big_spine_pending: Default::default(),
            reg_big_spine_used: Default::default(),
        }
    }

    pub(crate) fn begin_comb(&mut self) {
        self.decode.active = true;
        self.decode.big_spine.clear();
        self.decode.consumed.clear();
        self.decode.more_comb.clear();
        self.decode.more_spine.clear();
        self.decode.spine.clear();
        self.decode.app.clear();
    }

    pub fn program(mut self, prog: &Vec<Vec<Atom>>) -> Self {
        fn convert(atms: &Vec<Atom>) -> App {
            assert!(atms.len() <= APP_LENGTH);
            let mut app: App = std::array::from_fn(|_| Atom::Nop);
            for (i, atm) in atms.iter().enumerate() {
                app[i] = *atm;
            }
            app
        }
        let img = prog.iter().map(convert).collect();
        self.comb_table.image(&img);
        self
    }

    pub fn detail(mut self, lv: u8) -> Self {
        self.stat_detail_lv = lv;
        self
    }

    pub fn spine_valid(&self) -> bool {
        *self.reg_stm.value() == Stm::Spine
            || (*self.reg_stm.value() == Stm::Special && *self.reg_app_mask.value())
    }

    pub fn spine_bits(&self) -> ActiveApp {
        if self.decode.active {
            self.decode.spine.get_or_compute(
                |key| key == &self.input.free_addrs,
                || (self.input.free_addrs, self.compute_spine_bits()),
            )
        } else { self.compute_spine_bits() }
    }

    fn compute_spine_bits(&self) -> ActiveApp {
        if self.big_spine_now() {
            ActiveApp {
                stack_idx: self.reg_in.value().stack_idx,
                load: {
                    // res = [NEW PTR, remaining tail of *this* reduction]
                    let mut res = App::default();
                    res[0] = Atom::Ptr(self.input.free_addrs[0], true, false);
                    let src = &self.reg_in.value().load
                        [arity_of(&self.reg_in.value().load[0]) as usize + 1..];
                    res[1..][..src.len()].copy_from_slice(src);
                    res
                },
            }
        } else {
            ActiveApp {
                stack_idx: self.reg_in.value().stack_idx,
                load: {
                    if *self.reg_stm.value() == Stm::Special {
                        // Y case
                        let mut res: App = self.reg_in.value().load;
                        res[0] = dash_atom(&self.reg_in.value().load[1]);
                        res[1] = Atom::Ptr(self.input.free_addrs[0], false, false);
                        res
                    } else {
                        let old_spn = &self.reg_in.value().load;
                        let before = *self.reg_arity.value() as usize + 1;
                        let mut res = self.inst(self.comb_table.dout());
                        let after = app_length(&res);
                        // assert!(
                        //     old_spn[before..].iter().filter(|a| !is_nop(a)).count() + after
                        //         <= APP_LENGTH,
                        //     "big spine case not being captured! stm: {:?} old_spn: {:?}; res: {:?}",
                        //     self.reg_stm.value(),
                        //     old_spn,
                        //     res
                        // );
                        for i in 0..(APP_LENGTH - before) {
                            if after + i < APP_LENGTH {
                                res[after + i] = old_spn[before + i];
                            }
                        }
                        res
                    }
                },
            }
        }
    }

    pub fn app_valid(&self) -> bool {
        *self.reg_stm.value() == Stm::App
            || *self.reg_stm.value() == Stm::Special
            || self.big_spine_now()
            || *self.reg_big_spine_pending.value()
    }

    pub fn app_bits(&self) -> FrozenApp {
        let result = if self.decode.active {
            self.decode.app.get_or_compute(
                |key| key == &self.input.free_addrs,
                || (self.input.free_addrs, self.compute_app_bits()),
            )
        } else { self.compute_app_bits() };
        // Keep the existing diagnostic at the observation point, not in the
        // cached calculation (cache hits must not suppress diagnostics).
        if result.heap_addr == 0 && !self.big_spine_now() && !*self.reg_big_spine_pending.value()
            && matches!(self.reg_stm.value(), Stm::App | Stm::Special) {
            println!("reducer emit nested app with addr 0!");
        }
        result
    }

    fn compute_app_bits(&self) -> FrozenApp {
        if self.big_spine_now() || *self.reg_big_spine_pending.value() {
            match self.reg_stm.value() {
                Stm::Spine => FrozenApp {
                    heap_addr: self.input.free_addrs[0],
                    load: self.inst(self.comb_table.dout()),
                },
                _ => FrozenApp {
                    heap_addr: *self.addr_regs[0].value(),
                    load: self.inst(self.reg_spine.value()),
                },
            }
        } else {
            FrozenApp {
                heap_addr: {
                    let r = match self.reg_stm.value() {
                        Stm::Spine | Stm::Idle => 0,
                        Stm::App => {
                            if let Atom::Ptr(p, _, _) =
                                self.reg_spine.value()[*self.reg_idx.value()]
                            {
                                *self.addr_regs[p + if *self.reg_big_spine_used.value() {
                                    1
                                } else {
                                    0
                                }]
                                .value()
                            }
                            //  else if let Atom::Spe(_, _, _, _, p) =
                            //     self.reg_spine.value()[*self.reg_idx.value()]
                            // {
                            //     *self.addr_regs[p].value()
                            // }
                            else {
                                unreachable!()
                            }
                        }
                        Stm::Special => self.input.free_addrs[0],
                    };
                    r
                },
                load: {
                    if *self.reg_stm.value() == Stm::Special {
                        let mut res: App = Default::default();
                        res[0] = dash_atom(&self.reg_in.value().load[1]);
                        res[1] = Atom::Ptr(self.input.free_addrs[0], false, false);
                        res
                    } else {
                        self.inst(self.comb_table.dout())
                    }
                },
            }
        }
    }

    pub fn in_ready(&self) -> bool {
        let state_correct = match *self.reg_stm.value() {
            Stm::Idle => !self.reg_big_spine_pending.value(),
            Stm::Spine => {
                !self.more_comb_app()
                    && !(self.big_spine_now() && !self.input.app_ready)
            }
            Stm::App => {
                fire(self.input.app_ready, self.app_valid())
                    && !self.more_spine_app()
            }
            Stm::Special => fire(self.input.app_ready, self.app_valid()), // Y case
        };
        // demand all input free addrs are valid
        state_correct && self.input.free_addrs_valid.iter().all(|&vld| vld)
    }

    fn big_spine_now(&self) -> bool {
        self.decode.big_spine.get(self.decode.active, (), || self.compute_big_spine())
    }

    fn compute_big_spine(&self) -> bool {
        let template = self.comb_table.dout();
        *self.reg_stm.value() == Stm::Spine
            && app_length(template) + app_length(&self.reg_in.value().load)
                - arity_of(&self.reg_in.value().load[0]) as usize
                - 1
                > APP_LENGTH
    }

    /// for GC stats
    fn stalled(&self) -> bool {
        let state_correct = match *self.reg_stm.value() {
            Stm::Idle => true,
            Stm::Spine => !self.more_comb_app(),
            Stm::App => {
                fire(self.input.app_ready, self.app_valid())
                    && !self.more_spine_app()
            }
            Stm::Special => fire(self.input.app_ready, self.app_valid()),
        };

        state_correct && !self.input.free_addrs_valid.iter().all(|&vld| vld)
    }

    /// The number of heap cells that will be consumed in this cycle
    pub fn addr_consumed(&self) -> usize {
        self.decode.consumed.get(self.decode.active, self.input.app_ready, || self.compute_addr_consumed())
    }

    fn compute_addr_consumed(&self) -> usize {
        if *self.reg_stm.value() == Stm::Spine {
            self.comb_table
                .dout()
                .iter()
                .filter(|a| self.is_nested(a))
                .count()
                + if self.big_spine_now() { 1 } else { 0 }
        } else if *self.reg_stm.value() == Stm::Special && self.input.app_ready {
            1
        } else {
            0
        }
    }

    /// A bit vector indicating whether free addr is demanded at each slot
    pub fn consume_demands(&self) -> [bool; CONSUMERS_REDUCER] {
        let consumed = self.addr_consumed();
        std::array::from_fn(|i| i < consumed)
    }

    /// whether an app is not emitted yet
    pub fn found(&self) -> bool { self.found_at(self.input.search, self.input.free_addrs[0]) }

    pub fn found_at(&self, addr: usize, free_slot0: usize) -> bool {
        if *self.reg_big_spine_pending.value() && addr == *self.addr_regs[0].value() {
            return true;
        }

        match *self.reg_stm.value() {
            Stm::App => {
                let used = if *self.reg_big_spine_used.value() {
                    1
                } else {
                    0
                };
                for atm in self.reg_spine.value().iter().skip(*self.reg_idx.value()) {
                    match atm {
                        Atom::Ptr(p, _, true) => {
                            if addr == *self.addr_regs[*p + used].value() {
                                return true;
                            }
                        }
                        // Atom::Spe(_, _, _, _, p) if self.is_nested(atm) => {
                        //     if self.input.search == *self.addr_regs[*p].value() {
                        //         return true;
                        //     }
                        // }
                        _ => {}
                    }
                }
                false
            }
            Stm::Special => addr == free_slot0,
            _ => false,
        }
    }

    pub fn get_stat(&self) -> &ReducerStat {
        &self.stat
    }

    pub fn in_fire(&self) -> bool {
        fire(self.input.in_valid, self.in_ready())
    }

    fn get_instant(&self, c: &SpeCell) -> Result<i32, String> {
        let in_app = &self.reg_in.value().load;
        match c {
            SpeCell::Arg(arg) => take_int(&in_app[arg + 1]),
            SpeCell::Lit(i) => Ok(*i),
        }
    }

    fn is_instant(&self, c: &SpeCell) -> bool {
        let in_app = &self.reg_in.value().load;
        match c {
            SpeCell::Arg(arg) => is_int(&in_app[arg + 1]),
            SpeCell::Lit(_) => true,
        }
    }

    fn is_nested(&self, a: &Atom) -> bool {
        match a {
            Atom::Ptr(_, _, new) => *new,
            Atom::Spe(_, _, l, r, _) => !(self.is_instant(l) && self.is_instant(r)),
            _ => false,
        }
    }

    fn more_comb_app(&self) -> bool {
        self.decode.more_comb.get(self.decode.active, (), || self.more_app(self.comb_table.dout()))
    }

    fn more_spine_app(&self) -> bool {
        self.decode.more_spine.get(self.decode.active, (), || self.more_app(self.reg_spine.value()))
    }

    fn more_app(&self, app: &App) -> bool {
        let idx = *self.reg_idx.value() + 1;
        app.iter().skip(idx).any(|a| self.is_nested(a))
    }

    fn find_app(&self, app: &App) -> usize {
        let idx = *self.reg_idx.value() + 1;
        // x x x o * o o o
        // 0 1 2 3 4 5 6 7
        idx + app
            .iter()
            .skip(idx)
            .position(|a| self.is_nested(a))
            .unwrap()
    }

    // instantiate an app from template

    fn inst(&self, app: &App) -> App {
        let addresses = match *self.reg_stm.value() {
            Stm::Spine => self.input.free_addrs,
            _ => array::from_fn(|i| *self.addr_regs[i].value()),
        };
        let offset = if self.big_spine_now() || *self.reg_big_spine_used.value() { 1 } else { 0 };
        let args = &self.reg_in.value().load;
        self.inst_memo.get_or_compute(
            |key| key.offset == offset && key.addresses == addresses
                && &key.template == app && &key.args == args,
            || {
                let mut res = *app;
                for atom in &mut res {
                    match *atom {
                        Atom::Ptr(p, _, true) => {
                            *atom = Atom::Ptr(addresses[p + offset], true, false);
                        }
                        Atom::Arg(arg, unq) => {
                            let mut value = args[arg + 1];
                            if let Atom::Ptr(p, unique, false) = value {
                                value = Atom::Ptr(p, unq && unique, false);
                            }
                            *atom = value;
                        }
                        _ => {}
                    }
                }
                (InstKey { template: *app, args: *args, addresses, offset }, res)
            },
        )
    }

    fn step_next(&mut self) -> Result<(), String> {
        Ok(if self.in_fire() {
            self.reg_in.connect(&self.input.in_app);
            self.reg_idx.connect(&0);
            self.reg_big_spine_used.connect(&false);

            match self.input.in_app.load[0] {
                Atom::Com(arity, addr) => {
                    self.reg_stm.connect(&Stm::Spine);
                    self.reg_arity.connect(&arity);
                    self.comb_table.read(addr)
                }
                Atom::Con(_, fields, idx) => {
                    self.reg_stm.connect(&Stm::Spine);
                    if let Atom::Tab(base, free_vars) = self.input.in_app.load[fields + 1] {
                        self.reg_in.input.load[0] = Atom::Com(0, base + idx);
                        self.reg_arity.connect(&(fields as u8 + free_vars + 1));
                        self.comb_table.read(base + idx);
                    } else {
                        return Err("panic during step".to_string()); // p_anic!()
                    }
                }
                Atom::Y => {
                    self.reg_app_mask.connect(&true);
                    self.reg_stm.connect(&Stm::Special);
                }
                _ => return Err("panic during step".to_string()), // t_odo!(),
            };
        } else {
            self.reg_stm.connect(&Stm::Idle);
        })
    }
}

impl HwModule for Reducer {
    fn update_local(&mut self) -> Result<(), String> {
        self.comb_table.input.default_input();
        match *self.reg_stm.value() {
            Stm::Idle => {
                self.step_next()?;
            }
            Stm::Spine => {
                // !NOTE! We are assuming this state won't be blocked.
                let template = self.comb_table.dout();
                self.reg_spine.connect(template);
                self.addr_regs
                    .iter_mut()
                    .zip(self.input.free_addrs)
                    .for_each(|(reg, addr)| {
                        reg.connect(&addr);
                    });

                if self.big_spine_now() {
                    self.reg_big_spine_pending.connect(&true);
                    self.reg_big_spine_used.connect(&true);
                }

                if self.more_comb_app() {
                    let founded = self.find_app(template);
                    self.reg_stm.connect(&Stm::App);
                    self.reg_idx.connect(&founded);
                    self.comb_table.read(
                        get_comb_addr(&self.reg_in.value().load[0])
                            + get_ptr(&template[founded])
                            + 1,
                    );
                } else {
                    self.step_next()?;
                }
            }
            Stm::App => {
                let template = self.reg_spine.value();
                if !*self.reg_big_spine_pending.value()
                    && fire(self.input.app_ready, self.app_valid())
                {
                    if self.more_spine_app() {
                        let founded = self.find_app(template);
                        self.reg_idx.connect(&founded);
                        self.comb_table.read(
                            get_comb_addr(&self.reg_in.value().load[0])
                                + get_ptr(&template[founded])
                                + 1,
                        );
                    } else {
                        self.step_next()?;
                    }
                } else {
                    // fail to fire, keep reading
                    self.comb_table.read(
                        get_comb_addr(&self.reg_in.value().load[0])
                            + get_ptr(&template[*self.reg_idx.value()])
                            + 1,
                    );
                }
            }
            Stm::Special => {
                self.reg_app_mask.connect(&false);
                if fire(self.input.app_ready, self.app_valid()) {
                    self.step_next()?;
                }
            }
        }

        if self.app_valid() && self.input.app_ready {
            self.reg_big_spine_pending.connect(&false);
        }

        if self.spine_valid() && !self.input.spine_ready {
            return Err("spine leaked".to_string()); // p_anic!(); println!("spine leaked!: {:?}", self.spine_bits());
        }

        // if self.spine_valid() {
        //     println!(
        //         "reducer: spine{:?}, app{:?}, app-ready:{}, pending-input:{}, pending: {}, stm: {:?}",
        //         self.spine_bits(),
        //         self.app_bits(),
        //         self.input.app_ready,
        //         self.reg_big_spine_pending.input,
        //         self.reg_big_spine_pending.value(),
        //         self.reg_stm.value()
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

    fn update_stat(&mut self) -> Result<(), String> {
        if self.in_fire() {
            self.stat.reductions += 1;
        }

        if self.stat_detail_lv >= DLV_GC {
            if fire(self.input.app_ready, self.app_valid()) {
                if self.app_bits().load.iter().any(is_ptr) {
                    self.stat.nested_with_ptr += 1;
                } else {
                    self.stat.nested_no_ptr += 1;
                }
            }
        }

        if self.stat_detail_lv >= DLV_BUSY_RATE {
            if *self.reg_stm.value() != Stm::Idle && self.input.app_ready {
                self.stat.busy_cycles += 1;
                self.stat.busy_per_cycle.push(true);
                // if self.input.in_valid {
                //     self.stat.blocked_cycles += 1;
                // }
            } else {
                self.stat.busy_per_cycle.push(false);
            }
        }

        Ok(if self.stat_detail_lv >= DLV_FULL_LOG {
            if self.spine_valid() {
                self.stat.holder_contents.push(Some(self.spine_bits()));
            } else {
                self.stat.holder_contents.push(None);
            }
        })
    }

    fn tick_children(&mut self) -> std::result::Result<(), std::string::String> {
        self.decode.active = false;
        self.comb_table.tick()?;
        self.reg_in.tick()?;
        for reg in self.addr_regs.iter_mut() {
            reg.tick()?;
        }
        self.reg_spine.tick()?;
        self.reg_arity.tick()?;
        self.reg_stm.tick()?;
        self.reg_idx.tick()?;
        self.reg_app_mask.tick()?;
        self.reg_big_spine_pending.tick()?;
        self.reg_big_spine_used.tick()
    }
}

#[cfg(test)]
mod comb_cache_tests {
    use super::*;

    #[test]
    fn reducer_spine_and_app_track_live_addresses() {
        let mut r = Reducer::new(8);
        let mut template = App::default();
        template[0] = Atom::Ptr(0, true, true);
        r.comb_table.image(&vec![template]);
        r.comb_table.read(0);
        r.comb_table.tick().unwrap();
        r.reg_stm = Register::init(Stm::Spine);
        r.reg_arity = Register::init(1);
        let mut load = App::default();
        load[..2].copy_from_slice(&[Atom::Com(1, 0), Atom::Int(42)]);
        r.reg_in = Register::init(ActiveApp { stack_idx: 2, load });
        r.begin_comb();
        r.input.free_addrs[0] = 12;
        assert_eq!(r.spine_bits().load[0], Atom::Ptr(12, true, false));
        assert_eq!(r.app_bits().load[0], Atom::Ptr(12, true, false));
        r.input.free_addrs[0] = 13;
        assert_eq!(r.spine_bits().load[0], Atom::Ptr(13, true, false));
        assert_eq!(r.app_bits().load[0], Atom::Ptr(13, true, false));
        // A new current-state scope must not retain the old output.
        r.reg_stm = Register::init(Stm::Special);
        r.begin_comb();
        r.input.app_ready = false;
        assert_eq!(r.addr_consumed(), 0);
        r.input.app_ready = true;
        assert_eq!(r.addr_consumed(), 1);
        assert_eq!(r.spine_bits().load[1], Atom::Ptr(13, false, false));
    }
}
