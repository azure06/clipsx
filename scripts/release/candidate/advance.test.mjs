import test from 'node:test'
import assert from 'node:assert/strict'
import { services } from '../core/github.mjs'
import { githubFixture } from '../testing/github-fixture.mjs'
import { advanceTrunk } from './advance.mjs'

test('trunk finalization waits for all submissions and reuses an existing run', () => {
  const f = githubFixture()
  try {
    const api = services.api
    const workflowRevision = f.candidate.sourceRevision
    f.candidate.branch = 'main'
    f.candidate.build.recipeRevision = workflowRevision
    Object.assign(f.candidate.build.origin, { branch: 'main', workflowRevision })
    f.put('candidate.json', f.candidate)
    const runs = []
    const dispatches = []
    services.api = (path, method, body) => {
      if (path.includes('/actions/runs/100/attempts/1'))
        return { ...api(path, method, body), event: 'workflow_dispatch' }
      if (path.includes('/actions/workflows/release-finalize.yml/runs?'))
        return { workflow_runs: runs }
      if (path.endsWith('/actions/workflows/release-finalize.yml/dispatches')) {
        dispatches.push(body)
        runs.push({
          id: 101,
          display_title: `Finalize candidate ${f.candidate.id}`,
          head_repository: { full_name: 'azure06/clipsx' },
          path: '.github/workflows/release-finalize.yml',
          status: 'queued',
          head_branch: 'main',
        })
        return
      }
      return api(path, method, body)
    }
    advanceTrunk(f.candidate.id)
    assert.deepEqual(dispatches, [])
    f.candidate.windowsKitArtifact = { id: 1 }
    f.candidate.preparation = { 'macos-arm64': true, 'macos-x64': true, 'linux-x64': true }
    f.put('candidate.json', f.candidate)
    advanceTrunk(f.candidate.id)
    advanceTrunk(f.candidate.id)
    assert.deepEqual(dispatches, [{ ref: 'main', inputs: { candidate_id: f.candidate.id } }])
  } finally {
    f.restore()
  }
})
