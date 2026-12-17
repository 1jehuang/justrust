//! A file for the *last* macOS link, not a serialized shell or linker argv.
//! Header: magic, little-endian plan size, JSON plan, input bytes in order,
//! SHA-256 of the preceding bytes. No filenames or SDK search paths cross
//! the boundary. Like a test bundle this is for the builder's own trusted
//! inputs. A checksum is not authentication and a linker is not a sandbox.
use anyhow::{Context, Result, bail, ensure};
use object::read::macho::{LoadCommandVariant, MachOFile64};
use object::{Architecture, LittleEndian, Object, ObjectKind};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::Path;

pub(super) const LIMIT: usize = 512 << 20;
const HEADER_LIMIT: usize = 1 << 20;
const MAGIC: &[u8; 8] = b"JRLINK\0\x01";

#[derive(Serialize, Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub(super) struct Plan {
    pub job: String,
    pub target: String,
    pub minimum: String,
    pub dead_strip: bool,
    pub inputs: Vec<Input>,
}

#[derive(Serialize, Deserialize, Debug)]
pub(super) enum Input {
    Object(usize),
    Archive(usize),
    Framework(String),
    Library(String),
}

pub(super) fn arch(target: &str) -> Result<(&'static str, Architecture)> {
    Ok(match target {
        "aarch64-apple-darwin" => ("arm64", Architecture::Aarch64),
        "x86_64-apple-darwin" => ("x86_64", Architecture::X86_64),
        _ => bail!("expected an Apple Silicon or Intel macOS target"),
    })
}

pub(super) fn version(value: &str) -> bool {
    (1..=3).contains(&value.split('.').count())
        && value.split('.').all(|n| {
            !n.is_empty()
                && n.len() <= 5
                && n.bytes().all(|b| b.is_ascii_digit())
                && n.parse::<u16>().is_ok()
        })
}

fn object(data: &[u8], cpu: Architecture) -> Result<()> {
    let file = MachOFile64::<LittleEndian>::parse(data).context("expected a Mach-O object")?;
    ensure!(
        file.kind() == ObjectKind::Relocatable && file.architecture() == cpu,
        "wrong architecture or non-relocatable link input"
    );
    let mut platform = false;
    let mut consumed = 0;
    for command in file.macho_load_commands()? {
        let command = command?;
        ensure!(
            command.cmdsize().is_multiple_of(8),
            "misaligned load command"
        );
        consumed += command.cmdsize();
        match command.variant()? {
            LoadCommandVariant::LinkerOption(_) => {
                bail!("embedded linker options are not portable")
            }
            LoadCommandVariant::BuildVersion(build) => {
                ensure!(
                    !platform
                        && build.platform.get(LittleEndian) == object::macho::PLATFORM_MACOS
                        && u64::from(command.cmdsize())
                            == size_of_val(build) as u64
                                + 8 * u64::from(build.ntools.get(LittleEndian)),
                    "invalid or non-macOS input"
                );
                platform = true;
            }
            LoadCommandVariant::VersionMin(min) => {
                ensure!(
                    !platform
                        && command.cmd() == object::macho::LC_VERSION_MIN_MACOSX
                        && command.cmdsize() as usize == size_of_val(min),
                    "invalid or non-macOS input"
                );
                platform = true;
            }
            LoadCommandVariant::Segment64(..)
            | LoadCommandVariant::Symtab(_)
            | LoadCommandVariant::Dysymtab(_)
            | LoadCommandVariant::LinkeditData(_) => {}
            _ => bail!("unsupported Mach-O object command {}", command.cmd()),
        }
    }
    ensure!(
        platform && consumed == file.macho_header().sizeofcmds.get(LittleEndian),
        "missing macOS platform or malformed load command table"
    );
    Ok(())
}

fn archive(data: &[u8], cpu: Architecture) -> Result<()> {
    let ar = object::read::archive::ArchiveFile::parse(data)?;
    ensure!(!ar.is_thin(), "external archive references are forbidden");
    for member in ar.members() {
        let member = member?;
        ensure!(!member.is_thin(), "external archive member");
        object(member.data(data)?, cpu)?;
    }
    Ok(())
}

impl Plan {
    pub fn validate(&self) -> Result<Architecture> {
        let (_, cpu) = arch(&self.target)?;
        ensure!(super::valid_job(&self.job), "invalid link job ID");
        ensure!(version(&self.minimum), "invalid macOS deployment version");
        ensure!(
            self.inputs.len() <= 4096 && self.inputs.iter().any(|v| matches!(v, Input::Object(_))),
            "invalid link input count"
        );
        for input in &self.inputs {
            match input {
                Input::Framework(name) => ensure!(
                    !name.is_empty()
                        && name.len() <= 128
                        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'),
                    "invalid framework name"
                ),
                Input::Library(name) => ensure!(
                    matches!(
                        name.as_str(),
                        "System"
                            | "c"
                            | "m"
                            | "dl"
                            | "pthread"
                            | "objc"
                            | "c++"
                            | "iconv"
                            | "resolv"
                            | "z"
                            | "sqlite3"
                    ),
                    "unsupported macOS system library {name:?}"
                ),
                Input::Object(len) | Input::Archive(len) => {
                    ensure!((1..=LIMIT).contains(len), "invalid input length")
                }
            }
        }
        Ok(cpu)
    }
}

/// The caller chooses the output directory, never the bundle. Disk names
/// are generated by position and are not interpreted as options by ld.
pub(super) fn decode(
    data: &[u8],
    expected: Option<&str>,
    directory: Option<&Path>,
) -> Result<Plan> {
    ensure!(
        (44..=LIMIT).contains(&data.len()) && data.starts_with(MAGIC),
        "not a supported JustRust macOS link bundle"
    );
    let (body, checksum) = data.split_at(data.len() - 32);
    ensure!(
        &Sha256::digest(body)[..] == checksum,
        "link bundle checksum mismatch"
    );
    let len = u32::from_le_bytes(body[8..12].try_into()?) as usize;
    ensure!(
        len <= HEADER_LIMIT && len <= body.len() - 12,
        "invalid link header length"
    );
    let (header, mut rest) = body[12..].split_at(len);
    let plan: Plan = serde_json::from_slice(header)?;
    ensure!(
        expected.is_none_or(|t| t == plan.target),
        "link bundle target mismatch"
    );
    let cpu = plan.validate()?;
    for (i, input) in plan.inputs.iter().enumerate() {
        let (len, extension) = match input {
            Input::Object(len) => (*len, "o"),
            Input::Archive(len) => (*len, "a"),
            _ => continue,
        };
        let (bytes, remaining) = rest.split_at_checked(len).context("truncated link input")?;
        rest = remaining;
        if matches!(input, Input::Object(_)) {
            object(bytes, cpu)?;
        } else {
            archive(bytes, cpu)?;
        }
        if let Some(dir) = directory {
            crate::sys::create_private(&dir.join(format!("{i}.{extension}")))?.write_all(bytes)?;
        }
    }
    ensure!(rest.is_empty(), "trailing link input bytes");
    Ok(plan)
}

pub(crate) fn read(path: &Path) -> Result<Vec<u8>> {
    let file = std::fs::File::open(path)?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.len() <= LIMIT as u64,
        "not a regular link input within the size limit"
    );
    let mut data = Vec::with_capacity(meta.len() as usize);
    file.take(meta.len() + 1).read_to_end(&mut data)?;
    ensure!(data.len() as u64 == meta.len(), "link input changed size");
    Ok(data)
}

#[cfg(any(target_os = "linux", test))]
pub(super) fn write(plan: &Plan, files: &[std::path::PathBuf], output: &Path) -> Result<()> {
    let cpu = plan.validate()?;
    let header = serde_json::to_vec(plan)?;
    ensure!(header.len() <= HEADER_LIMIT, "link plan too large");
    let mut tmp = tempfile::NamedTempFile::new_in(output.parent().context("missing parent")?)?;
    let mut hash = Sha256::new();
    let mut total = 32;
    let mut append = |data: &[u8]| -> Result<()> {
        total += data.len();
        ensure!(total <= LIMIT, "link bundle exceeds 512 MiB");
        hash.update(data);
        tmp.write_all(data)?;
        Ok(())
    };
    append(MAGIC)?;
    append(&(header.len() as u32).to_le_bytes())?;
    append(&header)?;
    let mut paths = files.iter();
    for input in &plan.inputs {
        let (Input::Object(len) | Input::Archive(len)) = input else {
            continue;
        };
        let path = paths.next().context("missing object path")?;
        let data = read(path)?;
        ensure!(data.len() == *len, "link input changed size");
        if matches!(input, Input::Object(_)) {
            object(&data, cpu)?;
        } else {
            archive(&data, cpu).with_context(|| format!("invalid archive {}", path.display()))?;
        }
        append(&data)?;
    }
    ensure!(paths.next().is_none(), "extra link inputs");
    tmp.write_all(&hash.finalize())?;
    tmp.persist(output)?;
    Ok(())
}
