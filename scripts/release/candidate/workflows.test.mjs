import test from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'

const workflow = name =>
  readFileSync(new URL(`../../../.github/workflows/${name}.yml`, import.meta.url), 'utf8')

test('a versioned main commit builds and publishes only after finalization', () => {
  const start = workflow('release')
  assert.match(start, /workflow_dispatch/)
  assert.match(start, /git merge-base --is-ancestor/)
  assert.match(start, /source-sha:.*needs.source.outputs.sha/)
  assert.match(start, /push:\s+branches: \[main\]\s+paths: \[package\.json\]/)
  assert.match(start, /select-trunk-build/)
  assert.match(start, /needs\.source\.outputs\.sha != ''/)
  const finalize = workflow('release-finalize')
  assert.match(finalize, /needs.finalize.result == 'success'/)
  assert.match(finalize, /uses: .\/\.github\/workflows\/release-publish.yml/)
  const publish = workflow('release-publish')
  assert.match(publish, /workflow_call:/)
  assert.match(publish, /publish-trunk "\$CANDIDATE_ID"/)
  assert.doesNotMatch(publish, /pull_request:|environment:/)
})

test('readiness links stay on the release PR instead of expiring draft URLs', () => {
  const readiness = readFileSync(new URL('./approval.mjs', import.meta.url), 'utf8')
  assert.doesNotMatch(readiness, /release\.html_url/)
})

test('release stages have the push permission GitHub requires to read draft releases', () => {
  for (const name of ['release-prepare', 'release-finalize', 'release-publish']) {
    assert.match(workflow(name), /contents: write/)
  }
})
