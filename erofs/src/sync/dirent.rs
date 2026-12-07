use alloc::borrow::Cow;
use typed_path::UnixPath;

use super::EroFS;
use crate::backend::Image;
use crate::dirent::{DirCursor, DirEntries, DirEntry};
use crate::{Result, types::Inode};

#[derive(Debug)]
pub struct ReadDir<'a, I: Image> {
    pub(super) inode: Inode,
    erofs: &'a EroFS<I>,
    entries: DirEntries<Cow<'a, [u8]>>,
}

impl<'a, I: Image> ReadDir<'a, I> {
    pub(crate) fn new<P: AsRef<UnixPath>>(
        erofs: &'a EroFS<I>,
        inode: Inode,
        dir: P,
    ) -> Result<Self> {
        let entries = DirEntries::new(
            dir.as_ref(),
            inode.data_size(),
            erofs.super_block().blk_size_bits,
        )?;
        Ok(Self {
            inode,
            erofs,
            entries,
        })
    }

    /// Starts or repositions the listing at a cursor from the same directory and image.
    /// Pass [`DirCursor::START`] or the `cursor` of the last accepted [`DirEntry`].
    /// Earlier directory blocks are not read.
    pub fn resume_from(mut self, cursor: DirCursor) -> Result<Self> {
        self.seek_and_load(cursor)?;
        Ok(self)
    }

    pub(super) fn seek_and_load(&mut self, cursor: DirCursor) -> Result<()> {
        self.entries.seek(cursor)?;
        self.load_block()?;
        Ok(())
    }

    pub(super) fn load_block(&mut self) -> Result<bool> {
        let Some(index) = self.entries.block_to_load() else {
            return Ok(false);
        };
        let offset = index << self.erofs.super_block().blk_size_bits;
        self.entries
            .set_block(self.erofs.get_inode_block(&self.inode, offset)?)?;
        Ok(true)
    }

    fn next_entry(&mut self) -> Result<Option<DirEntry>> {
        loop {
            if let Some(entry) = self.entries.next_entry()? {
                return Ok(Some(entry));
            }
            if !self.load_block()? {
                return Ok(None);
            }
        }
    }
}

impl<'a, I: Image> Iterator for ReadDir<'a, I> {
    type Item = Result<DirEntry>;

    fn next(&mut self) -> Option<Self::Item> {
        self.next_entry().transpose()
    }
}
