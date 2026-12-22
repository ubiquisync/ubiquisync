use std::sync::Arc;

use thiserror::Error;

use crate::{
    codec::{WriteError, Writer},
    ids::PeerId,
    init::{InitDecodeError, InitEntry},
    pack::{
        BlobRemote, FileRemote, FileRemoteError, FileType, HEADER_EXT, PackData,
        PackFileDescriptor, PackFileId, PackHeaderDecodeError, SignedPackHeader, Topic,
    },
};

pub struct PackStore {
    self_id: PeerId,
    remote: Arc<dyn FileRemote>,
}

#[derive(Error, Debug)]
pub enum PackStoreError {
    #[error("remote error: {0}")]
    Remote(#[from] FileRemoteError),
    #[error("header decode error: {0}")]
    HeaderDecode(#[from] PackHeaderDecodeError),
    #[error("init decode error: {0}")]
    InitDecode(#[from] InitDecodeError),
    #[error("write error: {0}")]
    Write(#[from] WriteError),
    #[error("can't author packs for other peers")]
    InvalidAuthor,
}

// The top level of a remote holds `peers/`, the topic directories (which all start with
// `_`) and `blobs/`. Pack code only touches the first two.
const PEERS_DIR: &str = "peers";
/// Reserved for blobs (see [`BlobStore`](crate::blob::BlobStore)); packs never read or
/// write here.
pub const BLOBS_DIR: &str = "blobs";

impl PackStore {
    pub fn new(self_id: PeerId, remote: Box<dyn FileRemote>) -> Self {
        Self {
            self_id,
            remote: remote.into(),
        }
    }

    /// The blob side of the remote this store reads and writes.
    pub fn blob_remote(&self) -> Arc<dyn BlobRemote> {
        self.remote.clone()
    }

    pub async fn list_peer_inits(&self) -> Result<Vec<PeerId>, PackStoreError> {
        Ok(self
            .remote
            .list(PEERS_DIR)
            .await?
            .into_iter()
            .filter(|f| f.file_type == FileType::File)
            .filter_map(|f| f.file_name.parse().ok())
            .collect())
    }

    pub async fn list_sub_topics(&self, topic: &Topic) -> Result<Vec<Topic>, PackStoreError> {
        let dir = if topic.is_default() {
            "".into()
        } else {
            topic.dir()
        };
        Ok(self
            .remote
            .list(&dir)
            .await?
            .into_iter()
            .filter(|f| f.file_type == FileType::Dir)
            .filter_map(|f| {
                f.file_name
                    .strip_prefix("_")
                    .and_then(|n| topic.sub_topic(n).ok())
            })
            .collect())
    }

    pub async fn list_topic_peers(&self, topic: &Topic) -> Result<Vec<PeerId>, PackStoreError> {
        Ok(self
            .remote
            .list(&topic.dir())
            .await?
            .into_iter()
            .filter(|f| f.file_type == FileType::Dir)
            .filter_map(|f| f.file_name.parse().ok())
            .collect())
    }

    pub async fn list_packs(
        &self,
        topic: &Topic,
        peer: &PeerId,
    ) -> Result<Vec<PackFileId>, PackStoreError> {
        Ok(self
            .remote
            .list(&topic.peer_dir(peer))
            .await?
            .into_iter()
            .filter(|f| f.file_type == FileType::File)
            .filter_map(|f| f.file_name.strip_suffix(HEADER_EXT)?.parse().ok())
            .collect())
    }

    pub async fn read_header(
        &self,
        file: &PackFileDescriptor,
    ) -> Result<Option<SignedPackHeader>, PackStoreError> {
        Ok(
            if let Some(buf) = self.remote.read(&file.header_path()).await? {
                Some(SignedPackHeader::decode(&buf)?)
            } else {
                None
            },
        )
    }

    pub async fn read_body(
        &self,
        file: &PackFileDescriptor,
    ) -> Result<Option<Vec<u8>>, PackStoreError> {
        let buf = self.remote.read(&file.body_path()).await?;
        Ok(buf)
    }

    pub async fn write_pack(&self, data: &PackData) -> Result<(), PackStoreError> {
        if data.descriptor.peer_id != self.self_id {
            return Err(PackStoreError::InvalidAuthor);
        }

        let mut w = Writer::new();
        data.header.encode(&mut w)?;
        let header = w.finalize();
        // body first, header second
        self.remote
            .write(&data.descriptor.body_path(), &data.body)
            .await?;
        self.remote
            .write(&data.descriptor.header_path(), &header)
            .await?;
        Ok(())
    }

    pub async fn delete_pack(&self, file: &PackFileDescriptor) -> Result<(), PackStoreError> {
        // header first, body second
        self.remote.delete(&file.header_path()).await?;
        self.remote.delete(&file.body_path()).await?;
        Ok(())
    }

    pub async fn read_peer_init(&self, peer: &PeerId) -> Result<Option<InitEntry>, PackStoreError> {
        let Some(bz) = self.remote.read(&format!("{PEERS_DIR}/{peer}")).await? else {
            return Ok(None);
        };
        Ok(Some(InitEntry::decode(*peer, &bz)?))
    }

    pub async fn write_peer_init(&self, init_entry: &InitEntry) -> Result<(), PackStoreError> {
        let peer = init_entry.peer_id;
        let bz = init_entry.encode()?;
        self.remote
            .write(&format!("{PEERS_DIR}/{peer}"), &bz)
            .await?;
        Ok(())
    }
}
