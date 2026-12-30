use std::fs;
use std::path::{Path, PathBuf};

/// Whether a read path is the checked playbook file itself, by canonical path. A path that
/// does not resolve from the checker's working directory, or no longer exists, is not.
pub(super) fn is_checked_file(path: &str, playbook_path: &Path) -> bool {
    match (fs::canonicalize(path), fs::canonicalize(playbook_path)) {
        (Ok(read), Ok(checked)) => read == checked,
        _ => false,
    }
}

/// Whether a read path canonicalizes to another installed copy of the playbook the loader
/// listed in `copies`. A path that does not resolve to one of them is not.
pub(super) fn is_installed_copy(path: &str, copies: &[PathBuf]) -> bool {
    let Ok(read) = fs::canonicalize(path) else {
        return false;
    };
    copies
        .iter()
        .any(|copy| fs::canonicalize(copy).is_ok_and(|copy| copy == read))
}

/// Whether a whole-file read's snapshot tag attests its lines: the producer tags the file's
/// text as it stood at the read, so the lines hash to that tag exactly when they are that text.
/// A playbook edited after the read changes its body, not the lines the read returned.
/// The text is normalized as the producer's `normalized_for_tag` normalizes it: one leading
/// BOM dropped, trailing blanks dropped before each line end. A result's lines do not say
/// whether the file ended with a newline, so both endings are tried.
pub(super) fn header_matches(tag: &str, lines: &[&str]) -> bool {
    let normalized: Vec<&str> = lines
        .iter()
        .enumerate()
        .map(|(index, &line)| {
            let line = if index == 0 { line.strip_prefix('\u{FEFF}').unwrap_or(line) } else { line };
            line.trim_end_matches([' ', '\t', '\r'])
        })
        .collect();
    let unterminated = normalized.join("\n");
    let terminated = format!("{unterminated}\n");
    let Some(want) = u32::from_str_radix(tag, 16).ok() else {
        return false;
    };
    [unterminated.as_str(), terminated.as_str()]
        .into_iter()
        .any(|text| xxh32(text.as_bytes(), 0) & 0xffff == want)
}

/// xxHash32 of `data` with `seed`: the algorithm the producer's snapshot tag is built on.
/// Mirrors `frank-tools` `snapshot.rs` `xxh32`, which this crate cannot import (its layer
/// sits above `frank-loader`'s).
fn xxh32(data: &[u8], seed: u32) -> u32 {
    const P1: u32 = 0x9E37_79B1;
    const P2: u32 = 0x85EB_CA77;
    const P3: u32 = 0xC2B2_AE3D;
    const P4: u32 = 0x27D4_EB2F;
    const P5: u32 = 0x1656_67B1;
    let word = |b: &[u8]| u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
    let mut blocks = data.chunks_exact(16);
    let mut hash = if data.len() >= 16 {
        let mut v = [
            seed.wrapping_add(P1).wrapping_add(P2),
            seed.wrapping_add(P2),
            seed,
            seed.wrapping_sub(P1),
        ];
        for block in &mut blocks {
            for (lane, bytes) in v.iter_mut().zip(block.chunks_exact(4)) {
                *lane = lane
                    .wrapping_add(word(bytes).wrapping_mul(P2))
                    .rotate_left(13)
                    .wrapping_mul(P1);
            }
        }
        v[0].rotate_left(1)
            .wrapping_add(v[1].rotate_left(7))
            .wrapping_add(v[2].rotate_left(12))
            .wrapping_add(v[3].rotate_left(18))
    } else {
        seed.wrapping_add(P5)
    };
    hash = hash.wrapping_add(data.len() as u32);
    let mut rest = blocks.remainder();
    while rest.len() >= 4 {
        hash = hash.wrapping_add(word(rest).wrapping_mul(P3)).rotate_left(17).wrapping_mul(P4);
        rest = &rest[4..];
    }
    for &byte in rest {
        hash = hash.wrapping_add(u32::from(byte).wrapping_mul(P5)).rotate_left(11).wrapping_mul(P1);
    }
    hash ^= hash >> 15;
    hash = hash.wrapping_mul(P2);
    hash ^= hash >> 13;
    hash = hash.wrapping_mul(P3);
    hash ^= hash >> 16;
    hash
}

/// The tag of the snapshot tag line the producer heads a plain read with: `[<display>#<hex>]`.
pub(super) fn snapshot_tag(line: &str) -> Option<&str> {
    let inner = line.strip_prefix('[')?.strip_suffix(']')?;
    let (_, hex) = inner.rsplit_once('#')?;
    (!hex.is_empty() && hex.chars().all(|c| c.is_ascii_hexdigit())).then_some(hex)
}
