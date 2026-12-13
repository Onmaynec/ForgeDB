export const repo = 'https://github.com/Onmaynec/ForgeDB'
export const version = process.env.FORGEDB_RELEASE || 'v1.10.0'
if (!/^v\d+\.\d+\.\d+$/.test(version)) throw Error('Expected a stable ForgeDB release tag')

export const release = `${repo}/releases/tag/${version}`
export const blob = `${repo}/blob/main`
export const guide = name => `${blob}/docs/${name}.md`

export function examples(t) {
  const windows = `forgedb-${version}-windows-x86_64.zip`
  const linux = `forgedb-${version}-linux-x86_64.tar.gz`
  const download = (file, label) => {
    const url = `${repo}/releases/download/${version}/${file}`
    return `<a href="${url}">${label}</a> ${t('и', 'and')} <a href="${url}.sha256">SHA-256</a>`
  }

  return [
    {
      id: 'rust', name: 'Rust', icon: 'rust',
      intro: t('В каталоге Rust-проекта подключите ForgeDB из Git.',
               'Open your Rust project and add ForgeDB from Git.'),
      install: `cargo add forgedb --git ${repo}.git --tag ${version}`,
      note: t('Вставьте пример в <code>src/main.rs</code> и выполните <code>cargo run</code>. Пакет <code>forgedb</code> на crates.io принадлежит другому проекту.',
              'Use this example in <code>src/main.rs</code> and run <code>cargo run</code>. The <code>forgedb</code> package on crates.io is a different project.'),
      code: `use forgedb::{Database, Options, Result, WriteOptions};

fn main() -> Result<()> {
    let db = Database::open("./data", Options::default())?;

    db.put(b"hello", b"world", WriteOptions::sync())?;
    assert_eq!(db.get(b"hello")?, Some(b"world".to_vec()));

    db.close()
}`
    },
    {
      id: 'windows', name: 'Windows', icon: 'windows',
      intro: t(`Скачайте ${download(windows, 'ZIP для Windows x64')}. Откройте PowerShell в папке загрузки.`,
               `Download the ${download(windows, 'Windows x64 ZIP')}. Open PowerShell in your download folder.`),
      note: t('Скрипт проверит архив, распакует CLI и запишет ключ <code>hello</code>. Команда <code>get</code> выведет <code>world</code>. Rust устанавливать не нужно.',
              'The script verifies the archive, extracts the CLI and writes the <code>hello</code> key. The <code>get</code> command prints <code>world</code>. No Rust installation required.'),
      code: `$archive = "${windows}"
$hash = (Get-Content "$archive.sha256").Split(" ")[0]
if ((Get-FileHash $archive -Algorithm SHA256).Hash -ne $hash) {
    throw "SHA-256 mismatch"
} else {
    Expand-Archive $archive -DestinationPath ./forgedb-cli -ErrorAction Stop
    ./forgedb-cli/forgedb.exe put ./data hello world --sync
    ./forgedb-cli/forgedb.exe get ./data hello
}`
    },
    {
      id: 'linux', name: 'Linux', icon: 'terminal',
      intro: t(`Скачайте ${download(linux, 'архив для Linux x86-64')}. Запустите команды из каталога загрузки.`,
               `Download the ${download(linux, 'Linux x86-64 archive')}. Run these commands in the download directory.`),
      note: t('После проверки архива CLI запишет <code>hello</code> в локальную базу. Вы увидите <code>world</code> и отчёт о состоянии базы.',
              'After verifying the archive, the CLI writes <code>hello</code> to a local database. You should see <code>world</code> followed by a database health report.'),
      code: `archive="${linux}"
sha256sum -c "$archive.sha256" &&
tar -xzf "$archive" &&
./forgedb put ./data hello world --sync &&
./forgedb get ./data hello &&
./forgedb doctor ./data --deep`
    },
    {
      id: 'fql', name: 'FQL', icon: 'code',
      intro: t('Установите CLI для Windows или Linux и добавьте его каталог в PATH. Запустите консоль ForgeDB.',
               'Install the CLI for Windows or Linux, add its directory to PATH and open the ForgeDB shell.'),
      install: 'forgedb shell ./data',
      note: t('Вставьте команды по одной строке. Транзакция сохранит оба ключа в одном семействе. <code>SCAN</code> покажет записи с префиксом <code>user:</code>.',
              'Enter one command per line. The transaction saves both keys in one column family. <code>SCAN</code> lists keys starting with <code>user:</code>.'),
      code: `BEGIN
PUT user:1 'Ada'
PUT user:2 'Linus'
COMMIT
GET user:1
SCAN FROM user: TO 'user;' LIMIT 10
EXIT`
    },
  ]
}

export function recovery(point) {
  return `forgedb put ./shop order pending --sync
forgedb pitr-init ./shop ./history
forgedb put ./shop order paid --pitr ./history
forgedb delete ./shop order --pitr ./history
forgedb pitr-restore ./history ./copy --point ${point}
forgedb get ./copy order`
}

function escape(text) {
  return text.replaceAll('&', '&amp;').replaceAll('<', '&lt;').replaceAll('>', '&gt;')
}

// Only tokenize the small, fixed examples at build time.
export function highlight(code, markPoint = false) {
  const token = /b?"[^"]*"|'[^']*'|\b(?:use|fn|let|if|throw|else|BEGIN|PUT|GET|COMMIT|SCAN|LIMIT|FROM|TO|EXIT)\b|\b[A-Z]\w+|\b\w+(?=!?\()|(?<!\w)--?[\w-]+|\$\w+|\b\d+\b/g
  return code.split('\n').map(line => {
    let html = '', last = 0
    for (const match of line.matchAll(token)) {
      const word = match[0]
      html += escape(line.slice(last, match.index))
      const cls = /["']/.test(word) ? 'str' : /^(use|fn|let|if|throw|else|[A-Z]+)$/.test(word)
        ? 'kw' : /^[A-Z$]/.test(word) ? 'type' : /^[0-9-]/.test(word) ? 'num' : 'fn'
      const point = markPoint && line.slice(0, match.index).endsWith('--point ')
      html += `<span class="${cls}"${point ? ' data-recovery-point' : ''}>${escape(word)}</span>`
      last = match.index + word.length
    }
    return `<span class="line">${html}${escape(line.slice(last))}</span>`
  }).join('\n')
}
