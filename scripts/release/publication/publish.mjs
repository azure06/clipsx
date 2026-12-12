import { readFileSync } from 'node:fs'
import { join } from 'node:path'
import { assertAppInputs, assertPublicEnvironment } from '../core/inputs.mjs'
import {
  assert,
  assertCertified,
  selectedCandidate,
  digest,
  encode,
  publicationMode,
  readJson,
  repository,
  versionPattern,
} from '../core/contracts.mjs'
import {
  command,
  source,
  downloadAsset,
  loadCandidate,
  releaseById,
  releases as listReleases,
  repoApi,
} from '../core/github.mjs'
import { certifyMerged, assertMergeCertificate } from '../candidate/signoff.mjs'
import { directory, output } from '../core/context.mjs'
import {
  assertOrigin,
  verifySignature,
  verifyFinalized,
  completeInventory,
  assertCurrent,
} from '../core/candidate.mjs'

export function checkTrunkVersion(revision) {
  const { version } = JSON.parse(command('git', ['show', `${source(revision)}:package.json`]))
  assertNewVersion(listReleases(), version)
}

export function publishTrunk(id) {
  const match = /^(\d+\.\d+\.\d+)-\d+-\d+$/.exec(id)
  assert(match, 'Select an exact release candidate ID')
  const [, version] = match
  const releases = listReleases()
  const tag = `v${version}`
  const mode = publicationMode(releases, version)
  const release = mode.operation === 'verify'
    ? mode.release
    : releases.find(item => item.draft && item.tag_name === `candidate-${id}`)
  assert(release, 'Selected candidate draft does not exist')
  const { candidate, bytes } = loadCandidate(release, directory)
  assert(
    candidate.id === id && candidate.branch === 'main' && candidate.finalizedAt,
    'Publication requires the exact finalized trunk candidate'
  )
  assert(candidate.releaseNotesRevision === candidate.sourceRevision, 'Release notes must come from the pinned commit')
  assertOrigin(candidate)
  assertPublicEnvironment(candidate)
  assert(process.env.GITHUB_REF === 'refs/heads/main', 'Publish from trusted main workflow')
  command('git', ['merge-base', '--is-ancestor', candidate.sourceRevision, source(process.env.GITHUB_SHA)])
  const inventory = completeInventory(release, candidate)
  const notes = verifyFinalized(release, candidate)
  if (mode.operation === 'publish') {
    const current = assertCurrent({ release, candidate, bytes })
    assert(
      current.draft && current.tag_name === `candidate-${id}` &&
        encode(completeInventory(current, candidate)) === encode(inventory),
      'Candidate draft or assets changed during verification'
    )
    promoteCandidate(
      releases,
      current,
      version,
      candidate.sourceRevision,
      notes,
      process.env.RELEASE_PUBLISH_TOKEN
    )
  }
  const published = releaseById(release.id)
  assert(published.tag_name === tag && !published.draft && !published.prerelease, 'Unexpected published release identity')
  assert(tagRevision(tag) === candidate.sourceRevision, 'Production tag differs from the pinned commit')
  assert(
    encode(completeInventory(published, candidate)) === encode(inventory),
    'Published asset inventory changed'
  )
  verifyPublicDownloads(published, candidate)
  output('release-version', version)
  output('source-revision', candidate.sourceRevision)
}

export function publicationContext() {
  const event = readJson(process.env.GITHUB_EVENT_PATH)
  const pr = repoApi(`pulls/${event.pull_request?.number || process.env.RELEASE_PR_NUMBER}`)
  assert(
    pr.merged &&
      pr.base.ref === 'main' &&
      pr.head.repo.full_name === repository &&
      pr.head.ref.startsWith('release/'),
    'Publication requires a merged release PR'
  )
  const version = pr.head.ref.slice(8)
  assert(/^\d+\.\d+\.\d+$/.test(version), 'Invalid release branch version')
  return { pr, version }
}

// Deliberately separate from publish: this command performs no release/deploy writes.
export function verifyPublishedCommand(prNumber) {
  assert(/^\d+$/.test(prNumber), 'Select the merged release PR number')
  const pr = repoApi(`pulls/${prNumber}`)
  assert(
    pr.merged &&
      pr.base.ref === 'main' &&
      pr.head.repo.full_name === repository &&
      pr.head.ref.startsWith('release/'),
    'Verification requires a merged release PR'
  )
  const release = repoApi(`releases/tags/v${pr.head.ref.slice(8)}`)
  verifyPublished(release, pr)
  console.log(
    `Public release ${release.tag_name} verified; no publication or deployment performed.`
  )
}

export function publish() {
  const { pr, version } = publicationContext()
  const releases = JSON.parse(
    command('gh', ['api', `repos/${repository}/releases?per_page=100`, '--paginate', '--slurp'])
  ).flat()
  const mode = publicationMode(releases, version)
  if (mode.operation === 'verify') {
    verifyPublished(mode.release, pr)
    output('release-version', version)
    output('source-revision', readJson(join(directory, 'candidate.json')).sourceRevision)
    return
  }
  const id = selectedCandidate(pr.body)
  assert(id, 'Merged PR has no explicit candidate selection')
  let release = releases.find(item => item.draft && item.tag_name === `candidate-${id}`)
  assert(release, 'Selected candidate draft does not exist')
  if (!release.assets.some(item => item.name === 'certification.json')) {
    certifyMerged(id, pr.number)
    release = releaseById(release.id)
  }
  const { candidate, bytes } = loadCandidate(release, directory)
  assertOrigin(candidate)
  assertAppInputs(candidate, source(pr.merge_commit_sha))
  assertPublicEnvironment(candidate)
  const certification = JSON.parse(downloadAsset(release, 'certification.json', directory))
  assert(
    certification.releasePrNumber === pr.number &&
      certification.appInputsSha256 === candidate.build.appInputsSha256,
    'Certification selection mismatch'
  )
  assertCertified(candidate, certification, bytes, completeInventory(release, candidate))
  if (certification.schemaVersion === 4) {
    const context = signoffContextForPublished(release, candidate, bytes, pr)
    assertMergeCertificate(certification, pr, context)
  }
  verifyFinalized(release, candidate)
  assertCertified(
    candidate,
    certification,
    bytes,
    completeInventory(releaseById(release.id), candidate)
  )
  promoteCandidate(releases, release, version, pr.merge_commit_sha)
  verifyPublished(releaseById(release.id), pr)
  output('release-version', version)
  output('source-revision', candidate.sourceRevision)
}

function promoteCandidate(releases, release, version, revision, notes, token) {
  const tag = `v${version}`
  const tags = repoApi(`git/matching-refs/tags/${tag}`)
  assert(
    !tags.some(item => item.ref === `refs/tags/${tag}`),
    'Production version tag already exists'
  )
  assertNewVersion(releases, version)
  // Updating the draft is retryable. Do not create a tag separately from publication.
  try {
    repoApi(
      `releases/${release.id}`,
      'PATCH',
      {
        tag_name: tag,
        target_commitish: revision,
        name: `ClipsX ${tag}`,
        ...(notes !== undefined && { body: notes }),
        prerelease: false,
        draft: false,
        make_latest: 'true',
      },
      token
    )
  } catch (error) {
    if (notes === undefined || !/Resource not accessible by integration/.test(error.message)) throw error
    throw new Error(
      'GitHub denied release promotion. Check RELEASE_PUBLISH_TOKEN has Contents and Workflows write access to this repository, then retry publication for the same candidate.',
      { cause: error }
    )
  }
}

function assertNewVersion(releases, version) {
  assert(versionPattern.test(version), 'Production releases require a stable numeric version')
  assert(
    !releases.some(item => {
      const publishedVersion = item.tag_name.slice(1)
      return !item.draft && !item.prerelease && item.tag_name.startsWith('v') &&
        versionPattern.test(publishedVersion) && compareVersions(publishedVersion, version) >= 0
    }),
    'Release version must be newer than published versions'
  )
}

export function compareVersions(left, right) {
  const a = left.split('.').map(Number),
    b = right.split('.').map(Number)
  for (let i = 0; i < 3; i++) if (a[i] !== b[i]) return a[i] - b[i]
  return 0
}

export function verifyPublished(release, pr) {
  const { candidate, bytes } = loadCandidate(release, directory)
  assert(
    release.tag_name === `v${candidate.version}` && !release.draft && !release.prerelease,
    'Unexpected published release identity'
  )
  assert(tagRevision(release.tag_name) === pr.merge_commit_sha, 'Production tag points to a different merged commit')
  assert(
    selectedCandidate(pr.body) === candidate.id,
    'Published candidate differs from selected release'
  )
  assertAppInputs(candidate, source(pr.merge_commit_sha))
  const certification = JSON.parse(downloadAsset(release, 'certification.json', directory))
  assert(
    certification.releasePrNumber === pr.number &&
      certification.appInputsSha256 === candidate.build.appInputsSha256,
    'Published certification selection mismatch'
  )
  assertCertified(candidate, certification, bytes, completeInventory(release, candidate))
  if (certification.schemaVersion === 4) {
    const context = signoffContextForPublished(release, candidate, bytes, pr)
    assertMergeCertificate(certification, pr, context)
  }
  verifyFinalized(release, candidate)
  verifyPublicDownloads(release, candidate)
}

function tagRevision(tag) {
  let object = repoApi(`git/ref/tags/${tag}`).object
  while (object.type === 'tag') object = repoApi(`git/tags/${object.sha}`).object
  assert(object.type === 'commit', 'Production tag must reference a commit')
  return object.sha
}

function verifyPublicDownloads(release, candidate) {
  const manifests = {}
  const isLatest = repoApi('releases/latest').id === release.id
  for (const name of ['latest.json', 'downloads.json']) {
    const response = command('curl', [
      '--fail',
      '--silent',
      '--show-error',
      '--location',
      '--max-time',
      '60',
      `https://github.com/${repository}/releases/download/${release.tag_name}/${name}`,
    ])
    manifests[name] = JSON.parse(response)
    assert(
      encode(manifests[name]) === encode(readJson(join(directory, name))),
      `Public manifest changed: ${name}`
    )
    if (isLatest) {
      const stable = command('curl', [
        '--fail',
        '--silent',
        '--show-error',
        '--location',
        '--max-time',
        '60',
        `https://github.com/${repository}/releases/latest/download/${name}`,
      ])
      assert(
        encode(JSON.parse(stable)) === encode(manifests[name]),
        `Stable discovery endpoint differs: ${name}`
      )
    }
  }
  assert(
    manifests['latest.json'].version === candidate.version &&
      manifests['downloads.json'].sourceRevision === candidate.sourceRevision,
    'Public manifest identity mismatch'
  )
  for (const item of candidate.artifacts) {
    const path = join(directory, item.file)
    command('curl', [
      '--fail',
      '--silent',
      '--show-error',
      '--location',
      '--max-time',
      '300',
      '--output',
      path,
      `https://github.com/${repository}/releases/download/${release.tag_name}/${item.file}`,
    ])
    assert(
      digest(readFileSync(path)) === item.sha256,
      `Public download hash mismatch: ${item.file}`
    )
    if (!item.file.endsWith('.dmg')) {
      command('curl', [
        '--fail',
        '--silent',
        '--show-error',
        '--location',
        '--max-time',
        '60',
        '--output',
        `${path}.sig`,
        `https://github.com/${repository}/releases/download/${release.tag_name}/${item.file}.sig`,
      ])
      verifySignature(path, `${path}.sig`, candidate.build.updaterPublicKey)
    }
  }
}

function signoffContextForPublished(release, candidate, bytes, pr) {
  return {
    release,
    candidate,
    bytes,
    pr,
    binding: {
      candidateId: candidate.id,
      releasePrNumber: pr.number,
      candidateSha256: digest(bytes),
      inventorySha256: digest(encode(completeInventory(release, candidate))),
      appInputsSha256: candidate.build.appInputsSha256,
    },
  }
}
