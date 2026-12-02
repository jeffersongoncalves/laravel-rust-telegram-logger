use std::sync::Arc;
use std::time::{Duration, Instant};

use laravel_rust_telegram_logger::{
    Chat, Gate, Grouping, Outgoing, Record, Redactor, TelegramLayer, TelegramLoggerConfig,
    fingerprint, payload,
};
use tokio::sync::mpsc;
use tracing::Level;
use tracing_subscriber::layer::SubscriberExt;

fn record(message: &str, line: u32) -> Record {
    Record {
        level: Level::ERROR,
        target: "app::billing".into(),
        file: Some("src/billing.rs".into()),
        line: Some(line),
        message: message.into(),
        fields: vec![],
    }
}

#[test]
fn normalized_messages_share_a_fingerprint() {
    let a = record("User 123 not found", 1);
    let b = record("User 456 not found", 2);
    assert_eq!(
        fingerprint(&a, Grouping::Message, true),
        fingerprint(&b, Grouping::Message, true)
    );
    assert_ne!(
        fingerprint(&a, Grouping::Callsite, true),
        fingerprint(&b, Grouping::Callsite, true)
    );
}

#[test]
fn gate_deduplicates_and_summarizes_repeats() {
    let gate = Gate::new(&TelegramLoggerConfig::default());
    let now = Instant::now();
    let r = record("boom", 1);

    assert!(gate.allow(1, &r, now));
    assert!(!gate.allow(1, &r, now + Duration::from_secs(10)));
    let closed = gate.expired(now + Duration::from_secs(301));
    assert_eq!(closed.len(), 1);
    assert_eq!(closed[0].1, 1);
}

#[test]
fn redacts_bot_tokens_keys_and_values() {
    let redactor = Redactor::new(&TelegramLoggerConfig::default());
    assert_eq!(redactor.field("user_password", "hunter2"), "[REDACTED]");
    assert_eq!(
        redactor.text(
            "POST https://api.telegram.org/bot123456789:AAsEcReT-ToKeN_abcdefghijklmnopqrstuv/sendMessage"
        ),
        "POST https://api.telegram.org/bot[REDACTED]/sendMessage"
    );
    assert_eq!(
        redactor.text("token 123456789:AAsEcReT-ToKeN_abcdefghijklmnopqrstuv leaked"),
        "token [REDACTED] leaked"
    );
}

#[test]
fn payload_is_escaped_html_with_mention_thread_and_silence() {
    let mut config = TelegramLoggerConfig {
        name: Some("Shop".into()),
        ..TelegramLoggerConfig::default()
    };
    config.mentions.insert(Level::ERROR, "@oncall".into());
    let redactor = Redactor::new(&config);
    let chat = Chat::new("-100").thread(42);
    let mut r = record("Total <0 for order", 42);
    r.fields = vec![("api_key".into(), "xyz".into())];

    let body = payload(&r, &chat, 0, &config, &redactor);
    let text = body["text"].as_str().unwrap();
    assert!(text.starts_with("@oncall\n<b>🔥 ERROR · Shop</b>\nTotal &lt;0 for order"));
    assert!(text.contains("<code>app::billing @ src/billing.rs:42</code>"));
    assert!(text.contains("[REDACTED]") && !text.contains("xyz"));
    assert_eq!(body["chat_id"], "-100");
    assert_eq!(body["message_thread_id"], 42);
    assert_eq!(body["parse_mode"], "HTML");
    assert!(body.get("disable_notification").is_none());

    let summary = payload(&r, &chat, 4, &config, &redactor);
    assert!(
        summary["text"]
            .as_str()
            .unwrap()
            .contains("Repeated <b>5×</b>")
    );
    assert_eq!(summary["disable_notification"], true);
}

#[test]
fn level_chat_overrides_the_default() {
    let mut config = TelegramLoggerConfig {
        chat: Some(Chat::new("main")),
        ..TelegramLoggerConfig::default()
    };
    config.chats.insert(Level::WARN, Chat::new("alerts"));
    assert_eq!(config.chat_for(Level::WARN).unwrap().chat_id, "alerts");
    assert_eq!(config.chat_for(Level::ERROR).unwrap().chat_id, "main");
}

#[test]
fn layer_queues_events_once_per_group() {
    let config = TelegramLoggerConfig::default();
    let (sender, mut receiver) = mpsc::channel(16);
    let layer = TelegramLayer::new(config.clone(), Arc::new(Gate::new(&config)), sender);
    let subscriber = tracing_subscriber::registry().with(layer);

    tracing::subscriber::with_default(subscriber, || {
        tracing::warn!("below the level");
        for id in 0..3 {
            tracing::error!(user_id = id, "User {id} not found");
        }
    });

    let Ok(Outgoing::Record(record)) = receiver.try_recv() else {
        panic!("expected one record");
    };
    assert_eq!(record.message, "User 0 not found");
    assert!(receiver.try_recv().is_err(), "repeats are deduplicated");
}
