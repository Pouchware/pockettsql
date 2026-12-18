// The Markdown table is the source for both the landing page and the docs.
export function benchmark(markdown, detailed = false) {
  const rows = markdown
    .split("\n")
    .filter((line) => /^\| (SELECT|INSERT|UPDATE|GROUP BY)/.test(line))
    .map((line) => {
      const [name, normal, full, sql] = line
        .split("|")
        .slice(1, -1)
        .map((s) => s.trim());
      const [op, variant] = name.split(" · ");
      return {
        op,
        variant,
        values: detailed ? [normal, full, sql] : [full, sql],
      };
    });
  const initial = rows.find(
    (row) => row.op === "SELECT" && row.variant === "64 clients",
  );
  const groups = [...new Set(rows.map((r) => r.op))];
  const systems = [
    ["PocketTSQL", "WAL normal"],
    ["PocketTSQL", "WAL full"],
    ["SQL Server 2022", "Docker"],
  ].slice(detailed ? 0 : 1);
  const peak = Math.max(
    ...initial.values.map((v) => Number(v.replaceAll(",", ""))),
  );
  return `<section class="perf" aria-label="Query throughput comparison">
 <div class="switches" role="group" aria-label="Workload">${groups.map((op) => `<button type="button" aria-pressed="${op === initial.op}">${op}</button>`).join("")}</div>
 <div class="scenarios"><span>Clients</span><div role="group" aria-label="Clients and query type">${rows.map((row) => `<button type="button" data-op="${row.op}" data-values="${row.values.join("|")}" aria-pressed="${row === initial}" ${row.op === initial.op ? "" : "hidden"}>${row.variant.replace(/ clients?/, "").replace(", ", " · ")}</button>`).join("")}</div></div>
 <div class="numbers" aria-live="polite" aria-atomic="true">${systems.map(([name, config], i) => `<div><span>${name} <small>${config}</small></span><strong>${initial.values[i]} <small>QPS</small></strong><div class="track"><div style="width:${(Number(initial.values[i].replaceAll(",", "")) * 100) / peak}%"></div></div></div>`).join("")}</div>
 </section>`;
}
