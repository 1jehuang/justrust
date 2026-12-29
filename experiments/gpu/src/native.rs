//! Direct Linux x86-64 output. No assembler, external compiler or system linker.
use crate::ir::{Inst, MAX_CODE, MAX_DATA, Op, Program};
use anyhow::{Context, Result, ensure};

// Native stack slots are always eight bytes. The high byte of the last word
// holds the payload length, not an instruction byte. Zeroes reserve fixups.
fn pack(parts: &[&[u8]]) -> [u32; 4] {
    let mut bytes = [0u8; 16];
    let mut n = 0;
    for part in parts {
        bytes[n..n + part.len()].copy_from_slice(part);
        n += part.len();
    }
    assert!(n <= 15);
    bytes[15] = n as u8;
    bytemuck::cast::<_, [u32; 4]>(bytes).map(u32::from_le)
}

fn fragment(Inst { op, a, b }: Inst) -> [u32; 4] {
    use Op::*;
    let rex: &[u8] = if a == 64 { &[0x48] } else { &[] };
    // Pop rhs into rcx, lhs into rax. 32-bit writes zero the high half.
    let binary = |body: &[u8]| pack(&[&[0x59, 0x58], rex, body, &[0x50]]);
    let compare = |cc| {
        pack(&[
            &[0x59, 0x58, 0x31, 0xd2],
            rex,
            &[0x39, 0xc8, 0x0f, cc, 0xc2, 0x52],
        ])
    };
    match op {
        Imm => pack(&[&[0x48, 0xb8], &a.to_le_bytes(), &b.to_le_bytes(), &[0x50]]),
        Load => pack(&[&[0xff, 0xb5], &a.to_le_bytes()]),
        Store => pack(&[&[0x8f, 0x85], &a.to_le_bytes()]),
        Enter => pack(&[
            &[0x55, 0x48, 0x89, 0xe5, 0x48, 0x81, 0xec],
            &(a << 3).to_le_bytes(),
        ]),
        Ret => pack(&[&[0x58, 0xc9, 0xc2], &((a << 3) as u16).to_le_bytes()]),
        Call => pack(&[&[0xe8, 0, 0, 0, 0, 0x50]]),
        Jump => pack(&[&[0xe9, 0, 0, 0, 0]]),
        Jz => pack(&[&[0x58, 0x48, 0x85, 0xc0, 0x0f, 0x84, 0, 0, 0, 0]]),
        Add => binary(&[0x01, 0xc8]),
        Sub => binary(&[0x29, 0xc8]),
        Mul => binary(&[0x0f, 0xaf, 0xc1]),
        Div | Rem => {
            let narrow: &[u8] = if a == 32 {
                &[0x89, 0xc9, 0x89, 0xc0]
            } else {
                &[]
            };
            let push = if op == Div { 0x50 } else { 0x52 };
            pack(&[&[0x59, 0x58], narrow, &[0xe8, 0, 0, 0, 0, push]])
        }
        And => binary(&[0x21, 0xc8]),
        Or => binary(&[0x09, 0xc8]),
        Xor => binary(&[0x31, 0xc8]),
        Shl => binary(&[0xd3, 0xe0]),
        Shr => binary(&[0xd3, 0xe8]),
        Rol => binary(&[0xd3, 0xc0]),
        Ror => binary(&[0xd3, 0xc8]),
        Not => pack(&[&[0x58], rex, &[0xf7, 0xd0, 0x50]]),
        Eq => compare(0x94),
        Ne => compare(0x95),
        Lt => compare(0x92),
        Le => compare(0x96),
        Gt => compare(0x97),
        Ge => compare(0x93),
        Narrow => pack(&[&[0x58, 0x89, 0xc0, 0x50]]),
        Text => pack(&[
            &[0xbe, 0, 0, 0, 0, 0xba],
            &b.to_le_bytes(),
            &[0xe8, 0, 0, 0, 0],
        ]),
        Print => pack(&[&[0x58, 0xe8, 0, 0, 0, 0]]),
        // mov ecx, len; cmp [rsp], rcx; jae trap. Compare all 64 bits.
        Bounds => pack(&[
            &[0xb9],
            &a.to_le_bytes(),
            &[0x48, 0x39, 0x0c, 0x24, 0x0f, 0x83, 0, 0, 0, 0],
        ]),
        // pop rcx; mov eax, [rcx*4 + disp32]; push rax
        Index => pack(&[&[0x59, 0x8b, 0x04, 0x8d, 0, 0, 0, 0, 0x50]]),
    }
}

pub fn encode(code: &[Inst]) -> Vec<[u32; 4]> {
    code.iter().copied().map(fragment).collect()
}

const BASE: usize = 0x40_0000;
const ENTRY: usize = 64 + 3 * 56; // ELF64 header and three program headers

struct Runtime {
    trap: usize,
    div: usize,
    print: usize,
    write: usize,
}

fn runtime(out: &mut Vec<u8>) -> Runtime {
    fn back(out: &mut Vec<u8>, branch: u8, dest: usize) {
        let delta = i8::try_from(dest as isize - out.len() as isize - 2).expect("runtime rel8");
        out.extend([branch, delta as u8]);
    }
    out.extend([0xe8, 0, 0, 0, 0, 0x31, 0xff, 0xeb, 5]); // call main; xor edi,edi; jmp exit
    let trap = out.len();
    out.extend([0xbf, 101, 0, 0, 0]); // mov edi,101
    out.extend([0xb8, 60, 0, 0, 0, 0x0f, 5]); // exit(edi)

    let div = out.len();
    out.extend([0x48, 0x85, 0xc9]); // test rcx,rcx
    back(out, 0x74, trap);
    out.extend([0x31, 0xd2, 0x48, 0xf7, 0xf1, 0xc3]); // xor edx,edx; div rcx; ret

    // Leaf routine: at most 20 digits in the 128-byte Linux x86-64 red zone.
    let print = out.len();
    out.extend([0x48, 0x89, 0xe6, 0xb9, 10, 0, 0, 0]); // mov rsi,rsp; mov ecx,10
    let digit = out.len();
    out.extend([0x31, 0xd2, 0x48, 0xf7, 0xf1, 0x80, 0xc2, b'0']); // div rcx; add dl,'0'
    out.extend([0x48, 0xff, 0xce, 0x88, 0x16, 0x48, 0x85, 0xc0]); // *--rsi=dl; test rax,rax
    back(out, 0x75, digit);
    out.extend([0x48, 0x89, 0xe2, 0x48, 0x29, 0xf2]); // rdx = rsp - rsi

    let write = out.len();
    out.extend([0x85, 0xd2, 0x75, 1, 0xc3]); // return for empty text
    let retry = out.len();
    out.extend([0xbf, 1, 0, 0, 0, 0xb8, 1, 0, 0, 0, 0x0f, 5]); // write(1,rsi,rdx)
    out.extend([0x48, 0x83, 0xf8, 0xfc]); // cmp rax,-EINTR
    back(out, 0x74, retry);
    out.extend([0x48, 0x85, 0xc0]); // fail on any other error or lack of progress
    back(out, 0x7e, trap);
    out.extend([0x48, 0x01, 0xc6, 0x48, 0x29, 0xc2]); // rsi += rax; rdx -= rax
    back(out, 0x75, retry);
    out.push(0xc3);
    Runtime {
        trap,
        div,
        print,
        write,
    }
}

fn headers(out: &mut [u8], text: usize, data: usize) {
    out[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
    out[16..24].copy_from_slice(&[2, 0, 62, 0, 1, 0, 0, 0]); // ET_EXEC, EM_X86_64, EV_CURRENT
    out[24..32].copy_from_slice(&((BASE + ENTRY) as u64).to_le_bytes());
    out[32] = 64; // e_phoff
    out[52..58].copy_from_slice(&[64, 0, 56, 0, 3, 0]);
    let phdrs = [
        (1u32, 5u32, 0, text, 4096),          // PT_LOAD R-X
        (1, 4, data, out.len() - data, 4096), // PT_LOAD R--
        (0x6474_e551, 6, 0, 0, 16),           // PT_GNU_STACK RW-
    ];
    for (ph, (kind, flags, offset, size, align)) in
        out[64..ENTRY].as_chunks_mut::<56>().0.iter_mut().zip(phdrs)
    {
        ph[..4].copy_from_slice(&kind.to_le_bytes());
        ph[4..8].copy_from_slice(&flags.to_le_bytes());
        let va = if kind == 1 { BASE + offset } else { 0 };
        for (dst, field) in ph[8..]
            .as_chunks_mut::<8>()
            .0
            .iter_mut()
            .zip([offset, va, va, size, size, align])
        {
            dst.copy_from_slice(&(field as u64).to_le_bytes());
        }
    }
}

fn patch(bytes: &mut [u8], at: usize, value: u32) -> Result<()> {
    bytes
        .get_mut(at..at + 4)
        .context("truncated native fixup")?
        .copy_from_slice(&value.to_le_bytes());
    Ok(())
}

// Fragments have already been compared with encode(). Compact first so that
// every forward/backward rel32 and the read-only data base are known.
pub fn link(p: &Program, fragments: &[[u32; 4]], data: &[u8]) -> Result<Vec<u8>> {
    use Op::*;
    ensure!(
        p.code.len() == fragments.len() && p.code.len() <= MAX_CODE,
        "invalid native code size"
    );
    ensure!(
        p.data.len() == data.len() && data.len() <= MAX_DATA,
        "invalid native data size"
    );
    let mut out = vec![0; ENTRY];
    let rt = runtime(&mut out);
    let mut pcs = Vec::with_capacity(fragments.len() + 1);
    for words in fragments {
        let bytes = bytemuck::cast::<_, [u8; 16]>(words.map(u32::to_le));
        let n = bytes[15] as usize;
        ensure!((1..=15).contains(&n), "invalid native fragment length");
        pcs.push(out.len());
        out.extend_from_slice(&bytes[..n]);
    }
    let text = out.len();
    pcs.push(text);
    let ro = text.next_multiple_of(4096);
    let target = |index: usize, call: bool| -> Result<usize> {
        let op = p.code.get(index).context("invalid native target")?.op;
        ensure!(!call || op == Enter, "expected function entry at {index}");
        ensure!(op != Index, "branch bypasses bounds check at {index}");
        Ok(pcs[index])
    };
    patch(
        &mut out,
        ENTRY + 1,
        (target(p.main, true)? - ENTRY - 5) as u32,
    )?;
    for (i, &Inst { op, a, b }) in p.code.iter().enumerate() {
        let start = pcs[i];
        let bytes = &mut out[start..pcs[i + 1]];
        let arg = a as usize;
        let (at, dest) = match op {
            Call => (1, target(arg, true)?),
            Jump | Jz => (if op == Jump { 1 } else { 6 }, target(arg, false)?),
            Bounds => (11, rt.trap),
            Print => (2, rt.print),
            Text | Index => {
                let len = if op == Text {
                    b as usize
                } else {
                    ensure!(
                        i > 0 && p.code[i - 1].op == Bounds,
                        "unchecked index at {i}"
                    );
                    p.code[i - 1].a as usize * 4
                };
                ensure!(arg + len <= data.len(), "data range out of bounds at {i}");
                let addr = i32::try_from(BASE + ro + arg)? as u32;
                if op == Index {
                    patch(bytes, 4, addr)?;
                    continue;
                }
                patch(bytes, 1, addr)?;
                (11, rt.write)
            }
            _ => {
                match op {
                    Enter => ensure!(a <= 1024, "frame too large at {i}"),
                    Ret => ensure!(a <= 128, "too many arguments at {i}"),
                    Load | Store => ensure!(a % 8 == 0 && a != 0 && a != 8, "invalid slot at {i}"),
                    Imm | Narrow => (),
                    _ => ensure!(matches!(a, 32 | 64), "invalid operand width at {i}"),
                }
                if !matches!(op, Div | Rem) {
                    continue;
                }
                (if a == 32 { 7 } else { 3 }, rt.div)
            }
        };
        let delta = i32::try_from(dest as isize - (start + at + 4) as isize)?;
        patch(bytes, at, delta as u32)?;
    }
    out.resize(ro, 0);
    out.extend_from_slice(data);
    if data.is_empty() {
        out.push(0);
    }
    headers(&mut out, text, ro);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use Op::*;
    #[test]
    fn packed_words() {
        let imm = Inst {
            op: Imm,
            a: 0x1234_5678,
            b: 0xabcd_ef01,
        };
        assert_eq!(
            fragment(imm),
            [0x5678_b848, 0xef01_1234, 0x0050_abcd, 11 << 24]
        );
        assert_eq!(
            fragment(Inst::new(Add, 32)),
            [0xc801_5859, 0x50, 0, 5 << 24]
        );
        assert_eq!(
            fragment(Inst::new(Add, 64)),
            [0x0148_5859, 0x50c8, 0, 6 << 24]
        );
    }

    #[test]
    fn relocates_table_into_read_only_segment() -> Result<()> {
        let mut p = Program {
            data: vec![0; 4],
            code: [(Enter, 0), (Imm, 0), (Bounds, 1), (Index, 0), (Ret, 0)]
                .map(|(op, a)| Inst::new(op, a))
                .to_vec(),
            ..Program::default()
        };
        let data = 42u32.to_le_bytes();
        let elf = link(&p, &encode(&p.code), &data)?;
        let word = |i: usize| u32::from_le_bytes(elf[i..i + 4].try_into().unwrap()) as usize;
        assert_eq!([word(68), word(124), word(180)], [5, 4, 6]);
        let ro = word(128);
        assert_eq!(&elf[ro..], &data);
        let main = ENTRY + 5 + word(ENTRY + 1);
        assert_eq!(word(main + 11 + 11 + 15 + 4), BASE + ro);
        p.code[2].a = 2;
        assert!(link(&p, &encode(&p.code), &data).is_err());
        Ok(())
    }
    #[test]
    fn rejects_invalid_operands_and_fixups() {
        let mut p = Program::default();
        for (op, arg) in [
            (Load, 8),
            (Ret, 8192),
            (Add, 16),
            (Index, 0),
            (Jump, 2),
            (Call, 1),
        ] {
            p.code = vec![Inst::new(Enter, 0), Inst::new(op, arg)];
            assert!(link(&p, &encode(&p.code), &[]).is_err(), "{op:?}");
        }
        p.code[1] = Inst::new(Jump, 1);
        let mut fragments = encode(&p.code);
        fragments[1][3] = 4 << 24;
        assert!(link(&p, &fragments, &[]).is_err());
    }
}
