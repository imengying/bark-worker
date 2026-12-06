import { test, after, before } from 'node:test';
import assert from 'node:assert/strict';
import { verify } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { setTimeout } from 'node:timers/promises';
import { Miniflare } from 'miniflare';

const config = JSON.parse(readFileSync(new URL('../wrangler.jsonc', import.meta.url), 'utf8'));

let mf;
const key = 'worker-test-key';
const encodedKey = 'worker test+key';
const batchKeys = Array.from({ length: 6 }, (_, i) => `batch-key-${i}`);
const tokens = batchKeys.map((_, i) => (i + 1).toString(16).padStart(64, '0'));
const apnsPublicKey = `-----BEGIN PUBLIC KEY-----
MFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAEpjrNyZEsqBhFmbFBsRbP+KcNayJU
ldiAtfTPLtxuZKt+rqTsMhVo/RotxI3PXd7Au/kh0al6xACaMPP+7UaVfg==
-----END PUBLIC KEY-----`;
const pushes = [];
let activePushes = 0;
let maxActivePushes = 0;

function createWorker(deviceKeys = [key, encodedKey, ...batchKeys].join(',')) {
  return new Miniflare({
    enableDevRegistry: false,
    telemetry: { enabled: false },
    workers: [{
      config: {
        name: config.name,
        compatibilityDate: config.compatibility_date,
        manifest: {
          mainModule: 'index.js',
          modules: {
            'index.js': { type: 'esm', contents: readFileSync('build/index.js', 'utf8') },
            'index_bg.wasm': { type: 'wasm', contents: readFileSync('build/index_bg.wasm') },
          },
        },
        env: {
          bark: { type: 'kv', id: 'bark' },
          ...(deviceKeys === null ? {} : { DEVICE_KEY: { type: 'text', value: deviceKeys } }),
        },
      },
      dev: {
        outboundService: { type: 'fetcher', handler: async (request) => {
          assert.equal(new URL(request.url).origin, 'https://api.push.apple.com');
          const token = new URL(request.url).pathname.split('/').at(-1);
          pushes.push({ token, headers: request.headers, body: await request.json() });
          maxActivePushes = Math.max(maxActivePushes, ++activePushes);
          try {
            await setTimeout(token === tokens[0] ? 80 : 10);
            if (token === tokens[2]) {
              return new Response(JSON.stringify({ reason: 'BadDeviceToken' }), { status: 400 });
            }
            return new Response(null, { status: 200 });
          } finally {
            activePushes--;
          }
        } },
      },
    }],
  });
}

before(async () => {
  mf = createWorker();
  await mf.ready;
  const kv = await mf.getKVNamespace('bark');
  await Promise.all(batchKeys.map((key, i) => kv.put(`token:${key}`, JSON.stringify({
    token: tokens[i], device_type: i % 2 ? 'watchos' : 'ios', updated_at: Math.floor(Date.now() / 1000),
  }))));
});

after(async () => {
  await mf?.dispose();
});

async function request(path, init) {
  const response = await mf.dispatchFetch(`http://worker.test${path}`, init);
  const text = await response.text();
  let body;
  try { body = JSON.parse(text); } catch { body = text; }
  return { response, body };
}

test('ping and protected Bark probe return JSON without touching KV', async () => {
  const ping = await request('/ping');
  assert.equal(ping.response.status, 200);
  assert.equal(ping.body.code, 200);
  assert.equal(ping.body.message, 'pong');

  const probe = await request(`/${encodeURIComponent(key)}/ping`);
  assert.equal(probe.response.status, 200);
  assert.equal(probe.body.message, 'pong');

  const denied = await request('/wrong/ping');
  assert.equal(denied.response.status, 403);
  assert.equal(denied.body.code, 403);
});

test('register accepts JSON and path key overrides body key', async () => {
  const response = await request(`/${encodeURIComponent(key)}/register`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ device_key: 'wrong', device_token: 'ab'.repeat(32) }),
  });
  assert.equal(response.response.status, 200);
  assert.equal(response.body.data.device_key, key);

  const invalid = await request(`/${encodeURIComponent(key)}/register`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ device_token: 42 }),
  });
  assert.equal(invalid.response.status, 400);

  const kv = await mf.getKVNamespace('bark');
  const stored = await kv.get(`token:${key}`, 'json');
  assert.equal(stored.token, 'ab'.repeat(32));
  assert.equal(stored.device_type, 'ios');
  assert.ok(Math.abs(Date.now() / 1000 - stored.updated_at) < 5);
});

test('JSON request limit returns 413 before parsing', async () => {
  const response = await request('/push', {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: ' '.repeat(65537),
  });
  assert.equal(response.response.status, 413);
  assert.equal(response.body.code, 413);
});

test('registration rejects malformed bodies and empty or invalid tokens without changing KV', async () => {
  for (const body of ['{', '[]', 'null', '{}', '{"device_token":null}', '{"device_token":""}', '{"device_token":"abc"}', '{"device_token":"zz"}', JSON.stringify({device_token: 'aa'.repeat(81)}), JSON.stringify({device_token: 'aa', device_type: 'android'})]) {
    const result = await request(`/${key}/register`, {
      method: 'POST',
      headers: { 'content-type': 'application/json; charset=utf-8' },
      body,
    });
    assert.equal(result.response.status, 400, body);
  }
  const kv = await mf.getKVNamespace('bark');
  assert.equal((await kv.get(`token:${key}`, 'json')).token, 'ab'.repeat(32));
});

test('encoded path keys work for Bark probes and registration', async () => {
  const path = `/${encodeURIComponent(encodedKey).replace('%2B', '+')}`;
  const ping = await request(`${path}/ping`);
  assert.equal(ping.response.status, 200);
  const result = await request(`${path}/register?devicetoken=${'cd'.repeat(32)}&key=wrong`);
  assert.equal(result.response.status, 200);
  assert.equal(result.body.data.device_key, encodedKey);
});

test('APNs payload limit rejects large notifications before sending', async () => {
  const before = pushes.length;
  const result = await request('/push', {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ device_key: key, body: '中'.repeat(1500) }),
  });
  assert.equal(result.response.status, 413);
  assert.equal(pushes.length, before);
});

test('mixed iPhone and Watch batch retains order, limits concurrency and isolates failures', async () => {
  const start = pushes.length;
  maxActivePushes = 0;
  const result = await request('/push', {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ device_keys: batchKeys.join(', '), body: 'batch' }),
  });
  assert.equal(result.response.status, 200);
  assert.deepEqual(result.body.data.map((r) => r.device_key), batchKeys);
  assert.deepEqual(result.body.data.map((r) => r.code), [200, 200, 400, 200, 200, 200]);
  assert.match(result.body.data[2].message, /BadDeviceToken/);
  assert.ok(maxActivePushes > 1);
  assert.ok(maxActivePushes <= 4);
  const sent = pushes.slice(start);
  for (let i = 0; i < tokens.length; i++) {
    assert.equal(sent.find((push) => push.token === tokens[i]).headers.get('apns-topic'), i % 2 ? 'me.fin.bark.watch' : 'me.fin.bark');
  }
});

test('push signs a valid ES256 JWT, preserves APNs fields and reads fresh KV tokens', async () => {
  const kv = await mf.getKVNamespace('bark');
  // 在 Worker 外更新 KV，覆盖曾经读取过的设备，防止 isolate 缓存永久返回旧值。
  const token = 'ef'.repeat(32);
  await kv.put(`token:${batchKeys[0]}`, JSON.stringify({token, device_type: 'ios', updated_at: Math.floor(Date.now() / 1000)}));
  const result = await request('/push', {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({
      device_key: batchKeys[0], body: 'hello', level: 'passive', badge: 3,
      aps: { alert: 'override' }, ciphertext: 'encrypted', iv: 'nonce', group: 'tests',
    }),
  });
  assert.equal(result.response.status, 200);
  const push = pushes.at(-1);
  assert.equal(push.token, token);
  assert.equal(push.headers.get('apns-topic'), 'me.fin.bark');
  assert.equal(push.headers.get('apns-priority'), '5');
  assert.deepEqual(push.body.aps.alert, { body: 'hello' });
  assert.equal(push.body.aps.badge, 3);
  assert.equal(push.body.aps['interruption-level'], 'passive');
  assert.equal(push.body.ciphertext, 'encrypted');
  assert.equal(push.body.iv, 'nonce');
  assert.equal(push.body.ext, undefined);
  assert.equal(push.body.group, 'tests');
  assert.equal(push.body.aps['thread-id'], 'tests');
  assert.equal(push.body.aps.category, 'myNotificationCategory');
  assert.equal(push.body.aps.sound, '1107.caf');
  assert.equal(push.body.level, 'passive');
  assert.equal(push.body.device_key, undefined);

  const jwt = push.headers.get('authorization').slice('bearer '.length);
  const [header, claims, signature] = jwt.split('.');
  assert.deepEqual(JSON.parse(Buffer.from(header, 'base64url')), { alg: 'ES256', kid: 'LH4T9V5U4R' });
  const payload = JSON.parse(Buffer.from(claims, 'base64url'));
  assert.equal(payload.iss, '5U8LBRXG3A');
  assert.ok(Math.abs(Date.now() / 1000 - payload.iat) < 60);
  assert.ok(verify('sha256', Buffer.from(`${header}.${claims}`), {
    key: apnsPublicKey, dsaEncoding: 'ieee-p1363',
  }, Buffer.from(signature, 'base64url')));
});

function jsonPost(body) {
  return { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify(body) };
}

test('current Bark Watch registration selects its APNs topic and can refresh to iPhone', async () => {
  const token = '12'.repeat(32);
  const registered = await request(`/${key}/register?key=wrong&devicetoken=${token}&device_type=watchos`);
  assert.equal(registered.response.status, 200);
  assert.equal(registered.body.data.key, key);
  assert.equal(registered.body.data.device_type, 'watchos');
  const result = await request(`/${key}/Watch`);
  assert.equal(result.response.status, 200);
  assert.equal(pushes.at(-1).token, token);
  assert.equal(pushes.at(-1).headers.get('apns-topic'), 'me.fin.bark.watch');

  const refreshed = await request('/register', jsonPost({key, devicetoken: '34'.repeat(32), device_type: 'ios'}));
  assert.equal(refreshed.response.status, 200);
  const sent = await request(`/${key}/iPhone`);
  assert.equal(sent.response.status, 200);
  assert.equal(pushes.at(-1).token, '34'.repeat(32));
  assert.equal(pushes.at(-1).headers.get('apns-topic'), 'me.fin.bark');
});

test('soundUrl and encrypted payload fields reach the client with a visible fallback alert', async () => {
  const soundUrl = 'https://example.com/voice.caf';
  const result = await request('/push', jsonPost({
    device_key: key, ciphertext: 'cipher', iv: 'iv', soundUrl, sound: 'minuet.caf',
    level: 'critical', volume: '8', call: '1', markdown: '# Status',
    aps: { alert: 'override' }, device_token: 'must-not-leak', device_type: 'watchos',
  }));
  assert.equal(result.response.status, 200);
  const push = pushes.at(-1);
  assert.deepEqual(push.body.aps.alert, { body: 'Empty Message' });
  assert.equal(push.body.ciphertext, 'cipher');
  assert.equal(push.body.iv, 'iv');
  assert.equal(push.body.ext, undefined);
  assert.equal(push.body.soundUrl, soundUrl);
  assert.equal(push.body.aps.sound, 'minuet.caf');
  assert.equal(push.body.aps['interruption-level'], 'critical');
  assert.equal(push.body.level, 'critical');
  assert.equal(push.body.volume, '8');
  assert.equal(push.body.call, '1');
  assert.equal(push.body.markdown, '# Status');
  assert.equal(push.headers.get('apns-priority'), '10');
  assert.equal(push.headers.get('apns-topic'), 'me.fin.bark');
  assert.equal(push.body.device_token, undefined);
  assert.equal(push.body.device_type, undefined);
});

test('request merge precedence and path decoding preserve the intended notification', async () => {
  const result = await request(`/${key}/path-title/path-subtitle/path-body?title=query&body=query&badge=2`,
    jsonPost({device_key: 'wrong', title: 'JSON title', body: 'JSON body', badge: 7}));
  assert.equal(result.response.status, 200);
  assert.deepEqual(pushes.at(-1).body.aps.alert, {title: 'JSON title', subtitle: 'path-subtitle', body: 'JSON body'});
  assert.equal(pushes.at(-1).body.aps.badge, 7);

  const encoded = await request(`/${encodeURIComponent(encodedKey).replace('%2B', '+')}/a+b%2Fc%20%E4%B8%AD?badge=0`);
  assert.equal(encoded.response.status, 200);
  assert.equal(pushes.at(-1).body.aps.alert.body, 'a+b/c 中');
  assert.equal(pushes.at(-1).body.aps.badge, 0);
});

test('a forbidden batch member rejects the entire request before any push', async () => {
  const start = pushes.length;
  const result = await request('/push', jsonPost({device_keys: [key, 'wrong'], body: 'forbidden'}));
  assert.equal(result.response.status, 403);
  assert.equal(pushes.length, start);
});

test('explicit one-device batches return an array and empty batches do not fall back to a single key', async () => {
  const result = await request('/push', jsonPost({device_keys: [key], body: 'one'}));
  assert.equal(result.response.status, 200);
  assert.deepEqual(result.body.data, [{code: 200, message: 'success', device_key: key}]);
  const start = pushes.length;
  const empty = await request('/push', jsonPost({device_keys: [], device_key: key, body: 'empty'}));
  assert.equal(empty.response.status, 400);
  assert.equal(pushes.length, start);
});

test('unsupported methods, paths and content types return JSON without sending notifications', async () => {
  const start = pushes.length;
  for (const [path, init, status] of [
    [`/${key}/body`, {method: 'DELETE'}, 405],
    [`/${key}/a/b/c/d`, undefined, 404],
    [`/${key}/a/b/c/d/e`, undefined, 404],
    ['/', undefined, 404],
    ['/push', {method: 'POST', headers: {'content-type': 'text/plain'}, body: 'hello'}, 415],
  ]) {
    const result = await request(path, init);
    assert.equal(result.response.status, status);
    assert.equal(result.body.code, status);
    assert.match(result.response.headers.get('content-type'), /application\/json/);
    if (status === 405) assert.equal(result.response.headers.get('allow'), 'GET, POST');
  }
  assert.equal(pushes.length, start);
});

test('invalid typed fields and malformed JSON fail before APNs', async () => {
  const start = pushes.length;
  for (const fields of [{badge: -1}, {badge: 1.5}, {badge: '3'}, {level: 'unsupported'}, {device_keys: [1]}, {body: 42}]) {
    const result = await request('/push', jsonPost({device_key: key, ...fields}));
    assert.equal(result.response.status, 400, JSON.stringify(fields));
  }
  for (const body of ['{', '[]', 'null', '']) {
    const result = await request('/push', {method: 'POST', headers: {'content-type': 'application/json'}, body});
    assert.equal(result.response.status, 400);
  }
  assert.equal(pushes.length, start);
});

test('missing and empty DEVICE_KEY fail closed while the public probe remains available', async () => {
  for (const configured of [null, ' , ']) {
    const instance = createWorker(configured);
    try {
      const probe = await instance.dispatchFetch('http://worker.test/ping');
      assert.equal(probe.status, 200);
      const response = await instance.dispatchFetch(`http://worker.test/${key}/ping`);
      assert.equal(response.status, 500);
      assert.match((await response.json()).message, /DEVICE_KEY/);
    } finally {
      await instance.dispose();
    }
  }
});
