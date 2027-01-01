//! Microsoft SQL Server backups that need more than one source: a media set striped over several files,
//! and a full backup followed by its differential. Both become one temporary image that the rest of
//! `msbak` (pages, log check, log replay) reads like a backup in a single file.
//!
//! Layout, read from real sets of 2016, 2019, 2022 and 2025: every file (media family) has the same
//! blocks in the same order and the complete metadata. The extents of data section `k` (the `k`-th
//! `MSDA`) are spread over the families in no fixed order, each extent in one family only; a later
//! section holds newer copies. The log of the `k`-th `MSTL` is dealt in 64 KiB chunks, family 1 first.

use super::*;
use crate::ms_log::RecoveredPages;
use serde::{Deserialize, Serialize};

const CHUNK: u64 = 64 * 1024;
/// Pages described by one GAM, SGAM or differential map page.
const GAM_INTERVAL: u32 = 511_232;
/// First differential map page of a file, its page type and where its bitmap starts and ends.
const DIFF_MAP_PAGE: u32 = 6;
const DIFF_MAP_TYPE: u8 = 16;
const DIFF_MAP_BITS: std::ops::Range<usize> = 194..194 + 7988;
const PFS_TYPE: u8 = 11;

fn sql(number: i32, message: String) -> CasError {
    CasError::Sql { number, message }
}

fn wrong_base() -> CasError {
    sql(3136, "This differential backup cannot be restored because the database has not been restored to the correct earlier state.".into())
}

fn data_files(set: &MsBackupSet) -> impl Iterator<Item = &MsBackupFile> {
    set.files.iter().filter(|f| f.file_type == FILE_DATA && f.status & FILE_PRESENT != 0 && f.status & FILE_REMOVED == 0)
}

/// `(offset, length)` of the non-empty streams `stream` in each block of type `block`.
fn sections(set: &MsBackupSet, block: &[u8; 4], stream: &[u8; 4]) -> Vec<Vec<(u64, u64)>> {
    let (mut out, mut inside) = (Vec::new(), false);
    for (header, offset) in &set.streams {
        if header.stream_id.starts_with(b"MS") {
            // a block mark left by `read_mtf`, not a stream
            inside = &header.stream_id == block;
            if inside {
                out.push(Vec::new());
            }
        } else if let (true, Some(last)) = (inside && &header.stream_id == stream && header.stream_length > 0, out.last_mut()) {
            last.push((*offset, header.stream_length));
        }
    }
    out
}

/// Positions `src` after the two zero bytes that open a page or log stream; returns what is left of it.
fn enter_stream(path: &Path, src: &mut BufReader<File>, (offset, length): (u64, u64)) -> CasResult<u64> {
    let mut prefix = [1u8; 2];
    if length >= 2 {
        read_at(src, offset, &mut prefix)?;
    }
    if prefix != [0, 0] {
        return Err(corrupt(path, format!("unexpected stream framing at offset {offset}")));
    }
    Ok(length - 2)
}

/// The page and log streams of one backup set, written to a private temporary image.
struct ImageWriter<'a> {
    image: ExpandedBackup,
    out: BufWriter<File>,
    dir: &'a Path,
    pos: u64,
    streams: Vec<(StreamHeader, u64)>,
}

impl<'a> ImageWriter<'a> {
    fn create(dir: &'a Path) -> CasResult<Self> {
        let image = ExpandedBackup::create(dir).map_err(|e| staging_error(dir, e))?;
        let out = BufWriter::with_capacity(1 << 20, image.file.try_clone()?);
        Ok(Self { image, out, dir, pos: 0, streams: Vec::new() })
    }

    fn begin(&mut self, id: &[u8; 4]) -> CasResult<()> {
        self.streams.push((StreamHeader::new(*id, 0), self.pos));
        self.write(&[0, 0])
    }

    fn write(&mut self, bytes: &[u8]) -> CasResult<()> {
        self.out.write_all(bytes).map_err(|e| staging_error(self.dir, e))?;
        self.pos += bytes.len() as u64;
        if let Some((header, _)) = self.streams.last_mut() {
            header.stream_length += bytes.len() as u64;
        }
        Ok(())
    }

    /// Makes the image the source of set `file_number` of `backup`. The other sets keep no streams.
    fn install(mut self, backup: &mut MsBackup, file_number: usize) -> CasResult<()> {
        self.out.flush().map_err(|e| staging_error(self.dir, e))?;
        for (i, set) in backup.sets.iter_mut().enumerate() {
            set.streams = if i + 1 == file_number.max(1) { std::mem::take(&mut self.streams) } else { Vec::new() };
        }
        backup.expanded = Some(self.image);
        (backup.family_count, backup.family_sequence) = (1, 1);
        Ok(())
    }
}

/// Allocation bits of the PFS pages found at `offset_of(file, page)`, one PFS page cached.
struct Allocation<'r, F> {
    src: File,
    offset_of: F,
    /// Pages rebuilt from the log: they replace the ones at `offset_of`.
    recovered: Option<&'r mut RecoveredPages>,
    cached: Option<(u16, u32)>,
    page: Vec<u8>,
}

impl<'r, F: Fn(u16, u32) -> Option<u64>> Allocation<'r, F> {
    fn new(path: &Path, offset_of: F, recovered: Option<&'r mut RecoveredPages>) -> CasResult<Self> {
        Ok(Self { src: File::open(path)?, offset_of, recovered, cached: None, page: vec![0; SQL_PAGE_SIZE] })
    }

    /// `None` when the PFS page itself is not there.
    fn allocated(&mut self, file: u16, pid: u32) -> CasResult<Option<bool>> {
        let first = pid / PFS_INTERVAL * PFS_INTERVAL;
        if self.cached != Some((file, first)) {
            self.cached = None;
            let replayed = match self.recovered.as_deref_mut() {
                Some(pages) => pages.read(file, first.max(1), &mut self.page)?,
                None => false,
            };
            if !replayed {
                let Some(offset) = (self.offset_of)(file, first.max(1)) else { return Ok(None) };
                read_at(&mut self.src, offset, &mut self.page)?;
            }
            if self.page[1] != PFS_TYPE {
                return Ok(None);
            }
            self.cached = Some((file, first));
        }
        Ok(Some(self.page[PFS_BODY as usize + (pid - first) as usize] & PFS_ALLOCATED != 0))
    }
}

impl MsBackup {
    /// Opens the devices of one `RESTORE`, in any order: `None` when the first one is not a Microsoft
    /// backup. Of a striped media set only backup set `file_number` can be read from the result.
    pub fn open_set(paths: &[PathBuf], file_number: usize, data_dir: &Path) -> CasResult<Option<Self>> {
        let [first, rest @ ..] = paths else { return Ok(None) };
        if rest.is_empty() {
            let backup = Self::open_for_restore(first, data_dir)?;
            if let Some(backup) = backup.as_ref().filter(|b| b.family_count > 1) {
                check_families(std::slice::from_ref(backup))?;
            }
            return Ok(backup);
        }
        let Some(head) = Self::open_metadata(first)? else { return Ok(None) };
        let mut families = vec![head];
        for path in rest {
            families.push(match Self::open_metadata(path)? {
                Some(family) => family,
                None => {
                    // says why the device cannot be read; a casSQL backup can, but is not of this set
                    crate::engine::restore_labelonly(path)?;
                    return Err(other_media(path));
                }
            });
        }
        check_families(&families)?;
        families.sort_by_key(|f| f.family_sequence);
        for family in &mut families {
            let path = std::mem::take(&mut family.path);
            *family = Self::open_for_restore(&path, data_dir)?.ok_or_else(|| corrupt(&path, "the file changed while it was being read"))?;
        }
        check_families(&families)?;
        Self::join(families, file_number, data_dir).map(Some)
    }

    /// `RESTORE HEADERONLY`, `FILELISTONLY` and `LABELONLY` read the first device only; as SQL Server does,
    /// more devices than the media set has are refused.
    pub fn check_device_count(first: &Path, devices: usize) -> CasResult<()> {
        match Self::open_metadata(first)? {
            Some(backup) if devices > usize::from(backup.family_count) => Err(too_many(&backup, devices)),
            _ => Ok(()),
        }
    }

    /// ponytail: copies the pages and the log to one image, so a set needs its expanded size free on the
    /// data volume (twice for a compressed one); map pages to (file, offset) if that ever weighs.
    #[allow(clippy::needless_range_loop)] // the same section of every family is read in turn
    fn join(mut families: Vec<Self>, file_number: usize, data_dir: &Path) -> CasResult<Self> {
        families[0].set(file_number)?;
        let index = file_number.max(1) - 1;
        let layout = |block: &[u8; 4], stream: &[u8; 4]| -> CasResult<Vec<_>> {
            let all: Vec<_> = families.iter().map(|f| sections(&f.sets[index], block, stream)).collect();
            match all.iter().position(|s| s.len() != all[0].len()) {
                Some(i) => Err(corrupt(&families[i].path, "its data sections do not match those of the other files of the media set")),
                None => Ok(all),
            }
        };
        let (data, log) = (layout(b"MSDA", b"MQDA")?, layout(b"MSTL", b"MQTL")?);
        let mut sources = families.iter()
            .map(|f| Ok(BufReader::with_capacity(1 << 20, File::open(f.mtf_path())?)))
            .collect::<CasResult<Vec<_>>>()?;
        let mut image = ImageWriter::create(data_dir)?;
        let mut chunk = vec![0u8; CHUNK as usize];

        // `for_each_page` confirms the unallocated slots of a compressed backup in the PFS, which must come
        // before them: in a striped set it can be in any family.
        let passes: &[Option<bool>] = if families[0].compressed { &[Some(true), Some(false)] } else { &[None] };
        for section in 0..data[0].len() {
            image.begin(b"MQDA")?;
            for pass in passes {
                for (f, family) in families.iter().enumerate() {
                    for &stream in &data[f][section] {
                        let left = enter_stream(&family.path, &mut sources[f], stream)?;
                        if !left.is_multiple_of(CHUNK) {
                            return Err(corrupt(&family.path, format!("page stream at offset {} does not end on an extent", stream.0)));
                        }
                        for _ in 0..left / CHUNK {
                            sources[f].read_exact(&mut chunk)?;
                            let pfs = || chunk.chunks(SQL_PAGE_SIZE).any(|p| has_page_header(p) && p[1] == PFS_TYPE);
                            if pass.is_none_or(|wanted| wanted == pfs()) {
                                image.write(&chunk)?;
                            }
                        }
                    }
                }
            }
        }

        for section in 0..log[0].len() {
            let mut left = Vec::with_capacity(families.len());
            for (f, family) in families.iter().enumerate() {
                left.push(match log[f][section][..] {
                    [] => 0,
                    [stream] => enter_stream(&family.path, &mut sources[f], stream)?,
                    _ => return Err(corrupt(&family.path, "more than one log stream in the same block")),
                });
            }
            if left.iter().all(|&n| n == 0) {
                continue;
            }
            image.begin(b"MQTL")?;
            let mut ended = false;
            while !ended {
                for (f, left) in left.iter_mut().enumerate() {
                    let n = (*left).min(CHUNK);
                    if ended && n > 0 {
                        break;
                    }
                    ended |= n < CHUNK;
                    sources[f].read_exact(&mut chunk[..n as usize])?;
                    image.write(&chunk[..n as usize])?;
                    *left -= n;
                }
            }
            if let Some(f) = left.iter().position(|&n| n > 0) {
                return Err(corrupt(&families[f].path, "its part of the log does not fit the parts in the other files of the media set"));
            }
        }

        let names: Vec<String> = families.iter().map(|f| f.path.display().to_string()).collect();
        let mut joined = families.swap_remove(0);
        // only shown in messages from here on: the pages are read from the image
        joined.path = names.join("', '").into();
        image.install(&mut joined, file_number)?;
        Ok(joined)
    }

    /// The database as of differential set `file_number` of `self`: the pages of its full backup, replaced
    /// by those of the differential, and the log of the differential. The log of the full backup is not
    /// needed: every extent changed since its checkpoint is in the differential, which is checked here.
    pub fn over_base(mut self, file_number: usize, base: &MsBackup, base_number: usize, data_dir: &Path) -> CasResult<Self> {
        let (full, set) = (base.set(base_number)?, self.set(file_number)?);
        if full.kind != 'D' || set.kind != 'I' || set.database_backup_lsn != full.checkpoint_lsn {
            return Err(wrong_base());
        }
        if full.transformed || set.transformed {
            return Err(unsupported(&self.path, "the backup set declares compression or encryption"));
        }
        // A file created after the full backup has no base, even when it took the id of a removed one.
        let none = uuid::Uuid::nil().to_string();
        let kept: BTreeMap<u16, u32> = data_files(set).filter(|f| f.differential_base != none)
            .map(|f| (f.file_id as u16, (f.size_bytes / PAGE) as u32)).collect();
        if !kept.contains_key(&1) || data_files(set).any(|f| f.differential_base != none && f.differential_base != full.guid) {
            return Err(wrong_base());
        }

        let mut image = ImageWriter::create(data_dir)?;
        // where the last copy of each PFS and differential map page is, and the pages of each extent the differential holds
        let mut maps: HashMap<(u16, u32), u64> = HashMap::new();
        let mut held: HashMap<(u16, u32), u8> = HashMap::new();
        for (from, from_set, differential) in [(base, full, false), (&self, set, true)] {
            image.begin(b"MQDA")?;
            from.for_each_page(from_set, &mut |_, page| {
                let (file, pid) = (u16le(page, 36), u32le(page, 32));
                if from.compressed && u16le(page, 4) & PAGE_FLAG_CHECKSUM != 0 {
                    verify_page_checksum(&from.path, page.try_into().expect("one page"))?;
                }
                if differential {
                    *held.entry((file, pid / 8)).or_default() |= 1 << (pid % 8);
                } else if kept.get(&file).is_none_or(|&limit| pid >= limit) {
                    return Ok(());
                }
                if matches!(page[1], PFS_TYPE | DIFF_MAP_TYPE) {
                    maps.insert((file, pid), image.pos);
                }
                image.write(page)
            })?;
        }
        self.for_each_stream(set, b"MQTL", |_, length, src| {
            if length == 0 {
                return Ok(());
            }
            image.streams.push((StreamHeader::new(*b"MQTL", 0), image.pos));
            let mut chunk = vec![0u8; CHUNK as usize];
            let mut left = length;
            while left > 0 {
                let n = left.min(CHUNK) as usize;
                src.read_exact(&mut chunk[..n])?;
                image.write(&chunk[..n])?;
                left -= n as u64;
            }
            Ok(())
        })?;
        image.out.flush().map_err(|e| staging_error(data_dir, e))?;

        let mut allocation = Allocation::new(&image.image.path, |file, pid| maps.get(&(file, pid)).copied(), None)?;
        let mut map = vec![0u8; SQL_PAGE_SIZE];
        for (&file, &limit) in &kept {
            for map_page in (DIFF_MAP_PAGE..limit).step_by(GAM_INTERVAL as usize) {
                if held.get(&(file, map_page / 8)).is_none_or(|pages| pages & (1 << (map_page % 8)) == 0) {
                    // ponytail: a read-only filegroup is left out by the server and refused here: it could have been
                    // written and set back between the backups; compare the read-only LSN of the files to accept it.
                    return Err(corrupt(&self.path, format!("the differential backup does not hold page {file}:{map_page}, the map of changed extents")));
                }
                let offset = maps.get(&(file, map_page)).ok_or_else(|| corrupt(&self.path, format!("page {file}:{map_page} is not a map of changed extents")))?;
                read_at(&mut allocation.src, *offset, &mut map)?;
                let first = map_page / GAM_INTERVAL * GAM_INTERVAL;
                for pid in first..limit.min(first.saturating_add(GAM_INTERVAL)) {
                    let extent = ((pid - first) / 8) as usize;
                    let changed = map[DIFF_MAP_BITS][extent / 8] >> (extent % 8) & 1 != 0;
                    if changed && held.get(&(file, pid / 8)).is_none_or(|pages| pages & (1 << (pid % 8)) == 0)
                        && allocation.allocated(file, pid)? != Some(false)
                    {
                        return Err(corrupt(&self.path, format!("page {file}:{pid} changed after the full backup, but the differential does not hold it")));
                    }
                }
            }
        }

        self.path = format!("{}', '{}", base.path.display(), self.path.display()).into();
        image.install(&mut self, file_number)?;
        // the pages were already validated against the container each one came from
        self.compressed = false;
        self.sets[file_number.max(1) - 1].kind = 'D';
        Ok(self)
    }

    /// Rows on a page that the PFS marks as allocated and the backup does not hold would vanish in silence.
    /// After a replay these pages are returned, for `MdfReader::owned_page`: the undo of a `CREATE INDEX` leaves
    /// behind the marks of the extents it had reserved.
    pub(super) fn check_allocated(&self, limits: &HashMap<u16, u64>, maps: &BTreeMap<u16, Vec<u64>>, recovered: Option<&mut RecoveredPages>) -> CasResult<Vec<(u16, u32)>> {
        let offset_of = |file: u16, pid: u32| maps.get(&file).and_then(|m| m.get(pid as usize)).copied().filter(|&off| off != NO_PAGE);
        let mut allocation = Allocation::new(self.mtf_path(), offset_of, recovered)?;
        let (mut page, mut unheld) = (vec![0u8; SQL_PAGE_SIZE], Vec::new());
        for (&file, &limit) in limits {
            for pid in (0..limit as u32).filter(|&pid| offset_of(file, pid).is_none()) {
                let allocated = allocation.allocated(file, pid)?;
                if allocated == Some(false) {
                    continue;
                }
                match allocation.recovered.as_deref_mut().map(|pages| pages.read(file, pid, &mut page)).transpose()? {
                    Some(true) => {}
                    Some(false) if allocated.is_some() => unheld.push((file, pid)),
                    _ => return Err(self.not_held(file, pid)),
                }
            }
        }
        Ok(unheld)
    }

    pub(super) fn not_held(&self, file: u16, pid: u32) -> CasError {
        corrupt(&self.path, format!("page {file}:{pid} is in use, but the backup does not hold it"))
    }
}

fn too_many(first: &MsBackup, devices: usize) -> CasError {
    sql(3231, format!(
        "The media loaded on \"{}\" is formatted to support {} media families, but {devices} media families are expected according to the backup device specification.",
        first.path.display(), first.family_count,
    ))
}

fn other_media(path: &Path) -> CasError {
    sql(3258, format!(
        "The volume on the device \"{}\" is not part of the media set that is currently being processed. Ensure that the backup devices are loaded with the correct media.",
        path.display(),
    ))
}

/// The files must be all the families of one media set, once each, written by the same backups.
fn check_families(families: &[MsBackup]) -> CasResult<()> {
    let first = &families[0];
    if families.len() > usize::from(first.family_count) {
        return Err(too_many(first, families.len()));
    }
    // `BACKUP ... WITH INIT` keeps the media set id, so a file left from an earlier backup shows only here
    let written = |f: &MsBackup| -> Vec<_> {
        f.sets.iter().map(|s| (s.guid.clone(), s.kind, s.first_lsn, s.last_lsn, s.checkpoint_lsn, s.files.len())).collect()
    };
    for (i, family) in families.iter().enumerate() {
        if family.media_set_id != first.media_set_id || family.family_count != first.family_count {
            return Err(other_media(&family.path));
        }
        if let Some(same) = families[..i].iter().find(|f| f.family_sequence == family.family_sequence) {
            return Err(sql(3227, format!(
                "The backup media on \"{}\" is part of media family {} which has already been processed on \"{}\". Ensure that backup devices are correctly specified.",
                family.path.display(), family.family_sequence, same.path.display(),
            )));
        }
        if family.compressed != first.compressed || written(family) != written(first) {
            return Err(sql(3232, format!(
                "The volume mounted on \"{}\" does not have the expected backup set identity: it holds other backup sets than \"{}\". The volume may be obsolete due to a more recent overwrite of this media family. In that case, locate the correct volume with sequence number 1 of media family {}.",
                family.path.display(), first.path.display(), family.family_sequence,
            )));
        }
    }
    let missing: Vec<String> = (1..=first.family_count).filter(|n| families.iter().all(|f| f.family_sequence != *n)).map(|n| n.to_string()).collect();
    if !missing.is_empty() {
        return Err(sql(3132, format!(
            "The media set has {} media families but only {} are provided. All members must be provided. Missing: family {} of the media set of \"{}\".",
            first.family_count, families.len(), missing.join(", "), first.path.display(),
        )));
    }
    Ok(())
}

/// The full backup of a database left in RESTORING by `RESTORE DATABASE ... WITH NORECOVERY`. Only the
/// reference is kept: the data is imported once, when the differential or `WITH RECOVERY` arrives.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingBase {
    pub file_number: usize,
    set_guid: String,
    /// Path, size and modification time (ns since 1970).
    files: Vec<(PathBuf, u64, u64)>,
}

impl PendingBase {
    pub fn new(paths: &[PathBuf], backup: &MsBackup, file_number: usize) -> CasResult<Self> {
        let files = paths.iter().map(|p| stamp(p).map(|(size, time)| (p.clone(), size, time))).collect::<CasResult<_>>()?;
        Ok(Self { file_number, set_guid: backup.set(file_number)?.guid.clone(), files })
    }

    fn state_path(data_dir: &Path, database_id: i32) -> PathBuf {
        data_dir.join(format!("ms_restore_{database_id}.json"))
    }

    pub fn save(&self, data_dir: &Path, database_id: i32) -> CasResult<()> {
        crate::engine::atomic_write_json(&Self::state_path(data_dir, database_id), self)
    }

    pub fn load(data_dir: &Path, database_id: i32) -> CasResult<Option<Self>> {
        match fs::read(Self::state_path(data_dir, database_id)) {
            Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Database ids are not reused, so a file that could not be removed is never read again.
    pub fn forget(data_dir: &Path, database_id: i32) {
        if let Err(e) = fs::remove_file(Self::state_path(data_dir, database_id)) {
            if e.kind() != io::ErrorKind::NotFound {
                tracing::warn!(%e, database_id, "could not remove the state of an unfinished RESTORE");
            }
        }
    }

    pub fn open(&self, data_dir: &Path) -> CasResult<MsBackup> {
        let changed = |path: &Path| sql(3013, format!(
            "The full backup in '{}' changed after RESTORE DATABASE ... WITH NORECOVERY. Restore the full backup again, WITH NORECOVERY and REPLACE.",
            path.display(),
        ));
        for (path, size, time) in &self.files {
            if stamp(path)? != (*size, *time) {
                return Err(changed(path));
            }
        }
        let paths: Vec<PathBuf> = self.files.iter().map(|f| f.0.clone()).collect();
        let first = || paths.first().map_or(Path::new(""), PathBuf::as_path);
        let backup = MsBackup::open_set(&paths, self.file_number, data_dir)?.ok_or_else(|| changed(first()))?;
        if backup.set(self.file_number)?.guid != self.set_guid {
            return Err(changed(first()));
        }
        Ok(backup)
    }
}

fn stamp(path: &Path) -> CasResult<(u64, u64)> {
    let meta = fs::metadata(path).map_err(|e| sql(3201, format!(
        "Cannot open backup device '{}', which holds the full backup of this restore. Operating system error {}({e}).",
        path.display(), e.raw_os_error().unwrap_or(0),
    )))?;
    let time = meta.modified()?.duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    Ok((meta.len(), time.as_nanos() as u64))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mtf::{DblkType, TapeAddress};

    const FULL: [u8; 16] = [7; 16];

    /// One MTF block: header, streams on 4-byte boundaries and the `SPAD` up to the next KiB.
    fn block(id: &[u8; 4], fill: impl Fn(&mut [u8]), streams: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
        let mut b = vec![0u8; 116];
        fill(&mut b);
        let mut common = CommonDblkHeader::new(DblkType::from_bytes(*id), 0, 0);
        common.offset_to_first_event = 116;
        common.os_specific_data = TapeAddress { size: 16, offset: 100 };
        common.encode(&mut b);
        let mut push = |id: &[u8; 4], data: &[u8]| {
            let at = b.len();
            b.resize(at + 22, 0);
            StreamHeader::new(*id, data.len() as u64).encode(&mut b[at..]);
            b.extend_from_slice(data);
            b.resize(if id == b"SPAD" { b.len() } else { b.len().next_multiple_of(4) }, 0);
            b.len()
        };
        let mut end = 116;
        for (id, data) in streams {
            end = push(id, data);
        }
        push(b"SPAD", &vec![0; (end + 22).next_multiple_of(1024) - end - 22]);
        b
    }

    fn metadata(kind: u8, base: [u8; 16], pages: u64) -> Vec<u8> {
        let mut s = vec![0u8; 112];
        s[..4].copy_from_slice(b"SCIN");
        s[4..8].copy_from_slice(&112u32.to_le_bytes());
        s[87] = kind;
        let mut f = vec![0u8; 188];
        f[..4].copy_from_slice(b"SFIN");
        for (at, value) in [(4, 188u32), (8, FILE_PRESENT), (20, 1), (28, FILE_DATA)] {
            f[at..at + 4].copy_from_slice(&value.to_le_bytes());
        }
        f[40..48].copy_from_slice(&(pages * PAGE).to_le_bytes());
        f[170..186].copy_from_slice(&base);
        [s, f].concat()
    }

    struct Family { media: u8, count: u16, sequence: u16, set: [u8; 16], metadata: Vec<u8>, data: Vec<Vec<u8>>, log: Vec<Vec<u8>> }

    fn write(path: &Path, family: Family) {
        let raw = |body: &Vec<u8>| [vec![0, 0], body.clone()].concat();
        let mut raid = vec![0u8; 32];
        raid[..16].fill(family.media);
        raid[20..22].copy_from_slice(&family.count.to_le_bytes());
        raid[24..26].copy_from_slice(&family.sequence.to_le_bytes());
        let tape = |b: &mut [u8]| for (at, value) in [(64, 2u16), (84, 1024), (86, MS_VENDOR_ID)] {
            b[at..at + 2].copy_from_slice(&value.to_le_bytes());
        };
        let mut file = block(b"TAPE", tape, &[(b"RAID", raid)]);
        file.extend(block(b"SSET", |b| b[100..].copy_from_slice(&family.set), &[]));
        file.extend(block(b"MSCI", |_| {}, &[(b"MQCI", family.metadata)]));
        for (id, stream, parts) in [(b"MSDA", b"MQDA", family.data), (b"MSTL", b"MQTL", family.log)] {
            for part in &parts {
                let streams = if part.is_empty() { vec![] } else { vec![(stream, raw(part))] };
                file.extend(block(id, |_| {}, &streams));
            }
        }
        for id in [b"ESET", b"SFMB"] {
            file.extend(block(id, |_| {}, &[]));
        }
        fs::write(path, file).unwrap();
    }

    /// An extent of file 1 whose pages are all `mark`; extent 0 has the PFS and the map of changed extents.
    fn extent(number: u32, mark: u8, changed: &[u32]) -> Vec<u8> {
        let mut e = vec![mark; CHUNK as usize];
        for (j, page) in e.chunks_mut(SQL_PAGE_SIZE).enumerate() {
            page[..96].fill(0);
            (page[0], page[1]) = (1, 1);
            page[32..36].copy_from_slice(&(number * 8 + j as u32).to_le_bytes());
            page[36..38].copy_from_slice(&1u16.to_le_bytes());
            if number == 0 && j == 1 {
                page[1] = PFS_TYPE;
                page[PFS_BODY as usize..].fill(PFS_ALLOCATED);
            }
            if number == 0 && j == 6 {
                page[1] = DIFF_MAP_TYPE;
                page[DIFF_MAP_BITS].fill(0);
                changed.iter().for_each(|e| page[DIFF_MAP_BITS.start + *e as usize / 8] |= 1 << (e % 8));
            }
        }
        e
    }

    fn folder() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("cassql-ms-media-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        dir
    }

    /// The mark of the last copy of each page, by page id.
    fn marks(backup: &MsBackup) -> Vec<u8> {
        let mut out = BTreeMap::new();
        backup.for_each_page(backup.set(1).unwrap(), &mut |_, page| {
            out.insert(u32le(page, 32), page[8191]);
            Ok(())
        }).unwrap();
        out.into_values().collect()
    }

    fn number(result: CasResult<impl Sized>) -> i32 {
        match result.err() {
            Some(CasError::Sql { number, .. }) => number,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn striped_set_is_joined_in_section_and_log_order() {
        let dir = folder();
        let paths: Vec<PathBuf> = (1..=2).map(|i| dir.join(format!("{i}.bak"))).collect();
        // section 1 of family 2 has a newer copy of the extent that section 0 has in family 1; the log is dealt in chunks
        let chunk = |n: u8| vec![n; CHUNK as usize];
        let family = |sequence, data, log| Family { media: 1, count: 2, sequence, set: FULL, metadata: metadata(b'D', [0; 16], 24), data, log };
        write(&paths[0], family(1, vec![extent(1, 1, &[]), extent(2, 3, &[])], vec![chunk(1), [chunk(2), chunk(4)].concat()]));
        write(&paths[1], family(2, vec![extent(0, 2, &[]), extent(1, 9, &[])], vec![vec![], chunk(3)]));
        for order in [vec![paths[0].clone(), paths[1].clone()], vec![paths[1].clone(), paths[0].clone()]] {
            let joined = MsBackup::open_set(&order, 1, &dir).unwrap().unwrap();
            assert_eq!(marks(&joined)[7..], [&[2u8][..], &[9; 8], &[3; 8]].concat());
            let mut log = Vec::new();
            joined.for_each_stream(joined.set(1).unwrap(), b"MQTL", |_, _, src| { src.read_to_end(&mut log)?; Ok(()) }).unwrap();
            assert_eq!(log, [vec![0, 0], chunk(1), vec![0, 0], chunk(2), chunk(3), chunk(4)].concat());
        }

        assert_eq!(number(MsBackup::open_set(&paths[1..], 1, &dir)), 3132);
        assert_eq!(number(MsBackup::open_set(&[paths[0].clone(), paths[0].clone()], 1, &dir)), 3227);
        assert_eq!(number(MsBackup::open_set(&[&paths[..], &paths[..1]].concat(), 1, &dir)), 3231);
        assert_eq!(number(MsBackup::check_device_count(&paths[0], 3)), 3231);
        MsBackup::check_device_count(&paths[0], 1).unwrap();
        // another media set, then the same one rewritten by a later BACKUP ... WITH INIT
        let other = dir.join("other.bak");
        for (media, set, text) in [(2, FULL, "not part of the media set"), (1, [8; 16], "expected backup set identity")] {
            write(&other, Family { media, set, ..family(2, vec![extent(0, 2, &[]), vec![]], vec![vec![], vec![]]) });
            let error = MsBackup::open_set(&[paths[0].clone(), other.clone()], 1, &dir).err().unwrap().to_string();
            assert!(error.contains("other.bak") && error.contains(text), "{error}");
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn differential_replaces_pages_of_its_own_base_only() {
        let dir = folder();
        let path = |name: &str| dir.join(name);
        let one = |name: &str, set, metadata, data: Vec<Vec<u8>>| {
            write(&path(name), Family { media: 1, count: 1, sequence: 1, set, metadata, data: vec![data.concat()], log: vec![vec![5; 512]] });
            MsBackup::open_set(&[path(name)], 1, &dir).unwrap().unwrap()
        };
        let full = |name| one(name, FULL, metadata(b'D', [0; 16], 32), vec![extent(0, 1, &[]), extent(1, 1, &[]), extent(2, 1, &[]), extent(3, 1, &[])]);
        let base = full("full.bak");
        // the differential saw extent 1 change, and the file shrink to three extents
        let changed = one("dif.bak", [9; 16], metadata(b'I', FULL, 24), vec![extent(0, 2, &[0, 1]), extent(1, 2, &[])]);
        let merged = changed.over_base(1, &base, 1, &dir).unwrap();
        assert_eq!(marks(&merged)[7..], [&[2u8; 9][..], &[1; 8]].concat());
        assert_eq!(merged.set(1).unwrap().kind, 'D');

        let missing = one("dif.bak", [9; 16], metadata(b'I', FULL, 24), vec![extent(0, 2, &[0, 1])]);
        assert!(missing.over_base(1, &base, 1, &dir).err().unwrap().to_string().contains("page 1:8 changed after the full backup"));
        let other = one("dif.bak", [9; 16], metadata(b'I', [6; 16], 24), vec![extent(0, 2, &[0])]);
        assert_eq!(number(other.over_base(1, &base, 1, &dir)), 3136);

        let pending = PendingBase::new(&[path("full.bak")], &base, 1).unwrap();
        pending.save(&dir, 7).unwrap();
        let pending = PendingBase::load(&dir, 7).unwrap().unwrap();
        pending.open(&dir).unwrap();
        fs::write(path("full.bak"), b"other").unwrap();
        assert_eq!(number(pending.open(&dir)), 3013);
        drop((base, merged));
        fs::remove_file(path("full.bak")).unwrap();
        assert_eq!(number(pending.open(&dir)), 3201);
        PendingBase::forget(&dir, 7);
        assert!(PendingBase::load(&dir, 7).unwrap().is_none());
        fs::remove_dir_all(dir).unwrap();
    }
}
