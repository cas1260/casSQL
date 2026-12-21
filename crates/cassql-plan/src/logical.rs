use crate::physical::StatsRegistry;
use cassql_catalog::{is_system_view, CatalogManager};
use cassql_core::CasResult;
use cassql_sql_bind::Binder;
use cassql_sql_parser::{
    BinOp, Expr, FunctionArg, GroupByExpr, Join, JoinType, Literal, OrderByExpr, Query, Select,
    SelectItem, SetExpr, SetOperator, TableFactor, TableWithJoins, UnaryOp,
};
use std::collections::{HashMap, HashSet};

// ============================================================================
// Logical Plan Algebra
// ============================================================================

#[derive(Debug, Clone, PartialEq)]
pub enum LogicalPlan {
    TableScan {
        schema: String,
        table: String,
        alias: Option<String>,
        projection: Option<Vec<String>>,
        filter: Option<Expr>,
    },
    SystemViewScan {
        schema: String,
        view: String,
    },
    Values(Vec<Vec<Expr>>),
    EmptyRow,
    Filter {
        input: Box<LogicalPlan>,
        predicate: Expr,
    },
    Project {
        input: Box<LogicalPlan>,
        items: Vec<SelectItem>,
    },
    Join {
        left: Box<LogicalPlan>,
        right: Box<LogicalPlan>,
        join_type: JoinType,
        on: Option<Expr>,
    },
    Aggregate {
        input: Box<LogicalPlan>,
        group_by: Vec<Expr>,
        aggr_exprs: Vec<Expr>,
        having: Option<Expr>,
    },
    Window {
        input: Box<LogicalPlan>,
        window_exprs: Vec<Expr>,
    },
    Sort {
        input: Box<LogicalPlan>,
        order_by: Vec<OrderByExpr>,
    },
    Limit {
        input: Box<LogicalPlan>,
        offset: Option<Expr>,
        fetch: Option<Expr>,
        with_ties: bool,
    },
    Distinct {
        input: Box<LogicalPlan>,
    },
    SetOp {
        left: Box<LogicalPlan>,
        right: Box<LogicalPlan>,
        op: SetOperator,
        all: bool,
    },
    Cte {
        name: String,
        plan: Box<LogicalPlan>,
        body: Box<LogicalPlan>,
    },
}

// ============================================================================
// Logical Planner
// ============================================================================

pub struct LogicalPlanner;

impl LogicalPlanner {
    /// Semantically binds and converts a parsed [`Query`] into an unoptimized [`LogicalPlan`].
    pub fn plan_query(query: &Query, catalog: &CatalogManager) -> CasResult<LogicalPlan> {
        Self::plan_query_in_db(query, catalog, catalog.current_database())
    }

    /// Semantically binds and converts a parsed [`Query`] in a specific database into a [`LogicalPlan`].
    pub fn plan_query_in_db(
        query: &Query,
        catalog: &CatalogManager,
        current_db: &str,
    ) -> CasResult<LogicalPlan> {
        let binder = Binder::new(catalog, current_db);
        binder.bind_query(query)?;
        Self::build_query(query)
    }

    fn build_query(query: &Query) -> CasResult<LogicalPlan> {
        // Defer TOP from a top-level SELECT so ORDER BY runs before TOP (SQL Server semantics).
        let deferred_top = match &query.body {
            SetExpr::Select(sel) if !query.order_by.is_empty() => sel.top.clone(),
            _ => None,
        };

        let mut plan = Self::build_set_expr(&query.body, deferred_top.is_some())?;

        if !query.order_by.is_empty() {
            plan = LogicalPlan::Sort {
                input: Box::new(plan),
                order_by: query.order_by.clone(),
            };
        }

        if let Some(top) = deferred_top {
            plan = LogicalPlan::Limit {
                input: Box::new(plan),
                offset: None,
                fetch: Some(*top.count),
                with_ties: top.with_ties,
            };
        }

        if let Some(ref of) = query.offset_fetch {
            plan = LogicalPlan::Limit {
                input: Box::new(plan),
                offset: Some(of.offset.clone()),
                fetch: of.fetch.clone(),
                with_ties: false,
            };
        }

        // Wrap CTEs outermost-first so CTE 0 is visible to CTE 1 and body.
        for cte in query.ctes.iter().rev() {
            let cte_plan = Self::build_query(&cte.query)?;
            plan = LogicalPlan::Cte {
                name: cte.name.clone(),
                plan: Box::new(cte_plan),
                body: Box::new(plan),
            };
        }

        Ok(plan)
    }

    fn build_set_expr(set_expr: &SetExpr, skip_top: bool) -> CasResult<LogicalPlan> {
        match set_expr {
            SetExpr::Select(sel) => Self::build_select(sel, skip_top),
            SetExpr::Query(q) => Self::build_query(q),
            SetExpr::Values(rows) => Ok(LogicalPlan::Values(rows.clone())),
            SetExpr::SetOperation { op, left, right } => {
                let left_plan = Self::build_set_expr(left, false)?;
                let right_plan = Self::build_set_expr(right, false)?;
                let all = matches!(op, SetOperator::UnionAll);
                Ok(LogicalPlan::SetOp {
                    left: Box::new(left_plan),
                    right: Box::new(right_plan),
                    op: *op,
                    all,
                })
            }
        }
    }

    fn build_select(select: &Select, skip_top: bool) -> CasResult<LogicalPlan> {
        // 1. FROM / JOINs
        let mut plan = if select.from.is_empty() {
            LogicalPlan::EmptyRow
        } else {
            let mut iter = select.from.iter();
            let first = iter.next().unwrap();
            let mut acc = Self::build_table_with_joins(first)?;
            for twj in iter {
                let right = Self::build_table_with_joins(twj)?;
                acc = LogicalPlan::Join {
                    left: Box::new(acc),
                    right: Box::new(right),
                    join_type: JoinType::Cross,
                    on: None,
                };
            }
            acc
        };

        // 2. WHERE
        if let Some(ref pred) = select.where_clause {
            plan = LogicalPlan::Filter {
                input: Box::new(plan),
                predicate: pred.clone(),
            };
        }

        // 3. GROUP BY / Aggregates / HAVING
        let group_by = flatten_group_by(&select.group_by);
        let mut aggr_exprs = Vec::new();
        let mut window_exprs = Vec::new();
        for item in &select.projection {
            if let SelectItem::Expr { expr, .. } | SelectItem::VarAssign { expr, .. } = item {
                collect_aggr_and_window_exprs(expr, &mut aggr_exprs, &mut window_exprs);
            }
        }
        if let Some(ref having) = select.having {
            collect_aggr_and_window_exprs(having, &mut aggr_exprs, &mut window_exprs);
        }

        if !group_by.is_empty() || !aggr_exprs.is_empty() || select.having.is_some() {
            plan = LogicalPlan::Aggregate {
                input: Box::new(plan),
                group_by,
                aggr_exprs,
                having: select.having.clone(),
            };
        }

        // 4. Window functions
        if !window_exprs.is_empty() {
            plan = LogicalPlan::Window {
                input: Box::new(plan),
                window_exprs,
            };
        }

        // 5. Projection
        plan = LogicalPlan::Project {
            input: Box::new(plan),
            items: select.projection.clone(),
        };

        // 6. DISTINCT
        if select.distinct {
            plan = LogicalPlan::Distinct {
                input: Box::new(plan),
            };
        }

        // 7. TOP (when not deferred to outer ORDER BY)
        if !skip_top {
            if let Some(ref top) = select.top {
                plan = LogicalPlan::Limit {
                    input: Box::new(plan),
                    offset: None,
                    fetch: Some((*top.count).clone()),
                    with_ties: top.with_ties,
                };
            }
        }

        Ok(plan)
    }

    fn build_table_with_joins(twj: &TableWithJoins) -> CasResult<LogicalPlan> {
        let mut plan = Self::build_table_factor(&twj.relation)?;
        for Join {
            join_type,
            relation,
            on,
        } in &twj.joins
        {
            let right = Self::build_table_factor(relation)?;
            plan = LogicalPlan::Join {
                left: Box::new(plan),
                right: Box::new(right),
                join_type: *join_type,
                on: on.clone(),
            };
        }
        Ok(plan)
    }

    fn build_table_factor(factor: &TableFactor) -> CasResult<LogicalPlan> {
        match factor {
            TableFactor::Table { name, alias, .. } => {
                let schema = name.schema().unwrap_or("dbo").to_string();
                let table = name.name().to_string();
                if is_system_view(&schema, &table) {
                    Ok(LogicalPlan::SystemViewScan {
                        schema,
                        view: table,
                    })
                } else {
                    Ok(LogicalPlan::TableScan {
                        schema,
                        table,
                        alias: alias.as_ref().map(|a| a.name.clone()),
                        projection: None,
                        filter: None,
                    })
                }
            }
            TableFactor::Derived { subquery, .. } => Self::build_query(subquery),
            TableFactor::TableFunction { name, alias, .. } => Ok(LogicalPlan::TableScan {
                schema: name.schema().unwrap_or("dbo").to_string(),
                table: name.name().to_string(),
                alias: alias.as_ref().map(|a| a.name.clone()),
                projection: None,
                filter: None,
            }),
            TableFactor::NestedJoin(nested) => Self::build_table_with_joins(nested),
        }
    }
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

fn is_aggr_name(name: &str) -> bool {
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

fn collect_aggr_and_window_exprs(expr: &Expr, aggrs: &mut Vec<Expr>, windows: &mut Vec<Expr>) {
    match expr {
        Expr::Function {
            name, args, over, ..
        } => {
            if over.is_some() {
                windows.push(expr.clone());
            } else if is_aggr_name(name.name()) {
                aggrs.push(expr.clone());
                return;
            }
            for arg in args {
                if let FunctionArg::Expr(e) = arg {
                    collect_aggr_and_window_exprs(e, aggrs, windows);
                }
            }
        }
        Expr::Unary { expr, .. }
        | Expr::IsNull { expr, .. }
        | Expr::Cast { expr, .. }
        | Expr::Collate { expr, .. } => collect_aggr_and_window_exprs(expr, aggrs, windows),
        Expr::Convert { expr, style, .. } => {
            collect_aggr_and_window_exprs(expr, aggrs, windows);
            if let Some(st) = style {
                collect_aggr_and_window_exprs(st, aggrs, windows);
            }
        }
        Expr::Binary { left, right, .. } | Expr::IsDistinctFrom { left, right, .. } => {
            collect_aggr_and_window_exprs(left, aggrs, windows);
            collect_aggr_and_window_exprs(right, aggrs, windows);
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            collect_aggr_and_window_exprs(expr, aggrs, windows);
            collect_aggr_and_window_exprs(low, aggrs, windows);
            collect_aggr_and_window_exprs(high, aggrs, windows);
        }
        Expr::Like {
            expr,
            pattern,
            escape,
            ..
        } => {
            collect_aggr_and_window_exprs(expr, aggrs, windows);
            collect_aggr_and_window_exprs(pattern, aggrs, windows);
            if let Some(esc) = escape {
                collect_aggr_and_window_exprs(esc, aggrs, windows);
            }
        }
        Expr::InList { expr, list, .. } => {
            collect_aggr_and_window_exprs(expr, aggrs, windows);
            for item in list {
                collect_aggr_and_window_exprs(item, aggrs, windows);
            }
        }
        Expr::Case {
            operand,
            when_clauses,
            else_result,
        } => {
            if let Some(op) = operand {
                collect_aggr_and_window_exprs(op, aggrs, windows);
            }
            for (c, t) in when_clauses {
                collect_aggr_and_window_exprs(c, aggrs, windows);
                collect_aggr_and_window_exprs(t, aggrs, windows);
            }
            if let Some(el) = else_result {
                collect_aggr_and_window_exprs(el, aggrs, windows);
            }
        }
        _ => {}
    }
}

// ============================================================================
// Rule-Based Optimizer
// ============================================================================

#[derive(Debug, Default, Clone)]
pub struct Optimizer;

impl Optimizer {
    pub fn new() -> Self {
        Self
    }

    /// Runs the full logical optimization pipeline:
    /// 1. `constant_folding`
    /// 2. `predicate_pushdown`
    /// 3. `join_reordering` (using `TableStats` from `stats` when provided)
    /// 4. `projection_pushdown`
    /// 5. Second `constant_folding` pass to simplify any merged predicates.
    pub fn optimize(&self, plan: LogicalPlan, stats: Option<&StatsRegistry>) -> LogicalPlan {
        let p = constant_folding(plan);
        let p = predicate_pushdown(p);
        let p = if let Some(reg) = stats {
            join_reordering(p, reg)
        } else {
            p
        };
        let p = projection_pushdown(p);
        constant_folding(p)
    }

    pub fn constant_folding(&self, plan: LogicalPlan) -> LogicalPlan {
        constant_folding(plan)
    }

    pub fn predicate_pushdown(&self, plan: LogicalPlan) -> LogicalPlan {
        predicate_pushdown(plan)
    }

    pub fn projection_pushdown(&self, plan: LogicalPlan) -> LogicalPlan {
        projection_pushdown(plan)
    }

    pub fn join_reordering(&self, plan: LogicalPlan, stats: &StatsRegistry) -> LogicalPlan {
        join_reordering(plan, stats)
    }
}

// ----------------------------------------------------------------------------
// Pass 1: Constant Folding
// ----------------------------------------------------------------------------

/// Simplifies constant arithmetic, comparisons, and boolean identities throughout `plan`.
pub fn constant_folding(plan: LogicalPlan) -> LogicalPlan {
    match plan {
        LogicalPlan::TableScan {
            schema,
            table,
            alias,
            projection,
            filter,
        } => {
            let folded_filter = filter
                .map(fold_expr)
                .filter(|f| !matches!(f, Expr::Literal(Literal::Bool(true))));
            LogicalPlan::TableScan {
                schema,
                table,
                alias,
                projection,
                filter: folded_filter,
            }
        }
        LogicalPlan::SystemViewScan { schema, view } => {
            LogicalPlan::SystemViewScan { schema, view }
        }
        LogicalPlan::Values(rows) => LogicalPlan::Values(
            rows.into_iter()
                .map(|r| r.into_iter().map(fold_expr).collect())
                .collect(),
        ),
        LogicalPlan::EmptyRow => LogicalPlan::EmptyRow,
        LogicalPlan::Filter { input, predicate } => {
            let new_input = constant_folding(*input);
            let new_pred = fold_expr(predicate);
            if matches!(new_pred, Expr::Literal(Literal::Bool(true))) {
                return new_input;
            }
            LogicalPlan::Filter {
                input: Box::new(new_input),
                predicate: new_pred,
            }
        }
        LogicalPlan::Project { input, items } => LogicalPlan::Project {
            input: Box::new(constant_folding(*input)),
            items: items
                .into_iter()
                .map(|item| match item {
                    SelectItem::Expr { expr, alias } => SelectItem::Expr {
                        expr: fold_expr(expr),
                        alias,
                    },
                    SelectItem::VarAssign { variable, op, expr } => SelectItem::VarAssign {
                        variable,
                        op,
                        expr: fold_expr(expr),
                    },
                    other => other,
                })
                .collect(),
        },
        LogicalPlan::Join {
            left,
            right,
            join_type,
            on,
        } => LogicalPlan::Join {
            left: Box::new(constant_folding(*left)),
            right: Box::new(constant_folding(*right)),
            join_type,
            on: on.map(fold_expr),
        },
        LogicalPlan::Aggregate {
            input,
            group_by,
            aggr_exprs,
            having,
        } => LogicalPlan::Aggregate {
            input: Box::new(constant_folding(*input)),
            group_by: group_by.into_iter().map(fold_expr).collect(),
            aggr_exprs: aggr_exprs.into_iter().map(fold_expr).collect(),
            having: having.map(fold_expr),
        },
        LogicalPlan::Window {
            input,
            window_exprs,
        } => LogicalPlan::Window {
            input: Box::new(constant_folding(*input)),
            window_exprs: window_exprs.into_iter().map(fold_expr).collect(),
        },
        LogicalPlan::Sort { input, order_by } => LogicalPlan::Sort {
            input: Box::new(constant_folding(*input)),
            order_by: order_by
                .into_iter()
                .map(|ob| OrderByExpr {
                    expr: fold_expr(ob.expr),
                    asc: ob.asc,
                })
                .collect(),
        },
        LogicalPlan::Limit {
            input,
            offset,
            fetch,
            with_ties,
        } => LogicalPlan::Limit {
            input: Box::new(constant_folding(*input)),
            offset: offset.map(fold_expr),
            fetch: fetch.map(fold_expr),
            with_ties,
        },
        LogicalPlan::Distinct { input } => LogicalPlan::Distinct {
            input: Box::new(constant_folding(*input)),
        },
        LogicalPlan::SetOp {
            left,
            right,
            op,
            all,
        } => LogicalPlan::SetOp {
            left: Box::new(constant_folding(*left)),
            right: Box::new(constant_folding(*right)),
            op,
            all,
        },
        LogicalPlan::Cte { name, plan, body } => LogicalPlan::Cte {
            name,
            plan: Box::new(constant_folding(*plan)),
            body: Box::new(constant_folding(*body)),
        },
    }
}

/// Recursively folds constant subexpressions in `expr`.
pub fn fold_expr(expr: Expr) -> Expr {
    match expr {
        Expr::Unary { op, expr } => {
            let inner = fold_expr(*expr);
            match (op, &inner) {
                (UnaryOp::Plus, Expr::Literal(Literal::Int(_) | Literal::Float(_))) => inner,
                (UnaryOp::Minus, Expr::Literal(Literal::Int(v))) => {
                    if let Some(neg) = v.checked_neg() {
                        Expr::Literal(Literal::Int(neg))
                    } else {
                        Expr::Unary {
                            op,
                            expr: Box::new(inner),
                        }
                    }
                }
                (UnaryOp::Minus, Expr::Literal(Literal::Float(v))) => {
                    Expr::Literal(Literal::Float(-*v))
                }
                (UnaryOp::Not, Expr::Literal(Literal::Bool(b))) => {
                    Expr::Literal(Literal::Bool(!*b))
                }
                (
                    UnaryOp::Not,
                    Expr::Unary {
                        op: UnaryOp::Not,
                        expr: double_inner,
                    },
                ) => (**double_inner).clone(),
                (UnaryOp::BitNot, Expr::Literal(Literal::Int(v))) => {
                    Expr::Literal(Literal::Int(!*v))
                }
                _ => Expr::Unary {
                    op,
                    expr: Box::new(inner),
                },
            }
        }
        Expr::Binary { left, op, right } => {
            let l = fold_expr(*left);
            let r = fold_expr(*right);

            // Boolean algebraic identities & short-circuiting.
            match op {
                BinOp::And => {
                    if matches!(l, Expr::Literal(Literal::Bool(false)))
                        || matches!(r, Expr::Literal(Literal::Bool(false)))
                    {
                        return Expr::Literal(Literal::Bool(false));
                    }
                    if matches!(l, Expr::Literal(Literal::Bool(true))) {
                        return r;
                    }
                    if matches!(r, Expr::Literal(Literal::Bool(true))) {
                        return l;
                    }
                }
                BinOp::Or => {
                    if matches!(l, Expr::Literal(Literal::Bool(true)))
                        || matches!(r, Expr::Literal(Literal::Bool(true)))
                    {
                        return Expr::Literal(Literal::Bool(true));
                    }
                    if matches!(l, Expr::Literal(Literal::Bool(false))) {
                        return r;
                    }
                    if matches!(r, Expr::Literal(Literal::Bool(false))) {
                        return l;
                    }
                }
                _ => {}
            }

            // Evaluate constant binary operations.
            if let (Expr::Literal(lv), Expr::Literal(rv)) = (&l, &r) {
                if let Some(folded) = eval_const_binary(lv, op, rv) {
                    return Expr::Literal(folded);
                }
            }

            Expr::Binary {
                left: Box::new(l),
                op,
                right: Box::new(r),
            }
        }
        Expr::IsNull { expr, negated } => {
            let inner = fold_expr(*expr);
            if let Expr::Literal(lit) = &inner {
                let is_null = matches!(lit, Literal::Null);
                let result = if negated { !is_null } else { is_null };
                return Expr::Literal(Literal::Bool(result));
            }
            Expr::IsNull {
                expr: Box::new(inner),
                negated,
            }
        }
        Expr::IsDistinctFrom {
            left,
            right,
            negated,
        } => Expr::IsDistinctFrom {
            left: Box::new(fold_expr(*left)),
            right: Box::new(fold_expr(*right)),
            negated,
        },
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => {
            let e = fold_expr(*expr);
            let lo = fold_expr(*low);
            let hi = fold_expr(*high);
            if let (Expr::Literal(ev), Expr::Literal(lv), Expr::Literal(hv)) = (&e, &lo, &hi) {
                if let (Some(Literal::Bool(ge)), Some(Literal::Bool(le))) = (
                    eval_const_binary(ev, BinOp::Ge, lv),
                    eval_const_binary(ev, BinOp::Le, hv),
                ) {
                    let res = ge && le;
                    return Expr::Literal(Literal::Bool(if negated { !res } else { res }));
                }
            }
            Expr::Between {
                expr: Box::new(e),
                low: Box::new(lo),
                high: Box::new(hi),
                negated,
            }
        }
        Expr::InList {
            expr,
            list,
            negated,
        } => Expr::InList {
            expr: Box::new(fold_expr(*expr)),
            list: list.into_iter().map(fold_expr).collect(),
            negated,
        },
        Expr::Like {
            expr,
            pattern,
            escape,
            negated,
        } => Expr::Like {
            expr: Box::new(fold_expr(*expr)),
            pattern: Box::new(fold_expr(*pattern)),
            escape: escape.map(|e| Box::new(fold_expr(*e))),
            negated,
        },
        Expr::Case {
            operand,
            when_clauses,
            else_result,
        } => {
            let op = operand.map(|o| Box::new(fold_expr(*o)));
            let clauses: Vec<(Expr, Expr)> = when_clauses
                .into_iter()
                .map(|(w, t)| (fold_expr(w), fold_expr(t)))
                .collect();
            let el = else_result.map(|e| Box::new(fold_expr(*e)));

            // Searched CASE with constant boolean first WHEN clause.
            if op.is_none() {
                let mut remaining = Vec::new();
                for (w, t) in clauses {
                    match w {
                        Expr::Literal(Literal::Bool(true)) if remaining.is_empty() => return t,
                        Expr::Literal(Literal::Bool(false)) => continue,
                        other => remaining.push((other, t)),
                    }
                }
                if remaining.is_empty() {
                    return el
                        .map(|e| *e)
                        .unwrap_or(Expr::Literal(Literal::Null));
                }
                return Expr::Case {
                    operand: None,
                    when_clauses: remaining,
                    else_result: el,
                };
            }

            Expr::Case {
                operand: op,
                when_clauses: clauses,
                else_result: el,
            }
        }
        Expr::Cast {
            expr,
            data_type,
            try_cast,
        } => Expr::Cast {
            expr: Box::new(fold_expr(*expr)),
            data_type,
            try_cast,
        },
        Expr::Convert {
            data_type,
            expr,
            style,
            try_convert,
        } => Expr::Convert {
            data_type,
            expr: Box::new(fold_expr(*expr)),
            style: style.map(|s| Box::new(fold_expr(*s))),
            try_convert,
        },
        Expr::Function {
            name,
            distinct,
            args,
            over,
            within_group,
        } => Expr::Function {
            within_group,
            name,
            distinct,
            args: args
                .into_iter()
                .map(|a| match a {
                    FunctionArg::Star => FunctionArg::Star,
                    FunctionArg::Expr(e) => FunctionArg::Expr(fold_expr(e)),
                })
                .collect(),
            over,
        },
        Expr::Collate { expr, collation } => Expr::Collate {
            expr: Box::new(fold_expr(*expr)),
            collation,
        },
        other => other,
    }
}

fn eval_const_binary(l: &Literal, op: BinOp, r: &Literal) -> Option<Literal> {
    match (l, r) {
        (Literal::Int(a), Literal::Int(b)) => match op {
            BinOp::Add => a.checked_add(*b).map(Literal::Int),
            BinOp::Sub => a.checked_sub(*b).map(Literal::Int),
            BinOp::Mul => a.checked_mul(*b).map(Literal::Int),
            BinOp::Div => {
                if *b == 0 {
                    None
                } else {
                    a.checked_div(*b).map(Literal::Int)
                }
            }
            BinOp::Mod => {
                if *b == 0 {
                    None
                } else {
                    a.checked_rem(*b).map(Literal::Int)
                }
            }
            BinOp::BitAnd => Some(Literal::Int(a & b)),
            BinOp::BitOr => Some(Literal::Int(a | b)),
            BinOp::BitXor => Some(Literal::Int(a ^ b)),
            BinOp::Eq => Some(Literal::Bool(a == b)),
            BinOp::Ne => Some(Literal::Bool(a != b)),
            BinOp::Lt => Some(Literal::Bool(a < b)),
            BinOp::Le => Some(Literal::Bool(a <= b)),
            BinOp::Gt => Some(Literal::Bool(a > b)),
            BinOp::Ge => Some(Literal::Bool(a >= b)),
            _ => None,
        },
        (Literal::Float(a), Literal::Float(b)) => eval_float_binary(*a, op, *b),
        (Literal::Int(a), Literal::Float(b)) => eval_float_binary(*a as f64, op, *b),
        (Literal::Float(a), Literal::Int(b)) => eval_float_binary(*a, op, *b as f64),
        (Literal::Bool(a), Literal::Bool(b)) => match op {
            BinOp::And => Some(Literal::Bool(*a && *b)),
            BinOp::Or => Some(Literal::Bool(*a || *b)),
            BinOp::Eq => Some(Literal::Bool(a == b)),
            BinOp::Ne => Some(Literal::Bool(a != b)),
            _ => None,
        },
        (Literal::String(a), Literal::String(b)) => match op {
            BinOp::Add => Some(Literal::String(format!("{}{}", a, b))),
            BinOp::Eq => Some(Literal::Bool(a.eq_ignore_ascii_case(b))),
            BinOp::Ne => Some(Literal::Bool(!a.eq_ignore_ascii_case(b))),
            BinOp::Lt => Some(Literal::Bool(a.to_ascii_lowercase() < b.to_ascii_lowercase())),
            BinOp::Le => Some(Literal::Bool(a.to_ascii_lowercase() <= b.to_ascii_lowercase())),
            BinOp::Gt => Some(Literal::Bool(a.to_ascii_lowercase() > b.to_ascii_lowercase())),
            BinOp::Ge => Some(Literal::Bool(a.to_ascii_lowercase() >= b.to_ascii_lowercase())),
            _ => None,
        },
        (Literal::NString(a), Literal::NString(b)) => match op {
            BinOp::Add => Some(Literal::NString(format!("{}{}", a, b))),
            BinOp::Eq => Some(Literal::Bool(a.eq_ignore_ascii_case(b))),
            BinOp::Ne => Some(Literal::Bool(!a.eq_ignore_ascii_case(b))),
            _ => None,
        },
        _ => None,
    }
}

fn eval_float_binary(a: f64, op: BinOp, b: f64) -> Option<Literal> {
    match op {
        BinOp::Add => Some(Literal::Float(a + b)),
        BinOp::Sub => Some(Literal::Float(a - b)),
        BinOp::Mul => Some(Literal::Float(a * b)),
        BinOp::Div if b != 0.0 => Some(Literal::Float(a / b)),
        BinOp::Eq => Some(Literal::Bool(a == b)),
        BinOp::Ne => Some(Literal::Bool(a != b)),
        BinOp::Lt => Some(Literal::Bool(a < b)),
        BinOp::Le => Some(Literal::Bool(a <= b)),
        BinOp::Gt => Some(Literal::Bool(a > b)),
        BinOp::Ge => Some(Literal::Bool(a >= b)),
        _ => None,
    }
}

// ----------------------------------------------------------------------------
// Pass 2: Predicate Pushdown
// ----------------------------------------------------------------------------

/// Pushes `Filter` predicates down past `Project`, `Sort`, `Distinct`, and into `TableScan`
/// and appropriate `Join` inputs whenever column dependencies permit.
pub fn predicate_pushdown(plan: LogicalPlan) -> LogicalPlan {
    push_predicates(plan, Vec::new())
}

fn push_predicates(plan: LogicalPlan, mut pending: Vec<Expr>) -> LogicalPlan {
    match plan {
        LogicalPlan::Filter { input, predicate } => {
            let mut conjuncts = split_conjuncts(predicate);
            conjuncts.extend(pending);
            push_predicates(*input, conjuncts)
        }
        LogicalPlan::TableScan {
            schema,
            table,
            alias,
            projection,
            filter,
        } => {
            let mut all_preds = Vec::new();
            if let Some(existing) = filter {
                all_preds.extend(split_conjuncts(existing));
            }
            all_preds.extend(pending);
            LogicalPlan::TableScan {
                schema,
                table,
                alias,
                projection,
                filter: combine_conjuncts(all_preds),
            }
        }
        LogicalPlan::Project { input, items } => {
            if pending.is_empty() {
                return LogicalPlan::Project {
                    input: Box::new(push_predicates(*input, Vec::new())),
                    items,
                };
            }

            // Build alias -> underlying expression map for safe rewriting past Project.
            let mut alias_map: HashMap<String, Expr> = HashMap::new();
            let mut has_wildcard = false;
            for item in &items {
                match item {
                    SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => {
                        has_wildcard = true;
                    }
                    SelectItem::Expr { expr, alias } => {
                        if let Some(a) = alias {
                            alias_map.insert(a.to_ascii_lowercase(), expr.clone());
                        } else if let Expr::Identifier(id) = expr {
                            alias_map.insert(id.to_ascii_lowercase(), expr.clone());
                        } else if let Expr::CompoundIdentifier(parts) = expr {
                            if let Some(last) = parts.last() {
                                alias_map.insert(last.to_ascii_lowercase(), expr.clone());
                            }
                        }
                    }
                    SelectItem::VarAssign { .. } => {}
                }
            }

            let mut pushable = Vec::new();
            let mut remaining = Vec::new();
            for pred in pending {
                if let Some(rewritten) = rewrite_predicate_past_project(&pred, &alias_map, has_wildcard) {
                    pushable.push(rewritten);
                } else {
                    remaining.push(pred);
                }
            }

            let projected = LogicalPlan::Project {
                input: Box::new(push_predicates(*input, pushable)),
                items,
            };
            wrap_filter(projected, remaining)
        }
        LogicalPlan::Join {
            left,
            right,
            join_type,
            on,
        } => {
            let left_tables = collect_plan_table_names(&left);
            let right_tables = collect_plan_table_names(&right);

            // For Inner joins, also decompose `on` conjuncts so single-side predicates push down.
            let mut on_conjuncts = on.map(split_conjuncts).unwrap_or_default();
            if matches!(join_type, JoinType::Inner | JoinType::Cross) {
                pending.append(&mut on_conjuncts);
            }

            let mut push_left = Vec::new();
            let mut push_right = Vec::new();
            let mut stay_on = on_conjuncts;
            let mut stay_above = Vec::new();

            for pred in pending {
                let refs = collect_expr_col_refs(&pred);
                let (uses_left, uses_right, has_unqualified) =
                    classify_refs_against_sides(&refs, &left_tables, &right_tables);

                match join_type {
                    JoinType::Inner | JoinType::Cross => {
                        if !has_unqualified && uses_left && !uses_right {
                            push_left.push(pred);
                        } else if !has_unqualified && uses_right && !uses_left {
                            push_right.push(pred);
                        } else if !has_unqualified && !uses_left && !uses_right {
                            // Constant predicate: push to left side.
                            push_left.push(pred);
                        } else {
                            stay_on.push(pred);
                        }
                    }
                    JoinType::Left => {
                        if !has_unqualified && uses_left && !uses_right {
                            push_left.push(pred);
                        } else {
                            stay_above.push(pred);
                        }
                    }
                    JoinType::Right => {
                        if !has_unqualified && uses_right && !uses_left {
                            push_right.push(pred);
                        } else {
                            stay_above.push(pred);
                        }
                    }
                    JoinType::Full | JoinType::CrossApply | JoinType::OuterApply => {
                        stay_above.push(pred);
                    }
                }
            }

            let new_left = push_predicates(*left, push_left);
            let new_right = push_predicates(*right, push_right);
            let new_on = combine_conjuncts(stay_on);
            let new_join_type = if matches!(join_type, JoinType::Cross) && new_on.is_some() {
                JoinType::Inner
            } else {
                join_type
            };

            let joined = LogicalPlan::Join {
                left: Box::new(new_left),
                right: Box::new(new_right),
                join_type: new_join_type,
                on: new_on,
            };
            wrap_filter(joined, stay_above)
        }
        LogicalPlan::Sort { input, order_by } => LogicalPlan::Sort {
            input: Box::new(push_predicates(*input, pending)),
            order_by,
        },
        LogicalPlan::Distinct { input } => LogicalPlan::Distinct {
            input: Box::new(push_predicates(*input, pending)),
        },
        LogicalPlan::Aggregate {
            input,
            group_by,
            aggr_exprs,
            having,
        } => {
            // Do not push filters past Aggregate (they may reference aggregates); push any inner subtree.
            let agg = LogicalPlan::Aggregate {
                input: Box::new(push_predicates(*input, Vec::new())),
                group_by,
                aggr_exprs,
                having,
            };
            wrap_filter(agg, pending)
        }
        LogicalPlan::Window {
            input,
            window_exprs,
        } => {
            let win = LogicalPlan::Window {
                input: Box::new(push_predicates(*input, Vec::new())),
                window_exprs,
            };
            wrap_filter(win, pending)
        }
        LogicalPlan::Limit {
            input,
            offset,
            fetch,
            with_ties,
        } => {
            // Never push predicates below Limit (changes top-N result).
            let lim = LogicalPlan::Limit {
                input: Box::new(push_predicates(*input, Vec::new())),
                offset,
                fetch,
                with_ties,
            };
            wrap_filter(lim, pending)
        }
        LogicalPlan::SetOp {
            left,
            right,
            op,
            all,
        } => {
            let set_op = LogicalPlan::SetOp {
                left: Box::new(push_predicates(*left, Vec::new())),
                right: Box::new(push_predicates(*right, Vec::new())),
                op,
                all,
            };
            wrap_filter(set_op, pending)
        }
        LogicalPlan::Cte { name, plan, body } => LogicalPlan::Cte {
            name,
            plan: Box::new(push_predicates(*plan, Vec::new())),
            body: Box::new(push_predicates(*body, pending)),
        },
        other @ (LogicalPlan::SystemViewScan { .. }
        | LogicalPlan::Values(_)
        | LogicalPlan::EmptyRow) => wrap_filter(other, pending),
    }
}

fn wrap_filter(input: LogicalPlan, preds: Vec<Expr>) -> LogicalPlan {
    match combine_conjuncts(preds) {
        Some(predicate) => LogicalPlan::Filter {
            input: Box::new(input),
            predicate,
        },
        None => input,
    }
}

fn rewrite_predicate_past_project(
    expr: &Expr,
    alias_map: &HashMap<String, Expr>,
    has_wildcard: bool,
) -> Option<Expr> {
    match expr {
        Expr::Identifier(name) => {
            let lower = name.to_ascii_lowercase();
            if let Some(mapped) = alias_map.get(&lower) {
                if expr_has_aggr_or_window(mapped) {
                    return None;
                }
                Some(mapped.clone())
            } else if has_wildcard {
                Some(expr.clone())
            } else {
                // Column not mapped in Project; still pass through if Project didn't mask it
                Some(expr.clone())
            }
        }
        Expr::CompoundIdentifier(_) => Some(expr.clone()),
        Expr::Literal(_) | Expr::Variable(_) | Expr::Default => Some(expr.clone()),
        Expr::Unary { op, expr } => Some(Expr::Unary {
            op: *op,
            expr: Box::new(rewrite_predicate_past_project(expr, alias_map, has_wildcard)?),
        }),
        Expr::Binary { left, op, right } => Some(Expr::Binary {
            left: Box::new(rewrite_predicate_past_project(left, alias_map, has_wildcard)?),
            op: *op,
            right: Box::new(rewrite_predicate_past_project(right, alias_map, has_wildcard)?),
        }),
        Expr::IsNull { expr, negated } => Some(Expr::IsNull {
            expr: Box::new(rewrite_predicate_past_project(expr, alias_map, has_wildcard)?),
            negated: *negated,
        }),
        Expr::IsDistinctFrom {
            left,
            right,
            negated,
        } => Some(Expr::IsDistinctFrom {
            left: Box::new(rewrite_predicate_past_project(left, alias_map, has_wildcard)?),
            right: Box::new(rewrite_predicate_past_project(right, alias_map, has_wildcard)?),
            negated: *negated,
        }),
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => Some(Expr::Between {
            expr: Box::new(rewrite_predicate_past_project(expr, alias_map, has_wildcard)?),
            low: Box::new(rewrite_predicate_past_project(low, alias_map, has_wildcard)?),
            high: Box::new(rewrite_predicate_past_project(high, alias_map, has_wildcard)?),
            negated: *negated,
        }),
        Expr::InList {
            expr,
            list,
            negated,
        } => {
            let e = rewrite_predicate_past_project(expr, alias_map, has_wildcard)?;
            let mut new_list = Vec::with_capacity(list.len());
            for item in list {
                new_list.push(rewrite_predicate_past_project(item, alias_map, has_wildcard)?);
            }
            Some(Expr::InList {
                expr: Box::new(e),
                list: new_list,
                negated: *negated,
            })
        }
        Expr::Like {
            expr,
            pattern,
            escape,
            negated,
        } => Some(Expr::Like {
            expr: Box::new(rewrite_predicate_past_project(expr, alias_map, has_wildcard)?),
            pattern: Box::new(rewrite_predicate_past_project(pattern, alias_map, has_wildcard)?),
            escape: match escape {
                Some(esc) => Some(Box::new(rewrite_predicate_past_project(
                    esc,
                    alias_map,
                    has_wildcard,
                )?)),
                None => None,
            },
            negated: *negated,
        }),
        Expr::Cast {
            expr,
            data_type,
            try_cast,
        } => Some(Expr::Cast {
            expr: Box::new(rewrite_predicate_past_project(expr, alias_map, has_wildcard)?),
            data_type: data_type.clone(),
            try_cast: *try_cast,
        }),
        _ => None,
    }
}

fn expr_has_aggr_or_window(expr: &Expr) -> bool {
    let mut a = Vec::new();
    let mut w = Vec::new();
    collect_aggr_and_window_exprs(expr, &mut a, &mut w);
    !a.is_empty() || !w.is_empty()
}

// ----------------------------------------------------------------------------
// Pass 3: Projection Pushdown
// ----------------------------------------------------------------------------

/// Trims unused columns at `TableScan` leaves whenever the required column set is known.
pub fn projection_pushdown(plan: LogicalPlan) -> LogicalPlan {
    push_projections(plan, None)
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ColRef {
    qualifier: Option<String>,
    column: String,
}

fn push_projections(plan: LogicalPlan, required: Option<HashSet<ColRef>>) -> LogicalPlan {
    match plan {
        LogicalPlan::TableScan {
            schema,
            table,
            alias,
            projection,
            filter,
        } => {
            let Some(req) = required else {
                return LogicalPlan::TableScan {
                    schema,
                    table,
                    alias,
                    projection,
                    filter,
                };
            };

            let eff_lower = alias.as_deref().unwrap_or(&table).to_ascii_lowercase();
            let table_lower = table.to_ascii_lowercase();
            let mut cols: Vec<String> = Vec::new();
            let mut seen: HashSet<String> = HashSet::new();

            let mut add_col = |col_name: &str| {
                let lower = col_name.to_ascii_lowercase();
                if seen.insert(lower) {
                    cols.push(col_name.to_string());
                }
            };

            for r in &req {
                let matches = match &r.qualifier {
                    Some(q) => q == &eff_lower || q == &table_lower,
                    None => true,
                };
                if matches {
                    add_col(&r.column);
                }
            }

            if let Some(ref f) = filter {
                for r in collect_expr_col_refs(f) {
                    let matches = match &r.qualifier {
                        Some(q) => q == &eff_lower || q == &table_lower,
                        None => true,
                    };
                    if matches {
                        add_col(&r.column);
                    }
                }
            }

            cols.sort_by_key(|c| c.to_ascii_lowercase());
            let new_proj = if cols.is_empty() {
                projection
            } else {
                Some(cols)
            };

            LogicalPlan::TableScan {
                schema,
                table,
                alias,
                projection: new_proj,
                filter,
            }
        }
        LogicalPlan::Project { input, items } => {
            let mut has_wildcard = false;
            let mut needed = HashSet::new();
            for item in &items {
                match item {
                    SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => {
                        has_wildcard = true;
                    }
                    SelectItem::Expr { expr, .. } | SelectItem::VarAssign { expr, .. } => {
                        for r in collect_expr_col_refs(expr) {
                            needed.insert(r);
                        }
                    }
                }
            }
            let child_req = if has_wildcard { None } else { Some(needed) };
            LogicalPlan::Project {
                input: Box::new(push_projections(*input, child_req)),
                items,
            }
        }
        LogicalPlan::Filter { input, predicate } => {
            let child_req = required.map(|mut req| {
                for r in collect_expr_col_refs(&predicate) {
                    req.insert(r);
                }
                req
            });
            LogicalPlan::Filter {
                input: Box::new(push_projections(*input, child_req)),
                predicate,
            }
        }
        LogicalPlan::Join {
            left,
            right,
            join_type,
            on,
        } => {
            let child_req = required.map(|mut req| {
                if let Some(ref on_expr) = on {
                    for r in collect_expr_col_refs(on_expr) {
                        req.insert(r);
                    }
                }
                req
            });

            // Only prune individual join sides if all required columns are qualified;
            // if any unqualified column exists, conservatively avoid dropping a column from either side.
            let (left_req, right_req) = match child_req {
                Some(req) if req.iter().all(|r| r.qualifier.is_some()) => {
                    let lt = collect_plan_table_names(&left);
                    let rt = collect_plan_table_names(&right);
                    let lset: HashSet<ColRef> = req
                        .iter()
                        .filter(|r| r.qualifier.as_ref().is_some_and(|q| lt.contains(q)))
                        .cloned()
                        .collect();
                    let rset: HashSet<ColRef> = req
                        .iter()
                        .filter(|r| r.qualifier.as_ref().is_some_and(|q| rt.contains(q)))
                        .cloned()
                        .collect();
                    (
                        if lset.is_empty() { None } else { Some(lset) },
                        if rset.is_empty() { None } else { Some(rset) },
                    )
                }
                _ => (None, None),
            };

            LogicalPlan::Join {
                left: Box::new(push_projections(*left, left_req)),
                right: Box::new(push_projections(*right, right_req)),
                join_type,
                on,
            }
        }
        LogicalPlan::Aggregate {
            input,
            group_by,
            aggr_exprs,
            having,
        } => {
            let mut needed = HashSet::new();
            for e in &group_by {
                for r in collect_expr_col_refs(e) {
                    needed.insert(r);
                }
            }
            for e in &aggr_exprs {
                for r in collect_expr_col_refs(e) {
                    needed.insert(r);
                }
            }
            if let Some(ref h) = having {
                for r in collect_expr_col_refs(h) {
                    needed.insert(r);
                }
            }
            let child_req = (!needed.is_empty()).then_some(needed);
            LogicalPlan::Aggregate {
                input: Box::new(push_projections(*input, child_req)),
                group_by,
                aggr_exprs,
                having,
            }
        }
        LogicalPlan::Window {
            input,
            window_exprs,
        } => {
            let child_req = required.map(|mut req| {
                for e in &window_exprs {
                    for r in collect_expr_col_refs(e) {
                        req.insert(r);
                    }
                }
                req
            });
            LogicalPlan::Window {
                input: Box::new(push_projections(*input, child_req)),
                window_exprs,
            }
        }
        LogicalPlan::Sort { input, order_by } => {
            let child_req = required.map(|mut req| {
                for ob in &order_by {
                    for r in collect_expr_col_refs(&ob.expr) {
                        req.insert(r);
                    }
                }
                req
            });
            LogicalPlan::Sort {
                input: Box::new(push_projections(*input, child_req)),
                order_by,
            }
        }
        LogicalPlan::Limit {
            input,
            offset,
            fetch,
            with_ties,
        } => LogicalPlan::Limit {
            input: Box::new(push_projections(*input, required)),
            offset,
            fetch,
            with_ties,
        },
        LogicalPlan::Distinct { input } => LogicalPlan::Distinct {
            input: Box::new(push_projections(*input, required)),
        },
        LogicalPlan::SetOp {
            left,
            right,
            op,
            all,
        } => LogicalPlan::SetOp {
            left: Box::new(push_projections(*left, None)),
            right: Box::new(push_projections(*right, None)),
            op,
            all,
        },
        LogicalPlan::Cte { name, plan, body } => LogicalPlan::Cte {
            name,
            plan: Box::new(push_projections(*plan, None)),
            body: Box::new(push_projections(*body, required)),
        },
        other @ (LogicalPlan::SystemViewScan { .. }
        | LogicalPlan::Values(_)
        | LogicalPlan::EmptyRow) => other,
    }
}

// ----------------------------------------------------------------------------
// Pass 4: Cost-Guided Inner Join Reordering
// ----------------------------------------------------------------------------

/// Reorders contiguous `Inner` / `Cross` join subtrees so smaller relations (by estimated
/// cardinality from `stats`) are placed on the left (build) side first, avoiding cross products
/// whenever join predicates connect available tables.
pub fn join_reordering(plan: LogicalPlan, stats: &StatsRegistry) -> LogicalPlan {
    match plan {
        LogicalPlan::Join {
            join_type: JoinType::Inner | JoinType::Cross,
            ..
        } => {
            let mut relations = Vec::new();
            let mut predicates = Vec::new();
            flatten_inner_joins(plan, &mut relations, &mut predicates);

            // Recursively optimize each leaf relation first.
            let mut rels: Vec<(LogicalPlan, HashSet<String>, f64)> = relations
                .into_iter()
                .map(|r| {
                    let opt = join_reordering(r, stats);
                    let names = collect_plan_table_names(&opt);
                    let card = stats.estimate_cardinality(&opt);
                    (opt, names, card)
                })
                .collect();

            if rels.len() <= 1 {
                return rels.pop().map(|(p, _, _)| p).unwrap_or(LogicalPlan::EmptyRow);
            }

            // Pick the smallest-cardinality relation as the initial build side.
            let start_idx = rels
                .iter()
                .enumerate()
                .min_by(|(_, a), (_, b)| a.2.total_cmp(&b.2))
                .map(|(i, _)| i)
                .unwrap_or(0);

            let (mut current_plan, mut joined_tables, _) = rels.remove(start_idx);
            let mut remaining_preds = predicates;

            while !rels.is_empty() {
                // Prefer the smallest remaining relation that shares a predicate with `joined_tables`.
                let mut best_connected: Option<(usize, f64)> = None;
                let mut best_any: Option<(usize, f64)> = None;

                for (idx, (_, tbls, card)) in rels.iter().enumerate() {
                    let is_connected = remaining_preds.iter().any(|p| {
                        let refs = collect_expr_table_qualifiers(p);
                        !refs.is_empty()
                            && refs.iter().any(|q| joined_tables.contains(q))
                            && refs.iter().any(|q| tbls.contains(q))
                    });
                    if is_connected
                        && best_connected
                            .map(|(_, c)| *card < c)
                            .unwrap_or(true)
                    {
                        best_connected = Some((idx, *card));
                    }
                    if best_any.map(|(_, c)| *card < c).unwrap_or(true) {
                        best_any = Some((idx, *card));
                    }
                }

                let next_idx = best_connected
                    .or(best_any)
                    .map(|(i, _)| i)
                    .unwrap_or(0);
                let (next_plan, next_tables, _) = rels.remove(next_idx);
                joined_tables.extend(next_tables);

                let mut step_preds = Vec::new();
                let mut still_remaining = Vec::new();
                for p in remaining_preds {
                    let quals = collect_expr_table_qualifiers(&p);
                    if quals.iter().all(|q| joined_tables.contains(q)) {
                        step_preds.push(p);
                    } else {
                        still_remaining.push(p);
                    }
                }
                remaining_preds = still_remaining;

                let on = combine_conjuncts(step_preds);
                let join_type = if on.is_some() {
                    JoinType::Inner
                } else {
                    JoinType::Cross
                };
                current_plan = LogicalPlan::Join {
                    left: Box::new(current_plan),
                    right: Box::new(next_plan),
                    join_type,
                    on,
                };
            }

            // Attach any remaining unqualified predicates on top as a Filter.
            wrap_filter(current_plan, remaining_preds)
        }
        LogicalPlan::Join {
            left,
            right,
            join_type,
            on,
        } => LogicalPlan::Join {
            left: Box::new(join_reordering(*left, stats)),
            right: Box::new(join_reordering(*right, stats)),
            join_type,
            on,
        },
        LogicalPlan::Filter { input, predicate } => LogicalPlan::Filter {
            input: Box::new(join_reordering(*input, stats)),
            predicate,
        },
        LogicalPlan::Project { input, items } => LogicalPlan::Project {
            input: Box::new(join_reordering(*input, stats)),
            items,
        },
        LogicalPlan::Aggregate {
            input,
            group_by,
            aggr_exprs,
            having,
        } => LogicalPlan::Aggregate {
            input: Box::new(join_reordering(*input, stats)),
            group_by,
            aggr_exprs,
            having,
        },
        LogicalPlan::Window {
            input,
            window_exprs,
        } => LogicalPlan::Window {
            input: Box::new(join_reordering(*input, stats)),
            window_exprs,
        },
        LogicalPlan::Sort { input, order_by } => LogicalPlan::Sort {
            input: Box::new(join_reordering(*input, stats)),
            order_by,
        },
        LogicalPlan::Limit {
            input,
            offset,
            fetch,
            with_ties,
        } => LogicalPlan::Limit {
            input: Box::new(join_reordering(*input, stats)),
            offset,
            fetch,
            with_ties,
        },
        LogicalPlan::Distinct { input } => LogicalPlan::Distinct {
            input: Box::new(join_reordering(*input, stats)),
        },
        LogicalPlan::SetOp {
            left,
            right,
            op,
            all,
        } => LogicalPlan::SetOp {
            left: Box::new(join_reordering(*left, stats)),
            right: Box::new(join_reordering(*right, stats)),
            op,
            all,
        },
        LogicalPlan::Cte { name, plan, body } => LogicalPlan::Cte {
            name,
            plan: Box::new(join_reordering(*plan, stats)),
            body: Box::new(join_reordering(*body, stats)),
        },
        other => other,
    }
}

fn flatten_inner_joins(
    plan: LogicalPlan,
    relations: &mut Vec<LogicalPlan>,
    predicates: &mut Vec<Expr>,
) {
    match plan {
        LogicalPlan::Join {
            left,
            right,
            join_type: JoinType::Inner | JoinType::Cross,
            on,
        } => {
            if let Some(on_expr) = on {
                predicates.extend(split_conjuncts(on_expr));
            }
            flatten_inner_joins(*left, relations, predicates);
            flatten_inner_joins(*right, relations, predicates);
        }
        other => relations.push(other),
    }
}

// ============================================================================
// Shared Expression / Plan Analysis Utilities
// ============================================================================

pub(crate) fn split_conjuncts(expr: Expr) -> Vec<Expr> {
    match expr {
        Expr::Binary {
            left,
            op: BinOp::And,
            right,
        } => {
            let mut out = split_conjuncts(*left);
            out.extend(split_conjuncts(*right));
            out
        }
        other => vec![other],
    }
}

pub(crate) fn combine_conjuncts(preds: Vec<Expr>) -> Option<Expr> {
    preds.into_iter().reduce(|acc, e| Expr::Binary {
        left: Box::new(acc),
        op: BinOp::And,
        right: Box::new(e),
    })
}

pub(crate) fn collect_plan_table_names(plan: &LogicalPlan) -> HashSet<String> {
    let mut out = HashSet::new();
    collect_plan_tables_rec(plan, &mut out);
    out
}

fn collect_plan_tables_rec(plan: &LogicalPlan, out: &mut HashSet<String>) {
    match plan {
        LogicalPlan::TableScan { table, alias, .. } => {
            if let Some(a) = alias {
                out.insert(a.to_ascii_lowercase());
            } else {
                out.insert(table.to_ascii_lowercase());
            }
        }
        LogicalPlan::SystemViewScan { view, .. } => {
            out.insert(view.to_ascii_lowercase());
        }
        LogicalPlan::Filter { input, .. }
        | LogicalPlan::Project { input, .. }
        | LogicalPlan::Aggregate { input, .. }
        | LogicalPlan::Window { input, .. }
        | LogicalPlan::Sort { input, .. }
        | LogicalPlan::Limit { input, .. }
        | LogicalPlan::Distinct { input } => collect_plan_tables_rec(input, out),
        LogicalPlan::Join { left, right, .. } | LogicalPlan::SetOp { left, right, .. } => {
            collect_plan_tables_rec(left, out);
            collect_plan_tables_rec(right, out);
        }
        LogicalPlan::Cte { body, .. } => collect_plan_tables_rec(body, out),
        LogicalPlan::Values(_) | LogicalPlan::EmptyRow => {}
    }
}

fn collect_expr_col_refs(expr: &Expr) -> Vec<ColRef> {
    let mut out = Vec::new();
    collect_expr_col_refs_rec(expr, &mut out);
    out
}

fn collect_expr_col_refs_rec(expr: &Expr, out: &mut Vec<ColRef>) {
    match expr {
        Expr::Identifier(name) => out.push(ColRef {
            qualifier: None,
            column: name.clone(),
        }),
        Expr::CompoundIdentifier(parts) if parts.len() >= 2 => {
            let qual = parts[parts.len() - 2].to_ascii_lowercase();
            let col = parts[parts.len() - 1].clone();
            out.push(ColRef {
                qualifier: Some(qual),
                column: col,
            });
        }
        Expr::CompoundIdentifier(parts) if parts.len() == 1 => out.push(ColRef {
            qualifier: None,
            column: parts[0].clone(),
        }),
        Expr::Unary { expr, .. }
        | Expr::IsNull { expr, .. }
        | Expr::Cast { expr, .. }
        | Expr::Collate { expr, .. } => collect_expr_col_refs_rec(expr, out),
        Expr::Convert { expr, style, .. } => {
            collect_expr_col_refs_rec(expr, out);
            if let Some(st) = style {
                collect_expr_col_refs_rec(st, out);
            }
        }
        Expr::Binary { left, right, .. } | Expr::IsDistinctFrom { left, right, .. } => {
            collect_expr_col_refs_rec(left, out);
            collect_expr_col_refs_rec(right, out);
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            collect_expr_col_refs_rec(expr, out);
            collect_expr_col_refs_rec(low, out);
            collect_expr_col_refs_rec(high, out);
        }
        Expr::Like {
            expr,
            pattern,
            escape,
            ..
        } => {
            collect_expr_col_refs_rec(expr, out);
            collect_expr_col_refs_rec(pattern, out);
            if let Some(esc) = escape {
                collect_expr_col_refs_rec(esc, out);
            }
        }
        Expr::InList { expr, list, .. } => {
            collect_expr_col_refs_rec(expr, out);
            for item in list {
                collect_expr_col_refs_rec(item, out);
            }
        }
        Expr::InSubquery { expr, .. } | Expr::QuantifiedCompare { left: expr, .. } => {
            collect_expr_col_refs_rec(expr, out);
        }
        Expr::Case {
            operand,
            when_clauses,
            else_result,
        } => {
            if let Some(op) = operand {
                collect_expr_col_refs_rec(op, out);
            }
            for (c, t) in when_clauses {
                collect_expr_col_refs_rec(c, out);
                collect_expr_col_refs_rec(t, out);
            }
            if let Some(el) = else_result {
                collect_expr_col_refs_rec(el, out);
            }
        }
        Expr::Function { args, over, .. } => {
            for a in args {
                if let FunctionArg::Expr(e) = a {
                    collect_expr_col_refs_rec(e, out);
                }
            }
            if let Some(win) = over {
                for p in &win.partition_by {
                    collect_expr_col_refs_rec(p, out);
                }
                for ob in &win.order_by {
                    collect_expr_col_refs_rec(&ob.expr, out);
                }
            }
        }
        _ => {}
    }
}

pub(crate) fn collect_expr_table_qualifiers(expr: &Expr) -> HashSet<String> {
    collect_expr_col_refs(expr)
        .into_iter()
        .filter_map(|r| r.qualifier)
        .collect()
}

fn classify_refs_against_sides(
    refs: &[ColRef],
    left_tables: &HashSet<String>,
    right_tables: &HashSet<String>,
) -> (bool, bool, bool) {
    let mut uses_left = false;
    let mut uses_right = false;
    let mut has_unqualified = false;
    for r in refs {
        match &r.qualifier {
            Some(q) => {
                if left_tables.contains(q) {
                    uses_left = true;
                }
                if right_tables.contains(q) {
                    uses_right = true;
                }
                if !left_tables.contains(q) && !right_tables.contains(q) {
                    has_unqualified = true;
                }
            }
            None => has_unqualified = true,
        }
    }
    (uses_left, uses_right, has_unqualified)
}
