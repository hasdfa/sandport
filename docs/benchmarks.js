(() => {
  const page = document.getElementById("comparison");
  const controls = page.querySelector("form");
  const backend = controls.elements.namedItem("backend");
  const workload = controls.elements.namedItem("workload");
  const metric = controls.elements.namedItem("metric");
  const builds = [
    ["go", "Go"], ["rust", "Rust"], ["bun", "Bun minify"],
    ["bytecode", "Bun bytecode"], ["aot", "Bun AOT"], ["trim", "Bun AOT + trim"],
  ];
  const labels = {
    list: "List sandboxes", detail: "Inspect one sandbox", exec: "Run a command",
    file_roundtrip: "64 KiB write + read", mixed: "Mixed workload", create_delete: "Create + delete",
  };
  const id = phase => phase.name + phase.concurrency;
  const format = n => n.toLocaleString("en-US", { maximumFractionDigits: n >= 1000 ? 0 : n < 1 ? 3 : 2 });
  const series = {};
  const chart = page.querySelector(".series");
  const description = page.querySelector(".chart-caption");

  function setWorkloads() {
    const current = workload.value;
    const phases = series[backend.value].runs[0].phases;
    workload.replaceChildren(...phases.map(p => new Option(
      labels[p.name] + " · " + p.concurrency + (p.concurrency === 1 ? " worker" : " workers"), id(p),
    )));
    workload.value = phases.some(p => id(p) === current) ? current : "mixed4";
  }

  function draw() {
    const { runs } = series[backend.value];
    const throughput = metric.value === "okOpsPerSec";
    const unit = throughput ? "ops/s" : metric.value === "cpu" ? "CPU ms/op" : "ms";
    const phase = run => run.phases.find(p => id(p) === workload.value);
    const rows = builds.map(([key, label]) => {
      const values = runs.filter(r => r.implementation === key).map(run => {
        const p = phase(run);
        return metric.value === "cpu" ? p.serverCpuMs / p.count : p[metric.value];
      }).sort((a, b) => a - b);
      const mid = Math.floor(values.length / 2);
      const median = (values[mid] + values[values.length - mid - 1]) / 2;
      return { key, label, min: values[0], max: values.at(-1), median };
    });
    const limit = Math.max(...rows.map(r => r.max));
    const pct = n => (limit ? 100 * n / limit : 0) + "%";
    const baseline = rows[0].median;
    chart.replaceChildren(...rows.map(({ key, label, min, max, median }) => {
      const row = document.getElementById("build-row").content.cloneNode(true);
      row.querySelector("strong").textContent = label;
      row.querySelector(".track").dataset.build = key;
      row.querySelector(".fill").style.width = pct(median);
      row.querySelector(".extent").style.left = pct(min);
      row.querySelector(".extent").style.width = pct(max - min);
      row.querySelector("b").textContent = format(median);
      row.querySelector("small").textContent = format(min) + " – " + format(max);
      const delta = baseline ? (median / baseline - 1) * 100 : null;
      row.querySelector(".delta").textContent = key === "go" ? "Baseline" : delta === null ? "—" :
        delta.toLocaleString("en-US", { maximumFractionDigits: 1, signDisplay: "exceptZero" }) + "%";
      return row;
    }));
    page.querySelector(".unit").textContent = unit;
    description.textContent = format(phase(runs[0]).count) + " operations per trial. " +
      (throughput ? "Higher" : "Lower") + " is better. The thin line spans the six trial results. " +
      "The percentage compares each median with Go.";
  }

  Promise.all(["docker", "local"].map(async key => {
    const response = await fetch(key + ".json");
    if (!response.ok) throw Error("Missing results");
    series[key] = await response.json();
  })).then(() => {
    setWorkloads();
    draw();
    controls.onchange = event => {
      if (event.target.name === "backend") setWorkloads();
      draw();
    };
    page.querySelector(".interactive").hidden = false;
    page.querySelector(".fallback").hidden = true;
  }).catch(() => {
    page.querySelector(".fallback").hidden = false;
  });
})();
