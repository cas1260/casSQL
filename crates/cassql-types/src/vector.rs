//! SQL Server 2025 `vector(n)` values: float32 elements.
//!
//! Text form: `[1.0000000e+000,2.5000000e+000]`. Binary form (TDS 0xF5 payload, MS-TDS 2.2.5.5.7):
//! `A9 01 <n u16 LE> 00 00 00 00` followed by `n` little-endian float32.
//! ponytail: float32 only; float16 (element type 0x01) needs VECTORSUPPORT version 2, which is not acknowledged.

pub const HEADER_LEN: usize = 8;

/// `[1.0000000e+000,2.5000000e+000]` (the vector -> string format SQL Server produces).
pub fn format_text(vals: &[f32]) -> String {
    let items: Vec<String> = vals
        .iter()
        .map(|x| {
            let s = format!("{:.7e}", x);
            let (m, e) = s.split_once('e').unwrap_or((&s, "0"));
            let e: i32 = e.parse().unwrap_or(0);
            format!("{}e{}{:03}", m, if e < 0 { '-' } else { '+' }, e.abs())
        })
        .collect();
    format!("[{}]", items.join(","))
}

/// Parses a JSON array of numbers; `None` for anything else (empty array included).
pub fn parse_text(s: &str) -> Option<Vec<f32>> {
    let inner = s.trim().strip_prefix('[')?.strip_suffix(']')?;
    let vals: Option<Vec<f32>> = inner
        .split(',')
        .map(|p| {
            let p = p.trim();
            // Number syntax only: Rust's float parser would also accept "inf" and "nan".
            if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit() || b"+-.eE".contains(&b)) {
                return None;
            }
            p.parse::<f64>().ok().map(|f| f as f32).filter(|f| f.is_finite())
        })
        .collect();
    vals.filter(|v| !v.is_empty())
}

pub fn to_wire(vals: &[f32]) -> Vec<u8> {
    let mut b = Vec::with_capacity(HEADER_LEN + vals.len() * 4);
    b.extend_from_slice(&[0xA9, 0x01]);
    b.extend_from_slice(&(vals.len() as u16).to_le_bytes());
    b.extend_from_slice(&[0, 0, 0, 0]); // element type 0 = float32, then 3 reserved bytes
    for v in vals {
        b.extend_from_slice(&v.to_le_bytes());
    }
    b
}

pub fn from_wire(b: &[u8]) -> Option<Vec<f32>> {
    if b.len() < HEADER_LEN || b[0] != 0xA9 || b[1] != 0x01 || b[4] != 0 {
        return None;
    }
    let n = u16::from_le_bytes([b[2], b[3]]) as usize;
    if b.len() != HEADER_LEN + n * 4 {
        return None;
    }
    Some(
        b[HEADER_LEN..]
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| f32::from_le_bytes(*c))
            .collect(),
    )
}
