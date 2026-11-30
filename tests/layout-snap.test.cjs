const assert = require("node:assert/strict");
const { readFileSync } = require("node:fs");
const { join } = require("node:path");
const { test } = require("node:test");
const vm = require("node:vm");

const uiFile = name => readFileSync(join(__dirname, "../ui", name), "utf8");
const geometry = vm.createContext({ window: {} });
vm.runInContext(uiFile("layout-snap.js"), geometry);
const { snap, overlaps } = geometry.window.ScreenLayout;
const rect = (x, y, w = 1, h = 9 / 16) => ({ x, y, w, h });
const host = rect(0, 0);
const plain = value => JSON.parse(JSON.stringify(value));

function sharedEdge(a, b) {
  const close = (x, y) => Math.abs(x - y) < 1e-8;
  const vertical = Math.min(a.y + a.h, b.y + b.h) - Math.max(a.y, b.y);
  const horizontal = Math.min(a.x + a.w, b.x + b.w) - Math.max(a.x, b.x);
  return ((close(a.x + a.w, b.x) || close(a.x, b.x + b.w)) && vertical > 0.0005)
    || ((close(a.y + a.h, b.y) || close(a.y, b.y + b.h)) && horizontal > 0.0005);
}

function assertUsable(result, others) {
  assert.ok(result, "a free adjacent position exists");
  assert.ok(others.some(other => sharedEdge(result, other)), "shares an edge with another screen");
  assert.ok(others.every(other => !overlaps(result, other)), "does not overlap any screen");
}

test("nearby screen edges snap in all four directions and align their ends", () => {
  for (const [input, expected] of [
    [rect(1.06, 0.04), rect(1, 0)],
    [rect(-1.07, 0.03), rect(-1, 0)],
    [rect(0.05, -0.62), rect(0, -9 / 16)],
    [rect(0.04, 0.61), rect(0, 9 / 16)],
  ]) {
    assert.deepEqual(plain(snap(input, [host])), expected);
  }
});

test("far away drops still attach to the nearest side", () => {
  for (const [input, expected] of [
    [rect(30, 0), rect(1, 0)],
    [rect(-30, 0), rect(-1, 0)],
    [rect(0, 30), rect(0, 9 / 16)],
    [rect(0, -30), rect(0, -9 / 16)],
  ]) {
    assert.deepEqual(plain(snap(input, [host])), expected);
  }
});

test("custom offsets remain possible along an attached edge", () => {
  assert.deepEqual(plain(snap(rect(1.05, 0.25), [host])), rect(1, 0.25));
});

test("different screen proportions keep their dimensions and center alignment", () => {
  const portrait = rect(1.07, -0.7, 1, 2);
  assert.deepEqual(plain(snap(portrait, [host])), rect(1, (host.h - 2) / 2, 1, 2));
  const above = snap(rect(0.04, -3, 1, 2), [host]);
  assert.deepEqual(plain(above), rect(0, -2, 1, 2));
});

test("diagonal drops leave a passage instead of only touching a corner", () => {
  for (const [x, y] of [[20, 20], [-20, 20], [20, -20], [-20, -20]]) {
    assertUsable(snap(rect(x, y), [host]), [host]);
  }
});

test("occupied edges slide to a free position among multiple screens", () => {
  const others = [rect(0, 0, 1, 1), rect(1, 0, 1, 1), rect(0, 1, 1, 1)];
  const before = plain(others);
  const result = snap(rect(1.1, 0.1, 1, 1), others);
  assertUsable(result, others);
  assert.ok(result.x >= 1 && result.y >= 0);
  assert.deepEqual(others, before, "other screens stay in place");
});

test("arbitrary drops around a crowded layout always produce a usable edge", () => {
  const others = [rect(0, 0), rect(1, 0), rect(-1, 0), rect(0, host.h), rect(0, -2, 1, 2)];
  for (let x = -3; x <= 3; x += 0.3) {
    for (let y = -3; y <= 3; y += 0.3) {
      for (const height of [0.25, 9 / 16, 1, 2, 4]) {
        const input = rect(x, y, 1, height);
        const before = plain(input);
        const result = snap(input, others);
        assertUsable(result, others);
        assert.equal(result.h, height);
        assert.deepEqual(input, before, "the pointer's raw position is not mutated");
      }
    }
  }
});

function dragHarness(save) {
  function element() {
    return {
      style: {},
      dataset: {},
      classList: { add() {}, remove() {} },
      closest() { return this; },
      setPointerCapture() { this.captured = true; },
      hasPointerCapture() { return Boolean(this.captured); },
      releasePointerCapture() { this.captured = false; },
    };
  }
  const nodes = new Map();
  const calls = [];
  const context = vm.createContext({
    window: {
      __TAURI__: { core: { invoke: async (command, args) => {
        calls.push({ command, args: plain(args) });
        return save ? save(command, args) : { layout: plain(args.devices) };
      } } },
      rxSwitchI18n: { getLocale: () => "zh", t: key => key },
      ControllerHistoryPicker: class {},
    },
    document: {
      getElementById: id => {
        if (!nodes.has(id)) nodes.set(id, element());
        return nodes.get(id);
      },
      querySelector: () => element(),
      querySelectorAll: () => [],
    },
    setTimeout,
    clearTimeout,
  });
  vm.runInContext(uiFile("layout-snap.js"), context);
  // Load the real UI handlers without starting the application's polling loop.
  vm.runInContext(uiFile("app.js").replace(/\nboot\(\);\s*$/, "\n") + `
    renderLayout = () => {};
    setError = error => { ui.testError = error; };
    globalThis.handlers = {
      ui, els, layoutDisabled, onDevicePointerDown, onDevicePointerMove,
      onDevicePointerUp, onDevicePointerCancel, updateClipboardStatus,
    };
    ui.layoutView = { minX: -1, minY: -1, scale: 0.5 };
    ui.lastStatus = { localScreen: { width: 1920, height: 1080 } };
    ui.devices = [{ id: "agent", label: "Agent", x: 1, y: 0 }];
  `, context);
  const card = element();
  card.dataset.deviceId = "agent";
  const event = (x = 0, y = 0, pointerId = 1) => ({
    pointerId, button: 0, clientX: x, clientY: y, target: card, preventDefault() {},
  });
  return { ...context.handlers, card, event, calls };
}

test("drag preview and saved layout match at a scaled zoom level", async () => {
  const h = dragHarness();
  h.onDevicePointerDown(h.event());
  h.onDevicePointerMove(h.event(550, 0));
  assert.deepEqual(plain(h.ui.devices[0]), { id: "agent", label: "Agent", x: 1, y: 0 });
  assert.equal(h.card.style.left, "440px");
  h.onDevicePointerMove(h.event(-330, 0));
  assert.equal(h.ui.devices[0].x, -1);
  assert.equal(h.card.style.left, "0px");
  await h.onDevicePointerUp(h.event(-330, 0));
  assert.equal(h.calls.length, 1);
  assert.equal(h.calls[0].command, "save_layout");
  assert.equal(h.calls[0].args.devices[0].x, -1);
  assert.equal(h.calls[0].args.devices[0].y, 0);
  assert.equal(h.card.captured, false);
});

test("canceling a drag restores its position without saving", () => {
  const h = dragHarness();
  h.onDevicePointerDown(h.event());
  h.onDevicePointerMove(h.event(-330, 0));
  assert.equal(h.ui.devices[0].x, -1);
  h.onDevicePointerCancel(h.event());
  assert.equal(h.ui.devices[0].x, 1);
  assert.equal(h.ui.devices[0].y, 0);
  assert.equal(h.calls.length, 0);
  assert.equal(h.card.captured, false);
});

test("a click or a different pointer does not change or save a layout", async () => {
  const h = dragHarness();
  h.onDevicePointerDown(h.event());
  h.onDevicePointerMove(h.event(-330, 0, 2));
  await h.onDevicePointerUp(h.event());
  assert.equal(h.ui.devices[0].x, 1);
  assert.equal(h.calls.length, 0);
});

test("a failed save restores the original position and allows another drag", async () => {
  const h = dragHarness(() => { throw new Error("E_LAYOUT_ACTIVE"); });
  h.onDevicePointerDown(h.event());
  h.onDevicePointerMove(h.event(-330, 0));
  await h.onDevicePointerUp(h.event());
  assert.equal(h.ui.devices[0].x, 1);
  assert.equal(h.ui.devices[0].y, 0);
  assert.equal(h.layoutDisabled(), false);
  assert.ok(h.ui.testError);
});

test("saving a layout prevents a second drag from racing it", async () => {
  let finish;
  const h = dragHarness((command, args) => new Promise(resolve => {
    finish = () => resolve({ layout: plain(args.devices) });
  }));
  h.onDevicePointerDown(h.event());
  h.onDevicePointerMove(h.event(-330, 0));
  const pending = h.onDevicePointerUp(h.event());
  assert.equal(h.layoutDisabled(), true);
  h.onDevicePointerDown(h.event());
  h.onDevicePointerMove(h.event(550, 0));
  assert.equal(h.ui.devices[0].x, -1);
  finish();
  await pending;
  assert.equal(h.layoutDisabled(), false);
  assert.equal(h.calls.length, 1);
});

test("idle clipboard sync shows only its toggle", () => {
  const h = dragHarness();
  for (const clipboardState of [undefined, "idle", "waiting", "off"]) {
    h.updateClipboardStatus({ clipboardState });
    assert.equal(h.els.clipboardStatusRow.hidden, true);
    assert.equal(h.els.clipboardStatus.textContent, "");
  }
});

test("clipboard progress and size-limit errors remain visible", () => {
  const h = dragHarness();
  h.updateClipboardStatus({ clipboardState: "sending", clipboardBytes: 50, clipboardTotal: 100 });
  assert.equal(h.els.clipboardStatusRow.hidden, false);
  assert.equal(h.els.clipboardStatus.textContent, "clipboard.sending 50%");
  h.updateClipboardStatus({ clipboardState: "error", clipboardError: "batch exceeds 1 GB" });
  assert.equal(h.els.clipboardStatusRow.hidden, false);
  assert.match(h.els.clipboardStatus.textContent, /clipboard.tooLarge/);
  h.ui.clipboardSync = false;
  h.updateClipboardStatus({ clipboardState: "error" });
  assert.equal(h.els.clipboardStatusRow.hidden, true);
  assert.equal(h.els.clipboardStatus.textContent, "");
});
