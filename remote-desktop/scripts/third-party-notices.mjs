#!/usr/bin/env node
// Writes THIRD_PARTY_NOTICES.md: the licenses of what the binary is built from, OpenH264 first,
// which openh264-sys2 compiles from Cisco's source and links in, then each crate in Cargo.lock
// with its license files as the crate ships them. The binary carries the file (`--licenses`).
//
//   node remote-desktop/scripts/third-party-notices.mjs [--cache <dir>]   rewrite it
//   node remote-desktop/scripts/third-party-notices.mjs --check            no network: fail when
//                                                                          Cargo.lock lists other crates
//
// Rewriting fetches each crate from crates.io once into the cache (by default under the system's
// temporary folder) and reads it there; nothing in a crate runs.

import { execFileSync } from 'node:child_process'
import { existsSync, mkdirSync, readdirSync, readFileSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'

const ROOT = join(dirname(fileURLToPath(import.meta.url)), '..')
const LOCK = join(ROOT, 'Cargo.lock')
const OUT = join(ROOT, 'THIRD_PARTY_NOTICES.md')
const REGISTRY = 'registry+https://github.com/rust-lang/crates.io-index'
const LICENSE_FILE = /^(licen[cs]e|copying|notice|unlicense)([-._].*)?$/i
// The marker each crate's line in the notices starts with, which --check reads back.
const ENTRY = /^- `([^`]+) ([^`]+)`/gm

/** The crates.io packages Cargo.lock lists, sorted by name and version. */
function lockedCrates() {
  const crates = []
  // A checkout on Windows may have turned the line ends into CRLF.
  const lock = readFileSync(LOCK, 'utf8').replace(/\r\n/g, '\n')
  for (const block of lock.split(/\n\[\[package\]\]\n/).slice(1)) {
    const field = (key) => new RegExp(`^${key} = "([^"]*)"`, 'm').exec(block)?.[1]
    if (field('source') === REGISTRY) crates.push({ name: field('name'), version: field('version') })
  }
  return crates.sort((a, b) => a.name.localeCompare(b.name) || a.version.localeCompare(b.version))
}

/** The crate's unpacked folder in the cache, fetched and unpacked the first time. */
function unpacked(cache, { name, version }) {
  const folder = join(cache, `${name}-${version}`)
  if (existsSync(join(folder, 'Cargo.toml'))) return folder
  const archive = join(cache, `${name}-${version}.crate`)
  if (!existsSync(archive)) {
    const url = `https://static.crates.io/crates/${name}/${name}-${version}.crate`
    execFileSync('curl', ['-fsSL', '--retry', '3', '-o', archive, url], { stdio: 'inherit' })
  }
  execFileSync('tar', ['-xzf', archive, '-C', cache], { stdio: 'inherit' })
  return folder
}

/** A `key = "value"` from the [package] table of a crate's normalized Cargo.toml. */
function packageField(manifest, key) {
  const table = /^\[package\]\n([\s\S]*?)(?=^\[|(?![\s\S]))/m.exec(manifest)?.[1] ?? ''
  return new RegExp(`^${key} = "((?:[^"\\\\]|\\\\.)*)"`, 'm').exec(table)?.[1]
}

/** OpenH264's license and the commit of Cisco's source the crate compiles. */
function openh264(cache, crates) {
  const sys = crates.find((crate) => crate.name === 'openh264-sys2')
  if (!sys) throw new Error('Cargo.lock has no openh264-sys2')
  const folder = unpacked(cache, sys)
  const [repository = '', commit = ''] = readFileSync(join(folder, 'upstream', 'VERSION'), 'utf8')
    .trim()
    .split(/\s+/)
  return {
    source: `${repository} at ${commit}, by way of openh264-sys2 ${sys.version}`,
    text: readFileSync(join(folder, 'upstream', 'LICENSE'), 'utf8').trim(),
  }
}

function write(cache) {
  mkdirSync(cache, { recursive: true })
  const crates = lockedCrates()
  const h264 = openh264(cache, crates)
  const opus = crates.find((crate) => crate.name === 'opusic-sys')
  if (!opus) throw new Error('Cargo.lock has no opusic-sys')
  const copying = readFileSync(join(unpacked(cache, opus), 'opus', 'COPYING'), 'utf8').trim()
  const texts = new Map() // a license text -> the crates whose files hold it
  const lines = []
  for (const crate of crates) {
    const folder = unpacked(cache, crate)
    const manifest = readFileSync(join(folder, 'Cargo.toml'), 'utf8')
    const license = packageField(manifest, 'license') ?? 'see its license file'
    const repository = packageField(manifest, 'repository')
    const files = readdirSync(folder)
      .filter((file) => LICENSE_FILE.test(file))
      .sort()
    const named = `${crate.name} ${crate.version}`
    lines.push(`- \`${named}\`: ${license}${repository ? `, ${repository}` : ''}`)
    if (files.length === 0) {
      const authors = /^authors = \[([^\]]*)\]/m.exec(manifest)?.[1]?.replace(/"/g, '').trim()
      lines.push(`  (ships no license file${authors ? `; authors: ${authors}` : ''})`)
    }
    for (const file of files) {
      const text = readFileSync(join(folder, file), 'utf8').replace(/\r\n/g, '\n').trim()
      texts.set(text, [...(texts.get(text) ?? []), `${named} (${file})`])
    }
  }
  const body = [
    '# Third-party notices',
    '',
    'The Remote Desktop plugin (`yuyu-remote-desktop`) is built from the code below, besides its',
    'own, which is licensed under AGPL-3.0-only. `yuyu-remote-desktop --licenses` prints this file.',
    'Written by `scripts/third-party-notices.mjs` from `Cargo.lock`; do not edit it by hand.',
    '',
    '## OpenH264',
    '',
    `The software H.264 encoder: Cisco's OpenH264, compiled from source and linked into the binary`,
    `(${h264.source}).`,
    '',
    '```text',
    h264.text,
    '```',
    '',
    '## Opus',
    '',
    `Opus from https://opus-codec.org, statically linked via opusic-sys ${opus.version}.`,
    '',
    '```text',
    copying,
    '```',
    '',
    '## Rust crates',
    '',
    'Each crate, its license as its manifest gives it, and its repository. Where a license lets you',
    'choose, the binary takes it under any of the licenses named. The texts follow, each once, with',
    'the files that hold it.',
    '',
    ...lines,
    '',
    '## License texts',
    '',
  ]
  for (const [text, holders] of texts) {
    body.push(`### ${holders.join(', ')}`, '', '```text', text.replace(/```/g, "'''"), '```', '')
  }
  writeFileSync(OUT, `${body.join('\n').trimEnd()}\n`)
  console.log(`wrote ${OUT}: ${crates.length} crates, ${texts.size} license texts`)
}

function check() {
  const listed = existsSync(OUT)
    ? [...readFileSync(OUT, 'utf8').replace(/\r\n/g, '\n').matchAll(ENTRY)].map(
        (match) => `${match[1]} ${match[2]}`,
      )
    : []
  const locked = lockedCrates().map((crate) => `${crate.name} ${crate.version}`)
  const missing = locked.filter((crate) => !listed.includes(crate))
  const extra = listed.filter((crate) => !locked.includes(crate))
  if (missing.length || extra.length) {
    if (missing.length) console.error(`not in THIRD_PARTY_NOTICES.md: ${missing.join(', ')}`)
    if (extra.length) console.error(`no longer in Cargo.lock: ${extra.join(', ')}`)
    console.error('run node remote-desktop/scripts/third-party-notices.mjs and commit the file')
    process.exit(1)
  }
  console.log(`THIRD_PARTY_NOTICES.md lists the ${locked.length} crates in Cargo.lock`)
}

const args = process.argv.slice(2)
if (args.includes('--check')) check()
else {
  const at = args.indexOf('--cache')
  write(at >= 0 ? args[at + 1] : join(tmpdir(), 'remote-desktop-crates'))
}
