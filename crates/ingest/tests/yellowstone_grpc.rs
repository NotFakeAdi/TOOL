//! End-to-end test of the production Yellowstone path.
//!
//! The real `yellowstone-grpc-client` connects over TCP to a real `tonic`
//! server implementing the Geyser service, which replays protobuf updates we
//! construct. This proves the wiring the unit tests cannot: connection,
//! subscription, streaming decode, the pong reaching the server, and — after
//! the server drops the stream — a resubscribe carrying `from_slot`.
//!
//! **What this does not prove**: anything about a real provider. Latency,
//! `from_slot` retention depth, filter limits and provider keepalive intervals
//! are unverified and recorded as such in the Phase 1 report.

use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering as AtomicOrdering};

use tokio::sync::{Mutex, mpsc};
use tokio_stream::wrappers::{ReceiverStream, TcpListenerStream};
use tonic::{Request, Response, Status, Streaming};
use tool_ingest::yellowstone::{Commitment, GrpcConnector, YellowstoneConfig};
use tool_ingest::{DataSource, IngestEvent, YellowstoneSource};
use tool_metrics::{Counter, Metrics};
use tool_types::{Pubkey, Slot};
use yellowstone_grpc_proto::geyser::{
    GetBlockHeightResponse, GetLatestBlockhashResponse, GetSlotResponse, GetVersionResponse,
    IsBlockhashValidResponse, PingRequest, PongResponse, SubscribeGossipRequest,
    SubscribeReplayInfoRequest, SubscribeReplayInfoResponse, SubscribeRequest, SubscribeUpdate,
    SubscribeUpdateAccount, SubscribeUpdateAccountInfo, SubscribeUpdateGossip, SubscribeUpdatePing,
    geyser_server::{Geyser, GeyserServer},
    subscribe_update::UpdateOneof,
};

/// What the server observed, so the test can assert on the client's behaviour.
#[derive(Debug, Default)]
struct Observed {
    /// `from_slot` of every subscribe request received, in order.
    from_slots: Vec<Option<u64>>,
    /// Ping ids the client echoed back as pongs.
    pongs: Vec<i32>,
}

#[derive(Clone)]
struct MockGeyser {
    observed: Arc<Mutex<Observed>>,
    connections: Arc<AtomicU32>,
}

impl MockGeyser {
    fn new() -> Self {
        Self {
            observed: Arc::new(Mutex::new(Observed::default())),
            connections: Arc::new(AtomicU32::new(0)),
        }
    }
}

fn account_update(pubkey: u8, slot: u64, write_version: u64) -> SubscribeUpdate {
    SubscribeUpdate {
        filters: vec![],
        update_oneof: Some(UpdateOneof::Account(SubscribeUpdateAccount {
            account: Some(SubscribeUpdateAccountInfo {
                pubkey: vec![pubkey; 32],
                lamports: 1_000,
                owner: vec![200; 32],
                executable: false,
                rent_epoch: 0,
                data: vec![7, 7],
                write_version,
                txn_signature: None,
            }),
            slot,
            is_startup: false,
        })),
        created_at: None,
    }
}

fn ping_update() -> SubscribeUpdate {
    SubscribeUpdate {
        filters: vec![],
        update_oneof: Some(UpdateOneof::Ping(SubscribeUpdatePing {})),
        created_at: None,
    }
}

#[tonic::async_trait]
impl Geyser for MockGeyser {
    type SubscribeStream =
        Pin<Box<dyn tokio_stream::Stream<Item = Result<SubscribeUpdate, Status>> + Send>>;
    type SubscribeDeshredStream = Pin<
        Box<
            dyn tokio_stream::Stream<
                    Item = Result<yellowstone_grpc_proto::geyser::SubscribeUpdateDeshred, Status>,
                > + Send,
        >,
    >;
    type SubscribeGossipStream =
        Pin<Box<dyn tokio_stream::Stream<Item = Result<SubscribeUpdateGossip, Status>> + Send>>;

    async fn subscribe(
        &self,
        request: Request<Streaming<SubscribeRequest>>,
    ) -> Result<Response<Self::SubscribeStream>, Status> {
        let mut inbound = request.into_inner();
        let observed = Arc::clone(&self.observed);
        let attempt = self.connections.fetch_add(1, AtomicOrdering::SeqCst);

        // The first request on the stream is the subscription itself.
        let first = inbound
            .message()
            .await?
            .ok_or_else(|| Status::invalid_argument("no subscribe request"))?;
        observed.lock().await.from_slots.push(first.from_slot);

        // Keep reading: this is where the client's pongs arrive.
        let pong_observed = Arc::clone(&observed);
        tokio::spawn(async move {
            while let Ok(Some(request)) = inbound.message().await {
                if let Some(ping) = request.ping {
                    pong_observed.lock().await.pongs.push(ping.id);
                }
            }
        });

        let (tx, rx) = mpsc::channel(8);
        tokio::spawn(async move {
            if attempt == 0 {
                // First connection: two accounts and a ping, then drop the
                // stream to force the client to reconnect.
                let _ = tx.send(Ok(account_update(1, 500, 0))).await;
                let _ = tx.send(Ok(ping_update())).await;
                let _ = tx.send(Ok(account_update(2, 501, 0))).await;
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                drop(tx);
            } else {
                // After reconnect: replay 501 (as a provider would from
                // from_slot) and then a new account.
                let _ = tx.send(Ok(account_update(2, 501, 0))).await;
                let _ = tx.send(Ok(account_update(3, 502, 0))).await;
                // Hold the stream open so the client does not reconnect again.
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            }
        });

        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }

    async fn subscribe_deshred(
        &self,
        _request: Request<Streaming<yellowstone_grpc_proto::geyser::SubscribeDeshredRequest>>,
    ) -> Result<Response<Self::SubscribeDeshredStream>, Status> {
        Err(Status::unimplemented("not used by this test"))
    }

    async fn subscribe_gossip(
        &self,
        _request: Request<SubscribeGossipRequest>,
    ) -> Result<Response<Self::SubscribeGossipStream>, Status> {
        Err(Status::unimplemented("not used by this test"))
    }

    async fn subscribe_replay_info(
        &self,
        _request: Request<SubscribeReplayInfoRequest>,
    ) -> Result<Response<SubscribeReplayInfoResponse>, Status> {
        Err(Status::unimplemented("not used by this test"))
    }

    async fn ping(&self, _request: Request<PingRequest>) -> Result<Response<PongResponse>, Status> {
        Ok(Response::new(PongResponse { count: 1 }))
    }

    async fn get_latest_blockhash(
        &self,
        _request: Request<yellowstone_grpc_proto::geyser::GetLatestBlockhashRequest>,
    ) -> Result<Response<GetLatestBlockhashResponse>, Status> {
        Err(Status::unimplemented("not used by this test"))
    }

    async fn get_block_height(
        &self,
        _request: Request<yellowstone_grpc_proto::geyser::GetBlockHeightRequest>,
    ) -> Result<Response<GetBlockHeightResponse>, Status> {
        Err(Status::unimplemented("not used by this test"))
    }

    async fn get_slot(
        &self,
        _request: Request<yellowstone_grpc_proto::geyser::GetSlotRequest>,
    ) -> Result<Response<GetSlotResponse>, Status> {
        Err(Status::unimplemented("not used by this test"))
    }

    async fn is_blockhash_valid(
        &self,
        _request: Request<yellowstone_grpc_proto::geyser::IsBlockhashValidRequest>,
    ) -> Result<Response<IsBlockhashValidResponse>, Status> {
        Err(Status::unimplemented("not used by this test"))
    }

    async fn get_version(
        &self,
        _request: Request<yellowstone_grpc_proto::geyser::GetVersionRequest>,
    ) -> Result<Response<GetVersionResponse>, Status> {
        Ok(Response::new(GetVersionResponse {
            version: "mock".to_owned(),
        }))
    }
}

/// Start the mock server on an ephemeral port.
async fn start_server(service: MockGeyser) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_service(GeyserServer::new(service))
            .serve_with_incoming(TcpListenerStream::new(listener))
            .await
            .expect("server");
    });
    // Give the listener a moment to be ready for connections.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    addr
}

#[tokio::test(flavor = "multi_thread")]
async fn the_real_client_streams_reconnects_with_from_slot_and_answers_pings() {
    let service = MockGeyser::new();
    let observed = Arc::clone(&service.observed);
    let addr = start_server(service).await;

    let config = YellowstoneConfig {
        endpoint: format!("http://{addr}"),
        x_token: None,
        commitment: Commitment::Confirmed,
        tracked_accounts: vec![Pubkey::new([1; 32])],
        include_slots: false,
        include_block_meta: false,
        max_reconnects: Some(3),
        ..YellowstoneConfig::default()
    };

    let metrics = Arc::new(Metrics::new());
    let connector = GrpcConnector::new(config.endpoint.clone(), None);
    let mut source = YellowstoneSource::new(config, connector, Arc::clone(&metrics));

    // Three distinct accounts are expected: 1 and 2 before the drop, 3 after.
    // The replayed account 2 must be deduplicated rather than delivered twice.
    let mut pubkeys = Vec::new();
    for _ in 0..3 {
        let event = tokio::time::timeout(std::time::Duration::from_secs(10), source.next())
            .await
            .expect("the source must produce three events within the timeout")
            .expect("streaming must not fail");
        match event {
            Some(IngestEvent::Account(update)) => pubkeys.push(update.pubkey),
            other => panic!("expected an account update, got {other:?}"),
        }
    }

    assert_eq!(
        pubkeys,
        vec![
            Pubkey::new([1; 32]),
            Pubkey::new([2; 32]),
            Pubkey::new([3; 32])
        ],
        "the replayed account must be suppressed, and no event may be skipped"
    );

    // The client reconnected once, and the resubscribe replayed from the last
    // slot it had seen.
    assert_eq!(source.reconnects(), 1, "exactly one reconnect was forced");
    assert_eq!(metrics.counter(Counter::Reconnects), 1);
    assert_eq!(
        metrics.counter(Counter::DuplicateEvents),
        1,
        "the replayed account was deduped"
    );
    assert_eq!(source.last_seen_slot(), Some(502));

    let observed = observed.lock().await;
    assert_eq!(
        observed.from_slots.len(),
        2,
        "one initial subscribe and one resubscribe: {:?}",
        observed.from_slots
    );
    assert_eq!(
        observed.from_slots[0], None,
        "the first subscribe must not replay"
    );
    assert_eq!(
        observed.from_slots[1],
        Some(501),
        "the resubscribe must carry the last slot seen before the drop"
    );
    assert_eq!(
        observed.pongs,
        vec![1],
        "the server's ping must have been answered"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn connecting_to_a_dead_endpoint_fails_with_a_connect_error() {
    // Port 1 on loopback is not listening, so this exercises the error path a
    // misconfigured endpoint would take.
    let config = YellowstoneConfig {
        endpoint: "http://127.0.0.1:1".to_owned(),
        max_reconnects: Some(0),
        ..YellowstoneConfig::default()
    };
    let connector = GrpcConnector::new(config.endpoint.clone(), None);
    let mut source = YellowstoneSource::new(config, connector, Arc::new(Metrics::new()));

    let err = tokio::time::timeout(std::time::Duration::from_secs(10), source.next())
        .await
        .expect("the connect attempt must not hang")
        .expect_err("a dead endpoint must be an error");
    assert!(
        matches!(err, tool_ingest::IngestError::Connect(_)),
        "expected a connect error, got {err:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_source_normalizes_identically_to_the_offline_path() {
    // Conformance: the same protobuf update, delivered over a real gRPC
    // connection, produces the same normalized event as decoding it directly.
    // If these ever diverge, the "sources are interchangeable" claim is false.
    let service = MockGeyser::new();
    let addr = start_server(service).await;

    let config = YellowstoneConfig {
        endpoint: format!("http://{addr}"),
        include_slots: false,
        include_block_meta: false,
        ..YellowstoneConfig::default()
    };
    let connector = GrpcConnector::new(config.endpoint.clone(), None);
    let mut source = YellowstoneSource::new(config, connector, Arc::new(Metrics::new()));

    let over_the_wire = tokio::time::timeout(std::time::Duration::from_secs(10), source.next())
        .await
        .expect("timely")
        .expect("streaming")
        .expect("an event");

    let offline = tool_ingest::yellowstone::normalize(
        account_update(1, 500, 0),
        tool_types::Certainty::Confirmed,
    )
    .expect("offline decode");

    assert_eq!(
        tool_ingest::yellowstone::Decoded::Event(over_the_wire),
        offline,
        "the wire path and the offline path must normalize identically"
    );
    assert_eq!(source.last_seen_slot(), Some(500));
    let _ = Slot(0);
}
