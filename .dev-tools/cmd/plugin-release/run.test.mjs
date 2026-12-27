import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import crypto from 'node:crypto';
import fs from 'node:fs';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import {
  loadReleaseCore,
  loadSpecsFromDir,
  parseCliArgs,
  resolveCoreDir,
  runPluginRelease,
} from './lib.mjs';

const THIS_DIR = path.dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = path.resolve(THIS_DIR, '..', '..', '..');
const RUN_BIN = path.join(THIS_DIR, 'run.mjs');

function findRealLayer1CoreDir() {
  if (process.env.RELEASE_CORE_DIR && process.env.RELEASE_CORE_DIR.trim()) {
    return path.resolve(process.env.RELEASE_CORE_DIR.trim());
  }
  const candidates = [
    path.resolve(REPO_ROOT, '..', 'release-workflows'),
    path.resolve(REPO_ROOT, '..', '..', '..', '..', 'eucli-dev-series', 'release-workflows'),
  ];
  for (const candidate of candidates) {
    if (fs.existsSync(path.join(candidate, 'lib', 'index.mjs'))) {
      return candidate;
    }
  }
  return null;
}

function sha256Hex(buf) {
  return crypto.createHash('sha256').update(buf).digest('hex');
}

function writeSpecFixture(specsDir, { id, version, releaseRepo = 'eucli-projects/demo-plugins', tamperSums = false }) {
  const artDir = path.join(specsDir, 'artifacts', id, version);
  const sumsDir = path.join(specsDir, 'checksums');
  fs.mkdirSync(artDir, { recursive: true });
  fs.mkdirSync(sumsDir, { recursive: true });

  const targets = [
    { os: 'linux', arch: 'x86_64', payload: `${id}-${version}-linux` },
    { os: 'macos', arch: 'aarch64', payload: `${id}-${version}-macos` },
    { os: 'windows', arch: 'x86_64', payload: `${id}-${version}-windows` },
  ];
  const assetPaths = [];
  const checksumLines = [];
  for (const t of targets) {
    const fileName = `${id}-${version}-${t.os}-${t.arch}.zip`;
    const filePath = path.join(artDir, fileName);
    const buf = Buffer.from(t.payload, 'utf8');
    fs.writeFileSync(filePath, buf);
    assetPaths.push(filePath);
    const digest = tamperSums ? '0'.repeat(64) : sha256Hex(buf);
    checksumLines.push(`${digest}  ${fileName}`);
  }
  const tag = `${id}-v${version}`;
  const sumsPath = path.join(sumsDir, `${tag}-SHA256SUMS.txt`);
  fs.writeFileSync(sumsPath, `${checksumLines.join('\n')}\n`, 'utf8');
  assetPaths.push(sumsPath);

  const spec = {
    releaseRepo,
    id,
    version,
    tagTemplate: '{id}-v{version}',
    name: tag,
    body: `Official eucli-agent-scheduler plugin release ${tag}.`,
    assets: assetPaths,
    index: {
      mode: 'aggregate-history',
      repo: releaseRepo,
      branch: 'main',
      file: 'registry/index.json',
      arrayField: 'plugins',
      idField: 'id',
      versionsField: 'versions',
      versionField: 'version',
      sortBy: 'id',
      timestampField: 'updatedAt',
      requireExistingIndex: false,
    },
    itemMetaTemplate: {
      id: '{{id}}',
      name: `${id} Plugin`,
      description: `Description for ${id}`,
      homepage: `{{releaseRepoUrl}}/tree/main/plugins/${id}`,
    },
    entryTemplate: {
      version: '{{version}}',
      publishedAt: '{{generatedAt}}',
      schedulerCompatibility: '>=0.2.0, <1.0.0',
      protocolVersion: 1,
      capabilities: { resume: true },
      upstreamCompatibility: {
        target: `${id}-cli`,
        protocol: `${id}-v1`,
        verifiedVersion: '1.0.0',
        testedRange: '>=1.0.0, <1.1.0',
        policy: 'warn-on-untested',
      },
      artifacts: targets.map((t, idx) => ({
        os: t.os,
        arch: t.arch,
        url: `{{assets[${idx}].downloadUrl}}`,
        sha256: `{{assets[${idx}].sha256}}`,
        sizeBytes: `{{assets[${idx}].sizeBytes}}`,
      })),
    },
  };
  const specPath = path.join(specsDir, `${id}.json`);
  fs.writeFileSync(specPath, `${JSON.stringify(spec, null, 2)}\n`, 'utf8');
  return specPath;
}

function createFakeLayer1Core() {
  class ValidationError extends Error {
    constructor(msg) {
      super(msg);
      this.code = 'VALIDATION_ERROR';
    }
  }
  class IndexError extends Error {
    constructor(msg) {
      super(msg);
      this.code = 'INDEX_ERROR';
    }
  }
  class VerifyError extends Error {
    constructor(msg) {
      super(msg);
      this.code = 'VERIFY_ERROR';
    }
  }

  function parseSemverStrict(raw) {
    if (typeof raw !== 'string') return null;
    const trimmed = raw.trim();
    const parts = trimmed.split('.');
    if (parts.length !== 3) return null;
    return parts.every((p) => /^\d+$/.test(p) && (p === '0' || !p.startsWith('0'))) ? trimmed : null;
  }

  function compareSemverStrict(left, right) {
    const l = parseSemverStrict(left);
    const r = parseSemverStrict(right);
    if (!l || !r) throw new ValidationError(`invalid semver: ${left} / ${right}`);
    const lp = l.split('.').map(Number);
    const rp = r.split('.').map(Number);
    for (let i = 0; i < 3; i++) {
      if (lp[i] !== rp[i]) return lp[i] < rp[i] ? -1 : 1;
    }
    return 0;
  }

  function artifactFacts(p) {
    const buf = fs.readFileSync(p);
    return {
      path: path.resolve(p),
      fileName: path.basename(p),
      sizeBytes: buf.length,
      sha256: sha256Hex(buf),
    };
  }

  function verifyChecksumsFile(checksumsPath, expectedArtifacts) {
    const lines = fs
      .readFileSync(checksumsPath, 'utf8')
      .split(/\r?\n/)
      .map((l) => l.trim())
      .filter(Boolean);
    const map = new Map();
    for (const line of lines) {
      const sep = line.indexOf('  ');
      if (sep === -1) throw new VerifyError(`bad checksum line: ${line}`);
      map.set(line.slice(sep + 2), line.slice(0, sep));
    }
    if (map.size !== expectedArtifacts.length) {
      throw new VerifyError(`checksum count mismatch: ${map.size} vs ${expectedArtifacts.length}`);
    }
    for (const art of expectedArtifacts) {
      if (map.get(art.fileName) !== art.sha256) {
        throw new VerifyError(`checksum mismatch for ${art.fileName}`);
      }
    }
  }

  function renderTag(tpl, id, version) {
    return String(tpl).replaceAll('{id}', id).replaceAll('{version}', version);
  }

  return {
    ValidationError,
    IndexError,
    VerifyError,
    parseSemverStrict,
    compareSemverStrict,
    artifactFacts,
    verifyChecksumsFile,
    renderTag,
  };
}

test('parseCliArgs parses flags and rejects unknown or missing values', () => {
  const opts = parseCliArgs([
    '--core',
    '/tmp/core',
    '--specs-dir',
    '/tmp/specs',
    '--plugin',
    'antigravity',
    '--dry-run',
    '--force',
    '--skip-remote-verify',
    '--json',
  ]);
  assert.deepEqual(opts, {
    coreDir: '/tmp/core',
    specsDir: '/tmp/specs',
    pluginId: 'antigravity',
    dryRun: true,
    force: true,
    skipRemoteVerify: true,
    json: true,
    help: false,
  });
  assert.throws(() => parseCliArgs(['--unknown']), /未知参数/);
  assert.throws(() => parseCliArgs(['--specs-dir']), /缺少值/);
});

test('loadReleaseCore rejects non-existent core directory', async () => {
  const bogus = path.join(os.tmpdir(), `missing-core-${Date.now()}`);
  assert.equal(resolveCoreDir(bogus), path.resolve(bogus));
  await assert.rejects(() => loadReleaseCore(bogus), /找不到 Layer-1 发布核心入口文件/);
});

test('offline checksum verification fails fast before touching remote GitHub API', async () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'plugin-release-tamper-'));
  try {
    writeSpecFixture(tmp, { id: 'alpha', version: '0.1.0', tamperSums: true });
    let remoteCalls = 0;
    const fakeCore = {
      ...createFakeLayer1Core(),
      publishRelease: async () => {
        remoteCalls++;
        return {};
      },
    };
    const fakeApi = {
      getRepoFile: async () => {
        remoteCalls++;
        return null;
      },
    };
    await assert.rejects(
      () =>
        runPluginRelease(
          { specsDir: tmp, pluginId: '', dryRun: false, force: false },
          { core: fakeCore, apiClient: fakeApi },
        ),
      /checksum mismatch/,
    );
    assert.equal(remoteCalls, 0);
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test('single-plugin mode strictly delegates to Layer-1 publishRelease (fails on same version without force)', async () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'plugin-release-single-'));
  try {
    writeSpecFixture(tmp, { id: 'alpha', version: '0.1.0' });
    writeSpecFixture(tmp, { id: 'beta', version: '0.1.0' });

    const calls = [];
    const base = createFakeLayer1Core();
    const fakeCore = {
      ...base,
      publishRelease: async (_client, spec) => {
        calls.push({ id: spec.id, version: spec.version, dryRun: spec.dryRun, force: spec.force });
        if (!spec.dryRun && !spec.force) {
          throw new base.IndexError(`version ${spec.version} must be strictly greater than remote`);
        }
        return {
          dryRun: Boolean(spec.dryRun),
          id: spec.id,
          version: spec.version,
          tag: `${spec.id}-v${spec.version}`,
          versionPolicy: { status: spec.dryRun ? 'already-published-dry-run-only' : 'force-overwrite' },
        };
      },
    };
    const fakeApi = {
      getRepoFile: async () => {
        throw new Error('single-plugin mode must delegate index inspection to Layer-1 publishRelease');
      },
    };

    // Single live without force -> fails fast.
    await assert.rejects(
      () =>
        runPluginRelease(
          { specsDir: tmp, pluginId: 'alpha', dryRun: false, force: false },
          { core: fakeCore, apiClient: fakeApi },
        ),
      /strictly greater/,
    );

    // Single with force -> delegates ONLY target plugin alpha.
    const forced = await runPluginRelease(
      { specsDir: tmp, pluginId: 'alpha', dryRun: false, force: true },
      { core: fakeCore, apiClient: fakeApi },
    );
    assert.equal(forced.mode, 'single');
    assert.equal(forced.publishedCount, 1);
    assert.equal(forced.skippedCount, 0);
    assert.equal(forced.results[0].id, 'alpha');
    assert.equal(forced.results[0].status, 'published');
    assert.equal(calls.length, 2);
    assert.ok(calls.every((c) => c.id === 'alpha'));

    // Unknown pluginId -> fails fast.
    await assert.rejects(
      () =>
        runPluginRelease(
          { specsDir: tmp, pluginId: 'nonexistent', dryRun: true, force: false },
          { core: fakeCore, apiClient: fakeApi },
        ),
      /找不到插件/,
    );
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test('batch mode skips unchanged plugins, publishes new/bumped plugins, and fails fast on downgrade before publishing', async () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'plugin-release-batch-'));
  try {
    writeSpecFixture(tmp, { id: 'alpha', version: '0.1.0' }); // unchanged
    writeSpecFixture(tmp, { id: 'beta', version: '0.2.0' }); // bumped
    writeSpecFixture(tmp, { id: 'gamma', version: '0.1.0' }); // brand new

    const remoteIndex = {
      schemaVersion: 1,
      updatedAt: '2026-12-27T00:00:00Z',
      plugins: [
        { id: 'alpha', versions: [{ version: '0.1.0' }] },
        { id: 'beta', versions: [{ version: '0.1.0' }] },
      ],
    };

    const publishedIds = [];
    const logs = [];
    const base = createFakeLayer1Core();
    const fakeCore = {
      ...base,
      publishRelease: async (_client, spec) => {
        publishedIds.push({ id: spec.id, version: spec.version, dryRun: spec.dryRun, force: spec.force });
        return {
          dryRun: Boolean(spec.dryRun),
          id: spec.id,
          version: spec.version,
          tag: `${spec.id}-v${spec.version}`,
          versionPolicy: { status: spec.force ? 'force-overwrite' : 'ok' },
        };
      },
    };
    const fakeApi = {
      getRepoFile: async () => ({ sha: 'sha-1', content: JSON.stringify(remoteIndex) }),
    };

    // Live batch without force: skips alpha, publishes beta & gamma.
    const live = await runPluginRelease(
      { specsDir: tmp, pluginId: '', dryRun: false, force: false },
      { core: fakeCore, apiClient: fakeApi, log: (msg) => logs.push(msg) },
    );
    assert.equal(live.mode, 'batch');
    assert.equal(live.publishedCount, 2);
    assert.equal(live.skippedCount, 1);
    assert.deepEqual(
      live.results.map((r) => [r.id, r.status]),
      [
        ['alpha', 'skipped'],
        ['beta', 'published'],
        ['gamma', 'published'],
      ],
    );
    assert.deepEqual(
      publishedIds.map((p) => p.id),
      ['beta', 'gamma'],
    );
    assert.ok(logs.some((line) => line.includes('SKIP') && line.includes('alpha')));

    // Batch dryRun=true: runs publishRelease for ALL 3 plugins (including alpha).
    publishedIds.length = 0;
    const dry = await runPluginRelease(
      { specsDir: tmp, pluginId: '', dryRun: true, force: false },
      { core: fakeCore, apiClient: fakeApi },
    );
    assert.equal(dry.dryRunCount, 3);
    assert.equal(dry.skippedCount, 0);
    assert.deepEqual(
      publishedIds.map((p) => [p.id, p.dryRun]),
      [
        ['alpha', true],
        ['beta', true],
        ['gamma', true],
      ],
    );

    // Batch force=true: runs publishRelease with force=true for ALL 3 plugins.
    publishedIds.length = 0;
    const forced = await runPluginRelease(
      { specsDir: tmp, pluginId: '', dryRun: false, force: true },
      { core: fakeCore, apiClient: fakeApi },
    );
    assert.equal(forced.publishedCount, 3);
    assert.deepEqual(
      publishedIds.map((p) => [p.id, p.force]),
      [
        ['alpha', true],
        ['beta', true],
        ['gamma', true],
      ],
    );

    // Batch downgrade on gamma must fail fast BEFORE publishing beta!
    publishedIds.length = 0;
    remoteIndex.plugins.push({ id: 'gamma', versions: [{ version: '0.2.0' }] });
    await assert.rejects(
      () =>
        runPluginRelease(
          { specsDir: tmp, pluginId: '', dryRun: false, force: false },
          { core: fakeCore, apiClient: fakeApi },
        ),
      /回退|低于|downgrade/i,
    );
    assert.equal(publishedIds.length, 0, 'no plugin should be published if any batch plugin downgrades');
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test('loadSpecsFromDir rejects empty directory and duplicate plugin IDs', () => {
  const emptyDir = fs.mkdtempSync(path.join(os.tmpdir(), 'plugin-release-empty-'));
  try {
    assert.throws(() => loadSpecsFromDir(emptyDir), /未找到任何/);
    fs.writeFileSync(path.join(emptyDir, 'a.json'), JSON.stringify({ id: 'dup', version: '0.1.0' }));
    fs.writeFileSync(path.join(emptyDir, 'b.json'), JSON.stringify({ id: 'dup', version: '0.1.0' }));
    assert.throws(() => loadSpecsFromDir(emptyDir), /重复/);
  } finally {
    fs.rmSync(emptyDir, { recursive: true, force: true });
  }
});

function startMockGitHubServer(initialIndexContent) {
  const state = {
    indexContent: initialIndexContent,
    indexSha: initialIndexContent !== null ? 'sha-0' : null,
    putCount: 0,
    releasesByTag: new Map(), // tag -> { id, tag_name, upload_url, html_url, assets: [] }
    assetsById: new Map(), // id -> { tag, name, size, bytes }
    nextReleaseId: 100,
    nextAssetId: 1000,
    failNextPutWith409Once: false,
  };

  let serverUrl = '';
  const server = http.createServer(async (req, res) => {
    const reqUrl = new URL(req.url, serverUrl);
    const pathname = reqUrl.pathname;
    const chunks = [];
    for await (const c of req) chunks.push(c);
    const bodyBuf = Buffer.concat(chunks);

    const sendJson = (status, obj) => {
      res.writeHead(status, { 'Content-Type': 'application/json' });
      res.end(JSON.stringify(obj));
    };

    // Contents API: GET/PUT /repos/:owner/:repo/contents/registry/index.json
    if (pathname.endsWith('/contents/registry/index.json')) {
      if (req.method === 'GET') {
        if (state.indexContent === null) return sendJson(404, { message: 'Not Found' });
        return sendJson(200, {
          sha: state.indexSha,
          content: Buffer.from(state.indexContent, 'utf8').toString('base64'),
        });
      }
      if (req.method === 'PUT') {
        const parsed = JSON.parse(bodyBuf.toString('utf8'));
        if (state.failNextPutWith409Once) {
          state.failNextPutWith409Once = false;
          return sendJson(409, { message: 'sha mismatch' });
        }
        if (state.indexSha !== null && parsed.sha !== state.indexSha) {
          return sendJson(409, { message: `expected sha ${state.indexSha}, got ${parsed.sha}` });
        }
        state.putCount++;
        state.indexSha = `sha-${state.putCount}`;
        state.indexContent = Buffer.from(parsed.content, 'base64').toString('utf8');
        return sendJson(200, {
          commit: { html_url: `https://github.com/eucli-projects/eucli-agent-scheduler-plugins/commit/${state.indexSha}` },
        });
      }
    }

    // Release by tag: GET /repos/:owner/:repo/releases/tags/:tag
    const tagMatch = /\/releases\/tags\/([^/]+)$/.exec(pathname);
    if (tagMatch && req.method === 'GET') {
      const tag = decodeURIComponent(tagMatch[1]);
      const rel = state.releasesByTag.get(tag);
      return rel ? sendJson(200, rel) : sendJson(404, { message: 'Not Found' });
    }

    // Create release: POST /repos/:owner/:repo/releases
    if (/\/repos\/[^/]+\/[^/]+\/releases$/.test(pathname) && req.method === 'POST') {
      const parsed = JSON.parse(bodyBuf.toString('utf8'));
      const id = ++state.nextReleaseId;
      const rel = {
        id,
        tag_name: parsed.tag_name,
        name: parsed.name,
        body: parsed.body,
        html_url: `https://github.com/eucli-projects/eucli-agent-scheduler-plugins/releases/tag/${parsed.tag_name}`,
        upload_url: `${serverUrl}/uploads/${id}{?name,label}`,
        assets: [],
      };
      state.releasesByTag.set(parsed.tag_name, rel);
      return sendJson(201, rel);
    }

    // Upload asset: POST /uploads/:id?name=<fileName>
    const uploadMatch = /^\/uploads\/(\d+)$/.exec(pathname);
    if (uploadMatch && req.method === 'POST') {
      const relId = Number(uploadMatch[1]);
      const name = reqUrl.searchParams.get('name');
      const rel = [...state.releasesByTag.values()].find((r) => r.id === relId);
      if (!rel) return sendJson(404, { message: 'Release not found' });
      const assetId = ++state.nextAssetId;
      const rec = { id: assetId, name, size: bodyBuf.length };
      rel.assets.push(rec);
      state.assetsById.set(assetId, { tag: rel.tag_name, name, size: bodyBuf.length, bytes: bodyBuf });
      return sendJson(201, rec);
    }

    // Delete asset: DELETE /repos/:owner/:repo/releases/assets/:assetId
    const delAssetMatch = /\/releases\/assets\/(\d+)$/.exec(pathname);
    if (delAssetMatch && req.method === 'DELETE') {
      const assetId = Number(delAssetMatch[1]);
      const info = state.assetsById.get(assetId);
      if (info) {
        const rel = state.releasesByTag.get(info.tag);
        if (rel) rel.assets = rel.assets.filter((a) => a.id !== assetId);
        state.assetsById.delete(assetId);
      }
      return sendJson(204, {});
    }

    return sendJson(404, { message: `Unhandled ${req.method} ${pathname}` });
  });

  return new Promise((resolve) => {
    server.listen(0, '127.0.0.1', () => {
      const { port } = server.address();
      serverUrl = `http://127.0.0.1:${port}`;
      resolve({
        url: serverUrl,
        state,
        close: () => new Promise((done) => server.close(done)),
      });
    });
  });
}

function spawnAsync(command, args, options = {}) {
  return new Promise((resolve, reject) => {
    const child = spawn(command, args, { ...options, stdio: ['ignore', 'pipe', 'pipe'] });
    const stdout = [];
    const stderr = [];
    child.stdout.on('data', (chunk) => stdout.push(chunk));
    child.stderr.on('data', (chunk) => stderr.push(chunk));
    child.on('error', reject);
    child.on('close', (status) => {
      resolve({
        status,
        stdout: Buffer.concat(stdout).toString('utf8'),
        stderr: Buffer.concat(stderr).toString('utf8'),
      });
    });
  });
}

test('real integration: plugin-ops emit-specs + Layer-1 release-workflows dry-run, live publish, batch skip, and schema parity', async (t) => {
  const coreDir = findRealLayer1CoreDir();
  if (!coreDir) {
    t.skip('Layer-1 release-workflows checkout not found locally; set RELEASE_CORE_DIR to run integration test');
    return;
  }

  const realCore = await loadReleaseCore(coreDir);
  // Start from an empty v1 skeleton to prove first-time bootstrap preserves schemaVersion=1 cleanly.
  const initialSkeleton = JSON.stringify({ schemaVersion: 1, updatedAt: '', plugins: [] }, null, 2) + '\n';
  const mockServer = await startMockGitHubServer(initialSkeleton);
  const workDir = fs.mkdtempSync(path.join(os.tmpdir(), 'plugin-release-e2e-'));

  try {
    // Prepare fake 3-platform archives matching release-plugin.yml (linux-aarch64, linux-x86_64, windows-x86_64).
    const artDir = path.join(workDir, 'artifacts');
    const specsDir = path.join(workDir, 'specs');
    fs.mkdirSync(artDir, { recursive: true });
    for (const pid of ['antigravity', 'codex']) {
      for (const target of ['linux-aarch64', 'linux-x86_64', 'windows-x86_64']) {
        fs.writeFileSync(
          path.join(artDir, `${pid}-0.1.0-${target}.zip`),
          Buffer.from(`deterministic-zip-${pid}-0.1.0-${target}`, 'utf8'),
        );
      }
    }

    // 1. Run real Go `plugin-ops emit-specs` for antigravity and codex.
    for (const pid of ['antigravity', 'codex']) {
      const emitRes = spawnSync(
        'go',
        [
          '-C',
          path.join(REPO_ROOT, '.dev-tools'),
          'run',
          './cmd/plugin-ops',
          '--root',
          '..',
          '--plugin',
          pid,
          '--artifacts',
          artDir,
          '--specs-dir',
          specsDir,
          '--index',
          'registry/index.json',
          '--index-branch',
          'main',
          '--repo',
          'eucli-projects/eucli-agent-scheduler-plugins',
          '--require-targets',
          'linux-aarch64,linux-x86_64,windows-x86_64',
          'emit-specs',
        ],
        { encoding: 'utf8', windowsHide: true },
      );
      assert.equal(emitRes.status, 0, `emit-specs ${pid} failed: ${emitRes.stderr}`);
    }

    // 2. Run real Node CLI `run.mjs` in --dry-run mode against real Layer-1 core & mock GitHub API!
    const cliRes = await spawnAsync(
      process.execPath,
      [RUN_BIN, '--core', coreDir, '--specs-dir', specsDir, '--dry-run', '--json'],
      {
        windowsHide: true,
        env: {
          ...process.env,
          GITHUB_API_URL: mockServer.url,
          GITHUB_TOKEN: '',
        },
      },
    );
    assert.equal(cliRes.status, 0, `run.mjs --dry-run failed: ${cliRes.stderr}`);
    const drySummary = JSON.parse(cliRes.stdout);
    assert.equal(drySummary.mode, 'batch');
    assert.equal(drySummary.dryRun, true);
    assert.equal(drySummary.dryRunCount, 2);
    assert.equal(mockServer.state.putCount, 0, 'dry-run must NOT mutate remote index');
    assert.equal(mockServer.state.releasesByTag.size, 0, 'dry-run must NOT create releases');

    const agDryEntry = drySummary.results.find((r) => r.id === 'antigravity').result.entry;
    assert.equal(agDryEntry.version, '0.1.0');
    assert.equal(agDryEntry.protocolVersion, 1);
    assert.equal(agDryEntry.schedulerCompatibility, '>=0.2.0, <1.0.0');
    assert.equal(agDryEntry.artifacts.length, 3);
    assert.equal(typeof agDryEntry.artifacts[0].sizeBytes, 'number');
    assert.match(agDryEntry.artifacts[0].sha256, /^[0-9a-f]{64}$/);

    // 3. Run real LIVE batch publish through Layer-1 (with 409 retry + post-publish remote verification!).
    mockServer.state.failNextPutWith409Once = true;
    const apiClient = new realCore.GitHubApiClient({
      releaseToken: 'local-test-token-value',
      apiBaseUrl: mockServer.url,
      retryDelayMs: 0,
      probeAssetUrl: async (rawUrl) => {
        const parsed = new URL(rawUrl);
        const parts = parsed.pathname.split('/');
        const tag = parts[parts.length - 2];
        const fileName = parts[parts.length - 1];
        const rel = mockServer.state.releasesByTag.get(tag);
        const asset = rel?.assets.find((a) => a.name === fileName);
        if (!asset) return { url: rawUrl, status: 404, ok: false, method: 'HEAD', contentLength: null };
        return { url: rawUrl, status: 200, ok: true, method: 'HEAD', contentLength: asset.size };
      },
    });

    const liveBatch = await runPluginRelease(
      { specsDir, pluginId: '', dryRun: false, force: false },
      { core: realCore, apiClient },
    );
    assert.equal(liveBatch.publishedCount, 2);
    assert.equal(liveBatch.skippedCount, 0);
    assert.equal(mockServer.state.releasesByTag.size, 2);
    assert.equal(mockServer.state.releasesByTag.get('antigravity-v0.1.0').assets.length, 4);
    assert.equal(liveBatch.results[0].result.remoteVerification.ok, true);
    assert.equal(liveBatch.results[0].result.remoteVerification.pureIndexRepoChecked, false);
    assert.equal(liveBatch.results[0].result.remoteVerification.verifiedAssets.length, 4);

    // Verify committed remote registry/index.json schema preserves schemaVersion=1 and matches build-index 100%!
    const publishedDoc = JSON.parse(mockServer.state.indexContent);
    assert.equal(publishedDoc.schemaVersion, 1);
    assert.match(publishedDoc.updatedAt, /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(\.\d+)?Z$/);
    assert.deepEqual(
      publishedDoc.plugins.map((p) => p.id),
      ['antigravity', 'codex'],
    );
    const agPlugin = publishedDoc.plugins[0];
    assert.equal(
      agPlugin.homepage,
      'https://github.com/eucli-projects/eucli-agent-scheduler-plugins/tree/main/plugins/antigravity',
    );
    assert.equal(agPlugin.versions.length, 1);
    assert.equal(agPlugin.versions[0].artifacts.length, 3);
    assert.equal(typeof agPlugin.versions[0].artifacts[0].sizeBytes, 'number');

    // Exact full-document schema parity check against Go `plugin-ops build-index`:
    const parityArtDir = path.join(workDir, 'parity-artifacts');
    const parityIndexPath = path.join(workDir, 'parity-index.json');
    fs.cpSync(artDir, parityArtDir, { recursive: true });
    for (const pid of ['antigravity', 'codex']) {
      const biRes = spawnSync(
        'go',
        [
          '-C',
          path.join(REPO_ROOT, '.dev-tools'),
          'run',
          './cmd/plugin-ops',
          '--root',
          '..',
          '--plugin',
          pid,
          '--artifacts',
          parityArtDir,
          '--index',
          parityIndexPath,
          '--repo',
          'eucli-projects/eucli-agent-scheduler-plugins',
          'build-index',
        ],
        { encoding: 'utf8', windowsHide: true },
      );
      assert.equal(biRes.status, 0, `build-index ${pid} failed: ${biRes.stderr}`);
    }
    const normalizeTimestamps = (doc) => ({
      ...doc,
      updatedAt: '<ts>',
      plugins: doc.plugins.map((p) => ({
        ...p,
        versions: p.versions.map((v) => ({ ...v, publishedAt: '<ts>' })),
      })),
    });
    const buildIndexDoc = JSON.parse(fs.readFileSync(parityIndexPath, 'utf8'));
    assert.deepEqual(normalizeTimestamps(publishedDoc), normalizeTimestamps(buildIndexDoc));

    // 4. Re-running live batch without changes cleanly skips both plugins!
    const rerunBatch = await runPluginRelease(
      { specsDir, pluginId: '', dryRun: false, force: false },
      { core: realCore, apiClient },
    );
    assert.equal(rerunBatch.publishedCount, 0);
    assert.equal(rerunBatch.skippedCount, 2);

    // 5. Re-running single plugin without force FAILS FAST!
    await assert.rejects(
      () =>
        runPluginRelease(
          { specsDir, pluginId: 'antigravity', dryRun: false, force: false },
          { core: realCore, apiClient },
        ),
      /严格大于|force/,
    );

    // 6. Bumping codex to 0.2.0 in batch publishes ONLY codex and preserves codex 0.1.0 history!
    const specsDirV2 = path.join(workDir, 'specs-v2');
    fs.mkdirSync(specsDirV2, { recursive: true });
    fs.copyFileSync(path.join(specsDir, 'antigravity.json'), path.join(specsDirV2, 'antigravity.json'));
    writeSpecFixture(specsDirV2, {
      id: 'codex',
      version: '0.2.0',
      releaseRepo: 'eucli-projects/eucli-agent-scheduler-plugins',
    });

    const bumpBatch = await runPluginRelease(
      { specsDir: specsDirV2, pluginId: '', dryRun: false, force: false },
      { core: realCore, apiClient },
    );
    assert.equal(bumpBatch.publishedCount, 1);
    assert.equal(bumpBatch.skippedCount, 1);
    assert.deepEqual(
      bumpBatch.results.map((r) => [r.id, r.status]),
      [
        ['antigravity', 'skipped'],
        ['codex', 'published'],
      ],
    );
    const docAfterBump = JSON.parse(mockServer.state.indexContent);
    const codexVersions = docAfterBump.plugins.find((p) => p.id === 'codex').versions.map((v) => v.version);
    assert.deepEqual(codexVersions, ['0.1.0', '0.2.0']);

    // 7. Also verify live batch against the real committed registry/index.json cleanly skips already-published v0.1.0!
    const committedIndex = fs.readFileSync(path.join(REPO_ROOT, 'registry', 'index.json'), 'utf8');
    mockServer.state.indexContent = committedIndex;
    mockServer.state.indexSha = 'sha-committed';
    const againstLiveIndex = await runPluginRelease(
      { specsDir, pluginId: '', dryRun: false, force: false },
      { core: realCore, apiClient },
    );
    assert.equal(againstLiveIndex.publishedCount, 0);
    assert.equal(againstLiveIndex.skippedCount, 2);
  } finally {
    await mockServer.close();
    fs.rmSync(workDir, { recursive: true, force: true });
  }
});

test('batch mode handles missing remote index (404) and fails fast on corrupt remote index JSON', async () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'plugin-release-corrupt-'));
  try {
    writeSpecFixture(tmp, { id: 'alpha', version: '0.1.0' });
    const base = createFakeLayer1Core();
    const published = [];
    const fakeCore = {
      ...base,
      publishRelease: async (_client, spec) => {
        published.push(spec.id);
        return { dryRun: false, id: spec.id, version: spec.version, tag: `${spec.id}-v${spec.version}` };
      },
    };

    // Remote index 404 (null) -> publishes as new plugin.
    const fresh = await runPluginRelease(
      { specsDir: tmp, pluginId: '', dryRun: false, force: false },
      { core: fakeCore, apiClient: { getRepoFile: async () => null } },
    );
    assert.equal(fresh.publishedCount, 1);
    assert.deepEqual(published, ['alpha']);

    // Corrupt JSON -> fails fast before publishing.
    published.length = 0;
    await assert.rejects(
      () =>
        runPluginRelease(
          { specsDir: tmp, pluginId: '', dryRun: false, force: false },
          { core: fakeCore, apiClient: { getRepoFile: async () => ({ sha: 's', content: '{bad json' }) } },
        ),
      /不是合法的 JSON/,
    );
    assert.equal(published.length, 0);

    // Non-array plugins -> fails fast before publishing.
    await assert.rejects(
      () =>
        runPluginRelease(
          { specsDir: tmp, pluginId: '', dryRun: false, force: false },
          {
            core: fakeCore,
            apiClient: { getRepoFile: async () => ({ sha: 's', content: JSON.stringify({ plugins: 'nope' }) }) },
          },
        ),
      /必须是数组/,
    );
    assert.equal(published.length, 0);
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});
