// ── xxHash32 (seed-parameterized), byte-compatible with Bun.hash.xxHash32 ──

const PRIME32_1: u32 = 0x9E37_79B1;
const PRIME32_2: u32 = 0x85EB_CA77;
const PRIME32_3: u32 = 0xC2B2_AE3D;
const PRIME32_4: u32 = 0x27D4_EB2F;
const PRIME32_5: u32 = 0x1656_67B1;

fn read_u32_le(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

fn xxh32_round(acc: u32, input: u32) -> u32 {
    acc.wrapping_add(input.wrapping_mul(PRIME32_2))
        .rotate_left(13)
        .wrapping_mul(PRIME32_1)
}

/// xxHash32 with an explicit seed.
pub fn xxh32(data: &[u8], seed: u32) -> u32 {
    let len = data.len();
    let mut index = 0usize;
    let mut hash = if len >= 16 {
        let mut v1 = seed.wrapping_add(PRIME32_1).wrapping_add(PRIME32_2);
        let mut v2 = seed.wrapping_add(PRIME32_2);
        let mut v3 = seed;
        let mut v4 = seed.wrapping_sub(PRIME32_1);
        let (blocks, remainder) = data.as_chunks::<16>();
        for block in blocks {
            v1 = xxh32_round(v1, read_u32_le(block, 0));
            v2 = xxh32_round(v2, read_u32_le(block, 4));
            v3 = xxh32_round(v3, read_u32_le(block, 8));
            v4 = xxh32_round(v4, read_u32_le(block, 12));
        }
        index = len - remainder.len();
        v1.rotate_left(1)
            .wrapping_add(v2.rotate_left(7))
            .wrapping_add(v3.rotate_left(12))
            .wrapping_add(v4.rotate_left(18))
    } else {
        seed.wrapping_add(PRIME32_5)
    };
    hash = hash.wrapping_add(len as u32);
    while index + 4 <= len {
        hash = hash.wrapping_add(read_u32_le(data, index).wrapping_mul(PRIME32_3));
        hash = hash.rotate_left(17).wrapping_mul(PRIME32_4);
        index += 4;
    }
    while index < len {
        hash = hash.wrapping_add((data[index] as u32).wrapping_mul(PRIME32_5));
        hash = hash.rotate_left(11).wrapping_mul(PRIME32_1);
        index += 1;
    }
    hash ^= hash >> 15;
    hash = hash.wrapping_mul(PRIME32_2);
    hash ^= hash >> 13;
    hash = hash.wrapping_mul(PRIME32_3);
    hash ^= hash >> 16;
    hash
}
