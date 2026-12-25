// Use the same measurements on the landing page and in the guide.
export function benchmark(markdown) {
  const rows = markdown
    .split("## Results")[1]
    .split("##")[0]
    .split("\n")
    .filter((line) => /^\| [A-Z].*\| (QPS|ms) \|$/.test(line))
    .map((line) => {
      const [label, context, a, b, c, unit] = line
        .split("|")
        .slice(1, -1)
        .map((v) => v.trim().replaceAll("`", ""));
      return { label, context, values: [a, b, c], unit };
    });
  const initial = rows[0];
  const systems = [
    ["PocketTSQL", "WAL full"],
    ["SQL Server 2022", "Docker"],
    ["SQL Server 2025", "Docker"],
  ];
  const peak = Math.max(
    ...initial.values.map((v) => Number(v.replaceAll(",", ""))),
  );
  return `<section class="perf" id="benchmark-chart" aria-label="Benchmark comparison">
 <div class="switches" role="group" aria-label="Workload">${rows.map((row) => `<button type="button" data-context="${row.context}" data-unit="${row.unit}" data-values="${row.values.join("|")}" aria-pressed="${row === initial}">${row.label}</button>`).join("")}</div>
 <div class="conditions"><span>${initial.context}</span><span>Higher is better ↑</span></div>
 <div class="numbers" aria-live="polite" aria-atomic="true">${systems.map(([name, config], i) => `<div><span>${name} <small>${config}</small></span><strong>${initial.values[i]} <small>QPS</small></strong><div class="track"><div style="width:${(Number(initial.values[i].replaceAll(",", "")) * 100) / peak}%"></div></div></div>`).join("")}</div>
 </section>`;
}
