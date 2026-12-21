//! Decodificacao pura (sem rede) dos tokens MS-TDS 7.4/8.0: COLMETADATA, ROW, NBCROW, DONE, INFO/ERROR, ENVCHANGE...
//! `next_token` devolve `Incomplete` quando faltam bytes: o chamador le mais pacotes e tenta de novo.

use crate::values;
use cassql_tds::*;

#[derive(Debug)]
pub enum PErr {
    Incomplete,
    Bad(String),
}
pub type PR<T> = Result<T, PErr>;

fn bad<T>(m: impl Into<String>) -> PR<T> {
    Err(PErr::Bad(m.into()))
}

struct Rd<'a> {
    b: &'a [u8],
    p: usize,
}

impl<'a> Rd<'a> {
    fn new(b: &'a [u8]) -> Self {
        Rd { b, p: 0 }
    }
    fn left(&self) -> usize {
        self.b.len() - self.p
    }
    fn take(&mut self, n: usize) -> PR<&'a [u8]> {
        if self.left() < n {
            return Err(PErr::Incomplete);
        }
        let s = &self.b[self.p..self.p + n];
        self.p += n;
        Ok(s)
    }
    fn u8(&mut self) -> PR<u8> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> PR<u16> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }
    fn u32(&mut self) -> PR<u32> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
    fn i32(&mut self) -> PR<i32> {
        Ok(self.u32()? as i32)
    }
    fn u64(&mut self) -> PR<u64> {
        let b = self.take(8)?;
        Ok(u64::from_le_bytes(b.try_into().unwrap()))
    }
    fn utf16(&mut self, chars: usize) -> PR<String> {
        let b = self.take(chars * 2)?;
        Ok(utf16(b))
    }
    /// Corpo com prefixo de 1 byte de tamanho (0 = NULL).
    fn blen(&mut self) -> PR<Option<&'a [u8]>> {
        let n = self.u8()? as usize;
        if n == 0 {
            Ok(None)
        } else {
            Ok(Some(self.take(n)?))
        }
    }
    /// Corpo com prefixo de 2 bytes de tamanho (tokens com tamanho).
    fn sized(&mut self) -> PR<&'a [u8]> {
        let n = self.u16()? as usize;
        self.take(n)
    }
    /// B_VARCHAR: 1 byte de contagem de caracteres.
    fn bvar(&mut self) -> PR<String> {
        let n = self.u8()? as usize;
        self.utf16(n)
    }
    /// US_VARCHAR: 2 bytes de contagem de caracteres.
    fn usvar(&mut self) -> PR<String> {
        let n = self.u16()? as usize;
        self.utf16(n)
    }
}

pub fn utf16(b: &[u8]) -> String {
    let u: Vec<u16> = b.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect();
    String::from_utf16_lossy(&u)
}

// ------------------------------------------------------------------ tipos

#[derive(Debug, Clone, PartialEq)]
pub struct ColType {
    pub id: u8,
    /// tamanho maximo do tipo no fio (bytes); 0xFFFF = PLP (max)
    pub max: u32,
    pub prec: u8,
    pub scale: u8,
    pub utf8: bool,
    pub user_type: u32,
    pub display: String,
    pub size: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Column {
    pub name: String,
    pub ty: ColType,
    pub nullable: bool,
}

impl Column {
    pub fn json(&self) -> serde_json::Value {
        serde_json::json!({
            "name": self.name, "type": self.ty.display, "size": self.ty.size,
            "precision": self.ty.prec, "scale": self.ty.scale, "nullable": self.nullable,
        })
    }
}

fn time_len(scale: u8) -> usize {
    match scale {
        0..=2 => 3,
        3..=4 => 4,
        _ => 5,
    }
}

fn collation(rd: &mut Rd) -> PR<bool> {
    let c = rd.take(5)?;
    let info = u32::from_le_bytes([c[0], c[1], c[2], c[3]]);
    Ok(info & 0x0400_0000 != 0)
}

fn mk(id: u8, display: &str, size: i64) -> ColType {
    ColType { id, max: 0, prec: 0, scale: 0, utf8: false, user_type: 0, display: display.into(), size }
}

fn read_type_info(rd: &mut Rd, user_type: u32) -> PR<ColType> {
    let id = rd.u8()?;
    let mut t = match id {
        TYPE_NULL => mk(id, "null", 0),
        TYPE_INT1 => ColType { prec: 3, ..mk(id, "tinyint", 1) },
        TYPE_BIT => mk(id, "bit", 1),
        TYPE_INT2 => ColType { prec: 5, ..mk(id, "smallint", 2) },
        TYPE_INT4 => ColType { prec: 10, ..mk(id, "int", 4) },
        TYPE_INT8 => ColType { prec: 19, ..mk(id, "bigint", 8) },
        TYPE_FLT4 => ColType { prec: 24, ..mk(id, "real", 4) },
        TYPE_FLT8 => ColType { prec: 53, ..mk(id, "float", 8) },
        TYPE_MONEY => ColType { prec: 19, scale: 4, ..mk(id, "money", 8) },
        TYPE_MONEY4 => ColType { prec: 10, scale: 4, ..mk(id, "smallmoney", 4) },
        TYPE_DATETIME => ColType { prec: 23, scale: 3, ..mk(id, "datetime", 8) },
        TYPE_DATETIM4 => ColType { prec: 16, ..mk(id, "smalldatetime", 4) },
        TYPE_DATE => ColType { prec: 10, ..mk(id, "date", 3) },
        TYPE_INTN => {
            let n = rd.u8()?;
            match n {
                1 => ColType { prec: 3, max: 1, ..mk(id, "tinyint", 1) },
                2 => ColType { prec: 5, max: 2, ..mk(id, "smallint", 2) },
                4 => ColType { prec: 10, max: 4, ..mk(id, "int", 4) },
                8 => ColType { prec: 19, max: 8, ..mk(id, "bigint", 8) },
                o => return bad(format!("INTN com tamanho invalido {o}")),
            }
        }
        TYPE_BITN => {
            rd.u8()?;
            mk(id, "bit", 1)
        }
        TYPE_FLTN => match rd.u8()? {
            4 => ColType { prec: 24, max: 4, ..mk(id, "real", 4) },
            8 => ColType { prec: 53, max: 8, ..mk(id, "float", 8) },
            o => return bad(format!("FLTN com tamanho invalido {o}")),
        },
        TYPE_MONEYN => match rd.u8()? {
            4 => ColType { prec: 10, scale: 4, max: 4, ..mk(id, "smallmoney", 4) },
            8 => ColType { prec: 19, scale: 4, max: 8, ..mk(id, "money", 8) },
            o => return bad(format!("MONEYN com tamanho invalido {o}")),
        },
        TYPE_DATETIMN => match rd.u8()? {
            4 => ColType { prec: 16, max: 4, ..mk(id, "smalldatetime", 4) },
            8 => ColType { prec: 23, scale: 3, max: 8, ..mk(id, "datetime", 8) },
            o => return bad(format!("DATETIMN com tamanho invalido {o}")),
        },
        TYPE_GUID => {
            rd.u8()?;
            mk(id, "uniqueidentifier", 16)
        }
        TYPE_DECIMALN | TYPE_NUMERICN => {
            let len = rd.u8()?;
            let prec = rd.u8()?;
            let scale = rd.u8()?;
            let name = if id == TYPE_DECIMALN { "decimal" } else { "numeric" };
            ColType { prec, scale, max: len as u32, ..mk(id, &format!("{name}({prec},{scale})"), len as i64) }
        }
        TYPE_TIME | TYPE_DATETIME2 | TYPE_DATETIMEOFFSET => {
            let scale = rd.u8()?;
            if scale > 7 {
                return bad(format!("escala de tempo invalida {scale}"));
            }
            let (name, extra) = match id {
                TYPE_TIME => ("time", 0),
                TYPE_DATETIME2 => ("datetime2", 3),
                _ => ("datetimeoffset", 5),
            };
            ColType { scale, ..mk(id, &format!("{name}({scale})"), (time_len(scale) + extra) as i64) }
        }
        TYPE_BIGVARCHAR | TYPE_BIGCHAR => {
            let max = rd.u16()? as u32;
            let utf8 = collation(rd)?;
            let (name, size) = if id == TYPE_BIGCHAR {
                (format!("char({max})"), max as i64)
            } else if max == 0xFFFF {
                ("varchar(max)".to_string(), -1)
            } else {
                (format!("varchar({max})"), max as i64)
            };
            ColType { max, utf8, ..mk(id, &name, size) }
        }
        TYPE_NVARCHAR | TYPE_NCHAR => {
            let max = rd.u16()? as u32;
            collation(rd)?;
            let (name, size) = if id == TYPE_NCHAR {
                (format!("nchar({})", max / 2), max as i64)
            } else if max == 0xFFFF {
                ("nvarchar(max)".to_string(), -1)
            } else {
                (format!("nvarchar({})", max / 2), max as i64)
            };
            ColType { max, ..mk(id, &name, size) }
        }
        TYPE_BIGVARBIN | TYPE_BIGBINARY => {
            let max = rd.u16()? as u32;
            let (name, size) = if id == TYPE_BIGBINARY {
                if user_type == 80 {
                    ("timestamp".to_string(), max as i64)
                } else {
                    (format!("binary({max})"), max as i64)
                }
            } else if max == 0xFFFF {
                ("varbinary(max)".to_string(), -1)
            } else {
                (format!("varbinary({max})"), max as i64)
            };
            ColType { max, ..mk(id, &name, size) }
        }
        0x23 | 0x63 | 0x22 => {
            // TEXT, NTEXT, IMAGE: u32 tamanho (+ collation) e nome da tabela
            let max = rd.u32()?;
            let (name, utf8) = match id {
                0x22 => ("image", false),
                0x23 => ("text", collation(rd)?),
                _ => {
                    collation(rd)?;
                    ("ntext", false)
                }
            };
            let parts = rd.u8()?;
            for _ in 0..parts {
                rd.usvar()?;
            }
            ColType { max, utf8, ..mk(id, name, max as i64) }
        }
        TYPE_XML => {
            if rd.u8()? != 0 {
                rd.bvar()?;
                rd.bvar()?;
                rd.usvar()?;
            }
            ColType { max: 0xFFFF, ..mk(id, "xml", -1) }
        }
        0xF0 => {
            let max = rd.u16()? as u32;
            rd.bvar()?;
            rd.bvar()?;
            let n = rd.bvar()?;
            rd.usvar()?;
            ColType { max: 0xFFFF, ..mk(id, &n, max as i64) }
        }
        TYPE_SSVARIANT => {
            let max = rd.u32()?;
            ColType { max, ..mk(id, "sql_variant", 8016) }
        }
        o => return bad(format!("tipo de dado TDS nao suportado: 0x{o:02X}")),
    };
    t.user_type = user_type;
    Ok(t)
}

// ------------------------------------------------------------------ valores

fn plp(rd: &mut Rd) -> PR<Option<Vec<u8>>> {
    let total = rd.u64()?;
    if total == u64::MAX {
        return Ok(None);
    }
    let mut out = Vec::new();
    loop {
        let n = rd.u32()? as usize;
        if n == 0 {
            return Ok(Some(out));
        }
        out.extend_from_slice(rd.take(n)?);
    }
}

fn text_cp(b: &[u8], utf8: bool) -> String {
    if utf8 {
        String::from_utf8_lossy(b).into_owned()
    } else {
        tokens::decode_cp1252(b)
    }
}

fn le_u64(b: &[u8]) -> u64 {
    let mut v = 0u64;
    for (i, x) in b.iter().take(8).enumerate() {
        v |= (*x as u64) << (8 * i);
    }
    v
}

fn decimal_from(b: &[u8], scale: u8) -> PR<String> {
    if b.is_empty() || b.len() > 17 {
        return bad("valor decimal com tamanho invalido");
    }
    let mut mag = 0u128;
    for (i, x) in b[1..].iter().enumerate() {
        mag |= (*x as u128) << (8 * i);
    }
    Ok(values::decimal(b[0] == 0, mag, scale))
}

fn money_from(b: &[u8]) -> PR<String> {
    match b.len() {
        4 => Ok(values::money(i32::from_le_bytes(b.try_into().unwrap()) as i64)),
        8 => {
            let hi = i32::from_le_bytes(b[0..4].try_into().unwrap()) as i64;
            let lo = u32::from_le_bytes(b[4..8].try_into().unwrap()) as i64;
            Ok(values::money((hi << 32) | lo))
        }
        n => bad(format!("money com tamanho {n}")),
    }
}

fn datetime_from(b: &[u8]) -> PR<String> {
    match b.len() {
        4 => Ok(values::smalldatetime(u16::from_le_bytes([b[0], b[1]]), u16::from_le_bytes([b[2], b[3]]))),
        8 => Ok(values::datetime(i32::from_le_bytes(b[0..4].try_into().unwrap()), u32::from_le_bytes(b[4..8].try_into().unwrap()))),
        n => bad(format!("datetime com tamanho {n}")),
    }
}

fn float_from(b: &[u8]) -> PR<String> {
    match b.len() {
        4 => Ok(values::float32(f32::from_le_bytes(b.try_into().unwrap()))),
        8 => Ok(values::float64(f64::from_le_bytes(b.try_into().unwrap()))),
        n => bad(format!("float com tamanho {n}")),
    }
}

fn int_from(b: &[u8]) -> PR<String> {
    Ok(match b.len() {
        1 => b[0].to_string(),
        2 => i16::from_le_bytes(b.try_into().unwrap()).to_string(),
        4 => i32::from_le_bytes(b.try_into().unwrap()).to_string(),
        8 => i64::from_le_bytes(b.try_into().unwrap()).to_string(),
        n => return bad(format!("inteiro com tamanho {n}")),
    })
}

/// Valor de tempo (time/datetime2/datetimeoffset) com `len` bytes de corpo.
fn temporal(id: u8, b: &[u8], scale: u8) -> PR<String> {
    let tl = time_len(scale);
    match id {
        TYPE_DATE => Ok(values::date(le_u64(b) as i64)),
        TYPE_TIME => Ok(values::time(le_u64(b), scale)),
        TYPE_DATETIME2 if b.len() == tl + 3 => Ok(values::datetime2(le_u64(&b[tl..]) as i64, le_u64(&b[..tl]), scale)),
        TYPE_DATETIMEOFFSET if b.len() == tl + 5 => {
            let off = i16::from_le_bytes([b[tl + 3], b[tl + 4]]);
            Ok(values::datetimeoffset(le_u64(&b[tl..tl + 3]) as i64, le_u64(&b[..tl]), scale, off))
        }
        _ => bad("valor de data/hora com tamanho invalido"),
    }
}

fn variant(b: &[u8]) -> PR<String> {
    if b.len() < 2 {
        return bad("sql_variant truncado");
    }
    let base = b[0];
    let pl = b[1] as usize;
    if b.len() < 2 + pl {
        return bad("sql_variant truncado");
    }
    let props = &b[2..2 + pl];
    let d = &b[2 + pl..];
    let need = |n: usize| if d.len() >= n { Ok(()) } else { bad::<()>("sql_variant truncado") };
    match base {
        TYPE_INT1 | TYPE_INT2 | TYPE_INT4 | TYPE_INT8 => int_from(d),
        TYPE_BIT => Ok(if d.first().copied().unwrap_or(0) != 0 { "1" } else { "0" }.into()),
        TYPE_FLT4 | TYPE_FLT8 => float_from(d),
        TYPE_MONEY | TYPE_MONEY4 => money_from(d),
        TYPE_DATETIME | TYPE_DATETIM4 => datetime_from(d),
        TYPE_GUID => Ok(values::guid(d)),
        TYPE_DATE => temporal(TYPE_DATE, d, 0),
        TYPE_TIME | TYPE_DATETIME2 | TYPE_DATETIMEOFFSET => temporal(base, d, props.first().copied().unwrap_or(7)),
        TYPE_DECIMALN | TYPE_NUMERICN => {
            need(1)?;
            decimal_from(d, props.get(1).copied().unwrap_or(0))
        }
        TYPE_BIGVARBIN | TYPE_BIGBINARY => Ok(values::hex(d)),
        TYPE_BIGVARCHAR | TYPE_BIGCHAR => {
            let utf8 = props.len() >= 4 && u32::from_le_bytes(props[0..4].try_into().unwrap()) & 0x0400_0000 != 0;
            Ok(text_cp(d, utf8))
        }
        TYPE_NVARCHAR | TYPE_NCHAR => Ok(utf16(d)),
        o => bad(format!("sql_variant com tipo base 0x{o:02X} nao suportado")),
    }
}

fn read_value(rd: &mut Rd, t: &ColType) -> PR<Option<String>> {
    // tipos *N e de data/hora: 1 byte de tamanho (0 = NULL)
    Ok(Some(match t.id {
        TYPE_NULL => return Ok(None),
        TYPE_INT1 | TYPE_INT2 | TYPE_INT4 | TYPE_INT8 => {
            let n = t.size as usize;
            int_from(rd.take(n)?)?
        }
        TYPE_BIT => if rd.u8()? != 0 { "1" } else { "0" }.to_string(),
        TYPE_FLT4 => float_from(rd.take(4)?)?,
        TYPE_FLT8 => float_from(rd.take(8)?)?,
        TYPE_MONEY => money_from(rd.take(8)?)?,
        TYPE_MONEY4 => money_from(rd.take(4)?)?,
        TYPE_DATETIME => datetime_from(rd.take(8)?)?,
        TYPE_DATETIM4 => datetime_from(rd.take(4)?)?,
        TYPE_INTN => match rd.blen()? {
            None => return Ok(None),
            Some(b) => int_from(b)?,
        },
        TYPE_BITN => match rd.blen()? {
            None => return Ok(None),
            Some(b) => if b[0] != 0 { "1" } else { "0" }.to_string(),
        },
        TYPE_FLTN => match rd.blen()? {
            None => return Ok(None),
            Some(b) => float_from(b)?,
        },
        TYPE_MONEYN => match rd.blen()? {
            None => return Ok(None),
            Some(b) => money_from(b)?,
        },
        TYPE_DATETIMN => match rd.blen()? {
            None => return Ok(None),
            Some(b) => datetime_from(b)?,
        },
        TYPE_GUID => match rd.blen()? {
            None => return Ok(None),
            Some(b) => values::guid(b),
        },
        TYPE_DECIMALN | TYPE_NUMERICN => match rd.blen()? {
            None => return Ok(None),
            Some(b) => decimal_from(b, t.scale)?,
        },
        TYPE_DATE | TYPE_TIME | TYPE_DATETIME2 | TYPE_DATETIMEOFFSET => match rd.blen()? {
            None => return Ok(None),
            Some(b) => temporal(t.id, b, t.scale)?,
        },
        TYPE_BIGVARCHAR | TYPE_BIGCHAR | TYPE_NVARCHAR | TYPE_NCHAR | TYPE_BIGVARBIN | TYPE_BIGBINARY => {
            let bytes = if t.max == 0xFFFF {
                match plp(rd)? {
                    None => return Ok(None),
                    Some(b) => b,
                }
            } else {
                let n = rd.u16()?;
                if n == 0xFFFF {
                    return Ok(None);
                }
                rd.take(n as usize)?.to_vec()
            };
            match t.id {
                TYPE_BIGVARCHAR | TYPE_BIGCHAR => text_cp(&bytes, t.utf8),
                TYPE_NVARCHAR | TYPE_NCHAR => utf16(&bytes),
                _ => values::hex(&bytes),
            }
        }
        TYPE_XML => match plp(rd)? {
            None => return Ok(None),
            Some(b) => utf16(&b),
        },
        0xF0 => match plp(rd)? {
            None => return Ok(None),
            Some(b) => values::hex(&b),
        },
        0x23 | 0x63 | 0x22 => {
            let ptr = rd.u8()? as usize;
            if ptr == 0 {
                return Ok(None);
            }
            rd.take(ptr + 8)?;
            let n = rd.u32()? as usize;
            let b = rd.take(n)?;
            match t.id {
                0x23 => text_cp(b, t.utf8),
                0x63 => utf16(b),
                _ => values::hex(b),
            }
        }
        TYPE_SSVARIANT => {
            let n = rd.u32()? as usize;
            if n == 0 {
                return Ok(None);
            }
            variant(rd.take(n)?)?
        }
        o => return bad(format!("valor de tipo 0x{o:02X} nao suportado")),
    }))
}

// ------------------------------------------------------------------ tokens

#[derive(Debug, Clone, PartialEq)]
pub struct ServerMsg {
    pub number: i32,
    pub state: u8,
    pub severity: u8,
    pub text: String,
    pub server: String,
    pub proc: String,
    pub line: i32,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Env {
    Database(String),
    PacketSize(u32),
    BeginTran([u8; 8]),
    CommitTran,
    RollbackTran,
    Other(u8),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Tok {
    ColMeta(Vec<Column>),
    Row(Vec<Option<String>>),
    Info(ServerMsg),
    Error(ServerMsg),
    Done { token: u8, status: u16, cmd: u16, count: u64 },
    Env(Env),
    LoginAck { tds_version: u32, prog: String },
    FedAuthAck,
    #[cfg(windows)]
    Sspi(SspiToken),
    ReturnStatus(i32),
    Ignored,
}

#[cfg(windows)]
#[derive(Clone, PartialEq)]
pub struct SspiToken(pub Vec<u8>);

#[cfg(windows)]
impl std::fmt::Debug for SspiToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[SSPI]")
    }
}

fn msg(p: &[u8]) -> PR<ServerMsg> {
    let mut r = Rd::new(p);
    let number = r.i32()?;
    let state = r.u8()?;
    let severity = r.u8()?;
    let text = r.usvar()?;
    let server = r.bvar()?;
    let proc = r.bvar()?;
    let line = if r.left() >= 4 { r.i32()? } else { 0 };
    Ok(ServerMsg { number, state, severity, text, server, proc, line })
}

fn env(p: &[u8]) -> PR<Env> {
    let mut r = Rd::new(p);
    let kind = r.u8()?;
    Ok(match kind {
        1 => Env::Database(r.bvar()?),
        4 => Env::PacketSize(r.bvar()?.trim().parse().unwrap_or(4096)),
        8 => {
            let n = r.u8()? as usize;
            let d = r.take(n)?;
            let mut a = [0u8; 8];
            a[..d.len().min(8)].copy_from_slice(&d[..d.len().min(8)]);
            Env::BeginTran(a)
        }
        9 => Env::CommitTran,
        10 => Env::RollbackTran,
        o => Env::Other(o),
    })
}

fn row(rd: &mut Rd, cols: &[Column], nbc: bool) -> PR<Vec<Option<String>>> {
    let bitmap = if nbc { Some(rd.take(cols.len().div_ceil(8))?.to_vec()) } else { None };
    let mut out = Vec::with_capacity(cols.len());
    for (i, c) in cols.iter().enumerate() {
        if let Some(bm) = &bitmap {
            if bm[i / 8] & (1 << (i % 8)) != 0 {
                out.push(None);
                continue;
            }
        }
        out.push(read_value(rd, &c.ty)?);
    }
    Ok(out)
}

/// Le o proximo token de `buf`. `Ok((token, bytes_consumidos))`; `Err(Incomplete)` se faltam bytes.
pub fn next_token(buf: &[u8], cols: &[Column]) -> PR<(Tok, usize)> {
    let mut r = Rd::new(buf);
    let t = r.u8()?;
    let tok = match t {
        TOKEN_COLMETADATA => {
            let n = r.u16()?;
            let mut v = Vec::new();
            if n != 0xFFFF {
                for _ in 0..n {
                    let ut = r.u32()?;
                    let flags = r.u16()?;
                    let ty = read_type_info(&mut r, ut)?;
                    let name = r.bvar()?;
                    v.push(Column { name, ty, nullable: flags & 1 != 0 });
                }
            }
            Tok::ColMeta(v)
        }
        TOKEN_ROW => Tok::Row(row(&mut r, cols, false)?),
        0xD2 => Tok::Row(row(&mut r, cols, true)?),
        TOKEN_DONE | TOKEN_DONEPROC | TOKEN_DONEINPROC => {
            let status = r.u16()?;
            let cmd = r.u16()?;
            let count = r.u64()?;
            Tok::Done { token: t, status, cmd, count }
        }
        TOKEN_INFO => Tok::Info(msg(r.sized()?)?),
        TOKEN_ERROR => Tok::Error(msg(r.sized()?)?),
        TOKEN_ENVCHANGE => Tok::Env(env(r.sized()?)?),
        TOKEN_LOGINACK => {
            let p = r.sized()?;
            let mut q = Rd::new(p);
            q.u8()?;
            let v = q.take(4)?;
            let tds_version = u32::from_be_bytes([v[0], v[1], v[2], v[3]]);
            Tok::LoginAck { tds_version, prog: q.bvar()? }
        }
        TOKEN_RETURNSTATUS => Tok::ReturnStatus(r.i32()?),
        TOKEN_RETURNVALUE => {
            r.u16()?;
            r.bvar()?;
            r.u8()?;
            let ut = r.u32()?;
            r.u16()?;
            let ty = read_type_info(&mut r, ut)?;
            read_value(&mut r, &ty)?;
            Tok::Ignored
        }
        #[cfg(windows)]
        login::TOKEN_SSPI => Tok::Sspi(SspiToken(r.sized()?.to_vec())),
        0xA9 | 0xA5 | 0xA4 => {
            // ORDER, COLINFO e TABNAME: só pular
            r.sized()?;
            Tok::Ignored
        }
        0xAE => {
            // FEATUREEXTACK: (id u8, len u32, dados)* ate 0xFF
            let mut fedauth = false;
            loop {
                let id = r.u8()?;
                if id == 0xFF {
                    break;
                }
                let n = r.u32()? as usize;
                if id == login::FEATURE_FEDAUTH {
                    if fedauth || n != 0 { return bad("FEATUREEXTACK FEDAUTH inválido"); }
                    fedauth = true;
                }
                r.take(n)?;
            }
            if fedauth { Tok::FedAuthAck } else { Tok::Ignored }
        }
        o => return bad(format!("token TDS desconhecido 0x{o:02X}")),
    };
    Ok((tok, r.p))
}

#[cfg(test)]
mod tests {
    use super::*;
    use cassql_types::{SqlType, SqlValue};

    fn roundtrip(cols: Vec<(SqlType, bool)>, vals: Vec<SqlValue>) -> (Vec<Column>, Vec<Option<String>>) {
        let specs: Vec<ColumnSpec> = cols.iter().enumerate().map(|(i, (t, n))| ColumnSpec::new(format!("c{i}"), t.clone(), *n)).collect();
        let meta = encode_typed_colmetadata(&specs);
        let (tok, used) = next_token(&meta, &[]).unwrap();
        assert_eq!(used, meta.len());
        let Tok::ColMeta(cs) = tok else { panic!("esperava COLMETADATA") };
        let row = encode_typed_row(&specs, &vals);
        let (tok, used) = next_token(&row, &cs).unwrap();
        assert_eq!(used, row.len());
        let Tok::Row(r) = tok else { panic!("esperava ROW") };
        // qualquer prefixo menor e incompleto, nunca erro
        for n in 0..row.len() {
            assert!(matches!(next_token(&row[..n], &cs), Err(PErr::Incomplete)), "prefixo {n}");
        }
        (cs, r)
    }

    #[test]
    fn todos_os_tipos_com_valores() {
        let g = [0x09, 0xC5, 0xB6, 0x50, 0x06, 0xCE, 0x0C, 0x47, 0xB7, 0x52, 0x97, 0xD4, 0x26, 0x53, 0x7F, 0x3F];
        // 2026-12-01 18:21:41.123456 UTC
        let days = chrono::NaiveDate::from_ymd_opt(2026, 12, 1).unwrap().signed_duration_since(chrono::NaiveDate::from_ymd_opt(1970, 1, 1).unwrap()).num_days();
        let us = (days * 86_400_000_000 + (18 * 3600 + 21 * 60 + 41) * 1_000_000 + 123_456) * 10; // ticks de 100 ns
        let (x9000, e5000) = ("x".repeat(9000), "é".repeat(5000));
        let cases: Vec<(SqlType, SqlValue, &str, &str)> = vec![
            (SqlType::Bit, SqlValue::Bool(true), "1", "bit"),
            (SqlType::TinyInt, SqlValue::I8(-1), "255", "tinyint"),
            (SqlType::SmallInt, SqlValue::I16(-300), "-300", "smallint"),
            (SqlType::Int, SqlValue::I32(-2_000_000_000), "-2000000000", "int"),
            (SqlType::BigInt, SqlValue::I64(i64::MIN), "-9223372036854775808", "bigint"),
            (SqlType::Real, SqlValue::F32(1.5), "1.5", "real"),
            (SqlType::Float { n: 53 }, SqlValue::F64(0.1), "0.1", "float"),
            (SqlType::Decimal { precision: 18, scale: 2 }, SqlValue::Decimal { value: -12345, scale: 2 }, "-123.45", "decimal(18,2)"),
            (SqlType::Decimal { precision: 38, scale: 10 }, SqlValue::Decimal { value: 123456789012345678901234567i128, scale: 10 }, "12345678901234567.8901234567", "decimal(38,10)"),
            (SqlType::Money, SqlValue::Decimal { value: -125, scale: 1 }, "-12.5000", "money"),
            (SqlType::SmallMoney, SqlValue::Decimal { value: 3, scale: 0 }, "3.0000", "smallmoney"),
            (SqlType::Char { len: 5 }, SqlValue::String("ab\u{e9}".into()), "ab\u{e9}", "char(5)"),
            (SqlType::VarChar { max: Some(10) }, SqlValue::String("olá".into()), "olá", "varchar(10)"),
            (SqlType::VarChar { max: None }, SqlValue::String("x".repeat(9000)), x9000.as_str(), "varchar(max)"),
            (SqlType::NChar { len: 3 }, SqlValue::String("日本".into()), "日本", "nchar(3)"),
            (SqlType::NVarChar { max: Some(100) }, SqlValue::String("😀 ok".into()), "😀 ok", "nvarchar(100)"),
            (SqlType::NVarChar { max: None }, SqlValue::String("é".repeat(5000)), e5000.as_str(), "nvarchar(max)"),
            (SqlType::Binary { len: 4 }, SqlValue::Bytes(vec![1, 0xAB]), "0x01AB", "binary(4)"),
            (SqlType::VarBinary { max: Some(8) }, SqlValue::Bytes(vec![0x0A, 0xFF]), "0x0AFF", "varbinary(8)"),
            (SqlType::VarBinary { max: None }, SqlValue::Bytes(vec![]), "0x", "varbinary(max)"),
            (SqlType::RowVersion, SqlValue::Bytes(vec![0, 0, 0, 0, 0, 0, 1, 2]), "0x0000000000000102", "timestamp"),
            (SqlType::Date, SqlValue::Date(days as i32), "2026-12-01", "date"),
            (SqlType::Time { scale: 3 }, SqlValue::Time(457_011_234_560), "12:41:41.123", "time(3)"),
            (SqlType::DateTime, SqlValue::DateTime(us), "2026-12-01 18:21:41.123", "datetime"),
            (SqlType::SmallDateTime, SqlValue::DateTime(us), "2026-12-01 18:21:00", "smalldatetime"),
            (SqlType::DateTime2 { scale: 7 }, SqlValue::DateTime(us), "2026-12-01 18:21:41.1234560", "datetime2(7)"),
            (SqlType::DateTime2 { scale: 0 }, SqlValue::DateTime(us), "2026-12-01 18:21:41", "datetime2(0)"),
            (SqlType::DateTimeOffset { scale: 6 }, SqlValue::DateTimeOffset(us, -3 * 3600), "2026-12-01 15:21:41.123456 -03:00", "datetimeoffset(6)"),
            (SqlType::UniqueIdentifier, SqlValue::Guid(g), "09C5B650-06CE-0C47-B752-97D426537F3F", "uniqueidentifier"),
            (SqlType::Xml, SqlValue::String("<a>é</a>".into()), "<a>é</a>", "xml"),
            (SqlType::SqlVariant, SqlValue::I32(7), "7", "sql_variant"),
            (SqlType::SqlVariant, SqlValue::String("olá".into()), "olá", "sql_variant"),
            (SqlType::SqlVariant, SqlValue::Decimal { value: -1250, scale: 2 }, "-12.50", "sql_variant"),
            (SqlType::SqlVariant, SqlValue::Guid(g), "09C5B650-06CE-0C47-B752-97D426537F3F", "sql_variant"),
            (SqlType::SqlVariant, SqlValue::DateTime(us), "2026-12-01 18:21:41.1234560", "sql_variant"),
            (SqlType::SqlVariant, SqlValue::Bytes(vec![0xCA, 0xFE]), "0xCAFE", "sql_variant"),
        ];
        for (ty, val, want, disp) in cases {
            let (cs, r) = roundtrip(vec![(ty.clone(), true)], vec![val.clone()]);
            assert_eq!(cs[0].ty.display, disp, "tipo {ty:?}");
            assert_eq!(r, vec![Some(want.to_string())], "valor {ty:?} {val:?}");
        }
    }

    #[test]
    fn nulos_de_todos_os_tipos() {
        let tys = vec![
            SqlType::Bit, SqlType::TinyInt, SqlType::Int, SqlType::BigInt, SqlType::Real, SqlType::Float { n: 53 },
            SqlType::Decimal { precision: 10, scale: 2 }, SqlType::Money, SqlType::SmallMoney, SqlType::Char { len: 3 },
            SqlType::VarChar { max: Some(5) }, SqlType::VarChar { max: None }, SqlType::NChar { len: 2 },
            SqlType::NVarChar { max: Some(5) }, SqlType::NVarChar { max: None }, SqlType::Binary { len: 2 },
            SqlType::VarBinary { max: Some(4) }, SqlType::VarBinary { max: None }, SqlType::RowVersion, SqlType::Date,
            SqlType::Time { scale: 5 }, SqlType::DateTime, SqlType::SmallDateTime, SqlType::DateTime2 { scale: 7 },
            SqlType::DateTimeOffset { scale: 7 }, SqlType::UniqueIdentifier, SqlType::Xml, SqlType::SqlVariant,
        ];
        let n = tys.len();
        let (_, r) = roundtrip(tys.into_iter().map(|t| (t, true)).collect(), vec![SqlValue::Null; n]);
        assert_eq!(r, vec![None; n]);
    }

    #[test]
    fn nbcrow_pula_nulos() {
        let specs = vec![
            ColumnSpec::new("a", SqlType::Int, true),
            ColumnSpec::new("b", SqlType::NVarChar { max: Some(10) }, true),
            ColumnSpec::new("c", SqlType::Int, true),
        ];
        let meta = encode_typed_colmetadata(&specs);
        let (Tok::ColMeta(cs), _) = next_token(&meta, &[]).unwrap() else { panic!() };
        // bitmap: b e nulo (bit 1); a=5, c=9
        let mut b = vec![0xD2, 0b0000_0010, 4];
        b.extend_from_slice(&5i32.to_le_bytes());
        b.push(4);
        b.extend_from_slice(&9i32.to_le_bytes());
        let (Tok::Row(r), used) = next_token(&b, &cs).unwrap() else { panic!() };
        assert_eq!(used, b.len());
        assert_eq!(r, vec![Some("5".into()), None, Some("9".into())]);
    }

    #[test]
    fn mensagens_done_e_envchange() {
        let e = encode_error_full(102, 1, 15, "Incorrect syntax near 'x'.", "casSQL", "proc1", 3);
        let (Tok::Error(m), used) = next_token(&e, &[]).unwrap() else { panic!() };
        assert_eq!(used, e.len());
        assert_eq!((m.number, m.state, m.severity, m.line), (102, 1, 15, 3));
        assert_eq!((m.text.as_str(), m.proc.as_str(), m.server.as_str()), ("Incorrect syntax near 'x'.", "proc1", "casSQL"));
        let i = encode_info_full(5701, 2, 0, "Changed database context to 'x'.", "casSQL", "", 1);
        assert!(matches!(next_token(&i, &[]).unwrap().0, Tok::Info(m) if m.number == 5701));
        let d = encode_done_with_status(DONE_COUNT | DONE_MORE, 0xC1, 42);
        assert_eq!(next_token(&d, &[]).unwrap().0, Tok::Done { token: TOKEN_DONE, status: DONE_COUNT | DONE_MORE, cmd: 0xC1, count: 42 });
        let dp = encode_doneinproc(DONE_COUNT, 0, 7);
        assert!(matches!(next_token(&dp, &[]).unwrap().0, Tok::Done { token: TOKEN_DONEINPROC, count: 7, .. }));
        assert_eq!(next_token(&encode_envchange_database("db1", "master"), &[]).unwrap().0, Tok::Env(Env::Database("db1".into())));
        assert_eq!(next_token(&encode_envchange_packet_size(8192, 4096), &[]).unwrap().0, Tok::Env(Env::PacketSize(8192)));
        assert_eq!(next_token(&encode_envchange_begin_tran([1, 2, 3, 4, 5, 6, 7, 8]), &[]).unwrap().0, Tok::Env(Env::BeginTran([1, 2, 3, 4, 5, 6, 7, 8])));
        assert_eq!(next_token(&encode_envchange_commit_tran([1; 8]), &[]).unwrap().0, Tok::Env(Env::CommitTran));
        assert_eq!(next_token(&encode_envchange_rollback_tran([1; 8]), &[]).unwrap().0, Tok::Env(Env::RollbackTran));
        assert_eq!(next_token(&encode_returnstatus(-3), &[]).unwrap().0, Tok::ReturnStatus(-3));
        let la = encode_login_ack_full(TDS_7_4, "casSQL", 17, 0, 1000);
        assert!(matches!(next_token(&la, &[]).unwrap().0, Tok::LoginAck { tds_version: TDS_7_4, .. }));
        let rv = encode_returnvalue("@x", &cassql_types::SqlValue::I32(5));
        assert_eq!(next_token(&rv, &[]).unwrap().0, Tok::Ignored);
        assert!(matches!(next_token(&[0x01], &[]), Err(PErr::Bad(_))));
        assert!(matches!(next_token(&[], &[]), Err(PErr::Incomplete)));
    }
}
