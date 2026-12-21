use crc32fast::Hasher;
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};

pub const PAGE_SIZE: usize = 8192;
pub const PAGE_HEADER_SIZE: usize = 24;
pub const SLOT_SIZE: usize = 6;

pub const PAGE_FLAG_DATA: u16 = 0;
pub const PAGE_FLAG_LOB: u16 = 1;

pub const SLOT_FLAG_DELETED: u16 = 1;
pub const SLOT_FLAG_LOB_PTR: u16 = 2;
const SLOT_FLAG_DELETE_RESERVED: u16 = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct RowId {
    pub page_id: u64,
    pub slot_id: u16,
}

impl RowId {
    pub const fn new(page_id: u64, slot_id: u16) -> Self {
        Self { page_id, slot_id }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Slot {
    pub offset: u16,
    pub len: u16,
    pub flags: u16,
}

impl Slot {
    pub const fn is_deleted(&self) -> bool {
        self.flags & SLOT_FLAG_DELETED != 0
    }

    pub const fn is_lob(&self) -> bool {
        self.flags & SLOT_FLAG_LOB_PTR != 0
    }

    fn is_delete_reserved(&self) -> bool {
        self.flags & SLOT_FLAG_DELETE_RESERVED != 0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageHeader {
    pub page_id: u64,
    pub num_slots: u16,
    pub free_offset: u16,
    pub flags: u16,
    pub checksum: u32,
}

impl PageHeader {
    pub fn new(page_id: u64) -> Self {
        Self {
            page_id,
            num_slots: 0,
            free_offset: PAGE_SIZE as u16,
            flags: PAGE_FLAG_DATA,
            checksum: 0,
        }
    }

    pub fn to_bytes(&self) -> [u8; PAGE_HEADER_SIZE] {
        let mut b = [0u8; PAGE_HEADER_SIZE];
        b[0..8].copy_from_slice(&self.page_id.to_le_bytes());
        b[8..10].copy_from_slice(&self.num_slots.to_le_bytes());
        b[10..12].copy_from_slice(&self.free_offset.to_le_bytes());
        b[12..14].copy_from_slice(&self.flags.to_le_bytes());
        b[14..18].copy_from_slice(&self.checksum.to_le_bytes());
        b
    }

    pub fn from_bytes(b: &[u8]) -> Self {
        if b.len() < PAGE_HEADER_SIZE {
            return Self {
                page_id: 0,
                num_slots: 0,
                free_offset: 0,
                flags: 0,
                checksum: 0,
            };
        }
        Self {
            page_id: u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]),
            num_slots: u16::from_le_bytes([b[8], b[9]]),
            free_offset: u16::from_le_bytes([b[10], b[11]]),
            flags: u16::from_le_bytes([b[12], b[13]]),
            checksum: u32::from_le_bytes([b[14], b[15], b[16], b[17]]),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Page {
    pub header: PageHeader,
    pub data: Vec<u8>,
}

impl Page {
    pub fn new(page_id: u64) -> Self {
        let data = vec![0u8; PAGE_SIZE];
        let header = PageHeader::new(page_id);
        let mut page = Self { header, data };
        page.update_header();
        page
    }

    pub fn from_bytes(bytes: &[u8], page_id: u64) -> Self {
        let mut data = vec![0u8; PAGE_SIZE];
        let copy_len = bytes.len().min(PAGE_SIZE);
        data[..copy_len].copy_from_slice(&bytes[..copy_len]);
        let mut header = PageHeader::from_bytes(&data);
        header.page_id = page_id;
        Self { header, data }
    }

    pub fn checksum(&self) -> u32 {
        let mut h = Hasher::new();
        let hdr = self.header.to_bytes();
        h.update(&hdr[0..14]);
        h.update(&hdr[18..PAGE_HEADER_SIZE]);
        if self.data.len() > PAGE_HEADER_SIZE {
            h.update(&self.data[PAGE_HEADER_SIZE..]);
        }
        h.finalize()
    }

    pub fn verify_checksum(&self) -> bool {
        if self.data.len() != PAGE_SIZE {
            return false;
        }
        self.header.checksum == self.checksum()
    }

    pub fn update_header(&mut self) {
        if self.data.len() < PAGE_SIZE {
            self.data.resize(PAGE_SIZE, 0);
        }
        self.header.checksum = self.checksum();
        self.data[0..PAGE_HEADER_SIZE].copy_from_slice(&self.header.to_bytes());
    }

    pub fn free_space(&self) -> usize {
        let slot_end = PAGE_HEADER_SIZE.saturating_add((self.header.num_slots as usize).saturating_mul(SLOT_SIZE));
        let free_off = (self.header.free_offset as usize).min(PAGE_SIZE);
        free_off.saturating_sub(slot_end)
    }

    pub fn slots(&self) -> Vec<Slot> {
        let max_slots = (self.data.len().saturating_sub(PAGE_HEADER_SIZE)) / SLOT_SIZE;
        let count = (self.header.num_slots as usize).min(max_slots);
        let mut v = Vec::with_capacity(count);
        let mut off = PAGE_HEADER_SIZE;
        for _ in 0..count {
            if off + SLOT_SIZE > self.data.len() {
                break;
            }
            let s = Slot {
                offset: u16::from_le_bytes([self.data[off], self.data[off + 1]]),
                len: u16::from_le_bytes([self.data[off + 2], self.data[off + 3]]),
                flags: u16::from_le_bytes([self.data[off + 4], self.data[off + 5]]),
            };
            v.push(s);
            off += SLOT_SIZE;
        }
        v
    }

    fn read_slot(&self, slot: u16) -> Option<Slot> {
        if slot >= self.header.num_slots {
            return None;
        }
        let off = PAGE_HEADER_SIZE.checked_add((slot as usize).checked_mul(SLOT_SIZE)?)?;
        let end = off.checked_add(SLOT_SIZE)?;
        if end > self.data.len() {
            return None;
        }
        Some(Slot {
            offset: u16::from_le_bytes([self.data[off], self.data[off + 1]]),
            len: u16::from_le_bytes([self.data[off + 2], self.data[off + 3]]),
            flags: u16::from_le_bytes([self.data[off + 4], self.data[off + 5]]),
        })
    }

    fn write_slot(&mut self, slot: u16, s: Slot) -> bool {
        let Some(off) = PAGE_HEADER_SIZE.checked_add((slot as usize).saturating_mul(SLOT_SIZE)) else {
            return false;
        };
        let Some(end) = off.checked_add(SLOT_SIZE) else {
            return false;
        };
        if end > self.data.len() {
            return false;
        }
        self.data[off..off + 2].copy_from_slice(&s.offset.to_le_bytes());
        self.data[off + 2..off + 4].copy_from_slice(&s.len.to_le_bytes());
        self.data[off + 4..off + 6].copy_from_slice(&s.flags.to_le_bytes());
        true
    }

    pub fn insert_record(&mut self, rec: &[u8]) -> Option<u16> {
        self.insert_record_with_flags(rec, 0)
    }

    pub fn insert_record_with_flags(&mut self, rec: &[u8], flags: u16) -> Option<u16> {
        if rec.len() > u16::MAX as usize || self.data.len() != PAGE_SIZE {
            return None;
        }
        if self.header.num_slots == u16::MAX {
            return None;
        }
        let slot_idx = self.header.num_slots as usize;
        let slot_off = PAGE_HEADER_SIZE.checked_add(slot_idx.checked_mul(SLOT_SIZE)?)?;
        let slot_end = slot_off.checked_add(SLOT_SIZE)?;
        let free_off = self.header.free_offset as usize;
        if free_off > PAGE_SIZE {
            return None;
        }
        let new_free = free_off.checked_sub(rec.len())?;
        if slot_end > new_free {
            return None;
        }
        self.data[new_free..new_free + rec.len()].copy_from_slice(rec);
        let slot_val = Slot {
            offset: new_free as u16,
            len: rec.len() as u16,
            flags: flags & !(SLOT_FLAG_DELETED | SLOT_FLAG_DELETE_RESERVED),
        };
        if !self.write_slot(slot_idx as u16, slot_val) {
            return None;
        }
        self.header.num_slots += 1;
        self.header.free_offset = new_free as u16;
        self.update_header();
        Some(slot_idx as u16)
    }

    pub fn read_record(&self, slot: u16) -> Option<Vec<u8>> {
        self.read_record_with_flags(slot).map(|(data, _)| data)
    }

    pub fn read_record_with_flags(&self, slot: u16) -> Option<(Vec<u8>, u16)> {
        let s = self.read_slot(slot)?;
        if s.is_deleted() {
            return None;
        }
        self.read_slot_payload(s)
    }

    pub(crate) fn read_reserved_delete(&self, slot: u16) -> Option<(Vec<u8>, u16)> {
        let s = self.read_slot(slot)?;
        if !s.is_deleted() || !s.is_delete_reserved() {
            return None;
        }
        self.read_slot_payload(s)
    }

    fn read_retained_record(&self, slot: u16) -> Option<(Vec<u8>, u16)> {
        let s = self.read_slot(slot)?;
        if s.is_deleted() && !s.is_delete_reserved() {
            return None;
        }
        self.read_slot_payload(s)
    }

    fn read_slot_payload(&self, s: Slot) -> Option<(Vec<u8>, u16)> {
        let off = s.offset as usize;
        let len = s.len as usize;
        if off < PAGE_HEADER_SIZE {
            return None;
        }
        let end = off.checked_add(len)?;
        if end > self.data.len() {
            return None;
        }
        Some((self.data[off..end].to_vec(), s.flags))
    }

    pub fn update_record(&mut self, slot: u16, new_data: &[u8]) -> bool {
        let Some(s) = self.read_slot(slot) else {
            return false;
        };
        if s.is_deleted() {
            return false;
        }
        self.update_record_with_flags(slot, new_data, s.flags & !SLOT_FLAG_DELETED)
    }

    pub fn update_record_with_flags(&mut self, slot: u16, new_data: &[u8], flags: u16) -> bool {
        if new_data.len() > u16::MAX as usize || self.data.len() != PAGE_SIZE {
            return false;
        }
        let Some(s) = self.read_slot(slot) else {
            return false;
        };
        if s.is_deleted() {
            return false;
        }
        let old_off = s.offset as usize;
        let old_len = s.len as usize;
        let clean_flags = flags & !(SLOT_FLAG_DELETED | SLOT_FLAG_DELETE_RESERVED);

        // Fast path: fits in-place
        if new_data.len() <= old_len
            && old_off >= PAGE_HEADER_SIZE
            && old_off.checked_add(new_data.len()).is_some_and(|e| e <= PAGE_SIZE)
        {
            self.data[old_off..old_off + new_data.len()].copy_from_slice(new_data);
            self.write_slot(
                slot,
                Slot {
                    offset: old_off as u16,
                    len: new_data.len() as u16,
                    flags: clean_flags,
                },
            );
            self.update_header();
            return true;
        }

        // Second path: allocate in existing contiguous free space
        let slot_end = PAGE_HEADER_SIZE.saturating_add((self.header.num_slots as usize).saturating_mul(SLOT_SIZE));
        let free_off = self.header.free_offset as usize;
        if free_off <= PAGE_SIZE {
            if let Some(new_free) = free_off.checked_sub(new_data.len()) {
                if new_free >= slot_end {
                    self.data[new_free..new_free + new_data.len()].copy_from_slice(new_data);
                    self.write_slot(
                        slot,
                        Slot {
                            offset: new_free as u16,
                            len: new_data.len() as u16,
                            flags: clean_flags,
                        },
                    );
                    self.header.free_offset = new_free as u16;
                    self.update_header();
                    return true;
                }
            }
        }

        // Third path: compact excluding old copy of this slot and check if new_data fits
        let mut live: Vec<(u16, Vec<u8>, u16)> = Vec::new();
        let mut total_needed = new_data.len();
        for i in 0..self.header.num_slots {
            if i == slot {
                continue;
            }
            if let Some((rec, f)) = self.read_retained_record(i) {
                total_needed = total_needed.saturating_add(rec.len());
                live.push((i, rec, f));
            }
        }
        if slot_end.saturating_add(total_needed) > PAGE_SIZE {
            return false;
        }

        // Perform compaction and place updated record
        if slot_end <= PAGE_SIZE {
            self.data[slot_end..PAGE_SIZE].fill(0);
        }
        let mut cursor = PAGE_SIZE;
        // Mark all slots deleted initially, then rewrite live ones
        for i in 0..self.header.num_slots {
            self.write_slot(
                i,
                Slot {
                    offset: 0,
                    len: 0,
                    flags: SLOT_FLAG_DELETED,
                },
            );
        }
        for (idx, rec, f) in live {
            cursor -= rec.len();
            self.data[cursor..cursor + rec.len()].copy_from_slice(&rec);
            self.write_slot(
                idx,
                Slot {
                    offset: cursor as u16,
                    len: rec.len() as u16,
                    flags: f,
                },
            );
        }
        cursor -= new_data.len();
        self.data[cursor..cursor + new_data.len()].copy_from_slice(new_data);
        self.write_slot(
            slot,
            Slot {
                offset: cursor as u16,
                len: new_data.len() as u16,
                flags: clean_flags,
            },
        );
        self.header.free_offset = cursor as u16;
        self.update_header();
        true
    }

    pub fn compact(&mut self) {
        if self.data.len() != PAGE_SIZE {
            return;
        }
        let slot_end = PAGE_HEADER_SIZE.saturating_add((self.header.num_slots as usize).saturating_mul(SLOT_SIZE));
        if slot_end > PAGE_SIZE {
            return;
        }
        let mut live: Vec<(u16, Vec<u8>, u16)> = Vec::new();
        for i in 0..self.header.num_slots {
            if let Some((rec, flags)) = self.read_retained_record(i) {
                live.push((i, rec, flags));
            }
        }
        self.data[slot_end..PAGE_SIZE].fill(0);
        for i in 0..self.header.num_slots {
            self.write_slot(
                i,
                Slot {
                    offset: 0,
                    len: 0,
                    flags: SLOT_FLAG_DELETED,
                },
            );
        }
        let mut cursor = PAGE_SIZE;
        for (idx, rec, flags) in live {
            if cursor < slot_end + rec.len() {
                break;
            }
            cursor -= rec.len();
            self.data[cursor..cursor + rec.len()].copy_from_slice(&rec);
            self.write_slot(
                idx,
                Slot {
                    offset: cursor as u16,
                    len: rec.len() as u16,
                    flags,
                },
            );
        }
        self.header.free_offset = cursor as u16;
        self.update_header();
    }

    pub fn delete_slot(&mut self, slot: u16) {
        let _ = self.delete_record(slot);
    }

    pub fn delete_record(&mut self, slot: u16) -> bool {
        self.mark_deleted(slot, 0)
    }

    pub(crate) fn reserve_delete(&mut self, slot: u16) -> bool {
        self.mark_deleted(slot, SLOT_FLAG_DELETE_RESERVED)
    }

    fn mark_deleted(&mut self, slot: u16, flags: u16) -> bool {
        let Some(mut s) = self.read_slot(slot) else {
            return false;
        };
        if s.is_deleted() {
            return false;
        }
        s.flags |= SLOT_FLAG_DELETED | flags;
        if !self.write_slot(slot, s) {
            return false;
        }
        self.update_header();
        true
    }

    pub(crate) fn finish_reserved_delete(&mut self, slot: u16, restore: bool) -> bool {
        let Some(mut s) = self.read_slot(slot) else { return false; };
        if !s.is_deleted() || !s.is_delete_reserved() {
            return false;
        }
        if restore {
            s.flags &= !(SLOT_FLAG_DELETED | SLOT_FLAG_DELETE_RESERVED);
        } else {
            s = Slot { offset: 0, len: 0, flags: SLOT_FLAG_DELETED };
        }
        if !self.write_slot(slot, s) {
            return false;
        }
        self.update_header();
        true
    }

    pub(crate) fn has_delete_reservations(&self) -> bool {
        (0..self.header.num_slots).any(|slot| self.read_slot(slot).is_some_and(|s| s.is_delete_reserved()))
    }

    pub fn iter_records(&self) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        for i in 0..self.header.num_slots {
            if let Some(r) = self.read_record(i) {
                out.push(r);
            }
        }
        out
    }

    pub fn iter_records_with_slots(&self) -> Vec<(u16, Vec<u8>)> {
        let mut out = Vec::new();
        for i in 0..self.header.num_slots {
            if let Some(r) = self.read_record(i) {
                out.push((i, r));
            }
        }
        out
    }

    pub fn iter_records_with_slots_and_flags(&self) -> Vec<(u16, Vec<u8>, u16)> {
        let mut out = Vec::new();
        for i in 0..self.header.num_slots {
            if let Some((r, f)) = self.read_record_with_flags(i) {
                out.push((i, r, f));
            }
        }
        out
    }

    pub fn validate_slots(&self) -> Result<(), String> {
        if self.data.len() != PAGE_SIZE {
            return Err(format!("invalid page size: {}", self.data.len()));
        }
        if !self.verify_checksum() {
            return Err(format!("checksum mismatch on page {}", self.header.page_id));
        }
        let slot_end = PAGE_HEADER_SIZE.saturating_add((self.header.num_slots as usize).saturating_mul(SLOT_SIZE));
        let free_off = self.header.free_offset as usize;
        if free_off > PAGE_SIZE {
            return Err(format!("free_offset {} exceeds PAGE_SIZE", free_off));
        }
        if slot_end > free_off {
            return Err(format!("slot directory end {} overlaps free_offset {}", slot_end, free_off));
        }
        for i in 0..self.header.num_slots {
            let Some(s) = self.read_slot(i) else {
                return Err(format!("slot {} out of bounds", i));
            };
            if s.is_deleted() && !s.is_delete_reserved() {
                continue;
            }
            let off = s.offset as usize;
            let len = s.len as usize;
            if off < free_off {
                return Err(format!("slot {} offset {} below free_offset {}", i, off, free_off));
            }
            let Some(end) = off.checked_add(len) else {
                return Err(format!("slot {} offset+len overflow", i));
            };
            if end > PAGE_SIZE {
                return Err(format!("slot {} end {} exceeds PAGE_SIZE", i, end));
            }
        }
        Ok(())
    }
}

pub fn write_page<W: Write>(w: &mut W, page: &Page) -> std::io::Result<()> {
    w.write_all(&page.data)
}

pub fn read_page<R: Read>(r: &mut R, page_id: u64) -> std::io::Result<Page> {
    let mut buf = vec![0u8; PAGE_SIZE];
    r.read_exact(&mut buf)?;
    Ok(Page::from_bytes(&buf, page_id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn test_page_insert_read_update_and_iter() {
        let mut p = Page::new(7);
        assert!(p.verify_checksum());
        assert_eq!(p.free_space(), PAGE_SIZE - PAGE_HEADER_SIZE);

        let s0 = p.insert_record(b"hello world").unwrap();
        let s1 = p.insert_record(b"second record").unwrap();
        assert_eq!(s0, 0);
        assert_eq!(s1, 1);
        assert!(p.verify_checksum());
        assert_eq!(p.read_record(s0).unwrap(), b"hello world");
        assert_eq!(p.read_record(s1).unwrap(), b"second record");

        // In-place shrink update
        assert!(p.update_record(s0, b"hi"));
        assert_eq!(p.read_record(s0).unwrap(), b"hi");
        assert!(p.verify_checksum());

        // Growing update (relocates inside page, keeping slot id)
        let big = vec![b'X'; 500];
        assert!(p.update_record(s0, &big));
        assert_eq!(p.read_record(s0).unwrap(), big);
        assert_eq!(p.read_record(s1).unwrap(), b"second record");
        assert!(p.verify_checksum());

        let with_slots = p.iter_records_with_slots();
        assert_eq!(with_slots.len(), 2);
        assert_eq!(with_slots[0].0, 0);
        assert_eq!(with_slots[1].0, 1);
    }

    #[test]
    fn test_page_delete_compact_and_update_with_compaction() {
        let mut p = Page::new(3);
        let chunk = vec![b'A'; 1000];
        let mut slots = Vec::new();
        for _ in 0..7 {
            slots.push(p.insert_record(&chunk).unwrap());
        }
        assert!(p.free_space() < 1200);
        assert!(p.insert_record(&vec![b'B'; 2000]).is_none());

        // Delete 4 records (4000 bytes fragmented)
        for &s in &slots[0..4] {
            assert!(p.delete_record(s));
        }
        assert!(!p.delete_record(slots[0])); // already deleted

        let free_before = p.free_space();
        p.compact();
        let free_after = p.free_space();
        assert!(free_after >= free_before + 4000);
        assert!(p.verify_checksum());
        assert!(p.validate_slots().is_ok());

        // Remaining slot IDs are preserved
        for &s in &slots[4..7] {
            assert_eq!(p.read_record(s).unwrap(), chunk);
        }
        for &s in &slots[0..4] {
            assert!(p.read_record(s).is_none());
        }

        // Now a 2000-byte record fits
        let s_new = p.insert_record(&vec![b'B'; 2000]).unwrap();
        assert_eq!(p.read_record(s_new).unwrap(), vec![b'B'; 2000]);

        // Test update_record triggering automatic compaction when page is full
        assert!(p.delete_record(slots[4]));
        assert!(p.delete_record(slots[5]));
        let huge = vec![b'Z'; 4500];
        assert!(p.update_record(slots[6], &huge));
        assert_eq!(p.read_record(slots[6]).unwrap(), huge);
        assert!(p.verify_checksum());
    }

    #[test]
    fn test_page_checksum_corruption_detection() {
        let mut p = Page::new(10);
        p.insert_record(b"integrity check").unwrap();
        assert!(p.verify_checksum());
        assert!(p.validate_slots().is_ok());

        // Flip payload byte
        let mut corrupted = p.clone();
        corrupted.data[PAGE_SIZE - 1] ^= 0xFF;
        assert!(!corrupted.verify_checksum());
        assert!(corrupted.validate_slots().is_err());

        // Flip header byte and reload via from_bytes
        let mut raw = p.data.clone();
        raw[8] ^= 0x01; // num_slots
        let reloaded = Page::from_bytes(&raw, 10);
        assert!(!reloaded.verify_checksum());
    }

    #[test]
    fn test_page_malformed_bytes_safe_bounds() {
        let short = Page::from_bytes(&[1, 2, 3], 0);
        assert!(!short.verify_checksum());
        assert!(short.read_record(0).is_none());
        assert!(short.iter_records().is_empty());

        let mut bad = Page::new(1);
        bad.header.num_slots = u16::MAX;
        bad.header.free_offset = 10;
        assert_eq!(bad.free_space(), 0);
        assert!(bad.insert_record(b"x").is_none());
        assert!(bad.insert_record(&vec![0u8; 20_000]).is_none());
        assert!(!bad.update_record(9999, b"y"));
        assert!(!bad.delete_record(9999));
        assert!(bad.validate_slots().is_err());
    }

    #[test]
    fn test_row_id_traits() {
        let r1 = RowId::new(1, 0);
        let r2 = RowId::new(1, 2);
        let r3 = RowId::new(2, 0);
        assert!(r1 < r2 && r2 < r3);
        let mut set = HashSet::new();
        set.insert(r1);
        set.insert(r1);
        assert_eq!(set.len(), 1);
        let json = serde_json::to_string(&r2).unwrap();
        let back: RowId = serde_json::from_str(&json).unwrap();
        assert_eq!(back, r2);
    }
}
