//! Writes messages to files instead of sending them.

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use lettre::message::Mailbox;
use serde_json::Value;

use super::{Delivered, OutgoingMessage, Provider, ProviderError};
use crate::entity::Channel;

/// Folder [`FileProvider::default`] writes to, relative to the working directory.
pub const DEFAULT_OUTBOX_DIR: &str = "outbox";

/// Writes each email as `<message id>.eml` (RFC 5322, readable by any mail
/// client) and each WhatsApp message as `<message id>.whatsapp.json` (a
/// WhatsApp Cloud API `/messages` request body).
///
/// Files are named by message id and written via a temporary file and a
/// rename. A repeated delivery of the same message replaces its file, so each
/// message appears exactly once.
///
/// Emails use the rendered subject and body. WhatsApp payloads are template
/// messages (what the Cloud API requires for business-initiated messages):
/// the notification type is the template name, the template locale is the
/// language, and the variables are named parameters. The rendered WhatsApp
/// text is the body of that template as registered with Meta.
#[derive(Debug, Clone)]
pub struct FileProvider {
    dir: PathBuf,
    from: Mailbox,
}

impl Default for FileProvider {
    fn default() -> Self {
        Self::new(DEFAULT_OUTBOX_DIR)
    }
}

impl FileProvider {
    /// Writes to `dir` (created when needed), with the sender `mild-notify <noreply@localhost>`.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            from: "mild-notify <noreply@localhost>"
                .parse()
                .expect("valid default sender"),
        }
    }

    /// Sender address for emails.
    pub fn with_from(mut self, from: Mailbox) -> Self {
        self.from = from;
        self
    }

    /// The folder it writes to.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Name of the file a message is written to.
    pub fn file_name(message: &OutgoingMessage) -> String {
        match message.channel {
            Channel::Email => format!("{}.eml", message.id),
            Channel::WhatsApp => format!("{}.whatsapp.json", message.id),
            Channel::Inbox => format!("{}.inbox.json", message.id),
        }
    }

    /// The `.eml` file contents for an email message.
    pub fn email(&self, message: &OutgoingMessage) -> Result<Vec<u8>, ProviderError> {
        Ok(super::email::build(&self.from, message)?.formatted())
    }

    /// The WhatsApp Cloud API request body for a template message. Variables
    /// become named body parameters. The message id goes into
    /// `biz_opaque_callback_data`, so status webhooks can be matched to it.
    pub fn whatsapp(message: &OutgoingMessage) -> Result<Value, ProviderError> {
        super::whatsapp::template_payload(message)
    }
}

#[async_trait]
impl Provider for FileProvider {
    fn name(&self) -> &str {
        "file"
    }

    fn supports(&self, channel: Channel) -> bool {
        matches!(channel, Channel::Email | Channel::WhatsApp)
    }

    async fn deliver(&self, message: &OutgoingMessage) -> Result<Delivered, ProviderError> {
        let contents = match message.channel {
            Channel::Email => self.email(message)?,
            Channel::WhatsApp => {
                let mut json = serde_json::to_vec_pretty(&Self::whatsapp(message)?)
                    .map_err(|e| ProviderError::permanent(e.to_string()))?;
                json.push(b'\n');
                json
            }
            Channel::Inbox => {
                return Err(ProviderError::permanent(
                    "the file provider does not deliver inbox messages",
                ));
            }
        };
        let name = Self::file_name(message);
        let io_err = |what: &str, path: &Path, e: std::io::Error| {
            ProviderError::transient(format!("{what} {}: {e}", path.display()))
        };

        tokio::fs::create_dir_all(&self.dir)
            .await
            .map_err(|e| io_err("cannot create", &self.dir, e))?;
        // Write to a unique hidden temp file, then rename: readers never see a
        // partial file, and concurrent retries cannot interleave.
        let tmp = self
            .dir
            .join(format!(".{name}.{}.tmp", uuid::Uuid::now_v7()));
        let path = self.dir.join(&name);
        tokio::fs::write(&tmp, contents)
            .await
            .map_err(|e| io_err("cannot write", &tmp, e))?;
        if let Err(e) = tokio::fs::rename(&tmp, &path).await {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(io_err("cannot rename to", &path, e));
        }
        Ok(Delivered {
            response: Some(format!("wrote {}", path.display())),
            provider_message_id: Some(name),
        })
    }
}
