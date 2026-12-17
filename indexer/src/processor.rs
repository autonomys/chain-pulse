//! Shared block-processing loop used by both `xdm` and `staking` processors.

use crate::error::Error;
use crate::storage::Db;
use futures_util::{StreamExt, TryStreamExt, stream};
use shared::subspace::{BlockHash, BlockNumber, BlocksExt, BlocksStream, SubspaceBlockProvider};
use tokio::sync::broadcast::error::RecvError;
use tracing::info;

const CHECKPOINT_PROCESSED_BLOCK: u32 = 100;

/// Consensus nodes refuse to switch to a fork deeper than the confirmation depth, which is 100
/// on mainnet and Chronos. A consensus block derives at most one block per domain, so the same
/// limit holds for Auto EVM.
const MAX_REORG_DEPTH: BlockNumber = 100;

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

/// Whether `update` extends or retracts `tip`, so that it covers every change since `tip`.
/// It does not after a restart, an RPC reconnect or a lagged stream.
fn follows(update: &BlocksExt, tip: BlockHash) -> bool {
    update.blocks.first().is_some_and(|b| b.parent_hash == tip)
        || update
            .maybe_reorg_data
            .iter()
            .flat_map(|reorg| &reorg.retracted)
            .any(|b| b.hash == tip)
}

fn first_block_to_index(
    first_enacted: BlockNumber,
    last_processed: BlockNumber,
    follows_indexed_tip: bool,
) -> BlockNumber {
    let next = last_processed + 1;
    if follows_indexed_tip {
        next.min(first_enacted)
    } else {
        next.saturating_sub(MAX_REORG_DEPTH).max(1)
    }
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
    let mut indexed_tip: Option<BlockHash> = None;
    loop {
        let blocks_ext = match stream.recv().await {
            Ok(block_ext) => block_ext,
            Err(RecvError::Lagged(_)) => continue,
            Err(err) => return Err(err.into()),
        };
        let last_processed_block_number = db
            .get_last_processed_block(&checkpoint_key)
            .await
            .unwrap_or(0);

        let first_enacted = blocks_ext
            .blocks
            .first()
            .expect("must contain at least one block");
        let best_block = blocks_ext
            .blocks
            .last()
            .expect("must contain at least one block");
        let from = first_block_to_index(
            first_enacted.number,
            last_processed_block_number,
            indexed_tip.is_some_and(|tip| follows(&blocks_ext, tip)),
        );
        let to = best_block.number;

        if from > to {
            continue;
        }

        info!("{name}: indexing blocks from[{from}] to[{to}]...");
        // Operator rows keep whichever write lands last, so blocks that were indexed before are
        // replayed in order: in parallel, an older block could overwrite a newer one.
        for block in from..=to.min(last_processed_block_number) {
            processor.process_block(block, &db, &block_provider).await?;
        }

        let mut s = stream::iter((last_processed_block_number + 1..=to).map(|block| {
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
        indexed_tip = Some(best_block.hash);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::{TestDb, get_db};
    use shared::subspace::{BlockExt, HashAndNumber, ReorgData, Subspace};
    use std::ops::RangeInclusive;
    use std::sync::Mutex;
    use tokio::sync::broadcast::channel;

    const RPC_URL: &str = "wss://auto-evm.mainnet.autonomys.xyz/ws";
    const CHECKPOINT_KEY: &str = "recording_processor";

    /// Records blocks as they finish. Higher blocks finish sooner, so blocks indexed in
    /// parallel are recorded in reverse.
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
            for _ in block_number % 100..100 {
                tokio::task::yield_now().await;
            }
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

    #[derive(Clone, Copy)]
    enum Fork {
        A,
        B,
    }

    fn fork_block(number: BlockNumber, fork: Fork) -> HashAndNumber {
        HashAndNumber {
            number,
            hash: BlockHash::from_low_u64_be(u64::from(number) * 2 + fork as u64),
        }
    }

    struct TestChain {
        db: TestDb,
        block_provider: SubspaceBlockProvider,
        any_block: BlockExt,
    }

    impl TestChain {
        async fn new(last_processed: BlockNumber) -> Self {
            let db = get_db().await;
            db.db
                .set_last_processed_block(CHECKPOINT_KEY, last_processed)
                .await
                .unwrap();
            let block_provider = Subspace::new_from_url(RPC_URL)
                .await
                .unwrap()
                .block_provider();
            let any_block = block_provider.block_ext_at_number(1).await.unwrap();
            Self {
                db,
                block_provider,
                any_block,
            }
        }

        /// Best chain moves to `enacted`, whose parent is on `parent_fork`.
        fn update(
            &self,
            parent_fork: Fork,
            enacted: &[(BlockNumber, Fork)],
            retracted: &[(BlockNumber, Fork)],
        ) -> BlocksExt {
            let common_block = fork_block(enacted[0].0 - 1, parent_fork);
            let mut parent_hash = common_block.hash;
            let blocks = enacted
                .iter()
                .map(|&(number, fork)| {
                    let mut block = self.any_block.clone();
                    block.number = number;
                    block.hash = fork_block(number, fork).hash;
                    block.parent_hash = std::mem::replace(&mut parent_hash, block.hash);
                    block
                })
                .collect();
            let hashes = |blocks: &[(BlockNumber, Fork)]| {
                blocks
                    .iter()
                    .map(|&(number, fork)| fork_block(number, fork))
                    .collect::<Vec<_>>()
            };
            BlocksExt {
                blocks,
                maybe_reorg_data: (!retracted.is_empty()).then(|| ReorgData {
                    enacted: hashes(enacted),
                    retracted: hashes(retracted),
                    common_block,
                }),
            }
        }

        /// Runs the processor from startup until `updates` are handled, and returns the
        /// blocks it indexed in the order they finished.
        async fn run(&self, updates: Vec<BlocksExt>) -> Vec<BlockNumber> {
            let indexed = Mutex::default();
            let (sink, stream) = channel(updates.len());
            for update in updates {
                sink.send(update).unwrap();
            }
            drop(sink);

            let stopped = run_processor(
                RecordingProcessor { indexed: &indexed },
                stream,
                self.block_provider.clone(),
                self.db.db.clone(),
                1000,
            )
            .await;
            assert!(matches!(
                stopped,
                Err(Error::BroadRecvErr(RecvError::Closed))
            ));
            indexed.into_inner().unwrap()
        }

        async fn last_processed(&self) -> BlockNumber {
            self.db
                .db
                .get_last_processed_block(CHECKPOINT_KEY)
                .await
                .unwrap()
        }
    }

    fn blocks<const N: usize>(ranges: [RangeInclusive<BlockNumber>; N]) -> Vec<BlockNumber> {
        ranges.into_iter().flatten().collect()
    }

    #[tokio::test]
    async fn test_reorg_at_same_height_is_reindexed() {
        let chain = TestChain::new(1000).await;
        let indexed = chain
            .run(vec![
                chain.update(Fork::A, &[(1001, Fork::A)], &[]),
                chain.update(Fork::A, &[(1001, Fork::B)], &[(1001, Fork::A)]),
                chain.update(Fork::B, &[(1002, Fork::B)], &[]),
            ])
            .await;
        assert_eq!(
            indexed,
            blocks([901..=1000, 1001..=1001, 1001..=1001, 1002..=1002])
        );
    }

    #[tokio::test]
    async fn test_reorg_to_shorter_chain_is_reindexed() {
        let chain = TestChain::new(1000).await;
        let indexed = chain
            .run(vec![
                chain.update(Fork::A, &[(1001, Fork::A)], &[]),
                chain.update(Fork::A, &[(1002, Fork::A)], &[]),
                chain.update(
                    Fork::A,
                    &[(1001, Fork::B)],
                    &[(1001, Fork::A), (1002, Fork::A)],
                ),
                chain.update(Fork::B, &[(1002, Fork::B)], &[]),
            ])
            .await;
        assert_eq!(
            indexed,
            blocks([901..=1000, 1001..=1002, 1001..=1001, 1002..=1002])
        );
    }

    /// Mainnet Auto EVM, 2026-12-16: fork block 5860260 was indexed, then replaced while the
    /// indexer was restarting.
    #[tokio::test]
    async fn test_reorg_during_restart_is_reindexed() {
        let chain = TestChain::new(5_860_260).await;
        let indexed = chain
            .run(vec![chain.update(Fork::B, &[(5_860_261, Fork::B)], &[])])
            .await;
        assert_eq!(indexed, blocks([5_860_161..=5_860_261]));
        assert_eq!(chain.last_processed().await, 5_860_261);
    }

    /// An RPC reconnect or a lagged stream drops updates, including any reorg they reported.
    #[tokio::test]
    async fn test_reorg_during_missed_updates_is_reindexed() {
        let chain = TestChain::new(1000).await;
        let indexed = chain
            .run(vec![
                chain.update(Fork::A, &[(1001, Fork::A)], &[]),
                chain.update(Fork::B, &[(1004, Fork::B)], &[]),
            ])
            .await;
        let new_in_parallel = [1004, 1003, 1002];
        assert_eq!(
            indexed,
            [
                blocks([901..=1000, 1001..=1001, 902..=1001]),
                new_in_parallel.to_vec()
            ]
            .concat()
        );
    }

    #[tokio::test]
    async fn test_node_behind_checkpoint_does_not_rewind_it() {
        let chain = TestChain::new(1000).await;
        let indexed = chain
            .run(vec![
                chain.update(Fork::A, &[(800, Fork::A)], &[]),
                chain.update(Fork::A, &[(801, Fork::A)], &[]),
            ])
            .await;
        assert_eq!(indexed, blocks([]));
        assert_eq!(chain.last_processed().await, 1000);
    }

    #[test]
    fn test_first_block_to_index_never_reaches_genesis() {
        assert_eq!(first_block_to_index(3, 0, false), 1);
        assert_eq!(first_block_to_index(51, 50, false), 1);
    }
}
