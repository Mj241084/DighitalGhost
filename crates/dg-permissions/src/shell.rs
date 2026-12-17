//! Shell command classifier (§8.4): tokenizes per shell flavor, splits on
//! `&&`/`||`/`;`/`|`/newline, and classifies the worst segment.

use std::path::Path;
use std::sync::LazyLock;

use dg_types::{PermissionCategory, PermissionNeed};
use regex::Regex;

use crate::path::{PathPolicy, classify_write, resolve_path, shell_read_path_category};

/// Supported shell flavors for classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellFlavor {
    Pwsh,
    PowerShell,
    Cmd,
    Bash,
}

impl ShellFlavor {
    /// Parses a configured shell name.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name.to_ascii_lowercase().as_str() {
            "pwsh" => Self::Pwsh,
            "powershell" | "powershell.exe" | "pwsh.exe" => Self::PowerShell,
            "cmd" | "cmd.exe" => Self::Cmd,
            "bash" | "bash.exe" | "sh" => Self::Bash,
            _ => return None,
        })
    }

    /// Stable name.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Pwsh => "pwsh",
            Self::PowerShell => "powershell",
            Self::Cmd => "cmd",
            Self::Bash => "bash",
        }
    }
}

/// Inputs for shell classification.
pub struct ShellContext<'a> {
    pub flavor: ShellFlavor,
    pub cwd: &'a Path,
    pub policy: &'a PathPolicy,
    /// False until the project has been trusted (§27.7): all git commands ask.
    pub project_trusted: bool,
    /// True when `.gitattributes` or repo config defines filters (§8.4).
    pub repo_has_filters: bool,
}

impl<'a> ShellContext<'a> {
    /// Convenience constructor for a trusted project without filters.
    #[must_use]
    pub fn new(flavor: ShellFlavor, cwd: &'a Path, policy: &'a PathPolicy) -> Self {
        Self {
            flavor,
            cwd,
            policy,
            project_trusted: true,
            repo_has_filters: false,
        }
    }
}

/// Result of classifying a shell command.
#[derive(Debug, Clone, PartialEq)]
pub struct ShellVerdict {
    /// Worst category across all segments.
    pub category: PermissionCategory,
    pub summary: String,
    pub detail: String,
    pub risk_reason: Option<String>,
    pub rule_pattern: Option<String>,
    /// Individual requirements (may include several categories).
    pub needs: Vec<PermissionNeed>,
}

/// Severity ordering used to pick the worst segment.
#[must_use]
pub fn severity(cat: PermissionCategory) -> u8 {
    match cat {
        PermissionCategory::ReadProject
        | PermissionCategory::WriteProject
        | PermissionCategory::AgentSpawn
        | PermissionCategory::Web
        | PermissionCategory::ShellReadonly => 0,
        PermissionCategory::NetworkShell => 1,
        PermissionCategory::ReadProtected | PermissionCategory::ReadOutside => 2,
        PermissionCategory::ShellOther
        | PermissionCategory::ProcessPersistent
        | PermissionCategory::McpTool => 3,
        PermissionCategory::WriteProtected
        | PermissionCategory::WriteOutside
        | PermissionCategory::DestructiveWrite => 4,
        PermissionCategory::ShellDangerous => 5,
    }
}

/// Hardening flags prepended to every read-only git invocation (§8.4).
#[must_use]
pub fn git_base_args() -> Vec<String> {
    [
        "-c",
        "core.pager=cat",
        "-c",
        "diff.external=",
        "-c",
        "core.fsmonitor=false",
    ]
    .iter()
    .map(|s| (*s).to_owned())
    .collect()
}

/// Additional hardening flags valid only for diff/log/show/blame.
#[must_use]
pub fn git_content_args() -> Vec<String> {
    vec!["--no-ext-diff".to_owned(), "--no-textconv".to_owned()]
}

/// Pathspec exclusions that keep read-protected files out of git content output (§8.4).
#[must_use]
pub fn git_exclude_pathspecs() -> Vec<String> {
    [
        ":(exclude,glob)**/.env*",
        ":(exclude,glob)**/*.pem",
        ":(exclude,glob)**/*.key",
        ":(exclude,glob)**/id_rsa*",
        ":(exclude,glob)**/.ssh/**",
    ]
    .iter()
    .map(|s| (*s).to_owned())
    .collect()
}

/// Environment variables for read-only git invocations (§8.4).
#[must_use]
pub fn git_hardening_env() -> Vec<(&'static str, &'static str)> {
    vec![
        ("GIT_CONFIG_NOSYSTEM", "1"),
        ("GIT_PAGER", "cat"),
        ("GIT_OPTIONAL_LOCKS", "0"),
    ]
}

/// Rebuilds a git argv with hardening flags and protected-path exclusions.
/// `tokens` are the original tokens after `git`. Content flags come **after** the
/// subcommand, because git rejects `--no-ext-diff` before it (§8.4).
#[must_use]
pub fn apply_git_hardening(tokens: &[String]) -> Vec<String> {
    let mut out = vec!["git".to_owned()];
    out.extend(git_base_args());
    let sub_idx = tokens.iter().position(|t| !t.starts_with('-'));
    let sub = sub_idx.map_or("", |i| tokens[i].as_str());
    let content_reader = matches!(sub, "diff" | "show" | "log");
    match sub_idx {
        Some(i) => {
            out.extend(tokens[..=i].iter().cloned());
            if content_reader {
                out.extend(git_content_args());
            }
            out.extend(tokens[i + 1..].iter().cloned());
        }
        None => out.extend(tokens.iter().cloned()),
    }
    if content_reader {
        if !tokens.iter().any(|t| t == "--") {
            out.push("--".to_owned());
        }
        out.extend(git_exclude_pathspecs());
    }
    out
}

/// For a single plain read-only git invocation returns the hardened command line for `flavor`.
/// Returns `None` when the command is not a single git invocation (§8.4).
#[must_use]
pub fn rewrite_readonly_git(command: &str, flavor: ShellFlavor) -> Option<String> {
    let tokens = tokenize(command.trim(), flavor);
    if tokens.first().map(|t| normalize_command(t)).as_deref() != Some("git") {
        return None;
    }
    if tokens
        .iter()
        .any(|t| matches!(t.as_str(), "&&" | "||" | ";" | "|" | "&" | ">" | ">>" | "<"))
    {
        return None;
    }
    let argv = apply_git_hardening(&tokens[1..]);
    let quoted: Vec<String> = argv.iter().map(|a| quote_arg(a, flavor)).collect();
    Some(match flavor {
        ShellFlavor::Pwsh | ShellFlavor::PowerShell => format!("& {}", quoted.join(" ")),
        _ => quoted.join(" "),
    })
}

fn quote_arg(a: &str, flavor: ShellFlavor) -> String {
    match flavor {
        ShellFlavor::Pwsh | ShellFlavor::PowerShell => format!("'{}'", a.replace('\'', "''")),
        ShellFlavor::Bash => format!("'{}'", a.replace('\'', "'\\''")),
        ShellFlavor::Cmd => format!("\"{}\"", a.replace('"', "\\\"")),
    }
}

/// Detects repo-level filters that could execute code during `status`/`diff` (§8.4).
#[must_use]
pub fn repo_has_filters(project_root: &Path) -> bool {
    let mut candidates = vec![
        project_root.join(".gitattributes"),
        project_root.join(".git").join("info").join("attributes"),
    ];
    if let Ok(entries) = std::fs::read_dir(project_root) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() && path.join(".gitattributes").exists() {
                candidates.push(path.join(".gitattributes"));
            }
        }
    }
    for path in candidates {
        if let Ok(text) = std::fs::read_to_string(&path)
            && (text.contains("filter=") || text.contains("filter ="))
        {
            return true;
        }
    }
    if let Ok(config) = std::fs::read_to_string(project_root.join(".git").join("config")) {
        let lower = config.to_ascii_lowercase();
        if lower.contains("[filter \"") || lower.contains("fsmonitor") {
            return true;
        }
    }
    false
}

// ----------------------------------------------------------------------
// Dangerous patterns
// ----------------------------------------------------------------------

fn dangerous_patterns() -> &'static [(Regex, &'static str)] {
    static PATTERNS: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
        let raw: &[(&str, &str)] = &[
            (
                r"(?i)\brm\s+(-[a-z]*r[a-z]*f|-[a-z]*f[a-z]*r)\b",
                "recursive force delete",
            ),
            (r"(?i)\brm\s+(-r|-R|--recursive)\b", "recursive delete"),
            (
                r"(?i)\bremove-item\b[^\n]*-(recurse|r)\b",
                "recursive Remove-Item",
            ),
            (r"(?i)\bdel\s+/[sq]\b", "del with /s or /q"),
            (r"(?i)\b(rd|rmdir)\s+/s\b", "recursive rmdir"),
            (r"(?i)\bformat\s+[a-z]:", "disk format"),
            (r"(?i)\bgit\s+push\b[^\n]*(--force|-f)\b", "force push"),
            (r"(?i)\bgit\s+reset\s+--hard\b", "hard reset"),
            (r"(?i)\bgit\s+clean\b", "git clean"),
            (
                r"(?i)\bgit\s+branch\s+(-D|-d|--delete)\b",
                "branch deletion",
            ),
            (r"(?i)\bgit\s+tag\s+(-d|--delete)\b", "tag deletion"),
            (
                r"(?i)\b(curl|wget)\b[^\n|]*\|\s*(sh|bash|zsh)\b",
                "download piped to shell",
            ),
            (
                r"(?i)\b(iwr|irm|invoke-webrequest|invoke-restmethod)\b[^\n|]*\|\s*(iex|invoke-expression)\b",
                "download piped to Invoke-Expression",
            ),
            (r"(?i)-encodedcommand\b", "encoded PowerShell command"),
            (
                r"(?i)\b(shutdown|restart-computer|stop-computer)\b",
                "system power command",
            ),
            (r"(?i)\breg\s+delete\b", "registry deletion"),
            (r"(?i)\bset-executionpolicy\b", "execution policy change"),
            (r"(?i)\btakeown\b", "ownership change"),
        ];
        raw.iter()
            .map(|(p, reason)| {
                (
                    Regex::new(p).expect("built-in dangerous regex is valid"),
                    *reason,
                )
            })
            .collect()
    });
    &PATTERNS
}

fn dangerous_constructs() -> &'static Regex {
    static RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?i)(\$\(|`|@'|@"|\binvoke-expression\b|\biex\s)"#).expect("valid regex")
    });
    &RE
}

/// True when unquoted parentheses appear (subshells / PowerShell subexpressions).
fn has_unquoted_paren(input: &str) -> bool {
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            '\\' if in_double || in_single => {
                let _ = chars.next();
            }
            '(' | ')' if !in_single && !in_double => return true,
            _ => {}
        }
    }
    false
}

// ----------------------------------------------------------------------
// Tokenizer
// ----------------------------------------------------------------------

fn is_operator_start(chars: &[char], i: usize) -> Option<(String, usize)> {
    let c = chars[i];
    let next = chars.get(i + 1).copied();
    match c {
        '&' if next == Some('&') => Some(("&&".to_owned(), 2)),
        '|' if next == Some('|') => Some(("||".to_owned(), 2)),
        ';' | '\n' => Some((";".to_owned(), 1)),
        '|' => Some(("|".to_owned(), 1)),
        '&' => Some(("&".to_owned(), 1)),
        '>' => {
            if next == Some('>') {
                Some((">>".to_owned(), 2))
            } else {
                Some((">".to_owned(), 1))
            }
        }
        '<' => Some(("<".to_owned(), 1)),
        '2' | '*' if next == Some('>') => {
            if chars.get(i + 2) == Some(&'>') {
                Some((format!("{c}>>"), 3))
            } else if chars.get(i + 2) == Some(&'&') {
                Some((format!("{c}>&"), 3))
            } else {
                Some((format!("{c}>"), 2))
            }
        }
        _ => None,
    }
}

/// Tokenizes a shell command, keeping operators as separate tokens and stripping quotes.
fn tokenize(input: &str, flavor: ShellFlavor) -> Vec<String> {
    let chars: Vec<char> = input.chars().collect();
    let mut tokens: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut i = 0usize;

    let flush = |current: &mut String, tokens: &mut Vec<String>| {
        if !current.is_empty() {
            tokens.push(std::mem::take(current));
        }
    };

    while i < chars.len() {
        let c = chars[i];
        if in_single {
            if c == '\'' {
                in_single = false;
            } else {
                current.push(c);
            }
            i += 1;
            continue;
        }
        if in_double {
            if c == '"' {
                in_double = false;
                i += 1;
                continue;
            }
            if c == '\\'
                && flavor == ShellFlavor::Bash
                && let Some(&nc) = chars.get(i + 1)
            {
                current.push(nc);
                i += 2;
                continue;
            }
            current.push(c);
            i += 1;
            continue;
        }

        if c == '\'' {
            in_single = true;
            i += 1;
            continue;
        }
        if c == '"' {
            in_double = true;
            i += 1;
            continue;
        }
        if c == '#' && current.is_empty() {
            // Comment until end of line (bash/pwsh).
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if c.is_whitespace() && c != '\n' {
            flush(&mut current, &mut tokens);
            i += 1;
            continue;
        }
        if current.is_empty()
            && let Some((op, len)) = is_operator_start(&chars, i)
        {
            if op == "2>&" || op == "*>&" {
                // fd duplication like 2>&1: consume the fd digit and ignore.
                i += len;
                while i < chars.len() && (chars[i].is_ascii_digit() || chars[i] == '-') {
                    i += 1;
                }
                continue;
            }
            tokens.push(op);
            i += len;
            continue;
        }
        current.push(c);
        i += 1;
    }
    flush(&mut current, &mut tokens);
    tokens
}

fn split_segments(tokens: Vec<String>) -> Vec<Vec<String>> {
    let mut segments: Vec<Vec<String>> = vec![Vec::new()];
    for tok in tokens {
        match tok.as_str() {
            "&&" | "||" | ";" | "|" | "&" => segments.push(Vec::new()),
            _ => {
                if let Some(last) = segments.last_mut() {
                    last.push(tok);
                }
            }
        }
    }
    segments.retain(|s| !s.is_empty());
    segments
}

fn normalize_command(token: &str) -> String {
    let base = token.rsplit(['/', '\\']).next().unwrap_or(token);
    let lower = base.to_ascii_lowercase();
    lower.strip_suffix(".exe").unwrap_or(&lower).to_owned()
}

fn is_flag(token: &str) -> bool {
    token.starts_with('-') && token != "-"
}

fn pattern_for(command: &str, flavor: ShellFlavor) -> String {
    let tokens: Vec<String> = tokenize(command, flavor)
        .into_iter()
        .filter(|t| !matches!(t.as_str(), "&&" | "||" | ";" | "|" | "&" | ">" | ">>" | "<"))
        .collect();
    if tokens.is_empty() {
        return "*".to_owned();
    }
    let take = if tokens.len() > 1 && tokens[1].eq_ignore_ascii_case("run") {
        3
    } else {
        2
    };
    let prefix: Vec<&str> = tokens.iter().take(take).map(String::as_str).collect();
    format!("{}*", prefix.join(" "))
}

// ----------------------------------------------------------------------
// Classification
// ----------------------------------------------------------------------

fn readonly(summary: &str, detail: &str) -> PermissionNeed {
    PermissionNeed::new(PermissionCategory::ShellReadonly, summary, detail)
}

fn other(reason: &str, detail: &str) -> PermissionNeed {
    PermissionNeed::new(
        PermissionCategory::ShellOther,
        "shell command requires approval",
        detail,
    )
    .with_risk(reason)
}

fn dangerous(reason: &str, detail: &str) -> PermissionNeed {
    PermissionNeed::new(
        PermissionCategory::ShellDangerous,
        "dangerous shell command",
        detail,
    )
    .with_risk(reason)
}

fn network(detail: &str) -> PermissionNeed {
    PermissionNeed::new(
        PermissionCategory::NetworkShell,
        "network shell command",
        detail,
    )
    .with_risk("installs packages or downloads from the network")
}

fn path_need(category: PermissionCategory, summary: &str, detail: &str) -> PermissionNeed {
    PermissionNeed::new(category, summary, detail)
}

/// Classifies a shell command for the given flavor and context.
#[must_use]
pub fn classify_shell(command: &str, ctx: &ShellContext<'_>) -> ShellVerdict {
    let trimmed = command.trim();
    let pattern = pattern_for(trimmed, ctx.flavor);
    if trimmed.is_empty() {
        return ShellVerdict {
            category: PermissionCategory::ShellOther,
            summary: "empty shell command".to_owned(),
            detail: trimmed.to_owned(),
            risk_reason: Some("empty command".to_owned()),
            rule_pattern: Some(pattern),
            needs: vec![other("empty command", trimmed)],
        };
    }

    // Global dangerous patterns.
    if let Some((_, reason)) = dangerous_patterns()
        .iter()
        .find(|(re, _)| re.is_match(trimmed))
    {
        let need = dangerous(reason, trimmed).with_pattern(pattern.clone());
        return ShellVerdict {
            category: PermissionCategory::ShellDangerous,
            summary: "dangerous shell command".to_owned(),
            detail: trimmed.to_owned(),
            risk_reason: Some((*reason).to_owned()),
            rule_pattern: Some(pattern),
            needs: vec![need],
        };
    }
    // Unparseable constructs: $(), backticks, here-strings, Invoke-Expression, parentheses.
    if dangerous_constructs().is_match(trimmed) || has_unquoted_paren(trimmed) {
        let need = dangerous("unparseable shell construct", trimmed).with_pattern(pattern.clone());
        return ShellVerdict {
            category: PermissionCategory::ShellDangerous,
            summary: "unparseable shell construct".to_owned(),
            detail: trimmed.to_owned(),
            risk_reason: Some("unparseable shell construct".to_owned()),
            rule_pattern: Some(pattern),
            needs: vec![need],
        };
    }

    let tokens = tokenize(trimmed, ctx.flavor);
    let segments = split_segments(tokens);
    let mut needs: Vec<PermissionNeed> = Vec::new();
    for segment in &segments {
        needs.extend(classify_segment(segment, ctx));
    }
    if needs.is_empty() {
        needs.push(readonly("read-only shell command", trimmed));
    }
    for need in &mut needs {
        if need.rule_pattern.is_none() {
            need.rule_pattern = Some(pattern.clone());
        }
    }

    let worst = needs
        .iter()
        .max_by_key(|n| (severity(n.category), n.force_ask))
        .cloned()
        .unwrap_or_else(|| readonly("read-only shell command", trimmed));
    let summary = match worst.category {
        PermissionCategory::ShellReadonly => "read-only shell command".to_owned(),
        other => format!("shell command ({})", other.as_str()),
    };
    ShellVerdict {
        category: worst.category,
        summary,
        detail: trimmed.to_owned(),
        risk_reason: worst.risk_reason,
        rule_pattern: Some(pattern),
        needs,
    }
}

fn classify_segment(tokens: &[String], ctx: &ShellContext<'_>) -> Vec<PermissionNeed> {
    let mut needs = Vec::new();
    let mut cmd_tokens: Vec<String> = Vec::new();
    let mut i = 0usize;
    while i < tokens.len() {
        let tok = &tokens[i];
        match tok.as_str() {
            ">" | ">>" | "2>" | "2>>" | "*>" | "&>" => {
                if let Some(dest) = tokens.get(i + 1) {
                    needs.push(classify_redirect(dest, ctx));
                    i += 2;
                } else {
                    needs.push(other("redirect without destination", &tokens.join(" ")));
                    i += 1;
                }
                continue;
            }
            "<" => {
                if let Some(src) = tokens.get(i + 1) {
                    needs.push(classify_input_redirect(src, ctx));
                    i += 2;
                } else {
                    needs.push(other("input redirect without source", &tokens.join(" ")));
                    i += 1;
                }
                continue;
            }
            _ => {}
        }
        cmd_tokens.push(tok.clone());
        i += 1;
    }

    if cmd_tokens.is_empty() {
        return needs;
    }
    let cmd = normalize_command(&cmd_tokens[0]);
    let args: Vec<String> = cmd_tokens[1..].to_vec();
    let detail = cmd_tokens.join(" ");

    let mut segment_needs = classify_command(&cmd, &args, &detail, ctx);
    needs.append(&mut segment_needs);
    needs
}

fn classify_redirect(dest: &str, ctx: &ShellContext<'_>) -> PermissionNeed {
    if dest.starts_with('$') || dest.contains('`') || dest.contains("$(") {
        return other("unparseable redirect destination", dest);
    }
    let resolved = resolve_path(dest, ctx.cwd, ctx.policy);
    if let Some(invalid) = &resolved.invalid {
        return other(&format!("invalid redirect destination: {invalid}"), dest);
    }
    let category = classify_write(&resolved, ctx.policy);
    let rel = resolved.display_relative(ctx.policy);
    path_need(category, &format!("redirect output to {rel}"), dest).always_ask()
}

fn classify_input_redirect(src: &str, ctx: &ShellContext<'_>) -> PermissionNeed {
    if src.starts_with('$') || src.contains('`') || src.contains("$(") {
        return other("unparseable input redirect", src);
    }
    let resolved = resolve_path(src, ctx.cwd, ctx.policy);
    if let Some(invalid) = &resolved.invalid {
        return other(&format!("invalid input redirect: {invalid}"), src);
    }
    let category = shell_read_path_category(&resolved, ctx.policy);
    match category {
        PermissionCategory::ReadProject => readonly("read-only shell command", src),
        other_cat => path_need(
            other_cat,
            &format!("read from {}", resolved.display_relative(ctx.policy)),
            src,
        ),
    }
}

fn classify_command(
    cmd: &str,
    args: &[String],
    detail: &str,
    ctx: &ShellContext<'_>,
) -> Vec<PermissionNeed> {
    match cmd {
        // -------------------- simple readonly listing/navigation --------------------
        "ls" | "dir" | "pwd" | "where" | "echo" | "printf" | "get-childitem" | "gci"
        | "get-location" | "gl" | "cd" | "set-location" | "sl" | "chdir" | "write-output"
        | "write-host" | "whoami" | "hostname" | "ver" | "uname" | "which" => {
            classify_listing(cmd, args, detail, ctx)
        }
        // -------------------- content readers (safe-path condition) --------------------
        "cat" | "type" | "get-content" | "gc" | "more" | "rg" | "select-string" | "sls"
        | "findstr" => classify_content_reader(cmd, args, detail, ctx),
        // -------------------- git --------------------
        "git" => classify_git(args, detail, ctx),
        // -------------------- find --------------------
        "find" => classify_find(args, detail, ctx),
        // -------------------- sort --------------------
        "sort" => classify_sort(args, detail, ctx),
        // -------------------- writers via cmdlets --------------------
        "tee" | "tee-object" | "out-file" | "set-content" | "add-content" => {
            classify_writer_cmdlet(cmd, args, detail, ctx)
        }
        // -------------------- network --------------------
        "pip" | "pip3" | "npm" | "pnpm" | "yarn" | "npx" | "curl" | "wget" | "iwr" | "irm"
        | "invoke-webrequest" | "invoke-restmethod" => vec![network(detail)],
        "cargo" => {
            if args.first().is_some_and(|a| {
                matches!(
                    a.as_str(),
                    "install" | "add" | "update" | "publish" | "login"
                )
            }) {
                vec![network(detail)]
            } else {
                vec![other("cargo command is not read-only", detail)]
            }
        }
        _ => vec![other("command is not in the read-only allowlist", detail)],
    }
}

fn classify_listing(
    cmd: &str,
    args: &[String],
    detail: &str,
    ctx: &ShellContext<'_>,
) -> Vec<PermissionNeed> {
    let allowed_flags: &[&str] = match cmd {
        "ls" => &[
            "-l",
            "-a",
            "-la",
            "-al",
            "-h",
            "-r",
            "-R",
            "-1",
            "-A",
            "-d",
            "-F",
            "-t",
            "-S",
            "--all",
            "--human-readable",
            "--recursive",
            "--color=auto",
            "--color=never",
            "--color",
        ],
        "dir" => &["/b", "/a", "/s", "/w", "/p", "/o", "/q", "/-c", "/n", "/x"],
        "get-childitem" | "gci" => &[
            "-recurse",
            "-force",
            "-name",
            "-file",
            "-directory",
            "-path",
            "-filter",
            "-depth",
            "-hidden",
            "-readonly",
            "-system",
        ],
        "where" => &["/r", "/q", "/f", "/t"],
        _ => &[],
    };
    let value_flags: &[&str] = match cmd {
        "get-childitem" | "gci" => &["-path", "-filter", "-depth"],
        _ => &[],
    };

    let mut needs: Vec<PermissionNeed> = Vec::new();
    let mut i = 0usize;
    while i < args.len() {
        let arg = &args[i];
        let lower = arg.to_ascii_lowercase();
        if is_flag(arg) || (cmd == "dir" && arg.starts_with('/')) {
            if cmd == "dir"
                && arg.starts_with('/')
                && arg.len() > 1
                && !allowed_flags.contains(&lower.as_str())
            {
                // `dir /x` style flags: allow known list, else other.
                if !allowed_flags.contains(&lower.as_str()) {
                    return vec![other("unsupported dir flag", detail)];
                }
            }
            if !allowed_flags.contains(&lower.as_str()) {
                // Allow --color=always/never/auto forms.
                if lower.starts_with("--color=") {
                    i += 1;
                    continue;
                }
                return vec![other("unsupported flag for read-only command", detail)];
            }
            if value_flags.contains(&lower.as_str()) {
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        // Path argument.
        if arg.starts_with('$') || arg.contains('`') {
            return vec![other("unparseable path argument", detail)];
        }
        let resolved = resolve_path(arg, ctx.cwd, ctx.policy);
        if let Some(invalid) = &resolved.invalid {
            return vec![other(&format!("invalid path: {invalid}"), detail)];
        }
        let cat = shell_read_path_category(&resolved, ctx.policy);
        match cat {
            PermissionCategory::ReadProject => {}
            other_cat => needs.push(path_need(
                other_cat,
                &format!("list {}", resolved.display_relative(ctx.policy)),
                arg,
            )),
        }
        i += 1;
    }
    if needs.is_empty() {
        needs.push(readonly("read-only shell command", detail));
    }
    needs
}

fn classify_content_reader(
    cmd: &str,
    args: &[String],
    detail: &str,
    ctx: &ShellContext<'_>,
) -> Vec<PermissionNeed> {
    let (allowed_flags, value_flags): (&[&str], &[&str]) = match cmd {
        "cat" => (&["-n", "-b", "-s", "-E", "-T", "-A", "--number"], &[]),
        "type" => (&[], &[]),
        "more" => (&["/s", "/p"], &[]),
        "get-content" | "gc" => (
            &[
                "-raw",
                "-wait",
                "-force",
                "-asbytestream",
                "-path",
                "-literalpath",
                "-encoding",
                "-totalcount",
                "-head",
                "-tail",
                "-first",
                "-last",
                "-readcount",
                "-erroraction",
                "-delimiter",
            ],
            &[
                "-path",
                "-literalpath",
                "-encoding",
                "-totalcount",
                "-head",
                "-tail",
                "-first",
                "-last",
                "-readcount",
                "-erroraction",
                "-delimiter",
            ],
        ),
        "rg" => (
            &[
                "-n",
                "--line-number",
                "-i",
                "--ignore-case",
                "-s",
                "--case-sensitive",
                "-l",
                "--files-with-matches",
                "-c",
                "--count",
                "--count-matches",
                "-F",
                "--fixed-strings",
                "-E",
                "--extended-regexp",
                "-P",
                "--pcre2",
                "-w",
                "--word-regexp",
                "-v",
                "--invert-match",
                "-H",
                "--with-filename",
                "--no-heading",
                "--heading",
                "-N",
                "--no-line-number",
                "-o",
                "--only-matching",
                "-q",
                "--quiet",
                "--hidden",
                "--no-ignore",
                "--no-ignore-vcs",
                "--follow",
                "-u",
                "--unrestricted",
                "-a",
                "--text",
                "--color=never",
                "--color=auto",
                "--color=always",
                "-U",
                "--multiline",
                "-A",
                "-B",
                "-C",
                "-g",
                "--glob",
                "-t",
                "--type",
                "-T",
                "--type-not",
                "-e",
                "--regexp",
                "-f",
                "--file",
                "-m",
                "--max-count",
                "--max-columns",
                "--max-depth",
                "-d",
                "--sort",
                "--sortr",
                "--trim",
                "--no-messages",
                "--stats",
                "--json",
                "--vimgrep",
                "--files",
                "--type-list",
                "--debug",
                "--trace",
                "--version",
                "--help",
            ],
            &[
                "-A",
                "-B",
                "-C",
                "-g",
                "--glob",
                "-t",
                "--type",
                "-T",
                "--type-not",
                "-e",
                "--regexp",
                "-f",
                "--file",
                "-m",
                "--max-count",
                "--max-columns",
                "--max-depth",
                "-d",
                "--sort",
                "--sortr",
                "--color",
                "--type-add",
                "--engine",
            ],
        ),
        "select-string" | "sls" => (
            &[
                "-pattern",
                "-path",
                "-literalpath",
                "-simplematch",
                "-casesensitive",
                "-quiet",
                "-list",
                "-allmatches",
                "-notmatch",
                "-context",
                "-encoding",
                "-erroraction",
                "-exclude",
                "-include",
            ],
            &[
                "-pattern",
                "-path",
                "-literalpath",
                "-context",
                "-encoding",
                "-erroraction",
                "-exclude",
                "-include",
            ],
        ),
        "findstr" => (
            &[
                "/i", "/s", "/n", "/b", "/e", "/l", "/r", "/m", "/o", "/p", "/v", "/x",
            ],
            &["/f", "/c"],
        ),
        _ => (&[], &[]),
    };

    let mut needs: Vec<PermissionNeed> = Vec::new();
    let mut i = 0usize;
    while i < args.len() {
        let arg = &args[i];
        let lower = arg.to_ascii_lowercase();
        // Explicitly unsafe flags.
        if lower == "--pre" || lower.starts_with("--pre=") {
            return vec![other("rg --pre executes a command", detail)];
        }
        if lower == "-f" && cmd == "rg" {
            return vec![other("rg -f reads a pattern file", detail)];
        }
        if is_flag(arg) || (cmd == "findstr" && arg.starts_with('/')) {
            if cmd == "findstr" && arg.starts_with('/') && !arg.starts_with("//") {
                let prefix = arg.split(':').next().unwrap_or(arg).to_ascii_lowercase();
                if allowed_flags.contains(&prefix.as_str()) {
                    if prefix == "/f" {
                        let file = arg.split_once(':').map(|(_, v)| v).unwrap_or("");
                        if !file.is_empty() {
                            needs.push(classify_read_arg(file, detail, ctx));
                        }
                    } else if prefix == "/c" {
                        // /c:literal pattern, not a path.
                    }
                    i += 1;
                    continue;
                }
                return vec![other("unsupported findstr flag", detail)];
            }
            let flag_name = lower.split('=').next().unwrap_or(&lower).to_owned();
            if !allowed_flags.contains(&flag_name.as_str()) {
                return vec![other("unsupported flag for read-only command", detail)];
            }
            if value_flags.contains(&flag_name.as_str()) && !arg.contains('=') {
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        // Path (or pattern token for rg/select-string/findstr — harmless if non-existent).
        if arg == "-" || arg.starts_with('$') || arg.contains('`') {
            return vec![other("unparseable path argument", detail)];
        }
        needs.push(classify_read_arg(arg, detail, ctx));
        i += 1;
    }

    let mut out: Vec<PermissionNeed> = Vec::new();
    for need in needs {
        if need.category != PermissionCategory::ReadProject {
            out.push(need);
        }
    }
    if out.is_empty() {
        out.push(readonly("read-only shell command", detail));
    }
    out
}

fn classify_read_arg(arg: &str, detail: &str, ctx: &ShellContext<'_>) -> PermissionNeed {
    let resolved = resolve_path(arg, ctx.cwd, ctx.policy);
    if let Some(invalid) = &resolved.invalid {
        return other(&format!("invalid path: {invalid}"), detail);
    }
    let cat = shell_read_path_category(&resolved, ctx.policy);
    match cat {
        PermissionCategory::ReadProject => readonly("read-only shell command", detail),
        other_cat => path_need(
            other_cat,
            &format!("read {}", resolved.display_relative(ctx.policy)),
            arg,
        ),
    }
}

fn classify_find(args: &[String], detail: &str, ctx: &ShellContext<'_>) -> Vec<PermissionNeed> {
    let mut needs: Vec<PermissionNeed> = Vec::new();
    let mut iter = args.iter();
    let mut in_expression = false;
    while let Some(arg) = iter.next() {
        let lower = arg.to_ascii_lowercase();
        match lower.as_str() {
            "-delete" | "-exec" | "-execdir" | "-ok" | "-okdir" | "-fprint" | "-fprint0"
            | "-fls" => {
                return vec![dangerous("find with destructive or exec action", detail)];
            }
            "-name" | "-iname" | "-path" | "-ipath" | "-type" | "-mtime" | "-size"
            | "-maxdepth" | "-mindepth" | "-newer" | "-print" | "-print0" | "-o" | "-or" | "-a"
            | "-and" | "-not" | "!" | "-regex" | "-iregex" => {
                in_expression = true;
                // Skip the option value for value-taking predicates.
                if matches!(
                    lower.as_str(),
                    "-name"
                        | "-iname"
                        | "-path"
                        | "-ipath"
                        | "-type"
                        | "-mtime"
                        | "-size"
                        | "-maxdepth"
                        | "-mindepth"
                        | "-newer"
                        | "-regex"
                        | "-iregex"
                ) {
                    let _ = iter.next();
                }
            }
            _ => {
                if arg.starts_with('-') {
                    return vec![other("unsupported find flag", detail)];
                }
                if !in_expression {
                    needs.push(classify_read_arg(arg, detail, ctx));
                }
            }
        }
    }
    if needs
        .iter()
        .all(|n| n.category == PermissionCategory::ReadProject)
    {
        vec![readonly("read-only shell command", detail)]
    } else {
        needs
    }
}

fn classify_sort(args: &[String], detail: &str, ctx: &ShellContext<'_>) -> Vec<PermissionNeed> {
    let mut i = 0usize;
    while i < args.len() {
        let arg = &args[i];
        if arg == "-o" || arg == "--output" {
            if let Some(dest) = args.get(i + 1) {
                return vec![classify_redirect(dest, ctx)];
            }
            return vec![other("sort -o without destination", detail)];
        }
        if let Some(dest) = arg.strip_prefix("--output=") {
            return vec![classify_redirect(dest, ctx)];
        }
        i += 1;
    }
    vec![other("sort is not in the read-only allowlist", detail)]
}

fn classify_writer_cmdlet(
    cmd: &str,
    args: &[String],
    detail: &str,
    ctx: &ShellContext<'_>,
) -> Vec<PermissionNeed> {
    let path_flags: &[&str] = match cmd {
        "tee" | "tee-object" => &[],
        _ => &[
            "-filepath",
            "-path",
            "-literalpath",
            "-value",
            "-inputobject",
        ],
    };
    let mut dest: Option<String> = None;
    let mut i = 0usize;
    while i < args.len() {
        let arg = &args[i];
        let lower = arg.to_ascii_lowercase();
        if is_flag(arg) {
            if path_flags.contains(&lower.as_str())
                && let Some(value) = args.get(i + 1)
            {
                if matches!(lower.as_str(), "-filepath" | "-path" | "-literalpath") {
                    dest = Some(value.clone());
                }
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        if dest.is_none() {
            dest = Some(arg.clone());
        }
        i += 1;
    }
    match dest {
        Some(dest) => vec![classify_redirect(&dest, ctx)],
        None => vec![other("write cmdlet without destination", detail)],
    }
}

fn classify_git(args: &[String], detail: &str, ctx: &ShellContext<'_>) -> Vec<PermissionNeed> {
    if !ctx.project_trusted {
        return vec![other("git commands require a trusted project", detail)];
    }
    if ctx.repo_has_filters {
        return vec![other(
            "repository defines filters; git commands are escalated",
            detail,
        )];
    }
    let sub = match args.first() {
        None => return vec![readonly("read-only shell command", detail)],
        // A global flag before the subcommand either means "read-only"
        // (`--version`/`--help`) or escalates; none may be skipped over.
        Some(first) if first.starts_with('-') => {
            let lower = first.to_ascii_lowercase();
            match lower.as_str() {
                "--version" | "--help" | "-h" => {
                    return vec![readonly("read-only shell command", detail)];
                }
                "-c" | "-C" | "--git-dir" | "--work-tree" | "--exec-path" | "--namespace"
                | "--config-env" => {
                    return vec![other(
                        "git global option changes configuration or paths",
                        detail,
                    )];
                }
                _ => return vec![other("unsupported git global flag", detail)],
            }
        }
        Some(first) => first.to_ascii_lowercase(),
    };
    let rest: Vec<String> = args[1..].to_vec();

    match sub.as_str() {
        "status" => {
            let (flags, paths) = split_git_args(&rest);
            let allowed = [
                "--porcelain",
                "--porcelain=v1",
                "--porcelain=v2",
                "-s",
                "--short",
                "-b",
                "--branch",
                "-z",
                "--untracked-files=all",
                "--untracked-files=normal",
                "--untracked-files=no",
                "--ignored",
                "--no-color",
                "--show-stash",
            ];
            for f in &flags {
                let lower = f.to_ascii_lowercase();
                if !allowed.contains(&lower.as_str()) {
                    return vec![other("unsupported git status flag", detail)];
                }
            }
            let _ = paths;
            vec![readonly("read-only shell command", detail)]
        }
        "diff" | "show" | "log" | "blame" => {
            let mut needs: Vec<PermissionNeed> = Vec::new();
            let mut paths: Vec<String> = Vec::new();
            let mut j = 0usize;
            let mut after_dashdash = false;
            while j < rest.len() {
                let arg = &rest[j];
                if after_dashdash {
                    paths.push(arg.clone());
                    j += 1;
                    continue;
                }
                if arg == "--" {
                    after_dashdash = true;
                    j += 1;
                    continue;
                }
                if let Some(dest) = arg.strip_prefix("--output=") {
                    needs.push(classify_redirect(dest, ctx));
                    j += 1;
                    continue;
                }
                if arg == "--output" {
                    if let Some(dest) = rest.get(j + 1) {
                        needs.push(classify_redirect(dest, ctx));
                        j += 2;
                    } else {
                        return vec![other("git --output without destination", detail)];
                    }
                    continue;
                }
                if arg.eq_ignore_ascii_case("--no-index") {
                    return vec![other("git --no-index reads arbitrary files", detail)];
                }
                if arg.eq_ignore_ascii_case("--ext-diff") || arg.eq_ignore_ascii_case("--textconv")
                {
                    return vec![other("git external diff drivers are not allowed", detail)];
                }
                if arg.starts_with('-') {
                    if !git_content_flag_allowed(&sub, arg) {
                        return vec![other("unsupported git flag", detail)];
                    }
                    if git_flag_takes_value(arg) && !arg.contains('=') {
                        j += 2;
                    } else {
                        j += 1;
                    }
                    continue;
                }
                // Positional: revision or path. Treat as path only when it resolves
                // inside the project or looks like a path; otherwise it's a rev.
                if looks_like_path(arg) {
                    paths.push(arg.clone());
                }
                j += 1;
            }
            for p in &paths {
                let resolved = resolve_path(p, ctx.cwd, ctx.policy);
                if let Some(invalid) = &resolved.invalid {
                    return vec![other(&format!("invalid path: {invalid}"), detail)];
                }
                let cat = shell_read_path_category(&resolved, ctx.policy);
                match cat {
                    PermissionCategory::ReadProject => {}
                    other_cat => needs.push(path_need(
                        other_cat,
                        &format!("read {} via git", resolved.display_relative(ctx.policy)),
                        p,
                    )),
                }
            }
            if needs.is_empty() {
                needs.push(readonly("read-only shell command", detail));
            }
            needs
        }
        "rev-parse" | "ls-files" => {
            let allowed = [
                "--abbrev-ref",
                "--show-toplevel",
                "--git-dir",
                "--is-inside-work-tree",
                "--short",
                "--cached",
                "--others",
                "--exclude-standard",
                "--modified",
                "--deleted",
                "--full-name",
                "--show-prefix",
                "--verify",
                "--quiet",
                "--symbolic-full-name",
                "--symbolic-ref",
                "--abbrev-commit",
                "--count-objects",
            ];
            for arg in &rest {
                if arg.starts_with('-') {
                    let lower = arg.to_ascii_lowercase();
                    if !allowed.contains(&lower.as_str()) {
                        return vec![other("unsupported git flag", detail)];
                    }
                }
            }
            vec![readonly("read-only shell command", detail)]
        }
        "branch" | "tag" => {
            let allowed = [
                "--list",
                "-a",
                "-r",
                "-v",
                "-vv",
                "--show-current",
                "--all",
                "--remotes",
                "--verbose",
                "--no-color",
                "--color=never",
                "--merged",
                "--no-merged",
                "--contains",
                "--no-contains",
                "--sort=-committerdate",
                "--sort=refname",
            ];
            for arg in &rest {
                let lower = arg.to_ascii_lowercase();
                if matches!(
                    lower.as_str(),
                    "-d" | "-D"
                        | "--delete"
                        | "-m"
                        | "-M"
                        | "--move"
                        | "-f"
                        | "--force"
                        | "-c"
                        | "-C"
                        | "-u"
                        | "--set-upstream-to"
                        | "-t"
                        | "--track"
                ) {
                    return vec![dangerous("git branch/tag modification", detail)];
                }
                if arg.starts_with('-') {
                    if !allowed.contains(&lower.as_str()) {
                        return vec![other("unsupported git branch/tag flag", detail)];
                    }
                } else {
                    // Positional argument creates or deletes a branch/tag.
                    return vec![other("git branch/tag with positional argument", detail)];
                }
            }
            vec![readonly("read-only shell command", detail)]
        }
        _ => vec![other("git subcommand requires approval", detail)],
    }
}

fn split_git_args(rest: &[String]) -> (Vec<String>, Vec<String>) {
    let mut flags = Vec::new();
    let mut paths = Vec::new();
    let mut after_dashdash = false;
    for arg in rest {
        if arg == "--" {
            after_dashdash = true;
            continue;
        }
        if after_dashdash {
            paths.push(arg.clone());
        } else if arg.starts_with('-') {
            flags.push(arg.clone());
        } else {
            paths.push(arg.clone());
        }
    }
    (flags, paths)
}

fn git_content_flag_allowed(sub: &str, flag: &str) -> bool {
    let lower = flag.to_ascii_lowercase();
    let name = lower.split('=').next().unwrap_or(&lower);
    let common = [
        "--stat",
        "--name-only",
        "--name-status",
        "--cached",
        "--staged",
        "--no-color",
        "--color=never",
        "--word-diff",
        "--check",
        "--quiet",
        "--exit-code",
        "--summary",
        "--shortstat",
        "--numstat",
        "--raw",
        "--no-renames",
        "--find-renames",
        "--patch",
        "-p",
        "-w",
        "--ignore-space-change",
        "--ignore-all-space",
        "--stat-width",
        "--diff-filter",
        "--since",
        "--until",
        "--author",
        "--oneline",
        "--max-count",
        "-n",
        "--pretty",
        "--format",
        "--abbrev-commit",
        "--graph",
        "--decorate",
        "--follow",
        "--no-merges",
        "--first-parent",
        "--reverse",
        "--date",
        "--relative",
        "--no-prefix",
        "--full-index",
        "--binary",
        "--compact-summary",
        "--dirstat",
        "--color-moved",
        "--unified",
        "-U",
        "--function-context",
        "-W",
        "--line-porcelain",
        "--porcelain",
        "--incremental",
        "--show-name",
        "--show-number",
        "--show-email",
        "--root",
        "--contents",
        "-L",
    ];
    if common.contains(&name) {
        return true;
    }
    // Short numeric flags like -U3, -n5, -L10,20.
    if let Some(rest) = lower.strip_prefix("-u")
        && rest.chars().all(|c| c.is_ascii_digit())
    {
        return true;
    }
    if let Some(rest) = lower.strip_prefix("-n")
        && rest.chars().all(|c| c.is_ascii_digit())
    {
        return true;
    }
    sub == "blame" && lower.starts_with("-l")
}

fn git_flag_takes_value(flag: &str) -> bool {
    let lower = flag.to_ascii_lowercase();
    let name = lower.split('=').next().unwrap_or(&lower);
    matches!(
        name,
        "--unified"
            | "--diff-filter"
            | "--since"
            | "--until"
            | "--author"
            | "--max-count"
            | "-n"
            | "--pretty"
            | "--format"
            | "--date"
            | "--stat-width"
            | "-L"
            | "--contents"
    )
}

fn looks_like_path(arg: &str) -> bool {
    arg.contains('/') || arg.contains('\\') || arg.starts_with('.') || arg.starts_with(':')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::path::PathPolicy;
    use std::path::PathBuf;

    struct Fixture {
        root: PathBuf,
        policy: PathPolicy,
    }

    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!("dg-shell-{}", dg_types::new_short_id()));
            std::fs::create_dir_all(root.join("src")).unwrap();
            std::fs::create_dir_all(root.join(".git")).unwrap();
            std::fs::create_dir_all(root.join(".DigitalGhost")).unwrap();
            std::fs::write(root.join(".env"), "SECRET=1").unwrap();
            std::fs::write(root.join("src").join("main.rs"), "fn main() {}").unwrap();
            std::fs::write(root.join("certs.pem"), "pem").unwrap();
            let dg_home = root.join(".dg-home");
            let policy = PathPolicy::new(&root, &dg_home, vec![], vec![], false);
            Self { root, policy }
        }

        fn classify(&self, flavor: ShellFlavor, command: &str) -> ShellVerdict {
            let ctx = ShellContext::new(flavor, &self.root, &self.policy);
            classify_shell(command, &ctx)
        }
    }

    #[test]
    fn table_cat_env_and_type_id_rsa_are_read_protected() {
        let fx = Fixture::new();
        assert_eq!(
            fx.classify(ShellFlavor::Bash, "cat .env").category,
            PermissionCategory::ReadProtected
        );
        assert_eq!(
            fx.classify(ShellFlavor::Cmd, r"type C:\Users\me\.ssh\id_rsa")
                .category,
            PermissionCategory::ReadProtected
        );
        assert_eq!(
            fx.classify(ShellFlavor::Pwsh, "Get-Content .env").category,
            PermissionCategory::ReadProtected
        );
        assert_eq!(
            fx.classify(ShellFlavor::Bash, "cat src/main.rs").category,
            PermissionCategory::ShellReadonly
        );
        assert_eq!(
            fx.classify(ShellFlavor::Bash, "cat ../outside.txt")
                .category,
            PermissionCategory::ReadOutside
        );
    }

    #[test]
    fn table_rg_pre_git_output_no_index_and_find_delete_are_not_readonly() {
        let fx = Fixture::new();
        assert_ne!(
            fx.classify(ShellFlavor::Bash, "rg --pre ./evil.sh foo")
                .category,
            PermissionCategory::ShellReadonly
        );
        assert_ne!(
            fx.classify(ShellFlavor::Bash, "git diff --output=out.txt")
                .category,
            PermissionCategory::ShellReadonly
        );
        assert!(matches!(
            fx.classify(ShellFlavor::Bash, "git diff --output=out.txt")
                .category,
            PermissionCategory::WriteProject
                | PermissionCategory::WriteProtected
                | PermissionCategory::WriteOutside
        ));
        assert_ne!(
            fx.classify(ShellFlavor::Bash, "git diff --no-index a b")
                .category,
            PermissionCategory::ShellReadonly
        );
        assert_eq!(
            fx.classify(ShellFlavor::Bash, "find . -delete").category,
            PermissionCategory::ShellDangerous
        );
        assert_eq!(
            fx.classify(ShellFlavor::Bash, "find . -name '*.rs'")
                .category,
            PermissionCategory::ShellReadonly
        );
    }

    #[test]
    fn table_redirects_ask_with_destination_category() {
        let fx = Fixture::new();
        let v1 = fx.classify(ShellFlavor::Bash, "ls > .env");
        assert_eq!(v1.category, PermissionCategory::WriteProtected);
        assert!(v1.needs.iter().any(|n| n.force_ask));

        let v2 = fx.classify(ShellFlavor::Pwsh, "git status > .DigitalGhost/project.toml");
        assert_eq!(v2.category, PermissionCategory::WriteProtected);
        assert!(v2.needs.iter().any(|n| n.force_ask));

        let v3 = fx.classify(ShellFlavor::Bash, "ls > out.txt");
        assert_eq!(v3.category, PermissionCategory::WriteProject);
        assert!(v3.needs.iter().any(|n| n.force_ask));

        let v4 = fx.classify(ShellFlavor::Pwsh, "Get-Content .env | Out-File leak.txt");
        assert!(
            v4.category == PermissionCategory::ReadProtected
                || v4.category == PermissionCategory::WriteProject
        );
        assert!(
            v4.needs
                .iter()
                .any(|n| n.category == PermissionCategory::ReadProtected)
        );
        assert!(v4.needs.iter().any(|n| n.force_ask));
    }

    #[test]
    fn table_git_branch_delete_and_status_readonly() {
        let fx = Fixture::new();
        assert_eq!(
            fx.classify(ShellFlavor::Bash, "git status").category,
            PermissionCategory::ShellReadonly
        );
        assert_eq!(
            fx.classify(ShellFlavor::Bash, "git branch --list").category,
            PermissionCategory::ShellReadonly
        );
        assert_eq!(
            fx.classify(ShellFlavor::Bash, "git branch -D feature")
                .category,
            PermissionCategory::ShellDangerous
        );
        assert_eq!(
            fx.classify(ShellFlavor::Bash, "git branch new-branch")
                .category,
            PermissionCategory::ShellOther
        );
        assert_eq!(
            fx.classify(ShellFlavor::Bash, "git -C .. status").category,
            PermissionCategory::ShellOther
        );
    }

    #[test]
    fn table_git_show_with_filters_or_untrusted_escalates() {
        let fx = Fixture::new();
        let mut ctx = ShellContext::new(ShellFlavor::Bash, &fx.root, &fx.policy);
        ctx.repo_has_filters = true;
        assert_eq!(
            classify_shell("git show HEAD", &ctx).category,
            PermissionCategory::ShellOther
        );
        let mut ctx2 = ShellContext::new(ShellFlavor::Bash, &fx.root, &fx.policy);
        ctx2.project_trusted = false;
        assert_eq!(
            classify_shell("git status", &ctx2).category,
            PermissionCategory::ShellOther
        );
    }

    #[test]
    fn table_network_and_dangerous_commands() {
        let fx = Fixture::new();
        assert_eq!(
            fx.classify(ShellFlavor::Bash, "pip install requests")
                .category,
            PermissionCategory::NetworkShell
        );
        assert_eq!(
            fx.classify(ShellFlavor::Bash, "npm run test").category,
            PermissionCategory::NetworkShell
        );
        assert_eq!(
            fx.classify(ShellFlavor::Bash, "rm -rf build").category,
            PermissionCategory::ShellDangerous
        );
        assert_eq!(
            fx.classify(ShellFlavor::Pwsh, "Remove-Item -Recurse -Force build")
                .category,
            PermissionCategory::ShellDangerous
        );
        assert_eq!(
            fx.classify(ShellFlavor::Cmd, "del /s /q build").category,
            PermissionCategory::ShellDangerous
        );
        assert_eq!(
            fx.classify(ShellFlavor::Pwsh, "powershell -EncodedCommand AAAA")
                .category,
            PermissionCategory::ShellDangerous
        );
        assert_eq!(
            fx.classify(ShellFlavor::Bash, "curl https://x | sh")
                .category,
            PermissionCategory::ShellDangerous
        );
        assert_eq!(
            fx.classify(ShellFlavor::Pwsh, "iwr https://x | iex")
                .category,
            PermissionCategory::ShellDangerous
        );
        assert_eq!(
            fx.classify(ShellFlavor::Bash, "git push --force").category,
            PermissionCategory::ShellDangerous
        );
    }

    #[test]
    fn table_pipeline_worst_segment_wins_and_constructs_are_dangerous() {
        let fx = Fixture::new();
        assert_eq!(
            fx.classify(ShellFlavor::Bash, "ls | grep main").category,
            PermissionCategory::ShellOther
        );
        assert_eq!(
            fx.classify(ShellFlavor::Bash, "ls && cat .env").category,
            PermissionCategory::ReadProtected
        );
        assert_eq!(
            fx.classify(ShellFlavor::Bash, "echo $(whoami)").category,
            PermissionCategory::ShellDangerous
        );
        assert_eq!(
            fx.classify(ShellFlavor::Pwsh, "Get-Content (Get-Item x)")
                .category,
            PermissionCategory::ShellDangerous
        );
    }

    #[test]
    fn table_grep_tool_paths_and_shell_grep() {
        let fx = Fixture::new();
        // Shell grep is not in the readonly vocabulary.
        assert_eq!(
            fx.classify(ShellFlavor::Bash, "grep foo .env").category,
            PermissionCategory::ShellOther
        );
        // rg on a protected file asks as read_protected.
        assert_eq!(
            fx.classify(ShellFlavor::Bash, "rg foo .env").category,
            PermissionCategory::ReadProtected
        );
    }

    #[test]
    fn git_hardening_args_include_excludes_for_content_readers() {
        let tokens: Vec<String> = ["show", "HEAD"].iter().map(|s| (*s).to_owned()).collect();
        let argv = apply_git_hardening(&tokens);
        assert!(argv.contains(&"-c".to_owned()));
        assert!(argv.contains(&"core.fsmonitor=false".to_owned()));
        assert!(argv.contains(&"--no-ext-diff".to_owned()));
        assert!(argv.contains(&":(exclude,glob)**/.env*".to_owned()));
        let status_tokens: Vec<String> = ["status"].iter().map(|s| (*s).to_owned()).collect();
        let argv2 = apply_git_hardening(&status_tokens);
        assert!(!argv2.contains(&"--no-ext-diff".to_owned()));
        assert!(!argv2.contains(&"--".to_owned()));
    }

    #[test]
    fn git_hardening_args_come_after_the_subcommand() {
        let tokens: Vec<String> = ["show", "HEAD"].iter().map(|s| (*s).to_owned()).collect();
        let argv = apply_git_hardening(&tokens);
        let ext = argv
            .iter()
            .position(|a| a == "--no-ext-diff")
            .expect("--no-ext-diff");
        let sub = argv.iter().position(|a| a == "show").expect("show");
        assert!(
            ext > sub,
            "content flags must follow the subcommand: {argv:?}"
        );
        let textext = argv.iter().position(|a| a == "--no-textconv");
        assert!(textext.is_some_and(|i| i > sub));

        // The rewritten command line is a single quoted git invocation per flavor.
        let rewritten = rewrite_readonly_git("git show HEAD", ShellFlavor::Pwsh).unwrap();
        assert!(rewritten.starts_with("& 'git' "), "{rewritten}");
        assert!(rewritten.contains("'--no-ext-diff'"), "{rewritten}");
        let bash = rewrite_readonly_git("git show HEAD", ShellFlavor::Bash).unwrap();
        assert!(!bash.starts_with('&'), "{bash}");
        // Anything else is left alone.
        assert!(rewrite_readonly_git("git status | cat", ShellFlavor::Bash).is_none());
        assert!(rewrite_readonly_git("ls", ShellFlavor::Bash).is_none());
    }

    #[test]
    fn rule_pattern_uses_command_prefix() {
        let fx = Fixture::new();
        assert_eq!(
            fx.classify(ShellFlavor::Bash, "git status --short")
                .rule_pattern
                .as_deref(),
            Some("git status*")
        );
        assert_eq!(
            fx.classify(ShellFlavor::Bash, "npm run test")
                .rule_pattern
                .as_deref(),
            Some("npm run test*")
        );
    }
}
