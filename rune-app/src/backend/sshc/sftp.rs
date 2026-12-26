//! A blocking SFTP client over a [`Session`], for listing folders (the Go app's SFTP scan
//! fallback) and transferring files.

use super::session::Session;
use super::{CANCELLED, block_on_cancellable, rt};
use russh_sftp::client::SftpSession;
use russh_sftp::protocol::{FileAttributes, OpenFlags};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// What a remote entry is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    File,
    Dir,
    Symlink,
    Other,
}

/// The attributes of a remote file, from `lstat`/`stat` or a folder listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteStat {
    pub size: u64,
    /// The Unix mode, file type bits included (0 when the server sent none).
    pub mode: u32,
    pub kind: FileKind,
    /// Modification time, seconds since the Unix epoch.
    pub mtime: Option<i64>,
}

/// One entry of a folder listing (never "." or "..").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteEntry {
    pub name: String,
    pub size: u64,
    pub mode: u32,
    pub kind: FileKind,
    pub mtime: Option<i64>,
}

fn stat_of(a: &FileAttributes) -> RemoteStat {
    let mode = a.permissions.unwrap_or(0);
    let kind = match mode & 0o170000 {
        0o040000 => FileKind::Dir,
        0o100000 => FileKind::File,
        0o120000 => FileKind::Symlink,
        0 => FileKind::File, // no type bits: treat as a plain file, as Go's FileMode does
        _ => FileKind::Other,
    };
    RemoteStat { size: a.size.unwrap_or(0), mode, kind, mtime: a.mtime.map(i64::from) }
}

/// An SFTP client. Clones share one SFTP channel; open more with [`Session::sftp`] to list
/// several folders at once over separate channels.
#[derive(Clone)]
pub struct Sftp {
    inner: Arc<SftpSession>,
    _session: Session,
}

/// The error of [`Session::sftp`] on a server that does not allow SFTP.
pub const SFTP_REFUSED: &str = "sftp: the server refused the SFTP subsystem";
/// How long [`Session::sftp`] waits for the server to accept the subsystem.
const SUBSYSTEM_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

impl Session {
    /// Opens an SFTP channel. Fails at once with [`SFTP_REFUSED`] when the server refuses
    /// the SFTP subsystem.
    pub fn sftp(&self) -> Result<Sftp, String> {
        self.sftp_cancellable(None)
    }

    /// Opens an SFTP channel, aborting with [`CANCELLED`] if `cancel` is set while waiting.
    pub fn sftp_cancellable(&self, cancel: Option<&AtomicBool>) -> Result<Sftp, String> {
        block_on_cancellable(cancel, self.sftp_async())
    }

    /// Async implementation of [`Session::sftp`], usable from inside the shared Tokio runtime.
    pub(crate) async fn sftp_async(&self) -> Result<Sftp, String> {
        let mut channel = self.open_channel().await?;
        channel
            .request_subsystem(true, "sftp")
            .await
            .map_err(|e| format!("sftp: {e}"))?;
        // Wait for the server's answer, so a server that refuses SFTP fails at once
        // instead of after the SFTP init timeout.
        let answer = async {
            loop {
                match channel.wait().await {
                    Some(russh::ChannelMsg::Success) => return Ok(()),
                    Some(russh::ChannelMsg::Failure) => return Err(SFTP_REFUSED.to_string()),
                    Some(russh::ChannelMsg::Eof | russh::ChannelMsg::Close) | None => {
                        return Err(SFTP_REFUSED.to_string());
                    }
                    Some(_) => {}
                }
            }
        };
        match tokio::time::timeout(SUBSYSTEM_TIMEOUT, answer).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                let _ = channel.close().await;
                return Err(e);
            }
            Err(_) => {
                let _ = channel.close().await;
                return Err("sftp: the server did not answer the SFTP request in time".into());
            }
        }
        let cfg = russh_sftp::client::Config {
            max_packet_len: 262_144,
            max_concurrent_reads: 64,
            max_concurrent_writes: 64,
            max_write_packet_len: 131_072,
            request_timeout_secs: 60,
        };
        let sftp = SftpSession::new_with_config(channel.into_stream(), cfg)
            .await
            .map_err(|e| format!("sftp: {e}"))?;
        sftp.set_timeout(60);
        Ok(Sftp { inner: Arc::new(sftp), _session: self.clone() })
    }
}

impl Sftp {
    /// Resolve the session's starting directory, including on chrooted servers.
    pub fn home_dir(&self) -> Option<String> {
        rt().block_on(self.inner.canonicalize(".")).ok()
            .filter(|path| path.starts_with('/') && !path.contains('\0'))
    }

    /// Lists a folder.
    pub fn read_dir(&self, path: &str) -> Result<Vec<RemoteEntry>, String> {
        rt().block_on(self.read_dir_async(path))
    }

    /// Async directory listing that multiplexes safely over one SFTP channel.
    pub(crate) async fn read_dir_async(&self, path: &str) -> Result<Vec<RemoteEntry>, String> {
        let entries = self.inner.read_dir(path).await.map_err(|e| e.to_string())?;
        Ok(entries
            .map(|e| {
                let s = stat_of(&e.metadata());
                RemoteEntry { name: e.file_name(), size: s.size, mode: s.mode, kind: s.kind, mtime: s.mtime }
            })
            .collect())
    }

    /// The attributes of `path` itself, not following a final symlink.
    pub fn lstat(&self, path: &str) -> Result<RemoteStat, String> {
        rt().block_on(self.inner.symlink_metadata(path))
            .map(|a| stat_of(&a))
            .map_err(|e| e.to_string())
    }

    /// The attributes of `path`, following symlinks.
    pub fn stat(&self, path: &str) -> Result<RemoteStat, String> {
        rt().block_on(self.inner.metadata(path))
            .map(|a| stat_of(&a))
            .map_err(|e| e.to_string())
    }

    /// Copies `remote` to the local file `local`, calling `progress(done, total)` on this
    /// thread as bytes arrive (`total` is 0 when unknown). Setting `cancel` stops it with
    /// [`CANCELLED`]. On any failure the partial local file is removed. Returns the bytes
    /// copied.
    pub fn download(
        &self,
        remote: &str,
        local: &Path,
        progress: &mut dyn FnMut(u64, u64),
        cancel: &AtomicBool,
    ) -> Result<u64, String> {
        let result = self.copy_to_local(remote, None, progress, cancel, || std::fs::File::create(local));
        if result.is_err() {
            let _ = std::fs::remove_file(local);
        }
        result
    }

    /// Like [`Sftp::download`], reusing an already-fetched [`RemoteStat`] to avoid an
    /// extra `fstat` round trip.
    pub fn download_with_stat(
        &self,
        remote: &str,
        local: &Path,
        stat: &RemoteStat,
        progress: &mut dyn FnMut(u64, u64),
        cancel: &AtomicBool,
    ) -> Result<u64, String> {
        let result = self.copy_to_local(remote, Some(stat), progress, cancel, || std::fs::File::create(local));
        if result.is_err() {
            let _ = std::fs::remove_file(local);
        }
        result
    }

    /// A dropped local folder is the parent. Only accept a single portable basename from the server.
    pub fn download_into(
        &self,
        remote: &str,
        directory: &Path,
        progress: &mut dyn FnMut(u64, u64),
        cancel: &AtomicBool,
    ) -> Result<u64, String> {
        if cancel.load(Ordering::Relaxed) {
            return Err(CANCELLED.into());
        }
        let name = remote.rsplit('/').next().unwrap_or_default();
        safe_child(name)?;
        let meta = directory.symlink_metadata().map_err(|e| e.to_string())?;
        if !meta.is_dir() || crate::backend::cleanup::platform::is_link(directory, &meta) {
            return Err("Drop a regular local folder to receive the download.".into());
        }
        let target = directory.join(name);
        match self.lstat(remote)?.kind {
            FileKind::File => self.download_new(remote, &target, progress, cancel),
            FileKind::Dir => self.transfer_folder(&target, remote, false, progress, cancel),
            _ => Err("Choose a regular remote file or folder.".into()),
        }
    }

    /// Downloads to a temporary sibling, then publishes it without replacing an existing path.
    pub fn download_new(
        &self,
        remote: &str,
        local: &Path,
        progress: &mut dyn FnMut(u64, u64),
        cancel: &AtomicBool,
    ) -> Result<u64, String> {
        if cancel.load(Ordering::Relaxed) {
            return Err(CANCELLED.into());
        }
        let dir = local
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .ok_or("Choose a local destination file.")?;
        if local.symlink_metadata().is_ok() {
            return Err("The local destination already exists. Choose a new file name.".into());
        }
        let stat = block_on_cancellable(Some(cancel), async {
            self.inner
                .symlink_metadata(remote)
                .await
                .map(|a| stat_of(&a))
                .map_err(|e| e.to_string())
        })?;
        if stat.kind != FileKind::File {
            return Err("Choose a regular remote file.".into());
        }
        let temp = tempfile::NamedTempFile::new_in(dir).map_err(|e| e.to_string())?;
        let done = self.copy_to_local(remote, Some(&stat), progress, cancel, || temp.reopen())?;
        if cancel.load(Ordering::Relaxed) {
            return Err(CANCELLED.into());
        }
        commit_download(temp, local)?;
        Ok(done)
    }

    fn copy_to_local(
        &self,
        remote: &str,
        known_stat: Option<&RemoteStat>,
        progress: &mut dyn FnMut(u64, u64),
        cancel: &AtomicBool,
        open_output: impl FnOnce() -> std::io::Result<std::fs::File>,
    ) -> Result<u64, String> {
        if let Some(st) = known_stat
            && st.kind != FileKind::File
        {
            return Err("Choose a regular remote file.".into());
        }
        block_on_cancellable(Some(cancel), async {
            let mut file = self.inner.open(remote).await.map_err(|e| e.to_string())?;
            let result = async {
                let total = match known_stat {
                    Some(st) => st.size,
                    None => {
                        let meta = file.metadata().await.ok();
                        if let Some(m) = &meta
                            && stat_of(m).kind != FileKind::File
                        {
                            return Err("Choose a regular remote file.".into());
                        }
                        meta.and_then(|m| m.size).unwrap_or(0)
                    }
                };
                let raw_out = open_output().map_err(|e| e.to_string())?;
                let mut out = BufWriter::with_capacity(1024 * 1024, raw_out);
                let mut buf = vec![0u8; 256 * 1024];
                let mut done = 0u64;
                progress(0, total);
                loop {
                    if cancel.load(Ordering::Relaxed) {
                        return Err(CANCELLED.to_string());
                    }
                    let n = file.read(&mut buf).await.map_err(|e| e.to_string())?;
                    if n == 0 {
                        break;
                    }
                    out.write_all(&buf[..n]).map_err(|e| e.to_string())?;
                    done += n as u64;
                    progress(done, total);
                }
                if let Some(stat) = known_stat
                    && done != stat.size
                {
                    return Err("Remote file changed during transfer.".into());
                }
                out.flush().map_err(|e| e.to_string())?;
                Ok(done)
            }
            .await;
            let _ = file.close().await;
            result
        })
    }

    /// Uploads a single file. SFTP exclusive creation rejects existing files and symlinks.
    /// Failed or cancelled uploads attempt to remove the partial remote file.
    pub fn upload_new(
        &self,
        local: &Path,
        remote: &str,
        progress: &mut dyn FnMut(u64, u64),
        cancel: &AtomicBool,
    ) -> Result<u64, String> {
        if cancel.load(Ordering::Relaxed) {
            return Err(CANCELLED.into());
        }
        let raw_input = open_regular_local(local)?;
        let metadata = raw_input.metadata().map_err(|e| e.to_string())?;
        if !metadata.is_file() {
            return Err("Choose a regular local file.".into());
        }
        let total = metadata.len();
        let mut input = BufReader::with_capacity(1024 * 1024, raw_input);
        let created = AtomicBool::new(false);
        let result = block_on_cancellable(Some(cancel), async {
            if cancel.load(Ordering::Relaxed) {
                return Err(CANCELLED.into());
            }
            let flags = OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUDE;
            let mut output = self.inner.open_with_flags(remote, flags).await
                .map_err(|e| format!("Could not create {remote} as a new file. {e}"))?;
            created.store(true, Ordering::Relaxed);
            let body = async {
                let mut buf = vec![0u8; 256 * 1024];
                let mut done = 0u64;
                progress(0, total);
                loop {
                    if cancel.load(Ordering::Relaxed) {
                        return Err(CANCELLED.to_string());
                    }
                    let n = input.read(&mut buf).map_err(|e| e.to_string())?;
                    if n == 0 {
                        break;
                    }
                    output.write_all(&buf[..n]).await.map_err(|e| e.to_string())?;
                    done += n as u64;
                    progress(done, total);
                }
                if done != total {
                    return Err("Local file changed during transfer.".into());
                }
                output.flush().await.map_err(|e| e.to_string())?;
                Ok(done)
            }.await;
            let closed = output.close().await.map_err(|e| e.to_string());
            body.and_then(|done| closed.map(|()| done))
        });
        match result {
            Ok(done) => Ok(done),
            Err(e) if created.load(Ordering::Relaxed) => {
                let removed = rt()
                    .block_on(async { tokio::time::timeout(
                        std::time::Duration::from_secs(5),
                        self.inner.remove_file(remote),
                    ).await })
                    .is_ok_and(|r| r.is_ok());
                if removed {
                    Err(e)
                } else {
                    Err(format!("{e}. A partial upload may remain at {remote}."))
                }
            }
            Err(e) => Err(e),
        }
    }

    /// Folder transfers resume at file boundaries. Never overwrite an existing
    /// file. Verify matching sizes byte-for-byte before skipping completed files.
    pub fn transfer_folder(
        &self,
        local: &Path,
        remote: &str,
        upload: bool,
        progress: &mut dyn FnMut(u64, u64),
        cancel: &AtomicBool,
    ) -> Result<u64, String> {
        let mut todo = vec![(local.to_path_buf(), remote.to_owned(), 0usize)];
        let mut bytes = 0u64;
        while let Some((path, server, depth)) = todo.pop() {
            if cancel.load(Ordering::Relaxed) {
                return Err(CANCELLED.into());
            }
            if depth > 128 {
                return Err("Folder tree exceeds 128 levels.".into());
            }
            if upload {
                let meta = path.symlink_metadata().map_err(|e| e.to_string())?;
                if !meta.is_dir() || crate::backend::cleanup::platform::is_link(&path, &meta) {
                    return Err("Choose a local folder without links.".into());
                }
                if self.lstat(&server).is_err() {
                    self.create_folder(&server, cancel)?;
                }
            } else {
                if path.symlink_metadata().is_err() {
                    std::fs::create_dir(&path).map_err(|e| e.to_string())?;
                }
                let meta = path.symlink_metadata().map_err(|e| e.to_string())?;
                if !meta.is_dir() || crate::backend::cleanup::platform::is_link(&path, &meta) {
                    return Err("Refusing a linked or non-directory destination.".into());
                }
            }
            if self.lstat(&server)?.kind != FileKind::Dir {
                return Err(format!("Expected a remote directory at {server}."));
            }
            let children: Vec<String> = if upload {
                std::fs::read_dir(&path)
                    .map_err(|e| e.to_string())?
                    .map(|e| {
                        e.map_err(|e| e.to_string())?
                            .file_name()
                            .into_string()
                            .map_err(|_| "A name is not UTF-8.".to_string())
                    })
                    .collect::<Result<_, _>>()?
            } else {
                self.read_dir(&server)?.into_iter().map(|e| e.name).collect()
            };
            for name in children {
                if cancel.load(Ordering::Relaxed) {
                    return Err(CANCELLED.into());
                }
                safe_child(&name)?;
                let src = path.join(&name);
                let dst = format!("{}/{name}", server.trim_end_matches('/'));
                let local_meta = src.symlink_metadata();
                if let Ok(meta) = &local_meta
                    && (crate::backend::cleanup::platform::is_link(&src, meta) || (!meta.is_file() && !meta.is_dir()))
                {
                    return Err(format!("Unsupported file or link: {}", src.display()));
                }
                let remote_meta = self.lstat(&dst);
                if let Ok(meta) = &remote_meta
                    && !matches!(meta.kind, FileKind::Dir | FileKind::File)
                {
                    return Err(format!("Unsupported file or link: {dst}"));
                }
                let is_dir = if upload {
                    local_meta.as_ref().map_err(|e| e.to_string())?.is_dir()
                } else {
                    remote_meta.as_ref().map_err(Clone::clone)?.kind == FileKind::Dir
                };
                if is_dir {
                    todo.push((src, dst, depth + 1));
                    continue;
                }
                if let (Ok(local), Ok(remote)) = (&local_meta, &remote_meta) {
                    if !local.is_file()
                        || remote.kind != FileKind::File
                        || remote.size != local.len()
                        || !self.identical(&src, &dst, cancel)?
                    {
                        return Err(format!("Different file already exists at {dst}. No replacement made."));
                    }
                    continue;
                }
                let mut update = |n: u64, _| progress(bytes.saturating_add(n), 0);
                let n = if upload {
                    self.upload_new(&src, &dst, &mut update, cancel)?
                } else {
                    self.download_new(&dst, &src, &mut update, cancel)?
                };
                bytes = bytes.saturating_add(n);
            }
        }
        Ok(bytes)
    }
    fn identical(&self, local: &Path, remote: &str, cancel: &AtomicBool) -> Result<bool, String> {
        let mut input = open_regular_local(local)?;
        block_on_cancellable(Some(cancel), async {
            let mut other = self.inner.open(remote).await.map_err(|e| e.to_string())?;
            let mut left = vec![0u8; 128 * 1024];
            let mut right = vec![0u8; 128 * 1024];
            loop {
                if cancel.load(Ordering::Relaxed) {
                    return Err(CANCELLED.into());
                }
                let n = other.read(&mut right).await.map_err(|e| e.to_string())?;
                if n == 0 {
                    return Ok(input.read(&mut left[..1]).map_err(|e| e.to_string())? == 0);
                }
                input.read_exact(&mut left[..n]).map_err(|e| e.to_string())?;
                if left[..n] != right[..n] {
                    return Ok(false);
                }
            }
        })
    }
    pub fn create_folder(&self, remote: &str, cancel: &AtomicBool) -> Result<(), String> {
        block_on_cancellable(Some(cancel), async { self.inner.create_dir(remote).await.map_err(|e| e.to_string()) })
    }

    /// Closes this SFTP channel (clones then fail).
    pub fn close(&self) {
        let _ = rt().block_on(self.inner.close());
    }

    pub(crate) async fn close_async(&self) {
        let _ = self.inner.close().await;
    }
}

fn safe_child(name: &str) -> Result<(), String> {
    if name.is_empty()
        || name.contains(['/', '\\'])
        || !matches!(crate::backend::archive::normalize_entry_path(name), Ok(clean) if clean==name)
    {
        return Err(format!("Unsafe or invalid file name: {name:?}"));
    }
    Ok(())
}

fn open_regular_local(local: &Path) -> Result<std::fs::File, String> {
    let lmeta = std::fs::symlink_metadata(local).map_err(|e| e.to_string())?;
    if crate::backend::cleanup::platform::is_link(local, &lmeta) || !lmeta.is_file() {
        return Err("Choose a regular local file.".into());
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    opts.open(local).map_err(|e| e.to_string())
}

fn commit_download(temp: tempfile::NamedTempFile, local: &Path) -> Result<(), String> {
    temp.persist_noclobber(local).map(|_| ()).map_err(|e| {
        if e.error.kind() == std::io::ErrorKind::AlreadyExists {
            "The local destination already exists. Choose a new file name.".into()
        } else {
            e.error.to_string()
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn downloaded_file_cannot_replace_existing_destination() {
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("original");
        std::fs::write(&destination, b"original").unwrap();
        let mut partial = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
        partial.write_all(b"download").unwrap();
        assert!(commit_download(partial, &destination).is_err());
        assert_eq!(std::fs::read(&destination).unwrap(), b"original");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);

        let mut finished = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
        finished.write_all(b"download").unwrap();
        let new_destination = dir.path().join("new");
        commit_download(finished, &new_destination).unwrap();
        assert_eq!(std::fs::read(new_destination).unwrap(), b"download");
    }
}
