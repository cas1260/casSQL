# casSQL

[![Release](https://img.shields.io/github/v/release/cas1260/casSQL?label=release)](https://github.com/cas1260/casSQL/releases/latest)
[![CI](https://github.com/cas1260/casSQL/actions/workflows/ci.yml/badge.svg)](https://github.com/cas1260/casSQL/actions/workflows/ci.yml)
[![License](https://img.shields.io/github/license/cas1260/casSQL)](LICENSE)

[Português](README.md) | **English**

**A relational database written in Rust that speaks the Microsoft SQL Server protocol and language.** SSMS, DBeaver, `sqlcmd` and the ODBC, JDBC and .NET drivers connect to it without a custom driver: casSQL implements **MS-TDS 7.4 / 8.0**, **T-SQL**, its own storage with **WAL** and **MVCC**, **`.bak`** backups, **RBAC** and **SQL Agent**. It ships with **cas Management Studio** (`casstudio`), a graphical tool in the style of SSMS, and installers for Windows, macOS and Linux.

> **Alpha / Beta.** Today it is suited to development, staging, automation and light workloads. **Do not use it as the only home of data you cannot afford to lose:** recovery has been tested with process crashes, but not with a physical power cut, and there are still known limits. Read the [Known limitations](#known-limitations) before deciding.

The linked documents (changelog, compatibility matrix, operations guide) are in Portuguese, and so are some server messages.

---

## Table of contents

- [Current status](#current-status)
- [What's new in 0.2.8](#whats-new-in-028)
- [What changed from 0.2.6 to 0.2.7](#what-changed-from-026-to-027)
- [What changed from 0.2.5 to 0.2.6](#what-changed-from-025-to-026)
- [What changed from 0.2.4 to 0.2.5](#what-changed-from-024-to-025)
- [What changed from 0.2.3 to 0.2.4](#what-changed-from-023-to-024)
- [What changed from 0.2.2 to 0.2.3](#what-changed-from-022-to-023)
- [What changed from 0.2.1 to 0.2.2](#what-changed-from-021-to-022)
- [What changed from 0.2.0 to 0.2.1](#what-changed-from-020-to-021)
- [What changed from 0.1.1 to 0.2.0](#what-changed-from-011-to-020)
- [Audit fixes](#audit-fixes)
- [Quick start](#quick-start)
- [What is in the project](#what-is-in-the-project)
- [Downloads](#downloads)
- [Installation](#installation-1)
  - [Docker](#docker)
- [Usage](#usage)
- [Bringing in a SQL Server database](#bringing-in-a-sql-server-database)
- [Main features](#main-features)
- [Verified compatibility](#verified-compatibility)
- [Security notes](#security-notes)
- [Known limitations](#known-limitations)
- [Building from source](#building-from-source)
- [Repository layout](#repository-layout)
- [Contributing](#contributing)
- [Publishing a new version](#publishing-a-new-version)
- [Documentation](#documentation)
- [License](#license)

---

## Current status

| | |
| :--- | :--- |
| **Version** | [`v0.2.8`](https://github.com/cas1260/casSQL/releases/tag/v0.2.8), 2027-01-01, for Windows, Linux and macOS. Previous: [`v0.2.7`](https://github.com/cas1260/casSQL/releases/tag/v0.2.7). |
| **New in `0.2.8`** | `RESTORE` of SQL Server 2016, 2019, 2022 and 2025 backups that are compressed, taken with the database in use, split into several files or differential, with keys, indexes and modules. Creating and changing tables in SSMS 19.2 and 20.2. See [what's new](#whats-new-in-028) and the [CHANGELOG](CHANGELOG.md#028---2027-01-01) (in Portuguese). |
| **`0.2.8` tests** | Results per system in the [release notes](https://github.com/cas1260/casSQL/releases/tag/v0.2.8). `RESTORE` of SQL Server 2016, 2019, 2022 and 2025 backups: 368 backups taken with the database in use, equal to the source; 275 refusal cases, all correct; 163 process crashes during the command, with no incomplete database left. Comparison of structure and values with the source: 48 cases, including a 545 MB database in the four versions, with no difference that the command does not report. SSMS 19.2 and 20.2 interface: creating and changing tables. |
| **Not tested in `0.2.8`** | The SSMS 21 and 22 graphical interface, physical power cut, FILESTREAM, a cluster on three separate computers, the macOS graphical installers and service, macOS on an Intel Mac, and the service on a Linux system with systemd. |
| **New in `0.2.7`** | Procedures, triggers and batches with several writes in the Raft cluster, and an availability group with a listener and manual failover. See [what changed](#what-changed-from-026-to-027) and the [CHANGELOG](CHANGELOG.md#027---2026-12-31) (in Portuguese). |
| **`0.2.7` tests** | Windows: 1,485 Rust tests passed, 0 failures and 72 ignored. Ubuntu 24.04: 1,433 passed, 0 failures and 67 ignored. macOS 27.3.1 (Apple Silicon): 1,433 passed, 0 failures and 69 ignored. Clippy with no errors on all three. On Windows, the C#, mTLS, node replacement and shard tests passed separately. Three-node cluster on a single computer, with crashes, network cuts (Linux) and JDBC 13.6.3. Measured on 2026-12-30 and 2026-12-31. |
| **Not tested in `0.2.7`** | A cluster on three separate computers, physical power cut, the macOS graphical installers and service, macOS on an Intel Mac, the service on a Linux system with systemd, and the SSMS graphical interface. |
| **New in `0.2.6`** | More queries, user database features and table options in the Raft cluster. Always On dashboard in casStudio, resumable initial copies and conversion of an existing server. See [what changed](#what-changed-from-025-to-026) and the [CHANGELOG](CHANGELOG.md#026---2026-12-29) (in Portuguese). |
| **New in `0.2.4`** | Service Broker, CLR (C#) and Ledger (blockchain), and fixes to temporary tables, computed columns, conversions and permissions. See what changed, what to check before upgrading and the limits in the [`CHANGELOG.md`](CHANGELOG.md#024---2026-12-28) (in Portuguese). |
| **New in `0.2.3`** | Bug-fix release: `MERGE` and constraints, locks and unique indexes, TDS and pool reset, interrupted DDL, permissions and the RPM package. See [what changed and the limits](#what-changed-from-022-to-023). |
| **`0.2.3` tests** | Windows: 1,091 Rust tests passed, 0 failures and 16 ignored. Ubuntu 24.04: 1,041 passed, 0 failures and 14 ignored. macOS 27.3.1 (M1 Pro): 1,041 passed, 0 failures and 14 ignored, on 2026-12-27. 313 interface tests; the three cluster tests that require OpenSSL passed separately; Clippy with no errors on both; 400 random crash scenarios on Ubuntu; SqlClient 8.0.0, ODBC 17 and 18, JDBC 13.6.3 and SMO 181.48.0 on Windows; data folders and backups from `0.2.0`, `0.2.1` and `0.2.2` checked with `DBCC CHECKDB`. Measured on 2026-12-27. |
| **Not tested in `0.2.3`** | The macOS graphical installers and service, macOS on an Intel Mac, the SSMS graphical interface, physical power cut, an end-to-end run of the `.exe` installer, the service on a Linux system with systemd, and the Docker image on a real Linux server or accessed from another computer. |
| **New in `0.2.2`** | Bug-fix release: log write failure, files held by another program, `ROLLBACK`, `sp_getapplock`, pool reset, `RESTORE`, cluster and permissions. It adds the `--listen-local-ips` option for `localhost` on Windows. See [what changed and the limits](#what-changed-from-021-to-022). |
| **`0.2.2` tests** | 996 Rust tests passed, 0 failures and 14 ignored; 313 interface tests; the three cluster tests that require OpenSSL passed separately; Clippy with no errors on Windows. Measured on 2026-12-25. Docker image tested on 2026-12-25, with Docker Desktop on Windows: 24 checks, 0 failures (start from scratch, keep data when recreated, crash with an open transaction, backup and `RESTORE`, `CHECKDB`, TLS and a `0.2.0` data folder). |
| **External drivers in `0.2.2`** | SqlClient, ODBC 17 and 18, JDBC and the SSMS SMO libraries were tested on Windows. |
| **Not tested in `0.2.2`** | Linux, macOS, the Docker image on a real Linux server or accessed from another computer, the SSMS graphical interface and physical power cut. |
| **New in `0.2.1`** | Bug-fix release: concurrent writes, deadlock, cancellation, crash recovery, `RESTORE`, indexed text search, `JOIN` between different types, and permissions. It also brings the [Docker](#docker) image `webfinan/cassql`. See [what changed](#what-changed-from-020-to-021). |
| **`0.2.1` tests** | 931 Rust tests passed, 0 failures and 13 ignored; the three cluster tests (sharding, node replacement and mTLS) were run separately and passed. All 13 interface test files passed. Clippy with no errors on Windows and Linux. With the executables from the Windows package: SqlClient, ODBC 17 and 18, JDBC and the SMO libraries; 8 sessions writing to the same row without losing a change; 12 process-crash scenarios without losing a committed row. Measured on 2026-12-24. |
| **Not tested in `0.2.1`** | Physical power cut, the SSMS graphical interface, and the Docker image on a real Linux server or accessed from another computer. |
| **New in `v0.1.1`** | Native Windows service · `datetime2(7)` with 100 ns precision · binary `json` and `vector` in TDS · `RESTORE` of Microsoft SQL Server `.bak` files (partial) · `FOR ATTACH` fixed. Details in [`CHANGELOG.md`](CHANGELOG.md). |
| **`v0.1.1` tests** | 466 passing, 0 failures, 4 ignored (they depend on real SQL Server files). Clippy with `--all-targets -D warnings` and no warnings. Measured on 2026-12-04, on Windows x64. |
| **New in `0.2.0`** | Server announced as SQL Server 2025 RTM (`17.0.1000.7`, level 170): `REGEXP_*`, fuzzy functions, `BASE64_*`, `UNISTR`, `\|\|`, `PRODUCT`, `JSON_*AGG`, permission checks in the procedural path and [Windows authentication](#windows-authentication) (SSPI over TLS, `FROM WINDOWS` logins). See the [audit fixes](#audit-fixes) and the [`CHANGELOG.md`](CHANGELOG.md). |
| **`0.2.0` tests** | 703 Rust tests and 313 JavaScript tests passed, 0 failures and 13 Rust tests ignored; three of those are cluster E2E tests (sharding, node replacement and mTLS), which run separately, in a manual or nightly job. Clippy with no errors on `--workspace --all-targets --locked -- -D warnings` on Windows, Linux and macOS, with Rust 1.100.1. Cargo emits 14 manifest warnings: 4 fields and 10 dependencies declared but unused. SMO library 181.48.0: 43 of 43 scenarios, against the candidate Windows ZIP. Measured on 2026-12-20 and 2026-12-21. |
| **Not certified in `0.2.0`** | Microsoft Entra on a real tenant (test issuer only), the SSMS 21/22 graphical interface, a login without `sysadmin` on a copy of real data, and Kerberos in a domain. macOS packages are neither signed nor notarized. |
| **T-SQL audit** | 462 commands: 247 `PASS`, 76 `PARTIAL`, 0 `FAIL`, 131 `UNSUPPORTED`, 8 `DEPRECATED`. Done on 2026-11-30, on `v0.1.0`, and **not repeated** on `v0.1.1` or `0.2.0`. Full scoreboard in the [Compatibility Matrix](docs/MATRIZ_COMPATIBILIDADE.md). |

> **Do not go back from `v0.1.1` to `v0.1.0` with the same data.** The on-disk format of dates and `vector` changed, and `v0.1.0` does not reject the new format: it opens the data folder without an error and returns `NULL` in place of the rows, and it restores a new `.bak` without a warning. The other direction works: `v0.1.1` reads `v0.1.0` data folders and `.bak` files (the values it wrote keep 6 decimal places). Take a backup before upgrading.

---

## What's new in 0.2.8

- **SQL Server backups:** `RESTORE` accepts `.bak` files from 2016, 2019, 2022 and 2025, compressed or not, taken with the database in use, split into several files, and differential. See [Bringing in a SQL Server database](#bringing-in-a-sql-server-database).
- **More of the database is imported:** keys, indexes, `DEFAULT`, `CHECK`, views, procedures, functions, triggers, sequences, synonyms, types and tables with `ROW` and `PAGE` compression. The `RESTORE` message lists what was left out, with name and reason.
- **Refusal instead of wrong data:** a backup that is damaged, truncated, encrypted or from another set is refused, and the existing database stays intact. A server crash during `RESTORE` leaves no incomplete database.
- **`RESTORE` without the weight of other databases:** indexes are built after the data, with a single write.
- **SSMS 19.2 and 20.2:** create and change tables in the designer.
- **Safer `FOR ATTACH`:** files that depend on the log, are incomplete or use TDE are refused.

**Before upgrading:**

- Stop the server and copy the data folder before installing.
- In 0.2.7 and earlier, a SQL Server backup taken with the database in use could be imported with the wrong row count and no warning. **Run those `RESTORE` commands again with 0.2.8.**
- In those versions, an incomplete `.mdf` could be attached with zero tables. Check the databases attached with `FOR ATTACH`.
- A script that sums `sys.partitions.rows` needs the filter `index_id IN (0, 1)`.

The full list and the limits are in [`CHANGELOG.md`](CHANGELOG.md#028---2027-01-01) (in Portuguese).

## What changed from 0.2.6 to 0.2.7

- **Extended T-SQL in the [experimental Raft cluster](#experimental-raft-cluster):** procedures, views, functions, triggers, `MERGE`, `OUTPUT`, temporary tables and batches with several writes. JDBC `setAutoCommit(false)` works.
- **Availability group:** creation, joining, manual failover, listener and read-only routing, through T-SQL or the casStudio dashboard.
- **Cluster maintenance:** certificate change for a replaced node without changing its ID, automatic removal of old engine copies, and stopping all nodes with a single request.
- **Fixes outside the cluster:** output parameters in JDBC and `sp_executesql`, a password that appeared in `sys.dm_exec_query_stats`, and Ledger verification with overlapping transactions.

**Before upgrading:** in a cluster coming from 0.2.6, the new features require `EXEC cassql_enable_raft_v4`, with every node on 0.2.7. After that, going back requires the backup.

The full list and the limits are in [`CHANGELOG.md`](CHANGELOG.md#027---2026-12-31) (in Portuguese).

## What changed from 0.2.5 to 0.2.6

- The [experimental Raft cluster](#experimental-raft-cluster) supports more queries, direct connections to user databases, and keys, constraints and indexes on `dbo` tables.
- casStudio has an Always On dashboard. The initial copy can exceed 1 GiB and resume after an interruption. An existing casSQL server can join a cluster without changing the source folder.
- Each node without sharding creates its first recovery snapshot shortly after joining. The leader's log and the dashboard warn when a node returns empty with the same ID.
- When the cluster refuses a command that needs the new format, the message gives the known reason and says when to retry a temporary refusal. In English casStudio, the description for “Check for object existence” is now translated.

## What changed from 0.2.4 to 0.2.5

**New:**

- **Query Store:** keeps the text, plan, duration, rows and executions of each query, and the history survives a restart. Off by default: turn it on per database with `ALTER DATABASE [database] SET QUERY_STORE = ON`. `sp_query_store_force_plan` forces a scan or an index seek.
- **Real error logs:** `sp_readerrorlog` and `xp_readerrorlog` read the server and Agent logs, filtered by text, period and order. `sp_enumerrorlogs` lists the files, and `sp_cycle_errorlog` and `sp_cycle_agent_errorlog` start a new one.
- **casStudio-only installer:** for Windows, macOS and Linux, with no server and no service.
- **casStudio:** reports of top consumers and regressed queries, Query Store in the database properties, and archived logs.
- **Language:** on Windows, the language chosen in the installer, English or Portuguese, now also applies to casStudio and to the service configurator. See [casStudio language](#casstudio-language).

**Fixes:**

- `decimal` division uses the precision of the declared type, as in SQL Server.
- Computed columns in views, CTEs, subqueries, unions and `VALUES` get the type of their expression.
- `CREATE` and `ALTER FUNCTION` refuse `#temp` tables (2772) and commands with side effects (443). A subquery in `OUTPUT` raises 10705.
- The silent installation on Windows accepts `/GENERATEPASSWORD` on its own.

**Watch out when upgrading:**

- Stop the server and copy the data folder before installing.
- `decimal` divisions may have more digits, and the last one may change: `2/3.0` gives `0.666666`. Check reports and equality comparisons.
- A script that recreates a function that writes to a table now fails with 443. Move the write to a procedure.

**Limits:** Query Store does not measure CPU, reads or waits, uses up to 32 MB for all databases, is not included in backups and, when on, makes very short queries slower. In the Raft cluster, Query Store and the log procedures raise error 40510.

The full list is in [`CHANGELOG.md`](CHANGELOG.md#025---2026-12-29) (in Portuguese).

## What changed from 0.2.3 to 0.2.4

- **Service Broker:** queues, services and conversations within a database, across databases and between casSQL servers ([guide](docs/SERVICE_BROKER.md), in Portuguese).
- **CLR (C#):** functions, procedures, aggregates, triggers and types in an isolated process, with .NET 10 ([guide](docs/CLR.md), in Portuguese).
- **Ledger:** tables with history, digest and verification ([guide](docs/LEDGER.md), in Portuguese).
- **Fixes:** types of computed columns, conversion when assigning variables, subqueries in `UPDATE` and `MERGE`, and permissions.

The upgrade warnings and the limits are in [`CHANGELOG.md`](CHANGELOG.md#024---2026-12-28) (in Portuguese).

## What changed from 0.2.2 to 0.2.3

**Main fixes:**

- `MERGE` runs triggers and accepts temporary tables and table variables; `WITH CHECK` validates existing rows.
- Locks and concurrency: read reservations, `READPAST`, isolation, deadlocks and `DEADLOCK_PRIORITY`. Unique indexes follow the collation, and parameterized queries can use the index.
- TDS discards a batch canceled while it is being sent, the pool reset restores the database and options, and the DMVs show the real IP and port.
- The log protects interrupted DDL, and the RPM package can be upgraded and removed.
- Security: unimplemented LEDGER is rejected, the pool closes the connection under `EXECUTE AS` without `REVERT`, and a `ROLLBACK` of permissions does not transfer them to recreated users or roles.

**Watch out when upgrading:**

- Waiting for a lock has no timeout by default; set `SET LOCK_TIMEOUT` when needed.
- Errors such as 245 end the batch; with `XACT_ABORT ON`, run `ROLLBACK` in the `CATCH` before writing.
- `ADD CONSTRAINT` can return 547 or 2714, `MERGE` now runs triggers, `IDENTITY` can skip numbers after a crash, and `sp_executesql` and `EXEC(...)` no longer see the caller's variables.
- `sp_executesql` returns 8114 when the value does not convert to the parameter type; before, it used the original value without a warning. `READPAST` with `HOLDLOCK` or `SERIALIZABLE`, or in a `SERIALIZABLE` or `READ UNCOMMITTED` session, returns 650.
- If you have the `0.2.2` RPM, you need a specific command to upgrade or remove it. The DEB now requires `libc6` 2.39 or newer.

**Limits:** triggers still share the caller's variables; table hints on the target of `UPDATE` and `DELETE` are ignored; the macOS graphical installers, the SSMS graphical interface and physical power cut have not been tested.

The full list, with the RPM commands, is in [`CHANGELOG.md`](CHANGELOG.md).

---

## What changed from 0.2.1 to 0.2.2

A release with fixes only. Details in [`CHANGELOG.md`](CHANGELOG.md) (in Portuguese).

- **Failure writing the transaction log:** the change no longer reaches the data file. Writes stay suspended until the server is restarted. Outside a cluster, reading continues, except after an interrupted `ROLLBACK` or a `COMMIT` with an undetermined result. In a cluster, the node shuts down and recovers when restarted, with the exceptions in the Cluster item below.
- **Data folder file held by another program:** on Windows, replacing the file is retried for a moment, except when the cluster applies the Raft log: in that case there is no retry, and the node shuts down. Outside a cluster, if it is still held, the command fails, and what it changed is either undone in memory or left for the next `COMMIT` (see the limits below). A refused `DROP INDEX` has no effect: the index remains valid.
- **`ROLLBACK` with a data folder file held, outside a cluster:** undoing a transaction could lose data: an undone `DROP TABLE` came back empty, and a change committed afterwards could disappear in a crash. `DROP INDEX` could report success without having taken effect. Now the undo is complete, or the server asks for a restart and finishes undoing when it opens. What changes for users:
  - if the undo stops halfway, the whole server stays suspended, with all databases, including for reads, until it is restarted;
  - a `ROLLBACK` undone in memory but not yet written reports success. It is written before the next `COMMIT` or before commands such as `DENY`, `DROP TABLE`, `DROP DATABASE` and `NEXT VALUE FOR`. When what is being undone is `CREATE`, `ALTER` or `DROP` and the file is held, a `ROLLBACK` to a savepoint fails and can be repeated once the file is released;
  - with a `ROLLBACK` still to be written and the file still held, `DENY`, `DROP TABLE`, `DROP DATABASE`, `NEXT VALUE FOR` and similar commands are refused, with no effect. `INSERT`, `UPDATE`, `DELETE` and `COMMIT` also fail until the file is released; with an explicit `COMMIT`, the transaction stays open.
- **`sp_getapplock`:** the session lock is released when the connection closes and on a pool reset. Outside a cluster, the reset now also applies when it keeps the transaction (`RESETCONNECTIONSKIPTRAN`) and when it arrives with `BeginTransaction`. If the previous transaction cannot be rolled back, the client gets an error and the connection is closed.
- **`RESTORE`:** a page that was already unreadable, and that the restored database does not use, no longer blocks the restore.
- **Permissions:** a command that was waiting for a table checks the permission again after the wait.
- **`localhost` on Windows:** new `--listen-local-ips` option, off by default. See [localhost on Windows](#localhost-on-windows).
- **Cluster:** a node that crashed while installing a snapshot or writing the log starts again, with three exceptions: a group member that does not have its own snapshot yet; a folder that already has three `engine-<uuid>` generations, when recovery needs to create another; and a learner (a new node replacing another) that crashes while installing its first snapshot, after switching the engine and before writing the new state. See [Experimental Raft cluster](#experimental-raft-cluster). A lagging node no longer stops before catching up with the leader because of a short write deadline.

**`0.2.2` limits:** the [0.2.2 history](CHANGELOG.md#022---2026-12-25) also lists issues corrected in the candidate. Limits that still apply include:

- **After a failure writing the log,** writes only resume when the server is restarted. If the error says the `COMMIT` result is undetermined, the transaction may have been committed: check the data after restarting, before repeating it.
- **`CREATE PROCEDURE`, `CREATE DATABASE` and similar commands** refused because of a held file may still take effect, and are written on the next `COMMIT`.
- **A damaged page with no owner** still shows up in `DBCC CHECKDB` after `RESTORE`.
- **`localhost`:** refusal of another computer has not yet been observed from a second real device.
- **Cluster, replica gone from the network:** with a log send pending to it, stopping the node may take about 2 s, or up to 34 s if the send is very large. A send close to 64 MiB on a slow network may be repeated without completing.

---

## What changed from 0.2.0 to 0.2.1

A bug-fix release, with no major new features. The details of each item, the warnings and the limits are in [`CHANGELOG.md`](CHANGELOG.md).

> **Before upgrading:** copy the data folder with the server stopped. The upgrade does not repair values that `0.2.0` already wrote incorrectly: check balances, stock levels and counters that several sessions change at the same time. The first start rebuilds the indexes and may take longer.

### Data and transactions

- **Concurrent writes:** two sessions on the same row no longer erase each other's change, and a rolled-back value does not return to the table.
- **Reads:** queries no longer show data another transaction has not committed yet.
- **Keys and FKs:** concurrent transactions no longer produce a duplicate key or a child row without a parent, and cascading deletes reach every level.
- **Deadlock (1205):** ends the victim's transaction, as in SQL Server.
- **`XACT_ABORT ON`:** also applies in a procedure called by the application.
- **Cancelling a query:** stops the whole batch and undoes the command in progress.
- **`SET LOCK_TIMEOUT` and `sp_getapplock`:** honor the requested timeout.
- **`KILL`:** interrupts the running command.
- **`OUTPUT ... INTO`:** honors the transaction and the constraints of the target table.

### Queries

- **Indexed text search:** also finds rows that differ only in letter case.
- **`JOIN` between different types:** finds the matching pairs; a number against text that does not convert now raises error 245.
- **`UPDATE`, `DELETE` and `MERGE`:** an ambiguous target is rejected.
- **`WHILE` and `GOTO`:** no longer stop at 100,000 iterations.

### Database structure

- **`ALTER TABLE`:** rewrites the existing rows, with no value in the wrong column.
- **`sp_rename`:** no longer deletes the object that already had the new name.
- **`ROLLBACK` of `CREATE`, `DROP` and indexes:** does not undo what another session committed.
- **Renaming a database:** users, permissions and keys follow it.
- **Database owner:** `ALTER AUTHORIZATION ON DATABASE` and `sp_changedbowner` work.
- **`READ_ONLY` and `OFFLINE`:** also reject writes coming from another database.

### Backup, crash and shutdown

- **Recovery after a crash:** fixed cases of lost, duplicated or unreadable rows and of a server that would not start.
- **`RESTORE`:** rebuilds the indexes, including unique ones.
- **Backup:** carries only committed data; an encrypted one can be restored, and an incomplete one is rejected.
- **Server shutdown:** finishes even with a long-running command in progress.

### Security

- **Permissions:** follow the object, not the name. Denied columns, views, roles and users are now checked in more commands.
- **SQL Agent:** creating and running jobs requires `sysadmin`.
- **Passwords:** no longer appear in the debug log.
- **Secret files on Windows:** access restricted to SYSTEM, Administrators and the owner.
- **TDE:** is rejected, instead of being accepted without encrypting anything.

### Installation

- **Docker:** ready-made image [`webfinan/cassql`](https://hub.docker.com/r/webfinan/cassql), with only the engine and the command line. See [how to run it](#docker).
- **casStudio:** follows the version number, with no visible change.

---

## What changed from 0.1.1 to 0.2.0

Summary of the changes in `0.2.0` relative to `v0.1.1`. For specific cases and differences from SQL Server, see also the [changelog](CHANGELOG.md) and the [known limitations](#known-limitations).

### SQL Server 2025 compatibility

- **Server identification:** `@@VERSION`, `SERVERPROPERTY`, PreLogin and LOGINACK announce SQL Server 2025 RTM (`17.0.1000.7`) instead of SQL Server 2022. The protocol is still MS-TDS 7.4 and 8.0.
- **Compatibility level 170:** default for new databases. `ALTER DATABASE ... SET COMPATIBILITY_LEVEL` accepts levels from 100 to 170 in steps of 10; invalid levels return 15048.
- **Catalog migration:** when opening older data, `tempdb`, `model` and `msdb` move to 170. `master` and user databases keep the recorded level; when that field does not exist, the legacy default is 160.
- **Internal version 998:** announced by the catalog and written to new native backups, together with major version 17. The `0.2.0` code still restores native backups from `0.1.1` (internal version 957).
- **SMO validation:** the library of SSMS 21 and 22 passed 43 of 43 scenarios; the libraries of SSMS 19.2 and 20.2 passed 15 of 15 per combination, with limits in script generation and in changing the compatibility level. The validation covers the libraries; see [Verified compatibility](#verified-compatibility).
- **Vector and optimized-locking metadata:** `sys.columns` and `sys.all_columns` report the dimension and base type of `vector` (`float32`). `sys.databases` exposes `is_optimized_locking_on`, always `0`: the optimization itself is not implemented.
- **Additional types in the catalog:** `TYPE_ID` and `TYPE_NAME` recognize `image`, `text`, `ntext`, `json`, `sql_variant`, `vector` and `sysname`.
- **External authentication identification:** `SERVERPROPERTY('IsExternalAuthenticationOnly')` returns `0`, because the server accepts SQL authentication.

### Backup, restore and integrity

- **Multiple files and filegroups:** importing through `.bak` and `FOR ATTACH` covers tables spread over `.ndf` files, partitions in different filegroups, LOBs in their own filegroup and read-only filegroups.
- **Partial `READ_WRITE_FILEGROUPS` backup:** `RESTORE DATABASE` imports the filegroups that are present. Tables from missing filegroups are skipped with a warning.
- **Locating `.ndf` files in `FOR ATTACH`:** when only the `.mdf` is given, the server tries to open the `.ndf` files at their recorded paths. If one is missing, error 5120 identifies the file.
- **Memory-optimized filegroup:** the reader accepts the container and imports the disk-based tables. Memory-optimized tables are skipped with a warning.
- **`RESTORE FILELISTONLY` metadata:** `IsReadOnly`, `IsPresent` and `BackupSizeInBytes` come from the Microsoft `.bak`. The memory-optimized container is identified as type `S`; removed files are no longer listed.
- **`DBCC CHECKPRIMARYFILE` file list:** files removed from the database no longer appear, even when they are still recorded in the `.mdf`.
- **Native restore:** `RESTORE` validates the data in a temporary folder before the swap. If the swap is interrupted, the `restore.pending.json` marker guides the recovery of the previous version before the catalog is opened.
- **Durable `COMMIT`:** the transaction's locks are held until the durable write is confirmed.
- **WAL recovery:** `Relocate` records the source and destination of moved rows, so that successive updates can be redone or undone. A failed checkpoint preserves the WAL. See the scope of the validation in [Known issues](#known-issues).
- **`MERGE` integrity:** changes record recovery information, honor foreign-key actions and are reverted on a unique-index conflict.
- **Visibility under `READ COMMITTED`:** rows inserted and deleted by another transaction that is still open no longer appear in reads.

### T-SQL and performance

- **Regular expressions:** `REGEXP_LIKE`, `REGEXP_REPLACE`, `REGEXP_SUBSTR`, `REGEXP_INSTR`, `REGEXP_COUNT`, `REGEXP_MATCHES` and `REGEXP_SPLIT_TO_TABLE`, with resource limits and cancellation. `REGEXP_LIKE` and the two table functions require level 170.
- **Base64:** `BASE64_ENCODE` and `BASE64_DECODE` convert between bytes and Base64 text; invalid input when decoding returns 9803.
- **Unicode escapes:** `UNISTR` converts escape sequences into Unicode characters and validates invalid escapes.
- **Approximate text comparison:** `EDIT_DISTANCE`, `EDIT_DISTANCE_SIMILARITY`, `JARO_WINKLER_DISTANCE` and `JARO_WINKLER_SIMILARITY` compute distance and similarity. The optional distance limit lets `EDIT_DISTANCE` stop early.
- **`SUBSTRING` with optional length:** the two-argument form returns from the given start to the end of the value.
- **`DATEADD` with `bigint`:** accepts 64-bit integer offsets and returns 517 when the calculation goes beyond the supported range, including month arithmetic.
- **Vector functions:** `VECTOR_NORM`, `VECTOR_NORMALIZE` and `VECTORPROPERTY` operate on `float32` vectors.
- **ANSI concatenation:** `||` concatenates and `||=` does compound assignment. `NULL` on either side yields `NULL`, regardless of `CONCAT_NULL_YIELDS_NULL`.
- **Current date:** `CURRENT_DATE` returns the local date, without time.
- **`PRODUCT` aggregate:** computes the product of the values and reports overflow. The return type depends on the argument.
- **JSON aggregates:** `JSON_OBJECTAGG` and `JSON_ARRAYAGG` accept the `NULL`-handling options. The array aggregate accepts `ORDER BY`.
- **Computed decimals:** the precision in TDS and in `SELECT INTO` fits the values of later rows, without depending on the first row. In those cases, computed metadata uses `decimal(38, s)`; declared types and an explicit `CAST` keep their precision and scale.
- **Conversions in `ISNULL`:** in the projection, typed cases convert the second argument to the type of the first. This fixes numeric truncation, signals overflow and preserves valid date, time, GUID and `bit` values.
- **Type inference in `VALUES`:** in the numeric cases that were fixed, type and scale take the following rows into account, avoiding truncation when integers and decimals are combined.
- **`SELECT INTO` with set operations:** the table receives the full result of `UNION`, `UNION ALL`, `EXCEPT` or `INTERSECT` when the `INTO` is in the first `SELECT`, with the same permission checks as the simple case.
- **Types in set operations:** the combination takes the declared type into account even in empty branches or with `CAST(NULL AS type)`. Text and binary use a length compatible with all branches; invalid conversions in the fixed cases return an error instead of producing zero.
- **Default length in `CAST` and `CONVERT`:** text and binary types without an explicit length use 30. The `DECLARE` default is still 1.
- **Persisted expressions:** the length-30 semantics of `CAST` and `CONVERT` are also preserved in `DEFAULT` and computed columns.
- **Inline table functions:** `RETURNS TABLE AS RETURN SELECT ...` stores the body without requiring parentheses, including with parameters and with `RETURN WITH ... SELECT`.
- **Faster built-in functions:** `IDENT_CURRENT` is prepared only when the function is called, which avoids copying the catalog for each per-row call to other functions.
- **Long messages in TDS:** errors above 2047 UTF-16 units are truncated with an ellipsis. `PRINT` is limited to 8000 UTF-16 units; the cut preserves supplementary characters.
- **Stack protection:** excessively long chains of `COLLATE` or bitwise operators return 8631.
- **Bitwise operator precedence:** `&`, `^` and `|` are at the same level as `+`, `-` and `||`, evaluated left to right.
- **`DISTINCT` in window functions:** combinations such as `SUM(DISTINCT x) OVER (...)` return 10759.
- **`SUM` of small integers:** `SUM(tinyint)` and `SUM(smallint)` accumulate in and return `int`, avoiding premature overflow.
- **`AVG(decimal)` precision:** the plain aggregate accumulates without dropping scale as it reads rows. The `OVER` form still uses `float`.
- **Exact `float` reads:** deserialization preserves the binary value that was written, with no change to the on-disk format.
- **Simultaneous assignment in `UPDATE`:** `SET @v = column = expression` assigns to both the column and the variable. The expression is still evaluated twice.
- **Procedure and trigger syntax:** `WITH EXECUTE AS` is accepted in the fixed procedure and trigger cases, and `WITH ENCRYPTION` is accepted on triggers. These options are accepted by the syntax and ignored at run time.
- **Subqueries in table expressions:** `DEFAULT`, `CHECK` and computed columns reject subqueries with error 1046.
- **`ALTER TABLE` on temporary tables:** supports `ADD`/`DROP` of columns and constraints. A `DEFAULT` on a `NOT NULL` column can fill existing rows, depending on the operation.
- **`OUTPUT INTO` target:** the explicit list selects the target columns, and each value is converted to the type of the corresponding column.
- **CTE as the target of `UPDATE` and `DELETE`:** for a single base table, the operation affects the rows selected by the CTE and checks permission on the base table.
- **Time zone in `DATEDIFF` and `DATEDIFF_BIG`:** the calculation takes the time-zone offset of the values into account.
- **`POWER` return type:** integer bases keep their return type, including with a negative exponent.
- **`datetime` arithmetic overflow:** addition, subtraction and day-to-tick conversion return SQL error 8115 when they go out of range, without stopping the server.

### Security and authentication

- **Permissions in the procedural path:** cursors, subqueries, user functions and expressions in procedural commands go through the corresponding access checks.
- **Administrative permissions:** `KILL`, `ALTER DATABASE`, `RECONFIGURE`, the reviewed `DBCC` commands and `xp_readerrorlog` require the applicable permissions. The known exceptions inside procedures are documented in [Known issues](#known-issues).
- **Column permissions and aliases:** the checks distinguish commands that need access to some column from operations that read specific columns. `ORDER BY` on a projection alias is no longer mistaken for access to another column of the same name.
- **Ownership chaining in triggers:** when the objects have the same owner, the trigger follows the chaining rule used by procedures.
- **Per-session temporary procedures:** a `#procedure` belongs to the connection that created it and is removed when the session ends.
- **Visibility of metadata and sessions:** the reviewed catalogs and functions filter objects by permission; without `VIEW SERVER STATE`, the reviewed DMVs and procedures show only your own session.
- **SPID protection:** new connections get IDs from 52 to 32767 without reusing active IDs. Closing a session clears its cursors and cancellation state.
- **Windows authentication:** the Windows server accepts SSPI over TDS 8.0 Strict with TLS and certificate binding. It was validated with a local account (NTLM) through casStudio.
- **Windows logins by SID:** `CREATE LOGIN ... FROM WINDOWS` binds the individual account by its SID, without a SQL password.
- **No implicit password for new logins:** `CREATE LOGIN` for SQL authentication requires a password; an unsupported external source does not become a SQL login.
- **Microsoft Entra, experimental:** FEDAUTH on TDS 8.0 with token validation by a .NET 10 helper and all six methods in casStudio. Tested only with a test OIDC issuer; see [Microsoft Entra (experimental)](#microsoft-entra-experimental).
- **Rejection of unavailable authentication:** Microsoft Entra requests without configuration, and SSPI outside the supported conditions, are rejected at logon without falling back to the SQL password.
- **Same security rules in standalone and Raft:** `DENY` on `GRANT` and on `ALTER ANY USER/ROLE/SERVER ROLE`, role ownership and mandatory auditing used to apply only in Raft. Raft SQL logon now follows the failed-attempt lockout.
- **Dropping a connected login:** `DROP LOGIN` returns 15434 if the login has an open session. A session of a dropped login is still subject to authorization.
- **Remapping users:** `ALTER USER ... WITH LOGIN` requires `CONTROL` on the database and checks that the remapping preserves the user type and that the target is available.
- **Logon identity and auditing:** `auth_scheme` and the SID in the DMVs reflect the real authentication. Failed Windows logons are audited.
- **External listening:** with authentication enabled, the server checks the persisted `sa` password before accepting to listen outside loopback.

### Tools and operation

- **Database of SQL Agent steps:** if the configured database cannot be opened, the step fails instead of running in `master`.
- **Agent history while jobs run:** the scheduler releases the Agent lock while the SQL runs, so the history can be queried meanwhile.
- **Batch resending in casStudio:** the client avoids automatically repeating a batch whose delivery is undetermined.
- **Data editing in casStudio:** the grid limits editing to the data of the original query.
- **Changing connections in casStudio:** asks for confirmation when there is an open transaction.
- **Default database and connection reuse in casStudio:** leaving the database blank uses the login's default database. Projects only reuse a connection with the same authentication method and the same CA.
- **Creating Windows logins in casStudio:** the logins screen generates `CREATE LOGIN ... FROM WINDOWS`.
- **CLI exit code:** `cassql-cli query` returns `1` on a SQL error, so scripts can detect it.
- **Linux installation:** the installer uses the path of the systemd unit it generated.
- **macOS service:** after installation, the service does not depend on the mounted DMG.
- **Experimental Raft cluster:** optional. The gateway sends new `rw` connections to the leader and spreads `ro` connections over the replicas, with fallback to the leader's read-only port. The leader confirms a write after quorum and local application. After a failover between active nodes, the client reconnects. See [Experimental Raft cluster](#experimental-raft-cluster).
- **Restart and data lock:** a node can reopen its own directory after a clean shutdown. After a crash, Raft can rebuild from a local snapshot and the committed log, under the conditions described in [Experimental Raft cluster](#experimental-raft-cluster). The exclusive lock prevents two instances, standalone or Raft, from opening the same data folder at the same time.

![Conceptual diagram: TDS applications access a casSQL gateway connected to three nodes; the Raft layer coordinates replication and consensus.](docs/cluster-raft-arquitetura.svg)

*Reproduction of the conceptual diagram. In experimental mode, the gateway forwards connections through the `rw` and `ro` ports; it does not inspect or route individual queries. The nodes are replicas. The "Shard / Réplica" label illustrates the design; experimental sharding has its own configuration, described in the cluster section. The clients at the top are examples from the TDS ecosystem, not a list of clients certified for the cluster.*

---

## Audit fixes

Changes made on 2026-12-13 to the `0.2.0` code, plus the authentication and login changes of 2026-12-17. **They are not in the `v0.1.1` downloads.** The fixes from the 2026-12-20 review are in [`CHANGELOG.md`](CHANGELOG.md).

| Area | What changed |
| :--- | :--- |
| Transactions and WAL | `COMMIT` holds the locks until the durable write. A failed checkpoint does not discard the log. The `Relocate` record keeps the source and destination of the row, so that successive updates can be redone or undone. |
| Native restore | `RESTORE` validates the data in a temporary folder before the swap. If the swap is interrupted, the engine uses `restore.pending.json` to recover the previous version before opening the catalog. |
| `MERGE` and isolation | Changes record recovery information, honor foreign-key actions and are undone on a unique-index conflict. `READ COMMITTED` no longer shows rows inserted and deleted by another transaction that is still open. |
| SQL Agent | If selecting the database fails, the step does not run in `master`. The scheduler releases the Agent lock while it runs the SQL, so the history can be queried during the job. |
| casStudio | Does not automatically repeat a batch whose delivery is uncertain. The grid restricts editing to the original query. Changing connections asks for confirmation if there is an open transaction. |
| CLI and T-SQL | `cassql-cli query` returns exit code `1` on a SQL error. `DATEDIFF` and `DATEDIFF_BIG` take the time zone into account. `POWER` preserves the return type of integer bases, including with a negative exponent. |
| Security and installation | With authentication on, external listening depends on the persisted `sa` password. On Linux, the installation uses the path of the generated unit. On macOS, the service does not depend on the mounted DMG. |
| Authentication and logins (Dec 17) | New [Windows authentication](#windows-authentication). `CREATE LOGIN` without a password no longer creates a login with an implicit password. The session of a dropped login is still subject to permissions, and `DROP LOGIN` of a connected login raises 15434. `ALTER USER ... WITH LOGIN` requires `CONTROL` on the database (33016, 33017, 15063). FEDAUTH (Microsoft Entra) requests and SSPI without TLS are rejected at logon, without falling back to the SQL password. |

**Undetermined result:** if the server cannot confirm that a `COMMIT` or `RESTORE` was written, it blocks new writes. Restart the engine and check the state of the data before repeating the operation. Do not delete the WAL or `restore.pending.json`.

**Compatibility:** the new engine reads the old `Update` records. Do not open a WAL containing `Relocate` in an earlier version. Keep an independent backup before upgrading.

---

## Quick start

**1. Start the server** with Docker:

```bash
docker run -d --name cassql --restart unless-stopped -p 127.0.0.1:1433:1433 -e CASSQL_SA_PASSWORD='MyStrongPassword!2026' -v cassql_data:/var/lib/cassql webfinan/cassql:0.2.8
```

Or with the [portable package](#downloads):

```bash
# Linux
tar -xzf cassql-0.2.8-amd64-linux.tar.gz && cd cassql-0.2.8-amd64
export CASSQL_SA_PASSWORD='MyStrongPassword!2026'
./cassql --data-dir ./data --log-dir ./logs
```

```powershell
# Windows, inside the folder of the extracted .zip
$env:CASSQL_SA_PASSWORD = 'MyStrongPassword!2026'
.\bin\cassql.exe --data-dir .\data --log-dir .\logs
```

**2. Connect with any SQL Server client**, at `127.0.0.1,1433`, login `sa`:

```bash
sqlcmd -S 127.0.0.1,1433 -U sa -P 'MyStrongPassword!2026'
```

**3. Run T-SQL:**

```sql
CREATE DATABASE Shop;
GO
USE Shop;
GO
CREATE TABLE dbo.orders (
    id       int IDENTITY PRIMARY KEY,
    customer nvarchar(40)  NOT NULL,
    amount   decimal(10,2) NOT NULL
);
INSERT dbo.orders (customer, amount) VALUES (N'Ana', 120.50), (N'Bruno', 80), (N'Ana', 39.90);

SELECT customer, SUM(amount) AS total, RANK() OVER (ORDER BY SUM(amount) DESC) AS ranking
FROM dbo.orders GROUP BY customer ORDER BY ranking;
GO
```

```text
customer  total   ranking
Ana       160.40  1
Bruno     80.00   2
```

To clients, the server presents itself as SQL Server 2025 RTM (`17.0.1000.7`, compatibility level 170 for new databases). This applies since `0.2.0`: the published `v0.1.1` presents itself as SQL Server 2022 (`16.0.1000.6`, level 160). Since `0.2.8`, SSMS 19 and 20 receive `16.0.1000.6`, because their designer refuses 17.x servers. They show level 170 as 160: check the level in the scripts they generate.

---

## What is in the project

The Cargo workspace builds **four executables**:

| Executable | Crate | Purpose |
| :--- | :--- | :--- |
| `cassql` | `crates/cassql-server` | The database server (listens for MS-TDS on port 1433). |
| `cassql-cli` | `tools/cassql-cli` | Administrative CLI: queries, offline backup/restore, `CHECKDB`, service generation. |
| `cassql-installer` | `install/cassql-installer` | Installs the service (systemd, launchd or Windows) and sets the `sa` password. It has a graphical interface (browser) and a command line. |
| `casstudio` | `casStudio` | **cas Management Studio**: Object Explorer, T-SQL editor with IntelliSense, execution plan, designers, backup/restore, security, SQL Agent, Activity Monitor. |

The other 21 crates in `crates/` are the engine libraries. See the [Repository layout](#repository-layout).

---

## Downloads

Packages for **`0.2.8`** (release page: [`v0.2.8`](https://github.com/cas1260/casSQL/releases/tag/v0.2.8)).

| System | File | Contents |
| :--- | :--- | :--- |
| Windows x64 | [`casSQL-0.2.8-x86_64-setup.exe`](https://github.com/cas1260/casSQL/releases/download/v0.2.8/casSQL-0.2.8-x86_64-setup.exe) | Graphical installer: server, service and tools, with optional casStudio |
| Windows x64 | [`casSQL-0.2.8-x86_64.zip`](https://github.com/cas1260/casSQL/releases/download/v0.2.8/casSQL-0.2.8-x86_64.zip) | Portable package, no installation (executables in `bin\`) |
| macOS (Intel + Apple Silicon) | [`casSQL-0.2.8-universal.dmg`](https://github.com/cas1260/casSQL/releases/download/v0.2.8/casSQL-0.2.8-universal.dmg) | `casSQL Setup.app`, `cas Management Studio.app` and the binaries |
| macOS (Intel + Apple Silicon) | [`casSQL-0.2.8-universal.pkg`](https://github.com/cas1260/casSQL/releases/download/v0.2.8/casSQL-0.2.8-universal.pkg) | Native Apple installer (installs to `/usr/local/bin`) |
| Debian / Ubuntu | [`cassql_0.2.8_amd64.deb`](https://github.com/cas1260/casSQL/releases/download/v0.2.8/cassql_0.2.8_amd64.deb) | `.deb` package with a systemd unit and the `cassql` user |
| Fedora / RHEL / openSUSE | [`cassql-0.2.8-1.x86_64.rpm`](https://github.com/cas1260/casSQL/releases/download/v0.2.8/cassql-0.2.8-1.x86_64.rpm) | `.rpm` package with a systemd unit and the `cassql` user |
| Linux x86-64 (glibc 2.39 or newer) | [`cassql-0.2.8-amd64-linux.tar.gz`](https://github.com/cas1260/casSQL/releases/download/v0.2.8/cassql-0.2.8-amd64-linux.tar.gz) | Portable package (folder `cassql-0.2.8-amd64`) |
| Windows x64 | [`casStudio-0.2.8-x86_64-setup.exe`](https://github.com/cas1260/casSQL/releases/download/v0.2.8/casStudio-0.2.8-x86_64-setup.exe) | casStudio only |
| macOS (Intel + Apple Silicon) | [`casStudio-0.2.8-universal.dmg`](https://github.com/cas1260/casSQL/releases/download/v0.2.8/casStudio-0.2.8-universal.dmg) | casStudio only |
| Debian / Ubuntu | [`casstudio_0.2.8_amd64.deb`](https://github.com/cas1260/casSQL/releases/download/v0.2.8/casstudio_0.2.8_amd64.deb) | casStudio only |
| Fedora / RHEL / openSUSE | [`casstudio-0.2.8-1.x86_64.rpm`](https://github.com/cas1260/casSQL/releases/download/v0.2.8/casstudio-0.2.8-1.x86_64.rpm) | casStudio only |

The `0.2.8` Linux binaries (`.deb`, `.rpm` and `.tar.gz`) require glibc 2.39 or newer, as in Ubuntu 24.04. The `0.2.8` macOS packages are neither signed nor notarized (see [macOS](#macos)). The Microsoft Entra helper is not included in the packages (see [Microsoft Entra (experimental)](#microsoft-entra-experimental)).

Packages of earlier versions: [Releases](https://github.com/cas1260/casSQL/releases).

The portable packages contain `cassql`, `cassql-cli`, `cassql-installer`, `casstudio`, `LICENSE`, `config.example.json` and the Portuguese README (as `README-casSQL.md`).

**Checking integrity.** Every release has one `.sha256` per file and the combined [`SHA256SUMS.txt`](https://github.com/cas1260/casSQL/releases/download/v0.2.8/SHA256SUMS.txt):

```bash
sha256sum -c SHA256SUMS.txt --ignore-missing                # Linux
shasum -a 256 -c casSQL-0.2.8-universal.dmg.sha256          # macOS
```

```powershell
# Windows: compare with the contents of the .sha256 file
(Get-FileHash .\casSQL-0.2.8-x86_64-setup.exe -Algorithm SHA256).Hash
Get-Content .\casSQL-0.2.8-x86_64-setup.exe.sha256
```

---

## Installation

The installer requires an `sa` password with **at least 12 characters**, including an uppercase letter, a lowercase letter, a digit and a symbol. Until the `sa` password is set, the server only accepts listening on `127.0.0.1`.

### Windows

1. Download and run `casSQL-<version>-x86_64-setup.exe`.
2. Choose the installation type:
   - **Full:** server, Windows service, casStudio and tools.
   - **Tools only:** casStudio and the command line (to connect to another server).
   - **Custom.**
3. Set the `sa` password, the port, the listening address and the data and log folders.
4. At the end, the installer saves the password, registers the `casSQL` service (through [WinSW](https://github.com/winsw/winsw)) and starts the server.

Default folder: `C:\Program Files\casSQL`. Uninstalling stops and removes the service but **keeps the data folder**.

Silent installation:

```bat
casSQL-0.2.8-x86_64-setup.exe /VERYSILENT /SAPASSWORD="YourStrongPassword!2026"
casSQL-0.2.8-x86_64-setup.exe /VERYSILENT /GENERATEPASSWORD
casSQL-0.2.8-x86_64-setup.exe /VERYSILENT /SAPASSWORD="..." /PORT=1433 /LISTEN=127.0.0.1 ^
    /DATADIR="D:\casSQL\data" /LOGDIR="D:\casSQL\logs"

rem Also accept "localhost" in the Windows drivers (only from 0.2.2; see "localhost on Windows"):
casSQL-0.2.8-x86_64-setup.exe /VERYSILENT /SAPASSWORD="..." /MERGETASKS="localips"

rem Only casStudio and tools, without the service:
casSQL-0.2.8-x86_64-setup.exe /VERYSILENT /TYPE=tools
```

With `/GENERATEPASSWORD` in silent mode, the generated password is stored in `<destination>\sa-password.txt`. **Save it and delete the file.**

In silent mode, `/LANG=english` or `/LANG=brazilianportuguese` sets the language of the installer and of casStudio.

> **Service without a wrapper.** Since `v0.1.1`, `cassql.exe` implements the Windows service protocol: `sc.exe create` and `sc.exe start` work directly, without WinSW. With the `cassql.exe` from `v0.1.0` this fails with error 1053. `cassql-cli service-config --os windows` prints the ready-made `sc.exe` commands; the step-by-step guide is in [`docs/OPERACAO_E_RESTORE.md`](docs/OPERACAO_E_RESTORE.md). The installer still uses WinSW.

### macOS

**Option A, `.dmg`:** open `casSQL-<version>-universal.dmg`, run `casSQL Setup.app` (installation wizard) and drag `cas Management Studio.app` to `/Applications`.

**Option B, `.pkg`:**

```bash
sudo installer -pkg casSQL-0.2.8-universal.pkg -target /
sudo cassql-installer install --generate-password --system-wide
```

The installer writes the launchd `plist` and prints the `launchctl` commands for you to review and run.

> Builds without an Apple signature are blocked by Gatekeeper the first time they are opened. Use **right-click → Open**, or `xattr -dr com.apple.quarantine "/Applications/cas Management Studio.app"`.

### Linux

```bash
# Debian / Ubuntu
sudo apt install ./cassql_0.2.8_amd64.deb
# Fedora / RHEL / openSUSE
sudo dnf install ./cassql-0.2.8-1.x86_64.rpm
# If you have the 0.2.2 RPM, the command above fails; use the upgrade command in CHANGELOG.md.

sudo cassql-installer install --generate-password   # or --sa-password '<password>'
sudo systemctl enable --now cassql.service
```

The package installs the binaries in `/usr/bin` and the unit in `/lib/systemd/system/cassql.service`, and creates the `cassql` user and the folders `/var/lib/cassql` and `/var/log/cassql` (mode `0750`). The service does **not** start by itself: the `sa` password must be set first.

Installer graphical interface: `cassql-installer gui`.

### casStudio only

Since `0.2.5`, every version also has an installer with only cas Management Studio, to connect to a server on another machine. It installs no server or service and asks for no password.

| System | File |
| :--- | :--- |
| Windows x64 | `casStudio-<version>-x86_64-setup.exe` (can be installed for the current user only, without administrator rights) |
| macOS | `casStudio-<version>-universal.dmg` (drag it to `/Applications`) |
| Debian / Ubuntu | `casstudio_<version>_amd64.deb` |
| Fedora / RHEL / openSUSE | `casstudio-<version>-1.x86_64.rpm` |

The full installer already offers casStudio as an option: you do not need both.

### casStudio language

On Windows, casStudio uses the language chosen when the installer opens, in both the full and the casStudio-only installers. The macOS and Linux packages do not ask for a language and start in Portuguese. To change it on any system, write `en` or `pt-BR` to the `language.txt` file in your configuration folder and open casStudio again:

| System | File |
| :--- | :--- |
| Windows | `%APPDATA%\casStudio\language.txt` |
| macOS | `~/Library/Application Support/casStudio/language.txt` |
| Linux | `~/.config/casstudio/language.txt` |

This file overrides the installer choice, and the `CASSTUDIO_LANG` variable overrides both. The language only changes the interface: the server still uses `us_english`, and some of its own messages remain in Portuguese.

### Portable package

No installation and no service: extract and run, as in the [Quick start](#quick-start). The data folder is the one you pass in `--data-dir`.

### Docker

Ready-made image for 64-bit Intel/AMD: [`webfinan/cassql`](https://hub.docker.com/r/webfinan/cassql). It contains only the engine (`cassql`) and the command line (`cassql-cli`); casStudio is installed separately.

**With Docker Compose:** download [`docker-compose.yml`](docker-compose.yml), create an `.env` file next to it with the `sa` password in single quotes, and start it:

```bash
# .env
CASSQL_SA_PASSWORD='YourOwnStrongPassword'
```

```bash
docker compose up -d
docker compose logs -f cassql
```

**With the command line only:**

```bash
docker run -d --name cassql --restart unless-stopped \
  -p 127.0.0.1:1433:1433 -e CASSQL_SA_PASSWORD='YourOwnStrongPassword' \
  -v cassql_data:/var/lib/cassql webfinan/cassql:0.2.8
```

Connect to `127.0.0.1,1433` with the `sa` login. Without the password, the container refuses to start. The variable only counts the first time; after that, change it with `ALTER LOGIN sa WITH PASSWORD = '...'`.

**Everyday commands:**

| To | Command |
| :--- | :--- |
| Download the image | `docker pull webfinan/cassql:0.2.8` |
| Check that it is up and healthy | `docker ps --filter name=cassql` |
| See the log | `docker logs --tail 50 cassql` |
| Stop | `docker stop cassql` |
| Start again | `docker start cassql` |
| Remove the container (the data stays in the volume) | `docker rm -f cassql` |

- **Port already in use:** put `CASSQL_PORT=14330` in `.env` and connect to `127.0.0.1,14330`.
- **Upgrading:** take a backup, change the version in `docker-compose.yml` and run `docker compose up -d`. The data stays in the `cassql_data` volume. **`docker compose down -v` deletes the data.**
- **Backup to outside the container:** `BACKUP DATABASE shop TO DISK = '/var/lib/cassql/shop.bak'` and then `docker cp cassql:/var/lib/cassql/shop.bak .`

**Opening it to the network or the internet.** Turn TLS on first, otherwise the password and the data travel unencrypted. Put the certificate and the key in `certs/`, readable by the container user (on Linux, `sudo chown -R 999:999 certs`), and create a `docker-compose.override.yml`:

```yaml
services:
  cassql:
    command: ["--data-dir", "/var/lib/cassql", "--log-dir", "/var/log/cassql", "--listen", "0.0.0.0", "--port", "1433", "--tls-cert", "/tls/server.crt.pem", "--tls-key", "/tls/server.key.pem"]
    volumes:
      - ./certs:/tls:ro
```

Then put `CASSQL_BIND=0.0.0.0` in `.env` and run `docker compose up -d`. Open the port in the firewall only for the addresses that need it: Docker publishes ports without going through the `ufw` rules.

**Building the image from source:** `docker build -t webfinan/cassql:0.2.8 .`

Installer details: [`install/README.md`](install/README.md). Full operations guide: [`docs/OPERACAO_E_RESTORE.md`](docs/OPERACAO_E_RESTORE.md).

---

## Usage

### The server

```bash
export CASSQL_SA_PASSWORD='MyStrongPassword!2026'
export RUST_LOG=info
cassql --data-dir ./data --log-dir ./logs
```

```powershell
$env:CASSQL_SA_PASSWORD = "MyStrongPassword!2026"
$env:RUST_LOG = "info"
.\cassql.exe --data-dir .\data --log-dir .\logs
```

| Option | Default | Description |
| :--- | :--- | :--- |
| `--config <file.json>` | — | Loads the configuration from a JSON file. Template: [`config.example.json`](config.example.json). |
| `--data-dir <folder>` | `./data` | Catalog, pages, WAL and security files. |
| `--log-dir <folder>` | `./logs` | Logs; the server writes `<log_dir>/cassql.log`. |
| `--listen <ip>` | `127.0.0.1` | Network interface. |
| `--listen-local-ips` | off | Accepts `localhost` in the Windows drivers. Since `0.2.2`. See [localhost on Windows](#localhost-on-windows). |
| `--port <n>` | `1433` | MS-TDS port. |
| `--max-connections <n>` | `100` | Simultaneous connections. |
| `--tls-cert <pem>` / `--tls-key <pem>` | — | Enables TLS (MS-TDS 7.4 and TDS 8.0 Strict). Required for Windows authentication. |
| `--sa-password <password>` | — | Resets the `sa` password **on every start**. |
| `--no-auth` | off | Disables authentication. **Only for isolated local tests.** |

**The `CASSQL_SA_PASSWORD` variable only counts the first time a data folder is initialized.** On a folder that already exists it does not change the password: use `ALTER LOGIN sa WITH PASSWORD = '...'`.

On Windows, from the source code, `.\run.ps1` builds and starts the server (requires `CASSQL_SA_PASSWORD`).

### cas Management Studio

```bash
casstudio                                  # opens the connection window
casstudio -S 127.0.0.1,1433 -U sa -d master
casstudio query1.sql query2.sql            # opens files in the editor
```

The interface is served on `127.0.0.1` and opens in application mode in the system's Chromium browser (Edge, Chrome, Chromium or Brave). Saved passwords are encrypted with AES-256-GCM. The connection window offers **SQL Server Authentication** and, on Windows, **Windows Authentication**; the six Microsoft Entra modes stay disabled until the environment is configured (see [Microsoft Entra (experimental)](#microsoft-entra-experimental)). With the database left blank, the session opens in the login's default database. Details: [`casStudio/README.md`](casStudio/README.md).

### `cassql-cli`

```bash
export CASSQL_PASSWORD='MyStrongPassword!2026'

cassql-cli query --host 127.0.0.1 --user sa --database master \
  --sql "SELECT @@VERSION AS version, DB_NAME() AS db"

cassql-cli query --host 127.0.0.1 --user sa --file ./my_script.sql

# TDS 8.0 Strict TLS with certificate validation
cassql-cli query --host 127.0.0.1 --user sa --tls --ca-cert ./certs/ca.pem --sql "SELECT 1"
```

| Subcommand | Purpose |
| :--- | :--- |
| `query` | Runs T-SQL on a server over MS-TDS 7.4 / 8.0. |
| `backup` | Offline backup of a casSQL database to `.bak` (`--compress`, `--key` for AES-256-GCM). |
| `restore` | Restores a **casSQL** `.bak` into a data folder (`--replace`, `--norecovery`, `--file`). |
| `inspect-backup` / `header-only` / `file-list` / `verify-backup` | Inspection of `.bak` files from casSQL and, since `v0.1.1`, from Microsoft SQL Server. |
| `checkdb` | Offline `DBCC CHECKDB` on a data folder. |
| `service-config` | Generates a systemd unit, a launchd plist or the `sc.exe` commands for the Windows service (and the optional WinSW XML). |

Use `cassql-cli <subcommand> --help` to see all options.

### Other clients

In SSMS, DBeaver or Azure Data Studio, use server `127.0.0.1,1433`, SQL Server authentication and the `sa` login. Windows authentication has only been validated with casStudio: SSMS and drivers with `Integrated Security` have not been tested yet.

### localhost on Windows

With `localhost`, `(local)` or `.`, the native Windows drivers (ODBC, SqlClient, `sqlcmd`, SMO) look for the server on the machine's network IPs, not on `127.0.0.1`. That is why the connection fails on a default installation. **Use `127.0.0.1,1433`**, which opens nothing on the network.

If the application only accepts `localhost`, `0.2.2` (`0.2.1` does not have the option) can handle it: turn on `--listen-local-ips` (or `"listen_local_ips": true` in the file passed to `--config`, or the installer option). The server opens the same port on the machine's IPs and closes, before logon, every connection coming from another computer.

- Only on Windows, in the ordinary server and with `listen_addr` on loopback. It does not apply with `--no-auth` or while `sa` uses the default password.
- It opens only on private-range IPv4 and on a network that Windows classifies as Private or Domain.
- **Other computers on those networks see the port open.** When changing networks, it may take about 1 minute to close. A public Wi-Fi marked as Private in Windows also counts.
- A program on the same machine that forwards outside connections (proxy, tunnel, subnet router) gets past the refusal, because the connection leaves from here. Logon is still required.
- With only Tailscale connected and no other network, `localhost` still fails: use `127.0.0.1,1433`.
- There is no need to open the port in Windows Firewall.

**On an existing installation,** the upgrade does not offer the option, and the service does not read `config.json`. As administrator:

1. Open `bin\cassql-service.xml` in the installation folder (by default, `C:\Program Files\casSQL\bin\cassql-service.xml`).
2. Add ` --listen-local-ips` at the end of the `<arguments>` line, before `</arguments>`.
3. Restart the service: `Restart-Service casSQL` in PowerShell.

To turn it off, remove the argument and restart. `cassql.log` says on which IP the port opened or why it did not.

---

### Experimental Raft cluster

The default is still `standalone`. For a new cluster, run `cassql --bootstrap-raft --config <file.json>` on each node the first time. Omit `--bootstrap-raft` on later starts. Use **new, empty and distinct** `data_dir` folders, a `log_dir` outside the data folder and the same casSQL version. On each node, set the same strong bootstrap password in `CASSQL_SA_PASSWORD` and the same random secret of at least 32 bytes through `cluster.secret_file` or `CASSQL_CLUSTER_SECRET`. Prefer a file protected by system permissions. The cluster rejects `--no-auth` and `--sa-password`. A majority of voting nodes must be online.

**Before upgrading from 0.2.6:** back up the data folders with the nodes stopped. Upgrade every node. The cluster keeps accepting the 0.2.6 commands until you run this on the `rw` port, with `CONTROL SERVER` and outside a transaction:

```sql
EXEC cassql_enable_raft_v4;
```

The extended T-SQL described below is only available after that. Activation requires every node on 0.2.7, including macOS nodes. **From then on, going back to 0.2.6 requires restoring the backup of every node.** A cluster created or converted by 0.2.7 already starts this way.

Example of the `cluster` block for node 1 in a local lab (`listen_addr: "127.0.0.1"`, `port: 17601`):

```json
{
  "mode": "raft",
  "node_id": 1,
  "raft_listen": "127.0.0.1:17600",
  "peers": [
    { "id": 1, "raft_addr": "127.0.0.1:17600", "tds_addr": "127.0.0.1:17601" },
    { "id": 2, "raft_addr": "127.0.0.1:17603", "tds_addr": "127.0.0.1:17604" },
    { "id": 3, "raft_addr": "127.0.0.1:17606", "tds_addr": "127.0.0.1:17607" }
  ],
  "gateway_rw_listen": "127.0.0.1:17609",
  "gateway_ro_listen": "127.0.0.1:17610"
}
```

On the other nodes, adjust `node_id`, `raft_listen` and the local TDS port. Keep the list complete and identical. Also reserve `tds_addr + 1` of each node for read-only TDS. The announced addresses must be concrete IPs with distinct ports. Omit the gateway listeners where they are not needed; to tolerate the loss of the gateway host, configure another endpoint and allow the client to reconnect. A gateway outside loopback requires at least one TDS backend announced outside loopback. If any backend is announced outside loopback, all nodes require `--tls-cert` and `--tls-key`. The gateway does not terminate TLS; the backend certificates must be valid for the name the client uses.

- **`rw`:** the gateway uses the known leader. A write is acknowledged after quorum confirmation and local application. Reconnect after a failover. Error 40511 means the outcome is unknown; check the state before sending again. Client cancellation does not cancel a proposal already sent.
- **`ro`:** spreads new connections over followers, with fallback to the leader's read-only port. The connection stays read-only after promotion; writes return 3906.
- **Reads:** queries run locally after quorum confirmation and local application, without writing the query to the Raft log. Without that confirmation, the server returns 976 and no data. `NOLOCK`, `READUNCOMMITTED` and `READCOMMITTED` only see committed data from other sessions. A session in a transaction also sees its own changes. A query over two tables can reflect different commits. A query sent to a follower's `rw` port returns 976. The `ro` port accepts joins, grouping, `TOP`, CTEs, window functions, system views, read-only batches and session `SET` options.
- **Optional TDS routing:** for clients that support `ENVCHANGE` type 20, configure `cluster.routing` with `rw_listen` and/or `ro_listen`, `ca_file` and `server_names` (`node ID` → `TLS name`). Use `--tls-cert` and `--tls-key`; the announced names must resolve to the IP of the direct endpoint and appear in the certificate. Reserve ports different from the TCP entry points and the direct endpoints. The client opens a second connection, with its own TLS and logon. `rw` points to the leader; `ro` prefers followers and, if needed, uses the leader's read-only port. For clients without support, use `gateway_rw_listen` or `gateway_ro_listen`. See the [verified modes](docs/MATRIZ_COMPATIBILIDADE.md#54-protocolo-ms-tds-7480-tls-e-drivers-externos).
- **Experimental sharding:** `cluster.sharding` configures separate Raft groups, with internal mTLS communication and SQL entry at the coordinating leader. The supported slice uses an `INT` primary key, `SELECT` by equality and `INSERT ... VALUES` by key; `BEGIN`, `COMMIT` and `ROLLBACK` cover inserts in different groups, without exposing partial commits. With sharding, the extended T-SQL and the availability group are not available.
- **User databases:** connect directly to a database or use the login's default database. `USE`, `CREATE DATABASE`, `DROP DATABASE` and selected `ALTER DATABASE` options are supported: `ONLINE`, `OFFLINE`, `READ_ONLY`, `READ_WRITE`, `RECOVERY` and `COMPATIBILITY_LEVEL`. Database permissions are checked on every command, including on existing connections and prepared statements.
- **Tables and indexes:** `dbo` tables support integers, `bit`, `char`, `varchar`, `nchar`, `nvarchar`, `decimal`, `numeric`, `money`, `smallmoney`, `real`, `float`, `binary`, `varbinary`, date and time types, and `uniqueidentifier`. Use `PRIMARY KEY`, `UNIQUE`, `FOREIGN KEY`, `CHECK`, `DEFAULT`, `IDENTITY` and `SCOPE_IDENTITY()`. The cluster accepts `CREATE TABLE`, `DROP TABLE`, selected column and constraint operations in `ALTER TABLE`, `CREATE INDEX` and `DROP INDEX`. Foreign keys require `NO ACTION`, different tables, and matching integer or `uniqueidentifier` types. Indexes support `INCLUDE` and `DESC`; filtered indexes and `ALTER INDEX` are unavailable.
- **T-SQL on the `rw` port:** the leader runs the command and sends the changed rows to the other nodes. Procedures, views, functions, triggers, `MERGE`, `OUTPUT`, writes with `SELECT` and joins, cursors, temporary tables, `TRY`/`CATCH` and batches with several writes are accepted. The body of a procedure, function or trigger runs only on the leader. A simple autocommit `INSERT` became about 2% slower than in `0.2.6` (three nodes on the same Windows PC, 2,000 writes per version).
- **Still refused with 40510:**
  - permanent `CREATE`, `ALTER` and `DROP` inside a transaction, trigger, procedure or `EXECUTE AS`, or with `IMPLICIT_TRANSACTIONS ON`;
  - `SELECT INTO` a permanent table: use `CREATE TABLE` and `INSERT ... SELECT`, or a `#temporary` table;
  - a computed column in a permanent table;
  - a new `IDENTITY` column, or one with `DEFAULT NEWID()` that would fill existing rows, on a table that has data;
  - `BACKUP`, `RESTORE`, `sp_rename`, extended properties, Query Store and most `DBCC` commands.
- **Size limits:** up to 32 MiB of changes per transaction; split larger ones. A single `UPDATE` or `DELETE` outside a transaction can exceed that when its result does not depend on row order. The text of a definition is limited to 64 KiB, each serialized row to 1 MiB and each index key to 1,700 bytes. `CREATE ASSEMBLY` and `ALTER ASSEMBLY` have their own limit.
- **Transactions:** `BEGIN`, `SAVE`, `ROLLBACK` (full or to a savepoint) and `COMMIT` through SQL Batch or the TDS Transaction Manager. Send in `ALL_HEADERS` the descriptor received in the begin `ENVCHANGE`; it is bound to the connection. A write conflict waits for the lock, following `SET LOCK_TIMEOUT`, and a deadlock returns 1205. A transaction does not migrate between leaders: the change undoes uncommitted work, and continuing fails with 40512. `SET IMPLICIT_TRANSACTIONS ON`, used by JDBC's `setAutoCommit(false)`, is accepted on the `rw` port. An `IDENTITY` or sequence value read before `COMMIT` can be reused after a leader change; the value of a committed row cannot. MARS and DTC are not available. The `ro` port does not open transactions and returns 3906.
- **Parameterized RPC and prepared statements:** on the `rw` port, call procedures by name, with output parameters, and use `sp_executesql` and prepared statements under the same rules as the ordinary server. **The rest of this item applies to the `ro` port.** `sp_executesql` (ID 10 or the name `sp_executesql` / `sys.sp_executesql`) accepts queries from the subset. The SQL (`@stmt` or `@statement`) and a non-empty declaration (`@params`) are the first two arguments, as non-null `nvarchar`. Up to 2,098 scalar arguments follow, positional ones before named ones. Values are bound by type, without interpolation; `NULL` needs a compatible type. `sp_prepare`, `sp_execute`, `sp_prepexec` and `sp_unprepare` are accepted, with up to **64 active handles per connection**. Only `@handle` can be an output in `sp_prepare`/`sp_prepexec`; TVPs and other output parameters are not supported. On both ports, a reset invalidates all handles without reusing their IDs: `RESETCONNECTION` rolls back the transaction, while `RESETCONNECTIONSKIPTRAN` keeps the transaction and the descriptor valid. A missing or stale handle returns 8179.
  - **Types:** `bit`, `tinyint`, `smallint`, `int` (`integer`), `bigint`, `uniqueidentifier`, `real` and `float`/`float(53)`; floating-point values must be finite. `decimal` (`dec`) and `numeric` accept precision 1–38 and scale 0–precision (defaults 18 and 0), with the same scale on the wire and in the declaration; the value must fit both precisions. `datetime2` and `datetimeoffset` accept scale 0–7 (default 7), equal on the wire and in the declaration, and dates from 0001 to 9999. For `datetimeoffset`, the offset must be in whole minutes up to ±14h, with both UTC and local time inside the range.
  - **Text:** `varchar(1–8000|max)` and `nvarchar(1–4000|max)` require an explicit size; the value must fit the limits of both the wire and the declaration. `varchar` uses CP1252 and only accepts the collation bytes `09 04 D0 00 34` in TDS. `nvarchar` requires valid UTF-16LE, measures size in UTF-16 units and does not restrict the collation bytes.
  - **Limits and responses:** on the `ro` port, the listener closes the connection if reassembling an authenticated message exceeds **132 KiB in total**, including headers and arguments, before RPC processing and without SQL error 40510. Within that ceiling, `ALL_HEADERS` is limited to 4 KiB, and the SQL and `@params` are each limited to 64 KiB decoded. RPC outside the contract returns 40510; `INSERT` on `ro` returns 3906. Error 976 means the node refused before appending the proposal; 40511 means an undetermined result and does not authorize automatic resending.
  - **Completion tokens:** on success, when there is a result or a row count, `DONEINPROC` reports the count with `DONE_MORE | DONE_COUNT`. Then come `RETURNSTATUS = 0`, the output handle when applicable and the final `DONEPROC`. Errors return `ERROR` and `DONEPROC` with `DONE_ERROR`, without `RETURNSTATUS`; when the RPC has already passed decoding, there is also a `DONEINPROC` with `DONE_MORE | DONE_ERROR`. During an active transaction, the `DONE` tokens carry `DONE_INXACT`.
- **Replicated security:** supported changes to SQL logins, users and roles, plus `GRANT`, `DENY` and `REVOKE`, run in SQL Batch outside an explicit transaction. New commands with `WITH GRANT OPTION` or `REVOKE ... CASCADE` are refused with 40510. LOGIN7 accepts SQL logins authorized for the requested database, without a password change at logon, an active lockout or expiration policy, or an external provider. A denied `CONNECT` also applies to connections that rely on `guest`. DDL credentials travel in the encrypted Raft log and stay out of SQL diagnostics.
- **Raft Agent:** use `EXEC msdb.dbo.sp_*` with named arguments to create/alter jobs, steps and UTC schedules, start them and query history. Requires `sysadmin`; each step revalidates the owner by principal name and ID. `sp_start_job` confirms that the start was recorded; query `sp_help_jobhistory` to know whether it finished. Each step is a single `SELECT`, `INSERT`, `UPDATE` or `DELETE` from the subset in `master`, without `EXEC`, retry or other subsystems. The step does not write to a table with a trigger or Ledger, and does not use `#temporary` tables (40510). `sp_add_jobserver` also returns 40510: remove that line from scripts generated by SSMS, because the job runs without it. With the extended T-SQL enabled, the write and the job progress are committed together, and the step fails if it waits for a lock for more than 5 seconds. Use `@on_success_action = 3` to go to the next step. Only the leader schedules; confirmed progress is kept in `msdb_agent.json`, so the new leader does not repeat a confirmed step.
- **Always On dashboard:** in casStudio, connect with `VIEW SERVER STATE` and open the dashboard in Object Explorer. The `sys.availability_*` and `sys.dm_hadr_*` views show nodes, the leader and known lag. The dashboard also creates and drops the [availability group](#availability-group), joins nodes and fails over; these actions require `CONTROL SERVER`. If the cluster reports that a node returned empty with the same ID, follow [Replacing a lost node](#replacing-a-lost-node). Do not restart a voter with an empty folder and its old ID.
- **Snapshots and compaction:** each node without sharding creates its first recovery snapshot shortly after joining. Until it is saved, a crash can prevent that node from reopening. Capture is deferred while transactions are open and requires free space of about twice the data size. After the first snapshot, the policy tries to capture after 1,024 entries since the last snapshot and reacts to log growth. At 4 GiB of uncompacted log, new batches outside a transaction may be refused.
  - **Installation on a follower:** authenticated transfers support images larger than 1 GiB in 256 KiB blocks. An interrupted copy can resume for the same image and sender. The follower checks free space before receiving and verifies the full image with SHA-256 before installation. Older nodes can only receive images in a compatible format, up to 1 GiB and without resume support. After installation, reconnect and re-establish sessions, transactions and prepared statements.
  - **Automatic cleanup and auditing:** installing a snapshot, or coming back from a crash with new writes, creates another `engine-<uuid>` folder. The node removes the ones it no longer uses, with no limit on their number. It keeps the active folder, the one that serves as recovery proof and any folder with an unknown file, and logs the reason.
    - The audit trail and security files of each removed folder are kept in `<data_dir>/retired-audit-<uuid>`. **These folders can contain password hashes:** restrict access and include them in your retention policy.
    - The original audit trail is in `<data_dir>/security_audit.log`, and the active folder's in `<data_dir>/engine-<uuid>/security_audit.log`.
- **Persistence and reopening:** the Raft log is encrypted. After a clean shutdown, the same member can reopen its directory with the same identity, initial addresses and Raft secret. The persisted password is kept; `CASSQL_SA_PASSWORD` is only needed at bootstrap. The shutdown seal requires a full read of the engine and Raft files at shutdown and at reopening. Opening invalidates the seal before starting. After a crash with the disk preserved, recovery requires a published local snapshot and a sound committed log; the node rebuilds the state in a separate generation and only opens TDS after the quorum barrier. An invalid marker, a gap in the suffix or a missing snapshot prevents this path. Versions without snapshot support do not reopen a node that has already published one. Do not remove the `cluster-v1` marker or open the cluster folder in standalone mode.
  - **Disk loss:** the optional replacement requires a new identity, per-node mutual TLS and quorum authorization. The candidate starts with `replacement_learner: true`, without `--bootstrap-raft`. It only serves TDS after applying the promotion and confirming quorum. If a response is pending, repeat the same request. See [Replacing a lost node](#replacing-a-lost-node).
  - **Planned stop:** the node waits up to 5 seconds for the transactions open on it and then rolls back the remaining ones; their sessions receive 40512. Draining takes up to 10 seconds, with replication active. You can request the shutdown of all nodes at the same time. The last one is normally left without a majority: if it has no pending transaction or write, it starts to stop within 5 to 10 seconds, without the clean-shutdown seal, and recovers when it is started again with a majority. If it does, the request is refused and the node stays up. In the native Windows service, the SCM has already accepted the `STOP`; in that last case, the service ends with an error. In a cluster still using the 0.2.6 format, the last node still refuses to stop without a majority; finish the open transactions on the leader before stopping a follower this way.

#### Availability group

The cluster already copies every database to every node and elects another leader by itself. The group adds names, a listener, read rules and manual failover. It requires the extended T-SQL to be enabled and `CONTROL SERVER`, and does not work with `cluster.sharding`. In casStudio, use the Always On dashboard; in T-SQL, on the primary:

```sql
CREATE AVAILABILITY GROUP sales WITH (CLUSTER_TYPE = EXTERNAL)
FOR REPLICA ON
  N'node1' WITH (ENDPOINT_URL = N'TCP://192.0.2.11:17600', AVAILABILITY_MODE = SYNCHRONOUS_COMMIT, FAILOVER_MODE = AUTOMATIC,
    SECONDARY_ROLE (ALLOW_CONNECTIONS = READ_ONLY, READ_ONLY_ROUTING_URL = N'TCP://node1.example:1434'),
    PRIMARY_ROLE (READ_ONLY_ROUTING_LIST = ((N'node2', N'node3'), N'node1'))),
  N'node2' WITH (ENDPOINT_URL = N'TCP://192.0.2.12:17600', AVAILABILITY_MODE = SYNCHRONOUS_COMMIT, FAILOVER_MODE = AUTOMATIC,
    SECONDARY_ROLE (ALLOW_CONNECTIONS = READ_ONLY, READ_ONLY_ROUTING_URL = N'TCP://node2.example:1434'),
    PRIMARY_ROLE (READ_ONLY_ROUTING_LIST = ((N'node1', N'node3'), N'node2'))),
  N'node3' WITH (ENDPOINT_URL = N'TCP://192.0.2.13:17600', AVAILABILITY_MODE = SYNCHRONOUS_COMMIT, FAILOVER_MODE = AUTOMATIC,
    SECONDARY_ROLE (ALLOW_CONNECTIONS = READ_ONLY, READ_ONLY_ROUTING_URL = N'TCP://node3.example:1434'),
    PRIMARY_ROLE (READ_ONLY_ROUTING_LIST = ((N'node1', N'node2'), N'node3')))
LISTENER N'sales' (WITH IP ((N'192.0.2.20', N'255.255.255.0')), PORT = 1500);
```

- **One group per cluster**, with every voting node, at least three, and every user database. `ENDPOINT_URL` is the node's `raft_addr`. Only `SYNCHRONOUS_COMMIT` and `FAILOVER_MODE = AUTOMATIC` or `EXTERNAL` are valid.
- **Joining:** connect to the `ro` port of each secondary, which is the TDS port plus one, and run `ALTER AVAILABILITY GROUP sales JOIN;`. The main port also accepts this command and the failover one, but it refuses queries with 976, so casStudio cannot connect through it. Do not use the listener: it leads to the primary. Without it, the node does not accept manual failover or join the read route. Automatic election does not depend on joining.
- **Manual failover:** on the secondary that should take over, run `ALTER AVAILABILITY GROUP sales FAILOVER;`. The command waits for open transactions; if they do not finish, it returns 1222 and nothing changes. Error 41131 means the switch may have started without confirmation: check the dashboard before trying again. Canceling the command, or a client timeout, does not stop the switch, and the driver may discard the response: check the dashboard in that case too. Applications must reconnect. `FORCE_FAILOVER_ALLOW_DATA_LOSS` does not exist: the switch requires a majority of nodes.
- **Listener:** each node opens the listener IPs that already belong to the machine and takes the connection to the primary. casSQL does not create an IP or DNS name; move the address with your network's own tool. Outside loopback, the nodes require TLS.
- **Reads:** `ApplicationIntent=ReadOnly` follows the primary's list, for a user database named in a TLS connection. Without TLS there is no redirection: connect directly to the secondary's `ro` port. `READ_ONLY_ROUTING_URL` points to the node's `ro` port, which is the TDS port plus one. casSQL does not check this address, and the client sends its login there: verify it and require certificate validation on the client. A secondary with `ALLOW_CONNECTIONS = NO`, the default, refuses user databases with 976; with `READ_ONLY`, it refuses connections that do not declare the intent with 978. The primary only serves declared reads if it is on its own list and does not use `ALLOW_CONNECTIONS = READ_WRITE`; otherwise it returns 979. Changing these rules does not interrupt a running batch: they apply from the next one.

#### Replacing a lost node

Use this when a node lost its disk or returned empty with the same ID. A majority of voters must be online, and the leader cannot be the node being retired.

1. **Set up per-node TLS before you need it.** On every node, add `replacement_transport` to the `cluster` block, with the CA and that node's certificate and key. In `peers`, list the current nodes, including the node itself, and the ID reserved for the replacement, each with a different certificate. Relative paths start from the folder where the process was launched; for a service, use absolute paths. Once enabled, the node's folder no longer opens without this TLS.

```json
"replacement_transport": {
  "ca_file": "raft-ca.pem",
  "cert_file": "node1.pem",
  "key_file": "node1.key",
  "peers": {
    "1": { "server_name": "node1.example", "cert_file": "node1.pem" },
    "2": { "server_name": "node2.example", "cert_file": "node2.pem" },
    "3": { "server_name": "node3.example", "cert_file": "node3.pem" },
    "4": { "server_name": "node4.example", "cert_file": "node4.pem" }
  }
}
```

   To create the certificates in PowerShell with OpenSSL 3. The name in the certificate must match `server_name`:

```powershell
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -noenc -days 3650 -subj '/CN=casSQL Raft CA' -addext 'basicConstraints=critical,CA:TRUE' -addext 'keyUsage=critical,keyCertSign,cRLSign' -keyout raft-ca.key -out raft-ca.pem

foreach ($i in 1..4) {
    $n = "node$i"
    openssl req -new -newkey ec -pkeyopt ec_paramgen_curve:P-256 -noenc -subj "/CN=$n.example" -addext "subjectAltName=DNS:$n.example" -addext 'extendedKeyUsage=serverAuth,clientAuth' -addext 'keyUsage=critical,digitalSignature' -keyout "$n.key" -out "$n.csr"
    openssl x509 -req -in "$n.csr" -CA raft-ca.pem -CAkey raft-ca.key -set_serial $i -copy_extensions copy -days 3650 -out "$n.pem"
}
```

   Keep `raft-ca.key` off the nodes. Each node gets its own key, the CA and the `.pem` certificates in the list. In this example, the CA and the certificates are valid for 3,650 days.

   **In an existing cluster, enable TLS with all nodes stopped.** A node with TLS cannot form a majority with one without it, so a node-by-node change does not work. Pause writes, finish open transactions and request shutdown on every node while a majority is still online. Confirm that all of them stopped, change the configuration on every node and start them without `--bootstrap-raft`. If a node refuses to stop, restart the ones that already stopped with the previous configuration and try again.

2. Stop the lost node and keep its folder. Do not start it again with the old ID.
3. Configure the new node with the reserved ID, `"replacement_learner": true`, an empty folder, concrete IP addresses and the same cluster secret, in `secret_file` or `CASSQL_CLUSTER_SECRET`. Also reserve the port after the TDS port. In `cluster.peers`, keep the original list, without the new node. Start it with `cassql --config NODE4.json`, without `--bootstrap-raft`.
4. On the `rw` port, with a login that has `CONTROL SERVER`, send the request as a single batch, outside a transaction. Generate a new UUID for `request`:

```sql
EXEC cassql_replace_raft_node {"request":"fdb05c9e-37cb-4ab8-bfa6-7fc1b2421d24","retired_id":3,"new_id":4,"raft_addr":"192.0.2.14:17600","tds_addr":"192.0.2.14:1433"}
```

5. If the response is “Resultado pendente” (result pending), repeat the same request with the same UUID until you get “Substituição Raft confirmada.” (replacement confirmed). The new node becomes a voter and the dashboard warning goes away.

**If any current node joined as a replacement**, add the list of today's voters, with each one's Raft address, to the new node's `cluster` block. All of them must be in `replacement_transport.peers`:

```json
"replacement_voters": { "1": "192.0.2.11:17600", "2": "192.0.2.12:17600", "4": "192.0.2.14:17600" }
```

After the promotion, remove `replacement_voters`.

**If there is an availability group**, add the new node with `ADD REPLICA`, remove the old one with `REMOVE REPLICA` and run `JOIN` on the new node. Until it is added, it refuses user databases with 976 while it is a secondary.

**Certificate expiry.** An expired certificate blocks new connections between nodes. Act before it expires:

- **Original nodes:** stop all nodes, replace their certificates and keys, issued by the same CA, update the list on every node and start them.
- **A node that joined as a replacement:** change the certificate without changing the ID, with every node on 0.2.7 and before it expires:
  1. Issue the new certificate from the same CA, with the same name. Compute the numbers of the old and the new one:

```powershell
$cert = [Security.Cryptography.X509Certificates.X509Certificate2]::new((Resolve-Path .\node4.pem).Path)
[Security.Cryptography.SHA256]::Create().ComputeHash($cert.RawData) -join ','
```

  2. On the `rw` port, with `CONTROL SERVER`, send the request as a single batch. Put the 32 numbers of the old certificate in `old_leaf`, those of the new one in `new_leaf`, and generate a UUID for `request`:

```sql
EXEC cassql_rotate_raft_leaf {"request":"0c6f0f0e-1f0b-4f0e-9d5a-6a3f4f4f2b10","node_id":4,"old_leaf":[...],"new_leaf":[...],"finalize":false}
```

  3. Stop that node, replace its certificate and key, also in the `peers` list, and start it.
  4. Send the same request, with the same UUID and `"finalize":true`. The old certificate is no longer accepted.
  5. Update the `peers` list on the other nodes, restarting one at a time.

  After the first change, 0.2.6 no longer opens the folder. If the certificate expired before step 2 and the node became unreachable, replace it using a new ID.
- **Certificate list:** keep the `.pem` of every active node. A retired node's certificate can leave the list once the replacement is confirmed.

#### Bringing an existing casSQL server into a cluster

1. Stop the source server and make a backup. Check its folder with `cassql --check-convert-from SOURCE`. The check uses a temporary copy and lists blockers without changing the source.
2. In `NODE1.json`, configure the node with the lowest ID and an empty `data_dir` separate from the source. Run `cassql --config NODE1.json --convert-from SOURCE`. The source stays intact.
3. Start that node without `--bootstrap-raft`. Start the other nodes with empty folders and `--bootstrap-raft`. They receive the cluster's snapshot.

The Windows test converted 5 GiB and copied it to the other nodes.

## Bringing in a SQL Server database

**Since `v0.1.1`.** There are two ways, and both use the same SQL Server page reader.

**From a `.bak`.** Since `0.2.8`, casSQL restores full and differential backups from SQL Server 2016, 2019, 2022 and 2025, with the default compression (MS_XPRESS) or uncompressed. The source database may be in use: the log contained in the backup is applied.

The file path is read by the server, not by the client:

```sql
RESTORE HEADERONLY FROM DISK = 'C:\bak\Sales.bak';
RESTORE DATABASE Sales FROM DISK = 'C:\bak\Sales.bak';
RESTORE DATABASE Sales FROM DISK = 'C:\bak\Sales.bak' WITH FILE = 2, REPLACE;
```

**Backup in several files.** List every file of the set, in any order:

```sql
RESTORE DATABASE Sales FROM DISK = 'C:\bak\Sales_1.bak', DISK = 'C:\bak\Sales_2.bak';
```

**Full and differential.** The differential must have been taken from that same full backup:

```sql
RESTORE DATABASE Sales FROM DISK = 'C:\bak\Sales_full.bak' WITH NORECOVERY;
RESTORE DATABASE Sales FROM DISK = 'C:\bak\Sales_diff.bak' WITH RECOVERY;
```

Between the two commands the database stays in `RESTORING`. Keep the full backup files in place: the data is only imported by the second command. With `REPLACE`, the existing database is not accessible until then.

**From the data files** (`.mdf` and `.ndf`):

```sql
CREATE DATABASE Legacy ON (FILENAME = 'C:\data\Legacy.mdf'), (FILENAME = 'C:\data\Legacy_2.ndf') FOR ATTACH;
```

The `.ldf` is never read. Attach files from a detached database or from a server that was stopped normally; files that depend on the log are refused with error 1813, and incomplete ones with 5172. Copy the `.mdf` and every `.ndf` together: files from different moments are refused (5173) when the difference is detected, but **an older `.ndf` in which only rows changed may still be accepted, with outdated data**. A database with TDE is refused (33111). As in SQL Server, the `.mdf` is enough: the `.ndf` files it records and that were not given are opened at the path stored in the `.mdf`, and if one is not there the command fails with error 5120 naming the file (then pass it in another `FILENAME`).

**Multiple files and filegroups:** tables in several `.ndf` files, in different filegroups, partitioned across filegroups, LOBs in their own filegroup and read-only filegroups are imported. Partial backups (`READ_WRITE_FILEGROUPS`) are accepted: a table from a filegroup missing in the backup is skipped with a note, not created empty. In a database with a memory-optimized filegroup, disk-based tables come in and memory-optimized ones do not (the message says so). FILESTREAM has not been tested.

| Imported | Not imported |
| :--- | :--- |
| Tables with the original schema, columns and rows, including `ROW` or `PAGE` compression | Memory-optimized tables and tables with a clustered columnstore index |
| Primary and foreign keys, `UNIQUE`, `DEFAULT`, `CHECK` and indexes | Columnstore, XML and spatial indexes, and indexes on views |
| Views, procedures, functions and triggers | Modules with T-SQL that casSQL does not accept or created `WITH ENCRYPTION` |
| `IDENTITY`, sequences, synonyms and types | Users, roles, permissions and extended properties |
| Off-row values: `text`/`ntext`/`image`, `(max)` types, row-overflow | FILESTREAM data |
| Secondary data files and partitioned tables | Partition functions and schemes: the table comes in with a single partition |

**Read the `RESTORE` message before using the database.** It lists, with name and reason, what was left out or came in different from the source.

**What comes in different:**

- `geography`, `geometry`, `hierarchyid` and `vector` come in as binary.
- `sql_variant` keeps its values, but some change type: `money` becomes `decimal`, and `varchar` becomes `nvarchar`.
- A sparse column loses the `SPARSE` property. A typed XML column loses schema validation.
- A temporal table (`SYSTEM_VERSIONING`) becomes an ordinary table.
- **A column with a data mask (`MASKED WITH`) comes in without the mask:** whoever reads the table sees the real values.
- Modules created with `ANSI_NULLS` or `QUOTED_IDENTIFIER` set to `OFF` come in with a warning. casSQL does not have these options per module.

**What is refused, with its own message:**

- A backup with ZSTD compression, encrypted (`WITH ENCRYPTION`) or from a database with TDE, and a database with Ledger tables.
- A damaged or truncated backup, and a set with a file missing (3132) or from another backup.
- A differential from another base (3136) or `WITH NORECOVERY`.
- `RESTORE LOG`, `STANDBY` and `STOPAT` on a Microsoft backup, and file or filegroup backups (`FILEGROUP =`).
- A backup with memory-optimized table log (3013), such as Microsoft's `WideWorldImporters-Full` and `AdventureWorks2016_EXT` files. `WITH CONTINUE_AFTER_ERROR` imports the pages as they are, without applying the log: **the data may be inconsistent**.

The Raft cluster does not support Microsoft `.bak` files.

In every refusal tested, the existing database stayed intact. If the server crashes during `RESTORE`, the incomplete database is removed at the next start.

**What was checked:** 368 backups taken with the database in use, on SQL Server 2016, 2019, 2022 and 2025, compressed and uncompressed, equal to the source; sets of 2 and 3 files, equal to the single file; differential with the database in use, equal to the source; 275 refusal cases. The largest database used is about 545 MB. For 2012, 2014 and 2017, only the row counts of the `AdventureWorksLT` samples.

Other notes:

- With `REPLACE`, the existing database is only swapped after the new one has been fully imported.
- `char`/`varchar`/`text` with a collation outside code page 1252 become `nchar`/`nvarchar`/`ntext`. Outside Windows, only 1252 and UTF-8 are decoded: other non-ASCII values come in as `NULL` and are counted in the message.
- `xml` in SQL Server's binary format comes in as bytes, not as text.
- `cassql-cli restore` does **not** restore Microsoft `.bak` files; use the `RESTORE DATABASE` command on a running server.
- **Do not use `FOR ATTACH` from `v0.1.0`.** It exists, but returns wrong data without a warning: swapped columns or `NULL` in tables whose clustered key is not the first column, only one partition of partitioned tables, invalid rows from compressed tables and `NULL` for off-row values.

Full guide: [`docs/OPERACAO_E_RESTORE.md`](docs/OPERACAO_E_RESTORE.md), section 6.5.

---

## Main features

- **MS-TDS 7.4 and 8.0 protocol with native TLS (`rustls`):**
  - `PreLogin`, `Login7`, `SQL Batch`, `RPC` (`sp_executesql`, `sp_prepare`/`sp_execute`/`sp_prepexec`/`sp_unprepare`), `TransactionManager` and `Attention`.
  - MS-TDS 7.4 with encapsulated TLS and **TDS 8.0 Strict** (ALPN `tds/8.0`) on the same port.
  - Connection limit and Slowloris protection (30 s for the handshake, 600 s of inactivity).
  - Since `v0.1.1`, the SQL Server 2025 types `json` and `vector(n)` travel in binary (`0xF4` / `0xF5`) to clients that negotiate the feature; others still receive text.
- **Relational and procedural T-SQL:**
  - `SELECT` with joins, `APPLY`, subqueries, `UNION`/`INTERSECT`/`EXCEPT`, `GROUP BY`/`HAVING`, `TOP`, `OFFSET ... FETCH`, **window functions**, **recursive CTEs**, `PIVOT`/`UNPIVOT`, `FOR JSON PATH` and `FOR XML`.
  - Full DML (`INSERT`/`UPDATE`/`DELETE` with `OUTPUT`, `SELECT INTO`, `INSERT EXEC`, `MERGE`, `TRUNCATE`) and multi-database DDL (`DATABASE`, `SCHEMA`, `TABLE`, `INDEX`, `VIEW`, `PROCEDURE`, `FUNCTION`, `TRIGGER`, `SEQUENCE`, `SYNONYM`, `SERVER ROLE`).
  - Constraints checked at run time (`PRIMARY KEY`, `FOREIGN KEY` with `ON DELETE`/`ON UPDATE` actions, `UNIQUE`, `CHECK`, `DEFAULT`, `NOT NULL`, `IDENTITY`) with SQL Server error codes (`2627`, `547`, `515`, `8115`, `8134`).
  - Procedural blocks and cursors: `DECLARE`, `IF`/`ELSE`, `WHILE`, `WAITFOR`, `BEGIN TRY`/`CATCH`, `THROW`, `RAISERROR`, `#tmp` temporary tables, `OUTPUT` parameters, module nesting up to 32 levels (error 217), as in SQL Server.
  - SQL Server types: `DECIMAL` up to precision 38, `MONEY`, `UNIQUEIDENTIFIER`, `NVARCHAR(MAX)`, collations, three-valued logic, `PARSE`/`TRY_PARSE` with cultures, `json`, `vector(n)` (float32) and `VECTOR_DISTANCE`.
  - Since `v0.1.1`, `datetime2(7)`, `time(7)` and `datetimeoffset(7)` store SQL Server's 100 ns (`v0.1.0` truncates to microseconds).
  - Since `0.2.0`, T-SQL from SQL Server 2025: regular expressions (`REGEXP_LIKE`, `REGEXP_REPLACE`, `REGEXP_SUBSTR`, `REGEXP_INSTR`, `REGEXP_COUNT`, `REGEXP_MATCHES`, `REGEXP_SPLIT_TO_TABLE`), without backtracking and without a new dependency, with a memory ceiling and client cancellation (see the [Known limitations](#known-limitations)); `BASE64_ENCODE`/`BASE64_DECODE`, `UNISTR`, `EDIT_DISTANCE`, `EDIT_DISTANCE_SIMILARITY`, `JARO_WINKLER_DISTANCE`, `JARO_WINKLER_SIMILARITY`, two-argument `SUBSTRING`, `DATEADD` with `bigint`, `VECTOR_NORM`, `VECTOR_NORMALIZE` and `VECTORPROPERTY`; the `||` operator and `||=` assignment, `CURRENT_DATE`, `PRODUCT()`, `JSON_OBJECTAGG` and `JSON_ARRAYAGG`; compatibility level 170 as the default for new databases.
  - More than 170 queryable system views (`sys.*` and `INFORMATION_SCHEMA.*`) and DMVs such as `sys.dm_exec_sessions`, `sys.dm_exec_requests` and `sys.dm_tran_locks`.
- **Storage, WAL and transactions:**
  - **8 KB** pages with **CRC32**, a configurable **LRU** Buffer Pool, **LOB** overflow and B-Tree indexes.
  - **WAL** with CRC32, tail repair, `CHECKPOINT` and **ARIES** recovery (Redo/Undo). Scope of the recovery tests: see [Known issues](#known-issues).
  - SQL Server's isolation levels, including `SNAPSHOT` and `READ_COMMITTED_SNAPSHOT`, 12 lock modes, deadlock detector (error `1205`) and **MVCC** (error `3960`).
- **Backup and restore in `.bak` (MTF 1.0):**
  - `BACKUP DATABASE`/`LOG` (`FULL`, `DIFFERENTIAL`, `COPY_ONLY`, `COMPRESSION`, `CHECKSUM`, `INIT`/`NOINIT`) and `RESTORE DATABASE`/`LOG`/`HEADERONLY`/`FILELISTONLY`/`LABELONLY`/`VERIFYONLY` (`FILE`, `MOVE`, `REPLACE`, `RECOVERY`/`NORECOVERY`).
  - **AES-256-GCM** backup encryption through `cassql-cli`.
  - Since `v0.1.1`: reading Microsoft SQL Server `.bak` and `.mdf` files. See [Bringing in a SQL Server database](#bringing-in-a-sql-server-database).
- **Security:**
  - Passwords with **PBKDF2-HMAC-SHA256** (100,000 iterations, random salt, constant-time comparison) and lockout after 5 failed logins (300 s).
  - **RBAC** (`GRANT`/`DENY`/`REVOKE`, fixed and custom roles) and a JSONL audit trail (`security_audit.log`).
  - Since `0.2.0`, **Windows authentication** in the Windows server: SSPI (Negotiate) inside TDS 8.0 Strict, bound to the TLS certificate, with the login identified by its SID (`CREATE LOGIN [DOMAIN\user] FROM WINDOWS`). See [Windows authentication](#windows-authentication).
  - **SMK → DMK → symmetric keys / certificates** hierarchy with AES-256-GCM.
- **Operation:**
  - **SQL Agent** compatible with `msdb` (multi-step jobs, schedules, history, alerts, operators).
  - `DBCC CHECKDB`, `sp_configure`, `sp_who`/`sp_who2`, `sp_help*`, `sp_spaceused`, `sp_rename` and structured logs with `RUST_LOG`.
  - Since `v0.1.1`, `cassql.exe` runs as a native Windows service.
- **Auditable code:** a Cargo workspace with 25 members and dependencies locked in `Cargo.lock`. The native calls for Windows authentication are in `cassql-tds` (SSPI and certificate) and `cassql-auth` (SID resolution), conditional on the platform.
- **Since `0.2.4`:**
  - Service Broker within a database, across databases and between casSQL servers, with queues, `SEND`, `RECEIVE` and internal activation ([guide](docs/SERVICE_BROKER.md), in Portuguese).
  - CLR: functions, procedures, aggregates, triggers and types in C#, in an isolated process with .NET 10 ([guide](docs/CLR.md), in Portuguese).
  - Ledger (blockchain): tables with history, digest and verification, which reveal tampering but do not prevent it ([guide](docs/LEDGER.md), in Portuguese).
- **Since `0.2.5`:**
  - Query Store per database, with history, reports in casStudio and forced plans.
  - Reading, listing and cycling the server and Agent logs with `sp_readerrorlog`, `sp_enumerrorlogs` and `sp_cycle_errorlog`.

---

## Verified compatibility

| Client / driver | Stack | What was verified | When |
| :--- | :--- | :--- | :--- |
| **SSMS 19.2 and 20.2, graphical interface** | Server reported as `16.0.1000.6` | Creating and changing tables: columns, types, keys, `IDENTITY`, `CHECK`, `UNIQUE`, indexes and foreign keys; table re-creation with data; Object Explorer, "Script as CREATE" and "Edit Top 200"; login with and without permission | 2027-01-01, `0.2.8` |
| **SSMS 19 / 20 + Microsoft SMO (`172.64.0`)** | `Microsoft.Data.SqlClient 6.0.1` | Connection, Object Explorer, `Table.Create()`/`Script()`, `View.Create()`, `BACKUP`/`RESTORE` | 2026-11 audit |
| **SMO library of SSMS 21 / 22 (`181.48.0`)**, server announcing itself as 2025 (since `0.2.0`) | .NET / MS-TDS 7.4 | 43 of 43 scenarios: connection, `Database.Create`, `Table.Create` (including with `vector`), `Script()` with `LEDGER`, `OPTIMIZED_LOCKING` and `ADR`, changing the compatibility level and `KillDatabase` with an open session. Library only: the SSMS graphical interface was not tested | 2026-12-21, `0.2.0` |
| **SqlClient 8.0.0, ODBC 17 and 18, JDBC 13.6.3, SMO 181.48.0 and `sqlcmd`** | MS-TDS | The project's driver tests (`tools/driver-tests`), 0 failures | 2026-12-29, `0.2.5` |
| **SqlClient 6.1.8, ODBC 17 and 18, JDBC 12.10, SMO libraries of SSMS 19 and 20** | MS-TDS 7.4 / 8.0, TLS | SQL `LOGIN7`, default and explicit database, wrong password refused (18456) and enumeration of `master`, against the server from the candidate Windows ZIP (revision `cfa2e41`) | 2026-12-21, `0.2.0` |
| **SMO libraries of SSMS 19.2 and 20.2 (`16.200` and `17.100`)**, server announcing itself as 2025 (since `0.2.0`) | .NET / MS-TDS 7.4 | 15 of 15 scenarios per combination. They predate SQL Server 2025 (Microsoft declares them up to 2022): they treat the 17.x server as `Version140`, the database `Script()` comes out without `LEDGER`, `COMPATIBILITY_LEVEL` and `ACCELERATED_DATABASE_RECOVERY`, and `Database.Alter()` of the compatibility level sends nothing (it works through T-SQL). `Encrypt=true` fails because the server does not start with TLS by default. The graphical interface was not tested | 2026-12 |
| **DBeaver** | `mssql-jdbc` 13.2.1 | 42/42 on the queries of the `org.jkiss.dbeaver.ext.mssql` plugin | 2026-11 audit |
| **`sqlcmd` (ODBC Driver 17)** | ODBC / MS-TDS 7.4 | Audit of the 462 T-SQL commands; on `v0.1.1`, the live tests of `RESTORE`, `FOR ATTACH` and the new types | 2026-11 and 2026-12 |
| **`Microsoft.Data.SqlClient 8.0.0`** | .NET / MS-TDS 7.4 | Binary `json` and `vector`: metadata and values identical to those of a real SQL Server 2025 | 2026-12, `v0.1.1` |
| **unixODBC (`isql`)** and **FreeTDS (`tsql`)** | `libtdsodbc.so` / MS-TDS 7.4 | Connection, DDL, DML and catalog queries | 2026-11 audit |
| **`cassql-cli`** and **cas Management Studio** | MS-TDS 7.4 / 8.0 Strict | The project's own tools, covered by the workspace tests | On every change |
| **cas Management Studio, Windows authentication** | SSPI / TDS 8.0 Strict | Logon with a local Windows account (NTLM), validated CA and identity preserved in new connections. A mismatched TLS binding and `trust_cert` are refused | 2026-12-17, `0.2.0` |

**Not tested yet** with the binary `json` and `vector` types: ODBC Driver 18, JDBC, TDS 8.0 Strict sessions and bulk copy. `float16` elements in `vector` are not supported.

Since the authentication change of 2026-12-17, the server refuses a `LOGIN7` whose declared size differs from the packet received (17832). SqlClient, ODBC 17/18, JDBC and SMO were tested again after it; DBeaver and FreeTDS were not. The SSMS 19.2 and 20.2 graphical interface was tested in `0.2.8`.

---

## Security notes

- **Safe bind by default:** the server listens only on **`127.0.0.1:1433`**. `--listen-local-ips` also opens the port on the machine's IPs and refuses other computers: turn it on only if you need `localhost`.
- **No default password on the network:** while `sa` still has the bootstrap password, the server **refuses to start** on an external interface (for example `0.0.0.0`).
- **Set the `sa` password before the first start.** `CASSQL_SA_PASSWORD` does not change the password of an existing folder. With authentication enabled, the server checks the persisted password even when the variable is set. To replace the bootstrap password, connect locally and use `ALTER LOGIN` before allowing remote access.
- **The 12-character policy belongs to the installer.** The server does not enforce that minimum in `--sa-password`: choosing a strong password is up to you.
- **TLS in transit:** for access from outside `127.0.0.1`, use `--tls-cert` and `--tls-key`.
- **Never use `--no-auth`** outside isolated local tests.
- **Permissions are also checked in procedural commands (fixed in `0.2.0`; `v0.1.1` did not check them):** `ALTER DATABASE` and `RECONFIGURE` require the permission (errors 5011 and 5812); `KILL` requires `ALTER ANY CONNECTION` (error 6102); cursors (`OPEN`) and subqueries in `DECLARE`, `SET`, `IF`, `WHILE`, `PRINT`, `RETURN`, `THROW`, `RAISERROR`, `WAITFOR`, `VALUES`, `INSERT ... VALUES`, `TOP`, table-function arguments (`STRING_SPLIT`, `OPENJSON`), CTEs and the `SET` of `INSERT`/`UPDATE`/`DELETE`, and the source and clauses of `MERGE`, require `SELECT` on the tables (error 229). The same applies to subqueries in the arguments of `EXEC`, `sp_executesql` and `INSERT ... EXEC`, in `OUTPUT` (whose `INTO` requires `INSERT` on the target table), in `OFFSET`/`FETCH`, `WITHIN GROUP`, the frame bound and the `CONVERT` style, to `FETCH ABSOLUTE`/`RELATIVE` and `DBCC` arguments, and to a column read by a correlated subquery (error 230). User functions require `EXECUTE` (scalar) or `SELECT` (table-valued). `DBCC CHECKDB`, `CHECKTABLE` and `SHRINK*` require `sysadmin` or `db_owner` (error 2571; casSQL's `CHECKTABLE` checks the whole database, so owning the table is not enough, nor is `db_ddladmin`, which SQL Server accepts for that command), and `DBCC CHECKIDENT` requires `ALTER` on the table (an approximation of the owner), `db_owner` or `db_ddladmin` (error 2557). `CREATE VIEW #v` and `CREATE FUNCTION #g` raise 4103 and 1074, as in SQL Server, and the temporary procedure `#p` runs with the caller's permission. A CTE named after a table you have no `SELECT` on no longer hides the read of that table (`WITH seg AS (SELECT * FROM seg) SELECT * FROM seg` used to return the table). `UPDATE` and `DELETE` require `SELECT` on the columns that `SET` and `WHERE` read; user functions in `DEFAULT`, `CHECK` and computed columns of `#temp` and `@table` require `EXECUTE`; `sp_addextendedproperty` requires `ALTER` on the object (or `db_owner`/`db_ddladmin`); the other `DBCC` commands and `xp_readerrorlog` follow the "Permissions" section of each Learn page (2571, 2557, 229). Triggers chain ownership as procedures do, and `SELECT` on only some columns is enough where the command asks for "some column" (`COUNT(*)`, `MERGE`). The catalogs follow SQL Server's metadata visibility: without permission on the object, `sys.*`, `INFORMATION_SCHEMA`, `OBJECT_DEFINITION` and `sp_helptext` do not show it (`VIEW DEFINITION` reveals the text), and without `VIEW SERVER STATE` the session views and `sp_who` show only your own session. The `#p` procedure stays only in the session that created it. In `v0.1.1` any login could alter another user's database (and set it `OFFLINE`), kill another login's session (including `sa`'s), and a user without `SELECT` could read a table through these paths: upgrade if you give logins to users without `sysadmin`.
- Hardening checklist and vulnerability reporting: [`SECURITY.md`](SECURITY.md).

### Windows authentication

In casStudio for Windows, choose **Windows Authentication**. The client uses the account of the current session and requires TDS 8.0 Strict with a validated TLS certificate. Configure `--tls-cert` and `--tls-key` on the casSQL server for Windows and point casStudio to the trusted CA in **Options → CA certificate**. The name used to connect must appear in the certificate. The local account was validated; domain Kerberos still needs certification with the SPN `MSSQLSvc/<FQDN>:<port>` registered for the service account.

An administrator registers the individual account with `CREATE LOGIN [DOMAIN\user] FROM WINDOWS` and links the login to the databases and permissions it needs. In **Security → Logins → New**, casStudio generates the same command. The link uses the SID, and the login has no SQL password. Windows groups are not accepted as logins. `sys.dm_exec_connections.auth_scheme` and `CONNECTIONPROPERTY('auth_scheme')` report `NTLM` or `KERBEROS` in these sessions, and failed Windows logons are kept in the audit trail.

As in SQL Server, `DROP LOGIN` refuses with error 15434 a login that has an open session, and `ALTER USER ... WITH LOGIN` requires `CONTROL` on the database and does not change the user type (33016/33017).

The server binds the negotiation to the TLS certificate of the connection (`tls-server-end-point`) and does not accept Windows authentication without TLS or with `trust_cert`. There is no full EPA (Extended Protection) certification.

Before registering the first Windows login, keep a copy of the data folder. Earlier versions expect a password hash in every login and do not open a `security.json` that contains a Windows login.

### Microsoft Entra (experimental)

**Not certified on a real Entra tenant.** FEDAUTH was tested only with a test OIDC issuer (16 scenarios: delegated and application logins, missing token, expired token, token from another tenant or audience, invalid signature, unknown key, disabled principal and no fallback to the SQL password). Use it in staging before relying on it.

- **Server:** only in standalone mode, with TLS and authentication on, and with the `entra` section in the configuration: `helper` (absolute path of the `cassql-entra` helper, .NET 10), `tenant_id`, `audience` and `resource`. Without the section, the FEDAUTH request is refused. The server accepts FEDAUTH in TDS 8.0 Strict and in TDS 7.4 over TLS. The helper validates signature, issuer, audience, tenant and expiry. It keeps the OIDC metadata in `<data_dir>/entra-oidc-cache` for 12 h; when a token brings an unknown key, it forces a new fetch at most every 5 min. The helper is **not included in the packages**: build `tools/cassql-entra`.
- **casStudio:** uses only TDS 8.0 Strict. The six methods (MFA, legacy Password, Integrated, Service Principal, Managed Identity and Default) are enabled when the environment sets `CASSQL_ENTRA_HELPER`, `CASSQL_ENTRA_TENANT_ID` and `CASSQL_ENTRA_RESOURCE` (plus `CASSQL_ENTRA_CLIENT_ID` for the public-client methods). Integrated is Windows only. Legacy Password (ROPC) only with `CASSQL_ENTRA_ALLOW_ROPC=1`.
- **Session:** when 120 s are left before the token expires and there is no open transaction, casStudio reconnects with a new token; with the interactive method, this happens on the next request. The server checks validity on every packet it receives and ends a session whose token has expired (SQL Server does not do this).

**SQL Server Authentication** is still available.

---

## Known limitations

1. **Alpha / Beta stage:** it does not replace Microsoft SQL Server in critical production. Validate your workload and keep backups outside casSQL.
2. **Scalability:** the indexes persisted in `indexes.json` operate in memory and the catalog uses a global `Mutex`. The focus today is light and medium workloads.
3. **Microsoft SQL Server `.bak` (partial support):** full backups, in one or more files, and differentials. No ZSTD, encryption, TDE, `RESTORE LOG` or use in the cluster. Not everything is imported: see the list in [Bringing in a SQL Server database](#bringing-in-a-sql-server-database).
4. **Not supported:** Replication, Mirroring, Log Shipping, Linked Servers, MSDTC, In-Memory OLTP, Columnstore, Full-Text Search, `GEOGRAPHY`/`GEOMETRY`, `HIERARCHYID`, MARS, Bulk Load (`0x07`; for this reason SMO `TransferData` copies only the structure and raises error 102 on the data), Windows authentication on Linux/macOS servers, Windows groups as logins, TDE, Always Encrypted, RLS and Dynamic Data Masking. For Always On, see the [availability group](#availability-group) of the experimental Raft cluster. SQL CLR, Service Broker and Ledger have been available since `0.2.4`, with the limits described in each guide.
5. **Windows authentication (`0.2.0`):** validated only with a local account (NTLM) and with casStudio. Domain Kerberos, with the SPN `MSSQLSvc/<FQDN>:<port>` registered, has not been certified yet.
   **Microsoft Entra (`0.2.0`):** experimental, tested only with a test OIDC issuer. See [Microsoft Entra (experimental)](#microsoft-entra-experimental).
   **SSMS 21/22 and ordinary logins (`0.2.0`):** only the SMO library 181.48.0 was tested; the graphical interface and a login without `sysadmin` on a copy of real data were not certified.
6. **SQL Server 2025 (`0.2.0`), out of scope:** features in preview in SQL Server (JSON index, `JSON_CONTAINS`, `VECTOR_SEARCH`, `CREATE VECTOR INDEX`, `vector` with `float16`), those that depend on an external service (`sp_invoke_external_rest_endpoint`, `CREATE EXTERNAL MODEL`, `AI_GENERATE_CHUNKS`, `AI_GENERATE_EMBEDDINGS`), Change Event Streaming, ZSTD backup compression and the engine's internal optimizations (optimized locking, ADR in `tempdb`; `is_optimized_locking_on` is always 0).
7. **SQL Server 2025 (`0.2.0`), known differences in the new functions:**
   - `EDIT_DISTANCE` is Levenshtein: a transposition of neighboring letters counts 2, not 1. `JARO_WINKLER_SIMILARITY` rounds (`Colour`/`Yellow` gives 56 and `Microsoft`/`Msft` gives 51; example F on the Microsoft page shows 55 and 50, truncated, while the other examples on the page round).
   - The fuzzy functions (`EDIT_DISTANCE*`, `JARO_WINKLER_*`) compute with a non-binary `SQL_*` collation, where SQL Server refuses, and are always enabled (in SQL Server 2025 RTM they were in preview).
   - Fuzzy functions refuse input above 8000 characters (error 8116). Cost measured with two 8000-character inputs: `EDIT_DISTANCE` took 360 ms in release; passing `maximum_distance` stops the calculation early, with the same result. `EDIT_DISTANCE` and `EDIT_DISTANCE_SIMILARITY` honor client cancellation (error 3617).
   - `JSON_ARRAYAGG` and `JSON_OBJECTAGG` do not accept `OVER` (error 156); SQL Server's grammar accepts `OVER (PARTITION BY ...)`.
   - `||` does not apply the 8000-byte cut to non-`max` types.
   - `SELECT REGEXP_LIKE(...)` in the `SELECT` list is accepted and returns `bit`; SQL Server refuses it.
   - **Cost of regular expressions:** the engine is a Pike VM (no backtracking), not a DFA like SQL Server's RE2; the cost grows with text size times pattern size, and hostile patterns took from 12 s to minutes per call in release. Each call has a memory ceiling of 128 MiB (error 701 above it; simultaneous sessions add up, N × 128 MiB) and a work ceiling: about 2 billion steps per search and 3 billion summed over all matches of the call (some 10 s of CPU; above that, error 8623). `REGEXP_COUNT`, `REGEXP_REPLACE`, `REGEXP_MATCHES` and `REGEXP_SPLIT_TO_TABLE` add up the work of all matches: `(?s).*b|a` over 20 thousand `a` characters still answers, in about 6.5 s (quadratic); the limit for that pattern is near 24 thousand characters (24 thousand answers, 25 thousand raises 8623), and over 40 thousand the error comes in about 10 s. The call can be cancelled by the client's ATTENTION (error 3617; a `CommandTimeout` of 2 s and `SqlCommand.Cancel()` came back in about 2 s and 1 s). `REGEXP_REPLACE` or `REGEXP_MATCHES` output above 16 MiB raises error 8152; `REGEXP_MATCHES` checks the ceiling at each group, before building the rest. The last compiled pattern (up to 256 KiB of program) is cached per thread: `WHERE REGEXP_LIKE(column, 'pattern')` does not recompile for each row; different patterns alternating in the same query do recompile. The cache also keeps the working memory of the last search, up to 32 MiB per thread, for as long as the thread exists (an idle thread is ended after 10 s).
   - `RETURNING JSON` is accepted and ignored (output `nvarchar(max)`); the UTF-8 collation rule of `UNISTR` (error 9844) is not applied, and `UNISTR` is always announced as `nvarchar(max)` (the documentation says the type follows the input, without giving the exact rule). The fuzzy functions accept `(n)varchar(max)` (the documentation says these types are not accepted), and `||` accepts numeric and date operands (`'x' || 1` gives `x1`; the documentation restricts it to the character and binary categories).
   - Long messages: an error above 2047 UTF-16 units goes out with the first 2044 and an ellipsis (like `RAISERROR`), and `PRINT` is cut at 8000. SQL Server cuts `PRINT` of `nvarchar` at 4000; here up to 8000 arrive, because the cut is made in the protocol, which does not know the source type (`v0.1.1` sent the whole text and, above 65535 bytes, corrupted the session).
   - `PRODUCT` of `money` only has the type and ceiling of `money` when the argument type is known (table column, `CAST`); coming from `VALUES` or from an expression computed in a subquery (`SELECT m * 1 AS x ...`) it is `decimal(38,6)`, without range error 8115 (the value is not cut); from a column passed through by the subquery it is still `money`. `JSON_OBJECTAGG` and `JSON_ARRAYAGG` embed as JSON the result of `JSON_OBJECT`, `JSON_ARRAY`, `JSON_QUERY`, `JSON_MODIFY`, of another JSON aggregate and of `CAST(... AS JSON)`; a column of type `json` goes in as text (`["{\"a\":1}"]`). `UNISTR` accepts the doubled escape (`UNISTR(N'C:\\Logs')` gives `C:\Logs`), a behavior described outside Microsoft's documentation and not checked on a real SQL Server.
8. **Going back from `0.2.0` to `v0.1.1`:** do not reuse the data folder if there are `Relocate` records in the WAL, a pending restore or a registered Windows login (`v0.1.1` does not open that `security.json`). The test with 896 tables and 1,948,242 rows, equal counts and SHA-256 and an error-free `CHECKDB` was done **before** that change. In that test, `v0.1.1` also restored the new `.bak` files. Caveat: if `v0.1.1` writes the catalog (a `CREATE DATABASE`, for example), the `catalog_version` field of `catalog_meta.json` disappears, and on reopening in the new version the compatibility levels of `tempdb`, `model` and `msdb` go back to 170, even if you had chosen another. `master` and user databases are not affected. Workaround: reapply the `ALTER DATABASE ... SET COMPATIBILITY_LEVEL` commands. Objects created with the new syntax (`||`, `||=`, `JSON_*AGG`, `PRODUCT`, `CURRENT_DATE`) fail on `v0.1.1` (errors 102 and 156); a table with a `DEFAULT` that uses `||` refuses any `INSERT` there.

### Known issues

The `0.2.1` and `0.2.2` limits are in [`CHANGELOG.md`](CHANGELOG.md), under "Limites conhecidos" (Known limits); those of `0.2.3`, `0.2.4` and `0.2.5` are in the entry for each version.

The two items about `SET NOCOUNT` and metadata were reproduced on `v0.1.0` and `v0.1.1`.

- **Loss of committed rows after a process crash with an open transaction (`v0.1.0` and `v0.1.1`).** It did not happen again on `0.2.0` or `0.2.1`. Measured on 2026-12-24 with 12 scenarios of `UPDATE` growing the rows, with up to 12 MB changed, 1024 and 16 buffer pool pages, and the process killed with the transaction open or in the middle of the command: `v0.1.1` lost rows in 4; `0.2.0` and `0.2.1`, in none. A physical power cut was not tested. Upgrade and keep backups outside casSQL.
- **`SET NOCOUNT ON` does not suppress the count of a `SELECT`.** `sqlcmd` still shows `(n rows affected)`, which SQL Server does not do.
- **Metadata:** `sp_describe_first_result_set` does not exist (error 2812) and `DATALENGTH` returns `bigint` where SQL Server returns `int`.
- **Supplementary characters:** `LEN`, `LEFT`, `RIGHT`, `SUBSTRING`, `CHARINDEX`, `STUFF`, and `REVERSE` operate on characters in casSQL; SQL Server with a non-supplementary-character collation uses UTF-16 code units and may split a pair that UTF-8 cannot represent. `LEN(N'😀')` returns 2 in SQL Server with that collation and 1 in casSQL.

Found in the `0.2.0` tests and not fixed yet; almost all predate it (those that do not say so in the item itself). "Same on `v0.1.1`" was checked against the `v0.1.1` release (commit `7c2c42e`), and "this version" in the items below means `0.2.0`:

- **`CREATE DATABASE` ignores the compatibility level of `model`:** the new database is created with 170 even if `model` is at a lower level (SQL Server uses the lower of the two). Workaround: `ALTER DATABASE ... SET COMPATIBILITY_LEVEL = n` right after `CREATE DATABASE` (`CREATE DATABASE` has no `COMPATIBILITY_LEVEL` option; casSQL raises error 102). Same on `v0.1.1` (which used 160).
- **`RESTORE FILELISTONLY` of a `.bak` written before commit `28816a7`** shows `FileGroupId` 0 for the `PRIMARY` file.
- **`CHECKSUM(*)` collides** for different rows, and `CHECKSUM_AGG` raises error 195.
- **`sqlcmd` fails with "Error reading column data"** on one table of a real data folder; `Microsoft.Data.SqlClient` reads the same table without an error.
- **Malformed `catalog_meta.json` (`v0.1.0` and `v0.1.1`):** they open an empty catalog, and the first DDL writes over the file, losing the metadata. Since `0.2.0`, reading the file raises an error instead of opening empty (checked in the code). Keep a copy of the data folder outside casSQL.
- **`SET FMTONLY ON` is ignored:** a `SELECT` returns the rows and an `INSERT` or `UPDATE` under `FMTONLY` really writes (`SqlClient`'s `CommandBehavior.SchemaOnly` uses this `SET`). Tools that ask only for the schema of a write command (old designers, some ORMs, SSIS) may change data unintentionally. Same on `v0.1.1`.
- **`AVG(...) OVER (...)`** (window function) returns `float` for any type: `AVG(int) OVER` gives `2.3333333333333335` where SQL Server gives `2`, and `AVG(decimal) OVER` loses `decimal` precision. The plain aggregate is correct. Same on `v0.1.1`.
- **Announced type of plain `AVG`:** `AVG(money)` is announced as `decimal(38,6)` (SQL Server announces `money`), and `AVG` with no valid row (empty table or only `NULL`) is announced as `nvarchar` (SQL Server announces `decimal(38,6)`); the value, `NULL`, is correct. Typed clients (ORM, `DataTable`, `SchemaOnly`) see the different type. Same on `v0.1.1`, which announced `decimal(p,6)` with `p` from the first row.
- **Parameters and `RETURNS` do not check the range of the declared type:** the value is rounded to the scale, but one that exceeds the precision is accepted: a parameter `@a DECIMAL(5,3)` receives `1234567890.12` (SQL Server raises 8114), and a function with `RETURNS DECIMAL(5,3)` returns `1234567890.12000` (SQL Server raises 8115). `SET @x = value` and `SELECT @x = value` convert to the declared type since `0.2.4`. The variable's type is also not considered in `ISNULL`: `DECLARE @v DECIMAL(5,3) = NULL; SELECT ISNULL(@v, 0)` returns `0` (`int`) where SQL Server returns `0.000`, and `ISNULL(@v, 123456)` does not raise error 8115.
- **The conversion of `ISNULL` to the type of the 1st argument only applies to a column projected in the `SELECT` list:** in `WHERE ISNULL(s, d) > 100` and inside an aggregate (`MAX(ISNULL(s, d))`) the 2nd argument is not converted and does not raise 8115, and the result is more permissive than SQL Server's. It does not write or return a cut value. Exception, with a wrong value written: with a `date` column of known type, `ISNULL(date_column, 0)` returns `1970-01-01` where SQL Server raises error 257, and `SELECT ... INTO` writes that date to the new table.
- **`VARCHAR`, `NVARCHAR` and `VARBINARY` without a size in `CREATE TABLE` and `ALTER TABLE ... ADD` become `(max)`:** SQL Server creates `(1)` (`varchar(1)`, `nvarchar(1)`, `varbinary(1)`) and refuses a larger `INSERT` with error 8152; casSQL accepts it and writes the whole value (it never cuts or loses data). `CHAR`, `NCHAR` and `BINARY` without a size come out right (1, 2 and 1 bytes). In `DECLARE`, size 1 is applied (`DECLARE @s VARCHAR = 'abcdef'` returns `a`). The announced type of a `VARCHAR` variable, of the concatenation `CAST(a AS varchar) + CAST(b AS varchar)` and of `sys.objects.type` is `nvarchar(4000)`, where SQL Server announces `varchar(1)`, `varchar(61)` and `char(2)`; the value is correct. Same on `v0.1.1`. The `||` of this version inherits the same type: `'a' || 'b'` and `varchar(3) || varchar(4)` are announced as `nvarchar(4000)` (SQL Server announces `varchar`).
- **`ISNULL` with `varchar(n)` does not cut at the size of the 1st argument, and `SELECT INTO` writes to the new table a value larger than the column:** `ISNULL(varchar5_col, 'abcdefgh')` returns `abcdefgh` in a column announced as `varchar(5)` (SQL Server cuts at 5). `sqlcmd` (ODBC 17) aborts the read with "Error reading column data", and `SELECT ... INTO` creates the column as `varchar(5)` with the whole value written: the new table refuses its own data (error 2628 on `UPDATE`). Workaround: `CAST(ISNULL(...) AS varchar(n))` with the right size. Same on `v0.1.1`.
- **Other type, catalog and syntax divergences:** the columns of a `VIEW` do not appear in `sys.columns`; `SELECT 1 UNION SELECT 2 INTO t` (the `INTO` outside the 1st `SELECT`) and `INSERT ... SELECT ... INTO` are accepted and the `INTO` is ignored (SQL Server raises a syntax error); `SELECT ... INTO ... FOR JSON` creates the table with a JSON column (SQL Server refuses); `CREATE FUNCTION f() RETURNS TABLE AS RETURN` without a query is accepted and returns empty; a scalar function with `RETURN SELECT @x` is accepted and returns `NULL` (SQL Server rejects it at `CREATE`); `OUTPUT inserted.a` of a `varchar(30)` column comes out as `nvarchar(4000)`; `OBJECT_DEFINITION` of a default constraint is `NULL`; a binary literal (`0x010203`) in a union with `binary(n)` or `varbinary(n)` announces `varbinary(8000)` (SQL Server announces the size of the literal, `varbinary(3)`), and `SELECT INTO` creates the column as `varbinary(8000)`; `sqlcmd` shows a `varbinary(max)` column as `0x0` (the header width; `SqlClient` reads all the bytes, and `v0.1.1` does the same); in a `UNION`, an `nvarchar(max)` column or expression (`CONCAT`, `CAST(... AS NVARCHAR(MAX))`) WITH NO rows, united with `binary`/`varbinary`, announces the binary type (SQL Server announces `nvarchar(max)`; the value arrives intact), because a computed expression with no rows and of unknown type is also announced as `nvarchar(max)` and the two cannot be told apart; `CAST(0x01 AS BIT)`, `CAST(0x0102 AS DECIMAL)`, `FLOAT`, `DATE` and `DATETIME` of a binary raise error 245 or 8114 (SQL Server converts); `WHERE 0x0102 = 258` raises error 206 with casSQL internal text; `sys.columns.scale` is announced as `smallint` (SQL Server uses `tinyint`; the value is correct). Same on `v0.1.1`.
- **Computed column (`AS (expression)`): precision and definition text may differ from SQL Server:** since `0.2.4`, `sys.columns` shows the type of the expression and `sys.computed_columns` holds the definition. With an integer literal, the precision came out larger up to `0.2.7`: `b * 2` with `b` `decimal(9,2)` was `decimal(20,2)`, where SQL Server gives `decimal(11,2)`. `0.2.8` fixes columns created from then on, except in the Raft cluster. The stored text is `([a] + 1)`, where SQL Server stores `([a]+(1))`. A table created up to `0.2.3` still shows `sql_variant`: drop the column and add it again. Check the script SSMS generates for this column before using it.
- **Text with a decimal point or scientific notation becomes a truncated integer, without an error:** `CAST('3.5' AS INT)` returns `3`, `CAST('1e3' AS INT)` returns `1000`, `TRY_CAST('3.5' AS INT)` returns `3`, `INSERT` of `'3.9'` into an `INT` column writes `3` and `SELECT 1 UNION ALL SELECT '3.5'` returns `1` and `3`. SQL Server raises error 245 (and `TRY_CAST` returns `NULL`). Text without a fraction (`'7'`) converts correctly. Same on `v0.1.1`.
- **`COLLATE` in the column definition:** since `0.2.1` the collation is stored and appears in `sys.columns`, but comparisons still ignore case in `_CS_AS` and binary columns, and `UNIQUE` and `PRIMARY KEY` refuse `'A'` when `'a'` already exists. `COLLATE` inside the expression (`WHERE cs COLLATE Latin1_General_CS_AS = 'A'`) works, and is the workaround.
- **A `SYSNAME` column in `CREATE TABLE` is cataloged as `varchar` with `max_length` 0:** the value is written and read correctly, but `sys.columns` shows `varchar` (167) instead of `nvarchar(128)` with `user_type_id` 256, and "Script Table as > CREATE" in SSMS (SMO 181) writes `[s] [varchar] NULL`, which on a real SQL Server creates `varchar(1)`. SMO's `Table.Create` with `DataType.SysName` gives the same result. Workaround: declare `NVARCHAR(128) NOT NULL`. Same on `v0.1.1`.
- **`ROWVERSION` (`timestamp`):** the value comes from the server clock, not from a counter per database; if the clock is set back, new values may be lower than old ones. `@@DBTS` and `MIN_ACTIVE_ROWVERSION()` return a fixed value. In the Raft cluster the column is not filled in. In a `UNION` with a number the integer becomes the bytes of the text (`rv UNION ALL SELECT 5` gives `0x35`).
- **`UNION` of `json` and a number is accepted** (`js UNION ALL SELECT 5` returns `nvarchar` with the `5`; SQL Server refuses). A literal `NULL` AFTER a `*` in the same `SELECT` list (`SELECT *, NULL ...`) is not recognized as untyped and imposes `int` on the other branch (before the `*` it works). `binary`/`varbinary` in a `UNION` with a number, `bit` or GUID raises an error where SQL Server converts (`int` with `varbinary(5)` raises 8115 and SQL Server takes the 4 rightmost bytes; `tinyint` with `0x0102` raises 8115 and SQL Server gives 2; `bit` with `0x00` raises 245; `decimal`, `money` and GUID with binary raise 8114 or 245); the error replaces the `0` that the previous version returned.
- **`DATALENGTH` of `nvarchar` and `nchar` returns the number of characters, not bytes:** `DATALENGTH(CAST('abc' AS NVARCHAR(10)))` gives `3` (SQL Server: `6`), `DATALENGTH(CAST('ab' AS NCHAR(5)))` gives `5` (SQL Server: `10`) and the same applies to `nvarchar`/`nchar` columns. The literal `N'abc'` correctly gives `6`; `varchar`, `char` and `varbinary` are correct. Same on `v0.1.1`.
- **`HASHBYTES` of `nvarchar`/`nchar` uses 1 byte per character, and the hash does not match SQL Server's:** `HASHBYTES('SHA2_256', N'senha')` returns the same value as `HASHBYTES('SHA2_256', 'senha')` in `varchar` (SQL Server computes over the UTF-16LE bytes and returns a different one). An `nvarchar` hash written or checked on a SQL Server (password, signature, key) does not match the one computed in casSQL; a `varchar` hash matches. It is the same representation defect that makes `DATALENGTH` of an `nvarchar(n)` column return characters. Compute `nvarchar` hashes in the application. `CAST(... AS VARBINARY)` uses UTF-16LE since `0.2.4`.
- **`CONVERT(varchar, ..., 121 | 126 | 127)` of `datetime2(7)` and `datetimeoffset(7)` cuts the fraction to milliseconds:** `.1234567` comes out as `.123` (`CONVERT(VARCHAR(40), d7, 121)`, `CONVERT(VARCHAR(40), o7, 127)`); `CAST(d7 AS VARCHAR(40))` and style 0 come out with the right 7 places. The value does not keep the scale of the type, so the styled format uses 3 places. Same on `v0.1.1`.
- **`time` or `datetime2` united with `datetime` keeps the full fraction where SQL Server rounds to 1/300 s** (`time(7)` `10:11:12.3456789` with `datetime` gives `.3456789`; SQL Server gives `.347`; same on `v0.1.1`). **`vector` united with a number raises error 529** (`sql_variant` to `int`) where SQL Server raises 206 (`v0.1.0` raised 245; `v0.1.1` already raised 529), and **`vector` united with `vector` is announced as `nvarchar(max)`** (SQL Server announces `vector(n)`); the values arrive correctly.
- **`binary + binary` adds the bytes as numbers instead of concatenating, and the wrong value is written:** `DECLARE @a varbinary(5) = 0xFF, @b varbinary(5) = 0xA5; SELECT @a + @b` returns `420` (SQL Server returns `0xFFA5`), and `INSERT tb VALUES (0x01 + 0x02)` writes `0x00000003`. Workaround: use `||` (`@a || @b` gives `0xFFA5`) or `CONCAT`. Same on `v0.1.1`.
- **`LOCAL` cursors and cursor variables are not deallocated at the end of the batch** (nor after an error or cancellation): the cursor is still visible in the next batch (`DECLARE` with the same name raises 16915) and memory grows with cursors opened without `DEALLOCATE` (3000 batches of `SET @c = CURSOR FOR SELECT TOP 1000 ...; OPEN @c` took the process from 70 MB to 4 GB). Closing the connection frees them; since `0.2.3`, so does the pool reset. Use `DEALLOCATE`. Same on `v0.1.1`.
- **`DECLARE @v type = <expression that fails>` does not declare the variable:** the next statement that uses `@v` raises 137 (SQL Server declares `@v` as `NULL` and the next one goes on). In SMO, reading the whole `Server.Information.Properties` or `Server.Properties` raises 2812, because `xp_getnetname` does not exist (`Server.NetName` alone works). Same on `v0.1.1`.
- **Simultaneous logins slow down the per-row functions of every session**, because password verification holds a lock that they also consult (a query with `UPPER` on 300 rows went from 73 to 376 ms with 68 logins/s). Same on `v0.1.1`.
- **Syntax accepted where SQL Server refuses:** `VECTOR` without a dimension in `CREATE TABLE` (the column becomes `varbinary`); `CREATE`/`ALTER FUNCTION` and `PROCEDURE` after another statement in the same batch (SQL Server raises 111; here the stored definition includes the previous statement); assignment to an undeclared variable (`SET @nd = 1`, `SELECT @nd = 1`; SQL Server raises 137). An expression with more than about 256 chained operands (`'a' + 'a' + ...`) raises 8631 at run time, although the parser accepts up to 2000. Same on `v0.1.1`.
- **An integer literal above 2147483647 is `bigint`, not `decimal`:** `SELECT 2147483649 / 2` returns `1073741824` (SQL Server returns `1073741824.500000`, because the literal becomes `decimal`), and `SQL_VARIANT_PROPERTY(2147483649, 'BaseType')` gives `bigint`. In a `VALUES` with a decimal, the scale depends on the order: `VALUES (12345678901), (0.1234...899)` reserves the 19 digits of `bigint` and gives scale 19; in the opposite order it gives 27 (SQL Server gives `decimal(38,27)` in both); `VALUES (0.1234...890), (1)` gives `decimal(38,30)`, where SQL Server gives `(38,28)`. The values fit. **An aggregate inside an aggregate** (`SUM(SUM(x))`, `PRODUCT(PRODUCT(x))`) raises error 195 ("not a recognized built-in function name"), where SQL Server raises 130. Same on `v0.1.1`.
- **`JSON_ARRAY` and `JSON_OBJECT` escape nested JSON as text:** `JSON_ARRAY('a', JSON_OBJECT('n':'v'))` returns `["a","{\"n\":\"v\"}"]` where SQL Server returns `["a",{"n":"v"}]`. The aggregates `JSON_ARRAYAGG` and `JSON_OBJECTAGG` already embed the JSON correctly. Same on `v0.1.1`.
- **`DATEADD` on `datetime` and `smalldatetime` does not check the range of the type:** `DATEADD(year, -500, CAST('2000-01-01' AS datetime))` returns `1500-01-01` where SQL Server raises error 517 (writing the value to a `datetime` column raises error 242, with no corrupted data); the text of 517 mentions `datetime` for `datetime2` and `smalldatetime` too. A text literal with a time zone (`'2024-01-01T00:00:00+03:00'`) or with more than 3 places in the seconds (`'... 10:00:00.1234'`) is accepted and returns `datetimeoffset`/`datetime2`; the `DATEADD` page says SQL Server raises an error. `CAST('2024-01-01 10:00:00.1234567' AS DATETIME)` is also accepted and cuts to `.123` (SQL Server raises error 241). Same on `v0.1.1`.
- **Syntax:** `RETURN (SELECT ...) UNION ALL SELECT ...` in an inline table function raises error 156 (without parentheses in the 1st branch it works) and `ALTER DATABASE CURRENT SET ...` looks for a database called `current` (error 911). Same on `v0.1.1`.
- **`CURRENT_DATE` is treated as an identifier, not as a reserved word:** a column named `[current_date]` takes priority over the function in `SELECT CURRENT_DATE FROM t`; `SELECT [current_date]` without that column returns the date (SQL Server raises 207); `DEFAULT` and `CHECK` with `CURRENT_DATE` are stored as `[CURRENT_DATE]`, and the script of that definition taken to a real SQL Server references a column; `CURRENT_DATE()` with parentheses is accepted (the documentation only defines it without parentheses). The same already applied to `CURRENT_TIMESTAMP` on `v0.1.1`. `||` accepts `xml` and `json` as operands (the `||` page excludes them).
- **`SUM(bit)` and `AVG(bit)` are accepted** (they return `2` and `0.666...`; SQL Server raises error 8117, "operand data type bit is invalid"), and `SUM(real)` adds in `real` and raises 8115 when the sum goes above 3.4e38 (SQL Server adds in `float`). No wrong value is written. `INFORMATION_SCHEMA.COLUMNS` does not have the `DATETIME_PRECISION` column (error 207) and others from the ANSI standard are missing; SMO uses `sys.*`. Same on `v0.1.1`.
- **`CHAR(n)` and `BINARY(n)` in `ISNULL` do not cut at the size of the 1st argument, and `REAL` does not raise a range error:** `ISNULL(char3_col, 'abcdef')` returns `abcdef` where SQL Server returns `abc`; `ISNULL(varbinary4_col, 0x0102030405060708)` returns all 8 bytes; `ISNULL(real_col, 1e300)` returns `Infinity` (SQL Server raises 232). The value arrives whole through `SqlClient`, but `sqlcmd` (ODBC 17) aborts the read with "Error reading column data", and `SELECT ... INTO` writes to the new table a value larger than the column it created itself. Same on `v0.1.1`.
- **A `datetimeoffset` literal without seconds or with a one-part offset is refused (error 241):** `'2026-01-01 10:00 +00:00'`, `'2026-01-01 10:00 -03:00'`, `'2026-01-01 10:00 +0300'`, `'2026-01-01 10:00:00 -03'` and `'... +03'` fail; `'2026-01-01 10:00:00 +00:00'`, `'...00.123 +03:00'`, `'...00+00:00'`, `'...T10:00:00Z'` and `'... +0000'` work. Nothing wrong is written (the row is refused). In the other direction, an offset outside ±14:00 (`'2024-01-01T00:00:00+23:59'`) is accepted, where SQL Server raises 241, and `sqlcmd` aborts the read with "Error reading column data". Same on `v0.1.1`.
- **Direct `CAST('' AS DATE)` and `CAST('' AS DATETIME)` raise error 241** where SQL Server returns `1900-01-01`; inside `ISNULL`/`CASE`/`COALESCE` over a date column, `''` is already converted as in SQL Server. Same on `v0.1.1`.
- **`VALUES (1), (CAST('2026-01-01' AS DATE))` announces `int` and the value comes out as `0`** (SQL Server returns `date`, which has higher precedence, or error 206 with the integer); in the opposite order it gives `1970-01-01`. The announced type of `ISNULL(@i, 'x')` with `@i INT` comes from the 2nd argument (`varchar(1)`) and the value, `12345`, arrives whole. `VALUES (2.5), (0.123e0)` cuts the `float` to the scale of the decimal in the 1st row and returns `.1` (in the opposite order it is right), and `VALUES` rows with different numbers of columns are accepted, with `NULL` for the missing ones (`VALUES (1,2), (3)`; SQL Server raises error 10709). Same on `v0.1.1`.
- **Error numbers different from SQL Server, with no effect on data:** text that does not convert in a `UNION` with `decimal`, `float` or `money` raises 245 (SQL Server raises 8114 for the first two and 235 for `money`; `VALUES` already raises 8114), and the message says `varchar` for `N'abc'` too; `CAST('NaN' AS FLOAT)` and `'inf'` raise 8115 where 8114 is expected. Same on `v0.1.1`.
- **A `vector` sent by the client in binary format accepts `NaN`, infinity and 0 dimensions** (`INSERT t VALUES (0xA9010100000000000000C07F)` writes `[NaNe+000]`; `VECTOR_NORM(v, 'norminf')` returns `0.0`), where the text form (`'[NaN]'`) is refused; the written value cannot be read back as a vector. Same on `v0.1.1`.
- **Mixing text and numbers in `CASE`, `COALESCE` and `IIF` decides the type by the first row:** with a number in the first row, text that does not convert raises 245 (as in SQL Server); with text in the first row (`CASE WHEN k = 1 THEN 'abc' ELSE 2 END`) the column comes out as text and the `2` arrives as `'2'`, where SQL Server raises 245 (type precedence makes the result `int`). No data is lost. `CAST(1.5 AS MONEY) + ''` raises 8114 where SQL Server gives `1.50`. Same on `v0.1.1`.
- **`SELECT ... INTO`:** a computed column is created as `decimal(38, s)` (SQL Server creates the precision that the type rule computes: `decimal(23,2)` for `d * 1000` with `d` `decimal(18,2)`), and a result with no rows creates the column as `nvarchar(max)` (`SUM`/`MAX`/`MIN` over an empty set are also announced as `nvarchar`, and `ISNULL(aggregate, literal)` over an empty set comes out with the type of the literal, not of the aggregate: `ISNULL(SUM(d), 0)` announces `int` and `ISNULL(MAX(date), '1900-01-01')` announces `nvarchar`, where SQL Server announces `decimal(38,2)` and `date`; the value is correct); a later `INSERT` stores text and `ORDER BY` sorts as text (`1234567890120.00` before `2280.00`). On `v0.1.1` the computed column was created with the precision of the first row and the value was written cut.
- **DDL and `SELECT ... INTO` inside a procedure use the permission of the procedure's owner:** a user with only `GRANT EXECUTE` on a `dbo` procedure creates tables through it (`CREATE TABLE`, `SELECT ... INTO`, also with `UNION`). SQL Server checks DDL with the caller's permission (ownership chaining does not apply to DDL) and raises error 262; outside the procedure the same user gets 262 here too. Do not give `EXECUTE` on a procedure that creates objects to someone who is not allowed to create them. Same on `v0.1.1`; the form with `UNION` is from this version (on `v0.1.1` it did not create the table, because of the `SELECT ... INTO ... UNION` defect fixed in this version).
- **`ALTER DATABASE`, `RECONFIGURE` and `KILL` inside a procedure use the owner's permission:** a login with only `EXECUTE` on a `dbo` procedure that runs `ALTER DATABASE ... SET RECOVERY SIMPLE`, `RECONFIGURE` or `KILL` executes the command. Outside the procedure the same login gets 5011, 5812 and 6102, and SQL Server also checks the caller's permission inside it. Only give `EXECUTE` on a procedure that you accept running with the owner's permission. Same on `v0.1.1`, which did not check any of the three, not even outside the procedure.
- **Limits of the 2026-12-12 fixes (before `0.2.0`):** `ALTER TABLE #t` does `ADD`/`DROP` of columns and constraints, but `ALTER COLUMN`, `CHECK/NOCHECK CONSTRAINT` and `REBUILD` on `#temp` still raise 208. `DROP INDEX` on `#temp` raises 3701, and with `IF EXISTS` it reports success without removing the index; to change it, recreate the table. `CREATE` and `DROP PROCEDURE` of a `#procedure` are not undone by `ROLLBACK`. A CTE as the target of `UPDATE`/`DELETE` works for a single-table CTE only; with a join, `TOP`, `DISTINCT` or `GROUP BY` it raises 4405, and the command's `WHERE` uses the names of the base table. In `UPDATE t SET @v = column = expression` the expression is computed twice, so `NEWID()` and `RAND()` give different values in the column and in the variable. Metadata visibility filters `sys.*`, `INFORMATION_SCHEMA`, `OBJECT_DEFINITION`, `sp_helptext`, `sys.dm_exec_*`, `sysprocesses` and `sp_who`, but `OBJECT_ID()`, `sp_help`, `sp_tables` and `sp_columns` still show the object, and the text of a trigger in `sys.sql_modules` follows the name of the trigger, not that of the table.
- **`DATEADD` with empty text or with only the time raises error 241** (`DATEADD(day, 1, '')` and `DATEADD(hour, 1, '10:00')`; SQL Server returns `1900-01-02` and `1900-01-01 11:00`), and the result of `DATEADD` on text, `datetime` and `smalldatetime` is announced as `datetime2` (SQL Server announces `datetime` or the input type; the value is correct). Same on `v0.1.1`.
- **`CASE`, `IIF` and `COALESCE` with decimals whose digits add up to more than 38 raise error 8115** (`CASE ... THEN 12345678901234567890123456789.5 ELSE 0.123456789012 END`; SQL Server reduces the scale and returns `decimal(38,9)`). Same on `v0.1.1`.
- **Conversion to text in a format different from SQL Server for some types:** `CAST(CAST(1.5 AS MONEY) AS VARCHAR)` gives `1.5000` (SQL Server: `1.50`), `CAST(1e10 AS VARCHAR)` gives `1e+10` (`1e+010`), `time` comes out without padding the fraction (`10:11:12.5`; SQL Server: `10:11:12.5000000`) and `datetimeoffset` comes out without the fraction. `CONCAT` and `||` inherit these differences. Same on `v0.1.1`.
- **`JSON_QUERY` and `JSON_OBJECT` may reorder the keys of nested JSON and lose precision in large integers** (`12345678901234567890123` becomes `1.2345678901234568e+22`). Same in the code before this version (commit `28816a7`).
- **`SELECT ... INTO` of a `vector(n)` column creates the column as `varbinary`** (`sys.columns` shows `varbinary` with `max_length` 20 for `vector(3)`); the value is copied and read correctly. Same on `v0.1.1`.
- **`ROLLBACK` does not undo `SELECT ... INTO`:** `BEGIN TRAN; SELECT a INTO dbo.t FROM ...; ROLLBACK` leaves table `t` created and with the rows (`CREATE TABLE` is undone). Same on `v0.1.1`; the form with `UNION` is from this version, because before it the union did not create the table.
- **`INTO` in parentheses in the 1st branch, inside a CTE or in a derived table is ignored without an error:** `(SELECT a INTO dbo.t FROM src) UNION ALL SELECT 9` returns the rows and does not create the table (permission follows the same rule, so there is no bypass). Same on `v0.1.1`.
- **`IDENT_CURRENT` returns the value to someone without permission on the table** (the documentation says that, without permission, it may be `NULL`). Same on `v0.1.1`.
- **A database written by `v0.1.1` with a compatibility level outside 100 to 170** (it accepted 90 and 180) keeps that level when opened and on `RESTORE`; SQL Server raises a level below the minimum to 100. Fix it with `ALTER DATABASE ... SET COMPATIBILITY_LEVEL`.
- **System properties and procedures:** on Windows `SERVERPROPERTY('PathSeparator')` returns `/` (SQL Server returns `\`); `LicenseType` returns `NULL` (SQL Server returns `DISABLED`); `IsExternalGovernanceEnabled`, `IsServerSuspendedForSnapshotBackup` and `SuspendedDatabaseCount` return `NULL` instead of 0; `sp_server_info` returns only `DBMS_NAME` and `DBMS_VER`, with casSQL text, and ignores `@attribute_id`. `PRINT` of `nvarchar` above 4000 characters and `RAISERROR` with severity up to 10 are not cut as in SQL Server. Same on `v0.1.1`.
- **`CASE`, `COALESCE` and `IIF` with different types across branches announce the type of one branch and do not convert the values of the others:** the client reads a wrong value and `SELECT INTO` writes the raw value, so the read and the table diverge (`CASE .. THEN CAST(255 AS TINYINT) ELSE CAST(123.45 AS DECIMAL(5,2)) * 1000 END` creates `tinyint` with `123450.00`; `int` 2147483647 with `smallmoney` is read as `-1.0000`; `bit` with `decimal` is read as `0` and written as `1`; `datetime` with `datetimeoffset` loses the time zone on read). `UNION` does not have this defect (the type comes from the declared types of the branches). `decimal(38,38)` with `bit` in one of these branches also breaks the read. Use an explicit `CAST` in every branch. Same on `v0.1.1`.
- **`JSON_ARRAY` and `FOR JSON` of `decimal` go through `float`:** `JSON_ARRAY(CAST(1234567890123456.78 AS DECIMAL(18,2)))` gives `[1234567890123456.8]` and `FOR JSON PATH` does the same; the aggregates `JSON_ARRAYAGG`/`JSON_OBJECTAGG` keep all digits. Same on `v0.1.1`.
- **`CASE`/`COALESCE`/`IIF` of `varchar(8000)` with `nvarchar` creates, through `SELECT INTO`, an `nvarchar` column with `max_length` 16000**, a size that does not exist (`UNION` already creates `nvarchar(max)`), and `SELECT c INTO t FROM (VALUES (NULL), (NULL)) v(c)` creates the column as `sql_variant`. Same on `v0.1.1`.
- **In a `UNION`, a column declared `decimal(38, s)` does not reserve its own integer digits:** `d DECIMAL(38,30)` united with `CAST(0.1 AS DECIMAL(38,38))` creates `decimal(38,37)` through `SELECT INTO`, which refuses (8115) values that the source column accepts; SQL Server creates `decimal(38,30)`. The values of the union itself fit. From this version (before it the `SELECT` itself raised 8115).
- **JSON (`FOR JSON`, `JSON_ARRAY`, `JSON_ARRAYAGG`) writes binary in hexadecimal and date/time with a space:** `0xCAFE` comes out as `"cafe"` (SQL Server uses base64, `"yv4="`) and `datetime` comes out as `"2024-01-02 03:04:05"` (SQL Server uses `T`). Same on `v0.1.1`.
- **`DATEADD` returns scale 7** for `datetime2(3)`, `time(2)` and `datetimeoffset(3)` and does not round `datetime` to 1/300 s (the example in the documentation gives `.110`; here `.1110000`); it accepts `microsecond` and `nanosecond` on `datetime` and `smalldatetime` (the documentation refuses) and does not round `smalldatetime` to the minute. **`NCHAR` of half a surrogate pair** (`NCHAR(0xD83D)`) returns `NULL`. Same on `v0.1.1`.
- **`ERROR_MESSAGE()` does not cut the message:** a 245 that quotes a text of 40 thousand characters gives `LEN(ERROR_MESSAGE())` = 40072 (SQL Server returns `nvarchar(4000)`), and a `RAISERROR` above 2047 characters reaches the `CATCH` whole. Same on `v0.1.1`.

What is `PARTIAL` or `UNSUPPORTED`, command by command, is in the [Compatibility Matrix](docs/MATRIZ_COMPATIBILIDADE.md).

### `RESTORE` refused because of a damaged page

This applies only up to `0.2.1` (`0.2.2` fixes it); on `0.2.0` these steps do not work. A damaged page of a large row (more than 7,000 bytes) prevents `RESTORE` of any database with "Páginas inválidas no staging do RESTORE" ("Invalid pages in the RESTORE staging", error 824), even after the table is dropped. To clear it:

1. Copy the data folder, with the server stopped.
2. Start the server and drop the unreadable table with `DROP TABLE`, outside a transaction. The `RESTORE` error does not say which one it is: the name is in `cassql.log` ("Página ilegível depois da queda", "Unreadable page after the crash") and in the 824 error of whoever queries it. Its rows only come back from a backup.
3. Disconnect the programs and write one row to any other table.
4. Force `cassql.exe` to end, by PID. The transactions open at that moment are rolled back. A normal stop does not work: only a start after a crash clears these pages. With the installed service, in an administrator PowerShell:
   ```powershell
   $service = (Get-CimInstance Win32_Service -Filter "Name='casSQL'").ProcessId
   Get-CimInstance Win32_Process -Filter "Name='cassql.exe' AND ParentProcessId=$service" | Select-Object ProcessId, CommandLine
   taskkill /F /PID <ProcessId shown above>
   ```
   Do not use the PID shown by `services.msc` or `sc queryex`: it belongs to `cassql-service.exe` (WinSW), not to the database.
5. The installed service comes back by itself in about 5 s (10 s and 30 s, if it has already gone down earlier the same day). Outside the service, start the server. Check with `DBCC CHECKDB` and repeat the `RESTORE`.

---

## Building from source

**Prerequisites:**

- [Stable Rust](https://rustup.rs/) (Edition 2021).
- `cmake` and a C/C++ compiler (used by `aws-lc-sys`, a dependency of `rustls`). On Windows: Visual Studio Build Tools with "Desktop development with C++".

```bash
git clone https://github.com/cas1260/casSQL.git
cd casSQL
cargo build --release --locked -p cassql-server -p cassql-cli -p cassql-installer -p casstudio
```

The binaries go to `target/release/`.

### Building the installers locally

Each script builds the four binaries, assembles the installation tree and writes the packages to `dist/` (a folder ignored by Git). Use `--skip-build` / `-SkipBuild` to reuse binaries that are already built.

| System | Command | Requirements | Output |
| :--- | :--- | :--- | :--- |
| Windows | `.\install\packaging\build-windows.ps1 -Version 0.2.8` | [Inno Setup 6](https://jrsoftware.org/isdl.php) (`winget install -e JRSoftware.InnoSetup`). Without it, it generates a simple self-extractor. | `.exe`, `.zip` |
| Linux | `install/packaging/build-linux.sh --version 0.2.8 --arch amd64` | `dpkg-deb`; `rpmbuild` optional | `.deb`, `.rpm`, `.tar.gz` |
| macOS | `install/packaging/build-macos.sh --version 0.2.8 --arch universal` | Xcode Command Line Tools (`hdiutil`, `pkgbuild`, `lipo`) | `.dmg`, `.pkg` |
| `.dmg` outside macOS | `install/packaging/build-dmg.sh --payload <folder-with-darwin-binaries>` | `xorriso` | `.dmg` (unsigned) |

Details, signing and notarization on macOS: [`install/packaging/README.md`](install/packaging/README.md).

---

## Repository layout

A query goes through the engine in this order:

```text
client (SSMS, sqlcmd, driver)
   │  TCP / TLS
   ▼
cassql-net ──► cassql-tds ──► cassql-exec ──► cassql-sql-lexer / cassql-sql-parser
 connections    TDS packets     sessions and      │
 and limits     and tokens      execution         ├─► cassql-plan, cassql-funcs
                                                  ├─► cassql-catalog ──► cassql-storage (8 KB pages)
                                                  ├─► cassql-txn (locks, MVCC) and cassql-wal (durability)
                                                  └─► cassql-auth, cassql-backup, cassql-agent, cassql-admin
```

```text
casSQL/
├── crates/                     Engine libraries (21) + server
│   ├── cassql-server/          `cassql` binary (entry point, CLI, logs)
│   ├── cassql-net/             TCP/TLS server, connection limits, timeouts
│   ├── cassql-tds/             MS-TDS protocol (PreLogin, Login7, Batch, RPC, tokens)
│   ├── cassql-sql-lexer/       T-SQL tokenizer (includes GO)
│   ├── cassql-sql-parser/      DDL/DML/DQL/procedural/backup AST
│   ├── cassql-sql-bind/        Semantic resolution of names and types
│   ├── cassql-plan/            Logical/physical plan and plan cache
│   ├── cassql-exec/            Executor (Engine, sessions, relational and procedural)
│   ├── cassql-funcs/           Native functions (string, math, date, JSON, XML, PARSE, regular expressions, new 2025 functions)
│   ├── cassql-types/           SqlValue, SqlType, Decimal38, dates, json, vector, collations
│   ├── cassql-catalog/         Multi-database catalog, sys.* and INFORMATION_SCHEMA views
│   ├── cassql-storage/         8 KB pages, LRU Buffer Pool, heap, B-Tree, LOB
│   ├── cassql-wal/             Write-Ahead Log and ARIES recovery
│   ├── cassql-txn/             Transactions, locks, deadlocks, MVCC
│   ├── cassql-auth/            Logins, PBKDF2, RBAC, lockout, auditing
│   ├── cassql-crypto/          AES-256-GCM, SMK/DMK, keys, certificates
│   ├── cassql-backup/          casSQL .bak (MTF 1.0) and reader for SQL Server .bak and .mdf
│   ├── cassql-agent/           SQL Agent (jobs, schedules, alerts, operators)
│   ├── cassql-admin/           sp_configure, DBCC CHECKDB, sp_help*, sp_who
│   ├── cassql-diag/            DMVs and diagnostics
│   ├── cassql-platform/        OS integration (fsync, systemd, launchd, Windows service)
│   └── cassql-core/            Errors, configuration, IDs, isolation levels
├── tools/cassql-cli/           `cassql-cli` binary
├── tools/unicode-gen/          Generator (Python) of the regex engine's Unicode 15.1 tables; not part of the build
├── install/
│   ├── cassql-installer/       `cassql-installer` binary (GUI + CLI)
│   └── packaging/              Packaging scripts (.exe, .dmg, .pkg, .deb, .rpm)
├── casStudio/                  `casstudio` binary (Rust backend + UI in ui/)
├── docs/                       Architecture, compatibility, operation, audit
├── .github/workflows/          ci.yml (tests) and release.yml (builds and Releases)
├── Dockerfile, docker-compose.yml, .env.example
├── config.example.json         Server configuration template
├── run.ps1                     Builds and starts the server on Windows (development)
└── dist/                       Packages generated locally (ignored by Git)
```

Layered architecture: [`docs/ARQUITETURA.md`](docs/ARQUITETURA.md).

---

## Contributing

### Development cycle

```bash
cargo build --workspace
cargo test --workspace --locked                               # CI uses RUSTFLAGS="-D warnings"
cargo clippy --workspace --all-targets --locked -- -D warnings
node casStudio/ui/tests/run.mjs                               # casStudio UI tests (Node.js)
```

CI ([`.github/workflows/ci.yml`](.github/workflows/ci.yml)) runs Clippy and the tests on Windows, macOS and Linux on every push or pull request to `main`.

- **Flaky test on macOS.** `granular_lock_manager_parallel_independent_rows` (`cassql-txn`) measures wall-clock time and failed on the CI macOS runner on 2026-12-02, with Linux and Windows passing. If it is the only one failing in your PR, run it again before looking for the cause in your change.
- **`rustfmt` is not mandatory yet.** Most files diverge from the format and CI only reports it. Do not run `cargo fmt --all` together with a code change: the diff becomes noise.
- **Eight tests are ignored:** one is the real Windows logon with TLS (`windows_sspi_roundtrip_with_tls`, requires `CASSQL_TEST_WINDOWS_CERT`/`KEY`/`CA`), two are performance measurements of the regex engine (run in release with `--ignored`) and five depend on real SQL Server files, which are not in the repository. These read the folders given in `CASSQL_BAK_FIXTURES` (backups) and `CASSQL_MDF_FIXTURES` (data files):

  ```bash
  CASSQL_BAK_FIXTURES=/path/to/bak cargo test -p cassql-backup --test ms_bak_fixtures -- --ignored
  ```

- **To edit the casStudio UI without rebuilding**, serve the files straight from disk: `CASSTUDIO_UI_DIR=casStudio/ui cargo run -p casstudio`.

### Where to make changes

| I want to... | Where |
| :--- | :--- |
| Support new T-SQL syntax | `cassql-sql-lexer` (tokens), `cassql-sql-parser` (AST), `cassql-exec` (execution) |
| Add a native function (`FORMAT`, `STRING_AGG`...) | `cassql-funcs` |
| Add a `sys.*` view or DMV | `cassql-catalog` / `cassql-diag` |
| Add a system stored procedure (`sp_*`) | `cassql-admin` (or `cassql-agent` for `msdb`) |
| Fix compatibility with a driver or tool | `cassql-tds` (tokens) and `cassql-net` (session) |
| Improve storage or I/O performance | `cassql-storage`, `cassql-wal` |
| Read more from a SQL Server `.bak` or `.mdf` | `cassql-backup` (`msbak.rs`, `mdf_reader.rs`) and `cassql-exec` (`attach.rs`) |
| Improve the Studio | `casStudio/src` (backend) and `casStudio/ui` (interface); owners of each file in [`casStudio/README.md`](casStudio/README.md) |
| Change the installer or the packages | `install/cassql-installer`, `install/packaging` |

Always compare the behavior with a real SQL Server: same output, same error codes (`Msg`, `Severity`, `State`). The best starting points are the [Known issues](#known-issues) and what is `PARTIAL` in the [Compatibility Matrix](docs/MATRIZ_COMPATIBILIDADE.md).

### Submitting a change

1. Fork the repository and create a branch (`feat/my-improvement` or `fix/description`).
2. Write the test together with the change.
3. Run `cargo test` and `cargo clippy` as above.
4. Record the change at the top of [`CHANGELOG.md`](CHANGELOG.md), in the `## [Não lançado]` (Unreleased) section.
5. Open the pull request using the repository template.

Full conventions: [`CONTRIBUTING.md`](CONTRIBUTING.md). Vulnerabilities: follow [`SECURITY.md`](SECURITY.md) and do **not** open a public issue.

---

## Publishing a new version

A release comes from a tag:

1. Update the version in `Cargo.toml` (`[workspace.package] version = "X.Y.Z"`) and run `cargo build` to update `Cargo.lock`.
2. In [`CHANGELOG.md`](CHANGELOG.md), rename `## [Não lançado]` to `## [X.Y.Z] - YYYY-MM-DD` and open an empty `## [Não lançado]` above it.
3. In both READMEs, update the [Current status](#current-status) and the [Downloads](#downloads) links, with both installers for each system (the full one and the casStudio-only one), and remove the "unreleased" marks.
4. Commit and push to `main`. Wait for CI to go green.
5. Create and push the tag:

   ```bash
   git tag vX.Y.Z
   git push origin vX.Y.Z
   ```

The [`release.yml`](.github/workflows/release.yml) workflow then:

- builds the binaries for Windows x64, Linux x64, macOS Intel and macOS Apple Silicon;
- generates the `.exe`, `.dmg`/`.pkg` (universal), `.deb`, `.rpm` and `.tar.gz` installers on native runners, for the full casSQL and for casStudio only;
- consolidates `SHA256SUMS.txt` and checks all hashes;
- publishes everything in the Releases of the repository where the workflow ran, with notes generated from the commits.

The publishing step depends on **all** builds: if one target fails, nothing is published automatically. That is what happened with `v0.1.0`, when the Apple Silicon target could not get a runner.

Tags with a hyphen (`vX.Y.Z-beta.1`, `vX.Y.Z-rc.1`) are published as a **pre-release**.

If the release for the tag already exists (published or draft, created beforehand with packages validated by hand), the workflow does not replace any file. This was the case for `0.2.0`, published with packages generated and validated outside `release.yml`.

If the query for releases fails (network, authentication, API), publishing stops with an error, without creating a release.

To sign the macOS packages, register the secret `CASSQL_CODESIGN_ID` (for example `Developer ID Application: YOUR COMPANY (TEAMID)`) in **Settings → Secrets and variables → Actions**. Without it, the macOS packages come out unsigned.

---

## Documentation

These documents are in Portuguese.

| Document | Contents |
| :--- | :--- |
| [`docs/ARQUITETURA.md`](docs/ARQUITETURA.md) | Layers, MS-TDS flow, storage, ARIES WAL and crate catalog |
| [`docs/MATRIZ_COMPATIBILIDADE.md`](docs/MATRIZ_COMPATIBILIDADE.md) | T-SQL, driver and platform compatibility, and the scoreboard of the 462 commands |
| [`docs/OPERACAO_E_RESTORE.md`](docs/OPERACAO_E_RESTORE.md) | Operation, Docker, CLI, services, backup/restore and troubleshooting |
| [`docs/RELATORIO_AUDITORIA.md`](docs/RELATORIO_AUDITORIA.md) | Technical report of the 2026-11 audit |
| [`docs/SERVICE_BROKER.md`](docs/SERVICE_BROKER.md) | Service Broker (since `0.2.4`) |
| [`docs/CLR.md`](docs/CLR.md) | CLR routines in C# (since `0.2.4`) |
| [`docs/LEDGER.md`](docs/LEDGER.md) | Ledger (since `0.2.4`) |
| [`install/README.md`](install/README.md) | `cassql-installer` (GUI and CLI) and files generated per OS |
| [`install/packaging/README.md`](install/packaging/README.md) | Building the installers, signing and notarization |
| [`casStudio/README.md`](casStudio/README.md) | cas Management Studio: layout, HTTP API and UI contract |
| [`SECURITY.md`](SECURITY.md) | Security policy and hardening |
| [`CONTRIBUTING.md`](CONTRIBUTING.md) | How to build, test and contribute |
| [`CODE_OF_CONDUCT.md`](CODE_OF_CONDUCT.md) | Code of conduct (Contributor Covenant v2.1) |
| [`CHANGELOG.md`](CHANGELOG.md) | Version history |

---

## License

Distributed under the **MIT License**. See [`LICENSE`](LICENSE).

`Copyright (c) 2026 casSQL Team`

---

## Author

**Cleber Almeida Soares** · [cas1260@gmail.com](mailto:cas1260@gmail.com)
