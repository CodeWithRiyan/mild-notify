//! Switching live tests on, reading their settings, and keeping keys out of
//! files.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

/// Either of these set to `1` runs the live tests.
pub const SWITCHES: [&str; 2] = ["MILD_LIVE_TESTS", "MILD_LIVE_TEST"];

/// Variables whose values are secrets: they must never be in a file here.
const SECRETS: [&str; 2] = ["RESEND_API_KEY", "WHATSAPP_ACCESS_TOKEN"];

/// Settings for one live test, or `None` (after saying so) when live tests
/// are off.
pub fn start(test: &str) -> Option<Live> {
    let on = SWITCHES
        .iter()
        .any(|v| std::env::var(v).is_ok_and(|x| x.trim() == "1"));
    if !on {
        eprintln!("{test}: skipped (live tests run with MILD_LIVE_TESTS=1)");
        return None;
    }
    static CHECKED: OnceLock<()> = OnceLock::new();
    CHECKED.get_or_init(|| no_secrets_in_files(&workspace_root()));
    Some(Live {
        test: test.to_owned(),
    })
}

pub struct Live {
    test: String,
}

impl Live {
    /// A required variable; a missing one fails the test with what to set.
    pub fn var(&self, name: &str) -> String {
        match std::env::var(name) {
            Ok(v) if !v.trim().is_empty() => v.trim().to_owned(),
            _ => panic!(
                "{}: set {name} in the environment (see tests/live/README.md), \
                 or run only the other live tests",
                self.test
            ),
        }
    }

    /// An optional variable with a default.
    pub fn var_or(&self, name: &str, default: &str) -> String {
        std::env::var(name)
            .ok()
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| default.to_owned())
    }

    /// How long to wait for a provider to report delivery.
    pub fn wait(&self) -> Duration {
        let secs = self.var_or("MILD_LIVE_WAIT_SECS", "60");
        Duration::from_secs(secs.parse().unwrap_or_else(|_| {
            panic!("MILD_LIVE_WAIT_SECS must be a number of seconds, not {secs:?}")
        }))
    }
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("crates/mild-notify is two levels below the workspace")
        .to_owned()
}

/// Fails if the value of a secret variable is written in any file of the
/// project (a `.env`, a script, a fixture...): keys live in the environment
/// only. Names the file, never the value.
pub fn no_secrets_in_files(root: &Path) {
    let secrets: Vec<(&str, String)> = SECRETS
        .iter()
        .filter_map(|name| Some((*name, std::env::var(name).ok()?.trim().to_owned())))
        // Short values would match by accident; real keys are long.
        .filter(|(_, v)| v.len() >= 12)
        .collect();
    if secrets.is_empty() {
        return;
    }
    let mut found = Vec::new();
    scan(root, &secrets, &mut found);
    assert!(
        found.is_empty(),
        "keys must come from the environment only, but these files contain them:\n{}",
        found.join("\n")
    );
}

fn scan(dir: &Path, secrets: &[(&str, String)], found: &mut Vec<String>) {
    // Build output, databases and dependencies are not project files.
    const SKIP: [&str; 5] = ["target", ".dev-db", ".git", "node_modules", "outbox"];
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            if !SKIP.contains(&name.to_string_lossy().as_ref()) {
                scan(&path, secrets, found);
            }
        } else if kind.is_file()
            && entry.metadata().is_ok_and(|m| m.len() <= 4 * 1024 * 1024)
            && let Ok(bytes) = std::fs::read(&path)
        {
            let text = String::from_utf8_lossy(&bytes);
            for (var, value) in secrets {
                if text.contains(value.as_str()) {
                    found.push(format!("  {} (the value of {var})", path.display()));
                }
            }
        }
    }
}

#[test]
fn the_guard_finds_a_key_written_in_a_file() {
    let dir = std::env::temp_dir().join(format!("mild-live-guard-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("sub")).unwrap();
    std::fs::create_dir_all(dir.join("target")).unwrap();
    let key = "re_live_guard_check_0123456789";
    std::fs::write(dir.join("target/ignored.txt"), key).unwrap();
    std::fs::write(dir.join("sub/clean.env"), "RESEND_FROM=a@b.test\n").unwrap();
    let mut found = Vec::new();
    let secrets = [("RESEND_API_KEY", key.to_owned())];
    scan(&dir, &secrets, &mut found);
    assert!(found.is_empty(), "{found:?}");

    std::fs::write(dir.join("sub/.env"), format!("RESEND_API_KEY={key}\n")).unwrap();
    scan(&dir, &secrets, &mut found);
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].ends_with("sub/.env (the value of RESEND_API_KEY)"));
    assert!(!found[0].contains(key), "never prints the key");
}
