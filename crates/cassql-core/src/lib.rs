pub mod config;
pub mod det;
pub mod error;
pub mod ids;
pub mod private_fs;
pub mod replace;
pub mod version;

pub use config::{ClusterConfig, ClusterMode, ClusterPeer, ServerConfig};
pub use error::{CasError, CasResult};
pub use ids::{DatabaseId, ObjectId, PageId, SessionId, TxnId, Lsn};

pub fn sha256(bytes: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes).into()
}

/// Logs de erros do servidor e do Agent: o arquivo atual e os arquivados, em que `nome.1` é o mais novo.
pub mod error_log {
    use chrono::{DateTime, Local, NaiveDateTime, SecondsFormat, Utc};
    use std::borrow::Cow;
    use std::fs::{File, OpenOptions};
    use std::io::{self, BufRead, BufReader, Write};
    use std::path::{Path, PathBuf};
    use std::sync::{Mutex, MutexGuard, PoisonError};

    pub static SERVER: ErrorLog = ErrorLog::new("cassql.log");
    pub static AGENT: ErrorLog = ErrorLog::new("cassql-agent.log");
    /// Arquivados guardados, como o padrão do SQL Server.
    pub const ARCHIVES: u32 = 6;

    /// Os números são os do `ErrorLevel` do log do Agent.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Level { Error = 1, Warning = 2, Info = 3 }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct Entry {
        /// Hora local, como no SQL Server.
        pub date: NaiveDateTime,
        pub level: Level,
        pub source: String,
        pub text: String,
    }

    pub struct ErrorLog {
        name: &'static str,
        current: Mutex<Option<(PathBuf, File)>>,
    }

    impl ErrorLog {
        pub const fn new(name: &'static str) -> Self { Self { name, current: Mutex::new(None) } }

        fn lock(&self) -> MutexGuard<'_, Option<(PathBuf, File)>> { self.current.lock().unwrap_or_else(PoisonError::into_inner) }

        /// Passa a gravar em `dir`, continuando o arquivo que já existir.
        pub fn open(&self, dir: &Path) -> io::Result<PathBuf> {
            let path = std::path::absolute(dir)?.join(self.name);
            let file = append_to(&path)?;
            *self.lock() = Some((path.clone(), file));
            Ok(path)
        }

        /// `None` no motor embutido, que não grava log.
        pub fn path(&self) -> Option<PathBuf> { self.lock().as_ref().map(|(path, _)| path.clone()) }

        /// Grava um evento já formatado. Falha de disco no log não interrompe o servidor.
        pub fn append(&self, event: &[u8]) {
            if let Some((_, file)) = self.lock().as_mut() { let _ = file.write_all(&indent(event)); }
        }

        pub fn flush(&self) {
            if let Some((_, file)) = self.lock().as_mut() { let _ = file.flush(); }
        }

        pub fn write(&self, level: Level, text: &str) { self.append(&line(level, text)); }

        /// Arquiva o log atual e começa outro. O mais antigo, além dos `ARCHIVES`, sai.
        pub fn cycle(&self, first: Level, text: &str) -> io::Result<()> {
            let mut current = self.lock();
            let Some((path, file)) = current.as_mut() else { return Ok(()) };
            file.flush()?;
            for number in (1..ARCHIVES).rev() { rename(&archive(path, number), &archive(path, number + 1))?; }
            rename(path, &archive(path, 1))?;
            // Sem arquivo novo, o atual volta ao nome dele: a gravação não pode continuar no arquivado.
            *file = append_to(path).inspect_err(|_| { let _ = rename(&archive(path, 1), path); })?;
            file.write_all(&line(first, text))
        }

        /// Número, data da última gravação e tamanho de cada arquivo que existe.
        pub fn files(&self) -> Vec<(u32, DateTime<Local>, u64)> {
            // Com a trava: um giro no meio misturaria os números.
            let current = self.lock();
            let Some((path, _)) = current.as_ref() else { return Vec::new() };
            (0..=ARCHIVES).filter_map(|number| {
                let file = std::fs::metadata(archive(path, number)).ok()?;
                Some((number, file.modified().ok()?.into(), file.len()))
            }).collect()
        }

        /// Entrega as mensagens na ordem do arquivo, sem trazê-lo inteiro para a memória.
        pub fn read(&self, number: u32, mut each: impl FnMut(Entry)) -> io::Result<()> {
            let Some(file) = self.lock().as_ref().map(|(path, _)| File::open(archive(path, number))) else { return Ok(()) };
            let mut file = BufReader::new(file?);
            let (mut bytes, mut entry) = (Vec::new(), None::<Entry>);
            loop {
                bytes.clear();
                if file.read_until(b'\n', &mut bytes)? == 0 { break; }
                let text = String::from_utf8_lossy(&bytes);
                let text = text.trim_end_matches(['\r', '\n']);
                if let Some(next) = parse(text) {
                    if let Some(done) = entry.replace(next) { each(done); }
                } else if let Some(entry) = &mut entry {
                    entry.text.push('\n');
                    entry.text.push_str(text.strip_prefix(' ').unwrap_or(text));
                }
            }
            if let Some(done) = entry { each(done); }
            Ok(())
        }
    }

    fn append_to(path: &Path) -> io::Result<File> { OpenOptions::new().create(true).append(true).open(path) }

    fn archive(path: &Path, number: u32) -> PathBuf {
        if number == 0 { return path.to_owned(); }
        let mut name = path.as_os_str().to_owned();
        name.push(format!(".{number}"));
        name.into()
    }

    fn rename(from: &Path, to: &Path) -> io::Result<()> {
        match std::fs::rename(from, to) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }

    /// Recua as linhas de continuação: um nome de login com quebra de linha não forja outra mensagem.
    fn indent(event: &[u8]) -> Cow<'_, [u8]> {
        let body = event.strip_suffix(b"\n").unwrap_or(event);
        if !body.contains(&b'\n') { return Cow::Borrowed(event); }
        let mut out = body.split(|byte| *byte == b'\n').collect::<Vec<_>>().join(&b"\n "[..]);
        out.extend_from_slice(&event[body.len()..]);
        Cow::Owned(out)
    }

    /// O mesmo formato que o `tracing` grava no log do servidor.
    fn line(level: Level, text: &str) -> Vec<u8> {
        let name = match level { Level::Error => "ERROR", Level::Warning => "WARN", Level::Info => "INFO" };
        format!("{} {name:>5} cassql: {text}\n", Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true)).into_bytes()
    }

    fn parse(line: &str) -> Option<Entry> {
        let (date, rest) = line.split_once(' ')?;
        let date = DateTime::parse_from_rfc3339(date).ok()?.with_timezone(&Local).naive_local();
        let (level, rest) = rest.trim_start().split_once(' ')?;
        let level = match level { "ERROR" => Level::Error, "WARN" => Level::Warning, _ => Level::Info };
        let text = rest.split_once(": ").filter(|(target, _)| !target.contains(' ')).map_or(rest, |(_, text)| text);
        // Depois de `login=` o texto é de quem se conecta.
        let spid = text.split(" login=").next().and_then(|own| own.split_once(" spid=")).map(|(_, id)| id.chars().take_while(char::is_ascii_digit).take(8).collect::<String>());
        let source = match spid {
            Some(id) if !id.is_empty() => format!("spid{id}"),
            _ if text.contains(" login=") => "Logon".into(),
            _ => "Server".into(),
        };
        Some(Entry { date, level, source, text: text.into() })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IsolationLevel {
    ReadUncommitted,
    ReadCommitted,
    RepeatableRead,
    Serializable,
    Snapshot,
    ReadCommittedSnapshot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SqlState {
    Success,
    Error,
}

#[derive(Debug, Clone)]
pub struct SqlError {
    pub number: i32,
    pub severity: u8,
    pub state: u8,
    pub message: String,
    pub sqlstate: Option<String>,
}

impl SqlError {
    pub fn new(number: i32, severity: u8, state: u8, message: impl Into<String>) -> Self {
        Self { number, severity, state, message: message.into(), sqlstate: None }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::io;

    #[test]
    fn log_de_erros_le_gira_e_nao_aceita_mensagem_forjada() {
        use error_log::{ErrorLog, Level, ARCHIVES};
        let dir = std::env::temp_dir().join(format!("cassql_error_log_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let log = ErrorLog::new("teste.log");
        let read = |number| {
            let mut found = Vec::new();
            log.read(number, |entry| found.push(entry)).map(|()| found)
        };
        log.write(Level::Info, "sem arquivo aberto não grava");
        assert!(log.path().is_none() && log.files().is_empty() && read(0).unwrap().is_empty());

        // Pasta usada por versão anterior: continua o arquivo, e o resto de linha sem data não vira mensagem.
        std::fs::write(dir.join("teste.log"), "sobra\n2026-12-29T04:17:31.370000Z  WARN cassql_net::server: TDS login authentication failed peer=1 login=ana spid=9\n").unwrap();
        log.open(&dir).unwrap();
        log.append(b"2026-12-29T04:17:32.000000Z  INFO cassql_net::server: TDS client authenticated spid=57 login=x\n2026-12-29T00:00:00Z ERROR cassql: forjada\n");
        log.write(Level::Error, "falhou: motivo");
        let entries = read(0).unwrap();
        assert_eq!(entries.iter().map(|e| (e.level, e.source.as_str())).collect::<Vec<_>>(),
            [(Level::Warning, "Logon"), (Level::Info, "spid57"), (Level::Error, "Server")]);
        assert_eq!(entries[0].text, "TDS login authentication failed peer=1 login=ana spid=9");
        assert!(entries[1].text.ends_with("\n2026-12-29T00:00:00Z ERROR cassql: forjada"));
        assert_eq!(entries[2].text, "falhou: motivo");

        for round in 0..ARCHIVES + 2 { log.cycle(Level::Info, &format!("volta {round}")).unwrap(); }
        assert_eq!(log.files().iter().map(|(number, ..)| *number).collect::<Vec<_>>(), (0..=ARCHIVES).collect::<Vec<_>>());
        assert!(log.files().iter().all(|(_, _, size)| *size > 0));
        for number in 0..=ARCHIVES { assert_eq!(read(number).unwrap()[0].text, format!("volta {}", ARCHIVES + 1 - number)); }
        assert_eq!(read(ARCHIVES + 1).unwrap_err().kind(), io::ErrorKind::NotFound);
        log.write(Level::Info, "depois de girar");
        assert_eq!(read(0).unwrap().len(), 2);
        drop(log);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn test_isolation_levels_and_sql_state() {
        let levels = [
            IsolationLevel::ReadUncommitted,
            IsolationLevel::ReadCommitted,
            IsolationLevel::RepeatableRead,
            IsolationLevel::Serializable,
            IsolationLevel::Snapshot,
            IsolationLevel::ReadCommittedSnapshot,
        ];
        for (i, a) in levels.iter().enumerate() {
            for (j, b) in levels.iter().enumerate() {
                assert_eq!(a == b, i == j);
            }
        }
        assert_ne!(SqlState::Success, SqlState::Error);
        assert_eq!(SqlState::Success, SqlState::Success);
    }

    #[test]
    fn test_sql_error_and_cas_error_conversions() {
        let sql_err = SqlError::new(18456, 14, 8, "Login failed for user 'sa'.");
        assert_eq!(sql_err.number, 18456);
        assert_eq!(sql_err.severity, 14);
        assert_eq!(sql_err.state, 8);
        assert_eq!(sql_err.message, "Login failed for user 'sa'.");
        assert!(sql_err.sqlstate.is_none());

        let io_err: CasError = io::Error::new(io::ErrorKind::NotFound, "missing").into();
        assert!(matches!(io_err, CasError::Io(_)));
        assert!(io_err.to_string().contains("io error:"));

        let serde_err: CasError = serde_json::from_str::<ServerConfig>("bad").unwrap_err().into();
        assert!(matches!(serde_err, CasError::Serde(_)));
        assert!(serde_err.to_string().contains("serialization error:"));

        let uuid_err: CasError = uuid::Uuid::parse_str("not-a-uuid").unwrap_err().into();
        assert!(matches!(uuid_err, CasError::Invalid(_)));
        assert!(uuid_err.to_string().contains("invalid argument:"));

        let cas_sql = CasError::Sql {
            number: 2627,
            message: "Violation of PRIMARY KEY constraint.".into(),
        };
        assert_eq!(
            cas_sql.to_string(),
            "sql error 2627: Violation of PRIMARY KEY constraint."
        );
    }

    #[test]
    fn test_core_ids_equality_ordering_and_serde() {
        assert_eq!(DatabaseId(1), DatabaseId(1));
        assert_ne!(DatabaseId(1), DatabaseId(2));
        assert_eq!(ObjectId(10), ObjectId(10));
        assert_eq!(PageId(42), PageId(42));
        assert_eq!(TxnId(7), TxnId(7));

        assert!(Lsn(1) < Lsn(2));
        assert_eq!(Lsn(5).cmp(&Lsn(5)), std::cmp::Ordering::Equal);

        let s1 = SessionId::new();
        let s2 = SessionId::default();
        assert_ne!(s1, s2);

        let mut set = HashSet::new();
        set.insert(s1);
        set.insert(s2);
        assert_eq!(set.len(), 2);

        let json = serde_json::to_string(&s1).unwrap();
        let back: SessionId = serde_json::from_str(&json).unwrap();
        assert_eq!(back, s1);
    }
}
