use anyhow::{Result, bail};
use des::TdesEde3;
use des::cipher::{BlockDecrypt, BlockEncrypt, KeyInit, generic_array::GenericArray};
use idea::Idea;
use num_bigint::BigUint;
use std::fmt;
use std::sync::atomic::{Ordering, compiler_fence};

/// Public-document 512-bit RSA modulus (little-endian, 64 bytes) from CEBWrapper.dll (sub_1012D800).
/// Used exclusively for non-DRM CEB files that store their wrapped key in Section 4 with Section 5 bit 31 set.
const PUBLIC_CEB_RSA_N: [u8; 64] = [
    0x91, 0x43, 0x7c, 0xd8, 0x3d, 0x07, 0x22, 0xce, 0x41, 0x0b, 0xd9, 0x6c, 0xa8, 0x0c, 0xff, 0x34,
    0x89, 0x5a, 0x31, 0x5e, 0x25, 0x12, 0x8b, 0xc3, 0x25, 0x29, 0xd5, 0xf6, 0x14, 0xe4, 0x50, 0x97,
    0xe1, 0x2e, 0x45, 0x0c, 0x68, 0xda, 0xf1, 0xad, 0x8d, 0x8e, 0x74, 0x0a, 0xb7, 0x08, 0x56, 0x4f,
    0x4f, 0x31, 0x7b, 0x80, 0x12, 0xc4, 0x48, 0x56, 0xde, 0x56, 0x7d, 0x58, 0x52, 0x24, 0x97, 0xdb,
];

/// Public-document 512-bit RSA exponent (little-endian, 64 bytes) from CEBWrapper.dll (sub_1012D800).
const PUBLIC_CEB_RSA_D: [u8; 64] = [
    0xf3, 0x84, 0xff, 0x17, 0xa8, 0x16, 0x5a, 0x0e, 0xce, 0xb0, 0xa5, 0x26, 0xf5, 0x44, 0x12, 0xa9,
    0x9a, 0x88, 0xec, 0x69, 0x68, 0xb5, 0xe1, 0x4f, 0xaf, 0x7a, 0x08, 0xbe, 0xe9, 0x2f, 0xfd, 0xe3,
    0x5b, 0x18, 0xc5, 0x46, 0x97, 0xd8, 0x6e, 0xcc, 0x63, 0x97, 0x00, 0xe6, 0x42, 0xbc, 0x91, 0x75,
    0x7e, 0x52, 0x2d, 0xc5, 0xef, 0x4c, 0x95, 0xcc, 0xd7, 0x46, 0xd2, 0xd2, 0x59, 0xdb, 0x00, 0xc5,
];

const MAX_RSA_SECTION4_LEN: usize = 1024;

#[inline]
pub(crate) fn zeroize_bytes(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        // SAFETY: `b` is a valid, uniquely borrowed mutable byte.
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    compiler_fence(Ordering::SeqCst);
}

#[inline]
fn zeroize_u32s(buf: &mut [u32]) {
    for w in buf.iter_mut() {
        // SAFETY: `w` is a valid, uniquely borrowed mutable u32.
        unsafe { std::ptr::write_volatile(w, 0) };
    }
    compiler_fence(Ordering::SeqCst);
}

/// Decode CEB Section 1 using Section 3 key.
/// Matches CEBWrapper.dll sub_10003920 / sub_10001480 / sub_100013B0:
/// - Key bytes are OR'd with 0xAA before RC4 KSA.
/// - Processed in independent 64 KiB (0x10000) chunks with reset S-box.
/// - Uses Founder's exact PRGA variant (`v9 = s[v10]` instead of `v10`).
pub fn decode_section1(section1: &[u8], section3: &[u8]) -> Result<Vec<u8>> {
    if section3.is_empty() {
        bail!("Section 3 outer key is empty");
    }

    let key: Vec<u8> = section3.iter().map(|&b| b | 0xAA).collect();
    let mut base_s = [0u8; 256];
    for (i, slot) in base_s.iter_mut().enumerate() {
        *slot = i as u8;
    }
    let mut j: u8 = 0;
    for i in 0..256usize {
        j = j.wrapping_add(key[i % key.len()]).wrapping_add(base_s[i]);
        base_s.swap(i, j as usize);
    }

    let mut out = vec![0u8; section1.len()];
    for (src_chunk, dst_chunk) in section1.chunks(0x10000).zip(out.chunks_mut(0x10000)) {
        let mut s = base_s;
        let mut x: u8 = 0;
        let mut y: u8 = 0;
        for (&b, dst) in src_chunk.iter().zip(dst_chunk.iter_mut()) {
            x = x.wrapping_add(1);
            let v10 = s[x as usize];
            y = y.wrapping_add(v10);
            s[x as usize] = s[y as usize];
            let v9 = s[v10 as usize]; // Founder RC4 variant
            s[y as usize] = v9;
            let k = s[s[x as usize].wrapping_add(v9) as usize];
            *dst = b ^ k;
        }
    }
    Ok(out)
}

/// Unwrap Section 4 content key using Section 5 algorithm indicator.
/// Matches CEBWrapper.dll sub_10002F90 + sub_1012D800 + sub_10123310.
pub fn unwrap_content_key(section4: &[u8], section5: &[u8]) -> Result<(u32, Vec<u8>)> {
    if section5.len() != 4 {
        bail!(
            "Invalid Section 5 length: expected 4 bytes, got {}",
            section5.len()
        );
    }
    let raw_alg = i32::from_le_bytes(section5.try_into().unwrap());
    if raw_alg >= 0 {
        if section4.len() > 32 {
            bail!("Raw Section 4 key exceeds 32 bytes ({})", section4.len());
        }
        return Ok((raw_alg as u32, section4.to_vec()));
    }

    if section4.len() < 64 || section4.len() > MAX_RSA_SECTION4_LEN {
        bail!(
            "Invalid RSA-wrapped Section 4 length ({} bytes, expected 64..={})",
            section4.len(),
            MAX_RSA_SECTION4_LEN
        );
    }

    let alg_id = (raw_alg as u32) & 0x7FFF_FFFF;
    let n = BigUint::from_bytes_le(&PUBLIC_CEB_RSA_N);
    let d = BigUint::from_bytes_le(&PUBLIC_CEB_RSA_D);

    let block_size = 64usize;
    let out_block = block_size - 1; // 63 bytes per RSA block
    let mut unwrapped = Vec::with_capacity(section4.len());
    for chunk in section4.chunks(block_size) {
        let c = BigUint::from_bytes_le(chunk);
        let m = c.modpow(&d, &n);
        let mut mb = m.to_bytes_le();
        mb.resize(out_block, 0);
        unwrapped.extend_from_slice(&mb);
    }

    if unwrapped.len() < 4 {
        bail!("Unwrapped Section 4 payload too short");
    }
    let key_len = u32::from_le_bytes(unwrapped[0..4].try_into().unwrap()) as usize;
    if key_len == 0 || key_len >= 32 || 4 + key_len > unwrapped.len() {
        zeroize_bytes(&mut unwrapped);
        bail!(
            "Invalid unwrapped key length {} (payload {} bytes)",
            key_len,
            unwrapped.len()
        );
    }
    let key = unwrapped[4..4 + key_len].to_vec();
    zeroize_bytes(&mut unwrapped);
    Ok((alg_id, key))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamAlgorithm {
    TdesOfb,
    TdesCfb,
    TdesCbcCts,
    IdeaOfb,
    IdeaCfb,
    IdeaCbcCts,
    Rc5Ofb,
    Rc5Cfb,
    Rc5CbcCts,
}

impl StreamAlgorithm {
    pub fn from_id(id: u32) -> Result<Self> {
        match id {
            1 => Ok(Self::TdesOfb),
            2 => Ok(Self::TdesCfb),
            3 => Ok(Self::TdesCbcCts),
            4 => Ok(Self::IdeaOfb),
            5 => Ok(Self::IdeaCfb),
            6 => Ok(Self::IdeaCbcCts),
            7 => Ok(Self::Rc5Ofb),
            8 => Ok(Self::Rc5Cfb),
            9 => Ok(Self::Rc5CbcCts),
            other => bail!("Unsupported CEB stream cipher algorithm id {}", other),
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Self::TdesOfb => "3DES-OFB",
            Self::TdesCfb => "3DES-CFB",
            Self::TdesCbcCts => "3DES-CBC-CTS",
            Self::IdeaOfb => "IDEA-OFB",
            Self::IdeaCfb => "IDEA-CFB",
            Self::IdeaCbcCts => "IDEA-CBC-CTS",
            Self::Rc5Ofb => "RC5-32/12-OFB",
            Self::Rc5Cfb => "RC5-32/12-CFB",
            Self::Rc5CbcCts => "RC5-32/12-CBC-CTS",
        }
    }
}

enum InnerCipher {
    Tdes(Box<TdesEde3>),
    Idea(Box<Idea>),
    Rc5(Rc5),
}

pub struct ContentCipher {
    pub alg: StreamAlgorithm,
    iv: [u8; 8],
    cipher: InnerCipher,
}

impl fmt::Debug for ContentCipher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ContentCipher")
            .field("alg", &self.alg)
            .field("iv", &"<redacted>")
            .finish()
    }
}

impl Drop for ContentCipher {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.iv);
    }
}

impl ContentCipher {
    pub fn new(alg_id: u32, mut key: Vec<u8>) -> Result<Self> {
        let alg = StreamAlgorithm::from_id(alg_id)?;
        if key.len() < 16 {
            zeroize_bytes(&mut key);
            bail!(
                "Content cipher key too short ({} bytes, expected >= 16)",
                key.len()
            );
        }
        let iv: [u8; 8] = key[0..8].try_into().unwrap();
        let cipher = match alg {
            StreamAlgorithm::TdesOfb | StreamAlgorithm::TdesCfb | StreamAlgorithm::TdesCbcCts => {
                InnerCipher::Tdes(Box::new(make_tdes(&key)))
            }
            StreamAlgorithm::IdeaOfb | StreamAlgorithm::IdeaCfb | StreamAlgorithm::IdeaCbcCts => {
                InnerCipher::Idea(Box::new(make_idea(&key)))
            }
            StreamAlgorithm::Rc5Ofb | StreamAlgorithm::Rc5Cfb | StreamAlgorithm::Rc5CbcCts => {
                InnerCipher::Rc5(Rc5::new(&key))
            }
        };
        zeroize_bytes(&mut key);
        Ok(Self { alg, iv, cipher })
    }

    /// Decrypt an entire PDF stream in independent 256-byte chunks
    /// (matching DFEParserKernel.dll sub_102338E0 / sub_10233AD0).
    pub fn decrypt_pdf_stream(&self, data: &[u8]) -> Vec<u8> {
        let mut out = vec![0u8; data.len()];
        for (src, dst) in data.chunks(256).zip(out.chunks_mut(256)) {
            self.decrypt_chunk_into(src, dst);
        }
        out
    }

    fn decrypt_chunk_into(&self, chunk: &[u8], dst: &mut [u8]) {
        match (self.alg, &self.cipher) {
            (StreamAlgorithm::TdesOfb, InnerCipher::Tdes(c)) => {
                ofb_decrypt_into(chunk, dst, self.iv, |b| tdes_enc(c, b));
            }
            (StreamAlgorithm::TdesCfb, InnerCipher::Tdes(c)) => {
                cfb_decrypt_into(chunk, dst, self.iv, |b| tdes_enc(c, b));
            }
            (StreamAlgorithm::TdesCbcCts, InnerCipher::Tdes(c)) => {
                if chunk.len() <= 8 {
                    dst.copy_from_slice(chunk);
                } else {
                    cbc_cts_decrypt_into(chunk, dst, self.iv, |b| tdes_dec(c, b));
                }
            }
            (StreamAlgorithm::IdeaOfb, InnerCipher::Idea(c)) => {
                ofb_decrypt_into(chunk, dst, self.iv, |b| idea_enc(c, b));
            }
            (StreamAlgorithm::IdeaCfb, InnerCipher::Idea(c)) => {
                cfb_decrypt_into(chunk, dst, self.iv, |b| idea_enc(c, b));
            }
            (StreamAlgorithm::IdeaCbcCts, InnerCipher::Idea(c)) => {
                if chunk.len() <= 8 {
                    dst.copy_from_slice(chunk);
                } else {
                    cbc_cts_decrypt_into(chunk, dst, self.iv, |b| idea_dec(c, b));
                }
            }
            (StreamAlgorithm::Rc5Ofb, InnerCipher::Rc5(c)) => {
                ofb_decrypt_into(chunk, dst, self.iv, |b| c.encrypt_block(b));
            }
            (StreamAlgorithm::Rc5Cfb, InnerCipher::Rc5(c)) => {
                cfb_decrypt_into(chunk, dst, self.iv, |b| c.encrypt_block(b));
            }
            (StreamAlgorithm::Rc5CbcCts, InnerCipher::Rc5(c)) => {
                if chunk.len() <= 8 {
                    dst.copy_from_slice(chunk);
                } else {
                    cbc_cts_decrypt_into(chunk, dst, self.iv, |b| c.decrypt_block(b));
                }
            }
            _ => unreachable!("ContentCipher alg/cipher invariant violated"),
        }
    }
}

fn make_tdes(key: &[u8]) -> TdesEde3 {
    let mut k = [0u8; 24];
    let n = key.len().min(24);
    k[..n].copy_from_slice(&key[..n]);
    let cipher = TdesEde3::new(GenericArray::from_slice(&k));
    zeroize_bytes(&mut k);
    cipher
}

#[inline]
fn tdes_enc(c: &TdesEde3, block: [u8; 8]) -> [u8; 8] {
    let mut arr = GenericArray::clone_from_slice(&block);
    c.encrypt_block(&mut arr);
    arr.into()
}

#[inline]
fn tdes_dec(c: &TdesEde3, block: [u8; 8]) -> [u8; 8] {
    let mut arr = GenericArray::clone_from_slice(&block);
    c.decrypt_block(&mut arr);
    arr.into()
}

fn make_idea(key: &[u8]) -> Idea {
    let mut k = [0u8; 16];
    let n = key.len().min(16);
    k[..n].copy_from_slice(&key[..n]);
    let cipher = Idea::new(GenericArray::from_slice(&k));
    zeroize_bytes(&mut k);
    cipher
}

#[inline]
fn idea_enc(c: &Idea, block: [u8; 8]) -> [u8; 8] {
    let mut arr = GenericArray::clone_from_slice(&block);
    c.encrypt_block(&mut arr);
    arr.into()
}

#[inline]
fn idea_dec(c: &Idea, block: [u8; 8]) -> [u8; 8] {
    let mut arr = GenericArray::clone_from_slice(&block);
    c.decrypt_block(&mut arr);
    arr.into()
}

/// Standard 64-bit OFB (matches Crypto++ OFB in CEBWrapper.dll sub_10123920).
fn ofb_decrypt_into<F>(data: &[u8], out: &mut [u8], iv: [u8; 8], enc: F)
where
    F: Fn([u8; 8]) -> [u8; 8],
{
    let mut state = iv;
    for (src, dst) in data.chunks(8).zip(out.chunks_mut(8)) {
        state = enc(state);
        for i in 0..src.len() {
            dst[i] = src[i] ^ state[i];
        }
    }
}

/// Standard 64-bit CFB decryption (matches Crypto++ CFBDecryption in CEBWrapper.dll sub_10123870).
fn cfb_decrypt_into<F>(data: &[u8], out: &mut [u8], iv: [u8; 8], enc: F)
where
    F: Fn([u8; 8]) -> [u8; 8],
{
    let mut feedback = iv;
    for (src, dst) in data.chunks(8).zip(out.chunks_mut(8)) {
        let ks = enc(feedback);
        for i in 0..src.len() {
            dst[i] = src[i] ^ ks[i];
            feedback[i] = src[i];
        }
    }
}

/// Crypto++ CBC-CTS decryption (matches CEBWrapper.dll sub_1012B560 + sub_1012B4D0).
fn cbc_cts_decrypt_into<F>(data: &[u8], out: &mut [u8], iv: [u8; 8], dec: F)
where
    F: Fn([u8; 8]) -> [u8; 8],
{
    if data.len() < 8 {
        out[..data.len()].copy_from_slice(data);
        return;
    }
    let mut prev = iv;
    let mut pos = 0usize;
    while data.len() - pos > 16 {
        let c: [u8; 8] = data[pos..pos + 8].try_into().unwrap();
        let d = dec(c);
        for i in 0..8 {
            out[pos + i] = d[i] ^ prev[i];
        }
        prev = c;
        pos += 8;
    }

    let rem = data.len() - pos;
    if rem == 8 {
        let c: [u8; 8] = data[pos..pos + 8].try_into().unwrap();
        let d = dec(c);
        for i in 0..8 {
            out[pos + i] = d[i] ^ prev[i];
        }
        return;
    }

    // Final two blocks: Cn-1 (8 bytes) and Cn (tail_len = 1..=8 bytes)
    let tail_len = rem - 8;
    let cn_1: [u8; 8] = data[pos..pos + 8].try_into().unwrap();
    let cn = &data[pos + 8..];

    let dn = dec(cn_1);
    for i in 0..tail_len {
        out[pos + 8 + i] = dn[i] ^ cn[i];
    }
    let mut c_star = [0u8; 8];
    c_star[..tail_len].copy_from_slice(cn);
    c_star[tail_len..].copy_from_slice(&dn[tail_len..]);

    let p_n1 = dec(c_star);
    for i in 0..8 {
        out[pos + i] = p_n1[i] ^ prev[i];
    }
}

/// RC5-32/12/16 matching CEBWrapper.dll sub_101266B0.
struct Rc5 {
    s: [u32; 26], // 2 * 12 + 2
}

impl Drop for Rc5 {
    fn drop(&mut self) {
        zeroize_u32s(&mut self.s);
    }
}

impl Rc5 {
    fn new(key: &[u8]) -> Self {
        let mut kbytes = [0u8; 16];
        let n = key.len().min(16);
        kbytes[..n].copy_from_slice(&key[..n]);

        let mut l = [0u32; 4];
        for i in 0..4 {
            l[i] = u32::from_le_bytes(kbytes[i * 4..i * 4 + 4].try_into().unwrap());
        }
        zeroize_bytes(&mut kbytes);

        let mut s = [0u32; 26];
        s[0] = 0xB7E1_5163;
        for i in 1..26 {
            s[i] = s[i - 1].wrapping_add(0x9E37_79B9);
        }

        let mut a = 0u32;
        let mut b = 0u32;
        let mut i = 0usize;
        let mut j = 0usize;
        for _ in 0..(3 * 26) {
            a = s[i].wrapping_add(a).wrapping_add(b).rotate_left(3);
            s[i] = a;
            b = l[j]
                .wrapping_add(a)
                .wrapping_add(b)
                .rotate_left(a.wrapping_add(b) & 31);
            l[j] = b;
            i = (i + 1) % 26;
            j = (j + 1) % 4;
        }
        zeroize_u32s(&mut l);
        Self { s }
    }

    fn encrypt_block(&self, block: [u8; 8]) -> [u8; 8] {
        let mut a = u32::from_le_bytes(block[0..4].try_into().unwrap()).wrapping_add(self.s[0]);
        let mut b = u32::from_le_bytes(block[4..8].try_into().unwrap()).wrapping_add(self.s[1]);
        for i in 1..=12 {
            a = (a ^ b).rotate_left(b & 31).wrapping_add(self.s[2 * i]);
            b = (b ^ a).rotate_left(a & 31).wrapping_add(self.s[2 * i + 1]);
        }
        let mut out = [0u8; 8];
        out[0..4].copy_from_slice(&a.to_le_bytes());
        out[4..8].copy_from_slice(&b.to_le_bytes());
        out
    }

    fn decrypt_block(&self, block: [u8; 8]) -> [u8; 8] {
        let mut a = u32::from_le_bytes(block[0..4].try_into().unwrap());
        let mut b = u32::from_le_bytes(block[4..8].try_into().unwrap());
        for i in (1..=12).rev() {
            b = b.wrapping_sub(self.s[2 * i + 1]).rotate_right(a & 31) ^ a;
            a = a.wrapping_sub(self.s[2 * i]).rotate_right(b & 31) ^ b;
        }
        b = b.wrapping_sub(self.s[1]);
        a = a.wrapping_sub(self.s[0]);
        let mut out = [0u8; 8];
        out[0..4].copy_from_slice(&a.to_le_bytes());
        out[4..8].copy_from_slice(&b.to_le_bytes());
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rc5_roundtrip() {
        let rc5 = Rc5::new(b"0123456789abcdef");
        let pt = *b"Founder!";
        let ct = rc5.encrypt_block(pt);
        assert_ne!(ct, pt);
        assert_eq!(rc5.decrypt_block(ct), pt);
    }

    #[test]
    fn cbc_cts_roundtrip() {
        let rc5 = Rc5::new(b"0123456789abcdef");
        let iv = *b"12345678";
        let pt = b"Hello world, CBC-CTS test!"; // 26 bytes (non-multiple of 8)
        let mut prev = iv;
        let mut c0 = [0u8; 8];
        for i in 0..8 {
            c0[i] = pt[i] ^ prev[i];
        }
        c0 = rc5.encrypt_block(c0);
        prev = c0;

        let mut c1 = [0u8; 8];
        for i in 0..8 {
            c1[i] = pt[8 + i] ^ prev[i];
        }
        c1 = rc5.encrypt_block(c1);
        prev = c1;

        let mut e2 = [0u8; 8];
        for i in 0..8 {
            e2[i] = pt[16 + i] ^ prev[i];
        }
        let d2 = rc5.encrypt_block(e2);
        let mut last_in = [0u8; 8];
        last_in[0] = pt[24] ^ d2[0];
        last_in[1] = pt[25] ^ d2[1];
        last_in[2..8].copy_from_slice(&d2[2..8]);
        let cn_1 = rc5.encrypt_block(last_in);
        let mut ct = Vec::new();
        ct.extend_from_slice(&c0);
        ct.extend_from_slice(&c1);
        ct.extend_from_slice(&cn_1);
        ct.extend_from_slice(&d2[..2]);

        let mut dec = vec![0u8; ct.len()];
        cbc_cts_decrypt_into(&ct, &mut dec, iv, |b| rc5.decrypt_block(b));
        assert_eq!(dec, pt);

        // Short input (< 8 bytes) must not panic
        let mut short_out = vec![0u8; 5];
        cbc_cts_decrypt_into(b"12345", &mut short_out, iv, |b| rc5.decrypt_block(b));
        assert_eq!(&short_out, b"12345");
    }

    #[test]
    fn unwrap_content_key_rejects_oversized_section4() {
        let big = vec![0u8; MAX_RSA_SECTION4_LEN + 64];
        assert!(unwrap_content_key(&big, &(-1i32).to_le_bytes()).is_err());
        assert!(unwrap_content_key(&[0u8; 16], &(-1i32).to_le_bytes()).is_err());
    }

    #[test]
    fn content_cipher_multi_chunk_and_debug_redacted() {
        let cipher = ContentCipher::new(7, b"0123456789abcdef".to_vec()).unwrap();
        let dbg = format!("{cipher:?}");
        assert!(dbg.contains("<redacted>"));
        assert!(!dbg.contains("01234567"));

        let data: Vec<u8> = (0..600).map(|i| (i * 37) as u8).collect();
        let dec = cipher.decrypt_pdf_stream(&data);
        // OFB is symmetric: decrypting twice restores original bytes.
        let restored = cipher.decrypt_pdf_stream(&dec);
        assert_eq!(restored, data);
    }
}
