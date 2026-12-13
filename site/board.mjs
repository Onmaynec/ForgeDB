// Orthographic PCB traces in the same projection as the three storage layers.
export function board() {
  const traces = [
    'M410 374 308 334H235L70 269', 'M416 390 302 345H225L-5 255',
    'M350 391 256 354H197L95 314', 'M315 392 227 357 118 424H48',
    'M428 418 324 459H257L62 579', 'M411 439 338 484H274L74 607',
    'M442 440 334 506H293L112 617','M472 466 365 532V573L226 658',
    'M494 480 382 549V585L252 665', 'M537 484 689 544H752L941 618',
    'M558 476 700 532H766L962 609','M595 471 691 509H750L860 442H939',
    'M638 455 742 496 831 441','M642 388 777 441H844L1020 510',
    'M637 340 763 390H822L946 314H1010','M621 318 712 354 878 252H970',
    'M574 310 739 209V145L923 32','M610 316 755 227V156L945 40',
    'M665 325 808 237H879L1056 129','M655 318 814 220H868L1062 101',
    'M388 241 309 210V160L28 50','M347 244 275 216H222L85 162',
    'M417 210 345 182V116L207 62','M463 448 284 378 176 444 91 411',
    'M540 510V586L415 663','M553 510V577L718 642',
  ]
  const nodes = [[308,334],[197,354],[257,459],[334,506],[382,585],[752,544],
    [750,509],[777,441],[822,390],[739,209],[808,237],[309,160],[222,216],[540,586]]
  return `<svg class="board" viewBox="0 0 1000 670" fill="none" aria-hidden="true">
    <defs>
      <pattern id="grid" width="56" height="56" patternUnits="userSpaceOnUse" patternTransform="matrix(.78 .306 .625 -.383 500 414)">
        <path d="M56 0H0V56" stroke="#9698a5" stroke-width="1.25" opacity=".29"/>
      </pattern>
      <radialGradient id="pin"><stop stop-color="#ff7626" stop-opacity=".65"/><stop offset="1" stop-color="#ff5010" stop-opacity="0"/></radialGradient>
    </defs>
    <path d="M0 0H1000V670H0Z" fill="url(#grid)"/>
    ${traces.map((d,i)=>`<path d="${d}" stroke="${i%3===0 ? '#fb6821' : '#747c8a'}" opacity="${i%3===0 ? .8 : .42}"/>
      ${i%3===0 ? `<path class="pulse" pathLength="100" d="${d}" stroke="#ff9b46" stroke-width="2" style="animation-delay:-${i*.73}s"/>` : ''}`).join('')}
    ${nodes.map(([x,y],i)=>`<g transform="translate(${x} ${y})">
      <circle r="13" fill="url(#pin)"/><circle r="${i%3===0 ? 3 : 2}" fill="#ff843c"/>
      <circle r="5" stroke="#ff7839" opacity=".42"/></g>`).join('')}
    <path d="M290 109h12m-6-6v12M190 281h12m-6-6v12M225 520h12m-6-6v12M480 594h12m-6-6v12M786 120h12m-6-6v12M855 323h12m-6-6v12M790 563h12m-6-6v12" stroke="#bfc4cd" opacity=".62"/>
  </svg>`
}
