//! A deliberately small, single-file Rust 2024 front end. Collect signatures
//! first. Lower each body to a typed stack program, resolving unsuffixed
//! integers from their uses, even when a later assignment determines a width.
mod lex;
mod maps;
#[cfg(test)]
mod tests;

use crate::ir::{Inst, MAX_CODE, MAX_DATA, MAX_SOURCE, Op, Program};
use anyhow::{Context, Result, bail, ensure};
use lex::{lex, number};
use std::collections::HashMap;

const MAX_DEPTH: usize = 48;
const MAX_LOCALS: u32 = 1024;
const MAX_ARGS: usize = 128;

/// Independent input to the Warp oracle: no GPU tokens, IR, names or offsets.
pub fn leaf(source: &str) -> Result<(&str, Program)> {
    ensure!(source.len() <= 1024, "Warp source exceeds 1024 bytes");
    let mut p = Parser {
        tokens: lex(source)?,
        ..Parser::default()
    };
    p.expect("const")?;
    p.expect("fn")?;
    let name = p.ident()?;
    let item = p.signature(name, true)?;
    p.items.insert(name, item);
    ensure!(p.peek().is_empty(), "expected one const fn");
    p.bodies(0)?;
    Ok((name, p.out))
}

pub fn parse(source: &str) -> Result<Program> {
    ensure!(source.len() <= MAX_SOURCE, "source too large");
    let mut p = Parser {
        tokens: lex(source)?,
        ..Parser::default()
    };
    if let Err(e) = p.program() {
        let offset = p.peek().as_ptr() as usize - source.as_ptr() as usize;
        let before = &source[..offset];
        let line = before.bytes().filter(|&b| b == b'\n').count() + 1;
        let col = before.rsplit('\n').next().unwrap_or("").chars().count() + 1;
        bail!("{line}:{col}: {e}");
    }
    Ok(p.out)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ty {
    U32,
    U64,
    Usize,
    Bool,
    Unit,
    Never,
    Var(usize),
}
impl Ty {
    fn numeric(self) -> bool {
        matches!(self, Self::U32 | Self::U64 | Self::Usize | Self::Var(_))
    }
}

#[derive(Clone, Copy)]
enum Item {
    Function(usize),
    Size(usize),
    Table(usize),
}
#[derive(Clone, Copy)]
struct Local<'s> {
    name: &'s str,
    ty: Ty,
    mutable: bool,
    slot: u32,
}
struct Function<'s> {
    params: Vec<Local<'s>>,
    result: Ty,
    constant: bool,
    body: usize,
    entry: usize,
}

#[derive(Default)]
struct Parser<'s> {
    tokens: Vec<&'s str>,
    pos: usize,
    depth: usize,
    items: HashMap<&'s str, Item>,
    functions: Vec<Function<'s>>,
    current: usize,
    locals: Vec<Local<'s>>,
    slots: u32,
    vars: Vec<Ty>,
    widths: Vec<(usize, Ty, bool)>,
    out: Program,
}

impl<'s> Parser<'s> {
    fn peek(&self) -> &'s str {
        self.tokens[self.pos]
    }

    fn take(&mut self) -> Result<&'s str> {
        let token = self.peek();
        ensure!(!token.is_empty(), "unexpected end of input");
        self.pos += 1;
        Ok(token)
    }

    fn eat(&mut self, token: &str) -> bool {
        if self.peek() != token {
            return false;
        }
        self.pos += 1;
        true
    }

    fn expect(&mut self, token: &str) -> Result<()> {
        ensure!(
            self.eat(token),
            "expected `{token}`, found `{}`",
            self.peek()
        );
        Ok(())
    }

    fn ident(&mut self) -> Result<&'s str> {
        let s = self.peek();
        let reserved = "_ as async await break const continue crate dyn else enum extern false fn for gen if impl in let loop match mod move mut pub ref return self Self static struct super trait true type unsafe use where while abstract become box do final macro override priv try typeof unsized virtual yield";
        ensure!(
            s.as_bytes()
                .first()
                .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_')
                && !reserved.split_ascii_whitespace().any(|w| w == s),
            "expected identifier, found `{s}`"
        );
        self.take()
    }

    fn ty(&mut self) -> Result<Ty> {
        match self.take()? {
            "u32" => Ok(Ty::U32),
            "u64" => Ok(Ty::U64),
            "usize" => Ok(Ty::Usize),
            "bool" => Ok(Ty::Bool),
            t => bail!("unsupported type `{t}`"),
        }
    }

    fn descend(&mut self) -> Result<()> {
        ensure!(self.depth < MAX_DEPTH, "nesting limit exceeded");
        self.depth += 1;
        Ok(())
    }

    fn skip_group(&mut self, open: &str, close: &str) -> Result<()> {
        self.expect(open)?;
        let mut depth = 1;
        while depth > 0 {
            let t = self.take()?;
            if t == open {
                depth += 1;
            }
            if t == close {
                depth -= 1;
            }
        }
        Ok(())
    }

    fn function(&self, name: &str) -> Result<usize> {
        match self.items.get(name) {
            Some(Item::Function(i)) => Ok(*i),
            _ => bail!("expected function `{name}`"),
        }
    }

    fn signature(&mut self, name: &str, constant: bool) -> Result<Item> {
        self.expect("(")?;
        let mut params: Vec<Local> = Vec::new();
        while !self.eat(")") {
            ensure!(params.len() < MAX_ARGS, "too many parameters");
            let mutable = self.eat("mut");
            let arg = self.ident()?;
            ensure!(
                !params.iter().any(|p| p.name == arg),
                "duplicate parameter `{arg}`"
            );
            self.expect(":")?;
            let ty = self.ty()?;
            ensure!(
                matches!(ty, Ty::U32 | Ty::U64),
                "expected u32 or u64 parameter"
            );
            params.push(Local {
                name: arg,
                ty,
                mutable,
                slot: 0,
            });
            if !self.eat(",") {
                self.expect(")")?;
                break;
            }
        }
        for (i, arg) in params.iter_mut().rev().enumerate() {
            arg.slot = 16 + 8 * i as u32;
        }
        let result = if self.eat("->") { self.ty()? } else { Ty::Unit };
        ensure!(
            matches!(result, Ty::Unit | Ty::U32 | Ty::U64),
            "expected u32 or u64 result"
        );
        if name == "main" {
            ensure!(
                !constant && params.is_empty() && result == Ty::Unit,
                "expected fn main()"
            );
        }
        if constant {
            ensure!(
                params.len() == 1 && params[0].ty == Ty::U32 && result == Ty::U32,
                "const fn must map u32 to u32"
            );
        }
        let body = self.pos;
        self.skip_group("{", "}")?;
        let id = self.functions.len();
        self.functions.push(Function {
            params,
            result,
            constant,
            body,
            entry: 0,
        });
        Ok(Item::Function(id))
    }

    fn program(&mut self) -> Result<()> {
        let mut tables = Vec::new();
        while !self.peek().is_empty() {
            let constant = self.eat("const");
            let function = self.eat("fn");
            ensure!(constant || function, "expected fn or const");
            let name = self.ident()?;
            ensure!(!self.items.contains_key(name), "duplicate item `{name}`");
            let item = if function {
                self.signature(name, constant)?
            } else {
                self.expect(":")?;
                if self.eat("usize") {
                    self.expect("=")?;
                    let (n, ty) = number(self.take()?)?;
                    ensure!(
                        ty.unwrap_or(Ty::Usize) == Ty::Usize,
                        "expected usize literal"
                    );
                    self.expect(";")?;
                    Item::Size(n as usize)
                } else {
                    tables.push(self.pos);
                    self.skip_group("[", "]")?;
                    self.expect("=")?;
                    if self.peek() == "[" {
                        self.skip_group("[", "]")?;
                    } else {
                        self.skip_group("{", "}")?;
                    }
                    self.expect(";")?;
                    Item::Table(tables.len() - 1)
                }
            };
            self.items.insert(name, item);
        }
        let main = self.function("main")?;
        for pos in tables {
            self.pos = pos;
            self.table()?;
        }
        self.bodies(main)
    }

    fn bodies(&mut self, main: usize) -> Result<()> {
        for id in 0..self.functions.len() {
            self.current = id;
            self.slots = 0;
            let f = &mut self.functions[id];
            for p in &f.params {
                ensure!(
                    !matches!(self.items.get(p.name), Some(Item::Size(_) | Item::Table(_))),
                    "parameter shadows constant `{}`",
                    p.name
                );
            }
            self.locals.clone_from(&f.params);
            self.pos = f.body;
            f.entry = self.out.code.len();
            let entry = self.emit(Op::Enter, 0)?;
            let ty = self.block()?;
            if ty != Ty::Never {
                self.ret(ty)?;
            }
            self.out.code[entry].a = self.slots;
            self.finish_widths()?;
            self.vars.clear();
        }
        // Temporary function IDs become absolute Enter indices, including forward calls.
        self.out.main = self.functions[main].entry;
        for inst in &mut self.out.code {
            if inst.op == Op::Call {
                inst.a = self.functions[inst.a as usize].entry as u32;
            }
        }
        for map in &mut self.out.maps {
            map.function = self.functions[map.function].entry;
        }
        Ok(())
    }

    fn finish_widths(&mut self) -> Result<()> {
        while let Some((pc, ty, unsigned_only)) = self.widths.pop() {
            let resolved = self.resolve(ty);
            let wide = matches!(resolved, Ty::U64 | Ty::Usize);
            let inst = &mut self.out.code[pc];
            if inst.op == Op::Imm {
                ensure!(
                    !matches!(resolved, Ty::Var(_)),
                    "literal exceeds default i32, specify u32 or u64"
                );
                ensure!(wide || inst.b == 0, "literal exceeds inferred u32");
            } else {
                // Comparisons and exclusive range increments are safe on
                // positive default i32 literals. General arithmetic is not.
                ensure!(
                    !unsigned_only || !matches!(resolved, Ty::Var(_)),
                    "ambiguous arithmetic, specify u32 or u64"
                );
                inst.a = if wide { 64 } else { 32 };
            }
        }
        Ok(())
    }

    fn resolve(&mut self, mut t: Ty) -> Ty {
        while let Ty::Var(i) = t {
            let next = self.vars[i];
            if t == next {
                break;
            }
            if let Ty::Var(j) = next {
                self.vars[i] = self.vars[j];
            }
            t = next;
        }
        t
    }

    fn unify(&mut self, a: Ty, b: Ty) -> Result<Ty> {
        let (a, b) = (self.resolve(a), self.resolve(b));
        if a == b || b == Ty::Never {
            return Ok(a);
        }
        if a == Ty::Never {
            return Ok(b);
        }
        match (a, b) {
            (Ty::Var(i), t) | (t, Ty::Var(i)) if t.numeric() => {
                self.vars[i] = t;
                Ok(t)
            }
            _ => bail!("incompatible types {a:?} and {b:?}"),
        }
    }

    fn constant(&self) -> bool {
        self.functions[self.current].constant
    }
    fn emit(&mut self, op: Op, a: u32) -> Result<usize> {
        let pc = self.out.code.len();
        ensure!(pc < MAX_CODE, "IR limit exceeded");
        if self.constant() {
            use Op::*;
            ensure!(
                matches!(
                    op,
                    Enter
                        | Ret
                        | Imm
                        | Load
                        | Store
                        | Add
                        | Sub
                        | Mul
                        | And
                        | Or
                        | Xor
                        | Shl
                        | Shr
                        | Rol
                        | Ror
                        | Not
                ),
                "unsupported const fn operation: {op:?}"
            );
        }
        self.out.code.push(Inst::new(op, a));
        Ok(pc)
    }

    fn wide(&mut self, op: Op, ty: Ty, wrapping: bool) -> Result<()> {
        let pc = self.emit(op, 0)?;
        self.out.code[pc].b = u32::from(wrapping);
        let comparison = matches!(op, Op::Eq | Op::Ne | Op::Lt | Op::Le | Op::Gt | Op::Ge);
        self.widths.push((pc, ty, !comparison));
        Ok(())
    }

    fn imm(&mut self, value: u64, ty: Ty) -> Result<Ty> {
        if self.constant() {
            ensure!(matches!(ty, Ty::U32 | Ty::Var(_)), "const fn requires u32");
        }
        let pc = self.emit(Op::Imm, value as u32)?;
        self.out.code[pc].b = (value >> 32) as u32;
        if value > i32::MAX as u64 {
            self.widths.push((pc, ty, false));
        }
        Ok(ty)
    }

    fn patch(&mut self, pc: usize) {
        self.out.code[pc].a = self.out.code.len() as u32;
    }

    fn ret(&mut self, ty: Ty) -> Result<()> {
        let result = self.functions[self.current].result;
        self.unify(result, ty)?;
        if result == Ty::Unit {
            self.emit(Op::Imm, 0)?;
        }
        self.emit(Op::Ret, self.functions[self.current].params.len() as u32)?;
        Ok(())
    }

    fn slot(&mut self) -> Result<u32> {
        ensure!(self.slots < MAX_LOCALS, "too many local slots");
        self.slots += 1;
        Ok((self.slots * 8).wrapping_neg())
    }

    fn local(&self, name: &str) -> Option<Local<'s>> {
        self.locals.iter().rev().find(|l| l.name == name).copied()
    }

    fn store_temp(&mut self) -> Result<u32> {
        let slot = self.slot()?;
        self.emit(Op::Store, slot)?;
        Ok(slot)
    }

    fn binding(&mut self) -> Result<&'s str> {
        let name = self.ident()?;
        ensure!(
            !matches!(self.items.get(name), Some(Item::Size(_) | Item::Table(_))),
            "cannot shadow constant `{name}`"
        );
        Ok(name)
    }
    fn block(&mut self) -> Result<Ty> {
        self.descend()?;
        self.expect("{")?;
        let base = self.locals.len();
        let ty = loop {
            if self.eat("}") {
                break Ty::Unit;
            }
            ensure!(!self.peek().is_empty(), "unterminated block");
            if self.eat(";") {
                continue;
            }
            if self.eat("let") {
                let mutable = self.eat("mut");
                let name = self.binding()?;
                let annotation = if self.eat(":") {
                    Some(self.ty()?)
                } else {
                    None
                };
                self.expect("=")?;
                let ty = self.expr(0)?;
                ensure!(
                    ty.numeric() || ty == Ty::Bool,
                    "expected scalar initializer"
                );
                if let Some(a) = annotation {
                    self.unify(a, ty)?;
                }
                self.expect(";")?;
                let slot = self.store_temp()?;
                self.locals.push(Local {
                    name,
                    ty,
                    mutable,
                    slot,
                });
            } else if self.eat("return") {
                let ty = if matches!(self.peek(), ";" | "}") {
                    Ty::Unit
                } else {
                    self.expr(0)?
                };
                self.ret(ty)?;
                self.eat(";");
                self.expect("}")?;
                break Ty::Never;
            } else if self.eat("while") {
                let top = self.out.code.len() as u32;
                let cond = self.expr(0)?;
                self.unify(cond, Ty::Bool)?;
                self.loop_body(top, None)?;
            } else if self.eat("for") {
                let name = self.binding()?;
                self.expect("in")?;
                let ty = self.expr(0)?;
                ensure!(ty.numeric(), "expected numeric range");
                let slot = self.store_temp()?;
                self.expect("..")?;
                let end = self.expr(0)?;
                self.unify(ty, end)?;
                let limit = self.store_temp()?;
                let top = self.out.code.len() as u32;
                self.emit(Op::Load, slot)?;
                self.emit(Op::Load, limit)?;
                self.wide(Op::Lt, ty, false)?;
                self.locals.push(Local {
                    name,
                    ty,
                    mutable: false,
                    slot,
                });
                self.loop_body(top, Some((slot, ty)))?;
                self.locals.pop();
            } else if matches!(
                self.tokens[self.pos + 1],
                "=" | "+=" | "-=" | "*=" | "/=" | "%=" | "^=" | "|=" | "&=" | "<<=" | ">>="
            ) {
                let name = self.ident()?;
                let local = self.local(name).context("unknown assignment target")?;
                ensure!(local.mutable, "cannot assign to immutable `{name}`");
                let op = self.take()?;
                if op != "=" {
                    self.emit(Op::Load, local.slot)?;
                }
                let rhs_start = self.out.code.len();
                let rhs = self.expr(0)?;
                if op == "=" {
                    self.unify(local.ty, rhs)?;
                } else {
                    ensure!(
                        !self.out.code[rhs_start..]
                            .iter()
                            .any(|i| i.op == Op::Store && i.a == local.slot),
                        "compound assignment with conflicting side effects"
                    );
                    let (_, op) = binary(&op[..op.len() - 1]).context("unsupported assignment")?;
                    self.operation(op, local.ty, rhs, false)?;
                }
                self.emit(Op::Store, local.slot)?;
                if self.eat("}") {
                    break Ty::Unit;
                }
                self.expect(";")?;
            } else {
                let block_like = matches!(self.peek(), "if" | "{");
                let ty = self.expr(0)?;
                if self.eat("}") {
                    break ty;
                }
                if !self.eat(";") {
                    ensure!(
                        block_like && matches!(ty, Ty::Unit | Ty::Never),
                        "expected `;`"
                    );
                } else if ty.numeric() || ty == Ty::Bool {
                    self.store_temp()?;
                }
            }
        };
        self.locals.truncate(base);
        self.depth -= 1;
        Ok(ty)
    }

    fn loop_body(&mut self, top: u32, counter: Option<(u32, Ty)>) -> Result<()> {
        let exit = self.emit(Op::Jz, 0)?;
        let body = self.block()?;
        self.unify(Ty::Unit, body)?;
        if let Some((slot, ty)) = counter {
            self.emit(Op::Load, slot)?;
            self.emit(Op::Imm, 1)?;
            let add = self.emit(Op::Add, 0)?;
            self.widths.push((add, ty, false));
            self.emit(Op::Store, slot)?;
        }
        self.emit(Op::Jump, top)?;
        self.patch(exit);
        Ok(())
    }

    fn conditional(&mut self) -> Result<Ty> {
        self.descend()?;
        let cond = self.expr(0)?;
        self.unify(cond, Ty::Bool)?;
        let otherwise = self.emit(Op::Jz, 0)?;
        let then = self.block()?;
        let result = if self.eat("else") {
            let end = if then == Ty::Never {
                None
            } else {
                Some(self.emit(Op::Jump, 0)?)
            };
            self.patch(otherwise);
            let other = if self.eat("if") {
                self.conditional()?
            } else {
                self.block()?
            };
            if let Some(pc) = end {
                self.patch(pc);
            }
            self.unify(then, other)?
        } else {
            self.patch(otherwise);
            self.unify(then, Ty::Unit)?
        };
        self.depth -= 1;
        Ok(result)
    }

    fn expr(&mut self, min: u8) -> Result<Ty> {
        self.descend()?;
        let mut lhs = self.atom()?;
        let mut compared = false;
        loop {
            if self.eat(".") {
                let method = self.ident()?;
                self.expect("(")?;
                let rhs = self.expr(0)?;
                self.eat(",");
                self.expect(")")?;
                let op = match method {
                    "wrapping_add" => Op::Add,
                    "wrapping_sub" => Op::Sub,
                    "wrapping_mul" => Op::Mul,
                    "wrapping_shl" => Op::Shl,
                    "wrapping_shr" => Op::Shr,
                    "rotate_left" => Op::Rol,
                    "rotate_right" => Op::Ror,
                    _ => bail!("unsupported method `{method}`"),
                };
                lhs = self.operation(op, lhs, rhs, true)?;
                continue;
            }
            if min <= 10 && self.eat("as") {
                let dest = self.ty()?;
                ensure!(
                    lhs.numeric() && dest.numeric() && !self.constant(),
                    "unsupported cast"
                );
                ensure!(self.peek() != ".", "parenthesize cast before method call");
                if dest == Ty::U32 {
                    self.emit(Op::Narrow, 0)?;
                }
                lhs = dest;
                continue;
            }
            let Some((prec, op)) = binary(self.peek()) else {
                break;
            };
            if prec < min {
                break;
            }
            self.take()?;
            if prec <= 2 {
                self.unify(lhs, Ty::Bool)?;
                let and = op == Op::And;
                let skip = self.emit(Op::Jz, 0)?;
                if and {
                    let rhs = self.expr(prec + 1)?;
                    self.unify(rhs, Ty::Bool)?;
                } else {
                    self.emit(Op::Imm, 1)?;
                }
                let end = self.emit(Op::Jump, 0)?;
                self.patch(skip);
                if and {
                    self.emit(Op::Imm, 0)?;
                } else {
                    let rhs = self.expr(prec + 1)?;
                    self.unify(rhs, Ty::Bool)?;
                }
                self.patch(end);
                lhs = Ty::Bool;
            } else {
                if prec == 3 {
                    ensure!(!compared, "chained comparisons require parentheses");
                    compared = true;
                }
                let rhs = self.expr(prec + 1)?;
                lhs = self.operation(op, lhs, rhs, false)?;
            }
        }
        self.depth -= 1;
        Ok(lhs)
    }

    fn operation(&mut self, op: Op, lhs: Ty, rhs: Ty, method: bool) -> Result<Ty> {
        use Op::*;
        ensure!(lhs.numeric() && rhs.numeric(), "expected unsigned operands");
        if matches!(op, Shl | Shr | Rol | Ror) {
            if method {
                self.unify(rhs, Ty::U32)?;
            }
        } else {
            self.unify(lhs, rhs)?;
        }
        self.wide(op, lhs, method && !matches!(op, Rol | Ror))?;
        Ok(if matches!(op, Eq | Ne | Lt | Le | Gt | Ge) {
            Ty::Bool
        } else {
            lhs
        })
    }

    fn atom(&mut self) -> Result<Ty> {
        if self.eat("(") {
            if self.eat(")") {
                return Ok(Ty::Unit);
            }
            let t = self.expr(0)?;
            self.expect(")")?;
            return Ok(t);
        }
        if self.eat("if") {
            return self.conditional();
        }
        if self.peek() == "{" {
            return self.block();
        }
        if self.eat("!") {
            let ty = self.expr(11)?;
            if ty == Ty::Bool {
                self.emit(Op::Imm, 0)?;
                self.emit(Op::Eq, 32)?;
            } else {
                ensure!(ty.numeric(), "expected integer or bool");
                self.wide(Op::Not, ty, false)?;
            }
            return Ok(ty);
        }
        if self.eat("true") {
            return self.imm(1, Ty::Bool);
        }
        if self.eat("false") {
            return self.imm(0, Ty::Bool);
        }
        if self
            .peek()
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_digit)
        {
            let (value, suffix) = number(self.take()?)?;
            let ty = suffix.unwrap_or_else(|| {
                let var = Ty::Var(self.vars.len());
                self.vars.push(var);
                var
            });
            return self.imm(value, ty);
        }
        let name = self.ident()?;
        if name == "println" && self.eat("!") {
            return self.println();
        }
        if let Some(local) = self.local(name) {
            self.emit(Op::Load, local.slot)?;
            return Ok(local.ty);
        }
        match self.items.get(name).copied() {
            Some(Item::Size(n)) => self.imm(n as u64, Ty::Usize),
            Some(Item::Table(i)) => {
                self.expect("[")?;
                let index = self.expr(0)?;
                self.unify(index, Ty::Usize)?;
                self.expect("]")?;
                self.emit(Op::Bounds, self.out.maps[i].len as u32)?;
                self.emit(Op::Index, self.out.maps[i].offset as u32)?;
                Ok(Ty::U32)
            }
            Some(Item::Function(id)) => {
                self.expect("(")?;
                let count = self.functions[id].params.len();
                for i in 0..count {
                    if i != 0 {
                        self.expect(",")?;
                    }
                    let arg = self.expr(0)?;
                    self.unify(arg, self.functions[id].params[i].ty)?;
                }
                if count > 0 {
                    self.eat(",");
                }
                self.expect(")")?;
                self.emit(Op::Call, id as u32)?;
                let ty = self.functions[id].result;
                if ty == Ty::Unit {
                    self.store_temp()?;
                }
                Ok(ty)
            }
            None => bail!("unknown name `{name}`"),
        }
    }

    fn text(&mut self, start: usize) -> Result<()> {
        let end = self.out.data.len();
        ensure!(end <= MAX_DATA, "data limit exceeded");
        if end > start {
            let pc = self.emit(Op::Text, start as u32)?;
            self.out.code[pc].b = (end - start) as u32;
        }
        Ok(())
    }

    fn println(&mut self) -> Result<Ty> {
        self.expect("(")?;
        let format = if self.peek() == ")" {
            ""
        } else {
            let s = self.take()?;
            ensure!(s.starts_with('"'), "expected format string");
            &s[1..s.len() - 1]
        };
        // Evaluate all arguments before writing, including calls with their own I/O.
        let mut args = Vec::new();
        while self.eat(",") && self.peek() != ")" {
            ensure!(
                self.expr(0)?.numeric(),
                "println! expects unsigned arguments"
            );
            args.push(self.store_temp()?);
        }
        self.expect(")")?;
        let mut args = args.into_iter();
        let mut bytes = format.bytes();
        let mut start = self.out.data.len();
        while let Some(b) = bytes.next() {
            let value = match b {
                b'{' => match bytes.next() {
                    Some(b'{') => b'{',
                    Some(b'}') => {
                        self.text(start)?;
                        self.emit(Op::Load, args.next().context("missing println! argument")?)?;
                        self.emit(Op::Print, 0)?;
                        start = self.out.data.len();
                        continue;
                    }
                    _ => bail!("only empty format placeholders are supported"),
                },
                b'}' => {
                    ensure!(bytes.next() == Some(b'}'), "unmatched closing brace");
                    b'}'
                }
                b'\\' => match bytes.next() {
                    Some(b'n') => b'\n',
                    Some(b't') => b'\t',
                    Some(b'r') => b'\r',
                    Some(b'0') => 0,
                    Some(c @ (b'\\' | b'"' | b'\'')) => c,
                    _ => bail!("unsupported string escape"),
                },
                b'\r' => {
                    ensure!(bytes.next() == Some(b'\n'), "bare carriage return");
                    b'\n'
                }
                _ => b,
            };
            self.out.data.push(value);
        }
        ensure!(args.next().is_none(), "unused println! argument");
        self.out.data.push(b'\n');
        self.text(start)?;
        Ok(Ty::Unit)
    }
}

fn binary(token: &str) -> Option<(u8, Op)> {
    use Op::*;
    Some(match token {
        "||" => (1, Or),
        "&&" => (2, And),
        "==" => (3, Eq),
        "!=" => (3, Ne),
        "<" => (3, Lt),
        "<=" => (3, Le),
        ">" => (3, Gt),
        ">=" => (3, Ge),
        "|" => (4, Or),
        "^" => (5, Xor),
        "&" => (6, And),
        "<<" => (7, Shl),
        ">>" => (7, Shr),
        "+" => (8, Add),
        "-" => (8, Sub),
        "*" => (9, Mul),
        "/" => (9, Div),
        "%" => (9, Rem),
        _ => return None,
    })
}
