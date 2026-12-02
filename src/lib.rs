//! Send Laravel for Rust logs to a Telegram chat through a bot.
//!
//! A `tracing` layer with error grouping, deduplication (plus a "repeated N×" summary), rate
//! limiting, redaction, per-level chats/forum topics, mentions, silent levels and background
//! delivery with 429/5xx retries. Without a bot token and chat it registers nothing, so local
//! and test runs stay silent.

mod layer;
mod telegram;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use laravel::config::{Config, Env};
use laravel::container::{Container, Registrar};
use laravel::foundation::ServiceProvider;
use tokio::sync::mpsc;
use tracing::Level;

pub use layer::{Gate, Grouping, Record, TelegramLayer, fingerprint};
pub use telegram::{Redactor, payload};

/// Where a message goes: a chat and, for forum supergroups, a topic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chat {
    pub chat_id: String,
    pub thread_id: Option<i64>,
}

impl Chat {
    #[must_use]
    pub fn new(chat_id: impl Into<String>) -> Self {
        Self {
            chat_id: chat_id.into(),
            thread_id: None,
        }
    }

    #[must_use]
    pub fn thread(mut self, thread_id: i64) -> Self {
        self.thread_id = Some(thread_id);
        self
    }
}

/// Package config. Env vars set the common fields; override the rest in `with_config`.
#[derive(Debug, Clone)]
pub struct TelegramLoggerConfig {
    /// `LOG_TELEGRAM_BOT_TOKEN`. Empty = nothing is sent.
    pub token: Option<String>,
    /// Default chat: `LOG_TELEGRAM_CHAT_ID` + optional `LOG_TELEGRAM_THREAD_ID`.
    pub chat: Option<Chat>,
    /// Lowest level sent. `LOG_TELEGRAM_LEVEL`, default `error`.
    pub level: Level,
    /// Shown in the message title. Defaults to `APP_NAME`.
    pub name: Option<String>,
    /// What makes two events "the same error".
    pub grouping: Grouping,
    /// Strip numbers, UUIDs and hashes from messages before grouping.
    pub normalize: bool,
    /// Only the first event of a group is sent within this window.
    /// `TELEGRAM_LOGGER_DEDUP_WINDOW` (seconds), default 300, 0 = off.
    pub dedup_window: Duration,
    /// Send "🔁 repeated N×" when a window with repeats closes.
    pub dedup_summary: bool,
    /// Max messages per minute app-wide. `TELEGRAM_LOGGER_RATE_GLOBAL_MAX`, default 30,
    /// 0 = unlimited (Telegram allows ~20/min per group).
    pub rate_limit_global: u32,
    /// Max messages per minute for one group, default 1, 0 = unlimited.
    pub rate_limit_per_fingerprint: u32,
    /// Route a level to its own chat/topic.
    pub chats: HashMap<Level, Chat>,
    /// Prefix a level's messages, e.g. `@devops_lead`.
    pub mentions: HashMap<Level, String>,
    /// Levels sent with `disable_notification`.
    pub silent: Vec<Level>,
    /// Case-insensitive field-name fragments whose values are masked.
    pub redact: Vec<String>,
    /// Regexes matched against values and the message; a `(?<safe>..)` group is kept.
    pub redact_value_patterns: Vec<String>,
    /// Event targets never sent (prefix match). The HTTP stack is always ignored.
    pub ignore_targets: Vec<String>,
}

impl Default for TelegramLoggerConfig {
    fn default() -> Self {
        Self {
            token: None,
            chat: None,
            level: Level::ERROR,
            name: None,
            grouping: Grouping::Callsite,
            normalize: true,
            dedup_window: Duration::from_secs(300),
            dedup_summary: true,
            rate_limit_global: 30,
            rate_limit_per_fingerprint: 1,
            chats: HashMap::new(),
            mentions: HashMap::new(),
            silent: Vec::new(),
            redact: [
                "password",
                "secret",
                "token",
                "authorization",
                "api_key",
                "apikey",
            ]
            .map(String::from)
            .to_vec(),
            redact_value_patterns: vec![
                r"(?i)(?<safe>bearer\s+)[a-z0-9._~+/=-]+".into(),
                r"eyJ[\w-]+\.[\w-]+\.[\w-]+".into(),
                r"(?i)(?<safe>[?&](?:token|key|secret|signature|password)=)[^&\s]+".into(),
            ],
            ignore_targets: Vec::new(),
        }
    }
}

impl TelegramLoggerConfig {
    /// The chat for a level, falling back to `chat`.
    #[must_use]
    pub fn chat_for(&self, level: Level) -> Option<&Chat> {
        self.chats
            .get(&level)
            .or(self.chat.as_ref())
            .filter(|chat| !chat.chat_id.is_empty())
    }

    fn token(&self) -> Option<&str> {
        self.token
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
    }

    fn enabled(&self) -> bool {
        self.token().is_some()
            && (self.chat.as_ref().is_some_and(|c| !c.chat_id.is_empty())
                || self.chats.values().any(|c| !c.chat_id.is_empty()))
    }
}

/// What the worker sends.
#[derive(Debug)]
pub enum Outgoing {
    Record(Record),
    Summary { record: Record, repeats: u32 },
}

/// Holds the receiving end until `boot` starts the delivery task on the runtime.
struct Worker {
    receiver: Mutex<Option<mpsc::Receiver<Outgoing>>>,
    gate: Arc<Gate>,
    config: TelegramLoggerConfig,
}

/// Registers the Telegram layer when a bot token and chat are configured.
pub struct TelegramLoggerServiceProvider;

impl ServiceProvider for TelegramLoggerServiceProvider {
    fn config(&self, config: &mut Config, env: &Env) {
        let defaults = TelegramLoggerConfig::default();
        let chat = env
            .get::<String>("LOG_TELEGRAM_CHAT_ID")
            .filter(|id| !id.is_empty())
            .map(|id| Chat {
                chat_id: id,
                thread_id: env.get("LOG_TELEGRAM_THREAD_ID"),
            });
        config.set(TelegramLoggerConfig {
            token: env
                .get::<String>("LOG_TELEGRAM_BOT_TOKEN")
                .filter(|t| !t.is_empty()),
            chat,
            level: env.get("LOG_TELEGRAM_LEVEL").unwrap_or(defaults.level),
            dedup_window: env
                .get("TELEGRAM_LOGGER_DEDUP_WINDOW")
                .map_or(defaults.dedup_window, Duration::from_secs),
            rate_limit_global: env
                .get("TELEGRAM_LOGGER_RATE_GLOBAL_MAX")
                .unwrap_or(defaults.rate_limit_global),
            ..defaults
        });
    }

    fn register(&self, app: &mut Registrar) {
        let mut config = app.config().section::<TelegramLoggerConfig>().clone();
        if !config.enabled() {
            return;
        }
        if config.name.is_none() {
            config.name = Some(app.config().app.name.clone());
        }

        // ponytail: bounded queue, events past 256 pending are dropped (rate limit keeps it far below).
        let (sender, receiver) = mpsc::channel(256);
        let gate = Arc::new(Gate::new(&config));
        app.logging().layer(TelegramLayer::new(
            config.clone(),
            Arc::clone(&gate),
            sender,
        ));
        app.instance(Worker {
            receiver: Mutex::new(Some(receiver)),
            gate,
            config,
        });
    }

    async fn boot(&self, app: &Container) -> laravel::Result<()> {
        if !app.config().section::<TelegramLoggerConfig>().enabled() {
            return Ok(());
        }
        let worker = app.resolve::<Worker>().await?;
        let receiver = worker.receiver.lock().expect("worker lock").take();
        if let Some(receiver) = receiver {
            tokio::spawn(telegram::deliver(
                receiver,
                Arc::clone(&worker.gate),
                worker.config.clone(),
            ));
        }
        Ok(())
    }
}
