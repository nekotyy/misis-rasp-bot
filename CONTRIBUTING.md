# Участие в разработке

Спасибо за интерес к MISIS Schedule Bot.

## Окружение

Нужны Rust stable, C-компилятор для SQLite и Docker для проверки compose.

```bash
git clone https://github.com/nekotyy/misis-rasp-bot.git
cd misis-rasp-bot
cp .env.example .env
cargo build
```

## Запуск

```bash
cargo run
```

Или в контейнерах:

```bash
docker compose up -d --build
```

Для nginx:

```bash
docker compose --profile nginx up -d
```

## Проверки

```bash
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --all-targets
docker compose config
```

## Ветки и коммиты

- `main` — стабильная;
- `development` — рабочая;
- сообщения коммитов — Conventional Commits, описание на русском;
- не коммитьте `.env`, `runtime/`, базы и сертификаты.

## Pull request

Опишите, что изменилось для пользователя и администратора, какие проверки прошли и какие ограничения остались. Новую логику сопровождайте тестом.
