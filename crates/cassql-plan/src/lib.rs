pub mod logical;
pub mod physical;

pub use cassql_sql_bind::{BindContext, Binder, BoundColumn, BoundTableRef};
pub use logical::{
    constant_folding, fold_expr, join_reordering, predicate_pushdown, projection_pushdown,
    LogicalPlan, LogicalPlanner, Optimizer,
};
pub use physical::{
    explain_text, explain_text_with_cost, normalize_sql, plan_cache_key, CachedPlan, CostEstimate,
    PhysicalPlan, PhysicalPlanner, PlanCache, PlanCacheMetrics, StatsRegistry, TableStats,
};
