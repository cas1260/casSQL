use cassql_core::{CasError, CasResult};
use cassql_types::{cast, divide_by_zero_error, overflow_error, SqlDecimal, SqlType, SqlValue};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

use crate::{expect_args, expect_args_range};

/// Evaluates SQL Server mathematical built-in functions.
pub fn eval_math_func(name: &str, args: &[SqlValue]) -> Option<CasResult<SqlValue>> {
    match name {
        "ABS" => Some(fn_abs(args)),
        "CEILING" => Some(fn_ceiling(args)),
        "FLOOR" => Some(fn_floor(args)),
        "ROUND" => Some(fn_round(args)),
        "POWER" => Some(fn_power(args)),
        "SQRT" => Some(fn_sqrt(args)),
        "SQUARE" => Some(fn_square(args)),
        "SIGN" => Some(fn_sign(args)),
        "RAND" => Some(fn_rand(args)),
        "LOG" => Some(fn_log(args)),
        "LOG10" => Some(fn_log10(args)),
        "EXP" => Some(fn_exp(args)),
        "PI" => Some(fn_pi(args)),
        "SIN" => Some(fn_sin(args)),
        "COS" => Some(fn_cos(args)),
        "TAN" => Some(fn_tan(args)),
        "ASIN" => Some(fn_asin(args)),
        "ACOS" => Some(fn_acos(args)),
        "ATAN" => Some(fn_atan(args)),
        "ATN2" => Some(fn_atn2(args)),
        "RADIANS" => Some(fn_radians(args)),
        "DEGREES" => Some(fn_degrees(args)),
        _ => None,
    }
}

fn domain_error(msg: &str) -> CasError {
    CasError::Sql {
        number: 3623,
        message: format!("An invalid floating point operation occurred: {}", msg),
    }
}

fn fn_abs(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("ABS", args, 1)?;
    match &args[0] {
        SqlValue::Null => Ok(SqlValue::Null),
        SqlValue::I8(v) => Ok(SqlValue::I8(*v)),
        SqlValue::I16(v) => v
            .checked_abs()
            .map(SqlValue::I16)
            .ok_or_else(|| overflow_error("smallint")),
        SqlValue::I32(v) => v
            .checked_abs()
            .map(SqlValue::I32)
            .ok_or_else(|| overflow_error("int")),
        SqlValue::I64(v) => v
            .checked_abs()
            .map(SqlValue::I64)
            .ok_or_else(|| overflow_error("bigint")),
        SqlValue::F32(v) => Ok(SqlValue::F32(v.abs())),
        SqlValue::F64(v) => Ok(SqlValue::F64(v.abs())),
        SqlValue::Decimal { value, scale } => {
            let d = SqlDecimal::from_value_scale(*value, *scale)?;
            Ok(d.abs()?.to_sql_value())
        }
        other => Ok(SqlValue::F64(other.to_f64()?.abs())),
    }
}

fn fn_ceiling(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("CEILING", args, 1)?;
    match &args[0] {
        SqlValue::Null => Ok(SqlValue::Null),
        SqlValue::I8(v) => Ok(SqlValue::I8(*v)),
        SqlValue::I16(v) => Ok(SqlValue::I16(*v)),
        SqlValue::I32(v) => Ok(SqlValue::I32(*v)),
        SqlValue::I64(v) => Ok(SqlValue::I64(*v)),
        SqlValue::F32(v) => Ok(SqlValue::F64((*v as f64).ceil())),
        SqlValue::F64(v) => Ok(SqlValue::F64(v.ceil())),
        SqlValue::Decimal { value, scale } => {
            if *scale == 0 {
                return Ok(SqlValue::Decimal {
                    value: *value,
                    scale: 0,
                });
            }
            let div = 10_i128
                .checked_pow(*scale as u32)
                .ok_or_else(|| overflow_error("numeric"))?;
            let q = value / div;
            let r = value % div;
            let ceil_val = if r > 0 {
                q.checked_add(1).ok_or_else(|| overflow_error("numeric"))?
            } else {
                q
            };
            Ok(SqlValue::Decimal {
                value: ceil_val,
                scale: 0,
            })
        }
        other => Ok(SqlValue::F64(other.to_f64()?.ceil())),
    }
}

fn fn_floor(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("FLOOR", args, 1)?;
    match &args[0] {
        SqlValue::Null => Ok(SqlValue::Null),
        SqlValue::I8(v) => Ok(SqlValue::I8(*v)),
        SqlValue::I16(v) => Ok(SqlValue::I16(*v)),
        SqlValue::I32(v) => Ok(SqlValue::I32(*v)),
        SqlValue::I64(v) => Ok(SqlValue::I64(*v)),
        SqlValue::F32(v) => Ok(SqlValue::F64((*v as f64).floor())),
        SqlValue::F64(v) => Ok(SqlValue::F64(v.floor())),
        SqlValue::Decimal { value, scale } => {
            if *scale == 0 {
                return Ok(SqlValue::Decimal {
                    value: *value,
                    scale: 0,
                });
            }
            let div = 10_i128
                .checked_pow(*scale as u32)
                .ok_or_else(|| overflow_error("numeric"))?;
            let q = value / div;
            let r = value % div;
            let floor_val = if r < 0 {
                q.checked_sub(1).ok_or_else(|| overflow_error("numeric"))?
            } else {
                q
            };
            Ok(SqlValue::Decimal {
                value: floor_val,
                scale: 0,
            })
        }
        other => Ok(SqlValue::F64(other.to_f64()?.floor())),
    }
}

/// SQL Server `ROUND(numeric_expression, length [, function])`.
/// If `function` is omitted or 0 -> round half-away-from-zero; if non-zero -> truncate towards zero.
fn fn_round(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args_range("ROUND", args, 2, 3)?;
    if args[0].is_null() || args[1].is_null() {
        return Ok(SqlValue::Null);
    }
    let length = args[1].to_i64()? as i32;
    let truncate = if args.len() == 3 {
        if args[2].is_null() {
            return Ok(SqlValue::Null);
        }
        args[2].to_i64()? != 0
    } else {
        false
    };

    match &args[0] {
        SqlValue::Decimal { value, scale } => {
            let d = SqlDecimal::from_value_scale(*value, *scale)?;
            let res = if truncate {
                d.truncate(length)?
            } else {
                d.round(length)?
            };
            Ok(res.to_sql_value())
        }
        SqlValue::I8(_) | SqlValue::I16(_) | SqlValue::I32(_) | SqlValue::I64(_) => {
            let iv = args[0].to_i64()?;
            if length >= 0 {
                return Ok(args[0].clone());
            }
            let d = SqlDecimal::from_i64(iv);
            let res = if truncate {
                d.truncate(length)?
            } else {
                d.round(length)?
            };
            let out = res.to_i64_truncated()?;
            match &args[0] {
                SqlValue::I8(_) => Ok(SqlValue::I8(
                    u8::try_from(out).map_err(|_| overflow_error("tinyint"))? as i8,
                )),
                SqlValue::I16(_) => Ok(SqlValue::I16(
                    i16::try_from(out).map_err(|_| overflow_error("smallint"))?,
                )),
                SqlValue::I32(_) => Ok(SqlValue::I32(
                    i32::try_from(out).map_err(|_| overflow_error("int"))?,
                )),
                _ => Ok(SqlValue::I64(out)),
            }
        }
        other => {
            let f = other.to_f64()?;
            let factor = 10_f64.powi(length);
            let res = if truncate {
                (f * factor).trunc() / factor
            } else {
                (f * factor).round() / factor
            };
            // Avoid -0.0
            let clean = if res == 0.0 { 0.0 } else { res };
            Ok(SqlValue::F64(clean))
        }
    }
}

fn fn_power(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("POWER", args, 2)?;
    if args[0].is_null() || args[1].is_null() {
        return Ok(SqlValue::Null);
    }
    let target = match args[0] {
        SqlValue::I8(_) | SqlValue::I16(_) | SqlValue::I32(_) => SqlType::Int,
        SqlValue::I64(_) => SqlType::BigInt,
        SqlValue::Decimal { scale, .. } => SqlType::Decimal { precision: 38, scale },
        _ => SqlType::Float { n: 53 },
    };
    if matches!(target, SqlType::Int | SqlType::BigInt)
        && matches!(args[1], SqlValue::I8(_) | SqlValue::I16(_) | SqlValue::I32(_) | SqlValue::I64(_))
    {
        let base = args[0].to_i64()?;
        let exponent = args[1].to_i64()?;
        let value = match base {
            0 if exponent < 0 => return Err(divide_by_zero_error()),
            -1 => if exponent % 2 == 0 { 1 } else { -1 },
            1 => 1,
            _ if exponent < 0 => 0,
            _ => base.checked_pow(exponent.min(64) as u32).ok_or_else(|| {
                overflow_error(if matches!(target, SqlType::BigInt) { "bigint" } else { "int" })
            })?,
        };
        return cast(&SqlValue::I64(value), &target);
    }
    let base = args[0].to_f64()?;
    let exp = args[1].to_f64()?;
    let res = base.powf(exp);
    if res.is_nan() {
        return Err(domain_error("POWER domain error"));
    }
    if !res.is_finite() {
        return Err(overflow_error("float"));
    }
    cast(&SqlValue::F64(res), &target)
}

#[test]
fn power_tipo_da_base() {
    use SqlValue::{Decimal, F64, I16, I32, I64};
    let power = |base, exp| eval_math_func("POWER", &[base, exp]).unwrap();
    assert_eq!(power(I32(2), I32(-1)).unwrap(), I32(0));
    assert_eq!(power(I16(2), F64(-1.0)).unwrap(), I32(0));
    assert_eq!(power(I64(-1), I64(i64::MAX)).unwrap(), I64(-1));
    assert_eq!(power(I64(2), I32(32)).unwrap(), I64(1 << 32));
    assert_eq!(power(F64(2.0), I32(-1)).unwrap(), F64(0.5));
    assert_eq!(power(Decimal { value: 20, scale: 1 }, I32(-1)).unwrap(), Decimal { value: 5, scale: 1 });
    assert!(matches!(power(I32(2), I32(31)), Err(CasError::Sql { number: 8115, .. })));
    assert!(matches!(power(I64(2), I32(63)), Err(CasError::Sql { number: 8115, .. })));
}

fn fn_sqrt(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("SQRT", args, 1)?;
    if args[0].is_null() {
        return Ok(SqlValue::Null);
    }
    let x = args[0].to_f64()?;
    if x < 0.0 {
        return Err(domain_error("SQRT of negative number"));
    }
    Ok(SqlValue::F64(x.sqrt()))
}

fn fn_square(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("SQUARE", args, 1)?;
    if args[0].is_null() {
        return Ok(SqlValue::Null);
    }
    let x = args[0].to_f64()?;
    let res = x * x;
    if !res.is_finite() {
        return Err(overflow_error("float"));
    }
    Ok(SqlValue::F64(res))
}

fn fn_sign(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("SIGN", args, 1)?;
    match &args[0] {
        SqlValue::Null => Ok(SqlValue::Null),
        SqlValue::I8(v) => Ok(SqlValue::I32((*v != 0) as i32)),
        SqlValue::I16(v) => Ok(SqlValue::I32(v.signum() as i32)),
        SqlValue::I32(v) => Ok(SqlValue::I32(v.signum())),
        SqlValue::I64(v) => Ok(SqlValue::I64(v.signum())),
        SqlValue::Decimal { value, .. } => {
            let s = value.signum();
            Ok(SqlValue::Decimal { value: s, scale: 0 })
        }
        other => {
            let x = other.to_f64()?;
            let s = if x > 0.0 {
                1.0
            } else if x < 0.0 {
                -1.0
            } else {
                0.0
            };
            Ok(SqlValue::F64(s))
        }
    }
}

fn fn_rand(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args_range("RAND", args, 0, 1)?;
    if args.is_empty() {
        let v = cassql_core::det::random_f64();
        return Ok(SqlValue::F64(v));
    }
    if args[0].is_null() {
        return Ok(SqlValue::Null);
    }
    let seed = args[0].to_i64()? as u64;
    let mut rng = StdRng::seed_from_u64(seed);
    Ok(SqlValue::F64(rng.gen::<f64>()))
}

fn fn_log(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args_range("LOG", args, 1, 2)?;
    if args.iter().any(|a| a.is_null()) {
        return Ok(SqlValue::Null);
    }
    let x = args[0].to_f64()?;
    if x <= 0.0 {
        return Err(domain_error("LOG argument must be positive"));
    }
    if args.len() == 2 {
        let base = args[1].to_f64()?;
        if base <= 0.0 || (base - 1.0).abs() < f64::EPSILON {
            return Err(domain_error("LOG base must be positive and not equal to 1"));
        }
        Ok(SqlValue::F64(x.log(base)))
    } else {
        Ok(SqlValue::F64(x.ln()))
    }
}

fn fn_log10(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("LOG10", args, 1)?;
    if args[0].is_null() {
        return Ok(SqlValue::Null);
    }
    let x = args[0].to_f64()?;
    if x <= 0.0 {
        return Err(domain_error("LOG10 argument must be positive"));
    }
    Ok(SqlValue::F64(x.log10()))
}

fn fn_exp(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("EXP", args, 1)?;
    if args[0].is_null() {
        return Ok(SqlValue::Null);
    }
    let x = args[0].to_f64()?;
    let res = x.exp();
    if !res.is_finite() {
        return Err(overflow_error("float"));
    }
    Ok(SqlValue::F64(res))
}

fn fn_pi(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("PI", args, 0)?;
    Ok(SqlValue::F64(std::f64::consts::PI))
}

fn fn_sin(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("SIN", args, 1)?;
    if args[0].is_null() {
        return Ok(SqlValue::Null);
    }
    Ok(SqlValue::F64(args[0].to_f64()?.sin()))
}

fn fn_cos(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("COS", args, 1)?;
    if args[0].is_null() {
        return Ok(SqlValue::Null);
    }
    Ok(SqlValue::F64(args[0].to_f64()?.cos()))
}

fn fn_tan(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("TAN", args, 1)?;
    if args[0].is_null() {
        return Ok(SqlValue::Null);
    }
    Ok(SqlValue::F64(args[0].to_f64()?.tan()))
}

fn fn_asin(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("ASIN", args, 1)?;
    if args[0].is_null() {
        return Ok(SqlValue::Null);
    }
    let x = args[0].to_f64()?;
    if !(-1.0..=1.0).contains(&x) {
        return Err(domain_error("ASIN domain is [-1, 1]"));
    }
    Ok(SqlValue::F64(x.asin()))
}

fn fn_acos(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("ACOS", args, 1)?;
    if args[0].is_null() {
        return Ok(SqlValue::Null);
    }
    let x = args[0].to_f64()?;
    if !(-1.0..=1.0).contains(&x) {
        return Err(domain_error("ACOS domain is [-1, 1]"));
    }
    Ok(SqlValue::F64(x.acos()))
}

fn fn_atan(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("ATAN", args, 1)?;
    if args[0].is_null() {
        return Ok(SqlValue::Null);
    }
    Ok(SqlValue::F64(args[0].to_f64()?.atan()))
}

fn fn_atn2(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("ATN2", args, 2)?;
    if args[0].is_null() || args[1].is_null() {
        return Ok(SqlValue::Null);
    }
    let y = args[0].to_f64()?;
    let x = args[1].to_f64()?;
    Ok(SqlValue::F64(y.atan2(x)))
}

fn fn_radians(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("RADIANS", args, 1)?;
    if args[0].is_null() {
        return Ok(SqlValue::Null);
    }
    Ok(SqlValue::F64(args[0].to_f64()?.to_radians()))
}

fn fn_degrees(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("DEGREES", args, 1)?;
    if args[0].is_null() {
        return Ok(SqlValue::Null);
    }
    Ok(SqlValue::F64(args[0].to_f64()?.to_degrees()))
}
