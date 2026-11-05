import { test, after, before } from 'node:test';
import assert from 'node:assert/strict';
import { verify } from 'node:crypto';
import { setTimeout } from 'node:timers/promises';
import { Miniflare, convertV4MiniflareOptions } from 'miniflare';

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

before(async () => {
  mf = new Miniflare(convertV4MiniflareOptions({
    compatibilityDate: '2026-10-01',
    modules: [
      { type: 'ESModule', path: 'build/index.js' },
      { type: 'CompiledWasm', path: 'build/index_bg.wasm' },
    ],
    kvNamespaces: ['bark'],
    bindings: { DEVICE_KEY: [key, encodedKey, ...batchKeys].join(',') },
    outboundService: async (request) => {
      assert.equal(new URL(request.url).origin, 'https://api.push.apple.com');
      const token = new URL(request.url).pathname.split('/').at(-1);
      pushes.push({ token, headers: request.headers, body: await request.json() });
      maxActivePushes = Math.max(maxActivePushes, ++activePushes);
      try {
        // 让各项按不同耗时完成，验证并发上限及结果排序。
        await setTimeout(token === tokens[0] ? 80 : 10);
        if (token === tokens[2]) {
          return new Response(JSON.stringify({ reason: 'BadDeviceToken' }), { status: 400 });
        }
        return new Response(null, { status: 200 });
      } finally {
        activePushes--;
      }
    },
  }));
  await mf.ready;
  const kv = await mf.getKVNamespace('bark');
  await Promise.all(batchKeys.map((key, i) => kv.put(`token:${key}`, tokens[i])));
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

  const stored = await request(`/register?device_key=${encodeURIComponent(key)}`);
  assert.equal(stored.response.status, 200);
  assert.equal(stored.body.data.device_token, 'ab'.repeat(32));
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
  for (const body of ['{', '[]', 'null', '{"device_token":null}', '{"device_token":""}', '{"device_token":"abc"}', '{"device_token":"zz"}']) {
    const result = await request(`/${key}/register`, {
      method: 'POST',
      headers: { 'content-type': 'application/json; charset=utf-8' },
      body,
    });
    assert.equal(result.response.status, 400, body);
  }
  const kv = await mf.getKVNamespace('bark');
  assert.equal(await kv.get(`token:${key}`), 'ab'.repeat(32));
});

test('encoded path keys work for Bark probes and registration', async () => {
  const path = `/${encodeURIComponent(encodedKey)}`;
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

test('batch sends concurrently, retains input order and isolates device failures', async () => {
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
});

test('push signs a valid ES256 JWT, preserves APNs fields and reads fresh KV tokens', async () => {
  const kv = await mf.getKVNamespace('bark');
  // 在 Worker 外更新 KV，覆盖曾经读取过的设备，防止 isolate 缓存永久返回旧值。
  const token = 'ef'.repeat(32);
  await kv.put(`token:${batchKeys[0]}`, token);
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
  assert.deepEqual(push.body.ext, { ciphertext: 'encrypted', iv: 'nonce' });
  assert.equal(push.body.group, 'tests');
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
