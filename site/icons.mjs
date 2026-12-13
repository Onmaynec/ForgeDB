// SVG line icons share the same 24 × 24 view box.
const paths = {
  arrow: 'M4 12h16m-7-7 7 7-7 7',
  external: 'M5 19 19 5M6 5h13v13',
  right: 'm9 6 6 6-6 6',
  down: 'm6 9 6 6 6-6',
  book: 'M12 6Q8 3 2 5v15q5-2 10 1 5-3 10-1V5q-6-2-10 1v15',
  globe: 'M22 12a10 10 0 1 1-20 0 10 10 0 1 1 20 0M2 12h20M12 2c-5.3 5.3-5.3 14.7 0 20 5.3-5.3 5.3-14.7 0-20Z',
  cube: 'm12 2 9 5v10l-9 5-9-5V7Zm-9 5 9 5 9-5m-9 5v10M7.5 4.5l9 5',
  scales: 'M12 3v17M7 21h10M2 7l10-2 10 2M5 6.5 1.5 15a4.5 4.5 0 0 0 7 0Zm14 0L15.5 15a4.5 4.5 0 0 0 7 0ZM2 15h6m8 0h6',
  copy: 'M9 8h10q2 0 2 2v9q0 2-2 2H9q-2 0-2-2v-9q0-2 2-2ZM16 5V4q0-2-2-2H5Q3 2 3 4v10q0 2 2 2',
  check: 'm4 12 5 5L20 6',
  terminal: 'm4 6 6 6-6 6m9 0h7',
  menu: 'M2 5h20M2 12h20M2 19h20',
  close: 'M5 5l14 14m0-14L5 19',
  layers: 'm12 2 10 5-10 5L2 7Zm-10 10 10 5 10-5M2 17l10 5 10-5',
  journal: 'M6 3h14v18H6a3 3 0 0 1-3-3V6a3 3 0 0 1 3-3ZM3 18q0-3 3-3h14M8 7h7m-7 4h4',
  versions: 'M5 4v16m0-8h14M2 4a3 3 0 1 0 6 0 3 3 0 1 0-6 0Zm0 16a3 3 0 1 0 6 0 3 3 0 1 0-6 0Zm14-8a3 3 0 1 0 6 0 3 3 0 1 0-6 0Z',
  history: 'M3 5v5h5m-5-1a9 9 0 1 1 1 8m8-10v5l3 2',
  search: 'M17.5 10A7.5 7.5 0 1 1 2.5 10a7.5 7.5 0 1 1 15 0Zm-2 5.5 6 6',
  chat: 'M5 18H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h16a2 2 0 0 1 2 2v11a2 2 0 0 1-2 2H11l-6 4Z',
  up: 'M12 20V4m-7 7 7-7 7 7',
  code: 'm6 7-5 5 5 5m12-10 5 5-5 5m-4-14-4 18',
  branch: 'M5 7v10M15 4h2a2 2 0 0 1 2 2v11m-4-15-2 2 2 2M2 4a3 3 0 1 0 6 0 3 3 0 1 0-6 0Zm0 16a3 3 0 1 0 6 0 3 3 0 1 0-6 0Zm14 0a3 3 0 1 0 6 0 3 3 0 1 0-6 0Z',
}
const filled = {
  windows: '<path d="M2 4.5 10.6 3.3v8H2ZM12 3l10-1.5v9.8H12ZM2 12.6h8.6V21L2 19.6Zm10 0h10v10L12 21Z"/>',
  github: '<path d="M12 .8a11.5 11.5 0 0 0-3.63 22.41c.58.11.79-.25.79-.55v-2.14c-3.22.7-3.9-1.37-3.9-1.37-.52-1.35-1.28-1.7-1.28-1.7-1.05-.72.08-.71.08-.71 1.16.08 1.78 1.2 1.78 1.2 1.03 1.77 2.7 1.26 3.36.96a2.52 2.52 0 0 1 .73-1.54c-2.57-.29-5.27-1.27-5.27-5.7 0-1.26.45-2.29 1.19-3.1a4.2 4.2 0 0 1 .12-3.06s.97-.31 3.17 1.18a11.1 11.1 0 0 1 5.78 0c2.2-1.49 3.17-1.18 3.17-1.18.63 1.59.23 2.76.12 3.06.74.81 1.19 1.84 1.19 3.1 0 4.44-2.71 5.4-5.28 5.69.42.36.79 1.06.79 2.14v3.17c0 .3.21.67.8.55A11.5 11.5 0 0 0 12 .8Z"/>',
  rust: `<g transform="translate(12 12)">${Array.from({ length: 16 }, (_, i) =>
    `<path d="M-1.48-9.6 0-12l1.48 2.4" transform="rotate(${i * 22.5})"/>`).join('')}
    <circle r="9.5" stroke="currentColor" stroke-width="2" fill="none"/>
    <path fill-rule="evenodd" d="M-7-5h9C7-5 7 0 4 .5q1.5.4 1.5 2T8 3v2H4Q2.5 5 2 3t-2-1.8h-2V3h2v2h-7V3h1.7v-6H-7Zm5 2v2h3Q3-2 1-3Z"/></g>`,
}
export function icon(name, size = 20) {
  const shape = filled[name] || `<path d="${paths[name]}" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round" fill="none"/>`
  return `<svg aria-hidden="true" width="${size}" height="${size}" viewBox="0 0 24 24" fill="currentColor">${shape}</svg>`
}
