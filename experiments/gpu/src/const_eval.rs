//! Lower a pure Rust `const fn` once, then evaluate independent table entries
//! in parallel. The GPU sees a bounded, branch-free ALU tape, never shader text
//! or a pointer. The CPU oracle uses SSA values, not allocated GPU registers.
use crate::ir::{Inst, MAX_CODE, MAX_DATA, MAX_ELEMENTS, Op, Program};
use anyhow::{Context, Result, bail, ensure};
use std::ops::Range;

const MAX_STEPS: usize = 128;
const REGISTERS: usize = 8;
const TILE: usize = 64;

#[derive(Clone, Copy, Debug)]
enum Value {
    Literal(u32),
    Id(usize), // 0 is the function argument, 1+i the result of step i
}

#[derive(Debug)]
struct Step {
    op: Op,
    wrap: bool,
    lhs: Value,
    rhs: Value,
}

#[derive(Debug)]
pub struct Table {
    pub bytes: Range<usize>,
    index_input: bool,
    steps: Vec<Step>,
    result: Value,
}

pub fn lower(p: &Program) -> Result<Vec<Table>> {
    ensure!(
        p.code.len() <= MAX_CODE && p.data.len() <= MAX_DATA,
        "program too large"
    );
    ensure!(p.maps.len() <= 16, "too many constant maps");
    let mut tables = Vec::new();
    let mut remaining = MAX_ELEMENTS;
    for map in &p.maps {
        ensure!(
            map.len > 0 && map.len <= remaining,
            "constant table size limit"
        );
        remaining -= map.len;
        let end = map
            .offset
            .checked_add(4 * map.len)
            .context("table offset overflow")?;
        ensure!(
            map.offset.is_multiple_of(4) && end <= p.data.len(),
            "invalid table range"
        );
        ensure!(
            tables
                .iter()
                .all(|t: &Table| t.bytes.end <= map.offset || end <= t.bytes.start),
            "overlapping tables"
        );
        let code = p.code.get(map.function..).context("missing const fn")?;
        tables.push(Table::new(code, map.offset..end, map.index_input)?);
    }
    Ok(tables)
}

impl Table {
    /// Standalone const fn: the caller already owns the destination section.
    pub fn indexed(code: &[Inst], out: &mut [u8], threads: usize) -> Result<()> {
        ensure!(
            out.len().is_multiple_of(4) && (1..=MAX_ELEMENTS).contains(&(out.len() / 4)),
            "invalid index table"
        );
        let table = Self::new(code, 0..out.len(), true)?;
        for (i, word) in out.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            *word = (i as u32).to_le_bytes();
        }
        table.evaluate_with(out, threads)
    }

    fn new(code: &[Inst], bytes: Range<usize>, index_input: bool) -> Result<Self> {
        use Op::*;
        let frame = code.first().context("empty const fn")?;
        ensure!(frame.op == Enter && frame.a <= 1024, "invalid const frame");
        let mut locals = vec![None; frame.a as usize + 1];
        locals[0] = Some(Value::Id(0));
        let mut stack = Vec::new();
        let mut steps = Vec::new();
        for &Inst { op, a, b } in code.iter().take(1024).skip(1) {
            match op {
                Imm if b == 0 => stack.push(Value::Literal(a)),
                Load | Store => {
                    let slot = match a as i32 {
                        16 => 0,
                        d if d < 0 && d % 8 == 0 => d.unsigned_abs() as usize / 8,
                        _ => bail!("invalid const slot"),
                    };
                    let local = locals.get_mut(slot).context("const slot outside frame")?;
                    if op == Load {
                        stack.push(local.context("uninitialized const local")?);
                    } else {
                        *local = Some(stack.pop().context("missing const store operand")?);
                    }
                }
                Ret => {
                    ensure!(a == 1 && stack.len() == 1, "expected const fn(u32) -> u32");
                    return Ok(Self {
                        bytes,
                        index_input,
                        steps,
                        result: stack[0],
                    });
                }
                Add | Sub | Mul | And | Or | Xor | Shl | Shr | Rol | Ror | Not if a == 32 => {
                    ensure!(
                        steps.len() < MAX_STEPS,
                        "const fn exceeds {MAX_STEPS} ALU steps"
                    );
                    let rhs = if op == Not {
                        Value::Literal(0)
                    } else {
                        stack.pop().context("missing rhs")?
                    };
                    let lhs = stack.pop().context("missing lhs")?;
                    steps.push(Step {
                        op,
                        wrap: b == 1,
                        lhs,
                        rhs,
                    });
                    stack.push(Value::Id(steps.len()));
                }
                _ => bail!(
                    "unsupported const fn operation {op:?}: expected straight-line u32 arithmetic"
                ),
            }
        }
        bail!("missing return or oversized const fn")
    }

    /// Linear scan, allowing a result to reuse an input on its last use. A
    /// literal occupies no register. No spills to user-addressable storage.
    pub fn packet(&self, data: &[u8]) -> Result<Vec<u32>> {
        let mut last = [0; MAX_STEPS + 1];
        for (pc, step) in self.steps.iter().enumerate() {
            for arg in [step.lhs, step.rhs] {
                if let Value::Id(i) = arg {
                    last[i] = pc;
                }
            }
        }
        if let Value::Id(i) = self.result {
            last[i] = self.steps.len();
        }
        let mut slots = [0u32; MAX_STEPS + 1];
        let mut free_at = [0; REGISTERS];
        free_at[0] = last[0];
        let inputs = if self.index_input {
            &[]
        } else {
            &data[self.bytes.clone()]
        };
        let mut words = Vec::with_capacity(4 + self.steps.len() * 4 + inputs.len() / 4);
        words.extend([self.steps.len() as u32, 0, 0, u32::from(self.index_input)]);
        for (pc, step) in self.steps.iter().enumerate() {
            let dst = free_at
                .iter()
                .position(|&end| end <= pc)
                .context("const fn needs over 8 live registers")?;
            slots[pc + 1] = dst as u32;
            free_at[dst] = last[pc + 1];
            let mut flags = step.op as u32;
            let mut arg = |v, bit| match v {
                Value::Id(i) => slots[i],
                Value::Literal(n) => {
                    flags |= bit;
                    n
                }
            };
            let lhs = arg(step.lhs, 256u32);
            let rhs = arg(step.rhs, 512u32);
            words.extend([flags, dst as u32, lhs, rhs]);
        }
        match self.result {
            Value::Literal(n) => {
                words[1] = n;
                words[2] = 1;
            }
            Value::Id(i) => words[1] = slots[i],
        }
        words.extend(
            inputs
                .as_chunks::<4>()
                .0
                .iter()
                .copied()
                .map(u32::from_le_bytes),
        );
        Ok(words)
    }

    pub fn evaluate(&self, data: &mut [u8], parallel: bool) -> Result<()> {
        self.evaluate_with(data, if parallel { 4 } else { 1 })
    }

    fn evaluate_with(&self, data: &mut [u8], threads: usize) -> Result<()> {
        let bytes = &mut data[self.bytes.clone()];
        if threads <= 1 || bytes.len() < 64 * 1024 {
            return self.tiles(bytes);
        }
        std::thread::scope(|scope| {
            let width = bytes.len().div_ceil(threads).next_multiple_of(TILE * 4);
            let mut chunks = bytes.chunks_mut(width);
            let first = chunks.next().expect("nonempty table");
            let workers: Vec<_> = chunks
                .map(|chunk| scope.spawn(|| self.tiles(chunk)))
                .collect();
            self.tiles(first)?;
            for worker in workers {
                worker
                    .join()
                    .map_err(|_| anyhow::anyhow!("constant worker failed"))??;
            }
            Ok(())
        })
    }

    /// One ALU operation across a cache tile at a time, so the CPU comparison
    /// can auto-vectorize instead of interpreting one bytecode per scalar.
    fn tiles(&self, data: &mut [u8]) -> Result<()> {
        let mut values = [[0u32; TILE]; MAX_STEPS + 1];
        for tile in data.chunks_mut(TILE * 4) {
            let count = tile.len() / 4;
            for (dst, src) in values[0].iter_mut().zip(tile.as_chunks::<4>().0) {
                *dst = u32::from_le_bytes(*src);
            }
            for (i, step) in self.steps.iter().enumerate() {
                let (inputs, out) = values.split_at_mut(i + 1);
                let lhs = step.lhs.tile(inputs);
                let rhs = step.rhs.tile(inputs);
                // Ignore padded lanes, including for overflow checks on the last tile.
                let dst = &mut out[0][..count];
                macro_rules! apply {
                    ($f:expr) => {
                        for j in 0..count {
                            dst[j] = $f(lhs[j], rhs[j]);
                        }
                    };
                }
                macro_rules! arithmetic {
                    ($wrap:ident, $overflowing:ident) => {
                        if step.wrap {
                            apply!(u32::$wrap);
                        } else {
                            // Reduce flags over the tile instead of branching on
                            // every lane. A fault anywhere still rejects the job.
                            let mut overflow = false;
                            for j in 0..count {
                                let (value, error) = lhs[j].$overflowing(rhs[j]);
                                dst[j] = value;
                                overflow |= error;
                            }
                            ensure!(!overflow, "overflow in constant evaluation");
                        }
                    };
                }
                use Op::*;
                match step.op {
                    Add => arithmetic!(wrapping_add, overflowing_add),
                    Sub => arithmetic!(wrapping_sub, overflowing_sub),
                    Mul => arithmetic!(wrapping_mul, overflowing_mul),
                    Shl => arithmetic!(wrapping_shl, overflowing_shl),
                    Shr => arithmetic!(wrapping_shr, overflowing_shr),
                    Rol => apply!(u32::rotate_left),
                    Ror => apply!(u32::rotate_right),
                    And => apply!(|x, y| x & y),
                    Or => apply!(|x, y| x | y),
                    Xor => apply!(|x, y| x ^ y),
                    Not => apply!(|x: u32, _| !x),
                    _ => unreachable!("checked by Table::new"),
                }
            }
            let result = self.result.tile(&values);
            for (dst, n) in tile.as_chunks_mut::<4>().0.iter_mut().zip(result) {
                dst.copy_from_slice(&n.to_le_bytes());
            }
        }
        Ok(())
    }
}

impl Value {
    fn tile(self, values: &[[u32; TILE]]) -> [u32; TILE] {
        match self {
            Value::Id(i) => values[i],
            Value::Literal(n) => [n; TILE],
        }
    }
}
