/* kanshi — single-page live dashboard. No framework, no build step. */
(function () {
  "use strict";

  const $ = (sel) => document.querySelector(sel);

  // Most of a tick's markup is identical to the last one: a stopped container,
  // a meter that did not move. Skipping those writes spares the browser a
  // reparse and relayout every few seconds on a page that may sit open all day.
  function setHTML(el, html) {
    if (el.__html === html) return;
    el.__html = html;
    el.innerHTML = html;
  }
  const KB = 1024;
  function escapeHtml(s) {
    return String(s).replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c]));
  }

  // A browser set to block site data throws on the first touch of
  // localStorage, which would stop the script before it connects. The page
  // works the same without it, only forgetting its settings.
  const store = {
    get(key) { try { return localStorage.getItem(key); } catch (e) { return null; } },
    set(key, value) { try { localStorage.setItem(key, value); } catch (e) { /* not kept */ } },
  };

  // The server's error text is written for people, so it is passed through.
  async function getJSON(url, init) {
    const res = await fetch(url, init);
    if (!res.ok) throw new Error((await res.text()).trim() || "HTTP " + res.status);
    return res.json();
  }

  /* ── formatting ─────────────────────────────────────────────────────── */
  // A value is promoted to the next unit once it would print as 1024, not
  // once it is exactly 1024, and the digits are chosen from the rounded value
  // so 99.96 reads 100 rather than 100.0.
  const ROUNDS_TO_UNIT = KB - 0.5;
  function bytes(n) {
    if (n === null || n === undefined || isNaN(n)) return "—";
    if (n < KB) return n + " B";
    const units = ["KB", "MB", "GB", "TB", "PB"];
    let v = n / KB, i = 0;
    while (v >= ROUNDS_TO_UNIT && i < units.length - 1) { v /= KB; i++; }
    return (v >= 99.5 ? v.toFixed(0) : v >= 9.95 ? v.toFixed(1) : v.toFixed(2)) + " " + units[i];
  }
  function shortRate(n) {
    if (!n || n < KB) return "0";
    const units = ["K", "M", "G"];
    let v = n / KB, i = 0;
    while (v >= ROUNDS_TO_UNIT && i < units.length - 1) { v /= KB; i++; }
    return (v >= 9.95 ? v.toFixed(0) : v.toFixed(1)) + units[i];
  }
  function duration(secs) {
    if (!secs && secs !== 0) return "—";
    const d = Math.floor(secs / 86400), h = Math.floor((secs % 86400) / 3600), m = Math.floor((secs % 3600) / 60);
    if (d) return d + "d " + h + "h";
    if (h) return h + "h " + m + "m";
    return m + "m";
  }
  // The server's clock, as far as the last frames showed it. Times in the
  // timeline and its records are the server's, so measuring them against a
  // browser clock that is a minute off would cut the newest records off or
  // leave a gap before "now".
  let skew = 0;
  function serverNow() { return Date.now() / 1000 + skew; }
  function ago(ts) {
    if (!ts) return "never";
    return duration(Math.max(0, serverNow() - ts)) + " ago";
  }
  function severity(pct, warn, crit) {
    return pct >= (crit || 90) ? "crit" : pct >= (warn || 75) ? "warn" : "ok";
  }
  function severityWord(cls) {
    return cls === "crit" ? "critical" : cls === "warn" ? "high" : "";
  }

  /* ── processor card ─────────────────────────────────────────────────── */
  const coreEls = [];
  // Time spent waiting, as the kernel counts it. Only "full" stalls (nothing
  // got done) say the box is struggling, so only those get a flag. CPU "some"
  // sits at 40–60% on a busy host that is perfectly fine: it stays plain.
  function stall(n) { return n === 0 ? "0%" : (n < 10 ? n.toFixed(1) : n.toFixed(0)) + "%"; }
  function stallPart(name, pct, tip) {
    const cls = severity(pct, 5, 20);
    return '<span class="stall ' + cls + '" title="' + escapeHtml(tip) + '">' + name + " " + stall(pct) + "</span>";
  }
  function waitingRow(p) {
    const parts = [
      '<span title="' + escapeHtml("Some task was waiting for a core " + stall(p.cpu) + " of the time") + '">cpu ' + stall(p.cpu) + "</span>",
      stallPart("disk", p.io_full, "Every task was waiting on the disk " + stall(p.io_full) + " of the time (some: " + stall(p.io) + ")"),
      stallPart("memory", p.mem_full, "Every task was waiting on memory " + stall(p.mem_full) + " of the time (some: " + stall(p.mem) + ")"),
    ];
    return parts.join(" · ");
  }
  function renderCpu(v) {
    const cpu = v.cpu;
    setHTML($("#cpu-hero"), cpu.percent.toFixed(0) + '<span class="hero-unit">%</span>');
    $("#cpu-count").textContent = cpu.count;
    const hot = cpu.temp !== null && cpu.temp !== undefined;
    $("#cpu-meta").textContent = cpu.count + " cores" + (hot ? " · " + cpu.temp + "°C" : "");

    // Windows keeps no load average or pressure figures, so those rows are left
    // out rather than showing zeros that look like a measurement.
    const aux = [
      cpu.load ? ["Load avg", cpu.load.map((n) => n.toFixed(2)).join("  ")] : null,
      cpu.pressure ? ["Waiting", waitingRow(cpu.pressure)] : null,
      ["Net", "↓" + shortRate(v.network.rx) + "  ↑" + shortRate(v.network.tx)],
      ["Disk", "↓" + shortRate(v.diskio.read) + "  ↑" + shortRate(v.diskio.write)],
    ].filter(Boolean);
    setHTML($("#cpu-aux"), aux.map((r) => "<dt>" + r[0] + "</dt><dd>" + r[1] + "</dd>").join(""));

    const host = $("#cores");
    if (coreEls.length !== cpu.cores.length) {
      host.innerHTML = "";
      coreEls.length = 0;
      cpu.cores.forEach(() => {
        const slot = document.createElement("div");
        const fill = document.createElement("span");
        slot.appendChild(fill);
        host.appendChild(slot);
        coreEls.push(fill);
      });
    }
    // One hue for every core: the bar height already encodes the value, so a
    // per-core colour ramp would double-encode it and say nothing new.
    cpu.cores.forEach((pct, i) => { coreEls[i].style.height = Math.max(2, pct) + "%"; });
    host.setAttribute("aria-label", "Per-core utilisation: " + cpu.cores.map((c) => c.toFixed(0) + "%").join(", "));
  }

  /* ── meters ─────────────────────────────────────────────────────────── */
  // Kept across ticks so the fill's width transition has something to animate.
  let meterEls = [];
  function renderMeters(v) {
    const rows = [["RAM", v.memory.percent, bytes(v.memory.used) + " of " + bytes(v.memory.total), 80, 92]];
    if (v.swap.total > 0) rows.push(["Swap", v.swap.percent, bytes(v.swap.used) + " of " + bytes(v.swap.total), 50, 80]);
    v.filesystems.forEach((fs) => { rows.push([fs.label, fs.percent, bytes(fs.free) + " free", 80, 92]); });
    const host = $("#meters");
    if (meterEls.length !== rows.length) {
      host.innerHTML = rows.map(() => '<div class="meter"><div class="meter-head"><span class="meter-name"></span>' +
        '<span class="meter-val"></span></div><div class="meter-track"><div class="meter-fill"></div></div></div>').join("");
      meterEls = Array.from(host.children, (el) => ({ el: el, name: el.querySelector(".meter-name"),
        val: el.querySelector(".meter-val"), fill: el.querySelector(".meter-fill") }));
    }
    rows.forEach((r, i) => {
      const m = meterEls[i], pct = r[1], cls = severity(pct, r[3], r[4]), word = severityWord(cls);
      if (m.el.className !== "meter " + cls) m.el.className = "meter " + cls;
      setText(m.name, r[0]);
      setHTML(m.val, (word ? '<span class="flag">⚠</span>' + word + " · " : "") + "<b>" + pct.toFixed(1) + "%</b> · " + r[2]);
      const width = Math.min(100, pct) + "%";
      if (m.fill.style.width !== width) m.fill.style.width = width;
    });
  }

  /* ── containers ─────────────────────────────────────────────────────── */
  let sortKey = "cpu";
  let lastDocker = null;
  const EMPTY_TEXT = $("#ctr-empty").textContent;
  let hostMem = 0;

  function netTotal(c) { return c.net ? c.net.rx_rate + c.net.tx_rate : -1; }

  /* ── port mappings ──────────────────────────────────────────────────── */
  // A container publishes on the same host that served this page — a Tailscale
  // IP, a LAN name, whatever is in the address bar — so the page's own
  // hostname is what a port link should point at. Hard-coding one would break
  // the moment the dashboard is reached by any other route.
  function hostAddr() {
    const h = location.hostname;
    return h.indexOf(":") >= 0 ? "[" + h + "]" : h; // a bare IPv6 literal needs brackets
  }
  // Docker hands the bind address through verbatim; keep an href to characters
  // an address can actually contain rather than trusting the daemon's string.
  function bindAddr(ip) {
    if (!ip || !/^[0-9a-fA-F.:]+$/.test(ip)) return "";
    return ip.indexOf(":") >= 0 ? "[" + ip + "]" : ip;
  }

  // Past a handful the line stops being glanceable, and the row is one line
  // tall either way — so the overflow is counted rather than wrapped.
  const PORT_LIMIT = 5;

  function proto(p) { return String(p.type || "tcp").replace(/[^a-z]/gi, "").toLowerCase(); }
  // host→internal reads as one token, so the arrow is set tight and muted and
  // the two numbers carry the weight.
  function mapping(pub, priv, suffix) {
    return pub + '<i class="arr">→</i>' + priv + suffix;
  }

  function portLine(c) {
    if (!c.ports || !c.ports.length) return "";
    const published = c.ports.filter((p) => Number(p.public) > 0);
    const internal = c.ports.filter((p) => !Number(p.public));
    const parts = [];

    published.slice(0, PORT_LIMIT).forEach((p) => {
      const pub = Number(p.public), priv = Number(p.private), pr = proto(p);
      const suffix = pr === "tcp" ? "" : '<i class="pr">' + pr + "</i>";
      const label = mapping(pub, priv, suffix);
      // Only a plain TCP publish is something a browser can open; UDP gets the
      // same reading without the dead link.
      if (pr !== "tcp") {
        parts.push('<span title="Host port ' + pub + ' → internal port ' + priv + ', ' + pr +
          ' — not reachable from a browser">' + label + "</span>");
        return;
      }
      // A specific bind address is the authoritative target; a wildcard bind
      // means "wherever you reached this page from".
      const url = "http://" + (bindAddr(p.ip) || hostAddr()) + ":" + pub;
      // The address bar is the page's own input, and a hostname can hold
      // characters that end an attribute, so nothing from it goes in raw.
      const hint = escapeHtml("Open " + url + " — host port " + pub + " → internal port " + priv);
      parts.push('<a href="' + escapeHtml(url) + '" target="_blank" rel="noopener noreferrer" title="' + hint +
        '" aria-label="' + hint + '">' + label + "</a>");
    });
    if (published.length > PORT_LIMIT) {
      parts.push(quiet(published.length - PORT_LIMIT + " more", published.slice(PORT_LIMIT)
        .map((p) => p.public + " → " + p.private).join(", ")));
    }

    if (!published.length) {
      // Nothing published, so the internal ports are all this row has to say.
      internal.slice(0, PORT_LIMIT).forEach((p) => {
        const pr = proto(p), priv = Number(p.private);
        parts.push(quiet(priv + (pr === "tcp" ? "" : '<i class="pr">' + pr + "</i>"),
          "Internal port " + priv + " — exposed inside Docker only, not published to the host"));
      });
      if (internal.length > PORT_LIMIT) parts.push(quiet("+" + (internal.length - PORT_LIMIT), ""));
    } else if (internal.length) {
      // The published ports are what you came here for; the rest fold away so
      // a container like gluetun does not bury them under nine entries.
      parts.push(quiet(internal.length + " internal", "Exposed inside Docker only: " +
        internal.map((p) => p.private + "/" + proto(p)).join(", ")));
    }

    return '<div class="ctr-ports">' + parts.join('<i class="sep">·</i>') + "</div>";
  }

  // Not a link and not meant to compete with one.
  function quiet(label, hint) {
    return '<span class="pq"' + (hint ? ' title="' + escapeHtml(hint) + '"' : "") + ">" + label + "</span>";
  }

  // One row per container, kept across ticks and updated in place. A tick
  // changes a few numbers per row; rewriting the whole table every five
  // seconds would reparse and relayout thirty rows for that.
  const ctrRows = new Map();   // id → { tr, head, bar, cpu, mem, net }

  function ctrRow() {
    const tr = document.createElement("tr");
    tr.innerHTML = '<td><div class="ctr-head"></div><div class="ctr-bar"><i></i></div></td>' +
      '<td class="num"></td><td class="num"></td><td class="num"></td>';
    return { tr: tr, head: tr.querySelector(".ctr-head"), bar: tr.querySelector(".ctr-bar i"),
      cpu: tr.cells[1], mem: tr.cells[2], net: tr.cells[3] };
  }
  function setText(el, text) { if (el.textContent !== text) el.textContent = text; }

  // Small flags in the sub-line, only for what says something: a container
  // that crash-looped overnight looks healthy by morning, and these are the
  // only trace. They come first so a narrow row truncates the status, not them.
  function badge(text, title, bad) {
    return '<span class="badge' + (bad ? " bad" : "") + '" title="' + escapeHtml(title) + '">' + escapeHtml(text) + "</span>";
  }
  function badges(c) {
    const out = [];
    if (c.restarts > 0) {
      out.push(badge("↻ " + c.restarts, c.restarts === 1 ? "restarted once" : "restarted " + c.restarts + " times", false));
    }
    if (c.oom_killed) out.push(badge("out of memory", "Last stopped because it ran out of memory", true));
    if (c.health === "unhealthy" && c.failing > 0) {
      out.push(badge("failing " + c.failing + "×", "The health check has failed " + c.failing + " times in a row", true));
    }
    return out.join("");
  }

  function fillRow(row, c) {
    const running = c.state === "running";
    const bad = c.health === "unhealthy" || (!running && c.state !== "exited");
    const dot = bad ? "bad" : running ? "run" : "stop";
    // Project first in the sub-line: it is the shared prefix, so it belongs
    // where it can be skimmed past rather than eating the name column.
    const sub = [c.project, running ? c.status : c.state + " · " + c.status].filter(Boolean).join(" · ");
    setHTML(row.head, '<div class="name-cell"><i class="dot ' + dot + '"></i><span class="ctr-name">' +
      escapeHtml(c.name) + '</span></div><div class="ctr-sub">' + badges(c) + escapeHtml(sub) + "</div>" + portLine(c));
    // Bar width is capped at one full core so a 300% spike stays readable.
    const width = Math.min(100, c.cpu) + "%";
    if (row.bar.style.width !== width) row.bar.style.width = width;
    // A stats call that failed leaves zeros, which would read as an idle container.
    const live = running && !c.no_stats;
    setText(row.cpu, live ? c.cpu.toFixed(1) + "%" : "—");
    // Docker reports the host's memory as the limit when none is set, so only
    // a smaller one is a real cap worth showing.
    const capped = live && c.mem_limit > 0 && c.mem_limit < hostMem;
    // The line break folds to a space except on a phone, where it stacks.
    setText(row.mem, live ? bytes(c.mem_used) + (capped ? "\n(" + c.mem_percent.toFixed(0) + "%)" : "") : "—");
    const memCls = capped ? "num lim " + severity(c.mem_percent, 80, 92) : "num";
    if (row.mem.className !== memCls) row.mem.className = memCls;
    const memTitle = capped ? "of a " + bytes(c.mem_limit) + " limit" : "";
    if (row.mem.title !== memTitle) row.mem.title = memTitle;
    setText(row.net, !live ? "—" : c.net ? "↓" + shortRate(c.net.rx_rate) + " ↑" + shortRate(c.net.tx_rate) : "shared");
    const cls = running ? "" : "is-stopped";
    if (row.tr.className !== cls) row.tr.className = cls;
    const title = c.full_name || c.name;
    if (row.tr.title !== title) row.tr.title = title;
  }

  function renderContainers(d) {
    lastDocker = d;
    if (!d) return;
    // No daemon at all (a laptop without Docker) is not an error, just
    // nothing to show. A daemon that answered badly is, and the old rows must
    // not stay up looking live.
    const empty = d.unavailable ? EMPTY_TEXT : d.error || "";
    $("#ctr-empty").hidden = !empty;
    $(".sortbar").hidden = !!empty;
    $("#ctr-tbl").hidden = !!empty;
    if (empty) {
      setText($("#ctr-empty"), empty);
      $("#ctr-meta").textContent = d.unavailable ? "not detected" : "error";
      return;
    }
    const list = d.containers.slice();
    const cmp = {
      cpu: (a, b) => b.cpu - a.cpu,
      mem: (a, b) => b.mem_used - a.mem_used,
      net: (a, b) => netTotal(b) - netTotal(a),
      name: (a, b) => a.name.localeCompare(b.name),
    }[sortKey];
    list.sort((a, b) => (a.state !== "running") - (b.state !== "running") || cmp(a, b) || a.name.localeCompare(b.name));

    $("#ctr-meta").textContent = d.running + " running · " + d.total + " total";

    const tbody = $("#ctr-tbl").querySelector("tbody");
    const live = new Set();
    list.forEach((c, i) => {
      let row = ctrRows.get(c.id);
      if (!row) { row = ctrRow(); ctrRows.set(c.id, row); }
      live.add(c.id);
      fillRow(row, c);
      // Only rows that actually changed place are moved.
      if (tbody.children[i] !== row.tr) tbody.insertBefore(row.tr, tbody.children[i] || null);
    });
    ctrRows.forEach((row, id) => {
      if (!live.has(id)) { row.tr.remove(); ctrRows.delete(id); }
    });
  }

  document.querySelectorAll(".sortbar .chip").forEach((chip) => {
    chip.addEventListener("click", () => {
      document.querySelectorAll(".sortbar .chip").forEach((c) => {
        c.classList.toggle("is-on", c === chip);
        c.setAttribute("aria-pressed", c === chip);
      });
      sortKey = chip.dataset.sort;
      renderContainers(lastDocker);
    });
  });

  /* ── storage ────────────────────────────────────────────────────────── */
  // The page only ever has one directory. /api/storage is a one-line summary
  // per root, and each directory is read from /api/storage/dir as it is
  // opened. Subfolders the server has not sized yet come back pending; it
  // walks them in the background, and the live stream says when one is done.
  const svg = $("#treemap");
  const storTbody = $("#stor-tbl").querySelector("tbody");
  let storage = null;     // walk queue status plus one summary per root
  let rootIndex = 0;
  let segs = [];          // path below the root, one directory name per level
  let listing = null;     // the directory on screen
  let items = [];         // its contents as rendered, largest first
  let navToken = 0;       // drops a slow response that a newer click overtook
  let navWant = null;     // the folder still loading, so a refresh goes there too
  let hint = "";          // the status last written to #tm-focus
  let lastDir = null;     // the listing's query and body as last drawn

  // #tm-focus also carries hover text, so it is not a live region itself;
  // only a status worth hearing goes to the hidden one beside it.
  function setHint(text) {
    hint = text;
    $("#tm-focus").textContent = text;
    $("#stor-status").textContent = text;
  }

  // The table starts short and grows on request. The treemap always covers the
  // whole directory, but slivers too thin to see or tap share one tile.
  const PAGE = 15, MORE = 25;
  const TILE_MIN_SHARE = 0.005, TILE_MAX = 40;
  let shown = PAGE;
  let showFiles = store.get("kanshi-files") === "1";

  function plural(n, word) { return n + " " + word + (n === 1 ? "" : "s"); }
  function currentName() {
    return segs.length ? segs[segs.length - 1] : storage.roots[rootIndex].name;
  }

  // Everything in the current directory. Files are either named one by one or
  // collapsed into a single entry, so the parts always add up. Pending folders
  // have no size yet and sort last.
  function viewItems() {
    const l = listing;
    const out = l.dirs.map((d) => ({
      name: d.name, size: d.size, kind: "dir", pending: !!d.pending, prev: d.prev, prevAt: d.prev_at,
    }));
    if (showFiles) {
      let named = 0;
      l.files.forEach((f) => { out.push({ name: f.name, size: f.size, kind: "file" }); named += f.size; });
      const rest = l.file_bytes - named, restCount = l.file_count - l.files.length;
      if (rest > 0 && restCount > 0) out.push({ name: plural(restCount, "smaller file"), size: rest, kind: "rest" });
    } else if (l.file_bytes > 0) {
      out.push({ name: plural(l.file_count, "file"), size: l.file_bytes, kind: "rest", files: true });
    }
    return out.sort((a, b) => (a.pending - b.pending) || (b.size - a.size));
  }

  // Sized items are sorted, so everything below the cut is a suffix of them.
  function tileItems(total) {
    const sized = items.filter((d) => !d.pending);
    const floor = total * TILE_MIN_SHARE;
    let keep = 0;
    while (keep < sized.length && keep < TILE_MAX && sized[keep].size >= floor) keep++;
    if (sized.length - keep <= 1) return sized;
    let folded = 0;
    for (let i = keep; i < sized.length; i++) folded += sized[i].size;
    return sized.slice(0, keep).concat([{
      name: plural(sized.length - keep, "smaller item"), size: folded, kind: "rest", smaller: true,
    }]);
  }

  // What tapping an entry does, shared by the treemap and the table: open a
  // folder, or expand whichever aggregate was tapped.
  function activate(d) {
    if (d.kind === "dir") navigate(rootIndex, segs.concat([d.name]));
    else if (d.files) setShowFiles(true);
    else if (d.smaller) { shown = items.length; renderTable(); $("#stor-tbl").scrollIntoView({ block: "nearest" }); }
  }

  function dirQuery(root, path) {
    return "root=" + root + "&path=" + encodeURIComponent(path.join("/"));
  }

  // A background refresh redraws the same folder: it keeps the hover text and
  // the focused tile or row, which a rebuild would otherwise throw away.
  async function navigate(root, path, keepShown, background) {
    const token = ++navToken;
    navWant = { root: root, path: path, keepShown: keepShown };
    const query = dirQuery(root, path);
    let l, text;
    try {
      const res = await fetch("/api/storage/dir?" + query);
      if (!res.ok) throw new Error("HTTP " + res.status);
      text = await res.text();
      l = JSON.parse(text);
    } catch (err) {
      if (token === navToken) {
        navWant = null;
        setHint("Could not load that folder — try again.");
      }
      return;
    }
    if (token !== navToken) return;
    navWant = null;
    // Nothing changed under the folder on screen: redrawing would only throw
    // away the hover text and the focused tile.
    if (background && lastDir && lastDir.query === query && lastDir.text === text) {
      renderMeta();
      return;
    }
    lastDir = { query: query, text: text };
    if (root !== rootIndex) renderRootBar(root);
    rootIndex = root;
    segs = l.path ? l.path.split("/") : [];
    listing = l;
    if (!keepShown) shown = PAGE;
    drawView(background);
    const next = l.partial
      ? "That folder is gone or can't be opened — showing the closest one that is still there."
      : l.pending
        ? "Sizing " + plural(l.pending, "folder") + " — the map fills in as each one is done."
        : (matchMedia("(pointer: fine)").matches ? "Click" : "Tap") + " a block to drill in.";
    if (!background || next !== hint) setHint(next);
    // The server has just queued those folders. Say so now rather than at the
    // next live frame, which brings the details.
    if (l.pending && storage && !storage.scanning) {
      storage.scanning = true;
      renderScanStatus();
    }
  }

  // Pinned custom paths: bookmarks under a root. The server resolves them the
  // way a walk would, so one can never reach outside the roots.
  const PIN_KEY = "kanshi-pins";
  function loadPins() {
    try {
      const v = JSON.parse(store.get(PIN_KEY));
      return Array.isArray(v) ? v : [];
    } catch (e) { return []; }
  }
  function savePins() { store.set(PIN_KEY, JSON.stringify(pins)); }
  let pins = loadPins();

  // Paths are compared the way the server's filesystem does: Windows ones in
  // either slash direction and any case, since that is how Explorer treats them.
  function sep() { return (storage && storage.sep) || "/"; }
  function windowsPaths() { return sep() === "\\"; }
  // A backslash is an ordinary character in a Linux file name, so it is only
  // treated as a separator on Windows.
  function slashes(p) { return windowsPaths() ? p.replace(/\\/g, "/") : p; }
  function normPath(p) {
    const q = slashes(p).replace(/\/+$/, "");
    return windowsPaths() ? q.toLowerCase() : q;
  }
  function absolutePath(p) {
    return windowsPaths() ? /^[a-z]:[\\/]/i.test(p) || p.indexOf("\\\\") === 0 : p.indexOf("/") === 0;
  }

  // Longest matching root label wins, so "/mnt/data/x" resolves against the
  // "/mnt/data" root rather than the "/" root that also technically contains it.
  function bestRootForPath(path) {
    const target = normPath(path);
    let best = null;
    storage.roots.forEach((r, i) => {
      const label = normPath(r.name);   // "/" becomes "", C:\ becomes "c:"
      if (target !== label && target.indexOf(label + "/") !== 0) return;
      if (!best || label.length > best.label.length) {
        // Segments keep the case they were typed in; the server matches them
        // case-insensitively where the filesystem does.
        const rest = slashes(path).replace(/\/+$/, "").slice(label.length + 1);
        best = { rootIndex: i, label: label, segs: rest.split("/").filter(Boolean) };
      }
    });
    return best;
  }

  function goToPin(pin) {
    const idx = storage.roots.findIndex((r) => r.name === pin.root);
    if (idx >= 0) navigate(idx, pin.segs);
  }

  function removePin(pin) {
    pins = pins.filter((p) => !(p.root === pin.root && p.label === pin.label));
    savePins();
    renderRootBar(rootIndex);
  }

  function flashPinError(msg) { $("#pinform-err").textContent = msg; }

  function submitPin(raw) {
    const path = raw.trim();
    if (!absolutePath(path)) { flashPinError("Use a full path, e.g. " + $("#pinform-input").placeholder); return; }
    const match = bestRootForPath(path);
    if (!match) { flashPinError("No storage root covers that path"); return; }
    const pin = { root: storage.roots[match.rootIndex].name, segs: match.segs, label: path };
    if (!pins.some((p) => p.root === pin.root && p.label === pin.label)) {
      pins.push(pin);
      savePins();
    }
    renderRootBar(rootIndex);
    goToPin(pin);
    hidePinForm();
  }

  function showPinForm() {
    $("#pinform-err").textContent = "";
    $("#pinform").hidden = false;
    $("#pinform-input").value = "";
    $("#pinform-input").focus();
  }
  function hidePinForm() { $("#pinform").hidden = true; }

  $("#pinform").addEventListener("submit", (ev) => {
    ev.preventDefault();
    submitPin($("#pinform-input").value);
  });
  $("#pinform-cancel").addEventListener("click", hidePinForm);

  function renderRootBar(active) {
    const rootChips = storage.roots.map((r, i) =>
      '<button class="chip' + (i === active ? " is-on" : "") + '" data-root="' + i + '" type="button" aria-pressed="' +
      (i === active) + '">' + escapeHtml(r.name) + (r.size == null ? "" : " · " + bytes(r.size)) + "</button>").join("");
    const pinChips = pins.map((p, i) => {
      const label = escapeHtml(p.label);
      return '<span class="chip pin" data-pin="' + i + '">' +
        '<button type="button" class="pin-go" title="' + label + '">' + label + "</button>" +
        '<button type="button" class="pin-x" aria-label="Remove pinned path">×</button></span>';
    }).join("");
    setHTML($("#rootbar"), rootChips + pinChips +
      '<button class="chip pin-add" data-add="1" type="button">+ Add path</button>');
  }

  $("#rootbar").addEventListener("click", (ev) => {
    const b = ev.target.closest("button");
    if (!b) return;
    if (b.dataset.root) { navigate(+b.dataset.root, []); return; }
    if (b.dataset.add) { showPinForm(); return; }
    const pin = pins[+b.parentElement.dataset.pin];
    if (!pin) return;
    if (b.classList.contains("pin-x")) removePin(pin); else goToPin(pin);
  });

  // The crumbs read as the path itself: C:\Users\you on Windows. A root
  // label's own trailing separator is dropped so it is not shown twice, except
  // for "/", which would otherwise vanish.
  function renderCrumbs() {
    let root = storage.roots[rootIndex].name;
    if (segs.length && root.length > 1 && root.slice(-1) === sep()) root = root.slice(0, -1);
    const names = [root].concat(segs);
    setHTML($("#crumbs"), names.map((n, i) => {
      const last = i === names.length - 1;
      return '<button type="button" data-depth="' + i + '"' + (last ? " disabled" : "") + ">" + escapeHtml(n) + "</button>" +
        (last ? "" : '<span class="sep">' + escapeHtml(sep()) + "</span>");
    }).join(""));
  }

  $("#crumbs").addEventListener("click", (ev) => {
    const b = ev.target.closest("button");
    if (b && !b.disabled) navigate(rootIndex, segs.slice(0, +b.dataset.depth));
  });

  function emptyStorage(message) {
    listing = null;
    items = [];
    setHTML($("#rootbar"), "");
    setHTML($("#crumbs"), "");
    svg.textContent = "";
    storTbody.innerHTML = "";
    $("#stor-more").hidden = true;
    setHint(message);
    $("#stor-meta").textContent = "";
  }

  // A folder walked for the first time has no previous size to measure
  // against, so the server omits `progress` rather than shipping a
  // meaningless 0%; the bar then only names what is being walked.
  function renderScanStatus() {
    const bar = $("#scan-progress");
    const st = storage || {};
    bar.hidden = !st.scanning;
    if (st.scanning) {
      const p = st.progress;
      $("#scan-progress-fill").style.width = (p ? Math.min(100, p.percent) : 0) + "%";
      $("#scan-progress-label").textContent = "Sizing " + (st.current || "folders") + "…" +
        (p ? " " + p.percent.toFixed(0) + "% · " + bytes(p.bytes_done) + " of " + bytes(p.bytes_total) : "") +
        (st.queued ? " · " + st.queued + " more queued" : "");
    }
    renderMeta();
  }

  // What a folder grew or shrank by since the measurement before its last,
  // or null when that is not worth a glance: less than 1% of the folder or
  // 100 MB, whichever is more. Without the floor every row would carry a +0 B.
  const GROWTH_MIN = 100 * KB * KB, GROWTH_SHARE = 0.01;
  function growth(size, prev, prevAt) {
    if (prev === undefined || prev === null || !prevAt) return null;
    const d = size - prev;
    if (Math.abs(d) < Math.max(GROWTH_MIN, Math.max(size, prev) * GROWTH_SHARE)) return null;
    return (d > 0 ? "+" : "−") + bytes(Math.abs(d));
  }
  function since(t, withTime) {
    const d = new Date(t * 1000);
    const day = d.toLocaleDateString([], withTime ? { weekday: "short", day: "numeric", month: "short" } : { day: "numeric", month: "short" });
    return "since " + day + (withTime ? " " + d.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" }) : "");
  }
  function growthCell(d) {
    const text = growth(d.size, d.prev, d.prevAt);
    if (!text) return "";
    const when = escapeHtml(since(d.prevAt, true));
    return ' <span class="delta" title="' + when + '">' + text +
      '<span class="visually-hidden"> ' + when + "</span></span>";
  }

  function renderMeta() {
    if (!listing) return;
    const parts = [];
    if (listing.pending) parts.push("sizing " + plural(listing.pending, "folder") + "…");
    else if (listing.sized_at) parts.push("sized " + ago(listing.sized_at));
    const grew = !listing.pending && growth(listing.size, listing.prev, listing.prev_at);
    if (grew) parts.push(grew + " " + since(listing.prev_at, false));
    if (listing.unreadable) parts.push("⚠ " + plural(listing.unreadable, "unreadable dir") + " not counted");
    if (storage && storage.error) parts.push("⚠ " + storage.error);
    $("#stor-meta").textContent = parts.join(" · ");
  }

  function drawTreemap() {
    if (!listing) return;
    const box = svg.parentElement.getBoundingClientRect();
    const width = Math.max(200, Math.round(box.width));
    const height = Math.round(parseFloat(getComputedStyle(svg).height)) || 300;
    svg.setAttribute("height", height);
    const total = listing.size;
    Treemap.render(svg, tileItems(total), {
      width: width, height: height, fmt: bytes,
      onFocus: (d) => {
        const share = total ? (d.size / total * 100).toFixed(1) : "0";
        $("#tm-focus").textContent = d.name + " — " + bytes(d.size) + " (" + share + "% of " + currentName() + ")";
      },
      onSelect: activate,
    });
  }

  // The table twin: every value in the map is reachable without colour or
  // hover, and past the first page, without the treemap folding it away.
  function renderTable() {
    const total = listing.size;
    const count = Math.min(shown, items.length);
    let html = "";
    for (let i = 0; i < count; i++) {
      const d = items[i];
      const share = total ? (d.size / total * 100) : 0;
      const tappable = d.kind === "dir" || d.files;
      const glyph = d.kind === "dir" ? "▸" : d.kind === "file" ? "·" : "⋯";
      html += "<tr" + (tappable ? ' class="tap" tabindex="0" data-i="' + i + '"' : "") + ">" +
        '<td><div class="name-cell"><span class="g" aria-hidden="true">' + glyph + "</span><span>" +
        escapeHtml(d.name) + "</span></div></td>" +
        (d.pending
          ? '<td class="num muted">sizing…</td><td class="num muted">—</td></tr>'
          : '<td class="num">' + bytes(d.size) + growthCell(d) + "</td>" +
            '<td class="num">' + share.toFixed(1) + "%</td></tr>");
    }
    storTbody.innerHTML = html || '<tr><td colspan="3" class="muted">Empty</td></tr>';

    const left = items.length - count;
    $("#stor-more").hidden = items.length <= PAGE;
    $("#stor-more-btn").hidden = left <= 0;
    $("#stor-more-btn").textContent = "Show " + Math.min(MORE, left) + " more";
    $("#stor-all-btn").hidden = left <= MORE;
    $("#stor-all-btn").textContent = "Show all " + items.length;
    $("#stor-less-btn").hidden = left > 0;
    $("#stor-count").textContent = count + " of " + items.length;
  }

  storTbody.addEventListener("click", (ev) => {
    const tr = ev.target.closest("tr.tap");
    if (tr) activate(items[+tr.dataset.i]);
  });
  storTbody.addEventListener("keydown", (ev) => {
    const tr = ev.target.closest("tr.tap");
    if (!tr || (ev.key !== "Enter" && ev.key !== " ")) return;
    ev.preventDefault();
    activate(items[+tr.dataset.i]);
  });
  $("#stor-more-btn").addEventListener("click", () => { shown += MORE; renderTable(); });
  $("#stor-all-btn").addEventListener("click", () => { shown = items.length; renderTable(); });
  $("#stor-less-btn").addEventListener("click", () => {
    shown = PAGE;
    renderTable();
    $("#stor-tbl").scrollIntoView({ block: "nearest" });
  });

  function renderFilesToggle() {
    const chip = $("#show-files");
    chip.classList.toggle("is-on", showFiles);
    chip.setAttribute("aria-pressed", String(showFiles));
  }
  function setShowFiles(on) {
    showFiles = on;
    store.set("kanshi-files", on ? "1" : "0");
    renderFilesToggle();
    if (listing) drawView();
  }
  $("#show-files").addEventListener("click", () => setShowFiles(!showFiles));
  renderFilesToggle();

  function drawView(background) {
    const a = document.activeElement;
    const inMap = svg.contains(a), inTable = storTbody.contains(a), inCrumbs = $("#crumbs").contains(a);
    const was = background && a && a.dataset && a.dataset.i !== undefined && (inMap || inTable)
      ? (inMap ? svg.__tm.items : items)[+a.dataset.i] : null;
    items = viewItems();
    renderCrumbs();
    drawTreemap();
    renderTable();
    renderMeta();
    if (was) {
      const list = inMap ? svg.__tm.items : items;
      const i = list.findIndex((d) => d.name === was.name && d.kind === was.kind);
      const el = i >= 0 && (inMap ? svg : storTbody).querySelector('[data-i="' + i + '"]');
      if (el) el.focus({ preventScroll: true });
    } else if (!background && (inMap || inTable || inCrumbs)) {
      // The element that had focus was just replaced; land on the new folder's
      // first entry in the same widget rather than on <body>.
      const first = (inTable ? storTbody.querySelector("tr.tap") : null) || svg.querySelector(".tile");
      if (first) first.focus({ preventScroll: true });
    }
  }

  let storageFailed = false;
  // One load at a time. A frame that shows a new walk stamp while the page's
  // own load is still out would only send the same two requests again; the
  // next frame compares against what that load brings and asks if it was not
  // enough.
  let storageLoad = null;
  function loadStorage() {
    if (!storageLoad) storageLoad = readStorage().finally(() => { storageLoad = null; });
    return storageLoad;
  }
  async function readStorage() {
    reloadAt = Date.now();
    let snap;
    try { snap = await getJSON("/api/storage"); } catch (err) {
      const msg = "Could not load the storage map: " + err.message;
      if (storage) setHint(msg);
      else { storageFailed = true; emptyStorage(msg + ". Trying again with the next update."); }
      return;
    }
    storage = snap;
    synced = { at: snap.updated_at, error: snap.error || null };
    $("#pinform-input").placeholder = windowsPaths() ? "C:\\Users\\you\\Downloads" : "/mnt/data/media/movies";
    renderScanStatus();
    if (!snap.roots || !snap.roots.length) {
      emptyStorage("No storage roots found.");
      return;
    }
    if (rootIndex >= snap.roots.length) { rootIndex = 0; segs = []; }
    renderRootBar(rootIndex);
    // Hidden since the request went out: listing now would queue walks for
    // nobody. Coming back to the tab loads it like a fresh page.
    if (document.hidden) return;
    // Re-read the folder on screen, or the one a click is still opening, so a
    // walk finishing in the background neither kicks the user back to the root
    // nor overtakes their click with the folder they just left.
    const w = navWant && navWant.root < snap.roots.length ? navWant : { root: rootIndex, path: segs, keepShown: true };
    await navigate(w.root, w.path, w.keepShown, w !== navWant);
  }

  // Every live frame carries the walk queue's status, so the progress bar
  // moves without any polling, and the folder on screen is only re-read once
  // a walk completes. A queue finishes walks back to back, so those re-reads
  // are held to one per RELOAD_GAP.
  const RELOAD_GAP = 2000;
  let synced = null;      // the walk stamp and error the listing on screen was read at
  let reloadAt = 0, reloadTimer = null;
  function reloadStorage() {
    if (reloadTimer) return;
    reloadTimer = setTimeout(() => { reloadTimer = null; loadStorage(); },
      Math.max(0, reloadAt + RELOAD_GAP - Date.now()));
  }

  function onScanStatus(st) {
    if (!storage) {   // the first load is still in flight and will carry this, or it failed
      if (storageFailed) { storageFailed = false; loadStorage(); }
      return;
    }
    const finished = st.updated_at !== synced.at || (st.error || null) !== synced.error;
    ["scanning", "current", "queued", "progress", "error"].forEach((k) => { storage[k] = st[k]; });
    renderScanStatus();
    if (finished) reloadStorage();
  }

  // Re-walks the subfolders of the folder on screen. The walks run in the
  // background; the live stream carries them from there.
  $("#rescan").addEventListener("click", async () => {
    try {
      onScanStatus(await getJSON("/api/storage/rescan?" + dirQuery(rootIndex, segs),
        { method: "POST", headers: { "X-Kanshi": "1" } }));
    } catch (err) {
      setHint("Could not measure these folders again: " + err.message);
    }
  });

  let resizeTimer;
  new ResizeObserver(() => {
    clearTimeout(resizeTimer);
    resizeTimer = setTimeout(drawTreemap, 120);
  }).observe(svg.parentElement);

  // Every card the timeline scopes renders from one frame, whether it came
  // off the live stream or out of the history.
  function renderFrame(f, stamp) {
    if (f.vitals) {
      hostMem = f.vitals.memory.total;
      renderCpu(f.vitals);
      renderMeters(f.vitals);
      $("#uptime").textContent = "up " + duration(f.vitals.uptime);
      $("#foot-meta").textContent = (appVersion ? "kanshi " + appVersion + " · " : "") + stamp;
    }
    if (f.docker) renderContainers(f.docker);
  }

  /* ── history timeline ───────────────────────────────────────────────── */
  // Only shown while the server keeps history. The chart is CPU and RAM over the chosen
  // range; picking a moment on it re-renders the processor, memory and
  // container cards from that record. The storage map has no history and
  // stays live.
  const tlSvg = $("#tl-chart");
  // The left gutter holds the % ticks, clear of the lines: the newest data is
  // at the right edge, where ticks would sit on top of it.
  const TL_H = 84, TL_TOP = 6, TL_BOTTOM = 2, TL_LEFT = 34;
  const tl = {
    range: 3600, from: 0, to: 0, w: 0,   // w is the whole chart, gutter included
    interval: 30, step: 30,   // seconds between points: records, or buckets when zoomed out
    points: [],               // [t, cpu%, mem%], oldest first
    at: null,                 // the record on screen, or null when live
  };
  let lastLive = null, lastLiveStamp = "", tlToken = 0, tlLoad = 0, tlSkew = 0;

  function clock(t, withDate) {
    const d = new Date(t * 1000);
    const time = d.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit", second: "2-digit" });
    if (!withDate) return time;
    return d.toLocaleDateString([], { weekday: "short", day: "numeric", month: "short" }) + ", " + time;
  }
  function rangeLabel() {
    const chip = $("#tl-range").querySelector(".is-on");
    return chip ? chip.textContent + " ago" : "";
  }

  // Resolves to whether the server answered. Only the newest load draws, so
  // quick range clicks cannot leave a different range on screen than the chip.
  async function loadTimeline() {
    const token = ++tlLoad;
    tlSkew = skew;
    const to = Math.floor(serverNow()), from = to - tl.range;
    // About one point per pixel: finer than that is invisible.
    const n = Math.max(60, Math.min(1000, Math.round(tlSvg.getBoundingClientRect().width) || 600));
    let h;
    try { h = await getJSON("/api/history?from=" + from + "&to=" + to + "&n=" + n); } catch (e) { return false; }
    if (token !== tlLoad) return true;
    $("#timeline").hidden = !h.enabled;
    if (!h.enabled) {
      // Turned off while looking back: there is nothing left to look at.
      if (tl.at !== null) goLive();
      return true;
    }
    tl.from = from; tl.to = to;
    tl.points = h.points;
    tl.interval = h.interval;
    tl.step = Math.max(h.interval, tl.range / n);
    // A range is offered once the one before it no longer shows everything
    // there is; until then it would only add empty space.
    let shorter = 0;
    $("#tl-range").querySelectorAll(".chip").forEach((c) => {
      c.hidden = shorter >= 3600 && shorter > h.last - h.first && !c.classList.contains("is-on");
      shorter = +c.dataset.range;
    });
    $("#tl-from").textContent = rangeLabel();
    drawTimeline();
    return true;
  }

  function tx(t) { return TL_LEFT + (t - tl.from) / (tl.to - tl.from) * (tl.w - TL_LEFT); }
  function ty(pct) { return TL_TOP + (1 - Math.min(100, Math.max(0, pct)) / 100) * (TL_H - TL_TOP - TL_BOTTOM); }

  // A gap longer than a couple of steps is time nothing was recorded (kanshi
  // was not running), so the line breaks there rather than bridging it.
  function linePath(k) {
    let d = "", prev = null;
    tl.points.forEach((p) => {
      const x = tx(p[0]).toFixed(1), y = ty(p[k]).toFixed(1);
      d += (prev === null || p[0] - prev > tl.step * 2.5 ? "M" + x + " " + y + "h0.01" : "L" + x + " " + y);
      prev = p[0];
    });
    return d;
  }

  function drawTimeline() {
    tl.w = Math.max(100, Math.round(tlSvg.getBoundingClientRect().width));
    tlSvg.setAttribute("height", TL_H);
    hovered = -1;
    const grid = [100, 50, 0].map((v) => {
      const y = ty(v).toFixed(1);
      return '<line class="' + (v ? "grid" : "base") + '" x1="' + TL_LEFT + '" x2="' + tl.w + '" y1="' + y + '" y2="' + y + '"/>' +
        '<text class="tick" x="' + (TL_LEFT - 6) + '" y="' + (+y + 3.5) + '" text-anchor="end">' + v + "%</text>";
    }).join("");
    tlSvg.innerHTML = grid +
      '<path class="line mem" d="' + linePath(2) + '"/>' +
      '<path class="line cpu" d="' + linePath(1) + '"/>' +
      '<line class="pick" y1="0" y2="' + TL_H + '" visibility="hidden"/>' +
      '<g class="hover" visibility="hidden"><line class="hair" y1="0" y2="' + TL_H + '"/>' +
      '<circle class="dot-mem" r="4"/><circle class="dot-cpu" r="4"/></g>';
    if (!tl.points.length) {
      tlSvg.insertAdjacentHTML("beforeend", '<text class="tick" x="' + (TL_LEFT + tl.w) / 2 + '" y="' + TL_H / 2 +
        '" text-anchor="middle">Nothing recorded in this range yet</text>');
    }
    drawPick();
  }

  function drawPick() {
    const line = tlSvg.querySelector(".pick");
    if (!line) return;
    const show = tl.at !== null && tl.at >= tl.from && tl.at <= tl.to;
    line.setAttribute("visibility", show ? "visible" : "hidden");
    if (show) { const x = tx(tl.at).toFixed(1); line.setAttribute("x1", x); line.setAttribute("x2", x); }
  }

  // The crosshair finds the time: whichever point is nearest the pointer.
  function nearestPoint(clientX) {
    const pts = tl.points;
    if (!pts.length) return -1;
    const x = clientX - tlSvg.getBoundingClientRect().left;
    const t = tl.from + (x - TL_LEFT) / (tl.w - TL_LEFT) * (tl.to - tl.from);
    let lo = 0, hi = pts.length - 1;
    while (lo < hi) { const mid = (lo + hi) >> 1; if (pts[mid][0] < t) lo = mid + 1; else hi = mid; }
    return lo > 0 && t - pts[lo - 1][0] < pts[lo][0] - t ? lo - 1 : lo;
  }

  function tipRow(cls, value, name) {
    const row = document.createElement("div");
    const key = document.createElement("i");
    key.className = "key " + cls;
    const b = document.createElement("b");
    b.textContent = value.toFixed(1) + "%";
    row.append(key, b, " " + name);
    return row;
  }

  let hovered = -1;
  function showHover(i) {
    hovered = i;
    const g = tlSvg.querySelector(".hover"), tip = $("#tl-tip");
    if (i < 0) { g.setAttribute("visibility", "hidden"); tip.hidden = true; return; }
    const p = tl.points[i], x = tx(p[0]);
    g.setAttribute("visibility", "visible");
    g.querySelector(".hair").setAttribute("x1", x);
    g.querySelector(".hair").setAttribute("x2", x);
    g.querySelector(".dot-cpu").setAttribute("cx", x);
    g.querySelector(".dot-cpu").setAttribute("cy", ty(p[1]));
    g.querySelector(".dot-mem").setAttribute("cx", x);
    g.querySelector(".dot-mem").setAttribute("cy", ty(p[2]));

    const head = document.createElement("div");
    head.className = "t";
    // Zoomed out, each point is the peak of a stretch of records.
    head.textContent = clock(p[0], tl.range > 86400) + (tl.step > tl.interval * 1.5 ? " · peak" : "");
    tip.replaceChildren(head, tipRow("key-cpu", p[1], "CPU"), tipRow("key-mem", p[2], "RAM"));
    tip.hidden = false;
    const w = tip.offsetWidth;
    tip.style.left = (x < (TL_LEFT + tl.w) / 2 ? Math.min(x + 12, tl.w - w) : Math.max(0, x - 12 - w)) + "px";
  }

  tlSvg.addEventListener("pointermove", (ev) => showHover(nearestPoint(ev.clientX)));
  tlSvg.addEventListener("pointerleave", () => showHover(-1));
  tlSvg.addEventListener("click", (ev) => {
    // What the readout shows is what opens: a click comes rounded to a pixel,
    // and that can be ten minutes away.
    const i = hovered >= 0 && hovered < tl.points.length ? hovered : nearestPoint(ev.clientX);
    if (i >= 0) pick(tl.points[i][0], 0);
    // An SVG is not focused by a click, and the arrow keys step from here.
    tlSvg.focus({ preventScroll: true });
    // A finger has no hover to leave, so the readout would stay stuck on.
    if (ev.pointerType && ev.pointerType !== "mouse") showHover(-1);
  });
  tlSvg.addEventListener("keydown", (ev) => {
    if (ev.key === "ArrowLeft") step(-1);
    else if (ev.key === "ArrowRight") step(1);
    else if (ev.key === "Escape" || ev.key === "End") goLive();
    else return;
    ev.preventDefault();
  });

  // dir 0 is the record nearest t, -1 the one before it, 1 the one after.
  async function pick(t, dir) {
    const token = ++tlToken;
    let r;
    try {
      const res = await fetch("/api/history/at?t=" + t + "&dir=" + dir);
      if (res.status === 404) {
        // Stepping forward past the newest record is where live begins.
        if (token === tlToken && dir > 0) goLive();
        return;
      }
      if (!res.ok) throw new Error("HTTP " + res.status);
      r = await res.json();
    } catch (e) {
      if (token === tlToken) $("#tl-status").textContent = "Could not load that moment. Try again.";
      return;
    }
    if (token !== tlToken) return;
    tl.at = r.t;
    document.body.classList.add("is-history");
    renderFrame(r.frame, "recorded " + clock(r.t, true));
    renderTimelineStatus();
    drawPick();
  }

  function step(dir) {
    if (tl.at !== null) pick(tl.at, dir);
    else if (dir < 0) pick(Math.floor(serverNow()) + 1, -1);   // the newest record
  }

  function goLive() {
    tlToken++;
    tl.at = null;
    document.body.classList.remove("is-history");
    if (lastLive) renderFrame(lastLive, lastLiveStamp);
    renderTimelineStatus();
    drawPick();
  }

  function renderTimelineStatus() {
    const live = tl.at === null;
    $("#tl-status").textContent = live
      ? "Live. " + (matchMedia("(pointer: fine)").matches ? "Click" : "Tap") + " the chart to see an earlier moment."
      : "Showing " + clock(tl.at, true) + ", " + ago(tl.at) + ". The storage map stays live.";
    $("#tl-live").hidden = live;
    $("#tl-next").disabled = live;
  }

  $("#tl-prev").addEventListener("click", () => step(-1));
  $("#tl-next").addEventListener("click", () => step(1));
  $("#tl-live").addEventListener("click", goLive);
  $("#tl-range").addEventListener("click", (ev) => {
    const chip = ev.target.closest(".chip");
    if (!chip) return;
    $("#tl-range").querySelectorAll(".chip").forEach((c) => {
      c.classList.toggle("is-on", c === chip);
      c.setAttribute("aria-pressed", c === chip);
    });
    tl.range = +chip.dataset.range;
    loadTimeline();
  });

  let tlResize;
  new ResizeObserver(() => {
    clearTimeout(tlResize);
    tlResize = setTimeout(() => { if (!$("#timeline").hidden) drawTimeline(); }, 120);
  }).observe($("#tl-wrap"));

  // The chart moves on as records arrive. Nothing to fetch in a hidden tab.
  setInterval(() => {
    if (!document.hidden && !$("#timeline").hidden) loadTimeline();
  }, 30000);
  renderTimelineStatus();

  /* ── live stream ────────────────────────────────────────────────────── */
  let source = null, retry = 1000, retryTimer = null, skewSeen = false;
  // A connection can die without onerror (a NAT drops it, a phone wakes from
  // sleep), leaving the page frozen on its last frame. Missing three ticks in
  // a row counts as dead.
  let pollMs = 5000, staleTimer = null;
  function armStale() {
    clearTimeout(staleTimer);
    staleTimer = setTimeout(async () => {
      setConn("down", "stale");
      await loadConfig();   // or somebody made the updates come further apart
      connect();
    }, Math.max(pollMs * 3, 6000));
  }
  function setConn(state, text) {
    const el = $("#conn");
    el.className = "conn " + state;
    el.querySelector("span").textContent = text;
    document.body.classList.toggle("is-stale", state !== "live");
  }

  function disconnect() {
    clearTimeout(retryTimer);
    clearTimeout(staleTimer);
    if (source) { source.close(); source = null; }
  }

  function connect() {
    disconnect();
    if (document.hidden) return;
    source = new EventSource("/api/stream");
    armStale();
    skewSeen = false;
    // Open is not live: a server that went idle sends only a greeting until
    // its first sample, a second or more later, and the page still shows
    // whatever it had. The badge and the backoff wait for a frame.
    source.onmessage = (ev) => {
      armStale();
      let payload;
      try { payload = JSON.parse(ev.data); } catch (e) { return; }
      retry = 1000;
      setConn("live", "live");
      if (payload.vitals || payload.docker) {
        lastLive = payload;
        // The frame says when it was sampled; a replayed one is older than
        // the moment it arrived.
        const ts = payload.vitals ? payload.vitals.ts : serverNow();
        if (payload.vitals) {
          // A replay only ever makes the estimate too low, so the highest one
          // since this stream opened is the closest.
          const est = ts - Date.now() / 1000;
          skew = skewSeen ? Math.max(skew, est) : est;
          skewSeen = true;
          if (!$("#timeline").hidden && Math.abs(skew - tlSkew) > 5) loadTimeline();
        }
        lastLiveStamp = "updated " + new Date(ts * 1000).toLocaleTimeString();
        // Looking back holds the page on the picked moment; the stream keeps
        // running underneath so going back to live is instant.
        if (tl.at === null) renderFrame(payload, lastLiveStamp);
      }
      if (payload.storage) onScanStatus(payload.storage);
    };
    source.onerror = () => {
      setConn("down", "reconnecting");
      disconnect();
      retryTimer = setTimeout(connect, retry);
      retry = Math.min(retry * 2, 15000);   // back off instead of hammering
    };
  }

  // A background tab drops its stream, so once nobody is looking the server's
  // poller goes idle and stops touching /proc and the Docker socket entirely.
  // A phone suspends the page on lock anyway; either way, reconnect and
  // refresh the moment it is visible again.
  // Handled once per change of state, however many times the event arrives.
  let tabVisible = !document.hidden;
  document.addEventListener("visibilitychange", () => {
    if (document.hidden !== tabVisible) return;
    tabVisible = !document.hidden;
    if (!tabVisible) { disconnect(); setConn("down", "paused"); return; }
    setConn("down", "connecting");
    connect();
    loadPage();
  });

  /* ── settings ───────────────────────────────────────────────────────── */
  // Everything that can be changed while kanshi runs. The server decides
  // whether this page may, by where it was opened from; the dialog shows what
  // it was told.
  let appVersion = "", settings = null;
  let keepDays = 30;   // what turning history back on goes back to
  const KIND = { local: "This computer", lan: "Local network", tailscale: "Tailscale", custom: "Address", other: "Other" };
  const dlg = $("#set-dlg");
  const box = (name) => $("#set-access").querySelector('input[name="' + name + '"]');
  // Shown inside somebody else's page, a click on Save may be one they steered
  // here, so that takes a tab of its own.
  const framed = window.top !== window.self;

  function renderAccessLine() {
    const others = settings.access.links.filter((l) => l.kind !== "local");
    $("#access-line").textContent = others.length
      ? "Also reachable at " + others.map((l) => l.url.replace(/^http:\/\//, "") + " (" + (KIND[l.kind] || l.kind) + ")").join(" · ")
      : "Only reachable from this computer.";
  }

  // The usual values, and the current one if it is something else.
  function fillSelect(id, usual, current, label) {
    const values = usual.indexOf(current) >= 0 ? usual : usual.concat([current]).sort((a, b) => a - b);
    $(id).innerHTML = values.map((v) =>
      '<option value="' + v + '"' + (v === current ? " selected" : "") + ">" + escapeHtml(label(v)) + "</option>").join("");
  }

  const modeTokens = () => (settings.access.mode || "local").split(",");
  // Explicit addresses have no checkbox; they are kept as they are.
  const extraAddresses = () => modeTokens().filter((t) => ["local", "lan", "tailscale", "all"].indexOf(t) < 0);

  function renderSettings() {
    const st = settings, editable = st.editable && !framed;
    $("#set-reason").textContent = framed ? "Open kanshi in its own tab to change these."
      : !st.editable ? st.reason
      : !st.saves ? "Kanshi has no folder to save to here, so what you change lasts until it restarts." : "";
    ["access", "history", "storage", "live"].forEach((n) => { $("#set-" + n).disabled = !editable; });
    $("#set-save").hidden = !editable;

    const tokens = modeTokens(), all = tokens.indexOf("all") >= 0, extra = extraAddresses();
    box("all").checked = all;
    box("lan").checked = all || tokens.indexOf("lan") >= 0;
    box("tailscale").checked = all || tokens.indexOf("tailscale") >= 0;
    syncAccessBoxes();
    $("#set-access").disabled = !editable || !st.access.editable;
    $("#access-reason").textContent = editable && !st.access.editable ? st.access.reason : "";
    $("#access-extra").hidden = !extra.length;
    $("#access-extra").textContent = extra.length ? "Also listening on " + extra.join(", ") + "." : "";
    $("#access-links").innerHTML = st.access.links.map((l) =>
      '<li><span class="k">' + escapeHtml(KIND[l.kind] || l.kind) + '</span><a href="' + escapeHtml(l.url) +
      '" target="_blank" rel="noopener">' + escapeHtml(l.url) + "</a></li>").join("");

    $("#set-hist-on").checked = st.history_days > 0;
    keepDays = st.history_days || keepDays;
    fillSelect("#set-hist-days", [7, 30, 90, 365], keepDays, (d) => d === 365 ? "year" : plural(d, "day"));
    $("#set-hist-days").disabled = !st.history_days;
    $("#set-refresh").checked = st.storage_refresh;
    fillSelect("#set-cpu", [5, 10, 20, 50, 100], st.storage_cpu, (v) => v === 100 ? "one whole core" : v + "% of a core");
    $("#set-exclude").value = st.storage_exclude.join("\n");
    fillSelect("#set-poll", [1, 2, 5, 10, 30, 60], st.poll_interval, (v) => v === 60 ? "minute" : plural(v, "second"));
    if (st.history_error) $("#set-err").textContent = "History is not being kept: " + st.history_error;
  }

  // "Every network" already includes the other two, so they are shown ticked
  // and locked while it is on.
  function syncAccessBoxes() {
    const all = box("all").checked;
    ["lan", "tailscale"].forEach((n) => {
      box(n).disabled = all;
      if (all) box(n).checked = true;
    });
  }
  box("all").addEventListener("change", () => {
    if (!box("all").checked) { box("lan").checked = false; box("tailscale").checked = false; }
    syncAccessBoxes();
  });
  $("#set-hist-on").addEventListener("change", () => { $("#set-hist-days").disabled = !$("#set-hist-on").checked; });

  // Only what was changed is sent: a saved setting wins over the environment
  // from then on, and that is for the person to decide one by one.
  function changedSettings() {
    const st = settings, out = {};
    const put = (key, now, was) => { if (String(now) !== String(was)) out[key] = now; };
    const picked = box("all").checked ? ["all"] : ["lan", "tailscale"].filter((n) => box(n).checked).concat(extraAddresses());
    if (st.access.editable) put("access", picked.join(",") || "local", st.access.mode || "local");
    put("history_days", $("#set-hist-on").checked ? +$("#set-hist-days").value : 0, st.history_days);
    put("storage_refresh", $("#set-refresh").checked, st.storage_refresh);
    put("storage_cpu", +$("#set-cpu").value, st.storage_cpu);
    put("storage_exclude", $("#set-exclude").value.split("\n").map((l) => l.trim()).filter(Boolean), st.storage_exclude);
    put("poll_interval", +$("#set-poll").value, st.poll_interval);
    return out;
  }

  async function postSettings(body) {
    const res = await fetch("/api/settings", {
      method: "POST",
      headers: { "Content-Type": "application/json", "X-Kanshi": "1" },
      body: JSON.stringify(body),
    });
    const text = (await res.text()).trim();
    if (res.ok) return JSON.parse(text);
    let ask = null;
    try { ask = JSON.parse(text).confirm; } catch (e) { /* it is a plain message */ }
    if (!ask) throw new Error(text || "HTTP " + res.status);
    return confirm(ask + "\n\nChange it anyway?") ? postSettings(Object.assign({}, body, { force: true })) : null;
  }

  $("#set-open").addEventListener("click", async () => {
    $("#set-err").textContent = $("#set-note").textContent = "";
    if (await loadSettings()) renderSettings();
    else {
      $("#set-err").textContent = "Could not reach kanshi. Try again.";
      $("#set-save").hidden = true;
    }
    if (!dlg.open) dlg.showModal();
  });

  $("#set-save").addEventListener("click", async () => {
    $("#set-err").textContent = $("#set-note").textContent = "";
    const body = changedSettings();
    if (!Object.keys(body).length) { dlg.close(); return; }
    $("#set-save").disabled = true;
    try {
      const st = await postSettings(body);
      if (st) {
        settings = st;
        renderSettings();
        renderAccessLine();
        $("#set-note").textContent = st.note || (st.saves ? "Saved." : "Applied until kanshi restarts.");
        pollMs = st.poll_interval * 1000;
        armStale();
        if ("history_days" in body) loadTimeline();
        if ("storage_exclude" in body) loadStorage();
      }
    } catch (e) {
      $("#set-err").textContent = "Could not change it: " + e.message;
    }
    $("#set-save").disabled = false;
  });

  async function loadSettings() {
    try { settings = await getJSON("/api/settings"); } catch (err) { return false; }
    renderAccessLine();
    return true;
  }

  async function loadConfig() {
    try {
      const c = await getJSON("/api/config");
      appVersion = c.version || "";
      if (c.poll_interval > 0) pollMs = c.poll_interval * 1000;
    } catch (e) { /* asked again when the stream goes quiet */ }
  }
  loadConfig();
  loadSettings();

  /* ── theme toggle ───────────────────────────────────────────────────── */
  const saved = store.get("kanshi-theme");
  if (saved) document.documentElement.dataset.theme = saved;
  $("#theme").addEventListener("click", () => {
    const now = document.documentElement.dataset.theme;
    const prefersDark = matchMedia("(prefers-color-scheme: dark)").matches;
    const next = now === "dark" ? "light" : now === "light" ? "dark" : (prefersDark ? "light" : "dark");
    document.documentElement.dataset.theme = next;
    store.set("kanshi-theme", next);
  });

  // What a fresh page asks for besides the stream. A tab opened in the
  // background asks for nothing until it is first shown: listing a folder
  // queues walks, and nobody is looking at the answer.
  // A hide and show in quick succession lands here twice before the first
  // answers, and the second finds the loads still out.
  let pageLoad = null;
  function loadPage() {
    if (!pageLoad) pageLoad = Promise.all([loadStorage(), loadTimeline()]).finally(() => { pageLoad = null; });
  }

  connect();
  if (!document.hidden) loadPage();
})();
