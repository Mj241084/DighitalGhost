//! Path normalization and path-based classification (§8.3, §8.4, §19.4).

use std::path::{Component, Path, PathBuf};

use dg_types::PermissionCategory;

/// Policy inputs for path resolution and classification.
#[derive(Debug, Clone)]
pub struct PathPolicy {
    /// Canonical project root (verbatim prefix stripped).
    pub project_root: PathBuf,
    /// Canonical `DG_HOME` (verbatim prefix stripped).
    pub dg_home: PathBuf,
    /// Lowercase comparison keys.
    pub project_key: String,
    pub dg_home_key: String,
    /// Additional project instruction file names (besides `AGENTS.md`).
    pub agents_md_names: Vec<String>,
    /// Extra protected patterns from `permissions.protected_paths_extra` (project-relative globs).
    pub protected_paths_extra: Vec<String>,
    /// Whether UNC paths are allowed (default false).
    pub allow_unc: bool,
}

impl PathPolicy {
    /// Builds a policy from project root and `DG_HOME`.
    #[must_use]
    pub fn new(
        project_root: &Path,
        dg_home: &Path,
        agents_md_names: Vec<String>,
        protected_paths_extra: Vec<String>,
        allow_unc: bool,
    ) -> Self {
        let project_root = canonical_or_lexical(project_root);
        let dg_home = canonical_or_lexical(dg_home);
        let project_key = key_of(&project_root);
        let dg_home_key = key_of(&dg_home);
        Self {
            project_root,
            dg_home,
            project_key,
            dg_home_key,
            agents_md_names,
            protected_paths_extra,
            allow_unc,
        }
    }
}

/// Canonicalizes an existing path (or lexically normalizes it when missing) and
/// strips the Windows verbatim prefix.
#[must_use]
pub fn canonical_or_lexical(path: &Path) -> PathBuf {
    match std::fs::canonicalize(path) {
        Ok(p) => strip_verbatim(&p),
        Err(_) => strip_verbatim(&lexical_normalize(path)),
    }
}

/// Strips `\\?\` (and converts `\\?\UNC\` to `\\`) from a Windows path.
#[must_use]
pub fn strip_verbatim(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        return PathBuf::from(rest);
    }
    path.to_path_buf()
}

/// Lowercase comparison key for a path.
#[must_use]
pub fn key_of(path: &Path) -> String {
    let s = path.to_string_lossy().replace('/', "\\");
    if cfg!(windows) { s.to_lowercase() } else { s }
}

/// Result of resolving a raw path argument.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedPath {
    /// Absolute display path preserving original casing.
    pub display: PathBuf,
    /// Lowercase canonical comparison key.
    pub key: String,
    pub exists: bool,
    pub in_project: bool,
    pub in_dg_home: bool,
    /// Non-empty when the path is rejected outright (reserved name, ADS, UNC).
    pub invalid: Option<String>,
}

impl ResolvedPath {
    /// Project-relative path with forward slashes when inside the project.
    #[must_use]
    pub fn relative_to_project(&self, policy: &PathPolicy) -> Option<String> {
        let rel = self
            .key
            .strip_prefix(&policy.project_key)?
            .trim_start_matches(['\\', '/']);
        Some(rel.replace('\\', "/"))
    }

    /// Display path relative to the project root when inside it.
    #[must_use]
    pub fn display_relative(&self, policy: &PathPolicy) -> String {
        let display = strip_verbatim(&self.display);
        match display.strip_prefix(&policy.project_root) {
            Ok(rel) => rel.to_string_lossy().replace('\\', "/"),
            Err(_) => display.to_string_lossy().into_owned(),
        }
    }
}

const RESERVED_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

fn is_reserved_component(component: &str) -> bool {
    let stem = component.split('.').next().unwrap_or(component).trim();
    RESERVED_NAMES.iter().any(|r| r.eq_ignore_ascii_case(stem))
}

fn has_ads(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    let rest = if bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic() {
        &raw[2..]
    } else {
        raw
    };
    rest.contains(':')
}

/// Lexically normalizes `.` and `..` without touching the filesystem.
#[must_use]
pub fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Resolves a raw path argument per §8.3: absolute, `.`/`..` resolved, symlinks and
/// junctions canonicalized (nearest existing ancestor for missing paths), verbatim
/// prefix stripped, lowercase key on Windows. Reserved names, ADS and UNC are rejected.
#[must_use]
pub fn resolve_path(raw: &str, cwd: &Path, policy: &PathPolicy) -> ResolvedPath {
    let trimmed = raw.trim();
    let mut result = ResolvedPath {
        display: PathBuf::new(),
        key: String::new(),
        exists: false,
        in_project: false,
        in_dg_home: false,
        invalid: None,
    };

    if trimmed.is_empty() {
        result.invalid = Some("empty path".to_owned());
        return result;
    }
    if (trimmed.starts_with(r"\\") || trimmed.starts_with("//")) && !policy.allow_unc {
        result.invalid = Some("UNC paths are not allowed".to_owned());
        return result;
    }
    if has_ads(trimmed) {
        result.invalid = Some("alternate data streams are not allowed".to_owned());
        return result;
    }

    let raw_path = Path::new(trimmed);
    let absolute = if raw_path.is_absolute() {
        raw_path.to_path_buf()
    } else {
        cwd.join(raw_path)
    };
    let normalized = lexical_normalize(&absolute);

    for comp in normalized.components() {
        if let Component::Normal(part) = comp {
            let text = part.to_string_lossy();
            if is_reserved_component(&text) {
                result.invalid = Some(format!("reserved device name: {text}"));
                return result;
            }
        }
    }

    // Canonicalize the nearest existing ancestor, then re-append missing components.
    let mut existing = normalized.clone();
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    while !existing.exists() {
        let Some(name) = existing.file_name().map(std::ffi::OsStr::to_os_string) else {
            break;
        };
        missing.push(name);
        if !existing.pop() {
            break;
        }
    }
    let mut display = match std::fs::canonicalize(&existing) {
        Ok(canon) => strip_verbatim(&canon),
        Err(_) => strip_verbatim(&existing),
    };
    for part in missing.iter().rev() {
        display.push(part);
    }

    let key = key_of(&display);
    let in_project = key == policy.project_key
        || key.starts_with(&format!("{}\\", policy.project_key))
        || key.starts_with(&format!("{}/", policy.project_key));
    let in_dg_home = key == policy.dg_home_key
        || key.starts_with(&format!("{}\\", policy.dg_home_key))
        || key.starts_with(&format!("{}/", policy.dg_home_key));

    result.display = display;
    result.key = key;
    result.exists = result.display.exists();
    result.in_project = in_project;
    result.in_dg_home = in_dg_home;
    result
}

fn build_matcher(patterns: &[String]) -> globset::GlobSet {
    let mut builder = globset::GlobSetBuilder::new();
    for pattern in patterns {
        if let Ok(glob) = globset::GlobBuilder::new(pattern)
            .case_insensitive(cfg!(windows))
            .literal_separator(false)
            .build()
        {
            builder.add(glob);
        }
    }
    builder
        .build()
        .unwrap_or_else(|_| globset::GlobSet::empty())
}

fn read_protected_patterns() -> Vec<String> {
    [
        "**/.env*",
        ".env*",
        "**/*.pem",
        "*.pem",
        "**/*.key",
        "*.key",
        "**/id_rsa*",
        "id_rsa*",
        "**/.ssh/**",
        ".ssh/**",
    ]
    .iter()
    .map(|s| (*s).to_owned())
    .collect()
}

/// True when the path matches the read-protected secret patterns (§8.4).
#[must_use]
pub fn is_read_protected(resolved: &ResolvedPath, policy: &PathPolicy) -> bool {
    let mut patterns = read_protected_patterns();
    patterns.extend(policy.protected_paths_extra.iter().cloned());
    let matcher = build_matcher(&patterns);
    let rel = resolved
        .relative_to_project(policy)
        .unwrap_or_else(|| resolved.key.replace('\\', "/"));
    if matcher.is_match(&rel) {
        return true;
    }
    let full = resolved.key.replace('\\', "/");
    matcher.is_match(&full)
}

/// True when the path matches the write-protected patterns (§8.4).
#[must_use]
pub fn is_write_protected(resolved: &ResolvedPath, policy: &PathPolicy) -> bool {
    let mut patterns = read_protected_patterns();
    patterns.extend(
        [
            "**/.git/**",
            ".git/**",
            "**/.DigitalGhost/**",
            ".DigitalGhost/**",
            "**/.agents/**",
            ".agents/**",
        ]
        .iter()
        .map(|s| (*s).to_owned()),
    );
    patterns.extend(policy.protected_paths_extra.iter().cloned());
    let matcher = build_matcher(&patterns);
    let rel = resolved
        .relative_to_project(policy)
        .unwrap_or_else(|| resolved.key.replace('\\', "/"));
    if matcher.is_match(&rel) {
        return true;
    }
    if resolved.in_project {
        // Root-level instruction files (AGENTS.md and configured names).
        let mut names = vec!["AGENTS.md".to_owned()];
        names.extend(policy.agents_md_names.iter().cloned());
        if names.iter().any(|n| n.eq_ignore_ascii_case(&rel)) {
            return true;
        }
    }
    let full = resolved.key.replace('\\', "/");
    matcher.is_match(&full)
}

/// True when the path is `<project>/.DigitalGhost/project.toml`.
#[must_use]
pub fn is_project_toml(resolved: &ResolvedPath, policy: &PathPolicy) -> bool {
    resolved
        .relative_to_project(policy)
        .is_some_and(|rel| rel.eq_ignore_ascii_case(".DigitalGhost/project.toml"))
}

/// Absolute prohibitions for file tools in every mode (§8.4, §27.7).
#[must_use]
pub fn write_forbidden_reason(resolved: &ResolvedPath, policy: &PathPolicy) -> Option<String> {
    if resolved.in_dg_home {
        return Some("paths inside DG_HOME are off-limits to file tools".to_owned());
    }
    if is_project_toml(resolved, policy) {
        return Some("project.toml cannot be modified by file tools".to_owned());
    }
    None
}

/// Read classification for a resolved path.
#[must_use]
pub fn classify_read(resolved: &ResolvedPath, policy: &PathPolicy) -> PermissionCategory {
    if is_read_protected(resolved, policy) {
        PermissionCategory::ReadProtected
    } else if resolved.in_project {
        PermissionCategory::ReadProject
    } else {
        PermissionCategory::ReadOutside
    }
}

/// Write classification for a resolved path (call [`write_forbidden_reason`] first).
#[must_use]
pub fn classify_write(resolved: &ResolvedPath, policy: &PathPolicy) -> PermissionCategory {
    if is_write_protected(resolved, policy) {
        PermissionCategory::WriteProtected
    } else if resolved.in_project {
        PermissionCategory::WriteProject
    } else {
        PermissionCategory::WriteOutside
    }
}

/// Returns true when a shell path argument is safe for the readonly-content vocabulary:
/// inside the project and not read-protected.
#[must_use]
pub fn shell_read_path_category(
    resolved: &ResolvedPath,
    policy: &PathPolicy,
) -> PermissionCategory {
    if resolved.invalid.is_some() {
        return PermissionCategory::ReadOutside;
    }
    if is_read_protected(resolved, policy) {
        PermissionCategory::ReadProtected
    } else if resolved.in_project {
        PermissionCategory::ReadProject
    } else {
        PermissionCategory::ReadOutside
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy_for(root: &Path) -> PathPolicy {
        let dg_home = root.join(".dg-home-test");
        PathPolicy::new(root, &dg_home, vec!["CLAUDE.md".into()], vec![], false)
    }

    #[test]
    fn normalizes_dotdot_ads_reserved_and_unc() {
        let root = std::env::temp_dir().join(format!("dg-path-{}", dg_types::new_short_id()));
        std::fs::create_dir_all(root.join("sub")).unwrap();
        let policy = policy_for(&root);

        let r = resolve_path("sub/../a.txt", &root, &policy);
        assert_eq!(r.display, canonical_or_lexical(&root).join("a.txt"));
        assert!(r.in_project);
        assert!(r.invalid.is_none());

        let ads = resolve_path("file.txt:stream", &root, &policy);
        assert!(ads.invalid.unwrap().contains("alternate data stream"));

        let reserved = resolve_path("CON", &root, &policy);
        assert!(reserved.invalid.unwrap().contains("reserved"));

        let unc = resolve_path(r"\\server\share\x", &root, &policy);
        assert!(unc.invalid.unwrap().contains("UNC"));

        let dg = resolve_path(
            &policy.dg_home.join("dg.db").to_string_lossy(),
            &root,
            &policy,
        );
        assert!(dg.in_dg_home);
    }

    #[test]
    fn classifies_protected_and_outside_paths() {
        let root = std::env::temp_dir().join(format!("dg-path-{}", dg_types::new_short_id()));
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir_all(root.join(".DigitalGhost")).unwrap();
        let policy = policy_for(&root);

        let env = resolve_path(".env", &root, &policy);
        assert_eq!(
            classify_read(&env, &policy),
            PermissionCategory::ReadProtected
        );
        assert_eq!(
            classify_write(&env, &policy),
            PermissionCategory::WriteProtected
        );

        let pem = resolve_path("certs/server.pem", &root, &policy);
        assert_eq!(
            classify_read(&pem, &policy),
            PermissionCategory::ReadProtected
        );

        let git = resolve_path(".git/config", &root, &policy);
        assert_eq!(
            classify_write(&git, &policy),
            PermissionCategory::WriteProtected
        );
        assert_eq!(
            classify_read(&git, &policy),
            PermissionCategory::ReadProject
        );

        let agents = resolve_path("AGENTS.md", &root, &policy);
        assert_eq!(
            classify_write(&agents, &policy),
            PermissionCategory::WriteProtected
        );
        let claude = resolve_path("CLAUDE.md", &root, &policy);
        assert_eq!(
            classify_write(&claude, &policy),
            PermissionCategory::WriteProtected
        );

        let toml = resolve_path(".DigitalGhost/project.toml", &root, &policy);
        assert!(write_forbidden_reason(&toml, &policy).is_some());
        assert_eq!(
            classify_write(&toml, &policy),
            PermissionCategory::WriteProtected
        );

        let outside = resolve_path("../outside.txt", &root, &policy);
        assert_eq!(
            classify_read(&outside, &policy),
            PermissionCategory::ReadOutside
        );
        assert_eq!(
            classify_write(&outside, &policy),
            PermissionCategory::WriteOutside
        );

        let src = resolve_path("src/main.rs", &root, &policy);
        assert_eq!(
            classify_read(&src, &policy),
            PermissionCategory::ReadProject
        );
        assert_eq!(
            classify_write(&src, &policy),
            PermissionCategory::WriteProject
        );
    }
}
