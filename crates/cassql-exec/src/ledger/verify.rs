use super::*;
use cassql_catalog::DatabaseSnapshot;
use cassql_storage::StorageManager;
use chrono::NaiveDateTime;
use std::path::Path;

type Hash = [u8; 32];
/// Posição de cada transação na ordem de COMMIT. O ID nasce no início e não segue essa ordem.
type CommitOrder = BTreeMap<i64, usize>;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Digest {
    database_name: String,
    block_id: i64,
    hash: String,
    last_transaction_commit_time: String,
    digest_time: String,
}

pub(crate) fn system_proc(engine: &Engine, session: &mut SessionState, qualified: &str, name: &str,
    params: &[(Option<String>, SqlValue, bool)],
) -> Option<CasResult<ExecResult>> {
    let (schema, _) = qualified.rsplit_once('.').unwrap_or(("sys", qualified));
    let (database, schema) = schema.rsplit_once('.').unwrap_or((&session.current_db, schema));
    if !schema.eq_ignore_ascii_case("sys") { return None; }
    let permission = match name {
        "sp_generate_database_ledger_digest" => Permission::GenerateLedgerDigest,
        "sp_verify_database_ledger" | "sp_verify_database_ledger_from_digest_storage" => Permission::ViewLedgerContent,
        _ => return None,
    };
    Some((|| {
        local_only()?;
        if !database.eq_ignore_ascii_case(&session.current_db) {
            return Err(error(911, format!("Banco '{database}' não encontrado.")));
        }
        authorize(engine, session, &session.current_db, permission)?;
        check_database_open(engine, session, &session.current_db, false)?;
        match name {
            "sp_generate_database_ledger_digest" if params.is_empty() => generate(engine, session),
            "sp_generate_database_ledger_digest" => Err(error(8144, "A procedure de digest Ledger não aceita parâmetros.")),
            "sp_verify_database_ledger_from_digest_storage" => Err(error(40517, "A verificação Ledger por armazenamento externo não é suportada.")),
            _ => {
                let (digests, table) = arguments(params)?;
                verify(engine, session, digests, table)
            }
        }
    })())
}

fn arguments(params: &[(Option<String>, SqlValue, bool)]) -> CasResult<(&str, Option<&str>)> {
    let mut values = [None; 2];
    for (i, (name, value, output)) in params.iter().enumerate() {
        let index = match name.as_deref() {
            Some(name) if name.eq_ignore_ascii_case("@digests") => 0,
            Some(name) if name.eq_ignore_ascii_case("@table_name") => 1,
            None if i < 2 => i,
            _ => return Err(error(8144, "Parâmetro desconhecido na verificação Ledger.")),
        };
        if *output || values[index].replace(value).is_some() { return Err(error(8144, "Parâmetro inválido ou repetido na verificação Ledger.")); }
    }
    let Some(SqlValue::String(digests)) = values[0] else { return Err(error(37365, "Informe @digests como JSON.")); };
    let table = match values[1] {
        Some(SqlValue::String(name)) => Some(name.as_str()),
        Some(SqlValue::Null) | None => None,
        _ => return Err(error(37435, "@table_name inválido.")),
    };
    Ok((digests, table))
}

fn one(name: &str, ty: SqlType, value: SqlValue) -> ExecResult {
    let mut out = ExecResult::default();
    out.push_result_set(ResultSet { columns: vec![TypedColumn { name: name.into(), sql_type: ty, nullable: false }], rows: vec![vec![value]] });
    out
}

fn iso(ticks: i64) -> String {
    cassql_types::datetime::format_datetime(ticks, Some(7)).replace(' ', "T")
}

fn generate(engine: &Engine, session: &SessionState) -> CasResult<ExecResult> {
    ensure_not_interrupted(engine, session)?;
    if session.current_txn.is_some() { return Err(error(226, "Gere o digest Ledger fora de uma transação de usuário.")); }
    let mut cat = engine.catalog.lock().unwrap();
    let database = cat.get_database(&session.current_db).ok_or_else(|| CasError::NotFound(session.current_db.clone()))?.clone();
    let txn = engine.txn.lock().unwrap();
    let mut state = engine.ledger.lock().unwrap();
    let open = state.databases.get_mut(&database.database_id).ok_or_else(|| error(37392, "O banco não tem transações Ledger confirmadas."))?;
    let time = open.last_time.ok_or_else(|| error(37392, "O banco não tem transações Ledger confirmadas."))?;
    let (block_id, hash) = if open.leaves.is_empty() {
        (open.id.checked_sub(1).filter(|id| *id >= 0).ok_or_else(|| error(37392, "Nenhum bloco Ledger disponível."))?, open.previous)
    } else {
        if database.is_read_only { return Err(error(3906, "Não é possível fechar um bloco Ledger em banco somente leitura.")); }
        let key = internal_key(&cat, &database.name, BLOCKS)?;
        let next_id = open.id.checked_add(1).ok_or_else(|| error(37340, "ID do bloco Ledger excedido."))?;
        let root = merkle_root(open.leaves.clone());
        let row = [SqlValue::I64(open.id), SqlValue::Bytes(root.to_vec()), SqlValue::I64(open.leaves.len() as i64), SqlValue::Bytes(open.previous.to_vec())];
        let hash = hash_block(&row)?;
        ensure_not_interrupted(engine, session)?;
        let tid = txn.begin_with_options(IsolationLevel::ReadCommitted, false, session.deadlock_priority);
        let persisted = insert_aux_with_txn(engine, &mut cat, &txn, tid, &key, &row).and_then(|()| txn.commit_with(tid, || {
            engine.wal.lock().unwrap().flush()?;
            cat.storage().commit_flush()?;
            engine.wal.lock().unwrap().commit(tid.0)
        }));
        if let Err(failure) = persisted {
            if engine.wal.lock().unwrap().ensure_writable().is_ok() {
                let entries = txn.rollback(tid)?;
                drop(state);
                drop(txn);
                let undone = apply_undo_entries(engine, tid, &mut cat, entries)
                    .and_then(|()| cat.storage().commit_flush())
                    .and_then(|()| engine.wal.lock().unwrap().abort(tid.0));
                if let Err(error) = undone {
                    engine.wal.lock().unwrap().require_recovery("Falha ao desfazer fechamento de bloco Ledger.".into());
                    cat.storage().require_recovery();
                    return Err(error);
                }
            } else { cat.storage().require_recovery(); }
            return Err(failure);
        }
        let block_id = open.id;
        open.id = next_id;
        open.previous = hash;
        open.leaves.clear();
        (block_id, hash)
    };
    let digest = Digest {
        database_name: database.name,
        block_id,
        hash: format!("0x{}", hash.iter().map(|byte| format!("{byte:02X}")).collect::<String>()),
        last_transaction_commit_time: iso(time),
        digest_time: iso(now_ticks()),
    };
    Ok(one("latest_digest", SqlType::NVarChar { max: None }, SqlValue::String(serde_json::to_string(&digest)?)))
}

struct DiskSnapshot(PathBuf);

const SNAPSHOT_FILES: [&str; 4] = ["catalog.json", "catalog_meta.json", "indexes.json", "casdata.db"];

impl Drop for DiskSnapshot {
    fn drop(&mut self) {
        for name in SNAPSHOT_FILES {
            let _ = std::fs::remove_file(self.0.join(name));
        }
        if let Err(error) = std::fs::remove_dir(&self.0) {
            tracing::warn!(%error, "Falha ao remover snapshot de verificação Ledger");
        }
    }
}

impl DiskSnapshot {
    fn copy(engine: &Engine, session: &SessionState) -> CasResult<Self> {
        let mut cat = engine.catalog.lock().unwrap();
        let db = &session.current_db;
        if has_open_ddl(engine, db) || has_open_changes(&cat, &engine.txn.lock().unwrap(), db) {
            return Err(error(1222, "A verificação Ledger requer que as gravações pendentes do banco terminem."));
        }
        let folder = engine.data_dir.join(format!("ledger-verify-{}", uuid::Uuid::new_v4().simple()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new().mode(0o700).create(&folder)?;
        }
        #[cfg(not(unix))]
        std::fs::create_dir(&folder)?;
        let snapshot = Self(folder);
        cassql_core::private_fs::try_protect(&snapshot.0)?;
        if session.cluster_principal_id.is_none() {
            cat.flush_pending()?;
            settle_aborts(engine, &mut cat)?;
            cat.storage().flush_verification_snapshot()?;
        }
        // ponytail: o catálogo fica preso só na cópia dos arquivos, por blocos; use snapshot copy-on-write quando disponível.
        for name in SNAPSHOT_FILES {
            use std::io::{Read, Write};
            let file = engine.data_dir.join(name);
            // No Raft a leitura não grava nos arquivos do motor, e o `indexes.json` pode estar atrás do heap.
            if name == "indexes.json" && session.cluster_principal_id.is_some() && cat.storage_ref().indexes_pending() {
                let mut target = cassql_core::private_fs::create_secret(&snapshot.0.join(name))?;
                cat.storage_ref().write_indexes(&mut target)?;
                continue;
            }
            if name == "indexes.json" && !file.try_exists()? { continue; }
            let mut source = std::fs::File::open(file)?;
            let mut target = cassql_core::private_fs::create_secret(&snapshot.0.join(name))?;
            let mut buffer = vec![0; 1024 * 1024];
            loop {
                ensure_not_interrupted(engine, session)?;
                let count = source.read(&mut buffer)?;
                if count == 0 { break; }
                target.write_all(&buffer[..count])?;
            }
        }
        Ok(snapshot)
    }
}

fn is_snapshot_link(metadata: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // Inclui junctions e outros pontos de nova análise.
        metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    metadata.is_symlink()
}

fn remove_snapshot(path: &Path) -> std::io::Result<()> {
    let metadata = path.symlink_metadata()?;
    if !metadata.is_dir() || is_snapshot_link(&metadata) { return Ok(()); }
    let mut files = Vec::new();
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        let name = entry.file_name();
        if !name.to_str().is_some_and(|name| SNAPSHOT_FILES.contains(&name)) { return Ok(()); }
        let metadata = entry.path().symlink_metadata()?;
        if !metadata.is_file() || is_snapshot_link(&metadata) { return Ok(()); }
        files.push(entry.path());
    }
    for file in files { std::fs::remove_file(file)?; }
    std::fs::remove_dir(path)
}

pub(crate) fn clean_snapshots(data_dir: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(data_dir)? {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                tracing::warn!(%error, "Falha ao ler entrada da pasta de dados na limpeza Ledger");
                continue;
            }
        };
        let filename = entry.file_name();
        let Some(id) = filename.to_str().and_then(|name| name.strip_prefix("ledger-verify-")) else { continue };
        if id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            if let Err(error) = remove_snapshot(&entry.path()) {
                tracing::warn!(%error, path = %entry.path().display(), "Falha ao remover snapshot de verificação Ledger");
            }
        }
    }
    Ok(())
}

fn invalid(message: impl Into<String>) -> CasError { error(37392, message) }

fn parse_digest(input: &str) -> CasResult<Vec<Digest>> {
    let digests: Vec<Digest> = if input.trim_start().starts_with('[') { serde_json::from_str(input) } else { serde_json::from_str(input).map(|value| vec![value]) }
        .map_err(|_| invalid("Formato dos digests Ledger inválido."))?;
    if digests.is_empty() { return Err(invalid("Informe pelo menos um digest Ledger.")); }
    Ok(digests)
}

fn parse_hash(input: &str) -> CasResult<Hash> {
    let bytes = input.strip_prefix("0x").filter(|value| value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| invalid("Hash de digest Ledger inválido."))?;
    let mut hash = [0; 32];
    for (i, slot) in hash.iter_mut().enumerate() {
        *slot = u8::from_str_radix(&bytes[2 * i..2 * i + 2], 16).map_err(|_| invalid("Hash de digest Ledger inválido."))?;
    }
    Ok(hash)
}

fn snapshot_data(path: &Path, db: &str) -> CasResult<(DatabaseSnapshot, StorageManager)> {
    Ok((DatabaseSnapshot::read_from_disk(path, db)?, StorageManager::open_read_only_snapshot(path.into(), 32)?))
}

type Leaves = BTreeMap<(i64, i32), BTreeMap<i64, Hash>>;

fn verify(engine: &Engine, session: &SessionState, input: &str, table: Option<&str>) -> CasResult<ExecResult> {
    let digests = parse_digest(input)?;
    let snapshot = DiskSnapshot::copy(engine, session)?;
    verify_copy(engine, session, &snapshot, digests, table)
}

pub struct Verification {
    snapshot: DiskSnapshot,
    digests: Vec<Digest>,
    table: Option<String>,
}

impl Verification {
    pub fn copy(engine: &Engine, session: &mut SessionState, stmt: &Statement) -> CasResult<Self> {
        let stmt = if let Statement::Block(batch) = stmt {
            let [declare @ Statement::Declare { .. }, exec] = batch.as_slice() else { return Err(invalid("Lote de verificação inválido.")); };
            procedural::execute_scalar_rpc(engine, session, declare)?;
            exec
        } else { stmt };
        let Statement::Exec(call) = stmt else { return Err(invalid("Chamada de verificação inválida.")); };
        authorize(engine, session, &session.current_db, Permission::ViewLedgerContent)?;
        check_database_open(engine, session, &session.current_db, false)?;
        let params = call.args.iter().map(|arg| {
            let value = eval_expr(engine, session, &arg.value, &RowContext::empty(), &CteMap::new(), None)?;
            Ok((arg.name.clone(), value, arg.output))
        }).collect::<CasResult<Vec<_>>>()?;
        let (input, table) = arguments(&params)?;
        Ok(Self { digests: parse_digest(input)?, table: table.map(str::to_owned), snapshot: DiskSnapshot::copy(engine, session)? })
    }

    pub fn verify(self, engine: &Engine, session: &SessionState) -> CasResult<ExecResult> {
        verify_copy(engine, session, &self.snapshot, self.digests, self.table.as_deref())
    }
}

fn verify_copy(engine: &Engine, session: &SessionState, snapshot: &DiskSnapshot, digests: Vec<Digest>, table: Option<&str>) -> CasResult<ExecResult> {
    let (catalog, storage) = snapshot_data(&snapshot.0, &session.current_db)?;
    let check = || ensure_not_interrupted(engine, session);
    let tables = tables_by_id(&catalog)?;
    let internal = |name| catalog.tables.iter().find(|t| t.internal && t.schema.eq_ignore_ascii_case("sys") && t.name.eq_ignore_ascii_case(name))
        .ok_or_else(|| invalid(format!("Tabela interna Ledger '{name}' ausente.")));
    let table_history = internal(TABLE_HISTORY)?;
    let column_history = internal(COLUMN_HISTORY)?;
    let tx = internal(TRANSACTIONS)?;
    let blocks = internal(BLOCKS)?;
    let target = table.map(|name| resolve_target(&catalog, name)).transpose()?;
    let selected = |table: &TableMeta| target.is_none_or(|id| id == table.object_id);
    let order = commit_order(&storage, tx, check)?;
    let mut leaves = Leaves::new();
    let mut owners = BTreeSet::new();
    let mut view_ids = BTreeSet::new();
    let mut actual_schemas = BTreeMap::new();
    for table in tables.values().filter(|t| t.ledger.as_ref().is_some_and(|l| l.kind != LedgerType::History)) {
        check()?;
        let ledger = table.ledger.as_ref().unwrap();
        let history = ledger.history_table_id.map(|id| {
            if !owners.insert(id) { return Err(invalid("Histórico compartilhado entre tabelas Ledger.")); }
            tables.get(&id).copied().filter(|h| {
                h.ledger.as_ref().is_some_and(|l| l.kind == LedgerType::History && l.dropped == ledger.dropped &&
                    l.generated_columns == ledger.generated_columns && l.dropped_columns == ledger.dropped_columns) &&
                h.columns.len() == table.columns.len() && h.columns.iter().zip(&table.columns).all(|(a, b)| a.name == b.name && a.type_name == b.type_name)
            }).ok_or_else(|| invalid("Esquema do histórico Ledger diverge da tabela principal."))
        }).transpose()?;
        if (ledger.kind == LedgerType::Updatable) != history.is_some() { return Err(invalid("Histórico Ledger incompatível.")); }
        let view = ledger.ledger_view_id.and_then(|id| {
            view_ids.insert(id).then(|| catalog.views.iter().find(|v| v.object_id == id)).flatten()
        }).ok_or_else(|| invalid("Visão Ledger ausente ou compartilhada."))?;
        validate_generated(table)?;
        if view.columns.len() != table.columns.len() - ledger.generated_columns.len() + 4 ||
            view.definition_sql != view_sql(table, history, &view.columns)
        { return Err(error(37499, format!("Definição da visão Ledger '{}.{}' diverge.", view.schema, view.name))); }
        actual_schemas.insert(table.object_id, hash_schema(table, history, view)?);
        if !selected(table) { continue; }
        scan_table(&storage, table, table, false, &order, &mut leaves, check)?;
        if let Some(history) = history { scan_table(&storage, table, history, true, &order, &mut leaves, check)?; }
    }
    if tables.values().any(|t| t.ledger.as_ref().is_some_and(|l| l.kind == LedgerType::History) && !owners.contains(&t.object_id)) {
        return Err(invalid("Histórico Ledger sem tabela principal."));
    }

    for internal in [tx, blocks, table_history, column_history] {
        let expected = cassql_catalog::ledger_catalog_columns(&internal.name).unwrap();
        if internal.columns.len() != expected.len() || internal.columns.iter().zip(expected).any(|(col, &(name, typ))| col.name != name || col.type_name != typ) {
            return Err(invalid(format!("Esquema da tabela interna '{}' inválido.", internal.name)));
        }
        verify_heap_columns(&storage, internal)?;
        verify_indexes(&storage, internal, check)?;
    }
    let mut events = verify_events(&storage, table_history, column_history, &tables, &order, check)?;
    let verified = verify_chain(&storage, tx, blocks, &tables, &mut leaves, target, digests, &catalog.database,
        &mut events, &actual_schemas, check)?;
    // Depois da cadeia: linha adulterada sai com o número do Ledger, não como divergência de índice.
    for table in tables.values().filter(|t| t.ledger.as_ref().is_some_and(|l| l.kind != LedgerType::History) && selected(t)) {
        verify_indexes(&storage, table, check)?;
        if let Some(id) = table.ledger.as_ref().unwrap().history_table_id { verify_indexes(&storage, tables[&id], check)?; }
    }
    Ok(one("last_verified_block_id", SqlType::BigInt, SqlValue::I64(verified.last)))
}

fn tables_by_id(catalog: &DatabaseSnapshot) -> CasResult<BTreeMap<i32, &TableMeta>> {
    let mut ids = BTreeMap::new();
    let mut keys = BTreeSet::new();
    for table in &catalog.tables {
        if ids.insert(table.object_id, table).is_some() || !keys.insert(&table.storage_key) {
            return Err(invalid("Identidade duplicada no catálogo Ledger."));
        }
    }
    Ok(ids)
}

fn resolve_target(catalog: &DatabaseSnapshot, input: &str) -> CasResult<i32> {
    let object = parse_sql(&format!("SELECT * FROM {input}"));
    if let Ok(stmts) = object {
        if let [Statement::Query(query)] = stmts.as_slice() {
            if let SetExpr::Select(select) = &query.body {
                if let [TableWithJoins { relation: TableFactor::Table { name, alias: None, hints }, joins }] = select.from.as_slice() {
                    if name.parts.len() <= 2 && joins.is_empty() && hints.is_empty() && select.where_clause.is_none()
                        && select.group_by.is_empty() && select.having.is_none() && query.order_by.is_empty()
                    {
                        if let Some(table) = catalog.tables.iter().find(|t| t.name.eq_ignore_ascii_case(name.name()) &&
                            t.schema.eq_ignore_ascii_case(name.schema().unwrap_or("dbo")) &&
                            t.ledger.as_ref().is_some_and(|l| !l.dropped && l.kind != LedgerType::History)) {
                            return Ok(table.object_id);
                        }
                    }
                }
            }
        }
    }
    Err(error(37435, "@table_name deve identificar uma tabela Ledger deste banco."))
}

fn validate_generated(table: &TableMeta) -> CasResult<()> {
    let ledger = table.ledger.as_ref().unwrap();
    let count = if ledger.kind == LedgerType::AppendOnly { 2 } else { 4 };
    if ledger.generated_columns.len() != count { return Err(invalid("Colunas geradas Ledger incompletas.")); }
    for (kind, _) in &GENERATED[..count] {
        let mut cols = ledger.generated_columns.iter().filter(|col| col.kind == *kind);
        if let Some(col) = cols.next() {
            if cols.next().is_none() && table.columns.iter().filter(|c| c.name == col.name && c.type_name.eq_ignore_ascii_case("bigint")).count() == 1 {
                continue;
            }
        }
        return Err(invalid("Coluna gerada Ledger inválida."));
    }
    Ok(())
}

/// `verify_chain` confere depois a ordem, os IDs e os hashes lidos aqui.
fn commit_order(storage: &StorageManager, tx: &TableMeta, mut check: impl FnMut() -> CasResult<()>) -> CasResult<CommitOrder> {
    let mut order = CommitOrder::new();
    storage.for_each_row(&tx.storage_key, |_, raw| {
        check()?;
        let row: Vec<SqlValue> = serde_json::from_slice(raw)?;
        let Some(SqlValue::I64(id)) = row.first() else { return Err(invalid("Linha de transação Ledger inválida.")); };
        order.insert(*id, order.len());
        Ok(())
    })?;
    Ok(order)
}

fn scan_table(storage: &StorageManager, table: &TableMeta, source: &TableMeta, history: bool, order: &CommitOrder,
    leaves: &mut Leaves, mut check: impl FnMut() -> CasResult<()>,
) -> CasResult<()> {
    verify_heap_columns(storage, source)?;
    let cols = GENERATED.map(|(kind, _)| table.columns.iter().position(|c| table.ledger_generated(&c.name).is_some_and(|col| col.kind == kind)));
    storage.for_each_row(&source.storage_key, |_, raw| {
        check()?;
        let row: Vec<SqlValue> = serde_json::from_slice(raw)?;
        let read = |i: usize| cols[i].and_then(|index| row.get(index)).unwrap_or(&SqlValue::Null);
        let start = match (read(0), read(1)) {
            (SqlValue::I64(id), SqlValue::I64(seq)) if *id > 0 && *seq >= 0 => (*id, *seq),
            _ => return Err(invalid("Início de versão Ledger inválido.")),
        };
        let end = match (read(2), read(3), history) {
            (SqlValue::I64(id), SqlValue::I64(seq), true) if (order.get(id), *seq) > (order.get(&start.0), start.1) => Some((*id, *seq)),
            (SqlValue::Null, SqlValue::Null, false) => None,
            _ => return Err(invalid("Fim de versão Ledger inválido.")),
        };
        for (end, (id, seq)) in [(false, Some(start)), (true, end)].into_iter().filter_map(|(end, pair)| pair.map(|pair| (end, pair))) {
            let hash = hash_row(table, &row, end)?;
            if leaves.entry((id, table.object_id)).or_default().insert(seq, hash).is_some() {
                return Err(error(37371, "Sequência repetida em versões Ledger."));
            }
        }
        Ok(())
    })
}

fn verify_heap_columns(storage: &StorageManager, table: &TableMeta) -> CasResult<()> {
    let physical = storage.table_columns(&table.storage_key)?;
    if physical.len() != table.columns.len() || physical.iter().zip(&table.columns).any(|(a, b)| a.name != b.name || a.type_name != b.type_name) {
        return Err(invalid(format!("Metadados físicos de '{}.{}' divergem do catálogo.", table.schema, table.name)));
    }
    Ok(())
}

fn verify_indexes(storage: &StorageManager, table: &TableMeta, mut check: impl FnMut() -> CasResult<()>) -> CasResult<()> {
    let actual = storage.list_table_indexes(&table.storage_key);
    let expected: Vec<_> = table.indexes.iter().filter_map(|idx| table.storage_index(idx)).collect();
    if actual.len() != expected.len() || expected.iter().any(|def| !actual.iter().any(|idx| idx.name == def.name && idx.same_definition(def))) {
        return Err(error(37496, format!("Definições de índices Ledger divergem em '{}.{}'.", table.schema, table.name)));
    }
    for index in actual { storage.verify_index(&index.name, &mut check)?; }
    Ok(())
}

struct Verified { last: i64 }

#[allow(clippy::too_many_arguments)]
fn verify_chain(storage: &StorageManager, tx: &TableMeta, blocks: &TableMeta, tables: &BTreeMap<i32, &TableMeta>,
    leaves: &mut Leaves, target: Option<i32>, digests: Vec<Digest>, database: &cassql_catalog::DatabaseMeta,
    events: &mut BTreeMap<i64, BTreeMap<i64, Hash>>, actual_schemas: &BTreeMap<i32, Hash>,
    mut check: impl FnMut() -> CasResult<()>,
) -> CasResult<Verified> {
    let mut transactions = BTreeSet::new();
    let mut headers = Vec::new();
    storage.for_each_row(&blocks.storage_key, |_, raw| {
        check()?;
        let row: Vec<SqlValue> = serde_json::from_slice(raw)?;
        let [SqlValue::I64(id), SqlValue::Bytes(root), SqlValue::I64(size), SqlValue::Bytes(previous)] = row.as_slice() else {
            return Err(invalid("Cabeçalho de bloco Ledger inválido."));
        };
        if *id != headers.len() as i64 || !(1..=BLOCK_SIZE as i64).contains(size) || root.len() != 32 || previous.len() != 32 {
            return Err(invalid("Ordem ou tamanho de bloco Ledger inválido."));
        }
        headers.push(row);
        Ok(())
    })?;
    let mut anchors = BTreeMap::new();
    for digest in digests {
        let matches = |name: &str| digest.database_name.eq_ignore_ascii_case(name);
        if !matches(&database.name) && database.ledger.as_ref().is_none_or(|ledger| !ledger.previous_names.iter().any(|name| matches(name))) {
            return Err(invalid("Digest de outro banco Ledger."));
        }
        if digest.block_id < 0 || digest.block_id >= headers.len() as i64 { return Err(invalid("Bloco do digest Ledger não existe.")); }
        let last = NaiveDateTime::parse_from_str(&digest.last_transaction_commit_time, "%Y-%m-%dT%H:%M:%S%.f").map_err(|_| invalid("Hora de COMMIT do digest inválida."))?;
        NaiveDateTime::parse_from_str(&digest.digest_time, "%Y-%m-%dT%H:%M:%S%.f").map_err(|_| invalid("Hora de geração do digest inválida."))?;
        let value = (parse_hash(&digest.hash)?, last);
        if anchors.insert(digest.block_id, value).is_some_and(|old| old != value) { return Err(invalid("Digests conflitantes para o mesmo bloco.")); }
    }
    let mut block_id = 0i64;
    let mut block_leaves = Vec::new();
    let mut previous: Hash = [0; 32];
    let mut expected_schemas = BTreeMap::new();
    storage.for_each_row(&tx.storage_key, |_, raw| {
        check()?;
        let row: Vec<SqlValue> = serde_json::from_slice(raw)?;
        let [SqlValue::I64(id), SqlValue::I64(block), SqlValue::I32(ordinal), SqlValue::DateTime(time), SqlValue::String(_), SqlValue::Bytes(hashes)] = row.as_slice() else {
            return Err(invalid("Linha de transação Ledger inválida."));
        };
        if *id <= 0 || *block != block_id || *ordinal != block_leaves.len() as i32 || !transactions.insert(*id) || block_leaves.len() >= BLOCK_SIZE {
            return Err(invalid("Ordem, ID ou ordinal de transação Ledger inválido."));
        }
        let mut verified = row.clone();
        verified[5] = SqlValue::Bytes(recompute_tables(*id, hashes, tables, leaves, target, events.remove(id), &mut expected_schemas)?);
        block_leaves.push(hash_transaction(&verified)?);
        if let Some(header) = headers.get(block_id as usize) {
            let [_, SqlValue::Bytes(root), SqlValue::I64(size), SqlValue::Bytes(link)] = header.as_slice() else { unreachable!() };
            if block_leaves.len() == *size as usize {
                if link.as_slice() != previous { return Err(error(37367, "Encadeamento de blocos Ledger divergente.")); }
                if root.as_slice() != merkle_root(std::mem::take(&mut block_leaves)) { return Err(error(37366, "Raiz de transações Ledger divergente.")); }
                let hash = hash_block(header)?;
                if let Some((anchor, last)) = anchors.get(&block_id) {
                    if hash != *anchor || NaiveDateTime::parse_from_str(&iso(*time), "%Y-%m-%dT%H:%M:%S%.f").ok().as_ref() != Some(last) {
                        return Err(invalid(format!("Digest não corresponde ao bloco Ledger {block_id}.")));
                    }
                }
                previous = hash;
                block_id += 1;
            }
        }
        Ok(())
    })?;
    if block_id != headers.len() as i64 || block_leaves.len() >= BLOCK_SIZE || !leaves.is_empty() || !events.is_empty() {
        return Err(invalid("Há blocos, transações ou versões Ledger sem correspondência."));
    }
    if expected_schemas.iter().any(|(table, hash)| actual_schemas.get(table) != Some(hash)) {
        return Err(invalid("Metadados de tabela, histórico ou visão Ledger divergem do esquema confirmado."));
    }
    Ok(Verified { last: block_id - 1 })
}

fn recompute_tables(id: i64, input: &[u8], tables: &BTreeMap<i32, &TableMeta>, leaves: &mut Leaves, target: Option<i32>,
    events: Option<BTreeMap<i64, Hash>>, expected_schemas: &mut BTreeMap<i32, Hash>,
) -> CasResult<Vec<u8>> {
    let [version @ (1 | 2), count, tail @ ..] = input else { return Err(invalid("Versão de table_hashes Ledger desconhecida.")); };
    if *count > 200 { return Err(invalid("Tamanho de table_hashes Ledger inválido.")); }
    let (entries, extra) = tail.split_at_checked(36 * *count as usize).ok_or_else(|| invalid("Tamanho de table_hashes Ledger inválido."))?;
    let mut output = vec![*version, *count];
    let mut previous = 0;
    for entry in entries.as_chunks::<36>().0 {
        let table = i32::from_le_bytes(entry[..4].try_into().unwrap());
        if table <= previous || tables.get(&table).and_then(|meta| meta.ledger.as_ref()).is_none_or(|l| l.kind == LedgerType::History) {
            return Err(error(37372, format!("Identidade de tabela Ledger inválida: {table}.")));
        }
        previous = table;
        output.extend_from_slice(&entry[..4]);
        if target.is_some_and(|target| target != table) {
            output.extend_from_slice(&entry[4..]);
            continue;
        }
        let rows = leaves.remove(&(id, table)).ok_or_else(|| error(37371, format!("Versões Ledger ausentes na transação {id}, tabela {table}.")))?;
        let root = merkle_root(rows.into_values().collect());
        if root != entry[4..] { return Err(error(37371, format!("Hash Ledger divergente na transação {id}, tabela {table}."))); }
        output.extend_from_slice(&root);
    }
    if *version == 1 {
        if !extra.is_empty() { return Err(invalid("Dados excedentes em table_hashes Ledger.")); }
        return Ok(output);
    }
    let Some((root, dimensions)) = extra.split_at_checked(32) else { return Err(invalid("Raiz de eventos Ledger ausente.")); };
    let calculated = merkle_root(events.into_iter().flat_map(BTreeMap::into_values).collect());
    if root != calculated { return Err(invalid("Histórico de esquema Ledger diverge da transação.")); }
    let (count, schemas) = dimensions.split_at_checked(4).ok_or_else(|| invalid("Contagem de esquemas Ledger ausente."))?;
    if schemas.len() % 36 != 0 || schemas.len() / 36 != u32::from_le_bytes(count.try_into().unwrap()) as usize {
        return Err(invalid("Tamanho da lista de esquemas Ledger inválido."));
    }
    let mut previous = 0;
    for entry in schemas.as_chunks::<36>().0 {
        let table = i32::from_le_bytes(entry[..4].try_into().unwrap());
        if table <= previous || !tables.contains_key(&table) { return Err(invalid("Identidade de esquema Ledger inválida.")); }
        previous = table;
        expected_schemas.insert(table, entry[4..].try_into().unwrap());
    }
    output.extend_from_slice(extra);
    Ok(output)
}

fn verify_events(storage: &StorageManager, table_history: &TableMeta, column_history: &TableMeta, tables: &BTreeMap<i32, &TableMeta>,
    order: &CommitOrder, mut check: impl FnMut() -> CasResult<()>,
) -> CasResult<BTreeMap<i64, BTreeMap<i64, Hash>>> {
    let mut table_operations = BTreeMap::new();
    let mut column_operations = BTreeMap::new();
    let mut hashes = BTreeMap::new();
    for (source, table_event) in [(table_history, true), (column_history, false)] {
        storage.for_each_row(&source.storage_key, |_, raw| {
            check()?;
            let row: Vec<SqlValue> = serde_json::from_slice(raw)?;
            let (table, col, operation, schema, name, descriptions, description, txn, seq) = match (table_event, row.as_slice()) {
                (true, [SqlValue::I32(table), SqlValue::String(schema), SqlValue::String(name), SqlValue::String(_), SqlValue::String(_), SqlValue::I8(op), SqlValue::String(desc), SqlValue::I64(tx), SqlValue::I64(seq)]) =>
                    (*table, None, *op, schema.as_str(), name, ["CREATE", "DROP", "RENAME", "RENAME_VIEW"], desc, *tx, *seq),
                (false, [SqlValue::I32(table), SqlValue::I32(col), SqlValue::String(name), SqlValue::I8(op), SqlValue::String(desc), SqlValue::I64(tx), SqlValue::I64(seq)]) =>
                    (*table, Some(*col), *op, "", name, ["CREATE", "ADD", "RENAME", "DROP"], desc, *tx, *seq),
                _ => return Err(invalid("Registro de histórico de esquema Ledger inválido.")),
            };
            let meta = tables.get(&table).filter(|meta| meta.ledger.as_ref().is_some_and(|l| l.kind != LedgerType::History))
                .ok_or_else(|| invalid("Registro de histórico sem tabela Ledger."))?;
            let digest = hash_catalog_row(if table_event { 4 } else { 5 }, &row)?;
            if txn < 1 || seq < 0 || hashes.entry(txn).or_insert_with(BTreeMap::new).insert(seq, digest).is_some()
                || descriptions.get(operation as usize).is_none_or(|d| d != description) {
                return Err(invalid("Sequência ou operação de histórico de esquema Ledger inválida."));
            }
            if let Some(id) = col {
                if id < 1 || id as usize > meta.columns.len() { return Err(invalid("Identidade de coluna Ledger inválida.")); }
                column_operations.entry((table, id)).or_insert_with(BTreeMap::new).insert((order.get(&txn), seq), (operation, name.clone()));
            } else {
                table_operations.entry(table).or_insert_with(BTreeMap::new).insert((order.get(&txn), seq), (operation, schema.to_ascii_lowercase(), name.clone()));
            }
            Ok(())
        })?;
    }
    for table in tables.values().filter(|table| table.ledger.as_ref().is_some_and(|l| l.kind != LedgerType::History)) {
        let Some(events) = table_operations.remove(&table.object_id) else { return Err(invalid("Criação da tabela Ledger ausente.")); };
        let mut identity = None;
        let mut dropped = false;
        for (op, schema, name) in events.into_values() {
            let current = Some((schema, name));
            match op {
                0 if identity.is_none() => identity = current,
                1 if !dropped && identity == current => dropped = true,
                2 if !dropped && identity.is_some() => identity = current,
                3 if !dropped && identity == current => {}
                _ => return Err(invalid("Histórico de renomeação ou exclusão de tabela Ledger inválido.")),
            }
        }
        if dropped != table.ledger.as_ref().unwrap().dropped || identity.as_ref().is_none_or(|(schema, name)| {
            !schema.eq_ignore_ascii_case(&table.schema) || !dropped && name != &table.name
        }) {
            return Err(invalid("Histórico da tabela Ledger diverge do catálogo."));
        }
        for (i, col) in table.columns.iter().enumerate() {
            let Some(events) = column_operations.remove(&(table.object_id, i as i32 + 1)) else { return Err(invalid("Criação da coluna Ledger ausente.")); };
            let mut name = None;
            let mut dropped = false;
            for (op, value) in events.into_values() {
                match op {
                    0 | 1 if name.is_none() => name = Some(value),
                    2 if !dropped && name.is_some() => name = Some(value),
                    3 if !dropped && name.as_ref().is_some_and(|old: &String| old.eq_ignore_ascii_case(&value)) => dropped = true,
                    _ => return Err(invalid("Histórico de coluna Ledger inválido.")),
                }
            }
            if dropped != table.ledger_column_dropped(&col.name) || !dropped && name.as_ref() != Some(&col.name) {
                return Err(invalid("Histórico da coluna Ledger diverge do catálogo."));
            }
        }
    }
    Ok(hashes)
}
