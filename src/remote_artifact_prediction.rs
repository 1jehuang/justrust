//! Negotiated exact delta for large, closely related build outputs. Offsets are
//! local to the single previously returned file, never paths or external IDs.
use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{BufReader, Read, Seek, Write};
use std::path::Path;
use std::process::{Command, Stdio};

#[path = "remote_artifact_unwind.rs"]
mod unwind;

const BLOCK: usize = 8192;
const LITERAL: u32 = u32::MAX;
// v1 and older v2 receivers both require the original limit.
pub(super) const MAX: u64 = 512 << 20;
pub(super) const MAX_V2: u64 = 1 << 30;

pub(super) fn medium_elf(path: &Path, size: u64) -> bool {
    ((16 << 20)..(256 << 20)).contains(&size) && is_elf(path)
}

pub(super) fn is_elf(path: &Path) -> bool {
    let mut magic = [0; 4];
    File::open(path)
        .and_then(|mut f| f.read_exact(&mut magic))
        .is_ok()
        && magic == *b"\x7fELF"
}

/// The same manifests can produce completely different ELF layouts, e.g.
/// after changing linkers. On a 903 MB example, predicting from the other
/// layout cost 164 MB vs 155 MB for a full stream. Sample the whole file
/// before allocating a large basis or building its index. This is a codec
/// choice only: a match never authorizes a copy or a skipped transfer.
pub(super) fn similar_layout(old: &Path, new: &Path) -> Result<bool> {
    let mut old = File::open(old)?;
    let mut new = File::open(new)?;
    let (old_len, new_len) = (v2_len(&old, MAX_V2)?, v2_len(&new, MAX_V2)?);
    if old_len.min(new_len) < 32 << 20 {
        return Ok(false);
    }
    // Search four short anchors around proportional positions. Nearby
    // builds shared 9-22 of 32 samples, different toolchains only 0-1.
    let mut window = vec![0; 1 << 20];
    let mut sample = [0; 4096];
    let mut hits = 0;
    for i in (1..64).step_by(2) {
        old.seek(std::io::SeekFrom::Start(i * old_len / 64 - (1 << 19)))?;
        new.seek(std::io::SeekFrom::Start(i * new_len / 64))?;
        old.read_exact(&mut window)?;
        new.read_exact(&mut sample)?;
        if sample
            .as_chunks::<1024>()
            .0
            .iter()
            .any(|s| memchr::memmem::find(&window, &s[..64]).is_some())
        {
            hits += 1;
            if hits == 4 {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn read_basis(path: &Path) -> Result<Vec<u8>> {
    read_prefix(path, MAX)
}

pub(super) fn read_prefix(path: &Path, limit: u64) -> Result<Vec<u8>> {
    let mut f = File::open(path)?;
    let metadata = f.metadata()?;
    ensure!(metadata.is_file(), "delta basis is not a regular file");
    let size = metadata.len();
    ensure!(size <= limit, "oversized delta basis");
    let mut data = Vec::new();
    data.try_reserve_exact(size as usize)?;
    data.resize(size as usize, 0);
    f.read_exact(&mut data)?;
    ensure!(f.read(&mut [0])? == 0, "delta basis changed size");
    Ok(data)
}

fn word(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap())
}
fn bucket(w: u64, bits: u32) -> usize {
    ((w ^ (w >> 29)).wrapping_mul(0x9e3779b185ebca87) >> (64 - bits)) as usize
}

fn encode(
    basis: &[u8],
    size: u64,
    mut input: impl Read,
    mut out: impl Write,
    hints: Option<&unwind::Unwind>,
) -> Result<()> {
    ensure!(
        size <= MAX && basis.len() as u64 <= MAX,
        "oversized prediction"
    );
    let bits = basis
        .len()
        .div_ceil(16)
        .max(2)
        .next_power_of_two()
        .ilog2()
        .min(24);
    let mut table = Vec::new();
    table.try_reserve_exact(1 << bits)?;
    table.resize(1 << bits, LITERAL);
    for i in (0..basis.len().saturating_sub(7)).step_by(16) {
        table[bucket(word(basis, i), bits)] = i as u32;
    }
    let mut hash = Sha256::new();
    let mut previous_shift = 0i64;
    let mut referenced = 0;
    let mut block = [0u8; BLOCK];
    for pos in (0..size as usize).step_by(BLOCK) {
        let len = BLOCK.min(size as usize - pos);
        let block = &mut block[..len];
        input.read_exact(block)?;
        hash.update(&*block);
        let source = hints
            .and_then(|h| h.source(basis, block, pos))
            .unwrap_or_else(|| best_source(basis, block, pos, previous_shift, bits, &table));
        if source != LITERAL {
            referenced += len;
            previous_shift = i64::from(source) - pos as i64;
            for (v, old) in block.iter_mut().zip(&basis[source as usize..]) {
                *v = v.wrapping_sub(*old);
            }
        }
        // Reject unrelated or substantially reordered binaries early. No wire
        // frame has been emitted, so the caller can still send its usual patch.
        if pos + len == 8 * 1024 * 1024 && referenced < 2 * 1024 * 1024 {
            bail!("insufficient aligned basis matches");
        }
        out.write_all(&source.to_le_bytes())?;
        out.write_all(block)?;
    }
    ensure!(input.read(&mut [0])? == 0, "artifact grew");
    out.write_all(&hash.finalize())?;
    Ok(())
}

fn best_source(
    basis: &[u8],
    block: &[u8],
    pos: usize,
    previous_shift: i64,
    bits: u32,
    table: &[u32],
) -> u32 {
    let len = block.len();
    // Most neighboring blocks have moved together. Probe their old alignment
    // first, only touching the random-access index when the match is weak.
    if let Ok(at) = usize::try_from(pos as i64 + previous_shift)
        && let Some(old) = basis.get(at..at + len)
        && (0..len).step_by(31).filter(|&i| old[i] == block[i]).count() * 8 >= len.div_ceil(31) * 7
    {
        return at as u32;
    }
    // Hash matches only propose alignments. A collision can affect ratio,
    // never reconstruction: every chosen reference is corrected by residuals.
    let mut candidates = [0i64; 130];
    candidates[0] = previous_shift;
    let mut count = 2;
    for j in (0..len.saturating_sub(23)).step_by(BLOCK / 8) {
        for k in j..j + 16 {
            let w = word(block, k);
            let s = table[bucket(w, bits)];
            if s != LITERAL && word(basis, s as usize) == w {
                candidates[count] = i64::from(s) - (pos + k) as i64;
                count += 1;
            }
        }
    }
    let candidates = &mut candidates[..count];
    candidates.sort_unstable();
    let mut last = None;
    let mut best = 0;
    let mut source = LITERAL;
    for &shift in candidates.iter() {
        if last == Some(shift) {
            continue;
        }
        last = Some(shift);
        let Ok(at) = usize::try_from(pos as i64 + shift) else {
            continue;
        };
        let Some(old) = basis.get(at..at + len) else {
            continue;
        };
        let score = (0..len).step_by(17).filter(|&i| old[i] == block[i]).count();
        if score > best && score * 17 > len / 2 {
            best = score;
            source = at as u32;
        }
    }
    source
}

fn decode(basis: &[u8], size: u64, mut input: impl Read, mut out: impl Write) -> Result<()> {
    ensure!(size <= MAX, "oversized prediction");
    let mut hash = Sha256::new();
    let mut block = [0u8; BLOCK];
    for pos in (0..size as usize).step_by(BLOCK) {
        let len = BLOCK.min(size as usize - pos);
        let block = &mut block[..len];
        let mut addr = [0; 4];
        input.read_exact(&mut addr)?;
        input.read_exact(block)?;
        let source = u32::from_le_bytes(addr);
        if source != LITERAL {
            let at = source as usize;
            let old = basis
                .get(at..at.checked_add(len).context("delta range overflow")?)
                .context("delta basis out of bounds")?;
            for (v, &b) in block.iter_mut().zip(old) {
                *v = v.wrapping_add(b);
            }
        }
        hash.update(&*block);
        out.write_all(block)?;
    }
    let mut expected = [0; 32];
    input.read_exact(&mut expected)?;
    ensure!(
        hash.finalize()[..] == expected,
        "reconstructed artifact checksum mismatch"
    );
    ensure!(input.read(&mut [0])? == 0, "trailing prediction data");
    Ok(())
}

pub(super) fn compress(old: &Path, new: &Path, size: u64, compressed: &Path) -> Result<()> {
    let basis = read_basis(old)?;
    let mut input = File::open(new)?;
    let hints = unwind::Unwind::detect(&basis, &mut input, size as usize);
    input.rewind()?;
    // Every worker: the residual is mostly zeros, and two workers took 0.81s
    // of a 0.93s return of a 205 MB executable where all of them take 0.19s
    // for the same bytes. Level 7 jobs are small, so memory stays bounded.
    let mut child = Command::new("zstd")
        .args(["-q", "-f", "-7", "-T0", "-", "-o"])
        .arg(compressed)
        .stdin(Stdio::piped())
        .spawn()?;
    let res = encode(
        &basis,
        size,
        BufReader::new(input),
        child.stdin.take().context("zstd stdin")?,
        hints.as_ref(),
    );
    let status = child.wait()?;
    res?;
    ensure!(status.success(), "prediction compression failed");
    Ok(())
}

pub(super) fn expand<R: Read>(
    old: &Path,
    size: u64,
    mut frame: std::io::Take<R>,
    output: File,
) -> Result<()> {
    ensure!(size <= MAX, "oversized prediction");
    let basis = read_basis(old)?;
    let decoder = zstd::Decoder::new(&mut frame)?;
    decode(&basis, size, BufReader::new(decoder), output)?;
    ensure!(frame.limit() == 0, "truncated prediction frame");
    Ok(())
}

/// Version 2 of the recipe: a run of blocks equal to the basis is one
/// 9-byte record instead of 8 KiB of zero residual each.
///
/// A one-line edit of a 206 MB debug executable changes 4036 of its 25166
/// blocks. Version 1 still pushed all 206 MB through `zstd` on the machine
/// and through `zstd -d` and a rewrite here, about a second for 0.3 MB of
/// change. Here the unchanged 84% never leaves the page cache: the machine
/// compares it, and this machine copies it file to file in the kernel.
const COPY: u8 = 0;
const RESIDUAL: u8 = 1;
const LITERAL_BLOCK: u8 = 2;

fn aligned(basis: &[u8], block: &[u8], pos: usize, shift: i64) -> Option<usize> {
    let at = usize::try_from(pos as i64 + shift).ok()?;
    (basis.get(at..at.checked_add(block.len())?)? == block).then_some(at)
}

fn encode_v2(
    basis: &[u8],
    chunks: impl IntoIterator<Item = impl AsRef<[u8]>>,
    mut out: impl Write,
    hints: Option<&unwind::Unwind>,
) -> Result<()> {
    ensure!(basis.len() as u64 <= MAX_V2, "oversized prediction");
    // An unchanged file never pays for the index (up to 64 MiB).
    let mut index: Option<(u32, Vec<u32>)> = None;
    let mut previous_shift = 0i64;
    let mut referenced = 0;
    // An open run of blocks equal to the basis: (source, length).
    let mut run: Option<(usize, usize)> = None;
    let mut residual = [0u8; BLOCK];
    let mut encode_block = |pos: usize, block: &[u8]| -> Result<()> {
        let len = block.len();
        if let Some(at) = aligned(basis, block, pos, previous_shift) {
            referenced += len;
            run = match run {
                Some((from, n)) if from + n == at => Some((from, n + len)),
                open => {
                    copy_record(&mut out, open)?;
                    Some((at, len))
                }
            };
        } else {
            copy_record(&mut out, run.take())?;
            let source = match hints.and_then(|h| h.source(basis, block, pos)) {
                Some(source) => source,
                None => {
                    let (bits, table) = match &index {
                        Some(index) => index,
                        None => index.insert(basis_index(basis)?),
                    };
                    best_source(basis, block, pos, previous_shift, *bits, table)
                }
            };
            if source == LITERAL {
                out.write_all(&[LITERAL_BLOCK])?;
                out.write_all(block)?;
            } else {
                referenced += len;
                previous_shift = i64::from(source) - pos as i64;
                let residual = &mut residual[..len];
                for ((r, v), old) in residual
                    .iter_mut()
                    .zip(block)
                    .zip(&basis[source as usize..])
                {
                    *r = v.wrapping_sub(*old);
                }
                out.write_all(&[RESIDUAL])?;
                out.write_all(&source.to_le_bytes())?;
                out.write_all(residual)?;
            }
        }
        if pos + len == 8 * 1024 * 1024 && referenced < 2 * 1024 * 1024 {
            bail!("insufficient aligned basis matches");
        }
        Ok(())
    };
    let mut pos = 0usize;
    for chunk in chunks {
        let chunk = chunk.as_ref();
        // Only the final block may be short. Runs and shifts span chunks.
        ensure!(pos.is_multiple_of(BLOCK), "partial prediction block");
        ensure!(chunk.len() <= MAX_V2 as usize - pos, "oversized prediction");
        for block in chunk.chunks(BLOCK) {
            encode_block(pos, block)?;
            pos += block.len();
        }
    }
    copy_record(&mut out, run)?;
    Ok(())
}

fn copy_record(out: &mut impl Write, run: Option<(usize, usize)>) -> Result<()> {
    if let Some((from, len)) = run {
        out.write_all(&[COPY])?;
        out.write_all(&(from as u32).to_le_bytes())?;
        out.write_all(&(len as u32).to_le_bytes())?;
    }
    Ok(())
}

fn basis_index(basis: &[u8]) -> Result<(u32, Vec<u32>)> {
    let bits = basis
        .len()
        .div_ceil(16)
        .max(2)
        .next_power_of_two()
        .ilog2()
        .min(24);
    let mut table = Vec::new();
    table.try_reserve_exact(1 << bits)?;
    table.resize(1 << bits, LITERAL);
    for i in (0..basis.len().saturating_sub(7)).step_by(16) {
        table[bucket(word(basis, i), bits)] = i as u32;
    }
    Ok((bits, table))
}

fn v2_len(f: &File, limit: u64) -> Result<u64> {
    let metadata = f.metadata()?;
    ensure!(metadata.is_file(), "delta input is not a regular file");
    let len = metadata.len();
    ensure!(len <= limit.min(MAX_V2), "oversized delta input");
    Ok(len)
}

fn read_exactly(f: impl Read, len: u64) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    data.try_reserve_exact(len as usize + 1)?;
    // One byte past the end shows a file that grew while being read.
    f.take(len + 1).read_to_end(&mut data)?;
    ensure!(data.len() as u64 == len, "delta input changed size");
    Ok(data)
}

const V2_CHUNK: usize = 1 << 20;

// Hash the very bytes given to the encoder, not a second read of a possibly
// mutable file. At most three chunks are live: reading, queued and encoding.
fn stream_v2(
    basis: &[u8],
    mut input: impl Read + Send,
    size: u64,
    mut out: impl Write,
    hints: Option<&unwind::Unwind>,
) -> Result<()> {
    ensure!(size <= MAX_V2, "oversized prediction");
    std::thread::scope(|scope| {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let reader = std::thread::Builder::new().spawn_scoped(scope, move || -> Result<_> {
            let mut hash = Sha256::new();
            for pos in (0..size).step_by(V2_CHUNK) {
                let len = (size - pos).min(V2_CHUNK as u64);
                let chunk = read_exactly((&mut input).take(len), len)?;
                hash.update(&chunk);
                ensure!(tx.send(chunk).is_ok(), "prediction encoder stopped");
            }
            ensure!(input.read(&mut [0])? == 0, "artifact grew");
            Ok(hash.finalize())
        })?;
        // On early rejection drop the receiver before joining the reader.
        let encoded = encode_v2(basis, rx, &mut out, hints);
        let digest = reader
            .join()
            .map_err(|_| anyhow::anyhow!("prediction reader failed"))?;
        encoded?;
        out.write_all(&digest?)?;
        Ok(())
    })
}

/// Machine side of version 2. The peer's limit applies to both files.
pub(super) fn compress_v2(
    old: &Path,
    new: &Path,
    size: u64,
    compressed: &Path,
    limit: u64,
) -> Result<()> {
    ensure!(size <= limit.min(MAX_V2), "oversized prediction");
    let old = File::open(old)?;
    let old_len = v2_len(&old, limit)?;
    let mut new = File::open(new)?;
    ensure!(v2_len(&new, limit)? == size, "delta input changed size");
    if size > MAX || old_len > MAX {
        // Keep just the random-access basis, at most a 64 MiB index and a
        // bounded set of buffers. Also cap zstd workers on very wide hosts.
        let basis = read_exactly(old, old_len)?;
        let hints = unwind::Unwind::detect(&basis, &mut new, size as usize);
        new.rewind()?;
        return zstd_v2(compressed, "-T8", |out| {
            stream_v2(&basis, new, size, out, hints.as_ref())
        });
    }
    let basis = std::thread::Builder::new().spawn(move || read_exactly(old, old_len))?;
    let new = read_exactly(new, size);
    let basis = basis
        .join()
        .map_err(|_| anyhow::anyhow!("basis reader failed"))??;
    let new = new?;
    let hints = unwind::Unwind::detect(&basis, &mut std::io::Cursor::new(&new[..]), new.len());
    zstd_v2(compressed, "-T0", |out| {
        std::thread::scope(|scope| {
            let digest =
                std::thread::Builder::new().spawn_scoped(scope, || Sha256::digest(&new))?;
            let encoded = encode_v2(&basis, [&new], &mut *out, hints.as_ref());
            let digest = digest
                .join()
                .map_err(|_| anyhow::anyhow!("digest worker failed"))?;
            encoded?;
            out.write_all(&digest)?;
            Ok(())
        })
    })
}

fn zstd_v2(
    compressed: &Path,
    workers: &str,
    encode: impl FnOnce(&mut dyn Write) -> Result<()>,
) -> Result<()> {
    let mut child = Command::new("zstd")
        .args(["-q", "-f", "-7", workers, "-", "-o"])
        .arg(compressed)
        .stdin(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let stdin = child.stdin.take().context("zstd stdin")?;
    let mut out = std::io::BufWriter::with_capacity(1 << 20, stdin);
    let res = encode(&mut out).and_then(|()| {
        out.flush()?;
        Ok(())
    });
    if res.is_err() {
        let _ = child.kill();
    }
    drop(out);
    let status = child.wait()?;
    res?;
    ensure!(status.success(), "prediction compression failed");
    Ok(())
}

/// Apply a version 2 recipe to an open basis, writing the staged output.
/// Returns the seconds spent on the final check: the digest the machine
/// computed over its file must be the digest of `tmp` as read back.
pub(super) fn expand_v2<R: Read>(
    basis: &File,
    size: u64,
    mut frame: std::io::Take<R>,
    mut output: File,
) -> Result<f64> {
    ensure!(size <= MAX_V2, "oversized prediction");
    let decoder = zstd::Decoder::new(&mut frame)?;
    let expected = decode_v2(basis, size, BufReader::new(decoder), &output)?;
    ensure!(frame.limit() == 0, "truncated prediction frame");
    // End to end: hash what is in the file now, not what was meant to go in.
    let checking = std::time::Instant::now();
    output.rewind()?;
    ensure!(
        output.metadata()?.len() == size,
        "reconstructed artifact size mismatch"
    );
    let mut hash = Sha256::new();
    let mut buffer = vec![0u8; 1 << 20];
    let mut output = output.take(size + 1);
    loop {
        let n = output.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hash.update(&buffer[..n]);
    }
    ensure!(output.limit() == 1, "reconstructed artifact size mismatch");
    ensure!(
        hash.finalize()[..] == expected,
        "reconstructed artifact checksum mismatch"
    );
    Ok(checking.elapsed().as_secs_f64())
}

/// Writes the output and returns the digest the recipe ends with. Every
/// range is checked against the basis as it is now and the declared size.
fn decode_v2(basis: &File, size: u64, mut input: impl Read, mut output: &File) -> Result<[u8; 32]> {
    let basis_len = v2_len(basis, MAX_V2)?;
    let mut basis = basis;
    let mut block = [0u8; BLOCK];
    let mut old = [0u8; BLOCK];
    let mut pos = 0u64;
    while pos < size {
        let mut kind = [0];
        input.read_exact(&mut kind)?;
        let len = BLOCK.min((size - pos) as usize);
        match kind[0] {
            COPY => {
                let mut words = [0; 8];
                input.read_exact(&mut words)?;
                let source = u64::from(u32::from_le_bytes(words[..4].try_into().unwrap()));
                let run = u64::from(u32::from_le_bytes(words[4..].try_into().unwrap()));
                ensure!(run > 0 && run <= size - pos, "delta range overflow");
                // Apart from the final block every record advances by at
                // least BLOCK bytes. Don't accept a byte-at-a-time recipe.
                ensure!(
                    run == size - pos || run.is_multiple_of(BLOCK as u64),
                    "partial copy run"
                );
                ensure!(source + run <= basis_len, "delta basis out of bounds");
                basis.seek(std::io::SeekFrom::Start(source))?;
                // File to file: the kernel copies, or shares extents, without
                // the bytes passing through this process.
                let copied = std::io::copy(&mut basis.take(run), &mut output)?;
                ensure!(copied == run, "delta basis out of bounds");
                pos += run;
            }
            RESIDUAL => {
                let mut source = [0; 4];
                input.read_exact(&mut source)?;
                let source = u64::from(u32::from_le_bytes(source));
                ensure!(
                    source + len as u64 <= basis_len,
                    "delta basis out of bounds"
                );
                let (block, old) = (&mut block[..len], &mut old[..len]);
                input.read_exact(block)?;
                basis.seek(std::io::SeekFrom::Start(source))?;
                basis.read_exact(old).context("delta basis out of bounds")?;
                for (v, &b) in block.iter_mut().zip(&*old) {
                    *v = v.wrapping_add(b);
                }
                output.write_all(block)?;
                pos += len as u64;
            }
            LITERAL_BLOCK => {
                let block = &mut block[..len];
                input.read_exact(block)?;
                output.write_all(block)?;
                pos += len as u64;
            }
            _ => bail!("unknown prediction record"),
        }
    }
    let mut expected = [0; 32];
    input.read_exact(&mut expected)?;
    ensure!(input.read(&mut [0])? == 0, "trailing prediction data");
    Ok(expected)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip_v2(old: &[u8], new: &[u8]) -> (Vec<u8>, Result<Vec<u8>>) {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("jr-recipe2-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut recipe = Vec::new();
        encode_v2(old, [new], &mut recipe, None).unwrap();
        let sent = recipe.clone();
        recipe.extend_from_slice(&Sha256::digest(new));
        std::fs::write(dir.join("old"), old).unwrap();
        let basis = File::open(dir.join("old")).unwrap();
        let output = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(dir.join("out"))
            .unwrap();
        let got = decode_v2(&basis, new.len() as u64, &recipe[..], &output)
            .map(|_| std::fs::read(dir.join("out")).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
        (sent, got)
    }

    #[test]
    fn v2_copies_unchanged_runs_and_sends_only_changed_blocks() {
        let old: Vec<u8> = (0..10 * BLOCK as u64 + 77)
            .map(|i| {
                // A Weyl sequence alone nearly repeats at short distances.
                let z = i.wrapping_mul(0x9e37_79b9_7f4a_7c15);
                let z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
                ((z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb) >> 56) as u8
            })
            .collect();
        // Unchanged: one copy record for the whole file.
        let (recipe, got) = round_trip_v2(&old, &old);
        assert_eq!(got.unwrap(), old);
        assert_eq!(recipe.len(), 9);
        // One byte changed in block 3: copy, one residual block, copy.
        let mut new = old.clone();
        new[3 * BLOCK + 5] ^= 0x55;
        let (recipe, got) = round_trip_v2(&old, &new);
        assert_eq!(got.unwrap(), new);
        assert_eq!(recipe.len(), 9 + (5 + BLOCK) + 9);
        // An insertion moves everything after it: still exact.
        let mut moved = old.clone();
        moved.splice(2 * BLOCK + 9..2 * BLOCK + 9, [1, 2, 3]);
        let (recipe, got) = round_trip_v2(&old, &moved);
        assert_eq!(got.unwrap(), moved);
        assert!(recipe.len() < 4 * BLOCK, "{}", recipe.len());
        // Unrelated and empty inputs.
        for (a, b) in [
            (&old[..], &b"x"[..]),
            (b"", b"abc"),
            (b"abc", b""),
            (b"", b""),
        ] {
            assert_eq!(round_trip_v2(a, b).1.unwrap(), b);
        }
    }

    #[test]
    fn layout_probe_tolerates_sparse_edits_but_not_just_a_shared_prefix() -> Result<()> {
        let old = tempfile::NamedTempFile::new()?;
        let mut new = tempfile::NamedTempFile::new()?;
        let size = 32 << 20;
        old.as_file().set_len(size)?;
        new.as_file().set_len(size)?;
        // Every sampled block differs, but has useful aligned residuals.
        for i in (1..64).step_by(2) {
            new.seek(std::io::SeekFrom::Start(i * size / 64))?;
            new.write_all(b"changed")?;
        }
        assert!(similar_layout(old.path(), new.path())?);
        // Only the first three windows still match. No large allocation or
        // digest should be needed to decline this unrelated layout.
        for i in (7..64).step_by(2) {
            new.seek(std::io::SeekFrom::Start(i * size / 64))?;
            new.write_all(&[1; 4096])?;
        }
        assert!(!similar_layout(old.path(), new.path())?);
        old.as_file().set_len(MAX_V2 + 1)?;
        assert!(similar_layout(old.path(), new.path()).is_err());
        Ok(())
    }

    #[test]
    fn v2_stream_preserves_runs_and_checks_the_exact_input() -> Result<()> {
        let old = vec![17; 2 * V2_CHUNK + 37];
        let mut new = old.clone();
        new[3] ^= 1;
        new[2 * V2_CHUNK + 3] ^= 2;
        let mut expected = Vec::new();
        encode_v2(&old, [&new], &mut expected, None)?;
        expected.extend_from_slice(&Sha256::digest(&new));
        let mut recipe = Vec::new();
        stream_v2(&old, &new[..], new.len() as u64, &mut recipe, None)?;
        assert_eq!(recipe, expected);
        // Short, growing, and over-limit streams must not commit a digest.
        for size in [1, 3, MAX_V2 + 1] {
            let mut wire = Vec::new();
            assert!(stream_v2(b"", &b"ab"[..], size, &mut wire, None).is_err());
            assert!(wire.len() < 32);
        }
        // A failed writer must release the blocked reader, not wait on it.
        let error = stream_v2(b"", std::io::repeat(0), MAX_V2, &mut [][..], None).unwrap_err();
        assert_eq!(
            error.downcast::<std::io::Error>()?.kind(),
            std::io::ErrorKind::WriteZero
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn v2_large_offsets_are_negotiated_bounded_and_verified() -> Result<()> {
        // A sparse basis exercises the last legal offset without allocating it.
        let mut old = tempfile::NamedTempFile::new()?;
        old.seek(std::io::SeekFrom::Start(MAX_V2 - 4))?;
        old.write_all(b"last")?;
        let small = tempfile::NamedTempFile::new()?;
        let wire = tempfile::NamedTempFile::new()?;
        assert_eq!(MAX, 512 << 20);
        assert_eq!(MAX_V2, 1 << 30);
        assert!(compress_v2(old.path(), small.path(), 0, wire.path(), MAX).is_err());
        assert!(compress_v2(small.path(), old.path(), MAX_V2, wire.path(), MAX).is_err());

        let mut recipe = Vec::new();
        copy_record(&mut recipe, Some((MAX_V2 as usize - 4, 4)))?;
        recipe.extend_from_slice(&Sha256::digest(b"last"));
        let apply = |size, recipe: &[u8]| -> Result<()> {
            let data = zstd::stream::encode_all(recipe, 1)?;
            let frame = data.as_slice().take(data.len() as u64);
            expand_v2(old.as_file(), size, frame, tempfile::tempfile()?)?;
            Ok(())
        };
        apply(4, &recipe)?;
        let failure = |size, recipe: &[u8]| apply(size, recipe).unwrap_err().to_string();
        assert!(failure(MAX_V2 + 1, &recipe).contains("oversized"));
        let mut corrupt = recipe.clone();
        *corrupt.last_mut().unwrap() ^= 1;
        assert!(failure(4, &corrupt).contains("checksum"));
        let mut f = old.reopen()?;
        f.seek(std::io::SeekFrom::Start(MAX_V2 - 1))?;
        f.write_all(b"!")?;
        assert!(failure(4, &recipe).contains("checksum"));
        f.set_len(MAX_V2 + 1)?;
        assert!(failure(4, &recipe).contains("oversized"));
        assert!(compress_v2(old.path(), small.path(), 0, wire.path(), u64::MAX).is_err());
        Ok(())
    }

    #[test]
    #[ignore = "set JR_V2_OLD and JR_V2_NEW to two builds of the same executable"]
    fn v2_real_files() -> Result<()> {
        let old = std::path::PathBuf::from(std::env::var_os("JR_V2_OLD").context("JR_V2_OLD")?);
        let new = std::path::PathBuf::from(std::env::var_os("JR_V2_NEW").context("JR_V2_NEW")?);
        let dir = tempfile::tempdir()?;
        let wire = dir.path().join("wire.zst");
        let size = new.metadata()?.len();
        if size > MAX {
            let started = std::time::Instant::now();
            let similar = similar_layout(&old, &new)?;
            eprintln!(
                "v2 layout match={similar} probe={:.3}s",
                started.elapsed().as_secs_f64()
            );
        }
        let started = std::time::Instant::now();
        compress_v2(&old, &new, size, &wire, MAX_V2)?;
        let encode = started.elapsed().as_secs_f64();
        let len = wire.metadata()?.len();
        let frame = File::open(&wire)?.take(len);
        let mut output = tempfile::tempfile_in(dir.path())?;
        let started = std::time::Instant::now();
        let verify = expand_v2(&File::open(&old)?, size, frame, output.try_clone()?)?;
        let decode = started.elapsed().as_secs_f64() - verify;
        // Independent byte comparison outside the timed section, still bounded.
        output.rewind()?;
        let mut input = File::open(new)?;
        let (mut a, mut b) = (vec![0; V2_CHUNK], vec![0; V2_CHUNK]);
        for pos in (0..size).step_by(V2_CHUNK) {
            let n = (size - pos).min(V2_CHUNK as u64) as usize;
            input.read_exact(&mut a[..n])?;
            output.read_exact(&mut b[..n])?;
            ensure!(a[..n] == b[..n], "mismatch in chunk at {pos}");
        }
        eprintln!(
            "v2 old={} new={size} wire={len} encode={encode:.3}s decode={decode:.3}s verify={verify:.3}s",
            old.metadata()?.len()
        );
        Ok(())
    }

    #[test]
    fn v2_recipe_never_reads_beyond_basis_or_writes_beyond_declared_size() {
        let dir = std::env::temp_dir().join(format!("jr-recipe2-bad-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("old"), [7u8; 100]).unwrap();
        let basis = File::open(dir.join("old")).unwrap();
        let run = |size: u64, recipe: &[u8]| {
            let _ = std::fs::remove_file(dir.join("out"));
            let output = File::create_new(dir.join("out")).unwrap();
            decode_v2(&basis, size, recipe, &output)
                .map(|_| std::fs::read(dir.join("out")).unwrap())
        };
        let copy = |source: u32, len: u32| {
            let mut r = vec![COPY];
            r.extend_from_slice(&source.to_le_bytes());
            r.extend_from_slice(&len.to_le_bytes());
            r
        };
        let digest = [0u8; 32];
        let ok = [copy(10, 50), digest.to_vec()].concat();
        assert_eq!(run(50, &ok).unwrap(), [7u8; 50]);
        // Past the end of the basis, past the declared size, empty, unknown,
        // truncated, and trailing data.
        assert!(run(50, &[copy(60, 50), digest.to_vec()].concat()).is_err());
        assert!(run(50, &[copy(0, 51), digest.to_vec()].concat()).is_err());
        assert!(run(50, &[copy(0, 0), digest.to_vec()].concat()).is_err());
        assert!(run(50, &[copy(0, 1), copy(1, 49), digest.to_vec()].concat()).is_err());
        assert!(run(50, &[vec![9], digest.to_vec()].concat()).is_err());
        assert!(run(50, &ok[..ok.len() - 1]).is_err());
        assert!(run(50, &[ok.clone(), vec![0]].concat()).is_err());
        let mut residual = vec![RESIDUAL];
        residual.extend_from_slice(&95u32.to_le_bytes());
        residual.extend_from_slice(&[0; 10]);
        residual.extend_from_slice(&digest);
        assert!(run(10, &residual).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalid_recipe_never_reads_beyond_basis_or_declared_output() {
        let mut input = Vec::new();
        encode(b"", 1, &b"x"[..], &mut input, None).unwrap();
        let mut result = Vec::new();
        decode(b"", 1, &input[..], &mut result).unwrap();
        assert_eq!(result, b"x");
        for len in [0, 3, 4, 5, input.len() - 1] {
            assert!(decode(b"", 1, &input[..len], std::io::sink()).is_err());
        }
        input.push(0);
        assert!(decode(b"", 1, &input[..], std::io::sink()).is_err());
        input.pop();
        input[..4].copy_from_slice(&(u32::MAX - 1).to_le_bytes());
        assert!(decode(b"", 1, &input[..], std::io::sink()).is_err());
        assert!(decode(b"", MAX + 1, &b""[..], std::io::sink()).is_err());
    }

    #[test]
    fn short_and_partial_blocks_allow_any_literal_bytes() {
        for len in [0, 1, 7, 8, 23, 24, BLOCK - 1, BLOCK, BLOCK + 1] {
            let new: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
            let mut recipe = Vec::new();
            encode(&[], len as u64, &new[..], &mut recipe, None).unwrap();
            let mut got = Vec::new();
            decode(&[], len as u64, &recipe[..], &mut got).unwrap();
            assert_eq!(got, new);
        }
    }
}
