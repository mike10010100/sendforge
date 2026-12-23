/**
 * Storage backends, authentication, rate-limiting, Git blob synthesis (with real zlib compression),
 * and inbox queue helpers for the Sendforge Opt-In Edge Write Inbox & Read Overlay.
 */

import * as pako from 'pako';
import type {
  EdgeEnv,
  InboxExportBundle,
  InboxItem,
  IssueRecord,
  KVNamespaceLike,
  PullRequestRecord,
  R2BucketLike,
} from './types.js';

/**
 * Computes standard SHA-1 hash of a byte array and formats as a 40-character lowercase hex string.
 */
export async function computeSha1(data: Uint8Array): Promise<string> {
  try {
    const copy = new Uint8Array(data.length);
    copy.set(data);
    const hashBuffer = await crypto.subtle.digest('SHA-1', copy);
    const hashBytes = new Uint8Array(hashBuffer);
    let hex = '';
    for (const b of hashBytes) {
      hex += b.toString(16).padStart(2, '0');
    }
    return hex;
  } catch {
    try {
      const nodeCrypto = await import('node:crypto');
      return nodeCrypto.createHash('sha1').update(data).digest('hex').toLowerCase();
    } catch {
      throw new Error('No cryptographic SHA-1 provider available in current runtime environment.');
    }
  }
}

export interface SynthesizedGitBlob {
  readonly oid: string;
  /** Uncompressed Git loose object envelope (`blob <size>\0<content>`). */
  readonly rawBlob: Uint8Array;
  /** Canonical zlib-compressed loose Git object bytes readable by `git` and Rust `ZlibDecoder`. */
  readonly compressedBlob: Uint8Array;
  readonly contentBytes: Uint8Array;
  readonly size: number;
}

/**
 * Synthesizes a standard Git loose blob object (`blob <size>\0<content>`),
 * computes its canonical 40-character SHA-1 OID, and produces zlib-compressed loose object bytes.
 */
export async function synthesizeGitBlob(
  content: string | Uint8Array
): Promise<SynthesizedGitBlob> {
  const contentBytes = typeof content === 'string'
    ? new TextEncoder().encode(content)
    : content;

  const header = new TextEncoder().encode(`blob ${contentBytes.length}\0`);
  const rawBlob = new Uint8Array(header.length + contentBytes.length);
  rawBlob.set(header, 0);
  rawBlob.set(contentBytes, header.length);

  const oid = await computeSha1(rawBlob);
  const compressedBlob = pako.deflate(rawBlob);

  return {
    oid,
    rawBlob,
    compressedBlob,
    contentBytes,
    size: contentBytes.length,
  };
}

/**
 * Checks for path traversal attempts (e.g. `..`, null bytes, leading slashes).
 */
export function isPathTraversal(path: string): boolean {
  if (path.includes('\0')) return true;
  if (path.includes('..')) return true;
  if (/%2e%2e/i.test(path)) return true;
  if (path.startsWith('/') || path.startsWith('\\')) return true;
  return false;
}

/**
 * Sanitizes an issue or PR identifier matching Sendforge conventions (`[a-zA-Z0-9._-]`).
 */
export function sanitizeId(
  id: string | number | undefined,
  fallback = '1'
): string {
  if (id === undefined) {
    return fallback;
  }
  const raw = String(id).trim();
  const stripped = raw.replace(/\.\./g, '').replace(/[/\\]/g, '');
  const sanitized = stripped.replace(/[^a-zA-Z0-9._-]/g, '_').slice(0, 64);
  return sanitized.length > 0 ? sanitized : fallback;
}

/**
 * Validates a repository identifier (e.g. `owner/repo` or `repo-name`).
 */
export function validateRepoName(repo: string | undefined): {
  readonly valid: boolean;
  readonly normalized: string;
  readonly error?: string;
} {
  if (!repo || repo.trim().length === 0) {
    return { valid: true, normalized: '' };
  }
  const trimmed = repo.trim();

  if (isPathTraversal(trimmed)) {
    return { valid: false, normalized: '', error: 'Malicious path traversal detected in repository name' };
  }

  const segments = trimmed.split('/');
  if (segments.length > 3) {
    return { valid: false, normalized: '', error: 'Repository path exceeds maximum segment depth' };
  }

  for (const seg of segments) {
    if (!seg || seg === '.' || seg === '..' || !/^[a-zA-Z0-9._-]+$/.test(seg)) {
      return { valid: false, normalized: '', error: `Invalid repository path segment: "${seg}"` };
    }
  }

  return { valid: true, normalized: trimmed.replace(/^\/+|\/+$/g, '') };
}

/**
 * Validates a Git reference name (e.g. `refs/issues/1`, `refs/pull/42/head`).
 */
export function validateRefName(ref: string): {
  readonly valid: boolean;
  readonly normalized: string;
  readonly error?: string;
} {
  const trimmed = ref.trim();
  if (!trimmed.startsWith('refs/')) {
    return { valid: false, normalized: '', error: 'Git reference must begin with "refs/"' };
  }
  if (isPathTraversal(trimmed)) {
    return { valid: false, normalized: '', error: 'Malicious path traversal in Git reference' };
  }
  for (let i = 0; i < trimmed.length; i++) {
    const code = trimmed.charCodeAt(i);
    if (code < 32 || code === 127) {
      return { valid: false, normalized: '', error: `Invalid Git reference name: "${trimmed}"` };
    }
  }
  if (
    trimmed.includes('//') ||
    trimmed.includes('..') ||
    trimmed.endsWith('/') ||
    trimmed.endsWith('.lock') ||
    /[ ~^:?*[@\\]/.test(trimmed)
  ) {
    return { valid: false, normalized: '', error: `Invalid Git reference name: "${trimmed}"` };
  }
  return { valid: true, normalized: trimmed };
}

/**
 * Constant-time string comparison to avoid timing side channels on bearer tokens.
 */
export function constantTimeEqual(a: string, b: string): boolean {
  const aBytes = new TextEncoder().encode(a);
  const bBytes = new TextEncoder().encode(b);
  const maxLen = Math.max(aBytes.length, bBytes.length);
  let diff = aBytes.length ^ bBytes.length;
  for (let i = 0; i < maxLen; i++) {
    diff |= (aBytes[i] ?? 0) ^ (bBytes[i] ?? 0);
  }
  return diff === 0;
}

/**
 * Builds CORS headers respecting `SENDFORGE_ALLOWED_ORIGINS` if configured.
 */
export function buildCorsHeaders(
  request: Request | undefined,
  env: EdgeEnv | undefined,
  allowMethods: string
): Record<string, string> {
  let allowOrigin = '*';
  const configured = env?.SENDFORGE_ALLOWED_ORIGINS?.trim();
  if (configured) {
    const allowed = configured
      .split(',')
      .map((s) => s.trim())
      .filter((s) => s.length > 0);
    const reqOrigin = request?.headers.get('Origin')?.trim() ?? '';
    if (reqOrigin && allowed.includes(reqOrigin)) {
      allowOrigin = reqOrigin;
    } else if (allowed[0]) {
      allowOrigin = allowed[0];
    }
  }

  return {
    'Access-Control-Allow-Origin': allowOrigin,
    'Access-Control-Allow-Methods': allowMethods,
    'Access-Control-Allow-Headers': 'Content-Type, Authorization',
    ...(configured ? { Vary: 'Origin' } : {}),
  };
}

export interface AuthCheckResult {
  readonly ok: boolean;
  readonly status?: 401 | 503;
  readonly error?: string;
}

function extractBearerToken(request: Request): string | null {
  const header = request.headers.get('Authorization')?.trim();
  if (!header) return null;
  const match = /^Bearer\s+(.+)$/i.exec(header);
  return match?.[1]?.trim() ?? null;
}

/**
 * Verifies authentication for Edge Write Inbox mutations (default-closed unless explicitly opted in).
 */
export async function verifyWriteAuth(
  request: Request,
  env: EdgeEnv | undefined,
  turnstileToken?: string,
  allowImplicitTestMode = false,
  fetchFn: typeof fetch = globalThis.fetch
): Promise<AuthCheckResult> {
  const expectedToken = env?.SENDFORGE_WRITE_TOKEN?.trim();
  const turnstileSecret = env?.TURNSTILE_SECRET_KEY?.trim();
  const allowUnauth = env?.SENDFORGE_ALLOW_UNAUTHENTICATED_WRITES === 'true';

  if (expectedToken && expectedToken.length > 0) {
    const provided = extractBearerToken(request);
    if (!provided || !constantTimeEqual(provided, expectedToken)) {
      return {
        ok: false,
        status: 401,
        error: 'Unauthorized: valid Authorization Bearer token is required.',
      };
    }
    return { ok: true };
  }

  if (turnstileSecret && turnstileSecret.length > 0) {
    const cleanTurnstile = turnstileToken?.trim() ?? '';
    if (!cleanTurnstile) {
      return {
        ok: false,
        status: 401,
        error: 'Unauthorized: Cloudflare Turnstile verification token is required.',
      };
    }
    try {
      const form = new URLSearchParams();
      form.set('secret', turnstileSecret);
      form.set('response', cleanTurnstile);
      const clientIp = request.headers.get('CF-Connecting-IP');
      if (clientIp) {
        form.set('remoteip', clientIp);
      }
      const verifyRes = await fetchFn('https://challenges.cloudflare.com/turnstile/v0/siteverify', {
        method: 'POST',
        headers: { 'Content-Type': 'application/x-www-form-urlencoded' },
        body: form.toString(),
      });
      const verifyJson = (await verifyRes.json()) as { readonly success?: boolean };
      if (!verifyJson.success) {
        return {
          ok: false,
          status: 401,
          error: 'Unauthorized: Turnstile verification failed.',
        };
      }
      return { ok: true };
    } catch {
      return {
        ok: false,
        status: 503,
        error: 'Turnstile verification service unavailable.',
      };
    }
  }

  if (allowUnauth || allowImplicitTestMode) {
    return { ok: true };
  }

  return {
    ok: false,
    status: 503,
    error:
      'Edge Write Inbox is disabled: configure SENDFORGE_WRITE_TOKEN, TURNSTILE_SECRET_KEY, or SENDFORGE_ALLOW_UNAUTHENTICATED_WRITES=true.',
  };
}

/**
 * Verifies strict maintainer bearer token authentication for `/api/inbox/export`.
 */
export function verifyAdminToken(request: Request, env: EdgeEnv | undefined): AuthCheckResult {
  const expectedToken = env?.SENDFORGE_WRITE_TOKEN?.trim();
  if (!expectedToken) {
    return {
      ok: false,
      status: 503,
      error: 'Inbox export requires SENDFORGE_WRITE_TOKEN to be configured.',
    };
  }
  const provided = extractBearerToken(request);
  if (!provided || !constantTimeEqual(provided, expectedToken)) {
    return {
      ok: false,
      status: 401,
      error: 'Unauthorized: valid maintainer Bearer token is required.',
    };
  }
  return { ok: true };
}

/**
 * Fixed-window per-minute client rate limiter backed by persistent Edge storage.
 */
export async function checkRateLimit(
  storage: StorageBackend,
  request: Request,
  env: EdgeEnv | undefined
): Promise<{ readonly allowed: boolean; readonly retryAfterSeconds?: number }> {
  const limitRaw = env?.SENDFORGE_RATE_LIMIT_PER_MIN?.trim();
  if (!limitRaw) {
    return { allowed: true };
  }
  const maxPerMin = parseInt(limitRaw, 10);
  if (!Number.isFinite(maxPerMin) || maxPerMin <= 0) {
    return { allowed: true };
  }

  const clientId =
    request.headers.get('CF-Connecting-IP')?.trim() ??
    request.headers.get('X-Forwarded-For')?.split(',')[0]?.trim() ??
    'anonymous';
  const safeClient = clientId.replace(/[^a-zA-Z0-9._:-]/g, '_').slice(0, 64);
  const minuteBucket = Math.floor(Date.now() / 60000);
  const key = `ratelimit/${String(minuteBucket)}/${safeClient}`;

  const currentRaw = await storage.getText(key);
  const current = currentRaw ? parseInt(currentRaw, 10) || 0 : 0;
  if (current >= maxPerMin) {
    return { allowed: false, retryAfterSeconds: 60 };
  }

  await storage.put(key, String(current + 1), 'text/plain');
  return { allowed: true };
}

/**
 * Universal storage backend abstraction interface.
 */
export interface StorageBackend {
  put(key: string, data: Uint8Array | string, contentType?: string): Promise<void>;
  get(key: string): Promise<Uint8Array | null>;
  getText(key: string): Promise<string | null>;
  getJson<T>(key: string): Promise<T | null>;
  list(prefix?: string): Promise<readonly string[]>;
  delete(key: string): Promise<void>;
}

/**
 * In-memory storage backend for local testing and unit tests.
 */
export class MemoryStorageBackend implements StorageBackend {
  private readonly store = new Map<string, { data: Uint8Array; contentType?: string | undefined }>();

  public put(key: string, data: Uint8Array | string, contentType?: string): Promise<void> {
    const bytes = typeof data === 'string' ? new TextEncoder().encode(data) : data;
    const item: { data: Uint8Array; contentType?: string | undefined } = { data: bytes };
    if (contentType !== undefined) {
      item.contentType = contentType;
    }
    this.store.set(key, item);
    return Promise.resolve();
  }

  public get(key: string): Promise<Uint8Array | null> {
    const entry = this.store.get(key);
    return Promise.resolve(entry ? entry.data : null);
  }

  public getText(key: string): Promise<string | null> {
    const entry = this.store.get(key);
    return Promise.resolve(entry ? new TextDecoder('utf-8').decode(entry.data) : null);
  }

  public getJson<T>(key: string): Promise<T | null> {
    const entry = this.store.get(key);
    if (!entry) return Promise.resolve(null);
    try {
      const text = new TextDecoder('utf-8').decode(entry.data);
      return Promise.resolve(JSON.parse(text) as T);
    } catch {
      return Promise.resolve(null);
    }
  }

  public list(prefix?: string): Promise<readonly string[]> {
    const keys: string[] = [];
    for (const key of this.store.keys()) {
      if (!prefix || key.startsWith(prefix)) {
        keys.push(key);
      }
    }
    return Promise.resolve(keys);
  }

  public delete(key: string): Promise<void> {
    this.store.delete(key);
    return Promise.resolve();
  }

  public clear(): void {
    this.store.clear();
  }
}

/**
 * Cloudflare R2 bucket storage backend.
 */
export class R2StorageBackend implements StorageBackend {
  constructor(private readonly bucket: R2BucketLike) {}

  public async put(key: string, data: Uint8Array | string, contentType?: string): Promise<void> {
    const bytes = typeof data === 'string' ? new TextEncoder().encode(data) : data;
    await this.bucket.put(
      key,
      bytes,
      contentType ? { httpMetadata: { contentType } } : {}
    );
  }

  public async get(key: string): Promise<Uint8Array | null> {
    const obj = await this.bucket.get(key);
    if (!obj) return null;
    const arrayBuffer = await obj.arrayBuffer();
    return new Uint8Array(arrayBuffer);
  }

  public async getText(key: string): Promise<string | null> {
    const obj = await this.bucket.get(key);
    if (!obj) return null;
    return obj.text();
  }

  public async getJson<T>(key: string): Promise<T | null> {
    const obj = await this.bucket.get(key);
    if (!obj) return null;
    try {
      return await obj.json<T>();
    } catch {
      return null;
    }
  }

  public async list(prefix?: string): Promise<readonly string[]> {
    const result = await this.bucket.list(prefix ? { prefix } : undefined);
    return result.objects.map((o) => o.key);
  }

  public async delete(key: string): Promise<void> {
    await this.bucket.delete(key);
  }
}

/**
 * Cloudflare KV namespace storage backend.
 */
export class KVStorageBackend implements StorageBackend {
  constructor(private readonly kv: KVNamespaceLike) {}

  public async put(key: string, data: Uint8Array | string): Promise<void> {
    if (typeof data === 'string') {
      await this.kv.put(key, data);
    } else {
      const copy = new Uint8Array(data.length);
      copy.set(data);
      await this.kv.put(key, copy);
    }
  }

  public async get(key: string): Promise<Uint8Array | null> {
    const buffer = await this.kv.get(key, 'arrayBuffer');
    if (!buffer) return null;
    return new Uint8Array(buffer);
  }

  public async getText(key: string): Promise<string | null> {
    return this.kv.get(key, 'text');
  }

  public async getJson<T>(key: string): Promise<T | null> {
    return this.kv.get<T>(key, 'json');
  }

  public async list(prefix?: string): Promise<readonly string[]> {
    const result = await this.kv.list(prefix ? { prefix } : undefined);
    return result.keys.map((k) => k.name);
  }

  public async delete(key: string): Promise<void> {
    await this.kv.delete(key);
  }
}

/**
 * Resolves a real persistent storage backend (R2, KV, or explicit test override).
 * Returns `null` when no persistent storage binding is configured (fail-closed — never silently drops to RAM).
 */
export function resolvePersistentStorage(
  env?: EdgeEnv,
  customStorage?: StorageBackend
): StorageBackend | null {
  if (customStorage) {
    return customStorage;
  }
  if (env?.STORAGE_BUCKET) {
    return new R2StorageBackend(env.STORAGE_BUCKET);
  }
  if (env?.STORAGE_KV) {
    return new KVStorageBackend(env.STORAGE_KV);
  }
  return null;
}

/**
 * Factory creating a storage backend for programmatic/test callers.
 */
export function getStorageBackend(
  env?: EdgeEnv,
  customStorage?: StorageBackend
): StorageBackend {
  return resolvePersistentStorage(env, customStorage) ?? new MemoryStorageBackend();
}

function buildKey(repo: string, path: string): string {
  const cleanRepo = repo.replace(/^\/+|\/+$/g, '');
  const cleanPath = path.replace(/^\/+/, '');
  return cleanRepo ? `${cleanRepo}/${cleanPath}` : cleanPath;
}

function buildInboxPrefix(repo: string, subdir: string): string {
  const cleanRepo = repo.replace(/^\/+|\/+$/g, '');
  return cleanRepo ? `inbox/${cleanRepo}/${subdir}` : `inbox/_default/${subdir}`;
}

/**
 * Saves a canonical zlib-compressed Git loose blob object under:
 * `[repo/]objects/xx/xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx`
 */
export async function saveGitLooseBlob(
  storage: StorageBackend,
  repo: string,
  content: string | Uint8Array
): Promise<{
  readonly oid: string;
  readonly rawBlob: Uint8Array;
  readonly compressedBlob: Uint8Array;
  readonly storagePath: string;
}> {
  const { oid, rawBlob, compressedBlob } = await synthesizeGitBlob(content);
  const objectPath = `objects/${oid.slice(0, 2)}/${oid.slice(2)}`;
  const fullKey = buildKey(repo, objectPath);

  await storage.put(fullKey, compressedBlob, 'application/x-git-loose-object');

  return {
    oid,
    rawBlob,
    compressedBlob,
    storagePath: fullKey,
  };
}

/**
 * Writes or updates a Git reference pointing to an OID (format: `<oid>\n`).
 */
export async function updateGitRef(
  storage: StorageBackend,
  repo: string,
  refName: string,
  oid: string
): Promise<string> {
  const validation = validateRefName(refName);
  if (!validation.valid) {
    throw new Error(validation.error ?? `Invalid Git ref: ${refName}`);
  }
  const cleanOid = oid.trim().toLowerCase();
  if (!/^[0-9a-f]{40}$/.test(cleanOid)) {
    throw new Error(`Invalid Git OID: "${oid}"`);
  }

  const fullKey = buildKey(repo, validation.normalized);
  await storage.put(fullKey, `${cleanOid}\n`, 'text/plain');
  return fullKey;
}

/**
 * Reads a Git reference value (OID) from storage.
 */
export async function readGitRef(
  storage: StorageBackend,
  repo: string,
  refName: string
): Promise<string | null> {
  const validation = validateRefName(refName);
  if (!validation.valid) {
    return null;
  }
  const fullKey = buildKey(repo, validation.normalized);
  const text = await storage.getText(fullKey);
  return text ? text.trim() : null;
}

/**
 * Persists an immutable issue entry into the Edge Write Inbox and updates the read-overlay index.
 * Rejects duplicate IDs (`conflict: true`) so callers cannot overwrite existing submissions.
 */
export async function saveInboxIssue(
  storage: StorageBackend,
  repo: string,
  issue: IssueRecord,
  oid: string
): Promise<{ readonly conflict: boolean; readonly item?: InboxItem }> {
  const recordKey = buildInboxPrefix(repo, `issues/${issue.id}.json`);
  const existing = await storage.get(recordKey);
  if (existing !== null) {
    return { conflict: true };
  }

  const inboxId = `issue-${issue.id}-${oid.slice(0, 12)}`;
  const item: InboxItem = {
    inbox_id: inboxId,
    kind: 'issue',
    repo,
    submitted_at: issue.created_at,
    status: 'pending',
    oid,
    issue: { ...issue, source: 'inbox' },
  };

  await storage.put(recordKey, `${JSON.stringify(item.issue, null, 2)}\n`, 'application/json');
  await storage.put(
    buildInboxPrefix(repo, `items/${inboxId}.json`),
    `${JSON.stringify(item, null, 2)}\n`,
    'application/json'
  );
  await saveIssueMetadata(storage, repo, item.issue ?? issue);

  return { conflict: false, item };
}

/**
 * Persists an immutable pull request entry into the Edge Write Inbox and updates the read-overlay index.
 * Rejects duplicate IDs (`conflict: true`) and never writes fake blob OIDs into commit refs.
 */
export async function saveInboxPull(
  storage: StorageBackend,
  repo: string,
  pull: PullRequestRecord,
  oid: string,
  patch?: string
): Promise<{ readonly conflict: boolean; readonly item?: InboxItem }> {
  const recordKey = buildInboxPrefix(repo, `pulls/${pull.id}.json`);
  const existing = await storage.get(recordKey);
  if (existing !== null) {
    return { conflict: true };
  }

  const inboxId = `pr-${pull.id}-${oid.slice(0, 12)}`;
  const normalizedPull: PullRequestRecord = {
    ...pull,
    ...(patch && patch.length > 0 ? { patch } : {}),
    source: 'inbox',
  };
  const item: InboxItem = {
    inbox_id: inboxId,
    kind: 'pr',
    repo,
    submitted_at: pull.created_at,
    status: 'pending',
    oid,
    pull: normalizedPull,
    ...(patch && patch.length > 0 ? { patch } : {}),
  };

  await storage.put(recordKey, `${JSON.stringify(normalizedPull, null, 2)}\n`, 'application/json');
  await storage.put(
    buildInboxPrefix(repo, `items/${inboxId}.json`),
    `${JSON.stringify(item, null, 2)}\n`,
    'application/json'
  );
  await savePRMetadata(storage, repo, normalizedPull);

  return { conflict: false, item };
}

/**
 * Lists all inbox-submitted issues for a repository (read overlay for static `issues.json`).
 */
export async function listInboxIssues(
  storage: StorageBackend,
  repo: string
): Promise<readonly IssueRecord[]> {
  const prefix = buildInboxPrefix(repo, 'issues/');
  const keys = await storage.list(prefix);
  const issues: IssueRecord[] = [];
  for (const key of keys) {
    if (!key.endsWith('.json')) continue;
    const item = await storage.getJson<IssueRecord>(key);
    if (item && typeof item.title === 'string') {
      issues.push({ ...item, source: 'inbox' });
    }
  }
  issues.sort((a, b) => b.number - a.number);
  return issues;
}

/**
 * Lists all inbox-submitted pull requests for a repository (read overlay for static `pulls.json`).
 */
export async function listInboxPulls(
  storage: StorageBackend,
  repo: string
): Promise<readonly PullRequestRecord[]> {
  const prefix = buildInboxPrefix(repo, 'pulls/');
  const keys = await storage.list(prefix);
  const pulls: PullRequestRecord[] = [];
  for (const key of keys) {
    if (!key.endsWith('.json')) continue;
    const item = await storage.getJson<PullRequestRecord>(key);
    if (item && typeof item.title === 'string') {
      pulls.push({ ...item, source: 'inbox' });
    }
  }
  pulls.sort((a, b) => b.number - a.number);
  return pulls;
}

/**
 * Exports all pending inbox items for a repository as a bundle consumable by `sendforge inbox import`.
 */
export async function exportInboxBundle(
  storage: StorageBackend,
  repo: string
): Promise<InboxExportBundle> {
  const prefix = buildInboxPrefix(repo, 'items/');
  const keys = await storage.list(prefix);
  const items: InboxItem[] = [];
  for (const key of keys) {
    if (!key.endsWith('.json')) continue;
    const item = await storage.getJson<InboxItem>(key);
    if (item?.status === 'pending') {
      items.push(item);
    }
  }
  items.sort((a, b) => a.submitted_at - b.submitted_at);
  return {
    version: 1,
    exported_at: new Date().toISOString(),
    repo,
    items,
  };
}

/**
 * Persists issue metadata to individual `meta/issues/<id>.json`
 * and updates repository aggregate `issues.json`.
 */
export async function saveIssueMetadata(
  storage: StorageBackend,
  repo: string,
  issue: IssueRecord
): Promise<void> {
  const singleKey = buildKey(repo, `meta/issues/${issue.id}.json`);
  await storage.put(singleKey, `${JSON.stringify(issue, null, 2)}\n`, 'application/json');

  const aggregateKey = buildKey(repo, 'issues.json');
  let currentIssues: IssueRecord[] = [];
  const existing = await storage.getJson<IssueRecord[]>(aggregateKey);
  if (Array.isArray(existing)) {
    currentIssues = existing.filter((item) => item.id !== issue.id);
  }

  currentIssues.push(issue);
  currentIssues.sort((a, b) => b.number - a.number);

  await storage.put(aggregateKey, `${JSON.stringify(currentIssues, null, 2)}\n`, 'application/json');
}

/**
 * Persists pull request metadata to individual `meta/pulls/<id>.json`
 * and updates repository aggregate `pulls.json`.
 */
export async function savePRMetadata(
  storage: StorageBackend,
  repo: string,
  pull: PullRequestRecord
): Promise<void> {
  const singleKey = buildKey(repo, `meta/pulls/${pull.id}.json`);
  await storage.put(singleKey, `${JSON.stringify(pull, null, 2)}\n`, 'application/json');

  const aggregateKey = buildKey(repo, 'pulls.json');
  let currentPulls: PullRequestRecord[] = [];
  const existing = await storage.getJson<PullRequestRecord[]>(aggregateKey);
  if (Array.isArray(existing)) {
    currentPulls = existing.filter((item) => item.id !== pull.id);
  }

  currentPulls.push(pull);
  currentPulls.sort((a, b) => b.number - a.number);

  await storage.put(aggregateKey, `${JSON.stringify(currentPulls, null, 2)}\n`, 'application/json');
}
