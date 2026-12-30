//! Archive member writes for `write`: `write bundle.zip:path/in/archive` replaces that member, or
//! adds it when the archive does not hold one by that name.
//!
//! The archive is rebuilt next to the original and renamed over it, because neither zip nor tar
//! can replace a member in place. Every other member is copied through untouched: zip entries by
//! their raw stored bytes, so an entry compressed with a method this build cannot decode survives
//! the round trip.
//!
//! Source: a reference harness's archive writes are TypeScript and its Rust host has none, so the shape comes
//! from the `zip` and `tar` crates' own writer APIs.

use std::cell::Cell;
use std::fs::File;
use std::io::{Read, Seek, Write};
use std::path::Path;

use anyhow::{Context, Result, bail};
use frank_fmt::truncate::format_size;
use frank_fs::durable_write::durable_write;
use zip::write::SimpleFileOptions;

/// The archive formats one `write` path can name, longest suffix first.
const SUFFIXES: &[(&str, Format)] = &[
    (".tar.gz", Format::TarGz),
    (".tgz", Format::TarGz),
    (".tar", Format::Tar),
    (".zip", Format::Zip),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Zip,
    Tar,
    TarGz,
}

/// One parsed `archive:member` write target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub archive: String,
    pub member: String,
    pub format: Format,
}

/// The archive write a path names, or `None` for every other write. A path with several colons
/// names its archive by the last one that leaves a known archive suffix on the left, so a member
/// path may itself contain a colon.
pub fn target_of(path: &str) -> Option<Result<Target>> {
    for (index, _) in path.rmatch_indices(':') {
        let (archive, rest) = path.split_at(index);
        let member = &rest[1..];
        let Some((_, format)) = SUFFIXES
            .iter()
            .find(|(suffix, _)| archive.ends_with(suffix))
        else {
            continue;
        };
        if archive.is_empty() {
            return None;
        }
        if member.is_empty() {
            return Some(Err(anyhow::anyhow!(
                "{path} names no member: write {archive}:path/in/archive to add or replace one"
            )));
        }
        if let Err(error) = check_member(member) {
            return Some(Err(error));
        }
        return Some(Ok(Target {
            archive: archive.to_owned(),
            member: member.to_owned(),
            format: *format,
        }));
    }
    None
}

/// A member path is relative, stays inside the archive, and is not a directory.
fn check_member(member: &str) -> Result<()> {
    if member.starts_with('/') {
        bail!("archive member {member:?} must be a relative path");
    }
    for part in member.split('/') {
        match part {
            "" | "." => bail!("archive member {member:?} has an empty or `.` path segment"),
            ".." => bail!("archive member {member:?} must not climb out of the archive"),
            _ => {}
        }
    }
    Ok(())
}

/// What a finished archive write changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Receipt {
    pub bytes: usize,
    pub members: usize,
    pub replaced: bool,
}

/// Write `content` as `target.member` in `archive`, creating the archive when it is absent. The
/// write lands on a temporary file in the same directory and is renamed into place, so a reader
/// never sees a half-written archive and a failure leaves the original as it was.
pub fn write_member(
    archive: &Path,
    target: &Target,
    content: &[u8],
    max_archive_member_bytes: usize,
    archive_total_max_bytes: usize,
) -> Result<Receipt> {
    match target.format {
        Format::Zip => write_zip(archive, &target.member, content),
        Format::Tar | Format::TarGz => write_tar(
            archive,
            target.format,
            &target.member,
            content,
            max_archive_member_bytes,
            archive_total_max_bytes,
        ),
    }
}

fn write_zip(path: &Path, member: &str, content: &[u8]) -> Result<Receipt> {
    let mut archive = match File::open(path) {
        Ok(file) => Some(
            zip::ZipArchive::new(file)
                .with_context(|| format!("cannot read the zip archive {}", path.display()))?,
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(error).with_context(|| format!("cannot open {}", path.display()));
        }
    };

    let mut members = 0usize;
    let mut replaced = false;
    frank_fs::durable_write::durable_write_with(path, |file| {
        let mut writer = zip::ZipWriter::new(file);
        let mut written = false;

        if let Some(archive) = archive.as_mut() {
            for index in 0..archive.len() {
                let entry = archive.by_index_raw(index)?;
                if entry.name() == member {
                    replaced = true;
                    add_member(&mut writer, path, member, content)?;
                    written = true;
                    members += 1;
                    continue;
                }
                writer.raw_copy_file(entry)?;
                members += 1;
            }
        }
        if !written {
            add_member(&mut writer, path, member, content)?;
            members += 1;
        }
        writer.finish()?;
        Ok(())
    })
    .with_context(|| format!("cannot write {}", path.display()))?;
    Ok(Receipt {
        bytes: content.len(),
        members,
        replaced,
    })
}

fn add_member<W: Write + Seek>(
    writer: &mut zip::ZipWriter<W>,
    path: &Path,
    member: &str,
    content: &[u8],
) -> Result<()> {
    let mut options = SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .unix_permissions(0o644);
    // A zip entry with no timestamp reads as 1980, so a fresh member is stamped with now.
    if let Some(now) = now_datetime() {
        options = options.last_modified_time(now);
    }
    writer
        .start_file(member, options)
        .with_context(|| format!("cannot add {member} to {}", path.display()))?;
    writer
        .write_all(content)
        .with_context(|| format!("cannot write {member} into {}", path.display()))
}

/// One tar member, kept whole so the rewrite can put every header field back.
struct TarMember {
    path: String,
    header: tar::Header,
    data: Vec<u8>,
}

fn write_tar(
    archive: &Path,
    format: Format,
    member: &str,
    content: &[u8],
    max_archive_member_bytes: usize,
    archive_total_max_bytes: usize,
) -> Result<Receipt> {
    // Appends each member to a tar stream on `sink` and returns the sink. A member's data is
    // dropped as soon as it is appended, so only the members not yet written are still held.
    fn append_all<W: Write>(members: Vec<TarMember>, sink: W, archive: &Path) -> Result<W> {
        let mut builder = tar::Builder::new(sink);
        for TarMember {
            path,
            mut header,
            data,
        } in members
        {
            header.set_size(data.len() as u64);
            header.set_cksum();
            builder
                .append_data(&mut header, &path, data.as_slice())
                .with_context(|| format!("cannot add {} to {}", path, archive.display()))?;
        }
        Ok(builder.into_inner()?)
    }

    if let Ok(meta) = std::fs::metadata(archive)
        && meta.len() > archive_total_max_bytes as u64
    {
        bail!(
            "{} is {}, over the read.archiveTotalMaxBytes limit ({})",
            archive.display(),
            format_size(usize::try_from(meta.len()).unwrap_or(usize::MAX)),
            format_size(archive_total_max_bytes)
        );
    }
    let members = match std::fs::read(archive) {
        Ok(bytes) => read_tar(
            &bytes,
            format,
            archive,
            max_archive_member_bytes,
            archive_total_max_bytes,
        )?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => {
            return Err(error).with_context(|| format!("cannot open {}", archive.display()));
        }
    };

    let mut replaced = false;
    let mut out: Vec<TarMember> = Vec::with_capacity(members.len() + 1);
    for existing in members {
        if existing.path == member {
            replaced = true;
            out.push(TarMember {
                header: existing.header,
                path: member.to_owned(),
                data: content.to_vec(),
            });
            continue;
        }
        out.push(existing);
    }
    if !replaced {
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o644);
        header.set_mtime(now_secs());
        out.push(TarMember {
            path: member.to_owned(),
            header,
            data: content.to_vec(),
        });
    }

    // Pre-sized from the member lengths: a member is a 512-byte header with its data padded to
    // whole blocks, and the archive ends in two zero blocks. A long name adds blocks beyond this,
    // and the vector then grows as before.
    let capacity: usize = out.iter().map(|entry| entry.data.len() + 1024).sum();
    let members_written = out.len();
    let bytes = match format {
        Format::TarGz => {
            let encoder = append_all(
                out,
                flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default()),
                archive,
            )?;
            encoder.finish()?
        }
        _ => append_all(out, Vec::with_capacity(capacity + 1024), archive)?,
    };

    durable_write(archive, &bytes)
        .with_context(|| format!("cannot write {}", archive.display()))?;
    Ok(Receipt {
        bytes: content.len(),
        members: members_written,
        replaced,
    })
}

/// Counts the decompressed bytes a tar parse pulls, headers and extension entries included, and
/// fails once they pass `left`. `tripped` records that the failure was this budget, not a corrupt
/// archive.
struct StreamBudget<'a, R: Read> {
    inner: R,
    left: u64,
    tripped: &'a Cell<bool>,
}

impl<R: Read> Read for StreamBudget<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n as u64 > self.left {
            self.tripped.set(true);
            return Err(std::io::Error::other(
                "archive expands past read.archiveTotalMaxBytes",
            ));
        }
        self.left -= n as u64;
        Ok(n)
    }
}

fn read_tar(
    bytes: &[u8],
    format: Format,
    archive: &Path,
    max_archive_member_bytes: usize,
    archive_total_max_bytes: usize,
) -> Result<Vec<TarMember>> {
    // An empty file is an archive with no members yet, not a corrupt one.
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    let reader: Box<dyn Read> = match format {
        Format::TarGz => Box::new(flate2::read::GzDecoder::new(bytes)),
        _ => Box::new(bytes),
    };
    let tripped = Cell::new(false);
    let budget = StreamBudget {
        inner: reader,
        left: archive_total_max_bytes as u64,
        tripped: &tripped,
    };
    let mut builder = tar::Archive::new(budget);
    let parsed = (|| -> Result<Vec<TarMember>> {
        let mut members = Vec::new();
        let mut remaining = archive_total_max_bytes;
        for entry in builder
            .entries()
            .with_context(|| format!("cannot read the tar archive {}", archive.display()))?
        {
            let mut entry = entry?;
            if !entry.header().entry_type().is_file() {
                bail!(
                    "{} holds a member this write cannot rewrite (a link, device or directory); only regular files are supported",
                    archive.display()
                );
            }
            let member_path = entry
                .path()
                .with_context(|| format!("cannot read a member name in {}", archive.display()))?
                .to_string_lossy()
                .into_owned();
            let header = entry.header().clone();
            let what = format!("archive member {member_path} in {}", archive.display());
            let (cap, key, limit) = if remaining < max_archive_member_bytes {
                (
                    remaining,
                    "read.archiveTotalMaxBytes",
                    archive_total_max_bytes,
                )
            } else {
                (
                    max_archive_member_bytes,
                    "read.archiveMemberMaxBytes",
                    max_archive_member_bytes,
                )
            };
            let data = read_member_capped(&mut entry, &what, header.size()?, cap, key, limit)?;
            remaining -= data.len();
            members.push(TarMember {
                path: member_path,
                header,
                data,
            });
        }
        Ok(members)
    })();
    match parsed {
        Ok(members) => Ok(members),
        Err(_) if tripped.get() => bail!(
            "archive {} expands past the read.archiveTotalMaxBytes limit ({})",
            archive.display(),
            format_size(archive_total_max_bytes)
        ),
        Err(error) => Err(error),
    }
}

fn now_datetime() -> Option<zip::DateTime> {
    use chrono::{Datelike, Timelike};
    let now = chrono::Utc::now();
    zip::DateTime::from_date_and_time(
        u16::try_from(now.year()).ok()?,
        u8::try_from(now.month()).ok()?,
        u8::try_from(now.day()).ok()?,
        u8::try_from(now.hour()).ok()?,
        u8::try_from(now.minute()).ok()?,
        u8::try_from(now.second()).ok()?,
    )
    .ok()
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default()
}

/// Reads one archive member, failing once it passes `max` bytes. `size` is the member's declared
/// size and is what the error reports; the read itself never takes more than `max + 1` bytes.
pub(crate) fn read_member_capped(
    entry: &mut impl Read,
    what: &str,
    size: u64,
    max: usize,
    key: &str,
    limit: usize,
) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    entry
        .by_ref()
        .take(max as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > max {
        let shown = usize::try_from(size.max(bytes.len() as u64)).unwrap_or(usize::MAX);
        bail!(
            "{what} is {}, over the {key} limit ({})",
            format_size(shown),
            format_size(limit)
        );
    }
    Ok(bytes)
}
