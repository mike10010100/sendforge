/**
 * Cloudflare Pages Functions Maintainer Inbox Export Endpoint:
 * GET /api/inbox/export?repo=<repo>
 *
 * Strictly requires `Authorization: Bearer <SENDFORGE_WRITE_TOKEN>` and returns
 * a JSON bundle ready to pipe directly into `sendforge inbox import <bare.git> -`.
 */

import type { EdgeEnv, PagesFunctionContext } from '../submit/types.js';
import {
  buildCorsHeaders,
  exportInboxBundle,
  resolvePersistentStorage,
  type StorageBackend,
  validateRepoName,
  verifyAdminToken,
} from '../submit/storage.js';

export async function handleInboxExport(
  request: Request,
  env?: EdgeEnv,
  customStorage?: StorageBackend
): Promise<Response> {
  const corsHeaders = buildCorsHeaders(request, env, 'GET, OPTIONS');

  if (request.method === 'OPTIONS') {
    return new Response(null, { status: 204, headers: corsHeaders });
  }
  if (request.method !== 'GET') {
    return new Response(JSON.stringify({ error: `Method ${request.method} not allowed` }), {
      status: 405,
      headers: { 'Content-Type': 'application/json', ...corsHeaders },
    });
  }

  const auth = verifyAdminToken(request, env);
  if (!auth.ok) {
    return new Response(JSON.stringify({ error: auth.error ?? 'Unauthorized' }), {
      status: auth.status ?? 401,
      headers: { 'Content-Type': 'application/json', ...corsHeaders },
    });
  }

  const storage = resolvePersistentStorage(env, customStorage);
  if (!storage) {
    return new Response(
      JSON.stringify({ error: 'Edge Write Inbox is not configured.' }),
      { status: 503, headers: { 'Content-Type': 'application/json', ...corsHeaders } }
    );
  }

  const url = new URL(request.url);
  const repoParam = url.searchParams.get('repo') ?? undefined;
  const repoValidation = validateRepoName(repoParam);
  if (!repoValidation.valid) {
    return new Response(
      JSON.stringify({ error: repoValidation.error ?? 'Invalid repo parameter' }),
      { status: 400, headers: { 'Content-Type': 'application/json', ...corsHeaders } }
    );
  }

  const bundle = await exportInboxBundle(storage, repoValidation.normalized);
  return new Response(JSON.stringify(bundle, null, 2), {
    status: 200,
    headers: {
      'Content-Type': 'application/json',
      'Cache-Control': 'no-store',
      ...corsHeaders,
    },
  });
}

export async function onRequestGet(context: PagesFunctionContext): Promise<Response> {
  return handleInboxExport(context.request, context.env);
}

export function onRequestOptions(context?: PagesFunctionContext): Response {
  return new Response(null, {
    status: 204,
    headers: buildCorsHeaders(context?.request, context?.env, 'GET, OPTIONS'),
  });
}
