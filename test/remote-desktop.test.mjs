import assert from 'node:assert/strict'
import { execFileSync, spawn, spawnSync } from 'node:child_process'
import { generateKeyPairSync, randomBytes, verify } from 'node:crypto'
import { chmodSync, existsSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync } from 'node:fs'
import net from 'node:net'
import { release, tmpdir } from 'node:os'
import path from 'node:path'
import { test } from 'node:test'
import { pathToFileURL } from 'node:url'
import { buildMacAppBundle } from '../remote-desktop/build.mjs'
import {
  buildAndSignChannelManifest,
  CHANNEL_MANIFEST_SIGNING_DOMAIN,
  CHANNEL_SCHEMA_VERSION,
  canonicalJson,
  compareSemver,
} from '../remote-desktop/scripts/build-manifest.mjs'
import {
  formatSigningIdentity,
  parseDeveloperIdIdentity,
  resolveNotaryKeyPath,
} from '../remote-desktop/scripts/sign-mac.mjs'

const RD_DIR = path.resolve(import.meta.dirname, '..', 'remote-desktop')

const BUS_MAGIC_0 = 0x4b
const BUS_MAGIC_1 = 0x53
const BUS_VERSION = 1
const FRAME_OPEN = 0x01
const FRAME_ACK = 0x02
const FRAME_DATA = 0x03
const FRAME_CREDIT = 0x04
const FRAME_END = 0x05

const VIDEO_KIND_H264_CONFIG = 0x01
const VIDEO_KIND_H264_KEY = 0x02
const VIDEO_KIND_H264_DELTA = 0x03
const VIDEO_KIND_JPEG = 0x10

function encodeBusFrame(type, streamId, payload = Buffer.alloc(0)) {
  const hdr = Buffer.alloc(12)
  hdr[0] = BUS_MAGIC_0
  hdr[1] = BUS_MAGIC_1
  hdr[2] = BUS_VERSION
  hdr[3] = type
  hdr.writeUInt32BE(streamId, 4)
  hdr.writeUInt32BE(payload.length, 8)
  return Buffer.concat([hdr, payload])
}

function encodeControlMsg(obj) {
  const body = Buffer.from(JSON.stringify(obj), 'utf8')
  const hdr = Buffer.alloc(4)
  hdr.writeUInt32BE(body.length, 0)
  return Buffer.concat([hdr, body])
}

function encodeCredit(addBytes) {
  const buf = Buffer.alloc(4)
  buf.writeUInt32BE(addBytes, 0)
  return buf
}

function resolveCompiledBinary() {
  const explicit = process.env.KETTU_RD_BIN
  if (explicit) {
    const resolved = path.resolve(explicit)
    assert.ok(existsSync(resolved), `KETTU_RD_BIN does not exist: ${resolved}`)
    return resolved
  }
  const ext = process.platform === 'win32' ? '.exe' : ''
  const candidates = [
    path.join(RD_DIR, 'out', `yuyu-remote-desktop${ext}`),
    path.join(RD_DIR, 'out', 'yuyu-remote-desktop-darwin-universal'),
    path.join(RD_DIR, 'out', 'yuyu-remote-desktop-win32-x64.exe'),
    path.join(RD_DIR, 'target', 'release', `yuyu-remote-desktop${ext}`),
    path.join(RD_DIR, 'target', 'debug', `yuyu-remote-desktop${ext}`),
  ]
  return candidates.find((p) => existsSync(p)) ?? null
}

test('remote-desktop native-plugin.json and Cargo.toml metadata stay in sync', () => {
  const meta = JSON.parse(readFileSync(path.join(RD_DIR, 'native-plugin.json'), 'utf8'))
  assert.equal(meta.id, 'sh.kettu.remote-desktop')
  assert.equal(meta.name, 'Remote Desktop')
  assert.equal(meta.publisher, '@yuyu-works')
  assert.equal(meta.official, true)
  assert.equal(meta.runtimeTier, 3)
  assert.equal(meta.category, 'desktop')
  assert.equal(meta.headless, false)
  assert.equal(meta.streamBus, true)
  assert.deepEqual(meta.permissions, ['remote.hosts', 'remote.stream', 'desktop.control'])
  assert.deepEqual(meta.platforms, ['darwin', 'win32'])
  assert.deepEqual(meta.arches, ['arm64', 'x64'])
  assert.equal(meta.binaryName, 'yuyu-remote-desktop')
  assert.equal(meta.assets.darwin.binaryName, meta.binaryName)
  assert.equal(meta.assets.darwin.assetName, 'yuyu-remote-desktop-darwin-universal')
  assert.equal(meta.assets.win32.binaryName, 'yuyu-remote-desktop.exe')
  assert.equal(meta.assets.win32.assetName, 'yuyu-remote-desktop-win32-x64.exe')
  assert.equal(meta.minProtocolVersion, 4)
  assert.equal(meta.maxProtocolVersion, 4)
  assert.equal(meta.minKettuVersion, '0.1.72')
  assert.equal(meta.license, 'AGPL-3.0')
  const licenseText = readFileSync(path.join(RD_DIR, 'LICENSE'), 'utf8')
  assert.ok(licenseText.includes('GNU AFFERO GENERAL PUBLIC LICENSE'), 'remote-desktop must include AGPL-3.0 LICENSE')
  const readmeText = readFileSync(path.join(RD_DIR, 'README.md'), 'utf8')
  assert.ok(readmeText.includes('[AGPL-3.0](./LICENSE)'), 'remote-desktop README must link its own AGPL-3.0 LICENSE')
  assert.deepEqual(Object.keys(meta.locales).sort(), ['en', 'zh-CN'])
  assert.deepEqual(Object.keys(meta.releaseNotes).sort(), ['en', 'zh-CN'])

  const cargoToml = readFileSync(path.join(RD_DIR, 'Cargo.toml'), 'utf8')
  const verMatch = /\[workspace\.package\][\s\S]*?version\s*=\s*"([^"]+)"/.exec(cargoToml)
  assert.ok(verMatch, 'Cargo.toml must declare [workspace.package] version')
  assert.equal(verMatch[1], meta.version, 'Cargo.toml version must match native-plugin.json')
  // Yuyu Code compares versions with a build number as text, so 1.1.2+10 would not update 1.1.2+2.
  assert.doesNotMatch(meta.version, /\+\d\d/, 'a build number has one digit')

  const stdioRs = readFileSync(path.join(RD_DIR, 'crates', 'rd-protocol', 'src', 'stdio.rs'), 'utf8')
  const capabilities = /pub const PLUGIN_CAPABILITIES:[^=]+=\s*&\[([\s\S]*?)\];/.exec(stdioRs)?.[1]
  for (const name of ['audio.capture', 'capture.pause']) {
    assert.ok(capabilities?.includes(`"${name}"`), `missing capability ${name}`)
    assert.ok(readmeText.includes(`\`${name}\``), `missing documentation for ${name}`)
  }
  const protoMatch = /pub const PLUGIN_PROTOCOL_VERSION:\s*u32\s*=\s*(\d+);/.exec(stdioRs)
  assert.ok(protoMatch, 'stdio.rs must define PLUGIN_PROTOCOL_VERSION')
  assert.equal(Number(protoMatch[1]), meta.maxProtocolVersion)
  const minMatch = /pub const PLUGIN_MIN_PROTOCOL_VERSION:\s*u32\s*=\s*(\d+);/.exec(stdioRs)
  assert.ok(minMatch, 'stdio.rs must define PLUGIN_MIN_PROTOCOL_VERSION')
  assert.equal(Number(minMatch[1]), meta.minProtocolVersion)
})

test('remote-desktop build script runs when started directly, on Node with and without import.meta.main', () => {
  // Takes `import.meta.main` away from the script, as on Node before 22.18.
  const hook = `export async function load(url, context, next) {
    const loaded = await next(url, context)
    if (!url.endsWith('/build.mjs')) return loaded
    return { ...loaded, source: 'import.meta.main = undefined;' + Buffer.from(loaded.source).toString('utf8') }
  }`
  const asUrl = (code) => `data:text/javascript,${encodeURIComponent(code)}`
  const register = asUrl(`import { register } from 'node:module'; register(${JSON.stringify(asUrl(hook))})`)
  const run = (flags, ...args) => spawnSync(process.execPath, [...flags, ...args], { encoding: 'utf8' })

  const dir = mkdtempSync(path.join(tmpdir(), 'kettu-rd-build-'))
  try {
    const script = path.join(RD_DIR, 'build.mjs')
    const linkedDir = path.join(dir, 'linked dir')
    symlinkSync(RD_DIR, linkedDir, 'junction')
    const entries = [script, path.join(linkedDir, 'build.mjs')]
    if (process.platform !== 'win32') {
      const linkedFile = path.join(dir, 'linked-build.mjs')
      symlinkSync(script, linkedFile)
      entries.push(linkedFile)
    }
    const importer = path.join(dir, 'importer.mjs')
    writeFileSync(importer, `await import(${JSON.stringify(pathToFileURL(script).href)})\nconsole.log('imported')\n`)

    for (const flags of [[], ['--import', register]]) {
      const node = flags.length > 0 ? 'without import.meta.main' : 'as is'
      for (const entry of entries) {
        const res = run(flags, entry)
        assert.equal(res.status, 2, `${node}: ${entry}\n${res.stderr}`)
        assert.match(res.stderr, /^usage: node build\.mjs /m)
      }
      const imported = run(flags, importer)
      assert.equal(imported.status, 0, imported.stderr)
      assert.equal(imported.stdout.trim(), 'imported')
      assert.equal(imported.stderr, '', `${node}: importing the script must not run it`)
    }
  } finally {
    rmSync(dir, { recursive: true, force: true })
  }
})

test('remote-desktop channel manifest builder signs multi-platform darwin + win32 entries with Ed25519', () => {
  const { privateKey, publicKey } = generateKeyPairSync('ed25519')
  const privateKeyPem = privateKey.export({ format: 'pem', type: 'pkcs8' }).toString()
  const rawPubBase64 = Buffer.from(
    /** @type {{ x: string }} */ (publicKey.export({ format: 'jwk' })).x,
    'base64url',
  ).toString('base64')

  const work = mkdtempSync(path.join(tmpdir(), 'yuyu-rd-manifest-'))
  try {
    const macPath = path.join(work, 'yuyu-remote-desktop-darwin-universal')
    const winPath = path.join(work, 'yuyu-remote-desktop-win32-x64.exe')
    const macBytes = Buffer.from('fake-darwin-universal-binary-bytes')
    const winBytes = Buffer.from('fake-win32-x64-pe-binary-bytes')
    writeFileSync(macPath, macBytes)
    writeFileSync(winPath, winBytes)

    const v1 = buildAndSignChannelManifest({
      binaries: [
        { platform: 'darwin', binaryPath: macPath, notarized: true },
        { platform: 'win32', binaryPath: winPath, notarized: false },
      ],
      version: '1.0.0',
      privateKeyPem,
      publicKeyRawBase64: rawPubBase64,
      releasedAt: '2026-12-14T00:00:00Z',
    })

    assert.equal(v1.schemaVersion, CHANNEL_SCHEMA_VERSION)
    assert.equal(v1.pluginId, 'sh.kettu.remote-desktop')
    assert.equal(v1.releases.length, 2)

    const darwinEntry = v1.releases.find((r) => r.platforms.includes('darwin'))
    const winEntry = v1.releases.find((r) => r.platforms.includes('win32'))
    assert.ok(darwinEntry && winEntry)
    assert.equal(darwinEntry.binaryName, 'yuyu-remote-desktop')
    assert.equal(darwinEntry.signingIdentity, 'Yuyu Code · Team 6HR7NG45WU')
    assert.equal(darwinEntry.headless, false)
    assert.equal(darwinEntry.streamBus, true)
    assert.deepEqual(darwinEntry.permissions, ['remote.hosts', 'remote.stream', 'desktop.control'])
    assert.equal(
      darwinEntry.urls.github,
      'https://github.com/yuyu-works/native-plugins/releases/download/remote-desktop-v1.0.0/yuyu-remote-desktop-darwin-universal',
    )
    assert.equal(winEntry.binaryName, 'yuyu-remote-desktop.exe')
    assert.equal(winEntry.signingIdentity, 'Yuyu Code Release Signing Key')
    assert.deepEqual(winEntry.arches, ['x64'])
    assert.equal(
      winEntry.urls.github,
      'https://github.com/yuyu-works/native-plugins/releases/download/remote-desktop-v1.0.0/yuyu-remote-desktop-win32-x64.exe',
    )

    // Verify per-binary Ed25519 signatures match `${binaryName}\n + bytes`.
    assert.equal(
      verify(
        null,
        Buffer.concat([Buffer.from('yuyu-remote-desktop\n', 'utf8'), macBytes]),
        publicKey,
        Buffer.from(darwinEntry.signature, 'base64'),
      ),
      true,
    )
    assert.equal(
      verify(
        null,
        Buffer.concat([Buffer.from('yuyu-remote-desktop.exe\n', 'utf8'), winBytes]),
        publicKey,
        Buffer.from(winEntry.signature, 'base64'),
      ),
      true,
    )

    // Verify channel manifest signature with exact domain prefix.
    const { signature, ...unsigned } = v1
    const payload = Buffer.from(`${CHANNEL_MANIFEST_SIGNING_DOMAIN}${canonicalJson(unsigned)}`, 'utf8')
    assert.equal(verify(null, payload, publicKey, Buffer.from(signature, 'base64url')), true)

    // Verify retaining prior multi-platform releases on 1.1.0 without colliding platforms.
    const v2 = buildAndSignChannelManifest({
      binaries: [
        { platform: 'darwin', binaryPath: macPath, notarized: true },
        { platform: 'win32', binaryPath: winPath, notarized: false },
      ],
      version: '1.1.0',
      privateKeyPem,
      publicKeyRawBase64: rawPubBase64,
      releasedAt: '2026-12-15T00:00:00Z',
      previousReleases: v1.releases,
    })
    assert.equal(v2.releases.length, 4)
    assert.deepEqual(
      v2.releases.map((r) => `${r.version}:${r.platforms[0]}`),
      ['1.1.0:darwin', '1.1.0:win32', '1.0.0:darwin', '1.0.0:win32'],
    )

    // A new build of 1.1.0 goes before it. The mirror has it in the same folder under another name.
    const rebuilt = buildAndSignChannelManifest({
      binaries: [
        { platform: 'darwin', binaryPath: macPath, notarized: true },
        { platform: 'win32', binaryPath: winPath, notarized: false },
      ],
      version: '1.1.0+2',
      privateKeyPem,
      publicKeyRawBase64: rawPubBase64,
      releasedAt: '2026-12-16T00:00:00Z',
      previousReleases: v2.releases,
    })
    assert.deepEqual(
      rebuilt.releases.map((r) => `${r.version}:${r.platforms[0]}`),
      ['1.1.0+2:darwin', '1.1.0+2:win32', '1.1.0:darwin', '1.1.0:win32', '1.0.0:darwin', '1.0.0:win32'],
    )
    assert.equal(
      rebuilt.releases[1].urls.github,
      'https://github.com/yuyu-works/native-plugins/releases/download/remote-desktop-v1.1.0%2B2/yuyu-remote-desktop-win32-x64.exe',
    )
    const onMirror = rebuilt.releases.map((r) => new URL(r.urls.mirror).pathname)
    assert.deepEqual(onMirror, [
      '/native-plugins/sh.kettu.remote-desktop/v1.1.0/yuyu-remote-desktop-darwin-universal-b2',
      '/native-plugins/sh.kettu.remote-desktop/v1.1.0/yuyu-remote-desktop-win32-x64-b2.exe',
      '/native-plugins/sh.kettu.remote-desktop/v1.1.0/yuyu-remote-desktop-darwin-universal',
      '/native-plugins/sh.kettu.remote-desktop/v1.1.0/yuyu-remote-desktop-win32-x64.exe',
      '/native-plugins/sh.kettu.remote-desktop/v1.0.0/yuyu-remote-desktop-darwin-universal',
      '/native-plugins/sh.kettu.remote-desktop/v1.0.0/yuyu-remote-desktop-win32-x64.exe',
    ])
    // The mirror serves an .exe from no other path than this.
    const served = /^\/native-plugins\/[a-z0-9.-]+\/v[0-9]+\.[0-9]+\.[0-9]+\/[A-Za-z0-9][A-Za-z0-9._-]*\.exe$/
    for (const exe of onMirror.filter((_, i) => i % 2)) assert.match(exe, served)
  } finally {
    rmSync(work, { recursive: true, force: true })
  }
})

test('remote-desktop build numbers sort after their release and before the next one', () => {
  const versions = ['1.1.2-rc.1', '1.1.2', '1.1.2+2', '1.1.2+10', '1.1.3-rc.1', '1.1.3']
  for (const [i, a] of versions.entries()) {
    for (const [j, b] of versions.entries()) {
      assert.equal(compareSemver(a, b), Math.sign(i - j), `${a} against ${b}`)
    }
  }
})

test('remote-desktop helper bundle keeps "+" out of the versions macOS reads', () => {
  const work = mkdtempSync(path.join(tmpdir(), 'yuyu-rd-bundle-'))
  try {
    const binary = path.join(work, 'binary')
    writeFileSync(binary, 'test')
    for (const [version, shown, build] of [
      ['1.1.2+2', '1.1.2', '1.1.2.2'],
      ['1.1.3', '1.1.3', '1.1.3'],
    ]) {
      const bundle = buildMacAppBundle(binary, work, version)
      const plist = readFileSync(path.join(bundle, 'Contents', 'Info.plist'), 'utf8')
      const value = (key) => new RegExp(`<key>${key}</key>\\s*<string>(.*)</string>`).exec(plist)?.[1]
      assert.equal(value('CFBundleShortVersionString'), shown)
      assert.equal(value('CFBundleVersion'), build)
    }
  } finally {
    rmSync(work, { recursive: true, force: true })
  }
})

test('remote-desktop sign-mac helpers parse identity and resolve notary keys', () => {
  const work = mkdtempSync(path.join(tmpdir(), 'yuyu-rd-sign-test-'))
  try {
    const samplePem = '-----BEGIN PRIVATE KEY-----\nTESTKEYDATA\n-----END PRIVATE KEY-----'
    const fromRaw = resolveNotaryKeyPath(samplePem, work)
    assert.equal(readFileSync(fromRaw, 'utf8'), `${samplePem}\n`)
    const fromB64 = resolveNotaryKeyPath(Buffer.from(samplePem, 'utf8').toString('base64'), work)
    assert.equal(readFileSync(fromB64, 'utf8'), `${samplePem}\n`)

    const id = parseDeveloperIdIdentity(
      '  1) 0123456789ABCDEF0123456789ABCDEF01234567 "Developer ID Application: Test Publisher (6HR7NG45WU)"\n',
    )
    assert.deepEqual(id, {
      hash: '0123456789ABCDEF0123456789ABCDEF01234567',
      name: 'Developer ID Application: Test Publisher (6HR7NG45WU)',
    })
    assert.equal(formatSigningIdentity(id.name), 'Yuyu Code · Team 6HR7NG45WU')
    assert.throws(() => formatSigningIdentity('Developer ID Application: Test (1234567890)'))
  } finally {
    rmSync(work, { recursive: true, force: true })
  }
})

if (process.platform === 'win32') {
  test('remote-desktop Windows file properties match the installed binary', (t) => {
    const binPath = resolveCompiledBinary()
    if (!binPath) return t.skip('build the Windows binary first')
    const version = JSON.parse(readFileSync(path.join(RD_DIR, 'native-plugin.json'), 'utf8')).version
    const [major, minor, patch, build = 0] = version.split(/[.+]/).map(Number)
    const output = execFileSync('powershell.exe', [
      '-NoProfile',
      '-NonInteractive',
      '-Command',
      '(Get-Item -LiteralPath $env:KETTU_RD_BIN).VersionInfo | Select-Object ProductName, FileDescription, OriginalFilename, ProductVersion, FileMajorPart, FileMinorPart, FileBuildPart, FilePrivatePart | ConvertTo-Json -Compress',
    ], { encoding: 'utf8', env: { ...process.env, KETTU_RD_BIN: binPath } })
    assert.deepEqual(JSON.parse(output), {
      ProductName: 'Yuyu Code',
      FileDescription: 'Yuyu Code Remote Desktop',
      OriginalFilename: 'yuyu-remote-desktop.exe',
      ProductVersion: version,
      FileMajorPart: major,
      FileMinorPart: minor,
      FileBuildPart: patch,
      FilePrivatePart: build,
    })
  })
}

test('remote-desktop binary E2E: stdio handshake, 0600 Stream Bus, H.264 avcC+IDR+delta, JPEG, read-only guard, and quit', async (t) => {
  const binPath = resolveCompiledBinary()
  if (!binPath) {
    t.skip('yuyu-remote-desktop binary not built yet; build via remote-desktop/build.mjs')
    return
  }

  const workDir = mkdtempSync(path.join(tmpdir(), 'krd-e2e-'))
  const socketPath =
    process.platform === 'win32'
      ? `\\\\.\\pipe\\yuyu-rd-test-${randomBytes(8).toString('hex')}`
      : path.join(workDir, 'bus.sock')
  const token = randomBytes(32)
  const tokenHex = token.toString('hex')

  /** @type {net.Socket | null} */
  let busSocket = null
  let authBuffer = Buffer.alloc(0)
  let authenticated = false
  let frameBuf = Buffer.alloc(0)

  /** @type {Map<number, Buffer>} */
  const controlBuffers = new Map()
  /** @type {Map<number, Buffer>} */
  const videoBuffers = new Map()
  /** @type {Map<number, any>} */
  const acks = new Map()
  /** @type {Set<number>} */
  const endedStreams = new Set()
  /** @type {Array<{ streamId: number, msg: any }>} */
  const controlMsgs = []
  /** @type {Array<{ streamId: number, version: number, kind: number, displayIndex: number, flags: number, seq: number, timestampUs: bigint, width: number, height: number, payload: Buffer }>} */
  const videoPackets = []
  /** @type {Array<() => void>} */
  const waiters = []
  const notify = () => {
    for (const w of waiters.splice(0)) w()
  }
  const waitFor = async (predicate, timeoutMs = 10_000, label = 'condition') => {
    const deadline = Date.now() + timeoutMs
    while (!predicate()) {
      const remaining = deadline - Date.now()
      if (remaining <= 0) {
        throw new Error(`Timed out waiting for ${label}`)
      }
      await new Promise((resolve) => {
        const timer = setTimeout(() => resolve(undefined), Math.min(remaining, 100))
        waiters.push(() => {
          clearTimeout(timer)
          resolve(undefined)
        })
      })
    }
  }

  const server = net.createServer((socket) => {
    busSocket = socket
    socket.on('data', (chunk) => {
      if (!authenticated) {
        authBuffer = Buffer.concat([authBuffer, chunk])
        if (authBuffer.length < 32) return
        const receivedToken = authBuffer.subarray(0, 32)
        assert.deepEqual(receivedToken, token, 'Stream Bus must send exact 32-byte raw token first')
        authenticated = true
        frameBuf = Buffer.concat([frameBuf, authBuffer.subarray(32)])
        authBuffer = Buffer.alloc(0)
        notify()
      } else {
        frameBuf = Buffer.concat([frameBuf, chunk])
      }

      while (frameBuf.length >= 12) {
        assert.equal(frameBuf[0], BUS_MAGIC_0)
        assert.equal(frameBuf[1], BUS_MAGIC_1)
        assert.equal(frameBuf[2], BUS_VERSION)
        const type = frameBuf[3]
        const streamId = frameBuf.readUInt32BE(4)
        const payloadLen = frameBuf.readUInt32BE(8)
        if (frameBuf.length < 12 + payloadLen) break
        const payload = frameBuf.subarray(12, 12 + payloadLen)
        frameBuf = frameBuf.subarray(12 + payloadLen)

        if (type === FRAME_ACK) {
          acks.set(streamId, JSON.parse(payload.toString('utf8')))
        } else if (type === FRAME_END) {
          endedStreams.add(streamId)
        } else if (type === FRAME_DATA) {
          // Immediately replenish credit so test never stalls.
          socket.write(encodeBusFrame(FRAME_CREDIT, streamId, encodeCredit(payload.length)))

          if (controlBuffers.has(streamId)) {
            let buf = Buffer.concat([controlBuffers.get(streamId), payload])
            while (buf.length >= 4) {
              const len = buf.readUInt32BE(0)
              if (buf.length < 4 + len) break
              const msg = JSON.parse(buf.subarray(4, 4 + len).toString('utf8'))
              controlMsgs.push({ streamId, msg })
              buf = buf.subarray(4 + len)
            }
            controlBuffers.set(streamId, buf)
          } else if (videoBuffers.has(streamId)) {
            let buf = Buffer.concat([videoBuffers.get(streamId), payload])
            while (buf.length >= 24) {
              const version = buf[0]
              const kind = buf[1]
              const displayIndex = buf[2]
              const flags = buf[3]
              const seq = buf.readUInt32BE(4)
              const timestampUs = buf.readBigUInt64BE(8)
              const width = buf.readUInt16BE(16)
              const height = buf.readUInt16BE(18)
              const pLen = buf.readUInt32BE(20)
              if (buf.length < 24 + pLen) break
              const vPayload = Buffer.from(buf.subarray(24, 24 + pLen))
              videoPackets.push({
                streamId,
                version,
                kind,
                displayIndex,
                flags,
                seq,
                timestampUs,
                width,
                height,
                payload: vPayload,
              })
              buf = buf.subarray(24 + pLen)
            }
            videoBuffers.set(streamId, buf)
          }
        }
        notify()
      }
    })
  })

  await new Promise((resolve, reject) => {
    server.once('error', reject)
    server.listen(socketPath, () => {
      if (process.platform !== 'win32') {
        chmodSync(socketPath, 0o600)
      }
      resolve(undefined)
    })
  })

  const child = spawn(binPath, ['--synthetic-test-source'], {
    stdio: ['pipe', 'pipe', 'pipe'],
  })

  let stderrLog = ''
  child.stderr.on('data', (d) => {
    stderrLog += d.toString('utf8')
  })

  let stdoutBuf = ''
  /** @type {any[]} */
  const stdioMsgs = []
  child.stdout.on('data', (chunk) => {
    stdoutBuf += chunk.toString('utf8')
    let idx = stdoutBuf.indexOf('\n')
    while (idx >= 0) {
      const line = stdoutBuf.slice(0, idx).trim()
      stdoutBuf = stdoutBuf.slice(idx + 1)
      if (line) {
        stdioMsgs.push(JSON.parse(line))
        notify()
      }
      idx = stdoutBuf.indexOf('\n')
    }
  })

  const sendStdio = (obj) => {
    child.stdin.write(`${JSON.stringify(obj)}\n`)
  }

  try {
    // 1. Handshake -> 32-byte socket auth + rd.ready
    sendStdio({
      type: 'kettu.handshake',
      protocolVersion: 4,
      pluginId: 'sh.kettu.remote-desktop',
      streamBus: {
        socketPath,
        tokenHex,
        protocolVersion: 1,
      },
    })

    await waitFor(() => authenticated, 5000, '32-byte Stream Bus authentication')
    await waitFor(() => stdioMsgs.some((m) => m.type === 'rd.ready'), 5000, 'rd.ready')
    const expectedMeta = JSON.parse(readFileSync(path.join(RD_DIR, 'native-plugin.json'), 'utf8'))
    const ready = stdioMsgs.find((m) => m.type === 'rd.ready')
    assert.equal(ready.version, expectedMeta.version.split('+')[0])
    assert.equal(ready.protocolVersion, 4)
    const expectedCapabilities = [
      'input.releaseAll',
      'control.skipUnknown',
      'input.clicks',
      'cursor.image',
      'video.rate',
      'input.sideButtons',
    ]
    if (process.platform === 'darwin') expectedCapabilities.push('input.zoom', 'screen.cover')
    if (process.platform === 'win32' && Number(release().split('.')[2]) >= 19041) {
      expectedCapabilities.push('screen.cover')
    }
    if (process.platform === 'darwin' || process.platform === 'win32')
      expectedCapabilities.push('audio.capture', 'audio.mute')
    assert.deepEqual(ready.capabilities, expectedCapabilities)
    assert.equal(ready.permissions.screenRecording, true)
    assert.equal(ready.permissions.accessibility, true)
    assert.ok(Array.isArray(ready.displays) && ready.displays.length >= 1)

    sendStdio({ type: 'rd.audio.mute', on: true })
    await waitFor(
      () => stdioMsgs.some((m) => m.type === 'rd.audio.mute.state' && m.state === 'unsupported'),
      5000,
      'refuse to mute without an audio stream',
    )

    // 2. rd.probe and rd.requestPermission
    sendStdio({ type: 'rd.probe', id: 1 })
    await waitFor(
      () => stdioMsgs.some((m) => m.type === 'rd.probe.result' && m.id === 1),
      5000,
      'rd.probe.result',
    )
    sendStdio({ type: 'rd.requestPermission', id: 2, permission: 'screenRecording' })
    await waitFor(
      () => stdioMsgs.some((m) => m.type === 'rd.requestPermission.result' && m.id === 2),
      5000,
      'rd.requestPermission.result',
    )

    // 3. Open rd/control (stream 2) and rd/video (stream 4) for H.264 viewer
    assert.ok(busSocket)
    controlBuffers.set(2, Buffer.alloc(0))
    videoBuffers.set(4, Buffer.alloc(0))
    busSocket.write(
      encodeBusFrame(
        FRAME_OPEN,
        2,
        Buffer.from(
          JSON.stringify({
            channel: 'rd/control',
            initWindow: 262_144,
            meta: { viewerId: 'viewer-h264', via: 'direct' },
          }),
          'utf8',
        ),
      ),
    )
    busSocket.write(
      encodeBusFrame(
        FRAME_OPEN,
        4,
        Buffer.from(
          JSON.stringify({
            channel: 'rd/video',
            initWindow: 1_048_576,
            meta: { viewerId: 'viewer-h264' },
          }),
          'utf8',
        ),
      ),
    )

    await waitFor(() => acks.has(2) && acks.has(4), 5000, 'ACK on streams 2 and 4')
    assert.equal(acks.get(2).ok, true)
    assert.equal(acks.get(4).ok, true)

    // 4. Start H.264 session in READ-ONLY mode (`view`) first
    busSocket.write(
      encodeBusFrame(
        FRAME_DATA,
        2,
        encodeControlMsg({
          type: 'session.start',
          viewerId: 'viewer-h264',
          mode: 'view',
          quality: 'smooth',
          codec: 'h264',
          displayIndex: 0,
          mapPrimaryModifier: true,
        }),
      ),
    )

    await waitFor(
      () => controlMsgs.some((c) => c.streamId === 2 && c.msg.type === 'session.ready'),
      5000,
      'session.ready (h264)',
    )
    const sessionReady = controlMsgs.find((c) => c.streamId === 2 && c.msg.type === 'session.ready').msg
    assert.equal(sessionReady.viewerId, 'viewer-h264')
    assert.equal(sessionReady.codec, 'h264')
    assert.ok(sessionReady.width > 0 && sessionReady.height > 0)

    // 5. Verify real H264_CONFIG (avcC) + H264_KEY + video.ack + H264_DELTA
    await waitFor(
      () =>
        videoPackets.some((p) => p.streamId === 4 && p.kind === VIDEO_KIND_H264_CONFIG) &&
        videoPackets.some((p) => p.streamId === 4 && p.kind === VIDEO_KIND_H264_KEY),
      8000,
      'H264_CONFIG and H264_KEY',
    )
    const cfgPkt = videoPackets.find((p) => p.streamId === 4 && p.kind === VIDEO_KIND_H264_CONFIG)
    assert.equal(cfgPkt.version, 1)
    assert.equal(cfgPkt.payload[0], 1, 'avcC configurationVersion must be 1')
    assert.equal(cfgPkt.payload[4] & 0x03, 3, 'avcC lengthSizeMinusOne must be 3 (4-byte NAL length)')

    const keyPkt = videoPackets.find((p) => p.streamId === 4 && p.kind === VIDEO_KIND_H264_KEY)
    assert.ok(keyPkt.seq > cfgPkt.seq, 'keyframe seq must follow config seq')
    const firstNalLen = keyPkt.payload.readUInt32BE(0)
    assert.ok(firstNalLen > 0 && 4 + firstNalLen <= keyPkt.payload.length, 'valid 4-byte BE AVCC NAL')

    // Acknowledge frames (testing both legacy `{ seq, decodeMs }` and extended `{ recvAtUs, bytes }` acks)
    busSocket.write(
      encodeBusFrame(FRAME_DATA, 2, encodeControlMsg({ type: 'video.ack', seq: keyPkt.seq, decodeMs: 3.2 })),
    )
    await waitFor(
      () => videoPackets.some((p) => p.streamId === 4 && p.kind === VIDEO_KIND_H264_DELTA),
      8000,
      'H264_DELTA after ack',
    )
    const deltaPkt = videoPackets.find((p) => p.streamId === 4 && p.kind === VIDEO_KIND_H264_DELTA)
    assert.ok(deltaPkt.seq > keyPkt.seq)
    busSocket.write(
      encodeBusFrame(
        FRAME_DATA,
        2,
        encodeControlMsg({
          type: 'video.ack',
          seq: deltaPkt.seq,
          decodeMs: 2.8,
          recvAtUs: Number(deltaPkt.timestampUs) + 4_000,
          bytes: 24 + deltaPkt.payload.length,
        }),
      ),
    )

    // Verify periodic session.stats diagnostics telemetry is emitted cleanly
    await waitFor(
      () => controlMsgs.some((c) => c.streamId === 2 && c.msg.type === 'session.stats'),
      5000,
      'session.stats telemetry',
    )
    const statsMsg = controlMsgs.find((c) => c.streamId === 2 && c.msg.type === 'session.stats').msg
    assert.equal(typeof statsMsg.bitrateBps, 'number')
    assert.equal(typeof statsMsg.estimatedBandwidthBps, 'number')
    assert.equal(typeof statsMsg.keyframesLastMinute, 'number')
    assert.ok(statsMsg.idrReasons && typeof statsMsg.idrReasons.initial === 'number')
    assert.ok(statsMsg.timing && typeof statsMsg.timing.encodeMs === 'number')

    // 6. Verify strict read-only guard: input in `view` mode MUST be ignored (no cursor.state)
    const cursorCountBefore = controlMsgs.filter((c) => c.msg.type === 'cursor.state').length
    busSocket.write(
      encodeBusFrame(
        FRAME_DATA,
        2,
        encodeControlMsg({ type: 'input', event: { kind: 'mouseMoveRel', dx: 40, dy: 20 } }),
      ),
    )
    await new Promise((r) => setTimeout(r, 150))
    assert.equal(
      controlMsgs.filter((c) => c.msg.type === 'cursor.state').length,
      cursorCountBefore,
      'Read-only mode MUST ignore input events',
    )

    // A message and a value only a newer app has are passed over, and the steps below still work.
    busSocket.write(encodeBusFrame(FRAME_DATA, 2, encodeControlMsg({ type: 'clipboard.offer' })))
    busSocket.write(
      encodeBusFrame(
        FRAME_DATA,
        2,
        encodeControlMsg({ type: 'session.setQuality', quality: 'cinema' }),
      ),
    )

    // 7. Elevate to `control` mode -> mouseMoveRel emits cursor.state, text/key succeed cleanly
    busSocket.write(
      encodeBusFrame(FRAME_DATA, 2, encodeControlMsg({ type: 'session.setMode', mode: 'control' })),
    )
    busSocket.write(
      encodeBusFrame(
        FRAME_DATA,
        2,
        encodeControlMsg({ type: 'input', event: { kind: 'mouseMoveRel', dx: 64, dy: -36 } }),
      ),
    )
    busSocket.write(
      encodeBusFrame(
        FRAME_DATA,
        2,
        encodeControlMsg({ type: 'input', event: { kind: 'text', text: '你好世界🚀' } }),
      ),
    )
    await waitFor(
      () => controlMsgs.filter((c) => c.msg.type === 'cursor.state').length > cursorCountBefore,
      5000,
      'cursor.state after switching to control mode',
    )

    // 8. Verify video.pause -> resume immediately emits fresh H264_CONFIG + H264_KEY
    const keyCountBeforeResume = videoPackets.filter(
      (p) => p.streamId === 4 && p.kind === VIDEO_KIND_H264_KEY,
    ).length
    busSocket.write(
      encodeBusFrame(FRAME_DATA, 2, encodeControlMsg({ type: 'video.pause', paused: true })),
    )
    busSocket.write(
      encodeBusFrame(FRAME_DATA, 2, encodeControlMsg({ type: 'video.pause', paused: false })),
    )
    await waitFor(
      () =>
        videoPackets.filter((p) => p.streamId === 4 && p.kind === VIDEO_KIND_H264_KEY).length >
        keyCountBeforeResume,
      5000,
      'fresh H264_KEY after unpause',
    )

    // 9. Open second viewer in JPEG fallback mode (streams 6 & 8)
    controlBuffers.set(6, Buffer.alloc(0))
    videoBuffers.set(8, Buffer.alloc(0))
    busSocket.write(
      encodeBusFrame(
        FRAME_OPEN,
        6,
        Buffer.from(
          JSON.stringify({
            channel: 'rd/control',
            initWindow: 262_144,
            meta: { viewerId: 'viewer-jpeg', via: 'relay' },
          }),
          'utf8',
        ),
      ),
    )
    busSocket.write(
      encodeBusFrame(
        FRAME_OPEN,
        8,
        Buffer.from(
          JSON.stringify({
            channel: 'rd/video',
            initWindow: 1_048_576,
            meta: { viewerId: 'viewer-jpeg' },
          }),
          'utf8',
        ),
      ),
    )
    await waitFor(() => acks.has(6) && acks.has(8), 5000, 'ACK on JPEG streams 6 and 8')
    busSocket.write(
      encodeBusFrame(
        FRAME_DATA,
        6,
        encodeControlMsg({
          type: 'session.start',
          viewerId: 'viewer-jpeg',
          mode: 'view',
          quality: 'smooth',
          codec: 'jpeg',
          displayIndex: 0,
          mapPrimaryModifier: true,
          transportHint: 'relay',
        }),
      ),
    )
    await waitFor(
      () => videoPackets.some((p) => p.streamId === 8 && p.kind === VIDEO_KIND_JPEG),
      8000,
      'JPEG_FRAME on stream 8',
    )
    const jpgPkt = videoPackets.find((p) => p.streamId === 8 && p.kind === VIDEO_KIND_JPEG)
    assert.equal(jpgPkt.payload[0], 0xff)
    assert.equal(jpgPkt.payload[1], 0xd8, 'JPEG payload must begin with SOI (FF D8)')
    assert.equal(jpgPkt.payload[jpgPkt.payload.length - 2], 0xff)
    assert.equal(jpgPkt.payload[jpgPkt.payload.length - 1], 0xd9, 'JPEG payload must end with EOI (FF D9)')

    // 10. rd.disconnectAll -> clean END on active streams, then quit exits within 1000ms
    sendStdio({ type: 'rd.disconnectAll' })
    await waitFor(() => endedStreams.has(4) && endedStreams.has(8), 5000, 'END on streams after rd.disconnectAll')

    const quitStart = Date.now()
    const exitPromise = new Promise((resolve) => {
      child.once('exit', (code, signal) => resolve({ code, signal }))
    })
    sendStdio({ type: 'quit' })
    const exit = await Promise.race([
      exitPromise,
      new Promise((_, reject) => setTimeout(() => reject(new Error('Process did not exit within 1000ms')), 1000)),
    ])
    assert.equal(exit.code, 0, `expected clean exit code 0, stderr=${stderrLog}`)
    assert.ok(Date.now() - quitStart < 1000, 'graceful quit must complete within 1000ms')
  } finally {
    if (!child.killed && child.exitCode === null) {
      child.kill('SIGKILL')
    }
    busSocket?.destroy()
    server.close()
    rmSync(workDir, { recursive: true, force: true })
  }
})

test('remote-desktop binary names the protocol versions it speaks before it refuses a handshake', async (t) => {
  const binPath = resolveCompiledBinary()
  if (!binPath) {
    t.skip('yuyu-remote-desktop binary not built yet; build via remote-desktop/build.mjs')
    return
  }
  const child = spawn(binPath, ['--synthetic-test-source'], { stdio: ['pipe', 'pipe', 'ignore'] })
  const timer = setTimeout(() => child.kill('SIGKILL'), 5000)
  try {
    let stdout = ''
    child.stdout.on('data', (chunk) => {
      stdout += chunk.toString('utf8')
    })
    const closed = new Promise((resolve) => {
      child.once('close', (code) => resolve(code))
    })
    const handshake = {
      type: 'kettu.handshake',
      protocolVersion: 99,
      pluginId: 'sh.kettu.remote-desktop',
    }
    child.stdin.write(`${JSON.stringify(handshake)}\n`)
    assert.equal(await closed, 0)
    assert.deepEqual(
      stdout
        .trim()
        .split('\n')
        .map((line) => JSON.parse(line)),
      [{ type: 'rd.error', code: 'protocol_unsupported', min: 4, max: 4 }],
    )
  } finally {
    clearTimeout(timer)
  }
})

test('malformed cover requests do not interrupt stdio probes', (t) => {
  const bin = resolveCompiledBinary()
  if (!bin) return t.skip('remote-desktop binary not built')
  const input = [
    { type: 'kettu.handshake', protocolVersion: 4, pluginId: 'sh.kettu.remote-desktop' },
    { type: 'rd.cover', id: 1, on: 'wrong-type', image: '/private-image.jpg' },
    { type: 'rd.cover', id: 2, on: true, passKeys: [{ code: 42 }] },
    { type: 'rd.probe', id: 3 },
    { type: 'quit' },
  ].map((line) => JSON.stringify(line)).join('\n') + '\n'
  const { stdout, stderr, status } = spawnSync(bin, ['--synthetic-test-source'], {
    input, encoding: 'utf8', timeout: 5000,
  })
  assert.equal(status, 0)
  assert.doesNotMatch(stderr, /wrong-type|private-image/)
  const replies = stdout.trim().split('\n').map((line) => JSON.parse(line))
  assert.deepEqual(replies.map((m) => m.type), ['rd.ready', 'rd.probe.result'])
  assert.equal(replies[1].id, 3)
})

test('output recovery ignores capture commands and removes a broken journal', (t) => {
  const bin = resolveCompiledBinary()
  if (!bin) return t.skip('remote-desktop binary not built')
  const dir = mkdtempSync(path.join(tmpdir(), 'rd-output-'))
  try {
    const journal = path.join(dir, 'audio-mute.json')
    writeFileSync(journal, '{')
    const result = spawnSync(bin, ['--synthetic-test-source'], {
      env: { ...process.env, YUYU_RD_DATA_DIR: dir, YUYU_RD_RESTORE_ONLY: '1' },
      input: '{"type":"rd.probe","id":1}\n{"type":"quit"}\n',
      encoding: 'utf8',
      timeout: 5000,
    })
    assert.equal(result.status, 0)
    assert.equal(result.stdout, '')
    assert.equal(existsSync(journal), false)
  } finally {
    rmSync(dir, { recursive: true, force: true })
  }
})
