const picker = document.querySelector(".perf select");
function update() {
  const { full, sql } = picker.selectedOptions[0].dataset;
  const counts = [full, sql].map((x) => Number(x.replaceAll(",", "")));
  document.querySelectorAll(".numbers>div").forEach((row, i) => {
    row.querySelector("strong").textContent = [full, sql][i] + " QPS";
    row.querySelector(".track div").style.width =
      (counts[i] * 100) / Math.max(...counts) + "%";
  });
}
if (picker) {
  picker.onchange = update;
  update();
}
if (document.body.classList.contains("refined")) {
  const root = document.documentElement;
  document.querySelector(".theme").onclick = () => {
    const next = root.dataset.theme === "light" ? "dark" : "light";
    root.dataset.theme = next;
    try {
      localStorage.setItem("pt-theme", next);
    } catch {}
  };
} else if (document.body.classList.contains("v2")) {
  const btn = document.createElement("button");
  function apply(light) {
    document.body.classList.toggle("light", light);
    btn.textContent = light ? "☾" : "☼";
    btn.title = light ? "Use dark theme" : "Use light theme";
    btn.setAttribute("aria-label", btn.title);
  }
  apply(false);
  btn.className = "theme";
  btn.onclick = () => apply(!document.body.classList.contains("light"));
  document.querySelector(".actions").prepend(btn);
}
