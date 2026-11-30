// The gate's real tools/call: it is the only check that exercises the
// outbound crates.io client, the rate limiter and the cache, and that surface
// can break with no deploy at all.
//
// Extracted from validate-deployment.mjs (#197) so it can be tested against
// fixture servers. It used to have a twin in validate-release.sh,
// validate_tool_result, which made the same assertions through mcp-repl. That
// one was removed: tower-mcp 0.30 adopted SEP-2243, which makes the Mcp-Name
// header mandatory on final-protocol tools/call, and the pinned mcp-repl
// 0.1.7 does not send it, so the server answered 400 -32020 and the client
// hung until the probe deadline. These assertions are now the only ones, which
// is why they are tested here rather than trusted.

import { finalMeta, post } from './final-protocol.mjs';

export const TOOL_NAME = 'search_crates';
export const TOOL_QUERY = 'tower-mcp';

/**
 * Call search_crates over the final protocol and assert on the result.
 *
 * `post` sends the tool name in the Mcp-Name header as well as in params,
 * which SEP-2243 requires: without it this server answers
 * -32020 "Mcp-Name header is required for tools/call requests".
 *
 * Release validation pins the deployed version through EXPECTED_VERSION; the
 * uptime probe leaves it unset, since it checks that the server works rather
 * than that it matches a particular tag.
 */
export async function validateToolCall(
  endpoint,
  { expectedVersion = process.env.EXPECTED_VERSION ?? '' } = {},
) {
  const res = await post(
    endpoint,
    'tools/call',
    {
      jsonrpc: '2.0',
      id: 4,
      method: 'tools/call',
      params: {
        name: TOOL_NAME,
        arguments: { query: TOOL_QUERY },
        ...finalMeta(),
      },
    },
    {},
    TOOL_NAME,
  );

  const text = await res.text();
  if (!res.ok) {
    throw new Error(
      `tools/call returned HTTP ${res.status}: ${text.slice(0, 300)}`,
    );
  }

  let result;
  try {
    const parsed = JSON.parse(text);
    if (parsed.error) {
      throw new Error(`tools/call returned ${JSON.stringify(parsed.error)}`);
    }
    result = parsed.result;
  } catch (error) {
    if (error instanceof SyntaxError) {
      throw new Error(`tools/call returned non-JSON: ${text.slice(0, 300)}`);
    }
    throw error;
  }

  const structured = result?.structuredContent ?? {};
  const crates = structured.crates;
  const failures = [];

  if (result?.isError) failures.push('isError was true');
  if (!Array.isArray(crates)) {
    failures.push('structuredContent.crates was not an array');
  } else {
    if (crates.length === 0) failures.push('structuredContent.crates was empty');
    if (!crates.some((c) => c?.name === TOOL_QUERY)) {
      failures.push(`structuredContent.crates did not include ${TOOL_QUERY}`);
    }
  }
  if (!(structured.meta?.total > 0)) {
    failures.push('structuredContent.meta.total was not greater than zero');
  }
  if (
    !(result?.content ?? []).some(
      (part) => part?.type === 'text' && (part.text ?? '').includes(TOOL_QUERY),
    )
  ) {
    failures.push(`no text content part mentioned ${TOOL_QUERY}`);
  }

  const expected = expectedVersion.replace(/^v/, '');
  const reported =
    result?._meta?.['io.modelcontextprotocol/serverInfo']?.version;
  if (expected && reported !== expected) {
    failures.push(
      `server reported version ${reported ?? '(none)'}, expected ${expected}`,
    );
  }

  if (failures.length > 0) {
    throw new Error(
      `${TOOL_NAME} returned an unexpected tool result:\n  ${failures.join('\n  ')}`,
    );
  }

  return { crateCount: crates.length, version: reported };
}
