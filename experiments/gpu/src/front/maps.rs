//! Recognize only provably independent initializers. Never run user code in
//! the parser: `data` holds aligned little-endian inputs for the evaluator.
use super::{Item, Parser, Ty, number};
use crate::ir::{MAX_ELEMENTS, Map};
use anyhow::{Context, Result, ensure};

impl Parser<'_> {
    pub(super) fn table(&mut self) -> Result<()> {
        let len = self.array_type()?;
        let offset = self.out.data.len();
        ensure!(
            len > 0 && len <= MAX_ELEMENTS - offset / 4,
            "invalid table length"
        );
        self.expect("=")?;
        let index_input = !self.eat("[");
        let function = if index_input {
            let id = self.table_loop(len)?;
            // Keep real arguments for the independent CPU oracle. The GPU
            // derives them from the invocation ID instead of staging 1 MiB.
            self.out.data.resize(offset + 4 * len, 0);
            for (n, dst) in self.out.data[offset..]
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .enumerate()
            {
                *dst = (n as u32).to_le_bytes();
            }
            id
        } else {
            let mut mapper = None;
            for i in 0..len {
                if i > 0 {
                    self.expect(",")?;
                }
                let id = self.mapper()?;
                ensure!(*mapper.get_or_insert(id) == id, "mixed table functions");
                self.expect("(")?;
                let (n, ty) = number(self.take()?)?;
                ensure!(
                    ty.unwrap_or(Ty::U32) == Ty::U32 && n <= u32::MAX as u64,
                    "expected u32 input"
                );
                self.eat(",");
                self.expect(")")?;
                self.out.data.extend_from_slice(&(n as u32).to_le_bytes());
            }
            self.eat(",");
            self.expect("]")?;
            mapper.context("empty map")?
        };
        self.expect(";")?;
        self.out.maps.push(Map {
            function,
            offset,
            len,
            index_input,
        });
        Ok(())
    }

    fn mapper(&mut self) -> Result<usize> {
        let name = self.ident()?;
        let id = self.function(name)?;
        ensure!(self.functions[id].constant, "table requires const fn");
        Ok(id)
    }

    fn size(&mut self) -> Result<usize> {
        let s = self.take()?;
        if let Some(Item::Size(n)) = self.items.get(s) {
            return Ok(*n);
        }
        let (n, ty) = number(s)?;
        ensure!(
            ty.unwrap_or(Ty::Usize) == Ty::Usize,
            "expected usize length"
        );
        Ok(n as usize)
    }

    fn array_type(&mut self) -> Result<usize> {
        self.expect("[")?;
        self.expect("u32")?;
        self.expect(";")?;
        let n = self.size()?;
        self.expect("]")?;
        Ok(n)
    }

    fn table_loop(&mut self, len: usize) -> Result<usize> {
        self.expect("{")?;
        self.expect("let")?;
        self.expect("mut")?;
        let table = self.binding()?;
        if self.eat(":") {
            ensure!(self.array_type()? == len, "wrong array size");
        }
        self.expect("=")?;
        self.expect("[")?;
        let (zero, ty) = number(self.take()?)?;
        ensure!(
            zero == 0 && ty.unwrap_or(Ty::U32) == Ty::U32,
            "expected zeroed u32 array"
        );
        self.expect(";")?;
        ensure!(self.size()? == len, "wrong array size");
        self.expect("]")?;
        self.expect(";")?;
        self.expect("let")?;
        self.expect("mut")?;
        let index = self.binding()?;
        ensure!(index != table, "shadowed array");
        if self.eat(":") {
            self.expect("usize")?;
        }
        self.expect("=")?;
        ensure!(self.size()? == 0, "expected index starting at zero");
        self.expect(";")?;
        self.expect("while")?;
        self.expect(index)?;
        self.expect("<")?;
        ensure!(self.size()? == len, "wrong loop bound");
        self.expect("{")?;
        self.expect(table)?;
        self.expect("[")?;
        self.expect(index)?;
        self.expect("]")?;
        self.expect("=")?;
        ensure!(
            self.peek() != table && self.peek() != index,
            "shadowed map function"
        );
        let id = self.mapper()?;
        self.expect("(")?;
        self.expect(index)?;
        self.expect("as")?;
        self.expect("u32")?;
        self.eat(",");
        self.expect(")")?;
        self.expect(";")?;
        self.expect(index)?;
        self.expect("+=")?;
        ensure!(self.size()? == 1, "expected increment by one");
        self.expect(";")?;
        self.expect("}")?;
        self.eat(";");
        self.expect(table)?;
        self.expect("}")?;
        Ok(id)
    }
}
