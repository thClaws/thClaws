//! `pip install` auto-activates `.venv`; the rewritten command must survive
//! spaces in the folder path and a POSIX `/bin/sh` without `source`.

use serde_json::json;
use thclaws_core::tools::{BashTool, Tool};

async fn run_in(dir_name: &str) -> String {
    // Not under /tmp: on Linux the Bash sandbox mounts its own empty /tmp,
    // so a fixture there is invisible to the command.
    let root = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let dir = root.path().join(dir_name);
    std::fs::create_dir_all(dir.join(".venv/bin")).unwrap();
    std::fs::write(dir.join(".venv/bin/activate"), "VENV_MARK=activated\n").unwrap();
    BashTool::default()
        .call(json!({
            "command": "echo pip install marker=$VENV_MARK",
            "cwd": dir.to_string_lossy(),
        }))
        .await
        .unwrap()
}

#[tokio::test]
async fn pip_install_activates_venv_in_folder_with_space() {
    let out = run_in("My Project").await;
    assert!(out.contains("marker=activated"), "got: {out}");
}

#[tokio::test]
async fn pip_install_activates_venv_without_source_builtin_in_plain_folder() {
    let out = run_in("plain").await;
    assert!(out.contains("marker=activated"), "got: {out}");
}

/// #255: a plain `python3` run uses the folder's existing `.venv`.
#[tokio::test]
async fn plain_python3_uses_an_existing_venv() {
    let root = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let dir = root.path().join("proj");
    std::fs::create_dir_all(dir.join(".venv/bin")).unwrap();
    std::fs::write(
        dir.join(".venv/bin/activate"),
        "export VENV_MARK=activated\n",
    )
    .unwrap();
    let out = BashTool::default()
        .call(json!({
            "command": "python3 -c \"import os; print('marker=' + os.environ.get('VENV_MARK', 'none'))\"",
            "cwd": dir.to_string_lossy(),
        }))
        .await
        .unwrap();
    assert!(out.contains("marker=activated"), "got: {out}");
}
