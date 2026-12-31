use cassql_types::SqlValue;

/// Qualified object name, e.g. `dbo.Users`, `mydb.dbo.Users`, or `Users`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectName {
    pub parts: Vec<String>,
}

impl ObjectName {
    pub fn single(name: impl Into<String>) -> Self {
        Self {
            parts: vec![name.into()],
        }
    }

    pub fn from_parts(parts: Vec<String>) -> Self {
        Self { parts }
    }

    /// Last component (table/view/proc/object name).
    pub fn name(&self) -> &str {
        self.parts.last().map(|s| s.as_str()).unwrap_or("")
    }

    /// Schema component if 2+ parts exist.
    pub fn schema(&self) -> Option<&str> {
        if self.parts.len() >= 2 {
            Some(self.parts[self.parts.len() - 2].as_str())
        } else {
            None
        }
    }

    /// Database component if 3+ parts exist.
    pub fn database(&self) -> Option<&str> {
        if self.parts.len() >= 3 {
            Some(self.parts[self.parts.len() - 3].as_str())
        } else {
            None
        }
    }

    pub fn full_name(&self) -> String {
        self.parts.join(".")
    }
}

/// Length specification for variable-length types (`VARCHAR(50)` vs `VARCHAR(MAX)`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaxOrLen {
    Len(usize),
    Max,
}

/// Complete SQL Server data type AST.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DataType {
    TinyInt,
    SmallInt,
    Int,
    BigInt,
    Bit,
    Decimal(Option<u8>, Option<u8>),
    Numeric(Option<u8>, Option<u8>),
    Money,
    SmallMoney,
    Float(Option<u8>),
    Real,
    Char(Option<usize>),
    Varchar(Option<MaxOrLen>),
    NChar(Option<usize>),
    NVarchar(Option<MaxOrLen>),
    Binary(Option<usize>),
    VarBinary(Option<MaxOrLen>),
    Text,
    NText,
    Image,
    Date,
    Time(Option<u8>),
    DateTime,
    DateTime2(Option<u8>),
    SmallDateTime,
    DateTimeOffset(Option<u8>),
    UniqueIdentifier,
    Xml,
    SqlVariant,
    RowVersion,
    Timestamp,
    Custom(ObjectName),
}

// ============================================================================
// Expressions
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinOp {
    // Logical
    Or,
    And,
    // Comparison
    Eq,
    Ne,
    Lt,
    Gt,
    Le,
    Ge,
    // Arithmetic
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    // Bitwise
    BitAnd,
    BitOr,
    BitXor,
    // String (SQL Server 2025 `||`)
    Concat,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOp {
    Plus,
    Minus,
    Not,
    BitNot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssignOp {
    Eq,
    PlusEq,
    MinusEq,
    StarEq,
    SlashEq,
    ModEq,
    BitAndEq,
    BitOrEq,
    BitXorEq,
    // SQL Server 2025 `||=`
    ConcatEq,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Quantifier {
    Any,
    All,
    Some,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Literal {
    Null,
    Int(i64),
    Float(f64),
    Decimal(String),
    String(String),
    NString(String),
    Hex(Vec<u8>),
    Bool(bool),
}

impl Literal {
    /// Convert a parsed literal into a runtime `cassql_types::SqlValue`.
    pub fn to_sql_value(&self) -> SqlValue {
        match self {
            Literal::Null => SqlValue::Null,
            Literal::Int(v) => {
                if *v >= i32::MIN as i64 && *v <= i32::MAX as i64 {
                    SqlValue::I32(*v as i32)
                } else {
                    SqlValue::I64(*v)
                }
            }
            Literal::Float(v) => SqlValue::F64(*v),
            Literal::Decimal(s) => {
                if let Some((int_part, frac_part)) = s.split_once('.') {
                    let scale = frac_part.len() as u8;
                    let combined = format!("{}{}", int_part, frac_part);
                    if let Ok(value) = combined.parse::<i128>() {
                        return SqlValue::Decimal { value, scale };
                    }
                }
                SqlValue::F64(s.parse().unwrap_or(0.0))
            }
            Literal::String(s) | Literal::NString(s) => SqlValue::String(s.clone()),
            Literal::Hex(b) => SqlValue::Bytes(b.clone()),
            Literal::Bool(b) => SqlValue::Bool(*b),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowFrameUnits {
    Rows,
    Range,
}

#[derive(Debug, Clone, PartialEq)]
pub enum WindowFrameBound {
    UnboundedPreceding,
    Preceding(Box<Expr>),
    CurrentRow,
    Following(Box<Expr>),
    UnboundedFollowing,
}

#[derive(Debug, Clone, PartialEq)]
pub struct WindowFrame {
    pub units: WindowFrameUnits,
    pub start: WindowFrameBound,
    pub end: Option<WindowFrameBound>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct WindowSpec {
    pub partition_by: Vec<Expr>,
    pub order_by: Vec<OrderByExpr>,
    pub frame: Option<WindowFrame>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum FunctionArg {
    Star,
    Expr(Expr),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    Literal(Literal),
    Identifier(String),
    CompoundIdentifier(Vec<String>),
    Variable(String),
    Star,
    QualifiedStar(Vec<String>),
    Unary {
        op: UnaryOp,
        expr: Box<Expr>,
    },
    Binary {
        left: Box<Expr>,
        op: BinOp,
        right: Box<Expr>,
    },
    QuantifiedCompare {
        left: Box<Expr>,
        op: BinOp,
        quantifier: Quantifier,
        subquery: Box<Query>,
    },
    IsNull {
        expr: Box<Expr>,
        negated: bool,
    },
    IsDistinctFrom {
        left: Box<Expr>,
        right: Box<Expr>,
        negated: bool,
    },
    InList {
        expr: Box<Expr>,
        list: Vec<Expr>,
        negated: bool,
    },
    InSubquery {
        expr: Box<Expr>,
        subquery: Box<Query>,
        negated: bool,
    },
    Between {
        expr: Box<Expr>,
        low: Box<Expr>,
        high: Box<Expr>,
        negated: bool,
    },
    Like {
        expr: Box<Expr>,
        pattern: Box<Expr>,
        escape: Option<Box<Expr>>,
        negated: bool,
    },
    Exists {
        subquery: Box<Query>,
        negated: bool,
    },
    Case {
        operand: Option<Box<Expr>>,
        when_clauses: Vec<(Expr, Expr)>,
        else_result: Option<Box<Expr>>,
    },
    Cast {
        expr: Box<Expr>,
        data_type: DataType,
        try_cast: bool,
    },
    Convert {
        data_type: DataType,
        expr: Box<Expr>,
        style: Option<Box<Expr>>,
        try_convert: bool,
    },
    Function {
        name: ObjectName,
        distinct: bool,
        args: Vec<FunctionArg>,
        over: Option<WindowSpec>,
        /// W1: `STRING_AGG(...) WITHIN GROUP (ORDER BY ...)`; empty when absent.
        within_group: Vec<OrderByExpr>,
    },
    Subquery(std::sync::Arc<Query>),
    Collate {
        expr: Box<Expr>,
        collation: String,
    },
    Default,
}

// ============================================================================
// Query / SELECT AST
// ============================================================================

#[derive(Debug, Clone, PartialEq)]
pub struct Cte {
    pub name: String,
    pub columns: Vec<String>,
    pub query: Box<Query>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TopClause {
    pub count: Box<Expr>,
    pub percent: bool,
    pub with_ties: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SelectItem {
    Wildcard,
    QualifiedWildcard(Vec<String>),
    Expr {
        expr: Expr,
        alias: Option<String>,
    },
    VarAssign {
        variable: String,
        op: AssignOp,
        expr: Expr,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinType {
    Inner,
    Left,
    Right,
    Full,
    Cross,
    CrossApply,
    OuterApply,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TableAlias {
    pub name: String,
    pub columns: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TableFactor {
    Table {
        name: ObjectName,
        alias: Option<TableAlias>,
        hints: Vec<String>,
    },
    Derived {
        subquery: Box<Query>,
        alias: Option<TableAlias>,
    },
    TableFunction {
        name: ObjectName,
        args: Vec<Expr>,
        alias: Option<TableAlias>,
    },
    NestedJoin(Box<TableWithJoins>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Join {
    pub join_type: JoinType,
    pub relation: TableFactor,
    pub on: Option<Expr>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TableWithJoins {
    pub relation: TableFactor,
    pub joins: Vec<Join>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum GroupByExpr {
    Expr(Expr),
    Rollup(Vec<Expr>),
    Cube(Vec<Expr>),
    GroupingSets(Vec<Vec<Expr>>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct OrderByExpr {
    pub expr: Expr,
    pub asc: Option<bool>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OffsetFetch {
    pub offset: Expr,
    pub fetch: Option<Expr>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForJsonMode {
    Path,
    Auto,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForXmlMode {
    Path,
    Raw,
    Auto,
    Explicit,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ForClause {
    Json {
        mode: ForJsonMode,
        options: Vec<String>,
    },
    Xml {
        mode: ForXmlMode,
        element_name: Option<String>,
        options: Vec<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetOperator {
    Union,
    UnionAll,
    Except,
    Intersect,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Select {
    pub distinct: bool,
    pub top: Option<TopClause>,
    pub projection: Vec<SelectItem>,
    pub into: Option<ObjectName>,
    pub from: Vec<TableWithJoins>,
    pub where_clause: Option<Expr>,
    pub group_by: Vec<GroupByExpr>,
    pub having: Option<Expr>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SetExpr {
    Select(Box<Select>),
    Query(Box<Query>),
    SetOperation {
        op: SetOperator,
        left: Box<SetExpr>,
        right: Box<SetExpr>,
    },
    Values(Vec<Vec<Expr>>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Query {
    pub ctes: Vec<Cte>,
    pub body: SetExpr,
    pub order_by: Vec<OrderByExpr>,
    pub offset_fetch: Option<OffsetFetch>,
    pub for_clause: Option<ForClause>,
    /// W1: `OPTION (MAXRECURSION n)`; `Some(0)` = unlimited, `None` = default (100).
    pub max_recursion: Option<u32>,
}

// ============================================================================
// DML Statements
// ============================================================================

#[derive(Debug, Clone, PartialEq)]
pub struct OutputClause {
    pub items: Vec<SelectItem>,
    pub into_table: Option<ObjectName>,
    pub into_columns: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Assignment {
    pub target: ObjectName,
    pub op: AssignOp,
    pub value: Expr,
}

#[derive(Debug, Clone, PartialEq)]
pub enum InsertSource {
    Values(Vec<Vec<Expr>>),
    Query(Box<Query>),
    DefaultValues,
    Exec(ExecStmt),
}

#[derive(Debug, Clone, PartialEq)]
pub enum MergeMatchedAction {
    Update(Vec<Assignment>),
    Delete,
}

#[derive(Debug, Clone, PartialEq)]
pub enum MergeClause {
    Matched {
        condition: Option<Expr>,
        action: MergeMatchedAction,
    },
    NotMatchedByTarget {
        condition: Option<Expr>,
        columns: Vec<String>,
        values: Vec<Expr>,
        default_values: bool,
    },
    NotMatchedBySource {
        condition: Option<Expr>,
        action: MergeMatchedAction,
    },
}

// ============================================================================
// DDL Statements
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReferentialAction {
    NoAction,
    Cascade,
    SetNull,
    SetDefault,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ComputedColumn {
    pub expr: Expr,
    pub persisted: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ColumnConstraint {
    NotNull,
    Null,
    PrimaryKey {
        clustered: Option<bool>,
    },
    Unique {
        clustered: Option<bool>,
    },
    Identity {
        seed: i64,
        increment: i64,
    },
    Default(Expr),
    Check(Expr),
    ForeignKey {
        ref_table: ObjectName,
        ref_columns: Vec<String>,
        on_delete: Option<ReferentialAction>,
        on_update: Option<ReferentialAction>,
    },
    Collate(String),
    Named {
        name: String,
        constraint: Box<ColumnConstraint>,
    },
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct LedgerOptions {
    pub disabled: bool,
    pub append_only: bool,
    pub view: Option<LedgerView>,
    pub system_versioning: Option<bool>,
    pub history_table: Option<ObjectName>,
}

/// `ALTER DATABASE ... SET QUERY_STORE`: só o que o comando cita.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct QueryStoreChange {
    pub clear: bool,
    /// `= ON` ou `= OFF`.
    pub enabled: Option<bool>,
    /// `OPERATION_MODE`.
    pub read_only: Option<bool>,
    pub flush_interval_seconds: Option<i32>,
    pub interval_length_minutes: Option<i32>,
    pub max_storage_size_mb: Option<i32>,
    pub stale_query_threshold_days: Option<i32>,
    pub max_plans_per_query: Option<i32>,
    /// 1 ALL, 2 AUTO, 3 NONE, 4 CUSTOM.
    pub capture_mode: Option<u8>,
    pub size_based_cleanup: Option<bool>,
    pub wait_stats: Option<bool>,
    pub policy_execution_count: Option<i32>,
    pub policy_compile_cpu_ms: Option<i32>,
    pub policy_execution_cpu_ms: Option<i32>,
    pub policy_stale_hours: Option<i32>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LedgerView {
    pub name: ObjectName,
    pub transaction_id_column: Option<String>,
    pub sequence_number_column: Option<String>,
    pub operation_type_column: Option<String>,
    pub operation_type_desc_column: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ColumnDef {
    pub name: String,
    pub data_type: Option<DataType>,
    pub computed: Option<ComputedColumn>,
    pub constraints: Vec<ColumnConstraint>,
    pub generated: Option<LedgerGenerated>,
}

/// `GENERATED ALWAYS AS {TRANSACTION_ID | SEQUENCE_NUMBER} {START | END} [HIDDEN]`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LedgerGenerated {
    pub kind: LedgerGeneratedKind,
    pub end: bool,
    pub hidden: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LedgerGeneratedKind {
    TransactionId,
    SequenceNumber,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TableConstraint {
    PrimaryKey {
        name: Option<String>,
        clustered: Option<bool>,
        columns: Vec<OrderByExpr>,
    },
    Unique {
        name: Option<String>,
        clustered: Option<bool>,
        columns: Vec<OrderByExpr>,
    },
    ForeignKey {
        name: Option<String>,
        columns: Vec<String>,
        ref_table: ObjectName,
        ref_columns: Vec<String>,
        on_delete: Option<ReferentialAction>,
        on_update: Option<ReferentialAction>,
    },
    Check {
        name: Option<String>,
        expr: Expr,
    },
    Default {
        name: Option<String>,
        expr: Expr,
        for_column: String,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum AlterTableAction {
    Switch(ObjectName),
    SetSystemVersioning,
    SetLedger,
    AddColumn { column: ColumnDef, with_values: bool },
    AddConstraint { constraint: TableConstraint, validate: bool },
    AlterColumn {
        name: String,
        data_type: DataType,
        collation: Option<String>,
        nullable: Option<bool>,
    },
    DropColumn(Vec<String>),
    DropConstraint(Vec<String>),
    /// W1: `DROP COLUMN IF EXISTS a, b`.
    DropColumnIfExists(Vec<String>),
    /// W1: `DROP CONSTRAINT IF EXISTS a, b`.
    DropConstraintIfExists(Vec<String>),
    /// W1: `CHECK CONSTRAINT x` / `NOCHECK CONSTRAINT x` (`enable` = CHECK). `names` empty = `ALL`.
    CheckConstraint { names: Vec<String>, enable: bool, validate: bool },
    /// W1: `ENABLE TRIGGER x` / `DISABLE TRIGGER x` inside ALTER TABLE. `names` empty = `ALL`.
    EnableTrigger { names: Vec<String>, enable: bool },
    /// W1: `REBUILD [WITH (...)]` (options ignored).
    Rebuild,
    SetOptions,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProcParam {
    pub name: String,
    pub data_type: DataType,
    pub default: Option<Expr>,
    pub output: bool,
    pub readonly: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalName {
    pub assembly: String,
    pub class: String,
    pub method: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum FunctionReturn {
    Scalar(DataType),
    Table,
    ClrTable { columns: Vec<(String, DataType)> },
    TableVar {
        name: String,
        columns: Vec<ColumnDef>,
        constraints: Vec<TableConstraint>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerTiming {
    After,
    For,
    InsteadOf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerEvent {
    Insert,
    Update,
    Delete,
}

// ============================================================================
// Procedural / Control Flow
// ============================================================================

#[derive(Debug, Clone, PartialEq)]
pub enum DeclareItem {
    Var {
        name: String,
        data_type: DataType,
        default: Option<Expr>,
    },
    TableVar {
        name: String,
        columns: Vec<ColumnDef>,
        constraints: Vec<TableConstraint>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IsolationLevelAst {
    ReadUncommitted,
    ReadCommitted,
    RepeatableRead,
    Serializable,
    Snapshot,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SetOption {
    OnOff {
        option: String,
        on: bool,
    },
    IdentityInsert {
        table: ObjectName,
        on: bool,
    },
    TransactionIsolationLevel(IsolationLevelAst),
    Other {
        option: String,
        value: String,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct ExecArg {
    pub name: Option<String>,
    pub value: Expr,
    pub output: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ExecTarget {
    Procedure(ObjectName),
    DynamicSql(Expr),
}

#[derive(Debug, Clone, PartialEq)]
pub struct ExecStmt {
    pub return_var: Option<String>,
    pub target: ExecTarget,
    pub args: Vec<ExecArg>,
}

// ============================================================================
// Security Statements
// ============================================================================

#[derive(Debug, Clone, PartialEq)]
pub enum AlterRoleAction {
    AddMember(String),
    DropMember(String),
    NewName(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionAction {
    Grant,
    Deny,
    Revoke,
}

// ============================================================================
// Cursors / WAITFOR / KILL / EXECUTE AS (W1)
// ============================================================================

/// `FETCH <direction> FROM cursor`. `FETCH FROM c` / `FETCH c` mean `Next`.
#[derive(Debug, Clone, PartialEq)]
pub enum CursorFetchDirection {
    Next,
    Prior,
    First,
    Last,
    Absolute(Expr),
    Relative(Expr),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitForKind {
    Delay,
    Time,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecuteAsKind {
    User,
    Login,
    Caller,
    Owner,
    SelfPrincipal,
}

// ============================================================================
// Backup / Restore Statements
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackupKind {
    Database,
    Log,
}

#[derive(Debug, Clone, PartialEq)]
pub enum BackupOption {
    Differential,
    CopyOnly,
    Compression,
    NoCompression,
    Init,
    NoInit,
    Format,
    NoFormat,
    Checksum,
    NoRecovery,
    Stats(Option<u32>),
    Name(String),
    Description(String),
    /// W1: extra stripe device (`TO DISK=a, DISK=b` => `to_disk`=a, `Disk(b)`). `@var` => variable name.
    Disk(String),
    /// W1: `MIRROR TO DISK=x`. `@var` => variable name.
    MirrorDisk(String),
    /// W1: `BACKUP DATABASE d FILE=x` / `FILEGROUP=x` (kind = "FILE" | "FILEGROUP").
    FileSpec(String, String),
    Custom(String, Option<String>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestoreKind {
    Database,
    Log,
    HeaderOnly,
    FileListOnly,
    VerifyOnly,
    LabelOnly,
}

#[derive(Debug, Clone, PartialEq)]
pub enum RestoreOption {
    Move {
        logical_name: String,
        physical_path: String,
    },
    Replace,
    Recovery,
    NoRecovery,
    Standby(String),
    File(u32),
    Stats(Option<u32>),
    Checksum,
    StopAt(String),
    /// W1: extra stripe device (`FROM DISK=a, DISK=b` => `from_disk`=a, `Disk(b)`). `@var` => variable name.
    Disk(String),
    Custom(String, Option<String>),
}

// ============================================================================
// Service Broker
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageValidation {
    /// `VALIDATION = NONE` (padrão do CREATE).
    NotValidated,
    Empty,
    WellFormedXml,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SentBy {
    Initiator,
    Target,
    Any,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueueExecuteAs {
    SelfPrincipal,
    Owner,
    User(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueueActivation {
    /// `ALTER QUEUE ... ACTIVATION (DROP)`.
    Drop,
    /// `None` = não escrito. No CREATE, `procedure`, `max_queue_readers` e `execute_as` vêm sempre.
    Set {
        status: Option<bool>,
        procedure: Option<ObjectName>,
        max_queue_readers: Option<u16>,
        execute_as: Option<QueueExecuteAs>,
    },
}

/// Opções de `CREATE` e `ALTER QUEUE`; `None` = não escrita no comando.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QueueOptions {
    pub status: Option<bool>,
    pub retention: Option<bool>,
    pub activation: Option<QueueActivation>,
    /// `POISON_MESSAGE_HANDLING (STATUS = ON | OFF)`.
    pub poison_message_handling: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceContractChange {
    Add(String),
    Drop(String),
}

#[derive(Debug, Clone, PartialEq)]
pub enum RelatedConversation {
    Conversation(Expr),
    Group(Expr),
}

#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq)]
pub enum ConversationEnd {
    Normal,
    Error { code: Expr, description: Expr },
    Cleanup,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ReceiveFilter {
    Conversation(Expr),
    Group(Expr),
}

#[allow(clippy::large_enum_variant)]
/// Comandos do Service Broker. Só a fila tem banco e schema.
#[derive(Debug, Clone, PartialEq)]
pub enum BrokerStmt {
    Route { name: String, change: BrokerDdl<BrokerRouteOptions> },
    RemoteBinding { name: String, change: BrokerDdl<BrokerBindingOptions> },
    Endpoint { name: String, change: BrokerDdl<BrokerEndpointOptions> },
    CreateMessageType { name: String, authorization: Option<String>, validation: MessageValidation },
    AlterMessageType { name: String, validation: MessageValidation },
    DropMessageType { name: String },
    CreateContract { name: String, authorization: Option<String>, messages: Vec<(String, SentBy)> },
    DropContract { name: String },
    CreateQueue { name: ObjectName, options: QueueOptions },
    AlterQueue { name: ObjectName, options: QueueOptions },
    DropQueue { name: ObjectName },
    CreateService { name: String, authorization: Option<String>, queue: ObjectName, contracts: Vec<String> },
    AlterService { name: String, queue: Option<ObjectName>, changes: Vec<ServiceContractChange> },
    DropService { name: String },
    /// `handle` e `group` de `GetConversationGroup` são variáveis, com o `@`.
    BeginDialog {
        handle: String,
        from_service: String,
        to_service: Expr,
        broker_instance: Option<Expr>,
        contract: Option<String>,
        related: Option<RelatedConversation>,
        lifetime: Option<Expr>,
        encryption: Option<bool>,
    },
    BeginConversationTimer { handle: Expr, timeout: Expr },
    Send { handles: Vec<Expr>, message_type: Option<String>, body: Option<Expr> },
    EndConversation { handle: Expr, end: ConversationEnd },
    Receive {
        top: Option<Expr>,
        columns: Vec<SelectItem>,
        queue: ObjectName,
        into: Option<String>,
        filter: Option<ReceiveFilter>,
    },
    GetConversationGroup { group: String, queue: ObjectName },
    MoveConversation { handle: Expr, group: Expr },
    /// `WAITFOR (...)`: `statement` é `Receive` ou `GetConversationGroup`.
    WaitFor { statement: Box<BrokerStmt>, timeout: Option<Expr> },
}

#[derive(Debug, Clone, PartialEq)]
pub enum BrokerDdl<T> {
    Create { authorization: Option<String>, options: T },
    Alter(T),
    Drop,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct BrokerRouteOptions {
    pub service_name: Option<String>,
    pub broker_instance: Option<String>,
    pub lifetime: Option<i64>,
    pub address: Option<String>,
    pub mirror_address: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct BrokerBindingOptions {
    pub service_name: Option<String>,
    pub user: Option<String>,
    pub anonymous: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrokerEndpointState { Started, Stopped, Disabled }

#[derive(Debug, Clone, Default, PartialEq)]
pub struct BrokerEndpointOptions {
    pub state: Option<BrokerEndpointState>,
    pub port: Option<u16>,
    pub ip: Option<String>,
    pub certificate: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssemblyPermissionSet {
    Safe,
    ExternalAccess,
    Unsafe,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ClrStmt {
    CreateExternalType { name: ObjectName, assembly: String, class: String },
    CreateAssembly {
        name: String,
        authorization: Option<String>,
        sources: Vec<Expr>,
        permission_set: Option<AssemblyPermissionSet>,
    },
    AlterAssembly {
        name: String,
        source: Option<Expr>,
        permission_set: Option<AssemblyPermissionSet>,
        visibility: Option<bool>,
    },
    DropAssembly {
        if_exists: bool,
        names: Vec<String>,
        no_dependents: bool,
    },
    CreateAggregate {
        name: ObjectName,
        params: Vec<(String, DataType)>,
        returns: DataType,
        assembly: String,
        class: String,
    },
    DropAggregate {
        if_exists: bool,
        name: ObjectName,
    },
}

// ============================================================================
// Top-level Statement Enum
// ============================================================================

#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq)]
pub enum Statement {
    // --- Queries ---
    Query(Box<Query>),

    /// DDL e comandos de conversa do Service Broker.
    Broker(BrokerStmt),
    Clr(ClrStmt),
    /// CREATE, ALTER ou DROP AVAILABILITY GROUP. Quem executa é o servidor do cluster, nunca o motor.
    AvailabilityGroup { name: String, action: Box<crate::availability::Action> },

    // --- DML ---
    Insert {
        ctes: Vec<Cte>,
        table: ObjectName,
        columns: Vec<String>,
        output: Option<OutputClause>,
        source: InsertSource,
    },
    Update {
        ctes: Vec<Cte>,
        top: Option<TopClause>,
        target: ObjectName,
        assignments: Vec<Assignment>,
        output: Option<OutputClause>,
        from: Vec<TableWithJoins>,
        where_clause: Option<Expr>,
    },
    Delete {
        ctes: Vec<Cte>,
        top: Option<TopClause>,
        target: ObjectName,
        output: Option<OutputClause>,
        from: Vec<TableWithJoins>,
        where_clause: Option<Expr>,
    },
    Merge {
        ctes: Vec<Cte>,
        target: ObjectName,
        target_alias: Option<String>,
        source: TableFactor,
        on: Expr,
        clauses: Vec<MergeClause>,
        output: Option<OutputClause>,
    },
    TruncateTable {
        table: ObjectName,
    },

    // --- DDL ---
    CreateDatabase {
        name: String,
        collation: Option<String>,
        options: Vec<String>,
        ledger: bool,
    },
    AttachDatabase {
        name: String,
        files: Vec<String>,
        rebuild_log: bool,
    },
    AlterDatabase {
        name: String,
        /// Sem a opção `QUERY_STORE`, que vem em `query_store`.
        action: String,
        query_store: Option<QueryStoreChange>,
    },
    /// `ALTER SERVER CONFIGURATION SET PROCESS AFFINITY CPU = AUTO | n[ TO m][, ...] | NUMANODE = ...`
    /// (`None` = AUTO; `Some(cpus)` = CPUs escolhidas). Outras opcoes: aceitas e ignoradas (`Block`).
    AlterServerAffinity {
        cpus: Option<Vec<u32>>,
    },
    DropDatabase {
        if_exists: bool,
        names: Vec<String>,
    },
    Use {
        database: String,
    },
    CreateTable {
        name: ObjectName,
        columns: Vec<ColumnDef>,
        constraints: Vec<TableConstraint>,
        /// `Some` só com `LEDGER = ON`.
        ledger: Option<LedgerOptions>,
    },
    AlterTable {
        name: ObjectName,
        actions: Vec<AlterTableAction>,
    },
    DropTable {
        if_exists: bool,
        names: Vec<ObjectName>,
    },
    CreateIndex {
        unique: bool,
        clustered: Option<bool>,
        drop_existing: bool,
        name: String,
        table: ObjectName,
        columns: Vec<OrderByExpr>,
        include: Vec<String>,
        where_clause: Option<Expr>,
    },
    DropIndex {
        if_exists: bool,
        name: String,
        table: Option<ObjectName>,
    },
    CreateView {
        or_alter: bool,
        name: ObjectName,
        columns: Vec<String>,
        query: Box<Query>,
    },
    AlterView {
        name: ObjectName,
        columns: Vec<String>,
        query: Box<Query>,
    },
    DropView {
        if_exists: bool,
        names: Vec<ObjectName>,
    },
    CreateSchema {
        name: String,
        authorization: Option<String>,
    },
    AlterSchema {
        name: String,
        transfer: ObjectName,
        is_type: bool,
    },
    DropSchema {
        if_exists: bool,
        name: String,
    },
    CreateProcedure {
        or_alter: bool,
        name: ObjectName,
        params: Vec<ProcParam>,
        body: Vec<Statement>,
        external: Option<ExternalName>,
    },
    AlterProcedure {
        name: ObjectName,
        params: Vec<ProcParam>,
        body: Vec<Statement>,
        external: Option<ExternalName>,
    },
    DropProcedure {
        if_exists: bool,
        names: Vec<ObjectName>,
    },
    CreateFunction {
        or_alter: bool,
        name: ObjectName,
        params: Vec<ProcParam>,
        returns: FunctionReturn,
        body: Vec<Statement>,
        external: Option<ExternalName>,
        null_on_null_input: bool,
        /// O corpo cita uma tabela ou procedure temporária.
        uses_temp: bool,
        /// O corpo tem `NEXT VALUE FOR`.
        uses_sequence: bool,
    },
    AlterFunction {
        name: ObjectName,
        params: Vec<ProcParam>,
        returns: FunctionReturn,
        body: Vec<Statement>,
        external: Option<ExternalName>,
        null_on_null_input: bool,
        /// O corpo cita uma tabela ou procedure temporária.
        uses_temp: bool,
        /// O corpo tem `NEXT VALUE FOR`.
        uses_sequence: bool,
    },
    DropFunction {
        if_exists: bool,
        names: Vec<ObjectName>,
    },
    CreateTrigger {
        or_alter: bool,
        name: ObjectName,
        table: ObjectName,
        timing: TriggerTiming,
        events: Vec<TriggerEvent>,
        body: Vec<Statement>,
        external: Option<ExternalName>,
    },
    AlterTrigger {
        name: ObjectName,
        table: ObjectName,
        timing: TriggerTiming,
        events: Vec<TriggerEvent>,
        body: Vec<Statement>,
        external: Option<ExternalName>,
    },
    DropTrigger {
        if_exists: bool,
        names: Vec<ObjectName>,
    },
    CreateSequence {
        name: ObjectName,
        data_type: Option<DataType>,
        start_with: Option<i64>,
        increment_by: Option<i64>,
        min_value: Option<i64>,
        max_value: Option<i64>,
        cycle: Option<bool>,
        cache: Option<i64>,
    },
    DropSequence {
        if_exists: bool,
        names: Vec<ObjectName>,
    },
    CreateSynonym {
        name: ObjectName,
        target: ObjectName,
    },
    DropSynonym {
        if_exists: bool,
        name: ObjectName,
    },

    // --- Procedural ---
    Declare {
        items: Vec<DeclareItem>,
    },
    SetVariable {
        name: String,
        op: AssignOp,
        value: Expr,
    },
    SetOption(SetOption),
    If {
        condition: Expr,
        then_branch: Box<Statement>,
        else_branch: Option<Box<Statement>>,
    },
    While {
        condition: Expr,
        body: Box<Statement>,
    },
    Break,
    Continue,
    Block(Vec<Statement>),
    TryCatch {
        try_body: Vec<Statement>,
        catch_body: Vec<Statement>,
    },
    Throw {
        error_number: Option<Expr>,
        message: Option<Expr>,
        state: Option<Expr>,
    },
    Raiserror {
        message: Expr,
        severity: Expr,
        state: Expr,
        args: Vec<Expr>,
        options: Vec<String>,
    },
    Return(Option<Expr>),
    Goto(String),
    Label(String),
    Exec(ExecStmt),
    Print(Expr),
    Dbcc {
        command: String,
        args: Vec<Expr>,
        options: Vec<String>,
    },

    // --- PAR: tipos definidos pelo usuário e ALTER SEQUENCE (o executor ainda não implementa) ---
    /// `CREATE TYPE s.t FROM base [NULL|NOT NULL]` (alias; `table` None) ou `CREATE TYPE s.t AS TABLE (...)`.
    CreateType {
        name: ObjectName,
        base: Option<DataType>,
        not_null: bool,
        table: Option<(Vec<ColumnDef>, Vec<TableConstraint>)>,
    },
    DropType {
        if_exists: bool,
        names: Vec<ObjectName>,
    },
    /// `ALTER SEQUENCE s.q [RESTART [WITH n]] [INCREMENT BY n] [MINVALUE n] [MAXVALUE n] [CYCLE|NO CYCLE] [CACHE n]`.
    /// `restart`: None = sem RESTART; Some(None) = RESTART sem valor; Some(Some(n)) = RESTART WITH n.
    AlterSequence {
        name: ObjectName,
        restart: Option<Option<i64>>,
        increment_by: Option<i64>,
        min_value: Option<i64>,
        max_value: Option<i64>,
        cycle: Option<bool>,
        cache: Option<i64>,
    },

    // --- W1: cursors / WAITFOR / KILL / RECONFIGURE / EXECUTE AS / triggers / indexes ---
    /// `DECLARE c CURSOR [options] FOR select [FOR UPDATE [OF cols] | FOR READ ONLY]`.
    /// `options`: upper-cased words (LOCAL, GLOBAL, FORWARD_ONLY, SCROLL, STATIC, KEYSET, DYNAMIC,
    /// FAST_FORWARD, READ_ONLY, SCROLL_LOCKS, OPTIMISTIC, TYPE_WARNING, INSENSITIVE, FOR_UPDATE).
    DeclareCursor {
        name: String,
        options: Vec<String>,
        query: Box<Query>,
        update_columns: Vec<String>,
    },
    OpenCursor {
        name: String,
    },
    /// `FETCH [dir] [FROM] c [INTO @a, @b]`. `name` may be a `@cursor_variable`.
    FetchCursor {
        direction: CursorFetchDirection,
        name: String,
        into: Vec<String>,
    },
    CloseCursor {
        name: String,
    },
    DeallocateCursor {
        name: String,
    },
    /// `WAITFOR DELAY 'hh:mm:ss'` / `WAITFOR TIME 'hh:mm:ss'` (value is an expression, e.g. literal or @var).
    WaitFor {
        kind: WaitForKind,
        value: Expr,
    },
    /// `KILL spid [WITH STATUSONLY]`.
    Kill {
        spid: Expr,
    },
    /// `RECONFIGURE [WITH OVERRIDE]`.
    Reconfigure {
        with_override: bool,
    },
    /// `CHECKPOINT [checkpoint_duration]`.
    Checkpoint {
        duration: Option<i64>,
    },
    /// `EXECUTE AS USER|LOGIN = 'x'` / `EXECUTE AS CALLER|OWNER|SELF` (`principal` None for those).
    ExecuteAs {
        kind: ExecuteAsKind,
        principal: Option<String>,
        /// SEC: `WITH NO REVERT`.
        no_revert: bool,
    },
    Revert,
    /// `ENABLE|DISABLE TRIGGER {name[,..]|ALL} ON {table|DATABASE|ALL SERVER}`; `names` empty = ALL,
    /// `on` None = DATABASE / ALL SERVER.
    EnableDisableTrigger {
        enable: bool,
        names: Vec<ObjectName>,
        on: Option<ObjectName>,
    },
    /// `ALTER INDEX {name|ALL} ON table REBUILD|REORGANIZE|DISABLE|SET (...)`; `action` upper-cased first word.
    AlterIndex {
        name: Option<String>,
        table: ObjectName,
        action: String,
    },

    // --- Transactions ---
    BeginTran {
        name: Option<String>,
    },
    Commit {
        name: Option<String>,
    },
    Rollback {
        name: Option<String>,
    },
    SaveTran {
        name: String,
    },

    // --- Security ---
    CreateLogin {
        name: String,
        password: Option<String>,
        options: Vec<(String, String)>,
    },
    AlterLogin {
        name: String,
        password: Option<String>,
        enable: Option<bool>,
        unlock: bool,
        options: Vec<(String, String)>,
    },
    DropLogin {
        name: String,
    },
    CreateUser {
        name: String,
        for_login: Option<String>,
        default_schema: Option<String>,
        without_login: bool,
    },
    AlterUser {
        name: String,
        default_schema: Option<String>,
        new_name: Option<String>,
        login: Option<String>,
    },
    DropUser {
        if_exists: bool,
        name: String,
    },
    CreateRole {
        name: String,
        authorization: Option<String>,
    },
    AlterRole {
        name: String,
        action: AlterRoleAction,
    },
    DropRole {
        if_exists: bool,
        name: String,
    },
    Permission {
        action: PermissionAction,
        permissions: Vec<String>,
        on_object: Option<ObjectName>,
        principals: Vec<String>,
        with_grant_option: bool,
        cascade: bool,
        /// SEC: `GRANT SELECT (a, b) ON t` — colunas (vazio = objeto inteiro).
        columns: Vec<String>,
        /// SEC: classe do securavel (`OBJECT`, `SCHEMA`, `LOGIN`, `USER`, `ROLE`, `DATABASE`...), maiusculas.
        class: Option<String>,
        /// SEC: `... AS principal` (grantor).
        as_principal: Option<String>,
        /// SEC: `REVOKE GRANT OPTION FOR ...`.
        grant_option_for: bool,
    },
    /// SEC: `CREATE SERVER ROLE r [AUTHORIZATION owner]`.
    CreateServerRole {
        name: String,
        authorization: Option<String>,
    },
    /// SEC: `DROP SERVER ROLE r`.
    DropServerRole {
        name: String,
    },
    /// SEC: `ALTER AUTHORIZATION ON DATABASE::db|SCHEMA::s TO p`; `database` e `schema` são None nas outras classes, sem dono a
    /// trocar.
    AlterAuthorization {
        database: Option<String>,
        schema: Option<String>,
        owner: String,
    },
    /// SEC: `ALTER SERVER ROLE r ADD|DROP MEMBER login`.
    AlterServerRole {
        name: String,
        action: AlterRoleAction,
    },
    /// SEC: DDL de criptografia (`CREATE|ALTER|DROP|OPEN|CLOSE` de MASTER KEY, CERTIFICATE, SYMMETRIC KEY,
    /// ASYMMETRIC KEY). `kind` maiusculo (ex.: "MASTER KEY"); `words` = tokens restantes (literais sem aspas).
    CryptoDdl {
        verb: String,
        kind: String,
        name: String,
        words: Vec<String>,
    },

    // --- Backup / Restore ---
    Backup {
        kind: BackupKind,
        database: String,
        to_disk: String,
        options: Vec<BackupOption>,
    },
    Restore {
        kind: RestoreKind,
        database: Option<String>,
        from_disk: String,
        options: Vec<RestoreOption>,
    },
}

impl Statement {
    pub fn external_name(&self) -> Option<&ExternalName> {
        match self {
            Self::CreateProcedure { external, .. }
            | Self::AlterProcedure { external, .. }
            | Self::CreateFunction { external, .. }
            | Self::AlterFunction { external, .. }
            | Self::CreateTrigger { external, .. }
            | Self::AlterTrigger { external, .. } => external.as_ref(),
            _ => None,
        }
    }
}
