// Four short scenes played on a drawing of the app. Everything runs on one clock,
// so pausing stops the typing and the pointer wherever they are.
(() => {
  const app = document.querySelector("#app");
  const items = [...document.querySelectorAll(".scenes li")];
  const playback = document.querySelector("#playback");
  const runKeys = document.querySelectorAll('[data-key="run"]');

  // The same made-up shop as in the real screenshots.
  const FIRST = ["Maya", "Theo", "Priya", "Jonas", "Zoë", "Kenji", "Lucía", "Omar", "Freya", "Mateo", "Aiko", "Noor"];
  const LAST = ["Lindqvist", "Okafor", "Varga", "Sato", "Moreau", "Haddad", "Novak", "Ferreira", "Keller", "Ito"];
  const LAND = ["SE", "NG", "HU", "JP", "FR", "LB", "CZ", "BR", "DE", "ID"];
  const PLAN = ["free", "pro", "pro", "team"];
  const customers = Array.from({ length: 2480 }, (_, n) => {
    const i = n + 1;
    const note = i % 5 ? null : "Prefers email";
    return [i, `${FIRST[(i * 7) % 12]} ${LAST[(i * 3) % 10]}`, LAND[(i * 3) % 10], PLAN[i % 4], `user${i}@example.com`, note];
  });
  const CUSTOMERS = [["id", "int4", "num"], ["name", "text"], ["country", "text"], ["plan", "text"], ["email", "text", "wide"], ["notes", "text", "wide"]];
  const SPENT = [["name", "text"], ["spent", "numeric", "num"]];
  const top = [["Maya Moreau", "1658.75"], ["Kenji Haddad", "1652.50"], ["Aiko Novak", "1646.25"], ["Jonas Ferreira", "1640.00"], ["Maya Keller", "1638.75"], ["Kenji Ito", "1632.50"], ["Aiko Lindqvist", "1626.25"], ["Jonas Okafor", "1620.00"], ["Freya Varga", "1618.75"], ["Kenji Sato", "1612.50"]];

  const OPEN = 'SELECT * FROM "shop"."customers" LIMIT 100';
  const SORTED = 'SELECT * FROM "shop"."customers" ORDER BY "country" LIMIT 100';
  const QUERY = "SELECT c.name, sum(o.total) AS spent\nFROM shop.customers c\nJOIN shop.orders o ON o.customer_id = c.id\nGROUP BY c.id\nORDER BY spent DESC\nLIMIT 10;";
  const UPDATE = "UPDATE \"shop\".\"customers\" SET \"plan\" = CAST($1::text AS text) WHERE \"id\" = CAST($2::text AS integer);\n-- values:\n--  1 = 'pro'\n--  2 = '4'";

  // --- The drawing

  const TABLE = '<svg width="13" height="13" fill="none" stroke="currentColor"><path d="M.5 2.5h12v8H.5zM.5 5h12M.5 7.8h12M4.5 5v5.5"/></svg>';
  const tables = [["coupons", "1"], ["customers", "2.5k"], ["order_items", "10.4k"], ["orders", "10.4k"], ["products", "320"], ["shipments", "5.2k"]];

  app.innerHTML = `
    <div class="title"><img src="/favicon.svg" width="15" height="15" alt="">DBFinch<svg width="82" height="10" fill="none" stroke="currentColor"><path d="M.5 5h9M36.5.5h9v9h-9zM72.5.5l9 9M81.5.5l-9 9"/></svg></div>
    <div class="top"><b class="dot"></b><span class="place"></span><span class="slash">/</span>acme_shop<span class="badge">READ-ONLY</span><span class="server">PostgreSQL 17.12</span></div>
    <div class="tree"><div class="schema">shop<span>6</span></div>${tables.map(([name, rows]) => `<div data-table="${name}">${TABLE}${name}<span>${rows}</span></div>`).join("")}</div>
    <div class="main"><div class="tabs"></div><div class="bar-row"></div><div class="sql"></div><div class="out"></div></div>
    <div class="status"><span class="said"></span><span class="where"></span></div>
    <svg class="mouse" width="17" height="23"><path d="M1.5 1.5v16l4-3.7 2.6 6 2.8-1.2-2.6-5.8h5.4z" fill="#fff" stroke="#111" stroke-width="1.2" stroke-linejoin="round"/></svg>`;

  const $ = (selector) => app.querySelector(selector);
  const mouse = $(".mouse");
  const escape = (text) => text.replace(/&/g, "&amp;").replace(/</g, "&lt;");

  function paint(sql) {
    return sql.replace(/(--.*)|('[^']*')|\b(SELECT|FROM|JOIN|ON|AS|GROUP|BY|ORDER|DESC|LIMIT|UPDATE|SET|WHERE|CAST|DELETE|sum|text|integer)\b|(\b\d+\b)|[&<]/g, (hit, note, string, word, number) =>
      note ? `<span class="c">${escape(hit)}</span>` : string ? `<span class="s">${escape(hit)}</span>` : word ? `<span class="w">${hit}</span>` : number ? `<span class="n">${hit}</span>` : escape(hit));
  }

  function write(sql, caret = true) {
    const box = $(".sql");
    box.innerHTML = paint(sql) + (caret ? "<i></i>" : "");
    const lines = sql.split("\n").length;
    box.dataset.lines = Array.from({ length: lines }, (_, i) => i + 1).join("\n");
  }

  function tabs(...names) {
    $(".tabs").innerHTML = names.map((name, i) => `<div${i === names.length - 1 ? ' class="on"' : ""}><b class="dot"></b>${name === "customers" ? TABLE : ""}${name}</div>`).join("");
  }

  function tools(html) {
    $(".bar-row").innerHTML = `<span class="run">Run</span><span class="run-all">Run all</span>${html}`;
  }

  function cell(value, [, , kind = ""]) {
    return value === null ? `<td class="null ${kind}">NULL</td>` : `<td class="${kind}">${value}</td>`;
  }

  function grid(columns, rows) {
    $(".out").innerHTML = `<table><thead><tr><th></th>${columns.map(([name, type, kind = ""]) => `<th data-column="${name}" class="${kind === "wide" ? "wide" : ""}">${name}<small>${type}</small></th>`).join("")}</tr></thead><tbody>${rows.map((row, i) => `<tr><td>${i + 1}</td>${columns.map((column, c) => cell(row[c], column)).join("")}</tr>`).join("")}</tbody></table>`;
  }

  function editor(lines) {
    $(".sql").style.setProperty("--sql", `${lines * (app.clientWidth < 640 ? 17 : 20) + 18}px`);
  }

  function blank(place = "Acme shop") {
    app.classList.toggle("prod", place !== "Acme shop");
    $(".place").textContent = place;
    $(".where").textContent = `${place} / acme_shop`;
    $(".said").textContent = "Ready";
    $(".out").innerHTML = "";
    app.querySelectorAll(".veil, .toast, .names").forEach((node) => node.remove());
    app.querySelectorAll(".hot").forEach((node) => node.classList.remove("hot"));
    runKeys.forEach((key) => key.classList.remove("down"));
    tabs("query 1");
    tools("");
    editor(6);
    write("");
  }

  function showCustomers(rows = customers, sql = OPEN) {
    tabs("query 1", "customers");
    tools('<span class="hint wide">Double-click a cell to edit</span>');
    editor(1);
    write(sql, false);
    grid(CUSTOMERS, rows.slice(0, 18));
    $(".said").textContent = "100 rows";
  }

  // --- The clock

  const STOPPED = Symbol("stopped");
  const still = finch.still;
  let playing = 0;
  let paused = false;

  function tween(ms, move = () => {}) {
    if (still) return void move(1);
    const id = playing;

    return new Promise((done, stop) => {
      let spent = 0;
      let last;
      requestAnimationFrame(function step(now) {
        if (id !== playing) return stop(STOPPED);
        if (last !== undefined && !paused) spent += Math.min(now - last, 50);
        last = now;
        const t = Math.min(spent / ms, 1);
        move(t);
        if (t < 1) requestAnimationFrame(step);
        else done();
      });
    });
  }

  // --- The hand

  let hand = { x: 0, y: 0 };

  function place(x, y) {
    hand = { x, y };
    mouse.style.transform = `translate(${x}px, ${y}px)`;
  }

  // Quick start, slow finish, slightly curved, and longer for longer distances.
  async function reach(target, dx = 0.5, dy = 0.55) {
    const frame = app.getBoundingClientRect();
    const box = target.getBoundingClientRect();
    const from = { ...hand };
    const to = { x: box.left - frame.left + box.width * dx, y: box.top - frame.top + box.height * dy };
    const far = Math.hypot(to.x - from.x, to.y - from.y);
    const bow = Math.min(far * 0.09, 26);

    await tween(260 + 125 * Math.log2(1 + far / 40), (t) => {
      const eased = 1 - (1 - t) ** 3.2;
      const bend = Math.sin(eased * Math.PI) * bow;
      place(from.x + (to.x - from.x) * eased, from.y + (to.y - from.y) * eased - bend);
    });

    if (!still) finch.watch(frame.left + to.x, frame.top + to.y);
  }

  async function click(target, dx, dy) {
    await reach(target, dx, dy);
    await tween(130);
    target.classList.add("press");
    await tween(90);
    target.classList.remove("press");
  }

  async function type(text, before = "") {
    for (let i = 1; i <= text.length; i += 1) {
      write(before + text.slice(0, i));
      const typed = text[i - 1];
      await tween(typed === "\n" ? 210 : typed === " " ? 62 : 26 + ((i * 37) % 31));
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

  // --- The scenes

  async function openTable() {
    blank();
    if (!still) finch.watch(mouse.getBoundingClientRect().left, mouse.getBoundingClientRect().top);
    await tween(500);
    const row = $('[data-table="customers"]');
    await reach(row, 0.55);
    row.classList.add("hot");
    await tween(170);
    showCustomers();
    await tween(1300);

    const country = $('[data-column="country"]');
    await reach(country, 0.7, 0.35);
    country.classList.add("hot");
    await tween(170);
    showCustomers([...customers].sort((a, b) => a[2].localeCompare(b[2]) || a[0] - b[0]), SORTED);
    $('[data-column="country"]').firstChild.textContent = "country ↑";
    await tween(2200);
  }

  async function runQuery() {
    blank();
    await reach($(".sql"), 0.72, 0.8);
    let sql = await type("SELECT c.name, sum(o.total) AS spent\nFROM shop.cu");

    const names = document.createElement("div");
    names.className = "names";
    names.innerHTML = "<div>customers<span>table</span></div>";
    const caret = $(".sql i");
    names.style.left = `${caret.offsetLeft - 12}px`;
    names.style.top = `${caret.offsetTop + 21}px`;
    $(".sql").append(names);
    await tween(850);

    sql = await type(QUERY.slice("SELECT c.name, sum(o.total) AS spent\nFROM shop.customers".length), QUERY.slice(0, "SELECT c.name, sum(o.total) AS spent\nFROM shop.customers".length));
    await tween(420);
    await pressRun();
    grid(SPENT, top);
    $(".said").textContent = "10 rows";
    await tween(2600);
  }

  async function changeRow() {
    blank();
    showCustomers();
    $(".tree .hot")?.classList.remove("hot");
    await tween(400);
    const plan = $("tbody tr:nth-child(4)").children[4];
    await reach(plan, 0.5);
    plan.classList.add("cell");
    await tween(240);

    for (const text of ["", "p", "pr", "pro"]) {
      plan.innerHTML = `${text}<i></i>`;
      await tween(text ? 105 : 330);
    }

    await tween(250);
    plan.textContent = "pro";
    plan.className = "changed";
    tools('<span class="apply">Apply (1)</span><span class="hint">Revert</span>');
    await tween(650);
    await click($(".apply"));

    const veil = document.createElement("div");
    veil.className = "veil";
    veil.innerHTML = `<div class="ask"><b>Apply 1 change?</b><p>Runs in one transaction. If any statement fails, nothing is changed.</p><pre>${paint(UPDATE)}</pre><div><span>Cancel</span><span class="apply">Apply</span></div></div>`;
    app.insertBefore(veil, mouse);
    if (still) return;
    await tween(2300);
    await click(veil.querySelector(".apply"));
    veil.remove();
    plan.className = "";
    tools('<span class="hint wide">Double-click a cell to edit</span>');

    const toast = document.createElement("div");
    toast.className = "toast";
    toast.textContent = "Applied 1 change (1 row)";
    app.append(toast);
    await tween(1900);
  }

  async function production() {
    blank("Acme shop (live)");
    editor(2);
    await tween(1000);
    await type("DELETE FROM shop.customers;");
    await tween(520);
    await pressRun();
    $(".out").innerHTML = '<div class="error">Read-only connection: DELETE is not allowed. Only SELECT, WITH … SELECT, SHOW and EXPLAIN can run here.</div>';
    await tween(2600);
  }

  const scenes = [openTable, runQuery, changeRow, production];

  // --- Playing them

  let ended = false;

  function label() {
    playback.hidden = still;
    playback.textContent = ended ? "Play again" : paused ? "Play" : "Pause";
  }

  async function play(from) {
    const id = (playing += 1);
    paused = false;
    ended = false;
    label();

    try {
      for (let i = from; i < scenes.length; i += 1) {
        items.forEach((item, n) => {
          item.classList.toggle("on", n === i);
          item.querySelector("button").setAttribute("aria-pressed", n === i);
        });
        await scenes[i]();
        if (still) return;
      }
      if (id === playing) ended = true;
      label();
    } catch (reason) {
      if (reason !== STOPPED) throw reason;
    }
  }

  items.forEach((item, i) => item.addEventListener("click", () => play(i)));
  playback.addEventListener("click", () => {
    if (ended) return void play(0);
    paused = !paused;
    label();
  });

  // Until the finch lands, the window shows a finished query.
  blank();
  write(QUERY);
  grid(SPENT, top);
  $(".said").textContent = "10 rows";
  mouse.style.display = still ? "none" : "";
  place(app.clientWidth * 0.62, app.clientHeight * 0.62);

  // The finch lands first. Then the story starts, once the window is in view.
  new IntersectionObserver(async ([entry], observer) => {
    if (!entry.isIntersecting) return;
    observer.disconnect();
    const first = playing;
    await finch.arrive();
    if (playing === first) play(0);
  }, { threshold: 0.25 }).observe(app);
})();
