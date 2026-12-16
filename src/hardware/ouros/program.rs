use crate::hardware::ouros::combinator::Arity;
use crate::hardware::ouros::config::APP_LENGTH;
use std::fmt;

#[derive(Clone, Copy, PartialEq, Debug)]
// FIX: should we fix capitalisation of variant names?
pub enum AluOp {
    EQ,
    LE,
    LT,
    Add,
    Sub,
    Mul,
}

type Unique = bool;
type NewCell = bool;
type RevCond = bool;
type Index = usize;
type Fields = usize;
type FreeVars = u8;

/// A globally routable heap reference; ordinary Ptr remains local.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct GlobalAddr {
    pub pe: (u8, u8),
    pub addr: usize,
}

/// Compiler-image syntax. Only used before loading the simulator memories.
#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub enum Atom {
    #[default]
    Nop,
    Ptr(usize, Unique, NewCell),
    Com(Arity, usize),
    Con(Arity, Fields, Index),
    Tab(usize, FreeVars),
    Int(i32),
    Prm(AluOp, RevCond),
    Y,
    Seq,
    Par,
    FetchMe(GlobalAddr),
    Arg(usize, Unique),
    Try,
    E(u8),
}

impl fmt::Display for Atom {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Atom::Nop => write!(f, "NOP"),
            Atom::Ptr(p, unique, _) => write!(f, "PTR({},{})", p, unique),
            Atom::Com(arity, ptr) => write!(f, "COM({}, {})", arity, ptr),
            Atom::Int(n) => write!(f, "INT({})", n),
            Atom::Prm(p, inv) => write!(f, "PRM({:?}, {})", p, inv),
            Atom::Y => write!(f, "Y"),
            Atom::Seq => write!(f, "SEQ"),
            Atom::Par => write!(f, "PAR"),
            Atom::FetchMe(g) => write!(f, "FETCHME({:?}:{})", g.pe, g.addr),
            Atom::Arg(arg, _) => write!(f, "ARG({})", arg),
            Atom::E(e) => write!(f, "ERR({})", e),
            Atom::Try => write!(f, "TRY"),
            Atom::Con(a, fields, i) => write!(f, "CON({}, {}, {})", a, fields, i),
            Atom::Tab(base, fv) => write!(f, "TAB({}, {})", base, fv),
        }
    }
}

/// Runtime atom: canonical 64-bit host encoding, not an RTL wire format.
/// Low four bits are the tag; bits 4..36 hold a full 32-bit payload.
/// Auxiliary flags/arity/coordinates occupy bits 36..52.
#[repr(transparent)]
#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct PackedAtom(u64);

const TAG_MASK: u64 = 15;
const PTR: u64 = 1;
const COM: u64 = 2;
const INT: u64 = 3;
const PRM: u64 = 4;
const Y_TAG: u64 = 5;
const SEQ: u64 = 6;
const PAR: u64 = 7;
const FETCH: u64 = 8;
const ARG: u64 = 9;
const CON: u64 = 10;
const TAB: u64 = 11;
const TRY: u64 = 12;
const ERR: u64 = 13;
const UNIQUE: u64 = 1 << 36;
const NEW_CELL: u64 = 1 << 37;

#[allow(non_snake_case, non_upper_case_globals)]
impl PackedAtom {
    pub const Nop: Self = Self(0);
    pub const Y: Self = Self(Y_TAG);
    pub const Seq: Self = Self(SEQ);
    pub const Par: Self = Self(PAR);
    pub const Try: Self = Self(TRY);

    #[inline] const fn payload(n: usize) -> u64 {
        assert!(n <= u32::MAX as usize, "Atom address/index exceeds 32 bits");
        (n as u64) << 4
    }
    #[inline] pub const fn Ptr(addr: usize, unique: bool, new: bool) -> Self {
        Self(PTR | Self::payload(addr) | ((unique as u64) << 36) | ((new as u64) << 37))
    }
    #[inline] pub const fn Com(arity: Arity, addr: usize) -> Self {
        Self(COM | Self::payload(addr) | ((arity as u64) << 36))
    }
    #[inline] pub const fn Int(n: i32) -> Self { Self(INT | ((n as u32 as u64) << 4)) }
    #[inline] pub const fn Prm(op: AluOp, rev: bool) -> Self {
        let op = match op { AluOp::EQ => 0, AluOp::LE => 1, AluOp::LT => 2,
                            AluOp::Add => 3, AluOp::Sub => 4, AluOp::Mul => 5 };
        Self(PRM | (op << 4) | ((rev as u64) << 36))
    }
    #[inline] pub const fn FetchMe(g: GlobalAddr) -> Self {
        Self(FETCH | Self::payload(g.addr) | ((g.pe.0 as u64) << 36) | ((g.pe.1 as u64) << 44))
    }
    #[inline] pub const fn Arg(index: usize, unique: bool) -> Self {
        Self(ARG | Self::payload(index) | ((unique as u64) << 36))
    }
    #[inline] pub const fn Con(arity: Arity, fields: usize, index: usize) -> Self {
        assert!(fields <= u8::MAX as usize, "Atom constructor field count exceeds 8 bits");
        Self(CON | Self::payload(index) | ((arity as u64) << 36) | ((fields as u64) << 44))
    }
    #[inline] pub const fn Tab(base: usize, free_vars: u8) -> Self {
        Self(TAB | Self::payload(base) | ((free_vars as u64) << 36))
    }
    #[inline] pub const fn E(e: u8) -> Self { Self(ERR | ((e as u64) << 4)) }

    #[inline] const fn tag(self) -> u64 { self.0 & TAG_MASK }
    #[inline] const fn data(self) -> u32 { (self.0 >> 4) as u32 }
    #[inline] const fn aux(self) -> u8 { (self.0 >> 36) as u8 }
    #[inline] const fn aux2(self) -> u8 { (self.0 >> 44) as u8 }
    #[inline] pub const fn ptr_parts(self) -> Option<(usize, bool, bool)> {
        if self.tag() == PTR { Some((self.data() as usize, self.0 & UNIQUE != 0, self.0 & NEW_CELL != 0)) }
        else { None }
    }
    #[inline] pub const fn fetch_target(self) -> Option<GlobalAddr> {
        if self.tag() == FETCH { Some(GlobalAddr { pe: (self.aux(), self.aux2()), addr: self.data() as usize }) }
        else { None }
    }
    #[inline] pub const fn is_fetch(self) -> bool { self.tag() == FETCH }
    #[inline] pub const fn dashed(self) -> Self {
        if self.tag() == PTR && self.0 & NEW_CELL == 0 { Self(self.0 & !UNIQUE) } else { self }
    }
    #[inline] pub const fn with_arg_uniqueness(self, unique: bool) -> Self {
        if unique { self } else { self.dashed() }
    }
    #[inline] pub const fn comb_parts(self) -> Option<(Arity, usize)> {
        if self.tag() == COM { Some((self.aux(), self.data() as usize)) } else { None }
    }
    #[inline] pub const fn con_parts(self) -> Option<(Arity, usize, usize)> {
        if self.tag() == CON { Some((self.aux(), self.aux2() as usize, self.data() as usize)) } else { None }
    }
    #[inline] pub const fn tab_parts(self) -> Option<(usize, u8)> {
        if self.tag() == TAB { Some((self.data() as usize, self.aux())) } else { None }
    }
    #[inline] pub const fn arg_parts(self) -> Option<(usize, bool)> {
        if self.tag() == ARG { Some((self.data() as usize, self.0 & UNIQUE != 0)) } else { None }
    }
    #[inline] pub const fn prm_parts(self) -> Option<(AluOp, bool)> {
        if self.tag() != PRM { return None; }
        let op = match self.data() { 0 => AluOp::EQ, 1 => AluOp::LE, 2 => AluOp::LT,
            3 => AluOp::Add, 4 => AluOp::Sub, 5 => AluOp::Mul, _ => panic!("invalid primitive") };
        Some((op, self.0 & UNIQUE != 0))
    }
    /// Decode for diagnostics and source-image conversion; hot paths use bit tests.
    #[inline] pub fn decode(self) -> Atom {
        match self.tag() {
            0 => Atom::Nop,
            PTR => { let (p,u,n) = self.ptr_parts().unwrap(); Atom::Ptr(p,u,n) },
            COM => Atom::Com(self.aux(), self.data() as usize),
            INT => Atom::Int(self.data() as i32),
            PRM => { let (op, rev) = self.prm_parts().unwrap(); Atom::Prm(op,rev) },
            Y_TAG => Atom::Y, SEQ => Atom::Seq, PAR => Atom::Par,
            FETCH => Atom::FetchMe(self.fetch_target().unwrap()),
            ARG => Atom::Arg(self.data() as usize, self.0 & UNIQUE != 0),
            CON => Atom::Con(self.aux(), self.aux2() as usize, self.data() as usize),
            TAB => Atom::Tab(self.data() as usize, self.aux()),
            TRY => Atom::Try, ERR => Atom::E(self.data() as u8),
            _ => unreachable!("invalid packed Atom tag"),
        }
    }
}

impl From<Atom> for PackedAtom {
    fn from(atom: Atom) -> Self {
        match atom {
            Atom::Nop => Self::Nop, Atom::Y => Self::Y, Atom::Seq => Self::Seq,
            Atom::Par => Self::Par, Atom::Try => Self::Try,
            Atom::Ptr(p,u,n) => Self::Ptr(p,u,n), Atom::Com(a,p) => Self::Com(a,p),
            Atom::Int(n) => Self::Int(n), Atom::Prm(op,r) => Self::Prm(op,r),
            Atom::FetchMe(g) => Self::FetchMe(g), Atom::Arg(i,u) => Self::Arg(i,u),
            Atom::Con(a,f,i) => Self::Con(a,f,i), Atom::Tab(b,f) => Self::Tab(b,f),
            Atom::E(e) => Self::E(e),
        }
    }
}
impl fmt::Debug for PackedAtom {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { fmt::Debug::fmt(&self.decode(), f) }
}
impl fmt::Display for PackedAtom {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { fmt::Display::fmt(&self.decode(), f) }
}

pub type App = [PackedAtom; APP_LENGTH];
const _: () = assert!(std::mem::size_of::<PackedAtom>() == 8);
const _: () = assert!(std::mem::size_of::<App>() == 8 * APP_LENGTH);

/// Convert compiler image cells only at load time.
pub fn pack_app(atoms: &[Atom]) -> App {
    assert!(atoms.len() <= APP_LENGTH);
    let mut app = [PackedAtom::Nop; APP_LENGTH];
    for (dst, &src) in app.iter_mut().zip(atoms) { *dst = src.into(); }
    app
}

#[derive(Default, Clone, Debug)]
pub struct ActiveApp {
    pub stack_idx: u8,
    pub load: App,
}

#[derive(Default, Clone, Debug)]
pub struct FrozenApp {
    pub heap_addr: usize,
    pub load: App,
}

/// For compiler generated programs. Using `Vec<Vec<Atom>>` instead of
/// `Vec<App>` will make the compiler side easier..
// pub type Program = Vec<Vec<Atom>>;
pub struct Program {
    pub heap_img: Vec<Vec<Atom>>,
    pub comb_img: Vec<Vec<Atom>>,
}

#[inline]
pub fn arity_of(atom: &PackedAtom) -> u8 {
    match atom.tag() {
        COM | CON => atom.aux(),
        PRM | SEQ | PAR | TRY => 2,
        INT | Y_TAG => 1,
        _ => 0,
    }
}

#[inline]
pub fn app_length(app: &App) -> usize {
    app.iter().position(|a| *a == PackedAtom::Nop).unwrap_or(APP_LENGTH)
}

#[inline]
pub fn is_whnf(app: &App) -> bool { arity_of(&app[0]) >= app_length(app) as u8 }
#[inline]
pub fn is_saturated_par(app: &App) -> bool { app[0] == PackedAtom::Par && app_length(app) >= 3 }
pub fn par_continuation(app: &App) -> App {
    debug_assert!(is_saturated_par(app));
    let mut continuation = [PackedAtom::Nop; APP_LENGTH];
    let len = app_length(app);
    continuation[..len - 2].copy_from_slice(&app[2..len]);
    continuation
}
#[inline] pub fn is_seq(atom: &PackedAtom) -> bool { *atom == PackedAtom::Seq }
#[inline] pub fn is_nop(atom: &PackedAtom) -> bool { *atom == PackedAtom::Nop }
#[inline] pub fn is_ptr(atom: &PackedAtom) -> bool { atom.tag() == PTR }
#[inline] pub fn get_ptr(atom: &PackedAtom) -> usize {
    assert!(is_ptr(atom), "not a local pointer"); atom.data() as usize
}
#[inline] pub fn is_unique_ptr(a: &PackedAtom) -> bool { a.tag() == PTR && a.0 & UNIQUE != 0 }
#[inline] pub fn is_new(atom: &PackedAtom) -> bool { atom.tag() == PTR && atom.0 & NEW_CELL != 0 }
#[inline] pub fn is_lit_atom(atom: &PackedAtom) -> bool { !matches!(atom.tag(), 0 | PTR | FETCH) }
#[inline] pub fn is_comb(atom: &PackedAtom) -> bool { matches!(atom.tag(), COM | Y_TAG) }
#[inline] pub fn get_comb_addr(atom: &PackedAtom) -> usize {
    assert!(atom.tag() == COM, "not a combinator"); atom.data() as usize
}
#[inline] pub fn is_int(atom: &PackedAtom) -> bool { atom.tag() == INT }
#[inline] pub fn take_int(atom: &PackedAtom) -> Result<i32, String> {
    if is_int(atom) { Ok(atom.data() as i32) } else { Err("atom not an INT: {:?}".to_string()) }
}
#[inline] pub fn is_prm(atom: &PackedAtom) -> bool { atom.tag() == PRM }
#[inline] pub fn is_try(atom: &PackedAtom) -> bool { atom.tag() == TRY }
#[inline] pub fn is_con(atom: &PackedAtom) -> bool { atom.tag() == CON }

#[cfg(test)]
mod packed_tests {
    use super::*;
    #[test]
    fn all_tags_round_trip_and_keep_debug() {
        let max = u32::MAX as usize;
        let mut atoms = vec![Atom::Nop, Atom::Y, Atom::Seq, Atom::Par, Atom::Try,
            Atom::Int(i32::MIN), Atom::Int(i32::MAX), Atom::Int(-1), Atom::Int(0),
            Atom::Com(255,max), Atom::Arg(max,true), Atom::Arg(0,false),
            Atom::Con(255,255,max), Atom::Tab(max,255), Atom::E(255),
            Atom::FetchMe(GlobalAddr { pe: (255,254), addr: max })];
        for u in [false,true] { for n in [false,true] { atoms.push(Atom::Ptr(max,u,n)); atoms.push(Atom::Ptr(0,u,n)); } }
        for op in [AluOp::EQ,AluOp::LE,AluOp::LT,AluOp::Add,AluOp::Sub,AluOp::Mul] {
            for rev in [false,true] { atoms.push(Atom::Prm(op,rev)); }
        }
        for a in atoms {
            let p = PackedAtom::from(a);
            assert_eq!(p.decode(), a);
            assert_eq!(format!("{p:?}"), format!("{a:?}"));
            assert_eq!(p.to_string(), a.to_string());
            // Independent enum-based oracle for the original helper semantics.
            assert_eq!(is_ptr(&p), matches!(a, Atom::Ptr(..)));
            assert_eq!(is_unique_ptr(&p), matches!(a, Atom::Ptr(_, true, _)));
            assert_eq!(is_new(&p), matches!(a, Atom::Ptr(_, _, true)));
            assert_eq!(is_lit_atom(&p), !matches!(a, Atom::Nop | Atom::Ptr(..) | Atom::FetchMe(_)));
            assert_eq!(is_comb(&p), matches!(a, Atom::Com(..) | Atom::Y));
            assert_eq!(is_con(&p), matches!(a, Atom::Con(..)));
            assert_eq!(is_int(&p), matches!(a, Atom::Int(_)));
            assert_eq!(is_prm(&p), matches!(a, Atom::Prm(..)));
            assert_eq!(is_nop(&p), matches!(a, Atom::Nop));
            assert_eq!(is_seq(&p), matches!(a, Atom::Seq));
            assert_eq!(is_try(&p), matches!(a, Atom::Try));
            let arity = match a {
                Atom::Com(n, _) | Atom::Con(n, _, _) => n,
                Atom::Prm(..) | Atom::Seq | Atom::Par | Atom::Try => 2,
                Atom::Int(_) | Atom::Y => 1,
                _ => 0,
            };
            assert_eq!(arity_of(&p), arity);
            let dashed = match a { Atom::Ptr(addr, _, false) => Atom::Ptr(addr, false, false), _ => a };
            assert_eq!(p.dashed().decode(), dashed);
            assert_eq!(p.with_arg_uniqueness(false).decode(), dashed);
            assert_eq!(p.with_arg_uniqueness(true).decode(), a);
            match a {
                Atom::Ptr(addr, u, n) => { assert_eq!(p.ptr_parts(), Some((addr, u, n))); assert_eq!(get_ptr(&p), addr); }
                Atom::Com(n, addr) => { assert_eq!(p.comb_parts(), Some((n, addr))); assert_eq!(get_comb_addr(&p), addr); }
                Atom::Con(n, f, i) => assert_eq!(p.con_parts(), Some((n, f, i))),
                Atom::Tab(b, f) => assert_eq!(p.tab_parts(), Some((b, f))),
                Atom::Arg(i, u) => assert_eq!(p.arg_parts(), Some((i, u))),
                Atom::Int(n) => assert_eq!(take_int(&p), Ok(n)),
                Atom::Prm(op, r) => assert_eq!(p.prm_parts(), Some((op, r))),
                Atom::FetchMe(g) => assert_eq!(p.fetch_target(), Some(g)),
                _ => (),
            }
        }
        assert_eq!(PackedAtom::default(), PackedAtom::Nop);
        assert_eq!(std::mem::size_of::<App>(),64);
    }
    #[test]
    fn dashing_does_not_touch_template_ptrs_or_literals() {
        assert_eq!(PackedAtom::Ptr(7,true,false).dashed(), PackedAtom::Ptr(7,false,false));
        assert_eq!(PackedAtom::Ptr(7,true,true).dashed(), PackedAtom::Ptr(7,true,true));
        assert_eq!(PackedAtom::Int(-1).dashed(), PackedAtom::Int(-1));
    }
    #[cfg(target_pointer_width = "64")]
    #[test]
    #[should_panic(expected = "Atom address/index exceeds 32 bits")]
    fn no_silent_address_truncation() { let _ = PackedAtom::Ptr(u32::MAX as usize + 1,false,false); }
    #[test]
    fn app_length_spec() {
        let a = pack_app(&[Atom::Ptr(0,false,false),Atom::Int(1),Atom::Int(2),Atom::Int(3)]);
        assert_eq!(app_length(&a),4);
        assert_eq!(app_length(&[PackedAtom::Y;APP_LENGTH]),APP_LENGTH);
    }
    #[test]
    fn par_reduction_spec() {
        let a = pack_app(&[Atom::Par,Atom::Ptr(7,false,false),Atom::Com(2,40),Atom::Int(1),Atom::Int(2)]);
        assert!(!is_whnf(&a));
        assert_eq!(par_continuation(&a),pack_app(&[Atom::Com(2,40),Atom::Int(1),Atom::Int(2)]));
        let partial = pack_app(&[Atom::Par,Atom::Int(1)]);
        assert!(is_whnf(&partial)); assert!(!is_saturated_par(&partial));
    }
}
