//! Whether data files can be read without their transaction log (`FOR ATTACH`), told by their own pages.
//!
//! `dbi_status` of the boot page (DBINFO +32) holds the `status` bits of `sys.sysdatabases`, where
//! Microsoft documents 0x40000000 as "cleanly shutdown". SQL Server sets it after the last checkpoint of
//! a database it closes with no open transaction (detach, SHUTDOWN, OFFLINE, AUTO_CLOSE, READ_ONLY) and
//! clears it on disk when it opens the database for writing. Without it, SQL Server refuses to attach
//! the data files alone (errors 1813 and 5113). Measured on 2019 and 2025; the 2016 and 2022 boot pages
//! have the same layout.

use crate::sql_page::{PageLsn, SqlPage, SQL_PAGE_SIZE};
use cassql_core::{CasError, CasResult};

const CLEAN_SHUTDOWN: u32 = 0x4000_0000;
/// `m_flagBits` of a page encrypted by TDE. Its header, the file header page and the boot page stay in clear.
const PAGE_ENCRYPTED: u16 = 0x800;
/// First internal version (SQL Server 2016) whose boot page layout was checked.
const FIRST_KNOWN_VERSION: u16 = 852;
const PAGE_IAM: u8 = 10;
/// Per-page bytes of a PFS page: where they start, how many, and the bit of an allocated page.
const PFS_BYTES: std::ops::Range<usize> = 100..100 + 8088;
const PFS_ALLOCATED: u8 = 0x40;

fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?))
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

fn mismatch(why: String) -> CasError {
    CasError::Sql {
        number: 5173,
        message: format!("{why} Os arquivos de dados são de bancos ou de momentos diferentes. Copie de novo todos os arquivos (.mdf e .ndf) juntos, depois de desanexar o banco no SQL Server, ou use um backup."),
    }
}

/// Refuses the boot page of a database that was not shut down cleanly. Returns `dbi_checkptLSN`, which no
/// page of a clean database passes, or a warning when the version is too old to tell either.
pub(crate) fn check_boot(boot: &SqlPage) -> CasResult<(Option<PageLsn>, Option<String>)> {
    let dbi = boot.slot_offsets.first().and_then(|&o| boot.raw.get(o as usize + 4..)).unwrap_or_default();
    let (Some(version), Some(status), Some(lsn)) = (u16_at(dbi, 0), u32_at(dbi, 32), dbi.get(344..354)) else {
        return Err(CasError::Invalid("not a SQL Server data file (boot page truncated)".into()));
    };
    let checkpoint = (version >= FIRST_KNOWN_VERSION).then(|| PageLsn::decode(lsn));
    if status & CLEAN_SHUTDOWN != 0 {
        return Ok((checkpoint, None));
    }
    if version < FIRST_KNOWN_VERSION {
        return Ok((checkpoint, Some(format!(
            "Não foi possível confirmar que o banco foi desligado normalmente (versão interna {version}, anterior ao SQL Server 2016). Se não foi, os dados importados podem estar errados: confira-os ou importe de um backup"
        ))));
    }
    Err(CasError::Sql {
        number: 1813,
        message: "O banco não foi desligado normalmente: o arquivo de dados foi copiado com o banco aberto, depois de uma queda do servidor ou com transação aberta. Podem faltar alterações que só estão no log (.ldf), que o casSQL não aplica, e pode haver alterações não confirmadas. Nada foi importado. Anexe o .mdf e o .ldf no SQL Server de origem, espere o banco ficar ONLINE e desanexe-o (sp_detach_db) antes de copiar os arquivos, ou faça um backup (BACKUP DATABASE) e restaure-o no casSQL.".into(),
    })
}

/// Refuses data files whose BindingID (first variable column of the file header record) differs from the
/// primary's, as SQL Server does. `headers`: file id and page 0 of each file, primary first.
pub(crate) fn check_binding(headers: &[(u16, SqlPage)]) -> CasResult<()> {
    let binding = |p: &SqlPage| p.decode_records().first().and_then(|r| r.var_columns.first()).map(|c| c.bytes.clone()).filter(|b| b.len() == 16);
    let Some(primary) = headers.first().and_then(|(_, p)| binding(p)) else { return Ok(()) };
    match headers.iter().find(|(_, p)| binding(p).is_some_and(|b| b != primary)) {
        Some((id, _)) => Err(mismatch(format!("O arquivo de dados {id} não pertence ao banco do arquivo primário."))),
        None => Ok(()),
    }
}

/// Refuses a page encrypted by TDE: only its header is in clear.
pub(crate) fn check_encryption(flag_bits: u16) -> CasResult<()> {
    if flag_bits & PAGE_ENCRYPTED == 0 {
        return Ok(());
    }
    Err(CasError::Sql {
        number: 33111,
        message: "O banco está criptografado com Transparent Data Encryption (TDE), e o casSQL não lê as páginas sem o certificado. No SQL Server de origem, execute ALTER DATABASE ... SET ENCRYPTION OFF, espere encryption_state chegar a 1 em sys.dm_database_encryption_keys, desanexe o banco e copie os arquivos de novo.".into(),
    })
}

/// Checks one allocated page. `checkpoint` (from [`check_boot`]): a page changed after it comes from a
/// later moment than the primary file. `None` when the files do not come from `FOR ATTACH`.
pub(crate) fn check_page(page: &[u8], checkpoint: Option<PageLsn>, file_id: u16, page_id: u64) -> CasResult<()> {
    // an allocated page that was never written holds whatever was on the disk
    if page.len() < SQL_PAGE_SIZE || page[0] != 1 || u32_at(page, 32).map(u64::from) != Some(page_id) || u16_at(page, 36) != Some(file_id) {
        return Ok(());
    }
    check_encryption(u16_at(page, 4).unwrap_or_default())?;
    if checkpoint.is_some_and(|c| PageLsn::decode(&page[40..50]) > c) {
        return Err(mismatch(format!("A página {file_id}:{page_id} foi alterada depois do desligamento registrado no arquivo primário.")));
    }
    Ok(())
}

/// Refuses a file cut short: its last PFS page (`pfs`) marks as allocated a page past the end of the file.
/// `covered`: pages of the file that this PFS page tracks.
/// ponytail: a cut exactly at the end of a PFS interval (8088 pages) is not seen; compare the size in page 0 if it bites.
pub(crate) fn check_length(pfs: &[u8], covered: usize, file_id: u16) -> CasResult<()> {
    let past_the_end = pfs.get(PFS_BYTES).and_then(|b| b.get(covered..)).unwrap_or_default();
    if past_the_end.iter().all(|b| b & PFS_ALLOCATED == 0) {
        return Ok(());
    }
    Err(CasError::Sql {
        number: 5172,
        message: format!("O arquivo de dados {file_id} está incompleto: há páginas em uso depois do fim do arquivo. Nada foi importado. Copie o arquivo de novo e confira se o tamanho é igual ao do original."),
    })
}

/// First IAM page (file, page) of a `sysallocunits` row, with the `(obj_id, index_id)` its header must have.
pub(crate) fn first_iam(unit: &[u8]) -> Option<((u16, u64), (u32, u16))> {
    let (page, file) = (u32_at(unit, 35)?, u16_at(unit, 39)?);
    (page != 0).then_some(((file, page as u64), (u32_at(unit, 2)?, u16_at(unit, 6)?)))
}

/// Refuses a file older than the primary: the catalog names an IAM page the file does not have yet.
pub(crate) fn check_iam(page: Option<&SqlPage>, (file_id, page_id): (u16, u64), owner: (u32, u16)) -> CasResult<()> {
    if page.is_some_and(|p| p.raw[1] == PAGE_IAM && (p.header.obj_id, p.header.index_id) == owner) {
        return Ok(());
    }
    Err(mismatch(format!("A página {file_id}:{page_id}, registrada no arquivo primário, não existe no arquivo de dados {file_id}.")))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A page from its non-zero bytes: (offset, hex).
    fn page(parts: &[(usize, &str)]) -> SqlPage {
        let mut raw = [0u8; SQL_PAGE_SIZE];
        for (at, hex) in parts {
            for i in 0..hex.len() / 2 {
                raw[at + i] = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap();
            }
        }
        SqlPage::decode(&raw).unwrap()
    }

    fn number(e: CasResult<impl std::fmt::Debug>) -> i32 {
        match e.unwrap_err() {
            CasError::Sql { number, .. } => number,
            other => panic!("{other}"),
        }
    }

    /// Boot pages written by SQL Server 2019: the same database detached and with its process killed.
    fn boot(version: &str, status: &str, lsn: &str, checkpoint: &str) -> SqlPage {
        page(&[(0, "010d00000002"), (22, "0100"), (32, "0900000001"), (40, lsn), (96, "0000e806"), (100, version), (132, status), (444, checkpoint), (8190, "60")])
    }
    const DETACHED: [&str; 3] = ["00000140755c907b", "250000009804000001", "25000000980400001300"];
    const KILLED: [&str; 3] = ["00000100755c907b", "25000000f80000000f", "25000000c8030000ac00"];

    #[test]
    fn only_a_cleanly_shut_down_boot_page_is_accepted() {
        let (lsn, warning) = check_boot(&boot("88038803", DETACHED[0], DETACHED[1], DETACHED[2])).unwrap();
        assert_eq!((lsn, warning), (Some(PageLsn { vlf_seq: 0x25, block_offset: 0x498, slot: 0x13 }), None));
        assert_eq!(number(check_boot(&boot("88038803", KILLED[0], KILLED[1], KILLED[2]))), 1813);
        // SQL Server 2014 (782): not proven, so it warns instead of refusing
        let (lsn, warning) = check_boot(&boot("0e030e03", KILLED[0], KILLED[1], KILLED[2])).unwrap();
        assert!(lsn.is_none() && warning.is_some());
    }

    /// File header pages of SQL Server 2019. The third one is the same file of another database.
    #[test]
    fn a_file_of_another_database_is_refused() {
        let ends = "3700910091009300950099009d00a100a500af00b900c300c300c700cb00cf00d300dd00f90003010d01170127013101410145014f014f01510161016101610161016101610161017101710171017b018501a101ab01bb01d701df013704370437043904430447044b044f0457046104";
        let header = |binding: &str| page(&[(0, "010f00000802"), (22, "0100"), (96, "300008000000000038"), (113, ends), (113 + ends.len() / 2, binding), (8190, "60")]);
        let (ours, other) = (header("93eedcf852de214e85dc1673274678e9"), header("7e0bb5b74a1690479c6070d71056314d"));
        assert!(check_binding(&[(1, ours.clone()), (4, ours.clone())]).is_ok());
        assert_eq!(number(check_binding(&[(1, ours), (4, other)])), 5173);
    }

    #[test]
    fn a_page_newer_than_the_primary_file_or_encrypted_is_refused() {
        let checkpoint = PageLsn { vlf_seq: 0x25, block_offset: 0x430, slot: 0xdc };
        // page 4:8 of the 2019 case with an old .mdf: LSN 37:1312:23
        let newer = page(&[(0, "0101000000020001"), (32, "080000000400"), (40, "25000000200500001700")]);
        assert_eq!(number(check_page(&newer.raw, Some(checkpoint), 4, 8)), 5173);
        assert!(check_page(&newer.raw, None, 4, 8).is_ok());
        assert!(check_page(&newer.raw, Some(checkpoint), 4, 9).is_ok(), "leftover of another page");
        // PFS page of a SQL Server 2016 database with TDE
        let tde = page(&[(0, "010b0100000a"), (24, "63"), (32, "010000000100"), (40, "23000000a80400000200")]);
        assert_eq!(number(check_page(&tde.raw, None, 1, 1)), 33111);
    }

    #[test]
    fn a_file_shorter_than_its_allocated_pages_is_refused() {
        // PFS page: pages 0 and 1 allocated (0x44), page 2 free, page 3 allocated
        let pfs = page(&[(0, "010b"), (100, "44440040")]);
        assert!(check_length(&pfs.raw, 4, 1).is_ok());
        assert_eq!(number(check_length(&pfs.raw, 3, 1)), 5172);
        assert!(check_length(&pfs.raw, 8088, 1).is_ok());
    }

    #[test]
    fn an_allocation_unit_without_its_iam_page_is_refused() {
        // sysallocunits row of the 2019 case with an old .ndf: unit 0x0100000000b50000, IAM 4:17
        let mut unit = vec![0u8; 41];
        unit[..8].copy_from_slice(&0x0100_0000_00b5_0000u64.to_le_bytes());
        unit[35..41].copy_from_slice(&[17, 0, 0, 0, 4, 0]);
        let (at, owner) = first_iam(&unit).unwrap();
        assert_eq!((at, owner), ((4, 17), (0xb5, 256)));
        let iam = page(&[(0, "010a000000020001"), (24, "b5"), (32, "110000000400")]);
        assert!(check_iam(Some(&iam), at, owner).is_ok());
        assert_eq!(number(check_iam(None, at, owner)), 5173);
        assert_eq!(number(check_iam(Some(&iam), at, (0xb6, 256))), 5173);
        unit[35..41].fill(0);
        assert!(first_iam(&unit).is_none(), "empty unit");
    }
}
