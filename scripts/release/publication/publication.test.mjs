import test from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync, writeFileSync } from 'node:fs'
import { operatorFixture } from '../testing/operator-fixture.mjs'
import { verifyForMerge } from '../candidate/signoff.mjs'
import { checkTrunkVersion, publish, publishTrunk } from './publish.mjs'
import { githubFixture } from '../testing/github-fixture.mjs'
import { services } from '../core/github.mjs'
import { completeInventory } from '../core/candidate.mjs'
import { digest, encode, targets } from '../core/contracts.mjs'
import { finalize } from '../candidate/finalize.mjs'
import { verifyPublishedCommand } from './publish.mjs'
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

test('published verification and retries are read-only and retain certification hashes', () => {
  const f = githubFixture()
  try {
    finalize(f.candidate.id, f.windowsEvidence)
    const asset = f.release.assets.find(item => item.name === 'candidate.json'),
      bytes = f.blobs.get(asset.id),
      candidate = JSON.parse(bytes)
    const certification = {
      schemaVersion: 2,
      candidateId: candidate.id,
      sourceRevision: candidate.sourceRevision,
      sourceTree: candidate.sourceTree,
      candidateSha256: digest(bytes),
      inventorySha256: digest(encode(completeInventory(f.release, candidate))),
      evidence: 'https://example.test/tests',
      checks: { macExtensions: 'passed' },
      platforms: targets.map(item => item.id),
      releasePrNumber: 40,
      appInputsSha256: candidate.build.appInputsSha256,
    }
    f.put('certification.json', certification)
    Object.assign(f.release, { tag_name: 'v0.1.2', draft: false, prerelease: false })
    const pr = {
      number: 40,
      merged: true,
      merge_commit_sha: candidate.sourceRevision,
      base: { ref: 'main' },
      head: { ref: candidate.branch, repo: { full_name: 'azure06/clipsx' } },
      body: `<!-- clipsx-release-candidate: ${candidate.id} -->`,
    }
    const original = services.command
    services.command = (program, args, options) => {
      if (program === 'curl') {
        f.trace.push({ program, args })
        const name = args.at(-1).split('/').at(-1),
          data = f.blobs.get(f.release.assets.find(asset => asset.name === name).id)
        if (args.includes('--output')) {
          writeFileSync(args[args.indexOf('--output') + 1], data)
          return ''
        }
        return data.toString()
      }
      return original(program, args, options)
    }
    services.api = path => {
      f.trace.push({ path, method: 'GET' })
      if (path.endsWith('/pulls/40')) return pr
      if (path.includes('/git/ref/tags/'))
        return { object: { type: 'commit', sha: pr.merge_commit_sha } }
      if (path.endsWith('/releases/latest') || path.includes('/releases/tags/'))
        return structuredClone(f.release)
      throw new Error('Unexpected public verification operation')
    }
    f.trace.length = 0
    verifyPublishedCommand('40')
    verifyPublishedCommand('40')
    assert(f.trace.every(item => !item.method || item.method === 'GET'))
    assert(
      !f.trace.some(
        item => item.program === 'node' || item.program === 'cargo' || item.args?.includes('upload')
      )
    )
    f.put(candidate.artifacts[0].file, 'tampered certified bytes')
    assert.throws(() => verifyPublishedCommand('40'), /changed after certification/)
    assert(readFileSync(f.work + '/candidate.json').length > 0)
  } finally {
    f.restore()
  }
})

test('merging a ready release publishes the same signed files and retries without another approval', () => {
  const f = operatorFixture()
  try {
    finalize(f.candidate.id, f.windowsEvidence)
    verifyForMerge(f.candidate.id, 45, f.pr.head.sha)
    const before = new Map(
      f.release.assets
        .filter(a => f.candidate.artifacts.some(item => item.file === a.name))
        .map(a => [a.name, a.digest])
    )
    Object.assign(f.pr, {
      state: 'closed',
      merged: true,
      merged_by: { type: 'User', login: 'maintainer' },
      merged_at: new Date(Date.now() + 2000).toISOString(),
      merge_commit_sha: f.pr.head.sha,
    })
    process.env.GITHUB_EVENT_PATH = f.work + '/event.json'
    writeFileSync(process.env.GITHUB_EVENT_PATH, JSON.stringify({ pull_request: { number: 45 } }))
    const api = services.api,
      command = services.command
    services.api = (path, method, body) => {
      if (path.includes('/git/matching-refs/')) return []
      if (path.includes('/git/ref/tags/'))
        return { object: { type: 'commit', sha: f.pr.merge_commit_sha } }
      if (path.endsWith('/releases/latest')) return structuredClone(f.release)
      return api(path, method, body)
    }
    services.command = (program, args, options) => {
      if (program === 'curl') {
        const name = args.at(-1).split('/').at(-1),
          asset = f.release.assets.find(a => a.name === name),
          bytes = f.blobs.get(asset.id)
        if (args.includes('--output')) {
          writeFileSync(args[args.indexOf('--output') + 1], bytes)
          return ''
        }
        return bytes.toString()
      }
      return command(program, args, options)
    }
    const start = f.trace.length
    publish()
    assert.equal(f.release.draft, false)
    assert.equal(f.release.tag_name, 'v0.1.2')
    const certAsset = f.release.assets.find(a => a.name === 'certification.json')
    const approvedHash = certAsset.digest
    assert.equal(JSON.parse(f.blobs.get(certAsset.id)).schemaVersion, 4)
    publish()
    assert.equal(certAsset.digest, approvedHash)
    for (const [name, hash] of before)
      assert.equal(f.release.assets.find(a => a.name === name).digest, hash)
    assert(
      !f.trace
        .slice(start)
        .some(
          t =>
            t.program === 'cargo' ||
            t.program === 'npm' ||
            (t.program === 'node' && t.args?.[1] === 'signer')
        )
    )
  } finally {
    f.restore()
  }
})
