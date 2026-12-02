//! Formatacao de valores TDS como o SSMS os exibe (README, "Formatacao dos valores").

use chrono::{Duration, NaiveDate};

/// `0x0AFF` (maiusculo); vazio vira `0x`.
pub fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(2 + bytes.len() * 2);
    s.push_str("0x");
    for b in bytes {
        s.push(char::from_digit((b >> 4) as u32, 16).unwrap().to_ascii_uppercase());
        s.push(char::from_digit((b & 15) as u32, 16).unwrap().to_ascii_uppercase());
    }
    s
}

/// Decimal exato: sinal + magnitude inteira + escala.
pub fn decimal(neg: bool, mag: u128, scale: u8) -> String {
    let sign = if neg && mag != 0 { "-" } else { "" };
    let digits = mag.to_string();
    let s = scale as usize;
    if s == 0 {
        return format!("{sign}{digits}");
    }
    if digits.len() <= s {
        format!("{sign}0.{}{digits}", "0".repeat(s - digits.len()))
    } else {
        let cut = digits.len() - s;
        format!("{sign}{}.{}", &digits[..cut], &digits[cut..])
    }
}

/// money/smallmoney: valor bruto com 4 casas.
pub fn money(raw: i64) -> String {
    decimal(raw < 0, raw.unsigned_abs() as u128, 4)
}

fn sci(repr: String) -> String {
    // "1.5e21" -> "1.5E+21"; "1e-5" -> "1E-05"
    let (m, e) = repr.split_once('e').unwrap_or((&repr, "0"));
    let exp: i32 = e.parse().unwrap_or(0);
    format!("{m}E{}{:02}", if exp < 0 { '-' } else { '+' }, exp.abs())
}

/// float: representacao mais curta que reproduz o valor; notacao cientifica como o .NET fora de 1E-5..1E15.
pub fn float64(v: f64) -> String {
    if v == 0.0 {
        return "0".into();
    }
    if !v.is_finite() {
        return v.to_string();
    }
    let a = v.abs();
    if !(1e-5..1e15).contains(&a) {
        sci(format!("{v:e}"))
    } else {
        v.to_string()
    }
}

/// real: idem, com a precisao de 32 bits.
pub fn float32(v: f32) -> String {
    if v == 0.0 {
        return "0".into();
    }
    if !v.is_finite() {
        return v.to_string();
    }
    let a = v.abs();
    if !(1e-5..1e15).contains(&a) {
        sci(format!("{v:e}"))
    } else {
        v.to_string()
    }
}

/// `hh:mm:ss[.fff]`; `units` em unidades de 10^-scale segundo.
pub fn time(units: u64, scale: u8) -> String {
    let scale = scale.min(7);
    let div = 10u64.pow(scale as u32);
    let secs = units / div;
    let frac = units % div;
    let mut s = format!("{:02}:{:02}:{:02}", secs / 3600 % 24, secs / 60 % 60, secs % 60);
    if scale > 0 {
        s.push_str(&format!(".{:0w$}", frac, w = scale as usize));
    }
    s
}

fn date_from_ce_days(days: i64) -> Option<NaiveDate> {
    // dia 0 do TDS = 0001-01-01 = dia 1 do calendario "CE" do chrono
    i32::try_from(days + 1).ok().and_then(NaiveDate::from_num_days_from_ce_opt)
}

/// `date`: dias desde 0001-01-01.
pub fn date(days: i64) -> String {
    match date_from_ce_days(days) {
        Some(d) => d.format("%Y-%m-%d").to_string(),
        None => format!("(data invalida: {days})"),
    }
}

/// `datetime`: dias desde 1900-01-01 e ticks de 1/300 s.
pub fn datetime(days1900: i32, ticks: u32) -> String {
    let d = date(days1900 as i64 + 693_595);
    let ms = (ticks as u64 * 10 + 1) / 3;
    format!("{d} {}", time(ms, 3))
}

/// `smalldatetime`: dias desde 1900-01-01 e minutos.
pub fn smalldatetime(days1900: u16, minutes: u16) -> String {
    let d = date(days1900 as i64 + 693_595);
    format!("{d} {:02}:{:02}:00", minutes / 60 % 24, minutes % 60)
}

/// `datetime2(scale)`.
pub fn datetime2(days: i64, units: u64, scale: u8) -> String {
    format!("{} {}", date(days), time(units, scale))
}

/// `datetimeoffset(scale)`: data/hora em UTC + deslocamento em minutos; exibe a hora local.
pub fn datetimeoffset(days: i64, units: u64, scale: u8, offset_min: i16) -> String {
    let scale7 = scale.min(7);
    let secs = (units / 10u64.pow(scale7 as u32)) as i64;
    let frac = units % 10u64.pow(scale7 as u32);
    let local = date_from_ce_days(days)
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map(|dt| dt + Duration::seconds(secs) + Duration::minutes(offset_min as i64));
    let sign = if offset_min < 0 { '-' } else { '+' };
    let o = offset_min.unsigned_abs();
    match local {
        Some(dt) => {
            let mut s = dt.format("%Y-%m-%d %H:%M:%S").to_string();
            if scale7 > 0 {
                s.push_str(&format!(".{:0w$}", frac, w = scale7 as usize));
            }
            format!("{s} {sign}{:02}:{:02}", o / 60, o % 60)
        }
        None => format!("(data invalida: {days})"),
    }
}

/// uniqueidentifier: fio TDS (3 primeiros grupos little-endian) -> texto maiusculo.
pub fn guid(b: &[u8]) -> String {
    if b.len() != 16 {
        return hex(b);
    }
    format!(
        "{:02X}{:02X}{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}",
        b[3], b[2], b[1], b[0], b[5], b[4], b[7], b[6], b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Datelike;

    #[test]
    fn decimais() {
        assert_eq!(decimal(false, 12345, 2), "123.45");
        assert_eq!(decimal(true, 5, 3), "-0.005");
        assert_eq!(decimal(true, 0, 2), "0.00");
        assert_eq!(decimal(false, 7, 0), "7");
        assert_eq!(money(-12_3400), "-12.3400");
        assert_eq!(money(5), "0.0005");
    }

    #[test]
    fn floats() {
        assert_eq!(float64(1.5), "1.5");
        assert_eq!(float64(0.1 + 0.2), "0.30000000000000004");
        assert_eq!(float64(1e21), "1E+21");
        assert_eq!(float64(1.5e-7), "1.5E-07");
        assert_eq!(float64(-0.0), "0");
        assert_eq!(float32(2.75), "2.75");
        assert_eq!(float32(1e20), "1E+20");
    }

    #[test]
    fn datas() {
        assert_eq!(date(0), "0001-01-01");
        assert_eq!(date(693_595), "1900-01-01");
        assert_eq!(datetime(0, 0), "1900-01-01 00:00:00.000");
        assert_eq!(datetime(0, 2), "1900-01-01 00:00:00.007");
        assert_eq!(datetime(0, 25_919_999), "1900-01-01 23:59:59.997");
        assert_eq!(smalldatetime(0, 61), "1900-01-01 01:01:00");
        assert_eq!(time(123_456_700, 7), "00:00:12.3456700");
        assert_eq!(time(7_200, 0), "02:00:00");
        assert_eq!(datetime2(739_000, 45_296_123, 3), format!("{} 12:34:56.123", date(739_000)));
    }

    #[test]
    fn offset_e_guid_e_hex() {
        // 2026-12-01 21:21:41.1234567 UTC em -03:00 => 18:21:41.1234567
        let days = (chrono::NaiveDate::from_ymd_opt(2026, 12, 1).unwrap().num_days_from_ce() - 1) as i64;
        let units = (21 * 3600 + 21 * 60 + 41) as u64 * 10_000_000 + 1_234_567;
        assert_eq!(datetimeoffset(days, units, 7, -180), "2026-12-01 18:21:41.1234567 -03:00");
        assert_eq!(datetimeoffset(days, units / 10_000_000, 0, 90), "2026-12-01 22:51:41 +01:30");
        let g = [0x50, 0xB6, 0xC5, 0x09, 0xCE, 0x06, 0x47, 0x0C, 0xB7, 0x52, 0x97, 0xD4, 0x26, 0x53, 0x7F, 0x3F];
        assert_eq!(guid(&g), "09C5B650-06CE-0C47-B752-97D426537F3F");
        assert_eq!(hex(&[0x0A, 0xFF]), "0x0AFF");
        assert_eq!(hex(&[]), "0x");
    }
}
