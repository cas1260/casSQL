//! Recuperação depois de queda: a pasta é copiada com o motor aberto, às vezes com só parte das páginas gravadas, e reaberta.

use cassql_exec::{Engine, SessionState};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const PAGINA: usize = 8192;

fn pasta(tag: &str) -> PathBuf {
    std::env::temp_dir().join(format!("cassql_recuperacao_{tag}_{}", uuid::Uuid::new_v4()))
}

fn copiar(de: &Path, para: &Path) {
    std::fs::create_dir_all(para).unwrap();
    for item in std::fs::read_dir(de).unwrap().map(Result::unwrap) {
        let destino = para.join(item.file_name());
        if item.file_type().unwrap().is_dir() { copiar(&item.path(), &destino); } else { std::fs::copy(item.path(), destino).unwrap(); }
    }
}

/// Tira do WAL os últimos `n` registros: a queda veio antes de eles chegarem ao disco.
fn cortar_wal(dir: &Path, n: usize) {
    let path = dir.join("caswal.log");
    let wal = std::fs::read(&path).unwrap();
    let (mut inicios, mut pos) = (Vec::new(), 0);
    while pos < wal.len() {
        inicios.push(pos);
        pos += 8 + u32::from_le_bytes(wal[pos..pos + 4].try_into().unwrap()) as usize;
    }
    std::fs::write(path, &wal[..inicios[inicios.len() - n]]).unwrap();
}

/// Recuperação interrompida depois de gravar as páginas e antes do catálogo e do corte do WAL.
fn recuperar_ate_a_queda(dir: &Path, paginas: usize) {
    assert!(!recuperar_ate(dir, "catalog.json", paginas));
}

/// Recuperação que cai ao gravar `arquivo`: o que ela grava antes dele fica no disco. Devolve se ela terminou, sem gravá-lo.
fn recuperar_ate(dir: &Path, arquivo: &str, paginas: usize) -> bool {
    let trava = dir.join(format!("{arquivo}.tmp"));
    std::fs::create_dir(&trava).unwrap();
    let terminou = Engine::open_with_buffer_pool(dir.to_path_buf(), paginas).is_ok();
    std::fs::remove_dir(trava).unwrap();
    terminou
}

/// Recuperação completa, e o WAL de antes dela ainda no lugar: a queda veio entre o checkpoint e o corte.
fn refazer_recuperacao(dir: &Path, paginas: usize) {
    let wal = std::fs::read(dir.join("caswal.log")).unwrap();
    drop(Engine::open_with_buffer_pool(dir.to_path_buf(), paginas).unwrap_or_else(|e| panic!("abrir: {e}")));
    std::fs::write(dir.join("caswal.log"), wal).unwrap();
}

/// Queda entre o checkpoint da recuperação e o corte do WAL, que fica como ela o deixou: igual ao de antes ou, se alguma linha foi
/// para lugar novo, com o registro dela no fim. O log avisa nesse intervalo, e o WAL é copiado ali.
fn cair_antes_de_cortar_o_wal(dir: &Path, paginas: usize) {
    let wal = dir.join("caswal.log");
    ANTES_DO_CORTE.set(Some((wal.clone(), std::fs::read(&wal).unwrap())));
    com_log(|| drop(Engine::open_with_buffer_pool(dir.to_path_buf(), paginas).unwrap_or_else(|e| panic!("abrir: {e}"))));
    std::fs::write(&wal, ANTES_DO_CORTE.take().unwrap().1).unwrap();
}

/// Copia a pasta quando este texto sai no log: a queda veio ali. Guarda texto, origem e destino.
type QuedaNoLog = Option<(&'static str, PathBuf, PathBuf)>;
thread_local!(static QUEDA_NO_LOG: std::cell::RefCell<QuedaNoLog> = const { std::cell::RefCell::new(None) });
thread_local!(static ANTES_DO_CORTE: std::cell::RefCell<Option<(PathBuf, Vec<u8>)>> = const { std::cell::RefCell::new(None) });

/// Páginas a partir de `inicio` que não chegaram ao disco. `perda`: 0 zerada, 1 pela metade, 2 ausente até o fim do arquivo.
fn perder_paginas(dir: &Path, inicio: usize, mut perda: impl FnMut(usize) -> usize) {
    let path = dir.join("casdata.db");
    let mut dados = std::fs::read(&path).unwrap();
    for pagina in (inicio..dados.len()).step_by(PAGINA) {
        match perda(pagina / PAGINA) {
            0 => dados[pagina..pagina + PAGINA].fill(0),
            1 => dados[pagina + PAGINA / 2..pagina + PAGINA].fill(0),
            2 => {
                dados.truncate(pagina);
                break;
            }
            _ => {}
        }
    }
    std::fs::write(path, dados).unwrap();
}

struct Banco {
    dir: PathBuf,
    engine: Engine,
    paginas: usize,
}

impl Banco {
    fn abrir(dir: PathBuf, paginas: usize) -> Self {
        let engine = Engine::open_with_buffer_pool(dir.clone(), paginas).unwrap_or_else(|e| panic!("abrir: {e}"));
        Self { dir, engine, paginas }
    }

    fn novo(tag: &str, paginas: usize, sql: &str) -> Self {
        let banco = Self::abrir(pasta(tag), paginas);
        banco.run(&mut banco.engine.new_session(), sql);
        banco
    }

    #[track_caller]
    fn run(&self, sessao: &mut SessionState, sql: &str) {
        self.engine.execute_in_session_strict(sessao, sql).unwrap_or_else(|e| panic!("{sql:.200}: {e}"));
    }

    fn erro(&self, sessao: &mut SessionState, sql: &str) -> i32 {
        self.engine.execute_in_session_strict(sessao, sql).map_or_else(|e| cassql_exec::classify_error(&e).0, |_| 0)
    }

    fn ver(&self, sql: &str) -> String {
        match self.engine.execute_in_session_strict(&mut self.engine.new_session(), sql) {
            Ok(r) => r.rows.iter().map(|l| l.join(",")).collect::<Vec<_>>().join(";"),
            Err(e) => format!("erro {e}"),
        }
    }

    fn copia(&self) -> PathBuf {
        let dir = pasta("copia");
        copiar(&self.dir, &dir);
        dir
    }

    /// Queda agora, e de novo no fim da recuperação.
    #[track_caller]
    fn confere_queda(&self, sql: &str, esperado: &str) {
        self.confere_pasta(self.copia(), sql, esperado);
    }

    #[track_caller]
    fn confere_pasta(&self, dir: PathBuf, sql: &str, esperado: &str) {
        let outra = pasta("copia");
        copiar(&dir, &outra);
        assert_eq!(Self::abrir(dir, self.paginas).ver(sql), esperado, "queda");
        recuperar_ate_a_queda(&outra, self.paginas);
        assert_eq!(Self::abrir(outra, self.paginas).ver(sql), esperado, "queda durante a recuperação");
    }
}

impl Drop for Banco {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

const TAMANHOS: &str = "SELECT id, v, LEN(p) FROM t ORDER BY id";

#[test]
fn merge_com_gatilho_que_falha_sobrevive_a_queda() {
    let b = Banco::novo("merge_gatilho", 256, "CREATE TABLE t(id int PRIMARY KEY, v int); \
        INSERT t VALUES (1, 1); CREATE TABLE aud(id int)");
    let mut s = b.engine.new_session();
    b.run(&mut s, "CREATE TRIGGER falha_merge ON t AFTER UPDATE AS BEGIN INSERT aud VALUES (1); RAISERROR('recusado',16,1); END");
    let merge = "MERGE t USING (SELECT 1 AS id UNION ALL SELECT 2) s ON t.id=s.id \
        WHEN MATCHED THEN UPDATE SET v=9 WHEN NOT MATCHED THEN INSERT VALUES(s.id,9);";
    for explicita in [false, true] {
        if explicita { b.run(&mut s, "BEGIN TRAN"); }
        assert_eq!(b.erro(&mut s, merge), 50000);
        b.confere_queda("SELECT id, v, (SELECT COUNT(*) FROM aud) FROM t ORDER BY id", "1,1,0");
        let check = Banco::abrir(b.copia(), b.paginas).ver("DBCC CHECKDB");
        assert!(!check.contains("Orphan") && !check.contains("missing in storage") && !check.starts_with("erro"), "{check}");
        if explicita { b.run(&mut s, "ROLLBACK"); }
    }
}

/// Uma página com três linhas de 2.500 bytes.
fn pagina_cheia(tag: &str) -> Banco {
    let p = "a".repeat(2500);
    Banco::novo(tag, 256, &format!("CREATE TABLE t(id int NOT NULL PRIMARY KEY, v int NULL, p varchar(8000) NULL); \
        INSERT t VALUES (1, 10, '{p}'), (2, 20, '{p}'), (3, 30, '{p}')"))
}

fn crescer(id: i32, tamanho: usize) -> String {
    format!("UPDATE t SET p = '{}' WHERE id = {id}", "b".repeat(tamanho))
}

/// KILL no meio do comando: ele para ali e volta inteiro, linhas e índices, também se o servidor cair em seguida.
#[test]
fn kill_no_meio_desfaz_o_comando_inteiro() {
    const LINHAS: u64 = 3000;
    const RESUMO: &str = "SELECT COUNT(*), SUM(id), SUM(v) FROM t";
    for sql in ["INSERT t SELECT id + 3000, v + 3000 FROM t", "DELETE t", "TRUNCATE TABLE t", "CREATE INDEX novo ON t(v, id)"] {
        let b = Banco::novo("kill", 256, "CREATE TABLE t(id int NOT NULL PRIMARY KEY, v int NOT NULL); CREATE UNIQUE INDEX iv ON t(v)");
        for lote in 0..LINHAS / 1000 {
            let linhas: Vec<_> = (1..=1000).map(|i| lote * 1000 + i).map(|i| format!("({i},{i})")).collect();
            b.run(&mut b.engine.new_session(), &format!("INSERT t VALUES {}", linhas.join(",")));
        }
        let antes = b.ver(RESUMO);
        let mut s = b.engine.new_session();
        let spid = i32::from(s.session_id);
        let lsn = || b.engine.wal.lock().unwrap().next_lsn();
        let inicio = lsn();
        let indice = sql.starts_with("CREATE");
        std::thread::scope(|escopo| {
            let comando = escopo.spawn(|| b.erro(&mut s, sql));
            // O CREATE INDEX prende o catálogo enquanto trabalha; os outros gravam um registro por linha.
            while !comando.is_finished() && if indice { b.engine.catalog.try_lock().is_ok() } else { lsn() < inicio + 20 } {
                std::thread::yield_now();
            }
            b.engine.diag.kill_session(spid);
            assert_eq!(comando.join().unwrap(), 596, "{sql}");
        });
        assert!(lsn() - inicio < LINHAS, "{sql}: o comando foi até o fim, com {} registros", lsn() - inicio);
        b.engine.close_session(&mut s);
        for (consulta, esperado) in [(RESUMO, antes.as_str()), ("SELECT id FROM t WHERE v = 1", "1"), ("SELECT id FROM t WHERE v = 3000", "3000"),
            ("SELECT v FROM t WHERE id = 1500", "1500"), ("SELECT id FROM t WHERE v = 3001", ""), ("SELECT COUNT(*) FROM sys.indexes WHERE name = 'novo'", "0")]
        {
            assert_eq!(b.ver(consulta), esperado, "{sql}: {consulta}");
        }
        assert_eq!(b.erro(&mut b.engine.new_session(), "INSERT t VALUES (9000, 1500)"), 2601, "{sql}");
        b.run(&mut b.engine.new_session(), "CREATE INDEX novo ON t(v, id); INSERT t VALUES (3001, 3001); DELETE t WHERE id = 3001");
        b.confere_queda(RESUMO, &antes);
    }
}

#[test]
fn linha_movida_volta_sem_espaco_na_origem() {
    let b = pagina_cheia("sem_espaco");
    let (mut a, mut outra) = (b.engine.new_session(), b.engine.new_session());
    b.run(&mut a, &format!("BEGIN TRAN; UPDATE t SET v = 99 WHERE id = 1; {}", crescer(1, 4000)));
    b.run(&mut outra, &crescer(2, 4500));
    b.confere_queda(TAMANHOS, "1,10,2500;2,20,4500;3,30,2500");
    b.run(&mut a, "ROLLBACK");
    assert_eq!(b.ver(TAMANHOS), "1,10,2500;2,20,4500;3,30,2500");
    // DELETE desfeito quando o lugar da linha já foi ocupado.
    b.run(&mut a, "BEGIN TRAN; UPDATE t SET v = 98 WHERE id = 3; SAVE TRAN s; DELETE t WHERE id = 3");
    b.run(&mut outra, &crescer(2, 7000));
    b.run(&mut a, "ROLLBACK TRAN s");
    b.confere_queda(TAMANHOS, "1,10,2500;2,20,7000;3,30,2500");
    b.run(&mut a, "UPDATE t SET v = 97 WHERE id = 3");
    b.confere_queda(TAMANHOS, "1,10,2500;2,20,7000;3,30,2500");
}

#[test]
fn rollback_de_linha_movida_varias_vezes() {
    let b = pagina_cheia("cadeia_de_remapeamento");
    let mut s = b.engine.new_session();
    let antes = "1,10,2500;2,20,2500;3,30,2500";
    b.run(&mut s, &format!("BEGIN TRAN; INSERT t VALUES (4,40,'curta'); {}; SAVE TRAN s; {}; DELETE t WHERE id=4",
        crescer(4, 4000), crescer(4, 7000)));
    b.confere_queda(TAMANHOS, antes);
    b.run(&mut s, "ROLLBACK TRAN s");
    assert_eq!(b.engine.execute_in_session_strict(&mut s, "SELECT LEN(p) FROM t WHERE id=4").unwrap().rows, [["4000"]]);
    b.run(&mut s, &format!("{}; {}; DELETE t WHERE id=4; ROLLBACK", crescer(4, 6000), crescer(4, 7500)));
    b.confere_queda(TAMANHOS, antes);
}

#[test]
#[ignore = "medição em release com 100 mil linhas"]
fn mede_delete_e_rollback_de_100_mil_linhas() {
    let b = Banco::novo("mede_rollback", 8192, "CREATE TABLE t(id int PRIMARY KEY, v int)");
    let mut s = b.engine.new_session();
    for lote in 0..100 {
        let linhas = (1..=1000).map(|i| format!("({},1)", lote * 1000 + i)).collect::<Vec<_>>().join(",");
        b.run(&mut s, &format!("INSERT t VALUES {linhas}"));
    }
    b.run(&mut s, "BEGIN TRAN");
    let inicio = std::time::Instant::now();
    b.run(&mut s, "DELETE t");
    let delete = inicio.elapsed();
    let inicio = std::time::Instant::now();
    b.run(&mut s, "ROLLBACK");
    let rollback = inicio.elapsed();
    assert_eq!(b.ver("SELECT COUNT(*) FROM t"), "100000");
    let fator = rollback.as_secs_f64() / delete.as_secs_f64();
    println!("DELETE {delete:?}; ROLLBACK {rollback:?}; razão {fator:.3}");
    assert!(fator <= 3.0, "ROLLBACK excedeu três vezes o DELETE");
}

#[test]
fn savepoint_com_linha_movida_nao_confirma_o_que_veio_antes() {
    let b = pagina_cheia("savepoint");
    let mut a = b.engine.new_session();
    b.run(&mut a, &format!("BEGIN TRAN; UPDATE t SET v = 99 WHERE id = 1; SAVE TRAN s; {}; ROLLBACK TRAN s", crescer(1, 4000)));
    b.confere_queda(TAMANHOS, "1,10,2500;2,20,2500;3,30,2500");
    b.run(&mut a, "UPDATE t SET v = 98 WHERE id = 1");
    b.confere_queda(TAMANHOS, "1,10,2500;2,20,2500;3,30,2500");
}

#[test]
fn comando_com_erro_nao_apaga_linha_igual_de_outra_sessao() {
    let b = Banco::novo("erro", 256, "CREATE TABLE h(a int NOT NULL)");
    let (mut a, mut outra) = (b.engine.new_session(), b.engine.new_session());
    b.run(&mut a, "BEGIN TRAN");
    assert_eq!(b.erro(&mut a, "INSERT h VALUES (1), (NULL)"), 515);
    b.run(&mut outra, "INSERT h VALUES (1)");
    b.confere_queda("SELECT a FROM h", "1");
}

/// O índice único recusa a linha depois de ela já ter mudado de página.
#[test]
fn update_recusado_pelo_indice_depois_de_mover_a_linha() {
    let b = pagina_cheia("indice");
    let mut a = b.engine.new_session();
    b.run(&mut a, "CREATE UNIQUE INDEX ux ON t(v); BEGIN TRAN; UPDATE t SET v = 11 WHERE id = 1");
    assert_eq!(b.erro(&mut a, &format!("UPDATE t SET v = 20, p = '{}' WHERE id = 1", "b".repeat(4000))), 2601);
    b.engine.wal.lock().unwrap().flush().unwrap();
    b.engine.catalog.lock().unwrap().storage().commit_flush().unwrap();
    b.confere_queda(TAMANHOS, "1,10,2500;2,20,2500;3,30,2500");
}

#[test]
fn insert_desfeito_nao_apaga_linhas_iguais_confirmadas() {
    let linhas = vec!["(7)"; 900].join(",");
    let b = Banco::novo("iguais", 256, &format!("CREATE TABLE h(a int NOT NULL); INSERT h VALUES {linhas}"));
    let mut a = b.engine.new_session();
    b.run(&mut a, &format!("BEGIN TRAN; INSERT h VALUES {linhas}"));
    b.engine.wal.lock().unwrap().flush().unwrap();
    b.confere_queda("SELECT COUNT(*) FROM h", "900");
}

#[test]
fn linha_grande_alterada_volta_depois_da_queda() {
    let (g, m) = ("g".repeat(20_000), "m".repeat(6000));
    let comandos = ["UPDATE t SET p = 'x' WHERE id = 1", "DELETE t WHERE id = 1", "SAVE TRAN s; UPDATE t SET p = 'x' WHERE id = 1; ROLLBACK TRAN s",
        "SAVE TRAN s; DELETE t WHERE id = 1; ROLLBACK TRAN s; UPDATE t SET p = p + 'z' WHERE id = 1"];
    for comando in comandos {
        let b = Banco::novo("lob", 16, &format!("CREATE TABLE t(id int NOT NULL PRIMARY KEY, v int NULL, p varchar(max) NULL); \
            INSERT t VALUES (1, 10, '{g}'); CREATE TABLE c1(p varchar(8000)); CREATE TABLE c2(p varchar(8000)); \
            INSERT c1 VALUES {0}; INSERT c2 VALUES {0}", vec![format!("('{m}')"); 10].join(",")));
        let mut a = b.engine.new_session();
        b.run(&mut a, &format!("BEGIN TRAN; {comando}"));
        // As leituras expulsam do cache as páginas LOB, e a da linha, sempre usada, continua só na memória.
        for tabela in ["t", "c1", "t", "c2", "t"] {
            b.ver(&format!("SELECT COUNT(*) FROM {tabela} WHERE p LIKE '%q%'"));
        }
        b.confere_queda(TAMANHOS, "1,10,20000");
        b.run(&mut a, "ROLLBACK");
        assert_eq!(b.ver(TAMANHOS), "1,10,20000", "{comando}");
        // Sem transação aberta, as páginas da versão substituída são liberadas.
        b.run(&mut a, "UPDATE t SET p = 'x' WHERE id = 1; UPDATE t SET v = 11 WHERE id = 1; CHECKPOINT");
        let dados = std::fs::read(b.dir.join("casdata.db")).unwrap();
        assert!(dados.chunks(PAGINA).all(|p| p[12] & 1 == 0), "{comando}: página de linha grande não liberada");
    }
}

#[test]
fn undo_refeito_nao_duplica_linha() {
    let b = pagina_cheia("refeito");
    let mut a = b.engine.new_session();
    b.run(&mut a, "BEGIN TRAN; DELETE t WHERE id = 1");
    b.engine.wal.lock().unwrap().flush().unwrap();
    b.engine.catalog.lock().unwrap().storage().commit_flush().unwrap();
    b.confere_queda(TAMANHOS, "1,10,2500;2,20,2500;3,30,2500");
    // Queda no ROLLBACK, com as páginas gravadas e sem o Abort.
    b.run(&mut a, "ROLLBACK");
    let dir = b.copia();
    cortar_wal(&dir, 1);
    b.confere_pasta(dir, TAMANHOS, "1,10,2500;2,20,2500;3,30,2500");
}

/// Dois nós com caches de tamanhos diferentes aplicam os mesmos comandos do log: as linhas ficam nos mesmos lugares, e a queda
/// de cada um recupera o mesmo.
#[test]
fn raft_deixa_os_nos_iguais() {
    use cassql_core::det::{self, DetSeed};
    let grande = "g".repeat(20_000);
    let comandos = ["BEGIN TRANSACTION", "UPDATE t SET v = 99 WHERE id = 1", "SAVE TRANSACTION s", &crescer(1, 4000), "DELETE t WHERE id = 2",
        &format!("UPDATE t SET p = '{grande}' WHERE id = 3"), "ROLLBACK TRANSACTION s", "INSERT t VALUES (4, 40, 'x'), (1, 0, 'x')", "DELETE t WHERE id = 3"];
    for (fim, depois) in [("ROLLBACK TRANSACTION", "1,10,2500;2,20,2500;3,30,2500"), ("COMMIT TRANSACTION", "1,99,2500;2,20,2500")] {
        let nos = [16, 256].map(|paginas| {
            let p = "a".repeat(2500);
            let b = Banco::novo("raft", paginas, &format!("CREATE TABLE t(id int NOT NULL PRIMARY KEY, v int NULL, p varchar(max) NULL); \
                INSERT t VALUES (1, 10, '{p}'), (2, 20, '{p}'), (3, 30, '{p}')"));
            let sessao = b.engine.new_session();
            (b, sessao)
        });
        let linhas = |b: &Banco| {
            let cat = b.engine.catalog.lock().unwrap();
            let chave = cat.storage_key_for("master", "dbo", "t").unwrap();
            cat.storage_ref().scan_rows_with_ids(&chave).unwrap()
        };
        let [(a, mut sa), (b, mut sb)] = nos;
        for sql in comandos.into_iter().chain([fim]) {
            let semente = DetSeed::fresh();
            let ra = det::scope(semente, || a.erro(&mut sa, sql));
            let rb = det::scope(semente, || b.erro(&mut sb, sql));
            assert_eq!(ra, if sql.starts_with("INSERT") { 2627 } else { 0 }, "{sql:.60}");
            assert_eq!((ra, linhas(&a)), (rb, linhas(&b)), "{sql:.60}");
            let esperado = if sql == fim { depois } else { "1,10,2500;2,20,2500;3,30,2500" };
            for no in [&a, &b] {
                no.engine.wal.lock().unwrap().flush().unwrap();
                no.confere_queda(TAMANHOS, esperado);
            }
            assert_eq!(linhas(&Banco::abrir(a.copia(), 16)), linhas(&Banco::abrir(b.copia(), 256)), "{sql:.60}, depois da queda");
        }
    }
}

/// Defeito da segunda revisão: refeito, o undo do segundo DDL apagava o armazenamento original da tabela.
#[test]
fn undo_de_ddl_pode_ser_refeito() {
    let segundos = ["ALTER TABLE t ADD c2 int NOT NULL DEFAULT 2", "ALTER TABLE t ADD CONSTRAINT ck CHECK (v > 0)", "EXEC sp_rename 't', 't2'",
        "DROP TABLE t", "ALTER TABLE t DROP COLUMN c1; DROP TABLE t; CREATE TABLE t(id int)"];
    for segundo in segundos {
        let ddl = format!("ALTER TABLE t ADD c1 int NOT NULL DEFAULT 1; {segundo}");
        let linhas = "1,10,2500;2,20,2500;3,30,2500";
        let b = pagina_cheia("ddl_refeito");
        let mut a = b.engine.new_session();
        b.run(&mut a, &format!("BEGIN TRAN; {ddl}"));
        b.confere_queda(TAMANHOS, linhas);
        // Queda entre o checkpoint da recuperação e o corte do WAL.
        let dir = b.copia();
        refazer_recuperacao(&dir, 256);
        b.confere_pasta(dir, TAMANHOS, linhas);
        b.run(&mut a, "ROLLBACK");
        let dir = b.copia();
        cortar_wal(&dir, 1);
        b.confere_pasta(dir, TAMANHOS, linhas);
        b.run(&mut a, &format!("BEGIN TRAN; SAVE TRAN s; {ddl}; ROLLBACK TRAN s"));
        let dir = b.copia();
        cortar_wal(&dir, 1);
        b.confere_pasta(dir, TAMANHOS, linhas);
        b.run(&mut a, "COMMIT");
        assert_eq!(b.ver(TAMANHOS), linhas, "{segundo}");
    }
}

/// Arquivos de `antes` por cima dos de `dir`: a queda veio antes de eles serem gravados.
fn voltar_arquivos(antes: &Path, dir: &Path, nomes: &[&str]) {
    for nome in nomes {
        if antes.join(nome).exists() { std::fs::copy(antes.join(nome), dir.join(nome)).unwrap(); } else { let _ = std::fs::remove_file(dir.join(nome)); }
    }
}

/// O que `f` escreve no log, um evento por linha. O coletor é um só para o processo e guarda por thread: um por teste perde
/// eventos quando outro teste passa antes pelo mesmo ponto do código.
fn com_log<T>(f: impl FnOnce() -> T) -> (T, String) {
    use tracing::{field, span, Event, Metadata, Subscriber};
    thread_local!(static LOG: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) });
    struct Log;
    impl field::Visit for Log {
        fn record_debug(&mut self, campo: &field::Field, valor: &dyn std::fmt::Debug) {
            LOG.with_borrow_mut(|log| log.push_str(&format!("{campo}={valor:?} ")));
        }
    }
    impl Subscriber for Log {
        fn enabled(&self, _: &Metadata<'_>) -> bool { true }
        fn new_span(&self, _: &span::Attributes<'_>) -> span::Id { span::Id::from_u64(1) }
        fn record(&self, _: &span::Id, _: &span::Record<'_>) {}
        fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}
        fn event(&self, evento: &Event<'_>) {
            evento.record(&mut Log);
            LOG.with_borrow_mut(|log| log.push('\n'));
            QUEDA_NO_LOG.with_borrow_mut(|queda| {
                if queda.as_ref().is_some_and(|(texto, ..)| LOG.with_borrow(|log| log.contains(texto))) {
                    let (_, de, para) = queda.take().unwrap();
                    copiar(&de, &para);
                }
            });
            ANTES_DO_CORTE.with_borrow_mut(|foto| {
                if let Some((wal, bytes)) = foto.as_mut().filter(|_| LOG.with_borrow(|log| log.contains("WAL crash recovery completed"))) {
                    *bytes = std::fs::read(wal).unwrap();
                }
            });
        }
        fn enter(&self, _: &span::Id) {}
        fn exit(&self, _: &span::Id) {}
    }
    let _ = tracing::subscriber::set_global_default(Log);
    LOG.take();
    let r = f();
    (r, LOG.take())
}

/// Nome no armazenamento do índice de `t` que termina em `sufixo`.
fn indice(b: &Banco, sufixo: &str) -> String {
    b.engine.catalog.lock().unwrap().storage_ref().list_indexes().into_iter().map(|i| i.name).find(|n| n.ends_with(sufixo)).unwrap()
}

/// Queda entre o catálogo e o `indexes.json`: na abertura os índices voltam a ser os do catálogo, com todas as linhas.
#[test]
fn indices_acompanham_o_catalogo_na_abertura() {
    const INDICES: [&str; 2] = ["indexes.json", "indexes.dirty"];
    #[allow(clippy::type_complexity)]
    let casos: [(&str, &str, &[&str], &str, &[(&str, &str)]); 5] = [
        ("SELECT 1", "CREATE UNIQUE INDEX ix ON t(v)", &INDICES, "Índice criado: estava no catálogo e faltava no armazenamento table=master.dbo.t index=ix rows=3", &[("SELECT id FROM t WHERE v = 20", "2"), ("INSERT t VALUES (4, 20, 'x')", "erro 2601")]),
        // Índice gravado ainda vazio.
        ("SELECT 1", "CREATE UNIQUE INDEX ix ON t(v)", &["indexes.dirty"], "Índice refeito a partir das linhas table=master.dbo.t index=ix rows=3", &[("SELECT id FROM t WHERE v = 20", "2"), ("INSERT t VALUES (4, 20, 'x')", "erro 2601")]),
        ("CREATE UNIQUE INDEX ix ON t(v)", "DROP INDEX ix ON t", &INDICES, "Índice removido: não está no catálogo ou tem outra definição table=master.dbo.t index=ix columns=v unique=true", &[("INSERT t VALUES (4, 20, 'x')", ""), ("CREATE INDEX ix ON t(v)", ""),
            ("SELECT id FROM t WHERE v = 20 ORDER BY id", "2;4")]),
        ("CREATE UNIQUE INDEX ix ON t(v)", "DROP TABLE t", &INDICES, "Índice removido: não está no catálogo ou tem outra definição table=dbo.t#", &[("CREATE TABLE t(id int NOT NULL PRIMARY KEY, v int); CREATE UNIQUE INDEX ix ON t(v)", ""),
            ("INSERT t VALUES (1, 20)", ""), ("SELECT id FROM t WHERE v = 20", "1")]),
        ("SELECT 1", "CREATE TABLE n(id int NOT NULL PRIMARY KEY)", &INDICES, "table=master.dbo.n index=PK_n rows=0", &[("INSERT n VALUES (1), (2)", ""), ("SELECT id FROM n WHERE id = 2", "2")]),
    ];
    for (preparo, ddl, voltam, aviso, consultas) in casos {
        let b = pagina_cheia("indices");
        let mut s = b.engine.new_session();
        b.run(&mut s, preparo);
        b.run(&mut s, "CHECKPOINT");
        let antes = b.copia();
        b.run(&mut s, ddl);
        let dir = b.copia();
        voltar_arquivos(&antes, &dir, voltam);
        let (b, log) = com_log(|| Banco::abrir(dir, 256));
        assert!(log.contains(aviso), "{ddl}: {log}");
        {
            let cat = b.engine.catalog.lock().unwrap();
            for indice in cat.storage_ref().list_indexes() {
                let guardadas = cat.storage_ref().scan_rows_with_ids(&indice.table).unwrap_or_else(|e| panic!("{ddl}: {}: {e}", indice.name)).len();
                assert_eq!(cat.storage_ref().get_index(&indice.name).unwrap().len(), guardadas, "{ddl}: {}", indice.name);
            }
        }
        for (sql, esperado) in consultas {
            let obtido = if esperado.starts_with("erro") { format!("erro {}", b.erro(&mut b.engine.new_session(), sql)) } else { b.ver(sql) };
            assert_eq!(obtido, *esperado, "{ddl}: {sql}");
        }
        assert!(b.ver("DBCC CHECKDB").ends_with(",OK"), "{ddl}");
        let _ = std::fs::remove_dir_all(antes);
    }
}

/// A pasta como a 0.2.0 a deixa depois de uma queda com tabela ilegível: índices das tabelas sadias esvaziados, `sql` gravado com eles
/// assim, parada limpa sem o marcador e `indexes.json` no formato 2.
fn gravada_pela_0_2_0(b: &Banco, sql: &str) -> PathBuf {
    {
        let mut cat = b.engine.catalog.lock().unwrap();
        for indice in cat.storage_ref().list_indexes().into_iter().filter(|i| !i.table.contains("ruim")) {
            cat.storage().drop_index(&indice.name).unwrap();
            cat.storage().create_index(indice).unwrap();
        }
    }
    b.run(&mut b.engine.new_session(), sql);
    b.run(&mut b.engine.new_session(), "CHECKPOINT");
    let dir = b.copia();
    let _ = std::fs::remove_file(dir.join("indexes.dirty"));
    let indices = dir.join("indexes.json");
    std::fs::write(&indices, std::fs::read_to_string(&indices).unwrap().replace("\"format\":3,", "\"format\":2,")).unwrap();
    dir
}

/// Na primeira abertura todos os índices são refeitos das linhas, também se ela cair no meio, e só nela. Depois de voltar à 0.2.0 e
/// vir de novo, também.
#[test]
fn indices_deixados_pela_0_2_0_sao_refeitos_na_primeira_abertura() {
    for ilegivel in [false, true] {
        let b = pagina_cheia("da_0_2_0");
        b.run(&mut b.engine.new_session(), "CREATE UNIQUE INDEX ux ON t(v); CREATE TABLE r(id int NOT NULL PRIMARY KEY, v int NOT NULL); \
            CREATE UNIQUE INDEX ur ON r(v); INSERT r VALUES (1, 7); CREATE TABLE ruim(id int NOT NULL PRIMARY KEY, v int); INSERT ruim VALUES (1, 1); \
            CREATE TABLE fim(id int)");
        // Com o índice vazio, a chave repetida entra.
        let base = gravada_pela_0_2_0(&b, "INSERT t VALUES (4, 40, 'x')");
        // A regra atual de unicidade usa também as linhas da tabela: a duplicata legada vem do heap.
        let mut legado = cassql_storage::StorageManager::open(base.clone()).unwrap();
        let chave = b.engine.catalog.lock().unwrap().storage_key_for("master", "dbo", "r").unwrap();
        let linha = serde_json::to_vec(&[cassql_types::SqlValue::I32(2), cassql_types::SqlValue::I32(7)]).unwrap();
        legado.insert_row_returning_id(&chave, linha).unwrap();
        legado.checkpoint().unwrap();
        drop(legado);
        let indices = base.join("indexes.json");
        std::fs::write(&indices, std::fs::read_to_string(&indices).unwrap().replace("\"format\":3,", "\"format\":2,")).unwrap();
        if ilegivel {
            let cat = b.engine.catalog.lock().unwrap();
            let chave = cat.storage_key_for("master", "dbo", "ruim").unwrap();
            zerar(&base, &[cat.storage_ref().table_pages(&chave).unwrap()[0] as usize]);
        }
        for queda in ["", "catalog.json", "indexes.json"] {
            let caso = format!("ilegível: {ilegivel}, queda: {queda}");
            let dir = pasta("copia");
            copiar(&base, &dir);
            if !queda.is_empty() { assert!(!recuperar_ate(&dir, queda, 256), "{caso}"); }
            let (b, log) = com_log(|| Banco::abrir(dir, 256));
            let confere = |b: &Banco, quando: &str| {
                for (sql, esperado) in [("SELECT id FROM t WHERE v = 40", "4"), ("SELECT id FROM t WHERE v = 10", "1"), ("SELECT v FROM t WHERE id = 2", "20"),
                    ("SELECT id FROM r WHERE v = 7 ORDER BY id", "1;2"), ("SELECT v FROM r WHERE id = 1", "7"), ("SELECT COUNT(*) FROM r", "2")]
                {
                    assert_eq!(b.ver(sql), esperado, "{caso}, {quando}: {sql}");
                }
                assert_eq!(b.ver("SELECT v FROM ruim WHERE id = 1").contains("dados ilegíveis"), ilegivel, "{caso}, {quando}");
            };
            confere(&b, "aberta");
            assert!(log.lines().any(|l| l.contains("chaves repetidas") && l.contains("table=master.dbo.r index=ur repeated=1")), "{caso}: {log}");
            assert_eq!(b.erro(&mut b.engine.new_session(), "INSERT r VALUES (9, 7)"), 2601, "{caso}");
            // Com a tabela ilegível o marcador nunca sai, e sem ele a queda seguinte perderia esta linha do índice.
            b.run(&mut b.engine.new_session(), "INSERT t VALUES (5, 50, 'y')");
            let caida = Banco::abrir(b.copia(), 256);
            confere(&caida, "queda");
            assert_eq!(caida.ver("SELECT id FROM t WHERE v = 50"), "5", "{caso}, queda");
            b.run(&mut b.engine.new_session(), "CHECKPOINT");
            let (segunda, log) = com_log(|| Banco::abrir(b.copia(), 256));
            confere(&segunda, "segunda abertura");
            assert!(ilegivel || log.is_empty(), "{caso}: {log}");
            let ida_e_volta = Banco::abrir(gravada_pela_0_2_0(&segunda, "INSERT t VALUES (6, 60, 'z')"), 256);
            confere(&ida_e_volta, "de volta da 0.2.0");
            assert_eq!(ida_e_volta.ver("SELECT id FROM t WHERE v = 50 OR v = 60 ORDER BY id"), "5;6", "{caso}");
            assert_eq!(ida_e_volta.ver("SELECT id FROM t WHERE v = 50") + &ida_e_volta.ver("SELECT id FROM t WHERE v = 60"), "56", "{caso}");
        }
        let _ = std::fs::remove_dir_all(base);
    }
}

/// Índice único refeito sobre linhas repetidas: a abertura avisa sem mostrar os valores, e a busca continua igual à varredura.
#[test]
fn indice_refeito_sobre_linhas_repetidas() {
    let b = pagina_cheia("repetidas");
    let mut s = b.engine.new_session();
    b.run(&mut s, "CREATE UNIQUE INDEX ux ON t(v)");
    let ux = indice(&b, "::ux");
    b.engine.catalog.lock().unwrap().storage().drop_index(&ux).unwrap();
    b.run(&mut s, "INSERT t VALUES (4, 7777, 'x'), (5, 7777, 'y'), (6, 7777, 'z'), (7, 20, 'w'), (8, NULL, 'n')");
    // Nós com caches diferentes refazem o mesmo índice, sem mudar linha de lugar.
    let ver_tudo = |b: &Banco| {
        let cat = b.engine.catalog.lock().unwrap();
        let chave = cat.storage_key_for("master", "dbo", "t").unwrap();
        let mut indices = cat.storage_ref().list_indexes();
        indices.sort_by(|a, b| a.name.cmp(&b.name));
        let entradas: Vec<_> = indices.iter().map(|i| (i.clone(), cat.storage_ref().index_range_scan(&i.name, None, None).unwrap())).collect();
        (cat.storage_ref().scan_rows_with_ids(&chave).unwrap(), entradas)
    };
    let outro = Banco::abrir(b.copia(), 16);
    let (b, log) = com_log(|| Banco::abrir(b.copia(), 256));
    assert_eq!(ver_tudo(&b), ver_tudo(&outro));
    assert!(log.lines().any(|l| l.contains("chaves repetidas") && l.contains("table=master.dbo.t index=ux repeated=2")), "{log}");
    assert!(!log.contains("7777"), "{log}");
    let confere = |b: &Banco, quando: &str| {
        for v in ["20", "7777", "10", "9"] {
            let varredura = b.ver(&format!("SELECT id FROM t WHERE v + 0 = {v} ORDER BY id"));
            assert_eq!(b.ver(&format!("SELECT id FROM t WHERE v = {v} ORDER BY id")), varredura, "{quando}: {v}");
        }
        assert_eq!(b.ver("DBCC CHECKDB").split(',').next_back(), Some("ERRORS_FOUND"), "{quando}");
    };
    confere(&b, "aberto");
    assert_eq!(b.ver("SELECT id FROM t WHERE v = 7777 ORDER BY id"), "4;5;6");
    let mut s = b.engine.new_session();
    assert_eq!(b.erro(&mut s, "INSERT t VALUES (9, 20, 'x')"), 2601);
    assert_eq!(b.erro(&mut s, "UPDATE t SET v = 7777 WHERE id = 1"), 2601);
    confere(&b, "recusado");
    // Índice novo não confere de novo as chaves dos que já existem, e o que falha não mexe neles.
    b.run(&mut s, "CREATE UNIQUE INDEX novo ON t(id)");
    assert_eq!(b.ver("SELECT id FROM t WHERE id = 5"), "5");
    assert_eq!(b.erro(&mut s, "CREATE UNIQUE INDEX outro ON t(v)"), 1505);
    for v in [10, 20, 7777] {
        assert_eq!(b.erro(&mut s, &format!("INSERT t VALUES (9, {v}, 'x')")), 2601, "{v}");
    }
    confere(&b, "índice novo");
    b.run(&mut s, "DROP INDEX novo ON t");
    for sql in ["UPDATE t SET p = 'outro' WHERE v = 7777", &crescer(5, 5000), "UPDATE t SET v = 9 WHERE id = 4", "DELETE t WHERE id = 6", "DELETE t WHERE v = 20",
        "ALTER INDEX ux ON t REBUILD", "ALTER TABLE t ADD CONSTRAINT ck CHECK (id > 0); DROP INDEX ux ON t"] {
        b.run(&mut s, &format!("BEGIN TRAN; {sql}; ROLLBACK"));
        confere(&b, &format!("{sql:.60}, desfeito"));
        b.run(&mut s, &format!("BEGIN TRAN; {sql}"));
        b.engine.wal.lock().unwrap().flush().unwrap();
        confere(&Banco::abrir(b.copia(), 256), &format!("{sql:.60}, queda"));
        b.run(&mut s, "ROLLBACK");
    }
    // A segunda abertura não refaz nada.
    let dir = b.copia();
    drop(Engine::open(dir.clone()).unwrap());
    let (b, log) = com_log(|| Banco::abrir(dir, 256));
    assert_eq!(log, "");
    confere(&b, "de novo");
    b.run(&mut b.engine.new_session(), "DELETE t WHERE id IN (5, 6, 7)");
    assert!(b.ver("DBCC CHECKDB").ends_with(",OK"));
}

#[test]
fn checkdb_acusa_indice_errado() {
    let b = pagina_cheia("checkdb");
    b.run(&mut b.engine.new_session(), "CREATE UNIQUE INDEX ux ON t(v)");
    let ux = indice(&b, "::ux");
    #[allow(clippy::type_complexity)]
    let mut casos: Vec<(&str, fn(&mut cassql_storage::StorageManager, &str))> = vec![
        ("ausente", |s, ux| s.drop_index(ux).unwrap()),
        ("sobrando", |s, ux| {
            let mut meta = s.get_index(ux).unwrap().meta.clone();
            meta.name += "2";
            s.create_index(meta).unwrap();
        }),
        ("vazio", |s, ux| {
            let meta = s.get_index(ux).unwrap().meta.clone();
            s.drop_index(ux).unwrap();
            s.create_index(meta).unwrap();
        }),
        ("outra coluna", |s, ux| {
            let mut meta = s.get_index(ux).unwrap().meta.clone();
            s.drop_index(ux).unwrap();
            (meta.columns, meta.column_indices) = (vec!["id".into()], vec![0]);
            s.create_index(meta).unwrap();
        }),
        ("entrada a mais", |s, ux| {
            use cassql_types::SqlValue::{I32, String};
            let tabela = s.get_index(ux).unwrap().meta.table.clone();
            s.maintain_indexes_on_insert(&tabela, &[I32(50), I32(50), String("x".into())], cassql_storage::RowId::new(0, 50)).unwrap();
        }),
    ];
    casos.push(("certo", |_, _| {}));
    for (caso, estragar) in casos {
        let b = Banco::abrir(b.copia(), 256);
        assert!(b.ver("DBCC CHECKDB").ends_with(",OK"), "{caso}");
        estragar(b.engine.catalog.lock().unwrap().storage(), &ux);
        let esperado = if caso == "certo" { ",OK" } else { "ERRORS_FOUND" };
        assert!(b.ver("DBCC CHECKDB").ends_with(esperado), "{caso}: {}", b.ver("DBCC CHECKDB"));
    }
}

/// O nome da coluna não faz parte do conteúdo do índice: renomeá-la não é divergência, e a busca usa a coluna certa mesmo que outra
/// receba o nome antigo.
#[test]
fn coluna_renomeada_nao_diverge_do_indice() {
    let b = pagina_cheia("coluna");
    let mut s = b.engine.new_session();
    b.run(&mut s, "CREATE UNIQUE INDEX ux ON t(v); EXEC sp_rename 't.v', 'w', 'COLUMN'; EXEC sp_rename 't.id', 'ID', 'COLUMN'");
    b.run(&mut s, "CREATE TABLE s(id int, v int, u int); INSERT s VALUES (1, 10, 20), (2, 20, 10); CREATE INDEX ix ON s(v)");
    b.run(&mut s, "EXEC sp_rename 's.v', 'x', 'COLUMN'; EXEC sp_rename 's.u', 'v', 'COLUMN'");
    let confere = |b: &Banco, quando: &str| {
        assert_eq!(b.ver("SELECT id FROM s WHERE v = 20"), "1", "{quando}");
        assert_eq!(b.ver("SELECT id FROM s WHERE x = 20"), "2", "{quando}");
        assert_eq!(b.ver("SELECT ID FROM t WHERE w = 20"), "2", "{quando}");
        assert_eq!(b.erro(&mut b.engine.new_session(), "INSERT t VALUES (4, 20, 'x')"), 2601, "{quando}");
        assert!(b.ver("DBCC CHECKDB").ends_with(",OK"), "{quando}");
        // O aviso chega ao cliente nas mensagens, uma linha por tabela.
        let mensagens = b.engine.execute_in_session_strict(&mut b.engine.new_session(), "DBCC CHECKDB").unwrap().info_messages.join("\n");
        assert_eq!(mensagens.matches("Aviso: ").count(), 2, "{quando}: {mensagens}");
        assert!(mensagens.contains("'x' no catálogo e 'v' no armazenamento, 'v' no catálogo e 'u' no armazenamento"), "{quando}: {mensagens}");
    };
    let dir = b.copia();
    let (caido, log) = com_log(|| Banco::abrir(dir, 256));
    assert!(!log.contains("Índice removido"), "{log}");
    confere(&caido, "queda");
    let dir = caido.copia();
    drop(Engine::open(dir.clone()).unwrap());
    let (limpo, log) = com_log(|| Banco::abrir(dir, 256));
    assert_eq!(log, "");
    confere(&limpo, "parada limpa");
    confere(&b, "vivo");
}

/// Até a 0.2.0 o ADD COLUMN não regravava as linhas: a coluna que falta vale NULL também no índice. Sem isso, excluir e desfazer
/// tirava a linha dos demais índices da tabela.
#[test]
fn linha_mais_curta_fica_em_todos_os_indices() {
    let b = pagina_cheia("curta");
    let mut s = b.engine.new_session();
    b.run(&mut s, "CREATE UNIQUE INDEX a_ux ON t(v); CREATE UNIQUE INDEX z_ux ON t(v, id)");
    let coluna = cassql_catalog::ColumnMeta::new("c", "int", true, false);
    b.engine.catalog.lock().unwrap().alter_table_add_column_in_db("master", "dbo", "t", coluna).unwrap();
    b.run(&mut s, "ALTER TABLE t ADD CONSTRAINT m_uq UNIQUE (c, id)");
    let confere = |b: &Banco, quando: &str| {
        for v in [10, 20, 30] {
            assert_eq!(b.ver(&format!("SELECT id FROM t WHERE v = {v}")), (v / 10).to_string(), "{quando}");
            assert_eq!(b.erro(&mut b.engine.new_session(), &format!("INSERT t(id, v) VALUES (9, {v})")), 2601, "{quando}: {v}");
        }
        let cat = b.engine.catalog.lock().unwrap();
        let problemas = b.engine.admin.lock().unwrap().check_db_in(&cat, None, None).unwrap().issues;
        // A contagem de colunas difere, como em toda pasta em que a 0.2.0 acrescentou coluna.
        assert!(problemas.iter().all(|i| i.message.starts_with("Column count mismatch")), "{quando}: {problemas:?}");
        for indice in cat.storage_ref().list_indexes() {
            assert_eq!(cat.storage_ref().get_index(&indice.name).unwrap().len(), 3, "{quando}: {}", indice.name);
        }
    };
    let b = Banco::abrir(b.copia(), 256);
    confere(&b, "aberto");
    let mut s = b.engine.new_session();
    for sql in ["DELETE t WHERE id = 1", "DELETE t", "TRUNCATE TABLE t", "UPDATE t SET v = v + 100", "UPDATE t SET c = 5 WHERE id = 2", "CREATE INDEX n_ix ON t(c); DELETE t"] {
        b.run(&mut s, &format!("BEGIN TRAN; {sql}"));
        b.engine.wal.lock().unwrap().flush().unwrap();
        if !sql.starts_with("CREATE") { confere(&Banco::abrir(b.copia(), 256), &format!("{sql}, queda")); }
        b.run(&mut s, "ROLLBACK");
        confere(&b, &format!("{sql}, desfeito"));
    }
    b.run(&mut s, "DELETE t WHERE id = 1; INSERT t VALUES (1, 10, 'x', 7)");
    confere(&b, "excluída e inserida de novo");
}

/// Chaves que já se repetiam antes de o índice único ser refeito, NULL de linha curta ou valor antigo: desfazer devolve o que já
/// estava lá e nunca é recusado por unicidade.
#[test]
fn desfazer_nao_confere_chave_que_ja_se_repetia() {
    for (caso, coluna, repetida) in [("linha curta", "c", "NULL"), ("valor antigo", "v", "20")] {
        let b = pagina_cheia("ja_repetida");
        let mut s = b.engine.new_session();
        b.run(&mut s, "CREATE INDEX a_ix ON t(p)");
        if coluna == "c" {
            let nova = cassql_catalog::ColumnMeta::new("c", "int", true, false);
            b.engine.catalog.lock().unwrap().alter_table_add_column_in_db("master", "dbo", "t", nova).unwrap();
        } else {
            b.run(&mut s, "UPDATE t SET v = 20");
        }
        // Pelo catálogo, como até a 0.2.0: o ALTER TABLE recusa as repetidas.
        let uq = cassql_catalog::ConstraintMeta::unique("uq", "dbo", "t", vec![coluna.to_string()], false);
        b.engine.catalog.lock().unwrap().add_constraint_in_db("master", "dbo", "t", uq).unwrap();
        let (b, log) = com_log(|| Banco::abrir(b.copia(), 256));
        assert!(log.contains("chaves repetidas") && log.contains("index=uq repeated=1"), "{caso}: {log}");
        let confere = |b: &Banco, quando: &str| {
            assert_eq!(b.ver(&format!("SELECT id, {coluna}, LEN(p) FROM t ORDER BY id")), format!("1,{repetida},2500;2,{repetida},2500;3,{repetida},2500"), "{quando}");
            let cat = b.engine.catalog.lock().unwrap();
            let chave = cat.storage_key_for("master", "dbo", "t").unwrap();
            let mut linhas: Vec<_> = cat.storage_ref().scan_rows_with_ids(&chave).unwrap().into_iter().map(|(rid, _)| rid).collect();
            linhas.sort();
            let indices = cat.storage_ref().list_indexes();
            assert_eq!(indices.len(), 3, "{quando}");
            for indice in indices {
                let mut entradas = cat.storage_ref().index_range_scan(&indice.name, None, None).unwrap();
                entradas.sort();
                assert_eq!(entradas, linhas, "{quando}: {}", indice.name);
            }
        };
        confere(&b, caso);
        let mut s = b.engine.new_session();
        let p = "b".repeat(6000);
        // (comando, erro): sem mudar a chave, só a de NULL é conferida de novo; o comando que falha no meio se desfaz.
        let mesma_chave = if coluna == "c" { 2627 } else { 0 };
        for (sql, erro) in [
            ("DELETE t WHERE id = 1".to_string(), 0), ("DELETE t".into(), 0), ("TRUNCATE TABLE t".into(), 0),
            (format!("UPDATE t SET {coluna} = 5 WHERE id = 1"), 0),
            (format!("UPDATE t SET {coluna} = 5, p = '{p}' WHERE id = 1"), 0),
            (format!("DELETE t WHERE id = 1; UPDATE t SET {coluna} = 5, p = '{p}' WHERE id = 2; DELETE t WHERE id = 2"), 0),
            (format!("UPDATE t SET {coluna} = 5"), 2627),
            ("UPDATE t SET p = 'x' WHERE id = 1".into(), mesma_chave),
            (crescer(1, 6000), mesma_chave),
        ] {
            let quando = format!("{caso}: {sql:.70}");
            b.run(&mut s, "BEGIN TRAN; SAVE TRAN s");
            assert_eq!(b.erro(&mut s, &sql), erro, "{quando}");
            b.engine.wal.lock().unwrap().flush().unwrap();
            b.engine.catalog.lock().unwrap().storage().commit_flush().unwrap();
            confere(&Banco::abrir(b.copia(), 256), &format!("{quando}, queda"));
            b.run(&mut s, "ROLLBACK TRAN s");
            confere(&b, &format!("{quando}, até o savepoint"));
            assert_eq!(b.erro(&mut s, &sql), erro, "{quando}");
            b.run(&mut s, "ROLLBACK");
            confere(&b, &format!("{quando}, desfeito"));
            let dir = b.copia();
            cortar_wal(&dir, 1);
            confere(&Banco::abrir(dir, 256), &format!("{quando}, queda no ROLLBACK"));
        }
    }
}

/// Regravar a tabela troca os nomes do armazenamento e apaga o aviso do CHECKDB: ele vai antes para o log, sem os valores.
#[test]
fn alter_que_regrava_registra_o_nome_de_coluna_diferente() {
    let b = pagina_cheia("aviso_alter");
    let alterar = |sql: &str| com_log(|| b.run(&mut b.engine.new_session(), sql)).1;
    assert_eq!(alterar("ALTER TABLE t ADD c int NOT NULL DEFAULT 7777"), "");
    b.run(&mut b.engine.new_session(), "EXEC sp_rename 't.v', 'w', 'COLUMN'");
    // Não regrava: o aviso do CHECKDB continua lá.
    assert_eq!(alterar("ALTER TABLE t ADD CONSTRAINT ck CHECK (w > 0)"), "");
    let log = alterar("ALTER TABLE t ADD d int NULL");
    assert_eq!(log.matches("'w' no catálogo e 'v' no armazenamento").count(), 1, "{log}");
    assert!(log.contains("ALTER TABLE") && log.contains("'master.dbo.t'") && !log.contains("7777"), "{log}");
    assert_eq!(alterar("ALTER TABLE t DROP COLUMN d"), "");
}

/// Fora do filtro as linhas podem repetir a chave: nem a abertura nem o CHECKDB acusam o índice único filtrado.
#[test]
fn indice_unico_filtrado_nao_e_acusado_de_repeticao() {
    let b = pagina_cheia("filtrado");
    let mut s = b.engine.new_session();
    b.run(&mut s, "CREATE UNIQUE INDEX uf ON t(v) WHERE v IS NOT NULL");
    let uf = indice(&b, "::uf");
    b.engine.catalog.lock().unwrap().storage().drop_index(&uf).unwrap();
    b.run(&mut s, "INSERT t VALUES (4, NULL, 'x'), (5, NULL, 'y')");
    let dir = b.copia();
    let (b, log) = com_log(|| Banco::abrir(dir, 256));
    assert!(log.contains("table=master.dbo.t index=uf rows=5") && !log.contains("repetidas"), "{log}");
    assert!(b.ver("DBCC CHECKDB").ends_with(",OK"));
    assert_eq!(b.ver("SELECT id FROM t WHERE v IS NULL ORDER BY id"), "4;5");
}

/// Medido pela contagem do cache: a abertura de uma pasta certa não lê página de tabela com linhas.
#[test]
fn abertura_sem_divergencia_nao_le_as_tabelas() {
    let b = pagina_cheia("sem_leitura");
    b.run(&mut b.engine.new_session(), &format!("CREATE UNIQUE INDEX ux ON t(v); CREATE TABLE vazia(id int NOT NULL PRIMARY KEY); \
        CREATE TABLE m(id int IDENTITY PRIMARY KEY, p varchar(max)); INSERT m VALUES {}", vec![format!("('{}')", "m".repeat(9000)); 40].join(",")));
    let lidas = |b: &Banco| {
        let e = b.engine.catalog.lock().unwrap().storage_ref().buffer_pool_stats();
        e.hits + e.misses
    };
    let dir = b.copia();
    drop(Engine::open(dir.clone()).unwrap());
    let certa = Banco::abrir(dir, 256);
    // Só a página da tabela vazia, para saber que o índice vazio dela está certo.
    let da_vazia = {
        let cat = certa.engine.catalog.lock().unwrap();
        cat.storage_ref().table_pages(&cat.storage_key_for("master", "dbo", "vazia").unwrap()).unwrap().len() as u64
    };
    assert_eq!(lidas(&certa), da_vazia);
    // Com um índice faltando, só a tabela dele é lida.
    let ux = indice(&certa, "::ux");
    certa.engine.catalog.lock().unwrap().storage().drop_index(&ux).unwrap();
    certa.engine.catalog.lock().unwrap().storage().checkpoint().unwrap();
    assert_eq!(lidas(&Banco::abrir(certa.copia(), 256)), da_vazia + 1);
}

/// Queda em cada intervalo entre os arquivos do CHECKPOINT com uma transação aberta, e o mesmo na recuperação seguinte.
#[test]
fn queda_entre_os_arquivos_do_checkpoint() {
    for arquivo in ["catalog_meta.json", "catalog.json", "indexes.json", "nenhum"] {
        let b = pagina_cheia("checkpoint");
        let mut a = b.engine.new_session();
        b.run(&mut a, &format!("CREATE UNIQUE INDEX ux ON t(v); BEGIN TRAN; UPDATE t SET v = 99 WHERE id = 1; {}; DELETE t WHERE id = 2; \
            ALTER TABLE t ADD c int NOT NULL DEFAULT 1; INSERT t VALUES (4, 40, 'x', 2)", crescer(3, 6000)));
        let trava = b.dir.join(format!("{arquivo}.tmp"));
        std::fs::create_dir(&trava).unwrap();
        let r = b.engine.execute_in_session_strict(&mut b.engine.new_session(), "CHECKPOINT");
        std::fs::remove_dir(trava).unwrap();
        assert!(r.is_err() || ["nenhum", "catalog_meta.json"].contains(&arquivo), "{arquivo}");
        for seguinte in ["catalog_meta.json", "catalog.json", "indexes.json", "caswal.log"] {
            let dir = b.copia();
            if seguinte == "caswal.log" { cair_antes_de_cortar_o_wal(&dir, 256); } else { recuperar_ate(&dir, seguinte, 256); }
            let caido = Banco::abrir(dir, 256);
            assert_eq!(caido.ver(TAMANHOS), "1,10,2500;2,20,2500;3,30,2500", "{arquivo}, {seguinte}");
            assert_eq!(caido.ver("SELECT id FROM t WHERE v = 20"), "2", "{arquivo}, {seguinte}");
            assert_eq!(caido.ver("SELECT COUNT(*) FROM t WHERE v = 99"), "0", "{arquivo}, {seguinte}");
            assert!(caido.ver("DBCC CHECKDB").ends_with(",OK"), "{arquivo}, {seguinte}");
        }
    }
}

#[test]
fn select_into_nao_confirmado_some_na_queda() {
    let b = Banco::novo("select_into", 256, "CREATE TABLE t(id int); INSERT t VALUES (1), (2)");
    let mut a = b.engine.new_session();
    b.run(&mut a, "BEGIN TRAN; SELECT * INTO copia FROM t; INSERT copia VALUES (3)");
    b.confere_queda("SELECT name FROM sys.tables ORDER BY name", "t");
    b.run(&mut a, "COMMIT");
    b.confere_queda("SELECT COUNT(*) FROM copia", "3");
}

/// Falta de energia: o WAL chegou ao disco e as páginas criadas depois do último fsync não.
#[test]
fn paginas_novas_perdidas_sao_refeitas() {
    let (n, g) = ("n".repeat(3000), "g".repeat(20_000));
    let muitas = |tabela: &str| format!("INSERT {tabela} VALUES {}", (100..160).map(|i| format!("({i},{i},'{n}')")).collect::<Vec<_>>().join(","));
    let consulta = "SELECT id, v, LEN(p) FROM t UNION ALL SELECT id, 0, 0 FROM a UNION ALL SELECT id, v, LEN(p) FROM z ORDER BY id";
    for (ddl, comando) in [("", muitas("t")), ("DROP TABLE a", muitas("z")), ("", "UPDATE t SET p = p + 'zz' WHERE id = 2".into())] {
        let b = Banco::novo("energia", 16, &format!("CREATE TABLE t(id int, v int, p varchar(max)); INSERT t VALUES (1,10,'x'), (2,20,'{g}'); \
            CREATE TABLE a(id int); INSERT a VALUES (3), (4); CREATE TABLE z(id int, v int, p varchar(8000)); INSERT z VALUES (5,50,'x')"));
        let mut a = b.engine.new_session();
        b.run(&mut a, &format!("BEGIN TRAN; {ddl}"));
        let antes = std::fs::metadata(b.dir.join("casdata.db")).unwrap().len() as usize;
        b.run(&mut a, &comando);
        b.engine.wal.lock().unwrap().flush().unwrap();
        for perda in 0..3 {
            let dir = b.copia();
            perder_paginas(&dir, antes, |_| perda);
            b.confere_pasta(dir, consulta, "1,10,1;2,20,20000;3,0,0;4,0,0;5,50,1");
        }
    }
}

/// Página gravada pela metade com linhas confirmadas que já saíram do WAL: a tabela dá erro, e o resto continua funcionando.
#[test]
fn pagina_ilegivel_so_impede_a_propria_tabela() {
    let b = pagina_cheia("ilegivel");
    b.run(&mut b.engine.new_session(), "CREATE UNIQUE INDEX ux ON t(v); CREATE DATABASE outro; CREATE TABLE outro.dbo.x(id int); \
        INSERT outro.dbo.x VALUES (7); CREATE TABLE y(id int); INSERT y VALUES (8)");
    // Abrir de novo descarta o WAL.
    let b = Banco::abrir(b.copia(), 256);
    let antes = b.copia();
    // O índice também falta: não pode ser refeito só com as linhas legíveis.
    let ux = indice(&b, "::ux");
    b.engine.catalog.lock().unwrap().storage().drop_index(&ux).unwrap();
    let mut a = b.engine.new_session();
    b.run(&mut a, "BEGIN TRAN; UPDATE t SET v = 99, p = REPLACE(p, 'a', 'z') WHERE id = 1; INSERT y VALUES (9)");
    b.engine.wal.lock().unwrap().flush().unwrap();
    b.engine.catalog.lock().unwrap().storage().commit_flush().unwrap();
    let dir = b.copia();
    let (velho, mut novo) = (std::fs::read(antes.join("casdata.db")).unwrap(), std::fs::read(dir.join("casdata.db")).unwrap());
    novo[4096..PAGINA].copy_from_slice(&velho[4096..PAGINA]);
    std::fs::write(dir.join("casdata.db"), novo).unwrap();
    let (mut caido, mut log) = com_log(|| Banco::abrir(dir, 256));
    for vez in 0..3 {
        assert!(log.contains("Índice não refeito: a tabela tem dados ilegíveis table=master.dbo.t index=ux"), "{vez}: {log}");
        assert!(caido.engine.catalog.lock().unwrap().storage_ref().get_index(&ux).unwrap().is_empty(), "{vez}");
        for sql in [TAMANHOS, "SELECT COUNT(*) FROM t", "SELECT id FROM t WHERE v = 20", "SELECT p FROM t WHERE id = 3", "INSERT t VALUES (4, 40, 'x')", "UPDATE t SET v = 1", "DELETE t"] {
            let r = caido.ver(sql);
            assert!(r.contains("dados ilegíveis"), "{vez}: {sql}: {r}");
        }
        assert_eq!(caido.ver("SELECT id FROM y UNION ALL SELECT id FROM outro.dbo.x ORDER BY id"), "7;8");
        assert!(caido.ver("DBCC CHECKDB").ends_with("ERRORS_FOUND"), "{vez}");
        // A segunda abertura é depois de parada limpa.
        if vez == 0 { caido.run(&mut caido.engine.new_session(), "CHECKPOINT"); }
        (caido, log) = com_log(|| Banco::abrir(caido.copia(), 256));
    }
    caido.run(&mut caido.engine.new_session(), "DROP TABLE t; CREATE TABLE t(id int, v int, p varchar(9)); INSERT t VALUES (1, 1, 'x')");
    caido.confere_queda(TAMANHOS, "1,1,1");
    let _ = std::fs::remove_dir_all(antes);
}

/// Zera páginas que têm outras depois delas no arquivo.
fn zerar(dir: &Path, paginas: &[usize]) {
    let path = dir.join("casdata.db");
    let mut dados = std::fs::read(&path).unwrap();
    for pagina in paginas {
        assert!((pagina + 1) * PAGINA < dados.len(), "a página {pagina} é a última");
        dados[pagina * PAGINA..(pagina + 1) * PAGINA].fill(0);
    }
    std::fs::write(path, dados).unwrap();
}

const TRES_TABELAS: &str = "SELECT id, v, LEN(p) FROM t UNION ALL SELECT id, v, LEN(p) FROM vazia UNION ALL SELECT id, v, LEN(p) FROM z \
    UNION ALL SELECT id, 0, 0 FROM outro.dbo.x ORDER BY v";

/// Linhas confirmadas que já saíram do WAL em `t`, `z` e no outro banco; `vazia` não tem nenhuma.
fn tres_tabelas(p: &str) -> Banco {
    let b = Banco::novo("zerada", 256, &format!("CREATE TABLE t(id int NOT NULL PRIMARY KEY, v int, p varchar(max)); \
        INSERT t VALUES (1, 10, '{p}'), (2, 20, '{p}'), (3, 30, '{p}'); CREATE TABLE vazia(id int NOT NULL PRIMARY KEY, v int, p varchar(max)); \
        CREATE TABLE z(id int, v int, p varchar(max)); INSERT z VALUES (1, 80, 'z'); \
        CREATE DATABASE outro; CREATE TABLE outro.dbo.x(id int); INSERT outro.dbo.x VALUES (7)"));
    Banco::abrir(b.copia(), 256)
}

/// Páginas criadas por `sql`, numa transação que `fim` termina ou deixa aberta, e que têm outras depois delas: a última é de `z`,
/// de outra sessão. O COMMIT dela grava em `catalog.json` as páginas das duas antes de gravar as próprias páginas.
fn paginas_no_meio(b: &Banco, sql: &str, fim: &str) -> Vec<usize> {
    let total = || std::fs::metadata(b.dir.join("casdata.db")).unwrap().len() as usize / PAGINA;
    let antes = total();
    let mut a = b.engine.new_session();
    b.run(&mut a, &format!("BEGIN TRAN; {sql}; {fim}"));
    let depois = total();
    b.run(&mut b.engine.new_session(), &format!("INSERT z VALUES (2, 90, '{0}'), (3, 91, '{0}')", "z".repeat(5000)));
    (antes..depois).collect()
}

/// Falta de energia: uma página nova ficou zerada no meio do arquivo. O que ela tinha está no WAL, ou é de uma tabela que nem foi
/// confirmada: nada se perde, e nenhuma outra tabela é afetada.
#[test]
fn pagina_nova_zerada_no_meio_e_refeita() {
    for (tamanho, tabela) in [(3000, "t"), (3000, "vazia"), (20_000, "t"), (20_000, "vazia")] {
        for fim in ["", "COMMIT"] {
            let b = tres_tabelas(&"a".repeat(3000));
            let p = "n".repeat(tamanho);
            let novas = paginas_no_meio(&b, &format!("INSERT {tabela} VALUES (4, 40, '{p}'), (5, 50, '{p}'), (6, 60, '{p}'), (7, 70, '{p}')"), fim);
            let linhas = if fim.is_empty() { String::new() } else { format!("4,40,{tamanho};5,50,{tamanho};6,60,{tamanho};7,70,{tamanho};") };
            let esperado = format!("7,0,0;1,10,3000;2,20,3000;3,30,3000;{linhas}1,80,1;2,90,5000;3,91,5000");
            for perdidas in novas.iter().map(|p| vec![*p]).chain([novas.clone()]) {
                let dir = b.copia();
                zerar(&dir, &perdidas);
                b.confere_pasta(dir, TRES_TABELAS, &esperado);
            }
        }
    }
}

/// O mesmo com páginas que o WAL não cita, só `catalog.json`: as linhas regravadas pelo ALTER TABLE e as do SELECT INTO.
#[test]
fn pagina_so_do_catalogo_zerada_no_meio_some_com_a_tabela_nao_confirmada() {
    for sql in ["ALTER TABLE t ADD c int NOT NULL DEFAULT 1", "SELECT * INTO copia FROM t"] {
        let b = tres_tabelas(&"a".repeat(3000));
        let novas = paginas_no_meio(&b, sql, "");
        let catalogo: serde_json::Value = serde_json::from_slice(&std::fs::read(b.dir.join("catalog.json")).unwrap()).unwrap();
        let listadas: Vec<u64> = catalogo["tables"].as_object().unwrap().values().flat_map(|t| t["pages"].as_array().unwrap()).map(|p| p.as_u64().unwrap()).collect();
        assert!(novas.len() > 1 && novas.iter().all(|p| listadas.contains(&(*p as u64))), "{sql}: {novas:?} {listadas:?}");
        for perdidas in novas.iter().map(|p| vec![*p]).chain([novas.clone()]) {
            let dir = b.copia();
            zerar(&dir, &perdidas);
            let quando = format!("{sql}: {perdidas:?}");
            let caido = Banco::abrir(dir, 256);
            assert_eq!(caido.ver(TRES_TABELAS), "7,0,0;1,10,3000;2,20,3000;3,30,3000;1,80,1;2,90,5000;3,91,5000", "{quando}");
            assert_eq!(caido.ver("SELECT name FROM sys.tables ORDER BY name"), "t;vazia;z", "{quando}");
            assert!(caido.ver("DBCC CHECKDB").ends_with(",OK"), "{quando}");
        }
    }
}

/// Página zerada que o WAL não explica: pode ter tido linhas confirmadas. Só a tabela dela fica ilegível, com aviso no log.
#[test]
fn pagina_antiga_zerada_no_meio_so_impede_a_propria_tabela() {
    for (tamanho, tabela) in [(3000, "t"), (20_000, "t"), (3000, "vazia")] {
        let b = tres_tabelas(&"a".repeat(tamanho));
        let da_tabela = {
            let cat = b.engine.catalog.lock().unwrap();
            let chave = cat.storage_key_for("master", "dbo", tabela).unwrap();
            cat.storage_ref().table_pages(&chave).unwrap()[0] as usize
        };
        // Com linha grande, a página depois da primeira de `t` é a primeira parte dela.
        let perdida = if tamanho > 8000 { da_tabela + 1 } else { da_tabela };
        paginas_no_meio(&b, "SELECT 1", "COMMIT");
        let dir = b.copia();
        zerar(&dir, &[perdida]);
        let (mut caido, mut log) = com_log(|| Banco::abrir(dir, 256));
        assert!(log.contains(&format!("table=master.dbo.{tabela} page={perdida}")), "{log}");
        for vez in 0..2 {
            for sql in [format!("SELECT COUNT(*) FROM {tabela}"), format!("SELECT v FROM {tabela} WHERE id = 1"), format!("INSERT {tabela} VALUES (9, 9, 'x')")] {
                assert!(caido.ver(&sql).contains("dados ilegíveis"), "{vez}: {sql}: {}", caido.ver(&sql));
            }
            let outra = if tabela == "t" { ("vazia", "0") } else { ("t", "3") };
            assert_eq!(caido.ver(&format!("SELECT COUNT(*) FROM {}", outra.0)), outra.1);
            assert_eq!(caido.ver("SELECT v FROM z UNION ALL SELECT id FROM outro.dbo.x ORDER BY v"), "7;80;90;91");
            assert!(caido.ver("DBCC CHECKDB").ends_with("ERRORS_FOUND"));
            (caido, log) = com_log(|| Banco::abrir(caido.copia(), 256));
            assert!(log.contains(&format!("tem dados ilegíveis table=master.dbo.{tabela}")), "{vez}: {log}");
        }
        caido.run(&mut caido.engine.new_session(), &format!("DROP TABLE {tabela}; CREATE TABLE {tabela}(id int); INSERT {tabela} VALUES (1)"));
        caido.confere_queda(&format!("SELECT id FROM {tabela}"), "1");
    }
}

/// COR-58: com uma tabela ilegível, a página ilegível que nenhuma linha alcança pode ser dela, e fica como está para um resgate.
/// Sem nenhuma, ela é sobra e vira vazia.
#[test]
fn pagina_ilegivel_sem_dono_fica_se_uma_tabela_ficou_ilegivel() {
    let zerada = |dir: &Path, pagina: usize| std::fs::read(dir.join("casdata.db")).unwrap()[pagina * PAGINA..(pagina + 1) * PAGINA].iter().all(|b| *b == 0);
    for caso in ["duas da mesma linha", "ponteiro e parte", "sem dono"] {
        let b = tres_tabelas(&"a".repeat(20_000));
        let heap = {
            let cat = b.engine.catalog.lock().unwrap();
            let chave = cat.storage_key_for("master", "dbo", "t").unwrap();
            cat.storage_ref().table_pages(&chave).unwrap()[0] as usize
        };
        // A primeira linha de `t` ocupa as três páginas depois da dela.
        let perdidas = match caso {
            "duas da mesma linha" => vec![heap + 1, heap + 2],
            "ponteiro e parte" => vec![heap, heap + 2],
            _ => {
                b.run(&mut b.engine.new_session(), "DELETE t WHERE id = 1; CHECKPOINT");
                vec![heap + 2]
            }
        };
        paginas_no_meio(&b, "SELECT 1", "COMMIT");
        let dir = b.copia();
        zerar(&dir, &perdidas);
        let total = std::fs::metadata(dir.join("casdata.db")).unwrap().len();
        let mut caido = Banco::abrir(dir, 256);
        for vez in 0..3 {
            let quando = format!("{caso}, {vez}");
            for pagina in &perdidas {
                assert_eq!(zerada(&caido.dir, *pagina), caso != "sem dono", "{quando}: página {pagina}");
            }
            if caso == "sem dono" {
                assert_eq!(caido.ver("SELECT id FROM t ORDER BY id"), "2;3", "{quando}");
                assert!(caido.ver("DBCC CHECKDB").ends_with(",OK"), "{quando}");
            } else {
                assert!(caido.ver("SELECT COUNT(*) FROM t").contains("dados ilegíveis"), "{quando}");
            }
            assert_eq!(caido.ver("SELECT v FROM z UNION ALL SELECT id FROM outro.dbo.x ORDER BY v"), "7;80;90;91", "{quando}");
            // Páginas novas não ocupam as que ficaram, nem em outra queda.
            caido.run(&mut caido.engine.new_session(), &format!("INSERT vazia VALUES ({vez}, 1, '{}')", "n".repeat(20_000)));
            assert!(std::fs::metadata(caido.dir.join("casdata.db")).unwrap().len() > total, "{quando}");
            caido = Banco::abrir(caido.copia(), 256);
            assert_eq!(caido.ver("SELECT COUNT(*) FROM vazia"), (vez + 1).to_string(), "{quando}");
        }
        caido.run(&mut caido.engine.new_session(), "DROP TABLE t; CREATE TABLE t(id int); INSERT t VALUES (1)");
        caido.confere_queda("SELECT id FROM t", "1");
    }
}

/// COR-58: a página ilegível preservada não impede o RESTORE, nem de outro banco nem por cima do banco que a tinha.
#[test]
fn restore_com_pagina_ilegivel_preservada() {
    const AVISO: &str = "Aviso: Há dados ilegíveis fora do banco restaurado.";
    let bak = pasta("bak");
    std::fs::create_dir_all(&bak).unwrap();
    let (outro, ruim) = (bak.join("outro.bak").display().to_string(), bak.join("ruim.bak").display().to_string());
    let b = tres_tabelas("a");
    b.run(&mut b.engine.new_session(), &format!("CREATE DATABASE ruim; CREATE TABLE ruim.dbo.t(id int NOT NULL PRIMARY KEY, p varchar(max)); \
        INSERT ruim.dbo.t VALUES (1, '{}'); BACKUP DATABASE outro TO DISK = '{outro}'; BACKUP DATABASE ruim TO DISK = '{ruim}'", "p".repeat(20_000)));
    let b = Banco::abrir(b.copia(), 256);
    let heap = {
        let cat = b.engine.catalog.lock().unwrap();
        cat.storage_ref().table_pages(&cat.storage_key_for("ruim", "dbo", "t").unwrap()).unwrap()[0] as usize
    };
    paginas_no_meio(&b, "SELECT 1", "COMMIT");
    let dir = b.copia();
    let perdidas = [heap + 1, heap + 2];
    zerar(&dir, &perdidas);
    let mut caido = Banco::abrir(dir, 256);
    let restaurar = |b: &Banco, sql: String| b.engine.execute_in_session_strict(&mut b.engine.new_session(), &sql)
        .unwrap_or_else(|e| panic!("{sql}: {e}")).info_messages;
    let confere = |b: &Banco, quando: &str| {
        for sql in ["SELECT COUNT(*) FROM ruim.dbo.t", "SELECT LEN(p) FROM ruim.dbo.t WHERE id = 1"] {
            assert!(b.ver(sql).contains("dados ilegíveis"), "{quando}: {sql}: {}", b.ver(sql));
        }
        // consistency_errors: as duas páginas, e no banco delas também a tabela.
        for (db, erros) in [("outro", "2"), ("novo", "2"), ("ruim", "3")] {
            assert_eq!(b.ver(&format!("DBCC CHECKDB ({db})")).split(',').nth(5), Some(erros), "{quando}: {db}");
        }
        assert_eq!(b.ver("SELECT v FROM z UNION ALL SELECT id FROM outro.dbo.x UNION ALL SELECT id FROM novo.dbo.x ORDER BY v"), "7;7;80;90;91", "{quando}");
    };
    for sql in [format!("RESTORE DATABASE outro FROM DISK = '{outro}' WITH REPLACE"), format!("RESTORE DATABASE novo FROM DISK = '{outro}'")] {
        let mensagens = restaurar(&caido, sql);
        assert!(mensagens.iter().any(|m| m == AVISO), "{mensagens:?}");
    }
    confere(&caido, "depois do RESTORE");
    caido = Banco::abrir(caido.copia(), 256);
    confere(&caido, "reaberto");
    let mensagens = restaurar(&caido, format!("RESTORE DATABASE ruim FROM DISK = '{ruim}' WITH REPLACE"));
    assert!(mensagens.iter().any(|m| m == AVISO), "{mensagens:?}");
    caido = Banco::abrir(caido.copia(), 256);
    assert_eq!(caido.ver("SELECT id, LEN(p) FROM ruim.dbo.t WHERE id = 1"), "1,20000");
    // As páginas antigas ficam sem dono e continuam no arquivo.
    let dados = std::fs::read(caido.dir.join("casdata.db")).unwrap();
    assert!(perdidas.iter().all(|p| dados[p * PAGINA..(p + 1) * PAGINA].iter().all(|b| *b == 0)));
    assert_eq!(caido.ver("DBCC CHECKDB (ruim)").split(',').nth(5), Some("2"));
    let _ = std::fs::remove_dir_all(bak);
}

/// Uma falha em cada arquivo que a recuperação grava: a abertura para antes de cortar o WAL, e a seguinte recupera tudo.
#[test]
fn falha_em_qualquer_arquivo_interrompe_a_recuperacao() {
    let b = pagina_cheia("falha");
    b.run(&mut b.engine.new_session(), "CREATE UNIQUE INDEX ux ON t(v); CREATE TABLE velha(id int NOT NULL PRIMARY KEY); INSERT velha VALUES (5)");
    let mut a = b.engine.new_session();
    b.run(&mut a, &format!("BEGIN TRAN; CREATE TABLE n(id int NOT NULL PRIMARY KEY); INSERT n VALUES (1); DROP TABLE velha; {}; UPDATE t SET v = 99 WHERE id = 2", crescer(1, 6000)));
    b.engine.wal.lock().unwrap().flush().unwrap();
    b.engine.catalog.lock().unwrap().storage().commit_flush().unwrap();
    let confere = |dir: PathBuf, quando: &str| {
        let caido = Banco::abrir(dir, 16);
        assert_eq!(caido.ver(TAMANHOS), "1,10,2500;2,20,2500;3,30,2500", "{quando}");
        assert_eq!(caido.ver("SELECT name FROM sys.tables ORDER BY name"), "t;velha", "{quando}");
        assert_eq!(caido.ver("SELECT id FROM velha"), "5", "{quando}");
        assert_eq!(caido.ver("SELECT id FROM t WHERE v = 20"), "2", "{quando}");
        assert!(caido.ver("DBCC CHECKDB").ends_with(",OK"), "{quando}");
    };
    for arquivo in ["catalog_meta.json", "catalog.json", "indexes.json"] {
        let dir = b.copia();
        let wal = std::fs::read(dir.join("caswal.log")).unwrap();
        assert!(!recuperar_ate(&dir, arquivo, 16), "{arquivo}");
        assert!(std::fs::read(dir.join("caswal.log")).unwrap().starts_with(&wal), "{arquivo}: WAL cortado");
        confere(dir, arquivo);
    }
    // Trava compartilhada: a leitura funciona e a gravação falha.
    #[cfg(windows)]
    for arquivo in ["casdata.db", "caswal.log"] {
        let dir = b.copia();
        let wal = std::fs::read(dir.join("caswal.log")).unwrap();
        let trava = std::fs::File::open(dir.join(arquivo)).unwrap();
        trava.try_lock_shared().unwrap();
        assert!(Engine::open_with_buffer_pool(dir.clone(), 16).is_err(), "{arquivo}");
        drop(trava);
        let depois = std::fs::read(dir.join("caswal.log")).unwrap();
        // A trava não impede o corte: no WAL, o que falha é o Checkpoint seguinte, com tudo já no disco.
        assert!(depois.starts_with(&wal) || (arquivo == "caswal.log" && depois.is_empty()), "{arquivo}: WAL cortado");
        confere(dir, arquivo);
    }
    // Conteúdo ilegível: catálogo não vira catálogo vazio, e os índices são refeitos.
    for arquivo in ["catalog_meta.json", "catalog.json", "indexes.json"] {
        let dir = b.copia();
        let (wal, original) = (std::fs::read(dir.join("caswal.log")).unwrap(), std::fs::read(dir.join(arquivo)).unwrap());
        std::fs::write(dir.join(arquivo), &original[..original.len() / 2]).unwrap();
        if arquivo != "indexes.json" {
            assert!(Engine::open_with_buffer_pool(dir.clone(), 16).is_err(), "{arquivo}");
            assert_eq!(std::fs::read(dir.join("caswal.log")).unwrap(), wal, "{arquivo}");
            std::fs::write(dir.join(arquivo), original).unwrap();
        }
        confere(dir, &format!("{arquivo} ilegível"));
    }
}

/// Tudo o que há na pasta: caminho e conteúdo (`None`: pasta).
fn fotografar(dir: &Path) -> std::collections::BTreeMap<PathBuf, Option<Vec<u8>>> {
    let mut foto = std::collections::BTreeMap::new();
    for entrada in std::fs::read_dir(dir).unwrap() {
        let caminho = entrada.unwrap().path();
        if caminho.is_dir() {
            foto.extend(fotografar(&caminho));
            foto.insert(caminho, None);
        } else {
            foto.insert(caminho.clone(), Some(std::fs::read(&caminho).unwrap()));
        }
    }
    foto
}

/// Versão mais nova marca `catalog.json` com 0xFF no primeiro byte: nenhum caminho abre a pasta nem muda nada nela.
#[test]
fn pasta_de_versao_mais_nova_nao_e_aberta_nem_alterada() {
    let b = pagina_cheia("mais_nova");
    let mut s = b.engine.new_session();
    b.run(&mut s, "CREATE UNIQUE INDEX ix ON t(v)");
    let bak = pasta("mais_nova_bak");
    std::fs::create_dir_all(&bak).unwrap();
    let bak = bak.join("m.bak");
    b.run(&mut s, &format!("BACKUP DATABASE master TO DISK = '{}'", bak.display()));
    b.run(&mut s, "BEGIN TRAN; UPDATE t SET v = v + 1");
    b.engine.wal.lock().unwrap().flush().unwrap();
    let marcar = |arquivo: PathBuf| {
        let bytes = std::fs::read(&arquivo).unwrap();
        std::fs::write(arquivo, [&[0xFF], &bytes[..]].concat()).unwrap();
    };
    for caso in ["queda", "sem casdata.db", "RESTORE pendente", "RESTORE pendente com o catálogo na reversão"] {
        let dir = b.copia();
        let reversao = dir.join(".restore-rollback-00000000-0000-0000-0000-000000000001");
        if caso.starts_with("RESTORE") {
            std::fs::create_dir(&reversao).unwrap();
            let nomes = ["casdata.db", "catalog.json", "catalog_meta.json", "extended_catalog.json", "restore_state_x.json"];
            let arquivos: Vec<_> = nomes.iter().map(|nome| (nome, std::fs::copy(dir.join(nome), reversao.join(nome)).is_ok())).collect();
            let marca = serde_json::json!({ "id": "00000000-0000-0000-0000-000000000001", "files": arquivos });
            std::fs::write(dir.join(cassql_catalog::PENDING_RESTORE), marca.to_string()).unwrap();
        }
        match caso {
            "sem casdata.db" => std::fs::remove_file(dir.join("casdata.db")).unwrap(),
            "RESTORE pendente com o catálogo na reversão" => std::fs::remove_file(dir.join("catalog.json")).unwrap(),
            _ => {}
        }
        marcar(if dir.join("catalog.json").exists() { dir.join("catalog.json") } else { reversao.join("catalog.json") });
        let antes = fotografar(&dir);
        #[allow(clippy::type_complexity)]
        let caminhos: [(&str, fn(&Path, &Path) -> cassql_core::CasResult<()>); 5] = [
            ("motor", |dir, _| Engine::open(dir.to_path_buf()).map(drop)),
            ("catálogo, como na CLI", |dir, _| cassql_catalog::CatalogManager::open(dir.to_path_buf()).map(drop)),
            ("armazenamento", |dir, _| if dir.join("catalog.json").exists() { cassql_storage::StorageManager::open(dir.to_path_buf()).map(drop) } else { Engine::open(dir.to_path_buf()).map(drop) }),
            ("RESTORE", |dir, bak| cassql_backup::restore_database_full(bak, dir, &cassql_backup::RestoreOptions { replace: true, ..Default::default() }).map(drop)),
            ("RESTORE WITH RECOVERY", |dir, _| cassql_backup::complete_recovery_db(dir, "master").map(drop)),
        ];
        for (caminho, abrir) in caminhos {
            let erro = abrir(&dir, &bak).expect_err(caminho).to_string();
            assert!(fotografar(&dir) == antes, "{caso}, {caminho}: a pasta mudou");
            assert!(erro.contains("versão mais nova do casSQL"), "{caso}, {caminho}: {erro}");
        }
    }
}

/// Banco `b1` com PRIMARY KEY, índice único e índice comum, e a pasta para os backups dele.
fn banco_com_indices(tag: &str) -> (Banco, SessionState, PathBuf) {
    let bak = pasta("bak");
    std::fs::create_dir_all(&bak).unwrap();
    let b = Banco::novo(tag, 256, "CREATE DATABASE b1");
    let mut s = b.engine.new_session();
    for sql in ["CREATE TABLE b1.dbo.t(id int NOT NULL PRIMARY KEY, v int NULL, k varchar(9) NULL)", "CREATE UNIQUE INDEX ux ON b1.dbo.t(v)",
        "CREATE INDEX ix ON b1.dbo.t(k)", "INSERT b1.dbo.t VALUES (1, 10, 'a'), (2, 20, 'b')"] {
        b.run(&mut s, sql);
    }
    (b, s, bak)
}

#[track_caller]
fn confere_indices(b: &Banco, db: &str, linhas: usize, quando: &str) {
    let mut s = b.engine.new_session();
    assert_eq!(b.ver(&format!("SELECT COUNT(*) FROM {db}.dbo.t")), linhas.to_string(), "{quando}");
    assert_eq!(b.ver(&format!("SELECT id FROM {db}.dbo.t WHERE v = 20")), "2", "{quando}");
    assert_eq!(b.ver(&format!("SELECT id FROM {db}.dbo.t WHERE k = 'b'")), "2", "{quando}");
    {
        let cat = b.engine.catalog.lock().unwrap();
        let indices = cat.storage_ref().list_table_indexes(&cat.storage_key_for(db, "dbo", "t").unwrap());
        assert_eq!(indices.len(), 3, "{quando}: {indices:?}");
        for indice in indices {
            assert_eq!(cat.storage_ref().get_index(&indice.name).unwrap().len(), linhas, "{quando}: {}", indice.name);
        }
    }
    assert_eq!(b.erro(&mut s, &format!("INSERT {db}.dbo.t VALUES (9, 20, 'x')")), 2601, "{quando}");
    assert_eq!(b.erro(&mut s, &format!("UPDATE {db}.dbo.t SET v = 10 WHERE id = 2")), 2601, "{quando}");
    assert!(b.ver(&format!("DBCC CHECKDB ({db})")).ends_with(",OK"), "{quando}");
}

/// Até a 0.2.0 o RESTORE deixava os índices só no catálogo: o criado com CREATE UNIQUE INDEX não recusava mais repetidas.
#[test]
fn restore_refaz_os_indices() {
    let completo = "RESTORE DATABASE b1 FROM DISK = '{full}' WITH REPLACE";
    let sem_recovery = format!("{completo}, NORECOVERY");
    let casos: [(&str, &str, usize, Vec<&str>); 4] = [
        ("por cima", "b1", 2, vec![completo]),
        ("nome novo", "b2", 2, vec!["RESTORE DATABASE b2 FROM DISK = '{full}'"]),
        ("NORECOVERY e RECOVERY", "b1", 2, vec![sem_recovery.as_str(), "RESTORE DATABASE b1 WITH RECOVERY"]),
        ("com log", "b1", 3, vec![sem_recovery.as_str(), "RESTORE LOG b1 FROM DISK = '{log}' WITH RECOVERY"]),
    ];
    for (caso, db, linhas, comandos) in casos {
        let (b, mut s, bak) = banco_com_indices("restore");
        let (full, log) = (bak.join("b.bak").display().to_string(), bak.join("b.trn").display().to_string());
        b.run(&mut s, &format!("BACKUP DATABASE b1 TO DISK = '{full}'"));
        b.run(&mut s, "INSERT b1.dbo.t VALUES (3, 30, 'c')");
        b.run(&mut s, &format!("BACKUP LOG b1 TO DISK = '{log}'"));
        b.run(&mut s, "DELETE b1.dbo.t");
        for sql in comandos {
            b.run(&mut s, &sql.replace("{full}", &full).replace("{log}", &log));
        }
        confere_indices(&b, db, linhas, caso);
        confere_indices(&Banco::abrir(b.copia(), 256), db, linhas, &format!("{caso}, queda"));
        let _ = std::fs::remove_dir_all(bak);
    }
}

/// Só com avisos, como o da coluna renomeada, a situação é OK, e o aviso vai nas mensagens.
#[test]
fn checkdb_so_com_avisos_responde_ok() {
    let b = pagina_cheia("so_avisos");
    let mut s = b.engine.new_session();
    b.run(&mut s, "EXEC sp_rename 't.v', 'w', 'COLUMN'");
    let r = b.engine.execute_in_session_strict(&mut s, "DBCC CHECKDB").unwrap();
    assert_eq!(r.rows[0].last().unwrap(), "OK");
    assert!(r.info_messages.join("
").contains("Aviso: Tabela 'master.dbo.t'"), "{:?}", r.info_messages);
}

/// Logs que inserem, alteram e excluem: os índices são os das linhas do último log aplicado, seja qual for o comando que põe no ar.
#[test]
fn restore_de_varios_logs_refaz_os_indices_com_as_linhas_finais() {
    for fim in ["RESTORE LOG b1 FROM DISK = '{2}' WITH RECOVERY", "RESTORE LOG b1 FROM DISK = '{2}' WITH NORECOVERY; RESTORE DATABASE b1 WITH RECOVERY"] {
        let (b, mut s, bak) = banco_com_indices("restore_logs");
        let arquivo = |n: usize| bak.join(format!("{n}.bak")).display().to_string();
        b.run(&mut s, &format!("BACKUP DATABASE b1 TO DISK = '{}'", arquivo(0)));
        b.run(&mut s, "INSERT b1.dbo.t VALUES (3, 30, 'c'), (4, 40, 'd'); UPDATE b1.dbo.t SET v = 11, k = 'z' WHERE id = 1");
        b.run(&mut s, &format!("BACKUP LOG b1 TO DISK = '{}'", arquivo(1)));
        b.run(&mut s, "DELETE b1.dbo.t WHERE id = 2; UPDATE b1.dbo.t SET v = 20, k = 'b' WHERE id = 3; INSERT b1.dbo.t VALUES (5, 50, 'e')");
        b.run(&mut s, &format!("BACKUP LOG b1 TO DISK = '{}'", arquivo(2)));
        b.run(&mut s, "DELETE b1.dbo.t");
        b.run(&mut s, &format!("RESTORE DATABASE b1 FROM DISK = '{}' WITH REPLACE, NORECOVERY", arquivo(0)));
        b.run(&mut s, &format!("RESTORE LOG b1 FROM DISK = '{}' WITH NORECOVERY", arquivo(1)));
        for sql in fim.split("; ") {
            b.run(&mut s, &sql.replace("{2}", &arquivo(2)));
        }
        for (b, quando) in [(&b, "restaurado"), (&Banco::abrir(b.copia(), 256), "queda")] {
            assert_eq!(b.ver("SELECT id, v, k FROM b1.dbo.t ORDER BY id"), "1,11,z;3,20,b;4,40,d;5,50,e", "{fim}: {quando}");
            for (filtro, id) in [("id = 3", "3"), ("id = 2", ""), ("v = 20", "3"), ("v = 11", "1"), ("v = 10", ""), ("v = 30", ""), ("k = 'b'", "3"), ("k = 'a'", ""), ("k = 'z'", "1")] {
                assert_eq!(b.ver(&format!("SELECT id FROM b1.dbo.t WHERE {filtro}")), id, "{fim}: {quando}: {filtro}");
            }
            assert!(b.ver("DBCC CHECKDB (b1)").ends_with(",OK"), "{fim}: {quando}");
            let mut s = b.engine.new_session();
            assert_eq!(b.erro(&mut s, "INSERT b1.dbo.t VALUES (9, 20, 'x')"), 2601, "{fim}: {quando}");
            b.run(&mut s, "INSERT b1.dbo.t VALUES (2, 30, 'a')");
        }
        let _ = std::fs::remove_dir_all(bak);
    }
}

/// Queda com os índices refeitos só na memória: a pasta ainda é a de antes do RESTORE, com os índices dela, e ele pode ser repetido.
/// Na troca dos arquivos, a queda em qualquer ponto antes da confirmação volta ao que era; depois dela, vale o restaurado.
#[test]
fn queda_ao_refazer_os_indices_do_restore() {
    let (b, mut s, bak) = banco_com_indices("restore_queda");
    let restaurar = format!("RESTORE DATABASE b1 FROM DISK = '{}' WITH REPLACE", bak.join("b.bak").display());
    b.run(&mut s, &format!("BACKUP DATABASE b1 TO DISK = '{}'", bak.join("b.bak").display()));
    b.run(&mut s, "INSERT b1.dbo.t VALUES (3, 30, 'c')");
    let caida = pasta("copia");
    QUEDA_NO_LOG.set(Some(("Índice refeito a partir das linhas", b.dir.clone(), caida.clone())));
    com_log(|| b.run(&mut s, &restaurar));
    assert!(QUEDA_NO_LOG.take().is_none(), "o RESTORE não refez os índices");
    let novo = b.copia();
    let estado = std::fs::read_dir(&novo).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap())
        .find(|n| n.starts_with("restore_state_")).unwrap();
    let nomes = ["casdata.db", "catalog.json", "indexes.json", "catalog_meta.json", "extended_catalog.json", &estado];
    let id = "00000000-0000-0000-0000-000000000001";
    let marca = serde_json::json!({ "id": id, "files": nomes.map(|n| (n, caida.join(n).exists())) }).to_string();
    for trocados in 0..=nomes.len() {
        let dir = pasta("copia");
        copiar(&caida, &dir);
        let reversao = dir.join(format!(".restore-rollback-{id}"));
        std::fs::create_dir(&reversao).unwrap();
        std::fs::write(dir.join(cassql_catalog::PENDING_RESTORE), &marca).unwrap();
        for nome in &nomes[..trocados] {
            if dir.join(nome).exists() { std::fs::rename(dir.join(nome), reversao.join(nome)).unwrap(); }
            std::fs::copy(novo.join(nome), dir.join(nome)).unwrap();
        }
        // Todos trocados e a marca já na reversão: o RESTORE está confirmado, e só faltava apagá-la.
        if trocados == nomes.len() {
            let confirmado = pasta("copia");
            copiar(&dir, &confirmado);
            let marca = confirmado.join(cassql_catalog::PENDING_RESTORE);
            std::fs::rename(&marca, confirmado.join(reversao.file_name().unwrap()).join(cassql_catalog::PENDING_RESTORE)).unwrap();
            confere_indices(&Banco::abrir(confirmado, 256), "b1", 2, "depois da troca");
        }
        confere_indices(&Banco::abrir(dir, 256), "b1", 3, &format!("{trocados} arquivos trocados"));
    }
    confere_indices(&b, "b1", 2, "terminado");
    let caido = Banco::abrir(caida, 256);
    confere_indices(&caido, "b1", 3, "queda no meio");
    caido.run(&mut caido.engine.new_session(), &restaurar);
    confere_indices(&caido, "b1", 2, "repetido");
    let _ = std::fs::remove_dir_all(bak);
}

/// Backup com repetidas num índice único: os dados voltam inteiros, novas são recusadas, e a resposta e o log citam a tabela e o índice.
#[test]
fn restore_mantem_as_repetidas_do_backup_e_avisa() {
    let (b, mut s, bak) = banco_com_indices("restore_repetidas");
    let ux = indice(&b, "::ux");
    b.engine.catalog.lock().unwrap().storage().drop_index(&ux).unwrap();
    b.run(&mut s, "INSERT b1.dbo.t VALUES (3, 7777, 'c'), (4, 7777, 'd')");
    b.run(&mut s, &format!("BACKUP DATABASE b1 TO DISK = '{}'", bak.join("b.bak").display()));
    let restaurar = format!("RESTORE DATABASE b1 FROM DISK = '{}' WITH REPLACE", bak.join("b.bak").display());
    let (r, log) = com_log(|| b.engine.execute_in_session_strict(&mut s, &restaurar).unwrap());
    let resposta = r.info_messages.join("\n");
    for (onde, texto) in [("resposta", &resposta), ("log", &log)] {
        assert!(texto.lines().any(|l| l.contains("chaves repetidas") && l.contains("b1.dbo.t") && l.contains("ux")), "{onde}: {texto}");
        assert!(!texto.contains("7777"), "{onde}: {texto}");
    }
    for (b, quando) in [(&b, "restaurado"), (&Banco::abrir(b.copia(), 256), "queda")] {
        assert_eq!(b.ver("SELECT id FROM b1.dbo.t ORDER BY id"), "1;2;3;4", "{quando}");
        assert_eq!(b.ver("SELECT id FROM b1.dbo.t WHERE v = 7777 ORDER BY id"), "3;4", "{quando}");
        for v in [20, 7777] {
            assert_eq!(b.erro(&mut b.engine.new_session(), &format!("INSERT b1.dbo.t VALUES (9, {v}, 'x')")), 2601, "{quando}: {v}");
        }
        assert!(b.ver("DBCC CHECKDB (b1)").ends_with(",ERRORS_FOUND"), "{quando}");
    }
    let _ = std::fs::remove_dir_all(bak);
}

struct Sorteio(u64);

impl Sorteio {
    fn ate(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 33) as usize % n
    }
}

/// O que uma sessão vê das próprias linhas: `t` por chave (valor, tamanho e letra), a quantidade de cada valor de `h` e as
/// tabelas que só ela cria, altera e apaga.
#[derive(Clone, Default)]
struct Linhas {
    t: BTreeMap<usize, (usize, usize, char)>,
    h: BTreeMap<usize, usize>,
    d: BTreeMap<String, Tabela>,
}

/// Colunas `c<n>`, cada uma com o valor `n` em todas as linhas, e as linhas por `id` (tamanho e letra de `p`).
#[derive(Clone, Default)]
struct Tabela {
    colunas: Vec<usize>,
    linhas: BTreeMap<usize, (usize, char)>,
}

/// Resultado esperado de `t`, de `h` e de cada consulta às demais tabelas.
struct Estado {
    t: String,
    h: String,
    consultas: Vec<(String, String)>,
}

#[derive(Default)]
struct Sessao {
    sessao: SessionState,
    confirmado: Linhas,
    atual: Linhas,
    savepoints: Vec<Linhas>,
    aberta: bool,
    ddl: bool,
}

fn esperado(sessoes: &[Sessao]) -> Estado {
    let mut t = BTreeMap::new();
    let mut h: BTreeMap<usize, usize> = BTreeMap::new();
    let mut consultas = Vec::new();
    let mut nomes = Vec::new();
    for s in sessoes {
        t.extend(s.confirmado.t.clone());
        for (a, n) in s.confirmado.h.iter().filter(|(_, n)| **n > 0) { *h.entry(*a).or_default() += n; }
        for (nome, tabela) in &s.confirmado.d {
            nomes.push(nome.clone());
            let colunas: String = tabela.colunas.iter().map(|c| format!(", c{c}")).collect();
            let valores: String = tabela.colunas.iter().map(|c| format!(",{c}")).collect();
            let linhas: Vec<_> = tabela.linhas.iter().map(|(id, (n, c))| format!("{id},{n},{c}{valores}")).collect();
            consultas.push((format!("SELECT id, LEN(p), LEFT(p, 1){colunas} FROM {nome} ORDER BY id"), linhas.join(";")));
            consultas.push((format!("SELECT COUNT(*) FROM sys.columns WHERE object_id = OBJECT_ID('{nome}')"), (2 + tabela.colunas.len()).to_string()));
        }
    }
    consultas.push(("SELECT name FROM sys.tables WHERE name LIKE 'd%' ORDER BY name".into(), nomes.join(";")));
    Estado {
        t: t.iter().map(|(id, (v, n, c))| format!("{id},{v},{n},{c}")).collect::<Vec<_>>().join(";"),
        h: h.iter().map(|(a, n)| format!("{a},{n}")).collect::<Vec<_>>().join(";"),
        consultas,
    }
}

fn confere_estado(b: &Banco, Estado { t, h, consultas }: &Estado, quando: &str) {
    assert_eq!(b.ver("SELECT id, v, LEN(p), LEFT(p, 1) FROM t ORDER BY id"), *t, "{quando}: t");
    assert_eq!(b.ver("SELECT a, COUNT(*) FROM h GROUP BY a ORDER BY a"), *h, "{quando}: h");
    for (sql, linhas) in consultas {
        assert_eq!(b.ver(sql), *linhas, "{quando}: {sql}");
    }
    // O índice aponta para cada linha.
    for linha in t.split(';').filter(|l| !l.is_empty()) {
        let mut partes = linha.split(',');
        let (id, v) = (partes.next().unwrap(), partes.next().unwrap());
        assert_eq!(b.ver(&format!("SELECT id FROM t WHERE v = {v}")), id, "{quando}: ux");
        assert_eq!(b.ver(&format!("SELECT v FROM t WHERE id = {id}")), v, "{quando}: pk");
    }
    let checkdb = b.ver("DBCC CHECKDB");
    assert!(checkdb.ends_with(",OK"), "{quando}: {checkdb}");
    let cat = b.engine.catalog.lock().unwrap();
    for indice in cat.storage_ref().list_indexes() {
        let guardadas = cat.storage_ref().scan_rows_with_ids(&indice.table).unwrap().len();
        let entradas = cat.storage_ref().index_range_scan(&indice.name, None, None).unwrap().len();
        assert_eq!(entradas, guardadas, "{quando}: {}", indice.name);
    }
}

/// Uma página que já existia ficou pela metade ou zerada: cada tabela devolve tudo ou dá erro, nunca linhas a menos.
fn confere_rasgada(r: &mut Sorteio, antes: &Path, dir: PathBuf, Estado { t, h, consultas }: &Estado, quando: &str) {
    let velho = std::fs::read(antes.join("casdata.db")).unwrap();
    let path = dir.join("casdata.db");
    let mut novo = std::fs::read(&path).unwrap();
    let mudaram: Vec<usize> = (0..velho.len().min(novo.len()) / PAGINA).map(|p| p * PAGINA)
        .filter(|p| velho[*p + PAGINA / 2..p + PAGINA] != novo[*p + PAGINA / 2..p + PAGINA]).collect();
    if !mudaram.is_empty() {
        let p = mudaram[r.ate(mudaram.len())];
        if r.ate(2) == 0 {
            novo[p..p + PAGINA].fill(0);
        } else {
            novo[p + PAGINA / 2..p + PAGINA].copy_from_slice(&velho[p + PAGINA / 2..p + PAGINA]);
        }
        std::fs::write(path, novo).unwrap();
    }
    if r.ate(2) == 0 { recuperar_ate_a_queda(&dir, 16); }
    let b = Banco::abrir(dir, 16);
    let fixas = [("SELECT id, v, LEN(p), LEFT(p, 1) FROM t ORDER BY id".to_string(), t.clone()), ("SELECT a, COUNT(*) FROM h GROUP BY a ORDER BY a".into(), h.clone())];
    for (sql, linhas) in fixas.iter().chain(consultas) {
        let obtido = b.ver(sql);
        assert!(obtido == *linhas || obtido.contains("dados ilegíveis"), "{quando}, página rasgada: {sql}\n obtido: {obtido}\n esperado: {linhas}");
    }
}

/// Mistura páginas de dois momentos: a gravação de várias páginas parou no meio.
fn misturar(r: &mut Sorteio, antes: &Path, depois: &Path) {
    let antigo = std::fs::read(antes.join("casdata.db")).unwrap();
    let path = depois.join("casdata.db");
    let mut novo = std::fs::read(&path).unwrap();
    for (de, para) in antigo.chunks(PAGINA).zip(novo.chunks_mut(PAGINA)) {
        if r.ate(2) == 0 { para.copy_from_slice(de); }
    }
    std::fs::write(path, novo).unwrap();
}

/// Confere a pasta caída; dois terços das vezes a própria recuperação cai, uma ou duas vezes: com parte das páginas gravadas, ou
/// já no fim, antes de cortar o WAL.
fn confere_caida(r: &mut Sorteio, dir: PathBuf, estado: &Estado, quando: &str) {
    let paginas = [16, 256][r.ate(2)];
    for _ in 0..r.ate(3) {
        // Uma queda em cada intervalo entre os arquivos que a recuperação grava em sequência.
        match r.ate(8) {
            0 => { recuperar_ate(&dir, "catalog_meta.json", paginas); }
            1 | 2 => assert!(!recuperar_ate(&dir, "indexes.json", paginas)),
            3 | 4 => cair_antes_de_cortar_o_wal(&dir, paginas),
            5 => {
                // WAL já cortado, sem o Checkpoint que vem depois.
                drop(Engine::open_with_buffer_pool(dir.clone(), paginas).unwrap_or_else(|e| panic!("{quando}: {e}")));
                std::fs::write(dir.join("caswal.log"), []).unwrap();
            }
            _ => {}
        }
        let antes = pasta("antes");
        copiar(&dir, &antes);
        recuperar_ate_a_queda(&dir, paginas);
        misturar(r, &antes, &dir);
        let _ = std::fs::remove_dir_all(antes);
    }
    let b = Banco::abrir(dir, paginas);
    confere_estado(&b, estado, quando);
    // O banco recuperado continua gravando, e a próxima queda não refaz nada.
    b.run(&mut b.engine.new_session(), "INSERT h VALUES (0); BEGIN TRAN; UPDATE t SET p = p + 'zz'; DELETE h; ROLLBACK; DELETE h WHERE a = 0");
    if let Some(nome) = estado.consultas.iter().find_map(|(sql, _)| sql.split_once("OBJECT_ID('")?.1.strip_suffix("')")) {
        b.run(&mut b.engine.new_session(), &format!("BEGIN TRAN; ALTER TABLE {nome} ADD z int NOT NULL DEFAULT 1; ALTER TABLE {nome} DROP COLUMN p; DROP TABLE {nome}; ROLLBACK"));
    }
    let caida = Banco::abrir(b.copia(), paginas);
    confere_estado(&caida, estado, &format!("{quando}, reaberto"));
}

fn carga(semente: u64, passos: usize) {
    let mut r = Sorteio(semente.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let b = Banco::novo("carga", [16, 64][r.ate(2)], "CREATE TABLE t(id int NOT NULL PRIMARY KEY, v int NOT NULL, p varchar(max) NOT NULL); \
        CREATE UNIQUE INDEX ux ON t(v); CREATE TABLE h(a int NOT NULL)");
    let mut sessoes: Vec<Sessao> = (0..3).map(|_| Sessao { sessao: b.engine.new_session(), ..Default::default() }).collect();
    let mut proximo = 1;
    let tamanho = |b: &Banco| std::fs::metadata(b.dir.join("casdata.db")).unwrap().len() as usize;
    // O que o arquivo de dados tinha no último fsync: as páginas depois disso podem não chegar ao disco.
    let mut gravado = tamanho(&b);
    for passo in 0..passos {
        let quem = r.ate(sessoes.len());
        let quando = format!("semente {semente}, passo {passo}");
        let antes = (r.ate(6) == 0).then(|| b.copia());
        let sem_este_passo = esperado(&sessoes);
        let s = &mut sessoes[quem];
        let texto = |r: &mut Sorteio| {
            let (n, c) = ([5, 300, 1200, 2500, 4500, 7500, 17000][r.ate(7)], (b'a' + r.ate(26) as u8) as char);
            (n, c, c.to_string().repeat(n))
        };
        let sorteada = |r: &mut Sorteio, s: &Sessao| s.atual.t.keys().nth(r.ate(s.atual.t.len().max(1))).copied();
        let mut encerrou = false;
        let mut erro = 0;
        let mut ddl = false;
        let sql = match r.ate(26) {
            16.. => {
                let nome = s.atual.d.keys().nth(r.ate(s.atual.d.len().max(1))).cloned();
                let livre = ["a", "b", "c"].map(|x| format!("d{quem}{x}")).into_iter().find(|n| !s.atual.d.contains_key(n));
                let mut linhas = |r: &mut Sorteio, tabela: &mut Tabela| {
                    let valores: String = tabela.colunas.iter().map(|c| format!(", {c}")).collect();
                    let novas: Vec<_> = (0..1 + r.ate(4)).map(|_| {
                        let (n, c, p) = texto(r);
                        tabela.linhas.insert(proximo, (n, c));
                        proximo += 1;
                        format!("({}, '{p}'{valores})", proximo - 1)
                    }).collect();
                    novas.join(",")
                };
                let opcao = r.ate(14);
                ddl = opcao < 10;
                match (opcao, nome, livre) {
                    (0 | 1, _, Some(livre)) | (_, None, Some(livre)) => {
                        ddl = true;
                        let mut tabela = Tabela::default();
                        let valores = linhas(&mut r, &mut tabela);
                        s.atual.d.insert(livre.clone(), tabela);
                        format!("CREATE TABLE {livre}(id int, p varchar(max)); INSERT {livre} VALUES {valores}")
                    }
                    (2 | 3, Some(nome), _) => {
                        let c = proximo;
                        proximo += 1;
                        s.atual.d.get_mut(&nome).unwrap().colunas.push(c);
                        format!("ALTER TABLE {nome} ADD c{c} int NOT NULL DEFAULT {c}")
                    }
                    (4, Some(nome), _) if !s.atual.d[&nome].colunas.is_empty() => {
                        let c = s.atual.d.get_mut(&nome).unwrap().colunas.remove(0);
                        format!("ALTER TABLE {nome} DROP COLUMN c{c}")
                    }
                    (4, Some(nome), _) if !s.atual.d[&nome].linhas.is_empty() => {
                        erro = 4901;
                        format!("ALTER TABLE {nome} ADD ruim int NOT NULL")
                    }
                    (5, Some(nome), _) => {
                        proximo += 1;
                        format!("ALTER TABLE {nome} ADD CONSTRAINT ck{proximo} CHECK (id > 0)")
                    }
                    (6, Some(nome), _) => {
                        proximo += 1;
                        format!("CREATE INDEX ix{proximo} ON {nome}(id)")
                    }
                    (7, Some(nome), _) => {
                        s.atual.d.remove(&nome);
                        format!("DROP TABLE {nome}")
                    }
                    (8, Some(nome), Some(livre)) => {
                        let tabela = s.atual.d.remove(&nome).unwrap();
                        s.atual.d.insert(livre.clone(), tabela);
                        format!("EXEC sp_rename '{nome}', '{livre}'")
                    }
                    (9, Some(nome), Some(livre)) => {
                        let tabela = s.atual.d[&nome].clone();
                        s.atual.d.insert(livre.clone(), tabela);
                        format!("SELECT * INTO {livre} FROM {nome}")
                    }
                    (10, Some(nome), _) => {
                        s.atual.d.get_mut(&nome).unwrap().linhas.clear();
                        format!("TRUNCATE TABLE {nome}")
                    }
                    (11, Some(nome), _) => {
                        s.atual.d.get_mut(&nome).unwrap().linhas.retain(|id, _| id % 2 == 1);
                        format!("DELETE {nome} WHERE id % 2 = 0")
                    }
                    (12, Some(nome), _) => {
                        let (n, c, p) = texto(&mut r);
                        s.atual.d.get_mut(&nome).unwrap().linhas.iter_mut().filter(|(id, _)| *id % 3 == 0).for_each(|(_, l)| *l = (n, c));
                        format!("UPDATE {nome} SET p = '{p}' WHERE id % 3 = 0")
                    }
                    (_, Some(nome), _) => {
                        ddl = false;
                        let valores = linhas(&mut r, s.atual.d.get_mut(&nome).unwrap());
                        format!("INSERT {nome} VALUES {valores}")
                    }
                    (_, None, None) => continue,
                }
            }
            0 | 1 if !s.aberta => {
                s.aberta = true;
                "BEGIN TRAN".into()
            }
            0 if s.aberta => {
                (s.aberta, encerrou) = (false, true);
                s.savepoints.clear();
                "COMMIT".into()
            }
            1 if s.aberta => {
                (s.aberta, encerrou) = (false, true);
                s.savepoints.clear();
                s.atual = s.confirmado.clone();
                "ROLLBACK".into()
            }
            2 if s.aberta => {
                s.savepoints.push(s.atual.clone());
                format!("SAVE TRAN s{}", s.savepoints.len() - 1)
            }
            3 if !s.savepoints.is_empty() => {
                let i = r.ate(s.savepoints.len());
                s.savepoints.truncate(i + 1);
                s.atual = s.savepoints[i].clone();
                format!("ROLLBACK TRAN s{i}")
            }
            // Linhas iguais às das outras sessões, e o comando que falha depois de gravar algumas.
            4 | 5 => {
                let (a, n) = (1 + r.ate(2), 1 + r.ate(300));
                let mut linhas = vec![format!("({a})"); n];
                if r.ate(3) == 0 {
                    erro = 515;
                    linhas.push("(NULL)".into());
                } else {
                    *s.atual.h.entry(a).or_default() += n;
                }
                format!("INSERT h VALUES {}", linhas.join(","))
            }
            6 => {
                let a = 10 + quem;
                let n = s.atual.h.insert(a, 0).unwrap_or(0);
                if n == 0 {
                    s.atual.h.insert(a, 40);
                    format!("INSERT h VALUES {}", vec![format!("({a})"); 40].join(","))
                } else {
                    format!("DELETE h WHERE a = {a}")
                }
            }
            7..=9 => {
                let mut linhas = Vec::new();
                let falha = r.ate(4) == 0;
                for _ in 0..1 + r.ate(3) {
                    let (n, c, p) = texto(&mut r);
                    linhas.push(format!("({proximo}, {proximo}, '{p}')"));
                    if !falha { s.atual.t.insert(proximo, (proximo, n, c)); }
                    proximo += 1;
                }
                if falha {
                    erro = 2627;
                    linhas.push(linhas[0].clone());
                }
                format!("INSERT t VALUES {}", linhas.join(","))
            }
            10 => match sorteada(&mut r, s) {
                Some(id) => {
                    s.atual.t.remove(&id);
                    format!("DELETE t WHERE id = {id}")
                }
                None => continue,
            },
            // O índice único recusa a segunda linha, depois de a primeira já ter mudado.
            11 if s.atual.t.len() > 1 => {
                erro = 2601;
                let ids: Vec<String> = s.atual.t.keys().take(3).map(|id| id.to_string()).collect();
                format!("UPDATE t SET v = {}, p = '{}' WHERE id IN ({})", 1_000_000 + quem, texto(&mut r).2, ids.join(","))
            }
            _ => match sorteada(&mut r, s) {
                Some(id) => {
                    let (n, c, p) = texto(&mut r);
                    let v = proximo;
                    proximo += 1;
                    s.atual.t.insert(id, (v, n, c));
                    format!("UPDATE t SET v = {v}, p = '{p}' WHERE id = {id}")
                }
                None => continue,
            },
        };
        assert_eq!(b.erro(&mut s.sessao, &sql), erro, "{quando}: {sql:.120}");
        // DDL grava várias vezes no meio do comando, e o fim da transação que o confirma ou desfaz também.
        let misto = ddl || (encerrou && s.ddl);
        s.ddl = s.aberta && (s.ddl || ddl);
        // Fora de transação o comando também a encerra: com Commit ou, no erro, com Abort.
        let encerrou = encerrou || !s.aberta;
        if !s.aberta { s.confirmado = s.atual.clone(); }
        let inicio = gravado;
        if ddl || encerrou || sql.starts_with("ROLLBACK") { gravado = tamanho(&b); }
        let Some(antes) = antes else { continue };
        let depois = b.copia();
        // Páginas novas que não chegaram ao disco: zeradas, pela metade ou ausentes.
        let perder = |r: &mut Sorteio, dir: &Path| if r.ate(2) == 0 { perder_paginas(dir, inicio, |_| r.ate(8)) };
        if sql.starts_with("ROLLBACK") && misto || sql.starts_with("ROLLBACK TRAN") {
            let meio = pasta("meio");
            copiar(&depois, &meio);
            cortar_wal(&meio, 1);
            confere_caida(&mut r, meio, &sem_este_passo, &format!("{quando}, meio de {sql:.60}"));
        } else if encerrou && !misto {
            // Parou no meio da gravação: sem o fim da transação no WAL (Checkpoint e Commit, ou Abort) e com parte das páginas.
            let meio = pasta("meio");
            copiar(&depois, &meio);
            cortar_wal(&meio, if sql == "ROLLBACK" || erro != 0 { 1 } else { 2 });
            if r.ate(6) == 0 {
                let rasgada = pasta("rasgada");
                copiar(&meio, &rasgada);
                confere_rasgada(&mut r, &antes, rasgada, &sem_este_passo, &format!("{quando}, meio de {sql:.60}"));
            }
            misturar(&mut r, &antes, &meio);
            perder(&mut r, &meio);
            confere_caida(&mut r, meio, &sem_este_passo, &format!("{quando}, meio de {sql:.60}"));
        } else if !misto && !sql.contains("TRAN") {
            // Nenhum registro diz o fim do comando: as páginas de antes e de depois também podem conviver.
            misturar(&mut r, &antes, &depois);
            perder(&mut r, &depois);
        }
        confere_caida(&mut r, depois, &esperado(&sessoes), &format!("{quando}, depois de {sql:.60}"));
        let _ = std::fs::remove_dir_all(antes);
    }
    for s in &mut sessoes {
        if s.aberta { b.run(&mut s.sessao, "ROLLBACK"); }
    }
    confere_estado(&b, &esperado(&sessoes), &format!("semente {semente}, vivo"));
}

/// `CASSQL_SEMENTES=inicio..fim` roda outras sementes, com o dobro de passos.
#[test]
fn carga_com_quedas_sorteadas() {
    let (faixa, passos) = std::env::var("CASSQL_SEMENTES").map_or_else(|_| ("1..4".into(), 60), |faixa| (faixa, 120));
    let (inicio, fim) = faixa.split_once("..").unwrap();
    for semente in inicio.parse().unwrap()..fim.parse().unwrap() {
        carga(semente, passos);
    }
}

/// Prende o caswal.log: enquanto o arquivo devolvido viver, nenhuma gravação nele passa.
#[cfg(windows)]
fn prender_log(b: &Banco) -> std::fs::File {
    let arquivo = std::fs::OpenOptions::new().write(true).open(b.dir.join("caswal.log")).unwrap();
    arquivo.try_lock().unwrap();
    arquivo
}

/// Para o servidor sem queda e devolve o que ficou em casdata.db.
#[cfg(windows)]
fn parar(b: &mut Banco) -> Vec<u8> {
    drop(std::mem::replace(&mut b.engine, Engine::open(pasta("vazia")).unwrap()));
    std::fs::read(b.dir.join("casdata.db")).unwrap()
}

/// COR-29: sem o registro no log, a página com linha não confirmada não vai ao disco, nem na expulsão, nem na parada.
#[test]
#[cfg(windows)]
fn log_sem_gravacao_nao_deixa_pagina_ir_ao_disco() {
    const SOMA: &str = "SELECT COUNT(*), SUM(v) FROM t";
    let linhas: Vec<_> = (1..=45).map(|id| format!("({id}, 1, '{}')", "a".repeat(2500))).collect();
    let grandes: Vec<_> = (1..=40).map(|id| format!("({id}, '{}')", "g".repeat(5000))).collect();
    let mut b = Banco::novo("log_preso", 16, &format!("CREATE TABLE t(id int NOT NULL, v int, p varchar(8000)); \
        INSERT t VALUES {}; CREATE TABLE g(id int, p varchar(8000)); INSERT g VALUES {}; CREATE TABLE y(id int); INSERT y VALUES (7); CHECKPOINT",
        linhas.join(","), grandes.join(",")));
    let antes = std::fs::read(b.dir.join("casdata.db")).unwrap();
    let igual = |agora: &[u8]| agora[..antes.len()] == antes[..];

    let mut a = b.engine.new_session();
    b.run(&mut a, "BEGIN TRAN");
    let preso = prender_log(&b);
    // O registro cabe no buffer do log. A leitura de `g`, maior que o cache, expulsa a página mudada: é a primeira a precisar dele.
    b.erro(&mut a, "UPDATE t SET v = 99 WHERE id = 1");
    b.ver("SELECT SUM(LEN(p)) FROM g");
    assert!(igual(&std::fs::read(b.dir.join("casdata.db")).unwrap()), "página sem registro no log foi ao disco");
    drop(preso);

    // Mesmo com o log de volta, nada mais é gravado até reabrir; a leitura continua, sem o que não foi confirmado.
    for sql in ["INSERT y VALUES (8)", "CREATE TABLE z(id int)", "CHECKPOINT", "BEGIN TRAN"] {
        let r = b.ver(sql);
        assert!(r.starts_with("erro") && r.contains("suspensa"), "{sql}: {r}");
    }
    assert_ne!(b.erro(&mut a, "COMMIT"), 0);
    assert_eq!(b.ver(SOMA), "45,45");
    assert_eq!(b.ver("SELECT id FROM y"), "7");
    assert_eq!(b.ver("SELECT SUM(LEN(p)) FROM g"), "200000");

    let caida = b.copia();
    b.engine.close_session(&mut a);
    assert!(igual(&parar(&mut b)), "a parada gravou página sem registro no log");
    for dir in [caida, b.copia()] {
        let aberto = Banco::abrir(dir, 8);
        assert_eq!((aberto.ver(SOMA), aberto.ver("SELECT id FROM y")), ("45,45".into(), "7".into()));
        assert!(aberto.ver("DBCC CHECKDB").ends_with(",OK"));
        aberto.run(&mut aberto.engine.new_session(), "INSERT y VALUES (8)");
        aberto.confere_queda("SELECT id FROM y ORDER BY id", "7;8");
    }
}

/// COR-29: COMMIT que não chegou ao log dá erro, e reabrir confirma que ele não valeu, na transação e no comando avulso.
#[test]
#[cfg(windows)]
fn commit_com_log_preso_da_erro_e_nao_vale() {
    for sql in ["COMMIT", "INSERT t VALUES (3, 30)"] {
        let mut b = Banco::novo("commit_preso", 64, "CREATE TABLE t(id int NOT NULL PRIMARY KEY, v int); INSERT t VALUES (1, 10), (2, 20)");
        let mut a = b.engine.new_session();
        if sql == "COMMIT" { b.run(&mut a, "BEGIN TRAN; UPDATE t SET v = 11 WHERE id = 1"); }
        let preso = prender_log(&b);
        assert_ne!(b.erro(&mut a, sql), 0, "{sql}");
        drop(preso);
        assert_ne!(b.erro(&mut a, sql), 0, "{sql}, de novo");
        assert_eq!(b.ver("SELECT id, v FROM t ORDER BY id"), "1,10;2,20", "{sql}");
        let caida = b.copia();
        b.engine.close_session(&mut a);
        parar(&mut b);
        for dir in [caida, b.copia()] {
            let aberto = Banco::abrir(dir, 64);
            assert_eq!(aberto.ver("SELECT id, v FROM t ORDER BY id"), "1,10;2,20", "{sql}");
            assert!(aberto.ver("DBCC CHECKDB").ends_with(",OK"), "{sql}");
        }
    }
}

/// COR-29: o log falha no meio do ROLLBACK. Ninguém lê o que ficou pela metade, e reabrir termina de desfazer.
#[test]
#[cfg(windows)]
fn rollback_interrompido_pelo_log_nao_mostra_linha_pela_metade() {
    let linhas: Vec<_> = (1..=60).map(|id| format!("({id}, 1, '{}')", "a".repeat(2500))).collect();
    let mut b = Banco::novo("rollback_preso", 256, &format!("CREATE TABLE t(id int NOT NULL, v int, p varchar(8000)); INSERT t VALUES {}", linhas.join(",")));
    let mut a = b.engine.new_session();
    b.run(&mut a, "BEGIN TRAN; UPDATE t SET v = 99");
    let preso = prender_log(&b);
    assert_ne!(b.erro(&mut a, "ROLLBACK"), 0);
    drop(preso);
    let r = b.ver("SELECT SUM(v) FROM t");
    assert!(r.contains("ROLLBACK interrompido"), "{r}");
    let caida = b.copia();
    parar(&mut b);
    for dir in [caida, b.copia()] {
        let aberto = Banco::abrir(dir, 256);
        assert_eq!(aberto.ver("SELECT COUNT(*), SUM(v) FROM t"), "60,60");
        assert!(aberto.ver("DBCC CHECKDB").ends_with(",OK"));
    }
}

/// Outro programa lê o arquivo sem deixar trocá-lo, como um antivírus ou um backup.
#[cfg(windows)]
fn prender(b: &Banco, arquivo: &str) -> std::fs::File {
    use std::os::windows::fs::OpenOptionsExt;
    std::fs::OpenOptions::new().read(true).share_mode(1).open(b.dir.join(arquivo)).unwrap()
}

#[test]
#[cfg(windows)]
fn create_table_recusado_nao_existe_ao_reabrir() {
    for em_transacao in [false, true] {
        for arquivo in ["catalog.json", "catalog_meta.json", "caswal.log"] {
            let b = Banco::novo("create_recusado", 256, "CREATE TABLE t(id int PRIMARY KEY); INSERT t VALUES (1); CHECKPOINT");
            let mut s = b.engine.new_session();
            if em_transacao { b.run(&mut s, "BEGIN TRAN"); }
            let preso = if arquivo == "caswal.log" { prender_log(&b) } else { prender(&b, arquivo) };
            let sql = if arquivo == "caswal.log" && !em_transacao {
                "SET IMPLICIT_TRANSACTIONS ON; CREATE TABLE recusada(id int PRIMARY KEY)"
            } else { "CREATE TABLE recusada(id int PRIMARY KEY)" };
            assert_ne!(b.erro(&mut s, sql), 0, "{arquivo}, transação {em_transacao}");
            drop(preso);
            let copia = b.copia();
            let caido = Banco::abrir(copia, 256);
            assert_eq!(caido.ver("SELECT name FROM sys.tables ORDER BY name"), "t", "{arquivo}, transação {em_transacao}");
            assert!(caido.ver("DBCC CHECKDB").ends_with(",OK"), "{arquivo}, transação {em_transacao}");
            caido.confere_queda("SELECT name FROM sys.tables ORDER BY name", "t");
        }
    }
}

#[test]
fn create_index_interrompido_nao_volta() {
    let b = Banco::novo("create_index_queda", 256, "CREATE TABLE t(id int PRIMARY KEY, v int); INSERT t VALUES(1,7),(2,9)");
    let mut s = b.engine.new_session();
    b.run(&mut s, "BEGIN TRAN; CREATE INDEX iv ON t(v)");
    let indices = "SELECT COUNT(*) FROM sys.indexes WHERE name='iv'";
    assert_eq!(b.ver(indices), "1");
    b.confere_queda(indices, "0");
    b.run(&mut s, "ROLLBACK");
    b.confere_queda(indices, "0");
    assert!(Banco::abrir(b.copia(), 256).ver("DBCC CHECKDB").ends_with(",OK"));
}

#[test]
#[cfg(windows)]
fn drop_database_interrompido_some_ou_fica_inteiro() {
    use std::os::windows::fs::OpenOptionsExt;

    let b = Banco::novo("drop_database_queda", 256, "CREATE DATABASE d; CREATE TABLE d.dbo.a(id int PRIMARY KEY); \
        CREATE TABLE d.dbo.b(id int PRIMARY KEY); INSERT d.dbo.a VALUES(1); INSERT d.dbo.b VALUES(2); CHECKPOINT");
    let check = "SELECT COUNT(*) FROM sys.databases WHERE name='d'";
    let keys = b.engine.catalog.lock().unwrap().tables_in_db("d").map(|t| t.storage_key.clone()).collect::<Vec<_>>();
    let mut s = b.engine.new_session();
    let preso = prender(&b, "catalog_meta.json");
    assert_ne!(b.erro(&mut s, "DROP DATABASE d"), 0);
    drop(preso);
    let antes = Banco::abrir(b.copia(), 256);
    assert_eq!(antes.ver(check), "1");
    assert_eq!(antes.ver("SELECT id FROM d.dbo.a UNION ALL SELECT id FROM d.dbo.b ORDER BY id"), "1;2");
    assert!(antes.ver("DBCC CHECKDB").ends_with(",OK"));

    let preso = prender(&b, "catalog.json");
    b.run(&mut s, "DROP DATABASE d");
    assert_eq!(b.ver(check), "0");
    drop(preso);
    for arquivo in ["catalog.json", "indexes.json", "catalog_meta.json"] {
        let queda = b.copia();
        let caminho = queda.join(arquivo);
        let preso = std::fs::OpenOptions::new().read(true)
            .share_mode(1).open(caminho).unwrap();
        let parcial = Engine::open(queda.clone());
        drop(preso);
        drop(parcial);
        let reaberto = Banco::abrir(queda, 256);
        assert_eq!(reaberto.ver(check), "0", "{arquivo}");
        assert!(reaberto.ver("DBCC CHECKDB").ends_with(",OK"), "{arquivo}");
    }
    let depois = Banco::abrir(b.copia(), 256);
    assert_eq!(depois.ver(check), "0");
    depois.confere_queda(check, "0");
    assert!(keys.iter().all(|key| !depois.engine.catalog.lock().unwrap().storage_ref().has_table(key)));
    assert!(depois.ver("DBCC CHECKDB").ends_with(",OK"));
}

#[test]
fn ddl_de_modulo_desfeito_sobrevive_a_queda() {
    let b = Banco::novo("modulo_queda", 256, "CREATE TABLE t(id int); INSERT t VALUES (7)");
    let mut s = b.engine.new_session();
    for (criar, apagar, conferir, esperado) in [
        ("CREATE VIEW v AS SELECT id FROM t", "DROP VIEW v", "SELECT id FROM v", "7"),
        ("CREATE PROCEDURE p AS SELECT id FROM t", "DROP PROCEDURE p", "EXEC p", "7"),
        ("CREATE FUNCTION f() RETURNS int AS BEGIN RETURN 7 END", "DROP FUNCTION f", "SELECT dbo.f()", "7"),
        ("CREATE TRIGGER tr ON t AFTER INSERT AS SELECT 7", "DROP TRIGGER tr", "SELECT COUNT(*) FROM sys.triggers WHERE name='tr'", "1"),
        ("CREATE SEQUENCE sq START WITH 7", "DROP SEQUENCE sq", "SELECT COUNT(*) FROM sys.sequences WHERE name='sq'", "1"),
        ("CREATE SYNONYM sn FOR t", "DROP SYNONYM sn", "SELECT id FROM sn", "7"),
        ("CREATE TYPE tt FROM int", "DROP TYPE tt", "SELECT COUNT(*) FROM sys.types WHERE name='tt'", "1"),
        ("CREATE SCHEMA s", "DROP SCHEMA s", "SELECT COUNT(*) FROM sys.schemas WHERE name='s'", "1"),
        ("CREATE INDEX iv ON t(id)", "DROP INDEX iv ON t", "SELECT COUNT(*) FROM sys.indexes WHERE name='iv'", "1"),
    ] {
        b.run(&mut s, criar);
        b.run(&mut s, "BEGIN TRAN; SAVE TRAN antes");
        b.run(&mut s, apagar);
        b.confere_queda(conferir, esperado);
        b.run(&mut s, "ROLLBACK TRAN antes");
        b.confere_queda(conferir, esperado);
        b.run(&mut s, "COMMIT");
        assert_eq!(b.ver(conferir), esperado);
    }
    assert!(Banco::abrir(b.copia(), 256).ver("DBCC CHECKDB").ends_with(",OK"));
}

#[test]
fn drop_table_em_gatilho_que_falha_nao_perde_a_tabela() {
    let b = Banco::novo("drop_gatilho", 256, "CREATE TABLE t(id int PRIMARY KEY); INSERT t VALUES(1),(2); CREATE TABLE g(id int)");
    let mut s = b.engine.new_session();
    b.run(&mut s, "CREATE TRIGGER tr ON g AFTER INSERT AS BEGIN DROP TABLE t; THROW 50001, 'falha', 1; END");
    for inicio in ["", "BEGIN TRAN"] {
        b.run(&mut s, inicio);
        assert_eq!(b.erro(&mut s, "INSERT g VALUES(9)"), 50001);
        b.confere_queda("SELECT id FROM t ORDER BY id", "1;2");
        if s.current_txn.is_some() { b.run(&mut s, "COMMIT"); }
    }
    let caido = Banco::abrir(b.copia(), 256);
    assert_eq!(caido.ver("SELECT COUNT(*) FROM g"), "0");
    assert!(caido.ver("DBCC CHECKDB").ends_with(",OK"));
}

#[test]
fn identity_desfeito_nao_volta_depois_da_queda() {
    let b = Banco::novo("identity_queda", 256, "CREATE TABLE t(id int IDENTITY PRIMARY KEY); CREATE SEQUENCE sq START WITH 1");
    let mut s = b.engine.new_session();
    b.run(&mut s, "BEGIN TRAN; INSERT t DEFAULT VALUES");
    assert_eq!(b.ver("SELECT IDENT_CURRENT('t')"), "1");
    b.run(&mut s, "ROLLBACK");
    assert_eq!(b.ver("SELECT NEXT VALUE FOR sq"), "1");
    let caido = Banco::abrir(b.copia(), 256);
    assert_eq!(caido.ver("SELECT COUNT(*) FROM t"), "0");
    let mut depois = caido.engine.new_session();
    caido.run(&mut depois, "INSERT t DEFAULT VALUES");
    assert_eq!(caido.ver("SELECT id FROM t"), "1001");
    assert_eq!(caido.ver("SELECT NEXT VALUE FOR sq"), "2");
}

#[test]
fn identity_exato_depois_da_parada() {
    let dir = pasta("identity_parada");
    {
        let b = Engine::open(dir.clone()).unwrap();
        let mut s = b.new_session();
        b.execute_in_session_strict(&mut s, "CREATE TABLE t(id int IDENTITY PRIMARY KEY); INSERT t DEFAULT VALUES").unwrap();
    }
    let b = Banco::abrir(dir, 256);
    b.run(&mut b.engine.new_session(), "INSERT t DEFAULT VALUES");
    assert_eq!(b.ver("SELECT id FROM t ORDER BY id"), "1;2");
}

#[test]
fn salto_de_identity_segue_o_tipo() {
    for (tipo, passo, proximo) in [
        ("tinyint", "1", "11"), ("smallint", "1", "101"), ("int", "1", "1001"), ("bigint", "1", "10001"),
        ("decimal(3,0)", "1", "11"), ("numeric(5,0)", "1", "101"), ("decimal(10,0)", "1", "1001"),
        ("decimal(18,0)", "1", "10001"), ("int", "-1", "-999"),
    ] {
        let b = Banco::novo("identity_tipo", 256, &format!("CREATE TABLE t(id {tipo} IDENTITY(1,{passo}) PRIMARY KEY); INSERT t DEFAULT VALUES"));
        let caido = Banco::abrir(b.copia(), 256);
        caido.run(&mut caido.engine.new_session(), "INSERT t DEFAULT VALUES");
        assert_eq!(caido.ver("SELECT IDENT_CURRENT('t')"), proximo, "{tipo}, passo {passo}");
    }
    let b = Banco::novo("identity_limite", 256, "CREATE TABLE t(id tinyint IDENTITY(254,1) PRIMARY KEY); INSERT t DEFAULT VALUES");
    let caido = Banco::abrir(b.copia(), 256);
    assert_eq!(caido.erro(&mut caido.engine.new_session(), "INSERT t DEFAULT VALUES"), 8115);
    b.run(&mut b.engine.new_session(), "TRUNCATE TABLE t; INSERT t DEFAULT VALUES");
    assert_eq!(b.ver("SELECT id FROM t"), "254");

    let mut dir = pasta("tinyint_20_quedas");
    for i in 0..20 {
        let b = Banco::abrir(dir, 256);
        let mut s = b.engine.new_session();
        if i == 0 { b.run(&mut s, "CREATE TABLE t(id tinyint IDENTITY PRIMARY KEY)"); }
        b.run(&mut s, "INSERT t DEFAULT VALUES");
        assert_eq!(b.ver("SELECT MAX(id) FROM t"), (i * 10 + 1).to_string());
        dir = b.copia();
    }
    assert_eq!(Banco::abrir(dir, 256).ver("SELECT COUNT(*) FROM t"), "20");
}

#[test]
fn identity_reseed_explicito_alter_e_backup_preservam_o_contador() {
    let b = Banco::novo("identity_alter", 256, "CREATE TABLE t(v int); INSERT t VALUES(7),(8); ALTER TABLE t ADD id int IDENTITY(1,1)");
    let caido = Banco::abrir(b.copia(), 256);
    caido.run(&mut caido.engine.new_session(), "INSERT t(v) VALUES(9)");
    assert_eq!(caido.ver("SELECT id FROM t ORDER BY id"), "1;2;1002");

    let mut s = b.engine.new_session();
    b.run(&mut s, "DBCC CHECKIDENT('t', RESEED, 10); SET IDENTITY_INSERT t ON; INSERT t(v,id) VALUES(9,20); SET IDENTITY_INSERT t OFF");
    b.run(&mut s, "EXEC sp_rename 't.id', 'codigo', 'COLUMN'");
    let caido = Banco::abrir(b.copia(), 256);
    caido.run(&mut caido.engine.new_session(), "INSERT t(v) VALUES(10)");
    // O 20 cabe na reserva do RESEED (10 a 1009): a queda pula o resto dela.
    assert_eq!(caido.ver("SELECT MAX(codigo) FROM t"), "1010");

    let backup = b.dir.join("identity.bak").to_string_lossy().replace('\'', "''");
    b.run(&mut s, &format!("BACKUP DATABASE master TO DISK='{backup}' WITH INIT"));
    let caido = Banco::abrir(b.copia(), 256);
    caido.run(&mut caido.engine.new_session(), "INSERT t(v) VALUES(10)");
    assert_eq!(caido.ver("SELECT MAX(codigo) FROM t"), "21");
}

#[test]
fn identity_nao_repete_com_oito_sessoes_e_quedas() {
    let mut dir = pasta("identity_concorrente");
    for i in 0..3 {
        let b = Banco::abrir(dir, 256);
        if i == 0 { b.run(&mut b.engine.new_session(), "CREATE TABLE t(id bigint IDENTITY PRIMARY KEY)"); }
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    let mut sessao = b.engine.new_session();
                    b.run(&mut sessao, "INSERT t DEFAULT VALUES");
                    b.engine.close_session(&mut sessao);
                });
            }
        });
        assert_eq!(b.ver("SELECT COUNT(*), COUNT(DISTINCT id) FROM t"), format!("{0},{0}", 8 * (i + 1)));
        dir = b.copia();
    }
    assert!(Banco::abrir(dir, 256).ver("DBCC CHECKDB").ends_with(",OK"));
}

#[cfg(windows)]
#[test]
fn reserva_de_identity_recusada_nao_entrega_numero() {
    let b = Banco::novo("identity_arquivo", 256, "CREATE TABLE t(id int IDENTITY PRIMARY KEY)");
    let preso = prender(&b, "catalog_meta.json");
    assert_ne!(b.erro(&mut b.engine.new_session(), "INSERT t DEFAULT VALUES"), 0);
    drop(preso);
    b.run(&mut b.engine.new_session(), "INSERT t DEFAULT VALUES");
    assert_eq!(b.ver("SELECT id FROM t"), "1");
}

/// COR-59: com o arquivo preso o tempo todo, o comando dá erro e não vale: nem agora, nem depois de solto, nem depois de uma queda.
#[test]
#[cfg(windows)]
fn ddl_com_arquivo_preso_nao_fica_so_na_memoria() {
    const LINHAS: &str = "SELECT id, v FROM t ORDER BY id";
    for arquivo in ["catalog.json", "catalog_meta.json", "indexes.json"] {
        let b = Banco::novo("arquivo_preso", 256, "CREATE TABLE t(id int NOT NULL PRIMARY KEY, v int); INSERT t VALUES (1, 10), (2, 20); CHECKPOINT");
        let mut a = b.engine.new_session();
        // Outra transação já fez a tabela crescer: as páginas novas dela têm de chegar ao arquivo no COMMIT.
        b.run(&mut a, "CREATE TABLE g(id int NOT NULL, p varchar(8000)); BEGIN TRAN; INSERT g VALUES (1, REPLICATE('a', 7000)), (2, REPLICATE('b', 7000)), (3, REPLICATE('c', 7000))");
        let preso = prender(&b, arquivo);
        let mut s = b.engine.new_session();
        if arquivo != "indexes.json" {
            assert_ne!(b.erro(&mut s, "CREATE TABLE nova(id int NOT NULL PRIMARY KEY)"), 0, "{arquivo}");
        }
        if arquivo != "catalog.json" {
            for sql in ["CREATE INDEX iv ON t(v)", "CREATE UNIQUE INDEX uv ON t(v)"] {
                assert_ne!(b.erro(&mut s, sql), 0, "{arquivo}: {sql}");
            }
        }
        if arquivo == "catalog_meta.json" {
            assert_ne!(b.erro(&mut s, "DROP TABLE t"), 0);
        }
        let confere = |b: &Banco, quando: &str| {
            assert_eq!(b.ver("SELECT name FROM sys.tables ORDER BY name"), "g;t", "{arquivo}: {quando}");
            assert_eq!(b.ver("SELECT COUNT(*) FROM sys.indexes WHERE name IN ('iv', 'uv')"), "0", "{arquivo}: {quando}");
            assert_eq!(b.ver("SELECT id FROM t WHERE v = 10"), "1", "{arquivo}: {quando}");
        };
        confere(&b, "preso");
        drop(preso);
        confere(&b, "solto");
        b.run(&mut a, "COMMIT");
        // A chave primária segue valendo, e o índice recusado não barra a repetição.
        assert_eq!(b.erro(&mut s, "INSERT t VALUES (1, 99)"), 2627, "{arquivo}");
        b.run(&mut s, "INSERT t VALUES (3, 20)");
        let caida = Banco::abrir(b.copia(), 256);
        confere(&caida, "queda");
        assert_eq!(caida.ver(LINHAS), "1,10;2,20;3,20", "{arquivo}");
        assert_eq!(caida.ver("SELECT id, LEN(p) FROM g ORDER BY id"), "1,7000;2,7000;3,7000", "{arquivo}");
        assert!(caida.ver("DBCC CHECKDB").ends_with(",OK"), "{arquivo}: {}", caida.ver("DBCC CHECKDB"));
        // O mesmo nome volta a poder ser usado, com a chave valendo.
        b.run(&mut s, "CREATE TABLE nova(id int NOT NULL PRIMARY KEY); INSERT nova VALUES (1); CREATE INDEX iv ON t(v)");
        assert_eq!(b.erro(&mut s, "INSERT nova VALUES (1)"), 2627, "{arquivo}");
        assert_eq!(b.ver("SELECT COUNT(*) FROM t WHERE v = 20"), "2", "{arquivo}");
        b.confere_queda("SELECT id FROM nova", "1");
    }
}

/// COR-59: DROP TABLE recusado dentro de transação já tem registro no log. A tabela e o que vier depois seguem valendo.
#[test]
#[cfg(windows)]
fn drop_recusado_em_transacao_nao_apaga_a_tabela() {
    const LINHAS: &str = "SELECT id, v FROM t ORDER BY id";
    for (fim, esperado) in [("COMMIT", "1,10;2,21;3,30"), ("ROLLBACK", "1,10;2,20"), ("", "1,10;2,20")] {
        let b = Banco::novo("drop_recusado", 256, "CREATE TABLE t(id int NOT NULL PRIMARY KEY, v int); INSERT t VALUES (1, 10), (2, 20)");
        let mut a = b.engine.new_session();
        b.run(&mut a, "BEGIN TRAN");
        let preso = prender(&b, "catalog_meta.json");
        assert_ne!(b.erro(&mut a, "DROP TABLE t"), 0, "{fim}");
        drop(preso);
        b.run(&mut a, &format!("INSERT t VALUES (3, 30); UPDATE t SET v = 21 WHERE id = 2; {fim}"));
        if !fim.is_empty() {
            assert_eq!(b.ver(LINHAS), esperado, "{fim}");
        }
        b.engine.wal.lock().unwrap().flush().unwrap();
        b.confere_queda(LINHAS, esperado);
        let caida = Banco::abrir(b.copia(), 256);
        assert!(caida.ver("DBCC CHECKDB").ends_with(",OK"), "{fim}: {}", caida.ver("DBCC CHECKDB"));
        assert_eq!(caida.erro(&mut caida.engine.new_session(), "INSERT t VALUES (1, 99)"), 2627, "{fim}");
    }
}

/// COR-59: o que outro DDL recusado deixa na memória chega ao disco no COMMIT seguinte, e as linhas confirmadas não somem.
#[test]
#[cfg(windows)]
fn catalogo_pendente_e_gravado_no_commit_seguinte() {
    let b = Banco::novo("pendente", 256, "CREATE TABLE t(id int NOT NULL PRIMARY KEY); INSERT t VALUES (1)");
    let mut s = b.engine.new_session();
    let preso = prender(&b, "catalog_meta.json");
    assert_ne!(b.erro(&mut s, "CREATE PROCEDURE p AS SELECT 5"), 0);
    drop(preso);
    b.run(&mut s, "INSERT t VALUES (2)");
    let agora = b.ver("SELECT COUNT(*) FROM sys.procedures");
    let caida = Banco::abrir(b.copia(), 256);
    assert_eq!(caida.ver("SELECT COUNT(*) FROM sys.procedures"), agora, "a memória e o disco discordam");
    assert_eq!(caida.ver("SELECT id FROM t ORDER BY id"), "1;2");
}

/// Sem queda e reaberta depois de parada limpa: o resultado é o mesmo, e o CHECKDB fica limpo.
#[cfg(windows)]
#[track_caller]
fn confere_queda_e_parada(b: &mut Banco, sql: &str, esperado: &str) {
    for dir in [b.copia(), { parar(b); b.copia() }] {
        let aberto = Banco::abrir(dir, b.paginas);
        assert_eq!(aberto.ver(sql), esperado);
        assert!(aberto.ver("DBCC CHECKDB").ends_with(",OK"), "{}", aberto.ver("DBCC CHECKDB"));
    }
}

/// COR-67: o ROLLBACK que não conseguiu gravar não é desfeito de novo por cima do que outra sessão confirmou.
#[test]
#[cfg(windows)]
fn rollback_sem_gravacao_nao_apaga_commit_posterior() {
    let mut b = Banco::novo("abort_pendente", 256, "CREATE TABLE t(id int NOT NULL PRIMARY KEY, v int); INSERT t VALUES (1, 10); CHECKPOINT");
    let preso = prender(&b, "catalog.json");
    assert_ne!(b.erro(&mut b.engine.new_session(), "CREATE TABLE nova(id int)"), 0);
    assert_ne!(b.erro(&mut b.engine.new_session(), "UPDATE t SET v = 20 WHERE id = 1"), 0);
    drop(preso);
    b.run(&mut b.engine.new_session(), "UPDATE t SET v = 30 WHERE id = 1");
    confere_queda_e_parada(&mut b, "SELECT v FROM t", "30");
}

/// COR-67: ROLLBACK de DDL com o catálogo preso não perde linhas, nem antes nem depois de uma queda.
#[test]
#[cfg(windows)]
fn rollback_de_ddl_com_catalogo_preso_nao_perde_linhas() {
    const ESTADO: &str = "SELECT id, v FROM t ORDER BY id";
    for arquivo in ["catalog_meta.json", "catalog.json"] {
        for ddl in ["DROP TABLE t", "CREATE TABLE n(id int)", "ALTER TABLE t ALTER COLUMN v bigint", "CREATE INDEX iv ON t(v)"] {
            let mut b = Banco::novo("ddl_volta", 256, "CREATE TABLE t(id int NOT NULL PRIMARY KEY, v int); INSERT t VALUES (1, 10), (2, 20); CHECKPOINT");
            let mut a = b.engine.new_session();
            b.run(&mut a, &format!("BEGIN TRAN; {ddl}"));
            let preso = prender(&b, arquivo);
            let _ = b.erro(&mut a, "ROLLBACK");
            drop(preso);
            assert_eq!(b.ver(ESTADO), "1,10;2,20", "{arquivo}: {ddl}");
            assert_eq!(b.ver("SELECT name FROM sys.tables"), "t", "{arquivo}: {ddl}");
            let caida = Banco::abrir(b.copia(), 256);
            assert_eq!(caida.ver(ESTADO), "1,10;2,20", "queda, {arquivo}: {ddl}");
            assert_eq!(caida.ver("SELECT name FROM sys.tables"), "t", "queda, {arquivo}: {ddl}");
            b.run(&mut b.engine.new_session(), "INSERT t VALUES (3, 30)");
            b.engine.close_session(&mut a);
            // CREATE INDEX não vai ao log: some do disco na primeira gravação depois que o arquivo é solto.
            let caida = Banco::abrir(b.copia(), 256);
            assert_eq!(caida.ver("SELECT COUNT(*) FROM sys.indexes WHERE name = 'iv'"), "0", "{arquivo}: {ddl}");
            confere_queda_e_parada(&mut b, ESTADO, "1,10;2,20;3,30");
        }
    }
}

#[test]
#[cfg(windows)]
fn rollback_de_create_queue_com_catalogo_preso_segue() {
    const FILA: &str = "SELECT COUNT(*) FROM sys.service_queues WHERE name = 'q'";
    let mut b = Banco::novo("fila_volta", 256, "CREATE TABLE t(id int NOT NULL PRIMARY KEY); INSERT t VALUES (1); CHECKPOINT");
    let mut a = b.engine.new_session();
    b.run(&mut a, "BEGIN TRAN; CREATE QUEUE q");
    assert_eq!(Banco::abrir(b.copia(), 256).ver(FILA), "0", "queda antes do ROLLBACK");
    let preso = prender(&b, "catalog.json");
    b.run(&mut a, "ROLLBACK");
    drop(preso);
    assert_eq!(b.ver(FILA), "0");
    b.run(&mut a, "INSERT t VALUES (2)");
    b.engine.close_session(&mut a);
    confere_queda_e_parada(&mut b, FILA, "0");
    confere_queda_e_parada(&mut b, "SELECT id FROM t ORDER BY id", "1;2");
}

/// COR-67: ROLLBACK que parou no meio não é confirmado na segunda tentativa nem no fim da sessão.
#[test]
#[cfg(windows)]
fn rollback_pela_metade_nao_e_confirmado_depois() {
    let mut b = Banco::novo("metade", 256, "CREATE TABLE t(id int NOT NULL PRIMARY KEY, v int); INSERT t VALUES (1, 10); CREATE USER u WITHOUT LOGIN");
    let mut a = b.engine.new_session();
    b.run(&mut a, "BEGIN TRAN; UPDATE t SET v = 99; GRANT SELECT ON t TO u");
    let preso = prender(&b, "security.json");
    assert_ne!(b.erro(&mut a, "ROLLBACK"), 0);
    drop(preso);
    let _ = b.erro(&mut a, "ROLLBACK");
    b.engine.close_session(&mut a);
    confere_queda_e_parada(&mut b, "SELECT v FROM t", "10");
}

/// COR-67: a falha do log na expulsão de página durante o ROLLBACK bloqueia a leitura até reabrir.
#[test]
#[cfg(windows)]
fn rollback_maior_que_o_cache_com_log_preso_bloqueia_a_leitura() {
    const SOMA: &str = "SELECT COUNT(*), SUM(v) FROM t";
    let linhas: Vec<_> = (1..=60).map(|id| format!("({id}, 1, '{}')", "a".repeat(2500))).collect();
    for sql in ["UPDATE t SET v = 99", "DELETE FROM t", "INSERT t SELECT id + 100, v, p FROM t"] {
        let mut b = Banco::novo("volta_expulsa", 16, &format!("CREATE TABLE t(id int NOT NULL, v int, p varchar(8000)); INSERT t VALUES {}; CHECKPOINT", linhas.join(",")));
        let mut a = b.engine.new_session();
        b.run(&mut a, &format!("BEGIN TRAN; {sql}"));
        let preso = prender_log(&b);
        assert_ne!(b.erro(&mut a, "ROLLBACK"), 0, "{sql}");
        drop(preso);
        let r = b.ver(SOMA);
        assert!(r.contains("ROLLBACK interrompido"), "{sql}: {r}");
        confere_queda_e_parada(&mut b, SOMA, "60,60");
    }
}

/// COR-67: DROP INDEX recusado não tira o índice, nem agora nem depois de uma queda.
#[test]
#[cfg(windows)]
fn drop_index_com_arquivo_preso_nao_vale() {
    const INDICES: &str = "SELECT COUNT(*) FROM sys.indexes WHERE name = 'iv'";
    for arquivo in ["catalog_meta.json", "indexes.json"] {
        let mut b = Banco::novo("drop_index", 256, "CREATE TABLE t(id int NOT NULL PRIMARY KEY, v int); INSERT t VALUES (1, 10); CREATE UNIQUE INDEX iv ON t(v); CHECKPOINT");
        let preso = prender(&b, arquivo);
        assert_ne!(b.erro(&mut b.engine.new_session(), "DROP INDEX iv ON t"), 0, "{arquivo}");
        assert_eq!(b.ver(INDICES), "1", "{arquivo}: preso");
        drop(preso);
        assert_eq!(b.ver(INDICES), "1", "{arquivo}: solto");
        assert_eq!(b.ver("SELECT id FROM t WHERE v = 10"), "1", "{arquivo}");
        assert_eq!(b.erro(&mut b.engine.new_session(), "INSERT t VALUES (2, 10)"), 2601, "{arquivo}");
        confere_queda_e_parada(&mut b, INDICES, "1");
    }
}

/// COR-67: DELETE recusado não tira a linha da busca pelo índice.
#[test]
#[cfg(windows)]
fn delete_recusado_nao_tira_a_linha_do_indice() {
    // Uma linha pequena e uma grande por página e cache de 8: o registro do DELETE é curto, e a expulsão vem antes de o buffer do log encher.
    let linhas: Vec<_> = (1..=24).map(|id| format!("({id}, 1, 'x'), ({}, 0, '{}')", id + 100, "g".repeat(6000))).collect();
    let mut b = Banco::novo("delete_recusado", 8, &format!("CREATE TABLE t(id int NOT NULL PRIMARY KEY, v int, p varchar(8000)); INSERT t VALUES {}; CHECKPOINT", linhas.join(",")));
    let mut a = b.engine.new_session();
    b.run(&mut a, "BEGIN TRAN");
    let preso = prender_log(&b);
    assert_ne!(b.erro(&mut a, "DELETE FROM t WHERE v = 1"), 0);
    let mut linhas_de = |sql: &str| {
        b.engine.execute_in_session_strict(&mut a, sql).unwrap_or_else(|e| panic!("{sql}: {e}")).rows.iter().map(|l| l.join(",")).collect::<Vec<_>>()
    };
    let na_tabela = linhas_de("SELECT id FROM t WHERE v = 1 ORDER BY id");
    assert!(!na_tabela.is_empty());
    for id in na_tabela {
        assert_eq!(linhas_de(&format!("SELECT id FROM t WHERE id = {id}")), std::slice::from_ref(&id), "linha {id} fora do índice");
    }
    drop(preso);
    b.engine.close_session(&mut a);
    confere_queda_e_parada(&mut b, "SELECT COUNT(*) FROM t", "48");
}

/// COR-67: ROLLBACK a um savepoint com o catálogo preso não perde a tabela numa queda.
#[test]
#[cfg(windows)]
fn rollback_a_savepoint_com_catalogo_preso_nao_perde_a_tabela() {
    let b = Banco::novo("ddl_ponto", 256, "CREATE TABLE t(id int NOT NULL PRIMARY KEY); INSERT t VALUES (1); CHECKPOINT");
    let mut a = b.engine.new_session();
    b.run(&mut a, "BEGIN TRAN; SAVE TRAN s; DROP TABLE t");
    let preso = prender(&b, "catalog_meta.json");
    let _ = b.erro(&mut a, "ROLLBACK TRAN s");
    drop(preso);
    b.engine.wal.lock().unwrap().flush().unwrap();
    b.confere_queda("SELECT id FROM t", "1");
}

/// Queda com o motor aberto: vale o esperado, e o CHECKDB fica limpo.
#[cfg(windows)]
#[track_caller]
fn confere_queda_limpa(b: &Banco, sql: &str, esperado: &str) {
    b.confere_queda(sql, esperado);
    let r = Banco::abrir(b.copia(), b.paginas).ver("DBCC CHECKDB");
    assert!(r.ends_with(",OK"), "{r}");
}

/// COR-67: depois de um ROLLBACK que não gravou o Abort, o GRANT/DENY avulso o grava antes, e a queda não desfaz o DENY.
#[test]
#[cfg(windows)]
fn deny_depois_de_rollback_pendente_sobrevive_a_queda() {
    const ESTADO: &str = "SELECT p.state_desc FROM sys.database_permissions p JOIN sys.database_principals u \
        ON u.principal_id = p.grantee_principal_id WHERE u.name = 'u' AND p.permission_name = 'SELECT'";
    let b = Banco::novo("deny_pendente", 256, "CREATE TABLE t(id int); CREATE USER u WITHOUT LOGIN; CHECKPOINT");
    let mut a = b.engine.new_session();
    b.run(&mut a, "BEGIN TRAN; GRANT SELECT ON t TO u; CREATE TABLE n(id int)");
    let preso = prender(&b, "catalog_meta.json");
    b.run(&mut a, "ROLLBACK");
    assert_ne!(b.erro(&mut b.engine.new_session(), "DENY SELECT ON t TO u"), 0);
    assert_eq!(b.ver(ESTADO), "", "o DENY recusado não pode ter efeito");
    drop(preso);
    b.run(&mut b.engine.new_session(), "DENY SELECT ON t TO u");
    confere_queda_limpa(&b, ESTADO, "DENY");
}

/// COR-67: a tabela apagada depois de um ROLLBACK pendente não volta numa queda.
#[test]
#[cfg(windows)]
fn drop_table_depois_de_rollback_pendente_sobrevive_a_queda() {
    for (depois, esperado) in [("DROP TABLE t", ""), ("DROP TABLE t; SELECT 7 AS id INTO t", "t")] {
        let b = Banco::novo("drop_pendente", 256, "CREATE TABLE t(id int); INSERT t VALUES (1); CHECKPOINT");
        let mut a = b.engine.new_session();
        b.run(&mut a, "BEGIN TRAN; DROP TABLE t");
        let preso = prender(&b, "catalog_meta.json");
        b.run(&mut a, "ROLLBACK");
        assert_ne!(b.erro(&mut b.engine.new_session(), "DROP TABLE t"), 0);
        assert_eq!(b.ver("SELECT id FROM t"), "1", "o DROP recusado não pode ter efeito");
        drop(preso);
        b.run(&mut b.engine.new_session(), depois);
        confere_queda_limpa(&b, "SELECT name FROM sys.tables", esperado);
        if !esperado.is_empty() {
            confere_queda_limpa(&b, "SELECT id FROM t", "7");
        }
    }
}

/// COR-67: repetir o ROLLBACK a um savepoint com o catálogo preso não grava o RollbackTo antes do catálogo.
#[test]
#[cfg(windows)]
fn rollback_a_savepoint_repetido_nao_perde_a_tabela() {
    let b = Banco::novo("ponto_repetido", 256, "CREATE TABLE t(id int NOT NULL PRIMARY KEY); INSERT t VALUES (1); CHECKPOINT");
    let mut a = b.engine.new_session();
    b.run(&mut a, "BEGIN TRAN; SAVE TRAN s; DROP TABLE t");
    let preso = prender(&b, "catalog_meta.json");
    assert_ne!(b.erro(&mut a, "ROLLBACK TRAN s"), 0);
    let _ = b.erro(&mut a, "ROLLBACK TRAN s");
    b.engine.wal.lock().unwrap().flush().unwrap();
    confere_queda_limpa(&b, "SELECT id FROM t", "1");
    drop(preso);
    b.run(&mut a, "ROLLBACK TRAN s");
    b.engine.wal.lock().unwrap().flush().unwrap();
    confere_queda_limpa(&b, "SELECT id FROM t", "1");
}

/// COR-67: desfazer um DROP INDEX sem poder ler a tabela não deixa o índice vazio respondendo.
#[test]
#[cfg(windows)]
fn drop_index_desfeito_sem_log_nao_responde_com_indice_vazio() {
    let linhas: Vec<_> = (1..=60).map(|id| format!("({id}, {id}, '{}')", "a".repeat(2500))).collect();
    let mut b = Banco::novo("indice_vazio", 16, &format!(
        "CREATE TABLE t(id int NOT NULL, v int, p varchar(8000)); INSERT t VALUES {}; CREATE INDEX iv ON t(v); CHECKPOINT", linhas.join(",")));
    let mut a = b.engine.new_session();
    b.run(&mut a, "BEGIN TRAN; DROP INDEX iv ON t; UPDATE t SET p = 'b' WHERE id = 1");
    let preso = prender_log(&b);
    let _ = b.erro(&mut a, "ROLLBACK");
    drop(preso);
    for v in [1, 30, 60] {
        let r = b.ver(&format!("SELECT id FROM t WHERE v = {v}"));
        assert!(r.starts_with("erro") || r == v.to_string(), "v = {v}: {r:?}");
    }
    confere_queda_e_parada(&mut b, "SELECT id FROM t WHERE v = 30", "30");
}

/// COR-67: desfazer só linhas não regrava o catálogo.
#[test]
fn rollback_de_linhas_nao_grava_o_catalogo() {
    let b = Banco::novo("so_linhas", 256, "CREATE TABLE t(id int NOT NULL PRIMARY KEY, v int); INSERT t VALUES (1, 10); \
        CREATE TABLE i(id int IDENTITY, v int UNIQUE); INSERT i VALUES (1); CHECKPOINT");
    let arquivo = b.dir.join("catalog_meta.json");
    let estado = || (std::fs::read(&arquivo).unwrap(), std::fs::metadata(&arquivo).unwrap().modified().unwrap());
    let antes = estado();
    std::thread::sleep(std::time::Duration::from_millis(30));
    assert_eq!(b.erro(&mut b.engine.new_session(), "INSERT t VALUES (1, 99)"), 2627);
    b.run(&mut b.engine.new_session(), "BEGIN TRAN; UPDATE t SET v = 20; DELETE t; INSERT t VALUES (2, 2); ROLLBACK");
    b.run(&mut b.engine.new_session(), "BEGIN TRAN; SAVE TRAN s; UPDATE t SET v = 20; ROLLBACK TRAN s; ROLLBACK");
    // O contador IDENTITY adiado também não: espera o próximo COMMIT.
    assert_eq!(b.erro(&mut b.engine.new_session(), "INSERT i VALUES (1)"), 2627);
    b.run(&mut b.engine.new_session(), "BEGIN TRAN; SAVE TRAN s; INSERT i VALUES (2); ROLLBACK TRAN s; ROLLBACK");
    assert!(estado() == antes, "catalog_meta.json foi regravado");
}

/// COR-67: o CHECKPOINT grava o Abort que ficou pendente.
#[test]
#[cfg(windows)]
fn checkpoint_grava_o_abort_pendente() {
    let mut b = Banco::novo("abort_checkpoint", 256, "CREATE TABLE t(id int); INSERT t VALUES (1); CHECKPOINT");
    let mut a = b.engine.new_session();
    b.run(&mut a, "BEGIN TRAN; DROP TABLE t");
    let preso = prender(&b, "catalog_meta.json");
    b.run(&mut a, "ROLLBACK");
    drop(preso);
    let abortadas = |b: &Banco| format!("{:?}", b.engine.wal.lock().unwrap().read_all().unwrap()).matches("Abort").count();
    assert_eq!(abortadas(&b), 0);
    b.run(&mut b.engine.new_session(), "CHECKPOINT");
    assert_eq!(abortadas(&b), 1);
    confere_queda_e_parada(&mut b, "SELECT id FROM t", "1");
}

/// COR-67: o que muda o catálogo ou as permissões sem COMMIT grava antes o ROLLBACK pendente. Recusado, não tem efeito.
#[test]
#[cfg(windows)]
fn comando_avulso_depois_de_rollback_pendente_sobrevive_a_queda() {
    const GRANTS: &str = "SELECT COUNT(*) FROM sys.database_permissions p JOIN sys.database_principals u \
        ON u.principal_id = p.grantee_principal_id WHERE u.name IN ('u', 'w') AND p.permission_name = 'SELECT'";
    const PERMISSOES: &str = "CREATE TABLE t(id int); CREATE USER u WITHOUT LOGIN; GRANT SELECT ON t TO u";
    const REVOKE: &str = "REVOKE SELECT ON t FROM u; CREATE TABLE n(id int)";
    const BANCO: &str = "CREATE DATABASE d; CREATE TABLE d.dbo.t(id int); INSERT d.dbo.t VALUES (1)";
    let mut falhas = Vec::new();
    for (antes, desfeito, avulso, depois, sql, esperado) in [
        (PERMISSOES, REVOKE, "DROP USER u", "CREATE USER u WITHOUT LOGIN", GRANTS, "0"),
        (PERMISSOES, REVOKE, "EXEC sp_dropuser 'u'", "CREATE USER u WITHOUT LOGIN", GRANTS, "0"),
        (PERMISSOES, REVOKE, "ALTER USER u WITH NAME = w", "", GRANTS, "1"),
        (BANCO, "DROP TABLE d.dbo.t", "DROP DATABASE d", "CREATE DATABASE d", "SELECT COUNT(*) FROM d.sys.tables", "0"),
        (BANCO, "DROP TABLE d.dbo.t", "ALTER DATABASE d MODIFY NAME = e", "", "SELECT id FROM e.dbo.t", "1"),
        ("CREATE SCHEMA s; CREATE SEQUENCE dbo.q AS int START WITH 1 INCREMENT BY 1", "ALTER SCHEMA s TRANSFER dbo.q", "SELECT NEXT VALUE FOR dbo.q", "",
            "SELECT NEXT VALUE FOR dbo.q", "2"),
        ("CREATE TABLE t(id int IDENTITY(50, 1), v int); INSERT t VALUES (1)", "DROP TABLE t", "DBCC CHECKIDENT('t', RESEED, 5)", "",
            "SELECT IDENT_CURRENT('t')", "1004"),
    ] {
        let b = Banco::novo("avulso", 256, &format!("{antes}; CHECKPOINT"));
        let mut a = b.engine.new_session();
        b.run(&mut a, &format!("BEGIN TRAN; {desfeito}"));
        let preso = prender(&b, "catalog_meta.json");
        b.run(&mut a, "ROLLBACK");
        let recusado = b.erro(&mut b.engine.new_session(), avulso) != 0;
        drop(preso);
        let mut s = b.engine.new_session();
        let erros = (if recusado { b.erro(&mut s, avulso) } else { 0 }, if depois.is_empty() { 0 } else { b.erro(&mut s, depois) });
        if avulso.starts_with("DBCC CHECKIDENT") && erros.0 == 0 {
            assert_eq!(b.ver(sql), "5");
        }
        let depois_da_queda = Banco::abrir(b.copia(), 256).ver(sql);
        if recusado && erros == (0, 0) && depois_da_queda == esperado {
            confere_queda_limpa(&b, sql, esperado);
        } else {
            falhas.push(format!("{avulso}: recusado={recusado} erros={erros:?} depois da queda={depois_da_queda:?}, esperado={esperado:?}"));
        }
    }
    assert!(falhas.is_empty(), "{falhas:#?}");
}

/// COR-67: os Aborts pendentes vão ao log na ordem de chegada. Uma queda entre eles não recoloca a linha que outro já tirou.
#[test]
#[cfg(windows)]
fn aborts_pendentes_vao_ao_log_na_ordem_de_chegada() {
    const LINHAS: &str = "SELECT id, v FROM t";
    let b = Banco::novo("ordem_aborts", 256, "CREATE TABLE t(id int NOT NULL PRIMARY KEY, v int); CREATE TABLE y(id int); INSERT t VALUES (1, 10); CHECKPOINT");
    let preso = prender(&b, "catalog_meta.json");
    assert_ne!(b.erro(&mut b.engine.new_session(), "CREATE PROCEDURE p AS SELECT 1"), 0);
    for sql in ["UPDATE t SET v = 20 WHERE id = 1", "DELETE t WHERE id = 1"] {
        let mut s = b.engine.new_session();
        b.run(&mut s, &format!("BEGIN TRAN; {sql}"));
        b.run(&mut s, "ROLLBACK");
    }
    drop(preso);
    b.run(&mut b.engine.new_session(), "INSERT y VALUES (1)");
    let log = b.engine.wal.lock().unwrap().read_all().unwrap();
    let aborts: Vec<_> = log.iter().enumerate().filter(|(_, r)| r.rtype == cassql_wal::WalRecordType::Abort).collect();

    let dir = b.copia();
    cortar_wal(&dir, log.len() - aborts[0].0 - 1);
    let conferida = pasta("copia");
    copiar(&dir, &conferida);
    b.confere_pasta(dir, LINHAS, "1,10");
    let r = Banco::abrir(conferida, 256).ver("DBCC CHECKDB");
    assert!(r.ends_with(",OK"), "{r}");

    let ordem: Vec<_> = aborts.iter().map(|(_, r)| r.txn_id).collect();
    assert!(ordem.len() == 2 && ordem[0] < ordem[1], "{ordem:?}");
    confere_queda_limpa(&b, LINHAS, "1,10");
}
