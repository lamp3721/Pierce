//! Control connection loop, reconnect backoff, heartbeat and HELLO handshake.

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use tokio::io::{ReadHalf, WriteHalf};
use tokio::net::TcpStream;
use tokio_util::sync::CancellationToken;

use crate::auth;
use crate::client_update::UpdateHandle;
use crate::io::Stream;
use crate::proto::{
    write_frame, AuthPayload, ChallengePayload, ConfigPayload, Frame, FrameReader, FrameType,
    HelloErrPayload, HelloOkPayload, HelloPayload, NeedWorkPayload, ALPN_TUNNEL,
};
use crate::util::{now_ms, rand_u64};

use super::config::ClientFileConfig;
use super::pool_supervisor::pool_supervisor;
use super::state::{ClientStatus, SharedStatus, State};

/// Handshake timeout (§10 ruling 5).
const HELLO_TIMEOUT: Duration = Duration::from_secs(5);
/// Time allowed to answer a v2 `CHALLENGE` with `AUTH`.
const AUTH_TIMEOUT: Duration = Duration::from_secs(10);

type BoxStream = Box<dyn Stream>;
type TunnelReader = FrameReader<ReadHalf<BoxStream>>;
type TunnelWriter = WriteHalf<BoxStream>;

/// Open the tunnel socket: plain TCP, or TLS with ALPN `pierce/1` when the
/// config asks for it (the same public port then doubles as tunnel entry).
async fn connect_tunnel(state: &Arc<State>) -> Result<Box<dyn Stream>> {
    let tcp = TcpStream::connect(&state.cfg.server)
        .await
        .map_err(|e| anyhow!("connect {}: {e}", state.cfg.server))?;
    crate::util::tune_tcp(&tcp);
    if !state.cfg.tls {
        return Ok(Box::new(tcp));
    }
    let cfg = tls_client_config(state)?;
    let connector = tokio_rustls::TlsConnector::from(cfg);
    let name = rustls::pki_types::ServerName::try_from(state.cfg.server_host())
        .unwrap_or_else(|_| rustls::pki_types::ServerName::try_from("pierce.local").unwrap());
    // Same send-buffer limit as the server side (rustls exposes it on the
    // connection, so configure it through `connect_with`).
    let connect = connector.connect_with(name, tcp, |conn| {
        conn.set_buffer_limit(Some(crate::server::tls::TLS_BUF_LIMIT))
    });
    let stream = tokio::time::timeout(Duration::from_secs(10), connect)
        .await
        .map_err(|_| anyhow!("tls handshake timeout"))?
        .map_err(|e| anyhow!("tls handshake: {e}"))?;
    Ok(Box::new(stream))
}

#[allow(deprecated)] // ring provider + builder, see server::tls::init_crypto_provider
fn tls_client_config(state: &Arc<State>) -> Result<Arc<rustls::ClientConfig>> {
    crate::server::tls::init_crypto_provider();
    let mut cfg = match &state.cfg.ca_file {
        Some(path) => {
            let pem = std::fs::read(path).map_err(|e| anyhow!("read ca_file {path}: {e}"))?;
            let mut rd = std::io::BufReader::new(&pem[..]);
            let mut roots = rustls::RootCertStore::empty();
            for cert in rustls_pemfile::certs(&mut rd) {
                let cert = cert.map_err(|e| anyhow!("parse ca_file {path}: {e}"))?;
                let _ = roots.add(cert);
            }
            rustls::ClientConfig::builder()
                .with_root_certificates(roots)
                .with_no_client_auth()
        }
        // No CA configured: the server self-signs on first start, so accept
        // whatever it presents (contract §2 / spec ruling 12).
        None => rustls::ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(crate::server::tls::NoVerifier::new()))
            .with_no_client_auth(),
    };
    cfg.alpn_protocols = vec![ALPN_TUNNEL.as_bytes().to_vec()];
    Ok(Arc::new(cfg))
}

/// Run the client forever: control connection + work connection pool.
pub async fn run(cfg: ClientFileConfig) -> Result<()> {
    let status: SharedStatus = Arc::new(RwLock::new(ClientStatus::default()));
    run_until(cfg, CancellationToken::new(), status, None, None).await
}

/// Run the client until `cancel` fires. Every state owned by this run (control
/// loop, pool supervisor, work connections) is torn down before returning, so
/// the caller can immediately start a new run with a fresh config.
pub async fn run_until(
    cfg: ClientFileConfig,
    cancel: CancellationToken,
    status: SharedStatus,
    config_path: Option<PathBuf>,
    update: Option<UpdateHandle>,
) -> Result<()> {
    let state = State::with_shutdown(cfg, cancel.clone(), config_path, update);
    tracing::info!(
        server = %state.cfg.server,
        client_id = %state.cfg.client_id,
        tls = state.cfg.tls,
        pool = state.pool_target.load(Ordering::Relaxed),
        "pierce client starting"
    );

    // Cancelling the run also invalidates the current work-connection
    // generation, which is what idle/bound work loops select on.
    {
        let st = state.clone();
        tokio::spawn(async move {
            st.shutdown.cancelled().await;
            st.cancel_generation();
            st.work_notify.notify_one();
        });
    }
    let pool = {
        let st = state.clone();
        tokio::spawn(async move { pool_supervisor(st).await })
    };

    let mut backoff = 1u64;
    loop {
        let outcome = tokio::select! {
            _ = cancel.cancelled() => break,
            r = control_once(state.clone(), status.clone()) => r,
        };
        match outcome {
            Ok(()) => {
                backoff = 1;
                tracing::debug!("control connection closed, reconnecting");
            }
            Err(e) => {
                tracing::warn!(error = %e, "control connection failed");
                if let Ok(mut st) = status.write() {
                    st.online = false;
                    st.last_error = Some(e.to_string());
                }
            }
        }
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = tokio::time::sleep(Duration::from_secs(backoff)) => {}
        }
        backoff = next_control_backoff(backoff);
    }
    pool.abort();
    Ok(())
}

/// Open a tunnel connection and complete the handshake (v2 HMAC, with a
/// one-time automatic v1 fallback for old servers).
///
/// The challenge/response adds one RTT only when the connection is *created*;
/// work connections are pre-dialed, so request paths never pay for it.
pub(super) async fn open_authed(
    state: &Arc<State>,
    role: &str,
) -> Result<(TunnelReader, TunnelWriter, HelloOkPayload)> {
    loop {
        let io = connect_tunnel(state).await?;
        let (rd, mut wr) = tokio::io::split(io);
        let mut reader = FrameReader::new(rd);

        let hello = state.hello(role);
        let hmac = hello.version == HelloPayload::VERSION_HMAC;
        write_frame(&mut wr, &Frame::json(FrameType::Hello, 0, &hello)?).await?;

        let mut frame = tokio::time::timeout(HELLO_TIMEOUT, reader.read_frame())
            .await
            .map_err(|_| anyhow!("handshake timeout"))??;
        if frame.typ == FrameType::Challenge {
            if !hmac {
                bail!("unexpected CHALLENGE for token authentication");
            }
            let challenge: ChallengePayload = frame.json_payload()?;
            let message = auth::hmac_message(&state.cfg.client_id, role, &challenge.nonce);
            let mac = auth::hmac_sha256_hex(&state.cfg.token, &message);
            let reply = Frame::json(FrameType::Auth, 0, &AuthPayload { mac })?;
            write_frame(&mut wr, &reply).await?;
            frame = tokio::time::timeout(AUTH_TIMEOUT, reader.read_frame())
                .await
                .map_err(|_| anyhow!("authentication response timeout"))??;
        }

        match frame.typ {
            FrameType::HelloOk => {
                let ok: HelloOkPayload = frame.json_payload()?;
                state.update_from_hello_ok(&ok);
                return Ok((reader, wr, ok));
            }
            FrameType::HelloErr => {
                let e: HelloErrPayload = frame.json_payload().unwrap_or_else(|_| HelloErrPayload {
                    code: "unknown".into(),
                    message: String::new(),
                });
                if hmac && state.downgrade_auth(&e) {
                    continue;
                }
                bail!("{role} HELLO rejected: {} ({})", e.code, e.message);
            }
            other => bail!("unexpected handshake frame {other:?}"),
        }
    }
}

/// Next control reconnect delay: 1 → 2 → 4 → 5 s (capped at 5 s).
fn next_control_backoff(current_sec: u64) -> u64 {
    (current_sec.saturating_mul(2)).min(crate::tuning::CONTROL_RECONNECT_MAX_SEC)
}

async fn control_once(state: Arc<State>, status: SharedStatus) -> Result<()> {
    let (mut reader, mut wr, ok) = open_authed(&state, "control").await?;
    tracing::info!(
        session = %ok.session,
        pool_target = ok.pool_target,
        heartbeat_sec = ok.heartbeat_sec,
        "control connection established"
    );
    state.mark_ready();
    state.work_notify.notify_one();
    if let Ok(mut st) = status.write() {
        st.online = true;
        st.last_error = None;
    }

    let heartbeat = Duration::from_secs(state.heartbeat_sec.load(Ordering::Relaxed).max(1));
    let dead_after_ms = crate::tuning::heartbeat_dead_after_ms(heartbeat.as_secs());
    let mut hb_ticker = tokio::time::interval(heartbeat);
    hb_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut stats_ticker = tokio::time::interval(Duration::from_secs(5));
    stats_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last_rx = now_ms();
    // Woken by the updater after every state change so `STATS` carries
    // `updating` / `failed` / `updated` right away instead of on the 5 s tick.
    let kick = state.update.as_ref().map(|u| u.kick.clone());

    loop {
        tokio::select! {
            _ = state.shutdown.cancelled() => return Ok(()),
            _ = async {
                match &kick {
                    Some(k) => k.notified().await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                let payload = state.stats_payload();
                let f = Frame::json(FrameType::Stats, 0, &payload)?;
                write_frame(&mut wr, &f).await?;
            }
            _ = hb_ticker.tick() => {
                if now_ms().saturating_sub(last_rx) > dead_after_ms {
                    bail!("heartbeat timeout");
                }
                write_frame(&mut wr, &Frame::ping(&rand_u64().to_be_bytes())).await?;
            }
            _ = stats_ticker.tick() => {
                let payload = state.stats_payload();
                let f = Frame::json(FrameType::Stats, 0, &payload)?;
                write_frame(&mut wr, &f).await?;
            }
            r = reader.read_frame() => match r {
                Ok(frame) => {
                    last_rx = now_ms();
                    match frame.typ {
                        FrameType::Config => {
                            let p: ConfigPayload = frame.json_payload()?;
                            tracing::info!(
                                tunnels = p.tunnels.len(),
                                pool_target = ?p.pool_target,
                                pool_max = ?p.pool_max,
                                direct = ?p.direct,
                                "received CONFIG (server-managed)"
                            );
                            state.apply_config(p);
                        }
                        FrameType::NeedWork => {
                            let p: NeedWorkPayload = frame.json_payload()?;
                            tracing::debug!(count = p.count, "NEED_WORK");
                            // Both bound-direct and multi-tunnel clients honor
                            // the server's demand count; the supervisor takes
                            // max(local target shortfall, asked) and caps by
                            // pool_max - attached.
                            state.need_work.fetch_add(p.count, Ordering::Relaxed);
                            state.work_notify.notify_one();
                        }
                        FrameType::Ping => {
                            write_frame(&mut wr, &Frame::pong(&frame.payload)).await?;
                        }
                        FrameType::Pong => {}
                        FrameType::GoAway => {
                            tracing::info!("server sent GOAWAY");
                            return Ok(());
                        }
                        _ => {}
                    }
                }
                Err(e) => return Err(e.into()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::pool_supervisor::next_work_backoff;
    use super::*;

    #[test]
    fn reconnect_backoff_and_heartbeat_deadline_match_the_fast_profile() {
        let mut c = 1u64;
        let mut seq = vec![c];
        for _ in 0..5 {
            c = next_control_backoff(c);
            seq.push(c);
        }
        assert_eq!(seq, vec![1, 2, 4, 5, 5, 5], "control backoff caps at 5 s");

        let mut w = 0u64;
        let mut wseq = vec![w];
        for _ in 0..7 {
            w = next_work_backoff(w);
            wseq.push(w);
        }
        assert_eq!(
            wseq,
            vec![0, 500, 1000, 2000, 4000, 5000, 5000, 5000],
            "work dial backoff caps at 5 s"
        );
        assert_eq!(crate::tuning::heartbeat_dead_after_ms(15), 30_000);
        assert_eq!(crate::tuning::heartbeat_dead_after_ms(5), 20_000);
        assert_eq!(crate::tuning::heartbeat_dead_after_ms(1), 20_000);
    }
}
