//! Formato de hash Ledger v1, imutável. Inteiros little-endian; bytes variáveis precedidos de u64.
//! Linha: [1, 0], operação u8 (1 início, 2 fim), object_id i32, e para cada coluna não nula:
//! ordinal u32 (base 1), tipo base UTF-8 minúsculo com comprimento, tipo do valor u8 e valor.
//! Ordinais seguem o esquema físico; nomes, comprimentos, collation e nulabilidade podem mudar.
//! O fim de uma versão entra só no hash da operação 2; o hash da operação 1 ignora essas colunas.
//! Valores: bool=1/u8, i8=2, i16=3, i32=4, i64=5, f32=6 e f64=7 (bits), decimal=8/i128+u8,
//! texto=9/UTF-8, binário=10, date=11/i32, time=12/i64, datetime=13/i64,
//! datetimeoffset=14/i64+i32, GUID=15/16 bytes. Unidades iguais às de SqlValue.
//! Merkle: SHA-256([1,1]+esquerda+direita), nó ímpar promovido; vazio = SHA-256([1,1]).
//! Folha de transação: SHA-256([1,2]+ valores codificados em ordem de catálogo).
//! Bloco: SHA-256([1,3]+ valores codificados em ordem de catálogo).
//! Histórico de esquema: SHA-256([1,4 ou 5]+valores de catálogo), na ordem da sequência da transação.
//! Esquema atual: SHA-256([1,6]+descrição canônica). table_hashes v2 mantém a lista v1,
//! seguida dos 32 bytes da raiz de eventos, do número de esquemas u32 e de pares object_id i32 + SHA-256.

use super::*;
use cassql_catalog::{LedgerGeneratedColumn, LedgerGeneratedKind as Generated, LedgerMeta, LedgerType};
use cassql_auth::Permission;
use cassql_plan::{BindContext, Binder, BoundColumn, BoundTableRef};
use cassql_sql_parser::{DeclareItem, FunctionArg, LedgerGeneratedKind as AstGenerated, LedgerOptions};
use cassql_txn::LedgerChange;
use cassql_core::sha256;
pub mod verify;
pub(super) use verify::{clean_snapshots, system_proc};

pub(super) const TRANSACTIONS: &str = "database_ledger_transactions";
pub(super) const BLOCKS: &str = "database_ledger_blocks";
const TABLE_HISTORY: &str = "ledger_table_history";
const COLUMN_HISTORY: &str = "ledger_column_history";
const BLOCK_SIZE: usize = 100_000;

#[derive(Default)]
pub(super) struct LedgerState {
    databases: BTreeMap<i32, OpenBlock>,
}

#[derive(Default)]
struct OpenBlock {
    id: i64,
    previous: [u8; 32],
    leaves: Vec<[u8; 32]>,
    last_time: Option<i64>,
}

pub(super) struct Commit {
    database_id: i32,
    transaction: [u8; 32],
    closed: Option<[u8; 32]>,
    time: i64,
}

/// Transação de um conjunto replicado e o lugar dela no livro.
pub(super) struct Placed { block: i64, ordinal: i64, commit: Commit }

pub(super) fn place(database_id: i32, row: &[SqlValue], header: Option<&[SqlValue]>) -> CasResult<Placed> {
    let [_, block, ordinal, SqlValue::DateTime(time), ..] = row else { return Err(error(37337, "Transação Ledger incompleta.")); };
    Ok(Placed { block: block.to_i64()?, ordinal: ordinal.to_i64()?, commit: Commit {
        database_id, transaction: hash_transaction(row)?, closed: header.map(hash_block).transpose()?, time: *time,
    } })
}

fn now_ticks() -> i64 {
    let now = cassql_core::det::now_utc();
    now.timestamp() * 10_000_000 + i64::from(now.timestamp_subsec_nanos() / 100)
}

fn bytes(to: &mut Vec<u8>, value: &[u8]) {
    to.extend_from_slice(&(value.len() as u64).to_le_bytes());
    to.extend_from_slice(value);
}

fn encode(to: &mut Vec<u8>, value: &SqlValue) -> CasResult<()> {
    macro_rules! fixed {
        ($tag:literal, $v:expr) => {{ to.push($tag); to.extend_from_slice(&$v.to_le_bytes()); }};
    }
    match value {
        SqlValue::Bool(v) => to.extend_from_slice(&[1, u8::from(*v)]),
        SqlValue::I8(v) => fixed!(2, v),
        SqlValue::I16(v) => fixed!(3, v),
        SqlValue::I32(v) => fixed!(4, v),
        SqlValue::I64(v) => fixed!(5, v),
        SqlValue::F32(v) => fixed!(6, v.to_bits()),
        SqlValue::F64(v) => fixed!(7, v.to_bits()),
        SqlValue::Decimal { value, scale } => { fixed!(8, value); to.push(*scale); }
        SqlValue::String(v) => { to.push(9); bytes(to, v.as_bytes()); }
        SqlValue::Bytes(v) => { to.push(10); bytes(to, v); }
        SqlValue::Date(v) => fixed!(11, v),
        SqlValue::Time(v) => fixed!(12, v),
        SqlValue::DateTime(v) => fixed!(13, v),
        SqlValue::DateTimeOffset(v, offset) => { fixed!(14, v); to.extend_from_slice(&offset.to_le_bytes()); }
        SqlValue::Guid(v) => { to.push(15); to.extend_from_slice(v); }
        SqlValue::Null | SqlValue::Vector(_) => return Err(error(37338, "Valor não codificável no hash Ledger.")),
    }
    Ok(())
}

pub fn hash_row(table: &TableMeta, values: &[SqlValue], end: bool) -> CasResult<[u8; 32]> {
    if values.len() > table.columns.len() {
        return Err(error(37338, "Linha Ledger tem mais valores que colunas."));
    }
    let mut data = vec![1, 0, if end { 2 } else { 1 }];
    data.extend_from_slice(&table.object_id.to_le_bytes());
    for (i, (column, value)) in table.columns.iter().zip(values).enumerate() {
        if value.is_null() || !end && table.ledger_generated(&column.name).is_some_and(|col| {
            matches!(col.kind, Generated::TransactionIdEnd | Generated::SequenceNumberEnd)
        }) { continue; }
        data.extend_from_slice(&(i as u32 + 1).to_le_bytes());
        let base = column.type_name.split('(').next().unwrap_or_default().trim().to_ascii_lowercase();
        bytes(&mut data, base.as_bytes());
        encode(&mut data, value)?;
    }
    Ok(sha256(&data))
}

pub fn merkle_root(mut leaves: Vec<[u8; 32]>) -> [u8; 32] {
    while leaves.len() > 1 {
        leaves = leaves.chunks(2).map(|pair| {
            if pair.len() == 1 { return pair[0]; }
            let mut data = [0; 66];
            data[0..2].copy_from_slice(&[1, 1]);
            data[2..34].copy_from_slice(&pair[0]);
            data[34..].copy_from_slice(&pair[1]);
            sha256(&data)
        }).collect();
    }
    leaves.first().copied().unwrap_or_else(|| sha256(&[1, 1]))
}

fn hash_catalog_row(tag: u8, row: &[SqlValue]) -> CasResult<[u8; 32]> {
    let mut data = vec![1, tag];
    for value in row { encode(&mut data, value)?; }
    Ok(sha256(&data))
}

pub fn hash_transaction(row: &[SqlValue]) -> CasResult<[u8; 32]> {
    hash_catalog_row(2, row)
}

pub fn hash_block(row: &[SqlValue]) -> CasResult<[u8; 32]> {
    hash_catalog_row(3, row)
}

/// O ID local pode repetir entre líderes; no líder Raft, a identidade vem da posição do log e vale até o fim da transação.
fn transaction_id(txn: &TxnManager, tid: TxnId) -> CasResult<i64> {
    let Some(leader) = crate::change_set::leader() else { return Ok(tid.0 as i64) };
    if let Some(id) = txn.ledger_id(tid) { return Ok(id as i64); }
    let id = leader.ledger_transaction()?;
    txn.set_ledger_id(tid, id);
    Ok(id as i64)
}

fn position(value: usize) -> CasResult<i64> {
    i64::try_from(value).map_err(|_| error(37338, "Sequência Ledger excede bigint."))
}

pub(super) fn decode_row(table: &TableMeta, raw: &[u8]) -> CasResult<Vec<SqlValue>> {
    match serde_json::from_slice(raw) {
        Ok(row) => Ok(row),
        Err(_) if table.ledger.is_none() => Ok(Vec::new()),
        Err(error) => Err(error.into()),
    }
}

fn remember(cat: &CatalogManager, txn: &TxnManager, tid: TxnId, table: &TableMeta,
    sequence: i64, hash: Option<[u8; 32]>,
) -> CasResult<()> {
    let database_id = cat.get_database(&table.database).ok_or_else(|| CasError::NotFound(table.database.clone()))?.database_id;
    txn.record_undo(tid, UndoEntry::Ledger(LedgerChange { database_id, table_id: table.object_id, sequence, hash, schema_event: false }))
}

fn hash_schema(table: &TableMeta, history: Option<&TableMeta>, view: &cassql_catalog::ViewMeta) -> CasResult<[u8; 32]> {
    let mut data = vec![1, 6];
    for source in [Some(table), history].into_iter().flatten() {
        let ledger = source.ledger.as_ref().ok_or_else(|| error(37338, "Metadados Ledger ausentes."))?;
        data.extend_from_slice(&source.object_id.to_le_bytes());
        data.push(match ledger.kind { LedgerType::AppendOnly => 1, LedgerType::Updatable => 2, LedgerType::History => 3 });
        data.push(u8::from(ledger.dropped));
        bytes(&mut data, source.schema.as_bytes());
        bytes(&mut data, source.name.as_bytes());
        data.extend_from_slice(&(source.columns.len() as u32).to_le_bytes());
        for col in &source.columns {
            bytes(&mut data, col.name.as_bytes());
            bytes(&mut data, col.type_name.as_bytes());
            bytes(&mut data, col.collation.as_bytes());
            data.extend_from_slice(&col.max_length.to_le_bytes());
            data.extend_from_slice(&[col.precision, col.scale, col.nullable as u8, col.is_persisted as u8,
                source.ledger_column_dropped(&col.name) as u8]);
            for expr in [&col.default_expr, &col.computed_expr] {
                bytes(&mut data, expr.as_deref().unwrap_or_default().as_bytes());
            }
            let generated = source.ledger_generated(&col.name);
            let kind = generated.and_then(|g| GENERATED.iter().position(|(kind, _)| *kind == g.kind)).map_or(0, |i| i as u8 + 1);
            data.extend_from_slice(&[kind, u8::from(generated.is_some_and(|g| g.hidden))]);
        }
    }
    data.extend_from_slice(&view.object_id.to_le_bytes());
    bytes(&mut data, view.schema.as_bytes());
    bytes(&mut data, view.name.as_bytes());
    bytes(&mut data, view.definition_sql.as_bytes());
    for col in &view.columns {
        bytes(&mut data, col.name.as_bytes());
        bytes(&mut data, col.type_name.as_bytes());
    }
    Ok(sha256(&data))
}

const GENERATED: [(Generated, &str); 4] = [
    (Generated::TransactionIdStart, "ledger_start_transaction_id"),
    (Generated::SequenceNumberStart, "ledger_start_sequence_number"),
    (Generated::TransactionIdEnd, "ledger_end_transaction_id"),
    (Generated::SequenceNumberEnd, "ledger_end_sequence_number"),
];

pub(super) fn error(number: i32, message: impl Into<String>) -> CasError {
    CasError::Sql { number, message: message.into() }
}

pub(super) fn local_only() -> CasResult<()> {
    if cassql_core::det::is_active() && !cassql_core::det::is_raft_sql_v2() {
        return Err(error(40510, "Ledger não é suportado no cluster Raft."));
    }
    Ok(())
}

pub(super) fn check_enable(engine: &Engine, session: &SessionState, db: &str) -> CasResult<()> {
    authorize(engine, session, db, Permission::EnableLedger)
}

pub(super) fn check_digest(engine: &Engine, session: &SessionState, db: &str) -> CasResult<()> {
    authorize(engine, session, db, Permission::GenerateLedgerDigest)
}

pub(super) fn check_alter(engine: &Engine, session: &SessionState, db: &str) -> CasResult<()> {
    authorize(engine, session, db, Permission::AlterLedger)
}

fn authorize(engine: &Engine, session: &SessionState, db: &str, permission: Permission) -> CasResult<()> {
    if session.auth_disabled { return Ok(()); }
    let caller = sec::caller(engine, session);
    engine.auth.authorize_database(&caller, db, permission)
}

pub(super) fn database_enabled(cat: &CatalogManager, db: &str) -> bool {
    cat.get_database(db).and_then(|db| db.ledger.as_ref()).is_some_and(|ledger| ledger.enabled)
}

pub(super) fn reject_type(column: &ColumnMeta) -> CasResult<()> {
    let typ = column.type_name.split('(').next().unwrap_or_default();
    if column.user_type.is_some() || column.clr_type.is_some() || ["xml", "sql_variant", "filestream", "json", "vector"]
        .iter().any(|name| typ.eq_ignore_ascii_case(name))
    {
        return Err(error(37379, format!("Tipo da coluna '{}' não suportado pelo Ledger.", column.name)));
    }
    Ok(())
}

/// Coluna calculada não declara tipo, e o histórico guarda o valor dela numa coluna comum.
/// Expressão sem tipo conhecido fica `sql_variant` e cai na recusa de `reject_type`.
pub(super) fn computed_types(cat: &CatalogManager, db: &str, schema: &str, table: &str,
    ast: &[AstColumnDef], columns: &mut [ColumnMeta],
) -> CasResult<()> {
    let context = table_context(schema, table, columns);
    let binder = Binder::new(cat, db);
    for (ast, col) in ast.iter().zip(columns) {
        let Some(computed) = &ast.computed else { continue };
        // O valor relido divergiria do gravado no histórico.
        if let Err(number) = (Determinism { cat, db, used: HashSet::new() }).expr(&computed.expr, &context) {
            let reason = if number == 4934 { "acessar dados" } else { "ser não determinística" };
            return Err(error(number, format!("A coluna calculada '{}' em tabela Ledger não pode {reason}.", col.name)));
        }
        let kind = binder.infer_computed_type(&computed.expr, &context);
        if kind == SqlType::RowVersion {
            return Err(error(37379, format!("Tipo da coluna '{}' não suportado pelo Ledger.", col.name)));
        }
        set_type(col, &kind);
    }
    Ok(())
}

fn set_type(col: &mut ColumnMeta, kind: &SqlType) {
    // `new` deriva tamanho, precisão e escala do nome do tipo.
    let typed = ColumnMeta::new(col.name.as_str(), eval::sql_type_to_string(kind), col.nullable, col.is_pk);
    (col.type_name, col.max_length, col.precision, col.scale) = (typed.type_name, typed.max_length, typed.precision, typed.scale);
}

/// Dá à coluna calculada o tipo da expressão, em qualquer tabela; `others` são as colunas que a tabela já tem.
/// ponytail: `xml`, `json`, `vector` e tipo em C# seguem `sql_variant`, e `rowversion` vira `binary(8)`, porque a coluna geraria valor.
pub(super) fn infer_computed(cat: &CatalogManager, db: &str, others: &[ColumnMeta], ast: &[AstColumnDef], columns: &mut [ColumnMeta]) {
    // Entrada Raft de formato antigo grava o mesmo que um nó 0.2.3.
    if ast.iter().all(|col| col.computed.is_none()) || cassql_core::det::is_active() && !cassql_core::det::is_raft_sql_v2() { return; }
    let context = table_context("dbo", "", &[others, &*columns].concat());
    let binder = Binder::new(cat, db).for_division();
    for (ast, col) in ast.iter().zip(columns) {
        let Some(computed) = &ast.computed else { continue };
        let kind = match binder.infer_computed_type(&computed.expr, &context) {
            SqlType::Xml | SqlType::Json | SqlType::Vector { .. } | SqlType::ClrUdt(_) => SqlType::SqlVariant,
            SqlType::RowVersion => SqlType::Binary { len: 8 },
            kind => kind,
        };
        set_type(col, &kind);
    }
}

/// Estilos de data determinísticos, conforme "Deterministic and nondeterministic functions" (CAST e CONVERT):
/// https://learn.microsoft.com/sql/relational-databases/user-defined-functions/deterministic-and-nondeterministic-functions
/// e a lista de estilos de "CAST and CONVERT", que também exclui o 130.
fn deterministic_style(style: i64) -> bool {
    matches!(style, 20 | 21) || (style > 100 && !matches!(style, 106 | 107 | 109 | 113 | 130))
}

fn is_text(ty: &SqlType) -> bool {
    matches!(ty, SqlType::Char { .. } | SqlType::VarChar { .. } | SqlType::NChar { .. } | SqlType::NVarChar { .. })
}

fn is_date(ty: &SqlType) -> bool {
    matches!(ty, SqlType::Date | SqlType::Time { .. } | SqlType::DateTime | SqlType::DateTime2 { .. }
        | SqlType::SmallDateTime | SqlType::DateTimeOffset { .. })
}

const NILADIC: [&str; 6] = ["CURRENT_TIMESTAMP", "CURRENT_DATE", "CURRENT_USER", "SESSION_USER", "SYSTEM_USER", "USER"];

/// Recusa (4936 ou 4934) o que daria outro valor na releitura. Forma de expressão ou de comando que a visita não
/// conhece é recusada; função interna fora das listas é aceita.
/// ponytail: funções internas por lista de nomes; `CURRENT_TIMESTAMP` é coluna quando há uma com esse nome, como o avaliador lê.
struct Determinism<'a> {
    cat: &'a CatalogManager,
    db: &'a str,
    /// Funções do usuário alcançadas pela expressão.
    used: HashSet<(String, String)>,
}

impl Determinism<'_> {
    fn kind(&self, expr: &Expr, context: &BindContext) -> SqlType {
        Binder::new(self.cat, self.db).infer_expr_type(expr, context).unwrap_or(SqlType::SqlVariant)
    }

    fn all<'e>(&mut self, exprs: impl IntoIterator<Item = &'e Expr>, context: &BindContext) -> Result<(), i32> {
        exprs.into_iter().try_for_each(|expr| self.expr(expr, context))
    }

    /// Conversão implícita entre texto e data conta como `CONVERT` sem estilo.
    fn mixed<'e>(&self, exprs: impl IntoIterator<Item = &'e Expr>, context: &BindContext) -> Result<(), i32> {
        let kinds: Vec<_> = exprs.into_iter().map(|expr| self.kind(expr, context)).collect();
        if kinds.iter().any(is_text) && kinds.iter().any(is_date) { Err(4936) } else { Ok(()) }
    }

    fn expr(&mut self, expr: &Expr, context: &BindContext) -> Result<(), i32> {
        match expr {
            Expr::Literal(_) | Expr::CompoundIdentifier(_) | Expr::Star | Expr::QualifiedStar(_) | Expr::Default => Ok(()),
            Expr::Identifier(name) => {
                let niladic = NILADIC.iter().any(|item| item.eq_ignore_ascii_case(name));
                if niladic && context.resolve_column(None, name).is_err() { Err(4936) } else { Ok(()) }
            }
            Expr::Variable(name) => if name.starts_with("@@") { Err(4936) } else { Ok(()) },
            Expr::Unary { expr, .. } | Expr::IsNull { expr, .. } | Expr::Collate { expr, .. } => self.expr(expr, context),
            Expr::Binary { left, right, .. } | Expr::IsDistinctFrom { left, right, .. } => {
                self.mixed([&**left, &**right], context)?;
                self.all([&**left, &**right], context)
            }
            Expr::InList { expr, list, .. } => {
                let exprs = || std::iter::once(&**expr).chain(list);
                self.mixed(exprs(), context)?;
                self.all(exprs(), context)
            }
            Expr::Between { expr, low, high, .. } => {
                self.mixed([&**expr, &**low, &**high], context)?;
                self.all([&**expr, &**low, &**high], context)
            }
            Expr::Like { expr, pattern, escape, .. } => self.all([&**expr, &**pattern].into_iter().chain(escape.as_deref()), context),
            Expr::Case { operand, when_clauses, else_result } => {
                let results = when_clauses.iter().map(|(_, then)| then).chain(else_result.as_deref());
                self.mixed(results, context)?;
                if let Some(operand) = operand {
                    self.mixed(std::iter::once(&**operand).chain(when_clauses.iter().map(|(when, _)| when)), context)?;
                }
                self.all(operand.as_deref().into_iter().chain(when_clauses.iter().flat_map(|(when, then)| [when, then]))
                    .chain(else_result.as_deref()), context)
            }
            Expr::Cast { expr: inner, .. } => {
                self.mixed([expr, &**inner], context)?;
                self.expr(inner, context)
            }
            Expr::Convert { expr: inner, style, .. } => {
                let fixed = matches!(style.as_deref(), Some(Expr::Literal(Literal::Int(style))) if deterministic_style(*style));
                if !fixed { self.mixed([expr, &**inner], context)?; }
                self.all(std::iter::once(&**inner).chain(style.as_deref()), context)
            }
            Expr::Function { name, args, over: None, .. } => self.function(name, args, context),
            Expr::Subquery(query) => self.query(query, context),
            Expr::Exists { subquery, .. } => self.query(subquery, context),
            Expr::InSubquery { expr, subquery, .. } | Expr::QuantifiedCompare { left: expr, subquery, .. } => {
                self.expr(expr, context)?;
                self.query(subquery, context)
            }
            _ => Err(4936),
        }
    }

    fn function(&mut self, name: &ObjectName, args: &[FunctionArg], context: &BindContext) -> Result<(), i32> {
        const CALLS: &[&str] = &["GETDATE", "GETUTCDATE", "SYSDATETIME", "SYSUTCDATETIME", "SYSDATETIMEOFFSET", "NEWID",
            "NEWSEQUENTIALID", "CRYPT_GEN_RANDOM", "FORMAT", "PARSE", "TRY_PARSE", "PARSENAME", "ISDATE", "DATENAME",
            "USER_NAME", "USER_ID", "SUSER_NAME", "SUSER_SNAME", "SUSER_ID", "SUSER_SID", "ORIGINAL_LOGIN",
            "DATABASE_PRINCIPAL_ID", "HOST_NAME", "HOST_ID", "APP_NAME", "DB_NAME", "DB_ID", "OBJECT_ID", "OBJECT_NAME",
            "SCHEMA_ID", "SCHEMA_NAME", "SESSION_CONTEXT", "CONTEXT_INFO", "SCOPE_IDENTITY", "IDENT_CURRENT",
            "ERROR_MESSAGE", "ERROR_NUMBER", "ERROR_SEVERITY", "ERROR_STATE", "ERROR_PROCEDURE", "ERROR_LINE", "XACT_STATE",
            "CONNECTIONPROPERTY", "SERVERPROPERTY", "HAS_PERMS_BY_NAME", "HAS_DBACCESS", "IS_MEMBER", "IS_ROLEMEMBER",
            "IS_SRVROLEMEMBER", "LOGINPROPERTY", "OBJECT_DEFINITION", "COL_NAME", "COL_LENGTH", "TYPE_ID", "TYPE_NAME",
            "INDEXPROPERTY", "INDEX_COL", "OBJECTPROPERTY", "OBJECTPROPERTYEX", "COLUMNPROPERTY", "ASSEMBLYPROPERTY",
            "DATABASEPROPERTYEX", "CURSOR_STATUS", "GETANSINULL", "IDENT_SEED", "IDENT_INCR", "COLUMNS_UPDATED",
            "KEY_ID", "KEY_GUID", "ENCRYPTBYKEY", "DECRYPTBYKEY", "ENCRYPTBYPASSPHRASE", "DECRYPTBYPASSPHRASE"];
        let exprs: Vec<&Expr> = args.iter().filter_map(|arg| match arg { FunctionArg::Expr(expr) => Some(expr), FunctionArg::Star => None }).collect();
        let cat = self.cat;
        if let Some(function) = cat.get_function_in_db(name.database().unwrap_or(self.db), name.schema().unwrap_or("dbo"), name.name()) {
            self.all(exprs, context)?;
            return self.user_function(function);
        }
        let upper = name.name().to_ascii_uppercase();
        let is = |list: &[&str]| list.contains(&upper.as_str());
        if is(CALLS) || is(&NILADIC) || upper == "ROWCOUNT_BIG" || (upper == "RAND" && args.is_empty()) {
            return Err(4936);
        }
        let dateparts = is(&["DATEADD", "DATEDIFF", "DATEDIFF_BIG", "DATEPART", "DATETRUNC", "DATE_BUCKET"]);
        if upper == "DATEPART" && matches!(exprs.first(), Some(Expr::Identifier(part))
            if ["weekday", "dw", "w", "week", "wk", "ww"].iter().any(|item| item.eq_ignore_ascii_case(part)))
        {
            return Err(4936);
        }
        let values = &exprs[usize::from(dateparts).min(exprs.len())..];
        if (dateparts || is(&["YEAR", "MONTH", "DAY", "EOMONTH", "SWITCHOFFSET", "TODATETIMEOFFSET"]))
            && values.iter().any(|value| is_text(&self.kind(value, context)))
        {
            return Err(4936);
        }
        if is(&["ISNULL", "COALESCE", "NULLIF", "GREATEST", "LEAST"]) {
            self.mixed(values.iter().copied(), context)?;
        } else if is(&["IIF", "CHOOSE"]) {
            self.mixed(values.iter().skip(1).copied(), context)?;
        }
        self.all(values.iter().copied(), context)
    }

    /// O catálogo não guarda o determinismo de função CLR: recusada.
    fn user_function(&mut self, function: &FunctionMeta) -> Result<(), i32> {
        if function.external.is_some() || function.kind != cassql_catalog::FunctionKind::Scalar { return Err(4936); }
        if !self.used.insert((function.schema.to_ascii_lowercase(), function.name.to_ascii_lowercase())) { return Ok(()); }
        let count = |sql: &str| tokenize_spanned(sql).map_or(0, |tokens| tokens.len());
        let header = count(&function.definition_sql).saturating_sub(count(&function.body_sql));
        let bound = tokenize_spanned(&function.definition_sql).is_ok_and(|tokens| tokens.iter().take(header + 1)
            .any(|token| matches!(&token.token, Token::Ident(word) if word.eq_ignore_ascii_case("SCHEMABINDING"))));
        if !bound { return Err(4936); }
        let mut context = BindContext::new();
        for param in &function.params {
            context.declare_variable(param.name.clone(), eval::parse_sql_type_str(&param.type_name));
        }
        let statements = parse_sql(&preprocess_sql(&function.body_sql)).map_err(|_| 4936)?;
        statements.iter().try_for_each(|statement| self.statement(statement, &mut context))
    }

    fn statement(&mut self, statement: &Statement, context: &mut BindContext) -> Result<(), i32> {
        match statement {
            Statement::Block(body) => body.iter().try_for_each(|statement| self.statement(statement, context)),
            Statement::Declare { items } => items.iter().try_for_each(|item| {
                let DeclareItem::Var { name, data_type, default } = item else { return Err(4936) };
                let kind = eval::parse_sql_type_str(&data_type_to_string(data_type));
                context.declare_variable(name.clone(), kind.clone());
                let Some(value) = default else { return Ok(()) };
                let source = self.kind(value, context);
                if (is_text(&source) && is_date(&kind)) || (is_date(&source) && is_text(&kind)) { return Err(4936); }
                self.expr(value, context)
            }),
            Statement::SetVariable { name, value, .. } => {
                self.mixed([&Expr::Variable(name.clone()), value], context)?;
                self.expr(value, context)
            }
            Statement::If { condition, then_branch, else_branch } => {
                self.expr(condition, context)?;
                self.statement(then_branch, context)?;
                else_branch.as_ref().map_or(Ok(()), |branch| self.statement(branch, context))
            }
            Statement::While { condition, body } => {
                self.expr(condition, context)?;
                self.statement(body, context)
            }
            Statement::Return(Some(value)) => self.expr(value, context),
            Statement::Return(None) | Statement::Break | Statement::Continue => Ok(()),
            Statement::Query(query) => self.query(query, context),
            _ => Err(4936),
        }
    }

    fn query(&mut self, query: &cassql_sql_parser::Query, context: &BindContext) -> Result<(), i32> {
        let cassql_sql_parser::SetExpr::Select(select) = &query.body else { return Err(4936) };
        if !select.from.is_empty() { return Err(4934); }
        if !query.ctes.is_empty() { return Err(4936); }
        for item in &select.projection {
            match item {
                SelectItem::Expr { expr, .. } | SelectItem::VarAssign { expr, .. } => self.expr(expr, context)?,
                _ => return Err(4936),
            }
        }
        self.all(select.where_clause.as_ref(), context)
    }
}

fn table_context(schema: &str, table: &str, columns: &[ColumnMeta]) -> BindContext {
    let mut context = BindContext::new();
    context.add_table(BoundTableRef {
        schema: schema.into(), name: table.into(), alias: None, is_system_view: false,
        columns: columns.iter().enumerate().map(|(i, col)| BoundColumn::from_catalog_meta(col, Some(table.into()), i)).collect(),
    });
    context
}

/// `CHECKSUM(*)` não vale em coluna calculada de tabela alguma.
pub(super) fn reject_star_checksum(columns: &[ColumnMeta]) -> CasResult<()> {
    let found = columns.iter().filter_map(|col| col.computed_expr.as_deref()).any(|expression| {
        tokenize_spanned(expression).is_ok_and(|tokens| tokens.windows(3).any(|w| {
            (matches!(&w[0].token, Token::Checksum) || matches!(&w[0].token, Token::Ident(name) | Token::QuotedIdent(name) if name.eq_ignore_ascii_case("CHECKSUM")))
                && w[1].token == Token::LParen && w[2].token == Token::Star
        }))
    });
    if found { Err(error(1789, "CHECKSUM(*) não é permitido em coluna calculada.")) } else { Ok(()) }
}

/// Alterar ou remover a função mudaria o valor lido de linhas Ledger já gravadas.
pub(super) fn check_function_in_use(cat: &CatalogManager, db: &str, schema: &str, name: &str, number: i32) -> CasResult<()> {
    let target = (schema.to_ascii_lowercase(), name.to_ascii_lowercase());
    for table in cat.all_tables_in_db(db).filter(|table| table.ledger.is_some()) {
        let context = table_context(&table.schema, &table.name, &table.columns);
        for expression in table.columns.iter().filter_map(|col| col.computed_expr.as_deref()) {
            let mut walk = Determinism { cat, db, used: HashSet::new() };
            for statement in parse_sql(&format!("SELECT {expression}"))? {
                let mut context = context.clone();
                // Só interessa o que foi alcançado; a recusa já aconteceu na criação da tabela.
                let _ = walk.statement(&statement, &mut context);
            }
            if walk.used.contains(&target) {
                return Err(error(number, format!("A função '{schema}.{name}' é usada pela tabela Ledger '{}'.", table.name)));
            }
        }
    }
    Ok(())
}
/// Leva o valor calculado ao tipo da coluna; `sql_variant` é expressão sem tipo conhecido ou tabela criada até a 0.2.3.
pub(super) fn computed_value(column: &ColumnMeta, value: SqlValue) -> CasResult<SqlValue> {
    if value.is_null() || column.type_name.eq_ignore_ascii_case("sql_variant")
        || cassql_core::det::is_active() && !cassql_core::det::is_raft_sql_v2() { return Ok(value); }
    super::column_convert(column, &value, &eval::parse_sql_type_str(&column.type_name))
}

pub(super) fn prepare_columns(
    ast: &[AstColumnDef], columns: &mut Vec<ColumnMeta>, options: &LedgerOptions,
) -> CasResult<LedgerMeta> {
    let mut generated = Vec::new();
    for (ast, col) in ast.iter().zip(columns.iter_mut()) {
        if matches!(ast.data_type, Some(AstDataType::Custom(_))) {
            return Err(error(37379, format!("Tipo da coluna '{}' não suportado pelo Ledger.", col.name)));
        }
        reject_type(col)?;
        let Some(spec) = ast.generated else { continue };
        let kind = match (spec.kind, spec.end) {
            (AstGenerated::TransactionId, false) => Generated::TransactionIdStart,
            (AstGenerated::TransactionId, true) => Generated::TransactionIdEnd,
            (AstGenerated::SequenceNumber, false) => Generated::SequenceNumberStart,
            (AstGenerated::SequenceNumber, true) => Generated::SequenceNumberEnd,
        };
        if spec.end && options.append_only {
            return Err(error(37352, "Colunas GENERATED ALWAYS END não são permitidas com APPEND_ONLY."));
        }
        if generated.iter().any(|entry: &LedgerGeneratedColumn| entry.kind == kind) {
            return Err(error(37345, "Coluna GENERATED ALWAYS repetida."));
        }
        if !col.type_name.eq_ignore_ascii_case("bigint") || col.computed_expr.is_some() || col.is_identity || col.default_expr.is_some() {
            return Err(error(37346, format!("Definição inválida da coluna GENERATED ALWAYS '{}'.", col.name)));
        }
        if ast.constraints.iter().any(|constraint| match constraint {
            ColumnConstraint::Null => !spec.end,
            ColumnConstraint::NotNull => spec.end,
            _ => false,
        }) {
            return Err(error(if spec.end { 37348 } else { 37347 }, format!("Nulabilidade inválida para '{}'.", col.name)));
        }
        col.nullable = spec.end;
        generated.push(LedgerGeneratedColumn { name: col.name.clone(), kind, hidden: spec.hidden });
    }
    let count = if options.append_only { 2 } else { 4 };
    for (index, &(kind, name)) in GENERATED[..count].iter().enumerate() {
        if !generated.iter().any(|col| col.kind == kind) {
            columns.push(ColumnMeta::new(name, "bigint", index >= 2, false));
            generated.push(LedgerGeneratedColumn { name: name.into(), kind, hidden: true });
        }
    }
    if columns.len() > 1024 {
        return Err(error(37344, "Tabela Ledger excede 1024 colunas."));
    }
    Ok(LedgerMeta {
        kind: if options.append_only { LedgerType::AppendOnly } else { LedgerType::Updatable },
        generated_columns: generated,
        history_table_id: None,
        ledger_view_id: None,
        dropped: false,
        dropped_columns: Vec::new(),
    })
}

pub(super) fn validate_constraints(cat: &CatalogManager, db: &str, schema: &str, table: &str,
    columns: &[ColumnMeta], constraints: &[ConstraintMeta], ledger: &LedgerMeta,
) -> CasResult<()> {
    let names: Vec<_> = ledger.generated_columns.iter().map(|col| &col.name).collect();
    let mentions = |expression: &str| {
        tokenize_spanned(expression).is_ok_and(|tokens| tokens.iter().any(|token| {
            matches!(&token.token, Token::Ident(name) | Token::QuotedIdent(name) if names.iter().any(|col| col.eq_ignore_ascii_case(name)))
        }))
    };
    let includes = |columns: &[String]| columns.iter().any(|col| names.iter().any(|name| col.eq_ignore_ascii_case(name)));
    if columns.iter().any(|col| col.computed_expr.as_deref().is_some_and(mentions)) || constraints.iter().any(|constraint| match &constraint.kind {
        ConstraintKind::Check { expr_sql } => mentions(expr_sql),
        ConstraintKind::PrimaryKey { columns, .. } | ConstraintKind::Unique { columns, .. } | ConstraintKind::ForeignKey { columns, .. } => includes(columns),
        ConstraintKind::Default { column, .. } => names.iter().any(|name| name.eq_ignore_ascii_case(column)),
    }) {
        return Err(error(37512, "Restrições e colunas calculadas não podem depender de colunas geradas pelo Ledger."));
    }
    for constraint in constraints {
        if let ConstraintKind::ForeignKey { ref_schema, ref_table, on_delete, on_update, .. } = &constraint.kind {
            if ledger.kind == LedgerType::AppendOnly && [on_delete, on_update].iter().any(|action| **action != CatRefAction::NoAction) {
                return Err(error(37377, "Uma tabela Ledger de inclusão não pode ter chave estrangeira com ação em cascata."));
            }
            if !(ref_table.eq_ignore_ascii_case(table) && ref_schema.eq_ignore_ascii_case(schema))
                && cat.get_table_in_db(db, ref_schema, ref_table).and_then(|table| table.ledger.as_ref()).is_some_and(|ledger| ledger.kind == LedgerType::History)
            {
                return Err(error(37376, "Uma chave estrangeira não pode referenciar um histórico Ledger."));
            }
        }
    }
    Ok(())
}

pub(super) fn log_ddl(engine: &Engine, tid: TxnId, snaps: Vec<Vec<u8>>) -> CasResult<()> {
    engine.txn.lock().unwrap().record_undo(tid, UndoEntry::Ddl { snaps: snaps.clone(), rows: Vec::new() })?;
    let mut wal = engine.wal.lock().unwrap();
    for snap in snaps {
        wal.append(tid.0, WalRecordType::DropTable { table: encode_wal_ddl_payload(String::new(), snap, Vec::new()) })?;
    }
    wal.flush()
}

fn quote(name: &str) -> String {
    format!("[{}]", name.replace(']', "]]"))
}

pub(super) fn check_create_schemas(engine: &Engine, session: &SessionState, db: &str, schema: &str,
    options: &LedgerOptions,
) -> CasResult<()> {
    let view = options.view.as_ref().map(|view| &view.name);
    let history = options.history_table.as_ref().filter(|_| !options.append_only);
    if view.is_some_and(|name| name.parts.len() != 2) {
        return Err(error(37402, "LEDGER_VIEW requer um nome de duas partes."));
    }
    if history.is_some_and(|name| name.parts.len() != 2) {
        return Err(error(37402, "HISTORY_TABLE aceita um nome de duas partes."));
    }
    if !session.auth_disabled {
        let caller = sec::caller(engine, session);
        engine.auth.authorize_schema_alter(&caller, db, view.and_then(ObjectName::schema).unwrap_or(schema))?;
        if !options.append_only {
            engine.auth.authorize_schema_alter(&caller, db, history.and_then(ObjectName::schema).unwrap_or(schema))?;
        }
    }
    Ok(())
}

pub(super) fn finish_create(engine: &Engine, cat: &mut CatalogManager, tid: TxnId,
    mut table: TableMeta, mut ledger: LedgerMeta, options: &LedgerOptions,
) -> CasResult<()> {
    let view = options.view.as_ref();
    let (schema, name) = view.map_or_else(|| (table.schema.clone(), format!("{}_Ledger", table.name)),
        |v| (v.name.schema().unwrap_or(&table.schema).to_owned(), v.name.name().into()));
    if name.encode_utf16().count() > 128 {
        return Err(error(37393, "O nome da visão Ledger excede 128 caracteres."));
    }
    let fields = [
        view.and_then(|v| v.transaction_id_column.as_deref()).unwrap_or("ledger_transaction_id"),
        view.and_then(|v| v.sequence_number_column.as_deref()).unwrap_or("ledger_sequence_number"),
        view.and_then(|v| v.operation_type_column.as_deref()).unwrap_or("ledger_operation_type"),
        view.and_then(|v| v.operation_type_desc_column.as_deref()).unwrap_or("ledger_operation_type_desc"),
    ];
    let mut columns: Vec<_> = table.columns.iter().filter(|col| {
        !ledger.generated_columns.iter().any(|generated| generated.name.eq_ignore_ascii_case(&col.name))
    }).cloned().collect();
    for (name, typ) in fields.into_iter().zip(["bigint", "bigint", "tinyint", "nvarchar(128)"]) {
        if columns.iter().any(|col| col.name.eq_ignore_ascii_case(name)) {
            return Err(error(4506, format!("Coluna duplicada na visão Ledger: '{name}'.")));
        }
        columns.push(ColumnMeta::new(name, typ, false, false));
    }
    let history = if ledger.kind == LedgerType::Updatable {
        let (history_schema, history_name) = match &options.history_table {
            Some(object) => (object.schema().unwrap_or(&table.schema).to_owned(), object.name().to_owned()),
            None => (table.schema.clone(), format!("MSSQL_TemporalHistoryFor{}", table.object_id)),
        };
        if cat.object_name_taken(&table.database, &history_schema, &history_name) {
            return Err(error(37355, "O histórico de uma tabela Ledger deve ser novo."));
        }
        let history_cols = table.columns.iter().map(history_column).collect();
        let mut history = new_table(engine, cat, tid, (&table.database, &history_schema, &history_name), history_cols, false)?;
        history.ledger = Some(Box::new(LedgerMeta {
            kind: LedgerType::History, history_table_id: None, ledger_view_id: None,
            generated_columns: ledger.generated_columns.clone(), dropped: false, dropped_columns: Vec::new(),
        }));
        cat.replace_table(history.clone())?;
        ledger.history_table_id = Some(history.object_id);
        Some(history)
    } else { None };
    table.ledger = Some(Box::new(ledger));
    let sql = view_sql(&table, history.as_ref(), &columns);
    lock_name_now(engine, tid, (&table.database, &schema, &name))?;
    log_ddl(engine, tid, vec![cat.ddl_capture(&table.database, &schema, &name)])?;
    let created = cat.create_view_in_db(&table.database, &schema, &name, &sql, columns)?;
    table.ledger.as_mut().unwrap().ledger_view_id = Some(created.object_id);
    ensure_catalog(engine, cat, tid, &table.database)?;
    table_event(engine, cat, tid, &table, (&schema, &name), 0)?;
    for (index, col) in table.columns.iter().enumerate() {
        column_event(engine, cat, tid, &table, index, &col.name, 0)?;
    }
    cat.replace_table(table)
}

fn history_column(column: &ColumnMeta) -> ColumnMeta {
    let mut column = column.clone();
    column.is_pk = false;
    column.is_identity = false;
    column.default_expr = None;
    column.computed_expr = None;
    column.is_persisted = false;
    column
}

fn new_table(engine: &Engine, cat: &mut CatalogManager, tid: TxnId, (db, schema, name): (&str, &str, &str),
    columns: Vec<ColumnMeta>, internal: bool,
) -> CasResult<TableMeta> {
    lock_name_now(engine, tid, (db, schema, name))?;
    let snap = cat.ddl_capture(db, schema, name);
    let before = |key: &str| {
        lock_new_table(engine, tid, key)?;
        let mut wal = engine.wal.lock().unwrap();
        wal.append(tid.0, WalRecordType::CreateTable { table: encode_wal_ddl_payload(key.into(), Vec::new(), Vec::new()) })?;
        wal.flush()?;
        drop(wal);
        engine.txn.lock().unwrap().record_undo(tid, UndoEntry::Ddl { snaps: vec![snap], rows: Vec::new() })
    };
    if internal {
        cat.create_internal_table(db, name, columns, before)
    } else {
        cat.create_table_with_undo(db, schema, name, columns, Vec::new(), before)
    }
}

pub(super) fn select_into(engine: &Engine, session: &mut SessionState, (db, schema, name): (&str, &str, &str),
    mut cols: Vec<ColumnMeta>, rows: &[Vec<SqlValue>],
) -> CasResult<usize> {
    local_only()?;
    check_enable(engine, session, db)?;
    let tid = session.current_txn.ok_or_else(|| CasError::Storage("SELECT INTO Ledger fora de uma transação.".into()))?;
    for col in &cols { reject_type(col)?; }
    let options = LedgerOptions::default();
    check_create_schemas(engine, session, db, schema, &options)?;
    let ledger = prepare_columns(&[], &mut cols, &options)?;
    engine.with_new_format(|cat| {
        let table = new_table(engine, cat, tid, (db, schema, name), cols, false)?;
        finish_create(engine, cat, tid, table, ledger, &options)
    })?;
    let key = engine.catalog.lock().unwrap().storage_key_for(db, schema, name).unwrap();
    for row in rows { insert_indexed_row(engine, tid, &key, &mut row.clone())?; }
    Ok(rows.len())
}

fn lock_name_now(engine: &Engine, tid: TxnId, (db, schema, name): (&str, &str, &str)) -> CasResult<()> {
    let locks = engine.txn.lock().unwrap().lock_manager().clone();
    locks.acquire(tid, LockResource::Object(format!("{db}.{schema}.{name}").to_lowercase()), LockMode::Exclusive, 0).map(|_| ())
}

fn view_sql(table: &TableMeta, history: Option<&TableMeta>, columns: &[ColumnMeta]) -> String {
    let ledger = table.ledger.as_ref().unwrap();
    let generated = |kind| quote(&ledger.generated_columns.iter().find(|col| col.kind == kind).unwrap().name);
    let user_count = columns.len() - 4;
    let payload: Vec<_> = table.columns.iter().filter(|col| table.ledger_generated(&col.name).is_none())
        .zip(&columns[..user_count]).map(|(source, alias)| format!("{} AS {}", quote(&source.name), quote(&alias.name))).collect();
    let select = |source: &TableMeta, start: bool| {
        let mut projection = payload.clone();
        let (tx, seq, op, description) = if start {
            (Generated::TransactionIdStart, Generated::SequenceNumberStart, 1, "INSERT")
        } else { (Generated::TransactionIdEnd, Generated::SequenceNumberEnd, 2, "DELETE") };
        let items = [generated(tx), generated(seq), format!("CAST({op} AS tinyint)"), format!("CAST(N'{description}' AS nvarchar(128))")];
        projection.extend(items.into_iter().zip(&columns[user_count..]).map(|(item, col)| format!("{item} AS {}", quote(&col.name))));
        format!("SELECT {} FROM {}.{}", projection.join(", "), quote(&source.schema), quote(&source.name))
    };
    let mut sql = select(table, true);
    if let Some(history) = history {
        sql.push_str(&format!(" UNION ALL {} UNION ALL {}", select(history, true), select(history, false)));
    }
    sql
}

fn history_table(cat: &CatalogManager, table: &TableMeta) -> CasResult<Option<TableMeta>> {
    table.ledger.as_ref().and_then(|ledger| ledger.history_table_id).map(|id| {
        cat.all_tables_in_db(&table.database).find(|table| table.object_id == id).cloned()
            .ok_or_else(|| CasError::Storage("Histórico Ledger ausente.".into()))
    }).transpose()
}

fn ledger_view(cat: &CatalogManager, table: &TableMeta) -> CasResult<cassql_catalog::ViewMeta> {
    let id = table.ledger.as_ref().and_then(|ledger| ledger.ledger_view_id);
    cat.list_views_in_db(&table.database, None).into_iter().find(|view| Some(view.object_id) == id)
        .ok_or_else(|| CasError::Storage("Visão Ledger ausente.".into()))
}

pub(super) fn writable_column(table: &TableMeta, name: &str) -> CasResult<()> {
    if table.ledger_column_dropped(name) {
        return Err(error(37501, format!("A coluna Ledger removida '{name}' não aceita gravação.")));
    }
    if table.ledger_generated(name).is_some() {
        return Err(error(13537, format!("A coluna GENERATED ALWAYS '{name}' não aceita gravação direta.")));
    }
    Ok(())
}

pub(super) fn check_change(table: &TableMeta, changes_existing: bool) -> CasResult<()> {
    if let Some(ledger) = &table.ledger {
        local_only()?;
        if ledger.dropped {
            return Err(error(37440, format!("Tabela Ledger '{}' removida.", table.name)));
        }
        if ledger.kind == LedgerType::History {
            return Err(error(37361, format!("Não é permitido gravar no histórico Ledger '{}'.", table.name)));
        }
        if changes_existing && ledger.kind == LedgerType::AppendOnly {
            return Err(error(37359, format!("Tabela Ledger '{}' aceita apenas inclusão.", table.name)));
        }
    }
    Ok(())
}

/// Histórico ou tabela removida: as linhas não mudam, mas o índice pode ser renomeado.
pub(super) fn frozen(table: &TableMeta) -> bool {
    table.ledger.as_ref().is_some_and(|ledger| ledger.kind == LedgerType::History || ledger.dropped)
}

pub(super) fn row_table<'a>(cat: &'a CatalogManager, key: &str) -> Option<&'a TableMeta> {
    if !cat.storage_ref().is_new_format() { return None; }
    cat.find_table_by_storage_key(key).filter(|table| table.ledger.is_some())
}

pub(super) fn prepare_insert(engine: &Engine, cat: &CatalogManager, tid: TxnId, key: &str,
    row: &mut Vec<SqlValue>,
) -> CasResult<()> {
    let Some(table) = row_table(cat, key) else { return Ok(()); };
    check_change(table, false)?;
    row.resize(table.columns.len(), SqlValue::Null);
    let txn = engine.txn.lock().unwrap();
    let sequence = position(txn.undo_mark(tid))?;
    let id = transaction_id(&txn, tid)?;
    for (idx, col) in table.columns.iter().enumerate() {
        if !row[idx].is_null() { writable_column(table, &col.name)?; }
        if let Some(generated) = table.ledger_generated(&col.name) {
            row[idx] = match generated.kind {
                Generated::TransactionIdStart => SqlValue::I64(id),
                Generated::SequenceNumberStart => SqlValue::I64(sequence),
                _ => SqlValue::Null,
            };
        }
    }
    remember(cat, &txn, tid, table, sequence, Some(hash_row(table, row, false)?))
}

pub(super) fn preserve_version(engine: &Engine, cat: &mut CatalogManager, tid: TxnId, key: &str,
    before: &[SqlValue], mut next: Option<&mut Vec<SqlValue>>,
) -> CasResult<()> {
    let Some(table) = row_table(cat, key).cloned() else { return Ok(()); };
    check_change(&table, true)?;
    let history = history_table(cat, &table)?.ok_or_else(|| CasError::Storage("Histórico Ledger ausente.".into()))?;
    let mut previous = before.to_vec();
    previous.resize(table.columns.len(), SqlValue::Null);
    let txn = engine.txn.lock().unwrap();
    let mark = position(txn.undo_mark(tid))?;
    let id = transaction_id(&txn, tid)?;
    if let Some(row) = &mut next { row.resize(table.columns.len(), SqlValue::Null); }
    for (i, col) in table.columns.iter().enumerate() {
        if table.ledger_column_dropped(&col.name) {
            if let Some(next) = &mut next {
                if next[i] != previous[i] { writable_column(&table, &col.name)?; }
            }
        }
        let Some(generated) = table.ledger_generated(&col.name) else { continue };
        if let Some(next) = &mut next {
            if next[i] != previous[i] { writable_column(&table, &col.name)?; }
            next[i] = match generated.kind {
                Generated::TransactionIdStart => SqlValue::I64(id),
                Generated::SequenceNumberStart => SqlValue::I64(mark + 1),
                _ => SqlValue::Null,
            };
        }
        match generated.kind {
            Generated::TransactionIdEnd => previous[i] = SqlValue::I64(id),
            Generated::SequenceNumberEnd => previous[i] = SqlValue::I64(mark),
            _ => {}
        }
    }
    remember(cat, &txn, tid, &table, mark, Some(hash_row(&table, &previous, true)?))?;
    if let Some(row) = &next { remember(cat, &txn, tid, &table, mark + 1, Some(hash_row(&table, row, false)?))?; }
    insert_aux_with_txn(engine, cat, &txn, tid, &history.storage_key, &previous)?;
    Ok(())
}

pub(super) fn check_view_dml(cat: &CatalogManager, db: &str, schema: &str, name: &str) -> CasResult<()> {
    if cat.get_view_in_db(db, schema, name).and_then(|view| cat.ledger_view_table(view)).is_some() {
        return Err(error(37395, format!("A visão Ledger '{name}' não aceita gravação.")));
    }
    Ok(())
}

pub(super) fn object_is_ledger(cat: &CatalogManager, db: &str, schema: &str, name: &str) -> bool {
    if !cat.storage_ref().is_new_format() { return false; }
    cat.get_table_in_db(db, schema, name).is_some_and(|table| table.ledger.is_some()) ||
        cat.get_view_in_db(db, schema, name).and_then(|view| cat.ledger_view_table(view)).is_some()
}

pub(super) fn guard_ddl(engine: &Engine, session: &SessionState, cat: &CatalogManager,
    (db, schema, name): (&str, &str, &str), stmt: &Statement,
) -> CasResult<()> {
    if let Some(table) = cat.get_table_in_db(db, schema, name).filter(|table| table.ledger.is_some()) {
        local_only()?;
        let ledger = table.ledger.as_ref().unwrap();
        let allowed = matches!(stmt, Statement::CreateIndex { .. } | Statement::DropIndex { .. } | Statement::AlterIndex { .. })
            || ledger.kind == LedgerType::History && matches!(stmt, Statement::EnableDisableTrigger { .. } | Statement::AlterTable { .. });
        if ledger.dropped && !allowed { return Err(error(37427, format!("Objeto Ledger '{name}' removido."))); }
        if ledger.kind == LedgerType::History && matches!(stmt, Statement::DropTable { .. }) {
            return Err(error(37386, format!("Não é permitido remover o histórico Ledger '{name}'.")));
        }
        if ledger.kind == LedgerType::History && matches!(stmt, Statement::CreateIndex { unique: true, .. }) {
            return Err(error(37380, format!("Não é permitido criar índice UNIQUE no histórico Ledger '{name}'.")));
        }
        if let Statement::CreateTrigger { timing, events, external, .. } | Statement::AlterTrigger { timing, events, external, .. } = stmt {
            if ledger.kind == LedgerType::Updatable {
                return Err(error(37381, format!("Não é permitido criar gatilho em tabela Ledger atualizável '{name}'.")));
            }
            if ledger.kind == LedgerType::AppendOnly && external.is_some() && (*timing == AstTriggerTiming::InsteadOf
                || events.iter().any(|event| *event != AstTriggerEvent::Insert)) {
                return Err(error(37381, format!("Em tabela Ledger de inclusão '{name}', o gatilho CLR deve ser AFTER INSERT.")));
            }
        }
        if matches!(stmt, Statement::DropTable { .. }) {
            check_alter(engine, session, db)?;
        }
    }
    if let Some(table) = cat.get_view_in_db(db, schema, name).and_then(|view| cat.ledger_view_table(view)) {
        if table.ledger.as_ref().unwrap().dropped { return Err(error(37427, format!("Visão Ledger '{name}' removida."))); }
        return Err(match stmt {
            Statement::DropView { .. } => error(37386, format!("Não é permitido remover a visão Ledger '{name}'.")),
            Statement::CreateIndex { .. } => error(37394, format!("Não é permitido indexar a visão Ledger '{name}'.")),
            _ => error(37389, format!("Não é permitido alterar a visão Ledger '{name}'.")),
        });
    }
    Ok(())
}

fn dropped_name(prefix: &str, old: &str) -> String {
    let suffix = cassql_core::det::uuid_v4().simple().to_string();
    let mut prefix = prefix.to_owned();
    let mut available = 128 - prefix.len() - suffix.len() - 1;
    for ch in old.chars() {
        if ch.len_utf16() > available { break; }
        prefix.push(ch);
        available -= ch.len_utf16();
    }
    format!("{prefix}_{suffix}")
}

pub(super) fn drop_table(engine: &Engine, cat: &mut CatalogManager, tid: TxnId, table: TableMeta) -> CasResult<()> {
    let history = history_table(cat, &table)?;
    let view = ledger_view(cat, &table)?;
    let table_name = dropped_name("MSSQL_DroppedLedgerTable_", &table.name);
    let history_name = history.as_ref().map(|history| dropped_name("MSSQL_DroppedLedgerHistory_", &history.name));
    let view_name = dropped_name("MSSQL_DroppedLedgerView_", &view.name);
    let db = &table.database;
    let mut snaps = vec![cat.ddl_capture(db, &table.schema, &table.name), cat.ddl_capture(db, &view.schema, &view.name),
        cat.ddl_capture(db, &view.schema, &view_name)];
    for (schema, name) in [(&table.schema, &table_name), (&view.schema, &view.name), (&view.schema, &view_name)] {
        lock_name_now(engine, tid, (db, schema, name))?;
    }
    if let Some((history, new_name)) = history.as_ref().zip(history_name.as_ref()) {
        lock_name_now(engine, tid, (db, &history.schema, &history.name))?;
        lock_name_now(engine, tid, (db, &history.schema, new_name))?;
        snaps.push(cat.ddl_capture(db, &history.schema, &history.name));
    }
    for (schema, name) in [Some((&table.schema, &table_name)), history.as_ref().zip(history_name.as_ref()).map(|(h, n)| (&h.schema, n))].into_iter().flatten() {
        if cat.object_name_taken(db, schema, name) { return Err(error(2714, format!("Objeto '{name}' já existe."))); }
    }
    log_ddl(engine, tid, snaps)?;
    let rename = |cat: &mut CatalogManager, mut old: TableMeta, new: String| {
        cat.rename_table_in_db(&old.database, &old.schema, &old.name, &old.schema, &new)?;
        old = cat.get_table_in_db(&old.database, &old.schema, &new).cloned().unwrap();
        old.ledger.as_mut().unwrap().dropped = true;
        cat.replace_table(old.clone())?;
        Ok::<_, CasError>(old)
    };
    table_event(engine, cat, tid, &table, (&view.schema, &view.name), 1)?;
    let dropped_history = history.zip(history_name).map(|(h, n)| rename(cat, h, n)).transpose()?;
    let table = rename(cat, table, table_name)?;
    cat.rename_ledger_view(&table.database, &view.schema, &view.name, &view_name)?;
    cat.alter_view_in_db(&table.database, &view.schema, &view_name, &view_sql(&table, dropped_history.as_ref(), &view.columns), None)?;
    Ok(())
}

pub(super) fn alter_table(engine: &Engine, session: &mut SessionState, tid: TxnId, table: TableMeta,
    actions: &[AlterTableAction],
) -> CasResult<()> {
    let (db, schema, name) = (table.database.as_str(), table.schema.as_str(), table.name.as_str());
    if let [AlterTableAction::Rebuild] = actions {
        let mut cat = engine.catalog.lock().unwrap();
        let before = cat.ddl_capture(db, schema, name);
        return super::rebuild_table_indexes(engine, session, tid, &mut cat, table, before);
    }
    let column_ddl = actions.iter().any(|action| matches!(action, AlterTableAction::AddColumn { .. } | AlterTableAction::AlterColumn { .. }
        | AlterTableAction::DropColumn(_) | AlterTableAction::DropColumnIfExists(_)));
    if column_ddl { check_alter(engine, session, db)?; }
    if let (LedgerType::AppendOnly, [AlterTableAction::EnableTrigger { names, enable }]) = (table.ledger.as_ref().unwrap().kind, actions) {
        let mut cat = engine.catalog.lock().unwrap();
        return set_triggers(engine, tid, &mut cat, &table, names, *enable);
    }
    let mut constraint_names = BTreeSet::new();
    let mut parents = Vec::new();
    let foreign_parents = |names: &[String]| -> Vec<_> {
        table.constraints.iter().filter(|c| names.is_empty() || names.iter().any(|n| c.name.eq_ignore_ascii_case(n)))
            .filter_map(|c| match &c.kind {
                ConstraintKind::ForeignKey { ref_schema, ref_table, .. } => Some((ref_schema.as_str(), ref_table.as_str())),
                _ => None,
            }).collect()
    };
    for action in actions {
        match action {
            AlterTableAction::AddConstraint { constraint, .. } => {
                constraint_names.insert(convert_table_constraint(schema, name, 0, constraint).name.to_lowercase());
                if let TableConstraint::ForeignKey { ref_table, .. } = constraint {
                    if ref_table.parts.len() > 2 {
                        return Err(error(1763, "Uma chave estrangeira não pode referenciar outro banco."));
                    }
                    parents.push((ref_table.schema().unwrap_or("dbo"), ref_table.name()));
                }
            }
            AlterTableAction::DropConstraint(names) | AlterTableAction::DropConstraintIfExists(names)
            | AlterTableAction::CheckConstraint { names, .. } => {
                constraint_names.extend(names.iter().map(|name| name.to_lowercase()));
                // Mesmo ao desligar/remover: o pai não pode retirar uma chave que volta a ser exigida no ROLLBACK.
                parents.extend(foreign_parents(names));
            }
            _ => {}
        }
    }
    for constraint in constraint_names {
        lock_wait(engine, session, tid, LockResource::Object(format!("{db}.{schema}.{constraint}").to_lowercase()), LockMode::Exclusive)?;
    }
    let keys: BTreeSet<_> = {
        let cat = engine.catalog.lock().unwrap();
        parents.iter().filter_map(|(schema, name)| cat.storage_key_for(db, schema, name))
            .filter(|key| key != &table.storage_key).collect()
    };
    for key in &keys {
        match lock_wait(engine, session, tid, LockResource::Table(key.clone()), LockMode::Shared) {
            Err(CasError::Sql { number: STALE_TABLE, .. }) => {}
            result => result?,
        }
    }
    if sec::permissions_outdated(engine, session) {
        let cited = ObjectName::from_parts(vec![db.into(), schema.into(), name.into()]);
        sec::check_stmt(engine, session, &Statement::AlterTable { name: cited, actions: actions.to_vec() })?;
        if column_ddl { check_alter(engine, session, db)?; }
    }
    let mut cat = engine.catalog.lock().unwrap();
    if parents.iter().any(|(schema, name)| cat.storage_key_for(db, schema, name)
        .is_some_and(|key| key != table.storage_key && !keys.contains(&key)))
    {
        return Err(error(1222, "A tabela referenciada mudou durante ALTER TABLE. Repita o comando."));
    }
    super::check_fk_enables(&cat, &table, actions)?;
    let mut planned = table.clone();
    let mut changed_constraints = Vec::new();
    let (history, view, columns, events) = cat.plan_table_change(&table, |cat| {
        plan_alter(cat, &mut planned, actions, &mut changed_constraints)
    })?;
    let columns_changed = !events.is_empty() || actions.iter().any(|action| matches!(action, AlterTableAction::AlterColumn { .. }));
    if columns_changed {
        lock_name_now(engine, tid, (db, &view.schema, &view.name))?;
        if let Some(history) = &history { lock_name_now(engine, tid, (db, &history.schema, &history.name))?; }
    }
    let mut added = planned.constraints.iter().filter(|c| table.constraints.iter().all(|old| old.object_id != c.object_id));
    for constraint in added.clone() {
        lock_name_now(engine, tid, (db, schema, &constraint.name))?;
    }
    let check_references = |session: &SessionState, constraint: &ConstraintMeta| match &constraint.kind {
        ConstraintKind::ForeignKey { ref_schema, ref_table, ref_columns, .. } if !session.auth_disabled =>
            engine.auth.authorize_object(&sec::caller(engine, session), db, ref_schema, ref_table, Permission::References, ref_columns),
        _ => Ok(()),
    };
    added.clone().try_for_each(|constraint| check_references(session, constraint))?;
    let constraints_to_check: Vec<_> = planned.constraints.iter().filter(|c| changed_constraints.contains(&c.object_id)
        && !c.is_not_trusted && !c.is_disabled && matches!(c.kind, ConstraintKind::Check { .. } | ConstraintKind::ForeignKey { .. })).collect();
    let new_key = added.clone().any(|c| matches!(c.kind, ConstraintKind::PrimaryKey { .. } | ConstraintKind::Unique { .. }));
    if new_key || !constraints_to_check.is_empty() {
        let rows = cat.storage_ref().scan_rows(&table.storage_key)?;
        drop(cat);
        let mut keys = Vec::new();
        for row in rows {
            ensure_not_interrupted(engine, session)?;
            let mut row = decode_row(&table, &row)?;
            row.resize(planned.columns.len(), SqlValue::Null);
            for constraint in &constraints_to_check {
                check_row_constraint(engine, session, &planned, &row, constraint, None)
                    .map_err(|err| alter_constraint_error(err, &planned, constraint))?;
            }
            if new_key { keys.push(row); }
        }
        if new_key { check_new_keys(&table, &planned, &keys, session.collation)?; }
        cat = engine.catalog.lock().unwrap();
        if sec::permissions_outdated(engine, session) {
            drop(cat);
            let cited = ObjectName::from_parts(vec![db.into(), schema.into(), name.into()]);
            sec::check_stmt(engine, session, &Statement::AlterTable { name: cited, actions: actions.to_vec() })?;
            if column_ddl { check_alter(engine, session, db)?; }
            cat = engine.catalog.lock().unwrap();
        }
        if cat.get_table_in_db(db, schema, name) != Some(&table) {
            return Err(error(1222, "A definição da tabela mudou durante ALTER TABLE. Repita o comando."));
        }
        added.try_for_each(|constraint| check_references(session, constraint))?;
    }
    if planned == table { return Ok(()); }
    let mut snaps = vec![cat.ddl_capture(db, schema, name)];
    if columns_changed {
        snaps.push(cat.ddl_capture(db, &view.schema, &view.name));
        if let Some(history) = &history { snaps.push(cat.ddl_capture(db, &history.schema, &history.name)); }
    }
    log_ddl(engine, tid, snaps)?;
    event_sequence(engine, &cat, tid, &planned)?;
    for (index, name, operation) in events { column_event(engine, &mut cat, tid, &planned, index, &name, operation)?; }
    if planned.indexes != table.indexes { sync_indexes(&mut cat, &planned)?; }
    if columns_changed {
        if let Some(history) = &history { cat.replace_ledger_columns(history.clone())?; }
        cat.alter_view_in_db(db, &view.schema, &view.name, &view_sql(&planned, history.as_ref(), &columns), Some(columns))?;
        cat.replace_ledger_columns(planned)?;
    } else {
        cat.replace_table(planned)?;
    }
    engine.perf_keys.lock().unwrap().retain(|_, keys| keys.table != table.storage_key);
    Ok(())
}

fn set_triggers(engine: &Engine, tid: TxnId, cat: &mut CatalogManager, table: &TableMeta,
    names: &[String], enable: bool,
) -> CasResult<()> {
    let db = &table.database;
    let triggers = cat.list_triggers_for_table(db, &table.schema, &table.name);
    if let Some(name) = names.iter().find(|name| !triggers.iter().any(|t| t.name.eq_ignore_ascii_case(name))) {
        return Err(error(1088, format!("Gatilho '{name}' não encontrado.")));
    }
    with_catalog_undo(engine, Some(tid), cat, |cat| vec![cat.ddl_capture(db, &table.schema, &table.name)], |cat| {
        triggers.iter().filter(|t| names.is_empty() || names.iter().any(|name| t.name.eq_ignore_ascii_case(name)))
            .try_for_each(|t| cat.set_trigger_disabled(db, &t.schema, &t.name, !enable))
    })
}

type ColumnEvent = (usize, String, i8);

#[allow(clippy::type_complexity)]
fn plan_alter(cat: &mut CatalogManager, table: &mut TableMeta, actions: &[AlterTableAction], changed: &mut Vec<i32>,
) -> CasResult<(Option<TableMeta>, cassql_catalog::ViewMeta, Vec<ColumnMeta>, Vec<ColumnEvent>)> {
    let mut history = history_table(cat, table)?;
    let view = ledger_view(cat, table)?;
    let mut columns = view.columns[..view.columns.len() - 4].to_vec();
    let operations = &view.columns[view.columns.len() - 4..];
    let mut events = Vec::new();
    for action in actions {
        match action {
            AlterTableAction::AddColumn { column: def, with_values } => {
                if matches!(def.data_type, Some(AstDataType::Custom(_))) {
                    return Err(error(37379, format!("Tipo da coluna '{}' não suportado pelo Ledger.", def.name)));
                }
                let (mut new, constraints) = convert_column_defs(&table.schema, &table.name, std::slice::from_ref(def), &[]);
                apply_alias_types(cat, &table.database, std::slice::from_ref(def), &mut new)?;
                let mut col = new.remove(0);
                reject_type(&col)?;
                if *with_values || !col.nullable || col.is_identity || col.computed_expr.is_some() || constraints.iter().any(|c| !matches!(c.kind, ConstraintKind::Default { .. })) {
                    return Err(error(37387, "A coluna nova de uma tabela Ledger deve aceitar NULL e preservar os dados existentes."));
                }
                if table.columns.iter().chain(operations).any(|existing| existing.name.eq_ignore_ascii_case(&col.name)) {
                    return Err(error(2705, format!("Coluna duplicada: '{}'.", col.name)));
                }
                if table.columns.len() == 1024 { return Err(error(37344, "Tabela Ledger excede 1024 colunas.")); }
                col.normalize_type_metadata(&cat.get_database(&table.database).unwrap().collation_name);
                if let Some(history) = &mut history { history.columns.push(history_column(&col)); }
                events.push((table.columns.len(), col.name.clone(), 1));
                columns.push(col.clone());
                table.columns.push(col);
            }
            AlterTableAction::DropColumn(names) | AlterTableAction::DropColumnIfExists(names) => {
                for name in names {
                    let Some(idx) = table.columns.iter().position(|c| c.name.eq_ignore_ascii_case(name)) else {
                        if matches!(action, AlterTableAction::DropColumnIfExists(_)) { continue; }
                        return Err(error(4924, format!("Coluna '{name}' não existe.")));
                    };
                    if table.ledger_generated(name).is_some() { return Err(error(37502, format!("Coluna gerada '{name}' não pode ser removida."))); }
                    if table.ledger_column_dropped(name) { return Err(error(37388, format!("Coluna Ledger '{name}' já removida."))); }
                    if table.columns[idx].is_identity || table.columns[idx].computed_expr.is_some() {
                        return Err(error(37503, format!("Coluna Ledger '{name}' não pode ser removida.")));
                    }
                    if column_in_use(cat, table, name, None).is_some() {
                        return Err(error(5074, format!("Há um objeto que depende da coluna '{name}'.")));
                    }
                    let new_name = dropped_name("MSSQL_DroppedLedgerColumn_", name);
                    events.push((idx, table.columns[idx].name.clone(), 3));
                    let view_index = table.columns[..idx].iter().filter(|col| table.ledger_generated(&col.name).is_none()).count();
                    columns[view_index].name.clone_from(&new_name);
                    table.columns[idx].name.clone_from(&new_name);
                    table.columns[idx].default_expr = None;
                    table.constraints.retain(|c| !matches!(&c.kind, ConstraintKind::Default { column, .. } if column.eq_ignore_ascii_case(name)));
                    table.ledger.as_mut().unwrap().dropped_columns.push(new_name.clone());
                    if let Some(history) = &mut history {
                        history.columns[idx].name.clone_from(&new_name);
                        history.ledger.as_mut().unwrap().dropped_columns.push(new_name);
                    }
                }
            }
            AlterTableAction::AlterColumn { name, data_type, collation, nullable } => {
                let index = table.columns.iter().position(|col| col.name.eq_ignore_ascii_case(name))
                    .ok_or_else(|| error(4924, format!("Coluna '{name}' não existe.")))?;
                if table.ledger_generated(name).is_some() || table.ledger_column_dropped(name) {
                    return Err(error(13548, format!("Não é permitido alterar a coluna Ledger '{name}'.")));
                }
                let column = &table.columns[index];
                let ty = data_type_to_string(data_type);
                let base = |ty: &str| ty.split('(').next().unwrap_or_default().trim().to_ascii_lowercase();
                let old_base = base(&column.type_name);
                let new_base = base(&ty);
                let variable = matches!(old_base.as_str(), "varchar" | "nvarchar" | "varbinary");
                let mut changed = column.clone();
                (changed.max_length, changed.precision, changed.scale) = cassql_catalog::parse_type_attributes(&ty);
                changed.type_name = ty;
                changed.nullable = nullable.unwrap_or(column.nullable);
                changed.collation = declared_collation(collation.as_ref());
                changed.normalize_type_metadata(&cat.get_database(&table.database).unwrap().collation_name);
                let wider = changed.max_length == -1 || column.max_length != -1 && changed.max_length >= column.max_length;
                if old_base != new_base || (!variable || !wider) && !changed.type_name.eq_ignore_ascii_case(&column.type_name)
                    || collation.is_some() && !cassql_catalog::is_character_type(&changed.type_name) || column.is_pk && changed.nullable
                {
                    return Err(error(37391, format!("A alteração da coluna '{name}' pode modificar dados imutáveis.")));
                }
                check_alter_column(cat, table, column, &changed)?;
                if let Some(history) = &history {
                    let old = &history.columns[index];
                    let mut new = history_column(&changed);
                    new.nullable |= old.nullable;
                    check_alter_column(cat, history, old, &new)?;
                }
                if matches!(old_base.as_str(), "char" | "varchar") && !changed.collation.eq_ignore_ascii_case(&column.collation) {
                    use cassql_types::collation::Collation;
                    // O catálogo de collations de execução conhece CP1252 e UTF-8; nomes desconhecidos não são compatíveis por presunção.
                    let page = |name: &str| Collation::from_name(name).map(|collation| match collation {
                        Collation::Utf8CiAs => 65001,
                        Collation::SqlLatin1GeneralCp1CiAs | Collation::SqlLatin1GeneralCp1CsAs
                        | Collation::SqlLatin1GeneralCp1CiAi | Collation::Latin1GeneralBin2 => 1252,
                    });
                    if !page(&column.collation).zip(page(&changed.collation)).is_some_and(|(old, new)| old == new) {
                        return Err(error(37391, format!("A alteração da coluna '{name}' pode modificar dados imutáveis.")));
                    }
                }
                if !changed.nullable && column.nullable {
                    cat.storage_ref().for_each_row(&table.storage_key, |_, raw| {
                        if decode_row(table, raw)?.get(index).is_none_or(SqlValue::is_null) {
                            return Err(error(515, format!("A coluna '{name}' contém NULL.")));
                        }
                        Ok(())
                    })?;
                }
                let view_index = table.columns[..index].iter().filter(|col| table.ledger_generated(&col.name).is_none()).count();
                columns[view_index] = changed.clone();
                if let Some(history) = &mut history {
                    let mut changed_history = history_column(&changed);
                    changed_history.nullable = history.columns[index].nullable || changed.nullable;
                    history.columns[index] = changed_history;
                }
                table.columns[index] = changed;
            }
            AlterTableAction::AddConstraint { .. } | AlterTableAction::DropConstraint(_) | AlterTableAction::DropConstraintIfExists(_)
            | AlterTableAction::CheckConstraint { .. } => {
                apply_constraint(cat, table, action, changed)?;
            }
            _ => return Err(error(37360, "Operação ALTER TABLE não suportada em tabela Ledger.")),
        }
    }
    columns.extend_from_slice(operations);
    Ok((history, view, columns, events))
}

fn apply_constraint(cat: &mut CatalogManager, table: &mut TableMeta, action: &AlterTableAction, changed: &mut Vec<i32>) -> CasResult<()> {
    let (db, schema, name) = (table.database.as_str(), table.schema.as_str(), table.name.as_str());
    let eligible = |constraint: &ConstraintMeta| matches!(constraint.kind, ConstraintKind::Check { .. } | ConstraintKind::ForeignKey { .. });
    cat.replace_table(table.clone())?;
    match action {
        AlterTableAction::AddConstraint { constraint, validate } => {
            match constraint {
                TableConstraint::Default { expr, for_column, .. } => {
                    sec::check_ledger_constraint_expr(table, expr, true)?;
                    let column = table.columns.iter().find(|c| c.name.eq_ignore_ascii_case(for_column) && !table.ledger_column_dropped(for_column))
                        .ok_or_else(|| error(1752, format!("Coluna inválida para DEFAULT: '{for_column}'.")))?;
                    if column.default_expr.is_some() { return Err(error(1781, format!("A coluna '{for_column}' já tem DEFAULT."))); }
                    if column.is_identity || column.computed_expr.is_some() || matches!(column.type_name.as_str(), "timestamp" | "rowversion") {
                        return Err(error(1752, format!("Coluna inválida para DEFAULT: '{for_column}'.")));
                    }
                }
                TableConstraint::Check { expr, .. } => sec::check_ledger_constraint_expr(table, expr, false)?,
                TableConstraint::ForeignKey { .. } | TableConstraint::PrimaryKey { .. } | TableConstraint::Unique { .. } => {}
            }
            let key_columns = match constraint {
                TableConstraint::PrimaryKey { columns, .. } | TableConstraint::Unique { columns, .. } => Some(columns.as_slice()),
                _ => None,
            };
            let mut constraint = convert_table_constraint(schema, name, 0, constraint);
            validate_constraints(cat, db, schema, name, &table.columns, std::slice::from_ref(&constraint), table.ledger.as_ref().unwrap())?;
            if let Some(order) = key_columns {
                validate_key(table, &constraint, order.len())?;
            }
            check_foreign_key(cat, table, &mut constraint)?;
            constraint.is_not_trusted = !validate && eligible(&constraint);
            let added = cat.add_constraint_in_db(db, schema, name, constraint)?;
            if let Some(order) = key_columns {
                let mut current = cat.get_table_in_db(db, schema, name).unwrap().clone();
                let index = current.indexes.last_mut().unwrap();
                for (column, order) in index.columns.iter_mut().zip(order) {
                    column.is_descending = order.asc == Some(false);
                }
                cat.replace_table(current)?;
            }
            changed.push(added.object_id);
        }
        AlterTableAction::DropConstraint(names) | AlterTableAction::DropConstraintIfExists(names) => {
            for constraint in names {
                drop_table_constraint(cat, (db, schema, name), constraint, matches!(action, AlterTableAction::DropConstraintIfExists(_)))?;
            }
        }
        AlterTableAction::CheckConstraint { names, enable, validate } => {
            let mut current = table.clone();
            if let Some(name) = names.iter().find(|n| !table.constraints.iter().any(|c| eligible(c) && c.name.eq_ignore_ascii_case(n))) {
                return Err(error(4917, format!("Restrição '{name}' não encontrada.")));
            }
            for constraint in current.constraints.iter_mut().filter(|c| eligible(c)
                && (names.is_empty() || names.iter().any(|name| c.name.eq_ignore_ascii_case(name))))
            {
                constraint.is_disabled = !enable;
                if !enable || *validate { constraint.is_not_trusted = !validate; }
                if *enable && *validate { changed.push(constraint.object_id); }
            }
            cat.replace_table(current)?;
        }
        _ => unreachable!(),
    }
    *table = cat.get_table_in_db(db, schema, name).cloned().unwrap();
    Ok(())
}

fn validate_key(table: &TableMeta, constraint: &ConstraintMeta, count: usize) -> CasResult<()> {
    let (ConstraintKind::PrimaryKey { columns, is_clustered } | ConstraintKind::Unique { columns, is_clustered }) = &constraint.kind
        else { unreachable!() };
    let primary = matches!(constraint.kind, ConstraintKind::PrimaryKey { .. });
    if primary && table.constraints.iter().any(|c| matches!(c.kind, ConstraintKind::PrimaryKey { .. })) {
        return Err(error(1779, format!("Table '{}' already has a primary key defined on it.", table.name)));
    }
    if *is_clustered && table.indexes.iter().any(|i| i.is_clustered) {
        return Err(error(1902, format!("Cannot create more than one clustered index on table '{}.{}'.", table.schema, table.name)));
    }
    if columns.len() != count || columns.is_empty() {
        return Err(error(1911, "A chave deve referenciar colunas da tabela."));
    }
    let mut seen = HashSet::new();
    for name in columns {
        let column = table.columns.iter().find(|c| c.name.eq_ignore_ascii_case(name) && !table.ledger_column_dropped(name))
            .ok_or_else(|| error(1911, format!("Column name '{name}' does not exist in the target table '{}.{}'.", table.schema, table.name)))?;
        if !seen.insert(column.name.as_str()) {
            return Err(error(1909, format!("Column '{name}' was specified more than once.")));
        }
        if primary && column.nullable {
            return Err(error(8111, format!("Cannot define PRIMARY KEY constraint on nullable column in table '{}'.", table.name)));
        }
    }
    Ok(())
}

fn check_foreign_key(cat: &CatalogManager, table: &TableMeta, constraint: &mut ConstraintMeta) -> CasResult<()> {
    let ConstraintKind::ForeignKey { columns, ref_schema, ref_table, ref_columns, on_delete, on_update } = &mut constraint.kind else { return Ok(()) };
    let parent = cat.get_table_in_db(&table.database, ref_schema, ref_table)
        .ok_or_else(|| error(1767, format!("Tabela referenciada inválida: '{ref_schema}.{ref_table}'.")))?;
    parent.ensure_user_writable()?;
    if table.ledger.as_ref().unwrap().kind == LedgerType::Updatable && [*on_delete, *on_update].iter().any(|action| *action != CatRefAction::NoAction) {
        return Err(error(13758, "Uma tabela Ledger com controle de versão não aceita chave estrangeira com ação em cascata."));
    }
    if ref_columns.is_empty() {
        *ref_columns = parent.indexes.iter().find(|idx| idx.is_primary_key).map_or_else(Vec::new,
            |idx| idx.columns.iter().map(|col| col.name.clone()).collect());
    }
    let child_positions = positions(table, columns);
    let parent_positions = positions(parent, ref_columns);
    if child_positions.len() != columns.len() || columns.iter().any(|c| table.ledger_column_dropped(c)) {
        return Err(error(1769, format!("Coluna inválida na chave estrangeira '{}'.", constraint.name)));
    }
    if columns.len() != ref_columns.len() || parent_positions.len() != ref_columns.len()
        || ref_columns.iter().any(|c| parent.ledger_column_dropped(c) || parent.ledger_generated(c).is_some())
    {
        return Err(error(1776, format!("Chave candidata inválida em '{ref_schema}.{ref_table}'.")));
    }
    if !parent.indexes.iter().any(|idx| idx.is_unique && !idx.is_disabled && idx.filter_expr.is_none() && idx.columns.len() == ref_columns.len()
        && idx.columns.iter().zip(ref_columns.iter()).all(|(a, b)| a.name.eq_ignore_ascii_case(b)))
    {
        return Err(error(1776, format!("Chave candidata não encontrada em '{ref_schema}.{ref_table}'.")));
    }
    for (child_index, parent_index) in child_positions.into_iter().zip(parent_positions) {
        let (a, b) = (&table.columns[child_index], &parent.columns[parent_index]);
        let base = |column: &ColumnMeta| column.type_name.split('(').next().unwrap_or_default().to_ascii_lowercase();
        if base(a) != base(b) || a.precision != b.precision || a.scale != b.scale || !a.collation.eq_ignore_ascii_case(&b.collation) {
            return Err(error(1778, format!("Tipos incompatíveis nas colunas '{}' e '{}'.", a.name, b.name)));
        }
    }
    Ok(())
}

pub(super) fn transfer_schema(engine: &Engine, tid: TxnId, cat: &mut CatalogManager,
    (db, schema, name): (&str, &str, &str), target: &str, mut snaps: Vec<Vec<u8>>,
) -> CasResult<()> {
    local_only()?;
    let table = cat.get_table_in_db(db, schema, name).cloned()
        .ok_or_else(|| error(37428, "A visão Ledger não pode ser transferida diretamente."))?;
    table.ensure_user_writable()?;
    let target = cat.get_schema(db, target).ok_or_else(|| error(15151, format!("Schema '{target}' não encontrado.")))?.name.clone();
    if table.schema.eq_ignore_ascii_case(&target) { return Ok(()); }
    let view = ledger_view(cat, &table)?;
    let history = history_table(cat, &table)?;
    if cat.object_name_taken(db, &target, name) {
        return Err(error(15530, format!("Objeto '{target}.{name}' já existe.")));
    }
    for constraint in &table.constraints {
        lock_name_now(engine, tid, (db, &table.schema, &constraint.name))?;
        lock_name_now(engine, tid, (db, &target, &constraint.name))?;
        if cat.object_name_taken(db, &target, &constraint.name) {
            return Err(error(15530, format!("Objeto '{target}.{}' já existe.", constraint.name)));
        }
    }
    lock_name_now(engine, tid, (db, &view.schema, &view.name))?;
    snaps.push(cat.ddl_capture(db, &view.schema, &view.name));
    // A visão e o histórico são objetos próprios; só a tabela citada troca de schema.
    drop_permissions(engine, Some(tid), db, PermClass::Object, &format!("{target}.{name}"))?;
    let current = with_catalog_undo(engine, Some(tid), cat, |_| snaps, |cat| {
        cat.transfer_object_schema_in_db(db, &target, schema, name, false)?;
        let current = cat.get_table_in_db(db, &target, name).cloned().unwrap();
        let sql = view_sql(&current, history.as_ref(), &view.columns);
        cat.alter_view_in_db(db, &view.schema, &view.name, &sql, None)?;
        Ok(current)
    })?;
    table_event(engine, cat, tid, &current, (&view.schema, &view.name), 2)?;
    drop_permissions(engine, Some(tid), db, PermClass::Object, &format!("{schema}.{name}"))
}

pub(super) fn rename(engine: &Engine, session: &mut SessionState, old: (&str, &str, &str), new: &str,
    kind: &str, old_column: &str,
) -> CasResult<()> {
    local_only()?;
    let (db, schema, name) = old;
    check_alter(engine, session, db)?;
    with_dml_txn(engine, session, |tid, session| {
        let keys = [(db.into(), schema.into(), name.into()), (db.into(), schema.into(), new.into())];
        let _locks = lock_objects(engine, session, &keys, |cat| {
            let base = cat.get_table_in_db(db, schema, name).or_else(|| cat.get_view_in_db(db, schema, name).and_then(|v| cat.ledger_view_table(v)));
            base.into_iter().map(|t| t.storage_key.clone()).collect()
        })?;
        check_alter(engine, session, db)?;
        let mut cat = engine.catalog.lock().unwrap();
        if let Some(view) = cat.get_view_in_db(db, schema, name).cloned() {
            let table = cat.ledger_view_table(&view).cloned().ok_or_else(|| CasError::NotFound(name.into()))?;
            if table.ledger.as_ref().unwrap().dropped { return Err(error(37427, "A visão Ledger já foi removida.")); }
            if kind != "OBJECT" { return Err(error(37428, "Tipo incompatível com uma visão Ledger.")); }
            if !name.eq_ignore_ascii_case(new) && cat.object_name_taken(db, schema, new) {
                return Err(error(2714, format!("Objeto '{new}' já existe.")));
            }
            lock_view_triggers(engine, Some(tid), &cat, db, schema, name)?;
            log_ddl(engine, tid, rename_capture(&cat, db, schema, name, schema, new))?;
            carry_permissions(engine, &cat, Some(tid), &keys, None)?;
            table_event(engine, &mut cat, tid, &table, (schema, new), 3)?;
            cat.rename_ledger_view(db, schema, name, new)?;
            if !name.eq_ignore_ascii_case(new) {
                drop_permissions(engine, Some(tid), db, PermClass::Object, &format!("{schema}.{name}"))?;
            }
            return Ok(());
        }
        let table = cat.get_table_in_db(db, schema, name).cloned().ok_or_else(|| CasError::NotFound(name.into()))?;
        let ledger = table.ledger.as_ref().ok_or_else(|| CasError::NotFound(name.into()))?;
        if ledger.dropped { return Err(error(37427, "A tabela Ledger já foi removida.")); }
        if ledger.kind == LedgerType::History { return Err(error(37428, "Não é permitido renomear o histórico Ledger.")); }
        let mut history = history_table(&cat, &table)?;
        let mut view = ledger_view(&cat, &table)?;
        lock_name_now(engine, tid, (&view.database, &view.schema, &view.name))?;
        let mut snaps = vec![cat.ddl_capture(db, schema, name), cat.ddl_capture(db, &view.schema, &view.name)];
        let mut column_targets = Vec::new();
        let table = match kind {
            "OBJECT" | "TABLE" => {
                if new.contains('.') { return Err(error(37428, "O schema de uma tabela Ledger não pode ser trocado por sp_rename.")); }
                if cat.object_name_taken(db, schema, new) && !name.eq_ignore_ascii_case(new) { return Err(error(2714, format!("Objeto '{new}' já existe."))); }
                carry_permissions(engine, &cat, Some(tid), &keys, None)?;
                log_ddl(engine, tid, snaps)?;
                cat.rename_table_in_db(db, schema, name, schema, new)?;
                let current = cat.get_table_in_db(db, schema, new).cloned().unwrap();
                table_event(engine, &mut cat, tid, &current, (&view.schema, &view.name), 2)?;
                current
            }
            "COLUMN" => {
                if table.ledger_generated(old_column).is_some() || table.ledger_column_dropped(old_column) {
                    return Err(error(37429, format!("Coluna Ledger '{old_column}' não pode ser renomeada.")));
                }
                if view.columns.iter().any(|col| col.name.eq_ignore_ascii_case(new) && !col.name.eq_ignore_ascii_case(old_column)) {
                    return Err(error(4506, format!("Coluna duplicada na visão Ledger: '{new}'.")));
                }
                let alias = view.columns.iter_mut().find(|col| col.name.eq_ignore_ascii_case(old_column))
                    .ok_or_else(|| CasError::NotFound(old_column.into()))?;
                alias.name = new.into();
                if let Some(history) = &history {
                    lock_name_now(engine, tid, (db, &history.schema, &history.name))?;
                    snaps.push(cat.ddl_capture(db, &history.schema, &history.name));
                }
                if !old_column.eq_ignore_ascii_case(new) {
                    column_targets.extend([keys[0].clone(), (db.into(), view.schema.clone(), view.name.clone())]);
                    if let Some(history) = &history {
                        column_targets.push((db.into(), history.schema.clone(), history.name.clone()));
                    }
                    for target in &column_targets {
                        carry_permissions(engine, &cat, Some(tid), std::slice::from_ref(target), Some((old_column, new)))?;
                    }
                }
                log_ddl(engine, tid, snaps)?;
                cat.rename_column_in_db(db, schema, name, old_column, new)?;
                if let Some(history) = &mut history {
                    cat.rename_column_in_db(db, &history.schema, &history.name, old_column, new)?;
                    *history = cat.get_table_in_db(db, &history.schema, &history.name).cloned().unwrap();
                    cat.replace_ledger_columns(history.clone())?;
                }
                let current = cat.get_table_in_db(db, schema, name).cloned().unwrap();
                let at = current.columns.iter().position(|col| col.name.eq_ignore_ascii_case(new)).unwrap();
                column_event(engine, &mut cat, tid, &current, at, new, 2)?;
                cat.replace_ledger_columns(current.clone())?;
                sync_indexes(&mut cat, &current)?;
                current
            }
            _ => return Err(error(37428, "Tipo de renomeação não suportado para Ledger.")),
        };
        let sql = view_sql(&table, history.as_ref(), &view.columns);
        cat.alter_view_in_db(db, &view.schema, &view.name, &sql, Some(view.columns))?;
        for (db, schema, name) in column_targets {
            engine.auth.change_column_permissions(&db, &format!("{schema}.{name}"), old_column, None)?;
        }
        if matches!(kind, "OBJECT" | "TABLE") && !name.eq_ignore_ascii_case(new) {
            drop_permissions(engine, Some(tid), db, PermClass::Object, &format!("{schema}.{name}"))?;
        }
        Ok(())
    })
}

fn ensure_catalog(engine: &Engine, cat: &mut CatalogManager, tid: TxnId, db: &str) -> CasResult<()> {
    if cat.get_internal_table(db, TRANSACTIONS).is_some() {
        let txn = engine.txn.lock().unwrap();
        let name = LockResource::Object(format!("{db}.sys.{TRANSACTIONS}").to_lowercase());
        if txn.lock_manager().active_locks().iter().any(|lock| {
            lock.txn_id != tid && lock.resource == name && lock.status == cassql_txn::LockStatus::Grant
        }) {
            return Err(error(1222, "Outra transação está criando o catálogo Ledger do banco."));
        }
        return Ok(());
    }
    for name in [TRANSACTIONS, BLOCKS, TABLE_HISTORY, COLUMN_HISTORY] {
        let columns = cassql_catalog::ledger_catalog_columns(name).unwrap().iter()
            .map(|&(name, typ)| ColumnMeta::new(name, typ, false, false)).collect();
        new_table(engine, cat, tid, (db, "sys", name), columns, true)?;
    }
    Ok(())
}

fn internal_key(cat: &CatalogManager, db: &str, name: &str) -> CasResult<String> {
    cat.get_internal_table(db, name).map(|table| table.storage_key.clone()).ok_or_else(|| CasError::NotFound(format!("{db}.sys.{name}")))
}

pub(super) fn system_view(engine: &Engine, session: &SessionState, db: &str, name: &str) -> CasResult<Option<ResultSet>> {
    if !name.eq_ignore_ascii_case(TRANSACTIONS) && !name.eq_ignore_ascii_case(BLOCKS)
        && !name.eq_ignore_ascii_case(TABLE_HISTORY) && !name.eq_ignore_ascii_case(COLUMN_HISTORY) { return Ok(None); }
    let Some(schema) = cassql_catalog::ledger_catalog_columns(name) else { return Ok(None); };
    local_only()?;
    authorize(engine, session, db, Permission::ViewLedgerContent)?;
    let cat = engine.catalog.lock().unwrap();
    let columns = schema.iter().map(|&(name, ty)| TypedColumn {
        name: name.into(), sql_type: parse_sql_type_str(ty), nullable: false,
    }).collect();
    let rows = if let Some(table) = cat.get_internal_table(db, name) {
        let values = cat.storage_ref().scan_rows_with_ids(&table.storage_key)?;
        let others = engine.txn.lock().unwrap().other_active_undo(None);
        confirmed_rows(values, &others, &table.storage_key).into_iter()
            .map(|raw| serde_json::from_slice(&raw).map_err(CasError::from)).collect::<CasResult<_>>()?
    } else { Vec::new() };
    Ok(Some(ResultSet { columns, rows }))
}

fn table_event(engine: &Engine, cat: &mut CatalogManager, tid: TxnId, table: &TableMeta,
    (schema, view): (&str, &str), operation: i8,
) -> CasResult<()> {
    let sequence = event_sequence(engine, cat, tid, table)?;
    let key = internal_key(cat, &table.database, TABLE_HISTORY)?;
    let row = [
        SqlValue::I32(table.object_id), SqlValue::String(table.schema.clone()), SqlValue::String(table.name.clone()),
        SqlValue::String(schema.into()), SqlValue::String(view.into()), SqlValue::I8(operation),
        SqlValue::String(["CREATE", "DROP", "RENAME", "RENAME_VIEW"][operation as usize].into()),
        SqlValue::I64(tid.0 as i64), SqlValue::I64(sequence),
    ];
    record_schema_event(engine, cat, tid, table, sequence, 4, &row)?;
    insert_aux(engine, cat, tid, &key, &row)
}

fn column_event(engine: &Engine, cat: &mut CatalogManager, tid: TxnId, table: &TableMeta,
    index: usize, column: &str, operation: i8,
) -> CasResult<()> {
    let sequence = event_sequence(engine, cat, tid, table)?;
    let key = internal_key(cat, &table.database, COLUMN_HISTORY)?;
    let row = [
        SqlValue::I32(table.object_id), SqlValue::I32(index as i32 + 1), SqlValue::String(column.into()), SqlValue::I8(operation),
        SqlValue::String(["CREATE", "ADD", "RENAME", "DROP"][operation as usize].into()),
        SqlValue::I64(tid.0 as i64), SqlValue::I64(sequence),
    ];
    record_schema_event(engine, cat, tid, table, sequence, 5, &row)?;
    insert_aux(engine, cat, tid, &key, &row)
}

fn record_schema_event(engine: &Engine, cat: &CatalogManager, tid: TxnId, table: &TableMeta,
    sequence: i64, tag: u8, values: &[SqlValue],
) -> CasResult<()> {
    let db = cat.get_database(&table.database).ok_or_else(|| CasError::NotFound(table.database.clone()))?;
    let hash = Some(hash_catalog_row(tag, values)?);
    engine.txn.lock().unwrap().record_undo(tid, UndoEntry::Ledger(LedgerChange {
        database_id: db.database_id, table_id: table.object_id, sequence, hash, schema_event: true,
    }))
}

fn event_sequence(engine: &Engine, cat: &CatalogManager, tid: TxnId, table: &TableMeta) -> CasResult<i64> {
    let txn = engine.txn.lock().unwrap();
    let sequence = position(txn.undo_mark(tid))?;
    remember(cat, &txn, tid, table, sequence, None)?;
    Ok(sequence)
}

pub(super) fn has_open_changes(cat: &CatalogManager, txn: &TxnManager, db: &str) -> bool {
    if !cat.storage_ref().is_new_format() { return false; }
    cat.get_database(db).is_some_and(|db| txn.active_ledger_in_db(db.database_id))
}

impl LedgerState {
    pub(super) fn open(cat: &CatalogManager, txn: &TxnManager) -> CasResult<Self> {
        let mut state = Self::default();
        if !cat.storage_ref().is_new_format() { return Ok(state); }
        for db in cat.list_databases() {
            if cat.get_internal_table(&db.name, TRANSACTIONS).is_none() { continue; }
            let transactions = internal_key(cat, &db.name, TRANSACTIONS)?;
            let blocks = internal_key(cat, &db.name, BLOCKS)?;
            let mut open = OpenBlock::default();
            cat.storage_ref().for_each_row(&blocks, |_, raw| {
                let row: Vec<SqlValue> = serde_json::from_slice(raw)?;
                let id = row.first().ok_or_else(|| error(37337, "Bloco Ledger sem ID."))?.to_i64()?;
                if id >= open.id {
                    open.id = id.checked_add(1).ok_or_else(|| error(37337, "ID de bloco Ledger excedido."))?;
                    open.previous = hash_block(&row)?;
                }
                Ok(())
            })?;
            let mut pending = BTreeMap::new();
            let mut last = None;
            cat.storage_ref().for_each_row(&transactions, |_, raw| {
                let row: Vec<SqlValue> = serde_json::from_slice(raw)?;
                let [id, block, ordinal, SqlValue::DateTime(time), ..] = row.as_slice() else { return Err(error(37337, "Transação Ledger incompleta.")); };
                let id = id.to_i64()?;
                if id < 1 { return Err(error(37337, "ID de transação Ledger inválido.")); }
                if (id as u64) < cassql_core::det::RAFT_TXN_ID_BASE { txn.advance_next_id(id as u64 + 1); }
                let block = block.to_i64()?;
                let ordinal = ordinal.to_i64()?;
                if last.is_none_or(|(last_block, last_ordinal, _)| (block, ordinal) > (last_block, last_ordinal)) {
                    last = Some((block, ordinal, *time));
                }
                if block == open.id {
                    if pending.insert(ordinal, hash_transaction(&row)?).is_some() {
                        return Err(error(37337, "Ordinal Ledger duplicado."));
                    }
                } else if block < 0 || block > open.id {
                    return Err(error(37337, "Bloco Ledger inválido."));
                }
                Ok(())
            })?;
            if pending.len() >= BLOCK_SIZE || pending.keys().copied().ne(0..pending.len() as i64) {
                return Err(error(37337, "Sequência de transações Ledger inválida."));
            }
            open.leaves.extend(pending.into_values());
            open.last_time = last.map(|(_, _, time)| time);
            state.databases.insert(db.database_id, open);
        }
        Ok(state)
    }

    #[allow(clippy::type_complexity)]
    pub(super) fn prepare(&self, engine: &Engine, cat: &mut CatalogManager, txn: &TxnManager,
        tid: TxnId, session: &SessionState, changes: Vec<LedgerChange>,
    ) -> CasResult<Vec<Commit>> {
        type TableLeaves = BTreeMap<i32, Vec<(i64, [u8; 32])>>;
        let mut databases: BTreeMap<i32, (TableLeaves, BTreeMap<i64, [u8; 32]>, BTreeSet<i32>)> = BTreeMap::new();
        for change in changes {
            let (tables, events, schemas) = databases.entry(change.database_id).or_default();
            schemas.insert(change.table_id);
            if let Some(hash) = change.hash {
                if change.schema_event { events.insert(change.sequence, hash); }
                else { tables.entry(change.table_id).or_default().push((change.sequence, hash)); }
            }
        }
        if databases.values().map(|(tables, _, _)| tables.len()).sum::<usize>() > 200 {
            return Err(error(37364, "Uma transação pode alterar até 200 tabelas Ledger."));
        }
        let login = if cassql_core::det::is_active() { session.login_name.clone() }
            else { engine.auth.original_login(session.session_id, &session.login_name) };
        let time = now_ticks();
        let names: BTreeMap<_, _> = cat.list_databases().into_iter().map(|db| (db.database_id, db.name)).collect();
        let mut commits = Vec::with_capacity(databases.len());
        for (db_id, (tables, events, schemas)) in databases {
            let db = names.get(&db_id).ok_or_else(|| error(37336, "Banco Ledger não encontrado no COMMIT."))?;
            let mut hashes = vec![2, tables.len() as u8];
            for (table, mut leaves) in tables {
                leaves.sort_unstable_by_key(|(sequence, _)| *sequence);
                hashes.extend_from_slice(&table.to_le_bytes());
                hashes.extend_from_slice(&merkle_root(leaves.into_iter().map(|(_, hash)| hash).collect()));
            }
            hashes.extend_from_slice(&merkle_root(events.into_values().collect()));
            hashes.extend_from_slice(&(schemas.len() as u32).to_le_bytes());
            for id in schemas {
                let table = cat.all_tables_in_db(db).find(|table| table.object_id == id).ok_or_else(|| error(37372, "Tabela Ledger ausente."))?;
                let history = history_table(cat, table)?;
                let view = ledger_view(cat, table)?;
                hashes.extend_from_slice(&id.to_le_bytes());
                hashes.extend_from_slice(&hash_schema(table, history.as_ref(), &view)?);
            }
            let (block, previous, leaves) = self.databases.get(&db_id)
                .map_or((0, [0; 32], &[][..]), |open| (open.id, open.previous, open.leaves.as_slice()));
            if block == i64::MAX { return Err(error(37340, "ID de bloco Ledger excedido.")); }
            let row = [SqlValue::I64(transaction_id(txn, tid)?), SqlValue::I64(block), SqlValue::I32(leaves.len() as i32),
                SqlValue::DateTime(time), SqlValue::String(login.clone()), SqlValue::Bytes(hashes)];
            let transaction = hash_transaction(&row)?;
            let key = internal_key(cat, db, TRANSACTIONS)?;
            insert_aux_with_txn(engine, cat, txn, tid, &key, &row)?;
            let closed = if leaves.len() + 1 == BLOCK_SIZE {
                let root = merkle_root(leaves.iter().copied().chain([transaction]).collect());
                let header = [SqlValue::I64(block), SqlValue::Bytes(root.to_vec()), SqlValue::I64(BLOCK_SIZE as i64), SqlValue::Bytes(previous.to_vec())];
                let key = internal_key(cat, db, BLOCKS)?;
                insert_aux_with_txn(engine, cat, txn, tid, &key, &header)?;
                Some(hash_block(&header)?)
            } else { None };
            commits.push(Commit { database_id: db_id, transaction, closed, time });
        }
        Ok(commits)
    }

    /// Igual em todos os nós: o estado só avança por entradas aplicadas.
    pub(super) fn follows(&self, placed: &[Placed]) -> bool {
        placed.iter().all(|item| self.databases.get(&item.commit.database_id).map_or((0, 0), |open| (open.id, open.leaves.len() as i64))
            == (item.block, item.ordinal))
    }

    pub(super) fn confirm_placed(&mut self, placed: Vec<Placed>) { self.confirm(placed.into_iter().map(|item| item.commit).collect()); }

    pub(super) fn confirm(&mut self, commits: Vec<Commit>) {
        for commit in commits {
            let open = self.databases.entry(commit.database_id).or_default();
            open.last_time = Some(commit.time);
            if let Some(hash) = commit.closed {
                open.id += 1;
                open.previous = hash;
                open.leaves.clear();
            } else {
                open.leaves.push(commit.transaction);
            }
        }
    }
}

pub(super) fn reload(engine: &Engine, cat: &mut CatalogManager) -> CasResult<()> {
    let txn = engine.txn.lock().unwrap();
    let mut state = engine.ledger.lock().unwrap();
    match LedgerState::open(cat, &txn) {
        Ok(restored) => { *state = restored; Ok(()) }
        Err(error) => {
            cat.storage().require_recovery();
            engine.wal.lock().unwrap().require_recovery("Falha ao reabrir estado Ledger.".into());
            Err(error)
        }
    }
}

pub(super) fn after_drop(engine: &Engine, database_id: i32) {
    engine.ledger.lock().unwrap().databases.remove(&database_id);
}

fn insert_aux(engine: &Engine, cat: &mut CatalogManager, tid: TxnId, key: &str, values: &[SqlValue]) -> CasResult<()> {
    let txn = engine.txn.lock().unwrap();
    insert_aux_with_txn(engine, cat, &txn, tid, key, values)
}

fn insert_aux_with_txn(engine: &Engine, cat: &mut CatalogManager, txn: &TxnManager, tid: TxnId,
    key: &str, values: &[SqlValue],
) -> CasResult<()> {
    let data = serde_json::to_vec(values)?;
    let rid = cat.storage().insert_row_returning_id(key, data.clone())?;
    if let Err(error) = txn.record_undo(tid, UndoEntry::Insert { table: key.into(), page_id: rid.page_id, slot_id: rid.slot_id }) {
        undo_insert_strict(cat, key, rid)?;
        return Err(error);
    }
    engine.wal.lock().unwrap().append(tid.0, WalRecordType::Insert {
        table: key.into(), data, rid: Some((rid.page_id, rid.slot_id)),
    })?;
    cat.storage().maintain_indexes_on_insert(key, values, rid)?;
    txn.lock_manager().acquire(tid, LockResource::Row(key.into(), rid.page_id, rid.slot_id), LockMode::Exclusive, 0)?;
    Ok(())
}
