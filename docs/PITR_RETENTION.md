# Ротация журналов и сроки хранения

[Документация](README.md) · [Основы PITR](POINT_IN_TIME_RECOVERY.md) · [Формат PITR V2](formats/PITR_V2.md) · [ADR 0035](adr/0035-pitr-retention.md)

В ForgeDB v1.10.0 можно ограничить каждый файл архивного журнала заданным
числом пакетов. Ротация происходит при записи. Отдельная команда позволяет
сократить историю по числу сегментов и времени. Она сохраняет все семейства
ключей и исходную нумерацию доступных точек.

## Вернуть заказ в состояние до удаления

Выполните пример в пустом каталоге. В PowerShell используйте `.\forgedb.exe`,
если исполняемый файл находится рядом.

```sh
forgedb put ./shop order pending --sync
forgedb pitr-init ./shop ./history --segment-points 2
forgedb put ./shop order paid --pitr ./history
forgedb put ./shop order shipped --pitr ./history
forgedb delete ./shop order --pitr ./history
forgedb pitr-segments ./history
forgedb pitr-prune ./history --keep-segments 1
forgedb pitr-prune ./history --keep-segments 1 --apply
forgedb pitr-restore ./history ./before-delete --point 2
forgedb get ./before-delete order
```

Команда `get` вернёт `shipped`. В первом сегменте хранились точки 1 и 2,
во втором — удаление в точке 3. После очистки точка 2 стала новой базовой
копией, точка 3 сохранилась в журнале. Точки 0 и 1 теперь недоступны.
При следующей записи в тот же архив появится точка 4.

## Как выбрать параметры

| Параметр | Действие |
|---|---|
| `pitr-init ... --segment-points N` | Создать PITR V2. Новый файл открывается перед записью следующего пакета после N точек. Одна транзакция с изменениями занимает одну точку |
| `pitr-segments <архив>` | Проверить всю историю и показать базовую точку, номера, время и объём каждого непустого сегмента |
| `pitr-prune ... --keep-segments K` | Защитить K последних непустых сегментов, включая текущий. K ≥ 1 |
| `--before-ms MS` | Дополнительно разрешить удаление только сегментов, у которых последняя метка строго меньше MS. При равенстве сегмент остаётся |
| `--expect-plan SHA256` | Сверить поле `plan` из предыдущего вывода. При изменении HEAD или правил остановиться |
| `--apply` | Повторить расчёт под эксклюзивной блокировкой, создать и проверить новый срез, опубликовать его и удалить заменённые файлы |

Без `--apply` команда только показывает план. Пустой архив и архив с K или
меньшим числом сегментов остаются без изменений. Условия количества и времени
действуют одновременно. Например, для хранения как минимум трёх сегментов
и всех записей за последние семь суток выполните в PowerShell следующий расчёт.

```powershell
$cutoff = [DateTimeOffset]::UtcNow.AddDays(-7).ToUnixTimeMilliseconds()
$policy = @("pitr-prune", ".\history", "--keep-segments", "3", "--before-ms", "$cutoff")
$preview = & .\forgedb.exe @policy
if ($LASTEXITCODE -ne 0) { throw "Не удалось проверить архив" }
$preview
if ($preview -notmatch 'plan=([0-9a-f]{64})$') { throw "Нет отпечатка плана" }
$plan = $Matches[1]
```

Сверьте `new_base_point` с самой ранней точкой, которая ещё нужна.
Для применения проверенного плана в том же сеансе PowerShell выполните
следующую команду.

```powershell
& .\forgedb.exe @policy --expect-plan $plan --apply
if ($LASTEXITCODE -ne 0) { throw "Проверьте состояние архива через pitr-segments" }
```

Значение `remove_log_bytes` учитывает записи исключаемых сегментов.
Фактическое изменение занятого места зависит также от размера нового среза.
Отпечаток связывает план с состоянием архива и правилами отбора. Без
`--expect-plan` новое обращение к CLI рассчитывает план заново.

## Rust API

Пример предполагает существующую закрытую базу `shop` и новый путь `history`.

```rust
use forgedb::{
    ColumnFamilies, ColumnFamilyId, Options, PitrLimits, PitrRetention, WriteOptions,
    apply_pitr_prune, create_segmented_pitr_archive, list_pitr_segments, plan_pitr_prune,
};

fn main() -> forgedb::Result<()> {
    let limits = PitrLimits::default();
    let options = Options::default();
    create_segmented_pitr_archive("shop", "history", 2, options.clone(), limits)?;
    let group = ColumnFamilies::open_with_pitr("shop", "history", options.clone(), limits)?;
    for value in ["paid", "shipped", "delivered"] {
        group.put(ColumnFamilyId::DEFAULT, b"order", value, WriteOptions::sync())?;
    }
    group.close()?;
    let policy = PitrRetention { keep_segments: 1, before_unix_ms: None };
    let plan = plan_pitr_prune("history", policy, options.clone(), limits)?;
    assert_eq!(plan.new_base_point, 2);
    apply_pitr_prune("history", &plan, options.clone(), limits)?;
    let inventory = list_pitr_segments("history", options, limits)?;
    assert_eq!((inventory.base_point, inventory.report.point), (2, 3));
    Ok(())
}
```

## Границы и восстановление после ошибки

- Закройте писателя до применения плана. Не запускайте восстановление
  параллельно с очисткой, иначе читатель прежнего HEAD может получить ошибку
  открытия уже удалённого файла. Исходная БД при очистке не нужна.
- При ненулевом `unsealed_bytes` остановите запись и откройте исходную базу
  с `--pitr` для [сверки хвоста с WAL](POINT_IN_TIME_RECOVERY.md).
  Пропуск, повреждение, чужой сегмент или устаревший план блокируют очистку.
- До изменения HEAD нужны свободное место под временную восстановленную БД
  и полный новый физический срез. Операция проверяет все сегменты. При
  нехватке места сохраните архив целиком на большем носителе.
- После прерывания выполните `pitr-segments`, восстановите нужные точки в
  новые каталоги и проверьте через `doctor --deep`. До замены HEAD действует
  прежняя история. После замены может действовать уже новый срез. Данные вне
  опубликованной истории могут занимать место после аварии. ForgeDB оставляет
  такие файлы для ручной проверки. Не удаляйте их по маске.
- Поддерживается до 65 536 непустых сегментов. `PitrLimits` по умолчанию
  ограничивает сохранённую часть журнала 10 млн пакетов и 1 ТиБ записей.
  Заголовки сегментов по 48 байт учитываются отдельно. Выбирайте N и K
  с запасом, чтобы до лимита помещалось больше K сегментов. При достижении
  предела новая запись отклоняется. Удаление никогда не запускается при записи.
- По умолчанию `pitr-init` сохраняет формат V1. Для перехода на V2 закройте
  писателя, завершите сверку старого архива и создайте отдельный архив с
  `--segment-points`. Нумерация новой истории начинается с нуля. Старый
  архив остаётся доступен для восстановления прежних точек.
