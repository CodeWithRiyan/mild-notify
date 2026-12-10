//! The HTML templates, compiled into the binary. Every `.html` template
//! escapes what it prints.

use minijinja::{Environment, UndefinedBehavior};
use serde::Serialize;

macro_rules! pages {
    ($($name:literal),* $(,)?) => {
        &[$(($name, include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/templates/", $name)))),*]
    };
}

const PAGES: &[(&str, &str)] = pages![
    "base.html",
    "home.html",
    "send.html",
    "inbox.html",
    "log.html",
    "trace.html",
    "preferences.html",
    "outbox.html",
    "outbox_file.html",
];

pub struct Views {
    env: Environment<'static>,
}

impl Views {
    pub fn new() -> Result<Self, minijinja::Error> {
        let mut env = Environment::new();
        // A typo in a template is an error, not an empty string.
        env.set_undefined_behavior(UndefinedBehavior::Strict);
        for (name, source) in PAGES {
            env.add_template(name, source)?;
        }
        Ok(Self { env })
    }

    pub fn render(&self, name: &str, context: impl Serialize) -> Result<String, minijinja::Error> {
        self.env
            .get_template(name)?
            .render(minijinja::Value::from(minijinja::value::Serde(context)))
    }
}
