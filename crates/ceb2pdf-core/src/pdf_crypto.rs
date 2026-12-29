//! Pure-Rust, zero-dependency cryptographic primitives and PDF Standard / SECURITY_CEB
//! password handlers (RFC 1321 MD5, FIPS 180-4 SHA-1/SHA-256/384/512, RFC 4648 Base64,
//! RC4, FIPS-197 AES-128/256 CBC/CTR, ISO 32000-1/2 R=2..6).

use anyhow::{Result, bail};
use encoding_rs::GBK;
use std::fmt;

use crate::crypto::zeroize_bytes;

/// Standard 32-byte PDF padding string (ISO 32000-1, Algorithm 2).
const PDF_PADDING: [u8; 32] = [
    0x28, 0xBF, 0x4E, 0x5E, 0x4E, 0x75, 0x8A, 0x41, 0x64, 0x00, 0x4E, 0x56, 0xFF, 0xFA, 0x01, 0x08,
    0x2E, 0x2E, 0x00, 0xB6, 0xD0, 0x68, 0x3E, 0x80, 0x2F, 0x0C, 0xA9, 0xFE, 0x64, 0x53, 0x69, 0x7A,
];

// ============================================================================
// MD5 (RFC 1321)
// ============================================================================

const MD5_S: [u32; 64] = [
    7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9,
    14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10, 15,
    21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
];

const MD5_K: [u32; 64] = [
    0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613, 0xfd469501,
    0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193, 0xa679438e, 0x49b40821,
    0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d, 0x02441453, 0xd8a1e681, 0xe7d3fbc8,
    0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed, 0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a,
    0xfffa3942, 0x8771f681, 0x6d9d6122, 0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70,
    0x289b7ec6, 0xeaa127fa, 0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665,
    0xf4292244, 0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
    0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb, 0xeb86d391,
];

#[inline]
fn md5_compress(state: &mut [u32; 4], chunk: &[u8]) {
    let mut m = [0u32; 16];
    for (dst, src) in m.iter_mut().zip(chunk.as_chunks::<4>().0) {
        *dst = u32::from_le_bytes(*src);
    }
    let [mut a, mut b, mut c, mut d] = *state;
    for i in 0..64 {
        let (f, g) = match i {
            0..=15 => ((b & c) | (!b & d), i),
            16..=31 => ((d & b) | (!d & c), (5 * i + 1) % 16),
            32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
            _ => (c ^ (b | !d), (7 * i) % 16),
        };
        let f = f.wrapping_add(a).wrapping_add(MD5_K[i]).wrapping_add(m[g]);
        a = d;
        d = c;
        c = b;
        b = b.wrapping_add(f.rotate_left(MD5_S[i]));
    }
    state[0] = state[0].wrapping_add(a);
    state[1] = state[1].wrapping_add(b);
    state[2] = state[2].wrapping_add(c);
    state[3] = state[3].wrapping_add(d);
}

pub fn md5(data: &[u8]) -> [u8; 16] {
    let mut state = [0x6745_2301u32, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476];
    let (chunks, rem) = data.as_chunks::<64>();
    for chunk in chunks {
        md5_compress(&mut state, chunk);
    }
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut tail = [0u8; 128];
    tail[..rem.len()].copy_from_slice(rem);
    tail[rem.len()] = 0x80;
    let total = if rem.len() < 56 { 64 } else { 128 };
    tail[total - 8..total].copy_from_slice(&bit_len.to_le_bytes());
    md5_compress(&mut state, &tail[..64]);
    if total == 128 {
        md5_compress(&mut state, &tail[64..128]);
    }
    let mut out = [0u8; 16];
    for (dst, &w) in out.as_chunks_mut::<4>().0.iter_mut().zip(&state) {
        dst.copy_from_slice(&w.to_le_bytes());
    }
    out
}

// ============================================================================
// SHA-1 (FIPS 180-4)
// ============================================================================

#[inline]
fn sha1_compress(state: &mut [u32; 5], chunk: &[u8]) {
    let mut w = [0u32; 80];
    for (dst, src) in w[..16].iter_mut().zip(chunk.as_chunks::<4>().0) {
        *dst = u32::from_be_bytes(*src);
    }
    for i in 16..80 {
        w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
    }
    let [mut a, mut b, mut c, mut d, mut e] = *state;
    for (i, &wi) in w.iter().enumerate() {
        let (f, k) = match i {
            0..=19 => ((b & c) | (!b & d), 0x5a82_7999u32),
            20..=39 => (b ^ c ^ d, 0x6ed9_eba1u32),
            40..=59 => ((b & c) | (b & d) | (c & d), 0x8f1b_bcdcu32),
            _ => (b ^ c ^ d, 0xca62_c1d6u32),
        };
        let temp = a
            .rotate_left(5)
            .wrapping_add(f)
            .wrapping_add(e)
            .wrapping_add(k)
            .wrapping_add(wi);
        e = d;
        d = c;
        c = b.rotate_left(30);
        b = a;
        a = temp;
    }
    state[0] = state[0].wrapping_add(a);
    state[1] = state[1].wrapping_add(b);
    state[2] = state[2].wrapping_add(c);
    state[3] = state[3].wrapping_add(d);
    state[4] = state[4].wrapping_add(e);
}

pub fn sha1(data: &[u8]) -> [u8; 20] {
    let mut state = [
        0x6745_2301u32,
        0xefcd_ab89,
        0x98ba_dcfe,
        0x1032_5476,
        0xc3d2_e1f0,
    ];
    let (chunks, rem) = data.as_chunks::<64>();
    for chunk in chunks {
        sha1_compress(&mut state, chunk);
    }
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut tail = [0u8; 128];
    tail[..rem.len()].copy_from_slice(rem);
    tail[rem.len()] = 0x80;
    let total = if rem.len() < 56 { 64 } else { 128 };
    tail[total - 8..total].copy_from_slice(&bit_len.to_be_bytes());
    sha1_compress(&mut state, &tail[..64]);
    if total == 128 {
        sha1_compress(&mut state, &tail[64..128]);
    }
    let mut out = [0u8; 20];
    for (dst, &w) in out.as_chunks_mut::<4>().0.iter_mut().zip(&state) {
        dst.copy_from_slice(&w.to_be_bytes());
    }
    out
}

// ============================================================================
// SHA-256 / SHA-384 / SHA-512 (FIPS 180-4)
// ============================================================================

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

#[inline]
fn sha256_compress(h: &mut [u32; 8], chunk: &[u8]) {
    let mut w = [0u32; 64];
    for (dst, src) in w[..16].iter_mut().zip(chunk.as_chunks::<4>().0) {
        *dst = u32::from_be_bytes(*src);
    }
    for i in 16..64 {
        let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
        let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16]
            .wrapping_add(s0)
            .wrapping_add(w[i - 7])
            .wrapping_add(s1);
    }
    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = *h;
    for i in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ (!e & g);
        let t1 = hh
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(SHA256_K[i])
            .wrapping_add(w[i]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let t2 = s0.wrapping_add(maj);

        hh = g;
        g = f;
        f = e;
        e = d.wrapping_add(t1);
        d = c;
        c = b;
        b = a;
        a = t1.wrapping_add(t2);
    }
    h[0] = h[0].wrapping_add(a);
    h[1] = h[1].wrapping_add(b);
    h[2] = h[2].wrapping_add(c);
    h[3] = h[3].wrapping_add(d);
    h[4] = h[4].wrapping_add(e);
    h[5] = h[5].wrapping_add(f);
    h[6] = h[6].wrapping_add(g);
    h[7] = h[7].wrapping_add(hh);
}

pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let (chunks, rem) = data.as_chunks::<64>();
    for chunk in chunks {
        sha256_compress(&mut h, chunk);
    }
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut tail = [0u8; 128];
    tail[..rem.len()].copy_from_slice(rem);
    tail[rem.len()] = 0x80;
    let total = if rem.len() < 56 { 64 } else { 128 };
    tail[total - 8..total].copy_from_slice(&bit_len.to_be_bytes());
    sha256_compress(&mut h, &tail[..64]);
    if total == 128 {
        sha256_compress(&mut h, &tail[64..128]);
    }
    let mut out = [0u8; 32];
    for (dst, &w) in out.as_chunks_mut::<4>().0.iter_mut().zip(&h) {
        dst.copy_from_slice(&w.to_be_bytes());
    }
    out
}

const SHA512_K: [u64; 80] = [
    0x428a2f98d728ae22,
    0x7137449123ef65cd,
    0xb5c0fbcfec4d3b2f,
    0xe9b5dba58189dbbc,
    0x3956c25bf348b538,
    0x59f111f1b605d019,
    0x923f82a4af194f9b,
    0xab1c5ed5da6d8118,
    0xd807aa98a3030242,
    0x12835b0145706fbe,
    0x243185be4ee4b28c,
    0x550c7dc3d5ffb4e2,
    0x72be5d74f27b896f,
    0x80deb1fe3b1696b1,
    0x9bdc06a725c71235,
    0xc19bf174cf692694,
    0xe49b69c19ef14ad2,
    0xefbe4786384f25e3,
    0x0fc19dc68b8cd5b5,
    0x240ca1cc77ac9c65,
    0x2de92c6f592b0275,
    0x4a7484aa6ea6e483,
    0x5cb0a9dcbd41fbd4,
    0x76f988da831153b5,
    0x983e5152ee66dfab,
    0xa831c66d2db43210,
    0xb00327c898fb213f,
    0xbf597fc7beef0ee4,
    0xc6e00bf33da88fc2,
    0xd5a79147930aa725,
    0x06ca6351e003826f,
    0x142929670a0e6e70,
    0x27b70a8546d22ffc,
    0x2e1b21385c26c926,
    0x4d2c6dfc5ac42aed,
    0x53380d139d95b3df,
    0x650a73548baf63de,
    0x766a0abb3c77b2a8,
    0x81c2c92e47edaee6,
    0x92722c851482353b,
    0xa2bfe8a14cf10364,
    0xa81a664bbc423001,
    0xc24b8b70d0f89791,
    0xc76c51a30654be30,
    0xd192e819d6ef5218,
    0xd69906245565a910,
    0xf40e35855771202a,
    0x106aa07032bbd1b8,
    0x19a4c116b8d2d0c8,
    0x1e376c085141ab53,
    0x2748774cdf8eeb99,
    0x34b0bcb5e19b48a8,
    0x391c0cb3c5c95a63,
    0x4ed8aa4ae3418acb,
    0x5b9cca4f7763e373,
    0x682e6ff3d6b2b8a3,
    0x748f82ee5defb2fc,
    0x78a5636f43172f60,
    0x84c87814a1f0ab72,
    0x8cc702081a6439ec,
    0x90befffa23631e28,
    0xa4506cebde82bde9,
    0xbef9a3f7b2c67915,
    0xc67178f2e372532b,
    0xca273eceea26619c,
    0xd186b8c721c0c207,
    0xeada7dd6cde0eb1e,
    0xf57d4f7fee6ed178,
    0x06f067aa72176fba,
    0x0a637dc5a2c898a6,
    0x113f9804bef90dae,
    0x1b710b35131c471b,
    0x28db77f523047d84,
    0x32caab7b40c72493,
    0x3c9ebe0a15c9bebc,
    0x431d67c49c100d4c,
    0x4cc5d4becb3e42b6,
    0x597f299cfc657e2a,
    0x5fcb6fab3ad6faec,
    0x6c44198c4a475817,
];

#[inline]
fn sha512_compress(h: &mut [u64; 8], chunk: &[u8]) {
    let mut w = [0u64; 80];
    for (dst, src) in w[..16].iter_mut().zip(chunk.as_chunks::<8>().0) {
        *dst = u64::from_be_bytes(*src);
    }
    for i in 16..80 {
        let s0 = w[i - 15].rotate_right(1) ^ w[i - 15].rotate_right(8) ^ (w[i - 15] >> 7);
        let s1 = w[i - 2].rotate_right(19) ^ w[i - 2].rotate_right(61) ^ (w[i - 2] >> 6);
        w[i] = w[i - 16]
            .wrapping_add(s0)
            .wrapping_add(w[i - 7])
            .wrapping_add(s1);
    }
    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = *h;
    for i in 0..80 {
        let s1 = e.rotate_right(14) ^ e.rotate_right(18) ^ e.rotate_right(41);
        let ch = (e & f) ^ (!e & g);
        let t1 = hh
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(SHA512_K[i])
            .wrapping_add(w[i]);
        let s0 = a.rotate_right(28) ^ a.rotate_right(34) ^ a.rotate_right(39);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let t2 = s0.wrapping_add(maj);

        hh = g;
        g = f;
        f = e;
        e = d.wrapping_add(t1);
        d = c;
        c = b;
        b = a;
        a = t1.wrapping_add(t2);
    }
    h[0] = h[0].wrapping_add(a);
    h[1] = h[1].wrapping_add(b);
    h[2] = h[2].wrapping_add(c);
    h[3] = h[3].wrapping_add(d);
    h[4] = h[4].wrapping_add(e);
    h[5] = h[5].wrapping_add(f);
    h[6] = h[6].wrapping_add(g);
    h[7] = h[7].wrapping_add(hh);
}

fn sha512_core(data: &[u8], mut h: [u64; 8]) -> [u8; 64] {
    let (chunks, rem) = data.as_chunks::<128>();
    for chunk in chunks {
        sha512_compress(&mut h, chunk);
    }
    let bit_len = (data.len() as u128).wrapping_mul(8);
    let mut tail = [0u8; 256];
    tail[..rem.len()].copy_from_slice(rem);
    tail[rem.len()] = 0x80;
    let total = if rem.len() < 112 { 128 } else { 256 };
    tail[total - 16..total].copy_from_slice(&bit_len.to_be_bytes());
    sha512_compress(&mut h, &tail[..128]);
    if total == 256 {
        sha512_compress(&mut h, &tail[128..256]);
    }
    let mut out = [0u8; 64];
    for (dst, &w) in out.as_chunks_mut::<8>().0.iter_mut().zip(&h) {
        dst.copy_from_slice(&w.to_be_bytes());
    }
    out
}

pub fn sha512(data: &[u8]) -> [u8; 64] {
    sha512_core(
        data,
        [
            0x6a09e667f3bcc908,
            0xbb67ae8584caa73b,
            0x3c6ef372fe94f82b,
            0xa54ff53a5f1d36f1,
            0x510e527fade682d1,
            0x9b05688c2b3e6c1f,
            0x1f83d9abfb41bd6b,
            0x5be0cd19137e2179,
        ],
    )
}

pub fn sha384(data: &[u8]) -> [u8; 48] {
    let full = sha512_core(
        data,
        [
            0xcbbb9d5dc1059ed8,
            0x629a292a367cd507,
            0x9159015a3070dd17,
            0x152fecd8f70e5939,
            0x67332667ffc00b31,
            0x8eb44a8768581511,
            0xdb0c2e0d64f98fa7,
            0x47b5481dbefa4fa4,
        ],
    );
    let mut out = [0u8; 48];
    out.copy_from_slice(&full[..48]);
    out
}

// ============================================================================
// Base64 (RFC 4648, no line breaks) & Founder SECURITY_CEB password hash
// ============================================================================

pub fn base64_encode(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

pub fn base64_decode(s: &str) -> Result<Vec<u8>> {
    fn decode_val(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }

    let clean: Vec<u8> = s
        .bytes()
        .filter(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
        .collect();
    if clean.is_empty() {
        return Ok(Vec::new());
    }
    if !clean.len().is_multiple_of(4) {
        bail!("Invalid Base64 length: {}", clean.len());
    }

    let mut out = Vec::with_capacity((clean.len() / 4) * 3);
    let num_chunks = clean.len() / 4;
    for (ci, chunk) in clean.as_chunks::<4>().0.iter().enumerate() {
        let p2 = chunk[2] == b'=';
        let p3 = chunk[3] == b'=';
        if (p2 || p3) && ci + 1 != num_chunks {
            bail!("Invalid Base64 padding position");
        }
        if p2 && !p3 {
            bail!("Invalid Base64 padding sequence");
        }
        let v0 = decode_val(chunk[0])
            .ok_or_else(|| anyhow::anyhow!("Invalid Base64 byte 0x{:02x}", chunk[0]))?;
        let v1 = decode_val(chunk[1])
            .ok_or_else(|| anyhow::anyhow!("Invalid Base64 byte 0x{:02x}", chunk[1]))?;
        let v2 = if p2 {
            0
        } else {
            decode_val(chunk[2])
                .ok_or_else(|| anyhow::anyhow!("Invalid Base64 byte 0x{:02x}", chunk[2]))?
        };
        let v3 = if p3 {
            0
        } else {
            decode_val(chunk[3])
                .ok_or_else(|| anyhow::anyhow!("Invalid Base64 byte 0x{:02x}", chunk[3]))?
        };

        out.push((v0 << 2) | (v1 >> 4));
        if !p2 {
            out.push((v1 << 4) | (v2 >> 2));
        }
        if !p3 {
            out.push((v2 << 6) | v3);
        }
    }
    Ok(out)
}

/// Exact match to `CEBWrapper.dll` `sub_1010F740`:
/// `CMD5Hash` (16-byte raw MD5 digest) followed by `CBase64Encoder` without line breaks.
pub fn security_ceb_password_hash(password_bytes: &[u8]) -> String {
    base64_encode(&md5(password_bytes))
}

// ============================================================================
// Standard RC4
// ============================================================================

pub fn rc4(key: &[u8], data: &[u8]) -> Vec<u8> {
    if key.is_empty() || data.is_empty() {
        return data.to_vec();
    }
    let mut s = [0u8; 256];
    for (i, slot) in s.iter_mut().enumerate() {
        *slot = i as u8;
    }
    let mut j: u8 = 0;
    for i in 0..256 {
        j = j.wrapping_add(s[i]).wrapping_add(key[i % key.len()]);
        s.swap(i, j as usize);
    }
    let mut out = vec![0u8; data.len()];
    let mut i: u8 = 0;
    j = 0;
    for (idx, &b) in data.iter().enumerate() {
        i = i.wrapping_add(1);
        j = j.wrapping_add(s[i as usize]);
        s.swap(i as usize, j as usize);
        let k = s[s[i as usize].wrapping_add(s[j as usize]) as usize];
        out[idx] = b ^ k;
    }
    out
}

// ============================================================================
// AES-128 / AES-256 (FIPS 197) + CBC
// ============================================================================

#[inline]
const fn xtime(x: u8) -> u8 {
    (x << 1) ^ (if (x & 0x80) != 0 { 0x1b } else { 0 })
}

#[inline]
const fn gf_mul_const(mut a: u8, mut b: u8) -> u8 {
    let mut p = 0u8;
    let mut i = 0;
    while i < 8 {
        if (b & 1) != 0 {
            p ^= a;
        }
        a = xtime(a);
        b >>= 1;
        i += 1;
    }
    p
}

const fn gf_inv_const(a: u8) -> u8 {
    if a == 0 {
        return 0;
    }
    let mut r = 1u8;
    let mut base = a;
    let mut exp = 254u8;
    while exp > 0 {
        if (exp & 1) != 0 {
            r = gf_mul_const(r, base);
        }
        base = gf_mul_const(base, base);
        exp >>= 1;
    }
    r
}

const fn build_sbox() -> [u8; 256] {
    let mut sbox = [0u8; 256];
    let mut x = 0usize;
    while x < 256 {
        let q = gf_inv_const(x as u8);
        sbox[x] =
            q ^ q.rotate_left(1) ^ q.rotate_left(2) ^ q.rotate_left(3) ^ q.rotate_left(4) ^ 0x63;
        x += 1;
    }
    sbox
}

const fn build_inv_sbox(sbox: [u8; 256]) -> [u8; 256] {
    let mut inv = [0u8; 256];
    let mut x = 0usize;
    while x < 256 {
        inv[sbox[x] as usize] = x as u8;
        x += 1;
    }
    inv
}

const AES_SBOX: [u8; 256] = build_sbox();
const AES_INV_SBOX: [u8; 256] = build_inv_sbox(AES_SBOX);

#[inline]
fn gf_mul_9(x: u8) -> u8 {
    let x2 = xtime(x);
    let x4 = xtime(x2);
    let x8 = xtime(x4);
    x8 ^ x
}

#[inline]
fn gf_mul_11(x: u8) -> u8 {
    let x2 = xtime(x);
    let x4 = xtime(x2);
    let x8 = xtime(x4);
    x8 ^ x2 ^ x
}

#[inline]
fn gf_mul_13(x: u8) -> u8 {
    let x2 = xtime(x);
    let x4 = xtime(x2);
    let x8 = xtime(x4);
    x8 ^ x4 ^ x
}

#[inline]
fn gf_mul_14(x: u8) -> u8 {
    let x2 = xtime(x);
    let x4 = xtime(x2);
    let x8 = xtime(x4);
    x8 ^ x4 ^ x2
}

#[derive(Clone)]
pub(crate) struct Aes {
    nr: usize,
    round_keys: [[u8; 16]; 15],
}

impl Drop for Aes {
    fn drop(&mut self) {
        for rk in &mut self.round_keys {
            zeroize_bytes(rk);
        }
    }
}

impl Aes {
    pub(crate) fn new(key: &[u8]) -> Result<Self> {
        let (nk, nr) = match key.len() {
            16 => (4usize, 10usize),
            32 => (8usize, 14usize),
            other => bail!("Unsupported AES key length {} bytes", other),
        };
        let total_words = 4 * (nr + 1);
        let mut w = [[0u8; 4]; 60];
        for (dst, src) in w[..nk].iter_mut().zip(key.as_chunks::<4>().0) {
            *dst = *src;
        }
        let mut rcon = 1u8;
        for i in nk..total_words {
            let mut temp = w[i - 1];
            if i % nk == 0 {
                temp = [
                    AES_SBOX[temp[1] as usize] ^ rcon,
                    AES_SBOX[temp[2] as usize],
                    AES_SBOX[temp[3] as usize],
                    AES_SBOX[temp[0] as usize],
                ];
                rcon = xtime(rcon);
            } else if nk == 8 && i % nk == 4 {
                temp = [
                    AES_SBOX[temp[0] as usize],
                    AES_SBOX[temp[1] as usize],
                    AES_SBOX[temp[2] as usize],
                    AES_SBOX[temp[3] as usize],
                ];
            }
            for j in 0..4 {
                w[i][j] = w[i - nk][j] ^ temp[j];
            }
        }
        let mut round_keys = [[0u8; 16]; 15];
        for (r, rk) in round_keys[..=nr].iter_mut().enumerate() {
            for c in 0..4 {
                rk[c * 4..c * 4 + 4].copy_from_slice(&w[r * 4 + c]);
            }
        }
        for word in &mut w {
            zeroize_bytes(word);
        }
        Ok(Self { nr, round_keys })
    }

    pub(crate) fn encrypt_block(&self, block: [u8; 16]) -> [u8; 16] {
        let mut s = block;
        Self::add_round_key(&mut s, &self.round_keys[0]);
        for rk in &self.round_keys[1..self.nr] {
            for b in &mut s {
                *b = AES_SBOX[*b as usize];
            }
            Self::shift_rows(&mut s);
            Self::mix_columns(&mut s);
            Self::add_round_key(&mut s, rk);
        }
        for b in &mut s {
            *b = AES_SBOX[*b as usize];
        }
        Self::shift_rows(&mut s);
        Self::add_round_key(&mut s, &self.round_keys[self.nr]);
        s
    }

    pub(crate) fn decrypt_block(&self, block: [u8; 16]) -> [u8; 16] {
        let mut s = block;
        Self::add_round_key(&mut s, &self.round_keys[self.nr]);
        for r in (1..self.nr).rev() {
            Self::inv_shift_rows(&mut s);
            for b in &mut s {
                *b = AES_INV_SBOX[*b as usize];
            }
            Self::add_round_key(&mut s, &self.round_keys[r]);
            Self::inv_mix_columns(&mut s);
        }
        Self::inv_shift_rows(&mut s);
        for b in &mut s {
            *b = AES_INV_SBOX[*b as usize];
        }
        Self::add_round_key(&mut s, &self.round_keys[0]);
        s
    }

    pub(crate) fn cbc_decrypt_pkcs7(&self, iv: [u8; 16], data: &[u8]) -> Result<Vec<u8>> {
        if data.is_empty() {
            return Ok(Vec::new());
        }
        if !data.len().is_multiple_of(16) {
            bail!(
                "AES-CBC ciphertext length {} is not a multiple of 16",
                data.len()
            );
        }
        let mut plain = Vec::with_capacity(data.len());
        let mut prev = iv;
        for chunk in data.as_chunks::<16>().0 {
            let dec = self.decrypt_block(*chunk);
            for i in 0..16 {
                plain.push(dec[i] ^ prev[i]);
            }
            prev = *chunk;
        }
        if let Some(&pad) = plain.last() {
            let p = pad as usize;
            if (1..=16).contains(&p)
                && p <= plain.len()
                && plain[plain.len() - p..].iter().all(|&b| b == pad)
            {
                plain.truncate(plain.len() - p);
            }
        }
        Ok(plain)
    }

    pub(crate) fn ctr_crypt(&self, iv: [u8; 16], data: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(data.len());
        let mut ctr = u128::from_be_bytes(iv);
        for chunk in data.chunks(16) {
            let keystream = self.encrypt_block(ctr.to_be_bytes());
            for (i, &b) in chunk.iter().enumerate() {
                out.push(b ^ keystream[i]);
            }
            ctr = ctr.wrapping_add(1);
        }
        out
    }

    #[inline]
    fn add_round_key(s: &mut [u8; 16], rk: &[u8; 16]) {
        for i in 0..16 {
            s[i] ^= rk[i];
        }
    }

    fn shift_rows(s: &mut [u8; 16]) {
        let t = *s;
        s[1] = t[5];
        s[5] = t[9];
        s[9] = t[13];
        s[13] = t[1];

        s[2] = t[10];
        s[6] = t[14];
        s[10] = t[2];
        s[14] = t[6];

        s[3] = t[15];
        s[7] = t[3];
        s[11] = t[7];
        s[15] = t[11];
    }

    fn inv_shift_rows(s: &mut [u8; 16]) {
        let t = *s;
        s[1] = t[13];
        s[5] = t[1];
        s[9] = t[5];
        s[13] = t[9];

        s[2] = t[10];
        s[6] = t[14];
        s[10] = t[2];
        s[14] = t[6];

        s[3] = t[7];
        s[7] = t[11];
        s[11] = t[15];
        s[15] = t[3];
    }

    fn mix_columns(s: &mut [u8; 16]) {
        for c in 0..4 {
            let i = c * 4;
            let [a0, a1, a2, a3] = [s[i], s[i + 1], s[i + 2], s[i + 3]];
            let t = a0 ^ a1 ^ a2 ^ a3;
            s[i] = a0 ^ t ^ xtime(a0 ^ a1);
            s[i + 1] = a1 ^ t ^ xtime(a1 ^ a2);
            s[i + 2] = a2 ^ t ^ xtime(a2 ^ a3);
            s[i + 3] = a3 ^ t ^ xtime(a3 ^ a0);
        }
    }

    fn inv_mix_columns(s: &mut [u8; 16]) {
        for c in 0..4 {
            let i = c * 4;
            let [a0, a1, a2, a3] = [s[i], s[i + 1], s[i + 2], s[i + 3]];
            s[i] = gf_mul_14(a0) ^ gf_mul_11(a1) ^ gf_mul_13(a2) ^ gf_mul_9(a3);
            s[i + 1] = gf_mul_9(a0) ^ gf_mul_14(a1) ^ gf_mul_11(a2) ^ gf_mul_13(a3);
            s[i + 2] = gf_mul_13(a0) ^ gf_mul_9(a1) ^ gf_mul_14(a2) ^ gf_mul_11(a3);
            s[i + 3] = gf_mul_11(a0) ^ gf_mul_13(a1) ^ gf_mul_9(a2) ^ gf_mul_14(a3);
        }
    }
}

pub fn aes_cbc_encrypt_nopad(key: &[u8], iv: [u8; 16], data: &[u8]) -> Result<Vec<u8>> {
    if !data.len().is_multiple_of(16) {
        bail!(
            "AES-CBC input length {} is not a multiple of 16",
            data.len()
        );
    }
    let aes = Aes::new(key)?;
    let mut out = Vec::with_capacity(data.len());
    let mut prev = iv;
    for chunk in data.as_chunks::<16>().0 {
        let mut blk = [0u8; 16];
        for i in 0..16 {
            blk[i] = chunk[i] ^ prev[i];
        }
        let enc = aes.encrypt_block(blk);
        out.extend_from_slice(&enc);
        prev = enc;
    }
    Ok(out)
}

pub fn aes_cbc_decrypt_nopad(key: &[u8], iv: [u8; 16], data: &[u8]) -> Result<Vec<u8>> {
    if !data.len().is_multiple_of(16) {
        bail!(
            "AES-CBC ciphertext length {} is not a multiple of 16",
            data.len()
        );
    }
    let aes = Aes::new(key)?;
    let mut out = Vec::with_capacity(data.len());
    let mut prev = iv;
    for chunk in data.as_chunks::<16>().0 {
        let dec = aes.decrypt_block(*chunk);
        for i in 0..16 {
            out.push(dec[i] ^ prev[i]);
        }
        prev = *chunk;
    }
    Ok(out)
}

pub fn aes_cbc_decrypt_pkcs7(key: &[u8], iv: [u8; 16], data: &[u8]) -> Result<Vec<u8>> {
    if data.is_empty() {
        return Ok(Vec::new());
    }
    Aes::new(key)?.cbc_decrypt_pkcs7(iv, data)
}

pub fn aes_128_ctr_crypt(key: &[u8], iv: [u8; 16], data: &[u8]) -> Result<Vec<u8>> {
    Ok(Aes::new(key)?.ctr_crypt(iv, data))
}

#[cfg(test)]
fn aes_cbc_encrypt_pkcs7(key: &[u8], iv: [u8; 16], data: &[u8]) -> Result<Vec<u8>> {
    let pad = 16 - (data.len() % 16);
    let mut padded = Vec::with_capacity(data.len() + pad);
    padded.extend_from_slice(data);
    padded.resize(data.len() + pad, pad as u8);
    aes_cbc_encrypt_nopad(key, iv, &padded)
}

// ============================================================================
// PDF Standard Security Handler (ISO 32000-1 / 32000-2, R=2..6)
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PdfCipherKind {
    Identity,
    Rc4,
    Aes128,
    Aes256,
}

#[derive(Debug, Clone)]
pub struct StandardEncryptDict {
    pub v: u32,
    pub r: u32,
    pub key_bits: usize,
    pub p: i32,
    pub o: Vec<u8>,
    pub u: Vec<u8>,
    pub oe: Option<Vec<u8>>,
    pub ue: Option<Vec<u8>>,
    pub id0: Vec<u8>,
    pub stm_cipher: PdfCipherKind,
    pub str_cipher: PdfCipherKind,
    pub encrypt_metadata: bool,
}

pub struct StandardSecurityHandler {
    v: u32,
    file_key: Vec<u8>,
    aes256_cache: Option<Box<Aes>>,
    stm_cipher: PdfCipherKind,
    str_cipher: PdfCipherKind,
    encrypt_metadata: bool,
}

impl fmt::Debug for StandardSecurityHandler {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StandardSecurityHandler")
            .field("v", &self.v)
            .field("file_key", &"<redacted>")
            .field("stm_cipher", &self.stm_cipher)
            .field("str_cipher", &self.str_cipher)
            .field("encrypt_metadata", &self.encrypt_metadata)
            .finish()
    }
}

impl Drop for StandardSecurityHandler {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.file_key);
    }
}

fn pad_password_32(pwd: &[u8]) -> [u8; 32] {
    let mut out = [0u8; 32];
    let n = pwd.len().min(32);
    out[..n].copy_from_slice(&pwd[..n]);
    if n < 32 {
        out[n..].copy_from_slice(&PDF_PADDING[..32 - n]);
    }
    out
}

/// ISO 32000-1 Algorithm 2: compute encryption key for R=2, 3, 4.
fn pdf_algo2_file_key(
    pwd: &[u8],
    o: &[u8],
    p: i32,
    id0: &[u8],
    r: u32,
    key_bytes: usize,
    encrypt_metadata: bool,
) -> Vec<u8> {
    let mut buf = Vec::with_capacity(32 + o.len() + 4 + id0.len() + 4);
    buf.extend_from_slice(&pad_password_32(pwd));
    buf.extend_from_slice(o);
    buf.extend_from_slice(&p.to_le_bytes());
    buf.extend_from_slice(id0);
    if r >= 4 && !encrypt_metadata {
        buf.extend_from_slice(&[0xFF, 0xFF, 0xFF, 0xFF]);
    }
    let mut digest = md5(&buf);
    if r >= 3 {
        for _ in 0..50 {
            digest = md5(&digest[..key_bytes]);
        }
    }
    digest[..key_bytes].to_vec()
}

/// ISO 32000-1 Algorithm 3: recover user password from owner password (R=2, 3, 4).
fn pdf_algo3_recover_user_pwd(owner_pwd: &[u8], o: &[u8], r: u32, key_bytes: usize) -> Vec<u8> {
    let mut digest = md5(&pad_password_32(owner_pwd));
    if r >= 3 {
        for _ in 0..50 {
            digest = md5(&digest);
        }
    }
    let key = &digest[..key_bytes];
    if r == 2 {
        rc4(key, o)
    } else {
        let mut cur = o.to_vec();
        for i in (0u8..=19).rev() {
            let k: Vec<u8> = key.iter().map(|&b| b ^ i).collect();
            cur = rc4(&k, &cur);
        }
        cur
    }
}

/// ISO 32000-1 Algorithms 4 & 5: validate user password against `/U`.
fn pdf_verify_user_key(file_key: &[u8], id0: &[u8], u: &[u8], r: u32) -> bool {
    if r == 2 {
        let expected = rc4(file_key, &PDF_PADDING);
        u.len() >= 32 && u[..32] == expected[..]
    } else {
        let mut buf = Vec::with_capacity(32 + id0.len());
        buf.extend_from_slice(&PDF_PADDING);
        buf.extend_from_slice(id0);
        let h = md5(&buf);
        let mut cur = rc4(file_key, &h);
        for i in 1u8..=19 {
            let k: Vec<u8> = file_key.iter().map(|&b| b ^ i).collect();
            cur = rc4(&k, &cur);
        }
        u.len() >= 16 && u[..16] == cur[..16]
    }
}

/// ISO 32000-2 Algorithm 2.B hardened hash for R=6.
fn pdf_r6_hash(pwd: &[u8], salt: &[u8], udata: &[u8]) -> Result<[u8; 32]> {
    let p_trunc = &pwd[..pwd.len().min(127)];
    let mut init = Vec::with_capacity(p_trunc.len() + salt.len() + udata.len());
    init.extend_from_slice(p_trunc);
    init.extend_from_slice(salt);
    init.extend_from_slice(udata);
    let mut k = sha256(&init).to_vec();

    let mut round = 0usize;
    loop {
        let mut k1 = Vec::with_capacity((p_trunc.len() + k.len() + udata.len()) * 64);
        for _ in 0..64 {
            k1.extend_from_slice(p_trunc);
            k1.extend_from_slice(&k);
            k1.extend_from_slice(udata);
        }
        let iv: [u8; 16] = k[16..32].try_into().unwrap();
        let e = aes_cbc_encrypt_nopad(&k[0..16], iv, &k1)?;
        let mut rem = 0u32;
        for &b in &e[..16] {
            rem = (rem * 256 + b as u32) % 3;
        }
        k = match rem {
            0 => sha256(&e).to_vec(),
            1 => sha384(&e).to_vec(),
            _ => sha512(&e).to_vec(),
        };
        let last = *e.last().unwrap_or(&0) as usize;
        if round >= 63 && last <= round - 31 {
            break;
        }
        round += 1;
        if round > 1024 {
            bail!("PDF R=6 hash loop exceeded safety limit");
        }
    }

    let mut out = [0u8; 32];
    out.copy_from_slice(&k[..32]);
    Ok(out)
}

fn pdf_v5_hash(r: u32, pwd: &[u8], salt: &[u8], udata: &[u8]) -> Result<[u8; 32]> {
    if r == 5 {
        let p_trunc = &pwd[..pwd.len().min(127)];
        let mut buf = Vec::with_capacity(p_trunc.len() + salt.len() + udata.len());
        buf.extend_from_slice(p_trunc);
        buf.extend_from_slice(salt);
        buf.extend_from_slice(udata);
        Ok(sha256(&buf))
    } else {
        pdf_r6_hash(pwd, salt, udata)
    }
}

impl StandardSecurityHandler {
    fn build_v5(dict: &StandardEncryptDict, file_key: Vec<u8>) -> Result<Self> {
        let aes256_cache = if dict.stm_cipher == PdfCipherKind::Aes256
            || dict.str_cipher == PdfCipherKind::Aes256
        {
            Some(Box::new(Aes::new(&file_key)?))
        } else {
            None
        };
        Ok(Self {
            v: dict.v,
            file_key,
            aes256_cache,
            stm_cipher: dict.stm_cipher,
            str_cipher: dict.str_cipher,
            encrypt_metadata: dict.encrypt_metadata,
        })
    }

    pub fn authenticate(dict: &StandardEncryptDict, password: Option<&str>) -> Result<Self> {
        let mut candidates: Vec<Vec<u8>> = vec![Vec::new()];
        if let Some(pwd) = password
            && !pwd.is_empty()
        {
            candidates.push(pwd.as_bytes().to_vec());
            if dict.r <= 4 && !pwd.is_ascii() {
                let gbk_bytes = GBK.encode(pwd).0.into_owned();
                if gbk_bytes != pwd.as_bytes() {
                    candidates.push(gbk_bytes);
                }
            }
        }

        let key_bytes = (dict.key_bits / 8).clamp(5, 32);

        if dict.v == 5 && (dict.r == 5 || dict.r == 6) {
            if dict.u.len() < 48 || dict.o.len() < 48 {
                bail!("Invalid PDF V=5 /U or /O entry length");
            }
            for cand in &candidates {
                // Try user password
                let u_val = pdf_v5_hash(dict.r, cand, &dict.u[32..40], &[])?;
                if u_val == dict.u[..32] {
                    let ue = dict
                        .ue
                        .as_deref()
                        .filter(|b| b.len() >= 32)
                        .ok_or_else(|| {
                            anyhow::anyhow!("PDF V=5 /UE entry is missing or truncated")
                        })?;
                    let kek = pdf_v5_hash(dict.r, cand, &dict.u[40..48], &[])?;
                    let fk = aes_cbc_decrypt_nopad(&kek, [0u8; 16], &ue[..32])?;
                    return Self::build_v5(dict, fk);
                }
                // Try owner password
                let o_val = pdf_v5_hash(dict.r, cand, &dict.o[32..40], &dict.u[..48])?;
                if o_val == dict.o[..32] {
                    let oe = dict
                        .oe
                        .as_deref()
                        .filter(|b| b.len() >= 32)
                        .ok_or_else(|| {
                            anyhow::anyhow!("PDF V=5 /OE entry is missing or truncated")
                        })?;
                    let kek = pdf_v5_hash(dict.r, cand, &dict.o[40..48], &dict.u[..48])?;
                    let fk = aes_cbc_decrypt_nopad(&kek, [0u8; 16], &oe[..32])?;
                    return Self::build_v5(dict, fk);
                }
            }
        } else if matches!(dict.r, 2..=4) {
            let kb = key_bytes.min(16);
            for cand in &candidates {
                // User password
                let fk = pdf_algo2_file_key(
                    cand,
                    &dict.o,
                    dict.p,
                    &dict.id0,
                    dict.r,
                    kb,
                    dict.encrypt_metadata,
                );
                if pdf_verify_user_key(&fk, &dict.id0, &dict.u, dict.r) {
                    return Ok(Self {
                        v: dict.v,
                        file_key: fk,
                        aes256_cache: None,
                        stm_cipher: dict.stm_cipher,
                        str_cipher: dict.str_cipher,
                        encrypt_metadata: dict.encrypt_metadata,
                    });
                }
                // Owner password
                let rec_user = pdf_algo3_recover_user_pwd(cand, &dict.o, dict.r, kb);
                let fk_o = pdf_algo2_file_key(
                    &rec_user,
                    &dict.o,
                    dict.p,
                    &dict.id0,
                    dict.r,
                    kb,
                    dict.encrypt_metadata,
                );
                if pdf_verify_user_key(&fk_o, &dict.id0, &dict.u, dict.r) {
                    return Ok(Self {
                        v: dict.v,
                        file_key: fk_o,
                        aes256_cache: None,
                        stm_cipher: dict.stm_cipher,
                        str_cipher: dict.str_cipher,
                        encrypt_metadata: dict.encrypt_metadata,
                    });
                }
            }
        } else {
            bail!(
                "不支持的 PDF Standard 加密版本（V={}, R={}）",
                dict.v,
                dict.r
            );
        }

        if password.is_none_or(str::is_empty) {
            return Err(crate::PasswordError::Required(
                "该文档受 PDF 标准口令保护（Standard），请通过 -p/--password 或界面口令框提供打开口令"
                    .to_string(),
            )
            .into());
        }
        Err(
            crate::PasswordError::Incorrect("口令错误：无法解锁该 PDF 标准加密文档".to_string())
                .into(),
        )
    }

    fn object_key(&self, obj_num: u32, gen_num: u16, is_aes: bool) -> Vec<u8> {
        if self.v == 5 {
            return self.file_key.clone();
        }
        let mut buf = Vec::with_capacity(self.file_key.len() + 9);
        buf.extend_from_slice(&self.file_key);
        buf.extend_from_slice(&obj_num.to_le_bytes()[..3]);
        buf.extend_from_slice(&gen_num.to_le_bytes()[..2]);
        if is_aes {
            buf.extend_from_slice(b"sAlT");
        }
        let digest = md5(&buf);
        let klen = (self.file_key.len() + 5).min(16);
        digest[..klen].to_vec()
    }

    fn decrypt_payload(
        &self,
        cipher: PdfCipherKind,
        obj_num: u32,
        gen_num: u16,
        data: &[u8],
    ) -> Result<Vec<u8>> {
        if data.is_empty() || cipher == PdfCipherKind::Identity {
            return Ok(data.to_vec());
        }
        match cipher {
            PdfCipherKind::Identity => Ok(data.to_vec()),
            PdfCipherKind::Rc4 => {
                let key = self.object_key(obj_num, gen_num, false);
                Ok(rc4(&key, data))
            }
            PdfCipherKind::Aes128 => {
                if data.len() < 16 {
                    return Ok(data.to_vec());
                }
                let key = self.object_key(obj_num, gen_num, true);
                let iv: [u8; 16] = data[..16].try_into().unwrap();
                aes_cbc_decrypt_pkcs7(&key, iv, &data[16..])
            }
            PdfCipherKind::Aes256 => {
                if data.len() < 16 {
                    return Ok(data.to_vec());
                }
                let iv: [u8; 16] = data[..16].try_into().unwrap();
                if let Some(ref aes) = self.aes256_cache {
                    aes.cbc_decrypt_pkcs7(iv, &data[16..])
                } else {
                    aes_cbc_decrypt_pkcs7(&self.file_key, iv, &data[16..])
                }
            }
        }
    }

    pub fn decrypt_stream(
        &self,
        obj_num: u32,
        gen_num: u16,
        data: &[u8],
        is_metadata: bool,
    ) -> Result<Vec<u8>> {
        if is_metadata && !self.encrypt_metadata {
            return Ok(data.to_vec());
        }
        self.decrypt_payload(self.stm_cipher, obj_num, gen_num, data)
    }

    pub fn decrypt_string(&self, obj_num: u32, gen_num: u16, data: &[u8]) -> Result<Vec<u8>> {
        self.decrypt_payload(self.str_cipher, obj_num, gen_num, data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn to_hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{:02x}", b)).collect()
    }

    #[test]
    fn sha1_kat() {
        assert_eq!(
            to_hex(&sha1(b"")),
            "da39a3ee5e6b4b0d3255bfef95601890afd80709"
        );
        assert_eq!(
            to_hex(&sha1(b"abc")),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
        assert_eq!(
            to_hex(&sha1(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )),
            "84983e441c3bd26ebaae4aa1f95129e5e54670f1"
        );
    }

    #[test]
    fn base64_decode_roundtrip_and_errors() {
        for sample in [
            b"".as_slice(),
            b"f",
            b"fo",
            b"foo",
            b"foob",
            b"fooba",
            b"foobar",
            b"\x00\xff\x80\x7f\x01\x02",
        ] {
            let enc = base64_encode(sample);
            let dec = base64_decode(&enc).unwrap();
            assert_eq!(dec, sample);
        }
        assert_eq!(base64_decode("Zm9v\r\n  YmFy\t").unwrap(), b"foobar");
        assert!(base64_decode("abc").is_err());
        assert!(base64_decode("ab!d").is_err());
        assert!(base64_decode("AA=A").is_err());
        assert!(base64_decode("AA==AAAA").is_err());
    }

    #[test]
    fn aes_128_ctr_nist_kat_and_partial_block() {
        // NIST SP 800-38A F.5.1 CTR-AES128.Encrypt
        let key = [
            0x2b, 0x7e, 0x15, 0x16, 0x28, 0xae, 0xd2, 0xa6, 0xab, 0xf7, 0x15, 0x88, 0x09, 0xcf,
            0x4f, 0x3c,
        ];
        let iv = [
            0xf0, 0xf1, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8, 0xf9, 0xfa, 0xfb, 0xfc, 0xfd,
            0xfe, 0xff,
        ];
        let pt: [u8; 64] = [
            0x6b, 0xc1, 0xbe, 0xe2, 0x2e, 0x40, 0x9f, 0x96, 0xe9, 0x3d, 0x7e, 0x11, 0x73, 0x93,
            0x17, 0x2a, 0xae, 0x2d, 0x8a, 0x57, 0x1e, 0x03, 0xac, 0x9c, 0x9e, 0xb7, 0x6f, 0xac,
            0x45, 0xaf, 0x8e, 0x51, 0x30, 0xc8, 0x1c, 0x46, 0xa3, 0x5c, 0xe4, 0x11, 0xe5, 0xfb,
            0xc1, 0x19, 0x1a, 0x0a, 0x52, 0xef, 0xf6, 0x9f, 0x24, 0x45, 0xdf, 0x4f, 0x9b, 0x17,
            0xad, 0x2b, 0x41, 0x7b, 0xe6, 0x6c, 0x37, 0x10,
        ];
        let expected: [u8; 64] = [
            0x87, 0x4d, 0x61, 0x91, 0xb6, 0x20, 0xe3, 0x26, 0x1b, 0xef, 0x68, 0x64, 0x99, 0x0d,
            0xb6, 0xce, 0x98, 0x06, 0xf6, 0x6b, 0x79, 0x70, 0xfd, 0xff, 0x86, 0x17, 0x18, 0x7b,
            0xb9, 0xff, 0xfd, 0xff, 0x5a, 0xe4, 0xdf, 0x3e, 0xdb, 0xd5, 0xd3, 0x5e, 0x5b, 0x4f,
            0x09, 0x02, 0x0d, 0xb0, 0x3e, 0xab, 0x1e, 0x03, 0x1d, 0xda, 0x2f, 0xbe, 0x03, 0xd1,
            0x79, 0x21, 0x70, 0xa0, 0xf3, 0x00, 0x9c, 0xee,
        ];
        let ct = aes_128_ctr_crypt(&key, iv, &pt).unwrap();
        assert_eq!(ct, expected);
        assert_eq!(aes_128_ctr_crypt(&key, iv, &ct).unwrap(), pt);

        // Partial block
        let ct_part = aes_128_ctr_crypt(&key, iv, &pt[..23]).unwrap();
        assert_eq!(ct_part, &expected[..23]);
        assert_eq!(aes_128_ctr_crypt(&key, iv, &ct_part).unwrap(), &pt[..23]);

        // Counter wraparound from all-0xFF to 0x00
        let wrap_iv = [0xffu8; 16];
        let wrap_pt = [0x42u8; 32];
        let wrap_ct = aes_128_ctr_crypt(&key, wrap_iv, &wrap_pt).unwrap();
        assert_eq!(aes_128_ctr_crypt(&key, wrap_iv, &wrap_ct).unwrap(), wrap_pt);
        let aes = Aes::new(&key).unwrap();
        let ks1 = aes.encrypt_block([0u8; 16]);
        for i in 0..16 {
            assert_eq!(wrap_ct[16 + i], wrap_pt[16 + i] ^ ks1[i]);
        }
    }

    #[test]
    fn md5_and_security_ceb_kat() {
        assert_eq!(to_hex(&md5(b"")), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(to_hex(&md5(b"abc")), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(
            to_hex(&md5(b"message digest")),
            "f96b697d7cb7938d525a2f31aaf161d0"
        );
        assert_eq!(
            security_ceb_password_hash(b"123456"),
            "4QrcOUm6Wau+VuBX8g+IPg=="
        );
    }

    #[test]
    fn sha2_fips_180_4_kat() {
        assert_eq!(
            to_hex(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            to_hex(&sha384(b"abc")),
            "cb00753f45a35e8bb5a03d699ac65007272c32ab0eded1631a8b605a43ff5bed8086072ba1e7cc2358baeca134c825a7"
        );
        assert_eq!(
            to_hex(&sha512(b"abc")),
            "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f"
        );
    }

    #[test]
    fn aes_fips_197_kat() {
        // FIPS 197 Appendix C.1 (AES-128)
        let key128 = [
            0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d,
            0x0e, 0x0f,
        ];
        let pt = [
            0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd,
            0xee, 0xff,
        ];
        let aes128 = Aes::new(&key128).unwrap();
        let ct128 = aes128.encrypt_block(pt);
        assert_eq!(to_hex(&ct128), "69c4e0d86a7b0430d8cdb78070b4c55a");
        assert_eq!(aes128.decrypt_block(ct128), pt);

        // FIPS 197 Appendix C.3 (AES-256)
        let key256: [u8; 32] = (0u8..32).collect::<Vec<_>>().try_into().unwrap();
        let aes256 = Aes::new(&key256).unwrap();
        let ct256 = aes256.encrypt_block(pt);
        assert_eq!(to_hex(&ct256), "8ea2b7ca516745bfeafc49904b496089");
        assert_eq!(aes256.decrypt_block(ct256), pt);
    }

    fn make_r3_dict(
        user_pwd: &[u8],
        owner_pwd: &[u8],
        id0: &[u8],
        cipher: PdfCipherKind,
        r: u32,
    ) -> (StandardEncryptDict, Vec<u8>) {
        let p: i32 = -3904;
        // Algorithm 3 forward (owner -> O)
        let mut od = md5(&pad_password_32(owner_pwd));
        for _ in 0..50 {
            od = md5(&od);
        }
        let mut o = rc4(&od[..16], &pad_password_32(user_pwd));
        for i in 1u8..=19 {
            let k: Vec<u8> = od[..16].iter().map(|&b| b ^ i).collect();
            o = rc4(&k, &o);
        }
        let fk = pdf_algo2_file_key(user_pwd, &o, p, id0, r, 16, true);
        let mut buf = Vec::from(PDF_PADDING);
        buf.extend_from_slice(id0);
        let mut u = rc4(&fk, &md5(&buf));
        for i in 1u8..=19 {
            let k: Vec<u8> = fk.iter().map(|&b| b ^ i).collect();
            u = rc4(&k, &u);
        }
        u.resize(32, 0);
        let v = if r == 4 { 4 } else { 2 };
        (
            StandardEncryptDict {
                v,
                r,
                key_bits: 128,
                p,
                o,
                u,
                oe: None,
                ue: None,
                id0: id0.to_vec(),
                stm_cipher: cipher,
                str_cipher: cipher,
                encrypt_metadata: true,
            },
            fk,
        )
    }

    #[test]
    fn standard_r3_rc4_and_r4_aes128_roundtrip() {
        let id0 = b"0123456789abcdef";
        for (r, cipher) in [(3, PdfCipherKind::Rc4), (4, PdfCipherKind::Aes128)] {
            let (dict, fk) = make_r3_dict(b"user-secret", b"owner-secret", id0, cipher, r);
            assert!(StandardSecurityHandler::authenticate(&dict, None).is_err());
            assert!(StandardSecurityHandler::authenticate(&dict, Some("wrong")).is_err());

            let h_user = StandardSecurityHandler::authenticate(&dict, Some("user-secret")).unwrap();
            let h_owner =
                StandardSecurityHandler::authenticate(&dict, Some("owner-secret")).unwrap();
            assert_eq!(h_user.file_key, fk);
            assert_eq!(h_owner.file_key, fk);

            let plain = b"Hello encrypted PDF stream payload!";
            let ct = if cipher == PdfCipherKind::Rc4 {
                let obj_k = h_user.object_key(4, 0, false);
                rc4(&obj_k, plain)
            } else {
                let obj_k = h_user.object_key(4, 0, true);
                let iv = [0x42u8; 16];
                let mut v = Vec::from(iv);
                v.extend_from_slice(&aes_cbc_encrypt_pkcs7(&obj_k, iv, plain).unwrap());
                v
            };
            assert_eq!(h_user.decrypt_stream(4, 0, &ct, false).unwrap(), plain);
            assert_eq!(h_owner.decrypt_stream(4, 0, &ct, false).unwrap(), plain);
        }
    }

    #[test]
    fn standard_v5_r5_and_r6_aes256_roundtrip() {
        for r in [5u32, 6u32] {
            let fk: [u8; 32] = (0x10u8..0x30).collect::<Vec<_>>().try_into().unwrap();
            let u_val_salt = [1u8; 8];
            let u_key_salt = [2u8; 8];
            let o_val_salt = [3u8; 8];
            let o_key_salt = [4u8; 8];

            let user_pwd = b"open-sesame";
            let owner_pwd = b"master-key";

            let mut u = Vec::with_capacity(48);
            u.extend_from_slice(&pdf_v5_hash(r, user_pwd, &u_val_salt, &[]).unwrap());
            u.extend_from_slice(&u_val_salt);
            u.extend_from_slice(&u_key_salt);

            let u_kek = pdf_v5_hash(r, user_pwd, &u_key_salt, &[]).unwrap();
            let ue = aes_cbc_encrypt_nopad(&u_kek, [0u8; 16], &fk).unwrap();

            let mut o = Vec::with_capacity(48);
            o.extend_from_slice(&pdf_v5_hash(r, owner_pwd, &o_val_salt, &u).unwrap());
            o.extend_from_slice(&o_val_salt);
            o.extend_from_slice(&o_key_salt);

            let o_kek = pdf_v5_hash(r, owner_pwd, &o_key_salt, &u).unwrap();
            let oe = aes_cbc_encrypt_nopad(&o_kek, [0u8; 16], &fk).unwrap();

            let dict = StandardEncryptDict {
                v: 5,
                r,
                key_bits: 256,
                p: -4,
                o,
                u,
                oe: Some(oe),
                ue: Some(ue),
                id0: Vec::new(),
                stm_cipher: PdfCipherKind::Aes256,
                str_cipher: PdfCipherKind::Aes256,
                encrypt_metadata: true,
            };

            assert!(StandardSecurityHandler::authenticate(&dict, None).is_err());
            assert!(StandardSecurityHandler::authenticate(&dict, Some("bad")).is_err());

            let hu = StandardSecurityHandler::authenticate(&dict, Some("open-sesame")).unwrap();
            let ho = StandardSecurityHandler::authenticate(&dict, Some("master-key")).unwrap();
            assert_eq!(hu.file_key, fk);
            assert_eq!(ho.file_key, fk);

            let plain = b"AES-256 encrypted PDF content stream!";
            let iv = [0x99u8; 16];
            let mut ct = Vec::from(iv);
            ct.extend_from_slice(&aes_cbc_encrypt_pkcs7(&fk, iv, plain).unwrap());
            assert_eq!(hu.decrypt_stream(7, 0, &ct, false).unwrap(), plain);
            assert_eq!(ho.decrypt_stream(7, 0, &ct, false).unwrap(), plain);
        }
    }
}
