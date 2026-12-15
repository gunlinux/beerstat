mod config;
mod message;

use std::env;
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::Utc;
use futures_util::StreamExt;
use lapin::{
    BasicProperties, Channel, Connection, ConnectionProperties, Consumer,
    options::{
        BasicAckOptions, BasicConsumeOptions, BasicPublishOptions, BasicRejectOptions,
        ConfirmSelectOptions, QueueDeclareOptions,
    },
    publisher_confirm::Confirmation,
    types::{AMQPValue, FieldTable},
};
use tracing::{debug, error, info, warn};
use tracing_subscriber::EnvFilter;

use crate::message::DonationPayload;

const CONSUMER_TAG: &str = "beerstat";
/// Dead-letter exchange owned by the producing side, not declared here.
const DLQ_EXCHANGE: &str = "dlq";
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
    if env::var_os("RABBIT_VHOST").is_some() {
        warn!(
            "RABBIT_VHOST is ignored; put the virtual host in RABBIT_URL, e.g. amqp://host:5672/gunlinux_bot"
        );
    }
    info!(
        queue = %config.queue,
        dlq_routing_key = ?config.dlq_routing_key,
        donate_url = %config.donate_url,
        twitch_queue = ?config.twitch_queue,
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
                Ok(()) => warn!("amqp stream ended, reconnecting"),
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

async fn consume(config: &config::Config, http: &reqwest::Client) -> Result<()> {
    let connection = Connection::connect(&config.rabbit_url, ConnectionProperties::default())
        .await
        .context("connect to rabbitmq")?;
    let channel = connection.create_channel().await.context("open channel")?;

    let mut arguments = FieldTable::default();
    if let Some(routing_key) = &config.dlq_routing_key {
        arguments.insert(
            "x-dead-letter-exchange".into(),
            AMQPValue::LongString(DLQ_EXCHANGE.into()),
        );
        arguments.insert(
            "x-dead-letter-routing-key".into(),
            AMQPValue::LongString(routing_key.clone().into()),
        );
    }

    channel
        .queue_declare(
            &config.queue,
            QueueDeclareOptions {
                durable: true,
                auto_delete: false,
                ..Default::default()
            },
            arguments,
        )
        .await
        .context(
            "declare queue (an existing queue must have the same x-dead-letter-* arguments; \
             the broker rejects a mismatching re-declare)",
        )?;

    channel
        .confirm_select(ConfirmSelectOptions::default())
        .await
        .context("enable publisher confirms")?;

    info!(queue = %config.queue, dlq_routing_key = ?config.dlq_routing_key, "consuming");
    let mut consumer: Consumer = channel
        .basic_consume(
            &config.queue,
            CONSUMER_TAG,
            BasicConsumeOptions::default(),
            FieldTable::default(),
        )
        .await
        .context("start consuming")?;

    while let Some(delivery) = consumer.next().await {
        let delivery = delivery.context("receive delivery")?;

        if let Err(err) = handle(config, http, &channel, &delivery.data).await {
            if let Some(routing_key) = &config.dlq_routing_key {
                warn!(
                    error = %err,
                    exchange = DLQ_EXCHANGE,
                    routing_key = %routing_key,
                    "handle failed, dead-lettering message"
                );
            } else {
                warn!(error = %err, "handle failed, rejecting message (no DLQ configured)");
            }
            delivery
                .acker
                .reject(BasicRejectOptions { requeue: false })
                .await
                .context("reject message")?;
        } else {
            delivery
                .acker
                .ack(BasicAckOptions::default())
                .await
                .context("ack message")?;
        }
    }

    Ok(())
}

async fn handle(
    config: &config::Config,
    http: &reqwest::Client,
    channel: &Channel,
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

    if let Some(queue) = &config.twitch_queue {
        announce(config, channel, &payload, queue).await;
    }

    Ok(())
}

/// Drop a chat announcement into the Twitch sender's queue. The donation is
/// already recorded at this point, so failures are logged and swallowed rather
/// than dead-lettering the message the API accepted.
async fn announce(
    config: &config::Config,
    channel: &Channel,
    payload: &DonationPayload,
    queue: &str,
) {
    let message = payload.to_chat_message(&config.twitch_admin);
    let body = match serde_json::to_vec(&message) {
        Ok(body) => body,
        Err(err) => {
            warn!(error = %err, "serialize twitch announcement");
            return;
        }
    };

    let confirmation = channel
        .basic_publish(
            // Default exchange: the routing key is the queue name, so the
            // announcement lands in the sender's queue whatever exchange
            // bindings exist.
            "",
            queue,
            BasicPublishOptions {
                mandatory: true,
                ..Default::default()
            },
            &body,
            BasicProperties::default().with_content_type("application/json".into()),
        )
        .await;

    match confirmation {
        Ok(confirmation) => match confirmation.await {
            Ok(Confirmation::Ack(returned) | Confirmation::Nack(returned)) => match returned {
                Some(returned) => warn!(
                    queue,
                    reply_code = returned.reply_code,
                    reply_text = %returned.reply_text,
                    "twitch announcement not routed; is the queue declared?"
                ),
                None => debug!(queue, "twitch announcement published"),
            },
            Ok(Confirmation::NotRequested) => {
                warn!(
                    queue,
                    "publisher confirms are off, announcement unconfirmed"
                )
            }
            Err(err) => warn!(error = %err, queue, "twitch announcement not confirmed"),
        },
        Err(err) => warn!(error = %err, queue, "publish twitch announcement failed"),
    }
}
