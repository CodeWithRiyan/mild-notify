//! The documentation matches the code. (The Rust examples in the docs are
//! doctests; this checks the rest: commands, settings, variables, tables.)

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use mild_notify::settings::{INSTANCE_ENV, SECRET_ENV, SETTINGS};
use mild_notify::templates::NOTIFICATION_TYPES;

fn crate_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// README.md and every docs/*.md, with their text.
fn documents() -> Vec<(String, String)> {
    let mut files = vec![crate_dir().join("README.md")];
    let mut chapters: Vec<PathBuf> = std::fs::read_dir(crate_dir().join("docs"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "md"))
        .collect();
    chapters.sort();
    files.extend(chapters);
    files
        .into_iter()
        .map(|p| {
            let name = p.strip_prefix(crate_dir()).unwrap().display().to_string();
            (name, std::fs::read_to_string(&p).unwrap())
        })
        .collect()
}

fn chapter(name: &str) -> String {
    std::fs::read_to_string(crate_dir().join("docs").join(name)).unwrap()
}

/// Lines of fenced blocks whose info string is `lang`.
fn code_lines(text: &str, lang: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut inside = false;
    for line in text.lines() {
        let trimmed = line.trim_start();
        if let Some(info) = trimmed.strip_prefix("```") {
            inside = !inside && info.trim() == lang;
            continue;
        }
        if inside {
            out.push(line.to_owned());
        }
    }
    out
}

/// Splits like a shell: whitespace, double and single quotes; stops at a
/// `#` comment.
fn shell_words(line: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut quote: Option<char> = None;
    for c in line.chars() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), c) => word.push(c),
            (None, '"' | '\'') => {
                quote = Some(c);
                in_word = true;
            }
            (None, '#') if !in_word => break,
            (None, c) if c.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut word));
                    in_word = false;
                }
            }
            (None, c) => {
                word.push(c);
                in_word = true;
            }
        }
    }
    if in_word {
        words.push(word);
    }
    words
}

/// Every `mild-notify ...` command in a `sh` block, as arguments, cut
/// before the first placeholder (`<...>`, `[...]`, `a|b`).
fn documented_commands() -> Vec<(String, Vec<String>)> {
    let mut out = Vec::new();
    for (file, text) in documents() {
        for line in code_lines(&text, "sh") {
            let words = shell_words(&line);
            if words.first().map(String::as_str) != Some("mild-notify") {
                continue;
            }
            let args: Vec<String> = words[1..]
                .iter()
                .take_while(|w| !w.starts_with('<') && !w.starts_with('[') && !w.contains('|'))
                .cloned()
                .collect();
            out.push((format!("{file}: {}", line.trim()), args));
        }
    }
    out
}

fn mild_notify(args: &[String], db: &Path) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_mild-notify"))
        .args(args)
        .env(
            "DATABASE_URL",
            format!("sqlite://{}?mode=rwc", db.display()),
        )
        // A made-up key, for the commands that need one.
        .env(
            "MILD_ENCRYPTION_KEY",
            "bWFkZS11cC1rZXktZm9yLWRvY3Mtb25seS0zMmJ5dGU=",
        )
        .env_remove("RUST_LOG")
        .output()
        .unwrap()
}

#[test]
fn every_documented_command_is_accepted_by_the_binary() {
    let commands = documented_commands();
    assert!(
        commands.len() > 30,
        "found only {} commands",
        commands.len()
    );
    let dir = std::env::temp_dir().join(format!("mild-docs-help-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut wrong = Vec::new();
    for (place, args) in &commands {
        let mut with_help = args.clone();
        with_help.push("--help".into());
        let out = mild_notify(&with_help, &dir.join("unused.db"));
        if !out.status.success() {
            wrong.push(format!(
                "{place}\n    {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
    }
    std::fs::remove_dir_all(&dir).ok();
    assert!(wrong.is_empty(), "rejected:\n{}", wrong.join("\n"));
}

#[test]
fn documented_operator_commands_run_against_a_fresh_database() {
    let dir = std::env::temp_dir().join(format!("mild-docs-run-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("docs.db");
    assert!(mild_notify(&["migrate".into()], &db).status.success());

    // Everything except the server and commands about one message (the ids
    // in the docs are examples).
    let runnable = |args: &[String]| match args.first().map(String::as_str) {
        None | Some("serve") => false,
        Some("messages") => args.get(1).map(String::as_str) == Some("list"),
        Some(_) => true,
    };
    let mut ran = 0;
    let mut failed = Vec::new();
    for (place, args) in documented_commands() {
        if !runnable(&args) {
            continue;
        }
        let out = mild_notify(&args, &db);
        ran += 1;
        if !out.status.success() {
            failed.push(format!(
                "{place}\n    {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
    }
    std::fs::remove_dir_all(&dir).ok();
    assert!(ran > 20, "ran only {ran}");
    assert!(failed.is_empty(), "failed:\n{}", failed.join("\n"));
}

/// `| `key` | `default` | ...` rows of the settings table in service.md.
fn settings_table() -> BTreeMap<String, Option<String>> {
    let text = chapter("service.md");
    let start = text.find("| setting | default |").expect("settings table");
    text[start..]
        .lines()
        .skip(2)
        .take_while(|l| l.starts_with('|'))
        .map(|row| {
            let cells: Vec<&str> = row.split('|').map(str::trim).collect();
            let key = cells[1].trim_matches('`').to_owned();
            let default = cells[2].trim_matches('`');
            (key, (!default.is_empty()).then(|| default.to_owned()))
        })
        .collect()
}

#[test]
fn the_settings_table_lists_every_setting_with_its_default() {
    let documented = settings_table();
    let actual: BTreeMap<String, Option<String>> = SETTINGS
        .iter()
        .map(|s| (s.key.to_owned(), s.default.map(str::to_owned)))
        .collect();
    assert_eq!(documented, actual);
}

#[test]
fn every_environment_variable_is_documented() {
    let service = chapter("service.md");
    let start = service.find("| variable | |").expect("environment table");
    let table: String = service[start..]
        .lines()
        .take_while(|l| l.starts_with('|'))
        .collect::<Vec<_>>()
        .join("\n");
    let in_table: BTreeSet<&str> = SECRET_ENV
        .iter()
        .chain(INSTANCE_ENV)
        .copied()
        .filter(|v| table.contains(&format!("`{v}`")))
        .collect();
    let all: BTreeSet<&str> = SECRET_ENV.iter().chain(INSTANCE_ENV).copied().collect();
    assert_eq!(
        all.difference(&in_table).collect::<Vec<_>>(),
        Vec::<&&str>::new(),
        "missing from the environment table"
    );
    // The settings' environment names, for code using Env.
    for s in SETTINGS {
        assert!(
            service.contains(&format!("`{}`", s.var)),
            "{} ({}) is not listed",
            s.var,
            s.key
        );
    }
}

#[test]
fn the_notification_type_table_matches_the_catalog() {
    let text = chapter("sending.md");
    let start = text
        .find("| type | variables | channels | urgent |")
        .expect("type table");
    let rows: Vec<Vec<String>> = text[start..]
        .lines()
        .skip(2)
        .take_while(|l| l.starts_with('|'))
        .map(|row| {
            row.split('|')
                .map(str::trim)
                .filter(|c| !c.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .collect();
    let expected: Vec<Vec<String>> = NOTIFICATION_TYPES
        .iter()
        .map(|t| {
            vec![
                format!("`{}`", t.name),
                t.variables
                    .iter()
                    .map(|v| format!("`{}`", v.name))
                    .collect::<Vec<_>>()
                    .join(", "),
                t.channels
                    .iter()
                    .map(|c| c.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
                if t.urgent { "yes" } else { "no" }.to_owned(),
            ]
        })
        .collect();
    assert_eq!(rows, expected);
}

#[test]
fn every_chapter_is_part_of_the_guide() {
    let guide = std::fs::read_to_string(crate_dir().join("src/guide.rs")).unwrap();
    for (file, _) in documents() {
        if let Some(name) = file.strip_prefix("docs/") {
            assert!(
                guide.contains(&format!("include_str!(\"../docs/{name}\")")),
                "{file} is not in src/guide.rs, so it is not published"
            );
        }
    }
}

#[test]
fn shell_words_split_like_a_shell() {
    assert_eq!(
        shell_words(
            r#"mild-notify settings set resend.from "Acme <noreply@acme.example>"  # note"#
        ),
        [
            "mild-notify",
            "settings",
            "set",
            "resend.from",
            "Acme <noreply@acme.example>"
        ]
    );
    assert_eq!(shell_words("a 'b c' d#e"), ["a", "b c", "d#e"]);
}
