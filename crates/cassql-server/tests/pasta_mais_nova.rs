//! Pasta gravada por versão mais nova: o servidor recusa antes de criar a trava, e o motivo fica no `cassql.log`.

use std::path::Path;
use std::process::Command;

fn arquivos(dir: &Path) -> Vec<(std::ffi::OsString, Vec<u8>)> {
    let mut lista: Vec<_> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap()).map(|e| (e.file_name(), std::fs::read(e.path()).unwrap_or_default())).collect();
    lista.sort();
    lista
}

#[test]
fn servidor_recusa_pasta_de_versao_mais_nova_sem_alterar_nada() {
    let raiz = std::env::temp_dir().join(format!("cassql_mais_nova_{}", uuid::Uuid::new_v4()));
    let dados = raiz.join("data");
    drop(cassql_exec::Engine::open(dados.clone()).unwrap());
    let geracao = uuid::Uuid::new_v4();
    let ativa = dados.join(format!("engine-{geracao}"));
    let raft = serde_json::json!({ "mode": "raft", "node_id": 1, "raft_listen": "127.0.0.1:17600",
        "peers": [{ "id": 1, "raft_addr": "127.0.0.1:17600", "tds_addr": "127.0.0.1:17601" }] });
    for (caso, cluster, marcada) in [("comum", None, &dados), ("Raft", Some(&raft), &dados), ("Raft, geração ativa", Some(&raft), &ativa)] {
        if marcada == &ativa {
            std::fs::create_dir(&ativa).unwrap();
            std::fs::rename(dados.join("catalog.json"), ativa.join("catalog.json")).unwrap();
            let seletor = serde_json::json!({ "generation": geracao, "index": 1, "term": 1, "leader": 1 });
            std::fs::write(dados.join("engine-current.raft"), seletor.to_string()).unwrap();
        } else {
            std::fs::write(dados.join("catalog.json"), b"\xFF{\"tables\":{}}").unwrap();
        }
        let logs = raiz.join(caso);
        let mut cfg = serde_json::to_value(cassql_core::ServerConfig { data_dir: dados.clone(), log_dir: logs.clone(), port: 0, ..Default::default() }).unwrap();
        if let Some(cluster) = cluster { cfg["cluster"] = cluster.clone(); }
        std::fs::write(raiz.join("cfg.json"), cfg.to_string()).unwrap();
        let antes = (arquivos(&dados), ativa.exists().then(|| arquivos(&ativa)));
        let saida = Command::new(env!("CARGO_BIN_EXE_cassql")).arg("--config").arg(raiz.join("cfg.json")).output().unwrap();
        assert!(!saida.status.success(), "{caso}");
        assert!((arquivos(&dados), ativa.exists().then(|| arquivos(&ativa))) == antes, "{caso}: a pasta mudou");
        let log = std::fs::read_to_string(logs.join("cassql.log")).unwrap_or_default();
        assert!(log.contains("versão mais nova do casSQL"), "{caso}: log={log} saída={}", String::from_utf8_lossy(&saida.stderr));
    }
    let _ = std::fs::remove_dir_all(raiz);
}
