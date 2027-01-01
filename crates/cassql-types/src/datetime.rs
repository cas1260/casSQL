use cassql_core::{CasError, CasResult};
use chrono::{
    DateTime, Datelike, Duration, FixedOffset, NaiveDate, NaiveDateTime, NaiveTime, TimeZone,
    Timelike, Utc,
};

use crate::SqlValue;

/// Unix epoch date (1970-01-01).
const EPOCH_DAYS_CE: i32 = 719_163; // NaiveDate::from_ymd_opt(1970, 1, 1).unwrap().num_days_from_ce()
/// `Time`/`DateTime`/`DateTimeOffset` hold 100 ns ticks (the resolution of `datetime2(7)`).
pub const TICKS_PER_SECOND: i64 = 10_000_000;
pub const TICKS_PER_DAY: i64 = 86_400 * TICKS_PER_SECOND;
const MAX_TZ_OFFSET_SECS: i32 = 14 * 3600;

/// SQL Server DATEPART / DATEADD / DATEDIFF / DATENAME part specifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DatePart {
    Year,
    Quarter,
    Month,
    DayOfYear,
    Day,
    Week,
    Weekday,
    Hour,
    Minute,
    Second,
    Millisecond,
    Microsecond,
    Nanosecond,
    TzOffset,
    IsoWeek,
}

impl DatePart {
    pub fn parse(name: &str) -> CasResult<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "year" | "yy" | "yyyy" => Ok(DatePart::Year),
            "quarter" | "qq" | "q" => Ok(DatePart::Quarter),
            "month" | "mm" | "m" => Ok(DatePart::Month),
            "dayofyear" | "dy" | "y" => Ok(DatePart::DayOfYear),
            "day" | "dd" | "d" => Ok(DatePart::Day),
            "week" | "wk" | "ww" => Ok(DatePart::Week),
            "weekday" | "dw" | "w" => Ok(DatePart::Weekday),
            "hour" | "hh" => Ok(DatePart::Hour),
            "minute" | "mi" | "n" => Ok(DatePart::Minute),
            "second" | "ss" | "s" => Ok(DatePart::Second),
            "millisecond" | "ms" => Ok(DatePart::Millisecond),
            "microsecond" | "mcs" => Ok(DatePart::Microsecond),
            "nanosecond" | "ns" => Ok(DatePart::Nanosecond),
            "tzoffset" | "tz" => Ok(DatePart::TzOffset),
            "iso_week" | "isowk" | "isoww" => Ok(DatePart::IsoWeek),
            other => Err(CasError::Sql {
                number: 1023,
                message: format!("Invalid parameter '{}' specified for datepart.", other),
            }),
        }
    }
}

/// Converts a chrono `NaiveDate` into days since 1970-01-01 (`SqlValue::Date` representation).
pub fn naive_date_to_days(d: NaiveDate) -> i32 {
    d.num_days_from_ce() - EPOCH_DAYS_CE
}

/// Converts days since 1970-01-01 into a chrono `NaiveDate`.
pub fn days_to_naive_date(days: i32) -> CasResult<NaiveDate> {
    let ce = days
        .checked_add(EPOCH_DAYS_CE)
        .ok_or_else(|| conversion_date_error("Date value out of range"))?;
    NaiveDate::from_num_days_from_ce_opt(ce)
        .ok_or_else(|| conversion_date_error("Date value out of range"))
}

/// Converts a chrono `NaiveTime` into 100 ns ticks since midnight (`SqlValue::Time` representation).
pub fn naive_time_to_ticks(t: NaiveTime) -> i64 {
    (t.num_seconds_from_midnight() as i64) * TICKS_PER_SECOND + (t.nanosecond() / 100) as i64
}

/// Converts 100 ns ticks since midnight into a chrono `NaiveTime`.
pub fn ticks_to_naive_time(ticks: i64) -> CasResult<NaiveTime> {
    if !(0..TICKS_PER_DAY).contains(&ticks) {
        return Err(conversion_date_error("Time value out of range"));
    }
    let secs = (ticks / TICKS_PER_SECOND) as u32;
    let nanos = ((ticks % TICKS_PER_SECOND) * 100) as u32;
    NaiveTime::from_num_seconds_from_midnight_opt(secs, nanos)
        .ok_or_else(|| conversion_date_error("Time value out of range"))
}

/// Converts a chrono `NaiveDateTime` into 100 ns ticks since 1970-01-01 00:00:00.
pub fn naive_datetime_to_ticks(dt: NaiveDateTime) -> i64 {
    let days = naive_date_to_days(dt.date()) as i64;
    let time_us = naive_time_to_ticks(dt.time());
    days * TICKS_PER_DAY + time_us
}

/// Converts 100 ns ticks since 1970-01-01 00:00:00 into a chrono `NaiveDateTime`.
pub fn ticks_to_naive_datetime(ticks: i64) -> CasResult<NaiveDateTime> {
    let days = ticks.div_euclid(TICKS_PER_DAY);
    let rem_us = ticks.rem_euclid(TICKS_PER_DAY);
    let date = days_to_naive_date(
        i32::try_from(days).map_err(|_| conversion_date_error("DateTime out of range"))?,
    )?;
    let time = ticks_to_naive_time(rem_us)?;
    Ok(NaiveDateTime::new(date, time))
}

/// Converts a `DateTime<FixedOffset>` into `(utc_ticks, offset_seconds)`.
pub fn fixed_datetime_to_dto(dt: DateTime<FixedOffset>) -> (i64, i32) {
    let utc = dt.naive_utc();
    (naive_datetime_to_ticks(utc), dt.offset().local_minus_utc())
}

/// Converts `(utc_ticks, offset_seconds)` into `DateTime<FixedOffset>`.
pub fn dto_to_fixed_datetime(utc_ticks: i64, offset_secs: i32) -> CasResult<DateTime<FixedOffset>> {
    if !(-MAX_TZ_OFFSET_SECS..=MAX_TZ_OFFSET_SECS).contains(&offset_secs) {
        return Err(conversion_date_error(
            "Timezone offset must be between -14:00 and +14:00",
        ));
    }
    let offset = FixedOffset::east_opt(offset_secs)
        .ok_or_else(|| conversion_date_error("Invalid timezone offset"))?;
    let utc_naive = ticks_to_naive_datetime(utc_ticks)?;
    let utc_dt = Utc.from_utc_datetime(&utc_naive);
    Ok(utc_dt.with_timezone(&offset))
}

/// Truncates/rounds time ticks to the requested fractional second scale (0..=7).
pub fn apply_time_scale(ticks: i64, scale: u8) -> i64 {
    let s = scale.min(7);
    let step = 10_i64.pow((7 - s) as u32);
    if step <= 1 {
        return ticks;
    }
    let rem = ticks.rem_euclid(step);
    let base = ticks - rem;
    if rem * 2 >= step {
        base + step
    } else {
        base
    }
}

/// Validates SQL Server DATETIME range (1753-01-01 to 9999-12-31).
pub fn validate_datetime_range(dt: NaiveDateTime) -> CasResult<()> {
    let y = dt.year();
    if !(1753..=9999).contains(&y) {
        return Err(CasError::Sql {
            number: 242,
            message: format!(
                "The conversion resulted in an out-of-range datetime value: {}",
                dt
            ),
        });
    }
    Ok(())
}

/// Validates and rounds to SQL Server SMALLDATETIME (1900-01-01 to 2079-06-06, minute precision).
pub fn to_smalldatetime(dt: NaiveDateTime) -> CasResult<NaiveDateTime> {
    let min_date = NaiveDate::from_ymd_opt(1900, 1, 1).unwrap();
    let max_date = NaiveDate::from_ymd_opt(2079, 6, 6).unwrap();
    if dt.date() < min_date || dt.date() > max_date {
        return Err(CasError::Sql {
            number: 242,
            message: format!("SmallDateTime value out of range: {}", dt),
        });
    }
    // Round seconds >= 30 up to next minute
    let rounded = if dt.second() >= 30 {
        dt + Duration::seconds((60 - dt.second()) as i64)
    } else {
        dt
    };
    let clean_time = NaiveTime::from_hms_opt(rounded.hour(), rounded.minute(), 0).unwrap();
    let res = NaiveDateTime::new(rounded.date(), clean_time);
    if res.date() > max_date {
        return Err(CasError::Sql {
            number: 242,
            message: "SmallDateTime value overflowed 2079-06-06".to_string(),
        });
    }
    Ok(res)
}

/// Formats `SqlValue::Date(days)` as `YYYY-MM-DD`.
pub fn format_date(days: i32) -> String {
    match days_to_naive_date(days) {
        Ok(d) => d.format("%Y-%m-%d").to_string(),
        Err(_) => days.to_string(),
    }
}

/// Formats `SqlValue::Time(ticks)` with optional fractional seconds scale (0..=7).
pub fn format_time(ticks: i64, scale: Option<u8>) -> String {
    match ticks_to_naive_time(ticks) {
        Ok(t) => format_naive_time(t, scale),
        Err(_) => ticks.to_string(),
    }
}

fn format_naive_time(t: NaiveTime, scale: Option<u8>) -> String {
    let base = t.format("%H:%M:%S").to_string();
    let frac = format!("{:07}", t.nanosecond() / 100);
    match scale {
        Some(0) => base,
        Some(s) => format!("{}.{}", base, &frac[..(s as usize).min(7)]),
        None => {
            let trimmed = frac.trim_end_matches('0');
            if trimmed.is_empty() {
                base
            } else {
                format!("{}.{}", base, trimmed)
            }
        }
    }
}

/// Formats `SqlValue::DateTime(ticks)` as `YYYY-MM-DD HH:MM:SS[.fff]`.
pub fn format_datetime(ticks: i64, scale: Option<u8>) -> String {
    match ticks_to_naive_datetime(ticks) {
        Ok(dt) => {
            let d = dt.date().format("%Y-%m-%d").to_string();
            let t = format_naive_time(dt.time(), scale);
            format!("{} {}", d, t)
        }
        Err(_) => ticks.to_string(),
    }
}

/// Formats `SqlValue::DateTimeOffset(utc_ticks, offset_secs)` as `YYYY-MM-DD HH:MM:SS[.fff] +HH:MM`.
pub fn format_datetimeoffset(utc_ticks: i64, offset_secs: i32, scale: Option<u8>) -> String {
    match dto_to_fixed_datetime(utc_ticks, offset_secs) {
        Ok(dt) => {
            let local = dt.naive_local();
            let d = local.date().format("%Y-%m-%d").to_string();
            let t = format_naive_time(local.time(), scale);
            let tz = format_tz_offset(offset_secs);
            format!("{} {} {}", d, t, tz)
        }
        Err(_) => format!("{}+{}", utc_ticks, offset_secs),
    }
}

pub fn format_tz_offset(offset_secs: i32) -> String {
    let sign = if offset_secs < 0 { '-' } else { '+' };
    let abs_mins = offset_secs.abs() / 60;
    let h = abs_mins / 60;
    let m = abs_mins % 60;
    format!("{}{:02}:{:02}", sign, h, m)
}

/// Formats a `NaiveDateTime` according to SQL Server `CONVERT` style codes.
pub fn format_datetime_with_style(
    dt: NaiveDateTime,
    style: i32,
    offset_secs: Option<i32>,
) -> CasResult<String> {
    let ms = dt.nanosecond() / 1_000_000;
    let s = match style {
        0 | 100 => {
            // mon dd yyyy hh:miAM/PM
            let h12 = match dt.hour() % 12 {
                0 => 12,
                h => h,
            };
            let ampm = if dt.hour() < 12 { "AM" } else { "PM" };
            format!(
                "{} {:2} {:04} {:2}:{:02}{}",
                month_short_name(dt.month()),
                dt.day(),
                dt.year(),
                h12,
                dt.minute(),
                ampm
            )
        }
        1 => dt.format("%m/%d/%y").to_string(),
        101 => dt.format("%m/%d/%Y").to_string(),
        2 => dt.format("%y.%m.%d").to_string(),
        102 => dt.format("%Y.%m.%d").to_string(),
        3 => dt.format("%d/%m/%y").to_string(),
        103 => dt.format("%d/%m/%Y").to_string(),
        4 => dt.format("%d.%m.%y").to_string(),
        104 => dt.format("%d.%m.%Y").to_string(),
        5 => dt.format("%d-%m-%y").to_string(),
        105 => dt.format("%d-%m-%Y").to_string(),
        6 => dt.format("%d %b %y").to_string(),
        106 => dt.format("%d %b %Y").to_string(),
        7 => dt.format("%b %d, %y").to_string(),
        107 => dt.format("%b %d, %Y").to_string(),
        8 | 108 | 24 => dt.format("%H:%M:%S").to_string(),
        9 | 109 => {
            let h12 = match dt.hour() % 12 {
                0 => 12,
                h => h,
            };
            let ampm = if dt.hour() < 12 { "AM" } else { "PM" };
            format!(
                "{} {:2} {:04} {:2}:{:02}:{:02}:{:03}{}",
                month_short_name(dt.month()),
                dt.day(),
                dt.year(),
                h12,
                dt.minute(),
                dt.second(),
                ms,
                ampm
            )
        }
        10 => dt.format("%m-%d-%y").to_string(),
        110 => dt.format("%m-%d-%Y").to_string(),
        11 => dt.format("%y/%m/%d").to_string(),
        111 => dt.format("%Y/%m/%d").to_string(),
        12 => dt.format("%y%m%d").to_string(),
        112 => dt.format("%Y%m%d").to_string(),
        13 | 113 => format!("{}:{:03}", dt.format("%d %b %Y %H:%M:%S"), ms),
        14 | 114 => format!("{}:{:03}", dt.format("%H:%M:%S"), ms),
        20 | 120 => dt.format("%Y-%m-%d %H:%M:%S").to_string(),
        21 | 121 | 25 => format!("{}.{:03}", dt.format("%Y-%m-%d %H:%M:%S"), ms),
        // TYP: estilos 130/131 (Hijri em ingles: ponytail: sem calendario Hijri, usa o gregoriano com o formato dd mon yyyy hh:mi:ss:mmmAM).
        130 | 131 => {
            let h12 = match dt.hour() % 12 {
                0 => 12,
                h => h,
            };
            let ampm = if dt.hour() < 12 { "AM" } else { "PM" };
            if style == 130 {
                format!(
                    "{} {} {:04} {:2}:{:02}:{:02}:{:03}{}",
                    dt.day(), month_short_name(dt.month()), dt.year(), h12, dt.minute(), dt.second(), ms, ampm
                )
            } else {
                format!(
                    "{:02}/{:02}/{:04} {:2}:{:02}:{:02}:{:03}{}",
                    dt.day(), dt.month(), dt.year(), h12, dt.minute(), dt.second(), ms, ampm
                )
            }
        }
        22 => dt.format("%m/%d/%y %I:%M:%S %p").to_string(),
        23 => dt.format("%Y-%m-%d").to_string(),
        126 => {
            let base = dt.format("%Y-%m-%dT%H:%M:%S").to_string();
            let base_with_ms = if ms > 0 {
                format!("{}.{:03}", base, ms)
            } else {
                base
            };
            if let Some(off) = offset_secs {
                format!("{}{}", base_with_ms, format_tz_offset(off))
            } else {
                base_with_ms
            }
        }
        127 => {
            let base = dt.format("%Y-%m-%dT%H:%M:%S").to_string();
            let base_with_ms = if ms > 0 {
                format!("{}.{:03}", base, ms)
            } else {
                base
            };
            match offset_secs {
                None | Some(0) => format!("{}Z", base_with_ms),
                Some(off) => format!("{}{}", base_with_ms, format_tz_offset(off)),
            }
        }
        _ => {
            return Err(CasError::Sql {
                number: 9809,
                message: format!("Unsupported CONVERT datetime style: {}", style),
            });
        }
    };
    Ok(s)
}

// RT: SET DATEFORMAT da sessao em execucao (o motor executa cada lote de forma sincrona numa thread;
// `cassql-exec` define o valor ao iniciar cada lote/RPC). Vazio ou "mdy" = padrao us_english.
thread_local! {
    static SESSION_DATEFORMAT: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

/// RT: define o DATEFORMAT ("mdy", "dmy", ...; vazio = mdy) usado para literais numericos `a/b/yyyy`.
pub fn set_session_dateformat(fmt: &str) {
    SESSION_DATEFORMAT.with(|f| {
        let mut f = f.borrow_mut();
        f.clear();
        f.push_str(fmt);
    });
}

/// RT: data numerica `a<sep>b<sep>ano` (sep = / - .) lida conforme o DATEFORMAT da sessao quando for `dmy`.
/// Formatos com ano primeiro (ISO) nao sao afetados, como no SQL Server para os tipos date/datetime2.
fn session_numeric_date(s: &str) -> Option<NaiveDate> {
    let fmt = SESSION_DATEFORMAT.with(|f| f.borrow().clone());
    if !fmt.eq_ignore_ascii_case("dmy") {
        return None;
    }
    let sep = ['/', '-', '.'].into_iter().find(|c| s.contains(*c))?;
    let parts: Vec<&str> = s.split(sep).collect();
    if parts.len() != 3 || parts.iter().any(|p| p.is_empty() || !p.chars().all(|c| c.is_ascii_digit())) {
        return None;
    }
    if parts[0].len() == 4 {
        return None;
    }
    let (d, m, mut y): (u32, u32, i32) = (parts[0].parse().ok()?, parts[1].parse().ok()?, parts[2].parse().ok()?);
    if parts[2].len() <= 2 {
        y += if y <= 49 { 2000 } else { 1900 };
    }
    NaiveDate::from_ymd_opt(y, m, d)
}

/// Parses a SQL / ISO date string into `NaiveDate`.
pub fn parse_date(input: &str) -> CasResult<NaiveDate> {
    let s = input.trim();
    if let Some(d) = session_numeric_date(s) {
        return Ok(d);
    }
    let formats = [
        "%Y-%m-%d",
        "%Y%m%d",
        "%Y/%m/%d",
        "%Y.%m.%d",
        "%m/%d/%Y",
        "%m-%d-%Y",
        "%b %d %Y",
        "%b %d, %Y",
        "%d %b %Y",
        "%B %d, %Y",
    ];
    for fmt in &formats {
        if let Ok(d) = NaiveDate::parse_from_str(s, fmt) {
            return Ok(d);
        }
    }
    // Fallback: parse as full datetime and extract date
    if let Ok(dt) = parse_datetime(s) {
        return Ok(dt.date());
    }
    if let Ok(dto) = parse_datetimeoffset(s) {
        return Ok(dto.date_naive());
    }
    Err(conversion_date_error(&format!(
        "Conversion failed when converting date from character string '{}'",
        input
    )))
}

/// `00:00AM` e `13:05PM`, que o SQL Server aceita e `%I` não: o texto sem o AM/PM. O designer do SSMS manda `JAN 01 2008 00:00AM`.
fn without_redundant_ampm(s: &str) -> Option<&str> {
    let (clock, half) = s.split_at_checked(s.len().checked_sub(2)?)?;
    let clock = clock.trim_end();
    let hour: u32 = clock.rsplit(' ').next()?.split_once(':')?.0.parse().ok()?;
    (half.eq_ignore_ascii_case("AM") && hour == 0 || half.eq_ignore_ascii_case("PM") && (13..24).contains(&hour)).then_some(clock)
}

/// Parses a SQL / ISO time string into `NaiveTime`.
pub fn parse_time(input: &str) -> CasResult<NaiveTime> {
    let s = input.trim();
    let formats = [
        "%H:%M:%S%.f",
        "%H:%M:%S",
        "%H:%M",
        "%I:%M:%S%.f %p",
        "%I:%M:%S %p",
        "%I:%M %p",
        "%I:%M%p",
    ];
    for fmt in &formats {
        if let Ok(t) = NaiveTime::parse_from_str(s, fmt) {
            return Ok(t);
        }
    }
    if let Some(clock) = without_redundant_ampm(s) {
        return parse_time(clock);
    }
    if let Ok(dt) = parse_datetime(s) {
        return Ok(dt.time());
    }
    Err(conversion_date_error(&format!(
        "Conversion failed when converting time from character string '{}'",
        input
    )))
}

/// Parses a SQL / ISO datetime string into `NaiveDateTime`.
pub fn parse_datetime(input: &str) -> CasResult<NaiveDateTime> {
    let s = input.trim();
    // RT: DATEFORMAT dmy: `25/12/2026` ou `25/12/2026 10:30:00`.
    {
        let (dpart, tpart) = match s.split_once(' ') {
            Some((d, t)) => (d, Some(t.trim())),
            None => (s, None),
        };
        if let Some(d) = session_numeric_date(dpart) {
            match tpart {
                None => return Ok(d.and_hms_opt(0, 0, 0).unwrap()),
                Some(t) => {
                    if let Ok(tm) = parse_time(t) {
                        return Ok(d.and_time(tm));
                    }
                }
            }
        }
    }
    let dt_formats = [
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M",
        "%Y-%m-%dT%H:%M",
        "%Y%m%d %H:%M:%S%.f",
        "%Y%m%d %H:%M",
        "%Y/%m/%d %H:%M:%S%.f",
        "%Y/%m/%d %H:%M:%S",
        "%m/%d/%Y %H:%M:%S%.f",
        "%m/%d/%Y %H:%M:%S",
        "%m/%d/%Y %I:%M:%S %p",
        "%m/%d/%Y %I:%M %p",
        "%b %d %Y %I:%M%p",
        "%b %d %Y %I:%M %p",
        "%b %d %Y %H:%M:%S",
        "%b %d %Y %H:%M",
        "%m/%d/%Y %H:%M",
        "%d %b %Y %H:%M:%S%.f",
        "%d %b %Y %H:%M:%S",
    ];
    for fmt in &dt_formats {
        if let Ok(dt) = NaiveDateTime::parse_from_str(s, fmt) {
            return Ok(dt);
        }
    }
    if let Some(clock) = without_redundant_ampm(s) {
        return parse_datetime(clock);
    }
    // Check RFC3339 / with Z or offset
    if let Ok(dto) = DateTime::parse_from_rfc3339(s) {
        return Ok(dto.naive_local());
    }
    // Date-only formats default time to 00:00:00
    let date_formats = [
        "%Y-%m-%d",
        "%Y%m%d",
        "%Y/%m/%d",
        "%Y.%m.%d",
        "%m/%d/%Y",
        "%m-%d-%Y",
        "%b %d %Y",
        "%b %d, %Y",
        "%d %b %Y",
    ];
    for fmt in &date_formats {
        if let Ok(d) = NaiveDate::parse_from_str(s, fmt) {
            return Ok(d.and_hms_opt(0, 0, 0).unwrap());
        }
    }
    Err(conversion_date_error(&format!(
        "Conversion failed when converting date and/or time from character string '{}'",
        input
    )))
}

/// Parses a datetime string using a specific SQL Server `CONVERT` style code.
pub fn parse_datetime_with_style(input: &str, style: i32) -> CasResult<NaiveDateTime> {
    let s = input.trim();
    let midnight = |d: NaiveDate| d.and_hms_opt(0, 0, 0).unwrap();
    let res = match style {
        0 | 100 => NaiveDateTime::parse_from_str(s, "%b %d %Y %I:%M%p")
            .or_else(|_| NaiveDateTime::parse_from_str(s, "%b %d %Y %I:%M %p"))
            .or_else(|_| parse_datetime(s).map_err(|_| ())),
        1 => NaiveDate::parse_from_str(s, "%m/%d/%y").map(midnight).map_err(|_| ()),
        101 => NaiveDateTime::parse_from_str(s, "%m/%d/%Y %H:%M:%S%.f")
            .or_else(|_| NaiveDateTime::parse_from_str(s, "%m/%d/%Y %H:%M:%S"))
            .or_else(|_| NaiveDateTime::parse_from_str(s, "%m/%d/%Y %H:%M"))
            .or_else(|_| NaiveDateTime::parse_from_str(s, "%m/%d/%Y %I:%M:%S%.f %p"))
            .or_else(|_| NaiveDateTime::parse_from_str(s, "%m/%d/%Y %I:%M:%S %p"))
            .or_else(|_| NaiveDateTime::parse_from_str(s, "%m/%d/%Y %I:%M %p"))
            .or_else(|_| NaiveDate::parse_from_str(s, "%m/%d/%Y").map(midnight))
            .map_err(|_| ()),
        2 => NaiveDate::parse_from_str(s, "%y.%m.%d").map(midnight).map_err(|_| ()),
        102 => NaiveDate::parse_from_str(s, "%Y.%m.%d").map(midnight).map_err(|_| ()),
        3 => NaiveDate::parse_from_str(s, "%d/%m/%y").map(midnight).map_err(|_| ()),
        103 => NaiveDateTime::parse_from_str(s, "%d/%m/%Y %H:%M:%S%.f")
            .or_else(|_| NaiveDateTime::parse_from_str(s, "%d/%m/%Y %H:%M:%S"))
            .or_else(|_| NaiveDateTime::parse_from_str(s, "%d/%m/%Y %H:%M"))
            .or_else(|_| NaiveDate::parse_from_str(s, "%d/%m/%Y").map(midnight))
            .map_err(|_| ()),
        4 => NaiveDate::parse_from_str(s, "%d.%m.%y").map(midnight).map_err(|_| ()),
        104 => NaiveDateTime::parse_from_str(s, "%d.%m.%Y %H:%M:%S%.f")
            .or_else(|_| NaiveDateTime::parse_from_str(s, "%d.%m.%Y %H:%M:%S"))
            .or_else(|_| NaiveDateTime::parse_from_str(s, "%d.%m.%Y %H:%M"))
            .or_else(|_| NaiveDate::parse_from_str(s, "%d.%m.%Y").map(midnight))
            .map_err(|_| ()),
        5 => NaiveDate::parse_from_str(s, "%d-%m-%y").map(midnight).map_err(|_| ()),
        105 => NaiveDateTime::parse_from_str(s, "%d-%m-%Y %H:%M:%S%.f")
            .or_else(|_| NaiveDateTime::parse_from_str(s, "%d-%m-%Y %H:%M:%S"))
            .or_else(|_| NaiveDateTime::parse_from_str(s, "%d-%m-%Y %H:%M"))
            .or_else(|_| NaiveDate::parse_from_str(s, "%d-%m-%Y").map(midnight))
            .map_err(|_| ()),
        6 => NaiveDate::parse_from_str(s, "%d %b %y").map(midnight).map_err(|_| ()),
        106 => NaiveDate::parse_from_str(s, "%d %b %Y").map(midnight).map_err(|_| ()),
        7 => NaiveDate::parse_from_str(s, "%b %d, %y").map(midnight).map_err(|_| ()),
        107 => NaiveDate::parse_from_str(s, "%b %d, %Y").map(midnight).map_err(|_| ()),
        8 | 108 => NaiveTime::parse_from_str(s, "%H:%M:%S")
            .map(|t| NaiveDate::from_ymd_opt(1900, 1, 1).unwrap().and_time(t))
            .map_err(|_| ()),
        10 => NaiveDate::parse_from_str(s, "%m-%d-%y").map(midnight).map_err(|_| ()),
        110 => NaiveDateTime::parse_from_str(s, "%m-%d-%Y %H:%M:%S%.f")
            .or_else(|_| NaiveDateTime::parse_from_str(s, "%m-%d-%Y %H:%M:%S"))
            .or_else(|_| NaiveDateTime::parse_from_str(s, "%m-%d-%Y %H:%M"))
            .or_else(|_| NaiveDate::parse_from_str(s, "%m-%d-%Y").map(midnight))
            .map_err(|_| ()),
        11 => NaiveDate::parse_from_str(s, "%y/%m/%d").map(midnight).map_err(|_| ()),
        111 => NaiveDate::parse_from_str(s, "%Y/%m/%d").map(midnight).map_err(|_| ()),
        12 => NaiveDate::parse_from_str(s, "%y%m%d").map(midnight).map_err(|_| ()),
        112 => NaiveDate::parse_from_str(s, "%Y%m%d").map(midnight).map_err(|_| ()),
        20 | 120 => NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S").map_err(|_| ()),
        21 | 121 => NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S%.f")
            .or_else(|_| NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S"))
            .map_err(|_| ()),
        23 => NaiveDate::parse_from_str(s, "%Y-%m-%d").map(midnight).map_err(|_| ()),
        126 | 127 => DateTime::parse_from_rfc3339(s)
            .map(|dt| dt.naive_local())
            .or_else(|_| NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f"))
            .or_else(|_| NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S"))
            .map_err(|_| ()),
        _ => parse_datetime(s).map_err(|_| ()),
    };
    res.map_err(|_| {
        conversion_date_error(&format!(
            "Conversion failed for string '{}' with style {}",
            input, style
        ))
    })
}

/// Parses a datetimeoffset string (ISO-8601 / SQL Server offset format).
pub fn parse_datetimeoffset(input: &str) -> CasResult<DateTime<FixedOffset>> {
    let s = input.trim();
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Ok(dt);
    }
    let formats = [
        "%Y-%m-%d %H:%M:%S%.f %:z",
        "%Y-%m-%d %H:%M:%S %:z",
        "%Y-%m-%d %H:%M:%S%.f%:z",
        "%Y-%m-%d %H:%M:%S%:z",
        "%Y-%m-%dT%H:%M:%S%.f%:z",
        "%Y-%m-%dT%H:%M:%S%:z",
        "%Y-%m-%d %H:%M:%S%.f %z",
        "%Y-%m-%d %H:%M:%S %z",
    ];
    for fmt in &formats {
        if let Ok(dt) = DateTime::parse_from_str(s, fmt) {
            return Ok(dt);
        }
    }
    // Fallback: parse naive datetime and attach +00:00
    let naive = parse_datetime(s)?;
    let utc = FixedOffset::east_opt(0).unwrap();
    Ok(utc.from_local_datetime(&naive).unwrap())
}

/// Extracts a `NaiveDateTime` and optional timezone offset (seconds) from a `SqlValue`.
pub fn sql_value_to_datetime_parts(val: &SqlValue) -> CasResult<(NaiveDateTime, Option<i32>)> {
    match val {
        SqlValue::Date(d) => Ok((days_to_naive_date(*d)?.and_hms_opt(0, 0, 0).unwrap(), None)),
        SqlValue::Time(t) => {
            let base = NaiveDate::from_ymd_opt(1900, 1, 1).unwrap();
            Ok((base.and_time(ticks_to_naive_time(*t)?), None))
        }
        SqlValue::DateTime(us) => Ok((ticks_to_naive_datetime(*us)?, None)),
        SqlValue::DateTimeOffset(us, off) => {
            let dt = dto_to_fixed_datetime(*us, *off)?;
            Ok((dt.naive_local(), Some(*off)))
        }
        SqlValue::String(s) => {
            // Check if string looks like datetimeoffset (has Z or +/-HH:MM after time)
            let trimmed = s.trim();
            if has_tz_suffix(trimmed) {
                if let Ok(dto) = parse_datetimeoffset(trimmed) {
                    return Ok((dto.naive_local(), Some(dto.offset().local_minus_utc())));
                }
            }
            Ok((parse_datetime(trimmed)?, None))
        }
        _ => Err(conversion_date_error(
            "Cannot convert expression to date/time value",
        )),
    }
}

fn has_tz_suffix(s: &str) -> bool {
    let bytes = s.as_bytes();
    if matches!(bytes.last(), Some(b'Z' | b'z')) {
        return true;
    }
    if bytes.len() >= 6 {
        let b = &bytes[bytes.len() - 6..];
        if (b[0] == b'+' || b[0] == b'-')
            && b[1].is_ascii_digit()
            && b[2].is_ascii_digit()
            && b[3] == b':'
            && b[4].is_ascii_digit()
            && b[5].is_ascii_digit()
        {
            return true;
        }
    }
    false
}

/// Adds `months` to a `NaiveDate`, clamping the day to the last day of the target month
/// (SQL Server DATEADD month/year semantics: e.g. Jan 31 + 1 month = Feb 28/29).
pub fn add_months_clamped(date: NaiveDate, months: i64) -> CasResult<NaiveDate> {
    // `number` é bigint desde o SQL Server 2025: `DATEADD(month, 9223372036854775807, ..)` estourava a soma (pânico em depuração)
    let total_months = ((date.year() as i64) * 12 + (date.month0() as i64))
        .checked_add(months)
        .ok_or_else(|| conversion_date_error("Adding value caused date overflow"))?;
    let new_year = total_months.div_euclid(12);
    let new_month0 = total_months.rem_euclid(12) as u32;
    let new_year_i32 =
        i32::try_from(new_year).map_err(|_| conversion_date_error("Year out of range"))?;
    if !(1..=9999).contains(&new_year_i32) {
        return Err(conversion_date_error("Adding value caused date overflow"));
    }
    let max_day = days_in_month(new_year_i32, new_month0 + 1);
    let day = date.day().min(max_day);
    NaiveDate::from_ymd_opt(new_year_i32, new_month0 + 1, day)
        .ok_or_else(|| conversion_date_error("Invalid date"))
}

pub fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0) {
                29
            } else {
                28
            }
        }
        _ => 30,
    }
}

/// DATEADD(nanosecond): the engine resolution is 100 ns; 1..=49 rounds down and 50..=99 rounds up.
fn ns_to_ticks(nanos: i64) -> i64 {
    nanos.saturating_add(50).div_euclid(100)
}

/// SQL Server `DATEADD(datepart, number, date)`.
pub fn dateadd(part: DatePart, number: i64, val: &SqlValue) -> CasResult<SqlValue> {
    if val.is_null() {
        return Ok(SqlValue::Null);
    }
    match val {
        SqlValue::Time(us) => {
            let delta_us: i128 = match part {
                DatePart::Hour => (number as i128) * (3600 * TICKS_PER_SECOND as i128),
                DatePart::Minute => (number as i128) * (60 * TICKS_PER_SECOND as i128),
                DatePart::Second => (number as i128) * (TICKS_PER_SECOND as i128),
                DatePart::Millisecond => (number as i128) * 10_000,
                DatePart::Microsecond => (number as i128) * 10,
                DatePart::Nanosecond => ns_to_ticks(number) as i128,
                _ => {
                    return Err(CasError::Sql {
                        number: 9810,
                        message: format!("The datepart {:?} is not supported for time.", part),
                    });
                }
            };
            let new_us = ((*us as i128) + delta_us).rem_euclid(TICKS_PER_DAY as i128) as i64;
            Ok(SqlValue::Time(new_us))
        }
        SqlValue::Date(days) => {
            let d = days_to_naive_date(*days)?;
            let new_date = match part {
                DatePart::Year => add_months_clamped(
                    d,
                    number
                        .checked_mul(12)
                        .ok_or_else(|| conversion_date_error("DATEADD overflow"))?,
                )?,
                DatePart::Quarter => add_months_clamped(
                    d,
                    number
                        .checked_mul(3)
                        .ok_or_else(|| conversion_date_error("DATEADD overflow"))?,
                )?,
                DatePart::Month => add_months_clamped(d, number)?,
                DatePart::Day | DatePart::DayOfYear | DatePart::Weekday => {
                    let delta = Duration::try_days(number)
                        .ok_or_else(|| conversion_date_error("DATEADD day overflow"))?;
                    d.checked_add_signed(delta)
                        .ok_or_else(|| conversion_date_error("DATEADD date overflow"))?
                }
                DatePart::Week | DatePart::IsoWeek => {
                    let delta = Duration::try_weeks(number)
                        .ok_or_else(|| conversion_date_error("DATEADD week overflow"))?;
                    d.checked_add_signed(delta)
                        .ok_or_else(|| conversion_date_error("DATEADD date overflow"))?
                }
                _ => {
                    return Err(CasError::Sql {
                        number: 9810,
                        message: format!("The datepart {:?} is not supported for date.", part),
                    });
                }
            };
            if !(1..=9999).contains(&new_date.year()) {
                return Err(conversion_date_error("DATEADD resulted in out-of-range date"));
            }
            Ok(SqlValue::Date(naive_date_to_days(new_date)))
        }
        SqlValue::DateTimeOffset(utc_us, offset_secs) => {
            let dto = dto_to_fixed_datetime(*utc_us, *offset_secs)?;
            let new_local = add_part_to_naive_dt(dto.naive_local(), part, number)?;
            let offset = FixedOffset::east_opt(*offset_secs).unwrap();
            let new_dto = offset.from_local_datetime(&new_local).unwrap();
            let (new_utc_us, off) = fixed_datetime_to_dto(new_dto);
            Ok(SqlValue::DateTimeOffset(new_utc_us, off))
        }
        SqlValue::DateTime(us) => {
            let dt = ticks_to_naive_datetime(*us)?;
            let new_dt = add_part_to_naive_dt(dt, part, number)?;
            Ok(SqlValue::DateTime(naive_datetime_to_ticks(new_dt)))
        }
        SqlValue::String(_) => {
            let (dt, off) = sql_value_to_datetime_parts(val)?;
            let new_dt = add_part_to_naive_dt(dt, part, number)?;
            if let Some(offset_secs) = off {
                let offset = FixedOffset::east_opt(offset_secs).unwrap();
                let new_dto = offset.from_local_datetime(&new_dt).unwrap();
                let (new_utc_us, o) = fixed_datetime_to_dto(new_dto);
                Ok(SqlValue::DateTimeOffset(new_utc_us, o))
            } else {
                Ok(SqlValue::DateTime(naive_datetime_to_ticks(new_dt)))
            }
        }
        _ => Err(conversion_date_error("DATEADD requires a date/time argument")),
    }
}

fn add_part_to_naive_dt(dt: NaiveDateTime, part: DatePart, number: i64) -> CasResult<NaiveDateTime> {
    let checked_add = |delta: Option<Duration>| -> CasResult<NaiveDateTime> {
        let d = delta.ok_or_else(|| conversion_date_error("DATEADD duration overflow"))?;
        dt.checked_add_signed(d)
            .ok_or_else(|| conversion_date_error("DATEADD resulted in out-of-range datetime"))
    };
    let new_dt = match part {
        DatePart::Year => {
            let m = number
                .checked_mul(12)
                .ok_or_else(|| conversion_date_error("DATEADD overflow"))?;
            NaiveDateTime::new(add_months_clamped(dt.date(), m)?, dt.time())
        }
        DatePart::Quarter => {
            let m = number
                .checked_mul(3)
                .ok_or_else(|| conversion_date_error("DATEADD overflow"))?;
            NaiveDateTime::new(add_months_clamped(dt.date(), m)?, dt.time())
        }
        DatePart::Month => NaiveDateTime::new(add_months_clamped(dt.date(), number)?, dt.time()),
        DatePart::Day | DatePart::DayOfYear | DatePart::Weekday => {
            checked_add(Duration::try_days(number))?
        }
        DatePart::Week | DatePart::IsoWeek => checked_add(Duration::try_weeks(number))?,
        DatePart::Hour => checked_add(Duration::try_hours(number))?,
        DatePart::Minute => checked_add(Duration::try_minutes(number))?,
        DatePart::Second => checked_add(Duration::try_seconds(number))?,
        DatePart::Millisecond => checked_add(Duration::try_milliseconds(number))?,
        DatePart::Microsecond => checked_add(Some(Duration::microseconds(number)))?,
        DatePart::Nanosecond => checked_add(Some(Duration::nanoseconds(ns_to_ticks(number) * 100)))?,
        DatePart::TzOffset => {
            return Err(CasError::Sql {
                number: 9810,
                message: "DATEADD does not support tzoffset.".to_string(),
            });
        }
    };
    if !(1..=9999).contains(&new_dt.year()) {
        return Err(conversion_date_error("DATEADD resulted in out-of-range date"));
    }
    Ok(new_dt)
}

/// SQL Server `DATEDIFF` / `DATEDIFF_BIG`: counts datepart boundary crossings from `start` to `end`.
pub fn datediff(part: DatePart, start: &SqlValue, end: &SqlValue) -> CasResult<i64> {
    let utc = |val: &SqlValue| {
        let (dt, offset) = sql_value_to_datetime_parts(val)?;
        dt.checked_sub_signed(Duration::seconds(i64::from(offset.unwrap_or(0))))
            .ok_or_else(|| conversion_date_error("DATEDIFF datetime overflow"))
    };
    let s_dt = utc(start)?;
    let e_dt = utc(end)?;

    let s_days = naive_date_to_days(s_dt.date()) as i64;
    let e_days = naive_date_to_days(e_dt.date()) as i64;

    let diff = match part {
        DatePart::Year => (e_dt.year() as i64) - (s_dt.year() as i64),
        DatePart::Quarter => {
            let sq = (s_dt.year() as i64) * 4 + ((s_dt.month() - 1) / 3) as i64;
            let eq = (e_dt.year() as i64) * 4 + ((e_dt.month() - 1) / 3) as i64;
            eq - sq
        }
        DatePart::Month => {
            let sm = (s_dt.year() as i64) * 12 + (s_dt.month0() as i64);
            let em = (e_dt.year() as i64) * 12 + (e_dt.month0() as i64);
            em - sm
        }
        DatePart::Day | DatePart::DayOfYear | DatePart::Weekday => e_days - s_days,
        DatePart::Week | DatePart::IsoWeek => {
            // SQL Server counts Sunday boundaries (1970-01-01 was Thursday, weekday offset 4 from Sunday)
            // Sunday-aligned week index = (days + 4).div_euclid(7)
            let sw = (s_days + 4).div_euclid(7);
            let ew = (e_days + 4).div_euclid(7);
            ew - sw
        }
        DatePart::Hour => {
            let sh = s_days * 24 + (s_dt.hour() as i64);
            let eh = e_days * 24 + (e_dt.hour() as i64);
            eh - sh
        }
        DatePart::Minute => {
            let sm = s_days * 1440 + (s_dt.hour() as i64) * 60 + (s_dt.minute() as i64);
            let em = e_days * 1440 + (e_dt.hour() as i64) * 60 + (e_dt.minute() as i64);
            em - sm
        }
        DatePart::Second => {
            let ss = s_days * 86_400 + (s_dt.num_seconds_from_midnight() as i64);
            let es = e_days * 86_400 + (e_dt.num_seconds_from_midnight() as i64);
            es - ss
        }
        DatePart::Millisecond => {
            let s_ms = naive_datetime_to_ticks(s_dt).div_euclid(10_000);
            let e_ms = naive_datetime_to_ticks(e_dt).div_euclid(10_000);
            e_ms - s_ms
        }
        DatePart::Microsecond => {
            naive_datetime_to_ticks(e_dt).div_euclid(10) - naive_datetime_to_ticks(s_dt).div_euclid(10)
        }
        DatePart::Nanosecond => (naive_datetime_to_ticks(e_dt) - naive_datetime_to_ticks(s_dt))
            .checked_mul(100)
            .ok_or_else(|| conversion_date_error("DATEDIFF overflow"))?,
        DatePart::TzOffset => {
            return Err(CasError::Sql {
                number: 9810,
                message: "DATEDIFF does not support tzoffset.".to_string(),
            });
        }
    };
    Ok(diff)
}

#[test]
fn datediff_fronteiras_utc() {
    let antes = SqlValue::DateTimeOffset(-1, 7200);
    let depois = SqlValue::DateTimeOffset(0, -10800);
    assert_eq!(datediff(DatePart::Day, &antes, &depois).unwrap(), 1);
    assert_eq!(datediff(DatePart::Nanosecond, &depois, &antes).unwrap(), -100);
    assert_eq!(datediff(DatePart::Hour, &depois, &SqlValue::DateTime(0)).unwrap(), 0);
}

/// SQL Server `DATEPART(datepart, date)`.
pub fn datepart(part: DatePart, val: &SqlValue) -> CasResult<i32> {
    let (dt, tz_off) = sql_value_to_datetime_parts(val)?;
    let v = match part {
        DatePart::Year => dt.year(),
        DatePart::Quarter => ((dt.month() - 1) / 3 + 1) as i32,
        DatePart::Month => dt.month() as i32,
        DatePart::DayOfYear => dt.ordinal() as i32,
        DatePart::Day => dt.day() as i32,
        DatePart::Weekday => {
            // SQL Server default DATEFIRST 7 => Sunday = 1 .. Saturday = 7
            (dt.weekday().num_days_from_sunday() + 1) as i32
        }
        DatePart::Week => {
            // SQL Server week: Jan 1 is always week 1, increments every Sunday
            let jan1 = NaiveDate::from_ymd_opt(dt.year(), 1, 1).unwrap();
            let jan1_dow = jan1.weekday().num_days_from_sunday() as i32; // Sun=0..Sat=6
            let ordinal0 = dt.ordinal0() as i32;
            (ordinal0 + jan1_dow) / 7 + 1
        }
        DatePart::IsoWeek => dt.iso_week().week() as i32,
        DatePart::Hour => dt.hour() as i32,
        DatePart::Minute => dt.minute() as i32,
        DatePart::Second => dt.second() as i32,
        DatePart::Millisecond => (dt.nanosecond() / 1_000_000) as i32,
        DatePart::Microsecond => (dt.nanosecond() / 1_000) as i32,
        DatePart::Nanosecond => dt.nanosecond() as i32,
        DatePart::TzOffset => tz_off.unwrap_or(0) / 60, // minutes
    };
    Ok(v)
}

/// SQL Server `DATENAME(datepart, date)`.
pub fn datename(part: DatePart, val: &SqlValue) -> CasResult<String> {
    let (dt, tz_off) = sql_value_to_datetime_parts(val)?;
    match part {
        DatePart::Month => Ok(month_full_name(dt.month()).to_string()),
        DatePart::Weekday => Ok(weekday_full_name(dt.weekday().num_days_from_sunday()).to_string()),
        DatePart::TzOffset => Ok(format_tz_offset(tz_off.unwrap_or(0))),
        _ => Ok(datepart(part, val)?.to_string()),
    }
}

/// SQL Server `EOMONTH(start_date [, month_to_add])`.
pub fn eomonth(val: &SqlValue, month_offset: i64) -> CasResult<SqlValue> {
    if val.is_null() {
        return Ok(SqlValue::Null);
    }
    let (dt, _) = sql_value_to_datetime_parts(val)?;
    let shifted = add_months_clamped(dt.date(), month_offset)?;
    let last_day = days_in_month(shifted.year(), shifted.month());
    let eom = NaiveDate::from_ymd_opt(shifted.year(), shifted.month(), last_day)
        .ok_or_else(|| conversion_date_error("EOMONTH overflow"))?;
    Ok(SqlValue::Date(naive_date_to_days(eom)))
}

fn month_short_name(m: u32) -> &'static str {
    match m {
        1 => "Jan",
        2 => "Feb",
        3 => "Mar",
        4 => "Apr",
        5 => "May",
        6 => "Jun",
        7 => "Jul",
        8 => "Aug",
        9 => "Sep",
        10 => "Oct",
        11 => "Nov",
        12 => "Dec",
        _ => "Jan",
    }
}

fn month_full_name(m: u32) -> &'static str {
    match m {
        1 => "January",
        2 => "February",
        3 => "March",
        4 => "April",
        5 => "May",
        6 => "June",
        7 => "July",
        8 => "August",
        9 => "September",
        10 => "October",
        11 => "November",
        12 => "December",
        _ => "January",
    }
}

fn weekday_full_name(days_from_sunday: u32) -> &'static str {
    match days_from_sunday {
        0 => "Sunday",
        1 => "Monday",
        2 => "Tuesday",
        3 => "Wednesday",
        4 => "Thursday",
        5 => "Friday",
        6 => "Saturday",
        _ => "Sunday",
    }
}

fn conversion_date_error(msg: &str) -> CasError {
    CasError::Sql {
        number: 241,
        message: msg.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_datetime, parse_time};

    /// Medido no SQL Server 2019: a hora 0 só vale com AM, e de 13 a 23 só com PM (o resto é erro).
    #[test]
    fn hora_zero_com_am_e_hora_24_com_pm() {
        let hora = |s: &str| parse_datetime(s).map(|dt| dt.to_string()).ok();
        assert_eq!(hora("JAN 01 2008 00:00AM").as_deref(), Some("2008-01-01 00:00:00"));
        assert_eq!(hora("JAN 01 2008 13:05PM").as_deref(), Some("2008-01-01 13:05:00"));
        assert_eq!(hora("2008-01-01 00:10:05 AM").as_deref(), Some("2008-01-01 00:10:05"));
        assert_eq!(hora("JAN 01 2008 12:00AM").as_deref(), Some("2008-01-01 00:00:00"));
        for ruim in ["JAN 01 2008 00:00PM", "JAN 01 2008 13:05AM", "AM", "çAM", "24:00PM"] {
            assert_eq!(hora(ruim), None, "{ruim}");
        }
        assert_eq!(parse_time("00:10AM").unwrap().to_string(), "00:10:00");
    }
}
