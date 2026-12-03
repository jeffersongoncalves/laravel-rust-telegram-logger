![Laravel Rust Telegram Logger](banners/laravel-rust-telegram-logger.png)

# Laravel Rust Telegram Logger

[![Release](https://img.shields.io/github/v/release/jeffersongoncalves/laravel-rust-telegram-logger?style=flat-square)](https://github.com/jeffersongoncalves/laravel-rust-telegram-logger/releases)
[![Tests](https://img.shields.io/github/actions/workflow/status/jeffersongoncalves/laravel-rust-telegram-logger/tests.yml?branch=main&label=tests&style=flat-square)](https://github.com/jeffersongoncalves/laravel-rust-telegram-logger/actions/workflows/tests.yml)
[![License](https://img.shields.io/github/license/jeffersongoncalves/laravel-rust-telegram-logger?style=flat-square)](LICENSE.md)

Send [Laravel for Rust](https://laravel.com/rust) logs to a Telegram chat through a bot. A `tracing` layer with error grouping, deduplication (plus a "repeated N×" summary), rate limiting, redaction, per-level chats and forum topics, mentions, silent levels and background delivery with 429/5xx retries.

Rust port of [jeffersongoncalves/laravel-telegram-logger](https://github.com/jeffersongoncalves/laravel-telegram-logger).

> Laravel for Rust is in beta (0.x). This crate follows it and may break with it until 1.0.

## Installation

```toml
[dependencies]
laravel-rust-telegram-logger = { git = "https://github.com/jeffersongoncalves/laravel-rust-telegram-logger" }
```

```rust
Application::configure()
    .with_providers(|providers| {
        providers.add(laravel_rust_telegram_logger::TelegramLoggerServiceProvider);
    })
```

Without a bot token and chat id the provider registers nothing, so local and test runs stay silent.

## Configuration

| Env | Default | Meaning |
|---|---|---|
| `LOG_TELEGRAM_BOT_TOKEN` | — | Bot token from [@BotFather](https://t.me/BotFather) |
| `LOG_TELEGRAM_CHAT_ID` | — | Chat, group or channel id (e.g. `-1001234567890`) |
| `LOG_TELEGRAM_THREAD_ID` | — | Forum topic id (optional) |
| `LOG_TELEGRAM_LEVEL` | `error` | Lowest level sent |
| `TELEGRAM_LOGGER_DEDUP_WINDOW` | `300` | Seconds a group stays deduplicated, `0` = off |
| `TELEGRAM_LOGGER_RATE_GLOBAL_MAX` | `30` | Messages per minute app-wide, `0` = unlimited |

Everything else lives on `TelegramLoggerConfig` (override it in your config section):

```rust
use laravel_rust_telegram_logger::{Chat, Grouping, TelegramLoggerConfig};
use tracing::Level;

let mut config = TelegramLoggerConfig::default();
config.chats.insert(Level::ERROR, Chat::new("-100777").thread(42)); // per-level chat/topic
config.mentions.insert(Level::ERROR, "@devops_lead".into());
config.silent.push(Level::WARN);                                    // no notification sound
config.grouping = Grouping::LevelMessage;                           // Callsite | Message | LevelMessage
config.redact.push("cpf".into());
config.ignore_targets.push("sqlx".into());
```

## How it behaves

- **Message**: HTML (`parse_mode=HTML`) with title, message, location (`target @ file:line`) and redacted fields as JSON, kept under Telegram's 4096-char limit.
- **Grouping**: by callsite (level + file + line) by default; numbers, UUIDs and hashes are stripped when grouping by message.
- **Deduplication**: the first event of a group goes out, repeats within the window are counted and a silent "🔁 repeated N×" summary follows when the window closes.
- **Rate limit**: 1 message per group and 30 app-wide per minute by default (Telegram allows about 20/min per group).
- **Redaction**: field names containing `password`, `secret`, `token`, `authorization`, `api_key`; bearer tokens, JWTs, secret query params and bot tokens anywhere in the text.
- **Delivery**: a background task; 429 honours `retry_after`, 5xx/network errors retry at 1s/5s/15s, other 4xx give up. Logging never blocks a request.

## Testing

```bash
cargo test
```

## License

The MIT License (MIT). See [LICENSE](LICENSE.md).
