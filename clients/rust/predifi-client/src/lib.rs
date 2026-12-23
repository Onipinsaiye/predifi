//! Read-only asynchronous client for PrediFi's documented HTTP API.
//!
//! The client does not sign transactions, manage wallets, or store private
//! keys. Provide an API base URL (for example `http://localhost:3000`) and use
//! the typed query methods to read public market and portfolio data.

use futures_util::{SinkExt, Stream, StreamExt};
use reqwest::{header::RETRY_AFTER, StatusCode};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::HashSet,
    fmt,
    pin::Pin,
    str::FromStr,
    task::{Context, Poll},
    time::Duration,
};
use thiserror::Error;
use tokio::sync::mpsc;
use tokio_tungstenite::{
    connect_async,
    tungstenite::{
        client::IntoClientRequest,
        http::{header::AUTHORIZATION, HeaderValue},
        Message,
    },
};
use url::Url;

const API_PREFIX: &str = "api/v1/";

/// Stable, position-independent identifier for a market outcome.
///
/// Outcome identity is decoupled from the positional `outcome` index used by
/// legacy endpoints. The canonical encoding is a lowercase, hyphen-separated
/// slug (for example `"yes"`, `"no"`, or `"team-a"`). Two outcomes are the
/// same outcome if and only if their canonical encodings are equal.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct OutcomeId(String);

impl OutcomeId {
    /// Parse and canonicalize an outcome identifier.
    ///
    /// The input is trimmed, lowercased, and internal whitespace runs are
    /// collapsed into single hyphens. Empty identifiers are rejected.
    pub fn new(raw: impl AsRef<str>) -> Result<Self, OutcomeIdError> {
        let canonical = canonicalize_outcome_id(raw.as_ref());
        if canonical.is_empty() {
            return Err(OutcomeIdError::Empty);
        }
        Ok(Self(canonical))
    }

    /// Return the canonical string encoding.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for OutcomeId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl FromStr for OutcomeId {
    type Err = OutcomeIdError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        Self::new(raw)
    }
}

/// Errors produced while constructing an [`OutcomeId`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum OutcomeIdError {
    /// The identifier contained no non-whitespace characters.
    #[error("outcome identifier must not be empty")]
    Empty,
}

fn canonicalize_outcome_id(raw: &str) -> String {
    let mut canonical = String::with_capacity(raw.len());
    let mut pending_separator = false;
    for character in raw.trim().chars() {
        if character.is_whitespace() || character == '-' || character == '_' {
            pending_separator = !canonical.is_empty();
            continue;
        }
        if pending_separator {
            canonical.push('-');
            pending_separator = false;
        }
        for lowered in character.to_lowercase() {
            canonical.push(lowered);
        }
    }
    canonical
}

/// Client for the read-only PrediFi HTTP API.
#[derive(Clone, Debug)]
pub struct PredifiClient {
    http: reqwest::Client,
    base_url: Url,
}

/// Configuration for a typed WebSocket subscription.
#[derive(Debug, Clone)]
pub struct SubscriptionOptions {
    /// Optional wallet address filter.
    pub address: Option<String>,
    /// Optional market filter.
    pub pool_id: Option<u64>,
    /// Resume after this cursor. A later reconnect automatically resumes
    /// from the highest cursor delivered by the subscription.
    pub cursor: Option<u64>,
    /// Bearer token used for the WebSocket handshake.
    pub authorization_token: Option<String>,
    /// Maximum number of messages buffered for the caller.
    pub buffer_capacity: usize,
    /// Delay before reconnecting after a failed connection or disconnect.
    pub reconnect_delay: Duration,
}

impl Default for SubscriptionOptions {
    fn default() -> Self {
        Self {
            address: None,
            pool_id: None,
            cursor: None,
            authorization_token: None,
            buffer_capacity: 64,
            reconnect_delay: Duration::from_secs(1),
        }
    }
}

/// A typed event delivered by a subscription.
#[derive(Debug, Clone, PartialEq)]
pub struct SubscriptionEvent<T> {
    pub cursor: u64,
    pub payload: T,
}

/// A typed gap frame emitted by the backend.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct SubscriptionGap {
    pub code: SubscriptionGapCode,
    pub message: String,
    #[serde(default)]
    pub oldest_cursor: Option<u64>,
    #[serde(default)]
    pub latest_cursor: Option<u64>,
    #[serde(default)]
    pub next_cursor: Option<u64>,
    #[serde(default)]
    pub missed_count: Option<u64>,
}

/// Machine-readable reason for a subscription gap.
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum SubscriptionGapCode {
    CursorExpired,
    CursorAhead,
    ReplayTruncated,
    SlowClientLagged,
    #[serde(other)]
    Unknown,
}

/// A message received from a typed subscription.
#[derive(Debug, Clone, PartialEq)]
pub enum SubscriptionMessage<T> {
    Event(SubscriptionEvent<T>),
    Gap(SubscriptionGap),
}

/// A reconnecting, bounded typed WebSocket subscription.
pub struct Subscription<T> {
    receiver: mpsc::Receiver<Result<SubscriptionMessage<T>, ClientError>>,
    abort_handle: tokio::task::AbortHandle,
}

impl<T> Subscription<T> {
    /// Cancel the background connection task and close the stream.
    pub fn close(&mut self) {
        self.abort_handle.abort();
        self.receiver.close();
        while self.receiver.try_recv().is_ok() {}
    }
}

impl<T> Drop for Subscription<T> {
    fn drop(&mut self) {
        self.abort_handle.abort();
    }
}

impl<T> Stream for Subscription<T> {
    type Item = Result<SubscriptionMessage<T>, ClientError>;

    fn poll_next(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        Pin::new(&mut this.receiver).poll_recv(context)
    }
}

/// Backend timestamp, represented as Unix seconds or an RFC 3339 string.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum ApiTimestamp {
    UnixSeconds(i64),
    Rfc3339(String),
}

impl PredifiClient {
    /// Create a client for a backend base URL such as `http://localhost:3000`.
    pub fn new(base_url: impl AsRef<str>) -> Result<Self, ClientError> {
        let mut base_url =
            Url::parse(base_url.as_ref()).map_err(|error| ClientError::InvalidBaseUrl {
                message: error.to_string(),
            })?;
        if !matches!(base_url.scheme(), "http" | "https") {
            return Err(ClientError::InvalidBaseUrl {
                message: "URL scheme must be http or https".to_owned(),
            });
        }
        if base_url.query().is_some() || base_url.fragment().is_some() {
            return Err(ClientError::InvalidBaseUrl {
                message: "base URL cannot contain a query or fragment".to_owned(),
            });
        }

        let path = base_url.path().trim_end_matches('/');
        base_url.set_path(&format!("{path}/"));

        Ok(Self {
            http: reqwest::Client::new(),
            base_url,
        })
    }

    /// Open a reconnecting typed WebSocket subscription.
    ///
    /// The stream is bounded by `SubscriptionOptions::buffer_capacity`.
    /// Dropping or closing the subscription cancels the background task.
    pub fn subscribe<T>(&self, options: SubscriptionOptions) -> Subscription<T>
    where
        T: DeserializeOwned + Send + 'static,
    {
        let mut url = self.api_url("ws");
        let scheme = if url.scheme() == "https" { "wss" } else { "ws" };
        url.set_scheme(scheme)
            .expect("validated HTTP base URL accepts a WebSocket scheme");

        let capacity = options.buffer_capacity.max(1);
        let (sender, receiver) = mpsc::channel(capacity);
        let task = tokio::spawn(run_subscription(url, options, sender));
        Subscription {
            receiver,
            abort_handle: task.abort_handle(),
        }
    }

    /// Fetch API version lifecycle information.
    pub async fn api_index(&self) -> Result<ApiIndex, ClientError> {
        self.get(self.api_url(""), &()).await
    }

    /// Fetch backend health and dependency status.
    pub async fn health(&self) -> Result<HealthResponse, ClientError> {
        self.get(self.api_url("health"), &()).await
    }

    /// Fetch the legacy root health endpoint.
    pub async fn root_health(&self) -> Result<HealthResponse, ClientError> {
        let url = self
            .base_url
            .join("health")
            .map_err(|error| ClientError::InvalidBaseUrl {
                message: error.to_string(),
            })?;
        self.get(url, &()).await
    }

    /// Fetch a paginated, optionally filtered list of markets.
    pub async fn list_pools(&self, query: &PoolQuery) -> Result<PoolList, ClientError> {
        self.get(self.api_url("pools"), query).await
    }

    /// Fetch a market and its outcome odds.
    pub async fn get_pool(&self, pool_id: i64) -> Result<PoolWithOdds, ClientError> {
        self.get(self.api_url(&format!("pools/{pool_id}")), &()).await
    }

    /// Fetch a deterministic, read-only quote for a market.
    pub async fn pool_quote(
        &self,
        pool_id: i64,
        amount: i64,
        outcome: u32,
    ) -> Result<PoolQuote, ClientError> {
        let mut url = self.api_url(&format!("pools/{pool_id}/quote"));
        url.query_pairs_mut()
            .append_pair("amount", &amount.to_string())
            .append_pair("outcome", &outcome.to_string());
        self.get_url(url).await
    }

    /// Fetch a market and its outcome odds, addressing outcomes by stable id.
    pub async fn get_pool_by_outcome(
        &self,
        pool_id: i64,
        outcome_id: &OutcomeId,
    ) -> Result<PoolWithOdds, ClientError> {
        let mut url = self.api_url(&format!("pools/{pool_id}"));
        url.query_pairs_mut()
            .append_pair("outcome_id", outcome_id.as_str());
        self.get_url(url).await
    }

    /// Fetch the claim deadline and residual-funds disposition for a market.
    pub async fn claim_deadline(&self, pool_id: i64) -> Result<ClaimDeadline, ClientError> {
        self.get(self.api_url(&format!("pools/{pool_id}/claim-deadline")), &())
            .await
    }

    /// Fetch the residual (unclaimed) funds sweep status for a market.
    pub async fn residual_sweep(&self, pool_id: i64) -> Result<ResidualSweep, ClientError> {
        self.get(self.api_url(&format!("pools/{pool_id}/residual-sweep")), &())
            .await
    }

    /// Fetch the emergency-cancellation compensation breakdown for a market.
    pub async fn emergency_cancellation(
        &self,
        pool_id: i64,
    ) -> Result<EmergencyCancellation, ClientError> {
        self.get(
            self.api_url(&format!("pools/{pool_id}/emergency-cancellation")),
            &(),
        )
        .await
    }

    /// Fetch the published contract capability registry.
    pub async fn capability_registry(&self) -> Result<CapabilityRegistry, ClientError> {
        self.get(self.api_url("capabilities"), &()).await
    }

    /// Fetch the capability registry and verify it matches the expected
    /// release artifact.
    ///
    /// Returns [`ClientError::CapabilityMismatch`] when the deployed code does
    /// not match the expected version, artifact digest, or required features.
    pub async fn verify_capabilities(
        &self,
        expected: &CapabilityExpectation,
    ) -> Result<CapabilityRegistry, ClientError> {
        let registry = self.capability_registry().await?;
        registry.verify(expected)?;
        Ok(registry)
    }

    /// Fetch protocol-wide aggregate statistics.
    pub async fn stats(&self, query: &StatsQuery) -> Result<ProtocolStats, ClientError> {
        self.get(self.api_url("stats"), query).await
    }

    /// Fetch the protocol fee configuration.
    pub async fn fees(&self) -> Result<FeeInfo, ClientError> {
        self.get(self.api_url("fees"), &()).await
    }

    /// Fetch the latest cached asset prices.
    pub async fn prices(&self) -> Result<PricesResponse, ClientError> {
        self.get(self.api_url("prices"), &()).await
    }

    /// Fetch the protocol leaderboard.
    pub async fn leaderboard(
        &self,
        query: &LeaderboardQuery,
    ) -> Result<LeaderboardResponse, ClientError> {
        self.get(self.api_url("leaderboard"), query).await
    }

    /// Fetch one cursor-paginated page of predictions for a market.
    ///
    /// Pass the returned `next_cursor` back as `after` to fetch the next page.
    pub async fn market_predictions_page(
        &self,
        market_id: i64,
        after: Option<&str>,
        limit: Option<u32>,
    ) -> Result<MarketPredictionsPage, ClientError> {
        self.market_predictions_page_for_outcome(market_id, None, after, limit)
            .await
    }

    /// Fetch one cursor-paginated page of predictions for a market, optionally
    /// filtered to a stable outcome identifier.
    pub async fn market_predictions_page_for_outcome(
        &self,
        market_id: i64,
        outcome_id: Option<&OutcomeId>,
        after: Option<&str>,
        limit: Option<u32>,
    ) -> Result<MarketPredictionsPage, ClientError> {
        let mut url = self.api_url(&format!("markets/{market_id}/predictions"));
        url.query_pairs_mut()
            .append_pair("limit", &limit.unwrap_or(20).to_string());
        if let Some(outcome_id) = outcome_id {
            url.query_pairs_mut()
                .append_pair("outcome_id", outcome_id.as_str());
        }
        if let Some(cursor) = after {
            url.query_pairs_mut().append_pair("after", cursor);
        }
        self.get_url(url).await
    }

    /// Fetch every cursor-paginated prediction for a market.
    ///
    /// A repeated cursor is treated as an API pagination error rather than
    /// looping indefinitely.
    pub async fn market_predictions(
        &self,
        market_id: i64,
        page_size: Option<u32>,
    ) -> Result<Vec<MarketPrediction>, ClientError> {
        self.market_predictions_for_outcome(market_id, None, page_size)
            .await
    }

    /// Fetch every cursor-paginated prediction for a market, optionally
    /// filtered to a stable outcome identifier.
    pub async fn market_predictions_for_outcome(
        &self,
        market_id: i64,
        outcome_id: Option<&OutcomeId>,
        page_size: Option<u32>,
    ) -> Result<Vec<MarketPrediction>, ClientError> {
        let mut predictions = Vec::new();
        let mut after: Option<String> = None;
        let mut seen_cursors = HashSet::new();

        loop {
            let page = self
                .market_predictions_page_for_outcome(
                    market_id,
                    outcome_id,
                    after.as_deref(),
                    page_size,
                )
                .await?;
            predictions.extend(page.predictions);
            match page.next_cursor {
                Some(cursor) if seen_cursors.insert(cursor.clone()) => after = Some(cursor),
                Some(cursor) => return Err(ClientError::Pagination { cursor }),
                None => return Ok(predictions),
            }
        }
    }

    /// Fetch a user's paginated prediction history.
    pub async fn user_history(
        &self,
        address: &str,
        query: &PaginationQuery,
    ) -> Result<PredictionHistory, ClientError> {
        self.get_address("users", address, "history", query).await
    }

    /// Fetch a user's predictions enriched with current market state.
    pub async fn user_predictions(
        &self,
        address: &str,
        query: &PaginationQuery,
    ) -> Result<UserPredictions, ClientError> {
        self.get_address("users", address, "predictions", query)
            .await
    }

    /// Fetch a user's profile aggregates.
    pub async fn user_profile(&self, address: &str) -> Result<UserProfile, ClientError> {
        self.get_address("users", address, "profile", &()).await
    }

    /// Fetch a user's saved interest tags.
    pub async fn user_interests(&self, address: &str) -> Result<UserInterests, ClientError> {
        self.get_address("users", address, "interests", &()).await
    }

    /// Fetch referral earnings for an address.
    pub async fn referrals(&self, address: &str) -> Result<ReferralEarnings, ClientError> {
        self.get_address("referrals", address, "", &()).await
    }

    /// Fetch per-pool referral earnings from the user referral endpoint.
    pub async fn user_referrals(&self, address: &str) -> Result<ReferralEarnings, ClientError> {
        self.get_address("users", address, "referrals", &()).await
    }

    /// Fetch a creator's published statistics.
    pub async fn creator_stats(&self, address: &str) -> Result<CreatorStats, ClientError> {
        let mut url = self.api_url("creators/");
        url.path_segments_mut()
            .map_err(|_| ClientError::InvalidBaseUrl {
                message: "base URL cannot be used to construct a path".to_owned(),
            })?
            .pop_if_empty()
            .push(address)
            .push("stats");
        self.get_url(url).await
    }

    /// Fetch tags associated with a market.
    pub async fn pool_tags(&self, pool_id: i64) -> Result<Value, ClientError> {
        self.get(self.api_url(&format!("pools/{pool_id}/tags")), &())
            .await
    }

    /// Fetch the available market tags.
    pub async fn tags(&self) -> Result<Value, ClientError> {
        self.get(self.api_url("tags"), &()).await
    }

    /// Fetch a per-market leaderboard.
    pub async fn pool_leaderboard(
        &self,
        pool_id: i64,
        query: &LeaderboardQuery,
    ) -> Result<Value, ClientError> {
        self.get(
            self.api_url(&format!("pools/{pool_id}/leaderboard")),
            query,
        )
        .await
    }

    /// Fetch referral estimate data returned by the backend.
    pub async fn referral_estimate(&self, address: &str) -> Result<Value, ClientError> {
        self.get_address("referrals", address, "estimate", &()).await
    }

    /// Fetch notifications for an address.
    ///
    /// Notifications use a flexible payload schema in the published API, so
    /// the response data is returned as JSON while preserving the success
    /// envelope handling used by the typed methods.
    pub async fn notifications(
        &self,
        address: &str,
        query: &NotificationQuery,
    ) -> Result<Value, ClientError> {
        self.get_address("notifications", address, "", query).await
    }

    fn api_url(&self, path: &str) -> Url {
        self.base_url
            .join(&format!("{API_PREFIX}{path}"))
            .expect("validated base URL accepts relative API paths")
    }

    async fn get<T, Q>(&self, url: Url, query: &Q) -> Result<T, ClientError>
    where
        T: DeserializeOwned,
        Q: Serialize + ?Sized,
    {
        let response = self.http.get(url).query(query).send().await?;
        self.decode_response(response).await
    }

    async fn get_url<T>(&self, url: Url) -> Result<T, ClientError>
    where
        T: DeserializeOwned,
    {
        let response = self.http.get(url).send().await?;
        self.decode_response(response).await
    }

    async fn get_address<T, Q>(
        &self,
        collection: &str,
        address: &str,
        suffix: &str,
        query: &Q,
    ) -> Result<T, ClientError>
    where
        T: DeserializeOwned,
        Q: Serialize + ?Sized,
    {
        let mut url = self.api_url(&format!("{collection}/"));
        {
            let mut segments = url
                .path_segments_mut()
                .map_err(|_| ClientError::InvalidBaseUrl {
                    message: "base URL cannot be used to construct a path".to_owned(),
                })?;
            segments.pop_if_empty().push(address);
            if !suffix.is_empty() {
                segments.push(suffix);
            }
        }
        self.get(url, query).await
    }

    async fn decode_response<T>(&self, response: reqwest::Response) -> Result<T, ClientError>
    where
        T: DeserializeOwned,
    {
        let status = response.status();
        let retry_after = response
            .headers()
            .get(RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok())
            .map(Duration::from_secs);
        let body = response.text().await?;

        if !status.is_success() {
            let error = parse_api_error(&body);
            return Err(match status {
                StatusCode::UNAUTHORIZED => ClientError::Unauthorized { error },
                StatusCode::NOT_FOUND => ClientError::NotFound { error },
                StatusCode::TOO_MANY_REQUESTS => {
                    ClientError::RateLimited { error, retry_after }
                }
                status if status.is_server_error() => ClientError::Server { status, error },
                status => ClientError::Api { status, error },
            });
        }

        let value: Value = serde_json::from_str(&body)?;
        if value.get("status").and_then(Value::as_str) == Some("error") {
            let error = parse_api_error(&body);
            return Err(ClientError::Api { status, error });
        }

        let payload = if value.get("status").and_then(Value::as_str) == Some("success") {
            value.get("data").cloned().unwrap_or(value)
        } else {
            value
        };
        Ok(serde_json::from_value(payload)?)
    }
}

async fn run_subscription<T>(
    url: Url,
    options: SubscriptionOptions,
    sender: mpsc::Sender<Result<SubscriptionMessage<T>, ClientError>>,
) where
    T: DeserializeOwned + Send + 'static,
{
    let SubscriptionOptions {
        address,
        pool_id,
        cursor,
        authorization_token,
        buffer_capacity: _,
        reconnect_delay,
    } = options;
    let mut resume_cursor = cursor;
    let mut should_resume = cursor.is_some();

    loop {
        let mut connection_url = url.clone();
        {
            let mut query = connection_url.query_pairs_mut();
            query.clear();
            if let Some(address) = address.as_deref() {
                query.append_pair("address", address);
            }
            if let Some(pool_id) = pool_id {
                query.append_pair("pool_id", &pool_id.to_string());
            }
            if should_resume {
                query.append_pair("cursor", &resume_cursor.unwrap_or_default().to_string());
            }
        }

        let request = connection_url.as_str().into_client_request();
        let request = match request {
            Ok(mut request) => {
                if let Some(token) = authorization_token.as_deref() {
                    let value =
                        HeaderValue::from_str(&format!("Bearer {token}")).map_err(|error| {
                            ClientError::SubscriptionDecode {
                                message: error.to_string(),
                            }
                        });
                    match value {
                        Ok(value) => {
                            request.headers_mut().insert(AUTHORIZATION, value);
                            Ok(request)
                        }
                        Err(error) => Err(error),
                    }
                } else {
                    Ok(request)
                }
            }
            Err(error) => Err(ClientError::WebSocket(error)),
        };

        let connection = match request {
            Ok(request) => connect_async(request).await,
            Err(error) => {
                let _ = sender.send(Err(error)).await;
                return;
            }
        };

        match connection {
            Ok((mut stream, _)) => loop {
                match stream.next().await {
                    Some(Ok(Message::Text(text))) => {
                        match decode_subscription_message::<T>(&text) {
                            Ok(SubscriptionMessage::Event(event)) => {
                                if resume_cursor.is_some_and(|cursor| event.cursor <= cursor) {
                                    continue;
                                }
                                resume_cursor = Some(event.cursor);
                                should_resume = true;
                                if sender
                                    .send(Ok(SubscriptionMessage::Event(event)))
                                    .await
                                    .is_err()
                                {
                                    return;
                                }
                            }
                            Ok(message) => {
                                if sender.send(Ok(message)).await.is_err() {
                                    return;
                                }
                            }
                            Err(error) => {
                                if sender.send(Err(error)).await.is_err() {
                                    return;
                                }
                            }
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        if stream.send(Message::Pong(payload)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Ok(_)) => {}
                    Some(Err(error)) => {
                        let _ = sender.send(Err(ClientError::WebSocket(error))).await;
                        break;
                    }
                }
            },
            Err(error) => {
                if sender
                    .send(Err(ClientError::WebSocket(error)))
                    .await
                    .is_err()
                {
                    return;
                }
            }
        }

        if sender.is_closed() {
            return;
        }
        tokio::time::sleep(reconnect_delay).await;
    }
}

fn decode_subscription_message<T>(text: &str) -> Result<SubscriptionMessage<T>, ClientError>
where
    T: DeserializeOwned,
{
    let value: Value = serde_json::from_str(text)?;
    if value.get("type").and_then(Value::as_str) == Some("gap") {
        let gap = serde_json::from_value(value)?;
        return Ok(SubscriptionMessage::Gap(gap));
    }

    let cursor = value.get("cursor").and_then(Value::as_u64).ok_or_else(|| {
        ClientError::SubscriptionDecode {
            message: "event frame is missing a cursor".to_owned(),
        }
    })?;
    let payload = serde_json::from_value(value)?;
    Ok(SubscriptionMessage::Event(SubscriptionEvent {
        cursor,
        payload,
    }))
}

fn parse_api_error(body: &str) -> ApiError {
    let value = match serde_json::from_str::<Value>(body) {
        Ok(value) => value,
        Err(_) => {
            return ApiError {
                code: None,
                message: if body.trim().is_empty() {
                    "HTTP request failed".to_owned()
                } else {
                    body.to_owned()
                },
                request_id: None,
                retryable: None,
                details: None,
            }
        }
    };
    let error = value.get("error").unwrap_or(&value);
    ApiError {
        code: error.get("code").and_then(Value::as_str).map(str::to_owned),
        message: error
            .get("message")
            .and_then(Value::as_str)
            .or_else(|| error.as_str())
            .unwrap_or("HTTP request failed")
            .to_owned(),
        request_id: error
            .get("request_id")
            .and_then(Value::as_str)
            .map(str::to_owned),
        retryable: error.get("retryable").and_then(Value::as_bool),
        details: error.get("details").cloned(),
    }
}

/// Errors returned by the client or PrediFi API.
#[derive(Debug, Error)]
pub enum ClientError {
    /// The HTTP request could not be completed.
    #[error("HTTP transport error: {0}")]
    Transport(#[from] reqwest::Error),
    /// A successful response did not match the expected JSON type.
    #[error("invalid API response: {0}")]
    Decode(#[from] serde_json::Error),
    /// The configured URL is invalid or cannot be used by the client.
    #[error("invalid base URL: {message}")]
    InvalidBaseUrl { message: String },
    /// The API rejected the request because it was unauthenticated.
    #[error("unauthorized: {error}")]
    Unauthorized { error: ApiError },
    /// The requested resource does not exist.
    #[error("not found: {error}")]
    NotFound { error: ApiError },
    /// The caller exceeded an API rate limit.
    #[error("rate limited: {error}")]
    RateLimited {
        error: ApiError,
        retry_after: Option<Duration>,
    },
    /// The server returned a 5xx response.
    #[error("server error ({status}): {error}")]
    Server { status: StatusCode, error: ApiError },
    /// The API returned another non-success status.
    #[error("API error ({status}): {error}")]
    Api { status: StatusCode, error: ApiError },
    /// The server returned a cursor already seen in the same pagination run.
    #[error("market predictions pagination repeated cursor {cursor}")]
    Pagination { cursor: String },
    /// The deployed contract capability registry does not match the expected
    /// release artifact.
    #[error("capability registry mismatch: {reason}")]
    CapabilityMismatch { reason: String },
    /// A WebSocket connection or stream operation failed.
    #[error("WebSocket error: {0}")]
    WebSocket(#[from] tokio_tungstenite::tungstenite::Error),
    /// A subscription frame did not match the expected wire format.
    #[error("invalid subscription frame: {message}")]
    SubscriptionDecode { message: String },
}

/// Structured API error details.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct ApiError {
    /// Stable machine-readable error code, when provided by the API.
    pub code: Option<String>,
    /// Safe API error message or raw response body for non-JSON errors.
    pub message: String,
    /// Server request identifier, when provided.
    pub request_id: Option<String>,
    /// Whether retrying unchanged may succeed.
    pub retryable: Option<bool>,
    /// Field-level validation details, when returned by the API.
    pub details: Option<Value>,
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (&self.code, &self.request_id) {
            (Some(code), Some(request_id)) => {
                write!(formatter, "{code}: {} (request {request_id})", self.message)
            }
            (Some(code), None) => write!(formatter, "{code}: {}", self.message),
            (None, _) => formatter.write_str(&self.message),
        }
    }
}

/// API version lifecycle document.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct ApiIndex {
    pub name: String,
    pub version: String,
    pub status: String,
    #[serde(default)]
    pub versions: Vec<ApiVersion>,
    #[serde(default)]
    pub deprecated_routes: Vec<Value>,
    pub deprecation_policy: Option<String>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct ApiVersion {
    pub version: String,
    pub status: String,
    pub deprecated_at: Option<String>,
    pub sunset_at: Option<String>,
    pub successor: Option<String>,
}

/// Backend health and dependency status.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct HealthResponse {
    pub status: String,
    pub version: Option<String>,
    pub service: Option<String>,
    pub dependencies: Option<Value>,
    pub errors: Option<Value>,
}

/// Pool filters and offset pagination.
#[derive(Debug, Clone, Default, Serialize)]
pub struct PoolQuery {
    pub sort_by: Option<String>,
    pub category: Option<String>,
    pub status: Option<String>,
    pub creator: Option<String>,
    pub tags: Option<String>,
    pub tag: Option<String>,
    pub end_time_min: Option<String>,
    pub end_time_max: Option<String>,
    pub from_time: Option<String>,
    pub to_time: Option<String>,
    pub outcome: Option<String>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
}

/// One market summary.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Pool {
    pub pool_id: i64,
    pub name: String,
    pub category: String,
    pub total_stake: i64,
    pub end_time: ApiTimestamp,
    pub created_at: String,
    pub state: String,
    pub creator: String,
    pub token: Option<String>,
    pub result: Option<String>,
    pub tags: Option<Vec<String>>,
}

/// A page of market summaries.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PoolList {
    pub pools: Vec<Pool>,
    pub total: i64,
    pub limit: i64,
    pub offset: i64,
    pub status: String,
    pub category: Option<String>,
    pub sort_by: String,
}

/// Stake and implied odds for one outcome.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OutcomeOdds {
    pub outcome: i32,
    /// Stable semantic identifier for the outcome, when published by the API.
    pub outcome_id: Option<OutcomeId>,
    pub stake: i64,
    pub odds: f64,
}

/// Claim deadline and unclaimed-funds disposition for a market.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct ClaimDeadline {
    pub pool_id: i64,
    /// Unix timestamp (seconds) after which claims are no longer accepted.
    pub claim_deadline: ApiTimestamp,
    /// Whether governance has approved an outage extension.
    pub extended: bool,
    /// Optional extended deadline after an approved outage.
    pub extended_deadline: Option<ApiTimestamp>,
    /// Disposition applied to residual unclaimed funds.
    pub residual_disposition: String,
}

/// Residual (unclaimed) funds sweep status for a market.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct ResidualSweep {
    pub pool_id: i64,
    pub swept: bool,
    pub swept_at: Option<ApiTimestamp>,
    pub residual_amount: i64,
    pub recipient: Option<String>,
}

/// Compensation breakdown for an emergency cancellation.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct EmergencyCancellation {
    pub pool_id: i64,
    pub cancelled_at: ApiTimestamp,
    pub refunds: Vec<CompensationEntry>,
    pub fees: Vec<CompensationEntry>,
    pub referrals: Vec<CompensationEntry>,
    /// Conservation check: total refunds + fees + referrals must equal escrow.
    pub escrow_total: i64,
}

/// One participant's compensation entry.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct CompensationEntry {
    pub address: String,
    pub amount: i64,
}

/// Versioned contract capability registry published for integrations.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct CapabilityRegistry {
    pub version: String,
    pub artifact_digest: String,
    pub entry_points: Vec<String>,
    pub limits: CapabilityLimits,
    pub optional_features: Vec<String>,
}

/// Numeric limits advertised by the capability registry.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct CapabilityLimits {
    pub max_outcomes: u32,
    pub max_claim_delay_secs: u64,
}

/// Expected release artifact used to verify a deployed capability registry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapabilityExpectation {
    pub version: String,
    pub artifact_digest: String,
    pub required_features: Vec<String>,
}

impl CapabilityRegistry {
    /// Verify the registry matches the expected release artifact.
    pub fn verify(&self, expected: &CapabilityExpectation) -> Result<(), ClientError> {
        if self.version != expected.version {
            return Err(ClientError::CapabilityMismatch {
                reason: format!(
                    "expected version {}, deployed {}",
                    expected.version, self.version
                ),
            });
        }
        if self.artifact_digest != expected.artifact_digest {
            return Err(ClientError::CapabilityMismatch {
                reason: format!(
                    "expected artifact digest {}, deployed {}",
                    expected.artifact_digest, self.artifact_digest
                ),
            });
        }
        for feature in &expected.required_features {
            if !self.optional_features.contains(feature) {
                return Err(ClientError::CapabilityMismatch {
                    reason: format!("required feature {feature} is not advertised"),
                });
            }
        }
        Ok(())
    }
}

/// Full market details with outcome odds.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PoolWithOdds {
    #[serde(flatten)]
    pub pool: Pool,
    pub odds: Vec<OutcomeOdds>,
}

/// Read-only quote for a market.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PoolQuote {
    pub pool_id: i64,
    pub outcome: u32,
    pub outcome_id: String,
    pub input_units: i64,
    pub output_estimate: i64,
    pub price_impact_bps: u32,
    pub fee: i64,
    pub quote_timestamp: i64,
}

/// Optional protocol statistics filters.
#[derive(Debug, Clone, Default, Serialize)]
pub struct StatsQuery {
    pub category: Option<String>,
    pub status: Option<String>,
}

/// Protocol-wide aggregate statistics.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct ProtocolStats {
    pub total_value_locked: i64,
    pub total_bets: i64,
    pub total_pools: i64,
}

/// Protocol fee configuration, in basis points.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct FeeInfo {
    pub treasury_fee_bps: u32,
    pub referral_fee_bps: u32,
}

/// Cached prices payload.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct PricesResponse {
    pub prices: Value,
    pub timestamp: Option<String>,
}

/// Pagination and ranking options for leaderboards.
#[derive(Debug, Clone, Default, Serialize)]
pub struct LeaderboardQuery {
    pub rank_by: Option<String>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    pub period: Option<String>,
}

/// One leaderboard row; fields depend on the selected ranking.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct LeaderboardEntry {
    pub user_address: String,
    pub rank: i64,
    pub total_volume: Option<i64>,
    pub prediction_count: Option<i64>,
    pub total_winnings: Option<i64>,
    pub winning_predictions: Option<i64>,
    pub total_predictions: Option<i64>,
    pub win_rate: Option<f64>,
}

/// Leaderboard response.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct LeaderboardResponse {
    pub leaderboard: Vec<LeaderboardEntry>,
    pub rank_by: String,
    pub limit: i64,
    pub offset: i64,
    pub period: Option<String>,
}

/// Offset pagination for user history and predictions.
#[derive(Debug, Clone, Default, Serialize)]
pub struct PaginationQuery {
    pub limit: Option<u32>,
    pub offset: Option<u32>,
}

/// One historical prediction.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct Prediction {
    pub pool_id: i64,
    pub pool_name: String,
    pub pool_result: Option<String>,
    pub outcome: i32,
    /// Stable semantic identifier for the outcome, when published by the API.
    pub outcome_id: Option<OutcomeId>,
    pub amount: i64,
    pub created_at: String,
}

/// A user's prediction history page.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct PredictionHistory {
    pub address: String,
    pub predictions: Vec<Prediction>,
    pub limit: i64,
    pub offset: i64,
}

/// One prediction enriched with current market state.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct UserPrediction {
    pub prediction_id: i64,
    pub pool_id: i64,
    pub pool_name: String,
    pub pool_category: String,
    pub pool_state: String,
    pub pool_total_stake: i64,
    pub pool_result: Option<String>,
    pub user_outcome: i32,
    /// Stable semantic identifier for the user's outcome, when published.
    pub user_outcome_id: Option<OutcomeId>,
    pub user_amount: i64,
    pub is_winning_outcome: Option<bool>,
}

/// A user's enhanced prediction page.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct UserPredictions {
    pub address: String,
    pub predictions: Vec<UserPrediction>,
    pub limit: i64,
    pub offset: i64,
    pub total_predictions: i64,
}

/// A prediction in a market's cursor-paginated result.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MarketPrediction {
    pub id: i64,
    pub pool_id: i64,
    pub user_address: String,
    pub outcome: i32,
    /// Stable semantic identifier for the outcome, when published by the API.
    pub outcome_id: Option<OutcomeId>,
    pub amount: i64,
    pub created_at: String,
}

/// Cursor-paginated market prediction page.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MarketPredictionsPage {
    pub market_id: i64,
    pub predictions: Vec<MarketPrediction>,
    pub limit: i64,
    pub next_cursor: Option<String>,
    pub total: Option<i64>,
}

/// User aggregate portfolio statistics.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct UserProfile {
    pub total_predictions: i64,
    pub wins: i64,
    pub losses: i64,
    pub pending: i64,
    pub win_rate: f64,
    pub total_staked: i64,
    pub total_earnings: i64,
    pub active_positions: i64,
}

/// A user's saved interest tags.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct UserInterests {
    pub address: String,
    pub interests: Vec<String>,
}

/// Per-pool referral earnings.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct ReferralEarning {
    pub pool_id: i64,
    pub pool_name: String,
    pub total_earned: i64,
    pub referral_count: i64,
}

/// Referral earnings summary.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct ReferralEarnings {
    pub referrer: String,
    pub total_earned: i64,
    pub pools: Vec<ReferralEarning>,
}

/// Aggregate creator statistics.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct CreatorStats {
    pub creator: String,
    pub pools_created: i64,
    pub pools_reward_eligible: i64,
    pub total_volume: i64,
}

/// Notification list filters.
#[derive(Debug, Clone, Default, Serialize)]
pub struct NotificationQuery {
    pub unread_only: Option<bool>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        extract::{
            ws::{Message as AxumMessage, WebSocketUpgrade},
            Query, State,
        },
        http::StatusCode,
        response::IntoResponse,
        routing::get,
        Json, Router,
    };
    use futures_util::StreamExt;
    use std::{
        net::SocketAddr,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        },
    };

    #[derive(Debug, Deserialize, PartialEq)]
    struct SubscriptionTestEvent {
        cursor: u64,
        pool_id: u64,
    }

    async fn prediction_page(
        Query(query): Query<std::collections::HashMap<String, String>>,
    ) -> impl IntoResponse {
        let after = query.get("after").map(String::as_str);
        let (id, next_cursor) = match after {
            None => (1, Some("opaque-cursor".to_owned())),
            Some("opaque-cursor") => (2, None),
            Some(_) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({"error":"bad cursor"})),
                )
            }
        };
        (
            StatusCode::OK,
            Json(serde_json::json!({
                "status": "success",
                "data": {
                    "market_id": 8,
                    "predictions": [{
                        "id": id,
                        "pool_id": 8,
                        "user_address": "GUSER",
                        "outcome": 1,
                        "amount": 100,
                        "created_at": "2026-01-01T00:00:00Z"
                    }],
                    "limit": 1,
                    "next_cursor": next_cursor
                }
            })),
        )
    }

    async fn rate_limited() -> impl IntoResponse {
        (
            StatusCode::TOO_MANY_REQUESTS,
            [("retry-after", "7")],
            Json(serde_json::json!({
                "status": "error",
                "error": {
                    "version": 1,
                    "code": "RATE_LIMITED",
                    "message": "slow down",
                    "request_id": "request-1",
                    "retryable": true
                }
            })),
        )
    }

    async fn repeated_cursor_page() -> impl IntoResponse {
        Json(serde_json::json!({
            "status": "success",
            "data": {
                "market_id": 9,
                "predictions": [],
                "limit": 1,
                "next_cursor": "repeated-cursor"
            }
        }))
    }

    async fn pool_list() -> impl IntoResponse {
        Json(serde_json::json!({
            "pools": [{
                "pool_id": 1,
                "name": "Market",
                "category": "Crypto",
                "total_stake": 22,
                "end_time": "2026-01-02T03:04:05Z",
                "created_at": "2026-01-01T03:04:05Z",
                "state": "active",
                "creator": "GCREATOR",
                "result": null,
                "tags": ["btc"]
            }],
            "total": 1,
            "limit": 20,
            "offset": 0,
            "status": "active",
            "category": null,
            "sort_by": "new"
        }))
    }

    async fn capability_registry() -> impl IntoResponse {
        Json(serde_json::json!({
            "status": "success",
            "data": {
                "version": "1.2.0",
                "artifact_digest": "sha256:abc123",
                "entry_points": ["place_prediction", "claim"],
                "limits": {
                    "max_outcomes": 8,
                    "max_claim_delay_secs": 2592000
                },
                "optional_features": ["outcome_ids", "emergency_cancellation"]
            }
        }))
    }

    async fn subscription_ws(
        ws: WebSocketUpgrade,
        Query(query): Query<std::collections::HashMap<String, String>>,
        State(connections): State<Arc<AtomicUsize>>,
    ) -> impl IntoResponse {
        let connection = connections.fetch_add(1, Ordering::SeqCst) + 1;
        ws.on_upgrade(move |mut socket| async move {
            if connection == 1 {
                socket
                    .send(AxumMessage::Text(
                        r#"{"type":"prediction_placed","cursor":1,"pool_id":7}"#.to_owned(),
                    ))
                    .await
                    .expect("send first event");
                socket
                    .send(AxumMessage::Close(None))
                    .await
                    .expect("close first connection");
                return;
            }

            assert_eq!(query.get("cursor").map(String::as_str), Some("1"));
            socket
                .send(AxumMessage::Text(
                    r#"{"type":"prediction_placed","cursor":1,"pool_id":7}"#.to_owned(),
                ))
                .await
                .expect("send duplicate event");
            socket
                .send(AxumMessage::Text(
                    r#"{"type":"prediction_placed","cursor":2,"pool_id":7}"#.to_owned(),
                ))
                .await
                .expect("send resumed event");
            socket
                .send(AxumMessage::Close(None))
                .await
                .expect("close resumed connection");
        })
    }

    async fn start_server() -> (SocketAddr, tokio::task::JoinHandle<()>) {
        let app = Router::new()
            .route("/api/v1/markets/8/predictions", get(prediction_page))
            .route(
                "/api/v1/markets/9/predictions",
                get(repeated_cursor_page),
            )
            .route("/api/v1/pools", get(pool_list))
            .route("/api/v1/capabilities", get(capability_registry))
            .route("/api/v1/fees", get(rate_limited));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind local test backend");
        let address = listener.local_addr().expect("local address");
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve test API");
        });
        (address, task)
    }

    async fn start_subscription_server(
    ) -> (SocketAddr, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
        let connections = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route("/api/v1/ws", get(subscription_ws))
            .with_state(connections.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind local WebSocket backend");
        let address = listener.local_addr().expect("local address");
        let task = tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("serve test WebSocket API");
        });
        (address, connections, task)
    }

    #[tokio::test]
    async fn follows_opaque_market_cursors_against_local_backend() {
        let (address, server) = start_server().await;
        let client = PredifiClient::new(format!("http://{address}")).expect("client");

        let predictions = client
            .market_predictions(8, Some(1))
            .await
            .expect("all market predictions");

        assert_eq!(
            predictions
                .iter()
                .map(|prediction| prediction.id)
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
        server.abort();
    }

    #[tokio::test]
    async fn deserializes_direct_pool_list_from_local_backend() {
        let (address, server) = start_server().await;
        let client = PredifiClient::new(format!("http://{address}")).expect("client");

        let page = client
            .list_pools(&PoolQuery::default())
            .await
            .expect("pool list");

        assert_eq!(page.pools[0].pool_id, 1);
        assert_eq!(
            page.pools[0].end_time,
            ApiTimestamp::Rfc3339("2026-01-02T03:04:05Z".to_owned())
        );
        assert_eq!(page.pools[0].token, None);
        server.abort();
    }

    #[tokio::test]
    async fn reports_rate_limit_error_and_retry_after() {
        let (address, server) = start_server().await;
        let client = PredifiClient::new(format!("http://{address}")).expect("client");

        let result = client.fees().await;

        assert!(matches!(
            result,
            Err(ClientError::RateLimited {
                retry_after: Some(delay),
                ..
            }) if delay == Duration::from_secs(7)
        ));
        server.abort();
    }

    #[tokio::test]
    async fn rejects_repeated_market_cursor() {
        let (address, server) = start_server().await;
        let client = PredifiClient::new(format!("http://{address}")).expect("client");

        let result = client.market_predictions(9, Some(1)).await;

        assert!(matches!(
            result,
            Err(ClientError::Pagination { cursor }) if cursor == "repeated-cursor"
        ));
        server.abort();
    }

    #[test]
    fn canonicalizes_outcome_ids() {
        assert_eq!(OutcomeId::new("  Yes ").unwrap().as_str(), "yes");
        assert_eq!(OutcomeId::new("Team_A").unwrap().as_str(), "team-a");
        assert_eq!(OutcomeId::new("team   a").unwrap().as_str(), "team-a");
        assert!(OutcomeId::new("   ").is_err());
        assert_eq!("YES".parse::<OutcomeId>().unwrap(), OutcomeId::new("yes").unwrap());
    }

    #[test]
    fn decodes_typed_gap_frames() {
        let message = decode_subscription_message::<SubscriptionTestEvent>(
            r#"{"type":"gap","code":"CURSOR_EXPIRED","message":"expired","oldest_cursor":10,"latest_cursor":20}"#,
        )
        .expect("gap frame");

        assert_eq!(
            message,
            SubscriptionMessage::Gap(SubscriptionGap {
                code: SubscriptionGapCode::CursorExpired,
                message: "expired".to_owned(),
                oldest_cursor: Some(10),
                latest_cursor: Some(20),
                next_cursor: None,
                missed_count: None,
            })
        );
    }

    #[tokio::test]
    async fn verifies_matching_capability_registry() {
        let (address, server) = start_server().await;
        let client = PredifiClient::new(format!("http://{address}")).expect("client");

        let expected = CapabilityExpectation {
            version: "1.2.0".to_owned(),
            artifact_digest: "sha256:abc123".to_owned(),
            required_features: vec!["outcome_ids".to_owned()],
        };
        let registry = client
            .verify_capabilities(&expected)
            .await
            .expect("matching registry");
        assert_eq!(registry.limits.max_outcomes, 8);
        server.abort();
    }

    #[tokio::test]
    async fn rejects_mismatched_capability_registry() {
        let (address, server) = start_server().await;
        let client = PredifiClient::new(format!("http://{address}")).expect("client");

        let wrong_version = CapabilityExpectation {
            version: "9.9.9".to_owned(),
            artifact_digest: "sha256:abc123".to_owned(),
            required_features: vec![],
        };
        assert!(matches!(
            client.verify_capabilities(&wrong_version).await,
            Err(ClientError::CapabilityMismatch { .. })
        ));

        let wrong_digest = CapabilityExpectation {
            version: "1.2.0".to_owned(),
            artifact_digest: "sha256:deadbeef".to_owned(),
            required_features: vec![],
        };
        assert!(matches!(
            client.verify_capabilities(&wrong_digest).await,
            Err(ClientError::CapabilityMismatch { .. })
        ));

        let missing_feature = CapabilityExpectation {
            version: "1.2.0".to_owned(),
            artifact_digest: "sha256:abc123".to_owned(),
            required_features: vec!["nonexistent".to_owned()],
        };
        assert!(matches!(
            client.verify_capabilities(&missing_feature).await,
            Err(ClientError::CapabilityMismatch { .. })
        ));
        server.abort();
    }

    #[tokio::test]
    async fn subscription_reconnects_and_suppresses_duplicates() {
        let (address, connections, server) = start_subscription_server().await;
        let client = PredifiClient::new(format!("http://{address}")).expect("client");
        let mut subscription: Subscription<SubscriptionTestEvent> =
            client.subscribe(SubscriptionOptions {
                buffer_capacity: 2,
                reconnect_delay: Duration::from_millis(10),
                ..SubscriptionOptions::default()
            });

        let first = subscription
            .next()
            .await
            .expect("first event")
            .expect("valid first event");
        let second = subscription
            .next()
            .await
            .expect("second event")
            .expect("valid second event");

        assert_eq!(
            first,
            SubscriptionMessage::Event(SubscriptionEvent {
                cursor: 1,
                payload: SubscriptionTestEvent {
                    cursor: 1,
                    pool_id: 7,
                },
            })
        );
        assert_eq!(
            second,
            SubscriptionMessage::Event(SubscriptionEvent {
                cursor: 2,
                payload: SubscriptionTestEvent {
                    cursor: 2,
                    pool_id: 7,
                },
            })
        );
        assert!(connections.load(Ordering::SeqCst) >= 2);

        subscription.close();
        assert!(subscription.next().await.is_none());
        server.abort();
    }
}
