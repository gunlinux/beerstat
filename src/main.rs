mod config;
mod message;

use std::env;
use std::time::Duration;

use anyhow::{Context, Result};
use async_nats::jetstream::{
    self, AckKind,
    consumer::{AckPolicy, DeliverPolicy},
};
use chrono::Utc;
use futures_util::StreamExt;
use tracing::{debug, error, info, warn};
use tracing_subscriber::EnvFilter;

use crate::message::DonationPayload;

const DONATIONS_STREAM: &str = "DONATIONS";
const DONATIONS_CONSUMER: &str = "beerstat";
const DONATIONS_SUBJECT: &str = "donations.events";
const RECONNECT_DELAY: Duration = Duration::from_secs(5);
const HTTP_TIMEOUT: Duration = Duration::from_secs(10);

fn init_sentry() -> Option<sentry::ClientInitGuard> {
    let dsn = env::var("SENTRY_DSN").ok()?;
    let dsn = dsn.trim();
    if dsn.is_empty() {
        return None;
    }
    let options = sentry::ClientOptions {
        release: sentry::release_name!(),
        ..Default::default()
    };
    Some(sentry::init((dsn, options)))
}

#[tokio::main]
async fn main() {
    dotenvy::dotenv().ok();
    let _sentry = init_sentry();
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let config = config::Config::from_env();
    info!(
        nats_url = %config.nats_url,
        donate_url = %config.donate_url,
        twitch_subject = ?config.twitch_subject,
        "starting beerstat consumer"
    );

    let http = reqwest::Client::builder()
        .timeout(HTTP_TIMEOUT)
        .build()
        .expect("build http client");

    loop {
        tokio::select! {
            _ = shutdown_signal() => {
                info!("shutting down");
                return;
            }
            result = consume(&config, &http) => match result {
                Ok(()) => warn!("nats stream ended, reconnecting"),
                Err(err) => {
                    error!("consumer failed: {err:#}");
                    sentry::integrations::anyhow::capture_anyhow(&err);
                }
            },
        }

        tokio::select! {
            _ = shutdown_signal() => {
                info!("shutting down");
                return;
            }
            _ = tokio::time::sleep(RECONNECT_DELAY) => {}
        }
    }
}

/// Ctrl-C or SIGTERM (the signal `docker stop` / systemd send).
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(err) => {
                warn!(error = %err, "cannot listen for SIGTERM");
                std::future::pending::<()>().await;
            }
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}

fn nats_connect_options(dsn: &str) -> Result<(async_nats::ConnectOptions, async_nats::ServerAddr)> {
    let addr: async_nats::ServerAddr = dsn
        .parse()
        .map_err(|e| anyhow::anyhow!("parse nats url: {e}"))?;
    let options = match (addr.username(), addr.password()) {
        (Some(user), Some(pass)) => {
            async_nats::ConnectOptions::with_user_and_password(user.to_string(), pass.to_string())
        }
        _ => async_nats::ConnectOptions::default(),
    };
    Ok((options, addr))
}

async fn consume(config: &config::Config, http: &reqwest::Client) -> Result<()> {
    let (options, addr) = nats_connect_options(&config.nats_url)?;
    let client = options.connect(addr).await.context("connect to nats")?;
    let jetstream = jetstream::new(client.clone());
    let stream = jetstream
        .get_stream(DONATIONS_STREAM)
        .await
        .context("open DONATIONS stream")?;
    let consumer = stream
        .get_or_create_consumer(
            DONATIONS_CONSUMER,
            jetstream::consumer::pull::Config {
                durable_name: Some(DONATIONS_CONSUMER.to_string()),
                filter_subject: DONATIONS_SUBJECT.to_string(),
                ack_policy: AckPolicy::Explicit,
                deliver_policy: DeliverPolicy::All,
                max_deliver: 10,
                ..Default::default()
            },
        )
        .await
        .context("open DONATIONS consumer")?;

    info!(
        stream = DONATIONS_STREAM,
        consumer = DONATIONS_CONSUMER,
        "consuming"
    );
    let mut messages = consumer.messages().await.context("start consuming")?;

    while let Some(delivery) = messages.next().await {
        let delivery = delivery.context("receive delivery")?;

        if let Err(err) = handle(config, http, &client, &delivery.payload).await {
            warn!(error = %err, "handle failed, nacking message");
            delivery
                .ack_with(AckKind::Nak(None))
                .await
                .map_err(|e| anyhow::anyhow!("nack message: {e}"))?;
        } else {
            delivery
                .ack()
                .await
                .map_err(|e| anyhow::anyhow!("ack message: {e}"))?;
        }
    }

    Ok(())
}

async fn handle(
    config: &config::Config,
    http: &reqwest::Client,
    nats: &async_nats::Client,
    payload: &[u8],
) -> Result<()> {
    let payload: DonationPayload =
        serde_json::from_slice(payload).context("parse donation payload")?;
    debug!(payload = ?payload, "process donation");

    if !payload.is_donation() {
        return Ok(());
    }

    let donation = payload.to_donation(Utc::now());
    http.post(&config.donate_url)
        .json(&donation)
        .send()
        .await
        .context("post donation")?
        .error_for_status()
        .context("donate endpoint returned an error")?;

    if let Some(subject) = &config.twitch_subject {
        announce(config, nats, &payload, subject).await;
    }

    Ok(())
}

/// Drop a chat announcement into the Twitch sender's JetStream subject. The
/// donation is already recorded at this point, so failures are logged and
/// swallowed rather than nacking the message the API accepted.
async fn announce(
    config: &config::Config,
    nats: &async_nats::Client,
    payload: &DonationPayload,
    subject: &str,
) {
    let message = payload.to_chat_message(&config.twitch_admin);
    let body = match serde_json::to_vec(&message) {
        Ok(body) => body,
        Err(err) => {
            warn!(error = %err, "serialize twitch announcement");
            return;
        }
    };

    if let Err(err) = nats.publish(subject.to_string(), body.into()).await {
        warn!(error = %err, subject, "publish twitch announcement failed");
        return;
    }
    if let Err(err) = nats.flush().await {
        warn!(error = %err, subject, "twitch announcement not flushed");
        return;
    }
    debug!(subject, "twitch announcement published");
}

#[cfg(test)]
mod tests {
    use super::nats_connect_options;

    #[test]
    fn extracts_credentials_from_nats_url() {
        let (_, addr) = nats_connect_options("nats://app:secret@host:4222").unwrap();
        assert_eq!(addr.username(), Some("app"));
        assert_eq!(addr.password(), Some("secret"));
    }

    #[test]
    fn accepts_nats_url_without_credentials() {
        let (_, addr) = nats_connect_options("nats://host:4222").unwrap();
        assert_eq!(addr.username(), None);
    }
}
