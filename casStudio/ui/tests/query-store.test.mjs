// Testes do Repositório de Consultas: T-SQL das opções e mensagens de erro (sem DOM).
import assert from 'node:assert/strict';
import * as QS from '../js/admin/query-store-pure.js';

const row = { desired_state_desc: 'READ_WRITE', actual_state_desc: 'READ_WRITE', flush_interval_seconds: 900, interval_length_minutes: 60, max_storage_size_mb: 1000,
  stale_query_threshold_days: 30, max_plans_per_query: 200, query_capture_mode_desc: 'AUTO', size_based_cleanup_mode_desc: 'AUTO' };
const state = (o = {}) => ({ ...QS.stateFromOptions(row), ...o });

export function alterSoComOQueMudou() {
  assert.deepEqual(QS.alterStatements('Vendas', state(), state()), []);
  assert.deepEqual(QS.alterStatements('Vendas', state(), state({ flush: '600', capture: 'ALL' })),
    ['ALTER DATABASE [Vendas] SET QUERY_STORE = ON (DATA_FLUSH_INTERVAL_SECONDS = 600, QUERY_CAPTURE_MODE = ALL)']);
  assert.deepEqual(QS.alterStatements('Vendas', state(), state({ stale: '7' })),
    ['ALTER DATABASE [Vendas] SET QUERY_STORE = ON (CLEANUP_POLICY = (STALE_QUERY_THRESHOLD_DAYS = 7))']);
}
export function ligarDesligarELimpar() {
  assert.deepEqual(QS.alterStatements('a]b', state({ mode: 'OFF' }), state()), ['ALTER DATABASE [a]]b] SET QUERY_STORE = ON (OPERATION_MODE = READ_WRITE)']);
  assert.deepEqual(QS.alterStatements('a]b', state(), state({ mode: 'OFF', flush: 'x' })), ['ALTER DATABASE [a]]b] SET QUERY_STORE = OFF']);
  assert.equal(QS.clearStatement('a]b'), 'ALTER DATABASE [a]]b] SET QUERY_STORE CLEAR');
}
export function numerosEOpcoesValidados() {
  for (const bad of ['', '-1', '1.5', '1; DROP DATABASE x', '0', '2147483648']) assert.throws(() => QS.alterStatements('V', state(), state({ flush: bad })), /número inteiro/);
  assert.throws(() => QS.alterStatements('V', state(), state({ capture: 'ALL) --' })), /opção inválida/);
}
export function bancosDoSistemaEErros() {
  assert.equal(QS.supportsQueryStore('master'), false);
  assert.equal(QS.supportsQueryStore('TempDB'), false);
  assert.match(QS.errorMessage({ number: 40510, message: 'x' }), /cluster Raft/);
  assert.match(QS.errorMessage({ number: 297, message: 'x' }), /permissão/);
  assert.match(QS.errorMessage({ number: 208, message: "Invalid object name 'sys.database_query_store_options'." }), /atualize o casSQL/);
  assert.equal(QS.errorMessage({ message: 'outro' }), 'outro');
}
