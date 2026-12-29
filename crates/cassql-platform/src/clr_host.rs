//! Transporte e ciclo de vida do CLR. O executor autoriza o assembly e o SQL de contexto.

mod process;
mod wire;

use cassql_core::config::ClrConfig;
use cassql_core::{CasError, CasResult, DatabaseId};
use cassql_types::SqlValue;
use process::{Process, Worker};
use std::cell::Cell;
use std::collections::HashSet;
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak, mpsc};
use std::time::{Duration, Instant};
use wire::{Decode, Encode, Frame};

const MAX_FRAME: usize = 64 * 1024 * 1024;
const MAX_ASSEMBLY: usize = 20 * 1024 * 1024;
const MAX_FIELDS: usize = 4096;
pub const CLR_BLOCK: usize = 1000;
const PROCESSES: usize = 8;
const IDLE: Duration = Duration::from_secs(300);
const POLL: Duration = Duration::from_millis(50);

fn failure(message: impl Into<String>) -> CasError { CasError::Sql { number: 6522, message: message.into() } }
fn protocol() -> CasError { failure("Resposta ou pedido inválido no protocolo CLR.") }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ClrType { Bit = 1, TinyInt, SmallInt, Int, BigInt, Real, Float, Decimal, Text, Binary, Date, Time, DateTime2, DateTimeOffset, Guid, Money, Xml, DateTime }

impl ClrType {
    fn tag(tag: u8) -> CasResult<Self> {
        use ClrType::*;
        [Bit, TinyInt, SmallInt, Int, BigInt, Real, Float, Decimal, Text, Binary, Date, Time, DateTime2, DateTimeOffset, Guid, Money, Xml, DateTime]
            .get(usize::from(tag).wrapping_sub(1)).copied().ok_or_else(protocol)
    }
}

/// Tipo ADO.NET exato, inclusive para colunas com a mesma representação binária.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i32)]
pub enum ClrDbType {
    BigInt = 0, Binary = 1, Bit = 2, Char = 3, DateTime = 4, Decimal = 5, Float = 6, Image = 7, Int = 8, Money = 9,
    NChar = 10, NText = 11, NVarChar = 12, Real = 13, Guid = 14, SmallDateTime = 15, SmallInt = 16, SmallMoney = 17,
    Text = 18, Timestamp = 19, TinyInt = 20, VarBinary = 21, VarChar = 22, Xml = 25, Date = 31, Time = 32,
    DateTime2 = 33, DateTimeOffset = 34,
}

impl ClrDbType {
    fn decode(n: i32) -> CasResult<Self> {
        use ClrDbType::*;
        [BigInt, Binary, Bit, Char, DateTime, Decimal, Float, Image, Int, Money, NChar, NText, NVarChar, Real, Guid, SmallDateTime,
            SmallInt, SmallMoney, Text, Timestamp, TinyInt, VarBinary, VarChar, Xml, Date, Time, DateTime2, DateTimeOffset]
            .into_iter().find(|kind| *kind as i32 == n).ok_or_else(protocol)
    }
    pub fn wire_type(self) -> ClrType {
        use ClrDbType::*;
        match self {
            BigInt => ClrType::BigInt, Binary | Image | Timestamp | VarBinary => ClrType::Binary, Bit => ClrType::Bit,
            Char | NChar | NText | NVarChar | Text | VarChar => ClrType::Text, DateTime | SmallDateTime => ClrType::DateTime,
            Decimal => ClrType::Decimal, Float => ClrType::Float, Int => ClrType::Int, Money | SmallMoney => ClrType::Money,
            Real => ClrType::Real, Guid => ClrType::Guid, SmallInt => ClrType::SmallInt, TinyInt => ClrType::TinyInt,
            Xml => ClrType::Xml, Date => ClrType::Date, Time => ClrType::Time, DateTime2 => ClrType::DateTime2, DateTimeOffset => ClrType::DateTimeOffset,
        }
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct ClrIdentity {
    pub name: String, pub version: [u16; 4], pub culture: String, pub public_key_or_token: Vec<u8>, pub flags: u32,
    pub public_key_token: Vec<u8>, pub framework: bool,
}
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct ClrParameter { pub name: String, pub type_name: String, pub attributes: u32 }
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct ClrMethod {
    pub name: String, pub attributes: u32, pub generic: bool, pub return_type: String, pub parameters: Vec<ClrParameter>,
    pub data_access_read: bool, pub system_data_access_read: bool, pub fill_row_method: String,
}
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct ClrClass { pub name: String, pub attributes: u32, pub aggregate: bool, pub methods: Vec<ClrMethod> }
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct ClrInspection {
    pub assembly: ClrIdentity, pub references: Vec<ClrIdentity>, pub classes: Vec<ClrClass>,
    pub module_version_id: [u8; 16], pub architecture: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClrUdt {
    pub maximum: i32,
    pub fixed_length: bool,
    pub byte_ordered: bool,
    pub native: bool,
    pub assembly_qualified_name: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum ClrUdtOp { Parse = 1, Text, Validate, Get, Invoke, Mutate, Set, Static }

pub struct ClrUdtCall<'a> {
    pub op: ClrUdtOp,
    pub member: &'a str,
    pub arguments: &'a [ClrType],
    pub result: ClrType,
    pub udt_result: bool,
}

#[derive(Clone)]
pub struct ClrUdtMember {
    pub result: (ClrType, bool),
    pub arguments: Vec<(ClrType, bool)>,
}

#[derive(Clone, Debug)]
pub struct ClrColumn { pub name: String, pub db_type: ClrDbType }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClrDirection { Input, Output, InputOutput, ReturnValue }
#[derive(Debug)]
pub struct ClrCommandParameter {
    pub name: String, pub direction: ClrDirection, pub db_type: Option<ClrDbType>, pub size: i32, pub precision: u8, pub scale: u8,
    pub value: SqlValue,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClrCommandType { Text, StoredProcedure }
#[derive(Debug)]
pub struct ClrCommand { pub text: String, pub kind: ClrCommandType, pub parameters: Vec<ClrCommandParameter> }
#[derive(Debug)]
pub struct ClrResultSet { pub columns: Vec<ClrColumn>, pub rows: Vec<Vec<SqlValue>> }
#[derive(Debug)]
pub struct ClrCommandResult { pub sets: Vec<ClrResultSet>, pub rows_affected: i32, pub output: Vec<(usize, SqlValue)> }
#[derive(Debug)]
pub struct ClrProcedureResult { pub return_status: i32, pub output: Vec<(usize, SqlValue)> }
#[derive(Debug)]
pub enum ClrEvent { Message(String), ResultStart(Vec<ClrResultColumn>), ResultRow(Vec<SqlValue>), ResultEnd, TableRows(Vec<Vec<SqlValue>>) }

#[derive(Debug)]
pub struct ClrResultColumn {
    pub column: ClrColumn,
    pub size: i32,
    pub precision: u8,
    pub scale: u8,
}
#[derive(Clone, Copy, Debug)]
#[repr(u8)]
pub enum ClrTriggerAction { Insert = 1, Update, Delete }

/// `execute` roda na thread da chamada, com a sessão atual. O executor valida permissões, transação e SQL somente leitura.
pub trait ClrCallbacks {
    fn execute(&mut self, command: ClrCommand, read_only: bool, deadline: Instant) -> CasResult<ClrCommandResult>;
    fn event(&mut self, event: ClrEvent) -> CasResult<()>;
}

/// O primeiro assembly é o principal; os demais são dependências. O executor confere a confiança antes do envio.
pub struct ClrModule<'a> { pub database: DatabaseId, pub assemblies: &'a [&'a [u8]], pub class: &'a str, pub method: &'a str }

struct Slot { database: DatabaseId, worker: Arc<Process>, idle: Option<(Instant, Worker)> }
#[derive(Default)]
struct State { stopped: bool, next: u64, slots: std::collections::HashMap<u64, Slot> }
struct Pool { state: Mutex<State>, changed: Condvar, config: ClrConfig, launcher: mpsc::Sender<Launch> }
struct Paths { data: PathBuf, logs: PathBuf }
struct Launch { process: Arc<Process>, result: mpsc::Sender<CasResult<Worker>> }

pub struct ClrHost { pool: Arc<Pool> }

impl ClrHost {
    pub fn new(config: Option<ClrConfig>, data: &Path, logs: &Path) -> CasResult<Self> {
        let config = config.unwrap_or_default();
        config.validate()?;
        let (launcher, calls) = mpsc::channel::<Launch>();
        let paths = Paths { data: data.to_owned(), logs: logs.to_owned() };
        let options = config.clone();
        // O sinal de morte do pai no Linux pertence à thread que cria o filho.
        std::thread::Builder::new().name("cassql-clr-launch".into()).spawn(move || {
            for Launch { process, result } in calls {
                let worker = Worker::start(process, &options, &paths);
                let _ = result.send(worker);
            }
        })?;
        let pool = Arc::new(Pool { state: Mutex::new(State::default()), changed: Condvar::new(), config, launcher });
        let weak = Arc::downgrade(&pool);
        std::thread::Builder::new().name("cassql-clr-idle".into()).spawn(move || reap(weak))?;
        Ok(Self { pool })
    }

    /// Encerra todos os auxiliares; novas chamadas podem abrir outros quando o executor reabilitar CLR.
    pub fn clear(&self) { self.pool.evict(None, false); }
    pub fn invalidate(&self, database: DatabaseId) { self.pool.evict(Some(database), false); }
    pub fn shutdown(&self) { self.pool.evict(None, true); }

    pub fn inspect(&self, image: &[u8], cancel: &dyn Fn() -> CasResult<()>) -> CasResult<ClrInspection> {
        let _depth = Depth::enter()?;
        let limit = self.limit();
        let mut lease = self.pool.acquire(DatabaseId(0), None, limit, cancel)?;
        let mut body = Encode::default();
        if image.is_empty() { return Err(protocol()); }
        body.bytes(image, MAX_ASSEMBLY)?;
        lease.send(Frame::Inspect, body, cancel)?;
        let bytes = lease.result(cancel)?;
        let mut read = Decode(&bytes);
        let assembly = identity(&mut read)?;
        let module_version_id = read.fixed()?;
        let architecture = read.text(64)?;
        let references = (0..read.count(4096, 24)?).map(|_| identity(&mut read)).collect::<CasResult<_>>()?;
        let mut total_methods = 0;
        let classes = (0..read.count(131_072, 13)?).map(|_| {
            let name = read.text(8192)?;
            let attributes = read.uint()?;
            let aggregate = read.bool()?;
            let count = read.count(262_144 - total_methods, 19)?;
            total_methods += count;
            let methods = (0..count).map(|_| {
                let name = read.text(8192)?;
                let attributes = read.uint()?;
                let generic = read.bool()?;
                let return_type = read.text(32768)?;
                let parameters = (0..read.count(MAX_FIELDS, 12)?).map(|_| Ok(ClrParameter {
                    name: read.text(8192)?, type_name: read.text(32768)?, attributes: read.uint()?,
                })).collect::<CasResult<_>>()?;
                Ok(ClrMethod { name, attributes, generic, return_type, parameters, data_access_read: read.bool()?,
                    system_data_access_read: read.bool()?, fill_row_method: read.text(8192)? })
            }).collect::<CasResult<_>>()?;
            Ok(ClrClass { name, attributes, aggregate, methods })
        }).collect::<CasResult<_>>()?;
        read.end()?;
        lease.reuse = true;
        Ok(ClrInspection { assembly, references, classes, module_version_id, architecture })
    }

    pub fn inspect_udt(&self, module: &ClrModule<'_>, cancel: &dyn Fn() -> CasResult<()>) -> CasResult<ClrUdt> {
        let mut body = Encode(vec![0]);
        body.text(module.class, 4096)?;
        let (bytes, mut lease) = self.udt_request(module, body, cancel)?;
        let mut read = Decode(&bytes);
        let udt = ClrUdt {
            maximum: read.int()?, fixed_length: read.bool()?, byte_ordered: read.bool()?, native: read.bool()?,
            assembly_qualified_name: read.text(8192)?,
        };
        read.end()?;
        if !matches!(udt.maximum, -1 | 1..=8000) || (udt.fixed_length && udt.maximum == -1)
            || (udt.native && !udt.fixed_length) || udt.assembly_qualified_name.contains('\0')
            || !udt.assembly_qualified_name.strip_prefix(module.class).is_some_and(|name| name.starts_with(", ")) {
            return Err(protocol());
        }
        lease.reuse = true;
        Ok(udt)
    }

    pub fn udt_batch(&self, module: &ClrModule<'_>, info: &ClrUdt, call: ClrUdtCall<'_>, rows: &[Vec<SqlValue>],
        cancel: &dyn Fn() -> CasResult<()>) -> CasResult<Vec<SqlValue>> {
        let mut body = Encode(vec![call.op as u8]);
        body.text(module.class, 4096)?;
        body.text(call.member, 4096)?;
        body.byte(call.result as u8)?;
        body.count(call.arguments.len(), MAX_FIELDS)?;
        for &ty in call.arguments { body.byte(ty as u8)?; }
        let count_offset = body.0.len();
        body.uint(0)?;
        let header = body.0;
        let mut body = Encode(header.clone());
        let mut remaining = rows;
        let mut result = Vec::with_capacity(rows.len());
        let mut count = 0;
        let mut response_bytes = 5;
        let mut memory = u64::from(self.pool.config.memory_mib) * 1024 * 1024;
        let limit = self.limit();
        let _depth = Depth::enter()?;
        let mut lease = self.pool.acquire(module.database, Some(module.assemblies), limit, cancel)?;
        lease.routine = Some(module.class.to_owned());
        for row in rows {
            lease.check(cancel)?;
            let mut encoded = Encode::default();
            encoded.row(row, call.arguments)?;
            let output = if call.op == ClrUdtOp::Validate { encoded.0.len() }
                else if call.udt_result && info.maximum > 0 { 5 + info.maximum as usize }
                else if matches!(call.result, ClrType::Text | ClrType::Binary | ClrType::Xml) { MAX_FRAME - 5 }
                else { 32 };
            if count > 0 && udt_block_full(count, body.0.len(), encoded.0.len(), response_bytes, output) {
                let (block, rest) = remaining.split_at(count);
                body.0[count_offset..][..4].copy_from_slice(&(count as u32).to_le_bytes());
                Self::udt_block(&mut lease, body, info, &call, block, &mut result, &mut memory, cancel)?;
                remaining = rest;
                count = 0;
                response_bytes = 5;
                body = Encode(header.clone());
            }
            if body.0.len() + encoded.0.len() >= MAX_FRAME { return Err(protocol()); }
            body.0.extend(encoded.0);
            count += 1;
            response_bytes += output;
        }
        body.0[count_offset..][..4].copy_from_slice(&(count as u32).to_le_bytes());
        Self::udt_block(&mut lease, body, info, &call, remaining, &mut result, &mut memory, cancel)?;
        lease.reuse = true;
        Ok(result)
    }

    #[allow(clippy::too_many_arguments)]
    fn udt_block(lease: &mut Lease, body: Encode, info: &ClrUdt, call: &ClrUdtCall<'_>, rows: &[Vec<SqlValue>],
        result: &mut Vec<SqlValue>, memory: &mut u64, cancel: &dyn Fn() -> CasResult<()>) -> CasResult<()> {
        lease.send(Frame::Udt, body, cancel)?;
        let bytes = lease.result(cancel)?;
        let mut read = Decode(&bytes);
        if read.count(rows.len(), 1)? != rows.len() { return Err(protocol()); }
        for row in rows {
            let value = read.value(Some(call.result))?;
            if call.udt_result {
                match &value {
                    SqlValue::Null => (),
                    SqlValue::Bytes(bytes) if info.maximum == -1 || (bytes.len() <= info.maximum as usize
                        && (!info.fixed_length || bytes.len() == info.maximum as usize)) => (),
                    _ => return Err(protocol()),
                }
            }
            if call.op == ClrUdtOp::Validate && Some(&value) != row.first() { return Err(protocol()); }
            let payload = match &value { SqlValue::Bytes(bytes) => bytes.capacity(), SqlValue::String(text) => text.capacity(), _ => 0 };
            *memory = memory.checked_sub((std::mem::size_of::<SqlValue>() + payload) as u64).ok_or_else(|| CasError::Sql {
                number: 6532, message: "O lote de UDT excedeu o limite de memória do CLR.".into(),
            })?;
            result.push(value);
        }
        read.end()
    }

    pub fn udt_member(&self, module: &ClrModule<'_>, op: ClrUdtOp, member: &str,
        cancel: &dyn Fn() -> CasResult<()>) -> CasResult<ClrUdtMember> {
        let mut body = Encode(vec![9]);
        body.text(module.class, 4096)?;
        body.text(member, 4096)?;
        body.byte(op as u8)?;
        let (bytes, mut lease) = self.udt_request(module, body, cancel)?;
        let mut read = Decode(&bytes);
        let kind = |read: &mut Decode<'_>| -> CasResult<_> {
            let kind = ClrType::tag(read.byte()?)?;
            let udt = read.bool()?;
            if udt && kind != ClrType::Binary { return Err(protocol()); }
            Ok((kind, udt))
        };
        let result = kind(&mut read)?;
        let arguments = (0..read.count(MAX_FIELDS, 2)?).map(|_| kind(&mut read)).collect::<CasResult<_>>()?;
        read.end()?;
        lease.reuse = true;
        Ok(ClrUdtMember { result, arguments })
    }

    fn udt_request(&self, module: &ClrModule<'_>, body: Encode, cancel: &dyn Fn() -> CasResult<()>) -> CasResult<(Vec<u8>, Lease)> {
        let _depth = Depth::enter()?;
        let mut lease = self.pool.acquire(module.database, Some(module.assemblies), self.limit(), cancel)?;
        lease.routine = Some(module.class.to_owned());
        lease.send(Frame::Udt, body, cancel)?;
        let bytes = lease.result(cancel)?;
        Ok((bytes, lease))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn scalar_batch(&self, module: &ClrModule<'_>, types: &[ClrType], result: ClrType, rows: &[Vec<SqlValue>],
        read_only_context: bool, callbacks: &mut dyn ClrCallbacks, cancel: &dyn Fn() -> CasResult<()>) -> CasResult<(Vec<SqlValue>, Option<CasError>)> {
        let mut body = call_body(1, module, types, &[result], &vec![false; types.len()])?;
        body.count(rows.len(), CLR_BLOCK)?;
        for row in rows { body.row(row, types)?; }
        let (bytes, mut lease) = self.invoke(module, body, Mode::Scalar(read_only_context), callbacks, cancel)?;
        let mut read = Decode(&bytes);
        let count = read.count(rows.len(), 1)?;
        let result = (0..count).map(|_| read.value(Some(result))).collect::<CasResult<_>>()?;
        let error = if count == rows.len() { None } else { Some(lease.error(&mut read)?) };
        read.end()?;
        lease.reuse = error.is_none();
        Ok((result, error))
    }

    pub fn procedure(&self, module: &ClrModule<'_>, types: &[ClrType], output: &[bool], row: &[SqlValue],
        callbacks: &mut dyn ClrCallbacks, cancel: &dyn Fn() -> CasResult<()>) -> CasResult<ClrProcedureResult> {
        let mut body = call_body(2, module, types, &[], output)?;
        body.row(row, types)?;
        let (bytes, mut lease) = self.invoke(module, body, Mode::Procedure, callbacks, cancel)?;
        let mut read = Decode(&bytes);
        let return_status = read.int()?;
        if read.count(MAX_FIELDS, 5)? != output.iter().filter(|&&out| out).count() { return Err(protocol()); }
        let mut values = Vec::new();
        for (index, &is_output) in output.iter().enumerate() {
            if is_output {
                if read.uint()? as usize != index { return Err(protocol()); }
                values.push((index, read.value(Some(types[index]))?));
            }
        }
        read.end()?;
        lease.reuse = true;
        Ok(ClrProcedureResult { return_status, output: values })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn table(&self, module: &ClrModule<'_>, types: &[ClrType], columns: &[ClrType], row: &[SqlValue],
        read_only_context: bool, callbacks: &mut dyn ClrCallbacks, cancel: &dyn Fn() -> CasResult<()>) -> CasResult<()> {
        let mut body = call_body(3, module, types, columns, &vec![false; types.len()])?;
        body.row(row, types)?;
        let (bytes, mut lease) = self.invoke(module, body, Mode::Table(columns, read_only_context), callbacks, cancel)?;
        Decode(&bytes).end()?;
        lease.reuse = true;
        Ok(())
    }

    pub fn trigger(&self, module: &ClrModule<'_>, action: ClrTriggerAction, updated: &[bool], callbacks: &mut dyn ClrCallbacks,
        cancel: &dyn Fn() -> CasResult<()>) -> CasResult<()> {
        let mut body = call_body(4, module, &[], &[], &[])?;
        body.byte(action as u8)?;
        body.count(updated.len(), MAX_FIELDS)?;
        for &column in updated { body.byte(column as u8)?; }
        let (bytes, mut lease) = self.invoke(module, body, Mode::Procedure, callbacks, cancel)?;
        Decode(&bytes).end()?;
        lease.reuse = true;
        Ok(())
    }

    pub fn aggregate(&self, module: &ClrModule<'_>, types: &[ClrType], result: ClrType,
        cancel: &dyn Fn() -> CasResult<()>) -> CasResult<ClrAggregate> {
        let depth = Depth::enter()?;
        let body = call_body(5, module, types, &[result], &vec![false; types.len()])?;
        let mut lease = self.pool.acquire(module.database, Some(module.assemblies), self.limit(), cancel)?;
        lease.routine = Some(module.class.to_owned());
        lease.send(Frame::Call, body, cancel)?;
        Decode(&lease.result(cancel)?).end()?;
        Ok(ClrAggregate { lease, types: types.to_vec(), result, _depth: depth })
    }

    fn limit(&self) -> Instant { Instant::now() + Duration::from_secs(self.pool.config.timeout_seconds) }

    fn invoke(&self, module: &ClrModule<'_>, body: Encode, mode: Mode<'_>, callbacks: &mut dyn ClrCallbacks,
        cancel: &dyn Fn() -> CasResult<()>) -> CasResult<(Vec<u8>, Lease)> {
        let _depth = Depth::enter()?;
        let mut lease = self.pool.acquire(module.database, Some(module.assemblies), self.limit(), cancel)?;
        lease.routine = Some(format!("{}.{}", module.class, module.method));
        lease.send(Frame::Call, body, cancel)?;
        let mut pipe = None;
        loop {
            let (frame, data) = lease.recv(cancel)?;
            let mut read = Decode(&data);
            match frame {
                Frame::Result if pipe.is_none() => return Ok((data, lease)),
                Frame::Execute if pipe.is_none() && mode.context() => {
                    let command = command(&mut read)?;
                    read.end()?;
                    lease.context(command, mode, callbacks, &mut pipe, cancel)?;
                }
                Frame::Rows | Frame::Message => event(frame, read, mode, &mut pipe, callbacks)?,
                _ => return Err(protocol()),
            }
        }
    }
}

fn udt_block_full(count: usize, request: usize, row: usize, response: usize, output: usize) -> bool {
    count == CLR_BLOCK || request + row >= MAX_FRAME || response + output > MAX_FRAME
}

#[cfg(test)]
#[test]
fn lotes_udt_respeitam_entrada_e_saida_do_quadro() {
    let large = 33 * 1024 * 1024;
    assert!(udt_block_full(1, large, large, 32, 32));
    assert!(udt_block_full(1, 32, 32, large, large));
    assert!(udt_block_full(CLR_BLOCK, 32, 32, 32, 32));
    assert!(!udt_block_full(1, large, 32, 32, large));
}

impl Drop for ClrHost { fn drop(&mut self) { self.shutdown(); } }

#[derive(Clone, Copy)]
enum Mode<'a> { Scalar(bool), Procedure, Table(&'a [ClrType], bool) }
impl Mode<'_> { fn context(self) -> bool { match self { Self::Scalar(allowed) | Self::Table(_, allowed) => allowed, Self::Procedure => true } } }

fn identity(read: &mut Decode<'_>) -> CasResult<ClrIdentity> {
    let identity = ClrIdentity { name: read.text(8192)?, version: [read.short()?, read.short()?, read.short()?, read.short()?],
        culture: read.text(8192)?, public_key_or_token: read.bytes(16384)?.to_vec(), flags: read.uint()?,
        public_key_token: read.bytes(8)?.to_vec(), framework: read.bool()? };
    if identity.name.is_empty() || identity.name.contains('\0') { return Err(protocol()); }
    Ok(identity)
}

fn call_body(mode: u8, module: &ClrModule<'_>, arguments: &[ClrType], result: &[ClrType], output: &[bool]) -> CasResult<Encode> {
    if output.len() != arguments.len() || module.class.is_empty() || (mode != 5 && module.method.is_empty()) { return Err(protocol()); }
    let mut body = Encode::default();
    body.byte(mode)?;
    body.text(module.class, 4096)?;
    body.text(module.method, 4096)?;
    for types in [arguments, result] {
        body.count(types.len(), MAX_FIELDS)?;
        for &kind in types { body.byte(kind as u8)?; }
    }
    body.count(output.len(), MAX_FIELDS)?;
    for &out in output { body.byte(out as u8)?; }
    Ok(body)
}

fn declared_size(kind: Option<ClrDbType>, size: i32, parameter: bool) -> CasResult<i32> {
    use ClrDbType::*;
    let (min, inline_max) = match kind {
        Some(Binary | Char) => (0, 8000),
        Some(NChar) => (0, 4000),
        Some(Timestamp) => (0, 8),
        Some(VarBinary | VarChar) => (-1, 8000),
        Some(NVarChar) => (-1, 4000),
        Some(Text | Image) => (-1, if parameter { 8000 } else { 0 }),
        Some(NText) => (-1, if parameter { 4000 } else { 0 }),
        _ => (-1, i32::MAX),
    };
    if (min..=inline_max).contains(&size) { return Ok(size); }
    // ADO.NET promove SqlParameter acima do limite em linha para MAX.
    if parameter && size > inline_max && match kind {
        Some(VarBinary | VarChar | NVarChar | Text | Image) => true,
        Some(NText) => size <= i32::MAX / 2,
        _ => false,
    } {
        return Ok(-1);
    }
    Err(protocol())
}

fn columns(read: &mut Decode<'_>) -> CasResult<Vec<ClrResultColumn>> {
    let count = read.count(MAX_FIELDS, 14)?;
    if count == 0 { return Err(protocol()); }
    (0..count).map(|_| {
        let column = ClrColumn { name: read.text(8192)?, db_type: ClrDbType::decode(read.int()?)? };
        let size = declared_size(Some(column.db_type), read.int()?, false)?;
        let precision = read.byte()?;
        let scale = read.byte()?;
        if precision > 38 || scale > 38 || (precision != 0 && scale > precision)
            || (matches!(column.db_type, ClrDbType::Time | ClrDbType::DateTime2 | ClrDbType::DateTimeOffset) && scale > 7) {
            return Err(protocol());
        }
        Ok(ClrResultColumn { column, size, precision, scale })
    }).collect()
}

fn event(frame: Frame, mut read: Decode<'_>, mode: Mode<'_>, pipe: &mut Option<Vec<ClrType>>, callbacks: &mut dyn ClrCallbacks) -> CasResult<()> {
    let event = match (frame, mode) {
        (Frame::Message, Mode::Procedure) if pipe.is_none() => ClrEvent::Message(read.text(16_384)?),
        (Frame::Rows, Mode::Table(types, _)) if read.byte()? == 4 => {
            let count = read.count(CLR_BLOCK, 4)?;
            if count == 0 { return Err(protocol()); }
            ClrEvent::TableRows((0..count).map(|_| read.row(types)).collect::<CasResult<_>>()?)
        }
        (Frame::Rows, Mode::Procedure) => match read.byte()? {
            0 if pipe.is_none() => {
                let columns = columns(&mut read)?;
                *pipe = Some(columns.iter().map(|column| column.column.db_type.wire_type()).collect());
                ClrEvent::ResultStart(columns)
            }
            1 => ClrEvent::ResultRow(read.row(pipe.as_deref().ok_or_else(protocol)?)?),
            2 if pipe.take().is_some() => ClrEvent::ResultEnd,
            _ => return Err(protocol()),
        },
        _ => return Err(protocol()),
    };
    read.end()?;
    callbacks.event(event)
}

fn command(read: &mut Decode<'_>) -> CasResult<ClrCommand> {
    let text = read.text(MAX_FRAME)?;
    if text.is_empty() || text.contains('\0') { return Err(protocol()); }
    let kind = match read.int()? { 1 => ClrCommandType::Text, 4 => ClrCommandType::StoredProcedure, _ => return Err(protocol()) };
    let mut names = HashSet::new();
    let parameters = (0..read.count(2100, 19)?).map(|_| {
        let name = read.text(512)?;
        let identifier = name.strip_prefix('@').unwrap_or(&name);
        if identifier.is_empty() || !identifier.chars().all(|ch| ch.is_alphanumeric() || matches!(ch, '_' | '#' | '$'))
            || !names.insert(identifier.to_lowercase()) { return Err(protocol()); }
        let direction = match read.int()? {
            1 => ClrDirection::Input, 2 => ClrDirection::Output, 3 => ClrDirection::InputOutput,
            6 if kind == ClrCommandType::StoredProcedure => ClrDirection::ReturnValue, _ => return Err(protocol()),
        };
        let db_type = match read.int()? { -1 => None, value => Some(ClrDbType::decode(value)?) };
        let size = declared_size(db_type, read.int()?, true)?;
        let precision = read.byte()?;
        let scale = read.byte()?;
        if precision > 38 || scale > 38 || (precision != 0 && scale > precision) { return Err(protocol()); }
        let value = read.value(db_type.map(ClrDbType::wire_type))?;
        Ok(ClrCommandParameter { name, direction, db_type, size, precision, scale, value })
    }).collect::<CasResult<Vec<_>>>()?;
    if parameters.iter().filter(|p| p.direction == ClrDirection::ReturnValue).count() > 1 { return Err(protocol()); }
    Ok(ClrCommand { text, kind, parameters })
}

thread_local! { static DEPTH: Cell<u8> = const { Cell::new(0) }; }
struct Depth(PhantomData<Rc<()>>);
impl Depth {
    fn enter() -> CasResult<Self> {
        DEPTH.with(|depth| {
            if depth.get() >= 32 { return Err(failure("Limite de 32 níveis de chamada CLR.")); }
            depth.set(depth.get() + 1);
            Ok(Self(PhantomData))
        })
    }
}
impl Drop for Depth { fn drop(&mut self) { DEPTH.with(|depth| depth.set(depth.get() - 1)); } }

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> { mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner) }

impl Pool {
    fn evict(&self, database: Option<DatabaseId>, stop: bool) {
        let mut state = lock(&self.state);
        state.stopped |= stop;
        state.slots.retain(|_, slot| {
            if database.is_none_or(|database| slot.database == database) { slot.worker.stop(); false } else { true }
        });
        self.changed.notify_all();
    }

    fn acquire(self: &Arc<Self>, database: DatabaseId, bundle: Option<&[&[u8]]>, deadline: Instant,
        cancel: &dyn Fn() -> CasResult<()>) -> CasResult<Lease> {
        if let Some(bundle) = bundle {
            if !(1..=256).contains(&bundle.len()) || bundle.iter().any(|image| !(1..=MAX_ASSEMBLY).contains(&image.len()))
                || 4 + bundle.iter().map(|image| 4 + image.len() as u64).sum::<u64>() >= MAX_FRAME as u64 { return Err(protocol()); }
        }
        loop {
            checkpoint(deadline, self.config.timeout_seconds, cancel)?;
            let mut state = lock(&self.state);
            if state.stopped { return Err(failure("CLR encerrado.")); }
            let match_idle = state.slots.iter().find_map(|(&id, slot)| {
                slot.idle.as_ref().filter(|(_, worker)| slot.database == database && same_bundle(&worker.bundle, bundle.unwrap_or_default())).map(|_| id)
            });
            if let Some(id) = match_idle {
                let worker = state.slots.get_mut(&id).and_then(|slot| slot.idle.take()).map(|(_, worker)| worker);
                drop(state);
                let lease = Lease::new(self, id, worker, deadline);
                #[cfg(target_os = "macos")]
                lease.worker()?.process.set_idle(false);
                if lease.worker()?.process.running() { return Ok(lease); }
                drop(lease);
                continue;
            }
            if state.slots.len() == PROCESSES {
                if let Some((&id, _)) = state.slots.iter().filter_map(|(id, slot)| slot.idle.as_ref().map(|(since, _)| (id, since))).min_by_key(|(_, since)| *since) {
                    if let Some(slot) = state.slots.remove(&id) { slot.worker.stop(); }
                } else {
                    if DEPTH.with(Cell::get) > 1 { return Err(failure("Sem auxiliar livre para chamada CLR aninhada.")); }
                    drop(self.changed.wait_timeout(state, POLL).unwrap_or_else(std::sync::PoisonError::into_inner));
                    continue;
                }
            }
            let id = state.next;
            state.next += 1;
            let process = Arc::new(Process::default());
            state.slots.insert(id, Slot { database, worker: process.clone(), idle: None });
            drop(state);
            let mut lease = Lease::new(self, id, None, deadline);
            let (result, receive) = mpsc::channel();
            self.launcher.send(Launch { process, result }).map_err(|_| failure("Inicializador CLR encerrado."))?;
            loop {
                lease.check(cancel)?;
                match receive.recv_timeout(POLL) {
                    Ok(worker) => { lease.worker = Some(worker?); break; }
                    Err(mpsc::RecvTimeoutError::Timeout) => (),
                    Err(mpsc::RecvTimeoutError::Disconnected) => return Err(failure("Inicializador CLR encerrado.")),
                }
            }
            let (frame, bytes) = lease.recv(cancel)?;
            let mut read = Decode(&bytes);
            if frame != Frame::Hello || read.uint()? != 3 { return Err(failure("Versão incompatível do protocolo CLR; atualize o auxiliar junto com o servidor.")); }
            read.end()?;
            #[cfg(windows)]
            drop(lease.worker.as_mut().ok_or_else(protocol)?.probe.take());
            if let Some(bundle) = bundle {
                let mut load = Encode::default();
                load.count(bundle.len(), 256)?;
                for image in bundle { load.bytes(image, MAX_ASSEMBLY)?; }
                lease.send(Frame::Load, load, cancel)?;
                Decode(&lease.result(cancel)?).end()?;
                lease.worker.as_mut().ok_or_else(protocol)?.bundle = bundle.iter().map(|image| image.to_vec()).collect();
            }
            return Ok(lease);
        }
    }
}

fn same_bundle(stored: &[Vec<u8>], proposed: &[&[u8]]) -> bool {
    stored.len() == proposed.len() && stored.iter().zip(proposed).all(|(stored, proposed)| stored.as_slice() == *proposed)
}

fn reap(weak: Weak<Pool>) {
    while let Some(pool) = weak.upgrade() {
        let mut state = lock(&pool.state);
        state.slots.retain(|_, slot| {
            if slot.idle.as_ref().is_some_and(|(idle, _)| idle.elapsed() >= IDLE || !slot.worker.running()) {
                slot.worker.stop();
                false
            } else { true }
        });
        pool.changed.notify_all();
        if state.stopped { break; }
        drop(pool.changed.wait_timeout(state, Duration::from_secs(1)));
    }
}

fn checkpoint(deadline: Instant, seconds: u64, cancel: &dyn Fn() -> CasResult<()>) -> CasResult<()> {
    cancel()?;
    if Instant::now() >= deadline { return Err(failure(format!("Tempo limite CLR de {seconds} s excedido."))); }
    Ok(())
}

struct Lease { pool: Arc<Pool>, id: u64, worker: Option<Worker>, deadline: Instant, reuse: bool, routine: Option<String> }
impl Lease {
    fn new(pool: &Arc<Pool>, id: u64, worker: Option<Worker>, deadline: Instant) -> Self {
        Self { pool: pool.clone(), id, worker, deadline, reuse: false, routine: None }
    }
    fn worker(&self) -> CasResult<&Worker> { self.worker.as_ref().ok_or_else(protocol) }
    fn check(&self, cancel: &dyn Fn() -> CasResult<()>) -> CasResult<()> { checkpoint(self.deadline, self.pool.config.timeout_seconds, cancel) }
    fn send(&mut self, frame: Frame, body: Encode, cancel: &dyn Fn() -> CasResult<()>) -> CasResult<()> {
        self.worker()?.send(frame, body.0, || self.check(cancel))
    }
    fn recv(&mut self, cancel: &dyn Fn() -> CasResult<()>) -> CasResult<(Frame, Vec<u8>)> {
        let (frame, bytes) = self.worker()?.recv(|| self.check(cancel))?;
        if frame == Frame::Error {
            let mut read = Decode(&bytes);
            let error = self.error(&mut read)?;
            read.end()?;
            return Err(error);
        }
        Ok((frame, bytes))
    }

    fn error(&self, read: &mut Decode<'_>) -> CasResult<CasError> {
        let number = read.int()?;
        let kind = read.text(8192)?;
        let message = read.text(8192)?;
        if !matches!(number, 6234 | 6235 | 6506 | 6522 | 6532 | 6556 | 6592) { return Err(protocol()); }
        let routine = self.routine.as_deref().map_or_else(|| "CLR".to_owned(), |name| format!("CLR ({name})"));
        Ok(CasError::Sql { number, message: format!("{routine}: {kind}: {message}") })
    }
    fn result(&mut self, cancel: &dyn Fn() -> CasResult<()>) -> CasResult<Vec<u8>> {
        let (frame, data) = self.recv(cancel)?;
        if frame != Frame::Result { return Err(protocol()); }
        Ok(data)
    }

    fn context(&mut self, command: ClrCommand, mode: Mode<'_>, callbacks: &mut dyn ClrCallbacks, pipe: &mut Option<Vec<ClrType>>,
        cancel: &dyn Fn() -> CasResult<()>) -> CasResult<()> {
        let output: Vec<_> = command.parameters.iter().map(|p| (p.direction, p.db_type.map(ClrDbType::wire_type))).collect();
        let result = callbacks.execute(command, !matches!(mode, Mode::Procedure), self.deadline);
        self.check(cancel)?;
        let result = match result {
            Ok(result) => result,
            Err(error @ CasError::Sql { number: 596 | 3617, .. }) => return Err(error),
            Err(CasError::Sql { number, message }) => {
                let mut body = Encode::default();
                body.int(number)?;
                body.text(&message, MAX_FRAME)?;
                return self.send(Frame::Error, body, cancel);
            }
            Err(error) => return Err(error),
        };
        let mut sent = false;
        let mut send = |body: Encode| -> CasResult<()> {
            if sent {
                loop {
                    let (frame, data) = self.recv(cancel)?;
                    if frame == Frame::Rows && data == [5] { break; }
                    event(frame, Decode(&data), mode, pipe, callbacks)?;
                }
            }
            self.send(Frame::Rows, body, cancel)?;
            sent = true;
            Ok(())
        };

        for set in result.sets {
            if set.columns.is_empty() { return Err(protocol()); }
            let mut body = Encode::default();
            body.byte(0)?;
            body.count(set.columns.len(), MAX_FIELDS)?;
            let mut types = Vec::with_capacity(set.columns.len());
            for column in set.columns {
                body.text(&column.name, 8192)?;
                body.int(column.db_type as i32)?;
                types.push(column.db_type.wire_type());
            }
            send(body)?;
            let mut body = Encode(vec![1, 0, 0, 0, 0]);
            let mut count = 0u32;
            for row in set.rows {
                let mut encoded = Encode::default();
                encoded.row(&row, &types)?;
                if count != 0 && (count as usize == CLR_BLOCK || body.0.len() + encoded.0.len() >= MAX_FRAME) {
                    body.0[1..5].copy_from_slice(&count.to_le_bytes());
                    send(body)?;
                    body = Encode(vec![1, 0, 0, 0, 0]);
                    count = 0;
                }
                if body.0.len() + encoded.0.len() >= MAX_FRAME { return Err(protocol()); }
                body.0.extend(encoded.0);
                count += 1;
            }
            if count != 0 { body.0[1..5].copy_from_slice(&count.to_le_bytes()); send(body)?; }
            send(Encode(vec![2]))?;
        }
        let mut body = Encode::default();
        body.byte(3)?;
        body.int(result.rows_affected)?;
        body.count(result.output.len(), 2100)?;
        let mut sent_output = HashSet::new();
        for (index, value) in result.output {
            let (direction, kind) = output.get(index).copied().ok_or_else(protocol)?;
            if direction == ClrDirection::Input || !sent_output.insert(index) { return Err(protocol()); }
            body.uint(index as u32)?;
            body.value(&value, if direction == ClrDirection::ReturnValue { Some(ClrType::Int) } else { kind })?;
        }
        send(body)
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let mut state = lock(&self.pool.state);
        if let Some(slot) = state.slots.get_mut(&self.id) {
            if self.reuse && slot.worker.running() {
                #[cfg(target_os = "macos")]
                slot.worker.set_idle(true);
                slot.idle = self.worker.take().map(|worker| (Instant::now(), worker));
            } else if let Some(slot) = state.slots.remove(&self.id) { slot.worker.stop(); }
        }
        self.pool.changed.notify_all();
    }
}

pub struct ClrAggregate {
    lease: Lease,
    types: Vec<ClrType>,
    result: ClrType,
    // A reserva volta ao pool antes de diminuir a profundidade desta thread.
    _depth: Depth,
}
impl ClrAggregate {
    pub fn init(&mut self, group: u32, cancel: &dyn Fn() -> CasResult<()>) -> CasResult<()> {
        self.step(group_op(0, group)?, cancel)
    }
    pub fn accumulate(&mut self, group: u32, rows: &[Vec<SqlValue>], cancel: &dyn Fn() -> CasResult<()>) -> CasResult<()> {
        let mut body = group_op(1, group)?;
        body.count(rows.len(), CLR_BLOCK)?;
        for row in rows { body.row(row, &self.types)?; }
        self.step(body, cancel)
    }
    pub fn merge(&mut self, target: u32, source: u32, cancel: &dyn Fn() -> CasResult<()>) -> CasResult<()> {
        let mut body = group_op(2, target)?;
        body.uint(source)?;
        self.step(body, cancel)
    }
    pub fn terminate(&mut self, group: u32, cancel: &dyn Fn() -> CasResult<()>) -> CasResult<SqlValue> {
        let result = (|| {
            self.lease.send(Frame::Rows, group_op(3, group)?, cancel)?;
            let (frame, data) = self.lease.recv(cancel)?;
            let mut read = Decode(&data);
            if frame != Frame::Rows || read.uint()? != group { return Err(protocol()); }
            let value = read.value(Some(self.result))?;
            read.end()?;
            Decode(&self.lease.result(cancel)?).end()?;
            Ok(value)
        })();
        if result.is_err() { if let Ok(worker) = self.lease.worker() { worker.process.stop(); } }
        result
    }
    pub fn finish(mut self, cancel: &dyn Fn() -> CasResult<()>) -> CasResult<()> {
        self.step(Encode(vec![4]), cancel)?;
        self.lease.reuse = true;
        Ok(())
    }
    fn step(&mut self, body: Encode, cancel: &dyn Fn() -> CasResult<()>) -> CasResult<()> {
        let result = (|| { self.lease.send(Frame::Rows, body, cancel)?; Decode(&self.lease.result(cancel)?).end() })();
        if result.is_err() { if let Ok(worker) = self.lease.worker() { worker.process.stop(); } }
        result
    }
}

fn group_op(op: u8, id: u32) -> CasResult<Encode> {
    let mut body = Encode(vec![op]);
    body.uint(id)?;
    Ok(body)
}
