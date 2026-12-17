#![feature(iterator_try_collect)]
#![deny(unused_crate_dependencies)]

mod api;
mod error;
mod events;
mod processor;
mod rpc_types;
mod staking;
mod storage;
mod types;
mod xdm;

#[cfg(test)]
mod test_utils;

use crate::error::Error;
use crate::storage::{Db, log_db_pool_info};
use crate::types::{ChainId, DomainId};
use actix_cors::Cors;
use actix_web::middleware::{Compress, Logger};
use actix_web::{App, HttpServer, web};
use clap::Parser;
use rust_decimal::Decimal;
use shared::subspace::{NetworkDetails, Subspace};
use sp_core::crypto::set_default_ss58_version;
use std::time::Duration;
use tokio::task::JoinSet;
use tracing::{Instrument, info, info_span};
use tracing_subscriber::EnvFilter;

/// How long an RPC call is retried before the indexer exits and leaves recovery to the container
/// restart. The API keeps serving indexed data in the meantime, but is down between restarts, so
/// this is longer than the longest RPC outage seen in production (21 minutes).
const RPC_RETRY_LIMIT: Duration = Duration::from_secs(30 * 60);

/// Cli config for indexer.
#[derive(Debug, Parser)]
pub(crate) struct Cli {
    #[clap(long, env, default_value = "./indexer/migrations")]
    migrations_path: String,
    #[clap(long, env, default_value = "wss://rpc.mainnet.autonomys.xyz/ws")]
    consensus_rpc: String,
    #[clap(long, env, default_value = "wss://auto-evm.mainnet.autonomys.xyz/ws")]
    auto_evm_rpc: String,
    #[clap(
        long,
        env,
        default_value = "postgres://indexer:password@localhost:5434/indexer?sslmode=disable"
    )]
    db_uri: String,
    #[clap(long, env, default_value = "1000")]
    process_blocks_in_parallel: u32,
}

#[derive(Clone)]
struct WebState {
    db: Db,
    decimal_scale: Decimal,
}

#[tokio::main]
async fn main() -> Result<(), Error> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();
    let Cli {
        migrations_path,
        consensus_rpc,
        auto_evm_rpc,
        db_uri,
        process_blocks_in_parallel,
    } = Cli::parse();

    let db = Db::new(&db_uri, &migrations_path).await?;

    let mut join_set: JoinSet<Result<(), Error>> = JoinSet::default();

    join_set.spawn(log_db_pool_info(db.clone(), Duration::from_secs(20)));

    // start consensus tasks
    let network_details = start_tasks(
        ChainId::Consensus,
        &mut join_set,
        &consensus_rpc,
        &db,
        process_blocks_in_parallel,
    )
    .await?;

    // start auto evm tasks
    start_tasks(
        ChainId::Domain(DomainId(0)),
        &mut join_set,
        &auto_evm_rpc,
        &db,
        process_blocks_in_parallel,
    )
    .await?;

    let server = HttpServer::new(move || {
        let state = WebState {
            db: db.clone(),
            decimal_scale: Decimal::from(10u128.pow(network_details.token_decimals as u32)),
        };
        let cors = Cors::default()
            .allow_any_origin()
            .allow_any_method()
            .max_age(Some(60));
        App::new()
            .wrap(Compress::default())
            .wrap(Logger::default())
            .wrap(cors)
            .app_data(web::Data::new(state))
            .configure(api::health_config)
            .configure(api::xdm_config)
            .configure(api::staking_config)
    })
    .keep_alive(Duration::from_secs(30))
    .bind(("0.0.0.0", 8080))?
    .run();

    join_set.spawn(async move {
        info!("Starting api at 0.0.0.0:8080");
        server.await.map_err(Into::into)
    });

    // no task in the join set should exit
    // if exits, it is a failure
    if let Some(update) = join_set.join_next().await {
        update??;
    }

    Ok(())
}

async fn start_tasks(
    chain: ChainId,
    join_set: &mut JoinSet<Result<(), Error>>,
    rpc: &str,
    db: &Db,
    process_blocks_in_parallel: u32,
) -> Result<NetworkDetails, Error> {
    let span = match chain {
        ChainId::Consensus => info_span!("consensus"),
        ChainId::Domain(DomainId(0)) => info_span!("auto-evm"),
        _ => return Err(Error::Config(format!("Unknown Chain: {chain:?}"))),
    };
    let subspace = Subspace::new_from_url_with_rpc_retry(rpc, RPC_RETRY_LIMIT).await?;
    let network_details = subspace.network_details().await?;
    set_default_ss58_version(network_details.ss58_format);
    let metadata_task = subspace.stable_metadata_update_task();
    join_set.spawn(async move { metadata_task.await.map_err(Into::into) }.instrument(span.clone()));

    let is_consensus = matches!(chain, ChainId::Consensus);
    let block_provider = subspace.block_provider();

    join_set.spawn(
        {
            let stream = subspace.blocks_stream();
            let block_provider = block_provider.clone();
            let db = db.clone();
            async move {
                xdm::index_xdm(
                    chain,
                    stream,
                    block_provider,
                    db,
                    process_blocks_in_parallel,
                )
                .await
            }
        }
        .instrument(span.clone()),
    );

    // Spawn the staking processor only for the consensus chain.
    // blocks_stream() is a broadcast resubscription so both processors
    // receive every block independently.
    if is_consensus {
        join_set.spawn(
            {
                let stream = subspace.blocks_stream();
                let block_provider = block_provider.clone();
                let db = db.clone();
                async move {
                    staking::index_staking(stream, block_provider, db, process_blocks_in_parallel)
                        .await
                }
            }
            .instrument(span.clone()),
        );
    }

    // listen for all consensus blocks
    join_set.spawn(
        async move { subspace.listen_for_all_blocks().await.map_err(Into::into) }.instrument(span),
    );
    Ok(network_details)
}
