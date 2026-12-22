use std::{
    fs,
    io::{self, ErrorKind, Write},
    path::{Path, PathBuf},
};

use async_trait::async_trait;
use thiserror::Error;

use crate::{
    blob::{run_blocking, temp_path},
    hlc::WallTime,
    pack::BLOBS_DIR,
};

/// Every file remote also stores blobs (see [`BlobRemote`]).
#[async_trait]
pub trait FileRemote: BlobRemote {
    async fn list(&self, dir: &str) -> Result<Vec<DirEntry>, FileRemoteError>;
    async fn read(&self, path: &str) -> Result<Option<Vec<u8>>, FileRemoteError>;
    async fn write(&self, path: &str, data: &[u8]) -> Result<(), FileRemoteError>;
    async fn delete(&self, path: &str) -> Result<(), FileRemoteError>;
}

/// Immutable files stored by opaque name. A blob remote need not be a [`FileRemote`].
///
/// Callers go through [`BlobStore`](crate::blob::BlobStore), which picks the names and
/// checks what comes back. What an implementation can rely on and must provide:
///
/// - **Names** are at most 85 bytes of lowercase hex digits, decimal digits and `-`. One
///   name only ever stands for one sequence of bytes.
/// - **Several devices** call the same remote at once. Two uploads of one name must leave
///   exactly one blob under it; where the store allows two files of the same name, the
///   implementation has to prevent or resolve that itself.
/// - **Dropped futures**: a call may be abandoned at any await point. It may stop there or
///   finish in the background, but must never leave a partial blob under `name`.
/// - **Errors**: [`FileRemoteError::Other`] for anything that may work on a retry (offline,
///   timeouts, rate limits), [`FileRemoteError::Fatal`] for what will not.
#[async_trait]
pub trait BlobRemote: Send + Sync {
    /// Upload the file at `src` as `name`. The blob appears under `name` complete or not at
    /// all. If `name` already exists this is a no-op, or replaces it with the same bytes.
    async fn put_blob(&self, name: &str, src: &Path) -> Result<(), FileRemoteError>;
    /// Download `name` to the file `dst`, replacing it if it exists. `Ok(false)` if the
    /// remote does not have `name`. The directory of `dst` exists. `dst` need not appear
    /// atomically: the caller treats it as scratch until this returns `Ok(true)`, and
    /// removes it otherwise.
    async fn get_blob(&self, name: &str, dst: &Path) -> Result<bool, FileRemoteError>;
    /// The exact length in bytes of the blob's contents if present, `None` if not. It
    /// must equal the length of the file that was uploaded: a blob whose size differs is
    /// taken for damaged and uploaded again. A store that does not report sizes has to
    /// record them itself.
    async fn stat_blob(&self, name: &str) -> Result<Option<u64>, FileRemoteError>;
    /// Deleting a name that does not exist is not an error.
    async fn delete_blob(&self, name: &str) -> Result<(), FileRemoteError>;
}

#[async_trait]
pub trait FileRemoteProvider: Send + Sync {
    /// Initializes a remote with a provider specific config string.
    async fn init(&self, config: &str) -> Result<Box<dyn FileRemote>, FileRemoteError>;
}

type BoxError = Box<dyn core::error::Error + Send + Sync>;

#[derive(Debug, Error)]
pub enum FileRemoteError {
    #[error("fatal error: {0}")]
    Fatal(BoxError),
    #[error("other error, possibly transient: {0}")]
    Other(BoxError),
}

impl From<std::io::Error> for FileRemoteError {
    fn from(e: std::io::Error) -> Self {
        Self::Other(Box::new(e))
    }
}

pub struct StdFsRemote {
    root: PathBuf,
}

pub struct StdFsRemoteProvider;

pub struct DirEntry {
    pub file_name: String,
    pub file_type: FileType,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileType {
    File,
    Dir,
}

#[async_trait]
impl FileRemoteProvider for StdFsRemoteProvider {
    async fn init(&self, config: &str) -> Result<Box<dyn FileRemote>, FileRemoteError> {
        Ok(Box::new(StdFsRemote {
            root: config.into(),
        }))
    }
}

#[async_trait]
impl FileRemote for StdFsRemote {
    async fn list(&self, dir: &str) -> Result<Vec<DirEntry>, FileRemoteError> {
        let mut res = vec![];
        let dir_res = match fs::read_dir(self.root.join(dir)) {
            Ok(res) => res,
            Err(e) => {
                if e.kind() == ErrorKind::NotFound {
                    return Ok(vec![]);
                } else {
                    return Err(e.into());
                }
            }
        };
        for e in dir_res {
            let e = e?;
            let file_type = e.file_type()?;
            let file_type = if file_type.is_file() {
                FileType::File
            } else if file_type.is_dir() {
                FileType::Dir
            } else {
                // skip symlinks
                continue;
            };
            let Ok(file_name) = e.file_name().into_string() else {
                continue;
            };
            res.push(DirEntry {
                file_name,
                file_type,
            })
        }
        Ok(res)
    }

    async fn read(&self, path: &str) -> Result<Option<Vec<u8>>, FileRemoteError> {
        match fs::read(self.root.join(path)) {
            Ok(res) => Ok(Some(res)),
            Err(e) => {
                if e.kind() == ErrorKind::NotFound {
                    Ok(None)
                } else {
                    Err(e.into())
                }
            }
        }
    }

    async fn write(&self, path: &str, data: &[u8]) -> Result<(), FileRemoteError> {
        let path = self.root.join(path);
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let temp_name =
            path.with_added_extension(format!("temp-{:x}", WallTime::now().as_millis()));
        {
            let mut f = fs::File::create(&temp_name)?;
            f.write_all(data)?;
            f.sync_all()?;
        }
        fs::rename(temp_name, path)?;

        Ok(())
    }

    async fn delete(&self, path: &str) -> Result<(), FileRemoteError> {
        // do we allow deleting directories too?
        match fs::remove_file(self.root.join(path)) {
            Ok(_) => Ok(()),
            Err(e) => {
                if e.kind() == ErrorKind::NotFound {
                    Ok(())
                } else {
                    Err(e.into())
                }
            }
        }
    }
}

#[async_trait]
impl BlobRemote for StdFsRemote {
    async fn put_blob(&self, name: &str, src: &Path) -> Result<(), FileRemoteError> {
        let (path, src) = (self.blob_path(name), src.to_path_buf());
        run_blocking(move || {
            if path.is_file() {
                return Ok(());
            }
            copy_then_rename(&mut fs::File::open(src)?, &path)
        })
        .await?;
        Ok(())
    }

    async fn get_blob(&self, name: &str, dst: &Path) -> Result<bool, FileRemoteError> {
        let (path, dst) = (self.blob_path(name), dst.to_path_buf());
        let found = run_blocking(move || {
            let mut src = match fs::File::open(path) {
                Ok(f) => f,
                Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
                Err(e) => return Err(e),
            };
            copy_then_rename(&mut src, &dst)?;
            Ok(true)
        })
        .await?;
        Ok(found)
    }

    async fn stat_blob(&self, name: &str) -> Result<Option<u64>, FileRemoteError> {
        match fs::metadata(self.blob_path(name)) {
            Ok(meta) => Ok(meta.is_file().then_some(meta.len())),
            Err(e) => {
                if e.kind() == ErrorKind::NotFound {
                    Ok(None)
                } else {
                    Err(e.into())
                }
            }
        }
    }

    async fn delete_blob(&self, name: &str) -> Result<(), FileRemoteError> {
        self.delete(&format!("{BLOBS_DIR}/{name}")).await
    }
}

impl StdFsRemote {
    fn blob_path(&self, name: &str) -> PathBuf {
        self.root.join(BLOBS_DIR).join(name)
    }
}

/// Streams `src` into a temp file beside `dst`, then renames it into place, so `dst` is
/// never seen half written.
fn copy_then_rename(src: &mut fs::File, dst: &Path) -> io::Result<()> {
    if let Some(dir) = dst.parent() {
        fs::create_dir_all(dir)?;
    }
    let temp_name = temp_path(dst);
    let res = (|| {
        let mut f = fs::File::create(&temp_name)?;
        io::copy(src, &mut f)?;
        f.sync_all()?;
        fs::rename(&temp_name, dst)
    })();
    if res.is_err() {
        let _ = fs::remove_file(&temp_name);
    }
    res
}
