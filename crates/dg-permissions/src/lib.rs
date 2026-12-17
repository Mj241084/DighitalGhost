//! Permission engine, path normalization, and shell command classification (§8.3, §8.4).

pub mod engine;
pub mod path;
pub mod shell;

pub use engine::{
    AuthDecision, AuthOutcome, AuthRequest, PermissionEngine, Question, QuestionOption,
    rule_matches, wildcard_match,
};
pub use path::{
    PathPolicy, ResolvedPath, canonical_or_lexical, classify_read, classify_write, is_project_toml,
    is_read_protected, is_write_protected, key_of, lexical_normalize, resolve_path,
    shell_read_path_category, strip_verbatim, write_forbidden_reason,
};
pub use shell::{
    ShellContext, ShellFlavor, ShellVerdict, apply_git_hardening, classify_shell, git_base_args,
    git_content_args, git_exclude_pathspecs, git_hardening_env, repo_has_filters,
    rewrite_readonly_git, severity,
};
