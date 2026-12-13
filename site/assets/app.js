const select = selector => document.querySelector(selector)
const all = selector => [...document.querySelectorAll(selector)]
const ru = document.documentElement.lang === 'ru'

const menu = select('.menu')
const nav = select('.nav')
const locale = select('.locale')
function toggleMenu(open) {
  nav.classList.toggle('open', open)
  menu.setAttribute('aria-expanded', String(open))
}
menu.addEventListener('click', () => toggleMenu(!nav.classList.contains('open')))
document.addEventListener('click', event => {
  if (!menu.contains(event.target)) toggleMenu(false)
  if (!locale.contains(event.target)) locale.open = false
})
document.addEventListener('keydown', event => {
  if (event.key !== 'Escape') return
  if (locale.open) {
    locale.open = false
    locale.querySelector('summary').focus()
  }
  if (nav.classList.contains('open')) {
    toggleMenu(false)
    menu.focus()
  }
})
document.addEventListener('focusin', event => {
  if (!locale.contains(event.target)) locale.open = false
  if (!nav.contains(event.target) && !menu.contains(event.target)) toggleMenu(false)
})
// The menu follows the links in DOM order on desktop.
menu.addEventListener('keydown', event => {
  if (event.key === 'Tab' && !event.shiftKey && nav.classList.contains('open')) {
    event.preventDefault()
    nav.querySelector('a').focus()
  }
})

const sections = all('main section')
const links = all('.nav a')
let current
function markSection() {
  const bottom = window.scrollY > 0 && window.scrollY + innerHeight >= document.documentElement.scrollHeight - 2
  const active = bottom ? sections.at(-1) : sections.filter(section =>
    section.getBoundingClientRect().top <= Math.max(100, innerHeight * .26)).at(-1)
  if (!active || active === current) return
  current = active
  for (const link of links) {
    if (link.hash === '#' + current.id) link.setAttribute('aria-current', 'location')
    else link.removeAttribute('aria-current')
  }
}
window.addEventListener('scroll', markSection, {passive:true})
window.addEventListener('resize', markSection)
markSection()
for (const link of all('.locale a')) {
  link.addEventListener('click', () => { link.hash = !current || current.id === 'overview' ? '' : current.id })
}

function choose(id) {
  for (const button of all('[data-example]')) {
    const active = button.dataset.example === id
    button.setAttribute('aria-pressed', String(active))
    select('#code-' + button.dataset.example).hidden = !active
    select('[data-steps="' + button.dataset.example + '"]').hidden = !active
  }
}
for (const button of all('[data-example]')) {
  button.addEventListener('click', () => {
    choose(button.dataset.example)
    const start = select('#start')
    if (matchMedia('(max-width: 860px)').matches && start.getBoundingClientRect().top < 0) {
      start.scrollIntoView()
    }
  })
}
choose('rust')

const result = select('.result strong')
for (const button of all('[data-point]')) {
  button.addEventListener('click', () => {
    const point = button.dataset.point
    for (const item of all('[data-point]')) item.setAttribute('aria-pressed', String(item === button))
    select('.timeline [data-recovery-point]').textContent = point
    result.textContent = ['pending', 'paid', result.dataset.null][point]
  })
}

let clearToast
const toast = select('.toast')
for (const button of all('.copy')) {
  button.addEventListener('click', async () => {
    const code = button.closest('.console, .command').querySelector('pre:not([hidden]) code, .command code')
    try {
      await navigator.clipboard.writeText(code.textContent)
      button.classList.add('ok')
      toast.textContent = ru ? 'Код скопирован' : 'Copied to clipboard'
      setTimeout(() => button.classList.remove('ok'), 1800)
    } catch {
      const selection = window.getSelection()
      selection.selectAllChildren(code)
      toast.textContent = ru ? 'Текст выделен. Скопируйте его вручную.' : 'Text selected. Copy it manually.'
    }
    clearTimeout(clearToast)
    clearToast = setTimeout(() => { toast.textContent = '' }, 2500)
  })
}

const input = select('.search input')
const guides = all('[data-search]')
function filterGuides() {
  const words = input.value.toLowerCase().trim().split(/\s+/)
  for (const guide of guides) {
    const terms = guide.dataset.search.toLowerCase()
    guide.hidden = !words.every(word => terms.includes(word))
  }
  select('.empty').hidden = guides.some(guide => !guide.hidden)
}
input.addEventListener('input', filterGuides)
window.addEventListener('pageshow', filterGuides)
