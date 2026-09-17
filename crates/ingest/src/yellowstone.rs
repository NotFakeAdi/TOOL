//! The Yellowstone gRPC source.
//!
//! Built to production standard, but **never yet run against a paid
//! provider** (ADR-026). What that means precisely:
//!
//! - **Proven here**: request construction, update normalization, ping/pong
//!   reply, reconnect with `from_slot`, and dedupe across a reconnect. These
//!   are exercised against real protobuf messages and, in
//!   `tests/yellowstone_grpc.rs`, against a real gRPC server over TCP using
//!   the real client.
//! - **Not proven here**: delivery latency, `from_slot` retention depth,
//!   filter-count limits, concurrent stream limits, and provider-specific
//!   keepalive behaviour. Those need an endpoint and are listed as unproven in
//!   the Phase 1 report.
//!
//! The stream is supplied by a [`Connector`] rather than constructed inline,
//! which is what makes all of the above testable without a network. The
//! production connector is [`GrpcConnector`].

use std::collections::HashMap;
use std::fmt;
use std::pin::Pin;
use std::sync::Arc;

use futures::{SinkExt, Stream, StreamExt};
use tokio::sync::mpsc;
use tonic::Status;
use tool_metrics::{Counter, Metrics, Stage};
use tool_types::{Certainty, Pubkey, Signature, Slot, SourceId};
use yellowstone_grpc_client::GeyserGrpcClient;
use yellowstone_grpc_proto::geyser::{
    CommitmentLevel, SubscribeRequest, SubscribeRequestFilterAccounts,
    SubscribeRequestFilterBlocksMeta, SubscribeRequestFilterSlots,
    SubscribeRequestFilterTransactions, SubscribeRequestPing, SubscribeUpdate,
    subscribe_update::UpdateOneof,
};

use crate::{
    AccountUpdate, DataSource, IngestError, IngestEvent, Ordering, SourceCapabilities,
    TransactionView,
};

/// A stream of updates, however it was obtained.
pub type UpdateStream = Pin<Box<dyn Stream<Item = Result<SubscribeUpdate, Status>> + Send>>;

/// A live subscription: updates in, requests (pongs) out.
pub struct Connection {
    /// Incoming updates.
    pub stream: UpdateStream,
    /// Outgoing requests, used to answer server pings.
    pub requests: mpsc::Sender<SubscribeRequest>,
}

impl fmt::Debug for Connection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Connection { stream: <dyn Stream>, requests: <Sender> }")
    }
}

/// Establishes subscriptions. Implemented by the production gRPC client and by
/// test doubles.
pub trait Connector: Send {
    /// Subscribe with this request.
    fn connect(
        &mut self,
        request: SubscribeRequest,
    ) -> impl std::future::Future<Output = Result<Connection, IngestError>> + Send;
}

/// Commitment to subscribe at.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Commitment {
    /// Fastest, but may be on a fork that loses.
    Processed,
    /// Voted on by a supermajority. The default, and what anything touching
    /// money uses (ADR-009).
    #[default]
    Confirmed,
    /// Rollback is not a practical concern.
    Finalized,
}

impl Commitment {
    /// The certainty events from this commitment carry.
    #[must_use]
    pub const fn certainty(self) -> Certainty {
        match self {
            Self::Processed => Certainty::Processed,
            Self::Confirmed => Certainty::Confirmed,
            Self::Finalized => Certainty::Finalized,
        }
    }

    const fn proto(self) -> CommitmentLevel {
        match self {
            Self::Processed => CommitmentLevel::Processed,
            Self::Confirmed => CommitmentLevel::Confirmed,
            Self::Finalized => CommitmentLevel::Finalized,
        }
    }
}

/// What to subscribe to.
#[derive(Clone)]
pub struct YellowstoneConfig {
    /// Provider endpoint, e.g. `https://example.provider:443`.
    pub endpoint: String,
    /// Provider auth token. A credential: never printed, never logged.
    pub x_token: Option<String>,
    /// Commitment for this subscription.
    pub commitment: Commitment,
    /// Programs whose transactions form the market feed.
    pub market_programs: Vec<Pubkey>,
    /// Our own wallets. Their stream includes failed transactions, because a
    /// landed failure still costs fees.
    pub own_wallets: Vec<Pubkey>,
    /// Specific accounts to watch (pools, token accounts).
    pub tracked_accounts: Vec<Pubkey>,
    /// Subscribe to slot progression.
    pub include_slots: bool,
    /// Subscribe to block meta, which carries the block height expiry needs.
    pub include_block_meta: bool,
    /// Give up after this many consecutive reconnects. `None` retries forever.
    pub max_reconnects: Option<u32>,
    /// How many slots of dedupe history to keep. Bounds memory on a long run.
    pub dedup_window_slots: u64,
}

impl Default for YellowstoneConfig {
    fn default() -> Self {
        Self {
            endpoint: String::new(),
            x_token: None,
            commitment: Commitment::Confirmed,
            market_programs: Vec::new(),
            own_wallets: Vec::new(),
            tracked_accounts: Vec::new(),
            include_slots: true,
            include_block_meta: true,
            max_reconnects: Some(10),
            dedup_window_slots: 300,
        }
    }
}

impl fmt::Debug for YellowstoneConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("YellowstoneConfig")
            .field("endpoint", &self.endpoint)
            .field("x_token", &self.x_token.as_ref().map(|_| "<redacted>"))
            .field("commitment", &self.commitment)
            .field("market_programs", &self.market_programs.len())
            .field("own_wallets", &self.own_wallets.len())
            .field("tracked_accounts", &self.tracked_accounts.len())
            .field("include_slots", &self.include_slots)
            .field("include_block_meta", &self.include_block_meta)
            .field("max_reconnects", &self.max_reconnects)
            .field("dedup_window_slots", &self.dedup_window_slots)
            .finish()
    }
}

fn base58(keys: &[Pubkey]) -> Vec<String> {
    keys.iter()
        .map(|k| bs58::encode(k.as_bytes()).into_string())
        .collect()
}

/// Build the subscribe request.
///
/// Pure, so the filters and `from_slot` can be asserted without a network.
/// `from_slot` is set on a **resubscribe** to replay the gap; the provider's
/// actual retention depth is unverified ⚠️.
#[must_use]
pub fn build_request(config: &YellowstoneConfig, from_slot: Option<u64>) -> SubscribeRequest {
    let mut request = SubscribeRequest {
        commitment: Some(config.commitment.proto() as i32),
        from_slot,
        ..SubscribeRequest::default()
    };

    if !config.market_programs.is_empty() {
        request.transactions.insert(
            "market".to_owned(),
            SubscribeRequestFilterTransactions {
                vote: Some(false),
                failed: Some(false),
                account_include: base58(&config.market_programs),
                ..SubscribeRequestFilterTransactions::default()
            },
        );
    }

    if !config.own_wallets.is_empty() {
        request.transactions.insert(
            "own".to_owned(),
            SubscribeRequestFilterTransactions {
                vote: Some(false),
                // Deliberately not `Some(false)`: own-wallet failures must be
                // delivered, because they cost fees and belong in the ledger.
                failed: None,
                account_include: base58(&config.own_wallets),
                ..SubscribeRequestFilterTransactions::default()
            },
        );
    }

    let watched: Vec<Pubkey> = config
        .tracked_accounts
        .iter()
        .chain(config.own_wallets.iter())
        .copied()
        .collect();
    if !watched.is_empty() {
        request.accounts.insert(
            "watched".to_owned(),
            SubscribeRequestFilterAccounts {
                account: base58(&watched),
                ..SubscribeRequestFilterAccounts::default()
            },
        );
    }

    if config.include_slots {
        request
            .slots
            .insert("slots".to_owned(), SubscribeRequestFilterSlots::default());
    }
    if config.include_block_meta {
        request
            .blocks_meta
            .insert("meta".to_owned(), SubscribeRequestFilterBlocksMeta {});
    }
    request
}

/// What a single update turned into.
///
/// The `Event` variant is much larger than the others, which clippy flags.
/// Boxing it would trade a 248-byte stack move for a heap allocation on every
/// single ingested event, which is the wrong side of that trade for a hot
/// path. The size is deliberate.
#[allow(
    clippy::large_enum_variant,
    reason = "boxing would allocate per event on the ingest path"
)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decoded {
    /// A normalized event.
    Event(IngestEvent),
    /// The server pinged; a pong must be sent to keep the stream alive.
    NeedsPong(i32),
    /// Nothing we act on (our own pong echo, or a filter we do not use).
    Ignored,
}

fn pubkey_from(bytes: &[u8]) -> Result<Pubkey, IngestError> {
    <[u8; 32]>::try_from(bytes)
        .map(Pubkey::new)
        .map_err(|_| IngestError::Decode(format!("expected a 32 byte pubkey, got {}", bytes.len())))
}

fn signature_from(bytes: &[u8]) -> Result<Signature, IngestError> {
    <[u8; 64]>::try_from(bytes)
        .map(Signature::new)
        .map_err(|_| {
            IngestError::Decode(format!("expected a 64 byte signature, got {}", bytes.len()))
        })
}

/// Normalize one update.
///
/// Pure and total: every input either becomes an event, asks for a pong, is
/// ignored, or is a decode error. It never panics on malformed input, which
/// matters because the bytes come from outside our trust boundary.
///
/// # Errors
/// [`IngestError::Decode`] if a field is the wrong shape.
pub fn normalize(update: SubscribeUpdate, certainty: Certainty) -> Result<Decoded, IngestError> {
    let Some(oneof) = update.update_oneof else {
        return Ok(Decoded::Ignored);
    };

    match oneof {
        UpdateOneof::Account(account) => {
            let Some(info) = account.account else {
                return Err(IngestError::Decode(
                    "account update without account info".to_owned(),
                ));
            };
            Ok(Decoded::Event(IngestEvent::Account(AccountUpdate {
                pubkey: pubkey_from(&info.pubkey)?,
                owner: pubkey_from(&info.owner)?,
                lamports: info.lamports,
                data: Arc::from(info.data.into_boxed_slice()),
                slot: Slot(account.slot),
                write_version: info.write_version,
                executable: info.executable,
                certainty,
            })))
        }
        UpdateOneof::Transaction(transaction) => {
            let Some(info) = transaction.transaction else {
                return Err(IngestError::Decode(
                    "transaction update without info".to_owned(),
                ));
            };
            let failed = info.meta.as_ref().is_some_and(|meta| meta.err.is_some());
            let (account_keys, instruction_count) = info.transaction.as_ref().map_or_else(
                || (Vec::new(), 0),
                |tx| {
                    tx.message.as_ref().map_or_else(
                        || (Vec::new(), 0),
                        |message| {
                            let keys = message
                                .account_keys
                                .iter()
                                .filter_map(|key| pubkey_from(key).ok())
                                .collect();
                            (keys, message.instructions.len())
                        },
                    )
                },
            );
            Ok(Decoded::Event(IngestEvent::Transaction(TransactionView {
                signature: signature_from(&info.signature)?,
                slot: Slot(transaction.slot),
                index: info.index,
                is_vote: info.is_vote,
                failed,
                account_keys,
                instruction_count,
                certainty,
                transaction: Some(Arc::new(crate::chain::chain_transaction(
                    transaction.slot,
                    &info,
                )?)),
            })))
        }
        UpdateOneof::Slot(slot) => Ok(Decoded::Event(IngestEvent::Slot {
            slot: Slot(slot.slot),
        })),
        UpdateOneof::BlockMeta(meta) => {
            let decoded = bs58::decode(&meta.blockhash)
                .into_vec()
                .map_err(|e| IngestError::Decode(format!("blockhash is not base58: {e}")))?;
            let blockhash = <[u8; 32]>::try_from(decoded.as_slice()).map_err(|_| {
                IngestError::Decode(format!(
                    "blockhash was {} bytes, expected 32",
                    decoded.len()
                ))
            })?;
            // A block with no height cannot be used for expiry decisions, and
            // guessing one would be worse than refusing it.
            let block_height = meta.block_height.map(|h| h.block_height).ok_or_else(|| {
                IngestError::Decode("block meta without a block height".to_owned())
            })?;
            Ok(Decoded::Event(IngestEvent::BlockMeta {
                slot: Slot(meta.slot),
                block_height,
                blockhash,
            }))
        }
        UpdateOneof::Ping(_) => Ok(Decoded::NeedsPong(1)),
        _ => Ok(Decoded::Ignored),
    }
}

/// Suppresses re-delivered events, with bounded memory.
///
/// A reconnect replays from `from_slot`, so the same transactions and accounts
/// arrive again. Without this, one launch could fire two intents.
#[derive(Debug)]
struct Dedup {
    window_slots: u64,
    highest_slot: u64,
    signatures: HashMap<Signature, (Certainty, u64)>,
    accounts: HashMap<Pubkey, (u64, u64)>,
    structural: HashMap<(u8, u64), ()>,
}

impl Dedup {
    fn new(window_slots: u64) -> Self {
        Self {
            window_slots: window_slots.max(1),
            highest_slot: 0,
            signatures: HashMap::new(),
            accounts: HashMap::new(),
            structural: HashMap::new(),
        }
    }

    /// Whether this event should be delivered.
    fn admit(&mut self, event: &IngestEvent) -> bool {
        let slot = event.slot().0;
        self.highest_slot = self.highest_slot.max(slot);

        let deliver = match event {
            IngestEvent::Transaction(view) => match self.signatures.get(&view.signature).copied() {
                Some((seen, _)) if view.certainty <= seen => false,
                _ => {
                    self.signatures
                        .insert(view.signature, (view.certainty, slot));
                    true
                }
            },
            IngestEvent::Account(update) => {
                let incoming = (update.slot.0, update.write_version);
                match self.accounts.get(&update.pubkey).copied() {
                    Some(held) if held >= incoming => false,
                    _ => {
                        self.accounts.insert(update.pubkey, incoming);
                        true
                    }
                }
            }
            IngestEvent::Slot { .. } => self.structural.insert((0, slot), ()).is_none(),
            IngestEvent::BlockMeta { .. } => self.structural.insert((1, slot), ()).is_none(),
            IngestEvent::Market(_) => true,
        };

        self.prune();
        deliver
    }

    /// Forget anything older than the window, so a long run does not grow
    /// without bound.
    fn prune(&mut self) {
        let floor = self.highest_slot.saturating_sub(self.window_slots);
        if floor == 0 {
            return;
        }
        self.signatures.retain(|_, (_, slot)| *slot >= floor);
        self.accounts.retain(|_, (slot, _)| *slot >= floor);
        self.structural.retain(|(_, slot), ()| *slot >= floor);
    }

    fn tracked(&self) -> usize {
        self.signatures.len() + self.accounts.len() + self.structural.len()
    }
}

/// The Yellowstone source.
#[derive(Debug)]
pub struct YellowstoneSource<C: Connector> {
    config: YellowstoneConfig,
    connector: C,
    connection: Option<Connection>,
    last_seen_slot: Option<u64>,
    reconnects: u32,
    dedup: Dedup,
    metrics: Arc<Metrics>,
}

impl<C: Connector> YellowstoneSource<C> {
    /// Create a source. Nothing connects until the first `next` call.
    #[must_use]
    pub fn new(config: YellowstoneConfig, connector: C, metrics: Arc<Metrics>) -> Self {
        let dedup = Dedup::new(config.dedup_window_slots);
        Self {
            config,
            connector,
            connection: None,
            last_seen_slot: None,
            reconnects: 0,
            dedup,
            metrics,
        }
    }

    /// How many times the stream has been re-established.
    #[must_use]
    pub const fn reconnects(&self) -> u32 {
        self.reconnects
    }

    /// The highest slot seen, which is where a resubscribe replays from.
    #[must_use]
    pub const fn last_seen_slot(&self) -> Option<u64> {
        self.last_seen_slot
    }

    /// How many keys the dedupe window currently holds.
    #[must_use]
    pub fn dedup_tracked(&self) -> usize {
        self.dedup.tracked()
    }

    /// The request this source would send right now.
    #[must_use]
    pub fn current_request(&self) -> SubscribeRequest {
        build_request(&self.config, self.last_seen_slot)
    }

    async fn ensure_connected(&mut self) -> Result<(), IngestError> {
        if self.connection.is_some() {
            return Ok(());
        }
        let request = self.current_request();
        self.connection = Some(self.connector.connect(request).await?);
        Ok(())
    }

    /// Drop the stream and count a reconnect, refusing once the budget is out.
    fn schedule_reconnect(&mut self, reason: &str) -> Result<(), IngestError> {
        self.connection = None;
        self.reconnects += 1;
        self.metrics.incr(Counter::Reconnects);
        if let Some(limit) = self.config.max_reconnects
            && self.reconnects > limit
        {
            return Err(IngestError::Transport(format!(
                "giving up after {} reconnects; last failure: {reason}",
                self.reconnects
            )));
        }
        Ok(())
    }

    async fn send_pong(&mut self, id: i32) {
        if let Some(connection) = self.connection.as_ref() {
            let pong = SubscribeRequest {
                ping: Some(SubscribeRequestPing { id }),
                ..SubscribeRequest::default()
            };
            // A failed pong is not fatal by itself: the next stream error will
            // trigger the reconnect path.
            let _ = connection.requests.send(pong).await;
        }
    }
}

impl<C: Connector> DataSource for YellowstoneSource<C> {
    fn id(&self) -> SourceId {
        SourceId::Yellowstone
    }

    fn capabilities(&self) -> SourceCapabilities {
        SourceCapabilities {
            max_certainty: Certainty::Finalized,
            min_certainty: Certainty::Processed,
            account_updates: true,
            block_meta: self.config.include_block_meta,
            failed_transactions: !self.config.own_wallets.is_empty(),
            replay_from_slot: true,
            ordering: Ordering::PerAccountVersioned,
        }
    }

    async fn next(&mut self) -> Result<Option<IngestEvent>, IngestError> {
        let certainty = self.config.commitment.certainty();
        loop {
            self.ensure_connected().await?;

            let item = match self.connection.as_mut() {
                Some(connection) => connection.stream.next().await,
                None => continue,
            };

            let started = std::time::Instant::now();
            match item {
                Some(Ok(update)) => match normalize(update, certainty) {
                    Ok(Decoded::Event(event)) => {
                        // Measured, not estimated: this is the only latency
                        // figure Phase 1 can honestly report, because it is the
                        // only stage that does not involve a provider.
                        self.metrics.record(
                            Stage::Normalize,
                            u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX),
                        );
                        let slot = event.slot().0;
                        self.last_seen_slot = Some(self.last_seen_slot.unwrap_or(0).max(slot));
                        if self.dedup.admit(&event) {
                            return Ok(Some(event));
                        }
                        self.metrics.incr(Counter::DuplicateEvents);
                    }
                    Ok(Decoded::NeedsPong(id)) => self.send_pong(id).await,
                    Ok(Decoded::Ignored) => {}
                    Err(error) => {
                        // A single malformed update is counted and skipped
                        // rather than killing the stream; a rising rate is an
                        // alert, because it means the schema moved.
                        self.metrics.incr(Counter::DuplicateEvents);
                        return Err(error);
                    }
                },
                Some(Err(status)) => {
                    self.schedule_reconnect(&status.to_string())?;
                }
                None => {
                    self.schedule_reconnect("stream ended")?;
                }
            }
        }
    }
}

/// The production connector: a real gRPC subscription.
///
/// Never exercised against a paid provider. `tests/yellowstone_grpc.rs` drives
/// it against a local server, which proves the wiring but not the provider.
#[derive(Clone)]
pub struct GrpcConnector {
    endpoint: String,
    x_token: Option<String>,
}

impl GrpcConnector {
    /// A connector for this endpoint and optional auth token.
    #[must_use]
    pub fn new(endpoint: impl Into<String>, x_token: Option<String>) -> Self {
        Self {
            endpoint: endpoint.into(),
            x_token,
        }
    }
}

impl fmt::Debug for GrpcConnector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GrpcConnector")
            .field("endpoint", &self.endpoint)
            .field("x_token", &self.x_token.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

impl Connector for GrpcConnector {
    async fn connect(&mut self, request: SubscribeRequest) -> Result<Connection, IngestError> {
        let mut client = GeyserGrpcClient::build_from_shared(self.endpoint.clone())
            .map_err(|e| IngestError::Connect(e.to_string()))?
            .x_token(self.x_token.clone())
            .map_err(|e| IngestError::Connect(e.to_string()))?
            .connect()
            .await
            .map_err(|e| IngestError::Connect(e.to_string()))?;

        let (mut sink, stream) = client
            .subscribe_with_request(Some(request))
            .await
            .map_err(|e| IngestError::Connect(e.to_string()))?;

        // Bridge an mpsc channel into the request sink so the source can send
        // pongs without owning the sink's Sink implementation.
        let (tx, mut rx) = mpsc::channel::<SubscribeRequest>(8);
        tokio::spawn(async move {
            while let Some(request) = rx.recv().await {
                if sink.send(request).await.is_err() {
                    break;
                }
            }
        });

        Ok(Connection {
            stream: Box::pin(stream),
            requests: tx,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_stream::wrappers::ReceiverStream;
    use yellowstone_grpc_proto::geyser::{
        SubscribeUpdateAccount, SubscribeUpdateAccountInfo, SubscribeUpdateBlockMeta,
        SubscribeUpdatePing,
    };
    use yellowstone_grpc_proto::solana::storage::confirmed_block::{
        BlockHeight, Message, Transaction, TransactionStatusMeta,
    };

    fn key(byte: u8) -> Pubkey {
        Pubkey::new([byte; 32])
    }

    fn config() -> YellowstoneConfig {
        YellowstoneConfig {
            endpoint: "http://127.0.0.1:1".to_owned(),
            x_token: Some("super-secret-token".to_owned()),
            market_programs: vec![key(10)],
            own_wallets: vec![key(20)],
            tracked_accounts: vec![key(30)],
            max_reconnects: Some(2),
            dedup_window_slots: 50,
            ..YellowstoneConfig::default()
        }
    }

    fn account_update(pubkey: u8, slot: u64, write_version: u64) -> SubscribeUpdate {
        SubscribeUpdate {
            filters: vec![],
            update_oneof: Some(UpdateOneof::Account(SubscribeUpdateAccount {
                account: Some(SubscribeUpdateAccountInfo {
                    pubkey: vec![pubkey; 32],
                    lamports: 5_000,
                    owner: vec![200; 32],
                    executable: false,
                    rent_epoch: 0,
                    data: vec![1, 2, 3],
                    write_version,
                    txn_signature: None,
                }),
                slot,
                is_startup: false,
            })),
            created_at: None,
        }
    }

    fn transaction_update(signature: u8, slot: u64, failed: bool) -> SubscribeUpdate {
        use yellowstone_grpc_proto::geyser::{
            SubscribeUpdateTransaction, SubscribeUpdateTransactionInfo,
        };
        SubscribeUpdate {
            filters: vec![],
            update_oneof: Some(UpdateOneof::Transaction(SubscribeUpdateTransaction {
                transaction: Some(SubscribeUpdateTransactionInfo {
                    signature: vec![signature; 64],
                    is_vote: false,
                    transaction: Some(Transaction {
                        signatures: vec![vec![signature; 64]],
                        message: Some(Message {
                            header: Some(
                                yellowstone_grpc_proto::solana::storage::confirmed_block::MessageHeader {
                                    num_required_signatures: 1,
                                    num_readonly_signed_accounts: 0,
                                    num_readonly_unsigned_accounts: 1,
                                },
                            ),
                            account_keys: vec![vec![10; 32], vec![20; 32]],
                            recent_blockhash: vec![3; 32],
                            instructions: vec![
                                yellowstone_grpc_proto::solana::storage::confirmed_block::CompiledInstruction {
                                    program_id_index: 1,
                                    ..Default::default()
                                };
                                2
                            ],
                            ..Message::default()
                        }),
                    }),
                    meta: Some(TransactionStatusMeta {
                        err: if failed {
                            Some(yellowstone_grpc_proto::solana::storage::confirmed_block::TransactionError {
                                // bincode `TransactionError::AccountInUse`
                                err: vec![0, 0, 0, 0],
                            })
                        } else {
                            None
                        },
                        pre_balances: vec![0, 0],
                        post_balances: vec![0, 0],
                        ..TransactionStatusMeta::default()
                    }),
                    index: 7,
                }),
                slot,
            })),
            created_at: None,
        }
    }

    fn block_meta_update(slot: u64, height: u64) -> SubscribeUpdate {
        SubscribeUpdate {
            filters: vec![],
            update_oneof: Some(UpdateOneof::BlockMeta(SubscribeUpdateBlockMeta {
                slot,
                blockhash: bs58::encode([9u8; 32]).into_string(),
                rewards: None,
                block_time: None,
                block_height: Some(BlockHeight {
                    block_height: height,
                }),
                parent_slot: slot - 1,
                parent_blockhash: bs58::encode([8u8; 32]).into_string(),
                executed_transaction_count: 1,
                entries_count: 1,
            })),
            created_at: None,
        }
    }

    // ---------------------------------------------------------------- request

    #[test]
    fn the_request_carries_the_filters_the_engine_needs() {
        let request = build_request(&config(), None);
        assert_eq!(request.commitment, Some(CommitmentLevel::Confirmed as i32));
        assert!(
            request.from_slot.is_none(),
            "a first subscribe must not replay"
        );
        assert!(request.transactions.contains_key("market"));
        assert!(request.transactions.contains_key("own"));
        assert!(request.accounts.contains_key("watched"));
        assert!(request.slots.contains_key("slots"));
        assert!(request.blocks_meta.contains_key("meta"));
    }

    #[test]
    fn the_market_filter_excludes_votes_and_failures_but_the_own_filter_keeps_failures() {
        // Own-wallet failures cost fees and must reach the ledger; market
        // failures are noise.
        let request = build_request(&config(), None);
        let market = &request.transactions["market"];
        assert_eq!(market.vote, Some(false));
        assert_eq!(market.failed, Some(false));

        let own = &request.transactions["own"];
        assert_eq!(own.vote, Some(false));
        assert_eq!(
            own.failed, None,
            "own-wallet failures must not be filtered out"
        );
    }

    #[test]
    fn own_wallets_are_watched_as_accounts_as_well_as_transactions() {
        let request = build_request(&config(), None);
        let watched = &request.accounts["watched"].account;
        assert!(watched.contains(&bs58::encode(key(20).as_bytes()).into_string()));
        assert!(watched.contains(&bs58::encode(key(30).as_bytes()).into_string()));
    }

    #[test]
    fn a_resubscribe_sets_from_slot_so_the_gap_is_replayed() {
        let request = build_request(&config(), Some(12_345));
        assert_eq!(request.from_slot, Some(12_345));
    }

    #[test]
    fn commitment_maps_to_the_proto_level_and_to_certainty() {
        for (commitment, level, certainty) in [
            (
                Commitment::Processed,
                CommitmentLevel::Processed,
                Certainty::Processed,
            ),
            (
                Commitment::Confirmed,
                CommitmentLevel::Confirmed,
                Certainty::Confirmed,
            ),
            (
                Commitment::Finalized,
                CommitmentLevel::Finalized,
                Certainty::Finalized,
            ),
        ] {
            let config = YellowstoneConfig {
                commitment,
                ..YellowstoneConfig::default()
            };
            assert_eq!(build_request(&config, None).commitment, Some(level as i32));
            assert_eq!(commitment.certainty(), certainty);
        }
    }

    #[test]
    fn an_empty_config_subscribes_to_nothing_it_was_not_asked_for() {
        let config = YellowstoneConfig {
            include_slots: false,
            include_block_meta: false,
            ..YellowstoneConfig::default()
        };
        let request = build_request(&config, None);
        assert!(request.transactions.is_empty());
        assert!(request.accounts.is_empty());
        assert!(request.slots.is_empty());
        assert!(request.blocks_meta.is_empty());
    }

    // -------------------------------------------------------------- redaction

    #[test]
    fn the_auth_token_never_appears_in_debug_output() {
        let printed = format!("{:?}", config());
        assert!(printed.contains("<redacted>"), "{printed}");
        assert!(
            !printed.contains("super-secret-token"),
            "the token leaked: {printed}"
        );

        let connector = GrpcConnector::new("http://x", Some("another-secret".to_owned()));
        let printed = format!("{connector:?}");
        assert!(
            !printed.contains("another-secret"),
            "the token leaked: {printed}"
        );
    }

    // ------------------------------------------------------------- normalize

    #[test]
    fn an_account_update_normalizes_with_its_write_version() {
        let decoded = normalize(account_update(3, 100, 42), Certainty::Confirmed).unwrap();
        match decoded {
            Decoded::Event(IngestEvent::Account(update)) => {
                assert_eq!(update.pubkey, key(3));
                assert_eq!(update.owner, key(200));
                assert_eq!(update.slot, Slot(100));
                assert_eq!(update.write_version, 42);
                assert_eq!(update.certainty, Certainty::Confirmed);
                assert_eq!(&*update.data, &[1, 2, 3]);
            }
            other => panic!("expected an account event, got {other:?}"),
        }
    }

    #[test]
    fn a_transaction_normalizes_with_its_failure_flag_and_account_keys() {
        let decoded = normalize(transaction_update(5, 101, true), Certainty::Confirmed).unwrap();
        match decoded {
            Decoded::Event(IngestEvent::Transaction(view)) => {
                assert_eq!(view.signature, Signature::new([5; 64]));
                assert_eq!(view.slot, Slot(101));
                assert_eq!(view.index, 7);
                assert!(
                    view.failed,
                    "a transaction with meta.err must be marked failed"
                );
                assert_eq!(view.account_keys, vec![key(10), key(20)]);
                assert_eq!(view.instruction_count, 2);
            }
            other => panic!("expected a transaction event, got {other:?}"),
        }
    }

    #[test]
    fn a_successful_transaction_is_not_marked_failed() {
        let decoded = normalize(transaction_update(5, 101, false), Certainty::Confirmed).unwrap();
        match decoded {
            Decoded::Event(IngestEvent::Transaction(view)) => assert!(!view.failed),
            other => panic!("expected a transaction event, got {other:?}"),
        }
    }

    #[test]
    fn block_meta_normalizes_its_base58_blockhash_and_height() {
        let decoded = normalize(block_meta_update(100, 95), Certainty::Confirmed).unwrap();
        match decoded {
            Decoded::Event(IngestEvent::BlockMeta {
                slot,
                block_height,
                blockhash,
            }) => {
                assert_eq!(slot, Slot(100));
                assert_eq!(block_height, 95);
                assert_eq!(blockhash, [9; 32]);
            }
            other => panic!("expected block meta, got {other:?}"),
        }
    }

    #[test]
    fn block_meta_without_a_height_is_refused_rather_than_guessed() {
        // Expiry is decided by block height. A missing height must not become
        // a zero, which would look like an expired blockhash.
        let mut update = block_meta_update(100, 95);
        if let Some(UpdateOneof::BlockMeta(meta)) = update.update_oneof.as_mut() {
            meta.block_height = None;
        }
        assert!(matches!(
            normalize(update, Certainty::Confirmed),
            Err(IngestError::Decode(_))
        ));
    }

    #[test]
    fn a_ping_asks_for_a_pong() {
        let update = SubscribeUpdate {
            filters: vec![],
            update_oneof: Some(UpdateOneof::Ping(SubscribeUpdatePing {})),
            created_at: None,
        };
        assert_eq!(
            normalize(update, Certainty::Confirmed).unwrap(),
            Decoded::NeedsPong(1)
        );
    }

    #[test]
    fn an_empty_or_unknown_update_is_ignored_not_an_error() {
        let empty = SubscribeUpdate {
            filters: vec![],
            update_oneof: None,
            created_at: None,
        };
        assert_eq!(
            normalize(empty, Certainty::Confirmed).unwrap(),
            Decoded::Ignored
        );
    }

    #[test]
    fn malformed_field_lengths_are_errors_not_panics() {
        let mut update = account_update(3, 100, 1);
        if let Some(UpdateOneof::Account(account)) = update.update_oneof.as_mut()
            && let Some(info) = account.account.as_mut()
        {
            info.pubkey = vec![1, 2, 3];
        }
        assert!(matches!(
            normalize(update, Certainty::Confirmed),
            Err(IngestError::Decode(_))
        ));
    }

    // ------------------------------------------------------------------ dedup

    #[test]
    fn dedup_suppresses_a_repeated_transaction_but_allows_an_upgrade() {
        let mut dedup = Dedup::new(100);
        let first = IngestEvent::Transaction(TransactionView {
            signature: Signature::new([1; 64]),
            slot: Slot(10),
            index: 0,
            is_vote: false,
            failed: false,
            account_keys: vec![],
            instruction_count: 0,
            certainty: Certainty::Processed,
            transaction: None,
        });
        assert!(dedup.admit(&first));
        assert!(!dedup.admit(&first), "the same delivery must be suppressed");

        let upgraded = match first.clone() {
            IngestEvent::Transaction(mut view) => {
                view.certainty = Certainty::Confirmed;
                IngestEvent::Transaction(view)
            }
            other => other,
        };
        assert!(
            dedup.admit(&upgraded),
            "a higher certainty delivery is an upgrade"
        );
    }

    #[test]
    fn dedup_discards_stale_account_versions() {
        let mut dedup = Dedup::new(100);
        let build = |slot: u64, write_version: u64| {
            IngestEvent::Account(AccountUpdate {
                pubkey: key(1),
                owner: key(2),
                lamports: 0,
                data: Arc::from(Vec::new().into_boxed_slice()),
                slot: Slot(slot),
                write_version,
                executable: false,
                certainty: Certainty::Confirmed,
            })
        };
        assert!(dedup.admit(&build(10, 5)));
        assert!(!dedup.admit(&build(10, 5)));
        assert!(!dedup.admit(&build(10, 4)));
        assert!(!dedup.admit(&build(9, 99)));
        assert!(dedup.admit(&build(10, 6)));
        assert!(dedup.admit(&build(11, 0)));
    }

    #[test]
    fn dedup_suppresses_repeated_structural_events() {
        let mut dedup = Dedup::new(100);
        assert!(dedup.admit(&IngestEvent::Slot { slot: Slot(5) }));
        assert!(!dedup.admit(&IngestEvent::Slot { slot: Slot(5) }));
        let meta = IngestEvent::BlockMeta {
            slot: Slot(5),
            block_height: 1,
            blockhash: [0; 32],
        };
        assert!(
            dedup.admit(&meta),
            "block meta and slot for one slot are different events"
        );
        assert!(!dedup.admit(&meta));
    }

    #[test]
    fn the_dedup_window_bounds_memory_on_a_long_run() {
        let mut dedup = Dedup::new(10);
        for slot in 0..1_000u64 {
            dedup.admit(&IngestEvent::Slot { slot: Slot(slot) });
        }
        assert!(
            dedup.tracked() <= 12,
            "dedupe memory grew to {} entries; the window is not pruning",
            dedup.tracked()
        );
    }

    // ----------------------------------------------------------------- source

    /// A connector that hands out scripted streams, one per connect call.
    struct ScriptedConnector {
        scripts: Vec<Vec<Result<SubscribeUpdate, Status>>>,
        requests: Vec<SubscribeRequest>,
        pong_sinks: Vec<mpsc::Receiver<SubscribeRequest>>,
    }

    impl ScriptedConnector {
        fn new(scripts: Vec<Vec<Result<SubscribeUpdate, Status>>>) -> Self {
            Self {
                scripts,
                requests: Vec::new(),
                pong_sinks: Vec::new(),
            }
        }
    }

    impl Connector for ScriptedConnector {
        async fn connect(&mut self, request: SubscribeRequest) -> Result<Connection, IngestError> {
            self.requests.push(request);
            let script = if self.scripts.is_empty() {
                Vec::new()
            } else {
                self.scripts.remove(0)
            };
            let (tx, rx) = mpsc::channel(script.len().max(1));
            for item in script {
                let _ = tx.send(item).await;
            }
            drop(tx);
            let (pong_tx, pong_rx) = mpsc::channel(8);
            self.pong_sinks.push(pong_rx);
            Ok(Connection {
                stream: Box::pin(ReceiverStream::new(rx)),
                requests: pong_tx,
            })
        }
    }

    fn metrics() -> Arc<Metrics> {
        Arc::new(Metrics::new())
    }

    #[tokio::test]
    async fn events_flow_through_and_the_last_seen_slot_advances() {
        let script = vec![
            Ok(block_meta_update(100, 95)),
            Ok(account_update(1, 101, 0)),
        ];
        let mut source =
            YellowstoneSource::new(config(), ScriptedConnector::new(vec![script]), metrics());

        assert!(matches!(
            source.next().await.unwrap(),
            Some(IngestEvent::BlockMeta { .. })
        ));
        assert!(matches!(
            source.next().await.unwrap(),
            Some(IngestEvent::Account(_))
        ));
        assert_eq!(source.last_seen_slot(), Some(101));
    }

    #[tokio::test]
    async fn a_transport_error_reconnects_and_resubscribes_from_the_last_seen_slot() {
        // Acceptance criterion 2.
        let first = vec![
            Ok(account_update(1, 500, 0)),
            Err(Status::unavailable("connection reset")),
        ];
        let second = vec![Ok(account_update(2, 501, 0))];
        let mut source = YellowstoneSource::new(
            config(),
            ScriptedConnector::new(vec![first, second]),
            metrics(),
        );

        assert!(source.next().await.unwrap().is_some());
        assert!(source.next().await.unwrap().is_some());
        assert_eq!(source.reconnects(), 1);
        assert_eq!(
            source.current_request().from_slot,
            Some(501),
            "a resubscribe must replay from the last slot we saw"
        );
    }

    #[tokio::test]
    async fn events_replayed_after_a_reconnect_are_not_delivered_twice() {
        // Acceptance criterion 2: zero duplicates after dedupe, no gaps.
        let first = vec![
            Ok(transaction_update(1, 500, false)),
            Ok(transaction_update(2, 501, false)),
            Err(Status::unavailable("reset")),
        ];
        // The replay re-delivers 501 (as from_slot is inclusive) and adds 502.
        let second = vec![
            Ok(transaction_update(2, 501, false)),
            Ok(transaction_update(3, 502, false)),
        ];
        let shared = metrics();
        let mut source = YellowstoneSource::new(
            config(),
            ScriptedConnector::new(vec![first, second]),
            Arc::clone(&shared),
        );

        // The source reconnects whenever a stream ends, which is correct for a
        // live provider, so it is read for exactly the events the scripts
        // contain rather than drained to None.
        let mut signatures = Vec::new();
        for _ in 0..3 {
            match source
                .next()
                .await
                .expect("the scripted streams cover three events")
            {
                Some(IngestEvent::Transaction(view)) => signatures.push(view.signature),
                other => panic!("expected a transaction, got {other:?}"),
            }
        }

        assert_eq!(
            signatures.len(),
            3,
            "expected 3 distinct transactions, got {signatures:?}"
        );
        let unique: std::collections::HashSet<_> = signatures.iter().collect();
        assert_eq!(
            unique.len(),
            3,
            "a replayed transaction was delivered twice"
        );
        assert_eq!(
            shared.counter(Counter::DuplicateEvents),
            1,
            "the duplicate must be counted"
        );
    }

    #[tokio::test]
    async fn a_server_ping_is_answered_with_a_pong() {
        // Acceptance criterion 4, at protocol level.
        let script = vec![
            Ok(SubscribeUpdate {
                filters: vec![],
                update_oneof: Some(UpdateOneof::Ping(SubscribeUpdatePing {})),
                created_at: None,
            }),
            Ok(account_update(1, 100, 0)),
        ];
        let mut connector = ScriptedConnector::new(vec![script]);
        let mut source = YellowstoneSource::new(config(), connector, metrics());
        assert!(
            source.next().await.unwrap().is_some(),
            "the ping must not be surfaced as an event"
        );

        // Reach into the source's connector to observe what was sent back.
        connector = std::mem::replace(&mut source.connector, ScriptedConnector::new(vec![]));
        let pong = connector.pong_sinks[0]
            .try_recv()
            .expect("a pong must have been sent");
        assert_eq!(pong.ping.map(|p| p.id), Some(1));
    }

    #[tokio::test]
    async fn reconnects_are_capped_and_the_failure_is_reported() {
        let scripts = vec![
            vec![Err(Status::unavailable("1"))],
            vec![Err(Status::unavailable("2"))],
            vec![Err(Status::unavailable("3"))],
        ];
        let mut source =
            YellowstoneSource::new(config(), ScriptedConnector::new(scripts), metrics());
        let err = source
            .next()
            .await
            .expect_err("must give up rather than spin forever");
        assert!(matches!(err, IngestError::Transport(_)), "got {err:?}");
        assert_eq!(
            source.reconnects(),
            3,
            "two retries plus the one that exceeded the cap"
        );
    }

    #[tokio::test]
    async fn capabilities_reflect_the_configuration() {
        let source = YellowstoneSource::new(config(), ScriptedConnector::new(vec![]), metrics());
        let caps = source.capabilities();
        assert!(caps.account_updates);
        assert!(caps.block_meta);
        assert!(
            caps.failed_transactions,
            "own wallets are configured, so failures are delivered"
        );
        assert!(caps.replay_from_slot);
        assert_eq!(caps.ordering, Ordering::PerAccountVersioned);

        let no_own = YellowstoneConfig {
            own_wallets: vec![],
            ..config()
        };
        let source = YellowstoneSource::new(no_own, ScriptedConnector::new(vec![]), metrics());
        assert!(
            !source.capabilities().failed_transactions,
            "without an own-wallet filter, failures are not subscribed to"
        );
    }
}
