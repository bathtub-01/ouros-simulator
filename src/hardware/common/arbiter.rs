use std::array::from_fn;

use crate::hardware::common::Register;
use crate::hw_module::{HwInput, HwModule};

#[derive(Default)]
pub struct ArbiterInput<T: Clone + Default> {
    pub in_valid: Vec<bool>,
    pub in_bits: Vec<T>,
    pub out_ready: bool,
}

impl<T: Clone + Default> HwInput for ArbiterInput<T> {}

/// N:1 round-robin arbiter. As this is mainly a combinatory circuit,
/// always give the inputs before use its outputs.
pub struct RArbiter<T: Clone + Default, const N: usize> {
    pub input: ArbiterInput<T>,
    priority: Register<usize>,
    // A blocked ready/valid output must retain its chosen FIFO head.
    held: Register<Option<usize>>,
}

impl<T: Clone + Default, const N: usize> RArbiter<T, N> {
    pub fn new() -> Self {
        Self {
            input: ArbiterInput {
                in_valid: vec![false; N],
                in_bits: vec![T::default(); N],
                out_ready: true,
            },
            priority: Default::default(),
            held: Default::default(),
        }
    }

    pub fn in_ready(&self, n: usize, select: Option<usize>) -> bool {
        if self.input.out_ready {
            match select {
                None => false,
                Some(p) => p == n,
            }
        } else {
            false
        }
    }

    pub fn in_ready_vec(&self) -> [bool; N] {
        let select = self.select();
        if let Some(s) = select {
            from_fn(|i| if i == s { self.input.out_ready } else { false })
        } else {
            [false; N]
        }
    }

    pub fn out_bits(&self, select: Option<usize>) -> Option<&T> {
        match select {
            None => None,
            Some(p) => Some(&self.input.in_bits[p]),
        }
    }

    pub fn out_valid(&self) -> bool {
        self.input.in_valid.iter().any(|&x| x)
    }

    pub fn select(&self) -> Option<usize> {
        if let Some(p) = *self.held.value() {
            debug_assert!(self.input.in_valid[p], "blocked NoC input lost valid");
            return Some(p);
        }
        for i in 0..N {
            let port = (i + self.priority.value()) % N;
            if self.input.in_valid[port] {
                return Some(port);
            }
        }
        None
    }
}

impl<T: Clone + Default, const N: usize> HwModule for RArbiter<T, N> {
    fn update_local(&mut self) -> Result<(), String> {
        let selected = self.select();
        if self.input.out_ready {
            if let Some(p) = selected { self.priority.connect(&((p + 1) % N)); }
            self.held.connect(&None);
        } else {
            self.held.connect(&selected);
        }
        Ok(())
    }

    fn tick_children(&mut self) -> std::result::Result<(), std::string::String> {
        self.priority.tick()?;
        self.held.tick()
    }
}

/// N:1 priority arbiter, always grant access to ports at lower index.
/// As this is mainly a combinatory circuit, always give the inputs before use its outputs.
pub struct PArbiter<T: Clone + Default, const N: usize> {
    pub input: ArbiterInput<T>,
}

impl<T: Clone + Default, const N: usize> PArbiter<T, N> {
    pub fn new() -> Self {
        Self {
            input: ArbiterInput {
                in_valid: vec![false; N],
                in_bits: vec![T::default(); N],
                out_ready: true,
            },
        }
    }

    pub fn in_ready(&self, n: usize, select: Option<usize>) -> bool {
        if self.input.out_ready {
            match select {
                None => false,
                Some(p) => p == n,
            }
        } else {
            false
        }
    }

    pub fn out_bits(&self, select: Option<usize>) -> Option<&T> {
        match select {
            None => None,
            Some(p) => Some(&self.input.in_bits[p]),
        }
    }

    pub fn out_valid(&self) -> bool {
        self.input.in_valid.iter().any(|&x| x)
    }

    pub fn select(&self) -> Option<usize> {
        self.input.in_valid.iter().position(|&vld| vld)
    }
}

impl<T: Clone + Default, const N: usize> HwModule for PArbiter<T, N> {
    // no local states to update
    fn update_local(&mut self) -> Result<(), String> {
        Ok(())
    }
    fn tick_children(&mut self) -> std::result::Result<(), std::string::String> {
        Ok(())
    }
}

#[test]
fn arbiter_spec() {
    let mut arbiter: RArbiter<u32, 4> = RArbiter::new();

    arbiter.tick();

    for i in 0..50 {
        arbiter.input.link(|input| {
            input.in_bits.iter_mut().zip(0..4).for_each(|(b, idx)| {
                *b = idx + 10;
            });
            input.in_valid.iter_mut().for_each(|v| {
                *v = true;
            });
            input.out_ready = true;
        });
        // println!("priority: {}", arbiter.states.local.priority.value());

        let select = arbiter.select();
        assert_eq!(select, Some((i % 4) as usize));
        assert_eq!(arbiter.out_bits(select), Some(&(i % 4 + 10)));

        for p in 0..4 {
            assert_eq!(arbiter.in_ready(p, select), Some(p) == select);
        }

        arbiter.tick();
    }
}

#[test]
fn round_robin_holds_selected_input_until_fire() {
    let mut arb = RArbiter::<u32, 3>::new();
    arb.input.in_valid[1] = true;
    arb.input.in_bits[1] = 22;
    arb.input.out_ready = false;
    arb.tick().unwrap();
    // An input with higher priority appears while output is blocked.
    arb.input.in_valid[0] = true;
    arb.input.in_bits[0] = 11;
    assert_eq!(arb.select(), Some(1));
    arb.tick().unwrap();
    assert_eq!(arb.out_bits(arb.select()), Some(&22));
    arb.input.out_ready = true;
    arb.tick().unwrap();
    arb.input.in_valid[1] = false;
    assert_eq!(arb.select(), Some(0));
}
