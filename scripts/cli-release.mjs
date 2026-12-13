#!/usr/bin/env node
import { execFileSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import fs from 'node:fs'
import path from 'node:path'
import process from 'node:process'
import { fileURLToPath } from 'node:url'
import cli from '../npm/bin/release-target.js'

const root = fileURLToPath(new URL('../', import.meta.url))
const limit = 256 * 1024 * 1024
const sha256 = bytes => createHash('sha256').update(bytes).digest('hex')

// Keep the five signed records in target-triple order, independent of download order.
const matrix = [
  ['aarch64-apple-darwin', 'aarch64', 'darwin', 'arm64'],
  ['aarch64-pc-windows-msvc', 'arm64', 'win32', 'arm64'],
  ['x86_64-apple-darwin', 'x86_64', 'darwin', 'x64'],
  ['x86_64-pc-windows-msvc', 'x64', 'win32', 'x64'],
  ['x86_64-unknown-linux-gnu', 'linux-x64', 'linux', 'x64'],
]

export const bsdtar = process.env.SKILLDO_RELEASE_TAR || (process.platform === 'win32'
  ? path.join(process.env.SystemRoot, 'System32', 'tar.exe')
  : process.platform === 'darwin' ? '/usr/bin/tar' : '/usr/bin/bsdtar')

function requireValid(ok, message) {
  if (!ok) throw new Error(message)
}

// Check machine type, not executable provenance or its internal version. Never run an archive member.
function matchesTarget(bytes, platform, arch) {
  if (bytes.length < 64) return false
  if (platform === 'win32') {
    const pe = bytes.readUInt32LE(0x3c)
    return bytes.readUInt16LE() === 0x5a4d && pe >= 64 && pe + 24 <= bytes.length &&
      bytes.readUInt32LE(pe) === 0x4550 && bytes.readUInt16LE(pe + 4) === (arch === 'x64' ? 0x8664 : 0xaa64) &&
      (bytes.readUInt16LE(pe + 22) & 0x2002) === 2
  }
  if (platform === 'darwin') {
    return bytes.readUInt32LE() === 0xfeedfacf && bytes.readUInt32LE(12) === 2 &&
      bytes.readUInt32LE(4) === (arch === 'x64' ? 0x01000007 : 0x0100000c)
  }
  return bytes.subarray(0, 7).equals(Buffer.from([0x7f, 69, 76, 70, 2, 1, 1])) &&
    [2, 3].includes(bytes.readUInt16LE(16)) && bytes.readUInt16LE(18) === 62
}

function inspect(dir, target, platform, arch) {
  const { archive: asset } = cli.releaseTarget(platform, arch)
  const names = fs.readdirSync(dir).filter(name => /^skilldo-cli-/i.test(name))
  requireValid(names.length === 2 && names.includes(asset) && names.includes(asset + '.sha256'),
    'Expected only ' + asset + ' and its checksum among CLI assets in ' + dir)
  const file = path.resolve(dir, asset)
  const meta = fs.lstatSync(file)
  const checksum = fs.lstatSync(file + '.sha256')
  requireValid(meta.isFile() && meta.size > 4 && meta.size <= limit && checksum.isFile() && checksum.size <= 512,
    'Invalid CLI archive or checksum: ' + asset)
  const data = fs.readFileSync(file)
  const hash = sha256(data)
  const match = fs.readFileSync(file + '.sha256', 'utf8').match(/^([a-f0-9]{64}) [ *](?:release-assets\/)?([a-z0-9._-]+)\r?\n?$/)
  requireValid(match?.[1] === hash && match[2] === asset, 'CLI checksum mismatch: ' + asset)
  const win = platform === 'win32'
  requireValid(win ? data.readUInt32LE() === 0x04034b50 : data.readUInt16LE() === 0x8b1f,
    'Unexpected archive type: ' + asset)

  // bsdtar supports both ZIP and tar.gz. List first, then stream just the sole regular file to stdout.
  const read = (flag, maxBuffer = 2048) => execFileSync(bsdtar, [flag, file], {
    maxBuffer, timeout: 60000, windowsHide: true,
    env: { LC_ALL: 'C', SystemRoot: process.env.SystemRoot, COPYFILE_DISABLE: '1' },
  })
  const binaryName = win ? 'skilldo.exe' : 'skilldo'
  requireValid(read('-tf').toString().replace(/\r?\n$/, '') === binaryName && read('-tvf').toString().startsWith('-'),
    'Expected exactly one regular root file named ' + binaryName)
  const binary = read('-xOf', limit)
  requireValid(matchesTarget(binary, platform, arch), 'Wrong executable architecture: ' + asset)
  return { target, asset, size: data.length, sha256: hash, binarySize: binary.length, binarySha256: sha256(binary) }
}

// Version evidence: checked-out manifests and versioned build jobs, not an assertion from the binary.
export function cliManifest(tag, dirs) {
  requireValid(/^v(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$/.test(tag), 'Expected a stable vX.Y.Z release tag')
  const version = tag.slice(1)
  const config = JSON.parse(fs.readFileSync(path.join(root, 'src-tauri/tauri.conf.json'), 'utf8'))
  requireValid(config.identifier === 'com.yancongya.skilldo' && version === config.version &&
    version.split('.').every(n => Number.isSafeInteger(Number(n))), 'Release tag or product mismatch')
  const store = fs.readFileSync(path.join(root, 'src-tauri/src/core/skill_store.rs'), 'utf8')
  const databaseSchema = Number(store.match(/^pub\(crate\) const SCHEMA_VERSION: i32 = ([1-9]\d*);$/m)?.[1])
  requireValid(Number.isSafeInteger(databaseSchema), 'Cannot determine SkillDo database schema')
  requireValid(path.isAbsolute(bsdtar), 'SKILLDO_RELEASE_TAR must be an absolute path to bsdtar')
  const byName = new Map(dirs.map(dir => [path.basename(dir), dir]))
  requireValid(dirs.length === matrix.length && byName.size === dirs.length, 'Expected five distinct build jobs')
  const jobs = matrix.map(([target, suffix, platform, arch]) => {
    const dir = byName.get('release-assets-' + tag + '-' + suffix)
    requireValid(dir && fs.lstatSync(dir).isDirectory(), 'Missing or mismatched build: ' + target)
    return { dir, target, platform, arch }
  })
  const assets = jobs.map(({ dir, target, platform, arch }) => inspect(dir, target, platform, arch))
  return Buffer.from(JSON.stringify({ schema: 1, product: config.identifier + '.cli', version, databaseSchema, assets }) + '\n')
}

if (fileURLToPath(import.meta.url) === path.resolve(process.argv[1] || '')) {
  try {
    const [tag, out, ...dirs] = process.argv.slice(2)
    requireValid(tag && out, 'Usage: node scripts/cli-release.mjs vX.Y.Z cli-update.json dl/release-assets-*')
    execFileSync(process.execPath, ['scripts/version.mjs', 'check'], { cwd: root })
    fs.writeFileSync(out, cliManifest(tag, dirs), { flag: 'wx' })
  } catch (error) {
    console.error(error.message)
    process.exitCode = 1
  }
}
