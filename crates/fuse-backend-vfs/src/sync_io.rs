// Copyright 2020 Ant Financial. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::sync::Arc;

use super::*;
use fuse_backend_core::abi::fuse_abi::{stat64, statvfs64};
#[cfg(feature = "virtiofs")]
use fuse_backend_core::abi::virtio_fs;
#[cfg(feature = "virtiofs")]
use fuse_backend_core::api::filesystem::FsCacheReqHandler;

// The errnos `Vfs::copy_file_range()` answers when the kernel should copy the data itself.
// Linux falls back on EXDEV and EOPNOTSUPP for that call only. On ENOSYS it falls back too,
// but stops sending COPY_FILE_RANGE for every mount in this Vfs. FreeBSD falls back only on
// ENOSYS and returns other errors to the caller.
#[cfg(not(target_os = "freebsd"))]
pub(super) const COPY_CROSS_MOUNT: i32 = libc::EXDEV;
#[cfg(not(target_os = "freebsd"))]
pub(super) const COPY_UNSUPPORTED: i32 = libc::EOPNOTSUPP;
#[cfg(target_os = "freebsd")]
pub(super) const COPY_CROSS_MOUNT: i32 = libc::ENOSYS;
#[cfg(target_os = "freebsd")]
pub(super) const COPY_UNSUPPORTED: i32 = libc::ENOSYS;

impl Vfs {
    /// The backend that serves a COPY_FILE_RANGE from `inode_in` to `inode_out`, with their
    /// inodes in it.
    pub(super) fn copy_file_range_fs(
        &self,
        inode_in: VfsInode,
        inode_out: VfsInode,
    ) -> Result<(ArcBackFs, VfsInode, VfsInode)> {
        // The pseudo fs has only directories, and the kernel never copies those.
        let (Right(fs), idata_in) = self.get_real_rootfs(inode_in)? else {
            return Err(Error::from_raw_os_error(libc::EISDIR));
        };
        let (Right(_), idata_out) = self.get_real_rootfs(inode_out)? else {
            return Err(Error::from_raw_os_error(libc::EISDIR));
        };

        if idata_in.fs_idx() != idata_out.fs_idx() {
            return Err(Error::from_raw_os_error(COPY_CROSS_MOUNT));
        }
        Ok((fs, idata_in, idata_out))
    }

    /// The backend that serves an LSEEK of `inode`, with the inode in it.
    pub(super) fn lseek_fs(&self, inode: VfsInode) -> Result<(ArcBackFs, VfsInode)> {
        // With the writeback cache, written data can sit in the kernel's page cache, and the
        // kernel doesn't write it back before LSEEK, so the file system would report a hole
        // there. On ENOSYS the kernel seeks with its own file size instead.
        // TODO: the fix belongs in fuse_lseek() in fs/fuse/file.c, which should write back
        // dirty pages before it sends LSEEK, as NFS does before its SEEK. Vfs could forward
        // here once it can tell that the kernel has that fix.
        //
        // macFUSE and fuse-t speak protocol 7.19, which has neither LSEEK nor WRITEBACK_CACHE,
        // so the flag says nothing about cached writes there. Nothing shows that a later macOS
        // backend that sends LSEEK would write them back first, so macOS keeps answering ENOSYS.
        if cfg!(target_os = "macos")
            || self
                .opts
                .load()
                .out_opts
                .contains(FsOptions::WRITEBACK_CACHE)
        {
            return Err(Error::from_raw_os_error(libc::ENOSYS));
        }
        // The pseudo fs has only directories. Linux never sends LSEEK for one, and FreeBSD's
        // own answer for a directory is EINVAL.
        let (Right(fs), idata) = self.get_real_rootfs(inode)? else {
            return Err(Error::from_raw_os_error(libc::EINVAL));
        };
        Ok((fs, idata))
    }

    /// The answer to a FLUSH that the backend answered with `result`.
    pub(super) fn flush_result(&self, result: Result<()>) -> Result<()> {
        // With no_open, no mount has open files, and a file system answers ENOSYS so that the
        // kernel stops sending FLUSH on every close. That's right for every mount.
        if self.opts.load().no_open {
            result
        } else {
            ok_for_enosys(result)
        }
    }
}

/// The error for a COPY_FILE_RANGE that the backend failed with `e`.
pub(super) fn copy_file_range_error(e: Error) -> Error {
    match e.raw_os_error() {
        Some(libc::ENOSYS) => Error::from_raw_os_error(COPY_UNSUPPORTED),
        _ => e,
    }
}

/// The error for a TMPFILE that the file system failed with `e`. ENOSYS becomes EOPNOTSUPP,
/// because an ENOSYS reply would turn O_TMPFILE off for every mount on the connection.
pub(super) fn tmpfile_error(e: Error) -> Error {
    match e.raw_os_error() {
        Some(libc::ENOSYS) => Error::from_raw_os_error(libc::EOPNOTSUPP),
        _ => e,
    }
}

/// The answer to a SYNCFS on the root, from the result of each backend. It is ENOSYS only if
/// every backend answered ENOSYS, so that the kernel keeps sending SYNCFS otherwise.
pub(super) fn syncfs_result(results: impl IntoIterator<Item = Result<()>>) -> Result<()> {
    results
        .into_iter()
        .max_by_key(|res| match res {
            Err(e) if e.raw_os_error() == Some(libc::ENOSYS) => 0,
            Ok(()) => 1,
            Err(_) => 2,
        })
        .unwrap_or(Ok(()))
}

/// The answer to a RENAME or RENAME2 with `flags` that the backend answered with `result`.
pub(super) fn rename_result(result: Result<()>, flags: u32) -> Result<()> {
    // Linux sends RENAME2 only with flags, and answers its ENOSYS with EINVAL.
    if flags != 0 && cfg!(target_os = "linux") {
        errno_for_enosys(result, libc::EINVAL)
    } else {
        result
    }
}

/// The answer to a LINK that the backend answered with `result`.
pub(super) fn link_result(result: Result<Entry>) -> Result<Entry> {
    // Since 6.15 Linux answers LINK's ENOSYS with EPERM.
    if cfg!(target_os = "linux") {
        errno_for_enosys(result, libc::EPERM)
    } else {
        result
    }
}

/// The answer to a GETXATTR of `name` that the backend answered with `result`.
#[cfg_attr(not(target_os = "linux"), allow(unused_variables))]
pub(super) fn getxattr_result(result: Result<GetxattrReply>, name: &CStr) -> Result<GetxattrReply> {
    // Linux reads POSIX ACLs with GETXATTR. It takes ENODATA for no ACL, and EOPNOTSUPP
    // for an error that fails permission checks, unless ENOSYS came first.
    #[cfg(target_os = "linux")]
    if let b"system.posix_acl_access" | b"system.posix_acl_default" = name.to_bytes() {
        return errno_for_enosys(result, libc::ENODATA);
    }
    errno_for_enosys(result, UNSUPPORTED)
}

impl FileSystem for Vfs {
    type Inode = VfsInode;
    type Handle = VfsHandle;

    fn init(&self, opts: FsOptions) -> Result<FsOptions> {
        if self.initialized() {
            error!("vfs is already initialized");
            return Err(Error::from_raw_os_error(libc::EINVAL));
        }
        let mut n_opts = *self.opts.load().deref().deref();
        {
            // The kernel ignores FUSE_PASSTHROUGH along with FUSE_WRITEBACK_CACHE, and the
            // backing ids come from open replies. So negotiated passthrough overrides the
            // writeback cache and no_open.
            if (n_opts.out_opts & opts).contains(FsOptions::PASSTHROUGH) {
                info!("vfs: kernel passthrough negotiated, writeback cache and no_open off");
                n_opts.no_writeback = true;
                n_opts.no_open = false;
            }
            if n_opts.no_open {
                n_opts.no_open = !(opts & FsOptions::ZERO_MESSAGE_OPEN).is_empty();
                if n_opts.no_open {
                    // We can't support FUSE_ATOMIC_O_TRUNC with no_open: opens
                    // never reach us, so an O_TRUNC open can't truncate here.
                    // Only strip it when no_open actually survives negotiation
                    // though — a kernel that doesn't offer zero-message open
                    // keeps atomic O_TRUNC handling (the backends negotiate
                    // the same way, and macFUSE offers ATOMIC_O_TRUNC but
                    // never zero-message open).
                    n_opts.out_opts.remove(FsOptions::ATOMIC_O_TRUNC);
                }
            } else {
                n_opts.out_opts.remove(FsOptions::ZERO_MESSAGE_OPEN);
            }
            if n_opts.no_opendir {
                n_opts.no_opendir = !(opts & FsOptions::ZERO_MESSAGE_OPENDIR).is_empty();
            } else {
                n_opts.out_opts.remove(FsOptions::ZERO_MESSAGE_OPENDIR);
            }
            if n_opts.no_writeback {
                n_opts.out_opts.remove(FsOptions::WRITEBACK_CACHE);
            }
            if !n_opts.killpriv_v2 {
                n_opts.out_opts.remove(FsOptions::HANDLE_KILLPRIV_V2);
            }
        }
        n_opts.in_opts = opts;

        n_opts.out_opts &= opts;
        self.opts.store(Arc::new(n_opts));
        {
            // Serialize mount operations. Do not expect poisoned lock here.
            // Ensure that every backend fs only get init()ed once.
            let _guard = self.lock.lock().unwrap();
            let superblocks = self.superblocks.load();

            for fs in superblocks.iter().flatten() {
                fs.init(n_opts.out_opts)?;
            }
            self.initialized.store(true, Ordering::Release);
        }

        Ok(n_opts.out_opts)
    }

    fn destroy(&self) {
        if self.initialized() {
            let superblocks = self.superblocks.load();

            for fs in superblocks.iter().flatten() {
                fs.destroy();
            }

            self.initialized.store(false, Ordering::Release);
        }
    }

    fn lookup(&self, ctx: &Context, parent: VfsInode, name: &CStr) -> Result<Entry> {
        // Don't use is_safe_path_component(), allow "." and ".." for NFS export support.
        // A dentry decoded from a file handle is named "/" and is its own parent, so the
        // kernel (before 6.16) revalidates it by looking up "/" in itself.
        let name = if name.to_bytes() == b"/" { DOT } else { name };
        if name.to_bytes_with_nul().contains(&SLASH_ASCII) {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }

        match self.get_real_rootfs(parent)? {
            (Left(fs), idata) => self.lookup_pseudo(fs, idata, ctx, name),
            (Right(fs), idata) => {
                if let Some(entry) = self.lookup_mount_root_parent(ctx, idata, name) {
                    return entry;
                }
                // parent is in an underlying rootfs
                let entry = fs.lookup(ctx, idata.ino(), name)?;
                // lookup success, hash it to a real fuse inode
                self.convert_lookup_entry(idata, entry)
            }
        }
    }

    fn forget(&self, ctx: &Context, inode: VfsInode, count: u64) {
        match self.get_real_rootfs(inode) {
            Ok(real_rootfs) => match real_rootfs {
                (Left(fs), idata) => fs.forget(ctx, idata.ino(), count),
                (Right(fs), idata) => fs.forget(ctx, idata.ino(), count),
            },
            Err(e) => {
                // When a directory is umount and invalidate entry, a forget request is triggered,
                // which cannot be forwarded to the backend file system. This is expected, and
                // comes once for every inode the kernel had cached, so log it at debug.
                debug!(
                    "vfs::forget: failed to get_real_rootfs {:?}, inode: {:?}, 
                       maybe it is possible that the vfs submount was dropped by umount, 
                       which is reasonable.",
                    e, inode
                );
            }
        }
    }

    fn getattr(
        &self,
        ctx: &Context,
        inode: VfsInode,
        handle: Option<VfsHandle>,
    ) -> Result<(stat64, Duration)> {
        match self.get_real_rootfs(inode)? {
            (Left(fs), idata) => fs.getattr(ctx, idata.ino(), handle),
            (Right(fs), idata) => fs
                .getattr(ctx, idata.ino(), handle)
                .map(|(attr, duration)| (self.convert_attr(idata, attr), duration)),
        }
    }

    // The pseudo file system and backends without statx() answer with getattr(), so that they
    // don't turn STATX off for the whole connection.
    fn statx(
        &self,
        ctx: &Context,
        inode: VfsInode,
        handle: Option<VfsHandle>,
        flags: u32,
        mask: u32,
    ) -> Result<(Statx, Duration)> {
        match self.get_real_rootfs(inode)? {
            (Left(fs), idata) => fs
                .getattr(ctx, idata.ino(), handle)
                .map(|(attr, duration)| (attr.into(), duration)),
            (Right(fs), idata) => match fs.statx(ctx, idata.ino(), handle, flags, mask) {
                Err(e) if e.raw_os_error() == Some(libc::ENOSYS) => fs
                    .getattr(ctx, idata.ino(), handle)
                    .map(|(attr, duration)| (self.convert_attr(idata, attr).into(), duration)),
                res => res.map(|(sx, duration)| (self.convert_statx(idata, sx), duration)),
            },
        }
    }

    fn setattr(
        &self,
        ctx: &Context,
        inode: VfsInode,
        attr: stat64,
        handle: Option<u64>,
        valid: SetattrValid,
    ) -> Result<(stat64, Duration)> {
        match self.get_real_rootfs(inode)? {
            (Left(fs), idata) => fs.setattr(ctx, idata.ino(), attr, handle, valid),
            (Right(fs), idata) => {
                let mut attr = attr;
                self.remap_attr_id(idata.fs_idx(), false, &mut attr);
                fs.setattr(ctx, idata.ino(), attr, handle, valid)
                    .map(|(attr, duration)| (self.convert_attr(idata, attr), duration))
            }
        }
    }

    fn readlink(&self, ctx: &Context, inode: VfsInode) -> Result<Vec<u8>> {
        match self.get_real_rootfs(inode)? {
            (Left(fs), idata) => fs.readlink(ctx, idata.ino()),
            (Right(fs), idata) => fs.readlink(ctx, idata.ino()),
        }
    }

    fn symlink(
        &self,
        ctx: &Context,
        linkname: &CStr,
        parent: VfsInode,
        name: &CStr,
    ) -> Result<Entry> {
        validate_path_component(name)?;

        let ctx = self.ctx_for_mount(ctx, parent.fs_idx());

        match self.get_real_rootfs(parent)? {
            (Left(fs), idata) => fs.symlink(&ctx, linkname, idata.ino(), name),
            (Right(fs), idata) => fs
                .symlink(&ctx, linkname, idata.ino(), name)
                .and_then(|e| self.convert_backend_entry(idata, e)),
        }
    }

    fn mknod(
        &self,
        ctx: &Context,
        inode: VfsInode,
        name: &CStr,
        mode: u32,
        rdev: u32,
        umask: u32,
    ) -> Result<Entry> {
        validate_path_component(name)?;

        let ctx = self.ctx_for_mount(ctx, inode.fs_idx());

        match self.get_real_rootfs(inode)? {
            (Left(fs), idata) => fs.mknod(&ctx, idata.ino(), name, mode, rdev, umask),
            (Right(fs), idata) => fs
                .mknod(&ctx, idata.ino(), name, mode, rdev, umask)
                .and_then(|e| self.convert_backend_entry(idata, e)),
        }
    }

    fn mkdir(
        &self,
        ctx: &Context,
        parent: VfsInode,
        name: &CStr,
        mode: u32,
        umask: u32,
    ) -> Result<Entry> {
        validate_path_component(name)?;

        let ctx = self.ctx_for_mount(ctx, parent.fs_idx());

        match self.get_real_rootfs(parent)? {
            (Left(fs), idata) => fs.mkdir(&ctx, idata.ino(), name, mode, umask),
            (Right(fs), idata) => fs
                .mkdir(&ctx, idata.ino(), name, mode, umask)
                .and_then(|e| self.convert_backend_entry(idata, e)),
        }
    }

    fn unlink(&self, ctx: &Context, parent: VfsInode, name: &CStr) -> Result<()> {
        validate_path_component(name)?;

        match self.get_real_rootfs(parent)? {
            (Left(fs), idata) => fs.unlink(ctx, idata.ino(), name),
            (Right(fs), idata) => fs.unlink(ctx, idata.ino(), name),
        }
    }

    fn rmdir(&self, ctx: &Context, parent: VfsInode, name: &CStr) -> Result<()> {
        validate_path_component(name)?;

        match self.get_real_rootfs(parent)? {
            (Left(fs), idata) => fs.rmdir(ctx, idata.ino(), name),
            (Right(fs), idata) => fs.rmdir(ctx, idata.ino(), name),
        }
    }

    fn rename(
        &self,
        ctx: &Context,
        olddir: VfsInode,
        oldname: &CStr,
        newdir: VfsInode,
        newname: &CStr,
        flags: u32,
    ) -> Result<()> {
        validate_path_component(oldname)?;
        validate_path_component(newname)?;

        let (root, idata_old, idata_new) = self.get_real_rootfs_pair(olddir, newdir)?;

        let result = match root {
            Left(fs) => fs.rename(
                ctx,
                idata_old.ino(),
                oldname,
                idata_new.ino(),
                newname,
                flags,
            ),
            Right(fs) => fs.rename(
                ctx,
                idata_old.ino(),
                oldname,
                idata_new.ino(),
                newname,
                flags,
            ),
        };
        rename_result(result, flags)
    }

    fn link(
        &self,
        ctx: &Context,
        inode: VfsInode,
        newparent: VfsInode,
        newname: &CStr,
    ) -> Result<Entry> {
        validate_path_component(newname)?;

        let (root, idata_old, idata_new) = self.get_real_rootfs_pair(inode, newparent)?;

        let result = match root {
            Left(fs) => fs.link(ctx, idata_old.ino(), idata_new.ino(), newname),
            Right(fs) => fs
                .link(ctx, idata_old.ino(), idata_new.ino(), newname)
                .and_then(|e| self.convert_backend_entry(idata_new, e)),
        };
        link_result(result)
    }

    fn open(
        &self,
        ctx: &Context,
        inode: VfsInode,
        flags: u32,
        fuse_flags: u32,
    ) -> Result<(Option<u64>, OpenOptions, Option<u32>)> {
        if self.opts.load().no_open {
            return Err(Error::from_raw_os_error(libc::ENOSYS));
        }
        match self.get_real_rootfs(inode)? {
            (Left(fs), idata) => fs.open(ctx, idata.ino(), flags, fuse_flags),
            (Right(fs), idata) => fs.open(ctx, idata.ino(), flags, fuse_flags),
        }
    }

    fn create(
        &self,
        ctx: &Context,
        parent: VfsInode,
        name: &CStr,
        args: CreateIn,
    ) -> Result<(Entry, Option<u64>, OpenOptions, Option<u32>)> {
        validate_path_component(name)?;

        let ctx = self.ctx_for_mount(ctx, parent.fs_idx());

        match self.get_real_rootfs(parent)? {
            (Left(fs), idata) => fs.create(&ctx, idata.ino(), name, args),
            (Right(fs), idata) => {
                fs.create(&ctx, idata.ino(), name, args)
                    .and_then(|(a, b, c, d)| {
                        self.convert_backend_entry(idata, a).map(|a| (a, b, c, d))
                    })
            }
        }
    }

    fn tmpfile(
        &self,
        ctx: &Context,
        parent: VfsInode,
        args: CreateIn,
    ) -> Result<(Entry, Option<u64>, OpenOptions, Option<u32>)> {
        let ctx = self.ctx_for_mount(ctx, parent.fs_idx());

        match self.get_real_rootfs(parent)? {
            (Left(fs), idata) => fs.tmpfile(&ctx, idata.ino(), args),
            (Right(fs), idata) => fs
                .tmpfile(&ctx, idata.ino(), args)
                .and_then(|(a, b, c, d)| {
                    self.convert_backend_entry(idata, a).map(|a| (a, b, c, d))
                }),
        }
        .map_err(tmpfile_error)
    }

    fn read(
        &self,
        ctx: &Context,
        inode: VfsInode,
        handle: u64,
        w: &mut dyn ZeroCopyWriter,
        size: u32,
        offset: u64,
        lock_owner: Option<u64>,
        flags: u32,
    ) -> Result<usize> {
        match self.get_real_rootfs(inode)? {
            (Left(fs), idata) => {
                fs.read(ctx, idata.ino(), handle, w, size, offset, lock_owner, flags)
            }
            (Right(fs), idata) => {
                fs.read(ctx, idata.ino(), handle, w, size, offset, lock_owner, flags)
            }
        }
    }

    fn write(
        &self,
        ctx: &Context,
        inode: VfsInode,
        handle: u64,
        r: &mut dyn ZeroCopyReader,
        size: u32,
        offset: u64,
        lock_owner: Option<u64>,
        delayed_write: bool,
        flags: u32,
        fuse_flags: u32,
    ) -> Result<usize> {
        match self.get_real_rootfs(inode)? {
            (Left(fs), idata) => fs.write(
                ctx,
                idata.ino(),
                handle,
                r,
                size,
                offset,
                lock_owner,
                delayed_write,
                flags,
                fuse_flags,
            ),
            (Right(fs), idata) => fs.write(
                ctx,
                idata.ino(),
                handle,
                r,
                size,
                offset,
                lock_owner,
                delayed_write,
                flags,
                fuse_flags,
            ),
        }
    }

    fn flush(&self, ctx: &Context, inode: VfsInode, handle: u64, lock_owner: u64) -> Result<()> {
        let result = match self.get_real_rootfs(inode)? {
            (Left(fs), idata) => fs.flush(ctx, idata.ino(), handle, lock_owner),
            (Right(fs), idata) => fs.flush(ctx, idata.ino(), handle, lock_owner),
        };
        self.flush_result(result)
    }

    fn fsync(&self, ctx: &Context, inode: VfsInode, datasync: bool, handle: u64) -> Result<()> {
        ok_for_enosys(match self.get_real_rootfs(inode)? {
            (Left(fs), idata) => fs.fsync(ctx, idata.ino(), datasync, handle),
            (Right(fs), idata) => fs.fsync(ctx, idata.ino(), datasync, handle),
        })
    }

    fn fallocate(
        &self,
        ctx: &Context,
        inode: VfsInode,
        handle: u64,
        mode: u32,
        offset: u64,
        length: u64,
    ) -> Result<()> {
        let result = match self.get_real_rootfs(inode)? {
            (Left(fs), idata) => fs.fallocate(ctx, idata.ino(), handle, mode, offset, length),
            (Right(fs), idata) => fs.fallocate(ctx, idata.ino(), handle, mode, offset, length),
        };
        errno_for_enosys(result, UNSUPPORTED)
    }

    fn lseek(
        &self,
        ctx: &Context,
        inode: VfsInode,
        handle: u64,
        offset: u64,
        whence: u32,
    ) -> Result<u64> {
        let (fs, idata) = self.lseek_fs(inode)?;
        match fs.lseek(ctx, idata.ino(), handle, offset, whence) {
            // ENOSYS would turn LSEEK off for every mount. Answer as the kernel would then.
            Err(e) if e.raw_os_error() == Some(libc::ENOSYS) => {
                let (attr, _) = fs.getattr(ctx, idata.ino(), Some(handle))?;
                seek_without_holes(offset, whence, attr.st_size as u64)
            }
            result => result,
        }
    }

    fn release(
        &self,
        ctx: &Context,
        inode: VfsInode,
        flags: u32,
        handle: u64,
        flush: bool,
        flock_release: bool,
        lock_owner: Option<u64>,
    ) -> Result<()> {
        match self.get_real_rootfs(inode)? {
            (Left(fs), idata) => fs.release(
                ctx,
                idata.ino(),
                flags,
                handle,
                flush,
                flock_release,
                lock_owner,
            ),
            (Right(fs), idata) => fs.release(
                ctx,
                idata.ino(),
                flags,
                handle,
                flush,
                flock_release,
                lock_owner,
            ),
        }
    }

    fn statfs(&self, ctx: &Context, inode: VfsInode) -> Result<statvfs64> {
        match self.get_real_rootfs(inode)? {
            (Left(fs), idata) => fs.statfs(ctx, idata.ino()),
            (Right(fs), idata) => fs.statfs(ctx, idata.ino()),
        }
    }

    fn syncfs(&self, ctx: &Context, inode: VfsInode) -> Result<()> {
        if !inode.is_pseudo_fs() {
            return self.get_fs_by_idx(inode.fs_idx())?.syncfs(ctx, inode.ino());
        }
        // The kernel sends this for the root, which holds every backend. Sync them all.
        syncfs_result(self.mountpoints.load().values().map(|mnt| {
            self.get_fs_by_idx(mnt.fs_idx)
                .and_then(|fs| fs.syncfs(ctx, mnt.ino))
        }))
    }

    fn setxattr(
        &self,
        ctx: &Context,
        inode: VfsInode,
        name: &CStr,
        value: &[u8],
        flags: u32,
    ) -> Result<()> {
        let result = match self.get_real_rootfs(inode)? {
            (Left(fs), idata) => fs.setxattr(ctx, idata.ino(), name, value, flags),
            (Right(fs), idata) => fs.setxattr(ctx, idata.ino(), name, value, flags),
        };
        errno_for_enosys(result, UNSUPPORTED)
    }

    fn getxattr(
        &self,
        ctx: &Context,
        inode: VfsInode,
        name: &CStr,
        size: u32,
    ) -> Result<GetxattrReply> {
        let result = match self.get_real_rootfs(inode)? {
            (Left(fs), idata) => fs.getxattr(ctx, idata.ino(), name, size),
            (Right(fs), idata) => fs.getxattr(ctx, idata.ino(), name, size),
        };
        getxattr_result(result, name)
    }

    fn listxattr(&self, ctx: &Context, inode: VfsInode, size: u32) -> Result<ListxattrReply> {
        let result = match self.get_real_rootfs(inode)? {
            (Left(fs), idata) => fs.listxattr(ctx, idata.ino(), size),
            (Right(fs), idata) => fs.listxattr(ctx, idata.ino(), size),
        };
        errno_for_enosys(result, UNSUPPORTED)
    }

    fn removexattr(&self, ctx: &Context, inode: VfsInode, name: &CStr) -> Result<()> {
        let result = match self.get_real_rootfs(inode)? {
            (Left(fs), idata) => fs.removexattr(ctx, idata.ino(), name),
            (Right(fs), idata) => fs.removexattr(ctx, idata.ino(), name),
        };
        errno_for_enosys(result, UNSUPPORTED)
    }

    fn opendir(
        &self,
        ctx: &Context,
        inode: VfsInode,
        flags: u32,
    ) -> Result<(Option<VfsHandle>, OpenOptions)> {
        if self.opts.load().no_opendir {
            return Err(Error::from_raw_os_error(libc::ENOSYS));
        }
        match self.get_real_rootfs(inode)? {
            (Left(fs), idata) => fs.opendir(ctx, idata.ino(), flags),
            (Right(fs), idata) => fs.opendir(ctx, idata.ino(), flags),
        }
    }

    fn readdir(
        &self,
        ctx: &Context,
        inode: VfsInode,
        handle: u64,
        size: u32,
        offset: u64,
        add_entry: &mut dyn FnMut(DirEntry) -> Result<usize>,
    ) -> Result<()> {
        match self.get_real_rootfs(inode)? {
            (Left(fs), idata) => {
                self.readdir_pseudo(fs, idata, ctx, handle, size, offset, add_entry)
            }

            (Right(fs), idata) => fs.readdir(
                ctx,
                idata.ino(),
                handle,
                size,
                offset,
                &mut |mut dir_entry| {
                    let new_ino = self.convert_inode(idata.fs_idx(), dir_entry.ino)?;
                    dir_entry.ino = new_ino;
                    add_entry(dir_entry)
                },
            ),
        }
    }

    fn readdirplus(
        &self,
        ctx: &Context,
        inode: VfsInode,
        handle: u64,
        size: u32,
        offset: u64,
        add_entry: &mut dyn FnMut(DirEntry, Entry) -> Result<usize>,
    ) -> Result<()> {
        match self.get_real_rootfs(inode)? {
            (Left(fs), idata) => {
                self.readdirplus_pseudo(fs, idata, ctx, handle, size, offset, add_entry)
            }

            (Right(fs), idata) => fs.readdirplus(
                ctx,
                idata.ino(),
                handle,
                size,
                offset,
                &mut |mut dir_entry, entry| {
                    let entry = self.convert_backend_entry(idata, entry)?;
                    dir_entry.ino = entry.inode;
                    add_entry(dir_entry, entry)
                },
            ),
        }
    }

    fn fsyncdir(&self, ctx: &Context, inode: VfsInode, datasync: bool, handle: u64) -> Result<()> {
        ok_for_enosys(match self.get_real_rootfs(inode)? {
            (Left(fs), idata) => fs.fsyncdir(ctx, idata.ino(), datasync, handle),
            (Right(fs), idata) => fs.fsyncdir(ctx, idata.ino(), datasync, handle),
        })
    }

    fn releasedir(&self, ctx: &Context, inode: VfsInode, flags: u32, handle: u64) -> Result<()> {
        match self.get_real_rootfs(inode)? {
            (Left(fs), idata) => fs.releasedir(ctx, idata.ino(), flags, handle),
            (Right(fs), idata) => fs.releasedir(ctx, idata.ino(), flags, handle),
        }
    }

    fn access(&self, ctx: &Context, inode: VfsInode, mask: u32) -> Result<()> {
        access_result(match self.get_real_rootfs(inode)? {
            (Left(fs), idata) => fs.access(ctx, idata.ino(), mask),
            (Right(fs), idata) => fs.access(ctx, idata.ino(), mask),
        })
    }

    fn copy_file_range(
        &self,
        ctx: &Context,
        inode_in: VfsInode,
        fh_in: VfsHandle,
        offset_in: u64,
        inode_out: VfsInode,
        fh_out: VfsHandle,
        offset_out: u64,
        len: u64,
        flags: u64,
    ) -> Result<u32> {
        let (fs, idata_in, idata_out) = self.copy_file_range_fs(inode_in, inode_out)?;
        fs.copy_file_range(
            ctx,
            idata_in.ino(),
            fh_in,
            offset_in,
            idata_out.ino(),
            fh_out,
            offset_out,
            len,
            flags,
        )
        .map_err(copy_file_range_error)
    }

    fn notify_reply(
        &self,
        ctx: &Context,
        inode: VfsInode,
        unique: u64,
        offset: u64,
        size: u32,
        r: &mut dyn ZeroCopyReader,
    ) {
        // The pseudo file system has no regular files.
        if let Ok((Right(fs), idata)) = self.get_real_rootfs(inode) {
            fs.notify_reply(ctx, idata.ino(), unique, offset, size, r)
        }
    }

    fn poll(
        &self,
        ctx: &Context,
        inode: VfsInode,
        handle: u64,
        khandle: u64,
        flags: u32,
        events: u32,
    ) -> Result<u32> {
        match self.get_real_rootfs(inode)? {
            (Left(fs), idata) => fs.poll(ctx, idata.ino(), handle, khandle, flags, events),
            (Right(fs), idata) => fs.poll(ctx, idata.ino(), handle, khandle, flags, events),
        }
    }

    #[inline]
    fn id_remap(&self, ctx: &mut Context) -> Result<()> {
        // Without an inode there is no way to identify the target mount, so
        // fall back to the global id_mapping.
        self.remap_ctx_ids(ctx, self.id_mapping)
    }

    #[inline]
    fn id_remap_with_nodeid(&self, ctx: &mut Context, nodeid: Self::Inode) -> Result<()> {
        // Use the per-mount mapping identified by the fs_idx encoded in
        // nodeid, falling back to the global mapping for pseudo-fs
        // operations (fs_idx == 0).
        self.remap_ctx_ids(ctx, self.get_effective_id_mapping(nodeid.fs_idx()))
    }

    #[cfg(feature = "virtiofs")]
    fn setupmapping(
        &self,
        ctx: &Context,
        inode: VfsInode,
        handle: u64,
        foffset: u64,
        len: u64,
        flags: u64,
        moffset: u64,
        req: &mut dyn FsCacheReqHandler,
    ) -> Result<()> {
        match self.get_real_rootfs(inode)? {
            (Left(fs), idata) => {
                fs.setupmapping(ctx, idata.ino(), handle, foffset, len, flags, moffset, req)
            }
            (Right(fs), idata) => {
                fs.setupmapping(ctx, idata.ino(), handle, foffset, len, flags, moffset, req)
            }
        }
    }

    #[cfg(feature = "virtiofs")]
    fn removemapping(
        &self,
        ctx: &Context,
        inode: VfsInode,
        requests: Vec<virtio_fs::RemovemappingOne>,
        req: &mut dyn FsCacheReqHandler,
    ) -> Result<()> {
        match self.get_real_rootfs(inode)? {
            (Left(fs), idata) => fs.removemapping(ctx, idata.ino(), requests, req),
            (Right(fs), idata) => fs.removemapping(ctx, idata.ino(), requests, req),
        }
    }
}

/// Answers SEEK_DATA and SEEK_HOLE for a file of `size` bytes without holes, like the kernel's
/// `generic_file_llseek()`.
pub(super) fn seek_without_holes(offset: u64, whence: u32, size: u64) -> Result<u64> {
    match whence as i32 {
        libc::SEEK_DATA | libc::SEEK_HOLE if offset >= size => {
            Err(Error::from_raw_os_error(libc::ENXIO))
        }
        libc::SEEK_DATA => Ok(offset),
        libc::SEEK_HOLE => Ok(size),
        _ => Err(Error::from_raw_os_error(libc::EINVAL)),
    }
}

#[cfg(test)]
mod tests {
    use std::any::Any;

    use super::*;
    use crate::tests::FakeFileSystemOne;
    use std::ffi::CString;

    /// A backend that records its `copy_file_range()` calls. It fails them with `errno`, or
    /// copies `len` bytes when `errno` is 0.
    struct CopyFs {
        errno: i32,
        calls: Arc<Mutex<Vec<[u64; 8]>>>,
    }

    impl FileSystem for CopyFs {
        type Inode = u64;
        type Handle = u64;

        fn copy_file_range(
            &self,
            _ctx: &Context,
            inode_in: u64,
            fh_in: u64,
            offset_in: u64,
            inode_out: u64,
            fh_out: u64,
            offset_out: u64,
            len: u64,
            flags: u64,
        ) -> Result<u32> {
            let args = [
                inode_in, fh_in, offset_in, inode_out, fh_out, offset_out, len, flags,
            ];
            self.calls.lock().unwrap().push(args);
            match self.errno {
                0 => Ok(len as u32),
                errno => Err(Error::from_raw_os_error(errno)),
            }
        }
    }

    #[cfg(feature = "async-io")]
    impl AsyncFileSystem for CopyFs {}

    impl BackendFileSystem for CopyFs {
        fn mount(&self) -> Result<(Entry, u64)> {
            let root = Entry {
                inode: 1,
                ..Default::default()
            };
            Ok((root, 0))
        }

        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    /// Mounts a `CopyFs` at `path`, and returns its index and the calls it gets.
    fn mount_copy_fs(vfs: &Vfs, path: &str, errno: i32) -> (VfsIndex, Arc<Mutex<Vec<[u64; 8]>>>) {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let fs = CopyFs {
            errno,
            calls: calls.clone(),
        };
        (vfs.mount(Box::new(fs), path).unwrap(), calls)
    }

    /// Copies 4096 bytes from handle 10 at offset 100 to handle 20 at offset 200.
    fn copy(vfs: &Vfs, inode_in: VfsInode, inode_out: VfsInode) -> Result<u32> {
        let ctx = Context::default();
        vfs.copy_file_range(&ctx, inode_in, 10, 100, inode_out, 20, 200, 4096, 0)
    }

    fn errno(result: Result<u32>) -> Option<i32> {
        result.unwrap_err().raw_os_error()
    }

    #[test]
    fn test_copy_file_range_within_a_mount() {
        let vfs = Vfs::default();
        mount_copy_fs(&vfs, "/a", 0);
        let (b, calls) = mount_copy_fs(&vfs, "/b", 0);

        let copied = copy(&vfs, VfsInode::new(b, 5), VfsInode::new(b, 6)).unwrap();
        assert_eq!(copied, 4096);
        assert_eq!(*calls.lock().unwrap(), [[5, 10, 100, 6, 20, 200, 4096, 0]]);
    }

    #[test]
    fn test_copy_file_range_across_mounts() {
        let vfs = Vfs::default();
        let (a, _) = mount_copy_fs(&vfs, "/a", 0);
        let (b, _) = mount_copy_fs(&vfs, "/b", 0);

        let result = copy(&vfs, VfsInode::new(a, 5), VfsInode::new(b, 5));
        assert_eq!(errno(result), Some(COPY_CROSS_MOUNT));
    }

    #[test]
    fn test_copy_file_range_backend_errors() {
        let vfs = Vfs::default();
        let (a, _) = mount_copy_fs(&vfs, "/a", libc::ENOSYS);
        let (b, _) = mount_copy_fs(&vfs, "/b", libc::EBADF);

        let result = copy(&vfs, VfsInode::new(a, 5), VfsInode::new(a, 6));
        assert_eq!(errno(result), Some(COPY_UNSUPPORTED));
        let result = copy(&vfs, VfsInode::new(b, 5), VfsInode::new(b, 6));
        assert_eq!(errno(result), Some(libc::EBADF));
    }

    #[test]
    fn test_copy_file_range_pseudo_dirs() {
        let vfs = Vfs::default();
        let (idx, _) = mount_copy_fs(&vfs, "/x/y", 0);
        let file = VfsInode::new(idx, 5);

        // The root and /x, inode 2, are pseudo fs directories.
        for dir in [ROOT_ID, 2].map(VfsInode::from) {
            for (inode_in, inode_out) in [(dir, file), (file, dir), (dir, dir)] {
                let result = copy(&vfs, inode_in, inode_out);
                assert_eq!(errno(result), Some(libc::EISDIR));
            }
        }
    }

    #[test]
    fn test_id_remap_keeps_invalid_ids() {
        // A mapping whose range ends at u32::MAX.
        let vfs = Vfs::new(VfsOptions {
            id_mapping: (0, 1, u32::MAX),
            ..Default::default()
        });
        let mut ctx = Context {
            uid: u32::MAX,
            gid: u32::MAX,
            ..Default::default()
        };
        vfs.id_remap(&mut ctx).unwrap();
        assert_eq!((ctx.uid, ctx.gid), (u32::MAX, u32::MAX));
    }

    #[test]
    fn test_id_remap_reverse_direction_without_underflow() {
        let vfs = Vfs::new(VfsOptions {
            id_mapping: (0, 100000, 65536),
            ..Default::default()
        });

        let mut ctx = Context {
            uid: 100000,
            gid: 100123,
            pid: 1,
            supp_gid: None,
            ..Default::default()
        };

        vfs.id_remap(&mut ctx).unwrap();

        assert_eq!(ctx.uid, 0);
        assert_eq!(ctx.gid, 123);
    }

    #[test]
    fn test_id_remap_with_nodeid_fallback_to_global() {
        let vfs = Vfs::new(VfsOptions {
            id_mapping: (0, 100000, 65536),
            ..Default::default()
        });

        let mut ctx = Context {
            uid: 100000,
            gid: 100123,
            pid: 1,
            supp_gid: None,
            ..Default::default()
        };

        // fs_idx == 0 (pseudo fs) falls back to global mapping
        vfs.id_remap_with_nodeid(&mut ctx, VfsInode::from(0))
            .unwrap();

        assert_eq!(ctx.uid, 0);
        assert_eq!(ctx.gid, 123);
    }

    #[test]
    fn test_remap_ctx_supp_gid() {
        let vfs = Vfs::new(VfsOptions {
            id_mapping: (0, 100000, 65536),
            ..Default::default()
        });

        // An external gid inside the mapped range is translated to the
        // internal (host) namespace.  fs_idx 0 (pseudo fs) falls back to
        // the global mapping.
        let mut ctx = Context {
            uid: 100000,
            gid: 100123,
            pid: 1,
            supp_gid: Some(100123),
            ..Default::default()
        };
        vfs.remap_ctx_supp_gid(&mut ctx, 0);
        assert_eq!(ctx.supp_gid, Some(123));

        // An external gid outside the mapped range has no host counterpart
        // and is dropped instead of being adopted untranslated.
        ctx = Context {
            uid: 100000,
            gid: 100123,
            pid: 1,
            supp_gid: Some(5),
            ..Default::default()
        };
        vfs.remap_ctx_supp_gid(&mut ctx, 0);
        assert_eq!(ctx.supp_gid, None);

        // Without an id mapping the gid passes through unchanged.
        let vfs = Vfs::new(VfsOptions::default());
        ctx = Context {
            uid: 0,
            gid: 0,
            pid: 1,
            supp_gid: Some(123),
            ..Default::default()
        };
        vfs.remap_ctx_supp_gid(&mut ctx, 0);
        assert_eq!(ctx.supp_gid, Some(123));
    }

    #[test]
    fn test_remap_ctx_supplementary_groups() {
        let vfs = Vfs::new(VfsOptions {
            id_mapping: (0, 100000, 65536),
            ..Default::default()
        });

        // Groups inside the mapped range are translated to internal (host)
        // ids in order; groups outside the range have no host counterpart
        // and are dropped instead of being adopted untranslated.
        let mut ctx = Context {
            uid: 100000,
            gid: 100123,
            pid: 1,
            supplementary_groups: Some(vec![100123, 5, 165535, 100124]),
            ..Default::default()
        };
        vfs.id_remap(&mut ctx).unwrap();
        assert_eq!(ctx.supplementary_groups, Some(vec![123, 65535, 124]),);
        assert_eq!(ctx.uid, 0);
        assert_eq!(ctx.gid, 123);

        // An empty list stays empty, and a reversed mapping direction
        // (internal base above the external base) translates without
        // underflow.
        let vfs = Vfs::new(VfsOptions {
            id_mapping: (200000, 100000, 65536),
            ..Default::default()
        });
        let mut ctx = Context {
            uid: 100000,
            gid: 100500,
            pid: 1,
            supplementary_groups: Some(Vec::new()),
            ..Default::default()
        };
        vfs.id_remap(&mut ctx).unwrap();
        assert_eq!(ctx.supplementary_groups, Some(Vec::new()));

        ctx.supplementary_groups = Some(vec![100500, 99999]);
        vfs.id_remap(&mut ctx).unwrap();
        assert_eq!(ctx.supplementary_groups, Some(vec![200500]));

        // Without an id mapping the groups pass through unchanged, and
        // `None` never allocates a list.
        let vfs = Vfs::new(VfsOptions::default());
        let mut ctx = Context {
            uid: 0,
            gid: 0,
            pid: 1,
            supplementary_groups: Some(vec![123]),
            ..Default::default()
        };
        vfs.id_remap(&mut ctx).unwrap();
        assert_eq!(ctx.supplementary_groups, Some(vec![123]));

        ctx.supplementary_groups = None;
        vfs.id_remap(&mut ctx).unwrap();
        assert_eq!(ctx.supplementary_groups, None);
    }

    fn raw_errno<T>(result: Result<T>) -> Option<i32> {
        result.err().and_then(|e| e.raw_os_error())
    }

    #[test]
    fn test_xattr_name_with_slash() {
        let vfs = Vfs::new(VfsOptions::default());
        vfs.mount(Box::new(FakeFileSystemOne {}), "/x").unwrap();
        let ctx = Context::new();
        let x = vfs.lookup(&ctx, ROOT_ID.into(), &CString::new("x").unwrap());
        let inode = x.unwrap().inode.into();

        // Linux allows '/' in xattr names, so the requests reach the file system, whose
        // default handlers answer ENOSYS. Vfs turns that into ENOTSUP.
        let name = CString::new("user.a/b").unwrap();
        let unsupported = Some(UNSUPPORTED);
        assert_eq!(
            raw_errno(vfs.setxattr(&ctx, inode, &name, b"v", 0)),
            unsupported
        );
        assert_eq!(raw_errno(vfs.getxattr(&ctx, inode, &name, 0)), unsupported);
        assert_eq!(raw_errno(vfs.removexattr(&ctx, inode, &name)), unsupported);
    }

    #[test]
    fn test_enosys_per_mount() {
        let vfs = Vfs::new(VfsOptions {
            no_open: false,
            ..Default::default()
        });
        let idx = vfs.mount(Box::new(FakeFileSystemOne {}), "/x/y").unwrap();
        let ctx = Context::new();
        let (a, b) = (CString::new("a").unwrap(), CString::new("b").unwrap());
        #[cfg(target_os = "linux")]
        let acl = CString::new("system.posix_acl_access").unwrap();

        // FakeFileSystemOne and the pseudo fs answer these with the trait's ENOSYS, on which
        // the kernel would stop sending them for every mount. The pseudo fs has the root and
        // /x, inode 2.
        for inode in [VfsInode::new(idx, 5), ROOT_ID.into(), 2.into()] {
            let errnos = [
                raw_errno(vfs.fallocate(&ctx, inode, 0, 0, 0, 4096)),
                raw_errno(vfs.setxattr(&ctx, inode, &a, b"v", 0)),
                raw_errno(vfs.getxattr(&ctx, inode, &a, 0)),
                raw_errno(vfs.listxattr(&ctx, inode, 0)),
                raw_errno(vfs.removexattr(&ctx, inode, &a)),
            ];
            assert_eq!(errnos, [Some(UNSUPPORTED); 5]);
            #[cfg(target_os = "linux")]
            assert_eq!(
                raw_errno(vfs.getxattr(&ctx, inode, &acl, 0)),
                Some(libc::ENODATA)
            );

            vfs.flush(&ctx, inode, 0, 0).unwrap();
            vfs.fsync(&ctx, inode, false, 0).unwrap();
            vfs.fsyncdir(&ctx, inode, false, 0).unwrap();
            let access_errno = if cfg!(target_os = "macos") && !inode.is_pseudo_fs() {
                Some(libc::ENOSYS)
            } else {
                None
            };
            assert_eq!(
                raw_errno(vfs.access(&ctx, inode, libc::R_OK as u32)),
                access_errno
            );

            // Only Linux turns LINK and RENAME2 off.
            let (eperm, einval) = if cfg!(target_os = "linux") {
                (libc::EPERM, libc::EINVAL)
            } else {
                (libc::ENOSYS, libc::ENOSYS)
            };
            let link = vfs.link(&ctx, inode, inode, &b);
            assert_eq!(raw_errno(link), Some(eperm));
            let rename = vfs.rename(&ctx, inode, &a, inode, &b, RENAME_NOREPLACE);
            assert_eq!(raw_errno(rename), Some(einval));
            // The kernel turns nothing off for a RENAME without flags.
            let rename = vfs.rename(&ctx, inode, &a, inode, &b, 0);
            assert_eq!(raw_errno(rename), Some(libc::ENOSYS));
        }

        // The pseudo fs can't create files. A file system's ENOSYS still goes to the kernel,
        // which then uses MKNOD and OPEN.
        let args = CreateIn::default();
        let create = vfs.create(&ctx, ROOT_ID.into(), &a, args);
        assert_eq!(raw_errno(create), Some(libc::EACCES));
        let create = vfs.create(&ctx, VfsInode::new(idx, 1), &a, args);
        assert_eq!(raw_errno(create), Some(libc::ENOSYS));
    }

    #[test]
    fn test_flush_enosys_with_no_open() {
        // With no_open, FLUSH's ENOSYS goes to the kernel, which then stops sending it.
        let vfs = Vfs::default();
        let idx = vfs.mount(Box::new(FakeFileSystemOne {}), "/x").unwrap();

        let flush = vfs.flush(&Context::new(), VfsInode::new(idx, 5), 0, 0);
        assert_eq!(raw_errno(flush), Some(libc::ENOSYS));
    }

    /// A backend that records its `rename()` and `link()` calls, and lets them succeed.
    struct RenameFs {
        calls: RenameCalls,
    }

    type RenameCalls = Arc<Mutex<Vec<(&'static str, u64, u64, u32)>>>;

    impl FileSystem for RenameFs {
        type Inode = u64;
        type Handle = u64;

        fn rename(
            &self,
            _ctx: &Context,
            olddir: u64,
            _oldname: &CStr,
            newdir: u64,
            _newname: &CStr,
            flags: u32,
        ) -> Result<()> {
            let call = ("rename", olddir, newdir, flags);
            self.calls.lock().unwrap().push(call);
            Ok(())
        }

        fn link(&self, _ctx: &Context, inode: u64, newparent: u64, _name: &CStr) -> Result<Entry> {
            self.calls
                .lock()
                .unwrap()
                .push(("link", inode, newparent, 0));
            Ok(Entry {
                inode,
                ..Default::default()
            })
        }
    }

    #[cfg(feature = "async-io")]
    impl AsyncFileSystem for RenameFs {}

    impl BackendFileSystem for RenameFs {
        fn mount(&self) -> Result<(Entry, u64)> {
            let root = Entry {
                inode: 1,
                ..Default::default()
            };
            Ok((root, 0))
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    /// Mounts a `RenameFs` at `path`, and returns its index and the calls it gets.
    fn mount_rename_fs(vfs: &Vfs, path: &str) -> (VfsIndex, RenameCalls) {
        let calls = RenameCalls::default();
        let fs = RenameFs {
            calls: calls.clone(),
        };
        (vfs.mount(Box::new(fs), path).unwrap(), calls)
    }

    /// Renames "a" in `olddir` to "b" in `newdir`, and returns the errno.
    fn rename_errno(vfs: &Vfs, olddir: VfsInode, newdir: VfsInode, flags: u32) -> Option<i32> {
        let (a, b) = (CString::new("a").unwrap(), CString::new("b").unwrap());
        let result = vfs.rename(&Context::default(), olddir, &a, newdir, &b, flags);
        result.err().and_then(|e| e.raw_os_error())
    }

    /// Links `inode` as "b" in `newparent`, and returns the errno.
    fn link_errno(vfs: &Vfs, inode: VfsInode, newparent: VfsInode) -> Option<i32> {
        let b = CString::new("b").unwrap();
        let result = vfs.link(&Context::default(), inode, newparent, &b);
        result.err().and_then(|e| e.raw_os_error())
    }

    #[test]
    fn test_rename_link_within_a_mount() {
        let vfs = Vfs::default();
        // /a comes first, so the test catches calls that go to the wrong backend.
        mount_rename_fs(&vfs, "/a");
        let (b, calls) = mount_rename_fs(&vfs, "/b");
        let (dir, other_dir, file) = (
            VfsInode::new(b, 5),
            VfsInode::new(b, 6),
            VfsInode::new(b, 7),
        );

        assert_eq!(rename_errno(&vfs, dir, other_dir, RENAME_NOREPLACE), None);
        assert_eq!(link_errno(&vfs, file, other_dir), None);
        assert_eq!(
            *calls.lock().unwrap(),
            [("rename", 5, 6, RENAME_NOREPLACE), ("link", 7, 6, 0)]
        );
    }

    #[test]
    fn test_rename_link_across_mounts() {
        let vfs = Vfs::default();
        let (a, a_calls) = mount_rename_fs(&vfs, "/x/a");
        let (b, b_calls) = mount_rename_fs(&vfs, "/x/b");
        let (in_a, in_b) = (VfsInode::new(a, 5), VfsInode::new(b, 5));
        // The root and /x, inode 2, are pseudo fs directories.
        let (root, x) = (VfsInode::from(ROOT_ID), VfsInode::from(2));

        for (from, to) in [(in_a, in_b), (in_a, root), (x, in_b)] {
            for flags in [0, RENAME_NOREPLACE, RENAME_EXCHANGE] {
                assert_eq!(rename_errno(&vfs, from, to, flags), Some(libc::EXDEV));
            }
            assert_eq!(link_errno(&vfs, from, to), Some(libc::EXDEV));
        }
        assert!(a_calls.lock().unwrap().is_empty());
        assert!(b_calls.lock().unwrap().is_empty());
    }

    /// A backend whose files are 8192 bytes long. Its `lseek()` fails with `errno`, or answers
    /// the offset plus one when `errno` is 0. It records the inode and handle of each call.
    struct SeekFs {
        errno: i32,
        calls: SeekCalls,
    }

    type SeekCalls = Arc<Mutex<Vec<(&'static str, u64, Option<u64>)>>>;

    impl FileSystem for SeekFs {
        type Inode = u64;
        type Handle = u64;

        fn getattr(
            &self,
            _ctx: &Context,
            inode: u64,
            handle: Option<u64>,
        ) -> Result<(stat64, Duration)> {
            self.calls.lock().unwrap().push(("getattr", inode, handle));
            let attr = Attr {
                size: 8192,
                ..Default::default()
            };
            Ok((attr.into(), Duration::from_secs(1)))
        }

        fn lseek(
            &self,
            _ctx: &Context,
            inode: u64,
            handle: u64,
            offset: u64,
            _whence: u32,
        ) -> Result<u64> {
            self.calls
                .lock()
                .unwrap()
                .push(("lseek", inode, Some(handle)));
            match self.errno {
                0 => Ok(offset + 1),
                errno => Err(Error::from_raw_os_error(errno)),
            }
        }
    }

    #[cfg(feature = "async-io")]
    impl AsyncFileSystem for SeekFs {}

    impl BackendFileSystem for SeekFs {
        fn mount(&self) -> Result<(Entry, u64)> {
            let root = Entry {
                inode: 1,
                ..Default::default()
            };
            Ok((root, 0))
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    /// Mounts a `SeekFs` at `path`, and returns its index and the calls it gets.
    fn mount_seek_fs(vfs: &Vfs, path: &str, errno: i32) -> (VfsIndex, SeekCalls) {
        let calls = SeekCalls::default();
        let fs = SeekFs {
            errno,
            calls: calls.clone(),
        };
        (vfs.mount(Box::new(fs), path).unwrap(), calls)
    }

    /// A Vfs that doesn't offer the writeback cache, so it forwards LSEEK except on macOS.
    fn vfs_without_writeback() -> Vfs {
        Vfs::new(VfsOptions {
            out_opts: FsOptions::empty(),
            ..Default::default()
        })
    }

    /// Seeks with handle 10, and returns the offset or the errno.
    fn seek(vfs: &Vfs, inode: VfsInode, offset: u64, whence: i32) -> std::result::Result<u64, i32> {
        vfs.lseek(&Context::default(), inode, 10, offset, whence as u32)
            .map_err(|e| e.raw_os_error().unwrap())
    }

    #[test]
    #[cfg(not(target_os = "macos"))]
    fn test_lseek_forwarded() {
        let vfs = vfs_without_writeback();
        mount_seek_fs(&vfs, "/a", 0);
        let (b, calls) = mount_seek_fs(&vfs, "/b", 0);

        assert_eq!(
            seek(&vfs, VfsInode::new(b, 5), 100, libc::SEEK_DATA),
            Ok(101)
        );
        assert_eq!(*calls.lock().unwrap(), [("lseek", 5, Some(10))]);
    }

    /// Checks that `vfs` answers LSEEK with ENOSYS without asking the file system.
    fn assert_lseek_not_forwarded(vfs: Vfs) {
        let (idx, calls) = mount_seek_fs(&vfs, "/a", 0);

        assert_eq!(
            seek(&vfs, VfsInode::new(idx, 5), 0, libc::SEEK_DATA),
            Err(libc::ENOSYS)
        );
        assert!(calls.lock().unwrap().is_empty());
    }

    #[test]
    fn test_lseek_writeback_cache() {
        assert_lseek_not_forwarded(Vfs::new(VfsOptions {
            out_opts: FsOptions::WRITEBACK_CACHE,
            ..Default::default()
        }));
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn test_lseek_macos() {
        // macOS answers ENOSYS without the writeback cache too.
        assert_lseek_not_forwarded(vfs_without_writeback());
    }

    #[test]
    #[cfg(not(target_os = "macos"))]
    fn test_lseek_backend_errors() {
        let vfs = vfs_without_writeback();
        let (idx, _) = mount_seek_fs(&vfs, "/a", libc::ENXIO);

        assert_eq!(
            seek(&vfs, VfsInode::new(idx, 5), 0, libc::SEEK_DATA),
            Err(libc::ENXIO)
        );
    }

    #[test]
    #[cfg(not(target_os = "macos"))]
    fn test_lseek_backend_without_lseek() {
        let vfs = vfs_without_writeback();
        let (idx, calls) = mount_seek_fs(&vfs, "/a", libc::ENOSYS);
        let file = VfsInode::new(idx, 5);

        // The whole file is data, followed by the hole at its end.
        assert_eq!(seek(&vfs, file, 100, libc::SEEK_DATA), Ok(100));
        assert_eq!(seek(&vfs, file, 100, libc::SEEK_HOLE), Ok(8192));
        assert_eq!(seek(&vfs, file, 8192, libc::SEEK_DATA), Err(libc::ENXIO));
        assert_eq!(seek(&vfs, file, 8192, libc::SEEK_HOLE), Err(libc::ENXIO));
        assert_eq!(seek(&vfs, file, 0, libc::SEEK_END), Err(libc::EINVAL));
        // The size comes from the open file, as when the kernel asks for it.
        assert_eq!(
            calls.lock().unwrap()[..2],
            [("lseek", 5, Some(10)), ("getattr", 5, Some(10))]
        );
    }

    #[test]
    #[cfg(not(target_os = "macos"))]
    fn test_lseek_pseudo_dirs() {
        let vfs = vfs_without_writeback();
        mount_seek_fs(&vfs, "/x/y", 0);

        // The root and /x, inode 2, are pseudo fs directories.
        for dir in [ROOT_ID, 2].map(VfsInode::from) {
            assert_eq!(seek(&vfs, dir, 0, libc::SEEK_DATA), Err(libc::EINVAL));
        }
    }
}
