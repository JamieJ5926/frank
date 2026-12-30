//! Embeds `README.md` and every `docs/**/*.md` page compressed in `$OUT_DIR/pages.rs`.

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

fn main() {
    let manifest_dir = PathBuf::from(
        std::env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR"),
    );
    let root = manifest_dir.join("../..");
    let out_dir = PathBuf::from(std::env::var_os("OUT_DIR").expect("cargo sets OUT_DIR"));

    let docs = root.join("docs");
    println!("cargo:rerun-if-changed={}", docs.display());
    let mut files = vec![root.join("README.md")];
    walk(&docs, &mut files);
    files.sort();

    let mut packed = Vec::new();
    let mut index = Vec::new();
    for file in &files {
        println!("cargo:rerun-if-changed={}", file.display());
        let path = file
            .strip_prefix(&root)
            .expect("walked file lies under the repository root")
            .components()
            .map(|part| part.as_os_str().to_str().expect("docs path is UTF-8"))
            .collect::<Vec<_>>()
            .join("/");
        let text =
            fs::read_to_string(file).unwrap_or_else(|e| panic!("reading {}: {e}", file.display()));
        index.push((path, packed.len(), text.len()));
        packed.extend(compress(text.as_bytes()));
    }

    let mut source = String::from("pub static COMPRESSED: &[u8] = b\"");
    for &b in &packed {
        let _ = write!(source, "\\x{b:02x}");
    }
    source.push_str("\";\n");
    source.push_str("pub static PAGE_INDEX: &[(&str, usize, usize)] = &[\n");
    for (path, start, len) in &index {
        let _ = writeln!(source, "    ({path:?}, {start}, {len}),");
    }
    source.push_str("];\n");

    let out = out_dir.join("pages.rs");
    fs::write(&out, source).unwrap_or_else(|e| panic!("writing {}: {e}", out.display()));
}

/// Compresses `blob` into the bitstream that `src/lib.rs` decodes, LSB-first: a flag bit picks a
/// literal byte (0, then 8 bits) or a match (1). A match is its length minus 4 (4 bits; 15 then 8
/// more bits for 19..=258), then its offset minus one in a 2-bit class (0: 7 bits, 1: 14 bits, 2:
/// 21 bits).
fn compress(blob: &[u8]) -> Vec<u8> {
    const MIN: usize = 4;
    const MAX: usize = 258;
    const WINDOW: usize = 1 << 20;
    const CHAIN: usize = 64;
    const NONE: u32 = u32::MAX;

    struct Bits {
        out: Vec<u8>,
        cur: u8,
        n: u8,
    }

    impl Bits {
        fn push(&mut self, v: u32, width: u32) {
            for k in 0..width {
                self.cur |= (((v >> k) & 1) as u8) << self.n;
                self.n += 1;
                if self.n == 8 {
                    self.out.push(self.cur);
                    self.cur = 0;
                    self.n = 0;
                }
            }
        }

        fn finish(mut self) -> Vec<u8> {
            if self.n > 0 {
                self.out.push(self.cur);
            }
            self.out
        }
    }

    let n = blob.len();
    let mut head = vec![NONE; 1 << 16];
    let mut prev = vec![NONE; n];
    let hash = |i: usize| -> usize {
        let v = u32::from_le_bytes([blob[i], blob[i + 1], blob[i + 2], blob[i + 3]]);
        (v.wrapping_mul(2_654_435_761) >> 16) as usize
    };

    let mut out = Bits {
        out: Vec::with_capacity(n / 2),
        cur: 0,
        n: 0,
    };

    let mut i = 0;
    while i < n {
        let mut best_len = 0;
        let mut best_off = 0;
        if i + MIN <= n {
            let h = hash(i);
            let mut cand = head[h];
            let mut steps = 0;
            while cand != NONE && steps < CHAIN {
                let c = cand as usize;
                let d = i - c;
                if d > WINDOW {
                    break;
                }
                let max = MAX.min(n - i);
                let mut l = 0;
                while l < max && blob[c + l] == blob[i + l] {
                    l += 1;
                }
                if l > best_len {
                    best_len = l;
                    best_off = d;
                    if l == max {
                        break;
                    }
                }
                cand = prev[c];
                steps += 1;
            }
            prev[i] = head[h];
            head[h] = i as u32;
        }

        if best_len >= MIN {
            out.push(1, 1);
            let lv = (best_len - MIN) as u32;
            if lv < 15 {
                out.push(lv, 4);
            } else {
                out.push(15, 4);
                out.push(lv, 8);
            }
            let ov = (best_off - 1) as u32;
            if ov < (1 << 7) {
                out.push(0, 2);
                out.push(ov, 7);
            } else if ov < (1 << 14) {
                out.push(1, 2);
                out.push(ov, 14);
            } else {
                out.push(2, 2);
                out.push(ov, 21);
            }
            for j in i + 1..i + best_len {
                if j + MIN <= n {
                    let h = hash(j);
                    prev[j] = head[h];
                    head[h] = j as u32;
                }
            }
            i += best_len;
        } else {
            out.push(0, 1);
            out.push(blob[i] as u32, 8);
            i += 1;
        }
    }
    out.finish()
}

/// Collects every `.md` file under `dir`, subdirectories included.
fn walk(dir: &Path, files: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries {
        let path = entry.expect("docs directory entry reads").path();
        // Dot-named entries are macOS metadata (AppleDouble `._` files), never docs.
        if path.file_name().is_some_and(|name| name.to_string_lossy().starts_with('.')) {
            continue;
        }
        if path.is_dir() {
            println!("cargo:rerun-if-changed={}", path.display());
            walk(&path, files);
        } else if path.extension().is_some_and(|ext| ext == "md") {
            files.push(path);
        }
    }
}
