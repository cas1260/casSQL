use cassql_catalog::{is_system_view, query_system_view, CatalogManager, ColumnMeta, TableMeta};
use cassql_core::{CasError, CasResult, det};
use cassql_sql_parser::{
    parse_sql, AssignOp, BinOp, DataType, Expr, FunctionArg, GroupByExpr, InsertSource, Join,
    JoinType, Literal, MaxOrLen, ObjectName, OffsetFetch, OrderByExpr, Query, Select, SelectItem,
    SetExpr, SetOperator, Statement, TableFactor, TableWithJoins, TopClause, UnaryOp,
};
use cassql_types::{higher_precedence, SqlType, SqlValue};
use std::collections::{HashMap, HashSet};

// ============================================================================
// Public Bound Representation Types
// ============================================================================

/// A resolved column with its canonical name, originating table alias, and SQL Server type.
#[derive(Debug, Clone, PartialEq)]
pub struct BoundColumn {
    pub name: String,
    pub table_alias: Option<String>,
    pub data_type: SqlType,
    pub nullable: bool,
    pub is_pk: bool,
    pub is_identity: bool,
    pub is_computed: bool,
    pub has_default: bool,
    pub ordinal: usize,
}

impl BoundColumn {
    pub fn from_catalog_meta(meta: &ColumnMeta, table_alias: Option<String>, ordinal: usize) -> Self {
        Self {
            name: meta.name.clone(),
            table_alias,
            data_type: meta.sql_type(parse_sql_type),
            nullable: meta.nullable,
            is_pk: meta.is_pk,
            is_identity: meta.is_identity,
            is_computed: meta.computed_expr.is_some(),
            has_default: meta.default_expr.is_some(),
            ordinal,
        }
    }
}

/// A resolved table, view, CTE, derived table, or system catalog view in a query scope.
#[derive(Debug, Clone, PartialEq)]
pub struct BoundTableRef {
    pub schema: String,
    pub name: String,
    pub alias: Option<String>,
    pub columns: Vec<BoundColumn>,
    pub is_system_view: bool,
}

impl BoundTableRef {
    /// The exposed name used to qualify columns from this table reference.
    pub fn effective_name(&self) -> &str {
        self.alias.as_deref().unwrap_or(&self.name)
    }

    /// Checks whether a multi-part column qualifier (e.g. `["u"]`, `["dbo", "Users"]`) matches this table reference.
    pub fn matches_qualifier(&self, qualifier: &[String]) -> bool {
        match qualifier.len() {
            1 => {
                let q = &qualifier[0];
                if let Some(ref alias) = self.alias {
                    alias.eq_ignore_ascii_case(q)
                } else {
                    self.name.eq_ignore_ascii_case(q)
                }
            }
            2 => {
                if self.alias.is_some() {
                    false
                } else {
                    self.schema.eq_ignore_ascii_case(&qualifier[0])
                        && self.name.eq_ignore_ascii_case(&qualifier[1])
                }
            }
            3 => {
                if self.alias.is_some() {
                    false
                } else {
                    self.schema.eq_ignore_ascii_case(&qualifier[1])
                        && self.name.eq_ignore_ascii_case(&qualifier[2])
                }
            }
            _ => false,
        }
    }

    /// Case-insensitive column lookup on this table reference.
    pub fn find_column(&self, col_name: &str) -> Option<&BoundColumn> {
        self.columns
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(col_name))
    }
}

/// A single bound projection item after wildcard expansion and type inference.
#[derive(Debug, Clone, PartialEq)]
pub struct BoundSelectItem {
    pub expr: Expr,
    pub alias: String,
    pub data_type: SqlType,
    pub nullable: bool,
    pub source_table: Option<String>,
    pub source_column: Option<String>,
}

/// A semantically bound `SELECT` clause.
#[derive(Debug, Clone, PartialEq)]
pub struct BoundSelect {
    pub distinct: bool,
    pub top: Option<TopClause>,
    pub items: Vec<BoundSelectItem>,
    pub from: Vec<BoundTableRef>,
    pub where_clause: Option<Expr>,
    pub group_by: Vec<Expr>,
    pub having: Option<Expr>,
}

impl BoundSelect {
    pub fn output_columns(&self) -> Vec<BoundColumn> {
        self.items
            .iter()
            .enumerate()
            .map(|(idx, item)| BoundColumn {
                name: item.alias.clone(),
                table_alias: item.source_table.clone(),
                data_type: item.data_type.clone(),
                nullable: item.nullable,
                is_pk: false,
                is_identity: false,
                is_computed: false,
                has_default: false,
                ordinal: idx,
            })
            .collect()
    }
}

/// A semantically bound set expression (`SELECT`, `UNION`, `VALUES`, parenthesized `Query`).
#[derive(Debug, Clone, PartialEq)]
pub enum BoundSetExpr {
    Select(Box<BoundSelect>),
    Query(Box<BoundQuery>),
    SetOperation {
        op: SetOperator,
        left: Box<BoundSetExpr>,
        right: Box<BoundSetExpr>,
    },
    Values {
        rows: Vec<Vec<Expr>>,
        types: Vec<SqlType>,
    },
}

/// A semantically bound `Query` (CTEs + body + ORDER BY + OFFSET/FETCH).
#[derive(Debug, Clone, PartialEq)]
pub struct BoundQuery {
    pub ctes: Vec<(String, Box<BoundQuery>)>,
    pub body: BoundSetExpr,
    pub output_columns: Vec<BoundColumn>,
    pub order_by: Vec<OrderByExpr>,
    pub offset_fetch: Option<OffsetFetch>,
}

/// A semantically bound `INSERT` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct BoundInsert {
    pub table: BoundTableRef,
    pub target_columns: Vec<BoundColumn>,
    pub source: InsertSource,
    pub bound_source_query: Option<Box<BoundQuery>>,
}

/// A semantically bound `UPDATE` SET assignment.
#[derive(Debug, Clone, PartialEq)]
pub struct BoundAssignment {
    pub column: BoundColumn,
    pub op: AssignOp,
    pub value: Expr,
    pub value_type: SqlType,
}

/// A semantically bound `UPDATE` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct BoundUpdate {
    pub target: BoundTableRef,
    pub from: Vec<BoundTableRef>,
    pub assignments: Vec<BoundAssignment>,
    pub where_clause: Option<Expr>,
}

/// A semantically bound `DELETE` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct BoundDelete {
    pub target: BoundTableRef,
    pub from: Vec<BoundTableRef>,
    pub where_clause: Option<Expr>,
}

#[allow(clippy::large_enum_variant)]
/// Top-level bound statement produced by [`Binder::bind_statement`].
#[derive(Debug, Clone, PartialEq)]
pub enum BoundStatement {
    Query(Box<BoundQuery>),
    Insert(BoundInsert),
    Update(BoundUpdate),
    Delete(BoundDelete),
    PassThrough(Statement),
}

// ============================================================================
// BindContext (Scope Tracking)
// ============================================================================

/// Lexical scope holding visible tables, CTEs, local variables, and optional outer-query tables.
#[derive(Debug, Clone, Default)]
pub struct BindContext {
    pub tables: Vec<BoundTableRef>,
    pub ctes: HashMap<String, Vec<BoundColumn>>,
    pub variables: HashMap<String, SqlType>,
    pub outer_tables: Vec<BoundTableRef>,
    pub select_aliases: HashMap<String, SqlType>,
    pub outer_scope_ends: Vec<usize>,
}

impl BindContext {
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a child context for a subquery, preserving CTEs, variables, and outer tables for correlation.
    pub fn child_for_subquery(&self) -> Self {
        let mut outer = self.outer_tables.clone();
        outer.extend(self.tables.clone());
        let mut outer_scope_ends = self.outer_scope_ends.clone();
        outer_scope_ends.push(outer.len());
        Self {
            tables: Vec::new(),
            ctes: self.ctes.clone(),
            variables: self.variables.clone(),
            outer_tables: outer,
            select_aliases: HashMap::new(),
            outer_scope_ends,
        }
    }

    pub fn add_table(&mut self, table: BoundTableRef) {
        self.tables.push(table);
    }

    pub fn push_outer_scope(&mut self, tables: Vec<BoundTableRef>) {
        self.outer_tables.extend(tables);
        self.outer_scope_ends.push(self.outer_tables.len());
    }

    pub fn add_cte(&mut self, name: impl Into<String>, columns: Vec<BoundColumn>) {
        self.ctes.insert(name.into().to_ascii_lowercase(), columns);
    }

    pub fn get_cte(&self, name: &str) -> Option<&Vec<BoundColumn>> {
        self.ctes.get(&name.to_ascii_lowercase())
    }

    pub fn declare_variable(&mut self, name: impl Into<String>, ty: SqlType) {
        self.variables.insert(name.into().to_ascii_lowercase(), ty);
    }

    pub fn get_variable(&self, name: &str) -> Option<&SqlType> {
        self.variables.get(&name.to_ascii_lowercase())
    }

    /// Resolves a column reference (optionally qualified) against the tables in scope.
    ///
    /// - Returns SQL error `209` if an unqualified (or matching) column name is ambiguous.
    /// - Returns SQL error `207` if the column name does not exist.
    pub fn resolve_column(
        &self,
        qualifier: Option<&[String]>,
        col_name: &str,
    ) -> CasResult<(BoundColumn, String)> {
        if let Some(qual) = qualifier {
            // Try current scope first, then outer scope for correlated subqueries.
            if let Some(res) = Self::resolve_qualified_in(&self.tables, qual, col_name)? {
                return Ok(res);
            }
            for scope in self.outer_scopes() {
                if let Some(res) = Self::resolve_qualified_in(scope, qual, col_name)? {
                    return Ok(res);
                }
            }
            return Err(sql_error_207(&format!("{}.{}", qual.join("."), col_name)));
        }

        // Unqualified lookup in current scope.
        let mut matches: Vec<(&BoundTableRef, &BoundColumn)> = Vec::new();
        for tbl in &self.tables {
            if let Some(col) = tbl.find_column(col_name) {
                matches.push((tbl, col));
            }
        }
        if matches.len() == 1 {
            let (tbl, col) = matches[0];
            return Ok((col.clone(), tbl.effective_name().to_string()));
        }
        if matches.len() > 1 {
            return Err(sql_error_209(col_name));
        }

        // Fallback to outer scope (correlated subquery).
        for scope in self.outer_scopes() {
            let mut found = scope.iter().filter_map(|tbl| tbl.find_column(col_name).map(|col| (tbl, col)));
            if let Some((tbl, col)) = found.next() {
                if found.next().is_some() {
                    return Err(sql_error_209(col_name));
                }
                return Ok((col.clone(), tbl.effective_name().to_string()));
            }
        }

        // Fallback to SELECT aliases (used during ORDER BY binding).
        if let Some(ty) = self.select_aliases.get(&col_name.to_ascii_lowercase()) {
            return Ok((
                BoundColumn {
                    name: col_name.to_string(),
                    table_alias: None,
                    data_type: ty.clone(),
                    nullable: true,
                    is_pk: false,
                    is_identity: false,
                    is_computed: false,
                    has_default: false,
                    ordinal: 0,
                },
                String::new(),
            ));
        }

        Err(sql_error_207(col_name))
    }

    fn outer_scopes(&self) -> impl Iterator<Item = &[BoundTableRef]> {
        let mut end = self.outer_tables.len();
        self.outer_scope_ends.iter().rev().copied().chain(std::iter::once(0)).map(move |start| {
            let start = start.min(end);
            let scope = &self.outer_tables[start..end];
            end = start;
            scope
        })
    }

    fn resolve_qualified_in(
        tables: &[BoundTableRef],
        qualifier: &[String],
        col_name: &str,
    ) -> CasResult<Option<(BoundColumn, String)>> {
        let matching_tables: Vec<&BoundTableRef> = tables
            .iter()
            .filter(|t| t.matches_qualifier(qualifier))
            .collect();

        if matching_tables.is_empty() {
            return Ok(None);
        }

        let mut col_matches: Vec<(&BoundTableRef, &BoundColumn)> = Vec::new();
        for tbl in &matching_tables {
            if let Some(col) = tbl.find_column(col_name) {
                col_matches.push((tbl, col));
            }
        }

        match col_matches.len() {
            0 => Err(sql_error_207(col_name)),
            1 => {
                let (tbl, col) = col_matches[0];
                Ok(Some((col.clone(), tbl.effective_name().to_string())))
            }
            _ => Err(sql_error_209(col_name)),
        }
    }

    /// Expands `*` (qualifier = `None`) or `t.*` / `dbo.t.*` into concrete bound select items.
    pub fn expand_wildcard(&self, qualifier: Option<&[String]>) -> CasResult<Vec<BoundSelectItem>> {
        let mut items = Vec::new();
        match qualifier {
            None => {
                if self.tables.is_empty() {
                    return Err(CasError::Sql {
                        number: 102,
                        message: "Cannot use '*' without a FROM clause.".to_string(),
                    });
                }
                for tbl in &self.tables {
                    let eff = tbl.effective_name().to_string();
                    for col in &tbl.columns {
                        items.push(BoundSelectItem {
                            expr: Expr::CompoundIdentifier(vec![eff.clone(), col.name.clone()]),
                            alias: col.name.clone(),
                            data_type: col.data_type.clone(),
                            nullable: col.nullable,
                            source_table: Some(eff.clone()),
                            source_column: Some(col.name.clone()),
                        });
                    }
                }
            }
            Some(qual) => {
                let matching: Vec<&BoundTableRef> = self
                    .tables
                    .iter()
                    .filter(|t| t.matches_qualifier(qual))
                    .collect();
                if matching.is_empty() {
                    return Err(sql_error_208(&qual.join(".")));
                }
                for tbl in matching {
                    let eff = tbl.effective_name().to_string();
                    for col in &tbl.columns {
                        items.push(BoundSelectItem {
                            expr: Expr::CompoundIdentifier(vec![eff.clone(), col.name.clone()]),
                            alias: col.name.clone(),
                            data_type: col.data_type.clone(),
                            nullable: col.nullable,
                            source_table: Some(eff.clone()),
                            source_column: Some(col.name.clone()),
                        });
                    }
                }
            }
        }
        Ok(items)
    }
}

// ============================================================================
// SQL Server Error Helpers
// ============================================================================

fn sql_error_207(col: &str) -> CasError {
    CasError::Sql {
        number: 207,
        message: format!("Invalid column name '{}'.", col),
    }
}

fn sql_error_208(obj: &str) -> CasError {
    CasError::Sql {
        number: 208,
        message: format!("Invalid object name '{}'.", obj),
    }
}

fn sql_error_209(col: &str) -> CasError {
    CasError::Sql {
        number: 209,
        message: format!("Ambiguous column name '{}'.", col),
    }
}

fn sql_error_147() -> CasError {
    CasError::Sql {
        number: 147,
        message: "An aggregate may not appear in the WHERE clause unless it is in a subquery contained in a HAVING clause or a select list.".to_string(),
    }
}

fn sql_error_213() -> CasError {
    CasError::Sql {
        number: 213,
        message: "Column name or number of supplied values does not match table definition."
            .to_string(),
    }
}

fn sql_error_264(col: &str) -> CasError {
    CasError::Sql {
        number: 264,
        message: format!(
            "The column name '{}' is specified more than once in the SET clause or column list of an INSERT.",
            col
        ),
    }
}

fn sql_error_271(col: &str) -> CasError {
    CasError::Sql {
        number: 271,
        message: format!(
            "The column '{}' cannot be modified because it is either a computed column or is the result of a UNION operator.",
            col
        ),
    }
}

fn sql_error_8120(col: &str) -> CasError {
    CasError::Sql {
        number: 8120,
        message: format!(
            "Column '{}' is invalid in the select list because it is not contained in either an aggregate function or the GROUP BY clause.",
            col
        ),
    }
}

// ============================================================================
// Type Conversion Helpers
// ============================================================================

/// Converts a catalog SQL type declaration string (e.g. `"varchar(50)"`, `"decimal(18, 2)"`)
/// into a strongly typed [`SqlType`].
pub fn parse_sql_type(type_name: &str) -> SqlType {
    let trimmed = type_name.trim();
    let lower = trimmed.to_ascii_lowercase();
    let (base, params) = match lower.find('(') {
        Some(idx) => {
            let b = lower[..idx].trim();
            let rest = lower[idx + 1..].trim_end_matches(')').trim();
            (b, Some(rest))
        }
        None => (lower.as_str(), None),
    };

    match base {
        "bit" => SqlType::Bit,
        "tinyint" => SqlType::TinyInt,
        "smallint" => SqlType::SmallInt,
        "int" | "integer" => SqlType::Int,
        "bigint" => SqlType::BigInt,
        "money" => SqlType::Money,
        "smallmoney" => SqlType::SmallMoney,
        "real" => SqlType::Real,
        "float" => {
            let n = params.and_then(|p| p.parse::<u8>().ok()).unwrap_or(53);
            SqlType::Float { n }
        }
        "decimal" | "dec" => {
            let (p, s) = parse_prec_scale(params);
            SqlType::Decimal {
                precision: p,
                scale: s,
            }
        }
        "numeric" => {
            let (p, s) = parse_prec_scale(params);
            SqlType::Numeric {
                precision: p,
                scale: s,
            }
        }
        "char" => {
            let len = params.and_then(|p| p.parse::<usize>().ok()).unwrap_or(1);
            SqlType::Char { len }
        }
        "varchar" | "text" => {
            let max = match params {
                Some("max") | None => None,
                Some(n) => n.parse::<usize>().ok(),
            };
            SqlType::VarChar { max }
        }
        "nchar" => {
            let len = params.and_then(|p| p.parse::<usize>().ok()).unwrap_or(1);
            SqlType::NChar { len }
        }
        "nvarchar" | "ntext" => {
            let max = match params {
                Some("max") | None => None,
                Some(n) => n.parse::<usize>().ok(),
            };
            SqlType::NVarChar { max }
        }
        "binary" => {
            let len = params.and_then(|p| p.parse::<usize>().ok()).unwrap_or(1);
            SqlType::Binary { len }
        }
        "varbinary" | "image" => {
            let max = match params {
                Some("max") | None => None,
                Some(n) => n.parse::<usize>().ok(),
            };
            SqlType::VarBinary { max }
        }
        "date" => SqlType::Date,
        "time" => {
            let scale = params.and_then(|p| p.parse::<u8>().ok()).unwrap_or(7);
            SqlType::Time { scale }
        }
        "datetime" => SqlType::DateTime,
        "smalldatetime" => SqlType::SmallDateTime,
        "datetime2" => {
            let scale = params.and_then(|p| p.parse::<u8>().ok()).unwrap_or(7);
            SqlType::DateTime2 { scale }
        }
        "datetimeoffset" => {
            let scale = params.and_then(|p| p.parse::<u8>().ok()).unwrap_or(7);
            SqlType::DateTimeOffset { scale }
        }
        "uniqueidentifier" => SqlType::UniqueIdentifier,
        "xml" => SqlType::Xml,
        "rowversion" | "timestamp" => SqlType::RowVersion,
        "sql_variant" => SqlType::SqlVariant,
        "vector" => SqlType::Vector {
            dims: params.and_then(|p| p.split(',').next()).and_then(|p| p.trim().parse().ok()).unwrap_or(0),
        },
        other => SqlType::from_name(other).unwrap_or(SqlType::NVarChar { max: None }),
    }
}

fn parse_prec_scale(params: Option<&str>) -> (u8, u8) {
    if let Some(pstr) = params {
        let mut parts = pstr.split(',');
        let p = parts
            .next()
            .and_then(|s| s.trim().parse::<u8>().ok())
            .unwrap_or(18);
        let s = parts
            .next()
            .and_then(|s| s.trim().parse::<u8>().ok())
            .unwrap_or(0);
        (p, s)
    } else {
        (18, 0)
    }
}

/// Converts a parsed AST [`DataType`] into a runtime [`SqlType`].
pub fn ast_data_type_to_sql_type(dt: &DataType) -> SqlType {
    match dt {
        DataType::TinyInt => SqlType::TinyInt,
        DataType::SmallInt => SqlType::SmallInt,
        DataType::Int => SqlType::Int,
        DataType::BigInt => SqlType::BigInt,
        DataType::Bit => SqlType::Bit,
        DataType::Decimal(p, s) => SqlType::Decimal {
            precision: p.unwrap_or(18),
            scale: s.unwrap_or(0),
        },
        DataType::Numeric(p, s) => SqlType::Numeric {
            precision: p.unwrap_or(18),
            scale: s.unwrap_or(0),
        },
        DataType::Money => SqlType::Money,
        DataType::SmallMoney => SqlType::SmallMoney,
        DataType::Float(n) => SqlType::Float { n: n.unwrap_or(53) },
        DataType::Real => SqlType::Real,
        DataType::Char(len) => SqlType::Char {
            len: len.unwrap_or(1),
        },
        DataType::Varchar(max_or_len) => SqlType::VarChar {
            max: match max_or_len {
                Some(MaxOrLen::Len(n)) => Some(*n),
                Some(MaxOrLen::Max) | None => None,
            },
        },
        DataType::NChar(len) => SqlType::NChar {
            len: len.unwrap_or(1),
        },
        DataType::NVarchar(max_or_len) => SqlType::NVarChar {
            max: match max_or_len {
                Some(MaxOrLen::Len(n)) => Some(*n),
                Some(MaxOrLen::Max) | None => None,
            },
        },
        DataType::Binary(len) => SqlType::Binary {
            len: len.unwrap_or(1),
        },
        DataType::VarBinary(max_or_len) => SqlType::VarBinary {
            max: match max_or_len {
                Some(MaxOrLen::Len(n)) => Some(*n),
                Some(MaxOrLen::Max) | None => None,
            },
        },
        DataType::Text => SqlType::VarChar { max: None },
        DataType::NText => SqlType::NVarChar { max: None },
        DataType::Image => SqlType::VarBinary { max: None },
        DataType::Date => SqlType::Date,
        DataType::Time(s) => SqlType::Time {
            scale: s.unwrap_or(7),
        },
        DataType::DateTime => SqlType::DateTime,
        DataType::DateTime2(s) => SqlType::DateTime2 {
            scale: s.unwrap_or(7),
        },
        DataType::SmallDateTime => SqlType::SmallDateTime,
        DataType::DateTimeOffset(s) => SqlType::DateTimeOffset {
            scale: s.unwrap_or(7),
        },
        DataType::UniqueIdentifier => SqlType::UniqueIdentifier,
        DataType::Xml => SqlType::Xml,
        DataType::SqlVariant => SqlType::SqlVariant,
        DataType::RowVersion | DataType::Timestamp => SqlType::RowVersion,
        DataType::Custom(obj) => parse_sql_type(obj.name()),
    }
}

fn is_character_sql_type(ty: &SqlType) -> bool {
    matches!(
        ty,
        SqlType::Char { .. }
            | SqlType::VarChar { .. }
            | SqlType::NChar { .. }
            | SqlType::NVarChar { .. }
    )
}

fn is_unicode_sql_type(ty: &SqlType) -> bool {
    matches!(ty, SqlType::NChar { .. } | SqlType::NVarChar { .. })
}

fn is_aggregate_function_name(name: &str) -> bool {
    matches!(
        name.to_ascii_uppercase().as_str(),
        "COUNT"
            | "COUNT_BIG"
            | "SUM"
            | "AVG"
            | "MIN"
            | "MAX"
            | "STDEV"
            | "STDEVP"
            | "VAR"
            | "VARP"
            | "STRING_AGG"
            | "CHECKSUM_AGG"
            | "GROUPING"
            | "GROUPING_ID"
            | "APPROX_COUNT_DISTINCT"
            | "PRODUCT"
            | "JSON_OBJECTAGG"
            | "JSON_ARRAYAGG"
    )
}

// ============================================================================
// Binder
// ============================================================================

/// Semantic analyzer and query binder backed by a [`CatalogManager`].
pub struct Binder<'a> {
    catalog: &'a CatalogManager,
    current_db: String,
    view_depth: u8,
    /// A última dedução passou por algo de tipo desconhecido; `NULL` literal não conta.
    unknown: std::cell::Cell<bool>,
    /// Dentro de uma divisão, o literal ao lado de um `decimal` vale pelos próprios dígitos.
    literal_digits: std::cell::Cell<bool>,
}

impl<'a> Binder<'a> {
    pub fn new(catalog: &'a CatalogManager, current_db: impl Into<String>) -> Self {
        Self {
            catalog,
            current_db: current_db.into(),
            view_depth: 0,
            unknown: Default::default(),
            literal_digits: Default::default(),
        }
    }

    pub fn catalog(&self) -> &'a CatalogManager {
        self.catalog
    }

    pub fn current_db(&self) -> &str {
        &self.current_db
    }

    /// Binds a top-level SQL [`Statement`].
    pub fn bind_statement(&self, stmt: &Statement) -> CasResult<BoundStatement> {
        let mut ctx = BindContext::new();
        self.bind_statement_with_context(stmt, &mut ctx)
    }

    /// Binds a top-level SQL [`Statement`] using an existing [`BindContext`] (e.g., with declared variables).
    pub fn bind_statement_with_context(
        &self,
        stmt: &Statement,
        ctx: &mut BindContext,
    ) -> CasResult<BoundStatement> {
        match stmt {
            Statement::Query(query) => {
                let bound = self.bind_query_with_context(query, ctx)?;
                Ok(BoundStatement::Query(Box::new(bound)))
            }
            Statement::Insert {
                ctes,
                table,
                columns,
                output: _,
                source,
            } => {
                let mut insert_ctx = ctx.clone();
                for cte in ctes {
                    let bound_cte = self.bind_cte(cte, &insert_ctx)?;
                    insert_ctx.add_cte(&cte.name, bound_cte.output_columns.clone());
                }
                let bound = self.bind_insert(table, columns, source, &insert_ctx)?;
                Ok(BoundStatement::Insert(bound))
            }
            Statement::Update {
                ctes,
                target,
                assignments,
                from,
                where_clause,
                ..
            } => {
                let mut upd_ctx = ctx.clone();
                for cte in ctes {
                    let bound_cte = self.bind_cte(cte, &upd_ctx)?;
                    upd_ctx.add_cte(&cte.name, bound_cte.output_columns.clone());
                }
                let bound = self.bind_update(target, assignments, from, where_clause.as_ref(), &upd_ctx)?;
                Ok(BoundStatement::Update(bound))
            }
            Statement::Delete {
                ctes,
                target,
                from,
                where_clause,
                ..
            } => {
                let mut del_ctx = ctx.clone();
                for cte in ctes {
                    let bound_cte = self.bind_cte(cte, &del_ctx)?;
                    del_ctx.add_cte(&cte.name, bound_cte.output_columns.clone());
                }
                let bound = self.bind_delete(target, from, where_clause.as_ref(), &del_ctx)?;
                Ok(BoundStatement::Delete(bound))
            }
            Statement::Declare { items } => {
                for item in items {
                    if let cassql_sql_parser::DeclareItem::Var {
                        name,
                        data_type,
                        default,
                    } = item
                    {
                        if let Some(expr) = default {
                            self.infer_expr_type(expr, ctx)?;
                        }
                        ctx.declare_variable(name, ast_data_type_to_sql_type(data_type));
                    }
                }
                Ok(BoundStatement::PassThrough(stmt.clone()))
            }
            other => Ok(BoundStatement::PassThrough(other.clone())),
        }
    }

    /// Binds a [`Query`] in a fresh [`BindContext`].
    pub fn bind_query(&self, query: &Query) -> CasResult<BoundQuery> {
        let ctx = BindContext::new();
        self.bind_query_with_context(query, &ctx)
    }

    /// Binds a [`Query`] using an existing outer/parent [`BindContext`].
    pub fn bind_query_with_context(
        &self,
        query: &Query,
        parent_ctx: &BindContext,
    ) -> CasResult<BoundQuery> {
        let mut ctx = parent_ctx.child_for_subquery();
        // If parent has no tables, keep outer_tables empty.
        let mut bound_ctes = Vec::with_capacity(query.ctes.len());

        for cte in &query.ctes {
            let bound_cte = self.bind_cte(cte, &ctx)?;
            ctx.add_cte(&cte.name, bound_cte.output_columns.clone());
            bound_ctes.push((cte.name.clone(), Box::new(bound_cte)));
        }

        let (body, output_columns, order_scope) = self.bind_set_expr(&query.body, &ctx)?;

        // Bind ORDER BY expressions against the query's output scope & aliases.
        if !query.order_by.is_empty() {
            let mut order_ctx = order_scope;
            for col in &output_columns {
                order_ctx
                    .select_aliases
                    .insert(col.name.to_ascii_lowercase(), col.data_type.clone());
            }
            for ob in &query.order_by {
                // Allow 1-based ordinal positions like `ORDER BY 1`
                if let Expr::Literal(Literal::Int(pos)) = ob.expr {
                    if pos < 1 || (pos as usize) > output_columns.len() {
                        return Err(CasError::Sql {
                            number: 108,
                            message: format!(
                                "The ORDER BY position number {} is out of range of the number of items in the select list.",
                                pos
                            ),
                        });
                    }
                } else {
                    self.infer_expr_type(&ob.expr, &order_ctx)?;
                }
            }
        }

        if let Some(ref of) = query.offset_fetch {
            self.infer_expr_type(&of.offset, &ctx)?;
            if let Some(ref fetch) = of.fetch {
                self.infer_expr_type(fetch, &ctx)?;
            }
        }

        Ok(BoundQuery {
            ctes: bound_ctes,
            body,
            output_columns,
            order_by: query.order_by.clone(),
            offset_fetch: query.offset_fetch.clone(),
        })
    }

    fn bind_cte(
        &self,
        cte: &cassql_sql_parser::Cte,
        parent_ctx: &BindContext,
    ) -> CasResult<BoundQuery> {
        // Support recursive CTEs (`anchor UNION ALL recursive`) by binding anchor first.
        let mut bound = if let SetExpr::SetOperation { op, left, right } = &cte.query.body {
            let mut anchor_ctx = parent_ctx.clone();
            let (bound_left, mut anchor_cols, _) = self.bind_set_expr(left, &anchor_ctx)?;
            if !cte.columns.is_empty() {
                if cte.columns.len() != anchor_cols.len() {
                    return Err(CasError::Sql {
                        number: 8158,
                        message: format!(
                            "'{}' has more or fewer columns than were specified in the column list.",
                            cte.name
                        ),
                    });
                }
                for (col, alias) in anchor_cols.iter_mut().zip(cte.columns.iter()) {
                    col.name = alias.clone();
                }
            }
            anchor_ctx.add_cte(&cte.name, anchor_cols.clone());
            let (bound_right, right_cols, _) = self.bind_set_expr(right, &anchor_ctx)?;
            if anchor_cols.len() != right_cols.len() {
                return Err(CasError::Sql {
                    number: 205,
                    message: "All queries combined using a UNION, INTERSECT or EXCEPT operator must have an equal number of expressions in their target lists.".to_string(),
                });
            }
            for (left, right) in anchor_cols.iter_mut().zip(&right_cols) {
                left.data_type = merge_result_types(&left.data_type, &right.data_type);
                left.nullable |= right.nullable;
            }
            BoundQuery {
                ctes: Vec::new(),
                body: BoundSetExpr::SetOperation {
                    op: *op,
                    left: Box::new(bound_left),
                    right: Box::new(bound_right),
                },
                output_columns: anchor_cols,
                order_by: cte.query.order_by.clone(),
                offset_fetch: cte.query.offset_fetch.clone(),
            }
        } else {
            self.bind_query_with_context(&cte.query, parent_ctx)?
        };

        if !cte.columns.is_empty() {
            if cte.columns.len() != bound.output_columns.len() {
                return Err(CasError::Sql {
                    number: 8158,
                    message: format!(
                        "'{}' has more or fewer columns than were specified in the column list.",
                        cte.name
                    ),
                });
            }
            for (col, alias) in bound.output_columns.iter_mut().zip(cte.columns.iter()) {
                col.name = alias.clone();
            }
        }
        Ok(bound)
    }

    fn bind_set_expr(
        &self,
        set_expr: &SetExpr,
        parent_ctx: &BindContext,
    ) -> CasResult<(BoundSetExpr, Vec<BoundColumn>, BindContext)> {
        match set_expr {
            SetExpr::Select(sel) => {
                let (bound_sel, scope) = self.bind_select(sel, parent_ctx)?;
                let cols = bound_sel.output_columns();
                Ok((BoundSetExpr::Select(Box::new(bound_sel)), cols, scope))
            }
            SetExpr::Query(q) => {
                let bound_q = self.bind_query_with_context(q, parent_ctx)?;
                let cols = bound_q.output_columns.clone();
                Ok((BoundSetExpr::Query(Box::new(bound_q)), cols, parent_ctx.clone()))
            }
            SetExpr::SetOperation { op, left, right } => {
                let (bl, lcols, lscope) = self.bind_set_expr(left, parent_ctx)?;
                let (br, rcols, _) = self.bind_set_expr(right, parent_ctx)?;
                if lcols.len() != rcols.len() {
                    return Err(CasError::Sql {
                        number: 205,
                        message: "All queries combined using a UNION, INTERSECT or EXCEPT operator must have an equal number of expressions in their target lists.".to_string(),
                    });
                }
                let merged_cols: Vec<BoundColumn> = lcols
                    .into_iter()
                    .zip(rcols.iter())
                    .map(|(mut lc, rc)| {
                        lc.data_type = merge_result_types(&lc.data_type, &rc.data_type);
                        lc.nullable = lc.nullable || rc.nullable;
                        lc
                    })
                    .collect();
                Ok((
                    BoundSetExpr::SetOperation {
                        op: *op,
                        left: Box::new(bl),
                        right: Box::new(br),
                    },
                    merged_cols,
                    lscope,
                ))
            }
            SetExpr::Values(rows) => {
                let mut col_types: Vec<SqlType> = Vec::new();
                for (r_idx, row) in rows.iter().enumerate() {
                    if r_idx == 0 {
                        for expr in row {
                            col_types.push(self.infer_expr_type(expr, parent_ctx)?);
                        }
                    } else {
                        if row.len() != col_types.len() {
                            return Err(sql_error_213());
                        }
                        for (c_idx, expr) in row.iter().enumerate() {
                            let ty = self.infer_expr_type(expr, parent_ctx)?;
                            col_types[c_idx] = merge_result_types(&col_types[c_idx], &ty);
                        }
                    }
                }
                let cols = col_types
                    .iter()
                    .enumerate()
                    .map(|(idx, ty)| BoundColumn {
                        name: format!("col{}", idx + 1),
                        table_alias: None,
                        data_type: ty.clone(),
                        nullable: true,
                        is_pk: false,
                        is_identity: false,
                        is_computed: false,
                        has_default: false,
                        ordinal: idx,
                    })
                    .collect();
                Ok((
                    BoundSetExpr::Values {
                        rows: rows.clone(),
                        types: col_types,
                    },
                    cols,
                    parent_ctx.clone(),
                ))
            }
        }
    }

    /// Binds a [`Select`] node, resolving FROM/JOIN tables, expanding wildcards, inferring types,
    /// and validating WHERE / GROUP BY / HAVING rules.
    pub fn bind_select(
        &self,
        select: &Select,
        parent_ctx: &BindContext,
    ) -> CasResult<(BoundSelect, BindContext)> {
        let mut ctx = BindContext {
            tables: Vec::new(),
            ctes: parent_ctx.ctes.clone(),
            variables: parent_ctx.variables.clone(),
            outer_tables: parent_ctx.outer_tables.clone(),
            select_aliases: HashMap::new(),
            outer_scope_ends: parent_ctx.outer_scope_ends.clone(),
        };

        // 1. Bind FROM and JOIN clauses.
        for twj in &select.from {
            self.bind_table_with_joins(twj, &mut ctx)?;
        }

        // 2. Bind TOP count expression if present.
        if let Some(ref top) = select.top {
            self.infer_expr_type(&top.count, &ctx)?;
        }

        // 3. Bind WHERE clause and reject direct aggregates in WHERE (SQL error 147).
        if let Some(ref wh) = select.where_clause {
            if expr_contains_direct_aggregate(wh) {
                return Err(sql_error_147());
            }
            self.infer_expr_type(wh, &ctx)?;
        }

        // 4. Bind GROUP BY expressions.
        let group_by_exprs = flatten_group_by(&select.group_by);
        for gb in &group_by_exprs {
            self.infer_expr_type(gb, &ctx)?;
        }

        // 5. Bind HAVING clause.
        if let Some(ref having) = select.having {
            self.infer_expr_type(having, &ctx)?;
        }

        // 6. Bind projection items & expand wildcards.
        let mut bound_items = Vec::new();
        let mut has_aggregate = !group_by_exprs.is_empty() || select.having.is_some();

        for (idx, item) in select.projection.iter().enumerate() {
            match item {
                SelectItem::Wildcard => {
                    let expanded = ctx.expand_wildcard(None)?;
                    bound_items.extend(expanded);
                }
                SelectItem::QualifiedWildcard(parts) => {
                    let expanded = ctx.expand_wildcard(Some(parts))?;
                    bound_items.extend(expanded);
                }
                SelectItem::Expr { expr, alias } => {
                    if expr_contains_direct_aggregate(expr) {
                        has_aggregate = true;
                    }
                    let data_type = self.infer_expr_type(expr, &ctx)?;
                    let (inferred_name, src_table, src_col, nullable) =
                        self.infer_item_metadata(expr, alias.as_deref(), idx, &ctx);
                    bound_items.push(BoundSelectItem {
                        expr: expr.clone(),
                        alias: inferred_name,
                        data_type,
                        nullable,
                        source_table: src_table,
                        source_column: src_col,
                    });
                }
                SelectItem::VarAssign {
                    variable,
                    op: _,
                    expr,
                } => {
                    let data_type = self.infer_expr_type(expr, &ctx)?;
                    bound_items.push(BoundSelectItem {
                        expr: expr.clone(),
                        alias: variable.clone(),
                        data_type,
                        nullable: true,
                        source_table: None,
                        source_column: None,
                    });
                }
            }
        }

        // 7. Enforce GROUP BY / aggregate rules (SQL error 8120).
        if has_aggregate {
            let group_keys: Vec<NormalizedGroupKey> = group_by_exprs
                .iter()
                .map(|e| normalize_group_key(e, &ctx))
                .collect();

            for item in &bound_items {
                validate_grouped_expr(&item.expr, &group_keys, &ctx)?;
            }
            if let Some(ref having) = select.having {
                validate_grouped_expr(having, &group_keys, &ctx)?;
            }
        }

        let bound_select = BoundSelect {
            distinct: select.distinct,
            top: select.top.clone(),
            items: bound_items,
            from: ctx.tables.clone(),
            where_clause: select.where_clause.clone(),
            group_by: group_by_exprs,
            having: select.having.clone(),
        };

        Ok((bound_select, ctx))
    }

    fn bind_table_with_joins(
        &self,
        twj: &TableWithJoins,
        ctx: &mut BindContext,
    ) -> CasResult<()> {
        self.bind_table_factor(&twj.relation, ctx)?;
        for Join {
            join_type,
            relation,
            on,
        } in &twj.joins
        {
            // For CROSS APPLY / OUTER APPLY, the right side can reference left-side tables!
            if matches!(join_type, JoinType::CrossApply | JoinType::OuterApply) {
                let mut apply_ctx = ctx.clone();
                self.bind_table_factor(relation, &mut apply_ctx)?;
                // Add only the newly added table(s) to ctx.
                for tbl in apply_ctx.tables.into_iter().skip(ctx.tables.len()) {
                    ctx.add_table(tbl);
                }
            } else {
                self.bind_table_factor(relation, ctx)?;
            }
            if let Some(ref on_expr) = on {
                if expr_contains_direct_aggregate(on_expr) {
                    return Err(sql_error_147());
                }
                self.infer_expr_type(on_expr, ctx)?;
            }
        }
        Ok(())
    }

    fn bind_table_factor(
        &self,
        factor: &TableFactor,
        ctx: &mut BindContext,
    ) -> CasResult<()> {
        match factor {
            TableFactor::Table { name, alias, .. } => {
                let mut bound_ref = self.resolve_table_object(name, ctx, 0)?;
                if let Some(ta) = alias {
                    bound_ref.alias = Some(ta.name.clone());
                    if !ta.columns.is_empty() {
                        if ta.columns.len() != bound_ref.columns.len() {
                            return Err(CasError::Sql {
                                number: 8158,
                                message: format!(
                                    "'{}' has more or fewer columns than were specified in the column list.",
                                    ta.name
                                ),
                            });
                        }
                        for (col, new_name) in bound_ref.columns.iter_mut().zip(ta.columns.iter()) {
                            col.name = new_name.clone();
                        }
                    }
                    let eff = ta.name.clone();
                    for col in &mut bound_ref.columns {
                        col.table_alias = Some(eff.clone());
                    }
                }
                ctx.add_table(bound_ref);
                Ok(())
            }
            TableFactor::Derived { subquery, alias } => {
                let bound_q = self.bind_query_with_context(subquery, ctx)?;
                let alias_name = alias
                    .as_ref()
                    .map(|a| a.name.clone())
                    .unwrap_or_else(|| "__derived".to_string());
                let mut cols = bound_q.output_columns;
                if let Some(ta) = alias {
                    if !ta.columns.is_empty() {
                        if ta.columns.len() != cols.len() {
                            return Err(CasError::Sql {
                                number: 8158,
                                message: format!(
                                    "'{}' has more or fewer columns than were specified in the column list.",
                                    ta.name
                                ),
                            });
                        }
                        for (col, new_name) in cols.iter_mut().zip(ta.columns.iter()) {
                            col.name = new_name.clone();
                        }
                    }
                }
                for col in &mut cols {
                    col.table_alias = Some(alias_name.clone());
                }
                ctx.add_table(BoundTableRef {
                    schema: String::new(),
                    name: alias_name.clone(),
                    alias: Some(alias_name),
                    columns: cols,
                    is_system_view: false,
                });
                Ok(())
            }
            TableFactor::TableFunction { name, args, alias } => {
                for arg in args {
                    self.infer_expr_type(arg, ctx)?;
                }
                let fname = name.name();
                let eff_alias = alias
                    .as_ref()
                    .map(|a| a.name.clone())
                    .unwrap_or_else(|| fname.to_string());
                let cols = self.resolve_tvf_columns(name, &eff_alias);
                ctx.add_table(BoundTableRef {
                    schema: name.schema().unwrap_or("dbo").to_string(),
                    name: fname.to_string(),
                    alias: alias.as_ref().map(|a| a.name.clone()),
                    columns: cols,
                    is_system_view: false,
                });
                Ok(())
            }
            TableFactor::NestedJoin(nested) => self.bind_table_with_joins(nested, ctx),
        }
    }

    fn resolve_tvf_columns(&self, name: &ObjectName, eff_alias: &str) -> Vec<BoundColumn> {
        match name.name().to_ascii_uppercase().as_str() {
            "STRING_SPLIT" => vec![
                BoundColumn {
                    name: "value".to_string(),
                    table_alias: Some(eff_alias.to_string()),
                    data_type: SqlType::NVarChar { max: None },
                    nullable: true,
                    is_pk: false,
                    is_identity: false,
                    is_computed: false,
                    has_default: false,
                    ordinal: 0,
                },
                BoundColumn {
                    name: "ordinal".to_string(),
                    table_alias: Some(eff_alias.to_string()),
                    data_type: SqlType::BigInt,
                    nullable: false,
                    is_pk: false,
                    is_identity: false,
                    is_computed: false,
                    has_default: false,
                    ordinal: 1,
                },
            ],
            "OPENJSON" => vec![
                BoundColumn {
                    name: "key".to_string(),
                    table_alias: Some(eff_alias.to_string()),
                    data_type: SqlType::NVarChar { max: Some(4000) },
                    nullable: false,
                    is_pk: false,
                    is_identity: false,
                    is_computed: false,
                    has_default: false,
                    ordinal: 0,
                },
                BoundColumn {
                    name: "value".to_string(),
                    table_alias: Some(eff_alias.to_string()),
                    data_type: SqlType::NVarChar { max: None },
                    nullable: true,
                    is_pk: false,
                    is_identity: false,
                    is_computed: false,
                    has_default: false,
                    ordinal: 1,
                },
                BoundColumn {
                    name: "type".to_string(),
                    table_alias: Some(eff_alias.to_string()),
                    data_type: SqlType::TinyInt,
                    nullable: false,
                    is_pk: false,
                    is_identity: false,
                    is_computed: false,
                    has_default: false,
                    ordinal: 2,
                },
            ],
            // C2: TVFs de expressão regular do SQL Server 2025.
            u @ ("REGEXP_MATCHES" | "REGEXP_SPLIT_TO_TABLE") => {
                let cols: &[(&str, SqlType)] = if u == "REGEXP_MATCHES" {
                    &[
                        ("match_id", SqlType::BigInt),
                        ("start_position", SqlType::Int),
                        ("end_position", SqlType::Int),
                        ("match_value", SqlType::NVarChar { max: None }),
                        ("substring_matches", SqlType::Json),
                    ]
                } else {
                    &[("value", SqlType::NVarChar { max: None }), ("ordinal", SqlType::BigInt)]
                };
                cols.iter()
                    .enumerate()
                    .map(|(ordinal, (n, t))| BoundColumn {
                        name: (*n).to_string(),
                        table_alias: Some(eff_alias.to_string()),
                        data_type: t.clone(),
                        nullable: false,
                        is_pk: false,
                        is_identity: false,
                        is_computed: false,
                        has_default: false,
                        ordinal,
                    })
                    .collect()
            }
            _ => Vec::new(),
        }
    }

    /// Resolves an [`ObjectName`] against CTEs, system views (`sys.*`, `INFORMATION_SCHEMA.*`),
    /// user tables, user views, and synonyms. Returns SQL error `208` if not found.
    pub fn resolve_table_object(
        &self,
        obj: &ObjectName,
        ctx: &BindContext,
        depth: usize,
    ) -> CasResult<BoundTableRef> {
        if depth > 8 {
            return Err(sql_error_208(&obj.full_name()));
        }

        // 1. Single-part name might be a CTE in scope.
        if obj.parts.len() == 1 {
            if let Some(cte_cols) = ctx.get_cte(obj.name()) {
                let mut cols = cte_cols.clone();
                for col in &mut cols {
                    col.table_alias = Some(obj.name().to_string());
                }
                return Ok(BoundTableRef {
                    schema: String::new(),
                    name: obj.name().to_string(),
                    alias: None,
                    columns: cols,
                    is_system_view: false,
                });
            }
        }

        let db = obj.database().unwrap_or(&self.current_db);
        let schema = obj.schema().unwrap_or("dbo");
        let name = obj.name();

        // 2. System views (`sys.*` and `INFORMATION_SCHEMA.*`).
        if is_system_view(schema, name) {
            let cols = self.system_view_columns(db, schema, name);
            return Ok(BoundTableRef {
                schema: schema.to_string(),
                name: name.to_string(),
                alias: None,
                columns: cols,
                is_system_view: true,
            });
        }

        // 3. Base table in catalog.
        if let Some(tbl) = self.catalog.get_table_in_db(db, schema, name) {
            return Ok(self.table_meta_to_bound_ref(tbl));
        }

        // 4. User view in catalog.
        if let Some(view) = self.catalog.get_view_in_db(db, schema, name) {
            let cols = if !view.columns.is_empty() {
                view.columns
                    .iter()
                    .enumerate()
                    .map(|(i, c)| BoundColumn::from_catalog_meta(c, Some(view.name.clone()), i))
                    .collect()
            } else if self.view_depth >= 8 {
                return Err(sql_error_208(&obj.full_name()));
            } else if let Ok(stmts) = parse_sql(&view.definition_sql) {
                if let Some(Statement::Query(q)) = stmts.first() {
                    let binder = Self { catalog: self.catalog, current_db: view.database.clone(), view_depth: self.view_depth + 1, unknown: Default::default(),
                        literal_digits: self.literal_digits.clone() };
                    let bq = binder.bind_query(q)?;
                    bq.output_columns
                        .into_iter()
                        .enumerate()
                        .map(|(i, mut c)| {
                            c.table_alias = Some(view.name.clone());
                            c.ordinal = i;
                            c
                        })
                        .collect()
                } else {
                    Vec::new()
                }
            } else {
                Vec::new()
            };
            return Ok(BoundTableRef {
                schema: view.schema.clone(),
                name: view.name.clone(),
                alias: None,
                columns: cols,
                is_system_view: false,
            });
        }

        // 5. Synonym in catalog.
        if let Some(syn) = self.catalog.get_synonym_in_db(db, schema, name) {
            let parts: Vec<String> = syn
                .target_name
                .split('.')
                .map(|p| p.trim_matches(|c| c == '[' || c == ']').to_string())
                .filter(|p| !p.is_empty())
                .collect();
            let target_obj = ObjectName::from_parts(parts);
            return self.resolve_table_object(&target_obj, ctx, depth + 1);
        }

        Err(sql_error_208(&obj.full_name()))
    }

    fn table_meta_to_bound_ref(&self, tbl: &TableMeta) -> BoundTableRef {
        let columns = tbl
            .columns
            .iter()
            .enumerate()
            .map(|(idx, c)| BoundColumn::from_catalog_meta(c, Some(tbl.name.clone()), idx))
            .collect();
        BoundTableRef {
            schema: tbl.schema.clone(),
            name: tbl.name.clone(),
            alias: None,
            columns,
            is_system_view: false,
        }
    }

    fn system_view_columns(&self, db: &str, schema: &str, view: &str) -> Vec<BoundColumn> {
        if schema.eq_ignore_ascii_case("sys") {
            if let Some(columns) = cassql_catalog::system_views::hadr_columns(&view.to_ascii_lowercase()) {
                return columns.iter().enumerate().map(|(ordinal, (name, data_type))| BoundColumn {
                    name: (*name).into(), table_alias: Some(view.to_string()), data_type: data_type.clone(), nullable: true,
                    is_pk: false, is_identity: false, is_computed: false, has_default: false, ordinal,
                }).collect();
            }
        }
        let Some((col_names, rows)) = query_system_view(self.catalog, db, schema, view) else {
            return Vec::new();
        };
        col_names
            .into_iter()
            .enumerate()
            .map(|(idx, col_name)| {
                let sample_ty = rows
                    .iter()
                    .filter_map(|r| r.get(idx))
                    .find(|v| !v.is_null())
                    .map(SqlValue::sql_type)
                    .unwrap_or_else(|| infer_system_view_column_type(&col_name));
                BoundColumn {
                    name: col_name,
                    table_alias: Some(view.to_string()),
                    data_type: sample_ty,
                    nullable: true,
                    is_pk: false,
                    is_identity: false,
                    is_computed: false,
                    has_default: false,
                    ordinal: idx,
                }
            })
            .collect()
    }

    // ------------------------------------------------------------------------
    // DML Binding (INSERT / UPDATE / DELETE)
    // ------------------------------------------------------------------------

    fn bind_insert(
        &self,
        table: &ObjectName,
        columns: &[String],
        source: &InsertSource,
        ctx: &BindContext,
    ) -> CasResult<BoundInsert> {
        let target = self.resolve_table_object(table, ctx, 0)?;
        if target.is_system_view {
            return Err(CasError::Sql {
                number: 259,
                message: format!(
                    "Ad hoc updates to system catalogs are not allowed ('{}.{}').",
                    target.schema, target.name
                ),
            });
        }

        let target_columns = if columns.is_empty() {
            // Default column list: all non-computed, non-identity columns (or all non-computed if none).
            let non_ident: Vec<BoundColumn> = target
                .columns
                .iter()
                .filter(|c| !c.is_computed && !c.is_identity)
                .cloned()
                .collect();
            if non_ident.is_empty() {
                target
                    .columns
                    .iter()
                    .filter(|c| !c.is_computed)
                    .cloned()
                    .collect()
            } else {
                non_ident
            }
        } else {
            let mut seen = HashSet::new();
            let mut resolved = Vec::with_capacity(columns.len());
            for col_name in columns {
                let key = col_name.to_ascii_lowercase();
                if !seen.insert(key) {
                    return Err(sql_error_264(col_name));
                }
                let col = target
                    .find_column(col_name)
                    .ok_or_else(|| sql_error_207(col_name))?;
                if col.is_computed {
                    return Err(sql_error_271(&col.name));
                }
                resolved.push(col.clone());
            }
            resolved
        };

        let mut bound_source_query = None;
        match source {
            InsertSource::Values(rows) => {
                for row in rows {
                    if row.len() != target_columns.len() {
                        return Err(sql_error_213());
                    }
                    for expr in row {
                        if !matches!(expr, Expr::Default) {
                            self.infer_expr_type(expr, ctx)?;
                        }
                    }
                }
            }
            InsertSource::Query(q) => {
                let bq = self.bind_query_with_context(q, ctx)?;
                if bq.output_columns.len() != target_columns.len() {
                    return Err(sql_error_213());
                }
                bound_source_query = Some(Box::new(bq));
            }
            InsertSource::DefaultValues | InsertSource::Exec(_) => {}
        }

        Ok(BoundInsert {
            table: target,
            target_columns,
            source: source.clone(),
            bound_source_query,
        })
    }

    fn bind_update(
        &self,
        target_name: &ObjectName,
        assignments: &[cassql_sql_parser::Assignment],
        from: &[TableWithJoins],
        where_clause: Option<&Expr>,
        parent_ctx: &BindContext,
    ) -> CasResult<BoundUpdate> {
        let mut ctx = parent_ctx.clone();
        ctx.tables.clear();

        for twj in from {
            self.bind_table_with_joins(twj, &mut ctx)?;
        }

        // Resolve UPDATE target: might be an alias from the FROM clause, or a direct table name.
        let target = if let Some(found) = ctx
            .tables
            .iter()
            .find(|t| t.matches_qualifier(&target_name.parts))
            .cloned()
        {
            found
        } else {
            let resolved = self.resolve_table_object(target_name, &ctx, 0)?;
            ctx.add_table(resolved.clone());
            resolved
        };

        if target.is_system_view {
            return Err(CasError::Sql {
                number: 259,
                message: format!(
                    "Ad hoc updates to system catalogs are not allowed ('{}.{}').",
                    target.schema, target.name
                ),
            });
        }

        let mut seen_cols = HashSet::new();
        let mut bound_assignments = Vec::with_capacity(assignments.len());
        for assign in assignments {
            let col_name = assign.target.name();
            let key = col_name.to_ascii_lowercase();
            if !seen_cols.insert(key) {
                return Err(sql_error_264(col_name));
            }
            // If qualified on LHS (e.g. `u.name = ...`), verify qualifier matches target.
            if assign.target.parts.len() > 1 {
                let qual = &assign.target.parts[..assign.target.parts.len() - 1];
                if !target.matches_qualifier(qual) {
                    return Err(sql_error_207(&assign.target.full_name()));
                }
            }
            let col = target
                .find_column(col_name)
                .ok_or_else(|| sql_error_207(col_name))?
                .clone();
            if col.is_computed {
                return Err(sql_error_271(&col.name));
            }
            let value_type = if matches!(assign.value, Expr::Default) {
                col.data_type.clone()
            } else {
                self.infer_expr_type(&assign.value, &ctx)?
            };
            bound_assignments.push(BoundAssignment {
                column: col,
                op: assign.op,
                value: assign.value.clone(),
                value_type,
            });
        }

        if let Some(wh) = where_clause {
            if expr_contains_direct_aggregate(wh) {
                return Err(sql_error_147());
            }
            self.infer_expr_type(wh, &ctx)?;
        }

        Ok(BoundUpdate {
            target,
            from: ctx.tables,
            assignments: bound_assignments,
            where_clause: where_clause.cloned(),
        })
    }

    fn bind_delete(
        &self,
        target_name: &ObjectName,
        from: &[TableWithJoins],
        where_clause: Option<&Expr>,
        parent_ctx: &BindContext,
    ) -> CasResult<BoundDelete> {
        let mut ctx = parent_ctx.clone();
        ctx.tables.clear();

        for twj in from {
            self.bind_table_with_joins(twj, &mut ctx)?;
        }

        let target = if let Some(found) = ctx
            .tables
            .iter()
            .find(|t| t.matches_qualifier(&target_name.parts))
            .cloned()
        {
            found
        } else {
            let resolved = self.resolve_table_object(target_name, &ctx, 0)?;
            ctx.add_table(resolved.clone());
            resolved
        };

        if let Some(wh) = where_clause {
            if expr_contains_direct_aggregate(wh) {
                return Err(sql_error_147());
            }
            self.infer_expr_type(wh, &ctx)?;
        }

        Ok(BoundDelete {
            target,
            from: ctx.tables,
            where_clause: where_clause.cloned(),
        })
    }

    // ------------------------------------------------------------------------
    // Expression Binding & Type Inference
    // ------------------------------------------------------------------------

    /// Validates all identifier references inside `expr` and infers its SQL Server result [`SqlType`].
    /// Tipo de coluna calculada: `sql_variant` se alguma parte da expressão não tem tipo conhecido, porque o valor é convertido
    /// para o tipo deduzido.
    pub fn infer_computed_type(&self, expr: &Expr, ctx: &BindContext) -> SqlType {
        self.unknown.set(false);
        let ty = self.infer_expr_type(expr, ctx).unwrap_or(SqlType::SqlVariant);
        if self.unknown.get() { SqlType::SqlVariant } else { ty }
    }

    /// Tipos para um lado de divisão. No Raft vale o que a 0.2.4 dava: as entradas V2 dela não têm versão.
    pub fn for_division(self) -> Self {
        self.literal_digits.set(!det::is_active());
        self
    }

    fn note_unknown(&self, ty: SqlType) -> SqlType {
        if ty == SqlType::SqlVariant { self.unknown.set(true); }
        ty
    }

    pub fn infer_expr_type(&self, expr: &Expr, ctx: &BindContext) -> CasResult<SqlType> {
        match expr {
            Expr::Literal(lit) => Ok(infer_literal_type(lit, self.literal_digits.get())),
            Expr::Identifier(name) => {
                let (col, _) = ctx.resolve_column(None, name)?;
                Ok(self.note_unknown(col.data_type))
            }
            Expr::CompoundIdentifier(parts) => {
                if parts.is_empty() {
                    return Err(sql_error_207(""));
                }
                if parts.len() == 1 {
                    let (col, _) = ctx.resolve_column(None, &parts[0])?;
                    return Ok(col.data_type);
                }
                let qual = &parts[..parts.len() - 1];
                let col_name = &parts[parts.len() - 1];
                let (col, _) = ctx.resolve_column(Some(qual), col_name)?;
                Ok(self.note_unknown(col.data_type))
            }
            Expr::Variable(var) => {
                if let Some(ty) = ctx.get_variable(var) {
                    return Ok(ty.clone());
                }
                Ok(infer_global_variable_type(var))
            }
            Expr::Star | Expr::QualifiedStar(_) => Ok(SqlType::SqlVariant),
            Expr::Unary { op, expr } => {
                let inner = self.infer_expr_type(expr, ctx)?;
                match op {
                    UnaryOp::Not => Ok(SqlType::Bit),
                    UnaryOp::Minus if inner == SqlType::TinyInt => Ok(SqlType::SmallInt),
                    UnaryOp::Plus | UnaryOp::Minus | UnaryOp::BitNot => Ok(inner),
                }
            }
            Expr::Binary { left, op, right } => {
                let outer = self.literal_digits.get();
                if *op == BinOp::Div && !det::is_active() { self.literal_digits.set(true); }
                let types = self.infer_expr_type(left, ctx).and_then(|lt| Ok((lt, self.infer_expr_type(right, ctx)?)));
                let digits = self.literal_digits.replace(outer);
                let (lt, rt) = types?;
                Ok(if digits { infer_binary_type((left, lt), *op, (right, rt)) } else { infer_binary_op_type(&lt, *op, &rt) })
            }
            Expr::QuantifiedCompare { left, subquery, .. } => {
                self.infer_expr_type(left, ctx)?;
                self.bind_query_with_context(subquery, ctx)?;
                Ok(SqlType::Bit)
            }
            Expr::IsNull { expr, .. } => {
                self.infer_expr_type(expr, ctx)?;
                Ok(SqlType::Bit)
            }
            Expr::IsDistinctFrom { left, right, .. } => {
                self.infer_expr_type(left, ctx)?;
                self.infer_expr_type(right, ctx)?;
                Ok(SqlType::Bit)
            }
            Expr::InList { expr, list, .. } => {
                self.infer_expr_type(expr, ctx)?;
                for item in list {
                    self.infer_expr_type(item, ctx)?;
                }
                Ok(SqlType::Bit)
            }
            Expr::InSubquery { expr, subquery, .. } => {
                self.infer_expr_type(expr, ctx)?;
                let bq = self.bind_query_with_context(subquery, ctx)?;
                if bq.output_columns.len() != 1 {
                    return Err(CasError::Sql {
                        number: 116,
                        message: "Only one expression can be specified in the select list when the subquery is not introduced with EXISTS.".to_string(),
                    });
                }
                Ok(SqlType::Bit)
            }
            Expr::Between {
                expr, low, high, ..
            } => {
                self.infer_expr_type(expr, ctx)?;
                self.infer_expr_type(low, ctx)?;
                self.infer_expr_type(high, ctx)?;
                Ok(SqlType::Bit)
            }
            Expr::Like {
                expr,
                pattern,
                escape,
                ..
            } => {
                self.infer_expr_type(expr, ctx)?;
                self.infer_expr_type(pattern, ctx)?;
                if let Some(esc) = escape {
                    self.infer_expr_type(esc, ctx)?;
                }
                Ok(SqlType::Bit)
            }
            Expr::Exists { subquery, .. } => {
                self.bind_query_with_context(subquery, ctx)?;
                Ok(SqlType::Bit)
            }
            Expr::Case {
                operand,
                when_clauses,
                else_result,
            } => {
                if let Some(op_expr) = operand {
                    self.infer_expr_type(op_expr, ctx)?;
                }
                let mut types = Vec::with_capacity(when_clauses.len() + 1);
                for (cond, then_expr) in when_clauses {
                    self.infer_expr_type(cond, ctx)?;
                    types.push(self.infer_expr_type(then_expr, ctx)?);
                }
                if let Some(else_expr) = else_result {
                    types.push(self.infer_expr_type(else_expr, ctx)?);
                }
                if self.literal_digits.get() {
                    literals_beside_decimal(when_clauses.iter().map(|(_, e)| e).chain(else_result.as_deref()), &mut types);
                }
                Ok(types.into_iter().reduce(|a, b| merge_result_types(&a, &b)).unwrap_or(SqlType::SqlVariant))
            }
            Expr::Cast {
                expr, data_type, ..
            } => {
                let unknown = self.unknown.get();
                self.infer_expr_type(expr, ctx)?;
                self.unknown.set(unknown);
                Ok(self.note_unknown(self.cast_type(data_type)))
            }
            Expr::Convert {
                data_type,
                expr,
                style,
                ..
            } => {
                let unknown = self.unknown.get();
                self.infer_expr_type(expr, ctx)?;
                if let Some(st) = style {
                    self.infer_expr_type(st, ctx)?;
                }
                self.unknown.set(unknown);
                Ok(self.note_unknown(self.cast_type(data_type)))
            }
            Expr::Function {
                name,
                args,
                over,
                ..
            } => {
                let mut arg_types = Vec::with_capacity(args.len());
                let fname_upper = name.name().to_ascii_uppercase();
                for (arg_idx, arg) in args.iter().enumerate() {
                    match arg {
                        FunctionArg::Star => arg_types.push(SqlType::Int),
                        FunctionArg::Expr(e) => {
                            // First argument of DATEADD/DATEDIFF/DATEPART/DATENAME is a datepart keyword identifier.
                            if arg_idx == 0
                                && matches!(
                                    fname_upper.as_str(),
                                    "DATEADD" | "DATEDIFF" | "DATEDIFF_BIG" | "DATEPART" | "DATENAME" | "DATETRUNC" | "DATE_BUCKET"
                                )
                                && matches!(e, Expr::Identifier(_))
                            {
                                arg_types.push(SqlType::VarChar { max: Some(16) });
                            } else {
                                arg_types.push(self.infer_expr_type(e, ctx)?);
                            }
                        }
                    }
                }
                if let Some(win) = over {
                    for p in &win.partition_by {
                        self.infer_expr_type(p, ctx)?;
                    }
                    for ob in &win.order_by {
                        self.infer_expr_type(&ob.expr, ctx)?;
                    }
                }
                if self.literal_digits.get() { function_literals(name, args, &mut arg_types); }
                Ok(self.note_unknown(self.infer_function_return_type(name, &arg_types)))
            }
            Expr::Subquery(q) => {
                let bq = self.bind_query_with_context(q, ctx)?;
                if bq.output_columns.len() != 1 {
                    return Err(CasError::Sql {
                        number: 116,
                        message: "Only one expression can be specified in the select list when the subquery is not introduced with EXISTS.".to_string(),
                    });
                }
                Ok(bq.output_columns[0].data_type.clone())
            }
            Expr::Collate { expr, .. } => self.infer_expr_type(expr, ctx),
            Expr::Default => Ok(SqlType::SqlVariant),
        }
    }

    fn cast_type(&self, data_type: &DataType) -> SqlType {
        if let DataType::Custom(name) = data_type {
            let db = name.database().unwrap_or(&self.current_db);
            if let Some(ty) = self.catalog.find_user_type(db, name.schema(), name.name()).and_then(cassql_catalog::UserTypeMeta::clr_type) {
                return SqlType::ClrUdt(Box::new(ty));
            }
        }
        // Sem tamanho, CAST e CONVERT usam 30; na declaração de coluna é 1.
        match data_type {
            DataType::Char(None) => SqlType::Char { len: 30 },
            DataType::NChar(None) => SqlType::NChar { len: 30 },
            DataType::Binary(None) => SqlType::Binary { len: 30 },
            DataType::Varchar(None) => SqlType::VarChar { max: Some(30) },
            DataType::NVarchar(None) => SqlType::NVarChar { max: Some(30) },
            DataType::VarBinary(None) => SqlType::VarBinary { max: Some(30) },
            other => ast_data_type_to_sql_type(other),
        }
    }

    pub fn infer_function_return_type(&self, name: &ObjectName, arg_types: &[SqlType]) -> SqlType {
        if name.parts.len() > 1 {
            let db = name.database().unwrap_or(&self.current_db);
            let schema = name.schema().unwrap_or("dbo");
            let return_type = self.catalog.get_function_in_db(db, schema, name.name()).map(|f| f.return_type.as_str())
                .or_else(|| self.catalog.get_clr_aggregate(db, schema, name.name()).map(|a| a.return_type.as_str()));
            if let Some(return_type) = return_type {
                let plain = return_type.replace(['[', ']'], "");
                let (schema, name) = plain.rsplit_once('.').map_or((None, plain.as_str()), |(schema, name)| (Some(schema), name));
                if let Some(ty) = self.catalog.find_user_type(db, schema, name).filter(|ty| !ty.is_table_type) {
                    return ty.clr_type().map_or_else(|| parse_sql_type(&ty.base_type), |clr| SqlType::ClrUdt(Box::new(clr)));
                }
                return parse_sql_type(return_type);
            }
        }
        let upper = name.name().to_ascii_uppercase();
        match upper.as_str() {
            // Aggregates
            "COUNT" | "GROUPING" | "GROUPING_ID" | "CHECKSUM_AGG" => SqlType::Int,
            "COUNT_BIG" | "APPROX_COUNT_DISTINCT" => SqlType::BigInt,
            "SUM" => match arg_types.first() {
                Some(SqlType::TinyInt | SqlType::SmallInt | SqlType::Int) => SqlType::Int,
                Some(SqlType::BigInt) => SqlType::BigInt,
                Some(SqlType::Decimal { scale, .. } | SqlType::Numeric { scale, .. }) => {
                    SqlType::Decimal {
                        precision: 38,
                        scale: *scale,
                    }
                }
                Some(SqlType::Money | SqlType::SmallMoney) => SqlType::Money,
                Some(SqlType::Float { .. } | SqlType::Real) => SqlType::Float { n: 53 },
                Some(other) => other.clone(),
                None => SqlType::Int,
            },
            "AVG" => match arg_types.first() {
                Some(SqlType::TinyInt | SqlType::SmallInt | SqlType::Int) => SqlType::Int,
                Some(SqlType::BigInt) => SqlType::BigInt,
                Some(SqlType::Decimal { scale, .. } | SqlType::Numeric { scale, .. }) => {
                    SqlType::Decimal {
                        precision: 38,
                        scale: (*scale).max(6),
                    }
                }
                Some(SqlType::Money | SqlType::SmallMoney) => SqlType::Money,
                Some(SqlType::Float { .. } | SqlType::Real) => SqlType::Float { n: 53 },
                Some(other) => other.clone(),
                None => SqlType::Float { n: 53 },
            },
            "MIN" | "MAX" | "FIRST_VALUE" | "LAST_VALUE" | "LAG" | "LEAD" => arg_types
                .first()
                .cloned()
                .unwrap_or(SqlType::SqlVariant),
            "STRING_AGG" => string_type_of(arg_types.first()),
            // SQL Server 2025: PRODUCT segue a tabela de tipos de retorno da documentação.
            "PRODUCT" => match arg_types.first() {
                Some(SqlType::BigInt) => SqlType::BigInt,
                Some(SqlType::Decimal { scale, .. } | SqlType::Numeric { scale, .. }) => SqlType::Decimal {
                    precision: 38,
                    scale: if *scale == 0 { 0 } else { 6 },
                },
                Some(SqlType::Money | SqlType::SmallMoney) => SqlType::Money,
                Some(SqlType::Float { .. } | SqlType::Real) => SqlType::Float { n: 53 },
                _ => SqlType::Int,
            },
            // ponytail: `RETURNING JSON` não muda o tipo (fica nvarchar(max), o texto JSON é o mesmo).
            "JSON_OBJECTAGG" | "JSON_ARRAYAGG" => SqlType::NVarChar { max: None },

            // Ranking / Window
            "ROW_NUMBER" | "RANK" | "DENSE_RANK" | "NTILE" => SqlType::BigInt,
            "PERCENT_RANK" | "CUME_DIST" => SqlType::Float { n: 53 },

            // Conditional / Null helpers
            "COALESCE" => arg_types
                .iter()
                .fold(SqlType::SqlVariant, |acc, ty| merge_result_types(&acc, ty)),
            "ISNULL" => match (arg_types.first(), arg_types.get(1)) {
                (Some(SqlType::SqlVariant), Some(b)) => b.clone(),
                (Some(a), _) => a.clone(),
                _ => SqlType::SqlVariant,
            },
            "IIF" => match (arg_types.get(1), arg_types.get(2)) {
                (Some(a), Some(b)) => merge_result_types(a, b),
                (Some(a), None) => a.clone(),
                _ => SqlType::SqlVariant,
            },
            "NULLIF" => arg_types
                .first()
                .cloned()
                .unwrap_or(SqlType::SqlVariant),
            "LEAST" | "GREATEST" => arg_types
                .iter()
                .fold(SqlType::SqlVariant, |acc, ty| merge_result_types(&acc, ty)),
            "CHOOSE" => arg_types
                .iter()
                .skip(1)
                .fold(SqlType::SqlVariant, |acc, ty| merge_result_types(&acc, ty)),

            // String functions
            "SUBSTRING" if arg_types.first().is_some_and(|ty| binary_len(ty).is_some()) => SqlType::VarBinary { max: None },
            "UPPER" | "LOWER" | "LTRIM" | "RTRIM" | "LEFT" | "RIGHT" | "SUBSTRING"
            | "REPLICATE" | "REVERSE" => string_type_of(arg_types.first()),
            "TRIM" => string_type_of(arg_types.last()),
            "CONCAT" | "CONCAT_WS" | "REPLACE" | "STUFF" | "TRANSLATE" => {
                string_type_of(arg_types.iter().find(|t| is_unicode_sql_type(t)).or(arg_types.first()))
            }
            "SPACE" => SqlType::VarChar { max: None },
            "QUOTENAME" | "FORMAT" | "NCHAR" | "DATENAME"
            | "JSON_VALUE" | "JSON_QUERY" | "JSON_MODIFY" | "DB_NAME" | "SUSER_SNAME"
            | "USER_NAME" | "HOST_NAME" | "APP_NAME" | "OBJECT_NAME" | "SCHEMA_NAME"
            | "ERROR_MESSAGE" | "ERROR_PROCEDURE" | "REGEXP_REPLACE" | "REGEXP_SUBSTR"
            | "STRING_ESCAPE" | "PARSENAME" => {
                SqlType::NVarChar { max: None }
            }
            "CHAR" => SqlType::Char { len: 1 },

            // Integer-returning built-ins
            f @ ("LEN" | "DATALENGTH" | "CHARINDEX" | "PATINDEX")
                if !(cassql_core::det::is_active() && !cassql_core::det::is_raft_sql_v2())
                    && match arg_types.get(usize::from(matches!(f, "CHARINDEX" | "PATINDEX"))) {
                        Some(SqlType::VarChar { max: None } | SqlType::NVarChar { max: None }) => true,
                        Some(SqlType::VarBinary { max: None }) => f != "PATINDEX",
                        _ => false,
                    } => SqlType::BigInt,
            "LEN" | "DATALENGTH" | "CHARINDEX" | "PATINDEX" | "ASCII" | "UNICODE" | "YEAR"
            | "MONTH" | "DAY" | "DATEPART" | "DATEDIFF" | "ISDATE" | "ISJSON" | "ISNUMERIC"
            | "DB_ID" | "OBJECT_ID" | "SCHEMA_ID" | "ERROR_NUMBER" | "ERROR_SEVERITY"
            | "ERROR_STATE" | "ERROR_LINE" | "REGEXP_INSTR" | "REGEXP_COUNT" => SqlType::Int,
            "DATEDIFF_BIG" => SqlType::BigInt,

            // SQL Server 2025
            "BASE64_ENCODE" => SqlType::VarChar {
                max: match arg_types.first() {
                    Some(SqlType::VarBinary { max: Some(n) } | SqlType::Binary { len: n }) if *n <= 6000 => Some(8000),
                    _ => None,
                },
            },
            "BASE64_DECODE" => SqlType::VarBinary {
                max: match arg_types.first() {
                    Some(SqlType::VarChar { max: Some(_) } | SqlType::NVarChar { max: Some(_) } | SqlType::Char { .. } | SqlType::NChar { .. }) => Some(8000),
                    _ => None,
                },
            },
            "UNISTR" => SqlType::NVarChar { max: None },
            "EDIT_DISTANCE" | "EDIT_DISTANCE_SIMILARITY" | "JARO_WINKLER_SIMILARITY" => SqlType::Int,
            "JARO_WINKLER_DISTANCE" | "VECTOR_NORM" | "VECTOR_DISTANCE" => SqlType::Float { n: 53 },
            "VECTOR_NORMALIZE" => arg_types.first().cloned().unwrap_or(SqlType::Vector { dims: 0 }),

            // Numeric / Math functions
            "ABS" | "CEILING" | "FLOOR" | "ROUND" => match arg_types.first() {
                Some(SqlType::TinyInt | SqlType::SmallInt | SqlType::Int) => SqlType::Int,
                Some(SqlType::BigInt) => SqlType::BigInt,
                Some(SqlType::Money | SqlType::SmallMoney) => SqlType::Money,
                Some(SqlType::Decimal { precision, .. } | SqlType::Numeric { precision, .. }) if matches!(upper.as_str(), "CEILING" | "FLOOR") => {
                    SqlType::Decimal { precision: *precision, scale: 0 }
                }
                Some(ty @ (SqlType::Decimal { .. } | SqlType::Numeric { .. } | SqlType::SqlVariant)) => ty.clone(),
                _ => SqlType::Float { n: 53 },
            },
            // `SIGN` e `POWER` devolvem o tipo da base, como o avaliador.
            "SIGN" | "POWER" => match arg_types.first() {
                Some(SqlType::Bit | SqlType::TinyInt | SqlType::SmallInt | SqlType::Int) => SqlType::Int,
                Some(SqlType::BigInt) => SqlType::BigInt,
                Some(SqlType::Money | SqlType::SmallMoney) => SqlType::Money,
                Some(SqlType::Decimal { precision, scale } | SqlType::Numeric { precision, scale }) => SqlType::Decimal {
                    precision: if upper == "SIGN" { *precision } else { 38 },
                    scale: *scale,
                },
                _ => SqlType::Float { n: 53 },
            },
            "SQRT" | "SQUARE" | "LOG" | "LOG10" | "EXP" | "PI" | "RAND" | "SIN"
            | "COS" | "TAN" | "ASIN" | "ACOS" | "ATAN" | "ATN2" | "RADIANS" | "DEGREES"
            | "STDEV" | "STDEVP" | "VAR" | "VARP" => SqlType::Float { n: 53 },

            // Date / Time functions
            "GETDATE" | "GETUTCDATE" | "CURRENT_TIMESTAMP" | "DATETIMEFROMPARTS" => {
                SqlType::DateTime
            }
            "SYSDATETIME" | "SYSUTCDATETIME" | "DATETIME2FROMPARTS" => {
                SqlType::DateTime2 { scale: 7 }
            }
            "SWITCHOFFSET" | "TODATETIMEOFFSET" if arg_types.first().is_some_and(|ty| date_scale(ty) > 0) => {
                SqlType::DateTimeOffset { scale: date_scale(&arg_types[0]) }
            }
            "SYSDATETIMEOFFSET" | "SWITCHOFFSET" | "TODATETIMEOFFSET" | "DATETIMEOFFSETFROMPARTS" => {
                SqlType::DateTimeOffset { scale: 7 }
            }
            "SMALLDATETIMEFROMPARTS" => SqlType::SmallDateTime,
            "EOMONTH" | "DATEFROMPARTS" | "CURRENT_DATE" => SqlType::Date,
            "TIMEFROMPARTS" => SqlType::Time { scale: 7 },
            "DATEADD" if arg_types.get(2).is_some_and(is_character_sql_type) => SqlType::DateTime,
            "DATETRUNC" if arg_types.get(1).is_some_and(is_character_sql_type) => SqlType::DateTime2 { scale: 7 },
            "DATEADD" => arg_types.get(2).cloned().unwrap_or(SqlType::DateTime),
            "DATETRUNC" => arg_types.get(1).cloned().unwrap_or(SqlType::SqlVariant),
            "DATE_BUCKET" => arg_types.get(2).cloned().unwrap_or(SqlType::SqlVariant),

            "CHECKSUM" | "BINARY_CHECKSUM" => SqlType::Int,
            "HASHBYTES" => SqlType::VarBinary { max: Some(8000) },
            "SOUNDEX" | "STR" => SqlType::VarChar { max: None },

            // Identity / GUID / System
            "NEWID" => SqlType::UniqueIdentifier,
            "SCOPE_IDENTITY" | "IDENT_CURRENT" => SqlType::Decimal {
                precision: 38,
                scale: 0,
            },
            "SERVERPROPERTY" | "DATABASEPROPERTYEX" => SqlType::SqlVariant,

            // Check catalog for user-defined functions
            _ => {
                let db = name.database().unwrap_or(&self.current_db);
                let schema = name.schema().unwrap_or("dbo");
                if let Some(func) = self.catalog.get_function_in_db(db, schema, name.name()) {
                    if !func.return_type.is_empty() {
                        return parse_sql_type(&func.return_type);
                    }
                }
                SqlType::SqlVariant
            }
        }
    }

    fn infer_item_metadata(
        &self,
        expr: &Expr,
        alias: Option<&str>,
        idx: usize,
        ctx: &BindContext,
    ) -> (String, Option<String>, Option<String>, bool) {
        let (src_table, src_col, nullable, default_name) = match expr {
            Expr::Identifier(name) => match ctx.resolve_column(None, name) {
                Ok((col, tbl)) => (
                    Some(tbl),
                    Some(col.name.clone()),
                    col.nullable,
                    col.name,
                ),
                Err(_) => (None, None, true, name.clone()),
            },
            Expr::CompoundIdentifier(parts) if parts.len() >= 2 => {
                let qual = &parts[..parts.len() - 1];
                let col_name = &parts[parts.len() - 1];
                match ctx.resolve_column(Some(qual), col_name) {
                    Ok((col, tbl)) => (
                        Some(tbl),
                        Some(col.name.clone()),
                        col.nullable,
                        col.name,
                    ),
                    Err(_) => (None, None, true, col_name.clone()),
                }
            }
            _ => (None, None, true, format!("col{}", idx + 1)),
        };

        let final_name = alias.map(|s| s.to_string()).unwrap_or(default_name);
        (final_name, src_table, src_col, nullable)
    }
}

// ============================================================================
// Pure Type Inference & Grouping Helpers
// ============================================================================

fn is_decimal(ty: &SqlType) -> bool {
    matches!(ty, SqlType::Decimal { .. } | SqlType::Numeric { .. })
}

/// Tipo do literal inteiro, com ou sem sinal, ao lado de um `decimal`: `3` é `decimal(1,0)`.
pub fn integer_literal_type(expr: &Expr) -> Option<SqlType> {
    match expr {
        Expr::Literal(Literal::Int(v)) => Some(SqlType::Decimal { precision: v.unsigned_abs().checked_ilog10().unwrap_or(0) as u8 + 1, scale: 0 }),
        Expr::Unary { op: UnaryOp::Plus | UnaryOp::Minus, expr } => integer_literal_type(expr),
        _ => None,
    }
}

fn literals_beside_decimal<'e>(exprs: impl IntoIterator<Item = &'e Expr>, types: &mut [SqlType]) {
    if !types.iter().any(is_decimal) { return; }
    for (expr, ty) in exprs.into_iter().zip(types) {
        if let Some(literal) = integer_literal_type(expr) { *ty = literal; }
    }
}

/// O mesmo nos argumentos das funções cujo tipo junta o de todos.
pub fn function_literals(name: &ObjectName, args: &[FunctionArg], types: &mut [SqlType]) {
    if name.parts.len() == 1 && ["COALESCE", "IIF", "CHOOSE"].iter().any(|f| name.name().eq_ignore_ascii_case(f)) {
        literals_beside_decimal(args.iter().filter_map(|arg| match arg { FunctionArg::Expr(e) => Some(e), FunctionArg::Star => None }), types);
    }
}

pub fn infer_binary_type((left, lt): (&Expr, SqlType), op: BinOp, (right, rt): (&Expr, SqlType)) -> SqlType {
    let mut types = [lt, rt];
    literals_beside_decimal([left, right], &mut types);
    infer_binary_op_type(&types[0], op, &types[1])
}

pub fn merge_branch_types<'e>(exprs: impl IntoIterator<Item = &'e Expr>, mut types: Vec<SqlType>) -> SqlType {
    literals_beside_decimal(exprs, &mut types);
    types.into_iter().reduce(|a, b| merge_result_types(&a, &b)).unwrap_or(SqlType::SqlVariant)
}

/// `digits`: o zero à esquerda não conta, e `0.5` é `decimal(1,1)`.
pub fn infer_literal_type(lit: &Literal, digits: bool) -> SqlType {
    match lit {
        Literal::Null => SqlType::SqlVariant,
        Literal::Bool(_) => SqlType::Bit,
        Literal::Int(v) => {
            if i32::try_from(*v).is_ok() {
                SqlType::Int
            } else {
                SqlType::BigInt
            }
        }
        Literal::Float(_) => SqlType::Float { n: 53 },
        Literal::Decimal(s) => {
            let clean = s.trim_start_matches(['+', '-']);
            let clean = if digits { clean.trim_start_matches('0') } else { clean };
            if let Some((int_p, frac_p)) = clean.split_once('.') {
                let scale = frac_p.len().min(38) as u8;
                let precision = (int_p.len() + frac_p.len()).clamp(1, 38) as u8;
                SqlType::Decimal { precision, scale }
            } else {
                let precision = clean.len().clamp(1, 38) as u8;
                SqlType::Decimal {
                    precision,
                    scale: 0,
                }
            }
        }
        Literal::String(s) => SqlType::VarChar {
            max: Some(s.len().max(1)),
        },
        Literal::NString(s) => SqlType::NVarChar {
            max: Some(cassql_types::convert::utf16_len(s).max(1)).filter(|&len| len <= 4000),
        },
        Literal::Hex(b) => SqlType::VarBinary {
            max: Some(b.len().max(1)),
        },
    }
}

fn infer_global_variable_type(var: &str) -> SqlType {
    match var.to_ascii_uppercase().as_str() {
        "@@VERSION" | "@@SERVERNAME" | "@@SERVICENAME" | "@@LANGUAGE" => {
            SqlType::NVarChar { max: None }
        }
        "@@ROWCOUNT" | "@@ERROR" | "@@SPID" | "@@TRANCOUNT" | "@@NESTLEVEL" | "@@FETCH_STATUS"
        | "@@LOCK_TIMEOUT" => SqlType::Int,
        "@@IDENTITY" => SqlType::Decimal {
            precision: 38,
            scale: 0,
        },
        _ => SqlType::SqlVariant,
    }
}

fn infer_system_view_column_type(col_name: &str) -> SqlType {
    let lower = col_name.to_ascii_lowercase();
    if lower.starts_with("is_") || lower.starts_with("has_") {
        SqlType::Bit
    } else if lower.ends_with("_id")
        || lower == "precision"
        || lower == "scale"
        || lower == "max_length"
        || lower == "ordinal_position"
        || lower == "state"
        || lower == "compatibility_level"
    {
        SqlType::Int
    } else if lower.ends_with("_date") {
        SqlType::DateTime
    } else {
        SqlType::NVarChar { max: None }
    }
}

/// Merges two result types (e.g. from CASE branches or UNION columns), treating `SqlVariant`
/// (produced by `NULL` literals) as lowest precedence so concrete types win.
fn merge_result_types(a: &SqlType, b: &SqlType) -> SqlType {
    if matches!(a, SqlType::SqlVariant) {
        return b.clone();
    }
    if matches!(b, SqlType::SqlVariant) {
        return a.clone();
    }
    if det::is_active() && !det::is_raft_sql_v2() {
        return higher_precedence(a, b);
    }
    if let Some(((p1, s1), (p2, s2))) = decimal_pair(a, b) {
        let int = p1.saturating_sub(s1).max(p2.saturating_sub(s2));
        return fit_decimal(int.into(), s1.max(s2).into(), 0);
    }
    if a == b { return a.clone(); }
    // Texto e binário ficam com o maior dos tamanhos, e as datas, com a maior das escalas.
    if let Some((x, y)) = binary_len(a).zip(binary_len(b)) {
        return SqlType::VarBinary { max: x.zip(y).map(|(x, y)| x.max(y)) };
    }
    let text = |ty: &SqlType| match ty {
        SqlType::Char { len } | SqlType::NChar { len } => Some(Some(*len)),
        SqlType::VarChar { max } | SqlType::NVarChar { max } => Some(*max),
        _ => None,
    };
    if let Some((x, y)) = text(a).zip(text(b)) {
        let max = x.zip(y).map(|(x, y)| x.max(y));
        return if is_unicode_sql_type(a) || is_unicode_sql_type(b) {
            SqlType::NVarChar { max: max.filter(|&len| len <= 4000) }
        } else {
            SqlType::VarChar { max }
        };
    }
    let scale = date_scale(a).max(date_scale(b));
    match higher_precedence(a, b) {
        SqlType::Time { .. } => SqlType::Time { scale },
        SqlType::DateTime2 { .. } => SqlType::DateTime2 { scale },
        SqlType::DateTimeOffset { .. } => SqlType::DateTimeOffset { scale },
        other => other,
    }
}

/// Casas dos segundos; zero também para o que não é data nem hora.
fn date_scale(ty: &SqlType) -> u8 {
    match ty {
        SqlType::Time { scale } | SqlType::DateTime2 { scale } | SqlType::DateTimeOffset { scale } => *scale,
        SqlType::DateTime => 3,
        _ => 0,
    }
}

/// Tamanho de tipo binário (`Some(None)` é `max`); `None` para os outros tipos.
fn binary_len(ty: &SqlType) -> Option<Option<usize>> {
    match ty {
        SqlType::Binary { len } => Some(Some(*len)),
        SqlType::VarBinary { max } => Some(*max),
        _ => None,
    }
}

/// Precisão e escala dos dois lados numa conta exata em que ao menos um é `decimal`.
fn decimal_pair(a: &SqlType, b: &SqlType) -> Option<((u8, u8), (u8, u8))> {
    let exact = |ty: &SqlType| Some(match ty {
        SqlType::Decimal { precision, scale } | SqlType::Numeric { precision, scale } => (*precision, *scale),
        SqlType::Bit => (1, 0),
        SqlType::TinyInt => (3, 0),
        SqlType::SmallInt => (5, 0),
        SqlType::Int => (10, 0),
        SqlType::BigInt => (19, 0),
        SqlType::SmallMoney => (10, 4),
        SqlType::Money => (19, 4),
        _ => return None,
    });
    let decimal = |ty: &SqlType| matches!(ty, SqlType::Decimal { .. } | SqlType::Numeric { .. });
    if decimal(a) || decimal(b) { exact(a).zip(exact(b)) } else { None }
}

/// Acima de 38 dígitos o SQL Server corta a escala para preservar a parte inteira.
fn fit_decimal(int: u16, scale: u16, min_scale: u16) -> SqlType {
    let scale = scale.min(38u16.saturating_sub(int).max(min_scale));
    SqlType::Decimal { precision: (int + scale).min(38) as u8, scale: scale as u8 }
}

fn string_type_of(input: Option<&SqlType>) -> SqlType {
    if input.is_some_and(is_unicode_sql_type) {
        SqlType::NVarChar { max: None }
    } else {
        SqlType::VarChar { max: None }
    }
}

fn infer_binary_op_type(lt: &SqlType, op: BinOp, rt: &SqlType) -> SqlType {
    match op {
        BinOp::And
        | BinOp::Or
        | BinOp::Eq
        | BinOp::Ne
        | BinOp::Lt
        | BinOp::Gt
        | BinOp::Le
        | BinOp::Ge => SqlType::Bit,
        BinOp::Add => {
            if is_character_sql_type(lt) && is_character_sql_type(rt) {
                if is_unicode_sql_type(lt) || is_unicode_sql_type(rt) {
                    SqlType::NVarChar { max: None }
                } else {
                    SqlType::VarChar { max: None }
                }
            } else if let Some((x, y)) = binary_len(lt).zip(binary_len(rt)) {
                SqlType::VarBinary { max: x.zip(y).map(|(x, y)| (x + y).min(8000)) }
            } else {
                promote_arithmetic_type(lt, rt, op)
            }
        }
        BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod => promote_arithmetic_type(lt, rt, op),
        BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor => merge_result_types(lt, rt),
        // `||`: tipo de maior precedência entre os lados texto/binário (o outro lado vira texto).
        BinOp::Concat => {
            let is_bin = |t: &SqlType| matches!(t, SqlType::Binary { .. } | SqlType::VarBinary { .. });
            if is_bin(lt) && is_bin(rt) {
                SqlType::VarBinary { max: None }
            } else if is_unicode_sql_type(lt) || is_unicode_sql_type(rt) {
                SqlType::NVarChar { max: None }
            } else {
                SqlType::VarChar { max: None }
            }
        }
    }
}

fn promote_arithmetic_type(lt: &SqlType, rt: &SqlType, op: BinOp) -> SqlType {
    if matches!(lt, SqlType::SqlVariant) {
        return rt.clone();
    }
    if matches!(rt, SqlType::SqlVariant) {
        return lt.clone();
    }
    if let Some(((p1, s1), (p2, s2))) = decimal_pair(lt, rt) {
        let [p1, s1, p2, s2] = [p1, s1, p2, s2].map(u16::from);
        let (i1, i2) = (p1.saturating_sub(s1), p2.saturating_sub(s2));
        if det::is_active() && !det::is_raft_sql_v2() {
            if ![lt, rt].into_iter().all(|ty| matches!(ty, SqlType::Decimal { .. } | SqlType::Numeric { .. })) {
                return higher_precedence(lt, rt);
            }
            let (precision, scale) = match op {
                BinOp::Add | BinOp::Sub => (i1.max(i2) + 1 + s1.max(s2), s1.max(s2)),
                BinOp::Mul => (p1 + p2 + 1, s1 + s2),
                BinOp::Div => (38, 6.max(s1 + p2 + 1)),
                _ => (p1.max(p2), s1.max(s2)),
            };
            return SqlType::Decimal { precision: precision.min(38) as u8, scale: scale.min(38) as u8 };
        }
        let scale = s1.max(s2);
        return match op {
            BinOp::Add | BinOp::Sub => {
                let int = i1.max(i2);
                let scale = scale.min(38_u16.saturating_sub(int));
                SqlType::Decimal { precision: (int + scale + 1).min(38) as u8, scale: scale as u8 }
            }
            BinOp::Mul => fit_decimal(i1 + i2 + 1, s1 + s2, 6),
            BinOp::Div => fit_decimal(i1 + s2, 6.max(s1 + p2 + 1), 6),
            _ => fit_decimal(i1.min(i2), scale, 0),
        };
    }
    higher_precedence(lt, rt)
}
fn flatten_group_by(group_by: &[GroupByExpr]) -> Vec<Expr> {
    let mut out = Vec::new();
    for gb in group_by {
        match gb {
            GroupByExpr::Expr(e) => out.push(e.clone()),
            GroupByExpr::Rollup(es) | GroupByExpr::Cube(es) => out.extend(es.iter().cloned()),
            GroupByExpr::GroupingSets(sets) => {
                for set in sets {
                    out.extend(set.iter().cloned());
                }
            }
        }
    }
    out
}

/// Returns true if `expr` contains a direct aggregate function call (excluding window functions
/// with `OVER (...)` and excluding nested subqueries).
fn expr_contains_direct_aggregate(expr: &Expr) -> bool {
    match expr {
        Expr::Function {
            name, args, over, ..
        } => {
            if over.is_none() && is_aggregate_function_name(name.name()) {
                return true;
            }
            args.iter().any(|a| match a {
                FunctionArg::Star => false,
                FunctionArg::Expr(e) => expr_contains_direct_aggregate(e),
            })
        }
        Expr::Unary { expr, .. } | Expr::IsNull { expr, .. } | Expr::Collate { expr, .. } => {
            expr_contains_direct_aggregate(expr)
        }
        Expr::Cast { expr, .. } => expr_contains_direct_aggregate(expr),
        Expr::Convert { expr, style, .. } => {
            expr_contains_direct_aggregate(expr)
                || style
                    .as_deref()
                    .map(expr_contains_direct_aggregate)
                    .unwrap_or(false)
        }
        Expr::Binary { left, right, .. } | Expr::IsDistinctFrom { left, right, .. } => {
            expr_contains_direct_aggregate(left) || expr_contains_direct_aggregate(right)
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            expr_contains_direct_aggregate(expr)
                || expr_contains_direct_aggregate(low)
                || expr_contains_direct_aggregate(high)
        }
        Expr::Like {
            expr,
            pattern,
            escape,
            ..
        } => {
            expr_contains_direct_aggregate(expr)
                || expr_contains_direct_aggregate(pattern)
                || escape
                    .as_deref()
                    .map(expr_contains_direct_aggregate)
                    .unwrap_or(false)
        }
        Expr::InList { expr, list, .. } => {
            expr_contains_direct_aggregate(expr)
                || list.iter().any(expr_contains_direct_aggregate)
        }
        Expr::InSubquery { expr, .. } | Expr::QuantifiedCompare { left: expr, .. } => {
            expr_contains_direct_aggregate(expr)
        }
        Expr::Case {
            operand,
            when_clauses,
            else_result,
        } => {
            operand
                .as_deref()
                .map(expr_contains_direct_aggregate)
                .unwrap_or(false)
                || when_clauses.iter().any(|(c, t)| {
                    expr_contains_direct_aggregate(c) || expr_contains_direct_aggregate(t)
                })
                || else_result
                    .as_deref()
                    .map(expr_contains_direct_aggregate)
                    .unwrap_or(false)
        }
        // Do not descend into subqueries for outer aggregate detection.
        Expr::Subquery(_) | Expr::Exists { .. } => false,
        Expr::Literal(_)
        | Expr::Identifier(_)
        | Expr::CompoundIdentifier(_)
        | Expr::Variable(_)
        | Expr::Star
        | Expr::QualifiedStar(_)
        | Expr::Default => false,
    }
}

#[derive(Debug, Clone, PartialEq)]
enum NormalizedGroupKey {
    Column { table: String, col: String },
    Expr(Expr),
}

fn normalize_group_key(expr: &Expr, ctx: &BindContext) -> NormalizedGroupKey {
    match expr {
        Expr::Identifier(name) => {
            if let Ok((col, tbl)) = ctx.resolve_column(None, name) {
                return NormalizedGroupKey::Column {
                    table: tbl.to_ascii_lowercase(),
                    col: col.name.to_ascii_lowercase(),
                };
            }
            NormalizedGroupKey::Expr(expr.clone())
        }
        Expr::CompoundIdentifier(parts) if parts.len() >= 2 => {
            let qual = &parts[..parts.len() - 1];
            let col_name = &parts[parts.len() - 1];
            if let Ok((col, tbl)) = ctx.resolve_column(Some(qual), col_name) {
                return NormalizedGroupKey::Column {
                    table: tbl.to_ascii_lowercase(),
                    col: col.name.to_ascii_lowercase(),
                };
            }
            NormalizedGroupKey::Expr(expr.clone())
        }
        _ => NormalizedGroupKey::Expr(expr.clone()),
    }
}

fn validate_grouped_expr(
    expr: &Expr,
    group_keys: &[NormalizedGroupKey],
    ctx: &BindContext,
) -> CasResult<()> {
    // If the entire expression matches a GROUP BY key, it's valid.
    let key = normalize_group_key(expr, ctx);
    if group_keys.contains(&key) {
        return Ok(());
    }

    match expr {
        Expr::Literal(_) | Expr::Variable(_) | Expr::Default | Expr::Star | Expr::QualifiedStar(_) => {
            Ok(())
        }
        Expr::Identifier(name) => Err(sql_error_8120(name)),
        Expr::CompoundIdentifier(parts) => Err(sql_error_8120(&parts.join("."))),
        Expr::Function {
            name, args, over, ..
        } => {
            // Inside an aggregate call (without OVER), column refs are aggregated and valid!
            if over.is_none() && is_aggregate_function_name(name.name()) {
                return Ok(());
            }
            for a in args {
                if let FunctionArg::Expr(e) = a {
                    validate_grouped_expr(e, group_keys, ctx)?;
                }
            }
            if let Some(win) = over {
                for p in &win.partition_by {
                    validate_grouped_expr(p, group_keys, ctx)?;
                }
                for ob in &win.order_by {
                    validate_grouped_expr(&ob.expr, group_keys, ctx)?;
                }
            }
            Ok(())
        }
        Expr::Unary { expr, .. }
        | Expr::IsNull { expr, .. }
        | Expr::Cast { expr, .. }
        | Expr::Collate { expr, .. } => validate_grouped_expr(expr, group_keys, ctx),
        Expr::Convert { expr, style, .. } => {
            validate_grouped_expr(expr, group_keys, ctx)?;
            if let Some(st) = style {
                validate_grouped_expr(st, group_keys, ctx)?;
            }
            Ok(())
        }
        Expr::Binary { left, right, .. } | Expr::IsDistinctFrom { left, right, .. } => {
            validate_grouped_expr(left, group_keys, ctx)?;
            validate_grouped_expr(right, group_keys, ctx)
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            validate_grouped_expr(expr, group_keys, ctx)?;
            validate_grouped_expr(low, group_keys, ctx)?;
            validate_grouped_expr(high, group_keys, ctx)
        }
        Expr::Like {
            expr,
            pattern,
            escape,
            ..
        } => {
            validate_grouped_expr(expr, group_keys, ctx)?;
            validate_grouped_expr(pattern, group_keys, ctx)?;
            if let Some(esc) = escape {
                validate_grouped_expr(esc, group_keys, ctx)?;
            }
            Ok(())
        }
        Expr::InList { expr, list, .. } => {
            validate_grouped_expr(expr, group_keys, ctx)?;
            for item in list {
                validate_grouped_expr(item, group_keys, ctx)?;
            }
            Ok(())
        }
        Expr::InSubquery { expr, .. } | Expr::QuantifiedCompare { left: expr, .. } => {
            validate_grouped_expr(expr, group_keys, ctx)
        }
        Expr::Case {
            operand,
            when_clauses,
            else_result,
        } => {
            if let Some(op) = operand {
                validate_grouped_expr(op, group_keys, ctx)?;
            }
            for (c, t) in when_clauses {
                validate_grouped_expr(c, group_keys, ctx)?;
                validate_grouped_expr(t, group_keys, ctx)?;
            }
            if let Some(el) = else_result {
                validate_grouped_expr(el, group_keys, ctx)?;
            }
            Ok(())
        }
        Expr::Subquery(_) | Expr::Exists { .. } => Ok(()),
    }
}

// ============================================================================
// Unit Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_catalog(label: &str) -> (CatalogManager, PathBuf) {
        let n = TEST_SEQ.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "cassql_bind_test_{}_{}_{}",
            std::process::id(),
            label,
            n
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mut cat = CatalogManager::open(dir.clone()).expect("open catalog");
        cat.create_table(
            "dbo",
            "Users",
            vec![
                ColumnMeta::new("id", "int", false, true).with_identity(1, 1),
                ColumnMeta::new("name", "nvarchar(100)", false, false),
                ColumnMeta::new("age", "int", true, false),
                ColumnMeta::new("salary", "decimal(10, 2)", true, false),
            ],
        )
        .expect("create Users");
        cat.create_table(
            "dbo",
            "Orders",
            vec![
                ColumnMeta::new("id", "int", false, true),
                ColumnMeta::new("user_id", "int", false, false),
                ColumnMeta::new("total", "decimal(12, 2)", false, false),
                ColumnMeta::new("notes", "varchar(200)", true, false),
            ],
        )
        .expect("create Orders");
        (cat, dir)
    }

    fn bind_one(cat: &CatalogManager, sql: &str) -> CasResult<BoundStatement> {
        let stmts = parse_sql(sql)?;
        let binder = Binder::new(cat, "master");
        binder.bind_statement(&stmts[0])
    }

    #[test]
    fn test_wildcard_and_qualified_wildcard_expansion() {
        let (cat, dir) = temp_catalog("wildcard");
        let bound = bind_one(&cat, "SELECT * FROM Users").expect("bind SELECT *");
        let BoundStatement::Query(q) = bound else {
            panic!("expected BoundStatement::Query");
        };
        assert_eq!(q.output_columns.len(), 4);
        assert_eq!(q.output_columns[0].name, "id");
        assert_eq!(q.output_columns[0].data_type, SqlType::Int);
        assert_eq!(q.output_columns[1].name, "name");
        assert_eq!(
            q.output_columns[1].data_type,
            SqlType::NVarChar { max: Some(100) }
        );
        assert_eq!(
            q.output_columns[3].data_type,
            SqlType::Decimal {
                precision: 10,
                scale: 2
            }
        );

        let bound_q = bind_one(
            &cat,
            "SELECT u.*, o.total FROM dbo.Users u INNER JOIN dbo.Orders o ON u.id = o.user_id",
        )
        .expect("bind qualified wildcard");
        let BoundStatement::Query(q2) = bound_q else {
            panic!("expected Query");
        };
        assert_eq!(q2.output_columns.len(), 5);
        assert_eq!(q2.output_columns[4].name, "total");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_sql_errors_207_208_209() {
        let (cat, dir) = temp_catalog("errors");

        // Error 208: Invalid object name
        let err208 = bind_one(&cat, "SELECT * FROM DoesNotExist").unwrap_err();
        assert!(
            matches!(err208, CasError::Sql { number: 208, .. }),
            "expected SQL 208, got {:?}",
            err208
        );

        // Error 207: Invalid column name (unqualified & qualified)
        let err207a = bind_one(&cat, "SELECT ghost_col FROM Users").unwrap_err();
        assert!(
            matches!(err207a, CasError::Sql { number: 207, .. }),
            "expected SQL 207, got {:?}",
            err207a
        );
        let err207b = bind_one(&cat, "SELECT u.ghost_col FROM Users u").unwrap_err();
        assert!(
            matches!(err207b, CasError::Sql { number: 207, .. }),
            "expected SQL 207, got {:?}",
            err207b
        );

        // Error 209: Ambiguous column name (`id` exists in both Users and Orders)
        let err209 = bind_one(
            &cat,
            "SELECT id FROM Users u INNER JOIN Orders o ON u.id = o.user_id",
        )
        .unwrap_err();
        assert!(
            matches!(err209, CasError::Sql { number: 209, .. }),
            "expected SQL 209, got {:?}",
            err209
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_system_view_resolution() {
        let (cat, dir) = temp_catalog("sysviews");

        let b1 = bind_one(&cat, "SELECT name, database_id FROM sys.databases")
            .expect("bind sys.databases");
        let BoundStatement::Query(q1) = b1 else {
            panic!("expected query");
        };
        if let BoundSetExpr::Select(sel) = &q1.body {
            assert_eq!(sel.from.len(), 1);
            assert!(sel.from[0].is_system_view);
            assert_eq!(sel.from[0].schema, "sys");
            assert_eq!(sel.from[0].name, "databases");
        } else {
            panic!("expected select");
        }
        assert_eq!(q1.output_columns.len(), 2);

        let b2 = bind_one(&cat, "SELECT TABLE_NAME FROM INFORMATION_SCHEMA.TABLES")
            .expect("bind INFORMATION_SCHEMA.TABLES");
        let BoundStatement::Query(q2) = b2 else {
            panic!("expected query");
        };
        assert_eq!(q2.output_columns[0].name, "TABLE_NAME");

        let bound = bind_one(&cat, "SELECT cluster_type, version FROM sys.AVAILABILITY_GROUPS").unwrap();
        let BoundStatement::Query(hadr) = bound else { panic!("esperado SELECT") };
        assert_eq!(hadr.output_columns[0].data_type, SqlType::TinyInt);
        assert_eq!(hadr.output_columns[1].data_type, SqlType::SmallInt);

        // Invalid column on system view -> error 207
        let err = bind_one(&cat, "SELECT bogus_col FROM sys.tables").unwrap_err();
        assert!(matches!(err, CasError::Sql { number: 207, .. }));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_expression_type_inference() {
        let (cat, dir) = temp_catalog("types");
        let bound = bind_one(
            &cat,
            "SELECT \
                1 + 2 AS int_sum, \
                age + salary AS promo_dec, \
                CAST(age AS VARCHAR(20)) AS age_str, \
                CONVERT(BIGINT, id) AS big_id, \
                CASE WHEN age > 18 THEN salary ELSE 0 END AS case_val, \
                UPPER(name) AS up_name, \
                LEN(name) AS name_len, \
                GETDATE() AS now_ts \
             FROM Users",
        )
        .expect("bind type inference query");

        let BoundStatement::Query(q) = bound else {
            panic!("expected query");
        };
        assert_eq!(q.output_columns[0].data_type, SqlType::Int);
        assert_eq!(
            q.output_columns[1].data_type,
            SqlType::Decimal {
                precision: 13,
                scale: 2
            }
        );
        assert_eq!(
            q.output_columns[2].data_type,
            SqlType::VarChar { max: Some(20) }
        );
        assert_eq!(q.output_columns[3].data_type, SqlType::BigInt);
        assert_eq!(
            q.output_columns[4].data_type,
            SqlType::Decimal {
                precision: 12,
                scale: 2
            }
        );
        assert_eq!(
            q.output_columns[5].data_type,
            SqlType::NVarChar { max: None }
        );
        assert_eq!(q.output_columns[6].data_type, SqlType::Int);
        assert_eq!(q.output_columns[7].data_type, SqlType::DateTime);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_group_by_and_aggregate_validation() {
        let (cat, dir) = temp_catalog("groupby");

        // Valid GROUP BY + HAVING
        let ok = bind_one(
            &cat,
            "SELECT user_id, COUNT(*) AS cnt, SUM(total) AS grand_total \
             FROM Orders GROUP BY user_id HAVING SUM(total) > 100",
        )
        .expect("valid GROUP BY");
        let BoundStatement::Query(q) = ok else {
            panic!("expected query");
        };
        assert_eq!(q.output_columns[1].data_type, SqlType::Int);
        assert_eq!(
            q.output_columns[2].data_type,
            SqlType::Decimal {
                precision: 38,
                scale: 2
            }
        );

        // Invalid: non-grouped column `notes` in SELECT list -> error 8120
        let err8120 = bind_one(
            &cat,
            "SELECT user_id, notes, COUNT(*) FROM Orders GROUP BY user_id",
        )
        .unwrap_err();
        assert!(
            matches!(err8120, CasError::Sql { number: 8120, .. }),
            "expected SQL 8120, got {:?}",
            err8120
        );

        // Invalid: aggregate in WHERE -> error 147
        let err147 = bind_one(&cat, "SELECT user_id FROM Orders WHERE COUNT(*) > 1").unwrap_err();
        assert!(
            matches!(err147, CasError::Sql { number: 147, .. }),
            "expected SQL 147, got {:?}",
            err147
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_insert_and_update_validation() {
        let (cat, dir) = temp_catalog("dml");

        // Valid INSERT with explicit column list
        let ins_ok = bind_one(
            &cat,
            "INSERT INTO Users (name, age, salary) VALUES (N'Alice', 30, 5000.00)",
        )
        .expect("valid INSERT");
        assert!(matches!(ins_ok, BoundStatement::Insert(_)));

        // Invalid INSERT: bad column name -> error 207
        let ins_bad_col = bind_one(&cat, "INSERT INTO Users (nonexistent) VALUES (1)").unwrap_err();
        assert!(matches!(ins_bad_col, CasError::Sql { number: 207, .. }));

        // Invalid INSERT: wrong value count -> error 213
        let ins_bad_cnt =
            bind_one(&cat, "INSERT INTO Users (name, age) VALUES (N'Alice')").unwrap_err();
        assert!(matches!(ins_bad_cnt, CasError::Sql { number: 213, .. }));

        // Invalid INSERT: duplicate column -> error 264
        let ins_dup =
            bind_one(&cat, "INSERT INTO Users (name, name) VALUES (N'A', N'B')").unwrap_err();
        assert!(matches!(ins_dup, CasError::Sql { number: 264, .. }));

        // Valid UPDATE
        let upd_ok = bind_one(
            &cat,
            "UPDATE Users SET age = age + 1, salary = 6000.00 WHERE id = 1",
        )
        .expect("valid UPDATE");
        assert!(matches!(upd_ok, BoundStatement::Update(_)));

        // Invalid UPDATE: unknown column on LHS -> error 207
        let upd_bad = bind_one(&cat, "UPDATE Users SET bogus = 1 WHERE id = 1").unwrap_err();
        assert!(matches!(upd_bad, CasError::Sql { number: 207, .. }));

        // Invalid UPDATE: unknown table -> error 208
        let upd_no_tbl = bind_one(&cat, "UPDATE GhostTable SET a = 1").unwrap_err();
        assert!(matches!(upd_no_tbl, CasError::Sql { number: 208, .. }));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_cte_and_derived_table_binding() {
        let (cat, dir) = temp_catalog("cte");
        let bound = bind_one(
            &cat,
            "WITH BigOrders AS (SELECT user_id, total FROM Orders WHERE total > 50) \
             SELECT u.name, b.total FROM Users u JOIN BigOrders b ON u.id = b.user_id",
        )
        .expect("bind CTE query");
        let BoundStatement::Query(q) = bound else {
            panic!("expected query");
        };
        assert_eq!(q.ctes.len(), 1);
        assert_eq!(q.output_columns.len(), 2);
        assert_eq!(q.output_columns[0].name, "name");
        assert_eq!(q.output_columns[1].name, "total");

        let derived = bind_one(
            &cat,
            "SELECT d.u_name FROM (SELECT name AS u_name FROM Users) AS d",
        )
        .expect("bind derived table");
        let BoundStatement::Query(dq) = derived else {
            panic!("expected query");
        };
        assert_eq!(dq.output_columns[0].name, "u_name");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_update_from_delete_recursive_cte_and_view_binding() {
        let (mut cat, dir) = temp_catalog("advanced");
        cat.create_view("dbo", "ActiveUsers", "SELECT id, name FROM Users WHERE age >= 18")
            .expect("create view");
        cat.create_synonym("dbo", "UserAlias", "dbo.Users")
            .expect("create synonym");

        // View binding
        let vq = bind_one(&cat, "SELECT * FROM dbo.ActiveUsers").expect("bind view");
        let BoundStatement::Query(vq) = vq else {
            panic!("expected query");
        };
        assert_eq!(vq.output_columns.len(), 2);
        assert_eq!(vq.output_columns[1].name, "name");

        // Synonym binding
        let sq = bind_one(&cat, "SELECT id, salary FROM UserAlias").expect("bind synonym");
        assert!(matches!(sq, BoundStatement::Query(_)));

        // UPDATE ... FROM using alias target
        let upd_from = bind_one(
            &cat,
            "UPDATE u SET u.salary = u.salary + o.total \
             FROM Users u INNER JOIN Orders o ON u.id = o.user_id \
             WHERE o.total > 10",
        )
        .expect("bind UPDATE ... FROM");
        assert!(matches!(upd_from, BoundStatement::Update(_)));

        // DELETE binding + invalid column in WHERE -> error 207
        let del_ok = bind_one(&cat, "DELETE FROM Orders WHERE total < 0").expect("bind DELETE");
        assert!(matches!(del_ok, BoundStatement::Delete(_)));
        let del_bad = bind_one(&cat, "DELETE FROM Orders WHERE ghost = 1").unwrap_err();
        assert!(matches!(del_bad, CasError::Sql { number: 207, .. }));

        // Recursive CTE
        let rec = bind_one(
            &cat,
            "WITH Nums AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM Nums WHERE n < 5) \
             SELECT n FROM Nums ORDER BY n",
        )
        .expect("bind recursive CTE");
        assert!(matches!(rec, BoundStatement::Query(_)));

        // Correlated subquery
        let corr = bind_one(
            &cat,
            "SELECT u.name FROM Users u \
             WHERE EXISTS (SELECT 1 FROM Orders o WHERE o.user_id = u.id)",
        )
        .expect("bind correlated EXISTS");
        assert!(matches!(corr, BoundStatement::Query(_)));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
