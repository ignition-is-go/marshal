use std::{fs, process::Command};

#[test]
fn legacy_switch_requires_opt_in_and_restores_original_config() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("config.toml");
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_marshal-codex"))
            .env("CODEX_HOME", home.path())
            .args(args)
            .status()
            .unwrap()
            .success()
    };
    let original = r#"model = "example"
[[hooks.SessionStart]]
matcher = "startup"
# >>> marshal (managed by marshal-shim codex-setup) >>>
[mcp_servers.marshal]
command = "marshal-shim"
env = { MARSHAL_DAEMON_ADDRESS = "ws://test:6155" }
# <<< marshal (managed by marshal-shim codex-setup) <<<
[other]
enabled = true
"#;
    fs::write(&path, original).unwrap();
    assert!(!run(&["setup"]));
    assert_eq!(fs::read_to_string(&path).unwrap(), original);
    assert!(run(&["setup", "--replace-shim"]));
    let installed = fs::read_to_string(&path).unwrap();
    let parsed: serde_json::Value = toml_edit::de::from_str(&installed).unwrap();
    assert_eq!(parsed["mcp_servers"]["marshal"]["args"][0], "mcp");
    assert_eq!(
        parsed["mcp_servers"]["marshal"]["env"]["MARSHAL_DAEMON_ADDRESS"],
        "ws://test:6155"
    );
    assert!(installed.contains(":session_start:1:0"));
    assert!(run(&["setup"]));
    assert_eq!(fs::read_to_string(&path).unwrap(), installed);
    assert!(run(&["uninstall"]));
    assert_eq!(fs::read_to_string(&path).unwrap(), original);
    let manual = "[mcp_servers.marshal]\ncommand = 'custom'\n";
    fs::write(&path, manual).unwrap();
    assert!(!run(&["setup", "--replace-shim"]));
    assert_eq!(fs::read_to_string(&path).unwrap(), manual);
    fs::remove_file(&path).unwrap();
    assert!(run(&["setup"]));
    assert!(run(&["uninstall"]));
    assert_eq!(fs::read_to_string(&path).unwrap(), "");
}
