// Scripts CREATE e DROP dos objetos do Service Broker: leitura do catálogo e geração.
import { studio } from './studio.js';
import { qn, q2, qs, isTrue } from './sql.js';
import { frame } from './scripting-gen.js';

const KINDS = {
  'message-type': { kw: 'MESSAGE TYPE', view: 'sys.service_message_types', label: 'ServiceMessageType' },
  contract: { kw: 'CONTRACT', view: 'sys.service_contracts', label: 'ServiceContract' },
  queue: { kw: 'QUEUE', view: 'sys.service_queues', label: 'ServiceQueue' },
  service: { kw: 'SERVICE', view: 'sys.services', label: 'BrokerService' },
};
export const isBrokerKind = (kind) => Object.hasOwn(KINDS, kind);

const fullName = (kind, schema, name) => (kind === 'queue' ? q2(schema, name) : qn(name));
const where = (kind, schema, name, a = '') => `${a}name = ${qs(name)}` + (kind === 'queue' ? ` AND ${a}schema_id = SCHEMA_ID(${qs(schema)})` : '');
const auth = (owner) => (owner && owner !== 'dbo' ? ` AUTHORIZATION ${qn(owner)}` : '');
const onOff = (v) => (isTrue(v) ? 'ON' : 'OFF');

export function brokerCreateSql(kind, m) {
  const head = `CREATE ${KINDS[kind].kw} ${fullName(kind, m.schema, m.name)}`;
  if (kind === 'message-type') {
    let v = { N: 'NONE', E: 'EMPTY', X: 'WELL_FORMED_XML' }[String(m.validation).trim()];
    if (!v) throw new Error(`Validação desconhecida no tipo de mensagem ${qn(m.name)}: ${m.validation}`);
    if (m.xmlName) v = `VALID_XML WITH SCHEMA COLLECTION ${q2(m.xmlSchema, m.xmlName)}`;
    return `${head}${auth(m.owner)} VALIDATION = ${v}`;
  }
  if (kind === 'contract') {
    const types = m.types.map((t) => {
      const by = isTrue(t.is_sent_by_initiator) ? (isTrue(t.is_sent_by_target) ? 'ANY' : 'INITIATOR') : 'TARGET';
      return `\t${qn(t.name)} SENT BY ${by}`;
    });
    return `${head}${auth(m.owner)} (\n${types.join(',\n')}\n)`;
  }
  if (kind === 'service') {
    const contracts = m.contracts.length ? ` (\n${m.contracts.map((c) => `\t${qn(c)}`).join(',\n')}\n)` : '';
    return `${head}${auth(m.owner)} ON QUEUE ${q2(m.queueSchema, m.queueName)}${contracts}`;
  }
  const opts = [`STATUS = ${isTrue(m.receive) && isTrue(m.enqueue) ? 'ON' : 'OFF'}`, `RETENTION = ${onOff(m.retention)}`];
  if (m.procedure) {
    // EXECUTE AS: -2 = OWNER; nulo = SELF.
    const as = Number(m.executeAsId) === -2 ? 'OWNER' : m.executeAs ? qs(m.executeAs) : 'SELF';
    // activation_procedure já vem com colchetes do servidor.
    opts.push(`ACTIVATION (\n\t\tSTATUS = ${onOff(m.activation)},\n\t\tPROCEDURE_NAME = ${m.procedure},\n\t\tMAX_QUEUE_READERS = ${Number(m.maxReaders)},\n\t\tEXECUTE AS ${as}\n\t)`);
  }
  opts.push(`POISON_MESSAGE_HANDLING (STATUS = ${onOff(m.poison)})`);
  return `${head}\n\tWITH ${opts.join(',\n\t')}`;
}

async function loadBroker(server, db, kind, schema, name) {
  const q = (sql) => studio.query(server, sql, { db });
  const one = async (sql) => {
    const r = await q(sql);
    if (!r.length) throw new Error(`O objeto ${fullName(kind, schema, name)} não existe.`);
    return r[0];
  };
  const m = { schema, name };
  if (kind === 'message-type') {
    const r = await one('SELECT m.validation, USER_NAME(m.principal_id) AS owner_name, x.name AS xml_name, SCHEMA_NAME(x.schema_id) AS xml_schema '
      + `FROM sys.service_message_types m LEFT JOIN sys.xml_schema_collections x ON x.xml_collection_id = m.xml_collection_id WHERE ${where(kind, schema, name, 'm.')}`);
    return { ...m, validation: r.validation, owner: r.owner_name, xmlName: r.xml_name, xmlSchema: r.xml_schema };
  }
  if (kind === 'contract') {
    const r = await one(`SELECT service_contract_id, USER_NAME(principal_id) AS owner_name FROM sys.service_contracts WHERE ${where(kind, schema, name)}`);
    const types = await q('SELECT t.name, u.is_sent_by_initiator, u.is_sent_by_target FROM sys.service_contract_message_usages u '
      + `JOIN sys.service_message_types t ON t.message_type_id = u.message_type_id WHERE u.service_contract_id = ${Number(r.service_contract_id)} ORDER BY t.name`);
    return { ...m, owner: r.owner_name, types };
  }
  if (kind === 'service') {
    const r = await one('SELECT s.service_id, USER_NAME(s.principal_id) AS owner_name, SCHEMA_NAME(q.schema_id) AS queue_schema, q.name AS queue_name '
      + `FROM sys.services s JOIN sys.service_queues q ON q.object_id = s.service_queue_id WHERE ${where(kind, schema, name, 's.')}`);
    const contracts = await q('SELECT c.name FROM sys.service_contract_usages u JOIN sys.service_contracts c ON c.service_contract_id = u.service_contract_id '
      + `WHERE u.service_id = ${Number(r.service_id)} ORDER BY c.name`);
    return { ...m, owner: r.owner_name, queueSchema: r.queue_schema, queueName: r.queue_name, contracts: contracts.map((c) => c.name) };
  }
  const r = await one('SELECT is_receive_enabled, is_enqueue_enabled, is_retention_enabled, is_activation_enabled, activation_procedure, max_readers, '
    + 'execute_as_principal_id, USER_NAME(execute_as_principal_id) AS execute_as_name, is_poison_message_handling_enabled '
    + `FROM sys.service_queues WHERE ${where(kind, schema, name)}`);
  return {
    ...m, receive: r.is_receive_enabled, enqueue: r.is_enqueue_enabled, retention: r.is_retention_enabled, activation: r.is_activation_enabled,
    procedure: r.activation_procedure, maxReaders: r.max_readers, executeAsId: r.execute_as_principal_id, executeAs: r.execute_as_name,
    poison: r.is_poison_message_handling_enabled,
  };
}

/** action = CREATE | DROP. DROP destes objetos não aceita IF EXISTS: a verificação é pela view. */
export async function scriptBroker(server, db, kind, schema, name, action, o) {
  const { kw, view, label } = KINDS[kind];
  const full = fullName(kind, schema, name);
  let sql = action === 'DROP' ? `DROP ${kw} ${full}` : brokerCreateSql(kind, await loadBroker(server, db, kind, schema, name));
  if (o.checkExists) sql = `IF ${action === 'DROP' ? '' : 'NOT '}EXISTS (SELECT * FROM ${view} WHERE ${where(kind, schema, name)})\n${sql}`;
  return frame(o, db, label, full, [sql]);
}
