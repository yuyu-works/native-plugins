// @ts-check
// Generates and Ed25519-signs the independent multi-platform Tier 3 native plugin channel manifest
// (`manifest.json`, schemaVersion 2) for `sh.kettu.remote-desktop`.
//
// Signing rules (matching Yuyu Code's channel verifier):
//   - Entry binary signature: sign("${binaryName}\n" + binaryBytes, UPDATE_SIGNING_KEY)
//   - Channel manifest signature: sign("kettu-native-plugin-channel-v1\n" + canonicalJson(unsigned), UPDATE_SIGNING_KEY)

import { createHash, createPrivateKey, createPublicKey, sign, verify } from 'node:crypto'
import { existsSync, mkdirSync, readFileSync, realpathSync, writeFileSync } from 'node:fs'
import { dirname, parse, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import { releasePublicKey, signingLabel } from '../../release-key.mjs'

export const CHANNEL_MANIFEST_SIGNING_DOMAIN = 'kettu-native-plugin-channel-v1\n'
export const CHANNEL_SCHEMA_VERSION = 2
export const DEFAULT_MIRROR_BASE_URL = 'https://yuyu-code-download.anzhiyu.com/native-plugins'
export const DEFAULT_GITHUB_RELEASES_BASE_URL = 'https://github.com/yuyu-works/native-plugins/releases/download'
export const DEFAULT_SIGNING_IDENTITY = 'Yuyu Code · Team 6HR7NG45WU'
// "1.1.2+2" is a new build of 1.1.2: unlike in semver, it sorts after 1.1.2.
const SAFE_VERSION_RE =
  /^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(?:-([0-9A-Za-z.-]{1,64}))?(?:\+([1-9]\d*))?$/
const MAX_RETAINED_ENTRIES = 16

/**
 * Recursive deterministic JSON serialization matching Yuyu Code's client verifier byte-for-byte.
 *
 * @param {unknown} value
 * @returns {string}
 */
export function canonicalJson(value) {
  if (value === null || typeof value !== 'object') return JSON.stringify(value)
  if (Array.isArray(value)) return `[${value.map((item) => canonicalJson(item)).join(',')}]`
  const entries = Object.entries(/** @type {Record<string, unknown>} */ (value))
    .filter(([, v]) => v !== undefined)
    .sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0))
  return `{${entries.map(([k, v]) => `${JSON.stringify(k)}:${canonicalJson(v)}`).join(',')}}`
}

/** @param {string} rawBase64 */
function toEd25519PublicKey(rawBase64) {
  return createPublicKey({
    key: {
      kty: 'OKP',
      crv: 'Ed25519',
      x: Buffer.from(rawBase64, 'base64').toString('base64url'),
    },
    format: 'jwk',
  })
}

/**
 * Compares two versions (`a` vs `b`), build numbers last; returns -1, 0, or 1.
 *
 * @param {string} a
 * @param {string} b
 * @returns {number}
 */
export function compareSemver(a, b) {
  const ma = SAFE_VERSION_RE.exec(a)
  const mb = SAFE_VERSION_RE.exec(b)
  if (!ma || !mb) return a.localeCompare(b)
  for (let i = 1; i <= 3; i++) {
    const diff = Number(ma[i]) - Number(mb[i])
    if (diff !== 0) return Math.sign(diff)
  }
  const pa = ma[4]
  const pb = mb[4]
  if (pa === pb) return Math.sign(Number(ma[5] ?? 0) - Number(mb[5] ?? 0))
  if (pa === undefined) return 1
  if (pb === undefined) return -1
  return pa < pb ? -1 : 1
}

/**
 * Where the mirror keeps a file of `version`, below the plugin's folder. A new build joins its
 * release there with its number in the name ("v1.1.2/name-b2.exe"): the mirror serves an .exe only
 * from "v<major>.<minor>.<patch>/", and nothing on it is ever replaced.
 *
 * @param {string} version
 * @param {string} name
 */
export function mirrorPath(version, name) {
  const [release, build] = version.split('+')
  const { name: stem, ext } = parse(name)
  return `v${release}/${build ? `${stem}-b${build}${ext}` : name}`
}

/** @param {Record<string, unknown>} entry */
function releaseRetentionKey(entry) {
  const platforms = Array.isArray(entry.platforms) ? [...entry.platforms].sort().join(',') : ''
  const arches = Array.isArray(entry.arches) ? [...entry.arches].sort().join(',') : ''
  return `${String(entry.version)}|${platforms}|${arches}`
}

/**
 * @typedef {{
 *   platform: 'darwin' | 'win32'
 *   binaryPath: string
 *   notarized?: boolean
 *   signingIdentity?: string
 * }} PlatformBinarySpec
 */

/**
 * @param {{
 *   metaPath?: string
 *   binaries: PlatformBinarySpec[]
 *   privateKeyPem: string
 *   publicKeyRawBase64?: string
 *   version?: string
 *   releasedAt?: string
 *   mirrorBaseUrl?: string
 *   githubBaseUrl?: string
 *   previousReleases?: Record<string, unknown>[]
 * }} options
 */
export function buildAndSignChannelManifest(options) {
  if (!Array.isArray(options.binaries) || options.binaries.length === 0) {
    throw new Error('At least one platform binary must be provided')
  }

  const metaPath =
    options.metaPath ?? fileURLToPath(new URL('../native-plugin.json', import.meta.url))
  const meta = JSON.parse(readFileSync(metaPath, 'utf8'))
  const version = (options.version ?? meta.version).trim()
  if (!SAFE_VERSION_RE.test(version)) {
    throw new Error(`Invalid plugin semver: ${version}`)
  }

  const pem = options.privateKeyPem.trim()
  if (!pem) throw new Error('UPDATE_SIGNING_KEY is required')
  const privateKey = createPrivateKey(pem)
  if (privateKey.asymmetricKeyType !== 'ed25519') {
    throw new Error('UPDATE_SIGNING_KEY must be an Ed25519 private key')
  }
  const publicKey = toEd25519PublicKey(options.publicKeyRawBase64 ?? releasePublicKey())

  const mirrorBase = (options.mirrorBaseUrl ?? DEFAULT_MIRROR_BASE_URL).replace(/\/+$/, '')
  const githubBase = (options.githubBaseUrl ?? DEFAULT_GITHUB_RELEASES_BASE_URL).replace(/\/+$/, '')
  const tag = `remote-desktop-v${version}`

  const freshEntries = []
  for (const spec of options.binaries) {
    const assetSpec = meta.assets?.[spec.platform]
    if (!assetSpec) {
      throw new Error(`Unsupported platform asset in native-plugin.json: ${spec.platform}`)
    }
    const binaryBytes = readFileSync(spec.binaryPath)
    if (binaryBytes.length === 0) throw new Error(`Empty binary: ${spec.binaryPath}`)
    const sha256 = createHash('sha256').update(binaryBytes).digest('hex')
    const binaryName = assetSpec.binaryName
    const assetName = assetSpec.assetName

    const binaryMessage = Buffer.concat([Buffer.from(`${binaryName}\n`, 'utf8'), binaryBytes])
    const binarySignature = sign(null, binaryMessage, privateKey)
    if (!verify(null, binaryMessage, publicKey, binarySignature)) {
      throw new Error(
        `Release public key does not match UPDATE_SIGNING_KEY for ${spec.platform} binary signature`,
      )
    }

    freshEntries.push({
      id: meta.id,
      name: meta.name,
      version,
      publisher: meta.publisher,
      official: meta.official,
      runtimeTier: 3,
      category: meta.category,
      headless: Boolean(meta.headless),
      streamBus: Boolean(meta.streamBus),
      ...(Array.isArray(meta.permissions) ? { permissions: meta.permissions } : {}),
      platforms: assetSpec.platforms,
      arches: assetSpec.arches,
      binaryName,
      sizeBytes: binaryBytes.length,
      sha256,
      urls: {
        mirror: `${mirrorBase}/${encodeURIComponent(meta.id)}/${mirrorPath(version, assetName)}`,
        github: `${githubBase}/${encodeURIComponent(tag)}/${encodeURIComponent(assetName)}`,
      },
      minProtocolVersion: meta.minProtocolVersion,
      maxProtocolVersion: meta.maxProtocolVersion,
      ...(meta.minKettuVersion ? { minKettuVersion: meta.minKettuVersion } : {}),
      signature: binarySignature.toString('base64'),
      signingIdentity: signingLabel(
        spec.signingIdentity,
        spec.platform === 'darwin' ? DEFAULT_SIGNING_IDENTITY : 'Yuyu Code Release Signing Key',
      ),
      license: meta.license,
      notarized: spec.platform === 'darwin' && spec.notarized === true,
      locales: meta.locales,
      ...(meta.releaseNotes ? { releaseNotes: meta.releaseNotes } : {}),
    })
  }

  const retained = new Map()
  for (const prev of options.previousReleases ?? []) {
    if (
      prev &&
      typeof prev === 'object' &&
      prev.id === meta.id &&
      typeof prev.version === 'string'
    ) {
      retained.set(releaseRetentionKey(prev), prev)
    }
  }
  for (const entry of freshEntries) {
    retained.set(releaseRetentionKey(entry), entry)
  }

  const releases = [...retained.values()]
    .sort((a, b) => {
      const verCmp = compareSemver(String(b.version), String(a.version))
      if (verCmp !== 0) return verCmp
      const pa = Array.isArray(a.platforms) ? String(a.platforms[0] ?? '') : ''
      const pb = Array.isArray(b.platforms) ? String(b.platforms[0] ?? '') : ''
      return pa.localeCompare(pb)
    })
    .slice(0, MAX_RETAINED_ENTRIES)

  const unsigned = {
    schemaVersion: CHANNEL_SCHEMA_VERSION,
    pluginId: meta.id,
    releasedAt: options.releasedAt ?? new Date().toISOString(),
    releases,
  }

  const payload = Buffer.from(`${CHANNEL_MANIFEST_SIGNING_DOMAIN}${canonicalJson(unsigned)}`, 'utf8')
  const manifestSignature = sign(null, payload, privateKey)
  if (!verify(null, payload, publicKey, manifestSignature)) {
    throw new Error('Release public key does not match UPDATE_SIGNING_KEY for channel manifest')
  }

  return {
    ...unsigned,
    signature: manifestSignature.toString('base64url'),
  }
}

/** @param {string | undefined} metaPath */
function readSignMeta(metaPath) {
  if (!metaPath || !existsSync(metaPath)) return {}
  const raw = JSON.parse(readFileSync(metaPath, 'utf8'))
  return {
    ...(typeof raw.notarized === 'boolean' ? { notarized: raw.notarized } : {}),
    ...(typeof raw.signingIdentity === 'string' && raw.signingIdentity.trim()
      ? { signingIdentity: raw.signingIdentity.trim() }
      : {}),
  }
}

/** @param {string[]} argv */
function parseArgs(argv) {
  /** @type {{
   *   version?: string
   *   darwinBinary?: string
   *   darwinMeta?: string
   *   win32Binary?: string
   *   win32Meta?: string
   *   previous?: string
   *   out?: string
   *   releasedAt?: string
   *   publicKey?: string
   * }} */
  const out = {}
  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i]
    if (arg === '--version') out.version = argv[++i]
    else if (arg === '--darwin-binary') out.darwinBinary = argv[++i]
    else if (arg === '--darwin-meta') out.darwinMeta = argv[++i]
    else if (arg === '--win32-binary') out.win32Binary = argv[++i]
    else if (arg === '--win32-meta') out.win32Meta = argv[++i]
    else if (arg === '--previous-manifest') out.previous = argv[++i]
    else if (arg === '--out') out.out = argv[++i]
    else if (arg === '--released-at') out.releasedAt = argv[++i]
    else if (arg === '--public-key') out.publicKey = argv[++i]
    else throw new Error(`Unknown argument: ${arg}`)
  }
  if ((!out.darwinBinary && !out.win32Binary) || !out.out) {
    throw new Error(
      'Usage: node build-manifest.mjs [--darwin-binary <path> [--darwin-meta <json>]] [--win32-binary <path> [--win32-meta <json>]] --out <manifest.json> [--version <ver>] [--previous-manifest <old.json>]',
    )
  }
  return out
}

/**
 * Whether Node was started with this file. `import.meta.main` only exists since Node 22.18 and
 * 24.2, so older versions compare the real paths, which also covers a symlinked script.
 */
function isEntryPoint() {
  if (typeof import.meta.main === 'boolean') return import.meta.main
  if (!process.argv[1]) return false
  try {
    return realpathSync(process.argv[1]) === realpathSync(fileURLToPath(import.meta.url))
  } catch {
    return false
  }
}

if (isEntryPoint()) {
  try {
    const args = parseArgs(process.argv.slice(2))
    /** @type {PlatformBinarySpec[]} */
    const binaries = []
    if (args.darwinBinary) {
      const meta = readSignMeta(args.darwinMeta)
      binaries.push({
        platform: 'darwin',
        binaryPath: resolve(args.darwinBinary),
        ...meta,
      })
    }
    if (args.win32Binary) {
      const meta = readSignMeta(args.win32Meta)
      binaries.push({
        platform: 'win32',
        binaryPath: resolve(args.win32Binary),
        notarized: false,
        ...meta,
      })
    }

    let previousReleases = []
    if (args.previous && existsSync(args.previous)) {
      try {
        const prev = JSON.parse(readFileSync(args.previous, 'utf8'))
        if (Array.isArray(prev.releases)) previousReleases = prev.releases
      } catch {
        // Ignore unreadable previous manifest
      }
    }

    const manifest = buildAndSignChannelManifest({
      binaries,
      version: args.version,
      releasedAt: args.releasedAt,
      privateKeyPem: process.env.UPDATE_SIGNING_KEY ?? '',
      publicKeyRawBase64: args.publicKey,
      previousReleases,
    })

    const outPath = resolve(args.out)
    mkdirSync(dirname(outPath), { recursive: true })
    writeFileSync(outPath, `${JSON.stringify(manifest, null, 2)}\n`, 'utf8')
    console.log(
      `Generated and signed ${outPath} (pluginId=${manifest.pluginId}, entries=${manifest.releases.map((r) => `${r.version}:${r.platforms.join('+')}`).join(', ')})`,
    )
  } catch (error) {
    console.error(error instanceof Error ? error.message : String(error))
    process.exitCode = 1
  }
}
