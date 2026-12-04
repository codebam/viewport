#!/usr/bin/env node
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const siteRoot = path.resolve(__dirname, '..');
const repoRoot = path.resolve(siteRoot, '..');

const docsSrc = path.join(repoRoot, 'docs');
const docsDest = path.join(siteRoot, 'src', 'docs');
const imgSrc = path.join(docsSrc, 'img');
const imgDest = path.join(siteRoot, 'src', 'public', 'img');

const GITHUB_BLOB = 'https://github.com/codebam/viewport/blob/main';

function ensureDir(dir) {
  fs.mkdirSync(dir, { recursive: true });
}

function cleanDir(dir) {
  fs.rmSync(dir, { recursive: true, force: true });
  fs.mkdirSync(dir, { recursive: true });
}

/**
 * Rewrite relative markdown links outside fenced code blocks so docs/*.md
 * stay unmodified in the repo while resolving cleanly in VitePress.
 */
function rewriteMarkdown(content, sourceRelDir) {
  const lines = content.split('\n');
  let inFence = false;
  let fenceChar = '';
  let fenceLen = 0;

  const out = lines.map((line) => {
    const fenceMatch = line.match(/^\s*(`{3,}|~{3,})/);
    if (fenceMatch) {
      const marker = fenceMatch[1];
      if (!inFence) {
        inFence = true;
        fenceChar = marker[0];
        fenceLen = marker.length;
      } else if (marker[0] === fenceChar && marker.length >= fenceLen && /^\s*(`+|~+)\s*$/.test(line)) {
        inFence = false;
      }
      return line;
    }
    if (inFence) return line;

    // Rewrite markdown links: [text](target)
    return line.replace(/(!?\[[^\]]*\]\()([^)\s]+)([^)]*\))/g, (full, prefix, target, suffix) => {
      if (/^(https?:|mailto:|#|\/)/.test(target)) {
        return full;
      }

      const [rawPath, hashPart] = target.split('#');
      const hash = hashPart ? `#${hashPart}` : '';

      // Resolve relative to repo root (handle docs/roadmap.md linking to docs/foo.md)
      const normalizedRaw =
        sourceRelDir === 'docs' && rawPath.startsWith('docs/')
          ? rawPath.slice('docs/'.length)
          : rawPath;
      const resolved = path.posix.normalize(path.posix.join(sourceRelDir, normalizedRaw));

      if (resolved === 'README.md') {
        return `${prefix}/${hash}${suffix}`;
      }
      if (resolved === 'data/shell/shell.md') {
        return `${prefix}/docs/shell${hash}${suffix}`;
      }
      if (resolved === 'examples/kiosk/README.md') {
        return `${prefix}/docs/kiosk${hash}${suffix}`;
      }
      if (resolved.startsWith('docs/img/')) {
        return `${prefix}/${resolved.slice('docs/'.length)}${suffix}`;
      }
      if (resolved.startsWith('docs/') && resolved.endsWith('.md')) {
        const slug = resolved.slice('docs/'.length, -'.md'.length);
        return `${prefix}/docs/${slug}${hash}${suffix}`;
      }

      // Any other repo file (examples, crates, CHANGELOG.md, etc.) -> GitHub
      if (resolved.startsWith('..') || !resolved.startsWith('docs/')) {
        return `${prefix}${GITHUB_BLOB}/${resolved}${hash}${suffix}`;
      }

      return full;
    });
  });

  return out.join('\n');
}

// 1. Sync docs/*.md
cleanDir(docsDest);
for (const entry of fs.readdirSync(docsSrc, { withFileTypes: true })) {
  if (!entry.isFile() || !entry.name.endsWith('.md')) continue;
  const raw = fs.readFileSync(path.join(docsSrc, entry.name), 'utf8');
  const rewritten = rewriteMarkdown(raw, 'docs');
  fs.writeFileSync(path.join(docsDest, entry.name), rewritten, 'utf8');
}

// 2. Sync data/shell/shell.md and examples/kiosk/README.md
const extraDocs = [
  { src: 'data/shell/shell.md', dest: 'shell.md', relDir: 'data/shell' },
  { src: 'examples/kiosk/README.md', dest: 'kiosk.md', relDir: 'examples/kiosk' },
];
for (const item of extraDocs) {
  const fullSrc = path.join(repoRoot, item.src);
  if (fs.existsSync(fullSrc)) {
    const raw = fs.readFileSync(fullSrc, 'utf8');
    const rewritten = rewriteMarkdown(raw, item.relDir);
    fs.writeFileSync(path.join(docsDest, item.dest), rewritten, 'utf8');
  }
}

// 3. Sync docs/img/* -> site/src/public/img/*
cleanDir(imgDest);
if (fs.existsSync(imgSrc)) {
  for (const entry of fs.readdirSync(imgSrc, { withFileTypes: true })) {
    if (!entry.isFile()) continue;
    fs.copyFileSync(path.join(imgSrc, entry.name), path.join(imgDest, entry.name));
  }
}

console.log(`Synced docs to ${path.relative(repoRoot, docsDest)}`);
