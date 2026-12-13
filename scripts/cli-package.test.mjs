import test from 'node:test'
import assert from 'node:assert/strict'
import { execFileSync, spawnSync } from 'node:child_process'
import { createRequire } from 'node:module'
import { cpSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'

const require = createRequire(import.meta.url)
const { releaseTarget, releaseUrls } = require('../npm/bin/release-target.js')
const root = fileURLToPath(new URL('../', import.meta.url))

test('npm chooses the correct archive and executable for each published platform', () => {
  for (const [platform, arch, file, bin] of [
    ['darwin', 'x64', 'macos-x86_64.tar.gz', 'macos-x86_64'],
    ['darwin', 'arm64', 'macos-aarch64.tar.gz', 'macos-aarch64'],
    ['win32', 'x64', 'windows-x64.zip', 'windows-x64.exe'],
    ['win32', 'arm64', 'windows-arm64.zip', 'windows-arm64.exe'],
    ['linux', 'x64', 'linux-x64.tar.gz', 'linux-x64'],
  ]) {
    const target = releaseTarget(platform, arch)
    assert.equal(target.archive, 'skilldo-cli-' + file)
    assert.equal(target.binary, 'skilldo-' + bin)
  }
  assert.throws(() => releaseTarget('linux', 'arm64'), /No published/)
})

test('older and pre-release npm wrappers resolve the exact GitHub tag, not latest', () => {
  for (const version of ['0.7.24', '0.7.25-beta.1']) {
    const release = releaseUrls('example/skilldo', version)
    assert.equal(release.tag, 'v' + version)
    assert.equal(release.download, 'https://github.com/example/skilldo/releases/download/v' + version)
    assert.equal(release.api, 'https://api.github.com/repos/example/skilldo/releases/tags/v' + version)
  }
  assert.throws(() => releaseUrls('example/skilldo', 'latest'))
  assert.throws(() => releaseUrls('example/skilldo?other', '0.7.24'))
})

test('release version gate covers the npm wrapper and sync fixes drift', () => {
  const fixture = mkdtempSync(join(tmpdir(), 'skilldo-version-'))
  try {
    for (const file of [
      'package.json', 'package-lock.json', 'npm/package.json', 'src-tauri/tauri.conf.json',
      'src-tauri/Cargo.toml', 'src-tauri/Cargo.lock', 'scripts/version.mjs',
    ]) {
      mkdirSync(dirname(join(fixture, file)), { recursive: true })
      cpSync(join(root, file), join(fixture, file))
    }
    const npmFile = join(fixture, 'npm/package.json')
    const wrapper = JSON.parse(readFileSync(npmFile, 'utf8'))
    writeFileSync(npmFile, JSON.stringify({ ...wrapper, version: '0.0.0' }))
    const gate = spawnSync(process.execPath, ['scripts/version.mjs', 'check'], { cwd: fixture, encoding: 'utf8' })
    assert.equal(gate.status, 1)
    assert.match(gate.stderr, /npm\/package\.json version=0\.0\.0/)
    execFileSync(process.execPath, ['scripts/version.mjs', 'set', '11.2.3'], { cwd: fixture })
    assert.equal(JSON.parse(readFileSync(npmFile, 'utf8')).version, '11.2.3')
    assert.match(execFileSync(process.execPath, ['scripts/version.mjs', 'check'], { cwd: fixture, encoding: 'utf8' }), /Version OK/)
  } finally {
    rmSync(fixture, { recursive: true, force: true })
  }
})
