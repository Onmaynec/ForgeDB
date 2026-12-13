import assert from 'node:assert/strict'
import { existsSync, readFileSync } from 'node:fs'
import { blob, examples, highlight, recovery, release } from './examples.mjs'

for (const lang of ['ru', 'en']) {
  const page = new URL(lang === 'ru' ? './dist/index.html' : './dist/en/index.html', import.meta.url)
  const html = readFileSync(page, 'utf8')
  assert(html.includes(`<html lang="${lang}">`))
  assert(html.includes(`href="${release}"`))
  assert(!html.includes('undefined'))
  const ids = [...html.matchAll(/ id="([^"]+)"/g)].map(m => m[1])
  assert.equal(ids.length, new Set(ids).size)
  for (const [,link] of html.matchAll(/(?:href|src)="([^"]+)"/g)) {
    if (link.startsWith('#')) assert(ids.includes(link.slice(1)), link)
    else if (link.startsWith(blob + '/')) assert(existsSync(new URL('..' + link.slice(blob.length), import.meta.url)), link)
    else if (!link.startsWith('https://')) assert(existsSync(new URL(link, page)), link)
  }
  for (const {code} of examples((ru,en) => lang === 'ru' ? ru : en)) {
    assert(html.includes(highlight(code)))
  }
  assert(html.includes('data-recovery-point>1<'))
  assert(html.replace(' data-recovery-point', '').includes(highlight(recovery(1))))
  JSON.parse(html.match(/<script type="application\/ld\+json">(.+?)<\/script>/)[1])
}
console.log('RU + EN pages, local links, examples and metadata OK')
