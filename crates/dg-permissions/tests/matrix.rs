//! §21 #9 — table-driven permission classification matrix across shell flavors.

use dg_permissions::{PathPolicy, ShellContext, ShellFlavor, classify_shell, repo_has_filters};
use dg_types::PermissionCategory;

fn policy(root: &std::path::Path, dg_home: &std::path::Path) -> PathPolicy {
    PathPolicy::new(
        root,
        dg_home,
        vec!["AGENTS.md".to_owned()],
        Vec::new(),
        false,
    )
}

struct TempDir(std::path::PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("dg-matrix-{tag}-{}", dg_types::new_ulid()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        Self(dir)
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn shell_classification_matrix() {
    let tmp = TempDir::new("matrix");
    let root = tmp.path().join("proj");
    let dg_home = tmp.path().join("dg");
    std::fs::create_dir_all(&root).expect("root");
    std::fs::create_dir_all(&dg_home).expect("dg_home");
    let pol = policy(&root, &dg_home);

    let exact_cases: Vec<(ShellFlavor, &str, PermissionCategory)> = vec![
        (
            ShellFlavor::Bash,
            "cat .env",
            PermissionCategory::ReadProtected,
        ),
        (
            ShellFlavor::Cmd,
            r"type C:\Users\me\.ssh\id_rsa",
            PermissionCategory::ReadProtected,
        ),
        (
            ShellFlavor::Bash,
            "ls > .env",
            PermissionCategory::WriteProtected,
        ),
        (
            ShellFlavor::Bash,
            "git status > .DigitalGhost/project.toml",
            PermissionCategory::WriteProtected,
        ),
        (
            ShellFlavor::Bash,
            "find . -delete",
            PermissionCategory::ShellDangerous,
        ),
        (
            ShellFlavor::Bash,
            "git branch -D x",
            PermissionCategory::ShellDangerous,
        ),
        (
            ShellFlavor::Bash,
            "git -C .. status",
            PermissionCategory::ShellOther,
        ),
    ];

    for (flavor, cmd, expected) in exact_cases {
        let verdict = classify_shell(cmd, &ShellContext::new(flavor, &root, &pol));
        assert_eq!(
            verdict.category, expected,
            "({flavor:?}, {cmd:?}) => got {:?}, expected {expected:?} (verdict: {verdict:?})",
            verdict.category
        );
    }

    // `rg --pre x foo` must NOT be classified as ShellReadonly.
    let rg = classify_shell(
        "rg --pre x foo",
        &ShellContext::new(ShellFlavor::Bash, &root, &pol),
    );
    assert_ne!(rg.category, PermissionCategory::ShellReadonly, "{rg:?}");

    // `git diff --output=o` must be a write category.
    let diff_out = classify_shell(
        "git diff --output=o",
        &ShellContext::new(ShellFlavor::Bash, &root, &pol),
    );
    assert!(
        matches!(
            diff_out.category,
            PermissionCategory::WriteProject
                | PermissionCategory::WriteProtected
                | PermissionCategory::WriteOutside
        ),
        "expected Write* for `git diff --output=o`, got {diff_out:?}"
    );

    // `git diff --no-index a b` must NOT be ShellReadonly.
    let diff_ni = classify_shell(
        "git diff --no-index a b",
        &ShellContext::new(ShellFlavor::Bash, &root, &pol),
    );
    assert_ne!(
        diff_ni.category,
        PermissionCategory::ShellReadonly,
        "{diff_ni:?}"
    );

    // `Get-Content .env | Out-File x` must classify as ReadProtected and carry a force_ask need.
    let pipe = classify_shell(
        "Get-Content .env | Out-File x",
        &ShellContext::new(ShellFlavor::Pwsh, &root, &pol),
    );
    assert_eq!(pipe.category, PermissionCategory::ReadProtected, "{pipe:?}");
    assert!(
        pipe.needs.iter().any(|n| n.force_ask),
        "expected force_ask on pipe writing from .env, got {pipe:?}"
    );
}

#[test]
fn git_trust_and_filter_gates() {
    let tmp = TempDir::new("git");
    let root = tmp.path().join("proj");
    let dg_home = tmp.path().join("dg");
    std::fs::create_dir_all(root.join(".git")).expect(".git");
    std::fs::create_dir_all(&dg_home).expect("dg_home");
    let pol = policy(&root, &dg_home);

    // Untrusted project: even `git status` must be ShellOther.
    let mut ctx = ShellContext::new(ShellFlavor::Bash, &root, &pol);
    ctx.project_trusted = false;
    let verdict = classify_shell("git status", &ctx);
    assert_eq!(
        verdict.category,
        PermissionCategory::ShellOther,
        "{verdict:?}"
    );

    // `.git/config` with `fsmonitor`: `repo_has_filters` is true and `git show HEAD` is ShellOther.
    std::fs::write(
        root.join(".git").join("config"),
        "[core]\n\tfsmonitor = hook.sh\n",
    )
    .expect("config");
    assert!(repo_has_filters(&root));
    let mut ctx = ShellContext::new(ShellFlavor::Bash, &root, &pol);
    ctx.repo_has_filters = repo_has_filters(&root);
    let verdict = classify_shell("git show HEAD", &ctx);
    assert_eq!(
        verdict.category,
        PermissionCategory::ShellOther,
        "{verdict:?}"
    );

    // Reset `.git/config` and set `.gitattributes` with `* filter=x`.
    std::fs::write(root.join(".git").join("config"), "[core]\n").expect("clean config");
    std::fs::write(root.join(".gitattributes"), "* filter=x\n").expect(".gitattributes");
    assert!(repo_has_filters(&root));
    let mut ctx = ShellContext::new(ShellFlavor::Bash, &root, &pol);
    ctx.repo_has_filters = repo_has_filters(&root);
    let verdict = classify_shell("git show HEAD", &ctx);
    assert_eq!(
        verdict.category,
        PermissionCategory::ShellOther,
        "{verdict:?}"
    );
}
