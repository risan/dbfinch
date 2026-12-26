// Four short scenes played on a faithful drawing of DBFinch 0.4.0.
// Everything runs on one clock, so pausing freezes typing, pointer movement,
// and the active card's progress bar at the exact millisecond.
(() => {
  const app = document.querySelector("#app");
  const items = [...document.querySelectorAll(".scenes li")];
  const playback = document.querySelector("#playback");
  const prevBtn = document.querySelector("#prev-scene");
  const nextBtn = document.querySelector("#next-scene");
  const demoBar = document.querySelector("#demo-bar");
  const caption = document.querySelector("#caption");
  const stepCount = document.querySelector("#step-count");
  const runKeys = document.querySelectorAll('[data-key="run"]');

  // --- Invented shop dataset (matches screenshot.webp)
  const FIRST = ["Maya", "Theo", "Priya", "Jonas", "Zoë", "Kenji", "Lucía", "Omar", "Freya", "Mateo", "Aiko", "Noor"];
  const LAST = ["Lindqvist", "Okafor", "Varga", "Sato", "Moreau", "Haddad", "Novak", "Ferreira", "Keller", "Ito"];
  const LAND = ["SE", "NG", "HU", "JP", "FR", "LB", "CZ", "BR", "DE", "ID"];
  const PLAN = ["free", "pro", "pro", "team"];
  const customers = Array.from({ length: 2480 }, (_, n) => {
    const i = n + 1;
    const note = i % 5 ? null : "Prefers email";
    return [i, `${FIRST[(i * 7) % 12]} ${LAST[(i * 3) % 10]}`, LAND[(i * 3) % 10], PLAN[i % 4], `user${i}@example.com`, note];
  });
  const CUSTOMERS = [
    ["id", "int4", "num"],
    ["name", "text"],
    ["country", "text"],
    ["plan", "text"],
    ["email", "text", "wide"],
    ["notes", "text", "wide"],
  ];
  const SPENT = [
    ["name", "text"],
    ["country", "text"],
    ["orders", "int8", "num"],
    ["spent", "numeric", "num"],
  ];
  const top = [
    ["Maya Moreau", "FR", "5", "1658.75"],
    ["Kenji Haddad", "LB", "5", "1652.50"],
    ["Aiko Novak", "CZ", "5", "1646.25"],
    ["Jonas Ferreira", "BR", "5", "1640.00"],
    ["Maya Keller", "DE", "5", "1638.75"],
    ["Kenji Ito", "ID", "5", "1632.50"],
    ["Aiko Lindqvist", "SE", "5", "1626.25"],
    ["Jonas Okafor", "NG", "5", "1620.00"],
    ["Freya Varga", "HU", "5", "1618.75"],
    ["Kenji Sato", "JP", "5", "1612.50"],
  ];

  const OPEN = 'SELECT * FROM "shop"."customers" LIMIT 100';
  const SORTED = 'SELECT * FROM "shop"."customers" ORDER BY "country" LIMIT 100';
  const QUERY =
    "SELECT c.name, c.country, count(*) AS orders, sum(o.total) AS spent\n" +
    "FROM shop.customers c\n" +
    "JOIN shop.orders o ON o.customer_id = c.id\n" +
    "GROUP BY c.id\n" +
    "ORDER BY spent DESC\n" +
    "LIMIT 10;";
  // Depth, step, what it reads, rows and cost, as PostgreSQL estimates them.
  const STEPS = [
    [0, "Limit", "", "10", "384"],
    [1, "Sort", "", "2,480", "390"],
    [2, "HashAggregate", "", "2,480", "331"],
    [3, "Hash Join", "", "10,400", "253"],
    [4, "Seq Scan", "orders o", "10,400", "171"],
    [4, "Hash", "", "2,480", "54.8"],
    [5, "Seq Scan", "customers c", "2,480", "54.8"],
  ];
  const UPDATE =
    'UPDATE "shop"."customers" SET "plan" = CAST($1::text AS text) WHERE "id" = CAST($2::text AS integer);\n' +
    "-- values:\n" +
    "--  1 = 'pro'\n" +
    "--  2 = '4'";

  // --- Crisp inline SVG icons (matching app style)
  const IC = {
    chevRight: '<svg class="chev" width="11" height="11" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round"><path d="m6 4 4 4-4 4"/></svg>',
    chevDown: '<svg class="chev" width="11" height="11" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round"><path d="m4 6 4 4 4-4"/></svg>',
    db: '<svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8"><ellipse cx="12" cy="5" rx="8" ry="3"/><path d="M4 5v14a8 3 0 0 0 16 0V5"/></svg>',
    table: '<svg width="12" height="12" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.3"><rect x="1.5" y="2.5" width="13" height="11" rx="1"/><path d="M1.5 6h13M1.5 9.8h13M6 6v7.5"/></svg>',
    view: '<svg width="12" height="12" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.3"><path d="M1.5 8s2.5-4.5 6.5-4.5S14.5 8 14.5 8s-2.5 4.5-6.5 4.5S1.5 8 1.5 8Z"/><circle cx="8" cy="8" r="1.8"/></svg>',
    search: '<svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round"><circle cx="11" cy="11" r="7"/><path d="m20 20-3.5-3.5"/></svg>',
    refresh: '<svg class="refresh" width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round"><path d="M21 12a9 9 0 1 1-2.64-6.36"/><path d="M21 3v6h-6"/></svg>',
    history: '<svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round"><path d="M3 12a9 9 0 1 0 3-6.7L3 8"/><path d="M3 3v5h5M12 7v5l3 2"/></svg>',
    gear: '<svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round"><circle cx="12" cy="12" r="3"/><path d="M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 1 1-2.83 2.83l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 1 1-4 0v-.09A1.65 1.65 0 0 0 9 19.4a1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 1 1-2.83-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H3a2 2 0 1 1 0-4h.09A1.65 1.65 0 0 0 4.6 9a1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 1 1 2.83-2.83l.06.06a1.65 1.65 0 0 0 1.82.33H9a1.65 1.65 0 0 0 1-1.51V3a2 2 0 1 1 4 0v.09a1.65 1.65 0 0 0 1 1.51 1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 1 1 2.83 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82V9c.26.6.85 1 1.51 1H21a2 2 0 1 1 0 4h-.09a1.65 1.65 0 0 0-1.51 1Z"/></svg>',
    play: '<svg width="11" height="11" viewBox="0 0 16 16" fill="currentColor"><path d="M4 2.5v11l9-5.5Z"/></svg>',
    fast: '<svg width="11" height="11" viewBox="0 0 16 16" fill="currentColor"><path d="M2 3v10l6-5Zm6 0v10l6-5Z"/></svg>',
    plan: '<svg width="12" height="12" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.3"><rect x="1.5" y="6" width="4" height="4" rx="0.8"/><rect x="10.5" y="2" width="4" height="4" rx="0.8"/><rect x="10.5" y="10" width="4" height="4" rx="0.8"/><path d="M5.5 8H8M10.5 4H8v8h2.5"/></svg>',
    plus: '<svg width="12" height="12" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round"><path d="M8 3.5v9M3.5 8h9"/></svg>',
    lock: '<svg width="10" height="10" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2"><rect x="4" y="11" width="16" height="10" rx="2"/><path d="M8 11V7a4 4 0 0 1 8 0v4"/></svg>',
    shield: '<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M12 2 4 5v6c0 5 3.4 9.7 8 11 4.6-1.3 8-6 8-11V5l-8-3Z"/><path d="M12 8v4m0 4h.01"/></svg>',
    check: '<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.4" stroke-linecap="round" stroke-linejoin="round"><path d="m20 6-11 11-5-5"/></svg>',
    dl: '<svg width="11" height="11" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round"><path d="M12 4v12m0 0-4-4m4 4 4-4M5 20h14"/></svg>',
    copy: '<svg width="11" height="11" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round"><rect x="9" y="9" width="11" height="11" rx="2"/><path d="M5 15V6a2 2 0 0 1 2-2h9"/></svg>',
    spark: '<svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round"><rect x="3" y="4" width="18" height="16" rx="2"/><path d="M7 9l3 3-3 3M13 15h4"/></svg>',
    pauseBtn: '<svg width="12" height="12" viewBox="0 0 16 16" fill="currentColor" aria-hidden="true"><rect x="3.5" y="2.5" width="3" height="11" rx="1"/><rect x="9.5" y="2.5" width="3" height="11" rx="1"/></svg>',
    playBtn: '<svg width="12" height="12" viewBox="0 0 16 16" fill="currentColor" aria-hidden="true"><path d="M4 2.5v11l9-5.5Z"/></svg>',
    replayBtn: '<svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M3 12a9 9 0 1 0 3-6.7L3 8"/><path d="M3 3v5h5"/></svg>',
  };

  const tables = [
    ["coupons", "1", "table"],
    ["customers", "2.5k", "table"],
    ["order_items", "10.4k", "table"],
    ["orders", "10.4k", "table"],
    ["products", "320", "table"],
    ["shipments", "5.2k", "table"],
    ["top_customers", "", "view"],
  ];

  app.innerHTML = `
    <div class="title">
      <img src="/favicon.svg" width="15" height="15" alt="">
      <strong>DBFinch</strong>
      <div class="win-controls">
        <svg width="10" height="10" viewBox="0 0 10 10" fill="none" stroke="currentColor"><path d="M1 5h8"/></svg>
        <svg width="10" height="10" viewBox="0 0 10 10" fill="none" stroke="currentColor"><rect x="1" y="1" width="8" height="8"/></svg>
        <svg width="10" height="10" viewBox="0 0 10 10" fill="none" stroke="currentColor"><path d="M1 1l8 8M9 1l-8 8"/></svg>
      </div>
    </div>
    <div class="top">
      <b class="dot"></b>
      <span class="conn-name"><span class="place"></span>${IC.chevDown}</span>
      <span class="slash">/</span>
      <span class="db-pill">${IC.db}acme_shop</span>
      <span class="badge">${IC.lock}READ-ONLY</span>
      <span class="server-group">
        <span>PostgreSQL 17.12</span>
        <span class="top-icons">${IC.search}${IC.history}${IC.gear}</span>
      </span>
    </div>
    <div class="tree">
      <div class="tree-head">${IC.chevRight}CONNECTIONS</div>
      <div class="tree-filter">${IC.search}<span>Filter tables</span>${IC.refresh}</div>
      <div class="tree-row schema">${IC.chevRight}public<span class="cnt">0</span></div>
      <div class="tree-row schema">${IC.chevRight}analytics<span class="cnt">3</span></div>
      <div class="tree-row schema open">${IC.chevDown}shop<span class="cnt">7</span></div>
      ${tables
        .map(
          ([name, rows, kind]) =>
            `<div class="tree-row" data-table="${name}">${IC[kind]}${name}<span class="cnt">${rows}</span></div>`,
        )
        .join("")}
    </div>
    <div class="main">
      <div class="tabs"></div>
      <div class="bar-row"></div>
      <div class="sql"></div>
      <div class="out"></div>
    </div>
    <div class="status">
      <span class="status-left"><b class="dot"></b><span class="said"></span></span>
      <span class="where"></span>
    </div>
    <svg class="mouse" width="17" height="23" aria-hidden="true">
      <path d="M1.5 1.5v16l4-3.7 2.6 6 2.8-1.2-2.6-5.8h5.4z" fill="#fff" stroke="#111" stroke-width="1.2" stroke-linejoin="round"/>
    </svg>`;

  const $ = (selector) => app.querySelector(selector);
  const mouse = $(".mouse");
  const escape = (text) => text.replace(/&/g, "&amp;").replace(/</g, "&lt;");

  function paint(sql) {
    return sql.replace(
      /(--.*)|('[^']*')|\b(SELECT|FROM|JOIN|ON|AS|GROUP|BY|ORDER|DESC|LIMIT|UPDATE|SET|WHERE|CAST|DELETE|sum|count|text|integer)\b|(\b\d+\b)|[&<]/g,
      (hit, note, string, word, number) =>
        note
          ? `<span class="c">${escape(hit)}</span>`
          : string
            ? `<span class="s">${escape(hit)}</span>`
            : word
              ? `<span class="w">${hit}</span>`
              : number
                ? `<span class="n">${hit}</span>`
                : escape(hit),
    );
  }

  function write(sql, caret = true) {
    const box = $(".sql");
    const lines = sql.split("\n");
    const html = lines
      .map((line, i) => {
        const isLast = i === lines.length - 1;
        return `<div class="sql-line${isLast && caret ? " cur" : ""}">${paint(line)}${isLast && caret ? "<i></i>" : ""}</div>`;
      })
      .join("");
    box.innerHTML = html;
    box.dataset.lines = lines.map((_, i) => i + 1).join("\n");
  }

  function tabs(...names) {
    $(".tabs").innerHTML =
      names
        .map((name, i) => {
          const active = i === names.length - 1 ? " on" : "";
          const icon = name === "customers" ? IC.table : '<b class="dot"></b>';
          return `<div class="tab${active}">${icon}${name}<span class="x">×</span></div>`;
        })
        .join("") + `<div class="tab-add">${IC.plus}</div>`;
  }

  // The tab of a table has no transaction mode.
  function tools(rightHtml = "", table = false) {
    $(".bar-row").innerHTML =
      `<span class="run">${IC.play}Run</span>` +
      `<span class="tool run-all">${IC.fast}Run all</span>` +
      `<span class="tool plan-btn">${IC.plan}Plan</span>` +
      `<span class="tool to-csv">${IC.dl}Run to CSV…</span>` +
      (table ? "" : `<span class="tx-seg"><span class="tx-on">Auto-commit</span><span>Manual</span></span>`) +
      `<span class="tool-right">${rightHtml}</span>`;
  }

  function cell(value, [, , kind = ""]) {
    return value === null ? `<td class="null ${kind}">NULL</td>` : `<td class="${kind}">${value}</td>`;
  }

  function grid(columns, rows, labelText) {
    $(".out").innerHTML =
      `<div class="res-bar">` +
      `<span class="res-pill">${labelText}</span>` +
      `<span class="res-tools"><span>${IC.dl}CSV</span><span>${IC.copy}Copy</span></span>` +
      `</div>` +
      `<div class="table-wrap"><table><thead><tr><th></th>` +
      columns
        .map(
          ([name, type, kind = ""]) =>
            `<th data-column="${name}" class="${kind === "wide" ? "wide" : ""}">${name}<small>${type}</small></th>`,
        )
        .join("") +
      `</tr></thead><tbody>` +
      rows
        .map((row, i) => `<tr><td>${i + 1}</td>${columns.map((column, c) => cell(row[c], column)).join("")}</tr>`)
        .join("") +
      `</tbody></table></div>`;
  }

  function showPlan() {
    $(".out").innerHTML =
      `<div class="res-bar"><span class="res-tabs"><span class="res-pill off">Result 1 · 10</span><span class="res-pill">Plan</span></span>` +
      `<span class="res-tools"><span>${IC.copy}Copy plan</span></span></div>` +
      `<div class="plan-note">Estimated plan. The statement was not run.</div>` +
      `<div class="table-wrap plan"><table><thead><tr><th>Step</th><th class="num">Rows</th><th class="num">Cost</th></tr></thead><tbody>` +
      STEPS.map(
        ([depth, step, on, rows, cost]) =>
          `<tr><td style="--depth:${depth}">${step}<small>${on}</small></td><td class="num">${rows}</td><td class="num">${cost}</td></tr>`,
      ).join("") +
      `</tbody></table></div>`;
  }

  function showEmptyHint(text = "Press <kbd>Ctrl+Enter</kbd> to run") {
    $(".out").innerHTML = `<div class="empty-hint">${IC.spark}<span>${text}</span></div>`;
  }

  function editor(lines) {
    const mobile = app.clientWidth < 640;
    const lh = mobile ? 17 : 20;
    $(".sql").style.setProperty("--sql", `${Math.max(1, lines) * lh + 20}px`);
  }

  function narrate(text) {
    caption.textContent = text;
  }

  function setProgress(sceneIndex, value) {
    items.forEach((item, i) => {
      const fill = item.querySelector(".progress-fill");
      if (!fill) return;
      fill.style.setProperty("--p", i === sceneIndex ? value.toFixed(3) : "0");
    });
  }

  function blank(place = "Acme shop") {
    app.classList.toggle("prod", place !== "Acme shop");
    $(".place").textContent = place;
    $(".where").textContent = `${place} / acme_shop`;
    $(".said").textContent = "Ready · Auto-commit";
    app.querySelectorAll(".veil, .toast, .names").forEach((node) => node.remove());
    app.querySelectorAll(".hot, .active").forEach((node) => node.classList.remove("hot", "active"));
    runKeys.forEach((key) => key.classList.remove("down"));
    tabs("query 1");
    tools("");
    editor(6);
    write("");
    showEmptyHint();
  }

  function showCustomers(rows = customers, sql = OPEN) {
    tabs("query 1", "customers");
    $('[data-table="customers"]')?.classList.add("active");
    tools('<span class="hint wide">Double-click a cell to edit</span>', true);
    editor(1);
    write(sql, false);
    grid(CUSTOMERS, rows.slice(0, 16), "Result 1 · 100");
    $(".said").textContent = "100 rows · 12 ms · Auto-commit";
  }

  // --- Single clock so pause freezes typing, mouse, and progress bar together
  const STOPPED = Symbol("stopped");
  const still = finch.still;
  let playing = 0;
  let paused = false;
  let ended = false;
  let currentScene = 0;
  let sceneElapsed = 0;
  let sceneDuration = 1;

  function tween(ms, move = () => {}) {
    if (still) return void move(1);
    const id = playing;

    return new Promise((done, stop) => {
      let spent = 0;
      let last;
      requestAnimationFrame(function step(now) {
        if (id !== playing) return stop(STOPPED);
        if (last !== undefined && !paused) {
          const dt = Math.min(now - last, 50);
          spent += dt;
          sceneElapsed += dt;
          setProgress(currentScene, Math.min(sceneElapsed / sceneDuration, 1));
        }
        last = now;
        const t = Math.min(spent / ms, 1);
        move(t);
        if (t < 1) requestAnimationFrame(step);
        else done();
      });
    });
  }

  // --- Pointer motion
  let hand = { x: 0, y: 0 };

  function place(x, y) {
    hand = { x, y };
    mouse.style.transform = `translate(${x}px, ${y}px)`;
  }

  async function reach(target, dx = 0.5, dy = 0.55) {
    const frame = app.getBoundingClientRect();
    const box = target.getBoundingClientRect();
    const from = { ...hand };
    const to = { x: box.left - frame.left + box.width * dx, y: box.top - frame.top + box.height * dy };
    const far = Math.hypot(to.x - from.x, to.y - from.y);
    const bow = Math.min(far * 0.08, 24);

    await tween(250 + 115 * Math.log2(1 + far / 40), (t) => {
      const eased = 1 - (1 - t) ** 3.2;
      const bend = Math.sin(eased * Math.PI) * bow;
      place(from.x + (to.x - from.x) * eased, from.y + (to.y - from.y) * eased - bend);
    });

    if (!still) finch.watch(frame.left + to.x, frame.top + to.y);
  }

  async function click(target, dx, dy) {
    await reach(target, dx, dy);
    await tween(120);
    target.classList.add("press");
    await tween(90);
    target.classList.remove("press");
  }

  async function type(text, before = "") {
    for (let i = 1; i <= text.length; i += 1) {
      write(before + text.slice(0, i));
      const typed = text[i - 1];
      await tween(typed === "\n" ? 180 : typed === " " ? 54 : 22 + ((i * 31) % 24));
    }
    return before + text;
  }

  async function pressRun() {
    runKeys.forEach((key) => key.classList.add("down"));
    $(".run").classList.add("press");
    await tween(170);
    runKeys.forEach((key) => key.classList.remove("down"));
    $(".run").classList.remove("press");
  }

  // --- The four scenes
  const SCENE_EST = [5400, 9700, 7200, 5200];

  async function openTable() {
    blank();
    narrate("Click customers in the schema tree to browse rows");
    if (!still) finch.watch(mouse.getBoundingClientRect().left, mouse.getBoundingClientRect().top);
    await tween(480);
    const row = $('[data-table="customers"]');
    await reach(row, 0.55);
    row.classList.add("hot");
    await tween(160);
    showCustomers();
    await tween(1200);

    narrate("Click the country column header to sort ascending");
    const country = $('[data-column="country"]');
    await reach(country, 0.68, 0.35);
    country.classList.add("hot");
    await tween(170);
    showCustomers(
      [...customers].sort((a, b) => a[2].localeCompare(b[2]) || a[0] - b[0]),
      SORTED,
    );
    const colHead = $('[data-column="country"]');
    colHead.classList.add("sorted");
    colHead.firstChild.textContent = "country ↑";
    narrate("Sorted 2,480 rows by country — showing first 100");
    await tween(2200);
  }

  async function runQuery() {
    blank();
    narrate("Writing a join query across customers and orders");
    await reach($(".sql"), 0.55, 0.3);
    const prefix = "SELECT c.name, c.country, count(*) AS orders, sum(o.total) AS spent\nFROM shop.cu";
    await type(prefix);

    narrate("Schema-aware autocomplete suggests shop.customers");
    const names = document.createElement("div");
    names.className = "names";
    names.innerHTML =
      "<div>customers<span>table · 2.5k</span></div>" +
      "<div>coupons<span>table · 1</span></div>" +
      "<div>customer_id<span>int4</span></div>";
    const caret = $(".sql i");
    const sqlBox = $(".sql");
    const caretRect = caret.getBoundingClientRect();
    const sqlRect = sqlBox.getBoundingClientRect();
    names.style.left = `${Math.max(44, Math.min(sqlRect.width - 220, caretRect.left - sqlRect.left - 8))}px`;
    names.style.top = `${caretRect.bottom - sqlRect.top + 6}px`;
    sqlBox.append(names);
    await tween(920);
    names.remove();

    const completed = "SELECT c.name, c.country, count(*) AS orders, sum(o.total) AS spent\nFROM shop.customers";
    await type(QUERY.slice(completed.length), completed);
    narrate("Pressing Ctrl+Enter to run the query");
    await tween(360);
    await pressRun();
    grid(SPENT, top, "Result 1 · 10");
    $(".said").textContent = "10 rows · 8 ms · Auto-commit";
    narrate("10 rows returned in 8 ms");
    await tween(1500);

    narrate("Click Plan to see how the server would run it");
    await click($(".plan-btn"));
    showPlan();
    narrate("The estimated plan, step by step, without running the query again");
    await tween(2600);
  }

  async function changeRow() {
    blank();
    showCustomers();
    narrate("Double-click any cell to edit inline");
    await tween(450);
    const plan = $("tbody tr:nth-child(4)").children[4];
    await reach(plan, 0.5);
    plan.classList.add("cell");
    await tween(240);

    for (const text of ["", "p", "pr", "pro"]) {
      plan.innerHTML = `${text}<i></i>`;
      await tween(text ? 105 : 280);
    }

    await tween(220);
    plan.textContent = "pro";
    plan.className = "changed";
    tools('<span class="apply">Apply (1)</span><span class="revert">Revert</span>', true);
    narrate("Pending edit highlighted — click Apply (1) to review SQL");
    await tween(650);
    await click($(".apply"));

    const veil = document.createElement("div");
    veil.className = "veil";
    veil.innerHTML =
      `<div class="ask">` +
      `<b>Apply 1 change?</b>` +
      `<p>Runs in one transaction. If any statement fails, nothing is changed.</p>` +
      `<pre>${paint(UPDATE)}</pre>` +
      `<div class="ask-actions"><span>Cancel</span><span class="apply">Apply</span></div>` +
      `</div>`;
    app.insertBefore(veil, mouse);
    narrate("Parameterized UPDATE previewed in a single transaction");
    if (still) return;
    await tween(2200);
    await click(veil.querySelector(".apply"));
    veil.remove();
    plan.className = "";
    tools('<span class="hint wide">Double-click a cell to edit</span>', true);

    const toast = document.createElement("div");
    toast.className = "toast";
    toast.innerHTML = `${IC.check}Applied 1 change (1 row updated)`;
    app.append(toast);
    narrate("Applied 1 change safely (1 row updated)");
    if (!still) finch.react("happy");
    await tween(2000);
  }

  async function production() {
    blank("Acme shop (live)");
    editor(2);
    narrate("Connected to Acme shop (live) — red bar & read-only on by default");
    await tween(900);
    narrate("Attempting DELETE FROM shop.customers;");
    await type("DELETE FROM shop.customers;");
    await tween(450);
    await pressRun();
    $(".out").innerHTML =
      `<div class="error">${IC.shield}` +
      `<div><b>Read-only connection blocked DELETE</b>` +
      `Only SELECT, WITH … SELECT, SHOW, and EXPLAIN can run on connections marked read-only.</div></div>`;
    $(".said").textContent = "Blocked · Read-only";
    narrate("Blocked locally before reaching the database");
    if (!still) finch.react("alert");
    await tween(2600);
  }

  const scenes = [openTable, runQuery, changeRow, production];

  // --- Controls & playback loop
  function updatePlaybackUI() {
    playback.hidden = still;
    demoBar.classList.toggle("is-paused", paused || ended);
    if (ended) {
      playback.innerHTML = `${IC.replayBtn}<span>Replay</span>`;
    } else if (paused) {
      playback.innerHTML = `${IC.playBtn}<span>Play</span>`;
    } else {
      playback.innerHTML = `${IC.pauseBtn}<span>Pause</span>`;
    }
    stepCount.textContent = `${currentScene + 1} / ${scenes.length}`;
  }

  async function play(from) {
    const id = (playing += 1);
    paused = false;
    ended = false;

    try {
      for (let i = from; i < scenes.length; i += 1) {
        currentScene = i;
        sceneElapsed = 0;
        sceneDuration = SCENE_EST[i];
        items.forEach((item, n) => {
          item.classList.toggle("on", n === i);
          item.querySelector("button").setAttribute("aria-pressed", String(n === i));
        });
        setProgress(i, still ? 1 : 0);
        updatePlaybackUI();
        if (i > from && !still && Math.random() < 0.65) finch.react("hop");
        await scenes[i]();
        if (id !== playing) return;
        setProgress(i, 1);
        if (still) return;
      }
      if (id === playing) {
        ended = true;
        updatePlaybackUI();
      }
    } catch (reason) {
      if (reason !== STOPPED) throw reason;
    }
  }

  items.forEach((item, i) => item.querySelector("button").addEventListener("click", () => play(i)));
  prevBtn.addEventListener("click", () => play((currentScene - 1 + scenes.length) % scenes.length));
  nextBtn.addEventListener("click", () => play((currentScene + 1) % scenes.length));
  playback.addEventListener("click", () => {
    if (ended) return void play(0);
    paused = !paused;
    updatePlaybackUI();
  });

  // Initial static frame until the finch lands.
  blank();
  write(QUERY, false);
  grid(SPENT, top, "Result 1 · 10");
  $(".said").textContent = "10 rows · 8 ms · Auto-commit";
  mouse.style.display = still ? "none" : "";
  place(app.clientWidth * 0.62, app.clientHeight * 0.58);
  items[0].classList.add("on");
  items[0].querySelector("button").setAttribute("aria-pressed", "true");
  setProgress(0, still ? 1 : 0);
  updatePlaybackUI();

  // The finch arrives as soon as the window enters view, then the story starts.
  new IntersectionObserver(
    async ([entry], observer) => {
      if (!entry.isIntersecting) return;
      observer.disconnect();
      const first = playing;
      await finch.arrive();
      if (playing === first && !still) play(0);
    },
    { threshold: 0.2 },
  ).observe(app);
})();
