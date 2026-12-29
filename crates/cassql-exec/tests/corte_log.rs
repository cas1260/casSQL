//! Queda depois do corte parcial do log e do reuso de páginas livres: a pasta é copiada com o motor aberto e reaberta.

use cassql_exec::{Engine, SessionState};
use cassql_wal::WalRecordType;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

const LINHAS: &str = "SELECT id, v, p FROM t ORDER BY id";
const INICIO: &str = "CREATE QUEUE q1; CREATE SERVICE s1 ON QUEUE q1 ([DEFAULT]); CREATE QUEUE q2; CREATE SERVICE s2 ON QUEUE q2 ([DEFAULT]); \
    CREATE TABLE lixo(p varchar(max)); CREATE TABLE t(id int NOT NULL PRIMARY KEY, v int NULL, p varchar(max) NULL)";

fn pasta(tag: &str) -> PathBuf {
    std::env::temp_dir().join(format!("cassql_corte_{tag}_{}", uuid::Uuid::new_v4()))
}

fn copiar(de: &Path, para: &Path) {
    std::fs::create_dir_all(para).unwrap();
    for item in std::fs::read_dir(de).unwrap().map(Result::unwrap) {
        let destino = para.join(item.file_name());
        if item.file_type().unwrap().is_dir() { copiar(&item.path(), &destino); } else { std::fs::copy(item.path(), destino).unwrap(); }
    }
}

struct Banco {
    dir: PathBuf,
    engine: Engine,
}

impl Banco {
    fn abrir(dir: PathBuf) -> Self {
        let engine = Engine::open_with_buffer_pool(dir.clone(), 256).unwrap_or_else(|e| panic!("abrir: {e}"));
        Self { dir, engine }
    }

    /// Duas filas (marcam o formato e têm reuso de páginas), a tabela `t` com três linhas, uma delas longa, e a que enche o log.
    fn novo(tag: &str) -> Self {
        let banco = Self::abrir(pasta(tag));
        let mut s = banco.engine.new_session();
        banco.run(&mut s, "CREATE DATABASE d");
        banco.run(&mut s, "USE d");
        banco.run(&mut s, INICIO);
        banco.run(&mut s, &format!("INSERT t VALUES (1, 10, '{}'), (2, 20, '{}'), (3, 30, 'curta')", "g".repeat(20_000), "a".repeat(2500)));
        banco
    }

    /// Sessão nova já no banco do teste: o Service Broker nasce ligado só em banco criado, não no `master`.
    fn sessao(&self) -> SessionState {
        let mut s = self.engine.new_session();
        self.run(&mut s, "USE d");
        s
    }

    #[track_caller]
    fn run(&self, sessao: &mut SessionState, sql: &str) {
        self.engine.execute_in_session_strict(sessao, sql).unwrap_or_else(|e| panic!("{sql:.200}: {e}"));
    }

    fn ver(&self, sql: &str) -> String {
        match self.engine.execute_in_session_strict(&mut self.sessao(), sql) {
            Ok(r) => r.rows.iter().map(|l| l.join(",")).collect::<Vec<_>>().join(";"),
            Err(e) => format!("erro {e}"),
        }
    }

    /// A pasta como a queda a deixaria, com o log e as páginas das transações abertas já no disco.
    fn copia(&self) -> PathBuf {
        self.engine.wal.lock().unwrap().flush().unwrap();
        self.engine.catalog.lock().unwrap().storage().commit_flush().unwrap();
        let dir = pasta("copia");
        copiar(&self.dir, &dir);
        dir
    }

    fn cortes_no_log(&self) -> usize {
        self.engine.wal.lock().unwrap().read_all().unwrap().iter().filter(|r| r.rtype == WalRecordType::PartialCut).count()
    }

    /// Enche o log com transações confirmadas até o motor cortá-lo (acima de 32 MB).
    #[track_caller]
    fn cortar(&self) {
        let mut s = self.sessao();
        for _ in 0..40 {
            let antes = self.engine.wal.lock().unwrap().len_bytes();
            self.run(&mut s, "INSERT lixo VALUES (REPLICATE(CAST('x' AS varchar(max)), 1000000))");
            if self.engine.wal.lock().unwrap().len_bytes() < antes {
                return;
            }
        }
        panic!("o log não foi cortado: {} bytes", self.engine.wal.lock().unwrap().len_bytes());
    }

    #[track_caller]
    fn corte_parcial(&self) {
        self.cortar();
        assert_eq!(self.cortes_no_log(), 1, "o corte não foi parcial");
    }

    #[track_caller]
    fn checkdb(&self) {
        let r = self.ver("DBCC CHECKDB (d)");
        assert!(r.ends_with(",OK"), "{r}");
    }

    fn paginas_das_filas(&self) -> Vec<BTreeSet<u64>> {
        let cat = self.engine.catalog.lock().unwrap();
        cat.reusable_table_keys().iter().map(|k| cat.storage_ref().table_pages(k).unwrap().into_iter().collect()).collect()
    }
}

impl Drop for Banco {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Queda agora e, numa segunda cópia, queda de novo no fim da recuperação (antes de gravar o catálogo).
#[track_caller]
fn confere_queda(b: &Banco, consulta: &str, esperado: &str) {
    let dir = b.copia();
    let outra = pasta("copia");
    copiar(&dir, &outra);
    let caido = Banco::abrir(dir);
    assert_eq!(caido.ver(consulta), esperado, "queda");
    caido.checkdb();
    let trava = outra.join("catalog.json.tmp");
    std::fs::create_dir(&trava).unwrap();
    assert!(Engine::open_with_buffer_pool(outra.clone(), 256).is_err(), "a recuperação deveria cair");
    std::fs::remove_dir(trava).unwrap();
    let caido = Banco::abrir(outra);
    assert_eq!(caido.ver(consulta), esperado, "queda durante a recuperação");
    caido.checkdb();
}

/// Transação que mexe nas três linhas de `t` e cria uma quarta.
fn mexer(b: &Banco) -> SessionState {
    let mut a = b.sessao();
    b.run(&mut a, &format!("BEGIN TRAN; UPDATE t SET v = 99, p = 'x' WHERE id = 1; DELETE t WHERE id = 2; INSERT t VALUES (4, 40, '{}')", "n".repeat(9000)));
    a
}

#[test]
fn aberta_antes_do_corte_e_desfeita_e_o_confirmado_fica() {
    let b = Banco::novo("desfeita");
    let original = b.ver(LINHAS);
    let _a = mexer(&b);
    b.run(&mut b.sessao(), "INSERT t VALUES (5, 50, 'antes')");
    b.corte_parcial();
    b.run(&mut b.sessao(), "INSERT t VALUES (6, 60, 'depois')");
    let lixo = b.ver("SELECT COUNT(*) FROM lixo");
    confere_queda(&b, LINHAS, &format!("{original};5,50,antes;6,60,depois"));
    confere_queda(&b, "SELECT COUNT(*) FROM lixo", &lixo);
}

#[test]
fn aberta_grava_depois_do_corte_confirma_e_fica() {
    let b = Banco::novo("confirmada");
    let mut a = mexer(&b);
    b.corte_parcial();
    b.run(&mut a, "UPDATE t SET v = 31 WHERE id = 3; INSERT t VALUES (7, 70, 'fim'); COMMIT");
    let esperado = format!("1,99,x;3,31,curta;4,40,{};7,70,fim", "n".repeat(9000));
    assert_eq!(b.ver(LINHAS), esperado);
    confere_queda(&b, LINHAS, &esperado);
}

#[test]
fn savepoint_antes_do_corte_e_rollback_depois_dele() {
    let b = Banco::novo("savepoint");
    let mut a = b.sessao();
    b.run(&mut a, "BEGIN TRAN; UPDATE t SET v = 11 WHERE id = 1; SAVE TRAN s; DELETE t WHERE id = 2");
    b.corte_parcial();
    b.run(&mut a, "UPDATE t SET p = 'y' WHERE id = 3; INSERT t VALUES (4, 40, 'sai'); ROLLBACK TRAN s");
    b.run(&mut a, "INSERT t VALUES (5, 50, 'fica'); COMMIT");
    let esperado = format!("1,11,{};2,20,{};3,30,curta;5,50,fica", "g".repeat(20_000), "a".repeat(2500));
    assert_eq!(b.ver(LINHAS), esperado);
    confere_queda(&b, LINHAS, &esperado);
}

#[test]
fn segunda_queda_depois_da_recuperacao() {
    let b = Banco::novo("segunda");
    let original = b.ver(LINHAS);
    let _a = mexer(&b);
    b.corte_parcial();
    let dir = b.copia();
    let caido = Banco::abrir(dir);
    assert_eq!(caido.ver(LINHAS), original, "primeira queda");
    confere_queda(&caido, LINHAS, &original);
    caido.run(&mut caido.sessao(), "INSERT t VALUES (5, 50, 'z')");
    confere_queda(&caido, LINHAS, &format!("{original};5,50,z"));
}

/// Envia `n` mensagens numa conversa nova, cada uma começando pelo número dela.
fn enviar(servico: &str, n: usize, tamanho: usize, letra: char) -> String {
    format!("DECLARE @h uniqueidentifier; BEGIN DIALOG @h FROM SERVICE {servico} TO SERVICE '{servico}' ON CONTRACT [DEFAULT] WITH ENCRYPTION = OFF; \
        DECLARE @i int = 100; WHILE @i < {} BEGIN SEND ON CONVERSATION @h (CAST(CONCAT(@i, REPLICATE(CAST('{letra}' AS varchar(max)), {tamanho})) AS varbinary(max))); SET @i = @i + 1 END",
        100 + n)
}

fn mensagens(fila: &str) -> String {
    format!("SELECT CAST(message_body AS varchar(max)) FROM {fila} ORDER BY 1")
}

/// Esvazia `q1` e corta o log: as páginas dela vão para a lista livre. Devolve quais saíram.
#[track_caller]
fn liberar(b: &Banco) -> BTreeSet<u64> {
    let mut s = b.sessao();
    b.run(&mut s, &enviar("s1", 60, 500, 'v'));
    let antes: BTreeSet<u64> = b.paginas_das_filas().into_iter().flatten().collect();
    b.run(&mut s, "RECEIVE TOP (1000) message_body FROM q1");
    assert_eq!(b.ver("SELECT COUNT(*) FROM q1"), "0");
    b.cortar();
    let depois: BTreeSet<u64> = b.paginas_das_filas().into_iter().flatten().collect();
    let livres: BTreeSet<u64> = antes.difference(&depois).copied().collect();
    assert!(livres.len() > 3 && b.engine.catalog.lock().unwrap().storage_ref().has_free_pages(), "nenhuma página liberada: {livres:?}");
    livres
}

#[track_caller]
fn confere_reuso(b: &Banco, livres: &BTreeSet<u64>) {
    let reusadas = b.paginas_das_filas().into_iter().flatten().filter(|p| livres.contains(p)).count();
    assert!(reusadas > 0, "nenhuma página foi reaproveitada");
}

#[test]
fn paginas_liberadas_e_reaproveitadas_sobrevivem_a_queda() {
    let b = Banco::novo("reuso");
    let mut s = b.sessao();
    b.run(&mut s, &enviar("s2", 20, 500, 'o'));
    let outra = b.ver(&mensagens("q2"));
    let linhas = b.ver(LINHAS);
    let livres = liberar(&b);

    // Reuso sem COMMIT, com o log e as páginas no disco.
    let mut a = b.sessao();
    b.run(&mut a, &format!("BEGIN TRAN; {}", enviar("s1", 60, 500, 'u')));
    confere_reuso(&b, &livres);
    let caido = Banco::abrir(b.copia());
    assert_eq!(caido.ver("SELECT COUNT(*) FROM q1"), "0");
    assert_eq!(caido.ver(&mensagens("q2")), outra);
    assert_eq!(caido.ver(LINHAS), linhas);
    caido.checkdb();
    // Depois da queda: enche de novo, corta, libera e reaproveita outra vez.
    caido.run(&mut caido.sessao(), &enviar("s1", 60, 500, 'w'));
    let depois_da_queda = caido.ver(&mensagens("q1"));
    assert_eq!(depois_da_queda.split(';').count(), 60);
    caido.cortar();
    confere_queda(&caido, &mensagens("q1"), &depois_da_queda);
    confere_queda(&caido, &mensagens("q2"), &outra);

    // O reuso confirmado também fica.
    b.run(&mut a, "COMMIT");
    b.run(&mut s, &enviar("s2", 20, 500, 'p'));
    let (q1, q2) = (b.ver(&mensagens("q1")), b.ver(&mensagens("q2")));
    assert_eq!((q1.split(';').count(), q2.split(';').count()), (60, 40));
    confere_queda(&b, &mensagens("q1"), &q1);
    confere_queda(&b, &mensagens("q2"), &q2);
    confere_queda(&b, LINHAS, &linhas);
}

#[test]
fn paginas_de_valor_longo_reaproveitadas_sobrevivem_a_queda() {
    let b = Banco::novo("reuso_lob");
    let mut s = b.sessao();
    b.run(&mut s, &enviar("s2", 3, 20_000, 'o'));
    let outra = b.ver(&mensagens("q2"));
    let linhas = b.ver(LINHAS);
    b.run(&mut s, &enviar("s1", 20, 20_000, 'v'));
    b.run(&mut s, "RECEIVE TOP (1000) message_body FROM q1");
    b.cortar();
    assert!(b.engine.catalog.lock().unwrap().storage_ref().has_free_pages(), "nenhuma página de valor longo liberada");
    let dados = b.dir.join("casdata.db");
    let mut a = b.sessao();
    let lixo = std::fs::metadata(&dados).unwrap().len();
    b.run(&mut a, &format!("BEGIN TRAN; {}", enviar("s1", 20, 20_000, 'u')));
    b.engine.catalog.lock().unwrap().storage().commit_flush().unwrap();
    let cresceu = std::fs::metadata(&dados).unwrap().len() - lixo;
    assert!(cresceu < 20 * 20_000, "as páginas de valor longo não foram reaproveitadas: o arquivo cresceu {cresceu} bytes");
    let caido = Banco::abrir(b.copia());
    assert_eq!(caido.ver("SELECT COUNT(*) FROM q1"), "0");
    assert_eq!(caido.ver(&mensagens("q2")), outra);
    assert_eq!(caido.ver(LINHAS), linhas);
    caido.checkdb();
    b.run(&mut a, "COMMIT");
    let q1 = b.ver(&mensagens("q1"));
    assert_eq!(q1.split(';').count(), 20);
    confere_queda(&b, &mensagens("q1"), &q1);
    confere_queda(&b, &mensagens("q2"), &outra);
}

#[test]
fn rollback_depois_do_corte_e_da_coleta_devolve_as_linhas() {
    for tamanho in [500, 20_000] {
        let b = Banco::novo("rollback");
        let mut s = b.sessao();
        b.run(&mut s, &enviar("s2", 20, tamanho, 'o'));
        let (linhas, fila) = (b.ver(LINHAS), b.ver(&mensagens("q2")));
        assert_eq!(fila.split(';').count(), 20);
        let mut a = mexer(&b);
        b.run(&mut a, "RECEIVE TOP (1000) message_body FROM q2; DELETE t WHERE id = 1");
        assert_eq!(b.engine.execute_in_session_strict(&mut a, "SELECT COUNT(*) FROM q2").unwrap().rows, [["0"]]);
        // Outra sessão esvazia q1: o corte, parcial, recolhe as páginas dela com a transação aberta.
        b.run(&mut s, &enviar("s1", 60, 500, 'v'));
        b.run(&mut s, "RECEIVE TOP (1000) message_body FROM q1");
        b.corte_parcial();
        assert!(b.engine.catalog.lock().unwrap().storage_ref().has_free_pages(), "nenhuma página coletada");
        // Quem reusa as páginas não pode tocar no que a transação aberta vai devolver.
        b.run(&mut s, &enviar("s1", 60, 500, 'w'));
        let q1 = b.ver(&mensagens("q1"));
        confere_queda(&b, LINHAS, &linhas);
        confere_queda(&b, &mensagens("q2"), &fila);
        b.run(&mut a, "ROLLBACK");
        assert_eq!(b.ver(LINHAS), linhas, "{tamanho}");
        assert_eq!(b.ver(&mensagens("q2")), fila, "{tamanho}");
        assert_eq!(b.ver(&mensagens("q1")), q1, "{tamanho}");
        b.checkdb();
        confere_queda(&b, LINHAS, &linhas);
        confere_queda(&b, &mensagens("q2"), &fila);
        confere_queda(&b, &mensagens("q1"), &q1);
    }
}
