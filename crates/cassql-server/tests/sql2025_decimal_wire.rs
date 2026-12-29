//! Ida e volta pelo fio TDS de colunas decimais calculadas: executa no motor real, codifica cada célula com o
//! tipo anunciado (COLMETADATA) pelo encoder real do cassql-tds e decodifica de volta pelo leitor de RPC
//! (`parse_rpc`, mesmo formato DECIMALN). Antes o tipo vinha com a precisão mínima da 1ª linha e o encoder
//! cortava a magnitude dos valores seguintes.

use cassql_exec::Engine;
use cassql_tds::{encode_rpc_request, parse_rpc, AllHeaders, RpcParam, RpcProc, RpcRequest, SpecialProcId};
use cassql_types::{SqlDecimal, SqlType, SqlValue};

fn fio(t: &SqlType, v: &SqlValue) -> SqlValue {
    let req = RpcRequest {
        headers: AllHeaders { transaction_descriptor: [0; 8], outstanding_request_count: 1, total_length: 22 },
        proc: RpcProc::Special(SpecialProcId::SpExecuteSql),
        option_flags: 0,
        params: vec![RpcParam { name: "@p".into(), status_flags: 0, sql_type: t.clone(), value: v.clone() }],
    };
    parse_rpc(&encode_rpc_request(&req)).unwrap().params.remove(0).value
}

fn dec(v: &SqlValue) -> SqlDecimal {
    match v {
        SqlValue::Decimal { value, scale } => SqlDecimal::from_value_scale(*value, *scale).unwrap(),
        other => panic!("{other:?}"),
    }
}

/// Pasta temporária apagada também quando uma asserção falha (o `Drop` roda no unwind).
struct TempDir(std::path::PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn decimal_calculado_ida_e_volta_no_fio() {
    let tmp = TempDir(std::env::temp_dir().join(format!("cassql_sql2025_decwire_{}", std::process::id())));
    let _ = std::fs::remove_dir_all(&tmp.0);
    std::fs::create_dir_all(&tmp.0).unwrap();
    let mut eng = Engine::open(tmp.0.clone()).unwrap();
    eng.execute("CREATE TABLE pw (g INT, d DECIMAL(18,2))").unwrap();
    eng.execute("INSERT pw VALUES (1, 0.01), (2, 1234567.89), (3, 1000.00), (4, 99999999.99), (5, 99999999990.00)").unwrap();
    let casos = [
        "SELECT o.g, (SELECT PRODUCT(i.d) FROM pw AS i WHERE i.g <= o.g AND i.g <= 4) FROM pw AS o ORDER BY o.g",
        "SELECT g, PRODUCT(d) * 1 FROM pw GROUP BY g ORDER BY g",
        "SELECT g, d * 1000 FROM pw ORDER BY g",
        "SELECT g, SUM(d) FROM pw GROUP BY g ORDER BY g",
        "SELECT g, AVG(d) FROM pw GROUP BY g ORDER BY g",
        "SELECT g, SUM(d) OVER (ORDER BY g) FROM pw ORDER BY g",
        "SELECT 0, CAST(0.5 AS decimal(3,1)) UNION ALL SELECT g, d FROM pw",
        "SELECT g, d * 1000 AS x INTO #t FROM pw; SELECT g, x FROM #t ORDER BY g",
    ];
    let mut cortava = false;
    for q in casos {
        let r = eng.execute(q).unwrap();
        let t = &r.typed_columns[1].sql_type;
        // `d * 1000` e a união têm o tipo da expressão, como no SQL Server 2025; os agregados têm precisão 38.
        let esperada = if q.contains("* 1000") { 23 } else if q.contains("UNION") { 18 } else { 38 };
        assert!(matches!(t, SqlType::Decimal { precision, .. } if *precision == esperada), "{q}: {t:?}");
        // como era antes: precisão mínima da 1ª linha não nula
        let antigo = r.typed_rows.iter().find(|row| !row[1].is_null()).map(|row| row[1].sql_type()).unwrap();
        for row in &r.typed_rows {
            if row[1].is_null() {
                continue;
            }
            let lido = fio(t, &row[1]);
            assert_eq!(dec(&lido).cmp(&dec(&row[1])), std::cmp::Ordering::Equal, "{q}: {:?} != {:?}", lido, row[1]);
            cortava |= dec(&fio(&antigo, &row[1])).cmp(&dec(&row[1])) != std::cmp::Ordering::Equal;
        }
    }
    // o tipo antigo (precisão da 1ª linha) cortava ao menos um valor destes casos: é o defeito que o teste trava
    assert!(cortava, "nenhum caso reproduz o corte antigo: o teste deixou de provar a correção");
}
