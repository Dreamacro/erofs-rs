#[cfg(feature = "std")]
use std::{
    fs::Permissions,
    os::unix::fs::PermissionsExt,
    time::{Duration, SystemTime},
};

use alloc::format;
use binrw::BinRead;

use crate::Error;

/// Inode type, decoded from the `S_IFMT` bits of an on-disk mode.
///
/// The encoding is the POSIX one EROFS stores, so decoding needs no host
/// operating system and works on bare-metal targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FileType {
    RegularFile,
    Directory,
    Symlink,
    Fifo,
    Socket,
    CharacterDevice,
    BlockDevice,
    Unknown,
}

impl FileType {
    const FORMAT_MASK: u32 = 0o170000;

    /// Decodes the type bits of a raw mode, ignoring the permission bits.
    pub const fn from_raw_mode(mode: u32) -> Self {
        match mode & Self::FORMAT_MASK {
            0o100000 => Self::RegularFile,
            0o040000 => Self::Directory,
            0o120000 => Self::Symlink,
            0o010000 => Self::Fifo,
            0o140000 => Self::Socket,
            0o020000 => Self::CharacterDevice,
            0o060000 => Self::BlockDevice,
            _ => Self::Unknown,
        }
    }

    pub const fn is_dir(self) -> bool {
        matches!(self, Self::Directory)
    }

    pub const fn is_file(self) -> bool {
        matches!(self, Self::RegularFile)
    }

    pub const fn is_symlink(self) -> bool {
        matches!(self, Self::Symlink)
    }

    pub const fn is_fifo(self) -> bool {
        matches!(self, Self::Fifo)
    }

    pub const fn is_socket(self) -> bool {
        matches!(self, Self::Socket)
    }

    pub const fn is_char_device(self) -> bool {
        matches!(self, Self::CharacterDevice)
    }

    pub const fn is_block_device(self) -> bool {
        matches!(self, Self::BlockDevice)
    }
}

pub const MAGIC_NUMBER: u32 = 0xe0f5e1e2;
pub const SUPER_BLOCK_OFFSET: u64 = 1024;

pub const LAYOUT_CHUNK_FORMAT_BITS: u16 = 0x001F;
pub const LAYOUT_CHUNK_FORMAT_INDEXES: u16 = 0x0020;
pub const LAYOUT_CHUNK_FORMAT_48BIT: u16 = 0x0040;

pub const SB_EXTSLOT_SIZE: usize = 16;

#[repr(C)]
#[derive(Debug, Clone, Copy, BinRead)]
#[br(little)]
pub struct SuperBlock {
    pub magic: u32,
    pub checksum: u32,
    pub feature_compat: u32,
    pub blk_size_bits: u8,
    pub ext_slots: u8,
    /// Legacy root ID, or high block-count bits; use [`Self::root_inode_id`].
    pub root_nid: u16,
    pub inos: u64,
    /// Base Unix seconds used by compact inode and filesystem timestamps.
    pub epoch: i64,
    pub fixed_nsec: u32,
    /// Low block-count bits; use [`Self::block_count`].
    pub blocks: u32,
    pub meta_blk_addr: u32,
    pub xattr_blk_addr: u32,
    pub uuid: [u8; 16],
    pub volume_name: [u8; 16],
    pub feature_incompat: u32,
    pub compr_algs: u16,
    pub extra_devices: u16,
    pub devt_slot_off: u16,
    pub dir_blk_bits: u8,
    pub xattr_prefix_count: u8,
    pub xattr_prefix_start: u32,
    pub packed_nid: u64,
    pub xattr_filter_res: u8,
    pub ishare_xattr_prefix_id: u8,
    pub reserved: [u8; 2],
    /// Seconds added to `epoch` for the filesystem creation time.
    pub build_time: u32,
    pub root_nid_wide: u64,
    pub reserved2: u64,
}

impl SuperBlock {
    /// Filesystem creation time as signed Unix seconds and nanoseconds.
    /// Returns `None` if the raw fields overflow or contain invalid nanoseconds.
    pub fn created_unix(&self) -> Option<(i64, u32)> {
        let seconds = self.epoch.checked_add(i64::from(self.build_time))?;
        (self.fixed_nsec < 1_000_000_000).then_some((seconds, self.fixed_nsec))
    }

    /// Root inode ID, including the 64-bit field advertised by the 48-bit feature.
    pub fn root_inode_id(&self) -> u64 {
        if self.feature_incompat & 0x80 != 0 && self.root_nid_wide != 0 {
            self.root_nid_wide
        } else {
            u64::from(self.root_nid)
        }
    }

    /// Blocks in the primary image, including the high 16 bits when present.
    pub fn block_count(&self) -> u64 {
        u64::from(self.blocks)
            | if self.feature_incompat & 0x80 != 0 && self.root_nid_wide != 0 {
                u64::from(self.root_nid) << 32
            } else {
                0
            }
    }

    /// Compatible feature flags from `feature_compat`, unknown bits are kept if present.
    pub fn feature_compat_flags(&self) -> FeatureCompat {
        FeatureCompat::from_bits_retain(self.feature_compat)
    }

    /// Incompatible feature flags from `feature_incompat`, unknown bits are kept if present.
    pub fn feature_incompat_flags(&self) -> FeatureIncompat {
        FeatureIncompat::from_bits_retain(self.feature_incompat)
    }

    #[inline]
    pub const fn size() -> usize {
        size_of::<Self>()
    }
}

bitflags::bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct FeatureCompat: u32 {
        #[bitflags(flag_name = "sb_csum")]
        const SB_CSUM = 0x01;
        #[bitflags(flag_name = "mtime")]
        const MTIME = 0x02;
        #[bitflags(flag_name = "xattr_filter")]
        const XATTR_FILTER = 0x04;
        #[bitflags(flag_name = "shared_ea_in_metabox")]
        const SHARED_EA_IN_METABOX = 0x08;
        #[bitflags(flag_name = "plain_xattr_pfx")]
        const PLAIN_XATTR_PFX = 0x10;
        #[bitflags(flag_name = "ishare_xattrs")]
        const ISHARE_XATTRS = 0x20;
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct FeatureIncompat: u32 {
        #[bitflags(flag_name = "lz4_0padding")]
        const LZ4_0PADDING = 0x001;
        #[bitflags(flag_name = "compr_cfgs")]
        const COMPR_CFGS = 0x002;
        #[bitflags(flag_name = "big_pcluster")]
        const BIG_PCLUSTER = 0x002;
        #[bitflags(flag_name = "chunked_file")]
        const CHUNKED_FILE = 0x004;
        #[bitflags(flag_name = "device_table")]
        const DEVICE_TABLE = 0x008;
        #[bitflags(flag_name = "ztailpacking")]
        const ZTAILPACKING = 0x010;
        #[bitflags(flag_name = "fragments")]
        const FRAGMENTS = 0x020;
        #[bitflags(flag_name = "dedupe")]
        const DEDUPE = 0x020;
        #[bitflags(flag_name = "xattr_prefixes")]
        const XATTR_PREFIXES = 0x040;
        #[bitflags(flag_name = "48bit")]
        const BIT_48 = 0x080;
        #[bitflags(flag_name = "metabox")]
        const METABOX = 0x100;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Layout {
    FlatPlain = 0,
    CompressedFull = 1,
    FlatInline = 2,
    CompressedCompact = 3,
    ChunkBased = 4,
}

impl TryFrom<u8> for Layout {
    type Error = Error;
    fn try_from(x: u8) -> Result<Self, Error> {
        use Layout::*;
        match x {
            0 => Ok(FlatPlain),
            1 => Ok(CompressedFull),
            2 => Ok(FlatInline),
            3 => Ok(CompressedCompact),
            4 => Ok(ChunkBased),
            x => Err(Error::NotSupported(format!("inode data layout {x}"))),
        }
    }
}

bitflags::bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct FileMode: u16 {
        const READ = 0o400;
        const WRITE = 0o200;
        const EXEC = 0o100;
        const READ_GROUP = 0o040;
        const WRITE_GROUP = 0o020;
        const EXEC_GROUP = 0o010;
        const READ_OTHER = 0o004;
        const WRITE_OTHER = 0o002;
        const EXEC_OTHER = 0o001;
        const DIR = 0o040000;
        const CHAR_DEVICE = 0o020000;
        const BLOCK_DEVICE = 0o060000;
        const NAMED_PIPE = 0o010000;
        const SOCKET = 0o140000;
        const SYMLINK = 0o120000;
        const IRREGULAR = 0o100000;
        const SETUID = 0o004000;
        const SETGID = 0o002000;
        const STICKY = 0o001000;
    }
}

impl FileMode {
    pub fn is_dir(&self) -> bool {
        FileType::from_raw_mode(self.bits() as _).is_dir()
    }

    pub fn is_file(&self) -> bool {
        FileType::from_raw_mode(self.bits() as _).is_file()
    }
}

/// Validated inode metadata, independent of the on-disk inode version.
///
/// Obtained from a filesystem or directory entry. Raw disk structures remain
/// available as [`InodeCompact`] and [`InodeExtended`], but cannot be used as
/// file handles without parsing and validation.
#[derive(Debug, Clone, Copy)]
pub struct Inode {
    pub(crate) nid: u64,
    pub(crate) data_size: u64,
    pub(crate) file_type: FileType,
    pub(crate) mode: u16,
    pub(crate) uid: u32,
    pub(crate) gid: u32,
    pub(crate) nlink: u32,
    pub(crate) modified: (i64, u32),
    pub(crate) data: InodeData,
    pub(crate) inode_size: usize,
    pub(crate) xattr_size: usize,
}

/// An inode from this filesystem, or the NID used to load it.
#[derive(Debug, Clone, Copy)]
pub enum InodeOrNid {
    Inode(Inode),
    Nid(u64),
}

impl From<Inode> for InodeOrNid {
    fn from(inode: Inode) -> Self {
        Self::Inode(inode)
    }
}

impl From<&Inode> for InodeOrNid {
    fn from(inode: &Inode) -> Self {
        Self::Inode(*inode)
    }
}

impl From<u64> for InodeOrNid {
    fn from(nid: u64) -> Self {
        Self::Nid(nid)
    }
}

/// Decoded interpretation of the inode's data union.
#[derive(Debug, Clone, Copy)]
pub(crate) enum InodeData {
    FlatPlain { start_block: u64 },
    FlatInline { start_block: u64 },
    Hole,
    ChunkBased { chunk_size: u64, format: u16 },
    CompressedFull,
    CompressedCompact,
    Device { major: u32, minor: u32 },
    None,
}

impl Inode {
    pub fn id(&self) -> u64 {
        self.nid
    }

    /// Returns the data layout, or `None` for device nodes, FIFOs and sockets.
    pub fn layout(&self) -> Option<Layout> {
        match self.data {
            InodeData::FlatPlain { .. } | InodeData::Hole => Some(Layout::FlatPlain),
            InodeData::FlatInline { .. } => Some(Layout::FlatInline),
            InodeData::ChunkBased { .. } => Some(Layout::ChunkBased),
            InodeData::CompressedFull => Some(Layout::CompressedFull),
            InodeData::CompressedCompact => Some(Layout::CompressedCompact),
            InodeData::Device { .. } | InodeData::None => None,
        }
    }

    /// Returns the logical file size, without narrowing to the host pointer width.
    pub fn data_size(&self) -> u64 {
        self.data_size
    }

    /// Returns the size of the inode's on-disk xattr body in bytes.
    pub fn xattr_size(&self) -> usize {
        self.xattr_size
    }

    pub fn file_type(&self) -> FileType {
        self.file_type
    }

    pub fn is_dir(&self) -> bool {
        self.file_type.is_dir()
    }

    pub fn is_file(&self) -> bool {
        self.file_type.is_file()
    }

    pub fn is_symlink(&self) -> bool {
        self.file_type.is_symlink()
    }

    /// Returns permission and special mode bits, without the file type bits.
    #[cfg(feature = "std")]
    pub fn permissions(&self) -> Permissions {
        Permissions::from_mode(self.mode.into())
    }

    /// Returns permission and special mode bits, without the file type bits.
    #[cfg(not(feature = "std"))]
    pub fn permissions(&self) -> u16 {
        self.mode
    }

    /// Returns signed Unix seconds plus nanoseconds in `0..1_000_000_000`.
    /// Compact inode timestamps are resolved from the superblock during parsing.
    pub fn modified_unix(&self) -> (i64, u32) {
        self.modified
    }

    /// Returns the timestamp, or `None` if the platform cannot represent it.
    #[cfg(feature = "std")]
    pub fn modified(&self) -> Option<SystemTime> {
        let (secs, nanos) = self.modified;
        let duration = Duration::from_secs(secs.unsigned_abs());
        let time = if secs < 0 {
            SystemTime::UNIX_EPOCH.checked_sub(duration)?
        } else {
            SystemTime::UNIX_EPOCH.checked_add(duration)?
        };
        time.checked_add(Duration::from_nanos(u64::from(nanos)))
    }

    pub fn gid(&self) -> u32 {
        self.gid
    }

    pub fn uid(&self) -> u32 {
        self.uid
    }

    /// Returns the inode's hard link count.
    pub fn nlink(&self) -> u32 {
        self.nlink
    }

    /// Returns `(major, minor)` for character and block devices, otherwise `None`.
    pub fn device(&self) -> Option<(u32, u32)> {
        match self.data {
            InodeData::Device { major, minor } => Some((major, minor)),
            _ => None,
        }
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, BinRead)]
#[br(little)]
pub struct InodeCompact {
    pub format: u16,
    pub xattr_count: u16,
    pub mode: u16,
    pub nlink: u16,
    pub size: u32,
    /// Modification-time delta relative to the superblock epoch.
    pub mtime: u32,
    pub inode_data: u32,
    pub inode: u32,
    pub uid: u16,
    pub gid: u16,
    pub reserved2: u32,
}

impl InodeCompact {
    #[inline]
    pub const fn size() -> usize {
        size_of::<Self>()
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, BinRead)]
#[br(little)]
pub struct InodeExtended {
    pub format: u16,
    pub xattr_count: u16,
    pub mode: u16,
    /// High address/block-count bits with the 48-bit feature.
    pub nb_blocks_hi: u16,
    pub size: u64,
    pub inode_data: u32,
    pub inode: u32,
    pub uid: u32,
    pub gid: u32,
    /// Raw two's-complement Unix seconds; see [`Inode::modified_unix`].
    pub mtime: u64,
    pub mtime_ns: u32,
    pub nlink: u32,
    pub reserved2: [u8; 16],
}

impl InodeExtended {
    #[inline]
    pub const fn size() -> usize {
        size_of::<Self>()
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum DirentFileType {
    Unknown = 0,
    RegularFile = 1,
    Directory = 2,
    CharacterDevice = 3,
    BlockDevice = 4,
    Fifo = 5,
    Socket = 6,
    Symlink = 7,
}

impl DirentFileType {
    pub fn is_dir(&self) -> bool {
        matches!(self, Self::Directory)
    }

    pub fn is_file(&self) -> bool {
        matches!(self, Self::RegularFile)
    }

    pub fn is_symlink(&self) -> bool {
        matches!(self, Self::Symlink)
    }
}

impl TryFrom<u8> for DirentFileType {
    type Error = Error;
    fn try_from(x: u8) -> Result<Self, Error> {
        use DirentFileType::*;
        match x {
            0 => Ok(Unknown),
            1 => Ok(RegularFile),
            2 => Ok(Directory),
            3 => Ok(CharacterDevice),
            4 => Ok(BlockDevice),
            5 => Ok(Fifo),
            6 => Ok(Socket),
            7 => Ok(Symlink),
            _ => Err(Error::InvalidDirentFileType(x)),
        }
    }
}

#[repr(C, packed)]
#[derive(Debug, Clone, Copy, Default, BinRead)]
#[br(little)]
pub struct Dirent {
    pub nid: u64,
    pub name_off: u16,
    pub file_type: u8,
    pub reserved: u8,
}

impl Dirent {
    #[inline]
    pub const fn size() -> usize {
        size_of::<Self>()
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, BinRead)]
#[br(little)]
pub struct XattrHeader {
    pub name_filter: u32,
    pub shared_count: u8,
    pub reserved: [u8; 7],
}

#[repr(C)]
#[derive(Debug, Clone, Copy, BinRead)]
#[br(little)]
pub struct XattrEntry {
    pub name_len: u8,
    pub name_index: u8,
    pub value_len: u16,
}

#[repr(C, packed)]
#[derive(Debug, Clone, Copy, BinRead)]
#[br(little)]
pub struct XattrLongPrefixItem {
    pub prefix_addr: u32,
    pub prefix_len: u8,
}

#[repr(C, packed)]
#[derive(Debug, Clone, Copy, BinRead)]
#[br(little)]
pub struct XattrLongPrefix {
    pub base_index: u8,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, BinRead)]
#[br(little)]
pub struct MapHeader {
    pub _reserved: u16,
    pub data_size: u16,
    pub advise: u16,
    // algorithm type (bit 0-3: HEAD1; bit 4-7: HEAD2)
    pub algorithmtype: u8,
    /*
     * bit 0-3 : logical cluster bits - blkszbits
     * bit 4-6 : reserved
     * bit 7   : pack the whole file into packed inode
     */
    pub clusterbits: u8,
}

impl MapHeader {
    #[inline]
    pub const fn size() -> usize {
        size_of::<Self>()
    }

    pub fn fragmentoff(&self) -> u32 {
        u32::from(self._reserved) | (u32::from(self.data_size) << 16)
    }
}

#[cfg(test)]
mod tests {
    use super::FileType;

    #[test]
    fn file_type_decodes_posix_mode_bits() {
        let cases = [
            (0o100644, FileType::RegularFile),
            (0o040755, FileType::Directory),
            (0o120777, FileType::Symlink),
            (0o010600, FileType::Fifo),
            (0o140700, FileType::Socket),
            (0o020660, FileType::CharacterDevice),
            (0o060660, FileType::BlockDevice),
            (0o000777, FileType::Unknown),
            (0o170000, FileType::Unknown),
        ];
        for (mode, expected) in cases {
            assert_eq!(FileType::from_raw_mode(mode), expected);
        }
        assert!(FileType::RegularFile.is_file());
        assert!(FileType::Directory.is_dir());
        assert!(FileType::Symlink.is_symlink());
        assert!(FileType::Fifo.is_fifo());
        assert!(FileType::Socket.is_socket());
        assert!(FileType::CharacterDevice.is_char_device());
        assert!(FileType::BlockDevice.is_block_device());
        assert!(!FileType::Unknown.is_file());
        assert!(!FileType::Unknown.is_dir());
    }
}
