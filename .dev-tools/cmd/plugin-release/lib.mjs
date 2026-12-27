import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..', '..');

/**
 * Resolve Layer-1 `eucli-projects/release-workflows` directory from explicit override,
 * `RELEASE_CORE_DIR`, or default sibling `../release-workflows`.
 */
export function resolveCoreDir(coreDir = '') {
  const candidate =
    (typeof coreDir === 'string' && coreDir.trim()) ||
    (process.env.RELEASE_CORE_DIR && process.env.RELEASE_CORE_DIR.trim()) ||
    path.resolve(REPO_ROOT, '..', 'release-workflows');
  return path.resolve(candidate);
}

/**
 * Dynamically load Layer-1 pure release core (`lib/index.mjs`) cross-platform.
 */
export async function loadReleaseCore(coreDir = '') {
  const resolvedDir = resolveCoreDir(coreDir);
  const entryPath = path.join(resolvedDir, 'lib', 'index.mjs');
  if (!fs.existsSync(entryPath) || !fs.statSync(entryPath).isFile()) {
    throw new Error(
      `找不到 Layer-1 发布核心入口文件：${entryPath}。请通过 --core <dir> 或环境变量 RELEASE_CORE_DIR 指定 eucli-projects/release-workflows 目录。`,
    );
  }
  return import(pathToFileURL(entryPath).href);
}

function takeFlagValue(argv, index, flag) {
  const val = argv[index];
  if (val === undefined || val.startsWith('--')) {
    throw new Error(`参数 ${flag} 缺少值`);
  }
  return val;
}

/**
 * Parse CLI arguments for the plugin release driver.
 */
export function parseCliArgs(argv) {
  const opts = {
    coreDir: '',
    specsDir: '',
    pluginId: '',
    dryRun: false,
    force: false,
    skipRemoteVerify: false,
    json: false,
    help: false,
  };

  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    switch (arg) {
      case '-h':
      case '--help':
        opts.help = true;
        break;
      case '--core':
        opts.coreDir = takeFlagValue(argv, ++i, '--core');
        break;
      case '--specs-dir':
        opts.specsDir = takeFlagValue(argv, ++i, '--specs-dir');
        break;
      case '--plugin':
        opts.pluginId = takeFlagValue(argv, ++i, '--plugin').trim();
        break;
      case '--dry-run':
        opts.dryRun = true;
        break;
      case '--force':
        opts.force = true;
        break;
      case '--skip-remote-verify':
        opts.skipRemoteVerify = true;
        break;
      case '--json':
        opts.json = true;
        break;
      default:
        throw new Error(`未知参数：${arg}`);
    }
  }
  return opts;
}

/**
 * Load all emitted Layer-1 plugin publish spec JSON files from `specsDir` in deterministic `id` order.
 */
export function loadSpecsFromDir(specsDir) {
  if (typeof specsDir !== 'string' || !specsDir.trim()) {
    throw new Error('必须提供 --specs-dir <dir>');
  }
  const resolvedDir = path.resolve(specsDir);
  if (!fs.existsSync(resolvedDir) || !fs.statSync(resolvedDir).isDirectory()) {
    throw new Error(`发布规格目录不存在或不是目录：${resolvedDir}`);
  }

  const files = fs
    .readdirSync(resolvedDir, { withFileTypes: true })
    .filter((entry) => entry.isFile() && entry.name.endsWith('.json'))
    .map((entry) => path.join(resolvedDir, entry.name))
    .sort((a, b) => a.localeCompare(b));

  if (files.length === 0) {
    throw new Error(`发布规格目录中未找到任何 *.json 规格文件：${resolvedDir}`);
  }

  const specs = [];
  const seenIds = new Set();
  for (const filePath of files) {
    let parsed;
    try {
      parsed = JSON.parse(fs.readFileSync(filePath, 'utf8'));
    } catch (err) {
      throw new Error(`解析发布规格文件失败（${filePath}）：${err.message}`);
    }
    if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) {
      throw new Error(`发布规格文件必须是 JSON 对象：${filePath}`);
    }
    const id = typeof parsed.id === 'string' ? parsed.id.trim() : '';
    const version = typeof parsed.version === 'string' ? parsed.version.trim() : '';
    if (!id || !version) {
      throw new Error(`发布规格文件缺少 id 或 version：${filePath}`);
    }
    if (seenIds.has(id)) {
      throw new Error(`发布规格目录存在重复插件 id：${id}`);
    }
    seenIds.add(id);

    const spec = { ...parsed, id, version };
    if (Array.isArray(spec.assets)) {
      spec.assets = spec.assets.map((item) =>
        typeof item === 'string' && !path.isAbsolute(item) ? path.resolve(resolvedDir, item) : item,
      );
    }
    specs.push(spec);
  }

  specs.sort((a, b) => (a.id < b.id ? -1 : a.id > b.id ? 1 : 0));
  return specs;
}

function resolveSpecTag(spec, core) {
  if (spec.tagOverride && String(spec.tagOverride).trim()) {
    return String(spec.tagOverride).trim();
  }
  return core.renderTag(spec.tagTemplate || '{id}-v{version}', spec.id, spec.version);
}

/**
 * Offline self-check: verify every spec's `<tag>-SHA256SUMS.txt` matches all platform `.zip` assets
 * via Layer-1 primitives BEFORE issuing any GitHub API call.
 */
function verifySpecChecksumsOffline(spec, core) {
  const { ValidationError, artifactFacts, verifyChecksumsFile } = core;
  if (!Array.isArray(spec.assets) || spec.assets.length === 0) {
    throw new ValidationError(`插件 ${spec.id} 规格缺少待上传资产列表`);
  }
  const tag = resolveSpecTag(spec, core);
  const expectedSumsName = `${tag}-SHA256SUMS.txt`;

  const zipFacts = [];
  let sumsPath = null;
  for (const assetPath of spec.assets) {
    const facts = artifactFacts(assetPath);
    if (facts.fileName === expectedSumsName) {
      sumsPath = facts.path;
    } else if (facts.fileName.endsWith('.zip')) {
      zipFacts.push(facts);
    }
  }
  if (!sumsPath) {
    throw new ValidationError(`插件 ${spec.id} 资产列表缺少校验清单：${expectedSumsName}`);
  }
  if (zipFacts.length === 0) {
    throw new ValidationError(`插件 ${spec.id} 资产列表缺少平台 ZIP 产物`);
  }
  verifyChecksumsFile(sumsPath, zipFacts);
}

function isPlainObject(value) {
  return value !== null && typeof value === 'object' && !Array.isArray(value);
}

function matchesIndexItem(item, { idField, scopeFields = {} }, id) {
  if (!isPlainObject(item)) return false;
  if (String(item[idField] ?? '').trim() !== id.trim()) return false;
  for (const [key, expected] of Object.entries(scopeFields)) {
    if (String(item[key] ?? '').trim() !== String(expected).trim()) {
      return false;
    }
  }
  return true;
}

function resolveRemoteHighestVersion(existingDoc, indexTarget, id, core) {
  if (existingDoc === null) return null;
  const { IndexError, compareSemverStrict, parseSemverStrict } = core;
  if (!isPlainObject(existingDoc)) {
    throw new IndexError('远端索引文件根节点必须是 JSON 对象');
  }
  const arrayField = indexTarget.arrayField || 'plugins';
  const idField = indexTarget.idField || 'id';
  const versionsField = indexTarget.versionsField || 'versions';
  const versionField = indexTarget.versionField || 'version';
  const scopeFields = indexTarget.scopeFields || {};

  const items = existingDoc[arrayField];
  if (items === undefined) return null;
  if (!Array.isArray(items)) {
    throw new IndexError(`远端索引字段 \`${arrayField}\` 必须是数组`);
  }
  const matched = items.find((item) => matchesIndexItem(item, { idField, scopeFields }, id));
  if (!matched) return null;

  const versions = matched[versionsField];
  if (!Array.isArray(versions)) {
    throw new IndexError(`远端索引条目 \`${id}\` 的 \`${versionsField}\` 必须是数组`);
  }

  let highest = null;
  for (const rec of versions) {
    const rawVer = String(rec?.[versionField] ?? '').trim();
    const parsed = parseSemverStrict(rawVer);
    if (!parsed) {
      throw new IndexError(`远端索引条目 \`${id}\` 存在无效历史版本号：${rawVer || '(empty)'}`);
    }
    if (!highest || compareSemverStrict(parsed, highest) > 0) {
      highest = parsed;
    }
  }
  return highest;
}

async function fetchRemoteIndexCached(cache, apiClient, spec, core) {
  const { IndexError } = core;
  const indexTarget = spec.index;
  if (!isPlainObject(indexTarget) || indexTarget.mode === 'none') {
    return { existingDoc: null, indexRepo: null, indexBranch: 'main', indexFile: '' };
  }
  const indexRepo = indexTarget.repo || spec.releaseRepo;
  const indexBranch = indexTarget.branch || 'main';
  const indexFile = indexTarget.file || '';
  const key = `${indexRepo}@${indexBranch}:${indexFile}`;

  if (!cache.has(key)) {
    const remote = await apiClient.getRepoFile(indexRepo, indexFile, indexBranch, {
      allowAnonymous: false,
    });
    let existingDoc = null;
    if (remote) {
      try {
        existingDoc = JSON.parse(remote.content);
      } catch (err) {
        throw new IndexError(`远端索引文件 \`${indexFile}\` 不是合法的 JSON：${err.message}`);
      }
    }
    cache.set(key, { existingDoc, indexRepo, indexBranch, indexFile });
  }
  return cache.get(key);
}

/**
 * Preflight all specs in batch live non-force mode against the remote index.
 * Fails fast on ANY downgrade or corrupt remote index BEFORE publishing any plugin.
 */
async function planBatchLiveActions(specs, apiClient, core) {
  const { IndexError, ValidationError, compareSemverStrict, parseSemverStrict } = core;
  const remoteCache = new Map();
  const plan = [];

  for (const spec of specs) {
    if (!parseSemverStrict(spec.version)) {
      throw new ValidationError(`插件 ${spec.id} 版本号必须是严格的 x.y.z 格式：${spec.version}`);
    }
    const { existingDoc, indexRepo, indexBranch, indexFile } = await fetchRemoteIndexCached(
      remoteCache,
      apiClient,
      spec,
      core,
    );
    const highest = spec.index
      ? resolveRemoteHighestVersion(existingDoc, spec.index, spec.id, core)
      : null;

    if (!highest) {
      plan.push({ spec, action: 'publish', reason: 'new-plugin', publishedVersion: null, indexRepo, indexBranch, indexFile });
      continue;
    }

    const cmp = compareSemverStrict(spec.version, highest);
    if (cmp < 0) {
      throw new IndexError(
        `插件 ${spec.id} 版本号 ${spec.version} 不允许回退至低于远端已发布版本 ${highest}`,
      );
    }
    if (cmp === 0) {
      plan.push({
        spec,
        action: 'skip',
        reason: 'already-published',
        publishedVersion: highest,
        indexRepo,
        indexBranch,
        indexFile,
      });
      continue;
    }
    plan.push({
      spec,
      action: 'publish',
      reason: 'version-bump',
      publishedVersion: highest,
      indexRepo,
      indexBranch,
      indexFile,
    });
  }
  return plan;
}

function summarizeResults(mode, dryRun, force, results) {
  let publishedCount = 0;
  let skippedCount = 0;
  let dryRunCount = 0;
  for (const item of results) {
    if (item.status === 'published') publishedCount++;
    else if (item.status === 'skipped') skippedCount++;
    else if (item.status === 'dry-run') dryRunCount++;
  }
  return {
    mode,
    dryRun,
    force,
    totalCount: results.length,
    publishedCount,
    skippedCount,
    dryRunCount,
    results,
  };
}

/**
 * Unified release driver delegating all Release + static JSON index transactions
 * to Layer-1 `eucli-projects/release-workflows`.
 */
export async function runPluginRelease(
  options,
  { core = null, apiClient = null, log = (line) => console.error(line) } = {},
) {
  const resolvedCore = core ?? (await loadReleaseCore(options.coreDir));
  const client = apiClient ?? new resolvedCore.GitHubApiClient();
  const dryRun = Boolean(options.dryRun);
  const force = Boolean(options.force);
  const skipRemoteVerify = Boolean(options.skipRemoteVerify);
  const pluginId = typeof options.pluginId === 'string' ? options.pluginId.trim() : '';

  const allSpecs = loadSpecsFromDir(options.specsDir);
  let targetSpecs = allSpecs;
  const mode = pluginId ? 'single' : 'batch';

  if (pluginId) {
    targetSpecs = allSpecs.filter((spec) => spec.id === pluginId);
    if (targetSpecs.length === 0) {
      throw new resolvedCore.ValidationError(
        `在规格目录中找不到插件 ${pluginId}（已发现：${allSpecs.map((s) => s.id).join(', ')}）`,
      );
    }
  }

  // Iron Law #2: Offline checksum verification across ALL target specs before touching GitHub.
  for (const spec of targetSpecs) {
    verifySpecChecksumsOffline(spec, resolvedCore);
  }

  const results = [];

  if (mode === 'single' || dryRun || force) {
    for (const spec of targetSpecs) {
      const result = await resolvedCore.publishRelease(client, {
        ...spec,
        dryRun,
        force,
        skipRemoteVerify,
      });
      const status = dryRun ? 'dry-run' : 'published';
      log(
        `[plugin-release] ${status.toUpperCase()} ${spec.id} v${spec.version} (${result.tag}) | policy=${result.versionPolicy?.status ?? 'none'}`,
      );
      results.push({
        id: spec.id,
        version: spec.version,
        tag: result.tag,
        status,
        reason: mode === 'single' ? 'single-target' : dryRun ? 'dry-run-preview' : 'force-publish',
        publishedVersion: result.versionPolicy?.publishedVersion ?? null,
        result,
      });
    }
    return summarizeResults(mode, dryRun, force, results);
  }

  // Batch live non-force mode: inspect remote index once, skip unchanged, fail fast on downgrade, publish bumped/new.
  const plan = await planBatchLiveActions(targetSpecs, client, resolvedCore);
  for (const item of plan) {
    const tag = resolveSpecTag(item.spec, resolvedCore);
    if (item.action === 'skip') {
      log(
        `[plugin-release] SKIP ${item.spec.id} v${item.spec.version} (already published at v${item.publishedVersion} in ${item.indexRepo}@${item.indexBranch}:${item.indexFile})`,
      );
      results.push({
        id: item.spec.id,
        version: item.spec.version,
        tag,
        status: 'skipped',
        reason: item.reason,
        publishedVersion: item.publishedVersion,
        result: null,
      });
      continue;
    }

    const result = await resolvedCore.publishRelease(client, {
      ...item.spec,
      dryRun: false,
      force: false,
      skipRemoteVerify,
    });
    log(
      `[plugin-release] PUBLISHED ${item.spec.id} v${item.spec.version} (${result.tag}) | reason=${item.reason}`,
    );
    results.push({
      id: item.spec.id,
      version: item.spec.version,
      tag: result.tag,
      status: 'published',
      reason: item.reason,
      publishedVersion: item.publishedVersion,
      result,
    });
  }

  return summarizeResults(mode, dryRun, force, results);
}
