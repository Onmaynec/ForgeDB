# Performance Engine II — ForgeDB v1.4.0

[Документация](README.md) · [ForgeDB](../README.md)

Цель — ускорить hot paths без изменения публичных гарантий WAL/SST/MANIFEST. Старые форматы и способы открытия базы сохраняются.

Run the [binary prefix and MultiGet example](../crates/forgedb/examples/prefix_multiget.rs):

```sh
cargo run --locked -p forgedb --example prefix_multiget
```

Expected output:

```text
prefix: [ff, 00] = first
prefix: [ff, 01] = second
multi_get: second
multi_get: <missing>
multi_get: first
multi_get: second
```

## Групповой WAL commit

```rust
use forgedb::{BackgroundOptions, Database, GroupCommitOptions, Options, WriteOptions};

fn main() -> forgedb::Result<()> {
    let db = Database::open_background("./data", Options::default(), BackgroundOptions::default())?
        .with_group_commit(GroupCommitOptions::default())?;
    db.put(b"key", b"value", WriteOptions::sync())?;
    println!("{:?}", db.group_commit_stats());
    db.close()
}
```

- `with_group_commit` принимает открытый writable handle по значению; работает с обычным и фоновым open. CLI и существующие opens остаются прежними. Транзакционный commit не группируется: его conflict validation и WAL append сохраняют единый write gate. NoSync и DisableWal также не входят в очередь.
- Участвуют concurrent Sync put/delete/write. Caller-leader собирает не более `max_requests` (2–1024, default 32) и `max_bytes` (default 1 MiB) encoded payload; один активный group и не более одного bounded waiting group. Переполнение — прямой путь под прежним write gate. Caller-owned batches, объединённая копия и ожидающие прямую запись threads не входят в эту квоту; это не process RSS limit.
- Leader ждёт `max_delay` (0–10 ms, default 100 μs) перед drain. Остальные callers ждут результата, не фоновый acknowledgement. Фактическая задержка зависит от планировщика ОС. При одиночном writer окно может ухудшить latency.
- Валидные concurrent batches в порядке drain становятся **одним обычным WAL V1 frame**, с непрерывным диапазоном sequence numbers. Sync и publication уже существующим atomic preflight/append/apply path. После успешного sync возвращается успех всем участникам. При превышении aggregate batch limits или pre-WAL memtable admission выполняются individual writes. I/O error после попытки append/sync не повторяется; все участники получают ошибку, fatal writer остаётся fatal. Recovery может содержать весь неподтверждённый frame либо ни одной его операции; нельзя считать ошибку sync доказательством отсутствия записи.
- Перекрывающиеся calls могут переупорядочиваться относительно прямых записей/транзакций; завершённая операция предшествует следующей вызванной после её возврата. Ни один Sync caller не подтверждается раньше persisted WAL sync. Close не обязан завершать ещё не допущенную очередь: они получат Closed/ошибку при попытке записи. Не запускать новую запись в закрываемую базу.
- `GroupCommitStats`: groups, grouped_requests, avoided_syncs (расчётное число сэкономленных **per-batch** WAL sync, не полный счётчик системных fsync), bypassed_requests, queued_requests/bytes. Метрики не persist, другие fsync при flush/checkpoint не учитываются.

## Параллельные чтения и ограничение FD

Pool mutex защищает только LRU/admission/identity проверку при open. Native read callback выполняется после освобождения pool mutex. Arc pin не разрешает вытеснение активного handle; при исчерпании resident budget и отсутствии свободного victim следующий reader ждёт на Condvar, не открывая лишнего FD. Evict/cleanup ждёт освобождения pins; LOCK/VersionSet leases сохраняют право владения файлом. Unix использует `FileExt::read_at` с локальной позицией каждого reader (несколько reads одного SST могут выполняться параллельно). Windows и другие платформы используют per-file exclusive cursor lock, но разные SST читаются параллельно. Legacy `with_file` сохраняет сигнатуру и exclusive cursor access.

LRU: поиск oldest **unpinned** handle может пройти pinned prefix (worst O(N)); reopen header validation пока сериализована. Строгий resident FD cap включает все pinned handles. Read gauges показывают active callbacks и waiters на admission/per-file lock; это не счётчик физического дискового I/O. Структуры памяти caller, wal/manifest и validation opens не входят в pool capacity.

## Кэш, memtable, Bloom

- Decoded block cache: от 1 до 16 независимых LRU сегментов (один сегмент на 256 KiB до 16). Хэш включает physical path, file number и block index. Сумма фиксированных сегментных квот равна исходной byte capacity; oversized-for-segment blocks bypass. Из-за локальной eviction кэш может не использовать весь общий budget. Метрики — сумма отдельных снимков, не единый линейризуемый snapshot.
- `ReadOptions::fill_cache = false`: point read/MultiGet использует существующие hits, но не устанавливает новые blocks. Checksum validation не ослаблена.
- Mutable/immutable memtable lookup и conflict validation выполняют B-tree range seek по internal-key bound. Sorted data blocks ищут первое подходящее значение бинарным поиском по user key.
- Bloom filter V1 строится по уникальным sorted user keys, не по всем MVCC версиям. Bit count рассчитывается по уникальным ключам; hash ID, encoding и чтение прежних filters не меняются. False positive возможен; false negative для присутствующего ключа недопустим.

## Новые API чтения и bulk ingestion

```rust
# fn main() -> forgedb::Result<()> {
# let db = forgedb::Database::open("./data", forgedb::Options::default())?;
use forgedb::{ReadOptions, WriteOptions};

let snapshot = db.snapshot()?;
let values = db.multi_get(&[b"a".as_slice(), b"b", b"a"], ReadOptions::from_snapshot(&snapshot))?;
for entry in db.scan_prefix(b"account/", ReadOptions::default())? {
    let (key, value) = entry?;
}
for entry in db.scan_reverse(.., ReadOptions::default().with_limit(20))? {
    let (key, value) = entry?;
}
for entry in db.scan_prefetch(.., ReadOptions::default())? {
    let (key, value) = entry?;
}
let count = db.bulk_load((0_u32..100).map(|i| (i.to_be_bytes(), b"value")), WriteOptions::sync())?;
# Ok(())
# }
```

MultiGet валидирует все ключи, pin-ит один VersionSet и LOCK, захватывает видимую sequence и memtable results в одной state critical section. Sorted/deduplicated SST misses читаются вне mutex; исходный порядок, duplicates, tombstones, missing keys сохранены. Число keys ограничено max_batch_operations; память возвращаемых значений принадлежит caller. Это не multi-key transaction, не параллельный multi-read executor.

Prefix: binary lexicographic interval `[prefix,next_prefix)`, empty prefix — весь диапазон, all-FF prefix — unbounded upper end. Reverse: тот же range contract и lazy cursor, data block order обратный, версии каждого user key рассматриваются oldest→newest и сохраняется latest visible (включая tombstones), output descending. В пределах одного SST cross-block ordering и полная metadata validation проверяются при полном проходе; частичный scan по-прежнему не подменяет deep verify.

`scan_prefetch` читает максимум два смежных encoded data blocks общим positioned/read_exact запросом, если общий размер ≤128 KiB. Один дополнительный raw block удерживается до следующего шага, проверяется CRC/trailer при использовании; optional governor lease учитывает его размер, при отказе prefetch пропускается. Нет extra thread/FD, read-ahead не означает асинхронное ядро. Compaction и обычный scan не включают prefetch. Current memory/index leases сохраняются. Временные read/decode buffers не total RSS.

Bulk load: streaming iterable, ограниченный chunk до 1024 операций с учётом batch limits и локального memtable размера. Каждый chunk проходит обычный durable WriteBatch; **не атомарно для целого input**. При ошибке предыдущие chunks уже могут быть подтверждены. Shared governor по-прежнему может отклонить admission. Режим Sync/NoSync/DisableWal выбирает caller.

## Границы оптимизации

Долгий SST I/O не удерживает pool mutex; сегменты кэша независимы; подтверждённый group снижает число critical sections и sync. WAL preparation/append/sync/publication остаётся под state mutex для корректности rotation и видимости; нет parallel write installations, lock-free memtable или SST ingestion в обход WAL. Same-SST Windows I/O по-прежнему сериализован. Не заявляется универсальное ускорение, parity с зрелыми движками или power-loss proof. См. [benchmark](BENCHMARK_ENGINES.md), [ADR 0025](adr/0025-performance-engine-ii.md).
