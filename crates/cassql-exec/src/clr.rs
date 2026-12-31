//! Assemblies SQL CLR: catálogo, confiança de servidor e execução isolada.
use super::*;
use cassql_auth::Permission;
use cassql_catalog::{AssemblyMeta, AssemblyPermissionSet, ClrAggregateMeta, ClrUserTypeMeta, DatabaseMeta, ExternalName};
use cassql_core::{config::ClrConfig, DatabaseId};
use cassql_platform::clr_host::{ClrCallbacks, ClrColumn, ClrCommand, ClrCommandResult, ClrCommandType, ClrDbType, ClrDirection,
    ClrEvent, ClrHost, ClrInspection, ClrMethod, ClrModule, ClrResultSet, ClrTriggerAction, ClrType, ClrUdt, ClrUdtCall, ClrUdtOp, CLR_BLOCK};
use cassql_sql_parser::{AssemblyPermissionSet as AstPermissionSet, ClrStmt};
use std::io::Read;
use std::sync::atomic::AtomicBool;
use std::sync::OnceLock;

const IMAGE_TABLE: &str = "cassql_clr_images";
const MAX_IMAGE: usize = 20 * 1024 * 1024;
const IMAGE_CHUNK: usize = 64 * 1024;
const IMAGE_CACHE_BYTES: usize = 128 * 1024 * 1024;
const IMAGE_CACHE_ENTRIES: usize = 64;
const IMAGE_BUNDLE_BYTES: usize = 64 * 1024 * 1024;

#[derive(Default)]
struct ImageCache {
    epoch: u64,
    generations: HashMap<i32, u64>,
    bundles: VecDeque<(ImageKey, Arc<VerifiedImages>)>,
    bytes: usize,
}

#[derive(PartialEq, Eq)]
struct ImageKey {
    db: i32,
    root: i32,
    generation: (u64, u64),
    table_version: u64,
}

struct VerifiedImages {
    blobs: Vec<Vec<u8>>,
    trust: Vec<(String, Vec<u8>)>,
    bytes: usize,
    udt_members: Mutex<HashMap<(String, ClrUdtOp, String), cassql_platform::clr_host::ClrUdtMember>>,
}

impl ImageCache {
    fn generation(&self, db: i32) -> (u64, u64) {
        (self.epoch, self.generations.get(&db).copied().unwrap_or(0))
    }

    fn get(&mut self, key: &ImageKey) -> Option<Arc<VerifiedImages>> {
        let index = self.bundles.iter().position(|(entry, _)| entry == key)?;
        let entry = self.bundles.remove(index)?;
        let verified = Arc::clone(&entry.1);
        self.bundles.push_back(entry);
        Some(verified)
    }

    fn insert(&mut self, key: ImageKey, value: Arc<VerifiedImages>) -> CasResult<Arc<VerifiedImages>> {
        if key.generation != self.generation(key.db) { return Err(invalidated()); }
        if let Some(current) = self.get(&key) { return Ok(current); }
        if value.bytes > IMAGE_CACHE_BYTES { return Ok(value); }
        while self.bytes + value.bytes > IMAGE_CACHE_BYTES || self.bundles.len() >= IMAGE_CACHE_ENTRIES {
            let Some((_, old)) = self.bundles.pop_front() else { break; };
            self.bytes -= old.bytes;
        }
        self.bytes += value.bytes;
        self.bundles.push_back((key, Arc::clone(&value)));
        Ok(value)
    }
}

pub(super) struct ClrRuntime {
    config: Option<ClrConfig>,
    logs: PathBuf,
    host: OnceLock<CasResult<ClrHost>>,
    stopped: AtomicBool,
    images: Mutex<ImageCache>,
}

impl ClrRuntime {
    pub(super) fn new(logs: PathBuf) -> Self { Self::configured(None, logs) }

    pub(super) fn configured(config: Option<ClrConfig>, logs: PathBuf) -> Self {
        Self { config, logs, host: OnceLock::new(), stopped: AtomicBool::new(false), images: Mutex::default() }
    }

    fn host(&self, data: &std::path::Path) -> CasResult<&ClrHost> {
        if self.stopped.load(Ordering::Acquire) { return Err(sql(6522, "O CLR foi encerrado.")); }
        let host = self.host.get_or_init(|| ClrHost::new(self.config.clone(), data, &self.logs))
            .as_ref().map_err(|error| sql(6522, error.to_string()))?;
        if self.stopped.load(Ordering::Acquire) {
            host.shutdown();
            return Err(sql(6522, "O CLR foi encerrado."));
        }
        Ok(host)
    }

    pub(super) fn shutdown(&self) {
        self.stopped.store(true, Ordering::Release);
        if let Some(Ok(host)) = self.host.get() { host.shutdown(); }
    }
}

fn sql(number: i32, message: impl Into<String>) -> CasError {
    CasError::Sql { number, message: message.into() }
}

#[path = "clr_raft.rs"]
pub mod raft;

pub(super) fn udt_value_unavailable() -> CasError {
    sql(40517, "Valores de tipos definidos em C# não são suportados nesta operação.")
}

pub(super) fn find_udt(engine: &Engine, db: &str, name: &ObjectName) -> Option<cassql_types::ClrUdtType> {
    if cassql_core::det::is_local_query() && name.parts.len() == 1 && name.name().eq_ignore_ascii_case("sysname") { return None; }
    engine.catalog.lock().unwrap().find_user_type(name.database().unwrap_or(db), name.schema(), name.name())?.clr_type()
}

pub(super) fn find_named_udt(engine: &Engine, db: &str, name: &str) -> Option<cassql_types::ClrUdtType> {
    if SqlType::from_name(name.split('(').next().unwrap_or(name)).is_some() { return None; }
    let plain = name.replace(['[', ']'], "");
    let parts = plain.split('.').map(str::to_owned).collect();
    find_udt(engine, db, &ObjectName::from_parts(parts))
}

pub(super) fn check_named_assignment(engine: &Engine, db: &str, source: &cassql_types::ClrUdtType, target: &str) -> CasResult<()> {
    if SqlType::from_name(target.split('(').next().unwrap_or(target)).is_some() {
        return crate::eval::check_clr_assignment(source, target, None, false);
    }
    let plain = target.replace(['[', ']'], "");
    let (schema, name) = plain.rsplit_once('.').map_or((None, plain.as_str()), |(s, n)| (Some(s), n));
    let cat = engine.catalog.lock().unwrap();
    let dest = cat.find_user_type(db, schema, name).filter(|ty| !ty.is_table_type);
    let udt = dest.and_then(cassql_catalog::UserTypeMeta::clr_type);
    let name = dest.filter(|_| udt.is_none()).map_or(target, |ty| ty.base_type.as_str());
    crate::eval::check_clr_assignment(source, name, udt.as_ref(), false)
}

pub(super) fn authorize_type(engine: &Engine, session: &SessionState, ty: &cassql_types::ClrUdtType) -> CasResult<()> {
    authorize_type_in(engine, session, &engine.catalog.lock().unwrap(), ty)
}

/// Para quem já segura o catálogo.
pub(super) fn authorize_type_in(engine: &Engine, session: &SessionState, cat: &CatalogManager, ty: &cassql_types::ClrUdtType) -> CasResult<()> {
    udt_local_only()?;
    authorize_type_name(engine, session, cat, (&ty.database, &ty.schema, &ty.name))
}

/// A mesma regra para qualquer tipo do usuário, também o de tabela.
pub(super) fn authorize_type_name(engine: &Engine, session: &SessionState, cat: &CatalogManager, (db, schema, name): (&str, &str, &str)) -> CasResult<()> {
    if session.auth_disabled { return Ok(()); }
    let name = format!("{schema}.{name}");
    let owner = sec::permission_owner_id(cat, db, PermClass::Type, &name);
    engine.auth.authorize_owned(&sec::caller(engine, session), db, PermClass::Type, &name, Permission::Execute, Some(owner))
}

pub(super) fn coerce_udt(engine: &Engine, session: &SessionState, ty: &cassql_types::ClrUdtType, value: SqlValue) -> CasResult<SqlValue> {
    let (op, argument) = match &value {
        SqlValue::Null => { authorize_type(engine, session, ty)?; return Ok(value); }
        SqlValue::String(_) => (ClrUdtOp::Parse, ClrType::Text),
        SqlValue::Bytes(_) => (ClrUdtOp::Validate, ClrType::Binary),
        _ => return Err(sql(206, format!("Tipo de valor incompatível com '{}.{}'.", ty.schema, ty.name))),
    };
    udt_value(engine, session, ty, ClrUdtCall { op, member: "", arguments: &[argument], result: ClrType::Binary, udt_result: true }, value)
}

pub(super) fn coerce_udt_rows(engine: &Engine, session: &SessionState, ty: &cassql_types::ClrUdtType, values: &mut [SqlValue]) -> CasResult<()> {
    authorize_type(engine, session, ty)?;
    let mut start = 0;
    while start < values.len() {
        let (op, argument) = match values[start] {
            SqlValue::Null => { start += 1; continue; }
            SqlValue::String(_) => (ClrUdtOp::Parse, ClrType::Text),
            SqlValue::Bytes(_) => (ClrUdtOp::Validate, ClrType::Binary),
            _ => return Err(sql(206, format!("Tipo de valor incompatível com '{}.{}'.", ty.schema, ty.name))),
        };
        let same = |value: &SqlValue| value.is_null() || matches!((argument, value),
            (ClrType::Text, SqlValue::String(_)) | (ClrType::Binary, SqlValue::Bytes(_)));
        let mut rows = Vec::new();
        for value in values[start..].iter_mut().take(CLR_BLOCK).take_while(|value| same(value)) {
            rows.push(vec![std::mem::replace(value, SqlValue::Null)]);
        }
        let converted = udt_rows(engine, session, ty, ClrUdtCall { op, member: "", arguments: &[argument],
            result: ClrType::Binary, udt_result: true }, &rows)?;
        for value in converted { values[start] = value; start += 1; }
    }
    Ok(())
}

pub(super) fn udt_value(engine: &Engine, session: &SessionState, ty: &cassql_types::ClrUdtType, call: ClrUdtCall<'_>, value: SqlValue) -> CasResult<SqlValue> {
    let mut results = udt_rows(engine, session, ty, call, &[vec![value]])?;
    results.pop().ok_or_else(|| sql(6522, "O CLR não devolveu o valor esperado."))
}

pub(super) fn udt_rows(engine: &Engine, session: &SessionState, ty: &cassql_types::ClrUdtType, call: ClrUdtCall<'_>, rows: &[Vec<SqlValue>]) -> CasResult<Vec<SqlValue>> {
    let (meta, external) = udt_binding(engine, session, ty)?;
    let loaded = load(engine, session, &ty.database, &external)?;
    let refs = loaded.references();
    let info = ClrUdt { maximum: meta.maximum, fixed_length: meta.fixed_length, byte_ordered: meta.byte_ordered, native: meta.native,
        assembly_qualified_name: meta.assembly_qualified_name };
    engine.clr.host(&engine.data_dir)?.udt_batch(&loaded.module(&refs), &info, call, rows, &|| loaded.check(engine, session.session_id))
}

pub(super) fn udt_member(engine: &Engine, session: &SessionState, ty: &cassql_types::ClrUdtType, op: ClrUdtOp, name: &str)
    -> CasResult<cassql_platform::clr_host::ClrUdtMember> {
    let (_, external) = udt_binding(engine, session, ty)?;
    let loaded = load(engine, session, &ty.database, &external)?;
    let key = (external.class.clone(), op, name.to_owned());
    if let Some(member) = loaded.images.udt_members.lock().unwrap().get(&key).cloned() { return Ok(member); }
    let refs = loaded.references();
    let member = engine.clr.host(&engine.data_dir)?.udt_member(&loaded.module(&refs), op, name, &|| loaded.check(engine, session.session_id))?;
    let mut cache = loaded.images.udt_members.lock().unwrap();
    if cache.len() < 1024 { cache.insert(key, member.clone()); }
    Ok(member)
}

fn udt_binding(engine: &Engine, session: &SessionState, ty: &cassql_types::ClrUdtType) -> CasResult<(ClrUserTypeMeta, ExternalName)> {
    authorize_type(engine, session, ty)?;
    enabled(engine)?;
    let (meta, name) = {
        let cat = engine.catalog.lock().unwrap();
        let meta = cat.get_user_type_in_db(&ty.database, &ty.schema, &ty.name).filter(|ut| ut.clr_type().as_ref() == Some(ty))
            .and_then(|ut| ut.clr.clone()).ok_or_else(|| sql(15151, "Tipo CLR não encontrado ou alterado."))?;
        let name = cat.get_database(&ty.database).and_then(|database| database.assemblies.iter().find(|assembly| assembly.id == meta.assembly_id))
            .map(|assembly| assembly.name.clone()).ok_or_else(|| sql(15151, "Assembly do tipo CLR ausente."))?;
        (meta, name)
    };
    let external = ExternalName { assembly: name, class: meta.class.clone(), method: String::new(), data_access_read: None };
    Ok((meta, external))
}

pub(super) fn member_sql_type(ty: ClrType) -> SqlType {
    match ty {
        ClrType::Bit => SqlType::Bit, ClrType::TinyInt => SqlType::TinyInt, ClrType::SmallInt => SqlType::SmallInt,
        ClrType::Int => SqlType::Int, ClrType::BigInt => SqlType::BigInt, ClrType::Real => SqlType::Real,
        ClrType::Float => SqlType::Float { n: 53 }, ClrType::Decimal => SqlType::Decimal { precision: 38, scale: 18 },
        ClrType::Text => SqlType::NVarChar { max: None }, ClrType::Binary => SqlType::VarBinary { max: None },
        ClrType::Date => SqlType::Date, ClrType::Time => SqlType::Time { scale: 7 }, ClrType::DateTime2 => SqlType::DateTime2 { scale: 7 },
        ClrType::DateTimeOffset => SqlType::DateTimeOffset { scale: 7 }, ClrType::Guid => SqlType::UniqueIdentifier,
        ClrType::Money => SqlType::Money, ClrType::Xml => SqlType::Xml, ClrType::DateTime => SqlType::DateTime,
    }
}

/// Tipo de coluna em C# não existe no cluster, nem no formato V2.
pub(super) fn udt_local_only() -> CasResult<()> {
    if cassql_core::det::is_active() { return Err(sql(40510, "Tipos definidos em C# não são suportados no cluster Raft.")); }
    Ok(())
}

pub(super) fn local_only() -> CasResult<()> {
    if cassql_core::det::is_active() && !cassql_core::det::is_raft_sql_v2() { return Err(sql(40510, "CLR exige SQL Raft V2.")); }
    Ok(())
}

pub(super) fn clear(engine: &Engine) {
    {
        let mut cache = engine.clr.images.lock().unwrap();
        cache.epoch = cache.epoch.wrapping_add(1);
        cache.generations.clear();
        cache.bundles.clear();
        cache.bytes = 0;
    }
    if let Some(Ok(host)) = engine.clr.host.get().filter(|_| !cassql_core::det::is_active()) { host.clear(); }
}

pub(super) fn invalidate(engine: &Engine, id: i32) {
    {
        let mut cache = engine.clr.images.lock().unwrap();
        let generation = cache.generations.entry(id).or_default();
        *generation = generation.wrapping_add(1);
        cache.bundles.retain(|(key, _)| key.db != id);
        cache.bytes = cache.bundles.iter().map(|(_, image)| image.bytes).sum();
    }
    if let Some(Ok(host)) = engine.clr.host.get().filter(|_| !cassql_core::det::is_active()) { host.invalidate(DatabaseId(id as u32)); }
}

pub(super) fn invalidate_database(engine: &Engine, db: &str) {
    if engine.clr.host.get().is_none() { return; }
    let id = engine.catalog.lock().unwrap().get_database(db).map(|db| db.database_id);
    if let Some(id) = id { invalidate(engine, id); }
}

fn generation(engine: &Engine, id: i32) -> (u64, u64) {
    engine.clr.images.lock().unwrap().generation(id)
}

struct FeatureRead<'a> {
    engine: &'a Engine,
    tid: TxnId,
    resource: LockResource,
    _own: ObjectLocks<'a>,
}

impl Drop for FeatureRead<'_> {
    fn drop(&mut self) {
        let locks = self.engine.txn.lock().unwrap().lock_manager().clone();
        locks.release(self.tid, &self.resource);
    }
}

fn read_features<'a>(engine: &'a Engine, session: &SessionState, db: &str) -> CasResult<FeatureRead<'a>> {
    let own = if session.current_txn.is_none() { Some(begin_session_txn(engine, session, false)?) } else { None };
    let guard = ObjectLocks { engine, own };
    let tid = session.current_txn.or(own).ok_or_else(|| sql(6522, "Sessão CLR sem transação de leitura."))?;
    let resource = feature_resource(db);
    // Uma expressão de tabela pode já deter travas de dados que o DDL também requer.
    // Não espere pelo DDL nesse caso: a instrução pode ser repetida após 1222.
    if session.current_txn.is_some() {
        ensure_not_interrupted(engine, session)?;
        let manager = engine.txn.lock().unwrap().lock_manager().clone();
        manager.acquire(tid, resource.clone(), LockMode::Shared, 0)?;
    } else {
        lock_wait(engine, session, tid, resource.clone(), LockMode::Shared)?;
    }
    Ok(FeatureRead { engine, tid, resource, _own: guard })
}

pub(super) const FEATURE_LOCK: &str = "database_features::";

pub(super) fn feature_resource(db: &str) -> LockResource {
    LockResource::Object(format!("{db}.{FEATURE_LOCK}.").to_lowercase())
}

fn assembly<'a>(database: &'a DatabaseMeta, name: &str) -> Option<&'a AssemblyMeta> {
    database.assemblies.iter().find(|entry| entry.name.eq_ignore_ascii_case(name))
}

pub(super) fn hash_image(bytes: &[u8]) -> Vec<u8> {
    cassql_funcs::system_funcs::sha2_512(bytes).to_vec()
}

pub(super) fn ddl_database<'a>(current: &'a str, stmt: &'a ClrStmt) -> &'a str {
    match stmt {
        ClrStmt::CreateAggregate { name, .. } | ClrStmt::DropAggregate { name, .. } | ClrStmt::CreateExternalType { name, .. } => name.database().unwrap_or(current),
        _ => current,
    }
}

pub(super) fn assembly_lock(db: &str, name: &str) -> (String, String, String) {
    (db.to_owned(), "assembly::".into(), name.to_ascii_lowercase())
}

pub(super) fn ddl_names(db: &str, stmt: &ClrStmt) -> Vec<(String, String, String)> {
    match stmt {
        ClrStmt::CreateAssembly { name, .. } | ClrStmt::AlterAssembly { name, .. } => vec![assembly_lock(db, name)],
        ClrStmt::DropAssembly { names, .. } => names.iter().map(|name| assembly_lock(db, name)).collect(),
        ClrStmt::CreateAggregate { name, .. } | ClrStmt::DropAggregate { name, .. } => ddl_target(db, name).into_iter().collect(),
        ClrStmt::CreateExternalType { name, assembly, .. } => ddl_target(db, name).into_iter().chain([assembly_lock(db, assembly)]).collect(),
    }
}

pub(super) fn authorize_ddl(engine: &Engine, session: &SessionState, stmt: &ClrStmt) -> CasResult<()> {
    local_only()?;
    if matches!(stmt, ClrStmt::CreateExternalType { .. }) { udt_local_only()?; }
    let caller = sec::caller(engine, session);
    if session.auth_disabled || engine.auth.is_sysadmin_caller(&caller) { return Ok(()); }
    let db = ddl_database(&session.current_db, stmt);
    match stmt {
        ClrStmt::CreateExternalType { name, assembly, .. } => {
            engine.auth.authorize_database(&caller, db, Permission::CreateType)?;
            engine.auth.authorize_schema_alter(&caller, db, name.schema().unwrap_or("dbo"))?;
            authorize_assembly(engine, &caller, db, assembly, Permission::References)
        }
        ClrStmt::CreateAssembly { permission_set, .. } => {
            authorize_permission_set(engine, &caller, *permission_set)?;
            engine.auth.authorize_database(&caller, db, Permission::CreateAssembly)
        }
        ClrStmt::AlterAssembly { name, permission_set, .. } => {
            authorize_permission_set(engine, &caller, *permission_set)?;
            authorize_assembly(engine, &caller, db, name, Permission::Alter)
        }
        ClrStmt::DropAssembly { names, .. } => names.iter().try_for_each(|name|
            authorize_assembly(engine, &caller, db, name, Permission::Control)),
        ClrStmt::CreateAggregate { name, .. } => {
            engine.auth.authorize_database(&caller, db, Permission::CreateAggregate)?;
            engine.auth.authorize_schema_alter(&caller, db, name.schema().unwrap_or("dbo"))
        }
        ClrStmt::DropAggregate { name, .. } => {
            let schema = name.schema().unwrap_or("dbo");
            engine.auth.authorize_schema_alter(&caller, db, schema).or_else(|_| {
                engine.auth.authorize_object(&caller, db, schema, name.name(), Permission::Control, &[])
            })
        }
    }
}

fn authorize_permission_set(engine: &Engine, caller: &cassql_auth::Caller, set: Option<AstPermissionSet>) -> CasResult<()> {
    if set == Some(AstPermissionSet::Unsafe) {
        return Err(sql(15247, "Somente sysadmin pode especificar UNSAFE para um assembly CLR."));
    }
    if set == Some(AstPermissionSet::ExternalAccess) && !engine.auth.has_server_permission(caller, Permission::ExternalAccessAssembly) {
        return Err(sql(15247, "PERMISSION_SET = EXTERNAL_ACCESS exige EXTERNAL ACCESS ASSEMBLY."));
    }
    Ok(())
}

fn owns_assembly(engine: &Engine, caller: &cassql_auth::Caller, db: &str, entry: &AssemblyMeta) -> bool {
    engine.auth.current_db_user(caller, db).and_then(|user| engine.auth.db_principal_id(db, &user)) == Some(entry.principal_id)
}

fn authorize_assembly(engine: &Engine, caller: &cassql_auth::Caller, db: &str, name: &str, permission: Permission) -> CasResult<()> {
    let owns = engine.catalog.lock().unwrap().get_database(db).and_then(|database| assembly(database, name))
        .is_some_and(|entry| owns_assembly(engine, caller, db, entry));
    if owns { Ok(()) } else { engine.auth.authorize_securable(caller, db, PermClass::Assembly, name, permission) }
}

struct Image {
    bytes: Vec<u8>,
    inspected: ClrInspection,
}

fn read_image(path: &std::path::Path) -> CasResult<Vec<u8>> {
    let fail = |_| sql(6501, "Não foi possível abrir o arquivo do assembly CLR.");
    if !std::fs::metadata(path).map_err(fail)?.is_file() { return Err(sql(6501, "A origem do assembly CLR não é um arquivo comum.")); }
    let file = std::fs::File::open(path).map_err(fail)?;
    if !file.metadata().map_err(fail)?.is_file() { return Err(sql(6501, "A origem do assembly CLR não é um arquivo comum.")); }
    let mut bytes = Vec::new();
    file.take((MAX_IMAGE + 1) as u64).read_to_end(&mut bytes).map_err(fail)?;
    Ok(bytes)
}

fn inspect(engine: &Engine, session: &SessionState, bytes: Vec<u8>) -> CasResult<Image> {
    if !(1..=MAX_IMAGE).contains(&bytes.len()) { return Err(sql(6501, "Assembly CLR vazio ou acima de 20 MiB.")); }
    let inspected = if cassql_core::det::is_active() { raft::inspection(&bytes)? }
        else { engine.clr.host(&engine.data_dir)?.inspect(&bytes, &|| ensure_not_interrupted(engine, session))? };
    if inspected.assembly.framework || inspected.assembly.name.eq_ignore_ascii_case("cassql-clr") {
        return Err(sql(6501, "O nome do assembly CLR é reservado."));
    }
    Ok(Image { bytes, inspected })
}

fn inspect_sources(engine: &Engine, session: &mut SessionState, db: &str, sources: &[Expr]) -> CasResult<Vec<Image>> {
    let existing = engine.catalog.lock().unwrap().get_database(db).map(|d| d.assemblies.clone()).unwrap_or_default();
    let mut images = Vec::new();
    let mut dir = None;
    for source in sources {
        let value = eval_expr(engine, session, source, &RowContext::empty(), &Default::default(), None)?;
        let bytes = match value {
            SqlValue::Bytes(bytes) => bytes,
            SqlValue::String(path) => {
                if engine.auth.has_exec_context(session.session_id) {
                    return Err(sql(15247, "FROM arquivo não é permitido sob EXECUTE AS."));
                }
                sec::require_sysadmin(engine, session, "ASSEMBLY FROM arquivo")?;
                let path = PathBuf::from(path);
                let bytes = read_image(&path)?;
                if images.is_empty() { dir = path.parent().map(std::path::Path::to_path_buf); }
                bytes
            }
            _ => return Err(sql(6501, "A origem do assembly CLR deve ser um arquivo ou varbinary.")),
        };
        images.push(inspect(engine, session, bytes)?);
    }
    let mut i = 0;
    while i < images.len() {
        let missing: Vec<_> = images[i].inspected.references.iter().filter(|reference| !reference.framework
            && !images.iter().any(|image| image.inspected.assembly.name.eq_ignore_ascii_case(&reference.name))
            && !existing.iter().any(|entry| simple_name(entry).eq_ignore_ascii_case(&reference.name)))
            .map(|reference| reference.name.clone()).collect();
        for name in missing {
            let Some(dir) = &dir else { return Err(missing_reference(&name)); };
            if name.is_empty() || name.contains(['/', '\\', ':']) || matches!(name.as_str(), "." | "..") {
                return Err(missing_reference(&name));
            }
            if images.len() >= 256 { return Err(sql(10300, "Limite de dependências CLR excedido.")); }
            let image = inspect(engine, session, read_image(&dir.join(format!("{name}.dll"))).map_err(|_| missing_reference(&name))?)?;
            if !image.inspected.assembly.name.eq_ignore_ascii_case(&name) { return Err(missing_reference(&name)); }
            images.push(image);
        }
        i += 1;
    }
    Ok(images)
}

fn missing_reference(name: &str) -> CasError { sql(10300, format!("Dependência CLR ausente: '{name}'.")) }
fn missing_assembly(name: &str) -> CasError { sql(15151, format!("Assembly '{name}' não encontrado ou sem permissão.")) }

pub(super) fn simple_name(entry: &AssemblyMeta) -> &str {
    entry.clr_name.split_once(',').map_or(&entry.clr_name, |(name, _)| name)
}

fn permission_set(value: AstPermissionSet) -> AssemblyPermissionSet {
    match value {
        AstPermissionSet::Safe => AssemblyPermissionSet::Safe,
        AstPermissionSet::ExternalAccess => AssemblyPermissionSet::ExternalAccess,
        AstPermissionSet::Unsafe => AssemblyPermissionSet::Unsafe,
    }
}

fn build_meta(id: i32, name: String, owner: String, principal_id: i32, permissions: AssemblyPermissionSet, image: &Image) -> AssemblyMeta {
    let identity = &image.inspected.assembly;
    let [a, b, c, d] = identity.version;
    let version = format!("{a}.{b}.{c}.{d}");
    let culture = if identity.culture.is_empty() { "neutral" } else { &identity.culture };
    let token = &identity.public_key_token;
    let token = if token.is_empty() { "null".into() } else { hex(token) };
    let architecture = &image.inspected.architecture;
    let now = cassql_core::det::now_utc().timestamp_millis();
    AssemblyMeta {
        id, name, owner, principal_id, permission_set: permissions, visible: true, version: version.clone(),
        clr_name: format!("{}, version={version}, culture={culture}, publickeytoken={token}, processorarchitecture={architecture}", identity.name),
        public_key: identity.public_key_or_token.clone(), sha2_512: hash_image(&image.bytes),
        module_version_id: Some(image.inspected.module_version_id), architecture: Some(architecture.clone()),
        references: image.inspected.references.iter().filter(|reference| !reference.framework).map(|reference| reference.name.clone()).collect(),
        created_at_ms: now, modified_at_ms: now,
    }
}

fn hex(bytes: &[u8]) -> String { bytes.iter().map(|byte| format!("{byte:02x}")).collect() }

fn change_features<T>(engine: &Engine, tid: TxnId, db: &str, change: impl FnOnce(&mut DatabaseMeta) -> CasResult<T>) -> CasResult<T> {
    engine.with_new_format(|cat| {
        let snapshot = cat.ddl_capture_database_features(db, cassql_catalog::DatabaseFeatureScope::Clr)?;
        with_catalog_undo(engine, Some(tid), cat, |_| vec![snapshot], |cat| {
            let mut result = None;
            cat.update_database_features(db, |database| { result = Some(change(database)?); Ok(()) })?;
            result.ok_or_else(|| CasError::Storage("Alteração CLR não aplicada no catálogo.".into()))
        })
    })
}

fn image_storage(engine: &Engine, db: &str, tid: TxnId) -> CasResult<String> {
    engine.with_new_format(|cat| {
        if let Some(table) = cat.get_internal_table(db, IMAGE_TABLE) { return Ok(table.storage_key.clone()); }
        let snapshot = cat.ddl_capture(db, "sys", IMAGE_TABLE);
        let column = |name: &str, type_name: &str| ColumnMeta {
            name: name.into(), type_name: type_name.into(), nullable: false, ..ColumnMeta::default()
        };
        let table = cat.create_internal_table(db, IMAGE_TABLE,
            vec![column("assembly_id", "int"), column("chunk", "int"), column("image", "varbinary(max)")], |key| {
                lock_new_table(engine, tid, key)?;
                let mut wal = engine.wal.lock().unwrap();
                wal.append(tid.0, WalRecordType::CreateTable { table: encode_wal_ddl_payload(key.into(), Vec::new(), Vec::new()) })?;
                wal.flush()?;
                drop(wal);
                engine.txn.lock().unwrap().record_undo(tid, UndoEntry::Ddl { snaps: vec![snapshot], rows: Vec::new() })
            })?;
        log_new_table(engine, tid, cat, &table)?;
        Ok(table.storage_key)
    })
}

fn write_image(engine: &Engine, tid: TxnId, key: &str, id: i32, image: &[u8]) -> CasResult<()> {
    for (i, chunk) in image.chunks(IMAGE_CHUNK).enumerate() {
        insert_indexed_row(engine, tid, key, &mut vec![SqlValue::I32(id), SqlValue::I32(i as i32), SqlValue::Bytes(chunk.to_vec())])?;
    }
    Ok(())
}

fn remove_image(engine: &Engine, tid: TxnId, key: &str, id: i32) -> CasResult<()> {
    let rows = engine.catalog.lock().unwrap().storage_ref().scan_rows_with_ids(key)?;
    for (rid, bytes) in rows {
        let row: Vec<SqlValue> = serde_json::from_slice(&bytes)?;
        if row.first() == Some(&SqlValue::I32(id)) { delete_indexed_row(engine, tid, key, rid, bytes, &row)?; }
    }
    Ok(())
}

fn verify_references(database: &DatabaseMeta) -> CasResult<()> {
    for entry in &database.assemblies {
        for reference in &entry.references {
            if !database.assemblies.iter().any(|entry| simple_name(entry).eq_ignore_ascii_case(reference)) {
                return Err(missing_reference(reference));
            }
        }
    }
    Ok(())
}

fn verify_reference_owner(name: &str, principal: i32, dependency: &AssemblyMeta) -> CasResult<()> {
    if dependency.principal_id != principal {
        return Err(sql(6218, format!("O assembly '{name}' e sua dependência '{}' devem ter o mesmo proprietário.", dependency.name)));
    }
    Ok(())
}

fn verify_identity_references(images: &[Image], existing: &[AssemblyMeta], principal: i32) -> CasResult<()> {
    for image in images {
        for reference in image.inspected.references.iter().filter(|reference| !reference.framework) {
            let [a, b, c, d] = reference.version;
            let version = format!("{a}.{b}.{c}.{d}");
            let token = if reference.public_key_token.is_empty() { "null".into() } else { hex(&reference.public_key_token) };
            let culture = if reference.culture.is_empty() { "neutral" } else { &reference.culture };
            let key = format!(", culture={culture}, publickeytoken={token}").to_ascii_lowercase();
            if let Some(candidate) = images.iter().find(|candidate| candidate.inspected.assembly.name.eq_ignore_ascii_case(&reference.name)) {
                let identity = &candidate.inspected.assembly;
                if identity.version != reference.version || identity.public_key_token != reference.public_key_token
                    || !identity.culture.eq_ignore_ascii_case(&reference.culture) {
                    return Err(missing_reference(&reference.name));
                }
            } else {
                let dependency = existing.iter().find(|entry| simple_name(entry).eq_ignore_ascii_case(&reference.name)
                    && entry.version == version && entry.clr_name.to_ascii_lowercase().contains(&key))
                    .ok_or_else(|| missing_reference(&reference.name))?;
                verify_reference_owner(&image.inspected.assembly.name, principal, dependency)?;
            }
        }
    }
    Ok(())
}

fn assembly_owner(engine: &Engine, session: &SessionState, db: &str, authorization: Option<&str>) -> CasResult<(String, i32)> {
    let caller = sec::caller(engine, session);
    let current = engine.auth.current_db_user(&caller, db).unwrap_or_else(|| "dbo".into());
    if let Some(owner) = authorization.filter(|owner| !owner.eq_ignore_ascii_case(&current)) {
        if !session.auth_disabled && !engine.auth.is_sysadmin_caller(&caller) && !engine.auth.is_dbo(&caller, db)
            && !engine.auth.can_impersonate(&caller, db, owner) {
            return Err(sql(15151, "Sem permissão para indicar o proprietário do assembly."));
        }
    }
    let owner = authorization.unwrap_or(&current);
    let principal = engine.auth.db_principal_id(db, owner).ok_or_else(|| sql(15151, "Proprietário do assembly não encontrado."))?;
    Ok((owner.to_owned(), principal))
}

pub(super) fn exec_ddl(engine: &Engine, session: &mut SessionState, stmt: &ClrStmt, out: &mut ExecResult) -> CasResult<()> {
    local_only()?;
    let db = ddl_database(&session.current_db, stmt).to_owned();
    let images = match stmt {
        ClrStmt::CreateAssembly { sources, .. } => inspect_sources(engine, session, &db, sources)?,
        ClrStmt::AlterAssembly { source: Some(source), .. } => inspect_sources(engine, session, &db, std::slice::from_ref(source))?,
        _ => Vec::new(),
    };
    let mut names = ddl_names(&db, stmt);
    names.push((db.clone(), FEATURE_LOCK.into(), String::new()));
    names.extend(images.iter().map(|image| assembly_lock(&db, &image.inspected.assembly.name)));
    if let ClrStmt::CreateAggregate { assembly, .. } = stmt { names.push(assembly_lock(&db, assembly)); }
    with_dml_txn(engine, session, |tid, session| {
        let _locks = lock_objects(engine, session, &names, |_| Vec::new())?;
        authorize_ddl(engine, session, stmt)?;
        check_writable(engine, session, &db)?;
        let database = engine.catalog.lock().unwrap().get_database(&db).cloned()
            .ok_or_else(|| CasError::NotFound(db.clone()))?;
        match stmt {
            ClrStmt::CreateExternalType { name, assembly: assembly_name, class } => {
                let entry = assembly(&database, assembly_name).ok_or_else(|| missing_assembly(assembly_name))?;
                create_external_type(engine, session, tid, &db, name, entry, class)?;
            }
            ClrStmt::CreateAssembly { name, authorization, permission_set: permissions, .. } => {
                let (owner, principal) = {
                    let _cat = engine.catalog.lock().unwrap();
                    assembly_owner(engine, session, &db, authorization.as_deref())?
                };
                verify_identity_references(&images, &database.assemblies, principal)?;
                let names: Vec<_> = std::iter::once(name.as_str()).chain(images.iter().skip(1).map(|image| image.inspected.assembly.name.as_str())).collect();
                let entries = create_images(engine, tid, &db, &database, &images, &names, &owner, principal,
                    permissions.map(permission_set).unwrap_or(AssemblyPermissionSet::Safe), true)?;
                change_features(engine, tid, &db, |database| { database.assemblies.extend(entries); verify_references(database) })?;
            }
            ClrStmt::AlterAssembly { name, permission_set: permissions, visibility, .. } => {
                let previous = assembly(&database, name).ok_or_else(|| missing_assembly(name))?;
                if previous.permission_set == AssemblyPermissionSet::Unsafe {
                    sec::require_sysadmin(engine, session, "ALTER ASSEMBLY de assembly UNSAFE")?;
                }
                let mut next = previous.clone();
                if let Some(image) = images.first() {
                    if udt_depends_on(engine, &db, &database, previous.id)
                        && image.bytes.as_slice() != read_images(&engine.catalog.lock().unwrap(), &db, &[previous.id], MAX_IMAGE)?[0].as_slice() {
                        return Err(sql(6590, "ALTER ASSEMBLY não pode substituir a imagem enquanto houver um tipo CLR vinculado."));
                    }
                    verify_identity_references(&images, &database.assemblies, previous.principal_id)?;
                    if !simple_name(previous).eq_ignore_ascii_case(&image.inspected.assembly.name) {
                        return Err(sql(6522, "ALTER ASSEMBLY não pode mudar o nome CLR do assembly."));
                    }
                    verify_replacement(engine, session, &db, previous, &image.inspected)?;
                    next = build_meta(previous.id, previous.name.clone(), previous.owner.clone(), previous.principal_id, previous.permission_set, image);
                    if database.assemblies.iter().any(|entry| entry.id != previous.id && entry.references.iter().any(|name| simple_name(previous).eq_ignore_ascii_case(name)))
                        && (next.version != previous.version || !same_signing_identity(previous, &next)) {
                        return Err(sql(6590, "O assembly está em uso por outro assembly e sua identidade CLR mudaria."));
                    }
                    next.created_at_ms = previous.created_at_ms;
                    next.visible = previous.visible;
                    let key = image_storage(engine, &db, tid)?;
                    remove_image(engine, tid, &key, previous.id)?;
                    write_image(engine, tid, &key, previous.id, &image.bytes)?;
                } else {
                    for reference in &previous.references {
                        let dependency = database.assemblies.iter().find(|entry| simple_name(entry).eq_ignore_ascii_case(reference))
                            .ok_or_else(|| missing_reference(reference))?;
                        verify_reference_owner(&previous.name, previous.principal_id, dependency)?;
                    }
                }
                if let Some(value) = permissions { next.permission_set = permission_set(*value); }
                if let Some(value) = visibility { next.visible = *value; }
                next.modified_at_ms = cassql_core::det::now_utc().timestamp_millis();
                let dependent_images = images.get(1..).unwrap_or_default();
                let names: Vec<_> = dependent_images.iter().map(|image| image.inspected.assembly.name.as_str()).collect();
                let extra = create_images(engine, tid, &db, &database, dependent_images, &names, &next.owner, next.principal_id, next.permission_set, false)?;
                change_features(engine, tid, &db, |database| {
                    let entry = database.assemblies.iter_mut().find(|entry| entry.id == next.id).ok_or_else(|| missing_assembly(name))?;
                    *entry = next;
                    database.assemblies.extend(extra);
                    verify_references(database)
                })?;
                invalidate(engine, database.database_id);
            }
            ClrStmt::DropAssembly { if_exists, names, no_dependents } => {
                drop_assemblies(engine, session, tid, &db, &database, names, *if_exists, *no_dependents)?;
                invalidate(engine, database.database_id);
            }
            ClrStmt::CreateAggregate { name, params, returns, assembly, class } => {
                let schema = name.schema().unwrap_or("dbo");
                let id = {
                    let mut cat = engine.catalog.lock().unwrap();
                    if !cat.schema_exists(&db, schema) || schema.eq_ignore_ascii_case("sys") || schema.eq_ignore_ascii_case("information_schema") {
                        return Err(sql(2760, format!("O esquema '{schema}' não existe ou não aceita objetos de usuário.")));
                    }
                    if cat.object_name_taken(&db, schema, name.name()) { return Err(sql(2714, format!("O objeto '{}' já existe.", name.full_name()))); }
                    cat.alloc_object_id()
                };
                let parameters = params.iter().map(|(name, ty)| ParamMeta { name: name.clone(), type_name: data_type_to_string(ty),
                    default_sql: None, is_output: false }).collect::<Vec<_>>();
                let return_type = data_type_to_string(returns);
                let assembly = bind_aggregate(engine, session, &db, assembly, class, &parameters, &return_type)?;
                let now = Utc::now().timestamp_millis();
                let meta = ClrAggregateMeta { object_id: id, schema: schema.into(), name: name.name().into(), params: parameters,
                    return_type, assembly, class: class.clone(), created_at_ms: now, modified_at_ms: now };
                drop_permissions(engine, Some(tid), &db, PermClass::Object, &format!("{schema}.{}", name.name()))?;
                change_features(engine, tid, &db, |database| { database.clr_aggregates.push(meta); Ok(()) })?;
            }
            ClrStmt::DropAggregate { name, if_exists } => {
                let schema = name.schema().unwrap_or("dbo");
                let Some(meta) = find_aggregate(engine, session, name) else {
                    if *if_exists { return Ok(()); }
                    return Err(sql(15151, format!("Agregado '{}' não encontrado ou sem permissão.", name.full_name())));
                };
                change_features(engine, tid, &db, |database| { database.clr_aggregates.retain(|entry| entry.object_id != meta.object_id); Ok(()) })?;
                drop_permissions(engine, Some(tid), &db, PermClass::Object, &format!("{schema}.{}", name.name()))?;
            }
        }
        out.message = "Comando de assembly CLR concluído.".into();
        Ok(())
    })
}

fn same_signing_identity(before: &AssemblyMeta, after: &AssemblyMeta) -> bool {
    let identity = |entry: &AssemblyMeta| entry.clr_name.split_once(", culture=").map(|(_, tail)| {
        tail.split(", processorarchitecture=").next().unwrap_or(tail).to_ascii_lowercase()
    });
    identity(before) == identity(after)
}

fn create_external_type(engine: &Engine, session: &SessionState, tid: TxnId, db: &str, name: &ObjectName,
    entry: &AssemblyMeta, class: &str) -> CasResult<()> {
    enabled(engine)?;
    if name.parts.len() > 2 || name.parts.iter().any(|part| part.encode_utf16().count() > 128) {
        return Err(sql(117, "CREATE TYPE aceita somente nome e schema de até 128 caracteres."));
    }
    if !entry.visible { return Err(missing_assembly(&entry.name)); }
    let external = ExternalName { assembly: entry.name.clone(), class: class.to_owned(), method: String::new(), data_access_read: None };
    let loaded = load_locked(engine, session, db, &external, true)?;
    let refs = loaded.references();
    let info = engine.clr.host(&engine.data_dir)?.inspect_udt(&loaded.module(&refs), &|| loaded.check(engine, session.session_id))?;
    let schema = name.schema().unwrap_or("dbo");
    let meta = UserTypeMeta {
        object_id: 0, table_object_id: 0, database: db.to_owned(), schema: schema.to_owned(), name: name.name().to_owned(),
        base_type: String::new(), not_null: false, is_table_type: false, columns: Vec::new(), constraints: Vec::new(), created_at_ms: 0,
        clr: Some(ClrUserTypeMeta { assembly_id: entry.id, class: class.to_owned(), assembly_qualified_name: info.assembly_qualified_name,
            maximum: info.maximum, fixed_length: info.fixed_length, byte_ordered: info.byte_ordered, native: info.native }),
    };
    drop_permissions(engine, Some(tid), db, PermClass::Type, &format!("{schema}.{}", name.name()))?;
    let mut cat = engine.catalog.lock().unwrap();
    with_catalog_undo(engine, Some(tid), &mut cat, |cat| vec![cat.ddl_capture_beside_table(db, schema, name.name())],
        |cat| cat.create_user_type_in_db(db, meta).map(|_| ()))
}

fn udt_depends_on(engine: &Engine, db: &str, database: &DatabaseMeta, assembly_id: i32) -> bool {
    let mut pending: Vec<_> = engine.catalog.lock().unwrap().list_user_types_in_db(db).into_iter()
        .filter_map(|meta| meta.clr.map(|clr| clr.assembly_id)).collect();
    let mut seen = HashSet::new();
    while let Some(id) = pending.pop() {
        if id == assembly_id { return true; }
        if !seen.insert(id) { continue; }
        let Some(entry) = database.assemblies.iter().find(|entry| entry.id == id) else { continue };
        pending.extend(database.assemblies.iter().filter(|other| entry.references.iter()
            .any(|name| simple_name(other).eq_ignore_ascii_case(name))).map(|other| other.id));
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn create_images(engine: &Engine, tid: TxnId, db: &str, database: &DatabaseMeta, images: &[Image], names: &[&str], owner: &str,
    principal: i32, permissions: AssemblyPermissionSet, primary_visible: bool) -> CasResult<Vec<AssemblyMeta>> {
    let mut entries: Vec<AssemblyMeta> = Vec::new();
    for (image, name) in images.iter().zip(names) {
        let simple = &image.inspected.assembly.name;
        if database.assemblies.iter().chain(&entries).any(|entry| entry.name.eq_ignore_ascii_case(name) || simple_name(entry).eq_ignore_ascii_case(simple)) {
            return Err(sql(6218, format!("O assembly '{name}' já existe.")));
        }
        let id = engine.catalog.lock().unwrap().alloc_object_id();
        let mut entry = build_meta(id, (*name).into(), owner.into(), principal, permissions, image);
        entry.visible = primary_visible && entries.is_empty();
        entries.push(entry);
    }
    if !entries.is_empty() {
        let key = image_storage(engine, db, tid)?;
        for (entry, image) in entries.iter().zip(images) { write_image(engine, tid, &key, entry.id, &image.bytes)?; }
    }
    Ok(entries)
}

#[allow(clippy::too_many_arguments)]
fn drop_assemblies(engine: &Engine, session: &SessionState, tid: TxnId, db: &str, database: &DatabaseMeta,
    names: &[String], if_exists: bool, no_dependents: bool) -> CasResult<()> {
    let mut ids = HashSet::new();
    for name in names {
        match assembly(database, name) {
            Some(entry) => { ids.insert(entry.id); }
            None if if_exists => (),
            None => return Err(missing_assembly(name)),
        }
    }
    if ids.is_empty() { return Ok(()); }
    let (modules, types): (HashSet<String>, HashSet<i32>) = {
        let cat = engine.catalog.lock().unwrap();
        let modules = cat.list_procedures_in_db(db, None).into_iter().filter_map(|meta| meta.external)
            .chain(cat.list_functions_in_db(db, None).into_iter().filter_map(|meta| meta.external))
            .chain(cat.list_triggers_in_db(db, None).into_iter().filter_map(|meta| meta.external))
            .map(|ext| ext.assembly.to_ascii_lowercase())
            .chain(database.clr_aggregates.iter().map(|meta| meta.assembly.to_ascii_lowercase())).collect();
        let types = cat.list_user_types_in_db(db).into_iter().filter_map(|meta| meta.clr.map(|clr| clr.assembly_id)).collect();
        (modules, types)
    };
    let used_by = |entry: &AssemblyMeta, excluded: &HashSet<i32>| database.assemblies.iter().any(|other| !excluded.contains(&other.id)
        && other.references.iter().any(|reference| simple_name(entry).eq_ignore_ascii_case(reference)));
    let has_module = |entry: &AssemblyMeta| types.contains(&entry.id) || modules.contains(&entry.name.to_ascii_lowercase());
    if !no_dependents {
        loop {
            let more: Vec<_> = database.assemblies.iter().filter(|entry| !ids.contains(&entry.id) && !has_module(entry) && !used_by(entry, &ids)
                && database.assemblies.iter().any(|other| ids.contains(&other.id)
                    && other.references.iter().any(|reference| simple_name(entry).eq_ignore_ascii_case(reference))))
                .map(|entry| entry.id).collect();
            if more.is_empty() { break; }
            ids.extend(more);
        }
    }
    let dropping: Vec<_> = database.assemblies.iter().filter(|entry| ids.contains(&entry.id)).collect();
    for entry in &dropping {
        if has_module(entry) || used_by(entry, &ids) { return Err(sql(6590, format!("O assembly '{}' está em uso.", entry.name))); }
    }
    let _locks = lock_objects(engine, session, &dropping.iter().map(|entry| assembly_lock(db, &entry.name)).collect::<Vec<_>>(), |_| Vec::new())?;
    let caller = sec::caller(engine, session);
    if !session.auth_disabled && !engine.auth.is_sysadmin_caller(&caller) {
        for entry in &dropping {
            authorize_assembly(engine, &caller, db, &entry.name, Permission::Control)?;
        }
    }
    let key = image_storage(engine, db, tid)?;
    change_features(engine, tid, db, |database| { database.assemblies.retain(|entry| !ids.contains(&entry.id)); Ok(()) })?;
    for entry in dropping {
        drop_permissions(engine, Some(tid), db, PermClass::Assembly, &entry.name.to_ascii_lowercase())?;
        remove_image(engine, tid, &key, entry.id)?;
    }
    Ok(())
}

pub(super) fn restore_warnings(engine: &Engine, db: &str, out: &mut ExecResult) {
    let assemblies = engine.catalog.lock().unwrap().get_database(db).map(|db| db.assemblies.clone()).unwrap_or_default();
    let admin = engine.admin.lock().unwrap();
    for entry in assemblies {
        if !admin.trusted_assemblies().iter().any(|trust| trust.hash == entry.sha2_512) {
            out.push_info(format!("Assembly '{}' sem confiança após RESTORE: 0x{}.", entry.name, hex(&entry.sha2_512)));
        }
    }
}

pub(super) fn diagnostic_sql(sql: &str) -> &str {
    if !may_be_sensitive(sql) { return sql; }
    let tokens = cassql_sql_lexer::tokenize(sql);
    let Ok(tokens) = tokens else { return "[SQL CLR]"; };
    let ddl = tokens.windows(2).any(|pair| matches!(&pair[0], Token::Create | Token::Alter | Token::Drop)
        && matches!(&pair[1], Token::Ident(name) if name.eq_ignore_ascii_case("assembly")));
    if ddl || tokens.iter().any(|token| matches!(token, Token::Ident(name) | Token::QuotedIdent(name)
        if name.eq_ignore_ascii_case("sp_add_trusted_assembly") || name.eq_ignore_ascii_case("sp_drop_trusted_assembly")))
    { "[SQL CLR]" } else if carries_secret(&tokens) { "[SQL COM SENHA]" } else { sql }
}

/// Filtro barato antes de separar os tokens: `clr`, `assembly`, `password`, `passphrase`, `secret` e `sp_addlogin`.
fn may_be_sensitive(sql: &str) -> bool {
    sql.as_bytes().windows(3).any(|part| [b"clr", b"ass", b"sec", b"ddl"].iter().any(|word| part.eq_ignore_ascii_case(*word)))
}

/// Senha ou segredo escrito no texto, também dentro de SQL dinâmico.
fn carries_secret(tokens: &[Token]) -> bool {
    let named = |token: &Token, names: &[&str]| match token {
        Token::Ident(name) | Token::QuotedIdent(name) => names.iter().any(|known| name.eq_ignore_ascii_case(known)),
        Token::Password => names.contains(&"password"),
        _ => false,
    };
    tokens.windows(3).any(|part| named(&part[0], &["password", "old_password", "secret"]) && part[1] == Token::Eq
            && matches!(part[2], Token::StringLit(_) | Token::NStringLit(_) | Token::HexLit(_)))
        || tokens.iter().any(|token| named(token, &["sp_addlogin", "sp_password", "encryptbypassphrase", "decryptbypassphrase"]))
        || dynamic_texts(tokens).iter().any(|text| may_be_sensitive(text)
            // Texto somado a uma variável pode não separar em tokens.
            && cassql_sql_lexer::tokenize(text).map_or_else(|_| text.to_ascii_lowercase().contains("password"), |inner| carries_secret(&inner)))
}

/// Os literais do lote, com os que são somados entre si já unidos.
/// ponytail: texto montado em variável por mais de uma instrução não é unido; seguir as variáveis se isso aparecer em uso real.
fn dynamic_texts(tokens: &[Token]) -> Vec<String> {
    let mut texts: Vec<String> = Vec::new();
    for (index, token) in tokens.iter().enumerate() {
        let (Token::StringLit(text) | Token::NStringLit(text)) = token else { continue };
        let joined = index >= 2 && matches!(tokens[index - 1], Token::Plus | Token::Concat)
            && matches!(tokens[index - 2], Token::StringLit(_) | Token::NStringLit(_));
        match texts.last_mut().filter(|_| joined) {
            Some(last) => last.push_str(text),
            None => texts.push(text.clone()),
        }
    }
    texts
}

#[test]
fn diagnostico_omite_senha_e_mantem_consulta_comum() {
    for sql in ["CREATE LOGIN a WITH PASSWORD = 'x', CHECK_POLICY = OFF", "alter login a with password=N'x' old_password=N'y'", "SELECT 1; CREATE LOGIN a WITH PASSWORD = 0x01 HASHED",
        "EXEC sp_addlogin 'a', 'x'", "EXEC('CREATE LOGIN a WITH PASSWORD = ''x'' ')", "EXEC('CREATE LOGIN a WITH PASSWORD = ''x' + 'y'' ')", "EXEC('CREATE LOGIN a WITH PASS' + N'WORD = ''x'' ')",
        "EXEC('CREATE LOGIN a WITH PASSWORD = ''' + @p + ''' ')", "SELECT ENCRYPTBYPASSPHRASE('x', 'y')", "UPDATE u SET [password] = 'x'"] {
        assert_eq!(diagnostic_sql(sql), "[SQL COM SENHA]", "{sql}");
    }
    for sql in ["SELECT password FROM u WHERE id = 1", "INSERT u VALUES ('assunto: it''s ok', 'section')", "SELECT class FROM t", "SELECT 'pass' + 'agem', 'word = 1'"] {
        assert_eq!(diagnostic_sql(sql), sql);
    }
    assert_eq!(diagnostic_sql("DROP ASSEMBLY a"), "[SQL CLR]");
}

pub(super) fn trust_proc(engine: &Engine, session: &SessionState, add: bool,
    params: &[(Option<String>, SqlValue, bool)]) -> CasResult<ExecResult> {
    local_only()?;
    let command = if add { "sp_add_trusted_assembly" } else { "sp_drop_trusted_assembly" };
    sec::require_sysadmin(engine, session, command)?;
    ensure_session_can_write(engine, session)?;
    let mut hash = None;
    let mut description = None;
    for (index, (name, value, output)) in params.iter().enumerate() {
        let parameter = name.as_deref().map(|s| s.trim_start_matches('@').to_ascii_lowercase());
        match (parameter.as_deref(), index, output) {
            (Some("hash"), _, false) | (None, 0, false) if hash.is_none() => hash = Some(value),
            (Some("description"), _, false) | (None, 1, false) if add && description.is_none() => description = Some(value),
            _ => return Err(sql(8144, format!("Parâmetros inválidos para {command}."))),
        }
    }
    let Some(SqlValue::Bytes(hash)) = hash.filter(|hash| matches!(hash, SqlValue::Bytes(bytes) if bytes.len() == 64)) else {
        return Err(sql(214, "O parâmetro @hash deve conter 64 bytes SHA2_512."));
    };
    let description = match description {
        Some(SqlValue::String(value)) if value.encode_utf16().count() <= 4000 => Some(value.clone()),
        None | Some(SqlValue::Null) => None,
        _ => return Err(sql(214, "O parâmetro @description deve ser nvarchar(4000).")),
    };
    engine.with_new_format(|cat| {
        cat.set_server_feature("clr_trust", true)?;
        let mut admin = engine.admin.lock().unwrap();
        let mut removed = false;
        let updated = admin.update_trusted_assemblies(|entries| {
            let previous = entries.iter().position(|entry| entry.hash == *hash);
            match (add, previous) {
                (true, Some(_)) => return Err(sql(10345, "O hash do assembly já é confiável.")),
                (false, None) => return Err(sql(10346, "O hash do assembly não está na lista de confiança.")),
                (false, Some(index)) => { entries.remove(index); removed = true; }
                (true, None) => entries.push(cassql_admin::TrustedAssembly {
                    hash: hash.clone(), description, created_at_ms: cassql_core::det::now_utc().timestamp_millis(), created_by: session.login_name.clone(),
                }),
            }
            Ok(())
        });
        if removed && !admin.trusted_assemblies().iter().any(|entry| entry.hash == *hash) { clear(engine); }
        updated?;
        cat.set_server_feature("clr_trust", !admin.trusted_assemblies().is_empty())
    })?;
    Ok(ExecResult { return_status: Some(0), ..ExecResult::default() })
}

pub(super) fn assembly_visible(engine: &Engine, session: &SessionState, db: &str, entry: &AssemblyMeta) -> bool {
    let caller = sec::caller(engine, session);
    session.auth_disabled || engine.auth.is_sysadmin_caller(&caller) || engine.auth.is_dbo(&caller, db)
        || owns_assembly(engine, &caller, db, entry)
        || [Permission::ViewDefinition, Permission::References, Permission::Alter, Permission::Control]
            .into_iter().any(|perm| engine.auth.authorize_securable(&caller, db, PermClass::Assembly, &entry.name, perm).is_ok())
}

fn read_images(cat: &CatalogManager, db: &str, ids: &[i32], byte_limit: usize) -> CasResult<Vec<Vec<u8>>> {
    if ids.is_empty() { return Ok(Vec::new()); }
    let table = cat.get_internal_table(db, IMAGE_TABLE).ok_or_else(|| sql(6522, "Tabela interna de assemblies CLR ausente."))?;
    let mut chunks = vec![BTreeMap::<i32, Vec<u8>>::new(); ids.len()];
    let mut remaining = byte_limit;
    cat.storage_ref().for_each_row(&table.storage_key, |_, raw| {
        let row: Vec<SqlValue> = serde_json::from_slice(raw)?;
        let [SqlValue::I32(id), SqlValue::I32(sequence), SqlValue::Bytes(image)] = row.as_slice() else {
            return Err(sql(6522, "Registro interno de assembly CLR inválido."));
        };
        if let Some(index) = ids.iter().position(|wanted| wanted == id) {
            if *sequence < 0 || *sequence as usize >= MAX_IMAGE.div_ceil(IMAGE_CHUNK)
                || !(1..=IMAGE_CHUNK).contains(&image.len()) || chunks[index].contains_key(sequence) {
                return Err(sql(6522, "Bloco de assembly CLR inválido."));
            }
            remaining = remaining.checked_sub(image.len()).ok_or_else(|| sql(6522, "O assembly e suas dependências excedem 64 MiB por carregamento CLR."))?;
            chunks[index].insert(*sequence, image.clone());
        }
        Ok(())
    })?;
    chunks.into_iter().map(|chunks| {
        let mut image = Vec::with_capacity(chunks.values().map(Vec::len).sum());
        let count = chunks.len();
        if count == 0 { return Err(sql(6522, "Imagem do assembly CLR ausente.")); }
        for (index, (sequence, bytes)) in chunks.into_iter().enumerate() {
            if index as i32 != sequence || (index + 1 < count && bytes.len() != IMAGE_CHUNK) {
                return Err(sql(6522, "Imagem do assembly CLR incompleta."));
            }
            image.extend(bytes);
        }
        Ok(image)
    }).collect()
}

pub(super) fn view(engine: &Engine, session: &SessionState, db: &str, name: &str) -> CasResult<Option<ResultSet>> {
    let nv = |max| SqlType::NVarChar { max: Some(max) };
    let binary = |max| SqlType::VarBinary { max };
    let int = SqlType::Int;
    let date = SqlType::DateTime;
    let names = match name {
        "assemblies" => vec![("name", nv(128)), ("principal_id", int.clone()), ("assembly_id", int.clone()),
            ("clr_name", nv(4000)), ("permission_set", SqlType::TinyInt), ("permission_set_desc", nv(60)), ("is_visible", SqlType::Bit),
            ("create_date", date.clone()), ("modify_date", date.clone()), ("is_user_defined", SqlType::Bit)],
        "assembly_files" => vec![("assembly_id", int.clone()), ("name", nv(260)), ("file_id", int.clone()), ("content", binary(None))],
        "assembly_modules" => vec![("object_id", int.clone()), ("assembly_id", int.clone()), ("assembly_class", nv(128)),
            ("assembly_method", nv(128)), ("null_on_null_input", SqlType::Bit), ("execute_as_principal_id", int.clone())],
        "assembly_references" => vec![("assembly_id", int.clone()), ("referenced_assembly_id", int)],
        "trusted_assemblies" => vec![("hash", binary(Some(8000))), ("description", nv(4000)), ("create_date", SqlType::DateTime2 { scale: 7 }), ("created_by", nv(128))],
        _ => return Ok(None),
    };
    local_only()?;
    let mut rows = Vec::new();
    let date_value = |millis: i64| SqlValue::datetime_micros(millis.saturating_mul(1000));
    if name == "trusted_assemblies" {
        if !engine.auth.has_server_permission(&sec::caller(engine, session), Permission::ViewServerSecurityState) {
            sec::require_sysadmin(engine, session, "sys.trusted_assemblies")?;
        }
        rows.extend(engine.admin.lock().unwrap().trusted_assemblies().iter().map(|e| vec![SqlValue::Bytes(e.hash.clone()),
            e.description.clone().map(SqlValue::String).unwrap_or(SqlValue::Null), date_value(e.created_at_ms), SqlValue::String(e.created_by.clone())]));
    } else {
        check_database_open(engine, session, db, false)?;
        let _read = read_features(engine, session, db)?;
        let cat = engine.catalog.lock().unwrap();
        if let Some(database) = cat.get_database(db) {
            let entries: Vec<_> = database.assemblies.iter().filter(|entry| assembly_visible(engine, session, db, entry)).collect();
            match name {
                "assemblies" => rows.extend(entries.iter().map(|e| {
                    let (permissions, description) = permissions(e.permission_set);
                    vec![SqlValue::String(e.name.clone()), SqlValue::I32(e.principal_id), SqlValue::I32(e.id), SqlValue::String(e.clr_name.clone()),
                        SqlValue::I8(permissions), SqlValue::String(description.into()), SqlValue::Bool(e.visible),
                        date_value(e.created_at_ms), date_value(e.modified_at_ms), SqlValue::Bool(true)]
                })),
                "assembly_files" => {
                    let ids: Vec<_> = entries.iter().map(|entry| entry.id).collect();
                    let images = read_images(&cat, db, &ids, usize::MAX)?;
                    rows.extend(entries.into_iter().zip(images).map(|(e, image)| vec![SqlValue::I32(e.id),
                        SqlValue::String(format!("{}.dll", simple_name(e))), SqlValue::I32(1), SqlValue::Bytes(image)]));
                }
                "assembly_references" => {
                    for entry in &entries {
                        rows.extend(entries.iter().filter(|dep| entry.references.iter().any(|reference| simple_name(dep).eq_ignore_ascii_case(reference)))
                            .map(|dep| vec![SqlValue::I32(entry.id), SqlValue::I32(dep.id)]));
                    }
                }
                "assembly_modules" => {
                    // A visibilidade do módulo é filtrada fora da trava do catálogo.
                    let modules: Vec<_> = cat.list_procedures_in_db(db, None).into_iter().filter_map(|m| Some((m.object_id, m.schema, m.name, m.external?, m.definition_sql, false)))
                        .chain(cat.list_functions_in_db(db, None).into_iter().filter_map(|m| Some((m.object_id, m.schema, m.name, m.external?, m.definition_sql, m.null_on_null_input == Some(true)))))
                        .chain(cat.list_triggers_in_db(db, None).into_iter().filter_map(|m| Some((m.object_id, m.schema, m.name, m.external?, m.definition_sql, false))))
                        .filter_map(|(id, schema, name, ext, definition, nulls)| Some((id, schema, name, assembly(database, &ext.assembly)?.id, ext, definition, nulls))).collect();
                    let aggregates: Vec<_> = database.clr_aggregates.iter().filter_map(|entry| {
                        Some((entry.object_id, &entry.schema, &entry.name, assembly(database, &entry.assembly)?.id, &entry.class))
                    }).filter(|(_, schema, name, _, _)| sec::metadata_visible(engine, session, db, schema, name))
                        .map(|(id, _, _, assembly, class)| vec![SqlValue::I32(id), SqlValue::I32(assembly), SqlValue::String(class.clone()),
                            SqlValue::Null, SqlValue::Bool(false), SqlValue::Null]).collect();
                    drop(cat);
                    rows.extend(aggregates);
                    rows.extend(modules.into_iter().filter(|(_, schema, name, _, _, _, _)| sec::metadata_visible(engine, session, db, schema, name))
                        .map(|(id, _, _, assembly_id, ext, definition, nulls)| {
                            let execute_as = match sec::module_execution_context(&definition) {
                                Some(None) => SqlValue::I32(-2),
                                Some(Some(user)) => engine.auth.db_principal_id(db, &user).map_or(SqlValue::Null, SqlValue::I32),
                                None => SqlValue::Null,
                            };
                            vec![SqlValue::I32(id), SqlValue::I32(assembly_id), SqlValue::String(ext.class), SqlValue::String(ext.method), SqlValue::Bool(nulls), execute_as]
                        }));
                }
                _ => unreachable!(),
            }
        }
    }
    let columns = names.into_iter().map(|(name, sql_type)| TypedColumn { name: name.into(), sql_type, nullable: true }).collect();
    Ok(Some(ResultSet { columns, rows }))
}

fn permissions(set: AssemblyPermissionSet) -> (i8, &'static str) {
    match set {
        AssemblyPermissionSet::Safe => (1, "SAFE_ACCESS"),
        AssemblyPermissionSet::ExternalAccess => (2, "EXTERNAL_ACCESS"),
        AssemblyPermissionSet::Unsafe => (3, "UNSAFE_ACCESS"),
    }
}

pub(super) fn property(engine: &Engine, session: &SessionState, args: &[SqlValue]) -> CasResult<SqlValue> {
    local_only()?;
    let [SqlValue::String(name), SqlValue::String(property)] = args else { return Ok(SqlValue::Null); };
    let db = &session.current_db;
    let _read = read_features(engine, session, db)?;
    let cat = engine.catalog.lock().unwrap();
    let Some(entry) = cat.get_database(db).and_then(|database| assembly(database, name))
        .filter(|entry| assembly_visible(engine, session, db, entry)) else { return Ok(SqlValue::Null); };
    let prop = property.to_ascii_lowercase();
    Ok(match prop.as_str() {
        "clrname" => SqlValue::String(entry.clr_name.clone()),
        "simplename" => SqlValue::String(simple_name(entry).into()),
        "versionmajor" | "versionminor" | "versionbuild" | "versionrevision" => {
            let index = match prop.as_str() { "versionmajor" => 0, "versionminor" => 1, "versionbuild" => 2, _ => 3 };
            entry.version.split('.').nth(index).and_then(|n| n.parse().ok()).map_or(SqlValue::Null, SqlValue::I32)
        }
        "permissionset" => SqlValue::String(match entry.permission_set {
            AssemblyPermissionSet::Safe => "SAFE",
            AssemblyPermissionSet::ExternalAccess => "EXTERNAL_ACCESS",
            AssemblyPermissionSet::Unsafe => "UNSAFE",
        }.into()),
        "cultureinfo" => entry.clr_name.split(", culture=").nth(1).and_then(|s| s.split(',').next()).map_or(SqlValue::Null, |s| SqlValue::String(s.into())),
        "publickey" => SqlValue::Bytes(entry.public_key.clone()),
        "mvid" => entry.module_version_id.map_or(SqlValue::Null, SqlValue::Guid),
        "architecture" => entry.architecture.clone().map_or(SqlValue::Null, SqlValue::String),
        _ => SqlValue::Null,
    })
}

fn routine_type(engine: &Engine, db: &str, name: &str) -> CasResult<SqlType> {
    match find_named_udt(engine, db, name) {
        Some(ty) => { udt_local_only()?; Ok(SqlType::ClrUdt(Box::new(ty))) }
        None => argument_type(name),
    }
}

fn udt_class(engine: &Engine, db: &str, assembly_name: &str, ty: &cassql_types::ClrUdtType) -> CasResult<String> {
    let cat = engine.catalog.lock().unwrap();
    let id = cat.get_database(db).and_then(|database| assembly(database, assembly_name)).map(|entry| entry.id);
    cat.get_user_type_in_db(&ty.database, &ty.schema, &ty.name)
        .and_then(|user_type| user_type.clr.as_ref())
        .filter(|clr| ty.database.eq_ignore_ascii_case(db) && Some(clr.assembly_id) == id)
        .map(|clr| clr.class.clone())
        .ok_or_else(|| sql(6551, format!("O tipo '{}.{}' não pertence ao assembly da rotina CLR.", ty.schema, ty.name)))
}

fn udt_classes(engine: &Engine, db: &str, assembly_name: &str, types: &[SqlType]) -> CasResult<Vec<Option<String>>> {
    types.iter().map(|ty| match ty {
        SqlType::ClrUdt(udt) => udt_class(engine, db, assembly_name, udt).map(Some),
        _ => Ok(None),
    }).collect()
}

fn input_value(engine: &Engine, session: &SessionState, value: &SqlValue, ty: &SqlType) -> CasResult<SqlValue> {
    match ty {
        SqlType::ClrUdt(udt) => coerce_udt(engine, session, udt, value.clone()),
        _ => coerce_input(value, ty),
    }
}

fn argument_type(name: &str) -> CasResult<SqlType> {
    let base = name.split('(').next().unwrap_or(name).trim();
    let ty = parse_sql_type_str(name);
    let valid = match &ty {
        SqlType::Decimal { precision, scale } | SqlType::Numeric { precision, scale } => (1..=38).contains(precision) && scale <= precision,
        SqlType::Time { scale } | SqlType::DateTime2 { scale } | SqlType::DateTimeOffset { scale } => *scale <= 7,
        SqlType::Float { n } => (1..=53).contains(n),
        SqlType::NChar { len } | SqlType::NVarChar { max: Some(len) } => (1..=4000).contains(len),
        SqlType::Binary { len } | SqlType::VarBinary { max: Some(len) } => (1..=8000).contains(len),
        _ => true,
    };
    if !valid || SqlType::from_name(base).is_none() || matches!(base, "ntext" | "image" | "sysname") || clr_type(&ty).is_none() {
        return Err(sql(6551, format!("Tipo SQL não suportado em rotina CLR: {name}.")));
    }
    Ok(ty)
}

pub(super) fn parameter_defaults(engine: &Engine, session: &mut SessionState, db: &str, rows: &mut [Vec<SqlValue>]) -> CasResult<()> {
    let clr: HashMap<_, _> = {
        let cat = engine.catalog.lock().unwrap();
        cat.list_procedures_in_db(db, None).into_iter().filter(|p| p.external.is_some()).map(|p| (p.object_id, p.params))
            .chain(cat.list_functions_in_db(db, None).into_iter().filter(|f| f.external.is_some()).map(|f| (f.object_id, f.params))).collect()
    };
    for row in rows {
        let [SqlValue::I32(id), _, SqlValue::I32(index), _, _, _, _, _, _, _, SqlValue::Bool(true), _, SqlValue::String(default), ..] = row.as_slice() else { continue; };
        let Some(param) = clr.get(id).and_then(|params| params.get((*index as usize).wrapping_sub(1))) else { continue; };
        // Os defaults de módulos CLR são constantes; nunca execute código de uma definição ao consultar o catálogo.
        let statements = parse_sql(&format!("SELECT {default}"))?;
        let [Statement::Query(query)] = statements.as_slice() else { continue; };
        let SetExpr::Select(select) = &query.body else { continue; };
        let [SelectItem::Expr { expr, .. }] = select.projection.as_slice() else { continue; };
        if constant_default(expr) {
            let value = eval_expr(engine, session, expr, &RowContext::empty(), &CteMap::new(), None)?;
            row[12] = coerce_input(&value, &argument_type(&param.type_name)?)?;
        }
    }
    Ok(())
}

pub(super) fn validate_defaults(params: &[ProcParam]) -> CasResult<()> {
    if params.iter().filter_map(|param| param.default.as_ref()).any(|value| !constant_default(value)) {
        return Err(sql(102, "O valor padrão de um parâmetro CLR deve ser uma constante."));
    }
    Ok(())
}

fn constant_default(expr: &Expr) -> bool {
    matches!(expr, Expr::Literal(_)) || matches!(expr, Expr::Unary { op: UnaryOp::Plus | UnaryOp::Minus, expr }
        if matches!(expr.as_ref(), Expr::Literal(_)))
}

fn clr_type(ty: &SqlType) -> Option<ClrType> {
    use SqlType::*;
    Some(match ty {
        Bit => ClrType::Bit, TinyInt => ClrType::TinyInt, SmallInt => ClrType::SmallInt, Int => ClrType::Int, BigInt => ClrType::BigInt,
        Real | Float { n: 1..=24 } => ClrType::Real, Float { .. } => ClrType::Float,
        Decimal { .. } | Numeric { .. } => ClrType::Decimal, Money | SmallMoney => ClrType::Money,
        NChar { .. } | NVarChar { .. } => ClrType::Text, Binary { .. } | VarBinary { .. } => ClrType::Binary,
        Date => ClrType::Date, Time { .. } => ClrType::Time, DateTime | SmallDateTime => ClrType::DateTime,
        DateTime2 { .. } => ClrType::DateTime2, DateTimeOffset { .. } => ClrType::DateTimeOffset,
        UniqueIdentifier => ClrType::Guid, Xml => ClrType::Xml, ClrUdt(_) => ClrType::Binary,
        _ => return None,
    })
}

fn wire_types(types: &[SqlType]) -> CasResult<Vec<ClrType>> {
    types.iter().map(|ty| clr_type(ty).ok_or_else(|| sql(6551, "Tipo SQL não suportado no CLR."))).collect()
}

fn matches_type(ty: ClrType, managed: &str) -> bool {
    let managed = managed.strip_prefix("System.Nullable`1[").and_then(|s| s.strip_suffix(']')).unwrap_or(managed);
    let choices: &[&str] = match ty {
        ClrType::Bit => &["System.Boolean", "SqlBoolean"], ClrType::TinyInt => &["System.Byte", "SqlByte"],
        ClrType::SmallInt => &["System.Int16", "SqlInt16"], ClrType::Int => &["System.Int32", "SqlInt32"],
        ClrType::BigInt => &["System.Int64", "SqlInt64"], ClrType::Real => &["System.Single", "SqlSingle"],
        ClrType::Float => &["System.Double", "SqlDouble"], ClrType::Decimal => &["System.Decimal", "SqlDecimal"],
        ClrType::Money => &["System.Decimal", "SqlDecimal", "SqlMoney"], ClrType::Text => &["System.String", "SqlString", "SqlChars"],
        ClrType::Binary => &["System.Byte[]", "SqlBinary", "SqlBytes"],
        ClrType::Date | ClrType::DateTime | ClrType::DateTime2 => &["System.DateTime", "SqlDateTime"],
        ClrType::Time => &["System.TimeSpan"], ClrType::DateTimeOffset => &["System.DateTimeOffset"],
        ClrType::Guid => &["System.Guid", "SqlGuid"], ClrType::Xml => &["SqlXml"],
    };
    choices.contains(&managed) || managed.strip_prefix("System.Data.SqlTypes.").is_some_and(|name| choices.contains(&name))
}

fn matches_managed(ty: ClrType, udt: Option<&str>, managed: &str) -> bool {
    udt.map_or_else(|| matches_type(ty, managed), |class| class == managed)
}

fn parameter_match(method: &ClrMethod, params: &[ParamMeta], types: &[ClrType], udts: &[Option<String>]) -> bool {
    !method.generic && method.parameters.len() == params.len()
        && method.parameters.iter().zip(params).zip(types).enumerate().all(|(index, ((clr, sql), ty))| {
            let by_ref = clr.type_name.strip_suffix('&');
            let udt = udts.get(index).and_then(Option::as_deref);
            sql.is_output == by_ref.is_some() && matches_managed(*ty, udt, by_ref.unwrap_or(&clr.type_name))
        })
}

fn member<'a>(classes: &'a ClrInspection, external: &ExternalName, params: &[ParamMeta], types: &[ClrType],
    udts: &[Option<String>]) -> CasResult<&'a ClrMethod> {
    let class = classes.classes.iter().find(|class| class.name == external.class && matches!(class.attributes & 7, 1 | 2))
        .ok_or_else(|| sql(6505, format!("Classe CLR '{}' não encontrada.", external.class)))?;
    let mut named = class.methods.iter().filter(|method| method.name == external.method && method.attributes & 7 == 6).peekable();
    if named.peek().is_none() { return Err(sql(6506, format!("Método CLR público '{}' não encontrado.", external.method))); }
    let mut static_methods = named.filter(|method| method.attributes & 0x10 != 0).peekable();
    if static_methods.peek().is_none() { return Err(sql(6573, "O método CLR deve ser estático.")); }
    let mut signature = static_methods.filter(|method| parameter_match(method, params, types, udts));
    let method = signature.next().ok_or_else(|| sql(6551, "Parâmetros SQL incompatíveis com o método CLR."))?;
    if signature.next().is_some() { return Err(sql(6551, "Mais de uma sobrecarga CLR corresponde aos parâmetros SQL.")); }
    Ok(method)
}

fn bind_image(engine: &Engine, session: &SessionState, db: &str, ast: &cassql_sql_parser::ExternalName) -> CasResult<(ExternalName, ClrInspection)> {
    local_only()?;
    if ast.class.encode_utf16().count() > 128 || ast.method.encode_utf16().count() > 128 {
        return Err(sql(103, "O nome da classe ou do método CLR excede 128 caracteres UTF-16."));
    }
    let caller = sec::caller(engine, session);
    let (entry, bytes) = {
        let cat = engine.catalog.lock().unwrap();
        let entry = cat.get_database(db).and_then(|database| assembly(database, &ast.assembly))
            .ok_or_else(|| missing_assembly(&ast.assembly))?;
        if !entry.visible { return Err(sql(6582, format!("O assembly '{}' não é visível.", entry.name))); }
        if !session.auth_disabled && !engine.auth.is_sysadmin_caller(&caller) && !engine.auth.is_dbo(&caller, db)
            && !owns_assembly(engine, &caller, db, entry) {
            engine.auth.authorize_securable(&caller, db, PermClass::Assembly, &entry.name, Permission::References)?;
        }
        let mut images = read_images(&cat, db, &[entry.id], MAX_IMAGE)?;
        (entry.clone(), images.pop().ok_or_else(|| missing_assembly(&ast.assembly))?)
    };
    if hash_image(&bytes) != entry.sha2_512 { return Err(untrusted(&entry.name)); }
    let inspected = inspect(engine, session, bytes)?.inspected;
    Ok((ExternalName { assembly: entry.name, class: ast.class.clone(), method: ast.method.clone(), data_access_read: None }, inspected))
}

pub(super) fn bind_scalar(engine: &Engine, session: &SessionState, db: &str, ast: &cassql_sql_parser::ExternalName,
    params: &[ParamMeta], result: &str) -> CasResult<ExternalName> {
    let types = params.iter().map(|param| routine_type(engine, db, &param.type_name)).collect::<CasResult<Vec<_>>>()?;
    let result = routine_type(engine, db, result).map_err(|_| sql(6552, "Tipo de retorno SQL não suportado no CLR."))?;
    let (mut external, inspected) = bind_image(engine, session, db, ast)?;
    let class = |ty: &SqlType| match ty {
        SqlType::ClrUdt(udt) => udt_class(engine, db, &external.assembly, udt).map(Some),
        _ => Ok(None),
    };
    let udts = types.iter().map(class).collect::<CasResult<Vec<_>>>()?;
    let result_udt = class(&result)?;
    let method = member(&inspected, &external, params, &wire_types(&types)?, &udts)?;
    if !matches_managed(clr_type(&result).unwrap(), result_udt.as_deref(), &method.return_type) {
        return Err(sql(6552, "Tipo de retorno SQL incompatível com o método CLR."));
    }
    external.data_access_read = method.data_access_read.then_some(true);
    engine.ensure_new_format()?;
    Ok(external)
}

fn untrusted(name: &str) -> CasError { sql(10343, format!("O assembly CLR '{name}' não é confiável.",)) }
fn invalidated() -> CasError { sql(6522, "A execução CLR foi invalidada por alteração no servidor ou no banco.") }

fn enabled(engine: &Engine) -> CasResult<()> {
    if cassql_core::det::is_active() { return Err(sql(40510, "O aplicador Raft não executa chamadas CLR.")); }
    if !engine.admin.lock().unwrap().get_option("clr enabled").is_some_and(|option| option.run_value == 1) {
        return Err(sql(6263, "A execução de código CLR está desabilitada. Habilite 'clr enabled' e execute RECONFIGURE."));
    }
    Ok(())
}

struct Loaded<'a> {
    db: DatabaseId,
    external: &'a ExternalName,
    images: Arc<VerifiedImages>,
    generation: (u64, u64),
}

impl Loaded<'_> {
    fn references(&self) -> Vec<&[u8]> { self.images.blobs.iter().map(Vec::as_slice).collect() }

    fn module<'a>(&'a self, images: &'a [&'a [u8]]) -> ClrModule<'a> {
        ClrModule { database: self.db, assemblies: images, class: &self.external.class, method: &self.external.method }
    }

    fn check(&self, engine: &Engine, spid: u16) -> CasResult<()> {
        ensure_not_interrupted_id(engine, spid)?;
        crate::change_set::check_call()?;
        let admin = engine.admin.lock().unwrap();
        if admin.get_option("clr enabled").is_none_or(|opt| opt.run_value != 1) {
            return Err(sql(6263, "A execução de código CLR está desabilitada."));
        }
        for (name, hash) in &self.images.trust {
            if !admin.trusted_assemblies().iter().any(|entry| entry.hash == *hash) { return Err(untrusted(name)); }
        }
        if self.generation != generation(engine, self.db.0 as i32) {
            return Err(invalidated());
        }
        Ok(())
    }
}

fn load<'a>(engine: &Engine, session: &SessionState, db: &str, external: &'a ExternalName) -> CasResult<Loaded<'a>> {
    load_locked(engine, session, db, external, false)
}

fn load_locked<'a>(engine: &Engine, session: &SessionState, db: &str, external: &'a ExternalName, locked: bool) -> CasResult<Loaded<'a>> {
    check_database_open(engine, session, db, false)?;
    let (key, snapshot) = {
        let _read = if locked { None } else { Some(read_features(engine, session, db)?) };
        let cat = engine.catalog.lock().unwrap();
        let database = cat.get_database(db).ok_or_else(|| CasError::NotFound(db.into()))?;
        let main = assembly(database, &external.assembly).ok_or_else(|| missing_assembly(&external.assembly))?;
        let table = cat.get_internal_table(db, IMAGE_TABLE).ok_or_else(|| sql(6522, "Tabela interna de assemblies CLR ausente."))?;
        let key = ImageKey { db: database.database_id, root: main.id, generation: generation(engine, database.database_id),
            table_version: cat.storage_ref().table_version(&table.storage_key) };
        let hit = engine.clr.images.lock().unwrap().get(&key);
        if let Some(images) = hit {
            drop(cat);
            drop(_read);
            let loaded = Loaded { db: DatabaseId(key.db as u32), external, images, generation: key.generation };
            loaded.check(engine, session.session_id)?;
            return Ok(loaded);
        }
        let mut entries = vec![main];
        let mut ids = vec![main.id];
        let mut index = 0;
        while index < entries.len() {
            let parent = entries[index];
            for reference in &parent.references {
                let entry = database.assemblies.iter().find(|entry| simple_name(entry).eq_ignore_ascii_case(reference))
                    .ok_or_else(|| missing_reference(reference))?;
                verify_reference_owner(&parent.name, parent.principal_id, entry)?;
                if !ids.contains(&entry.id) {
                    if ids.len() == 256 { return Err(sql(10300, "Limite de dependências CLR excedido.")); }
                    ids.push(entry.id);
                    entries.push(entry);
                }
            }
            index += 1;
        }
        let trust = entries.into_iter().map(|entry| (entry.name.clone(), entry.sha2_512.clone())).collect::<Vec<_>>();
        let max_images = IMAGE_BUNDLE_BYTES - 5 - 4 * ids.len();
        (key, (trust, read_images(&cat, db, &ids, max_images)?))
    };
    let (trust, blobs) = snapshot;
    for ((name, hash), image) in trust.iter().zip(&blobs) {
        ensure_not_interrupted(engine, session)?;
        if hash_image(image) != *hash { return Err(untrusted(name)); }
    }
    let bytes = blobs.iter().map(|image| image.capacity()).sum();
    let db = DatabaseId(key.db as u32);
    let generation = key.generation;
    let images = engine.clr.images.lock().unwrap().insert(key, Arc::new(VerifiedImages { trust, blobs, bytes, udt_members: Mutex::default() }))?;
    let loaded = Loaded { db, external, images, generation };
    loaded.check(engine, session.session_id)?;
    Ok(loaded)
}

fn checked_output(value: SqlValue, ty: &SqlType) -> CasResult<SqlValue> {
    if value.is_null() { return Ok(value); }
    let too_large = || sql(6522, format!("O valor devolvido pelo CLR não cabe em {}.", eval::sql_type_to_string(ty)));
    match (&value, ty) {
        (SqlValue::I8(_), SqlType::TinyInt) | (SqlValue::Bytes(_), SqlType::ClrUdt(_)) => return Ok(value),
        (SqlValue::F32(n), SqlType::Float { n: 1..=24 }) if n.is_finite() => return Ok(value),
        (SqlValue::String(s), SqlType::NChar { len } | SqlType::NVarChar { max: Some(len) }) if s.encode_utf16().count() > *len => return Err(too_large()),
        (SqlValue::String(s), SqlType::Char { len } | SqlType::VarChar { max: Some(len) }) if s.len() > *len => return Err(too_large()),
        (SqlValue::Bytes(bytes), SqlType::Binary { len } | SqlType::VarBinary { max: Some(len) }) if bytes.len() > *len => return Err(too_large()),
        (SqlValue::F32(n), _) if !n.is_finite() => return Err(too_large()),
        (SqlValue::F64(n), _) if !n.is_finite() => return Err(too_large()),
        (SqlValue::Decimal { value, scale }, SqlType::Decimal { precision, scale: target } | SqlType::Numeric { precision, scale: target }) => {
            if *scale > 38 || *precision > 38 || *target > *precision { return Err(too_large()); }
            if *scale > *target && *value % 10_i128.pow(u32::from(*scale - *target)) != 0 { return Err(too_large()); }
            let normalized = if *scale <= *target { value.checked_mul(10_i128.pow(u32::from(*target - *scale))).ok_or_else(too_large)? }
                else { *value / 10_i128.pow(u32::from(*scale - *target)) };
            if normalized.unsigned_abs() >= 10_u128.pow(u32::from(*precision)) { return Err(too_large()); }
            return Ok(SqlValue::Decimal { value: normalized, scale: *target });
        }
        (SqlValue::Decimal { value, scale }, SqlType::Money | SqlType::SmallMoney) if *scale > 4 && *value % 10_i128.pow(u32::from(*scale - 4)) != 0 => return Err(too_large()),
        (SqlValue::DateTime(ticks), SqlType::DateTime2 { scale }) | (SqlValue::DateTimeOffset(ticks, _), SqlType::DateTimeOffset { scale })
            | (SqlValue::Time(ticks), SqlType::Time { scale }) if *scale > 7 || *ticks % 10_i64.pow(u32::from(7 - *scale)) != 0 => return Err(too_large()),
        _ => (),
    }
    implicit_convert(&value, ty).map_err(|_| too_large())
}

fn coerce_input(value: &SqlValue, ty: &SqlType) -> CasResult<SqlValue> {
    if matches!(ty, SqlType::TinyInt) && matches!(value, SqlValue::I8(_)) { return Ok(value.clone()); }
    if matches!(ty, SqlType::Float { n: 1..=24 }) { return implicit_convert(value, &SqlType::Real); }
    implicit_convert(value, ty)
}

fn sql_type(db: ClrDbType, size: i32, precision: u8, scale: u8) -> SqlType {
    let len = usize::try_from(size).ok().filter(|n| *n != 0);
    match db {
        ClrDbType::BigInt => SqlType::BigInt, ClrDbType::Bit => SqlType::Bit, ClrDbType::TinyInt => SqlType::TinyInt,
        ClrDbType::SmallInt => SqlType::SmallInt, ClrDbType::Int => SqlType::Int, ClrDbType::Real => SqlType::Real,
        ClrDbType::Float => SqlType::Float { n: 53 }, ClrDbType::Money => SqlType::Money, ClrDbType::SmallMoney => SqlType::SmallMoney,
        ClrDbType::Decimal => SqlType::Decimal { precision: if precision == 0 { 38 } else { precision }, scale },
        ClrDbType::Date => SqlType::Date, ClrDbType::Time => SqlType::Time { scale: scale.min(7) }, ClrDbType::DateTime => SqlType::DateTime,
        ClrDbType::SmallDateTime => SqlType::SmallDateTime, ClrDbType::DateTime2 => SqlType::DateTime2 { scale: scale.min(7) },
        ClrDbType::DateTimeOffset => SqlType::DateTimeOffset { scale: scale.min(7) }, ClrDbType::Xml => SqlType::Xml, ClrDbType::Guid => SqlType::UniqueIdentifier,
        ClrDbType::Binary | ClrDbType::Timestamp => len.map(|len| SqlType::Binary { len }).unwrap_or(SqlType::VarBinary { max: None }),
        ClrDbType::Image | ClrDbType::VarBinary => SqlType::VarBinary { max: len },
        ClrDbType::Char => len.map(|len| SqlType::Char { len }).unwrap_or(SqlType::VarChar { max: None }),
        ClrDbType::VarChar | ClrDbType::Text => SqlType::VarChar { max: len },
        ClrDbType::NChar => len.map(|len| SqlType::NChar { len }).unwrap_or(SqlType::NVarChar { max: None }),
        ClrDbType::NText | ClrDbType::NVarChar => SqlType::NVarChar { max: len },
    }
}

fn db_type(ty: &SqlType) -> ClrDbType {
    use SqlType::*;
    match ty {
        Bit => ClrDbType::Bit, TinyInt => ClrDbType::TinyInt, SmallInt => ClrDbType::SmallInt, Int => ClrDbType::Int, BigInt => ClrDbType::BigInt,
        Float { n: 1..=24 } | Real => ClrDbType::Real, Float { .. } => ClrDbType::Float, Decimal { .. } | Numeric { .. } => ClrDbType::Decimal, Money => ClrDbType::Money,
        SmallMoney => ClrDbType::SmallMoney, NChar { .. } => ClrDbType::NChar, NVarChar { .. } => ClrDbType::NVarChar,
        Char { .. } => ClrDbType::Char, VarChar { .. } => ClrDbType::VarChar, Binary { .. } => ClrDbType::Binary,
        VarBinary { .. } => ClrDbType::VarBinary, RowVersion => ClrDbType::Timestamp, Date => ClrDbType::Date, Time { .. } => ClrDbType::Time,
        DateTime => ClrDbType::DateTime, SmallDateTime => ClrDbType::SmallDateTime, DateTime2 { .. } => ClrDbType::DateTime2,
        DateTimeOffset { .. } => ClrDbType::DateTimeOffset, UniqueIdentifier => ClrDbType::Guid, Xml => ClrDbType::Xml,
        SqlVariant | Json | Vector { .. } => ClrDbType::NVarChar,
        ClrUdt(_) => ClrDbType::VarBinary,
    }
}

struct Context<'a> {
    engine: &'a Engine,
    session: &'a mut SessionState,
    read_only: bool,
    out: ExecResult,
    pipe: Option<ResultSet>,
    inferred_pipe_scales: Vec<bool>,
    table_types: Vec<SqlType>,
    table_rows: Vec<Vec<SqlValue>>,
    used_bytes: u64,
    limit_bytes: u64,
}

// Conta 32 bytes por valor, mais o texto ou os bytes que ele carrega.
fn charge(used: &mut u64, limit: u64, size: usize) -> CasResult<()> {
    *used = used.saturating_add(32 + size as u64);
    if *used > limit {
        return Err(sql(6532, format!("Os resultados devolvidos pela rotina CLR passaram do limite de {} MiB. Aumente clr.memory_mib no config.json ou devolva menos dados.", limit / (1024 * 1024))));
    }
    Ok(())
}

fn value_size(value: &SqlValue) -> usize {
    match value {
        SqlValue::String(s) => s.len(),
        SqlValue::Bytes(bytes) => bytes.len(),
        SqlValue::Vector(items) => items.len() * 4,
        _ => 0,
    }
}

impl ClrCallbacks for Context<'_> {
    fn execute(&mut self, command: ClrCommand, read_only: bool, deadline: Instant) -> CasResult<ClrCommandResult> {
        let previous = self.session.clr_deadline;
        self.session.clr_deadline = Some(previous.map_or(deadline, |outer| outer.min(deadline)));
        let result = context_sql(self.engine, self.session, command, read_only || self.read_only);
        self.session.clr_deadline = previous;
        result
    }

    fn event(&mut self, event: ClrEvent) -> CasResult<()> {
        match event {
            ClrEvent::Message(text) => {
                charge(&mut self.used_bytes, self.limit_bytes, text.len())?;
                self.out.push_info(text);
            }
            ClrEvent::ResultStart(columns) => {
                self.inferred_pipe_scales = columns.iter().map(|column| column.column.db_type == ClrDbType::Decimal && column.precision == 0).collect();
                self.pipe = Some(ResultSet { columns: columns.into_iter().map(|column| TypedColumn {
                    name: column.column.name, sql_type: sql_type(column.column.db_type, column.size, column.precision,
                        if matches!(column.column.db_type, ClrDbType::Time | ClrDbType::DateTime2 | ClrDbType::DateTimeOffset)
                            && column.size == 0 && column.precision == 0 && column.scale == 0 { 7 } else { column.scale }), nullable: true,
                }).collect(), rows: Vec::new() });
            }
            ClrEvent::ResultRow(row) => {
                let pipe = self.pipe.as_mut().ok_or_else(|| sql(6522, "SqlPipe enviou linha sem cabeçalho."))?;
                let checked = row.into_iter().zip(&mut pipe.columns).zip(&self.inferred_pipe_scales).map(|((value, column), inferred)| {
                    if let (true, SqlValue::Decimal { scale, .. }, SqlType::Decimal { scale: current, .. }) = (*inferred, &value, &mut column.sql_type) {
                        *current = (*current).max(*scale);
                        return Ok(value);
                    }
                    checked_output(value, &column.sql_type)
                }).collect::<CasResult<Vec<_>>>()?;
                for value in &checked { charge(&mut self.used_bytes, self.limit_bytes, value_size(value))?; }
                pipe.rows.push(checked);
            }
            ClrEvent::ResultEnd => {
                let mut pipe = self.pipe.take().ok_or_else(|| sql(6522, "SqlPipe encerrou um resultado inexistente."))?;
                for row in &mut pipe.rows {
                    for ((value, column), inferred) in row.iter_mut().zip(&pipe.columns).zip(&self.inferred_pipe_scales) {
                        if *inferred { *value = checked_output(std::mem::replace(value, SqlValue::Null), &column.sql_type)?; }
                    }
                }
                self.out.push_result_set(pipe);
            }
            ClrEvent::TableRows(rows) => {
                for row in rows {
                    let checked = row.into_iter().zip(&self.table_types).map(|(value, ty)| checked_output(value, ty)).collect::<CasResult<Vec<_>>>()?;
                    for value in &checked { charge(&mut self.used_bytes, self.limit_bytes, value_size(value))?; }
                    self.table_rows.push(checked);
                }
            }
        }
        Ok(())
    }
}

impl<'a> Context<'a> {
    fn new(engine: &'a Engine, session: &'a mut SessionState, read_only: bool) -> Self {
        let memory_mib = engine.clr.config.as_ref().map_or_else(|| ClrConfig::default().memory_mib, |config| config.memory_mib);
        Self { engine, session, read_only, out: ExecResult::default(), pipe: None, inferred_pipe_scales: Vec::new(), table_types: Vec::new(), table_rows: Vec::new(),
            used_bytes: 0, limit_bytes: u64::from(memory_mib) * 1024 * 1024 }
    }
}

fn select_only(body: &SetExpr) -> bool {
    match body {
        SetExpr::Select(select) => select.into.is_none(),
        SetExpr::Query(query) => select_only(&query.body) && query.ctes.iter().all(|cte| select_only(&cte.query.body)),
        SetExpr::SetOperation { left, right, .. } => select_only(left) && select_only(right),
        SetExpr::Values(_) => true,
    }
}

fn context_sql(engine: &Engine, session: &mut SessionState, command: ClrCommand, read_only: bool) -> CasResult<ClrCommandResult> {
    if session.cluster_principal_id.is_some() { return Err(sql(40510, "Conexão de contexto indisponível para chamadas CLR no Raft.")); }
    let read_only = read_only || session.function_depth != 0;
    if read_only && (command.kind != ClrCommandType::Text || command.parameters.iter().any(|p| p.direction != ClrDirection::Input)
        || !matches!(parse_sql(&preprocess_sql_with_catalog(engine, session, &command.text))?.as_slice(), [Statement::Query(query)]
            if select_only(&query.body) && query.ctes.iter().all(|cte| select_only(&cte.query.body)))) {
        return Err(sql(443, "A conexão de contexto de uma função CLR aceita somente SELECT."));
    }
    check_deadline(session.clr_deadline)?;
    let procedure = if command.kind == ClrCommandType::StoredProcedure {
        let parsed = parse_sql(&format!("EXEC {}", command.text))?;
        let [Statement::Exec(call)] = parsed.as_slice() else { return Err(sql(2812, "Nome inválido de procedure no contexto CLR.")); };
        if !call.args.is_empty() || call.return_var.is_some() {
            return Err(sql(2812, "Nome inválido de procedure no contexto CLR."));
        }
        let cassql_sql_parser::ExecTarget::Procedure(name) = &call.target else { return Err(sql(2812, "Nome de procedure ausente.")); };
        Some(name.full_name())
    } else { None };
    let mut declarations = Vec::new();
    let mut params = vec![(Some("@stmt".into()), SqlValue::String(command.text), false),
        (Some("@params".into()), SqlValue::Null, false)];
    let mut names = Vec::new();
    let mut return_index = None;
    for (index, parameter) in command.parameters.into_iter().enumerate() {
        let name = format!("@{}", parameter.name.trim_start_matches('@'));
        let output = parameter.direction != ClrDirection::Input;
        if parameter.direction == ClrDirection::ReturnValue { return_index = Some(index); continue; }
        let ty = parameter.db_type.map_or_else(|| parameter.value.sql_type(), |kind| {
            let scale = match (&parameter.value, kind, parameter.precision) {
                (SqlValue::Decimal { scale, .. }, ClrDbType::Decimal, 0) => *scale,
                (_, ClrDbType::Time | ClrDbType::DateTime2 | ClrDbType::DateTimeOffset, _) if parameter.scale == 0 => 7,
                _ => parameter.scale,
            };
            sql_type(kind, parameter.size, parameter.precision, scale)
        });
        let value = if parameter.direction == ClrDirection::Output { SqlValue::Null } else { checked_output(parameter.value, &ty)? };
        declarations.push(format!("{name} {}{}", eval::sql_type_to_string(&ty), if output { " OUTPUT" } else { "" }));
        params.push((Some(name.clone()), value, output));
        names.push((index, name, ty, output));
    }
    params[1].1 = SqlValue::String(declarations.join(", "));
    let previous_partial = session.partial_out.take();
    session.clr_context_depth += 1;
    if read_only { session.function_depth += 1; }
    let result = if let Some(procedure) = procedure {
        sec::in_dynamic(engine, session, false, |session| procedural::execute_procedure_call(engine, session, &procedure, &params[2..]))
    } else if read_only {
        cassql_core::det::read_only_scope(|| procedural::exec_sp_executesql(engine, session, &params))
    } else {
        procedural::exec_sp_executesql(engine, session, &params)
    };
    if read_only { session.function_depth -= 1; }
    session.clr_context_depth -= 1;
    session.partial_out = previous_partial;
    let result = result.map_err(|error| {
        let (number, _, _, message) = classify_error(&error);
        sql(number, message)
    })?;
    if let Some(error) = result.events.iter().find_map(|event| match event { ExecEvent::Error(e) if e.number != 3621 => Some(e), _ => None }) {
        return Err(sql(error.number, error.message.clone()));
    }
    let mut output = names.into_iter().filter(|(_, _, _, output)| *output).map(|(index, name, ty, _)| {
        let value = result.output_params.iter().find(|(p, _)| p.eq_ignore_ascii_case(&name)).map(|(_, value)| value.clone()).unwrap_or(SqlValue::Null);
        Ok((index, checked_output(value, &ty)?))
    }).collect::<CasResult<Vec<_>>>()?;
    if let Some(index) = return_index { output.push((index, SqlValue::I32(result.return_status.unwrap_or_default()))); }
    output.sort_by_key(|(index, _)| *index);
    let mut sets = Vec::new();
    for set in result.result_sets {
        let columns: Vec<ClrColumn> = set.columns.iter().map(|c| ClrColumn { name: c.name.clone(), db_type: db_type(&c.sql_type) }).collect();
        let rows = set.rows.into_iter().map(|row| {
            if row.len() != columns.len() { return Err(sql(6522, "Linha de contexto CLR com largura incorreta.")); }
            row.into_iter().zip(set.columns.iter().zip(&columns)).map(|(value, (declared, column))| {
                if column.db_type == ClrDbType::NVarChar && !matches!(value, SqlValue::String(_) | SqlValue::Null) {
                    return Ok(SqlValue::String(value.to_string_repr()));
                }
                if matches!((&value, &declared.sql_type), (SqlValue::DateTime(_), SqlType::DateTime | SqlType::SmallDateTime)
                    | (SqlValue::Bytes(_), SqlType::RowVersion)) {
                    return Ok(value);
                }
                coerce_input(&value, &declared.sql_type)
            }).collect::<CasResult<_>>()
        }).collect::<CasResult<_>>()?;
        sets.push(ClrResultSet { columns, rows });
    }
    Ok(ClrCommandResult { sets, rows_affected: i32::try_from(result.rows_affected).unwrap_or(i32::MAX), output })
}

pub(super) fn check_deadline(deadline: Option<Instant>) -> CasResult<()> {
    if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
        return Err(sql(6522, "Tempo limite da execução CLR excedido."));
    }
    Ok(())
}

pub(super) fn bind_procedure(engine: &Engine, session: &SessionState, db: &str, ast: &cassql_sql_parser::ExternalName,
    params: &[ParamMeta]) -> CasResult<ExternalName> {
    let types = params.iter().map(|param| routine_type(engine, db, &param.type_name)).collect::<CasResult<Vec<_>>>()?;
    let (external, inspected) = bind_image(engine, session, db, ast)?;
    let udts = udt_classes(engine, db, &external.assembly, &types)?;
    let method = member(&inspected, &external, params, &wire_types(&types)?, &udts)?;
    if !matches!(method.return_type.as_str(), "System.Void" | "System.Int32") {
        return Err(sql(6552, "O retorno de uma procedure CLR deve ser void ou int."));
    }
    engine.ensure_new_format()?;
    Ok(external)
}

pub(super) fn procedure(engine: &Engine, session: &mut SessionState, meta: &ProcedureMeta, args: Vec<SqlValue>) -> CasResult<ExecResult> {
    enabled(engine)?;
    let external = meta.external.as_ref().ok_or_else(|| sql(6506, "Procedure CLR sem método associado."))?;
    let loaded = load(engine, session, &meta.database, external)?;
    let types = meta.params.iter().map(|param| routine_type(engine, &meta.database, &param.type_name)).collect::<CasResult<Vec<_>>>()?;
    let values = args.iter().zip(&types).map(|(value, ty)| input_value(engine, session, value, ty)).collect::<CasResult<Vec<_>>>()?;
    let outputs: Vec<_> = meta.params.iter().map(|param| param.is_output).collect();
    let references = loaded.references();
    let module = loaded.module(&references);
    let spid = session.session_id;
    let deadline = session.clr_deadline;
    let mut callbacks = Context::new(engine, session, false);
    let host = engine.clr.host(&engine.data_dir)?;
    let result = host.procedure(&module, &wire_types(&types)?, &outputs, &values, &mut callbacks,
        &|| { check_deadline(deadline)?; loaded.check(engine, spid) });
    match result {
        Ok(result) => {
            callbacks.out.return_status = Some(result.return_status);
            for (index, value) in result.output {
                if matches!(&types[index], SqlType::ClrUdt(_)) {
                    callbacks.out.output_types.insert(meta.params[index].name.to_ascii_lowercase(), types[index].clone());
                }
                callbacks.out.output_params.push((meta.params[index].name.clone(), checked_output(value, &types[index])?));
            }
            Ok(callbacks.out)
        }
        Err(error) => {
            absorb_partial(callbacks.session, &mut callbacks.out);
            callbacks.session.partial_out = Some(callbacks.out);
            Err(error)
        }
    }
}

pub(super) fn scalar(engine: &Engine, session: &mut SessionState, udf: &FunctionMeta, args: Vec<SqlValue>) -> CasResult<SqlValue> {
    let (mut values, error) = scalar_rows(engine, session, udf, &[args])?;
    if let Some(error) = error { return Err(error); }
    values.pop().ok_or_else(|| sql(6522, "Função CLR não retornou um valor."))
}

fn scalar_rows(engine: &Engine, session: &mut SessionState, udf: &FunctionMeta, rows: &[Vec<SqlValue>]) -> CasResult<(Vec<SqlValue>, Option<CasError>)> {
    enabled(engine)?;
    let nulls = udf.null_on_null_input == Some(true);
    if nulls && rows.iter().all(|row| row.iter().any(SqlValue::is_null)) { return Ok((vec![SqlValue::Null; rows.len()], None)); }
    let external = udf.external.as_ref().ok_or_else(|| sql(6506, "Função CLR sem método associado."))?;
    let loaded = load(engine, session, &udf.database, external)?;
    let types = udf.params.iter().map(|param| routine_type(engine, &udf.database, &param.type_name)).collect::<CasResult<Vec<_>>>()?;
    let result = routine_type(engine, &udf.database, &udf.return_type)?;
    let return_type = clr_type(&result).ok_or_else(|| sql(6552, "Tipo de retorno CLR inválido."))?;
    let indices: Vec<_> = (0..rows.len()).filter(|&index| !(nulls && rows[index].iter().any(SqlValue::is_null))).collect();
    let mut values: Vec<Vec<_>> = indices.iter().map(|&index| rows[index].clone()).collect();
    let mut input_error = None;
    // Da esquerda para a direita, cada coluna só olha as linhas anteriores à falha já achada.
    for (column, ty) in types.iter().enumerate() {
        let end = values.len();
        for start in (0..end).step_by(CLR_BLOCK) {
            let block = start..end.min(start + CLR_BLOCK);
            if let SqlType::ClrUdt(udt) = ty {
                let mut converted: Vec<_> = values[block.clone()].iter().map(|row| row[column].clone()).collect();
                if coerce_udt_rows(engine, session, udt, &mut converted).is_ok() {
                    for (row, value) in values[block].iter_mut().zip(converted) { row[column] = value; }
                    continue;
                }
            }
            let failure = block.into_iter().find_map(|position| {
                let value = &values[position][column];
                let converted = match ty {
                    SqlType::ClrUdt(udt) => coerce_udt(engine, session, udt, value.clone()),
                    _ => coerce_input(value, ty),
                };
                match converted {
                    Ok(value) => { values[position][column] = value; None }
                    Err(error) => Some((position, error)),
                }
            });
            if let Some((position, error)) = failure {
                values.truncate(position);
                input_error = Some(error);
                break;
            }
        }
    }
    let references = loaded.references();
    let module = loaded.module(&references);
    let spid = session.session_id;
    let deadline = session.clr_deadline;
    let mut callbacks = Context::new(engine, session, true);
    let host = engine.clr.host(&engine.data_dir)?;
    let (values, managed_error) = host.scalar_batch(&module, &wire_types(&types)?, return_type, &values, external.data_access_read == Some(true), &mut callbacks,
        &|| { check_deadline(deadline)?; loaded.check(engine, spid) })?;
    let limit = indices.get(values.len()).copied().unwrap_or(rows.len());
    let mut out = vec![SqlValue::Null; limit];
    for (index, value) in indices.into_iter().zip(values) {
        match checked_output(value, &result) {
            Ok(value) => out[index] = value,
            Err(error) => { out.truncate(index); return Ok((out, Some(error))); }
        }
    }
    Ok((out, managed_error.or(input_error)))
}

pub(super) fn bind_table(engine: &Engine, session: &SessionState, db: &str, ast: &cassql_sql_parser::ExternalName,
    params: &[ParamMeta], columns: &[ColumnMeta]) -> CasResult<ExternalName> {
    let types = params.iter().map(|param| routine_type(engine, db, &param.type_name)).collect::<CasResult<Vec<_>>>()?;
    let column_types = columns.iter().map(|column| routine_type(engine, db, &column.type_name)).collect::<CasResult<Vec<_>>>()?;
    let (mut external, inspected) = bind_image(engine, session, db, ast)?;
    let udts = udt_classes(engine, db, &external.assembly, &types)?;
    let column_udts = udt_classes(engine, db, &external.assembly, &column_types)?;
    let method = member(&inspected, &external, params, &wire_types(&types)?, &udts)?;
    validate_fill(&inspected, &external, method, columns, &column_types, &column_udts)?;
    external.data_access_read = method.data_access_read.then_some(true);
    engine.ensure_new_format()?;
    Ok(external)
}

fn validate_fill(inspected: &ClrInspection, external: &ExternalName, method: &ClrMethod, columns: &[ColumnMeta],
    types: &[SqlType], udts: &[Option<String>]) -> CasResult<()> {
    let mut names = HashSet::new();
    if columns.is_empty() || columns.iter().any(|column| !names.insert(column.name.to_ascii_lowercase())) {
        return Err(sql(4506, "As colunas de retorno de uma função CLR de tabela devem ter nomes únicos."));
    }
    let columns = wire_types(types)?;
    let class = inspected.classes.iter().find(|class| class.name == external.class).unwrap();
    let mut matching = class.methods.iter().filter(|fill| fill.name == method.fill_row_method && fill.attributes & 0x17 == 0x16
        && !fill.generic && fill.return_type == "System.Void" && fill.parameters.len() == columns.len() + 1
        && !fill.parameters[0].type_name.ends_with('&') && fill.parameters[1..].iter().zip(&columns).enumerate().all(|(index, (param, ty))| {
            let udt = udts.get(index).and_then(Option::as_deref);
            param.attributes & 2 != 0 && param.type_name.strip_suffix('&').is_some_and(|name| matches_managed(*ty, udt, name))
        }));
    if matching.next().is_none() || matching.next().is_some() {
        return Err(sql(6552, "FillRowMethodName deve indicar um único método estático público com as colunas CLR declaradas."));
    }
    if matches!(method.return_type.as_str(), "System.Void" | "System.Boolean" | "System.Byte" | "System.Int16" | "System.Int32"
        | "System.Int64" | "System.Single" | "System.Double" | "System.Decimal" | "System.DateTime" | "System.Guid") {
        return Err(sql(6552, "Uma função de tabela CLR deve devolver IEnumerable."));
    }
    Ok(())
}

pub(super) fn table(engine: &Engine, session: &mut SessionState, udf: &FunctionMeta, args: &[SqlValue]) -> CasResult<ResultSet> {
    enabled(engine)?;
    if args.len() != udf.params.len() { return Err(sql(313, "Número de argumentos incorreto para a função de tabela CLR.")); }
    let external = udf.external.as_ref().ok_or_else(|| sql(6506, "Função CLR sem método associado."))?;
    let columns = udf.return_columns.iter().map(|column| Ok(TypedColumn { name: column.name.clone(), sql_type: routine_type(engine, &udf.database, &column.type_name)?,
        nullable: column.nullable })).collect::<CasResult<Vec<_>>>()?;
    if udf.null_on_null_input == Some(true) && args.iter().any(SqlValue::is_null) {
        return Ok(ResultSet { columns, rows: Vec::new() });
    }
    let loaded = load(engine, session, &udf.database, external)?;
    let types = udf.params.iter().map(|param| routine_type(engine, &udf.database, &param.type_name)).collect::<CasResult<Vec<_>>>()?;
    let values = types.iter().enumerate().map(|(index, ty)| input_value(engine, session, args.get(index).unwrap_or(&SqlValue::Null), ty))
        .collect::<CasResult<Vec<_>>>()?;
    let references = loaded.references();
    let module = loaded.module(&references);
    let spid = session.session_id;
    let deadline = session.clr_deadline;
    let mut callbacks = Context::new(engine, session, true);
    callbacks.table_types = columns.iter().map(|column| column.sql_type.clone()).collect();
    let host = engine.clr.host(&engine.data_dir)?;
    host.table(&module, &wire_types(&types)?, &wire_types(&callbacks.table_types)?, &values, external.data_access_read == Some(true), &mut callbacks,
        &|| { check_deadline(deadline)?; loaded.check(engine, spid) })?;
    Ok(ResultSet { columns, rows: callbacks.table_rows })
}

pub(super) fn batch_function<'a>(engine: &Engine, session: &SessionState, expr: &'a Expr) -> Option<(&'a Expr, FunctionMeta)> {
    use cassql_sql_parser::FunctionArg;
    let Expr::Function { name, args, over: None, distinct: false, within_group, .. } = expr else { return None };
    if !within_group.is_empty() { return None; }
    if name.parts.len() < 2 || !args.iter().all(|arg| matches!(arg, FunctionArg::Expr(
        Expr::Identifier(_) | Expr::CompoundIdentifier(_) | Expr::Literal(_) | Expr::Variable(_)))) { return None; }
    let cat = engine.catalog.lock().unwrap();
    let user = cat.get_function_in_db(name.database().unwrap_or(&session.current_db), name.schema().unwrap_or("dbo"), name.name())?;
    let external = user.external.as_ref()?;
    (user.kind == FunctionKind::Scalar && external.data_access_read != Some(true) && args.len() == user.params.len()).then(|| (expr, user.clone()))
}

pub(super) fn projection_batch_function<'a>(engine: &Engine, session: &SessionState, expr: &'a Expr) -> Option<(&'a Expr, FunctionMeta)> {
    match expr {
        Expr::Unary { expr, .. } | Expr::IsNull { expr, .. } | Expr::Cast { expr, .. } | Expr::Collate { expr, .. } => {
            projection_batch_function(engine, session, expr)
        }
        Expr::Binary { left, right, op } if !matches!(op, BinOp::And | BinOp::Or) => {
            let simple = |expr: &Expr| matches!(expr, Expr::Literal(_) | Expr::Identifier(_) | Expr::CompoundIdentifier(_) | Expr::Variable(_));
            if simple(right) { projection_batch_function(engine, session, left) }
            else if matches!(left.as_ref(), Expr::Literal(_)) { projection_batch_function(engine, session, right) }
            else { None }
        }
        _ => batch_function(engine, session, expr),
    }
}

pub(super) fn batch_values<'a>(engine: &Engine, session: &mut SessionState, plan: (&Expr, &FunctionMeta), bindings: &[ColumnBinding],
    rows: impl Iterator<Item = (&'a Vec<SqlValue>, Option<&'a HashMap<String, SqlValue>>)>, ctes: &CteMap,
    outer: Option<&RowContext<'_>>) -> CasResult<(Vec<SqlValue>, Option<CasError>)> {
    let (expr, user) = plan;
    let Expr::Function { args, .. } = expr else { unreachable!() };
    let mut values = Vec::new();
    let mut eval_error = None;
    for (row, overrides) in rows {
        ensure_not_interrupted(engine, session)?;
        let row = RowContext { columns: bindings.to_vec(), values: row.clone(), outer };
        let args = args.iter().map(|arg| match arg {
            cassql_sql_parser::FunctionArg::Expr(expr) => eval_expr(engine, session, expr, &row, ctes, overrides),
            cassql_sql_parser::FunctionArg::Star => unreachable!(),
        }).collect::<CasResult<Vec<_>>>();
        match args {
            Ok(args) => values.push(args),
            Err(error) => { eval_error = Some(error); break; }
        }
    }
    let (result, error) = if values.is_empty() { (Vec::new(), None) } else {
        local_only()?;
        sec::authorize_clr_call(engine, session, (&user.database, &user.schema, &user.name), Permission::Execute)?;
        let source_row = RowContext { columns: bindings.to_vec(), values: Vec::new(), outer };
        check_argument_types(engine, session, &source_row, args.iter().map(|arg| match arg {
            cassql_sql_parser::FunctionArg::Expr(expr) => Some(expr), _ => None,
        }), &user.database, &user.params)?;
        sec::in_module(engine, session, &user.database, &user.definition_sql, |session| scalar_rows(engine, session, user, &values))?
    };
    Ok((result, error.or(eval_error)))
}

pub(super) fn check_argument_types<'a>(engine: &Engine, session: &SessionState, row: &RowContext<'_>,
    args: impl Iterator<Item = Option<&'a Expr>>, db: &str, params: &[cassql_catalog::ParamMeta]) -> CasResult<()> {
    if !cassql_catalog::has_clr_types() { return Ok(()); }
    for (arg, param) in args.zip(params) {
        let Some(expr) = arg else { continue };
        let Some(source) = crate::eval::udt_expr_type(engine, session, row, expr)? else { continue };
        check_named_assignment(engine, db, &source, &param.type_name)?;
    }
    Ok(())
}

/// Recusa no CREATE/ALTER o `RETURN` cujo tipo em C# é conhecido sem executar; o resto fica para a chamada.
pub(super) fn check_function_returns(engine: &Engine, session: &mut SessionState, db: &str, params: &[cassql_catalog::ParamMeta],
    return_type: &str, body: &[Statement]) -> CasResult<()> {
    if !cassql_catalog::has_clr_types() { return Ok(()); }
    let mut vars = std::collections::HashMap::new();
    for param in params {
        if let Some(ty) = find_named_udt(engine, db, &param.type_name) { crate::procedural::note_clr_type(&mut vars, &param.name, &ty)?; }
    }
    let variables = std::mem::replace(&mut session.variables, vars);
    let names_db = session.names_db.replace(db.to_owned());
    let result = body.iter().try_for_each(|stmt| check_return(engine, session, db, return_type, stmt));
    session.variables = variables;
    session.names_db = names_db;
    result
}

fn check_return(engine: &Engine, session: &mut SessionState, db: &str, return_type: &str, stmt: &Statement) -> CasResult<()> {
    let mut walk = |stmt: &Statement| check_return(engine, session, db, return_type, stmt);
    match stmt {
        Statement::Block(body) => body.iter().try_for_each(walk),
        Statement::TryCatch { try_body, catch_body } => try_body.iter().chain(catch_body).try_for_each(walk),
        Statement::While { body, .. } => walk(body),
        Statement::If { then_branch, else_branch, .. } => {
            walk(then_branch)?;
            else_branch.as_deref().map_or(Ok(()), walk)
        }
        Statement::Declare { items } => {
            for item in items {
                let cassql_sql_parser::DeclareItem::Var { name, data_type: cassql_sql_parser::DataType::Custom(ty), .. } = item else { continue };
                if let Some(ty) = find_udt(engine, db, ty) { crate::procedural::note_clr_type(&mut session.variables, name, &ty)?; }
            }
            Ok(())
        }
        Statement::Return(Some(expr)) => {
            let known = match expr {
                Expr::Variable(_) | Expr::Cast { .. } | Expr::Convert { .. } => true,
                Expr::Function { name, over: None, .. } if name.parts.len() >= 2 => engine.catalog.lock().unwrap()
                    .get_function_in_db(name.database().unwrap_or(db), name.schema().unwrap_or("dbo"), name.name()).is_some(),
                _ => false,
            };
            if !known { return Ok(()); }
            let Some(source) = crate::eval::udt_expr_type(engine, session, &RowContext::empty(), expr)? else { return Ok(()) };
            check_named_assignment(engine, db, &source, return_type)
        }
        _ => Ok(()),
    }
}

pub(super) fn bind_trigger(engine: &Engine, session: &SessionState, db: &str, ast: &cassql_sql_parser::ExternalName) -> CasResult<ExternalName> {
    let (external, inspected) = bind_image(engine, session, db, ast)?;
    if member(&inspected, &external, &[], &[], &[])?.return_type != "System.Void" {
        return Err(sql(6552, "O método de um gatilho CLR deve retornar void."));
    }
    engine.ensure_new_format()?;
    Ok(external)
}

pub(super) fn trigger(engine: &Engine, session: &mut SessionState, meta: &TriggerMeta, table: &TableMeta, event: CatTriggerEvent,
    out: &mut ExecResult) -> CasResult<()> {
    enabled(engine)?;
    let external = meta.external.as_ref().ok_or_else(|| sql(6506, "Gatilho CLR sem método associado."))?;
    let loaded = load(engine, session, &meta.database, external)?;
    let references = loaded.references();
    let module = loaded.module(&references);
    let spid = session.session_id;
    let deadline = session.clr_deadline;
    let action = match event { CatTriggerEvent::Insert => ClrTriggerAction::Insert, CatTriggerEvent::Update => ClrTriggerAction::Update,
        CatTriggerEvent::Delete => ClrTriggerAction::Delete };
    let columns: Vec<_> = table.columns.iter().map(|column| event == CatTriggerEvent::Insert || event == CatTriggerEvent::Update
        && session.trigger_cols.as_ref().is_some_and(|cols| cols.contains(&column.name.to_ascii_lowercase()))).collect();
    let mut callbacks = Context::new(engine, session, false);
    let host = engine.clr.host(&engine.data_dir)?;
    let result = host.trigger(&module, action, &columns, &mut callbacks, &|| { check_deadline(deadline)?; loaded.check(engine, spid) });
    procedural::merge_exec_result(out, callbacks.out);
    result
}

fn bind_aggregate(engine: &Engine, session: &SessionState, db: &str, assembly: &str, class: &str, params: &[ParamMeta], result: &str) -> CasResult<String> {
    let ast = cassql_sql_parser::ExternalName { assembly: assembly.into(), class: class.into(), method: String::new() };
    let mut types = params.iter().map(|param| routine_type(engine, db, &param.type_name)).collect::<CasResult<Vec<_>>>()?;
    types.push(routine_type(engine, db, result).map_err(|_| sql(6552, "Retorno de agregado CLR inválido."))?);
    let (external, inspected) = bind_image(engine, session, db, &ast)?;
    let udts = udt_classes(engine, db, &external.assembly, &types)?;
    validate_aggregate(&inspected, &external, params, &types, &udts, true)?;
    Ok(external.assembly)
}

// `types` e `udts` trazem os parâmetros e, por último, o retorno.
fn validate_aggregate(inspected: &ClrInspection, external: &ExternalName, params: &[ParamMeta], types: &[SqlType],
    udts: &[Option<String>], creating: bool) -> CasResult<()> {
    let class = match inspected.classes.iter().find(|class| class.name == external.class) {
        Some(class) if class.aggregate => class,
        None if creating => return Err(sql(6556, format!("CREATE AGGREGATE falhou: tipo '{}' não encontrado no assembly '{}'.", external.class, external.assembly))),
        Some(_) if creating => return Err(sql(6255, format!("CREATE AGGREGATE falhou: falta o atributo SqlUserDefinedAggregateAttribute no tipo '{}'.", external.class))),
        _ => return Err(sql(6505, "Classe CLR com SqlUserDefinedAggregateAttribute não encontrada.")),
    };
    let mut parameters = wire_types(types)?;
    let result = parameters.pop().ok_or_else(|| sql(6552, "Retorno de agregado CLR inválido."))?;
    let result_udt = udts.get(params.len()).and_then(Option::as_deref);
    let methods = |name| class.methods.iter().filter(move |method| method.name == name && method.attributes & 0x17 == 6 && !method.generic);
    let valid = methods("Init").any(|m| m.parameters.is_empty() && m.return_type == "System.Void")
        && methods("Merge").any(|m| m.parameters.len() == 1 && m.parameters[0].type_name == class.name && m.return_type == "System.Void")
        && methods("Terminate").any(|m| m.parameters.is_empty() && matches_managed(result, result_udt, &m.return_type))
        && methods("Accumulate").filter(|m| m.return_type == "System.Void" && parameter_match(m, params, &parameters, udts)).count() == 1;
    if !valid { return Err(sql(6551, "O agregado CLR requer assinaturas compatíveis de Init, Accumulate, Merge e Terminate.")); }
    Ok(())
}

fn verify_replacement(engine: &Engine, session: &SessionState, db: &str, previous: &AssemblyMeta, new: &ClrInspection) -> CasResult<()> {
    let (functions, procedures, triggers, aggregates) = {
        let cat = engine.catalog.lock().unwrap();
        (cat.list_functions_in_db(db, None), cat.list_procedures_in_db(db, None), cat.list_triggers_in_db(db, None),
            cat.get_database(db).map(|database| database.clr_aggregates.clone()).unwrap_or_default())
    };
    let references = |external: &ExternalName| external.assembly.eq_ignore_ascii_case(&previous.name);
    let argument_types = |params: &[ParamMeta]| {
        let types = params.iter().map(|p| argument_type(&p.type_name)).collect::<CasResult<Vec<_>>>()?;
        wire_types(&types)
    };
    for function in functions {
        let Some(external) = function.external.filter(references) else { continue; };
        let method = member(new, &external, &function.params, &argument_types(&function.params)?, &[])?;
        if method.data_access_read != (external.data_access_read == Some(true)) {
            return Err(sql(6590, format!("ALTER ASSEMBLY mudaria DataAccess de '{}'.", function.name)));
        }
        if function.kind == FunctionKind::Scalar {
            if !clr_type(&argument_type(&function.return_type)?).is_some_and(|ty| matches_type(ty, &method.return_type)) {
                return Err(sql(6552, format!("ALTER ASSEMBLY mudaria o retorno de '{}'.", function.name)));
            }
        } else {
            let columns = function.return_columns.iter().map(|c| argument_type(&c.type_name)).collect::<CasResult<Vec<_>>>()?;
            validate_fill(new, &external, method, &function.return_columns, &columns, &[])?;
        }
    }
    for procedure in procedures {
        let Some(external) = procedure.external.filter(references) else { continue; };
        let method = member(new, &external, &procedure.params, &argument_types(&procedure.params)?, &[])?;
        if !matches!(method.return_type.as_str(), "System.Void" | "System.Int32") {
            return Err(sql(6552, format!("ALTER ASSEMBLY mudaria o retorno de '{}'.", procedure.name)));
        }
    }
    for trigger in triggers {
        let Some(external) = trigger.external.filter(references) else { continue; };
        if member(new, &external, &[], &[], &[])?.return_type != "System.Void" {
            return Err(sql(6552, format!("ALTER ASSEMBLY mudaria o retorno de '{}'.", trigger.name)));
        }
    }
    for aggregate in aggregates.into_iter().filter(|meta| meta.assembly.eq_ignore_ascii_case(&previous.name)) {
        let external = ExternalName { assembly: aggregate.assembly, class: aggregate.class, method: String::new(), data_access_read: None };
        let types = aggregate.params.iter().map(|param| param.type_name.as_str()).chain([aggregate.return_type.as_str()])
            .map(argument_type).collect::<CasResult<Vec<_>>>()?;
        validate_aggregate(new, &external, &aggregate.params, &types, &[], false)?;
    }
    ensure_not_interrupted(engine, session)
}

pub(super) fn find_aggregate(engine: &Engine, session: &SessionState, name: &ObjectName) -> Option<ClrAggregateMeta> {
    if name.parts.len() < 2 { return None; }
    let db = name.database().unwrap_or(&session.current_db);
    engine.catalog.lock().unwrap().get_clr_aggregate(db, name.schema().unwrap_or("dbo"), name.name()).cloned()
}

pub(super) fn aggregate_names(engine: &Engine) -> HashSet<(String, String, String)> {
    engine.catalog.lock().unwrap().clr_aggregate_names()
}

pub(super) fn reject_over() -> CasResult<()> {
    local_only()?;
    Err(sql(40517, "Agregados CLR não aceitam OVER nesta versão."))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn aggregate(engine: &Engine, session: &mut SessionState, name: &ObjectName, meta: &ClrAggregateMeta,
    args: &[cassql_sql_parser::FunctionArg], distinct: bool, bindings: &[ColumnBinding], rows: &[Vec<SqlValue>],
    ctes: &CteMap, outer: Option<&RowContext<'_>>) -> CasResult<SqlValue> {
    enabled(engine)?;
    let expressions = args.iter().map(|arg| match arg {
        cassql_sql_parser::FunctionArg::Expr(expr) => Ok(expr),
        _ => Err(sql(174, "Um agregado CLR exige argumentos explícitos.")),
    }).collect::<CasResult<Vec<_>>>()?;
    if expressions.len() != meta.params.len() { return Err(sql(174, "Número de argumentos incorreto para o agregado CLR.")); }
    let db = name.database().unwrap_or(&session.current_db).to_owned();
    sec::authorize_clr_call(engine, session, (&db, &meta.schema, &meta.name), Permission::Execute)?;
    let types = meta.params.iter().map(|parameter| routine_type(engine, &db, &parameter.type_name)).collect::<CasResult<Vec<_>>>()?;
    let result = routine_type(engine, &db, &meta.return_type)?;
    if distinct {
        for ty in &types {
            if let SqlType::ClrUdt(udt) = ty { crate::eval::check_udt_order(Some(udt), "DISTINCT")?; }
        }
    }
    let ret = clr_type(&result).ok_or_else(|| sql(6552, "Tipo de retorno inválido no agregado CLR."))?;
    let external = ExternalName { assembly: meta.assembly.clone(), class: meta.class.clone(), method: String::new(), data_access_read: None };
    let loaded = load(engine, session, &db, &external)?;
    let references = loaded.references();
    let module = loaded.module(&references);
    let host = engine.clr.host(&engine.data_dir)?;
    let spid = session.session_id;
    let deadline = session.clr_deadline;
    let cancel = || { check_deadline(deadline)?; loaded.check(engine, spid) };
    let mut input = Vec::with_capacity(rows.len());
    for row in rows {
        ensure_not_interrupted(engine, session)?;
        let ctx = RowContext { columns: bindings.to_vec(), values: row.clone(), outer };
        let args = expressions.iter().zip(&types).map(|(expr, ty)| {
            let value = eval_expr(engine, session, expr, &ctx, ctes, None)?;
            if matches!(ty, SqlType::ClrUdt(_)) { Ok(value) } else { coerce_input(&value, ty) }
        }).collect::<CasResult<Vec<_>>>()?;
        input.push(args);
    }
    for (column, ty) in types.iter().enumerate() {
        let SqlType::ClrUdt(udt) = ty else { continue };
        let mut values: Vec<_> = input.iter_mut().map(|row| std::mem::replace(&mut row[column], SqlValue::Null)).collect();
        coerce_udt_rows(engine, session, udt, &mut values)?;
        for (row, value) in input.iter_mut().zip(values) { row[column] = value; }
    }
    // A chave do DISTINCT vale sobre o valor já convertido.
    if distinct {
        let mut seen = HashSet::new();
        input.retain(|args| seen.insert(sql_value_group_key(args, session.collation)));
    }
    let mut aggregate = host.aggregate(&module, &wire_types(&types)?, ret, &cancel)?;
    aggregate.init(0, &cancel)?;
    for block in input.chunks(CLR_BLOCK) {
        aggregate.accumulate(0, block, &cancel)?;
    }
    let value = checked_output(aggregate.terminate(0, &cancel)?, &result)?;
    aggregate.finish(&cancel)?;
    Ok(value)
}
