use cassql_core::{CasError, CasResult};
use cassql_types::datetime::{
    self, fixed_datetime_to_dto, naive_date_to_days, naive_datetime_to_ticks,
    naive_time_to_ticks, sql_value_to_datetime_parts, validate_datetime_range, DatePart,
};
use cassql_types::SqlValue;
use cassql_core::det;
use chrono::{FixedOffset, NaiveDate, NaiveDateTime, NaiveTime, TimeZone};

use crate::{expect_args, expect_args_range};

/// Evaluates SQL Server date/time built-in functions.
pub fn eval_date_func(name: &str, args: &[SqlValue]) -> Option<CasResult<SqlValue>> {
    eval_date_func_ctx(name, args, 7)
}

/// TYP: igual a `eval_date_func`, mas com SET DATEFIRST da sessao (1 = segunda .. 7 = domingo).
pub fn eval_date_func_ctx(name: &str, args: &[SqlValue], date_first: u8) -> Option<CasResult<SqlValue>> {
    if date_first != 7
        && args.len() == 2
        && (name == "DATEPART" || name == "DATENAME")
        && matches!(
            args[0].to_string_repr().trim().to_ascii_lowercase().as_str(),
            "weekday" | "dw" | "w"
        )
    {
        if args[1].is_null() {
            return Some(Ok(SqlValue::Null));
        }
        let sunday1 = match datetime::datepart(DatePart::Weekday, &args[1]) {
            Ok(v) => v,
            Err(e) => return Some(Err(e)),
        };
        // sunday1: Sunday=1..Saturday=7 -> day index from DATEFIRST
        let first = date_first.clamp(1, 7) as i32;
        let sun_based0 = sunday1 - 1; // Sun=0
        let iso0 = (sun_based0 + 6) % 7; // Mon=0
        let v = (iso0 - (first - 1)).rem_euclid(7) + 1;
        return Some(if name == "DATEPART" {
            Ok(SqlValue::I32(v))
        } else {
            datetime::datename(DatePart::Weekday, &args[1]).map(SqlValue::String)
        });
    }
    match name {
        "GETDATE" | "CURRENT_TIMESTAMP" => Some(fn_getdate(args)),
        // SQL Server 2025: CURRENT_DATE = CAST(GETDATE() AS date)
        "CURRENT_DATE" => Some(expect_args("CURRENT_DATE", args, 0).map(|_| {
            SqlValue::Date(naive_date_to_days(det::now_local().date_naive()))
        })),
        "GETUTCDATE" => Some(fn_getutcdate(args)),
        "SYSDATETIME" => Some(fn_sysdatetime(args)),
        "SYSUTCDATETIME" => Some(fn_sysutcdatetime(args)),
        "SYSDATETIMEOFFSET" => Some(fn_sysdatetimeoffset(args)),
        "YEAR" => Some(fn_year(args)),
        "MONTH" => Some(fn_month(args)),
        "DAY" => Some(fn_day(args)),
        "DATEADD" => Some(fn_dateadd(args)),
        "DATEDIFF" => Some(fn_datediff(args, false)),
        "DATEDIFF_BIG" => Some(fn_datediff(args, true)),
        "DATEPART" => Some(fn_datepart(args)),
        "DATENAME" => Some(fn_datename(args)),
        "EOMONTH" => Some(fn_eomonth(args)),
        "DATEFROMPARTS" => Some(fn_datefromparts(args)),
        "DATETIMEFROMPARTS" => Some(fn_datetimefromparts(args)),
        "DATETIME2FROMPARTS" => Some(fn_datetime2fromparts(args)),
        "TIMEFROMPARTS" => Some(fn_timefromparts(args)),
        "ISDATE" => Some(fn_isdate(args)),
        "SWITCHOFFSET" => Some(fn_switchoffset(args)),
        "TODATETIMEOFFSET" => Some(fn_todatetimeoffset(args)),
        "DATETRUNC" => Some(fn_datetrunc(args)),
        "DATE_BUCKET" => Some(fn_date_bucket(args)),
        // TYP:
        "AT_TIME_ZONE" => Some(fn_at_time_zone(args)),
        "DATETIMEOFFSETFROMPARTS" => Some(fn_datetimeoffsetfromparts(args)),
        "SMALLDATETIMEFROMPARTS" => Some(fn_smalldatetimefromparts(args)),
        _ => None,
    }
}

/// Fixed offsets for the Windows time zone names SSMS/EF commonly use (no DST table: ponytail,
/// upgrade to chrono-tz if exact historical offsets are needed).
fn tz_name_offset_secs(name: &str) -> Option<i32> {
    let n = name.trim().to_ascii_lowercase();
    let h = |x: f64| Some((x * 3600.0) as i32);
    match n.as_str() {
        "utc" | "gmt" | "greenwich standard time" | "gmt standard time" | "coordinated universal time" => Some(0),
        "e. south america standard time" | "argentina standard time" | "sa eastern standard time" | "brasilia" => h(-3.0),
        "eastern standard time" | "us eastern standard time" => h(-5.0),
        "central standard time" => h(-6.0),
        "mountain standard time" => h(-7.0),
        "pacific standard time" => h(-8.0),
        "w. europe standard time" | "central europe standard time" | "romance standard time" => h(1.0),
        "gtb standard time" | "e. europe standard time" => h(2.0),
        "russian standard time" | "arab standard time" => h(3.0),
        "india standard time" => h(5.5),
        "china standard time" | "singapore standard time" | "w. australia standard time" => h(8.0),
        "tokyo standard time" => h(9.0),
        "aus eastern standard time" => h(10.0),
        _ => None,
    }
}

/// `expr AT TIME ZONE tz` (parser emits `AT_TIME_ZONE(expr, tz)`).
fn fn_at_time_zone(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("AT_TIME_ZONE", args, 2)?;
    if args[0].is_null() || args[1].is_null() {
        return Ok(SqlValue::Null);
    }
    let tz = args[1].to_string_repr();
    let off = tz_name_offset_secs(&tz).ok_or_else(|| CasError::Sql {
        number: 9820,
        message: format!("The time zone parameter '{}' provided to AT TIME ZONE cannot be recognized.", tz),
    })?;
    match &args[0] {
        // datetimeoffset: same instant, new offset
        SqlValue::DateTimeOffset(us, _) => Ok(SqlValue::DateTimeOffset(*us, off)),
        other => {
            // datetime/datetime2/smalldatetime: the wall-clock time is interpreted in that zone
            let (local, _) = sql_value_to_datetime_parts(other)?;
            let offset = FixedOffset::east_opt(off).unwrap();
            let dto = offset.from_local_datetime(&local).single().ok_or_else(|| CasError::Sql {
                number: 9820,
                message: "Invalid local time for AT TIME ZONE.".into(),
            })?;
            let (utc_us, o) = fixed_datetime_to_dto(dto);
            Ok(SqlValue::DateTimeOffset(utc_us, o))
        }
    }
}

fn fn_smalldatetimefromparts(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("SMALLDATETIMEFROMPARTS", args, 5)?;
    if args.iter().any(|a| a.is_null()) {
        return Ok(SqlValue::Null);
    }
    let n = |i: usize| args[i].to_i64();
    let date = NaiveDate::from_ymd_opt(n(0)? as i32, n(1)? as u32, n(2)? as u32).ok_or_else(|| CasError::Sql {
        number: 289,
        message: "Cannot construct data type smalldatetime, some of the arguments have values which are not valid.".into(),
    })?;
    let time = NaiveTime::from_hms_opt(n(3)? as u32, n(4)? as u32, 0).ok_or_else(|| CasError::Sql {
        number: 289,
        message: "Cannot construct data type smalldatetime, some of the arguments have values which are not valid.".into(),
    })?;
    Ok(SqlValue::DateTime(naive_datetime_to_ticks(NaiveDateTime::new(date, time))))
}

/// `DATETIMEOFFSETFROMPARTS(y,m,d,h,mi,s,fractions,hour_offset,minute_offset,precision)`.
fn fn_datetimeoffsetfromparts(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("DATETIMEOFFSETFROMPARTS", args, 10)?;
    if args.iter().any(|a| a.is_null()) {
        return Ok(SqlValue::Null);
    }
    let n = |i: usize| args[i].to_i64();
    let nanos = fractions_to_nanos(n(6)?, n(9)? as u32)?;
    let date = NaiveDate::from_ymd_opt(n(0)? as i32, n(1)? as u32, n(2)? as u32).ok_or_else(|| CasError::Sql {
        number: 289,
        message: "Cannot construct data type datetimeoffset, some of the arguments have values which are not valid.".into(),
    })?;
    let time = NaiveTime::from_hms_nano_opt(n(3)? as u32, n(4)? as u32, n(5)? as u32, nanos).ok_or_else(|| CasError::Sql {
        number: 289,
        message: "Cannot construct data type datetimeoffset, some of the arguments have values which are not valid.".into(),
    })?;
    // minute_offset takes the sign of hour_offset (SQL Server requires them to agree)
    let (hh, mm) = (n(7)?, n(8)?);
    let off_secs = (hh * 3600 + if hh < 0 { -mm.abs() } else { mm.abs() } * 60) as i32;
    let offset = FixedOffset::east_opt(off_secs).ok_or_else(|| CasError::Sql {
        number: 289,
        message: "Invalid timezone offset.".into(),
    })?;
    let dto = offset
        .from_local_datetime(&NaiveDateTime::new(date, time))
        .single()
        .ok_or_else(|| CasError::Sql { number: 289, message: "Invalid datetimeoffset.".into() })?;
    let (utc_us, o) = fixed_datetime_to_dto(dto);
    Ok(SqlValue::DateTimeOffset(utc_us, o))
}

/// Re-wraps a truncated `NaiveDateTime` in the same temporal type as the input value.
fn rewrap_like(orig: &SqlValue, dt: NaiveDateTime) -> SqlValue {
    match orig {
        SqlValue::Date(_) => SqlValue::Date(naive_date_to_days(dt.date())),
        _ => SqlValue::DateTime(naive_datetime_to_ticks(dt)),
    }
}

/// Deslocamento a preservar no resultado. Entrada Raft antiga mantém o comportamento da 0.2.3.
fn deslocamento_de(v: &SqlValue) -> Option<i32> {
    match v {
        SqlValue::DateTimeOffset(_, off) if !det::is_active() || det::is_raft_sql_v2() => Some(*off),
        _ => None,
    }
}

/// `DATETRUNC(datepart, date)`; week starts on Sunday (DATEFIRST 7, the us_english default).
fn fn_datetrunc(args: &[SqlValue]) -> CasResult<SqlValue> {
    use chrono::{Datelike, Timelike};
    expect_args("DATETRUNC", args, 2)?;
    if args[0].is_null() || args[1].is_null() {
        return Ok(SqlValue::Null);
    }
    let part = DatePart::parse(&args[0].to_string_repr())?;
    let (dt, _) = sql_value_to_datetime_parts(&args[1])?;
    let d = dt.date();
    let at = |d: NaiveDate, h: u32, m: u32, s: u32, us: u32| {
        d.and_hms_micro_opt(h, m, s, us).unwrap_or(dt)
    };
    let out = match part {
        DatePart::Year => at(NaiveDate::from_ymd_opt(d.year(), 1, 1).unwrap_or(d), 0, 0, 0, 0),
        DatePart::Quarter => at(NaiveDate::from_ymd_opt(d.year(), (d.month0() / 3) * 3 + 1, 1).unwrap_or(d), 0, 0, 0, 0),
        DatePart::Month => at(NaiveDate::from_ymd_opt(d.year(), d.month(), 1).unwrap_or(d), 0, 0, 0, 0),
        DatePart::Week => at(d - chrono::Duration::days(d.weekday().num_days_from_sunday() as i64), 0, 0, 0, 0),
        DatePart::IsoWeek => at(d - chrono::Duration::days(d.weekday().num_days_from_monday() as i64), 0, 0, 0, 0),
        DatePart::DayOfYear | DatePart::Day => at(d, 0, 0, 0, 0),
        DatePart::Hour => at(d, dt.hour(), 0, 0, 0),
        DatePart::Minute => at(d, dt.hour(), dt.minute(), 0, 0),
        DatePart::Second => at(d, dt.hour(), dt.minute(), dt.second(), 0),
        DatePart::Millisecond => at(d, dt.hour(), dt.minute(), dt.second(), dt.nanosecond() / 1_000_000 * 1000),
        DatePart::Microsecond => at(d, dt.hour(), dt.minute(), dt.second(), dt.nanosecond() / 1000),
        _ => {
            return Err(CasError::Sql {
                number: 9810,
                message: format!("The datepart {:?} is not supported by date function datetrunc.", part),
            })
        }
    };
    if let Some(off) = deslocamento_de(&args[1]) {
        let utc = out - chrono::Duration::seconds(i64::from(off));
        return Ok(SqlValue::DateTimeOffset(naive_datetime_to_ticks(utc), off));
    }
    Ok(rewrap_like(&args[1], out))
}

/// `DATE_BUCKET(datepart, number, date [, origin])`; default origin 1900-01-01 (a Monday).
fn fn_date_bucket(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args_range("DATE_BUCKET", args, 3, 4)?;
    if args.iter().any(|a| a.is_null()) {
        return Ok(SqlValue::Null);
    }
    let part = DatePart::parse(&args[0].to_string_repr())?;
    let n = args[1].to_i64()?;
    if n <= 0 {
        return Err(CasError::Sql {
            number: 9815,
            message: "Invalid bucket width value passed to date_bucket function. Only positive values are allowed.".to_string(),
        });
    }
    let origin = if args.len() == 4 {
        args[3].clone()
    } else {
        SqlValue::DateTime(naive_datetime_to_ticks(
            NaiveDate::from_ymd_opt(1900, 1, 1).unwrap().and_hms_opt(0, 0, 0).unwrap(),
        ))
    };
    // datetimeoffset conta em UTC: origem e data viram DateTime UTC
    let off = deslocamento_de(&args[2]);
    let em_utc = |v: &SqlValue| -> CasResult<SqlValue> {
        let (dt, o) = sql_value_to_datetime_parts(v)?;
        Ok(SqlValue::DateTime(naive_datetime_to_ticks(dt - chrono::Duration::seconds(i64::from(o.unwrap_or(0))))))
    };
    let (origin, valor) = match off {
        Some(_) => (em_utc(&origin)?, em_utc(&args[2])?),
        None => (origin, args[2].clone()),
    };
    let inicio = sql_value_to_datetime_parts(&origin)?.0;
    let data = sql_value_to_datetime_parts(&valor)?.0;
    let diff = datetime::datediff(part, &rewrap_like(&origin, inicio), &rewrap_like(&valor, data))?;
    // floor division so dates before the origin land in an earlier bucket
    let buckets = diff.div_euclid(n);
    let mut res = datetime::dateadd(part, buckets * n, &origin)?;
    // DATEDIFF counts boundaries crossed, so the candidate may overshoot the value by one bucket
    if sql_value_to_datetime_parts(&res)?.0 > data {
        res = datetime::dateadd(part, (buckets - 1) * n, &origin)?;
    }
    match (&args[2], res, off) {
        (SqlValue::Date(_), SqlValue::DateTime(us), _) => {
            Ok(SqlValue::Date(naive_date_to_days(datetime::ticks_to_naive_datetime(us)?.date())))
        }
        (_, SqlValue::DateTime(us), Some(off)) => Ok(SqlValue::DateTimeOffset(us, off)),
        (_, r, _) => Ok(r),
    }
}

fn fn_getdate(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("GETDATE", args, 0)?;
    let now = det::now_local().naive_local();
    Ok(SqlValue::DateTime(naive_datetime_to_ticks(now)))
}

fn fn_getutcdate(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("GETUTCDATE", args, 0)?;
    let now = det::now_utc().naive_utc();
    Ok(SqlValue::DateTime(naive_datetime_to_ticks(now)))
}

fn fn_sysdatetime(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("SYSDATETIME", args, 0)?;
    let now = det::now_local().naive_local();
    Ok(SqlValue::DateTime(naive_datetime_to_ticks(now)))
}

fn fn_sysutcdatetime(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("SYSUTCDATETIME", args, 0)?;
    let now = det::now_utc().naive_utc();
    Ok(SqlValue::DateTime(naive_datetime_to_ticks(now)))
}

fn fn_sysdatetimeoffset(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("SYSDATETIMEOFFSET", args, 0)?;
    let now = det::now_local();
    let (utc_us, off) = fixed_datetime_to_dto(now);
    Ok(SqlValue::DateTimeOffset(utc_us, off))
}

fn fn_year(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("YEAR", args, 1)?;
    if args[0].is_null() {
        return Ok(SqlValue::Null);
    }
    Ok(SqlValue::I32(datetime::datepart(DatePart::Year, &args[0])?))
}

fn fn_month(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("MONTH", args, 1)?;
    if args[0].is_null() {
        return Ok(SqlValue::Null);
    }
    Ok(SqlValue::I32(datetime::datepart(DatePart::Month, &args[0])?))
}

fn fn_day(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("DAY", args, 1)?;
    if args[0].is_null() {
        return Ok(SqlValue::Null);
    }
    Ok(SqlValue::I32(datetime::datepart(DatePart::Day, &args[0])?))
}

fn fn_dateadd(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("DATEADD", args, 3)?;
    if args[0].is_null() || args[1].is_null() || args[2].is_null() {
        return Ok(SqlValue::Null);
    }
    let part = DatePart::parse(&args[0].to_string_repr())?;
    // SQL Server 2025: number é bigint (fora dele, 8115 de to_i64).
    let number = args[1].to_i64()?;
    // ponytail: o valor não distingue datetime de datetime2; DateTime e literal string são anunciados como 'datetime'.
    let type_name = match &args[2] {
        // erro de conversão do literal continua 241. O literal "must resolve to a datetime" (Learn: DATEADD): fora de
        // 1753..9999 é 242 ANTES da soma (`DATEADD(day, 1, '1752-12-31')` passava porque só o resultado era conferido).
        SqlValue::String(_) => match sql_value_to_datetime_parts(&args[2])? {
            (_, Some(_)) => "datetimeoffset",
            (dt, None) => {
                validate_datetime_range(dt).map_err(|_| CasError::Sql {
                    number: 242,
                    message: "The conversion of a varchar data type to a datetime data type resulted in an out-of-range value.".into(),
                })?;
                "datetime"
            }
        },
        SqlValue::Date(_) => "date",
        SqlValue::DateTime(_) => "datetime",
        SqlValue::DateTimeOffset(..) => "datetimeoffset",
        _ => return datetime::dateadd(part, number, &args[2]),
    };
    let overflow = || CasError::Sql {
        number: 517,
        message: format!("Adding a value to a '{}' column caused an overflow.", type_name),
    };
    let res = datetime::dateadd(part, number, &args[2]).map_err(|e| match e {
        CasError::Sql { number: 241, .. } => overflow(),
        other => other,
    })?;
    // Literal string vira datetime (1753-01-01 .. 9999-12-31).
    if let (SqlValue::String(_), SqlValue::DateTime(t)) = (&args[2], &res) {
        validate_datetime_range(datetime::ticks_to_naive_datetime(*t)?).map_err(|_| overflow())?;
    }
    Ok(res)
}

fn fn_datediff(args: &[SqlValue], big: bool) -> CasResult<SqlValue> {
    let fname = if big { "DATEDIFF_BIG" } else { "DATEDIFF" };
    expect_args(fname, args, 3)?;
    if args[0].is_null() || args[1].is_null() || args[2].is_null() {
        return Ok(SqlValue::Null);
    }
    let part = DatePart::parse(&args[0].to_string_repr())?;
    let diff = datetime::datediff(part, &args[1], &args[2])?;
    if big {
        Ok(SqlValue::I64(diff))
    } else {
        let i = i32::try_from(diff).map_err(|_| CasError::Sql {
            number: 535,
            message: "The datediff function resulted in an overflow. Use DATEDIFF_BIG.".to_string(),
        })?;
        Ok(SqlValue::I32(i))
    }
}

#[test]
fn datediff_mesmo_instante() {
    let args = [
        SqlValue::String("hour".into()),
        SqlValue::String("2024-06-15 12:00:00 +02:00".into()),
        SqlValue::String("2024-06-15 05:00:00 -05:00".into()),
    ];
    assert_eq!(eval_date_func("DATEDIFF", &args).unwrap().unwrap(), SqlValue::I32(0));
    assert_eq!(eval_date_func("DATEDIFF_BIG", &args).unwrap().unwrap(), SqlValue::I64(0));
}

#[test]
fn datediff_preserva_horario_local_do_date_bucket() {
    let args = [
        SqlValue::String("hour".into()),
        SqlValue::I32(1),
        SqlValue::String("2024-06-15 12:00:00 +02:00".into()),
    ];
    assert_eq!(fn_date_bucket(&args).unwrap().to_string_repr(), "2024-06-15 12:00:00");
}

#[test]
fn datetrunc_e_date_bucket_mantem_resultado_antigo_em_entrada_raft_antiga() {
    let dia = NaiveDate::from_ymd_opt(2026, 1, 2).unwrap();
    let ticks = |h, m, s| naive_datetime_to_ticks(dia.and_hms_opt(h, m, s).unwrap());
    let dto = SqlValue::DateTimeOffset(ticks(11, 35, 10), 10800);
    let trunc = [SqlValue::String("day".into()), dto.clone()];
    let bucket = [SqlValue::String("day".into()), SqlValue::I32(1), dto];
    let calcula = || [fn_datetrunc(&trunc).unwrap(), fn_date_bucket(&bucket).unwrap()];
    det::scope(det::DetSeed::fresh(), || {
        let meia_noite = SqlValue::DateTime(ticks(0, 0, 0));
        assert_eq!(calcula(), [meia_noite.clone(), meia_noite]);
        det::raft_sql_v2_scope(1, || {
            let trunc_utc = (dia.pred_opt().unwrap()).and_hms_opt(21, 0, 0).unwrap();
            assert_eq!(calcula(), [
                SqlValue::DateTimeOffset(naive_datetime_to_ticks(trunc_utc), 10800),
                SqlValue::DateTimeOffset(ticks(0, 0, 0), 10800),
            ]);
        });
    });
}

fn fn_datepart(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("DATEPART", args, 2)?;
    if args[0].is_null() || args[1].is_null() {
        return Ok(SqlValue::Null);
    }
    let part = DatePart::parse(&args[0].to_string_repr())?;
    Ok(SqlValue::I32(datetime::datepart(part, &args[1])?))
}

fn fn_datename(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("DATENAME", args, 2)?;
    if args[0].is_null() || args[1].is_null() {
        return Ok(SqlValue::Null);
    }
    let part = DatePart::parse(&args[0].to_string_repr())?;
    Ok(SqlValue::String(datetime::datename(part, &args[1])?))
}

fn fn_eomonth(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args_range("EOMONTH", args, 1, 2)?;
    if args[0].is_null() {
        return Ok(SqlValue::Null);
    }
    let offset = if args.len() == 2 {
        if args[1].is_null() {
            return Ok(SqlValue::Null);
        }
        args[1].to_i64()?
    } else {
        0
    };
    datetime::eomonth(&args[0], offset)
}

fn fn_datefromparts(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("DATEFROMPARTS", args, 3)?;
    if args.iter().any(|a| a.is_null()) {
        return Ok(SqlValue::Null);
    }
    let y = args[0].to_i64()? as i32;
    let m = args[1].to_i64()? as u32;
    let d = args[2].to_i64()? as u32;
    let date = NaiveDate::from_ymd_opt(y, m, d).ok_or_else(|| CasError::Sql {
        number: 289,
        message: format!("Cannot construct data type date from ({}, {}, {}).", y, m, d),
    })?;
    Ok(SqlValue::Date(naive_date_to_days(date)))
}

fn fn_datetimefromparts(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("DATETIMEFROMPARTS", args, 7)?;
    if args.iter().any(|a| a.is_null()) {
        return Ok(SqlValue::Null);
    }
    let y = args[0].to_i64()? as i32;
    let m = args[1].to_i64()? as u32;
    let d = args[2].to_i64()? as u32;
    let h = args[3].to_i64()? as u32;
    let mi = args[4].to_i64()? as u32;
    let s = args[5].to_i64()? as u32;
    let ms = args[6].to_i64()?;
    if !(0..=999).contains(&ms) {
        return Err(CasError::Sql {
            number: 289,
            message: "Invalid millisecond value for DATETIMEFROMPARTS.".to_string(),
        });
    }
    let date = NaiveDate::from_ymd_opt(y, m, d).ok_or_else(|| CasError::Sql {
        number: 289,
        message: "Invalid date arguments for DATETIMEFROMPARTS.".to_string(),
    })?;
    let time = NaiveTime::from_hms_milli_opt(h, mi, s, ms as u32).ok_or_else(|| CasError::Sql {
        number: 289,
        message: "Invalid time arguments for DATETIMEFROMPARTS.".to_string(),
    })?;
    let dt = NaiveDateTime::new(date, time);
    validate_datetime_range(dt)?;
    Ok(SqlValue::DateTime(naive_datetime_to_ticks(dt)))
}

fn fn_datetime2fromparts(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("DATETIME2FROMPARTS", args, 8)?;
    if args.iter().any(|a| a.is_null()) {
        return Ok(SqlValue::Null);
    }
    let y = args[0].to_i64()? as i32;
    let m = args[1].to_i64()? as u32;
    let d = args[2].to_i64()? as u32;
    let h = args[3].to_i64()? as u32;
    let mi = args[4].to_i64()? as u32;
    let s = args[5].to_i64()? as u32;
    let fractions = args[6].to_i64()?;
    let precision = args[7].to_i64()?;
    if !(0..=7).contains(&precision) {
        return Err(CasError::Sql {
            number: 289,
            message: "Precision for DATETIME2FROMPARTS must be between 0 and 7.".to_string(),
        });
    }
    let nanos = fractions_to_nanos(fractions, precision as u32)?;
    let date = NaiveDate::from_ymd_opt(y, m, d).ok_or_else(|| CasError::Sql {
        number: 289,
        message: "Invalid date arguments for DATETIME2FROMPARTS.".to_string(),
    })?;
    let time = NaiveTime::from_hms_nano_opt(h, mi, s, nanos).ok_or_else(|| CasError::Sql {
        number: 289,
        message: "Invalid time arguments for DATETIME2FROMPARTS.".to_string(),
    })?;
    let dt = NaiveDateTime::new(date, time);
    Ok(SqlValue::DateTime(naive_datetime_to_ticks(dt)))
}

fn fn_timefromparts(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("TIMEFROMPARTS", args, 5)?;
    if args.iter().any(|a| a.is_null()) {
        return Ok(SqlValue::Null);
    }
    let h = args[0].to_i64()? as u32;
    let mi = args[1].to_i64()? as u32;
    let s = args[2].to_i64()? as u32;
    let fractions = args[3].to_i64()?;
    let precision = args[4].to_i64()?;
    if !(0..=7).contains(&precision) {
        return Err(CasError::Sql {
            number: 289,
            message: "Precision for TIMEFROMPARTS must be between 0 and 7.".to_string(),
        });
    }
    let nanos = fractions_to_nanos(fractions, precision as u32)?;
    let time = NaiveTime::from_hms_nano_opt(h, mi, s, nanos).ok_or_else(|| CasError::Sql {
        number: 289,
        message: "Invalid time arguments for TIMEFROMPARTS.".to_string(),
    })?;
    Ok(SqlValue::Time(naive_time_to_ticks(time)))
}

fn fractions_to_nanos(fractions: i64, precision: u32) -> CasResult<u32> {
    if precision == 0 {
        if fractions != 0 {
            return Err(CasError::Sql {
                number: 289,
                message: "Fractions must be 0 when precision is 0.".to_string(),
            });
        }
        return Ok(0);
    }
    let max_frac = 10_i64.pow(precision) - 1;
    if fractions < 0 || fractions > max_frac {
        return Err(CasError::Sql {
            number: 289,
            message: format!(
                "Fractions {} out of range for precision {}.",
                fractions, precision
            ),
        });
    }
    let factor = 10_i64.pow(9 - precision);
    Ok((fractions * factor) as u32)
}

fn fn_isdate(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("ISDATE", args, 1)?;
    let ok = match &args[0] {
        SqlValue::Null => false,
        SqlValue::Date(_) | SqlValue::Time(_) | SqlValue::DateTime(_) | SqlValue::DateTimeOffset(_, _) => true,
        SqlValue::String(s) => {
            datetime::parse_datetime(s).is_ok()
                || datetime::parse_time(s).is_ok()
                || datetime::parse_datetimeoffset(s).is_ok()
        }
        _ => false,
    };
    Ok(SqlValue::I32(if ok { 1 } else { 0 }))
}

/// Parses a timezone argument (either `"+HH:MM"`/`"-HH:MM"` string or integer offset minutes).
fn parse_tz_arg(val: &SqlValue) -> CasResult<i32> {
    match val {
        SqlValue::String(s) => {
            let t = s.trim();
            if t.eq_ignore_ascii_case("Z") {
                return Ok(0);
            }
            let (sign, rest) = if let Some(r) = t.strip_prefix('+') {
                (1_i32, r)
            } else if let Some(r) = t.strip_prefix('-') {
                (-1_i32, r)
            } else {
                return Err(CasError::Sql {
                    number: 9809,
                    message: format!("Invalid timezone offset string '{}'.", s),
                });
            };
            let (h_str, m_str) = rest.split_once(':').ok_or_else(|| CasError::Sql {
                number: 9809,
                message: format!("Invalid timezone offset string '{}'.", s),
            })?;
            let hours: i32 = h_str.parse().map_err(|_| CasError::Sql {
                number: 9809,
                message: format!("Invalid timezone hours in '{}'.", s),
            })?;
            let mins: i32 = m_str.parse().map_err(|_| CasError::Sql {
                number: 9809,
                message: format!("Invalid timezone minutes in '{}'.", s),
            })?;
            if hours > 14 || mins >= 60 || (hours == 14 && mins > 0) {
                return Err(CasError::Sql {
                    number: 9809,
                    message: format!("Timezone offset '{}' out of range (-14:00..+14:00).", s),
                });
            }
            Ok(sign * (hours * 3600 + mins * 60))
        }
        other => {
            let mins = other.to_i64()? as i32;
            if !(-840..=840).contains(&mins) {
                return Err(CasError::Sql {
                    number: 9809,
                    message: format!("Timezone offset {} minutes out of range (-840..+840).", mins),
                });
            }
            Ok(mins * 60)
        }
    }
}

/// SQL Server `SWITCHOFFSET(datetimeoffset, time_zone)`: changes timezone preserving UTC instant.
fn fn_switchoffset(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("SWITCHOFFSET", args, 2)?;
    if args[0].is_null() || args[1].is_null() {
        return Ok(SqlValue::Null);
    }
    let new_offset_secs = parse_tz_arg(&args[1])?;
    let utc_us = match &args[0] {
        SqlValue::DateTimeOffset(us, _) => *us,
        SqlValue::DateTime(us) => *us,
        SqlValue::String(s) => {
            let dto = datetime::parse_datetimeoffset(s)?;
            fixed_datetime_to_dto(dto).0
        }
        _ => {
            let (dt, _) = sql_value_to_datetime_parts(&args[0])?;
            naive_datetime_to_ticks(dt)
        }
    };
    Ok(SqlValue::DateTimeOffset(utc_us, new_offset_secs))
}

/// SQL Server `TODATETIMEOFFSET(expression, time_zone)`: attaches offset keeping wall-clock time.
fn fn_todatetimeoffset(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("TODATETIMEOFFSET", args, 2)?;
    if args[0].is_null() || args[1].is_null() {
        return Ok(SqlValue::Null);
    }
    let offset_secs = parse_tz_arg(&args[1])?;
    let (local_dt, _) = sql_value_to_datetime_parts(&args[0])?;
    let offset = FixedOffset::east_opt(offset_secs).ok_or_else(|| CasError::Sql {
        number: 9809,
        message: "Invalid timezone offset".to_string(),
    })?;
    let dto = offset.from_local_datetime(&local_dt).unwrap();
    let (utc_us, off) = fixed_datetime_to_dto(dto);
    Ok(SqlValue::DateTimeOffset(utc_us, off))
}
