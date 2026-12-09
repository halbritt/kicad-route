//! Pure-Rust KiCad S-expression reader/writer, sidecar validator, and DRC bridge.

pub mod apply;
pub mod export;
pub mod sexpr;
pub mod sidecars;

use crate::model::{Failure, Status};
use std::fmt;

pub const MAX_DOCUMENT_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_SYMLINK_HOPS: usize = 40;
pub const ENGINE_MAX_NM: i64 = 100_000_000;

/// Explicit reason why pure-Rust export requires fallback to the `pcbnew` Python bridge
/// when running under `--bridge-mode auto` (or `Status::Unsupported` under `--bridge-mode rust`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FallbackReason {
    LegacyModuleFormat,
    CopperOrMaskText,
    EdgeCutsGraphicPrimitive,
    FootprintEdgeCuts,
    ComplexEdgeCutsOutline,
    MissingZoneFills,
    UnsupportedNativeFeature,
}

impl FallbackReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LegacyModuleFormat => "legacy_module_format",
            Self::CopperOrMaskText => "copper_or_mask_text",
            Self::EdgeCutsGraphicPrimitive => "edge_cuts_graphic_primitive",
            Self::FootprintEdgeCuts => "footprint_edge_cuts",
            Self::ComplexEdgeCutsOutline => "complex_edge_cuts_outline",
            Self::MissingZoneFills => "missing_zone_fills",
            Self::UnsupportedNativeFeature => "unsupported_native_feature",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FormatError {
    Invalid(String),
    Unsupported(String),
    Io(String),
    AdmissionExceeded(String),
    NativeValidation(String),
    Fallback(FallbackReason, String),
}

impl FormatError {
    pub fn invalid(msg: impl Into<String>) -> Self {
        Self::Invalid(msg.into())
    }
    pub fn unsupported(msg: impl Into<String>) -> Self {
        Self::Unsupported(msg.into())
    }
    pub fn io(msg: impl Into<String>) -> Self {
        Self::Io(msg.into())
    }
    pub fn admission(msg: impl Into<String>) -> Self {
        Self::AdmissionExceeded(msg.into())
    }
    pub fn native_validation(msg: impl Into<String>) -> Self {
        Self::NativeValidation(msg.into())
    }
    pub fn fallback(reason: FallbackReason, msg: impl Into<String>) -> Self {
        Self::Fallback(reason, msg.into())
    }
    pub fn into_failure(self) -> Failure {
        match self {
            Self::Invalid(m) | Self::Io(m) | Self::NativeValidation(m) => {
                Failure::new(Status::Invalid, m)
            }
            Self::Unsupported(m) | Self::Fallback(_, m) => Failure::new(Status::Unsupported, m),
            Self::AdmissionExceeded(m) => Failure::new(Status::AdmissionExceeded, m),
        }
    }
}

impl fmt::Display for FormatError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(m)
            | Self::Unsupported(m)
            | Self::Io(m)
            | Self::AdmissionExceeded(m)
            | Self::NativeValidation(m)
            | Self::Fallback(_, m) => f.write_str(m),
        }
    }
}

impl std::error::Error for FormatError {}

/// Parse a KiCad decimal millimetre scalar into exact integer nanometres in `i128`
/// without floating-point rounding error.
///
/// If `require_exact_nm` is true, non-zero digits beyond `1e-6` mm (sub-nm) are rejected.
/// Otherwise sub-nm digits are rounded half-to-even or truncated? KiCad's `FromMM` uses
/// `KiROUND(aVal * 1e6)` (round half away from zero). We implement exact decimal
/// half-away-from-zero rounding in `i128` when `require_exact_nm == false`.
pub fn parse_mm_to_nm_i128(raw: &str, require_exact_nm: bool) -> Result<i128, FormatError> {
    let s = raw.trim();
    if s.is_empty() || s.contains('_') {
        return Err(FormatError::invalid(format!(
            "invalid numeric scalar: {raw:?}"
        )));
    }
    let (neg, rest) = if let Some(r) = s.strip_prefix('-') {
        (true, r)
    } else if let Some(r) = s.strip_prefix('+') {
        (false, r)
    } else {
        (false, s)
    };
    if rest.is_empty() {
        return Err(FormatError::invalid(format!(
            "invalid numeric scalar: {raw:?}"
        )));
    }
    let (mantissa, exp10) = if let Some(pos) = rest.find(['e', 'E']) {
        let (m, e_str) = (&rest[..pos], &rest[pos + 1..]);
        let exp: i32 = e_str
            .parse()
            .map_err(|_| FormatError::invalid(format!("invalid exponent in scalar: {raw:?}")))?;
        (m, exp)
    } else {
        (rest, 0)
    };
    let (int_part, frac_part) = if let Some(dot) = mantissa.find('.') {
        let (a, b) = (&mantissa[..dot], &mantissa[dot + 1..]);
        if b.contains('.') {
            return Err(FormatError::invalid(format!(
                "invalid decimal scalar: {raw:?}"
            )));
        }
        (a, b)
    } else {
        (mantissa, "")
    };
    if int_part.is_empty() && frac_part.is_empty() {
        return Err(FormatError::invalid(format!(
            "invalid decimal scalar: {raw:?}"
        )));
    }
    if !int_part.bytes().all(|b| b.is_ascii_digit())
        || !frac_part.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(FormatError::invalid(format!(
            "invalid decimal scalar: {raw:?}"
        )));
    }

    // Total exponent relative to 1 nm = 10^-6 mm: shift = 6 + exp10 - frac_len.
    let mut digits = String::with_capacity(int_part.len() + frac_part.len());
    digits.push_str(int_part);
    digits.push_str(frac_part);
    let trimmed = digits.trim_start_matches('0');
    if trimmed.is_empty() {
        return Ok(0);
    }
    let frac_len = i32::try_from(frac_part.len())
        .map_err(|_| FormatError::invalid("decimal scalar too long"))?;
    let shift = 6_i64 + i64::from(exp10) - i64::from(frac_len);

    let val: i128 = if shift >= 0 {
        if shift > 30 {
            return Err(FormatError::invalid(format!(
                "numeric scalar out of range: {raw:?}"
            )));
        }
        let base: i128 = trimmed
            .parse()
            .map_err(|_| FormatError::invalid(format!("numeric scalar overflow: {raw:?}")))?;
        let pow = 10_i128.pow(shift as u32);
        base.checked_mul(pow)
            .ok_or_else(|| FormatError::invalid(format!("numeric scalar overflow: {raw:?}")))?
    } else {
        let drop_digits = (-shift) as usize;
        if drop_digits >= trimmed.len() {
            if require_exact_nm {
                return Err(FormatError::invalid(
                    "pad dimensions must be exact integer nanometres",
                ));
            }
            // Check if value >= 0.5 nm (first dropped digit when drop_digits == trimmed.len())
            let round_up = drop_digits == trimmed.len() && trimmed.as_bytes()[0] >= b'5';
            if round_up {
                1
            } else {
                0
            }
        } else {
            let keep_len = trimmed.len() - drop_digits;
            let (keep, dropped) = trimmed.split_at(keep_len);
            if require_exact_nm && dropped.bytes().any(|b| b != b'0') {
                return Err(FormatError::invalid(
                    "pad dimensions must be exact integer nanometres",
                ));
            }
            let base: i128 = keep
                .parse()
                .map_err(|_| FormatError::invalid(format!("numeric scalar overflow: {raw:?}")))?;
            if !require_exact_nm && dropped.as_bytes()[0] >= b'5' {
                base + 1
            } else {
                base
            }
        }
    };

    Ok(if neg { -val } else { val })
}

pub fn parse_mm_to_nm(raw: &str, require_exact_nm: bool) -> Result<i64, FormatError> {
    let v = parse_mm_to_nm_i128(raw, require_exact_nm)?;
    i64::try_from(v)
        .map_err(|_| FormatError::invalid(format!("nanometre value out of i64 range: {raw:?}")))
}

/// Parse a decimal string scaled by `10^scale` into exact `i128` (half-away-from-zero).
/// For example, `scale = 3` converts degrees to millidegrees (`1e-3` deg).
pub fn parse_decimal_scaled_i128(raw: &str, scale: i32) -> Result<i128, FormatError> {
    let s = raw.trim();
    if s.is_empty() || s.contains('_') {
        return Err(FormatError::invalid(format!(
            "invalid numeric scalar: {raw:?}"
        )));
    }
    let (neg, rest) = if let Some(r) = s.strip_prefix('-') {
        (true, r)
    } else if let Some(r) = s.strip_prefix('+') {
        (false, r)
    } else {
        (false, s)
    };
    if rest.is_empty() {
        return Err(FormatError::invalid(format!(
            "invalid numeric scalar: {raw:?}"
        )));
    }
    let (mantissa, exp10) = if let Some(pos) = rest.find(['e', 'E']) {
        let (m, e_str) = (&rest[..pos], &rest[pos + 1..]);
        let exp: i32 = e_str
            .parse()
            .map_err(|_| FormatError::invalid(format!("invalid exponent in scalar: {raw:?}")))?;
        (m, exp)
    } else {
        (rest, 0)
    };
    let (int_part, frac_part) = if let Some(dot) = mantissa.find('.') {
        let (a, b) = (&mantissa[..dot], &mantissa[dot + 1..]);
        if b.contains('.') {
            return Err(FormatError::invalid(format!(
                "invalid decimal scalar: {raw:?}"
            )));
        }
        (a, b)
    } else {
        (mantissa, "")
    };
    if (int_part.is_empty() && frac_part.is_empty())
        || !int_part.bytes().all(|b| b.is_ascii_digit())
        || !frac_part.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(FormatError::invalid(format!(
            "invalid decimal scalar: {raw:?}"
        )));
    }
    let mut digits = String::with_capacity(int_part.len() + frac_part.len());
    digits.push_str(int_part);
    digits.push_str(frac_part);
    let trimmed = digits.trim_start_matches('0');
    if trimmed.is_empty() {
        return Ok(0);
    }
    let frac_len = i32::try_from(frac_part.len())
        .map_err(|_| FormatError::invalid("decimal scalar too long"))?;
    let shift = i64::from(scale) + i64::from(exp10) - i64::from(frac_len);
    let val: i128 = if shift >= 0 {
        if shift > 30 {
            return Err(FormatError::invalid(format!(
                "numeric scalar out of range: {raw:?}"
            )));
        }
        let base: i128 = trimmed
            .parse()
            .map_err(|_| FormatError::invalid(format!("numeric scalar overflow: {raw:?}")))?;
        base.checked_mul(10_i128.pow(shift as u32))
            .ok_or_else(|| FormatError::invalid(format!("numeric scalar overflow: {raw:?}")))?
    } else {
        let drop_digits = (-shift) as usize;
        if drop_digits >= trimmed.len() {
            if drop_digits == trimmed.len() && trimmed.as_bytes()[0] >= b'5' {
                1
            } else {
                0
            }
        } else {
            let keep_len = trimmed.len() - drop_digits;
            let (keep, dropped) = trimmed.split_at(keep_len);
            let base: i128 = keep
                .parse()
                .map_err(|_| FormatError::invalid(format!("numeric scalar overflow: {raw:?}")))?;
            if dropped.as_bytes()[0] >= b'5' {
                base + 1
            } else {
                base
            }
        }
    };
    Ok(if neg { -val } else { val })
}

/// Format an integer nanometre coordinate as exact KiCad decimal millimetres (up to 6 decimal
/// places, trimming trailing fractional zeros, never using scientific notation).
pub fn format_nm_as_mm(nm: i64) -> String {
    let neg = nm < 0;
    let abs = nm.unsigned_abs();
    let whole = abs / 1_000_000;
    let frac = abs % 1_000_000;
    if frac == 0 {
        if neg && whole > 0 {
            format!("-{whole}")
        } else {
            format!("{whole}")
        }
    } else {
        let mut frac_str = format!("{frac:06}");
        while frac_str.ends_with('0') {
            frac_str.pop();
        }
        if neg {
            format!("-{whole}.{frac_str}")
        } else {
            format!("{whole}.{frac_str}")
        }
    }
}

pub const UUID_NAMESPACE_URL: [u8; 16] = [
    0x6b, 0xa7, 0xb8, 0x11, 0x9d, 0xad, 0x11, 0xd1, 0x80, 0xb4, 0x00, 0xc0, 0x4f, 0xd4, 0x30, 0xc8,
];
pub const UUID_NAMESPACE_OID: [u8; 16] = [
    0x6b, 0xa7, 0xb8, 0x12, 0x9d, 0xad, 0x11, 0xd1, 0x80, 0xb4, 0x00, 0xc0, 0x4f, 0xd4, 0x30, 0xc8,
];

pub fn parse_uuid_bytes(s: &str) -> Option<[u8; 16]> {
    if !crate::model::canonical_uuid(s) {
        return None;
    }
    let hex: Vec<u8> = s.bytes().filter(|&b| b != b'-').collect();
    if hex.len() != 32 {
        return None;
    }
    let mut out = [0u8; 16];
    for (i, chunk) in hex.chunks_exact(2).enumerate() {
        let hi = (chunk[0] as char).to_digit(16)? as u8;
        let lo = (chunk[1] as char).to_digit(16)? as u8;
        out[i] = (hi << 4) | lo;
    }
    Some(out)
}

pub fn format_uuid_bytes(b: &[u8; 16]) -> String {
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    )
}

/// Pure-Rust RFC 4122 UUID v5 (SHA-1) matching Python `uuid.uuid5`.
pub fn uuid_v5(namespace: &[u8; 16], name: &[u8]) -> String {
    let mut msg = Vec::with_capacity(16 + name.len());
    msg.extend_from_slice(namespace);
    msg.extend_from_slice(name);
    let digest = sha1_digest(&msg);
    let mut out = [0u8; 16];
    out.copy_from_slice(&digest[..16]);
    out[6] = (out[6] & 0x0f) | 0x50;
    out[8] = (out[8] & 0x3f) | 0x80;
    format_uuid_bytes(&out)
}

fn sha1_digest(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = data.to_vec();
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in padded.chunks_exact(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[4 * i],
                chunk[4 * i + 1],
                chunk[4 * i + 2],
                chunk[4 * i + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                _ => (b ^ c ^ d, 0xCA62C1D6),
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
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    let mut out = [0u8; 20];
    for (i, word) in h.iter().enumerate() {
        out[4 * i..4 * (i + 1)].copy_from_slice(&word.to_be_bytes());
    }
    out
}
