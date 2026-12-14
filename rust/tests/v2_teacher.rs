use serde_json::{Value, json};
use std::{fs, process::Command};

#[test]
fn mcp_only_single_host_roundtrip() {
    let home = tempfile::tempdir().unwrap();
    let run = |op: &str, client: &str| {
        Command::new(env!("CARGO_BIN_EXE_agentgenome"))
            .env("HOME", home.path())
            .env_remove("QODER_CONFIG_DIR")
            .env_remove("CODEX_HOME")
            .env_remove("CLAUDE_CONFIG_DIR")
            .env("AGENTGENOME_HOME", home.path().join("none"))
            .args([op, "--client", client, "--mcp-only"])
            .output()
            .unwrap()
            .status
            .success()
    };
    for c in ["all", "auto", "pi"] {
        assert!(!run("install", c));
        assert!(!run("uninstall", c));
    }
    assert_eq!(fs::read_dir(home.path()).unwrap().count(), 0);
    for (c, path) in [
        ("agy", ".gemini/config/mcp_config.json"),
        ("gemini", ".gemini/settings.json"),
        ("claude", ".claude.json"),
        ("qoder", ".qoder/settings.json"),
        ("codex", ".codex/config.toml"),
    ] {
        let f = home.path().join(path);
        fs::create_dir_all(f.parent().unwrap()).unwrap();
        let original = json!({"other":true,"mcpServers":{"keep":{"args":[]}}});
        fs::write(
            &f,
            if c == "codex" {
                "[other]\nkeep = true\n".into()
            } else {
                original.to_string()
            },
        )
        .unwrap();
        assert!(run("install", c));
        let first = fs::read_to_string(&f).unwrap();
        assert!(first.contains("agentgenome") && first.contains("keep"));
        assert!(run("install", c));
        assert_eq!(first, fs::read_to_string(&f).unwrap());
        assert!(run("uninstall", c));
        let clean = fs::read_to_string(&f).unwrap();
        if c == "codex" {
            assert!(!clean.contains("agentgenome") && clean.contains("keep"));
        } else {
            assert_eq!(serde_json::from_str::<Value>(&clean).unwrap(), original);
        }
        assert!(!f.parent().unwrap().join("skills").exists());
    }
    assert!(!home.path().join("none").exists());
    let toml = home.path().join(".codex/config.toml");
    for text in [
        r#"[mcp_servers."\u0061gentgenome"]"#,
        "mcp_servers.agentgenome = { command = 'mine' }",
        "[mcp_servers]\nagentgenome={command='mine'}",
    ] {
        fs::write(&toml, text).unwrap();
        assert!(!run("install", "codex"));
        assert_eq!(fs::read_to_string(&toml).unwrap(), text);
    }
}
