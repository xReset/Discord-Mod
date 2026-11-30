const Module = require("module");

const HEXED_APP_ID = "1481673931630055622";
const MAX_HANDSHAKE = 4096;
const RPC_IPC_MODULE = /[\\/]discord_rpc[\\/]RPCIPC\.js$/i;

// Discord IPC starts with a little-endian opcode and byte count, followed by JSON.
// Inspect only the first frame; replay original chunks unchanged for other apps.
function filterHandshake(socket, onBlocked) {
  const emit = socket.emit;
  let chunks = [];
  let size = 0;
  let expected;

  function allow() {
    delete socket.emit;
    for (const chunk of chunks) emit.call(socket, "data", chunk);
    chunks = [];
  }

  socket.emit = function (event, chunk) {
    if (event === "close") delete socket.emit;
    if (event !== "data") return emit.apply(this, arguments);
    chunks.push(chunk);
    size += chunk.length;
    if (size < 8) return true;
    if (expected === undefined) {
      const header = chunks[0].length >= 8 ? chunks[0] : Buffer.concat(chunks);
      const length = header.readUInt32LE(4);
      if (header.readUInt32LE(0) !== 0 || length > MAX_HANDSHAKE) {
        allow();
        return true;
      }
      expected = 8 + length;
    }
    if (size < expected) return true;
    const frame = chunks.length === 1 ? chunks[0] : Buffer.concat(chunks);
    let clientId;
    try {
      clientId = JSON.parse(frame.toString("utf8", 8, expected))?.client_id;
    } catch (e) {}
    if (clientId !== HEXED_APP_ID) {
      allow();
    } else {
      delete socket.emit;
      chunks = [];
      socket.destroy();
      onBlocked();
    }
    return true;
  };
}

let installed = false;
function installRpcFilter(log) {
  if (installed) return;
  installed = true;
  const load = Module._load;
  let announced = false;
  Module._load = function (request, parent) {
    const original = load.apply(this, arguments);
    if (request !== "net" || !RPC_IPC_MODULE.test(parent?.filename || "")) return original;
    log("[DCMod] Hexed Rich Presence filter active (Discord IPC)");
    return {
      ...original,
      createServer(onConnection) {
        return original.createServer((socket) => {
          filterHandshake(socket, () => {
            if (announced) return;
            announced = true;
            log("[DCMod] blocked Hexed Rich Presence handshake (" + HEXED_APP_ID + ")");
          });
          onConnection(socket);
        });
      },
    };
  };
}

module.exports = { installRpcFilter };
