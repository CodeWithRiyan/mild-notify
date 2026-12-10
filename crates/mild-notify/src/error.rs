use sea_orm::DbErr;

/// Why [`send()`](crate::send()) did not store a notification.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The notification can never be sent: unknown type, unsupported channel, wrong variables, bad recipient or key. Nothing was written.
    #[error("invalid notification: {0}")]
    Invalid(String),
    /// The database failed.
    #[error(transparent)]
    Db(#[from] DbErr),
}
