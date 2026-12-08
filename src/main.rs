use reqwest::header::{
    HeaderMap, HeaderValue, ACCEPT, ACCEPT_LANGUAGE, CACHE_CONTROL, PRAGMA,
    UPGRADE_INSECURE_REQUESTS, USER_AGENT,
};
use reqwest::{Client as HttpClient, Proxy as HttpProxy, Url};
use scraper::{Html, Selector};
use serde::{Deserialize, Serialize};
use serenity::all::ChannelId;
use serenity::all::UserId;
use serenity::http::Http as DiscordHttp;
use serenity::prelude::Mentionable;
use std::env;
use std::error::Error;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::time::sleep;

type AppResult<T> = Result<T, Box<dyn Error>>;

const DEFAULT_POLL_INTERVAL_SECS: u64 = 60;
const DEFAULT_STATE_FILE: &str = "chapter_state.txt";
const DEFAULT_USER_AGENT: &str =
    "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/135.0.0.0 Safari/537.36";
const DEFAULT_STARTUP_RETRY_SECS: u64 = 15;
const DEFAULT_HEALTH_ADDR: &str = "0.0.0.0:8080";
const DEFAULT_HEALTH_STALE_AFTER_SECS: u64 = 15 * 60;
const DEFAULT_FLARESOLVERR_TIMEOUT_SECS: u64 = 60;
const FAILURE_UPSTREAM: u8 = 1;
const FAILURE_DISCORD: u8 = 1 << 1;
const FAILURE_STATE: u8 = 1 << 2;

struct HealthState {
    failures: AtomicU8,
    failure_since: AtomicU64,
}

impl HealthState {
    fn new() -> Self {
        Self {
            failures: AtomicU8::new(0),
            failure_since: AtomicU64::new(0),
        }
    }

    fn fail(&self, failure: u8) {
        let previous = self.failures.fetch_or(failure, Ordering::Relaxed);
        if previous == 0 {
            self.failure_since.store(unix_timestamp(), Ordering::Relaxed);
        }
        if previous & failure == 0 {
            eprintln!(
                "Health dependency failed: {} (active failures: {}).",
                failure_name(failure),
                previous | failure
            );
        }
    }

    fn recover(&self, failure: u8) {
        let previous = self.failures.fetch_and(!failure, Ordering::Relaxed);
        if previous & !failure == 0 {
            self.failure_since.store(0, Ordering::Relaxed);
        }
        if previous & failure != 0 {
            println!(
                "Health dependency recovered: {} (active failures: {}).",
                failure_name(failure),
                previous & !failure
            );
        }
    }
}

fn failure_name(failure: u8) -> &'static str {
    match failure {
        FAILURE_UPSTREAM => "upstream fetch",
        FAILURE_DISCORD => "Discord notification",
        FAILURE_STATE => "state storage",
        _ => "unknown",
    }
}

struct Config {
    discord_token: String,
    channel_id: ChannelId,
    url: Url,
    poll_interval: Duration,
    proxy_url: Option<String>,
    state_file: PathBuf,
    health_addr: String,
    health_stale_after: Duration,
    flaresolverr: Option<FlaresolverrConfig>,
}

struct FlaresolverrConfig {
    endpoint: Url,
    proxy_url: Option<String>,
    timeout: Duration,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct FlaresolverrRequest<'a> {
    cmd: &'static str,
    url: &'a str,
    max_timeout: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    proxy: Option<FlaresolverrProxy<'a>>,
}

#[derive(Serialize)]
struct FlaresolverrProxy<'a> {
    url: &'a str,
}

#[derive(Deserialize)]
struct FlaresolverrResponse {
    status: String,
    message: String,
    solution: Option<FlaresolverrSolution>,
}

#[derive(Deserialize)]
struct FlaresolverrSolution {
    status: u16,
    response: String,
    url: String,
}

impl Config {
    fn from_env() -> AppResult<Self> {
        let discord_token = read_first_env(&["TOKEN", "PRIVATE_KEY"])?;
        let channel_raw = read_first_env(&["CHANNEL", "CHANNEL_ID"])?;
        let channel_id = ChannelId::new(channel_raw.parse()?);

        let url = Url::parse(&env::var("URL")?)?;
        let poll_interval = Duration::from_secs(read_poll_interval_secs()?);
        let proxy_url = read_optional_env("PROXY_URL");
        let state_file = PathBuf::from(
            env::var("STATE_FILE").unwrap_or_else(|_| DEFAULT_STATE_FILE.to_string()),
        );
        let health_addr =
            env::var("HEALTH_ADDR").unwrap_or_else(|_| DEFAULT_HEALTH_ADDR.to_string());
        let health_stale_after = Duration::from_secs(read_u64_env(
            "HEALTH_STALE_AFTER_SECS",
            DEFAULT_HEALTH_STALE_AFTER_SECS,
        )?);
        let flaresolverr = read_optional_env("FLARESOLVERR_URL")
            .map(|raw| build_flaresolverr_config(&raw))
            .transpose()?;

        Ok(Self {
            discord_token,
            channel_id,
            url,
            poll_interval,
            proxy_url,
            state_file,
            health_addr,
            health_stale_after,
            flaresolverr,
        })
    }
}

#[tokio::main]
async fn main() -> AppResult<()> {
    dotenv::dotenv().ok();

    let config = Config::from_env()?;
    println!(
        "Starting chapter updater: target_host={}, poll_interval={}s, state_file={}, proxy_configured={}, fetch_backend={}, health_addr={}, health_stale_after={}s.",
        config.url.host_str().unwrap_or("unknown"),
        config.poll_interval.as_secs(),
        config.state_file.display(),
        config.proxy_url.is_some(),
        if config.flaresolverr.is_some() { "flaresolverr" } else { "direct" },
        config.health_addr,
        config.health_stale_after.as_secs()
    );
    let health = Arc::new(HealthState::new());
    start_health_server(
        &config.health_addr,
        config.health_stale_after,
        Arc::clone(&health),
    )
    .await?;
    let web_client = build_web_client(config.proxy_url.as_deref())?;
    let flaresolverr_client = build_flaresolverr_client(config.flaresolverr.as_ref())?;
    let discord_http = DiscordHttp::new(&config.discord_token);
    let mut last_chapter = initialize_chapter_state(
        &config,
        &web_client,
        flaresolverr_client.as_ref(),
        &health,
    )
    .await?;
    println!("Chapter updater ready; tracking chapter {last_chapter}.");

    loop {
        sleep(config.poll_interval).await;
        println!("Starting scheduled chapter check.");

        match load_chapter_state(&config.state_file) {
            Ok(Some(saved_chapter)) if saved_chapter != last_chapter => {
                println!(
                    "External state update detected: {} -> {}",
                    last_chapter, saved_chapter
                );
                last_chapter = saved_chapter;
                health.recover(FAILURE_STATE);
            }
            Ok(Some(_)) => health.recover(FAILURE_STATE),
            Ok(None) => {
                if let Err(error) = save_chapter_state(&config.state_file, last_chapter) {
                    eprintln!("Failed to recreate chapter state: {error}");
                    health.fail(FAILURE_STATE);
                } else {
                    println!("Recreated missing chapter state with chapter {last_chapter}.");
                    health.recover(FAILURE_STATE);
                }
            }
            Err(error) => {
                eprintln!("Failed to reload chapter state: {error}");
                health.fail(FAILURE_STATE);
            }
        }

        let current_chapter = match fetch_chapter_number(
            &web_client,
            flaresolverr_client.as_ref(),
            config.flaresolverr.as_ref(),
            config.url.clone(),
        )
        .await
        {
            Ok(chapter) => {
                health.recover(FAILURE_UPSTREAM);
                println!(
                    "Chapter fetch succeeded: upstream={chapter}, tracked={last_chapter}."
                );
                chapter
            }
            Err(error) => {
                eprintln!("Fetch failed: {}", format_error_chain(error.as_ref()));
                health.fail(FAILURE_UPSTREAM);
                continue;
            }
        };

        if current_chapter > last_chapter {
            println!(
                "New chapter count detected: {last_chapter} -> {current_chapter}; sending Discord notification."
            );
            match notify_new_chapters(
                &discord_http,
                config.channel_id,
                last_chapter,
                current_chapter,
            )
            .await
            {
                Ok(()) => {
                    health.recover(FAILURE_DISCORD);
                    last_chapter = current_chapter;

                    if let Err(error) = save_chapter_state(&config.state_file, last_chapter) {
                        eprintln!("Failed to persist chapter state: {error}");
                        health.fail(FAILURE_STATE);
                    } else {
                        health.recover(FAILURE_STATE);
                    }

                    println!(
                        "Discord notification delivered; now tracking chapter {}.",
                        last_chapter
                    );
                }
                Err(error) => {
                    eprintln!("Discord notification failed: {error}");
                    health.fail(FAILURE_DISCORD);
                }
            }

            continue;
        }

        if current_chapter < last_chapter {
            eprintln!(
                "Chapter number moved backwards from {} to {}. Resetting local state.",
                last_chapter, current_chapter
            );

            last_chapter = current_chapter;

            if let Err(error) = save_chapter_state(&config.state_file, last_chapter) {
                eprintln!("Failed to persist chapter state: {error}");
                health.fail(FAILURE_STATE);
            } else {
                health.recover(FAILURE_STATE);
            }
        } else {
            println!("Chapter check complete; no new chapters.");
        }
    }
}

async fn start_health_server(
    address: &str,
    stale_after: Duration,
    health: Arc<HealthState>,
) -> AppResult<()> {
    let listener = TcpListener::bind(address).await?;
    println!(
        "Health endpoint listening on http://{address}/health (stale after {}s).",
        stale_after.as_secs()
    );

    tokio::spawn(async move {
        loop {
            let (mut stream, _) = match listener.accept().await {
                Ok(connection) => connection,
                Err(error) => {
                    eprintln!("Health endpoint accept failed: {error}");
                    continue;
                }
            };

            let health = Arc::clone(&health);
            tokio::spawn(async move {
                let mut request = [0_u8; 1024];
                if stream.read(&mut request).await.is_err() {
                    return;
                }

                let failures = health.failures.load(Ordering::Relaxed);
                let failure_since = health.failure_since.load(Ordering::Relaxed);
                let age = unix_timestamp().saturating_sub(failure_since);
                let sustained = failures != 0 && age > stale_after.as_secs();
                let (status, state) = health_response(failures, sustained);
                let body = format!(
                    "{{\"status\":\"{state}\",\"failure_age_seconds\":{age},\"stale_after_seconds\":{}}}\n",
                    stale_after.as_secs()
                );
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );

                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });

    Ok(())
}

fn health_response(failures: u8, sustained: bool) -> (&'static str, &'static str) {
    if !sustained {
        return ("200 OK", "healthy");
    }

    if failures & FAILURE_STATE != 0 {
        ("500 Internal Server Error", "state_io_failed")
    } else if failures & FAILURE_UPSTREAM != 0 {
        ("502 Bad Gateway", "upstream_fetch_failed")
    } else if failures & FAILURE_DISCORD != 0 {
        ("424 Failed Dependency", "discord_notification_failed")
    } else {
        ("503 Service Unavailable", "unavailable")
    }
}

fn unix_timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn build_web_client(proxy_url: Option<&str>) -> AppResult<HttpClient> {
    let mut default_headers = HeaderMap::new();
    default_headers.insert(USER_AGENT, HeaderValue::from_static(DEFAULT_USER_AGENT));
    default_headers.insert(
        ACCEPT,
        HeaderValue::from_static(
            "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,*/*;q=0.8",
        ),
    );
    default_headers.insert(
        ACCEPT_LANGUAGE,
        HeaderValue::from_static("en-US,en;q=0.9,fr-FR;q=0.8,fr;q=0.7"),
    );
    default_headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    default_headers.insert(PRAGMA, HeaderValue::from_static("no-cache"));
    default_headers.insert(UPGRADE_INSECURE_REQUESTS, HeaderValue::from_static("1"));

    let mut builder = HttpClient::builder()
        .default_headers(default_headers)
        .timeout(Duration::from_secs(20));

    if let Some(proxy_url) = proxy_url {
        println!(
            "Configuring proxy for chapter fetch: {}.",
            sanitized_endpoint(proxy_url)
        );
        builder = builder.proxy(HttpProxy::all(proxy_url)?);
    } else {
        println!("No proxy configured; chapter fetches will connect directly.");
    }

    let client = builder.build()?;
    println!("HTTP client initialized with a 20s request timeout.");
    Ok(client)
}

fn build_flaresolverr_config(raw_endpoint: &str) -> AppResult<FlaresolverrConfig> {
    let mut endpoint = Url::parse(raw_endpoint)?;
    if !endpoint.path().trim_end_matches('/').ends_with("/v1") {
        endpoint = endpoint.join("v1")?;
    }

    Ok(FlaresolverrConfig {
        endpoint,
        proxy_url: read_optional_env("FLARESOLVERR_PROXY_URL"),
        timeout: Duration::from_secs(read_u64_env(
            "FLARESOLVERR_TIMEOUT_SECS",
            DEFAULT_FLARESOLVERR_TIMEOUT_SECS,
        )?),
    })
}

fn build_flaresolverr_client(
    config: Option<&FlaresolverrConfig>,
) -> AppResult<Option<HttpClient>> {
    let Some(config) = config else {
        return Ok(None);
    };

    println!(
        "FlareSolverr enabled: endpoint={}, timeout={}s, browser_proxy={}.",
        sanitized_url(&config.endpoint),
        config.timeout.as_secs(),
        config
            .proxy_url
            .as_deref()
            .map(sanitized_endpoint)
            .unwrap_or_else(|| "disabled".to_string())
    );
    let client = HttpClient::builder()
        .timeout(config.timeout + Duration::from_secs(10))
        .build()?;
    Ok(Some(client))
}

async fn fetch_chapter_number(
    direct_client: &HttpClient,
    flaresolverr_client: Option<&HttpClient>,
    flaresolverr: Option<&FlaresolverrConfig>,
    url: Url,
) -> AppResult<u32> {
    match (flaresolverr_client, flaresolverr) {
        (Some(client), Some(config)) => fetch_chapter_with_flaresolverr(client, config, url).await,
        _ => fetch_chapter_direct(direct_client, url).await,
    }
}

async fn fetch_chapter_direct(client: &HttpClient, url: Url) -> AppResult<u32> {
    let target = sanitized_url(&url);
    let started = Instant::now();
    println!("Chapter fetch started: target={target}.");

    let response = match client.get(url).send().await {
        Ok(response) => response,
        Err(error) => {
            let kind = if error.is_timeout() {
                "timeout"
            } else if error.is_connect() {
                "connection"
            } else if error.is_redirect() {
                "redirect"
            } else if error.is_request() {
                "request"
            } else {
                "unknown"
            };
            return Err(io::Error::other(format!(
                "chapter fetch send stage failed after {}ms (kind={kind}, target={target}): {}",
                started.elapsed().as_millis(),
                format_error_chain(&error)
            ))
            .into());
        }
    };

    let status = response.status();
    let response_url = sanitized_url(response.url());
    let content_length = response
        .content_length()
        .map(|length| length.to_string())
        .unwrap_or_else(|| "unknown".to_string());
    println!(
        "Chapter fetch response received: status={}, elapsed={}ms, content_length={}, final_url={}.",
        status.as_u16(),
        started.elapsed().as_millis(),
        content_length,
        response_url
    );
    let html = response.text().await.map_err(|error| {
        io::Error::other(format!(
            "chapter fetch body stage failed after {}ms: {}",
            started.elapsed().as_millis(),
            format_error_chain(&error)
        ))
    })?;
    println!(
        "Chapter fetch body read: bytes={}, elapsed={}ms.",
        html.len(),
        started.elapsed().as_millis()
    );

    if !status.is_success() {
        return Err(io::Error::other(format_request_failure(status.as_u16(), &html)).into());
    }

    let chapter = extract_chapter_number(&html).map_err(|error| {
        io::Error::other(format!(
            "chapter fetch parse stage failed after {}ms: {}",
            started.elapsed().as_millis(),
            format_error_chain(error.as_ref())
        ))
    })?;
    println!(
        "Chapter fetch parsed successfully: chapter={chapter}, total_elapsed={}ms.",
        started.elapsed().as_millis()
    );
    Ok(chapter)
}

async fn fetch_chapter_with_flaresolverr(
    client: &HttpClient,
    config: &FlaresolverrConfig,
    url: Url,
) -> AppResult<u32> {
    let target = sanitized_url(&url);
    let started = Instant::now();
    let max_timeout = u64::try_from(config.timeout.as_millis()).unwrap_or(u64::MAX);
    let request = FlaresolverrRequest {
        cmd: "request.get",
        url: url.as_str(),
        max_timeout,
        proxy: config
            .proxy_url
            .as_deref()
            .map(|url| FlaresolverrProxy { url }),
    };
    println!(
        "FlareSolverr fetch started: target={target}, endpoint={}, max_timeout={}ms.",
        sanitized_url(&config.endpoint),
        max_timeout
    );

    let response = client
        .post(config.endpoint.clone())
        .json(&request)
        .send()
        .await
        .map_err(|error| {
            io::Error::other(format!(
                "FlareSolverr API request failed after {}ms: {}",
                started.elapsed().as_millis(),
                format_error_chain(&error)
            ))
        })?;
    let http_status = response.status();
    let body = response.text().await.map_err(|error| {
        io::Error::other(format!(
            "FlareSolverr API response body failed after {}ms: {}",
            started.elapsed().as_millis(),
            format_error_chain(&error)
        ))
    })?;
    println!(
        "FlareSolverr API responded: http_status={}, bytes={}, elapsed={}ms.",
        http_status.as_u16(),
        body.len(),
        started.elapsed().as_millis()
    );
    if !http_status.is_success() {
        return Err(io::Error::other(format!(
            "FlareSolverr API returned HTTP {}: {}",
            http_status.as_u16(),
            body_preview(&body)
        ))
        .into());
    }

    let result: FlaresolverrResponse = serde_json::from_str(&body).map_err(|error| {
        io::Error::other(format!(
            "FlareSolverr API returned invalid JSON: {error}; response preview: {}",
            body_preview(&body)
        ))
    })?;
    if result.status != "ok" {
        return Err(io::Error::other(format!(
            "FlareSolverr failed: status={}, message={}",
            result.status, result.message
        ))
        .into());
    }
    let solution = result
        .solution
        .ok_or_else(|| io::Error::other("FlareSolverr response did not contain a solution"))?;
    println!(
        "FlareSolverr solution received: status={}, final_url={}, html_bytes={}, elapsed={}ms.",
        solution.status,
        sanitized_endpoint(&solution.url),
        solution.response.len(),
        started.elapsed().as_millis()
    );
    if !(200..300).contains(&solution.status) {
        return Err(io::Error::other(format_request_failure(
            solution.status,
            &solution.response,
        ))
        .into());
    }

    let chapter = extract_chapter_number(&solution.response).map_err(|error| {
        io::Error::other(format!(
            "FlareSolverr HTML parse failed after {}ms: {}",
            started.elapsed().as_millis(),
            format_error_chain(error.as_ref())
        ))
    })?;
    println!(
        "FlareSolverr fetch parsed successfully: chapter={chapter}, total_elapsed={}ms.",
        started.elapsed().as_millis()
    );
    Ok(chapter)
}

fn body_preview(body: &str) -> String {
    body.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(240)
        .collect()
}

fn sanitized_endpoint(raw: &str) -> String {
    match Url::parse(raw) {
        Ok(url) => {
            let host = url.host_str().unwrap_or("unknown");
            let port = url
                .port_or_known_default()
                .map(|port| format!(":{port}"))
                .unwrap_or_default();
            format!("{}://{host}{port}", url.scheme())
        }
        Err(_) => "configured endpoint (unparseable for log display)".to_string(),
    }
}

fn sanitized_url(url: &Url) -> String {
    let host = url.host_str().unwrap_or("unknown");
    let port = url.port().map(|port| format!(":{port}")).unwrap_or_default();
    format!("{}://{host}{port}{}", url.scheme(), url.path())
}

fn format_error_chain(error: &dyn Error) -> String {
    let mut messages = vec![error.to_string()];
    let mut source = error.source();

    while let Some(cause) = source {
        let message = cause.to_string();
        if messages.last() != Some(&message) {
            messages.push(message);
        }
        source = cause.source();
    }

    messages.join("; caused by: ")
}

fn extract_chapter_number(html: &str) -> AppResult<u32> {
    let document = Html::parse_document(html);
    let stats_selector = Selector::parse("div.header-stats span")?;
    let strong_selector = Selector::parse("strong")?;
    let small_selector = Selector::parse("small")?;

    for stat in document.select(&stats_selector) {
        let label = stat
            .select(&small_selector)
            .next()
            .map(|element| element.text().collect::<String>().trim().to_string());

        if label.as_deref() != Some("Chapters") {
            continue;
        }

        if let Some(strong) = stat.select(&strong_selector).next() {
            let raw = strong.text().collect::<String>();
            let digits: String = raw
                .chars()
                .filter(|character| character.is_ascii_digit())
                .collect();

            if digits.is_empty() {
                break;
            }

            return Ok(digits.parse()?);
        }
    }

    Err(io::Error::other("chapter count not found in page").into())
}

async fn notify_new_chapters(
    discord_http: &DiscordHttp,
    channel_id: ChannelId,
    previous_chapter: u32,
    current_chapter: u32,
) -> AppResult<()> {
    let new_chapters = current_chapter - previous_chapter;
    let user1 = UserId::new(529330119290912774);
    let user2 = UserId::new(745257659036598354);
    let user3 = UserId::new(536251728526311424);

    let message = format!(
    "{new_chapters} nouveau(x) chapitre(s) disponible(s). Dernier chapitre: {current_chapter}. {} {} {}",
    user1.mention(),
    user2.mention(),
    user3.mention(),
);
    channel_id.say(discord_http, message).await?;
    Ok(())
}

fn save_chapter_state(path: &Path, chapter_number: u32) -> AppResult<()> {
    fs::write(path, chapter_number.to_string())?;
    Ok(())
}

fn format_request_failure(status: u16, body: &str) -> String {
    let preview = body_preview(body);

    format!(
        "request failed with HTTP {status}. Response preview: {preview}. If this stays on 403 from a VPS, the site is likely blocking the server IP or non-browser traffic."
    )
}

fn load_chapter_state(path: &Path) -> AppResult<Option<u32>> {
    match fs::read_to_string(path) {
        Ok(contents) => {
            let trimmed = contents.trim();

            if trimmed.is_empty() {
                return Ok(None);
            }

            Ok(Some(trimmed.parse()?))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

async fn initialize_chapter_state(
    config: &Config,
    client: &HttpClient,
    flaresolverr_client: Option<&HttpClient>,
    health: &HealthState,
) -> AppResult<u32> {
    match load_chapter_state(&config.state_file) {
        Ok(Some(saved_chapter)) => {
            health.recover(FAILURE_STATE);
            println!(
                "Loaded saved chapter: {} ({})",
                saved_chapter,
                config.state_file.display()
            );
            Ok(saved_chapter)
        }
        Err(error) => {
            health.fail(FAILURE_STATE);
            eprintln!("Failed to load chapter state: {error}. Trying fresh fetch.");
            initialize_chapter_state_from_fetch(config, client, flaresolverr_client, health).await
        }
        Ok(None) => {
            initialize_chapter_state_from_fetch(config, client, flaresolverr_client, health).await
        }
    }
}

async fn initialize_chapter_state_from_fetch(
    config: &Config,
    client: &HttpClient,
    flaresolverr_client: Option<&HttpClient>,
    health: &HealthState,
) -> AppResult<u32> {
    loop {
        match fetch_chapter_number(
            client,
            flaresolverr_client,
            config.flaresolverr.as_ref(),
            config.url.clone(),
        )
        .await
        {
            Ok(fetched_chapter) => {
                health.recover(FAILURE_UPSTREAM);
                save_chapter_state(&config.state_file, fetched_chapter)?;
                health.recover(FAILURE_STATE);
                println!(
                    "Initial chapter saved: {} ({})",
                    fetched_chapter,
                    config.state_file.display()
                );
                return Ok(fetched_chapter);
            }
            Err(error) => {
                health.fail(FAILURE_UPSTREAM);
                let delay = startup_retry_delay(config.poll_interval);
                eprintln!(
                    "Initial fetch failed: {}. Retrying in {}s.",
                    format_error_chain(error.as_ref()),
                    delay.as_secs()
                );
                sleep(delay).await;
            }
        }
    }
}

fn read_first_env(keys: &[&str]) -> AppResult<String> {
    for key in keys {
        if let Ok(value) = env::var(key) {
            if !value.trim().is_empty() {
                return Ok(value);
            }
        }
    }

    Err(io::Error::other(format!(
        "missing environment variable, expected one of: {}",
        keys.join(", ")
    ))
    .into())
}

fn read_optional_env(key: &str) -> Option<String> {
    env::var(key).ok().and_then(|value| {
        let trimmed = value.trim();

        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    })
}

fn read_poll_interval_secs() -> AppResult<u64> {
    read_u64_env("POLL_INTERVAL_SECS", DEFAULT_POLL_INTERVAL_SECS)
}

fn read_u64_env(key: &str, default: u64) -> AppResult<u64> {
    let raw = env::var(key).unwrap_or_else(|_| default.to_string());
    Ok(raw.parse()?)
}

fn startup_retry_delay(poll_interval: Duration) -> Duration {
    poll_interval.min(Duration::from_secs(DEFAULT_STARTUP_RETRY_SECS))
}

#[cfg(test)]
mod tests {
    use super::{
        extract_chapter_number, format_request_failure, health_response, load_chapter_state,
        read_optional_env, sanitized_endpoint, save_chapter_state, startup_retry_delay,
        FlaresolverrResponse, FAILURE_DISCORD, FAILURE_STATE, FAILURE_UPSTREAM,
    };
    use std::fs;
    use std::path::PathBuf;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    fn temp_state_file() -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();

        std::env::temp_dir().join(format!("chapter_updater_state_{unique}.txt"))
    }

    #[test]
    fn extract_chapter_number_reads_header_stats() {
        let html = r#"
            <html>
                <body>
                    <div class="header-stats">
                        <span>
                            <small>Chapters</small>
                            <strong>512</strong>
                        </span>
                    </div>
                </body>
            </html>
        "#;

        let chapter_number = extract_chapter_number(html).unwrap();

        assert_eq!(chapter_number, 512);
    }

    #[test]
    fn save_and_load_chapter_state_roundtrip() {
        let path = temp_state_file();

        save_chapter_state(&path, 2913).unwrap();

        let saved_chapter = load_chapter_state(&path).unwrap();

        assert_eq!(saved_chapter, Some(2913));

        fs::remove_file(path).unwrap();
    }

    #[test]
    fn load_chapter_state_returns_none_when_missing() {
        let path = temp_state_file();

        let saved_chapter = load_chapter_state(&path).unwrap();

        assert_eq!(saved_chapter, None);
    }

    #[test]
    fn format_request_failure_includes_status_and_body_preview() {
        let message = format_request_failure(403, "<html> blocked by upstream protection </html>");

        assert!(message.contains("HTTP 403"));
        assert!(message.contains("blocked by upstream protection"));
    }

    #[test]
    fn read_optional_env_ignores_missing_or_blank_values() {
        unsafe {
            std::env::remove_var("PROXY_URL");
        }
        assert_eq!(read_optional_env("PROXY_URL"), None);

        unsafe {
            std::env::set_var("PROXY_URL", "   ");
        }
        assert_eq!(read_optional_env("PROXY_URL"), None);

        unsafe {
            std::env::set_var("PROXY_URL", "socks5h://127.0.0.1:1080");
        }
        assert_eq!(
            read_optional_env("PROXY_URL"),
            Some("socks5h://127.0.0.1:1080".to_string())
        );

        unsafe {
            std::env::remove_var("PROXY_URL");
        }
    }

    #[test]
    fn startup_retry_delay_caps_at_fifteen_seconds() {
        assert_eq!(
            startup_retry_delay(Duration::from_secs(5)),
            Duration::from_secs(5)
        );
        assert_eq!(
            startup_retry_delay(Duration::from_secs(60)),
            Duration::from_secs(15)
        );
    }

    #[test]
    fn health_response_stays_healthy_during_grace_period() {
        assert_eq!(
            health_response(FAILURE_UPSTREAM, false),
            ("200 OK", "healthy")
        );
    }

    #[test]
    fn health_response_identifies_sustained_failures() {
        assert_eq!(
            health_response(FAILURE_STATE, true),
            ("500 Internal Server Error", "state_io_failed")
        );
        assert_eq!(
            health_response(FAILURE_UPSTREAM, true),
            ("502 Bad Gateway", "upstream_fetch_failed")
        );
        assert_eq!(
            health_response(FAILURE_DISCORD, true),
            ("424 Failed Dependency", "discord_notification_failed")
        );
    }

    #[test]
    fn proxy_log_endpoint_omits_credentials() {
        let endpoint = sanitized_endpoint("socks5h://secret-user:secret-pass@proxy.local:1080");

        assert_eq!(endpoint, "socks5h://proxy.local:1080");
        assert!(!endpoint.contains("secret"));
    }

    #[test]
    fn flaresolverr_response_deserializes_rendered_html() {
        let body = r#"{
            "status": "ok",
            "message": "Challenge solved!",
            "solution": {
                "status": 200,
                "response": "<html>rendered</html>",
                "url": "https://example.com/final"
            }
        }"#;

        let response: FlaresolverrResponse = serde_json::from_str(body).unwrap();
        let solution = response.solution.unwrap();

        assert_eq!(response.status, "ok");
        assert_eq!(solution.status, 200);
        assert_eq!(solution.response, "<html>rendered</html>");
    }
}
