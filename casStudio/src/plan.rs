//! Plano de execucao estimado do casStudio.
//!
//! O casSQL aceita `SET SHOWPLAN_*` mas nao devolve plano; o casStudio monta o plano a partir da
//! AST do proprio parser do casSQL (`cassql_sql_parser`) e dos metadados das tabelas (linhas,
//! paginas, indices), que o handler de `/api/plan` busca no servidor antes de chamar `build`.
//!
//! CONTRATO (nao mude as assinaturas: `api.rs` depende delas):
//! - `referenced_tables(sql)` lista as tabelas citadas (para o handler buscar os metadados).
//! - `build(sql, meta, default_db, actual_rows)` devolve `{"plans":[{statement, batch, text, xml, root}]}`.
//!   A chave de `meta` e `TableRef::key(default_db)`.

use cassql_sql_parser::*;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IndexMeta {
    pub name: String,
    pub clustered: bool,
    pub unique: bool,
    pub primary: bool,
    pub columns: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TableMeta {
    pub rows: u64,
    pub pages: u64,
    pub columns: Vec<String>,
    pub indexes: Vec<IndexMeta>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TableRef {
    pub db: Option<String>,
    pub schema: String,
    pub table: String,
}

impl TableRef {
    /// Chave normalizada `db.schema.tabela` (minusculas) usada no mapa de metadados.
    pub fn key(&self, default_db: &str) -> String {
        format!(
            "{}.{}.{}",
            self.db.as_deref().unwrap_or(default_db),
            self.schema,
            self.table
        )
        .to_ascii_lowercase()
    }
}

// ---------------------------------------------------------------------------------------------
// Utilitarios sobre a AST
// ---------------------------------------------------------------------------------------------

fn qn(s: &str) -> String {
    format!("[{}]", s.replace(']', "]]"))
}

fn is_temp_name(n: &ObjectName) -> bool {
    n.name().starts_with('#') || n.name().starts_with('@')
}

fn table_ref(n: &ObjectName) -> TableRef {
    TableRef {
        db: n.database().filter(|d| !d.is_empty()).map(String::from),
        schema: n.schema().filter(|s| !s.is_empty()).unwrap_or("dbo").to_string(),
        table: n.name().to_string(),
    }
}

fn kids(e: &Expr) -> Vec<&Expr> {
    let mut v: Vec<&Expr> = Vec::new();
    match e {
        Expr::Unary { expr, .. }
        | Expr::IsNull { expr, .. }
        | Expr::Cast { expr, .. }
        | Expr::Collate { expr, .. }
        | Expr::InSubquery { expr, .. } => v.push(expr),
        Expr::Binary { left, right, .. } | Expr::IsDistinctFrom { left, right, .. } => {
            v.push(left);
            v.push(right);
        }
        Expr::QuantifiedCompare { left, .. } => v.push(left),
        Expr::InList { expr, list, .. } => {
            v.push(expr);
            v.extend(list.iter());
        }
        Expr::Between { expr, low, high, .. } => {
            v.push(expr);
            v.push(low);
            v.push(high);
        }
        Expr::Like { expr, pattern, escape, .. } => {
            v.push(expr);
            v.push(pattern);
            if let Some(x) = escape {
                v.push(x);
            }
        }
        Expr::Case { operand, when_clauses, else_result } => {
            if let Some(o) = operand {
                v.push(o);
            }
            for (c, r) in when_clauses {
                v.push(c);
                v.push(r);
            }
            if let Some(x) = else_result {
                v.push(x);
            }
        }
        Expr::Convert { expr, style, .. } => {
            v.push(expr);
            if let Some(s) = style {
                v.push(s);
            }
        }
        Expr::Function { args, over, within_group, .. } => {
            for a in args {
                if let FunctionArg::Expr(x) = a {
                    v.push(x);
                }
            }
            if let Some(w) = over {
                v.extend(w.partition_by.iter());
                v.extend(w.order_by.iter().map(|o| &o.expr));
            }
            v.extend(within_group.iter().map(|o| &o.expr));
        }
        _ => {}
    }
    v
}

fn subqueries(e: &Expr) -> Vec<&Query> {
    match e {
        Expr::QuantifiedCompare { subquery, .. }
        | Expr::InSubquery { subquery, .. }
        | Expr::Exists { subquery, .. } => vec![subquery],
        Expr::Subquery(q) => vec![q],
        _ => vec![],
    }
}

fn walk<'a>(e: &'a Expr, f: &mut dyn FnMut(&'a Expr)) {
    f(e);
    for k in kids(e) {
        walk(k, f);
    }
}

const AGGS: [&str; 17] = [
    "count", "count_big", "sum", "avg", "min", "max", "stdev", "stdevp", "var", "varp", "string_agg",
    "checksum_agg", "grouping", "approx_count_distinct", "product", "json_objectagg", "json_arrayagg",
];

fn is_agg_call(e: &Expr) -> bool {
    matches!(e, Expr::Function { name, over: None, .. }
        if AGGS.contains(&name.name().to_ascii_lowercase().as_str()))
}

fn has_window(e: &Expr) -> bool {
    let mut r = false;
    walk(e, &mut |x| r |= matches!(x, Expr::Function { over: Some(_), .. }));
    r
}

/// Colunas citadas por uma expressao: (qualificador, coluna), em minusculas.
fn expr_cols(e: &Expr, out: &mut Vec<(Option<String>, String)>) {
    walk(e, &mut |x| match x {
        Expr::Identifier(c) => out.push((None, c.to_lowercase())),
        Expr::CompoundIdentifier(p) if p.len() >= 2 => {
            out.push((Some(p[p.len() - 2].to_lowercase()), p[p.len() - 1].to_lowercase()))
        }
        _ => {}
    });
}

fn conjuncts<'a>(e: &'a Expr, out: &mut Vec<&'a Expr>) {
    match e {
        Expr::Binary { left, op: BinOp::And, right } => {
            conjuncts(left, out);
            conjuncts(right, out);
        }
        _ => out.push(e),
    }
}

// ---------------------------------------------------------------------------------------------
// Formatacao de expressoes (como o SHOWPLAN: [col]=(5), N'texto')
// ---------------------------------------------------------------------------------------------

fn fmt_type(t: &DataType) -> String {
    let ml = |m: &Option<MaxOrLen>| match m {
        Some(MaxOrLen::Max) => "(max)".to_string(),
        Some(MaxOrLen::Len(n)) => format!("({n})"),
        None => String::new(),
    };
    match t {
        DataType::TinyInt => "tinyint".into(),
        DataType::SmallInt => "smallint".into(),
        DataType::Int => "int".into(),
        DataType::BigInt => "bigint".into(),
        DataType::Bit => "bit".into(),
        DataType::Decimal(p, s) | DataType::Numeric(p, s) => {
            let n = if matches!(t, DataType::Decimal(..)) { "decimal" } else { "numeric" };
            match (p, s) {
                (Some(p), Some(s)) => format!("{n}({p},{s})"),
                (Some(p), None) => format!("{n}({p})"),
                _ => n.into(),
            }
        }
        DataType::Money => "money".into(),
        DataType::SmallMoney => "smallmoney".into(),
        DataType::Float(Some(n)) => format!("float({n})"),
        DataType::Float(None) => "float".into(),
        DataType::Real => "real".into(),
        DataType::Char(n) => format!("char{}", n.map(|n| format!("({n})")).unwrap_or_default()),
        DataType::NChar(n) => format!("nchar{}", n.map(|n| format!("({n})")).unwrap_or_default()),
        DataType::Binary(n) => format!("binary{}", n.map(|n| format!("({n})")).unwrap_or_default()),
        DataType::Varchar(m) => format!("varchar{}", ml(m)),
        DataType::NVarchar(m) => format!("nvarchar{}", ml(m)),
        DataType::VarBinary(m) => format!("varbinary{}", ml(m)),
        DataType::Text => "text".into(),
        DataType::NText => "ntext".into(),
        DataType::Image => "image".into(),
        DataType::Date => "date".into(),
        DataType::Time(n) => format!("time{}", n.map(|n| format!("({n})")).unwrap_or_default()),
        DataType::DateTime => "datetime".into(),
        DataType::DateTime2(n) => format!("datetime2{}", n.map(|n| format!("({n})")).unwrap_or_default()),
        DataType::SmallDateTime => "smalldatetime".into(),
        DataType::DateTimeOffset(n) => {
            format!("datetimeoffset{}", n.map(|n| format!("({n})")).unwrap_or_default())
        }
        DataType::UniqueIdentifier => "uniqueidentifier".into(),
        DataType::Xml => "xml".into(),
        DataType::SqlVariant => "sql_variant".into(),
        DataType::RowVersion => "rowversion".into(),
        DataType::Timestamp => "timestamp".into(),
        DataType::Custom(n) => n.full_name(),
    }
}

fn fmt_lit(l: &Literal) -> String {
    match l {
        Literal::Null => "NULL".into(),
        Literal::Int(i) => format!("({i})"),
        Literal::Float(f) => format!("({f})"),
        Literal::Decimal(s) => format!("({s})"),
        Literal::String(s) => format!("'{}'", s.replace('\'', "''")),
        Literal::NString(s) => format!("N'{}'", s.replace('\'', "''")),
        Literal::Hex(b) => format!("0x{}", b.iter().map(|x| format!("{x:02X}")).collect::<String>()),
        Literal::Bool(b) => format!("({})", *b as u8),
    }
}

fn op_str(op: BinOp) -> &'static str {
    match op {
        BinOp::Or => " OR ",
        BinOp::And => " AND ",
        BinOp::Eq => "=",
        BinOp::Ne => "<>",
        BinOp::Lt => "<",
        BinOp::Gt => ">",
        BinOp::Le => "<=",
        BinOp::Ge => ">=",
        BinOp::Add => "+",
        BinOp::Sub => "-",
        BinOp::Mul => "*",
        BinOp::Div => "/",
        BinOp::Mod => "%",
        BinOp::BitAnd => "&",
        BinOp::BitOr => "|",
        BinOp::BitXor => "^",
        BinOp::Concat => "||",
    }
}


fn fmt_list(v: &[Expr], cr: Cr) -> String {
    v.iter().map(|x| fmt_x(x, cr)).collect::<Vec<_>>().join(",")
}

fn fmt_x(e: &Expr, cr: Cr) -> String {
    match e {
        Expr::Literal(l) => fmt_lit(l),
        Expr::Identifier(s) => cr(std::slice::from_ref(s)),
        Expr::CompoundIdentifier(p) => cr(p),
        Expr::Variable(v) => v.clone(),
        Expr::Star => "*".into(),
        Expr::QualifiedStar(p) => format!("{}.*", cr(p)),
        Expr::Unary { op, expr } => {
            let o = match op {
                UnaryOp::Plus => "+",
                UnaryOp::Minus => "-",
                UnaryOp::Not => "NOT ",
                UnaryOp::BitNot => "~",
            };
            format!("{o}{}", fmt_x(expr, cr))
        }
        Expr::Binary { left, op, right } => {
            let (l, r) = (fmt_x(left, cr), fmt_x(right, cr));
            if matches!(op, BinOp::Or) {
                format!("({l}{}{r})", op_str(*op))
            } else {
                format!("{l}{}{r}", op_str(*op))
            }
        }
        Expr::QuantifiedCompare { left, op, quantifier, .. } => {
            let q = match quantifier {
                Quantifier::Any => "ANY",
                Quantifier::All => "ALL",
                Quantifier::Some => "SOME",
            };
            format!("{}{} {q}(subconsulta)", fmt_x(left, cr), op_str(*op))
        }
        Expr::IsNull { expr, negated } => {
            format!("{} IS {}NULL", fmt_x(expr, cr), if *negated { "NOT " } else { "" })
        }
        Expr::IsDistinctFrom { left, right, negated } => format!(
            "{} IS {}DISTINCT FROM {}",
            fmt_x(left, cr),
            if *negated { "NOT " } else { "" },
            fmt_x(right, cr)
        ),
        Expr::InList { expr, list, negated } => {
            format!("{} {}IN ({})", fmt_x(expr, cr), if *negated { "NOT " } else { "" }, fmt_list(list, cr))
        }
        Expr::InSubquery { expr, negated, .. } => {
            format!("{} {}IN (subconsulta)", fmt_x(expr, cr), if *negated { "NOT " } else { "" })
        }
        Expr::Between { expr, low, high, negated } => format!(
            "{} {}BETWEEN {} AND {}",
            fmt_x(expr, cr),
            if *negated { "NOT " } else { "" },
            fmt_x(low, cr),
            fmt_x(high, cr)
        ),
        Expr::Like { expr, pattern, negated, .. } => {
            format!("{} {}like {}", fmt_x(expr, cr), if *negated { "NOT " } else { "" }, fmt_x(pattern, cr))
        }
        Expr::Exists { negated, .. } => format!("{}EXISTS(subconsulta)", if *negated { "NOT " } else { "" }),
        Expr::Case { operand, when_clauses, else_result } => {
            let mut s = String::from("CASE");
            if let Some(o) = operand {
                s += &format!(" {}", fmt_x(o, cr));
            }
            for (c, r) in when_clauses {
                s += &format!(" WHEN {} THEN {}", fmt_x(c, cr), fmt_x(r, cr));
            }
            if let Some(x) = else_result {
                s += &format!(" ELSE {}", fmt_x(x, cr));
            }
            s + " END"
        }
        Expr::Cast { expr, data_type, try_cast } => format!(
            "{}({} AS {})",
            if *try_cast { "TRY_CAST" } else { "CAST" },
            fmt_x(expr, cr),
            fmt_type(data_type)
        ),
        Expr::Convert { data_type, expr, try_convert, .. } => format!(
            "{}({},{})",
            if *try_convert { "TRY_CONVERT" } else { "CONVERT" },
            fmt_type(data_type),
            fmt_x(expr, cr)
        ),
        Expr::Function { name, distinct, args, .. } => {
            let a = args
                .iter()
                .map(|a| match a {
                    FunctionArg::Star => "*".to_string(),
                    FunctionArg::Expr(x) => fmt_x(x, cr),
                })
                .collect::<Vec<_>>()
                .join(",");
            format!("{}({}{})", name.full_name().to_uppercase(), if *distinct { "DISTINCT " } else { "" }, a)
        }
        Expr::Subquery(_) => "(subconsulta)".into(),
        Expr::Collate { expr, collation } => format!("{} COLLATE {collation}", fmt_x(expr, cr)),
        Expr::Default => "DEFAULT".into(),
    }
}

type Cr<'a> = &'a dyn Fn(&[String]) -> String;

fn fmt_expr(e: &Expr) -> String {
    fmt_x(e, &|p: &[String]| p.iter().map(|x| qn(x)).collect::<Vec<_>>().join("."))
}


// ---------------------------------------------------------------------------------------------
// No do plano, custos e saidas (JSON, texto SHOWPLAN, XML)
// ---------------------------------------------------------------------------------------------

const IO_FIRST: f64 = 0.003125;
const IO_SEQ: f64 = 0.00074074;
const CPU_FIRST: f64 = 0.0001581;
const CPU_ROW: f64 = 0.0000011;
const CPU_NL: f64 = 0.00000418;
const DEFAULT_ROWS: f64 = 1000.0;

#[derive(Debug, Clone, Default)]
struct ObjRef {
    db: String,
    schema: String,
    table: String,
    index: Option<String>,
    kind: &'static str,
}

impl ObjRef {
    fn display(&self) -> String {
        let mut s = format!("{}.{}.{}", qn(&self.db), qn(&self.schema), qn(&self.table));
        if let Some(i) = &self.index {
            s += &format!(".{}", qn(i));
        }
        s
    }
}

/// Coluna de ordenacao: (alias da fonte, coluna), em minusculas.
type OrderCol = (String, String);
/// Chave de ordenacao/agrupamento: (coluna conhecida, texto no plano, crescente).
type SortKey = (Option<OrderCol>, String, bool);

#[derive(Debug, Clone, Default)]
struct Node {
    op: String,
    logical: String,
    obj: Option<ObjRef>,
    /// Argumentos do SHOWPLAN_TEXT (entre parenteses).
    args: String,
    est_rows: f64,
    actual: Option<u64>,
    io: f64,
    cpu: f64,
    execs: f64,
    output: Vec<String>,
    predicate: Option<String>,
    seek: Option<String>,
    ordered: bool,
    need_order: bool,
    backward: bool,
    /// Ordenacao fornecida pelo no: (alias, coluna) em minusculas.
    order: Vec<(String, String)>,
    warnings: Vec<String>,
    children: Vec<Node>,
    /// Detalhes por tipo de operador para o XML: (papel, expressao).
    extra: Vec<(&'static str, String)>,
    id: usize,
    total: f64,
}

impl Node {
    fn new(op: &str, logical: &str, rows: f64) -> Node {
        Node { op: op.into(), logical: logical.into(), est_rows: rows, execs: 1.0, ..Default::default() }
    }

    fn with_cost(mut self, io: f64, cpu: f64) -> Node {
        self.io = io;
        self.cpu = cpu;
        self
    }

    fn op_cost(&self) -> f64 {
        (self.io + self.cpu) * self.execs
    }

    fn subtree(&self) -> f64 {
        self.op_cost() + self.children.iter().map(|c| c.subtree()).sum::<f64>()
    }

    fn scale_execs(&mut self, f: f64) {
        self.execs *= f;
        for c in &mut self.children {
            c.scale_execs(f);
        }
    }

    fn row_size(&self) -> f64 {
        9.0 + 7.0 * self.output.len().max(1) as f64
    }

    fn object_string(&self) -> String {
        self.obj.as_ref().map(|o| o.display()).unwrap_or_default()
    }

    fn assign(&mut self, next: &mut usize, total: f64) {
        self.id = *next;
        *next += 1;
        self.total = total;
        for c in &mut self.children {
            c.assign(next, total);
        }
    }

    fn to_json(&self) -> Value {
        let pct = if self.total > 0.0 { self.op_cost() / self.total * 100.0 } else { 0.0 };
        let mut v = json!({
            "id": self.id,
            "op": self.op,
            "logical_op": self.logical,
            "object": self.object_string(),
            "est_rows": r6(self.est_rows),
            "est_cost": r7(self.op_cost()),
            "est_io": r7(self.io),
            "est_cpu": r7(self.cpu),
            "cost_pct": (pct * 100.0).round() / 100.0,
            "subtree_cost": r7(self.subtree()),
            "executions": r6(self.execs),
            "avg_row_size": self.row_size().round(),
            "output": self.output,
            "ordered": self.need_order || (self.seek.is_some() && !matches!(self.op.as_str(), "Key Lookup" | "RID Lookup")),
            "scan_direction": if self.backward { "BACKWARD" } else { "FORWARD" },
            "args": self.args,
            "warnings": self.warnings.iter().map(|w| crate::i18n::tr(w)).collect::<Vec<_>>(),
            "children": self.children.iter().map(|c| c.to_json()).collect::<Vec<_>>(),
        });
        let m = v.as_object_mut().unwrap();
        if let Some(a) = self.actual {
            m.insert("actual_rows".into(), json!(a));
        }
        if let Some(p) = &self.predicate {
            m.insert("predicate".into(), json!(p));
        }
        if let Some(p) = &self.seek {
            m.insert("seek_predicate".into(), json!(p));
        }
        v
    }

    fn text_line(&self) -> String {
        if self.args.is_empty() {
            self.op.clone()
        } else {
            format!("{}({})", self.op, self.args)
        }
    }
}

fn r6(x: f64) -> f64 {
    (x * 1e6).round() / 1e6
}
fn r7(x: f64) -> f64 {
    (x * 1e7).round() / 1e7
}

fn is_stmt_root(n: &Node) -> bool {
    matches!(n.op.as_str(), "SELECT" | "INSERT" | "UPDATE" | "DELETE" | "MERGE" | "SELECT INTO")
}

/// Plano em texto no formato `SET SHOWPLAN_TEXT ON`.
fn text_tree(stmt: &str, root: &Node) -> String {
    let mut out = String::new();
    out += &stmt.split_whitespace().collect::<Vec<_>>().join(" ");
    out.push('\n');
    fn rec(n: &Node, lead: &str, last: bool, out: &mut String) {
        out.push_str(lead);
        out.push_str("|--");
        out.push_str(&n.text_line());
        out.push('\n');
        let child_lead = format!("{}{}", lead, if last { "     " } else { "|    " });
        let k = n.children.len();
        for (i, c) in n.children.iter().enumerate() {
            rec(c, &child_lead, i + 1 == k, out);
        }
    }
    let tops: Vec<&Node> = if is_stmt_root(root) { root.children.iter().collect() } else { vec![root] };
    let skip = !is_stmt_root(root) && root.children.is_empty() && root.cost_free();
    if !skip {
        let k = tops.len();
        for (i, c) in tops.iter().enumerate() {
            rec(c, "  ", i + 1 == k, &mut out);
        }
    }
    out
}

impl Node {
    /// Instrucao sem plano (DDL, SET, DECLARE...): custo zero e sem filhos.
    fn cost_free(&self) -> bool {
        self.children.is_empty() && self.io == 0.0 && self.cpu == 0.0
    }
}

// ---------------------------------------------------------------------------------------------
// XML (ShowPlanXML simplificado, mas valido)
// ---------------------------------------------------------------------------------------------

fn xe(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => o.push_str("&amp;"),
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '"' => o.push_str("&quot;"),
            '\'' => o.push_str("&apos;"),
            c if (c as u32) < 0x20 && c != '\n' && c != '\r' && c != '\t' => {}
            c => o.push(c),
        }
    }
    o
}

fn col_ref(out: &mut String, c: &str) {
    // c = "[db].[schema].[tabela].[coluna]" ou "[Expr1002]"
    let parts: Vec<&str> = c.split("].[").collect();
    let clean = |s: &str| s.trim_start_matches('[').trim_end_matches(']').to_string();
    if parts.len() == 4 {
        out.push_str(&format!(
            "<ColumnReference Database=\"[{}]\" Schema=\"[{}]\" Table=\"[{}]\" Column=\"{}\"/>",
            xe(&clean(parts[0])),
            xe(&clean(parts[1])),
            xe(&clean(parts[2])),
            xe(&clean(parts[3]))
        ));
    } else {
        out.push_str(&format!("<ColumnReference Column=\"{}\"/>", xe(&clean(parts.last().copied().unwrap_or("")))));
    }
}

fn scalar(out: &mut String, s: &str) {
    out.push_str(&format!("<ScalarOperator ScalarString=\"{}\"/>", xe(s)));
}

fn xml_relop(n: &Node, out: &mut String) {
    out.push_str(&format!(
        "<RelOp AvgRowSize=\"{}\" EstimateCPU=\"{}\" EstimateIO=\"{}\" EstimateRebinds=\"0\" EstimateRewinds=\"0\" EstimatedExecutionMode=\"Row\" EstimateRows=\"{}\" LogicalOp=\"{}\" NodeId=\"{}\" Parallel=\"0\" PhysicalOp=\"{}\" EstimatedTotalSubtreeCost=\"{}\">",
        n.row_size().round(),
        r7(n.cpu),
        r7(n.io),
        r6(n.est_rows),
        xe(&n.logical),
        n.id.saturating_sub(1),
        xe(&n.op),
        r7(n.subtree())
    ));
    out.push_str("<OutputList>");
    for c in &n.output {
        col_ref(out, c);
    }
    out.push_str("</OutputList>");
    if !n.warnings.is_empty() {
        out.push_str("<Warnings>");
        for w in &n.warnings {
            let w = &crate::i18n::tr(w);
            out.push_str(&format!("<PlanAffectingConvert ConvertIssue=\"Mensagem\" Expression=\"{}\"/>", xe(w)));
        }
        out.push_str("</Warnings>");
    }
    let is_scan = matches!(
        n.op.as_str(),
        "Clustered Index Scan" | "Clustered Index Seek" | "Index Scan" | "Index Seek" | "Table Scan" | "Key Lookup" | "RID Lookup"
    );
    let tag = if is_scan {
        if n.op == "Table Scan" { "TableScan" } else { "IndexScan" }
    } else {
        match n.op.as_str() {
            "Nested Loops" => "NestedLoops",
            "Hash Match" => "Hash",
            "Merge Join" => "Merge",
            "Sort" => "Sort",
            "Top" => "Top",
            "Compute Scalar" | "Sequence Project" => "ComputeScalar",
            "Stream Aggregate" => "StreamAggregate",
            "Filter" => "Filter",
            "Concatenation" => "Concat",
            "Constant Scan" => "ConstantScan",
            "Segment" => "Segment",
            "Table Valued Function" => "TableValuedFunction",
            o if o.contains("Insert") || o.contains("Update") || o.contains("Delete") || o.contains("Merge") => "Update",
            _ => "GenericOp",
        }
    };
    let mut attrs = String::new();
    if is_scan {
        if n.op == "Table Scan" {
            attrs += " Ordered=\"0\" ForcedIndex=\"0\" ForceScan=\"0\" NoExpandHint=\"0\"";
        } else {
            attrs += &format!(
                " Ordered=\"{}\" ScanDirection=\"{}\" ForcedIndex=\"0\" ForceSeek=\"0\" ForceScan=\"0\" NoExpandHint=\"0\" Storage=\"RowStore\"",
                (n.need_order || n.seek.is_some()) as u8,
                if n.backward { "BACKWARD" } else { "FORWARD" }
            );
            if matches!(n.op.as_str(), "Key Lookup" | "RID Lookup") {
                attrs += " Lookup=\"1\"";
            }
        }
    }
    if tag == "Sort" {
        attrs += &format!(" Distinct=\"{}\"", n.logical.contains("Distinct") as u8);
    }
    out.push_str(&format!("<{tag}{attrs}>"));
    let obj_first = is_scan || tag == "Update";
    if obj_first {
        if let Some(o) = &n.obj {
            out.push_str(&format!(
                "<Object Database=\"[{}]\" Schema=\"[{}]\" Table=\"[{}]\"{} IndexKind=\"{}\" Storage=\"RowStore\"/>",
                xe(&o.db),
                xe(&o.schema),
                xe(&o.table),
                o.index.as_ref().map(|i| format!(" Index=\"[{}]\"", xe(i))).unwrap_or_default(),
                o.kind
            ));
        }
    }
    if let Some(s) = &n.seek {
        out.push_str("<SeekPredicates><SeekPredicateNew><SeekKeys><Prefix ScanType=\"EQ\"><RangeExpressions>");
        scalar(out, s);
        out.push_str("</RangeExpressions></Prefix></SeekKeys></SeekPredicateNew></SeekPredicates>");
    }
    for (role, text) in &n.extra {
        out.push_str(&format!("<{role}>"));
        scalar(out, text);
        out.push_str(&format!("</{role}>"));
    }
    if let Some(p) = &n.predicate {
        out.push_str("<Predicate>");
        scalar(out, p);
        out.push_str("</Predicate>");
    }
    for c in &n.children {
        xml_relop(c, out);
    }
    out.push_str(&format!("</{tag}></RelOp>"));
}

fn xml_doc(stmt: &str, stmt_id: usize, root: &Node) -> String {
    let mut o = format!(
        "<?xml version=\"1.0\" encoding=\"utf-16\"?>\n<ShowPlanXML xmlns=\"http://schemas.microsoft.com/sqlserver/2004/07/showplan\" Version=\"1.5\" Build=\"{}\"><BatchSequence><Batch><Statements>",
        cassql_core::version::PRODUCT_VERSION
    );
    let rows = root.children.first().map(|c| c.est_rows).unwrap_or(root.est_rows);
    o.push_str(&format!(
        "<StmtSimple StatementCompId=\"{}\" StatementEstRows=\"{}\" StatementId=\"{}\" StatementOptmLevel=\"FULL\" StatementSubTreeCost=\"{}\" StatementText=\"{}\" StatementType=\"{}\"",
        stmt_id,
        r6(rows),
        stmt_id,
        r7(root.subtree()),
        xe(stmt),
        xe(&root.op)
    ));
    if let Some(top) = root.children.first() {
        o.push_str("><QueryPlan CachedPlanSize=\"24\" CompileTime=\"0\" CompileCPU=\"0\" CompileMemory=\"128\">");
        xml_relop(top, &mut o);
        o.push_str("</QueryPlan></StmtSimple>");
    } else {
        o.push_str("/>");
    }
    o.push_str("</Statements></Batch></BatchSequence></ShowPlanXML>");
    o
}


// ---------------------------------------------------------------------------------------------
// Fontes (tabelas) e catalogo
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Default, Debug)]
enum SrcKind {
    #[default]
    Table,
    Temp,
    Var,
    Derived,
    Func,
}

#[derive(Clone, Default)]
struct Src<'a> {
    alias: String,
    shown: String,
    db: String,
    schema: String,
    table: String,
    meta: Option<TableMeta>,
    kind: SrcKind,
    pre: Option<Node>,
    rows: f64,
    cols: Vec<String>,
    needed: Vec<String>,
    want: Option<String>,
    /// Colunas ligadas a constante pela juncao (a.Id = 1 e p.AId = a.Id => p.AId = 1): so as derivadas,
    /// ja que as do proprio WHERE aparecem como predicados da fonte.
    deq: Vec<String>,
    star: bool,
    jt: Option<JoinType>,
    on: Vec<&'a Expr>,
}

impl<'a> Src<'a> {
    fn base_table(&self) -> bool {
        matches!(self.kind, SrcKind::Table) && self.pre.is_none()
    }

    fn col_name(&self, col: &str) -> String {
        let col = self.meta.as_ref().and_then(|m| m.columns.iter().find(|c| c.eq_ignore_ascii_case(col))).map(|c| c.as_str()).unwrap_or(col);
        if self.base_table() || matches!(self.kind, SrcKind::Temp | SrcKind::Var) {
            format!("{}.{}.{}.{}", qn(&self.db), qn(&self.schema), qn(&self.table), qn(col))
        } else {
            format!("{}.{}", qn(&self.shown), qn(col))
        }
    }

    fn is_unique(&self, col: &str) -> bool {
        self.meta.as_ref().is_some_and(|m| {
            m.indexes.iter().any(|i| (i.unique || i.primary) && i.columns.len() == 1 && i.columns[0].eq_ignore_ascii_case(col))
        })
    }

    fn owns(&self, qual: &Option<String>, col: &str, single: bool) -> bool {
        match qual {
            Some(q) => *q == self.alias || (self.base_table() && *q == self.table.to_lowercase()),
            None => {
                if self.cols.is_empty() {
                    single
                } else {
                    self.cols.iter().any(|c| c == col)
                }
            }
        }
    }
}

struct Ctx<'a> {
    meta: &'a HashMap<String, TableMeta>,
    db: String,
    next_expr: usize,
    ctes: Vec<(String, Vec<String>, Query)>,
    active: Vec<String>,
}

impl<'a> Ctx<'a> {
    fn expr_name(&mut self) -> String {
        self.next_expr += 1;
        format!("[Expr{}]", self.next_expr)
    }
}

fn simple_col(e: &Expr) -> Option<(Option<String>, String)> {
    match e {
        Expr::Identifier(c) => Some((None, c.to_lowercase())),
        Expr::CompoundIdentifier(p) if p.len() >= 2 => {
            Some((Some(p[p.len() - 2].to_lowercase()), p[p.len() - 1].to_lowercase()))
        }
        _ => None,
    }
}

/// Expressao que nao depende de colunas das fontes locais (literal, variavel, correlacao com a consulta externa).
fn is_value(e: &Expr, srcs: &[Src]) -> bool {
    let mut ok = true;
    walk(e, &mut |x| {
        if matches!(x, Expr::Subquery(_) | Expr::Exists { .. } | Expr::InSubquery { .. } | Expr::QuantifiedCompare { .. } | Expr::Star) {
            ok = false;
        }
    });
    if !ok {
        return false;
    }
    let mut cols = Vec::new();
    expr_cols(e, &mut cols);
    let single = srcs.len() == 1;
    !cols.iter().any(|(q, c)| srcs.iter().any(|s| s.owns(q, c, single)))
}

fn qualify(srcs: &[Src], parts: &[String]) -> String {
    let single = srcs.len() == 1;
    let col = parts[parts.len() - 1].to_lowercase();
    let qual = if parts.len() >= 2 { Some(parts[parts.len() - 2].to_lowercase()) } else { None };
    for s in srcs {
        if s.owns(&qual, &col, single) {
            return s.col_name(&parts[parts.len() - 1]);
        }
    }
    parts.iter().map(|x| qn(x)).collect::<Vec<_>>().join(".")
}

fn fmtp(e: &Expr, srcs: &[Src]) -> String {
    fmt_x(e, &|p: &[String]| qualify(srcs, p))
}

fn sel_of(e: &Expr) -> f64 {
    let s = match e {
        Expr::Binary { left, op: BinOp::And, right } => sel_of(left) * sel_of(right),
        Expr::Binary { left, op: BinOp::Or, right } => {
            let (a, b) = (sel_of(left), sel_of(right));
            a + b - a * b
        }
        Expr::Binary { op: BinOp::Eq, .. } => 0.1,
        Expr::Binary { op: BinOp::Ne, .. } => 0.9,
        Expr::Binary { op: BinOp::Lt | BinOp::Gt | BinOp::Le | BinOp::Ge, .. } => 0.3,
        Expr::Unary { op: UnaryOp::Not, expr } => 1.0 - sel_of(expr),
        Expr::IsNull { negated, .. } => if *negated { 0.9 } else { 0.1 },
        Expr::Between { negated, .. } => if *negated { 0.7 } else { 0.3 },
        Expr::Like { negated, .. } => if *negated { 0.91 } else { 0.09 },
        Expr::InList { list, negated, .. } => {
            let s = (0.1 * list.len() as f64).min(1.0);
            if *negated { 1.0 - s } else { s }
        }
        Expr::Exists { .. } | Expr::InSubquery { .. } => 0.5,
        _ => 0.3,
    };
    s.clamp(0.0001, 1.0)
}

fn warn_convert(e: &Expr, out: &mut Vec<String>) {
    walk(e, &mut |x| {
        let inner = match x {
            Expr::Cast { expr, .. } | Expr::Convert { expr, .. } => Some(expr),
            _ => None,
        };
        if let Some(i) = inner {
            if simple_col(i).is_some() {
                let w = format!(
                    "Conversão em coluna ({}) pode afetar a escolha do plano de execução: CAST/CONVERT na coluna impede o uso de índice (seek).",
                    fmt_expr(x)
                );
                if !out.contains(&w) {
                    out.push(w);
                }
            }
        }
    });
}

// ---------------------------------------------------------------------------------------------
// Predicados e caminho de acesso
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Debug)]
enum POp {
    Eq,
    Lower,
    Upper,
    Between,
    Prefix,
    In(usize),
}

struct Pred {
    col: String,
    op: POp,
    idx: usize,
}

/// `1 = a.Id` / `5 < a.Id` viram `a.Id = 1` / `a.Id > 5` (o SHOWPLAN sempre mostra a coluna primeiro).
fn col_first(e: &Expr) -> Expr {
    if let Expr::Binary { left, op, right } = e {
        if matches!(op, BinOp::Eq | BinOp::Lt | BinOp::Gt | BinOp::Le | BinOp::Ge) && simple_col(left).is_none() && simple_col(right).is_some() {
            return Expr::Binary { left: right.clone(), op: flip(*op), right: left.clone() };
        }
    }
    e.clone()
}

fn flip(op: BinOp) -> BinOp {
    match op {
        BinOp::Lt => BinOp::Gt,
        BinOp::Gt => BinOp::Lt,
        BinOp::Le => BinOp::Ge,
        BinOp::Ge => BinOp::Le,
        o => o,
    }
}

fn classify(e: &Expr, s: &Src, locals: &[Src], idx: usize) -> Option<Pred> {
    let single = locals.len() == 1;
    let mine = |x: &Expr| simple_col(x).filter(|(q, c)| s.owns(q, c, single)).map(|(_, c)| c);
    let mk = |col: String, op: POp| Some(Pred { col, op, idx });
    match e {
        Expr::Binary { left, op, right } if matches!(op, BinOp::Eq | BinOp::Lt | BinOp::Gt | BinOp::Le | BinOp::Ge) => {
            let (col, op, val) = match mine(left) {
                Some(c) => (c, *op, &**right),
                None => (mine(right)?, flip(*op), &**left),
            };
            if !is_value(val, locals) {
                return None;
            }
            mk(col, match op {
                BinOp::Eq => POp::Eq,
                BinOp::Lt | BinOp::Le => POp::Upper,
                _ => POp::Lower,
            })
        }
        Expr::Between { expr, low, high, negated: false } => {
            let c = mine(expr)?;
            if is_value(low, locals) && is_value(high, locals) { mk(c, POp::Between) } else { None }
        }
        Expr::Like { expr, pattern, negated: false, .. } => {
            let c = mine(expr)?;
            match &**pattern {
                Expr::Literal(Literal::String(p) | Literal::NString(p)) if !p.starts_with('%') && !p.starts_with('_') && !p.starts_with('[') => {
                    mk(c, POp::Prefix)
                }
                _ => None,
            }
        }
        Expr::InList { expr, list, negated: false } => {
            let c = mine(expr)?;
            if list.iter().all(|x| is_value(x, locals)) { mk(c, POp::In(list.len())) } else { None }
        }
        _ => None,
    }
}

/// Chave de busca escolhida em um indice.
struct KeyUse {
    eq_cols: usize,
    join_cols: usize,
    both_bounds: bool,
    used: Vec<usize>,
    range: bool,
    multi: f64,
    full_unique: bool,
}

fn match_index(ix: &IndexMeta, preds: &[Pred], extra_eq: &[String]) -> Option<KeyUse> {
    let mut used = Vec::new();
    let mut eq_cols = 0;
    let mut join_cols = 0;
    let mut both_bounds = false;
    let mut multi = 1.0;
    let mut range = false;
    for (pos, c) in ix.columns.iter().enumerate() {
        let c = c.to_lowercase();
        if extra_eq.contains(&c) {
            eq_cols += 1;
            join_cols += 1;
            continue;
        }
        if let Some(p) = preds.iter().find(|p| p.col == c && p.op == POp::Eq) {
            used.push(p.idx);
            eq_cols += 1;
            continue;
        }
        if let Some(p) = preds.iter().find(|p| p.col == c && matches!(p.op, POp::In(_))) {
            if let POp::In(n) = p.op {
                multi = n as f64;
            }
            used.push(p.idx);
            eq_cols += 1;
            let _ = pos;
            break;
        }
        let rs: Vec<&Pred> = preds.iter().filter(|p| p.col == c && matches!(p.op, POp::Lower | POp::Upper | POp::Between | POp::Prefix)).collect();
        if !rs.is_empty() {
            range = true;
            both_bounds = rs.iter().any(|p| matches!(p.op, POp::Lower)) && rs.iter().any(|p| matches!(p.op, POp::Upper));
            used.extend(rs.iter().map(|p| p.idx));
        }
        break;
    }
    if eq_cols == 0 && !range {
        return None;
    }
    let full_unique = (ix.unique || ix.primary) && eq_cols == ix.columns.len() && multi >= 1.0 && !range;
    Some(KeyUse { eq_cols, join_cols, both_bounds, used, range, multi, full_unique })
}

fn scan_cost(rows: f64, pages: f64) -> (f64, f64) {
    (IO_FIRST + (pages - 1.0).max(0.0) * IO_SEQ, CPU_FIRST + rows * CPU_ROW)
}

fn table_pages(m: &TableMeta, ncols: usize) -> f64 {
    if m.pages > 0 {
        m.pages as f64
    } else {
        ((m.rows as f64 * (9.0 + 6.0 * ncols.max(1) as f64)) / 8096.0).ceil().max(1.0)
    }
}

fn leaf_output(s: &Src, ix_cols: Option<&[String]>) -> Vec<String> {
    let mut cols: Vec<String> = Vec::new();
    let all: Vec<String> = s.meta.as_ref().map(|m| m.columns.clone()).unwrap_or_default();
    if s.star && !all.is_empty() {
        cols.extend(all.iter().map(|c| c.to_lowercase()));
    } else {
        cols.extend(s.needed.iter().cloned());
    }
    if let Some(ic) = ix_cols {
        cols.retain(|c| ic.iter().any(|x| x.eq_ignore_ascii_case(c)));
    }
    cols.iter().map(|c| s.col_name(c)).collect()
}

fn obj_for(s: &Src, ix: Option<&IndexMeta>) -> ObjRef {
    ObjRef {
        db: s.db.clone(),
        schema: s.schema.clone(),
        table: s.table.clone(),
        index: ix.map(|i| i.name.clone()),
        kind: match ix {
            Some(i) if i.clustered => "Clustered",
            Some(_) => "NonClustered",
            None => "Heap",
        },
    }
}

fn order_of(s: &Src, ix: &IndexMeta, clustered_key: &[String]) -> Vec<(String, String)> {
    let mut v: Vec<(String, String)> = ix.columns.iter().map(|c| (s.alias.clone(), c.to_lowercase())).collect();
    if !ix.clustered {
        for c in clustered_key {
            let k = (s.alias.clone(), c.to_lowercase());
            if !v.contains(&k) {
                v.push(k);
            }
        }
    }
    v
}

fn pred_text(srcs: &[Src], list: &[&Expr]) -> Option<String> {
    if list.is_empty() {
        None
    } else {
        Some(list.iter().map(|e| fmtp(e, srcs)).collect::<Vec<_>>().join(" AND "))
    }
}

/// Plano de acesso a uma fonte: leitura da tabela com os predicados `conjs` ja empurrados.
/// `extra_eq`: colunas ligadas por igualdade a um valor externo (juncao em Nested Loops).
fn access_path(s: &Src, locals: &[Src], conjs: &[&Expr], extra_eq: &[String]) -> Node {
    access_path_opt(s, locals, conjs, extra_eq).expect("toda fonte tem ao menos um caminho de leitura")
}

/// Como `access_path`; com `extra_eq` so considera buscas que usam a coluna de juncao (o lado interno de um
/// Nested Loops nao pode ser uma varredura) e devolve `None` se nenhum indice serve.
fn access_path_opt(s: &Src, locals: &[Src], conjs: &[&Expr], extra_eq: &[String]) -> Option<Node> {
    if let Some(p) = &s.pre {
        if !extra_eq.is_empty() {
            return None;
        }
        let mut n = p.clone();
        let rest: Vec<&Expr> = conjs.to_vec();
        if rest.is_empty() {
            return Some(n);
        }
        let sel: f64 = rest.iter().map(|e| sel_of(e)).product();
        let rows = (n.est_rows * sel).max(1.0);
        let mut f = Node::new("Filter", "Filter", rows).with_cost(0.0, n.est_rows * 0.0000001);
        f.output = n.output.clone();
        f.predicate = pred_text(locals, &rest);
        f.args = format!("WHERE:({})", f.predicate.clone().unwrap_or_default());
        f.order = n.order.clone();
        f.ordered = n.ordered;
        f.children = vec![std::mem::take(&mut n)];
        return Some(f);
    }

    let mut warnings = Vec::new();
    for e in conjs {
        warn_convert(e, &mut warnings);
    }
    // Igualdade derivada pela juncao (coluna ligada a constante): 1 / valores distintos da coluna.
    let dens = |e: &Expr| -> Option<f64> {
        if let Expr::Binary { left, op: BinOp::Eq, .. } = e {
            let (q, c) = simple_col(left)?;
            if s.deq.contains(&c) && s.owns(&q, &c, locals.len() == 1) {
                return Some((1.0 / ndv(s, &c)).clamp(0.0001, 1.0));
            }
        }
        None
    };
    let sel_e = |e: &Expr| -> f64 { dens(e).unwrap_or_else(|| sel_of(e)) };
    let sel_all: f64 = conjs.iter().map(|e| sel_e(e)).product();
    let nominal = s.rows.max(1.0);

    // Tabela sem metadados: scan com estimativa padrao.
    let Some(m) = &s.meta else {
        if !extra_eq.is_empty() {
            return None;
        }
        let rows = (nominal * sel_all).max(1.0);
        let (io, cpu) = scan_cost(nominal, (nominal * 60.0 / 8096.0).ceil().max(1.0));
        let mut n = Node::new("Table Scan", "Table Scan", rows).with_cost(io, cpu);
        n.obj = Some(ObjRef { db: s.db.clone(), schema: s.schema.clone(), table: s.table.clone(), index: None, kind: "Heap" });
        n.output = leaf_output(s, None);
        n.predicate = pred_text(locals, conjs);
        n.args = scan_args(&n, None);
        n.warnings = warnings;
        if matches!(s.kind, SrcKind::Table) {
            n.warnings.push(format!(
                "Estatísticas ausentes: o objeto {} não foi encontrado nos metadados (pode ser uma view ou estar inacessível); o plano usa um scan com estimativa padrão de {} linhas.",
                n.object_string(),
                nominal as u64
            ));
        }
        return Some(n);
    };

    let rows_t = (m.rows as f64).max(1.0);
    let pages = table_pages(m, m.columns.len());
    let preds: Vec<Pred> = conjs.iter().enumerate().filter_map(|(i, e)| classify(e, s, locals, i)).collect();
    let clustered = m.indexes.iter().find(|i| i.clustered);
    let ck: Vec<String> = clustered.map(|c| c.columns.clone()).unwrap_or_default();
    let needed_ok = !s.star || !m.columns.is_empty();
    let needed: Vec<String> = if s.star { m.columns.iter().map(|c| c.to_lowercase()).collect() } else { s.needed.clone() };

    struct Cand {
        cost: f64,
        node: Node,
    }
    let mut best: Option<Cand> = None;
    let mut consider = |mut c: Cand| {
        if let Some(w) = &s.want {
            if c.node.order.first().is_none_or(|o| o.0 != s.alias || &o.1 != w) {
                c.cost += sort_cost(c.node.est_rows).1;
            }
        }
        // em empate de custo (tabela de uma pagina) o SQL Server prefere a busca a varredura
        let seeky = |n: &Node| n.seek.is_some() || n.children.iter().any(|k| k.seek.is_some());
        if best.as_ref().is_none_or(|b| c.cost < b.cost - 1e-12 || (seeky(&c.node) && !seeky(&b.node) && c.cost <= b.cost + 1e-12)) {
            best = Some(c);
        }
    };

    // 1) scan do indice clusterizado (ou heap)
    if extra_eq.is_empty() {
        let rows = (rows_t * sel_all).max(1.0);
        let (io, cpu) = scan_cost(rows_t, pages);
        let mut n = Node::new(
            if clustered.is_some() { "Clustered Index Scan" } else { "Table Scan" },
            if clustered.is_some() { "Clustered Index Scan" } else { "Table Scan" },
            rows,
        )
        .with_cost(io, cpu);
        n.obj = Some(obj_for(s, clustered));
        n.output = leaf_output(s, None);
        n.predicate = pred_text(locals, conjs);
        n.warnings = warnings.clone();
        if let Some(c) = clustered {
            n.order = order_of(s, c, &ck);
            n.ordered = true;
        }
        n.args = scan_args(&n, None);
        consider(Cand { cost: io + cpu, node: n });
    }

    // 2) scan de indice nao clusterizado que cobre a consulta
    if extra_eq.is_empty() && needed_ok && !needed.is_empty() {
        for ix in m.indexes.iter().filter(|i| !i.clustered && !i.columns.is_empty()) {
            let mut have: Vec<String> = ix.columns.iter().map(|c| c.to_lowercase()).collect();
            have.extend(ck.iter().map(|c| c.to_lowercase()));
            if needed.iter().all(|c| have.contains(c)) {
                let ratio = (have.len() as f64 / (m.columns.len().max(have.len()) as f64)).min(1.0);
                let ipages = (pages * ratio).ceil().max(1.0);
                let rows = (rows_t * sel_all).max(1.0);
                let (io, cpu) = scan_cost(rows_t, ipages);
                let mut n = Node::new("Index Scan", "Index Scan", rows).with_cost(io, cpu);
                n.obj = Some(obj_for(s, Some(ix)));
                n.output = leaf_output(s, Some(&have));
                n.predicate = pred_text(locals, conjs);
                n.warnings = warnings.clone();
                n.order = order_of(s, ix, &ck);
                n.ordered = true;
                n.args = scan_args(&n, None);
                consider(Cand { cost: io + cpu, node: n });
            }
        }
    }

    // 3) seeks
    for ix in m.indexes.iter() {
        let Some(k) = match_index(ix, &preds, extra_eq) else { continue };
        if !extra_eq.is_empty() && k.join_cols == 0 {
            continue;
        }
        let used_conj: Vec<&Expr> = k.used.iter().map(|&i| conjs[i]).collect();
        let sel_seek: f64 = if k.full_unique {
            1.0 / rows_t
        } else {
            let mut s_ = 0.1f64.powi((k.eq_cols - k.join_cols) as i32);
            if k.join_cols > 0 {
                s_ *= (10.0 / rows_t).min(1.0) * 0.5f64.powi(k.join_cols as i32 - 1);
            }
            if k.range {
                s_ *= if k.both_bounds { 0.09 } else { 0.3 };
            }
            if k.join_cols == 0 && !k.range && !used_conj.is_empty() && used_conj.iter().all(|e| dens(e).is_some()) {
                s_ = used_conj.iter().map(|e| dens(e).unwrap()).product::<f64>();
            }
            (s_ * k.multi).min(1.0)
        };
        let seek_rows = if k.full_unique { k.multi.max(1.0) } else { (rows_t * sel_seek).max(1.0) };
        let residual: Vec<&Expr> = conjs.iter().enumerate().filter(|(i, _)| !k.used.contains(i)).map(|(_, e)| *e).collect();
        let sel_res: f64 = residual.iter().map(|e| sel_e(e)).product();
        let out_rows = (seek_rows * sel_res).max(1.0);
        let touched = ((pages * seek_rows / rows_t).ceil()).max(1.0);
        let io = IO_FIRST + (touched - 1.0) * IO_SEQ;
        let cpu = CPU_FIRST + seek_rows * CPU_ROW;
        let mut n = Node::new(
            if ix.clustered { "Clustered Index Seek" } else { "Index Seek" },
            if ix.clustered { "Clustered Index Seek" } else { "Index Seek" },
            if ix.clustered { out_rows } else { seek_rows },
        )
        .with_cost(io, cpu);
        n.obj = Some(obj_for(s, Some(ix)));
        n.ordered = true;
        n.order = order_of(s, ix, &ck);
        n.warnings = warnings.clone();
        let mut seek_parts = used_conj.iter().map(|e| fmtp(&col_first(e), locals)).collect::<Vec<_>>();
        for c in extra_eq {
            if ix.columns.iter().any(|x| x.eq_ignore_ascii_case(c)) {
                seek_parts.push(format!("{}=[Join]", s.col_name(c)));
            }
        }
        n.seek = Some(seek_parts.join(" AND "));
        let mut have: Vec<String> = ix.columns.iter().map(|c| c.to_lowercase()).collect();
        have.extend(ck.iter().map(|c| c.to_lowercase()));
        if ix.clustered {
            n.output = leaf_output(s, None);
            n.predicate = pred_text(locals, &residual);
            n.args = scan_args(&n, None);
            consider(Cand { cost: io + cpu, node: n });
            continue;
        }
        let covering = needed_ok && !needed.is_empty() && needed.iter().all(|c| have.contains(c));
        let (res_idx, res_look): (Vec<&Expr>, Vec<&Expr>) = residual.iter().partition(|e| {
            let mut cs = Vec::new();
            expr_cols(e, &mut cs);
            cs.iter().all(|(_, c)| have.contains(c))
        });
        if covering {
            n.est_rows = out_rows;
            n.output = leaf_output(s, Some(&have));
            n.predicate = pred_text(locals, &residual);
            n.args = scan_args(&n, None);
            consider(Cand { cost: io + cpu, node: n });
        } else {
            n.est_rows = (seek_rows * res_idx.iter().map(|e| sel_e(e)).product::<f64>()).max(1.0);
            n.output = leaf_output(s, Some(&have));
            n.predicate = pred_text(locals, &res_idx);
            n.args = scan_args(&n, None);
            let lk_rows = n.est_rows;
            let mut lk = Node::new(
                if clustered.is_some() { "Key Lookup" } else { "RID Lookup" },
                if clustered.is_some() { "Clustered Index Seek" } else { "RID Lookup" },
                1.0,
            )
            .with_cost(IO_FIRST, CPU_FIRST);
            lk.execs = lk_rows;
            lk.obj = Some(obj_for(s, clustered));
            lk.output = leaf_output(s, None);
            lk.predicate = pred_text(locals, &res_look);
            lk.seek = clustered.map(|c| {
                c.columns.iter().map(|x| format!("{}={}", s.col_name(x), s.col_name(x))).collect::<Vec<_>>().join(" AND ")
            });
            lk.args = scan_args(&lk, None);
            if s.star && clustered.is_some() {
                lk.warnings.push("SELECT * provoca Key Lookup para obter as colunas que o índice não contém; liste só as colunas necessárias ou inclua-as no índice (INCLUDE).".into());
            }
            let nl_rows = (lk_rows * res_look.iter().map(|e| sel_e(e)).product::<f64>()).max(1.0);
            let mut nl = Node::new("Nested Loops", "Inner Join", nl_rows).with_cost(0.0, lk_rows * CPU_NL);
            nl.output = leaf_output(s, None);
            nl.order = n.order.clone();
            nl.ordered = true;
            nl.args = format!(
                "Inner Join, OUTER REFERENCES:({}) OPTIMIZED",
                ck.iter().map(|c| s.col_name(c)).collect::<Vec<_>>().join(", ")
            );
            nl.children = vec![n, lk];
            let cost = nl.subtree();
            consider(Cand { cost, node: nl });
        }
    }
    best.map(|b| b.node)
}

fn scan_args(n: &Node, _x: Option<()>) -> String {
    let mut a = format!("OBJECT:({})", n.object_string());
    if let Some(s) = &n.seek {
        a += &format!(", SEEK:({})", s);
    }
    if let Some(p) = &n.predicate {
        a += &format!(", WHERE:({})", p);
    }
    if matches!(n.op.as_str(), "Key Lookup" | "RID Lookup") {
        a += " LOOKUP ORDERED FORWARD";
    } else if n.need_order || n.seek.is_some() {
        a += if n.backward { " ORDERED BACKWARD" } else { " ORDERED FORWARD" };
    }
    a
}


// ---------------------------------------------------------------------------------------------
// Visitante da AST (referenced_tables, correlacao)
// ---------------------------------------------------------------------------------------------

trait Vis {
    fn expr(&mut self, _e: &Expr) {}
    fn table(&mut self, _n: &ObjectName) {}
    fn cte(&mut self, _n: &str) {}
}

fn v_expr(e: &Expr, v: &mut dyn Vis) {
    v.expr(e);
    for k in kids(e) {
        v_expr(k, v);
    }
    for q in subqueries(e) {
        v_query(q, v);
    }
}

fn v_factor(f: &TableFactor, v: &mut dyn Vis) {
    match f {
        TableFactor::Table { name, .. } => v.table(name),
        TableFactor::Derived { subquery, .. } => v_query(subquery, v),
        TableFactor::TableFunction { args, .. } => args.iter().for_each(|a| v_expr(a, v)),
        TableFactor::NestedJoin(t) => v_twj(t, v),
    }
}

fn v_twj(t: &TableWithJoins, v: &mut dyn Vis) {
    v_factor(&t.relation, v);
    for j in &t.joins {
        v_factor(&j.relation, v);
        if let Some(on) = &j.on {
            v_expr(on, v);
        }
    }
}

fn v_select(s: &Select, v: &mut dyn Vis) {
    for it in &s.projection {
        match it {
            SelectItem::Expr { expr, .. } | SelectItem::VarAssign { expr, .. } => v_expr(expr, v),
            _ => {}
        }
    }
    s.from.iter().for_each(|t| v_twj(t, v));
    if let Some(w) = &s.where_clause {
        v_expr(w, v);
    }
    for g in &s.group_by {
        match g {
            GroupByExpr::Expr(e) => v_expr(e, v),
            GroupByExpr::Rollup(l) | GroupByExpr::Cube(l) => l.iter().for_each(|e| v_expr(e, v)),
            GroupByExpr::GroupingSets(ls) => ls.iter().flatten().for_each(|e| v_expr(e, v)),
        }
    }
    if let Some(h) = &s.having {
        v_expr(h, v);
    }
}

fn v_set(s: &SetExpr, v: &mut dyn Vis) {
    match s {
        SetExpr::Select(sel) => v_select(sel, v),
        SetExpr::Query(q) => v_query(q, v),
        SetExpr::SetOperation { left, right, .. } => {
            v_set(left, v);
            v_set(right, v);
        }
        SetExpr::Values(rows) => rows.iter().flatten().for_each(|e| v_expr(e, v)),
    }
}

fn v_query(q: &Query, v: &mut dyn Vis) {
    for c in &q.ctes {
        v.cte(&c.name);
        v_query(&c.query, v);
    }
    v_set(&q.body, v);
    q.order_by.iter().for_each(|o| v_expr(&o.expr, v));
}

fn v_output(o: &Option<OutputClause>, v: &mut dyn Vis) {
    if let Some(o) = o {
        for it in &o.items {
            if let SelectItem::Expr { expr, .. } = it {
                v_expr(expr, v);
            }
        }
        if let Some(t) = &o.into_table {
            v.table(t);
        }
    }
}

fn v_stmt(s: &Statement, v: &mut dyn Vis) {
    let ctes = |c: &Vec<Cte>, v: &mut dyn Vis| {
        for c in c {
            v.cte(&c.name);
            v_query(&c.query, v);
        }
    };
    match s {
        Statement::Query(q) => v_query(q, v),
        Statement::Insert { ctes: c, table, output, source, .. } => {
            ctes(c, v);
            v.table(table);
            v_output(output, v);
            match source {
                InsertSource::Values(rows) => rows.iter().flatten().for_each(|e| v_expr(e, v)),
                InsertSource::Query(q) => v_query(q, v),
                _ => {}
            }
        }
        Statement::Update { ctes: c, target, assignments, output, from, where_clause, .. } => {
            ctes(c, v);
            v.table(target);
            assignments.iter().for_each(|a| v_expr(&a.value, v));
            v_output(output, v);
            from.iter().for_each(|t| v_twj(t, v));
            if let Some(w) = where_clause {
                v_expr(w, v);
            }
        }
        Statement::Delete { ctes: c, target, output, from, where_clause, .. } => {
            ctes(c, v);
            v.table(target);
            v_output(output, v);
            from.iter().for_each(|t| v_twj(t, v));
            if let Some(w) = where_clause {
                v_expr(w, v);
            }
        }
        Statement::Merge { ctes: c, target, source, on, .. } => {
            ctes(c, v);
            v.table(target);
            v_factor(source, v);
            v_expr(on, v);
        }
        Statement::TruncateTable { table } => v.table(table),
        Statement::Broker(command) => v_broker(command, v),
        Statement::Block(b) => b.iter().for_each(|x| v_stmt(x, v)),
        Statement::If { condition, then_branch, else_branch } => {
            v_expr(condition, v);
            v_stmt(then_branch, v);
            if let Some(e) = else_branch {
                v_stmt(e, v);
            }
        }
        Statement::While { condition, body } => {
            v_expr(condition, v);
            v_stmt(body, v);
        }
        Statement::TryCatch { try_body, catch_body } => {
            try_body.iter().chain(catch_body.iter()).for_each(|x| v_stmt(x, v));
        }
        _ => {}
    }
}

fn v_broker(command: &BrokerStmt, v: &mut dyn Vis) {
    match command {
        BrokerStmt::CreateQueue { name, .. } | BrokerStmt::AlterQueue { name, .. } | BrokerStmt::DropQueue { name } => v.table(name),
        BrokerStmt::CreateService { queue, .. } | BrokerStmt::AlterService { queue: Some(queue), .. }
        | BrokerStmt::Receive { queue, .. } | BrokerStmt::GetConversationGroup { queue, .. } => v.table(queue),
        BrokerStmt::WaitFor { statement, .. } => v_broker(statement, v),
        _ => {}
    }
}

/// Parseia o texto em lotes e instrucoes. Cada instrucao vem com a linha (1-based, relativa ao
/// lote ja sem linhas em branco iniciais) em que comeca, quando conhecida.
struct Parsed {
    batch: usize,
    text: String,
    stmts: Vec<Statement>,
}

fn parse_script(sql: &str) -> anyhow::Result<Vec<Parsed>> {
    let mut out: Vec<Parsed> = Vec::new();
    let mut last = String::new();
    let mut batch = 0usize;
    cassql_sql_lexer::reset_error_line();
    for (_, text) in cassql_sql_lexer::split_batches_with_lines(sql) {
        if !out.is_empty() && text == last {
            continue; // `GO n` repete o lote: um plano basta
        }
        last = text.clone();
        batch += 1;
        match cassql_sql_parser::parse_sql(&text) {
            Ok(stmts) => out.push(Parsed { batch, text, stmts }),
            Err(e) => {
                let line = cassql_sql_lexer::take_error_line();
                let msg = match e {
                    cassql_core::CasError::Sql { number, message } => format!("Msg {number}: {message}"),
                    other => other.to_string(),
                };
                match line {
                    Some(l) => anyhow::bail!("{msg} (linha {l} do lote {batch})"),
                    None => anyhow::bail!("{msg}"),
                }
            }
        }
    }
    Ok(out)
}

struct Tables {
    ctes: HashSet<String>,
    found: Vec<ObjectName>,
}

impl Vis for Tables {
    fn table(&mut self, n: &ObjectName) {
        self.found.push(n.clone());
    }
    fn cte(&mut self, n: &str) {
        self.ctes.insert(n.to_lowercase());
    }
}

/// Tabelas de usuario referenciadas pelo lote (sem duplicatas, sem tabelas temporarias/variaveis).
pub fn referenced_tables(sql: &str) -> Vec<TableRef> {
    let Ok(batches) = parse_script(sql) else { return Vec::new() };
    let mut t = Tables { ctes: HashSet::new(), found: Vec::new() };
    for b in &batches {
        for s in &b.stmts {
            v_stmt(s, &mut t);
        }
    }
    let mut out: Vec<TableRef> = Vec::new();
    for n in &t.found {
        if is_temp_name(n) || n.name().is_empty() {
            continue;
        }
        if n.parts.len() == 1 && t.ctes.contains(&n.name().to_lowercase()) {
            continue;
        }
        let r = table_ref(n);
        if !out.contains(&r) {
            out.push(r);
        }
    }
    out
}

struct Outer {
    quals: HashSet<String>,
    hit: bool,
}

impl Vis for Outer {
    fn expr(&mut self, e: &Expr) {
        if let Expr::CompoundIdentifier(p) = e {
            if p.len() >= 2 && self.quals.contains(&p[p.len() - 2].to_lowercase()) {
                self.hit = true;
            }
        }
    }
}

fn inner_aliases(q: &Query, out: &mut HashSet<String>) {
    fn fac(f: &TableFactor, out: &mut HashSet<String>) {
        match f {
            TableFactor::Table { name, alias, .. } => {
                out.insert(alias.as_ref().map(|a| a.name.clone()).unwrap_or_else(|| name.name().to_string()).to_lowercase());
            }
            TableFactor::Derived { alias, .. } | TableFactor::TableFunction { alias, .. } => {
                if let Some(a) = alias {
                    out.insert(a.name.to_lowercase());
                }
            }
            TableFactor::NestedJoin(t) => {
                fac(&t.relation, out);
                t.joins.iter().for_each(|j| fac(&j.relation, out));
            }
        }
    }
    fn set(s: &SetExpr, out: &mut HashSet<String>) {
        match s {
            SetExpr::Select(sel) => {
                for t in &sel.from {
                    fac(&t.relation, out);
                    t.joins.iter().for_each(|j| fac(&j.relation, out));
                }
            }
            SetExpr::Query(q) => set(&q.body, out),
            SetExpr::SetOperation { left, right, .. } => {
                set(left, out);
                set(right, out);
            }
            SetExpr::Values(_) => {}
        }
    }
    set(&q.body, out);
}

/// A subconsulta cita colunas de uma fonte da consulta externa (`alias.coluna`)?
fn is_correlated(q: &Query, outer: &[Src]) -> bool {
    let mut inner = HashSet::new();
    inner_aliases(q, &mut inner);
    let quals: HashSet<String> = outer.iter().map(|s| s.alias.clone()).filter(|a| !inner.contains(a)).collect();
    if quals.is_empty() {
        return false;
    }
    let mut o = Outer { quals, hit: false };
    v_query(q, &mut o);
    o.hit
}


// ---------------------------------------------------------------------------------------------
// Fontes do FROM
// ---------------------------------------------------------------------------------------------

fn lower_names(v: &[String]) -> Vec<String> {
    v.iter().map(|c| c.to_lowercase()).collect()
}

/// Nomes das colunas de saida de uma consulta (vazio = desconhecido, ex.: `SELECT *`).
fn select_names(q: &Query) -> Vec<String> {
    fn set(s: &SetExpr) -> Vec<String> {
        match s {
            SetExpr::Select(sel) => {
                let mut out = Vec::new();
                for it in &sel.projection {
                    match it {
                        SelectItem::Expr { expr, alias } => {
                            let n = alias.clone().or_else(|| match expr {
                                Expr::Identifier(c) => Some(c.clone()),
                                Expr::CompoundIdentifier(p) => p.last().cloned(),
                                _ => None,
                            });
                            out.push(n.unwrap_or_default().to_lowercase());
                        }
                        _ => return Vec::new(),
                    }
                }
                out
            }
            SetExpr::Query(q) => set(&q.body),
            SetExpr::SetOperation { left, .. } => set(left),
            SetExpr::Values(_) => Vec::new(),
        }
    }
    set(&q.body)
}

fn on_conjuncts(on: &Option<Expr>) -> Vec<&Expr> {
    let mut v = Vec::new();
    if let Some(e) = on {
        conjuncts(e, &mut v);
    }
    v
}

fn make_src<'a>(ctx: &mut Ctx, f: &'a TableFactor, outer: &[Src]) -> Src<'a> {
    match f {
        TableFactor::Table { name, alias, .. } => {
            let shown = alias.as_ref().map(|a| a.name.clone()).unwrap_or_else(|| name.name().to_string());
            let mut s = Src { alias: shown.to_lowercase(), shown: shown.clone(), ..Default::default() };
            if is_temp_name(name) {
                let var = name.name().starts_with('@');
                s.db = "tempdb".into();
                s.schema = "dbo".into();
                s.table = name.name().to_string();
                s.kind = if var { SrcKind::Var } else { SrcKind::Temp };
                s.rows = if var { 1.0 } else { DEFAULT_ROWS };
                return s;
            }
            if name.parts.len() == 1 {
                let key = name.name().to_lowercase();
                if let Some(pos) = ctx.ctes.iter().rposition(|c| c.0 == key) {
                    let (cn, ccols, cq) = ctx.ctes[pos].clone();
                    s.kind = SrcKind::Derived;
                    let node = if ctx.active.contains(&cn) {
                        let mut n = Node::new("Table Spool", "Lazy Spool", 10.0).with_cost(0.0, 0.0000001 * 10.0);
                        n.args = "WITH STACK".to_string();
                        n
                    } else {
                        ctx.active.push(cn.clone());
                        let n = plan_query(ctx, &cq, outer);
                        ctx.active.pop();
                        n
                    };
                    s.rows = node.est_rows;
                    s.cols = if ccols.is_empty() { select_names(&cq) } else { lower_names(&ccols) };
                    s.pre = Some(node);
                    return s;
                }
            }
            let tr = table_ref(name);
            s.db = tr.db.clone().unwrap_or_else(|| ctx.db.clone());
            s.schema = tr.schema.clone();
            s.table = tr.table.clone();
            s.kind = SrcKind::Table;
            s.meta = ctx.meta.get(&tr.key(&ctx.db)).cloned();
            match &s.meta {
                Some(m) => {
                    s.rows = (m.rows as f64).max(1.0);
                    s.cols = lower_names(&m.columns);
                }
                None => s.rows = DEFAULT_ROWS,
            }
            s
        }
        TableFactor::Derived { subquery, alias } => {
            let shown = alias.as_ref().map(|a| a.name.clone()).unwrap_or_else(|| "Expr".into());
            let node = plan_query(ctx, subquery, outer);
            let cols = match alias {
                Some(a) if !a.columns.is_empty() => lower_names(&a.columns),
                _ => select_names(subquery),
            };
            Src { alias: shown.to_lowercase(), shown, kind: SrcKind::Derived, rows: node.est_rows, cols, pre: Some(node), ..Default::default() }
        }
        TableFactor::TableFunction { name, alias, .. } => {
            let shown = alias.as_ref().map(|a| a.name.clone()).unwrap_or_else(|| name.name().to_string());
            let mut n = Node::new("Table Valued Function", "Table-valued function", 100.0).with_cost(0.0, 0.0000001 * 100.0 + CPU_FIRST);
            n.obj = Some(ObjRef { db: String::new(), schema: String::new(), table: name.full_name(), index: None, kind: "Function" });
            n.args = format!("OBJECT:({})", name.full_name());
            let cols = alias.as_ref().map(|a| lower_names(&a.columns)).unwrap_or_default();
            Src { alias: shown.to_lowercase(), shown, kind: SrcKind::Func, rows: 100.0, cols, pre: Some(n), ..Default::default() }
        }
        TableFactor::NestedJoin(_) => unreachable!("NestedJoin e achatado por flatten_from"),
    }
}

fn flatten_twj<'a>(ctx: &mut Ctx, t: &'a TableWithJoins, first: bool, outer: &[Src], out: &mut Vec<Src<'a>>) {
    fn rel<'a>(ctx: &mut Ctx, f: &'a TableFactor, jt: Option<JoinType>, on: Vec<&'a Expr>, outer: &[Src], out: &mut Vec<Src<'a>>) {
        if let TableFactor::NestedJoin(t) = f {
            let before = out.len();
            flatten_twj(ctx, t, false, outer, out);
            if let Some(s) = out.get_mut(before) {
                s.jt = jt;
                s.on.extend(on);
            }
            return;
        }
        let mut s = make_src(ctx, f, outer);
        s.jt = jt;
        s.on = on;
        out.push(s);
    }
    rel(ctx, &t.relation, if first { None } else { Some(JoinType::Cross) }, Vec::new(), outer, out);
    for j in &t.joins {
        rel(ctx, &j.relation, Some(j.join_type), on_conjuncts(&j.on), outer, out);
    }
}

fn build_sources<'a>(ctx: &mut Ctx, from: &'a [TableWithJoins], outer: &[Src]) -> Vec<Src<'a>> {
    let mut out = Vec::new();
    for (i, t) in from.iter().enumerate() {
        flatten_twj(ctx, t, i == 0, outer, &mut out);
    }
    if let Some(s) = out.first_mut() {
        s.jt = None;
    }
    out
}

fn resolve(srcs: &[Src], qual: &Option<String>, col: &str) -> Option<usize> {
    let single = srcs.len() == 1;
    srcs.iter().position(|s| s.owns(qual, col, single))
}

struct Refs {
    cols: Vec<(Option<String>, String)>,
}

impl Vis for Refs {
    fn expr(&mut self, e: &Expr) {
        match e {
            Expr::Identifier(c) => self.cols.push((None, c.to_lowercase())),
            Expr::CompoundIdentifier(p) if p.len() >= 2 => {
                self.cols.push((Some(p[p.len() - 2].to_lowercase()), p[p.len() - 1].to_lowercase()))
            }
            _ => {}
        }
    }
}

/// Fontes locais citadas pela expressao (incluindo correlacoes dentro de subconsultas) e se ha subconsulta.
fn refs_of(e: &Expr, srcs: &[Src]) -> (Vec<usize>, bool) {
    let mut r = Refs { cols: Vec::new() };
    v_expr(e, &mut r);
    let mut idx: Vec<usize> = Vec::new();
    for (q, c) in &r.cols {
        if let Some(i) = resolve(srcs, q, c) {
            if !idx.contains(&i) {
                idx.push(i);
            }
        }
    }
    let mut has_sub = false;
    walk_sub(e, &mut has_sub);
    (idx, has_sub)
}

fn walk_sub(e: &Expr, flag: &mut bool) {
    if !subqueries(e).is_empty() {
        *flag = true;
    }
    for k in kids(e) {
        walk_sub(k, flag);
    }
}

fn mark_needs(srcs: &mut [Src], exprs: &[&Expr]) {
    let mut r = Refs { cols: Vec::new() };
    for e in exprs {
        v_expr(e, &mut r);
    }
    for (q, c) in r.cols {
        let single = srcs.len() == 1;
        let target = match &q {
            Some(_) => srcs.iter().position(|s| s.owns(&q, &c, single)),
            None => {
                let m: Vec<usize> = (0..srcs.len()).filter(|&i| srcs[i].owns(&None, &c, single)).collect();
                if m.len() == 1 { Some(m[0]) } else { None }
            }
        };
        if let Some(i) = target {
            if !srcs[i].needed.contains(&c) {
                srcs[i].needed.push(c);
            }
        }
    }
}

fn collect_sub<'a>(e: &'a Expr, out: &mut Vec<&'a Query>) {
    out.extend(subqueries(e));
    for k in kids(e) {
        collect_sub(k, out);
    }
}

// ---------------------------------------------------------------------------------------------
// Operadores auxiliares
// ---------------------------------------------------------------------------------------------

fn sort_cost(n: f64) -> (f64, f64) {
    (0.0, 0.0112613 + n * n.max(2.0).log2() * 0.0000008)
}

fn mk_sort(child: Node, keys: &[SortKey], logical: &str) -> Node {
    let mut n = Node::new("Sort", logical, child.est_rows);
    let (io, cpu) = sort_cost(child.est_rows);
    n.io = io;
    n.cpu = cpu;
    n.output = child.output.clone();
    n.args = format!(
        "{}ORDER BY:({})",
        if logical.contains("Distinct") { "DISTINCT " } else { "" },
        keys.iter().map(|(_, t, asc)| format!("{} {}", t, if *asc { "ASC" } else { "DESC" })).collect::<Vec<_>>().join(", ")
    );
    n.extra.push(("OrderBy", keys.iter().map(|(_, t, asc)| format!("{} {}", t, if *asc { "ASC" } else { "DESC" })).collect::<Vec<_>>().join(", ")));
    n.ordered = true;
    n.order = keys.iter().filter_map(|(k, _, _)| k.clone()).collect();
    n.children = vec![child];
    n
}

fn mk_filter(child: Node, pred: String, rows: f64) -> Node {
    let mut f = Node::new("Filter", "Filter", rows).with_cost(0.0, child.est_rows * 0.0000008);
    f.output = child.output.clone();
    f.order = child.order.clone();
    f.ordered = child.ordered;
    f.args = format!("WHERE:({pred})");
    f.predicate = Some(pred);
    f.children = vec![child];
    f
}

fn mk_compute(child: Node, exprs: Vec<(String, String)>) -> Node {
    let mut c = Node::new("Compute Scalar", "Compute Scalar", child.est_rows).with_cost(0.0, child.est_rows * 0.0000001);
    c.output = child.output.clone();
    c.output.extend(exprs.iter().map(|(n, _)| n.clone()));
    c.order = child.order.clone();
    c.ordered = child.ordered;
    c.args = format!("DEFINE:({})", exprs.iter().map(|(n, e)| format!("{n}={e}")).collect::<Vec<_>>().join(", "));
    c.extra = exprs.iter().map(|(n, e)| ("DefinedValues", format!("{n} = {e}"))).collect();
    c.children = vec![child];
    c
}

fn mk_top(child: Node, rows: f64, args: String) -> Node {
    let mut t = Node::new("Top", "Top", rows.max(0.0)).with_cost(0.0, rows.max(1.0) * 0.0000001);
    t.output = child.output.clone();
    t.order = child.order.clone();
    t.ordered = child.ordered;
    t.args = args;
    t.children = vec![child];
    t
}

/// "Row goal": um TOP sobre uma leitura simples le so as primeiras `n` linhas.
fn row_goal(n: &mut Node, goal: f64) {
    match n.op.as_str() {
        "Filter" | "Compute Scalar" | "Nested Loops" => {
            let k = n.children.len();
            if k >= 1 {
                row_goal(&mut n.children[0], goal);
            }
        }
        "Clustered Index Scan" | "Index Scan" | "Table Scan" | "Clustered Index Seek" | "Index Seek" if n.est_rows > goal => {
            let f = (goal / n.est_rows).max(0.0001);
            n.io *= f.max(0.1);
            n.cpu *= f;
            n.est_rows = goal.max(1.0);
        }
        _ => {}
    }
}

/// O consumidor precisa da saida ordenada: marca o no de leitura (e, se `backward`, inverte a varredura).
fn require_order(n: &mut Node, backward: bool) -> bool {
    match n.op.as_str() {
        "Clustered Index Scan" | "Index Scan" | "Clustered Index Seek" | "Index Seek" if n.ordered => {
            n.need_order = true;
            n.backward = backward;
            n.args = scan_args(n, None);
            true
        }
        "Filter" | "Compute Scalar" | "Nested Loops" | "Top" | "Segment" | "Sequence Project" if !n.children.is_empty() => require_order(&mut n.children[0], backward),
        _ => false,
    }
}
fn uses_join(n: &Node) -> bool {
    n.seek.as_deref().is_some_and(|s| s.contains("=[Join]")) || n.children.iter().any(uses_join)
}

fn patch_join(n: &mut Node, repl: &[(String, String)]) {
    if let Some(s) = n.seek.as_mut() {
        for (from, to) in repl {
            *s = s.replace(from, to);
        }
        n.args = scan_args(n, None);
    }
    for c in &mut n.children {
        patch_join(c, repl);
    }
}

fn dedup_out(a: &[String], b: &[String]) -> Vec<String> {
    let mut v = a.to_vec();
    for x in b {
        if !v.contains(x) {
            v.push(x.clone());
        }
    }
    v
}

// ---------------------------------------------------------------------------------------------
// Juncoes
// ---------------------------------------------------------------------------------------------

struct Key {
    inner_col: String,
    outer_idx: usize,
    outer_col: String,
    conj: usize,
}

fn equi_keys(srcs: &[Src], i: usize, conjs: &[&Expr]) -> Vec<Key> {
    let mut out = Vec::new();
    for (ci, c) in conjs.iter().enumerate() {
        if let Expr::Binary { left, op: BinOp::Eq, right } = c {
            let (Some((lq, lc)), Some((rq, rc))) = (simple_col(left), simple_col(right)) else { continue };
            let (li, ri) = (resolve(srcs, &lq, &lc), resolve(srcs, &rq, &rc));
            match (li, ri) {
                (Some(a), Some(b)) if a == i && b < i => {
                    out.push(Key { inner_col: lc, outer_idx: b, outer_col: rc, conj: ci })
                }
                (Some(a), Some(b)) if b == i && a < i => {
                    out.push(Key { inner_col: rc, outer_idx: a, outer_col: lc, conj: ci })
                }
                _ => {}
            }
        }
    }
    out
}

fn join_logical(jt: JoinType) -> &'static str {
    match jt {
        JoinType::Inner | JoinType::Cross | JoinType::CrossApply => "Inner Join",
        JoinType::Left | JoinType::OuterApply => "Left Outer Join",
        JoinType::Right => "Right Outer Join",
        JoinType::Full => "Full Outer Join",
    }
}

fn flip_logical(l: &str) -> &'static str {
    match l {
        "Left Outer Join" => "Right Outer Join",
        "Right Outer Join" => "Left Outer Join",
        "Inner Join" => "Inner Join",
        _ => "Full Outer Join",
    }
}

fn ndv(s: &Src, col: &str) -> f64 {
    if s.is_unique(col) { s.rows.max(1.0) } else { (s.rows * 0.1).max(1.0) }
}

fn join_rows(l: f64, r: f64, srcs: &[Src], i: usize, keys: &[Key], rest: &[&Expr], jt: JoinType) -> f64 {
    let mut out = if let Some(k) = keys.first() {
        l * r / ndv(&srcs[k.outer_idx], &k.outer_col).max(ndv(&srcs[i], &k.inner_col))
    } else {
        l * r * rest.iter().map(|e| sel_of(e)).product::<f64>()
    };
    for _ in keys.iter().skip(1) {
        out *= 0.5;
    }
    out = out.max(1.0);
    match jt {
        JoinType::Left | JoinType::OuterApply => out.max(l),
        JoinType::Right => out.max(r),
        JoinType::Full => out.max(l.max(r)),
        _ => out,
    }
}

#[allow(clippy::too_many_arguments)]
fn join_step(ctx: &mut Ctx, srcs: &[Src], i: usize, outer: Node, local: &[&Expr], local_nl: &[&Expr], jconj: &[&Expr]) -> Node {
    let s = &srcs[i];
    let jt = s.jt.unwrap_or(JoinType::Cross);
    let _ = ctx;
    let keys = equi_keys(srcs, i, jconj);
    let rest: Vec<&Expr> = jconj.iter().enumerate().filter(|(ci, _)| !keys.iter().any(|k| k.conj == *ci)).map(|(_, e)| *e).collect();
    let key_cols: Vec<String> = keys.iter().map(|k| k.inner_col.clone()).collect();
    let l_rows = outer.est_rows.max(1.0);
    let apply = matches!(jt, JoinType::CrossApply | JoinType::OuterApply);

    // `local` inclui as igualdades constantes derivadas pela juncao (p.AId = a.Id e a.Id = 1 => p.AId = 1); `local_nl` nao:
    // o lado interno de um Nested Loops ja recebe a chave da entrada externa, e a cardinalidade da juncao nao pode contar
    // a mesma selecao duas vezes (a entrada externa ja foi filtrada).
    let plain = access_path(s, srcs, local, &[]);
    let r_rows = if local.len() == local_nl.len() { plain.est_rows } else { access_path(s, srcs, local_nl, &[]).est_rows }.max(1.0);
    let out_rows = join_rows(l_rows, r_rows, srcs, i, &keys, &rest, jt);
    let mut cands: Vec<Node> = Vec::new();
    let logical = join_logical(jt);
    let outer_out = outer.output.clone();

    if apply {
        let mut inner = plain.clone();
        inner.scale_execs(l_rows);
        let mut nl = Node::new("Nested Loops", logical, out_rows).with_cost(0.0, l_rows * CPU_NL);
        nl.output = dedup_out(&outer_out, &inner.output);
        nl.order = outer.order.clone();
        nl.ordered = outer.ordered;
        nl.args = format!("{logical}, OUTER REFERENCES");
        nl.children = vec![outer, inner];
        return nl;
    }

    // Nested Loops com busca no indice interno
    if !keys.is_empty() && matches!(jt, JoinType::Inner | JoinType::Left | JoinType::Cross) && s.base_table() {
        // so busca em indice cujas colunas lideres casam com a coluna de juncao (inclusive indice de FK), com Key Lookup
        // quando faltam colunas; sem esse indice nao ha Nested Loops com busca
        if let Some(mut inner) = access_path_opt(s, srcs, local_nl, &key_cols).filter(uses_join) {
            let repl: Vec<(String, String)> = keys
                .iter()
                .map(|k| (format!("{}=[Join]", s.col_name(&k.inner_col)), format!("{}={}", s.col_name(&k.inner_col), srcs[k.outer_idx].col_name(&k.outer_col))))
                .collect();
            patch_join(&mut inner, &repl);
            inner.scale_execs(l_rows);
            let mut nl = Node::new("Nested Loops", logical, out_rows).with_cost(0.0, l_rows * CPU_NL);
            nl.output = dedup_out(&outer_out, &inner.output);
            nl.order = outer.order.clone();
            nl.ordered = outer.ordered;
            let refs = keys.iter().map(|k| srcs[k.outer_idx].col_name(&k.outer_col)).collect::<Vec<_>>().join(", ");
            nl.args = format!("{logical}, OUTER REFERENCES:({refs})");
            if !rest.is_empty() {
                let p = rest.iter().map(|e| fmtp(e, srcs)).collect::<Vec<_>>().join(" AND ");
                nl.args += &format!(", WHERE:({p})");
                nl.predicate = Some(p);
            }
            nl.children = vec![outer.clone(), inner];
            cands.push(nl);
        }
    }

    // Hash Match
    if !keys.is_empty() {
        let build_is_inner = r_rows <= l_rows || !matches!(jt, JoinType::Inner | JoinType::Cross);
        let (b, p) = if build_is_inner { (plain.clone(), outer.clone()) } else { (outer.clone(), plain.clone()) };
        let logical_h = if build_is_inner { logical } else { flip_logical(logical) };
        let cpu = 0.0177 + (b.est_rows + p.est_rows) * 0.00002;
        let mut h = Node::new("Hash Match", logical_h, out_rows).with_cost(0.0, cpu);
        h.output = dedup_out(&p.output, &b.output);
        let (bk, pk): (Vec<String>, Vec<String>) = keys
            .iter()
            .map(|k| {
                let ik = s.col_name(&k.inner_col);
                let ok = srcs[k.outer_idx].col_name(&k.outer_col);
                if build_is_inner { (ik, ok) } else { (ok, ik) }
            })
            .unzip();
        h.args = format!("{logical_h}, HASH:({})=({})", bk.join(", "), pk.join(", "));
        h.extra.push(("HashKeysBuild", bk.join(", ")));
        h.extra.push(("HashKeysProbe", pk.join(", ")));
        if !rest.is_empty() {
            let pr = rest.iter().map(|e| fmtp(e, srcs)).collect::<Vec<_>>().join(" AND ");
            h.args += &format!(", RESIDUAL:({pr})");
            h.predicate = Some(pr);
        }
        h.children = vec![b, p];
        cands.push(h);
    }

    // Merge Join: as duas entradas ja saem ordenadas pela chave
    if let Some(k) = keys.first() {
        if matches!(jt, JoinType::Inner | JoinType::Left | JoinType::Full | JoinType::Right) {
            let lo = outer.order.first().is_some_and(|(a, c)| *a == srcs[k.outer_idx].alias && *c == k.outer_col);
            let ro = plain.order.first().is_some_and(|(a, c)| *a == s.alias && *c == k.inner_col);
            if lo && ro {
                let cpu = (l_rows + r_rows) * 0.0000044 + CPU_FIRST;
                let mut m = Node::new("Merge Join", logical, out_rows).with_cost(0.0, cpu);
                m.output = dedup_out(&outer_out, &plain.output);
                m.order = outer.order.clone();
                m.ordered = true;
                m.args = format!(
                    "{logical}, MERGE:({})=({}), RESIDUAL:({})",
                    srcs[k.outer_idx].col_name(&k.outer_col),
                    s.col_name(&k.inner_col),
                    keys.iter().map(|k| format!("{}={}", srcs[k.outer_idx].col_name(&k.outer_col), s.col_name(&k.inner_col))).collect::<Vec<_>>().join(" AND ")
                );
                m.children = vec![outer.clone(), plain.clone()];
                cands.push(m);
            }
        }
    }

    // Nested Loops sem chave de busca (juncao cruzada ou predicados que nao sao igualdade)
    if cands.is_empty() {
        let mut inner = plain.clone();
        let spool = l_rows > 1.0 && r_rows > 1.0;
        let cpu = l_rows * r_rows * CPU_NL + l_rows * CPU_NL;
        if spool {
            inner.scale_execs(1.0);
        }
        let mut nl = Node::new("Nested Loops", logical, out_rows).with_cost(0.0, cpu);
        nl.output = dedup_out(&outer_out, &inner.output);
        nl.order = outer.order.clone();
        nl.ordered = outer.ordered;
        nl.args = logical.to_string();
        if !rest.is_empty() {
            let p = rest.iter().map(|e| fmtp(e, srcs)).collect::<Vec<_>>().join(" AND ");
            nl.args += &format!(", WHERE:({p})");
            nl.predicate = Some(p);
        }
        if matches!(jt, JoinType::Cross) && jconj.is_empty() && l_rows * r_rows > 10_000.0 {
            nl.warnings.push("Sem predicado de junção: o produto cartesiano entre as entradas pode retornar muitas linhas.".into());
        }
        nl.children = vec![outer.clone(), inner];
        cands.push(nl);
    }

    // Entrada externa de uma linha (seek por igualdade em chave unica): o SQL Server usa Nested Loops, pois o Hash Match
    // leria a entrada interna inteira
    if l_rows <= 1.0 && cands.iter().any(|c| c.op == "Nested Loops") {
        cands.retain(|c| c.op == "Nested Loops");
    }
    // Aviso: junção grande sem indice util
    let mut best = cands.into_iter().min_by(|a, b| a.subtree().partial_cmp(&b.subtree()).unwrap()).unwrap();
    if best.op == "Hash Match" && s.base_table() && s.meta.as_ref().is_some_and(|m| m.indexes.is_empty()) && s.rows >= 1000.0 {
        best.warnings.push(format!(
            "A tabela {} não tem índices e participa de uma junção grande; crie um índice nas colunas de junção.",
            s.col_name("").trim_end_matches(".[]")
        ));
    }
    best
}


// ---------------------------------------------------------------------------------------------
// Ordem de juncao e subconsultas
// ---------------------------------------------------------------------------------------------

fn perms(n: usize) -> Vec<Vec<usize>> {
    match n {
        2 => vec![vec![0, 1], vec![1, 0]],
        3 => vec![vec![0, 1, 2], vec![0, 2, 1], vec![1, 0, 2], vec![1, 2, 0], vec![2, 0, 1], vec![2, 1, 0]],
        _ => vec![(0..n).collect()],
    }
}

fn is_inner_like(jt: Option<JoinType>) -> bool {
    matches!(jt, None | Some(JoinType::Inner) | Some(JoinType::Cross))
}

fn join_all<'a>(ctx: &mut Ctx, srcs: &[Src<'a>], plain: &[&'a Expr]) -> Node {
    let n = srcs.len();
    if (2..=3).contains(&n) && srcs.iter().all(|s| is_inner_like(s.jt)) {
        let mut cands: Vec<(Node, f64)> = Vec::new();
        for perm in perms(n) {
            let mut v: Vec<Src<'a>> = perm.iter().map(|&i| srcs[i].clone()).collect();
            for (k, s) in v.iter_mut().enumerate() {
                s.jt = if k == 0 { None } else { Some(JoinType::Inner) };
            }
            cands.push(join_ordered_x(ctx, &v, plain));
        }
        // Menor custo; entre ordens de custo parecido (ate 50% acima do minimo) vence a de menor entrada externa
        // (cardinalidade estimada depois dos predicados: seek por igualdade em chave unica = 1 linha), como o SQL Server.
        let min = cands.iter().map(|c| c.0.subtree()).fold(f64::INFINITY, f64::min);
        let mut best: Option<(Node, f64)> = None;
        for c in cands {
            // entrada externa de uma linha por busca em indice: Nested Loops sempre compensa (janela de custo maior)
            let driver = c.1 <= 1.0 && outer_is_seek(&c.0);
            if c.0.subtree() > min * if driver { 4.0 } else { 1.5 } {
                continue;
            }
            let better = match &best {
                None => true,
                Some(b) => {
                    if c.1 < b.1 * 0.999 {
                        true
                    } else if c.1 <= b.1 * 1.001 {
                        // mesma cardinalidade externa: busca por indice na entrada externa antes de varredura, depois custo
                        let (cs, bs) = (outer_is_seek(&c.0), outer_is_seek(&b.0));
                        (cs && !bs) || (cs == bs && c.0.subtree() < b.0.subtree() * 0.999)
                    } else {
                        false
                    }
                }
            };
            if better {
                best = Some(c);
            }
        }
        return best.unwrap().0;
    }
    join_ordered(ctx, srcs, plain)
}

fn join_ordered<'a>(ctx: &mut Ctx, srcs: &[Src<'a>], plain: &[&'a Expr]) -> Node {
    join_ordered_x(ctx, srcs, plain).0
}

/// A folha mais a esquerda do plano (a primeira fonte da juncao) e uma busca em indice?
fn outer_is_seek(n: &Node) -> bool {
    match n.children.first() {
        Some(c) if !matches!(n.op.as_str(), "Key Lookup" | "RID Lookup") => outer_is_seek(c),
        _ => n.op.ends_with("Seek"),
    }
}

/// Plano da juncao na ordem dada; devolve tambem as linhas estimadas da primeira entrada (a externa).
fn join_ordered_x<'a>(ctx: &mut Ctx, srcs: &[Src<'a>], plain: &[&'a Expr]) -> (Node, f64) {
    let n = srcs.len();
    let inner_only = srcs.iter().all(|s| is_inner_like(s.jt));
    let mut local: Vec<Vec<&Expr>> = vec![Vec::new(); n];
    let mut jconj: Vec<Vec<&Expr>> = vec![Vec::new(); n];
    let mut residual: Vec<&Expr> = Vec::new();
    let pushable: Vec<bool> = (0..n)
        .map(|i| {
            !matches!(srcs[i].jt, Some(JoinType::Left | JoinType::Full | JoinType::OuterApply))
                && !srcs[i + 1..].iter().any(|s| matches!(s.jt, Some(JoinType::Right | JoinType::Full)))
        })
        .collect();
    for e in plain {
        let (idx, _) = refs_of(e, srcs);
        match idx.len() {
            0 => {
                if pushable[0] { local[0].push(e) } else { residual.push(e) }
            }
            1 => {
                if pushable[idx[0]] { local[idx[0]].push(e) } else { residual.push(e) }
            }
            _ => {
                let m = *idx.iter().max().unwrap();
                if is_inner_like(srcs[m].jt) { jconj[m].push(e) } else { residual.push(e) }
            }
        }
    }
    for (i, s) in srcs.iter().enumerate() {
        for e in s.on.iter().copied() {
            let (idx, _) = refs_of(e, srcs);
            if idx.is_empty() {
                local[i].push(e);
            } else if idx.len() == 1 && (inner_only || idx[0] == i) {
                local[idx[0]].push(e);
            } else {
                let m = *idx.iter().max().unwrap();
                jconj[if inner_only { m.max(1).min(n - 1) } else { i }].push(e);
            }
        }
    }
    // Transitividade das igualdades constantes (so em juncoes internas): a.Id = 1 e p.AId = a.Id => p.AId = 1.
    // O predicado derivado vale para a leitura da fonte e para a estimativa; o lado interno de um Nested Loops usa
    // `local` (sem os derivados), porque ali a chave vem da entrada externa.
    let mut srcs_v: Vec<Src<'a>> = srcs.to_vec();
    let mut derived: Vec<Vec<Expr>> = vec![Vec::new(); n];
    if inner_only {
        let mut bound: Vec<(usize, String, Expr)> = Vec::new();
        for (i, ls) in local.iter().enumerate() {
            for e in ls {
                if let Expr::Binary { left, op: BinOp::Eq, right } = e {
                    for (c, v) in [(left, right), (right, left)] {
                        if let Some((q, col)) = simple_col(c) {
                            if resolve(srcs, &q, &col) == Some(i) && is_value(v, srcs) && !bound.iter().any(|b| b.0 == i && b.1 == col) {
                                bound.push((i, col, (**v).clone()));
                            }
                        }
                    }
                }
            }
        }
        let mut changed = !bound.is_empty();
        while changed {
            changed = false;
            for js in jconj.iter() {
                for e in js {
                    let Expr::Binary { left, op: BinOp::Eq, right } = e else { continue };
                    let (Some((lq, lc)), Some((rq, rc))) = (simple_col(left), simple_col(right)) else { continue };
                    let (Some(li), Some(ri)) = (resolve(srcs, &lq, &lc), resolve(srcs, &rq, &rc)) else { continue };
                    if li == ri {
                        continue;
                    }
                    for (ai, ac, bi, bc, bexpr) in [(li, &lc, ri, &rc, right), (ri, &rc, li, &lc, left)] {
                        let Some(v) = bound.iter().find(|b| b.0 == ai && &b.1 == ac).map(|b| b.2.clone()) else { continue };
                        if bound.iter().any(|b| b.0 == bi && &b.1 == bc) {
                            continue;
                        }
                        bound.push((bi, bc.clone(), v.clone()));
                        derived[bi].push(Expr::Binary { left: Box::new((**bexpr).clone()), op: BinOp::Eq, right: Box::new(v) });
                        srcs_v[bi].deq.push(bc.clone());
                        changed = true;
                    }
                }
            }
        }
    }
    let srcs = &srcs_v[..];
    let local_all: Vec<Vec<&Expr>> = (0..n).map(|i| local[i].iter().copied().chain(derived[i].iter()).collect()).collect();

    let mut node = access_path(&srcs[0], srcs, &local_all[0], &[]);
    let first_rows = node.est_rows;
    for i in 1..n {
        node = join_step(ctx, srcs, i, node, &local_all[i], &local[i], &jconj[i]);
    }
    if !residual.is_empty() {
        let sel: f64 = residual.iter().map(|e| sel_of(e)).product();
        let rows = (node.est_rows * sel).max(1.0);
        let p = residual.iter().map(|e| fmtp(e, srcs)).collect::<Vec<_>>().join(" AND ");
        node = mk_filter(node, p, rows);
    }
    (node, first_rows)
}

#[derive(Clone, Copy, PartialEq)]
enum Sub {
    Semi,
    Anti,
    Scalar,
    Outer,
}

fn attach_sub(ctx: &mut Ctx, node: Node, q: &Query, srcs: &[Src], kind: Sub, pred: Option<String>, sel: f64) -> Node {
    let corr = is_correlated(q, srcs);
    let mut inner = plan_query(ctx, q, srcs);
    let l = node.est_rows.max(1.0);
    let (logical, rows) = match kind {
        Sub::Semi => ("Left Semi Join", (l * sel).max(1.0)),
        Sub::Anti => ("Left Anti Semi Join", (l * (1.0 - sel)).max(1.0)),
        Sub::Scalar => ("Inner Join", (l * sel).max(1.0)),
        Sub::Outer => ("Left Outer Join", l),
    };
    if corr {
        inner.scale_execs(l);
    }
    if !corr && matches!(kind, Sub::Semi | Sub::Anti) && inner.est_rows * l > 1000.0 {
        let cpu = 0.0177 + (inner.est_rows + l) * 0.00002;
        let mut h = Node::new("Hash Match", logical, rows).with_cost(0.0, cpu);
        h.output = node.output.clone();
        h.args = format!("{logical}, HASH:(subconsulta)");
        h.predicate = pred;
        h.children = vec![inner, node];
        return h;
    }
    let mut nl = Node::new("Nested Loops", logical, rows).with_cost(0.0, l * CPU_NL);
    nl.output = node.output.clone();
    nl.order = node.order.clone();
    nl.ordered = node.ordered;
    nl.args = logical.to_string();
    if let Some(p) = &pred {
        nl.args += &format!(", WHERE:({p})");
    }
    nl.predicate = pred;
    nl.children = vec![node, inner];
    nl
}

/// Aplica as condicoes do WHERE que contem subconsultas.
fn apply_sub_conjs(ctx: &mut Ctx, mut node: Node, conjs: &[&Expr], srcs: &[Src]) -> Node {
    for e in conjs {
        let text = fmtp(e, srcs);
        match e {
            Expr::Exists { subquery, negated } => {
                node = attach_sub(ctx, node, subquery, srcs, if *negated { Sub::Anti } else { Sub::Semi }, None, 0.5);
            }
            Expr::InSubquery { subquery, negated, .. } => {
                node = attach_sub(ctx, node, subquery, srcs, if *negated { Sub::Anti } else { Sub::Semi }, None, 0.5);
            }
            _ => {
                let mut qs = Vec::new();
                collect_sub(e, &mut qs);
                let s = sel_of(e);
                for (i, q) in qs.into_iter().enumerate() {
                    node = attach_sub(ctx, node, q, srcs, Sub::Scalar, if i == 0 { Some(text.clone()) } else { None }, if i == 0 { s } else { 1.0 });
                }
            }
        }
    }
    node
}

// ---------------------------------------------------------------------------------------------
// ORDER BY / TOP / OFFSET
// ---------------------------------------------------------------------------------------------

fn count_of(e: &Expr) -> Option<f64> {
    match e {
        Expr::Literal(Literal::Int(n)) => Some(*n as f64),
        Expr::Literal(Literal::Decimal(s)) => s.parse().ok(),
        Expr::Literal(Literal::Float(f)) => Some(*f),
        _ => None,
    }
}

fn key_info(srcs: &[Src], e: &Expr) -> (Option<OrderCol>, String) {
    if let Some((q, c)) = simple_col(e) {
        if let Some(i) = resolve(srcs, &q, &c) {
            return (Some((srcs[i].alias.clone(), c.clone())), srcs[i].col_name(&c));
        }
    }
    (None, fmtp(e, srcs))
}

fn finish(ctx: &mut Ctx, mut node: Node, srcs: &[Src], order_by: &[OrderByExpr], top: Option<&TopClause>, of: Option<&OffsetFetch>) -> Node {
    let _ = ctx;
    let topn: Option<f64> = top.filter(|t| !t.percent).map(|t| count_of(&t.count).unwrap_or(100.0));
    if !order_by.is_empty() {
        let keys: Vec<SortKey> = order_by
            .iter()
            .map(|o| {
                let (k, t) = key_info(srcs, &o.expr);
                (k, t, o.asc != Some(false))
            })
            .collect();
        let all_asc = keys.iter().all(|k| k.2);
        let all_desc = keys.iter().all(|k| !k.2);
        let known = keys.iter().all(|k| k.0.is_some());
        let covered = known
            && node.ordered
            && node.order.len() >= keys.len()
            && keys.iter().enumerate().all(|(i, k)| Some(&node.order[i]) == k.0.as_ref());
        if covered && all_asc {
            require_order(&mut node, false);
        } else if covered && all_desc && require_order(&mut node, true) {
            // varredura invertida do indice
        } else {
            let logical = if topn.is_some() && of.is_none() { "TopN Sort" } else { "Sort" };
            let mut s = mk_sort(node, &keys, "Sort");
            s.logical = logical.into();
            if let Some(n) = topn {
                if of.is_none() {
                    s.args = format!("TOP {}, {}", n as u64, s.args);
                    let c = sort_cost(s.est_rows.min(n.max(2.0) * 4.0).max(2.0));
                    s.cpu = c.1;
                }
            }
            node = s;
        }
    }
    if let Some(o) = of {
        let off = count_of(&o.offset).unwrap_or(0.0);
        let fetch = o.fetch.as_ref().and_then(count_of);
        let rows = fetch.unwrap_or((node.est_rows - off).max(1.0)).min((node.est_rows - off).max(1.0));
        let goal = off + fetch.unwrap_or(node.est_rows);
        row_goal(&mut node, goal);
        let mut args = format!("OFFSET EXPRESSION:({})", fmt_expr(&o.offset));
        if let Some(f) = &o.fetch {
            args += &format!(", TOP EXPRESSION:({})", fmt_expr(f));
        }
        node = mk_top(node, rows, args);
    } else if let Some(t) = top {
        let inrows = node.est_rows;
        let rows = if t.percent { (inrows * count_of(&t.count).unwrap_or(10.0) / 100.0).max(1.0) } else { count_of(&t.count).unwrap_or(100.0).min(inrows).max(0.0) };
        if !t.percent {
            row_goal(&mut node, rows);
        }
        let mut args = format!("TOP EXPRESSION:({})", fmt_expr(&t.count));
        if t.percent {
            args += " PERCENT";
        }
        if t.with_ties {
            args += ", WITH TIES";
        }
        node = mk_top(node, rows, args);
    }
    node
}

// ---------------------------------------------------------------------------------------------
// SELECT
// ---------------------------------------------------------------------------------------------

fn collect_aggs<'a>(e: &'a Expr, out: &mut Vec<&'a Expr>) {
    walk(e, &mut |x| {
        if is_agg_call(x) && !out.contains(&x) {
            out.push(x);
        }
    });
}

/// ORDER BY 2 / ORDER BY alias: troca pela expressao da lista de colunas.
fn resolve_order(sel: &Select, order_by: &[OrderByExpr]) -> Vec<OrderByExpr> {
    let item = |i: usize| match sel.projection.get(i) {
        Some(SelectItem::Expr { expr, .. }) => Some(expr.clone()),
        _ => None,
    };
    order_by
        .iter()
        .map(|o| {
            let e = match &o.expr {
                Expr::Literal(Literal::Int(n)) if *n >= 1 => item(*n as usize - 1),
                Expr::Identifier(a) => sel.projection.iter().find_map(|it| match it {
                    SelectItem::Expr { expr, alias: Some(al) } if al.eq_ignore_ascii_case(a) => Some(expr.clone()),
                    _ => None,
                }),
                _ => None,
            };
            OrderByExpr { expr: e.unwrap_or_else(|| o.expr.clone()), asc: o.asc }
        })
        .collect()
}

fn plan_select<'a>(ctx: &mut Ctx, sel: &'a Select, order_by: &[OrderByExpr], of: Option<&'a OffsetFetch>, outer: &[Src]) -> Node {
    let ob_owned = resolve_order(sel, order_by);
    let order_by: &[OrderByExpr] = &ob_owned;
    let mut srcs = build_sources(ctx, &sel.from, outer);

    let mut exprs: Vec<&Expr> = Vec::new();
    for it in &sel.projection {
        match it {
            SelectItem::Expr { expr, .. } | SelectItem::VarAssign { expr, .. } => exprs.push(expr),
            SelectItem::Wildcard => srcs.iter_mut().for_each(|s| s.star = true),
            SelectItem::QualifiedWildcard(p) => {
                let q = p.last().map(|x| x.to_lowercase());
                for s in srcs.iter_mut() {
                    if Some(&s.alias) == q.as_ref() {
                        s.star = true;
                    }
                }
            }
        }
    }
    if let Some(w) = &sel.where_clause {
        exprs.push(w);
    }
    for g in &sel.group_by {
        match g {
            GroupByExpr::Expr(e) => exprs.push(e),
            GroupByExpr::Rollup(l) | GroupByExpr::Cube(l) => exprs.extend(l.iter()),
            GroupByExpr::GroupingSets(ls) => exprs.extend(ls.iter().flatten()),
        }
    }
    if let Some(h) = &sel.having {
        exprs.push(h);
    }
    exprs.extend(order_by.iter().map(|o| &o.expr));
    let ons: Vec<&Expr> = srcs.iter().flat_map(|s| s.on.iter().copied()).collect();
    exprs.extend(ons);
    mark_needs(&mut srcs, &exprs);
    let first_key: Option<&Expr> = order_by.first().map(|o| &o.expr).or_else(|| match sel.group_by.first() {
        Some(GroupByExpr::Expr(e)) => Some(e),
        _ => None,
    });
    if let Some((q, c)) = first_key.and_then(simple_col) {
        if let Some(i) = resolve(&srcs, &q, &c) {
            srcs[i].want = Some(c);
        }
    }

    let mut wc: Vec<&Expr> = Vec::new();
    if let Some(w) = &sel.where_clause {
        conjuncts(w, &mut wc);
    }
    let (sub_c, plain): (Vec<&Expr>, Vec<&Expr>) = wc.into_iter().partition(|e| refs_of(e, &srcs).1);

    let mut node = if srcs.is_empty() {
        let mut n = Node::new("Constant Scan", "Constant Scan", 1.0).with_cost(0.0, 0.0000001);
        n.args = "VALUES:(())".into();
        if plain.is_empty() {
            n
        } else {
            let p = plain.iter().map(|e| fmt_expr(e)).collect::<Vec<_>>().join(" AND ");
            let sel_ = plain.iter().map(|e| sel_of(e)).product::<f64>();
            mk_filter(n, p, (1.0 * sel_).max(1.0))
        }
    } else {
        join_all(ctx, &srcs, &plain)
    };
    node = apply_sub_conjs(ctx, node, &sub_c, &srcs);

    // agregacao
    let mut aggs: Vec<&Expr> = Vec::new();
    for it in &sel.projection {
        if let SelectItem::Expr { expr, .. } = it {
            collect_aggs(expr, &mut aggs);
        }
    }
    if let Some(h) = &sel.having {
        collect_aggs(h, &mut aggs);
    }
    for o in order_by {
        collect_aggs(&o.expr, &mut aggs);
    }
    let keys: Vec<&Expr> = sel
        .group_by
        .iter()
        .flat_map(|g| match g {
            GroupByExpr::Expr(e) => vec![e],
            GroupByExpr::Rollup(l) | GroupByExpr::Cube(l) => l.iter().collect(),
            GroupByExpr::GroupingSets(ls) => ls.iter().flatten().collect(),
        })
        .collect();
    let aggregated = !keys.is_empty() || !aggs.is_empty();
    if aggregated {
        let single = single_row_sources(&srcs, &plain);
        node = plan_aggregate(ctx, node, &srcs, &keys, &aggs, &single);
        if let Some(h) = &sel.having {
            let rows = (node.est_rows * sel_of(h)).max(1.0);
            node = mk_filter(node, fmtp(h, &srcs), rows);
        }
    }

    // subconsultas escalares na lista de colunas
    for it in &sel.projection {
        if let SelectItem::Expr { expr, .. } | SelectItem::VarAssign { expr, .. } = it {
            let mut qs = Vec::new();
            collect_sub(expr, &mut qs);
            for q in qs {
                node = attach_sub(ctx, node, q, &srcs, Sub::Outer, None, 1.0);
            }
        }
    }

    // funcoes de janela
    let mut win: Option<&WindowSpec> = None;
    for it in &sel.projection {
        if let SelectItem::Expr { expr, .. } = it {
            walk(expr, &mut |x| {
                if let Expr::Function { over: Some(w), .. } = x {
                    if win.is_none() {
                        win = Some(w);
                    }
                }
            });
        }
    }
    if let Some(w) = win {
        let mut keys_w: Vec<SortKey> = Vec::new();
        for p in &w.partition_by {
            let (k, t) = key_info(&srcs, p);
            keys_w.push((k, t, true));
        }
        for o in &w.order_by {
            let (k, t) = key_info(&srcs, &o.expr);
            keys_w.push((k, t, o.asc != Some(false)));
        }
        let covered = !keys_w.is_empty()
            && node.ordered
            && keys_w.iter().all(|k| k.0.is_some())
            && keys_w.iter().enumerate().all(|(i, k)| node.order.get(i) == k.0.as_ref());
        if !keys_w.is_empty() && !covered {
            node = mk_sort(node, &keys_w, "Sort");
        }
        let part = w.partition_by.iter().map(|p| fmtp(p, &srcs)).collect::<Vec<_>>().join(", ");
        let mut seg = Node::new("Segment", "Segment", node.est_rows).with_cost(0.0, node.est_rows * 0.0000002);
        seg.output = node.output.clone();
        seg.order = node.order.clone();
        seg.ordered = node.ordered;
        seg.args = format!("GROUP BY:({part})");
        seg.children = vec![node];
        let mut sp = Node::new("Sequence Project", "Compute Scalar", seg.est_rows).with_cost(0.0, seg.est_rows * 0.0000003);
        sp.output = seg.output.clone();
        sp.order = seg.order.clone();
        sp.ordered = seg.ordered;
        let nm = ctx.expr_name();
        sp.output.push(nm.clone());
        sp.args = format!("DEFINE:({nm}=window)");
        sp.children = vec![seg];
        node = sp;
    }

    // expressoes calculadas da lista de colunas
    let mut defs: Vec<(String, String)> = Vec::new();
    let mut proj_keys: Vec<SortKey> = Vec::new();
    for it in &sel.projection {
        if let SelectItem::Expr { expr, .. } = it {
            let trivial = simple_col(expr).is_some() || is_agg_call(expr) || matches!(expr, Expr::Subquery(_)) || has_window(expr);
            if !trivial {
                defs.push((ctx.expr_name(), fmtp(expr, &srcs)));
            }
            proj_keys.push(key_info(&srcs, expr).pipe_asc());
        }
    }
    if !defs.is_empty() && !(srcs.is_empty() && sel.projection.iter().all(|i| matches!(i, SelectItem::Expr { expr: Expr::Literal(_), .. }))) {
        node = mk_compute(node, defs);
    }

    // DISTINCT
    if sel.distinct && !aggregated {
        let unique = sel.projection.iter().any(|it| match it {
            SelectItem::Expr { expr, .. } => simple_col(expr)
                .and_then(|(q, c)| resolve(&srcs, &q, &c).map(|i| srcs[i].is_unique(&c)))
                .unwrap_or(false),
            SelectItem::Wildcard => srcs.iter().any(|s| s.meta.as_ref().is_some_and(|m| m.indexes.iter().any(|i| i.primary || i.unique))),
            _ => false,
        });
        if !unique && !proj_keys.is_empty() {
            let in_rows = node.est_rows;
            let out_rows = in_rows.sqrt().max(1.0).min(in_rows);
            let sorted = mk_sort(node.clone(), &proj_keys, "Distinct Sort");
            let sort_cost = sorted.subtree() - node.subtree();
            let hash_cpu = 0.0177 + in_rows * 0.00002;
            if sort_cost <= hash_cpu {
                let mut s = sorted;
                s.est_rows = out_rows;
                node = s;
            } else {
                let mut h = Node::new("Hash Match", "Aggregate", out_rows).with_cost(0.0, hash_cpu);
                h.output = node.output.clone();
                h.args = format!("HASH:({}), RESIDUAL:(true)", proj_keys.iter().map(|k| k.1.clone()).collect::<Vec<_>>().join(", "));
                h.children = vec![node];
                node = h;
            }
        }
    }

    finish(ctx, node, &srcs, order_by, sel.top.as_ref(), of)
}

trait PipeAsc {
    fn pipe_asc(self) -> SortKey;
}
impl PipeAsc for (Option<OrderCol>, String) {
    fn pipe_asc(self) -> SortKey {
        (self.0, self.1, true)
    }
}

/// Fontes que contribuem com no maximo uma linha: algum indice unico (ou a PK) tem todas as colunas ligadas a um
/// valor por igualdade no WHERE (`a.Id = 1`). Todas as linhas da juncao repetem o mesmo valor das colunas dessa fonte.
fn single_row_sources(srcs: &[Src], conjs: &[&Expr]) -> Vec<bool> {
    let mut bound: Vec<Vec<String>> = vec![Vec::new(); srcs.len()];
    for e in conjs {
        let Expr::Binary { left, op: BinOp::Eq, right } = e else { continue };
        for (c, v) in [(left, right), (right, left)] {
            if let Some((q, col)) = simple_col(c) {
                if let Some(i) = resolve(srcs, &q, &col) {
                    if is_value(v, srcs) && !bound[i].contains(&col) {
                        bound[i].push(col);
                    }
                }
            }
        }
    }
    srcs.iter()
        .enumerate()
        .map(|(i, s)| {
            s.base_table()
                && s.meta.as_ref().is_some_and(|m| {
                    m.indexes.iter().any(|ix| {
                        (ix.unique || ix.primary) && !ix.columns.is_empty() && ix.columns.iter().all(|c| bound[i].contains(&c.to_lowercase()))
                    })
                })
        })
        .collect()
}

fn plan_aggregate(ctx: &mut Ctx, node: Node, srcs: &[Src], keys: &[&Expr], aggs: &[&Expr], single: &[bool]) -> Node {
    let in_rows = node.est_rows.max(1.0);
    let defs: Vec<(String, String)> = aggs.iter().map(|a| (ctx.expr_name(), fmtp(a, srcs))).collect();
    let define = defs.iter().map(|(n, e)| format!("{n}={e}")).collect::<Vec<_>>().join(", ");
    let kinfo: Vec<SortKey> = keys.iter().map(|k| key_info(srcs, k).pipe_asc()).collect();
    let key_text = kinfo.iter().map(|k| k.1.clone()).collect::<Vec<_>>().join(", ");
    let unique_key = keys.iter().any(|k| {
        simple_col(k).and_then(|(q, c)| resolve(srcs, &q, &c).map(|i| srcs[i].is_unique(&c))).unwrap_or(false)
    });
    let out_rows = if keys.is_empty() { 1.0 } else if unique_key { in_rows } else { in_rows.sqrt().max(1.0).min(in_rows) };
    let stream = |child: Node, rows: f64| -> Node {
        let mut s = Node::new("Stream Aggregate", "Aggregate", rows).with_cost(0.0, in_rows * 0.0000006 + 0.0000001);
        s.output = kinfo.iter().map(|k| k.1.clone()).chain(defs.iter().map(|d| d.0.clone())).collect();
        s.order = child.order.clone();
        s.ordered = child.ordered;
        s.args = if keys.is_empty() { format!("DEFINE:({define})") } else { format!("GROUP BY:({key_text}) DEFINE:({define})") };
        s.extra = defs.iter().map(|(n, e)| ("DefinedValues", format!("{n} = {e}"))).collect();
        s.children = vec![child];
        s
    };
    if keys.is_empty() {
        return stream(node, 1.0);
    }
    let covered = kinfo.iter().all(|k| k.0.is_some())
        && node.ordered
        && node.order.len() >= kinfo.len()
        && node.order[..kinfo.len()].iter().all(|o| kinfo.iter().any(|k| k.0.as_ref() == Some(o)));
    if covered {
        let mut node = node;
        require_order(&mut node, false);
        return stream(node, out_rows);
    }
    // Chaves de agrupamento vindas so de fontes de uma linha (a.Id = 1 GROUP BY a.N): so existe um grupo, a entrada ja
    // esta "agrupada" e o SQL Server dispensa o Sort antes do Stream Aggregate.
    let one_group = keys.iter().all(|k| {
        simple_col(k).and_then(|(q, c)| resolve(srcs, &q, &c)).is_some_and(|i| single.get(i).copied().unwrap_or(false))
    });
    if one_group {
        return stream(node, 1.0);
    }
    let sorted = mk_sort(node.clone(), &kinfo, "Sort");
    let sorted_cost = stream(sorted.clone(), out_rows).subtree();
    let hash_cost = node.subtree() + 0.0177 + in_rows * 0.00002;
    if sorted_cost <= hash_cost {
        stream(sorted, out_rows)
    } else {
        let mut h = Node::new("Hash Match", "Aggregate", out_rows).with_cost(0.0, 0.0177 + in_rows * 0.00002);
        h.output = kinfo.iter().map(|k| k.1.clone()).chain(defs.iter().map(|d| d.0.clone())).collect();
        h.args = format!("HASH:({key_text}), RESIDUAL:(true) DEFINE:({define})");
        h.extra = defs.iter().map(|(n, e)| ("DefinedValues", format!("{n} = {e}"))).collect();
        h.children = vec![node];
        h
    }
}

fn plan_set(ctx: &mut Ctx, body: &SetExpr, order_by: &[OrderByExpr], of: Option<&OffsetFetch>, outer: &[Src]) -> Node {
    match body {
        SetExpr::Select(sel) => plan_select(ctx, sel, order_by, of, outer),
        SetExpr::Query(q) => {
            let n = plan_query(ctx, q, outer);
            finish(ctx, n, &[], order_by, None, of)
        }
        SetExpr::Values(rows) => {
            let mut n = Node::new("Constant Scan", "Constant Scan", rows.len() as f64).with_cost(0.0, 0.0000001 * rows.len() as f64);
            n.args = "VALUES:(...)".into();
            n
        }
        SetExpr::SetOperation { op, left, right } => {
            let mut parts: Vec<Node> = Vec::new();
            fn flat(ctx: &mut Ctx, e: &SetExpr, outer: &[Src], parts: &mut Vec<Node>) {
                match e {
                    SetExpr::SetOperation { op: SetOperator::UnionAll, left, right } => {
                        flat(ctx, left, outer, parts);
                        flat(ctx, right, outer, parts);
                    }
                    other => parts.push(plan_set(ctx, other, &[], None, outer)),
                }
            }
            let node = match op {
                SetOperator::UnionAll | SetOperator::Union => {
                    flat(ctx, left, outer, &mut parts);
                    flat(ctx, right, outer, &mut parts);
                    let rows: f64 = parts.iter().map(|p| p.est_rows).sum();
                    let mut c = Node::new("Concatenation", "Concatenation", rows).with_cost(0.0, rows * 0.0000001);
                    let u = ctx.expr_name();
                    c.output = vec![u.clone()];
                    c.args = format!("DEFINE:({u})");
                    c.children = parts;
                    if matches!(op, SetOperator::Union) {
                        let out_rows = rows.sqrt().max(1.0).min(rows);
                        let keys = vec![(None, u, true)];
                        let mut s = mk_sort(c, &keys, "Distinct Sort");
                        s.est_rows = out_rows;
                        s
                    } else {
                        c
                    }
                }
                SetOperator::Except | SetOperator::Intersect => {
                    let l = plan_set(ctx, left, &[], None, outer);
                    let r = plan_set(ctx, right, &[], None, outer);
                    let logical = if matches!(op, SetOperator::Except) { "Left Anti Semi Join" } else { "Left Semi Join" };
                    let rows = if matches!(op, SetOperator::Except) { (l.est_rows * 0.5).max(1.0) } else { l.est_rows.min(r.est_rows).max(1.0) };
                    let cpu = 0.0177 + (l.est_rows + r.est_rows) * 0.00002;
                    let mut h = Node::new("Hash Match", logical, rows).with_cost(0.0, cpu);
                    h.output = l.output.clone();
                    h.args = format!("{logical}, HASH:(colunas)");
                    h.children = vec![r, l];
                    h
                }
            };
            finish(ctx, node, &[], order_by, None, of)
        }
    }
}

fn plan_query(ctx: &mut Ctx, q: &Query, outer: &[Src]) -> Node {
    let mark = ctx.ctes.len();
    for c in &q.ctes {
        ctx.ctes.push((c.name.to_lowercase(), c.columns.clone(), (*c.query).clone()));
    }
    let n = plan_set(ctx, &q.body, &q.order_by, q.offset_fetch.as_ref(), outer);
    ctx.ctes.truncate(mark);
    n
}


// ---------------------------------------------------------------------------------------------
// DML
// ---------------------------------------------------------------------------------------------

fn write_cost(rows: f64) -> (f64, f64) {
    (0.01 + (rows - 1.0).max(0.0) * 0.00005, 0.0000001 * rows.max(1.0))
}

fn write_node(s: &Src, verb: &str, rows: f64, child: Node) -> Node {
    let clustered = s.meta.as_ref().and_then(|m| m.indexes.iter().find(|i| i.clustered));
    let op = if clustered.is_some() { format!("Clustered Index {verb}") } else { format!("Table {verb}") };
    let (io, cpu) = write_cost(rows);
    let mut n = Node::new(&op, verb, rows).with_cost(io, cpu);
    n.obj = Some(obj_for(s, clustered));
    n.args = format!("OBJECT:({})", n.object_string());
    n.output = Vec::new();
    n.children = vec![child];
    n
}

fn root_of(op: &str, child: Option<Node>) -> Node {
    let rows = child.as_ref().map(|c| c.est_rows).unwrap_or(0.0);
    let mut r = Node::new(op, &op.to_lowercase(), rows);
    r.children = child.into_iter().collect();
    r
}

fn strip_dml_warnings(n: &mut Node) {
    n.warnings.retain(|w| !w.starts_with("SELECT *"));
    n.children.iter_mut().for_each(strip_dml_warnings);
}

fn target_source<'a>(ctx: &mut Ctx, target: &'a ObjectName, tf: &'a TableFactor, srcs: &[Src<'a>]) -> Src<'a> {
    let t = target.name().to_lowercase();
    if target.parts.len() == 1 {
        if let Some(s) = srcs.iter().find(|s| s.alias == t) {
            return s.clone();
        }
    }
    make_src(ctx, tf, &[])
}

fn plan_dml_read<'a>(ctx: &mut Ctx, from: &'a [TableWithJoins], tf: &'a TableFactor, where_clause: Option<&'a Expr>, extra: &[&Expr]) -> (Node, Src<'a>) {
    let mut srcs = if from.is_empty() {
        let mut s = make_src(ctx, tf, &[]);
        s.jt = None;
        vec![s]
    } else {
        build_sources(ctx, from, &[])
    };
    let target_name = match tf {
        TableFactor::Table { name, .. } => name,
        _ => unreachable!(),
    };
    let tgt = target_source(ctx, target_name, tf, &srcs);
    if from.is_empty() || !srcs.iter().any(|s| s.alias == tgt.alias) {
        // alvo fora do FROM: entra como primeira fonte
        let mut t = tgt.clone();
        t.jt = None;
        if !from.is_empty() {
            for s in srcs.iter_mut() {
                if s.jt.is_none() {
                    s.jt = Some(JoinType::Cross);
                }
            }
            srcs.insert(0, t);
        }
    }
    let mut exprs: Vec<&Expr> = extra.to_vec();
    if let Some(w) = where_clause {
        exprs.push(w);
    }
    mark_needs(&mut srcs, &exprs);
    for s in srcs.iter_mut() {
        if s.alias == tgt.alias {
            s.star = true;
        }
    }
    let mut wc: Vec<&Expr> = Vec::new();
    if let Some(w) = where_clause {
        conjuncts(w, &mut wc);
    }
    let (sub_c, plain): (Vec<&Expr>, Vec<&Expr>) = wc.into_iter().partition(|e| refs_of(e, &srcs).1);
    let mut node = join_all(ctx, &srcs, &plain);
    node = apply_sub_conjs(ctx, node, &sub_c, &srcs);
    strip_dml_warnings(&mut node);
    let target = srcs.iter().find(|s| s.alias == tgt.alias).cloned().unwrap_or(tgt);
    (node, target)
}

fn plan_insert(ctx: &mut Ctx, table: &ObjectName, source: &InsertSource, ctes: &[Cte]) -> Node {
    let mark = ctx.ctes.len();
    for c in ctes {
        ctx.ctes.push((c.name.to_lowercase(), c.columns.clone(), (*c.query).clone()));
    }
    let tf = TableFactor::Table { name: table.clone(), alias: None, hints: Vec::new() };
    let tgt = make_src(ctx, &tf, &[]);
    let child = match source {
        InsertSource::Values(rows) => {
            let mut n = Node::new("Constant Scan", "Constant Scan", rows.len().max(1) as f64).with_cost(0.0, 0.0000001 * rows.len().max(1) as f64);
            n.args = format!("VALUES:({} linha(s))", rows.len());
            n
        }
        InsertSource::DefaultValues => {
            let mut n = Node::new("Constant Scan", "Constant Scan", 1.0).with_cost(0.0, 0.0000001);
            n.args = "VALUES:(())".into();
            n
        }
        InsertSource::Query(q) => plan_query(ctx, q, &[]),
        InsertSource::Exec(_) => {
            let mut n = Node::new("Table Valued Function", "Table-valued function", 1.0).with_cost(0.0, CPU_FIRST);
            n.args = "OBJECT:(EXEC)".into();
            n
        }
    };
    let rows = child.est_rows;
    let mut w = write_node(&tgt, "Insert", rows, child);
    if tgt.meta.is_none() && tgt.kind == SrcKind::Table {
        w.warnings.push(format!("Estatísticas ausentes: o objeto {} não foi encontrado nos metadados.", w.object_string()));
    }
    ctx.ctes.truncate(mark);
    root_of("INSERT", Some(w))
}

/// Partes de um UPDATE/DELETE que o planejador precisa (agrupadas para nao passar 8 argumentos).
struct DmlParts<'a> {
    is_update: bool,
    ctes: &'a [Cte],
    target: &'a ObjectName,
    assignments: &'a [Assignment],
    from: &'a [TableWithJoins],
    where_clause: Option<&'a Expr>,
    top: Option<&'a TopClause>,
}

fn plan_update_delete(ctx: &mut Ctx, parts: DmlParts) -> Node {
    let DmlParts { is_update, ctes, target, assignments, from, where_clause, top } = parts;
    let mark = ctx.ctes.len();
    for c in ctes {
        ctx.ctes.push((c.name.to_lowercase(), c.columns.clone(), (*c.query).clone()));
    }
    let tf = TableFactor::Table { name: target.clone(), alias: None, hints: Vec::new() };
    let extra: Vec<&Expr> = assignments.iter().map(|a| &a.value).collect();
    let (mut read, tgt) = plan_dml_read(ctx, from, &tf, where_clause, &extra);
    if let Some(t) = top {
        if !t.percent {
            let r = count_of(&t.count).unwrap_or(100.0).min(read.est_rows);
            row_goal(&mut read, r);
            read = mk_top(read, r, format!("TOP EXPRESSION:({})", fmt_expr(&t.count)));
        }
    }
    if is_update {
        let defs: Vec<(String, String)> = assignments
            .iter()
            .filter(|a| !matches!(a.value, Expr::Literal(_)))
            .map(|a| (ctx.expr_name(), fmt_expr(&a.value)))
            .collect();
        if !defs.is_empty() {
            read = mk_compute(read, defs);
        }
    }
    let rows = read.est_rows;
    let mut w = write_node(&tgt, if is_update { "Update" } else { "Delete" }, rows, read);
    if is_update {
        w.args += &format!(", SET:({})", assignments.iter().map(|a| format!("{}={}", qn(a.target.name()), fmt_expr(&a.value))).collect::<Vec<_>>().join(", "));
    }
    if let Some(m) = tgt.meta.as_ref().filter(|m| !is_update && m.indexes.len() > 1) {
        // exclusao mantem os indices secundarios: custo extra por indice
        w.cpu += 0.0000001 * rows * (m.indexes.len() - 1) as f64;
    }
    ctx.ctes.truncate(mark);
    root_of(if is_update { "UPDATE" } else { "DELETE" }, Some(w))
}

fn plan_merge(ctx: &mut Ctx, target: &ObjectName, alias: &Option<String>, source: &TableFactor, on: &Expr) -> Node {
    let tf = TableFactor::Table {
        name: target.clone(),
        alias: alias.as_ref().map(|a| TableAlias { name: a.clone(), columns: Vec::new() }),
        hints: Vec::new(),
    };
    let mut s = make_src(ctx, source, &[]);
    s.jt = None;
    let mut t = make_src(ctx, &tf, &[]);
    t.jt = Some(JoinType::Full);
    let mut oc = Vec::new();
    conjuncts(on, &mut oc);
    t.on = oc;
    t.star = true;
    let mut srcs = vec![s, t];
    mark_needs(&mut srcs, &[on]);
    let tgt = srcs[1].clone();
    let read = join_ordered(ctx, &srcs, &[]);
    let rows = read.est_rows;
    let w = write_node(&tgt, "Merge", rows, read);
    root_of("MERGE", Some(w))
}

// ---------------------------------------------------------------------------------------------
// Instrucoes sem plano e fluxo de controle
// ---------------------------------------------------------------------------------------------

fn stmt_name(s: &Statement) -> &'static str {
    use Statement as S;
    match s {
        S::Query(_) => "SELECT",
        S::Broker(command) => match command {
            BrokerStmt::Endpoint { change, .. } => match change {
                cassql_sql_parser::BrokerDdl::Create { .. } => "CREATE ENDPOINT",
                cassql_sql_parser::BrokerDdl::Alter(_) => "ALTER ENDPOINT",
                cassql_sql_parser::BrokerDdl::Drop => "DROP ENDPOINT",
            },
            BrokerStmt::Route { change, .. } => match change {
                cassql_sql_parser::BrokerDdl::Create { .. } => "CREATE ROUTE",
                cassql_sql_parser::BrokerDdl::Alter(_) => "ALTER ROUTE",
                cassql_sql_parser::BrokerDdl::Drop => "DROP ROUTE",
            },
            BrokerStmt::RemoteBinding { change, .. } => match change {
                cassql_sql_parser::BrokerDdl::Create { .. } => "CREATE REMOTE SERVICE BINDING",
                cassql_sql_parser::BrokerDdl::Alter(_) => "ALTER REMOTE SERVICE BINDING",
                cassql_sql_parser::BrokerDdl::Drop => "DROP REMOTE SERVICE BINDING",
            },
            BrokerStmt::CreateMessageType { .. } => "CREATE MESSAGE TYPE",
            BrokerStmt::AlterMessageType { .. } => "ALTER MESSAGE TYPE",
            BrokerStmt::DropMessageType { .. } => "DROP MESSAGE TYPE",
            BrokerStmt::CreateContract { .. } => "CREATE CONTRACT",
            BrokerStmt::DropContract { .. } => "DROP CONTRACT",
            BrokerStmt::CreateQueue { .. } => "CREATE QUEUE",
            BrokerStmt::AlterQueue { .. } => "ALTER QUEUE",
            BrokerStmt::DropQueue { .. } => "DROP QUEUE",
            BrokerStmt::CreateService { .. } => "CREATE SERVICE",
            BrokerStmt::AlterService { .. } => "ALTER SERVICE",
            BrokerStmt::DropService { .. } => "DROP SERVICE",
            BrokerStmt::BeginDialog { .. } => "BEGIN DIALOG",
            BrokerStmt::BeginConversationTimer { .. } => "BEGIN CONVERSATION TIMER",
            BrokerStmt::Send { .. } => "SEND",
            BrokerStmt::EndConversation { .. } => "END CONVERSATION",
            BrokerStmt::Receive { .. } => "RECEIVE",
            BrokerStmt::GetConversationGroup { .. } => "GET CONVERSATION GROUP",
            BrokerStmt::MoveConversation { .. } => "MOVE CONVERSATION",
            BrokerStmt::WaitFor { .. } => "WAITFOR",
        },
        S::Clr(_) => "CLR",
        S::Insert { .. } => "INSERT",
        S::Update { .. } => "UPDATE",
        S::Delete { .. } => "DELETE",
        S::Merge { .. } => "MERGE",
        S::TruncateTable { .. } => "TRUNCATE TABLE",
        S::CreateDatabase { .. } => "CREATE DATABASE",
        S::AttachDatabase { .. } => "ATTACH DATABASE",
        S::AlterDatabase { .. } => "ALTER DATABASE",
        S::AlterServerAffinity { .. } => "ALTER SERVER CONFIGURATION",
        S::DropDatabase { .. } => "DROP DATABASE",
        S::Use { .. } => "USE DATABASE",
        S::CreateTable { .. } => "CREATE TABLE",
        S::AlterTable { .. } => "ALTER TABLE",
        S::DropTable { .. } => "DROP TABLE",
        S::CreateIndex { .. } => "CREATE INDEX",
        S::DropIndex { .. } => "DROP INDEX",
        S::AlterIndex { .. } => "ALTER INDEX",
        S::CreateView { .. } => "CREATE VIEW",
        S::AlterView { .. } => "ALTER VIEW",
        S::DropView { .. } => "DROP VIEW",
        S::CreateSchema { .. } => "CREATE SCHEMA",
        S::AlterSchema { .. } => "ALTER SCHEMA",
        S::DropSchema { .. } => "DROP SCHEMA",
        S::CreateProcedure { .. } => "CREATE PROCEDURE",
        S::AlterProcedure { .. } => "ALTER PROCEDURE",
        S::DropProcedure { .. } => "DROP PROCEDURE",
        S::CreateFunction { .. } => "CREATE FUNCTION",
        S::AlterFunction { .. } => "ALTER FUNCTION",
        S::DropFunction { .. } => "DROP FUNCTION",
        S::CreateTrigger { .. } => "CREATE TRIGGER",
        S::AlterTrigger { .. } => "ALTER TRIGGER",
        S::DropTrigger { .. } => "DROP TRIGGER",
        S::EnableDisableTrigger { .. } => "ENABLE/DISABLE TRIGGER",
        S::CreateSequence { .. } => "CREATE SEQUENCE",
        S::AlterSequence { .. } => "ALTER SEQUENCE",
        S::DropSequence { .. } => "DROP SEQUENCE",
        S::CreateSynonym { .. } => "CREATE SYNONYM",
        S::DropSynonym { .. } => "DROP SYNONYM",
        S::CreateType { .. } => "CREATE TYPE",
        S::DropType { .. } => "DROP TYPE",
        S::Declare { .. } => "DECLARE",
        S::SetVariable { .. } => "ASSIGN",
        S::SetOption(_) => "SET",
        S::If { .. } => "IF",
        S::While { .. } => "WHILE",
        S::Break => "BREAK",
        S::Continue => "CONTINUE",
        S::Block(_) => "BEGIN/END",
        S::TryCatch { .. } => "TRY/CATCH",
        S::Throw { .. } => "THROW",
        S::Raiserror { .. } => "RAISERROR",
        S::Return(_) => "RETURN",
        S::Goto(_) => "GOTO",
        S::Label(_) => "LABEL",
        S::Exec(e) => match e.target {
            ExecTarget::Procedure(_) => "EXECUTE PROC",
            ExecTarget::DynamicSql(_) => "EXECUTE STRING",
        },
        S::Print(_) => "PRINT",
        S::Dbcc { .. } => "DBCC",
        S::DeclareCursor { .. } => "DECLARE CURSOR",
        S::OpenCursor { .. } => "OPEN CURSOR",
        S::FetchCursor { .. } => "FETCH CURSOR",
        S::CloseCursor { .. } => "CLOSE CURSOR",
        S::DeallocateCursor { .. } => "DEALLOCATE CURSOR",
        S::WaitFor { .. } => "WAITFOR",
        S::Kill { .. } => "KILL",
        S::Reconfigure { .. } => "RECONFIGURE",
        S::Checkpoint { .. } => "CHECKPOINT",
        S::ExecuteAs { .. } => "EXECUTE AS",
        S::Revert => "REVERT",
        S::BeginTran { .. } => "BEGIN TRANSACTION",
        S::Commit { .. } => "COMMIT TRANSACTION",
        S::Rollback { .. } => "ROLLBACK TRANSACTION",
        S::SaveTran { .. } => "SAVE TRANSACTION",
        S::CreateLogin { .. } => "CREATE LOGIN",
        S::AlterLogin { .. } => "ALTER LOGIN",
        S::DropLogin { .. } => "DROP LOGIN",
        S::CreateUser { .. } => "CREATE USER",
        S::AlterUser { .. } => "ALTER USER",
        S::DropUser { .. } => "DROP USER",
        S::CreateRole { .. } => "CREATE ROLE",
        S::AlterRole { .. } => "ALTER ROLE",
        S::DropRole { .. } => "DROP ROLE",
        S::Permission { action, .. } => match action {
            PermissionAction::Grant => "GRANT",
            PermissionAction::Deny => "DENY",
            PermissionAction::Revoke => "REVOKE",
        },
        S::CreateServerRole { .. } => "CREATE SERVER ROLE",
        S::DropServerRole { .. } => "DROP SERVER ROLE",
        S::AlterServerRole { .. } => "ALTER SERVER ROLE",
        S::AlterAuthorization { .. } => "ALTER AUTHORIZATION",
        S::CryptoDdl { .. } => "CRYPTOGRAPHY",
        S::Backup { .. } => "BACKUP",
        S::Restore { .. } => "RESTORE",
        S::AvailabilityGroup { action, .. } => match **action {
            cassql_sql_parser::availability::Action::Create { .. } => "CREATE AVAILABILITY GROUP",
            cassql_sql_parser::availability::Action::Drop => "DROP AVAILABILITY GROUP",
            _ => "ALTER AVAILABILITY GROUP",
        },
    }
}





/// Instrucoes na ordem do texto; BEGIN/END, TRY/CATCH e corpos de IF/WHILE sao abertos. IF/WHILE
/// so geram entrada propria quando a condicao tem subconsulta (`IF EXISTS (SELECT ...)`).
fn flatten<'a>(s: &'a Statement, out: &mut Vec<&'a Statement>) {
    match s {
        Statement::Block(b) => b.iter().for_each(|x| flatten(x, out)),
        Statement::TryCatch { try_body, catch_body } => try_body.iter().chain(catch_body.iter()).for_each(|x| flatten(x, out)),
        Statement::If { condition, then_branch, else_branch } => {
            if has_sub_expr(condition) {
                out.push(s);
            }
            flatten(then_branch, out);
            if let Some(e) = else_branch {
                flatten(e, out);
            }
        }
        Statement::While { condition, body } => {
            if has_sub_expr(condition) {
                out.push(s);
            }
            flatten(body, out);
        }
        Statement::Label(l) if l.starts_with(LINE_MARKER_PREFIX) => {}
        _ => out.push(s),
    }
}

fn has_sub_expr(e: &Expr) -> bool {
    let mut f = false;
    walk_sub(e, &mut f);
    f
}

fn plan_statement(ctx: &mut Ctx, s: &Statement) -> Node {
    use Statement as S;
    match s {
        S::Query(q) => {
            let into = match &q.body {
                SetExpr::Select(sel) => sel.into.clone(),
                _ => None,
            };
            let n = plan_query(ctx, q, &[]);
            match into {
                Some(t) => {
                    let tf = TableFactor::Table { name: t, alias: None, hints: Vec::new() };
                    let src = make_src(ctx, &tf, &[]);
                    let rows = n.est_rows;
                    let mut w = write_node(&src, "Insert", rows, n);
                    w.op = "Table Insert".into();
                    root_of("SELECT INTO", Some(w))
                }
                None => root_of("SELECT", Some(n)),
            }
        }
        S::Insert { ctes, table, source, .. } => plan_insert(ctx, table, source, ctes),
        S::Update { ctes, top, target, assignments, from, where_clause, .. } => {
            plan_update_delete(ctx, DmlParts { is_update: true, ctes, target, assignments, from, where_clause: where_clause.as_ref(), top: top.as_ref() })
        }
        S::Delete { ctes, top, target, from, where_clause, .. } => {
            plan_update_delete(ctx, DmlParts { is_update: false, ctes, target, assignments: &[], from, where_clause: where_clause.as_ref(), top: top.as_ref() })
        }
        S::Merge { ctes, target, target_alias, source, on, .. } => {
            let mark = ctx.ctes.len();
            for c in ctes {
                ctx.ctes.push((c.name.to_lowercase(), c.columns.clone(), (*c.query).clone()));
            }
            let n = plan_merge(ctx, target, target_alias, source, on);
            ctx.ctes.truncate(mark);
            n
        }
        S::If { condition, .. } | S::While { condition, .. } => {
            let mut qs = Vec::new();
            collect_sub(condition, &mut qs);
            let mut r = Node::new(stmt_name(s), &stmt_name(s).to_lowercase(), 0.0);
            for q in qs {
                r.children.push(plan_query(ctx, q, &[]));
            }
            r.est_rows = r.children.first().map_or(0.0, |c| c.est_rows);
            r
        }
        other => Node::new(stmt_name(other), &stmt_name(other).to_lowercase(), 0.0),
    }
}

fn writes_result_set(s: &Statement) -> bool {
    match s {
        Statement::Query(q) => match &q.body {
            SetExpr::Select(sel) => sel.into.is_none() && !sel.projection.iter().all(|i| matches!(i, SelectItem::VarAssign { .. })),
            _ => true,
        },
        _ => false,
    }
}

// ---------------------------------------------------------------------------------------------
// Texto de cada instrucao (o parser nao guarda posicoes: procura o menor prefixo de tokens que
// reproduz a mesma AST)
// ---------------------------------------------------------------------------------------------

use cassql_sql_lexer::{SpannedToken, Token};

fn tok_slice(chars: &[char], toks: &[SpannedToken], a: usize, b: usize) -> String {
    let (s, e) = (toks[a].span.offset, toks[b].span.offset + toks[b].span.len);
    chars[s.min(chars.len())..e.min(chars.len())].iter().collect()
}

fn can_end_before(t: &Token) -> bool {
    !matches!(
        t,
        Token::Comma | Token::Dot | Token::RParen | Token::LParen | Token::Eq | Token::Ne | Token::Lt | Token::Gt | Token::Le | Token::Ge
            | Token::Plus | Token::Minus | Token::Star | Token::Slash | Token::From | Token::Where | Token::On | Token::Join
            | Token::And | Token::Or | Token::As | Token::By | Token::Having | Token::Group | Token::Order | Token::Union
            | Token::Inner | Token::Left | Token::Right | Token::Full | Token::Outer | Token::Cross | Token::In | Token::Is
            | Token::Not | Token::Like | Token::Between | Token::Set | Token::Values | Token::Into | Token::Then | Token::Else
            | Token::When | Token::Case | Token::Over | Token::Using
    )
}

/// Acha, a partir do token `from`, o fim da instrucao igual a `st`. Retorna (inicio, fim) em tokens.
fn find_stmt(toks: &[SpannedToken], chars: &[char], from: usize, st: &Statement, any_start: bool, budget: &mut usize) -> Option<(usize, usize)> {
    let n = toks.len().saturating_sub(1);
    let mut a = from;
    while a < n {
        let start_ok = any_start
            || matches!(toks[a].token, Token::Select | Token::Insert | Token::Update | Token::Delete | Token::Merge | Token::With | Token::LParen);
        if start_ok && !matches!(toks[a].token, Token::Semicolon | Token::Go) {
            let mut e = a;
            while e < n {
                if *budget == 0 {
                    return None;
                }
                let next_ok = e + 1 >= n || can_end_before(&toks[e + 1].token);
                if next_ok {
                    *budget -= 1;
                    if let Ok(v) = cassql_sql_parser::parse_sql(&tok_slice(chars, toks, a, e)) {
                        if v.len() == 1 && &v[0] == st {
                            return Some((a, e));
                        }
                    }
                }
                e += 1;
            }
        }
        if any_start {
            return None;
        }
        a += 1;
    }
    None
}

fn nested_text(text: &str, st: &Statement, budget: &mut usize) -> Option<String> {
    let toks = cassql_sql_lexer::tokenize_spanned(text).ok()?;
    let chars: Vec<char> = text.chars().collect();
    let (a, e) = find_stmt(&toks, &chars, 1, st, false, budget)?;
    Some(tok_slice(&chars, &toks, a, e))
}

fn squash(s: &str) -> String {
    s.trim().to_string()
}

struct Entry<'a> {
    batch: usize,
    text: String,
    stmt: &'a Statement,
}

fn entries<'a>(batches: &'a [Parsed]) -> Vec<Entry<'a>> {
    let mut out = Vec::new();
    for b in batches {
        let toks = cassql_sql_lexer::tokenize_spanned(&b.text).unwrap_or_default();
        let chars: Vec<char> = b.text.chars().collect();
        let n = toks.len().saturating_sub(1);
        let mut budget = 20_000usize;
        let mut cur = 0usize;
        for top in &b.stmts {
            while cur < n && matches!(toks[cur].token, Token::Semicolon) {
                cur += 1;
            }
            let ttext = match (cur < n, find_stmt(&toks, &chars, cur, top, true, &mut budget)) {
                (true, Some((a, e))) => {
                    cur = e + 1;
                    tok_slice(&chars, &toks, a, e)
                }
                _ => {
                    cur = n;
                    b.text.clone()
                }
            };
            let mut flat = Vec::new();
            flatten(top, &mut flat);
            let single = flat.len() == 1 && std::ptr::eq(flat[0], top);
            for st in flat {
                let text = if single {
                    ttext.clone()
                } else {
                    let target: Statement = match st {
                        Statement::If { condition, .. } | Statement::While { condition, .. } => {
                            let mut qs = Vec::new();
                            collect_sub(condition, &mut qs);
                            qs.first().map(|q| Statement::Query(Box::new((*q).clone()))).unwrap_or_else(|| st.clone())
                        }
                        other => other.clone(),
                    };
                    nested_text(&ttext, &target, &mut budget).unwrap_or_else(|| ttext.clone())
                };
                out.push(Entry { batch: b.batch, text: squash(&text), stmt: st });
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------
// build
// ---------------------------------------------------------------------------------------------

fn set_actual(root: &mut Node, rows: u64) {
    root.actual = Some(rows);
    if let Some(c) = root.children.first_mut() {
        c.actual = Some(rows);
    }
}

/// Monta o plano estimado de cada instrucao do lote. `actual_rows` (plano "real"): linhas
/// devolvidas por result set, na ordem; preenchem `actual_rows` dos nos raiz SELECT.
pub fn build(
    sql: &str,
    meta: &HashMap<String, TableMeta>,
    default_db: &str,
    actual_rows: Option<&[u64]>,
) -> anyhow::Result<Value> {
    let batches = parse_script(sql)?;
    let ents = entries(&batches);
    let mut ctx = Ctx { meta, db: default_db.to_string(), next_expr: 1000, ctes: Vec::new(), active: Vec::new() };
    let mut roots: Vec<(usize, String, Node)> = Vec::new();
    let mut rs = 0usize;
    for e in &ents {
        ctx.next_expr = 1000;
        let mut root = plan_statement(&mut ctx, e.stmt);
        if let (Some(rows), true) = (actual_rows, writes_result_set(e.stmt)) {
            if let Some(r) = rows.get(rs) {
                set_actual(&mut root, *r);
            }
            rs += 1;
        } else if writes_result_set(e.stmt) {
            rs += 1;
        }
        let mut next = 0usize;
        let total = root.subtree();
        root.assign(&mut next, total);
        roots.push((e.batch, e.text.clone(), root));
    }
    let mut batch_total: HashMap<usize, f64> = HashMap::new();
    for (b, _, r) in &roots {
        *batch_total.entry(*b).or_default() += r.subtree();
    }
    let plans: Vec<Value> = roots
        .iter()
        .enumerate()
        .map(|(i, (b, text, root))| {
            let cost = root.subtree();
            let bt = batch_total.get(b).copied().unwrap_or(0.0);
            let pct = if bt > 0.0 { cost / bt * 100.0 } else if roots.iter().filter(|r| r.0 == *b).count() > 0 { 100.0 / roots.iter().filter(|r| r.0 == *b).count() as f64 } else { 0.0 };
            json!({
                "statement": text,
                "batch": b,
                "text": text_tree(text, root),
                "xml": xml_doc(text, i + 1, root),
                "cost": r7(cost),
                "cost_pct_batch": (pct * 100.0).round() / 100.0,
                "root": root.to_json(),
            })
        })
        .collect();
    Ok(json!({ "plans": plans }))
}


#[cfg(test)]
mod tests {
    use super::*;

    fn ix(name: &str, clustered: bool, unique: bool, primary: bool, cols: &[&str]) -> IndexMeta {
        IndexMeta { name: name.into(), clustered, unique, primary, columns: cols.iter().map(|c| c.to_string()).collect() }
    }

    fn meta() -> HashMap<String, TableMeta> {
        let mut m = HashMap::new();
        m.insert(
            "db.dbo.clientes".to_string(),
            TableMeta {
                rows: 10_000,
                pages: 200,
                columns: ["id", "nome", "cidade", "criado", "email"].map(String::from).to_vec(),
                indexes: vec![
                    ix("PK_Clientes", true, true, true, &["id"]),
                    ix("IX_Clientes_Cidade", false, false, false, &["cidade"]),
                    ix("UQ_Clientes_Email", false, true, false, &["email"]),
                ],
            },
        );
        m.insert(
            "db.dbo.pedidos".to_string(),
            TableMeta {
                rows: 100_000,
                pages: 1500,
                columns: ["id", "cliente_id", "total", "data"].map(String::from).to_vec(),
                indexes: vec![ix("PK_Pedidos", true, true, true, &["id"]), ix("IX_Pedidos_Cliente", false, false, false, &["cliente_id"])],
            },
        );
        m.insert(
            "db.dbo.itens".to_string(),
            TableMeta { rows: 500_000, pages: 4000, columns: ["pedido_id", "produto", "qtd"].map(String::from).to_vec(), indexes: vec![] },
        );
        m.insert(
            "db.dbo.pequena".to_string(),
            TableMeta {
                rows: 5,
                pages: 1,
                columns: ["k", "v"].map(String::from).to_vec(),
                indexes: vec![ix("PK_Pequena", true, true, true, &["k"])],
            },
        );
        m
    }

    fn plans(sql: &str) -> Vec<Value> {
        let v = build(sql, &meta(), "db", None).unwrap_or_else(|e| panic!("{sql}: {e}"));
        v["plans"].as_array().unwrap().clone()
    }

    fn one(sql: &str) -> Value {
        let p = plans(sql);
        assert_eq!(p.len(), 1, "{sql}: {} planos", p.len());
        p[0].clone()
    }

    fn ops(n: &Value, out: &mut Vec<String>) {
        out.push(n["op"].as_str().unwrap().to_string());
        for c in n["children"].as_array().unwrap() {
            ops(c, out);
        }
    }

    fn all_ops(p: &Value) -> Vec<String> {
        let mut v = Vec::new();
        ops(&p["root"], &mut v);
        v
    }

    fn find<'a>(n: &'a Value, op: &str) -> Option<&'a Value> {
        if n["op"] == op {
            return Some(n);
        }
        n["children"].as_array().unwrap().iter().find_map(|c| find(c, op))
    }

    #[test]
    fn scan_sem_where() {
        let p = one("SELECT * FROM dbo.Clientes");
        let o = all_ops(&p);
        assert_eq!(o, ["SELECT", "Clustered Index Scan"]);
        let s = find(&p["root"], "Clustered Index Scan").unwrap();
        assert_eq!(s["est_rows"], 10000.0);
        assert_eq!(s["object"], "[db].[dbo].[Clientes].[PK_Clientes]");
        assert!((s["cost_pct"].as_f64().unwrap() - 100.0).abs() < 0.01);
        assert!(p["text"].as_str().unwrap().contains("|--Clustered Index Scan(OBJECT:([db].[dbo].[Clientes].[PK_Clientes]))"));
    }

    #[test]
    fn heap_vira_table_scan() {
        let o = all_ops(&one("SELECT * FROM Itens"));
        assert_eq!(o, ["SELECT", "Table Scan"]);
    }

    #[test]
    fn seek_pela_pk() {
        let p = one("SELECT nome FROM Clientes WHERE id = 5");
        assert_eq!(all_ops(&p), ["SELECT", "Clustered Index Seek"]);
        let s = find(&p["root"], "Clustered Index Seek").unwrap();
        assert_eq!(s["est_rows"], 1.0);
        assert_eq!(s["seek_predicate"], "[db].[dbo].[Clientes].[id]=(5)");
        assert!(p["text"].as_str().unwrap().contains("SEEK:([db].[dbo].[Clientes].[id]=(5))"));
    }

    #[test]
    fn seek_com_intervalo() {
        let p = one("SELECT nome FROM Clientes WHERE id > 100 AND id <= 200");
        let s = find(&p["root"], "Clustered Index Seek").unwrap();
        assert!(s["seek_predicate"].as_str().unwrap().contains("[id]>(100)"));
        assert_eq!(s["est_rows"], 900.0);
    }

    #[test]
    fn predicado_residual_no_seek() {
        let p = one("SELECT * FROM Clientes WHERE id = 5 AND nome = N'Ana'");
        let s = find(&p["root"], "Clustered Index Seek").unwrap();
        assert!(s["predicate"].as_str().unwrap().contains("N'Ana'"));
    }

    #[test]
    fn indice_nao_clusterizado_com_lookup() {
        let p = one("SELECT * FROM Clientes WHERE email = N'a@b.c'");
        assert_eq!(all_ops(&p), ["SELECT", "Nested Loops", "Index Seek", "Key Lookup"]);
        let nl = find(&p["root"], "Nested Loops").unwrap();
        assert_eq!(nl["logical_op"], "Inner Join");
        let lk = find(&p["root"], "Key Lookup").unwrap();
        assert!(lk["warnings"].as_array().unwrap().iter().any(|w| w.as_str().unwrap().contains("SELECT *")));
        assert_eq!(lk["est_rows"], 1.0);
        assert!(p["text"].as_str().unwrap().contains("Key Lookup(OBJECT:([db].[dbo].[Clientes].[PK_Clientes])"));
    }

    #[test]
    fn indice_cobre_a_consulta() {
        let p = one("SELECT id, cidade FROM Clientes WHERE cidade = N'Rio'");
        assert_eq!(all_ops(&p), ["SELECT", "Index Seek"]);
    }

    #[test]
    fn like_prefixo_usa_seek_e_like_curinga_inicial_nao() {
        let p = one("SELECT id, cidade FROM Clientes WHERE cidade LIKE N'Ri%'");
        assert!(find(&p["root"], "Index Seek").is_some());
        let q = one("SELECT id, cidade FROM Clientes WHERE cidade LIKE N'%io'");
        assert!(find(&q["root"], "Index Seek").is_none());
    }

    #[test]
    fn funcao_na_coluna_impede_seek() {
        let p = one("SELECT nome FROM Clientes WHERE id + 0 = 5");
        assert_eq!(all_ops(&p), ["SELECT", "Clustered Index Scan"]);
        let s = one("SELECT nome FROM Clientes WHERE CAST(id AS varchar(10)) = '5'");
        let sc = find(&s["root"], "Clustered Index Scan").unwrap();
        assert!(sc["warnings"].as_array().unwrap().iter().any(|w| w.as_str().unwrap().contains("CAST")));
    }

    #[test]
    fn join_nested_loops_com_seek() {
        let p = one("SELECT c.nome, p.total FROM Clientes c JOIN Pedidos p ON p.cliente_id = c.id WHERE c.id = 7");
        let o = all_ops(&p);
        assert!(o.contains(&"Nested Loops".to_string()), "{o:?}");
        assert!(o.contains(&"Clustered Index Seek".to_string()), "{o:?}");
        assert!(o.contains(&"Index Seek".to_string()), "{o:?}");
    }

    #[test]
    fn join_hash_sem_indice() {
        let p = one("SELECT p.id, i.qtd FROM Pedidos p JOIN Itens i ON i.pedido_id = p.id");
        let h = find(&p["root"], "Hash Match").unwrap();
        assert_eq!(h["logical_op"], "Inner Join");
        assert!(h["args"].as_str().unwrap().contains("HASH:"));
        assert_eq!(h["children"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn join_merge_quando_ordenado_pela_chave() {
        let p = one("SELECT a.nome, b.nome FROM Clientes a JOIN Clientes b ON a.id = b.id");
        assert!(find(&p["root"], "Merge Join").is_some(), "{:?}", all_ops(&p));
    }

    #[test]
    fn left_join_mantem_linhas() {
        let p = one("SELECT c.id, p.id FROM Clientes c LEFT JOIN Pedidos p ON p.cliente_id = c.id");
        let j = ["Nested Loops", "Hash Match", "Merge Join"].iter().find_map(|o| find(&p["root"], o)).unwrap();
        assert_eq!(j["logical_op"], "Left Outer Join");
        assert!(j["est_rows"].as_f64().unwrap() >= 10_000.0);
    }

    #[test]
    fn agregacao_hash_e_stream() {
        let p = one("SELECT cliente_id, SUM(total) FROM Pedidos GROUP BY cliente_id");
        let o = all_ops(&p);
        assert!(o.contains(&"Hash Match".to_string()) || o.contains(&"Stream Aggregate".to_string()), "{o:?}");
        let q = one("SELECT COUNT(*) FROM Pedidos");
        assert!(find(&q["root"], "Stream Aggregate").is_some());
        assert_eq!(find(&q["root"], "Stream Aggregate").unwrap()["est_rows"], 1.0);
        // agrupar pela chave do indice: entrada ja ordenada, sem Sort
        let r = one("SELECT id, MAX(nome) FROM Clientes GROUP BY id");
        assert!(find(&r["root"], "Stream Aggregate").is_some());
        assert!(find(&r["root"], "Sort").is_none());
    }

    #[test]
    fn ordenacao_e_dispensada_pelo_indice() {
        let p = one("SELECT * FROM Clientes ORDER BY nome");
        assert_eq!(all_ops(&p), ["SELECT", "Sort", "Clustered Index Scan"]);
        let q = one("SELECT * FROM Clientes ORDER BY id");
        assert_eq!(all_ops(&q), ["SELECT", "Clustered Index Scan"]);
        let r = one("SELECT * FROM Clientes ORDER BY id DESC");
        assert_eq!(all_ops(&r), ["SELECT", "Clustered Index Scan"]);
        assert_eq!(find(&r["root"], "Clustered Index Scan").unwrap()["scan_direction"], "BACKWARD");
    }

    #[test]
    fn top_com_e_sem_sort() {
        let p = one("SELECT TOP 10 * FROM Clientes");
        assert_eq!(all_ops(&p), ["SELECT", "Top", "Clustered Index Scan"]);
        assert_eq!(find(&p["root"], "Top").unwrap()["est_rows"], 10.0);
        let q = one("SELECT TOP 10 * FROM Clientes ORDER BY nome");
        assert_eq!(all_ops(&q), ["SELECT", "Top", "Sort", "Clustered Index Scan"]);
        assert_eq!(find(&q["root"], "Sort").unwrap()["logical_op"], "TopN Sort");
    }

    #[test]
    fn distinct_union_e_expressoes() {
        let d = one("SELECT DISTINCT cidade FROM Clientes");
        let o = all_ops(&d);
        assert!(o.contains(&"Sort".to_string()) || o.contains(&"Hash Match".to_string()), "{o:?}");
        let u = one("SELECT id FROM Clientes UNION ALL SELECT id FROM Pedidos");
        assert_eq!(find(&u["root"], "Concatenation").unwrap()["children"].as_array().unwrap().len(), 2);
        let c = one("SELECT id, nome + N'!' FROM Clientes");
        assert_eq!(all_ops(&c), ["SELECT", "Compute Scalar", "Clustered Index Scan"]);
        let k = one("SELECT 1, N'a'");
        assert_eq!(all_ops(&k), ["SELECT", "Constant Scan"]);
        let g = one("SELECT GETDATE()");
        assert_eq!(all_ops(&g), ["SELECT", "Compute Scalar", "Constant Scan"]);
    }

    #[test]
    fn subconsultas() {
        let p = one("SELECT * FROM Clientes c WHERE EXISTS (SELECT 1 FROM Pedidos p WHERE p.cliente_id = c.id)");
        let j = find(&p["root"], "Nested Loops").unwrap();
        assert_eq!(j["logical_op"], "Left Semi Join");
        let q = one("SELECT * FROM Clientes c WHERE NOT EXISTS (SELECT 1 FROM Pedidos p WHERE p.cliente_id = c.id)");
        assert_eq!(find(&q["root"], "Nested Loops").unwrap()["logical_op"], "Left Anti Semi Join");
        let r = one("SELECT * FROM Clientes WHERE id IN (SELECT cliente_id FROM Pedidos)");
        assert!(["Nested Loops", "Hash Match"].iter().any(|o| find(&r["root"], o).is_some_and(|n| n["logical_op"] == "Left Semi Join")));
    }

    #[test]
    fn cte_e_derivada() {
        let p = one("WITH c AS (SELECT id, nome FROM Clientes WHERE id < 50) SELECT * FROM c");
        assert!(find(&p["root"], "Clustered Index Seek").is_some());
        let q = one("SELECT x.id FROM (SELECT id FROM Clientes WHERE id = 3) x");
        assert!(find(&q["root"], "Clustered Index Seek").is_some());
    }

    #[test]
    fn temp_e_variavel_de_tabela() {
        let p = one("SELECT * FROM #t");
        assert_eq!(all_ops(&p), ["SELECT", "Table Scan"]);
        let s = find(&p["root"], "Table Scan").unwrap();
        assert_eq!(s["est_rows"], 1000.0);
        assert!(s["warnings"].as_array().unwrap().is_empty());
        let q = one("SELECT * FROM @v");
        assert_eq!(find(&q["root"], "Table Scan").unwrap()["est_rows"], 1.0);
    }

    #[test]
    fn estatisticas_ausentes() {
        let p = one("SELECT * FROM dbo.Desconhecida WHERE a = 1");
        let s = find(&p["root"], "Table Scan").unwrap();
        assert!(s["warnings"].as_array().unwrap().iter().any(|w| w.as_str().unwrap().contains("Estatísticas ausentes")));
    }

    #[test]
    fn dml() {
        let i = one("INSERT INTO Clientes (id, nome) VALUES (1, N'a'), (2, N'b')");
        assert_eq!(all_ops(&i), ["INSERT", "Clustered Index Insert", "Constant Scan"]);
        let i2 = one("INSERT INTO Pequena SELECT id, nome FROM Clientes WHERE id < 10");
        assert_eq!(all_ops(&i2)[..3], ["INSERT", "Clustered Index Insert", "Clustered Index Seek"]);
        let u = one("UPDATE Clientes SET nome = N'x' WHERE id = 3");
        assert_eq!(all_ops(&u), ["UPDATE", "Clustered Index Update", "Clustered Index Seek"]);
        let d = one("DELETE FROM Pedidos WHERE cliente_id = 9");
        let o = all_ops(&d);
        assert_eq!(o[0], "DELETE");
        assert_eq!(o[1], "Clustered Index Delete");
        let h = one("DELETE FROM Itens WHERE pedido_id = 1");
        assert_eq!(all_ops(&h), ["DELETE", "Table Delete", "Table Scan"]);
        let m = one("MERGE INTO Clientes t USING Pequena s ON t.id = s.k WHEN MATCHED THEN DELETE;");
        assert_eq!(m["root"]["op"], "MERGE");
    }

    #[test]
    fn select_into() {
        let p = one("SELECT id INTO #x FROM Clientes");
        assert_eq!(p["root"]["op"], "SELECT INTO");
    }

    #[test]
    fn ddl_e_instrucoes_sem_plano() {
        for (sql, op) in [
            ("CREATE TABLE T (a int)", "CREATE TABLE"),
            ("DROP TABLE T", "DROP TABLE"),
            ("SET NOCOUNT ON", "SET"),
            ("DECLARE @a int", "DECLARE"),
            ("EXEC sp_who", "EXECUTE PROC"),
            ("USE master", "USE DATABASE"),
            ("CREATE INDEX IX ON Clientes(nome)", "CREATE INDEX"),
        ] {
            let p = one(sql);
            assert_eq!(p["root"]["op"], op, "{sql}");
            assert!(p["root"]["children"].as_array().unwrap().is_empty());
            assert_eq!(p["root"]["est_cost"], 0.0);
            assert_eq!(p["cost"], 0.0);
        }
    }

    #[test]
    fn lote_com_varias_instrucoes_e_go() {
        let sql = "SET NOCOUNT ON;\nSELECT * FROM Clientes;\nSELECT * FROM Pedidos\nGO\nSELECT 1\nGO\nSELECT 2\n";
        let p = plans(sql);
        assert_eq!(p.len(), 5);
        assert_eq!(p[0]["batch"], 1);
        assert_eq!(p[1]["statement"], "SELECT * FROM Clientes");
        assert_eq!(p[2]["statement"], "SELECT * FROM Pedidos");
        assert_eq!(p[3]["batch"], 2);
        assert_eq!(p[4]["batch"], 3);
        assert_eq!(p[4]["statement"], "SELECT 2");
        let a = p[1]["cost_pct_batch"].as_f64().unwrap();
        let b = p[2]["cost_pct_batch"].as_f64().unwrap();
        assert!((a + b - 100.0).abs() < 0.1, "{a} {b}");
        assert!(b > a);
    }

    #[test]
    fn go_com_repeticao_gera_um_plano() {
        assert_eq!(plans("SELECT 1\nGO 3\n").len(), 1);
    }

    #[test]
    fn if_com_subconsulta_e_corpo() {
        let p = plans("IF EXISTS (SELECT 1 FROM Clientes WHERE id = 1) BEGIN SELECT * FROM Pequena END");
        assert_eq!(p.len(), 2);
        assert_eq!(p[0]["root"]["op"], "IF");
        assert!(find(&p[0]["root"], "Clustered Index Seek").is_some());
        assert_eq!(p[1]["root"]["op"], "SELECT");
    }

    #[test]
    fn actual_rows_nos_selects() {
        let v = build("SELECT * FROM Clientes; INSERT INTO Pequena VALUES (1, 2); SELECT * FROM Pedidos", &meta(), "db", Some(&[7, 9])).unwrap();
        let p = v["plans"].as_array().unwrap();
        assert_eq!(p[0]["root"]["actual_rows"], 7);
        assert_eq!(p[0]["root"]["children"][0]["actual_rows"], 7);
        assert!(p[1]["root"].get("actual_rows").is_none());
        assert_eq!(p[2]["root"]["actual_rows"], 9);
    }

    #[test]
    fn referenced_tables_lista() {
        let r = referenced_tables(
            "WITH c AS (SELECT * FROM dbo.A) SELECT * FROM c JOIN Outro.dbo.B ON 1=1 JOIN #t ON 1=1 JOIN @v v ON 1=1 \
             WHERE EXISTS (SELECT 1 FROM sales.C WHERE x = 1); INSERT INTO dbo.A SELECT * FROM dbo.A; UPDATE D SET x = 1 FROM D JOIN E ON 1=1; \
             DELETE FROM F; MERGE G USING H ON 1=1 WHEN MATCHED THEN DELETE;",
        );
        let k: Vec<String> = r.iter().map(|t| t.key("db")).collect();
        assert_eq!(
            k,
            ["db.dbo.a", "outro.dbo.b", "db.sales.c", "db.dbo.d", "db.dbo.e", "db.dbo.f", "db.dbo.g", "db.dbo.h"]
        );
        assert_eq!(r[1].db.as_deref(), Some("Outro"));
        assert!(referenced_tables("SELEC oops").is_empty());
    }

    #[test]
    fn erro_de_sintaxe_vira_erro() {
        let e = build("SELECT * FROM WHERE", &HashMap::new(), "db", None).unwrap_err().to_string();
        assert!(e.contains("102") || e.contains("syntax"), "{e}");
    }

    #[test]
    fn xml_e_bem_formado() {
        let p = one("SELECT c.nome, p.total FROM Clientes c JOIN Pedidos p ON p.cliente_id = c.id WHERE c.nome = N'a<b&c' ORDER BY p.total");
        let x = p["xml"].as_str().unwrap();
        assert!(x.starts_with("<?xml"));
        assert!(x.contains("<ShowPlanXML"));
        assert!(x.contains("PhysicalOp=\"Sort\""));
        assert!(x.contains("a&lt;b&amp;c"));
        // tags balanceadas
        let mut stack: Vec<String> = Vec::new();
        let b = x.as_bytes();
        let mut i = 0;
        while i < b.len() {
            if b[i] == b'<' {
                let j = x[i..].find('>').unwrap() + i;
                let tag = &x[i + 1..j];
                if tag.starts_with('?') {
                } else if let Some(name) = tag.strip_prefix('/') {
                    assert_eq!(stack.pop().as_deref(), Some(name), "tag fechada fora de ordem");
                } else if !tag.ends_with('/') {
                    stack.push(tag.split_whitespace().next().unwrap().to_string());
                }
                i = j;
            }
            i += 1;
        }
        assert!(stack.is_empty(), "{stack:?}");
    }

    #[test]
    fn custos_somam_100_por_cento() {
        let p = one("SELECT c.nome, SUM(p.total) FROM Clientes c JOIN Pedidos p ON p.cliente_id = c.id GROUP BY c.nome ORDER BY 2");
        fn sum(n: &Value) -> f64 {
            n["cost_pct"].as_f64().unwrap() + n["children"].as_array().unwrap().iter().map(sum).sum::<f64>()
        }
        let s = sum(&p["root"]);
        assert!((s - 100.0).abs() < 0.5, "{s}");
        let mut seen = Vec::new();
        fn ids(n: &Value, o: &mut Vec<i64>) {
            o.push(n["id"].as_i64().unwrap());
            n["children"].as_array().unwrap().iter().for_each(|c| ids(c, o));
        }
        ids(&p["root"], &mut seen);
        let mut sorted = seen.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), seen.len());
    }

    #[test]
    fn script_grande_nao_estoura() {
        let mut sql = String::new();
        for i in 0..40 {
            sql += &format!("SELECT * FROM Clientes WHERE id = {i};\n");
        }
        assert_eq!(plans(&sql).len(), 40);
    }

    fn meta_a_pedido(rows_a: u64, rows_p: u64) -> HashMap<String, TableMeta> {
        let mut m = HashMap::new();
        m.insert(
            "db.dbo.a".to_string(),
            TableMeta {
                rows: rows_a,
                pages: (rows_a / 100).max(1),
                columns: ["Id", "N"].map(String::from).to_vec(),
                indexes: vec![ix("PK_A", true, true, true, &["Id"])],
            },
        );
        m.insert(
            "db.dbo.pedido".to_string(),
            TableMeta {
                rows: rows_p,
                pages: (rows_p / 50).max(1),
                columns: ["Id", "AId", "Total"].map(String::from).to_vec(),
                indexes: vec![ix("PK_Pedido", true, true, true, &["Id"]), ix("IX_Pedido_AId", false, false, false, &["AId"])],
            },
        );
        m
    }

    const SQL_A_PEDIDO: &str = "SELECT a.N, SUM(p.Total) AS Total FROM dbo.A a JOIN dbo.Pedido p ON p.AId = a.Id WHERE a.Id = 1 GROUP BY a.N ORDER BY Total DESC";

    fn plan_a_pedido(rows_a: u64, rows_p: u64, sql: &str) -> Value {
        let v = build(sql, &meta_a_pedido(rows_a, rows_p), "db", None).unwrap();
        v["plans"][0].clone()
    }

    fn walk_ops<'a>(n: &'a Value, out: &mut Vec<&'a Value>) {
        out.push(n);
        for c in n["children"].as_array().unwrap() {
            walk_ops(c, out);
        }
    }

    /// Estrutura esperada do caso A x Pedido (idem SQL Server): A por seek na PK como entrada externa; por dentro,
    /// Index Seek no indice da FK (aid = a.id) com Key Lookup na PK de Pedido.
    fn confere_a_pedido(pl: &Value, rotulo: &str) {
        let o = all_ops(pl);
        assert_eq!(
            o,
            ["SELECT", "Sort", "Stream Aggregate", "Nested Loops", "Clustered Index Seek", "Nested Loops", "Index Seek", "Key Lookup"],
            "{rotulo}: {o:?}\n{}",
            pl["text"]
        );
        let sa = find(&pl["root"], "Stream Aggregate").unwrap();
        // sem Sort entre o Nested Loops e o Stream Aggregate (uma unica linha de A)
        assert_eq!(sa["children"][0]["op"], "Nested Loops", "{rotulo}");
        let nl = &sa["children"][0];
        assert_eq!(nl["children"][0]["op"], "Clustered Index Seek", "{rotulo}");
        assert_eq!(nl["children"][0]["object"], "[db].[dbo].[A].[PK_A]", "{rotulo}");
        assert_eq!(nl["children"][0]["est_rows"], 1.0, "{rotulo}");
        assert_eq!(nl["children"][0]["seek_predicate"], "[db].[dbo].[A].[Id]=(1)", "{rotulo}");
        let inner = &nl["children"][1];
        assert_eq!(inner["op"], "Nested Loops", "{rotulo}");
        let ix = &inner["children"][0];
        assert_eq!(ix["op"], "Index Seek", "{rotulo}");
        assert_eq!(ix["object"], "[db].[dbo].[Pedido].[IX_Pedido_AId]", "{rotulo}");
        assert_eq!(ix["seek_predicate"], "[db].[dbo].[Pedido].[AId]=[db].[dbo].[A].[Id]", "{rotulo}");
        let lk = &inner["children"][1];
        assert_eq!(lk["op"], "Key Lookup", "{rotulo}");
        assert_eq!(lk["object"], "[db].[dbo].[Pedido].[PK_Pedido]", "{rotulo}");
    }

    #[test]
    fn a_pedido_um_seek_externo_e_index_seek_com_lookup_por_dentro() {
        for (a, p) in [(0, 0), (1, 3), (100, 1000), (10_000, 100_000)] {
            confere_a_pedido(&plan_a_pedido(a, p, SQL_A_PEDIDO), &format!("A={a} Pedido={p}"));
        }
    }

    #[test]
    fn a_pedido_independe_da_ordem_do_from() {
        let sql = "SELECT a.N, SUM(p.Total) AS Total FROM dbo.Pedido p JOIN dbo.A a ON p.AId = a.Id WHERE a.Id = 1 GROUP BY a.N ORDER BY Total DESC";
        confere_a_pedido(&plan_a_pedido(10_000, 100_000, sql), "Pedido primeiro");
        let sql2 = "SELECT a.N, SUM(p.Total) AS Total FROM dbo.A a JOIN dbo.Pedido p ON a.Id = p.AId WHERE 1 = a.Id GROUP BY a.N ORDER BY Total DESC";
        confere_a_pedido(&plan_a_pedido(10_000, 100_000, sql2), "predicados invertidos");
    }

    #[test]
    fn a_pedido_nested_loops_exige_indice_na_coluna_de_juncao() {
        // sem o indice da FK nao ha busca por dentro: Hash Match, com Pedido filtrado pela igualdade derivada (aid = 1)
        let mut m = meta_a_pedido(10_000, 100_000);
        m.get_mut("db.dbo.pedido").unwrap().indexes.retain(|i| i.clustered);
        let v = build(SQL_A_PEDIDO, &m, "db", None).unwrap();
        let pl = &v["plans"][0];
        let o = all_ops(pl);
        assert!(!o.contains(&"Index Seek".to_string()), "{o:?}");
        let mut nodes = Vec::new();
        walk_ops(&pl["root"], &mut nodes);
        let ped = nodes.iter().find(|n| n["object"].as_str().is_some_and(|s| s.contains("[Pedido]"))).unwrap();
        assert!(ped["predicate"].as_str().unwrap_or("").contains("[AId]=(1)"), "{}", pl["text"]);
        // a igualdade derivada reduz a estimativa da leitura de Pedido (100000 linhas -> poucas)
        assert!(ped["est_rows"].as_f64().unwrap() <= 10.0, "{}", ped["est_rows"]);
    }

    #[test]
    fn transitividade_de_igualdade_constante_na_estimativa() {
        let pl = plan_a_pedido(10_000, 100_000, SQL_A_PEDIDO);
        let nl = find(&pl["root"], "Stream Aggregate").unwrap()["children"][0].clone();
        // A (1 linha) x Pedido por aid: poucas linhas, nunca 100000
        let est = nl["est_rows"].as_f64().unwrap();
        assert!((1.0..=20.0).contains(&est), "{est}");
        let ix = &nl["children"][1]["children"][0];
        assert!(ix["est_rows"].as_f64().unwrap() <= 20.0, "{}", ix["est_rows"]);
    }

    #[test]
    fn agregado_sem_igualdade_na_chave_unica_mantem_o_sort() {
        // sem a.Id = constante, a entrada tem varias linhas e o agrupamento por a.N precisa de Sort ou Hash
        let sql = "SELECT a.N, SUM(p.Total) AS Total FROM dbo.A a JOIN dbo.Pedido p ON p.AId = a.Id WHERE a.Id > 1 GROUP BY a.N";
        let pl = plan_a_pedido(10_000, 100_000, sql);
        let o = all_ops(&pl);
        assert!(o.contains(&"Sort".to_string()) || o.iter().any(|x| x == "Hash Match"), "{o:?}\n{}", pl["text"]);
        let sa = find(&pl["root"], "Stream Aggregate");
        if let Some(sa) = sa {
            assert_eq!(sa["children"][0]["op"], "Sort");
        }
    }

    #[test]
    fn entrada_externa_de_varias_linhas_continua_por_custo() {
        // duas tabelas grandes sem filtro: sem entrada de 1 linha, a ordem continua sendo a de menor custo (Hash Match)
        let pl = plan_a_pedido(10_000, 100_000, "SELECT a.N, p.Total FROM dbo.A a JOIN dbo.Pedido p ON p.AId = a.Id");
        assert!(find(&pl["root"], "Hash Match").is_some(), "{}", pl["text"]);
    }}
