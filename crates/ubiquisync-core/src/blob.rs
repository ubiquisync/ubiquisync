//! Immutable files (attachments, documents) stored in a blob remote and fetched only on
//! request.

use std::{
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::Arc,
    thread,
};

use futures_channel::oneshot;
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::{
    crypto::Hash256,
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

    /// The id of the file at `path`, without touching any remote. An app can record this
    /// while offline and [`put`](BlobStore::put) the file later; `put` returns the same id.
    pub async fn of_file(path: &Path) -> io::Result<Self> {
        let path = path.to_path_buf();
        run_blocking(move || hash_file(&path)).await
    }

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
    /// The remote may now hold other contents under this id; see [`BlobStore::put`].
    #[error("the source file changed while it was being uploaded")]
    SourceChanged(BlobId),
    #[error("io error: {0}")]
    Io(#[from] io::Error),
}

impl BlobStore {
    pub fn new(remote: Arc<dyn BlobRemote>) -> Self {
        Self { remote }
    }

    /// Upload the file at `src`. A no-op if the remote already has a file of this id's name
    /// and size; its contents are not checked, so to replace a blob that
    /// [`fetch`](Self::fetch) rejected with [`BlobError::HashMismatch`],
    /// [`delete`](Self::delete) it first.
    ///
    /// `src` must not change during the call. A change in its size or modified time is
    /// caught and fails the call with [`BlobError::SourceChanged`], carrying the id that
    /// was hashed. What was uploaded under that id may then be wrong. It is left in place,
    /// because another device may have uploaded the right contents under the same id in
    /// the meantime; a wrong upload can never pass [`fetch`](Self::fetch).
    ///
    /// Dropping the returned future does not stop an upload that has started: a remote may
    /// finish it in the background, and the check above is then skipped.
    pub async fn put(&self, src: &Path) -> Result<BlobId, BlobError> {
        let before = file_stamp(src)?;
        let id = BlobId::of_file(src).await?;
        let name = blob_name(&id);
        match self.remote.stat_blob(&name).await? {
            Some(size) if size == id.size => return Ok(id),
            // a file of the wrong size under this name is not this blob
            Some(_) => self.remote.delete_blob(&name).await?,
            None => {}
        }
        self.remote.put_blob(&name, src).await?;
        if file_stamp(src)? != before {
            // what was uploaded may not be what was hashed
            return Err(BlobError::SourceChanged(id));
        }
        Ok(id)
    }

    /// Download to `dst`, verifying the contents match `id`. `Ok(false)` if the remote
    /// does not have it. `dst` appears complete and verified or not at all. Missing parent
    /// directories of `dst` are created.
    ///
    /// While it runs, the download sits beside `dst` under `dst`'s name with `.temp-…`
    /// added. Dropping the returned future can leave such a file behind, so anything that
    /// walks the folder (a cache evictor) should expect and may delete them.
    pub async fn fetch(&self, id: &BlobId, dst: &Path) -> Result<bool, BlobError> {
        if let Some(dir) = dst.parent() {
            fs::create_dir_all(dir)?;
        }
        // the download lands beside `dst` and only moves there once it has been checked
        let temp = temp_path(dst);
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
        if BlobId::of_file(temp).await? != *id {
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
    ///
    /// An id names contents, not an upload: the same file put twice, here or on another
    /// device, is one blob. Only delete once nothing refers to the id any more; counting
    /// references is the caller's job.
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
/// [`BlobRemote`] tells implementers what names to expect; keep the two in step.
fn blob_name(id: &BlobId) -> String {
    format!("{}-{}", hex::encode(id.hash), id.size)
}

/// What [`BlobStore::put`] compares to tell whether its source file changed under it.
fn file_stamp(path: &Path) -> io::Result<(u64, Option<std::time::SystemTime>)> {
    let meta = fs::metadata(path)?;
    Ok((meta.len(), meta.modified().ok()))
}

/// A name beside `dst` for a file on its way to becoming `dst`. Random, so two transfers
/// to the same `dst` never share one. Longer than `dst`, so a lookup of `dst` by name
/// never finds it.
pub(crate) fn temp_path(dst: &Path) -> PathBuf {
    let mut rand = [0; 8];
    getrandom::fill(&mut rand).expect("random number");
    dst.with_added_extension(format!("temp-{}", hex::encode(rand)))
}

/// Runs file work that can take long (hashing or copying a large file) off the async
/// runtime's own threads, so it does not hold the runtime up.
///
/// With the `tokio` feature, and when called inside a tokio runtime, the work goes to
/// tokio's blocking pool. Otherwise it gets a thread of its own, which works under any
/// runtime.
pub(crate) async fn run_blocking<T: Send + 'static>(
    f: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    #[cfg(feature = "tokio")]
    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
        return match runtime.spawn_blocking(f).await {
            Ok(res) => res,
            Err(e) => Err(io::Error::other(e)),
        };
    }
    let (tx, rx) = oneshot::channel();
    thread::Builder::new()
        .name("ubiquisync-blob".into())
        .spawn(move || {
            let _ = tx.send(f());
        })?;
    // the sender is only dropped unsent if `f` panicked
    rx.await
        .unwrap_or_else(|_| Err(io::Error::other("blob file task panicked")))
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use async_trait::async_trait;
    use futures::future::join_all;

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

    #[tokio::test]
    async fn id_of_file_needs_no_remote() {
        let root = temp_root("of-file");
        let src = root.join("src");
        fs::write(&src, b"abc").unwrap();

        let id = BlobId::of_file(&src).await.unwrap();
        assert_eq!(
            blob_name(&id),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad-3"
        );
        assert!(BlobId::of_file(&root.join("missing")).await.is_err());
        let _ = fs::remove_dir_all(&root);
    }

    /// Outside a tokio runtime the file work still runs, on a thread of its own.
    #[test]
    fn works_without_a_tokio_runtime() {
        let root = temp_root("no-runtime");
        let src = root.join("src");
        fs::write(&src, b"abc").unwrap();
        let remote: Arc<dyn FileRemote> = futures::executor::block_on(
            StdFsRemoteProvider.init(root.join("remote").to_str().unwrap()),
        )
        .unwrap()
        .into();
        let store = BlobStore::new(remote);

        let id = futures::executor::block_on(store.put(&src)).unwrap();
        let dst = root.join("dst");
        assert!(futures::executor::block_on(store.fetch(&id, &dst)).unwrap());
        assert_eq!(fs::read(&dst).unwrap(), b"abc");
        let _ = fs::remove_dir_all(&root);
    }

    /// Transfers of the same blob at the same moment don't trip over each other's temp
    /// files.
    #[tokio::test]
    async fn concurrent_puts_and_fetches_all_succeed() {
        let (root, store) = setup("concurrent").await;
        let data: Vec<u8> = (0..1u32 << 20).map(|i| (i % 251) as u8).collect();
        let src = root.join("src");
        fs::write(&src, &data).unwrap();

        let ids = join_all((0..8).map(|_| store.put(&src))).await;
        let id = BlobId::of_file(&src).await.unwrap();
        for res in ids {
            assert_eq!(res.unwrap(), id);
        }
        assert_eq!(file_names(&root.join("remote/blobs")), [blob_name(&id)]);

        let dst = root.join("out/dst");
        for res in join_all((0..8).map(|_| store.fetch(&id, &dst))).await {
            assert!(res.unwrap());
        }
        assert!(fs::read(&dst).unwrap() == data);
        assert_eq!(file_names(&root.join("out")), ["dst"]);
        let _ = fs::remove_dir_all(&root);
    }

    /// A source file that changes during the upload fails the put. The upload is left
    /// alone: the name may by now hold another device's good copy.
    #[tokio::test]
    async fn source_changed_during_put_fails() {
        let root = temp_root("source-changed");
        let src = root.join("src");
        fs::write(&src, b"abc").unwrap();
        let remote = Arc::new(ChangingSrcRemote::default());
        let store = BlobStore::new(remote.clone());

        let Err(BlobError::SourceChanged(id)) = store.put(&src).await else {
            panic!("expected SourceChanged");
        };
        let name = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad-3";
        assert_eq!(blob_name(&id), name);
        assert_eq!(*remote.calls.lock().unwrap(), [format!("put {name}")]);
        let _ = fs::remove_dir_all(&root);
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

    /// A remote that has nothing, and whose uploads find the source file growing.
    #[derive(Default)]
    struct ChangingSrcRemote {
        calls: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl BlobRemote for ChangingSrcRemote {
        async fn put_blob(&self, name: &str, src: &Path) -> Result<(), FileRemoteError> {
            fs::write(src, b"abcd")?;
            self.calls.lock().unwrap().push(format!("put {name}"));
            Ok(())
        }

        async fn get_blob(&self, _name: &str, _dst: &Path) -> Result<bool, FileRemoteError> {
            unimplemented!()
        }

        async fn stat_blob(&self, _name: &str) -> Result<Option<u64>, FileRemoteError> {
            Ok(None)
        }

        async fn delete_blob(&self, name: &str) -> Result<(), FileRemoteError> {
            self.calls.lock().unwrap().push(format!("delete {name}"));
            Ok(())
        }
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
