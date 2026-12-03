// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

// The metrics page: charts and tables of one run's steps, drawn from the data
// the page carries, with a filter that every chart and table follows. The
// charts are Plotly's, which is loaded from beside the page.
(() => {
  "use strict";
  const D = JSON.parse(document.getElementById("metrics-data").textContent);
  const $ = (id) => document.getElementById(id);
  const css = (name) =>
    getComputedStyle(document.documentElement).getPropertyValue(name).trim();
  const esc = (text) =>
    String(text).replace(/[&<>"']/g, (c) => `&#${c.charCodeAt(0)};`);
  // The first step names of the run have a colour each, whatever is shown.
  const colour = (name) => (name < 8 ? css(`--s${name + 1}`) : css("--muted"));
  const TABS = ["summary", "timeline", "longest", "breakdown", "resources"];
  const BYTES = ["memory", "disk"];

  // A duration as the rest of doris writes it: `0.05 s`, `12.3 s`, `1 m 48 s`.
  function dur(seconds) {
    if (seconds == null) return "-";
    if (seconds < 1) return `${seconds.toFixed(2)} s`;
    if (seconds < 60) return `${seconds.toFixed(1)} s`;
    const s = Math.round(seconds);
    if (s < 3600) return `${Math.floor(s / 60)} m ${s % 60} s`;
    return `${Math.floor(s / 3600)} h ${Math.floor((s % 3600) / 60)} m`;
  }

  function size(bytes) {
    if (bytes == null) return "-";
    let n = bytes;
    let unit = 0;
    while (n >= 1024 && unit < 4) {
      n /= 1024;
      unit += 1;
    }
    return unit === 0 ? `${bytes}B` : `${n.toFixed(1)}${"BKMGT"[unit]}`;
  }

  const amount = (pool, n) => (BYTES.includes(pool) ? size(n) : String(n));
  const held = (s) =>
    Object.entries(s.held)
      .map(([pool, n]) => `${pool}=${amount(pool, n)}`)
      .join(", ");
  // How many CPU threads a step kept busy, on average.
  const cores = (s) => (s.cpu != null && s.t > 0 ? s.cpu / s.t : null);
  const job = (s) => D.jobs[s.j];

  // The time axis is in the unit that suits the run's length.
  const [UNIT, UNIT_NAME] =
    D.wall > 7200 ? [3600, "h"] : D.wall > 300 ? [60, "min"] : [1, "s"];
  const END = Math.max(D.wall, ...D.steps.map((s) => s.e), 0.001);

  // What is shown: the tab, and which steps the filter keeps. It is kept in
  // the address, so a link opens the page as it was.
  const state = { tab: "summary", q: "", names: new Set(), tools: new Set() };
  const tools = [...new Set(D.jobs.map((j) => j.tool))].sort();

  function readAddress() {
    const p = new URLSearchParams(location.hash.slice(1));
    const list = (key) =>
      new Set((p.get(key) || "").split(",").filter(Boolean));
    state.tab = TABS.includes(p.get("tab")) ? p.get("tab") : "summary";
    state.q = p.get("q") || "";
    state.names = list("hide");
    state.tools = list("hidetools");
  }

  function writeAddress() {
    const p = new URLSearchParams();
    if (state.tab !== "summary") p.set("tab", state.tab);
    if (state.q) p.set("q", state.q);
    if (state.names.size) p.set("hide", [...state.names].join(","));
    if (state.tools.size) p.set("hidetools", [...state.tools].join(","));
    const hash = p.toString();
    history.replaceState(
      null,
      "",
      hash ? `#${hash}` : location.pathname + location.search,
    );
  }

  function shown() {
    const q = state.q.toLowerCase();
    return D.steps.filter(
      (s) =>
        !state.names.has(D.names[s.n]) &&
        !state.tools.has(job(s).tool) &&
        (!q || `${job(s).id}: ${D.names[s.n]}`.toLowerCase().includes(q)),
    );
  }

  // The filter: a search of job names, and a box for each step name and tool.
  function drawFilter() {
    const box = (kind, value, label, swatch) =>
      `<label><input type="checkbox" data-kind="${kind}" value="${esc(value)}"` +
      `${state[kind].has(value) ? "" : " checked"}>${swatch}${esc(label)}</label>`;
    const names = D.names
      .map((n, i) =>
        box("names", n, n, `<i style="background: ${colour(i)}"></i>`),
      )
      .join("");
    const toolBoxes =
      tools.length > 1 ? tools.map((t) => box("tools", t, t, "")).join("") : "";
    $("filter").innerHTML =
      `<input type="search" id="filter-q" placeholder="Filter by job or step" value="${esc(state.q)}">` +
      `<span class="group"><b>Steps</b>${names}</span>` +
      (toolBoxes ? `<span class="group"><b>Tools</b>${toolBoxes}</span>` : "") +
      `<span class="muted" id="filter-count"></span>` +
      `<button type="button" id="filter-reset">Reset</button>`;
    $("filter-q").addEventListener("input", (e) => {
      state.q = e.target.value;
      changed();
    });
    $("filter-reset").addEventListener("click", () => {
      state.q = "";
      state.names.clear();
      state.tools.clear();
      drawFilter();
      changed();
    });
    for (const input of $("filter").querySelectorAll("input[type=checkbox]")) {
      input.addEventListener("change", () => {
        const set = state[input.dataset.kind];
        if (input.checked) set.delete(input.value);
        else set.add(input.value);
        changed();
      });
    }
  }

  // Charts.

  const plotly = () => window.Plotly;

  function layout(height, more) {
    const line = css("--line");
    const axis = {
      gridcolor: line,
      linecolor: line,
      zeroline: false,
      automargin: true,
    };
    const base = {
      height,
      margin: { l: 56, r: 12, t: 8, b: 40 },
      paper_bgcolor: "rgba(0,0,0,0)",
      plot_bgcolor: "rgba(0,0,0,0)",
      font: {
        color: css("--muted"),
        size: 12,
        family: "system-ui, sans-serif",
      },
      hoverlabel: {
        bgcolor: css("--bg"),
        bordercolor: line,
        font: { color: css("--fg") },
        align: "left",
      },
      legend: {
        orientation: "h",
        y: 1.02,
        yanchor: "bottom",
        x: 0,
        traceorder: "normal",
      },
      // Keeps the zoom when the filter changes what is drawn.
      uirevision: "keep",
      xaxis: {
        ...axis,
        title: { text: `Time from the start of the run (${UNIT_NAME})` },
        range: [0, END / UNIT],
      },
      yaxis: { ...axis },
    };
    return {
      ...base,
      ...more,
      xaxis: { ...base.xaxis, ...(more.xaxis || {}) },
      yaxis: { ...base.yaxis, ...(more.yaxis || {}) },
    };
  }

  function plot(id, traces, lay) {
    const el = $(id);
    if (!plotly()) {
      el.innerHTML =
        '<p class="message">The charts need <code>assets/plotly.min.js</code>, which was written beside this page and has not been found. The tables do not.</p>';
      return;
    }
    const config = {
      displaylogo: false,
      responsive: true,
      scrollZoom: true,
      modeBarButtonsToRemove: ["lasso2d", "select2d"],
    };
    plotly().react(el, traces, lay, config);
  }

  // A line across a chart at `y`, with what it is.
  function limit(y, text) {
    const muted = css("--muted");
    return {
      shapes: [
        {
          type: "line",
          xref: "paper",
          x0: 0,
          x1: 1,
          y0: y,
          y1: y,
          line: { color: muted, width: 1, dash: "dash" },
        },
      ],
      annotations: [
        {
          xref: "paper",
          x: 0,
          y,
          xanchor: "left",
          yanchor: "bottom",
          text,
          showarrow: false,
          font: { color: muted },
        },
      ],
    };
  }

  // The levels over time of the `groups` of steps, each adding `weigh(step)`
  // while it runs: for each group, a level at every time anything changes.
  function levels(groups, weigh) {
    const times = new Set([0, END]);
    for (const steps of groups) {
      for (const s of steps) {
        times.add(s.s);
        times.add(Math.max(s.e, s.s));
      }
    }
    const x = [...times].sort((a, b) => a - b);
    const at = new Map(x.map((t, i) => [t, i]));
    return {
      x,
      ys: groups.map((steps) => {
        const change = new Array(x.length).fill(0);
        for (const s of steps) {
          change[at.get(s.s)] += weigh(s);
          change[at.get(Math.max(s.e, s.s))] -= weigh(s);
        }
        let level = 0;
        return change.map((c) => (level += c));
      }),
    };
  }

  // How many steps were running over the run, stacked by step name.
  function drawRunning(id, steps, height) {
    const names = D.names
      .map((_, n) => n)
      .filter((n) => steps.some((s) => s.n === n));
    const { x, ys } = levels(
      names.map((n) => steps.filter((s) => s.n === n)),
      () => 1,
    );
    const traces = names.map((n, i) => ({
      type: "scatter",
      mode: "lines",
      name: D.names[n],
      x: x.map((t) => t / UNIT),
      y: ys[i],
      stackgroup: "steps",
      line: { shape: "hv", width: 1.5, color: colour(n) },
      hovertemplate: "%{y}",
    }));
    const peak = Math.max(
      0,
      ...x.map((_, i) => ys.reduce((sum, y) => sum + y[i], 0)),
    );
    // A limit far above what ran would flatten the chart.
    const line =
      D.max_steps <= Math.max(peak, 1) * 4
        ? limit(D.max_steps, `-j ${D.max_steps}`)
        : {};
    plot(
      id,
      traces,
      layout(height, {
        ...line,
        hovermode: "x unified",
        showlegend: height > 240,
        // The summary's chart is short, and the axis says enough.
        ...(height > 240
          ? {}
          : {
              margin: { l: 56, r: 12, t: 8, b: 24 },
              xaxis: { title: { text: "" }, ticksuffix: ` ${UNIT_NAME}` },
            }),
        yaxis: {
          title: { text: "Steps running" },
          fixedrange: true,
          rangemode: "tozero",
        },
      }),
    );
  }

  // Every step as a bar over time. The steps of a name share a band of rows,
  // and a step goes in the first row of its band that is free.
  function drawTimeline(id, steps) {
    const traces = [];
    const ticks = [];
    let row = 0;
    D.names.forEach((name, n) => {
      const mine = steps.filter((s) => s.n === n).sort((a, b) => a.s - b.s);
      if (!mine.length) return;
      const ends = [];
      const rows = mine.map((s) => {
        let r = ends.findIndex((end) => end <= s.s);
        if (r < 0) r = ends.length;
        ends[r] = s.e;
        return row + r;
      });
      ticks.push([row + (ends.length - 1) / 2, name]);
      row += ends.length + 1;
      traces.push({
        type: "bar",
        orientation: "h",
        name,
        base: mine.map((s) => s.s / UNIT),
        x: mine.map((s) => (s.e - s.s) / UNIT),
        y: rows,
        width: 0.8,
        // An outline, so a step too short for a bar of any width is seen.
        marker: { color: colour(n), line: { color: colour(n), width: 1 } },
        customdata: mine.map((s) => D.steps.indexOf(s)),
        hovertext: mine.map(
          (s) =>
            `<b>${esc(job(s).id)}: ${esc(name)}</b><br>${dur(s.t)}, from ${dur(s.s)} to ${dur(s.e)}` +
            (s.w >= 0.05 ? `<br>waited ${dur(s.w)}` : "") +
            (s.cpu != null
              ? `<br>CPU ${dur(s.cpu)}, ${cores(s).toFixed(1)} threads used`
              : "") +
            (s.rss != null ? `<br>memory ${size(s.rss)}` : "") +
            (held(s) ? `<br>held ${esc(held(s))}` : ""),
        ),
        hovertemplate: "%{hovertext}<extra></extra>",
      });
    });
    const rowsHigh = Math.max(row - 1, 1);
    plot(
      id,
      traces,
      layout(Math.min(Math.max(rowsHigh * 16 + 90, 260), 1400), {
        barmode: "overlay",
        hovermode: "closest",
        showlegend: true,
        yaxis: {
          tickvals: ticks.map((t) => t[0]),
          ticktext: ticks.map((t) => t[1]),
          range: [rowsHigh - 0.4, -0.6],
          showgrid: false,
        },
      }),
    );
    const el = $(id);
    if (plotly() && !el.dataset.wired) {
      el.dataset.wired = "1";
      el.on("plotly_click", (e) => {
        const href = job(D.steps[e.points[0].customdata]).href;
        if (href) location.href = href;
      });
    }
  }

  // How much of each pool was held over the run, a chart for each pool.
  function drawPools(id, steps) {
    const pools = D.pools.filter((p) => steps.some((s) => s.held[p.name]));
    $(id).innerHTML = pools
      .map(
        (p, i) =>
          `<h3>Held of pool <code>${esc(p.name)}</code></h3><div id="${id}-${i}"></div>`,
      )
      .join("");
    pools.forEach((p, i) => {
      // Bytes are drawn in GiB, so the axis has numbers a person can read.
      const scale = BYTES.includes(p.name) ? 2 ** 30 : 1;
      const mine = steps.filter((s) => s.held[p.name]);
      const { x, ys } = levels([mine], (s) => s.held[p.name]);
      const peak = Math.max(0, ...ys[0]);
      const line =
        p.size != null && p.size <= Math.max(peak, 1) * 4
          ? limit(p.size / scale, `size ${amount(p.name, p.size)}`)
          : {};
      plot(
        `${id}-${i}`,
        [
          {
            type: "scatter",
            mode: "lines",
            name: p.name,
            x: x.map((t) => t / UNIT),
            y: ys[0].map((n) => n / scale),
            fill: "tozeroy",
            line: { shape: "hv", width: 2, color: colour(0) },
            text: ys[0].map((n) => amount(p.name, n)),
            hovertemplate: "%{text} held<extra></extra>",
          },
        ],
        layout(240, {
          ...line,
          hovermode: "x unified",
          showlegend: false,
          yaxis: {
            title: {
              text: scale > 1 ? `${p.name} held (GiB)` : `${p.name} held`,
            },
            fixedrange: true,
            rangemode: "tozero",
          },
        }),
      );
    });
  }

  // Tables. A column has a heading, what a row shows in it, and what rows
  // are sorted by when its heading is clicked.

  const sorts = {};
  const jobLink = (j) =>
    j.href ? `<a href="${esc(j.href)}">${esc(j.id)}</a>` : esc(j.id);
  const num = (html, over) => ({ cls: over ? "num over" : "num", html });
  const bar = (share, name) => ({
    cls: "bar",
    html: `<i style="width: ${(Math.min(Math.max(share, 0), 1) * 100).toFixed(1)}%; background: ${colour(name)}"></i>`,
  });

  function drawTable(id, cols, rows, opts) {
    const o = { sort: 0, desc: true, limit: 100, fixed: false, ...opts };
    const sort =
      sorts[id] || (sorts[id] = { col: o.sort, desc: o.desc, all: false });
    const key = cols[sort.col].key;
    const ordered = [...rows].sort((a, b) => {
      const [x, y] = [key(a), key(b)];
      const order =
        typeof x === "string"
          ? x.localeCompare(y)
          : (x ?? -Infinity) - (y ?? -Infinity);
      return sort.desc ? -order : order;
    });
    const some = sort.all ? ordered : ordered.slice(0, o.limit);
    const head = cols
      .map((c, i) => {
        const mark =
          i === sort.col && !o.fixed ? (sort.desc ? " ▼" : " ▲") : "";
        const cls = [c.num ? "num" : "", o.fixed ? "" : "sort"]
          .join(" ")
          .trim();
        return `<th class="${cls}" data-col="${i}">${esc(c.head)}${mark}</th>`;
      })
      .join("");
    const body = some
      .map((r) => {
        const cells = cols.map((c) => {
          const cell = c.cell(r);
          return typeof cell === "string"
            ? `<td>${cell}</td>`
            : `<td class="${cell.cls}">${cell.html}</td>`;
        });
        return `<tr>${cells.join("")}</tr>`;
      })
      .join("");
    const rest = ordered.length - some.length;
    const el = $(id);
    el.innerHTML = rows.length
      ? `<div class="scroll"><table><tr>${head}</tr>${body}</table></div>` +
        (rest > 0 && !o.fixed
          ? `<p><button type="button">Show ${rest} more</button></p>`
          : "")
      : '<p class="muted">No step is left by the filter.</p>';
    if (o.fixed) return;
    for (const th of el.querySelectorAll("th")) {
      th.addEventListener("click", () => {
        const col = Number(th.dataset.col);
        sort.desc = sort.col === col ? !sort.desc : true;
        sort.col = col;
        drawTable(id, cols, rows, opts);
      });
    }
    const button = el.querySelector("button");
    if (button) {
      button.addEventListener("click", () => {
        sort.all = true;
        drawTable(id, cols, rows, opts);
      });
    }
  }

  // Single steps: the longest, and what each used.
  function stepColumns(steps, brief) {
    const most = Math.max(...steps.map((s) => s.t), Number.MIN_VALUE);
    const cols = [
      { head: "Job", key: (s) => job(s).id, cell: (s) => jobLink(job(s)) },
      {
        head: "Step",
        key: (s) => D.names[s.n],
        cell: (s) => esc(D.names[s.n]),
      },
      { head: "Time", key: (s) => s.t, cell: (s) => bar(s.t / most, s.n) },
      { head: "Time", num: true, key: (s) => s.t, cell: (s) => num(dur(s.t)) },
    ];
    if (brief) return cols;
    return cols.concat([
      {
        head: "Started",
        num: true,
        key: (s) => s.s,
        cell: (s) => num(dur(s.s)),
      },
      {
        head: "Waited",
        num: true,
        key: (s) => s.w,
        cell: (s) => num(s.w >= 0.05 ? dur(s.w) : "-"),
      },
      {
        head: "CPU",
        num: true,
        key: (s) => s.cpu,
        cell: (s) => num(dur(s.cpu)),
      },
      {
        head: "Threads used",
        num: true,
        key: cores,
        // A thread is over only when another whole one was busy.
        cell: (s) =>
          num(
            cores(s) == null ? "-" : cores(s).toFixed(1),
            s.held.threads && cores(s) - 0.5 > s.held.threads,
          ),
      },
      {
        head: "Threads held",
        num: true,
        key: (s) => s.held.threads,
        cell: (s) => num(s.held.threads ?? "-"),
      },
      {
        head: "Memory used",
        num: true,
        key: (s) => s.rss,
        cell: (s) => num(size(s.rss), s.held.memory && s.rss > s.held.memory),
      },
      {
        head: "Memory held",
        num: true,
        key: (s) => s.held.memory,
        cell: (s) => num(s.held.memory ? size(s.held.memory) : "-"),
      },
      { head: "Held", key: held, cell: (s) => esc(held(s)) || "-" },
    ]);
  }

  // The steps under one name, tool or job, added up.
  function groupTable(id, what, steps, keyOf, show, colourOf, opts) {
    const groups = new Map();
    for (const s of steps) {
      const k = keyOf(s);
      const g = groups.get(k) || {
        k,
        steps: 0,
        t: 0,
        cpu: 0,
        longest: 0,
        rss: 0,
        of: s,
      };
      g.steps += 1;
      g.t += s.t;
      g.cpu += s.cpu || 0;
      g.longest = Math.max(g.longest, s.t);
      g.rss = Math.max(g.rss, s.rss || 0);
      groups.set(k, g);
    }
    const rows = [...groups.values()];
    const most = Math.max(...rows.map((g) => g.t), Number.MIN_VALUE);
    const cols = [
      { head: what, key: (g) => String(g.k), cell: (g) => show(g) },
      {
        head: "Step time",
        key: (g) => g.t,
        cell: (g) => bar(g.t / most, colourOf(g)),
      },
      {
        head: "Step time",
        num: true,
        key: (g) => g.t,
        cell: (g) => num(dur(g.t)),
      },
      {
        head: "Steps run",
        num: true,
        key: (g) => g.steps,
        cell: (g) => num(g.steps),
      },
    ];
    if (!(opts && opts.fixed)) {
      cols.push(
        {
          head: "CPU",
          num: true,
          key: (g) => g.cpu,
          cell: (g) => num(g.cpu ? dur(g.cpu) : "-"),
        },
        {
          head: "Longest step",
          num: true,
          key: (g) => g.longest,
          cell: (g) => num(dur(g.longest)),
        },
        {
          head: "Most memory",
          num: true,
          key: (g) => g.rss,
          cell: (g) => num(g.rss ? size(g.rss) : "-"),
        },
      );
    }
    drawTable(id, cols, rows, { sort: 2, ...opts });
  }

  const byName = (id, steps, opts) =>
    groupTable(
      id,
      "Step",
      steps,
      (s) => s.n,
      (g) => esc(D.names[g.k]),
      (g) => g.k,
      opts,
    );

  // What each tab shows. Only the tab that shows is drawn: a chart can't be
  // sized while it is hidden.
  const draw = {
    summary(steps) {
      drawRunning("sum-running", steps, 140);
      drawTable("sum-longest", stepColumns(steps, true), steps, {
        sort: 3,
        limit: 5,
        fixed: true,
      });
      byName("sum-by-step", steps, { limit: 5, fixed: true });
    },
    timeline(steps) {
      drawTimeline("tl-steps", steps);
      drawRunning("tl-running", steps, 300);
    },
    longest(steps) {
      drawTable("longest-steps", stepColumns(steps, false), steps, { sort: 3 });
    },
    breakdown(steps) {
      byName("by-step", steps);
      $("by-tool-part").hidden = tools.length < 2;
      groupTable(
        "by-tool",
        "Tool",
        steps,
        (s) => job(s).tool,
        (g) => esc(g.k),
        () => 0,
      );
      groupTable(
        "by-job",
        "Job",
        steps,
        (s) => s.j,
        (g) => jobLink(D.jobs[g.k]),
        () => 0,
      );
    },
    resources(steps) {
      drawPools("pool-charts", steps);
      drawTable("use-by-step", stepColumns(steps, false), steps, { sort: 9 });
    },
  };

  function render() {
    const steps = shown();
    $("filter-count").textContent =
      steps.length === D.steps.length
        ? `${D.steps.length} steps`
        : `${steps.length} of ${D.steps.length} steps`;
    draw[state.tab](steps);
  }

  function changed() {
    writeAddress();
    render();
  }

  TABS.forEach((tab, i) => {
    $(`tab${i + 1}`).addEventListener("change", () => {
      state.tab = tab;
      changed();
    });
  });

  function open() {
    readAddress();
    $(`tab${TABS.indexOf(state.tab) + 1}`).checked = true;
    drawFilter();
    render();
  }

  window.addEventListener("hashchange", open);
  // The colours are the page's, which follow the system's light or dark.
  matchMedia("(prefers-color-scheme: dark)").addEventListener("change", open);
  open();
})();
