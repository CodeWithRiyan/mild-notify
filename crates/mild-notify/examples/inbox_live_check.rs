//! Browser check for the live inbox: a new message appears without a reload.
//!
//!     cargo run --example inbox_live                 (in one terminal)
//!     cargo run --example inbox_live_check [URL]     (default http://127.0.0.1:8090)
//!
//! Drives headless Chromium (`CHROME=/path/to/chrome`, else Playwright's or
//! the system's) over the DevTools protocol. It opens the demo page, sends
//! one message by clicking the page's button and one from outside the page
//! (like the application's backend). It checks that each message appears in
//! the right inbox only and that the page never reloads, then saves a
//! screenshot to `target/inbox-live.png`.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use chromiumoxide::Page;
use chromiumoxide::browser::{Browser, BrowserConfig};
use chromiumoxide::page::ScreenshotParams;
use futures_util::StreamExt;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn find_chrome() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("CHROME") {
        return Some(path.into());
    }
    let home = std::env::var("HOME").unwrap_or_default();
    let roots = [
        PathBuf::from("/usr/local/opt/playwright-browsers"),
        PathBuf::from(format!("{home}/.cache/ms-playwright")),
    ];
    for root in roots {
        let Ok(entries) = std::fs::read_dir(&root) else {
            continue;
        };
        let mut dirs: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        dirs.sort();
        for dir in dirs.iter().rev().filter(|d| {
            d.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("chromium-"))
        }) {
            for sub in ["chrome-linux64/chrome", "chrome-linux/chrome"] {
                let chrome = dir.join(sub);
                if chrome.exists() {
                    return Some(chrome);
                }
            }
        }
    }
    ["chromium", "chromium-browser", "google-chrome"]
        .iter()
        .find_map(|name| which(name))
}

fn which(name: &str) -> Option<PathBuf> {
    std::env::var_os("PATH")?
        .to_str()?
        .split(':')
        .map(|dir| PathBuf::from(dir).join(name))
        .find(|p| p.exists())
}

/// Evaluates `js` until it returns `true`, or fails after `timeout`.
async fn wait_for(page: &Page, js: &str, what: &str, timeout: Duration) -> Result<()> {
    let start = Instant::now();
    loop {
        if page
            .evaluate(js)
            .await?
            .into_value::<bool>()
            .unwrap_or(false)
        {
            return Ok(());
        }
        if start.elapsed() > timeout {
            return Err(format!("timed out waiting for {what}").into());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn count(page: &Page, selector: &str) -> Result<u64> {
    let js = format!("document.querySelectorAll({selector:?}).length");
    Ok(page.evaluate(js).await?.into_value()?)
}

#[tokio::main]
async fn main() -> Result<()> {
    let url = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "http://127.0.0.1:8090".into());
    let chrome = find_chrome().ok_or("Chromium not found; set CHROME=/path/to/chrome")?;
    let config = BrowserConfig::builder()
        .chrome_executable(chrome)
        .no_sandbox()
        .window_size(1000, 640)
        .build()?;
    let (mut browser, mut handler) = Browser::launch(config).await?;
    let events = tokio::spawn(async move { while handler.next().await.is_some() {} });

    let outcome = check(&browser, &url).await;
    browser.close().await?;
    let _ = browser.wait().await;
    events.abort();
    outcome?;
    println!("OK: messages appeared live in the right inbox, no reload");
    Ok(())
}

async fn check(browser: &Browser, url: &str) -> Result<()> {
    let page = browser.new_page(url).await?;
    let long = Duration::from_secs(10);
    for user in ["ada", "bob"] {
        let js = format!("document.querySelector('#{user} .status')?.textContent === 'live'");
        wait_for(&page, &js, &format!("{user}'s stream"), long).await?;
    }
    let (ada0, bob0) = (
        count(&page, "#ada li").await?,
        count(&page, "#bob li").await?,
    );

    // Anything a reload would erase.
    page.evaluate("window.__sameDocument = 'not reloaded'")
        .await?;

    // 1. From the page: Ada's button.
    page.find_element("#ada button.send").await?.click().await?;
    let js = format!(
        "document.querySelectorAll('#ada li').length === {}",
        ada0 + 1
    );
    wait_for(&page, &js, "Ada's message", long).await?;
    let first: String = page
        .evaluate("document.querySelector('#ada li .title').textContent")
        .await?
        .into_value()?;
    if !first.contains("has shipped") {
        return Err(format!("unexpected title {first:?}").into());
    }
    tokio::time::sleep(Duration::from_millis(800)).await;
    if count(&page, "#bob li").await? != bob0 {
        return Err("Bob got Ada's message".into());
    }

    // 2. From outside the page, like the application's backend.
    let sent = reqwest::Client::new()
        .post(format!("{url}/demo/send?user=bob"))
        .send()
        .await?;
    if sent.status() != reqwest::StatusCode::ACCEPTED {
        return Err(format!("demo send: {}", sent.status()).into());
    }
    let js = format!(
        "document.querySelectorAll('#bob li').length === {}",
        bob0 + 1
    );
    wait_for(&page, &js, "Bob's message", long).await?;
    tokio::time::sleep(Duration::from_millis(800)).await;
    if count(&page, "#ada li").await? != ada0 + 1 {
        return Err("Ada got Bob's message".into());
    }

    let same: String = page.evaluate("window.__sameDocument").await?.into_value()?;
    let navigations: u64 = page
        .evaluate("performance.getEntriesByType('navigation').length")
        .await?
        .into_value()?;
    if same != "not reloaded" || navigations != 1 {
        return Err("the page reloaded".into());
    }
    wait_for(
        &page,
        "document.querySelector('#ada .badge').textContent !== '0'",
        "Ada's badge",
        long,
    )
    .await?;
    page.save_screenshot(ScreenshotParams::builder().build(), "target/inbox-live.png")
        .await?;

    // Mark all read updates the badge live too.
    page.find_element("#ada button.read-all")
        .await?
        .click()
        .await?;
    wait_for(
        &page,
        "document.querySelector('#ada .badge').textContent === '0'",
        "Ada's badge to clear",
        long,
    )
    .await?;
    Ok(())
}
