use std::sync::Arc;

use blokli_db_entity::errors::DbEntityError;
use hopr_types::{crypto::types::Hash, primitive::prelude::Address};
use sea_orm::TransactionError;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum DbSqlError {
    #[error("entity not found: {0}")]
    EntityNotFound(String),

    #[error("failed to construct the database: {0}")]
    Construction(String),

    #[error("log status not found")]
    MissingLogStatus,

    #[error("log not found")]
    MissingLog,

    #[error("list of logs is empty")]
    EmptyLogsList,

    #[error("log status could not be updated")]
    UpdateLogStatusError,

    #[error("account entry for announcement not found")]
    MissingAccount,

    #[error("account {0} is already bound to a different packet key")]
    KeyRebinding(Address),

    #[error("channel not found: {0}")]
    ChannelNotFound(Hash),

    #[error("can't edit a corrupted channel: {0}")]
    CorruptedChannelEntry(Hash),

    #[error("missing fixed entry in table {0}")]
    MissingFixedTableEntry(String),

    #[error("transaction error: {0}")]
    TransactionError(Box<dyn std::error::Error + Send + Sync>),

    #[error("error while decoding db entity")]
    DecodingError,

    #[error("logical error: {0}")]
    LogicalError(String),

    #[error("channel party not found: {0}")]
    MissingChannelAccount(Address),

    #[error("ack validation error: {0}")]
    AcknowledgementValidationError(String),

    #[error("database is locked by another process: {0}")]
    DatabaseLocked(String),

    #[error("invalid data: {0}")]
    InvalidData(String),

    #[error(transparent)]
    BackendError(#[from] sea_orm::DbErr),

    #[error(transparent)]
    CoreTypesError(#[from] hopr_types::internal::errors::CoreTypesError),

    #[error(transparent)]
    CryptoError(#[from] hopr_types::crypto::errors::CryptoError),

    #[error(transparent)]
    EntityError(#[from] DbEntityError),

    #[error("error while inserting into cache: {0}")]
    CacheError(#[from] Arc<Self>),

    #[error(transparent)]
    NonSpecificError(#[from] hopr_types::primitive::errors::GeneralError),

    #[error(transparent)]
    ApiError(#[from] crate::api::errors::DbError),
}

impl From<DbSqlError> for crate::api::errors::DbError {
    fn from(value: DbSqlError) -> Self {
        crate::api::errors::DbError::General(value.to_string())
    }
}

impl<E: std::error::Error + Send + Sync + 'static> From<TransactionError<E>> for DbSqlError {
    fn from(value: TransactionError<E>) -> Self {
        match value {
            TransactionError::Connection(e) => Self::BackendError(e),
            TransactionError::Transaction(e) => Self::TransactionError(e.into()),
        }
    }
}

pub type Result<T> = std::result::Result<T, DbSqlError>;
