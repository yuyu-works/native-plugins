// @ts-check
// Signs and notarizes the standalone macOS binary or `.app` helper bundle for `sh.kettu.remote-desktop`
// with Apple Developer ID credentials, writing `{ notarized, signingIdentity }` metadata JSON.
// When `MAC_SIGNED != 'true'`, skips Developer ID signing and writes `notarized: false`.

import { execFileSync } from 'node:child_process'
import { randomBytes } from 'node:crypto'
import { existsSync, mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { basename, dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

/**
 * @param {string} output
 * @returns {{ hash: string, name: string } | null}
 */
export function parseDeveloperIdIdentity(output) {
  for (const line of output.split(/\r?\n/)) {
    const match = /^\s*\d+\)\s+([0-9A-Fa-f]{40})\s+"(Developer ID Application:[^"]+)"/.exec(line)
    if (match) return { hash: match[1], name: match[2] }
  }
  return null
}

/**
 * @param {string} identityName
 * @returns {string}
 */
export function formatSigningIdentity(identityName) {
  // The certificate holder's name must never appear in logs or release metadata.
  if (!/^Developer ID Application: .+ \(6HR7NG45WU\)$/.test(identityName.trim())) {
    throw new Error('Expected a Developer ID Application certificate for team 6HR7NG45WU')
  }
  return 'Yuyu Code · Team 6HR7NG45WU'
}

/** @param {string} rawLink */
function readCertificateBytes(rawLink) {
  const trimmed = rawLink.trim()
  if (trimmed.startsWith('file://')) return readFileSync(new URL(trimmed))
  if (trimmed.startsWith('/') || trimmed.endsWith('.p12')) return readFileSync(trimmed)
  return Buffer.from(trimmed.replace(/\s+/g, ''), 'base64')
}

/** @param {string} command @param {string[]} args */
function run(command, args) {
  return execFileSync(command, args, { encoding: 'utf8', stdio: ['ignore', 'pipe', 'inherit'] })
}

function listUserKeychains() {
  const out = run('security', ['list-keychains', '-d', 'user'])
  const keychains = []
  for (const line of out.split(/\r?\n/)) {
    const match = /^\s*"([^"]+)"\s*$/.exec(line)
    if (match) keychains.push(match[1])
  }
  return keychains
}

/** @param {string[]} argv */
function parseArgs(argv) {
  /** @type {string | null} */
  let binaryPath = null
  /** @type {string | null} */
  let metaPath = null
  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i]
    if (arg === '--meta') metaPath = argv[++i] ?? null
    else if (arg.startsWith('--meta=')) metaPath = arg.slice('--meta='.length)
    else if (!arg.startsWith('-') && binaryPath === null) binaryPath = arg
    else throw new Error(`Unknown argument: ${arg}`)
  }
  if (!binaryPath) throw new Error('Usage: node sign-mac.mjs <binaryOrAppPath> [--meta <metaJsonPath>]')
  return { binaryPath: resolve(binaryPath), metaPath: metaPath ? resolve(metaPath) : null }
}

/**
 * Resolves `APPLE_API_KEY` to a `.p8` file path for `xcrun notarytool submit --key`:
 * - When given raw PEM contents (or base64-encoded PEM) from GitHub Secrets, writes a `0600` temp file inside `workDir`.
 * - When given an existing file path, returns it as-is.
 *
 * @param {string} rawKey
 * @param {string} workDir
 * @returns {string}
 */
export function resolveNotaryKeyPath(rawKey, workDir) {
  const trimmed = rawKey.trim()
  if (!trimmed) throw new Error('APPLE_API_KEY is empty')
  if (trimmed.includes('-----BEGIN')) {
    const out = join(workDir, 'notarization-key.p8')
    writeFileSync(out, `${trimmed}\n`, { mode: 0o600 })
    return out
  }
  if (!trimmed.includes('\n') && existsSync(trimmed)) {
    return resolve(trimmed)
  }
  const decoded = Buffer.from(trimmed.replace(/\s+/g, ''), 'base64').toString('utf8').trim()
  if (decoded.includes('-----BEGIN')) {
    const out = join(workDir, 'notarization-key.p8')
    writeFileSync(out, `${decoded}\n`, { mode: 0o600 })
    return out
  }
  throw new Error('APPLE_API_KEY must be an existing .p8 file path or PEM private key contents')
}

/** @param {string} targetPath @param {NodeJS.ProcessEnv} env */
function signAndNotarizeTarget(targetPath, env) {
  if (env.MAC_SIGNED !== 'true') {
    console.log(`[remote-desktop] MAC_SIGNED != true, skipping Developer ID signing: ${basename(targetPath)}`)
    return { notarized: false, signingIdentity: 'Ad-hoc (unsigned)' }
  }
  const cscLink = env.CSC_LINK ?? ''
  const cscPassword = env.CSC_KEY_PASSWORD ?? ''
  if (!cscLink.trim() || !cscPassword) {
    throw new Error('MAC_SIGNED=true requires CSC_LINK and CSC_KEY_PASSWORD')
  }

  const workDir = mkdtempSync(join(tmpdir(), 'yuyu-rd-sign-'))
  const keychainPath = join(workDir, 'signing.keychain-db')
  const keychainPass = randomBytes(24).toString('hex')
  const p12Path = join(workDir, 'cert.p12')
  const previousKeychains = listUserKeychains()
  const isAppBundle = targetPath.endsWith('.app')
  let keychainCreated = false

  try {
    writeFileSync(p12Path, readCertificateBytes(cscLink), { mode: 0o600 })
    run('security', ['create-keychain', '-p', keychainPass, keychainPath])
    keychainCreated = true
    run('security', ['set-keychain-settings', '-lut', '21600', keychainPath])
    run('security', ['unlock-keychain', '-p', keychainPass, keychainPath])
    run('security', [
      'import',
      p12Path,
      '-k',
      keychainPath,
      '-P',
      cscPassword,
      '-T',
      '/usr/bin/codesign',
      '-T',
      '/usr/bin/security',
    ])
    run('security', [
      'set-key-partition-list',
      '-S',
      'apple-tool:,apple:,codesign:',
      '-s',
      '-k',
      keychainPass,
      keychainPath,
    ])
    run('security', ['list-keychains', '-d', 'user', '-s', keychainPath, ...previousKeychains])

    const identityOut = run('security', ['find-identity', '-v', '-p', 'codesigning', keychainPath])
    const identity = parseDeveloperIdIdentity(identityOut)
    if (!identity) throw new Error('Developer ID Application identity not found in temporary keychain')
    const signingIdentity = formatSigningIdentity(identity.name)

    const signArgs = ['--force']
    if (isAppBundle) signArgs.push('--deep')
    signArgs.push(
      '--options',
      'runtime',
      '--timestamp',
      '--keychain',
      keychainPath,
      '--sign',
      identity.hash,
      targetPath,
    )
    run('codesign', signArgs)
    run('codesign', ['--verify', '--strict', '--verbose=2', targetPath])

    const zipPath = join(workDir, `${basename(targetPath)}.zip`)
    run('ditto', ['-c', '-k', '--keepParent', targetPath, zipPath])

    const notaryArgs = ['notarytool', 'submit', zipPath, '--wait']
    if (env.APPLE_API_KEY && env.APPLE_API_KEY_ID && env.APPLE_API_ISSUER) {
      const keyPath = resolveNotaryKeyPath(env.APPLE_API_KEY, workDir)
      notaryArgs.push('--key', keyPath, '--key-id', env.APPLE_API_KEY_ID, '--issuer', env.APPLE_API_ISSUER)
    } else if (env.APPLE_ID && env.APPLE_APP_SPECIFIC_PASSWORD && env.APPLE_TEAM_ID) {
      notaryArgs.push(
        '--apple-id',
        env.APPLE_ID,
        '--password',
        env.APPLE_APP_SPECIFIC_PASSWORD,
        '--team-id',
        env.APPLE_TEAM_ID,
      )
    } else {
      throw new Error('MAC_SIGNED=true requires Apple notarization credentials (API Key or Apple ID)')
    }

    const notaryOut = run('xcrun', notaryArgs)
    if (!/status:\s*Accepted/i.test(notaryOut)) {
      throw new Error(`Apple notarytool did not return Accepted:\n${notaryOut}`)
    }

    if (isAppBundle) {
      run('xcrun', ['stapler', 'staple', targetPath])
    }

    console.log(`[remote-desktop] Signed and notarized ${basename(targetPath)} (${signingIdentity})`)
    return { notarized: true, signingIdentity }
  } finally {
    if (previousKeychains.length > 0) {
      try {
        run('security', ['list-keychains', '-d', 'user', '-s', ...previousKeychains])
      } catch {
        // Ignore cleanup restore error
      }
    }
    if (keychainCreated) {
      try {
        run('security', ['delete-keychain', keychainPath])
      } catch {
        // Ignore cleanup delete error
      }
    }
    rmSync(workDir, { recursive: true, force: true })
  }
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
    const { binaryPath, metaPath } = parseArgs(process.argv.slice(2))
    const meta = signAndNotarizeTarget(binaryPath, process.env)
    if (metaPath) {
      mkdirSync(dirname(metaPath), { recursive: true })
      writeFileSync(metaPath, `${JSON.stringify(meta, null, 2)}\n`, 'utf8')
    }
  } catch (error) {
    console.error(error instanceof Error ? error.message : String(error))
    process.exitCode = 1
  }
}
