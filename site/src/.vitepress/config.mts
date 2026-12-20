import { readFileSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { defineConfig } from 'vitepress';

// Keep the version menu in step with release bumps in the root package.json.
const repoRoot = resolve(dirname(fileURLToPath(import.meta.url)), '../../..');
const { version } = JSON.parse(readFileSync(join(repoRoot, 'package.json'), 'utf8')) as { version: string };

export default defineConfig({
  title: 'Viewport',
  description:
    'A Wayland compositor written in Rust whose entire shell is a web page, composited zero-copy alongside native Wayland and XWayland clients.',
  lang: 'en-US',
  cleanUrls: true,
  lastUpdated: true,

  head: [
    ['link', { rel: 'icon', type: 'image/svg+xml', href: '/img/logo.svg' }],
    ['meta', { property: 'og:type', content: 'website' }],
    ['meta', { property: 'og:title', content: 'Viewport — Wayland Compositor with a Web Shell' }],
    [
      'meta',
      {
        property: 'og:description',
        content:
          'A Wayland compositor written in Rust whose entire shell is a web page, composited zero-copy alongside native Wayland and XWayland clients.',
      },
    ],
    ['meta', { property: 'og:url', content: 'https://viewport.codebam.ca' }],
    ['meta', { property: 'og:image', content: 'https://viewport.codebam.ca/img/mockup.webp' }],
    ['meta', { name: 'twitter:card', content: 'summary_large_image' }],
  ],

  sitemap: {
    hostname: 'https://viewport.codebam.ca',
  },

  themeConfig: {
    logo: '/img/logo.svg',
    siteTitle: 'Viewport',

    search: {
      provider: 'local',
    },

    nav: [
      { text: 'Guide', link: '/getting-started' },
      { text: 'Configuration', link: '/docs/configuration' },
      { text: 'Extensions', link: '/docs/shell-extensions' },
      { text: 'IPC', link: '/docs/ipc' },
      { text: 'Benchmarks', link: '/docs/benchmarks' },
      {
        text: `v${version}`,
        items: [
          { text: 'Stability', link: '/docs/stability' },
          { text: 'Roadmap', link: '/docs/roadmap' },
          { text: 'Changelog', link: 'https://github.com/codebam/viewport/blob/main/CHANGELOG.md' },
          { text: 'viewport-vulkan', link: 'https://github.com/codebam/viewport-vulkan' },
        ],
      },
    ],

    sidebar: [
      {
        text: 'Guide',
        items: [
          { text: 'Getting Started', link: '/getting-started' },
          { text: 'Why a Web Shell', link: '/docs/why-web-shell' },
          { text: 'Configuration & Keybindings', link: '/docs/configuration' },
          { text: 'Shell Backends', link: '/docs/shell-backends' },
          { text: 'Protocols & Hardware', link: '/docs/protocols' },
          { text: 'Benchmarks', link: '/docs/benchmarks' },
        ],
      },
      {
        text: 'Layouts & Shells',
        items: [
          { text: 'Reference Desktop Shell', link: '/docs/shell' },
          { text: 'Solar Layout', link: '/docs/solar' },
          { text: 'Matrix Layout', link: '/docs/matrix' },
          { text: 'Canvas Layout', link: '/docs/canvas' },
          { text: 'Kiosk Example', link: '/docs/kiosk' },
        ],
      },
      {
        text: 'Extensions',
        items: [
          { text: 'Shell Extensions & Hot-Reload', link: '/docs/shell-extensions' },
          { text: 'Layout Extensions', link: '/docs/layout-extension' },
          { text: 'Custom Bar Widgets', link: '/docs/custom-widgets' },
          { text: 'Wallpaper Extensions', link: '/docs/wallpaper-extension' },
          { text: 'Notification Extensions', link: '/docs/notification-extension' },
        ],
      },
      {
        text: 'IPC & Internals',
        items: [
          { text: 'IPC & Writing a Shell', link: '/docs/ipc' },
          { text: 'Control-Socket Coverage', link: '/docs/ipc-coverage' },
          { text: 'Debugging', link: '/docs/debugging' },
          { text: 'Rotating an Output', link: '/docs/ROTATION' },
          { text: 'Rust Rewrite & Architecture', link: '/docs/RUST-REWRITE' },
        ],
      },
      {
        text: 'Project',
        items: [
          { text: 'Stability', link: '/docs/stability' },
          { text: 'Roadmap', link: '/docs/roadmap' },
          { text: 'Roadmap history', link: '/docs/roadmap-history' },
          { text: 'Glossary', link: '/docs/glossary' },
          {
            text: 'Audits',
            collapsed: true,
            items: [
              { text: 'Audit — 2026-12-19', link: '/docs/audit-2026-12-19' },
              { text: 'Audit — 2026-11-25', link: '/docs/audit-2026-11-25' },
              { text: 'Audit — 2026-11-24', link: '/docs/audit-2026-11-24' },
              { text: 'Audit — 2026-11-13', link: '/docs/audit-2026-11-13' },
            ],
          },
        ],
      },
    ],

    socialLinks: [{ icon: 'github', link: 'https://github.com/codebam/viewport' }],

    editLink: {
      pattern: 'https://github.com/codebam/viewport/edit/main/:path',
      text: 'View source on GitHub',
    },

    outline: {
      level: [2, 3],
    },

    footer: {
      message: 'Compositor licensed under GPL-3.0-or-later · Protocol, shell, bridges and renderer licensed under MIT.',
      copyright: 'Viewport · viewport.codebam.ca',
    },
  },
});
