import test from 'node:test'
import assert from 'node:assert/strict'
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { command } from '../../core/github.mjs'
import { restoreWindowsKit } from './operations.mjs'

test('signing restores the archived source, saved executable and frontend in a fresh path', t => {
  const kit = mkdtempSync(join(tmpdir(), "ClipsX signer's kit-"))
  t.after(() => rmSync(kit, { recursive: true, force: true }))
  const source = join(kit, 'source')
  const archive = join(kit, 'source.zip')
  command('git', ['archive', '--format=zip', '--output', archive, 'HEAD', 'package.json'])
  writeFileSync(join(kit, 'clipsx.exe'), Buffer.from([0, 255, 42]))
  writeFileSync(join(kit, 'tauri.auth.csp.conf.json'), '{}')
  writeFileSync(join(kit, 'index.html'), 'saved frontend')
  command('tar', ['-czf', join(kit, 'frontend.tar.gz'), '-C', kit, 'index.html'])

  restoreWindowsKit(kit, source)
  assert.deepEqual(
    JSON.parse(readFileSync(join(source, 'package.json'), 'utf8')),
    JSON.parse(command('git', ['show', 'HEAD:package.json']))
  )
  assert.deepEqual(
    readFileSync(join(source, 'src-tauri/target/x86_64-pc-windows-msvc/release/clipsx.exe')),
    readFileSync(join(kit, 'clipsx.exe'))
  )
  assert.equal(readFileSync(join(source, 'src-tauri/tauri.auth.csp.conf.json'), 'utf8'), '{}')
  assert.equal(readFileSync(join(source, 'dist/index.html'), 'utf8'), 'saved frontend')

  writeFileSync(archive, 'invalid zip')
  assert.throws(() => restoreWindowsKit(kit, join(kit, 'invalid')))
})
