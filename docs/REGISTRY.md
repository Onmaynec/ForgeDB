# Публикация Rust-пакетов ForgeDB

[Документация](README.md) · [ForgeDB](../README.md)

## Результат проверки имён

29.11.2026 проверены точные пути официального sparse index `https://index.crates.io/` (префиксы fo/rg и on/ma). HTTP 200 означает существующую запись, HTTP 404 — отсутствие записи на момент проверки (не резервирование имени).

| Исходный пакет | Индекс | Предложенное registry-имя | Индекс |
|---|---|---|---|
| forgedb-core | 404 | onmaynec-forgedb-core | 404 |
| forgedb-fs | 404 | onmaynec-forgedb-fs | 404 |
| forgedb-wal | 200 | onmaynec-forgedb-wal | 404 |
| forgedb-sstable | 404 | onmaynec-forgedb-sstable | 404 |
| forgedb-manifest | 404 | onmaynec-forgedb-manifest | 404 |
| forgedb | 200 | onmaynec-forgedb | 404 |
| forgedb-cli | 404 | onmaynec-forgedb-cli | 404 |

Прямое переименование исходного `[package].name` сломало бы Git-зависимости, поэтому оно не применяется. Источник и имя GitHub-репозитория сохраняются. Все исходные manifests имеют `publish = false`, чтобы не отправить пакет под чужим именем.

## Подготовка отдельной сборки

Используйте актуальный проверенный Git tag и новый каталог вне checkout:

```bash
python scripts/prepare_registry.py --check-names
python scripts/prepare_registry.py --out ../forgedb-registry
cd ../forgedb-registry
cargo metadata --locked --offline --no-deps --format-version 1
cargo test --locked --workspace --all-features
```

Скрипт формирует отдельные manifests с package names `onmaynec-*`, точными версиями внутренних зависимостей, aliases старых crate names и явными именами библиотек; сохраняет имя CLI `forgedb`. Данные, API и исходный checkout не меняются.

## Порядок публикации (после подтверждения прав и доступности имён)

1. onmaynec-forgedb-core
2. onmaynec-forgedb-fs
3. onmaynec-forgedb-wal
4. onmaynec-forgedb-sstable
5. onmaynec-forgedb-manifest
6. onmaynec-forgedb
7. onmaynec-forgedb-cli

Для каждого пакета: `cargo package -p <имя> --list`, `cargo publish -p <имя> --dry-run`, проверка содержимого и лицензии, затем намеренная публикация уполномоченным владельцем. Cargo registry должен проиндексировать зависимости перед следующим пакетом. При конфликте имени, ошибке dry-run или отсутствующем разрешении остановиться. Не использовать чужие имена, не помещать API-токены в файлы проекта.

Пакеты ещё не опубликованы. Пример будущей зависимости (только после фактической публикации):

```toml
[dependencies]
forgedb = { package = "onmaynec-forgedb", version = "1.0.1" }
```

Существующая зависимость сохраняется:

```toml
[dependencies]
forgedb = { git = "https://github.com/Onmaynec/ForgeDB.git", tag = "v1.0.1" }
```

[Задача #27](https://github.com/Onmaynec/ForgeDB/issues/27) закрыта как отложенная. Публикация и проверка установленного registry crate не выполнены; ограничение остаётся.
