"""Per-CLI compatibility matrix and the Qoder/Claude -> Gemini tool map.

action_for(agent_type, cli) is the single source of truth for what the toolkit
must do to make one agent discoverable by one CLI.
"""
from __future__ import annotations

# capabilities verified against each CLI's published spec
CLIS: dict[str, dict] = {
    "qoder": {
        "agents_dir": "agents",
        "skills_dir": "skills",
        "supports_subagent": True,
        "supports_skill": True,
        # reads the shared ~/.agents/skills root natively
        "native_shared_skills": True,
    },
    "claude": {
        "agents_dir": "agents",
        "skills_dir": "skills",
        "supports_subagent": True,
        "supports_skill": True,
        "native_shared_skills": False,
    },
    "codex": {
        "agents_dir": None,
        "skills_dir": "skills",
        "supports_subagent": False,
        "supports_skill": True,
        "native_shared_skills": True,
    },
    "cursor": {
        "agents_dir": None,
        "skills_dir": "skills",
        "supports_subagent": False,
        "supports_skill": True,
        "native_shared_skills": True,
    },
    "gemini": {
        "agents_dir": "agents",
        "skills_dir": "skills",
        "supports_subagent": True,
        "supports_skill": True,
        "native_shared_skills": True,
    },
}

# Qoder/Claude tool name -> Gemini snake_case tool name. None => drop.
TOOL_MAP: dict[str, str | None] = {
    "Bash": "run_shell_command",
    "Read": "read_file",
    "Write": "write_file",
    "Edit": "replace",
    "Glob": "glob",
    "Grep": "grep_search",
    "WebFetch": "web_fetch",
    "WebSearch": "web_search",
    "Task": None,
    "Agent": None,
}

# action kinds
SYMLINK_AGENTS = "symlink_agents"      # subagent -> CLI agents dir (symlink)
SYMLINK_SKILLS = "symlink_skills"      # skill    -> CLI skills dir (symlink)
NATIVE_SKILL = "native_skill"          # skill already visible via ~/.agents/skills; no action
GENERATE_SUBAGENT = "generate_subagent"  # subagent -> transpiled Gemini agent file
GENERATE_SKILL = "generate_skill"      # subagent -> SKILL.md derivative for codex/cursor
SKIP = "skip"                          # CLI cannot represent this agent type


def action_for(agent_type: str, cli: str) -> str:
    """Decide how to expose one agent type to one CLI."""
    spec = CLIS.get(cli)
    if spec is None:
        return SKIP

    if agent_type == "skill":
        if spec["native_shared_skills"]:
            # Codex/Cursor/Gemini/Qoder read ~/.agents/skills natively.
            return NATIVE_SKILL
        if spec["supports_skill"]:
            return SYMLINK_SKILLS
        return SKIP

    if agent_type == "subagent":
        if spec["supports_subagent"]:
            # Qoder/Claude share the exact Markdown+frontmatter format -> symlink.
            if cli in ("qoder", "claude"):
                return SYMLINK_AGENTS
            # Gemini needs snake_case tools -> generate a transpiled copy.
            return GENERATE_SUBAGENT
        if spec["supports_skill"]:
            # Codex/Cursor have no subagents -> convert to a bundled skill.
            return GENERATE_SKILL
        return SKIP

    return SKIP


def map_tool(name: str) -> str | None:
    """Translate one Qoder/Claude tool name to its Gemini equivalent (or None)."""
    return TOOL_MAP.get(name, name)


def map_tools(tools: list[str]) -> list[str]:
    out: list[str] = []
    for t in tools:
        mapped = map_tool(t)
        if mapped and mapped not in out:
            out.append(mapped)
    return out
