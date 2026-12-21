use crate::logical::{collect_plan_table_names, combine_conjuncts, split_conjuncts, LogicalPlan};
use cassql_catalog::{CatalogManager, IndexCatalogMeta};
use cassql_sql_parser::{
    BinOp, Expr, FunctionArg, JoinType, Literal, OrderByExpr, SelectItem, SetOperator, UnaryOp,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Mutex;

// ============================================================================
// Table Statistics & Registry
// ============================================================================

/// Per-table cardinality and column distinct-value statistics used by the cost model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TableStats {
    pub row_count: u64,
    pub page_count: u64,
    pub distinct_counts: HashMap<String, u64>,
}

impl Default for TableStats {
    fn default() -> Self {
        Self {
            row_count: 1_000,
            page_count: 20,
            distinct_counts: HashMap::new(),
        }
    }
}

impl TableStats {
    pub fn new(row_count: u64, page_count: u64) -> Self {
        Self {
            row_count,
            page_count: page_count.max(1),
            distinct_counts: HashMap::new(),
        }
    }

    pub fn with_distinct(mut self, column: impl Into<String>, distinct: u64) -> Self {
        self.distinct_counts
            .insert(column.into().to_ascii_lowercase(), distinct);
        self
    }

    pub fn distinct_count(&self, column: &str) -> Option<u64> {
        self.distinct_counts.get(&column.to_ascii_lowercase()).copied()
    }
}

/// Registry storing [`TableStats`] keyed case-insensitively by `(schema, table)`.
#[derive(Debug, Clone, Default)]
pub struct StatsRegistry {
    tables: HashMap<(String, String), TableStats>,
}

impl StatsRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, schema: &str, table: &str, stats: TableStats) {
        self.tables.insert(
            (schema.to_ascii_lowercase(), table.to_ascii_lowercase()),
            stats,
        );
    }

    pub fn get(&self, schema: &str, table: &str) -> Option<&TableStats> {
        self.tables
            .get(&(schema.to_ascii_lowercase(), table.to_ascii_lowercase()))
    }

    pub fn get_or_default(&self, schema: &str, table: &str) -> TableStats {
        self.get(schema, table).cloned().unwrap_or_default()
    }

    /// Estimates predicate selectivity in `(0.0, 1.0]` for a table filter expression.
    pub fn estimate_selectivity(&self, schema: &str, table: &str, predicate: &Expr) -> f64 {
        let stats = self.get(schema, table);
        estimate_expr_selectivity(predicate, stats)
    }

    /// Estimates output row count for an arbitrary [`LogicalPlan`] subtree.
    pub fn estimate_cardinality(&self, plan: &LogicalPlan) -> f64 {
        match plan {
            LogicalPlan::TableScan {
                schema,
                table,
                filter,
                ..
            } => {
                let st = self.get_or_default(schema, table);
                let base = st.row_count.max(1) as f64;
                if let Some(f) = filter {
                    let sel = estimate_expr_selectivity(f, Some(&st));
                    (base * sel).max(1.0)
                } else {
                    base
                }
            }
            LogicalPlan::SystemViewScan { .. } => 50.0,
            LogicalPlan::Values(rows) => rows.len().max(1) as f64,
            LogicalPlan::EmptyRow => 1.0,
            LogicalPlan::Filter { input, predicate } => {
                let base = self.estimate_cardinality(input);
                let sel = estimate_expr_selectivity(predicate, None);
                (base * sel).max(1.0)
            }
            LogicalPlan::Project { input, .. }
            | LogicalPlan::Sort { input, .. }
            | LogicalPlan::Window { input, .. } => self.estimate_cardinality(input),
            LogicalPlan::Distinct { input } => (self.estimate_cardinality(input) * 0.7).max(1.0),
            LogicalPlan::Limit { input, fetch, .. } => {
                let base = self.estimate_cardinality(input);
                if let Some(Expr::Literal(Literal::Int(n))) = fetch {
                    base.min((*n).max(0) as f64)
                } else {
                    base.min(100.0)
                }
            }
            LogicalPlan::Aggregate {
                input, group_by, ..
            } => {
                if group_by.is_empty() {
                    1.0
                } else {
                    (self.estimate_cardinality(input) * 0.25).max(1.0)
                }
            }
            LogicalPlan::Join {
                left,
                right,
                join_type,
                on,
            } => {
                let lr = self.estimate_cardinality(left);
                let rr = self.estimate_cardinality(right);
                match join_type {
                    JoinType::Cross => lr * rr,
                    _ if on.is_some() => (lr * rr / lr.max(rr).max(1.0)).max(1.0),
                    _ => (lr * rr * 0.25).max(1.0),
                }
            }
            LogicalPlan::SetOp { left, right, op, .. } => {
                let lr = self.estimate_cardinality(left);
                let rr = self.estimate_cardinality(right);
                match op {
                    SetOperator::UnionAll => lr + rr,
                    SetOperator::Union => (lr + rr) * 0.85,
                    SetOperator::Intersect => lr.min(rr) * 0.5,
                    SetOperator::Except => (lr * 0.7).max(1.0),
                }
            }
            LogicalPlan::Cte { body, .. } => self.estimate_cardinality(body),
        }
    }
}

fn estimate_expr_selectivity(expr: &Expr, stats: Option<&TableStats>) -> f64 {
    match expr {
        Expr::Literal(Literal::Bool(true)) => 1.0,
        Expr::Literal(Literal::Bool(false)) => 0.0001,
        Expr::Binary {
            left,
            op: BinOp::And,
            right,
        } => {
            let sl = estimate_expr_selectivity(left, stats);
            let sr = estimate_expr_selectivity(right, stats);
            (sl * sr).max(0.0001)
        }
        Expr::Binary {
            left,
            op: BinOp::Or,
            right,
        } => {
            let sl = estimate_expr_selectivity(left, stats);
            let sr = estimate_expr_selectivity(right, stats);
            (sl + sr - sl * sr).min(1.0)
        }
        Expr::Binary {
            left,
            op: BinOp::Eq,
            right,
        } => {
            if let Some((col, _)) = extract_col_const_cmp(left, BinOp::Eq, right) {
                if let Some(st) = stats {
                    if let Some(ndv) = st.distinct_count(&col) {
                        if ndv > 0 {
                            return (1.0 / ndv as f64).clamp(0.0001, 1.0);
                        }
                    }
                    if st.row_count > 0 {
                        return (1.0 / (st.row_count as f64).sqrt()).clamp(0.001, 0.2);
                    }
                }
                return 0.05;
            }
            0.1
        }
        Expr::Binary {
            op: BinOp::Ne, ..
        } => 0.9,
        Expr::Binary {
            op: BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge,
            ..
        } => 0.30,
        Expr::Between { negated, .. } => {
            if *negated {
                0.85
            } else {
                0.15
            }
        }
        Expr::InList { list, negated, .. } => {
            let sel = (list.len() as f64 * 0.05).min(0.8);
            if *negated {
                (1.0 - sel).max(0.05)
            } else {
                sel.max(0.01)
            }
        }
        Expr::IsNull { negated, .. } => {
            if *negated {
                0.95
            } else {
                0.05
            }
        }
        Expr::IsDistinctFrom { negated, .. } => {
            if *negated {
                0.1
            } else {
                0.9
            }
        }
        Expr::Like { negated, .. } => {
            if *negated {
                0.85
            } else {
                0.15
            }
        }
        Expr::Unary {
            op: UnaryOp::Not,
            expr,
        } => (1.0 - estimate_expr_selectivity(expr, stats)).clamp(0.001, 0.999),
        _ => 0.5,
    }
}

// ============================================================================
// Cost Estimate & Physical Plan Algebra
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CostEstimate {
    pub cpu_cost: f64,
    pub io_cost: f64,
    pub estimated_rows: f64,
    pub total_cost: f64,
}

impl CostEstimate {
    pub fn new(cpu_cost: f64, io_cost: f64, estimated_rows: f64) -> Self {
        Self {
            cpu_cost,
            io_cost,
            estimated_rows,
            total_cost: cpu_cost + io_cost,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum PhysicalPlan {
    TableScan {
        schema: String,
        table: String,
        alias: Option<String>,
        projection: Option<Vec<String>>,
        filter: Option<Expr>,
    },
    IndexSeek {
        schema: String,
        table: String,
        index_name: String,
        key_values: Vec<(String, Expr)>,
        residual_filter: Option<Expr>,
        projection: Option<Vec<String>>,
    },
    IndexScan {
        schema: String,
        table: String,
        index_name: String,
        range_min: Option<Expr>,
        range_max: Option<Expr>,
        residual_filter: Option<Expr>,
        projection: Option<Vec<String>>,
    },
    SystemViewScan {
        schema: String,
        view: String,
    },
    NestedLoopJoin {
        left: Box<PhysicalPlan>,
        right: Box<PhysicalPlan>,
        join_type: JoinType,
        on: Option<Expr>,
    },
    HashJoin {
        left: Box<PhysicalPlan>,
        right: Box<PhysicalPlan>,
        join_type: JoinType,
        build_keys: Vec<Expr>,
        probe_keys: Vec<Expr>,
        residual_on: Option<Expr>,
    },
    MergeJoin {
        left: Box<PhysicalPlan>,
        right: Box<PhysicalPlan>,
        join_type: JoinType,
        left_keys: Vec<Expr>,
        right_keys: Vec<Expr>,
        residual_on: Option<Expr>,
    },
    Filter {
        input: Box<PhysicalPlan>,
        predicate: Expr,
    },
    ComputeScalar {
        input: Box<PhysicalPlan>,
        items: Vec<SelectItem>,
    },
    HashAggregate {
        input: Box<PhysicalPlan>,
        group_by: Vec<Expr>,
        aggr_exprs: Vec<Expr>,
        having: Option<Expr>,
    },
    StreamAggregate {
        input: Box<PhysicalPlan>,
        group_by: Vec<Expr>,
        aggr_exprs: Vec<Expr>,
        having: Option<Expr>,
    },
    WindowOp {
        input: Box<PhysicalPlan>,
        window_exprs: Vec<Expr>,
    },
    Sort {
        input: Box<PhysicalPlan>,
        order_by: Vec<OrderByExpr>,
    },
    Top {
        input: Box<PhysicalPlan>,
        offset: Option<Expr>,
        fetch: Option<Expr>,
        with_ties: bool,
    },
    Distinct {
        input: Box<PhysicalPlan>,
    },
    SetOp {
        left: Box<PhysicalPlan>,
        right: Box<PhysicalPlan>,
        op: SetOperator,
        all: bool,
    },
    Spool {
        name: String,
        input: Box<PhysicalPlan>,
        consumer: Box<PhysicalPlan>,
    },
    Values(Vec<Vec<Expr>>),
    EmptyRow,
}

// ============================================================================
// Cost-Based Physical Planner
// ============================================================================

pub struct PhysicalPlanner;

impl PhysicalPlanner {
    /// Converts a [`LogicalPlan`] into a cost-optimal [`PhysicalPlan`] with its [`CostEstimate`].
    pub fn plan(
        logical: &LogicalPlan,
        catalog: &CatalogManager,
        stats: &StatsRegistry,
    ) -> (PhysicalPlan, CostEstimate) {
        match logical {
            LogicalPlan::TableScan {
                schema,
                table,
                alias,
                projection,
                filter,
            } => Self::plan_scan(schema, table, alias, projection, filter, catalog, stats),

            LogicalPlan::SystemViewScan { schema, view } => (
                PhysicalPlan::SystemViewScan {
                    schema: schema.clone(),
                    view: view.clone(),
                },
                CostEstimate::new(0.5, 0.2, 50.0),
            ),

            LogicalPlan::Values(rows) => {
                let n = rows.len().max(1) as f64;
                (
                    PhysicalPlan::Values(rows.clone()),
                    CostEstimate::new(n * 0.001, 0.0, n),
                )
            }

            LogicalPlan::EmptyRow => (PhysicalPlan::EmptyRow, CostEstimate::new(0.001, 0.0, 1.0)),

            LogicalPlan::Filter { input, predicate } => {
                let (child_plan, child_cost) = Self::plan(input, catalog, stats);
                let sel = estimate_expr_selectivity(predicate, None);
                let out_rows = (child_cost.estimated_rows * sel).max(1.0);
                let cpu = child_cost.cpu_cost + child_cost.estimated_rows * 0.005;
                let cost = CostEstimate::new(cpu, child_cost.io_cost, out_rows);
                (
                    PhysicalPlan::Filter {
                        input: Box::new(child_plan),
                        predicate: predicate.clone(),
                    },
                    cost,
                )
            }

            LogicalPlan::Project { input, items } => {
                let (child_plan, child_cost) = Self::plan(input, catalog, stats);
                let cpu = child_cost.cpu_cost + child_cost.estimated_rows * 0.002;
                let cost = CostEstimate::new(cpu, child_cost.io_cost, child_cost.estimated_rows);
                (
                    PhysicalPlan::ComputeScalar {
                        input: Box::new(child_plan),
                        items: items.clone(),
                    },
                    cost,
                )
            }

            LogicalPlan::Join {
                left,
                right,
                join_type,
                on,
            } => Self::plan_join(left, right, *join_type, on.as_ref(), catalog, stats),

            LogicalPlan::Aggregate {
                input,
                group_by,
                aggr_exprs,
                having,
            } => {
                let (child_plan, child_cost) = Self::plan(input, catalog, stats);
                let use_stream =
                    group_by.is_empty() || is_physically_sorted_on(&child_plan, group_by);
                let out_rows = if group_by.is_empty() {
                    1.0
                } else {
                    (child_cost.estimated_rows * 0.25).max(1.0)
                };
                if use_stream {
                    let cpu = child_cost.cpu_cost + child_cost.estimated_rows * 0.008;
                    let cost = CostEstimate::new(cpu, child_cost.io_cost, out_rows);
                    (
                        PhysicalPlan::StreamAggregate {
                            input: Box::new(child_plan),
                            group_by: group_by.clone(),
                            aggr_exprs: aggr_exprs.clone(),
                            having: having.clone(),
                        },
                        cost,
                    )
                } else {
                    let cpu = child_cost.cpu_cost + 1.0 + child_cost.estimated_rows * 0.02;
                    let cost = CostEstimate::new(cpu, child_cost.io_cost, out_rows);
                    (
                        PhysicalPlan::HashAggregate {
                            input: Box::new(child_plan),
                            group_by: group_by.clone(),
                            aggr_exprs: aggr_exprs.clone(),
                            having: having.clone(),
                        },
                        cost,
                    )
                }
            }

            LogicalPlan::Window {
                input,
                window_exprs,
            } => {
                let (child_plan, child_cost) = Self::plan(input, catalog, stats);
                let rows = child_cost.estimated_rows.max(1.0);
                let cpu = child_cost.cpu_cost + rows * rows.log2().max(1.0) * 0.005;
                let cost = CostEstimate::new(cpu, child_cost.io_cost, rows);
                (
                    PhysicalPlan::WindowOp {
                        input: Box::new(child_plan),
                        window_exprs: window_exprs.clone(),
                    },
                    cost,
                )
            }

            LogicalPlan::Sort { input, order_by } => {
                let (child_plan, child_cost) = Self::plan(input, catalog, stats);
                let rows = child_cost.estimated_rows.max(1.0);
                let cpu = child_cost.cpu_cost + rows * rows.log2().max(1.0) * 0.01;
                let spill_io = if rows > 100_000.0 { rows * 0.001 } else { 0.0 };
                let cost = CostEstimate::new(cpu, child_cost.io_cost + spill_io, rows);
                (
                    PhysicalPlan::Sort {
                        input: Box::new(child_plan),
                        order_by: order_by.clone(),
                    },
                    cost,
                )
            }

            LogicalPlan::Limit {
                input,
                offset,
                fetch,
                with_ties,
            } => {
                let (child_plan, child_cost) = Self::plan(input, catalog, stats);
                let out_rows = match fetch {
                    Some(Expr::Literal(Literal::Int(n))) => {
                        child_cost.estimated_rows.min((*n).max(0) as f64)
                    }
                    _ => child_cost.estimated_rows,
                };
                let cpu = child_cost.cpu_cost + out_rows * 0.001;
                let cost = CostEstimate::new(cpu, child_cost.io_cost, out_rows);
                (
                    PhysicalPlan::Top {
                        input: Box::new(child_plan),
                        offset: offset.clone(),
                        fetch: fetch.clone(),
                        with_ties: *with_ties,
                    },
                    cost,
                )
            }

            LogicalPlan::Distinct { input } => {
                let (child_plan, child_cost) = Self::plan(input, catalog, stats);
                let out_rows = (child_cost.estimated_rows * 0.7).max(1.0);
                let cpu = child_cost.cpu_cost + child_cost.estimated_rows * 0.015;
                let cost = CostEstimate::new(cpu, child_cost.io_cost, out_rows);
                (
                    PhysicalPlan::Distinct {
                        input: Box::new(child_plan),
                        },
                    cost,
                )
            }

            LogicalPlan::SetOp {
                left,
                right,
                op,
                all,
            } => {
                let (lp, lc) = Self::plan(left, catalog, stats);
                let (rp, rc) = Self::plan(right, catalog, stats);
                let out_rows = match op {
                    SetOperator::UnionAll => lc.estimated_rows + rc.estimated_rows,
                    SetOperator::Union => (lc.estimated_rows + rc.estimated_rows) * 0.85,
                    SetOperator::Intersect => lc.estimated_rows.min(rc.estimated_rows) * 0.5,
                    SetOperator::Except => (lc.estimated_rows * 0.7).max(1.0),
                };
                let extra_cpu = if *all {
                    (lc.estimated_rows + rc.estimated_rows) * 0.001
                } else {
                    (lc.estimated_rows + rc.estimated_rows) * 0.015
                };
                let cost = CostEstimate::new(
                    lc.cpu_cost + rc.cpu_cost + extra_cpu,
                    lc.io_cost + rc.io_cost,
                    out_rows,
                );
                (
                    PhysicalPlan::SetOp {
                        left: Box::new(lp),
                        right: Box::new(rp),
                        op: *op,
                        all: *all,
                    },
                    cost,
                )
            }

            LogicalPlan::Cte { name, plan, body } => {
                let (cte_p, cte_c) = Self::plan(plan, catalog, stats);
                let (body_p, body_c) = Self::plan(body, catalog, stats);
                let cost = CostEstimate::new(
                    cte_c.cpu_cost + body_c.cpu_cost,
                    cte_c.io_cost + body_c.io_cost,
                    body_c.estimated_rows,
                );
                (
                    PhysicalPlan::Spool {
                        name: name.clone(),
                        input: Box::new(cte_p),
                        consumer: Box::new(body_p),
                    },
                    cost,
                )
            }
        }
    }

    fn plan_scan(
        schema: &str,
        table: &str,
        alias: &Option<String>,
        projection: &Option<Vec<String>>,
        filter: &Option<Expr>,
        catalog: &CatalogManager,
        stats: &StatsRegistry,
    ) -> (PhysicalPlan, CostEstimate) {
        let tbl_stats = stats.get_or_default(schema, table);
        let row_count = tbl_stats.row_count.max(1) as f64;
        let page_count = tbl_stats.page_count.max(1) as f64;

        let filter_sel = filter
            .as_ref()
            .map(|f| estimate_expr_selectivity(f, Some(&tbl_stats)))
            .unwrap_or(1.0);
        let scan_out_rows = (row_count * filter_sel).max(1.0);
        let table_scan_cost = CostEstimate::new(row_count * 0.01, page_count, scan_out_rows);

        let mut best_plan = PhysicalPlan::TableScan {
            schema: schema.to_string(),
            table: table.to_string(),
            alias: alias.clone(),
            projection: projection.clone(),
            filter: filter.clone(),
        };
        let mut best_cost = table_scan_cost;

        let Some(filter_expr) = filter else {
            return (best_plan, best_cost);
        };
        let Some(table_meta) = catalog.get_table(schema, table) else {
            return (best_plan, best_cost);
        };

        let conjuncts = split_conjuncts(filter_expr.clone());

        for idx in &table_meta.indexes {
            if idx.is_disabled || idx.columns.is_empty() {
                continue;
            }

            // 1. Check IndexSeek (equality prefix on leading index columns).
            if let Some((cand_plan, cand_cost)) = Self::try_index_seek(
                schema,
                table,
                idx,
                &conjuncts,
                projection,
                &tbl_stats,
            ) {
                if cand_cost.total_cost < best_cost.total_cost {
                    best_plan = cand_plan;
                    best_cost = cand_cost;
                }
            }

            // 2. Check IndexScan (range predicate on leading index column).
            if let Some((cand_plan, cand_cost)) = Self::try_index_scan(
                schema,
                table,
                idx,
                &conjuncts,
                projection,
                &tbl_stats,
            ) {
                if cand_cost.total_cost < best_cost.total_cost {
                    best_plan = cand_plan;
                    best_cost = cand_cost;
                }
            }
        }

        (best_plan, best_cost)
    }

    fn try_index_seek(
        schema: &str,
        table: &str,
        idx: &IndexCatalogMeta,
        conjuncts: &[Expr],
        projection: &Option<Vec<String>>,
        tbl_stats: &TableStats,
    ) -> Option<(PhysicalPlan, CostEstimate)> {
        let mut key_values: Vec<(String, Expr)> = Vec::new();
        let mut consumed: HashSet<usize> = HashSet::new();

        for idx_col in &idx.columns {
            let mut found = None;
            for (c_idx, pred) in conjuncts.iter().enumerate() {
                if consumed.contains(&c_idx) {
                    continue;
                }
                if let Expr::Binary {
                    left,
                    op: BinOp::Eq,
                    right,
                } = pred
                {
                    if let Some((col_name, val_expr)) =
                        extract_col_const_cmp(left, BinOp::Eq, right)
                    {
                        if col_name.eq_ignore_ascii_case(&idx_col.name) {
                            found = Some((c_idx, idx_col.name.clone(), val_expr));
                            break;
                        }
                    }
                }
            }
            if let Some((c_idx, col_name, val_expr)) = found {
                consumed.insert(c_idx);
                key_values.push((col_name, val_expr));
            } else {
                // Must match contiguous prefix of index key columns.
                break;
            }
        }

        if key_values.is_empty() {
            return None;
        }

        let residuals: Vec<Expr> = conjuncts
            .iter()
            .enumerate()
            .filter(|(i, _)| !consumed.contains(i))
            .map(|(_, e)| e.clone())
            .collect();
        let residual_filter = combine_conjuncts(residuals);

        let row_count = tbl_stats.row_count.max(1) as f64;
        let page_count = tbl_stats.page_count.max(1) as f64;
        let full_unique_match =
            (idx.is_unique || idx.is_primary_key) && key_values.len() == idx.columns.len();

        let seek_rows = if full_unique_match {
            1.0
        } else if let Some(ndv) = tbl_stats.distinct_count(&key_values[0].0) {
            (row_count / ndv.max(1) as f64).max(1.0)
        } else {
            (row_count * 0.05_f64.powi(key_values.len() as i32)).max(1.0)
        };

        let residual_sel = residual_filter
            .as_ref()
            .map(|r| estimate_expr_selectivity(r, Some(tbl_stats)))
            .unwrap_or(1.0);
        let out_rows = (seek_rows * residual_sel).max(1.0);

        let btree_height = ((row_count.max(2.0)).log2() / 8.0).ceil().clamp(1.0, 5.0);
        let lookup_io = if idx.is_clustered {
            0.0
        } else {
            (seek_rows * 0.1).min(page_count * 0.5)
        };
        let io_cost = btree_height + lookup_io;
        let cpu_cost = btree_height * 0.01 + seek_rows * 0.005;

        Some((
            PhysicalPlan::IndexSeek {
                schema: schema.to_string(),
                table: table.to_string(),
                index_name: idx.name.clone(),
                key_values,
                residual_filter,
                projection: projection.clone(),
            },
            CostEstimate::new(cpu_cost, io_cost, out_rows),
        ))
    }

    fn try_index_scan(
        schema: &str,
        table: &str,
        idx: &IndexCatalogMeta,
        conjuncts: &[Expr],
        projection: &Option<Vec<String>>,
        tbl_stats: &TableStats,
    ) -> Option<(PhysicalPlan, CostEstimate)> {
        let lead_col = &idx.columns[0].name;
        let mut range_min: Option<Expr> = None;
        let mut range_max: Option<Expr> = None;
        let mut consumed: HashSet<usize> = HashSet::new();

        for (c_idx, pred) in conjuncts.iter().enumerate() {
            match pred {
                Expr::Between {
                    expr,
                    low,
                    high,
                    negated: false,
                } => {
                    if let Some(col_name) = extract_column_name(expr) {
                        if col_name.eq_ignore_ascii_case(lead_col)
                            && is_constant_expr(low)
                            && is_constant_expr(high)
                        {
                            range_min = Some((**low).clone());
                            range_max = Some((**high).clone());
                            consumed.insert(c_idx);
                        }
                    }
                }
                Expr::Binary { left, op, right }
                    if matches!(op, BinOp::Gt | BinOp::Ge | BinOp::Lt | BinOp::Le) =>
                {
                    if let Some((col_name, norm_op, val_expr)) =
                        extract_col_const_range(left, *op, right)
                    {
                        if col_name.eq_ignore_ascii_case(lead_col) {
                            match norm_op {
                                BinOp::Gt | BinOp::Ge => {
                                    range_min = Some(val_expr);
                                    consumed.insert(c_idx);
                                }
                                BinOp::Lt | BinOp::Le => {
                                    range_max = Some(val_expr);
                                    consumed.insert(c_idx);
                                }
                                _ => {}
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        if range_min.is_none() && range_max.is_none() {
            return None;
        }

        let residuals: Vec<Expr> = conjuncts
            .iter()
            .enumerate()
            .filter(|(i, _)| !consumed.contains(i))
            .map(|(_, e)| e.clone())
            .collect();
        let residual_filter = combine_conjuncts(residuals);

        let row_count = tbl_stats.row_count.max(1) as f64;
        let page_count = tbl_stats.page_count.max(1) as f64;
        let range_sel = if range_min.is_some() && range_max.is_some() {
            0.15
        } else {
            0.30
        };
        let scan_rows = (row_count * range_sel).max(1.0);
        let residual_sel = residual_filter
            .as_ref()
            .map(|r| estimate_expr_selectivity(r, Some(tbl_stats)))
            .unwrap_or(1.0);
        let out_rows = (scan_rows * residual_sel).max(1.0);

        let btree_height = ((row_count.max(2.0)).log2() / 8.0).ceil().clamp(1.0, 5.0);
        let io_cost = btree_height + page_count * range_sel * 0.5;
        let cpu_cost = scan_rows * 0.008;

        Some((
            PhysicalPlan::IndexScan {
                schema: schema.to_string(),
                table: table.to_string(),
                index_name: idx.name.clone(),
                range_min,
                range_max,
                residual_filter,
                projection: projection.clone(),
            },
            CostEstimate::new(cpu_cost, io_cost, out_rows),
        ))
    }

    fn plan_join(
        left: &LogicalPlan,
        right: &LogicalPlan,
        join_type: JoinType,
        on: Option<&Expr>,
        catalog: &CatalogManager,
        stats: &StatsRegistry,
    ) -> (PhysicalPlan, CostEstimate) {
        let (left_plan, left_cost) = Self::plan(left, catalog, stats);
        let (right_plan, right_cost) = Self::plan(right, catalog, stats);

        let left_tables = collect_plan_table_names(left);
        let right_tables = collect_plan_table_names(right);

        let (build_keys, probe_keys, residual_on) =
            extract_equi_join_keys(on, &left_tables, &right_tables);

        let lr = left_cost.estimated_rows.max(1.0);
        let rr = right_cost.estimated_rows.max(1.0);

        let out_rows = match join_type {
            JoinType::Cross => lr * rr,
            JoinType::Left => lr.max((lr * rr / lr.max(rr)).max(1.0)),
            JoinType::Right => rr.max((lr * rr / lr.max(rr)).max(1.0)),
            JoinType::Full => (lr + rr).max((lr * rr / lr.max(rr)).max(1.0)),
            _ if !build_keys.is_empty() => (lr * rr / lr.max(rr)).max(1.0),
            _ => (lr * rr * 0.25).max(1.0),
        };

        // Candidate 1: NestedLoopJoin (always valid).
        let nl_cpu = left_cost.cpu_cost + right_cost.cpu_cost + lr * rr * 0.005;
        let nl_io = left_cost.io_cost + right_cost.io_cost + lr * (right_cost.io_cost.max(0.5) * 0.05);
        let nl_cost = CostEstimate::new(nl_cpu, nl_io, out_rows);

        let mut best_plan = PhysicalPlan::NestedLoopJoin {
            left: Box::new(left_plan.clone()),
            right: Box::new(right_plan.clone()),
            join_type,
            on: on.cloned(),
        };
        let mut best_cost = nl_cost;

        let supports_equi_algo = !build_keys.is_empty()
            && matches!(
                join_type,
                JoinType::Inner | JoinType::Left | JoinType::Right | JoinType::Full
            );

        if supports_equi_algo {
            // Candidate 2: HashJoin (linear build + probe, fixed hash table build overhead).
            let hj_cpu =
                left_cost.cpu_cost + right_cost.cpu_cost + 2.0 + (lr + rr) * 0.025;
            let spill_io = if lr > 100_000.0 { lr * 0.001 } else { 0.0 };
            let hj_io = left_cost.io_cost + right_cost.io_cost + spill_io;
            let hj_cost = CostEstimate::new(hj_cpu, hj_io, out_rows);

            if hj_cost.total_cost < best_cost.total_cost {
                best_plan = PhysicalPlan::HashJoin {
                    left: Box::new(left_plan.clone()),
                    right: Box::new(right_plan.clone()),
                    join_type,
                    build_keys: build_keys.clone(),
                    probe_keys: probe_keys.clone(),
                    residual_on: residual_on.clone(),
                };
                best_cost = hj_cost;
            }

            // Candidate 3: MergeJoin (when both inputs are already sorted on join keys).
            if is_physically_sorted_on(&left_plan, &build_keys)
                && is_physically_sorted_on(&right_plan, &probe_keys)
            {
                let mj_cpu = left_cost.cpu_cost + right_cost.cpu_cost + (lr + rr) * 0.012;
                let mj_io = left_cost.io_cost + right_cost.io_cost;
                let mj_cost = CostEstimate::new(mj_cpu, mj_io, out_rows);
                if mj_cost.total_cost < best_cost.total_cost {
                    best_plan = PhysicalPlan::MergeJoin {
                        left: Box::new(left_plan),
                        right: Box::new(right_plan),
                        join_type,
                        left_keys: build_keys,
                        right_keys: probe_keys,
                        residual_on,
                    };
                    best_cost = mj_cost;
                }
            }
        }

        (best_plan, best_cost)
    }
}

fn is_physically_sorted_on(plan: &PhysicalPlan, keys: &[Expr]) -> bool {
    if keys.is_empty() {
        return true;
    }
    match plan {
        PhysicalPlan::Sort { order_by, .. } => {
            if order_by.len() < keys.len() {
                return false;
            }
            keys.iter()
                .zip(order_by.iter())
                .all(|(k, ob)| expr_matches_col_key(k, &ob.expr))
        }
        PhysicalPlan::ComputeScalar { input, .. }
        | PhysicalPlan::Filter { input, .. }
        | PhysicalPlan::Top { input, .. } => is_physically_sorted_on(input, keys),
        _ => false,
    }
}

fn expr_matches_col_key(a: &Expr, b: &Expr) -> bool {
    if a == b {
        return true;
    }
    match (extract_column_name(a), extract_column_name(b)) {
        (Some(ca), Some(cb)) => ca.eq_ignore_ascii_case(&cb),
        _ => false,
    }
}

fn extract_column_name(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Identifier(name) => Some(name.clone()),
        Expr::CompoundIdentifier(parts) => parts.last().cloned(),
        _ => None,
    }
}

fn extract_table_qualifier(expr: &Expr) -> Option<String> {
    match expr {
        Expr::CompoundIdentifier(parts) if parts.len() >= 2 => {
            Some(parts[parts.len() - 2].to_ascii_lowercase())
        }
        _ => None,
    }
}

fn is_constant_expr(expr: &Expr) -> bool {
    match expr {
        Expr::Literal(_) | Expr::Variable(_) => true,
        Expr::Unary { expr, .. } | Expr::Cast { expr, .. } | Expr::Collate { expr, .. } => {
            is_constant_expr(expr)
        }
        Expr::Binary { left, right, .. } => is_constant_expr(left) && is_constant_expr(right),
        _ => false,
    }
}

fn extract_col_const_cmp(left: &Expr, op: BinOp, right: &Expr) -> Option<(String, Expr)> {
    if op != BinOp::Eq {
        return None;
    }
    if let Some(col) = extract_column_name(left) {
        if is_constant_expr(right) {
            return Some((col, right.clone()));
        }
    }
    if let Some(col) = extract_column_name(right) {
        if is_constant_expr(left) {
            return Some((col, left.clone()));
        }
    }
    None
}

fn extract_col_const_range(left: &Expr, op: BinOp, right: &Expr) -> Option<(String, BinOp, Expr)> {
    if let Some(col) = extract_column_name(left) {
        if is_constant_expr(right) {
            return Some((col, op, right.clone()));
        }
    }
    if let Some(col) = extract_column_name(right) {
        if is_constant_expr(left) {
            let flipped = match op {
                BinOp::Lt => BinOp::Gt,
                BinOp::Le => BinOp::Ge,
                BinOp::Gt => BinOp::Lt,
                BinOp::Ge => BinOp::Le,
                other => other,
            };
            return Some((col, flipped, left.clone()));
        }
    }
    None
}

fn extract_equi_join_keys(
    on: Option<&Expr>,
    left_tables: &HashSet<String>,
    right_tables: &HashSet<String>,
) -> (Vec<Expr>, Vec<Expr>, Option<Expr>) {
    let Some(on_expr) = on else {
        return (Vec::new(), Vec::new(), None);
    };
    let mut build_keys = Vec::new();
    let mut probe_keys = Vec::new();
    let mut residuals = Vec::new();

    for pred in split_conjuncts(on_expr.clone()) {
        if let Expr::Binary {
            left,
            op: BinOp::Eq,
            right,
        } = &pred
        {
            if extract_column_name(left).is_some() && extract_column_name(right).is_some() {
                let lq = extract_table_qualifier(left);
                let rq = extract_table_qualifier(right);
                match (&lq, &rq) {
                    (Some(l), Some(r)) if left_tables.contains(l) && right_tables.contains(r) => {
                        build_keys.push((**left).clone());
                        probe_keys.push((**right).clone());
                        continue;
                    }
                    (Some(l), Some(r)) if right_tables.contains(l) && left_tables.contains(r) => {
                        build_keys.push((**right).clone());
                        probe_keys.push((**left).clone());
                        continue;
                    }
                    (None, None) => {
                        build_keys.push((**left).clone());
                        probe_keys.push((**right).clone());
                        continue;
                    }
                    _ => {}
                }
            }
        }
        residuals.push(pred);
    }

    (build_keys, probe_keys, combine_conjuncts(residuals))
}

// ============================================================================
// EXPLAIN Formatter (`SHOWPLAN_TEXT` style)
// ============================================================================

/// Renders a human-readable, tree-indented execution plan description.
pub fn explain_text(plan: &PhysicalPlan) -> String {
    let mut out = String::new();
    fmt_plan(plan, "", true, true, &mut out);
    out
}

/// Renders an execution plan together with a header containing cost & row estimates.
pub fn explain_text_with_cost(plan: &PhysicalPlan, cost: &CostEstimate) -> String {
    format!(
        "Estimated Cost: total={:.4} (cpu={:.4}, io={:.4}), estimated_rows={:.1}\n{}",
        cost.total_cost,
        cost.cpu_cost,
        cost.io_cost,
        cost.estimated_rows,
        explain_text(plan)
    )
}

fn fmt_plan(
    plan: &PhysicalPlan,
    prefix: &str,
    is_root: bool,
    is_last: bool,
    out: &mut String,
) {
    if !is_root {
        out.push_str(prefix);
        out.push_str("|-- ");
    }
    let child_prefix = if is_root {
        "  ".to_string()
    } else if is_last {
        format!("{}    ", prefix)
    } else {
        format!("{}|   ", prefix)
    };

    match plan {
        PhysicalPlan::TableScan {
            schema,
            table,
            alias,
            projection,
            filter,
        } => {
            out.push_str(&format!("TableScan({}.{}", schema, table));
            if let Some(a) = alias {
                out.push_str(&format!(" AS {}", a));
            }
            if let Some(cols) = projection {
                out.push_str(&format!(", cols=[{}]", cols.join(", ")));
            }
            if let Some(f) = filter {
                out.push_str(&format!(", filter=[{}]", fmt_expr(f)));
            }
            out.push_str(")\n");
        }
        PhysicalPlan::IndexSeek {
            schema,
            table,
            index_name,
            key_values,
            residual_filter,
            projection,
        } => {
            let keys: Vec<String> = key_values
                .iter()
                .map(|(k, v)| format!("{} = {}", k, fmt_expr(v)))
                .collect();
            out.push_str(&format!(
                "IndexSeek({}.{}, index={}, keys=[{}]",
                schema,
                table,
                index_name,
                keys.join(", ")
            ));
            if let Some(cols) = projection {
                out.push_str(&format!(", cols=[{}]", cols.join(", ")));
            }
            if let Some(res) = residual_filter {
                out.push_str(&format!(", residual=[{}]", fmt_expr(res)));
            }
            out.push_str(")\n");
        }
        PhysicalPlan::IndexScan {
            schema,
            table,
            index_name,
            range_min,
            range_max,
            residual_filter,
            projection,
        } => {
            out.push_str(&format!(
                "IndexScan({}.{}, index={}",
                schema, table, index_name
            ));
            if let Some(lo) = range_min {
                out.push_str(&format!(", min={}", fmt_expr(lo)));
            }
            if let Some(hi) = range_max {
                out.push_str(&format!(", max={}", fmt_expr(hi)));
            }
            if let Some(cols) = projection {
                out.push_str(&format!(", cols=[{}]", cols.join(", ")));
            }
            if let Some(res) = residual_filter {
                out.push_str(&format!(", residual=[{}]", fmt_expr(res)));
            }
            out.push_str(")\n");
        }
        PhysicalPlan::SystemViewScan { schema, view } => {
            out.push_str(&format!("SystemViewScan({}.{})\n", schema, view));
        }
        PhysicalPlan::NestedLoopJoin {
            left,
            right,
            join_type,
            on,
        } => {
            out.push_str(&format!("NestedLoopJoin({:?}", join_type));
            if let Some(pred) = on {
                out.push_str(&format!(", on=[{}]", fmt_expr(pred)));
            }
            out.push_str(")\n");
            fmt_plan(left, &child_prefix, false, false, out);
            fmt_plan(right, &child_prefix, false, true, out);
        }
        PhysicalPlan::HashJoin {
            left,
            right,
            join_type,
            build_keys,
            probe_keys,
            residual_on,
        } => {
            let bk: Vec<String> = build_keys.iter().map(fmt_expr).collect();
            let pk: Vec<String> = probe_keys.iter().map(fmt_expr).collect();
            out.push_str(&format!(
                "HashJoin({:?}, build=[{}], probe=[{}]",
                join_type,
                bk.join(", "),
                pk.join(", ")
            ));
            if let Some(res) = residual_on {
                out.push_str(&format!(", residual=[{}]", fmt_expr(res)));
            }
            out.push_str(")\n");
            fmt_plan(left, &child_prefix, false, false, out);
            fmt_plan(right, &child_prefix, false, true, out);
        }
        PhysicalPlan::MergeJoin {
            left,
            right,
            join_type,
            left_keys,
            right_keys,
            residual_on,
        } => {
            let lk: Vec<String> = left_keys.iter().map(fmt_expr).collect();
            let rk: Vec<String> = right_keys.iter().map(fmt_expr).collect();
            out.push_str(&format!(
                "MergeJoin({:?}, left=[{}], right=[{}]",
                join_type,
                lk.join(", "),
                rk.join(", ")
            ));
            if let Some(res) = residual_on {
                out.push_str(&format!(", residual=[{}]", fmt_expr(res)));
            }
            out.push_str(")\n");
            fmt_plan(left, &child_prefix, false, false, out);
            fmt_plan(right, &child_prefix, false, true, out);
        }
        PhysicalPlan::Filter { input, predicate } => {
            out.push_str(&format!("Filter([{}])\n", fmt_expr(predicate)));
            fmt_plan(input, &child_prefix, false, true, out);
        }
        PhysicalPlan::ComputeScalar { input, items } => {
            let formatted: Vec<String> = items
                .iter()
                .map(|it| match it {
                    SelectItem::Wildcard => "*".to_string(),
                    SelectItem::QualifiedWildcard(q) => format!("{}.*", q.join(".")),
                    SelectItem::Expr { expr, alias } => match alias {
                        Some(a) => format!("{} AS {}", fmt_expr(expr), a),
                        None => fmt_expr(expr),
                    },
                    SelectItem::VarAssign { variable, expr, .. } => {
                        format!("{} = {}", variable, fmt_expr(expr))
                    }
                })
                .collect();
            out.push_str(&format!("ComputeScalar(items=[{}])\n", formatted.join(", ")));
            fmt_plan(input, &child_prefix, false, true, out);
        }
        PhysicalPlan::HashAggregate {
            input,
            group_by,
            aggr_exprs,
            having,
        } => {
            let gb: Vec<String> = group_by.iter().map(fmt_expr).collect();
            let ag: Vec<String> = aggr_exprs.iter().map(fmt_expr).collect();
            out.push_str(&format!(
                "HashAggregate(group=[{}], aggr=[{}]",
                gb.join(", "),
                ag.join(", ")
            ));
            if let Some(h) = having {
                out.push_str(&format!(", having=[{}]", fmt_expr(h)));
            }
            out.push_str(")\n");
            fmt_plan(input, &child_prefix, false, true, out);
        }
        PhysicalPlan::StreamAggregate {
            input,
            group_by,
            aggr_exprs,
            having,
        } => {
            let gb: Vec<String> = group_by.iter().map(fmt_expr).collect();
            let ag: Vec<String> = aggr_exprs.iter().map(fmt_expr).collect();
            out.push_str(&format!(
                "StreamAggregate(group=[{}], aggr=[{}]",
                gb.join(", "),
                ag.join(", ")
            ));
            if let Some(h) = having {
                out.push_str(&format!(", having=[{}]", fmt_expr(h)));
            }
            out.push_str(")\n");
            fmt_plan(input, &child_prefix, false, true, out);
        }
        PhysicalPlan::WindowOp {
            input,
            window_exprs,
        } => {
            let ws: Vec<String> = window_exprs.iter().map(fmt_expr).collect();
            out.push_str(&format!("WindowOp([{}])\n", ws.join(", ")));
            fmt_plan(input, &child_prefix, false, true, out);
        }
        PhysicalPlan::Sort { input, order_by } => {
            let obs: Vec<String> = order_by
                .iter()
                .map(|ob| {
                    let dir = if ob.asc == Some(false) { "DESC" } else { "ASC" };
                    format!("{} {}", fmt_expr(&ob.expr), dir)
                })
                .collect();
            out.push_str(&format!("Sort([{}])\n", obs.join(", ")));
            fmt_plan(input, &child_prefix, false, true, out);
        }
        PhysicalPlan::Top {
            input,
            offset,
            fetch,
            with_ties,
        } => {
            out.push_str("Top(");
            let mut parts = Vec::new();
            if let Some(o) = offset {
                parts.push(format!("offset={}", fmt_expr(o)));
            }
            if let Some(f) = fetch {
                parts.push(format!("fetch={}", fmt_expr(f)));
            }
            if *with_ties {
                parts.push("WITH TIES".to_string());
            }
            out.push_str(&parts.join(", "));
            out.push_str(")\n");
            fmt_plan(input, &child_prefix, false, true, out);
        }
        PhysicalPlan::Distinct { input } => {
            out.push_str("Distinct()\n");
            fmt_plan(input, &child_prefix, false, true, out);
        }
        PhysicalPlan::SetOp {
            left,
            right,
            op,
            all,
        } => {
            out.push_str(&format!("SetOp({:?}, all={})\n", op, all));
            fmt_plan(left, &child_prefix, false, false, out);
            fmt_plan(right, &child_prefix, false, true, out);
        }
        PhysicalPlan::Spool {
            name,
            input,
            consumer,
        } => {
            out.push_str(&format!("Spool(cte={})\n", name));
            fmt_plan(input, &child_prefix, false, false, out);
            fmt_plan(consumer, &child_prefix, false, true, out);
        }
        PhysicalPlan::Values(rows) => {
            out.push_str(&format!("Values(rows={})\n", rows.len()));
        }
        PhysicalPlan::EmptyRow => {
            out.push_str("EmptyRow()\n");
        }
    }
}

fn fmt_expr(expr: &Expr) -> String {
    match expr {
        Expr::Literal(lit) => match lit {
            Literal::Null => "NULL".to_string(),
            Literal::Int(v) => v.to_string(),
            Literal::Float(v) => v.to_string(),
            Literal::Decimal(s) => s.clone(),
            Literal::String(s) => format!("'{}'", s),
            Literal::NString(s) => format!("N'{}'", s),
            Literal::Hex(b) => format!("0x{}", b.iter().map(|x| format!("{:02X}", x)).collect::<String>()),
            Literal::Bool(b) => if *b { "TRUE" } else { "FALSE" }.to_string(),
        },
        Expr::Identifier(s) => s.clone(),
        Expr::CompoundIdentifier(parts) => parts.join("."),
        Expr::Variable(v) => v.clone(),
        Expr::Star => "*".to_string(),
        Expr::QualifiedStar(parts) => format!("{}.*", parts.join(".")),
        Expr::Unary { op, expr } => {
            let sym = match op {
                UnaryOp::Plus => "+",
                UnaryOp::Minus => "-",
                UnaryOp::Not => "NOT ",
                UnaryOp::BitNot => "~",
            };
            format!("{}{}", sym, fmt_expr(expr))
        }
        Expr::Binary { left, op, right } => {
            let sym = match op {
                BinOp::Or => "OR",
                BinOp::And => "AND",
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
            };
            format!("{} {} {}", fmt_expr(left), sym, fmt_expr(right))
        }
        Expr::IsNull { expr, negated } => {
            if *negated {
                format!("{} IS NOT NULL", fmt_expr(expr))
            } else {
                format!("{} IS NULL", fmt_expr(expr))
            }
        }
        Expr::IsDistinctFrom {
            left,
            right,
            negated,
        } => {
            if *negated {
                format!("{} IS NOT DISTINCT FROM {}", fmt_expr(left), fmt_expr(right))
            } else {
                format!("{} IS DISTINCT FROM {}", fmt_expr(left), fmt_expr(right))
            }
        }
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => {
            let kw = if *negated { "NOT BETWEEN" } else { "BETWEEN" };
            format!(
                "{} {} {} AND {}",
                fmt_expr(expr),
                kw,
                fmt_expr(low),
                fmt_expr(high)
            )
        }
        Expr::Function { name, args, .. } => {
            let a: Vec<String> = args
                .iter()
                .map(|arg| match arg {
                    FunctionArg::Star => "*".to_string(),
                    FunctionArg::Expr(e) => fmt_expr(e),
                })
                .collect();
            format!("{}({})", name.full_name(), a.join(", "))
        }
        _ => format!("{:?}", expr),
    }
}

// ============================================================================
// Thread-Safe LRU Plan Cache
// ============================================================================

/// Normalizes SQL text for plan cache lookup (collapses whitespace and lowercases outside literals).
pub fn normalize_sql(sql: &str) -> String {
    let mut out = String::with_capacity(sql.len());
    let mut chars = sql.chars().peekable();
    let mut in_single_quote = false;
    let mut last_was_space = true;

    while let Some(ch) = chars.next() {
        if in_single_quote {
            out.push(ch);
            if ch == '\'' {
                if chars.peek() == Some(&'\'') {
                    if let Some(next) = chars.next() {
                        out.push(next);
                    }
                } else {
                    in_single_quote = false;
                }
            }
            continue;
        }
        if ch == '\'' {
            in_single_quote = true;
            last_was_space = false;
            out.push(ch);
        } else if ch.is_whitespace() {
            if !last_was_space {
                out.push(' ');
                last_was_space = true;
            }
        } else {
            out.push(ch.to_ascii_lowercase());
            last_was_space = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

/// Computes a deterministic 64-bit FNV-1a cache key from `(normalized_sql, db, schema_version)`.
pub fn plan_cache_key(sql: &str, db: &str, schema_version: u64) -> u64 {
    let norm = normalize_sql(sql);
    let db_lower = db.to_ascii_lowercase();
    let mut hash: u64 = 0xcbf29ce484222325;
    let prime: u64 = 0x100000001b3;

    let mut feed = |bytes: &[u8]| {
        for &b in bytes {
            hash ^= b as u64;
            hash = hash.wrapping_mul(prime);
        }
    };

    feed(norm.as_bytes());
    feed(&[0xff]);
    feed(db_lower.as_bytes());
    feed(&[0xff]);
    feed(&schema_version.to_le_bytes());
    hash
}

#[derive(Debug, Clone)]
pub struct CachedPlan {
    pub key: u64,
    pub normalized_sql: String,
    pub database: String,
    pub schema_version: u64,
    pub logical_plan: LogicalPlan,
    pub physical_plan: PhysicalPlan,
    pub cost: CostEstimate,
    pub use_count: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanCacheMetrics {
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
    pub invalidations: u64,
    pub entries: usize,
}

struct PlanCacheInner {
    capacity: usize,
    entries: HashMap<u64, CachedPlan>,
    lru_order: VecDeque<u64>,
    schema_versions: HashMap<String, u64>,
    hits: u64,
    misses: u64,
    evictions: u64,
    invalidations: u64,
}

/// Thread-safe, LRU-bounded execution plan cache keyed by `(normalized SQL hash, db, schema_version)`.
pub struct PlanCache {
    inner: Mutex<PlanCacheInner>,
}

impl PlanCache {
    pub fn new(capacity: usize) -> Self {
        Self {
            inner: Mutex::new(PlanCacheInner {
                capacity: capacity.max(1),
                entries: HashMap::new(),
                lru_order: VecDeque::new(),
                schema_versions: HashMap::new(),
                hits: 0,
                misses: 0,
                evictions: 0,
                invalidations: 0,
            }),
        }
    }

    pub fn schema_version(&self, db: &str) -> u64 {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        *guard
            .schema_versions
            .get(&db.to_ascii_lowercase())
            .unwrap_or(&1)
    }

    /// Looks up a cached plan for `(sql, db)` at the database's current schema version.
    pub fn get(&self, sql: &str, db: &str) -> Option<CachedPlan> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let db_key = db.to_ascii_lowercase();
        let ver = *guard.schema_versions.get(&db_key).unwrap_or(&1);
        let key = plan_cache_key(sql, db, ver);

        if let Some(entry) = guard.entries.get_mut(&key) {
            entry.use_count += 1;
            let cloned = entry.clone();
            guard.hits += 1;
            // Move key to back of LRU queue (most recently used).
            if let Some(pos) = guard.lru_order.iter().position(|k| *k == key) {
                guard.lru_order.remove(pos);
            }
            guard.lru_order.push_back(key);
            Some(cloned)
        } else {
            guard.misses += 1;
            None
        }
    }

    /// Inserts or updates a compiled plan for `(sql, db)`, evicting the LRU entry when at capacity.
    pub fn insert(
        &self,
        sql: &str,
        db: &str,
        logical_plan: LogicalPlan,
        physical_plan: PhysicalPlan,
        cost: CostEstimate,
    ) -> u64 {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let db_key = db.to_ascii_lowercase();
        let ver = *guard.schema_versions.entry(db_key.clone()).or_insert(1);
        let key = plan_cache_key(sql, db, ver);

        if guard.entries.contains_key(&key) {
            if let Some(pos) = guard.lru_order.iter().position(|k| *k == key) {
                guard.lru_order.remove(pos);
            }
        } else if guard.entries.len() >= guard.capacity {
            if let Some(evict_key) = guard.lru_order.pop_front() {
                guard.entries.remove(&evict_key);
                guard.evictions += 1;
            }
        }

        let cached = CachedPlan {
            key,
            normalized_sql: normalize_sql(sql),
            database: db_key,
            schema_version: ver,
            logical_plan,
            physical_plan,
            cost,
            use_count: 1,
        };
        guard.entries.insert(key, cached);
        guard.lru_order.push_back(key);
        key
    }

    /// Invalidates all cached plans for `db` and bumps its schema version (call on DDL!).
    pub fn invalidate_database(&self, db: &str) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let db_key = db.to_ascii_lowercase();
        let ver = guard.schema_versions.entry(db_key.clone()).or_insert(1);
        *ver += 1;

        let keys_to_remove: Vec<u64> = guard
            .entries
            .iter()
            .filter(|(_, v)| v.database == db_key)
            .map(|(k, _)| *k)
            .collect();
        for k in &keys_to_remove {
            guard.entries.remove(k);
        }
        guard.lru_order.retain(|k| !keys_to_remove.contains(k));
        guard.invalidations += 1;
    }

    /// Explicit DDL notification hook — invalidates cached plans for the affected database.
    pub fn on_ddl(&self, db: &str) {
        self.invalidate_database(db);
    }

    /// Clears the entire cache and bumps all known database schema versions.
    pub fn invalidate_all(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        for ver in guard.schema_versions.values_mut() {
            *ver += 1;
        }
        guard.entries.clear();
        guard.lru_order.clear();
        guard.invalidations += 1;
    }

    pub fn metrics(&self) -> PlanCacheMetrics {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        PlanCacheMetrics {
            hits: guard.hits,
            misses: guard.misses,
            evictions: guard.evictions,
            invalidations: guard.invalidations,
            entries: guard.entries.len(),
        }
    }

    pub fn len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

// ============================================================================
// Unit Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logical::{
        constant_folding, fold_expr, join_reordering, predicate_pushdown, projection_pushdown,
        LogicalPlanner, Optimizer,
    };
    use cassql_catalog::{ColumnMeta, IndexColumnMeta};
    use cassql_sql_parser::{parse_sql, Statement};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;

    static PLAN_TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn setup_catalog(label: &str) -> (CatalogManager, PathBuf) {
        let n = PLAN_TEST_SEQ.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "cassql_plan_test_{}_{}_{}",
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
                ColumnMeta::new("id", "int", false, true),
                ColumnMeta::new("name", "nvarchar(100)", false, false),
                ColumnMeta::new("age", "int", true, false),
                ColumnMeta::new("dept_id", "int", true, false),
            ],
        )
        .expect("create Users");

        cat.create_index(IndexCatalogMeta {
            index_id: 0,
            database: "master".into(),
            name: "IX_Users_Age".into(),
            schema: "dbo".into(),
            table: "Users".into(),
            is_unique: false,
            is_clustered: false,
            is_primary_key: false,
            is_unique_constraint: false,
            columns: vec![IndexColumnMeta {
                name: "age".into(),
                is_descending: false,
            }],
            include_columns: vec![],
            filter_expr: None,
            is_disabled: false,
        })
        .expect("create IX_Users_Age");

        cat.create_table(
            "dbo",
            "Orders",
            vec![
                ColumnMeta::new("id", "int", false, true),
                ColumnMeta::new("user_id", "int", false, false),
                ColumnMeta::new("total", "decimal(12, 2)", false, false),
            ],
        )
        .expect("create Orders");

        cat.create_table(
            "dbo",
            "Departments",
            vec![
                ColumnMeta::new("id", "int", false, true),
                ColumnMeta::new("title", "nvarchar(100)", false, false),
            ],
        )
        .expect("create Departments");

        (cat, dir)
    }

    fn parse_query(sql: &str) -> cassql_sql_parser::Query {
        let stmts = parse_sql(sql).expect("parse sql");
        match stmts.into_iter().next().expect("at least one stmt") {
            Statement::Query(q) => *q,
            other => panic!("expected Query, got {:?}", other),
        }
    }

    #[test]
    fn test_constant_folding_arithmetic_and_booleans() {
        // 1 + 2 -> 3
        let e1 = Expr::Binary {
            left: Box::new(Expr::Literal(Literal::Int(1))),
            op: BinOp::Add,
            right: Box::new(Expr::Literal(Literal::Int(2))),
        };
        assert_eq!(fold_expr(e1), Expr::Literal(Literal::Int(3)));

        // 1 = 1 AND x > 5 -> x > 5
        let x_gt_5 = Expr::Binary {
            left: Box::new(Expr::Identifier("x".into())),
            op: BinOp::Gt,
            right: Box::new(Expr::Literal(Literal::Int(5))),
        };
        let e2 = Expr::Binary {
            left: Box::new(Expr::Binary {
                left: Box::new(Expr::Literal(Literal::Int(1))),
                op: BinOp::Eq,
                right: Box::new(Expr::Literal(Literal::Int(1))),
            }),
            op: BinOp::And,
            right: Box::new(x_gt_5.clone()),
        };
        assert_eq!(fold_expr(e2), x_gt_5);

        // 1 = 0 AND x > 5 -> false
        let e3 = Expr::Binary {
            left: Box::new(Expr::Binary {
                left: Box::new(Expr::Literal(Literal::Int(1))),
                op: BinOp::Eq,
                right: Box::new(Expr::Literal(Literal::Int(0))),
            }),
            op: BinOp::And,
            right: Box::new(x_gt_5),
        };
        assert_eq!(fold_expr(e3), Expr::Literal(Literal::Bool(false)));

        // Filter elimination when predicate folds to TRUE
        let (cat, dir) = setup_catalog("fold_plan");
        let q = parse_query("SELECT name FROM Users WHERE 1 = 1");
        let logical = LogicalPlanner::plan_query(&q, &cat).expect("plan");
        let folded = constant_folding(logical);
        match folded {
            LogicalPlan::Project { input, .. } => {
                assert!(
                    matches!(*input, LogicalPlan::TableScan { filter: None, .. }),
                    "expected Filter eliminated, got {:?}",
                    input
                );
            }
            other => panic!("expected Project, got {:?}", other),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_predicate_pushdown_into_scan_and_join() {
        let (cat, dir) = setup_catalog("pred_push");
        let q = parse_query(
            "SELECT u.name, o.total \
             FROM Users u INNER JOIN Orders o ON u.id = o.user_id \
             WHERE u.age > 30 AND o.total > 100",
        );
        let logical = LogicalPlanner::plan_query(&q, &cat).expect("plan");
        let pushed = predicate_pushdown(logical);

        // Both single-table predicates should be pushed onto their respective TableScans!
        let LogicalPlan::Project { input, .. } = pushed else {
            panic!("expected Project at root");
        };
        let LogicalPlan::Join { left, right, .. } = *input else {
            panic!("expected Join below Project, got {:?}", input);
        };
        match (*left, *right) {
            (
                LogicalPlan::TableScan {
                    table: lt,
                    filter: lf,
                    ..
                },
                LogicalPlan::TableScan {
                    table: rt,
                    filter: rf,
                    ..
                },
            ) => {
                assert_eq!(lt, "Users");
                assert!(lf.is_some(), "expected u.age > 30 pushed to Users scan");
                assert_eq!(rt, "Orders");
                assert!(rf.is_some(), "expected o.total > 100 pushed to Orders scan");
            }
            (l, r) => panic!("expected TableScans on both sides, got {:?} and {:?}", l, r),
        }

        // Also test pushing a Filter placed above a Project down past Project into TableScan!
        let scan = LogicalPlan::TableScan {
            schema: "dbo".into(),
            table: "Users".into(),
            alias: None,
            projection: None,
            filter: None,
        };
        let proj = LogicalPlan::Project {
            input: Box::new(scan),
            items: vec![SelectItem::Expr {
                expr: Expr::Identifier("age".into()),
                alias: Some("user_age".into()),
            }],
        };
        let above_filter = LogicalPlan::Filter {
            input: Box::new(proj),
            predicate: Expr::Binary {
                left: Box::new(Expr::Identifier("user_age".into())),
                op: BinOp::Gt,
                right: Box::new(Expr::Literal(Literal::Int(21))),
            },
        };
        let pushed2 = predicate_pushdown(above_filter);
        match pushed2 {
            LogicalPlan::Project { input, .. } => match *input {
                LogicalPlan::TableScan {
                    filter: Some(Expr::Binary { left, op: BinOp::Gt, .. }),
                    ..
                } => {
                    assert_eq!(*left, Expr::Identifier("age".into()));
                }
                other => panic!("expected rewritten predicate pushed to TableScan, got {:?}", other),
            },
            other => panic!("expected Project on top after pushdown, got {:?}", other),
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_projection_pushdown_and_join_reordering() {
        let (cat, dir) = setup_catalog("proj_reorder");

        // Projection pushdown trims unused columns on single-table scan
        let q1 = parse_query("SELECT name FROM Users WHERE age > 20");
        let p1 = projection_pushdown(predicate_pushdown(
            LogicalPlanner::plan_query(&q1, &cat).expect("plan"),
        ));
        if let LogicalPlan::Project { input, .. } = p1 {
            if let LogicalPlan::TableScan { projection, .. } = *input {
                let cols = projection.expect("projected cols");
                assert_eq!(cols, vec!["age".to_string(), "name".to_string()]);
            } else {
                panic!("expected TableScan");
            }
        } else {
            panic!("expected Project");
        }

        // Join reordering: Huge Orders (100_000) JOIN Small Users (100) -> Users moved to build side (left)!
        let mut stats = StatsRegistry::new();
        stats.register("dbo", "Orders", TableStats::new(100_000, 2_000));
        stats.register("dbo", "Users", TableStats::new(100, 5));

        let q2 = parse_query(
            "SELECT o.id, u.name FROM Orders o INNER JOIN Users u ON o.user_id = u.id",
        );
        let opt = Optimizer::new().optimize(
            LogicalPlanner::plan_query(&q2, &cat).expect("plan"),
            Some(&stats),
        );
        let LogicalPlan::Project { input, .. } = opt else {
            panic!("expected Project");
        };
        let LogicalPlan::Join { left, right, .. } = *input else {
            panic!("expected Join");
        };
        match (*left, *right) {
            (
                LogicalPlan::TableScan { table: lt, .. },
                LogicalPlan::TableScan { table: rt, .. },
            ) => {
                assert_eq!(lt, "Users", "smaller table should be placed on left build side");
                assert_eq!(rt, "Orders", "larger table should be placed on right probe side");
            }
            other => panic!("unexpected join children: {:?}", other),
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_index_seek_and_index_scan_selection() {
        let (cat, dir) = setup_catalog("index_sel");
        let mut stats = StatsRegistry::new();
        stats.register(
            "dbo",
            "Users",
            TableStats::new(50_000, 1_000)
                .with_distinct("id", 50_000)
                .with_distinct("age", 80),
        );

        // 1. Equality on PK `id` -> selects IndexSeek on PK index!
        let q_seek = parse_query("SELECT name FROM Users WHERE id = 42");
        let logical_seek = Optimizer::new().optimize(
            LogicalPlanner::plan_query(&q_seek, &cat).expect("plan"),
            Some(&stats),
        );
        let (phys_seek, cost_seek) = PhysicalPlanner::plan(&logical_seek, &cat, &stats);
        let PhysicalPlan::ComputeScalar { input, .. } = &phys_seek else {
            panic!("expected ComputeScalar, got {:?}", phys_seek);
        };
        match input.as_ref() {
            PhysicalPlan::IndexSeek {
                table,
                key_values,
                ..
            } => {
                assert_eq!(table, "Users");
                assert_eq!(key_values.len(), 1);
                assert_eq!(key_values[0].0, "id");
                assert_eq!(key_values[0].1, Expr::Literal(Literal::Int(42)));
                assert!((cost_seek.estimated_rows - 1.0).abs() < 1e-6);
            }
            other => panic!("expected IndexSeek, got {:?}", other),
        }

        // 2. Range predicate on indexed `age` -> selects IndexScan on IX_Users_Age!
        let q_range = parse_query("SELECT name FROM Users WHERE age BETWEEN 25 AND 35");
        let logical_range = Optimizer::new().optimize(
            LogicalPlanner::plan_query(&q_range, &cat).expect("plan"),
            Some(&stats),
        );
        let (phys_range, _) = PhysicalPlanner::plan(&logical_range, &cat, &stats);
        let PhysicalPlan::ComputeScalar { input: r_in, .. } = &phys_range else {
            panic!("expected ComputeScalar");
        };
        match r_in.as_ref() {
            PhysicalPlan::IndexScan {
                table,
                index_name,
                range_min,
                range_max,
                ..
            } => {
                assert_eq!(table, "Users");
                assert_eq!(index_name, "IX_Users_Age");
                assert!(range_min.is_some());
                assert!(range_max.is_some());
            }
            other => panic!("expected IndexScan, got {:?}", other),
        }

        // 3. Predicate on unindexed column `name` -> falls back to TableScan!
        let q_scan = parse_query("SELECT id FROM Users WHERE name = N'Alice'");
        let logical_scan = Optimizer::new().optimize(
            LogicalPlanner::plan_query(&q_scan, &cat).expect("plan"),
            Some(&stats),
        );
        let (phys_scan, _) = PhysicalPlanner::plan(&logical_scan, &cat, &stats);
        let PhysicalPlan::ComputeScalar { input: s_in, .. } = &phys_scan else {
            panic!("expected ComputeScalar");
        };
        assert!(matches!(s_in.as_ref(), PhysicalPlan::TableScan { .. }));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_hash_join_vs_nested_loop_join_selection_and_explain() {
        let (cat, dir) = setup_catalog("join_sel");
        let q = parse_query(
            "SELECT u.name, o.total FROM Users u INNER JOIN Orders o ON u.id = o.user_id",
        );
        let logical = LogicalPlanner::plan_query(&q, &cat).expect("plan");

        // Large tables -> HashJoin selected!
        let mut large_stats = StatsRegistry::new();
        large_stats.register("dbo", "Users", TableStats::new(10_000, 200));
        large_stats.register("dbo", "Orders", TableStats::new(50_000, 1_000));
        let opt_large = Optimizer::new().optimize(logical.clone(), Some(&large_stats));
        let (phys_large, cost_large) = PhysicalPlanner::plan(&opt_large, &cat, &large_stats);

        let PhysicalPlan::ComputeScalar { input: l_in, .. } = &phys_large else {
            panic!("expected ComputeScalar");
        };
        assert!(
            matches!(l_in.as_ref(), PhysicalPlan::HashJoin { .. }),
            "expected HashJoin for large equi-join, got {:?}",
            l_in
        );

        let explained = explain_text_with_cost(&phys_large, &cost_large);
        assert!(explained.contains("ComputeScalar"));
        assert!(explained.contains("HashJoin"));
        assert!(explained.contains("TableScan(dbo.Users"));
        assert!(explained.contains("TableScan(dbo.Orders"));

        // Tiny tables -> NestedLoopJoin selected (cheaper than hash build overhead)!
        let mut tiny_stats = StatsRegistry::new();
        tiny_stats.register("dbo", "Users", TableStats::new(5, 1));
        tiny_stats.register("dbo", "Orders", TableStats::new(8, 1));
        let opt_tiny = Optimizer::new().optimize(logical, Some(&tiny_stats));
        let (phys_tiny, _) = PhysicalPlanner::plan(&opt_tiny, &cat, &tiny_stats);

        let PhysicalPlan::ComputeScalar { input: t_in, .. } = &phys_tiny else {
            panic!("expected ComputeScalar");
        };
        assert!(
            matches!(t_in.as_ref(), PhysicalPlan::NestedLoopJoin { .. }),
            "expected NestedLoopJoin for tiny join, got {:?}",
            t_in
        );

        // Non-equi join on large tables -> must use NestedLoopJoin!
        let q_nonequi = parse_query(
            "SELECT u.name, o.total FROM Users u INNER JOIN Orders o ON u.id < o.user_id",
        );
        let log_ne = LogicalPlanner::plan_query(&q_nonequi, &cat).expect("plan");
        let (phys_ne, _) = PhysicalPlanner::plan(&log_ne, &cat, &large_stats);
        let PhysicalPlan::ComputeScalar { input: ne_in, .. } = &phys_ne else {
            panic!("expected ComputeScalar");
        };
        assert!(matches!(ne_in.as_ref(), PhysicalPlan::NestedLoopJoin { .. }));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_plan_cache_hit_lru_eviction_ddl_invalidation_and_thread_safety() {
        let cache = Arc::new(PlanCache::new(2));
        let dummy_lp = LogicalPlan::EmptyRow;
        let dummy_pp = PhysicalPlan::EmptyRow;
        let dummy_cost = CostEstimate::new(0.01, 0.0, 1.0);

        // Miss initially
        assert!(cache.get("SELECT 1", "master").is_none());
        assert_eq!(cache.metrics().misses, 1);

        // Insert and hit with differently formatted/cased SQL (normalized!)
        cache.insert(
            "SELECT  1  AS  x",
            "master",
            dummy_lp.clone(),
            dummy_pp.clone(),
            dummy_cost,
        );
        let hit = cache
            .get("select 1 as x", "MASTER")
            .expect("normalized SQL cache hit");
        assert_eq!(hit.use_count, 2);
        assert_eq!(cache.metrics().hits, 1);

        // Fill capacity (2) and trigger LRU eviction on 3rd distinct query
        cache.insert(
            "SELECT 2",
            "master",
            dummy_lp.clone(),
            dummy_pp.clone(),
            dummy_cost,
        );
        // Touch "SELECT 1 AS x" so "SELECT 2" becomes LRU
        assert!(cache.get("SELECT 1 AS x", "master").is_some());
        cache.insert(
            "SELECT 3",
            "master",
            dummy_lp.clone(),
            dummy_pp.clone(),
            dummy_cost,
        );
        assert_eq!(cache.metrics().evictions, 1);
        assert!(cache.get("SELECT 2", "master").is_none());
        assert!(cache.get("SELECT 1 AS x", "master").is_some());

        // DDL invalidation bumps schema version and invalidates db entries
        let v_before = cache.schema_version("master");
        cache.on_ddl("master");
        assert_eq!(cache.schema_version("master"), v_before + 1);
        assert!(cache.get("SELECT 1 AS x", "master").is_none());
        assert_eq!(cache.metrics().invalidations, 1);

        // Verify thread-safety across concurrent readers/writers
        let mut handles = Vec::new();
        for t in 0..4 {
            let c = Arc::clone(&cache);
            let lp = dummy_lp.clone();
            let pp = dummy_pp.clone();
            handles.push(std::thread::spawn(move || {
                for i in 0..20 {
                    let sql = format!("SELECT {} + {}", t, i);
                    c.insert(&sql, "appdb", lp.clone(), pp.clone(), dummy_cost);
                    let _ = c.get(&sql, "appdb");
                }
            }));
        }
        for h in handles {
            h.join().expect("thread join");
        }
        assert!(cache.len() <= 2);
    }

    #[test]
    fn test_join_reordering_three_way() {
        let (cat, dir) = setup_catalog("reorder3");
        let mut stats = StatsRegistry::new();
        stats.register("dbo", "Orders", TableStats::new(500_000, 10_000));
        stats.register("dbo", "Users", TableStats::new(5_000, 100));
        stats.register("dbo", "Departments", TableStats::new(20, 1));

        let q = parse_query(
            "SELECT o.id, u.name, d.title \
             FROM Orders o \
             INNER JOIN Users u ON o.user_id = u.id \
             INNER JOIN Departments d ON u.dept_id = d.id",
        );
        let logical = LogicalPlanner::plan_query(&q, &cat).expect("plan");
        let reordered = join_reordering(logical, &stats);

        // Departments (20) should be joined with Users (5000) first, then with Orders (500_000)!
        let LogicalPlan::Project { input, .. } = reordered else {
            panic!("expected Project");
        };
        let LogicalPlan::Join { left, right, .. } = *input else {
            panic!("expected outer Join");
        };
        assert!(
            matches!(*right, LogicalPlan::TableScan { ref table, .. } if table == "Orders"),
            "largest table Orders should be probed last, got {:?}",
            right
        );
        let LogicalPlan::Join {
            left: ll,
            right: lr,
            ..
        } = *left
        else {
            panic!("expected inner Join on left");
        };
        assert!(
            matches!(*ll, LogicalPlan::TableScan { ref table, .. } if table == "Departments"),
            "smallest table Departments should be innermost build side, got {:?}",
            ll
        );
        assert!(
            matches!(*lr, LogicalPlan::TableScan { ref table, .. } if table == "Users"),
            "second smallest connected table Users should join next, got {:?}",
            lr
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_left_join_pushdown_aggregates_merge_join_and_complex_explain() {
        let (cat, dir) = setup_catalog("complex");
        let stats = StatsRegistry::new();

        // LEFT JOIN: left-table predicate pushes into left scan, right-table predicate stays above join!
        let q_left = parse_query(
            "SELECT u.name, o.total \
             FROM Users u LEFT JOIN Orders o ON u.id = o.user_id \
             WHERE u.age > 18 AND o.total IS NULL",
        );
        let opt_left = predicate_pushdown(LogicalPlanner::plan_query(&q_left, &cat).expect("plan"));
        let LogicalPlan::Project { input, .. } = opt_left else {
            panic!("expected Project");
        };
        let LogicalPlan::Filter { input: j_in, .. } = *input else {
            panic!("expected right-side NULL filter to stay above LEFT JOIN");
        };
        let LogicalPlan::Join { left, right, .. } = *j_in else {
            panic!("expected Join");
        };
        assert!(matches!(
            *left,
            LogicalPlan::TableScan {
                filter: Some(_),
                ..
            }
        ));
        assert!(matches!(
            *right,
            LogicalPlan::TableScan { filter: None, .. }
        ));

        // Scalar aggregate -> StreamAggregate; GROUP BY on unsorted scan -> HashAggregate
        let q_scalar_agg = parse_query("SELECT COUNT(*) FROM Users");
        let (phys_sa, _) = PhysicalPlanner::plan(
            &LogicalPlanner::plan_query(&q_scalar_agg, &cat).expect("plan"),
            &cat,
            &stats,
        );
        assert!(explain_text(&phys_sa).contains("StreamAggregate"));

        let q_group_agg = parse_query("SELECT dept_id, COUNT(*) FROM Users GROUP BY dept_id");
        let (phys_ha, _) = PhysicalPlanner::plan(
            &LogicalPlanner::plan_query(&q_group_agg, &cat).expect("plan"),
            &cat,
            &stats,
        );
        assert!(explain_text(&phys_ha).contains("HashAggregate"));

        // MergeJoin selected when both inputs are pre-sorted on the equi-join keys
        let sorted_left = LogicalPlan::Sort {
            input: Box::new(LogicalPlan::TableScan {
                schema: "dbo".into(),
                table: "Users".into(),
                alias: Some("u".into()),
                projection: None,
                filter: None,
            }),
            order_by: vec![OrderByExpr {
                expr: Expr::CompoundIdentifier(vec!["u".into(), "id".into()]),
                asc: Some(true),
            }],
        };
        let sorted_right = LogicalPlan::Sort {
            input: Box::new(LogicalPlan::TableScan {
                schema: "dbo".into(),
                table: "Orders".into(),
                alias: Some("o".into()),
                projection: None,
                filter: None,
            }),
            order_by: vec![OrderByExpr {
                expr: Expr::CompoundIdentifier(vec!["o".into(), "user_id".into()]),
                asc: Some(true),
            }],
        };
        let mj_logical = LogicalPlan::Join {
            left: Box::new(sorted_left),
            right: Box::new(sorted_right),
            join_type: JoinType::Inner,
            on: Some(Expr::Binary {
                left: Box::new(Expr::CompoundIdentifier(vec!["u".into(), "id".into()])),
                op: BinOp::Eq,
                right: Box::new(Expr::CompoundIdentifier(vec!["o".into(), "user_id".into()])),
            }),
        };
        let (phys_mj, _) = PhysicalPlanner::plan(&mj_logical, &cat, &stats);
        assert!(
            matches!(phys_mj, PhysicalPlan::MergeJoin { .. }),
            "expected MergeJoin for pre-sorted inputs, got {:?}",
            phys_mj
        );
        assert!(explain_text(&phys_mj).contains("MergeJoin"));

        // SystemViewScan + CTE + Window + Distinct + Top + SetOp explain formatting
        let q_rich = parse_query(
            "WITH Active AS (SELECT id, name, dept_id FROM Users) \
             SELECT DISTINCT TOP 10 name, ROW_NUMBER() OVER (PARTITION BY dept_id ORDER BY id) AS rn \
             FROM Active ORDER BY name",
        );
        let (phys_rich, _) = PhysicalPlanner::plan(
            &LogicalPlanner::plan_query(&q_rich, &cat).expect("plan"),
            &cat,
            &stats,
        );
        let text = explain_text(&phys_rich);
        assert!(text.contains("Spool(cte=Active)"));
        assert!(text.contains("Top("));
        assert!(text.contains("Sort("));
        assert!(text.contains("Distinct()"));
        assert!(text.contains("WindowOp("));

        let q_sys = parse_query("SELECT name FROM sys.tables UNION ALL SELECT name FROM sys.views");
        let (phys_sys, _) = PhysicalPlanner::plan(
            &LogicalPlanner::plan_query(&q_sys, &cat).expect("plan"),
            &cat,
            &stats,
        );
        let sys_text = explain_text(&phys_sys);
        assert!(sys_text.contains("SetOp(UnionAll, all=true)"));
        assert!(sys_text.contains("SystemViewScan(sys.tables)"));
        assert!(sys_text.contains("SystemViewScan(sys.views)"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
