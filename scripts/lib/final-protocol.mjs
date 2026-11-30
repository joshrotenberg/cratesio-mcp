// Transport details for talking to an MCP server over the final (2026-07-28)
// protocol revision, and the assertion that a server actually serves it.
//
// Extracted from validate-deployment.mjs so the assertion can be tested in both
// directions without standing up the whole deployment probe.

export const FINAL_PROTOCOL = '2026-07-28';

export const requestHeaders = (method, name) => {
  const headers = {
    'content-type': 'application/json',
    accept: 'application/json, text/event-stream',
    'mcp-method': method,
  };
  // SEP-2243: `tools/call` must name the tool in a header as well as in
  // params, or the server rejects it with
  // -32020 "Mcp-Name header is required for tools/call requests".
  if (name !== undefined) {
    headers['mcp-name'] = name;
  }
  // `initialize` is the negotiation request: it carries the version in params
  // and must NOT send this header, or the server treats it as an already
  // negotiated modern request and demands the _meta that only post-negotiation
  // requests carry.
  //
  // Every other request must send it. Without it the server falls back to the
  // session's negotiated version, which for a fresh stateless request is the
  // stable protocol. The request still succeeds, so omitting it produces a
  // convincing false pass rather than an error: see `assertFinalProtocol`.
  if (method !== 'initialize') {
    headers['mcp-protocol-version'] = FINAL_PROTOCOL;
  }
  return headers;
};

// Every final-protocol request must carry these, or the server rejects it with
// -32602 "Modern requests require a _meta object" before the method is ever
// considered.
export const finalMeta = () => ({
  _meta: {
    'io.modelcontextprotocol/protocolVersion': FINAL_PROTOCOL,
    'io.modelcontextprotocol/clientCapabilities': {},
  },
});

export async function post(endpoint, method, body, init = {}, name) {
  return fetch(endpoint, {
    method: 'POST',
    headers: requestHeaders(method, name),
    body: JSON.stringify(body),
    ...init,
  });
}

/**
 * Prove the server serves the final protocol, by reaching it the way a client
 * does.
 *
 * This is NOT done through `initialize` (#191). `initialize` is the stable
 * lifecycle's entry point: it negotiates, and against this server it correctly
 * answers `2025-11-25` however high a version the client asks for. Asserting
 * that it echoes `2026-07-28` asserts something no correct server does, which
 * is how the v0.5.0 deploy validation failed against a healthy deployment.
 *
 * The final protocol is reached on a non-`initialize` request carrying all of
 * the `Mcp-Protocol-Version` header, the `Mcp-Method` header and the `_meta`
 * pair. `tools/list` is used deliberately, because it exists in BOTH protocols:
 * that makes the checks below load-bearing rather than decorative. A server that
 * ignores the version header answers this same request successfully under the
 * stable protocol, so "it returned a tool list" proves nothing on its own. What
 * separates the two is the response:
 *
 *   final:  mcp-protocol-version: 2026-07-28, result._meta carries serverInfo
 *   stable: mcp-protocol-version: 2025-11-25, result has no _meta at all
 *
 * Both are checked, and a failure names which one was missing, so a future
 * server change shows up as a precise complaint instead of #191's misdirection.
 */
export async function assertFinalProtocol(endpoint) {
  const res = await post(endpoint, 'tools/list', {
    jsonrpc: '2.0',
    id: 1,
    method: 'tools/list',
    params: { ...finalMeta() },
  });

  const served = res.headers.get('mcp-protocol-version');
  const text = await res.text();

  if (!res.ok) {
    throw new Error(
      `final-protocol tools/list returned HTTP ${res.status}: ${text.slice(0, 300)}`,
    );
  }

  let parsed;
  try {
    parsed = JSON.parse(text);
  } catch {
    throw new Error(
      `final-protocol tools/list returned non-JSON: ${text.slice(0, 300)}`,
    );
  }
  if (parsed.error) {
    throw new Error(
      `final-protocol tools/list returned ${JSON.stringify(parsed.error)}`,
    );
  }

  const failures = [];
  if (served !== FINAL_PROTOCOL) {
    failures.push(
      `server served the request as ${served ?? '(no mcp-protocol-version header)'}, ` +
        `expected ${FINAL_PROTOCOL}`,
    );
  }
  const serverInfo =
    parsed.result?._meta?.['io.modelcontextprotocol/serverInfo'];
  if (serverInfo === undefined) {
    failures.push(
      'result._meta["io.modelcontextprotocol/serverInfo"] was absent, which is ' +
        'the stable-protocol result shape',
    );
  }
  if (!Array.isArray(parsed.result?.tools)) {
    failures.push('result.tools was not an array');
  }

  if (failures.length > 0) {
    throw new Error(
      `server did not serve the final protocol:\n  ${failures.join('\n  ')}`,
    );
  }

  return { protocol: served, toolCount: parsed.result.tools.length };
}
