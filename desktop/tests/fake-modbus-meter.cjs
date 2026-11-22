const assert = require('node:assert/strict');
const net = require('node:net');
const { once } = require('node:events');

async function fakeModbusMeter() {
  const sockets = new Set();
  const requests = [];
  let held = false;
  let heldRequests = 0;
  let problem = null;

  function answer(socket, frame) {
    assert.equal(frame.readUInt16BE(2), 0);
    assert.equal(frame.readUInt16BE(4), 6);
    assert.equal(frame.length, 12);
    const unit = frame[6];
    const functionCode = frame[7];
    const address = frame.readUInt16BE(8);
    const count = frame.readUInt16BE(10);
    assert.ok(functionCode === 3 || functionCode === 4);
    assert.ok(count >= 1 && count <= 4);
    requests.push({ unit, functionCode, address, count });
    if (held) {
      heldRequests += 1;
      return;
    }
    const header = Buffer.from(frame.subarray(0, 7));
    if (requests.length === 6) {
      header.writeUInt16BE(3, 4);
      socket.write(Buffer.concat([header, Buffer.from([functionCode | 0x80, 2])]));
      return;
    }
    const payload = Buffer.alloc(2 + count * 2);
    payload[0] = functionCode;
    payload[1] = count * 2;
    payload.writeUInt16BE(requests.length % 2 === 0 ? 0x1027 : 0, 2);
    header.writeUInt16BE(payload.length + 1, 4);
    socket.write(Buffer.concat([header, payload]));
  }

  const server = net.createServer(socket => {
    sockets.add(socket);
    socket.on('close', () => sockets.delete(socket));
    socket.on('error', () => {});
    let remaining = Buffer.alloc(0);
    socket.on('data', chunk => {
      try {
        remaining = Buffer.concat([remaining, chunk]);
        while (remaining.length >= 7) {
          const size = remaining.readUInt16BE(4);
          assert.equal(size, 6);
          if (remaining.length < 6 + size) return;
          answer(socket, remaining.subarray(0, 6 + size));
          remaining = remaining.subarray(6 + size);
        }
      } catch (error) {
        problem = error;
        socket.destroy();
      }
    });
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  return {
    port: server.address().port,
    requests,
    get problem() { return problem; },
    get heldRequests() { return heldRequests; },
    holdReplies: () => { held = true; },
    close: () => new Promise((resolve, reject) => {
      for (const socket of sockets) socket.destroy();
      server.close(error => error ? reject(error) : resolve());
    }),
  };
}

module.exports = { fakeModbusMeter };
