use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tracing::Level;

use crate::layer::{Gate, Record};
use crate::{Chat, Outgoing, TelegramLoggerConfig};

const API: &str = "https://api.telegram.org";
const TEXT_MAX: usize = 4096;
const MESSAGE_MAX: usize = 1500;
const SECTION_MAX: usize = 1000;
const PLACEHOLDER: &str = "[REDACTED]";

/// Masks secrets in field values and free text.
pub struct Redactor {
    keys: Vec<String>,
    patterns: Vec<Regex>,
}

impl Redactor {
    #[must_use]
    pub fn new(config: &TelegramLoggerConfig) -> Self {
        // Bot tokens are always masked, whatever the configured patterns.
        static BOT_TOKEN: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?:(?<safe>api\.telegram\.org/(?:file/)?bot)|\b)\d{5,}:[A-Za-z0-9_-]{30,}")
                .expect("valid pattern")
        });
        Self {
            keys: config.redact.iter().map(|key| key.to_lowercase()).collect(),
            patterns: std::iter::once(BOT_TOKEN.clone())
                // ponytail: invalid custom patterns are skipped, not fatal.
                .chain(
                    config
                        .redact_value_patterns
                        .iter()
                        .filter_map(|pattern| Regex::new(pattern).ok()),
                )
                .collect(),
        }
    }

    /// Mask matches of the value patterns, keeping a `(?<safe>..)` group.
    #[must_use]
    pub fn text(&self, value: &str) -> String {
        self.patterns
            .iter()
            .fold(value.to_owned(), |text, pattern| {
                pattern
                    .replace_all(&text, |caps: &regex::Captures<'_>| {
                        format!(
                            "{}{PLACEHOLDER}",
                            caps.name("safe").map_or("", |safe| safe.as_str())
                        )
                    })
                    .into_owned()
            })
    }

    /// Mask a field: by key fragment, else by value patterns.
    #[must_use]
    pub fn field(&self, key: &str, value: &str) -> String {
        let key = key.to_lowercase();
        if self
            .keys
            .iter()
            .any(|needle| !needle.is_empty() && key.contains(needle.as_str()))
        {
            PLACEHOLDER.to_owned()
        } else {
            self.text(value)
        }
    }
}

fn truncate(value: &str, max: usize) -> String {
    if value.chars().count() <= max {
        value.to_owned()
    } else {
        value
            .chars()
            .take(max - 1)
            .chain(std::iter::once('…'))
            .collect()
    }
}

/// Escape for Telegram's HTML parse mode.
fn e(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn emoji(level: Level) -> &'static str {
    match level {
        Level::ERROR => "🔥",
        Level::WARN => "⚠️",
        Level::INFO => "💡",
        _ => "🐛",
    }
}

/// The `sendMessage` body for a record (`repeats` > 0 makes it a dedup summary).
#[must_use]
pub fn payload(
    record: &Record,
    chat: &Chat,
    repeats: u32,
    config: &TelegramLoggerConfig,
    redactor: &Redactor,
) -> Value {
    let name = config.name.as_deref().unwrap_or("Log");
    let title = format!("{} {} · {name}", emoji(record.level), record.level);

    let text = if repeats > 0 {
        format!(
            "🔁 <b>{}</b>\nRepeated <b>{}×</b> within the last {}s (grouped).",
            e(&title),
            repeats + 1,
            config.dedup_window.as_secs()
        )
    } else {
        let foot = format!(
            "\n\n<i>{}</i>",
            e(&laravel::time::Timestamp::now()
                .strftime("%Y-%m-%d %H:%M:%S UTC")
                .to_string())
        );
        let mut text = format!(
            "<b>{}</b>\n{}",
            e(&title),
            e(&truncate(&redactor.text(&record.message), MESSAGE_MAX))
        );
        if let Some(mention) = config
            .mentions
            .get(&record.level)
            .map(|m| m.trim())
            .filter(|m| !m.is_empty())
        {
            text = format!("{}\n{text}", e(mention));
        }

        let location = match (&record.file, record.line) {
            (Some(file), Some(line)) => format!("{} @ {file}:{line}", record.target),
            _ => record.target.clone(),
        };
        let mut sections = vec![format!("<b>Location</b>\n<code>{}</code>", e(&location))];
        if !record.fields.is_empty() {
            let context: serde_json::Map<String, Value> = record
                .fields
                .iter()
                .map(|(key, value)| (key.clone(), Value::String(redactor.field(key, value))))
                .collect();
            let pretty = serde_json::to_string_pretty(&context).unwrap_or_default();
            sections.push(format!(
                "<b>Context</b>\n<pre><code class=\"language-json\">{}</code></pre>",
                e(&truncate(&pretty, SECTION_MAX))
            ));
        }
        // Add sections while the message stays under Telegram's 4096-char limit.
        for section in sections {
            let candidate = format!("{text}\n\n{section}");
            if (candidate.clone() + &foot).chars().count() > TEXT_MAX {
                break;
            }
            text = candidate;
        }
        text + &foot
    };

    let mut body = json!({
        "chat_id": chat.chat_id,
        "parse_mode": "HTML",
        "link_preview_options": { "is_disabled": true },
        "text": text,
    });
    if let Some(thread) = chat.thread_id {
        body["message_thread_id"] = json!(thread);
    }
    if repeats > 0 || config.silent.contains(&record.level) {
        body["disable_notification"] = json!(true);
    }
    body
}

/// Background task: send queued records and close dedup windows every second.
pub(crate) async fn deliver(
    mut receiver: mpsc::Receiver<Outgoing>,
    gate: Arc<Gate>,
    config: TelegramLoggerConfig,
) {
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(10))
        .build();
    let (Ok(client), Some(token)) = (client, config.token()) else {
        eprintln!("[telegram-logger] could not build the HTTP client; Telegram delivery is off");
        return;
    };
    let url = format!("{API}/bot{token}/sendMessage");
    let redactor = Redactor::new(&config);
    let mut tick = tokio::time::interval(Duration::from_secs(1));

    loop {
        let outgoing = tokio::select! {
            message = receiver.recv() => match message {
                Some(message) => vec![message],
                None => return,
            },
            _ = tick.tick() => gate
                .expired(Instant::now())
                .into_iter()
                .map(|(record, repeats)| Outgoing::Summary { record, repeats })
                .collect(),
        };
        for message in outgoing {
            let (record, repeats) = match message {
                Outgoing::Record(record) => (record, 0),
                Outgoing::Summary { record, repeats } => (record, repeats),
            };
            if let Some(chat) = config.chat_for(record.level) {
                let body = payload(&record, chat, repeats, &config, &redactor);
                send(&client, &url, &body, &redactor).await;
            }
        }
    }
}

/// POST with retries: 429 honours `parameters.retry_after`, 5xx/network back off, other 4xx give up.
async fn send(client: &reqwest::Client, url: &str, body: &Value, redactor: &Redactor) {
    let body = body.to_string();
    for backoff in [1, 5, 15, 0] {
        let response = client
            .post(url)
            .header("content-type", "application/json")
            .body(body.clone())
            .send()
            .await;
        let wait = match response {
            Ok(response) if response.status().is_success() => return,
            Ok(response) if response.status().as_u16() == 429 => {
                let header = response
                    .headers()
                    .get("retry-after")
                    .and_then(|value| value.to_str().ok()?.parse::<f64>().ok());
                let json = response.text().await.ok().and_then(|text| {
                    serde_json::from_str::<Value>(&text).ok()?["parameters"]["retry_after"].as_f64()
                });
                json.or(header)
                    .map_or(backoff, |seconds| seconds.ceil().clamp(1.0, 60.0) as u64)
            }
            Ok(response) if response.status().is_client_error() => {
                eprintln!(
                    "[telegram-logger] {} rejected the message: HTTP {}",
                    redactor.text(url),
                    response.status()
                );
                return;
            }
            Ok(_) | Err(_) => backoff,
        };
        if wait == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_secs(wait)).await;
    }
    eprintln!(
        "[telegram-logger] gave up sending to {} after retries",
        redactor.text(url)
    );
}
