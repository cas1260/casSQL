use crate::buffer_pool::BufferPool;
use crate::page::{Page, PAGE_FLAG_LOB, PAGE_HEADER_SIZE, PAGE_SIZE};
use cassql_core::{CasError, CasResult};
use crc32fast::Hasher;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

pub const MAX_INLINE_RECORD_SIZE: usize = 7000;
pub const LOB_MAGIC: [u8; 4] = *b"CLOB";
pub const LOB_PTR_MAGIC: [u8; 4] = *b"LOBP";
pub const LOB_HEADER_SIZE: usize = 24;
pub const LOB_CHUNK_CAPACITY: usize = PAGE_SIZE - PAGE_HEADER_SIZE - LOB_HEADER_SIZE;
pub const NO_NEXT_PAGE: u64 = u64::MAX;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LobPointer {
    pub head_page_id: u64,
    pub total_len: u32,
    pub checksum: u32,
}

impl LobPointer {
    pub const ENCODED_SIZE: usize = 20;

    pub fn to_bytes(&self) -> [u8; Self::ENCODED_SIZE] {
        let mut out = [0u8; Self::ENCODED_SIZE];
        out[0..4].copy_from_slice(&LOB_PTR_MAGIC);
        out[4..12].copy_from_slice(&self.head_page_id.to_le_bytes());
        out[12..16].copy_from_slice(&self.total_len.to_le_bytes());
        out[16..20].copy_from_slice(&self.checksum.to_le_bytes());
        out
    }

    pub fn from_bytes(bytes: &[u8]) -> CasResult<Self> {
        if bytes.len() != Self::ENCODED_SIZE || bytes[0..4] != LOB_PTR_MAGIC {
            return Err(CasError::Storage("invalid LOB pointer encoding".into()));
        }
        Ok(Self {
            head_page_id: u64::from_le_bytes(bytes[4..12].try_into().unwrap()),
            total_len: u32::from_le_bytes(bytes[12..16].try_into().unwrap()),
            checksum: u32::from_le_bytes(bytes[16..20].try_into().unwrap()),
        })
    }
}

pub struct LobManager;

impl LobManager {
    fn compute_chunk_crc(next_page_id: u64, chunk_len: u32, total_len: u32, payload: &[u8]) -> u32 {
        let mut h = Hasher::new();
        h.update(&LOB_MAGIC);
        h.update(&next_page_id.to_le_bytes());
        h.update(&chunk_len.to_le_bytes());
        h.update(&total_len.to_le_bytes());
        h.update(payload);
        h.finalize()
    }

    pub fn write_lob(bp: &mut BufferPool, data: &[u8]) -> CasResult<LobPointer> {
        Self::write_lob_reusing(bp, data, &mut std::collections::BTreeSet::new())
    }

    pub(crate) fn write_lob_reusing(bp: &mut BufferPool, data: &[u8], free: &mut std::collections::BTreeSet<u64>) -> CasResult<LobPointer> {
        if data.len() > u32::MAX as usize {
            return Err(CasError::Invalid("LOB payload exceeds 4GiB limit".into()));
        }
        let total_len = data.len() as u32;
        let payload_crc = crc32fast::hash(data);

        let chunks: Vec<&[u8]> = if data.is_empty() {
            vec![&[]]
        } else {
            data.chunks(LOB_CHUNK_CAPACITY).collect()
        };

        let mut page_ids = Vec::with_capacity(chunks.len());
        for _ in 0..chunks.len() {
            page_ids.push(bp.allocate_page_reusing(free)?);
        }

        for (i, chunk) in chunks.iter().enumerate() {
            let pid = page_ids[i];
            let next_pid = if i + 1 < page_ids.len() {
                page_ids[i + 1]
            } else {
                NO_NEXT_PAGE
            };
            let chunk_len = chunk.len() as u32;
            let chunk_crc = Self::compute_chunk_crc(next_pid, chunk_len, total_len, chunk);

            let mut page = Page::new(pid);
            page.header.flags = PAGE_FLAG_LOB;
            page.header.num_slots = 0;
            page.header.free_offset = PAGE_SIZE as u16;

            let lob_start = PAGE_HEADER_SIZE;
            page.data[lob_start..lob_start + 4].copy_from_slice(&LOB_MAGIC);
            page.data[lob_start + 4..lob_start + 12].copy_from_slice(&next_pid.to_le_bytes());
            page.data[lob_start + 12..lob_start + 16].copy_from_slice(&chunk_len.to_le_bytes());
            page.data[lob_start + 16..lob_start + 20].copy_from_slice(&total_len.to_le_bytes());
            page.data[lob_start + 20..lob_start + 24].copy_from_slice(&chunk_crc.to_le_bytes());

            let payload_start = lob_start + LOB_HEADER_SIZE;
            page.data[payload_start..payload_start + chunk.len()].copy_from_slice(chunk);
            page.update_header();
            bp.put(page, true)?;
        }

        Ok(LobPointer {
            head_page_id: page_ids[0],
            total_len,
            checksum: payload_crc,
        })
    }

    pub fn verify_lob_page(page: &Page) -> Result<(u64, u32, u32), String> {
        if page.data.len() != PAGE_SIZE {
            return Err(format!("invalid LOB page size {}", page.data.len()));
        }
        if !page.verify_checksum() {
            return Err(format!("LOB page {} header CRC32 mismatch", page.header.page_id));
        }
        if page.header.flags & PAGE_FLAG_LOB == 0 {
            return Err(format!("page {} is not flagged as LOB", page.header.page_id));
        }
        let s = PAGE_HEADER_SIZE;
        if page.data[s..s + 4] != LOB_MAGIC {
            return Err(format!("LOB page {} invalid magic header", page.header.page_id));
        }
        let next_pid = u64::from_le_bytes(page.data[s + 4..s + 12].try_into().unwrap());
        let chunk_len = u32::from_le_bytes(page.data[s + 12..s + 16].try_into().unwrap());
        let total_len = u32::from_le_bytes(page.data[s + 16..s + 20].try_into().unwrap());
        let stored_crc = u32::from_le_bytes(page.data[s + 20..s + 24].try_into().unwrap());
        if chunk_len as usize > LOB_CHUNK_CAPACITY {
            return Err(format!(
                "LOB page {} chunk_len {} exceeds capacity {}",
                page.header.page_id, chunk_len, LOB_CHUNK_CAPACITY
            ));
        }
        let p_start = s + LOB_HEADER_SIZE;
        let payload = &page.data[p_start..p_start + chunk_len as usize];
        let computed = Self::compute_chunk_crc(next_pid, chunk_len, total_len, payload);
        if computed != stored_crc {
            return Err(format!("LOB page {} chunk CRC32 mismatch", page.header.page_id));
        }
        Ok((next_pid, chunk_len, total_len))
    }

    pub fn read_lob(bp: &mut BufferPool, ptr: LobPointer) -> CasResult<Vec<u8>> {
        let mut out = Vec::with_capacity(ptr.total_len as usize);
        let mut current = ptr.head_page_id;
        let mut visited = HashSet::new();

        while current != NO_NEXT_PAGE {
            if !visited.insert(current) {
                return Err(CasError::Storage(format!(
                    "cycle detected in LOB page chain at page {}",
                    current
                )));
            }
            let page = bp.get(current)?;
            let (next_pid, chunk_len, _) =
                Self::verify_lob_page(&page).map_err(CasError::Storage)?;
            let p_start = PAGE_HEADER_SIZE + LOB_HEADER_SIZE;
            out.extend_from_slice(&page.data[p_start..p_start + chunk_len as usize]);
            current = next_pid;
        }

        if out.len() != ptr.total_len as usize {
            return Err(CasError::Storage(format!(
                "LOB length mismatch: expected {}, read {}",
                ptr.total_len,
                out.len()
            )));
        }
        let actual_crc = crc32fast::hash(&out);
        if actual_crc != ptr.checksum {
            return Err(CasError::Storage(format!(
                "LOB payload checksum mismatch: expected {:#x}, got {:#x}",
                ptr.checksum, actual_crc
            )));
        }
        Ok(out)
    }

    pub fn delete_lob(bp: &mut BufferPool, ptr: LobPointer) -> CasResult<Vec<u64>> {
        let mut freed = Vec::new();
        let mut current = ptr.head_page_id;
        let mut visited = HashSet::new();

        while current != NO_NEXT_PAGE {
            if !visited.insert(current) {
                break;
            }
            let page = match bp.get(current) {
                // Página perdida na queda: não há o que liberar nela, nem como achar as seguintes.
                Err(CasError::Storage(_)) => break,
                page => page?,
            };
            // Depois de uma queda o ponteiro pode citar uma página que já é de outra tabela.
            let Ok((next_pid, _, _)) = Self::verify_lob_page(&page) else { break };
            let clean = Page::new(current);
            bp.put(clean, true)?;
            freed.push(current);
            current = next_pid;
        }
        Ok(freed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::OpenOptions;
    use std::io::{Seek, SeekFrom, Write};
    use std::path::PathBuf;

    fn temp_db(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "cassql_lob_{}_{}.db",
            name,
            uuid::Uuid::new_v4()
        ))
    }

    #[test]
    fn test_lob_over_32kb_roundtrip_and_restart() {
        let path = temp_db("roundtrip");
        let payload: Vec<u8> = (0..40_000usize).map(|i| ((i * 31 + 7) % 251) as u8).collect();

        let ptr = {
            let mut bp = BufferPool::open(path.clone(), 16).unwrap();
            let ptr = LobManager::write_lob(&mut bp, &payload).unwrap();
            bp.flush().unwrap();
            assert_eq!(ptr.total_len as usize, payload.len());
            assert!(bp.num_pages() >= 5);
            ptr
        };

        // Reopen from disk and verify round-trip
        let mut bp = BufferPool::open(path.clone(), 16).unwrap();
        let read_back = LobManager::read_lob(&mut bp, ptr).unwrap();
        assert_eq!(read_back, payload);

        // Verify pointer serialization
        let encoded = ptr.to_bytes();
        let decoded = LobPointer::from_bytes(&encoded).unwrap();
        assert_eq!(decoded, ptr);

        // Delete LOB and verify freed pages
        let freed = LobManager::delete_lob(&mut bp, ptr).unwrap();
        assert_eq!(freed.len(), 5);
        bp.flush().unwrap();
        for pid in freed {
            let page = bp.get(pid).unwrap();
            assert!(page.verify_checksum());
            assert_eq!(page.header.flags & PAGE_FLAG_LOB, 0);
        }

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_lob_corrupt_middle_page_detected() {
        let path = temp_db("corrupt");
        let payload = vec![0x5Au8; 35_000];
        let ptr = {
            let mut bp = BufferPool::open(path.clone(), 16).unwrap();
            let ptr = LobManager::write_lob(&mut bp, &payload).unwrap();
            bp.flush().unwrap();
            ptr
        };

        // Corrupt page 2 (middle of chain)
        {
            let mut f = OpenOptions::new().read(true).write(true).open(&path).unwrap();
            f.seek(SeekFrom::Start(2 * PAGE_SIZE as u64 + 200)).unwrap();
            f.write_all(&[0xFF]).unwrap();
            f.sync_all().unwrap();
        }

        let mut bp = BufferPool::open(path.clone(), 16).unwrap();
        let err = LobManager::read_lob(&mut bp, ptr).unwrap_err();
        assert!(matches!(err, CasError::Storage(_)));

        let _ = std::fs::remove_file(&path);
    }
}
