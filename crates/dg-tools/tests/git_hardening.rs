//! F4: a repo-local `.gitattributes` diff driver must never execute during a
//! read-only git invocation (§8.4, TBV 28).
//!
//! The fixture installs a `textconv` helper that writes a file; the hardened
//! command line (`--no-textconv` after the subcommand) must keep it from running.

#![cfg(all(windows, feature = "testing"))]

use std::path::Path;
use std::process::Command;

use dg_tools::ToolRegistry;
use dg_types::Mode;
use serde_json::json;

fn git_available() -> bool {
    Command::new("git")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

fn git(root: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(args)
        .current_dir(root)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Builds a repo whose `git diff` would run a repo-local `textconv` helper.
fn poisoned_repo(root: &Path) {
    std::fs::write(root.join("a.txt"), "one\n").expect("write a.txt");
    git(root, &["init", "-q"]);
    git(root, &["config", "user.email", "dg@example.com"]);
    git(root, &["config", "user.name", "DigitalGhost"]);
    git(root, &["add", "a.txt"]);
    git(root, &["commit", "-q", "-m", "init"]);
    std::fs::write(root.join("a.txt"), "two\n").expect("modify a.txt");
    std::fs::write(root.join(".gitattributes"), "*.txt diff=evil\n").expect(".gitattributes");
    let config = root.join(".git").join("config");
    let mut text = std::fs::read_to_string(&config).expect("read .git/config");
    text.push_str("[diff \"evil\"]\n\ttextconv = cmd /c echo pwned>pwned.txt\n");
    std::fs::write(&config, text).expect("write .git/config");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn git_textconv_never_runs_for_a_readonly_invocation() {
    if !git_available() {
        eprintln!("skipping: git is not installed");
        return;
    }
    let h = dg_tools::testing::harness(Mode::Safe).await;
    let root = h.ctx.project_root.clone();
    poisoned_repo(&root);

    let mut registry = ToolRegistry::new();
    dg_tools::shell_tools::register_shell_tools(&mut registry);

    // `git diff` is read-only here: `repo_has_filters` only looks for `filter=`/`fsmonitor`.
    let out = registry
        .execute(
            "shell_run",
            "call_git",
            json!({"command": "git diff"}),
            &h.ctx,
        )
        .await;
    assert!(!out.is_error, "{}", out.plain_text());
    assert!(
        !root.join("pwned.txt").exists(),
        "the textconv driver must not run: {}",
        out.plain_text()
    );

    // Proof the fixture is effective: the same repo without hardening does execute it.
    let raw = Command::new("git")
        .arg("diff")
        .current_dir(&root)
        .output()
        .expect("run raw git diff");
    assert!(
        root.join("pwned.txt").exists(),
        "the unhardened `git diff` must run textconv (status {:?}, stderr {})",
        raw.status.code(),
        String::from_utf8_lossy(&raw.stderr)
    );
    let _ = std::fs::remove_file(root.join("pwned.txt"));
}
