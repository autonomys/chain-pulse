//! Module that follows the chain and broadcast blocks data.
use crate::error::Error;
use crate::types::{EventSegmentSize, system_event_segment_key, system_events_key};
use futures_util::stream::Fuse;
use futures_util::{StreamExt, TryStreamExt, stream};
use log::{debug, error, info, warn};
use sp_blockchain::{CachedHeaderMetadata, TreeRoute};
use sp_runtime::app_crypto::sp_core::crypto::Ss58AddressFormat;
use sp_runtime::codec::{Decode, Encode, Input};
use sp_runtime::traits::{BlakeTwo256, Block as BlockT, Header as HeaderT};
use sp_runtime::{OpaqueExtrinsic, generic};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;
use subxt::backend::BackendExt;
use subxt::config::substrate::SubstrateHeader;
use subxt::events::{EventDetails, Events};
use subxt::storage::StaticStorageKey;
use subxt::{OnlineClient, SubstrateConfig};
use subxt_core::Config;
use subxt_core::storage::address::StorageKey;
use subxt_rpcs::{LegacyRpcMethods, RpcClient};
use tokio::sync::RwLock;
use tokio::sync::broadcast::{Receiver, Sender, channel};

/// Opaque block header type.
type Header = generic::Header<u32, BlakeTwo256>;
/// Opaque block type.
pub type Block = generic::Block<Header, OpaqueExtrinsic>;
pub type BlockHash = <Block as BlockT>::Hash;
pub type BlockNumber = <<Block as BlockT>::Header as HeaderT>::Number;
pub type AccountId = <SubstrateConfig as Config>::AccountId;
pub type Balance = u128;
pub type HashAndNumber = sp_blockchain::HashAndNumber<Block>;
type SubspaceClient = OnlineClient<SubstrateConfig>;
type SubspaceRpcClient = LegacyRpcMethods<SubstrateConfig>;
type BlocksSink = Sender<BlocksExt>;
pub type BlocksStream = Receiver<BlocksExt>;
type SubxtBlockStream =
    Fuse<subxt::backend::StreamOfResults<subxt::blocks::Block<SubstrateConfig, SubspaceClient>>>;

/// Subspace slot type.
pub type Slot = u64;
/// Subspace timestamp type.
pub type Timestamp = u64;
/// Account nonce type.
pub type Nonce = u32;

/// Block provider for subspace
#[derive(Clone)]
pub struct SubspaceBlockProvider {
    rpc: Arc<SubspaceRpcClient>,
    client: Arc<SubspaceClient>,
    metadata: MetadataCache,
}

impl SubspaceBlockProvider {
    pub async fn block_ext_at_number(&self, block_number: BlockNumber) -> Result<BlockExt, Error> {
        let block_hash = self
            .rpc
            .chain_get_block_hash(Some(block_number.into()))
            .await?
            .ok_or(Error::MissingBlockHeaderForNumber(block_number))?;
        self.block_ext_at_hash(block_hash).await
    }

    pub async fn block_ext_latest(&self) -> Result<BlockExt, Error> {
        let hash = self
            .rpc
            .chain_get_block_hash(None)
            .await?
            .ok_or(Error::MissingBlockHeaderForNumber(0))?;
        self.block_ext_at_hash(hash).await
    }

    pub async fn block_ext_at_hash(&self, block_hash: BlockHash) -> Result<BlockExt, Error> {
        let header = self
            .rpc
            .chain_get_header(Some(block_hash))
            .await?
            .ok_or(Error::MissingBlockHeaderForHash(block_hash))?;
        let SubstrateHeader {
            parent_hash,
            number,
            state_root,
            extrinsics_root,
            ..
        } = header;

        Ok(BlockExt {
            number,
            hash: block_hash,
            parent_hash,
            state_root,
            extrinsics_root,
            client: self.client.clone(),
            metadata: self.metadata.clone(),
        })
    }
}

/// Layout of `pallet_balances::AccountData<u128>` within `System.Account`.
struct StorageAccountData {
    free: Balance,
}

impl Decode for StorageAccountData {
    fn decode<I: Input>(input: &mut I) -> Result<Self, sp_runtime::codec::Error> {
        let free = Balance::decode(input)?;
        let _reserved = Balance::decode(input)?;
        let _frozen = Balance::decode(input)?;
        let _flags = u128::decode(input)?;
        Ok(Self { free })
    }
}

/// Layout of `frame_system::AccountInfo<u32, pallet_balances::AccountData<u128>>`.
struct StorageAccountInfo {
    data: StorageAccountData,
}

impl Decode for StorageAccountInfo {
    fn decode<I: Input>(input: &mut I) -> Result<Self, sp_runtime::codec::Error> {
        let _nonce = Nonce::decode(input)?;
        let _consumers = u32::decode(input)?;
        let _providers = u32::decode(input)?;
        let _sufficients = u32::decode(input)?;
        let data = StorageAccountData::decode(input)?;
        Ok(Self { data })
    }
}

/// Block with extracted details.
#[derive(Debug, Clone)]
pub struct BlockExt {
    pub number: BlockNumber,
    pub hash: BlockHash,
    pub parent_hash: BlockHash,
    pub state_root: BlockHash,
    pub extrinsics_root: BlockHash,
    client: Arc<SubspaceClient>,
    metadata: MetadataCache,
}

impl BlockExt {
    pub async fn read_storage<Args: StorageKey, T: Decode>(
        &self,
        pallet: &str,
        storage: &str,
        arg_data: Args,
    ) -> Result<T, Error> {
        self.try_read_storage(pallet, storage, arg_data)
            .await?
            .ok_or(Error::Storage(format!("{pallet}.{storage}")))
    }

    /// Like `read_storage` but returns `None` for absent OptionQuery entries
    /// instead of converting to an error.
    pub async fn try_read_storage<Args: StorageKey, T: Decode>(
        &self,
        pallet: &str,
        storage: &str,
        arg_data: Args,
    ) -> Result<Option<T>, Error> {
        let query = subxt::dynamic::storage(pallet, storage, arg_data);
        self.client
            .storage()
            .at(self.hash)
            .fetch(&query)
            .await?
            .map(|encoded| T::decode(&mut encoded.encoded()).map_err(Error::Scale))
            .transpose()
    }

    /// Returns `true` if the storage entry exists (without decoding the value).
    pub async fn has_storage<Args: StorageKey>(
        &self,
        pallet: &str,
        storage: &str,
        arg_data: Args,
    ) -> Result<bool, Error> {
        let query = subxt::dynamic::storage(pallet, storage, arg_data);
        Ok(self
            .client
            .storage()
            .at(self.hash)
            .fetch(&query)
            .await?
            .is_some())
    }

    /// Iterates all entries in a storage map, returning `(raw_key_bytes, decoded_value)` pairs.
    ///
    /// For a map with `Identity` hasher the operator ID is the last 8 bytes of the key.
    pub async fn iter_storage<T: Decode>(
        &self,
        pallet: &str,
        storage: &str,
    ) -> Result<Vec<(Vec<u8>, T)>, Error> {
        use subxt::dynamic::Value;
        let query = subxt::dynamic::storage(pallet, storage, Vec::<Value>::new());
        let mut stream = self.client.storage().at(self.hash).iter(query).await?;
        let mut items = Vec::new();
        while let Some(kv) = stream.next().await {
            let kv = kv?;
            let encoded = kv.value.encoded();
            let value = T::decode(&mut &encoded[..]).map_err(Error::Scale)?;
            items.push((kv.key_bytes, value));
        }
        Ok(items)
    }

    /// Returns block timestamp.
    pub async fn timestamp(&self) -> Result<Timestamp, Error> {
        self.read_storage("Timestamp", "Now", ()).await
    }

    /// Returns block slot.
    #[expect(dead_code, reason = "included for later use")]
    pub(crate) async fn slot(&self) -> Result<Slot, Error> {
        let slots = self
            .read_storage::<_, BTreeMap<BlockNumber, Slot>>("Subspace", "BlockSlots", ())
            .await?;
        slots
            .get(&self.number)
            .cloned()
            .ok_or(Error::Storage(format!(
                "Missing slot for block: {}",
                self.number
            )))
    }

    /// Returns block extrinsics.
    #[expect(dead_code, reason = "included for later use")]
    pub(crate) async fn extrinsics<Ext: Decode>(&self) -> Result<Vec<Ext>, Error> {
        let exts = self
            .client
            .backend()
            .block_body(self.hash)
            .await?
            .ok_or(Error::MissingBlockBody(self.hash))?
            .into_iter()
            .map(|ext| Ext::decode(&mut &ext[..]))
            .try_collect::<Vec<_>>()?;
        Ok(exts)
    }

    /// Returns the free balance of an account at this block, or `None` if the account does not exist.
    pub async fn free_balance(&self, account: &AccountId) -> Result<Option<Balance>, Error> {
        let key = StaticStorageKey::new(account.clone());
        let info = self
            .try_read_storage::<_, StorageAccountInfo>("System", "Account", key)
            .await?;
        Ok(info.map(|i| i.data.free))
    }

    /// Returns block events
    pub async fn events(&self) -> Result<Events<SubstrateConfig>, Error> {
        let metadata = self.metadata.at(self.parent_hash).await?;
        let event_data = self
            .client
            .backend()
            .storage_fetch_value(system_events_key(), self.hash)
            .await?
            .unwrap_or_default();
        Ok(Events::decode_from(event_data, metadata))
    }

    pub async fn events_from_segments(&self) -> Result<Vec<EventDetails<SubstrateConfig>>, Error> {
        let segment_size = self.client.constants().at(&EventSegmentSize)?;
        let event_count = self
            .read_storage::<_, u32>("System", "EventCount", ())
            .await?;
        let metadata = self.metadata.at(self.parent_hash).await?;
        let max_segment = event_count / segment_size;
        let mut total_events = vec![];
        let backend = self.client.backend();
        for segment in 0..=max_segment {
            let key = system_event_segment_key(segment);
            let data = backend.storage_fetch_value(key.clone(), self.hash).await?;
            if let Some(event_data) = data {
                let events = Events::<SubstrateConfig>::decode_from(event_data, metadata.clone())
                    .iter()
                    .collect::<Result<Vec<_>, _>>()?;
                total_events.extend(events);
            }
        }

        total_events.truncate(event_count as usize);
        Ok(total_events)
    }
}

#[derive(Debug, Clone)]
pub struct ReorgData {
    pub enacted: Vec<HashAndNumber>,
    pub retracted: Vec<HashAndNumber>,
    pub common_block: HashAndNumber,
}

/// Best blocks that have been enacted and potential re-org depth if there was a re-org.
#[derive(Debug, Clone)]
pub struct BlocksExt {
    pub blocks: Vec<BlockExt>,
    pub maybe_reorg_data: Option<ReorgData>,
}

/// Maximum number of headers to load in the cache.
const CACHE_HEADER_DEPTH: u32 = 100;

/// Maximum number of missed blocks to broadcast after resubscribing, about an hour of blocks.
/// They go out as one update, which consumers have to finish before later ones overflow the stream.
const MAX_CATCH_UP_BLOCKS: u32 = 600;

/// Bound on the initial RPC connect inside `Subspace::new_from_url`. Prevents
/// the binary from zombieing at startup if the upstream substrate RPC is
/// unreachable: subxt's `ReconnectingRpcClient` retries the *initial* connect
/// with an unbounded `ExponentialBackoff`, so without this guard the future
/// never resolves and docker's `restart: unless-stopped` never fires. After
/// the timeout, `new_from_url` returns `Err(Error::ConnectTimeout)`, `main()`
/// exits non-zero, and the container restart loop takes over until the RPC
/// is reachable. 60s is long enough to absorb a slow handshake and short
/// enough to recycle within the first Uptime Kuma alert window.
const STARTUP_CONNECT_TIMEOUT: Duration = Duration::from_secs(60);

/// Overarching Subspace network wrapper
/// for listening blocks, read storages etc..
pub struct Subspace {
    rpc: Arc<SubspaceRpcClient>,
    client: Arc<SubspaceClient>,
    metadata: MetadataCache,
    sink: BlocksSink,
    stream: BlocksStream,
}

/// Network specific details
pub struct NetworkDetails {
    pub name: String,
    pub ss58_format: Ss58AddressFormat,
    pub token_symbol: String,
    pub token_decimals: u8,
    pub genesis_hash: BlockHash,
}

/// Fetches the chain's stable V14 metadata via the legacy `state_getMetadata`
/// RPC. subxt's own metadata fetch prefers the node's unstable metadata
/// (V16/V15); on this runtime that metadata mis-sizes some events, so subxt
/// overruns the SCALE buffer while iterating a block's events. V14 decodes
/// correctly, so it is pinned on the client.
async fn fetch_stable_metadata(
    rpc: &SubspaceRpcClient,
    at: Option<BlockHash>,
) -> Result<subxt::Metadata, Error> {
    let prefixed = rpc
        .state_get_metadata(at)
        .await?
        .to_frame_metadata()
        .map_err(|e| Error::Config(format!("decode stable metadata: {e}")))?;
    subxt::Metadata::try_from(prefixed)
        .map_err(|e| Error::Config(format!("convert stable metadata: {e}")))
}

/// Metadata per runtime version: upgrades insert event variants and shift the indices of
/// later ones, so a block's events only decode correctly with the metadata it ran.
///
/// A block runs the runtime in its parent's state, so look it up by parent hash. The state at
/// the block's own hash already holds the new runtime if the block applied an upgrade.
#[derive(Debug, Clone)]
struct MetadataCache {
    rpc: Arc<SubspaceRpcClient>,
    by_spec_version: Arc<RwLock<HashMap<u32, subxt::Metadata>>>,
}

impl MetadataCache {
    fn new(rpc: Arc<SubspaceRpcClient>) -> Self {
        Self {
            rpc,
            by_spec_version: Arc::default(),
        }
    }

    async fn at(&self, hash: BlockHash) -> Result<subxt::Metadata, Error> {
        let spec_version = self
            .rpc
            .state_get_runtime_version(Some(hash))
            .await?
            .spec_version;

        if let Some(metadata) = self.by_spec_version.read().await.get(&spec_version) {
            return Ok(metadata.clone());
        }

        let metadata = fetch_stable_metadata(&self.rpc, Some(hash)).await?;
        self.by_spec_version
            .write()
            .await
            .insert(spec_version, metadata.clone());
        Ok(metadata)
    }
}

impl Subspace {
    pub async fn new_from_url(url: &str) -> Result<Self, Error> {
        tokio::time::timeout(STARTUP_CONNECT_TIMEOUT, Self::connect(url))
            .await
            .map_err(|_| Error::ConnectTimeout)?
    }

    async fn connect(url: &str) -> Result<Self, Error> {
        let rpc_client = RpcClient::new(
            subxt_rpcs::client::ReconnectingRpcClient::builder()
                .build(url)
                .await
                .map_err(|err| Error::Rpc(subxt_rpcs::Error::Client(Box::new(err))))?,
        );
        let rpc = Arc::new(LegacyRpcMethods::<SubstrateConfig>::new(rpc_client.clone()));
        let client = Arc::new(SubspaceClient::from_rpc_client(rpc_client).await?);
        // Override subxt's default (unstable) metadata with stable V14.
        client.set_metadata(fetch_stable_metadata(&rpc, None).await?);
        let (sink, stream) = channel(100);
        Ok(Self {
            metadata: MetadataCache::new(rpc.clone()),
            rpc,
            client,
            sink,
            stream,
        })
    }

    /// Keeps the client metadata current across runtime upgrades, always pinning
    /// the stable V14 metadata. subxt's built-in `perform_runtime_updates`
    /// re-fetches the node's unstable metadata on each upgrade, which would
    /// re-introduce the event-decode bug; fetching V14 instead lets a live
    /// upgrade (e.g. mainnet reaching this runtime) transition without a redeploy.
    pub fn stable_metadata_update_task(
        &self,
    ) -> impl std::future::Future<Output = Result<(), Error>> + 'static {
        let rpc = self.rpc.clone();
        let client = self.client.clone();
        async move {
            let mut updates = client.updater().runtime_updates().await?;
            while let Some(update) = updates.next().await {
                update?;
                client.set_metadata(fetch_stable_metadata(&rpc, None).await?);
            }
            Ok(())
        }
    }

    pub fn blocks_stream(&self) -> BlocksStream {
        self.stream.resubscribe()
    }

    pub fn block_provider(&self) -> SubspaceBlockProvider {
        SubspaceBlockProvider {
            rpc: self.rpc.clone(),
            client: self.client.clone(),
            metadata: self.metadata.clone(),
        }
    }

    pub async fn network_details(&self) -> Result<NetworkDetails, Error> {
        let name = self.rpc.system_chain().await?;
        let system_properties = self.rpc.system_properties().await?;
        let genesis_hash = self
            .rpc
            .chain_get_block_hash(Some(0u32.into()))
            .await?
            .expect("Block hash always exists");
        let ss58_format = system_properties
            .get("ss58Format")
            .cloned()
            .and_then(|val| Some(Ss58AddressFormat::custom(val.as_u64()? as u16)))
            .ok_or(Error::Config("Failed to get Ss58Format".to_string()))?;
        let token_symbol = system_properties
            .get("tokenSymbol")
            .and_then(|v| v.as_str())
            .ok_or(Error::Config("Failed to get Token Symbol".to_string()))?
            .to_string();

        let token_decimals = system_properties
            .get("tokenDecimals")
            .and_then(|v| v.as_u64())
            .ok_or(Error::Config("Failed to get Token Decimals".to_string()))?
            as u8;

        Ok(NetworkDetails {
            name,
            ss58_format,
            token_symbol,
            token_decimals,
            genesis_hash,
        })
    }

    /// Listens for all the blocks being imported,
    /// calculate the tree route if there is a re-org,
    /// and broadcast the best blocks and reorg data.
    // TODO: once subspace client exposes archive_rpc, use it
    //  to load all forks blocks while loading cache
    pub async fn listen_for_all_blocks(&self) -> Result<(), Error> {
        let blocks_client = self.client.blocks();
        let mut header_metadata = HeadersMetadataCache::default();
        // Kept when resubscribing, so that the next update also covers the blocks missed meanwhile.
        let mut best_block = None;
        loop {
            let sub = blocks_client.subscribe_all().await?.fuse();
            let res = self
                .listen_for_blocks(&mut header_metadata, &mut best_block, sub)
                .await;
            // if disconnected or subscription ended, reinitiate for reconnection
            match &res {
                Err(Error::Subxt(_)) | Err(Error::Rpc(_)) => {
                    warn!("RPC connection disconnected, reinitiating: {res:?}");
                    continue;
                }
                Err(Error::SubscriptionClosed) => {
                    warn!("Block subscription closed, reinitiating: {res:?}");
                    continue;
                }
                // we reconnect if there was a missing block.
                // could be due to client has not indexed the details yet.
                Err(Error::MissingBlockHeaderForNumber(_))
                | Err(Error::MissingBlockHeaderForHash(_)) => {
                    warn!("Missing block data, reinitiating: {res:?}");
                    continue;
                }
                _ => {
                    error!("Block subscription closed unexpectedly: {res:?}");
                    return res;
                }
            }
        }
    }

    async fn listen_for_blocks(
        &self,
        header_metadata: &mut HeadersMetadataCache,
        best_block: &mut Option<HashAndNumber>,
        mut sub: SubxtBlockStream,
    ) -> Result<(), Error> {
        let current_best_block = match best_block {
            Some(best_block) => best_block,
            None => best_block.insert(
                self.load_header_metadata_cache(&mut sub, header_metadata)
                    .await?,
            ),
        };
        loop {
            let block = sub.next().await.ok_or(Error::SubscriptionClosed)??;
            let block_hash = block.hash();
            let block_number = block.number();

            debug!("Received new block: {block_number}[{block_hash}]");

            assert_eq!(
                header_metadata.add_header(block.header().clone()),
                block_hash
            );

            if !self.is_canonical_block(block_number, block_hash).await? {
                info!("⚠️ Imported fork block: {block_number}[{block_hash}]");
                continue;
            }

            // Right after reconnecting, the node may be behind or on a fork that loses. Following it
            // would broadcast that fork and then repeat our own blocks. A reorg to a chain that is
            // not longer is broadcast in full once that chain grows past this height.
            if block_number <= current_best_block.number {
                debug!("Not above the last best block, skipping: {block_number}[{block_hash}]");
                continue;
            }

            // calculate tree route from previous best to current best
            debug!(
                "Calculating tree_route from {}[{}] to {block_number}[{block_hash}]",
                current_best_block.number, current_best_block.hash
            );

            // it is possible that when alerter started,
            // it would not sync the fork blocks due to api limitation
            // so for all missed blocks, we fetch and retry until successful
            let new_best_block = HashAndNumber {
                number: block_number,
                hash: block_hash,
            };
            let Some(tree_route) = self
                .tree_route(header_metadata, current_best_block, &new_best_block)
                .await?
            else {
                error!(
                    "Cannot catch up from {}[{}], continuing from {block_number}[{block_hash}] \
                    without the blocks in between",
                    current_best_block.number, current_best_block.hash
                );
                *current_best_block = new_best_block;
                continue;
            };
            let mut enacted = tree_route.enacted().to_vec();
            let retracted = tree_route.retracted().to_vec();
            let block_exts = stream::iter(enacted.clone())
                .map(|hash_and_number| self.get_block_ext(header_metadata, hash_and_number.hash))
                .buffered(5)
                .try_collect::<Vec<_>>()
                .await?;

            *current_best_block = enacted
                .pop()
                .expect("A higher block is always enacted itself; qed")
                .clone();

            info!(
                "✅ Imported best block: {}[{}]",
                current_best_block.number, current_best_block.hash,
            );

            let maybe_reorg_data = (!retracted.is_empty()).then(|| ReorgData {
                enacted,
                retracted: retracted.into_iter().rev().collect(),
                common_block: tree_route.common_block().clone(),
            });
            if let Err(err) = self.sink.send(BlocksExt {
                blocks: block_exts,
                maybe_reorg_data,
            }) {
                error!("Error sending blocks data: {err}");
            }
            let number_to_clean = block_number.saturating_sub(CACHE_HEADER_DEPTH);
            header_metadata.remove_header_until(number_to_clean);
        }
    }

    async fn is_canonical_block(
        &self,
        block_number: BlockNumber,
        block_hash: BlockHash,
    ) -> Result<bool, Error> {
        let hash = self
            .rpc
            .chain_get_block_hash(Some(block_number.into()))
            .await?
            .ok_or(Error::MissingBlockHeaderForNumber(block_number))?;
        Ok(block_hash == hash)
    }

    async fn get_block_ext(
        &self,
        cache: &HeadersMetadataCache,
        hash: BlockHash,
    ) -> Result<BlockExt, Error> {
        let header = cache.get_header(hash)?;
        let Header {
            parent_hash,
            number,
            state_root,
            extrinsics_root,
            ..
        } = header;

        Ok(BlockExt {
            number,
            hash,
            parent_hash,
            state_root,
            extrinsics_root,
            client: self.client.clone(),
            metadata: self.metadata.clone(),
        })
    }

    async fn load_header_metadata_cache(
        &self,
        sub: &mut SubxtBlockStream,
        header_metadata: &mut HeadersMetadataCache,
    ) -> Result<HashAndNumber, Error> {
        let mut latest_block_hash = None;
        while latest_block_hash.is_none() {
            let block = sub.next().await.ok_or(Error::SubscriptionClosed)??;
            let hash = block.hash();
            let block_number = block.number();
            if self.is_canonical_block(block_number, hash).await? {
                latest_block_hash = Some(hash);
            }
        }

        let latest_hash = latest_block_hash.expect("Latest block hash should exists; qed");
        let latest_head = self
            .rpc
            .chain_get_header(Some(latest_hash))
            .await?
            .ok_or(Error::MissingBlockHeaderForHash(latest_hash))?;

        let cache_start_number = latest_head.number.saturating_sub(CACHE_HEADER_DEPTH);

        info!(
            "Loading header cache from block {} to {}",
            cache_start_number, latest_head.number
        );

        stream::iter(
            (cache_start_number..=latest_head.number).map(|number| async move {
                let block_hash = self
                    .rpc
                    .chain_get_block_hash(Some(number.into()))
                    .await?
                    .ok_or(Error::MissingBlockHeaderForNumber(number))?;
                let header = self
                    .rpc
                    .chain_get_header(Some(block_hash))
                    .await?
                    .ok_or(Error::MissingBlockHeaderForHash(block_hash))?;
                debug!("Block header from RPC {number} - {block_hash}");
                Ok::<_, Error>(header)
            }),
        )
        .buffered(30)
        .try_collect::<Vec<_>>()
        .await?
        .into_iter()
        .for_each(|header| {
            header_metadata.add_header(header);
        });

        info!("Cache header metadata completed.");
        Ok(HashAndNumber {
            number: latest_head.number,
            hash: latest_hash,
        })
    }

    /// Returns `None` if `to` is more than `MAX_CATCH_UP_BLOCKS` ahead, or if the node does not have
    /// all the blocks in between, for example because it was resynced from a later one.
    async fn tree_route(
        &self,
        header_metadata: &mut HeadersMetadataCache,
        from: &HashAndNumber,
        to: &HashAndNumber,
    ) -> Result<Option<TreeRoute<Block>>, Error> {
        if to.number.saturating_sub(from.number) > MAX_CATCH_UP_BLOCKS {
            return Ok(None);
        }
        loop {
            match sp_blockchain::tree_route(header_metadata, from.hash, to.hash) {
                Err(Error::MissingBlockHashFromCache(hash)) => {
                    let Some(header) = self.rpc.chain_get_header(Some(hash)).await? else {
                        return Ok(None);
                    };
                    header_metadata.add_header(header);
                }
                result => return result.map(Some),
            }
        }
    }
}

#[derive(Debug, Default)]
struct HeadersMetadataCache {
    block_header_data: BTreeMap<BlockHash, Header>,
    block_number_hashes: BTreeMap<BlockNumber, BTreeSet<BlockHash>>,
}

impl HeadersMetadataCache {
    fn add_header(&mut self, header: <SubstrateConfig as Config>::Header) -> BlockHash {
        let SubstrateHeader {
            parent_hash,
            number,
            state_root,
            extrinsics_root,
            digest,
        } = header;
        let encoded = digest.encode();
        let decoded_digest =
            sp_runtime::generic::Digest::decode(&mut &encoded[..]).expect("Digest is always valid");
        let header = Header {
            parent_hash,
            number,
            state_root,
            extrinsics_root,
            digest: decoded_digest,
        };
        let hash = header.hash();
        let number = header.number;
        self.block_header_data.insert(hash, header);
        self.block_number_hashes
            .entry(number)
            .or_default()
            .insert(hash);
        debug!("Block[{number}] {hash} cached");
        hash
    }

    fn remove_header_until(&mut self, number: BlockNumber) {
        let mut to_remove = number;
        while let Some(hashes) = self.block_number_hashes.remove(&to_remove) {
            debug!("Removing header from cache: {to_remove}");
            hashes.into_iter().for_each(|hash| {
                self.block_header_data.remove(&hash);
            });
            to_remove = to_remove.saturating_sub(1);
        }
    }

    fn get_header(&self, hash: BlockHash) -> Result<Header, Error> {
        self.block_header_data
            .get(&hash)
            .cloned()
            .ok_or(Error::MissingBlockHashFromCache(hash))
    }
}

impl sp_blockchain::HeaderMetadata<Block> for HeadersMetadataCache {
    type Error = Error;

    fn header_metadata(&self, hash: BlockHash) -> Result<CachedHeaderMetadata<Block>, Self::Error> {
        debug!("Retrieving header from cache: {hash}");
        let block_header_meta = self.block_header_data.get(&hash);
        block_header_meta
            .map(CachedHeaderMetadata::<Block>::from)
            .ok_or(Error::MissingBlockHashFromCache(hash))
    }

    fn insert_header_metadata(&self, _: BlockHash, _: CachedHeaderMetadata<Block>) {
        // nothing to do here
    }

    fn remove_header_metadata(&self, _: BlockHash) {
        // nothing to do here
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sp_runtime::traits::Hash;
    use std::ops::RangeInclusive;
    use std::str::FromStr;
    use std::sync::Mutex;
    use subxt_rpcs::client::mock_rpc_client::Json;
    use subxt_rpcs::client::{MockRpcClient, RawValue};
    use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};

    const RPC_URL: &str = "wss://rpc.mainnet.autonomys.xyz/ws";
    const CHRONOS_RPC_URL: &str = "wss://rpc.chronos.autonomys.xyz/ws";
    const CHRONOS_AUTO_EVM_RPC_URL: &str = "wss://auto-evm.chronos.autonomys.xyz/ws";

    /// Block 6721910 ran spec 9, where `Balances::Burned` is variant 11; head metadata
    /// (spec 11) has it at 12 and derails every event after it in this block.
    #[tokio::test]
    async fn test_events_decode_with_metadata_at_block() {
        let subspace = Subspace::new_from_url(RPC_URL)
            .await
            .unwrap()
            .block_provider();

        let hash = BlockHash::from_str(
            "0xb26dc651dd8317b593775da3202061dd0c1dea817e0e60c5f0f4b14c6f9efb39",
        )
        .unwrap();
        let events = subspace
            .block_ext_at_hash(hash)
            .await
            .unwrap()
            .events()
            .await
            .unwrap();

        let decoded = events.iter().collect::<Result<Vec<_>, _>>().unwrap();
        assert_eq!(
            (decoded[1].pallet_name(), decoded[1].variant_name()),
            ("Balances", "Burned")
        );
        assert!(
            decoded
                .iter()
                .any(|e| e.pallet_name() == "Domains"
                    && e.variant_name() == "DomainEpochCompleted"),
            "should find DomainEpochCompleted event"
        );
    }

    /// Block 4771863 upgraded Chronos from spec 11 to 12, which added a field to
    /// `System::CodeUpdated`. The block emits that event in the spec 11 layout.
    #[tokio::test]
    async fn test_events_decode_at_runtime_upgrade_block() {
        let events = Subspace::new_from_url(CHRONOS_RPC_URL)
            .await
            .unwrap()
            .block_provider()
            .block_ext_at_number(4_771_863)
            .await
            .unwrap()
            .events()
            .await
            .unwrap();

        let decoded = events.iter().collect::<Result<Vec<_>, _>>().unwrap();
        assert_eq!(decoded.len(), 68);
        assert!(
            decoded
                .iter()
                .any(|e| e.pallet_name() == "System" && e.variant_name() == "CodeUpdated"),
            "should find CodeUpdated event"
        );
    }

    /// Block 2328470 upgraded Chronos Auto EVM from spec 4 to 5.
    #[tokio::test]
    async fn test_events_from_segments_decode_at_runtime_upgrade_block() {
        let decoded = Subspace::new_from_url(CHRONOS_AUTO_EVM_RPC_URL)
            .await
            .unwrap()
            .block_provider()
            .block_ext_at_number(2_328_470)
            .await
            .unwrap()
            .events_from_segments()
            .await
            .unwrap();

        assert_eq!(decoded.len(), 4);
        assert!(
            decoded
                .iter()
                .any(|e| e.pallet_name() == "System" && e.variant_name() == "CodeUpdated"),
            "should find CodeUpdated event"
        );
    }

    type RpcHeader = <SubstrateConfig as Config>::Header;

    /// Serves a made-up chain. Like a real node, it starts a block subscription with the current
    /// best block, so blocks imported while nobody is subscribed are never announced.
    #[derive(Clone, Default)]
    struct FakeNode(Arc<Mutex<FakeNodeState>>);

    #[derive(Default)]
    struct FakeNodeState {
        headers: HashMap<BlockHash, RpcHeader>,
        best_chain: BTreeMap<BlockNumber, BlockHash>,
        subscriber: Option<UnboundedSender<Result<Json<RpcHeader>, subxt_rpcs::Error>>>,
    }

    impl FakeNode {
        fn with_best_block(number: BlockNumber) -> Self {
            let node = Self::default();
            node.import_unannounced(0..=number);
            node
        }

        /// Makes new blocks at `numbers` the end of the best chain, replacing any at or above.
        fn import_unannounced(&self, numbers: RangeInclusive<BlockNumber>) -> Vec<BlockHash> {
            let mut node = self.0.lock().unwrap();
            node.best_chain.split_off(numbers.start());
            numbers
                .map(|number| {
                    let parent = node.best_chain.last_key_value();
                    let header = SubstrateHeader {
                        parent_hash: parent.map(|(_, hash)| *hash).unwrap_or_default(),
                        number,
                        state_root: BlockHash::from_low_u64_be(node.headers.len() as u64),
                        extrinsics_root: BlockHash::zero(),
                        digest: Default::default(),
                    };
                    let hash = BlakeTwo256::hash_of(&header);
                    node.headers.insert(hash, header);
                    node.best_chain.insert(number, hash);
                    hash
                })
                .collect()
        }

        fn announce(&self, number: BlockNumber, hash: BlockHash) {
            let mut node = self.0.lock().unwrap();
            node.best_chain.insert(number, hash);
            let header = node.headers[&hash].clone();
            let subscriber = node.subscriber.as_ref().expect("should be subscribed");
            subscriber.send(Ok(Json(header))).unwrap();
        }

        fn import(&self, number: BlockNumber) -> BlockHash {
            let hash = self.import_unannounced(number..=number)[0];
            self.announce(number, hash);
            hash
        }

        fn disconnect(&self) {
            let subscriber = self.0.lock().unwrap().subscriber.take();
            let error = subxt_rpcs::Error::DisconnectedWillReconnect("connection reset".into());
            subscriber
                .expect("should be subscribed")
                .send(Err(error))
                .unwrap();
        }

        async fn subscribed(&self) {
            while self.0.lock().unwrap().subscriber.is_none() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }

        fn rpc_client(&self) -> RpcClient {
            let param = |params: Option<Box<RawValue>>| {
                let params = params.expect("should have a parameter");
                params.get().trim_matches(['[', ']', '"']).to_string()
            };
            let (hashes, headers, heads) = (self.clone(), self.clone(), self.clone());
            MockRpcClient::builder()
                .method_handler("chain_getBlockHash", move |params| {
                    let number = param(params).parse().unwrap();
                    let hash = hashes.0.lock().unwrap().best_chain.get(&number).copied();
                    async move { Json(hash) }
                })
                .method_handler("chain_getHeader", move |params| {
                    let hash = BlockHash::from_str(&param(params)).unwrap();
                    let header = headers.0.lock().unwrap().headers.get(&hash).cloned();
                    async move { Json(header) }
                })
                .subscription_handler("chain_subscribeAllHeads", move |_, _| {
                    let (sender, receiver) = unbounded_channel();
                    let mut node = heads.0.lock().unwrap();
                    let (_, best) = node.best_chain.last_key_value().unwrap();
                    sender.send(Ok(Json(node.headers[best].clone()))).unwrap();
                    node.subscriber = Some(sender);
                    async move { receiver }
                })
                .build()
                .into()
        }

        /// Starts following this node, and returns once it waits for new blocks.
        async fn follow(&self) -> BlocksStream {
            let mainnet = Subspace::new_from_url(RPC_URL).await.unwrap();
            let rpc_client = self.rpc_client();
            let rpc = Arc::new(LegacyRpcMethods::new(rpc_client.clone()));
            let client = SubspaceClient::from_rpc_client_with(
                mainnet.client.genesis_hash(),
                mainnet.client.runtime_version(),
                mainnet.client.metadata(),
                rpc_client,
            );
            let subspace = Subspace {
                client: Arc::new(client.unwrap()),
                metadata: MetadataCache::new(rpc.clone()),
                rpc,
                ..mainnet
            };
            let stream = subspace.blocks_stream();
            tokio::spawn(async move { subspace.listen_for_all_blocks().await });
            self.subscribed().await;
            stream
        }
    }

    async fn next_update(stream: &mut BlocksStream) -> BlocksExt {
        tokio::time::timeout(Duration::from_secs(5), stream.recv())
            .await
            .expect("should broadcast an update")
            .unwrap()
    }

    fn block_hashes(update: &BlocksExt) -> Vec<BlockHash> {
        update.blocks.iter().map(|block| block.hash).collect()
    }

    #[tokio::test]
    async fn test_blocks_imported_while_disconnected_are_broadcast() {
        let node = FakeNode::with_best_block(10);
        let mut stream = node.follow().await;
        let before = node.import(11);
        assert_eq!(block_hashes(&next_update(&mut stream).await), [before]);

        let missed = node.import_unannounced(12..=14);
        node.disconnect();
        node.subscribed().await;
        let after = node.import(15);

        assert_eq!(block_hashes(&next_update(&mut stream).await), missed);
        assert_eq!(block_hashes(&next_update(&mut stream).await), [after]);
    }

    #[tokio::test]
    async fn test_reorg_while_disconnected_is_reported() {
        let node = FakeNode::with_best_block(10);
        let mut stream = node.follow().await;
        let retracted = [node.import(11), node.import(12)];
        for hash in retracted {
            assert_eq!(block_hashes(&next_update(&mut stream).await), [hash]);
        }

        let enacted = node.import_unannounced(11..=13);
        node.disconnect();

        let update = next_update(&mut stream).await;
        assert_eq!(block_hashes(&update), enacted);
        let reorg = update.maybe_reorg_data.expect("should report the reorg");
        assert_eq!(reorg.common_block.number, 10);
        assert_eq!(
            reorg.retracted.iter().map(|b| b.hash).collect::<Vec<_>>(),
            retracted
        );
    }

    #[tokio::test]
    async fn test_reconnecting_to_a_node_that_is_behind_repeats_nothing() {
        let node = FakeNode::with_best_block(10);
        let mut stream = node.follow().await;
        for number in 11..=13 {
            let hash = node.import(number);
            assert_eq!(block_hashes(&next_update(&mut stream).await), [hash]);
        }

        let ahead = node.0.lock().unwrap().best_chain.split_off(&12);
        node.disconnect();
        node.subscribed().await;
        for (number, hash) in ahead {
            node.announce(number, hash);
        }
        let new = node.import(14);

        assert_eq!(block_hashes(&next_update(&mut stream).await), [new]);
    }

    #[tokio::test]
    async fn test_reconnecting_to_a_node_on_a_stale_fork_broadcasts_nothing() {
        let (behind, level) = (11, 13);
        for stale_best in [behind, level] {
            let node = FakeNode::with_best_block(10);
            let mut stream = node.follow().await;
            for number in 11..=13 {
                node.import(number);
                next_update(&mut stream).await;
            }

            let next = node.import_unannounced(14..=14)[0];
            node.import_unannounced(11..=stale_best);
            node.disconnect();
            node.subscribed().await;
            node.announce(14, next);

            let update = next_update(&mut stream).await;
            assert_eq!(block_hashes(&update), [next]);
            assert!(update.maybe_reorg_data.is_none());
        }
    }

    #[tokio::test]
    async fn test_reorg_to_a_shorter_chain_is_broadcast_once_it_is_longer() {
        let node = FakeNode::with_best_block(10);
        let mut stream = node.follow().await;
        let mut retracted = vec![];
        for number in 11..=13 {
            retracted.push(node.import(number));
            next_update(&mut stream).await;
        }

        let mut enacted = node.import_unannounced(11..=12);
        node.disconnect();
        node.subscribed().await;
        enacted.extend([node.import(13), node.import(14)]);

        let update = next_update(&mut stream).await;
        assert_eq!(block_hashes(&update), enacted);
        let reorg = update.maybe_reorg_data.expect("should report the reorg");
        assert_eq!(
            reorg.retracted.iter().map(|b| b.hash).collect::<Vec<_>>(),
            retracted
        );
    }

    #[tokio::test]
    async fn test_catch_up_is_limited() {
        let node = FakeNode::with_best_block(10);
        let mut stream = node.follow().await;

        let missed = node.import_unannounced(11..=10 + MAX_CATCH_UP_BLOCKS);
        node.disconnect();
        assert_eq!(block_hashes(&next_update(&mut stream).await), missed);

        let best = 10 + MAX_CATCH_UP_BLOCKS;
        node.import_unannounced(best + 1..=best + MAX_CATCH_UP_BLOCKS + 1);
        node.disconnect();
        node.subscribed().await;
        let after = node.import(best + MAX_CATCH_UP_BLOCKS + 2);
        assert_eq!(block_hashes(&next_update(&mut stream).await), [after]);
    }

    #[tokio::test]
    async fn test_listener_continues_if_the_node_lost_the_missed_blocks() {
        let node = FakeNode::with_best_block(10);
        let mut stream = node.follow().await;

        let missed = node.import_unannounced(11..=20);
        node.0.lock().unwrap().headers.remove(&missed[0]);
        node.disconnect();
        node.subscribed().await;
        let after = node.import(21);

        assert_eq!(block_hashes(&next_update(&mut stream).await), [after]);
    }
}
