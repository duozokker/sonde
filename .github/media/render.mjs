// Draws the README artwork from frames of the launch film and bench/results.json.
//   node render.mjs <film.mp4> <folder with Anton-Regular.ttf and IBMPlexMono-*.ttf>
// Needs ffmpeg, playwright-core and Chromium (CHROMIUM names the executable).
import { execFileSync } from 'node:child_process'
import { mkdtempSync, readFileSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'
import { chromium } from 'playwright-core'

const [film, fonts] = process.argv.slice(2)
const here = dirname(fileURLToPath(import.meta.url))
const tmp = mkdtempSync(join(tmpdir(), 'sonde-art-'))
const run = (...args) => execFileSync('ffmpeg', ['-v', 'error', '-y', ...args])
const uri = (file, type) => `data:${type};base64,${readFileSync(file).toString('base64')}`

/** One frame of the film as a data URI. */
function frame(second) {
  const file = join(tmp, `${second}.png`)
  run('-ss', String(second), '-i', film, '-frames:v', '1', file)
  return uri(file, 'image/png')
}

const face = (family, file, weight) =>
  `@font-face{font-family:${family};font-weight:${weight};src:url(${uri(join(fonts, file), 'font/ttf')})}`

// The palette of trailer/contact.blood. Red only where something makes contact.
const css = `
${face('Anton', 'Anton-Regular.ttf', 400)}
${face('Plex', 'IBMPlexMono-Regular.ttf', 400)}
${face('Plex', 'IBMPlexMono-Medium.ttf', 500)}
*{margin:0;box-sizing:border-box}
:root{--ink:#0A0A0C;--card:#18181C;--edge:#343338;--dull:#96928A;--paper:#F4EEE0;--blood:#EE463E}
html,body{background:transparent}
#art{position:relative;overflow:hidden;background:var(--ink);color:var(--paper);font-family:Plex}
#art.round{border-radius:24px}
#art.round::after{content:"";position:absolute;inset:0;border-radius:24px;border:2px solid var(--edge)}
#plate{position:absolute}
h1{font:400 100px/1 Anton;position:absolute;letter-spacing:.002em}
p{position:absolute}
`

const contact = frame(33.4)
const m = JSON.parse(readFileSync(join(here, '../../bench/results.json'), 'utf8')).measurements

const banner = `<div id=art class=round style="width:1920px;height:820px">
<img id=plate src="${contact}" style="left:0;top:-176px;width:1920px">
<h1 style="left:84px;top:64px;font-size:290px">Sonde</h1>
<p style="left:92px;top:380px;font-size:37px;line-height:52px">Web search, scraping<br>and real browsers<br>for AI agents.</p></div>`

const phone = `<div id=art class=round style="width:1080px;height:1000px">
<img id=plate src="${contact}" style="left:-400px;top:0;width:1920px">
<h1 style="left:60px;top:56px;font-size:250px">Sonde</h1>
<p style="left:66px;top:350px;font-size:46px;line-height:64px">Web search,<br>scraping and<br>real browsers<br>for AI agents.</p></div>`

const social = `<div id=art style="width:1280px;height:640px">
<img id=plate src="${contact}" style="left:0;top:-70px;width:1290px">
<h1 style="left:64px;top:48px;font-size:200px">Sonde</h1>
<p style="left:70px;top:276px;font-size:29px;line-height:41px">Web search, scraping<br>and real browsers<br>for AI agents.</p></div>`

const figures = [
  [m.html_to_md_p50.value, 'ms', 'HTML to Markdown,', '40 KB page, median'],
  [m.sessions.value, '', 'browser sessions', 'open at once'],
  [m.idle_ram_mb.value, 'MB', 'memory of an', 'idle server'],
  [m.binary_mb.value, 'MB', 'binary,', 'one file'],
]
const strip = (columns, width, height, size, note) => `<style>
#grid{display:grid;height:100%;grid-template-columns:repeat(${columns},1fr);align-content:center;row-gap:64px;padding:0 0 0 ${columns === 4 ? 84 : 60}px;column-gap:${columns === 4 ? 0 : 24}px}
#grid b{font:400 ${size}px/1 Anton}#grid i{font:400 ${size * 0.36}px/1 Anton;color:var(--dull);margin-left:.3em}
#grid span{display:block;font-size:${note}px;line-height:1.45;margin-top:20px;color:#C9C3B6}</style>
<div id=art class=round style="width:${width}px;height:${height}px;background:radial-gradient(90% 120% at 50% 40%,#15171D,#0A0A0C)"><div id=grid>
${figures.map(([n, unit, a, b]) => `<div><b>${n}</b>${unit && `<i>${unit}</i>`}<span>${a}<br>${b}</span></div>`).join('')}
</div></div>`

const tag = (label) => `<style>#art{display:inline-block;height:52px;padding:0 22px;border-radius:26px;background:var(--card);border:2px solid var(--edge);
font:500 24px/47px Plex;white-space:nowrap}</style><div id=art>${label}</div>`

const browser = await chromium.launch({ executablePath: process.env.CHROMIUM })
const page = await browser.newPage({ viewport: { width: 1920, height: 1200 } })
async function draw(html, out, quality) {
  await page.setContent(`<!doctype html><style>${css}</style>${html}`)
  await page.evaluate(() => document.fonts.ready)
  const png = out.endsWith('.png') ? out : join(tmp, 'art.png')
  await page.locator('#art').screenshot({ path: png, omitBackground: true })
  if (png !== out) run('-i', png, '-c:v', 'libwebp', '-quality', String(quality ?? 90), '-compression_level', '6', out)
}
const out = (name) => join(here, name)
await draw(banner, out('banner.webp'))
await draw(phone, out('banner-phone.webp'))
await draw(social, out('social.png'))
await draw(strip(4, 1920, 440, 150, 32), out('measured.webp'))
await draw(strip(2, 1080, 860, 170, 40), out('measured-phone.webp'))
for (const [name, label] of Object.entries({
  firecrawl: 'Firecrawl alternative',
  tavily: 'Tavily alternative',
  browserbase: 'Browserbase alternative',
  mcp: 'MCP server',
  license: 'MIT license',
})) await draw(tag(label), out(`tag-${name}.webp`), 92)
await browser.close()
rmSync(tmp, { recursive: true })
