# agent-hub 0.3.0

The single `directory` Script serves a local capability catalog without model calls. The Teacher or a running SOP interprets the request, searches the catalog, and chooses a capability.

## Prepare and start

Run from the repository root on a private machine with AgentGenome, Python 3 and PyYAML available. Review the libraries first. Local SOPs can read copies of the indexed capabilities. Package installation replaces any installed package of the same name.

This example indexes the bundled `create-sop` package. Use a fresh snapshot path outside the stores. Stop any previous Hub deployment before starting another on the default loopback endpoint `http://127.0.0.1:18732/channel`.

~~~sh
agentgenome package-install examples/create-sop
agentgenome package-install examples/agent-hub
python3 -B examples/agent-hub/prepare.py --home "$HOME" "$HOME/.agentgenome/hub-catalog"
agentgenome volume bind hub-catalog "$HOME/.agentgenome/hub-catalog" --mode ro
agentgenome daemon apply agent-hub
~~~

`prepare.py` reads skills under `~/.agents/skills`, subagents under `~/.agents/agents` and SOPs under `~/.agentgenome/packages`. Pass `--data-dir DIR` to scan `DIR/packages` instead. It copies sources into the snapshot and writes `catalog.json`. SOP contracts use the public inputs and outputs in `spec.io` and the corresponding agent ports. Skills and subagents can declare `io.inputs` and `io.outputs` in frontmatter. Omitted lists are empty.

The verifier runs before publishing the snapshot and again before the server binds its port. Missing catalogs, source digest mismatches, malformed ports and missing or writable referenced documents cause a nonzero exit. To refresh the catalog, prepare a fresh directory, rebind the volume and restart the deployment.

## Query a contract

For a Teacher, find the Hub run ID in `ag_connect` under `services`. Send these arguments to `ag_channel`, replacing the run ID. Use a new `msg_id` for each operation and reuse it only to retry the identical request.

~~~json
{"run_id":"<hub-run-id>","action":"send","msg_id":"lookup-1","kind":"query","payload":{"name":"create-sop"}}
~~~

For a running SOP, declare `spec.policy.uses: [agent-hub]`. A read-only query worker can use `allowShell: false` and `allowedTools: [call_service, merge]` with the same primitives on its agent. Send these arguments to `call_service` through the container MCP server. The Sidecar enforces the service binding. The query node writes its selection and its own verifier checks that result.

~~~json
{"service":"agent-hub","payload":{"kind":"query","name":"create-sop"}}
~~~

Both requests return the contract in a single ControlBrief. The summary gives the type, version and description. For `create-sop`, the summary starts with `sop 0.9.0` and the checkpoints appear in this order.

~~~text
in: raw_requirement (binary, required)
in: existing_materials (binary, required)
out: decision_brief (markdown)
out: package_archive (binary)
~~~

The Hub reports both inputs as `binary` because their agent paths have no file extension. The [sample inputs](../create-sop/tests/sample-requirement/) are a Markdown requirement and a JSON materials file.

A ControlBrief allows up to **5 checkpoints of 120 characters each**. The entire JSON response, including the summary and references, must fit in **2048 UTF-8 bytes**. A long port declaration or schema can span multiple checkpoints in the same reply. If the complete contract cannot fit, the Hub returns brief status `500` with `Response too large. Narrow the query.` and empty `checkpoints` and `refs`.

The first reference is `sha256_16=<digest prefix>`. For `create-sop`, the second and final reference is `usage=source/create-sop/USAGE.md`. Packages with a README also include `readme=source/<name>/README.md`. Both paths are relative to the read-only catalog volume.

Omit `mode` or set it to `exact`. A request with `mode: "nl"` returns brief status 400 (`InvalidArgument`) without starting a selector. A lookup with no match returns status 300.

| Query payload for the Teacher | Result |
|---|---|
| `{}` or `{"offset":5}` | Up to five summaries per page. The names are in `refs`. Follow `action_hint` until it is null. |
| `{"q":"package_archive"}` | Match names, types, descriptions and input or output keys. Keep `q` when paging with `offset`. |
| `{"name":"create-sop"}` | Return the named contract. |

## Isolated delivery

The Teacher bridge authenticates the caller. A caller without Teacher proof has SOP privileges regardless of envelope claims. An SOP can request a read-only copy with `kind: "load"` and a name alone. SOP packages also use this form for Teacher exports. The returned local path lasts for the Pod workspace lifetime.

| Teacher kind | Payload | Result |
|---|---|---|
| `load` or `unload` | `{"name":"agent-manager","cli":"claude"}` for an indexed skill or subagent | Preview the isolated change. Status 400 with `pending_approval` gives a five-minute gate ID in `refs[0]`. |
| Same kind | Same name and CLI plus `"gate_id":"<id>","approve":true` after explicit approval | Back up and replace the isolated target, or archive it on unload. |
| `query` | `{"op":"status","name":"agent-manager","cli":"claude"}` | Check the registry, source and delivered content for drift. |
| `report` | `{}` | Return local counters from the Pod ledger. |

Targets stay under the Pod's `hub-state/targets` directory. The user's CLI directories are untouched. Local processes running under the same OS account share the same trust boundary.

Run `python3 -B examples/agent-hub/tests/test_hub.py` from the repository root. The tests build temporary catalogs and use an ephemeral loopback port.
