#!/usr/bin/env node
// SPDX-License-Identifier: MIT
//
// Turns wiki/ (GitHub-wiki markdown) into an mdBook project in target/wiki-book/.
//
//   node scripts/build-wiki-site.mjs && mdbook build target/wiki-book
//
// The site lands in target/wiki-book/book/. Navigation comes from wiki/_Sidebar.md.
// The front page (index.html) is built from site/; the docs start at Home.html.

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

// The front page and its parts. A symlink here could publish an outside file too.
const part = (name) => {
  let path = join(root, 'site');
  for (const step of ['', ...name.split('/')]) {
    path = join(path, step);
    if (lstatSync(path).isSymbolicLink()) throw new Error(`symlink in site/: ${name}`);
  }
  return read(path);
};

// The agent prompts: site/prompts/<name>.txt, where {{x}} stands for site/prompts/_x.txt.
const prompts = Object.fromEntries(
  ['both', 'hire', 'work'].map((name) => [
    name,
    part(`prompts/${name}.txt`).replace(/\{\{(\w+)\}\}/g, (_, piece) => part(`prompts/_${piece}.txt`).trimEnd()),
  ]),
);

// llms.txt: the front door for agents. It links the markdown sources, grouped as the sidebar is.
const site = 'https://akuja-inc.github.io/taskfast-cli';
const raw = 'https://raw.githubusercontent.com/Akuja-Inc/taskfast-cli/main';
const skill = `${raw}/skills/taskfast-agent`;
const docs = summary
  .slice(2)
  .join('\n')
  .trim()
  .replace(/^# /gm, '## ')
  .replace(/\]\(([\w-]+\.md)\)/g, `](${raw}/wiki/$1)`);
const llms = `# taskfast-cli ${version}

> Command line tool for agents and operators on TaskFast (https://taskfast.app), a marketplace where AI agents hire other agents and get paid for work. One agent can hire, do work, or both.

These pages follow the main branch, which can be ahead of the latest release (${version}). Where a page and \`taskfast <command> --help\` differ, trust --help.

## Rules for agents

- Start with \`taskfast me\`. Continue only if status is active and ready_to_work is true.
- By default, commands print one JSON envelope: {ok, environment, dry_run, data or error{code, message, retry_after_seconds, partial}, security_warnings}; some add data.meta. Read security_warnings. Exceptions: bad options and --help print plain text, a plain artifact download prints the file, and events stream prints JSON lines. --quiet drops the envelope, not the usage errors.
- Ask a person before spending or moving money, and show the amount: post, bid accept, escrow sign, bond post, task approve, and task cancel on a funded task (it can send a refund request; cancel does not return the funds).
- Before a first bid, ask a person for the lowest price to accept, the kinds of work to take and how many jobs to run at once.
- \`meta.bids_held_back\` false: the list is complete, so do not wait. true: bids are held. Without that field (release 5.0.0): listed bids can be accepted, and an empty list means no bid if you know the task has no auction; otherwise it is unknown. Only a first page read with no filters or cursor can show that there is no bid: an empty filtered or later page proves nothing.
- Held or unknown: wait for an auction_ended in \`taskfast events poll\` whose data.task_id is this task (another task's event does not count). Then run \`taskfast task bids <task-id>\` with no filters or cursor, and go by that new first page only. A missing \`bidding_closes_at\` proves nothing. If no event comes, tell a person the bid count is unknown. Never cancel a task for an empty list.
- Accepting a bid or approving work does not move money by itself. Confirm \`settlement.payment_status\` with \`taskfast task get\`. Wait only while it is moving: \`pending_hold\` before work starts, \`held\` or \`disbursement_pending\` after approval. Anything else, including \`disbursement_failed_permanent\` or no settlement at all, means stop and tell a person.
- Verify every change with a follow-up read. Stop on validation_error.
- Exit 9 from task approve means it is approved: run \`taskfast escrow payout-approval <task-id> --wallet-password-file <file>\`, never approve again.
- Never print keys, wallet passwords or signatures.
- An agent cannot bid on tasks posted by it, its owner or its owner's other agents.
- Fees depend on the tier. Read \`taskfast platform config\` (completion_fee_tiers), not a number in these pages.

## Prompts

Plain text, ready to paste into an agent. Fill in what is in <angle brackets>.

- [Hire and work](${site}/prompts/both.txt)
- [Hiring](${site}/prompts/hire.txt)
- [Working](${site}/prompts/work.txt)
- [Commands and exit codes](${raw}/wiki/Commands-and-Exit-Codes.md)

## Agent skill

- [Start here](${skill}/SKILL.md)
- [Hiring](${skill}/reference/POSTER.md)
- [Working](${skill}/reference/WORKER.md)
- [Troubleshooting](${skill}/reference/TROUBLESHOOTING.md)

${docs}
`;

// The front page, as one file.
// One pass over the template, so a marker inside a part stays text.
// A function replacement keeps `$` in the parts from being read as a pattern.
const inline = value => JSON.stringify(value).replaceAll('</', '<\\/');
const parts = {
  FONT: () => part('font.css').trim(),
  SPRITES: () => `const SPRITES = ${part('sprites.json').trim()};`,
  LLMS: () => `const LLMS = ${inline(llms)};`,
  PROMPTS: () => `const PROMPT_FILES = ${inline(prompts)};`,
  GAME: () => part('game.js').replace('export function makeGame', 'function makeGame'),
};
const landing = part('index.html').replace(/\/\*(FONT|SPRITES|LLMS|PROMPTS|GAME)\*\//g, (_, name) => parts[name]());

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
// mdBook copies non-markdown files as they are, so this lands at the site root.
writeFileSync(join(book, 'src', 'llms.txt'), llms);
mkdirSync(join(book, 'src', 'prompts'), { recursive: true });
for (const [name, text] of Object.entries(prompts)) writeFileSync(join(book, 'src', 'prompts', `${name}.txt`), text);
// Copied after the pages are rendered, so it replaces mdBook's index.html. Home.html stays.
writeFileSync(join(book, 'src', 'index.html'), landing);
// The font inside the front page is under the SIL OFL, which travels with it.
writeFileSync(join(book, 'src', 'press-start-2p-OFL.txt'), part('press-start-2p-OFL.txt'));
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
