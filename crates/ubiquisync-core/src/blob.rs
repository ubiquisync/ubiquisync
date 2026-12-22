//! Immutable files (attachments, documents) stored in a blob remote and fetched only on
//! request.

use std::{
    fs,
    io::{self, Read},
    path::Path,
    sync::Arc,
};

use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::{
    crypto::Hash256,
    hlc::WallTime,
    pack::{BlobRemote, FileRemoteError},
};

/// The hash of a blob's contents.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BlobId(pub Hash256);

pub struct BlobStore {
    remote: Arc<dyn BlobRemote>,
}

#[derive(Error, Debug)]
pub enum BlobError {
    #[error("remote error: {0}")]
    Remote(#[from] FileRemoteError),
    #[error("blob contents don't match its id")]
    HashMismatch,
    #[error("io error: {0}")]
    Io(#[from] io::Error),
}

impl BlobStore {
    pub fn new(remote: Arc<dyn BlobRemote>) -> Self {
        Self { remote }
    }

    /// Upload the file at `src`. Uploading contents the remote already has is a no-op.
    pub async fn put(&self, src: &Path) -> Result<BlobId, BlobError> {
        let id = hash_file(src)?;
        self.remote.put_blob(&blob_name(&id), src).await?;
        Ok(id)
    }

    /// Download to `dst`, verifying the contents hash to `id`. `Ok(false)` if the remote
    /// does not have it. `dst` appears complete and verified or not at all.
    pub async fn fetch(&self, id: &BlobId, dst: &Path) -> Result<bool, BlobError> {
        // the download lands beside `dst` and only moves there once it has been checked
        let temp = dst.with_added_extension(format!("temp-{:x}", WallTime::now().as_millis()));
        let res = self.fetch_via(id, &temp, dst).await;
        if !matches!(res, Ok(true)) {
            let _ = fs::remove_file(&temp);
        }
        res
    }

    async fn fetch_via(&self, id: &BlobId, temp: &Path, dst: &Path) -> Result<bool, BlobError> {
        if !self.remote.get_blob(&blob_name(id), temp).await? {
            return Ok(false);
        }
        if hash_file(temp)? != *id {
            return Err(BlobError::HashMismatch);
        }
        fs::rename(temp, dst)?;
        Ok(true)
    }

    pub async fn exists(&self, id: &BlobId) -> Result<bool, BlobError> {
        Ok(self.remote.stat_blob(&blob_name(id)).await?.is_some())
    }

    /// Deleting a blob the remote does not have is not an error.
    pub async fn delete(&self, id: &BlobId) -> Result<(), BlobError> {
        self.remote.delete_blob(&blob_name(id)).await?;
        Ok(())
    }
}

/// The id of a file: the plain SHA-256 of its contents, read in chunks. The algorithm is
/// chosen here and nowhere else.
fn hash_file(path: &Path) -> io::Result<BlobId> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(BlobId(hasher.finalize().into()))
}

/// The name of a blob in the remote: its id as 64 lowercase hex characters. This is where
/// naming will change when blob encryption is added.
fn blob_name(id: &BlobId) -> String {
    hex::encode(id.0)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use async_trait::async_trait;

    use super::*;
    use crate::pack::{FileRemote, FileRemoteProvider, StdFsRemoteProvider};

    #[tokio::test]
    async fn put_then_fetch_round_trips() {
        let (root, store) = setup("round-trip").await;
        let src = root.join("src");
        fs::write(&src, b"abc").unwrap();

        let id = store.put(&src).await.unwrap();
        assert_eq!(
            hex::encode(id.0),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert!(root.join("remote/blobs").join(hex::encode(id.0)).is_file());
        assert!(store.exists(&id).await.unwrap());

        // the same contents again, from another file
        let again = root.join("again");
        fs::write(&again, b"abc").unwrap();
        assert_eq!(store.put(&again).await.unwrap(), id);
        assert_eq!(file_names(&root.join("remote/blobs")).len(), 1);

        let dst = root.join("out/dst");
        fs::create_dir_all(root.join("out")).unwrap();
        assert!(store.fetch(&id, &dst).await.unwrap());
        assert_eq!(fs::read(&dst).unwrap(), b"abc");
        assert_eq!(file_names(&root.join("out")), ["dst"]);
        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn missing_blob() {
        let (root, store) = setup("missing").await;
        let id = BlobId([7; 32]);
        let dst = root.join("dst");

        assert!(!store.exists(&id).await.unwrap());
        assert!(!store.fetch(&id, &dst).await.unwrap());
        assert_eq!(file_names(&root), [] as [&str; 0]);
        store.delete(&id).await.unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn delete_removes_the_blob() {
        let (root, store) = setup("delete").await;
        let src = root.join("src");
        fs::write(&src, b"abc").unwrap();
        let id = store.put(&src).await.unwrap();

        store.delete(&id).await.unwrap();
        assert!(!store.exists(&id).await.unwrap());
        assert!(!store.fetch(&id, &root.join("dst")).await.unwrap());
        store.delete(&id).await.unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn altered_blob_fails_fetch() {
        let (root, store) = setup("altered").await;
        let src = root.join("src");
        fs::write(&src, b"abc").unwrap();
        let id = store.put(&src).await.unwrap();
        fs::write(root.join("remote/blobs").join(hex::encode(id.0)), b"abd").unwrap();

        fs::create_dir_all(root.join("out")).unwrap();
        let res = store.fetch(&id, &root.join("out/dst")).await;
        assert!(matches!(res, Err(BlobError::HashMismatch)));
        assert_eq!(file_names(&root.join("out")), [] as [&str; 0]);
        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn large_file_round_trips() {
        let (root, store) = setup("large").await;
        let data: Vec<u8> = (0..5u32 << 20).map(|i| (i % 251) as u8).collect();
        let src = root.join("src");
        fs::write(&src, &data).unwrap();

        let id = store.put(&src).await.unwrap();
        assert_eq!(id.0, <[u8; 32]>::from(Sha256::digest(&data)));
        let dst = root.join("dst");
        assert!(store.fetch(&id, &dst).await.unwrap());
        assert!(fs::read(&dst).unwrap() == data);
        let _ = fs::remove_dir_all(&root);
    }

    /// A temp file left in `blobs/` by an upload that died is not a blob.
    #[tokio::test]
    async fn leftover_temp_file_is_not_a_blob() {
        let (root, store) = setup("leftover").await;
        let src = root.join("src");
        fs::write(&src, b"abc").unwrap();
        let id = hash_file(&src).unwrap();
        let blobs = root.join("remote/blobs");
        fs::create_dir_all(&blobs).unwrap();
        fs::write(blobs.join(format!("{}.temp-1", blob_name(&id))), b"ab").unwrap();

        assert!(!store.exists(&id).await.unwrap());
        assert!(!store.fetch(&id, &root.join("dst")).await.unwrap());
        assert_eq!(store.put(&src).await.unwrap(), id);
        assert!(store.exists(&id).await.unwrap());
        let _ = fs::remove_dir_all(&root);
    }

    /// The folder remote's copy fails partway (reading a directory fails after the temp
    /// file is created), and nothing is left under the final name or beside it.
    #[tokio::test]
    async fn failed_folder_copy_leaves_nothing() {
        let root = temp_root("failed-copy");
        let remote = StdFsRemoteProvider
            .init(root.join("remote").to_str().unwrap())
            .await
            .unwrap();
        let blobs: &dyn BlobRemote = &*remote;

        assert!(blobs.put_blob("name", &root).await.is_err());
        assert_eq!(blobs.stat_blob("name").await.unwrap(), None);
        assert_eq!(file_names(&root.join("remote/blobs")), [] as [&str; 0]);

        // the same on the way down: a blob that can't be read as a file
        fs::create_dir_all(root.join("remote/blobs/dir")).unwrap();
        fs::create_dir_all(root.join("out")).unwrap();
        assert!(blobs.get_blob("dir", &root.join("out/dst")).await.is_err());
        assert_eq!(file_names(&root.join("out")), [] as [&str; 0]);
        let _ = fs::remove_dir_all(&root);
    }

    /// A download that dies partway, even from a remote that leaves its partial file
    /// behind, puts nothing at `dst`.
    #[tokio::test]
    async fn interrupted_fetch_leaves_nothing() {
        let root = temp_root("interrupted");
        let store = BlobStore::new(Arc::new(HalfGetRemote));

        let res = store.fetch(&BlobId([7; 32]), &root.join("dst")).await;
        assert!(matches!(res, Err(BlobError::Remote(_))));
        assert_eq!(file_names(&root), [] as [&str; 0]);
        let _ = fs::remove_dir_all(&root);
    }

    async fn setup(name: &str) -> (PathBuf, BlobStore) {
        let root = temp_root(name);
        let remote = StdFsRemoteProvider
            .init(root.join("remote").to_str().unwrap())
            .await
            .unwrap();
        let remote: Arc<dyn FileRemote> = remote.into();
        (root, BlobStore::new(remote))
    }

    fn temp_root(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("ubiquisync-blob-{name}"));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }

    fn file_names(dir: &Path) -> Vec<String> {
        fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect()
    }

    /// A remote whose blob downloads write half a file and then fail.
    struct HalfGetRemote;

    #[async_trait]
    impl BlobRemote for HalfGetRemote {
        async fn put_blob(&self, _name: &str, _src: &Path) -> Result<(), FileRemoteError> {
            unimplemented!()
        }

        async fn get_blob(&self, _name: &str, dst: &Path) -> Result<bool, FileRemoteError> {
            fs::write(dst, b"half")?;
            Err(FileRemoteError::Other("connection lost".into()))
        }

        async fn stat_blob(&self, _name: &str) -> Result<Option<u64>, FileRemoteError> {
            unimplemented!()
        }

        async fn delete_blob(&self, _name: &str) -> Result<(), FileRemoteError> {
            unimplemented!()
        }
    }
}
