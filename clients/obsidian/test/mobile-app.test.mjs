// SPDX-FileCopyrightText: 2026 cybersader
// SPDX-License-Identifier: GPL-3.0-only
//
// Evaluates the production main.js the way the Obsidian mobile app does: in a
// realm that has web APIs and no Node, Electron, `process` or `Buffer`. All
// notes are made up. This is not a phone: it proves what the bundle asks for
// and does, not how a mobile webview renders it.

import { readFileSync } from "node:fs";
import { createContext, runInContext } from "node:vm";

import { beforeAll, describe, expect, it } from "vitest";

import { buildPlugin } from "../esbuild.config.mjs";
import { HOST_AVAILABLE_EVENT, HOST_SLOT_KEY } from "../src/host-services";

const NO_HOST = "Kwiry cannot search in the mobile app yet because no sync plugin is offering search.";
const IDLE = "Type one or more words, then choose Search. Your workspace looks for those words in the text of your notes, but may not search every folder.";
const WITHDRAWN = "Search is no longer available here.";
const HIT = { ref: "opaque-note-marmot", path: "Saffron/Field Log.md", title: "Field Log", excerpt: "cobalt marmot" };

let mainText;

beforeAll(async () => {
  ({ mainText } = await buildPlugin({ write: false, production: true }));
}, 600_000);

class FakeElement {
  children = [];
  handlers = new Map();
  value = "";
  hidden = false;
  disabled = false;
  blurred = 0;

  constructor(tag, options = {}) {
    this.tag = tag;
    this.textContent = options.text ?? "";
    this.attrs = { ...options.attr };
    this.classes = new Set((options.cls ?? "").split(" ").filter(Boolean));
  }

  get text() { return [this.textContent, ...this.children.map((child) => child.text)].join(""); }
  all(tag) { return [...(this.tag === tag ? [this] : []), ...this.children.flatMap((child) => child.all(tag))]; }
  createEl(tag, options) {
    const child = new FakeElement(tag, options);
    this.children.push(child);
    return child;
  }
  createDiv(options) { return this.createEl("div", options); }
  createSpan(options) { return this.createEl("span", options); }
  appendText(text) { this.createEl("#text", { text }); }
  addClass(name) { this.classes.add(name); }
  setText(text) { this.textContent = text; }
  setAttribute(name, value) { this.attrs[name] = value; }
  addEventListener(type, handler) { this.handlers.set(type, handler); }
  fire(type) { this.handlers.get(type)?.({ preventDefault() {} }); }
  empty() { this.children.length = 0; this.textContent = ""; }
  focus() {}
  blur() { this.blurred += 1; }
}

/// What the mobile plugin loader does with a Node module. Obsidian 1.12.7 hands
/// plugins `window.require && window.require(id)`, which is undefined on a phone.
/// The other answer is stricter, for app versions this test has not seen.
const LOADERS = {
  "answers nothing": () => undefined,
  throws: (id) => { throw new Error(`Cannot find module '${id}'`); },
};

function phone({ stored = null, loader = LOADERS["answers nothing"] } = {}) {
  const seen = {
    modules: [], indexing: [], notices: [], saved: [], commands: new Map(), modals: [], settings: [],
    layoutReady: null, tab: null, intervals: 0,
  };
  const forbid = (name) => () => { seen.indexing.push(name); throw new Error(`unexpected ${name}`); };
  const events = new EventTarget();
  const context = createContext({
    AbortController, AbortSignal, Event, EventTarget, TextDecoder, TextEncoder, URL, crypto, performance,
    atob, btoa, queueMicrotask,
    setTimeout: (callback, ms) => setTimeout(callback, ms),
    clearTimeout: (id) => clearTimeout(id),
    setInterval: () => { seen.intervals += 1; return seen.intervals; },
    clearInterval: () => undefined,
    addEventListener: events.addEventListener.bind(events),
    removeEventListener: events.removeEventListener.bind(events),
    dispatchEvent: events.dispatchEvent.bind(events),
    navigator: { userAgent: "synthetic phone", clipboard: { writeText: async () => undefined } },
    Worker: class { constructor() { forbid("Worker")(); } },
  });
  const window = runInContext("globalThis.window = globalThis", context);

  class Plugin {
    app = {
      vault: {
        configDir: ".obsidian",
        adapter: {},
        getFiles: forbid("getFiles"),
        getMarkdownFiles: forbid("getMarkdownFiles"),
        getAllLoadedFiles: forbid("getAllLoadedFiles"),
        read: forbid("read"),
        cachedRead: forbid("cachedRead"),
        readBinary: forbid("readBinary"),
        on: forbid("vault events"),
      },
      workspace: { onLayoutReady(callback) { seen.layoutReady = callback; } },
    };
    manifest = { id: "kwiry-search", version: "0.0.0", name: "Kwiry Search" };
    async loadData() { return stored; }
    async saveData(value) { seen.saved.push(value); }
    addSettingTab(tab) { seen.tab = tab; }
    addCommand({ id, callback }) { seen.commands.set(id, callback); }
    addRibbonIcon() {}
    addStatusBarItem() { return new FakeElement("div"); }
    registerInterval() {}
    registerHoverLinkSource() {}
  }
  class Modal {
    modalEl = new FakeElement("div");
    contentEl = this.modalEl.createEl("div");
    constructor(app) { this.app = app; }
    setTitle() {}
    open() { this.isOpen = true; seen.modals.push(this); this.onOpen(); }
    close() { if (this.isOpen) { this.isOpen = false; this.onClose(); } }
  }
  class Setting {
    row = {};
    constructor() { seen.settings.push(this.row); }
    setName(name) { this.row.name = name; return this; }
    setDesc(description) { this.row.description = description; return this; }
    setHeading() { return this; }
    control(configure) {
      const control = new Proxy({}, { get: (_target, key) => (value) => {
        if (key === "onChange") this.row.onChange = value;
        if (key === "addOptions") this.row.options = Object.keys(value);
        return control;
      } });
      configure(control);
      return this;
    }
    addText(configure) { return this.control(configure); }
    addToggle(configure) { return this.control(configure); }
    addButton(configure) { return this.control(configure); }
    addDropdown(configure) { return this.control(configure); }
  }
  const obsidian = {
    Plugin, Modal, Setting,
    SuggestModal: class extends Modal {},
    PluginSettingTab: class { containerEl = { empty() { seen.settings.length = 0; } }; hide() {} },
    Notice: class { constructor(message) { seen.notices.push(message); } },
    Component: class {},
    MarkdownView: class {},
    TFile: class {},
    Platform: {
      isDesktop: false, isDesktopApp: false, isMobile: true, isMobileApp: true,
      isPhone: true, isAndroidApp: true, isIosApp: false,
    },
    apiVersion: "1.12.7",
    requestUrl: async () => forbid("requestUrl")(),
    setIcon() {},
  };

  const module = { exports: {} };
  const evaluate = runInContext(`(function anonymous(require,module,exports){${mainText}\n})`, context);
  evaluate((id) => {
    if (id === "obsidian") return obsidian;
    seen.modules.push(id);
    return loader(id);
  }, module, module.exports);
  return { plugin: new module.exports.default(), seen, window, context };
}

/// A removable host slot: it may be installed late, withdrawn and installed again.
function removableHost(window, policy) {
  const listeners = new Set();
  const calls = { pages: [], opened: [] };
  const onInvalidated = (listener) => {
    listeners.add(listener);
    return () => { listeners.delete(listener); };
  };
  const services = {
    search: Object.freeze({
      major: 1,
      minor: 0,
      async page(request) {
        calls.pages.push(request.query);
        return { room: { ref: "room-saffron", label: "Saffron" }, state: "ready", items: [HIT], next: null,
          notice: "Results may be incomplete." };
      },
      async open(ref) { calls.opened.push(ref); },
      onInvalidated,
    }),
    policy: policy && Object.freeze({
      major: 1,
      minor: 0,
      current: async () => ({ localIndexing: { value: policy, decidedBy: "workspace" } }),
      subscribe: () => () => undefined,
      onInvalidated,
    }),
  };
  return {
    calls,
    listeners,
    install() {
      Object.defineProperty(window, HOST_SLOT_KEY, {
        configurable: true,
        value: Object.freeze({ get: (name, major) => major === 1 ? services[name] : undefined }),
      });
      window.dispatchEvent(new Event(HOST_AVAILABLE_EVENT));
    },
    async withdraw() {
      delete window[HOST_SLOT_KEY];
      for (const listener of [...listeners]) listener({ reason: "withdrawn" });
      await settled();
    },
  };
}

async function settled() {
  for (let turn = 0; turn < 5; turn += 1) await new Promise((resolve) => { setTimeout(resolve, 0); });
}

async function start(device) {
  await device.plugin.onload();
  device.seen.layoutReady();
  await settled();
}

async function openDialog({ seen }) {
  seen.commands.get("open-search")();
  await settled();
  return seen.modals.at(-1);
}

async function search(dialog, words) {
  const [input] = dialog.contentEl.all("input");
  input.value = words;
  input.fire("input");
  dialog.contentEl.all("form")[0].fire("submit");
  await settled();
}

const resultButtons = (dialog) => dialog.contentEl.all("li").flatMap((row) => row.all("button"));

describe("production bundle in the Obsidian mobile app", () => {
  it("runs in a realm without Node", () => {
    const { context } = phone();
    expect(runInContext("[typeof process, typeof Buffer, typeof require, typeof global]", context).join())
      .toBe("undefined,undefined,undefined,undefined");
  });

  it("ships a manifest that lets the mobile app load it", () => {
    for (const path of ["../manifest.json", "../../../manifest.json"]) {
      expect(JSON.parse(readFileSync(new URL(path, import.meta.url), "utf8")).isDesktopOnly).toBe(false);
    }
  });

  it.each(Object.keys(LOADERS))(
    "loads, waits, searches the host, opens a result and unloads when the Node loader %s", async (loader) => {
      const device = phone({ loader: LOADERS[loader] });
      const { plugin, seen, window } = device;
      await start(device);

      // No host yet: idle, with one plain sentence, in the dialog and in settings.
      const dialog = await openDialog(device);
      expect(dialog.contentEl.text).toContain(NO_HOST);
      seen.tab.display();
      expect(seen.settings.map(({ description }) => description)).toContain(NO_HOST);
      expect(seen.settings.flatMap(({ options }) => options ?? [])).not.toContain("daemon");
      expect(seen.settings.flatMap(({ options }) => options ?? [])).not.toContain("in_plugin");
      expect([...seen.commands.keys()]).toEqual(["open-search"]);

      // The provider arrives while the dialog is open.
      const host = removableHost(window);
      host.install();
      await settled();
      expect(dialog.contentEl.text).toContain(IDLE);
      expect(dialog.contentEl.text).not.toContain(NO_HOST);
      await search(dialog, "cobalt marmot");
      expect(host.calls.pages).toEqual(["cobalt marmot"]);
      expect(dialog.contentEl.text).toContain(HIT.excerpt);
      expect(dialog.contentEl.all("input")[0].blurred).toBe(1);

      // It is withdrawn, and then returns.
      await host.withdraw();
      expect(dialog.contentEl.text).toContain(WITHDRAWN);
      expect(resultButtons(dialog)).toEqual([]);
      host.install();
      await settled();
      await search(dialog, "marmot");
      resultButtons(dialog)[0].fire("click");
      await settled();
      expect(host.calls.opened).toEqual([HIT.ref]);
      expect(dialog.isOpen).toBe(false);

      const second = await openDialog(device);
      plugin.onunload();
      await settled();
      expect(second.isOpen).toBe(false);
      expect(host.listeners.size).toBe(0);
      expect(seen).toMatchObject({ modules: [], indexing: [], notices: [], saved: [] });
    },
  );

  it.each(["in_plugin", "daemon", "host"])(
    "a %s choice synced from a desktop starts nothing and is saved back unchanged", async (backendProfile) => {
      const device = phone({ stored: { backendProfile, resultLimit: 42 }, loader: LOADERS.throws });
      const { plugin, seen } = device;
      await start(device);
      expect((await openDialog(device)).contentEl.text).toContain(NO_HOST);
      await plugin.changeBackendProfile("in_plugin");
      await plugin.rebuildInPluginIndex();
      await plugin.onSourcePolicyChanged();
      expect(seen.saved).toEqual([]);
      seen.tab.display();
      await seen.settings.find(({ name }) => name === "Show ribbon icon").onChange(false);
      expect(seen.saved).toEqual([expect.objectContaining({ backendProfile, resultLimit: 42, showRibbonIcon: false })]);
      plugin.onunload();
      await settled();
      expect(seen).toMatchObject({ modules: [], indexing: [] });
    },
  );

  it.each([undefined, "memory_only", "refuse"])(
    "a provider with local indexing policy %s neither builds nor deletes an index", async (policy) => {
      const device = phone({ loader: LOADERS.throws });
      const { plugin, seen, window } = device;
      await start(device);
      const host = removableHost(window, policy);
      host.install();
      await settled();
      await search(await openDialog(device), "marmot");
      expect(host.calls.pages).toEqual(["marmot"]);
      await host.withdraw();
      plugin.onunload();
      await settled();
      expect(seen).toMatchObject({ modules: [], indexing: [], notices: [], saved: [] });
    },
  );
});
