import { expect, test } from 'bun:test';
import { existsSync, readFileSync } from 'node:fs';
import { runInNewContext } from 'node:vm';

const root = new URL('https://hasdfa.github.io/sandport/');
const pages = new Map();
const links = [];

for (const file of new Bun.Glob('**/*.html').scanSync('dist')) {
  const url = new URL(file.replace(/index\.html$/, ''), root);
  const ids = new Set();
  pages.set(url.pathname, ids);
  new HTMLRewriter().on('[id], a[href], link[href]:not([rel="canonical"]), [src]', {
    element(el) {
      const id = el.getAttribute('id');
      if (id) {
        if (ids.has(id)) throw new Error(`Duplicate #${id} in ${file}`);
        ids.add(id);
      }
      const href = el.getAttribute('href') ?? el.getAttribute('src');
      if (href) links.push([file, new URL(href, url)]);
    },
  }).on('picture source[srcset]', {
    element(el) {
      for (const candidate of el.getAttribute('srcset').split(',')) {
        links.push([file, new URL(candidate.trim().split(/\s+/)[0], url)]);
      }
    },
  }).transform(readFileSync(`dist/${file}`, 'utf8'));
}

function checkTarget(source, url) {
  const context = `${source} links to ${url.href}`;
  expect(url.pathname.startsWith(root.pathname), context).toBe(true);
  const path = url.pathname.slice(root.pathname.length);
  expect(existsSync(`dist/${path}${path.endsWith('/') || !path ? 'index.html' : ''}`), context).toBe(true);
  if (url.hash) expect(pages.get(url.pathname)?.has(decodeURIComponent(url.hash.slice(1))), context).toBe(true);
}

test('links, page anchors and assets resolve under the GitHub Pages base path', () => {
  expect(pages.has(root.pathname)).toBe(true);
  expect(links.length).toBeGreaterThan(0);
  for (const [source, url] of links) {
    if (url.origin === root.origin) checkTarget(source, url);
  }
});

test('the original section and heading bookmarks keep their query strings', () => {
  const script = readFileSync('dist/legacy.js', 'utf8');
  expect(readFileSync('dist/index.html', 'utf8')).toContain('src="/sandport/legacy.js"');
  const ids = [
    'overview', 'quick-start', 'start', 'verify', 'container', 'dashboard', 'examples', 'curl',
    'restart', 'tools', 'background', 'backends', 'docker-engine', 'local', 'architecture',
    'implementations', 'api', 'lifecycle', 'storage', 'database', 'drives', 'capacity',
    'docker-capacity', 'offline-backup', 'kortix', 'private-host', 'provider', 'session',
    'build', 'troubleshooting',
  ];
  for (const id of ids) {
    let target;
    const location = new URL(`?from=release#${id}`, root);
    location.replace = (url) => { target = url; };
    runInNewContext(script, { URL, location, window: { addEventListener() {} } });
    expect(target?.origin, id).toBe(root.origin);
    expect(target.search).toBe(location.search);
    checkTarget(`#${id}`, target);
  }
});

test('raw downloads match the files shipped in releases', () => {
  for (const path of ['operations.md', 'developer-tools.md', 'volumes.md', 'compatibility.csv', 'examples/quickstart.sh']) {
    expect(readFileSync(`dist/${path}`)).toEqual(readFileSync(path));
  }
});

test('Pagefind indexes every guide and the home page', () => {
  const index = JSON.parse(readFileSync('dist/pagefind/pagefind-entry.json', 'utf8'));
  expect(index.languages.en.page_count).toBe([...pages.keys()].filter((path) => path.endsWith('/')).length);
});
