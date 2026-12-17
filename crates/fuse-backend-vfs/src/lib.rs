// Copyright 2020 Ant Financial. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

#![deny(missing_docs)]
#![allow(unexpected_cfgs)]

//! A union file system which combines multiple backend file systems into one.
//!
//! A simple union file system with limited functionality, which
//! 1. uses pseudo fs to maintain the directory structures
//! 2. supports mounting a file system at "/" or and subdirectory
//! 3. supports mounting multiple file systems at different paths
//! 4. remounting another file system at the same path will evict the old one
//! 5. doesn't support recursive mounts. If /a is a mounted file system, you can't
//!    mount another file systems under /a.
//!
//! Its main usage is to avoid virtio-fs device hotplug. With this simple union fs,
//! a new backend file system could be mounted onto a subdirectory, instead of hot-adding
//! another virtio-fs device. This is very convenient to manage container images at runtime.

#[macro_use]
extern crate log;

use std::collections::HashMap;
use std::ffi::CStr;
use std::fmt;
use std::io;
use std::io::{Error, Result};
use std::ops::Deref;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use arc_swap::ArcSwap;

use fuse_backend_core::abi::fuse_abi::*;
use fuse_backend_core::api::filesystem::*;

use crate::pseudo_fs::{PseudoFs, PSEUDOFS_DEFAULT_DIR_MODE};

#[cfg(feature = "async-io")]
mod async_io;
mod pseudo_fs;
mod sync_io;

// The multiplexer-neutral path/inode helpers and the `BackendFileSystem` mount
// contract now live in the always-compiled `api::filesystem` layer, so they
// stay available to filesystem drivers even when the `Vfs` union filesystem is
// not used. They are re-exported here to preserve the historical `api::vfs::*`
// import paths.
pub use fuse_backend_core::api::filesystem::{
    validate_path_component, BackFileSystem, BackendFileSystem, CURRENT_DIR_CSTR, EMPTY_CSTR,
    PARENT_DIR_CSTR, PROC_SELF_FD_CSTR, SLASH_ASCII, VFS_MAX_INO,
};

// The 64bit inode number for VFS is divided into two parts:
// 1. an 8-bit file-system index, to identify mounted backend file systems.
// 2. the left bits are reserved for backend file systems, and it's limited to VFS_MAX_INO.
const VFS_INDEX_SHIFT: u8 = 56;
const VFS_PSEUDO_FS_IDX: VfsIndex = 0;

type MountedFs = Arc<MountPointData>;
type ArcSuperBlock = ArcSwap<Vec<Option<MountedFs>>>;
type VfsEitherFs<'a> = Either<&'a PseudoFs, MountedFs>;

type VfsHandle = u64;
/// Vfs backend file system index
pub type VfsIndex = u8;

// VfsIndex is type of 'u8', so maximum 256 entries.
const MAX_VFS_INDEX: usize = 256;

/// Data struct to store inode number for the VFS filesystem.
#[derive(Clone, Copy, Eq, PartialEq, Hash, Debug)]
pub struct VfsInode(u64);

/// Vfs error definition
#[derive(Debug)]
pub enum VfsError {
    /// Operation not supported
    Unsupported,
    /// Mount backend filesystem
    Mount(Error),
    /// Restore mount backend filesystem
    RestoreMount(Error),
    /// Illegal inode index is used
    InodeIndex(String),
    /// Filesystem index related. For example, an index can't be allocated.
    FsIndex(Error),
    /// Error happened when walking path
    PathWalk(Error),
    /// Entry can't be found
    NotFound(String),
    /// File system can't ba initialized
    Initialize(String),
    /// Error serializing or deserializing the vfs state
    Persist(String),
}

impl fmt::Display for VfsError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        use self::VfsError::*;
        match self {
            Unsupported => write!(f, "Vfs operation not supported"),
            Mount(e) => write!(f, "Mount backend filesystem: {e}"),
            RestoreMount(e) => write!(f, "Restore mount backend filesystem: {e}"),
            InodeIndex(s) => write!(f, "Illegal inode index: {s}"),
            FsIndex(e) => write!(f, "Filesystem index error: {e}"),
            PathWalk(e) => write!(f, "Walking path error: {e}"),
            NotFound(s) => write!(f, "Entry can't be found: {s}"),
            Initialize(s) => write!(f, "File system can't be initialized: {s}"),
            Persist(e) => write!(f, "Error serializing: {e}"),
        }
    }
}

impl std::error::Error for VfsError {}

/// Vfs result
pub type VfsResult<T> = std::result::Result<T, VfsError>;

/// Remaps `value` from a source range beginning at `from_base` to a target
/// range beginning at `to_base`. Returns `value` unchanged if it falls
/// outside the source range.
#[inline]
fn remap_id(value: u32, from_base: u32, to_base: u32, range: u32) -> u32 {
    if value >= from_base && value - from_base < range {
        value - from_base + to_base
    } else {
        value
    }
}

// On ENOSYS the kernel stops sending some requests on the connection, so one mount without an
// operation would turn it off for every mount. For those requests Vfs gives the answer the
// kernel would give the caller after ENOSYS.

/// EOPNOTSUPP on Linux and FreeBSD, whose kernels answer it after ENOSYS from FALLOCATE and the
/// xattr requests. On macOS ENOTSUP is the errno for unsupported xattrs.
const UNSUPPORTED: i32 = libc::ENOTSUP;

/// Turns ENOSYS into `errno`.
fn errno_for_enosys<T>(result: Result<T>, errno: i32) -> Result<T> {
    match result {
        Err(e) if e.raw_os_error() == Some(libc::ENOSYS) => Err(Error::from_raw_os_error(errno)),
        result => result,
    }
}

/// Turns ENOSYS into success where that matches the caller-visible result.
fn ok_for_enosys(result: Result<()>) -> Result<()> {
    match result {
        Err(e) if e.raw_os_error() == Some(libc::ENOSYS) => Ok(()),
        result => result,
    }
}

fn access_result(result: Result<()>) -> Result<()> {
    if cfg!(target_os = "macos") {
        // macFUSE uses ENOSYS to fall back to checking the file's permissions itself.
        result
    } else {
        ok_for_enosys(result)
    }
}

impl VfsInode {
    fn new(fs_idx: VfsIndex, ino: u64) -> Self {
        assert_eq!(ino & !VFS_MAX_INO, 0);
        VfsInode(((fs_idx as u64) << VFS_INDEX_SHIFT) | ino)
    }

    fn is_pseudo_fs(&self) -> bool {
        (self.0 >> VFS_INDEX_SHIFT) as VfsIndex == VFS_PSEUDO_FS_IDX
    }

    fn fs_idx(&self) -> VfsIndex {
        (self.0 >> VFS_INDEX_SHIFT) as VfsIndex
    }

    fn ino(&self) -> u64 {
        self.0 & VFS_MAX_INO
    }
}

impl From<u64> for VfsInode {
    fn from(val: u64) -> Self {
        VfsInode(val)
    }
}

impl From<VfsInode> for u64 {
    fn from(val: VfsInode) -> Self {
        val.0
    }
}

#[derive(Debug, Clone)]
enum Either<A, B> {
    /// First branch of the type
    Left(A),
    /// Second branch of the type
    Right(B),
}
use Either::*;

struct MountPointData {
    fs: Arc<BackFileSystem>,
    fs_idx: VfsIndex,
    ino: u64,
    is_submount: bool,
    root_entry: Entry,
    generation: u64,
    id_mapping: Option<(u32, u32, u32)>,
    _path: String,
}

impl Deref for MountPointData {
    type Target = BackFileSystem;

    fn deref(&self) -> &Self::Target {
        self.fs.as_ref()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EntryLocation {
    Ordinary,
    SubmountBoundary,
    SubmountRootFromInside,
}

#[derive(Debug, Copy, Clone)]
/// vfs init options
pub struct VfsOptions {
    /// Make readdir/readdirplus request return zero dirent even if dir has children.
    pub no_readdir: bool,
    /// Reject requests which will change the file size, or allocate file
    /// blocks exceed file size.
    pub seal_size: bool,
    /// File system options passed in from client
    pub in_opts: FsOptions,
    /// File system options returned to client
    ///
    /// Add `FsOptions::PASSTHROUGH` for kernel passthrough. If the kernel offers it, init()
    /// sets `no_writeback` and clears `no_open` for all mounts, because passthrough needs open
    /// requests and no writeback cache.
    ///
    /// The default set leaves out `FsOptions::HAS_SYNCFS`, because once it is negotiated every
    /// `sync(2)` on the system waits for the server. Add it to have `syncfs(2)` reach the mounts.
    ///
    /// On a fresh connection, negotiate `FsOptions::SUBMOUNTS` to mark mount points below
    /// `/` with `ATTR_SUBMOUNT`, so each gets its own `st_dev`. Only virtio-fs offers this
    /// capability, since Linux 5.10. Live restore preserves the connection's reply policy.
    pub out_opts: FsOptions,
    /// Declaration of ID mapping, in the format (internal ID, external ID, range).
    /// For example, (0, 1, 65536) represents mapping the external UID/GID range of `1~65536`
    /// to the range of `0~65535` within the filesystem.
    pub id_mapping: (u32, u32, u32),

    /// Disable fuse open request handling. When enabled, fuse open
    /// requests are always replied with ENOSYS. init() turns this off
    /// again unless the kernel offered `FsOptions::ZERO_MESSAGE_OPEN`,
    /// so on macFUSE (which never offers it) open handling stays enabled.
    /// Negotiated kernel passthrough turns it off too, see `out_opts`.
    pub no_open: bool,
    /// Disable fuse opendir request handling. When enabled, fuse opendir
    /// requests are always replied with ENOSYS. init() turns this off
    /// again unless the kernel offered `FsOptions::ZERO_MESSAGE_OPENDIR`.
    pub no_opendir: bool,
    /// Disable fuse WRITEBACK_CACHE option so that kernel will not cache
    /// buffer writes. Negotiated kernel passthrough turns it on, see `out_opts`.
    pub no_writeback: bool,
    /// Enable fuse killpriv_v2 support. When enabled, fuse file system makes sure
    /// to remove security.capability xattr and setuid/setgid bits. See details in
    /// comments for HANDLE_KILLPRIV_V2
    pub killpriv_v2: bool,

    /// Permission bits of the directories `Vfs` makes up itself: its root while no file
    /// system is mounted at `/`, and the directories on the path to each mount point. `Vfs`
    /// ignores bits outside `0o7777`. It doesn't check the mode itself: the kernel does,
    /// under `default_permissions`. The default is `0o777`.
    pub pseudo_dir_mode: u32,
    /// Owner of those directories. The default is 0.
    pub pseudo_dir_uid: u32,
    /// Group of those directories. The default is 0.
    pub pseudo_dir_gid: u32,
}

impl VfsOptions {
    fn new() -> Self {
        VfsOptions::default()
    }
}

impl Default for VfsOptions {
    fn default() -> Self {
        // The capability set Vfs advertises is a genuine per-OS value: the
        // Linux set negotiates bits macFUSE never offers (and some of its
        // bit positions are taken by macFUSE-specific capabilities), so the
        // macOS set stays minimal. FreeBSD's in-kernel fusefs speaks the
        // Linux wire protocol, so it gets the Linux set; init() still
        // clamps the advertisement to what the kernel actually offered.
        #[cfg(any(target_os = "linux", target_os = "freebsd"))]
        let out_opts = FsOptions::ASYNC_READ
            | FsOptions::PARALLEL_DIROPS
            | FsOptions::BIG_WRITES
            | FsOptions::ASYNC_DIO
            | FsOptions::AUTO_INVAL_DATA
            | FsOptions::HAS_IOCTL_DIR
            | FsOptions::WRITEBACK_CACHE
            | FsOptions::ZERO_MESSAGE_OPEN
            | FsOptions::MAX_PAGES
            | FsOptions::ATOMIC_O_TRUNC
            | FsOptions::CACHE_SYMLINKS
            | FsOptions::DO_READDIRPLUS
            | FsOptions::READDIRPLUS_AUTO
            | FsOptions::EXPLICIT_INVAL_DATA
            | FsOptions::ZERO_MESSAGE_OPENDIR
            | FsOptions::HANDLE_KILLPRIV_V2
            | FsOptions::CREATE_SUPP_GROUP
            | FsOptions::DIRECT_IO_ALLOW_MMAP
            | FsOptions::HAS_EXPIRE_ONLY
            | FsOptions::PERFILE_DAX;
        #[cfg(target_os = "macos")]
        let out_opts = FsOptions::ASYNC_READ | FsOptions::BIG_WRITES | FsOptions::ATOMIC_O_TRUNC;
        VfsOptions {
            // The no_open/no_opendir desires are negotiated in init():
            // they survive only when the kernel offered the corresponding
            // capability, which macFUSE never does.
            no_open: true,
            no_opendir: true,
            no_writeback: false,
            no_readdir: false,
            seal_size: false,
            killpriv_v2: false,
            in_opts: FsOptions::empty(),
            out_opts,
            id_mapping: (0, 0, 0),
            pseudo_dir_mode: PSEUDOFS_DEFAULT_DIR_MODE,
            pseudo_dir_uid: 0,
            pseudo_dir_gid: 0,
        }
    }
}

/// A union fs that combines multiple backend file systems.
pub struct Vfs {
    next_super: AtomicU8,
    root: PseudoFs,
    // mountpoints maps from pseudo fs inode to mounted fs mountpoint data
    mountpoints: ArcSwap<HashMap<u64, MountedFs>>,
    // superblocks keeps track of all mounted file systems
    superblocks: ArcSuperBlock,
    // per-mount id_mapping, indexed by fs_idx (parallel to superblocks)
    mount_id_mappings: ArcSwap<Vec<Option<(u32, u32, u32)>>>,
    opts: ArcSwap<VfsOptions>,
    // Fresh INIT enables VFS submount handling. Old restored connections keep legacy replies.
    manage_submounts: AtomicBool,
    initialized: AtomicBool,
    lock: Mutex<()>,
    // Each mount's FUSE generation, by fs index. A reused index gets a new one, so the kernel
    // discards an inode it still holds from the index's previous file system
    // (`fuse_stale_inode()`) instead of serving its cached pages and attributes for the new one.
    generations: Vec<AtomicU32>,
    next_generation: AtomicU32,
    remove_pseudo_root: bool,
    id_mapping: Option<(u32, u32, u32)>,
}

impl Default for Vfs {
    fn default() -> Self {
        Self::new(VfsOptions::new())
    }
}

impl Vfs {
    /// Create a new vfs instance
    pub fn new(opts: VfsOptions) -> Self {
        Vfs {
            next_super: AtomicU8::new(VFS_PSEUDO_FS_IDX + 1),
            mountpoints: ArcSwap::new(Arc::new(HashMap::new())),
            superblocks: ArcSwap::new(Arc::new(vec![None; MAX_VFS_INDEX])),
            mount_id_mappings: ArcSwap::new(Arc::new(vec![None; MAX_VFS_INDEX])),
            root: PseudoFs::with_dir_attr(
                opts.pseudo_dir_mode,
                opts.pseudo_dir_uid,
                opts.pseudo_dir_gid,
            ),
            opts: ArcSwap::new(Arc::new(opts)),
            manage_submounts: AtomicBool::new(false),
            lock: Mutex::new(()),
            generations: (0..MAX_VFS_INDEX).map(|_| AtomicU32::new(0)).collect(),
            next_generation: AtomicU32::new(1),
            initialized: AtomicBool::new(false),
            remove_pseudo_root: false,
            id_mapping: match opts.id_mapping.2 {
                0 => None,
                _ => Some(opts.id_mapping),
            },
        }
    }

    /// mark remove pseudo root inode when umount
    pub fn set_remove_pseudo_root(&mut self) {
        self.remove_pseudo_root = true;
    }

    /// For sake of live-upgrade, only after negotiation is done, it's safe to persist
    /// state of vfs.
    pub fn initialized(&self) -> bool {
        self.initialized.load(Ordering::Acquire)
    }

    /// Get a snapshot of the current vfs options.
    pub fn options(&self) -> VfsOptions {
        *self.opts.load_full()
    }

    fn insert_mount_locked(
        &self,
        fs: BackFileSystem,
        entry: Entry,
        fs_idx: VfsIndex,
        path: &str,
    ) -> Result<()> {
        // The visibility of mountpoints and superblocks:
        // superblock should be committed first because it won't be accessed until
        // a lookup returns a cross mountpoint inode.
        let mut superblocks = self.superblocks.load().deref().deref().clone();
        let mut mountpoints = self.mountpoints.load().deref().deref().clone();
        let inode = self.root.mount(path)?;
        let real_root_ino = entry.inode;
        // Store the entry as the file system returned it, and only check that its inode fits.
        // mount_root_entry() converts it for each reply.
        self.convert_inode(fs_idx, real_root_ino)?;

        // Over mount would invalidate previous superblock inodes.
        if let Some(mnt) = mountpoints.get(&inode) {
            superblocks[mnt.fs_idx as usize] = None;
        }
        let mountpoint = Arc::new(MountPointData {
            fs: Arc::new(fs),
            fs_idx,
            ino: real_root_ino,
            is_submount: inode != ROOT_ID,
            root_entry: entry,
            // Entry replies may outlive the slot's ownership by this mount.
            generation: self.generation(fs_idx),
            id_mapping: self.get_effective_id_mapping(fs_idx),
            _path: path.to_string(),
        });
        superblocks[fs_idx as usize] = Some(mountpoint.clone());
        self.superblocks.store(Arc::new(superblocks));
        trace!("fs_idx {} inode {}", fs_idx, inode);
        mountpoints.insert(inode, mountpoint);
        self.mountpoints.store(Arc::new(mountpoints));

        Ok(())
    }

    /// Mount a backend file system to path
    pub fn mount(&self, fs: BackFileSystem, path: &str) -> VfsResult<VfsIndex> {
        self.mount_with_id_mapping(fs, path, None)
    }

    /// Mount a backend file system to path with a per-mount id_mapping.
    ///
    /// The `id_mapping` tuple is (internal_id, external_id, range), which
    /// overrides the global `VfsOptions::id_mapping` for this mount point.
    pub fn mount_with_id_mapping(
        &self,
        fs: BackFileSystem,
        path: &str,
        id_mapping: Option<(u32, u32, u32)>,
    ) -> VfsResult<VfsIndex> {
        let (entry, ino) = fs.mount().map_err(VfsError::Mount)?;
        if ino > VFS_MAX_INO {
            fs.destroy();
            return Err(VfsError::InodeIndex(format!(
                "Unsupported max inode number, requested {ino} supported {VFS_MAX_INO}"
            )));
        }

        // Serialize mount operations. Do not expect poisoned lock here.
        let _guard = self.lock.lock().unwrap();
        if self.initialized() {
            let opts = self.opts.load().deref().out_opts;
            fs.init(opts).map_err(|e| {
                VfsError::Initialize(format!("Can't initialize with opts {opts:?}, {e:?}"))
            })?;
        }
        let index = self.allocate_fs_idx().map_err(VfsError::FsIndex)?;
        // Store the per-mount id_mapping before insert_mount_locked() publishes the
        // mount, so that no reply about it goes out unmapped.
        if id_mapping.is_some() {
            let mut mappings = self.mount_id_mappings.load().deref().deref().clone();
            mappings[index as usize] = id_mapping;
            self.mount_id_mappings.store(Arc::new(mappings));
        }
        // `restore_mount` keeps the generation persisted for its index instead.
        self.generations[index as usize].store(self.new_generation(), Ordering::Release);
        self.insert_mount_locked(fs, entry, index, path)
            .map_err(VfsError::Mount)?;

        Ok(index)
    }

    /// Restore a backend file system to path
    #[cfg(feature = "persist")]
    pub fn restore_mount(&self, fs: BackFileSystem, fs_idx: VfsIndex, path: &str) -> Result<()> {
        let (entry, ino) = fs.mount()?;
        if ino > VFS_MAX_INO {
            return Err(Error::other(format!(
                "Unsupported max inode number, requested {} supported {}",
                ino, VFS_MAX_INO
            )));
        }

        let _guard = self.lock.lock().unwrap();
        self.insert_mount_locked(fs, entry, fs_idx, path)
    }

    /// Umount a backend file system at path
    pub fn umount(&self, path: &str) -> VfsResult<(u64, u64)> {
        // Serialize mount operations. Do not expect poisoned lock here.
        let _guard = self.lock.lock().unwrap();
        let inode = self
            .root
            .path_walk(path)
            .map_err(VfsError::PathWalk)?
            .ok_or_else(|| VfsError::NotFound(path.to_string()))?;
        let parent = self
            .root
            .get_parent_inode(inode)
            .ok_or(VfsError::NotFound(format!(
                "{}'s parent inode does not exist",
                inode
            )))?;
        let mut mountpoints = self.mountpoints.load().deref().deref().clone();
        let fs_idx = mountpoints
            .get(&inode)
            .cloned()
            .map(|x| {
                // Do not remove pseudofs inode. We keep all pseudofs inode so that
                // 1. they can be reused later on
                // 2. during live upgrade, it is easier reconstruct pseudofs inodes since
                //    we do not have to track pseudofs deletions
                // In order to make the hot upgrade of virtiofs easy, VFS will save pseudo
                // inodes when umount for easy recovery. However, in the fuse scenario, if
                // umount does not remove the pseudo inode, it will cause an invalid
                // directory to be seen on the host, which is not friendly to users. So add
                // this option to control this behavior.
                if self.remove_pseudo_root {
                    self.root.evict_inode(inode);
                }
                mountpoints.remove(&inode);
                self.mountpoints.store(Arc::new(mountpoints));
                x.fs_idx
            })
            .ok_or_else(|| {
                error!("{} is not a mount point.", path);
                VfsError::NotFound(path.to_string())
            })?;

        trace!("fs_idx {}", fs_idx);
        let mut superblocks = self.superblocks.load().deref().deref().clone();
        if let Some(fs) = superblocks[fs_idx as usize].take() {
            fs.destroy();
        }
        self.superblocks.store(Arc::new(superblocks));

        // Clear per-mount id_mapping for this slot.
        let mut mappings = self.mount_id_mappings.load().deref().deref().clone();
        mappings[fs_idx as usize] = None;
        self.mount_id_mappings.store(Arc::new(mappings));

        Ok((inode, parent))
    }

    /// Get the mounted backend file system and its fs_idx alongside the path if there's one.
    pub fn get_rootfs(&self, path: &str) -> VfsResult<Option<(Arc<BackFileSystem>, u8)>> {
        // Serialize mount operations. Do not expect poisoned lock here.
        let _guard = self.lock.lock().unwrap();
        let inode = match self.root.path_walk(path).map_err(VfsError::PathWalk)? {
            Some(i) => i,
            None => return Ok(None),
        };

        if let Some(mnt) = self.mountpoints.load().get(&inode) {
            Ok(Some((mnt.fs.clone(), mnt.fs_idx)))
        } else {
            // Pseudo fs dir inode exists, but that no backend is ever mounted
            // is a normal case.
            Ok(None)
        }
    }

    /// Get the root pseudo fs's reference in vfs
    pub fn get_root_pseudofs(&self) -> &PseudoFs {
        &self.root
    }

    // Inode converting rules:
    // 1. Pseudo fs inode is not hashed
    // 2. Index is always larger than 0 so that pseudo fs inodes are never affected
    //    and can be found directly
    // 3. Other inodes are hashed via (index << 56 | inode)
    fn convert_inode(&self, fs_idx: VfsIndex, inode: u64) -> Result<u64> {
        // Do not hash negative dentry
        if inode == 0 {
            return Ok(inode);
        }
        if inode > VFS_MAX_INO {
            return Err(Error::other(format!(
                "Inode number {inode} too large, max supported {VFS_MAX_INO}"
            )));
        }
        let ino: u64 = ((fs_idx as u64) << VFS_INDEX_SHIFT) | inode;
        trace!(
            "fuse: vfs fs_idx {} inode {} fuse ino {:#x}",
            fs_idx,
            inode,
            ino
        );
        Ok(ino)
    }

    /// Returns the per-mount id_mapping for `fs_idx`, falling back to the
    /// global `id_mapping` when no per-mount override is set (or when
    /// `fs_idx` refers to the pseudo filesystem).
    fn get_effective_id_mapping(&self, fs_idx: VfsIndex) -> Option<(u32, u32, u32)> {
        if let Some(m) = self
            .mount_id_mappings
            .load()
            .get(fs_idx as usize)
            .copied()
            .flatten()
        {
            return Some(m);
        }
        self.id_mapping
    }

    /// A generation for a new mount: nonzero, so it differs from the pseudo file system's and
    /// from snapshots that predate generations, and within the kernel's 32-bit `i_generation`.
    fn new_generation(&self) -> u32 {
        match self.next_generation.fetch_add(1, Ordering::Relaxed) {
            0 => self.next_generation.fetch_add(1, Ordering::Relaxed),
            generation => generation,
        }
    }

    /// The ordinary generation recorded for a slot. Read it when installing the mount, not
    /// when replying: the slot may have been reused while the request was running.
    fn generation(&self, fs_idx: VfsIndex) -> u64 {
        if fs_idx == VFS_PSEUDO_FS_IDX {
            0
        } else {
            u64::from(self.generations[fs_idx as usize].load(Ordering::Acquire))
        }
    }

    fn convert_entry(
        &self,
        fs_idx: VfsIndex,
        entry: &mut Entry,
        generation: u64,
        id_mapping: Option<(u32, u32, u32)>,
        location: EntryLocation,
    ) -> Result<Entry> {
        self.convert_inode(fs_idx, entry.inode).map(|ino| {
            entry.inode = ino;
            entry.attr.st_ino = ino;
            // A negative entry (inode 0) names no inode, so it carries no generation.
            entry.generation = if ino == 0 { 0 } else { generation };
            // If id_mapping is enabled, map the internal ID to the external ID.
            if let Some((internal_id, external_id, range)) = id_mapping {
                entry.attr.st_uid = remap_id(entry.attr.st_uid, internal_id, external_id, range);
                entry.attr.st_gid = remap_id(entry.attr.st_gid, internal_id, external_id, range);
            }
            self.submount_entry(entry, location);
            *entry
        })
    }

    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    fn submount_entry(&self, entry: &mut Entry, location: EntryLocation) {
        if location == EntryLocation::Ordinary && entry.attr_flags & ATTR_SUBMOUNT == 0 {
            return;
        }
        // A live connection from before VFS submount handling keeps the flags and generations
        // the old daemon sent, even if its INIT reply included SUBMOUNTS.
        if !self.manage_submounts.load(Ordering::Acquire) {
            return;
        }
        if !self.opts.load().out_opts.contains(FsOptions::SUBMOUNTS) {
            // Linux can act on the flag whenever it offers SUBMOUNTS, even without negotiation.
            entry.attr_flags &= !ATTR_SUBMOUNT;
            return;
        }

        // Linux installs both the automount point and its root with generation 0. An interior
        // reply naming that root must agree without marking another crossing.
        entry.generation = 0;
        match location {
            EntryLocation::SubmountBoundary => entry.attr_flags |= ATTR_SUBMOUNT,
            EntryLocation::SubmountRootFromInside => entry.attr_flags &= !ATTR_SUBMOUNT,
            EntryLocation::Ordinary => (),
        }
    }

    /// macFUSE has no submounts, and its `fuse_attr.flags` holds chflags(2) flags.
    #[cfg(target_os = "macos")]
    fn submount_entry(&self, _entry: &mut Entry, _location: EntryLocation) {}

    /// Convert the selected mount's root entry for a reply across its boundary.
    fn mount_root_entry(&self, mnt: &MountPointData) -> Result<Entry> {
        let mut entry = mnt.root_entry;
        let location = if mnt.is_submount {
            EntryLocation::SubmountBoundary
        } else {
            EntryLocation::Ordinary
        };
        self.convert_entry(
            mnt.fs_idx,
            &mut entry,
            mnt.generation,
            mnt.id_mapping,
            location,
        )
    }

    /// If id_mapping is enabled, remap the uid/gid in attributes.
    ///
    /// If `map_internal_to_external` is true, the IDs inside VFS will be mapped
    /// to external IDs.
    /// If `map_internal_to_external` is false, the external IDs will be mapped
    /// to VFS internal IDs.
    fn remap_attr_id(&self, fs_idx: VfsIndex, map_internal_to_external: bool, attr: &mut stat64) {
        self.remap_ids(
            fs_idx,
            map_internal_to_external,
            &mut attr.st_uid,
            &mut attr.st_gid,
        );
    }

    /// Like `remap_attr_id()`, for any uid/gid pair.
    fn remap_ids(
        &self,
        fs_idx: VfsIndex,
        map_internal_to_external: bool,
        uid: &mut u32,
        gid: &mut u32,
    ) {
        if let Some((internal_id, external_id, range)) = self.get_effective_id_mapping(fs_idx) {
            let (from_base, to_base) = if map_internal_to_external {
                (internal_id, external_id)
            } else {
                (external_id, internal_id)
            };
            *uid = remap_id(*uid, from_base, to_base, range);
            *gid = remap_id(*gid, from_base, to_base, range);
        }
    }

    /// Fix up attributes returned by a backend filesystem before they are
    /// passed back to the FUSE client: encode the full VFS inode into
    /// `st_ino` and remap internal IDs to external IDs.
    fn convert_attr(&self, idata: VfsInode, mut attr: stat64) -> stat64 {
        attr.st_ino = idata.into();
        self.remap_attr_id(idata.fs_idx(), true, &mut attr);
        attr
    }

    /// Like `convert_attr()`, for the attributes of `statx()`.
    fn convert_statx(&self, idata: VfsInode, mut sx: Statx) -> Statx {
        sx.ino = idata.into();
        self.remap_ids(idata.fs_idx(), true, &mut sx.uid, &mut sx.gid);
        sx
    }

    /// Convert an entry returned by a backend filesystem of the given mount
    /// so it can be passed back to the FUSE client.
    fn convert_backend_entry(&self, mnt: &MountPointData, mut entry: Entry) -> Result<Entry> {
        let location = if mnt.is_submount && entry.inode != 0 && entry.inode == mnt.ino {
            EntryLocation::SubmountRootFromInside
        } else {
            EntryLocation::Ordinary
        };
        self.convert_entry(
            mnt.fs_idx,
            &mut entry,
            mnt.generation,
            mnt.id_mapping,
            location,
        )
    }

    /// If a mapping is configured, remap the uid/gid in a request context
    /// from external IDs to internal IDs.
    fn remap_ctx_ids(&self, ctx: &mut Context, mapping: Option<(u32, u32, u32)>) -> Result<()> {
        if let Some((internal_id, external_id, range)) = mapping {
            // FUSE_INVALID_UIDGID stays invalid whatever the mapping.
            let remap = |id| match id {
                u32::MAX => id,
                id => remap_id(id, external_id, internal_id, range),
            };
            ctx.uid = remap(ctx.uid);
            ctx.gid = remap(ctx.gid);
            // Translate the supplementary group list with the same security
            // policy as remap_ctx_supp_gid(): groups outside the mapped range
            // have no host counterpart and are dropped rather than adopted
            // untranslated, and so is FUSE_INVALID_UIDGID.
            if let Some(groups) = ctx.supplementary_groups.as_mut() {
                groups.retain_mut(|gid| {
                    if *gid != u32::MAX && *gid >= external_id && *gid - external_id < range {
                        *gid = *gid - external_id + internal_id;
                        true
                    } else {
                        false
                    }
                });
            }
        }
        Ok(())
    }

    /// Remap `ctx.supp_gid` from the external (guest) namespace to the
    /// internal (host) namespace, using the id mapping of the filesystem
    /// that owns `fs_idx`.
    ///
    /// The FUSE_EXT_GROUPS extension is parsed by the server after the
    /// request-wide remap has already run (see `id_remap_with_nodeid()`),
    /// so the supplementary group must be translated separately at the
    /// create-family entry points, where the target mount is known.  A
    /// gid outside the mapped range, like FUSE_INVALID_UIDGID, has no
    /// legitimate host counterpart and is dropped: a guest must never be
    /// able to make the daemon adopt an arbitrary host supplementary group.
    fn remap_ctx_supp_gid(&self, ctx: &mut Context, fs_idx: VfsIndex) {
        if let (Some(gid), Some((internal_id, external_id, range))) =
            (ctx.supp_gid, self.get_effective_id_mapping(fs_idx))
        {
            ctx.supp_gid = if gid != u32::MAX && gid >= external_id && gid - external_id < range {
                Some(gid - external_id + internal_id)
            } else {
                None
            };
        }
    }

    /// A copy of `ctx` for a request that creates a node on the file system `fs_idx`, with its
    /// supplementary group remapped by `remap_ctx_supp_gid()`. The server parses the group after
    /// the request-wide id remap, so the create handlers remap it for their mount.
    fn ctx_for_mount(&self, ctx: &Context, fs_idx: VfsIndex) -> Context {
        let mut ctx = ctx.clone();
        self.remap_ctx_supp_gid(&mut ctx, fs_idx);
        ctx
    }

    fn allocate_fs_idx(&self) -> Result<VfsIndex> {
        let superblocks = self.superblocks.load().deref().deref().clone();
        let start = self.next_super.load(Ordering::SeqCst);
        let mut found = false;

        loop {
            let index = self.next_super.fetch_add(1, Ordering::Relaxed);
            if index == start {
                if found {
                    // There's no available file system index
                    break;
                } else {
                    found = true;
                }
            }

            if index == VFS_PSEUDO_FS_IDX {
                // Skip the pseudo fs index
                continue;
            }
            if (index as usize) < superblocks.len() && superblocks[index as usize].is_some() {
                // Skip if it's allocated
                continue;
            } else {
                return Ok(index);
            }
        }

        Err(Error::other("vfs maximum mountpoints reached"))
    }

    fn get_fs_by_idx(&self, fs_idx: VfsIndex) -> Result<MountedFs> {
        let superblocks = self.superblocks.load();

        if let Some(fs) = &superblocks[fs_idx as usize] {
            return Ok(fs.clone());
        }

        Err(Error::from_raw_os_error(libc::ENOENT))
    }

    fn get_real_rootfs(&self, inode: VfsInode) -> Result<(VfsEitherFs<'_>, VfsInode)> {
        if inode.is_pseudo_fs() {
            // ROOT_ID is special, we need to check if we have a mountpoint on the vfs root
            if inode.ino() == ROOT_ID {
                if let Some(mnt) = self.mountpoints.load().get(&inode.ino()) {
                    // An overmount can retire the slot before replacing the mountpoint record.
                    let fs = self.get_fs_by_idx(mnt.fs_idx)?;
                    if !Arc::ptr_eq(&fs, mnt) {
                        return Err(Error::from_raw_os_error(libc::ENOENT));
                    }
                    return Ok((Right(fs), VfsInode::new(mnt.fs_idx, mnt.ino)));
                }
            }
            Ok((Left(&self.root), inode))
        } else {
            let fs = self.get_fs_by_idx(inode.fs_idx())?;
            Ok((Right(fs), inode))
        }
    }

    /// Like `get_real_rootfs()` for two inodes of one request, which have to be on the same file
    /// system. Fails with EXDEV if they aren't, like rename(2) and link(2) across file systems.
    /// mv copies the file on EXDEV.
    fn get_real_rootfs_pair(
        &self,
        a: VfsInode,
        b: VfsInode,
    ) -> Result<(VfsEitherFs<'_>, VfsInode, VfsInode)> {
        let (root, idata_a) = self.get_real_rootfs(a)?;
        let (_, idata_b) = self.get_real_rootfs(b)?;

        if idata_a.fs_idx() != idata_b.fs_idx() {
            return Err(Error::from_raw_os_error(libc::EXDEV));
        }
        Ok((root, idata_a, idata_b))
    }

    fn lookup_pseudo(
        &self,
        fs: &PseudoFs,
        idata: VfsInode,
        ctx: &Context,
        name: &CStr,
    ) -> Result<Entry> {
        trace!("lookup pseudo ino {} name {:?}", idata.ino(), name);
        let mut entry = fs.lookup(ctx, idata.ino(), name)?;

        match self.mountpoints.load().get(&entry.inode) {
            Some(mnt) => {
                // cross mountpoint, return mount root entry
                entry = self.mount_root_entry(mnt)?;
                trace!(
                    "vfs lookup cross mountpoint, return new mount fs_idx {} inode 0x{:x} fuse inode 0x{:x}, attr inode 0x{:x}",
                    mnt.fs_idx,
                    mnt.ino,
                    entry.inode,
                    entry.attr.st_ino,
                );
                Ok(entry)
            }
            None => self.convert_entry(
                idata.fs_idx(),
                &mut entry,
                0,
                self.get_effective_id_mapping(idata.fs_idx()),
                EntryLocation::Ordinary,
            ),
        }
    }

    /// Lists the pseudo fs directory `idata`. A mountpoint lists as the root of the file system
    /// mounted on it.
    #[allow(clippy::too_many_arguments)]
    fn readdir_pseudo(
        &self,
        fs: &PseudoFs,
        idata: VfsInode,
        ctx: &Context,
        handle: u64,
        size: u32,
        offset: u64,
        add_entry: &mut dyn FnMut(DirEntry) -> Result<usize>,
    ) -> Result<()> {
        fs.readdir(
            ctx,
            idata.ino(),
            handle,
            size,
            offset,
            &mut |mut dir_entry| {
                match self.mountpoints.load().get(&dir_entry.ino) {
                    // cross mountpoint, return mount root entry
                    Some(mnt) => {
                        dir_entry.ino = self.convert_inode(mnt.fs_idx, mnt.ino)?;
                    }
                    None => {
                        dir_entry.ino = self.convert_inode(idata.fs_idx(), dir_entry.ino)?;
                    }
                }
                add_entry(dir_entry)
            },
        )
    }

    /// Like `readdir_pseudo()`, and also passes the `Entry` of each directory entry.
    #[allow(clippy::too_many_arguments)]
    fn readdirplus_pseudo(
        &self,
        fs: &PseudoFs,
        idata: VfsInode,
        ctx: &Context,
        handle: u64,
        size: u32,
        offset: u64,
        add_entry: &mut dyn FnMut(DirEntry, Entry) -> Result<usize>,
    ) -> Result<()> {
        fs.readdirplus(
            ctx,
            idata.ino(),
            handle,
            size,
            offset,
            &mut |mut dir_entry, mut entry| {
                match self.mountpoints.load().get(&dir_entry.ino) {
                    Some(mnt) => {
                        // cross mountpoint, return mount root entry
                        entry = self.mount_root_entry(mnt)?;
                        dir_entry.ino = entry.inode;
                    }
                    None => {
                        dir_entry.ino = self.convert_inode(idata.fs_idx(), dir_entry.ino)?;
                        entry.inode = dir_entry.ino;
                    }
                }
                entry.attr.st_ino = entry.inode;
                add_entry(dir_entry, entry)
            },
        )
    }
}

/// Sava and restore Vfs state.
#[cfg(feature = "persist")]
pub mod persist {
    use std::{
        ops::Deref,
        sync::{atomic::Ordering, Arc},
    };

    use dbs_snapshot::Snapshot;
    use versionize::{VersionMap, Versionize, VersionizeResult};
    use versionize_derive::Versionize;

    use fuse_backend_core::api::filesystem::FsOptions;

    use crate::pseudo_fs::persist::PseudoFsState;
    use crate::{Vfs, VfsError, VfsOptions, VfsResult};

    /// Serializable form of a per-mount id_mapping entry.
    #[derive(Versionize, Debug, Default, Clone, Copy)]
    struct IdMappingState {
        internal_id: u32,
        external_id: u32,
        range: u32,
    }

    /// VfsState stores the state of the VFS.
    ///
    /// Version 2 adds `mount_id_mappings` for per-mount id_mapping persistence.
    /// Version 1 snapshots are still loadable; missing mappings default to `None`.
    /// Version 3 adds each mount's FUSE generation, so a restored mount replies with the
    /// generation the kernel already holds for its inodes. Older snapshots restore every
    /// mount with generation 0, which is what their daemons replied with.
    /// Version 4 records whether VFS applies submount handling to replies. Older snapshots
    /// keep legacy replies regardless of the negotiated capabilities.
    #[derive(Versionize, Debug)]
    struct VfsState {
        /// Vfs options
        options: VfsOptionsState,
        /// Vfs root
        root: Vec<u8>,
        /// next super block index
        next_super: u8,
        /// per-mount id_mappings (version >= 2)
        #[version(start = 2, default_fn = "default_mount_id_mappings")]
        mount_id_mappings: Vec<Option<IdMappingState>>,
        /// per-mount FUSE generations, by fs index (version >= 3)
        #[version(start = 3, default_fn = "default_generations")]
        generations: Vec<u32>,
        /// the generation of the next mount (version >= 3)
        #[version(start = 3, default_fn = "default_next_generation")]
        next_generation: u32,
        /// Apply VFS submount handling (version >= 4; defaults to false for older snapshots).
        #[version(start = 4)]
        manage_submounts: bool,
    }

    impl VfsState {
        fn default_mount_id_mappings(_source_version: u16) -> Vec<Option<IdMappingState>> {
            vec![None; super::MAX_VFS_INDEX]
        }
        fn default_generations(_source_version: u16) -> Vec<u32> {
            vec![0; super::MAX_VFS_INDEX]
        }
        fn default_next_generation(_source_version: u16) -> u32 {
            1
        }
    }

    #[derive(Versionize, Debug, Default)]
    struct VfsOptionsState {
        in_opts: u64,
        out_opts: u64,
        no_readdir: bool,
        seal_size: bool,
        id_mapping_internal: u32,
        id_mapping_external: u32,
        id_mapping_range: u32,

        no_open: bool,
        no_opendir: bool,
        no_writeback: bool,
        killpriv_v2: bool,
    }

    impl VfsOptions {
        fn save(&self) -> VfsOptionsState {
            VfsOptionsState {
                in_opts: self.in_opts.bits(),
                out_opts: self.out_opts.bits(),
                no_readdir: self.no_readdir,
                seal_size: self.seal_size,
                id_mapping_internal: self.id_mapping.0,
                id_mapping_external: self.id_mapping.1,
                id_mapping_range: self.id_mapping.2,

                no_open: self.no_open,
                no_opendir: self.no_opendir,
                no_writeback: self.no_writeback,
                killpriv_v2: self.killpriv_v2,
            }
        }

        // The snapshot doesn't hold the pseudo directory attributes. Keep those of `current`,
        // which the pseudo fs was built with.
        fn restore(state: &VfsOptionsState, current: &VfsOptions) -> VfsResult<VfsOptions> {
            Ok(VfsOptions {
                in_opts: FsOptions::from_bits(state.in_opts).ok_or(VfsError::Persist(
                    "Failed to restore VfsOptions.in_opts".to_owned(),
                ))?,
                out_opts: FsOptions::from_bits(state.out_opts).ok_or(VfsError::Persist(
                    "Failed to restore VfsOptions.out_opts".to_owned(),
                ))?,
                no_readdir: state.no_readdir,
                seal_size: state.seal_size,
                id_mapping: (
                    state.id_mapping_internal,
                    state.id_mapping_external,
                    state.id_mapping_range,
                ),

                no_open: state.no_open,
                no_opendir: state.no_opendir,
                no_writeback: state.no_writeback,
                killpriv_v2: state.killpriv_v2,
                pseudo_dir_mode: current.pseudo_dir_mode,
                pseudo_dir_uid: current.pseudo_dir_uid,
                pseudo_dir_gid: current.pseudo_dir_gid,
            })
        }
    }

    impl Vfs {
        fn get_version_map() -> versionize::VersionMap {
            let mut version_map = VersionMap::new();
            version_map
                .set_type_version(VfsState::type_id(), 1)
                .set_type_version(PseudoFsState::type_id(), 1)
                .set_type_version(VfsOptionsState::type_id(), 1);
            // Root version 2: VfsState gains per-mount id_mapping persistence.
            version_map
                .new_version()
                .set_type_version(VfsState::type_id(), 2);
            // Root version 3: VfsState gains per-mount FUSE generations.
            version_map
                .new_version()
                .set_type_version(VfsState::type_id(), 3);
            // Root version 4: VfsState records the submount reply policy.
            version_map
                .new_version()
                .set_type_version(VfsState::type_id(), 4);

            // more versions for the future

            version_map
        }

        /// Saves part of the Vfs metadata into a byte array.
        /// The upper layer caller can use this method to save
        /// and transfer metadata for the reloading in the future.
        ///
        /// Note! This function does not save the information
        /// of the Backend FileSystem mounted by VFS,
        /// which means that when the caller restores VFS,
        /// in addition to restoring the information in the byte array
        /// returned by this function,
        /// it also needs to manually remount each Backend FileSystem
        /// according to the Index obtained from the previous mount,
        /// the method `restore_mount` may be help to do this.
        ///
        /// # Example
        ///
        /// The following example shows how the function is used in conjunction with
        /// `restore_from_bytes` to implement the serialization and deserialization
        /// of VFS, using a minimal in-memory backend filesystem.
        ///
        /// ```
        /// use std::any::Any;
        /// use std::io;
        ///
        /// use fuse_backend_core::api::filesystem::{BackendFileSystem, Entry, FileSystem};
        /// use fuse_backend_vfs::{Vfs, VfsIndex, VfsOptions};
        /// # #[cfg(feature = "async-io")]
        /// # use fuse_backend_core::api::filesystem::AsyncFileSystem;
        ///
        /// // A minimal backend filesystem, only `mount()` is really needed here.
        /// struct MockFs;
        ///
        /// impl FileSystem for MockFs {
        ///     type Inode = u64;
        ///     type Handle = u64;
        /// }
        ///
        /// // With the `async-io` feature the backend must also implement
        /// // `AsyncFileSystem`, whose methods default to the sync ones.
        /// # #[cfg(feature = "async-io")]
        /// impl AsyncFileSystem for MockFs {}
        ///
        /// impl BackendFileSystem for MockFs {
        ///     fn mount(&self) -> io::Result<(Entry, u64)> {
        ///         Ok((Entry { inode: 1, ..Default::default() }, 1))
        ///     }
        ///
        ///     fn as_any(&self) -> &dyn Any {
        ///         self
        ///     }
        /// }
        ///
        /// // create new vfs
        /// let vfs = &Vfs::new(VfsOptions::default());
        /// let paths = vec!["/a", "/a/b", "/a/b/c", "/b", "/b/a/c", "/d"];
        /// // record the backend fs and their VfsIndexes
        /// let backend_fs_list: Vec<(&str, VfsIndex)> = paths
        ///     .iter()
        ///     .map(|path| {
        ///         let idx = vfs.mount(Box::new(MockFs), path).unwrap();
        ///
        ///         (path.to_owned(), idx)
        ///     })
        ///     .collect();
        ///
        /// // save the vfs state
        /// let mut buf = vfs.save_to_bytes().unwrap();
        ///
        /// // restore the vfs state
        /// let restored_vfs = &Vfs::new(VfsOptions::default());
        /// restored_vfs.restore_from_bytes(&mut buf).unwrap();
        ///
        /// // mount the backend fs
        /// backend_fs_list.into_iter().for_each(|(path, idx)| {
        ///     vfs.restore_mount(Box::new(MockFs), idx, path).unwrap();
        /// });
        /// ```
        pub fn save_to_bytes(&self) -> VfsResult<Vec<u8>> {
            let root_state = self
                .root
                .save_to_bytes()
                .map_err(|e| VfsError::Persist(format!("Failed to save Vfs root: {:?}", e)))?;
            let mappings = self.mount_id_mappings.load();
            let mount_id_mappings: Vec<Option<IdMappingState>> = mappings
                .iter()
                .map(|m| {
                    m.map(|(i, e, r)| IdMappingState {
                        internal_id: i,
                        external_id: e,
                        range: r,
                    })
                })
                .collect();
            let vfs_state = VfsState {
                options: self.opts.load().deref().deref().save(),
                root: root_state,
                next_super: self.next_super.load(Ordering::SeqCst),
                mount_id_mappings,
                generations: self
                    .generations
                    .iter()
                    .map(|g| g.load(Ordering::Acquire))
                    .collect(),
                next_generation: self.next_generation.load(Ordering::Relaxed),
                manage_submounts: self.manage_submounts.load(Ordering::Acquire),
            };

            let vm = Vfs::get_version_map();
            let target_version = vm.latest_version();
            let mut s = Snapshot::new(vm, target_version);
            let mut buf = Vec::new();
            s.save(&mut buf, &vfs_state).map_err(|e| {
                VfsError::Persist(format!("Failed to save Vfs using snapshot: {:?}", e))
            })?;

            Ok(buf)
        }

        /// Restores part of the Vfs metadata from a byte array.
        /// For more information, see the example of `save_to_bytes`.
        pub fn restore_from_bytes(&self, buf: &mut Vec<u8>) -> VfsResult<()> {
            let mut state: VfsState =
                Snapshot::load(&mut buf.as_slice(), buf.len(), Vfs::get_version_map())
                    .map_err(|e| {
                        VfsError::Persist(format!("Failed to load Vfs using snapshot: {:?}", e))
                    })?
                    .0;
            let opts = VfsOptions::restore(&state.options, &self.opts.load())?;
            self.manage_submounts
                .store(state.manage_submounts, Ordering::Release);
            self.initialized
                .store(!opts.in_opts.is_empty(), Ordering::Release);
            self.opts.store(Arc::new(opts));

            self.next_super.store(state.next_super, Ordering::SeqCst);

            // Restore per-mount id_mappings
            let mount_id_mappings: Vec<Option<(u32, u32, u32)>> = state
                .mount_id_mappings
                .iter()
                .map(|m| m.map(|s| (s.internal_id, s.external_id, s.range)))
                .collect();
            self.mount_id_mappings.store(Arc::new(mount_id_mappings));

            if state.generations.len() != self.generations.len() {
                return Err(VfsError::Persist(format!(
                    "Vfs snapshot has {} generations, expected {}",
                    state.generations.len(),
                    self.generations.len()
                )));
            }
            for (generation, saved) in self.generations.iter().zip(&state.generations) {
                generation.store(*saved, Ordering::Release);
            }
            self.next_generation
                .store(state.next_generation, Ordering::Relaxed);

            self.root
                .restore_from_bytes(&mut state.root)
                .map_err(|e| VfsError::Persist(format!("Failed to restore Vfs root: {:?}", e)))?;

            Ok(())
        }
    }

    mod test {

        // This test is to make sure that VfsState can be serialized and deserialized
        #[test]
        fn test_vfs_save_restore_simple() {
            use crate::{Vfs, VfsOptions};

            // create new vfs
            let vfs = &Vfs::new(VfsOptions::default());

            // save the vfs state using Snapshot
            let mut buf = vfs.save_to_bytes().unwrap();

            // restore the vfs state
            let vfs = &Vfs::new(VfsOptions::default());
            vfs.restore_from_bytes(&mut buf).unwrap();
            assert_eq!(vfs.next_super.load(std::sync::atomic::Ordering::SeqCst), 1);
        }

        // The snapshot leaves the pseudo directory attributes out, so a restored Vfs keeps
        // the ones it was created with.
        #[test]
        fn test_vfs_save_restore_keeps_pseudo_dir_attr() {
            use crate::{Vfs, VfsOptions};

            let vfs = &Vfs::new(VfsOptions {
                pseudo_dir_mode: 0o700,
                ..Default::default()
            });
            let mut buf = vfs.save_to_bytes().unwrap();

            let restored_vfs = &Vfs::new(VfsOptions {
                pseudo_dir_mode: 0o750,
                pseudo_dir_uid: 1000,
                ..Default::default()
            });
            restored_vfs.restore_from_bytes(&mut buf).unwrap();
            let opts = restored_vfs.options();
            assert_eq!((opts.pseudo_dir_mode, opts.pseudo_dir_uid), (0o750, 1000));
        }

        // Note: the save/restore tests with real `PassthroughFs` backends
        // live in the umbrella crate's `tests/driver_tests.rs`, since they
        // depend on a filesystem driver and the public crate API only.

        // Per-mount id_mappings must survive a save/restore roundtrip so that
        // `restore_mount` does not need the mapping passed in again.
        #[test]
        fn test_vfs_save_restore_mount_id_mappings() {
            use crate::tests::{FakeFileSystemOne, FakeFileSystemTwo};
            use crate::{Vfs, VfsOptions};
            use fuse_backend_core::abi::fuse_abi::ROOT_ID;
            use fuse_backend_core::api::filesystem::{Context, FileSystem};
            use std::ffi::CString;

            let vfs = &Vfs::new(VfsOptions::default());
            let idx1 = vfs
                .mount_with_id_mapping(
                    Box::new(FakeFileSystemOne {}),
                    "/a",
                    Some((0, 100000, 65536)),
                )
                .unwrap();
            let idx2 = vfs
                .mount_with_id_mapping(Box::new(FakeFileSystemTwo {}), "/b", None)
                .unwrap();

            let mut buf = vfs.save_to_bytes().unwrap();

            let restored_vfs = &Vfs::new(VfsOptions::default());
            restored_vfs.restore_from_bytes(&mut buf).unwrap();

            assert_eq!(
                restored_vfs.get_effective_id_mapping(idx1),
                Some((0, 100000, 65536))
            );
            // No per-mount mapping and no global mapping -> remapping disabled.
            assert_eq!(restored_vfs.get_effective_id_mapping(idx2), None);

            restored_vfs
                .restore_mount(Box::new(FakeFileSystemOne {}), idx1, "/a")
                .unwrap();
            restored_vfs
                .restore_mount(Box::new(FakeFileSystemTwo {}), idx2, "/b")
                .unwrap();
            for (name, owner) in [("a", 100000), ("b", 0)] {
                let name = CString::new(name).unwrap();
                let entry = restored_vfs
                    .lookup(&Context::new(), ROOT_ID.into(), &name)
                    .unwrap();
                assert_eq!((entry.attr.st_uid, entry.attr.st_gid), (owner, owner));
            }
        }

        // After a live upgrade the kernel still holds the old daemon's inodes. A restored mount
        // must reply with the generation they carry, or every one of them goes stale.
        #[test]
        fn test_vfs_save_restore_keeps_generations() {
            use crate::tests::{FakeFileSystemOne, FakeFileSystemTwo};
            use crate::{Vfs, VfsOptions};
            use fuse_backend_core::abi::fuse_abi::ROOT_ID;
            use fuse_backend_core::api::filesystem::{Context, FileSystem};
            use std::ffi::CString;

            let vfs = &Vfs::new(VfsOptions::default());
            let idx1 = vfs.mount(Box::new(FakeFileSystemOne {}), "/a").unwrap();
            let idx2 = vfs.mount(Box::new(FakeFileSystemTwo {}), "/b").unwrap();
            let mut buf = vfs.save_to_bytes().unwrap();

            let restored_vfs = &Vfs::new(VfsOptions::default());
            restored_vfs.restore_from_bytes(&mut buf).unwrap();
            restored_vfs
                .restore_mount(Box::new(FakeFileSystemOne {}), idx1, "/a")
                .unwrap();
            restored_vfs
                .restore_mount(Box::new(FakeFileSystemTwo {}), idx2, "/b")
                .unwrap();
            let ctx = Context::new();
            let root = |vfs: &Vfs, name: &str| {
                vfs.lookup(&ctx, ROOT_ID.into(), CString::new(name).unwrap().as_c_str())
                    .unwrap()
            };
            for name in ["a", "b"] {
                let (before, after) = (root(vfs, name), root(restored_vfs, name));
                assert_eq!(after.inode, before.inode);
                assert_ne!(before.generation, 0);
                assert_eq!(after.generation, before.generation, "/{name}");
            }

            // A mount after the restore still gets a generation no earlier mount had.
            let idx3 = restored_vfs
                .mount(Box::new(FakeFileSystemOne {}), "/c")
                .unwrap();
            let generation = restored_vfs.generation(idx3);
            assert_ne!(generation, vfs.generation(idx1));
            assert_ne!(generation, vfs.generation(idx2));
        }

        #[cfg(any(target_os = "linux", target_os = "freebsd"))]
        #[test]
        fn test_vfs_restore_preserves_submount_reply_policy() {
            use super::{Snapshot, VfsState};
            use crate::tests::ExportFs;
            use crate::{Vfs, VfsOptions};
            use fuse_backend_core::abi::fuse_abi::{
                FsOptions, ATTR_SUBMOUNT, FUSE_ATTR_DAX, ROOT_ID,
            };
            use fuse_backend_core::api::filesystem::{Context, FileSystem};
            use std::ffi::CString;

            let options = VfsOptions {
                out_opts: FsOptions::SUBMOUNTS | FsOptions::EXPORT_SUPPORT,
                ..Default::default()
            };
            let vfs = Vfs::new(options);
            let idx = vfs.mount(Box::new(ExportFs::default()), "/x").unwrap();
            assert_eq!(vfs.init(options.out_opts).unwrap(), options.out_opts);
            let generation = vfs.generation(idx);
            assert_ne!(generation, 0);

            let mut current = vfs.save_to_bytes().unwrap();
            let (state, _): (VfsState, _) = Snapshot::load(
                &mut current.as_slice(),
                current.len(),
                Vfs::get_version_map(),
            )
            .unwrap();
            // Version 3 can record negotiated SUBMOUNTS but cannot record VFS reply behavior.
            let mut legacy = Vec::new();
            Snapshot::new(Vfs::get_version_map(), 3)
                .save(&mut legacy, &state)
                .unwrap();

            let restore = |buf: &mut Vec<u8>| {
                let restored = Vfs::default();
                restored.restore_from_bytes(buf).unwrap();
                assert_eq!(restored.options().out_opts, options.out_opts);
                restored
                    .restore_mount(Box::new(ExportFs::default()), idx, "/x")
                    .unwrap();
                restored
            };
            let ctx = Context::new();
            let lookup = |vfs: &Vfs, parent, name| {
                vfs.lookup(&ctx, parent, &CString::new(name).unwrap())
                    .unwrap()
            };
            for (snapshot, synthetic) in [(&mut legacy, false), (&mut current, true)] {
                let restored = restore(snapshot);
                // Re-saving a legacy connection must not activate the new policy either.
                let round_trip = restore(&mut restored.save_to_bytes().unwrap());
                let expected_generation = if synthetic { 0 } else { generation };
                for vfs in [&restored, &round_trip] {
                    let root = lookup(vfs, ROOT_ID.into(), "x");
                    let expected_flags = if synthetic { ATTR_SUBMOUNT } else { 0 };
                    assert_eq!(root.generation, expected_generation);
                    assert_eq!(root.attr_flags, expected_flags);

                    let child = lookup(vfs, root.inode.into(), "child");
                    let parent = lookup(vfs, child.inode.into(), "..");
                    assert_eq!(parent.inode, root.inode);
                    assert_eq!(parent.generation, expected_generation);
                    assert_eq!(parent.attr_flags, FUSE_ATTR_DAX);

                    // The old daemon passed backend-supplied flags through unchanged.
                    let dot = lookup(vfs, root.inode.into(), ".");
                    let dot_flags = FUSE_ATTR_DAX | if synthetic { 0 } else { ATTR_SUBMOUNT };
                    assert_eq!(
                        (dot.generation, dot.attr_flags),
                        (expected_generation, dot_flags)
                    );
                }
            }
        }

        // Snapshots written by the old (root version 1) format, which has no
        // mount_id_mappings, must still load: mappings default to `None`.
        #[test]
        fn test_vfs_restore_v1_snapshot_defaults_mappings_to_none() {
            use super::{
                Deref, Ordering, PseudoFsState, Snapshot, VersionMap, Versionize, VfsOptionsState,
                VfsState,
            };
            use crate::tests::FakeFileSystemOne;
            use crate::{Vfs, VfsOptions};
            use fuse_backend_core::abi::fuse_abi::ROOT_ID;
            use fuse_backend_core::api::filesystem::{Context, FileSystem};
            use std::ffi::CString;

            let vfs = &Vfs::new(VfsOptions::default());
            let idx = vfs
                .mount_with_id_mapping(
                    Box::new(FakeFileSystemOne {}),
                    "/a",
                    Some((0, 100000, 65536)),
                )
                .unwrap();

            // Serialize with a root version 1 snapshot, like the old binary did:
            // mount_id_mappings is not written at this version.
            let root_state = vfs.root.save_to_bytes().unwrap();
            let vfs_state = VfsState {
                options: vfs.opts.load().deref().deref().save(),
                root: root_state,
                next_super: vfs.next_super.load(Ordering::SeqCst),
                mount_id_mappings: Vec::new(),
                generations: Vec::new(),
                next_generation: 0,
                manage_submounts: false,
            };
            let mut vm = VersionMap::new();
            vm.set_type_version(VfsState::type_id(), 1)
                .set_type_version(PseudoFsState::type_id(), 1)
                .set_type_version(VfsOptionsState::type_id(), 1);
            let mut snapshot = Snapshot::new(vm, 1);
            let mut buf = Vec::new();
            snapshot.save(&mut buf, &vfs_state).unwrap();

            // Restore with the current (v2-aware) implementation.
            let restored_vfs = &Vfs::new(VfsOptions::default());
            restored_vfs.restore_from_bytes(&mut buf).unwrap();

            // The per-mount mapping recorded before saving is gone; remapping
            // falls back to the (disabled) global id_mapping.
            assert_eq!(restored_vfs.get_effective_id_mapping(idx), None);

            // The old daemon replied with generation 0, so a restored mount keeps replying with it.
            restored_vfs
                .restore_mount(Box::new(FakeFileSystemOne {}), idx, "/a")
                .unwrap();
            let ctx = Context::new();
            let root = restored_vfs
                .lookup(&ctx, ROOT_ID.into(), CString::new("a").unwrap().as_c_str())
                .unwrap();
            assert_ne!(root.inode, 0);
            assert_eq!(root.generation, 0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Vfs;
    use std::any::Any;
    use std::ffi::CString;
    use std::io::{Error, ErrorKind};

    pub(crate) struct FakeFileSystemOne {}
    impl FileSystem for FakeFileSystemOne {
        type Inode = u64;
        type Handle = u64;
        fn lookup(&self, _: &Context, _: Self::Inode, _: &CStr) -> Result<Entry> {
            Ok(Entry::default())
        }
        fn getattr(
            &self,
            _ctx: &Context,
            _inode: Self::Inode,
            _handle: Option<Self::Handle>,
        ) -> Result<(stat64, Duration)> {
            let mut attr = Attr {
                ..Default::default()
            };
            attr.ino = 1;
            Ok((attr.into(), Duration::from_secs(1)))
        }
        // Returns the inode and the kernel handle it gets.
        fn poll(
            &self,
            _ctx: &Context,
            inode: Self::Inode,
            _handle: Self::Handle,
            khandle: Self::Handle,
            _flags: u32,
            _events: u32,
        ) -> Result<u32> {
            Ok((inode << 16 | khandle) as u32)
        }
    }

    pub(crate) struct FakeFileSystemTwo {}
    impl FileSystem for FakeFileSystemTwo {
        type Inode = u64;
        type Handle = u64;
        fn lookup(&self, _: &Context, _: Self::Inode, _: &CStr) -> Result<Entry> {
            Ok(Entry {
                inode: 1,
                ..Default::default()
            })
        }
        fn statx(
            &self,
            _: &Context,
            inode: Self::Inode,
            _: Option<Self::Handle>,
            _: u32,
            mask: u32,
        ) -> Result<(Statx, Duration)> {
            let sx = Statx {
                mask,
                ino: inode,
                btime: SxTime {
                    tv_sec: 42,
                    ..Default::default()
                },
                ..Default::default()
            };
            Ok((sx, Duration::from_secs(1)))
        }
        fn tmpfile(
            &self,
            _: &Context,
            _: Self::Inode,
            _: CreateIn,
        ) -> Result<(Entry, Option<u64>, OpenOptions, Option<u32>)> {
            let entry = Entry {
                inode: 5,
                ..Default::default()
            };
            Ok((entry, Some(9), OpenOptions::empty(), None))
        }
    }

    #[cfg(feature = "async-io")]
    mod async_io {
        use super::*;

        impl AsyncFileSystem for FakeFileSystemOne {}

        impl BackendFileSystem for FakeFileSystemOne {
            fn mount(&self) -> Result<(Entry, u64)> {
                Ok((
                    Entry {
                        inode: 1,
                        ..Default::default()
                    },
                    0,
                ))
            }

            fn as_any(&self) -> &dyn Any {
                self
            }
        }

        impl AsyncFileSystem for FakeFileSystemTwo {}

        impl BackendFileSystem for FakeFileSystemTwo {
            fn mount(&self) -> Result<(Entry, u64)> {
                Ok((
                    Entry {
                        inode: 1,
                        ..Default::default()
                    },
                    0,
                ))
            }
            fn as_any(&self) -> &dyn Any {
                self
            }
        }
    }

    #[cfg(not(feature = "async-io"))]
    impl BackendFileSystem for FakeFileSystemOne {
        fn mount(&self) -> Result<(Entry, u64)> {
            Ok((
                Entry {
                    inode: 1,
                    ..Default::default()
                },
                0,
            ))
        }

        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    #[cfg(not(feature = "async-io"))]
    impl BackendFileSystem for FakeFileSystemTwo {
        fn mount(&self) -> Result<(Entry, u64)> {
            Ok((
                Entry {
                    inode: 1,
                    ..Default::default()
                },
                0,
            ))
        }
        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    // Answers syncfs on its root with `errno`, or success for 0, and counts the calls.
    struct SyncFs {
        errno: i32,
        calls: std::sync::atomic::AtomicUsize,
    }
    impl FileSystem for SyncFs {
        type Inode = u64;
        type Handle = u64;
        fn syncfs(&self, _: &Context, inode: Self::Inode) -> Result<()> {
            assert_eq!(inode, 1);
            self.calls.fetch_add(1, Ordering::Relaxed);
            match self.errno {
                0 => Ok(()),
                errno => Err(Error::from_raw_os_error(errno)),
            }
        }
    }
    #[cfg(feature = "async-io")]
    impl AsyncFileSystem for SyncFs {}
    impl BackendFileSystem for SyncFs {
        fn mount(&self) -> Result<(Entry, u64)> {
            Ok((
                Entry {
                    inode: 1,
                    ..Default::default()
                },
                0,
            ))
        }
        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    #[test]
    fn test_vfs_syncfs() {
        let ctx = Context::default();
        let calls = |vfs: &Vfs, idx: VfsIndex| {
            let fs = vfs.get_fs_by_idx(idx).unwrap();
            let fs = fs.as_any().downcast_ref::<SyncFs>().unwrap();
            fs.calls.load(Ordering::Relaxed)
        };
        let errno = |res: Result<()>| res.err().and_then(|e| e.raw_os_error());
        let sync_fs = |errno| SyncFs {
            errno,
            calls: Default::default(),
        };

        // With no backend there is nothing to sync.
        let vfs = Vfs::default();
        assert!(vfs.syncfs(&ctx, ROOT_ID.into()).is_ok());

        // ENOSYS only when every backend answers it.
        for (errnos, expected) in [
            ([libc::ENOSYS, libc::ENOSYS], Some(libc::ENOSYS)),
            ([libc::ENOSYS, 0], None),
            ([0, libc::EIO], Some(libc::EIO)),
        ] {
            let vfs = Vfs::default();
            let a = vfs.mount(Box::new(sync_fs(errnos[0])), "/a").unwrap();
            let b = vfs.mount(Box::new(sync_fs(errnos[1])), "/b").unwrap();
            assert_eq!(errno(vfs.syncfs(&ctx, ROOT_ID.into())), expected);
            assert_eq!((calls(&vfs, a), calls(&vfs, b)), (1, 1));
        }

        // A backend mounted on the root gets it too.
        let vfs = Vfs::default();
        let root = vfs.mount(Box::new(sync_fs(0)), "/").unwrap();
        assert!(vfs.syncfs(&ctx, ROOT_ID.into()).is_ok());
        assert_eq!(calls(&vfs, root), 1);
    }

    #[test]
    fn test_vfs_init() {
        let vfs = Vfs::default();
        assert!(!vfs.initialized());

        let opts = vfs.opts.load();
        let out_opts = opts.out_opts;
        // SYNCFS makes every sync(2) wait for the server, so it is opt-in.
        assert!(!out_opts.contains(FsOptions::HAS_SYNCFS));

        assert!(opts.no_open);
        assert!(opts.no_opendir);
        assert!(!opts.no_writeback);
        assert!(!opts.killpriv_v2);
        assert!(!opts.no_readdir);
        assert!(!opts.seal_size);
        assert!(opts.in_opts.is_empty());

        vfs.init(FsOptions::ASYNC_READ).unwrap();
        assert!(vfs.initialized());

        let opts = vfs.opts.load();
        assert!(!opts.no_open);
        assert!(!opts.no_opendir);
        assert!(!opts.no_writeback);
        assert!(!opts.killpriv_v2);
        assert!(!opts.no_readdir);
        assert!(!opts.seal_size);

        vfs.destroy();
        assert!(!vfs.initialized());

        let vfs = Vfs::default();
        let in_opts =
            FsOptions::ASYNC_READ | FsOptions::ZERO_MESSAGE_OPEN | FsOptions::ZERO_MESSAGE_OPENDIR;
        vfs.init(in_opts).unwrap();
        let opts = vfs.opts.load();
        assert!(opts.no_open);
        assert!(opts.no_opendir);
        assert!(!opts.no_writeback);
        assert!(!opts.killpriv_v2);
        assert_eq!(opts.out_opts, out_opts & in_opts);

        // A kernel that offers ATOMIC_O_TRUNC but not zero-message open (the
        // macFUSE shape) keeps atomic trunc handling: the capability is only
        // dropped when no_open survives negotiation.
        let vfs = Vfs::default();
        vfs.init(FsOptions::ASYNC_READ | FsOptions::ATOMIC_O_TRUNC)
            .unwrap();
        let opts = vfs.opts.load();
        assert!(!opts.no_open);
        assert!(opts.out_opts.contains(FsOptions::ATOMIC_O_TRUNC));

        // ... and when no_open does survive negotiation, the capability is
        // stripped (an O_TRUNC open never reaches the fs, so it can't be
        // handled atomically here).
        let vfs = Vfs::default();
        vfs.init(FsOptions::ASYNC_READ | FsOptions::ZERO_MESSAGE_OPEN | FsOptions::ATOMIC_O_TRUNC)
            .unwrap();
        let opts = vfs.opts.load();
        assert!(opts.no_open);
        assert!(!opts.out_opts.contains(FsOptions::ATOMIC_O_TRUNC));
    }

    #[test]
    fn test_vfs_init_passthrough() {
        // Spell the options out, because the macOS defaults have no writeback cache.
        let wanted = FsOptions::WRITEBACK_CACHE
            | FsOptions::ZERO_MESSAGE_OPEN
            | FsOptions::ATOMIC_O_TRUNC
            | FsOptions::PASSTHROUGH;
        let vfs_with = |out_opts| {
            Vfs::new(VfsOptions {
                out_opts,
                ..Default::default()
            })
        };

        // Passthrough turns off the writeback cache and no_open, so atomic O_TRUNC stays.
        let vfs = vfs_with(wanted);
        assert_eq!(
            vfs.init(wanted).unwrap(),
            FsOptions::ATOMIC_O_TRUNC | FsOptions::PASSTHROUGH
        );
        let opts = vfs.options();
        assert!(opts.no_writeback);
        assert!(!opts.no_open);

        // A kernel without passthrough changes nothing.
        let offered = wanted - FsOptions::PASSTHROUGH;
        let vfs = vfs_with(wanted);
        assert_eq!(
            vfs.init(offered).unwrap(),
            FsOptions::WRITEBACK_CACHE | FsOptions::ZERO_MESSAGE_OPEN
        );
        let opts = vfs.options();
        assert!(!opts.no_writeback);
        assert!(opts.no_open);

        // Without it in out_opts, the kernel offering it changes nothing.
        let vfs = vfs_with(offered);
        assert_eq!(
            vfs.init(wanted).unwrap(),
            FsOptions::WRITEBACK_CACHE | FsOptions::ZERO_MESSAGE_OPEN
        );
        let opts = vfs.options();
        assert!(!opts.no_writeback);
        assert!(opts.no_open);
    }

    #[test]
    fn test_id_mapping_disabled_by_default() {
        // range == 0 means the mapping is disabled.
        let vfs = Vfs::new(VfsOptions::default());
        assert!(vfs.id_mapping.is_none());

        let opts = VfsOptions {
            id_mapping: (0, 100000, 0),
            ..Default::default()
        };
        let vfs = Vfs::new(opts);
        assert!(vfs.id_mapping.is_none());
    }

    #[test]
    fn test_remap_id() {
        assert_eq!(remap_id(100, 100, 200, 10), 200);
        assert_eq!(remap_id(109, 100, 200, 10), 209);
        assert_eq!(remap_id(99, 100, 200, 10), 99);
        assert_eq!(remap_id(110, 100, 200, 10), 110);
        assert_eq!(remap_id(u32::MAX, u32::MAX, 0, 1), 0);
    }

    #[test]
    fn test_remap_attr_id() {
        let opts = VfsOptions {
            id_mapping: (0, 100000, 65536),
            ..Default::default()
        };
        let vfs = Vfs::new(opts);
        assert_eq!(vfs.id_mapping, Some((0, 100000, 65536)));

        // internal -> external: image root (0) is presented to the host as 100000.
        let mut attr: stat64 = unsafe { std::mem::zeroed() };
        attr.st_uid = 0;
        attr.st_gid = 0;
        vfs.remap_attr_id(0, true, &mut attr);
        assert_eq!(attr.st_uid, 100000);
        assert_eq!(attr.st_gid, 100000);

        // external -> internal: host 100000 maps back to image root (0).
        let mut attr: stat64 = unsafe { std::mem::zeroed() };
        attr.st_uid = 100000;
        attr.st_gid = 100000;
        vfs.remap_attr_id(0, false, &mut attr);
        assert_eq!(attr.st_uid, 0);
        assert_eq!(attr.st_gid, 0);

        // Boundary: last id in range (internal 65535 -> external 165535) is mapped,
        // but one past the range (65536) is left untouched.
        let mut attr: stat64 = unsafe { std::mem::zeroed() };
        attr.st_uid = 65535;
        attr.st_gid = 65536;
        vfs.remap_attr_id(0, true, &mut attr);
        assert_eq!(attr.st_uid, 165535);
        assert_eq!(attr.st_gid, 65536);
    }

    #[test]
    fn test_remap_attr_id_noop_when_disabled() {
        let vfs = Vfs::new(VfsOptions::default());
        let mut attr: stat64 = unsafe { std::mem::zeroed() };
        attr.st_uid = 0;
        attr.st_gid = 0;
        vfs.remap_attr_id(0, true, &mut attr);
        assert_eq!(attr.st_uid, 0);
        assert_eq!(attr.st_gid, 0);
    }

    #[test]
    fn test_convert_entry_remaps_ids_without_underflow() {
        // Reverse config (internal > external): the old `+= external - internal`
        // form would panic in debug builds on subtract overflow. The reordered
        // form relies on the range-check guarantee that st_uid >= internal_id,
        // so `st_uid - internal_id` never underflows.
        let opts = VfsOptions {
            id_mapping: (100000, 0, 65536),
            ..Default::default()
        };
        let vfs = Vfs::new(opts);

        let mut entry = Entry {
            inode: 1,
            generation: 0,
            attr: unsafe { std::mem::zeroed() },
            attr_flags: 0,
            attr_timeout: Duration::from_secs(0),
            entry_timeout: Duration::from_secs(0),
        };
        entry.attr.st_uid = 100000;
        entry.attr.st_gid = 165535;

        vfs.convert_entry(0, &mut entry, 0, vfs.id_mapping, EntryLocation::Ordinary)
            .unwrap();
        // internal 100000 -> external 0, last in range 165535 -> 65535
        assert_eq!(entry.attr.st_uid, 0);
        assert_eq!(entry.attr.st_gid, 65535);

        // ID outside the mapped range is left untouched.
        entry.attr.st_uid = 65536;
        entry.attr.st_gid = 65536;
        vfs.convert_entry(0, &mut entry, 0, vfs.id_mapping, EntryLocation::Ordinary)
            .unwrap();
        assert_eq!(entry.attr.st_uid, 65536);
        assert_eq!(entry.attr.st_gid, 65536);
    }

    #[test]
    fn test_mount_root_is_remapped_once() {
        // With overlapping ranges, a second remap would turn uid 1 into 2.
        let vfs = Vfs::new(VfsOptions::default());
        vfs.mount_with_id_mapping(Box::new(FakeFileSystemOne {}), "/x", Some((0, 1, 65536)))
            .unwrap();
        let ctx = Context::new();
        let x = CString::new("x").unwrap();
        assert_eq!(vfs.lookup(&ctx, ROOT_ID.into(), &x).unwrap().attr.st_uid, 1);
        let mut uids = Vec::new();
        vfs.readdirplus(&ctx, ROOT_ID.into(), 0, 4096, 0, &mut |_, entry| {
            uids.push(entry.attr.st_uid);
            Ok(1)
        })
        .unwrap();
        assert_eq!(uids, [1]);
    }

    #[test]
    fn test_per_mount_id_mapping() {
        // No global id_mapping — per-mount mappings are independent.
        let vfs = Vfs::new(VfsOptions::default());

        let idx1 = vfs
            .mount_with_id_mapping(
                Box::new(FakeFileSystemOne {}),
                "/a",
                Some((0, 100000, 65536)),
            )
            .unwrap();
        let idx2 = vfs
            .mount_with_id_mapping(
                Box::new(FakeFileSystemTwo {}),
                "/b",
                Some((0, 200000, 65536)),
            )
            .unwrap();

        // Per-mount mappings are independent.
        assert_eq!(vfs.get_effective_id_mapping(idx1), Some((0, 100000, 65536)));
        assert_eq!(vfs.get_effective_id_mapping(idx2), Some((0, 200000, 65536)));

        // remap_attr_id with idx1 maps 0 -> 100000
        let mut attr: stat64 = unsafe { std::mem::zeroed() };
        attr.st_uid = 0;
        vfs.remap_attr_id(idx1, true, &mut attr);
        assert_eq!(attr.st_uid, 100000);

        // remap_attr_id with idx2 maps 0 -> 200000
        let mut attr: stat64 = unsafe { std::mem::zeroed() };
        attr.st_uid = 0;
        vfs.remap_attr_id(idx2, true, &mut attr);
        assert_eq!(attr.st_uid, 200000);

        // Pseudo-fs (fs_idx == 0) falls back to global (None) -> no remap.
        let mut attr: stat64 = unsafe { std::mem::zeroed() };
        attr.st_uid = 0;
        vfs.remap_attr_id(0, true, &mut attr);
        assert_eq!(attr.st_uid, 0);
    }

    #[test]
    fn test_per_mount_id_mapping_fallback_to_global() {
        // Global id_mapping is set, per-mount is not — falls back to global.
        let opts = VfsOptions {
            id_mapping: (0, 100000, 65536),
            ..Default::default()
        };
        let vfs = Vfs::new(opts);

        // Mount without per-mount id_mapping -> falls back to global.
        let idx = vfs.mount(Box::new(FakeFileSystemOne {}), "/a").unwrap();
        assert_eq!(vfs.get_effective_id_mapping(idx), Some((0, 100000, 65536)));

        // Per-mount overrides global.
        let idx2 = vfs
            .mount_with_id_mapping(
                Box::new(FakeFileSystemTwo {}),
                "/b",
                Some((0, 300000, 65536)),
            )
            .unwrap();
        assert_eq!(vfs.get_effective_id_mapping(idx2), Some((0, 300000, 65536)));
    }

    // The root and the directories on the path to a mount point take their mode, uid and gid
    // from VfsOptions. Only the permission bits of the mode count.
    #[test]
    fn test_vfs_pseudo_dir_attr() {
        let ctx = Context::new();
        let attr = |st: stat64| {
            let attr = Attr::from(st);
            (attr.mode, attr.uid, attr.gid)
        };

        let vfs = Vfs::new(VfsOptions::default());
        let (st, _) = vfs.getattr(&ctx, ROOT_ID.into(), None).unwrap();
        assert_eq!(attr(st), (S_IFDIR | 0o777, 0, 0));

        let vfs = Vfs::new(VfsOptions {
            pseudo_dir_mode: S_IFCHR | 0o2750,
            pseudo_dir_uid: 1000,
            pseudo_dir_gid: 100,
            ..Default::default()
        });
        vfs.mount(Box::new(FakeFileSystemOne {}), "/x/y").unwrap();
        let expected = (S_IFDIR | 0o2750, 1000, 100);
        let (st, _) = vfs.getattr(&ctx, ROOT_ID.into(), None).unwrap();
        assert_eq!(attr(st), expected);
        let x = vfs
            .lookup(&ctx, ROOT_ID.into(), CString::new("x").unwrap().as_c_str())
            .unwrap();
        assert_eq!(attr(x.attr), expected);
    }

    #[test]
    fn test_vfs_root_rejects_stale_mount_record() {
        let vfs = Vfs::default();
        let idx = vfs.mount(Box::new(FakeFileSystemOne {}), "/").unwrap();
        let root = ROOT_ID.into();
        assert!(matches!(
            vfs.get_real_rootfs(root),
            Ok((Right(_), inode)) if inode == VfsInode::new(idx, ROOT_ID)
        ));

        // Model the publication window of an overmount: the old slot is gone, but the
        // root mountpoint still points at it.
        let mut superblocks = vfs.superblocks.load().deref().deref().clone();
        superblocks[idx as usize] = None;
        vfs.superblocks.store(Arc::new(superblocks));
        let root_errno = || {
            vfs.get_real_rootfs(root)
                .err()
                .and_then(|e| e.raw_os_error())
        };
        assert_eq!(root_errno(), Some(libc::ENOENT), "retired slot");

        // A stale mountpoints snapshot must also be rejected if the slot is now taken
        // by a different mount.
        vfs.next_super.store(idx, Ordering::SeqCst);
        assert_eq!(
            vfs.mount(Box::new(FakeFileSystemTwo {}), "/other").unwrap(),
            idx
        );
        assert_eq!(root_errno(), Some(libc::ENOENT), "reused slot");
    }

    #[test]
    fn test_mount_reply_keeps_generation_after_slot_reuse() {
        let vfs = Vfs::default();
        let idx = vfs
            .mount_with_id_mapping(Box::new(FakeFileSystemOne {}), "/x", Some((0, 1000, 1)))
            .unwrap();
        vfs.init(FsOptions::ASYNC_READ).unwrap();
        let original = vfs.get_fs_by_idx(idx).unwrap();
        let before = vfs.mount_root_entry(&original).unwrap();
        assert_ne!(before.generation, 0);
        assert_eq!((before.attr.st_uid, before.attr.st_gid), (1000, 1000));

        // Model a READDIRPLUS reader that selected this mount before its slot was reused.
        vfs.umount("/x").unwrap();
        vfs.next_super.store(idx, Ordering::SeqCst);
        let replacement = vfs
            .mount_with_id_mapping(Box::new(FakeFileSystemOne {}), "/y", Some((0, 2000, 1)))
            .unwrap();
        assert_eq!(replacement, idx);
        let y = CString::new("y").unwrap();
        let new_root = vfs.lookup(&Context::new(), ROOT_ID.into(), &y).unwrap();
        assert_eq!(new_root.inode, before.inode);
        assert_ne!(new_root.generation, before.generation);
        assert_eq!((new_root.attr.st_uid, new_root.attr.st_gid), (2000, 2000));

        let delayed = vfs.mount_root_entry(&original).unwrap();
        assert_eq!(
            (delayed.inode, delayed.generation),
            (before.inode, before.generation)
        );
        assert_eq!((delayed.attr.st_uid, delayed.attr.st_gid), (1000, 1000));
        let interior = vfs
            .convert_backend_entry(&original, original.root_entry)
            .unwrap();
        assert_eq!(interior.generation, before.generation);
    }

    #[test]
    fn test_vfs_lookup() {
        let vfs = Vfs::new(VfsOptions::default());
        let fs = FakeFileSystemOne {};
        let ctx = Context::new();

        assert!(vfs.mount(Box::new(fs), "/x/y").is_ok());

        // Lookup inode on pseudo file system.
        let entry1 = vfs
            .lookup(&ctx, ROOT_ID.into(), CString::new("x").unwrap().as_c_str())
            .unwrap();
        assert_eq!(entry1.inode, 0x2);

        // Lookup inode on mounted file system.
        let entry2 = vfs
            .lookup(
                &ctx,
                entry1.inode.into(),
                CString::new("y").unwrap().as_c_str(),
            )
            .unwrap();
        assert_eq!(entry2.inode, 0x100_0000_0000_0001);

        // lookup for negative result.
        let entry3 = vfs
            .lookup(
                &ctx,
                entry2.inode.into(),
                CString::new("z").unwrap().as_c_str(),
            )
            .unwrap();
        assert_eq!(entry3.inode, 0);

        let (stat, _) = vfs
            .getattr(&ctx, VfsInode(0x100_0000_0000_0001), None)
            .unwrap();
        assert_eq!(stat.st_ino, 0x100_0000_0000_0001);
    }

    /// Mounts a backend without statx() at /x/y and one with it at /z, whose uid 0 maps to
    /// 1000, and returns their root inodes.
    pub(crate) fn mount_statx_backends(vfs: &Vfs) -> (VfsInode, VfsInode) {
        let one = vfs.mount(Box::new(FakeFileSystemOne {}), "/x/y").unwrap();
        let two = vfs
            .mount_with_id_mapping(Box::new(FakeFileSystemTwo {}), "/z", Some((0, 1000, 1)))
            .unwrap();
        (VfsInode::new(one, 1), VfsInode::new(two, 1))
    }

    #[test]
    fn test_vfs_statx() {
        let vfs = Vfs::new(VfsOptions::default());
        let ctx = Context::new();
        let (one, two) = mount_statx_backends(&vfs);
        let mask = STATX_BASIC_STATS | STATX_BTIME;

        // The pseudo file system and a backend without statx() answer with getattr(), so that
        // they don't turn STATX off for the whole mount.
        let (sx, _) = vfs.statx(&ctx, ROOT_ID.into(), None, 0, mask).unwrap();
        assert_eq!(sx.mask, STATX_BASIC_STATS);
        let (sx, _) = vfs.statx(&ctx, one, None, 0, mask).unwrap();
        assert_eq!((sx.mask, sx.ino), (STATX_BASIC_STATS, one.into()));

        let (sx, _) = vfs.statx(&ctx, two, None, 0, mask).unwrap();
        assert_eq!((sx.mask, sx.ino), (mask, two.into()));
        assert_eq!((sx.uid, sx.btime.tv_sec), (1000, 42));
    }

    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    #[test]
    fn test_submounts() {
        let ctx = Context::new();
        let x = CString::new("x").unwrap();
        let (sub, none) = (FsOptions::SUBMOUNTS, FsOptions::empty());
        // What out_opts asks for, what the kernel offers, and whether the root of the mount at
        // /x gets ATTR_SUBMOUNT.
        for (wanted, offered, marked) in [(sub, sub, true), (sub, none, false), (none, sub, false)]
        {
            let mut opts = VfsOptions::default();
            opts.out_opts.insert(wanted);
            let vfs = Vfs::new(opts);
            let idx = vfs.mount(Box::new(FakeFileSystemOne {}), "/x").unwrap();
            vfs.init(offered).unwrap();

            // A marked root has generation 0, like the automount point the kernel makes for it.
            let root = vfs.lookup(&ctx, ROOT_ID.into(), &x).unwrap();
            let expected = if marked {
                (ATTR_SUBMOUNT, 0)
            } else {
                (0, vfs.generation(idx))
            };
            assert_eq!((root.attr_flags, root.generation), expected);
            let mut listed = Vec::new();
            vfs.readdirplus(&ctx, ROOT_ID.into(), 0, 4096, 0, &mut |_, entry| {
                listed.push((entry.inode, entry.attr_flags, entry.generation));
                Ok(1)
            })
            .unwrap();
            assert_eq!(listed, [(root.inode, expected.0, expected.1)]);

            // Below the mount root, a file system's own ATTR_SUBMOUNT needs the same
            // negotiation.
            let entry = Entry {
                inode: 2,
                attr_flags: ATTR_SUBMOUNT,
                ..Default::default()
            };
            let mnt = vfs.get_fs_by_idx(idx).unwrap();
            let entry = vfs.convert_backend_entry(&mnt, entry).unwrap();
            assert_eq!((entry.attr_flags, entry.generation), expected);
        }
    }

    #[cfg(all(feature = "async-io", any(target_os = "linux", target_os = "freebsd")))]
    #[derive(Default)]
    struct LookupPause {
        started: tokio::sync::Notify,
        resume: tokio::sync::Notify,
    }

    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    #[derive(Default)]
    pub(super) struct ExportFs {
        #[cfg(feature = "async-io")]
        pause_parent_lookup: Option<Arc<LookupPause>>,
    }

    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    impl ExportFs {
        const ROOT: u64 = 7;
        const CHILD: u64 = 8;

        fn entry(inode: u64, attr_flags: u32) -> Entry {
            Entry {
                inode,
                attr: Attr {
                    ino: inode,
                    mode: 0o40755,
                    ..Default::default()
                }
                .into(),
                attr_flags,
                ..Default::default()
            }
        }
    }

    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    impl FileSystem for ExportFs {
        type Inode = u64;
        type Handle = u64;

        fn lookup(&self, _: &Context, parent: u64, name: &CStr) -> Result<Entry> {
            match (parent, name.to_bytes()) {
                (Self::ROOT, b"child") => Ok(Self::entry(Self::CHILD, 0)),
                (Self::CHILD, b"..") => Ok(Self::entry(Self::ROOT, FUSE_ATTR_DAX)),
                (Self::ROOT, b".") => Ok(Self::entry(Self::ROOT, FUSE_ATTR_DAX | ATTR_SUBMOUNT)),
                _ => Err(Error::from_raw_os_error(libc::ENOENT)),
            }
        }
    }

    #[cfg(all(feature = "async-io", any(target_os = "linux", target_os = "freebsd")))]
    #[async_trait::async_trait]
    impl AsyncFileSystem for ExportFs {
        async fn async_lookup(&self, ctx: &Context, parent: u64, name: &CStr) -> Result<Entry> {
            if parent == Self::CHILD && name.to_bytes() == b".." {
                if let Some(pause) = &self.pause_parent_lookup {
                    pause.started.notify_one();
                    pause.resume.notified().await;
                }
            }
            self.lookup(ctx, parent, name)
        }
    }

    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    impl BackendFileSystem for ExportFs {
        fn mount(&self) -> Result<(Entry, u64)> {
            Ok((Self::entry(Self::ROOT, 0), Self::CHILD))
        }

        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    #[test]
    fn test_submount_root_generation_from_inside() {
        let ctx = Context::new();
        let x = CString::new("x").unwrap();
        let child_name = CString::new("child").unwrap();
        let dot_name = CStr::from_bytes_with_nul(CURRENT_DIR_CSTR).unwrap();
        let parent_name = CStr::from_bytes_with_nul(PARENT_DIR_CSTR).unwrap();
        for (path, submounts) in [("/x", true), ("/x", false), ("/", true)] {
            let mut opts = VfsOptions::default();
            let mut offered = FsOptions::EXPORT_SUPPORT;
            offered.set(FsOptions::SUBMOUNTS, submounts);
            opts.out_opts.insert(offered);
            let vfs = Vfs::new(opts);
            let idx = vfs.mount(Box::new(ExportFs::default()), path).unwrap();
            assert!(vfs.init(offered).unwrap().contains(offered));

            let generation = vfs.generation(idx);
            assert_ne!(generation, 0);
            let expected_generation = if submounts && path != "/" {
                0
            } else {
                generation
            };
            let root = if path == "/" {
                ROOT_ID.into()
            } else {
                let entry = vfs.lookup(&ctx, ROOT_ID.into(), &x).unwrap();
                assert_eq!(entry.inode, u64::from(VfsInode::new(idx, ExportFs::ROOT)));
                assert_eq!(entry.generation, expected_generation);
                assert_eq!(entry.attr_flags, if submounts { ATTR_SUBMOUNT } else { 0 });
                entry.inode.into()
            };
            let child = vfs.lookup(&ctx, root, &child_name).unwrap();
            assert_eq!(child.generation, generation);
            let parent = vfs.lookup(&ctx, child.inode.into(), parent_name).unwrap();
            assert_eq!(parent.inode, u64::from(VfsInode::new(idx, ExportFs::ROOT)));
            assert_eq!(parent.generation, expected_generation);
            assert_eq!(parent.attr_flags, FUSE_ATTR_DAX);

            if path != "/" {
                let dot = vfs.lookup(&ctx, root, dot_name).unwrap();
                assert_eq!(
                    (dot.inode, dot.generation),
                    (parent.inode, parent.generation)
                );
                assert_eq!(dot.attr_flags, FUSE_ATTR_DAX);
            }
        }
    }

    #[cfg(all(feature = "async-io", any(target_os = "linux", target_os = "freebsd")))]
    #[tokio::test]
    async fn test_async_submount_root_generation_from_inside() {
        let ctx = Context::new();
        let x = CString::new("x").unwrap();
        let child_name = CString::new("child").unwrap();
        let parent_name = CStr::from_bytes_with_nul(PARENT_DIR_CSTR).unwrap();

        for submounts in [true, false] {
            let mut opts = VfsOptions::default();
            opts.out_opts
                .insert(FsOptions::EXPORT_SUPPORT | FsOptions::SUBMOUNTS);
            let vfs = Vfs::new(opts);
            let idx = vfs.mount(Box::new(ExportFs::default()), "/x").unwrap();
            let mut offered = FsOptions::EXPORT_SUPPORT;
            offered.set(FsOptions::SUBMOUNTS, submounts);
            assert_eq!(
                vfs.init(offered).unwrap() & (FsOptions::EXPORT_SUPPORT | FsOptions::SUBMOUNTS),
                offered
            );

            let root_ino = u64::from(VfsInode::new(idx, ExportFs::ROOT));
            let mount_generation = vfs.generation(idx);
            assert_ne!(mount_generation, 0);
            let (generation, boundary_flags) = if submounts {
                (0, ATTR_SUBMOUNT)
            } else {
                (mount_generation, 0)
            };
            let boundary = (root_ino, generation, boundary_flags);
            let root = vfs.async_lookup(&ctx, ROOT_ID.into(), &x).await.unwrap();
            assert_eq!((root.inode, root.generation, root.attr_flags), boundary);

            let mut listed = Vec::new();
            vfs.async_readdirplus(&ctx, ROOT_ID.into(), 0, 4096, 0, &mut |_, entry| {
                listed.push((entry.inode, entry.generation, entry.attr_flags));
                Ok(1)
            })
            .await
            .unwrap();
            assert_eq!(listed, [boundary]);

            // An export lookup of ".." reaches the same inode without crossing a mountpoint.
            let child = vfs
                .async_lookup(&ctx, root.inode.into(), &child_name)
                .await
                .unwrap();
            let parent = vfs
                .async_lookup(&ctx, child.inode.into(), parent_name)
                .await
                .unwrap();
            assert_eq!(
                (parent.inode, parent.generation, parent.attr_flags),
                (root_ino, generation, FUSE_ATTR_DAX),
                "interior lookup with SUBMOUNTS={submounts}"
            );
        }
    }

    #[cfg(all(feature = "async-io", any(target_os = "linux", target_os = "freebsd")))]
    #[tokio::test]
    async fn test_async_submount_reply_keeps_mount_id_mapping() {
        let mut opts = VfsOptions::default();
        let negotiated = FsOptions::EXPORT_SUPPORT | FsOptions::SUBMOUNTS;
        opts.out_opts.insert(negotiated);
        let vfs = Vfs::new(opts);
        let pause = Arc::new(LookupPause::default());
        let backend = ExportFs {
            pause_parent_lookup: Some(pause.clone()),
        };
        let idx = vfs
            .mount_with_id_mapping(Box::new(backend), "/x", Some((0, 1000, 1)))
            .unwrap();
        assert!(vfs.init(negotiated).unwrap().contains(negotiated));

        let original = vfs.get_fs_by_idx(idx).unwrap();
        let ctx = Context::new();
        let parent_name = CStr::from_bytes_with_nul(PARENT_DIR_CSTR).unwrap();
        let lookup = vfs.async_lookup(&ctx, VfsInode::new(idx, ExportFs::CHILD), parent_name);
        tokio::pin!(lookup);
        tokio::select! {
            _ = pause.started.notified() => (),
            _ = &mut lookup => panic!("lookup finished without waiting for slot reuse"),
        }

        // The request already reached the old backend. Replace its slot before it replies.
        vfs.umount("/x").unwrap();
        vfs.next_super.store(idx, Ordering::SeqCst);
        let replacement = vfs
            .mount_with_id_mapping(Box::new(FakeFileSystemOne {}), "/y", Some((0, 2000, 1)))
            .unwrap();
        assert_eq!(replacement, idx);
        let y = CString::new("y").unwrap();
        let new_root = vfs.lookup(&ctx, ROOT_ID.into(), &y).unwrap();
        assert_eq!((new_root.attr.st_uid, new_root.attr.st_gid), (2000, 2000));
        pause.resume.notify_one();

        let root = lookup.await.unwrap();
        let old_ino = u64::from(VfsInode::new(idx, ExportFs::ROOT));
        assert_eq!(
            (root.inode, root.generation, root.attr_flags),
            (old_ino, 0, FUSE_ATTR_DAX)
        );
        assert_eq!((root.attr.st_uid, root.attr.st_gid), (1000, 1000));

        // A boundary reply from a reader that already selected that mount uses the same mapping.
        let boundary = vfs.mount_root_entry(&original).unwrap();
        assert_eq!((boundary.attr.st_uid, boundary.attr.st_gid), (1000, 1000));
    }

    #[test]
    fn test_vfs_poll() {
        let vfs = Vfs::new(VfsOptions::default());
        let ctx = Context::new();
        vfs.mount(Box::new(FakeFileSystemOne {}), "/x").unwrap();

        // The mounted file system gets its own inode number and the kernel's handle.
        let polled = vfs.poll(&ctx, VfsInode(0x100_0000_0000_0001), 0, 7, 0, 0);
        assert_eq!(polled.unwrap(), 1 << 16 | 7);
    }

    #[test]
    fn test_vfs_tmpfile() {
        let vfs = Vfs::new(VfsOptions::default());
        let ctx = Context::new();
        let one = vfs.mount(Box::new(FakeFileSystemOne {}), "/x/y").unwrap();
        let two = vfs.mount(Box::new(FakeFileSystemTwo {}), "/z").unwrap();

        // The pseudo file system and a backend without tmpfile() answer EOPNOTSUPP, which
        // doesn't turn O_TMPFILE off for the other mounts like ENOSYS would.
        for parent in [ROOT_ID.into(), VfsInode::new(one, 1)] {
            let err = vfs.tmpfile(&ctx, parent, CreateIn::default()).unwrap_err();
            assert_eq!(err.raw_os_error(), Some(libc::EOPNOTSUPP));
        }

        let (entry, handle, _, _) = vfs
            .tmpfile(&ctx, VfsInode::new(two, 1), CreateIn::default())
            .unwrap();
        assert_eq!(entry.inode, u64::from(VfsInode::new(two, 5)));
        assert_eq!(handle, Some(9));
    }

    #[test]
    fn test_every_entry_of_a_mount_carries_its_generation() {
        // The kernel marks an inode bad if two replies about it disagree (fuse_stale_inode()).
        let vfs = Vfs::new(VfsOptions::default());
        let ctx = Context::new();
        let idx = vfs.mount(Box::new(FakeFileSystemTwo {}), "/x/y").unwrap();
        let generation = vfs.generation(idx);
        assert_ne!(generation, 0);

        // The pseudo file system's entries keep generation 0.
        let x = vfs
            .lookup(&ctx, ROOT_ID.into(), CString::new("x").unwrap().as_c_str())
            .unwrap();
        assert_eq!(x.generation, 0);

        // The mount's root, reached across the mountpoint, and an entry inside the mount.
        let y = vfs
            .lookup(&ctx, x.inode.into(), CString::new("y").unwrap().as_c_str())
            .unwrap();
        assert_eq!(y.generation, generation);
        let f = vfs
            .lookup(&ctx, y.inode.into(), CString::new("f").unwrap().as_c_str())
            .unwrap();
        assert_ne!(f.inode, 0);
        assert_eq!(f.generation, generation);

        // A negative entry names no inode, so it carries no generation.
        let other = vfs.mount(Box::new(FakeFileSystemOne {}), "/n").unwrap();
        assert_ne!(vfs.generation(other), 0);
        let n = vfs
            .lookup(&ctx, ROOT_ID.into(), CString::new("n").unwrap().as_c_str())
            .unwrap();
        let missing = vfs
            .lookup(&ctx, n.inode.into(), CString::new("z").unwrap().as_c_str())
            .unwrap();
        assert_eq!((missing.inode, missing.generation), (0, 0));
    }

    #[test]
    fn test_a_reused_fs_index_gets_a_new_generation() {
        // A reused index gives the new file system the old one's node ids. A new generation makes
        // the kernel discard any inode it still holds from the old one instead of reusing it.
        let vfs = Vfs::new(VfsOptions::default());
        let ctx = Context::new();
        let root = |vfs: &Vfs| {
            vfs.lookup(&ctx, ROOT_ID.into(), CString::new("a").unwrap().as_c_str())
                .unwrap()
        };
        let first = vfs.mount(Box::new(FakeFileSystemOne {}), "/a").unwrap();
        let before = root(&vfs);
        vfs.umount("/a").unwrap();
        vfs.next_super.store(first, Ordering::SeqCst);
        let second = vfs.mount(Box::new(FakeFileSystemOne {}), "/a").unwrap();
        assert_eq!(second, first);
        let after = root(&vfs);
        assert_eq!(after.inode, before.inode, "the same node id");
        assert!(before.generation != 0 && after.generation != 0);
        assert_ne!(after.generation, before.generation);
    }

    #[test]
    fn test_new_generation_skips_zero_when_it_wraps() {
        let vfs = Vfs::new(VfsOptions::default());
        vfs.next_generation.store(u32::MAX, Ordering::Relaxed);
        assert_eq!(vfs.new_generation(), u32::MAX);
        assert_eq!(vfs.new_generation(), 1);
    }

    #[test]
    fn test_mount_different_fs_types() {
        let vfs = Vfs::new(VfsOptions::default());
        let fs1 = FakeFileSystemOne {};
        let fs2 = FakeFileSystemTwo {};
        assert!(vfs.mount(Box::new(fs1), "/foo").is_ok());
        assert!(vfs.mount(Box::new(fs2), "/bar").is_ok());

        // Lookup inode on pseudo file system.
        let ctx = Context::new();
        let entry1 = vfs
            .lookup(
                &ctx,
                ROOT_ID.into(),
                CString::new("bar").unwrap().as_c_str(),
            )
            .unwrap();
        assert_eq!(entry1.inode, 0x200_0000_0000_0001);
        assert_eq!(entry1.attr.st_ino, 0x200_0000_0000_0001);
    }

    #[test]
    fn test_umount() {
        let vfs = Vfs::new(VfsOptions::default());
        let fs1 = FakeFileSystemOne {};
        let fs2 = FakeFileSystemOne {};
        assert!(vfs.mount(Box::new(fs1), "/foo").is_ok());
        assert!(vfs.umount("/foo").is_ok());

        assert!(vfs.mount(Box::new(fs2), "/x/y").is_ok());

        match vfs.umount("/x") {
            Err(VfsError::NotFound(_e)) => {}
            _ => panic!("expect VfsError::NotFound(/x)"),
        }
    }

    #[test]
    fn test_umount_overlap() {
        let vfs = Vfs::new(VfsOptions::default());
        let fs1 = FakeFileSystemOne {};
        let fs2 = FakeFileSystemTwo {};

        assert!(vfs.mount(Box::new(fs1), "/x/y/z").is_ok());
        assert!(vfs.mount(Box::new(fs2), "/x/y").is_ok());

        let (m1, _) = vfs.get_rootfs("/x/y/z").unwrap().unwrap();
        assert!(m1.as_any().is::<FakeFileSystemOne>());
        let (m2, _) = vfs.get_rootfs("/x/y").unwrap().unwrap();
        assert!(m2.as_any().is::<FakeFileSystemTwo>());

        assert!(vfs.umount("/x/y/z").is_ok());
        assert!(vfs.umount("/x/y").is_ok());

        match vfs.umount("/x/y/z") {
            Err(VfsError::NotFound(_e)) => {}
            _ => panic!("expect VfsError::NotFound(/x/y/z)"),
        }
    }

    #[test]
    fn test_umount_same() {
        let vfs = Vfs::new(VfsOptions::default());
        let fs1 = FakeFileSystemOne {};
        let fs2 = FakeFileSystemTwo {};

        assert!(vfs.mount(Box::new(fs1), "/x/y").is_ok());
        assert!(vfs.mount(Box::new(fs2), "/x/y").is_ok());

        let (m1, _) = vfs.get_rootfs("/x/y").unwrap().unwrap();
        assert!(m1.as_any().is::<FakeFileSystemTwo>());

        assert!(vfs.umount("/x/y").is_ok());

        match vfs.umount("/x/y") {
            Err(VfsError::NotFound(_e)) => {}
            _ => panic!("expect VfsError::NotFound(/x/y)"),
        }
    }

    #[test]
    #[should_panic]
    fn test_invalid_inode() {
        let _ = VfsInode::new(1, VFS_MAX_INO + 1);
    }

    #[test]
    fn test_inode() {
        let inode = VfsInode::new(2, VFS_MAX_INO);

        assert_eq!(inode.fs_idx(), 2);
        assert_eq!(inode.ino(), VFS_MAX_INO);
        assert!(!inode.is_pseudo_fs());
        assert_eq!(u64::from(inode), 0x200_0000_0000_0000u64 + VFS_MAX_INO);
    }

    #[test]
    fn test_allocate_fs_idx() {
        let vfs = Vfs::new(VfsOptions::default());

        // Test case: allocate all available fs idx
        for index in 0..255 {
            vfs.mount(Box::new(FakeFileSystemOne {}), &format!("/fs{index}"))
                .unwrap();
        }

        // Test case: fail to allocate more fs idx if all have been allocated
        for _ in 0..=256 {
            vfs.allocate_fs_idx().unwrap_err();
        }
    }

    #[test]
    fn test_fmt_vfs_error() {
        assert_eq!(
            format!("{}", VfsError::Unsupported),
            "Vfs operation not supported".to_string()
        );
        assert_eq!(
            format!(
                "{}",
                VfsError::Mount(Error::new(ErrorKind::Other, "mount".to_string()),)
            ),
            "Mount backend filesystem: mount".to_string()
        );
        assert_eq!(
            format!("{}", VfsError::InodeIndex("inode index".to_string())),
            "Illegal inode index: inode index".to_string()
        );
        assert_eq!(
            format!(
                "{}",
                VfsError::FsIndex(Error::new(ErrorKind::Other, "fs index".to_string()),)
            ),
            "Filesystem index error: fs index".to_string()
        );
        assert_eq!(
            format!(
                "{}",
                VfsError::PathWalk(Error::new(ErrorKind::Other, "path walk".to_string()),)
            ),
            "Walking path error: path walk".to_string()
        );
        assert_eq!(
            format!("{}", VfsError::NotFound("not found".to_string())),
            "Entry can't be found: not found".to_string()
        );
        assert_eq!(
            format!("{}", VfsError::Initialize("initialize".to_string())),
            "File system can't be initialized: initialize".to_string()
        );
    }
}
