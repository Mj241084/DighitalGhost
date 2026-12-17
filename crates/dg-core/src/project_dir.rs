//! Project-directory bootstrap: create `.DigitalGhost/` and keep it out of git (§4.1).

use std::path::Path;

use dg_bus::EventBus;
use dg_types::{EventKind, SessionId};

/// Creates `<root>/.DigitalGhost/` and, on first creation, adds it to the repository's
/// `.git/info/exclude` — never to `.gitignore` (§4.1).
pub async fn ensure(root: &Path, bus: &EventBus, sid: &SessionId) {
    let dir = root.join(".DigitalGhost");
    if dir.exists() {
        return;
    }
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    if !root.join(".git").exists() {
        return; // not a repository: nothing to exclude, no notice
    }
    let mut cmd = tokio::process::Command::new("git");
    cmd.args([
        "-c",
        "core.fsmonitor=false",
        "rev-parse",
        "--git-path",
        "info/exclude",
    ])
    .current_dir(root)
    .env("GIT_OPTIONAL_LOCKS", "0");
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let path = match cmd.output().await {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).trim().to_owned(),
        _ => {
            notice(
                bus,
                sid,
                "Could not update the git exclude file; `.DigitalGhost/` may show up in `git status`.",
            );
            return;
        }
    };
    let p = if Path::new(&path).is_absolute() {
        Path::new(&path).to_path_buf()
    } else {
        root.join(&path)
    };
    let current = std::fs::read_to_string(&p).unwrap_or_default();
    if current.lines().any(|l| l.trim() == ".DigitalGhost/") {
        return;
    }
    if let Some(parent) = p.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let sep = if current.is_empty() || current.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    if std::fs::write(&p, format!("{current}{sep}.DigitalGhost/\n")).is_err() {
        notice(
            bus,
            sid,
            "Could not update the git exclude file; `.DigitalGhost/` may show up in `git status`.",
        );
    }
}

fn notice(bus: &EventBus, sid: &SessionId, text: &str) {
    let _ = bus.publish(
        sid,
        None,
        None,
        EventKind::Notice {
            level: "info".to_owned(),
            text: text.to_owned(),
        },
    );
}
