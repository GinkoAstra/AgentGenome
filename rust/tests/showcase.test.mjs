import assert from "node:assert/strict";
import {readFileSync} from "node:fs";
import test from "node:test";
import {RunModel, NODE_ORDER, SCENARIOS} from "../../docs/showcase/simulation.mjs";

for (const scenario of Object.keys(SCENARIOS)) {
  test(scenario + " replays every receipt without leaking future deliveries", () => {
    const model = new RunModel(scenario);
    const steps = [model.snapshot()];
    for (let n = 0; n < model.events.length; n++) {
      const step = model.step();
      assert.equal(step.visibleEvents.length, n + 1);
      if (step.nodes.profile !== "idle") assert.equal(step.nodes.clean, "accepted");
      if (!step.complete) assert.equal(step.nodes.delivery, "idle");
      if (step.currentEvent.kind === "revise") {
        assert.equal(step.nodes.clean, "revise");
        assert.equal(JSON.parse(step.currentEvent.artifact).candidate_round, 1);
      }
      steps.push(step);
    }
    assert.equal(model.complete, true);
    assert.ok(NODE_ORDER.every(id => model.nodes[id] === "accepted"));
    assert.deepEqual(model.step(), steps.at(-1));
    for (let i = steps.length - 1; i >= 0; i--) assert.deepEqual(model.seek(i), steps[i]);
    assert.throws(() => model.seek(steps.length), RangeError);
    assert.throws(() => model.reset("constructor"), /Unknown scenario/);
  });
}
test("public tour runs locally and ships no workspace data or service links", () => {
  const read = f => readFileSync(new URL("../../docs/showcase/" + f, import.meta.url), "utf8");
  const page = read("index.html");
  for (const asset of ["styles.css", "app.mjs", "favicon.svg"]) {
    assert.ok(page.includes(asset) && read(asset).length);
  }
  for (const id of ["why", "tour", "definition", "architecture", "quickstart", "language"]) {
    assert.ok(page.includes('id="' + id + '"'), id);
  }
  const source = page + read("app.mjs") + read("simulation.mjs") + read("styles.css");
  assert.doesNotMatch(source, /localhost|127\.0\.0\.1|boardDesign|\.coder-channel|\bfetch\s*\(|agentgenome-graph-definition\/2|client install|0\.2\.1-dev/);
  assert.match(source, /agentgenome\.io\/v1/);
  assert.match(source, /prefers-reduced-motion/);
  assert.match(page, /Simulation/i);
});
