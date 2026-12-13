# Восстановление ForgeDB

[Документация](README.md) · [ForgeDB](../README.md)

## Проверить архив после очистки

В PITR V2 откройте `pitr-segments` и проверьте `base_point`. Это минимальный
номер для `pitr-restore --point`. Более ранние точки восстановите из
сохранённой отдельно истории. После прерывания применим только видимый
HEAD. [Подробности и порядок проверки](PITR_RETENTION.md).

## Вернуться к точке до ошибки

Если архив PITR был подключён при записи, проверьте его через `pitr-info`,
выберите точку через `pitr-log` и восстановите в новый путь через
`pitr-restore`. Данные после HEAD не включаются в копию. При наличии
исходной базы сначала [сверьте хвост с WAL](POINT_IN_TIME_RECOVERY.md).

## Восстановить сохранённое поколение

В v1.8.0 выберите номер через `backup-list`, выполните `backup-verify`,
затем `backup-restore` в новый каталог вне репозитория. До публикации
движок открывает собранную БД read-only, проверяет журналы, все живые
SST и сверяет состав каждого семейства с INDEX. Повреждённые или пропущенные
зависимости приводят к ошибке. Автоматического перехода к более раннему
поколению нет. [Порядок действий после сбоя](INCREMENTAL_BACKUP.md).

## Авторитетное состояние

`CURRENT` указывает на активный MANIFEST. `ManifestState` определяет current/previous WAL, номера файлов, последний sequence и live SSTables в L0/L1+. Существование SST на диске само по себе не делает его live.

При открытии база получает эксклюзивный LOCK, проверяет IDENTITY и persisted versions, выполняет strict MANIFEST replay и подтверждает наличие MANIFEST-owned WAL/SST. Missing live file считается corruption, а не причиной создать пустую замену. Отсутствующий CURRENT допускает bootstrap только для нового каталога или однозначно незавершённой начальной инициализации (начальный MANIFEST snapshot и header-only WAL). Потерянный IDENTITY при существующих артефактах блокирует создание.

## WAL recovery

После проверки MANIFEST-owned файлов `previous WAL` восстанавливается в pending immutable memtable, `current WAL` — в mutable memtable. Каждый полный WAL frame проходит length, field, sequence, UUID и CRC32C validation до применения batch.

Применение одного `WriteBatch` атомарно: либо все операции кадра проходят preflight и replay, либо ни одна не становится видима.

Только физически неполный последний frame допускается как trailing partial. Writable open усекает такой хвост до последней проверенной границы; read-only open ничего не изменяет. Mid-file corruption и checksum mismatch полного кадра запрещают дальнейший replay. Sequence ranges должны строго возрастать внутри и между previous/current WAL, а также быть выше максимального sequence live SST. Gaps после `DisableWal` допустимы.

## MANIFEST V1 → V2

Writable open V1 сначала проверяет старое состояние, затем создаёт новый MANIFEST V2 snapshot под новым номером, синхронизирует файл и публикует `CURRENT`. Старый MANIFEST V1 не перезаписывается. Read-only open V1 не выполняет migration.

V1 reader не должен интерпретировать V2 как V1. Future versions отклоняются. Детали: [COMPATIBILITY.md](COMPATIBILITY.md) и [formats/MANIFEST_V2.md](formats/MANIFEST_V2.md).

## Flush и compaction crash boundaries

Flush резервирует номера и сохраняет отдельно current/previous WAL. До successful SST installation edit durable WAL продолжает быть источником recovery.

Для compaction:

1. reserved output numbers сохраняются до создания outputs;
2. outputs создаются и синхронизируются, но пока не считаются live;
3. один synced MANIFEST edit удаляет input references и добавляет output references;
4. новый `VersionSet` публикуется после durable installation.

Crash до installation сохраняет inputs authoritative; после него authoritative становятся outputs. Output SST без MANIFEST reference является orphan.

Неразмеченные, backup и user files не удаляются normal recovery.

## Durable retirement и GC

Перед удалением input references из MANIFEST ForgeDB записывает и синхронизирует retirement intent с UUID базы, file number, размером и CRC32C всего SST. До успешного MANIFEST installation файл остаётся live и не подлежит удалению. После installation GC требует отсутствие live reference, отсутствие pinned reader и совпадение fingerprint обычного файла (не symlink). После unlink каталог синхронизируется до удаления journal record. Ошибки unlink/sync оставляют evidence для retry, в том числе после restart. Повреждённый journal блокирует normal open. Несовпадение fingerprint блокирует удаление конкретного файла. Формат: [RETIREMENT_JOURNAL_V1](formats/RETIREMENT_JOURNAL_V1.md).

`gc --dry-run` показывает кандидатов без удаления; `gc --apply` явно разрешает удаление только доказанных SST и возвращает ненулевой код при blocked/failed candidates. Обе команды используют эксклюзивный LOCK и работают offline. Режим apply открывает writable DB, поэтому возможны обычные recovery tail repairs. GC не удаляет неизвестные orphan SST, старые MANIFEST, backup и временные файлы. Ручное редактирование каталога при открытой базе не поддерживается.

## MANIFEST checkpoint

`Database::checkpoint_manifest()` / `forgedb checkpoint ./db` под write gate резервирует новый номер durable edit в старом MANIFEST, записывает полный V2 snapshot в новый файл, выполняет file sync и directory sync, затем публикует CURRENT через atomic rename и directory sync. После успешного переключения append продолжается в новом MANIFEST. Если результат переключения неопределён из-за I/O failure, writer прекращает записи до повторного открытия. Старый MANIFEST остаётся на диске. Checkpoint не изменяет WAL layout, sequence или snapshot visibility и не запускается автоматически.

## Диагностика

`file_inventory()` показывает live, obsolete, orphan, temporary и unknown файлы. `verify(VerifyOptions::quick())` проверяет метаданные и топологию, `deep()` дополнительно читает live SST entries/blocks. Проверка не изменяет базу.

CLI:

```bash
forgedb inventory ./db
forgedb verify ./db --deep
forgedb inspect recovery-plan ./db
forgedb recovery-plan ./db
forgedb stats ./db
forgedb doctor ./db --deep
forgedb gc ./db --dry-run
```

Recovery plan и stats используют одни read-only диагностики: physical/valid bytes, число MANIFEST edits, WAL frames/operations, sequence range, partial tails и retirement records. Полный повреждённый frame возвращает ошибку, а не оптимистичный план. Это preflight с default options, не гарантия успешного open при иных memory/resource limits. LOCK может быть создан, если отсутствует.

Подробная классификация: [FILE_INVENTORY_AND_VERIFY.md](FILE_INVENTORY_AND_VERIFY.md). Salvage повреждённых баз пока отсутствует.

## Границы гарантий

Автоматические tests включают повторное открытие, seeded batch model, deterministic parser mutations (WAL/SST/MANIFEST/archive), внедрённые ошибки write/sync/truncate/rename/unlink/directory sync и аварийный выход subprocess на семи storage boundaries. Модель потери несинхронизированного WAL suffix проверяет атомарность, но не симулирует все возможные нарушения порядка записи. Эти проверки не равнозначны подтверждённой устойчивости к произвольному power loss, неисправности накопителя или OS crash. Durability зависит от режима записи и поведения файловой системы: [DURABILITY.md](DURABILITY.md).

## Фоновая работа v1.3.0

Отмена до SST/MANIFEST installation сохраняет исходное authoritative состояние: для rotated flush — previous/current WAL, для compaction — live inputs. Reserved output numbers не переиспользуются, unproven outputs остаются orphan. Очередь не persisted, при новом open debt переоценивается. Подробности: [BACKGROUND_ENGINE.md](BACKGROUND_ENGINE.md).


## Диагностика Column Families (v1.4.1)

`forgedb doctor <каталог> --deep` проверяет default и все зарегистрированные
families. Ошибка открытия или проверки дочерней базы содержит ID и имя family;
общий `status: OK` выводится только после успешной проверки и закрытия группы.

Отсутствие REGISTRY при наличии артефактов CF или REGISTRY.tmp считается неоднозначным
состоянием. ForgeDB не создаёт новый пустой реестр и не удаляет такие файлы.
Сохраните копию закрытого каталога и восстановите подтверждённый REGISTRY из
независимой резервной копии либо исследуйте данные в отдельной копии.

## Машинная диагностика (v1.5.0)

`forgedb doctor ./data --deep --json` возвращает один JSON-объект, включая структурированную ошибку при неуспехе. [Контракт и схема](DIAGNOSTICS_JSON.md).
