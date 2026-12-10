//! Masking recipients in the delivery log.
//!
//! Phone numbers (`+62*******7890`) and email addresses (`a***@e***.com`)
//! are shown masked, provider responses and errors are stored with them
//! masked, and retention masks them on the message itself. Inbox recipients
//! are user ids and are shown as they are.

use crate::entity::Channel;

/// `+62 812-3456-7890` -> `+62*******7890`: the first two digits (usually
/// the country code) and the last four stay.
pub fn phone(number: &str) -> String {
    match crate::provider::whatsapp_number(number) {
        Some(d) if d.len() > 6 => {
            format!(
                "+{}{}{}",
                &d[..2],
                "*".repeat(d.len() - 6),
                &d[d.len() - 4..]
            )
        }
        _ if is_masked(number) => number.to_owned(),
        _ => "***".to_owned(),
    }
}

/// Whether `text` is already a masked number.
pub fn is_masked(text: &str) -> bool {
    text.contains('*')
}

/// `"Ada" <Ada@Example.com>` -> `a***@e***.com`: the first letter of the
/// mailbox and of the domain, and the top-level domain. The display name,
/// being a person's name, is dropped.
pub fn email(address: &str) -> String {
    let Some(normalized) = crate::suppression::normalize(Channel::Email, address) else {
        return if is_masked(address) {
            address.to_owned()
        } else {
            "***".to_owned()
        };
    };
    let (local, domain) = normalized.split_once('@').unwrap_or((&normalized, ""));
    let first = |s: &str| s.chars().next().map(String::from).unwrap_or_default();
    let tld = domain.rsplit_once('.').map(|(_, t)| t).unwrap_or("");
    format!("{}***@{}***.{tld}", first(local), first(domain))
}

/// How a recipient appears in the log.
pub fn recipient(channel: Channel, recipient: &str) -> String {
    match channel {
        Channel::WhatsApp => phone(recipient),
        Channel::Email => email(recipient),
        Channel::Inbox => recipient.to_owned(),
    }
}

/// Replaces every occurrence of `needle` in `text`, ignoring ASCII case.
fn replace_ignore_case(text: &str, needle: &str, with: &str) -> String {
    if needle.is_empty() {
        return text.to_owned();
    }
    let (lower_text, lower_needle) = (text.to_ascii_lowercase(), needle.to_ascii_lowercase());
    let mut out = String::with_capacity(text.len());
    let mut rest = 0;
    while let Some(found) = lower_text[rest..].find(&lower_needle) {
        out.push_str(&text[rest..rest + found]);
        out.push_str(with);
        rest += found + needle.len();
    }
    out.push_str(&text[rest..]);
    out
}

/// `text` with `recipient` masked wherever it appears: a phone number as
/// written, as digits or as `+digits`; an email address in any letter case.
/// Inbox: unchanged.
pub fn scrub(text: &str, channel: Channel, recipient: &str) -> String {
    match channel {
        Channel::Inbox => return text.to_owned(),
        Channel::Email => {
            let Some(address) = crate::suppression::normalize(Channel::Email, recipient) else {
                return text.to_owned();
            };
            return replace_ignore_case(text, &address, &email(&address));
        }
        Channel::WhatsApp => {}
    }
    let Some(digits) = crate::provider::whatsapp_number(recipient) else {
        return text.to_owned();
    };
    let masked = phone(&digits);
    let mut forms = [recipient.trim().to_owned(), format!("+{digits}"), digits];
    // Longest first, so "+62..." is replaced before its digits.
    forms.sort_by_key(|f| std::cmp::Reverse(f.len()));
    forms
        .iter()
        .filter(|f| !f.is_empty())
        .fold(text.to_owned(), |t, form| t.replace(form.as_str(), &masked))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phone_numbers_are_masked() {
        assert_eq!(phone("+62 812-3456-7890"), "+62*******7890");
        assert_eq!(phone("6281234567890"), "+62*******7890");
        assert_eq!(phone("+1 (555) 123-4567"), "+15*****4567");
        assert_eq!(phone("+62*******7890"), "+62*******7890", "already masked");
        assert_eq!(phone("not a number"), "***");
    }

    #[test]
    fn scrub_replaces_every_form_of_the_number() {
        let text = r#"{"contacts":[{"input":"+62 812-3456-7890","wa_id":"6281234567890"}], "to": "+6281234567890"}"#;
        let clean = scrub(text, Channel::WhatsApp, "+62 812-3456-7890");
        assert!(!clean.contains("3456"), "{clean}");
        assert_eq!(clean.matches("+62*******7890").count(), 3, "{clean}");
        let smtp = "550 5.1.1 <Ada@Example.com>: Recipient address rejected";
        assert_eq!(
            scrub(smtp, Channel::Email, "Ada <ada@example.com>"),
            "550 5.1.1 <a***@e***.com>: Recipient address rejected"
        );
    }

    #[test]
    fn email_addresses_are_masked() {
        assert_eq!(email("ada@example.com"), "a***@e***.com");
        assert_eq!(
            email(r#""Ada Lovelace" <ADA@Example.COM>"#),
            "a***@e***.com"
        );
        assert_eq!(email("bob@mail.joke.id"), "b***@m***.id");
        assert_eq!(email("a***@e***.com"), "a***@e***.com", "already masked");
        assert_eq!(email("not an address"), "***");
        assert_eq!(
            recipient(Channel::Email, "ada@example.com"),
            "a***@e***.com"
        );
        let id = "0193aaaa-0000-7000-8000-0000000000ad";
        assert_eq!(recipient(Channel::Inbox, id), id);
    }
}
