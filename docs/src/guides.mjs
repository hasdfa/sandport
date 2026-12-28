import { copyFileSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs';

// These guides also ship as plain Markdown in the release archives.
const guides = {
  operations: 'operations.md',
  volumes: 'volumes.md',
  'developer-tools': 'developer-tools.md',
  dashboard: '../dashboard/README.md',
  'kortix-test': '../tests/kortix/README.md',
};

const links = {
  '../README.md#quick-start': 'quick-start/',
  '../README.md#1-download-and-verify': 'quick-start/#download-and-verify-sandport',
  '../README.md#run-sandport-as-a-docker-image': 'container/',
  '../dashboard/README.md': 'dashboard/',
  '../dashboard/README.md#prebuilt-linux-archive': 'dashboard/#prebuilt-linux-archive',
  'operations.md#tune-local-docker': 'operations/#tune-local-docker',
  'volumes.md': 'volumes/',
  'volumes.md#guests-that-run-as-another-user': 'volumes/#guests-that-run-as-another-user',
  'compatibility.csv': 'compatibility.csv',
  'examples/quickstart.sh': 'examples/quickstart.sh',
};

export function prepareGuides({ config }) {
  const generated = new URL('content/docs/generated/', config.srcDir);
  mkdirSync(generated, { recursive: true });
  for (const [slug, source] of Object.entries(guides)) {
    let text = readFileSync(new URL(source, config.root), 'utf8');
    const heading = text.match(/^# (.+)\n/);
    if (!heading) throw new Error(`Missing guide title in ${source}`);
    const frontmatter = `---\ntitle: ${JSON.stringify(heading[1])}\nslug: ${slug}\n---\n`;
    text = text.slice(heading[0].length);
    // The dashboard README uses public links so it also works in release archives.
    if (slug === 'dashboard') text = text.replaceAll(new URL(config.base, config.site).href, config.base);
    for (const [from, to] of Object.entries(links)) {
      text = text.replaceAll(`](${from})`, `](${config.base}${to})`);
    }
    writeFileSync(new URL(`${slug}.md`, generated), frontmatter + text);
  }

  // Keep the original raw download URLs available in both dev and production.
  mkdirSync(new URL('examples/', config.publicDir), { recursive: true });
  for (const path of ['operations.md', 'volumes.md', 'developer-tools.md', 'compatibility.csv', 'examples/quickstart.sh']) {
    copyFileSync(new URL(path, config.root), new URL(path, config.publicDir));
  }
  copyFileSync(new URL('assets/logo.svg', config.srcDir), new URL('favicon.svg', config.publicDir));
}
