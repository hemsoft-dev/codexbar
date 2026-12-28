const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');
const yaml = require('js-yaml');

const workflow = yaml.load(fs.readFileSync(path.join(__dirname, '../../.github/workflows/ci.yml'), 'utf8'));
const packageWorkflow = yaml.load(fs.readFileSync(path.join(__dirname, '../../.github/workflows/package.yml'), 'utf8'));
const build = workflow.jobs.build;

test('CI triggers and Rust/security check names stay unconditional', () => {
  assert.deepEqual(Object.keys(workflow.on).sort(), ['pull_request', 'push']);
  for (const trigger of Object.values(workflow.on)) {
    assert.deepEqual(trigger.branches, ['main']);
    assert.equal(trigger.paths, undefined);
    assert.equal(trigger['paths-ignore'], undefined);
  }
  assert.deepEqual(Object.keys(workflow.jobs).sort(), ['build', 'rust', 'rust-metrics', 'rust-mutations', 'security-scan']);
  for (const job of Object.values(workflow.jobs)) {
    assert.equal(job.if, undefined);
    assert.equal(job.needs, undefined);
  }
  assert.deepEqual(workflow.jobs.rust.strategy.matrix.os, ['windows-latest', 'macos-latest', 'ubuntu-latest']);
});

test('build job runs shared checks unconditionally without retired .NET steps', () => {
  for (const step of build.steps) {
    assert.equal(step['continue-on-error'], undefined, step.name || step.uses);
    if (step.if !== undefined) {
      // Only the npm audit artifact upload uses always() so reports still publish on failure.
      assert.equal(step.if, 'always()', step.name || step.uses);
      assert.equal(step.with?.name, 'npm-audit');
    }
    const text = `${step.name || ''} ${step.uses || ''} ${step.run || ''}`;
    assert.doesNotMatch(text, /\b(dotnet|setup-dotnet|stryker|ci-inputs)\b/i, step.name || step.uses);
  }
});

test('shared checks remain ordinary required steps', () => {
  for (const name of ['Setup Node', 'Install markdownlint-cli',
    'Audit all npm dependencies, including development tools',
    'Prove npm advisory policy rejects vulnerable locks', 'Markdown Lint',
    'Copilot Metrics PowerShell Tests', 'Copilot Metrics Windows Launch Tests', 'Test CI workflow bindings']) {
    const step = build.steps.find(candidate => candidate.name === name);
    assert.ok(step, name);
    assert.equal(step.if, undefined, name);
    assert.equal(step['continue-on-error'], undefined, name);
  }
});

// Clippy and the tests unify codexbar-app's dev-dependency features (gpui-kit `test-support`) into the binary, so
// only a check of the binary alone sees the build users install (#297). It runs on every platform, unconditionally.
test('every platform checks the production binary without dev-dependency features', () => {
  const steps = workflow.jobs.rust.steps;
  const production = steps.filter(step => typeof step.run === 'string'
    && /^cargo (check|build)\b/.test(step.run.trim()));
  assert.equal(production.length, 1);
  const [step] = production;
  assert.equal(step.name, 'Check production binary');
  assert.equal(step.run, 'cargo check -p codexbar-app --bin codexbar --locked');
  assert.equal(step.if, undefined);
  assert.equal(step['continue-on-error'], undefined);
  assert.equal(step.env, undefined);
  const names = steps.map(candidate => candidate.name);
  assert.ok(names.indexOf('Install Rust toolchain') < steps.indexOf(step));
  assert.ok(steps.indexOf(step) < names.indexOf('Test'));
});

// The account dialog's screenshots (#320) come from the Linux rust job, after its tests, and must exist: a capture that
// renders nothing fails the job instead of uploading an empty artifact.
test('the Linux rust job renders and uploads the account dialog captures', () => {
  const steps = workflow.jobs.rust.steps;
  const names = steps.map(step => step.name);
  const render = steps.find(step => step.name === 'Render account dialog captures');
  const upload = steps.find(step => step.name === 'Upload account dialog captures');
  assert.ok(render && upload);
  assert.ok(names.indexOf('Test') < steps.indexOf(render) && steps.indexOf(render) < steps.indexOf(upload));
  for (const step of [render, upload]) {
    assert.equal(step.if, "runner.os == 'Linux'");
    assert.equal(step['continue-on-error'], undefined);
  }
  assert.equal(render.env.CODEXBAR_CAPTURE_DIR, '${{ github.workspace }}/artifacts/captures');
  assert.match(render.run,
    /^cargo test -p codexbar-app --bin codexbar --locked -- --ignored --exact captures::captures_refused_key_320 --nocapture$/m);
  const frames = ['refused-key-not-restored', 'refused-key-not-restored-dark', 'refused-new-key-not-removed',
    'refused-new-key-not-removed-dark'];
  for (const frame of frames) {
    assert.ok(render.run.includes(frame), frame);
  }
  assert.match(render.run, /test -s "\$CODEXBAR_CAPTURE_DIR\/\$name\.png" \|\| \{ .*exit 1; \}/);
  assert.match(upload.uses, /^actions\/upload-artifact@/);
  assert.equal(upload.with['if-no-files-found'], 'error');
  assert.deepEqual(upload.with.path.trim().split('\n'), frames.map(frame => `artifacts/captures/${frame}.png`));
});

test('security-scan restores a pinned cargo-audit binary before compiling it', () => {
  const steps = workflow.jobs['security-scan'].steps;
  const cache = steps.find(step => step.name === 'Cache cargo-audit');
  const install = steps.find(step => step.name === 'Install Rust advisory scanner');
  assert.ok(cache && install);
  assert.ok(steps.indexOf(cache) < steps.indexOf(install));
  assert.match(cache.uses, /^actions\/cache@[0-9a-f]{40}$/);
  assert.equal(cache.with.path, '~/.cargo/bin/cargo-audit.exe');
  assert.equal(cache.with.key, "cargo-audit-${{ runner.os }}-${{ hashFiles('scripts/rust-audit-version.txt') }}");
  assert.equal(install.if, "steps.cargo-audit-cache.outputs.cache-hit != 'true'");
  assert.match(install.run, /cargo install cargo-audit --version \$version --locked --no-default-features/);
});

test('rust-metrics caches Cargo builds and reusable base measurements', () => {
  const job = workflow.jobs['rust-metrics'];
  const steps = job.steps;
  assert.equal(job.env.METRICS_BASE, '${{ github.event.pull_request.base.sha || github.event.before }}');
  const install = steps.find(step => step.name === 'Install pinned Rust metrics tools');
  const cargoCache = steps.find(step => step.name === 'Cache Cargo');
  const restore = steps.find(step => step.name === 'Restore base metrics');
  const measure = steps.find(step => step.name === 'Measure base and candidate, then gate regressions');
  const save = steps.find(step => step.name === 'Save base metrics');
  assert.ok(install && cargoCache && restore && measure && save);
  assert.ok(steps.indexOf(install) < steps.indexOf(cargoCache));
  assert.ok(steps.indexOf(cargoCache) < steps.indexOf(restore) && steps.indexOf(restore) < steps.indexOf(measure));
  assert.ok(steps.indexOf(measure) < steps.indexOf(save));
  assert.match(cargoCache.uses, /^Swatinem\/rust-cache@[0-9a-f]{40}$/);
  assert.match(restore.uses, /^actions\/cache\/restore@[0-9a-f]{40}$/);
  assert.match(save.uses, /^actions\/cache\/save@[0-9a-f]{40}$/);
  const key = "rust-metrics-base-${{ env.METRICS_BASE }}-${{ hashFiles('scripts/rust-metrics.py', 'scripts/rust-metrics-tools.json', 'crates/codexbar-metrics/**', 'Cargo.lock') }}";
  assert.equal(restore.with.path, 'artifacts/rust-metrics/base');
  assert.equal(restore.with.key, key);
  assert.equal(save.with.path, restore.with.path);
  assert.equal(save.with.key, key);
  assert.equal(measure.run, 'python3 scripts/rust-metrics.py ci --base "$METRICS_BASE" --target "$GITHUB_WORKSPACE/target"');
  assert.match(save.if, /cache-hit != 'true'/);
});

test('package checkouts keep history only where the commit-count version needs it', () => {
  const checkout = job => job.steps.find(step => typeof step.uses === 'string' && step.uses.startsWith('actions/checkout@'));
  assert.equal(checkout(packageWorkflow.jobs.msix).with, undefined);
  for (const name of ['macos-app', 'linux-deb']) {
    assert.equal(checkout(packageWorkflow.jobs[name]).with['fetch-depth'], 0, name);
  }
});

// Every action is pinned to a reviewed commit, with the release it came from in a trailing comment (#301).
// A movable tag such as `@v4` could change what runs after review, so a new reference must also be a SHA.
test('every action reference in CI and Package is a full commit SHA with its version', () => {
  for (const name of ['ci.yml', 'package.yml']) {
    const text = fs.readFileSync(path.join(__dirname, '../../.github/workflows', name), 'utf8');
    const references = text.split(/\r?\n/).filter(line => /^\s*(- )?uses:/.test(line));
    assert.ok(references.length > 0, name);
    for (const line of references) {
      assert.match(line, /^\s*(- )?uses: [\w.-]+\/[\w./-]+@[0-9a-f]{40} # v\d+\.\d+\.\d+$/, `${name}: ${line.trim()}`);
    }
  }
});
