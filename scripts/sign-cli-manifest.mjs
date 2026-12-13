import { execFileSync } from 'node:child_process'
import process from 'node:process'
import { existsSync, readFileSync } from 'node:fs'
import { createHash, createPublicKey, verify } from 'node:crypto'
import { fileURLToPath } from 'node:url'

const [manifest, ...extra] = process.argv.slice(2)
if (manifest !== 'cli-update.json' || extra.length || existsSync(manifest + '.sig')) {
  throw new Error('Expected an unsigned cli-update.json')
}
const { RAW_KEY: raw = '', ...env } = process.env
const armor = raw.trim().replace(/\r\n/g, '\n')
if (!armor) throw new Error('CLI release signing key is missing')
let text = armor.startsWith('untrusted comment:') ? armor : Buffer.from(armor, 'base64').toString('utf8').trim()
if (!text.startsWith('untrusted comment:') && /^[A-Za-z0-9+/]+=*$/.test(armor)) {
  // Legacy deployments may store just the key body.
  text = 'untrusted comment: tauri signing key\n' + armor
}
if (!/^untrusted comment:[^\n]+\n[A-Za-z0-9+/]+=*$/.test(text)) {
  throw new Error('CLI release signing key format is invalid')
}
try {
  execFileSync(process.execPath, [fileURLToPath(new URL('../node_modules/@tauri-apps/cli/tauri.js', import.meta.url)), 'signer', 'sign', manifest], {
    env: { ...env, TAURI_PRIVATE_KEY: Buffer.from(text + '\n').toString('base64') },
    stdio: 'ignore',
  })
} catch {
  throw new Error('CLI release manifest signing failed')
}

// Tauri signs the digest of the raw bytes and authenticates its trusted comment.
const configuration = JSON.parse(readFileSync(new URL('../src-tauri/tauri.conf.json', import.meta.url), 'utf8'))
const configuredKey = configuration.plugins.updater.pubkey
const rawManifest = readFileSync(manifest)
const envelope = readFileSync(manifest + '.sig', 'utf8')
const decode = (value) => Buffer.from(value, 'base64')
const keyLines = decode(configuredKey).toString('utf8').trimEnd().split(/\r?\n/)
const signatureLines = decode(envelope).toString('utf8').trimEnd().split(/\r?\n/)
const trustedPrefix = 'trusted comment: '
if (keyLines.length !== 2 || signatureLines.length !== 4 || !signatureLines[2].startsWith(trustedPrefix)) {
  throw new Error('Unexpected Tauri signature envelope')
}
const key = decode(keyLines[1])
const signed = decode(signatureLines[1])
const outerSignature = decode(signatureLines[3])
if (key.length !== 42 || key.toString('ascii', 0, 2) !== 'Ed' ||
    signed.length !== 74 || signed.toString('ascii', 0, 2) !== 'ED' ||
    outerSignature.length !== 64 || !signed.subarray(2, 10).equals(key.subarray(2, 10))) {
  throw new Error('CLI release signing key does not match the app update policy')
}
const publicKey = createPublicKey({ key: { kty: 'OKP', crv: 'Ed25519', x: key.subarray(10).toString('base64url') }, format: 'jwk' })
const innerSignature = signed.subarray(10)
const digest = createHash('blake2b512').update(rawManifest).digest()
const comment = Buffer.from(signatureLines[2].slice(trustedPrefix.length))
if (!verify(null, digest, publicKey, innerSignature) ||
    !verify(null, Buffer.concat([innerSignature, comment]), publicKey, outerSignature)) {
  throw new Error('Generated CLI release signature does not verify against the app public key')
}
