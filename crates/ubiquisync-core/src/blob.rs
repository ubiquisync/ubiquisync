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

/// Identifies a blob by its contents: their plain SHA-256 and their length in bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BlobId {
    pub hash: Hash256,
    pub size: u64,
}

impl BlobId {
    /// The length of [`to_bytes`](Self::to_bytes).
    pub const BYTES: usize = 40;

    /// The 32 hash bytes followed by the size as 8 little-endian bytes.
    pub fn to_bytes(&self) -> [u8; Self::BYTES] {
        let mut out = [0; Self::BYTES];
        out[..32].copy_from_slice(&self.hash);
        out[32..].copy_from_slice(&self.size.to_le_bytes());
        out
    }

    /// The inverse of [`to_bytes`](Self::to_bytes). `None` unless `bytes` is exactly
    /// [`BYTES`](Self::BYTES) long.
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let (hash, size) = bytes.split_first_chunk::<32>()?;
        Some(Self {
            hash: *hash,
            size: u64::from_le_bytes(size.try_into().ok()?),
        })
    }
}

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
        let name = blob_name(&id);
        match self.remote.stat_blob(&name).await? {
            Some(size) if size == id.size => return Ok(id),
            // a file of the wrong size under this name is not this blob
            Some(_) => self.remote.delete_blob(&name).await?,
            None => {}
        }
        self.remote.put_blob(&name, src).await?;
        Ok(id)
    }

    /// Download to `dst`, verifying the contents match `id`. `Ok(false)` if the remote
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

    /// Whether the remote has a file of the right name and size. The contents are only
    /// checked by [`fetch`](Self::fetch).
    pub async fn exists(&self, id: &BlobId) -> Result<bool, BlobError> {
        Ok(self.remote.stat_blob(&blob_name(id)).await? == Some(id.size))
    }

    /// Deleting a blob the remote does not have is not an error.
    pub async fn delete(&self, id: &BlobId) -> Result<(), BlobError> {
        self.remote.delete_blob(&blob_name(id)).await?;
        Ok(())
    }
}

/// The id of a file, read in chunks. The hash algorithm is chosen here and nowhere else.
fn hash_file(path: &Path) -> io::Result<BlobId> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0; 64 * 1024];
    let mut size = 0;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        size += n as u64;
    }
    Ok(BlobId {
        hash: hasher.finalize().into(),
        size,
    })
}

/// The name of a blob in the remote: its hash as 64 lowercase hex characters, `-`, and its
/// size in decimal. This is where naming will change when blob encryption is added.
fn blob_name(id: &BlobId) -> String {
    format!("{}-{}", hex::encode(id.hash), id.size)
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
        let name = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad-3";
        assert_eq!(blob_name(&id), name);
        assert!(root.join("remote/blobs").join(name).is_file());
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
        let id = MISSING;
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
        fs::write(root.join("remote/blobs").join(blob_name(&id)), b"abd").unwrap();
        assert!(store.exists(&id).await.unwrap());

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
        assert_eq!(id.hash, <[u8; 32]>::from(Sha256::digest(&data)));
        assert_eq!(id.size, data.len() as u64);
        let dst = root.join("dst");
        assert!(store.fetch(&id, &dst).await.unwrap());
        assert!(fs::read(&dst).unwrap() == data);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn id_bytes_round_trip() {
        let id = BlobId {
            hash: [7; 32],
            size: 0x0102_0304_0506,
        };
        let bytes = id.to_bytes();
        assert_eq!(bytes[..32], [7; 32]);
        assert_eq!(bytes[32..], [6, 5, 4, 3, 2, 1, 0, 0]);
        assert_eq!(BlobId::from_bytes(&bytes), Some(id));
        assert_eq!(BlobId::from_bytes(&bytes[..39]), None);
        assert_eq!(BlobId::from_bytes(&[bytes.as_slice(), &[0]].concat()), None);
        assert_eq!(BlobId::from_bytes(&[]), None);
    }

    /// A file of the wrong size under a blob's name is not that blob, and `put` replaces it.
    #[tokio::test]
    async fn wrong_size_file_is_replaced() {
        let (root, store) = setup("wrong-size").await;
        let src = root.join("src");
        fs::write(&src, b"abc").unwrap();
        let id = hash_file(&src).unwrap();
        let blobs = root.join("remote/blobs");
        fs::create_dir_all(&blobs).unwrap();
        fs::write(blobs.join(blob_name(&id)), b"ab").unwrap();

        assert!(!store.exists(&id).await.unwrap());
        let res = store.fetch(&id, &root.join("dst")).await;
        assert!(matches!(res, Err(BlobError::HashMismatch)));
        assert_eq!(store.put(&src).await.unwrap(), id);
        assert!(store.exists(&id).await.unwrap());
        assert!(store.fetch(&id, &root.join("dst")).await.unwrap());
        assert_eq!(fs::read(root.join("dst")).unwrap(), b"abc");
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

        let res = store.fetch(&MISSING, &root.join("dst")).await;
        assert!(matches!(res, Err(BlobError::Remote(_))));
        assert_eq!(file_names(&root), [] as [&str; 0]);
        let _ = fs::remove_dir_all(&root);
    }

    const MISSING: BlobId = BlobId {
        hash: [7; 32],
        size: 3,
    };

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
