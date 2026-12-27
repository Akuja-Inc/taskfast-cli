#!/usr/bin/env node
// SPDX-License-Identifier: MIT
//
// Turns wiki/ (GitHub-wiki markdown) into an mdBook project in target/wiki-book/.
//
//   node scripts/build-wiki-site.mjs && mdbook build target/wiki-book
//
// The site lands in target/wiki-book/book/. Navigation comes from wiki/_Sidebar.md.

import { copyFileSync, lstatSync, mkdirSync, readFileSync, readdirSync, rmSync, writeFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const root = join(dirname(fileURLToPath(import.meta.url)), '..');
const wiki = join(root, 'wiki');
const book = join(root, 'target', 'wiki-book');
const read = (path) => readFileSync(path, 'utf8');

// Every file under wiki/, as a relative path. A symlink could publish a file from
// outside wiki/, so any symlink stops the build.
const walk = (dir = '') =>
  readdirSync(join(wiki, dir), { withFileTypes: true }).flatMap((entry) => {
    const path = join(dir, entry.name);
    if (entry.isSymbolicLink()) throw new Error(`symlink in wiki/: ${path}`);
    if (entry.isDirectory()) return walk(path);
    return entry.isFile() ? [path] : [];
  });

if (lstatSync(wiki).isSymbolicLink()) throw new Error('wiki/ is a symlink');
const files = walk();
// Pages are top-level only, as in a GitHub wiki. Images may sit in folders.
const pages = files
  .filter((file) => dirname(file) === '.' && file.endsWith('.md') && !file.startsWith('_'))
  .map((file) => file.slice(0, -3));
const odd = pages.find((page) => !/^[\w-]+$/.test(page));
if (odd) throw new Error(`page name in wiki/ may hold only letters, digits, _ and -: ${odd}`);
const images = files.filter((file) => /\.(png|jpe?g|gif|svg|webp)$/i.test(file));

// GitHub wikis link pages by bare name; mdBook needs the file name.
const relink = (markdown) =>
  markdown.replace(/\]\(([\w-]+)(#[^)\s]*)?\)/g, (link, page, anchor = '') =>
    pages.includes(page) ? `](${page}.md${anchor})` : link,
  );

// Sidebar "**Group**" lines become part titles, page links become chapters.
const summary = ['# Summary', ''];
const listed = new Set();
for (const line of read(join(wiki, '_Sidebar.md')).split('\n')) {
  const group = line.match(/^\*\*(.+)\*\*\s*$/);
  // A label may hold no brackets, so a line has exactly one link.
  const entry = line.match(/^- \[([^[\]\\]+)\]\(([\w-]+)\)\s*$/);
  if (group) summary.push('', `# ${group[1]}`, '');
  if (entry && pages.includes(entry[2])) {
    summary.push(`- [${entry[1]}](${entry[2]}.md)`);
    listed.add(entry[2]);
  }
}

// A page missing from the sidebar still gets published.
const unlisted = pages.filter((page) => !listed.has(page));
if (unlisted.length) {
  summary.push('', '# More', '', ...unlisted.map((page) => `- [${page.replaceAll('-', ' ')}](${page}.md)`));
}

const version = read(join(root, 'Cargo.toml')).match(
  /^\[workspace\.package\][^[]*?^version\s*=\s*"([^"]+)"/m,
)?.[1];
if (!version) throw new Error('no [workspace.package] version in Cargo.toml');

rmSync(book, { recursive: true, force: true });
mkdirSync(join(book, 'src'), { recursive: true });
for (const page of pages) {
  writeFileSync(join(book, 'src', `${page}.md`), relink(read(join(wiki, `${page}.md`))));
}
for (const image of images) {
  mkdirSync(dirname(join(book, 'src', image)), { recursive: true });
  copyFileSync(join(wiki, image), join(book, 'src', image));
}
writeFileSync(join(book, 'src', 'SUMMARY.md'), `${summary.join('\n')}\n`);
writeFileSync(
  join(book, 'book.toml'),
  `[book]
title = "taskfast-cli ${version}"
language = "en"

[build]
create-missing = false
# The default "links" preprocessor lets a page include any file on the runner.
use-default-preprocessors = false

[output.html]
git-repository-url = "https://github.com/Akuja-Inc/taskfast-cli"
site-url = "/taskfast-cli/"
smart-punctuation = false
`,
);
console.log(`wiki book: ${pages.length} pages, version ${version}`);
