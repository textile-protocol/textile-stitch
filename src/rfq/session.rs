// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 Textile, Inc.
//! Venue WebSocket session: connect with the maker credentials, answer the
//! EIP-712 challenge, and hand back an authenticated stream. Reconnection
//! policy lives in [`super::run`]; this module does exactly one attempt so
//! the backoff logic stays in one place.

use std::collections::BTreeSet;
use std::time::Duration;

use alloy_primitives::Address;
use anyhow::Context;
use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpStream;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::protocol::Message;
use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};
use tracing::{debug, info, warn};

use crate::protocol::typed_data::maker_session_payload;
use crate::signer::DynSigner;

use super::wire::{MakerFrame, SessionAcceptedFrame, SessionFrame, VenueFrame};
use crate::time::unix_now_ms;

pub type WsStream = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// How long the bot gives the dial plus the venue's challenge. The venue sends
/// the challenge as soon as the upgrade completes, so this only has to cover the
/// network. It is also the whole-handshake budget when the challenge's
/// `expiresAt` is unreadable, which is how every handshake used to work.
const PRE_CHALLENGE_TIMEOUT: Duration = Duration::from_secs(15);

/// The venue's challenge lifetime (`CHALLENGE_TTL_MS` in
/// `api/src/v2/maker/sessions.ts`). Caps the signing budget when `expiresAt` is
/// missing or obviously skewed. Counted from when we started dialing, which is
/// before the venue issued the challenge, so it never runs past the venue's
/// real deadline.
const CHALLENGE_TTL: Duration = Duration::from_secs(30);

/// Taken off the challenge's expiry so the session frame is on the wire, not
/// still being written, when the venue checks it.
const SEND_MARGIN: Duration = Duration::from_secs(1);

/// The handshake's time limits. A struct so tests can shrink them.
#[derive(Debug, Clone, Copy)]
struct HandshakeLimits {
    pre_challenge: Duration,
    challenge_ttl: Duration,
    send_margin: Duration,
}

const LIMITS: HandshakeLimits = HandshakeLimits {
    pre_challenge: PRE_CHALLENGE_TIMEOUT,
    challenge_ttl: CHALLENGE_TTL,
    send_margin: SEND_MARGIN,
};

/// Which step of the handshake ran out of time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandshakeStage {
    /// TCP, TLS or the WebSocket upgrade.
    Connect,
    /// Connected, but the venue never sent its challenge.
    Challenge,
    /// The signer did not return the session signature in time. With an MPC
    /// or custody signer this is the slow step.
    Signature,
    /// Signed and sent, but the venue never answered with `sessionAccepted`.
    Acceptance,
}

/// The handshake ran out of time. `elapsed` is since the dial started;
/// `budget` is the deadline it ran into, on the same clock.
#[derive(Debug, thiserror::Error)]
pub struct HandshakeTimeout {
    pub stage: HandshakeStage,
    pub elapsed: Duration,
    pub budget: Duration,
}

impl std::fmt::Display for HandshakeTimeout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (elapsed, budget) = (self.elapsed.as_secs_f64(), self.budget.as_secs_f64());
        match self.stage {
            HandshakeStage::Connect => write!(
                f,
                "venue connect timed out after {elapsed:.1}s (limit {budget:.1}s)"
            ),
            HandshakeStage::Challenge => write!(
                f,
                "venue sent no session challenge within {elapsed:.1}s of dialing (limit {budget:.1}s)"
            ),
            HandshakeStage::Signature => write!(
                f,
                "maker session signature not back before the challenge expired: \
                 gave up after {elapsed:.1}s (deadline {budget:.1}s); the signer is too slow"
            ),
            HandshakeStage::Acceptance => write!(
                f,
                "venue did not accept the session before the challenge expired: \
                 gave up after {elapsed:.1}s (deadline {budget:.1}s)"
            ),
        }
    }
}

/// Did this failure run out of time waiting on the signer? Each retry after one
/// is another signing request in a custodian's queue, so the reconnect loop
/// waits longer before trying again.
pub fn is_slow_signature(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<HandshakeTimeout>()
            .is_some_and(|t| t.stage == HandshakeStage::Signature)
    })
}

/// When signing and acceptance must be done, as an offset from the dial.
///
/// The venue closes the socket at the challenge's `expiresAt`, so that is the
/// deadline, less [`HandshakeLimits::send_margin`]. `remaining_ms` is
/// `expiresAt` minus our wall clock at the moment the challenge arrived
/// (`challenge_at`, also an offset from the dial):
///
/// - `None` (no `expiresAt`): the TTL counted from the dial.
/// - outside `(0, ttl]`: our clock disagrees with the venue's, because a fresh
///   challenge always has about one TTL left. Same TTL fallback.
/// - otherwise: `challenge_at + remaining`, capped by the TTL from the dial.
///
/// Never earlier than `pre_challenge`, the old whole-handshake limit, so a
/// skewed clock can't make a login fail sooner than it used to.
fn signing_deadline(
    limits: HandshakeLimits,
    challenge_at: Duration,
    remaining_ms: Option<i64>,
) -> Duration {
    let ttl_cap = limits.challenge_ttl.saturating_sub(limits.send_margin);
    let from_expiry = remaining_ms
        .filter(|ms| *ms > 0 && (*ms as u128) <= limits.challenge_ttl.as_millis())
        .map(|ms| {
            (challenge_at + Duration::from_millis(ms as u64)).saturating_sub(limits.send_margin)
        });
    from_expiry
        .unwrap_or(ttl_cap)
        .min(ttl_cap)
        .max(limits.pre_challenge)
}

/// How long the challenge has left by our clock, in ms. `Ok(None)` when the
/// frame carries no expiry; `Err` when it carries one we can't read.
fn challenge_remaining_ms(expires_at: &str, now_ms: u64) -> Result<Option<i64>, ()> {
    if expires_at.trim().is_empty() {
        return Ok(None);
    }
    let expires_ms = super::iso8601::parse_iso_ms(expires_at).ok_or(())?;
    Ok(Some(expires_ms as i64 - now_ms as i64))
}

/// Run `fut` until `deadline` (an offset from `start`), or fail as `stage`.
async fn within<T>(
    start: Instant,
    deadline: Duration,
    stage: HandshakeStage,
    fut: impl std::future::Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    match tokio::time::timeout_at(start + deadline, fut).await {
        Ok(result) => result,
        Err(_) => Err(anyhow::Error::new(HandshakeTimeout {
            stage,
            elapsed: start.elapsed(),
            budget: deadline,
        })),
    }
}

/// Another session took this maker identity over on this chain.
const VENUE_SUPERSEDED_CODE: u16 = 4001;
/// The api task we reached does not hold the venue engine lease.
const VENUE_NOT_ENGINE_CODE: u16 = 4005;
/// The api task we were on is shutting down and has released the lease.
const VENUE_DRAINING_CODE: u16 = 4006;
/// Our seat list went stale: a corridor was listed (or left Book mode) after we
/// authenticated. Reconnecting is what picks it up — the venue hands the
/// corridor pairs down in SessionAccepted and nothing refreshes them in place.
const VENUE_SEATS_CHANGED_CODE: u16 = 4007;

/// The venue told us to move, and nothing is wrong with this maker.
///
/// Worth its own type because the reconnect policy for it is the opposite of
/// the policy for a failure: backing off is exactly wrong. These closes happen
/// during a deploy, when a warm replacement is already accepting sockets, so
/// every second of backoff is a second of a corridor reporting no makers for
/// no reason. Everything else still backs off — a venue that is genuinely down
/// must not be hammered.
#[derive(Debug, thiserror::Error)]
#[error("venue handover ({code}): {reason}")]
pub struct VenueHandover {
    pub code: u16,
    pub reason: String,
}

/// Another socket claimed this maker identity, so the venue closed ours.
///
/// Once, this is the standby-failover handoff working as intended. Over and
/// over it means two processes are quoting as one identity on one chain, and
/// neither ever stays connected long enough to be routed — the venue counts the
/// maker as online while every corridor it should be quoting sits dark. Typed
/// so the reconnect loop can say that out loud instead of logging its
/// hundredth "session ended" line.
#[derive(Debug, thiserror::Error)]
#[error("venue superseded this session ({code}): {reason}")]
pub struct VenueSuperseded {
    pub code: u16,
    pub reason: String,
}

/// The venue answered the WebSocket upgrade with 429 Too Many Requests.
///
/// The venue rate-limits upgrades per client address, and every bot on one host
/// shares that address. Typed so the reconnect loop waits for the `Retry-After`
/// the venue sent instead of retrying into the same window and pushing the
/// whole host's count further over.
#[derive(Debug, thiserror::Error)]
#[error("venue rate-limited this connection (429), retry after {retry_after:?}")]
pub struct VenueRateLimited {
    pub retry_after: Option<std::time::Duration>,
}

/// `Retry-After` in its delay-seconds form. The HTTP-date form is not something
/// the venue sends, and guessing a clock offset for it would be worse than
/// falling back to the normal backoff.
fn retry_after_secs(value: &str) -> Option<std::time::Duration> {
    value
        .trim()
        .parse::<u64>()
        .ok()
        .map(std::time::Duration::from_secs)
}

/// Turn a failed upgrade into [`VenueRateLimited`] when it was a 429, and leave
/// everything else as it was.
fn classify_connect_error(err: tokio_tungstenite::tungstenite::Error) -> anyhow::Error {
    use tokio_tungstenite::tungstenite::http::StatusCode;
    use tokio_tungstenite::tungstenite::Error as WsError;
    match err {
        WsError::Http(response) if response.status() == StatusCode::TOO_MANY_REQUESTS => {
            let retry_after = response
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(retry_after_secs);
            anyhow::Error::new(VenueRateLimited { retry_after })
        }
        other => anyhow::Error::new(other),
    }
}

/// How long the venue asked us to wait, if this failure was a rate limit.
/// `Some(None)` is a 429 with no usable `Retry-After`.
pub fn rate_limited(err: &anyhow::Error) -> Option<Option<std::time::Duration>> {
    err.chain()
        .find_map(|cause| cause.downcast_ref::<VenueRateLimited>())
        .map(|limited| limited.retry_after)
}

/// Does this close frame mean "reconnect now" rather than "go away"?
///
/// Two shapes, same policy: the task is wrong (4005/4006), or our seat list is
/// (4007). In all three the socket and the credential are fine and the venue
/// wants us straight back, so backing off is exactly wrong.
pub fn handover_close(code: u16) -> bool {
    code == VENUE_NOT_ENGINE_CODE || code == VENUE_DRAINING_CODE || code == VENUE_SEATS_CHANGED_CODE
}

/// Was this failure another session taking our identity?
pub fn is_superseded(err: &anyhow::Error) -> bool {
    err.chain()
        .any(|cause| cause.downcast_ref::<VenueSuperseded>().is_some())
}

/// Classify a close frame, so both the handshake and the session loop report a
/// handover the same way.
pub fn close_error(
    reason: &Option<tokio_tungstenite::tungstenite::protocol::CloseFrame>,
) -> anyhow::Error {
    let code = reason.as_ref().map(|f| u16::from(f.code)).unwrap_or(0);
    let text = reason
        .as_ref()
        .map(|f| f.reason.to_string())
        .unwrap_or_default();
    if handover_close(code) {
        return anyhow::Error::new(VenueHandover { code, reason: text });
    }
    if code == VENUE_SUPERSEDED_CODE {
        return anyhow::Error::new(VenueSuperseded { code, reason: text });
    }
    anyhow::anyhow!("venue closed the session: {code} {text}")
}

/// Was this failure a handover instruction anywhere in its chain?
pub fn is_handover(err: &anyhow::Error) -> bool {
    err.chain()
        .any(|cause| cause.downcast_ref::<VenueHandover>().is_some())
}

pub struct AuthedSession {
    pub stream: WsStream,
    pub accepted: SessionAcceptedFrame,
}

/// One connection attempt: dial, authenticate, return the accepted session.
pub async fn connect_and_auth(
    url: &str,
    api_key: &str,
    maker_id: &str,
    instance_id: Option<&str>,
    allowed_takers: Option<&BTreeSet<Address>>,
    signer: &DynSigner,
) -> anyhow::Result<AuthedSession> {
    handshake(
        url,
        api_key,
        maker_id,
        instance_id,
        allowed_takers,
        signer,
        LIMITS,
    )
    .await
}

/// The handshake, in two timed parts. Dial and challenge get
/// `limits.pre_challenge`. Signing and acceptance get until the challenge
/// expires (see [`signing_deadline`]), because an MPC or custody signer can take
/// most of the challenge's life, and quitting before the venue does only means
/// asking the signer again.
async fn handshake(
    url: &str,
    api_key: &str,
    maker_id: &str,
    instance_id: Option<&str>,
    allowed_takers: Option<&BTreeSet<Address>>,
    signer: &DynSigner,
    limits: HandshakeLimits,
) -> anyhow::Result<AuthedSession> {
    let start = Instant::now();
    let mut request = url
        .into_client_request()
        .context("building the venue WebSocket request")?;
    let headers = request.headers_mut();
    headers.insert(
        "Authorization",
        HeaderValue::from_str(&format!("Bearer {api_key}"))
            .context("maker api key is not a valid header value")?,
    );
    headers.insert(
        "X-Textile-Maker-Id",
        HeaderValue::from_str(maker_id).context("maker id is not a valid header value")?,
    );

    let (mut stream, _) = within(
        start,
        limits.pre_challenge,
        HandshakeStage::Connect,
        async {
            connect_async(request)
                .await
                .map_err(classify_connect_error)
                .context("connecting to venue")
        },
    )
    .await?;

    // The venue speaks first: wait for the challenge, ignoring anything else.
    let challenge = within(
        start,
        limits.pre_challenge,
        HandshakeStage::Challenge,
        async {
            loop {
                match next_frame(&mut stream).await? {
                    VenueFrame::Challenge(c) => break Ok(c),
                    other => debug!(frame = ?other, "ignoring pre-challenge frame"),
                }
            }
        },
    )
    .await?;
    let challenge_at = start.elapsed();

    let deadline = match challenge_remaining_ms(&challenge.expires_at, unix_now_ms()) {
        Ok(remaining_ms) => signing_deadline(limits, challenge_at, remaining_ms),
        Err(()) => {
            warn!(
                expires_at = %challenge.expires_at,
                "venue challenge expiry unreadable; keeping the old {}s handshake limit",
                limits.pre_challenge.as_secs()
            );
            limits.pre_challenge
        }
    };
    debug!(
        challenge_after_ms = challenge_at.as_millis() as u64,
        deadline_ms = deadline.as_millis() as u64,
        "venue challenge received; signing the session"
    );

    let challenge_hash = challenge
        .challenge
        .parse()
        .context("venue challenge is not 32-byte hex")?;
    let issued_at = unix_now_ms();
    let payload = maker_session_payload(
        &challenge.domain.name,
        maker_id,
        signer.address(),
        challenge_hash,
        issued_at,
    );
    let signature = within(start, deadline, HandshakeStage::Signature, async {
        signer
            .sign_typed(&payload)
            .await
            .context("signing the maker session challenge")
    })
    .await?;
    let signed_at = start.elapsed();

    let session = MakerFrame::Session(SessionFrame {
        maker_id: maker_id.to_string(),
        signing_address: signer.address().to_string(),
        challenge: challenge.challenge.clone(),
        issued_at,
        signature: alloy_primitives::hex::encode_prefixed(signature),
        instance_id: instance_id.map(str::to_string),
        allowed_takers: allowed_takers_wire(allowed_takers),
    });
    let accepted = within(start, deadline, HandshakeStage::Acceptance, async {
        stream
            .send(Message::text(serde_json::to_string(&session)?))
            .await
            .context("sending the session frame")?;
        loop {
            match next_frame(&mut stream).await? {
                VenueFrame::SessionAccepted(a) => break Ok(a),
                other => debug!(frame = ?other, "ignoring pre-acceptance frame"),
            }
        }
    })
    .await?;
    info!(
        maker_id,
        instance_id = ?instance_id,
        allowed_takers = allowed_takers.map(BTreeSet::len),
        signing_address = %signer.address(),
        corridors = ?accepted.corridors,
        domain = %challenge.domain.name,
        sign_ms = (signed_at - challenge_at).as_millis() as u64,
        handshake_ms = start.elapsed().as_millis() as u64,
        "RFQ session accepted"
    );
    Ok(AuthedSession { stream, accepted })
}

/// The session frame's `allowedTakers`: lowercased 0x hex in address order,
/// or `None` so the field is left out when the bot quotes every taker.
fn allowed_takers_wire(allowed: Option<&BTreeSet<Address>>) -> Option<Vec<String>> {
    allowed.map(|set| set.iter().map(|a| format!("{a:#x}")).collect())
}

/// Read venue frames until one parses, answering protocol pings along the way.
/// A close or transport error is an error — the caller reconnects.
async fn next_frame(stream: &mut WsStream) -> anyhow::Result<VenueFrame> {
    loop {
        let msg = stream
            .next()
            .await
            .context("venue closed the stream during the handshake")??;
        match msg {
            Message::Text(text) => match serde_json::from_str::<VenueFrame>(text.as_str()) {
                Ok(frame) => return Ok(frame),
                Err(e) => debug!(error = %e, raw = %text, "unparseable venue frame; skipping"),
            },
            Message::Ping(payload) => stream.send(Message::Pong(payload)).await?,
            Message::Close(reason) => {
                // A handover close here is the normal overlapping-deploy path:
                // the ALB handed us a task that isn't the engine. Not a warning.
                if handover_close(reason.as_ref().map(|f| u16::from(f.code)).unwrap_or(0)) {
                    debug!(?reason, "venue redirected us during the handshake");
                } else {
                    warn!(?reason, "venue closed the connection during the handshake");
                }
                return Err(close_error(&reason));
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowed_takers_go_on_the_wire_lowercased_or_not_at_all() {
        assert_eq!(allowed_takers_wire(None), None);
        let set: BTreeSet<Address> = [
            "0x00000000000000000000000000000000000000CD",
            "0xAbCdEf0000000000000000000000000000000001",
        ]
        .iter()
        .map(|a| a.parse().unwrap())
        .collect();
        assert_eq!(
            allowed_takers_wire(Some(&set)),
            Some(vec![
                "0x00000000000000000000000000000000000000cd".to_string(),
                "0xabcdef0000000000000000000000000000000001".to_string(),
            ])
        );
    }

    fn http_error(status: u16, retry_after: Option<&str>) -> tokio_tungstenite::tungstenite::Error {
        let mut builder = tokio_tungstenite::tungstenite::http::Response::builder().status(status);
        if let Some(value) = retry_after {
            builder = builder.header("Retry-After", value);
        }
        tokio_tungstenite::tungstenite::Error::Http(builder.body(None).unwrap())
    }

    #[test]
    fn a_429_carries_the_venues_retry_after() {
        let err =
            classify_connect_error(http_error(429, Some("45"))).context("connecting to venue");
        assert_eq!(
            rate_limited(&err),
            Some(Some(std::time::Duration::from_secs(45)))
        );
    }

    #[test]
    fn a_429_without_a_usable_retry_after_is_still_a_rate_limit() {
        let missing = classify_connect_error(http_error(429, None));
        assert_eq!(rate_limited(&missing), Some(None));
        let dated = classify_connect_error(http_error(429, Some("Fri, 20 Nov 2026 13:46:37 GMT")));
        assert_eq!(rate_limited(&dated), Some(None));
    }

    /// Over a real socket: the venue's throttle answers the upgrade with a
    /// plain HTTP 429 before any WebSocket exists.
    #[tokio::test]
    async fn a_venue_429_on_the_upgrade_is_read_as_a_rate_limit() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let _ = socket.read(&mut buf).await;
            socket
                .write_all(
                    b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 37\r\n\
                      Content-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
        });
        let err = connect_async(format!("ws://127.0.0.1:{port}/v2/maker/stream"))
            .await
            .map(|_| ())
            .map_err(classify_connect_error)
            .context("connecting to venue")
            .unwrap_err();
        assert_eq!(
            rate_limited(&err),
            Some(Some(std::time::Duration::from_secs(37)))
        );
    }

    const TEST_LIMITS: HandshakeLimits = LIMITS;
    #[allow(non_snake_case)]
    const fn S(secs: u64) -> Duration {
        Duration::from_secs(secs)
    }
    #[allow(non_snake_case)]
    const fn MS(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    #[test]
    fn signing_runs_until_the_challenge_expires_less_the_send_margin() {
        // Challenge arrived 200ms after dialing with 29.8s left by our clock:
        // the venue closes at 30.0s, we give up at 29.0s.
        assert_eq!(
            signing_deadline(TEST_LIMITS, MS(200), Some(29_800)),
            MS(29_000)
        );
        // A 20s custody signature now fits; the old 15s limit did not.
        assert!(signing_deadline(TEST_LIMITS, MS(200), Some(29_800)) > S(20));
    }

    #[test]
    fn a_missing_or_skewed_expiry_falls_back_to_the_ttl_from_the_dial() {
        let ttl = S(29);
        assert_eq!(signing_deadline(TEST_LIMITS, MS(300), None), ttl);
        // Our clock is behind the venue's: the challenge looks like it has a
        // minute left. The venue still closes at its 30s.
        assert_eq!(signing_deadline(TEST_LIMITS, MS(300), Some(60_000)), ttl);
        // Our clock is ahead: the challenge already looks expired.
        assert_eq!(signing_deadline(TEST_LIMITS, MS(300), Some(-4_000)), ttl);
        assert_eq!(signing_deadline(TEST_LIMITS, MS(300), Some(0)), ttl);
    }

    #[test]
    fn the_deadline_never_drops_below_the_old_limit_or_past_the_ttl() {
        // A clock a bit ahead leaves only 5s on the challenge by our reckoning.
        // Don't give up sooner than the old 15s.
        assert_eq!(
            signing_deadline(TEST_LIMITS, MS(100), Some(5_000)),
            PRE_CHALLENGE_TIMEOUT
        );
        // A slow challenge plus a full TTL would run past the venue's close,
        // which started before we got the frame.
        assert_eq!(signing_deadline(TEST_LIMITS, S(4), Some(30_000)), S(29));
    }

    #[test]
    fn the_challenge_expiry_is_read_off_the_frame() {
        let now = crate::rfq::iso8601::parse_iso_ms("2026-12-15T10:00:00.000Z").unwrap();
        assert_eq!(
            challenge_remaining_ms("2026-12-15T10:00:30.000Z", now),
            Ok(Some(30_000))
        );
        assert_eq!(
            challenge_remaining_ms("2026-12-15T09:59:58.000Z", now),
            Ok(Some(-2_000))
        );
        assert_eq!(challenge_remaining_ms("", now), Ok(None));
        assert_eq!(challenge_remaining_ms("in thirty seconds", now), Err(()));
    }

    #[test]
    fn timeouts_say_which_step_was_slow_and_how_long_it_took() {
        let msg = |stage| {
            HandshakeTimeout {
                stage,
                elapsed: MS(29_012),
                budget: S(29),
            }
            .to_string()
        };
        assert_eq!(
            msg(HandshakeStage::Connect),
            "venue connect timed out after 29.0s (limit 29.0s)"
        );
        assert!(msg(HandshakeStage::Challenge).starts_with("venue sent no session challenge"));
        assert!(msg(HandshakeStage::Signature)
            .starts_with("maker session signature not back before the challenge expired"));
        assert!(msg(HandshakeStage::Acceptance)
            .starts_with("venue did not accept the session before the challenge expired"));

        let slow = anyhow::Error::new(HandshakeTimeout {
            stage: HandshakeStage::Signature,
            elapsed: S(29),
            budget: S(29),
        });
        assert!(is_slow_signature(&slow));
        let quiet = anyhow::Error::new(HandshakeTimeout {
            stage: HandshakeStage::Challenge,
            elapsed: S(15),
            budget: S(15),
        });
        assert!(!is_slow_signature(&quiet));
    }

    /// A signer that answers after `delay`, like a custody backend waiting on
    /// its co-signer.
    struct DelayedSigner {
        inner: crate::signer::LocalSigner,
        delay: Duration,
    }

    #[async_trait::async_trait]
    impl crate::signer::Signer for DelayedSigner {
        async fn sign_digest(&self, digest: alloy_primitives::B256) -> anyhow::Result<[u8; 65]> {
            tokio::time::sleep(self.delay).await;
            self.inner.sign_digest(digest).await
        }

        fn address(&self) -> Address {
            self.inner.address()
        }
    }

    fn delayed_signer(delay: Duration) -> DynSigner {
        let key = k256::ecdsa::SigningKey::from_slice(&[7u8; 32]).unwrap();
        std::sync::Arc::new(DelayedSigner {
            inner: crate::signer::LocalSigner::new(key),
            delay,
        })
    }

    /// A venue on a local socket that issues a challenge with `ttl` to live,
    /// then accepts any session frame. Shuts the socket at expiry like the
    /// real one, if no session frame came.
    async fn fake_venue(ttl: Duration) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
            let expires =
                crate::rfq::iso8601::format_iso_ms(unix_now_ms() + ttl.as_millis() as u64);
            let challenge = serde_json::json!({
                "type": "challenge",
                "challenge": format!("0x{}", "ab".repeat(32)),
                "expiresAt": expires,
                "domain": { "name": "Textile Maker Session (TEST)", "version": "1" },
            });
            ws.send(Message::text(challenge.to_string())).await.unwrap();
            match tokio::time::timeout(ttl, ws.next()).await {
                Ok(Some(Ok(Message::Text(_)))) => {
                    let accepted = serde_json::json!({
                        "type": "sessionAccepted",
                        "makerId": "mk_test",
                        "signingAddress": "0x0000000000000000000000000000000000000001",
                        "heartbeatIntervalMs": 15000,
                        "heartbeatTimeoutMs": 45000,
                        "corridors": ["cngn-usdt"],
                    });
                    let _ = ws.send(Message::text(accepted.to_string())).await;
                    let _ = ws.next().await;
                }
                _ => {
                    let _ = ws
                        .close(Some(tokio_tungstenite::tungstenite::protocol::CloseFrame {
                            code: 1008.into(),
                            reason: "session challenge expired".into(),
                        }))
                        .await;
                }
            }
        });
        format!("ws://127.0.0.1:{port}/v2/maker/stream")
    }

    /// Scaled down 10x: a 3s challenge, the old limit at 1.5s, a signer that
    /// takes 2s. The old single timeout gave up on this login; now it lands.
    const SCALED: HandshakeLimits = HandshakeLimits {
        pre_challenge: MS(1_500),
        challenge_ttl: S(3),
        send_margin: MS(100),
    };

    #[tokio::test]
    async fn a_signer_slower_than_the_old_limit_still_logs_in_before_the_challenge_expires() {
        let url = fake_venue(S(3)).await;
        let signer = delayed_signer(S(2));
        let authed = handshake(&url, "key", "mk_test", None, None, &signer, SCALED)
            .await
            .expect("accepted");
        assert_eq!(authed.accepted.corridors, vec!["cngn-usdt"]);
    }

    #[tokio::test]
    async fn a_signer_slower_than_the_challenge_is_reported_as_the_slow_step() {
        let url = fake_venue(S(3)).await;
        let signer = delayed_signer(S(5));
        let started = std::time::Instant::now();
        let err = handshake(&url, "key", "mk_test", None, None, &signer, SCALED)
            .await
            .map(|_| ())
            .unwrap_err();
        assert!(is_slow_signature(&err), "{err:#}");
        assert!(format!("{err:#}").contains("signature not back"), "{err:#}");
        // Gave up just before the venue would have, not at the 5s signer.
        let took = started.elapsed();
        assert!(took >= MS(2_700) && took < MS(3_200), "{took:?}");
    }

    #[test]
    fn other_upgrade_failures_are_not_a_rate_limit() {
        let err = classify_connect_error(http_error(503, Some("5")));
        assert_eq!(rate_limited(&err), None);
        assert!(format!("{err:#}").contains("503"));
    }
}
