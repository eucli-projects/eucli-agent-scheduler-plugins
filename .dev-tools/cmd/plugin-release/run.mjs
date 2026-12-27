#!/usr/bin/env node
/**
 * Unified Layer-2 in-repo plugin release driver.
 * Delegates all GitHub Release uploads, optimistic-locked static JSON index updates,
 * automatic rollbacks, and post-publish remote verification to Layer-1 `release-workflows`.
 */
import { parseCliArgs, runPluginRelease } from './lib.mjs';

function printUsage() {
  console.log(`Usage:
  node .dev-tools/cmd/plugin-release/run.mjs [options]

Options:
  --core <dir>           Path to Layer-1 eucli-projects/release-workflows checkout (or RELEASE_CORE_DIR)
  --specs-dir <dir>      Directory containing emitted Layer-1 plugin publish spec JSON files
  --plugin <id>          Optional single plugin ID (omit for batch mode across all specs)
  --dry-run              Preview all Layer-1 release transactions without mutating GitHub
  --force                Allow overwriting existing release assets and same-version index entries
  --skip-remote-verify   Skip Layer-1 post-publish remote index & asset reachability verification
  --json                 Print machine-readable JSON summary to stdout
  -h, --help             Show this help message`);
}

async function main() {
  const opts = parseCliArgs(process.argv.slice(2));
  if (opts.help) {
    printUsage();
    return;
  }

  const summary = await runPluginRelease(opts);
  if (opts.json) {
    console.log(JSON.stringify(summary, null, 2));
    return;
  }

  for (const item of summary.results) {
    console.log(
      `[${item.status.toUpperCase()}] ${item.id} v${item.version} (${item.tag}) | reason=${item.reason}`,
    );
  }
  console.log(
    `[SUMMARY] mode=${summary.mode} dryRun=${summary.dryRun} force=${summary.force} total=${summary.totalCount} published=${summary.publishedCount} dryRunCount=${summary.dryRunCount} skipped=${summary.skippedCount}`,
  );
}

main().catch((err) => {
  const code = err?.code ? `[${err.code}] ` : '';
  console.error(`ERROR: ${code}${err?.message || String(err)}`);
  process.exit(1);
});
