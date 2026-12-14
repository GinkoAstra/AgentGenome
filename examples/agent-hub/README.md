# agent-hub 0.1

The system group includes agent-hub and create-sop. This single-host Script service handles exact requests through the existing Teacher MCP. A query never starts a model or accesses a remote registry.

## Deploy on a private machine

The release must match the five hub-toolkit v1 files in the local agent-manager library. The CLI checks their hashes at compilation and attaches the content-addressed Layer. The toolkit uses PyYAML to maintain its isolated registry. Review the source library before preparing a snapshot. Only include capabilities suitable for disclosure to local SOPs.

Run from the repository root. Use a fresh destination outside the source store. The service uses a fixed IPv4 loopback listener on 18732. Stop a previous deployment before replacing a snapshot.

~~~sh
python3 -B examples/agent-hub/prepare.py --home "$HOME" "$HOME/.agentgenome/hub-catalog"
agentgenome package-install examples/agent-hub
agentgenome volume bind hub-catalog "$HOME/.agentgenome/hub-catalog" --mode ro
agentgenome daemon apply agent-hub
~~~

## Send a message

Use the service run ID with ag_channel, action send, mode exact and a unique msg_id. Repeat the identical request with the same ID to retrieve a committed reply. Use a new ID for each new operation. Each reply is a ControlBrief capped at 2048 bytes.

| kind | payload | result |
|---|---|---|
| query | {} or {"offset":5} | Five names per page. Follow action_hint until null. |
| query | {"name":"agent-manager"} | A match with digest and bytes, or status 300 for a gap. |
| load | {"name":"agent-manager","cli":"claude"} | Preview with status 400. The first reference contains a five-minute approval ID. |
| load | Same name and cli plus gate_id and approve set to true | After explicit approval, back up the existing isolated client, load and check it. |
| query | {"op":"status","name":"agent-manager","cli":"claude"} | Check registry, source and delivered content. |
| report | {} | Local counters from the Pod ledger. |

The Teacher bridge authenticates the service using a controller-scoped proof. The service treats callers without the Teacher capability as SOPs, regardless of envelope claims. SOP load accepts only a name and returns a read-only copy on the same machine. The path is valid for the lifetime of the Pod workspace. Local processes running with the same OS account are inside the same trust boundary.

Targets live under the Pod's hub-state/targets directory. No operation installs into the user's real CLI directories. The source snapshot, backup, per-client homes, and statistics stay local. Recreate a deployment to pick up store changes. Remote sync, natural-language routing and publication are outside this release.

Run the isolated tests with `python3 -B examples/agent-hub/tests/test_hub.py`.
