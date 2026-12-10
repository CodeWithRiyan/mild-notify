//! Notification types and their templates.
//!
//! Each notification type has a name, the variables it needs and the channels
//! it supports. For each channel and locale there is one template,
//! `templates/<type>/<channel>.<locale>.jinja`, bundled into the binary with
//! `include_str!`. Nothing is read from disk at runtime.
//!
//! [`Templates::load`] compiles every template with strict undefined
//! behavior. It checks that each one only uses variables its type declares,
//! then renders each with the type's sample variables. Any problem is an
//! error, so a broken template stops startup instead of failing a delivery.
//!
//! Email templates define `{% block subject %}` and `{% block body %}`, inbox
//! templates `{% block title %}` and `{% block body %}`. WhatsApp templates are
//! the whole file.

mod catalog;

use std::collections::{BTreeMap, BTreeSet};

use minijinja::syntax::SyntaxConfig;
use minijinja::{AutoEscape, Environment, UndefinedBehavior};
use serde_json::Value;

pub use catalog::{BUNDLED, DEFAULT_LOCALE, LOCALES, NOTIFICATION_TYPES};

use crate::entity::Channel;

/// A variable a notification type needs, with a sample value used to test-render
/// its templates at startup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Variable {
    /// The variable's name.
    pub name: &'static str,
    /// A sample value, used to test-render the templates at startup.
    pub sample: &'static str,
}

/// A kind of message, e.g. `order_shipped`: its variables, channels and urgency.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NotificationType {
    /// Also the message `type` and the template folder name.
    pub name: &'static str,
    /// Every variable its templates may use; a message must provide all of them.
    pub variables: &'static [Variable],
    /// The channels it is sent on.
    pub channels: &'static [Channel],
    /// Urgent messages (e.g. a password reset) are not held back by quiet
    /// hours. Preferences still apply.
    pub urgent: bool,
}

impl NotificationType {
    /// A type from [`NOTIFICATION_TYPES`].
    pub fn find(name: &str) -> Option<&'static NotificationType> {
        NOTIFICATION_TYPES.iter().find(|t| t.name == name)
    }

    /// Whether it is sent on `channel`.
    pub fn supports(&self, channel: Channel) -> bool {
        self.channels.contains(&channel)
    }

    /// `{ "<variable>": "<sample>", ... }`
    pub fn sample_variables(&self) -> Value {
        Value::Object(
            self.variables
                .iter()
                .map(|v| (v.name.to_owned(), Value::String(v.sample.to_owned())))
                .collect(),
        )
    }

    /// Checks `variables` (a JSON object) against the declared variables:
    /// all of them present and not null, and no others.
    pub fn check_variables(&self, variables: &Value) -> Result<(), String> {
        let Some(given) = variables.as_object() else {
            return Err("variables must be a JSON object".into());
        };
        let missing: Vec<&str> = self
            .variables
            .iter()
            .map(|v| v.name)
            .filter(|name| given.get(*name).is_none_or(Value::is_null))
            .collect();
        if !missing.is_empty() {
            return Err(format!("{:?} needs variable(s) {missing:?}", self.name));
        }
        let unknown: Vec<&str> = given
            .keys()
            .map(String::as_str)
            .filter(|k| !self.variables.iter().any(|v| v.name == *k))
            .collect();
        if !unknown.is_empty() {
            return Err(format!(
                "{:?} does not declare variable(s) {unknown:?}",
                self.name
            ));
        }
        Ok(())
    }
}

/// The template locale for a message locale: `id-ID` -> `id`, `en_GB` -> `en`,
/// anything else -> [`DEFAULT_LOCALE`].
pub fn resolve_locale(locale: &str) -> &'static str {
    let language = locale
        .split(['-', '_'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    LOCALES
        .iter()
        .copied()
        .find(|l| *l == language)
        .unwrap_or(DEFAULT_LOCALE)
}

/// Path of a template, relative to `templates/`.
pub fn template_path(kind: &str, channel: Channel, locale: &str) -> String {
    format!("{kind}/{channel}.{locale}.jinja")
}

/// A rendered message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rendered {
    /// The email subject or the inbox title; `None` for WhatsApp.
    pub subject: Option<String>,
    /// The text.
    pub body: String,
}

/// A template problem: at startup ([`Templates::load`]) or when rendering.
#[derive(Debug, thiserror::Error)]
pub enum TemplateError {
    /// The template does not compile or render.
    #[error("template {path}: {message}")]
    Invalid {
        /// The template, e.g. `welcome/email.en.jinja`.
        path: String,
        /// What is wrong.
        message: String,
    },
    /// The template uses a variable its type does not declare.
    #[error(
        "template {path} uses {unknown:?}, which notification type {kind:?} does not declare (declared: {declared:?})"
    )]
    UnknownVariables {
        /// The template.
        path: String,
        /// Its notification type.
        kind: String,
        /// The undeclared variables it uses.
        unknown: Vec<String>,
        /// The type's variables.
        declared: Vec<&'static str>,
    },
    /// A type, channel and locale without its template.
    #[error(
        "template {path} is missing (notification type {kind:?}, channel {channel}, locale {locale:?})"
    )]
    Missing {
        /// The file that should exist.
        path: String,
        /// The notification type.
        kind: String,
        /// The channel.
        channel: Channel,
        /// The locale.
        locale: String,
    },
    /// A template no type, channel and locale uses.
    #[error("template {path} does not match any notification type, channel and locale")]
    Unexpected {
        /// The template.
        path: String,
    },
    /// Rendering a type that does not exist.
    #[error("unknown notification type {0:?}")]
    UnknownType(String),
    /// Rendering a type for a channel it is not sent on.
    #[error("notification type {kind:?} does not support channel {channel}")]
    UnsupportedChannel {
        /// The type.
        kind: String,
        /// The channel.
        channel: Channel,
    },
    /// The variables do not match the type's.
    #[error("{0}")]
    Variables(String),
}

/// Every template, compiled and checked. Create it once at startup.
pub struct Templates {
    env: Environment<'static>,
    types: &'static [NotificationType],
}

impl std::fmt::Debug for Templates {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Templates")
            .field(
                "templates",
                &self.env.templates().map(|(n, _)| n).collect::<Vec<_>>(),
            )
            .finish()
    }
}

impl Templates {
    /// Loads and checks the bundled templates. Call at startup; an error means
    /// a template is broken and the service must not start.
    pub fn load() -> Result<Self, TemplateError> {
        Self::load_from(
            NOTIFICATION_TYPES,
            BUNDLED.iter().map(|(p, s)| (p.to_string(), s.to_string())),
        )
    }

    /// Like [`load`](Self::load), with other types and template sources.
    pub fn load_from(
        types: &'static [NotificationType],
        sources: impl IntoIterator<Item = (String, String)>,
    ) -> Result<Self, TemplateError> {
        let mut env = Environment::new();
        env.set_undefined_behavior(UndefinedBehavior::Strict);
        env.set_auto_escape_callback(|_| AutoEscape::None);
        env.set_syntax(
            SyntaxConfig::builder()
                .trim_blocks(true)
                .lstrip_blocks(true)
                .build()
                .expect("valid syntax config"),
        );

        let expected: BTreeMap<String, (&NotificationType, Channel, &str)> = types
            .iter()
            .flat_map(|t| {
                t.channels.iter().flat_map(move |&c| {
                    LOCALES
                        .iter()
                        .map(move |&l| (template_path(t.name, c, l), (t, c, l)))
                })
            })
            .collect();

        for (path, source) in sources {
            if !expected.contains_key(&path) {
                return Err(TemplateError::Unexpected { path });
            }
            env.add_template_owned(path.clone(), source)
                .map_err(|e| invalid(&path, &e))?;
        }

        let templates = Templates { env, types };
        let globals: BTreeSet<String> =
            templates.env.globals().map(|(n, _)| n.to_owned()).collect();
        for (path, (kind, channel, locale)) in &expected {
            let template =
                templates
                    .env
                    .get_template(path)
                    .map_err(|_| TemplateError::Missing {
                        path: path.clone(),
                        kind: kind.name.to_owned(),
                        channel: *channel,
                        locale: locale.to_string(),
                    })?;

            // Static check: catches unknown variables even in branches the
            // sample values do not reach.
            let mut unknown: Vec<String> = template
                .undeclared_variables(false)
                .into_iter()
                .filter(|v| !globals.contains(v) && !kind.variables.iter().any(|d| d.name == v))
                .collect();
            if !unknown.is_empty() {
                unknown.sort();
                return Err(TemplateError::UnknownVariables {
                    path: path.clone(),
                    kind: kind.name.to_owned(),
                    unknown,
                    declared: kind.variables.iter().map(|v| v.name).collect(),
                });
            }

            // Render once with the sample values (strict undefined: a missing
            // attribute or a failing filter is an error too).
            let rendered = templates.render_path(path, *channel, &kind.sample_variables())?;
            if rendered.body.is_empty() {
                return Err(TemplateError::Invalid {
                    path: path.clone(),
                    message: "renders an empty body".into(),
                });
            }
        }
        Ok(templates)
    }

    /// The notification types these templates are for.
    pub fn types(&self) -> &'static [NotificationType] {
        self.types
    }

    /// Renders a message. `locale` is the message's locale and is resolved
    /// with [`resolve_locale`]. `variables` are checked against the type first.
    pub fn render(
        &self,
        kind: &str,
        channel: Channel,
        locale: &str,
        variables: &Value,
    ) -> Result<Rendered, TemplateError> {
        let t = self
            .types
            .iter()
            .find(|t| t.name == kind)
            .ok_or_else(|| TemplateError::UnknownType(kind.to_owned()))?;
        if !t.supports(channel) {
            return Err(TemplateError::UnsupportedChannel {
                kind: kind.to_owned(),
                channel,
            });
        }
        t.check_variables(variables)
            .map_err(TemplateError::Variables)?;
        self.render_path(
            &template_path(kind, channel, resolve_locale(locale)),
            channel,
            variables,
        )
    }

    fn render_path(
        &self,
        path: &str,
        channel: Channel,
        variables: &Value,
    ) -> Result<Rendered, TemplateError> {
        let template = self.env.get_template(path).map_err(|e| invalid(path, &e))?;
        let ctx = minijinja::Value::from(minijinja::value::Serde(variables));
        match channel {
            // Email: subject + body. Inbox: title + body.
            Channel::Email | Channel::Inbox => {
                let heading = if channel == Channel::Email {
                    "subject"
                } else {
                    "title"
                };
                let mut captured = template
                    .render_captured(ctx)
                    .map_err(|e| invalid(path, &e))?;
                let mut block = |name: &str| {
                    captured
                        .with_state_mut(|state| state.render_block(name))
                        .map(|s| s.trim().to_owned())
                        .map_err(|e| TemplateError::Invalid {
                            path: path.to_owned(),
                            message: format!("block {name:?}: {e:#}"),
                        })
                };
                let subject = block(heading)?;
                let body = block("body")?;
                if subject.is_empty() || subject.contains('\n') {
                    return Err(TemplateError::Invalid {
                        path: path.to_owned(),
                        message: format!("{heading} must be one non-empty line, got {subject:?}"),
                    });
                }
                Ok(Rendered {
                    subject: Some(subject),
                    body,
                })
            }
            Channel::WhatsApp => Ok(Rendered {
                subject: None,
                body: template
                    .render(ctx)
                    .map_err(|e| invalid(path, &e))?
                    .trim()
                    .to_owned(),
            }),
        }
    }
}

fn invalid(path: &str, e: &minijinja::Error) -> TemplateError {
    // `{:#}` includes the line and the template excerpt.
    TemplateError::Invalid {
        path: path.to_owned(),
        message: format!("{e:#}"),
    }
}

#[cfg(test)]
mod tests {
    use super::resolve_locale;

    #[test]
    fn locales_resolve_by_language() {
        assert_eq!(resolve_locale("id"), "id");
        assert_eq!(resolve_locale("id-ID"), "id");
        assert_eq!(resolve_locale("EN_gb"), "en");
        assert_eq!(resolve_locale("fr-FR"), "en");
        assert_eq!(resolve_locale(""), "en");
    }
}
