# Sandport documentation

[The public site](https://hasdfa.github.io/sandport/) uses Astro Starlight. Run these commands from this directory with Node.js 24 and Bun 1.5.

```sh
bun install --ignore-scripts --frozen-lockfile
bun run dev
```

Edit pages in [src/content/docs](src/content/docs) and navigation in [astro.config.mjs](astro.config.mjs). Links within the site start with `/sandport/`.

Five guides also ship in release archives. Edit their Markdown sources directly in [operations.md](operations.md), [volumes.md](volumes.md), [developer-tools.md](developer-tools.md), the [dashboard README](../dashboard/README.md) or the [Kortix test README](../tests/kortix/README.md). Restart the dev server to refresh these guides and raw downloads. [The import script](src/guides.mjs) adds Starlight frontmatter and rewrites links in the generated copies.

## Refresh dashboard screenshots

Follow the [dashboard test prerequisites](../dashboard/README.md#verify-the-dashboard), then run these commands from `dashboard/` to capture the test’s disposable data.

```sh
shots=$(mktemp -d)
DASHBOARD_TEST_SCREENSHOTS="$shots" bun run test:browser docker
echo "$shots"
```

Crop the relevant controls, save lossless WebP files in [public/images/dashboard](public/images/dashboard) and update the image dimensions and alt text in the dashboard README. Keep the public image URLs there so the guide also works in a release archive.

## Check and publish

```sh
bun run check
bun run lint
bun run build
bun test
```

The tests check the production build, including search indexing, raw downloads and links from the original single-page site. [GitHub Actions](../.github/workflows/docs.yml) runs the checks on pull requests and publishes `dist/` to GitHub Pages when documentation changes reach `main`.
