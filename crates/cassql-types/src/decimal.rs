use cassql_core::{CasError, CasResult};
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::fmt;

use crate::SqlValue;

/// Maximum SQL Server DECIMAL/NUMERIC precision (1..=38).
pub const MAX_PRECISION: u8 = 38;

/// SQL Server MONEY bounds (scale = 4, precision = 19).
pub const MONEY_MIN: i128 = i64::MIN as i128; // -922,337,203,685,477.5808
pub const MONEY_MAX: i128 = i64::MAX as i128; //  922,337,203,685,477.5807

/// SQL Server SMALLMONEY bounds (scale = 4, precision = 10).
pub const SMALLMONEY_MIN: i128 = i32::MIN as i128; // -214,748.3648
pub const SMALLMONEY_MAX: i128 = i32::MAX as i128; //  214,748.3647

/// SQL Server error 8115: Arithmetic overflow error.
pub fn overflow_error(target: &str) -> CasError {
    CasError::Sql {
        number: 8115,
        message: format!(
            "Arithmetic overflow error converting expression to data type {}.",
            target
        ),
    }
}

/// SQL Server error 8134: Divide by zero error.
pub fn divide_by_zero_error() -> CasError {
    CasError::Sql {
        number: 8134,
        message: "Divide by zero error encountered.".to_string(),
    }
}

/// Returns 10^exp for exp in 0..=38 (10^38 fits in i128).
pub fn pow10_i128(exp: u8) -> Option<i128> {
    if exp > 38 {
        return None;
    }
    Some(10_i128.pow(exp as u32))
}

/// Returns 10^exp for exp in 0..=38 as u128.
pub fn pow10_u128(exp: u8) -> Option<u128> {
    if exp > 38 {
        return None;
    }
    Some(10_u128.pow(exp as u32))
}

/// Formats an unscaled i128 value with the given decimal scale.
/// Properly handles negative numbers, small fractional numbers, and leading zeros.
pub fn format_decimal(value: i128, scale: u8) -> String {
    if scale == 0 {
        return value.to_string();
    }
    let neg = value < 0;
    let abs_val: u128 = value.unsigned_abs();
    let digits = abs_val.to_string();
    let scale_usize = scale as usize;
    let formatted = if digits.len() <= scale_usize {
        let zeros = "0".repeat(scale_usize - digits.len());
        format!("0.{}{}", zeros, digits)
    } else {
        let split = digits.len() - scale_usize;
        let (int_part, frac_part) = digits.split_at(split);
        format!("{}.{}", int_part, frac_part)
    };
    if neg {
        format!("-{}", formatted)
    } else {
        formatted
    }
}

/// Minimal 256-bit unsigned integer for exact 38-digit decimal multiplication and division.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct U256 {
    hi: u128,
    lo: u128,
}

impl U256 {
    const ZERO: Self = Self { hi: 0, lo: 0 };

    fn from_u128(v: u128) -> Self {
        Self { hi: 0, lo: v }
    }

    fn is_zero(&self) -> bool {
        self.hi == 0 && self.lo == 0
    }

    fn to_u128(self) -> Option<u128> {
        if self.hi == 0 {
            Some(self.lo)
        } else {
            None
        }
    }

    fn add_u128(self, rhs: u128) -> Option<Self> {
        let (lo, carry) = self.lo.overflowing_add(rhs);
        let hi = self.hi.checked_add(if carry { 1 } else { 0 })?;
        Some(Self { hi, lo })
    }

    fn mul_u128(a: u128, b: u128) -> Self {
        let a_lo = a & 0xFFFF_FFFF_FFFF_FFFF;
        let a_hi = a >> 64;
        let b_lo = b & 0xFFFF_FFFF_FFFF_FFFF;
        let b_hi = b >> 64;

        let ll = a_lo * b_lo;
        let lh = a_lo * b_hi;
        let hl = a_hi * b_lo;
        let hh = a_hi * b_hi;

        let mid1 = (ll >> 64) + (lh & 0xFFFF_FFFF_FFFF_FFFF) + (hl & 0xFFFF_FFFF_FFFF_FFFF);
        let lo = (ll & 0xFFFF_FFFF_FFFF_FFFF) | ((mid1 & 0xFFFF_FFFF_FFFF_FFFF) << 64);
        let hi = hh + (lh >> 64) + (hl >> 64) + (mid1 >> 64);
        Self { hi, lo }
    }

    fn mul_small(self, m: u128) -> Option<Self> {
        let lo_prod = Self::mul_u128(self.lo, m);
        let hi_prod = Self::mul_u128(self.hi, m);
        if hi_prod.hi != 0 {
            return None;
        }
        let hi = hi_prod.lo.checked_add(lo_prod.hi)?;
        Some(Self { hi, lo: lo_prod.lo })
    }

    fn bit(&self, idx: u32) -> bool {
        if idx >= 128 {
            ((self.hi >> (idx - 128)) & 1) != 0
        } else {
            ((self.lo >> idx) & 1) != 0
        }
    }

    fn set_bit(&mut self, idx: u32) {
        if idx >= 128 {
            self.hi |= 1_u128 << (idx - 128);
        } else {
            self.lo |= 1_u128 << idx;
        }
    }

    /// Divides a 256-bit unsigned integer by a non-zero 128-bit unsigned divisor.
    /// Returns (quotient, remainder).
    fn div_rem_u128(self, divisor: u128) -> (Self, u128) {
        debug_assert!(divisor != 0);
        if self.hi == 0 {
            return (Self::from_u128(self.lo / divisor), self.lo % divisor);
        }
        let mut q = Self::ZERO;
        let mut r: u128 = 0;
        let mut r_overflow: bool;
        for i in (0..256).rev() {
            r_overflow = (r >> 127) != 0;
            r = (r << 1) | if self.bit(i) { 1 } else { 0 };
            if r_overflow || r >= divisor {
                r = r.wrapping_sub(divisor);
                q.set_bit(i);
            }
        }
        (q, r)
    }

    /// Divides `self` by `divisor`, rounding half-away-from-zero.
    fn div_round_half_up_u128(self, divisor: u128) -> Option<Self> {
        let (q, r) = self.div_rem_u128(divisor);
        // Check if 2 * r >= divisor without overflow
        let half = divisor / 2;
        let round_up = if divisor.is_multiple_of(2) { r >= half } else { r > half };
        if round_up {
            q.add_u128(1)
        } else {
            Some(q)
        }
    }
}

/// Exact fixed-point SQL Server DECIMAL / NUMERIC / MONEY / SMALLMONEY value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SqlDecimal {
    pub value: i128,
    pub precision: u8,
    pub scale: u8,
}

impl SqlDecimal {
    /// Creates a new SqlDecimal, validating precision (1..=38), scale (0..=precision),
    /// and ensuring |value| < 10^precision (otherwise returning SQL Server error 8115).
    pub fn new(value: i128, precision: u8, scale: u8) -> CasResult<Self> {
        if precision == 0 || precision > MAX_PRECISION {
            return Err(CasError::Sql {
                number: 183,
                message: format!(
                    "The scale or precision ({}, {}) is invalid; precision must be 1..=38.",
                    precision, scale
                ),
            });
        }
        if scale > precision {
            return Err(CasError::Sql {
                number: 183,
                message: format!(
                    "The scale ({}) must be less than or equal to the precision ({}).",
                    scale, precision
                ),
            });
        }
        let max_abs = pow10_u128(precision).ok_or_else(|| overflow_error("numeric"))?;
        if value.unsigned_abs() >= max_abs {
            return Err(overflow_error("numeric"));
        }
        Ok(Self {
            value,
            precision,
            scale,
        })
    }

    /// Constructs a SqlDecimal from an unscaled value and scale, inferring minimal valid precision.
    pub fn from_value_scale(value: i128, scale: u8) -> CasResult<Self> {
        if scale > MAX_PRECISION {
            return Err(overflow_error("numeric"));
        }
        let digits = digit_count_u128(value.unsigned_abs());
        let precision = digits.max(scale).max(1);
        if precision > MAX_PRECISION {
            return Err(overflow_error("numeric"));
        }
        Self::new(value, precision, scale)
    }

    /// Constructs an exact SqlDecimal from an i64 (precision 19, scale 0).
    pub fn from_i64(v: i64) -> Self {
        Self {
            value: v as i128,
            precision: 19,
            scale: 0,
        }
    }

    /// Constructs an exact SqlDecimal from an i32 (precision 10, scale 0).
    pub fn from_i32(v: i32) -> Self {
        Self {
            value: v as i128,
            precision: 10,
            scale: 0,
        }
    }

    /// Converts an f64 into a SqlDecimal with target precision and scale.
    pub fn from_f64(v: f64, precision: u8, scale: u8) -> CasResult<Self> {
        if !v.is_finite() {
            return Err(overflow_error("numeric"));
        }
        let s = format!("{:.*}", scale as usize, v);
        Self::parse_with_precision_scale(&s, precision, scale)
    }

    /// Constructs a MONEY value (precision 19, scale 4) from scaled i64 (units of 1/10000).
    pub fn money(scaled_10000ths: i64) -> Self {
        Self {
            value: scaled_10000ths as i128,
            precision: 19,
            scale: 4,
        }
    }

    /// Constructs a SMALLMONEY value (precision 10, scale 4) from scaled i32 (units of 1/10000).
    pub fn smallmoney(scaled_10000ths: i32) -> Self {
        Self {
            value: scaled_10000ths as i128,
            precision: 10,
            scale: 4,
        }
    }

    /// Converts this decimal to MONEY (scale 4, range checked against MONEY_MIN..=MONEY_MAX).
    pub fn to_money(&self) -> CasResult<Self> {
        let rescaled = self.rescale_unbounded(4)?;
        if !(MONEY_MIN..=MONEY_MAX).contains(&rescaled) {
            return Err(overflow_error("money"));
        }
        Ok(Self {
            value: rescaled,
            precision: 19,
            scale: 4,
        })
    }

    /// Converts this decimal to SMALLMONEY (scale 4, range checked against SMALLMONEY_MIN..=SMALLMONEY_MAX).
    pub fn to_smallmoney(&self) -> CasResult<Self> {
        let rescaled = self.rescale_unbounded(4)?;
        if !(SMALLMONEY_MIN..=SMALLMONEY_MAX).contains(&rescaled) {
            return Err(overflow_error("smallmoney"));
        }
        Ok(Self {
            value: rescaled,
            precision: 10,
            scale: 4,
        })
    }

    /// Parses a decimal string (supports optional sign, whitespace, leading/trailing decimal point,
    /// scientific notation like `1.25e-4`, and optional currency prefix `$`).
    pub fn parse(input: &str) -> CasResult<Self> {
        let mut s = input.trim();
        if s.is_empty() {
            return Err(CasError::Sql {
                number: 8114,
                message: format!("Error converting data type varchar to numeric: '{}'", input),
            });
        }

        // Handle sign before or after optional '$'
        let mut neg = false;
        if let Some(rest) = s.strip_prefix('-') {
            neg = true;
            s = rest.trim_start();
        } else if let Some(rest) = s.strip_prefix('+') {
            s = rest.trim_start();
        }
        if let Some(rest) = s.strip_prefix('$') {
            s = rest.trim_start();
            if let Some(r2) = s.strip_prefix('-') {
                neg = !neg;
                s = r2;
            } else if let Some(r2) = s.strip_prefix('+') {
                s = r2;
            }
        }

        // Split scientific notation exponent if present
        let (mantissa, exp): (&str, i32) = if let Some(idx) = s.find(['e', 'E']) {
            let (m, e_part) = s.split_at(idx);
            let e_str = &e_part[1..];
            let parsed_exp = e_str.parse::<i32>().map_err(|_| CasError::Sql {
                number: 8114,
                message: format!("Error converting data type varchar to numeric: '{}'", input),
            })?;
            (m, parsed_exp)
        } else {
            (s, 0)
        };

        // Remove commas if used as thousands separator (e.g. "$1,234.56")
        let clean: String = mantissa.chars().filter(|&c| c != ',').collect();
        let parts: Vec<&str> = clean.split('.').collect();
        if parts.len() > 2 {
            return Err(CasError::Sql {
                number: 8114,
                message: format!("Error converting data type varchar to numeric: '{}'", input),
            });
        }
        let int_str = parts[0];
        let frac_str = if parts.len() == 2 { parts[1] } else { "" };

        if int_str.is_empty() && frac_str.is_empty() {
            return Err(CasError::Sql {
                number: 8114,
                message: format!("Error converting data type varchar to numeric: '{}'", input),
            });
        }
        if !int_str.bytes().all(|b| b.is_ascii_digit())
            || !frac_str.bytes().all(|b| b.is_ascii_digit())
        {
            return Err(CasError::Sql {
                number: 8114,
                message: format!("Error converting data type varchar to numeric: '{}'", input),
            });
        }

        let mut all_digits = String::with_capacity(int_str.len() + frac_str.len());
        all_digits.push_str(int_str);
        all_digits.push_str(frac_str);

        let mut raw_scale: i32 = frac_str.len() as i32 - exp;
        // Strip leading zeros from digits
        let trimmed = all_digits.trim_start_matches('0');
        if trimmed.is_empty() {
            let final_scale = raw_scale.clamp(0, MAX_PRECISION as i32) as u8;
            let precision = final_scale.max(1);
            return Self::new(0, precision, final_scale);
        }

        let mut digits = trimmed.to_string();
        if raw_scale < 0 {
            let extra_zeros = (-raw_scale) as usize;
            if digits.len() + extra_zeros > MAX_PRECISION as usize {
                return Err(overflow_error("numeric"));
            }
            for _ in 0..extra_zeros {
                digits.push('0');
            }
            raw_scale = 0;
        }

        // If scale > 38, round/truncate extra fractional digits if possible
        if raw_scale > MAX_PRECISION as i32 {
            let drop = (raw_scale - MAX_PRECISION as i32) as usize;
            if drop >= digits.len() {
                return Self::new(0, MAX_PRECISION, MAX_PRECISION);
            }
            let round_digit = digits.as_bytes()[digits.len() - drop] - b'0';
            digits.truncate(digits.len() - drop);
            let mut val: u128 = digits
                .parse::<u128>()
                .map_err(|_| overflow_error("numeric"))?;
            if round_digit >= 5 {
                val = val.checked_add(1).ok_or_else(|| overflow_error("numeric"))?;
            }
            let signed = u128_to_signed(val, neg)?;
            return Self::from_value_scale(signed, MAX_PRECISION);
        }

        let scale = raw_scale as u8;
        if digits.len() > MAX_PRECISION as usize {
            return Err(overflow_error("numeric"));
        }
        let abs_val: u128 = digits
            .parse::<u128>()
            .map_err(|_| overflow_error("numeric"))?;
        let signed = u128_to_signed(abs_val, neg)?;
        Self::from_value_scale(signed, scale)
    }

    /// Parses a string and rescales it to the requested precision and scale.
    pub fn parse_with_precision_scale(
        input: &str,
        precision: u8,
        scale: u8,
    ) -> CasResult<Self> {
        let parsed = Self::parse(input)?;
        parsed.rescale(precision, scale)
    }

    /// Rescales the value to `target_scale` without enforcing precision (checks i128 bounds).
    fn rescale_unbounded(&self, target_scale: u8) -> CasResult<i128> {
        if target_scale == self.scale {
            return Ok(self.value);
        }
        if target_scale > self.scale {
            let diff = target_scale - self.scale;
            let factor = pow10_i128(diff).ok_or_else(|| overflow_error("numeric"))?;
            self.value
                .checked_mul(factor)
                .ok_or_else(|| overflow_error("numeric"))
        } else {
            let diff = self.scale - target_scale;
            let divisor = pow10_u128(diff).ok_or_else(|| overflow_error("numeric"))?;
            let neg = self.value < 0;
            let abs_val = self.value.unsigned_abs();
            let q = abs_val / divisor;
            let r = abs_val % divisor;
            let half = divisor / 2;
            let rounded = if r >= half {
                q.checked_add(1).ok_or_else(|| overflow_error("numeric"))?
            } else {
                q
            };
            u128_to_signed(rounded, neg)
        }
    }

    /// Rescales to the specified precision and scale, rounding half-away-from-zero if reducing scale.
    /// Returns SQL Server error 8115 on overflow.
    pub fn rescale(&self, target_precision: u8, target_scale: u8) -> CasResult<Self> {
        if target_precision == 0 || target_precision > MAX_PRECISION || target_scale > target_precision
        {
            return Err(CasError::Sql {
                number: 183,
                message: format!(
                    "Invalid decimal({}, {}) specification.",
                    target_precision, target_scale
                ),
            });
        }
        let new_val = self.rescale_unbounded(target_scale)?;
        Self::new(new_val, target_precision, target_scale)
    }

    /// SQL Server ROUND(value, length) with half-away-from-zero rounding.
    /// Preserves the scale of the input value (zeros out rounded digits), just like SQL Server.
    pub fn round(&self, length: i32) -> CasResult<Self> {
        self.round_or_truncate(length, false)
    }

    /// SQL Server ROUND(value, length, 1) (truncate towards zero).
    pub fn truncate(&self, length: i32) -> CasResult<Self> {
        self.round_or_truncate(length, true)
    }

    fn round_or_truncate(&self, length: i32, truncate: bool) -> CasResult<Self> {
        let shift: i32 = (self.scale as i32) - length;
        if shift <= 0 {
            return Ok(*self);
        }
        if shift > MAX_PRECISION as i32 {
            // Rounding past all possible digits -> 0
            return Self::new(0, self.precision, self.scale);
        }
        let shift_u8 = shift as u8;
        let divisor = pow10_u128(shift_u8).ok_or_else(|| overflow_error("numeric"))?;
        let neg = self.value < 0;
        let abs_val = self.value.unsigned_abs();
        let q = abs_val / divisor;
        let r = abs_val % divisor;
        let rounded_q = if !truncate && r >= divisor / 2 {
            q.checked_add(1).ok_or_else(|| overflow_error("numeric"))?
        } else {
            q
        };
        let scaled_back = rounded_q
            .checked_mul(divisor)
            .ok_or_else(|| overflow_error("numeric"))?;
        let signed = u128_to_signed(scaled_back, neg)?;
        // SQL Server ROUND can overflow if e.g. 999.9 rounds to 1000.0 for DECIMAL(4,1) -> error 8115
        Self::new(signed, self.precision, self.scale)
    }

    /// Negates the decimal value.
    pub fn negate(&self) -> CasResult<Self> {
        let v = self
            .value
            .checked_neg()
            .ok_or_else(|| overflow_error("numeric"))?;
        Self::new(v, self.precision, self.scale)
    }

    /// Absolute value.
    pub fn abs(&self) -> CasResult<Self> {
        let v = self
            .value
            .checked_abs()
            .ok_or_else(|| overflow_error("numeric"))?;
        Self::new(v, self.precision, self.scale)
    }

    /// Exact SQL Server addition following T-SQL precision/scale rules.
    pub fn checked_add(&self, rhs: &Self) -> CasResult<Self> {
        let p1 = self.precision as u16;
        let s1 = self.scale as u16;
        let p2 = rhs.precision as u16;
        let s2 = rhs.scale as u16;

        let max_s = s1.max(s2);
        let max_int = (p1 - s1).max(p2 - s2);
        let mut res_s = max_s;
        let mut res_p = max_s + max_int + 1;
        if res_p > 38 {
            let antigo = cassql_core::det::is_active() && !cassql_core::det::is_raft_sql_v2();
            // O vai-um limita a precisão, mas não reduz a escala no formato atual.
            res_s = res_s.min(38_u16.saturating_sub(max_int + u16::from(antigo)));
            res_p = 38;
        }
        let target_scale = res_s as u8;
        let target_prec = (res_p as u8).clamp(1, MAX_PRECISION);

        let a = self.rescale_unbounded(target_scale)?;
        let b = rhs.rescale_unbounded(target_scale)?;
        let sum = a.checked_add(b).ok_or_else(|| overflow_error("numeric"))?;
        Self::new(sum, target_prec, target_scale)
    }

    /// Exact SQL Server subtraction.
    pub fn checked_sub(&self, rhs: &Self) -> CasResult<Self> {
        let neg_rhs = rhs.negate()?;
        self.checked_add(&neg_rhs)
    }

    /// Exact SQL Server multiplication using 256-bit intermediate product.
    pub fn checked_mul(&self, rhs: &Self) -> CasResult<Self> {
        let p1 = self.precision as u16;
        let s1 = self.scale as u16;
        let p2 = rhs.precision as u16;
        let s2 = rhs.scale as u16;

        let raw_s = s1 + s2;
        let raw_p = p1 + p2 + 1;
        let (target_p, target_s) = if raw_p > 38 {
            let integral = raw_p - raw_s;
            let new_s = if integral < 32 {
                (38 - integral).min(raw_s)
            } else {
                raw_s.min(6).min(38_u16.saturating_sub(integral))
            };
            (38_u8, new_s as u8)
        } else {
            (raw_p as u8, raw_s as u8)
        };

        let neg = (self.value < 0) ^ (rhs.value < 0);
        let prod = U256::mul_u128(self.value.unsigned_abs(), rhs.value.unsigned_abs());

        let drop_scale = raw_s - (target_s as u16);
        let scaled = if drop_scale == 0 {
            prod
        } else {
            div_u256_by_pow10_round(prod, drop_scale as u8)?
        };

        let abs_u128 = scaled.to_u128().ok_or_else(|| overflow_error("numeric"))?;
        let signed = u128_to_signed(abs_u128, neg)?;
        Self::new(signed, target_p, target_s)
    }

    /// Exact SQL Server division using 256-bit arithmetic.
    /// Returns SQL Server error 8134 on division by zero, 8115 on overflow.
    pub fn checked_div(&self, rhs: &Self) -> CasResult<Self> {
        if rhs.value == 0 {
            return Err(divide_by_zero_error());
        }

        let p1 = self.precision as u16;
        let s1 = self.scale as u16;
        let p2 = rhs.precision as u16;
        let s2 = rhs.scale as u16;

        // SQL Server division precision & scale formula:
        // s = max(6, s1 + p2 + 1)
        // p = p1 - s1 + s2 + s
        let mut res_s = (s1 + p2 + 1).max(6);
        let integral = p1 - s1 + s2;
        let mut res_p = integral + res_s;
        if res_p > 38 {
            res_p = 38;
            let min_s = 6_u16.min(38_u16.saturating_sub(integral));
            res_s = (38_u16.saturating_sub(integral)).max(min_s).min(res_s);
            if integral + res_s > 38 {
                res_s = 38_u16.saturating_sub(integral);
            }
        }
        let target_p = (res_p as u8).clamp(1, MAX_PRECISION);
        self.div_to(rhs, target_p, res_s as u8, U256::div_round_half_up_u128)
    }

    /// Divisão com a precisão e a escala declaradas dos operandos; como o SQL Server, corta as casas que sobram.
    pub fn checked_div_as(&self, rhs: &Self, (p1, s1): (u8, u8), (p2, s2): (u8, u8)) -> CasResult<Self> {
        if rhs.value == 0 {
            return Err(divide_by_zero_error());
        }
        let [p1, s1, p2, s2] = [p1, s1, p2, s2].map(u16::from);
        let integral = p1 - s1 + s2;
        let scale = (s1 + p2 + 1).max(6).min(38_u16.saturating_sub(integral).max(6));
        self.div_to(rhs, (integral + scale).min(38) as u8, scale as u8, |num, den| Some(num.div_rem_u128(den).0))
    }

    fn div_to(&self, rhs: &Self, target_p: u8, target_s: u8, div: impl Fn(U256, u128) -> Option<U256>) -> CasResult<Self> {
        let s1 = self.scale;
        let s2 = rhs.scale;
        let neg = (self.value < 0) ^ (rhs.value < 0);
        let num_abs = self.value.unsigned_abs();
        let den_abs = rhs.value.unsigned_abs();

        // Result value = (num / 10^s1) / (den / 10^s2) * 10^target_s
        //              = num * 10^(target_s + s2 - s1) / den
        let scale_exp: i32 = (target_s as i32) + (s2 as i32) - (s1 as i32);

        let quotient = if scale_exp >= 0 {
            let scaled_num = mul_u128_by_pow10_u256(num_abs, scale_exp as u32)?;
            div(scaled_num, den_abs)
                .ok_or_else(|| overflow_error("numeric"))?
        } else {
            let neg_exp = (-scale_exp) as u32;
            let scaled_den = mul_u128_by_pow10_u256(den_abs, neg_exp)?;
            if let Some(d_u128) = scaled_den.to_u128() {
                div(U256::from_u128(num_abs), d_u128)
                    .ok_or_else(|| overflow_error("numeric"))?
            } else {
                // Denominator exceeds u128 while numerator fits in u128 => quotient is 0
                U256::ZERO
            }
        };

        let abs_u128 = quotient.to_u128().ok_or_else(|| overflow_error("numeric"))?;
        let signed = u128_to_signed(abs_u128, neg)?;
        Self::new(signed, target_p, target_s)
    }

    /// Exact SQL Server modulo (%) on decimals.
    /// Returns SQL Server error 8134 on modulo by zero.
    pub fn checked_rem(&self, rhs: &Self) -> CasResult<Self> {
        if rhs.value == 0 {
            return Err(divide_by_zero_error());
        }
        let target_scale = self.scale.max(rhs.scale);
        if cassql_core::det::is_active() && !cassql_core::det::is_raft_sql_v2() {
            let a = self.rescale_unbounded(target_scale)?;
            let b = rhs.rescale_unbounded(target_scale)?;
            return Self::from_value_scale(a % b, target_scale);
        }

        let a = self.value.unsigned_abs();
        let b = rhs.value.unsigned_abs();
        // Só um dos operandos precisa ser ampliado, e pode ultrapassar i128 antes do resto.
        let rem = if self.scale < target_scale {
            mul_u128_by_pow10_u256(a, u32::from(target_scale - self.scale))?.div_rem_u128(b).1
        } else {
            let b = mul_u128_by_pow10_u256(b, u32::from(target_scale - rhs.scale))?;
            b.to_u128().map_or(a, |b| a % b)
        };
        let precision = (self.precision - self.scale).min(rhs.precision - rhs.scale) + target_scale;
        Self::new(u128_to_signed(rem, self.value < 0)?, precision, target_scale)
    }

    /// Compares two SqlDecimals by their exact mathematical value regardless of scale.
    pub fn cmp_val(&self, other: &Self) -> Ordering {
        if self.scale == other.scale {
            return self.value.cmp(&other.value);
        }
        match (self.value < 0, other.value < 0) {
            (true, false) => return Ordering::Less,
            (false, true) => return Ordering::Greater,
            _ => {}
        }
        let neg = self.value < 0;
        let (a_scaled, b_scaled) = if self.scale < other.scale {
            let diff = other.scale - self.scale;
            let a = mul_u128_by_pow10_u256(self.value.unsigned_abs(), diff as u32)
                .unwrap_or(U256 {
                    hi: u128::MAX,
                    lo: u128::MAX,
                });
            let b = U256::from_u128(other.value.unsigned_abs());
            (a, b)
        } else {
            let diff = self.scale - other.scale;
            let a = U256::from_u128(self.value.unsigned_abs());
            let b = mul_u128_by_pow10_u256(other.value.unsigned_abs(), diff as u32)
                .unwrap_or(U256 {
                    hi: u128::MAX,
                    lo: u128::MAX,
                });
            (a, b)
        };
        if neg {
            b_scaled.cmp(&a_scaled)
        } else {
            a_scaled.cmp(&b_scaled)
        }
    }

    pub fn to_f64(&self) -> f64 {
        (self.value as f64) / 10_f64.powi(self.scale as i32)
    }

    pub fn to_i64_truncated(&self) -> CasResult<i64> {
        let mut v = self.value;
        if self.scale > 0 {
            if let Some(div) = pow10_i128(self.scale) {
                v /= div;
            } else {
                v = 0;
            }
        }
        i64::try_from(v).map_err(|_| overflow_error("bigint"))
    }

    pub fn to_sql_value(&self) -> SqlValue {
        SqlValue::Decimal {
            value: self.value,
            scale: self.scale,
        }
    }
}

impl PartialOrd for SqlDecimal {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for SqlDecimal {
    fn cmp(&self, other: &Self) -> Ordering {
        self.cmp_val(other)
    }
}

impl fmt::Display for SqlDecimal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", format_decimal(self.value, self.scale))
    }
}

fn digit_count_u128(mut v: u128) -> u8 {
    if v == 0 {
        return 1;
    }
    let mut count = 0_u8;
    while v > 0 {
        v /= 10;
        count += 1;
    }
    count
}

fn u128_to_signed(abs_val: u128, neg: bool) -> CasResult<i128> {
    if abs_val == 0 {
        return Ok(0);
    }
    if neg {
        if abs_val > (i128::MAX as u128) + 1 {
            return Err(overflow_error("numeric"));
        }
        if abs_val == (i128::MAX as u128) + 1 {
            Ok(i128::MIN)
        } else {
            Ok(-(abs_val as i128))
        }
    } else if abs_val > i128::MAX as u128 {
        Err(overflow_error("numeric"))
    } else {
        Ok(abs_val as i128)
    }
}

fn mul_u128_by_pow10_u256(val: u128, mut exp: u32) -> CasResult<U256> {
    let mut acc = U256::from_u128(val);
    if acc.is_zero() || exp == 0 {
        return Ok(acc);
    }
    while exp > 0 {
        let step = exp.min(38) as u8;
        let factor = pow10_u128(step).ok_or_else(|| overflow_error("numeric"))?;
        acc = acc
            .mul_small(factor)
            .ok_or_else(|| overflow_error("numeric"))?;
        exp -= step as u32;
    }
    Ok(acc)
}

fn div_u256_by_pow10_round(val: U256, drop: u8) -> CasResult<U256> {
    if drop == 0 {
        return Ok(val);
    }
    if drop <= 38 {
        let divisor = pow10_u128(drop).ok_or_else(|| overflow_error("numeric"))?;
        return val
            .div_round_half_up_u128(divisor)
            .ok_or_else(|| overflow_error("numeric"));
    }
    // Split into exact division by 10^(drop - 38) then rounded division by 10^38
    let first_drop = drop - 38;
    let d1 = pow10_u128(first_drop).ok_or_else(|| overflow_error("numeric"))?;
    let (q1, _) = val.div_rem_u128(d1);
    let d2 = pow10_u128(38).ok_or_else(|| overflow_error("numeric"))?;
    q1.div_round_half_up_u128(d2)
        .ok_or_else(|| overflow_error("numeric"))
}
