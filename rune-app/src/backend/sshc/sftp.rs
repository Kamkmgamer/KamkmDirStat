//! A blocking SFTP client over a [`Session`], for listing folders (the Go app's SFTP scan
//! fallback) and downloading files.

use super::session::Session;
use super::{CANCELLED, rt};
use russh_sftp::client::SftpSession;
use russh_sftp::protocol::FileAttributes;
use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::io::AsyncReadExt;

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
        rt().block_on(async {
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
            let sftp = SftpSession::new(channel.into_stream())
                .await
                .map_err(|e| format!("sftp: {e}"))?;
            sftp.set_timeout(60);
            Ok(Sftp { inner: Arc::new(sftp), _session: self.clone() })
        })
    }
}

impl Sftp {
    /// Lists a folder.
    pub fn read_dir(&self, path: &str) -> Result<Vec<RemoteEntry>, String> {
        let entries = rt().block_on(self.inner.read_dir(path)).map_err(|e| e.to_string())?;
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
        let result = rt().block_on(async {
            let mut file = self.inner.open(remote).await.map_err(|e| e.to_string())?;
            let total = file.metadata().await.ok().and_then(|m| m.size).unwrap_or(0);
            let mut out = std::fs::File::create(local).map_err(|e| e.to_string())?;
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
            out.flush().map_err(|e| e.to_string())?;
            let _ = file.close().await;
            Ok(done)
        });
        if result.is_err() {
            let _ = std::fs::remove_file(local);
        }
        result
    }

    /// Closes this SFTP channel (clones then fail).
    pub fn close(&self) {
        let _ = rt().block_on(self.inner.close());
    }
}
