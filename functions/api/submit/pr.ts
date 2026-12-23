/**
 * Cloudflare Pages Functions Request Handler for Pull Request Inbox Submission:
 * POST /api/submit/pr
 *
 * Opt-in, fail-closed, authenticated inbox writer. Stores validated PR metadata
 * and optional patch text in R2/KV without ever writing blob OIDs into commit refs.
 */

import type {
  AuthorRecord,
  EdgeEnv,
  PagesFunctionContext,
  PRSubmitResponse,
  PullRequestRecord,
} from './types.js';
import {
  buildCorsHeaders,
  checkRateLimit,
  isPathTraversal,
  listInboxPulls,
  resolvePersistentStorage,
  sanitizeId,
  saveInboxPull,
  type StorageBackend,
  synthesizeGitBlob,
  validateRepoName,
  verifyWriteAuth,
} from './storage.js';

interface RawAuthorInput {
  readonly name?: unknown;
  readonly email?: unknown;
}

interface RawPRPayload {
  readonly repo?: unknown;
  readonly title?: unknown;
  readonly description?: unknown;
  readonly author?: unknown;
  readonly source_branch?: unknown;
  readonly sourceBranch?: unknown;
  readonly target_branch?: unknown;
  readonly targetBranch?: unknown;
  readonly head_commit?: unknown;
  readonly headCommit?: unknown;
  readonly patch?: unknown;
  readonly labels?: unknown;
  readonly custom_id?: unknown;
  readonly id?: unknown;
  readonly cf_turnstile_token?: unknown;
}

function jsonResponse(
  body: PRSubmitResponse,
  status: number,
  corsHeaders: Record<string, string>,
  extraHeaders?: Record<string, string>
): Response {
  return new Response(JSON.stringify(body, null, 2), {
    status,
    headers: {
      'Content-Type': 'application/json',
      ...corsHeaders,
      ...extraHeaders,
    },
  });
}

function parseAuthor(raw: unknown): { readonly author?: AuthorRecord; readonly error?: string } {
  if (raw === undefined || raw === null) {
    return {
      author: {
        name: 'Anonymous',
        email: 'anonymous@sendforge.local',
      },
    };
  }

  if (typeof raw === 'string') {
    const trimmed = raw.trim();
    if (trimmed.length === 0) {
      return { error: 'Author string cannot be empty' };
    }
    if (trimmed.length > 100) {
      return { error: 'Author name exceeds 100 character limit' };
    }
    return {
      author: {
        name: trimmed,
        email: 'anonymous@sendforge.local',
      },
    };
  }

  if (typeof raw === 'object') {
    const obj = raw as RawAuthorInput;
    const nameVal = obj.name;
    const emailVal = obj.email;

    if (typeof nameVal !== 'string' || nameVal.trim().length === 0) {
      return { error: 'Author object must have a non-empty string "name"' };
    }
    const name = nameVal.trim();
    if (name.length > 100) {
      return { error: 'Author name exceeds 100 character limit' };
    }

    let email = 'anonymous@sendforge.local';
    if (emailVal !== undefined && emailVal !== null) {
      if (typeof emailVal !== 'string') {
        return { error: 'Author "email" must be a string' };
      }
      email = emailVal.trim();
      if (email.length > 150) {
        return { error: 'Author email exceeds 150 character limit' };
      }
    }

    return { author: { name, email } };
  }

  return { error: 'Author must be a string or object with name and optional email' };
}

function parseLabels(raw: unknown): { readonly labels?: readonly string[]; readonly error?: string } {
  if (raw === undefined || raw === null) {
    return { labels: [] };
  }
  if (!Array.isArray(raw)) {
    return { error: 'Labels must be an array of strings' };
  }
  if (raw.length > 30) {
    return { error: 'Exceeded maximum limit of 30 labels' };
  }

  const result: string[] = [];
  for (const item of raw) {
    if (typeof item !== 'string') {
      return { error: 'All label items must be strings' };
    }
    const trimmed = item.trim();
    if (trimmed.length === 0) {
      continue;
    }
    if (trimmed.length > 50) {
      return { error: `Label "${trimmed.slice(0, 20)}..." exceeds 50 character limit` };
    }
    if (!result.includes(trimmed)) {
      result.push(trimmed);
    }
  }

  return { labels: result };
}

function validateBranchName(
  branch: string,
  fieldName: string
): { readonly valid: boolean; readonly error?: string } {
  const trimmed = branch.trim();
  if (trimmed.length === 0) {
    return { valid: false, error: `Field "${fieldName}" cannot be empty` };
  }
  if (isPathTraversal(trimmed)) {
    return { valid: false, error: `Path traversal detected in ${fieldName}` };
  }
  for (let i = 0; i < trimmed.length; i++) {
    const code = trimmed.charCodeAt(i);
    if (code < 32 || code === 127) {
      return { valid: false, error: `Invalid control character in ${fieldName}` };
    }
  }
  if (/[ ~^:?*[@\\]/.test(trimmed)) {
    return { valid: false, error: `Invalid characters in ${fieldName}: "${trimmed}"` };
  }
  return { valid: true };
}

/**
 * Core handler for pull request inbox submission requests.
 */
export async function handlePRSubmission(
  request: Request,
  env?: EdgeEnv,
  customStorage?: StorageBackend
): Promise<Response> {
  const corsHeaders = buildCorsHeaders(request, env, 'POST, OPTIONS');

  if (request.method === 'OPTIONS') {
    return new Response(null, { status: 204, headers: corsHeaders });
  }

  if (request.method !== 'POST') {
    return jsonResponse(
      { success: false, error: `Method ${request.method} not allowed` },
      405,
      corsHeaders
    );
  }

  // Fail closed when no persistent R2/KV binding is configured
  const storage = resolvePersistentStorage(env, customStorage);
  if (!storage) {
    return jsonResponse(
      {
        success: false,
        error:
          'Edge Write Inbox is not configured: bind STORAGE_BUCKET (R2) or STORAGE_KV in Cloudflare Pages.',
      },
      503,
      corsHeaders
    );
  }

  let payload: RawPRPayload;
  try {
    const raw: unknown = await request.json();
    if (typeof raw !== 'object' || raw === null) {
      return jsonResponse(
        { success: false, error: 'Request body must be a valid JSON object' },
        400,
        corsHeaders
      );
    }
    payload = raw;
  } catch {
    return jsonResponse({ success: false, error: 'Malformed JSON payload' }, 400, corsHeaders);
  }

  const turnstileToken =
    typeof payload.cf_turnstile_token === 'string' ? payload.cf_turnstile_token : undefined;
  const authResult = await verifyWriteAuth(
    request,
    env,
    turnstileToken,
    customStorage !== undefined && env === undefined
  );
  if (!authResult.ok) {
    return jsonResponse(
      { success: false, error: authResult.error ?? 'Unauthorized' },
      authResult.status ?? 401,
      corsHeaders
    );
  }

  const rateResult = await checkRateLimit(storage, request, env);
  if (!rateResult.allowed) {
    return jsonResponse(
      { success: false, error: 'Rate limit exceeded. Please try again shortly.' },
      429,
      corsHeaders,
      { 'Retry-After': String(rateResult.retryAfterSeconds ?? 60) }
    );
  }

  // 1. Validate Repo Name
  const rawRepo = typeof payload.repo === 'string' ? payload.repo : undefined;
  const repoValidation = validateRepoName(rawRepo);
  if (!repoValidation.valid) {
    return jsonResponse(
      { success: false, error: repoValidation.error ?? 'Invalid repository name' },
      400,
      corsHeaders
    );
  }
  const repo = repoValidation.normalized;

  // 2. Validate Title
  if (typeof payload.title !== 'string') {
    return jsonResponse(
      { success: false, error: 'Field "title" is required and must be a string' },
      400,
      corsHeaders
    );
  }
  const cleanTitle = payload.title.trim();
  if (cleanTitle.length === 0) {
    return jsonResponse(
      { success: false, error: 'Pull request title cannot be empty' },
      400,
      corsHeaders
    );
  }
  if (cleanTitle.length > 255) {
    return jsonResponse(
      { success: false, error: 'Pull request title exceeds 255 character limit' },
      400,
      corsHeaders
    );
  }

  // 3. Validate Description
  let cleanDescription = '';
  if (payload.description !== undefined && payload.description !== null) {
    if (typeof payload.description !== 'string') {
      return jsonResponse(
        { success: false, error: 'Field "description" must be a string' },
        400,
        corsHeaders
      );
    }
    if (payload.description.length > 65536) {
      return jsonResponse(
        { success: false, error: 'Description exceeds 65,536 character limit' },
        400,
        corsHeaders
      );
    }
    cleanDescription = payload.description.trim();
  }

  // 4. Validate Source Branch
  const rawSourceBranch = payload.source_branch ?? payload.sourceBranch;
  if (typeof rawSourceBranch !== 'string') {
    return jsonResponse(
      { success: false, error: 'Field "source_branch" is required and must be a string' },
      400,
      corsHeaders
    );
  }
  const sourceValidation = validateBranchName(rawSourceBranch, 'source_branch');
  if (!sourceValidation.valid) {
    return jsonResponse(
      { success: false, error: sourceValidation.error ?? 'Invalid source branch' },
      400,
      corsHeaders
    );
  }
  const sourceBranch = rawSourceBranch.trim();

  // 5. Validate Target Branch
  const rawTargetBranch = payload.target_branch ?? payload.targetBranch ?? 'main';
  if (typeof rawTargetBranch !== 'string') {
    return jsonResponse(
      { success: false, error: 'Field "target_branch" must be a string' },
      400,
      corsHeaders
    );
  }
  const targetValidation = validateBranchName(rawTargetBranch, 'target_branch');
  if (!targetValidation.valid) {
    return jsonResponse(
      { success: false, error: targetValidation.error ?? 'Invalid target branch' },
      400,
      corsHeaders
    );
  }
  const targetBranch = rawTargetBranch.trim();

  // 6. Validate Head Commit (optional real commit SHA-1 — never replaced by a blob OID)
  const rawHeadCommit = payload.head_commit ?? payload.headCommit;
  let headCommit = '';
  if (typeof rawHeadCommit === 'string') {
    headCommit = rawHeadCommit.trim().toLowerCase();
    if (headCommit.length > 0 && !/^[0-9a-f]{40}$/.test(headCommit)) {
      return jsonResponse(
        {
          success: false,
          error: 'Field "head_commit" must be a 40-character hexadecimal SHA-1 string',
        },
        400,
        corsHeaders
      );
    }
  }

  let patchContent = '';
  if (payload.patch !== undefined && payload.patch !== null) {
    if (typeof payload.patch !== 'string') {
      return jsonResponse({ success: false, error: 'Field "patch" must be a string' }, 400, corsHeaders);
    }
    if (payload.patch.length > 2097152) {
      return jsonResponse(
        { success: false, error: 'Patch content exceeds 2MB limit' },
        400,
        corsHeaders
      );
    }
    patchContent = payload.patch;
  }

  // 7. Validate Author
  const authorResult = parseAuthor(payload.author);
  if (authorResult.error || !authorResult.author) {
    return jsonResponse(
      { success: false, error: authorResult.error ?? 'Invalid author' },
      400,
      corsHeaders
    );
  }
  const author = authorResult.author;

  // 8. Validate Labels
  const labelsResult = parseLabels(payload.labels);
  if (labelsResult.error || !labelsResult.labels) {
    return jsonResponse(
      { success: false, error: labelsResult.error ?? 'Invalid labels' },
      400,
      corsHeaders
    );
  }
  const labels = labelsResult.labels;

  // 9. Validate & Sanitize Custom ID
  const rawId = payload.custom_id ?? payload.id;
  if (typeof rawId === 'string' && isPathTraversal(rawId)) {
    return jsonResponse(
      { success: false, error: 'Malicious path traversal in pull request ID' },
      400,
      corsHeaders
    );
  }

  let calculatedNumber = 1;
  try {
    const existing = await listInboxPulls(storage, repo);
    let maxNum = 0;
    for (const item of existing) {
      if (item.number > maxNum) {
        maxNum = item.number;
      }
    }
    calculatedNumber = maxNum + 1;
  } catch {
    // Continue with 1
  }

  const rawIdString =
    typeof rawId === 'string' || typeof rawId === 'number' ? String(rawId) : undefined;
  const cleanId = sanitizeId(rawIdString, String(calculatedNumber));
  const parsedNumber = parseInt(cleanId, 10);
  const pullNumber =
    Number.isNaN(parsedNumber) || parsedNumber <= 0 ? calculatedNumber : parsedNumber;

  const now = Math.floor(Date.now() / 1000);
  const pull: PullRequestRecord = {
    id: cleanId,
    number: pullNumber,
    title: cleanTitle,
    description: cleanDescription,
    author,
    target_branch: targetBranch,
    source_branch: sourceBranch,
    head_commit: headCommit,
    status: 'open',
    created_at: now,
    updated_at: now,
    labels,
    comments: [],
    ...(patchContent.length > 0 ? { patch: patchContent } : {}),
    source: 'inbox',
  };

  try {
    const serialized = `${JSON.stringify(pull, null, 2)}\n`;
    const { oid } = await synthesizeGitBlob(serialized);

    const saved = await saveInboxPull(
      storage,
      repo,
      pull,
      oid,
      patchContent.length > 0 ? patchContent : undefined
    );
    if (saved.conflict) {
      return jsonResponse(
        {
          success: false,
          error: `Pull Request "${cleanId}" already exists in the inbox (refusing overwrite).`,
        },
        409,
        corsHeaders
      );
    }

    return jsonResponse(
      {
        success: true,
        pull: saved.item?.pull ?? pull,
        inbox_id: saved.item?.inbox_id,
        ...(headCommit ? { ref: `refs/pull/${cleanId}/head` } : {}),
        meta_ref: `refs/pull/${cleanId}/meta`,
        oid,
      },
      201,
      corsHeaders
    );
  } catch (err) {
    const message = err instanceof Error ? err.message : String(err);
    return jsonResponse(
      {
        success: false,
        error: `Failed to persist pull request to Edge Inbox: ${message}`,
      },
      500,
      corsHeaders
    );
  }
}

export async function onRequestPost(context: PagesFunctionContext): Promise<Response> {
  return handlePRSubmission(context.request, context.env);
}

export function onRequestOptions(context?: PagesFunctionContext): Response {
  const corsHeaders = buildCorsHeaders(context?.request, context?.env, 'POST, OPTIONS');
  return new Response(null, { status: 204, headers: corsHeaders });
}

export async function onRequest(context: PagesFunctionContext): Promise<Response> {
  if (context.request.method === 'POST') {
    return onRequestPost(context);
  }
  if (context.request.method === 'OPTIONS') {
    return Promise.resolve(onRequestOptions(context));
  }
  const corsHeaders = buildCorsHeaders(context.request, context.env, 'POST, OPTIONS');
  return jsonResponse(
    { success: false, error: `Method ${context.request.method} not allowed` },
    405,
    corsHeaders
  );
}
