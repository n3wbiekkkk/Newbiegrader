const assert = require("node:assert/strict");
const { test } = require("node:test");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const code = fs.readFileSync(path.join(__dirname, "../static/app.js"), "utf8");

function runSlice(context, start, end) {
  const a = code.indexOf(start);
  const b = code.indexOf(end, a + start.length);
  assert.ok(a >= 0 && b > a, start);
  vm.runInContext(code.slice(a, b), context);
}

function fixture() {
  let expire;
  const requests = [];
  const state = { user: { email: "a@example.invalid" }, myBest: {}, myBestStatus: "idle" };
  const js = vm.createContext({
    state, AbortController, setTimeout: (fn, ms) => { assert.equal(ms, 10000); expire = fn; return 1; },
    clearTimeout() {}, document: { querySelector: (q) => q === "#view-tasks.active" },
    renderTasksTable() { void js.fetchMyBest(); },
    apiFetch: (url, options) => new Promise((resolve, reject) => {
      options.signal.addEventListener("abort", () => reject(new Error("aborted")));
      requests.push({ url, resolve, reject, signal: options.signal });
    }),
    scoreCls: () => "score", esc: String, icon: () => "",
  });
  vm.runInContext('const MINE_HISTORY = "mine=true";', js);
  runSlice(js, "function taskScoreHtml(", "function clearCatalogFilter(");
  runSlice(js, "const MY_BEST_LIMIT", "/* ---------------- archive");
  runSlice(js, "function resetMyBest()", "function clearMemberWorkspace()");
  return { js, state, requests, expire: () => expire() };
}

test("score errors stop automatic requests, remain unknown and allow retry", async () => {
  const f = fixture();
  const running = f.js.fetchMyBest();
  await f.js.fetchMyBest();
  assert.equal(f.requests.length, 1);
  assert.equal(f.requests[0].url, "/api/history?limit=100&mine=true");
  f.requests[0].reject(new Error("temporary error"));
  await running;
  assert.equal(f.state.myBestStatus, "error");
  assert.equal(f.requests.length, 1, "rerender must not retry");
  assert.match(f.js.taskScoreHtml("a"), /โหลดผลไม่ได้/);
  f.js.resetMyBest();
  const retry = f.js.fetchMyBest();
  f.requests[1].resolve({ configured: true, submissions: [
    {problem:"a",score:40},{problem:"a",score:100},{problem:"b",score:0},
    {problem:"c",score:100,contest_id:"contest"}
  ] });
  await retry;
  assert.match(f.js.taskScoreHtml("a"), /ผ่านแล้ว/);
  assert.match(f.js.taskScoreHtml("b"), /0.*100/);
  assert.match(f.js.taskScoreHtml("c"), /ยังไม่ได้ลอง/);
  assert.match(f.js.taskScoreHtml("untouched"), /ยังไม่ได้ลอง/);
});

test("timeout aborts a hanging score request rather than leaving loading forever", async () => {
  const f = fixture();
  const running = f.js.fetchMyBest();
  f.expire();
  await running;
  assert.equal(f.requests.length, 1);
  assert.equal(f.requests[0].signal.aborted, true);
  assert.equal(f.state.myBestStatus, "error");
});

test("identity invalidation aborts previous request and a fresh account cannot see old scores", async () => {
  const f = fixture();
  const old = f.js.fetchMyBest();
  f.js.resetMyBest();
  f.state.user = { email: "b@example.invalid" };
  const current = f.js.fetchMyBest();
  f.requests[0].resolve({ configured:true, submissions:[{problem:"private",score:100}] });
  f.requests[1].resolve({ configured:true, submissions:[] });
  await Promise.all([old,current]);
  assert.equal(f.requests[0].signal.aborted, true);
  assert.equal(f.state.myBestStatus, "ready");
  assert.equal(f.state.myBest.private, undefined);
});

test("capped history must not mark unseen results as never attempted", async () => {
  const f = fixture();
  const current = f.js.fetchMyBest();
  f.requests[0].resolve({configured:true,submissions:Array.from({length:100},()=>({problem:"a",score:20}))});
  await current;
  assert.match(f.js.taskScoreHtml("old"), /ไม่พบในผลล่าสุด/);
  assert.doesNotMatch(f.js.taskScoreHtml("old"), /ยังไม่ได้ลอง/);
});
