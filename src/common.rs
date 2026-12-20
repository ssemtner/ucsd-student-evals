use crate::cookies::{get_cookies, reauth};
use crate::settings;
use anyhow::Result;
use indicatif::{ProgressBar, ProgressState, ProgressStyle};
use reqwest::header::HeaderValue;
use reqwest::redirect::Policy;
use reqwest::{Client, Proxy, RequestBuilder, Response};
use std::collections::VecDeque;
use std::fmt::Write;
use std::future::Future;
use std::sync::Mutex;

pub fn progress_bar(max: u64) -> ProgressBar {
    let pb = ProgressBar::new(max);
    pb.set_style(
        ProgressStyle::with_template(
            "[{elapsed_precise}] [{wide_bar:.cyan/blue}] {pos}/{len} ({eta})",
        )
        .unwrap()
        .with_key("eta", |state: &ProgressState, w: &mut dyn Write| {
            write!(w, "{:.1}s", state.eta().as_secs_f64()).unwrap()
        })
        .progress_chars("#>-"),
    );
    pb
}

fn client(cookie: &str) -> Result<Client> {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        "User-Agent",
        HeaderValue::from_static("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/123.0.0.0 Safari/537.3"),
    );
    headers.insert("Cookie", HeaderValue::from_str(cookie)?);

    let mut builder = Client::builder()
        .timeout(std::time::Duration::from_secs(120))
        // An expired session redirects to Logout.aspx; following it would also end
        // the shibboleth session, so stop at the redirect and report it instead.
        .redirect(Policy::none())
        .default_headers(headers);
    if let (Some(username), Some(password)) =
        (&settings().proxy_username, &settings().proxy_password)
    {
        builder = builder.proxy(
            Proxy::all(format!("{}:5000", settings().service_url))?.basic_auth(username, password),
        );
    }
    Ok(builder.build()?)
}

/// One client per session in cookies.txt.
pub fn clients() -> Result<Vec<Client>> {
    get_cookies().iter().map(|cookie| client(cookie)).collect()
}

#[derive(Debug)]
pub struct SessionExpired;

impl std::fmt::Display for SessionExpired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "session expired (redirected to login)")
    }
}

impl std::error::Error for SessionExpired {}

fn is_expired(err: &anyhow::Error) -> bool {
    err.downcast_ref::<SessionExpired>().is_some()
}

/// Network errors, error statuses and expired sessions; not parse errors.
fn is_retryable(err: &anyhow::Error) -> bool {
    is_expired(err) || err.downcast_ref::<reqwest::Error>().is_some()
}

/// Sends a request, turning a redirect (expired session) or error status into an error.
pub async fn send(req: RequestBuilder) -> Result<Response> {
    let res = req.send().await?;
    if res.status().is_redirection() {
        return Err(SessionExpired.into());
    }
    Ok(res.error_for_status()?)
}

/// Runs `f` on every item with one worker per client. Each worker pulls from a
/// shared queue, so the work spreads across sessions. A worker whose session
/// expires stops; the items it didn't get to are returned as leftovers.
async fn run_workers<T, R, F, Fut>(
    clients: &[Client],
    items: Vec<T>,
    f: &F,
) -> (Vec<(T, Result<R>)>, Vec<T>)
where
    T: Clone,
    F: Fn(Client, T) -> Fut,
    Fut: Future<Output = Result<R>>,
{
    let queue = Mutex::new(VecDeque::from(items));
    let results = futures::future::join_all(clients.iter().map(|client| {
        let queue = &queue;
        async move {
            let mut out = Vec::new();
            loop {
                let Some(item) = queue.lock().unwrap().pop_front() else {
                    break;
                };
                let res = f(client.clone(), item.clone()).await;
                let expired = matches!(&res, Err(e) if is_expired(e));
                out.push((item, res));
                if expired {
                    break;
                }
            }
            out
        }
    }))
    .await;
    let leftover = queue.into_inner().unwrap().into();
    (results.into_iter().flatten().collect(), leftover)
}

const MAX_ROUNDS: usize = 3;

/// Runs `f` over `items` in parallel across all sessions in cookies.txt
/// (one in-flight request per session, since the server serializes requests
/// within a session). Failed items are retried, re-authenticating first if any
/// session expired. Returns the successes and the items that still failed.
/// Only request errors are retried; other errors (e.g. parsing) fail immediately.
pub async fn run_parallel<T, R, F, Fut>(
    items: Vec<T>,
    pb: &ProgressBar,
    f: F,
) -> Result<(Vec<R>, Vec<(T, anyhow::Error)>)>
where
    T: Clone,
    F: Fn(Client, T) -> Fut,
    Fut: Future<Output = Result<R>>,
{
    let mut pool = clients()?;
    let mut pending = items;
    let mut done = Vec::new();
    // Parse errors and the like won't change on retry; they are returned as-is.
    let mut permanent = Vec::new();

    for round in 1..=MAX_ROUNDS {
        let (results, leftover) = run_workers(&pool, pending, &f).await;

        let mut retryable = Vec::new();
        for (item, res) in results {
            match res {
                Ok(r) => {
                    pb.inc(1);
                    done.push(r);
                }
                Err(e) if is_retryable(&e) => retryable.push((item, e)),
                Err(e) => permanent.push((item, e)),
            }
        }
        let expired = retryable.iter().filter(|(_, e)| is_expired(e)).count();

        if (retryable.is_empty() && leftover.is_empty()) || round == MAX_ROUNDS {
            permanent.extend(retryable);
            permanent.extend(leftover.into_iter().map(|item| (item, SessionExpired.into())));
            return Ok((done, permanent));
        }

        eprintln!(
            "[!] round {round}: {} request errors ({expired} expired sessions), {} not attempted; retrying",
            retryable.len(),
            leftover.len()
        );
        if expired > 0 {
            reauth().await?;
            pool = clients()?;
        }
        pending = retryable.into_iter().map(|(item, _)| item).chain(leftover).collect();
    }

    unreachable!()
}
