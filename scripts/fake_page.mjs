// Just enough of a browser to mount the real pages under `node --test`.

class Element {
  constructor(tag) {
    Object.assign(this, { tag, style: {}, attributes: {}, children: [], listeners: {}, value: "" });
    Object.assign(this, { dataset: {}, text: "", offsetWidth: 0, offsetLeft: 0 });
  }
  get textContent() {
    return this.text + this.children.map((child) => child.textContent).join(" ");
  }
  set textContent(text) {
    this.text = String(text);
    this.children = [];
  }
  setAttribute(name, value) {
    this.attributes[name] = String(value);
  }
  append(...children) {
    this.children.push(...children);
  }
  replaceChildren(...children) {
    this.children = children;
  }
  addEventListener(name, listener) {
    this.listeners[name] = listener;
  }
  // Every element below this one that `matches`.
  all(matches) {
    return this.children.flatMap((child) => [...(matches(child) ? [child] : []), ...child.all(matches)]);
  }
}

const colors = ["foreground", "border", "accent", "good", "bad", "warn", "panelStrong"];
const tokens = Object.fromEntries(colors.map((name) => [name, name]));

// Mounts one page of `module` for the test `t`. `answers.status` is what
// `/api/status` holds under `plugins`, `answers.earnings` what pay-lightning
// answers; change them, then `poll()` for the page to read them.
export async function mountPage(t, module, name, answers) {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const kept = new Map();
  const frames = [];
  const fakes = {
    document: {
      createElement: (tag) => new Element(tag),
      createElementNS: (_, tag) => new Element(tag),
    },
    localStorage: { getItem: (key) => kept.get(key) ?? null, setItem: (key, value) => kept.set(key, value) },
    requestAnimationFrame: (frame) => frames.push(frame),
    fetch: async (url) => {
      if (answers.down) throw new Error("connection refused");
      const body = url === "/api/status" ? { plugins: answers.status } : answers.earnings;
      return { ok: body !== undefined, status: 200, json: async () => structuredClone(body) };
    },
  };
  for (const [key, value] of Object.entries(fakes)) {
    const before = Object.getOwnPropertyDescriptor(globalThis, key);
    Object.defineProperty(globalThis, key, { value, configurable: true, writable: true });
    t.after(() => (before ? Object.defineProperty(globalThis, key, before) : delete globalThis[key]));
  }
  const settled = () => new Promise((resolve) => setImmediate(resolve));
  const element = new Element("main");
  const { pages } = await module.registerMeshPluginUi();
  const page = pages[name]({ element, host: { appearance: { tokens } } });
  t.after(() => page.unmount());
  await settled();
  return {
    status: element.all((node) => node.attributes.role === "status")[0],
    // A figure's value, by the label above it.
    figure: (label) => element.all((node) => node.children[0]?.tag === "dt" && node.children[0].text === label)[0].children[1],
    input: (field) => element.all((node) => node.tag === "input" && node.name === field)[0],
    async poll() {
      t.mock.timers.tick(5000);
      await settled();
    },
    type(field, value) {
      const input = this.input(field);
      input.value = value;
      input.listeners.change();
    },
    // Draws the motion under way as it stands `ms` after it began.
    draw(ms) {
      for (const frame of frames.splice(0)) frame(performance.now() + ms);
    },
  };
}
