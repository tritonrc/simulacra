use std::path::PathBuf;

use clap::Parser;
use simulacra_cli::{CliArgs, bootstrap};

#[test]
fn bootstrap_registers_the_configured_stop_hook() {
    let hook_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../simulacra-hooks/fixtures/pass-through.js");
    let hook_path = hook_path.to_str().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("simulacra.toml");
    std::fs::write(
        &config_path,
        format!(
            r#"
[project]
name = "stop-hook-test"

[agent_types.default]
model = "claude-sonnet-4-20250514"

[task]
entry_agent = "default"
task = "noop"

[[hooks.stop]]
name = "check-stop"
runtime = "js"
module = {hook_path:?}
"#
        ),
    )
    .unwrap();

    let args = CliArgs::try_parse_from([
        "simulacra",
        "--config",
        config_path.to_str().unwrap(),
        "--task",
        "noop",
    ])
    .unwrap();
    let bootstrap = bootstrap(&args).expect("the stop-hook configuration should bootstrap");
    assert_eq!(bootstrap.hook_names("stop"), ["check-stop"]);
}
