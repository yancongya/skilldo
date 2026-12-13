import test from 'node:test'
import assert from 'node:assert/strict'
import { execFileSync, spawnSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { bsdtar, cliManifest } from './cli-release.mjs'

const version = JSON.parse(fs.readFileSync(new URL('../package.json', import.meta.url))).version
const tag = 'v' + version
const script = fileURLToPath(new URL('./cli-release.mjs', import.meta.url))
const digest = bytes => createHash('sha256').update(bytes).digest('hex')
const matrix = [
  ['aarch64', 'macos-aarch64.tar.gz', 'aarch64-apple-darwin'],
  ['arm64', 'windows-arm64.zip', 'aarch64-pc-windows-msvc'],
  ['x86_64', 'macos-x86_64.tar.gz', 'x86_64-apple-darwin'],
  ['x64', 'windows-x64.zip', 'x86_64-pc-windows-msvc'],
  ['linux-x64', 'linux-x64.tar.gz', 'x86_64-unknown-linux-gnu'],
]

// Synthetic header bytes only; none of these fixtures are runnable programs.
function header(arch) {
  const buf = Buffer.alloc(128)
  if (arch === 'arm64' || arch === 'x64') {
    buf.write('MZ')
    buf.writeUInt32LE(64, 60)
    buf.write('PE', 64)
    buf.writeUInt16LE(arch === 'x64' ? 0x8664 : 0xaa64, 68)
    buf.writeUInt16LE(2, 86)
  } else if (arch === 'linux-x64') {
    buf.write('\x7fELF\x02\x01\x01')
    buf.writeUInt16LE(3, 16)
    buf.writeUInt16LE(62, 18)
  } else {
    buf.writeUInt32LE(0xfeedfacf)
    buf.writeUInt32LE(arch === 'aarch64' ? 0x0100000c : 0x01000007, 4)
    buf.writeUInt32LE(2, 12)
  }
  return buf
}

function temp(t) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'skilldo-cli-release-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  return root
}

function fixture(root, index, entries, binary = header(matrix[index][0])) {
  const [arch, basename] = matrix[index]
  const dir = path.join(root, 'release-assets-' + tag + '-' + arch)
  const name = 'skilldo-cli-' + basename
  const file = path.join(dir, name)
  const zip = name.endsWith('.zip')
  const inputs = path.join(root, 'inputs')
  fs.mkdirSync(dir, { recursive: true })
  fs.mkdirSync(inputs, { recursive: true })
  fs.writeFileSync(path.join(inputs, zip ? 'skilldo.exe' : 'skilldo'), binary)
  fs.writeFileSync(path.join(inputs, 'extra'), 'extra')
  execFileSync(bsdtar, [zip ? '-acf' : '-czf', file, ...(entries ?? [zip ? 'skilldo.exe' : 'skilldo'])], {
    cwd: inputs, windowsHide: true, env: { SystemRoot: process.env.SystemRoot, COPYFILE_DISABLE: '1' },
  })
  fs.writeFileSync(file + '.sha256', digest(fs.readFileSync(file)) + '  release-assets/' + name + '\n')
  return dir
}

test('rejects prerelease, malformed, noncanonical, and different source tags', () => {
  for (const bad of ['main', 'v1.02.3', 'v1.0.0.1', 'v1.2', tag + '-rc.1', tag + '+build', tag + '0']) {
    assert.throws(() => cliManifest(bad, []), /release tag|tag or product/)
  }
})

test('requires all five distinct jobs, matching version and platform', t => {
  const root = temp(t)
  const jobs = matrix.map(([arch]) => path.join(root, 'release-assets-' + tag + '-' + arch))
  assert.throws(() => cliManifest(tag, jobs.slice(1)), /five distinct/)
  assert.throws(() => cliManifest(tag, [...jobs, jobs[0]]), /five distinct/)
  assert.throws(() => cliManifest(tag, [...jobs.slice(1), jobs[1]]), /five distinct/)
  for (const dir of jobs) fs.mkdirSync(dir)
  for (const name of ['release-assets-v0.0.0-x64', 'release-assets-' + tag + '-unknown']) {
    const wrong = path.join(root, name)
    fs.mkdirSync(wrong)
    assert.throws(() => cliManifest(tag, [...jobs.slice(0, 4), wrong]), /mismatched build/)
  }
})

test('writes deterministic raw bytes and both digests via the real entry point; never overwrites', t => {
  const root = temp(t)
  const jobs = matrix.map((_, i) => fixture(root, i))
  const file = path.join(root, 'cli-update.json')
  const args = [script, tag, file, ...jobs]
  execFileSync(process.execPath, args)
  const raw = fs.readFileSync(file)
  assert.deepEqual(raw, cliManifest(tag, [...jobs].reverse()))
  const manifest = JSON.parse(raw)
  assert.equal(raw.toString(), JSON.stringify(manifest) + '\n')
  assert.equal(manifest.product, 'com.yancongya.skilldo.cli')
  assert.equal(manifest.schema, 1)
  assert.equal(manifest.version, version)
  assert.ok(Number.isSafeInteger(manifest.databaseSchema) && manifest.databaseSchema > 0)
  assert.deepEqual(manifest.assets, matrix.map(([arch, name, target], i) => {
    const asset = 'skilldo-cli-' + name
    const data = fs.readFileSync(path.join(jobs[i], asset))
    return { target, asset, size: data.length, sha256: digest(data), binarySize: 128, binarySha256: digest(header(arch)) }
  }))
  fs.writeFileSync(file, 'existing')
  assert.equal(spawnSync(process.execPath, args).status, 1)
  assert.equal(fs.readFileSync(file, 'utf8'), 'existing')
})

test('rejects wrong root, duplicate/extra members, bad checksum, renamed binary, unexpected asset', t => {
  const root = temp(t)
  const jobs = matrix.map(([arch]) => path.join(root, 'release-assets-' + tag + '-' + arch))
  for (const dir of jobs) fs.mkdirSync(dir)
  for (const entries of [['extra'], ['./skilldo'], ['skilldo', 'skilldo'], ['skilldo', 'extra']]) {
    fixture(root, 0, entries)
    assert.throws(() => cliManifest(tag, jobs), /one regular root/)
  }
  fixture(root, 0, undefined, header('x86_64'))
  assert.throws(() => cliManifest(tag, jobs), /architecture/)
  const file = path.join(jobs[0], 'skilldo-cli-' + matrix[0][1])
  fs.appendFileSync(file, 'changed')
  assert.throws(() => cliManifest(tag, jobs), /checksum mismatch/)
  fs.writeFileSync(path.join(jobs[0], 'skilldo-cli-other.tar.gz'), 'extra')
  assert.throws(() => cliManifest(tag, jobs), /Expected only/)
})
