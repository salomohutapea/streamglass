import test from 'node:test';
import assert from 'node:assert/strict';
import path from 'node:path';
import { mkdir, mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { applyVersion, currentVersion, nextVersion } from '../scripts/bump-version.mjs';

test('next version supports patch, minor, major, and exact values', () => {
  assert.equal(nextVersion('1.2.3', 'patch'), '1.2.4');
  assert.equal(nextVersion('1.2.3', 'minor'), '1.3.0');
  assert.equal(nextVersion('1.2.3', 'major'), '2.0.0');
  assert.equal(nextVersion('1.2.3', '3.0.1'), '3.0.1');
  for (const bad of ['', 'big', '1.2', 'v1.2.3', '1.2.3-beta']) assert.throws(() => nextVersion('1.2.3', bad));
  assert.throws(() => nextVersion('1.2', 'patch'));
});

test('applying a version updates the Rust workspace, package, lockfile roots, and pyproject only', async () => {
  const directory = await mkdtemp(path.join(tmpdir(), 'streamglass-bump-'));
  try {
    await writeFile(path.join(directory, 'package.json'), `${JSON.stringify({ name: 'x', version: '1.0.0' }, null, 2)}\n`);
    await writeFile(path.join(directory, 'package-lock.json'), `${JSON.stringify({ name: 'x', version: '1.0.0', packages: { '': { version: '1.0.0' }, 'node_modules/y': { version: '1.0.0' } } }, null, 2)}\n`);
    await writeFile(path.join(directory, 'pyproject.toml'), '[project]\nname = "x"\nversion = "1.0.0"\ndependencies = ["a==1.0.0"]\n');
    await writeFile(path.join(directory, 'Cargo.toml'), '[workspace]\nmembers = []\n\n[workspace.package]\nversion = "1.0.0"\n\n[workspace.dependencies]\nz = { version = "1.0.0" }\n');
    await writeFile(path.join(directory, 'Cargo.lock'), '[[package]]\nname = "streamglass-core"\nversion = "1.0.0"\n\n[[package]]\nname = "streamglass-ui"\nversion = "1.0.0"\n\n[[package]]\nname = "z"\nversion = "1.0.0"\n');
    await mkdir(path.join(directory, 'scripts'));
    await writeFile(path.join(directory, 'scripts/bundle-macos-rust.sh'), 'VERSION="${VERSION:-1.0.0}"\n');
    assert.equal(await currentVersion(directory), '1.0.0');
    await applyVersion(directory, '1.1.0');
    assert.equal(await currentVersion(directory), '1.1.0');
    assert.match(await readFile(path.join(directory, 'Cargo.toml'), 'utf8'), /z = \{ version = "1\.0\.0" \}/);
    assert.equal(await readFile(path.join(directory, 'Cargo.lock'), 'utf8'), '[[package]]\nname = "streamglass-core"\nversion = "1.1.0"\n\n[[package]]\nname = "streamglass-ui"\nversion = "1.1.0"\n\n[[package]]\nname = "z"\nversion = "1.0.0"\n');
    assert.equal(await readFile(path.join(directory, 'scripts/bundle-macos-rust.sh'), 'utf8'), 'VERSION="${VERSION:-1.1.0}"\n');
    assert.equal(JSON.parse(await readFile(path.join(directory, 'package.json'), 'utf8')).version, '1.1.0');
    const lock = JSON.parse(await readFile(path.join(directory, 'package-lock.json'), 'utf8'));
    assert.deepEqual([lock.version, lock.packages[''].version, lock.packages['node_modules/y'].version], ['1.1.0', '1.1.0', '1.0.0']);
    assert.equal(await readFile(path.join(directory, 'pyproject.toml'), 'utf8'), '[project]\nname = "x"\nversion = "1.1.0"\ndependencies = ["a==1.0.0"]\n');
  } finally { await rm(directory, { recursive: true, force: true }); }
});
