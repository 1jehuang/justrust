//! jr-gpu is a single-file compiler experiment, not a rustc or Cargo wrapper.
//! Build: `justrust build --remote --release --locked` from experiments/gpu.
//! On Linux x86-64 with Intel Vulkan, use `./run probe`, `./run bench < file.rs`
//! or `./run build < file.rs > program`. Only the independent CPU reference
//! (`./run cpu`) or byte-checked GPU results may produce output. The compiler
//! never loads or executes that output. `shadow` returns aggregate counts only.
mod const_eval;
mod front;
mod gpu;
mod ir;
mod native;
mod warp;

use anyhow::{Context, Result, bail, ensure};
use const_eval::Table;
use gpu::Gpu;
use ir::Program;
use std::io::{self, IsTerminal, Read, Write};
use std::time::Instant;

struct Job {
    program: Program,
    tables: Vec<Table>,
}

type Output = (Vec<[u32; 4]>, Vec<u8>);

impl Job {
    fn parse(source: &str) -> Result<Self> {
        let program = front::parse(source)?;
        let tables = const_eval::lower(&program)?;
        Ok(Self { program, tables })
    }

    fn constants(&self, parallel: bool) -> Result<Vec<u8>> {
        let mut data = self.program.data.clone();
        for t in &self.tables {
            t.evaluate(&mut data, parallel)?;
        }
        Ok(data)
    }

    fn cpu(&self) -> Result<Output> {
        Ok((native::encode(&self.program.code), self.constants(true)?))
    }

    fn image(&self, output: &Output) -> Result<Vec<u8>> {
        native::link(&self.program, &output.0, &output.1)
    }

    fn checked(&self, gpu: &mut Gpu) -> Result<Vec<u8>> {
        let output = gpu.compile(&self.program, &self.tables, || self.cpu())?;
        self.image(&output)
    }
}

fn verify(candidate: &Output, reference: &Output) -> Result<()> {
    ensure!(
        candidate.0 == reference.0,
        "GPU instruction mismatch, refusing output"
    );
    ensure!(
        candidate.1 == reference.1,
        "GPU constant mismatch, refusing output"
    );
    Ok(())
}

fn probe(gpu: &mut Gpu) -> Result<()> {
    use ir::{Inst, Op::*};
    let mut all = Program::default();
    for op in [
        Imm, Load, Store, Enter, Ret, Call, Jump, Jz, Add, Sub, Mul, Div, Rem, And, Or, Xor, Shl,
        Shr, Rol, Ror, Not, Eq, Ne, Lt, Le, Gt, Ge, Narrow, Text, Print, Bounds, Index,
    ] {
        for a in [0, 32, 64, 0x1234_5678, u32::MAX] {
            all.code.push(Inst {
                op,
                a,
                b: 0xeffe_eeee,
            });
        }
    }
    let (fragments, _) = gpu.compile(&all, &[], || Ok((native::encode(&all.code), Vec::new())))?;
    // Mix immediate, shared and live-across-operation values. Exercise
    // multiple dispatches and workgroups that end in a partial tile.
    let job = Job::parse(
        r#"
        const fn convert(x: u32) -> u32 {
            let y = x.wrapping_mul(123).wrapping_add(7);
            let z = (y ^ (x >> 4)).rotate_left(8);
            ((!y & z) | x.wrapping_shl(5)).rotate_right(32).wrapping_sub(y)
        }
        const A: [u32; 3] = [convert(0), convert(32), convert(0xffffffff)];
        const B: [u32; 65] = {
            let mut b = [0; 65]; let mut i = 0;
            while i < 65 { b[i] = convert(i as u32); i += 1; } b
        };
        fn main() { println!("{} {}", A[2], B[64]); }
    "#,
    )?;
    job.checked(gpu)?;
    println!(
        "{}: {} native fragments and 68 constants matched",
        gpu.name,
        fragments.len()
    );
    Ok(())
}

fn run(mode: &str) -> Result<()> {
    if mode == "warp-reference" {
        return warp::reference();
    }
    if mode == "probe" {
        return probe(&mut Gpu::open()?);
    }
    ensure!(
        matches!(mode, "check" | "cpu" | "build" | "bench" | "shadow"),
        "unknown mode"
    );
    let mut source = String::new();
    io::stdin()
        .take(ir::MAX_SOURCE as u64 + 1)
        .read_to_string(&mut source)?;
    ensure!(source.len() <= ir::MAX_SOURCE, "source exceeds 2 MiB");
    if mode == "bench" {
        return bench(&source);
    }
    let job = Job::parse(&source)?;
    if mode == "check" {
        job.constants(true)?;
        return Ok(());
    }
    if mode == "shadow" {
        let mut gpu = Gpu::open()?;
        let image = job.checked(&mut gpu)?;
        let entries: usize = job.program.maps.iter().map(|m| m.len).sum();
        println!(
            "{{\"version\":1,\"matched\":true,\"ops\":{},\"constants\":{},\"elf_bytes\":{}}}",
            job.program.code.len(),
            entries,
            image.len()
        );
        return Ok(());
    }
    ensure!(
        !io::stdout().is_terminal(),
        "redirect ELF output to a new file"
    );
    let image = if mode == "cpu" {
        job.image(&job.cpu()?)?
    } else {
        job.checked(&mut Gpu::open()?)?
    };
    io::stdout().lock().write_all(&image)?;
    Ok(())
}

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let mode = args
        .next()
        .context("use ./run probe|check|cpu|build|bench|shadow")?;
    ensure!(args.next().is_none(), "one mode, source via stdin only");
    match run(&mode) {
        Err(_) if mode == "shadow" => bail!("GPU trial declined"),
        result => result,
    }
}

// Bench never exports an image. Validate every sample, including the candidate
// measured against a precomputed CPU oracle. Alternate measurement order.
fn bench(source: &str) -> Result<()> {
    let start = Instant::now();
    let mut gpu = Gpu::open()?;
    let setup = start.elapsed();
    eprintln!("{}", gpu.name);
    let job = Job::parse(source)?;
    let expected = job.cpu()?;
    let elf = job.image(&expected)?;
    let first = Instant::now();
    let cold = Job::parse(source)?.checked(&mut gpu)?;
    let cold_time = first.elapsed() + setup;
    ensure!(cold == elf, "cold image mismatch");
    let mut times: [Vec<u128>; 4] = Default::default();
    for sample in 0..9 {
        for i in 0..4 {
            let path = (sample + i) % 4;
            let now = Instant::now();
            let j = Job::parse(source)?;
            let bytes = match path {
                0 => j.image(&(native::encode(&j.program.code), j.constants(false)?))?,
                1 => j.image(&j.cpu()?)?,
                2 => {
                    let out = gpu.compile(&j.program, &j.tables, || Ok(&expected))?;
                    j.image(&out)?
                }
                _ => j.checked(&mut gpu)?,
            };
            times[path].push(now.elapsed().as_nanos());
            ensure!(bytes == elf, "benchmark image mismatch");
        }
    }
    let entries: usize = job.program.maps.iter().map(|m| m.len).sum();
    println!(
        "ops={} constants={} elf_bytes={} setup_us={} cold_checked_us={} n=9",
        job.program.code.len(),
        entries,
        elf.len(),
        setup.as_micros(),
        cold_time.as_micros()
    );
    for (name, mut ns) in [
        "cpu1",
        "cpu_up_to_4",
        "gpu_precomputed_oracle",
        "gpu_checked",
    ]
    .into_iter()
    .zip(times)
    {
        ns.sort_unstable();
        println!(
            "{name} median_us={:.2} min_us={:.2} max_us={:.2}",
            ns[4] as f64 / 1000.,
            ns[0] as f64 / 1000.,
            ns[8] as f64 / 1000.
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_even_one_changed_fragment_or_constant() -> Result<()> {
        let job = Job::parse("fn main(){println!(\"sample\");}")?;
        let expected = job.cpu()?;
        let mut changed = expected.clone();
        changed.0[0][2] ^= 1;
        assert!(verify(&changed, &expected).is_err());
        let mut changed = expected.clone();
        changed.1[0] ^= 1;
        assert!(verify(&changed, &expected).is_err());
        Ok(())
    }

    #[test]
    fn const_overflow_is_not_runtime_wrapping() -> Result<()> {
        let source =
            "const fn f(x:u32)->u32 { x + 1 } const T:[u32;1]=[f(0xffffffff)]; fn main(){}";
        assert!(Job::parse(source)?.constants(true).is_err());
        let wrapping = source.replace("x + 1", "x.wrapping_add(1)");
        assert_eq!(Job::parse(&wrapping)?.constants(true)?, [0; 4]);
        assert!(
            Job::parse(&source.replace("x + 1", "x << 32"))?
                .constants(true)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn unaligned_tail_and_live_values_agree_with_native_rust() -> Result<()> {
        let job = Job::parse(
            "const fn f(x:u32)->u32 { let a=x.wrapping_mul(987654321); let b=a^x; (!a | b).rotate_left(x) } const T:[u32;65]={let mut t=[0;65];let mut i=0;while i<65{t[i]=f(i as u32);i+=1;}t}; fn main(){}",
        )?;
        let expected: Vec<u8> = (0..65u32)
            .flat_map(|x| {
                let a = x.wrapping_mul(987654321);
                (!a | (a ^ x)).rotate_left(x).to_le_bytes()
            })
            .collect();
        assert_eq!(job.constants(true)?, expected);
        let packet = job.tables[0].packet(&job.program.data)?;
        assert_eq!(packet[0], 5);
        Ok(())
    }

    #[test]
    fn eval_limits_precede_dispatch() {
        let source = format!(
            "const fn f(x:u32)->u32{{x{}}} const A:[u32;1]=[f(1)];fn main(){{}}",
            ".wrapping_add(1)".repeat(129)
        );
        assert!(Job::parse(&source).is_err());
        let source =
            "const fn f(x:u32)->u32{x} const A:[u32;1]=[f(1)]; const B:[u32;1]=[f(2)]; fn main(){}";
        let mut p = front::parse(source).unwrap();
        p.maps[1].offset = 0;
        assert!(const_eval::lower(&p).is_err());
        p.maps[1].offset = usize::MAX;
        assert!(const_eval::lower(&p).is_err());
    }
}
