const panel = document.querySelector(".perf");
if (panel) {
  const ops = [...panel.querySelectorAll(".switches button")];
  const scenarios = [...panel.querySelectorAll(".scenarios button")];
  const bars = panel.querySelectorAll(".numbers>div");
  function show(row) {
    const op = row.dataset.op;
    ops.forEach((btn) =>
      btn.setAttribute("aria-pressed", btn.textContent === op),
    );
    scenarios.forEach((btn) => {
      btn.hidden = btn.dataset.op !== op;
      btn.setAttribute("aria-pressed", btn === row);
    });
    const values = row.dataset.values.split("|");
    const counts = values.map((value) => Number(value.replaceAll(",", "")));
    bars.forEach((bar, i) => {
      bar.querySelector("strong").firstChild.textContent = values[i] + " ";
      bar.querySelector(".track div").style.width =
        (100 * counts[i]) / Math.max(...counts) + "%";
    });
  }
  ops.forEach(
    (button) =>
      (button.onclick = () => {
        const choices = scenarios.filter(
          (row) => row.dataset.op === button.textContent,
        );
        const active = scenarios.find(
          (btn) => btn.getAttribute("aria-pressed") === "true",
        );
        const clients = active.textContent.split(" ")[0];
        show(
          choices.find((btn) => btn.textContent.split(" ")[0] === clients) ||
            choices.at(-1),
        );
      }),
  );
  scenarios.forEach((button) => (button.onclick = () => show(button)));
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
