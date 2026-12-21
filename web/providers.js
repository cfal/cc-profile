// Cards and forms are driven by the Rust descriptors. Only the daemon contacts providers.
const money = (amount, currency) => new Intl.NumberFormat(undefined, {
  style: "currency", currency, maximumFractionDigits: 9,
}).format(amount);
const count = value => new Intl.NumberFormat(undefined, {maximumFractionDigits: 6}).format(value);

function metricText(v, percent) {
  switch (v.type) {
    case "money": return money(v.amount, v.currency);
    case "percentage": return percent(v.used_pct) + " used";
    case "count": return count(v.value) + " " + v.unit;
    case "quota": return count(v.used) + " / " + count(v.limit) + " " + v.unit;
    case "budget": return money(v.spent, v.currency) + " / " + money(v.limit, v.currency);
    case "text": return v.text;
    default: return "Unavailable";
  }
}

export function mountProviders(root, {
  api, el, ib, btn, pill, field, select, modal, proxyFields, refreshControl, percent,
  scheduleVisible, cancelTask, resetTime, quotaTime, updateQuotaTimes,
}) {
  const grid = el("div", {class: "quota-grid"});
  const status = el("p", {class: "caption"});
  const add = btn("Add provider", () => configure(), "plus");
  const all = refreshControl("Refresh other providers", () => refresh({}));
  add.disabled = true;
  all.button.hidden = true;
  root.append(el("div", {class: "sectionhead"},
    el("h2", {id: "providers-heading"}, "Other providers"),
    el("div", {class: "actions"}, all.button, add)), status, grid);

  const cards = new Map();
  let catalog, seq = 0;
  const caption = value => el("span", {class: "caption"}, value);
  const retrying = r => r.retry_ms > Date.now();

  function metric(item, stale) {
    const {value, label, presentation, reset_at_ms: reset} = item;
    const formatted = metricText(value, percent);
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
        el("div", {class: "metric-detail"},
          value.type !== "percentage" && caption(formatted + " used"), reset && resetTime(reset)));
    }
    const hero = presentation.kind === "hero";
    return el("div", {class: hero ? "metric-hero" : "metric-row"},
      el("div", {}, label, item.period && caption(item.period)),
      presentation.kind === "badge" ? pill(formatted) : el("strong", {}, formatted),
      reset && resetTime(reset));
  }

  function configure(account) {
    const type = select(catalog.map(p => [p.id, p.name]), account?.provider || catalog[0].id,
      {disabled: !!account});
    const label = el("input", {maxlength: 100, value: account?.label || "", placeholder: "Optional account name"});
    const enabled = el("input", {type: "checkbox", checked: account?.enabled ?? true});
    const connection = proxyFields(account);
    const fields = el("div", {class: "provider-fields"});
    const inputs = new Map();
    function showFields() {
      const descriptor = catalog.find(p => p.id === type.value);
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
    const controls = [field("Provider", type), field("Label", label), fields, ...connection.controls,
      el("label", {class: "switch"}, enabled, "Enable monitoring")];
    const dialog = modal(account ? "Edit provider" : "Add provider", controls,
      account ? "Save changes" : "Add provider", async () => {
        const config = Object.fromEntries([...inputs].map(([k, input]) => [k, input.value.trim()]));
        const body = {provider: type.value, label: label.value.trim(), enabled: enabled.checked,
          revision: account?.revision, config, ...connection.values()};
        await api(account ? "providers/" + account.id : "providers", account ? "PATCH" : "POST", body);
      }, () => read(true));
    dialog.addEventListener("close", () => {
      for (const control of controls) {
        for (const input of control.querySelectorAll("input")) input.value = "";
      }
    }, {once: true});
  }

  function card(a, descriptor) {
    const name = descriptor.name + (a.label ? " / " + a.label : "");
    const edit = ib("Edit " + name, "pencil", () => configure(a));
    const remove = ib("Remove " + name, "x", () => modal("Remove provider",
      [el("p", {}, "Remove ", el("strong", {}, name), " and its saved credentials from this dashboard?")],
      "Remove", () => api("providers/" + a.id, "DELETE", {revision: a.revision}), () => read(false)));
    const check = refreshControl("Refresh " + name, () => refresh({id: a.id, revision: a.revision}));
    const title = descriptor.dashboard_url ? el("a", {href: descriptor.dashboard_url, target: "_blank",
      rel: "noopener noreferrer"}, descriptor.name) : descriptor.name;
    const body = el("div", {class: "quota-body"});
    const section = el("section", {class: "quota-card provider-card", "aria-label": name},
      el("div", {class: "sectionhead"}, el("h3", {}, title, a.label && el("span", {class: "quota-name"}, a.label)),
        el("div", {class: "actions"}, edit, a.enabled && check.button, remove)), body);
    let last;
    function update(r) {
      check.update(r.loading, r.loading || retrying(r));
      const signature = JSON.stringify([r, retrying(r)]);
      if (last === signature) return;
      last = signature;
      if (!a.enabled) return body.replaceChildren(pill("Monitoring paused"));
      const meta = el("div", {class: "quota-meta"});
      if (r.snapshot?.plan) meta.append(pill(r.snapshot.plan, "blue"));
      if (r.success_ms) meta.append(quotaTime(r.success_ms, "last-updated caption"));
      if (r.stale && r.snapshot) meta.append(pill("Stale", "amber"));
      if (!r.success_ms && !r.error) meta.append(caption(r.loading ? "Checking…" : "Not checked"));
      const content = [meta];
      if (r.error) {
        const retry = retrying(r) ? " Retry after " + new Date(r.retry_ms).toLocaleTimeString() + "." : "";
        content.push(el("p", {class: "caption warn"}, r.error + retry));
      }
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
    catalog = data.catalog;
    add.disabled = false;
    const enabled = data.items.filter(a => a.enabled);
    all.button.hidden = !enabled.length;
    const checking = enabled.some(a => a.reading.loading);
    all.update(checking, checking || enabled.every(a => retrying(a.reading)));
    cancelTask("provider-retry");
    const retries = enabled.map(a => a.reading).filter(retrying).map(r => r.retry_ms);
    if (retries.length) {
      scheduleVisible("provider-retry", () => {
        if (root.isConnected) draw(data);
      }, Math.max(1, Math.min(...retries) - Date.now()));
    }
    status.removeAttribute("role");
    status.hidden = !!data.items.length;
    status.textContent = "Track API balances, spending and quotas separately from chat routing.";
    const ids = new Set(data.items.map(a => a.id));
    for (const [id, entry] of cards) {
      if (!ids.has(id)) {
        entry.section.remove();
        cards.delete(id);
      }
    }
    data.items.forEach((a, i) => {
      let entry = cards.get(a.id);
      if (entry?.revision !== a.revision) {
        entry?.section.remove();
        entry = card(a, catalog.find(p => p.id === a.provider));
        cards.set(a.id, entry);
        grid.insertBefore(entry.section, grid.children[i] || null);
      }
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
