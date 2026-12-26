//! §21 #9 — tool-level permission classification and protected-file filtering.

#![cfg(all(windows, feature = "testing"))]

use dg_tools::Tool;
use dg_tools::fs_tools::{GlobTool, GrepTool, ListDirTool, OutlineTool, RepoMapTool};
use dg_types::{Mode, PermissionCategory};
use serde_json::json;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn grep_protects_secret_files() {
    let h = dg_tools::testing::harness(Mode::Safe).await;
    let root = &h.ctx.project_root;
    std::fs::write(root.join(".env"), "TOKEN=SECRET_ENV\n").expect(".env");
    std::fs::write(root.join("server.pem"), "SECRET_PEM\n").expect("server.pem");
    std::fs::write(root.join("ok.txt"), "SECRET_OK\n").expect("ok.txt");

    // Direct grep against `.env` classifies as ReadProtected.
    let needs = GrepTool.classify(&json!({"pattern": "SECRET", "path": ".env"}), &h.ctx);
    assert!(
        needs
            .iter()
            .any(|n| n.category == PermissionCategory::ReadProtected),
        "expected ReadProtected for .env grep, got {needs:?}"
    );

    // Directory grep skips protected files and never leaks their contents.
    let out = GrepTool
        .run(json!({"pattern": "SECRET"}), h.ctx.clone())
        .await;
    let text = out.plain_text();
    assert!(!out.is_error, "{text}");
    assert!(
        text.contains("protected files skipped"),
        "expected notice of skipped protected files: {text}"
    );
    assert!(!text.contains("SECRET_ENV"), "leaked .env: {text}");
    assert!(!text.contains("SECRET_PEM"), "leaked server.pem: {text}");
    assert!(text.contains("SECRET_OK"), "missing ok.txt match: {text}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn search_and_outline_tools_classify_outside_paths() {
    let h = dg_tools::testing::harness(Mode::Safe).await;
    let outside = h.temp.path().join("outside");
    std::fs::create_dir_all(&outside).expect("outside dir");
    let outside_str = outside.display().to_string();

    for (name, needs) in [
        (
            "glob",
            GlobTool.classify(&json!({"pattern": "*.rs", "path": outside_str}), &h.ctx),
        ),
        (
            "list_dir",
            ListDirTool.classify(&json!({"path": outside_str}), &h.ctx),
        ),
        (
            "outline",
            OutlineTool.classify(&json!({"paths": [outside_str]}), &h.ctx),
        ),
        (
            "repo_map",
            RepoMapTool.classify(&json!({"path": outside_str}), &h.ctx),
        ),
    ] {
        assert!(
            needs
                .iter()
                .any(|n| n.category == PermissionCategory::ReadOutside),
            "{name} outside path must require ReadOutside, got {needs:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn junction_to_outside_is_not_followed_by_grep() {
    let h = dg_tools::testing::harness(Mode::Safe).await;
    let outside = h.temp.path().join("outside_j");
    std::fs::create_dir_all(&outside).expect("outside dir");
    std::fs::write(outside.join("leak.txt"), "OUTSIDE_SECRET_XYZ\n").expect("leak.txt");
    let link = h.ctx.project_root.join("escape_link");

    let status = std::process::Command::new("cmd")
        .args([
            "/C",
            "mklink",
            "/J",
            &link.display().to_string(),
            &outside.display().to_string(),
        ])
        .status()
        .expect("mklink");
    assert!(status.success(), "mklink /J failed");

    let out = GrepTool
        .run(json!({"pattern": "OUTSIDE_SECRET_XYZ"}), h.ctx.clone())
        .await;
    let text = out.plain_text();
    assert!(
        !text.contains("OUTSIDE_SECRET_XYZ"),
        "grep followed junction outside project root: {text}"
    );
}
