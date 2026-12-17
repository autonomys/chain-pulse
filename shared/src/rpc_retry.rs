//! RPC client wrapper that retries calls interrupted by a lost connection or a request timeout.

use futures_util::FutureExt;
use log::warn;
use std::time::Duration;
use subxt_rpcs::Error as RpcError;
use subxt_rpcs::client::reconnecting_rpc_client::{
    Error as ReconnectingError, ExponentialBackoff, RpcError as JsonRpcError,
};
use subxt_rpcs::client::{RawRpcFuture, RawRpcSubscription, RawValue, RpcClientT};
use tokio::time::{sleep, timeout};

const MAX_RETRY_DELAY: Duration = Duration::from_secs(10);

#[derive(thiserror::Error, Debug)]
#[error("{method} did not succeed within {limit:?}, last error: {last_error:?}")]
pub(crate) struct RetryLimitReached {
    method: String,
    limit: Duration,
    last_error: Option<RpcError>,
}

/// Retries calls that failed for a transient reason, for up to `limit` per call.
///
/// The limit is a duration because `ReconnectingRpcClient` holds calls made while it is
/// disconnected until it reconnects, however long that takes: a retry may never return, so
/// counting attempts would not bound it.
///
/// Only opening a subscription is retried. Errors from an open one are passed on, since its
/// owner has to handle the notifications it missed.
pub(crate) struct RetryingRpcClient<C> {
    client: C,
    limit: Duration,
}

impl<C: RpcClientT> RetryingRpcClient<C> {
    pub(crate) fn new(client: C, limit: Duration) -> Self {
        Self { client, limit }
    }

    async fn retry<'a, T>(
        &self,
        method: &str,
        call: impl Fn() -> RawRpcFuture<'a, T>,
    ) -> Result<T, RpcError> {
        let mut last_error = None;
        let result = timeout(self.limit, async {
            let mut delays = ExponentialBackoff::from_millis(10).max_delay(MAX_RETRY_DELAY);
            loop {
                match call().await {
                    Err(err) if is_transient(&err) => {
                        warn!("{method} failed, retrying: {err}");
                        last_error = Some(err);
                    }
                    result => return result,
                }
                sleep(delays.next().unwrap_or(MAX_RETRY_DELAY)).await;
            }
        })
        .await;

        // Must not be `DisconnectedWillReconnect`, which subxt retries without a limit.
        result.unwrap_or_else(|_| {
            Err(RpcError::Client(Box::new(RetryLimitReached {
                method: method.to_string(),
                limit: self.limit,
                last_error,
            })))
        })
    }
}

impl<C: RpcClientT> RpcClientT for RetryingRpcClient<C> {
    fn request_raw<'a>(
        &'a self,
        method: &'a str,
        params: Option<Box<RawValue>>,
    ) -> RawRpcFuture<'a, Box<RawValue>> {
        async move {
            self.retry(method, || self.client.request_raw(method, params.clone()))
                .await
        }
        .boxed()
    }

    fn subscribe_raw<'a>(
        &'a self,
        sub: &'a str,
        params: Option<Box<RawValue>>,
        unsub: &'a str,
    ) -> RawRpcFuture<'a, RawRpcSubscription> {
        async move {
            self.retry(sub, || {
                self.client.subscribe_raw(sub, params.clone(), unsub)
            })
            .await
        }
        .boxed()
    }
}

fn is_transient(err: &RpcError) -> bool {
    match err {
        RpcError::DisconnectedWillReconnect(_) => true,
        RpcError::Client(err) => matches!(
            err.downcast_ref(),
            Some(ReconnectingError::RpcError(JsonRpcError::RequestTimeout))
        ),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::Error;
    use crate::subspace::Subspace;
    use futures_util::{StreamExt, stream};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use subxt_rpcs::UserError;
    use subxt_rpcs::client::ReconnectingRpcClient;
    use tokio::time::Instant;

    const RPC_URL: &str = "wss://rpc.mainnet.autonomys.xyz/ws";
    const LIMIT: Duration = Duration::from_secs(300);

    fn disconnected() -> RpcError {
        RpcError::DisconnectedWillReconnect("connection reset by peer".to_string())
    }

    fn json_rpc_error(err: JsonRpcError) -> RpcError {
        RpcError::Client(Box::new(ReconnectingError::RpcError(err)))
    }

    fn raw_json(json: &str) -> Box<RawValue> {
        RawValue::from_string(json.to_string()).unwrap()
    }

    /// Answers the nth call with `respond(n)`, or never if that is `None`.
    struct FakeClient<F> {
        calls: Arc<AtomicUsize>,
        respond: F,
    }

    impl<F: Fn(usize) -> Option<Result<(), RpcError>> + Send + Sync + 'static> FakeClient<F> {
        async fn call(&self) -> Result<(), RpcError> {
            match (self.respond)(self.calls.fetch_add(1, Ordering::SeqCst)) {
                Some(response) => response,
                None => std::future::pending().await,
            }
        }
    }

    impl<F: Fn(usize) -> Option<Result<(), RpcError>> + Send + Sync + 'static> RpcClientT
        for FakeClient<F>
    {
        fn request_raw<'a>(
            &'a self,
            _: &'a str,
            _: Option<Box<RawValue>>,
        ) -> RawRpcFuture<'a, Box<RawValue>> {
            async { self.call().await.map(|()| raw_json("1")) }.boxed()
        }

        fn subscribe_raw<'a>(
            &'a self,
            _: &'a str,
            _: Option<Box<RawValue>>,
            _: &'a str,
        ) -> RawRpcFuture<'a, RawRpcSubscription> {
            async {
                self.call().await.map(|()| RawRpcSubscription {
                    stream: stream::iter([Ok(raw_json("1")), Err(disconnected())]).boxed(),
                    id: None,
                })
            }
            .boxed()
        }
    }

    fn retrying_client(
        respond: impl Fn(usize) -> Option<Result<(), RpcError>> + Send + Sync + 'static,
    ) -> (impl RpcClientT, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let client = FakeClient {
            calls: calls.clone(),
            respond,
        };
        (RetryingRpcClient::new(client, LIMIT), calls)
    }

    #[tokio::test(start_paused = true)]
    async fn test_disconnects_and_request_timeouts_are_retried() {
        let (client, calls) = retrying_client(|call| {
            Some(match call {
                0 => Err(disconnected()),
                1 => Err(json_rpc_error(JsonRpcError::RequestTimeout)),
                _ => Ok(()),
            })
        });
        let response = client.request_raw("method", None).await.unwrap();
        assert_eq!(response.get(), "1");
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn test_other_errors_are_not_retried() {
        let errors: [fn() -> RpcError; 6] = [
            || RpcError::User(UserError::method_not_found()),
            || RpcError::Decode("bad SCALE".into()),
            || RpcError::InsecureUrl("ws://node".to_string()),
            || RpcError::Client("other client error".into()),
            || RpcError::Client(Box::new(ReconnectingError::Dropped)),
            || json_rpc_error(JsonRpcError::InvalidSubscriptionId),
        ];
        for error in errors {
            let (client, calls) = retrying_client(move |_| Some(Err(error())));
            let err = client.request_raw("method", None).await.unwrap_err();
            assert_eq!(err.to_string(), error().to_string());
            assert_eq!(calls.load(Ordering::SeqCst), 1, "{err}");
            assert!(!Error::from(err).is_rpc_retry_limit_reached());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn test_gives_up_at_the_limit() {
        let keeps_failing = |_| Some(Err(disconnected()));
        let held_after_disconnect = |call| (call == 0).then(|| Err(disconnected()));
        let never_answered = |_| None;

        let clients: [Box<dyn RpcClientT>; 3] = [
            Box::new(retrying_client(keeps_failing).0),
            Box::new(retrying_client(held_after_disconnect).0),
            Box::new(retrying_client(never_answered).0),
        ];
        for client in clients {
            let start = Instant::now();
            let err = client.request_raw("method", None).await.unwrap_err();
            assert_eq!(start.elapsed(), LIMIT);
            assert!(!err.is_disconnected_will_reconnect());
            assert!(Error::from(err).is_rpc_retry_limit_reached());

            let err = client.subscribe_raw("sub", None, "unsub").await.err();
            let err = subxt::Error::from(err.unwrap());
            assert!(Error::from(err).is_rpc_retry_limit_reached());
        }
    }

    #[test]
    fn test_decode_error_is_not_the_retry_limit() {
        let err = Error::from(subxt::Error::Codec("bad SCALE".into()));
        assert!(matches!(err, Error::Subxt(_)));
        assert!(!err.is_rpc_retry_limit_reached());
    }

    #[tokio::test(start_paused = true)]
    async fn test_only_opening_a_subscription_is_retried() {
        let (client, calls) = retrying_client(|call| {
            Some(if call == 0 {
                Err(disconnected())
            } else {
                Ok(())
            })
        });
        let sub = client.subscribe_raw("sub", None, "unsub").await.unwrap();
        let items = sub.stream.collect::<Vec<_>>().await;
        assert!(matches!(
            items[..],
            [Ok(_), Err(RpcError::DisconnectedWillReconnect(_))]
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    /// Passes calls on to mainnet, except for the injected faults.
    struct FaultyClient {
        mainnet: ReconnectingRpcClient,
        hold_requests: Arc<AtomicBool>,
        finalized_subs: Arc<AtomicUsize>,
    }

    impl RpcClientT for FaultyClient {
        fn request_raw<'a>(
            &'a self,
            method: &'a str,
            params: Option<Box<RawValue>>,
        ) -> RawRpcFuture<'a, Box<RawValue>> {
            if self.hold_requests.load(Ordering::SeqCst) {
                return std::future::pending().boxed();
            }
            self.mainnet.request_raw(method, params)
        }

        fn subscribe_raw<'a>(
            &'a self,
            sub: &'a str,
            params: Option<Box<RawValue>>,
            unsub: &'a str,
        ) -> RawRpcFuture<'a, RawRpcSubscription> {
            async move {
                let mut opened = self.mainnet.subscribe_raw(sub, params, unsub).await?;
                let disconnect = stream::iter([Err(disconnected())]);
                match sub {
                    "state_subscribeRuntimeVersion" => {
                        opened.stream = opened.stream.take(1).chain(disconnect).boxed();
                    }
                    "chain_subscribeFinalizedHeads" => {
                        self.finalized_subs.fetch_add(1, Ordering::SeqCst);
                        opened.stream = disconnect.boxed();
                    }
                    _ => {}
                }
                Ok(opened)
            }
            .boxed()
        }
    }

    async fn faulty_subspace(limit: Duration) -> (Subspace, Arc<AtomicBool>, Arc<AtomicUsize>) {
        let client = FaultyClient {
            mainnet: ReconnectingRpcClient::builder()
                .build(RPC_URL)
                .await
                .unwrap(),
            hold_requests: Arc::default(),
            finalized_subs: Arc::default(),
        };
        let hold_requests = client.hold_requests.clone();
        let finalized_subs = client.finalized_subs.clone();
        let subspace = Subspace::from_rpc_client(client, Some(limit))
            .await
            .unwrap();
        (subspace, hold_requests, finalized_subs)
    }

    /// Subscriptions still open, so resubscribing on this error would loop forever.
    #[tokio::test]
    async fn test_block_listener_stops_at_the_limit() {
        let (subspace, hold_requests, _) = faulty_subspace(Duration::from_secs(10)).await;
        hold_requests.store(true, Ordering::SeqCst);
        let err = timeout(Duration::from_secs(60), subspace.listen_for_all_blocks())
            .await
            .expect("should stop at the limit")
            .unwrap_err();
        assert!(err.is_rpc_retry_limit_reached(), "{err}");
    }

    #[tokio::test]
    async fn test_metadata_task_resumes_after_disconnects() {
        let (subspace, _, finalized_subs) = faulty_subspace(LIMIT).await;
        let resumed_twice = async {
            while finalized_subs.load(Ordering::SeqCst) < 3 {
                sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::select! {
            result = subspace.stable_metadata_update_task() => panic!("stopped: {result:?}"),
            result = timeout(Duration::from_secs(60), resumed_twice) => result.unwrap(),
        }
    }
}
