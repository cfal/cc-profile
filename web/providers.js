// Cards and forms are driven by the Rust descriptors. Only the daemon contacts providers.
const money = (amount, currency, balance = false) => new Intl.NumberFormat(undefined, {
  style: "currency", currency,
  currencyDisplay: currency === "CNY" ? "narrowSymbol" : "symbol",
  ...(balance
    ? {minimumFractionDigits: 2, maximumFractionDigits: 2, roundingMode: "floor"}
    : {maximumFractionDigits: 9}),
}).format(amount);
const count = value => new Intl.NumberFormat(undefined, {maximumFractionDigits: 6}).format(value);
const compact = new Intl.NumberFormat("en-US", {notation: "compact", maximumFractionDigits: 1});
// Compact notation stops at trillions. Bound larger counters as well.
const tokens = value => value >= 1e15 ? Number(value).toExponential(1) : compact.format(value);

function metricText({id, value: v}, percent, formatCount = count) {
  switch (v.type) {
    case "money": return money(v.amount, v.currency, id === "balance" || id === "owed");
    case "percentage": return percent(v.used_pct) + " used";
    case "count": return formatCount(v.value) + " " + v.unit;
    case "quota": return formatCount(v.used) + " / " + formatCount(v.limit) + " " + v.unit;
    case "budget": return money(v.spent, v.currency) + " / " + money(v.limit, v.currency);
    case "text": return v.text;
    default: return "Unavailable";
  }
}

export function providerTitle(name, plan) {
  return plan ? name + " (" + plan + ")" : name;
}

function providerName(account, descriptor) {
  return descriptor.name + (account.label ? " / " + account.label : "");
}

function providerList(data) {
  const byName = (a, b) => a.name.localeCompare(b.name);
  const catalog = [...data.catalog].sort(byName);
  const types = new Map(catalog.map(p => [p.id, p]));
  // A stable sort by provider alone keeps the saved account order within each group.
  const items = [...data.items].sort((a, b) => byName(types.get(a.provider), types.get(b.provider)));
  return {catalog, types, items};
}

export function mountProviders(root, {
  api, el, btn, pill, refreshControl, percent, nameDisplay,
  scheduleVisible, cancelTask, resetTime, quotaTime, updateQuotaTimes,
}) {
  const grid = el("div", {class: "quota-grid"});
  const status = el("p", {class: "caption"});
  const all = refreshControl("Refresh other providers", () => refresh({}));
  all.button.hidden = true;
  root.append(el("div", {class: "sectionhead"},
    el("h2", {id: "providers-heading"}, "Other providers"),
    all.button), status, grid);

  const cards = new Map();
  let seq = 0;
  const caption = value => el("span", {class: "caption"}, value);
  const retrying = r => r.retry_ms > Date.now();

  function usageTable({label, period, value: {currency, rows}}) {
    const periods = {today: "Today", week: "This week", month: "This month", last_30_days: "Last 30 days"};
    const columns = [["tokens", "Tokens"], ["spend", "Spend"], ["prepaid", "Prepaid"]]
      .filter(([key]) => rows.some(row => row[key] != null));
    function cell(key, value) {
      if (value == null) return el("td", {}, el("span", {"aria-label": "Unavailable"}, "—"));
      if (key !== "tokens") return el("td", {}, money(value, currency));
      const title = Number.isSafeInteger(value) ? count(value) : null;
      return el("td", {title}, tokens(value));
    }
    return el("div", {class: "provider-usage"},
      el("table", {"aria-label": label + " in UTC"},
        el("thead", {}, el("tr", {}, el("th", {scope: "col"}, "Period (UTC)"),
          columns.map(([, title]) => el("th", {scope: "col"}, title)))),
        el("tbody", {}, rows.map(row => el("tr", {},
          el("th", {scope: "row", title: row.period === "last_30_days" && "Today and the previous 29 UTC dates"},
            periods[row.period]),
          columns.map(([key]) => cell(key, row[key])))))),
      period && caption(period));
  }

  function metric(item, stale) {
    const {value, label, presentation, reset_at_ms: reset} = item;
    if (presentation.kind === "table") return usageTable(item);
    const isTokens = value.unit === "tokens";
    const formatted = metricText(item, percent, isTokens ? tokens : count);
    const title = isTokens ? metricText(item, percent) : null;
    if (presentation.kind === "bar") {
      const used = value.type === "percentage" ? value.used_pct : 100 * (value.used ?? value.spent) / value.limit;
      const remaining = presentation.direction === "remaining";
      const amount = Math.max(0, Math.min(100, remaining ? 100 - used : used));
      const summary = percent(amount) + (remaining ? " left" : " used");
      const expired = reset != null && reset <= Date.now();
      return el("div", {class: "quota"},
        el("div", {}, el("strong", {}, label), item.period && caption(item.period)),
        el("div", {class: "quota-value"}, el("span", {}, summary),
          el("progress", {max: 100, value: amount, class: stale || expired ? "stale-meter" : "",
            "aria-label": label + (remaining ? " remaining" : " used"), "aria-valuetext": summary})),
        el("div", {class: "metric-detail", title},
          value.type !== "percentage" && caption(formatted + " used"), reset && resetTime(reset)));
    }
    const hero = presentation.kind === "hero";
    return el("div", {class: hero ? "metric-hero" : "metric-row", title},
      el("div", {}, label, item.period && caption(item.period)),
      presentation.kind === "badge" ? pill(formatted) : el("strong", {}, formatted),
      reset && resetTime(reset));
  }

  function card(a, descriptor) {
    const check = refreshControl("Refresh " + descriptor.name, () => refresh({id: a.id, revision: a.revision}));
    const body = el("div", {class: "quota-body"});
    const title = el("span");
    const label = a.label && el("span", {class: "quota-name"});
    const section = el("section", {class: "quota-card provider-card", "aria-label": descriptor.name},
      el("div", {class: "sectionhead"}, el("h3", {}, title, label), check.button), body);
    if (label) nameDisplay.bind(section, hidden => {
      label.hidden = hidden;
      label.textContent = hidden ? "" : a.label;
      const name = hidden ? descriptor.name : providerName(a, descriptor);
      section.setAttribute("aria-label", name);
      check.button.title = "Refresh " + name;
      check.button.setAttribute("aria-label", check.button.title);
    });
    let last;
    function update(r) {
      check.update(r.loading);
      const signature = JSON.stringify(r);
      if (last === signature) return;
      last = signature;
      title.textContent = providerTitle(descriptor.name, r.snapshot?.plan);
      const meta = el("div", {class: "quota-meta"});
      if (r.success_ms) meta.append(quotaTime(r.success_ms, "last-updated caption"));
      if (r.stale && r.snapshot) meta.append(pill("Stale", "amber"));
      if (!r.success_ms && !r.error) meta.append(caption(r.loading ? "Checking…" : "Not checked"));
      const content = [meta];
      if (r.error) content.push(el("p", {class: "caption warn"}, r.error));
      if (r.snapshot) {
        content.push(...r.snapshot.items.map(item => metric(item, r.stale)));
        for (const warning of r.snapshot.warnings) content.push(el("p", {class: "caption warn"}, warning));
      }
      body.replaceChildren(...content);
      updateQuotaTimes(body);
    }
    return {section, revision: a.revision, update};
  }

  function draw(data) {
    const {types, items} = providerList(data);
    const enabled = items.filter(a => a.enabled);
    all.button.hidden = !enabled.length;
    const checking = enabled.some(a => a.reading.loading);
    all.update(checking, enabled.every(a => a.reading.loading));
    status.removeAttribute("role");
    status.hidden = !!enabled.length;
    if (!enabled.length) {
      status.textContent = items.length ? "No enabled providers." : "Set up balance and usage checks in the Providers tab.";
    }
    const ids = new Set(enabled.map(a => a.id));
    for (const [id, entry] of cards) {
      if (!ids.has(id)) {
        entry.section.remove();
        cards.delete(id);
      }
    }
    enabled.forEach((a, i) => {
      let entry = cards.get(a.id);
      if (entry?.revision !== a.revision) {
        entry?.section.remove();
        entry = card(a, types.get(a.provider));
        cards.set(a.id, entry);
      }
      if (grid.children[i] !== entry.section) grid.insertBefore(entry.section, grid.children[i] || null);
      entry.update(a.reading);
    });
    return enabled;
  }

  async function refresh(body) {
    await api("providers/refresh", "POST", body);
    await read(false);
  }

  // Never replace the startup log filters or trigger a native quota refresh.
  async function read(automatic) {
    if (!root.isConnected) return;
    if (document.hidden) return scheduleVisible("providers", () => read(automatic));
    const current = ++seq;
    cancelTask("providers");
    try {
      const data = await api("providers");
      if (current !== seq || !root.isConnected) return;
      const enabled = draw(data);
      if (document.hidden) return scheduleVisible("providers", () => read(true));
      if (automatic && enabled.some(({reading: r}) => r.stale && !r.loading && !retrying(r))) {
        await refresh({stale_only: true});
      } else if (enabled.some(a => a.reading.loading)) {
        scheduleVisible("providers", () => read(false), 1000);
      } else if (enabled.length) {
        scheduleVisible("providers", () => read(true), data.fresh_ms);
      }
    } catch (e) {
      if (current !== seq || !root.isConnected) return;
      status.setAttribute("role", "alert");
      status.hidden = false;
      status.replaceChildren(e.message, " ", btn("Retry", () => read(true)));
    }
  }
  scheduleVisible("providers", () => read(true));
}

export function providerSettings(data, params, {
  api, el, btn, ib, field, select, modal, proxyFields, proxyModes, pill, guard, go, render, datum, empty, providerTabs,
}) {
  const {catalog, types, items} = providerList(data);
  const filter = types.has(params.get("type")) ? params.get("type") : "";
  const accounts = items.filter(a => !filter || a.provider === filter);
  const selected = accounts.find(a => a.id === params.get("id")) || accounts[0];
  const tabs = providerTabs(catalog.map(p => [p.id, p.name]), filter, type => go("providers", {type}));
  const toolbar = el("div", {class: "account-toolbar"}, tabs,
    btn("Add provider", () => configure(), "plus", "primary"));
  if (!selected) return [toolbar, empty(filter ? "No " + types.get(filter).name + " accounts" : "No providers yet",
    "Add a provider to see balances, spending and quotas on the dashboard.")];

  const list = el("div", {class: "account-list", "aria-label": "Provider accounts"});
  for (const a of accounts) {
    const descriptor = types.get(a.provider);
    list.append(el("button", {type: "button", class: "account-row",
        "aria-pressed": String(a.id === selected.id), onclick: () => go("providers", {type: filter, id: a.id})},
      a.label && el("span", {class: "provider-name"}, descriptor.name),
      el("span", {class: "row"}, el("strong", {}, a.label || descriptor.name),
        a.enabled ? pill("Enabled", "green") : pill("Disabled")),
      el("span", {class: "caption"}, proxyModes[a.proxy_mode])));
  }

  const descriptor = types.get(selected.provider);
  const name = providerName(selected, descriptor);
  const endpoint = "providers/" + selected.id;
  const enabled = el("input", {type: "checkbox", checked: selected.enabled, "aria-describedby": "monitoring-note"});
  enabled.onchange = guard(async () => {
    enabled.disabled = true;
    try {
      await api(endpoint, "PATCH", {enabled: enabled.checked, revision: selected.revision});
      await render();
    } catch (error) {
      enabled.checked = selected.enabled;
      enabled.disabled = false;
      throw error;
    }
  });
  const remove = () => modal("Remove provider",
    [el("p", {}, "Remove ", el("strong", {}, name), " and its saved credentials from this dashboard?")],
    "Remove", async () => {
      await api(endpoint, "DELETE", {revision: selected.revision});
      go("providers", {type: filter});
    });
  const detail = el("div", {class: "detail"},
    el("div", {class: "detail-heading"},
      el("div", {}, selected.label && el("span", {class: "provider-name"}, descriptor.name),
        el("h2", {}, selected.label || descriptor.name)),
      el("div", {class: "actions"}, ib("Edit " + name, "pencil", () => configure(selected)),
        ib("Remove " + name, "x", remove))),
    el("section", {}, el("h3", {}, "Monitoring"),
      el("label", {class: "switch"}, enabled, "Enabled"),
      el("p", {id: "monitoring-note", class: "caption"},
        "The dashboard checks for updates every five minutes while visible. Disabling this provider hides its card and stops refreshes.")),
    el("section", {}, el("h3", {}, "Connection"),
      el("dl", {class: "facts"}, descriptor.fields.map(f => {
        const value = selected.config[f.key];
        if (f.kind === "secret") return datum(f.label, selected.saved_secrets.includes(f.key) ? "Saved" : "Not set");
        if (f.kind === "select") return datum(f.label, f.options.find(([k]) => k === value)?.[1] || "Not set");
        return datum(f.label, value || "Not set");
      }), datum("Proxy", selected.proxy_url?.url || proxyModes[selected.proxy_mode]))));
  return [toolbar, el("div", {class: "account-grid"}, list, detail)];

  function configure(account) {
    const type = select(catalog.map(p => [p.id, p.name]), account?.provider || filter || catalog[0].id,
      {disabled: !!account});
    const label = el("input", {maxlength: 100, value: account?.label || "", placeholder: "Optional account name"});
    const enabled = el("input", {type: "checkbox", checked: account?.enabled ?? true});
    const connection = proxyFields(account);
    const fields = el("div", {class: "provider-fields"});
    const inputs = new Map();
    function showFields() {
      const descriptor = types.get(type.value);
      fields.replaceChildren();
      inputs.clear();
      for (const f of descriptor.fields) {
        const secret = f.kind === "secret", saved = account?.saved_secrets.includes(f.key);
        const current = account?.config[f.key];
        const input = f.kind === "select"
          ? select(f.options, current ?? f.options[0][0])
          : el("input", {type: secret ? "password" : "text", autocomplete: secret ? "new-password" : "off",
              spellcheck: "false", required: f.required && !saved, maxlength: secret ? 4096 : 256,
              value: current || "", placeholder: saved ? "Leave blank to keep the saved key" : ""});
        inputs.set(f.key, input);
        fields.append(field(f.label, input));
        if (f.hint) fields.append(el("p", {class: "caption"}, f.hint));
      }
    }
    type.onchange = showFields;
    showFields();
    const controls = [field("Provider", type), field("Label", label), fields, ...connection.controls];
    if (!account) controls.push(el("label", {class: "switch"}, enabled, "Enabled"));
    const dialog = modal(account ? "Edit provider" : "Add provider", controls,
      account ? "Save changes" : "Add provider", async () => {
        const config = Object.fromEntries([...inputs].map(([k, input]) => [k, input.value.trim()]));
        const body = {provider: type.value, label: label.value.trim(), enabled: enabled.checked,
          revision: account?.revision, config, ...connection.values()};
        const saved = await api(account ? "providers/" + account.id : "providers", account ? "PATCH" : "POST", body);
        go("providers", {type: saved.provider === filter ? filter : "", id: saved.id});
      });
    dialog.addEventListener("close", () => {
      for (const control of controls) {
        for (const input of control.querySelectorAll("input")) input.value = "";
      }
    }, {once: true});
  }
}
