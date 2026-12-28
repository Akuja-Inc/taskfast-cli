// SPDX-License-Identifier: MIT
//
// node --test scripts/build-wiki-site.test.mjs   (needs mdbook on PATH)
//
// Rule under test: the published site holds only what is inside wiki/ and site/.

import assert from 'node:assert/strict';
import { execFileSync, spawnSync } from 'node:child_process';
import { copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, renameSync, rmSync, symlinkSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';
import { runInNewContext } from 'node:vm';

const script = join(dirname(fileURLToPath(import.meta.url)), 'build-wiki-site.mjs');

// A throwaway repo: the real script, a version, a one-page wiki and a file outside it.
const fixture = (t, files = {}) => {
  const root = mkdtempSync(join(tmpdir(), 'wiki-site-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const put = (path, body) => {
    mkdirSync(dirname(join(root, path)), { recursive: true });
    writeFileSync(join(root, path), body);
  };
  mkdirSync(join(root, 'scripts'));
  copyFileSync(script, join(root, 'scripts', 'build-wiki-site.mjs'));
  put('Cargo.toml', '[workspace.package]\nversion = "9.9.9"\n');
  put('outside.txt', 'SENTINEL-OUTSIDE\n');
  put('wiki/_Sidebar.md', '- [Home](Home)\n');
  put('wiki/Home.md', '# Home\n');
  put('site/index.html', '<h1>FRONT</h1><script>/*SPRITES*//*LLMS*//*GAME*/</script>\n');
  put('site/sprites.json', '{}\n');
  put('site/game.js', 'export function makeGame() {}\n');
  put('site/font.css', '@font-face{font-family:x}\n');
  for (const name of ['both', 'hire', 'work']) put(`site/prompts/${name}.txt`, `${name}\n{{steps}}\n`);
  put('site/prompts/_steps.txt', 'taskfast me\n');
  put('site/press-start-2p-OFL.txt', 'FONT LICENSE\n');
  for (const [path, body] of Object.entries(files)) put(path, body);
  return root;
};

const generate = (root) =>
  spawnSync(process.execPath, [join(root, 'scripts', 'build-wiki-site.mjs')], { encoding: 'utf8' });

const build = (root) => {
  const result = generate(root);
  assert.equal(result.status, 0, result.stderr);
  execFileSync('mdbook', ['build', join(root, 'target', 'wiki-book')], { stdio: 'pipe' });
  return join(root, 'target', 'wiki-book', 'book');
};

test('an include marker stays text and reads no file', (t) => {
  const root = fixture(t, { 'wiki/Home.md': '# Home\n\n{{#include ../../../outside.txt}}\n' });
  const html = readFileSync(join(build(root), 'Home.html'), 'utf8');
  assert.ok(!html.includes('SENTINEL-OUTSIDE'), 'outside file was published');
  assert.ok(html.includes('{{#include'), 'marker should remain as text');
});

const published = (dir) =>
  readdirSync(dir, { recursive: true, withFileTypes: true })
    .filter((entry) => entry.isFile())
    .map((entry) => readFileSync(join(entry.parentPath, entry.name), 'utf8'))
    .join('\n');

test('llms.txt at the site root links every page', (t) => {
  const root = fixture(t, { 'wiki/Extra.md': '# Extra\n' });
  const llms = readFileSync(join(build(root), 'llms.txt'), 'utf8');
  assert.match(llms, /^# taskfast-cli 9\.9\.9\n/);
  for (const page of ['Home', 'Extra']) assert.ok(llms.includes(`/main/wiki/${page}.md)`), page);
});

test('the agent prompts are published as plain files and linked from llms.txt', (t) => {
  const out = build(fixture(t));
  const llms = readFileSync(join(out, 'llms.txt'), 'utf8');
  for (const name of ['both', 'hire', 'work']) {
    assert.equal(readFileSync(join(out, 'prompts', `${name}.txt`), 'utf8'), `${name}\ntaskfast me\n`);
    assert.ok(llms.includes(`/taskfast-cli/prompts/${name}.txt)`), name);
  }
});

test('a symlinked site/prompts/ directory stops the build', (t) => {
  const root = fixture(t);
  renameSync(join(root, 'site', 'prompts'), join(root, 'elsewhere'));
  symlinkSync(join(root, 'elsewhere'), join(root, 'site', 'prompts'));
  const result = generate(root);
  assert.notEqual(result.status, 0);
  assert.match(result.stderr, /symlink in site/);
});

test('site/ is the front page and the docs start at Home.html', (t) => {
  const out = build(fixture(t));
  assert.match(readFileSync(join(out, 'index.html'), 'utf8'), /<h1>FRONT<\/h1>.*const LLMS = "# taskfast-cli/s);
  assert.match(readFileSync(join(out, 'Home.html'), 'utf8'), /Home/);
});

test('a symlink in site/ stops the build', (t) => {
  const root = fixture(t);
  rmSync(join(root, 'site', 'game.js'));
  symlinkSync(join(root, 'outside.txt'), join(root, 'site', 'game.js'));
  const result = generate(root);
  assert.notEqual(result.status, 0);
  assert.match(result.stderr, /symlink in site/);
});

test('a symlinked site/ directory stops the build', (t) => {
  const root = fixture(t);
  renameSync(join(root, 'site'), join(root, 'elsewhere'));
  symlinkSync(join(root, 'elsewhere'), join(root, 'site'));
  const result = generate(root);
  assert.notEqual(result.status, 0);
  assert.match(result.stderr, /symlink in site/);
  assert.ok(!existsSync(join(root, 'target', 'wiki-book', 'src', 'index.html')));
});

const repo = (path) => readFileSync(join(dirname(script), '..', path), 'utf8');

test('the front page font is published with its license', (t) => {
  const out = build(fixture(t, { 'site/index.html': '<style>/*FONT*/</style><script>/*SPRITES*//*LLMS*//*GAME*/</script>\n' }));
  assert.match(readFileSync(join(out, 'index.html'), 'utf8'), /@font-face/);
  assert.match(readFileSync(join(out, 'press-start-2p-OFL.txt'), 'utf8'), /FONT LICENSE/);
});

// Rule: a marker that a sidebar label or a prompt happens to hold stays text.
test('a marker inside a part is not replaced again', (t) => {
  const root = fixture(t, {
    'wiki/_Sidebar.md': '- [About /*PROMPTS*/](Home)\n',
    'site/prompts/both.txt': 'both /*GAME*/\n',
    'site/index.html': '<script>/*SPRITES*//*LLMS*//*PROMPTS*//*GAME*/</script>\n',
  });
  const page = readFileSync(join(build(root), 'index.html'), 'utf8');
  const script = page.match(/<script>([\s\S]*)<\/script>/)[1].replace('export ', '');
  const seen = runInNewContext(`${script}; ({ LLMS, PROMPT_FILES })`, {});
  assert.ok(seen.LLMS.includes('About /*PROMPTS*/'), seen.LLMS);
  assert.equal(seen.PROMPT_FILES.both, 'both /*GAME*/\n');
});

// Rule: opening the front page asks no other site for anything.
test('the front page loads nothing from another site', () => {
  const page = ['site/index.html', 'site/game.js', 'site/font.css'].map(repo).join('\n');
  for (const load of [/<(script|link|img|iframe)\b[^>]*\b(src|href)\s*=\s*["']?(https?:)?\/\//i, /url\(\s*["']?(https?:)?\/\//i, /@import\s/, /\bimport\s*\(?\s*["'`]https?:/]) {
    assert.doesNotMatch(page, load);
  }
});

// Rule: a bookmark to a section of the old docs home still reaches it.
test('every section link of the docs home is forwarded from the front page', (t) => {
  const home = readFileSync(join(build(fixture(t, { 'wiki/Home.md': repo('wiki/Home.md') })), 'Home.html'), 'utf8');
  const ids = [...home.matchAll(/<h[1-6] id="([^"]+)"/g)].map((m) => m[1]);
  assert.ok(ids.length >= 5, ids.join());
  const forward = repo('site/index.html').match(/<script>([^<]*location\.replace[^<]*)<\/script>/)[1];
  // where the page sends a reader: on arrival, or when the hash changes on the open page
  const goes = (hash, open = false) => {
    let to = null;
    const events = {};
    const location = { hash: open ? '' : hash, replace: (url) => { to = url; } };
    runInNewContext(forward, { location, addEventListener: (name, fn) => { events[name] = fn; } });
    if (open) {
      location.hash = hash;
      events.hashchange?.();
    }
    return to;
  };
  const encoded = (id) => '%' + id.charCodeAt(0).toString(16) + id.slice(1);
  for (const open of [false, true]) {
    for (const id of ids) {
      for (const hash of ['#' + id, '#' + encoded(id)]) assert.equal(goes(hash, open), 'Home.html#' + id, hash);
    }
    for (const own of ['', '#story', '#agents', '#%', '#%E0%A4%A', '#audience-x']) assert.equal(goes(own, open), null, own);
  }
});

// A sidebar label or group title must not be able to add a second chapter.
for (const line of [
  '- [a](../../../outside.txt) [b](Home)',
  '- [a](../../../outside.txt)](Home)',
  '- [a\\](../../../outside.txt) [b](Home)',
  '**[a](../../../outside.txt)**',
]) {
  test(`sidebar line ${line} publishes no outside file`, (t) => {
    const root = fixture(t, { 'wiki/_Sidebar.md': `- [Home](Home)\n${line}\n` });
    assert.ok(!published(build(root)).includes('SENTINEL-OUTSIDE'), 'outside file was published');
  });
}

test('a page name with brackets stops the build', (t) => {
  const root = fixture(t, { 'wiki/Bad[1].md': '# Bad\n' });
  const result = generate(root);
  assert.notEqual(result.status, 0);
  assert.match(result.stderr, /page name/);
});

for (const link of ['wiki/Linked.md', 'wiki/images/linked.png', 'wiki/_Footer.md']) {
  test(`a regular file at ${link} is accepted`, (t) => {
    build(fixture(t, { [link]: 'plain\n' }));
  });

  test(`a symlink at ${link} stops the build`, (t) => {
    const root = fixture(t);
    mkdirSync(dirname(join(root, link)), { recursive: true });
    symlinkSync(join(root, 'outside.txt'), join(root, link));
    const result = generate(root);
    assert.notEqual(result.status, 0);
    assert.match(result.stderr, /symlink/);
  });
}

test('a symlinked wiki/ directory stops the build', (t) => {
  const root = fixture(t);
  rmSync(join(root, 'wiki'), { recursive: true });
  mkdirSync(join(root, 'elsewhere'));
  writeFileSync(join(root, 'elsewhere', 'Home.md'), '# Home\n');
  writeFileSync(join(root, 'elsewhere', '_Sidebar.md'), '- [Home](Home)\n');
  symlinkSync(join(root, 'elsewhere'), join(root, 'wiki'));
  const result = generate(root);
  assert.notEqual(result.status, 0);
  assert.match(result.stderr, /symlink/);
});

test('local images are copied into the site', (t) => {
  const root = fixture(t, {
    'wiki/Home.md': '# Home\n\n![logo](images/logo.svg)\n',
    'wiki/images/logo.svg': '<svg xmlns="http://www.w3.org/2000/svg"/>\n',
  });
  assert.ok(existsSync(join(build(root), 'images', 'logo.svg')));
});
