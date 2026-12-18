// Copyright 2020-2022 Ant Group. All rights reserved.
//
// SPDX-License-Identifier: Apache-2.0
//

#[cfg(all(feature = "fusedev", target_os = "linux"))]
#[macro_use]
extern crate log;

mod example;

#[cfg(all(feature = "fusedev", target_os = "linux"))]
mod fusedev_tests {
    use std::ffi::{CStr, CString};
    use std::fs::File;
    use std::io::Result;
    use std::num::NonZeroUsize;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::FileExt;
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::CommandExt;
    use std::path::Path;
    use std::process::Command;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    use fuse_backend_rs::abi::fuse_abi::{
        stat64, InHeader, Opcode, OutHeader, SetattrValid, ROOT_ID,
    };
    use fuse_backend_rs::api::filesystem::{Context, Entry, FileSystem};
    use fuse_backend_rs::api::server::{MetricsHook, Server};
    use fuse_backend_rs::api::{BackendFileSystem, Vfs, VfsOptions};
    use fuse_backend_rs::overlayfs::{self, BoxedLayer, OverlayFs};
    use fuse_backend_rs::passthrough::{self, Config, PassthroughFs};
    use fuse_backend_rs::transport::FuseSession;
    use nix::errno::Errno;
    use nix::mount::MsFlags;
    use nix::sys::mman::{mmap, munmap, MapFlags, ProtFlags};
    use vmm_sys_util::tempdir::TempDir;

    use crate::example::passthroughfs;
    use fuse_backend_rs::abi::fuse_abi::FsOptions;

    fn validate_two_git_directory(src: &str, dest: &str) -> bool {
        let str = format!(
            "cd {}; git config --global --add safe.directory {}; git ls-files; cd - > /dev/null",
            src, src
        );
        let src_files = exec(str.as_str()).unwrap();
        let str = format!(
            "cd {}; git config --global --add safe.directory {}; git ls-files; cd - > /dev/null",
            dest, dest
        );
        let dest_files = exec(str.as_str()).unwrap();
        if src_files != dest_files {
            error!(
                "src {}:\n{}\ndest {}:\n{}",
                src, src_files, dest, dest_files
            );
            return false;
        }

        let src_md5 = exec(
            format!(
                "cd {}; git ls-files --recurse-submodules | grep --invert-match rust-vmm-ci | xargs md5sum; cd - > /dev/null",
                src
            )
            .as_str(),
        )
        .unwrap();
        let dest_md5 = exec(
            format!(
                "cd {}; git ls-files --recurse-submodules | grep --invert-match rust-vmm-ci | xargs md5sum; cd - > /dev/null",
                dest
            )
            .as_str(),
        )
        .unwrap();
        if src_md5 != dest_md5 {
            error!("src {}:\n{}\ndest {}:\n{}", src, src_md5, dest, dest_md5,);
            return false;
        }

        return true;
    }

    fn exec(cmd: &str) -> Result<String> {
        debug!("exec: {}", cmd);
        let output = Command::new("sh")
            .arg("-c")
            .arg(cmd)
            .env("RUST_BACKTRACE", "1")
            .output()?;

        if !output.status.success() || output.stderr.len() > 0 {
            let msg = std::str::from_utf8(&output.stderr).unwrap();
            panic!("exec failed: {}: {}", cmd, msg);
        }
        let stdout = std::str::from_utf8(&output.stdout).unwrap();

        return Ok(stdout.to_string());
    }

    /// Validates that the mounted filesystem has the expected mount flags
    fn validate_mount_flags(mountpoint: &str, expected_flags: MsFlags) -> bool {
        // Use findmnt to get the mount flags
        let cmd = format!("findmnt -no OPTIONS {}", mountpoint);
        let output = match exec(&cmd) {
            Ok(out) => out,
            Err(_) => return false,
        };

        // Convert the expected flags to a string representation
        let expected_flags_str = msflags_to_string_set(expected_flags);

        // Check if all expected flags are present in the output
        for flag in expected_flags_str {
            if !output.contains(&flag) {
                error!(
                    "Expected flag '{}' not found in mount options: {}",
                    flag, output
                );
                return false;
            }
        }

        true
    }

    /// Converts MsFlags to a set of string representations
    fn msflags_to_string_set(flags: MsFlags) -> Vec<String> {
        let mut result = Vec::new();

        if flags.contains(MsFlags::MS_RDONLY) {
            result.push("ro".to_string());
        }
        if flags.contains(MsFlags::MS_NOSUID) {
            result.push("nosuid".to_string());
        }
        if flags.contains(MsFlags::MS_NODEV) {
            result.push("nodev".to_string());
        }
        if flags.contains(MsFlags::MS_NOEXEC) {
            result.push("noexec".to_string());
        }
        if flags.contains(MsFlags::MS_SYNCHRONOUS) {
            result.push("sync".to_string());
        }
        if flags.contains(MsFlags::MS_NOATIME) {
            result.push("noatime".to_string());
        }

        result
    }

    fn running_as_root() -> bool {
        unsafe { libc::geteuid() == 0 }
    }

    fn kernel_release() -> String {
        std::fs::read_to_string("/proc/sys/kernel/osrelease")
            .map(|release| release.trim().to_string())
            .unwrap_or_else(|_| "unknown".to_string())
    }

    fn kernel_at_least(major: u32, minor: u32) -> bool {
        let release = kernel_release();
        let mut fields = release.split('.');
        match (
            fields.next().and_then(|f| f.parse::<u32>().ok()),
            fields.next().and_then(|f| f.parse::<u32>().ok()),
        ) {
            (Some(kmaj), Some(kmin)) => (kmaj, kmin) >= (major, minor),
            _ => false,
        }
    }

    #[test]
    #[ignore] // it depends on privileged mode to pass through /dev/fuse
    fn integration_test_tree_gitrepo() -> Result<()> {
        // test the fuse-rs repository
        let src = Path::new(".").canonicalize().unwrap();
        let src_dir = src.to_str().unwrap();
        let tmp_dir = TempDir::new().unwrap();
        let mnt_dir = tmp_dir.as_path().to_str().unwrap();
        info!(
            "test passthroughfs src {:?} mountpoint {}",
            src_dir, mnt_dir
        );

        let mut daemon = passthroughfs::Daemon::new(src_dir, mnt_dir, 2).unwrap();
        daemon.mount().unwrap();
        std::thread::sleep(std::time::Duration::from_secs(1));
        assert!(validate_two_git_directory(src_dir, mnt_dir));
        daemon.umount().unwrap();
        Ok(())
    }

    #[test]
    #[ignore]
    fn integration_test_mount_flags() -> Result<()> {
        // Test custom mount flags
        let src = Path::new(".").canonicalize().unwrap();
        let src_dir = src.to_str().unwrap();
        let tmp_dir = TempDir::new().unwrap();
        let mnt_dir = tmp_dir.as_path().to_str().unwrap();
        info!("test mount flags src {:?} mountpoint {}", src_dir, mnt_dir);

        // Create a set of custom mount flags
        let custom_flags = MsFlags::MS_NODEV | MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC;

        let mut daemon = passthroughfs::Daemon::new(src_dir, mnt_dir, 2).unwrap();

        // Set the custom mount flags
        daemon.set_mount_flags(custom_flags);

        // Mount the filesystem
        daemon.mount().unwrap();

        // Wait for the mount to complete
        std::thread::sleep(std::time::Duration::from_millis(100));

        // Validate that the mounted filesystem has the expected flags
        assert!(validate_mount_flags(mnt_dir, custom_flags));

        // Unmount the filesystem
        daemon.umount().unwrap();

        Ok(())
    }

    // Group of the setgid directory in the FUSE_CREATE_SUPP_GROUP tests, used
    // as a supplementary group of the unprivileged creator.  It must not be a
    // group of the daemon itself, otherwise the create would succeed without
    // the extension.
    const SUPP_GID: libc::gid_t = 12345;

    /// Whether the FUSE_CREATE_SUPP_GROUP test `name` can run here.  It needs
    /// root (CAP_SETGID/CAP_CHOWN) and a kernel >= 6.3, both of which the
    /// GitHub CI runners provide.
    fn can_test_create_supp_group(name: &str) -> bool {
        if !running_as_root() {
            eprintln!("skipping {}: not running as root", name);
            return false;
        }
        if !kernel_at_least(6, 3) {
            eprintln!(
                "skipping {}: kernel {} does not support FUSE_CREATE_SUPP_GROUP (needs >= 6.3)",
                name,
                kernel_release()
            );
            return false;
        }
        true
    }

    /// Creates `root/setgid-dir`, a setgid directory owned by root:SUPP_GID
    /// with mode 2770, so only group members may create entries in it, and
    /// lets the unprivileged creator traverse `root`.
    fn make_setgid_dir(root: &Path) {
        let setgid_dir = root.join("setgid-dir");
        std::fs::create_dir(&setgid_dir).unwrap();
        let setgid_dir_c = CString::new(setgid_dir.as_os_str().as_bytes()).unwrap();
        assert_eq!(
            unsafe { libc::chown(setgid_dir_c.as_ptr(), 0, SUPP_GID) },
            0,
            "failed to chown the setgid directory"
        );
        std::fs::set_permissions(&setgid_dir, std::fs::Permissions::from_mode(0o2770)).unwrap();
        std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// Creates `mnt/setgid-dir/file` as nobody, with SUPP_GID as its only
    /// supplementary group, and checks that the create succeeds.
    fn create_as_supp_group_member(mnt: &str) {
        // nobody's primary group differs from SUPP_GID.
        let uid: libc::uid_t = 65534;
        let mut cmd = Command::new("touch");
        cmd.arg(format!("{}/setgid-dir/file", mnt));
        unsafe {
            cmd.pre_exec(move || {
                // Add SUPP_GID to the supplementary groups while the process
                // still has CAP_SETGID, then drop all privileges.
                let groups = [SUPP_GID];
                if libc::setgroups(1, groups.as_ptr()) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::setresgid(uid, uid, uid) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::setresuid(uid, uid, uid) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let status = cmd.status().unwrap();
        assert!(
            status.success(),
            "create through the FUSE mount failed: {}",
            status
        );
    }

    #[test]
    #[ignore] // it depends on privileged mode to pass through /dev/fuse
    fn integration_test_create_supp_group() -> Result<()> {
        // End-to-end test for FUSE_CREATE_SUPP_GROUP: an unprivileged
        // process creates a file through the FUSE mount inside a setgid
        // directory whose group is only in the creator's supplementary
        // groups.  The kernel (>= 6.3) sends that group in a
        // FUSE_EXT_GROUPS extension, and the server must temporarily
        // adopt it, so that the create succeeds and the new file inherits
        // the group of the setgid directory.  Without the extension the
        // server-side create fails with EACCES, since the server adopts
        // the creator's credentials, which lack the directory's group.
        if !can_test_create_supp_group("integration_test_create_supp_group") {
            return Ok(());
        }

        let src_dir = TempDir::new().unwrap();
        let mnt_dir = TempDir::new().unwrap();
        let src = src_dir.as_path().to_str().unwrap().to_string();
        let mnt = mnt_dir.as_path().to_str().unwrap().to_string();
        make_setgid_dir(src_dir.as_path());

        let mut daemon = passthroughfs::Daemon::new(&src, &mnt, 1).unwrap();
        daemon.mount().unwrap();
        create_as_supp_group_member(&mnt);

        // The file must have been created on the source side with the group
        // of the setgid directory.
        let md = std::fs::metadata(src_dir.as_path().join("setgid-dir/file")).unwrap();
        assert_eq!(md.gid(), SUPP_GID);

        daemon.umount().unwrap();
        Ok(())
    }

    #[test]
    #[ignore] // it depends on privileged mode to pass through /dev/fuse
    fn integration_test_overlay_create_supp_group() -> Result<()> {
        // integration_test_create_supp_group on a standalone OverlayFs,
        // which has to negotiate FUSE_CREATE_SUPP_GROUP itself instead of
        // relying on a Vfs.  The setgid directory is in the upper layer, so
        // the create needs no copy-up.
        if !can_test_create_supp_group("integration_test_overlay_create_supp_group") {
            return Ok(());
        }

        let upper_dir = TempDir::new().unwrap();
        let lower_dir = TempDir::new().unwrap();
        let mnt_dir = TempDir::new().unwrap();
        let mnt = mnt_dir.as_path().to_str().unwrap().to_string();
        make_setgid_dir(upper_dir.as_path());

        let layer = |dir: &TempDir| -> Arc<BoxedLayer> {
            let fs = PassthroughFs::<()>::new(passthrough::Config {
                root_dir: dir.as_path().to_str().unwrap().to_string(),
                xattr: true,
                ..Default::default()
            })
            .unwrap();
            fs.import().unwrap();
            Arc::new(Box::new(fs))
        };
        let config = overlayfs::config::Config {
            do_import: true,
            ..Default::default()
        };
        let fs = OverlayFs::new(Some(layer(&upper_dir)), vec![layer(&lower_dir)], config)?;

        let mut daemon = passthroughfs::Daemon::with_fs(fs, &mnt, 1);
        daemon.mount().unwrap();
        create_as_supp_group_member(&mnt);

        let md = std::fs::metadata(upper_dir.as_path().join("setgid-dir/file")).unwrap();
        assert_eq!(md.gid(), SUPP_GID);

        daemon.umount().unwrap();
        Ok(())
    }

    /// Opens an unnamed file in `dir` with O_TMPFILE and `extra` flags.
    fn open_tmpfile(dir: &Path, extra: i32) -> Result<std::fs::File> {
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_TMPFILE | extra)
            .mode(0o600)
            .open(dir)
    }

    /// Gives the unnamed `file` the name `path`, like `linkat(2)` documents for O_TMPFILE.
    fn link_tmpfile(file: &std::fs::File, path: &Path) -> nix::Result<()> {
        use nix::fcntl::{AtFlags, AT_FDCWD};
        use std::os::fd::AsRawFd;

        let fd_path = Path::new("/proc/self/fd").join(file.as_raw_fd().to_string());
        nix::unistd::linkat(
            AT_FDCWD,
            fd_path.as_path(),
            AT_FDCWD,
            path,
            AtFlags::AT_SYMLINK_FOLLOW,
        )
    }

    #[test]
    #[ignore] // it depends on privileged mode to pass through /dev/fuse
    fn integration_test_tmpfile() -> Result<()> {
        // An O_TMPFILE open sends FUSE_TMPFILE. Without a reply to it, the open fails with
        // EOPNOTSUPP.
        if !kernel_at_least(6, 1) {
            eprintln!(
                "skipping integration_test_tmpfile: kernel {} does not send FUSE_TMPFILE (needs >= 6.1)",
                kernel_release()
            );
            return Ok(());
        }

        let src_dir = TempDir::new().unwrap();
        let mnt_dir = TempDir::new().unwrap();
        let src = src_dir.as_path().to_str().unwrap().to_string();
        let mnt = mnt_dir.as_path().to_str().unwrap().to_string();
        let mut daemon = passthroughfs::Daemon::new(&src, &mnt, 1).unwrap();
        daemon.mount().unwrap();

        let mut file =
            open_tmpfile(mnt_dir.as_path(), 0).expect("O_TMPFILE open through the mount");
        std::io::Write::write_all(&mut file, b"data").unwrap();
        assert_eq!(std::fs::read_dir(src_dir.as_path()).unwrap().count(), 0);
        link_tmpfile(&file, &mnt_dir.as_path().join("linked")).expect("linkat of the tmpfile");
        drop(file);
        assert_eq!(
            std::fs::read(src_dir.as_path().join("linked")).unwrap(),
            b"data"
        );

        // With O_EXCL the file can never get a name.
        let file = open_tmpfile(mnt_dir.as_path(), libc::O_EXCL).unwrap();
        let err = link_tmpfile(&file, &mnt_dir.as_path().join("excl")).unwrap_err();
        assert_eq!(err, nix::errno::Errno::ENOENT);
        drop(file);

        daemon.umount().unwrap();
        Ok(())
    }

    #[test]
    #[ignore] // it depends on privileged mode to pass through /dev/fuse, and takes 15 to 30 s
    fn integration_test_request_timeout() -> Result<()> {
        use fuse_backend_rs::abi::fuse_abi::stat64;
        use fuse_backend_rs::api::filesystem::{Context, Entry, FileSystem};
        use fuse_backend_rs::api::server::Server;
        use fuse_backend_rs::transport::{FuseSession, SyncFuseServing, SyncServingConfig};
        use std::ffi::CStr;
        use std::sync::{mpsc, Arc, Mutex};
        use std::time::{Duration, Instant};

        // A lookup that hangs past the request timeout gets the connection aborted.
        if !running_as_root() {
            eprintln!("skipping integration_test_request_timeout: not running as root");
            return Ok(());
        }
        if !kernel_at_least(6, 15) {
            eprintln!(
                "skipping integration_test_request_timeout: kernel {} has no request timeouts",
                kernel_release()
            );
            return Ok(());
        }

        // Answers GETATTR on the root and hangs in LOOKUP until the test is done.
        struct HangFs(Mutex<mpsc::Receiver<()>>);
        impl FileSystem for HangFs {
            type Inode = u64;
            type Handle = u64;

            fn lookup(&self, _: &Context, _: u64, _: &CStr) -> std::io::Result<Entry> {
                let _ = self
                    .0
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(120));
                Err(std::io::Error::from_raw_os_error(libc::ENOENT))
            }

            fn getattr(
                &self,
                _: &Context,
                inode: u64,
                _: Option<u64>,
            ) -> std::io::Result<(stat64, Duration)> {
                // SAFETY: `stat64` is plain old data, so all zeroes is a valid value.
                let mut st: stat64 = unsafe { std::mem::zeroed() };
                st.st_ino = inode;
                st.st_mode = libc::S_IFDIR | 0o755;
                st.st_nlink = 2;
                Ok((st, Duration::from_secs(60)))
            }
        }

        let (done, rx) = mpsc::channel();
        let server = Arc::new(Server::new(HangFs(Mutex::new(rx))));
        // The kernel raises this to 15 s.
        server.set_request_timeout(1);
        let mnt_dir = TempDir::new().unwrap();
        let mut se = FuseSession::new(mnt_dir.as_path(), "timeout", "", false).unwrap();
        se.mount().unwrap();
        let serving = SyncFuseServing::new(se, server, SyncServingConfig::default()).unwrap();

        let start = Instant::now();
        let err = std::fs::metadata(mnt_dir.as_path().join("hang")).unwrap_err();
        let elapsed = start.elapsed();
        done.send(()).unwrap();
        drop(serving);
        // The session doesn't unmount an aborted connection.
        let _ = nix::mount::umount2(mnt_dir.as_path(), nix::mount::MntFlags::MNT_DETACH);
        assert!(
            matches!(
                err.raw_os_error(),
                Some(libc::ECONNABORTED | libc::ENOTCONN)
            ),
            "{}",
            err
        );
        assert!(
            elapsed >= Duration::from_secs(15) && elapsed < Duration::from_secs(40),
            "aborted after {:?}",
            elapsed
        );
        Ok(())
    }

    #[test]
    #[ignore] // it depends on privileged mode to pass through /dev/fuse
    fn integration_test_statx_btime() -> Result<()> {
        // A statx(2) that asks for the birth time sends FUSE_STATX. Without a reply to it, the
        // kernel answers from GETATTR, which has no birth time.
        if !kernel_at_least(6, 6) {
            eprintln!(
                "skipping integration_test_statx_btime: kernel {} does not send FUSE_STATX (needs >= 6.6)",
                kernel_release()
            );
            return Ok(());
        }

        let src_dir = TempDir::new().unwrap();
        let mnt_dir = TempDir::new().unwrap();
        let src = src_dir.as_path().to_str().unwrap().to_string();
        let mnt = mnt_dir.as_path().to_str().unwrap().to_string();
        let src_file = src_dir.as_path().join("file");
        std::fs::write(&src_file, b"data").unwrap();
        let Ok(btime) = std::fs::metadata(&src_file).and_then(|md| md.created()) else {
            eprintln!(
                "skipping integration_test_statx_btime: {} has no birth times",
                src
            );
            return Ok(());
        };

        let mut daemon = passthroughfs::Daemon::new(&src, &mnt, 1).unwrap();
        daemon.mount().unwrap();
        let created = std::fs::metadata(mnt_dir.as_path().join("file")).and_then(|md| md.created());
        daemon.umount().unwrap();
        assert_eq!(created.expect("birth time through the mount"), btime);
        Ok(())
    }

    #[test]
    #[ignore] // it depends on privileged mode to pass through /dev/fuse
    fn integration_test_idmapped_mount() -> Result<()> {
        use fuse_backend_rs::api::server::Server;
        use fuse_backend_rs::passthrough::{Config, PassthroughFs};
        use fuse_backend_rs::transport::{FuseSession, SyncFuseServing, SyncServingConfig};
        use nix::errno::Errno;
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        use std::sync::Arc;

        // Root creates a file through an idmapped mount of the FUSE mount, and the backing
        // file gets the owner that the idmapping gives root.
        if !running_as_root() {
            eprintln!("skipping integration_test_idmapped_mount: not running as root");
            return Ok(());
        }
        if !kernel_at_least(6, 12) {
            eprintln!(
                "skipping integration_test_idmapped_mount: kernel {} can't idmap FUSE mounts",
                kernel_release()
            );
            return Ok(());
        }

        let src_dir = TempDir::new().unwrap();
        let mnt_dir = TempDir::new().unwrap();
        let idmapped_dir = TempDir::new().unwrap();
        // The kernel lets nobody write to a directory whose owner the idmapping doesn't map.
        std::os::unix::fs::chown(src_dir.as_path(), Some(1000), Some(1000))?;

        let fs = PassthroughFs::<()>::new(Config {
            root_dir: src_dir.as_path().to_str().unwrap().to_string(),
            allow_idmap: true,
            ..Default::default()
        })
        .unwrap();
        let mut se = FuseSession::new(mnt_dir.as_path(), "idmap", "", false).unwrap();
        se.mount().unwrap();
        let server = Arc::new(Server::new(fs));
        let serving = SyncFuseServing::new(se, server, SyncServingConfig::default()).unwrap();
        // Idmapping fails until the INIT reply, and opening the root waits for it.
        std::fs::read_dir(mnt_dir.as_path())?;

        // A user namespace whose uid and gid 1000 are 0 outside it. Through a mount idmapped
        // with it, what uid 1000 owns shows as owned by root, and what root creates gets uid
        // 1000.
        let mut cmd = Command::new("sleep");
        cmd.arg("60");
        // SAFETY: the closure only calls unshare(), which is async-signal-safe.
        unsafe {
            cmd.pre_exec(|| {
                Errno::result(libc::unshare(libc::CLONE_NEWUSER))?;
                Ok(())
            });
        }
        let mut child = cmd.spawn()?;
        let pid = child.id();

        let empty = CString::default();
        let mnt = CString::new(mnt_dir.as_path().as_os_str().as_bytes()).unwrap();
        let idmapped = CString::new(idmapped_dir.as_path().as_os_str().as_bytes()).unwrap();
        // Map the child's user namespace, then clone the FUSE mount, idmap the clone with that
        // namespace and attach it. The child is killed after this whether or not it fails.
        let idmap = || -> Result<()> {
            std::fs::write(format!("/proc/{pid}/uid_map"), "1000 0 1")?;
            std::fs::write(format!("/proc/{pid}/gid_map"), "1000 0 1")?;
            let userns = std::fs::File::open(format!("/proc/{pid}/ns/user"))?;
            let attr = libc::mount_attr {
                attr_set: libc::MOUNT_ATTR_IDMAP,
                attr_clr: 0,
                propagation: 0,
                userns_fd: userns.as_raw_fd() as u64,
            };
            // SAFETY: the paths and `attr` outlive the calls.
            let fd = Errno::result(unsafe {
                libc::syscall(
                    libc::SYS_open_tree,
                    libc::AT_FDCWD,
                    mnt.as_ptr(),
                    libc::OPEN_TREE_CLONE | libc::OPEN_TREE_CLOEXEC,
                )
            })?;
            // SAFETY: open_tree() returned a new fd, which nothing else owns.
            let tree = unsafe { OwnedFd::from_raw_fd(fd as i32) };
            // SAFETY: `tree` is open, and the path and `attr` outlive the call.
            Errno::result(unsafe {
                libc::syscall(
                    libc::SYS_mount_setattr,
                    tree.as_raw_fd(),
                    empty.as_ptr(),
                    libc::AT_EMPTY_PATH,
                    &attr,
                    std::mem::size_of::<libc::mount_attr>(),
                )
            })?;
            // SAFETY: `tree` is open, and the paths outlive the call.
            Errno::result(unsafe {
                libc::syscall(
                    libc::SYS_move_mount,
                    tree.as_raw_fd(),
                    empty.as_ptr(),
                    libc::AT_FDCWD,
                    idmapped.as_ptr(),
                    libc::MOVE_MOUNT_F_EMPTY_PATH,
                )
            })?;
            Ok(())
        };
        let res = idmap();
        let _ = child.kill();
        let _ = child.wait();
        // Writing and reading send requests with FUSE_INVALID_UIDGID.
        let path = idmapped_dir.as_path().join("file");
        let created = res.and_then(|()| {
            std::fs::write(&path, b"data")?;
            Ok((std::fs::read(&path)?, std::fs::metadata(&path)?))
        });
        let _ = nix::mount::umount2(idmapped_dir.as_path(), nix::mount::MntFlags::MNT_DETACH);
        drop(serving);

        let (data, md) = created?;
        assert_eq!((data.as_slice(), md.uid()), (&b"data"[..], 0));
        let md = std::fs::metadata(src_dir.as_path().join("file"))?;
        assert_eq!((md.uid(), md.gid()), (1000, 1000));
        Ok(())
    }

    #[test]
    #[ignore] // it depends on privileged mode to pass through /dev/fuse
    fn integration_test_setxattr_acl_kill_sgid() -> Result<()> {
        // A caller outside the file's group sets a POSIX ACL. The kernel asks the server to
        // clear the set-group-ID bit, which a daemon with CAP_FSETID would otherwise keep.
        if !running_as_root() {
            eprintln!("skipping integration_test_setxattr_acl_kill_sgid: not running as root");
            return Ok(());
        }
        let (uid, file_gid, caller_gid) = (65534, 12345, 65534);

        let src_dir = TempDir::new().unwrap();
        let mnt_dir = TempDir::new().unwrap();
        let src = src_dir.as_path().to_str().unwrap().to_string();
        let mnt = mnt_dir.as_path().to_str().unwrap().to_string();
        std::fs::set_permissions(src_dir.as_path(), std::fs::Permissions::from_mode(0o755))?;
        let src_file = src_dir.as_path().join("file");
        std::fs::write(&src_file, b"")?;
        std::os::unix::fs::chown(&src_file, Some(uid), Some(file_gid))?;
        std::fs::set_permissions(&src_file, std::fs::Permissions::from_mode(0o2755))?;

        // The Vfs asks for SETXATTR_EXT by default. The kernel sends the flag only with POSIX_ACL.
        let opts = FsOptions::POSIX_ACL;
        let mut daemon = passthroughfs::Daemon::with_options(&src, &mnt, 1, opts, true).unwrap();
        daemon.mount().unwrap();
        // The stat waits for INIT, so the options are negotiated by then.
        std::fs::metadata(mnt_dir.as_path().join("file"))?;
        if !daemon
            .negotiated_options()
            .contains(FsOptions::SETXATTR_EXT)
        {
            daemon.umount().unwrap();
            eprintln!(
                "skipping integration_test_setxattr_acl_kill_sgid: kernel {} doesn't offer FUSE_SETXATTR_EXT (needs >= 5.13)",
                kernel_release()
            );
            return Ok(());
        }

        let path = CString::new(mnt_dir.as_path().join("file").as_os_str().as_bytes()).unwrap();
        let name = CString::new("system.posix_acl_access").unwrap();
        // The xattr form of user::rwx, group::r-x, other::r-x.
        let mut acl = 2u32.to_le_bytes().to_vec();
        for (tag, perm) in [(0x01u16, 7u16), (0x04, 5), (0x20, 5)] {
            acl.extend_from_slice(&tag.to_le_bytes());
            acl.extend_from_slice(&perm.to_le_bytes());
            acl.extend_from_slice(&u32::MAX.to_le_bytes());
        }
        // The raw syscalls change the credentials of this thread only, and a uid other than 0
        // drops its capabilities.
        let res = std::thread::spawn(move || {
            // SAFETY: the calls take no pointers but `path`, the name and `acl`, which outlive
            // them.
            let res = unsafe {
                if libc::syscall(libc::SYS_setgroups, 0, std::ptr::null::<libc::gid_t>()) < 0
                    || libc::syscall(libc::SYS_setresgid, -1, caller_gid, -1) < 0
                    || libc::syscall(libc::SYS_setresuid, -1, uid, -1) < 0
                {
                    -1
                } else {
                    libc::setxattr(
                        path.as_ptr(),
                        name.as_ptr(),
                        acl.as_ptr().cast(),
                        acl.len(),
                        0,
                    )
                }
            };
            if res < 0 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        })
        .join()
        .unwrap();
        daemon.umount().unwrap();
        res?;

        let mode = std::fs::metadata(&src_file)?.permissions().mode();
        assert_eq!(mode & 0o7777, 0o755);
        Ok(())
    }

    #[test]
    #[ignore] // it depends on privileged mode to pass through /dev/fuse
    fn integration_test_direct_io_shared_mmap() -> Result<()> {
        // An O_DIRECT open of a file on the mount gets DIRECT_IO, and the kernel fails a shared
        // mmap of such a file with ENODEV unless the server negotiated FUSE_DIRECT_IO_ALLOW_MMAP.
        // xfstests generic/091 maps files that it opens with O_DIRECT.
        if !kernel_at_least(6, 6) {
            eprintln!(
                "skipping integration_test_direct_io_shared_mmap: kernel {} does not support FUSE_DIRECT_IO_ALLOW_MMAP (needs >= 6.6)",
                kernel_release()
            );
            return Ok(());
        }

        let src_dir = TempDir::new().unwrap();
        let mnt_dir = TempDir::new().unwrap();
        let src = src_dir.as_path().to_str().unwrap().to_string();
        let mnt = mnt_dir.as_path().to_str().unwrap().to_string();
        let data: Vec<u8> = (0..8192u32).map(|i| i as u8).collect();
        std::fs::write(src_dir.as_path().join("file"), &data).unwrap();

        let mut daemon = passthroughfs::Daemon::new(&src, &mnt, 1).unwrap();
        daemon.mount().unwrap();

        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECT)
            .open(mnt_dir.as_path().join("file"))
            .expect("open with O_DIRECT through the mount");
        // SAFETY: a new read-only mapping of `file`, unmapped below.
        let addr = unsafe {
            mmap(
                None,
                NonZeroUsize::new(data.len()).unwrap(),
                ProtFlags::PROT_READ,
                MapFlags::MAP_SHARED,
                &file,
                0,
            )
        }
        .expect("shared mmap of an O_DIRECT file");
        // SAFETY: the mapping covers `data.len()` readable bytes.
        let mapped = unsafe { std::slice::from_raw_parts(addr.as_ptr() as *const u8, data.len()) };
        assert_eq!(mapped, &data[..]);
        // SAFETY: `addr` and the length are those of the mapping above.
        unsafe { munmap(addr, data.len()) }.unwrap();

        daemon.umount().unwrap();
        Ok(())
    }

    /// Counts the COPY_FILE_RANGE requests the server gets.
    #[derive(Default)]
    struct CopyRequests(AtomicUsize);

    impl MetricsHook for CopyRequests {
        fn collect(&self, ih: &InHeader) {
            if ih.opcode == Opcode::CopyFileRange as u32 {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }

        fn release(&self, _oh: Option<&OutHeader>) {}
    }

    /// Copies `from` to a new file `to` with one copy_file_range() call.
    fn copy_file(from: &Path, to: &Path) -> Result<usize> {
        use nix::errno::Errno;
        use std::os::fd::AsRawFd;

        let src = File::open(from)?;
        let dst = File::create(to)?;
        let len = src.metadata()?.len() as usize;
        // SAFETY: both fds are open, and null offsets use the file offsets.
        let copied = Errno::result(unsafe {
            libc::copy_file_range(
                src.as_raw_fd(),
                std::ptr::null_mut(),
                dst.as_raw_fd(),
                std::ptr::null_mut(),
                len,
                0,
            )
        })?;
        Ok(copied as usize)
    }

    #[test]
    #[ignore] // it depends on privileged mode to pass through /dev/fuse
    fn integration_test_vfs_copy_file_range() -> Result<()> {
        // A Vfs with two PassthroughFs mounts answers a copy between them with EXDEV, and the
        // kernel copies the data itself. A copy within one mount goes to its PassthroughFs. Both
        // copies reach the server, because the kernel stops sending COPY_FILE_RANGE only after
        // ENOSYS.
        if !running_as_root() {
            eprintln!("skipping integration_test_vfs_copy_file_range: not running as root");
            return Ok(());
        }
        if !kernel_at_least(5, 3) {
            eprintln!(
                "skipping integration_test_vfs_copy_file_range: kernel {} does not fall back on EXDEV from the server (needs >= 5.3)",
                kernel_release()
            );
            return Ok(());
        }

        let src_a = TempDir::new().unwrap();
        let src_b = TempDir::new().unwrap();
        let mnt_dir = TempDir::new().unwrap();
        let data: Vec<u8> = (0..8192u32).map(|i| i as u8).collect();
        std::fs::write(src_a.as_path().join("file"), &data).unwrap();

        let vfs = Vfs::new(VfsOptions {
            no_open: false,
            ..Default::default()
        });
        for (src, path) in [(&src_a, "/a"), (&src_b, "/b")] {
            let fs = PassthroughFs::<()>::new(Config {
                root_dir: src.as_path().to_str().unwrap().to_string(),
                do_import: false,
                ..Default::default()
            })
            .unwrap();
            fs.import().unwrap();
            vfs.mount(Box::new(fs), path).unwrap();
        }
        let server = Server::new(vfs);
        let requests = Arc::new(CopyRequests::default());
        let hook = requests.clone();

        let mut se = FuseSession::new(mnt_dir.as_path(), "vfs_copy", "", false).unwrap();
        se.mount().unwrap();
        let mut ch = se.new_channel().unwrap();
        let handle = std::thread::spawn(move || {
            while let Ok(Some((reader, writer))) = ch.get_request() {
                // Serve until the kernel ends the connection. A command that another test forks
                // can inherit a file here and FLUSH it at exec, after this test is done.
                if let Err(e) = server.handle_message(reader, writer, None, Some(&*hook)) {
                    eprintln!("request failed: {e}");
                }
            }
        });

        let mnt = mnt_dir.as_path();
        let across = copy_file(&mnt.join("a/file"), &mnt.join("b/copy"));
        let within = copy_file(&mnt.join("a/file"), &mnt.join("a/copy"));
        se.umount().unwrap();
        handle.join().unwrap();

        assert_eq!(across?, data.len());
        assert_eq!(within?, data.len());
        assert_eq!(std::fs::read(src_b.as_path().join("copy"))?, data);
        assert_eq!(std::fs::read(src_a.as_path().join("copy"))?, data);
        assert_eq!(requests.0.load(Ordering::Relaxed), 2);
        Ok(())
    }

    #[test]
    #[ignore] // it depends on privileged mode to pass through /dev/fuse
    fn integration_test_newer_opcodes_fall_back() -> Result<()> {
        use nix::errno::Errno;
        use std::os::fd::AsRawFd;

        // Newer kernels send FUSE_STATX and FUSE_COPY_FILE_RANGE_64. Both get ENOSYS, and the
        // kernel falls back to GETATTR and COPY_FILE_RANGE.
        let src_dir = TempDir::new().unwrap();
        let mnt_dir = TempDir::new().unwrap();
        let src = src_dir.as_path().to_str().unwrap().to_string();
        let mnt = mnt_dir.as_path().to_str().unwrap().to_string();
        let data: Vec<u8> = (0..8192u32).map(|i| i as u8).collect();
        std::fs::write(src_dir.as_path().join("file"), &data).unwrap();

        let mut daemon = passthroughfs::Daemon::new(&src, &mnt, 1).unwrap();
        daemon.mount().unwrap();

        let file = mnt_dir.as_path().join("file");
        let path = CString::new(file.as_os_str().as_bytes()).unwrap();
        // SAFETY: `statx` is plain old data, so all zeroes is a valid value.
        let mut stx: libc::statx = unsafe { std::mem::zeroed() };
        // SAFETY: `path` is NUL-terminated and statx() fills `stx`, both of which outlive the call.
        let res = unsafe {
            libc::statx(
                libc::AT_FDCWD,
                path.as_ptr(),
                libc::AT_STATX_FORCE_SYNC,
                libc::STATX_BASIC_STATS | libc::STATX_BTIME,
                &mut stx,
            )
        };
        assert_eq!(res, 0, "statx: {}", std::io::Error::last_os_error());
        assert_eq!(stx.stx_size, data.len() as u64);

        let src_file = std::fs::File::open(&file)?;
        let dst_file = std::fs::File::create(mnt_dir.as_path().join("copy"))?;
        // SAFETY: both fds are open, and null offsets use the file offsets.
        let copied = Errno::result(unsafe {
            libc::copy_file_range(
                src_file.as_raw_fd(),
                std::ptr::null_mut(),
                dst_file.as_raw_fd(),
                std::ptr::null_mut(),
                data.len(),
                0,
            )
        })
        .unwrap();
        assert_eq!(copied as usize, data.len());
        drop(dst_file);
        assert_eq!(std::fs::read(src_dir.as_path().join("copy"))?, data);

        daemon.umount().unwrap();
        Ok(())
    }

    #[test]
    #[ignore] // it depends on privileged mode to pass through /dev/fuse
    fn integration_test_vfs_mv_across_mounts() -> Result<()> {
        // A Vfs with two PassthroughFs mounts answers a rename or a link between them with
        // EXDEV, as two file systems do, so mv copies the file.
        if !running_as_root() {
            eprintln!("skipping integration_test_vfs_mv_across_mounts: not running as root");
            return Ok(());
        }

        let src_a = TempDir::new().unwrap();
        let src_b = TempDir::new().unwrap();
        let mnt_dir = TempDir::new().unwrap();
        std::fs::write(src_a.as_path().join("file"), b"data").unwrap();

        let vfs = Vfs::new(VfsOptions {
            no_open: false,
            ..Default::default()
        });
        for (src, path) in [(&src_a, "/a"), (&src_b, "/b")] {
            let fs = PassthroughFs::<()>::new(Config {
                root_dir: src.as_path().to_str().unwrap().to_string(),
                do_import: false,
                ..Default::default()
            })
            .unwrap();
            fs.import().unwrap();
            vfs.mount(Box::new(fs), path).unwrap();
        }
        let server = Server::new(vfs);

        let mut se = FuseSession::new(mnt_dir.as_path(), "vfs_mv", "", false).unwrap();
        se.mount().unwrap();
        let mut ch = se.new_channel().unwrap();
        let handle = std::thread::spawn(move || {
            while let Ok(Some((reader, writer))) = ch.get_request() {
                // Serve until the kernel ends the connection. A command that another test forks
                // can inherit a file here and FLUSH it at exec, after this test is done.
                if let Err(e) = server.handle_message(reader, writer, None, None) {
                    eprintln!("request failed: {e}");
                }
            }
        });

        let mnt = mnt_dir.as_path();
        let link = std::fs::hard_link(mnt.join("a/file"), mnt.join("b/link"));
        let mv = Command::new("mv")
            .arg(mnt.join("a/file"))
            .arg(mnt.join("b/file"))
            .output();
        se.umount().unwrap();
        handle.join().unwrap();

        let mv = mv?;
        assert!(
            mv.status.success(),
            "{}",
            String::from_utf8_lossy(&mv.stderr)
        );
        assert!(!src_a.as_path().join("file").exists());
        assert_eq!(std::fs::read(src_b.as_path().join("file"))?, b"data");
        assert_eq!(link.unwrap_err().raw_os_error(), Some(libc::EXDEV));
        Ok(())
    }

    /// Counts the LSEEK requests the server gets.
    #[derive(Default)]
    struct LseekRequests(AtomicUsize);

    impl MetricsHook for LseekRequests {
        fn collect(&self, ih: &InHeader) {
            if ih.opcode == Opcode::Lseek as u32 {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }

        fn release(&self, _oh: Option<&OutHeader>) {}
    }

    /// A file system with one empty file, "file", and the trait's ENOSYS for FALLOCATE, FSYNC
    /// and the xattr requests.
    struct OneFileFs;

    impl OneFileFs {
        fn entry(&self, inode: u64) -> Result<Entry> {
            let (attr, timeout) = self.getattr(&Context::default(), inode, None)?;
            Ok(Entry {
                inode,
                generation: 0,
                attr,
                attr_flags: 0,
                attr_timeout: timeout,
                entry_timeout: timeout,
            })
        }
    }

    impl FileSystem for OneFileFs {
        type Inode = u64;
        type Handle = u64;

        fn lookup(&self, _ctx: &Context, parent: u64, name: &CStr) -> Result<Entry> {
            if parent != ROOT_ID || name.to_bytes() != b"file" {
                return Err(std::io::Error::from_raw_os_error(libc::ENOENT));
            }
            self.entry(2)
        }

        fn getattr(
            &self,
            _ctx: &Context,
            inode: u64,
            _: Option<u64>,
        ) -> Result<(stat64, Duration)> {
            // SAFETY: stat64 is plain data.
            let mut st: stat64 = unsafe { std::mem::zeroed() };
            st.st_ino = inode;
            st.st_nlink = 1;
            st.st_mode = match inode {
                ROOT_ID => libc::S_IFDIR | 0o755,
                _ => libc::S_IFREG | 0o644,
            };
            Ok((st, Duration::from_secs(1)))
        }

        // With the writeback cache, fsync() sends the file's times first.
        fn setattr(
            &self,
            ctx: &Context,
            inode: u64,
            _attr: stat64,
            handle: Option<u64>,
            _valid: SetattrValid,
        ) -> Result<(stat64, Duration)> {
            self.getattr(ctx, inode, handle)
        }
    }

    #[cfg(feature = "async-io")]
    impl fuse_backend_rs::api::filesystem::AsyncFileSystem for OneFileFs {}

    impl BackendFileSystem for OneFileFs {
        fn mount(&self) -> Result<(Entry, u64)> {
            Ok((self.entry(ROOT_ID)?, 2))
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    /// Counts the FSYNC requests the server gets.
    #[derive(Default)]
    struct FsyncRequests(AtomicUsize);

    impl MetricsHook for FsyncRequests {
        fn collect(&self, ih: &InHeader) {
            if ih.opcode == Opcode::Fsync as u32 {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }

        fn release(&self, _oh: Option<&OutHeader>) {}
    }

    /// Returns where the first data in `path` starts, and the hole after it.
    fn data_and_hole(path: &Path) -> Result<(i64, i64)> {
        use nix::unistd::{lseek, Whence};

        let file = File::open(path)?;
        let data = lseek(&file, 0, Whence::SeekData)?;
        let hole = lseek(&file, data, Whence::SeekHole)?;
        Ok((data, hole))
    }

    /// Allocates 4096 bytes in the file at `path` and syncs it, then sets the xattr "user.test"
    /// on it and reads it back.
    fn allocate_sync_and_xattr(
        path: &Path,
    ) -> (nix::Result<()>, nix::Result<()>, nix::Result<Vec<u8>>) {
        use nix::fcntl::{fallocate, FallocateFlags};

        let file = File::options().read(true).write(true).open(path).unwrap();
        let allocate = fallocate(&file, FallocateFlags::empty(), 0, 4096);
        let sync = nix::unistd::fsync(&file);
        let path = CString::new(path.as_os_str().as_bytes()).unwrap();
        let name = CString::new("user.test").unwrap();
        let mut value = [0u8; 16];
        // SAFETY: both strings end in NUL, and the value buffers are as long as given.
        let xattr = Errno::result(unsafe {
            libc::setxattr(path.as_ptr(), name.as_ptr(), b"v".as_ptr().cast(), 1, 0)
        })
        .and_then(|_| {
            // SAFETY: as above.
            Errno::result(unsafe {
                libc::getxattr(path.as_ptr(), name.as_ptr(), value.as_mut_ptr().cast(), 16)
            })
        })
        .map(|len| value[..len as usize].to_vec());
        (allocate, sync, xattr)
    }

    #[test]
    #[ignore] // it depends on privileged mode to pass through /dev/fuse
    fn integration_test_vfs_lseek() -> Result<()> {
        // A Vfs with two PassthroughFs mounts, each with a file that starts with a 1 MiB hole.
        // SEEK_DATA and SEEK_HOLE on either file go to its PassthroughFs, which finds the hole.
        if !running_as_root() {
            eprintln!("skipping integration_test_vfs_lseek: not running as root");
            return Ok(());
        }

        let src_a = TempDir::new().unwrap();
        let src_b = TempDir::new().unwrap();
        let mnt_dir = TempDir::new().unwrap();
        for src in [&src_a, &src_b] {
            File::create(src.as_path().join("sparse"))?.write_all_at(&[1; 4096], 1 << 20)?;
        }

        // Without the writeback cache, which keeps Vfs from forwarding LSEEK. no_open stays on,
        // so LSEEK comes with handle 0.
        let vfs = Vfs::new(VfsOptions {
            no_writeback: true,
            ..Default::default()
        });
        for (src, path) in [(&src_a, "/a"), (&src_b, "/b")] {
            let fs = PassthroughFs::<()>::new(Config {
                root_dir: src.as_path().to_str().unwrap().to_string(),
                do_import: false,
                ..Default::default()
            })
            .unwrap();
            fs.import().unwrap();
            vfs.mount(Box::new(fs), path).unwrap();
        }
        let server = Server::new(vfs);
        let requests = Arc::new(LseekRequests::default());
        let hook = requests.clone();

        let mut se = FuseSession::new(mnt_dir.as_path(), "vfs_lseek", "", false).unwrap();
        se.mount().unwrap();
        let mut ch = se.new_channel().unwrap();
        let handle = std::thread::spawn(move || {
            while let Ok(Some((reader, writer))) = ch.get_request() {
                // Serve until the kernel ends the connection. A command that another test forks
                // can inherit a file here and FLUSH it at exec, after this test is done.
                if let Err(e) = server.handle_message(reader, writer, None, Some(&*hook)) {
                    eprintln!("request failed: {e}");
                }
            }
        });

        let mnt = mnt_dir.as_path();
        let a = data_and_hole(&mnt.join("a/sparse"));
        let b = data_and_hole(&mnt.join("b/sparse"));
        se.umount().unwrap();
        handle.join().unwrap();

        // The host file system's own answer, which depends on how it tracks holes.
        let expected = data_and_hole(&src_a.as_path().join("sparse"))?;
        assert_eq!(a?, expected);
        assert_eq!(b?, expected);
        assert_eq!(requests.0.load(Ordering::Relaxed), 4);
        Ok(())
    }

    #[test]
    #[ignore] // it depends on privileged mode to pass through /dev/fuse
    fn integration_test_vfs_enosys_per_mount() -> Result<()> {
        // A Vfs with a file system that lacks fallocate(), fsync() and xattrs at /a, and a
        // PassthroughFs with xattrs at /b. Asking /a first must not turn these requests off
        // for /b: on ENOSYS the kernel stops sending them on the connection.
        if !running_as_root() {
            eprintln!("skipping integration_test_vfs_enosys_per_mount: not running as root");
            return Ok(());
        }

        let src = TempDir::new().unwrap();
        let mnt_dir = TempDir::new().unwrap();
        File::create(src.as_path().join("file"))?;

        let vfs = Vfs::new(VfsOptions {
            no_open: false,
            ..Default::default()
        });
        vfs.mount(Box::new(OneFileFs), "/a").unwrap();
        let fs = PassthroughFs::<()>::new(Config {
            root_dir: src.as_path().to_str().unwrap().to_string(),
            do_import: false,
            xattr: true,
            ..Default::default()
        })
        .unwrap();
        fs.import().unwrap();
        vfs.mount(Box::new(fs), "/b").unwrap();
        let server = Server::new(vfs);
        let requests = Arc::new(FsyncRequests::default());
        let hook = requests.clone();

        let mut se = FuseSession::new(mnt_dir.as_path(), "vfs_enosys", "", false).unwrap();
        se.mount().unwrap();
        let mut ch = se.new_channel().unwrap();
        let handle = std::thread::spawn(move || {
            while let Ok(Some((reader, writer))) = ch.get_request() {
                // Serve until the kernel ends the connection. A command that another test forks
                // can inherit a file here and FLUSH it at exec, after this test is done.
                if let Err(e) = server.handle_message(reader, writer, None, Some(&*hook)) {
                    eprintln!("request failed: {e}");
                }
            }
        });

        let mnt = mnt_dir.as_path();
        let a = allocate_sync_and_xattr(&mnt.join("a/file"));
        let b = allocate_sync_and_xattr(&mnt.join("b/file"));
        se.umount().unwrap();
        handle.join().unwrap();

        // /a gets the answers the kernel gives after ENOSYS, and /b still gets its requests.
        let unsupported = Errno::EOPNOTSUPP;
        assert_eq!(a, (Err(unsupported), Ok(()), Err(unsupported)));
        let fsyncs = requests.0.load(Ordering::Relaxed);
        assert_eq!((b, fsyncs), ((Ok(()), Ok(()), Ok(b"v".to_vec())), 2));
        assert_eq!(src.as_path().join("file").metadata()?.len(), 4096);
        Ok(())
    }
}
