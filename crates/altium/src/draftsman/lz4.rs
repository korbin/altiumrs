//! LZ4 block codec and the chunked stream Draftsman documents are wrapped in.
//!
//! The stream is the `LZ4Stream` chunk format of the .NET `lz4net` library:
//! a sequence of chunks, each
//!
//! ```text
//! varint flags            bit 0 = compressed, bit 1 = high-compression
//!                         encoder (decodes the same), bits 2..4 = passes - 1
//! varint original_length  bytes this chunk expands to (1 MiB except the last)
//! varint stored_length    only when compressed
//! stored bytes            one raw LZ4 block, or the original bytes
//! ```
//!
//! with 7-bit little-endian varints. Chunks are independent: no match reaches
//! back into an earlier chunk.

use crate::error::{Error, Result};

/// Uncompressed size of every chunk but the last, as Altium writes them.
pub const CHUNK_SIZE: usize = 1 << 20;

const FLAG_COMPRESSED: u64 = 0x01;
const FLAG_HIGH_COMPRESSION: u64 = 0x02;
const FLAG_PASSES: u64 = 0x1C;

const MIN_MATCH: usize = 4;
/// The last five bytes of a block are always literals.
const LAST_LITERALS: usize = 5;
/// The last match must start at least twelve bytes before the end.
const MF_LIMIT: usize = 12;
const MAX_OFFSET: usize = 0xFFFF;
/// Upper bound on decoded bytes per encoded byte.
const MAX_EXPANSION: usize = 255;

/// Expand one raw LZ4 block that must decode to exactly `expected` bytes.
pub fn decompress_block(src: &[u8], expected: usize) -> Result<Vec<u8>> {
    let bad = |what: &str| Error::corrupt(format!("LZ4 block: {what}"));
    // No LZ4 block expands more than 255x (one length byte adds at most 255 output
    // bytes), so a larger declared size is corrupt; checking first also keeps a damaged
    // header from reserving an arbitrary amount of memory.
    if expected > src.len().saturating_mul(MAX_EXPANSION) {
        return Err(bad("declared size is larger than the block can hold"));
    }
    let mut dst: Vec<u8> = Vec::with_capacity(expected);
    let mut i = 0usize;
    let read_len = |i: &mut usize, mut n: usize| -> Result<usize> {
        loop {
            let b = *src.get(*i).ok_or_else(|| bad("length runs past the end"))?;
            *i += 1;
            n = n.checked_add(b as usize).ok_or_else(|| bad("length overflow"))?;
            if b != 255 {
                return Ok(n);
            }
        }
    };
    while i < src.len() {
        let token = src[i];
        i += 1;
        let mut lit = (token >> 4) as usize;
        if lit == 15 {
            lit = read_len(&mut i, lit)?;
        }
        let end = i.checked_add(lit).filter(|&e| e <= src.len()).ok_or_else(|| bad("literals run past the end"))?;
        dst.extend_from_slice(&src[i..end]);
        i = end;
        if i == src.len() {
            break;
        }
        if i + 2 > src.len() {
            return Err(bad("truncated match offset"));
        }
        let off = u16::from_le_bytes([src[i], src[i + 1]]) as usize;
        i += 2;
        if off == 0 || off > dst.len() {
            return Err(bad("match offset outside the output"));
        }
        let mut ml = (token & 15) as usize;
        if ml == 15 {
            ml = read_len(&mut i, ml)?;
        }
        ml += MIN_MATCH;
        if dst.len() + ml > expected {
            return Err(bad("output longer than declared"));
        }
        let start = dst.len() - off;
        if off >= ml {
            dst.extend_from_within(start..start + ml);
        } else {
            for k in 0..ml {
                let b = dst[start + k];
                dst.push(b);
            }
        }
    }
    if dst.len() != expected {
        return Err(bad(&format!("decoded {} bytes, declared {expected}", dst.len())));
    }
    Ok(dst)
}

fn push_len(out: &mut Vec<u8>, mut n: usize) {
    while n >= 255 {
        out.push(255);
        n -= 255;
    }
    out.push(n as u8);
}

fn push_sequence(out: &mut Vec<u8>, literals: &[u8], offset: usize, match_len: usize) {
    let lit = literals.len();
    let ml = match_len - MIN_MATCH;
    out.push(((lit.min(15) as u8) << 4) | ml.min(15) as u8);
    if lit >= 15 {
        push_len(out, lit - 15);
    }
    out.extend_from_slice(literals);
    out.extend_from_slice(&(offset as u16).to_le_bytes());
    if ml >= 15 {
        push_len(out, ml - 15);
    }
}

/// Compress into one raw LZ4 block (greedy single-probe hash matcher; output
/// any LZ4 decoder accepts, not byte-identical to Altium's encoder).
pub fn compress_block(src: &[u8]) -> Vec<u8> {
    let n = src.len();
    let mut out = Vec::with_capacity(n / 4 + 16);
    let mut anchor = 0usize;
    if n > MF_LIMIT {
        let mut table = vec![0u32; 1 << 16];
        let limit = n - MF_LIMIT;
        let mut i = 0usize;
        while i < limit {
            let seq = u32::from_le_bytes([src[i], src[i + 1], src[i + 2], src[i + 3]]);
            let h = (seq.wrapping_mul(2_654_435_761) >> 16) as usize;
            let cand = table[h] as usize;
            table[h] = i as u32 + 1;
            if cand != 0 {
                let c = cand - 1;
                if i - c <= MAX_OFFSET && src[c..c + MIN_MATCH] == src[i..i + MIN_MATCH] {
                    let max = n - LAST_LITERALS - i;
                    let mut ml = MIN_MATCH;
                    while ml < max && src[c + ml] == src[i + ml] {
                        ml += 1;
                    }
                    push_sequence(&mut out, &src[anchor..i], i - c, ml);
                    i += ml;
                    anchor = i;
                    continue;
                }
            }
            i += 1;
        }
    }
    let lit = n - anchor;
    out.push((lit.min(15) as u8) << 4);
    if lit >= 15 {
        push_len(&mut out, lit - 15);
    }
    out.extend_from_slice(&src[anchor..]);
    out
}

fn read_varint(b: &[u8], i: &mut usize) -> Result<u64> {
    let mut v = 0u64;
    let mut shift = 0u32;
    loop {
        let c = *b.get(*i).ok_or_else(|| Error::corrupt("LZ4 stream: truncated chunk header"))?;
        *i += 1;
        if shift > 56 {
            return Err(Error::corrupt("LZ4 stream: varint too long"));
        }
        v |= ((c & 0x7F) as u64) << shift;
        shift += 7;
        if c & 0x80 == 0 {
            return Ok(v);
        }
    }
}

fn push_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

/// Decode a whole chunk stream into the original bytes.
pub fn decode_stream(b: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < b.len() {
        let flags = read_varint(b, &mut i)?;
        if flags & !(FLAG_COMPRESSED | FLAG_HIGH_COMPRESSION | FLAG_PASSES) != 0 {
            return Err(Error::corrupt(format!("LZ4 stream: unknown chunk flags {flags:#x}")));
        }
        if flags & FLAG_PASSES != 0 {
            return Err(Error::unsupported("LZ4 stream: multi-pass chunks", None));
        }
        let original = usize::try_from(read_varint(b, &mut i)?)
            .map_err(|_| Error::corrupt("LZ4 stream: chunk length overflow"))?;
        let compressed = flags & FLAG_COMPRESSED != 0;
        let stored = if compressed {
            usize::try_from(read_varint(b, &mut i)?).map_err(|_| Error::corrupt("LZ4 stream: chunk length overflow"))?
        } else {
            original
        };
        let end = i.checked_add(stored).filter(|&e| e <= b.len())
            .ok_or_else(|| Error::corrupt("LZ4 stream: chunk runs past the end"))?;
        if compressed {
            out.extend_from_slice(&decompress_block(&b[i..end], original)?);
        } else {
            out.extend_from_slice(&b[i..end]);
        }
        i = end;
    }
    Ok(out)
}

/// Encode bytes as a chunk stream: `CHUNK_SIZE` chunks, each compressed unless
/// that would not make it smaller (then stored, as lz4net does).
pub fn encode_stream(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() / 4 + 64);
    for chunk in data.chunks(CHUNK_SIZE) {
        let c = compress_block(chunk);
        if c.len() < chunk.len() {
            push_varint(&mut out, FLAG_COMPRESSED);
            push_varint(&mut out, chunk.len() as u64);
            push_varint(&mut out, c.len() as u64);
            out.extend_from_slice(&c);
        } else {
            push_varint(&mut out, 0);
            push_varint(&mut out, chunk.len() as u64);
            out.extend_from_slice(chunk);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(n: usize) -> Vec<u8> {
        let mut v = Vec::with_capacity(n);
        let mut x = 0x1234_5678u32;
        while v.len() < n {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            if x % 3 == 0 {
                v.extend_from_slice(b"<Item><Id>42</Id><X>1.5118110236220477</X></Item>");
            } else {
                v.push((x >> 24) as u8);
            }
        }
        v.truncate(n);
        v
    }

    #[test]
    fn block_round_trips() {
        for n in [0, 1, 5, 12, 13, 64, 1000, 70_000] {
            let s = sample(n);
            let c = compress_block(&s);
            assert_eq!(decompress_block(&c, n).unwrap(), s, "n = {n}");
        }
    }

    #[test]
    fn overlapping_match_expands_a_run() {
        // "ab" then a 10-byte match at offset 2: "abababababab"
        // token 0x26: 2 literals, match length 6 + 4 = 10; trailing token: no literals
        let block = [0x26, b'a', b'b', 0x02, 0x00, 0x00];
        assert_eq!(decompress_block(&block, 12).unwrap(), b"abababababab");
    }

    #[test]
    fn impossible_declared_sizes_are_rejected_without_allocating() {
        assert!(decompress_block(&[0x10, b'a'], usize::MAX).is_err());
        let mut e = Vec::new();
        push_varint(&mut e, FLAG_COMPRESSED);
        push_varint(&mut e, 1 << 50);
        push_varint(&mut e, 2);
        e.extend_from_slice(&[0x10, b'a']);
        assert!(decode_stream(&e).is_err());
    }

    #[test]
    fn corrupt_offsets_are_rejected() {
        assert!(decompress_block(&[0x10, b'a', 0x05, 0x00], 10).is_err());
        assert!(decompress_block(&[0x10, b'a'], 2).is_err(), "length mismatch");
    }

    #[test]
    fn stream_round_trips_across_chunks() {
        let s = sample(CHUNK_SIZE * 2 + 1234);
        let e = encode_stream(&s);
        assert_eq!(decode_stream(&e).unwrap(), s);
        // three chunks: two full, one short
        let mut i = 0;
        let mut sizes = Vec::new();
        while i < e.len() {
            let f = read_varint(&e, &mut i).unwrap();
            let o = read_varint(&e, &mut i).unwrap() as usize;
            let st = if f & 1 != 0 { read_varint(&e, &mut i).unwrap() as usize } else { o };
            sizes.push(o);
            i += st;
        }
        assert_eq!(sizes, vec![CHUNK_SIZE, CHUNK_SIZE, 1234]);
    }

    #[test]
    fn stored_chunks_decode() {
        let mut e = Vec::new();
        push_varint(&mut e, 0);
        push_varint(&mut e, 3);
        e.extend_from_slice(b"abc");
        assert_eq!(decode_stream(&e).unwrap(), b"abc");
    }

    #[test]
    fn varints_are_seven_bit_little_endian() {
        let mut v = Vec::new();
        push_varint(&mut v, CHUNK_SIZE as u64);
        assert_eq!(v, [0x80, 0x80, 0x40]);
        let mut i = 0;
        assert_eq!(read_varint(&[0x80, 0xB0, 0x01], &mut i).unwrap(), 22528);
    }
}
