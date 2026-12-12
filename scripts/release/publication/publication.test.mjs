import test from 'node:test'
import assert from 'node:assert/strict'
import { writeFileSync } from 'node:fs'
import { checkTrunkVersion, publishTrunk } from './publish.mjs'
import { githubFixture } from '../testing/github-fixture.mjs'
import { services } from '../core/github.mjs'
import { digest } from '../core/contracts.mjs'
import { finalize } from '../candidate/finalize.mjs'
import { appInputs, inputsDigest } from '../core/inputs.mjs'

test('automatic publication tags the original trunk source and a retry leaves the release alone', () => {
  const f = githubFixture()
  const oldRef = process.env.GITHUB_REF
  const oldSha = process.env.GITHUB_SHA
  const oldToken = process.env.RELEASE_PUBLISH_TOKEN
  try {
    const command = services.command
    const api = services.api
    const workflowRevision = f.candidate.sourceRevision
    const sourceRevision = command('git', ['rev-parse', 'HEAD^']).trim()
    Object.assign(f.candidate, { branch: 'main', sourceRevision, releaseNotesRevision: sourceRevision })
    Object.assign(f.candidate.build, {
      recipeRevision: workflowRevision,
      appInputs: appInputs(sourceRevision),
    })
    f.candidate.build.appInputsSha256 = inputsDigest(f.candidate.build.appInputs)
    Object.assign(f.candidate.build.origin, { branch: 'main', sourceRevision, workflowRevision })
    f.put('candidate.json', f.candidate)
    process.env.GITHUB_REF = 'refs/heads/main'
    process.env.GITHUB_SHA = workflowRevision
    process.env.RELEASE_PUBLISH_TOKEN = 'test-publisher-token'
    let denyPromotion = true
    services.api = (path, method, body, token) => {
      if (method === 'PATCH') {
        assert.equal(body.draft, false, 'Trunk finalization must not edit draft metadata')
        assert.equal(token, 'test-publisher-token')
        if (denyPromotion) throw new Error('Resource not accessible by integration (HTTP 403)')
      } else {
        assert.equal(token, undefined)
      }
      if (path.includes('/actions/runs/100/attempts/1')) {
        return { ...api(path, method, body), event: 'workflow_dispatch' }
      }
      if (path.includes('/git/matching-refs/')) return []
      if (path.includes('/git/ref/tags/')) {
        return { object: { type: 'commit', sha: f.release.target_commitish } }
      }
      if (path.endsWith('/releases/latest')) return structuredClone(f.release)
      return api(path, method, body)
    }
    services.command = (program, args, options) => {
      if (program === 'git' && args[0] === 'show' && args[1] === `${sourceRevision}:package.json`)
        return JSON.stringify({ version: f.candidate.version })
      if (program !== 'curl') return command(program, args, options)
      const name = args.at(-1).split('/').at(-1)
      const bytes = f.blobs.get(f.release.assets.find(asset => asset.name === name).id)
      if (!args.includes('--output')) return bytes.toString()
      writeFileSync(args[args.indexOf('--output') + 1], bytes)
      return ''
    }
    checkTrunkVersion(sourceRevision)
    assert.throws(() => publishTrunk(f.candidate.id), /exact finalized trunk candidate/)
    finalize(f.candidate.id, f.windowsEvidence)
    const before = structuredClone(f.release.assets)
    assert.throws(() => publishTrunk(f.candidate.id), /Check RELEASE_PUBLISH_TOKEN/)
    assert.equal(f.release.draft, true)
    denyPromotion = false
    publishTrunk(f.candidate.id)
    assert.equal(f.release.tag_name, 'v0.1.2')
    assert.equal(f.release.target_commitish, sourceRevision)
    assert.equal(f.release.make_latest, 'true')
    assert.equal(digest(f.release.body), f.candidate.releaseNotesSha256)
    assert.deepEqual(f.release.assets, before)
    assert.throws(() => checkTrunkVersion(sourceRevision), /newer than published versions/)
    const start = f.trace.length
    publishTrunk(f.candidate.id)
    assert(f.trace.slice(start).every(item => !item.method || item.method === 'GET'))
  } finally {
    if (oldRef === undefined) delete process.env.GITHUB_REF
    else process.env.GITHUB_REF = oldRef
    if (oldSha === undefined) delete process.env.GITHUB_SHA
    else process.env.GITHUB_SHA = oldSha
    if (oldToken === undefined) delete process.env.RELEASE_PUBLISH_TOKEN
    else process.env.RELEASE_PUBLISH_TOKEN = oldToken
    f.restore()
  }
})
