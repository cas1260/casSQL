// Janela Propriedades (F4): nodeProperties(sel) → itens de ui.propertyGrid; openProperties(sel) → diálogo de propriedades do nó.
import { formatBytes } from './ui.js';
import { studio } from './studio.js';
import * as M from './explorer-meta.js';
import * as S from './explorer-sql.js';
import { typeDisplay, qs } from './sql.js';
import { fmtDate } from './details-meta.js';

const yes = (v) => (M.isTrue(v) ? 'True' : 'False');
const dt = (v) => (v == null ? null : fmtDate(v));
const P = (category, name, value, description) => ({ category, name, value: value == null ? '' : String(value), description });

const sv = (server, sql, db) => studio.query(server, sql, db ? { db } : {}).then((r) => r[0] || {}).catch(() => ({}));

export async function nodeProperties(sel) {
  if (!sel || !sel.server) return [];
  const { server, db } = sel;
  const e = sel.extra || {};
  switch (sel.kind) {
    case 'server': {
      const r = await sv(server, "SELECT CAST(SERVERPROPERTY('ServerName') AS nvarchar(256)) AS name, CAST(SERVERPROPERTY('ProductVersion') AS nvarchar(128)) AS ver, CAST(SERVERPROPERTY('ProductLevel') AS nvarchar(128)) AS lvl, "
        + "CAST(SERVERPROPERTY('Edition') AS nvarchar(128)) AS ed, CAST(SERVERPROPERTY('Collation') AS nvarchar(128)) AS col, CAST(SERVERPROPERTY('MachineName') AS nvarchar(128)) AS mach, "
        + "CAST(SERVERPROPERTY('IsClustered') AS int) AS clu, SUSER_SNAME() AS login, (SELECT COUNT(*) FROM sys.databases) AS dbs");
      return [
        P('Geral', 'Nome', r.name || server.name, 'Nome do servidor.'), P('Geral', 'Produto', 'casSQL (compatível com SQL Server)'),
        P('Geral', 'Versão', r.ver || server.product_version), P('Geral', 'Nível do produto', r.lvl), P('Geral', 'Edição', r.ed || server.edition),
        P('Geral', 'Agrupamento do servidor', r.col), P('Geral', 'Nome da máquina', r.mach), P('Geral', 'Clusterizado', r.clu == 1 ? 'True' : 'False'),
        P('Conexão', 'Logon', r.login || server.login), P('Conexão', 'ID da sessão (SPID)', server.spid), P('Conexão', 'Servidor', `${server.host || ''}${server.port ? ',' + server.port : ''}`),
        P('Conexão', 'Criptografia', server.encrypt === 'strict' ? 'Strict (TDS 8.0)' : 'Opcional'), P('Conexão', 'Bancos de dados', r.dbs),
      ];
    }
    case 'database': {
      const name = sel.name;
      const d = e.name ? e : await sv(server, `SELECT d.name, d.state_desc, d.recovery_model_desc, d.collation_name, d.compatibility_level, d.create_date, d.user_access_desc, d.is_read_only, SUSER_SNAME(d.owner_sid) AS owner FROM sys.databases d WHERE d.name = ${qs(name)}`);
      let size = null, free = null;
      if (String(d.state_desc || 'ONLINE').toUpperCase() === 'ONLINE') {
        const f = await sv(server, 'SELECT SUM(CAST(size AS bigint)) * 8 AS kb FROM sys.database_files', name);
        const u = await sv(server, 'SELECT SUM(used_page_count) * 8 AS kb FROM sys.dm_db_partition_stats', name);
        if (f.kb != null) { size = Number(f.kb) * 1024; if (u.kb != null) free = Math.max(0, size - Number(u.kb) * 1024); }
      }
      return [
        P('Geral', 'Nome', name), P('Geral', 'Status', d.state_desc), P('Geral', 'Proprietário', d.owner), P('Geral', 'Data de criação', dt(d.create_date)),
        P('Geral', 'Tamanho', size == null ? '' : formatBytes(size)), P('Geral', 'Espaço disponível', free == null ? '' : formatBytes(free)),
        P('Opções', 'Modelo de recuperação', d.recovery_model_desc), P('Opções', 'Nível de compatibilidade', d.compatibility_level), P('Opções', 'Agrupamento', d.collation_name),
        P('Opções', 'Restringir acesso', d.user_access_desc), P('Opções', 'Somente leitura', yes(d.is_read_only)),
      ];
    }
    case 'table': case 'view': {
      const o = await sv(server, `SELECT o.create_date, o.modify_date, USER_NAME(ISNULL(o.principal_id, s.principal_id)) AS owner FROM sys.objects o JOIN sys.schemas s ON s.schema_id = o.schema_id WHERE o.object_id = ${M.oid(sel.schema, sel.name)}`, db);
      const sp = sel.kind === 'table' ? await sv(server, M.sqlTableSpace(sel.schema, sel.name), db) : {};
      const out = [P('Geral', 'Nome', sel.name), P('Geral', 'Esquema', sel.schema), P('Geral', 'Proprietário', o.owner), P('Geral', 'Data de criação', dt(o.create_date)), P('Geral', 'Última modificação', dt(o.modify_date))];
      if (sel.kind === 'table') {
        out.push(P('Armazenamento', 'Linhas', sp.row_count ?? ''), P('Armazenamento', 'Espaço de dados', sp.data_kb == null ? '' : formatBytes(Number(sp.data_kb) * 1024)),
          P('Armazenamento', 'Espaço de índice', sp.used_kb == null ? '' : formatBytes(Math.max(0, Number(sp.used_kb) - Number(sp.data_kb || 0)) * 1024)),
          P('Armazenamento', 'Espaço reservado', sp.reserved_kb == null ? '' : formatBytes(Number(sp.reserved_kb) * 1024)));
      }
      return out;
    }
    case 'column': return [
      P('Geral', 'Nome', sel.name), P('Geral', 'Tabela', `${sel.schema}.${sel.parentName}`), P('Geral', 'Tipo de dados', M.columnType(e)),
      P('Geral', 'Permite nulos', yes(e.is_nullable)), P('Geral', 'Identidade', yes(e.is_identity)), P('Geral', 'Computada', yes(e.is_computed)),
      P('Geral', 'Chave primária', yes(e.is_pk)), P('Geral', 'Chave estrangeira', yes(e.is_fk)), P('Geral', 'Posição', e.column_id)];
    case 'index': return [P('Geral', 'Nome', sel.name), P('Geral', 'Tabela', `${sel.schema}.${sel.parentName}`), P('Geral', 'Tipo', e.type_desc), P('Geral', 'Exclusivo', yes(e.is_unique)),
      P('Geral', 'Chave primária', yes(e.is_primary_key)), P('Geral', 'Restrição exclusiva', yes(e.is_unique_constraint)), P('Geral', 'Desabilitado', yes(e.is_disabled)),
      P('Geral', 'Fator de preenchimento', e.fill_factor == 0 ? 'Padrão' : e.fill_factor), P('Geral', 'Filtro', e.has_filter ? e.filter_definition : '')];
    case 'key': case 'constraint': case 'trigger': case 'statistic': case 'parameter':
      return [P('Geral', 'Nome', sel.name), P('Geral', sel.parentName ? 'Pai' : 'Escopo', sel.parentName ? `${sel.schema}.${sel.parentName}` : 'Banco de dados'), P('Geral', 'Tipo', S.KIND_LABEL[sel.kind]),
        ...(e.definition ? [P('Geral', 'Definição', e.definition)] : []), ...(e.is_disabled != null ? [P('Geral', 'Desabilitado', yes(e.is_disabled))] : []),
        ...(sel.kind === 'parameter' ? [P('Geral', 'Descrição', sel.label)] : [])];
    case 'procedure': case 'function': case 'synonym': case 'sequence': case 'type': {
      const o = sel.kind === 'type' ? {} : await sv(server, `SELECT o.create_date, o.modify_date, USER_NAME(ISNULL(o.principal_id, s.principal_id)) AS owner FROM sys.objects o JOIN sys.schemas s ON s.schema_id = o.schema_id WHERE o.object_id = ${M.oid(sel.schema, sel.name)}`, db);
      const out = [P('Geral', 'Nome', sel.name), P('Geral', 'Esquema', sel.schema), P('Geral', 'Tipo', S.KIND_LABEL[sel.kind]), P('Geral', 'Proprietário', o.owner), P('Geral', 'Data de criação', dt(o.create_date)), P('Geral', 'Última modificação', dt(o.modify_date))];
      if (sel.kind === 'type') out.push(P('Geral', 'Tipo base', typeDisplay(e.name, e.max_length, e.precision, e.scale)), P('Geral', 'Tabela', yes(e.is_table_type)));
      return out;
    }
    case 'assembly': {
      const where = `WHERE a.name = ${qs(sel.name)}`;
      const file = 'FROM sys.assemblies a JOIN sys.assembly_files f ON f.assembly_id = a.assembly_id AND f.file_id = 1';
      const a = await sv(server, `SELECT USER_NAME(a.principal_id) AS owner, a.permission_set_desc, a.is_visible, a.clr_name, a.create_date, a.modify_date FROM sys.assemblies a ${where}`, db);
      const f = await sv(server, `SELECT DATALENGTH(f.content) AS size, HASHBYTES('SHA2_512', f.content) AS hash ${file} ${where}`, db);
      // Consulta separada: sem permissão na view ela falha sozinha e o resto da janela continua.
      const t = f.hash ? await sv(server, `SELECT COUNT(*) AS n FROM sys.trusted_assemblies WHERE hash = ${f.hash}`, db) : {};
      return [
        P('Geral', 'Nome', sel.name), P('Geral', 'Proprietário', a.owner), P('Geral', 'Conjunto de permissões', a.permission_set_desc),
        P('Geral', 'Visível', a.is_visible == null ? '' : yes(a.is_visible)), P('Geral', 'Versão', /version=([\d.]+)/i.exec(a.clr_name || '')?.[1]), P('Geral', 'Nome CLR', a.clr_name),
        P('Geral', 'Data de criação', dt(a.create_date)), P('Geral', 'Última modificação', dt(a.modify_date)),
        P('Conteúdo', 'Tamanho', f.size == null ? '' : formatBytes(Number(f.size))), P('Conteúdo', 'SHA2_512', f.hash),
        P('Conteúdo', 'Confiável', t.n == null ? 'Não disponível' : yes(Number(t.n) > 0)),
      ];
    }
    case 'login': return [P('Geral', 'Nome', sel.name), P('Geral', 'Tipo', e.type_desc), P('Geral', 'Desabilitado', yes(e.is_disabled)), P('Geral', 'Banco de dados padrão', e.default_database_name), P('Geral', 'Data de criação', dt(e.create_date))];
    case 'user': return [P('Geral', 'Nome', sel.name), P('Geral', 'Tipo', e.type_desc), P('Geral', 'Esquema padrão', e.default_schema_name), P('Geral', 'Data de criação', dt(e.create_date))];
    case 'role': return [P('Geral', 'Nome', sel.name), P('Geral', 'Fixa', yes(e.is_fixed_role)), P('Geral', 'Data de criação', dt(e.create_date))];
    case 'schema': return [P('Geral', 'Nome', sel.name), P('Geral', 'Proprietário', e.owner), P('Geral', 'ID', e.schema_id)];
    case 'job': return [P('Geral', 'Nome', sel.name), P('Geral', 'Habilitado', yes(e.enabled)), P('Geral', 'Data de criação', dt(e.date_created))];
    case 'folder': return [P('Geral', 'Nome', sel.label), P('Geral', 'Banco de dados', db || ''), P('Geral', 'Servidor', server.name)];
    default: return [P('Geral', 'Nome', sel.label || sel.name), P('Geral', 'Tipo', S.KIND_LABEL[sel.kind] || sel.kind)];
  }
}

export { openProperties } from './explorer-propdlg.js';
