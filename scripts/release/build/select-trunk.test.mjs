import test from 'node:test'
import assert from 'node:assert/strict'
import { writeFileSync } from 'node:fs'
import { join } from 'node:path'
import { reusableBuildId } from './select-trunk.mjs'
import { findRetainedBuild, platforms } from './builds.mjs'
import { publicEnvironment } from '../core/environment.mjs'
import { services } from '../core/github.mjs'
import { githubFixture } from '../testing/github-fixture.mjs'

const revision = 'a'.repeat(40)
const saved = { sourceRevision: revision, build: { publicEnvironment: publicEnvironment() } }
const run = { id: 92, display_title: `Build release ${revision}`, status: 'completed' }

test('only an earlier active run or the exact saved production inputs suppress a new build', () => {
  const select = (item, lookup = assert.fail) =>
    reusableBuildId([item], revision, '100', '1', lookup)
  assert.equal(
    select(run, () => saved),
    92
  )
  assert.equal(
    select(run, () => undefined),
    undefined
  )
  assert.equal(
    select(run, () => ({ ...saved, sourceRevision: 'b'.repeat(40) })),
    undefined
  )
  assert.equal(
    select(run, () => ({ ...saved, build: { publicEnvironment: {} } })),
    undefined
  )
  assert.equal(select({ ...run, display_title: 'Another revision' }), undefined)
  assert.equal(select({ ...run, id: 100 }), undefined)
  const pending = { ...run, status: 'in_progress' }
  assert.equal(select(pending), 92)
  assert.equal(select({ ...pending, id: 101 }), undefined)
})

test('rerunning all jobs checks previous attempts even when the run is outside the latest page', () => {
  assert.equal(
    reusableBuildId([], revision, '100', '2', id => {
      assert.equal(id, '100')
      return saved
    }),
    '100'
  )
  assert.equal(
    reusableBuildId([], revision, '100', '2', () => undefined),
    undefined
  )
})

test('reuse checks the successful attempt and every original artifact without fetching binaries', t => {
  const f = githubFixture()
  t.after(f.restore)
  const names = ['frontend-1', ...Object.keys(platforms).map(platform => `compiled-${platform}-1`)]
  const artifacts = names.map((name, id) => ({ name, id, digest: 'sha256:' + 'a'.repeat(64) }))
  const ready = { id: 9, name: 'build-ready-1' }
  artifacts.push(ready)
  f.candidate.build.frontendArtifact = artifacts[0]
  f.candidate.build.platforms = Object.fromEntries(
    Object.keys(platforms).map((platform, i) => [
      platform,
      { artifact: artifacts[i + 1], sha256: 'b'.repeat(64) },
    ])
  )
  services.artifact = (artifact, directory) => {
    assert.equal(artifact, ready)
    writeFileSync(join(directory, 'candidate.json'), JSON.stringify(f.candidate))
  }
  const lookup = () => findRetainedBuild('100', f.work, artifacts)
  assert.equal(lookup().sourceRevision, f.candidate.sourceRevision)
  artifacts[1].expired = true
  assert.equal(lookup(), undefined)
  artifacts[1].expired = false
  ready.expired = true
  assert.equal(lookup(), undefined)
  ready.expired = false
  services.api = () => ({ status: 'completed', conclusion: 'failure' })
  assert.equal(lookup(), undefined)
})
