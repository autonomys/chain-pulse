use crate::rpc_retry::RetryLimitReached;
use crate::subspace::BlockNumber;
use subxt::error::RpcError;
use subxt::utils::H256;

/// Overarching Error type for Alerter.
#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("Subxt error: {0}")]
    Subxt(Box<subxt::Error>),
    #[error("Block subscription closed")]
    SubscriptionClosed,
    #[error("RPC error: {0}")]
    Rpc(#[from] subxt_rpcs::Error),
    #[error("Timed out establishing initial RPC connection")]
    ConnectTimeout,
    #[error("Block Hash missing from Cache")]
    MissingBlockHashFromCache(H256),
    #[error("Block body missing: {0}")]
    MissingBlockBody(H256),
    #[error("Block header missing for number: {0}")]
    MissingBlockHeaderForNumber(BlockNumber),
    #[error("Block header missing for hash: {0}")]
    MissingBlockHeaderForHash(H256),
    #[error("Storage error: {0}")]
    Storage(String),
    #[error("Scale error: {0}")]
    Scale(#[from] sp_runtime::codec::Error),
    #[error("Config error: {0}")]
    Config(String),
}

impl Error {
    /// Whether an RPC call was retried until its limit, so the RPC should be considered down.
    pub fn is_rpc_retry_limit_reached(&self) -> bool {
        let rpc_error = match self {
            Self::Rpc(err) => err,
            Self::Subxt(err) => match err.as_ref() {
                subxt::Error::Rpc(RpcError::ClientError(err)) => err,
                _ => return false,
            },
            _ => return false,
        };
        matches!(rpc_error, subxt_rpcs::Error::Client(err) if err.is::<RetryLimitReached>())
    }
}

impl From<subxt::Error> for Error {
    fn from(e: subxt::Error) -> Self {
        Self::Subxt(Box::new(e))
    }
}
