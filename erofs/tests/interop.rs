//! Interoperability with erofs-utils: images built here must pass `fsck.erofs`,
//! and images built by `mkfs.erofs` must read back here. Runs only when
//! `EROFS_INTEROP=1`, with `mkfs.erofs` and `fsck.erofs` on `PATH`.
#![cfg(all(feature = "std", unix))]

use std::{
    collections::BTreeMap,
    fs,
    io::Read,
    os::unix::{
        ffi::OsStrExt,
        fs::{PermissionsExt, symlink},
    },
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicUsize, Ordering},
};

use erofs_rs::{
    EroFS,
    backend::SliceImage,
    build::{Compression, Options},
};
use rustix::fs::FileType;

const CODECS: [(Compression, &str, bool); 4] = [
    (Compression::Lz4, "lz4", cfg!(feature = "lz4")),
    (Compression::Lzma, "lzma", cfg!(feature = "lzma")),
    (Compression::Deflate, "deflate", cfg!(feature = "deflate")),
    (Compression::Zstd, "zstd", cfg!(feature = "zstd")),
];

#[derive(Debug, PartialEq, Eq)]
enum Node {
    Directory {
        mode: u32,
        xattrs: Xattrs,
    },
    File {
        mode: u32,
        data: Vec<u8>,
        xattrs: Xattrs,
    },
    Symlink {
        target: Vec<u8>,
    },
    Fifo {
        mode: u32,
    },
}

type Xattrs = BTreeMap<Vec<u8>, Vec<u8>>;
type Tree = BTreeMap<Vec<u8>, Node>;

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "erofs-interop-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Tools {
    compressors: Vec<String>,
}

impl Tools {
    fn find() -> Option<Self> {
        if std::env::var_os("EROFS_INTEROP").is_none() {
            eprintln!("skipping erofs-utils interop tests; set EROFS_INTEROP=1 to run them");
            return None;
        }
        let version = Command::new("mkfs.erofs")
            .arg("--version")
            .output()
            .expect("EROFS_INTEROP is set but mkfs.erofs is not runnable");
        let version = String::from_utf8_lossy(&version.stdout).into_owned();
        let compressors = version
            .lines()
            .find_map(|line| line.strip_prefix("available compressors:"))
            .unwrap_or_default()
            .split(',')
            .map(|name| name.trim().to_owned())
            .filter(|name| !name.is_empty())
            .collect();
        eprintln!("{}", version.trim());
        Some(Self { compressors })
    }

    fn supports(&self, compressor: &str) -> bool {
        let supported = self.compressors.iter().any(|name| name == compressor);
        if !supported {
            eprintln!("skipping {compressor}: not supported by this erofs-utils build");
        }
        supported
    }
}

fn run(command: &mut Command) {
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{command:?} failed:\n{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn data(seed: u32, len: usize, compressible: bool) -> Vec<u8> {
    let mut state = seed | 1;
    (0..len)
        .map(|i| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            if compressible && i % 4096 < 3072 {
                b"erofs interop fixture "[i % 22]
            } else {
                state as u8
            }
        })
        .collect()
}

fn set_xattr(path: &Path, name: &str, value: &[u8]) {
    rustix::fs::setxattr(path, name, value, rustix::fs::XattrFlags::empty()).unwrap();
}

// Covers flat, inline, buffered, streamed and multi-segment files, plus links and a FIFO.
fn fixture(root: &Path) {
    for dir in ["dir/nested", "private"] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    fs::set_permissions(root.join("private"), fs::Permissions::from_mode(0o700)).unwrap();
    let files: [(&str, usize, bool, u32); 9] = [
        ("empty", 0, true, 0o644),
        ("tiny", 13, true, 0o644),
        ("block", 4096, true, 0o644),
        ("block-plus-one", 4097, true, 0o640),
        ("dir/short", 40_000, true, 0o755),
        ("dir/window", 65_536, true, 0o644),
        ("dir/nested/random", 100_000, false, 0o600),
        ("private/large", 3 << 20, true, 0o644),
        ("segments", (16 << 20) + 4097, true, 0o644),
    ];
    for (seed, (path, len, compressible, mode)) in files.into_iter().enumerate() {
        let path = root.join(path);
        fs::write(&path, data(seed as u32, len, compressible)).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
    }
    set_xattr(&root.join("tiny"), "user.key", b"value");
    set_xattr(&root.join("dir"), "user.directory", &[7; 300]);
    fs::hard_link(root.join("dir/short"), root.join("alias")).unwrap();
    symlink("dir/nested/random", root.join("link")).unwrap();
    symlink("/nonexistent/target", root.join("dangling")).unwrap();
    run(Command::new("mkfifo")
        .args(["-m", "644"])
        .arg(root.join("fifo")));
}

fn host_xattrs(path: &Path) -> Xattrs {
    let mut names = vec![0; 4096];
    let len = rustix::fs::llistxattr(path, &mut names[..]).unwrap();
    names[..len]
        .split(|&byte| byte == 0)
        .filter(|name| name.starts_with(b"user."))
        .map(|name| {
            let mut value = vec![0; 65_536];
            let len = rustix::fs::lgetxattr(path, name, &mut value[..]).unwrap();
            value.truncate(len);
            (name.to_vec(), value)
        })
        .collect()
}

fn host_tree(root: &Path) -> Tree {
    let mut tree = Tree::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            let metadata = fs::symlink_metadata(&path).unwrap();
            let mode = metadata.permissions().mode() & 0o7777;
            let kind = metadata.file_type();
            let node = if kind.is_dir() {
                pending.push(path.clone());
                Node::Directory {
                    mode,
                    xattrs: host_xattrs(&path),
                }
            } else if kind.is_symlink() {
                Node::Symlink {
                    target: fs::read_link(&path)
                        .unwrap()
                        .as_os_str()
                        .as_bytes()
                        .to_vec(),
                }
            } else if kind.is_file() {
                Node::File {
                    mode,
                    data: fs::read(&path).unwrap(),
                    xattrs: host_xattrs(&path),
                }
            } else {
                Node::Fifo { mode }
            };
            let relative = path.strip_prefix(root).unwrap().as_os_str().as_bytes();
            tree.insert(relative.to_vec(), node);
        }
    }
    tree
}

fn image_tree(image: &Path) -> Tree {
    let bytes = fs::read(image).unwrap();
    let fs = EroFS::new(SliceImage::new(&bytes)).unwrap();
    let mut tree = Tree::new();
    for entry in fs.walk_dir("/").unwrap() {
        let entry = entry.unwrap();
        let inode = entry.inode;
        let mode = inode.permissions().mode() & 0o7777;
        let xattrs = || {
            fs.xattrs_inode(inode)
                .unwrap()
                .into_iter()
                .filter(|(name, _)| name.starts_with(b"user."))
                .collect()
        };
        let node = match inode.file_type() {
            FileType::Directory => Node::Directory {
                mode,
                xattrs: xattrs(),
            },
            FileType::Symlink => Node::Symlink {
                target: fs.read_link_inode(inode).unwrap().as_bytes().to_vec(),
            },
            FileType::RegularFile => {
                let mut data = Vec::new();
                fs.open_inode_file(inode)
                    .and_then(|mut file| file.read_to_end(&mut data).map_err(Into::into))
                    .unwrap_or_else(|error| {
                        panic!("{}: {error}", entry.dir_entry.path().display())
                    });
                Node::File {
                    mode,
                    data,
                    xattrs: xattrs(),
                }
            }
            FileType::Fifo => Node::Fifo { mode },
            other => panic!("unexpected file type {other:?}"),
        };
        let path = entry.dir_entry.path();
        let relative = path
            .as_bytes()
            .strip_prefix(b"/")
            .unwrap_or(path.as_bytes());
        tree.insert(relative.to_vec(), node);
    }
    tree
}

#[test]
fn fsck_erofs_accepts_and_extracts_erofs_rs_images() {
    let Some(tools) = Tools::find() else { return };
    let temp = Temp::new();
    let root = temp.0.join("source");
    fs::create_dir(&root).unwrap();
    fixture(&root);
    let expected = host_tree(&root);

    let mut configurations = vec![("none".to_owned(), Options::default())];
    for (compression, name, enabled) in CODECS {
        if !enabled || !tools.supports(name) {
            continue;
        }
        let options = Options::default().compression(compression);
        configurations.extend([
            (name.to_owned(), options),
            (format!("{name}/pcluster"), options.pcluster_size(65_536)),
            (
                format!("{name}/tails"),
                options.inline_compressed_tails(true).fragments(true),
            ),
            (
                format!("{name}/xattrs"),
                options.shared_xattrs(true).xattr_prefixes(true),
            ),
        ]);
    }
    for (label, options) in configurations {
        for workers in [1, 4] {
            eprintln!("erofs-rs {label}, {workers} workers -> fsck.erofs");
            let image = temp.0.join("image.erofs");
            let extracted = temp.0.join("extracted");
            options
                .workers(workers)
                .build_from_directory(&root, &image)
                .unwrap();
            run(Command::new("fsck.erofs")
                .arg(format!("--extract={}", extracted.display()))
                .args(["--xattrs", "--preserve-perms"])
                .arg(&image));
            assert!(
                host_tree(&extracted) == expected,
                "{label} with {workers} workers"
            );
            fs::remove_file(&image).unwrap();
            fs::remove_dir_all(&extracted).unwrap();
        }
    }
}

#[test]
fn erofs_rs_reads_mkfs_erofs_images() {
    let Some(tools) = Tools::find() else { return };
    let temp = Temp::new();
    let root = temp.0.join("source");
    fs::create_dir(&root).unwrap();
    fixture(&root);
    let expected = host_tree(&root);

    let mut configurations = vec![vec!["-b4096".to_owned()], Vec::new()];
    for (compressor, feature) in [
        ("lz4", "lz4"),
        ("lz4hc", "lz4"),
        ("lzma", "lzma"),
        ("deflate", "deflate"),
        ("zstd", "zstd"),
    ] {
        let enabled = CODECS
            .iter()
            .any(|&(_, name, enabled)| name == feature && enabled);
        if !enabled || !tools.supports(compressor) {
            continue;
        }
        for extra in ["", "-C65536", "-Eztailpacking,fragments"] {
            let mut args = vec!["-b4096".to_owned(), format!("-z{compressor}")];
            args.extend((!extra.is_empty()).then(|| extra.to_owned()));
            configurations.push(args);
        }
    }
    for args in configurations {
        eprintln!("mkfs.erofs {} -> erofs-rs", args.join(" "));
        let image = temp.0.join("image.erofs");
        run(Command::new("mkfs.erofs")
            .args(&args)
            .args(["--workers=4", "-T0"])
            .arg(&image)
            .arg(&root));
        assert!(image_tree(&image) == expected, "mkfs.erofs {args:?}");
        fs::remove_file(&image).unwrap();
    }
}
