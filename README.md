# MISIS Schedule Bot (Rust)

Бот расписания колледжа и университета МИСИС: Telegram, VK, устойчивая очередь доставки, история расписания и Mini App API.

Сервис запускает HTTP-сервер, воркер outbox, планировщик, приёмники Telegram и VK в одном процессе. Приёмники работают в выделенном потоке и сдвигают позицию long poll только после записи ответов в outbox. Веб-админка не входит в Rust-версию: её маршруты отвечают 503, Mini App API работает. Python-реализация сохранена в ветках `archive/python-*`.

## Состав

```text
src/                бизнес-логика, хранение, Telegram/VK, Mini App API
tests/              интеграционные и smoke-тесты
schema.sql          схема SQLite для новых баз
deploy/nginx/       шаблоны nginx
miniapp_frontend/   React-клиент Mini App
docs/               план, журнал переноса и ADR
runtime/            рабочие данные контейнера (не коммитится)
```

## Запуск

```bash
cp .env.example .env
docker compose up -d --build
```

По умолчанию сервис слушает `127.0.0.1:8000`. Для nginx используйте профиль:

```bash
docker compose --profile nginx up -d
```

Локально:

```bash
cargo run
```

Для сборки SQLite нужен работающий C-компилятор.

## Проверки

```bash
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --all-targets
docker compose config
```

## База данных

`schema.sql` соответствует головной схеме Python `20261105_0007`. Rust принимает пустую базу, текущую схему и базы семи известных ревизий Python: недостающие таблицы, поля и индексы добавляются по `schema.sql`, `alembic_version` переводится в голову, данные не пересоздаются. Неизвестная версия отклоняется.

Перед переключением на рабочей базе сделайте снимок `runtime/` и проверьте откат по [docs/rust-migration-handoff.md](docs/rust-migration-handoff.md).

## Ограничения

- Фото-OCR через Gemini не перенесён. Импорт готового JSON расписания работает.
- Python-админка и RabbitMQ не используются; доставка идёт через SQLite outbox.
