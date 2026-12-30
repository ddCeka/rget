use std::env;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use reqwest::header::{CONTENT_LENGTH, CONTENT_RANGE, HeaderName, HeaderValue, RANGE};
use reqwest::{Client, StatusCode};
use tokio::fs::{self, OpenOptions};
use tokio::io::{AsyncWriteExt, BufWriter};
use tokio::time::sleep;

const MAX_RETRIES: u32 = 5;
const INITIAL_BACKOFF_SECS: u64 = 2;

fn terminal_width() -> usize {
    #[cfg(unix)]
    if io::stdout().is_terminal() {
        unsafe {
            let mut winsize: libc::winsize = std::mem::zeroed();
            if libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut winsize) == 0
                && winsize.ws_col > 0
            {
                return winsize.ws_col as usize;
            }
        }
    }
    80
}

fn truncate_middle(text: &str, max_cols: usize) -> String {
    let char_count = text.chars().count();
    if char_count <= max_cols {
        return text.to_string();
    }
    if max_cols <= 3 {
        return ".".repeat(max_cols);
    }

    let available = max_cols - 1;
    let head_len = available / 2;
    let tail_len = available - head_len;

    let head: String = text.chars().take(head_len).collect();
    let tail: String = text
        .chars()
        .skip(char_count.saturating_sub(tail_len))
        .collect();

    format!("{}…{}", head, tail)
}

fn format_bytes_compact(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;

    let b = bytes as f64;
    if b >= GB {
        format!("{:.1}G", b / GB)
    } else if b >= MB {
        format!("{:.1}M", b / MB)
    } else if b >= KB {
        format!("{:.0}K", b / KB)
    } else {
        format!("{}B", bytes)
    }
}

fn format_speed_compact(bytes_per_sec: f64) -> String {
    if bytes_per_sec <= 0.0 || !bytes_per_sec.is_finite() {
        "--".to_string()
    } else if bytes_per_sec >= 1024.0 * 1024.0 {
        format!("{:.1}M/s", bytes_per_sec / (1024.0 * 1024.0))
    } else {
        format!("{:.0}K/s", bytes_per_sec / 1024.0)
    }
}

fn format_eta_compact(seconds: f64) -> String {
    if !seconds.is_finite() || seconds < 0.0 {
        return "--:--".to_string();
    }
    let secs = seconds.round() as u64;
    let hours = secs / 3600;
    let minutes = (secs % 3600) / 60;
    let seconds = secs % 60;

    if hours > 0 {
        format!("{}h{:02}m", hours, minutes)
    } else if minutes > 0 {
        format!("{}:{:02}", minutes, seconds)
    } else {
        format!("{}s", seconds)
    }
}

fn extract_filename(url: &str) -> Option<&str> {
    let without_query = url.split(['?', '#']).next()?;
    without_query.rsplit('/').next().filter(|s| !s.is_empty())
}

fn validate_url(url: &str) -> Result<(), Box<dyn std::error::Error>> {
    let rest = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))
        .ok_or_else(|| format!("invalid URL '{}': must start with http:// or https://", url))?;

    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    if host.is_empty() {
        return Err(format!("invalid URL '{}': missing host", url).into());
    }

    Ok(())
}

fn resolve_output_path(
    url: &str,
    raw_path: Option<&str>,
) -> Result<PathBuf, Box<dyn std::error::Error>> {
    match raw_path {
        Some(p) => {
            let path = PathBuf::from(p);
            let ends_with_sep = p.ends_with('/') || p.ends_with(std::path::MAIN_SEPARATOR);
            if ends_with_sep || path.is_dir() {
                let name = extract_filename(url).ok_or(
                    "output path is a directory and filename could not be inferred from URL",
                )?;
                Ok(path.join(name))
            } else {
                Ok(path)
            }
        }
        None => {
            let name = extract_filename(url).ok_or("could not infer filename from URL")?;
            Ok(PathBuf::from(name))
        }
    }
}

fn parse_content_range_total(header_val: &str) -> Option<u64> {
    let (_, total_str) = header_val.split_once('/')?;
    total_str.trim().parse::<u64>().ok()
}

fn is_retryable_status(status: StatusCode) -> bool {
    status == StatusCode::REQUEST_TIMEOUT
        || status == StatusCode::TOO_MANY_REQUESTS
        || status.is_server_error()
}

async fn backoff_or_fail(
    attempt: &mut u32,
    message: &str,
    action_label: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    *attempt += 1;
    if *attempt > MAX_RETRIES {
        return Err(format!("{} after {} retries", message, MAX_RETRIES).into());
    }
    let multiplier = 1u64.checked_shl(*attempt - 1).unwrap_or(u64::MAX);
    let delay_secs = INITIAL_BACKOFF_SECS.saturating_mul(multiplier);
    print!("\r\x1b[2K");
    eprintln!(
        "{}. {} in {}s ({}/{})...",
        message, action_label, delay_secs, *attempt, MAX_RETRIES
    );
    sleep(Duration::from_secs(delay_secs)).await;
    Ok(())
}

fn print_usage() {
    eprintln!("{} v{}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
    eprintln!("  {}", env!("CARGO_PKG_DESCRIPTION"));
    eprintln!();
    eprintln!("Usage:");
    eprintln!("  rget [options] <url> [output_path]");
    eprintln!();
    eprintln!("Options:");
    eprintln!("  -H, --header <header>  Add custom HTTP header (can be used multiple times)");
    eprintln!("  -h, --help             Show this help message");
    eprintln!("  -V, --version          Show version information");
    eprintln!();
    eprintln!("Examples:");
    eprintln!("  rget https://example.com/file.zip");
    eprintln!("  rget https://example.com/file.zip ./downloads/archive.zip");
    eprintln!("  rget https://example.com/file.zip ./downloads/");
    eprintln!("  rget -H \"Authorization: Bearer TOKEN\" https://example.com/file.zip");
    eprintln!();
}

fn parse_header(raw: &str) -> Result<(HeaderName, HeaderValue), Box<dyn std::error::Error>> {
    let (name_str, val_str) = raw
        .split_once(':')
        .ok_or_else(|| format!("invalid header '{}': expected 'Name: Value'", raw))?;
    let name = HeaderName::from_bytes(name_str.trim().as_bytes())
        .map_err(|_| format!("invalid header name '{}'", name_str.trim()))?;
    let value = HeaderValue::from_str(val_str.trim())
        .map_err(|_| format!("invalid header value for '{}'", name))?;
    Ok((name, value))
}

type ParsedArgs = (String, Option<String>, Vec<(HeaderName, HeaderValue)>);

fn parse_args() -> Result<ParsedArgs, Box<dyn std::error::Error>> {
    let mut headers = Vec::new();
    let mut positional = Vec::new();
    let mut iter = env::args().skip(1);

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-H" | "--header" => {
                let raw = iter.next().ok_or("missing value for --header")?;
                headers.push(parse_header(&raw)?);
            }
            _ if arg.starts_with("--header=") => {
                headers.push(parse_header(&arg["--header=".len()..])?);
            }
            _ => positional.push(arg),
        }
    }

    let mut pos_iter = positional.into_iter();
    let url = pos_iter.next().ok_or("missing URL")?;
    let output = pos_iter.next();
    if pos_iter.next().is_some() {
        return Err("too many positional arguments".into());
    }
    Ok((url, output, headers))
}

fn render_progress(downloaded: u64, total_size: Option<u64>, speed: f64) {
    let width = terminal_width();
    let speed_str = format_speed_compact(speed);
    print!("\r\x1b[2K");

    match total_size {
        Some(total) if total > 0 => {
            let ratio = (downloaded as f64 / total as f64).clamp(0.0, 1.0);
            let percent = (ratio * 100.0) as u8;
            let remaining = total.saturating_sub(downloaded);
            let eta = if speed > 0.0 {
                remaining as f64 / speed
            } else {
                f64::INFINITY
            };

            let left = format!(
                " {}/{} {} {}",
                format_bytes_compact(downloaded),
                format_bytes_compact(total),
                speed_str,
                format_eta_compact(eta)
            );
            let right = format!(" {:>3}%", percent);

            let overhead = left.len() + right.len() + 3;
            if width > overhead + 6 {
                let bar_width = width - overhead;
                let filled = (ratio * bar_width as f64).round() as usize;
                let empty = bar_width.saturating_sub(filled);
                print!(
                    "{} [{}{}]{}",
                    left,
                    "#".repeat(filled),
                    "-".repeat(empty),
                    right
                );
            } else {
                let compact = format!(
                    "{:>3}% {} {}",
                    percent,
                    format_bytes_compact(downloaded),
                    speed_str
                );
                print!("{}", truncate_middle(&compact, width.saturating_sub(1)));
            }
        }
        _ => {
            let line = format!(" {} | {}", format_bytes_compact(downloaded), speed_str);
            print!("{}", truncate_middle(&line, width.saturating_sub(1)));
        }
    }
    let _ = io::stdout().flush();
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    if let Err(err) = run().await {
        eprintln!("\nError: {}", err);
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    #[cfg(target_os = "android")]
    if env::var_os("SSL_CERT_FILE").is_none() {
        let termux_cert = Path::new("/data/data/com.termux/files/usr/etc/tls/cert.pem");
        if termux_cert.exists() {
            // SAFETY: Called once at startup before spawning background tasks
            unsafe { env::set_var("SSL_CERT_FILE", termux_cert) };
        }
    }

    let args: Vec<String> = env::args().collect();

    if args.len() < 2
        || matches!(
            args[1].to_ascii_lowercase().as_str(),
            "--help" | "-h" | "help"
        )
    {
        print_usage();
        return Ok(());
    }

    if matches!(
        args[1].to_ascii_lowercase().as_str(),
        "--version" | "-v" | "version"
    ) {
        println!("{} v{}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
        return Ok(());
    }

    let (url, raw_output, headers) = match parse_args() {
        Ok(parsed) => parsed,
        Err(e) => {
            print_usage();
            return Err(e);
        }
    };
    let url = &url;
    if let Err(e) = validate_url(url) {
        print_usage();
        return Err(e);
    }

    let path_obj = match resolve_output_path(url, raw_output.as_deref()) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("Please provide a valid output path.");
            print_usage();
            return Err(e);
        }
    };

    let mut initial_start = match fs::metadata(&path_obj).await {
        Ok(meta) if meta.is_file() => meta.len(),
        Ok(_) => {
            return Err(
                format!("'{}' exists and is not a regular file", path_obj.display()).into(),
            );
        }
        Err(_) => 0,
    };
    let mut downloaded = initial_start;

    let width = terminal_width();
    println!("From: {}", truncate_middle(url, width.saturating_sub(6)));
    let display_path = path_obj.display().to_string();
    println!(
        "Saving to: {}",
        truncate_middle(&display_path, width.saturating_sub(11))
    );
    if downloaded > 0 {
        println!(
            "Found existing file ({}), attempting resume...",
            format_bytes_compact(downloaded)
        );
    }

    if let Some(parent) = path_obj.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).await?;
    }

    let client = Client::builder()
        .tcp_keepalive(Duration::from_secs(30))
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(30))
        .build()?;

    let mut start_time = Instant::now();
    let mut total_size: Option<u64> = None;
    let mut attempt: u32 = 0;

    loop {
        let mut request = client.get(url);
        for (name, value) in &headers {
            request = request.header(name, value);
        }
        if downloaded > 0 {
            request = request.header(RANGE, format!("bytes={}-", downloaded));
        }

        let response = match request.send().await {
            Ok(resp) => resp,
            Err(err) => {
                let msg = format!("Connection error ({})", err);
                backoff_or_fail(&mut attempt, &msg, "Retrying").await?;
                continue;
            }
        };

        let status = response.status();

        if status == StatusCode::RANGE_NOT_SATISFIABLE && downloaded > 0 {
            let remote_total = response
                .headers()
                .get(CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .and_then(parse_content_range_total);

            match remote_total {
                Some(total) if total == downloaded => {
                    println!(
                        "Server reports file is already completely downloaded ({}).",
                        format_bytes_compact(downloaded)
                    );
                    return Ok(());
                }
                Some(total) => {
                    println!(
                        "Local file size ({}) does not match remote size ({}); restarting from byte 0.",
                        format_bytes_compact(downloaded),
                        format_bytes_compact(total)
                    );
                    downloaded = 0;
                    initial_start = 0;
                    start_time = Instant::now();
                    continue;
                }
                None => {
                    println!(
                        "Server rejected range request (HTTP 416) without Content-Range; restarting from byte 0."
                    );
                    downloaded = 0;
                    initial_start = 0;
                    start_time = Instant::now();
                    continue;
                }
            }
        }

        if !status.is_success() {
            if is_retryable_status(status) {
                let msg = format!("Server returned HTTP {}", status);
                backoff_or_fail(&mut attempt, &msg, "Retrying").await?;
                continue;
            }
            return Err(format!("Server returned HTTP {}", status).into());
        }

        let mut should_truncate = false;
        if downloaded > 0 && status == StatusCode::OK {
            println!("Server does not support resume (HTTP 200); restarting from byte 0.");
            downloaded = 0;
            initial_start = 0;
            start_time = Instant::now();
            should_truncate = true;
        }

        let content_length = response
            .headers()
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok());

        if let Some(len) = content_length {
            total_size = Some(downloaded + len);
        } else if status == StatusCode::PARTIAL_CONTENT {
            total_size = response
                .headers()
                .get(CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .and_then(parse_content_range_total);
        }

        let mut open_opts = OpenOptions::new();
        open_opts.create(true).write(true);
        if should_truncate || downloaded == 0 {
            open_opts.truncate(true);
        } else {
            open_opts.append(true);
        }

        let file = open_opts.open(&path_obj).await?;
        let mut writer = BufWriter::with_capacity(64 * 1024, file);

        let mut last_ui_update = Instant::now();
        let mut last_speed_check = Instant::now();
        let mut last_downloaded = downloaded;
        let mut current_speed = 0.0;
        let mut bytes_this_attempt: u64 = 0;

        let mut response = response;
        let stream_result: Result<(), reqwest::Error> = loop {
            match response.chunk().await {
                Ok(Some(chunk)) => {
                    writer.write_all(&chunk).await?;
                    let chunk_len = chunk.len() as u64;
                    downloaded += chunk_len;
                    bytes_this_attempt += chunk_len;

                    if bytes_this_attempt >= 64 * 1024 {
                        attempt = 0;
                    }

                    let now = Instant::now();
                    let speed_elapsed = now.duration_since(last_speed_check).as_secs_f64();
                    if speed_elapsed >= 0.5 {
                        let delta = downloaded - last_downloaded;
                        let instant_speed = delta as f64 / speed_elapsed;
                        current_speed = if current_speed == 0.0 {
                            instant_speed
                        } else {
                            current_speed * 0.7 + instant_speed * 0.3
                        };
                        last_speed_check = now;
                        last_downloaded = downloaded;
                    }

                    if now.duration_since(last_ui_update) >= Duration::from_millis(100) {
                        render_progress(downloaded, total_size, current_speed);
                        last_ui_update = now;
                    }
                }
                Ok(None) => break Ok(()),
                Err(err) => break Err(err),
            }
        };

        match stream_result {
            Ok(()) => {
                writer.flush().await?;
                let elapsed = start_time.elapsed().as_secs_f64();
                let session_bytes = downloaded.saturating_sub(initial_start);
                let avg_speed = if elapsed > 0.0 {
                    session_bytes as f64 / elapsed
                } else {
                    0.0
                };
                render_progress(downloaded, total_size.or(Some(downloaded)), avg_speed);
                println!("\nDownload complete in {:.2}s!", elapsed);
                return Ok(());
            }
            Err(err) => {
                let _ = writer.flush().await;
                drop(writer);
                downloaded = fs::metadata(&path_obj).await.map(|m| m.len()).unwrap_or(0);
                let msg = format!(
                    "Stream dropped at {} ({})",
                    format_bytes_compact(downloaded),
                    err
                );
                backoff_or_fail(&mut attempt, &msg, "Resuming").await?;
            }
        }
    }
}
