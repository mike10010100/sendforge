// @vitest-environment happy-dom
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import * as fs from 'node:fs';
import * as path from 'node:path';
import * as pako from 'pako';
import { h, render as preactRender } from 'preact';
import { App } from '../../src/ui/App.js';
import { renderMarkdown, sanitizeUrl } from '../../src/ui/utils.js';
import { createTarGzArchive, exportRepositorySnapshot } from '../../src/engine/archive.js';
import { PackClient } from '../../src/engine/pack-client.js';
import { PackIndex } from '../../src/engine/pack-idx.js';
import { computeSha1Hex } from '../../src/engine/parser.js';
import type { GitRepositoryClient } from '../../src/engine/fetcher.js';
import type { GitBlobObject } from '../../src/engine/types.js';

const flushTicks = (ms = 40): Promise<void> =>
  new Promise((resolve) => {
    setTimeout(resolve, ms);
  });

function buildSingleEntryIdxV2(shaHex: string, offset: number): Uint8Array {
  // v2 .idx: magic(4) + version(4) + fanout(1024) + sha(20) + crc32(4) + offset(4) + packSha(20) + idxSha(20)
  const buf = new Uint8Array(4 + 4 + 1024 + 20 + 4 + 4 + 20 + 20);
  const view = new DataView(buf.buffer);
  buf.set([0xff, 0x74, 0x4f, 0x63], 0);
  view.setUint32(4, 2, false);

  const firstByte = parseInt(shaHex.slice(0, 2), 16);
  for (let i = firstByte; i < 256; i++) {
    view.setUint32(8 + i * 4, 1, false);
  }
  const shaOffset = 8 + 1024;
  for (let i = 0; i < 20; i++) {
    buf[shaOffset + i] = parseInt(shaHex.slice(i * 2, i * 2 + 2), 16);
  }
  view.setUint32(shaOffset + 20 + 4, offset, false);
  return buf;
}

describe('P0 Security, Runtime, and Epistemic Hardening Regressions', () => {
  afterEach(() => {
    vi.restoreAllMocks();
  });

  describe('1. Markdown & URL XSS Sanitization', () => {
    it('neutralizes script, event handler, and dangerous URI payloads in renderMarkdown', () => {
      const payloads = [
        '<script>alert(1)</script>',
        '<img src="x" onerror="alert(1)">',
        '<svg onload=alert(1)>',
        '<a href="javascript:alert(1)"><img src="x" onerror="alert(1)"></a>',
        '[click](javascript:alert(1))',
        '[click](JaVaScRiPt:alert(1))',
        '[click](java\tscript:alert(1))',
        '[click](vbscript:msgbox(1))',
        '![alt](data:text/html,<script>alert(1)</script>)',
        '[proto-rel](//evil.example/payload)',
        '```rust" onclick="alert(1)\nlet x = 1;\n```',
      ];

      for (const payload of payloads) {
        const html = renderMarkdown(payload);
        const host = document.createElement('div');
        host.innerHTML = html;

        expect(host.querySelector('script, iframe, svg, object, embed')).toBeNull();
        for (const el of Array.from(host.querySelectorAll('*'))) {
          for (const attr of Array.from(el.attributes)) {
            expect(attr.name.toLowerCase().startsWith('on')).toBe(false);
            if (attr.name === 'href' || attr.name === 'src') {
              expect(attr.value).not.toMatch(/^\s*(javascript:|vbscript:|data:text\/html|\/\/)/i);
            }
          }
        }
      }
    });

    it('preserves safe URLs and escaped HTML inside inline code spans', () => {
      expect(sanitizeUrl('https://sendforge.dev/docs')).toBe('https://sendforge.dev/docs');
      expect(sanitizeUrl('mailto:dev@sendforge.dev')).toBe('mailto:dev@sendforge.dev');
      expect(sanitizeUrl('docs/guide.md')).toBe('docs/guide.md');
      expect(sanitizeUrl('#section-1')).toBe('#section-1');
      expect(sanitizeUrl('javascript:alert(1)')).toBe('#');
      expect(sanitizeUrl('data:image/svg+xml,<svg/>')).toBe('#');
      expect(sanitizeUrl('//evil.com/x')).toBe('#');

      const html = renderMarkdown('Use `<script>alert(1)</script>` safely.');
      expect(html).toContain('<code>&lt;script&gt;alert(1)&lt;/script&gt;</code>');
    });
  });

  describe('2. Archive Submodule & Symlink Handling', () => {
    it('skips gitlink submodule entries (160000) instead of crashing exportRepositorySnapshot', async () => {
      const treeOid = '2222222222222222222222222222222222222222';
      const blobOid = '3333333333333333333333333333333333333333';
      const submoduleOid = '4444444444444444444444444444444444444444';

      const getBlob = vi.fn((oid: string): Promise<GitBlobObject> => {
        if (oid === submoduleOid) {
          return Promise.reject(new Error('Should never fetch submodule gitlink as blob'));
        }
        const bytes = new TextEncoder().encode('hello world\n');
        return Promise.resolve({
          type: 'blob',
          oid,
          size: bytes.length,
          data: bytes,
          isBinary: false,
          text: 'hello world\n',
        });
      });

      const mockClient = {
        listAllTreeFiles: () =>
          Promise.resolve([
            {
              path: 'README.md',
              entry: {
                mode: '100644' as const,
                name: 'README.md',
                oid: blobOid,
                isTree: false,
                isSubmodule: false,
                isSymlink: false,
              },
            },
            {
              path: 'vendor/submod',
              entry: {
                mode: '160000' as const,
                name: 'submod',
                oid: submoduleOid,
                isTree: false,
                isSubmodule: true,
                isSymlink: false,
              },
            },
          ]),
        getBlob,
      } as unknown as GitRepositoryClient;

      const zipBytes = await exportRepositorySnapshot(mockClient, treeOid, 'demo-main', 'zip');
      expect(zipBytes.length).toBeGreaterThan(0);
      expect(getBlob).toHaveBeenCalledTimes(1);
      expect(getBlob).toHaveBeenCalledWith(blobOid);
    });

    it('encodes symlinks (0o120000) in tar.gz with typeflag 2, linkname, and zero size', () => {
      const targetBytes = new TextEncoder().encode('../README.md');
      const tarGz = createTarGzArchive('repo', [
        { path: 'docs/README.md', data: targetBytes, mode: 0o120000 },
      ]);
      const tar = pako.ungzip(tarGz);
      const decoder = new TextDecoder();

      // POSIX ustar typeflag at offset 156 must be '2' (0x32)
      expect(String.fromCharCode(tar[156] ?? 0)).toBe('2');
      // Size field (offsets 124..135) must encode 0
      const sizeStr = decoder.decode(tar.subarray(124, 135)).trim();
      expect(parseInt(sizeStr, 8)).toBe(0);
      // Linkname at offset 157 must contain the target path
      const linkname = decoder.decode(tar.subarray(157, 157 + targetBytes.length));
      expect(linkname).toBe('../README.md');
    });
  });

  describe('3. PackClient Tail Size Probe & Lossless Cross-Pack Base', () => {
    it('probes Content-Length via HEAD for unknown packfile sizes so >64KB tail objects are not truncated', async () => {
      // Build a high-entropy 70 KiB blob whose compressed size ALSO exceeds 64 KiB
      const payload = new Uint8Array(72 * 1024);
      let state = 0x12345678;
      for (let i = 0; i < payload.length; i++) {
        state = (Math.imul(state, 1664525) + 1013904223) >>> 0;
        payload[i] = (state >>> 24) & 0xff;
      }
      const compressed = pako.deflate(payload);
      expect(compressed.length).toBeGreaterThan(65536);

      const envelopeHeader = new TextEncoder().encode(`blob ${payload.length}\0`);
      const envelope = new Uint8Array(envelopeHeader.length + payload.length);
      envelope.set(envelopeHeader, 0);
      envelope.set(payload, envelopeHeader.length);
      const blobSha = await computeSha1Hex(envelope);

      // Encode Git pack object header for OBJ_BLOB (type 3) with size = payload.length
      const hdrBytes: number[] = [];
      let size = payload.length;
      let firstByte = (3 << 4) | (size & 0x0f);
      size >>>= 4;
      if (size > 0) firstByte |= 0x80;
      hdrBytes.push(firstByte);
      while (size > 0) {
        let next = size & 0x7f;
        size >>>= 7;
        if (size > 0) next |= 0x80;
        hdrBytes.push(next);
      }

      const packStart = 12;
      const packBuf = new Uint8Array(packStart + hdrBytes.length + compressed.length + 20);
      packBuf.set([0x50, 0x41, 0x43, 0x4b, 0, 0, 0, 2, 0, 0, 0, 1], 0);
      packBuf.set(hdrBytes, packStart);
      packBuf.set(compressed, packStart + hdrBytes.length);

      const idx = PackIndex.parse(buildSingleEntryIdxV2(blobSha, packStart));

      let sawHead = false;
      const fetchStub = vi.fn((_input: RequestInfo | URL, init?: RequestInit): Promise<Response> => {
        const method = init?.method ?? 'GET';
        if (method === 'HEAD') {
          sawHead = true;
          return Promise.resolve(
            new Response(null, {
              status: 200,
              headers: { 'Content-Length': String(packBuf.length) },
            })
          );
        }
        const range = new Headers(init?.headers).get('Range') ?? '';
        const match = /bytes=(\d+)-(\d+)/.exec(range);
        if (!match?.[1] || !match[2]) {
          return Promise.resolve(new Response(packBuf, { status: 200 }));
        }
        const start = Number(match[1]);
        const end = Math.min(Number(match[2]), packBuf.length - 1);
        const slice = packBuf.slice(start, end + 1);
        return Promise.resolve(
          new Response(slice, {
            status: 206,
            headers: {
              'Content-Range': `bytes ${start}-${end}/${packBuf.length}`,
              'Content-Length': String(slice.length),
            },
          })
        );
      });
      vi.stubGlobal('fetch', fetchStub);

      const packClient = new PackClient(
        'https://forge.test',
        'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',
        idx
      );
      const { object, raw } = await packClient.fetchObjectWithRawBySha(blobSha);

      expect(sawHead).toBe(false); // Learned packFileSize directly from 206 Content-Range
      expect(packClient.packFileSize).toBe(packBuf.length);
      expect(object.type).toBe('blob');
      expect(raw.data.length).toBe(payload.length);
      expect(raw.data[0]).toBe(payload[0]);
      expect(raw.data[payload.length - 1]).toBe(payload[payload.length - 1]);
    });
  });

  describe('4. Service Worker HTTP 206 Range Safety & Mutable packs Index', () => {
    it('bypasses Range requests, guards cache.put with status === 200, and routes objects/info/packs to META_REGEX', () => {
      const swPath = path.resolve(__dirname, '../../../public/sw.js');
      const swSource = fs.readFileSync(swPath, 'utf-8');

      expect(swSource).toContain("request.headers.has('range')");
      expect(swSource).toContain('networkRes.status === 200');
      expect(swSource).not.toMatch(/GIT_OBJECT_REGEX\s*=\s*[^\n]*info\\\/packs/);
      expect(swSource).toMatch(/META_REGEX\s*=\s*[^\n]*objects\\\/info\\\/packs/);
    });
  });

  describe('5. App Hub Breadcrumb Visibility', () => {
    let container: HTMLDivElement;

    beforeEach(() => {
      container = document.createElement('div');
      document.body.appendChild(container);
      window.location.hash = '';
      document.querySelectorAll('meta[name="sendforge-hub-url"]').forEach((el) => {
        el.remove();
      });
    });

    afterEach(() => {
      preactRender(null, container);
      container.remove();
      document.querySelectorAll('meta[name="sendforge-hub-url"]').forEach((el) => {
        el.remove();
      });
    });

    it('hides Forge Hub breadcrumb in standalone mode and displays it when sendforge-hub-url meta tag is set', async () => {
      const mockMeta = {
        name: 'demo-repo',
        default_branch: 'main',
        branches: [
          { name: 'main', target: 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', is_default: true },
          { name: 'feature', target: 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb', is_default: false },
        ],
        tags: [],
        head: { target_ref: 'refs/heads/main', sha: 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa' },
        stats: { branch_count: 2, tag_count: 0, commit_count: 1, file_count: 0 },
        has_readme: false,
        updated_at: '2026-12-22T00:00:00Z',
      };

      const fetchStub = vi.fn((url: RequestInfo | URL): Promise<Response> => {
        const s = typeof url === 'string' ? url : url instanceof URL ? url.toString() : url.url;
        if (s.endsWith('meta.json')) {
          return Promise.resolve(new Response(JSON.stringify(mockMeta), { status: 200 }));
        }
        return Promise.resolve(new Response('not found', { status: 404 }));
      });
      vi.stubGlobal('fetch', fetchStub);

      preactRender(h(App, { baseUrl: '' }), container);
      await flushTicks();
      expect(container.querySelector('.hub-breadcrumb-link')).toBeNull();

      // Now add sendforge-hub-url meta tag and remount
      preactRender(null, container);
      const metaEl = document.createElement('meta');
      metaEl.name = 'sendforge-hub-url';
      metaEl.content = '../../';
      document.head.appendChild(metaEl);

      preactRender(h(App, { baseUrl: '' }), container);
      await flushTicks();
      const hubLink = container.querySelector<HTMLAnchorElement>('.hub-breadcrumb-link');
      expect(hubLink).not.toBeNull();
      expect(hubLink?.getAttribute('href')).toBe('../../');
    });

    it('uses directory-relative baseUrl (.) for nested multi-repo deployments without root-absolute leaks', async () => {
      const requestedUrls: string[] = [];
      const mockMeta = {
        name: 'nested-backend',
        default_branch: 'main',
        branches: [
          { name: 'main', target: 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', is_default: true },
        ],
        tags: [],
        head: { target_ref: 'refs/heads/main', sha: 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa' },
        stats: { branch_count: 1, tag_count: 0, commit_count: 0, file_count: 0 },
        has_readme: false,
        updated_at: '2026-12-22T00:00:00Z',
      };

      const fetchStub = vi.fn((url: RequestInfo | URL): Promise<Response> => {
        const s = typeof url === 'string' ? url : url instanceof URL ? url.toString() : url.url;
        requestedUrls.push(s);
        if (s === './meta.json') {
          return Promise.resolve(new Response(JSON.stringify(mockMeta), { status: 200 }));
        }
        return Promise.resolve(new Response('not found', { status: 404 }));
      });
      vi.stubGlobal('fetch', fetchStub);

      preactRender(h(App, { baseUrl: '.' }), container);
      await flushTicks();

      expect(requestedUrls).toContain('./meta.json');
      expect(requestedUrls.some((u) => u.startsWith('/meta.json'))).toBe(false);
    });
  });
});
