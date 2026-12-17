//! Shared block-processing loop used by both `xdm` and `staking` processors.

use crate::error::Error;
use crate::storage::Db;
use futures_util::{StreamExt, TryStreamExt, stream};
use shared::subspace::{BlockNumber, BlocksStream, SubspaceBlockProvider};
use tokio::sync::broadcast::error::RecvError;
use tracing::info;

const CHECKPOINT_PROCESSED_BLOCK: u32 = 100;

/// Implemented by every block-level processor.
/// The outer stream loop is provided by [`run_processor`].
pub(crate) trait BlockProcessor {
    /// Called once per block; performs all DB writes for that block.
    async fn process_block(
        &self,
        block_number: BlockNumber,
        db: &Db,
        block_provider: &SubspaceBlockProvider,
    ) -> Result<(), Error>;

    /// The key used to checkpoint progress in `indexer.metadata`.
    fn checkpoint_key(&self) -> &str;

    /// Human-readable name for log messages.
    fn name(&self) -> &str;
}

/// Drives the stream loop for any [`BlockProcessor`] implementor.
pub(crate) async fn run_processor<P: BlockProcessor>(
    processor: P,
    mut stream: BlocksStream,
    block_provider: SubspaceBlockProvider,
    db: Db,
    process_blocks_in_parallel: u32,
) -> Result<(), Error> {
    let checkpoint_key = processor.checkpoint_key().to_string();
    let name = processor.name().to_string();
    loop {
        let blocks_ext = match stream.recv().await {
            Ok(block_ext) => block_ext,
            Err(RecvError::Lagged(_)) => continue,
            Err(err) => return Err(err.into()),
        };
        let last_processed_block_number = match db.get_last_processed_block(&checkpoint_key).await {
            Ok(block_number) => block_number,
            Err(Error::DB(sqlx::Error::RowNotFound)) => 0,
            Err(err) => return Err(err),
        };

        let (from, to) = if blocks_ext.blocks.len() == 1 {
            (
                last_processed_block_number + 1,
                blocks_ext
                    .blocks
                    .first()
                    .expect("must contain at least one block")
                    .number,
            )
        } else {
            let blocks = blocks_ext
                .blocks
                .iter()
                .map(|b| b.number)
                .collect::<Vec<_>>();
            let min = *blocks
                .iter()
                .min()
                .expect("should have more than one block");
            let max = *blocks
                .iter()
                .max()
                .expect("should have more than one block");
            (min.min(last_processed_block_number + 1), max)
        };

        if from > to {
            continue;
        }

        info!("{name}: indexing blocks from[{from}] to[{to}]...");
        let mut s = stream::iter((from..=to).map(|block| {
            let processor = &processor;
            let db = &db;
            let block_provider = &block_provider;
            async move {
                processor
                    .process_block(block, db, block_provider)
                    .await
                    .map(|_| block)
            }
        }))
        .buffered(process_blocks_in_parallel as usize);

        while let Some(block) = s.try_next().await? {
            if block.is_multiple_of(CHECKPOINT_PROCESSED_BLOCK) {
                info!("{name}: indexed block: {}", block);
                db.set_last_processed_block(&checkpoint_key, block).await?;
            }
        }

        info!("{name}: indexed block: {}", to);
        db.set_last_processed_block(&checkpoint_key, to).await?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::get_db;
    use shared::subspace::{BlocksExt, Subspace};
    use std::sync::Mutex;
    use tokio::sync::broadcast::channel;

    const RPC_URL: &str = "wss://rpc.mainnet.autonomys.xyz/ws";
    const CHECKPOINT_KEY: &str = "recording_processor";

    struct RecordingProcessor<'a> {
        indexed: &'a Mutex<Vec<BlockNumber>>,
    }

    impl BlockProcessor for RecordingProcessor<'_> {
        async fn process_block(
            &self,
            block_number: BlockNumber,
            _db: &Db,
            _block_provider: &SubspaceBlockProvider,
        ) -> Result<(), Error> {
            self.indexed.lock().unwrap().push(block_number);
            Ok(())
        }

        fn checkpoint_key(&self) -> &str {
            CHECKPOINT_KEY
        }

        fn name(&self) -> &str {
            "Recording"
        }
    }

    /// Runs the processor on a stream that closes after `best_block`. Returns the blocks it
    /// indexed and the error it stopped with.
    async fn run_to_best_block(db: &Db, best_block: BlockNumber) -> (Vec<BlockNumber>, Error) {
        let block_provider = Subspace::new_from_url(RPC_URL)
            .await
            .unwrap()
            .block_provider();
        let mut block = block_provider.block_ext_at_number(1).await.unwrap();
        block.number = best_block;

        let (sink, stream) = channel(1);
        sink.send(BlocksExt {
            blocks: vec![block],
            maybe_reorg_data: None,
        })
        .unwrap();
        drop(sink);

        let indexed = Mutex::default();
        let stopped = run_processor(
            RecordingProcessor { indexed: &indexed },
            stream,
            block_provider,
            db.clone(),
            1000,
        )
        .await
        .unwrap_err();
        (indexed.into_inner().unwrap(), stopped)
    }

    #[tokio::test]
    async fn test_missing_checkpoint_indexes_from_first_block() {
        let db = get_db().await;

        let (indexed, stopped) = run_to_best_block(&db.db, 3).await;

        assert_eq!(indexed, [1, 2, 3]);
        assert!(matches!(stopped, Error::BroadRecvErr(RecvError::Closed)));
    }

    #[tokio::test]
    async fn test_failed_checkpoint_read_stops_indexing() {
        let db = get_db().await;
        db.db
            .set_last_processed_block(CHECKPOINT_KEY, 1000)
            .await
            .unwrap();
        sqlx::query("ALTER TABLE indexer.metadata RENAME TO metadata_unavailable")
            .execute(&*db.db.pool)
            .await
            .unwrap();

        let (indexed, stopped) = run_to_best_block(&db.db, 1001).await;

        assert!(indexed.is_empty(), "indexed {} blocks", indexed.len());
        assert!(matches!(stopped, Error::DB(sqlx::Error::Database(_))));
    }
}
