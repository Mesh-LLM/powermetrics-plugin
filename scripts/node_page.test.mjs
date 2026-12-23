// The pages' figures, without a browser: `node --test scripts/`.
import assert from "node:assert/strict";
import test from "node:test";
import * as energyPage from "../bundle/energy.js";
import * as nodePage from "../bundle/node.js";
import { mountPage } from "./fake_page.mjs";

const { ownPrices, verdict } = energyPage;
const {
  easeOutExpo,
  effectiveTariff,
  ledger,
  money,
  QUIET_AFTER_MS,
  readEarnings,
  sensorQuiet,
  share,
  typed,
  WINDOWS,
} = nodePage;

const window = (tokens, energyWh, aboveIdleWh = null) => ({
  output_tokens: tokens,
  serving_wh: energyWh / 2,
  energy_wh: energyWh,
  serving_above_idle_wh: aboveIdleWh,
});
const totals = {
  since_unix: 1_800_000_000,
  last_24h: window(1000, 500, 100),
  last_7d: window(7000, 3500, 700),
  last_30d: window(30000, 15000, 3000),
  all_time: window(90000, 45000, 9000),
};

test("the four windows are the plugin's, in order", () => {
  assert.deepEqual(WINDOWS.map(([key]) => key), ["last_24h", "last_7d", "last_30d", "all_time"]);
});

test("electricity is the window's whole energy at the price per kWh", () => {
  const tariff = effectiveTariff({ electricity_price_per_kwh: 0.2, currency: "EUR" }, {});
  const row = ledger(totals, null, tariff, "last_7d");
  assert.equal(row.tokens, 7000);
  assert.equal(row.energyWh, 3500);
  assert.equal(row.aboveIdleWh, 700);
  assert.ok(Math.abs(row.cost - 0.7) < 1e-12);
  assert.equal(row.earned, null);
  assert.equal(row.net, null);
});

test("what other programs drew is shown apart and never priced", () => {
  const tariff = effectiveTariff({ electricity_price_per_kwh: 0.2 }, {});
  const gaming = { ...totals, last_24h: { ...window(1000, 500, 100), other_programs_wh: 1000 } };
  const row = ledger(gaming, null, tariff, "last_24h");
  assert.equal(row.otherWh, 1000);
  assert.equal(row.energyWh, 500);
  assert.ok(Math.abs(row.cost - 0.1) < 1e-12);
  // Plugins up to 0.3.0 don't send it.
  assert.equal(ledger(totals, null, tariff, "last_24h").otherWh, 0);
});

test("each window reads its own totals", () => {
  const tariff = effectiveTariff({ electricity_price_per_kwh: 0.1 }, {});
  const costs = WINDOWS.map(([key]) => ledger(totals, null, tariff, key).cost);
  assert.deepEqual(costs.map((cost) => Number(cost.toFixed(6))), [0.05, 0.35, 1.5, 4.5]);
});

test("no price leaves the cost unknown, not zero", () => {
  const row = ledger(totals, null, effectiveTariff({}, {}), "last_24h");
  assert.equal(row.cost, null);
});

test("a price set on the page wins over the plugin's and can be reset", () => {
  const data = { electricity_price_per_kwh: 0.2, btc_price: 90000, currency: "EUR" };
  const own = effectiveTariff(data, { pricePerKwh: 0.31, currency: "usd" });
  assert.deepEqual(own, { pricePerKwh: 0.31, btcPrice: 90000, currency: "USD", local: true });
  assert.deepEqual(effectiveTariff(data, {}), { pricePerKwh: 0.2, btcPrice: 90000, currency: "EUR", local: false });
  // A cleared or nonsense field falls back to the plugin's flag.
  assert.equal(effectiveTariff(data, { pricePerKwh: -1 }).pricePerKwh, 0.2);
  assert.equal(effectiveTariff(data, { pricePerKwh: Number.NaN }).pricePerKwh, 0.2);
  assert.equal(effectiveTariff(data, { pricePerKwh: 0 }).pricePerKwh, 0);
});

test("changing one field keeps the others on the plugin's prices", () => {
  let data = { electricity_price_per_kwh: 0.2, btc_price: 95000, currency: "EUR" };
  const saved = typed({ window: "last_7d" }, "pricePerKwh", " 0.31 ");
  assert.deepEqual(saved, { window: "last_7d", pricePerKwh: 0.31 });
  // The plugin restarts with another bitcoin price.
  data = { ...data, btc_price: 60000 };
  assert.deepEqual(effectiveTariff(data, saved), { pricePerKwh: 0.31, btcPrice: 60000, currency: "EUR", local: true });
  assert.equal(typed(saved, "currency", "usd").currency, "USD");
  assert.equal(effectiveTariff(data, typed(saved, "pricePerKwh", "")).pricePerKwh, 0.2);
});

test("no net over a time the totals don't cover", () => {
  const day = 86_400;
  const earnings = readEarnings(Object.fromEntries(WINDOWS.map(([key]) => [key, { msat: 50_000_000 }])));
  const tariff = effectiveTariff({ electricity_price_per_kwh: 0.2, btc_price: 100000 }, {});
  const shown = (age) =>
    WINDOWS.map(([key]) => ledger(totals, earnings, tariff, key, (totals.since_unix + age) * 1000))
      .map((row) => row.net !== null);
  assert.deepEqual(shown(3600), [false, false, false, false]);
  assert.deepEqual(shown(5 * day), [true, false, false, false]);
  // Nothing says when the earnings of all time began.
  assert.deepEqual(shown(31 * day), [true, true, true, false]);
  const row = ledger(totals, earnings, tariff, "last_30d", (totals.since_unix + 5 * day) * 1000);
  assert.equal(row.priced, true);
  assert.equal(row.earned, 50);
  assert.equal(row.cost, 3);
});

test("a price is only called below cost when output is all it sells", () => {
  const tokens = { bad: "bad", good: "good", warn: "warn", foreground: "plain" };
  const data = { btc_price: 95000, cost_msat_per_1m_output_tokens: 100, cost_msat_per_1m_output_tokens_total: 200 };
  const rows = ownPrices({
    output: { output_msat_per_million: 50, input_msat_per_million: 0 },
    both: { output_msat_per_million: 50, input_msat_per_million: 40 },
    between: { output_msat_per_million: 150 },
    above: { output_msat_per_million: 250, input_msat_per_million: 40 },
  });
  assert.deepEqual(rows.map((row) => verdict(row, data, tokens)), [
    { text: "Below cost", color: "bad" },
    { text: "Below cost, input sales not counted", color: "warn" },
    { text: "Pays only if the machine runs anyway", color: "warn" },
    { text: "Above cost", color: "good" },
  ]);
});

test("earnings and the net need a bitcoin price", () => {
  const earnings = readEarnings({ last_24h: { msat: 50_000_000, requests: 12 } });
  const now = (totals.since_unix + 40 * 86_400) * 1000;
  const withBtc = ledger(totals, earnings, effectiveTariff({ electricity_price_per_kwh: 0.2, btc_price: 100000 }, {}), "last_24h", now);
  // 50,000 sat at 100,000 per BTC is 50; electricity 0.5 kWh at 0.2 is 0.1.
  assert.ok(Math.abs(withBtc.earned - 50) < 1e-9);
  assert.ok(Math.abs(withBtc.net - 49.9) < 1e-9);
  assert.equal(withBtc.requests, 12);
  const withoutBtc = ledger(totals, earnings, effectiveTariff({ electricity_price_per_kwh: 0.2 }, {}), "last_24h", now);
  assert.equal(withoutBtc.earnedMsat, 50_000_000);
  assert.equal(withoutBtc.earned, null);
  assert.equal(withoutBtc.net, null);
  // A window the earnings do not cover has nothing earned, not zero.
  assert.equal(ledger(totals, earnings, effectiveTariff({ btc_price: 1 }, {}), "last_7d").earnedMsat, null);
});

test("earnings are read in every shape the host may return, and nothing else", () => {
  const plain = { last_24h: { msat: 1000, requests: 1 }, all_time: { earned_msat: 5000, request_count: 3 } };
  assert.deepEqual(readEarnings(plain), {
    last_24h: { msat: 1000, requests: 1 },
    all_time: { msat: 5000, requests: 3 },
  });
  assert.deepEqual(readEarnings({ structuredContent: plain }), readEarnings(plain));
  assert.deepEqual(readEarnings({ content: [{ type: "text", text: JSON.stringify(plain) }] }), readEarnings(plain));
  assert.equal(readEarnings({ isError: true, content: [{ type: "text", text: "unknown command: earnings" }] }), null);
  assert.equal(readEarnings({ content: [{ type: "text", text: "not json" }] }), null);
  assert.equal(readEarnings({ error: "unknown command" }), null);
  assert.equal(readEarnings({ last_24h: { msat: -5 } }), null);
  assert.equal(readEarnings({ last_24h: { msat: "5" } }), null);
  assert.equal(readEarnings(null), null);
  assert.equal(readEarnings([]), null);
});

test("an above-idle figure larger than the energy is held to it", () => {
  const row = ledger({ last_24h: window(1, 10, 25) }, null, effectiveTariff({}, {}), "last_24h");
  assert.equal(row.aboveIdleWh, 10);
  assert.equal(ledger({}, null, effectiveTariff({}, {}), "last_24h"), null);
});

test("bar shares stay within the bar", () => {
  assert.equal(share(5, 10), 0.5);
  assert.equal(share(20, 10), 1);
  assert.equal(share(-1, 10), 0);
  assert.equal(share(3, 0), 0);
  assert.equal(share(Number.NaN, 10), 0);
});

test("the easing starts at 0, ends at 1 and only rises", () => {
  assert.equal(easeOutExpo(0), 0);
  assert.equal(easeOutExpo(1), 1);
  assert.equal(easeOutExpo(2), 1);
  let previous = 0;
  for (let i = 1; i <= 100; i += 1) {
    const value = easeOutExpo(i / 100);
    assert.ok(value >= previous);
    previous = value;
  }
});

test("a sensor is quiet once its last reading is older than the limit", () => {
  const now = 1_800_000_000_000;
  const at = (ms) => ({ last_reading_unix_ns: ms * 1e6 });
  assert.equal(sensorQuiet(at(now - 1000), now), false);
  assert.equal(sensorQuiet(at(now - QUIET_AFTER_MS - 1), now), true);
  assert.equal(sensorQuiet({}, now), false);
});

test("a typed price keeps its digits, amounts keep three", () => {
  assert.match(money(0.2016, "", 6), /^0[.,]2016$/);
  assert.match(money(0.2016, ""), /^0[.,]202$/);
});

test("a page with nothing to show says what is missing, not that the node is off", async (t) => {
  for (const [module, name] of [[energyPage, "energy"], [nodePage, "node"]]) {
    await t.test(name, async (t) => {
      const answers = { status: {}, down: true };
      const page = await mountPage(t, module, name, answers);
      assert.equal(page.status.style.color, "bad");
      answers.down = false;
      await page.poll();
      assert.match(page.status.textContent, /allow_inference_observation = true/);
      assert.match(page.status.textContent, /GPU/);
      assert.equal(page.status.style.color, "foreground");
    });
  }
});

test("a bitcoin price of 0 is no price, as for the plugin's --btc-price", () => {
  const plugin = { electricity_price_per_kwh: 0.2, btc_price: 90000 };
  assert.equal(effectiveTariff(plugin, { btcPrice: 0 }).btcPrice, 90000);
  assert.equal(effectiveTariff({}, { btcPrice: 0 }).btcPrice, null);
  // Electricity can be free.
  assert.equal(effectiveTariff(plugin, { pricePerKwh: 0 }).pricePerKwh, 0);
});

test("what was earned never passes for money while it is still in millisatoshis", async (t) => {
  const data = { electricity_price_per_kwh: 0.2, currency: "EUR", totals };
  const page = await mountPage(t, nodePage, "node", {
    status: { "powermetrics-plugin": { state: "ready", data } },
    earnings: { last_24h: { msat: 50_000_000, requests: 3 } },
  });
  assert.equal(page.figure("Earned").textContent, "50k sat");
  // 50,000 sat at 100,000 a bitcoin are 50: nothing on the way there is more.
  page.type("btcPrice", "100000");
  page.draw(20);
  assert.equal(page.figure("Earned").textContent, money(50, "EUR"));
});

test("the price fields follow the plugin's prices when it restarts with others", async (t) => {
  const plugin = { state: "ready", data: { electricity_price_per_kwh: 0.2, currency: "EUR", totals } };
  const page = await mountPage(t, nodePage, "node", { status: { "powermetrics-plugin": plugin } });
  assert.equal(page.input("pricePerKwh").value, 0.2);
  page.input("currency").value = "us";
  await page.poll();
  assert.equal(page.input("currency").value, "us", "a poll leaves what is being typed");
  page.input("currency").value = "EUR";
  Object.assign(plugin.data, { electricity_price_per_kwh: 0.3, btc_price: 90000 });
  await page.poll();
  assert.equal(page.input("pricePerKwh").value, 0.3);
  assert.equal(page.input("btcPrice").value, 90000);
});
