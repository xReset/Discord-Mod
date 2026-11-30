const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const vm = require("node:vm");
const path = require("node:path");
const source = fs.readFileSync(path.join(__dirname, "../src/renderer/renderer.js"), "utf8");

function discover(exports) {
  const locale = new Proxy({}, { get: (_, key) => typeof key === "string" ? () => ({ locale: "en", ast: [] }) : undefined });
  const context = vm.createContext({
    _MessageFetch: null,
    findByPropsAll: () => locale,
    allRequires: () => [{ c: { locale: { exports: locale }, action: { exports } } }],
  });
  const start = source.indexOf("  function _fetchAction()");
  const end = source.indexOf("  function _warmChannel(", start);
  vm.runInContext(source.slice(start, end), context);
  return context._fetchAction();
}

test("fetch discovery rejects translation proxy and finds named action export", () => {
  const action = { fetchMessages() {} };
  assert.equal(discover({ Z: action }), action);
});

test("fetch discovery reports unavailable instead of calling translation proxy", () => {
  assert.equal(discover({}), null);
});

test("fetch discovery tolerates throwing exports before valid action", () => {
  const action = { fetchMessages() {} };
  const exports = { get broken() { throw new Error("uninitialized"); }, Z: action };
  assert.equal(discover(exports), action);
});
