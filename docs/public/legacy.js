// Published releases and container labels link to the original single-page site.
const sections = new Set([
  'quick-start', 'container', 'dashboard', 'examples', 'tools', 'backends',
  'architecture', 'api', 'lifecycle', 'storage', 'kortix', 'build', 'troubleshooting',
]);
const headings = new Map([
  ['overview', '#_top'],
  ['start', 'quick-start/#start-sandport'],
  ['verify', 'quick-start/#verify-the-workspace'],
  ['curl', 'examples/#run-a-command-with-curl'],
  ['restart', 'examples/#keep-a-file-across-a-restart'],
  ['background', 'tools/#stream-a-background-command'],
  ['docker-engine', 'backends/#how-sandport-talks-to-docker'],
  ['local', 'backends/#run-without-docker'],
  ['implementations', 'architecture/#one-executable-for-host-and-guest'],
  ['database', 'storage/#choose-sqlite-or-postgresql'],
  ['drives', 'storage/#keep-a-workspace-across-replacements'],
  ['capacity', 'storage/#set-limits-and-check-capacity'],
  ['docker-capacity', 'storage/#reserve-docker-capacity'],
  ['offline-backup', 'storage/#verify-a-backup-before-restore'],
  ['private-host', 'kortix/#prepare-a-private-docker-host'],
  ['provider', 'kortix/#configure-the-platinum-provider'],
  ['session', 'kortix/#verify-a-session'],
]);

function openSection() {
  const id = location.hash.slice(1);
  const path = sections.has(id) ? `${id}/` : headings.get(id);
  if (!path) return;
  const url = new URL(path, location.href);
  url.search = location.search;
  location.replace(url);
}

openSection();
window.addEventListener('hashchange', openSection);
