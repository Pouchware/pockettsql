const $ = (s) => document.querySelector(s);
const all = (s) => [...document.querySelectorAll(s)];
$("#menu").onclick = () =>
  $("#menu").setAttribute("aria-expanded", $("#nav").classList.toggle("open"));
all(".copy").forEach(
  (btn) =>
    (btn.onclick = async () => {
      const source = btn.closest(".code").querySelector("code");
      const label = btn.querySelector("span");
      try {
        await navigator.clipboard.writeText(source.textContent);
        label.textContent = "Copied!";
      } catch {
        window.getSelection().selectAllChildren(source);
        label.textContent = "Select & copy";
      }
      setTimeout(() => (label.textContent = "Copy"), 1800);
    }),
);
all(".tabs button").forEach(
  (b, i) =>
    (b.onclick = () => {
      all(".tabs button").forEach((t) =>
        t.setAttribute("aria-pressed", b === t),
      );
      all(".sample").forEach((sample, j) => (sample.hidden = i !== j));
    }),
);
const dialog = $("dialog"),
  input = dialog.querySelector("input"),
  results = $("#results");
let index, pending;
function filter() {
  const q = input.value.toLowerCase().trim();
  results.replaceChildren();
  const matches = index.filter((p) =>
    (p.title + " " + p.body).toLowerCase().includes(q),
  );
  matches.sort(
    (a, b) =>
      Number(b.title.toLowerCase().includes(q)) -
      Number(a.title.toLowerCase().includes(q)),
  );
  for (const page of matches) {
    const a = document.createElement("a");
    a.href = page.url;
    a.textContent = page.title;
    const start = page.body.toLowerCase().indexOf(q);
    if (q && start >= 0) {
      const snippet = document.createElement("small");
      snippet.textContent = page.body.slice(
        Math.max(0, start - 38),
        start + 86,
      );
      a.append(snippet);
    }
    results.append(a);
  }
  if (!matches.length)
    results.textContent = "No matching guides. Try “server” or “Rust”.";
}
$("#search").onclick = async () => {
  dialog.showModal();
  input.focus();
  input.select();
  try {
    if (!index) {
      pending = fetch("/search.json").then((r) => r.json());
      index = await pending;
    }
    filter();
  } catch {
    results.textContent =
      "Search unavailable. Open Documentation to browse all guides.";
  }
};
input.oninput = () => {
  if (index) filter();
};
$("#close").onclick = () => dialog.close();
dialog.onclick = (e) => {
  if (e.target === dialog) dialog.close();
};
document.addEventListener("keydown", async (e) => {
  if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "k") {
    e.preventDefault();
    $("#search").click();
  }
  if (!dialog.open) return;
  if (e.target === input && e.key === "Enter") {
    e.preventDefault();
    if (!index) await pending?.catch(() => {});
    if (dialog.open) results.querySelector("a")?.click();
  }
  if (["ArrowDown", "ArrowUp"].includes(e.key)) {
    e.preventDefault();
    const links = [input, ...all("#results a")];
    links[
      (links.indexOf(document.activeElement) +
        (e.key === "ArrowDown" ? 1 : -1) +
        links.length) %
        links.length
    ].focus();
  }
});
if (!navigator.platform.includes("Mac")) $("kbd").textContent = "Ctrl K";

// Read the visible comparison table so the chart never uses a second dataset.
const table = document.querySelector("article .table table");
if (location.pathname === "/docs/benchmarks/" && table) {
  const rows = Array.from(table.tBodies[0].rows);
  const chart = document.createElement("section");
  chart.className = "chart";
  chart.innerHTML =
    '<label>Compare throughput<select></select></label><div aria-live="polite"></div>';
  const select = chart.querySelector("select");
  rows.forEach((row, i) => select.add(new Option(row.cells[0].textContent, i)));
  select.selectedIndex = 4;
  const bars = chart.querySelector("div");
  function draw() {
    const cells = [...rows[select.selectedIndex].cells].slice(1);
    const counts = cells.map((c) => Number(c.textContent.replaceAll(",", "")));
    bars.replaceChildren();
    cells.forEach((cell, i) => {
      const row = document.createElement("div");
      const name = document.createElement("span");
      name.textContent =
        (i < 2 ? "PocketTSQL · " : "") +
        table.tHead.rows[0].cells[i + 1].textContent;
      const count = document.createElement("strong");
      count.textContent = cell.textContent + " QPS";
      const meter = document.createElement("div");
      meter.className = "meter";
      meter.style.width = (100 * counts[i]) / Math.max(...counts) + "%";
      row.append(name, count, meter);
      bars.append(row);
    });
  }
  select.onchange = draw;
  draw();
  table.parentNode.before(chart);
}
