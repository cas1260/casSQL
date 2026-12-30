use super::*;
use std::hash::{DefaultHasher, Hash, Hasher};

const MAX_SQL: usize = 4 * 1024;
const MAX_BATCH: usize = 64 * 1024;
const MAX_QUERIES: usize = 4096;
const MAX_PLANS: usize = 8192;
const MAX_STATS: usize = 32768;
const DAY_MS: i64 = 86_400_000;
const MAX_CANDIDATES: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) enum Access {
    Executor,
    Scan { table: String, #[serde(default)] object_id: i32 },
    Seek { index: String, table: String, #[serde(default)] object_id: i32 },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct Data {
    next_id: i64,
    pub(super) queries: Vec<QueryEntry>,
    pub(super) plans: Vec<Plan>,
    pub(super) stats: Vec<Stats>,
    pub(super) intervals: Vec<Interval>,
    #[serde(skip)]
    candidates: Vec<Candidate>,
}

#[derive(Debug, Clone)]
struct Candidate {
    key: u64,
    first: i64,
    count: i32,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(data: &mut Data, options: &Options, first: i64, text: String) {
        let sample = Sample { text, object: 0, id: 7, created: 1, compatibility: 170, epoch: 0, capture_allowed: true,
            first, start: Instant::now(), observation: None };
        assert!(data.record(options, sample, Access::Executor, 0, 100, 1));
    }

    #[test]
    fn limpeza_por_idade_preserva_as_referencias() {
        let options = Options { stale_query_threshold_days: 1, capture_mode: 1, ..Options::default() };
        let mut data = Data::default();
        record(&mut data, &options, DAY_MS, "SELECT 1".into());
        record(&mut data, &options, 3 * DAY_MS, "SELECT 2".into());
        assert_eq!(data.queries.len(), 1);
        assert_eq!(data.queries[0].text, "SELECT 2");
        assert_eq!(data.plans[0].query, data.queries[0].id);
        assert_eq!(data.stats[0].plan, data.plans[0].id);
        assert_eq!(data.stats[0].interval, data.intervals[0].id);
    }

    #[test]
    fn limpeza_por_tamanho_remove_os_mais_antigos() {
        let mut options = Options { max_storage_size_mb: 1, size_based_cleanup: true, capture_mode: 1, ..Options::default() };
        let mut data = Data::default();
        for i in 0..100 { record(&mut data, &options, i, format!("SELECT {i} AS [{}]", "x".repeat(2500))); }
        assert!(data.estimated_size() < Data::limit(&options));
        assert!(data.queries.len() < 100);
        assert!(data.queries.iter().any(|query| query.text.starts_with("SELECT 99 AS")));
        options.size_based_cleanup = false;
        options.max_storage_size_mb = 0;
        assert!(!data.cleanup(&options, 100));
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct QueryEntry {
    pub(super) id: i64,
    pub(super) text: String,
    pub(super) object: i32,
    pub(super) first: i64,
    pub(super) last: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Plan {
    pub(super) id: i64,
    pub(super) query: i64,
    pub(super) access: Access,
    pub(super) compatibility: u8,
    pub(super) first: i64,
    pub(super) last: i64,
    #[serde(default)]
    pub(super) forced: bool,
    #[serde(default)]
    pub(super) failure_count: i64,
    #[serde(default)]
    pub(super) failure_reason: i32,
    #[serde(default)]
    pub(super) disable_optimized: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Interval {
    pub(super) id: i64,
    pub(super) start: i64,
    pub(super) end: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Stats {
    pub(super) id: i64,
    pub(super) plan: i64,
    pub(super) interval: i64,
    pub(super) kind: i8,
    pub(super) first: i64,
    pub(super) last: i64,
    pub(super) count: i64,
    pub(super) duration: Metric,
    pub(super) rows: Metric,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct Metric {
    pub(super) last: i64,
    pub(super) min: i64,
    pub(super) max: i64,
    pub(super) mean: f64,
    pub(super) m2: f64,
}

impl Metric {
    fn add(&mut self, value: i64, n: i64) {
        self.last = value;
        if n == 1 { self.min = value; self.max = value; }
        self.min = self.min.min(value);
        self.max = self.max.max(value);
        let delta = value as f64 - self.mean;
        self.mean += delta / n as f64;
        self.m2 += delta * (value as f64 - self.mean);
    }
}

#[derive(Debug, Clone)]
pub struct Observation {
    pub(crate) target: usize,
    pub(crate) access: Access,
    pub(crate) base: Option<Access>,
    pub(crate) forced: Option<(i64, Access)>,
    pub(crate) failure: i32,
}

pub(crate) struct Sample {
    text: String,
    object: i32,
    id: i32,
    created: i64,
    compatibility: u8,
    epoch: u64,
    capture_allowed: bool,
    first: i64,
    start: Instant,
    pub(crate) observation: Option<Observation>,
}

impl Data {
    pub(super) fn valid(&self) -> bool {
        self.queries.len() <= MAX_QUERIES && self.plans.len() <= MAX_PLANS && self.stats.len() <= MAX_STATS
            && self.intervals.len() <= MAX_STATS && (0..i64::MAX - 1_000_000).contains(&self.next_id)
            && self.queries.iter().all(|q| q.text.len() <= MAX_SQL && (1..=self.next_id).contains(&q.id))
            && self.plans.iter().all(|p| (1..=self.next_id).contains(&p.id) && (1..=self.next_id).contains(&p.query))
            && self.intervals.iter().all(|i| (1..=self.next_id).contains(&i.id) && i.start < i.end)
            && self.stats.iter().all(|s| (1..=self.next_id).contains(&s.id) && s.count > 0 && matches!(s.kind, 0 | 3 | 4))
    }

    fn id(&mut self) -> i64 {
        self.next_id += 1;
        self.next_id
    }

    fn estimated_size(&self) -> u64 {
        // Orçamento conservador para texto JSON, entradas e capacidade reservada dos vetores.
        let sql: usize = self.queries.iter().map(|query| query.text.len() * 6 + 256).sum();
        let plans: usize = self.plans.iter().map(|plan| match &plan.access {
            Access::Seek { index, table, .. } => (index.len() + table.len()) * 6 + 512,
            Access::Scan { table, .. } => table.len() * 6 + 512,
            _ => 512,
        }).sum();
        (sql + plans + self.stats.len() * 640 + self.intervals.len() * 192) as u64
    }

    fn limit(options: &Options) -> u64 {
        (options.max_storage_size_mb.max(0) as u64 * 1024 * 1024).min(MAX_FILE)
    }

    pub(super) fn readonly_reason(&self, options: &Options) -> i32 {
        let limit = Self::limit(options);
        if !options.size_based_cleanup && limit > 0 && self.estimated_size() >= limit { 65_536 } else { 0 }
    }

    pub(super) fn prune(&mut self, query: i64) {
        let plans: HashSet<_> = self.plans.iter().filter(|plan| plan.query == query).map(|plan| plan.id).collect();
        self.queries.retain(|item| item.id != query);
        self.plans.retain(|plan| plan.query != query);
        self.stats.retain(|stats| !plans.contains(&stats.plan));
        self.prune_intervals();
    }

    pub(super) fn prune_intervals(&mut self) {
        let used: HashSet<_> = self.stats.iter().map(|stats| stats.interval).collect();
        self.intervals.retain(|interval| used.contains(&interval.id));
    }

    fn release_oldest(&mut self, options: &Options) -> bool {
        if !options.size_based_cleanup { return false; }
        let forced: HashSet<_> = self.plans.iter().filter(|plan| plan.forced).map(|plan| plan.query).collect();
        let Some(oldest) = self.queries.iter().filter(|query| !forced.contains(&query.id)).min_by_key(|query| query.last) else { return false; };
        self.prune(oldest.id);
        true
    }

    pub(super) fn cleanup(&mut self, options: &Options, now: i64) -> bool {
        let before = (self.queries.len(), self.stats.len());
        if options.stale_query_threshold_days > 0 {
            let cutoff = now - i64::from(options.stale_query_threshold_days) * DAY_MS;
            let forced: HashSet<_> = self.plans.iter().filter(|plan| plan.forced).map(|plan| plan.query).collect();
            let expired: Vec<_> = self.queries.iter().filter(|query| query.last < cutoff && !forced.contains(&query.id)).map(|query| query.id).collect();
            for id in expired { self.prune(id); }
            self.stats.retain(|stats| stats.last >= cutoff);
            if self.stats.len() != before.1 { self.prune_intervals(); }
        }
        let limit = Self::limit(options);
        if options.size_based_cleanup && limit > 0 && self.estimated_size() >= limit {
            while self.estimated_size() > limit * 4 / 5 {
                if !self.release_oldest(options) { break; }
            }
        }
        before != (self.queries.len(), self.stats.len())
    }

    fn record(&mut self, opts: &Options, sample: Sample, access: Access, kind: i8, elapsed: i64, rows: i64) -> bool {
        if self.readonly_reason(opts) != 0 {
            return false;
        }
        if (self.queries.len() >= MAX_QUERIES || self.plans.len() >= MAX_PLANS || self.stats.len() >= MAX_STATS)
            && !self.release_oldest(opts) { return false; }
        let query = if let Some(query) = self.queries.iter_mut().find(|q| q.object == sample.object && q.text == sample.text) {
            query.last = sample.first;
            query.id
        } else {
            if !self.admit(opts, &sample) { return false; }
            let id = self.id();
            self.queries.push(QueryEntry { id, text: sample.text, object: sample.object, first: sample.first, last: sample.first });
            id
        };
        let plan = if let Some(plan) = self.plans.iter_mut().find(|p| p.query == query && p.access == access && p.compatibility == sample.compatibility) {
            plan.last = sample.first;
            plan.id
        } else {
            if opts.max_plans_per_query > 0 && self.plans.iter().filter(|plan| plan.query == query).count() >= opts.max_plans_per_query as usize {
                return true;
            }
            let id = self.id();
            self.plans.push(Plan { id, query, access, compatibility: sample.compatibility, first: sample.first, last: sample.first,
                forced: false, failure_count: 0, failure_reason: 0, disable_optimized: false });
            id
        };
        let width = i64::from(opts.interval_length_minutes) * 60_000;
        let end = sample.first.div_euclid(width) * width + width;
        let start = end - width;
        let interval = if let Some(interval) = self.intervals.iter().find(|i| i.start == start && i.end == end) {
            interval.id
        } else {
            let id = self.id();
            self.intervals.push(Interval { id, start, end });
            id
        };
        let pos = self.stats.iter().position(|s| s.plan == plan && s.interval == interval && s.kind == kind).unwrap_or_else(|| {
            let id = self.id();
            self.stats.push(Stats { id, plan, interval, kind, first: sample.first, last: sample.first, count: 0, rows: Metric::default(), duration: Metric::default() });
            self.stats.len() - 1
        });
        let stats = &mut self.stats[pos];
        stats.first = stats.first.min(sample.first);
        stats.last = stats.last.max(sample.first);
        stats.count = stats.count.saturating_add(1);
        stats.duration.add(elapsed, stats.count);
        stats.rows.add(rows, stats.count);
        self.cleanup(opts, sample.first);
        true
    }

    fn admit(&mut self, opts: &Options, sample: &Sample) -> bool {
        // ponytail: sem instrumentação de CPU, AUTO/CUSTOM só usam frequência e janela; nunca usam duração como CPU.
        let (count, hours) = match opts.capture_mode {
            2 => (30, 24),
            4 => (opts.policy_execution_count, opts.policy_stale_hours),
            _ => return true,
        };
        if count <= 1 { return true; }
        let cutoff = sample.first - i64::from(hours) * 3_600_000;
        self.candidates.retain(|candidate| candidate.first >= cutoff);
        let key = digest(&(sample.object, &sample.text));
        if let Some(pos) = self.candidates.iter().position(|candidate| candidate.key == key) {
            self.candidates[pos].count += 1;
            if self.candidates[pos].count >= count {
                self.candidates.swap_remove(pos);
                return true;
            }
        } else {
            if self.candidates.len() == MAX_CANDIDATES { self.candidates.remove(0); }
            self.candidates.push(Candidate { key, first: sample.first, count: 1 });
        }
        false
    }
}

fn digest(value: &impl Hash) -> u64 {
    let mut state = DefaultHasher::new();
    value.hash(&mut state);
    state.finish()
}

pub(super) fn hash(value: &impl Hash) -> SqlValue {
    SqlValue::Bytes(digest(value).to_be_bytes().to_vec())
}

fn forbidden(word: &str) -> bool {
    let word = word.trim_start_matches('@').to_ascii_lowercase();
    word.starts_with("sp_query_store_") || word.contains("password") || word.contains("credential") || word.contains("secret")
        || matches!(word.as_str(), "login" | "key" | "certificate" | "encryption" | "openrowset" | "openquery" | "opendatasource"
            | "sp_addlogin" | "sp_addlinkedsrvlogin" | "sp_setapprole" | "sp_addapprole" | "sp_adduser" | "sp_addlinkedserver"
            | "sp_changedbowner" | "sp_update_jobstep" | "sp_add_jobstep" | "sp_add_agent_parameter")
}

fn tokens(sql: &str) -> Option<Vec<cassql_sql_lexer::SpannedToken>> {
    use cassql_sql_lexer::Token;
    let tokens = cassql_sql_lexer::tokenize_spanned(sql).ok()?;
    (!tokens.iter().any(|item| match &item.token {
        Token::Ident(word) | Token::QuotedIdent(word) => forbidden(word),
        Token::StringLit(word) | Token::NStringLit(word) => {
            // Lotes passados a EXEC e sp_executesql podem estar em literais, inclusive com identificadores delimitados.
            word.split(|c: char| !c.is_alphanumeric() && c != '_').any(forbidden)
        }
        token => token.keyword_str().is_some_and(forbidden),
    })).then_some(tokens)
}

fn safe_text(sql: &str, stmt: &Statement) -> Option<String> {
    use cassql_sql_lexer::Token;
    if sql.len() > MAX_BATCH { return None; }
    let fragment = cassql_sql_parser::query_store_statement_text(sql, tokens(sql)?, stmt)?;
    if fragment.len() > MAX_SQL { return None; }
    let chars: Vec<_> = fragment.chars().collect();
    let mut text = String::with_capacity(fragment.len());
    let mut last = 0;
    for part in tokens(&fragment)? {
        if matches!(part.token, Token::Eof) { break; }
        let start = part.span.offset;
        let end = start + part.span.len;
        if start > last { text.push(' '); }
        match &part.token {
            // Literais podem carregar credenciais, inclusive dentro de SQL dinâmico. Comentários nunca entram.
            Token::StringLit(_) => text.push_str("'?'"),
            Token::NStringLit(_) => text.push_str("N'?'"),
            Token::HexLit(_) => text.push_str("0x00"),
            Token::QuotedIdent(_) if chars.get(start) == Some(&'"') => text.push_str("[?]"),
            _ => text.extend(chars.get(start..end)?),
        }
        last = end;
    }
    Some(text)
}

impl QueryStore {
    pub(crate) fn begin(&self, engine: &Engine, session: &SessionState, stmt: &Statement, sql: Option<&str>) -> Option<Sample> {
        if !self.active.load(Ordering::Relaxed) || session.clr_context_depth != 0 || session.function_depth != 0 || session.trigger_depth != 0
            || cassql_core::det::is_active() || cassql_core::det::is_local_query()
            || !matches!(stmt, Statement::Query(_) | Statement::Insert { .. } | Statement::Update { .. } | Statement::Delete { .. } | Statement::Merge { .. }) {
            return None;
        }
        let sql = sql?;
        let (id, created, compatibility, capture_allowed, mut observation) = {
            let cat = engine.catalog.try_lock().ok()?;
            let db = cat.get_database(&session.current_db)?;
            if db.state != DatabaseState::Online { return None; }
            let observation = match stmt {
                Statement::Query(q) => query::simple_view(q).and_then(|(sel, name)| {
                    let (database, schema, table) = crate::eval::resolve_object_with_synonym(&cat, &db.name, name);
                    let table = cat.get_table_in_db(&database, &schema, &table).filter(|table| !table.internal)?;
                    Some(Observation { target: sel.from.as_ptr() as usize, access: Access::Executor, forced: None, failure: 0,
                        base: Some(Access::Scan { table: table.storage_key.clone(), object_id: table.object_id }) })
                }),
                Statement::Insert { source: InsertSource::Exec(_), .. } => return None,
                _ => None,
            };
            (db.database_id, db.created_at_ms, db.compatibility_level, !db.is_read_only && db.user_access != "SINGLE_USER", observation)
        };
        let stores = self.shared.stores.lock().ok()?;
        let store = stores.get(&id)?;
        if store.created_at_ms != created || !store.enabled() || store.changing { return None; }
        let capture_allowed = capture_allowed && !store.options.read_only && store.options.capture_mode != 3;
        if !capture_allowed && !store.data.plans.iter().any(|plan| plan.forced) { return None; }
        let epoch = store.epoch;
        drop(stores);
        let text = safe_text(sql, stmt)?;
        let lower = text.to_ascii_lowercase();
        if lower.contains("query_store_") || lower.contains("database_query_store_options") { return None; }
        let object = session.proc_stack.last().map_or(0, |(id, _)| *id);
        let stores = self.shared.stores.lock().ok()?;
        let store = stores.get(&id).filter(|store| store.epoch == epoch && store.created_at_ms == created && !store.changing)?;
        if let Some(plan) = store.data.queries.iter().find(|q| q.text == text && q.object == object)
            .and_then(|query| store.data.plans.iter().find(|plan| plan.query == query.id && plan.forced)) {
            let state = observation.get_or_insert(Observation { target: 0, access: Access::Executor, base: None, forced: None, failure: 0 });
            state.forced = Some((plan.id, plan.access.clone()));
            state.failure = 8698;
        } else if !capture_allowed { return None; }
        Some(Sample { text, object, id, created, compatibility, epoch, capture_allowed,
            first: Utc::now().timestamp_millis(), start: Instant::now(), observation })
    }

    pub(crate) fn finish(&self, sample: Sample, observation: Option<Observation>, result: &CasResult<()>, rows: i64) {
        let elapsed = sample.start.elapsed().as_micros().min(i64::MAX as u128) as i64;
        let kind = match result {
            Ok(()) => 0,
            Err(error) if matches!(classify_error(error).0, 596 | 3617) => 3,
            Err(_) => 4,
        };
        let Ok(mut stores) = self.shared.stores.lock() else { return; };
        let estimated = stores.values().map(|store| store.data.estimated_size()).sum::<u64>();
        let Some(store) = stores.get_mut(&sample.id) else { return; };
        if store.created_at_ms != sample.created || store.epoch != sample.epoch || !store.enabled() || store.changing { return; }
        if let Some(observation) = &observation {
            if let Some((id, _)) = observation.forced.as_ref().filter(|_| observation.failure != 0) {
                if let Some(plan) = store.data.plans.iter_mut().find(|plan| plan.id == *id && plan.forced) {
                    plan.failure_count = plan.failure_count.saturating_add(1);
                    plan.failure_reason = observation.failure;
                    store.dirty = true;
                }
            }
        }
        if !sample.capture_allowed || store.options.read_only || store.options.capture_mode == 3 { return; }
        if estimated.saturating_add(32_768) > MAX_FILE {
            store.dirty |= store.data.release_oldest(&store.options);
            return;
        }
        let access = observation.map_or(Access::Executor, |o| o.access);
        store.dirty |= store.data.record(&store.options, sample, access, kind, elapsed, if kind == 0 { rows } else { 0 });
    }
}
