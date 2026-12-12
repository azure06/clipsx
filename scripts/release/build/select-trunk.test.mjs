import test from 'node:test'
import assert from 'node:assert/strict'
import { reusableBuild } from './select-trunk.mjs'

test('only an active earlier build or a retained successful build suppresses compilation', () => {
  const revision = 'a'.repeat(40)
  const name = `Build release ${revision}`
  const current = '100'
  const artifacts = () => [{ name: 'build-ready-2', expired: false }]
  const success = { id: 92, display_title: name, status: 'completed', conclusion: 'success' }
  assert.equal(reusableBuild([success], revision, current, artifacts), success)
  assert.equal(reusableBuild([success], revision, current, () => []), undefined)
  assert.equal(reusableBuild([success], revision, current, () => [{ name: 'build-ready-2', expired: true }]), undefined)
  assert.equal(reusableBuild([{ ...success, id: 100 }], revision, current, artifacts), undefined)
  const pending = { ...success, status: 'in_progress', conclusion: null }
  assert.equal(reusableBuild([pending], revision, current, artifacts), pending)
  assert.equal(reusableBuild([{ ...pending, id: 101 }], revision, current, artifacts), undefined)
  assert.equal(reusableBuild([{ ...success, conclusion: 'failure' }], revision, current, artifacts), undefined)
})
