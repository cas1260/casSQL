// Administração de bancos de dados do casStudio (contrato: casStudio/README.md, linha `admin/database.js`).
// Dono: agente ADMIN-DB. Os diálogos ficam em db-*.js; a geração de T-SQL pura em db-sql.js / db-import.js.
// Sem cache de módulo estático: o shell chama estas funções por studio.invoke('./admin/database.js', ...).
export { newDatabase, databaseProperties, deleteDatabase } from './db-props.js';
export { backupDatabase } from './db-backup.js';
export { restoreDatabase } from './db-restore.js';
export { attachDatabase, detachDatabase, shrinkDatabase, shrinkFiles, takeOffline, bringOnline, checkDatabase, backupDeviceProperties } from './db-tasks.js';
export { importFlatFile, exportData } from './db-wizards.js';
