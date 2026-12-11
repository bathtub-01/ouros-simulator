use crate::hardware::ouros::program::{AluOp, Atom, Program};
use std::sync::LazyLock;
use AluOp::*;
use Atom::*; 
 
// Combinators in this file: 14
#[rustfmt::skip]
pub static FIBPAR: LazyLock<Program> = LazyLock::new(|| { Program {
    heap_img: vec![
        // AExp0
        vec![ // 0 
            Com(1,14),
            Int(20),
        ], 
    ],
    comb_img: vec![
        // AExp0
        vec![ // 0 
            Arg(0, true),
        ], 
        // AExp1
        vec![ // 1 
            Arg(1, true),
        ], 
        // AExp2
        vec![ // 2 
            Arg(2, true),
            Arg(0, true),
            Arg(1, true),
        ], 
        // AExp3
        vec![ // 3 
            Seq,
            Arg(0, false),
            Ptr(0, true, true),
        ], 
        vec![ // 4 
            Prm(Add,false),
            Arg(1, true),
            Arg(0, false),
        ], 
        // AExp4
        vec![ // 5 
            Par,
            Arg(0, false),
            Ptr(0, true, true),
        ], 
        vec![ // 6 
            Com(2,3),
            Arg(1, true),
            Arg(0, false),
        ], 
        // AExp5
        vec![ // 7 
            Com(1,14),
            Ptr(0, true, true),
        ], 
        vec![ // 8 
            Prm(Sub,false),
            Arg(0, true),
            Int(1),
        ], 
        // AExp6
        vec![ // 9 
            Com(1,14),
            Ptr(0, true, true),
        ], 
        vec![ // 10 
            Prm(Sub,false),
            Arg(0, true),
            Int(2),
        ], 
        // AExp7
        vec![ // 11 
            Com(2,5),
            Ptr(1, true, true),
            Ptr(0, true, true),
        ], 
        vec![ // 12 
            Com(1,9),
            Arg(0, false),
        ], 
        vec![ // 13 
            Com(1,7),
            Arg(0, false),
        ], 
        // AExp8
        vec![ // 14 
            Prm(LE,false),
            Arg(0, false),
            Int(10),
            Com(1,11),
            Com(1,23),
            Arg(0, false),
        ], 
        // AExp9
        vec![ // 15 
            Com(1,23),
            Ptr(0, true, true),
        ], 
        vec![ // 16 
            Prm(Sub,false),
            Arg(0, true),
            Int(1),
        ], 
        // AExp10
        vec![ // 17 
            Com(1,23),
            Ptr(0, true, true),
        ], 
        vec![ // 18 
            Prm(Sub,false),
            Arg(0, true),
            Int(2),
        ], 
        // AExp11
        vec![ // 19 
            Prm(Add,false),
            Ptr(1, true, true),
            Ptr(0, true, true),
        ], 
        vec![ // 20 
            Com(1,17),
            Arg(0, false),
        ], 
        vec![ // 21 
            Com(1,15),
            Arg(0, false),
        ], 
        // AExp12
        vec![ // 22 
            Int(1),
        ], 
        // AExp13
        vec![ // 23 
            Prm(LE,false),
            Arg(0, false),
            Int(1),
            Com(1,19),
            Com(1,22),
            Arg(0, false),
        ], 
    ],

}});