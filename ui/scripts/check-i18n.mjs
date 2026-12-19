import fs from 'node:fs'
import path from 'node:path'

const root = path.resolve(import.meta.dirname, '..', 'src', 'locales')
const zh = JSON.parse(fs.readFileSync(path.join(root, 'zh-CN.json'), 'utf8'))
const en = JSON.parse(fs.readFileSync(path.join(root, 'en-US.json'), 'utf8'))

function flatten(obj, prefix = '', out = {}) {
  for (const [k, v] of Object.entries(obj)) {
    const key = prefix ? `${prefix}.${k}` : k
    if (v && typeof v === 'object' && !Array.isArray(v)) flatten(v, key, out)
    else out[key] = String(v)
  }
  return out
}

function varsOf(s) {
  return [...s.matchAll(/\{\{(\w+)\}\}/g)].map((m) => m[1]).sort().join(',')
}

const fz = flatten(zh)
const fe = flatten(en)
const missingInEn = Object.keys(fz).filter((k) => !(k in fe))
const extraInEn = Object.keys(fe).filter((k) => !(k in fz))
const varMismatch = Object.keys(fz).filter((k) => k in fe && varsOf(fz[k]) !== varsOf(fe[k]))

let failed = false
if (missingInEn.length) { console.error('Missing in en-US:', missingInEn); failed = true }
if (extraInEn.length) { console.error('Extra in en-US:', extraInEn); failed = true }
if (varMismatch.length) {
  console.error('Placeholder mismatch:', varMismatch.map((k) => `${k}: zh(${varsOf(fz[k])}) vs en(${varsOf(fe[k])})`))
  failed = true
}
if (failed) process.exit(1)
console.log(`i18n check OK: ${Object.keys(fz).length} keys aligned.`)
