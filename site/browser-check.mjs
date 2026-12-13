// Use the Chrome available on the GitHub-hosted Linux runner. No npm dependencies.
import { execFileSync } from 'node:child_process'
import { mkdirSync, readFileSync, unlinkSync, writeFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { fileURLToPath, pathToFileURL } from 'node:url'
import { examples, recovery } from './examples.mjs'

const dir = fileURLToPath(new URL('./dist/', import.meta.url))
const previews = resolve('site/previews')
mkdirSync(previews, {recursive: true})
function chrome(path, width, height, output) {
  return execFileSync(process.env.CHROME || 'google-chrome', [
    '--headless', '--disable-gpu', '--no-first-run', '--hide-scrollbars',
    '--virtual-time-budget=3000', '--run-all-compositor-stages-before-draw',
    `--window-size=${width},${height}`,
    output ? `--screenshot=${output}` : '--dump-dom', pathToFileURL(path).href,
  ], { encoding: 'utf8', timeout: 30000 })
}

// This function runs only in a temporary test copy of each generated page.
async function exercise(samples, points) {
  const get = selector => document.querySelector(selector)
  const check = (condition, name) => { if (!condition) throw Error(name) }
  const done = message => document.body.setAttribute('data-test-result', message)
  try {
    await document.fonts.ready
    check(document.fonts.check('700 18px Inter'), 'font')
    check(get('.art img').naturalWidth > 0, 'engine illustration')
    check(document.documentElement.scrollWidth <= innerWidth, 'page width')
    if (get('.menu').offsetWidth) {
      get('.menu').click()
      check(get('.nav').offsetHeight, 'menu')
      get('.menu').click()
    }
    let copied
    Object.defineProperty(navigator, 'clipboard', {value: {writeText: text => { copied = text }}})
    for (const {id, code, install} of samples) {
      get('[data-example="' + id + '"]').click()
      const tab = get('.steps pre:not([hidden])')
      check(tab.id === 'code-' + id && tab.textContent === code, id)
      get('.steps .bar .copy').click()
      check(copied === code, id + ' copy')
      if (install) {
        get('[data-steps="' + id + '"] .copy').click()
        check(copied === install, id + ' install')
      }
    }
    for (const [index, command] of points.entries()) {
      get('[data-point="' + index + '"]').click()
      get('.timeline .copy').click()
      check(copied === command, 'PITR ' + index)
    }
    const input = get('input')
    input.value = 'WAL'
    input.dispatchEvent(new Event('input'))
    check(document.querySelectorAll('[data-search]:not([hidden])').length === 1, 'search')
    done('pass')
  } catch (error) {
    done(String(error))
  }
}

for (const lang of ['ru','en']) {
  const folder = lang === 'ru' ? dir : dir + 'en/'
  const source = readFileSync(folder + 'index.html', 'utf8')
  const temp = folder + 'test.html'
  const snippets = examples((ru,en) => lang === 'ru' ? ru : en)
  const test = `<script>window.onload = () => (${exercise})(${JSON.stringify(snippets)},${JSON.stringify([0,1,2].map(recovery))})</script>`
  try {
    writeFileSync(temp, source.replace('</body>', () => test + '</body>'))
    for (const width of [320,390,768,1440]) {
      const result = chrome(temp, width, 960).match(/<body data-test-result="([^"]+)"/)?.[1]
      console.log(lang, width, result)
      if (result !== 'pass') throw Error(`${lang} ${width}px failed: ${result}`)
    }
    for (const width of [390,768,1440]) {
      chrome(folder + 'index.html', width, width === 390 ? 4900 : 3650, `${previews}/${lang}-${width}.png`)
    }
    if (lang === 'en') {
      const card = '<style>header,.release,.actions,.section,footer{display:none}.hero{height:630px}h1{font-size:106px}</style>'
      writeFileSync(temp, source.replace('</head>', card + '</head>'))
      chrome(temp, 1200, 630, dir + 'assets/social.png')
    }
  } finally {
    unlinkSync(temp)
  }
}
