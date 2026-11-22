const { test } = require('node:test');
const assert = require('node:assert/strict');
const net = require('node:net');
const { once } = require('node:events');
const { standbyStation } = require('./develop-s7-standby-fixture.cjs');

function packet(body) {
  const header = Buffer.from([3, 0, 0, body.length + 4]);
  return Buffer.concat([header, body]);
}

async function handshake(station) {
  const socket = net.createConnection({ host: '127.0.0.1', port: station.port });
  await once(socket, 'connect');
  socket.write(packet(Buffer.from([17, 0xe0, 0, 0, 0, 1, 0, 0xc0, 1, 10,
    0xc1, 2, 1, 0, 0xc2, 2, 1, 1])));
  await once(socket, 'data');
  socket.write(packet(Buffer.from([2, 0xf0, 0x80, 0x32, 1, 0, 0, 0, 1,
    0, 8, 0, 0, 0xf0, 0, 0, 1, 0, 1, 1, 0xe0])));
  await once(socket, 'data');
  return socket;
}

test('standby simulator records exact handshake and rejects DB reads and writes', async () => {
  for (const operation of [4, 5]) {
    const station = await standbyStation();
    let socket;
    try {
      socket = await handshake(station);
      assert.deepEqual(station.messages.map(message => message.kind), ['cotp', 'setup']);
      socket.write(packet(Buffer.from([2, 0xf0, 0x80, 0x32, 1, 0, 0, 0, 2, 0, 1, 0, 0, operation])));
      await once(socket, 'close');
      assert.match(station.problem.message, /非握手/);
      assert.equal(station.messages[2].kind, 'unexpected');
      assert.ok(station.chunks.length >= 3);
    } finally {
      socket?.destroy();
      await station.close();
    }
  }
});
