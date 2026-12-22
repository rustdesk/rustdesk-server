// Run against an isolated hbbs/hbbr with temporary keys and database.
const assert = require('node:assert/strict');
const { once } = require('node:events');
const { readFileSync } = require('node:fs');
const { randomBytes, randomUUID } = require('node:crypto');
const WebSocket = require(process.env.WS_MODULE || 'ws');
const base = Number(process.env.HBBS_TEST_PORT || 32116);
const key = readFileSync('id_ed25519.pub', 'utf8').trim();
const relay = 'relay.example.invalid:21117';
const clientIp = '192.0.2.15';
const controllerIp = process.env.HBBS_TEST_CONTROLLER_IP || clientIp;
const clients = [];

function varint(n) {
  const bytes = [];
  while (n > 127) { bytes.push((n & 127) | 128); n >>>= 7; }
  return Buffer.from([...bytes, n]);
}
function field(tag, value) {
  if (typeof value === 'number') return Buffer.concat([varint(tag * 8), varint(value)]);
  const bytes = Buffer.from(value);
  return Buffer.concat([varint(tag * 8 + 2), varint(bytes.length), bytes]);
}
function fields(bytes) {
  let i = 0;
  const result = new Map();
  function number() {
    let n = 0;
    for (let shift = 0; shift < 35 && i < bytes.length; shift += 7) {
      const octet = bytes[i++];
      n += (octet & 127) * 2 ** shift;
      if (!(octet & 128)) return n;
    }
    throw Error('truncated varint');
  }
  while (i < bytes.length) {
    const tag = number();
    if ((tag & 7) === 0) result.set(tag >> 3, number());
    else if ((tag & 7) === 2) {
      const length = number();
      assert.ok(i + length <= bytes.length);
      result.set(tag >> 3, bytes.subarray(i, i += length));
    } else throw Error(`unexpected wire type ${tag & 7}`);
  }
  return result;
}
function envelope(tag, ...pairs) {
  return field(tag, Buffer.concat(pairs.map(([id, value]) => field(id, value))));
}
async function connect(port, ip = clientIp) {
  const ws = new WebSocket(`ws://127.0.0.1:${port}`, {
    headers: ip ? { 'X-Real-IP': ip } : {},
    handshakeTimeout: 3000,
  });
  clients.push(ws);
  await once(ws, 'open');
  return ws;
}
function next(ws) {
  return new Promise((resolve, reject) => {
    function message(data) {
      if (!data.length) { ws.send(Buffer.alloc(0)); return; }
      detach();
      resolve(data);
    }
    function close() { detach(); reject(Error('WebSocket closed before response')); }
    function detach() { ws.off('message', message); ws.off('close', close); }
    ws.on('message', message);
    ws.on('close', close);
  });
}
async function exchange(ws, message) {
  const result = next(ws);
  ws.send(message);
  return fields(await result);
}

const timeout = setTimeout(() => {
  console.error('WSS integration test timed out');
  process.exit(1);
}, 16000);
(async () => {
  const id = '812345678';
  const uuid = randomBytes(16);
  const pk = randomBytes(32);
  const enrollment = envelope(15, [1, id], [2, uuid], [3, pk]);
  const noProxyHeader = await connect(base + 2, null);
  assert.equal(fields((await exchange(noProxyHeader, enrollment)).get(16)).get(1), 6);
  noProxyHeader.close();

  async function online(peers) {
    const monitor = await connect(base + 2, controllerIp);
    const result = await exchange(monitor, envelope(23, [1, '845678901'], ...peers.map(peer => [2, peer])));
    monitor.close();
    return fields(result.get(24)).get(1);
  }

  const desktop = await connect(base + 2);
  const confirmation = fields((await exchange(desktop, enrollment)).get(16));
  assert.equal(confirmation.get(1) ?? 0, 0);
  assert.equal(confirmation.get(2), 30);
  const unknown = 'unknown-device';
  assert.deepEqual(await online([id, ...Array(7).fill(unknown), id]), Buffer.from([128, 128]));

  const untrustedMonitor = await connect(base + 2, null);
  let denied = once(untrustedMonitor, 'close');
  untrustedMonitor.once('message', () => assert.fail('Status returned without a trusted proxy header'));
  untrustedMonitor.send(envelope(23, [2, id]));
  await denied;

  const oversizedMonitor = await connect(base + 2, controllerIp);
  denied = once(oversizedMonitor, 'close');
  oversizedMonitor.once('message', () => assert.fail('Oversized status request was answered'));
  oversizedMonitor.send(envelope(23, ...Array.from({length: 129}, () => [2, id])));
  await denied;

  const impostor = await connect(base + 2);
  const replacement = envelope(15, [1, id], [2, uuid], [3, randomBytes(32)]);
  assert.equal(fields((await exchange(impostor, replacement)).get(16)).get(1), 2);
  impostor.close();

  const wrongController = await connect(base + 2);
  const deniedPunch = await exchange(wrongController, envelope(8, [1, id], [3, 'wrong']));
  assert.equal(fields(deniedPunch.get(11)).get(3), 3);
  wrongController.close();

  const controller = await connect(base + 2, controllerIp);
  const incoming = next(desktop);
  const response = next(controller);
  controller.send(envelope(8, [1, id], [3, key]));
  const invitation = fields(fields(await incoming).get(9));
  assert.equal(invitation.get(2).toString(), relay);
  assert.equal(invitation.get(3), 2); // Force relay.
  const session = randomUUID();
  const signal = await connect(base + 2); // Simulate another connection from the same CGNAT IP.
  signal.send(envelope(19, [1, invitation.get(1)], [2, session], [3, relay], [4, id], [7, '1.4.6']));
  const answer = fields(fields(await response).get(19));
  assert.equal(answer.get(2).toString(), session);
  assert.equal(answer.get(3).toString(), relay);
  assert.ok(answer.get(5).length > pk.length, 'Return the existing server-signed peer identity');
  signal.close();
  controller.close();

  const uninvited = await connect(base + 3);
  const rejected = once(uninvited, 'close');
  uninvited.send(envelope(18, [2, randomUUID()], [6, 'wrong']));
  await rejected;
  const a = await connect(base + 3);
  a.send(envelope(18, [2, session], [6, key]));
  const b = await connect(base + 3);
  b.send(envelope(18, [2, session], [6, key]));
  const packet = Buffer.from('relay data');
  const forwarded = next(b);
  a.send(packet);
  assert.deepEqual(await forwarded, packet);

  const disconnected = once(desktop, 'close');
  desktop.close();
  await disconnected;
  const another = await connect(base + 2, controllerIp);
  const offline = await exchange(another, envelope(8, [1, id], [3, key]));
  assert.equal(fields(offline.get(11)).get(3), 2);
  assert.deepEqual(await online([id, unknown]), Buffer.from([0]));
  console.log(`PASS: registration, key pinning, online status, signalling (${controllerIp === clientIp ? 'shared address' : 'different addresses'}), relay gate and forwarding, offline cleanup`);
})().catch(err => {
  console.error(err);
  process.exitCode = 1;
}).finally(() => {
  clearTimeout(timeout);
  clients.forEach(ws => ws.terminate());
});
