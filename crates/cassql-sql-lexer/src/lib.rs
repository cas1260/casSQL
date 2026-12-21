use cassql_core::{CasError, CasResult};

/// Source location span (1-based line and column, 0-based byte/char offset).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Span {
    pub line: usize,
    pub col: usize,
    pub offset: usize,
    pub len: usize,
}

/// A token paired with its source location span.
#[derive(Debug, Clone, PartialEq)]
pub struct SpannedToken {
    pub token: Token,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Token {
    // --- DQL / DML keywords ---
    Select,
    Distinct,
    All,
    Top,
    Percent,
    Ties,
    Into,
    From,
    Where,
    Group,
    By,
    Having,
    Order,
    Asc,
    Desc,
    Offset,
    Row,
    Rows,
    Fetch,
    Next,
    First,
    Only,
    Union,
    Except,
    Intersect,
    For,
    Json,
    Xml,
    Path,
    Auto,
    Raw,
    Explicit,
    With,
    As,
    Join,
    Inner,
    Left,
    Right,
    Full,
    Outer,
    Cross,
    Apply,
    On,
    Rollup,
    Cube,
    Grouping,
    Sets,
    Over,
    Partition,
    Range,
    Unbounded,
    Preceding,
    Following,
    Current,
    Insert,
    Values,
    Default,
    Output,
    Update,
    Set,
    Delete,
    Merge,
    Using,
    Matched,
    Source,
    Target,
    Then,
    Truncate,
    Option,

    // --- Expression / Predicate keywords ---
    And,
    Or,
    Not,
    Is,
    Null,
    In,
    Between,
    Like,
    Escape,
    Exists,
    Any,
    Some,
    Case,
    When,
    Else,
    End,
    Cast,
    Convert,
    TryCast,
    TryConvert,
    Collate,

    // --- Aggregate keywords (kept for backward compatibility; also valid as function names) ---
    Count,
    Sum,
    Avg,
    Min,
    Max,

    // --- DDL keywords ---
    Create,
    Alter,
    Drop,
    Database,
    Use,
    Table,
    Add,
    Column,
    Constraint,
    Primary,
    Key,
    Foreign,
    References,
    Unique,
    Check,
    Identity,
    Clustered,
    NonClustered,
    Index,
    Include,
    View,
    Schema,
    Procedure,
    Proc,
    Function,
    Returns,
    Trigger,
    After,
    Instead,
    Of,
    Sequence,
    Start,
    Increment,
    MinValue,
    MaxValue,
    Cycle,
    Cache,
    Synonym,
    Persisted,
    Cascade,
    No,
    Action,
    If,
    Transfer,

    // --- SQL Server Data Type keywords ---
    TinyInt,
    SmallInt,
    Int,
    BigInt,
    Bit,
    Decimal,
    Numeric,
    Money,
    SmallMoney,
    Float,
    Real,
    Char,
    Varchar,
    NChar,
    Nvarchar,
    Binary,
    VarBinary,
    Text,
    NText,
    Image,
    Date,
    Time,
    DateTime,
    DateTime2,
    SmallDateTime,
    DateTimeOffset,
    UniqueIdentifier,
    SqlVariant,
    RowVersion,
    Timestamp,

    // --- Procedural / Control Flow keywords ---
    Declare,
    Begin,
    While,
    Break,
    Continue,
    Try,
    Catch,
    Throw,
    Raiserror,
    Return,
    Goto,
    Exec,
    Execute,
    Print,
    Dbcc,
    Off,
    Out,
    ReadOnly,
    Nocount,
    XactAbort,
    IdentityInsert,
    Isolation,
    Level,
    Read,
    Uncommitted,
    Committed,
    Repeatable,
    Serializable,
    Snapshot,

    // --- Transaction keywords ---
    Commit,
    Rollback,
    Tran,
    Transaction,
    Save,
    Work,

    // --- Security keywords ---
    Login,
    User,
    Role,
    Password,
    Grant,
    Deny,
    Revoke,
    To,
    Authorization,
    Public,
    Member,
    Enable,
    Disable,
    Unlock,
    Without,

    // --- Backup / Restore keywords ---
    Backup,
    Restore,
    Log,
    Disk,
    Move,
    Replace,
    Recovery,
    NoRecovery,
    Standby,
    File,
    Stats,
    Checksum,
    StopAt,
    HeaderOnly,
    FileListOnly,
    VerifyOnly,
    LabelOnly,
    Differential,
    Compression,
    NoCompression,
    Init,
    NoInit,
    Format,
    NoFormat,
    CopyOnly,
    Name,
    Description,

    // --- Batch separator ---
    Go,

    // --- Punctuation & Operators ---
    LParen,
    RParen,
    Comma,
    Semicolon,
    Colon,
    ColonColon,
    Dot,
    At,
    Star,
    Plus,
    Minus,
    Slash,
    PercentOp,
    Ampersand,
    Pipe,
    /// `||` (concatenação de strings ANSI, SQL Server 2025)
    Concat,
    Caret,
    Tilde,
    Eq,
    Ne,
    Lt,
    Gt,
    Le,
    Ge,
    PlusEq,
    MinusEq,
    StarEq,
    SlashEq,
    PercentEq,
    AmpEq,
    PipeEq,
    /// `||=` (atribuição composta de concatenação, SQL Server 2025)
    ConcatEq,
    CaretEq,

    // --- Literals & Identifiers ---
    Ident(String),
    QuotedIdent(String),
    StringLit(String),
    NStringLit(String),
    HexLit(String),
    Number(String),

    // --- End of Input ---
    Eof,
}

impl Token {
    /// Returns the canonical lowercase keyword text for keyword tokens, or `None` for non-keywords.
    pub fn keyword_str(&self) -> Option<&'static str> {
        match self {
            Token::Select => Some("select"),
            Token::Distinct => Some("distinct"),
            Token::All => Some("all"),
            Token::Top => Some("top"),
            Token::Percent => Some("percent"),
            Token::Ties => Some("ties"),
            Token::Into => Some("into"),
            Token::From => Some("from"),
            Token::Where => Some("where"),
            Token::Group => Some("group"),
            Token::By => Some("by"),
            Token::Having => Some("having"),
            Token::Order => Some("order"),
            Token::Asc => Some("asc"),
            Token::Desc => Some("desc"),
            Token::Offset => Some("offset"),
            Token::Row => Some("row"),
            Token::Rows => Some("rows"),
            Token::Fetch => Some("fetch"),
            Token::Next => Some("next"),
            Token::First => Some("first"),
            Token::Only => Some("only"),
            Token::Union => Some("union"),
            Token::Except => Some("except"),
            Token::Intersect => Some("intersect"),
            Token::For => Some("for"),
            Token::Json => Some("json"),
            Token::Xml => Some("xml"),
            Token::Path => Some("path"),
            Token::Auto => Some("auto"),
            Token::Raw => Some("raw"),
            Token::Explicit => Some("explicit"),
            Token::With => Some("with"),
            Token::As => Some("as"),
            Token::Join => Some("join"),
            Token::Inner => Some("inner"),
            Token::Left => Some("left"),
            Token::Right => Some("right"),
            Token::Full => Some("full"),
            Token::Outer => Some("outer"),
            Token::Cross => Some("cross"),
            Token::Apply => Some("apply"),
            Token::On => Some("on"),
            Token::Rollup => Some("rollup"),
            Token::Cube => Some("cube"),
            Token::Grouping => Some("grouping"),
            Token::Sets => Some("sets"),
            Token::Over => Some("over"),
            Token::Partition => Some("partition"),
            Token::Range => Some("range"),
            Token::Unbounded => Some("unbounded"),
            Token::Preceding => Some("preceding"),
            Token::Following => Some("following"),
            Token::Current => Some("current"),
            Token::Insert => Some("insert"),
            Token::Values => Some("values"),
            Token::Default => Some("default"),
            Token::Output => Some("output"),
            Token::Update => Some("update"),
            Token::Set => Some("set"),
            Token::Delete => Some("delete"),
            Token::Merge => Some("merge"),
            Token::Using => Some("using"),
            Token::Matched => Some("matched"),
            Token::Source => Some("source"),
            Token::Target => Some("target"),
            Token::Then => Some("then"),
            Token::Truncate => Some("truncate"),
            Token::Option => Some("option"),
            Token::And => Some("and"),
            Token::Or => Some("or"),
            Token::Not => Some("not"),
            Token::Is => Some("is"),
            Token::Null => Some("null"),
            Token::In => Some("in"),
            Token::Between => Some("between"),
            Token::Like => Some("like"),
            Token::Escape => Some("escape"),
            Token::Exists => Some("exists"),
            Token::Any => Some("any"),
            Token::Some => Some("some"),
            Token::Case => Some("case"),
            Token::When => Some("when"),
            Token::Else => Some("else"),
            Token::End => Some("end"),
            Token::Cast => Some("cast"),
            Token::Convert => Some("convert"),
            Token::TryCast => Some("try_cast"),
            Token::TryConvert => Some("try_convert"),
            Token::Collate => Some("collate"),
            Token::Count => Some("count"),
            Token::Sum => Some("sum"),
            Token::Avg => Some("avg"),
            Token::Min => Some("min"),
            Token::Max => Some("max"),
            Token::Create => Some("create"),
            Token::Alter => Some("alter"),
            Token::Drop => Some("drop"),
            Token::Database => Some("database"),
            Token::Use => Some("use"),
            Token::Table => Some("table"),
            Token::Add => Some("add"),
            Token::Column => Some("column"),
            Token::Constraint => Some("constraint"),
            Token::Primary => Some("primary"),
            Token::Key => Some("key"),
            Token::Foreign => Some("foreign"),
            Token::References => Some("references"),
            Token::Unique => Some("unique"),
            Token::Check => Some("check"),
            Token::Identity => Some("identity"),
            Token::Clustered => Some("clustered"),
            Token::NonClustered => Some("nonclustered"),
            Token::Index => Some("index"),
            Token::Include => Some("include"),
            Token::View => Some("view"),
            Token::Schema => Some("schema"),
            Token::Procedure => Some("procedure"),
            Token::Proc => Some("proc"),
            Token::Function => Some("function"),
            Token::Returns => Some("returns"),
            Token::Trigger => Some("trigger"),
            Token::After => Some("after"),
            Token::Instead => Some("instead"),
            Token::Of => Some("of"),
            Token::Sequence => Some("sequence"),
            Token::Start => Some("start"),
            Token::Increment => Some("increment"),
            Token::MinValue => Some("minvalue"),
            Token::MaxValue => Some("maxvalue"),
            Token::Cycle => Some("cycle"),
            Token::Cache => Some("cache"),
            Token::Synonym => Some("synonym"),
            Token::Persisted => Some("persisted"),
            Token::Cascade => Some("cascade"),
            Token::No => Some("no"),
            Token::Action => Some("action"),
            Token::If => Some("if"),
            Token::Transfer => Some("transfer"),
            Token::TinyInt => Some("tinyint"),
            Token::SmallInt => Some("smallint"),
            Token::Int => Some("int"),
            Token::BigInt => Some("bigint"),
            Token::Bit => Some("bit"),
            Token::Decimal => Some("decimal"),
            Token::Numeric => Some("numeric"),
            Token::Money => Some("money"),
            Token::SmallMoney => Some("smallmoney"),
            Token::Float => Some("float"),
            Token::Real => Some("real"),
            Token::Char => Some("char"),
            Token::Varchar => Some("varchar"),
            Token::NChar => Some("nchar"),
            Token::Nvarchar => Some("nvarchar"),
            Token::Binary => Some("binary"),
            Token::VarBinary => Some("varbinary"),
            Token::Text => Some("text"),
            Token::NText => Some("ntext"),
            Token::Image => Some("image"),
            Token::Date => Some("date"),
            Token::Time => Some("time"),
            Token::DateTime => Some("datetime"),
            Token::DateTime2 => Some("datetime2"),
            Token::SmallDateTime => Some("smalldatetime"),
            Token::DateTimeOffset => Some("datetimeoffset"),
            Token::UniqueIdentifier => Some("uniqueidentifier"),
            Token::SqlVariant => Some("sql_variant"),
            Token::RowVersion => Some("rowversion"),
            Token::Timestamp => Some("timestamp"),
            Token::Declare => Some("declare"),
            Token::Begin => Some("begin"),
            Token::While => Some("while"),
            Token::Break => Some("break"),
            Token::Continue => Some("continue"),
            Token::Try => Some("try"),
            Token::Catch => Some("catch"),
            Token::Throw => Some("throw"),
            Token::Raiserror => Some("raiserror"),
            Token::Return => Some("return"),
            Token::Goto => Some("goto"),
            Token::Exec => Some("exec"),
            Token::Execute => Some("execute"),
            Token::Print => Some("print"),
            Token::Dbcc => Some("dbcc"),
            Token::Off => Some("off"),
            Token::Out => Some("out"),
            Token::ReadOnly => Some("readonly"),
            Token::Nocount => Some("nocount"),
            Token::XactAbort => Some("xact_abort"),
            Token::IdentityInsert => Some("identity_insert"),
            Token::Isolation => Some("isolation"),
            Token::Level => Some("level"),
            Token::Read => Some("read"),
            Token::Uncommitted => Some("uncommitted"),
            Token::Committed => Some("committed"),
            Token::Repeatable => Some("repeatable"),
            Token::Serializable => Some("serializable"),
            Token::Snapshot => Some("snapshot"),
            Token::Commit => Some("commit"),
            Token::Rollback => Some("rollback"),
            Token::Tran => Some("tran"),
            Token::Transaction => Some("transaction"),
            Token::Save => Some("save"),
            Token::Work => Some("work"),
            Token::Login => Some("login"),
            Token::User => Some("user"),
            Token::Role => Some("role"),
            Token::Password => Some("password"),
            Token::Grant => Some("grant"),
            Token::Deny => Some("deny"),
            Token::Revoke => Some("revoke"),
            Token::To => Some("to"),
            Token::Authorization => Some("authorization"),
            Token::Public => Some("public"),
            Token::Member => Some("member"),
            Token::Enable => Some("enable"),
            Token::Disable => Some("disable"),
            Token::Unlock => Some("unlock"),
            Token::Without => Some("without"),
            Token::Backup => Some("backup"),
            Token::Restore => Some("restore"),
            Token::Log => Some("log"),
            Token::Disk => Some("disk"),
            Token::Move => Some("move"),
            Token::Replace => Some("replace"),
            Token::Recovery => Some("recovery"),
            Token::NoRecovery => Some("norecovery"),
            Token::Standby => Some("standby"),
            Token::File => Some("file"),
            Token::Stats => Some("stats"),
            Token::Checksum => Some("checksum"),
            Token::StopAt => Some("stopat"),
            Token::HeaderOnly => Some("headeronly"),
            Token::FileListOnly => Some("filelistonly"),
            Token::VerifyOnly => Some("verifyonly"),
            Token::LabelOnly => Some("labelonly"),
            Token::Differential => Some("differential"),
            Token::Compression => Some("compression"),
            Token::NoCompression => Some("no_compression"),
            Token::Init => Some("init"),
            Token::NoInit => Some("noinit"),
            Token::Format => Some("format"),
            Token::NoFormat => Some("noformat"),
            Token::CopyOnly => Some("copy_only"),
            Token::Name => Some("name"),
            Token::Description => Some("description"),
            Token::Go => Some("go"),
            _ => None,
        }
    }

    /// Returns true if this token is a strictly reserved clause/statement keyword
    /// that must not be consumed as an implicit alias or unquoted column identifier.
    pub fn is_reserved_clause_keyword(&self) -> bool {
        matches!(
            self,
            Token::Select
                | Token::From
                | Token::Where
                | Token::Group
                | Token::Having
                | Token::Order
                | Token::Union
                | Token::Except
                | Token::Intersect
                | Token::Join
                | Token::Inner
                | Token::Left
                | Token::Right
                | Token::Full
                | Token::Outer
                | Token::Cross
                | Token::Apply
                | Token::On
                | Token::Into
                | Token::Values
                | Token::Set
                | Token::When
                | Token::Then
                | Token::Else
                | Token::End
                | Token::And
                | Token::Or
                | Token::Not
                | Token::Is
                | Token::In
                | Token::Between
                | Token::Like
                | Token::As
                | Token::For
                | Token::Offset
                | Token::Fetch
                | Token::Option
                | Token::Output
                | Token::Using
                | Token::With
                | Token::By
                | Token::Asc
                | Token::Desc
                | Token::Over
                | Token::Case
                | Token::Cast
                | Token::Convert
                | Token::TryCast
                | Token::TryConvert
                | Token::Exists
                | Token::Null
                | Token::Distinct
                | Token::Top
                | Token::Insert
                | Token::Update
                | Token::Delete
                | Token::Merge
                | Token::Create
                | Token::Alter
                | Token::Drop
                | Token::Begin
                | Token::Commit
                | Token::Rollback
                | Token::If
                | Token::While
                | Token::Return
                | Token::Declare
                | Token::Exec
                | Token::Execute
                | Token::Print
                | Token::Try
                | Token::Catch
                | Token::Throw
                | Token::Raiserror
                | Token::Break
                | Token::Continue
                | Token::Goto
                | Token::Truncate
                | Token::Use
                | Token::Backup
                | Token::Restore
                | Token::Grant
                | Token::Deny
                | Token::Revoke
                | Token::Dbcc
                | Token::Save
                | Token::Go
                | Token::Collate
        )
    }
}

// PAR: estado por THREAD (não global): não vaza entre sessões. O parse e quem lê a linha
// (`Engine::execute_batches_inner`, que a copia para `session.raised`) rodam na mesma thread de execução;
// o servidor formata o erro em outra thread, por isso a linha viaja na sessão, não aqui.
// ponytail: o ideal é a linha dentro de `CasError::Sql`, mas mudar a variante quebra todo `match` em
// exec/net que a desestrutura sem `..` (cassql-core é de outro pacote).
thread_local! {
    static ERROR_LINE: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static LINE_BASE: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// PAR: linhas em branco removidas no início do lote (somadas à linha do erro; o SQL Server conta
/// a partir do início do lote, não do primeiro token).
pub fn set_line_base(base: usize) {
    LINE_BASE.with(|c| c.set(base));
}

/// PAR: zera a linha de erro pendente (chamar antes de analisar um lote).
pub fn reset_error_line() {
    ERROR_LINE.with(|c| c.set(0));
}

/// PAR: grava a linha (1-based, relativa ao lote) do último erro de sintaxe desta thread.
pub fn set_error_line(line: usize) {
    let base = LINE_BASE.with(|c| c.get());
    ERROR_LINE.with(|c| c.set(line + base));
}

/// PAR: devolve e zera a linha do último erro de sintaxe desta thread (None se não houve).
pub fn take_error_line() -> Option<usize> {
    ERROR_LINE.with(|c| {
        let v = c.replace(0);
        if v == 0 { None } else { Some(v) }
    })
}

pub struct Lexer {
    input: Vec<char>,
    pos: usize,
    line: usize,
    col: usize,
}

impl Lexer {
    pub fn new(input: &str) -> Self {
        Self {
            input: input.chars().collect(),
            pos: 0,
            line: 1,
            col: 1,
        }
    }

    fn peek(&self) -> Option<char> {
        self.input.get(self.pos).copied()
    }

    fn peek_at(&self, offset: usize) -> Option<char> {
        self.input.get(self.pos + offset).copied()
    }

    fn advance(&mut self) -> Option<char> {
        let c = self.input.get(self.pos).copied()?;
        self.pos += 1;
        if c == '\n' {
            self.line += 1;
            self.col = 1;
        } else {
            self.col += 1;
        }
        Some(c)
    }

    /// PAR: erro com número/mensagem exatos do SQL Server (105 aspas abertas, 113 comentário aberto, 102 caractere).
    fn err_num(&self, line: usize, number: i32, message: String) -> CasError {
        set_error_line(line);
        CasError::Sql { number, message }
    }


    pub fn tokenize_spanned(mut self) -> CasResult<Vec<SpannedToken>> {
        let mut toks = Vec::new();
        loop {
            self.skip_ws_and_comments()?;
            let start_pos = self.pos;
            let start_line = self.line;
            let start_col = self.col;

            let Some(c) = self.peek() else {
                toks.push(SpannedToken {
                    token: Token::Eof,
                    span: Span {
                        line: start_line,
                        col: start_col,
                        offset: start_pos,
                        len: 0,
                    },
                });
                break;
            };

            let token = if c == '\'' {
                self.read_string(false)?
            } else if (c == 'N' || c == 'n') && self.peek_at(1) == Some('\'') {
                self.advance(); // consume N/n
                self.read_string(true)?
            } else if c == '[' || c == '"' {
                self.read_quoted_ident()?
            } else if c == '0' && matches!(self.peek_at(1), Some('x') | Some('X')) {
                self.read_hex_literal()
            } else if c.is_ascii_digit()
                || (c == '.' && self.peek_at(1).is_some_and(|n| n.is_ascii_digit()))
            {
                self.read_number()
            } else if c == '@' {
                if self.peek_at(1).is_some_and(|n| {
                    n.is_ascii_alphabetic() || n == '_' || n == '@' || n == '#' || n == '$'
                }) {
                    self.read_ident_or_keyword()
                } else {
                    self.advance();
                    Token::At
                }
            } else if c.is_ascii_alphabetic() || c == '_' || c == '#' {
                self.read_ident_or_keyword()
            } else if c == '$'
                && self.peek_at(1).is_some_and(|n| n.is_ascii_digit() || n == '.')
                && (self.peek_at(1) != Some('.') || self.peek_at(2).is_some_and(|d| d.is_ascii_digit()))
            {
                // PAR: literal money `$10.50`, `$.5` => número (valor money exato fica a cargo do conversor)
                // ponytail: vira Number decimal (não preserva o tipo money); add Token::MoneyLit se precisar do tipo.
                self.advance();
                self.read_number()
            } else if c == '$' && self.peek_at(1).is_some_and(|n| n.is_ascii_alphabetic()) {
                // `$action`, `$identity`, `$rowguid`, `$partition` pseudo-columns
                self.read_ident_or_keyword()
            } else {
                self.read_punct()?
            };

            let len = self.pos - start_pos;
            toks.push(SpannedToken {
                token,
                span: Span {
                    line: start_line,
                    col: start_col,
                    offset: start_pos,
                    len,
                },
            });
        }
        Ok(toks)
    }

    fn skip_ws_and_comments(&mut self) -> CasResult<()> {
        while let Some(c) = self.peek() {
            if c.is_whitespace() {
                self.advance();
                continue;
            }
            // Line comment: -- ...
            if c == '-' && self.peek_at(1) == Some('-') {
                self.advance();
                self.advance();
                while let Some(ch) = self.peek() {
                    if ch == '\n' {
                        break;
                    }
                    self.advance();
                }
                continue;
            }
            // Nested block comment: /* /* */ */
            if c == '/' && self.peek_at(1) == Some('*') {
                let start_line = self.line;
                let start_col = self.col;
                self.advance();
                self.advance();
                let mut depth = 1usize;
                while depth > 0 {
                    match self.peek() {
                        None => {
                            let _ = start_col;
                            return Err(self.err_num(
                                start_line,
                                113,
                                "Missing end comment mark '*/'.".to_string(),
                            ));
                        }
                        Some('/') if self.peek_at(1) == Some('*') => {
                            self.advance();
                            self.advance();
                            depth += 1;
                        }
                        Some('*') if self.peek_at(1) == Some('/') => {
                            self.advance();
                            self.advance();
                            depth -= 1;
                        }
                        _ => {
                            self.advance();
                        }
                    }
                }
                continue;
            }
            break;
        }
        Ok(())
    }

    fn read_string(&mut self, unicode: bool) -> CasResult<Token> {
        let start_line = self.line;
        let start_col = self.col;
        self.advance(); // opening '
        let mut s = String::new();
        while let Some(c) = self.advance() {
            if c == '\'' {
                if self.peek() == Some('\'') {
                    self.advance();
                    s.push('\'');
                    continue;
                }
                return Ok(if unicode {
                    Token::NStringLit(s)
                } else {
                    Token::StringLit(s)
                });
            }
            s.push(c);
        }
        let _ = start_col;
        Err(self.err_num(
            start_line,
            105,
            format!("Unclosed quotation mark after the character string '{}'.", s),
        ))
    }

    fn read_quoted_ident(&mut self) -> CasResult<Token> {
        let start_line = self.line;
        let start_col = self.col;
        let open = self.advance().unwrap();
        let close = if open == '[' { ']' } else { '"' };
        let mut s = String::new();
        while let Some(c) = self.advance() {
            if c == close {
                if self.peek() == Some(close) {
                    // ]] or "" escape
                    self.advance();
                    s.push(close);
                    continue;
                }
                return Ok(Token::QuotedIdent(s));
            }
            s.push(c);
        }
        let _ = start_col;
        Err(self.err_num(
            start_line,
            105,
            format!("Unclosed quotation mark after the character string '{}{}'.", open, s),
        ))
    }

    fn read_hex_literal(&mut self) -> Token {
        self.advance(); // '0'
        self.advance(); // 'x' or 'X'
        let mut hex = String::new();
        while let Some(c) = self.peek() {
            if c.is_ascii_hexdigit() {
                hex.push(c);
                self.advance();
            } else {
                break;
            }
        }
        Token::HexLit(hex)
    }

    fn read_number(&mut self) -> Token {
        let mut s = String::new();
        let mut seen_dot = false;

        // Integer part or leading dot
        while let Some(c) = self.peek() {
            if c.is_ascii_digit() {
                s.push(c);
                self.advance();
            } else if c == '.' && !seen_dot {
                // Only consume '.' as decimal point if not followed by another '.' (range)
                // Leading dot was already verified to be followed by a digit.
                if self.peek_at(1) == Some('.') {
                    break;
                }
                seen_dot = true;
                s.push(c);
                self.advance();
            } else {
                break;
            }
        }

        // Optional exponent: e/E followed by optional +/- and at least one digit
        if let Some(e @ ('e' | 'E')) = self.peek() {
            let next1 = self.peek_at(1);
            let next2 = self.peek_at(2);
            let valid_exp = match next1 {
                Some(d) if d.is_ascii_digit() => true,
                Some('+' | '-') if next2.is_some_and(|d| d.is_ascii_digit()) => true,
                _ => false,
            };
            if valid_exp {
                s.push(e);
                self.advance();
                if let Some(sign @ ('+' | '-')) = self.peek() {
                    s.push(sign);
                    self.advance();
                }
                while let Some(d) = self.peek() {
                    if d.is_ascii_digit() {
                        s.push(d);
                        self.advance();
                    } else {
                        break;
                    }
                }
            }
        }

        Token::Number(s)
    }

    fn read_ident_or_keyword(&mut self) -> Token {
        let mut word = String::new();
        while let Some(c) = self.peek() {
            if c.is_alphanumeric() || c == '_' || c == '@' || c == '#' || c == '$' {
                word.push(c);
                self.advance();
            } else {
                break;
            }
        }
        keyword_or_ident(word)
    }

    fn read_punct(&mut self) -> CasResult<Token> {
        let start_line = self.line;
        let c = self.advance().unwrap();
        match c {
            '(' => Ok(Token::LParen),
            ')' => Ok(Token::RParen),
            ',' => Ok(Token::Comma),
            ';' => Ok(Token::Semicolon),
            '.' => Ok(Token::Dot),
            '@' => Ok(Token::At),
            '~' => Ok(Token::Tilde),
            ':' => {
                if self.peek() == Some(':') {
                    self.advance();
                    Ok(Token::ColonColon)
                } else {
                    Ok(Token::Colon)
                }
            }
            '+' => {
                if self.peek() == Some('=') {
                    self.advance();
                    Ok(Token::PlusEq)
                } else {
                    Ok(Token::Plus)
                }
            }
            '-' => {
                if self.peek() == Some('=') {
                    self.advance();
                    Ok(Token::MinusEq)
                } else {
                    Ok(Token::Minus)
                }
            }
            '*' => {
                if self.peek() == Some('=') {
                    self.advance();
                    Ok(Token::StarEq)
                } else {
                    Ok(Token::Star)
                }
            }
            '/' => {
                if self.peek() == Some('=') {
                    self.advance();
                    Ok(Token::SlashEq)
                } else {
                    Ok(Token::Slash)
                }
            }
            '%' => {
                if self.peek() == Some('=') {
                    self.advance();
                    Ok(Token::PercentEq)
                } else {
                    Ok(Token::PercentOp)
                }
            }
            '&' => {
                if self.peek() == Some('=') {
                    self.advance();
                    Ok(Token::AmpEq)
                } else {
                    Ok(Token::Ampersand)
                }
            }
            '|' => {
                if self.peek() == Some('=') {
                    self.advance();
                    Ok(Token::PipeEq)
                } else if self.peek() == Some('|') && self.peek_at(1) == Some('=') {
                    // SQL Server 2025: `||=` atribuição composta de concatenação
                    self.advance();
                    self.advance();
                    Ok(Token::ConcatEq)
                } else if self.peek() == Some('|') {
                    // SQL Server 2025: `||` concatenação ANSI
                    self.advance();
                    Ok(Token::Concat)
                } else {
                    Ok(Token::Pipe)
                }
            }
            '^' => {
                if self.peek() == Some('=') {
                    self.advance();
                    Ok(Token::CaretEq)
                } else {
                    Ok(Token::Caret)
                }
            }
            '=' => Ok(Token::Eq),
            '!' => match self.peek() {
                Some('=') => {
                    self.advance();
                    Ok(Token::Ne)
                }
                Some('<') => {
                    self.advance();
                    Ok(Token::Ge)
                }
                Some('>') => {
                    self.advance();
                    Ok(Token::Le)
                }
                _ => Err(self.err_num(start_line, 102, "Incorrect syntax near '!'.".to_string())),
            },
            '<' => match self.peek() {
                Some('=') => {
                    self.advance();
                    Ok(Token::Le)
                }
                Some('>') => {
                    self.advance();
                    Ok(Token::Ne)
                }
                _ => Ok(Token::Lt),
            },
            '>' => {
                if self.peek() == Some('=') {
                    self.advance();
                    Ok(Token::Ge)
                } else {
                    Ok(Token::Gt)
                }
            }
            _ => Err(self.err_num(start_line, 102, format!("Incorrect syntax near '{}'.", c))),
        }
    }
}

/// Tokenize SQL input into a flat vector of tokens ending with `Token::Eof`.
pub fn tokenize(input: &str) -> CasResult<Vec<Token>> {
    let spanned = tokenize_spanned(input)?;
    Ok(spanned.into_iter().map(|st| st.token).collect())
}

/// Tokenize SQL input into tokens paired with source line/column spans.
pub fn tokenize_spanned(input: &str) -> CasResult<Vec<SpannedToken>> {
    Lexer::new(input).tokenize_spanned()
}

/// Split a T-SQL script into batches separated by `GO [count]` on its own line.
/// Properly ignores `GO` inside string literals, bracketed/double-quoted identifiers,
/// line comments (`--`), and nested block comments (`/* ... */`).
pub fn split_batches(sql: &str) -> Vec<String> {
    split_batches_with_lines(sql).into_iter().map(|(_, b)| b).collect()
}

/// PAR: como `split_batches`, mas devolve também quantas linhas iniciais (em branco) foram removidas
/// de cada lote, para o número de linha dos erros ficar relativo ao lote como no SQL Server.
pub fn split_batches_with_lines(sql: &str) -> Vec<(usize, String)> {
    let batches = split_batches_raw(sql);
    batches
        .into_iter()
        .map(|b| {
            let lead = b.len() - b.trim_start().len();
            let skipped = b[..lead].matches('\n').count();
            (skipped, b.trim().to_string())
        })
        .collect()
}

fn split_batches_raw(sql: &str) -> Vec<String> {
    let mut batches = Vec::new();
    let mut current = String::new();
    let mut in_string = false;
    let mut in_bracket = false;
    let mut in_dquote = false;
    let mut block_comment_depth: usize = 0;

    for raw_line in sql.split_inclusive('\n') {
        let line_no_nl = raw_line.trim_end_matches(&['\r', '\n'][..]);

        // Only consider GO separator when not inside any multiline string, quoted ident, or block comment
        if !in_string && !in_bracket && !in_dquote && block_comment_depth == 0 {
            if let Some(repeat_count) = parse_go_separator_line(line_no_nl) {
                if !current.trim().is_empty() {
                    for _ in 0..repeat_count {
                        batches.push(current.clone());
                    }
                }
                current.clear();
                continue;
            }
        }

        // Scan line to update multiline lexer state
        let chars: Vec<char> = line_no_nl.chars().collect();
        let mut i = 0;
        while i < chars.len() {
            let c = chars[i];
            if block_comment_depth > 0 {
                if c == '/' && i + 1 < chars.len() && chars[i + 1] == '*' {
                    block_comment_depth += 1;
                    i += 2;
                    continue;
                }
                if c == '*' && i + 1 < chars.len() && chars[i + 1] == '/' {
                    block_comment_depth -= 1;
                    i += 2;
                    continue;
                }
                i += 1;
                continue;
            }
            if in_string {
                if c == '\'' {
                    if i + 1 < chars.len() && chars[i + 1] == '\'' {
                        i += 2;
                        continue;
                    }
                    in_string = false;
                }
                i += 1;
                continue;
            }
            if in_bracket {
                if c == ']' {
                    if i + 1 < chars.len() && chars[i + 1] == ']' {
                        i += 2;
                        continue;
                    }
                    in_bracket = false;
                }
                i += 1;
                continue;
            }
            if in_dquote {
                if c == '"' {
                    if i + 1 < chars.len() && chars[i + 1] == '"' {
                        i += 2;
                        continue;
                    }
                    in_dquote = false;
                }
                i += 1;
                continue;
            }

            // Normal code state
            if c == '-' && i + 1 < chars.len() && chars[i + 1] == '-' {
                break; // rest of line is comment
            }
            if c == '/' && i + 1 < chars.len() && chars[i + 1] == '*' {
                block_comment_depth = 1;
                i += 2;
                continue;
            }
            if c == '\'' {
                in_string = true;
            } else if c == '[' {
                in_bracket = true;
            } else if c == '"' {
                in_dquote = true;
            }
            i += 1;
        }

        current.push_str(raw_line);
    }

    if !current.trim().is_empty() {
        batches.push(current);
    }

    batches
}

/// Checks if a line is a standalone `GO [count] [-- comment]` batch separator.
fn parse_go_separator_line(line: &str) -> Option<usize> {
    let trimmed = line.trim();
    // Strip trailing -- comment
    let code = match trimmed.find("--") {
        Some(idx) => trimmed[..idx].trim(),
        None => trimmed,
    };
    let mut parts = code.split_whitespace();
    let first = parts.next()?;
    if !first.eq_ignore_ascii_case("go") {
        return None;
    }
    match parts.next() {
        None => Some(1),
        Some(count_str) => {
            if parts.next().is_some() {
                return None;
            }
            let count = count_str.parse::<usize>().ok()?;
            if count == 0 {
                None
            } else {
                Some(count)
            }
        }
    }
}

/// Classify a bare word (e.g. the content of `[nvarchar]`) as a keyword token or an identifier.
pub fn lookup_keyword(w: &str) -> Token {
    keyword_or_ident(w.to_string())
}

fn keyword_or_ident(w: String) -> Token {
    if w.starts_with('@') || w.starts_with('#') {
        return Token::Ident(w);
    }
    let lower = w.to_ascii_lowercase();
    match lower.as_str() {
        // DQL / DML
        "select" => Token::Select,
        "distinct" => Token::Distinct,
        "all" => Token::All,
        "top" => Token::Top,
        "percent" => Token::Percent,
        "ties" => Token::Ties,
        "into" => Token::Into,
        "from" => Token::From,
        "where" => Token::Where,
        "group" => Token::Group,
        "by" => Token::By,
        "having" => Token::Having,
        "order" => Token::Order,
        "asc" => Token::Asc,
        "desc" => Token::Desc,
        "offset" => Token::Offset,
        "row" => Token::Row,
        "rows" => Token::Rows,
        "fetch" => Token::Fetch,
        "next" => Token::Next,
        "first" => Token::First,
        "only" => Token::Only,
        "union" => Token::Union,
        "except" => Token::Except,
        "intersect" => Token::Intersect,
        "for" => Token::For,
        "json" => Token::Json,
        "xml" => Token::Xml,
        "path" => Token::Path,
        "auto" => Token::Auto,
        "raw" => Token::Raw,
        "explicit" => Token::Explicit,
        "with" => Token::With,
        "as" => Token::As,
        "join" => Token::Join,
        "inner" => Token::Inner,
        "left" => Token::Left,
        "right" => Token::Right,
        "full" => Token::Full,
        "outer" => Token::Outer,
        "cross" => Token::Cross,
        "apply" => Token::Apply,
        "on" => Token::On,
        "rollup" => Token::Rollup,
        "cube" => Token::Cube,
        "grouping" => Token::Grouping,
        "sets" => Token::Sets,
        "over" => Token::Over,
        "partition" => Token::Partition,
        "range" => Token::Range,
        "unbounded" => Token::Unbounded,
        "preceding" => Token::Preceding,
        "following" => Token::Following,
        "current" => Token::Current,
        "insert" => Token::Insert,
        "values" => Token::Values,
        "default" => Token::Default,
        "output" => Token::Output,
        "update" => Token::Update,
        "set" => Token::Set,
        "delete" => Token::Delete,
        "merge" => Token::Merge,
        "using" => Token::Using,
        "matched" => Token::Matched,
        "source" => Token::Source,
        "target" => Token::Target,
        "then" => Token::Then,
        "truncate" => Token::Truncate,
        "option" => Token::Option,

        // Expressions / predicates
        "and" => Token::And,
        "or" => Token::Or,
        "not" => Token::Not,
        "is" => Token::Is,
        "null" => Token::Null,
        "in" => Token::In,
        "between" => Token::Between,
        "like" => Token::Like,
        "escape" => Token::Escape,
        "exists" => Token::Exists,
        "any" => Token::Any,
        "some" => Token::Some,
        "case" => Token::Case,
        "when" => Token::When,
        "else" => Token::Else,
        "end" => Token::End,
        "cast" => Token::Cast,
        "convert" => Token::Convert,
        "try_cast" => Token::TryCast,
        "try_convert" => Token::TryConvert,
        "collate" => Token::Collate,

        // Aggregates
        "count" => Token::Count,
        "sum" => Token::Sum,
        "avg" => Token::Avg,
        "min" => Token::Min,
        "max" => Token::Max,

        // DDL
        "create" => Token::Create,
        "alter" => Token::Alter,
        "drop" => Token::Drop,
        "database" => Token::Database,
        "use" => Token::Use,
        "table" => Token::Table,
        "add" => Token::Add,
        "column" => Token::Column,
        "constraint" => Token::Constraint,
        "primary" => Token::Primary,
        "key" => Token::Key,
        "foreign" => Token::Foreign,
        "references" => Token::References,
        "unique" => Token::Unique,
        "check" => Token::Check,
        "identity" => Token::Identity,
        "clustered" => Token::Clustered,
        "nonclustered" => Token::NonClustered,
        "index" => Token::Index,
        "include" => Token::Include,
        "view" => Token::View,
        "schema" => Token::Schema,
        "procedure" => Token::Procedure,
        "proc" => Token::Proc,
        "function" => Token::Function,
        "returns" => Token::Returns,
        "trigger" => Token::Trigger,
        "after" => Token::After,
        "instead" => Token::Instead,
        "of" => Token::Of,
        "sequence" => Token::Sequence,
        "start" => Token::Start,
        "increment" => Token::Increment,
        "minvalue" => Token::MinValue,
        "maxvalue" => Token::MaxValue,
        "cycle" => Token::Cycle,
        "cache" => Token::Cache,
        "synonym" => Token::Synonym,
        "persisted" => Token::Persisted,
        "cascade" => Token::Cascade,
        "no" => Token::No,
        "action" => Token::Action,
        "if" => Token::If,
        "transfer" => Token::Transfer,

        // Types
        "tinyint" => Token::TinyInt,
        "smallint" => Token::SmallInt,
        "int" | "integer" => Token::Int,
        "bigint" => Token::BigInt,
        "bit" => Token::Bit,
        "decimal" | "dec" => Token::Decimal,
        "numeric" => Token::Numeric,
        "money" => Token::Money,
        "smallmoney" => Token::SmallMoney,
        "float" => Token::Float,
        "real" => Token::Real,
        "char" | "character" => Token::Char,
        "varchar" => Token::Varchar,
        "nchar" => Token::NChar,
        "nvarchar" => Token::Nvarchar,
        "binary" => Token::Binary,
        "varbinary" => Token::VarBinary,
        "text" => Token::Text,
        "ntext" => Token::NText,
        "image" => Token::Image,
        "date" => Token::Date,
        "time" => Token::Time,
        "datetime" => Token::DateTime,
        "datetime2" => Token::DateTime2,
        "smalldatetime" => Token::SmallDateTime,
        "datetimeoffset" => Token::DateTimeOffset,
        "uniqueidentifier" => Token::UniqueIdentifier,
        "sql_variant" => Token::SqlVariant,
        "rowversion" => Token::RowVersion,
        "timestamp" => Token::Timestamp,

        // Procedural
        "declare" => Token::Declare,
        "begin" => Token::Begin,
        "while" => Token::While,
        "break" => Token::Break,
        "continue" => Token::Continue,
        "try" => Token::Try,
        "catch" => Token::Catch,
        "throw" => Token::Throw,
        "raiserror" => Token::Raiserror,
        "return" => Token::Return,
        "goto" => Token::Goto,
        "exec" => Token::Exec,
        "execute" => Token::Execute,
        "print" => Token::Print,
        "dbcc" => Token::Dbcc,
        "off" => Token::Off,
        "out" => Token::Out,
        "readonly" => Token::ReadOnly,
        "nocount" => Token::Nocount,
        "xact_abort" => Token::XactAbort,
        "identity_insert" => Token::IdentityInsert,
        "isolation" => Token::Isolation,
        "level" => Token::Level,
        "read" => Token::Read,
        "uncommitted" => Token::Uncommitted,
        "committed" => Token::Committed,
        "repeatable" => Token::Repeatable,
        "serializable" => Token::Serializable,
        "snapshot" => Token::Snapshot,

        // Transactions
        "commit" => Token::Commit,
        "rollback" => Token::Rollback,
        "tran" => Token::Tran,
        "transaction" => Token::Transaction,
        "save" => Token::Save,
        "work" => Token::Work,

        // Security
        "login" => Token::Login,
        "user" => Token::User,
        "role" => Token::Role,
        "password" => Token::Password,
        "grant" => Token::Grant,
        "deny" => Token::Deny,
        "revoke" => Token::Revoke,
        "to" => Token::To,
        "authorization" => Token::Authorization,
        "public" => Token::Public,
        "member" => Token::Member,
        "enable" => Token::Enable,
        "disable" => Token::Disable,
        "unlock" => Token::Unlock,
        "without" => Token::Without,

        // Backup / Restore
        "backup" => Token::Backup,
        "restore" => Token::Restore,
        "log" => Token::Log,
        "disk" => Token::Disk,
        "move" => Token::Move,
        "replace" => Token::Replace,
        "recovery" => Token::Recovery,
        "norecovery" => Token::NoRecovery,
        "standby" => Token::Standby,
        "file" => Token::File,
        "stats" => Token::Stats,
        "checksum" => Token::Checksum,
        "stopat" => Token::StopAt,
        "headeronly" => Token::HeaderOnly,
        "filelistonly" => Token::FileListOnly,
        "verifyonly" => Token::VerifyOnly,
        "labelonly" => Token::LabelOnly,
        "differential" => Token::Differential,
        "compression" => Token::Compression,
        "no_compression" => Token::NoCompression,
        "init" => Token::Init,
        "noinit" => Token::NoInit,
        "format" => Token::Format,
        "noformat" => Token::NoFormat,
        "copy_only" => Token::CopyOnly,
        "name" => Token::Name,
        "description" => Token::Description,

        // Batch separator
        "go" => Token::Go,

        _ => Token::Ident(w),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_number_plus_minus_bug_fixed() {
        let toks = tokenize("1+2-3").unwrap();
        assert_eq!(
            toks,
            vec![
                Token::Number("1".into()),
                Token::Plus,
                Token::Number("2".into()),
                Token::Minus,
                Token::Number("3".into()),
                Token::Eof,
            ]
        );
    }

    #[test]
    fn test_scientific_and_decimal_numbers() {
        let toks = tokenize("1e10 1.5E+3 2.5e-2 .5 42. a.b").unwrap();
        assert_eq!(
            toks,
            vec![
                Token::Number("1e10".into()),
                Token::Number("1.5E+3".into()),
                Token::Number("2.5e-2".into()),
                Token::Number(".5".into()),
                Token::Number("42.".into()),
                Token::Ident("a".into()),
                Token::Dot,
                Token::Ident("b".into()),
                Token::Eof,
            ]
        );
    }

    #[test]
    fn test_strings_unicode_and_hex() {
        let toks = tokenize("'hello ''world''' N'café' n'it''s' 0xDEADBEEF 0x").unwrap();
        assert_eq!(
            toks,
            vec![
                Token::StringLit("hello 'world'".into()),
                Token::NStringLit("café".into()),
                Token::NStringLit("it's".into()),
                Token::HexLit("DEADBEEF".into()),
                Token::HexLit("".into()),
                Token::Eof,
            ]
        );
    }

    #[test]
    fn test_quoted_and_bracketed_idents() {
        let toks = tokenize("[my]]table] \"col\"\"name\" [select]").unwrap();
        assert_eq!(
            toks,
            vec![
                Token::QuotedIdent("my]table".into()),
                Token::QuotedIdent("col\"name".into()),
                Token::QuotedIdent("select".into()),
                Token::Eof,
            ]
        );
    }

    #[test]
    fn test_nested_block_and_line_comments() {
        let sql = "SELECT /* outer /* inner */ still comment */ 1 -- line comment\n+ 2";
        let toks = tokenize(sql).unwrap();
        assert_eq!(
            toks,
            vec![
                Token::Select,
                Token::Number("1".into()),
                Token::Plus,
                Token::Number("2".into()),
                Token::Eof,
            ]
        );
    }

    #[test]
    fn test_unterminated_comment_and_string_errors() {
        assert!(tokenize("/* outer /* inner */").is_err());
        assert!(tokenize("'unterminated").is_err());
        assert!(tokenize("[unterminated").is_err());
        assert!(tokenize("\"unterminated").is_err());
    }

    #[test]
    fn test_operators_and_compound_assign() {
        let toks = tokenize("% & | ^ ~ += -= *= /= %= != <> <= >= :: :").unwrap();
        assert_eq!(
            toks,
            vec![
                Token::PercentOp,
                Token::Ampersand,
                Token::Pipe,
                Token::Caret,
                Token::Tilde,
                Token::PlusEq,
                Token::MinusEq,
                Token::StarEq,
                Token::SlashEq,
                Token::PercentEq,
                Token::Ne,
                Token::Ne,
                Token::Le,
                Token::Ge,
                Token::ColonColon,
                Token::Colon,
                Token::Eof,
            ]
        );
    }

    #[test]
    fn test_concat_pipes_vs_bitor() {
        let toks = tokenize("a | b || c |= d ||| e").unwrap();
        assert_eq!(
            toks,
            vec![
                Token::Ident("a".into()),
                Token::Pipe,
                Token::Ident("b".into()),
                Token::Concat,
                Token::Ident("c".into()),
                Token::PipeEq,
                Token::Ident("d".into()),
                Token::Concat,
                Token::Pipe,
                Token::Ident("e".into()),
                Token::Eof,
            ]
        );
        // `||=` é um token; `|=` e `|| =` (com espaço) continuam como antes
        let toks = tokenize("a ||= b |= c || = d |||= e").unwrap();
        assert_eq!(
            toks,
            vec![
                Token::Ident("a".into()),
                Token::ConcatEq,
                Token::Ident("b".into()),
                Token::PipeEq,
                Token::Ident("c".into()),
                Token::Concat,
                Token::Eq,
                Token::Ident("d".into()),
                Token::Concat,
                Token::PipeEq,
                Token::Ident("e".into()),
                Token::Eof,
            ]
        );
    }

    #[test]
    fn test_spans_line_col() {
        let toks = tokenize_spanned("SELECT\n  a + 1").unwrap();
        assert_eq!(toks[0].span.line, 1);
        assert_eq!(toks[0].span.col, 1);
        assert_eq!(toks[1].token, Token::Ident("a".into()));
        assert_eq!(toks[1].span.line, 2);
        assert_eq!(toks[1].span.col, 3);
        assert_eq!(toks[2].token, Token::Plus);
        assert_eq!(toks[2].span.line, 2);
        assert_eq!(toks[2].span.col, 5);
    }

    #[test]
    fn test_type_keywords() {
        let sql = "tinyint smallint int bigint bit decimal numeric money smallmoney float real \
                   char varchar nchar nvarchar binary varbinary text ntext image date time \
                   datetime datetime2 smalldatetime datetimeoffset uniqueidentifier xml \
                   sql_variant rowversion timestamp max";
        let toks = tokenize(sql).unwrap();
        assert_eq!(toks.len(), 33); // 32 keywords + Eof
        assert_eq!(toks[0], Token::TinyInt);
        assert_eq!(toks[31], Token::Max);
    }

    #[test]
    fn test_split_batches_go() {
        let script = "\
SELECT 1;
GO
SELECT 'line1
GO
line2';
/*
GO
*/
GO 2
SELECT 3;
";
        let batches = split_batches(script);
        assert_eq!(batches.len(), 4);
        assert_eq!(batches[0], "SELECT 1;");
        assert!(batches[1].contains("line1\nGO\nline2"));
        assert_eq!(batches[1], batches[2]); // repeated 2 times by GO 2
        assert_eq!(batches[3], "SELECT 3;");
    }

    #[test]
    fn test_variables_not_keywords() {
        let toks = tokenize("@select @@version #table ##global").unwrap();
        assert_eq!(
            toks,
            vec![
                Token::Ident("@select".into()),
                Token::Ident("@@version".into()),
                Token::Ident("#table".into()),
                Token::Ident("##global".into()),
                Token::Eof,
            ]
        );
    }

    #[test]
    fn test_n_identifier_vs_unicode_string() {
        let toks = tokenize("SELECT N, n, N'hi' FROM t").unwrap();
        assert_eq!(
            toks,
            vec![
                Token::Select,
                Token::Ident("N".into()),
                Token::Comma,
                Token::Ident("n".into()),
                Token::Comma,
                Token::NStringLit("hi".into()),
                Token::From,
                Token::Ident("t".into()),
                Token::Eof,
            ]
        );
    }

    #[test]
    fn test_split_batches_crlf_and_comments() {
        let script = "SELECT 1\r\ngo -- separator comment\r\n/* /* nested\r\nGO\r\n*/ */\r\nSELECT 2\r\nGO\r\nGO\r\n";
        let batches = split_batches(script);
        assert_eq!(batches.len(), 2);
        assert_eq!(batches[0], "SELECT 1");
        assert!(batches[1].contains("SELECT 2"));
    }

    // PAR: erros no formato do SQL Server e linhas relativas ao lote
    #[test]
    fn par_lex_errors_are_sql_server_style() {
        reset_error_line();
        match tokenize_spanned("SELECT 1\nSELECT 'abc") {
            Err(CasError::Sql { number: 105, message }) => {
                assert!(message.starts_with("Unclosed quotation mark after the character string 'abc"), "{}", message)
            }
            other => panic!("{:?}", other.map(|_| ())),
        }
        assert_eq!(take_error_line(), Some(2));
        assert!(matches!(tokenize_spanned("SELECT 1 /* x"), Err(CasError::Sql { number: 113, .. })));
        assert!(matches!(tokenize_spanned("SELECT [abc"), Err(CasError::Sql { number: 105, .. })));
        assert!(matches!(tokenize_spanned("SELECT 1 ` 2"), Err(CasError::Sql { number: 102, .. })));
    }

    #[test]
    fn par_money_literal_and_go_lines() {
        let toks = tokenize("SELECT $10.50, $.5").unwrap();
        assert!(toks.contains(&Token::Number("10.50".into())) && toks.contains(&Token::Number(".5".into())));
        let b = split_batches_with_lines("\n\nSELECT 1\nGO 2\nSELECT 2");
        assert_eq!(b[0].0, 2);
        assert_eq!(b.len(), 3);
        assert_eq!(split_batches("SELECT 1 -- x\nGO -- fim\nSELECT 2"), vec!["SELECT 1 -- x".to_string(), "SELECT 2".to_string()]);
    }}
