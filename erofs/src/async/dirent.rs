use alloc::vec::Vec;
use typed_path::UnixPath;

use super::EroFS;
use crate::backend::AsyncImage;
use crate::dirent::{DirCursor, DirEntries, DirEntry};
use crate::{Result, types::Inode};

pub struct ReadDir<'a, I: AsyncImage> {
    pub(super) inode: Inode,
    erofs: &'a EroFS<I>,
    entries: DirEntries<Vec<u8>>,
}

impl<'a, I: AsyncImage> ReadDir<'a, I> {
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
    pub async fn resume_from(mut self, cursor: DirCursor) -> Result<Self> {
        self.seek_and_load(cursor).await?;
        Ok(self)
    }

    pub(super) async fn seek_and_load(&mut self, cursor: DirCursor) -> Result<()> {
        self.entries.seek(cursor)?;
        self.load_block().await?;
        Ok(())
    }

    pub(super) async fn load_block(&mut self) -> Result<bool> {
        let Some(index) = self.entries.block_to_load() else {
            return Ok(false);
        };
        let offset = index << self.erofs.super_block().blk_size_bits;
        self.entries
            .set_block(self.erofs.read_inode_block(&self.inode, offset).await?)?;
        Ok(true)
    }

    pub async fn next_entry(&mut self) -> Result<Option<DirEntry>> {
        loop {
            if let Some(entry) = self.entries.next_entry()? {
                return Ok(Some(entry));
            }
            if !self.load_block().await? {
                return Ok(None);
            }
        }
    }
}
