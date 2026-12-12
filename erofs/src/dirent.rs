use alloc::{string::ToString, vec::Vec};
use core::cmp::Ordering;

use binrw::{BinRead, io::Cursor};
use typed_path::{UnixPath, UnixPathBuf};

use crate::{
    Error, Result,
    filesystem::EroFSCore,
    types::{Dirent, DirentFileType, Inode},
};

impl EroFSCore {
    /// Search at most one block in the indexed prefix, then the unverified suffix in disk order.
    pub(crate) fn lookup_blocks(
        &self,
        dir: &Inode,
        _name: &[u8],
    ) -> impl Iterator<Item = (u64, Option<usize>)> {
        #[cfg(feature = "lookup-cache")]
        let (candidate, start) = self.lookup.prefix(dir.id(), _name);
        #[cfg(not(feature = "lookup-cache"))]
        let (candidate, start) = (None::<(u64, usize)>, 0);

        candidate
            .into_iter()
            .map(|(i, count)| (i, Some(count)))
            .chain((start..dir.data_size().div_ceil(self.block_size)).map(|i| (i, None)))
    }

    pub(crate) fn lookup_block(
        &self,
        _dir: u64,
        _block: u64,
        name: &[u8],
        data: &[u8],
        known_count: Option<usize>,
    ) -> Result<Option<u64>> {
        let count = match known_count {
            Some(count) => count,
            None => {
                let count = validate_dirent_block(data, 0)?;
                #[cfg(feature = "lookup-cache")]
                self.lookup.record(
                    _dir,
                    _block,
                    count,
                    read_entry(data, 0, count)?.1,
                    read_entry(data, count - 1, count)?.1,
                );
                count
            }
        };
        find_nodeid_by_name(name, data, count)
    }
}

fn find_nodeid_by_name(name: &[u8], data: &[u8], count: usize) -> Result<Option<u64>> {
    let mut left = 0;
    let mut right = count;

    while left < right {
        let mid = left + (right - left) / 2;
        let (entry, entry_name) = read_entry(data, mid, count)?;
        match entry_name.cmp(name) {
            Ordering::Less => left = mid + 1,
            Ordering::Greater => right = mid,
            Ordering::Equal => return Ok(Some(entry.nid)),
        }
    }
    Ok(None)
}

/// Validate the suffix when resuming, or the entire block before indexing it.
fn validate_dirent_block(data: &[u8], start: usize) -> Result<usize> {
    let table_size = usize::from(read_nth_dirent(data, 0)?.name_off);
    if table_size == 0 || table_size >= data.len() || !table_size.is_multiple_of(Dirent::size()) {
        return Err(Error::CorruptedData(
            "invalid directory entry table size".to_string(),
        ));
    }

    let count = table_size / Dirent::size();
    if start >= count {
        return Err(Error::OutOfRange(start as u64, count as u64));
    }
    let mut previous_name: &[u8] = &[];
    // Include the predecessor to validate ordering at the resume point.
    for index in start.saturating_sub(1)..count {
        let (_, name) = read_entry(data, index, count)?;
        if name <= previous_name {
            return Err(Error::CorruptedData(
                "directory entries are not strictly sorted".to_string(),
            ));
        }
        previous_name = name;
    }
    Ok(count)
}

pub fn valid_name(name: &[u8]) -> bool {
    !name.is_empty() && name.len() <= 255 && !name.contains(&0) && !name.contains(&b'/')
}

fn read_entry(data: &[u8], index: usize, count: usize) -> Result<(Dirent, &[u8])> {
    if index >= count {
        return Err(Error::OutOfRange(index as u64, count as u64));
    }
    let dirent = read_nth_dirent(data, index)?;
    let name_start = usize::from(dirent.name_off);
    let is_last = index == count - 1;
    let name_end = if is_last {
        data.len()
    } else {
        usize::from(read_nth_dirent(data, index + 1)?.name_off)
    };

    if name_start < count * Dirent::size() || name_start >= name_end || name_end > data.len() {
        return Err(Error::CorruptedData(
            "invalid directory entry name offset".to_string(),
        ));
    }
    let mut name = &data[name_start..name_end];
    if is_last {
        // Only the last name can be followed by NUL-terminated block padding.
        let len = name.iter().position(|&b| b == 0).unwrap_or(name.len());
        name = &name[..len];
    }
    if !valid_name(name) {
        return Err(Error::CorruptedData(
            "invalid directory entry name".to_string(),
        ));
    }
    DirentFileType::try_from(dirent.file_type)?;
    Ok((dirent, name))
}

fn read_nth_dirent(data: &[u8], n: usize) -> Result<Dirent> {
    let (entries, _) = data.as_chunks::<{ Dirent::size() }>();
    let slice = entries
        .get(n)
        .ok_or_else(|| Error::CorruptedData("truncated directory entry".to_string()))?;
    Ok(Dirent::read(&mut Cursor::new(slice))?)
}

/// Directory position and validated block shared by both I/O backends.
#[derive(Debug)]
pub struct DirEntries<D> {
    dir: UnixPathBuf,
    block: Option<(D, usize)>,
    block_count: u64,
    cursor: DirCursor,
}

impl<D: AsRef<[u8]>> DirEntries<D> {
    pub(crate) fn new(dir: &UnixPath, size: u64, block_bits: u8) -> Result<Self> {
        let block_count = size.div_ceil(1u64 << block_bits);
        if block_count == 0 {
            return Err(Error::OutOfRange(0, 0));
        }
        Ok(Self {
            dir: dir.to_path_buf(),
            block: None,
            block_count,
            cursor: DirCursor::START,
        })
    }

    pub(crate) fn seek(&mut self, cursor: DirCursor) -> Result<()> {
        if cursor.block > self.block_count || (cursor.block == self.block_count && cursor.slot != 0)
        {
            return Err(Error::OutOfBounds("invalid directory cursor".into()));
        }
        self.block = None;
        self.cursor = cursor;
        Ok(())
    }

    pub(crate) fn block_to_load(&self) -> Option<u64> {
        (self.block.is_none() && self.cursor.block < self.block_count).then_some(self.cursor.block)
    }

    pub(crate) fn set_block(&mut self, data: D) -> Result<()> {
        let count = validate_dirent_block(data.as_ref(), self.cursor.slot)?;
        self.block = Some((data, count));
        Ok(())
    }

    pub(crate) fn next_entry(&mut self) -> Result<Option<DirEntry>> {
        let Some((data, count)) = &self.block else {
            return Ok(None);
        };
        let next_block = DirCursor {
            block: self.cursor.block + 1,
            slot: 0,
        };
        for slot in self.cursor.slot..*count {
            let (dirent, name) = read_entry(data.as_ref(), slot, *count)?;
            if name == b"." || name == b".." {
                continue;
            }

            let entry = DirEntry {
                dir: self.dir.clone(),
                nid: dirent.nid,
                file_type: dirent.file_type.try_into()?,
                file_name: name.to_vec(),
                cursor: if slot + 1 == *count {
                    next_block
                } else {
                    DirCursor {
                        slot: slot + 1,
                        ..self.cursor
                    }
                },
            };
            self.cursor = entry.cursor;
            if self.cursor == next_block {
                self.block = None;
            }
            return Ok(Some(entry));
        }
        self.cursor = next_block;
        self.block = None;
        Ok(None)
    }
}

/// An entry returned by synchronous or asynchronous directory traversal.
#[derive(Debug, Clone)]
pub struct WalkDirEntry {
    /// The depth relative to the starting directory (1-indexed).
    pub depth: usize,
    /// The directory entry containing file name and advisory type.
    pub dir_entry: DirEntry,
    /// The inode containing validated file metadata.
    pub inode: Inode,
}

/// Opaque position of the next entry in one directory of an immutable image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirCursor {
    pub(crate) block: u64,
    pub(crate) slot: usize,
}

impl DirCursor {
    // `name_off` is u16 and each `Dirent` is 12 bytes, so valid slots are always `< 5461` (13 bits).
    const SLOT_BITS: u32 = 13;
    const SLOT_MASK: u64 = (1u64 << Self::SLOT_BITS) - 1;
    const MAX_BLOCK_SLOTS: usize = u16::MAX as usize / Dirent::size();
    const MAX_BLOCK: u64 = (i64::MAX as u64) >> Self::SLOT_BITS;

    /// Start reading at the first directory block.
    pub const START: Self = Self { block: 0, slot: 0 };

    /// Encodes this cursor as an opaque 63-bit cookie (`0..=i64::MAX as u64`).
    ///
    /// [`Self::START`] encodes to `0`, and values increase monotonically with directory order.
    /// The bit layout is unspecified and only guaranteed to round-trip within the same version.
    /// Returns `None` if the cursor exceeds the compact 63-bit encoding range.
    pub const fn to_u64(self) -> Option<u64> {
        if self.block > Self::MAX_BLOCK || self.slot >= Self::MAX_BLOCK_SLOTS {
            return None;
        }
        Some((self.block << Self::SLOT_BITS) | (self.slot as u64))
    }

    /// Decodes a cookie previously produced by [`Self::to_u64`].
    ///
    /// Returns `None` for values outside the valid 63-bit cursor space. Directory-specific bounds
    /// are still validated when resuming.
    pub const fn from_u64(raw: u64) -> Option<Self> {
        if raw > i64::MAX as u64 {
            return None;
        }
        let slot = (raw & Self::SLOT_MASK) as usize;
        if slot >= Self::MAX_BLOCK_SLOTS {
            return None;
        }
        Some(Self {
            block: raw >> Self::SLOT_BITS,
            slot,
        })
    }
}

/// A directory entry within an EROFS filesystem.
#[derive(Debug, Clone)]
pub struct DirEntry {
    /// Position immediately after this entry in its parent directory, not in a recursive walk.
    pub cursor: DirCursor,
    pub(crate) dir: UnixPathBuf,
    pub(crate) nid: u64,
    pub(crate) file_type: DirentFileType,
    pub(crate) file_name: Vec<u8>,
}

impl DirEntry {
    /// Returns the file type of this entry.
    pub fn file_type(&self) -> DirentFileType {
        self.file_type
    }

    /// Returns the file name of this entry as raw bytes.
    ///
    /// EROFS file names are not required to be valid UTF-8.
    pub fn file_name(&self) -> &[u8] {
        &self.file_name
    }

    /// Returns the full path of this entry.
    pub fn path(&self) -> UnixPathBuf {
        self.dir.join(&self.file_name)
    }

    /// Returns the node ID (inode number) of this entry.
    pub fn nid(&self) -> u64 {
        self.nid
    }
}
