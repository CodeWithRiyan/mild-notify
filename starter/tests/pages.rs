//! Walks the starter's pages like a person would: each test starts its own
//! starter (own folder, random port) and uses only HTTP.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use chrono::{Timelike, Utc};
use reqwest::StatusCode;
use reqwest::header::{COOKIE, LOCATION, ORIGIN};

struct Site {
    running: Option<starter::Running>,
    base: String,
    dir: PathBuf,
    client: reqwest::Client,
    /// Who "you" are (the starter's cookie).
    me: &'static str,
}

impl Site {
    async fn start() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "starter-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let running = starter::start(starter::Config {
            addr: "127.0.0.1:0".parse().unwrap(),
            dir: dir.clone(),
        })
        .await
        .unwrap();
        Self {
            base: format!("http://{}", running.addr),
            running: Some(running),
            dir,
            client: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap(),
            me: "ada",
        }
    }

    async fn stop(mut self) {
        self.running.take().unwrap().shutdown().await;
        let _ = std::fs::remove_dir_all(&self.dir);
    }

    async fn get(&self, path: &str) -> (StatusCode, String) {
        let r = self
            .client
            .get(format!("{}{path}", self.base))
            .header(COOKIE, format!("starter_user={}", self.me))
            .send()
            .await
            .unwrap();
        (r.status(), r.text().await.unwrap())
    }

    async fn page(&self, path: &str) -> String {
        let (status, body) = self.get(path).await;
        assert_eq!(status, StatusCode::OK, "GET {path}: {body}");
        body
    }

    /// Posts a form as the browser would (same origin); returns the status
    /// and where it redirects (or the page it shows).
    async fn post(&self, path: &str, form: &[(&str, &str)]) -> (StatusCode, String) {
        let r = self
            .client
            .post(format!("{}{path}", self.base))
            .header(COOKIE, format!("starter_user={}", self.me))
            .header(ORIGIN, &self.base)
            .form(form)
            .send()
            .await
            .unwrap();
        let status = r.status();
        match r.headers().get(LOCATION) {
            Some(to) => (status, to.to_str().unwrap().to_owned()),
            None => (status, r.text().await.unwrap()),
        }
    }

    /// Sends from the Send page; returns the trace page it leads to.
    async fn send(&self, form: &[(&str, &str)]) -> String {
        let (status, to) = self.post("/send", form).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{to}");
        assert!(to.starts_with("/log/"), "{to}");
        to
    }

    /// The page once it shows `text` (the worker runs in the background).
    async fn wait_for(&self, path: &str, text: &str) -> String {
        let mut last = String::new();
        for _ in 0..100 {
            last = self.page(path).await;
            if last.contains(text) {
                return last;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!(
            "{path} never showed {text:?}; last:\n{}",
            visible_text(&last)
        );
    }
}

/// The page without tags, for readable failures and simple checks.
fn visible_text(html: &str) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    for c in html.chars() {
        match c {
            '<' => in_tag = true,
            '>' => {
                in_tag = false;
                out.push(' ');
            }
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn message_id(trace_path: &str) -> &str {
    trace_path
        .trim_start_matches("/log/")
        .split('?')
        .next()
        .unwrap()
}

const WELCOME_EMAIL_TO_ADA: &[(&str, &str)] = &[
    ("type", "welcome"),
    ("user", "ada"),
    ("channel", "email"),
    ("locale", "en"),
    ("var.name", "Ada"),
    ("to", ""),
];

#[tokio::test(flavor = "multi_thread")]
async fn every_page_opens_and_a_sent_email_reaches_the_outbox_folder() {
    let site = Site::start().await;
    for path in [
        "/",
        "/send",
        "/my/inbox",
        "/log",
        "/my/preferences",
        "/outbox",
    ] {
        site.page(path).await;
    }
    // The banner names the secrets this process does not have.
    let home = site.page("/").await;
    let unset: Vec<&str> = ["MILD_ENCRYPTION_KEY", "MILD_INBOX_JWT_SECRET"]
        .into_iter()
        .filter(|v| std::env::var(v).map_or(true, |x| x.trim().is_empty()))
        .collect();
    assert_eq!(home.contains("Not set:"), !unset.is_empty());
    for var in unset {
        assert!(home.contains(&format!("<code>{var}</code>")), "names {var}");
    }

    let trace = site.send(WELCOME_EMAIL_TO_ADA).await;
    assert!(trace.ends_with("?notice=sent"), "{trace}");
    let page = site.wait_for(&trace, "final status: sent").await;
    let text = visible_text(&page);
    assert!(text.contains("attempt 1: file accepted it"), "{text}");
    assert!(text.contains("a***@e***.com"), "masked: {text}");
    assert!(!page.contains("ada@example.com"), "never the address");
    assert!(!page.contains("http-equiv=\"refresh\""), "done: no refresh");

    let id = message_id(&trace);
    let outbox = site.page("/outbox").await;
    assert!(outbox.contains(&format!("{id}.eml")), "listed");
    let eml = site.page(&format!("/outbox/{id}.eml")).await;
    assert!(eml.contains("Subject: Welcome, Ada!"), "{eml}");
    assert!(eml.contains("To: ada@example.com"));
    assert!(
        site.dir.join("outbox").join(format!("{id}.eml")).is_file(),
        "written in the starter's own folder"
    );

    // The log lists it, found by the full address.
    let log = site.page("/log?recipient=ada%40example.com").await;
    assert!(log.contains(&format!("/log/{id}")));
    assert!(
        !site
            .page("/log?recipient=bob%40example.com")
            .await
            .contains(&format!("/log/{id}"))
    );
    site.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn each_user_reads_their_own_inbox() {
    let mut site = Site::start().await;
    let trace = site
        .send(&[
            ("type", "order_shipped"),
            ("user", "ada"),
            ("channel", "inbox"),
            ("locale", "en"),
            ("var.name", "Ada"),
            ("var.order_number", "INV-7"),
            ("var.tracking_url", "https://example.com/t/7"),
            ("to", ""),
        ])
        .await;
    site.wait_for(&trace, "final status: sent").await;

    let inbox = site.page("/my/inbox").await;
    assert!(inbox.contains("INV-7"), "{}", visible_text(&inbox));
    assert!(inbox.contains("<span class=\"count\">1</span>"), "1 unread");
    let action = inbox
        .split("action=\"")
        .map(|s| s.split('"').next().unwrap())
        .find(|a| a.ends_with("/read") && a.starts_with("/my/inbox/"))
        .expect("a Mark read button")
        .to_owned();

    site.me = "bob";
    assert!(!site.page("/my/inbox").await.contains("INV-7"), "not Bob's");
    // Bob cannot mark Ada's item read.
    assert_eq!(site.post(&action, &[]).await.0, StatusCode::NOT_FOUND);

    site.me = "ada";
    assert_eq!(
        site.post(&action, &[]).await,
        (StatusCode::SEE_OTHER, "/my/inbox?notice=read".into())
    );
    let inbox = site.page("/my/inbox").await;
    assert!(!inbox.contains("class=\"count\""), "nothing unread");
    assert!(visible_text(&inbox).contains("read 20"), "shows when");

    // "You are" switches with a cookie and goes back to the page.
    let r = site
        .client
        .post(format!("{}/as", site.base))
        .form(&[("user", "bob"), ("back", "/my/inbox")])
        .send()
        .await
        .unwrap();
    assert_eq!(r.headers()[LOCATION], "/my/inbox");
    assert!(
        r.headers()["set-cookie"]
            .to_str()
            .unwrap()
            .starts_with("starter_user=bob;")
    );
    site.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn opting_out_then_replaying_shows_in_the_trace() {
    let site = Site::start().await;
    // Untick welcome by email; keep the rest on.
    let prefs = site.page("/my/preferences").await;
    let boxes: Vec<&str> = prefs
        .split("type=\"checkbox\" name=\"")
        .skip(1)
        .map(|s| s.split('"').next().unwrap())
        .collect();
    assert!(boxes.contains(&"welcome.email"), "{boxes:?}");
    let keep: Vec<(&str, &str)> = boxes
        .iter()
        .filter(|b| **b != "welcome.email")
        .map(|b| (*b, "on"))
        .collect();
    assert_eq!(
        site.post("/my/preferences", &keep).await,
        (
            StatusCode::SEE_OTHER,
            "/my/preferences?notice=prefs_saved".into()
        )
    );
    let prefs = site.page("/my/preferences").await;
    assert!(prefs.contains("name=\"welcome.email\">"), "unticked");
    assert!(
        prefs.contains("name=\"welcome.inbox\" checked>"),
        "others kept"
    );

    let trace = site.send(WELCOME_EMAIL_TO_ADA).await;
    let page = site.wait_for(&trace, "final status: opted_out").await;
    assert!(page.contains(">Replay</button>"));

    // Still off: the replay is refused, and says so.
    let id = message_id(&trace).to_owned();
    let replay = format!("/log/{id}/replay");
    let (_, to) = site.post(&replay, &[]).await;
    assert_eq!(to, format!("/log/{id}?notice=replay_opted_out"));

    // On again: the replay goes through and is sent.
    let all: Vec<(&str, &str)> = boxes.iter().map(|b| (*b, "on")).collect();
    site.post("/my/preferences", &all).await;
    let (_, to) = site.post(&replay, &[]).await;
    assert_eq!(to, format!("/log/{id}?notice=replayed"));
    let page = site.wait_for(&to, "final status: sent").await;
    let text = visible_text(&page);
    for event in [
        "not sent: opted out: the user turned off welcome on email",
        "replay: refused",
        "replay: queued again (was opted_out)",
        "attempt 1: file accepted it",
    ] {
        assert!(text.contains(event), "{event:?} in {text}");
    }
    assert!(
        !page.contains(">Replay</button>"),
        "sent: nothing to replay"
    );
    site.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn quiet_hours_and_failures_show_in_the_trace() {
    let site = Site::start().await;
    // Quiet from an hour ago to an hour from now, in UTC.
    let hour = Utc::now().hour();
    let starts = format!("{:02}:00", (hour + 23) % 24);
    let ends = format!("{:02}:00", (hour + 1) % 24);
    let (status, _) = site
        .post(
            "/my/preferences/quiet-hours",
            &[
                ("action", "save"),
                ("time_zone", "UTC"),
                ("starts_at", &starts),
                ("ends_at", &ends),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert!(site.page("/my/preferences").await.contains("Quiet now"));

    let trace = site
        .send(&[
            ("type", "welcome"),
            ("user", "ada"),
            ("channel", "whatsapp"),
            ("locale", "id"),
            ("var.name", "Ada"),
            ("to", ""),
        ])
        .await;
    let page = site.wait_for(&trace, "waiting for quiet hours").await;
    let text = visible_text(&page);
    assert!(text.contains("It waits for the end of the user"), "{text}");
    assert!(
        text.contains(&format!("T{ends}:00+00:00 (UTC)")),
        "waits until the end: {text}"
    );
    assert!(text.contains("+62*******7890"), "masked number: {text}");
    assert!(
        !page.contains("http-equiv=\"refresh\""),
        "waits an hour: no refresh"
    );

    // An urgent type does not wait.
    let reset = site
        .send(&[
            ("type", "password_reset"),
            ("user", "ada"),
            ("channel", "email"),
            ("locale", "en"),
            ("var.name", "Ada"),
            ("var.reset_url", "https://example.com/r/1"),
            ("var.expires_minutes", "30"),
            ("to", ""),
        ])
        .await;
    site.wait_for(&reset, "final status: sent").await;

    let (status, _) = site
        .post("/my/preferences/quiet-hours", &[("action", "clear")])
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert!(site.page("/my/preferences").await.contains("None set."));

    // A number WhatsApp cannot take fails for good; it can be replayed.
    let failed = site
        .send(&[
            ("type", "welcome"),
            ("user", "bob"),
            ("channel", "whatsapp"),
            ("locale", "en"),
            ("var.name", "Bob"),
            ("to", "not-a-number"),
        ])
        .await;
    let page = site.wait_for(&failed, "final status: failed").await;
    assert!(visible_text(&page).contains("invalid WhatsApp recipient"));
    assert!(page.contains(">Replay</button>"));
    let failed_list = site.page("/log?status=failed").await;
    assert!(failed_list.contains(&format!("/log/{}", message_id(&failed))));
    assert!(!failed_list.contains(&format!("/log/{}", message_id(&reset))));
    site.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn bad_input_is_refused_with_a_reason() {
    let site = Site::start().await;
    // A type not sent on that channel: the form comes back with the error.
    let (status, body) = site
        .post(
            "/send",
            &[
                ("type", "password_reset"),
                ("user", "ada"),
                ("channel", "whatsapp"),
                ("locale", "en"),
                ("var.name", "Ada"),
                ("var.reset_url", "https://example.com/r/1"),
                ("var.expires_minutes", "30"),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        visible_text(&body).contains("does not support channel whatsapp"),
        "{}",
        visible_text(&body)
    );
    let (status, body) = site
        .post(
            "/my/preferences/quiet-hours",
            &[
                ("action", "save"),
                ("time_zone", "Mars/Olympus"),
                ("starts_at", "22:00"),
                ("ends_at", "07:00"),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body.contains("unknown time zone"));
    let (_, body) = site.get("/log?status=lost&from=yesterday").await;
    assert!(body.contains("unknown status"));
    assert!(body.contains("expected a date"));

    // Another site cannot press the buttons.
    let r = site
        .client
        .post(format!("{}/send", site.base))
        .header(ORIGIN, "http://evil.example")
        .form(WELCOME_EMAIL_TO_ADA)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    assert!(
        site.page("/log").await.contains("No messages yet"),
        "nothing was sent"
    );

    // Only message files are shown from the outbox folder.
    for path in [
        "/outbox/..%2Fstarter.db",
        "/outbox/starter.db",
        "/outbox/01a203ab-5d8f-73be-8eac-c89aa6258689.eml",
    ] {
        assert_eq!(site.get(path).await.0, StatusCode::NOT_FOUND, "{path}");
    }
    // Unknown messages.
    assert_eq!(
        site.get("/log/01a203ab-5d8f-73be-8eac-c89aa6258689")
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    site.stop().await;
}
