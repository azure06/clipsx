import { readFileSync } from 'node:fs'
import { join } from 'node:path'
import { assertPublicEnvironment } from '../core/inputs.mjs'
import {
  assert,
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
        body: notes,
        prerelease: false,
        draft: false,
        make_latest: 'true',
      },
      token
    )
  } catch (error) {
    if (!/Resource not accessible by integration/.test(error.message)) throw error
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
