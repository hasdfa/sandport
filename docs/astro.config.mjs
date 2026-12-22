import starlight from '@astrojs/starlight';
import { defineConfig } from 'astro/config';
import { prepareGuides } from './src/guides.mjs';

export default defineConfig({
  site: 'https://hasdfa.github.io',
  base: '/sandport/',
  trailingSlash: 'always',
  integrations: [
    { name: 'sandport-guides', hooks: { 'astro:config:setup': prepareGuides } },
    starlight({
      title: 'Sandport',
      logo: { src: './src/assets/logo.svg' },
      social: [{ icon: 'github', label: 'GitHub', href: 'https://github.com/hasdfa/sandport' }],
      sidebar: [
        {
          label: 'Get started',
          items: ['quick-start', 'container', { slug: 'dashboard', label: 'Dashboard' }, 'examples'],
        },
        {
          label: 'Run Sandport',
          items: ['isolation', 'backends', 'networking', 'storage', 'volumes', { slug: 'operations', label: 'Operations' }, 'troubleshooting'],
        },
        {
          label: 'Connect Kortix',
          items: ['kortix', 'kortix-test'],
        },
        {
          label: 'Develop',
          items: ['tools', { slug: 'developer-tools', label: 'Developer API examples' }, 'api', 'lifecycle', 'architecture', 'build'],
        },
      ],
    }),
  ],
});
