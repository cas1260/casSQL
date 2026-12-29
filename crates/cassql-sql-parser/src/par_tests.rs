// PAR: testes de sintaxe (item 2/3/4/5 do pacote parser). Cada caso deve parsear sem erro.
use crate::*;

// ponytail: ERROR_LINE/LINE_BASE do lexer são estado global (o servidor formata o erro em outra thread);
// todo teste que faz o parser falhar OU lê a linha precisa se serializar neste lock para não corromper os outros.
static ERR_LINE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
fn lock_err_line() -> std::sync::MutexGuard<'static, ()> {
    ERR_LINE_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

const SYNTAX: &[&str] = &[
    "SELECT TRIM('x' FROM s) FROM t",
    "SELECT TRIM(LEADING 'x' FROM s), TRIM(BOTH FROM s), TRIM(TRAILING 'x' FROM s)",
    "SELECT PARSE('12/31/2024' AS date USING 'en-US')",
    "SELECT TRY_PARSE('1.234,50' AS decimal(10,2) USING 'pt-BR'), TRY_PARSE('12' AS int)",
    "SELECT * FROM OPENJSON(@j) WITH (id int '$.id', n nvarchar(10) '$.n', o nvarchar(max) '$.o' AS JSON)",
    "SELECT * FROM OPENJSON(@j, '$.a') WITH (id int, n nvarchar(10))",
    "SELECT id FROM OPENJSON('[1]') WITH (id bigint) AS j",
    "SELECT * FROM t CROSS APPLY OPENJSON(t.js) WITH (a int '$.a') AS x",
    "SELECT * FROM t CROSS APPLY OPENJSON(t.js) AS x",
    "SELECT JSON_OBJECT('a':1, 'b':2)",
    "SELECT JSON_OBJECT('a':1, 'b':NULL NULL ON NULL)",
    "SELECT JSON_OBJECT('a':1 ABSENT ON NULL)",
    "SELECT JSON_ARRAY(1, 'a', NULL), JSON_ARRAY(1 NULL ON NULL), JSON_ARRAY()",
    "SELECT x.value('(/a)[1]','int'), x.query('/a'), x.exist('/a') FROM t",
    "SELECT CAST('<a/>' AS xml).value('(/a)[1]','int')",
    "SELECT t.c.value('@id','int') FROM t CROSS APPLY t.x.nodes('/r/i') AS t(c)",
    "SELECT * FROM t CROSS APPLY x.nodes('/r/i') AS n(c)",
    "SELECT @x.value('(/a)[1]','int')",
    "SELECT * FROM STRING_SPLIT('a,b', ',', 1)",
    "SELECT value FROM GENERATE_SERIES(1, 10)",
    "SELECT value FROM GENERATE_SERIES(1, 10, 2) AS g",
    "SELECT IIF(a > 1, 'x', 'y'), CHOOSE(2, 'a', 'b')",
    "SELECT TRY_CONVERT(datetime, '2020-01-01', 120), CONVERT(varchar(10), GETDATE(), 103)",
    "SELECT NEXT VALUE FOR dbo.sq OVER (ORDER BY id), id FROM t",
    "SELECT NEXT VALUE FOR sq",
    "INSERT INTO t (id) VALUES (NEXT VALUE FOR dbo.sq)",
    "MERGE t AS tg USING s ON tg.id = s.id WHEN MATCHED THEN UPDATE SET a = s.a WHEN NOT MATCHED BY TARGET THEN INSERT (id) VALUES (s.id) WHEN NOT MATCHED BY SOURCE THEN DELETE;",
    "MERGE t AS tg USING s ON tg.id = s.id WHEN NOT MATCHED BY SOURCE AND tg.a = 1 THEN UPDATE SET a = 0 OUTPUT $action, inserted.id, deleted.id;",
    "DECLARE @t TABLE (id int, a int); INSERT t (id) OUTPUT inserted.id, inserted.a INTO @t (id, a) VALUES (1)",
    "INSERT INTO t (a) OUTPUT inserted.a INTO #tmp VALUES (1)",
    "DELETE FROM t OUTPUT deleted.* INTO @t WHERE id = 1",
    "UPDATE t SET a = 1 OUTPUT deleted.a, inserted.a INTO dbo.log (o, n) WHERE id = 1",
    "INSERT INTO t (a, b) EXEC dbo.p @x = 1",
    "INSERT INTO t EXEC ('select 1, 2')",
    "INSERT INTO t EXECUTE sp_executesql N'select 1'",
    "SELECT a, b INTO #t FROM s WHERE a > 1",
    "SELECT * INTO dbo.cp FROM s",
    "SELECT * FROM t WITH (NOLOCK) WHERE a = 1",
    "SELECT * FROM t WITH (ROWLOCK, UPDLOCK, HOLDLOCK) WHERE a = 1",
    "SELECT * FROM t AS x WITH (READPAST) JOIN u WITH (NOLOCK) ON x.a = u.a",
    "SELECT * FROM t WITH (INDEX(1)) WHERE a = 1",
    "SELECT * FROM t WITH (INDEX(ix_a, ix_b), NOLOCK)",
    "SELECT * FROM t WITH (INDEX = ix_a)",
    "SELECT * FROM t (NOLOCK)",
    "SELECT * FROM t x (NOLOCK)",
    "UPDATE t WITH (ROWLOCK) SET a = 1 WHERE id = 1",
    "DELETE FROM t WITH (TABLOCK) WHERE id = 1",
    "INSERT INTO t WITH (TABLOCK) (a) VALUES (1)",
    "SELECT * FROM t OPTION (RECOMPILE)",
    "SELECT * FROM t OPTION (RECOMPILE, MAXDOP 2)",
    "SELECT * FROM t WHERE a = @p OPTION (OPTIMIZE FOR (@p = 1))",
    "SELECT * FROM t WHERE a = @p OPTION (OPTIMIZE FOR UNKNOWN, MAXRECURSION 10, HASH JOIN, FAST 10, USE HINT ('X'))",
    "SELECT * FROM t FOR SYSTEM_TIME AS OF '2020-01-01'",
    "SELECT * FROM t FOR SYSTEM_TIME ALL",
    "SELECT * FROM t FOR SYSTEM_TIME BETWEEN '2020-01-01' AND '2021-01-01' AS x",
    "SELECT * FROM t FOR SYSTEM_TIME FROM @a TO @b",
    "CREATE OR ALTER VIEW v AS SELECT 1 AS a",
    "CREATE OR ALTER PROCEDURE p AS SELECT 1",
    "CREATE OR ALTER PROC p @a int = 1, @b int OUTPUT AS SELECT 1",
    "CREATE OR ALTER FUNCTION f() RETURNS int AS BEGIN RETURN 1 END",
    "CREATE OR ALTER TRIGGER tr ON t AFTER INSERT AS SELECT 1",
    "DROP TABLE IF EXISTS t, u",
    "DROP VIEW IF EXISTS v",
    "DROP PROCEDURE IF EXISTS p",
    "DROP PROC IF EXISTS p",
    "DROP FUNCTION IF EXISTS f",
    "DROP TRIGGER IF EXISTS tr",
    "DROP SEQUENCE IF EXISTS s",
    "DROP SYNONYM IF EXISTS s",
    "DROP SCHEMA IF EXISTS s",
    "DROP INDEX IF EXISTS ix ON t",
    "DROP INDEX t.ix",
    "DROP INDEX ix ON dbo.t WITH (ONLINE = OFF)",
    "DROP DATABASE IF EXISTS d",
    "DROP USER IF EXISTS u",
    "DROP ROLE IF EXISTS r",
    "DROP LOGIN l",
    "DROP TYPE IF EXISTS dbo.tp",
    "DROP TYPE dbo.tp",
    "DROP STATISTICS t.s",
    "DROP DEFAULT d",
    "DROP RULE r",
    "TRUNCATE TABLE t",
    "TRUNCATE TABLE t WITH (PARTITIONS (1, 2 TO 4))",
    "ALTER TABLE t SWITCH TO u",
    "ALTER TABLE t SWITCH PARTITION 1 TO u PARTITION 1",
    "ALTER TABLE t SWITCH TO u WITH (WAIT_AT_LOW_PRIORITY (MAX_DURATION = 0 MINUTES, ABORT_AFTER_WAIT = NONE))",
    "GOTO lbl; lbl: SELECT 1",
    "BEGIN TRY SELECT 1 END TRY BEGIN CATCH THROW END CATCH",
    "BEGIN TRY SELECT 1 END TRY BEGIN CATCH THROW; END CATCH",
    "THROW 50000, 'x', 1",
    "RAISERROR('x', 16, 1) WITH LOG",
    "RAISERROR('x', 16, 1) WITH NOWAIT",
    "RAISERROR('x', 16, 1) WITH SETERROR, NOWAIT, LOG",
    "RAISERROR (N'%s %d', 10, 1, 'a', 2) WITH NOWAIT",
    "RAISERROR(50001, 16, 1)",
    "PRINT 'a' + 'b'",
    "PRINT @x",
    "PRINT CAST(1 AS varchar(5)) + N'x'",
    "USE [banco]",
    "USE banco",
    "GO 5",
    "SELECT 1\nGO 3\nSELECT 2\nGO -- comentario\nSELECT 3",
    "SELECT /* a /* b */ c */ 1",
    "SELECT [a b], [a]]b], \"c d\", \"e\"\"f\" FROM [x y].[z.w]",
    "SELECT 'it''s', N'caf\u{e9} \u{4e2d}', N'it''s'",
    "SELECT $10.50, -$5",
    "SELECT @@ROWCOUNT, @@ERROR, @@TRANCOUNT, @@VERSION, @@IDENTITY, @@SPID, @@FETCH_STATUS",
    "SELECT * FROM #t, ##g",
    "SELECT * FROM tempdb..#t",
    "CREATE TABLE #t (a int); CREATE TABLE ##g (a int)",
    "DECLARE @t TABLE (a int PRIMARY KEY, b varchar(10) NOT NULL DEFAULT 'x', UNIQUE (b), CHECK (a > 0))",
    "DECLARE @a int = 1, @b int = 2",
    "DECLARE @a int = 1, @b varchar(10), @t TABLE (x int)",
    "DECLARE @a AS int = 1",
    "SET @a += 1",
    "SET @a -= 1; SET @a *= 2; SET @a /= 2; SET @a %= 3; SET @a &= 1; SET @a |= 1; SET @a ^= 1",
    "SELECT @a = 1, @b = 2",
    "SELECT @a += 1, @b -= 2",
    "SELECT @a = a, @b = b FROM t",
    "EXEC (@sql)",
    "EXEC ('select ' + @x)",
    "EXEC (@sql) AT srv",
    "EXEC @rc = dbo.p",
    "EXEC @rc = dbo.p @a = 1, @b OUTPUT",
    "EXEC dbo.p 1, 'a', @x OUTPUT",
    "EXEC dbo.p WITH RECOMPILE",
    "EXEC dbo.p @a = 1 WITH RECOMPILE",
    "EXEC sp_executesql N'select @a', N'@a int', @a = 1",
    "EXECUTE AS USER = 'u'; SELECT 1; REVERT",
    "EXECUTE AS LOGIN = 'l' WITH NO REVERT",
    "SELECT TOP 1 WITH TIES a FROM t ORDER BY a",
    "SELECT TOP (10) PERCENT WITH TIES a FROM t ORDER BY a",
    "SELECT TOP 5 PERCENT a FROM t",
    "SELECT a FROM t ORDER BY a OFFSET 5 ROWS FETCH NEXT 10 ROWS ONLY",
    "SELECT a FROM t ORDER BY a OFFSET @o ROW FETCH FIRST 1 ROW ONLY",
    "SELECT a FROM t ORDER BY a OFFSET 0 ROWS",
    "SELECT a, b, SUM(c) FROM t GROUP BY GROUPING SETS ((a, b), (a), ())",
    "SELECT a, b, SUM(c) FROM t GROUP BY ROLLUP (a, b)",
    "SELECT a, b, SUM(c) FROM t GROUP BY CUBE (a, b)",
    "SELECT a, b, SUM(c) FROM t GROUP BY a, b WITH ROLLUP",
    "SELECT a, b, SUM(c) FROM t GROUP BY a, b WITH CUBE",
    "SELECT a, GROUPING(a), GROUPING_ID(a, b) FROM t GROUP BY ROLLUP (a, b)",
    "SELECT a FROM t ORDER BY a COLLATE Latin1_General_CI_AS DESC, b ASC",
    "SELECT a FROM t ORDER BY CASE WHEN a IS NULL THEN 1 ELSE 0 END, a",
    "SELECT a FROM t ORDER BY 1 DESC, 2",
    "SELECT SUM(a) OVER (PARTITION BY b ORDER BY c ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) FROM t",
    "SELECT SUM(a) OVER (ORDER BY c ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) FROM t",
    "SELECT SUM(a) OVER (ORDER BY c RANGE BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING) FROM t",
    "SELECT SUM(a) OVER (ORDER BY c ROWS UNBOUNDED PRECEDING) FROM t",
    "SELECT SUM(a) OVER (ORDER BY c ROWS 2 PRECEDING) FROM t",
    "SELECT LAG(a, 1, 0) OVER (ORDER BY c), ROW_NUMBER() OVER (PARTITION BY b ORDER BY c DESC), NTILE(4) OVER (ORDER BY a) FROM t",
    "SELECT * FROM t WHERE a LIKE '%!%%' ESCAPE '!'",
    "SELECT * FROM t WHERE a NOT LIKE 'x' ESCAPE '\\'",
    "SELECT * FROM t WHERE CONTAINS(a, 'x')",
    "SELECT * FROM t WHERE FREETEXT(a, 'x')",
    "SELECT * FROM CONTAINSTABLE(t, a, 'x') AS k",
    "SELECT * FROM t WHERE a = ALL (SELECT 1) AND b > ANY (SELECT 2)",
    "SELECT 1 WHERE EXISTS (SELECT 1) AND NOT EXISTS (SELECT 2)",
    "SELECT * FROM (VALUES (1, 'a'), (2, 'b')) AS v(id, n)",
    "SELECT * FROM t UNION ALL SELECT * FROM u UNION SELECT * FROM w EXCEPT SELECT * FROM z INTERSECT SELECT * FROM y",
    "WITH c AS (SELECT 1 AS a) SELECT * FROM c",
    "WITH c (a) AS (SELECT 1 UNION ALL SELECT a + 1 FROM c WHERE a < 5) SELECT * FROM c OPTION (MAXRECURSION 10)",
    ";WITH c AS (SELECT 1 AS a) SELECT * FROM c",
    "SELECT * FROM t AS a INNER JOIN u AS b ON a.id = b.id LEFT OUTER JOIN w ON w.id = a.id FULL OUTER JOIN z ON 1 = 1 CROSS JOIN y",
    "SELECT * FROM t INNER HASH JOIN u ON t.a = u.a",
    "SELECT * FROM t LEFT MERGE JOIN u ON t.a = u.a",
    "SELECT * FROM t OUTER APPLY (SELECT TOP 1 * FROM u WHERE u.a = t.a) x",
    "SELECT * FROM dbo.fn(1, 2) f",
    "SELECT * FROM srv.db.dbo.t",
    "SELECT * FROM db..t",
    "SELECT sys.fn_x(1), dbo.f(a) FROM t",
    "SELECT CAST(a AS [dbo].[mytype]), CAST(a AS varchar(max)), CAST(a AS nvarchar(4000)), CAST(a AS decimal(18, 2)), CAST(a AS datetime2(7))",
    "SELECT CASE WHEN a = 1 THEN 'x' WHEN a = 2 THEN 'y' ELSE 'z' END, CASE a WHEN 1 THEN 'x' END",
    "SELECT a + b * c - d / e % f, a & b | c ^ d, ~a, -a, +a",
    "SELECT a FROM t WHERE a IS NOT NULL AND b IS NULL OR c BETWEEN 1 AND 2 AND d NOT BETWEEN 3 AND 4 AND e IN (1,2) AND f NOT IN (SELECT 1)",
    "SELECT a !< 1, b !> 2, c != 3, d <> 4",
    "SELECT 1 AS [a], 'b' c, d = 5, [e] = 6, 'f' = 7",
    "SELECT ALL a, DISTINCT_ x FROM t",
    "SELECT COUNT(*), COUNT(DISTINCT a), STRING_AGG(a, ',') WITHIN GROUP (ORDER BY a) FROM t",
    "SELECT a FROM t FOR XML PATH('r'), ROOT('x'), TYPE",
    "SELECT a FROM t FOR XML RAW, ELEMENTS",
    "SELECT a FROM t FOR JSON PATH, ROOT('x'), INCLUDE_NULL_VALUES",
    "SELECT hierarchyid::GetRoot()",
    "SELECT a.b.c.d FROM t",
    "SELECT t.* , u.a FROM t, u",
    "CREATE TABLE t (a int IDENTITY(1,1) NOT NULL PRIMARY KEY, b varchar(10) COLLATE Latin1_General_CI_AS NULL, c AS (a * 2), d AS (a + 1) PERSISTED, e int NOT NULL CONSTRAINT df DEFAULT (0), f int CHECK (f > 0), g int REFERENCES p (id) ON DELETE CASCADE ON UPDATE SET NULL, UNIQUE (b, f), CONSTRAINT pk2 FOREIGN KEY (a) REFERENCES p (id) ON DELETE NO ACTION)",
    "CREATE TABLE t (a int, b int, CONSTRAINT pk PRIMARY KEY CLUSTERED (a ASC, b DESC), CONSTRAINT uq UNIQUE NONCLUSTERED (b))",
    "CREATE TABLE t (a int IDENTITY, b int IDENTITY(5, 2) NOT FOR REPLICATION)",
    "CREATE TABLE t (a int) WITH (DATA_COMPRESSION = PAGE)",
    "CREATE TABLE dbo.t (a int) ON [PRIMARY] TEXTIMAGE_ON [PRIMARY]",
    "CREATE TABLE dbo.t (a int) ON ps(a)",
    "CREATE CLUSTERED INDEX ix ON t (a)",
    "CREATE UNIQUE NONCLUSTERED INDEX ix ON t (a ASC, b DESC) INCLUDE (c, d) WHERE a > 1 WITH (FILLFACTOR = 90) ON [PRIMARY]",
    "CREATE NONCLUSTERED COLUMNSTORE INDEX ix ON t (a, b)",
    "CREATE CLUSTERED COLUMNSTORE INDEX ix ON t",
    "CREATE STATISTICS st ON t (a, b)",
    "CREATE VIEW v WITH SCHEMABINDING AS SELECT a FROM dbo.t",
    "CREATE VIEW v (x, y) AS SELECT a, b FROM t WITH CHECK OPTION",
    "CREATE VIEW v AS SELECT a FROM t WITH CHECK OPTION;",
    "CREATE PROCEDURE dbo.p @a int = 1, @b varchar(10) = NULL OUTPUT, @c int OUT, @t dbo.tvp READONLY AS BEGIN SET NOCOUNT ON; SELECT 1; END",
    "CREATE PROCEDURE dbo.p (@a int = 1, @b int) AS SELECT 1",
    "CREATE PROC p AS RETURN 0",
    "CREATE PROCEDURE p WITH RECOMPILE AS SELECT 1",
    "CREATE PROCEDURE p WITH EXECUTE AS OWNER AS SELECT 1",
    "CREATE PROCEDURE p AS EXTERNAL NAME a.b.c",
    "CREATE FUNCTION dbo.f (@a int) RETURNS int AS BEGIN RETURN @a + 1 END",
    "CREATE FUNCTION dbo.f (@a int) RETURNS TABLE AS RETURN (SELECT @a AS x)",
    "CREATE FUNCTION dbo.f (@a int) RETURNS TABLE AS RETURN SELECT @a AS x",
    "CREATE FUNCTION dbo.f (@a int) RETURNS @t TABLE (x int, y varchar(10) NOT NULL) AS BEGIN INSERT @t VALUES (@a, 'x'); RETURN END",
    "CREATE FUNCTION dbo.f () RETURNS int WITH SCHEMABINDING AS BEGIN RETURN 1 END",
    "CREATE FUNCTION dbo.f () RETURNS int WITH RETURNS NULL ON NULL INPUT, SCHEMABINDING AS BEGIN RETURN 1 END",
    "CREATE TRIGGER tr ON dbo.t AFTER INSERT, UPDATE, DELETE AS BEGIN SET NOCOUNT ON; SELECT * FROM inserted; END",
    "CREATE TRIGGER tr ON t FOR INSERT AS SELECT 1",
    "CREATE TRIGGER tr ON t INSTEAD OF DELETE AS BEGIN DELETE FROM u WHERE id IN (SELECT id FROM deleted) END",
    "CREATE SEQUENCE dbo.sq AS int START WITH 1 INCREMENT BY 1 MINVALUE 1 MAXVALUE 100 CYCLE CACHE 10",
    "CREATE SEQUENCE sq AS bigint START WITH 1 INCREMENT BY 1 NO MINVALUE NO MAXVALUE NO CYCLE NO CACHE",
    "ALTER SEQUENCE dbo.sq RESTART WITH 100",
    "ALTER SEQUENCE dbo.sq RESTART INCREMENT BY 2 MAXVALUE 500 CYCLE",
    "CREATE SYNONYM dbo.sy FOR dbo.t",
    "CREATE SYNONYM sy FOR srv.db.dbo.t",
    "CREATE SCHEMA s",
    "CREATE SCHEMA s AUTHORIZATION dbo",
    "CREATE SCHEMA s AUTHORIZATION dbo CREATE TABLE s.t (a int)",
    "ALTER SCHEMA s TRANSFER dbo.t",
    "CREATE TYPE dbo.tp FROM varchar(10) NOT NULL",
    "CREATE TYPE dbo.tp FROM int",
    "CREATE TYPE dbo.Ponto EXTERNAL NAME Exemplo.[Exemplo.Ponto]",
    "CREATE TYPE dbo.Ponto EXTERNAL NAME Exemplo",
    "SELECT dbo.t.p, p.Deslocado(2).X, dbo.Ponto::De(1, 2).Y FROM dbo.t",
    "UPDATE dbo.t SET p.X = 2, p.Mover(1)",
    "SET @p.X = 2; SET @p.Mover(1)",
    "CREATE TYPE dbo.tvp AS TABLE (a int NOT NULL, b varchar(10), PRIMARY KEY (a))",
    "CREATE LOGIN l WITH PASSWORD = 'x', DEFAULT_DATABASE = d, CHECK_POLICY = OFF",
    "CREATE LOGIN l WITH PASSWORD = 'x' MUST_CHANGE, CHECK_EXPIRATION = ON",
    "CREATE LOGIN [d\\u] FROM WINDOWS",
    "ALTER LOGIN l ENABLE",
    "CREATE USER u FOR LOGIN l WITH DEFAULT_SCHEMA = s",
    "CREATE USER u WITHOUT LOGIN",
    "CREATE USER u",
    "CREATE USER u FROM LOGIN l",
    "ALTER USER u WITH DEFAULT_SCHEMA = s, NAME = v",
    "CREATE ROLE r AUTHORIZATION dbo",
    "ALTER ROLE r ADD MEMBER u",
    "ALTER ROLE r DROP MEMBER u",
    "EXEC sp_addrolemember 'r', 'u'",
    "GRANT SELECT, INSERT ON dbo.t TO u, r WITH GRANT OPTION",
    "GRANT SELECT ON OBJECT::dbo.t TO u",
    "GRANT SELECT ON SCHEMA::dbo TO u",
    "GRANT EXECUTE ON dbo.p TO u AS dbo",
    "GRANT CREATE TABLE, CREATE VIEW TO u",
    "GRANT VIEW SERVER STATE TO l",
    "GRANT CONNECT SQL TO l",
    "GRANT SELECT (a, b) ON dbo.t TO u",
    "DENY UPDATE ON dbo.t TO u CASCADE",
    "REVOKE SELECT ON dbo.t FROM u CASCADE",
    "REVOKE GRANT OPTION FOR SELECT ON dbo.t FROM u",
    "ALTER DATABASE d SET RECOVERY SIMPLE",
    "ALTER DATABASE CURRENT SET RECOVERY FULL WITH NO_WAIT",
    "ALTER DATABASE d MODIFY NAME = e",
    "ALTER DATABASE d SET SINGLE_USER WITH ROLLBACK IMMEDIATE",
    "ALTER DATABASE d COLLATE Latin1_General_CI_AS",
    "ALTER DATABASE d ADD FILE (NAME = f2, FILENAME = 'x.ndf')",
    "CREATE DATABASE d ON PRIMARY (NAME = d, FILENAME = 'x.mdf', SIZE = 8MB, MAXSIZE = UNLIMITED, FILEGROWTH = 64MB) LOG ON (NAME = d_log, FILENAME = 'x.ldf') COLLATE Latin1_General_CI_AS",
    "CREATE DATABASE d",
    "CREATE DATABASE d COLLATE Latin1_General_100_CI_AS WITH CATALOG_COLLATION = DATABASE_DEFAULT",
    "ALTER TABLE t ADD a int NOT NULL CONSTRAINT df DEFAULT 0",
    "ALTER TABLE t ADD a int, b int",
    "ALTER TABLE t ADD CONSTRAINT pk PRIMARY KEY CLUSTERED (a)",
    "ALTER TABLE t ADD CONSTRAINT df DEFAULT (0) FOR a",
    "ALTER TABLE t ADD CONSTRAINT uq UNIQUE (a), CONSTRAINT ck CHECK (a > 0)",
    "ALTER TABLE t ALTER COLUMN a varchar(20) NOT NULL",
    "ALTER TABLE t ALTER COLUMN a int NULL",
    "ALTER TABLE t DROP CONSTRAINT c1, c2",
    "ALTER TABLE t DROP COLUMN a, b",
    "ALTER TABLE t NOCHECK CONSTRAINT ALL",
    "ALTER TABLE t WITH CHECK CHECK CONSTRAINT ALL",
    "ALTER TABLE t WITH NOCHECK ADD CONSTRAINT ck CHECK (a > 0)",
    "ALTER TABLE t ENABLE TRIGGER ALL",
    "ALTER TABLE t REBUILD",
    "ALTER TABLE t SET (LOCK_ESCALATION = TABLE)",
    "ALTER TABLE t ADD SPARSE_COL int SPARSE NULL",
    "ALTER INDEX ix ON t REBUILD",
    "ALTER INDEX ALL ON t REORGANIZE",
    "ALTER INDEX ix ON t REBUILD WITH (ONLINE = ON)",
    "ALTER INDEX ix ON t DISABLE",
    "ALTER VIEW v AS SELECT 1 AS a",
    "ALTER PROCEDURE p AS SELECT 1",
    "ALTER FUNCTION f () RETURNS int AS BEGIN RETURN 1 END",
    "ALTER TRIGGER tr ON t AFTER INSERT AS SELECT 1",
    "DISABLE TRIGGER tr ON t",
    "ENABLE TRIGGER ALL ON t",
    "ENABLE TRIGGER tr ON DATABASE",
    "DISABLE TRIGGER ALL ON ALL SERVER",
    "UPDATE STATISTICS t",
    "UPDATE STATISTICS t ix WITH FULLSCAN",
    "SET NOCOUNT ON",
    "SET ANSI_NULLS ON; SET QUOTED_IDENTIFIER OFF",
    "SET TRANSACTION ISOLATION LEVEL READ COMMITTED",
    "SET TRANSACTION ISOLATION LEVEL SNAPSHOT",
    "SET IDENTITY_INSERT dbo.t ON",
    "SET DATEFORMAT dmy",
    "SET LANGUAGE us_english",
    "SET LANGUAGE 'us_english'",
    "SET DATEFIRST 7",
    "SET LOCK_TIMEOUT 1000",
    "SET ROWCOUNT 5",
    "SET TEXTSIZE 2147483647",
    "SET IMPLICIT_TRANSACTIONS ON",
    "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ",
    "SET CONTEXT_INFO 0x01",
    "SET NOEXEC OFF",
    "SET SHOWPLAN_ALL OFF",
    "SET FMTONLY OFF",
    "SET PARSEONLY OFF",
    "SET NUMERIC_ROUNDABORT OFF",
    "SET ARITHABORT ON",
    "SET CURSOR_CLOSE_ON_COMMIT OFF",
    "SET QUERY_GOVERNOR_COST_LIMIT 0",
    "SET DEADLOCK_PRIORITY LOW",
    "SET DEADLOCK_PRIORITY -5",
    "SET XACT_ABORT ON",
    "BEGIN TRAN t1",
    "BEGIN TRANSACTION t1 WITH MARK 'x'",
    "BEGIN DISTRIBUTED TRANSACTION",
    "COMMIT TRAN; ROLLBACK TRAN; SAVE TRAN s; ROLLBACK TRAN s",
    "COMMIT TRANSACTION t1 WITH (DELAYED_DURABILITY = ON)",
    "COMMIT",
    "ROLLBACK",
    "IF 1 = 1 SELECT 1 ELSE SELECT 2",
    "IF EXISTS (SELECT 1 FROM t) BEGIN SELECT 1 END ELSE BEGIN SELECT 2 END",
    "IF OBJECT_ID('dbo.t', 'U') IS NOT NULL DROP TABLE dbo.t",
    "IF NOT EXISTS (SELECT * FROM sys.objects WHERE object_id = OBJECT_ID(N'[dbo].[t]') AND type in (N'U')) BEGIN CREATE TABLE [dbo].[t] ([a] [int] NULL) ON [PRIMARY] END",
    "WHILE @i < 10 BEGIN SET @i += 1; IF @i = 5 CONTINUE; IF @i = 8 BREAK END",
    "WHILE 1 = 1 BREAK",
    "BEGIN SELECT 1; SELECT 2 END",
    "BEGIN TRY BEGIN TRAN; SELECT 1; COMMIT; END TRY BEGIN CATCH IF @@TRANCOUNT > 0 ROLLBACK; THROW; END CATCH",
    "RETURN",
    "RETURN 1",
    "RETURN (SELECT 1)",
    "DBCC CHECKIDENT ('t', RESEED, 100)",
    "DBCC CHECKDB",
    "DBCC CHECKDB (d) WITH NO_INFOMSGS",
    "DBCC SHRINKDATABASE (d, 10)",
    "DBCC FREEPROCCACHE",
    "DBCC USEROPTIONS",
    "DBCC SQLPERF(LOGSPACE)",
    "DBCC TRACEON (3604)",
    "DBCC TRACEON (3604, -1)",
    "DBCC OPENTRAN",
    "DBCC INPUTBUFFER (51)",
    "DBCC SHOW_STATISTICS ('t', 'ix') WITH STAT_HEADER",
    "BACKUP DATABASE d TO DISK = 'x.bak' WITH INIT, COMPRESSION, STATS = 10, CHECKSUM, NAME = 'n', DESCRIPTION = 'x'",
    "BACKUP LOG d TO DISK = 'x.trn'",
    "RESTORE DATABASE d FROM DISK = 'x.bak' WITH MOVE 'd' TO 'y.mdf', REPLACE, RECOVERY, STATS = 5",
    "RESTORE FILELISTONLY FROM DISK = 'x.bak'",
    "RESTORE HEADERONLY FROM DISK = 'x.bak'",
    "RESTORE VERIFYONLY FROM DISK = 'x.bak'",
    "DECLARE c CURSOR LOCAL FAST_FORWARD FOR SELECT a FROM t",
    "DECLARE c CURSOR FOR SELECT a FROM t FOR UPDATE OF a",
    "OPEN c; FETCH NEXT FROM c INTO @a, @b; WHILE @@FETCH_STATUS = 0 BEGIN FETCH NEXT FROM c INTO @a, @b END; CLOSE c; DEALLOCATE c",
    "WAITFOR DELAY '00:00:01'",
    "WAITFOR TIME '23:00'",
    "KILL 55",
    "RECONFIGURE",
    "RECONFIGURE WITH OVERRIDE",
    "EXEC sp_configure 'show advanced options', 1; RECONFIGURE",
    "EXEC sys.sp_executesql @stmt = N'select 1'",
    "sp_who",
    "sp_who2 'active'",
    "SELECT * FROM sys.objects WHERE name = N'x' AND schema_id = SCHEMA_ID(N'dbo')",
    "SELECT SERVERPROPERTY('ProductVersion'), CONVERT(sysname, SERVERPROPERTY('servername'))",
    "SELECT * FROM fn_my_permissions(NULL, 'DATABASE')",
    "SELECT name FROM sys.databases WHERE name NOT IN ('master','tempdb') ORDER BY 1",
    "INSERT INTO t DEFAULT VALUES",
    "INSERT INTO t (a, b) VALUES (1, 'x'), (2, 'y')",
    "INSERT t VALUES (1)",
    "INSERT INTO t (a) SELECT a FROM u",
    "INSERT INTO t (a) SELECT TOP 5 a FROM u ORDER BY a",
    "INSERT TOP (5) INTO t (a) SELECT a FROM u",
    "INSERT INTO dbo.[t] ([a], [b]) VALUES (N'x', CAST('2020-01-01T00:00:00' AS datetime2))",
    "INSERT INTO t (a) VALUES (DEFAULT)",
    "INSERT INTO t (a) VALUES ((SELECT 1))",
    "UPDATE t SET a = 1, b = b + 1 FROM t INNER JOIN u ON t.id = u.id WHERE u.x = 1",
    "UPDATE t SET a = DEFAULT",
    "UPDATE t SET @v = a WHERE id = 1",
    "UPDATE t SET @v = a = 5 WHERE id = 1",
    "UPDATE TOP (5) t SET a = 1",
    "UPDATE u SET u.a = 1 FROM t AS u WHERE u.id = 1",
    "UPDATE t SET a += 1, b |= 2 OPTION (RECOMPILE)",
    "DELETE t WHERE id = 1",
    "DELETE FROM t",
    "DELETE TOP (5) FROM t WHERE a = 1",
    "DELETE a FROM t a INNER JOIN u ON a.id = u.id",
    "DELETE FROM t OUTPUT deleted.id",
    "SELECT * FROM OPENQUERY(srv, 'select 1')",
    "EXEC('CREATE TABLE t (a int)')",
    "EXEC sp_rename 'dbo.t.a', 'b', 'COLUMN'",
    "SET @x = (SELECT COUNT(*) FROM t)",
    "SET @x = CASE WHEN @y = 1 THEN 'a' ELSE 'b' END",
    "SELECT @@SERVERNAME, @@LANGUAGE, @@MAX_CONNECTIONS, @@MICROSOFTVERSION, @@NESTLEVEL, @@PROCID",
    "SELECT @x.value('(/a/@id)[1]', 'int'), @x.query('/a'), @x.exist('/a[@id=1]')",
    "SELECT n.value('.', 'varchar(10)') FROM @x.nodes('/a/b') AS t(n)",
    "SELECT $ROWGUID, $IDENTITY FROM t",
    "SELECT * FROM t WHERE a = 1 AND b = 2;",
    "SELECT 1;;;",
    ";",
    "",
    "-- only a comment",
    "/* only block */",
    "SELECT 1 -- trailing",
    "SELECT\t1\r\n,\r\n2",
    "ALTER AUTHORIZATION ON DATABASE::d TO sa",
    "EXEC sp_addlinkedserver 's'",
    "DECLARE @a int; SET @a = 1; SELECT @a",
    "DECLARE @a int\nSET @a = 1\nSELECT @a",
    "DECLARE @a int SET @a = 1 SELECT @a",
    "SELECT 1 SELECT 2",
    "CREATE TABLE t (a int) INSERT INTO t VALUES (1)",
    "SELECT * FROM t WHERE a = 1 DELETE FROM t",
    "IF 1 = 1 PRINT 'a' ELSE PRINT 'b'",
    "LABEL1: PRINT 1",
    "sp_help 't'",
    "EXEC dbo.p @a = 1, @b = 'x'",
    "EXEC [dbo].[p] @a",
    "EXEC dbo.p DEFAULT",
    "EXEC dbo.p @a = DEFAULT",
    "SELECT CONVERT(varchar, GETDATE(), 112), DATEADD(day, 1, GETDATE()), DATEDIFF(day, a, b), DATEPART(yy, a), DATENAME(month, a)",
    "SELECT CONVERT(varchar(10), a, 120) + N'x' + CONVERT(nvarchar(max), b)",
    "SELECT COALESCE(a, b, c), NULLIF(a, b), ISNULL(a, 0)",
    "SELECT CAST(a AS varchar(10)) COLLATE SQL_Latin1_General_CP1_CI_AS",
    "SELECT * FROM t WHERE a COLLATE Latin1_General_BIN = b",
    "SELECT a AS 'x y', b AS \"z w\" FROM t",
    "SELECT 'x' AS [ ], 1 AS [select]",
    "SELECT [select], [from] FROM [table]",
    "SELECT * FROM [dbo].[t] AS [x] WHERE [x].[a] = 1",
    "SELECT a FROM t WHERE a = -1 AND b = - 1 AND c = +1 AND d = 1 - -1",
    "SELECT 1+1, 1 +1, 1- 1, a-1, a -1",
    "SELECT 1e3, 1e+3, 1.5E-3, 1.e3",
    "SELECT 12345678901234567890, 0.1234567890123456789012345678901234567",
    "SELECT 0x00, 0xFF, 0x1, 0Xab, 0xDEADBEEF, 0x, 1.5e3, 1e5, 1E-5, .5, 5., $10.50, $.5",
];

// PAR: sintaxes ainda NÃO suportadas (pendentes, documentadas no relatório r_par.md):
// "SELECT * FROM t TABLESAMPLE (10 PERCENT)",
// "SELECT geography::Point(1, 2, 4326).Lat",
// "CREATE TABLE t (a int, INDEX ix NONCLUSTERED (a))",
// "CREATE TABLE t (a int, INDEX ix (a) WHERE a > 1)",
// "CREATE TABLE t (a int, b int, PRIMARY KEY (a, b), PERIOD FOR SYSTEM_TIME (s, e))",
// "CREATE TABLE t (a datetime2 GENERATED ALWAYS AS ROW START, b datetime2 GENERATED ALWAYS AS ROW END, PERIOD FOR SYSTEM_TIME (a, b)) WITH (SYSTEM_VERSIONING = ON)",
// "CREATE TRIGGER tr ON DATABASE FOR CREATE_TABLE AS SELECT 1",
// "CREATE TYPE dbo.tvp AS TABLE (a int, INDEX ix (a))",
// "ALTER LOGIN l WITH PASSWORD = 'x' OLD_PASSWORD = 'y'",
// "ALTER SERVER ROLE sysadmin ADD MEMBER l",
// "CREATE SERVER ROLE sr",
// "DECLARE @c CURSOR; SET @c = CURSOR FOR SELECT 1; OPEN @c; FETCH NEXT FROM @c INTO @a; CLOSE @c; DEALLOCATE @c",
// "DELETE FROM t WHERE CURRENT OF c",
// "BULK INSERT t FROM 'x.csv' WITH (FIELDTERMINATOR = ',')",
// "SELECT * FROM OPENROWSET(BULK 'x.csv', SINGLE_CLOB) AS x",
// "SET @c = CURSOR FOR SELECT 1",
// "DECLARE @x xml = '<a/>'; SET @x.modify('insert <b/> into (/a)[1]')",
// "WITH XMLNAMESPACES ('u' AS ns) SELECT 1 AS [ns:a] FOR XML PATH",
// "CREATE XML SCHEMA COLLECTION x AS N'<xs/>'",

fn attach_of(sql: &str) -> (String, Vec<String>, bool) {
    let _g = lock_err_line();
    match parse_sql(sql).unwrap().remove(0) {
        Statement::AttachDatabase { name, files, rebuild_log } => (name, files, rebuild_log),
        other => panic!("not AttachDatabase: {:?}", other),
    }
}

#[test]
fn par_attach_database() {
    let (n, f, r) = attach_of("CREATE DATABASE NG_ADM ON (FILENAME = 'E:\\bkContext\\NG_ADM.mdf'), (FILENAME = 'E:\\bkContext\\NG_ADM_log.ldf') FOR ATTACH");
    assert_eq!((n.as_str(), r), ("NG_ADM", false));
    assert_eq!(f, vec!["E:\\bkContext\\NG_ADM.mdf", "E:\\bkContext\\NG_ADM_log.ldf"]);

    let (_, f, r) = attach_of("create database d on primary (name = d, filename = N'E:\\x.mdf', size = 8MB, maxsize = UNLIMITED, filegrowth = 64MB) for attach");
    assert_eq!((f, r), (vec!["E:\\x.mdf".to_string()], false));

    let (_, f, r) = attach_of("CREATE DATABASE d ON (FILENAME = N'E:\\My Data\\d.mdf') FOR ATTACH_REBUILD_LOG");
    assert_eq!((f, r), (vec!["E:\\My Data\\d.mdf".to_string()], true));

    let (_, f, _) = attach_of("CREATE DATABASE d ON PRIMARY (FILENAME = 'a.mdf'), (FILENAME = 'b.ndf') LOG ON (FILENAME = 'c.ldf') FOR ATTACH WITH ENABLE_BROKER");
    assert_eq!(f, vec!["a.mdf", "b.ndf", "c.ldf"]);
}

#[test]
fn par_create_database_unchanged() {
    let _g = lock_err_line();
    let st = parse_sql("CREATE DATABASE d ON PRIMARY (NAME = d, FILENAME = 'x.mdf', SIZE = 8MB) LOG ON (NAME = d_log, FILENAME = 'x.ldf') COLLATE Latin1_General_CI_AS").unwrap();
    assert!(matches!(&st[0], Statement::CreateDatabase { name, .. } if name == "d"));
}

#[test]
fn par_syntax_all_parse() {
    let _g = lock_err_line();
    let mut fails = Vec::new();
    for sql in SYNTAX {
        let sql = sql.to_string();
        let r = std::panic::catch_unwind(|| parse_batches(&sql));
        match r {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => fails.push(format!("{} => {}", sql.replace('\n', "\\n"), e)),
            Err(_) => fails.push(format!("{} => PANIC", sql)),
        }
    }
    let out = fails.join("\n");
    if let Ok(p) = std::env::var("PAR_OUT") {
        let _ = std::fs::write(p, &out);
    }
    assert!(fails.is_empty(), "{} falhas:\n{}", fails.len(), out);
}

// PAR: mede o uso de pilha do parser numa thread de 2 MB (pilha do worker tokio).
#[test]
fn par_stack_probe() {
    let n: usize = std::env::var("PAR_N").ok().and_then(|v| v.parse().ok()).unwrap_or(10);
    let sql = format!("SELECT {}1{}", "(".repeat(n), ")".repeat(n));
    let h = std::thread::Builder::new().stack_size(2 * 1024 * 1024).spawn(move || parse_sql(&sql).is_ok()).unwrap();
    assert!(h.join().unwrap());
}

fn err_of(sql: &str) -> (i32, String, Option<usize>) {
    let _guard = lock_err_line();
    cassql_sql_lexer::reset_error_line();
    match parse_batches(sql) {
        Err(cassql_core::CasError::Sql { number, message }) => {
            (number, message, cassql_sql_lexer::take_error_line())
        }
        other => panic!("esperava erro SQL para `{}`: {:?}", sql, other.map(|_| ())),
    }
}

#[test]
fn par_error_format_and_line() {
    let (n, m, l) = err_of("SELECT 1\nFROM t\nWHERE a = (1 + )");
    assert_eq!((n, m.as_str(), l), (102, "Incorrect syntax near ')'.", Some(3)));
    // palavra reservada => 156
    let (n, m, _) = err_of("SELECT * FROM WHERE a = 1");
    assert_eq!(n, 156);
    assert_eq!(m, "Incorrect syntax near the keyword 'WHERE'.");
    // aspas abertas => 105
    let (n, m, l) = err_of("SELECT 1\nSELECT 'abc");
    assert_eq!(n, 105);
    assert!(m.starts_with("Unclosed quotation mark after the character string 'abc"), "{}", m);
    assert_eq!(l, Some(2));
    // comentário aberto => 113
    let (n, _, _) = err_of("SELECT 1 /* x");
    assert_eq!(n, 113);
    // a linha é relativa ao lote (depois do GO)
    let (n, _, l) = err_of("SELECT 1\nGO\n\n\nSELECT FROM");
    assert_eq!(n, 156);
    assert_eq!(l, Some(3));
    // SET LOCK_TIMEOUT só aceita número inteiro
    for sql in ["DECLARE @p int = 1; SET LOCK_TIMEOUT @p", "SET LOCK_TIMEOUT abc", "SET LOCK_TIMEOUT 3000000000", "SET LOCK_TIMEOUT 1.5"] {
        assert_eq!(err_of(sql).0, 102, "{sql}");
    }
    assert!(parse_batches("SET LOCK_TIMEOUT 0; SET LOCK_TIMEOUT -1; SET LOCK_TIMEOUT 2147483647").is_ok());
    // fim de lote
    let (n, m, _) = err_of("SELECT (1 + 2");
    assert_eq!(n, 102);
    assert!(m.starts_with("Incorrect syntax near"), "{}", m);
}

#[test]
fn par_whole_script_fails_when_one_batch_is_bad() {
    let _g = lock_err_line();
    // o SQL Server não executa nada se um dos lotes tem erro de sintaxe
    assert!(parse_batches("CREATE TABLE a (x int)\nGO\nSELECT FROM\nGO\nSELECT 2").is_err());
}

#[test]
fn par_deep_nesting_is_an_error_not_a_crash() {
    let _g = lock_err_line();
    let h = std::thread::Builder::new()
        .stack_size(256 * 1024 * 1024)
        .spawn(|| {
            let deep = format!("SELECT {}1{}", "(".repeat(5000), ")".repeat(5000));
            let e = parse_sql(&deep).unwrap_err();
            assert!(matches!(e, cassql_core::CasError::Sql { number: 191, .. }), "{:?}", e);
            let chain = format!("SELECT 1 WHERE {}", (0..20000).map(|i| format!("1={}", i)).collect::<Vec<_>>().join(" OR "));
            let e = parse_sql(&chain).unwrap_err();
            assert!(matches!(e, cassql_core::CasError::Sql { number: 8631, .. }), "{:?}", e);
            let nots = format!("SELECT 1 WHERE {}1=1", "NOT ".repeat(5000));
            assert!(parse_sql(&nots).is_err());
            let begins = format!("{}SELECT 1;{}", "BEGIN ".repeat(2000), " END".repeat(2000));
            assert!(parse_sql(&begins).is_err());
            // dentro do limite continua parseando
            assert!(parse_sql(&format!("SELECT {}1{}", "(".repeat(20), ")".repeat(20))).is_ok());
        })
        .unwrap();
    h.join().unwrap();
}

#[test]
fn par_desugar_shapes() {
    // TRIM(chars FROM s) => TRIM(chars, s); LEADING/TRAILING => LTRIM/RTRIM(s, chars)
    let s = parse_sql("SELECT TRIM('x' FROM s), TRIM(LEADING 'x' FROM s), TRIM(TRAILING FROM s), TRIM(s)").unwrap();
    let dump = format!("{:?}", s);
    assert!(dump.contains("\"TRIM\"") && dump.contains("\"LTRIM\"") && dump.contains("\"RTRIM\""), "{}", dump);
    // PARSE => CAST(PARSE(s, tipo [, cultura]) AS tipo) ; TRY_PARSE => TRY_CAST(TRY_PARSE(...))
    let d = format!("{:?}", parse_sql("SELECT PARSE('1' AS int USING 'en-US'), TRY_PARSE('x' AS int)").unwrap());
    assert!(
        d.contains("try_cast: true")
            && d.contains("try_cast: false")
            && d.contains("\"PARSE\"")
            && d.contains("\"TRY_PARSE\"")
            && d.contains("\"en-US\""),
        "{}",
        d
    );
    // xml .value => CAST(XML_VALUE(x, path) AS tipo)
    let d = format!("{:?}", parse_sql("SELECT @x.value('(/a)[1]', 'int'), t.x.exist('/a')").unwrap());
    assert!(d.contains("XML_VALUE") && d.contains("XML_EXIST"), "{}", d);
    // JSON_OBJECT achatado + ABSENT ON NULL
    let d = format!("{:?}", parse_sql("SELECT JSON_OBJECT('a':1, 'b':NULL ABSENT ON NULL)").unwrap());
    assert!(d.contains("ABSENT ON NULL"), "{}", d);
    // OPENJSON WITH => tabela derivada com JSON_VALUE/JSON_QUERY
    let d = format!("{:?}", parse_sql("SELECT * FROM OPENJSON(@j) WITH (id int '$.id', o nvarchar(max) '$.o' AS JSON) AS x").unwrap());
    assert!(d.contains("JSON_VALUE") && d.contains("JSON_QUERY"), "{}", d);
    // NEXT VALUE FOR => NEXT_VALUE_FOR('seq') com OVER
    let d = format!("{:?}", parse_sql("SELECT NEXT VALUE FOR dbo.sq OVER (ORDER BY id) FROM t").unwrap());
    assert!(d.contains("NEXT_VALUE_FOR") && d.contains("dbo.sq"), "{}", d);
    // i64::MIN em CREATE SEQUENCE
    assert!(parse_sql("CREATE SEQUENCE s MINVALUE -9223372036854775808 MAXVALUE 9223372036854775807").is_ok());
    // GROUP BY ... WITH ROLLUP
    let d = format!("{:?}", parse_sql("SELECT a, SUM(b) FROM t GROUP BY a WITH ROLLUP").unwrap());
    assert!(d.contains("Rollup"), "{}", d);
}

/// Fuzz determinístico: variações de caixa/espaço/comentário de scripts reais devem dar o mesmo
/// resultado (ok/erro e mesmo AST) e nunca entrar em pânico.
#[test]
fn par_fuzz_case_whitespace_comments() {
    let _g = lock_err_line();
    let base = [
        "CREATE TABLE [dbo].[t]([id] [int] IDENTITY(1,1) NOT NULL, [n] [nvarchar](50) NULL, CONSTRAINT [PK_t] PRIMARY KEY CLUSTERED ([id] ASC)) ON [PRIMARY]",
        "ALTER TABLE [dbo].[f] WITH CHECK ADD CONSTRAINT [FK] FOREIGN KEY([a]) REFERENCES [dbo].[t] ([id]) ON DELETE CASCADE",
        "CREATE PROCEDURE dbo.p @a int = 1, @r int OUTPUT AS BEGIN SET NOCOUNT ON; SELECT @r = @a + 1; END",
        "SELECT TOP 5 a, SUM(b) OVER (PARTITION BY c ORDER BY d ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) FROM t WHERE x IN (1,2) ORDER BY a DESC",
        "INSERT [dbo].[t] ([id], [n]) VALUES (1, N'x''y'), (2, NULL)",
        "IF NOT EXISTS (SELECT * FROM sys.objects WHERE object_id = OBJECT_ID(N'[dbo].[t]')) BEGIN SELECT 1 END ELSE BEGIN SELECT 2 END",
    ];
    // gerador pseudo-aleatório determinístico (LCG)
    let mut seed: u64 = 0x2545F4914F6CDD1D;
    let mut next = move || {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (seed >> 33) as usize
    };
    for sql in base {
        let reference = parse_sql(sql).unwrap_or_else(|e| panic!("base não parseia: {} => {}", sql, e));
        for _ in 0..170 {
            let mut out = String::new();
            let mut in_str = false;
            let mut in_br = false;
            for ch in sql.chars() {
                match ch {
                    '\'' => in_str = !in_str,
                    '[' if !in_str => in_br = true,
                    ']' if !in_str => in_br = false,
                    _ => {}
                }
                if ch == ' ' && !in_str && !in_br {
                    out.push_str(match next() % 6 {
                        0 => "  ",
                        1 => "\n",
                        2 => "\r\n\t",
                        3 => " /* c */ ",
                        4 => " -- c\n",
                        _ => " ",
                    });
                } else if ch.is_ascii_alphabetic() && !in_str && !in_br && next() % 2 == 0 {
                    out.push(if ch.is_ascii_uppercase() { ch.to_ascii_lowercase() } else { ch.to_ascii_uppercase() });
                } else {
                    out.push(ch);
                }
            }
            let r = std::panic::catch_unwind(|| parse_sql(&out));
            let got = r.unwrap_or_else(|_| panic!("PANIC em: {:?}", out)).unwrap_or_else(|e| panic!("falhou: {:?} => {}", out, e));
            // identificadores mudam de caixa, então só o formato (número de comandos) é comparado
            assert_eq!(got.len(), reference.len(), "{:?}", out);
        }
    }
}

/// Lixo aleatório (bytes/tokens) nunca pode causar pânico.
#[test]
fn par_fuzz_garbage_no_panic() {
    let _g = lock_err_line();
    let toks = ["SELECT", "(", ")", ",", "'", "[", "]", "\"", "--", "/*", "*/", "@x", "1", "0x", ".", "::", "$", "BEGIN", "END", "CASE", "WHEN", "WITH", "OVER", "FROM", "JOIN", "ON", "GO", "\n", ";", "=", "+", "-", "NULL", "CREATE", "TABLE", "AS", "IF", "EXEC", "OUTPUT", "INTO", "TOP", "OPENJSON", "TRIM", "JSON_OBJECT", ":"];
    let mut seed: u64 = 99;
    let mut next = move || {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (seed >> 33) as usize
    };
    for _ in 0..4000 {
        let n = 1 + next() % 24;
        let s: String = (0..n).map(|_| toks[next() % toks.len()]).collect::<Vec<_>>().join(" ");
        let r = std::panic::catch_unwind(|| {
            let _ = parse_batches(&s);
        });
        assert!(r.is_ok(), "PANIC em: {:?}", s);
    }
}

/// Script grande (20 mil INSERTs) deve ser analisado em segundos (sem comportamento quadrático).
#[test]
fn par_big_script_is_fast() {
    let mut s = String::from("CREATE TABLE t (id int, n nvarchar(50))\nGO\n");
    for i in 0..20000 {
        s.push_str(&format!("INSERT [dbo].[t] ([id], [n]) VALUES ({}, N'linha {} com texto ''aspas'' e mais texto para engordar')\nGO\n", i, i));
    }
    let t0 = std::time::Instant::now();
    let b = parse_batches(&s).unwrap();
    let dt = t0.elapsed();
    assert_eq!(b.len(), 20001);
    eprintln!("PAR_PERF lotes: {} bytes em {:?}", s.len(), dt);
    assert!(dt.as_secs() < 20, "lento: {:?} para {} bytes", dt, s.len());
    // um único lote com 20 mil INSERTs (sem GO)
    let one: String = s.replace("GO\n", "");
    let t0 = std::time::Instant::now();
    let b = parse_sql(&one).unwrap();
    assert_eq!(b.len(), 20001);
    assert!(t0.elapsed().as_secs() < 20, "lento (lote único): {:?}", t0.elapsed());
}

/// PAR: utilitário de diagnóstico: `PAR_FILE=x.sql cargo test -p cassql-sql-parser par_file -- --nocapture`
/// parseia o arquivo (lotes separados por GO) e escreve em `PAR_FILE.err` o primeiro erro por lote.
#[test]
fn par_file() {
    let Ok(p) = std::env::var("PAR_FILE") else { return };
    let txt = std::fs::read_to_string(&p).unwrap();
    let mut out = String::new();
    for (i, (skip, b)) in cassql_sql_lexer::split_batches_with_lines(&txt).into_iter().enumerate() {
        cassql_sql_lexer::reset_error_line();
        cassql_sql_lexer::set_line_base(skip);
        let r = parse_sql(&b);
        cassql_sql_lexer::set_line_base(0);
        if let Err(e) = r {
            let line = cassql_sql_lexer::take_error_line();
            let l = line.unwrap_or(1);
            let ctx: Vec<&str> = b.lines().skip(l.saturating_sub(skip).saturating_sub(2)).take(3).collect();
            out.push_str(&format!("lote {} linha {:?}: {}\n   ...{}\n", i + 1, line, e, ctx.join(" | ")));
        }
    }
    std::fs::write(format!("{}.err", p), out).unwrap();
}

/// PAR (rodada 2): sintaxes pedidas pelo orquestrador. Cada uma deve parsear.
const SYNTAX2: &[&str] = &[
    "SELECT SYSDATETIMEOFFSET() AT TIME ZONE 'UTC'",
    "SELECT d AT TIME ZONE 'UTC' AT TIME ZONE 'E. South America Standard Time' FROM t",
    "SELECT CAST(d AS datetime2) AT TIME ZONE @tz",
    "SELECT (d AT TIME ZONE 'UTC') + 1",
    "DECLARE @c CURSOR; SET @c = CURSOR FOR SELECT 1; OPEN @c; FETCH NEXT FROM @c INTO @a; CLOSE @c; DEALLOCATE @c",
    "DECLARE @c CURSOR; SET @c = CURSOR LOCAL FAST_FORWARD READ_ONLY FOR SELECT a FROM t",
    "SET @c = CURSOR SCROLL DYNAMIC FOR SELECT a FROM t FOR UPDATE OF a",
    "DELETE FROM t WHERE CURRENT OF c",
    "UPDATE t SET a = 1 WHERE CURRENT OF c",
    "UPDATE t SET a = 1 WHERE CURRENT OF GLOBAL c",
    "SELECT a FROM t FOR XML AUTO",
    "SELECT a FROM t FOR XML AUTO, TYPE",
    "SELECT a FROM t FOR XML AUTO, ELEMENTS, ROOT('r')",
    "SELECT a FROM t FOR XML RAW('x'), TYPE",
    "SELECT a FROM t FOR XML PATH(''), TYPE",
    "SELECT 1 AS Tag, NULL AS Parent, a AS [t!1!a] FROM t FOR XML EXPLICIT",
    "SELECT 1 AS Tag, NULL AS Parent, a AS [t!1!a] FROM t FOR XML EXPLICIT, TYPE",
    "ALTER SERVER ROLE sysadmin ADD MEMBER l",
    "ALTER SERVER ROLE [dbcreator] DROP MEMBER [l]",
    "CREATE TABLE t (a int, INDEX ix NONCLUSTERED (a))",
    "CREATE TABLE t (a int, b int, INDEX ix (a ASC, b DESC) INCLUDE (b))",
    "CREATE TABLE t (a int, INDEX ix (a) WHERE a > 1)",
    "CREATE TABLE t (a int, INDEX ix CLUSTERED (a) WITH (FILLFACTOR = 80))",
    "CREATE TYPE dbo.tvp AS TABLE (a int, INDEX ix (a))",
    "CREATE TABLE t (a int, b int, PRIMARY KEY (a, b), PERIOD FOR SYSTEM_TIME (s, e))",
    "CREATE TABLE t (id int PRIMARY KEY, vf datetime2 GENERATED ALWAYS AS ROW START NOT NULL, vt datetime2 GENERATED ALWAYS AS ROW END NOT NULL, PERIOD FOR SYSTEM_TIME (vf, vt)) WITH (SYSTEM_VERSIONING = ON (HISTORY_TABLE = dbo.t_hist))",
    "CREATE TABLE t (id int, vf datetime2 GENERATED ALWAYS AS ROW START HIDDEN, vt datetime2 GENERATED ALWAYS AS ROW END HIDDEN, PERIOD FOR SYSTEM_TIME (vf, vt)) WITH (SYSTEM_VERSIONING = ON)",
    "ALTER TABLE t SET (SYSTEM_VERSIONING = OFF)",
    "ALTER TABLE t ADD PERIOD FOR SYSTEM_TIME (s, e)",
    "ALTER TABLE t DROP PERIOD FOR SYSTEM_TIME",
    "SELECT * FROM t TABLESAMPLE (10 PERCENT)",
    "SELECT * FROM t TABLESAMPLE SYSTEM (1000 ROWS) REPEATABLE (5)",
    "SELECT * FROM t AS x TABLESAMPLE (10 PERCENT) WHERE x.a = 1",
    "SELECT SUM(a) OVER w FROM t WINDOW w AS (ORDER BY c)",
    "SELECT SUM(a) OVER (w ROWS UNBOUNDED PRECEDING), AVG(a) OVER w2 FROM t WINDOW w AS (PARTITION BY b ORDER BY c), w2 AS (w)",
    "SELECT SUM(a) OVER w FROM t WHERE x = 1 GROUP BY a HAVING SUM(a) > 1 WINDOW w AS (ORDER BY a) ORDER BY 1",
];

#[test]
fn par_syntax_round2_parse() {
    let _g = lock_err_line();
    let mut fails = Vec::new();
    for sql in SYNTAX2 {
        match std::panic::catch_unwind(|| parse_batches(sql)) {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => fails.push(format!("{} => {}", sql, e)),
            Err(_) => fails.push(format!("{} => PANIC", sql)),
        }
    }
    if let Ok(p) = std::env::var("PAR_OUT") {
        let _ = std::fs::write(p, fails.join("\n"));
    }
    assert!(fails.is_empty(), "{} falhas:\n{}", fails.len(), fails.join("\n"));
}

#[test]
fn par_round2_ast_shapes() {
    let _g = lock_err_line();
    let dump = |s: &str| format!("{:?}", parse_sql(s).unwrap());
    // AT TIME ZONE encadeado => AT_TIME_ZONE(AT_TIME_ZONE(d, 'UTC'), 'x')
    let d = dump("SELECT d AT TIME ZONE 'UTC' AT TIME ZONE 'x'");
    assert_eq!(d.matches("AT_TIME_ZONE").count(), 2, "{}", d);
    // SET @c = CURSOR ... FOR => DeclareCursor com nome "@c" e opções
    match &parse_sql("DECLARE @c CURSOR; SET @c = CURSOR LOCAL FAST_FORWARD FOR SELECT 1").unwrap()[1] {
        Statement::DeclareCursor { name, options, .. } => {
            assert_eq!(name, "@c");
            assert!(options.iter().any(|o| o == "LOCAL") && options.iter().any(|o| o == "FAST_FORWARD"), "{:?}", options);
        }
        other => panic!("{:?}", other),
    }
    // WHERE CURRENT OF c => CURRENT_OF('c')
    let d = dump("DELETE FROM t WHERE CURRENT OF GLOBAL c");
    assert!(d.contains("CURRENT_OF") && d.contains("\"c\""), "{}", d);
    // WINDOW nomeada resolvida no OVER (partition/order copiados)
    let d = dump("SELECT SUM(a) OVER w FROM t WINDOW w AS (PARTITION BY b ORDER BY c)");
    assert!(d.contains("partition_by: [Identifier(\"b\")]") && d.contains("order_by"), "{}", d);
    // índice inline: INCLUDE e WHERE chegam no CreateIndex
    match &parse_sql("CREATE TABLE t (a int, b int, INDEX ix (a DESC) INCLUDE (b) WHERE a > 1)").unwrap()[0] {
        Statement::Block(v) => match &v[1] {
            Statement::CreateIndex { include, where_clause, .. } => {
                assert_eq!(include, &vec!["b".to_string()]);
                assert!(where_clause.is_some());
            }
            other => panic!("{:?}", other),
        },
        other => panic!("{:?}", other),
    }
    // temporal: THROW 40000 claro (execução não suportada)
    for s in [
        "CREATE TABLE t (a int, vf datetime2 GENERATED ALWAYS AS ROW START, vt datetime2 GENERATED ALWAYS AS ROW END, PERIOD FOR SYSTEM_TIME (vf, vt)) WITH (SYSTEM_VERSIONING = ON)",
        "ALTER TABLE t ADD PERIOD FOR SYSTEM_TIME (s, e)",
    ] {
        match &parse_sql(s).unwrap()[0] {
            Statement::Throw { error_number: Some(Expr::Literal(Literal::Int(40000))), .. } => {}
            other => panic!("{} => {:?}", s, other),
        }
    }
    // SYSTEM_VERSIONING = OFF não é temporal
    assert!(matches!(&parse_sql("CREATE TABLE t (a int) WITH (DATA_COMPRESSION = PAGE)").unwrap()[0], Statement::CreateTable { .. }));
    // FOR XML AUTO/EXPLICIT/TYPE
    for s in ["SELECT a FROM t FOR XML AUTO, TYPE", "SELECT 1 AS Tag, NULL AS Parent FROM t FOR XML EXPLICIT, TYPE"] {
        match &parse_sql(s).unwrap()[0] {
            Statement::Query(q) => assert!(matches!(q.for_clause, Some(ForClause::Xml { .. })), "{}", s),
            other => panic!("{:?}", other),
        }
    }
    assert!(matches!(&parse_sql("ALTER SERVER ROLE sysadmin ADD MEMBER l").unwrap()[0], Statement::AlterServerRole { .. }));
}

#[test]
fn ledger_ligado_e_recusado() {
    for sql in [
        "CREATE TABLE t (id int) WITH (LEDGER = ON)",
        "CREATE TABLE t (id int) WITH (LEDGER = ON (APPEND_ONLY = ON))",
        "CREATE TABLE t (id int) WITH (SYSTEM_VERSIONING = ON, LEDGER = ON)",
        "CREATE TABLE t (id int) WITH LEDGER = ON",
    ] {
        let statements = parse_sql(sql).unwrap();
        assert!(matches!(&statements[0], Statement::CreateTable { ledger: Some(_), .. }), "{sql}: {statements:?}");
    }
    assert!(matches!(&parse_sql("CREATE DATABASE d WITH LEDGER = ON").unwrap()[0], Statement::CreateDatabase { ledger: true, .. }));
    assert!(matches!(&parse_sql("CREATE TABLE ledger (ledger int) WITH (LEDGER = OFF)").unwrap()[0], Statement::CreateTable { .. }));
    assert!(matches!(&parse_sql("CREATE DATABASE ledger WITH LEDGER = OFF").unwrap()[0], Statement::CreateDatabase { .. }));
}

/// A linha do erro de sintaxe é por thread: duas threads com erros em linhas diferentes não se misturam.
#[test]
fn par_error_line_is_thread_local() {
    let h1 = std::thread::spawn(|| {
        for _ in 0..200 {
            cassql_sql_lexer::reset_error_line();
            let _ = parse_batches("SELECT 1\nSELECT 2\nSELECT FROM");
            assert_eq!(cassql_sql_lexer::take_error_line(), Some(3));
        }
    });
    let h2 = std::thread::spawn(|| {
        for _ in 0..200 {
            cassql_sql_lexer::reset_error_line();
            let _ = parse_batches("SELECT FROM");
            assert_eq!(cassql_sql_lexer::take_error_line(), Some(1));
        }
    });
    h1.join().unwrap();
    h2.join().unwrap();
}

/// SSMS Propriedades do Servidor > Processadores (SMO AffinityInfo.DoAlter).
#[test]
fn par_alter_server_configuration_process_affinity() {
    let _g = lock_err_line();
    let one = |s: &str| parse_sql(s).unwrap().remove(0);
    assert_eq!(one("ALTER SERVER CONFIGURATION SET PROCESS AFFINITY CPU = AUTO"), Statement::AlterServerAffinity { cpus: None });
    assert_eq!(one("ALTER SERVER CONFIGURATION SET PROCESS AFFINITY CPU = 0 TO 2,5"), Statement::AlterServerAffinity { cpus: Some(vec![0, 1, 2, 5]) });
    assert_eq!(one("ALTER SERVER CONFIGURATION SET PROCESS AFFINITY NUMANODE = 0"), Statement::AlterServerAffinity { cpus: None });
    assert_eq!(one("ALTER SERVER CONFIGURATION SET DIAGNOSTICS LOG ON"), Statement::Block(Vec::new()));
    assert!(parse_sql("ALTER SERVER CONFIGURATION SET PROCESS AFFINITY CPU = 3 TO 1").is_err());
    assert!(matches!(one("ALTER SERVER ROLE sysadmin ADD MEMBER x"), Statement::AlterServerRole { .. }));
}

/// SSMS "Novo Banco de Dados" envia ALTER DATABASE SCOPED CONFIGURATION; não pode virar ALTER do banco 'SCOPED' (erro 911).
#[test]
fn par_alter_database_scoped_configuration_is_noop() {
    let _g = lock_err_line();
    for sql in [
        "ALTER DATABASE SCOPED CONFIGURATION SET LEGACY_CARDINALITY_ESTIMATION = Off;",
        "ALTER DATABASE SCOPED CONFIGURATION FOR SECONDARY SET MAXDOP = PRIMARY;",
        "ALTER DATABASE SCOPED CONFIGURATION CLEAR PROCEDURE_CACHE",
    ] {
        assert_eq!(parse_sql(sql).unwrap(), vec![Statement::Block(Vec::new())], "{sql}");
    }
    assert!(matches!(&parse_sql("ALTER DATABASE scoped SET RECOVERY FULL").unwrap()[0], Statement::AlterDatabase { name, .. } if name == "scoped"));
}
