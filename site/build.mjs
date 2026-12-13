import { cpSync, mkdirSync, writeFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'
import { repo, blob, release, version } from './examples.mjs'
import { icon } from './icons.mjs'
import { board } from './board.mjs'
import { quickstart, architecture, documentation, community } from './sections.mjs'

const root = 'https://onmaynec.github.io/ForgeDB/'
const output = fileURLToPath(new URL('./dist/', import.meta.url))
const pages = { ru: '', en: 'en/' }

function render(lang) {
  const ru = lang === 'ru'
  const t = (a,b) => ru ? a : b
  const path = ru ? './' : '../'
  const canonical = root + pages[lang]
  const title = t('ForgeDB — встраиваемая key-value база данных на Rust', 'ForgeDB — Embedded key-value database for Rust')
  const description = t(
    'Локальная база данных на Rust без сторонних зависимостей. Примеры Rust, CLI и FQL, архитектура LSM, транзакции, снимки MVCC и восстановление на момент времени.',
    'An embedded Rust database with zero third-party dependencies. Explore Rust, CLI and FQL examples, LSM storage, transactions, MVCC snapshots and point-in-time recovery.')
  const links = {
    overview: t('Обзор','Overview'),
    start: t('Быстрый старт','Quick start'),
    engine: t('Архитектура','Architecture'),
    docs: t('Документация','Documentation'),
    community: t('Сообщество','Community'),
  }
  const brand = `<a class="brand" href="#overview" aria-label="ForgeDB">
    <img width="42" height="22" src="${path}assets/anvil.svg" alt=""><span>Forge<span class="accent">DB</span></span></a>`
  return `<!doctype html>
<html lang="${lang}">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <meta name="theme-color" content="#090a0d">
  <title>${title}</title>
  <meta name="description" content="${description}">
  <link rel="canonical" href="${canonical}">
  <link rel="alternate" hreflang="ru" href="${root}">
  <link rel="alternate" hreflang="en" href="${root}en/">
  <link rel="alternate" hreflang="x-default" href="${root}">
  <meta property="og:url" content="${canonical}">
  <meta property="og:type" content="website">
  <meta property="og:locale" content="${t('ru_RU','en_US')}">
  <meta property="og:title" content="${title}">
  <meta property="og:description" content="${description}">
  <meta property="og:image" content="${root}assets/social.png">
  <meta name="twitter:card" content="summary_large_image">
  <link rel="icon" href="${path}assets/anvil.svg" type="image/svg+xml">
  <link rel="preload" href="${path}assets/inter-700.woff2" as="font" type="font/woff2" crossorigin>
  <link rel="stylesheet" href="${path}assets/style.css">
  <script defer src="${path}assets/app.js"></script>
  <noscript><style>.tabs,.copy,.track,.search,.menu{display:none}.console pre:before{content:attr(aria-label);display:block;color:#ff7935}.nav{display:flex;flex-wrap:wrap}</style></noscript>
  <script type="application/ld+json">${JSON.stringify({
    '@context': 'https://schema.org', '@type': 'SoftwareSourceCode',
    name: 'ForgeDB', codeRepository: repo, programmingLanguage: 'Rust',
    license: blob + '/LICENSE', description, url: canonical, version: version.slice(1),
  })}</script>
</head>
<body>
  <a class="skip" href="#start">${t('К примерам', 'Skip to examples')}</a>
  <header>
    <div class="wrap top">
      ${brand}
      <nav class="nav" id="nav" aria-label="${t('Навигация', 'Navigation')}">
        ${Object.entries(links).map(([id,label])=>`<a href="#${id}"${id==='overview'?' aria-current="location"':''}>${label}</a>`).join('')}
      </nav>
      <div class="controls">
        <details class="locale">
          <summary aria-label="${t('Выбрать язык','Choose language')}">${icon('globe',17)} ${lang.toUpperCase()} ${icon('down',13)}</summary>
          <div>
            <a lang="ru" href="${path}" hreflang="ru">Русский ${ru ? icon('check',16) : ''}</a>
            <a lang="en" href="${path}en/" hreflang="en">English ${ru ? '' : icon('check',16)}</a>
          </div>
        </details>
        <a class="github button" href="${repo}" aria-label="GitHub">${icon('github',19)} <span>GitHub</span> ${icon('external',15)}</a>
        <button class="menu" aria-label="${t('Меню','Menu')}" aria-controls="nav" aria-expanded="false">${icon('menu',22)}${icon('close',22)}</button>
      </div>
    </div>
  </header>
  <main>
    <section id="overview">
      <div class="wrap hero">
        <div class="pitch">
          <a class="release" href="${release}"><b>${version}</b><span>${t('Что нового', 'Release notes')}</span>${icon('right',14)}</a>
          <h1>Forge<span class="accent">DB</span></h1>
          <p>${t('Встраиваемая key-value база данных на Rust.','An embedded key-value database written in Rust.')}
            ${t('Транзакции, снимки и восстановление на момент времени без отдельного сервера.', 'Transactions, snapshots and point-in-time recovery, all inside your application.')}</p>
          <div class="actions">
            <a class="button primary" href="#start">${links.start} ${icon('arrow',20)}</a>
            <a class="button" href="#docs">${icon('book',19)} ${links.docs}</a>
          </div>
          <ul class="facts">
            <li>${icon('rust',21)}Rust 1.89+</li>
            <li>${icon('cube',19)}${t('0 зависимостей','0 dependencies')}</li>
            <li><a href="${blob}/LICENSE">${icon('scales',19)}MIT</a></li>
          </ul>
        </div>
        <div class="art" aria-hidden="true">
          ${board()}
          <img width="1240" height="1240" fetchpriority="high" src="${path}assets/engine.webp" alt="">
        </div>
      </div>
    </section>
    ${quickstart(t)}
    ${architecture(t)}
    ${documentation(t)}
    ${community(t)}
  </main>
  <footer>
    <div class="wrap">
      ${brand}
      <a href="${repo}/releases">${t('Релизы','Releases')}</a>
      <a href="${blob}/LICENSE">MIT</a>
      <a href="${repo}">GitHub</a>
      <a class="up" href="#overview" aria-label="${t('Наверх','Back to top')}">${icon('up')}</a>
    </div>
  </footer>
  <div class="toast" role="status"></div>
</body>
</html>
`
}

mkdirSync(output + 'en', { recursive: true })
cpSync(new URL('./assets', import.meta.url), output + 'assets', { recursive: true })
for (const [lang, path] of Object.entries(pages)) {
  writeFileSync(output + path + 'index.html', render(lang))
}
writeFileSync(output + 'sitemap.xml', `<?xml version="1.0" encoding="UTF-8"?>
<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
${Object.values(pages).map(path=>`  <url><loc>${root}${path}</loc></url>`).join('\n')}
</urlset>
`)
console.log(`Built ForgeDB ${version} in ${output}`)
