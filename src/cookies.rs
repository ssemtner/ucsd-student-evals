use crate::settings;
use anyhow::{bail, Result};
use indicatif::{ProgressBar, ProgressStyle};
use serde::Deserialize;
use std::fs;
use std::time::Duration;

const FILENAME: &str = "cookies.txt";

/// One `Cookie` header per line, each an independent ASP.NET session.
pub fn get_cookies() -> Vec<String> {
    fs::read_to_string(FILENAME)
        .expect("Cookies file not found")
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(String::from)
        .collect()
}

#[derive(Deserialize)]
struct CookiesResponse {
    name: String,
    value: String,
}

/// Fetches `sessions` independent sessions from the cookie provider into cookies.txt.
pub async fn fetch_cookies(token: &str, sessions: usize) -> Result<usize> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(300))
        .build()?;
    let res = client
        .post(format!("{}/cookies", settings().service_url))
        .query(&[("n", sessions)])
        .header("Authorization", token)
        .send()
        .await?;
    if !res.status().is_success() {
        bail!(
            "cookie provider returned {}: {}",
            res.status(),
            res.text().await?
        );
    }
    let lines = res
        .json::<Vec<Vec<CookiesResponse>>>()
        .await?
        .iter()
        .map(|session| {
            session
                .iter()
                .map(|c| format!("{}={}", c.name, c.value))
                .collect::<Vec<_>>()
                .join("; ")
        })
        .collect::<Vec<_>>();
    fs::write(FILENAME, lines.join("\n") + "\n")?;

    Ok(lines.len())
}

pub async fn reauth() -> Result<()> {
    let pb = ProgressBar::new_spinner();
    pb.enable_steady_tick(Duration::from_millis(80));
    pb.set_style(ProgressStyle::with_template("{spinner:.blue} {msg}")?);
    pb.set_message(format!("Fetching {} sessions", settings().sessions));

    let n = fetch_cookies(&settings().cookies_token, settings().sessions).await?;

    pb.finish_with_message(format!("Got {n} sessions"));

    Ok(())
}
