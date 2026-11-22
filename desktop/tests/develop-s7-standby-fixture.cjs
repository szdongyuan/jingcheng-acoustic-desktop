'use strict';

// A deliberately tiny loopback-only S7 peer. Every inbound TPKT is recorded;
// only COTP connection and S7 setup are accepted. In particular even a failed
// or malformed DB request is evidence against the passive-standby contract.
const assert = require('node:assert/strict');
const net = require('node:net');
const { once } = require('node:events');

function packet(body) {
  const header = Buffer.alloc(4);
  header[0] = 3;
  header.writeUInt16BE(body.length + 4, 2);
  return Buffer.concat([header, body]);
}

async function standbyStation({ rack = 0, slot = 1 } = {}) {
  const messages = [];
  const chunks = [];
  const sockets = new Set();
  let problem = null;
  let connections = 0;
  const server = net.createServer(socket => {
    connections += 1;
    sockets.add(socket);
    socket.on('close', () => {
      sockets.delete(socket);
      if (remaining.length && !problem) problem = new Error('truncated inbound TPKT on closed socket');
    });
    socket.on('error', () => {});
    let remaining = Buffer.alloc(0);
    let stage = 'cotp';
    socket.on('data', bytes => {
      try {
        chunks.push(bytes.toString('hex'));
        assert.ok(chunks.length <= 1000, 'unexpected unbounded PLC input');
        remaining = Buffer.concat([remaining, bytes]);
        while (remaining.length >= 4) {
          assert.deepEqual([...remaining.subarray(0, 2)], [3, 0]);
          const length = remaining.readUInt16BE(2);
          assert.ok(length >= 7 && length <= 487, 'invalid TPKT length');
          if (remaining.length < length) return;
          const body = remaining.subarray(4, length);
          remaining = remaining.subarray(length);
          const entry = { kind: 'unexpected', hex: body.toString('hex') };
          messages.push(entry);
          assert.ok(messages.length <= 1000, 'unexpected unbounded PLC messages');
          if (stage === 'cotp') {
            assert.deepEqual([...body], [17, 0xe0, 0, 0, 0, 1, 0, 0xc0, 1, 10,
              0xc1, 2, 1, 0, 0xc2, 2, 1, (rack << 5) | slot]);
            entry.kind = 'cotp';
            stage = 'setup';
            socket.write(packet(Buffer.from([9, 0xd0, 0, 1, 0, 7, 0, 0xc0, 1, 10])));
          } else if (stage === 'setup') {
            assert.equal(body.length, 21);
            assert.deepEqual([...body.subarray(0, 7)], [2, 0xf0, 0x80, 0x32, 1, 0, 0]);
            assert.deepEqual([...body.subarray(9)], [0, 8, 0, 0, 0xf0, 0, 0, 1, 0, 1, 1, 0xe0]);
            entry.kind = 'setup';
            stage = 'idle';
            socket.write(packet(Buffer.concat([
              Buffer.from([2, 0xf0, 0x80, 0x32, 3, 0, 0]), body.subarray(7, 9),
              Buffer.from([0, 8, 0, 0, 0, 0, 0xf0, 0, 0, 1, 0, 1, 0, 240]),
            ])));
          } else {
            throw new Error('待机连接发送了非握手 S7 消息（禁止读取、写入及复位）');
          }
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
    messages, chunks,
    get problem() { return problem; },
    get connections() { return connections; },
    get activeConnections() { return sockets.size; },
    dropConnections() { for (const socket of sockets) socket.destroy(); },
    close() { return new Promise((resolve, reject) => {
      for (const socket of sockets) socket.destroy();
      server.close(error => error ? reject(error) : resolve());
    }); },
  };
}

module.exports = { standbyStation };
