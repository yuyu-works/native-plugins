// The Remote Desktop binary carries its third-party notices, OpenH264's license among them.
import assert from 'node:assert/strict'
import { execFileSync } from 'node:child_process'
import { existsSync, readFileSync } from 'node:fs'
import path from 'node:path'
import { test } from 'node:test'

const RD_DIR = path.resolve(import.meta.dirname, '..', 'remote-desktop')
const NOTICES = path.join(RD_DIR, 'THIRD_PARTY_NOTICES.md')

test('remote-desktop third-party notices list OpenH264 and every crate in Cargo.lock', () => {
  const script = path.join(RD_DIR, 'scripts', 'third-party-notices.mjs')
  execFileSync(process.execPath, [script, '--check'], { stdio: 'pipe' })
  assert.match(readFileSync(NOTICES, 'utf8'), /## OpenH264\r?\n[\s\S]*Copyright \(c\) 2013, Cisco Systems/)
})

test('remote-desktop binary prints its third-party notices', (t) => {
  const bin = process.env.KETTU_RD_BIN
  if (!bin) {
    t.skip('set KETTU_RD_BIN to a built binary')
    return
  }
  assert.ok(existsSync(bin), `KETTU_RD_BIN does not exist: ${bin}`)
  const printed = execFileSync(path.resolve(bin), ['--licenses'], { encoding: 'utf8' })
  assert.equal(printed, readFileSync(NOTICES, 'utf8'))
})

test('remote-desktop carries the bundled Opus license', () => {
  assert.match(readFileSync(NOTICES, 'utf8'), /## Opus\r?\n[\s\S]*Xiph/)
})
