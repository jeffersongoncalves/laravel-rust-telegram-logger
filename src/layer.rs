use std::collections::HashMap;
use std::fmt;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use regex::Regex;
use tokio::sync::mpsc;
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::Layer;
use tracing_subscriber::layer::Context;

use crate::{Outgoing, TelegramLoggerConfig};

/// What makes two events "the same error".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Grouping {
    /// Level + source file + line of the log call (the closest thing to PHP's exception file:line).
    Callsite,
    /// Message text only.
    Message,
    /// Level + message text.
    LevelMessage,
}

/// A captured log event.
#[derive(Debug, Clone)]
pub struct Record {
    pub level: Level,
    pub target: String,
    pub file: Option<String>,
    pub line: Option<u32>,
    pub message: String,
    pub fields: Vec<(String, String)>,
}

/// Group key of a record.
#[must_use]
pub fn fingerprint(record: &Record, grouping: Grouping, normalize: bool) -> u64 {
    let message = || {
        if normalize {
            normalized(&record.message)
        } else {
            record.message.clone()
        }
    };
    let mut hasher = DefaultHasher::new();
    match grouping {
        Grouping::Callsite => (record.level.as_str(), &record.file, record.line).hash(&mut hasher),
        Grouping::Message => message().hash(&mut hasher),
        Grouping::LevelMessage => (record.level.as_str(), message()).hash(&mut hasher),
    }
    hasher.finish()
}

/// Collapse volatile tokens (uuids, hashes, hex, numbers).
fn normalized(message: &str) -> String {
    static PATTERNS: LazyLock<[(Regex, &str); 4]> = LazyLock::new(|| {
        [
            (
                r"(?i)[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}",
                "{uuid}",
            ),
            (r"(?i)\b[0-9a-f]{16,}\b", "{hash}"),
            (r"(?i)0x[0-9a-f]+", "{hex}"),
            (r"\b\d+\b", "{n}"),
        ]
        .map(|(pattern, token)| (Regex::new(pattern).expect("valid pattern"), token))
    });
    PATTERNS
        .iter()
        .fold(message.to_owned(), |text, (pattern, token)| {
            pattern.replace_all(&text, *token).into_owned()
        })
}

struct Group {
    first: Instant,
    repeats: u32,
    record: Record,
}

#[derive(Default)]
struct State {
    minute_start: Option<Instant>,
    global: u32,
    per_fingerprint: HashMap<u64, u32>,
    groups: HashMap<u64, Group>,
}

/// Deduplication + rate limiting, shared by the layer and the delivery task.
pub struct Gate {
    window: Duration,
    summary: bool,
    global_limit: u32,
    fingerprint_limit: u32,
    state: Mutex<State>,
}

impl Gate {
    #[must_use]
    pub fn new(config: &TelegramLoggerConfig) -> Self {
        Self {
            window: config.dedup_window,
            summary: config.dedup_summary,
            global_limit: config.rate_limit_global,
            fingerprint_limit: config.rate_limit_per_fingerprint,
            state: Mutex::default(),
        }
    }

    /// Whether this occurrence should be sent now.
    ///
    /// # Panics
    ///
    /// When the state lock is poisoned.
    pub fn allow(&self, fingerprint: u64, record: &Record, now: Instant) -> bool {
        let mut state = self.state.lock().expect("gate lock");

        if !self.window.is_zero() {
            if let Some(group) = state.groups.get_mut(&fingerprint)
                && now.duration_since(group.first) < self.window
            {
                group.repeats += 1;
                return false;
            }
            state.groups.insert(
                fingerprint,
                Group {
                    first: now,
                    repeats: 0,
                    record: record.clone(),
                },
            );
        }

        if state
            .minute_start
            .is_none_or(|start| now.duration_since(start) >= Duration::from_secs(60))
        {
            state.minute_start = Some(now);
            state.global = 0;
            state.per_fingerprint.clear();
        }
        let used = state
            .per_fingerprint
            .get(&fingerprint)
            .copied()
            .unwrap_or(0);
        if (self.fingerprint_limit > 0 && used >= self.fingerprint_limit)
            || (self.global_limit > 0 && state.global >= self.global_limit)
        {
            return false;
        }
        state.global += 1;
        state.per_fingerprint.insert(fingerprint, used + 1);
        true
    }

    /// Close windows that have expired, returning the groups that had repeats.
    ///
    /// # Panics
    ///
    /// When the state lock is poisoned.
    pub fn expired(&self, now: Instant) -> Vec<(Record, u32)> {
        let mut state = self.state.lock().expect("gate lock");
        let mut closed = Vec::new();
        state.groups.retain(|_, group| {
            let open = now.duration_since(group.first) < self.window;
            if !open && self.summary && group.repeats > 0 {
                closed.push((group.record.clone(), group.repeats));
            }
            open
        });
        closed
    }
}

/// Captures events at or above the configured level and queues them for Telegram.
pub struct TelegramLayer {
    config: TelegramLoggerConfig,
    gate: std::sync::Arc<Gate>,
    sender: mpsc::Sender<Outgoing>,
}

impl TelegramLayer {
    #[must_use]
    pub fn new(
        config: TelegramLoggerConfig,
        gate: std::sync::Arc<Gate>,
        sender: mpsc::Sender<Outgoing>,
    ) -> Self {
        Self {
            config,
            gate,
            sender,
        }
    }

    fn ignored(&self, target: &str) -> bool {
        // The delivery itself must never feed back into Telegram.
        const ALWAYS: [&str; 6] = [
            env!("CARGO_CRATE_NAME"),
            "reqwest",
            "hyper",
            "h2",
            "rustls",
            "tokio",
        ];
        ALWAYS
            .iter()
            .copied()
            .chain(self.config.ignore_targets.iter().map(String::as_str))
            .any(|prefix| target.starts_with(prefix))
    }
}

impl<S: Subscriber> Layer<S> for TelegramLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let meta = event.metadata();
        if *meta.level() > self.config.level || self.ignored(meta.target()) {
            return;
        }

        let mut visitor = Fields::default();
        event.record(&mut visitor);
        let record = Record {
            level: *meta.level(),
            target: meta.target().to_owned(),
            file: meta.file().map(str::to_owned),
            line: meta.line(),
            message: visitor.message,
            fields: visitor.fields,
        };

        let key = fingerprint(&record, self.config.grouping, self.config.normalize);
        if self.gate.allow(key, &record, Instant::now()) {
            // Full queue or stopped worker: drop it, logging must never block or fail.
            let _ = self.sender.try_send(Outgoing::Record(record));
        }
    }
}

#[derive(Default)]
struct Fields {
    message: String,
    fields: Vec<(String, String)>,
}

impl Visit for Fields {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.push(field, value.to_owned());
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.push(field, format!("{value:?}"));
    }
}

impl Fields {
    fn push(&mut self, field: &Field, value: String) {
        if field.name() == "message" {
            self.message = value;
        } else {
            self.fields.push((field.name().to_owned(), value));
        }
    }
}
