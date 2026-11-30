const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const vm = require("node:vm");
const path = require("node:path");
const source = fs.readFileSync(path.join(__dirname, "../src/renderer/renderer.js"), "utf8");

test("MessageStore discovery rejects locale exports and finds named store", () => {
  const locale = { getMessage() {}, getMessages: () => ({ locale: "en", ast: [] }) };
  const store = { getName: () => "MessageStore", getMessage() {}, getMessages: () => ({ length: 50 }) };
  const context = vm.createContext({
    _MessageStore: null,
    findByPropsAll: () => locale,
    allRequires: () => [{ c: { a: { exports: locale }, b: { exports: { Z: store } } } }],
  });
  const start = source.indexOf("  function _msgStore()");
  const end = source.indexOf("  function _selfId()", start);
  vm.runInContext(source.slice(start, end), context);
  assert.equal(context._msgStore(), store);
  assert.equal(context._msgStore(), store, "cache the validated store");
});

function fetchHarness(bundle) {
  const calls = [], pending = new Map();
  let timerId = 0;
  const store = { getMessages: () => bundle };
  const action = { fetchMessages: (opts) => { calls.push(opts); return Promise.resolve(); } };
  const context = vm.createContext({
    _settings: { retain: true, prefetch: true }, _msgStore: () => store,
    findByPropsAll: () => action, DEBUG: false, log() {}, warn() {},
    allRequires: () => [{ c: { action: { exports: action } } }],
    location: { pathname: "/channels/@me/123" },
    setTimeout: (fn) => { pending.set(++timerId, fn); return timerId; },
    clearTimeout: (id) => pending.delete(id),
  });
  const start = source.indexOf("  let _retain =");
  const end = source.indexOf("  function installHoverPrefetch()", start);
  vm.runInContext(source.slice(start, end), context);
  return { context, calls, flush() { for (const [id, fn] of pending) { pending.delete(id); fn(); } } };
}

test("channel return does not fetch inside the Flux dispatch", () => {
  const h = fetchHarness({ length: 0 });
  h.context._onChannelSelect({ channelId: "123" });
  h.context._onChannelSelect({ channelId: "123" });
  assert.equal(h.calls.length, 0, "let native channel selection finish first");
  h.flush();
  assert.equal(h.calls.length, 1);
});

test("short cached channels do not trigger redundant return or hover loads", () => {
  const h = fetchHarness({ length: 3 });
  h.context._onChannelSelect({ channelId: "456" });
  h.context._onChannelSelect({ channelId: "456" });
  h.context._prefetchChannel("456");
  h.flush();
  assert.equal(h.calls.length, 0);
});

test("channel return does not duplicate native in-flight loads", () => {
  const h = fetchHarness({ length: 0, loading: true });
  h.context._onChannelSelect({ channelId: "123" });
  h.context._onChannelSelect({ channelId: "123" });
  h.flush();
  assert.equal(h.calls.length, 0);
});

test("hover and return share one bounded warm-fetch", () => {
  const h = fetchHarness({ length: 0 });
  h.context._prefetchChannel("456");
  h.context.location.pathname = "/channels/@me/456";
  h.context._onChannelSelect({ channelId: "456" });
  h.context._onChannelSelect({ channelId: "456" });
  h.flush();
  assert.equal(h.calls.length, 1);
});

test("unknown cache shape does not trigger speculative loads", () => {
  const h = fetchHarness({ locale: "en", ast: [] });
  h.context._prefetchChannel("456");
  assert.equal(h.calls.length, 0);
});

test("rapid channel switches cancel obsolete return fetches", () => {
  const h = fetchHarness({ length: 0 });
  h.context._onChannelSelect({ channelId: "123" });
  h.context._onChannelSelect({ channelId: "123" });
  h.context.location.pathname = "/channels/@me/456";
  h.context._onChannelSelect({ channelId: "456" });
  h.flush();
  assert.equal(h.calls.length, 0);
});
