import { repo, blob, guide, examples, highlight, recovery } from './examples.mjs'
import { icon } from './icons.mjs'

const copy = t => `<button type="button" class="copy" aria-label="${t('Скопировать код','Copy code')}" title="${t('Скопировать код','Copy code')}">${icon('copy',18)}${icon('check',18)}</button>`

export function quickstart(t) {
  const snippets = examples(t)
  return `<section id="start" class="section">
    <div class="wrap split steps">
      <div class="intro">
        <h2>${t('Быстрый старт','Quick start')}<span class="cursor">_</span></h2>
        ${snippets.map(({id, intro, install, note})=>`
          <div data-steps="${id}">
            <p>${intro}</p>
            ${install ? `<div class="command"><code>${install}</code>${copy(t)}</div>` : ''}
            <p class="note">${note}</p>
          </div>`).join('')}
        <a class="text-link" href="${guide('QUICKSTART')}">${t('Руководство по запуску','Setup guide (RU)')} ${icon('external',16)}</a>
      </div>
      <div class="console">
        <div class="bar">
          <div class="tabs" role="group" aria-label="${t('Выберите пример','Choose an example')}">
            ${snippets.map(({id, name, icon:kind},i)=>`<button data-example="${id}" aria-pressed="${i===0}" aria-controls="code-${id}">${icon(kind,18)}${name}</button>`).join('')}
          </div>
          ${copy(t)}
        </div>
        ${snippets.map(({id,name,code})=>`<pre tabindex="0" aria-label="${name}" id="code-${id}"><code>${highlight(code)}</code></pre>`).join('')}
      </div>
    </div>
  </section>`
}

export function architecture(t) {
  const parts = [
    ['journal', 'WAL', 'WRITE_PATH', t('Журнал записи','Write-ahead log'),
      t('В режиме Sync движок сначала сохраняет пакет в журнале на диске. Только после этого читатели видят новые значения.',
        'With Sync, ForgeDB syncs the entire batch to the on-disk log before readers can see the new values.')],
    ['versions', 'MVCC', 'SNAPSHOTS_AND_MVCC', t('Снимки данных','Snapshots'),
      t('Пока приложение обновляет ключи, читатель может работать со снимком. Значения в нём остаются такими, какими были в момент создания.',
        'Readers can hold a snapshot while your app updates keys. Each read sees the same versions as when the snapshot was taken.')],
    ['layers', 'LSM', 'READ_PATH', t('Поиск по ключу','Key lookups'),
      t('Поиск начинается в памяти. На диске фильтры Блума и индексы помогают пропустить файлы и блоки, в которых нет нужного ключа.',
        'Lookups start in memory. On disk, Bloom filters and indexes help skip files and blocks that cannot contain the key.')],
  ]
  return `<section id="engine" class="section">
    <div class="wrap">
      <div class="row"><h2>${t('Как работает ForgeDB', 'Inside ForgeDB')}</h2>
        <a class="text-link" href="${guide('ARCHITECTURE')}">${t('Архитектура движка', 'Architecture guide (RU)')} ${icon('external',16)}</a>
      </div>
      <div class="features">
        ${parts.map(([kind, abbr, doc, name, desc])=>`<a href="${guide(doc)}" class="feature">
          <div>${icon(kind,24)}${abbr}${icon('external',17)}</div>
          <h3>${name}</h3>
          <p>${desc}</p>
        </a>`).join('')}
      </div>
      <div class="split lab">
        <div class="intro">
          <span class="eyebrow">${icon('history',18)} ${t('Пример восстановления', 'Recovery example')} · PITR</span>
          <h3>${t('Верните удалённый ключ', 'Recover a deleted key')}</h3>
          <p>${t('Покупатель оплатил заказ, а затем кто-то удалил запись. Выберите точку восстановления и посмотрите, какое значение попадёт в копию базы.',
                 'A customer paid for an order, then someone deleted the record. Select a recovery point to see what the restored copy would contain.')}</p>
          <p class="note">${t('Для проверки запустите команды в пустой папке с CLI в PATH. Подключайте архив при каждой записи. Восстановление создаёт новую папку.',
                              'To try it, run the commands in an empty folder with the CLI in PATH. Attach the archive on every write. Recovery creates a new folder.')}</p>
          <a class="text-link" href="${guide('POINT_IN_TIME_RECOVERY')}">${t('Подробнее о PITR', 'PITR guide (RU)')} ${icon('external',16)}</a>
        </div>
        <div class="console timeline">
          <div class="track" role="group" aria-label="${t('Точка восстановления','Recovery point')}">
            ${[t('Создан','Created'), t('Оплачен','Paid'), t('Удалён','Deleted')].map((state,i)=>`
              <button data-point="${i}" aria-pressed="${i===1}"><span>0${i}</span>${state}</button>`).join('')}
          </div>
          <div class="bar"><span>CLI</span>${copy(t)}</div>
          <pre tabindex="0" aria-label="PITR"><code>${highlight(recovery(1)).replace('class="num">1<', 'class="num" data-recovery-point>1<')}</code></pre>
          <div class="result" aria-live="polite">${icon('terminal',18)}order <span>→</span>
            <strong data-null="${t('ключ отсутствует','key missing')}">paid</strong></div>
        </div>
      </div>
    </div>
  </section>`
}

export function documentation(t) {
  const docs = [
    ['QUICKSTART','Библиотека и CLI','Library and CLI','setup cargo windows linux rust'],
    ['FQL','Команды FQL','FQL commands','shell query'],
    ['OPTIONS','Параметры движка','Engine configuration','config options'],
    ['TRANSACTION_ENGINE_II','Транзакции и изоляция','Transactions and isolation','savepoint serializable'],
    ['DURABILITY','Гарантии записи','Write durability','wal sync'],
    ['CACHE_AND_PERFORMANCE','Кэш и чтение','Cache and reads','cache sst lsm'],
    ['CONSISTENT_BACKUP','Резервные копии','Backups','backup экспорт'],
    ['PITR_RETENTION','Ротация журналов PITR','PITR log rotation','pitr recovery'],
    ['RECOVERY','Диагностика и восстановление','Diagnostics and recovery','doctor восстановление'],
    ['RESOURCE_GOVERNOR','Лимиты ресурсов','Resource limits','memory ram память'],
    ['COMPATIBILITY','Совместимость форматов','Format compatibility','migration sstable'],
    ['BENCHMARK_ENGINES','Методика бенчмарков','Benchmark methodology','performance скорость тесты'],
  ]
  const search = t('Найти руководство','Find a guide')
  return `<section id="docs" class="section">
    <div class="wrap">
      <div class="row">
        <h2>${t('Документация','Documentation')}</h2>
        <label class="search">${icon('search',18)}<input type="search" placeholder="${search}" aria-label="${search}"></label>
      </div>
      <p>${t('Руководства и примеры из репозитория ForgeDB.', 'The full guides and examples on GitHub are written in Russian.')}</p>
      <div class="guides">
        ${docs.map(([path, ru, en, keywords])=>`<a data-search="${path} ${ru} ${en} ${keywords}" href="${guide(path)}">${t(ru,en)} ${icon('external',16)}</a>`).join('')}
      </div>
      <p class="empty" role="status" hidden>${t('Совпадений нет. Попробуйте другое слово или откройте оглавление.', 'No matches. Try another word or open the full documentation.')}</p>
      <a class="text-link" href="${guide('README')}">${t('Все разделы документации', 'All guides (RU)')} ${icon('arrow',17)}</a>
    </div>
  </section>`
}

export function community(t) {
  return `<section id="community" class="section">
    <div class="wrap">
      <span class="eyebrow">${icon('branch',18)} Open source · MIT</span>
      <h2>${t('Участвуйте в разработке', 'Contribute to ForgeDB')}</h2>
      <p>${t('Начните с небольшого изменения. Уточните пример, добавьте тест или опишите, как ведёт себя ForgeDB под вашей нагрузкой.',
             'Start small. Clarify an example, add a test or report how ForgeDB handles your workload.')}</p>
      <div class="actions">
        <a class="button primary" href="${repo}/issues">${icon('github')} ${t('Открытые задачи','Open issues')}</a>
        <a class="button" href="${blob}/CONTRIBUTING.md">${t('Как внести вклад','Contributor guide (RU)')} ${icon('external',17)}</a>
      </div>
      <a class="text-link" href="${repo}/discussions">${icon('chat',18)} ${t('Обсудить идею на GitHub', 'Discuss an idea on GitHub')}</a>
    </div>
  </section>`
}
