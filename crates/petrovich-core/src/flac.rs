//! Кодирование моно PCM16 в стандартный поток FLAC без внешних зависимостей.
//!
//! Используется для опционального сжатия речи перед отправкой в STT (экономит
//! в 2–3.5 раза трафик на медленном канале/прокси без потерь качества).
//! Поддерживаются фреймы FIXED (порядки 0..=4) с кодом Райса и VERBATIM.

/// Кодирует моно PCM16 с указанной частотой дискретизации в валидный FLAC.
pub fn encode_mono(sample_rate: u32, samples: &[i16]) -> Vec<u8> {
    const BLOCK_SIZE: usize = 4096;
    let total_samples = samples.len() as u64;
    let min_block = if samples.is_empty() {
        16u16
    } else {
        samples.len().clamp(16, BLOCK_SIZE) as u16
    };
    let max_block = if samples.is_empty() {
        16u16
    } else {
        samples.len().clamp(16, BLOCK_SIZE) as u16
    };

    let mut out = Vec::with_capacity(42 + samples.len());
    out.extend_from_slice(b"fLaC");

    // Metadata block: last=1, type=0 (STREAMINFO), length=34.
    out.push(0x80);
    out.push(0x00);
    out.push(0x00);
    out.push(34);

    // STREAMINFO (34 bytes).
    out.extend_from_slice(&min_block.to_be_bytes());
    out.extend_from_slice(&max_block.to_be_bytes());
    // min_frame_size (24 bit) = 0, max_frame_size (24 bit) = 0 (unknown).
    out.extend_from_slice(&[0u8; 6]);

    // 20 bits sample_rate | 3 bits (channels - 1 = 0) | 5 bits (bps - 1 = 15) | 36 bits total_samples
    let sr = u64::from(sample_rate & 0xF_FFFF);
    let bps_minus_1 = 15u64;
    let packed: u64 = (sr << 44) | (bps_minus_1 << 36) | (total_samples & 0xF_FFFF_FFFF);
    out.extend_from_slice(&packed.to_be_bytes());
    // MD5 (16 bytes): нули допустимы спецификацией FLAC, если подпись не вычислялась.
    out.extend_from_slice(&[0u8; 16]);

    for (frame_index, chunk) in samples.chunks(BLOCK_SIZE).enumerate() {
        encode_frame(&mut out, frame_index as u64, sample_rate, chunk);
    }

    out
}

fn encode_frame(out: &mut Vec<u8>, frame_index: u64, sample_rate: u32, block: &[i16]) {
    let start = out.len();
    // Sync code 0x3FFE (14 bits) + reserved 0 (1 bit) + blocking strategy 0 (fixed, 1 bit).
    out.push(0xFF);
    out.push(0xF8);

    let (bs_code, bs_extra) = blocksize_code(block.len());
    let (sr_code, sr_extra) = sample_rate_code(sample_rate);
    out.push((bs_code << 4) | sr_code);

    // Channel assignment = 0 (1 channel mono), sample size = 4 (16-bit), reserved = 0.
    out.push(0x08);

    write_utf8_u64(out, frame_index);
    match bs_extra {
        Extra::None => {}
        Extra::U8(v) => out.push(v),
        Extra::U16(v) => out.extend_from_slice(&v.to_be_bytes()),
    }
    match sr_extra {
        Extra::None => {}
        Extra::U8(v) => out.push(v),
        Extra::U16(v) => out.extend_from_slice(&v.to_be_bytes()),
    }

    let hdr_crc = crc8(&out[start..]);
    out.push(hdr_crc);

    // Pick best subframe between FIXED (orders 0..=4) and VERBATIM.
    let mut best = encode_verbatim_subframe(block);
    if block.len() >= 16 {
        for order in 0..=4 {
            if block.len() <= order {
                continue;
            }
            if let Some(candidate) = encode_fixed_subframe(block, order) {
                if candidate.len() < best.len() {
                    best = candidate;
                }
            }
        }
    }
    out.extend_from_slice(&best);

    let frame_crc = crc16(&out[start..]);
    out.extend_from_slice(&frame_crc.to_be_bytes());
}

enum Extra {
    None,
    U8(u8),
    U16(u16),
}

fn blocksize_code(n: usize) -> (u8, Extra) {
    match n {
        192 => (1, Extra::None),
        576 => (2, Extra::None),
        1152 => (3, Extra::None),
        2304 => (4, Extra::None),
        4608 => (5, Extra::None),
        256 => (8, Extra::None),
        512 => (9, Extra::None),
        1024 => (10, Extra::None),
        2048 => (11, Extra::None),
        4096 => (12, Extra::None),
        8192 => (13, Extra::None),
        16384 => (14, Extra::None),
        32768 => (15, Extra::None),
        1..=256 => (6, Extra::U8((n - 1) as u8)),
        _ => (7, Extra::U16((n - 1) as u16)),
    }
}

fn sample_rate_code(rate: u32) -> (u8, Extra) {
    match rate {
        88_200 => (1, Extra::None),
        176_400 => (2, Extra::None),
        192_000 => (3, Extra::None),
        8_000 => (4, Extra::None),
        16_000 => (5, Extra::None),
        22_050 => (6, Extra::None),
        24_000 => (7, Extra::None),
        32_000 => (8, Extra::None),
        44_100 => (9, Extra::None),
        48_000 => (10, Extra::None),
        96_000 => (11, Extra::None),
        r if r % 1000 == 0 && r / 1000 <= 255 => (12, Extra::U8((r / 1000) as u8)),
        r if r <= 65_535 => (13, Extra::U16(r as u16)),
        r if r % 10 == 0 && r / 10 <= 65_535 => (14, Extra::U16((r / 10) as u16)),
        _ => (0, Extra::None),
    }
}

fn write_utf8_u64(out: &mut Vec<u8>, v: u64) {
    if v < 0x80 {
        out.push(v as u8);
    } else if v < 0x800 {
        out.push(0xC0 | ((v >> 6) as u8));
        out.push(0x80 | ((v & 0x3F) as u8));
    } else if v < 0x10000 {
        out.push(0xE0 | ((v >> 12) as u8));
        out.push(0x80 | (((v >> 6) & 0x3F) as u8));
        out.push(0x80 | ((v & 0x3F) as u8));
    } else if v < 0x20_0000 {
        out.push(0xF0 | ((v >> 18) as u8));
        out.push(0x80 | (((v >> 12) & 0x3F) as u8));
        out.push(0x80 | (((v >> 6) & 0x3F) as u8));
        out.push(0x80 | ((v & 0x3F) as u8));
    } else {
        out.push(0xF8 | ((v >> 24) as u8));
        out.push(0x80 | (((v >> 18) & 0x3F) as u8));
        out.push(0x80 | (((v >> 12) & 0x3F) as u8));
        out.push(0x80 | (((v >> 6) & 0x3F) as u8));
        out.push(0x80 | ((v & 0x3F) as u8));
    }
}

fn encode_verbatim_subframe(block: &[i16]) -> Vec<u8> {
    // Subframe header: 0 (pad) | 000001 (VERBATIM) | 0 (no wasted bits) = 0x02.
    let mut out = Vec::with_capacity(1 + block.len() * 2);
    out.push(0x02);
    for &s in block {
        out.extend_from_slice(&s.to_be_bytes());
    }
    out
}

fn encode_fixed_subframe(block: &[i16], order: usize) -> Option<Vec<u8>> {
    let n = block.len();
    let mut residuals = Vec::with_capacity(n - order);
    for i in order..n {
        let s = i32::from(block[i]);
        let pred = match order {
            0 => 0,
            1 => i32::from(block[i - 1]),
            2 => 2 * i32::from(block[i - 1]) - i32::from(block[i - 2]),
            3 => {
                3 * i32::from(block[i - 1]) - 3 * i32::from(block[i - 2]) + i32::from(block[i - 3])
            }
            4 => {
                4 * i32::from(block[i - 1]) - 6 * i32::from(block[i - 2])
                    + 4 * i32::from(block[i - 3])
                    - i32::from(block[i - 4])
            }
            _ => unreachable!(),
        };
        residuals.push(s - pred);
    }

    // Choose partition order (0..=4) where n is divisible by 2^p and partition size > order.
    let mut p_order = 0u32;
    for candidate in 1..=4u32 {
        let parts = 1usize << candidate;
        if n % parts == 0 && (n / parts) > order {
            p_order = candidate;
        }
    }
    let parts = 1usize << p_order;
    let part_len = n / parts;

    let mut bw = BitWriter::with_capacity(block.len());
    // Subframe header: 0 (pad) | (8 + order) (6 bits: FIXED) | 0 (no wasted bits).
    let header = ((8 + order as u8) << 1) & 0x7E;
    bw.write_bits(u64::from(header), 8);

    // Warm-up samples (unencoded 16-bit signed big-endian).
    for &s in &block[..order] {
        bw.write_bits(u64::from(s as u16), 16);
    }

    // Residual coding method = 00 (RICE, 4-bit parameter), 4-bit partition order.
    bw.write_bits(0, 2);
    bw.write_bits(u64::from(p_order), 4);

    let mut idx = 0usize;
    for p in 0..parts {
        let count = if p == 0 { part_len - order } else { part_len };
        let slice = &residuals[idx..idx + count];
        idx += count;

        // Pick Rice parameter k in 0..=14 minimizing bit cost.
        let mut best_k = 0u32;
        let mut best_bits = u64::MAX;
        for k in 0..=14u32 {
            let mut bits = 0u64;
            let mut ok = true;
            for &r in slice {
                let u = zigzag(r);
                let q = u >> k;
                // Avoid huge unary runs that would exceed verbatim anyway.
                if q > 1024 {
                    ok = false;
                    break;
                }
                bits += q + 1 + u64::from(k);
            }
            if ok && bits < best_bits {
                best_bits = bits;
                best_k = k;
            }
        }
        if best_bits == u64::MAX {
            return None;
        }
        bw.write_bits(u64::from(best_k), 4);
        let mask = (1u64 << best_k) - 1;
        for &r in slice {
            let u = zigzag(r);
            let q = u >> best_k;
            bw.write_unary(q);
            if best_k > 0 {
                bw.write_bits(u & mask, best_k);
            }
        }
    }

    Some(bw.finish())
}

#[inline]
fn zigzag(v: i32) -> u64 {
    if v >= 0 {
        (v as u64) << 1
    } else {
        (((-(v as i64)) as u64) << 1) - 1
    }
}

struct BitWriter {
    buf: Vec<u8>,
    acc: u64,
    bits: u32,
}

impl BitWriter {
    fn with_capacity(cap: usize) -> Self {
        Self {
            buf: Vec::with_capacity(cap),
            acc: 0,
            bits: 0,
        }
    }

    #[inline]
    fn write_bits(&mut self, value: u64, count: u32) {
        if count == 0 {
            return;
        }
        let masked = if count == 64 {
            value
        } else {
            value & ((1u64 << count) - 1)
        };
        if self.bits + count <= 64 {
            self.acc = (self.acc << count) | masked;
            self.bits += count;
            self.flush_bytes();
        } else {
            let high = 64 - self.bits;
            self.write_bits(masked >> (count - high), high);
            self.write_bits(masked, count - high);
        }
    }

    #[inline]
    fn write_unary(&mut self, zeros: u64) {
        let mut left = zeros;
        while left >= 32 {
            self.write_bits(0, 32);
            left -= 32;
        }
        if left > 0 {
            self.write_bits(0, left as u32);
        }
        self.write_bits(1, 1);
    }

    #[inline]
    fn flush_bytes(&mut self) {
        while self.bits >= 8 {
            self.bits -= 8;
            self.buf.push((self.acc >> self.bits) as u8);
            if self.bits == 0 {
                self.acc = 0;
            } else {
                self.acc &= (1u64 << self.bits) - 1;
            }
        }
    }

    fn finish(mut self) -> Vec<u8> {
        if self.bits > 0 {
            self.buf.push((self.acc << (8 - self.bits)) as u8);
        }
        self.buf
    }
}

fn crc8(data: &[u8]) -> u8 {
    let mut crc = 0u8;
    for &byte in data {
        crc ^= byte;
        for _ in 0..8 {
            if crc & 0x80 != 0 {
                crc = (crc << 1) ^ 0x07;
            } else {
                crc <<= 1;
            }
        }
    }
    crc
}

fn crc16(data: &[u8]) -> u16 {
    let mut crc = 0u16;
    for &byte in data {
        crc ^= u16::from(byte) << 8;
        for _ in 0..8 {
            if crc & 0x8000 != 0 {
                crc = (crc << 1) ^ 0x8005;
            } else {
                crc <<= 1;
            }
        }
    }
    crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_valid_flac_header_and_compresses_speech_like_signal() {
        let samples: Vec<i16> = (0..16_000)
            .map(|i| {
                let t = i as f32 / 16_000.0;
                ((t * 440.0 * std::f32::consts::TAU).sin() * 8_000.0) as i16
            })
            .collect();
        let flac = encode_mono(16_000, &samples);
        assert_eq!(&flac[..4], b"fLaC");
        assert_eq!(flac[4], 0x80);
        assert_eq!(flac[7], 34);
        // Raw WAV would be 32_044 bytes; FLAC should compress cleanly.
        assert!(
            flac.len() < samples.len() * 2,
            "FLAC ({}) should be smaller than raw PCM ({})",
            flac.len(),
            samples.len() * 2
        );
    }

    #[test]
    fn handles_empty_and_short_blocks() {
        let empty = encode_mono(16_000, &[]);
        assert_eq!(&empty[..4], b"fLaC");
        assert_eq!(empty.len(), 42);

        let tiny = encode_mono(16_000, &[0, 100, -100, 50]);
        assert_eq!(&tiny[..4], b"fLaC");
        assert!(tiny.len() > 42);
    }

    #[test]
    fn compresses_silence_heavily() {
        let silence = vec![0i16; 16_000];
        let flac = encode_mono(16_000, &silence);
        assert!(flac.len() < 4_000, "silence FLAC too large: {}", flac.len());
    }
}
