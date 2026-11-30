// Drives `assertFinalProtocol` against fixture servers in both directions.
//
// Run with: node --test scripts/test-validate-deployment.mjs
//
// #191 shipped a probe that asserted something no correct server does, and it
// stayed wrong because it was never run against a server that should fail it.
// #171/#172 was the same shape: a check only ever tested against servers it had
// itself made look broken, so its negative result was unfalsifiable. So this
// asserts three separate things:
//
//   1. the probe passes against a server that serves the final protocol;
//   2. it fails against servers that do not, including the hard case where the
//      request succeeds and returns a tool list under the stable protocol;
//   3. the request it sends really carries the header, the `_meta` and
//      `Mcp-Method`, rather than happening to like the response it got.
//
// The fixture's status codes and error codes mirror what the live deployment
// returns, verified against https://cratesio-mcp.fly.dev/ while fixing #191.

import assert from 'node:assert/strict';
import http from 'node:http';
import { after, describe, it } from 'node:test';

import {
  FINAL_PROTOCOL,
  assertFinalProtocol,
  finalMeta,
  post,
} from './lib/final-protocol.mjs';
import { TOOL_QUERY, validateToolCall } from './lib/tool-call.mjs';

const STABLE_PROTOCOL = '2025-11-25';
const TOOLS = [{ name: 'search_crates' }, { name: 'get_crate_info' }];

const json = (res, status, body, headers = {}) => {
  res.writeHead(status, { 'content-type': 'application/json', ...headers });
  res.end(JSON.stringify(body));
};

const rpcError = (res, status, id, code, message) =>
  json(res, status, { jsonrpc: '2.0', id: id ?? null, error: { code, message } });

/** The final-protocol result shape: `_meta` carries serverInfo. */
const finalResult = (res, id) =>
  json(
    res,
    200,
    {
      jsonrpc: '2.0',
      id,
      result: {
        tools: TOOLS,
        resultType: 'tools/list',
        _meta: {
          'io.modelcontextprotocol/serverInfo': {
            name: 'fixture',
            version: '9.9.9',
          },
        },
      },
    },
    { 'mcp-protocol-version': FINAL_PROTOCOL },
  );

/** The stable-protocol result shape: no `_meta` at all. */
const stableResult = (res, id, headers = {}) =>
  json(res, 200, { jsonrpc: '2.0', id, result: { tools: TOOLS } }, headers);

const servers = [];

async function start(handler) {
  const requests = [];
  const server = http.createServer((req, res) => {
    let raw = '';
    req.on('data', (chunk) => {
      raw += chunk;
    });
    req.on('end', () => {
      let body = null;
      try {
        body = JSON.parse(raw);
      } catch {
        // Recorded as null; the handlers tolerate it.
      }
      requests.push({ headers: req.headers, body });
      handler({ req, res, body });
    });
  });

  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  const { port } = server.address();
  const fixture = { url: `http://127.0.0.1:${port}/`, requests, server };
  servers.push(fixture);
  return fixture;
}

after(async () => {
  await Promise.all(
    servers.map((fixture) => new Promise((r) => fixture.server.close(r))),
  );
});

/**
 * Mirrors the deployment: demands `Mcp-Method`, demands `_meta` on a
 * final-protocol request, and otherwise answers under whichever protocol the
 * request asked for.
 */
const deploymentLike = ({ req, res, body }) => {
  if (!req.headers['mcp-method']) {
    return rpcError(res, 400, body?.id, -32020, 'Mcp-Method header is required');
  }
  // The stable lifecycle's entry point negotiates down, whatever the client
  // asks for. Faithful to the deployment, so restoring #191's `initialize`
  // assertion here reproduces its CI failure verbatim.
  if (body?.method === 'initialize') {
    return json(
      res,
      200,
      {
        jsonrpc: '2.0',
        id: body.id,
        result: {
          protocolVersion: STABLE_PROTOCOL,
          capabilities: {},
          serverInfo: { name: 'fixture', version: '9.9.9' },
        },
      },
      { 'mcp-protocol-version': STABLE_PROTOCOL },
    );
  }
  if (req.headers['mcp-protocol-version'] === FINAL_PROTOCOL) {
    if (body?.params?._meta === undefined) {
      return rpcError(
        res,
        400,
        body?.id,
        -32602,
        'Modern requests require a _meta object',
      );
    }
    return finalResult(res, body.id);
  }
  return stableResult(res, body?.id, {
    'mcp-protocol-version': STABLE_PROTOCOL,
  });
};

describe('assertFinalProtocol', () => {
  it('passes against a server that serves the final protocol', async () => {
    const fixture = await start(deploymentLike);

    const result = await assertFinalProtocol(fixture.url);

    assert.deepEqual(result, {
      protocol: FINAL_PROTOCOL,
      toolCount: TOOLS.length,
    });
  });

  it('reaches the final protocol the way a client does', async () => {
    const fixture = await start(deploymentLike);

    await assertFinalProtocol(fixture.url);

    // The guard against #191: check the request, not just the verdict. A probe
    // that passed without sending these would be asserting nothing, because
    // the same fixture answers a header-less request with a tool list too.
    assert.equal(fixture.requests.length, 1);
    const [sent] = fixture.requests;
    assert.equal(sent.headers['mcp-method'], 'tools/list');
    assert.equal(sent.headers['mcp-protocol-version'], FINAL_PROTOCOL);
    assert.notEqual(sent.body.method, 'initialize');
    assert.deepEqual(sent.body.params._meta, finalMeta()._meta);
  });

  it('fails against a protocol-unaware server that answers anyway', async () => {
    // The hard case, and the one the stable fallback actually looks like: no
    // final-protocol path at all, the MCP headers ignored, HTTP 200 and a full
    // tool list. "It returned tools" would pass here.
    const fixture = await start(({ res, body }) =>
      stableResult(res, body?.id, { 'mcp-protocol-version': STABLE_PROTOCOL }),
    );

    await assert.rejects(() => assertFinalProtocol(fixture.url), (error) => {
      assert.match(error.message, /did not serve the final protocol/);
      assert.match(error.message, new RegExp(`served the request as ${STABLE_PROTOCOL}`));
      assert.match(error.message, /serverInfo"\] was absent/);
      return true;
    });
  });

  it('fails when the server serves the final protocol but omits the header', async () => {
    // Proves the `_meta` check stands on its own, rather than the assertion
    // resting entirely on a response header a future server might drop.
    const fixture = await start(({ res, body }) => stableResult(res, body?.id));

    await assert.rejects(() => assertFinalProtocol(fixture.url), (error) => {
      assert.match(error.message, /no mcp-protocol-version header/);
      return true;
    });
  });

  it('fails when the header claims the final protocol but the body is stable', async () => {
    // The mirror of the previous case: proves the header check is not carrying
    // the assertion by itself either.
    const fixture = await start(({ res, body }) =>
      stableResult(res, body?.id, { 'mcp-protocol-version': FINAL_PROTOCOL }),
    );

    await assert.rejects(() => assertFinalProtocol(fixture.url), (error) => {
      assert.match(error.message, /serverInfo"\] was absent/);
      assert.doesNotMatch(error.message, /served the request as/);
      return true;
    });
  });

  it('reports a rejected request instead of guessing at a version', async () => {
    // #191's message was "server negotiated 2025-11-25, expected 2026-07-28"
    // for a server that was working. A refusal must say what was refused.
    const fixture = await start(({ res, body }) =>
      rpcError(res, 400, body?.id, -32020, 'Mcp-Method header is required'),
    );

    await assert.rejects(() => assertFinalProtocol(fixture.url), (error) => {
      assert.match(error.message, /HTTP 400/);
      assert.match(error.message, /-32020/);
      return true;
    });
  });
});

describe('final-protocol request helpers', () => {
  it('sends Mcp-Method and the version header on a non-initialize request', async () => {
    const fixture = await start(({ res, body }) => finalResult(res, body?.id));

    await post(fixture.url, 'tools/call', {
      jsonrpc: '2.0',
      id: 1,
      method: 'tools/call',
      params: { name: 'search_crates', arguments: {}, ...finalMeta() },
    }, {}, 'search_crates');

    const [sent] = fixture.requests;
    assert.equal(sent.headers['mcp-method'], 'tools/call');
    assert.equal(sent.headers['mcp-name'], 'search_crates');
    assert.equal(sent.headers['mcp-protocol-version'], FINAL_PROTOCOL);
  });

  it('withholds the version header on initialize, which negotiates in params', async () => {
    const fixture = await start(({ res, body }) =>
      stableResult(res, body?.id, {
        'mcp-protocol-version': STABLE_PROTOCOL,
      }),
    );

    await post(fixture.url, 'initialize', {
      jsonrpc: '2.0',
      id: 1,
      method: 'initialize',
      params: { protocolVersion: FINAL_PROTOCOL },
    });

    const [sent] = fixture.requests;
    assert.equal(sent.headers['mcp-method'], 'initialize');
    assert.equal(sent.headers['mcp-protocol-version'], undefined);
    assert.equal(sent.headers['mcp-name'], undefined);
  });

  it('is refused by a deployment-like server when _meta is missing', async () => {
    // Keeps the fixture's strictness honest: the previous tests only prove the
    // probe sends `_meta` if omitting it would actually have been refused.
    const fixture = await start(deploymentLike);

    const res = await post(fixture.url, 'tools/list', {
      jsonrpc: '2.0',
      id: 1,
      method: 'tools/list',
      params: {},
    });

    assert.equal(res.status, 400);
    assert.equal((await res.json()).error.code, -32602);
  });
});

// A good search_crates result, in the deployment's shape. Each test below
// breaks exactly one field of it, so a failure names the assertion that caught
// it rather than a fixture that was wrong in several ways at once.
const toolResult = () => ({
  content: [{ type: 'text', text: `Found 9 crates matching '${TOOL_QUERY}'` }],
  structuredContent: {
    crates: [{ name: TOOL_QUERY }, { name: 'tower-mcp-macros' }],
    meta: { total: 9 },
  },
  _meta: {
    'io.modelcontextprotocol/serverInfo': { name: 'fixture', version: '9.9.9' },
  },
});

/**
 * Mirrors the deployment's tools/call, SEP-2243 included.
 *
 * Mcp-Name is mandatory here because it is mandatory there. That is what #197
 * was: mcp-repl 0.1.7 did not send it, the server answered 400 -32020, and the
 * client hung until the deadline. If anyone drops the header from the request
 * helper, these tests fail with the deployment's own error rather than passing
 * against a fixture that did not care.
 */
const toolCallLike =
  (mutate = (result) => result) =>
  ({ req, res, body }) => {
    if (!req.headers['mcp-method']) {
      return rpcError(res, 400, body?.id, -32020, 'Mcp-Method header is required');
    }
    if (!req.headers['mcp-name']) {
      return rpcError(
        res,
        400,
        body?.id,
        -32020,
        'Mcp-Name header is required for tools/call requests',
      );
    }
    if (body?.params?._meta === undefined) {
      return rpcError(
        res,
        400,
        body?.id,
        -32602,
        'Modern requests require a _meta object',
      );
    }
    return json(
      res,
      200,
      { jsonrpc: '2.0', id: body.id, result: mutate(toolResult()) },
      { 'mcp-protocol-version': FINAL_PROTOCOL },
    );
  };

describe('validateToolCall', () => {
  it('passes against a server that returns a sane tool result', async () => {
    const fixture = await start(toolCallLike());

    const outcome = await validateToolCall(fixture.url, {
      expectedVersion: 'v9.9.9',
    });

    assert.deepEqual(outcome, { crateCount: 2, version: '9.9.9' });
  });

  it('sends the headers and _meta the final protocol requires', async () => {
    const fixture = await start(toolCallLike());

    await validateToolCall(fixture.url, { expectedVersion: '' });

    const sent = fixture.requests.at(-1);
    assert.equal(sent.headers['mcp-method'], 'tools/call');
    assert.equal(sent.headers['mcp-name'], 'search_crates');
    assert.equal(sent.headers['mcp-protocol-version'], FINAL_PROTOCOL);
    assert.equal(sent.body.method, 'tools/call');
    assert.equal(sent.body.params.name, 'search_crates');
    assert.deepEqual(sent.body.params._meta, finalMeta()._meta);
  });

  it('skips the version check when no version is expected', async () => {
    const fixture = await start(toolCallLike());

    const outcome = await validateToolCall(fixture.url, {
      expectedVersion: '',
    });

    assert.equal(outcome.version, '9.9.9');
  });

  it('fails when the served version is not the released one', async () => {
    const fixture = await start(toolCallLike());

    await assert.rejects(
      () => validateToolCall(fixture.url, { expectedVersion: 'v0.5.0' }),
      /server reported version 9\.9\.9, expected 0\.5\.0/,
    );
  });

  it('fails when the tool reports an error', async () => {
    const fixture = await start(
      toolCallLike((result) => ({ ...result, isError: true })),
    );

    await assert.rejects(
      () => validateToolCall(fixture.url, { expectedVersion: '' }),
      /isError was true/,
    );
  });

  it('fails when the crate list is empty', async () => {
    const fixture = await start(
      toolCallLike((result) => {
        result.structuredContent.crates = [];
        return result;
      }),
    );

    await assert.rejects(
      () => validateToolCall(fixture.url, { expectedVersion: '' }),
      /structuredContent\.crates was empty/,
    );
  });

  it('fails when the crate searched for is not in the list', async () => {
    const fixture = await start(
      toolCallLike((result) => {
        result.structuredContent.crates = [{ name: 'serde' }];
        return result;
      }),
    );

    await assert.rejects(
      () => validateToolCall(fixture.url, { expectedVersion: '' }),
      new RegExp(`did not include ${TOOL_QUERY}`),
    );
  });

  it('fails when the result total is zero', async () => {
    const fixture = await start(
      toolCallLike((result) => {
        result.structuredContent.meta.total = 0;
        return result;
      }),
    );

    await assert.rejects(
      () => validateToolCall(fixture.url, { expectedVersion: '' }),
      /meta\.total was not greater than zero/,
    );
  });

  it('fails when no text content part mentions the crate', async () => {
    const fixture = await start(
      toolCallLike((result) => {
        result.content = [{ type: 'text', text: 'nothing relevant' }];
        return result;
      }),
    );

    await assert.rejects(
      () => validateToolCall(fixture.url, { expectedVersion: '' }),
      new RegExp(`no text content part mentioned ${TOOL_QUERY}`),
    );
  });

  it('fails when the server rejects the request outright', async () => {
    const fixture = await start(({ res, body }) =>
      rpcError(res, 400, body?.id, -32020, 'Mcp-Name header is required'),
    );

    await assert.rejects(
      () => validateToolCall(fixture.url, { expectedVersion: '' }),
      /tools\/call returned HTTP 400/,
    );
  });

  it('fails when the server answers with a JSON-RPC error at HTTP 200', async () => {
    const fixture = await start(({ res, body }) =>
      json(res, 200, {
        jsonrpc: '2.0',
        id: body?.id,
        error: { code: -32602, message: 'Unknown tool' },
      }),
    );

    await assert.rejects(
      () => validateToolCall(fixture.url, { expectedVersion: '' }),
      /tools\/call returned \{"code":-32602/,
    );
  });

  it('fails when the server answers with something that is not JSON', async () => {
    const fixture = await start(({ res }) => {
      res.writeHead(200, { 'content-type': 'text/html' });
      res.end('<html>proxy error</html>');
    });

    await assert.rejects(
      () => validateToolCall(fixture.url, { expectedVersion: '' }),
      /tools\/call returned non-JSON/,
    );
  });
});
