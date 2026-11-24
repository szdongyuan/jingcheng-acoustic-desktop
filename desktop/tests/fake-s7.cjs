const assert = require('node:assert/strict');
const net = require('node:net');
const { once } = require('node:events');
let writeSequence = 0;

function sized(value) {
  const bytes = Buffer.alloc(2);
  bytes.writeUInt16BE(value);
  return bytes;
}

function packet(body) {
  return Buffer.concat([Buffer.from([3, 0]), sized(body.length + 4), body]);
}

function ack(request, parameters, data = Buffer.alloc(0)) {
  const body = Buffer.concat([
    Buffer.from([2, 0xf0, 0x80, 0x32, 3, 0, 0]), request.subarray(7, 9),
    sized(parameters.length), sized(data.length), Buffer.from([0, 0]), parameters, data,
  ]);
  return packet(body);
}

async function fakeStation(memorySize = 160) {
  const memory = Buffer.alloc(memorySize);
  const dbs = new Map([[1, memory]]);
  const memoryFor = (db = 1) => {
    assert.ok(Number.isInteger(db) && db >= 1);
    let target = dbs.get(db);
    if (!target) {
      target = Buffer.alloc(memorySize);
      dbs.set(db, target);
    }
    return target;
  };
  const sockets = new Set();
  const writes = [];
  const writeTrace = [];
  const recordWrite = (write, db = 1) => {
    writes.push(write);
    writeTrace.push({ ...write, db, sequence: ++writeSequence });
  };
  let connectionCount = 0;
  let problem = null;
  let readCount = 0;
  let loseStartAcknowledgement = false;
  let loseCurrentReply = false;
  let lostCurrentReplies = 0;
  let failByteWrite = null;
  let heldByteAck = null;
  const setBit = (bitAddress, high, db = 1) => {
    const target = memoryFor(db);
    const mask = 1 << (bitAddress % 8);
    const index = Math.floor(bitAddress / 8);
    target[index] = high ? (target[index] | mask) : (target[index] & ~mask);
  };
  const bit = (address, db = 1, arrayGuard = undefined) => {
    const target = memoryFor(Array.isArray(arrayGuard) ? 1 : db);
    return (target[Math.floor(address / 8)] & (1 << (address % 8))) !== 0;
  };
  const setText = (offset, size, value, db = 1) => {
    const target = memoryFor(db);
    target.fill(0, offset, offset + size + 2);
    target[offset] = size;
    target[offset + 1] = Buffer.byteLength(value, 'ascii');
    assert.ok(target[offset + 1] <= size);
    target.write(value, offset + 2, size, 'ascii');
  };
  const text = (offset, db = 1, arrayGuard = undefined) => {
    const target = memoryFor(Array.isArray(arrayGuard) ? 1 : db);
    return target.toString('ascii', offset + 2, offset + 2 + target[offset + 1]);
  };
  const readFloat = (offset, db = 1) => memoryFor(db).readFloatBE(offset);
  const writeFloat = (offset, value, db = 1) => {
    memoryFor(db).writeFloatBE(value, offset);
  };
  for (const [offset, size] of [[4, 24], [32, 24], [60, 8], [72, 24], [104, 24]]) setText(offset, size, '');

  function respond(socket, body) {
    if (body[1] === 0xe0) {
      socket.write(packet(Buffer.from([9, 0xd0, 0, 1, 0, 7, 0, 0xc0, 1, 10])));
      return;
    }
    assert.deepEqual([...body.subarray(0, 5)], [2, 0xf0, 0x80, 0x32, 1]);
    const operation = body[13];
    if (operation === 0xf0) {
      socket.write(ack(body, Buffer.from([0xf0, 0, 0, 1, 0, 1, 0, 240])));
      return;
    }
    assert.equal(body[14], 1);
    const dbNumber = body.readUInt16BE(21);
    assert.ok(dbNumber >= 1);
    assert.equal(body[23], 0x84);
    const target = memoryFor(dbNumber);
    const format = body[18];
    const length = body.readUInt16BE(19);
    const address = body.readUIntBE(24, 3);
    const byte = Math.floor(address / 8);
    assert.ok(byte < target.length);
    assert.ok(format === 1 || (format === 2 && address % 8 === 0 && byte + length <= target.length));
    const parameters = Buffer.from([operation, 1]);
    if (operation === 4) {
      assert.equal(format, 2);
      assert.ok(length > 0);
      readCount += 1;
      if (loseCurrentReply && byte === 136 && length === 4) {
        loseCurrentReply = false;
        lostCurrentReplies += 1;
        socket.destroy();
        return;
      }
      socket.write(ack(body, parameters, Buffer.concat([
        Buffer.from([0xff, 4]), sized(length * 8), target.subarray(byte, byte + length),
      ])));
      return;
    }
    assert.equal(operation, 5);
    const payload = body.subarray(31);
    if (format === 1) {
      assert.deepEqual([...body.subarray(27, 31)], [0, 3, 0, 1]);
      assert.deepEqual([length, payload.length], [1, 1]);
      setBit(address, payload[0] !== 0, dbNumber);
      recordWrite({ kind: 'bit', address, value: payload[0] !== 0 }, dbNumber);
      if (loseStartAcknowledgement && address === 0 && payload[0] === 0) {
        loseStartAcknowledgement = false;
        socket.destroy();
        return;
      }
    } else {
      assert.equal(body.readUInt16BE(29), length * 8);
      assert.equal(payload.length, length);
      const failure = failByteWrite?.byte === byte ? failByteWrite.kind : null;
      if (failure) failByteWrite = null;
      if (failure === 'refuse') {
        socket.write(ack(body, parameters, Buffer.from([0x05])));
        return;
      }
      payload.copy(target, byte);
      recordWrite({ kind: 'bytes', byte, length }, dbNumber);
      if (failure === 'lose') {
        socket.destroy();
        return;
      }
      if (heldByteAck?.byte === byte && !heldByteAck.received) {
        heldByteAck.received = true;
        heldByteAck.reply = { socket, bytes: ack(body, parameters, Buffer.from([0xff])) };
        return;
      }
    }
    socket.write(ack(body, parameters, Buffer.from([0xff])));
  }

  const server = net.createServer(socket => {
    connectionCount += 1;
    sockets.add(socket);
    socket.on('close', () => sockets.delete(socket));
    socket.on('error', () => {});
    let remaining = Buffer.alloc(0);
    socket.on('data', chunk => {
      try {
        remaining = Buffer.concat([remaining, chunk]);
        while (remaining.length >= 4) {
          assert.deepEqual([...remaining.subarray(0, 2)], [3, 0]);
          const length = remaining.readUInt16BE(2);
          assert.ok(length >= 7 && length <= 487);
          if (remaining.length < length) return;
          respond(socket, remaining.subarray(4, length));
          remaining = remaining.subarray(length);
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
    port: server.address().port, bit, setBit, text, setText, readFloat, writeFloat, memoryFor, memory, writes, writeTrace,
    get connectionCount() { return connectionCount; },
    get activeConnections() { return sockets.size; },
    get problem() { return problem; },
    get readCount() { return readCount; },
    get lostCurrentReplies() { return lostCurrentReplies; },
    loseNextCurrentReply: () => { loseCurrentReply = true; },
    loseNextStartAcknowledgement: () => { loseStartAcknowledgement = true; },
    loseNextByteWriteAcknowledgement: byte => { failByteWrite = { byte, kind: 'lose' }; },
    refuseNextByteWrite: byte => { failByteWrite = { byte, kind: 'refuse' }; },
    holdNextByteWriteAcknowledgement(byte) {
      assert.equal(heldByteAck, null);
      const gate = { byte, received: false, reply: null };
      heldByteAck = gate;
      return {
        get received() { return gate.received; },
        release() {
          if (heldByteAck !== gate) return false;
          heldByteAck = null;
          if (!gate.reply || gate.reply.socket.destroyed) return false;
          gate.reply.socket.write(gate.reply.bytes);
          return true;
        },
      };
    },
    dropConnections: () => { for (const socket of sockets) socket.destroy(); },
    close: () => new Promise((resolve, reject) => {
      for (const socket of sockets) socket.destroy();
      server.close(error => error ? reject(error) : resolve());
    }),
  };
}

module.exports = { fakeStation };
