// @ts-check
// Standalone builder for Yuyu Code Remote Desktop (`sh.kettu.remote-desktop`).
// Builds the Rust workspace release binary (with embedded Swift bridge on macOS, DXGI/SendInput on
// Windows), optionally merges arm64 + x86_64 via `lipo --universal`, and optionally packages an
// isolated `Yuyu Code Remote Desktop.app` helper bundle (`CFBundleIdentifier = com.anzhiyu.yuyucode.remote-desktop.helper`).
//
// Usage:
//   node remote-desktop/build.mjs <destination directory> [--universal] [--name <filename>] [--app-bundle] [--debug]

import { spawnSync } from 'node:child_process'
import console from 'node:console'
import {
  chmodSync,
  copyFileSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  realpathSync,
  renameSync,
  rmSync,
  writeFileSync,
} from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join, resolve } from 'node:path'
import process from 'node:process'
import { fileURLToPath } from 'node:url'

const BINARY_NAME = 'yuyu-remote-desktop'
const MAC_BUNDLE_NAME = 'Yuyu Code Remote Desktop.app'
const MAC_BUNDLE_ID = 'com.anzhiyu.yuyucode.remote-desktop.helper'
const SAFE_BINARY_NAME = /^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$/

/**
 * @param {string[]} argv
 */
function parseArgs(argv) {
  /** @type {string | null} */
  let destination = null
  let universal = false
  let appBundle = false
  let debug = false
  /** @type {string | null} */
  let outputName = null

  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i]
    if (arg === '--universal') {
      universal = true
    } else if (arg === '--app-bundle') {
      appBundle = true
    } else if (arg === '--debug') {
      debug = true
    } else if (arg === '--name') {
      const next = argv[++i]
      if (!next || !SAFE_BINARY_NAME.test(next) || next.includes('..')) return null
      outputName = next
    } else if (arg.startsWith('--name=')) {
      const next = arg.slice('--name='.length)
      if (!next || !SAFE_BINARY_NAME.test(next) || next.includes('..')) return null
      outputName = next
    } else if (arg.startsWith('-')) {
      return null
    } else if (destination === null) {
      destination = arg
    } else {
      return null
    }
  }
  if (!destination) return null
  const defaultName = process.platform === 'win32' ? `${BINARY_NAME}.exe` : BINARY_NAME
  return {
    destination,
    universal,
    appBundle,
    debug,
    outputName: outputName ?? defaultName,
  }
}

/**
 * @param {string} cwd
 * @param {string[]} args
 */
function runCargo(cwd, args) {
  const res = spawnSync('cargo', args, { cwd, stdio: 'inherit' })
  if (res.error) throw res.error
  return res.status ?? 1
}

/**
 * Checks whether the active Rust sysroot contains `std` for `targetTriple`.
 * @param {string} targetTriple
 */
function hasRustTarget(targetTriple) {
  const sysroot = spawnSync('rustc', ['--print', 'sysroot'], { encoding: 'utf8' })
  if (sysroot.error || sysroot.status !== 0) return false
  const root = sysroot.stdout.trim()
  return existsSync(join(root, 'lib', 'rustlib', targetTriple, 'lib'))
}

/**
 * Atomically installs a built binary into `destPath`.
 * @param {string} srcPath
 * @param {string} destPath
 */
function atomicCopyBinary(srcPath, destPath) {
  mkdirSync(dirname(destPath), { recursive: true })
  const fresh = `${destPath}.new`
  copyFileSync(srcPath, fresh)
  if (process.platform !== 'win32') {
    chmodSync(fresh, 0o755)
  }
  renameSync(fresh, destPath)
}

/**
 * Materializes the isolated `Yuyu Code Remote Desktop.app` macOS helper bundle so macOS TCC tracks
 * Screen Recording and Accessibility permissions independently under `com.anzhiyu.yuyucode.remote-desktop.helper`.
 *
 * @param {string} binaryPath
 * @param {string} destinationDir
 * @param {string} version
 */
export function buildMacAppBundle(binaryPath, destinationDir, version) {
  const bundleDir = join(destinationDir, MAC_BUNDLE_NAME)
  const contentsDir = join(bundleDir, 'Contents')
  const macosDir = join(contentsDir, 'MacOS')
  // macOS takes only digits and periods in both versions, so 1.1.2+2 is build 1.1.2.2 of 1.1.2.
  const [shortVersion] = version.split('+')
  rmSync(bundleDir, { recursive: true, force: true })
  mkdirSync(macosDir, { recursive: true })

  const plist = `<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDevelopmentRegion</key>
  <string>en</string>
  <key>CFBundleDisplayName</key>
  <string>Yuyu Code Remote Desktop</string>
  <key>CFBundleExecutable</key>
  <string>${BINARY_NAME}</string>
  <key>CFBundleIdentifier</key>
  <string>${MAC_BUNDLE_ID}</string>
  <key>CFBundleInfoDictionaryVersion</key>
  <string>6.0</string>
  <key>CFBundleName</key>
  <string>Yuyu Code Remote Desktop</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleShortVersionString</key>
  <string>${shortVersion}</string>
  <key>CFBundleVersion</key>
  <string>${version.replace('+', '.')}</string>
  <key>LSMinimumSystemVersion</key>
  <string>13.0</string>
  <key>LSUIElement</key>
  <true/>
  <key>NSHighResolutionCapable</key>
  <true/>
  <key>NSScreenCaptureUsageDescription</key>
  <string>Yuyu Code Remote Desktop captures your screen only while you explicitly allow paired owner devices to view or control this Mac.</string>
</dict>
</plist>
`
  writeFileSync(join(contentsDir, 'Info.plist'), plist, 'utf8')
  const bundledBin = join(macosDir, BINARY_NAME)
  copyFileSync(binaryPath, bundledBin)
  chmodSync(bundledBin, 0o755)

  // Apply ad-hoc signature with explicit identifier so macOS TCC reliably binds permissions in local builds.
  const sign = spawnSync(
    'codesign',
    ['--force', '--sign', '-', '--identifier', MAC_BUNDLE_ID, bundleDir],
    { stdio: 'pipe', encoding: 'utf8' },
  )
  if (sign.error || sign.status !== 0) {
    console.warn(`${BINARY_NAME}: ad-hoc codesign warning: ${sign.stderr?.trim() || sign.error?.message}`)
  }
  return bundleDir
}

async function main() {
  const parsed = parseArgs(process.argv.slice(2))
  if (!parsed) {
    console.error(
      'usage: node build.mjs <destination directory> [--universal] [--name <filename>] [--app-bundle] [--debug]',
    )
    return 2
  }
  const { destination, universal, appBundle, debug, outputName } = parsed
  const here = dirname(fileURLToPath(import.meta.url))
  const meta = JSON.parse(readFileSync(join(here, 'native-plugin.json'), 'utf8'))
  const profileDir = debug ? 'debug' : 'release'
  const cargoProfileFlags = debug ? [] : ['--release']
  const destDir = resolve(destination)
  const targetBinPath = join(destDir, outputName)

  if (process.platform === 'darwin') {
    if (universal) {
      const armTriple = 'aarch64-apple-darwin'
      const x64Triple = 'x86_64-apple-darwin'
      const missing = [armTriple, x64Triple].filter((t) => !hasRustTarget(t))
      if (missing.length > 0) {
        console.error(
          `${BINARY_NAME}: --universal requires Rust std targets ${missing.join(', ')}. ` +
            'Install them with `rustup target add aarch64-apple-darwin x86_64-apple-darwin`, ' +
            'or omit --universal to build for the host architecture.',
        )
        return 1
      }
      const armStatus = runCargo(here, ['build', ...cargoProfileFlags, '--target', armTriple])
      if (armStatus !== 0) return armStatus
      const x64Status = runCargo(here, ['build', ...cargoProfileFlags, '--target', x64Triple])
      if (x64Status !== 0) return x64Status

      const armBin = join(here, 'target', armTriple, profileDir, BINARY_NAME)
      const x64Bin = join(here, 'target', x64Triple, profileDir, BINARY_NAME)
      const work = mkdtempSync(join(tmpdir(), `${BINARY_NAME}-lipo-`))
      try {
        const merged = join(work, outputName)
        const lipo = spawnSync('lipo', ['-create', '-output', merged, armBin, x64Bin], {
          stdio: 'inherit',
        })
        if (lipo.error) throw lipo.error
        if (lipo.status !== 0) {
          console.error(`${BINARY_NAME}: lipo failed`)
          return lipo.status ?? 1
        }
        atomicCopyBinary(merged, targetBinPath)
      } finally {
        rmSync(work, { recursive: true, force: true })
      }
      console.log(`${BINARY_NAME}: built ${targetBinPath} (universal: arm64+x86_64)`)
    } else {
      const status = runCargo(here, ['build', ...cargoProfileFlags])
      if (status !== 0) return status
      const built = join(here, 'target', profileDir, BINARY_NAME)
      atomicCopyBinary(built, targetBinPath)
      console.log(`${BINARY_NAME}: built ${targetBinPath} (darwin-${process.arch})`)
    }

    if (appBundle) {
      const bundleDir = buildMacAppBundle(targetBinPath, destDir, meta.version)
      console.log(`${BINARY_NAME}: packaged macOS helper bundle at ${bundleDir}`)
    }
    return 0
  }

  if (process.platform === 'win32') {
    const status = runCargo(here, ['build', ...cargoProfileFlags])
    if (status !== 0) return status
    const built = join(here, 'target', profileDir, `${BINARY_NAME}.exe`)
    atomicCopyBinary(built, targetBinPath)
    console.log(`${BINARY_NAME}: built ${targetBinPath} (win32-${process.arch})`)
    return 0
  }

  // Linux or other Unix host: build host binary for diagnostics/testing.
  const status = runCargo(here, ['build', ...cargoProfileFlags])
  if (status !== 0) return status
  const built = join(here, 'target', profileDir, BINARY_NAME)
  atomicCopyBinary(built, targetBinPath)
  console.log(`${BINARY_NAME}: built ${targetBinPath} (${process.platform}-${process.arch})`)
  return 0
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
  process.exitCode = await main()
}
