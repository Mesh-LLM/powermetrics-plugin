// The console's Energy page: the snapshot this plugin publishes under
// `plugins.powermetrics-plugin` in `/api/status`, read every 5 seconds, plus
// the board power of the last minutes as an SVG line, and the node's own
// prices, from the pay-lightning plugin, against what serving costs it.

const PLUGIN = "powermetrics-plugin";
const POLL_MS = 5000;
// Prices change rarely: they are read every 30 seconds.
const PRICES_MS = 30000;
// Since mesh-llm#2654 the node's prices live in the pay-lightning plugin, set
// with its `set_pricing` command and read back with `pricing`.
const PRICING_URL = "/api/plugins/pay-lightning/tools/control";
// Ten minutes of readings at one per poll.
const HISTORY = 120;
// The page is served by a running node, so a lasting silence has another cause.
const NOTHING_YET =
  `${PLUGIN} has published nothing yet. If this lasts, its [[plugin]] entry may lack ` +
  "allow_inference_observation = true (set it, then restart the node), or it found no GPU power sensor here.";
const SVG_NS = "http://www.w3.org/2000/svg";
const MSAT_PER_BTC = 1e11;

// The host imports this module and calls registerMeshPluginUi(host).
const moduleRegistration = {
  async registerMeshPluginUi() {
    return { pages: { energy: mountEnergyPage } };
  },
};
export const registerMeshPluginUi = moduleRegistration.registerMeshPluginUi;

function el(tag, style, text) {
  const node = document.createElement(tag);
  Object.assign(node.style, style);
  if (text !== undefined) node.textContent = text;
  return node;
}

function significant(value, digits = 3) {
  if (value === 0) return "0";
  return Number(value.toPrecision(digits)).toLocaleString(undefined, {
    maximumFractionDigits: 6,
  });
}

function money(value, currency) {
  if (currency && /^[A-Z]{3}$/.test(currency)) {
    try {
      return new Intl.NumberFormat(undefined, {
        style: "currency",
        currency,
        maximumSignificantDigits: 3,
      }).format(value);
    } catch {
      // An ISO-shaped code the browser does not know: plain number below.
    }
  }
  return `${significant(value)}${currency ? ` ${currency}` : ""}`;
}

function formatMsat(value) {
  if (value >= 1e6) return `${significant(value / 1e6)}M msat`;
  if (value >= 1e3) return `${significant(value / 1e3)}k msat`;
  return `${significant(value)} msat`;
}

// The answer to pay-lightning's `pricing` command: each priced model and its
// rates, `{ "<model>": { "output_msat_per_million": n, ... } }`. The host may
// hand it back as is or as an MCP tool result, so both shapes are read.
export function ownPrices(body) {
  let pricing = body?.structuredContent ?? body;
  if (Array.isArray(body?.content) && !body.structuredContent) {
    const text = body.content.find((part) => typeof part?.text === "string")?.text;
    try {
      pricing = text ? JSON.parse(text) : null;
    } catch {
      pricing = null;
    }
  }
  if (!pricing || typeof pricing !== "object" || Array.isArray(pricing)) return [];
  return Object.entries(pricing)
    .filter(([, rates]) => typeof rates?.output_msat_per_million === "number")
    .map(([model, rates]) => ({
      model,
      price: rates.output_msat_per_million,
      sellsInput: rates.input_msat_per_million > 0,
    }));
}

// A price against the two costs in msat: below the cost on top of idle loses
// money on every token; below the idle-included cost pays only when the
// machine runs anyway. The cost is all put on output tokens, so a model that
// sells its input too earns more than this compares.
export function verdict({ price, sellsInput }, data, tokens) {
  if (price === null) return { text: "Free", color: tokens.foreground };
  if (typeof data?.btc_price !== "number") return { text: "Set --btc-price to compare", color: tokens.foreground };
  const cost = data.cost_msat_per_1m_output_tokens;
  const total = data.cost_msat_per_1m_output_tokens_total;
  if (cost == null) return { text: "Cost known after a request", color: tokens.foreground };
  const alone = sellsInput ? ", input sales not counted" : "";
  if (price < cost) return { text: `Below cost${alone}`, color: sellsInput ? tokens.warn : tokens.bad };
  if (total != null && price < total) return { text: `Pays only if the machine runs anyway${alone}`, color: tokens.warn };
  return { text: "Above cost", color: tokens.good };
}

function energy(wh) {
  if (wh >= 1000) return `${significant(wh / 1000)} kWh`;
  return `${significant(wh)} Wh`;
}

const WINDOWS = [
  ["last_24h", "Last 24 hours"],
  ["last_7d", "Last 7 days"],
  ["last_30d", "Last 30 days"],
  ["all_time", "Since"],
];

function duration(seconds) {
  if (seconds < 90) return `${Math.round(seconds)} s`;
  if (seconds < 5400) return `${Math.round(seconds / 60)} min`;
  return `${significant(seconds / 3600, 2)} h`;
}

// The console titles the page itself, so it starts with the status line.
function mountEnergyPage({ element, host }) {
  const { tokens } = host.appearance;
  Object.assign(element.style, {
    display: "grid",
    gap: "18px",
    maxWidth: "860px",
    padding: "4px",
  });

  const status = el("p", { color: tokens.foreground, margin: "0", opacity: "0.8" }, "Waiting for the first reading…");
  status.setAttribute("role", "status");

  const grid = el("div", {
    display: "grid",
    gap: "12px",
    gridTemplateColumns: "repeat(auto-fit, minmax(180px, 1fr))",
  });
  const cards = {};
  function card(key, label, hint) {
    const box = el("section", {
      background: tokens.panelStrong,
      border: `1px solid ${tokens.border}`,
      borderRadius: tokens.radiusLarge,
      display: "grid",
      gap: "4px",
      padding: "14px 16px",
    });
    box.setAttribute("aria-label", label);
    const value = el("p", { color: tokens.accent, fontSize: "1.5rem", fontWeight: "700", margin: "0" }, "–");
    value.dataset.metric = key;
    box.append(
      el("h3", { color: tokens.foreground, fontSize: "0.8125rem", fontWeight: "600", margin: "0" }, label),
      value,
      el("p", { color: tokens.foreground, fontSize: "0.75rem", margin: "0", opacity: "0.7" }, hint),
    );
    cards[key] = { box, value };
    grid.append(box);
  }
  card("watts", "Board power now", "Summed over the GPUs");
  card("idle", "Idle draw", "Power while nothing uses the GPU");
  card("marginal", "Energy per 1,000 tokens", "On top of the idle draw");
  card("total", "Energy per 1,000 tokens, idle included", "What serving costs a machine that runs only for it");
  card("cost", "Cost per million tokens", "On top of the idle draw");
  card("costTotal", "Cost per million tokens, idle included", "Idle draw included");
  card("tokens", "Output tokens measured", "Requests whose whole run was measured");
  card("time", "Measured time", "Busy and idle");

  const chartPanel = el("section", {
    background: tokens.panelStrong,
    border: `1px solid ${tokens.border}`,
    borderRadius: tokens.radiusLarge,
    display: "grid",
    gap: "8px",
    padding: "14px 16px",
  });
  chartPanel.setAttribute("aria-label", "Board power over the last minutes");
  const chartTitle = el(
    "h3",
    { color: tokens.foreground, fontSize: "0.8125rem", fontWeight: "600", margin: "0" },
    "Board power, last 10 minutes",
  );
  const svg = document.createElementNS(SVG_NS, "svg");
  svg.setAttribute("viewBox", `0 0 ${HISTORY - 1} 100`);
  svg.setAttribute("preserveAspectRatio", "none");
  svg.setAttribute("role", "img");
  Object.assign(svg.style, { display: "block", height: "120px", width: "100%" });
  const idleLine = document.createElementNS(SVG_NS, "line");
  idleLine.setAttribute("x1", "0");
  idleLine.setAttribute("x2", String(HISTORY - 1));
  idleLine.setAttribute("stroke", tokens.warn);
  idleLine.setAttribute("stroke-dasharray", "3 3");
  idleLine.setAttribute("stroke-width", "1");
  idleLine.setAttribute("vector-effect", "non-scaling-stroke");
  idleLine.style.display = "none";
  const line = document.createElementNS(SVG_NS, "polyline");
  line.setAttribute("fill", "none");
  line.setAttribute("stroke", tokens.accent);
  line.setAttribute("stroke-width", "2");
  line.setAttribute("stroke-linejoin", "round");
  line.setAttribute("vector-effect", "non-scaling-stroke");
  svg.append(idleLine, line);
  const chartScale = el("p", { color: tokens.foreground, fontSize: "0.75rem", margin: "0", opacity: "0.7" }, "");
  chartPanel.append(chartTitle, svg, chartScale);

  const pricePanel = el("section", {
    background: tokens.panelStrong,
    border: `1px solid ${tokens.border}`,
    borderRadius: tokens.radiusLarge,
    display: "none",
    gap: "8px",
    padding: "14px 16px",
  });
  pricePanel.setAttribute("aria-label", "Your prices against your cost");
  const priceTable = el("div", {
    alignItems: "baseline",
    columnGap: "16px",
    display: "grid",
    gridTemplateColumns: "minmax(0, 2fr) repeat(2, minmax(0, 1fr))",
    rowGap: "6px",
  });
  const priceNote = el("p", { color: tokens.foreground, fontSize: "0.75rem", margin: "0", opacity: "0.7" }, "");
  pricePanel.append(
    el("h3", { color: tokens.foreground, fontSize: "0.8125rem", fontWeight: "600", margin: "0" }, "Your prices against your cost"),
    priceTable,
    priceNote,
  );

  // Kept by the plugin across restarts, so they outlive this page's history.
  const totalsPanel = el("section", {
    background: tokens.panelStrong,
    border: `1px solid ${tokens.border}`,
    borderRadius: tokens.radiusLarge,
    display: "none",
    gap: "8px",
    padding: "14px 16px",
  });
  totalsPanel.setAttribute("aria-label", "Totals");
  const totalsTable = el("div", {
    alignItems: "baseline",
    columnGap: "16px",
    display: "grid",
    rowGap: "6px",
  });
  const totalsNote = el("p", { color: tokens.foreground, fontSize: "0.75rem", margin: "0", opacity: "0.7" }, "");
  totalsPanel.append(
    el("h3", { color: tokens.foreground, fontSize: "0.8125rem", fontWeight: "600", margin: "0" }, "Totals"),
    totalsTable,
    totalsNote,
  );

  element.append(status, grid, totalsPanel, pricePanel, chartPanel);

  const history = [];
  let lastReading = null;
  let latest = null;
  let priceRows = [];
  let nextPrices = 0;

  // Output prices per million tokens, in msat and, with --btc-price, in the
  // tariff's currency too.
  function priceText(msat, data) {
    if (msat === null) return "–";
    const inCurrency = typeof data?.btc_price === "number" ? ` (${money((msat / MSAT_PER_BTC) * data.btc_price, data.currency)})` : "";
    return `${formatMsat(msat)}${inCurrency}`;
  }

  function renderPrices() {
    pricePanel.style.display = priceRows.length > 0 ? "grid" : "none";
    if (priceRows.length === 0) return;
    const cell = (text, style = {}) => el("span", { color: tokens.foreground, fontSize: "0.8125rem", overflowWrap: "anywhere", ...style }, text);
    const head = (text) => cell(text, { fontSize: "0.75rem", fontWeight: "600", opacity: "0.7" });
    const cells = [head("Model"), head("Your price"), head("")];
    for (const row of priceRows) {
      const { text, color } = verdict(row, latest, tokens);
      cells.push(
        cell(row.model),
        cell(row.price === null ? "free" : priceText(row.price, latest)),
        cell(text, { color, fontWeight: "600" }),
      );
    }
    priceTable.replaceChildren(...cells);
    const cost = latest?.cost_msat_per_1m_output_tokens;
    const total = latest?.cost_msat_per_1m_output_tokens_total;
    priceNote.textContent =
      cost != null
        ? `Prices and costs per million output tokens. Your cost: ${formatMsat(cost)} on top of idle${total != null ? `, ${formatMsat(total)} idle included` : ""}, measured across every model this node serves.`
        : "Prices per million output tokens. Your cost shows here once the plugin has --electricity-price-per-kwh and --btc-price and has measured a request.";
  }

  function renderTotals(data) {
    const totals = data?.totals;
    totalsPanel.style.display = totals ? "grid" : "none";
    if (!totals) return;
    const priced = typeof data.electricity_price_per_kwh === "number";
    totalsTable.style.gridTemplateColumns = `minmax(0, 1.4fr) repeat(${priced ? 4 : 3}, minmax(0, 1fr))`;
    const cell = (text, style = {}) => el("span", { color: tokens.foreground, fontSize: "0.8125rem", overflowWrap: "anywhere", ...style }, text);
    const head = (text) => cell(text, { fontSize: "0.75rem", fontWeight: "600", opacity: "0.7" });
    const cells = [head(""), head("Output tokens"), head("Serving"), head("Above idle")];
    if (priced) cells.push(head("Electricity"));
    for (const [key, label] of WINDOWS) {
      const window = totals[key];
      if (!window) continue;
      const since = key === "all_time" ? `${label} ${new Date(totals.since_unix * 1000).toLocaleDateString()}` : label;
      cells.push(
        cell(since),
        cell((window.output_tokens ?? 0).toLocaleString()),
        cell(energy(window.serving_wh ?? 0)),
        cell(window.serving_above_idle_wh != null ? energy(window.serving_above_idle_wh) : "–"),
      );
      if (priced) cells.push(cell(window.cost != null ? money(window.cost, data.currency) : "–"));
    }
    totalsTable.replaceChildren(...cells);
    totalsNote.textContent = `Serving is the GPU energy while requests ran, idle draw included; above idle is what serving added to a machine that runs anyway.${
      priced ? " Electricity is every hour the node had a model loaded, serving and idle, without what games and other programs drew." : ""
    } GPU sensor only, so the whole machine draws more.`;
  }

  function show(key, text) {
    cards[key].value.textContent = text;
  }

  function draw(idleWatts) {
    if (history.length === 0) return;
    const top = Math.max(...history, idleWatts ?? 0) * 1.1 || 1;
    const offset = HISTORY - history.length;
    const y = (watts) => (100 - (watts / top) * 100).toFixed(2);
    line.setAttribute("points", history.map((watts, i) => `${offset + i},${y(watts)}`).join(" "));
    if (idleWatts != null) {
      idleLine.setAttribute("y1", y(idleWatts));
      idleLine.setAttribute("y2", y(idleWatts));
      idleLine.style.display = "";
    }
    svg.setAttribute("aria-label", `Board power, latest ${significant(history[history.length - 1])} W`);
    chartScale.textContent = `0 to ${significant(top, 2)} W${idleWatts != null ? ", dashed line: idle draw" : ""}`;
  }

  function render(entry) {
    if (!entry) {
      status.textContent = NOTHING_YET;
      status.style.color = tokens.foreground;
      return;
    }
    const data = entry.data ?? {};
    const state = entry.state === "ready" ? "live" : entry.state;
    status.textContent = `Source: ${data.source ?? "unknown"} · ${state}`;
    status.style.color = entry.state === "ready" ? tokens.foreground : tokens.warn;

    if (typeof data.watts === "number" && data.last_reading_unix_ns > (lastReading ?? 0)) {
      lastReading = data.last_reading_unix_ns;
      history.push(data.watts);
      if (history.length > HISTORY) history.shift();
    }
    show("watts", typeof data.watts === "number" ? `${significant(data.watts)} W` : "–");
    show("idle", data.idle_watts != null ? `${significant(data.idle_watts)} W` : "measuring…");
    show("marginal", data.wh_per_1k_output_tokens != null ? `${significant(data.wh_per_1k_output_tokens)} Wh` : "after a request");
    show("total", data.wh_per_1k_output_tokens_total != null ? `${significant(data.wh_per_1k_output_tokens_total)} Wh` : "after a request");
    const priced = typeof data.electricity_price_per_kwh === "number";
    cards.cost.box.style.display = priced ? "" : "none";
    cards.costTotal.box.style.display = priced ? "" : "none";
    if (priced) {
      show("cost", data.cost_per_1m_output_tokens != null ? money(data.cost_per_1m_output_tokens, data.currency) : "after a request");
      show("costTotal", data.cost_per_1m_output_tokens_total != null ? money(data.cost_per_1m_output_tokens_total, data.currency) : "after a request");
    }
    show("tokens", (data.output_tokens ?? 0).toLocaleString());
    show("time", `${duration(data.busy_seconds ?? 0)} / ${duration(data.idle_seconds ?? 0)}`);
    draw(data.idle_watts);
    renderTotals(data);
    latest = data;
    renderPrices();
  }

  // One request at a time, given up after a poll interval, and the next one
  // scheduled only once it settles, so a stalled host never piles requests up.
  let stopped = false;
  let timer = null;
  let inFlight = null;
  async function poll() {
    inFlight = new AbortController();
    const giveUp = setTimeout(() => inFlight.abort(), POLL_MS);
    try {
      const response = await fetch("/api/status", {
        headers: { accept: "application/json" },
        signal: inFlight.signal,
      });
      if (!response.ok) throw new Error(`HTTP ${response.status}`);
      const body = await response.json();
      if (!stopped) render(body?.plugins?.[PLUGIN]);
      if (!stopped && Date.now() >= nextPrices) {
        nextPrices = Date.now() + PRICES_MS;
        // The prices are extra: without pay-lightning, or when it fails, the
        // energy figures stay shown and the last prices stay in place.
        try {
          const pricing = await fetch(PRICING_URL, {
            method: "POST",
            headers: { accept: "application/json", "content-type": "application/json" },
            body: JSON.stringify({ command: "pricing" }),
            signal: inFlight.signal,
          });
          if (pricing.ok) {
            priceRows = ownPrices(await pricing.json());
            if (!stopped) renderPrices();
          }
        } catch {
          // Tried again in PRICES_MS.
        }
      }
    } catch (error) {
      if (!stopped) {
        status.textContent = `Status unavailable: ${error.name === "AbortError" ? "no answer" : error.message}`;
        status.style.color = tokens.bad;
      }
    } finally {
      clearTimeout(giveUp);
      inFlight = null;
      if (!stopped) timer = setTimeout(poll, POLL_MS);
    }
  }
  poll();

  return {
    unmount() {
      stopped = true;
      clearTimeout(timer);
      inFlight?.abort();
      element.replaceChildren();
    },
  };
}
