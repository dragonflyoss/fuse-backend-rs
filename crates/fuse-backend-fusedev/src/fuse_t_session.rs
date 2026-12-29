// Copyright 2020-2022 Ant Group. All rights reserved.
//
// SPDX-License-Identifier: Apache-2.0

//! FUSE session management.
//!
//! A FUSE channel is a FUSE request handling context that takes care of handling FUSE requests
//! sequentially. A FUSE session is a connection from a FUSE mountpoint to a FUSE server daemon.
//! A FUSE session can have multiple FUSE channels so that FUSE requests are handled in parallel.

use std::fs::File;
use std::mem::size_of;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use fuse_backend_core::abi::fuse_abi::InHeader;
use nix::errno::Errno;
use nix::fcntl::{fcntl, FcntlArg, OFlag};
use nix::sys::signal::{signal, SigHandler, Signal};
use nix::sys::socket::{send, setsockopt, shutdown, MsgFlags, SetSockOpt, Shutdown};
use nix::unistd::read;
use vm_memory::ByteValued;

use super::{
    Error::IoError, Error::SessionFailure, FuseBuf, FuseDevWriter, Reader, Result,
    FUSE_HEADER_SIZE, FUSE_KERN_BUF_PAGES,
};
use crate::pagesize;
use crate::{FuseChannelExt, FuseDevReaderExt};

// These follows definition from libfuse.
const FS_SND_SIZE: usize = 4 * 1024 * 1024;

const FUSE_NFSSRV_PATH: &str = "/usr/local/bin/go-nfsv4";
const HELPER_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);
const HELPER_POLL_INTERVAL: Duration = Duration::from_millis(10);

type MountWaiter = JoinHandle<std::result::Result<(), String>>;
type HelperExit = std::io::Result<ExitStatus>;

struct FuseTHelper {
    // Once closed, the monitor must not be used to send another command.
    monitor: Option<File>,
    mount_status: MountStatus,
    send_error: Option<Errno>,
    // Receiver is not Sync on its own, but FuseSession is.
    exit: Mutex<Receiver<HelperExit>>,
    // A failed wait is final, but does not confirm the child exited.
    wait_error: Option<std::io::Error>,
}

enum MountStatus {
    Waiting(MountWaiter),
    Ready,
    Failed(String),
}

enum UnmountCommand {
    Sent,
    Retry,
    Failed(Errno),
}

impl FuseTHelper {
    fn new(monitor: File, exit: Receiver<HelperExit>, mount_status: MountStatus) -> Self {
        Self {
            monitor: Some(monitor),
            mount_status,
            send_error: None,
            exit: Mutex::new(exit),
            wait_error: None,
        }
    }

    fn is_reaped(&mut self) -> bool {
        if self.wait_error.is_some() {
            return false;
        }
        match self.exit.get_mut().unwrap().try_recv() {
            Ok(Ok(_)) => true,
            Ok(Err(e)) => {
                self.wait_error = Some(e);
                false
            }
            Err(_) => false,
        }
    }

    fn wait_exit(&mut self, timeout: Duration) -> std::result::Result<ExitStatus, String> {
        let error = match &self.wait_error {
            Some(e) => e,
            None => match self.exit.get_mut().unwrap().recv_timeout(timeout) {
                Ok(Ok(status)) => return Ok(status),
                Ok(Err(e)) => self.wait_error.insert(e),
                Err(RecvTimeoutError::Disconnected) => {
                    return Err("fuse-t helper reaper stopped".to_string());
                }
                Err(RecvTimeoutError::Timeout) => {
                    return Err("timed out waiting for fuse-t helper to exit".to_string());
                }
            },
        };
        Err(format!("wait for fuse-t helper: {error}"))
    }

    fn wait_mount(&mut self) -> Result<()> {
        self.mount_status = match std::mem::replace(&mut self.mount_status, MountStatus::Ready) {
            MountStatus::Waiting(waiter) => match waiter.join() {
                Ok(Ok(())) => MountStatus::Ready,
                Ok(Err(e)) => MountStatus::Failed(e),
                Err(_) => MountStatus::Failed("fuse-t mount status reader panicked".to_string()),
            },
            status => status,
        };
        match &self.mount_status {
            MountStatus::Failed(e) => Err(SessionFailure(e.clone())),
            _ => Ok(()),
        }
    }

    fn close_monitor(&mut self) {
        if let Some(monitor) = self.monitor.take() {
            // Wake the mount-status reader even if it still holds a dup.
            let _ = shutdown(monitor.as_raw_fd(), Shutdown::Both);
        }
    }
}

impl Drop for FuseTHelper {
    fn drop(&mut self) {
        self.close_monitor();
    }
}

fn prepare_reaper() -> Result<(Sender<Child>, Receiver<HelperExit>)> {
    let (child_tx, child_rx) = mpsc::channel::<Child>();
    let (status_tx, status_rx) = mpsc::channel();
    // Reserve the waiter before launching a child. It owns the child even
    // if umount times out or the session drops.
    thread::Builder::new()
        .spawn(move || {
            if let Ok(mut child) = child_rx.recv() {
                let _ = status_tx.send(child.wait());
            }
        })
        .map_err(IoError)?;
    Ok((child_tx, status_rx))
}

#[derive(Clone, Debug)]
pub struct RcvBuf;

impl SetSockOpt for RcvBuf {
    type Val = usize;

    fn set<F: AsFd>(&self, fd: &F, val: &Self::Val) -> nix::Result<()> {
        let fd = fd.as_fd().as_raw_fd();
        unsafe {
            let res = libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_RCVBUF,
                val.as_slice().as_ptr() as *const _,
                size_of::<usize>() as libc::socklen_t,
            );
            Errno::result(res).map(drop)
        }
    }
}

#[derive(Clone, Debug)]
pub struct SndBuf;

impl SetSockOpt for SndBuf {
    type Val = usize;

    fn set<F: AsFd>(&self, fd: &F, val: &Self::Val) -> nix::Result<()> {
        let fd = fd.as_fd().as_raw_fd();
        unsafe {
            let res = libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_SNDBUF,
                val.as_slice().as_ptr() as *const _,
                size_of::<usize>() as libc::socklen_t,
            );
            Errno::result(res).map(drop)
        }
    }
}

/// A fuse session manager to manage the connection with the in kernel fuse driver.
pub struct FuseSession {
    mountpoint: PathBuf,
    fsname: String,
    subtype: String,
    file: Option<File>,
    file_lock: Arc<Mutex<()>>,
    bufsize: usize,
    readonly: bool,
    helper: Option<FuseTHelper>,
}

impl FuseSession {
    /// Create a new fuse session, without mounting/connecting to the in kernel fuse driver.
    pub fn new(
        mountpoint: &Path,
        fsname: &str,
        subtype: &str,
        readonly: bool,
    ) -> Result<FuseSession> {
        let dest = mountpoint
            .canonicalize()
            .map_err(|_| SessionFailure(format!("invalid mountpoint {:?}", mountpoint)))?;
        if !dest.is_dir() {
            return Err(SessionFailure(format!("{:?} is not a directory", dest)));
        }

        Ok(FuseSession {
            mountpoint: dest,
            fsname: fsname.to_owned(),
            subtype: subtype.to_owned(),
            file: None,
            file_lock: Arc::new(Mutex::new(())),
            bufsize: FUSE_KERN_BUF_PAGES * pagesize() + FUSE_HEADER_SIZE,
            helper: None,
            readonly,
        })
    }

    /// Expose the associated FUSE session file.
    pub fn get_fuse_file(&self) -> Option<&File> {
        self.file.as_ref()
    }

    /// Force setting the associated FUSE session file.
    pub fn set_fuse_file(&mut self, file: File) {
        self.file = Some(file);
    }

    /// Get the mountpoint of the session.
    pub fn mountpoint(&self) -> &Path {
        &self.mountpoint
    }

    /// Get the file system name of the session.
    pub fn fsname(&self) -> &str {
        &self.fsname
    }

    /// Get the subtype of the session.
    pub fn subtype(&self) -> &str {
        &self.subtype
    }

    /// Get the default buffer size of the session.
    pub fn bufsize(&self) -> usize {
        self.bufsize
    }

    /// Mount the fuse mountpoint, building connection with the in kernel fuse driver.
    pub fn mount(&mut self) -> Result<()> {
        self.mount_with(Command::new(FUSE_NFSSRV_PATH))
    }

    fn mount_with(&mut self, cmd: Command) -> Result<()> {
        if let Some(helper) = &mut self.helper {
            if !helper.is_reaped() {
                return Err(SessionFailure(
                    "fuse-t session already mounted or teardown is still pending".to_string(),
                ));
            }
            // An external unmount can leave a reaped helper in the session.
            // Let the next mount attempt determine whether the mountpoint is free.
            self.helper.take();
            self.file.take();
        }
        let (reaper, exit) = prepare_reaper()?;
        let (file, monitor, child, waiter) = fuse_kern_mount(
            cmd,
            &self.mountpoint,
            &self.fsname,
            &self.subtype,
            self.readonly,
        )?;
        // The reaper is waiting for exactly one child and cannot exit before
        // receiving it or seeing this sender dropped on a launch error.
        reaper
            .send(child)
            .expect("fuse-t reaper has not received a child");
        self.helper = Some(FuseTHelper::new(
            monitor,
            exit,
            MountStatus::Waiting(waiter),
        ));
        self.file_lock = Arc::new(Mutex::new(()));
        self.file = Some(file);
        Ok(())
    }

    /// Send the unmount command and wait for the fuse-t helper to exit and be reaped.
    ///
    /// Success for an active session means the command was sent and the helper exited
    /// successfully. It does not verify kernel detachment or immediate mountpoint reuse.
    /// If the bounded wait times out, retry this method to obtain the teardown result.
    /// A new mount can proceed once the old helper has been reaped. If the reaper
    /// fails, this session cannot be remounted.
    pub fn umount(&mut self) -> Result<()> {
        self.umount_with(HELPER_SHUTDOWN_TIMEOUT)
    }

    fn umount_with(&mut self, grace: Duration) -> Result<()> {
        let Some(helper) = self.helper.as_mut() else {
            return Ok(());
        };
        let deadline = Instant::now() + grace;
        // Wait for the mount reply before sending another bare stream command.
        while matches!(&helper.mount_status, MountStatus::Waiting(h) if !h.is_finished()) {
            if Instant::now() >= deadline {
                return Err(SessionFailure(
                    "timed out waiting for fuse-t mount status before unmount".to_string(),
                ));
            }
            sleep_until_next_poll(deadline);
        }

        let mount_result = helper.wait_mount();
        if mount_result.is_ok() {
            if let Some(monitor) = &helper.monitor {
                match send_unmount(monitor, deadline) {
                    UnmountCommand::Sent => (),
                    UnmountCommand::Retry => {
                        return Err(SessionFailure(
                            "timed out sending fuse-t unmount".to_string(),
                        ));
                    }
                    UnmountCommand::Failed(e) => helper.send_error = Some(e),
                }
            }
        }
        // As in the original protocol, EOF follows the command. Also close a
        // broken monitor or a failed handshake to let the helper exit.
        helper.close_monitor();

        let command_result = mount_result.and_then(|()| match helper.send_error {
            Some(e) => Err(SessionFailure(format!("send fuse-t unmount: {e}"))),
            None => Ok(()),
        });
        let status = helper
            .wait_exit(deadline.saturating_duration_since(Instant::now()))
            .map_err(|reason| match &command_result {
                Ok(()) => SessionFailure(reason),
                Err(e) => SessionFailure(format!("{reason}; {e}")),
            })?;
        // A nonzero status still confirms exit; a wait failure does not.
        self.helper.take();
        command_result?;
        if status.success() {
            Ok(())
        } else {
            Err(SessionFailure(format!(
                "fuse-t helper exited unsuccessfully: {status}"
            )))
        }
    }

    /// Create a new fuse message channel.
    pub fn new_channel(&self) -> Result<FuseChannel> {
        if let Some(file) = &self.file {
            let file = file
                .try_clone()
                .map_err(|e| SessionFailure(format!("dup fd: {}", e)))?;
            let file_lock = self.file_lock.clone();
            FuseChannel::new(file, file_lock, self.bufsize)
        } else {
            Err(SessionFailure("invalid fuse session".to_string()))
        }
    }

    /// Wake channel loop
    /// After macfuse unmount, read will throw ENODEV
    /// So wakers is no need for macfuse to interrupt channel
    pub fn wake(&self) -> Result<()> {
        Ok(())
    }

    /// Wait for the fuse-t helper to acknowledge the mount command.
    pub fn wait_mount(&mut self) -> Result<()> {
        self.helper.as_mut().map_or(Ok(()), FuseTHelper::wait_mount)
    }

    pub(crate) fn umount_for_shutdown(&mut self) {
        if let Err(e) = self.umount() {
            warn!("fuse-t: {e}");
            self.helper.take();
            if let Some(file) = self.file.take() {
                // Workers hold dup'd descriptors; dropping ours does not wake them.
                let _ = shutdown(file.as_raw_fd(), Shutdown::Both);
            }
        }
    }
}

fn spawn_mount_waiter(monitor: &File) -> Result<MountWaiter> {
    // The waiter owns its fd even if the session is unmounted before wait_mount().
    let mut monitor = monitor.try_clone().map_err(IoError)?;
    thread::Builder::new()
        .spawn(move || {
            let mut status = [0; size_of::<i32>()];
            std::io::Read::read_exact(&mut monitor, &mut status)
                .map_err(|e| format!("read fuse-t mount status: {e}"))?;
            let status = i32::from_ne_bytes(status);
            if status == 0 {
                Ok(())
            } else {
                Err(format!("mount failed status: {status}"))
            }
        })
        .map_err(IoError)
}

impl Drop for FuseSession {
    fn drop(&mut self) {
        self.umount_for_shutdown();
    }
}

/// A fuse channel abstruction. Each session can hold multiple channels.
pub struct FuseChannel {
    file: File,
    file_lock: Arc<Mutex<()>>,
    buf: Vec<u8>,
}

impl FuseChannel {
    fn new(file: File, file_lock: Arc<Mutex<()>>, bufsize: usize) -> Result<Self> {
        Ok(FuseChannel {
            file,
            file_lock,
            buf: vec![0x0u8; bufsize],
        })
    }

    /// Read exactly `len` bytes into `self.buf[offset..offset + len]`.
    ///
    /// The fuse-t channel is a socket pair, so the peer closing its end shows
    /// up as EOF, and unmounting the filesystem may surface as ENODEV.
    /// Returns `Ok(true)` when the channel is gone in such a way; in that
    /// case the buffer content is undefined and must not be consumed.
    /// Returns `Ok(false)` once the full `len` bytes have been read.
    fn read(&mut self, len: usize, offset: usize) -> Result<bool> {
        let mut total: usize = 0;
        let fd = self.file.as_raw_fd();
        while total < len {
            let read_buf = &mut self.buf[offset + total..offset + len];
            match read(&self.file, read_buf) {
                Ok(0) => {
                    debug!("reached EOF when reading fuse fd, assuming fuse-t helper exited");
                    return Ok(true);
                }
                Ok(size) => {
                    total += size;
                }
                Err(e) => match e {
                    Errno::ENOENT => {
                        // ENOENT means the operation was interrupted, it's safe
                        // to restart
                        trace!("restart reading");
                        continue;
                    }
                    Errno::EINTR => {
                        trace!("failld read EINTR");
                        continue;
                    }
                    // EAGIN requires the caller to handle it, and the current implementation assumes that FD is blocking.
                    Errno::EAGAIN => {
                        trace!("failld read EAGAIN");
                        return Err(IoError(e.into()));
                    }
                    Errno::ENODEV => {
                        debug!("got ENODEV when reading fuse fd, assuming fuse filesystem was umounted.");
                        return Ok(true);
                    }
                    e => {
                        warn! {"read fuse dev failed on fd {}: {}", fd, e};
                        return Err(SessionFailure(format!("read new request: {:?}", e)));
                    }
                },
            }
        }
        Ok(false)
    }

    /// Get next available FUSE request from the underlying fuse device file.
    ///
    /// use-t reuses the same fd for all channels, which means multiple requests
    /// will exist on this fd. We need to read the buffer corresponding to the
    /// header size first to obtain the size, and then read the remaining part.
    /// Due to the two-step reading process, we need to use a mutex lock to ensure
    /// the correctness of the reading.
    ///
    /// Returns:
    /// - Ok(None): the channel reached EOF or got unmounted, or signal has pending on the exiting event channel
    /// - Ok(Some((reader, writer))): reader to receive request and writer to send reply
    /// - Err(e): error message
    pub fn get_request(&mut self) -> Result<Option<(Reader<'_>, FuseDevWriter<'_>)>> {
        let file_lock = self.file_lock.clone();
        let result = file_lock.lock();
        let fd = self.file.as_raw_fd();
        let size = size_of::<InHeader>();
        // read header
        if self.read(size, 0)? {
            return Ok(None);
        }
        let in_header = InHeader::from_slice(&self.buf[0..size]);
        let header_len = in_header.unwrap().len as usize;
        if header_len < size || header_len > self.buf.len() {
            return Err(SessionFailure(format!(
                "invalid fuse request length {} received from fuse-t channel",
                header_len
            )));
        }
        let should_read_size = header_len - size;
        if should_read_size > 0 && self.read(should_read_size, size)? {
            return Ok(None);
        }
        drop(result);

        let buf = unsafe { std::slice::from_raw_parts_mut(self.buf.as_mut_ptr(), self.buf.len()) };
        // Reader::new() and Writer::new() should always return success.
        let reader = Reader::from_fuse_buffer(FuseBuf::new(&mut self.buf[..header_len])).unwrap();
        let writer = FuseDevWriter::new(fd, buf).unwrap();
        Ok(Some((reader, writer)))
    }
}

impl FuseChannelExt for FuseChannel {
    fn next_request(&mut self) -> Result<Option<(Reader<'_>, FuseDevWriter<'_>)>> {
        FuseChannel::get_request(self)
    }
}

fn fuse_kern_mount(
    mut cmd: Command,
    mountpoint: &Path,
    fsname: &str,
    subtype: &str,
    rd_only: bool,
) -> Result<(File, File, Child, MountWaiter)> {
    unsafe { signal(Signal::SIGCHLD, SigHandler::SigDfl) }
        .map_err(|e| SessionFailure(format!("fail to reset SIGCHLD handler{:?}", e)))?;

    let (helper_data, data) = UnixStream::pair().map_err(IoError)?;
    for stream in [&helper_data, &data] {
        setsockopt(stream, SndBuf, &FS_SND_SIZE).map_err(|e| IoError(e.into()))?;
        setsockopt(stream, RcvBuf, &FS_SND_SIZE).map_err(|e| IoError(e.into()))?;
    }
    let (helper_monitor, monitor) = UnixStream::pair().map_err(IoError)?;
    let monitor = File::from(OwnedFd::from(monitor));
    let wait_handle = spawn_mount_waiter(&monitor)?;

    // Queue the first command on the empty socket before starting the helper.
    // Teardown waits for its reply before sending a second command.
    let msg = b"mount";
    let n = send(
        monitor.as_raw_fd(),
        msg,
        MsgFlags::from_bits_retain(libc::MSG_NOSIGNAL),
    )
    .map_err(|e| IoError(e.into()))?;
    if n != msg.len() {
        return Err(SessionFailure(
            "short write of fuse-t mount command".to_string(),
        ));
    }

    let data_fd = helper_data.as_raw_fd();
    let monitor_fd = helper_monitor.as_raw_fd();
    cmd.env("_FUSE_CALL_BY_LIB", "1")
        .env("_FUSE_COMMFD", data_fd.to_string())
        .env("_FUSE_MONFD", monitor_fd.to_string())
        .env("_FUSE_COMMVERS", "2")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .arg("--noatime=true")
        .arg("--dontbrowse=true")
        .args(["--volname", &format!("{}-{}", fsname, subtype)]);
    if let Ok(path) = std::env::current_exe() {
        cmd.env("_FUSE_DAEMON_PATH", path);
    }
    if rd_only {
        cmd.arg("-r");
    }
    cmd.arg(mountpoint);
    // SAFETY: these descriptors remain owned in the parent until spawn
    // returns. Only the two helper ends survive exec, and the callback
    // performs only async-signal-safe operations in the forked child.
    unsafe {
        cmd.pre_exec(move || {
            libc::setsid();
            for fd in [data_fd, monitor_fd] {
                if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    let child = cmd.spawn().map_err(IoError)?;
    Ok((File::from(OwnedFd::from(data)), monitor, child, wait_handle))
}

fn send_unmount(monitor: &File, deadline: Instant) -> UnmountCommand {
    // MSG_DONTWAIT alone can block on a Darwin Unix-domain stream. The
    // mount-status reader has finished by the time this command is sent.
    if let Err(e) = fcntl(monitor, FcntlArg::F_GETFL).and_then(|flags| {
        let flags = OFlag::from_bits_retain(flags);
        fcntl(monitor, FcntlArg::F_SETFL(flags | OFlag::O_NONBLOCK))
    }) {
        return UnmountCommand::Failed(e);
    }
    let message = b"unmount";
    while Instant::now() < deadline {
        match send(
            monitor.as_raw_fd(),
            message,
            MsgFlags::from_bits_retain(libc::MSG_NOSIGNAL),
        ) {
            Ok(n) if n == message.len() => return UnmountCommand::Sent,
            // The protocol sends bare commands. The peer may already have
            // consumed a short write, so a retry must not send it again.
            Ok(_) => return UnmountCommand::Failed(Errno::EIO),
            Err(Errno::EINTR) => continue,
            Err(Errno::EAGAIN) => sleep_until_next_poll(deadline),
            Err(e) => return UnmountCommand::Failed(e),
        }
    }
    UnmountCommand::Retry
}

fn sleep_until_next_poll(deadline: Instant) {
    thread::sleep(HELPER_POLL_INTERVAL.min(deadline.saturating_duration_since(Instant::now())));
}

#[cfg(test)]
mod tests {
    use super::*;
    use nix::sys::wait::{waitpid, WaitPidFlag};
    use nix::unistd::Pid;
    use std::io::Write;
    use vmm_sys_util::tempdir::TempDir;

    const TEST_TIMEOUT: Duration = Duration::from_secs(2);

    // Run a direct child without requiring the fuse-t package or a mount.
    fn fake_helper(script: &str) -> (FuseTHelper, Pid) {
        let (monitor, peer) = UnixStream::pair().unwrap();
        let (reaper, exit) = prepare_reaper().unwrap();
        let child = Command::new("/bin/sh")
            .args(["-c", script])
            .stdin(Stdio::from(OwnedFd::from(peer)))
            .spawn()
            .unwrap();
        let pid = Pid::from_raw(child.id() as libc::pid_t);
        reaper.send(child).unwrap();
        (
            FuseTHelper::new(File::from(OwnedFd::from(monitor)), exit, MountStatus::Ready),
            pid,
        )
    }

    fn new_session() -> (TempDir, FuseSession) {
        let dir = TempDir::new().unwrap();
        let session = FuseSession::new(dir.as_path(), "foo", "bar", false).unwrap();
        (dir, session)
    }

    fn assert_reaped(pid: Pid) {
        // A second wait must fail: production code already collected its status.
        assert_eq!(waitpid(pid, Some(WaitPidFlag::WNOHANG)), Err(Errno::ECHILD));
    }

    #[test]
    fn test_session_is_send_and_sync() {
        fn send_and_sync<T: Send + Sync>() {}
        send_and_sync::<FuseSession>();
    }

    #[test]
    fn test_launched_helper_inherits_both_sockets_and_is_reaped() {
        let (_dir, mut session) = new_session();
        let (reaper, exit) = prepare_reaper().unwrap();
        let mut cmd = Command::new("/bin/bash");
        cmd.args([
            "-c",
            r#"
            IFS= read -r -n 5 -u "$_FUSE_MONFD" cmd && test "$cmd" = mount || exit 1
            printf X >&"$_FUSE_COMMFD" || exit 2
            printf '\000\000\000\000' >&"$_FUSE_MONFD" || exit 3
            IFS= read -r -u "$_FUSE_MONFD" cmd; test "$cmd" = unmount
        "#,
        ]);
        let (mut data, monitor, child, waiter) =
            fuse_kern_mount(cmd, session.mountpoint(), "foo", "bar", false).unwrap();
        let pid = Pid::from_raw(child.id() as libc::pid_t);
        reaper.send(child).unwrap();
        session.helper = Some(FuseTHelper::new(
            monitor,
            exit,
            MountStatus::Waiting(waiter),
        ));
        session.umount_with(TEST_TIMEOUT).unwrap();
        let mut byte = [0];
        std::io::Read::read_exact(&mut data, &mut byte).unwrap();
        assert_eq!(byte, *b"X");
        assert!(session.helper.is_none());
        assert_reaped(pid);
    }

    #[test]
    fn test_mount_reuses_session_after_reaped_helper() {
        let (_dir, mut session) = new_session();
        let (data, data_peer) = UnixStream::pair().unwrap();
        session.set_fuse_file(File::from(OwnedFd::from(data)));
        let mut old_channel = session.new_channel().unwrap();
        let (monitor, monitor_peer) = UnixStream::pair().unwrap();
        let (status, exit) = mpsc::channel();
        session.helper = Some(FuseTHelper::new(
            File::from(OwnedFd::from(monitor)),
            exit,
            MountStatus::Ready,
        ));

        // Model external unmount: both peer sockets close and the reaper
        // reports exit, without calling umount() on the session.
        drop(data_peer);
        drop(monitor_peer);
        status.send(Ok(ExitStatus::default())).unwrap();
        assert!(old_channel.get_request().unwrap().is_none());

        let mut cmd = Command::new("/bin/bash");
        cmd.args([
            "-c",
            r#"
            IFS= read -r -n 5 -u "$_FUSE_MONFD" cmd && test "$cmd" = mount || exit 1
            printf '\000\000\000\000' >&"$_FUSE_MONFD" || exit 2
            IFS= read -r -u "$_FUSE_MONFD" cmd; test "$cmd" = unmount
            "#,
        ]);
        session.mount_with(cmd).unwrap();
        assert!(!Arc::ptr_eq(&old_channel.file_lock, &session.file_lock));
        session.umount_with(TEST_TIMEOUT).unwrap();
    }

    #[test]
    fn test_mount_requires_confirmed_helper_exit() {
        // Either mount() or umount() can observe the wait failure first.
        for mount_first in [true, false] {
            let (_dir, mut session) = new_session();
            let (monitor, _monitor_peer) = UnixStream::pair().unwrap();
            let (status, exit) = mpsc::channel();
            session.helper = Some(FuseTHelper::new(
                File::from(OwnedFd::from(monitor)),
                exit,
                MountStatus::Ready,
            ));
            status.send(Err(Errno::ECHILD.into())).unwrap();
            drop(status);
            if mount_first {
                assert!(session
                    .mount()
                    .unwrap_err()
                    .to_string()
                    .contains("teardown"));
            }

            let err = session.umount_with(TEST_TIMEOUT).unwrap_err().to_string();
            assert!(err.contains("wait for fuse-t helper"), "{}", err);
            assert_eq!(
                session.umount_with(TEST_TIMEOUT).unwrap_err().to_string(),
                err
            );
            assert!(session
                .mount()
                .unwrap_err()
                .to_string()
                .contains("teardown"));
        }
    }

    #[test]
    fn test_reaper_disconnect_keeps_remount_blocked() {
        let (_dir, mut session) = new_session();
        let (monitor, _monitor_peer) = UnixStream::pair().unwrap();
        monitor.shutdown(std::net::Shutdown::Write).unwrap();
        let (status, exit) = mpsc::channel();
        drop(status);
        session.helper = Some(FuseTHelper::new(
            File::from(OwnedFd::from(monitor)),
            exit,
            MountStatus::Ready,
        ));

        let err = session.umount_with(TEST_TIMEOUT).unwrap_err().to_string();
        assert!(err.contains("fuse-t helper reaper stopped"), "{}", err);
        assert!(err.contains("send fuse-t unmount"), "{}", err);
        assert_eq!(
            session.umount_with(TEST_TIMEOUT).unwrap_err().to_string(),
            err
        );
        assert!(session
            .mount()
            .unwrap_err()
            .to_string()
            .contains("teardown"));
    }

    #[test]
    fn test_umount_retries_wait_without_resending() {
        let (_dir, mut session) = new_session();
        let (monitor, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(TEST_TIMEOUT)).unwrap();
        let (status, exit) = mpsc::channel();
        session.helper = Some(FuseTHelper::new(
            File::from(OwnedFd::from(monitor)),
            exit,
            MountStatus::Ready,
        ));
        let err = session.umount_with(Duration::from_millis(30)).unwrap_err();
        assert!(err
            .to_string()
            .contains("waiting for fuse-t helper to exit"));
        assert!(session
            .mount()
            .unwrap_err()
            .to_string()
            .contains("teardown"));
        let mut command = Vec::new();
        std::io::Read::read_to_end(&mut peer, &mut command).unwrap();
        assert_eq!(command, b"unmount");
        assert!(session.helper.as_ref().unwrap().monitor.is_none());
        status.send(Ok(ExitStatus::default())).unwrap();
        session.umount_with(TEST_TIMEOUT).unwrap();
        assert!(session.helper.is_none());
    }

    #[test]
    fn test_reaper_survives_helper_drop_without_signaling_child() {
        let (monitor, _peer) = UnixStream::pair().unwrap();
        let (reaper, exit) = prepare_reaper().unwrap();
        let mut child = Command::new("/bin/sh")
            .args(["-c", "IFS= read -r ignored; exit 0"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let input = child.stdin.take();
        let pid = Pid::from_raw(child.id() as libc::pid_t);
        reaper.send(child).unwrap();
        let (_dir, mut session) = new_session();
        session.helper = Some(FuseTHelper::new(
            File::from(OwnedFd::from(monitor)),
            exit,
            MountStatus::Ready,
        ));
        let err = session.umount_with(Duration::from_millis(30)).unwrap_err();
        assert!(err
            .to_string()
            .contains("waiting for fuse-t helper to exit"));
        let mut helper = session.helper.take().unwrap();
        // Keep the receiver only to observe completion after dropping the helper.
        let status = std::mem::replace(helper.exit.get_mut().unwrap(), mpsc::channel().1);
        assert!(matches!(status.try_recv(), Err(mpsc::TryRecvError::Empty)));
        drop(helper);
        drop(session);
        drop(input);
        assert!(status
            .recv_timeout(TEST_TIMEOUT)
            .unwrap()
            .unwrap()
            .success());
        assert_reaped(pid);
    }

    #[test]
    fn test_umount_waits_for_complete_mount_status_before_sending() {
        let (_dir, mut session) = new_session();
        let (monitor, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(TEST_TIMEOUT)).unwrap();
        let monitor = File::from(OwnedFd::from(monitor));
        let waiter = spawn_mount_waiter(&monitor).unwrap();
        let (status, exit) = mpsc::channel();
        session.helper = Some(FuseTHelper::new(
            monitor,
            exit,
            MountStatus::Waiting(waiter),
        ));
        peer.write_all(&[0; 2]).unwrap();
        let err = session.umount_with(Duration::ZERO).unwrap_err();
        assert!(err.to_string().contains("mount status before unmount"));
        assert!(session.helper.as_ref().unwrap().monitor.is_some());
        peer.write_all(&[0; 2]).unwrap();
        status.send(Ok(ExitStatus::default())).unwrap();
        session.umount_with(TEST_TIMEOUT).unwrap();
        let mut command = Vec::new();
        std::io::Read::read_to_end(&mut peer, &mut command).unwrap();
        assert_eq!(command, b"unmount");
    }

    #[test]
    fn test_umount_retries_when_no_command_was_written() {
        let (_dir, mut session) = new_session();
        let (helper, pid) = fake_helper("IFS= read -r cmd; test \"$cmd\" = unmount");
        session.helper = Some(helper);
        let err = session.umount_with(Duration::ZERO).unwrap_err();
        assert!(err.to_string().contains("timed out sending fuse-t unmount"));
        assert!(session.helper.as_ref().unwrap().monitor.is_some());
        session.umount_with(TEST_TIMEOUT).unwrap();
        assert_reaped(pid);
    }

    #[test]
    fn test_umount_retains_permanent_send_error_across_timeout() {
        let (_dir, mut session) = new_session();
        let (monitor, _peer) = UnixStream::pair().unwrap();
        monitor.shutdown(std::net::Shutdown::Write).unwrap();
        let (status, exit) = mpsc::channel();
        session.helper = Some(FuseTHelper::new(
            File::from(OwnedFd::from(monitor)),
            exit,
            MountStatus::Ready,
        ));
        let err = session.umount_with(Duration::from_millis(30)).unwrap_err();
        assert!(err.to_string().contains("send fuse-t unmount"));
        assert!(session.helper.as_ref().unwrap().monitor.is_none());
        status.send(Ok(ExitStatus::default())).unwrap();
        let err = session.umount_with(TEST_TIMEOUT).unwrap_err();
        assert!(err.to_string().contains("send fuse-t unmount"));
        assert!(session.helper.is_none());
    }

    #[test]
    fn test_umount_reports_unsuccessful_child_exit() {
        let (_dir, mut session) = new_session();
        let (helper, pid) = fake_helper("IFS= read -r cmd; exit 7");
        session.helper = Some(helper);
        let err = session.umount_with(TEST_TIMEOUT).unwrap_err();
        assert!(err.to_string().contains("exited unsuccessfully"), "{}", err);
        assert!(session.helper.is_none());
        assert_reaped(pid);
    }

    #[test]
    fn test_serving_drop_wakes_worker_after_failed_mount_status() {
        use crate::{SyncFuseServing, SyncServingConfig};
        use fuse_backend_core::api::filesystem::FileSystem;
        use fuse_backend_core::api::server::Server;

        struct StubFileSystem;
        impl FileSystem for StubFileSystem {
            type Inode = u64;
            type Handle = u64;
        }

        let (_dir, mut session) = new_session();
        let (data, data_peer) = UnixStream::pair().unwrap();
        session.set_fuse_file(File::from(OwnedFd::from(data)));
        let (monitor, mut monitor_peer) = UnixStream::pair().unwrap();
        monitor_peer.set_read_timeout(Some(TEST_TIMEOUT)).unwrap();
        let monitor = File::from(OwnedFd::from(monitor));
        let waiter = spawn_mount_waiter(&monitor).unwrap();
        let (status, exit) = mpsc::channel();
        session.helper = Some(FuseTHelper::new(
            monitor,
            exit,
            MountStatus::Waiting(waiter),
        ));
        monitor_peer.write_all(&[0; 2]).unwrap();
        monitor_peer.shutdown(std::net::Shutdown::Write).unwrap();
        assert!(session
            .wait_mount()
            .unwrap_err()
            .to_string()
            .contains("read fuse-t mount status"));
        status.send(Ok(ExitStatus::default())).unwrap();

        let server = Arc::new(Server::new(StubFileSystem));
        let serving = SyncFuseServing::new(session, server, SyncServingConfig::default()).unwrap();
        let (done, stopped) = mpsc::channel();
        let stopper = thread::spawn(move || {
            drop(serving);
            let _ = done.send(());
        });
        // Keep the peer alive until the destructor returns; a mere close of
        // the session's data fd must not be enough to join the worker.
        let result = stopped.recv_timeout(TEST_TIMEOUT);
        drop(data_peer);
        stopper.join().unwrap();
        result.unwrap();

        let mut command = Vec::new();
        std::io::Read::read_to_end(&mut monitor_peer, &mut command).unwrap();
        assert!(command.is_empty());
    }

    #[test]
    fn test_send_unmount_is_bounded_when_peer_does_not_read() {
        let (monitor, _peer) = UnixStream::pair().unwrap();
        monitor.set_nonblocking(true).unwrap();
        loop {
            match send(monitor.as_raw_fd(), b"unmount", MsgFlags::empty()) {
                Ok(n) if n > 0 => continue,
                Err(Errno::EAGAIN) => break,
                result => panic!("could not fill monitor socket: {:?}", result),
            }
        }
        monitor.set_nonblocking(false).unwrap();
        // If the code regresses to a blocking send, fail rather than hang CI.
        monitor.set_write_timeout(Some(TEST_TIMEOUT)).unwrap();
        let monitor = File::from(OwnedFd::from(monitor));
        let start = Instant::now();
        let deadline = start + Duration::from_millis(30);
        assert!(matches!(
            send_unmount(&monitor, deadline),
            UnmountCommand::Retry
        ));
        assert!(start.elapsed() < TEST_TIMEOUT);
    }

    #[test]
    fn test_new_session() {
        let se = FuseSession::new(Path::new("haha"), "foo", "bar", true);
        assert!(se.is_err());

        let dir = TempDir::new().unwrap();
        let se = FuseSession::new(dir.as_path(), "foo", "bar", false);
        assert!(se.is_ok());
    }

    #[test]
    fn test_new_channel() {
        let file = File::open("/dev/null").unwrap();
        let ch = FuseChannel::new(file, Arc::new(Mutex::new(())), 3);
        assert!(ch.is_ok());
    }
}
