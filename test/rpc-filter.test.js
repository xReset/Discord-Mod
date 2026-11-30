const assert = require("node:assert/strict");
const { once } = require("node:events");
const { createRequire } = require("node:module");
const net = require("node:net");
const { tmpdir } = require("node:os");
const path = require("node:path");
const { test } = require("node:test");
const { installRpcFilter } = require("../src/rpc-filter");

function handshake(clientId) {
  const data = Buffer.from(JSON.stringify({ v: 1, client_id: clientId }));
  const header = Buffer.alloc(8);
  header.writeUInt32LE(data.length, 4);
  return Buffer.concat([header, data]);
}

test("Discord IPC rejects Hexed and leaves other apps and other servers alone", { timeout: 5000 }, async (t) => {
  const messages = [];
  installRpcFilter((message) => messages.push(message));
  assert.equal(require("net"), net);
  const nativeRequire = createRequire(path.join(tmpdir(), "discord_rpc", "RPCIPC.js"));
  const rpcNet = nativeRequire("net");
  assert.notEqual(rpcNet, net);

  const echo = rpcNet.createServer((socket) => socket.pipe(socket));
  t.after(() => echo.close());
  const opened = once(echo, "listening");
  echo.listen(0, "127.0.0.1");
  await opened;

  async function send(first, second) {
    const client = net.connect(echo.address().port, "127.0.0.1");
    t.after(() => client.destroy());
    const received = [];
    client.on("data", (data) => received.push(data));
    const closed = once(client, "close");
    await once(client, "connect");
    client.write(first);
    await new Promise(setImmediate);
    client.end(second);
    await closed;
    return Buffer.concat(received);
  }

  const hexed = handshake("1481673931630055622");
  const vrchat = handshake("1366854478250381462");
  const extra = Buffer.from("later bytes");
  assert.deepEqual(await send(hexed.subarray(0, 4), Buffer.concat([hexed.subarray(4), extra])), Buffer.alloc(0));
  assert.deepEqual(await send(vrchat.subarray(0, 10), Buffer.concat([vrchat.subarray(10), extra])), Buffer.concat([vrchat, extra]));
  assert.match(messages[0], /filter active/);
  assert.match(messages[1], /blocked Hexed/);
});
