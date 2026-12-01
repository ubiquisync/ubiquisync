use thiserror::Error;
use ubiquisync_core::{
    crypto::SigningError,
    log::{EntryId, SegmentCipherError, segment::SegmentEncodeError},
    uuid::Uuid,
};

use crate::{
    db::{DbError, DbRow, DbValue},
    op::OpEncodeError,
    replica::HlcError,
};

#[async_trait::async_trait]
pub trait SqlQueryStore: Sync + Send {
    async fn query(&self, sql: &str, params: &[DbValue]) -> Result<Vec<DbRow>, DbError>;
    fn dialect(&self) -> crate::dialect::SqlDialect;
}

#[async_trait::async_trait]
pub trait Exec<Op>: Sync + Send {
    /// Apply a local write, returning the id of the log entry minted for it.
    ///
    /// `Ok` means the entry was appended to the log, not that the reducer has
    /// applied it: when the log's commit is stalled, the entry is stored and
    /// only applied once the stall clears.
    async fn exec(&self, server_user_id: Option<Uuid>, op: Op) -> Result<EntryId, ExecError>;
}

pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

#[derive(Error, Debug)]
pub enum ExecError {
    #[error("reducer error: {0}")]
    Reducer(BoxError),
    #[error("unexpected error: {0}")]
    Internal(String),
    #[error("db error: {0}")]
    Db(#[from] DbError),
    #[error("segment cipher error: {0}")]
    SegmentCipher(#[from] SegmentCipherError),
    #[error("signing error: {0}")]
    SigningError(#[from] SigningError),
    #[error("segment encode error: {0}")]
    SegmentEncode(#[from] SegmentEncodeError),
    #[error("op encode error: {0}")]
    OpEncode(#[from] OpEncodeError),
    #[error("timestamp error")]
    Hlc(#[from] HlcError),
}
