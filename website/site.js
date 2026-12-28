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
  results = $("#search-results");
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
  if (!dialog.open) dialog.showModal();
  input.focus();
  input.select();
  try {
    if (!index) {
      pending ??= fetch("/search.json").then((r) => r.json());
      index = await pending;
    }
    filter();
  } catch {
    pending = undefined;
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
let lastG = null;
dialog.addEventListener("close", () => {
  lastG = null;
});
document.addEventListener("keydown", async (e) => {
  if (e.defaultPrevented || e.isComposing || e.altKey) return;
  const editing =
    e.target.isContentEditable || e.target.matches("input, textarea, select");
  const plain = !e.ctrlKey && !e.metaKey;
  const key = e.key;
  if (
    ((e.ctrlKey || e.metaKey) && key.toLowerCase() === "k") ||
    (!dialog.open && plain && key === "/" && !editing)
  ) {
    e.preventDefault();
    $("#search").click();
    return;
  }
  if (!dialog.open) return;
  if (plain && key === "Escape") {
    e.preventDefault();
    if (e.repeat) return;
    const first = results.querySelector("a");
    if (e.target === input && first) first.focus();
    else dialog.close();
    return;
  }
  const onResult = e.target.matches("#search-results a");
  const previousG = lastG;
  lastG = null;
  if (onResult && plain && (key === "/" || key === "i")) {
    e.preventDefault();
    input.focus();
    if (key === "/") input.select();
    return;
  }
  const ctrl = e.ctrlKey && !e.metaKey && !e.shiftKey;
  const next =
    (ctrl && key === "n") ||
    (plain && (key === "ArrowDown" || (onResult && key === "j")));
  const prev =
    (ctrl && key === "p") ||
    (plain && (key === "ArrowUp" || (onResult && key === "k")));
  const jump = onResult && plain && (key === "g" || key === "G");
  const openFirst = e.target === input && plain && key === "Enter";
  if (!next && !prev && !jump && !openFirst) return;
  e.preventDefault();
  if (!index) await pending?.catch(() => {});
  if (!dialog.open) return;
  const links = all("#search-results a");
  if (!links.length) return;
  if (openFirst) return links[0].click();
  if (jump) {
    if (key === "G" || e.shiftKey) return links.at(-1).focus();
    if (previousG !== null && e.timeStamp - previousG < 700) links[0].focus();
    else lastG = e.timeStamp;
    return;
  }
  const current = links.indexOf(document.activeElement);
  const position =
    current < 0
      ? next
        ? 0
        : links.length - 1
      : (current + (next ? 1 : -1) + links.length) % links.length;
  links[position].focus();
});
if (!navigator.platform.includes("Mac")) $("kbd").textContent = "Ctrl K";
