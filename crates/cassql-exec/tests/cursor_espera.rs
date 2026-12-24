//! Cursor e espera por ALTER TABLE. Um teste só neste arquivo: os cursores ficam num mapa do processo inteiro, por spid, e outro motor
//! no mesmo processo, como nos testes em paralelo, os apagaria no meio.

use cassql_exec::{classify_error, Engine};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// A definição que o comando leu deixou de existir enquanto ele esperava: o ALTER TABLE foi desfeito, ou veio outro na mesma
/// transação. FETCH e OPEN devolvem 1222, e o cursor não anda nem fica aberto.
#[test]
fn cursor_que_esperou_alter_table_nao_repete_efeito() {
    let dir = std::env::temp_dir().join(format!("cassql_cursor_espera_{}", uuid::Uuid::new_v4()));
    let engine = Arc::new(Engine::open(dir.clone()).unwrap());
    let mut owner = engine.new_session();
    let mut run = |sql: &str| { engine.execute_in_session_strict(&mut owner, sql).unwrap(); };
    run("CREATE TABLE u(id int NOT NULL PRIMARY KEY, v int NOT NULL); INSERT u VALUES (1, 7); CREATE TABLE um(x int); INSERT um VALUES (1), (2), (3)");
    const CATCH: &str = "END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH";
    let mut wrong = Vec::new();
    for (sql, expected) in [
        ("DECLARE c CURSOR FOR SELECT x FROM um ORDER BY x; OPEN c; FETCH NEXT FROM c; BEGIN TRY FETCH RELATIVE (SELECT MAX(id) FROM u) FROM c {C}; \
          FETCH NEXT FROM c; DEALLOCATE c", "1|1222|2"),
        ("DECLARE c CURSOR FOR SELECT v FROM u; BEGIN TRY OPEN c {C}; BEGIN TRY FETCH NEXT FROM c {C}; DEALLOCATE c", "1222|16917"),
    ] {
        let sql = sql.replace("{C}", CATCH);
        for end in ["ROLLBACK", "ALTER TABLE u DROP COLUMN n; COMMIT"] {
            for begin in ["", "BEGIN TRANSACTION; "] {
                run("BEGIN TRANSACTION; ALTER TABLE u ADD n int NOT NULL DEFAULT 3");
                let reader = {
                    let (engine, sql) = (engine.clone(), format!("SET LOCK_TIMEOUT 60000; {begin}{sql}"));
                    std::thread::spawn(move || {
                        let mut session = engine.new_session();
                        let got = engine.execute_in_session_strict(&mut session, &sql);
                        engine.close_session(&mut session);
                        got.map_err(|e| classify_error(&e).0).map(|done| {
                            done.result_sets.iter().flat_map(|set| &set.rows).map(|row| row[0].to_string_repr()).collect::<Vec<_>>().join("|")
                        })
                    })
                };
                let limit = Instant::now() + Duration::from_secs(60);
                let mut waited = false;
                while !waited && !reader.is_finished() && Instant::now() < limit {
                    std::thread::sleep(Duration::from_millis(5));
                    let locks = engine.txn.lock().unwrap().lock_manager().clone();
                    waited = locks.active_locks().iter().any(|lock| lock.status != cassql_txn::LockStatus::Grant);
                }
                run(end);
                let got = reader.join().unwrap();
                if !waited || got.as_deref() != Ok(expected) {
                    wrong.push(format!("{begin}{sql} | {end}: esperou {waited}, deu {got:?}, esperado {expected}"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{} casos errados:\n{}", wrong.len(), wrong.join("\n"));
    let _ = std::fs::remove_dir_all(dir);
}
