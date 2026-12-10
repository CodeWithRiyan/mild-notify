//! Notification types and their bundled templates.

use std::collections::BTreeSet;
use std::path::Path;

use mild_notify::templates::{
    BUNDLED, LOCALES, NOTIFICATION_TYPES, NotificationType, TemplateError, Templates,
};

fn bundled() -> Vec<(String, String)> {
    BUNDLED
        .iter()
        .map(|(p, s)| (p.to_string(), s.to_string()))
        .collect()
}

/// The bundle with the template at `path` replaced by `source`.
fn with(path: &str, source: &str) -> Vec<(String, String)> {
    let mut sources = bundled();
    let slot = sources
        .iter_mut()
        .find(|(p, _)| p == path)
        .expect("bundled path");
    slot.1 = source.to_owned();
    sources
}

fn load_err(sources: Vec<(String, String)>) -> TemplateError {
    Templates::load_from(NOTIFICATION_TYPES, sources).expect_err("load should fail")
}

// ---- the bundled templates ----------------------------------------------------

#[test]
fn bundled_templates_load() {
    Templates::load().unwrap();
}

#[test]
fn bundle_matches_the_templates_folder() {
    // Every file on disk is bundled and every bundled path exists, so a new
    // template cannot be forgotten in catalog.rs.
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("templates");
    let mut on_disk = BTreeSet::new();
    for kind in std::fs::read_dir(&root).unwrap() {
        let kind = kind.unwrap();
        for file in std::fs::read_dir(kind.path()).unwrap() {
            on_disk.insert(format!(
                "{}/{}",
                kind.file_name().to_string_lossy(),
                file.unwrap().file_name().to_string_lossy()
            ));
        }
    }
    let in_bundle: BTreeSet<String> = BUNDLED.iter().map(|(p, _)| p.to_string()).collect();
    assert_eq!(on_disk, in_bundle);
}

/// One snapshot per type, channel and locale, rendered with the sample values.
/// Review changes with `cargo insta review` or check the `.snap.new` files.
#[test]
fn rendered_templates() {
    let templates = Templates::load().unwrap();
    let mut rendered = 0;
    for kind in NOTIFICATION_TYPES {
        for &channel in kind.channels {
            for &locale in LOCALES {
                let r = templates
                    .render(kind.name, channel, locale, &kind.sample_variables())
                    .unwrap();
                let heading = if channel == mild_notify::Channel::Inbox {
                    "Title"
                } else {
                    "Subject"
                };
                let text = match &r.subject {
                    Some(subject) => format!("{heading}: {subject}\n\n{}", r.body),
                    None => r.body.clone(),
                };
                insta::assert_snapshot!(format!("{}__{channel}__{locale}", kind.name), text);
                rendered += 1;
            }
        }
    }
    assert_eq!(rendered, BUNDLED.len());
}

#[test]
fn render_checks_type_channel_and_variables() {
    let t = Templates::load().unwrap();
    let vars = serde_json::json!({ "name": "Ada" });
    let err = |r: Result<_, TemplateError>| r.unwrap_err().to_string();
    assert_eq!(
        err(t.render("newsletter", mild_notify::Channel::Email, "en", &vars)),
        r#"unknown notification type "newsletter""#
    );
    assert_eq!(
        err(t.render(
            "password_reset",
            mild_notify::Channel::WhatsApp,
            "en",
            &vars
        )),
        r#"notification type "password_reset" does not support channel whatsapp"#
    );
    assert!(
        err(t.render("password_reset", mild_notify::Channel::Email, "en", &vars))
            .contains(r#"needs variable(s) ["reset_url", "expires_minutes"]"#)
    );
}

// ---- broken templates stop loading -----------------------------------------------

#[test]
fn unknown_variable_fails_at_load_time() {
    let err = load_err(with(
        "welcome/email.en.jinja",
        "{% block subject %}Hi {{ name }}{% endblock %}{% block body %}Hello {{ nickname }}{% endblock %}",
    ));
    assert!(
        matches!(&err, TemplateError::UnknownVariables { path, unknown, .. }
            if path == "welcome/email.en.jinja" && unknown == &["nickname"]),
        "{err:?}"
    );
    assert_eq!(
        err.to_string(),
        r#"template welcome/email.en.jinja uses ["nickname"], which notification type "welcome" does not declare (declared: ["name"])"#
    );
}

#[test]
fn unknown_variable_in_a_branch_the_samples_skip_still_fails() {
    let err = load_err(with(
        "welcome/whatsapp.id.jinja",
        "Halo {{ name }}{% if false %}, {{ promo_code }}{% endif %}",
    ));
    assert!(
        matches!(&err, TemplateError::UnknownVariables { unknown, .. } if unknown == &["promo_code"]),
        "{err:?}"
    );
}

#[test]
fn strict_undefined_fails_the_sample_render() {
    // `name` is declared, but a string has no attribute `first`. Only
    // rendering with strict undefined behavior finds this.
    let err = load_err(with("welcome/whatsapp.en.jinja", "Hi {{ name.first }}"));
    let msg = err.to_string();
    assert!(
        msg.starts_with("template welcome/whatsapp.en.jinja: "),
        "{msg}"
    );
    assert!(msg.contains("undefined value"), "{msg}");
}

#[test]
fn syntax_error_fails_at_load_time() {
    let err = load_err(with("order_shipped/whatsapp.en.jinja", "Hi {{ name "));
    let msg = err.to_string();
    assert!(
        msg.starts_with("template order_shipped/whatsapp.en.jinja: syntax error"),
        "{msg}"
    );
}

#[test]
fn email_without_subject_block_fails_at_load_time() {
    let err = load_err(with("password_reset/email.id.jinja", "Halo {{ name }}"));
    let msg = err.to_string();
    assert!(
        msg.contains(r#"template password_reset/email.id.jinja: block "subject""#),
        "{msg}"
    );
}

#[test]
fn missing_and_unexpected_templates_fail_at_load_time() {
    let mut sources = bundled();
    sources.retain(|(p, _)| p != "order_shipped/email.id.jinja");
    assert_eq!(
        load_err(sources).to_string(),
        r#"template order_shipped/email.id.jinja is missing (notification type "order_shipped", channel email, locale "id")"#
    );

    let mut sources = bundled();
    sources.push((
        "password_reset/whatsapp.en.jinja".into(),
        "{{ name }}".into(),
    ));
    assert_eq!(
        load_err(sources).to_string(),
        "template password_reset/whatsapp.en.jinja does not match any notification type, channel and locale"
    );
}

#[test]
fn every_type_declares_sample_values_for_its_variables() {
    for kind in NOTIFICATION_TYPES {
        assert!(!kind.channels.is_empty(), "{} has no channels", kind.name);
        kind.check_variables(&kind.sample_variables()).unwrap();
        assert_eq!(NotificationType::find(kind.name), Some(kind));
    }
}
