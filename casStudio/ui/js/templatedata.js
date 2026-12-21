// Modelos T-SQL do Navegador de Modelos (dono: agente PLAN). Parâmetros no formato SSMS: <nome, tipo, valor_padrão>.
// Cada modelo: {id, category, name, text, note?}. `note` = aviso exibido quando o casSQL não executa o modelo.
const T = String.raw;
const H = (d = 'Descrição') => T`-- =============================================
-- Autor:        <Author, , Nome>
-- Data criação: <Create Date, , >
-- ${d}:  <Description, , >
-- =============================================
`;

export const CATEGORIES = [
  'Aggregate', 'Backup', 'Credential', 'Database', 'Database Trigger', 'Extended Property', 'Function', 'Index',
  'Linked Server', 'Login', 'Recursive Queries', 'Restore', 'Role', 'Schema', 'Sequence', 'SQL Server Agent',
  'Statistics', 'Stored Procedure', 'Synonym', 'Table', 'Trigger', 'User', 'User Defined Data Type',
  'User Defined Table Type', 'View',
];

export const TEMPLATES = [];
const add = (id, category, name, text, note) => TEMPLATES.push({ id, category, name, text: text.replace(/^\r?\n/, ''), ...(note ? { note } : {}) });

// ---------------------------------------------------------------------------------------------
// Aggregate
// ---------------------------------------------------------------------------------------------
add('aggregate-functions', 'Aggregate', 'Aggregate Functions', T`
SELECT COUNT(*)                         AS Linhas,
       COUNT(<Column_Name, sysname, Column_Name>)          AS NaoNulos,
       COUNT(DISTINCT <Column_Name, sysname, Column_Name>) AS Distintos,
       SUM(<Numeric_Column, sysname, Numeric_Column>)      AS Soma,
       AVG(<Numeric_Column, sysname, Numeric_Column>)      AS Media,
       MIN(<Numeric_Column, sysname, Numeric_Column>)      AS Minimo,
       MAX(<Numeric_Column, sysname, Numeric_Column>)      AS Maximo
FROM <Schema_Name, sysname, dbo>.<Table_Name, sysname, Table_Name>;
GO
`);
add('aggregate-group-by', 'Aggregate', 'Group By Having', T`
SELECT <Group_Column, sysname, Group_Column>,
       COUNT(*) AS Quantidade,
       SUM(<Numeric_Column, sysname, Numeric_Column>) AS Total
FROM <Schema_Name, sysname, dbo>.<Table_Name, sysname, Table_Name>
WHERE <Where_Column, sysname, Where_Column> IS NOT NULL
GROUP BY <Group_Column, sysname, Group_Column>
HAVING COUNT(*) > <Minimum_Rows, int, 1>
ORDER BY Total DESC;
GO
`);
add('aggregate-rollup', 'Aggregate', 'Group By Rollup', T`
SELECT <Group_Column1, sysname, Group_Column1>,
       <Group_Column2, sysname, Group_Column2>,
       SUM(<Numeric_Column, sysname, Numeric_Column>) AS Total,
       GROUPING(<Group_Column2, sysname, Group_Column2>) AS EhSubtotal
FROM <Schema_Name, sysname, dbo>.<Table_Name, sysname, Table_Name>
GROUP BY ROLLUP (<Group_Column1, sysname, Group_Column1>, <Group_Column2, sysname, Group_Column2>);
GO
`);
add('aggregate-cube', 'Aggregate', 'Group By Cube', T`
SELECT <Group_Column1, sysname, Group_Column1>,
       <Group_Column2, sysname, Group_Column2>,
       SUM(<Numeric_Column, sysname, Numeric_Column>) AS Total
FROM <Schema_Name, sysname, dbo>.<Table_Name, sysname, Table_Name>
GROUP BY CUBE (<Group_Column1, sysname, Group_Column1>, <Group_Column2, sysname, Group_Column2>);
GO
`);
add('aggregate-grouping-sets', 'Aggregate', 'Group By Grouping Sets', T`
SELECT <Group_Column1, sysname, Group_Column1>,
       <Group_Column2, sysname, Group_Column2>,
       COUNT(*) AS Quantidade
FROM <Schema_Name, sysname, dbo>.<Table_Name, sysname, Table_Name>
GROUP BY GROUPING SETS ((<Group_Column1, sysname, Group_Column1>), (<Group_Column2, sysname, Group_Column2>), ());
GO
`);
add('aggregate-string-agg', 'Aggregate', 'String Aggregate', T`
SELECT <Group_Column, sysname, Group_Column>,
       STRING_AGG(CAST(<Text_Column, sysname, Text_Column> AS NVARCHAR(MAX)), N'<Separator, nvarchar(10), , >')
           WITHIN GROUP (ORDER BY <Text_Column, sysname, Text_Column>) AS Lista
FROM <Schema_Name, sysname, dbo>.<Table_Name, sysname, Table_Name>
GROUP BY <Group_Column, sysname, Group_Column>;
GO
`);
add('aggregate-window', 'Aggregate', 'Window Aggregate (OVER)', T`
SELECT <Partition_Column, sysname, Partition_Column>,
       <Order_Column, sysname, Order_Column>,
       <Numeric_Column, sysname, Numeric_Column>,
       SUM(<Numeric_Column, sysname, Numeric_Column>) OVER (PARTITION BY <Partition_Column, sysname, Partition_Column> ORDER BY <Order_Column, sysname, Order_Column>
                                       ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) AS Acumulado,
       ROW_NUMBER() OVER (PARTITION BY <Partition_Column, sysname, Partition_Column> ORDER BY <Order_Column, sysname, Order_Column>) AS Posicao
FROM <Schema_Name, sysname, dbo>.<Table_Name, sysname, Table_Name>;
GO
`);

// ---------------------------------------------------------------------------------------------
// Backup
// ---------------------------------------------------------------------------------------------
add('backup-database', 'Backup', 'Backup Database', T`
BACKUP DATABASE <Database_Name, sysname, Database_Name>
TO DISK = N'<Backup_Path, nvarchar(260), C:\Backup\Database_Name.bak>'
WITH INIT, NAME = N'<Backup_Name, nvarchar(128), Database_Name-Completo>', STATS = 10;
GO
`);
add('backup-database-compression', 'Backup', 'Backup Database With Compression', T`
BACKUP DATABASE <Database_Name, sysname, Database_Name>
TO DISK = N'<Backup_Path, nvarchar(260), C:\Backup\Database_Name.bak>'
WITH INIT, COMPRESSION, CHECKSUM, NAME = N'<Backup_Name, nvarchar(128), Database_Name-Completo>', STATS = 10;
GO
`);
add('backup-database-differential', 'Backup', 'Backup Database Differential', T`
BACKUP DATABASE <Database_Name, sysname, Database_Name>
TO DISK = N'<Backup_Path, nvarchar(260), C:\Backup\Database_Name_diff.bak>'
WITH DIFFERENTIAL, INIT, NAME = N'<Backup_Name, nvarchar(128), Database_Name-Diferencial>', STATS = 10;
GO
`);
add('backup-database-copy-only', 'Backup', 'Backup Database Copy Only', T`
BACKUP DATABASE <Database_Name, sysname, Database_Name>
TO DISK = N'<Backup_Path, nvarchar(260), C:\Backup\Database_Name_copia.bak>'
WITH COPY_ONLY, INIT, NAME = N'<Backup_Name, nvarchar(128), Database_Name-Somente-Copia>', STATS = 10;
GO
`);
add('backup-database-append', 'Backup', 'Backup Database Append (NOINIT)', T`
BACKUP DATABASE <Database_Name, sysname, Database_Name>
TO DISK = N'<Backup_Path, nvarchar(260), C:\Backup\Database_Name.bak>'
WITH NOINIT, NAME = N'<Backup_Name, nvarchar(128), Database_Name-Completo>', STATS = 10;
GO
`);
add('backup-log', 'Backup', 'Backup Transaction Log', T`
-- O banco precisa estar no modelo de recuperação FULL
BACKUP LOG <Database_Name, sysname, Database_Name>
TO DISK = N'<Backup_Path, nvarchar(260), C:\Backup\Database_Name_log.trn>'
WITH INIT, NAME = N'<Backup_Name, nvarchar(128), Database_Name-Log>', STATS = 10;
GO
`);
add('backup-add-device', 'Backup', 'Add Backup Device', T`
EXEC sp_addumpdevice @devtype = N'disk',
                     @logicalname = N'<Device_Name, sysname, Device_Name>',
                     @physicalname = N'<Physical_Name, nvarchar(260), C:\Backup\Device_Name.bak>';
GO
`);
add('backup-drop-device', 'Backup', 'Drop Backup Device', T`
EXEC sp_dropdevice @logicalname = N'<Device_Name, sysname, Device_Name>';
GO
`);
add('backup-history', 'Backup', 'Backup History', T`
SELECT TOP (<Top_Rows, int, 50>)
       bs.database_name, bs.type, bs.backup_start_date, bs.backup_finish_date, bs.backup_size, bs.name,
       bmf.physical_device_name
FROM msdb.dbo.backupset AS bs
JOIN msdb.dbo.backupmediafamily AS bmf ON bmf.media_set_id = bs.media_set_id
WHERE bs.database_name = N'<Database_Name, sysname, Database_Name>'
ORDER BY bs.backup_start_date DESC;
GO
`);

// ---------------------------------------------------------------------------------------------
// Restore
// ---------------------------------------------------------------------------------------------
add('restore-database', 'Restore', 'Restore Database', T`
RESTORE DATABASE <Database_Name, sysname, Database_Name>
FROM DISK = N'<Backup_Path, nvarchar(260), C:\Backup\Database_Name.bak>'
WITH FILE = <File_Number, int, 1>, REPLACE, RECOVERY, STATS = 10;
GO
`);
add('restore-database-move', 'Restore', 'Restore Database With Move', T`
RESTORE DATABASE <Database_Name, sysname, Database_Name>
FROM DISK = N'<Backup_Path, nvarchar(260), C:\Backup\Database_Name.bak>'
WITH MOVE N'<Data_Logical_Name, sysname, Database_Name>' TO N'<Data_File_Path, nvarchar(260), C:\Data\Database_Name.mdf>',
     MOVE N'<Log_Logical_Name, sysname, Database_Name_log>' TO N'<Log_File_Path, nvarchar(260), C:\Data\Database_Name_log.ldf>',
     REPLACE, RECOVERY, STATS = 10;
GO
`);
add('restore-database-norecovery', 'Restore', 'Restore Database NoRecovery', T`
RESTORE DATABASE <Database_Name, sysname, Database_Name>
FROM DISK = N'<Backup_Path, nvarchar(260), C:\Backup\Database_Name.bak>'
WITH NORECOVERY, REPLACE, STATS = 10;
GO
`);
add('restore-log', 'Restore', 'Restore Log', T`
RESTORE LOG <Database_Name, sysname, Database_Name>
FROM DISK = N'<Backup_Path, nvarchar(260), C:\Backup\Database_Name_log.trn>'
WITH RECOVERY, STATS = 10;
GO
`);
add('restore-headeronly', 'Restore', 'Restore HeaderOnly', T`
RESTORE HEADERONLY FROM DISK = N'<Backup_Path, nvarchar(260), C:\Backup\Database_Name.bak>';
GO
`);
add('restore-filelistonly', 'Restore', 'Restore FileListOnly', T`
RESTORE FILELISTONLY FROM DISK = N'<Backup_Path, nvarchar(260), C:\Backup\Database_Name.bak>';
GO
`);
add('restore-verifyonly', 'Restore', 'Restore VerifyOnly', T`
RESTORE VERIFYONLY FROM DISK = N'<Backup_Path, nvarchar(260), C:\Backup\Database_Name.bak>';
GO
`);
add('restore-history', 'Restore', 'Restore History', T`
SELECT TOP (<Top_Rows, int, 50>) restore_date, destination_database_name, user_name, backup_set_id, restore_type
FROM msdb.dbo.restorehistory
ORDER BY restore_date DESC;
GO
`);

// ---------------------------------------------------------------------------------------------
// Database
// ---------------------------------------------------------------------------------------------
add('database', 'Database', 'Create Database', T`
${H()}
USE master;
GO
CREATE DATABASE <Database_Name, sysname, Database_Name>
ON PRIMARY
(
    NAME = N'<Database_Name, sysname, Database_Name>',
    FILENAME = N'<Data_File_Path, nvarchar(260), C:\Data\Database_Name.mdf>',
    SIZE = <Data_Size_MB, int, 8>MB,
    FILEGROWTH = <Data_Growth_MB, int, 64>MB
)
LOG ON
(
    NAME = N'<Database_Name, sysname, Database_Name>_log',
    FILENAME = N'<Log_File_Path, nvarchar(260), C:\Data\Database_Name_log.ldf>',
    SIZE = <Log_Size_MB, int, 8>MB,
    FILEGROWTH = <Log_Growth_MB, int, 64>MB
);
GO
`);
add('database-simple', 'Database', 'Create Database (Default Files)', T`
CREATE DATABASE <Database_Name, sysname, Database_Name>;
GO
`);
add('database-attach', 'Database', 'Attach Database', T`
CREATE DATABASE <Database_Name, sysname, Database_Name>
ON (FILENAME = N'<Data_File_Path, nvarchar(260), C:\Data\Database_Name.mdf>'),
   (FILENAME = N'<Log_File_Path, nvarchar(260), C:\Data\Database_Name_log.ldf>')
FOR ATTACH;
GO
`);
add('database-detach', 'Database', 'Detach Database (Take Offline)', T`
-- O casSQL não executa sp_detach_db: coloque o banco offline e copie/mova os arquivos.
ALTER DATABASE <Database_Name, sysname, Database_Name> SET OFFLINE WITH ROLLBACK IMMEDIATE;
GO
`, 'O casSQL não suporta sp_detach_db; este modelo usa ALTER DATABASE ... SET OFFLINE.');
add('database-drop', 'Database', 'Drop Database', T`
USE master;
GO
DROP DATABASE <Database_Name, sysname, Database_Name>;
GO
`);
add('database-recovery', 'Database', 'Alter Database Recovery Model', T`
ALTER DATABASE <Database_Name, sysname, Database_Name> SET RECOVERY <Recovery_Model, sysname, FULL>;
GO
`);
add('database-compatibility', 'Database', 'Alter Database Compatibility Level', T`
ALTER DATABASE <Database_Name, sysname, Database_Name> SET COMPATIBILITY_LEVEL = <Compatibility_Level, int, 150>;
GO
`);
add('database-read-only', 'Database', 'Alter Database Read Only / Read Write', T`
ALTER DATABASE <Database_Name, sysname, Database_Name> SET <Access_Mode, sysname, READ_ONLY>;  -- READ_ONLY | READ_WRITE
GO
`);
add('database-user-access', 'Database', 'Alter Database Single User / Multi User', T`
ALTER DATABASE <Database_Name, sysname, Database_Name> SET <User_Access, sysname, SINGLE_USER> WITH ROLLBACK IMMEDIATE;  -- SINGLE_USER | MULTI_USER
GO
`);
add('database-offline', 'Database', 'Take Database Offline', T`
ALTER DATABASE <Database_Name, sysname, Database_Name> SET OFFLINE WITH ROLLBACK IMMEDIATE;
GO
`);
add('database-online', 'Database', 'Bring Database Online', T`
ALTER DATABASE <Database_Name, sysname, Database_Name> SET ONLINE;
GO
`);
add('database-checkdb', 'Database', 'DBCC CheckDB', T`
DBCC CHECKDB (N'<Database_Name, sysname, Database_Name>') WITH NO_INFOMSGS;
GO
`);
add('database-shrink', 'Database', 'DBCC Shrink Database', T`
DBCC SHRINKDATABASE (N'<Database_Name, sysname, Database_Name>', <Free_Percent, int, 10>);
GO
`);
add('database-shrinkfile', 'Database', 'DBCC Shrink File', T`
USE <Database_Name, sysname, Database_Name>;
GO
DBCC SHRINKFILE (N'<Logical_File_Name, sysname, Database_Name_log>', <Target_Size_MB, int, 1>);
GO
`);
add('database-files', 'Database', 'List Database Files', T`
SELECT DB_NAME(database_id) AS banco, file_id, name, physical_name, type_desc, size * 8 / 1024 AS tamanho_mb
FROM sys.master_files
ORDER BY database_id, file_id;
GO
`);
add('database-list', 'Database', 'List Databases', T`
SELECT name, database_id, state_desc, recovery_model_desc, compatibility_level, create_date
FROM sys.databases
ORDER BY name;
GO
`);

// ---------------------------------------------------------------------------------------------
// Database Trigger
// ---------------------------------------------------------------------------------------------
add('trigger-ddl', 'Database Trigger', 'Create Database DDL Trigger', T`
${H()}
CREATE TRIGGER <Trigger_Name, sysname, Trigger_Name>
ON DATABASE
FOR <DDL_Event, sysname, CREATE_TABLE>
AS
BEGIN
    SET NOCOUNT ON;
    PRINT N'Evento DDL capturado: ' + CONVERT(NVARCHAR(MAX), EVENTDATA());
END;
GO
`, 'Gatilhos DDL de banco dependem de suporte do casSQL; se o servidor recusar, use gatilhos DML.');
add('trigger-ddl-audit', 'Database Trigger', 'Create Database DDL Trigger (Block Drop Table)', T`
CREATE TRIGGER <Trigger_Name, sysname, TR_Bloqueia_DropTable>
ON DATABASE
FOR DROP_TABLE
AS
BEGIN
    RAISERROR (N'<Message, nvarchar(200), Não é permitido excluir tabelas neste banco.>', 16, 1);
    ROLLBACK;
END;
GO
`, 'Gatilhos DDL de banco dependem de suporte do casSQL; se o servidor recusar, use gatilhos DML.');
add('trigger-ddl-disable', 'Database Trigger', 'Disable / Enable Database Trigger', T`
DISABLE TRIGGER <Trigger_Name, sysname, Trigger_Name> ON DATABASE;
GO
ENABLE TRIGGER <Trigger_Name, sysname, Trigger_Name> ON DATABASE;
GO
`);
add('trigger-ddl-drop', 'Database Trigger', 'Drop Database DDL Trigger', T`
DROP TRIGGER <Trigger_Name, sysname, Trigger_Name> ON DATABASE;
GO
`);

// ---------------------------------------------------------------------------------------------
// Function
// ---------------------------------------------------------------------------------------------
add('function-scalar', 'Function', 'Create Scalar Function (New Menu)', T`
${H()}
CREATE FUNCTION <Schema_Name, sysname, dbo>.<Function_Name, sysname, Function_Name>
(
    <@Param1, sysname, @p1> <Datatype_For_Param1, , int>
)
RETURNS <Function_Data_Type, ,int>
AS
BEGIN
    DECLARE <@ResultVar, sysname, @Result> <Function_Data_Type, ,int>;

    SELECT <@ResultVar, sysname, @Result> = <@Param1, sysname, @p1>;

    RETURN <@ResultVar, sysname, @Result>;
END;
GO
`);
add('function-inline', 'Function', 'Create Inline Table-Valued Function (New Menu)', T`
${H()}
CREATE FUNCTION <Schema_Name, sysname, dbo>.<Function_Name, sysname, Function_Name>
(
    <@Param1, sysname, @p1> <Datatype_For_Param1, , int>
)
RETURNS TABLE
AS
RETURN
(
    SELECT <@Param1, sysname, @p1> AS Coluna1
);
GO
`);
add('function-table', 'Function', 'Create Multi-Statement Table-Valued Function (New Menu)', T`
${H()}
CREATE FUNCTION <Schema_Name, sysname, dbo>.<Function_Name, sysname, Function_Name>
(
    <@Param1, sysname, @p1> <Datatype_For_Param1, , int>
)
RETURNS @<Table_Variable, sysname, Resultado> TABLE
(
    <Column1, sysname, Coluna1> <Datatype_For_Column1, , int>,
    <Column2, sysname, Coluna2> <Datatype_For_Column2, , nvarchar(100)>
)
AS
BEGIN
    INSERT INTO @<Table_Variable, sysname, Resultado> (<Column1, sysname, Coluna1>, <Column2, sysname, Coluna2>)
    SELECT <@Param1, sysname, @p1>, N'valor';

    RETURN;
END;
GO
`);
add('function-alter', 'Function', 'Alter Function', T`
ALTER FUNCTION <Schema_Name, sysname, dbo>.<Function_Name, sysname, Function_Name>
(
    <@Param1, sysname, @p1> <Datatype_For_Param1, , int>
)
RETURNS <Function_Data_Type, ,int>
AS
BEGIN
    RETURN <@Param1, sysname, @p1>;
END;
GO
`);
add('function-drop', 'Function', 'Drop Function', T`
IF OBJECT_ID(N'<Schema_Name, sysname, dbo>.<Function_Name, sysname, Function_Name>') IS NOT NULL
    DROP FUNCTION <Schema_Name, sysname, dbo>.<Function_Name, sysname, Function_Name>;
GO
`);
add('function-select-scalar', 'Function', 'Select From Function', T`
SELECT <Schema_Name, sysname, dbo>.<Function_Name, sysname, Function_Name>(<Argument, , 1>) AS Resultado;
GO
`);
add('function-select-table', 'Function', 'Select From Table-Valued Function', T`
SELECT * FROM <Schema_Name, sysname, dbo>.<Function_Name, sysname, Function_Name>(<Argument, , 1>);
GO
`);

// ---------------------------------------------------------------------------------------------
// Index
// ---------------------------------------------------------------------------------------------
add('index', 'Index', 'Create Index Basic', T`
CREATE NONCLUSTERED INDEX <Index_Name, sysname, IX_Index_Name>
ON <Schema_Name, sysname, dbo>.<Table_Name, sysname, Table_Name> (<Column_Name, sysname, Column_Name> ASC);
GO
`);
add('index-unique', 'Index', 'Create Unique Index', T`
CREATE UNIQUE NONCLUSTERED INDEX <Index_Name, sysname, UX_Index_Name>
ON <Schema_Name, sysname, dbo>.<Table_Name, sysname, Table_Name> (<Column_Name, sysname, Column_Name> ASC);
GO
`);
add('index-clustered', 'Index', 'Create Clustered Index', T`
CREATE CLUSTERED INDEX <Index_Name, sysname, CIX_Index_Name>
ON <Schema_Name, sysname, dbo>.<Table_Name, sysname, Table_Name> (<Column_Name, sysname, Column_Name> ASC);
GO
`);
add('index-included', 'Index', 'Create Index With Included Columns', T`
CREATE NONCLUSTERED INDEX <Index_Name, sysname, IX_Index_Name>
ON <Schema_Name, sysname, dbo>.<Table_Name, sysname, Table_Name> (<Key_Column, sysname, Key_Column> ASC)
INCLUDE (<Included_Column1, sysname, Included_Column1>, <Included_Column2, sysname, Included_Column2>);
GO
`);
add('index-filtered', 'Index', 'Create Filtered Index', T`
CREATE NONCLUSTERED INDEX <Index_Name, sysname, IX_Index_Name>
ON <Schema_Name, sysname, dbo>.<Table_Name, sysname, Table_Name> (<Column_Name, sysname, Column_Name> ASC)
WHERE <Filter_Column, sysname, Filter_Column> IS NOT NULL;
GO
`);
add('index-composite', 'Index', 'Create Composite Index', T`
CREATE NONCLUSTERED INDEX <Index_Name, sysname, IX_Index_Name>
ON <Schema_Name, sysname, dbo>.<Table_Name, sysname, Table_Name>
(
    <Column1, sysname, Column1> ASC,
    <Column2, sysname, Column2> DESC
);
GO
`);
add('index-rebuild', 'Index', 'Rebuild Index', T`
ALTER INDEX <Index_Name, sysname, Index_Name> ON <Schema_Name, sysname, dbo>.<Table_Name, sysname, Table_Name> REBUILD;
GO
`);
add('index-rebuild-all', 'Index', 'Rebuild All Indexes On Table', T`
ALTER INDEX ALL ON <Schema_Name, sysname, dbo>.<Table_Name, sysname, Table_Name> REBUILD;
GO
`);
add('index-reorganize', 'Index', 'Reorganize Index', T`
ALTER INDEX <Index_Name, sysname, Index_Name> ON <Schema_Name, sysname, dbo>.<Table_Name, sysname, Table_Name> REORGANIZE;
GO
`);
add('index-disable', 'Index', 'Disable Index', T`
ALTER INDEX <Index_Name, sysname, Index_Name> ON <Schema_Name, sysname, dbo>.<Table_Name, sysname, Table_Name> DISABLE;
GO
`);
add('index-drop', 'Index', 'Drop Index', T`
DROP INDEX <Index_Name, sysname, Index_Name> ON <Schema_Name, sysname, dbo>.<Table_Name, sysname, Table_Name>;
GO
`);
add('index-list', 'Index', 'List Indexes Of Table', T`
SELECT i.name AS indice, i.type_desc, i.is_unique, i.is_primary_key,
       STRING_AGG(c.name, N', ') WITHIN GROUP (ORDER BY ic.key_ordinal) AS colunas
FROM sys.indexes AS i
JOIN sys.index_columns AS ic ON ic.object_id = i.object_id AND ic.index_id = i.index_id
JOIN sys.columns AS c ON c.object_id = ic.object_id AND c.column_id = ic.column_id
WHERE i.object_id = OBJECT_ID(N'<Schema_Name, sysname, dbo>.<Table_Name, sysname, Table_Name>')
GROUP BY i.name, i.type_desc, i.is_unique, i.is_primary_key;
GO
`);

// ---------------------------------------------------------------------------------------------
// Linked Server / Credential / Extended Property
// ---------------------------------------------------------------------------------------------
add('linked-server', 'Linked Server', 'Add Linked Server', T`
EXEC sp_addlinkedserver @server = N'<Linked_Server_Name, sysname, Servidor_Remoto>',
                        @srvproduct = N'',
                        @provider = N'SQLNCLI',
                        @datasrc = N'<Data_Source, nvarchar(255), host,1433>';
GO
`, 'O suporte a servidores vinculados depende do casSQL; o servidor informa se o procedimento não é suportado.');
add('linked-server-login', 'Linked Server', 'Add Linked Server Login', T`
EXEC sp_addlinkedsrvlogin @rmtsrvname = N'<Linked_Server_Name, sysname, Servidor_Remoto>',
                          @useself = N'False',
                          @locallogin = NULL,
                          @rmtuser = N'<Remote_User, sysname, usuario>',
                          @rmtpassword = N'<Remote_Password, nvarchar(128), Senha#2026>';
GO
`, 'O suporte a servidores vinculados depende do casSQL; o servidor informa se o procedimento não é suportado.');
add('linked-server-query', 'Linked Server', 'Query Linked Server (Four-Part Name)', T`
SELECT * FROM [<Linked_Server_Name, sysname, Servidor_Remoto>].[<Database_Name, sysname, Database_Name>].[<Schema_Name, sysname, dbo>].[<Table_Name, sysname, Table_Name>];
GO
`);
add('linked-server-drop', 'Linked Server', 'Drop Linked Server', T`
EXEC sp_dropserver @server = N'<Linked_Server_Name, sysname, Servidor_Remoto>', @droplogins = 'droplogins';
GO
`);
add('linked-server-list', 'Linked Server', 'List Linked Servers', T`
SELECT server_id, name, product, provider, data_source, is_linked FROM sys.servers;
GO
`);
add('credential', 'Credential', 'Create Credential', T`
CREATE CREDENTIAL <Credential_Name, sysname, Credencial>
WITH IDENTITY = N'<Identity_Name, nvarchar(128), usuario>',
     SECRET = N'<Secret, nvarchar(128), Senha#2026>';
GO
`);
add('credential-drop', 'Credential', 'Drop Credential', T`
DROP CREDENTIAL <Credential_Name, sysname, Credencial>;
GO
`);
add('credential-list', 'Credential', 'List Credentials', T`
SELECT credential_id, name, credential_identity, create_date FROM sys.credentials;
GO
`);
add('extended-property-add', 'Extended Property', 'Add Extended Property To Table', T`
EXEC sys.sp_addextendedproperty @name = N'<Property_Name, sysname, MS_Description>',
                                @value = N'<Property_Value, sql_variant, Descrição da tabela>',
                                @level0type = N'SCHEMA', @level0name = N'<Schema_Name, sysname, dbo>',
                                @level1type = N'TABLE',  @level1name = N'<Table_Name, sysname, Table_Name>';
GO
`);
add('extended-property-add-column', 'Extended Property', 'Add Extended Property To Column', T`
EXEC sys.sp_addextendedproperty @name = N'<Property_Name, sysname, MS_Description>',
                                @value = N'<Property_Value, sql_variant, Descrição da coluna>',
                                @level0type = N'SCHEMA', @level0name = N'<Schema_Name, sysname, dbo>',
                                @level1type = N'TABLE',  @level1name = N'<Table_Name, sysname, Table_Name>',
                                @level2type = N'COLUMN', @level2name = N'<Column_Name, sysname, Column_Name>';
GO
`);
add('extended-property-update', 'Extended Property', 'Update Extended Property', T`
EXEC sys.sp_updateextendedproperty @name = N'<Property_Name, sysname, MS_Description>',
                                   @value = N'<Property_Value, sql_variant, Nova descrição>',
                                   @level0type = N'SCHEMA', @level0name = N'<Schema_Name, sysname, dbo>',
                                   @level1type = N'TABLE',  @level1name = N'<Table_Name, sysname, Table_Name>';
GO
`);
add('extended-property-drop', 'Extended Property', 'Drop Extended Property', T`
EXEC sys.sp_dropextendedproperty @name = N'<Property_Name, sysname, MS_Description>',
                                 @level0type = N'SCHEMA', @level0name = N'<Schema_Name, sysname, dbo>',
                                 @level1type = N'TABLE',  @level1name = N'<Table_Name, sysname, Table_Name>';
GO
`);
add('extended-property-list', 'Extended Property', 'List Extended Properties', T`
SELECT class_desc, major_id, minor_id, name, CAST(value AS NVARCHAR(4000)) AS value
FROM sys.extended_properties
ORDER BY class_desc, major_id, minor_id;
GO
`);

// ---------------------------------------------------------------------------------------------
// Login / User / Role / Schema
// ---------------------------------------------------------------------------------------------
add('login', 'Login', 'Create SQL Login', T`
CREATE LOGIN <Login_Name, sysname, Login_Name> WITH PASSWORD = N'<Password, sysname, Senha#2026>', CHECK_POLICY = OFF;
GO
`);
add('login-default-db', 'Login', 'Create SQL Login With Default Database', T`
CREATE LOGIN <Login_Name, sysname, Login_Name>
WITH PASSWORD = N'<Password, sysname, Senha#2026>',
     DEFAULT_DATABASE = <Default_Database, sysname, master>,
     CHECK_POLICY = OFF;
GO
`);
add('login-alter-password', 'Login', 'Alter Login Password', T`
ALTER LOGIN <Login_Name, sysname, Login_Name> WITH PASSWORD = N'<New_Password, sysname, NovaSenha#2026>';
GO
`);
add('login-disable', 'Login', 'Disable / Enable Login', T`
ALTER LOGIN <Login_Name, sysname, Login_Name> DISABLE;
GO
ALTER LOGIN <Login_Name, sysname, Login_Name> ENABLE;
GO
`);
add('login-server-role', 'Login', 'Add Login To Server Role', T`
ALTER SERVER ROLE <Server_Role, sysname, sysadmin> ADD MEMBER <Login_Name, sysname, Login_Name>;
GO
`);
add('login-drop', 'Login', 'Drop Login', T`
DROP LOGIN <Login_Name, sysname, Login_Name>;
GO
`);
add('login-list', 'Login', 'List Logins', T`
SELECT name, type_desc, is_disabled, create_date, default_database_name FROM sys.server_principals
WHERE type IN ('S', 'U', 'G') ORDER BY name;
GO
`);
add('user', 'User', 'Create Database User (From Login)', T`
USE <Database_Name, sysname, Database_Name>;
GO
CREATE USER <User_Name, sysname, User_Name> FOR LOGIN <Login_Name, sysname, Login_Name> WITH DEFAULT_SCHEMA = <Default_Schema, sysname, dbo>;
GO
`);
add('user-without-login', 'User', 'Create Database User Without Login', T`
CREATE USER <User_Name, sysname, User_Name> WITHOUT LOGIN WITH DEFAULT_SCHEMA = <Default_Schema, sysname, dbo>;
GO
`);
add('user-alter', 'User', 'Alter User', T`
ALTER USER <User_Name, sysname, User_Name> WITH DEFAULT_SCHEMA = <Default_Schema, sysname, dbo>;
GO
`);
add('user-drop', 'User', 'Drop User', T`
DROP USER <User_Name, sysname, User_Name>;
GO
`);
add('user-grant', 'User', 'Grant Permission To User', T`
GRANT <Permission, , SELECT> ON <Schema_Name, sysname, dbo>.<Object_Name, sysname, Table_Name> TO <User_Name, sysname, User_Name>;
GO
`);
add('user-deny-revoke', 'User', 'Deny / Revoke Permission', T`
DENY <Permission, , DELETE> ON <Schema_Name, sysname, dbo>.<Object_Name, sysname, Table_Name> TO <User_Name, sysname, User_Name>;
GO
REVOKE <Permission, , DELETE> ON <Schema_Name, sysname, dbo>.<Object_Name, sysname, Table_Name> FROM <User_Name, sysname, User_Name>;
GO
`);
add('role', 'Role', 'Create Database Role', T`
CREATE ROLE <Role_Name, sysname, Role_Name> AUTHORIZATION <Owner_Name, sysname, dbo>;
GO
`);
add('role-add-member', 'Role', 'Add Member To Database Role', T`
ALTER ROLE <Role_Name, sysname, db_datareader> ADD MEMBER <User_Name, sysname, User_Name>;
GO
`);
add('role-drop-member', 'Role', 'Drop Member From Database Role', T`
ALTER ROLE <Role_Name, sysname, db_datareader> DROP MEMBER <User_Name, sysname, User_Name>;
GO
`);
add('role-drop', 'Role', 'Drop Database Role', T`
DROP ROLE <Role_Name, sysname, Role_Name>;
GO
`);
add('role-list-members', 'Role', 'List Role Members', T`
SELECT r.name AS papel, m.name AS membro
FROM sys.database_role_members AS rm
JOIN sys.database_principals AS r ON r.principal_id = rm.role_principal_id
JOIN sys.database_principals AS m ON m.principal_id = rm.member_principal_id
ORDER BY r.name, m.name;
GO
`);
add('schema', 'Schema', 'Create Schema', T`
CREATE SCHEMA <Schema_Name, sysname, Schema_Name> AUTHORIZATION <Owner_Name, sysname, dbo>;
GO
`);
add('schema-transfer', 'Schema', 'Transfer Object To Schema', T`
ALTER SCHEMA <Target_Schema, sysname, NovoSchema> TRANSFER <Source_Schema, sysname, dbo>.<Object_Name, sysname, Table_Name>;
GO
`);
add('schema-drop', 'Schema', 'Drop Schema', T`
DROP SCHEMA <Schema_Name, sysname, Schema_Name>;
GO
`);

// ---------------------------------------------------------------------------------------------
// Recursive Queries
// ---------------------------------------------------------------------------------------------
add('recursive-hierarchy', 'Recursive Queries', 'Recursive CTE (Hierarchy)', T`
WITH Hierarquia AS
(
    -- âncora: itens raiz
    SELECT <Id_Column, sysname, Id>, <Parent_Column, sysname, ParentId>, <Name_Column, sysname, Nome>, 0 AS Nivel,
           CAST(<Name_Column, sysname, Nome> AS NVARCHAR(MAX)) AS Caminho
    FROM <Schema_Name, sysname, dbo>.<Table_Name, sysname, Table_Name>
    WHERE <Parent_Column, sysname, ParentId> IS NULL

    UNION ALL

    -- parte recursiva
    SELECT t.<Id_Column, sysname, Id>, t.<Parent_Column, sysname, ParentId>, t.<Name_Column, sysname, Nome>, h.Nivel + 1,
           h.Caminho + N' > ' + t.<Name_Column, sysname, Nome>
    FROM <Schema_Name, sysname, dbo>.<Table_Name, sysname, Table_Name> AS t
    JOIN Hierarquia AS h ON t.<Parent_Column, sysname, ParentId> = h.<Id_Column, sysname, Id>
)
SELECT * FROM Hierarquia ORDER BY Caminho
OPTION (MAXRECURSION <Max_Recursion, int, 100>);
GO
`);
add('recursive-numbers', 'Recursive Queries', 'Recursive CTE (Number Series)', T`
WITH Numeros AS
(
    SELECT <Start_Value, int, 1> AS n
    UNION ALL
    SELECT n + <Step, int, 1> FROM Numeros WHERE n + <Step, int, 1> <= <End_Value, int, 100>
)
SELECT n FROM Numeros OPTION (MAXRECURSION 0);
GO
`);
add('recursive-dates', 'Recursive Queries', 'Recursive CTE (Date Series)', T`
DECLARE @inicio DATE = '<Start_Date, date, 2026-01-01>', @fim DATE = '<End_Date, date, 2026-01-31>';
WITH Datas AS
(
    SELECT @inicio AS dia
    UNION ALL
    SELECT DATEADD(DAY, 1, dia) FROM Datas WHERE dia < @fim
)
SELECT dia FROM Datas OPTION (MAXRECURSION 0);
GO
`);
add('cte-simple', 'Recursive Queries', 'Common Table Expression (CTE)', T`
WITH <CTE_Name, sysname, Cte> AS
(
    SELECT <Column_List, , *>
    FROM <Schema_Name, sysname, dbo>.<Table_Name, sysname, Table_Name>
    WHERE <Where_Column, sysname, Where_Column> IS NOT NULL
)
SELECT * FROM <CTE_Name, sysname, Cte>;
GO
`);

// ---------------------------------------------------------------------------------------------
// Sequence / Statistics
// ---------------------------------------------------------------------------------------------
add('sequence', 'Sequence', 'Create Sequence', T`
CREATE SEQUENCE <Schema_Name, sysname, dbo>.<Sequence_Name, sysname, Sequence_Name>
    AS <Data_Type, , int>
    START WITH <Start_Value, int, 1>
    INCREMENT BY <Increment, int, 1>
    MINVALUE <Min_Value, int, 1>
    MAXVALUE <Max_Value, int, 2147483647>
    NO CYCLE
    CACHE <Cache_Size, int, 10>;
GO
`);
add('sequence-next', 'Sequence', 'Next Value For Sequence', T`
SELECT NEXT VALUE FOR <Schema_Name, sysname, dbo>.<Sequence_Name, sysname, Sequence_Name> AS Proximo;
GO
`);
add('sequence-default', 'Sequence', 'Sequence As Column Default', T`
ALTER TABLE <Schema_Name, sysname, dbo>.<Table_Name, sysname, Table_Name>
    ADD CONSTRAINT <Constraint_Name, sysname, DF_Table_Name_Id> DEFAULT (NEXT VALUE FOR <Schema_Name, sysname, dbo>.<Sequence_Name, sysname, Sequence_Name>) FOR <Column_Name, sysname, Id>;
GO
`);
add('sequence-alter', 'Sequence', 'Alter Sequence (Restart)', T`
ALTER SEQUENCE <Schema_Name, sysname, dbo>.<Sequence_Name, sysname, Sequence_Name> RESTART WITH <Restart_Value, int, 1>;
GO
`);
add('sequence-drop', 'Sequence', 'Drop Sequence', T`
DROP SEQUENCE <Schema_Name, sysname, dbo>.<Sequence_Name, sysname, Sequence_Name>;
GO
`);
add('statistics', 'Statistics', 'Create Statistics', T`
CREATE STATISTICS <Statistics_Name, sysname, ST_Statistics_Name>
ON <Schema_Name, sysname, dbo>.<Table_Name, sysname, Table_Name> (<Column_Name, sysname, Column_Name>);
GO
`, 'O casSQL aceita CREATE/UPDATE STATISTICS, mas não mantém estatísticas de histograma.');
add('statistics-update', 'Statistics', 'Update Statistics', T`
UPDATE STATISTICS <Schema_Name, sysname, dbo>.<Table_Name, sysname, Table_Name>;
GO
`);
add('statistics-drop', 'Statistics', 'Drop Statistics', T`
DROP STATISTICS <Schema_Name, sysname, dbo>.<Table_Name, sysname, Table_Name>.<Statistics_Name, sysname, ST_Statistics_Name>;
GO
`);
add('statistics-list', 'Statistics', 'List Statistics', T`
SELECT OBJECT_NAME(object_id) AS tabela, name, stats_id, auto_created, user_created FROM sys.stats ORDER BY 1, 2;
GO
`);

// ---------------------------------------------------------------------------------------------
// SQL Server Agent
// ---------------------------------------------------------------------------------------------
add('agent-job', 'SQL Server Agent', 'Create Job', T`
USE msdb;
GO
EXEC dbo.sp_add_job @job_name = N'<Job_Name, sysname, Job_Name>',
                    @enabled = 1,
                    @description = N'<Description, nvarchar(512), >',
                    @owner_login_name = N'<Owner_Login, sysname, sa>';
EXEC dbo.sp_add_jobstep @job_name = N'<Job_Name, sysname, Job_Name>',
                        @step_name = N'<Step_Name, sysname, Passo 1>',
                        @subsystem = N'TSQL',
                        @command = N'<Command, nvarchar(max), SELECT 1;>',
                        @database_name = N'<Database_Name, sysname, master>';
EXEC dbo.sp_add_jobserver @job_name = N'<Job_Name, sysname, Job_Name>', @server_name = N'(local)';
GO
`);
add('agent-schedule', 'SQL Server Agent', 'Create Schedule And Attach To Job', T`
USE msdb;
GO
EXEC dbo.sp_add_schedule @schedule_name = N'<Schedule_Name, sysname, Diário 02:00>',
                         @freq_type = 4,              -- 4 = diário
                         @freq_interval = 1,
                         @active_start_time = <Start_Time, int, 020000>;  -- HHMMSS
EXEC dbo.sp_attach_schedule @job_name = N'<Job_Name, sysname, Job_Name>', @schedule_name = N'<Schedule_Name, sysname, Diário 02:00>';
GO
`);
add('agent-start-job', 'SQL Server Agent', 'Start Job', T`
EXEC msdb.dbo.sp_start_job @job_name = N'<Job_Name, sysname, Job_Name>';
GO
`);
add('agent-stop-job', 'SQL Server Agent', 'Stop Job', T`
EXEC msdb.dbo.sp_stop_job @job_name = N'<Job_Name, sysname, Job_Name>';
GO
`);
add('agent-update-job', 'SQL Server Agent', 'Enable / Disable Job', T`
EXEC msdb.dbo.sp_update_job @job_name = N'<Job_Name, sysname, Job_Name>', @enabled = <Enabled, int, 0>;
GO
`);
add('agent-delete-job', 'SQL Server Agent', 'Delete Job', T`
EXEC msdb.dbo.sp_delete_job @job_name = N'<Job_Name, sysname, Job_Name>';
GO
`);
add('agent-job-history', 'SQL Server Agent', 'Job History', T`
EXEC msdb.dbo.sp_help_jobhistory @job_name = N'<Job_Name, sysname, Job_Name>', @mode = N'FULL';
GO
`);
add('agent-job-list', 'SQL Server Agent', 'List Jobs', T`
SELECT j.name, j.enabled, j.date_created, j.date_modified
FROM msdb.dbo.sysjobs AS j
ORDER BY j.name;
GO
`);
add('agent-operator', 'SQL Server Agent', 'Create Operator', T`
EXEC msdb.dbo.sp_add_operator @name = N'<Operator_Name, sysname, Operador>',
                              @enabled = 1,
                              @email_address = N'<Email, nvarchar(100), operador@exemplo.com>';
GO
`);
add('agent-alert', 'SQL Server Agent', 'Create Alert', T`
EXEC msdb.dbo.sp_add_alert @name = N'<Alert_Name, sysname, Alerta>',
                           @message_id = 0,
                           @severity = <Severity, int, 17>,
                           @enabled = 1;
GO
`);
add('agent-notification', 'SQL Server Agent', 'Add Alert Notification', T`
EXEC msdb.dbo.sp_add_notification @alert_name = N'<Alert_Name, sysname, Alerta>',
                                  @operator_name = N'<Operator_Name, sysname, Operador>',
                                  @notification_method = 1;  -- 1 = e-mail
GO
`);
add('agent-purge-history', 'SQL Server Agent', 'Purge Job History', T`
EXEC msdb.dbo.sp_purge_jobhistory @job_name = N'<Job_Name, sysname, Job_Name>';
GO
`);

// ---------------------------------------------------------------------------------------------
// Stored Procedure
// ---------------------------------------------------------------------------------------------
add('procedure', 'Stored Procedure', 'Create Stored Procedure (New Menu)', T`
${H()}
CREATE PROCEDURE <Schema_Name, sysname, dbo>.<Procedure_Name, sysname, Procedure_Name>
    -- Parâmetros
    <@Param1, sysname, @p1> <Datatype_For_Param1, , int> = <Default_Value_For_Param1, , 0>,
    <@Param2, sysname, @p2> <Datatype_For_Param2, , int> = <Default_Value_For_Param2, , 0>
AS
BEGIN
    -- Evita conjuntos de resultados extras que interferem em SELECT.
    SET NOCOUNT ON;

    SELECT <@Param1, sysname, @p1>, <@Param2, sysname, @p2>;
END;
GO
`);
add('procedure-output', 'Stored Procedure', 'Create Stored Procedure With OUTPUT Parameter', T`
CREATE PROCEDURE <Schema_Name, sysname, dbo>.<Procedure_Name, sysname, Procedure_Name>
    @<Input_Param, sysname, Entrada> <Input_Type, , int>,
    @<Output_Param, sysname, Saida> <Output_Type, , int> OUTPUT
AS
BEGIN
    SET NOCOUNT ON;
    SET @<Output_Param, sysname, Saida> = @<Input_Param, sysname, Entrada> * 2;
END;
GO
`);
add('procedure-try-catch', 'Stored Procedure', 'Create Stored Procedure With TRY/CATCH And Transaction', T`
CREATE PROCEDURE <Schema_Name, sysname, dbo>.<Procedure_Name, sysname, Procedure_Name>
AS
BEGIN
    SET NOCOUNT ON;
    BEGIN TRY
        BEGIN TRANSACTION;

        -- Instruções aqui

        COMMIT TRANSACTION;
    END TRY
    BEGIN CATCH
        IF @@TRANCOUNT > 0 ROLLBACK TRANSACTION;
        THROW;
    END CATCH;
END;
GO
`);
add('procedure-alter', 'Stored Procedure', 'Alter Stored Procedure', T`
ALTER PROCEDURE <Schema_Name, sysname, dbo>.<Procedure_Name, sysname, Procedure_Name>
    <@Param1, sysname, @p1> <Datatype_For_Param1, , int> = <Default_Value_For_Param1, , 0>
AS
BEGIN
    SET NOCOUNT ON;
    SELECT <@Param1, sysname, @p1>;
END;
GO
`);
add('procedure-drop', 'Stored Procedure', 'Drop Stored Procedure', T`
IF OBJECT_ID(N'<Schema_Name, sysname, dbo>.<Procedure_Name, sysname, Procedure_Name>', N'P') IS NOT NULL
    DROP PROCEDURE <Schema_Name, sysname, dbo>.<Procedure_Name, sysname, Procedure_Name>;
GO
`);
add('procedure-execute', 'Stored Procedure', 'Execute Stored Procedure', T`
EXEC <Schema_Name, sysname, dbo>.<Procedure_Name, sysname, Procedure_Name> <@Param1, sysname, @p1> = <Value_For_Param1, , 1>;
GO
`);
add('procedure-execute-output', 'Stored Procedure', 'Execute Stored Procedure With OUTPUT', T`
DECLARE @saida <Output_Type, , int>, @retorno int;
EXEC @retorno = <Schema_Name, sysname, dbo>.<Procedure_Name, sysname, Procedure_Name>
     @<Input_Param, sysname, Entrada> = <Input_Value, , 1>,
     @<Output_Param, sysname, Saida> = @saida OUTPUT;
SELECT @saida AS Saida, @retorno AS Retorno;
GO
`);
add('procedure-list', 'Stored Procedure', 'List Stored Procedures', T`
SELECT s.name AS esquema, p.name AS procedimento, p.create_date, p.modify_date
FROM sys.procedures AS p JOIN sys.schemas AS s ON s.schema_id = p.schema_id
ORDER BY s.name, p.name;
GO
`);
add('procedure-text', 'Stored Procedure', 'View Object Definition', T`
SELECT OBJECT_DEFINITION(OBJECT_ID(N'<Schema_Name, sysname, dbo>.<Object_Name, sysname, Procedure_Name>')) AS Definicao;
GO
`);

// ---------------------------------------------------------------------------------------------
// Synonym
// ---------------------------------------------------------------------------------------------
add('synonym', 'Synonym', 'Create Synonym', T`
CREATE SYNONYM <Schema_Name, sysname, dbo>.<Synonym_Name, sysname, Synonym_Name>
FOR <Target_Database, sysname, Database_Name>.<Target_Schema, sysname, dbo>.<Target_Object, sysname, Object_Name>;
GO
`);
add('synonym-drop', 'Synonym', 'Drop Synonym', T`
DROP SYNONYM <Schema_Name, sysname, dbo>.<Synonym_Name, sysname, Synonym_Name>;
GO
`);
add('synonym-list', 'Synonym', 'List Synonyms', T`
SELECT name, base_object_name, create_date FROM sys.synonyms ORDER BY name;
GO
`);

// ---------------------------------------------------------------------------------------------
// Table
// ---------------------------------------------------------------------------------------------
add('table', 'Table', 'Create Table', T`
${H()}
CREATE TABLE <Schema_Name, sysname, dbo>.<Table_Name, sysname, Table_Name>
(
    <Column1_Name, sysname, Id>  <Column1_Datatype, , int> NOT NULL IDENTITY(1, 1),
    <Column2_Name, sysname, Nome> <Column2_Datatype, , nvarchar(100)> NOT NULL,
    <Column3_Name, sysname, CriadoEm> <Column3_Datatype, , datetime2(0)> NOT NULL CONSTRAINT DF_<Table_Name, sysname, Table_Name>_CriadoEm DEFAULT (SYSDATETIME()),
    CONSTRAINT PK_<Table_Name, sysname, Table_Name> PRIMARY KEY CLUSTERED (<Column1_Name, sysname, Id>)
);
GO
`);
add('table-simple', 'Table', 'Create Table (Simple)', T`
CREATE TABLE <Schema_Name, sysname, dbo>.<Table_Name, sysname, Table_Name>
(
    <Column1_Name, sysname, Id> <Column1_Datatype, , int> NOT NULL,
    <Column2_Name, sysname, Nome> <Column2_Datatype, , nvarchar(100)> NULL
);
GO
`);
add('table-fk', 'Table', 'Create Table With Foreign Key', T`
CREATE TABLE <Schema_Name, sysname, dbo>.<Table_Name, sysname, Filha>
(
    Id        int NOT NULL IDENTITY(1, 1) CONSTRAINT PK_<Table_Name, sysname, Filha> PRIMARY KEY,
    <FK_Column, sysname, PaiId> int NOT NULL,
    CONSTRAINT FK_<Table_Name, sysname, Filha>_<Parent_Table, sysname, Pai> FOREIGN KEY (<FK_Column, sysname, PaiId>)
        REFERENCES <Schema_Name, sysname, dbo>.<Parent_Table, sysname, Pai> (<Parent_Column, sysname, Id>) ON DELETE <Delete_Action, , CASCADE>
);
GO
`);
add('table-computed', 'Table', 'Create Table With Computed Column', T`
CREATE TABLE <Schema_Name, sysname, dbo>.<Table_Name, sysname, Table_Name>
(
    Preco      decimal(18, 2) NOT NULL,
    Quantidade int NOT NULL,
    Total      AS (Preco * Quantidade)
);
GO
`);
add('table-add-column', 'Table', 'Add Column', T`
ALTER TABLE <Schema_Name, sysname, dbo>.<Table_Name, sysname, Table_Name>
    ADD <Column_Name, sysname, Column_Name> <Column_Type, , int> <Nullability, , NULL>;
GO
`);
add('table-drop-column', 'Table', 'Drop Column', T`
ALTER TABLE <Schema_Name, sysname, dbo>.<Table_Name, sysname, Table_Name>
    DROP COLUMN <Column_Name, sysname, Column_Name>;
GO
`);
add('table-alter-column', 'Table', 'Alter Column', T`
ALTER TABLE <Schema_Name, sysname, dbo>.<Table_Name, sysname, Table_Name>
    ALTER COLUMN <Column_Name, sysname, Column_Name> <New_Type, , nvarchar(200)> <Nullability, , NOT NULL>;
GO
`);
add('table-rename-column', 'Table', 'Rename Column', T`
EXEC sp_rename N'<Schema_Name, sysname, dbo>.<Table_Name, sysname, Table_Name>.<Old_Column, sysname, Coluna_Antiga>', N'<New_Column, sysname, Coluna_Nova>', N'COLUMN';
GO
`);
add('table-rename', 'Table', 'Rename Table', T`
EXEC sp_rename N'<Schema_Name, sysname, dbo>.<Old_Table, sysname, Tabela_Antiga>', N'<New_Table, sysname, Tabela_Nova>';
GO
`);
add('table-add-pk', 'Table', 'Add Primary Key', T`
ALTER TABLE <Schema_Name, sysname, dbo>.<Table_Name, sysname, Table_Name>
    ADD CONSTRAINT PK_<Table_Name, sysname, Table_Name> PRIMARY KEY CLUSTERED (<Column_Name, sysname, Id>);
GO
`);
add('table-add-fk', 'Table', 'Add Foreign Key', T`
ALTER TABLE <Schema_Name, sysname, dbo>.<Table_Name, sysname, Table_Name>
    ADD CONSTRAINT FK_<Table_Name, sysname, Table_Name>_<Ref_Table, sysname, Tabela_Ref> FOREIGN KEY (<Column_Name, sysname, Column_Name>)
        REFERENCES <Schema_Name, sysname, dbo>.<Ref_Table, sysname, Tabela_Ref> (<Ref_Column, sysname, Id>);
GO
`);
add('table-add-unique', 'Table', 'Add Unique Constraint', T`
ALTER TABLE <Schema_Name, sysname, dbo>.<Table_Name, sysname, Table_Name>
    ADD CONSTRAINT UQ_<Table_Name, sysname, Table_Name>_<Column_Name, sysname, Column_Name> UNIQUE (<Column_Name, sysname, Column_Name>);
GO
`);
add('table-add-check', 'Table', 'Add Check Constraint', T`
ALTER TABLE <Schema_Name, sysname, dbo>.<Table_Name, sysname, Table_Name>
    ADD CONSTRAINT CK_<Table_Name, sysname, Table_Name>_<Column_Name, sysname, Column_Name> CHECK (<Column_Name, sysname, Column_Name> >= <Min_Value, int, 0>);
GO
`);
add('table-add-default', 'Table', 'Add Default Constraint', T`
ALTER TABLE <Schema_Name, sysname, dbo>.<Table_Name, sysname, Table_Name>
    ADD CONSTRAINT DF_<Table_Name, sysname, Table_Name>_<Column_Name, sysname, Column_Name> DEFAULT (<Default_Value, , 0>) FOR <Column_Name, sysname, Column_Name>;
GO
`);
add('table-drop-constraint', 'Table', 'Drop Constraint', T`
ALTER TABLE <Schema_Name, sysname, dbo>.<Table_Name, sysname, Table_Name>
    DROP CONSTRAINT <Constraint_Name, sysname, Constraint_Name>;
GO
`);
add('table-nocheck', 'Table', 'Disable / Enable Constraint', T`
ALTER TABLE <Schema_Name, sysname, dbo>.<Table_Name, sysname, Table_Name> NOCHECK CONSTRAINT <Constraint_Name, sysname, ALL>;
GO
ALTER TABLE <Schema_Name, sysname, dbo>.<Table_Name, sysname, Table_Name> CHECK CONSTRAINT <Constraint_Name, sysname, ALL>;
GO
`);
add('table-drop', 'Table', 'Drop Table', T`
IF OBJECT_ID(N'<Schema_Name, sysname, dbo>.<Table_Name, sysname, Table_Name>', N'U') IS NOT NULL
    DROP TABLE <Schema_Name, sysname, dbo>.<Table_Name, sysname, Table_Name>;
GO
`);
add('table-truncate', 'Table', 'Truncate Table', T`
TRUNCATE TABLE <Schema_Name, sysname, dbo>.<Table_Name, sysname, Table_Name>;
GO
`);
add('table-temp', 'Table', 'Create Temporary Table', T`
CREATE TABLE #<Table_Name, sysname, Temp>
(
    <Column1_Name, sysname, Id> <Column1_Datatype, , int> NOT NULL,
    <Column2_Name, sysname, Valor> <Column2_Datatype, , nvarchar(100)> NULL
);
GO
`);
add('table-variable', 'Table', 'Declare Table Variable', T`
DECLARE @<Variable_Name, sysname, Tabela> TABLE
(
    <Column1_Name, sysname, Id> <Column1_Datatype, , int> NOT NULL PRIMARY KEY,
    <Column2_Name, sysname, Valor> <Column2_Datatype, , nvarchar(100)> NULL
);
GO
`);
add('table-select-into', 'Table', 'Select Into New Table', T`
SELECT <Column_List, , *>
INTO <Schema_Name, sysname, dbo>.<New_Table, sysname, Nova_Tabela>
FROM <Schema_Name, sysname, dbo>.<Source_Table, sysname, Table_Name>
WHERE <Where_Clause, , 1 = 1>;
GO
`);
add('table-insert', 'Table', 'Insert Rows', T`
INSERT INTO <Schema_Name, sysname, dbo>.<Table_Name, sysname, Table_Name> (<Column1, sysname, Coluna1>, <Column2, sysname, Coluna2>)
VALUES (<Value1, , 1>, <Value2, , N'texto'>),
       (<Value3, , 2>, <Value4, , N'outro'>);
GO
`);
add('table-insert-select', 'Table', 'Insert From Select', T`
INSERT INTO <Schema_Name, sysname, dbo>.<Target_Table, sysname, Destino> (<Column_List, , Coluna1, Coluna2>)
SELECT <Column_List, , Coluna1, Coluna2>
FROM <Schema_Name, sysname, dbo>.<Source_Table, sysname, Origem>
WHERE <Where_Clause, , 1 = 1>;
GO
`);
add('table-update', 'Table', 'Update Rows', T`
UPDATE <Schema_Name, sysname, dbo>.<Table_Name, sysname, Table_Name>
SET <Column_Name, sysname, Column_Name> = <New_Value, , 1>
WHERE <Where_Clause, , 1 = 0>;
GO
`);
add('table-update-join', 'Table', 'Update With Join', T`
UPDATE t
SET t.<Column_Name, sysname, Column_Name> = s.<Source_Column, sysname, Source_Column>
FROM <Schema_Name, sysname, dbo>.<Table_Name, sysname, Table_Name> AS t
JOIN <Schema_Name, sysname, dbo>.<Source_Table, sysname, Source_Table> AS s ON s.<Key_Column, sysname, Id> = t.<Key_Column, sysname, Id>;
GO
`);
add('table-delete', 'Table', 'Delete Rows', T`
DELETE FROM <Schema_Name, sysname, dbo>.<Table_Name, sysname, Table_Name>
WHERE <Where_Clause, , 1 = 0>;
GO
`);
add('table-merge', 'Table', 'Merge (Upsert)', T`
MERGE <Schema_Name, sysname, dbo>.<Target_Table, sysname, Destino> AS t
USING <Schema_Name, sysname, dbo>.<Source_Table, sysname, Origem> AS s
   ON t.<Key_Column, sysname, Id> = s.<Key_Column, sysname, Id>
WHEN MATCHED THEN
    UPDATE SET t.<Value_Column, sysname, Valor> = s.<Value_Column, sysname, Valor>
WHEN NOT MATCHED BY TARGET THEN
    INSERT (<Key_Column, sysname, Id>, <Value_Column, sysname, Valor>) VALUES (s.<Key_Column, sysname, Id>, s.<Value_Column, sysname, Valor>);
GO
`);
add('table-columns', 'Table', 'List Columns Of Table', T`
SELECT c.column_id, c.name, TYPE_NAME(c.user_type_id) AS tipo, c.max_length, c.precision, c.scale, c.is_nullable, c.is_identity
FROM sys.columns AS c
WHERE c.object_id = OBJECT_ID(N'<Schema_Name, sysname, dbo>.<Table_Name, sysname, Table_Name>')
ORDER BY c.column_id;
GO
`);
add('table-list', 'Table', 'List Tables And Row Counts', T`
SELECT s.name AS esquema, t.name AS tabela, SUM(p.rows) AS linhas
FROM sys.tables AS t
JOIN sys.schemas AS s ON s.schema_id = t.schema_id
JOIN sys.partitions AS p ON p.object_id = t.object_id AND p.index_id IN (0, 1)
GROUP BY s.name, t.name
ORDER BY s.name, t.name;
GO
`);
add('table-space', 'Table', 'Space Used By Table', T`
EXEC sp_spaceused N'<Schema_Name, sysname, dbo>.<Table_Name, sysname, Table_Name>';
GO
`);
add('table-fk-list', 'Table', 'List Foreign Keys', T`
SELECT fk.name AS chave_estrangeira,
       OBJECT_NAME(fk.parent_object_id) AS tabela_filha,
       OBJECT_NAME(fk.referenced_object_id) AS tabela_pai,
       fk.delete_referential_action_desc
FROM sys.foreign_keys AS fk
ORDER BY 2, 1;
GO
`);

// ---------------------------------------------------------------------------------------------
// Trigger
// ---------------------------------------------------------------------------------------------
add('trigger-dml', 'Trigger', 'Create DML Trigger (New Menu)', T`
${H()}
CREATE TRIGGER <Schema_Name, sysname, dbo>.<Trigger_Name, sysname, Trigger_Name>
ON <Schema_Name, sysname, dbo>.<Table_Name, sysname, Table_Name>
AFTER <Data_Modification_Statements, , INSERT, UPDATE, DELETE>
AS
BEGIN
    SET NOCOUNT ON;

    -- inserted / deleted contêm as linhas afetadas
    SELECT * FROM inserted;
END;
GO
`);
add('trigger-instead-of', 'Trigger', 'Create INSTEAD OF Trigger', T`
CREATE TRIGGER <Schema_Name, sysname, dbo>.<Trigger_Name, sysname, Trigger_Name>
ON <Schema_Name, sysname, dbo>.<Table_Name, sysname, Table_Name>
INSTEAD OF <Data_Modification_Statements, , DELETE>
AS
BEGIN
    SET NOCOUNT ON;
    RAISERROR (N'<Message, nvarchar(200), Operação não permitida.>', 16, 1);
END;
GO
`);
add('trigger-audit', 'Trigger', 'Create Audit Trigger', T`
CREATE TRIGGER <Schema_Name, sysname, dbo>.<Trigger_Name, sysname, TR_Auditoria>
ON <Schema_Name, sysname, dbo>.<Table_Name, sysname, Table_Name>
AFTER INSERT, UPDATE, DELETE
AS
BEGIN
    SET NOCOUNT ON;
    INSERT INTO <Schema_Name, sysname, dbo>.<Audit_Table, sysname, Auditoria> (Tabela, Usuario, QuandoUtc, Linhas)
    SELECT N'<Table_Name, sysname, Table_Name>', SUSER_SNAME(), SYSUTCDATETIME(), (SELECT COUNT(*) FROM inserted) + (SELECT COUNT(*) FROM deleted);
END;
GO
`);
add('trigger-alter', 'Trigger', 'Alter Trigger', T`
ALTER TRIGGER <Schema_Name, sysname, dbo>.<Trigger_Name, sysname, Trigger_Name>
ON <Schema_Name, sysname, dbo>.<Table_Name, sysname, Table_Name>
AFTER <Data_Modification_Statements, , INSERT>
AS
BEGIN
    SET NOCOUNT ON;
    SELECT * FROM inserted;
END;
GO
`);
add('trigger-disable', 'Trigger', 'Disable / Enable Trigger', T`
DISABLE TRIGGER <Schema_Name, sysname, dbo>.<Trigger_Name, sysname, Trigger_Name> ON <Schema_Name, sysname, dbo>.<Table_Name, sysname, Table_Name>;
GO
ENABLE TRIGGER <Schema_Name, sysname, dbo>.<Trigger_Name, sysname, Trigger_Name> ON <Schema_Name, sysname, dbo>.<Table_Name, sysname, Table_Name>;
GO
`);
add('trigger-drop', 'Trigger', 'Drop Trigger', T`
DROP TRIGGER <Schema_Name, sysname, dbo>.<Trigger_Name, sysname, Trigger_Name>;
GO
`);
add('trigger-list', 'Trigger', 'List Triggers', T`
SELECT t.name AS gatilho, OBJECT_NAME(t.parent_id) AS tabela, t.is_disabled, t.is_instead_of_trigger
FROM sys.triggers AS t ORDER BY 2, 1;
GO
`);

// ---------------------------------------------------------------------------------------------
// User Defined Data Type / Table Type
// ---------------------------------------------------------------------------------------------
add('type', 'User Defined Data Type', 'Create User-Defined Data Type', T`
CREATE TYPE <Schema_Name, sysname, dbo>.<Type_Name, sysname, Type_Name> FROM <Base_Type, , nvarchar(50)> <Nullability, , NOT NULL>;
GO
`);
add('type-drop', 'User Defined Data Type', 'Drop User-Defined Data Type', T`
DROP TYPE <Schema_Name, sysname, dbo>.<Type_Name, sysname, Type_Name>;
GO
`);
add('table-type', 'User Defined Table Type', 'Create User-Defined Table Type', T`
CREATE TYPE <Schema_Name, sysname, dbo>.<Type_Name, sysname, Type_Name> AS TABLE
(
    <Column1_Name, sysname, Id> <Column1_Datatype, , int> NOT NULL PRIMARY KEY,
    <Column2_Name, sysname, Valor> <Column2_Datatype, , nvarchar(100)> NULL
);
GO
`);
add('table-type-use', 'User Defined Table Type', 'Use Table Type In Procedure (READONLY)', T`
CREATE PROCEDURE <Schema_Name, sysname, dbo>.<Procedure_Name, sysname, Procedure_Name>
    @<Param_Name, sysname, Itens> <Schema_Name, sysname, dbo>.<Type_Name, sysname, Type_Name> READONLY
AS
BEGIN
    SET NOCOUNT ON;
    SELECT * FROM @<Param_Name, sysname, Itens>;
END;
GO
`);
add('type-list', 'User Defined Data Type', 'List User-Defined Types', T`
SELECT name, system_type_id, user_type_id, is_table_type, is_nullable FROM sys.types WHERE is_user_defined = 1;
GO
`);

// ---------------------------------------------------------------------------------------------
// View
// ---------------------------------------------------------------------------------------------
add('view', 'View', 'Create View (New Menu)', T`
${H()}
CREATE VIEW <Schema_Name, sysname, dbo>.<View_Name, sysname, View_Name>
AS
    SELECT <Column_List, , Coluna1, Coluna2>
    FROM <Schema_Name, sysname, dbo>.<Table_Name, sysname, Table_Name>;
GO
`);
add('view-columns', 'View', 'Create View With Column List', T`
CREATE VIEW <Schema_Name, sysname, dbo>.<View_Name, sysname, View_Name> (<View_Columns, , Coluna1, Coluna2>)
AS
    SELECT <Column_List, , a, b>
    FROM <Schema_Name, sysname, dbo>.<Table_Name, sysname, Table_Name>;
GO
`);
add('view-alter', 'View', 'Alter View', T`
ALTER VIEW <Schema_Name, sysname, dbo>.<View_Name, sysname, View_Name>
AS
    SELECT <Column_List, , Coluna1, Coluna2>
    FROM <Schema_Name, sysname, dbo>.<Table_Name, sysname, Table_Name>;
GO
`);
add('view-drop', 'View', 'Drop View', T`
IF OBJECT_ID(N'<Schema_Name, sysname, dbo>.<View_Name, sysname, View_Name>', N'V') IS NOT NULL
    DROP VIEW <Schema_Name, sysname, dbo>.<View_Name, sysname, View_Name>;
GO
`);
add('view-list', 'View', 'List Views', T`
SELECT s.name AS esquema, v.name AS visao, v.create_date FROM sys.views AS v JOIN sys.schemas AS s ON s.schema_id = v.schema_id ORDER BY 1, 2;
GO
`);
