# Built-In AgentGenome Package (`examples/`)

This directory ships with **[`create-sop/`](create-sop/genome.yaml)** (`v0.3.0`), the reference [`agentgenome.io/v1`](../docs/package-spec.md) meta-workflow that converts plain-language SOP requirements and existing scripts into verified, ready-to-preview AgentGenome packages.

---

## `create-sop` Overview (`v0.3.0`)

| Stage (`Node`) | Deliverable Artifact | Built-In Verification Gate |
| :--- | :--- | :--- |
| **1. `sop_blueprint`** | `scope_manifest`, `artifact_dag_spec`, `dag_mermaid` | [`spec/verify_blueprint.py`](create-sop/spec/verify_blueprint.py) + [`validate_dag_spec.py`](create-sop/mounts/scripts/validate_dag_spec.py): locks a single deliverable, extracts numbered `hard_rules`, rejects redundant 1-to-1 linear splits, and enforces read-only / `startGate` ancestors ahead of any `external_mutation` stage. |
| **2. `verified_package`** | `package_archive`, `verify_selftest_report` | [`spec/verify_package_bundle.py`](create-sop/spec/verify_package_bundle.py) + [`run_verifier_selftest.py`](create-sop/mounts/scripts/run_verifier_selftest.py): enforces 100% reusable script mounting/invocation, static rule compliance, and adversarial `pass/` + `fail_<rule_id>/` testing (`mutation_score == 1.0`). |
| **3. `draft_preview_receipt`** | `draft_preview_receipt` | [`spec/verify_draft_receipt.py`](create-sop/spec/verify_draft_receipt.py): registers the compiled bundle as a `not_applied` draft and verifies the `/trace/live` URL projection. |

---

## Common Commands (`compile` → `draft` → `apply`)

```bash
# 1. Zero-token static validation (enforces all 6 compiler admission rules)
cargo run --manifest-path rust/Cargo.toml -- compile examples/create-sop

# 2. Register as a zero-process `not_applied` draft and inspect `/trace/live`
cargo run --manifest-path rust/Cargo.toml -- draft examples/create-sop \
  --endpoint http://127.0.0.1:18791 \
  --token demo-token

# 3. Bind sample inputs from `tests/` and transition to Running
cargo run --manifest-path rust/Cargo.toml -- apply <RUN_ID> \
  --endpoint http://127.0.0.1:18791 \
  --token demo-token \
  --input raw_requirement=examples/create-sop/tests/sample-requirement/raw_requirement.md \
  --input existing_materials=examples/create-sop/tests/sample-requirement/existing_materials.json
```
