//! Five-port X-first router. Payload storage belongs to the input FIFOs;
//! output arbitration operates only on input indices, never packet copies.
use crate::hw_module::HwModule;

const PORTS: usize = 5;

#[repr(usize)]
#[derive(Clone, Copy)]
pub(crate) enum Port {
    North = 0,
    South = 1,
    West = 2,
    East = 3,
    Local = 4,
}

impl Port {
    const ALL: [Self; PORTS] = [Self::North, Self::South, Self::West, Self::East, Self::Local];
}

#[derive(Default, Clone)]
pub struct Packet<T: Clone + Default> {
    pub source: (u8, u8),
    pub dest: (u8, u8),
    pub load: T,
}

// -- in bits   ->
// -- in valid  ->
// <- in ready  --
// <- out bits  --
// <- out valid --
// -- out ready ->
#[derive(Default)]
pub struct RouterPortIn<T: Clone + Default> {
    pub in_valid: bool,
    pub in_bits: Packet<T>,
    pub out_ready: bool,
}

#[derive(Default)]
pub struct RouterPortOut<T: Clone + Default> {
    pub out_valid: bool,
    pub out_bits: Packet<T>,
    pub in_ready: bool,
}

#[derive(Default)]
pub struct RouterInput<T: Clone + Default> {
    pub north: RouterPortIn<T>,
    pub south: RouterPortIn<T>,
    pub west: RouterPortIn<T>,
    pub east: RouterPortIn<T>,
    pub local: RouterPortIn<T>,
}


impl<T: Clone + Default> RouterInput<T> {
    #[inline]
    fn port(&self, port: Port) -> &RouterPortIn<T> {
        match port {
            Port::North => &self.north,
            Port::South => &self.south,
            Port::West => &self.west,
            Port::East => &self.east,
            Port::Local => &self.local,
        }
    }

    #[inline]
    pub(crate) fn port_mut(&mut self, port: Port) -> &mut RouterPortIn<T> {
        match port {
            Port::North => &mut self.north,
            Port::South => &mut self.south,
            Port::West => &mut self.west,
            Port::East => &mut self.east,
            Port::Local => &mut self.local,
        }
    }
}

/// Inline, depth-two, non-pipelined FIFO. A full queue cannot accept an
/// input on the same edge as a pop, and an empty queue cannot fall through.
/// Slots own their payloads; dequeue drops the old head without copying it.
struct InputBuffer<T: Clone + Default> {
    slots: [Option<Packet<T>>; 2],
    head: usize,
    len: usize,
}

impl<T: Clone + Default> InputBuffer<T> {
    fn new() -> Self {
        Self { slots: [None, None], head: 0, len: 0 }
    }

    #[inline]
    fn ready(&self) -> bool { self.len < 2 }

    #[inline]
    fn front(&self) -> Option<&Packet<T>> {
        self.slots[self.head].as_ref()
    }

    #[inline]
    fn commit(&mut self, pop: bool, push: Option<Packet<T>>) -> bool {
        let head_changed = pop || (self.len == 0 && push.is_some());
        debug_assert!(push.is_none() || self.ready()); // pre-edge capacity
        if pop {
            debug_assert!(self.len != 0);
            self.slots[self.head] = None;
            self.head ^= 1;
            self.len -= 1;
        }
        if let Some(packet) = push {
            let tail = (self.head + self.len) & 1;
            debug_assert!(self.slots[tail].is_none());
            self.slots[tail] = Some(packet);
            self.len += 1;
        }
        head_changed
    }
}

/// The only clocked arbitration state is priority and held. `selected`
/// is a host-side combinational cache of the current input index.
#[derive(Default)]
struct OutputArbiter {
    priority: usize,
    held: Option<usize>,
    selected: Option<usize>,
}

impl OutputArbiter {
    #[inline]
    fn refresh(&mut self, requests: u8) {
        self.selected = if let Some(held) = self.held {
            debug_assert!(requests & (1 << held) != 0, "blocked NoC input lost valid");
            Some(held)
        } else if requests == 0 {
            None
        } else {
            // Search priority..4 first, then wrap to 0..priority-1.
            let upper = requests & (u8::MAX << self.priority);
            Some((if upper != 0 { upper } else { requests }).trailing_zeros() as usize)
        };
    }

    #[inline]
    fn commit(&mut self, ready: bool) {
        if ready {
            if let Some(i) = self.selected {
                self.priority = if i + 1 == PORTS { 0 } else { i + 1 };
            }
            self.held = None;
        } else {
            self.held = self.selected;
        }
    }
}

/// T is the payload type; (x,y) is the router address in the mesh.
pub struct Router<T: Clone + Default> {
    pub input: RouterInput<T>,
    x: u8,
    y: u8,
    buffers: [InputBuffer<T>; PORTS],
    arbiters: [OutputArbiter; PORTS],
    // Pre-edge handshakes and accepted inputs, staged by update_local.
    // No payload is staged for an invalid or backpressured input.
    active_outputs: u8, // derived from selected indices
    pop_mask: u8,
    ready_mask: u8,
    push_mask: u8,
    pushes: [Option<Packet<T>>; PORTS],
}

impl<T: Clone + Default> Router<T> {
    pub fn new(x: u8, y: u8) -> Self {
        Self {
            input: Default::default(), x, y,
            buffers: std::array::from_fn(|_| InputBuffer::new()),
            arbiters: std::array::from_fn(|_| OutputArbiter::default()),
            active_outputs: 0, pop_mask: 0, ready_mask: 0, push_mask: 0,
            pushes: std::array::from_fn(|_| None),
        }
    }

    pub fn coordinates(&self) -> (u8, u8) { (self.x, self.y) }

    #[inline]
    fn output_packet(&self, port: Port) -> Option<&Packet<T>> {
        self.arbiters[port as usize].selected
            .and_then(|i| self.buffers[i].front())
    }

    #[inline]
    fn port_out(&self, port: Port) -> RouterPortOut<T> {
        let packet = self.output_packet(port);
        RouterPortOut {
            out_valid: packet.is_some(),
            out_bits: packet.cloned().unwrap_or_default(),
            in_ready: self.buffers[port as usize].ready(),
        }
    }

    pub fn north_out(&self) -> RouterPortOut<T> { self.port_out(Port::North) }
    pub fn south_out(&self) -> RouterPortOut<T> { self.port_out(Port::South) }
    pub fn west_out(&self) -> RouterPortOut<T> { self.port_out(Port::West) }
    pub fn east_out(&self) -> RouterPortOut<T> { self.port_out(Port::East) }
    pub fn local_out(&self) -> RouterPortOut<T> { self.port_out(Port::Local) }

    /// Wire one direction of a link using the peer's PRE-EDGE state.
    /// Output getters depend only on FIFOs/arbiters, never on assigned inputs.
    /// Consequently this may be called in any order before any router ticks.
    #[inline]
    pub(crate) fn wire_from(&mut self, port: Port, peer: &Self, peer_port: Port) {
        let input = self.input.port_mut(port);
        input.out_ready = peer.buffers[peer_port as usize].ready();
        let packet = peer.output_packet(peer_port);
        input.in_valid = packet.is_some();
        if let Some(packet) = packet { input.in_bits = packet.clone(); }
    }

    #[inline]
    pub(crate) fn wire_local(&mut self, local: &RouterPortIn<T>) {
        let input = &mut self.input.local;
        input.in_valid = local.in_valid;
        input.out_ready = local.out_ready;
        if local.in_valid { input.in_bits = local.in_bits.clone(); }
    }

    // X-first static routing; input and output indices retain the original
    // North, South, West, East, Local order for round-robin arbitration.
    #[inline]
    fn route(&self, (x, y): (u8, u8)) -> Port {
        if x < self.x { Port::West }
        else if x > self.x { Port::East }
        else if y < self.y { Port::South }
        else if y > self.y { Port::North }
        else { Port::Local }
    }

    fn refresh_selections(&mut self) {
        let mut requests = [0u8; PORTS];
        for (i, buffer) in self.buffers.iter().enumerate() {
            if let Some(packet) = buffer.front() {
                requests[self.route(packet.dest) as usize] |= 1 << i;
            }
        }
        self.active_outputs = 0;
        for (i, (arb, requests)) in self.arbiters.iter_mut().zip(requests).enumerate() {
            arb.refresh(requests);
            if arb.selected.is_some() { self.active_outputs |= 1 << i; }
        }
    }
}

impl<T: Clone + Default> HwModule for Router<T> {
    fn update_local(&mut self) -> Result<(), String> {
        self.pop_mask = 0;
        self.ready_mask = 0;
        let previous_pushes = self.push_mask;
        self.push_mask = 0;
        for port in Port::ALL {
            let i = port as usize;
            let input = self.input.port(port);
            if input.out_ready {
                if let Some(selected) = self.arbiters[i].selected {
                    self.ready_mask |= 1 << i;
                    self.pop_mask |= 1 << selected;
                }
            }
            // This tests PRE-EDGE occupancy: no full-FIFO pop/push bypass.
            if input.in_valid && self.buffers[i].ready() {
                self.pushes[i] = Some(input.in_bits.clone());
                self.push_mask |= 1 << i;
            } else if previous_pushes & (1 << i) != 0 {
                // Also support replacing the staged inputs before commit.
                self.pushes[i] = None;
            }
        }
        Ok(())
    }

    fn tick_children(&mut self) -> Result<(), String> {
        // Empty arbiters cannot change either priority or held selection.
        // A blocked nonempty output MUST still latch its selected index.
        let mut active = self.active_outputs;
        while active != 0 {
            let i = active.trailing_zeros() as usize;
            active &= active - 1;
            self.arbiters[i].commit(self.ready_mask & (1 << i) != 0);
        }
        // Touch only FIFOs with a real transfer; do not move empty staging
        // slots (which may contain a wide T) on idle cycles.
        let mut refresh = false;
        let mut transfers = self.pop_mask | self.push_mask;
        while transfers != 0 {
            let i = transfers.trailing_zeros() as usize;
            transfers &= transfers - 1;
            let push = if self.push_mask & (1 << i) != 0 {
                self.pushes[i].take()
            } else { None };
            refresh |= self.buffers[i].commit(self.pop_mask & (1 << i) != 0, push);
        }
        self.push_mask = 0;
        self.pop_mask = 0;
        // A successful arbiter transfer necessarily pops a head. Holding
        // a selection cannot change it. Thus a head change is the only
        // event requiring recomputation (including changed priority).
        if refresh || !crate::hardware::common::comb_cache::enabled() {
            self.refresh_selections();
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "router_reference.rs"]
pub(crate) mod reference;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_mask_matches_round_robin_search() {
        for priority in 0..PORTS {
            for mask in 0u8..(1u8 << PORTS) {
                let mut arb = OutputArbiter { priority, ..Default::default() };
                arb.refresh(mask);
                let expected = (0..PORTS).map(|i| (i + priority) % PORTS)
                    .find(|&i| mask & (1 << i) != 0);
                assert_eq!(arb.selected, expected);
                if let Some(i) = expected {
                    arb.commit(false);
                    arb.refresh(mask | 0b11111);
                    assert_eq!(arb.selected, Some(i));
                    arb.commit(true);
                    assert_eq!(arb.held, None);
                    assert_eq!(arb.priority, (i + 1) % PORTS);
                }
            }
        }
    }

    #[test]
    fn full_buffer_does_not_accept_on_pop_edge() {
        let mut r = Router::<u32>::new(0, 0);
        r.input.local.in_valid = true;
        r.input.local.in_bits.dest = (0, 0);
        r.input.local.in_bits.load = 1;
        r.tick().unwrap();
        assert!(r.local_out().in_ready);
        r.input.local.in_bits.load = 2;
        r.tick().unwrap();
        assert!(!r.local_out().in_ready);
        r.input.local.in_bits.load = 3;
        r.input.local.out_ready = true;
        r.tick().unwrap();
        assert_eq!(r.local_out().out_bits.load, 2);
        assert!(r.local_out().in_ready);
        r.tick().unwrap(); // now accepts 3, simultaneously consumes 2
        assert_eq!(r.local_out().out_bits.load, 3);
        r.input.local.in_valid = false;
        r.tick().unwrap();
        assert!(!r.local_out().out_valid);
    }

    #[test]
    fn cached_router_heads_match_recomputed_heads_under_backpressure() {
        use crate::hardware::common::comb_cache::without_cache;
        let mut cached = Router::<u32>::new(0, 0);
        let mut reference = reference::Router::<u32>::new(0, 0);
        for cycle in 0..40u32 {
            let valid = cycle < 20 && cached.local_out().in_ready;
            let packet = Packet { source: (0, 0), dest: (1, 0), load: cycle };
            cached.input.local.in_valid = valid;
            reference.input.local.in_valid = valid;
            cached.input.local.in_bits = packet.clone();
            reference.input.local.in_bits = packet;
            cached.input.east.out_ready = cycle % 5 == 4 || cycle >= 20;
            reference.input.east.out_ready = cached.input.east.out_ready;
            cached.tick().unwrap();
            without_cache(|| reference.tick()).unwrap();
            let a = cached.east_out(); let b = reference.east_out();
            assert_eq!(a.out_valid, b.out_valid);
            assert_eq!(a.in_ready, b.in_ready);
            assert_eq!((a.out_bits.source, a.out_bits.dest, a.out_bits.load),
                (b.out_bits.source, b.out_bits.dest, b.out_bits.load));
            assert_eq!(cached.local_out().in_ready, reference.local_out().in_ready);
        }
    }
}
