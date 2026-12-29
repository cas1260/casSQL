use crate::page::RowId;
use cassql_core::{CasError, CasResult};
use cassql_types::{collation::fold_char, SqlValue};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

pub const DEFAULT_BTREE_ORDER: usize = 16;

/// RT: texto "v1, v2" da chave duplicada (mensagem 2601/2627 do SQL Server).
fn dup_key_text(key: &[SqlValue]) -> String {
    key.iter()
        .map(|v| if v.is_null() { "<NULL>".to_string() } else { v.to_string_repr() })
        .collect::<Vec<_>>()
        .join(", ")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum IndexKind {
    Clustered,
    Nonclustered,
    Unique,
    Filtered,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexMeta {
    pub name: String,
    pub table: String,
    pub columns: Vec<String>,
    pub column_indices: Vec<usize>,
    pub kind: IndexKind,
    pub unique: bool,
    pub filter_predicate: Option<String>,
}

impl IndexMeta {
    pub fn new(
        name: impl Into<String>,
        table: impl Into<String>,
        columns: Vec<String>,
        column_indices: Vec<usize>,
        kind: IndexKind,
    ) -> Self {
        let unique = matches!(kind, IndexKind::Unique);
        Self {
            name: name.into(),
            table: table.into(),
            columns,
            column_indices,
            kind,
            unique,
            filter_predicate: None,
        }
    }

    pub fn is_unique(&self) -> bool {
        self.unique || matches!(self.kind, IndexKind::Unique)
    }

    /// Mesma tabela, mesmas colunas e mesma unicidade. O nome da coluna não conta: renomeá-la não muda o conteúdo do índice.
    pub fn same_definition(&self, other: &Self) -> bool {
        self.table == other.table && self.column_indices == other.column_indices && self.is_unique() == other.is_unique()
    }
}

fn encode_escaped_bytes(bytes: &[u8], out: &mut Vec<u8>) {
    for &b in bytes {
        if b == 0x00 {
            out.push(0x00);
            out.push(0xFF);
        } else {
            out.push(b);
        }
    }
    out.push(0x00);
    out.push(0x00);
}

fn encode_f64_sortable(v: f64) -> [u8; 8] {
    if v.is_nan() {
        return u64::MAX.to_be_bytes();
    }
    let norm = if v == 0.0 { 0.0f64 } else { v };
    let bits = norm.to_bits();
    let ordered = if (bits >> 63) == 0 {
        bits ^ (1u64 << 63)
    } else {
        !bits
    };
    ordered.to_be_bytes()
}

/// Deterministically encodes a single `SqlValue` into a prefix-free, lexicographically sortable byte sequence.
pub fn encode_sql_value(val: &SqlValue, out: &mut Vec<u8>) {
    match val {
        SqlValue::Null => {
            out.push(0x00);
        }
        SqlValue::Bool(b) => {
            out.push(0x01);
            out.push(if *b { 0x01 } else { 0x00 });
        }
        SqlValue::I8(v) => {
            out.push(0x02);
            let ordered = (*v as u8 as i64 as u64) ^ (1u64 << 63);
            out.extend_from_slice(&ordered.to_be_bytes());
        }
        SqlValue::I16(v) => {
            out.push(0x02);
            let ordered = (*v as i64 as u64) ^ (1u64 << 63);
            out.extend_from_slice(&ordered.to_be_bytes());
        }
        SqlValue::I32(v) => {
            out.push(0x02);
            let ordered = (*v as i64 as u64) ^ (1u64 << 63);
            out.extend_from_slice(&ordered.to_be_bytes());
        }
        SqlValue::I64(v) => {
            out.push(0x02);
            let ordered = (*v as u64) ^ (1u64 << 63);
            out.extend_from_slice(&ordered.to_be_bytes());
        }
        SqlValue::F32(v) => {
            out.push(0x03);
            out.extend_from_slice(&encode_f64_sortable(*v as f64));
        }
        SqlValue::F64(v) => {
            out.push(0x03);
            out.extend_from_slice(&encode_f64_sortable(*v));
        }
        SqlValue::Decimal { value, scale } => {
            out.push(0x04);
            if *value == 0 {
                out.push(0x01);
                return;
            }
            let is_neg = *value < 0;
            let abs = value.unsigned_abs();
            let digits = abs.to_string();
            let scale_usize = *scale as usize;
            let (int_part, frac_str): (u128, String) = if scale_usize == 0 {
                (abs, String::new())
            } else if digits.len() <= scale_usize {
                let mut f = "0".repeat(scale_usize - digits.len());
                f.push_str(&digits);
                (0, f)
            } else {
                let split = digits.len() - scale_usize;
                let ip = digits[..split].parse::<u128>().unwrap_or(0);
                (ip, digits[split..].to_string())
            };
            let frac_trimmed = frac_str.trim_end_matches('0');
            if is_neg {
                out.push(0x00);
                for b in int_part.to_be_bytes() {
                    out.push(!b);
                }
                for &b in frac_trimmed.as_bytes() {
                    out.push(!b);
                }
                out.push(0xFF);
            } else {
                out.push(0x02);
                out.extend_from_slice(&int_part.to_be_bytes());
                out.extend_from_slice(frac_trimmed.as_bytes());
                out.push(0x00);
            }
        }
        SqlValue::String(s) => {
            out.push(0x05);
            encode_escaped_bytes(s.as_bytes(), out);
        }
        SqlValue::Bytes(b) => {
            out.push(0x06);
            encode_escaped_bytes(b, out);
        }
        SqlValue::Date(d) => {
            out.push(0x07);
            let ordered = (*d as u32) ^ (1u32 << 31);
            out.extend_from_slice(&ordered.to_be_bytes());
        }
        SqlValue::Time(t) => {
            out.push(0x08);
            let ordered = (*t as u64) ^ (1u64 << 63);
            out.extend_from_slice(&ordered.to_be_bytes());
        }
        SqlValue::DateTime(dt) => {
            out.push(0x09);
            let ordered = (*dt as u64) ^ (1u64 << 63);
            out.extend_from_slice(&ordered.to_be_bytes());
        }
        SqlValue::DateTimeOffset(dt, tz) => {
            out.push(0x0A);
            let ordered_dt = (*dt as u64) ^ (1u64 << 63);
            let ordered_tz = (*tz as u32) ^ (1u32 << 31);
            out.extend_from_slice(&ordered_dt.to_be_bytes());
            out.extend_from_slice(&ordered_tz.to_be_bytes());
        }
        SqlValue::Guid(g) => {
            out.push(0x0B);
            out.extend_from_slice(g);
        }
        SqlValue::Vector(v) => {
            out.push(0x0C);
            out.extend_from_slice(&(v.len() as u16).to_be_bytes());
            for x in v {
                out.extend_from_slice(&encode_f64_sortable(*x as f64));
            }
        }
    }
}

/// Encodes a composite key (`&[SqlValue]`) into deterministic sortable bytes.
pub fn encode_key(key: &[SqlValue]) -> Vec<u8> {
    let mut out = Vec::with_capacity(key.len() * 12);
    for v in key {
        encode_sql_value(v, &mut out);
    }
    out
}

#[derive(Debug, Clone, Serialize, Deserialize)]
enum BTreeNode {
    Leaf {
        keys: Vec<Vec<u8>>,
        values: Vec<Vec<RowId>>,
    },
    Internal {
        keys: Vec<Vec<u8>>,
        children: Vec<BTreeNode>,
    },
}

enum InsertOutcome {
    Done { inserted_new: bool },
    Split {
        inserted_new: bool,
        separator: Vec<u8>,
        right: BTreeNode,
    },
}

impl BTreeNode {
    fn new_leaf() -> Self {
        BTreeNode::Leaf {
            keys: Vec::new(),
            values: Vec::new(),
        }
    }

    fn height(&self) -> usize {
        match self {
            BTreeNode::Leaf { .. } => 1,
            BTreeNode::Internal { children, .. } => {
                1 + children.first().map_or(0, |c| c.height())
            }
        }
    }

    fn for_each(&self, f: &mut dyn FnMut(&[u8], RowId)) {
        match self {
            BTreeNode::Leaf { keys, values } => keys.iter().zip(values).for_each(|(key, rows)| rows.iter().for_each(|rid| f(key, *rid))),
            BTreeNode::Internal { children, .. } => children.iter().for_each(|child| child.for_each(f)),
        }
    }

    fn try_for_each(&self, lower: Option<&[u8]>, upper: Option<&[u8]>,
        f: &mut impl FnMut(&[u8], RowId) -> CasResult<()>,
    ) -> CasResult<()> {
        match self {
            BTreeNode::Leaf { keys, values } => {
                if keys.len() != values.len() || keys.windows(2).any(|pair| pair[0] >= pair[1]) || values.iter().any(Vec::is_empty) {
                    return Err(CasError::Storage("Folha de índice inválida.".into()));
                }
                for (key, rows) in keys.iter().zip(values) {
                    if lower.is_some_and(|min| key.as_slice() < min) || upper.is_some_and(|max| key.as_slice() >= max) {
                        return Err(CasError::Storage("Chave fora dos limites do ramo de índice.".into()));
                    }
                    for rid in rows { f(key, *rid)?; }
                }
            }
            BTreeNode::Internal { keys, children } => {
                if keys.len() + 1 != children.len() || keys.windows(2).any(|pair| pair[0] >= pair[1]) {
                    return Err(CasError::Storage("Ramo de índice inválido.".into()));
                }
                for (i, child) in children.iter().enumerate() {
                    let min = i.checked_sub(1).map(|i| keys[i].as_slice()).or(lower);
                    let max = keys.get(i).map(Vec::as_slice).or(upper);
                    child.try_for_each(min, max, f)?;
                }
            }
        }
        Ok(())
    }

    fn repeated_keys(&self) -> usize {
        match self {
            BTreeNode::Leaf { values, .. } => values.iter().filter(|rows| rows.len() > 1).count(),
            BTreeNode::Internal { children, .. } => children.iter().map(Self::repeated_keys).sum(),
        }
    }

    fn seek_eq(&self, target: &[u8]) -> Vec<RowId> {
        match self {
            BTreeNode::Leaf { keys, values } => match keys.binary_search_by(|k| k.as_slice().cmp(target)) {
                Ok(idx) => values[idx].clone(),
                Err(_) => Vec::new(),
            },
            BTreeNode::Internal { keys, children } => {
                let child_idx = keys.partition_point(|sep| sep.as_slice() <= target);
                children[child_idx].seek_eq(target)
            }
        }
    }

    fn range_scan(
        &self,
        min: Option<&[u8]>,
        max: Option<&[u8]>,
        prefix_max: bool,
        out: &mut Vec<RowId>,
    ) {
        let within_max = |k: &[u8], xk: &[u8]| -> bool {
            k <= xk || (prefix_max && k.starts_with(xk))
        };

        match self {
            BTreeNode::Leaf { keys, values } => {
                let start = match min {
                    Some(mk) => keys.partition_point(|k| k.as_slice() < mk),
                    None => 0,
                };
                for i in start..keys.len() {
                    if let Some(xk) = max {
                        if !within_max(keys[i].as_slice(), xk) {
                            break;
                        }
                    }
                    out.extend_from_slice(&values[i]);
                }
            }
            BTreeNode::Internal { keys, children } => {
                if children.is_empty() {
                    return;
                }
                let start_child = match min {
                    Some(mk) => keys.partition_point(|sep| sep.as_slice() <= mk),
                    None => 0,
                };
                let end_child = match max {
                    Some(xk) => keys.partition_point(|sep| within_max(sep.as_slice(), xk)),
                    None => children.len() - 1,
                };
                let last = end_child.min(children.len() - 1);
                for child in &children[start_child..=last] {
                    child.range_scan(min, max, prefix_max, out);
                }
            }
        }
    }

    fn insert(
        &mut self,
        key: Vec<u8>,
        row_id: RowId,
        unique: bool,
        max_keys: usize,
        table: &str,
        index_name: &str,
    ) -> CasResult<InsertOutcome> {
        match self {
            BTreeNode::Leaf { keys, values } => {
                match keys.binary_search_by(|k| k.as_slice().cmp(key.as_slice())) {
                    Ok(idx) => {
                        // PERF: lista de RowId ordenada => busca binaria + insercao ordenada (antes: contains + sort por insert).
                        let pos = match values[idx].binary_search(&row_id) {
                            Ok(_) => return Ok(InsertOutcome::Done { inserted_new: false }),
                            Err(p) => p,
                        };
                        if unique && !values[idx].is_empty() {
                            return Err(CasError::Sql {
                                number: 2601,
                                message: format!(
                                    "Cannot insert duplicate key row in object '{}' with unique index '{}'",
                                    table, index_name
                                ),
                            });
                        }
                        values[idx].insert(pos, row_id);
                        Ok(InsertOutcome::Done { inserted_new: true })
                    }
                    Err(idx) => {
                        keys.insert(idx, key);
                        values.insert(idx, vec![row_id]);
                        if keys.len() > max_keys {
                            let mid = keys.len() / 2;
                            let right_keys = keys.split_off(mid);
                            let right_values = values.split_off(mid);
                            let separator = right_keys[0].clone();
                            let right = BTreeNode::Leaf {
                                keys: right_keys,
                                values: right_values,
                            };
                            Ok(InsertOutcome::Split {
                                inserted_new: true,
                                separator,
                                right,
                            })
                        } else {
                            Ok(InsertOutcome::Done { inserted_new: true })
                        }
                    }
                }
            }
            BTreeNode::Internal { keys, children } => {
                let child_idx = keys.partition_point(|sep| sep.as_slice() <= key.as_slice());
                let outcome = children[child_idx].insert(
                    key,
                    row_id,
                    unique,
                    max_keys,
                    table,
                    index_name,
                )?;
                match outcome {
                    InsertOutcome::Done { inserted_new } => {
                        Ok(InsertOutcome::Done { inserted_new })
                    }
                    InsertOutcome::Split {
                        inserted_new,
                        separator,
                        right,
                    } => {
                        keys.insert(child_idx, separator);
                        children.insert(child_idx + 1, right);
                        if keys.len() > max_keys {
                            let mid = keys.len() / 2;
                            let right_keys_with_mid = keys.split_off(mid);
                            let promoted = right_keys_with_mid[0].clone();
                            let right_keys = right_keys_with_mid[1..].to_vec();
                            let right_children = children.split_off(mid + 1);
                            let right_node = BTreeNode::Internal {
                                keys: right_keys,
                                children: right_children,
                            };
                            Ok(InsertOutcome::Split {
                                inserted_new,
                                separator: promoted,
                                right: right_node,
                            })
                        } else {
                            Ok(InsertOutcome::Done { inserted_new })
                        }
                    }
                }
            }
        }
    }

    fn delete(&mut self, target: &[u8], row_id: RowId) -> bool {
        match self {
            BTreeNode::Leaf { keys, values } => {
                if let Ok(idx) = keys.binary_search_by(|k| k.as_slice().cmp(target)) {
                    // PERF: lista ordenada => busca binaria (antes: varredura linear por chave repetida)
                    if let Ok(pos) = values[idx].binary_search(&row_id) {
                        values[idx].remove(pos);
                        if values[idx].is_empty() {
                            keys.remove(idx);
                            values.remove(idx);
                        }
                        return true;
                    }
                }
                false
            }
            BTreeNode::Internal { keys, children } => {
                let child_idx = keys.partition_point(|sep| sep.as_slice() <= target);
                children[child_idx].delete(target, row_id)
            }
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct BTreeIndex {
    pub meta: IndexMeta,
    order: usize,
    root: BTreeNode,
    entry_count: usize,
    #[serde(skip)]
    pub(crate) text_rows: Option<TextRows>,
    /// Linhas que não couberam em `text_rows`, quando o índice tinha entradas a menos.
    #[serde(skip)]
    pub(crate) text_need: usize,
}

/// Entradas de todos os `TextRows` do processo, e o teto delas: uns 200 MB.
pub(crate) static TEXT_ROWS: AtomicUsize = AtomicUsize::new(0);
const TEXT_ROWS_LIMIT: usize = if cfg!(test) { 1_000 } else { 5_000_000 };

/// As linhas de um índice de uma coluna de texto pelo hash do texto, igual para tudo o que o `=` considera igual. Só na memória, e
/// montado na primeira busca. O hash apenas escolhe candidatas: quem busca aplica o `=` a cada uma.
/// ponytail: no teto, fica sem ele quem o pediu ou cresceu por último, até haver espaço; tirar o menos usado se isso pesar.
#[derive(Debug, Default)]
pub(crate) struct TextRows(BTreeSet<(u64, RowId)>);

impl TextRows {
    /// Com folga: no limite exato, incluir e excluir uma linha faria montar tudo de novo a cada busca.
    pub(crate) fn fits(rows: usize) -> bool {
        TEXT_ROWS.load(Relaxed) + rows + rows / 10 <= TEXT_ROWS_LIMIT
    }

    /// 0 é o valor que não é texto, candidato em toda busca. NULL não é igual a nada.
    fn hash(value: &SqlValue) -> Option<u64> {
        let SqlValue::String(text) = value else { return (!value.is_null()).then_some(0) };
        let mut hasher = DefaultHasher::new();
        text.trim_end_matches(' ').chars().for_each(|c| fold_char(c).hash(&mut hasher));
        Some(hasher.finish() | 1)
    }

    /// `false`: passou do teto.
    pub(crate) fn insert(&mut self, value: &SqlValue, rid: RowId) -> bool {
        !Self::hash(value).is_some_and(|hash| self.0.insert((hash, rid))) || TEXT_ROWS.fetch_add(1, Relaxed) < TEXT_ROWS_LIMIT
    }

    fn remove(&mut self, value: &SqlValue, rid: RowId) {
        if Self::hash(value).is_some_and(|hash| self.0.remove(&(hash, rid))) {
            TEXT_ROWS.fetch_sub(1, Relaxed);
        }
    }

    pub(crate) fn candidates(&self, value: &SqlValue) -> Vec<RowId> {
        let with = |hash| self.0.range((hash, RowId::new(0, 0))..=(hash, RowId::new(u64::MAX, u16::MAX))).map(|(_, rid)| *rid);
        Self::hash(value).into_iter().chain([0]).flat_map(with).collect()
    }
}

impl Drop for TextRows {
    fn drop(&mut self) {
        TEXT_ROWS.fetch_sub(self.0.len(), Relaxed);
    }
}

impl BTreeIndex {
    pub fn new(meta: IndexMeta) -> Self {
        Self::with_order(meta, DEFAULT_BTREE_ORDER)
    }

    pub fn with_order(meta: IndexMeta, order: usize) -> Self {
        Self {
            meta,
            order: order.max(2),
            root: BTreeNode::new_leaf(),
            entry_count: 0,
            text_rows: None,
            text_need: 0,
        }
    }

    pub fn meta(&self) -> &IndexMeta {
        &self.meta
    }

    pub fn len(&self) -> usize {
        self.entry_count
    }

    pub fn is_empty(&self) -> bool {
        self.entry_count == 0
    }

    pub fn height(&self) -> usize {
        self.root.height()
    }

    /// Cada entrada, com a chave codificada, na ordem do índice.
    pub fn for_each(&self, f: &mut dyn FnMut(&[u8], RowId)) {
        self.root.for_each(f);
    }

    pub(crate) fn try_for_each(&self, mut f: impl FnMut(&[u8], RowId) -> CasResult<()>) -> CasResult<()> {
        self.root.try_for_each(None, None, &mut f)
    }

    /// Chaves com mais de uma linha.
    pub fn repeated_keys(&self) -> usize {
        self.root.repeated_keys()
    }

    pub fn clear(&mut self) {
        self.root = BTreeNode::new_leaf();
        self.entry_count = 0;
        self.text_rows = None;
        self.text_need = 0;
    }

    pub fn check_unique_violation(&self, key: &[SqlValue], row_id: RowId) -> CasResult<()> {
        if !self.meta.is_unique() {
            return Ok(());
        }
        let existing = self.seek_eq(key);
        // Linha que já está no índice com esta chave não é repetição nova, mesmo que ele tenha outras com ela.
        if !existing.is_empty() && !existing.contains(&row_id) {
            return Err(CasError::Sql {
                number: 2601,
                message: format!(
                    "Cannot insert duplicate key row in object '{}' with unique index '{}'. The duplicate key value is ({}).",
                    self.meta.table,
                    self.meta.name,
                    dup_key_text(key)
                ),
            });
        }
        Ok(())
    }

    pub fn insert(&mut self, key: &[SqlValue], row_id: RowId) -> CasResult<()> {
        let unique = self.meta.is_unique();
        self.insert_with(key, row_id, unique)
    }

    /// PERF: insere sem checar unicidade (reconstrucao do indice a partir do heap na abertura).
    pub fn insert_unchecked(&mut self, key: &[SqlValue], row_id: RowId) -> CasResult<()> {
        self.insert_with(key, row_id, false)
    }

    fn insert_with(&mut self, key: &[SqlValue], row_id: RowId, unique: bool) -> CasResult<()> {
        let encoded = encode_key(key);
        let max_keys = self.order * 2 - 1;
        let outcome = self
            .root
            .insert(
                encoded,
                row_id,
                unique,
                max_keys,
                &self.meta.table,
                &self.meta.name,
            )
            .map_err(|e| match e {
                CasError::Sql { number: 2601, message } => CasError::Sql {
                    number: 2601,
                    message: format!("{}. The duplicate key value is ({}).", message, dup_key_text(key)),
                },
                other => other,
            })?;
        match outcome {
            InsertOutcome::Done { inserted_new } => {
                if inserted_new {
                    self.entry_count += 1;
                }
            }
            InsertOutcome::Split {
                inserted_new,
                separator,
                right,
            } => {
                if inserted_new {
                    self.entry_count += 1;
                }
                let old_root = std::mem::replace(&mut self.root, BTreeNode::new_leaf());
                self.root = BTreeNode::Internal {
                    keys: vec![separator],
                    children: vec![old_root, right],
                };
            }
        }
        if self.text_rows.as_mut().is_some_and(|rows| !rows.insert(&key[0], row_id)) {
            self.text_rows = None;
        }
        Ok(())
    }

    pub fn delete(&mut self, key: &[SqlValue], row_id: RowId) -> bool {
        let encoded = encode_key(key);
        let removed = self.root.delete(&encoded, row_id);
        self.text_need = self.text_need.saturating_sub(1);
        if let Some(rows) = &mut self.text_rows {
            rows.remove(&key[0], row_id);
        }
        if removed {
            self.entry_count = self.entry_count.saturating_sub(1);
        }
        removed
    }

    pub fn seek_eq(&self, key: &[SqlValue]) -> Vec<RowId> {
        let encoded = encode_key(key);
        self.root.seek_eq(&encoded)
    }

    pub fn range_scan(
        &self,
        min: Option<&[SqlValue]>,
        max: Option<&[SqlValue]>,
    ) -> Vec<RowId> {
        let min_enc = min.map(encode_key);
        let max_enc = max.map(encode_key);
        let prefix_max = max.is_some_and(|m| m.len() < self.meta.columns.len());
        if let (Some(ref mn), Some(ref mx)) = (&min_enc, &max_enc) {
            if mn > mx && !(prefix_max && mn.starts_with(mx)) {
                return Vec::new();
            }
        }
        let mut out = Vec::new();
        self.root.range_scan(
            min_enc.as_deref(),
            max_enc.as_deref(),
            prefix_max,
            &mut out,
        );
        out
    }

    pub fn save_to_file(&self, path: &Path) -> CasResult<()> {
        let data = serde_json::to_vec_pretty(self)
            .map_err(|e| CasError::Serde(e.to_string()))?;
        let tmp = path.with_extension("tmp");
        {
            let mut f = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&tmp)?;
            f.write_all(&data)?;
            f.flush()?;
            f.sync_all()?;
        }
        cassql_core::replace::replace_file(&tmp, path)?;
        Ok(())
    }

    pub fn load_from_file(path: &Path) -> CasResult<Self> {
        let bytes = std::fs::read(path)?;
        serde_json::from_slice(&bytes).map_err(|e| CasError::Serde(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_btree_insert_splits_seek_range_and_delete() {
        let meta = IndexMeta::new(
            "idx_id",
            "users",
            vec!["id".into()],
            vec![0],
            IndexKind::Nonclustered,
        );
        let mut tree = BTreeIndex::with_order(meta, 4);

        for i in (0..250i32).rev() {
            tree.insert(&[SqlValue::I32(i)], RowId::new(1, i as u16))
                .unwrap();
        }
        assert_eq!(tree.len(), 250);
        assert!(tree.height() >= 3);

        // Point seek
        assert_eq!(tree.seek_eq(&[SqlValue::I32(42)]), vec![RowId::new(1, 42)]);
        assert_eq!(tree.seek_eq(&[SqlValue::I64(42)]), vec![RowId::new(1, 42)]);
        assert!(tree.seek_eq(&[SqlValue::I32(999)]).is_empty());

        // Range scan [10..=20]
        let range = tree.range_scan(Some(&[SqlValue::I32(10)]), Some(&[SqlValue::I32(20)]));
        assert_eq!(range.len(), 11);
        for (idx, rid) in range.iter().enumerate() {
            assert_eq!(*rid, RowId::new(1, (10 + idx) as u16));
        }

        // Open-ended range scans
        let ge = tree.range_scan(Some(&[SqlValue::I32(245)]), None);
        assert_eq!(ge.len(), 5);
        let le = tree.range_scan(None, Some(&[SqlValue::I32(4)]));
        assert_eq!(le.len(), 5);
        let all = tree.range_scan(None, None);
        assert_eq!(all.len(), 250);

        // Delete and verify
        assert!(tree.delete(&[SqlValue::I32(42)], RowId::new(1, 42)));
        assert!(!tree.delete(&[SqlValue::I32(42)], RowId::new(1, 42)));
        assert!(tree.seek_eq(&[SqlValue::I32(42)]).is_empty());
        assert_eq!(tree.len(), 249);
    }

    #[test]
    fn test_btree_unique_composite_and_persistence() {
        let meta = IndexMeta::new(
            "uq_dept_emp",
            "employees",
            vec!["dept".into(), "salary".into()],
            vec![0, 1],
            IndexKind::Unique,
        );
        let mut tree = BTreeIndex::with_order(meta, 4);

        let rows = vec![
            (
                vec![
                    SqlValue::String("eng".into()),
                    SqlValue::Decimal { value: -500, scale: 2 },
                ],
                RowId::new(0, 0),
            ),
            (
                vec![
                    SqlValue::String("eng".into()),
                    SqlValue::Decimal { value: 150, scale: 2 },
                ],
                RowId::new(0, 1),
            ),
            (
                vec![
                    SqlValue::String("eng".into()),
                    SqlValue::Decimal { value: 2000, scale: 2 },
                ],
                RowId::new(0, 2),
            ),
            (
                vec![
                    SqlValue::String("sales".into()),
                    SqlValue::Decimal { value: 100, scale: 1 },
                ],
                RowId::new(0, 3),
            ),
        ];

        for (k, rid) in &rows {
            tree.insert(k, *rid).unwrap();
        }

        // Unique enforcement (even with equivalent decimal scale 1.5 == 1.50!)
        let dup_err = tree
            .insert(
                &[
                    SqlValue::String("eng".into()),
                    SqlValue::Decimal { value: 15, scale: 1 },
                ],
                RowId::new(0, 99),
            )
            .unwrap_err();
        assert!(matches!(dup_err, CasError::Sql { number: 2601, .. }));

        // Prefix range scan for dept = "eng"
        let eng_rows = tree.range_scan(
            Some(&[SqlValue::String("eng".into())]),
            Some(&[SqlValue::String("eng".into())]),
        );
        assert_eq!(
            eng_rows,
            vec![RowId::new(0, 0), RowId::new(0, 1), RowId::new(0, 2)]
        );

        // Persist and reload from disk
        let path = std::env::temp_dir().join(format!("cassql_idx_{}.json", uuid::Uuid::new_v4()));
        tree.save_to_file(&path).unwrap();
        let loaded = BTreeIndex::load_from_file(&path).unwrap();
        assert_eq!(loaded.len(), 4);
        assert_eq!(
            loaded.seek_eq(&[
                SqlValue::String("sales".into()),
                SqlValue::Decimal { value: 1000, scale: 2 },
            ]),
            vec![RowId::new(0, 3)]
        );

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_sortable_key_encoding_floats_and_strings() {
        let vals = [
            SqlValue::F64(f64::NEG_INFINITY),
            SqlValue::F64(-100.5),
            SqlValue::F64(-0.001),
            SqlValue::F64(-0.0),
            SqlValue::F64(0.0),
            SqlValue::F64(0.001),
            SqlValue::F64(100.5),
            SqlValue::F64(f64::INFINITY),
        ];
        let enc: Vec<Vec<u8>> = vals.iter().map(|v| encode_key(std::slice::from_ref(v))).collect();
        assert_eq!(enc[3], enc[4]); // -0.0 == +0.0
        for w in enc.windows(2) {
            assert!(w[0] <= w[1]);
        }
        assert!(encode_key(&[SqlValue::String("a".into()), SqlValue::String("bc".into())])
            < encode_key(&[SqlValue::String("ab".into()), SqlValue::String("c".into())]));
    }
}
