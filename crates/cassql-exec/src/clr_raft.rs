use super::*;

#[derive(serde::Serialize, serde::Deserialize)]
pub struct Inspection {
    pub hash: Vec<u8>,
    pub metadata: ClrInspection,
}

thread_local! {
    static INSPECTIONS: std::cell::RefCell<Vec<Inspection>> = const { std::cell::RefCell::new(Vec::new()) };
}

pub fn with_inspections<T>(inspections: Vec<Inspection>, run: impl FnOnce() -> T) -> T {
    struct Restore(Vec<Inspection>);
    impl Drop for Restore {
        fn drop(&mut self) { INSPECTIONS.replace(std::mem::take(&mut self.0)); }
    }
    let _restore = Restore(INSPECTIONS.replace(inspections));
    run()
}

pub(super) fn inspection(bytes: &[u8]) -> CasResult<ClrInspection> {
    let hash = hash_image(bytes);
    INSPECTIONS.with_borrow_mut(|inspections| {
        let index = inspections.iter().position(|item| item.hash == hash)
            .ok_or_else(|| sql(40510, "Inspeção CLR ausente na entrada Raft."))?;
        Ok(inspections.remove(index).metadata)
    })
}

/// A inspeção extrai metadados da imagem, sem invocar métodos do usuário.
pub fn prepare_ddl(engine: &Engine, session: &mut SessionState, stmt: &Statement) -> CasResult<Vec<Inspection>> {
    let images = match stmt {
        Statement::Clr(command) => {
            authorize_ddl(engine, session, command)?;
            let db = session.current_db.clone();
            match command {
                ClrStmt::CreateAssembly { sources, .. } => inspect_sources(engine, session, &db, sources)?,
                ClrStmt::AlterAssembly { source: Some(source), .. } => inspect_sources(engine, session, &db, std::slice::from_ref(source))?,
                _ => Vec::new(),
            }
        }
        _ if stmt.external_name().is_some() => {
            sec::check_stmt(engine, session, stmt)?;
            let external = stmt.external_name().unwrap();
            let bytes = {
                let cat = engine.catalog.lock().unwrap();
                let entry = cat.get_database(&session.current_db).and_then(|db| assembly(db, &external.assembly))
                    .ok_or_else(|| missing_assembly(&external.assembly))?;
                read_images(&cat, &session.current_db, &[entry.id], MAX_IMAGE)?.pop().ok_or_else(|| missing_assembly(&entry.name))?
            };
            vec![inspect(engine, session, bytes)?]
        }
        _ => Vec::new(),
    };
    Ok(images.into_iter().map(|image| Inspection { hash: hash_image(&image.bytes), metadata: image.inspected }).collect())
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct Invocation {
    name: ObjectNameKey,
    kind: InvocationKind,
    fingerprint: [u8; 32],
}

type ObjectNameKey = [String; 2];

#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]
enum InvocationKind { Procedure, Scalar, Table }

fn stale() -> CasError { sql(40510, "Módulo, configuração ou confiança CLR mudou antes da confirmação Raft.") }

fn fingerprint(engine: &Engine, session: &SessionState, [schema, name]: &ObjectNameKey, kind: InvocationKind) -> CasResult<[u8; 32]> {
    let db = &session.current_db;
    let cat = engine.catalog.lock().unwrap();
    let database = cat.get_database(db).ok_or_else(stale)?;
    let (external, definition) = match kind {
        InvocationKind::Procedure => {
            let module = cat.get_procedure_in_db(db, schema, name).ok_or_else(stale)?;
            (module.external.as_ref().ok_or_else(stale)?, serde_json::to_vec(module)?)
        }
        InvocationKind::Scalar | InvocationKind::Table => {
            let module = cat.get_function_in_db(db, schema, name).filter(|module|
                (module.kind == FunctionKind::Scalar) == matches!(kind, InvocationKind::Scalar)).ok_or_else(stale)?;
            (module.external.as_ref().ok_or_else(stale)?, serde_json::to_vec(module)?)
        }
    };
    let mut images = BTreeMap::new();
    let mut queue = vec![assembly(database, &external.assembly).ok_or_else(stale)?];
    let admin = engine.admin.lock().unwrap();
    if admin.get_option("clr enabled").is_none_or(|option| option.run_value != 1) { return Err(stale()); }
    while let Some(image) = queue.pop() {
        if images.contains_key(&image.id) { continue; }
        if !admin.trusted_assemblies().iter().any(|entry| entry.hash == image.sha2_512) { return Err(stale()); }
        images.insert(image.id, image);
        for reference in &image.references {
            queue.push(database.assemblies.iter().find(|entry| simple_name(entry).eq_ignore_ascii_case(reference)).ok_or_else(stale)?);
        }
    }
    let fingerprint = cassql_core::sha256(&serde_json::to_vec(&(database.database_id, definition, images))?);
    drop(admin);
    drop(cat);
    let permission = if matches!(kind, InvocationKind::Table) { Permission::Select } else { Permission::Execute };
    sec::authorize_clr_call(engine, session, (db, schema, name), permission)?;
    Ok(fingerprint)
}

impl Invocation {
    pub fn verify(&self, engine: &Engine, session: &SessionState) -> CasResult<()> {
        if fingerprint(engine, session, &self.name, self.kind)? != self.fingerprint { return Err(stale()); }
        Ok(())
    }
}

pub fn prepare_call(engine: &Engine, session: &SessionState, stmt: &Statement) -> CasResult<Invocation> {
    let (name, kind) = match stmt {
        Statement::Exec(call) => match &call.target {
            cassql_sql_parser::ExecTarget::Procedure(name) => (name, InvocationKind::Procedure),
            _ => return Err(stale()),
        },
        Statement::Query(query) => match &query.body {
            SetExpr::Select(select) => match (select.from.as_slice(), select.projection.as_slice()) {
                ([], [SelectItem::Expr { expr: Expr::Function { name, .. }, .. }]) => (name, InvocationKind::Scalar),
                ([from], _) => match &from.relation {
                    TableFactor::TableFunction { name, .. } => (name, InvocationKind::Table),
                    _ => return Err(stale()),
                },
                _ => return Err(stale()),
            },
            _ => return Err(stale()),
        },
        _ => return Err(stale()),
    };
    let name = name.parts.clone().try_into().map_err(|_| stale())?;
    Ok(Invocation { fingerprint: fingerprint(engine, session, &name, kind)?, name, kind })
}

pub fn invoke(engine: &Engine, session: &mut SessionState, stmt: &Statement) -> CasResult<ExecResult> {
    let result = cassql_core::det::read_only_scope(|| procedural::execute_scalar_rpc(engine, session, stmt))?;
    if result.events.iter().any(|event| matches!(event, ExecEvent::Error(_))) || result.db_changed_to.is_some() {
        return Err(sql(40510, "Resultado CLR não materializável no Raft."));
    }
    if result.result_sets.iter().flat_map(|set| set.rows.iter().flatten()).chain(result.output_params.iter().map(|(_, value)| value))
        .any(|value| match value { SqlValue::F32(value) => !value.is_finite(), SqlValue::F64(value) => !value.is_finite(), _ => false }) {
        return Err(sql(6522, "O CLR devolveu número não finito."));
    }
    Ok(result)
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct InsertTarget {
    pub table: Vec<String>,
    pub columns: Vec<String>,
}

pub fn apply_result(engine: &Engine, session: &mut SessionState, result: &ExecResult, target: Option<&InsertTarget>) -> CasResult<ExecResult> {
    let Some(target) = target else { return Ok(result.clone()); };
    let mut rows = Vec::new();
    for row in result.result_sets.first().into_iter().flat_map(|set| &set.rows) {
        if !target.columns.is_empty() && target.columns.len() != row.len() {
            return Err(sql(213, "O resultado CLR não corresponde às colunas do INSERT."));
        }
        let mut expressions = Vec::with_capacity(row.len());
        for value in row {
            let key = format!("@raft_clr_{}", session.variables.len());
            session.variables.insert(key.clone(), value.clone());
            expressions.push(Expr::Variable(key));
        }
        rows.push(expressions);
    }
    let stmt = Statement::Insert { ctes: Vec::new(), table: ObjectName { parts: target.table.clone() },
        columns: target.columns.clone(), output: None, source: InsertSource::Values(rows) };
    procedural::validate_raft_dml_in_database(engine, &stmt, &session.current_db)?;
    procedural::execute_scalar_rpc(engine, session, &stmt)
}
