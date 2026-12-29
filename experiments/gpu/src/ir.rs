//! The interface between item lowering, data-parallel evaluation and instruction
//! selection. Every operand occupies one zero-extended stack word. All offsets
//! are bytes except jump targets, which are indices in the instruction stream.

#[repr(u32)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Op {
    Imm = 1, // a = low, b = high
    Load,    // a = signed displacement from rbp as u32
    Store,   // ditto, pops
    Enter,   // a = number of 8-byte local slots
    Ret,     // a = number of args, pops result to rax, callee cleans args
    Call,    // a = target Enter, args pushed left to right, pushes result
    Jump,    // a = target op index
    Jz,      // pop condition and jump if false
    // Arithmetic, logic and comparisons: a = width (32/64), lhs below rhs.
    // b = 1 for explicit wrapping methods. Plain arithmetic checks overflow
    // in constants even though the native runtime uses release semantics.
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    And,
    Or,
    Xor,
    Shl,
    Shr,
    Rol,
    Ror,
    Not,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Narrow, // truncate to u32, then zero extend
    Text,   // a = data offset, b = length, write to stdout
    Print,  // pop and print unsigned decimal
    Bounds, // a = length, check top unsigned index without popping it
    Index,  // a = byte offset into data, pop checked index, push u32 from table
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Inst {
    pub op: Op,
    pub a: u32,
    pub b: u32,
}

impl Inst {
    pub fn new(op: Op, a: u32) -> Self {
        Self { op, a, b: 0 }
    }
}

#[derive(Debug)]
pub struct Map {
    pub function: usize,   // start of the const fn (Enter)
    pub offset: usize,     // aligned byte offset in data: inputs replaced by results
    pub len: usize,        // u32 elements
    pub index_input: bool, // generated i -> f(i), do not upload the input sequence
}

#[derive(Debug, Default)]
pub struct Program {
    pub code: Vec<Inst>,
    pub data: Vec<u8>,
    pub main: usize, // Enter, no arguments, return 0 for ()
    pub maps: Vec<Map>,
}

pub const MAX_SOURCE: usize = 2 * 1024 * 1024;
pub const MAX_CODE: usize = 262_144;
pub const MAX_DATA: usize = 4 * 1024 * 1024;
pub const MAX_ELEMENTS: usize = 262_144;
