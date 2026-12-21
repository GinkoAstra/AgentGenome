# Create a reusable SOP

[create-sop 0.9.0](create-sop/genome.yaml) turns a requirement into a reviewable plan and an installable AgentGenome package. It keeps the two inputs, the approval gate, and the two outputs of 0.7.0. Use the CLI built from this checkout. The packaging checks require `compile --json` and `build`.

## Editable PowerPoint example

The [hello-rocm example](hello-rocm-ppt/README.md) adapts a tutorial from [Datawhale’s hello-rocm repository](https://github.com/datawhalechina/hello-rocm) into two installable SOPs for research and slide production. [Preview the eight slides](hello-rocm-ppt/preview.pdf) or [open the editable PowerPoint file](hello-rocm-ppt/slides.pptx).

## Try the included example

The [sample requirement](create-sop/tests/sample-requirement/raw_requirement.md) asks for a read-only storage estimate. The [materials file](create-sop/tests/sample-requirement/existing_materials.json) includes a Python script and four synthetic log entries. Only `build-01.gz` qualifies, for a total of 1,024 bytes. No real logs are required.

From the repository root, compile and run the offline checks without a model.

```sh
cargo build --locked --manifest-path rust/Cargo.toml
export AGENTGENOME_BIN="$(cd "${CARGO_TARGET_DIR:-rust/target}" && pwd)/debug/agentgenome"
"$AGENTGENOME_BIN" compile examples/create-sop --json
python3 -B examples/test_create_sop.py -v
```

The default compile output stays human-readable. JSON lists resolved nodes, gates, verifier paths, required outputs, agent indices, entry kinds, command-bound mounts and output mappings. It omits prompts and command arguments.

To start the authoring workflow, create a draft and review its preview. Applying it uses the configured Qoder model `dfmodel` with exact matching. The generated script-only example runs without a model.

```sh
"$AGENTGENOME_BIN" draft examples/create-sop
# Set RUN_ID to the ID printed by draft before applying.
"$AGENTGENOME_BIN" apply "$RUN_ID" \
  --input raw_requirement=examples/create-sop/tests/sample-requirement/raw_requirement.md \
  --input existing_materials=examples/create-sop/tests/sample-requirement/existing_materials.json
```

## Review the plan

1. **Clarify.** Read `decision_brief` before approving `build_package`. Each top-level step and child has a number and a boundary tag. Flows such as `1 -> 3, 2 -> 3` show where results meet. Confirm the inputs, expected result, failure example and any proposed write. To refine one step, include the previous plan and its target number in the next requirement.
2. **Build.** The approved plan becomes an archive. Fixed rules use native Script entries with named inputs and outputs. Language tasks use short Agent instructions. A consequential write gets a separate `startGate`. Deferred work is documented or expanded at runtime. Review the package before installing it.

For a new task, provide `{"deterministic_scripts":[]}` when there are no scripts. To reuse a file, supply its relative name in `deterministic_scripts` and its UTF-8 source under the same key in `embedded_script_contents`. Use only files you intend to distribute. An external path by itself does not transfer its contents.

## Check a generated package

Follow the [runnable recipe](create-sop/mounts/reference/minimal-recipe.md). Build one synthetic workspace each under `tests/smoke/pass/` and `tests/smoke/fail/` inside the package. Include all required input and output paths. Keep inputs identical in both samples and change only the output contents. Keep failing outputs nonempty and syntactically valid, with a wrong business result. Each verifier sees only the files declared for its own node. Use literal file paths for checked outputs. If nodes reuse paths for different data, give each its own workspace at `tests/smoke/pass/<node id>/` and `tests/smoke/fail/<node id>/`. Every node must have a self-contained verifier. It should exit cleanly on good input, and report an error for incorrect content, missing files and zero-byte outputs.

```sh
"$AGENTGENOME_BIN" build work/count-items -o out/package_archive.tar.gz
# In the authoring workspace with the approved inputs/decision_brief and inputs/existing_materials
python3 examples/create-sop/spec/verify_package.py .
```

`verify_package.py` extracts the archive, checks that each approval in the plan maps to a gated node with the corresponding agent index, and runs `build` again. Keep private samples outside the package. The archive may contain up to 4,096 regular files totaling 64 MiB. Avoid links and machine-specific paths.

`build` tests each verifier against the pass and fail samples, an empty workspace and zero-byte outputs. For each node whose entry agents are all Scripts, it also runs the deterministic script entrypoints with the pass inputs and checks the actual outputs with the node’s verifier. Inspect scripts and verifiers before building. Temporary workspaces do not sandbox arbitrary code. Test the full workflow separately on controlled inputs.
