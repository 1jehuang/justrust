//! Host-side reference only. The OpenCL compiler receives raw source, not this
//! parser's IR. Compare complete ELF objects, including the symbol names,
//! machine instructions, padding, and every table entry, after the dispatch.
use crate::ir::{Inst, MAX_ELEMENTS, Op};
use crate::{const_eval, front};
use anyhow::{Context, Result, bail, ensure};
use std::io::{self, IsTerminal, Read, Write};
use std::time::Instant;

const PREFIX: usize = 2048;
const TEXT: usize = 768;
const REQUEST: usize = 12 + 1024;
const JOBS: usize = 1024;

// The GPU uses a shunting-yard stack. This encoder consumes the Rust
// parser's typed frame displacements instead. Each result is a u32 in EAX.
fn encode(code: &[Inst]) -> Result<Vec<u8>> {
    use Op::*;
    let [frame, body @ .., ret] = code else {
        bail!("missing function")
    };
    ensure!(
        frame.op == Enter
            && frame.a < 32
            && ret.op == Ret
            && ret.a == 1
            && !body.is_empty()
            && body.len() <= 192,
        "invalid Warp function"
    );
    let mut bytes = vec![
        0x48, 0x89, 0xe2, 0x48, 0x81, 0xec, 128, 0, 0, 0, 0x89, 0x7a, 128,
    ];
    let mut initialized = 0;
    let mut depth = 0i32;
    for &Inst { op, a, b } in body {
        ensure!(b == 0, "expected plain u32 operations");
        match op {
            Imm => {
                bytes.push(0xb8);
                bytes.extend(a.to_le_bytes());
                bytes.push(0x50);
                depth += 1;
            }
            Load | Store => {
                let slot = match a as i32 {
                    16 => 0,
                    d if d < 0 && d % 8 == 0 => d.unsigned_abs() / 8,
                    _ => bail!("invalid frame reference"),
                };
                ensure!(slot <= frame.a, "bad slot");
                let disp = 128 + slot as u8 * 4;
                if op == Load {
                    ensure!(slot <= initialized, "uninitialized load");
                    bytes.extend([0x8b, 0x42, disp, 0x50]);
                    depth += 1;
                } else {
                    initialized += 1;
                    ensure!(slot == initialized && depth == 1, "expected fresh let");
                    bytes.extend([0x58, 0x89, 0x42, disp]);
                    depth -= 1;
                }
            }
            _ => {
                ensure!(a == 32, "expected u32 operation");
                if op != Not {
                    depth -= 1;
                }
                ensure!(depth >= 1, "missing operand");
                bytes.extend_from_slice(match op {
                    Add => &[0x59, 0x58, 0x01, 0xc8, 0x50],
                    Sub => &[0x59, 0x58, 0x29, 0xc8, 0x50],
                    Mul => &[0x59, 0x58, 0x0f, 0xaf, 0xc1, 0x50],
                    And => &[0x59, 0x58, 0x21, 0xc8, 0x50],
                    Or => &[0x59, 0x58, 0x09, 0xc8, 0x50],
                    Xor => &[0x59, 0x58, 0x31, 0xc8, 0x50],
                    Shl => &[0x59, 0x58, 0xd3, 0xe0, 0x50],
                    Shr => &[0x59, 0x58, 0xd3, 0xe8, 0x50],
                    Not => &[0x58, 0xf7, 0xd0, 0x50],
                    _ => bail!("unsupported Warp operation"),
                });
            }
        }
        ensure!(depth <= 16, "operand stack too deep");
    }
    ensure!(depth == 1 && initialized == frame.a, "bad final frame");
    bytes.extend([0x58, 0x48, 0x89, 0xd4, 0xc3]);
    Ok(bytes)
}

fn object(name: &str, code: &[u8], out: &mut [u8]) -> Result<()> {
    let table_bytes = out.len() - PREFIX;
    ensure!(
        name.len() <= 15 && code.len() <= PREFIX - TEXT,
        "Warp object limit"
    );
    let mut strings = b"\0.text\0.rodata\0.symtab\0.strtab\0.note.GNU-stack\0".to_vec();
    let f = strings.len();
    strings.extend(name.bytes());
    strings.push(0);
    let t = strings.len();
    strings.extend(format!("{name}_table\0").bytes());
    out[..PREFIX].fill(0);
    out[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
    out[16..24].copy_from_slice(&[1, 0, 62, 0, 1, 0, 0, 0]);
    out[40] = 64;
    out[52..64].copy_from_slice(&[64, 0, 0, 0, 0, 0, 64, 0, 6, 0, 4, 0]);
    let sections = [
        (1, 1, 6, TEXT, code.len(), 16),
        (7, 1, 2, PREFIX, table_bytes, 4),
        (15, 2, 0, 576, 3 * 24, 8),
        (23, 3, 0, 448, strings.len(), 1),
        (31, 1, 0, TEXT, 0, 1),
    ];
    for (h, (label, kind, flags, offset, size, align)) in out[128..448]
        .as_chunks_mut::<64>()
        .0
        .iter_mut()
        .zip(sections)
    {
        h[0] = label;
        h[4] = kind;
        h[8] = flags;
        h[24..32].copy_from_slice(&(offset as u64).to_le_bytes());
        h[32..40].copy_from_slice(&(size as u64).to_le_bytes());
        h[48] = align;
        if kind == 2 {
            h[40] = 4;
            h[44] = 1;
            h[56] = 24;
        }
    }
    out[448..448 + strings.len()].copy_from_slice(&strings);
    for (base, label, info, section, length) in [
        (600, f, 0x12, 1, code.len()),
        (624, t, 0x11, 2, table_bytes),
    ] {
        out[base] = label as u8;
        out[base + 4] = info;
        out[base + 6] = section;
        out[base + 16..base + 24].copy_from_slice(&(length as u64).to_le_bytes());
    }
    out[TEXT..TEXT + code.len()].copy_from_slice(code);
    Ok(())
}

fn compile(src: &str, out: &mut [u8], threads: usize) -> Result<()> {
    let (name, p) = front::leaf(src)?;
    let code = encode(&p.code)?;
    const_eval::Table::indexed(&p.code, &mut out[PREFIX..], threads)?;
    object(name, &code, out)
}

fn batch(input: &[u8], width: usize, threads: usize) -> Result<Vec<u8>> {
    ensure!(matches!(threads, 1 | 4 | 16), "invalid worker count");
    let jobs = input.len() / REQUEST;
    ensure!(
        jobs > 0
            && jobs <= JOBS
            && input.len().is_multiple_of(REQUEST)
            && (1..=MAX_ELEMENTS).contains(&width)
            && jobs * width <= 4 * MAX_ELEMENTS,
        "invalid Warp batch"
    );
    let stride = PREFIX + 4 * width;
    let mut result = vec![0; stride * jobs];
    let chunk = jobs.div_ceil(threads);
    let work = |requests: &[u8], outputs: &mut [u8]| -> Result<()> {
        for (req, out) in requests
            .as_chunks::<REQUEST>()
            .0
            .iter()
            .zip(outputs.chunks_exact_mut(stride))
        {
            let len = u32::from_le_bytes(req[..4].try_into()?) as usize;
            let src = req[12..].get(..len).context("oversize Warp source")?;
            compile(
                std::str::from_utf8(src)?,
                out,
                if jobs == 1 { threads } else { 1 },
            )?;
        }
        Ok(())
    };
    std::thread::scope(|scope| -> Result<()> {
        let mut parts = input
            .chunks(REQUEST * chunk)
            .zip(result.chunks_mut(stride * chunk));
        let (a, b) = parts.next().context("empty batch")?;
        let helpers: Vec<_> = parts
            .map(|(a, b)| scope.spawn(move || work(a, b)))
            .collect();
        work(a, b)?;
        for h in helpers {
            h.join()
                .map_err(|_| anyhow::anyhow!("reference worker failed"))??;
        }
        Ok(())
    })?;
    Ok(result)
}

// Private lab pipe: width, team limit, then fixed-size input slots. No
// result is written until every job has succeeded. Timing excludes pipe I/O.
pub fn reference() -> Result<()> {
    ensure!(
        std::env::current_exe()? == std::path::Path::new("/jr-gpu") && !io::stdout().is_terminal(),
        "expected isolated reference pipe"
    );
    let mut input = Vec::new();
    io::stdin()
        .take((9 + JOBS * REQUEST) as u64)
        .read_to_end(&mut input)?;
    ensure!(input.len() >= 8, "missing Warp header");
    let width = u32::from_le_bytes(input[..4].try_into()?) as usize;
    let team = u32::from_le_bytes(input[4..8].try_into()?);
    let now = Instant::now();
    let images = batch(&input[8..], width, team as usize)?;
    let ns = now.elapsed().as_nanos() as u64;
    let mut pipe = io::stdout().lock();
    pipe.write_all(&ns.to_le_bytes())?;
    pipe.write_all(&images)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn standalone_function_and_odd_batch() -> Result<()> {
        let src = b"const fn brighten(x:u32)->u32 { let x = x*3; x+10 }";
        let mut record = [0; REQUEST];
        record[0] = src.len() as u8;
        record[12..12 + src.len()].copy_from_slice(src);
        let input = record.repeat(7);
        let serial = batch(&input, 65, 1)?;
        assert_eq!(serial, batch(&input, 65, 4)?);
        assert_eq!(serial, batch(&input, 65, 16)?);
        for image in serial.as_chunks::<{ PREFIX + 260 }>().0 {
            assert_eq!(&image[..4], b"\x7fELF");
            assert_eq!(&image[495..519], b"brighten\0brighten_table\0");
            for (i, word) in image[PREFIX..].as_chunks::<4>().0.iter().enumerate() {
                assert_eq!(*word, (i as u32 * 3 + 10).to_le_bytes());
            }
        }
        Ok(())
    }

    #[test]
    fn reject_bad_function_or_partial_batch() {
        for source in [
            "fn f(i:u32)->u32{i}",
            "const fn f(i:u32)->u32{let x=63-i;i}",
            "const fn f(i:u32)->u32{i} fn main(){}",
            "const fn f(i:u32)->u32{i<<32}",
        ] {
            assert!(
                compile(source, &mut [0; PREFIX + 65 * 4], 1).is_err(),
                "{source}"
            );
        }
        for width in [0, 1, MAX_ELEMENTS + 1] {
            assert!(batch(&[0; REQUEST + 1], width, 1).is_err());
        }
        for team in [1, 4, 16] {
            let mut image = vec![0; PREFIX + 65537 * 4];
            let src = "const fn f(i:u32)->u32{let dead=65535-i;i}";
            assert!(compile(src, &mut image, team).is_err());
            compile(src, &mut image[..PREFIX + 65536 * 4], team).unwrap();
        }
    }
}
