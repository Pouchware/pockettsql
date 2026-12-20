const panel = document.querySelector(".perf");
if (panel) {
  const ops = [...panel.querySelectorAll(".switches button")];
  const bars = panel.querySelectorAll(".numbers>div");
  for (const op of ops)
    op.onclick = () => {
      for (const btn of ops) btn.setAttribute("aria-pressed", btn === op);
      const { unit, context, values } = op.dataset;
      const labels = values.split("|");
      const counts = labels.map((v) => Number(v.replaceAll(",", "")));
      panel.querySelector(".conditions span").textContent = context;
      panel.querySelector(".conditions span:last-child").textContent =
        unit === "ms" ? "Lower is better ↓" : "Higher is better ↑";
      bars.forEach((bar, i) => {
        bar.querySelector("strong").firstChild.textContent = labels[i] + " ";
        bar.querySelector("strong small").textContent = unit;
        bar.querySelector(".track div").style.width =
          (100 * counts[i]) / Math.max(...counts) + "%";
      });
    };
  panel.querySelectorAll('[role="group"]').forEach(
    (group) =>
      (group.onkeydown = (event) => {
        const buttons = [...group.querySelectorAll("button:not([hidden])")];
        const index = buttons.indexOf(event.target);
        const target = {
          ArrowRight: index + 1,
          ArrowLeft: index - 1,
          Home: 0,
          End: buttons.length - 1,
        }[event.key];
        if (target === undefined) return;
        event.preventDefault();
        const next = buttons[(target + buttons.length) % buttons.length];
        next.focus();
        next.click();
      }),
  );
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

const installers = document.querySelectorAll(".install-options button");
installers.forEach((button, index) => {
  button.onclick = () => {
    installers.forEach((item) => item.setAttribute("aria-pressed", item === button));
    document.querySelectorAll(".install-command").forEach((block, i) => {
      block.hidden = i !== index;
    });
  };
});
