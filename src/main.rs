use std::env;
use std::io::{self, Write};
use std::path::Path;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use reqwest::header::{CONTENT_LENGTH, RANGE};
use reqwest::{Client, StatusCode};
use tokio::fs::{self, OpenOptions};
use tokio::io::{AsyncWriteExt, BufWriter};
use tokio::time::sleep;

const MAX_RETRIES: u32 = 5;
const INITIAL_BACKOFF_SECS: u64 = 2;

fn terminal_width() -> usize {
    #[cfg(unix)]
    unsafe {
        let mut winsize: libc::winsize = std::mem::zeroed();
        if libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut winsize) == 0
            && winsize.ws_col > 0
        {
            return winsize.ws_col as usize;
        }
    }
    45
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

fn is_retryable_status(status: StatusCode) -> bool {
    status == StatusCode::REQUEST_TIMEOUT
        || status == StatusCode::TOO_MANY_REQUESTS
        || status.is_server_error()
}

fn print_usage() {
    eprintln!("{} v{}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
    eprintln!("  {}", env!("CARGO_PKG_DESCRIPTION"));
    eprintln!();
    eprintln!("Usage:");
    eprintln!("  rget <url> [output_path]");
    eprintln!();
    eprintln!("Options:");
    eprintln!("  -h, --help     Show this help message");
    eprintln!("  -V, --version  Show version information");
    eprintln!();
    eprintln!("Examples:");
    eprintln!("  rget https://example.com/file.zip");
    eprintln!("  rget https://example.com/file.zip ./downloads/archive.zip");
    eprintln!();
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

            let stats = format!(
                "{:>3}% {}/{} {} {}",
                percent,
                format_bytes_compact(downloaded),
                format_bytes_compact(total),
                speed_str,
                format_eta_compact(eta)
            );

            let overhead = stats.len() + 2;
            if width > overhead + 6 {
                let bar_width = (width - overhead).min(24);
                let filled = (ratio * bar_width as f64).round() as usize;
                let empty = bar_width.saturating_sub(filled);
                print!("{}{} {}", "█".repeat(filled), "░".repeat(empty), stats);
            } else {
                let ultra_compact = format!(
                    "{:>3}% {} {}",
                    percent,
                    format_bytes_compact(downloaded),
                    speed_str
                );
                print!(
                    "{}",
                    truncate_middle(&ultra_compact, width.saturating_sub(1))
                );
            }
        }
        _ => {
            let line = format!("{} | {}", format_bytes_compact(downloaded), speed_str);
            print!("{}", truncate_middle(&line, width.saturating_sub(1)));
        }
    }
    let _ = io::stdout().flush();
}

#[tokio::main]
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

    if args.len() < 2 || args[1] == "--help" || args[1] == "-h" {
        print_usage();
        return Ok(());
    }

    if args[1] == "--version" || args[1] == "-V" {
        println!("{} v{}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
        return Ok(());
    }

    let url = &args[1];

    let path = if args.len() >= 3 {
        args[2].clone()
    } else {
        match extract_filename(url) {
            Some(name) => name.to_string(),
            None => {
                eprintln!("Please provide an explicit output path.");
                print_usage();
                return Err("could not infer filename from URL".into());
            }
        }
    };

    let path_obj = Path::new(&path);
    let initial_start = fs::metadata(path_obj).await.map(|m| m.len()).unwrap_or(0);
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

    let start_time = Instant::now();
    let mut total_size: Option<u64> = None;
    let mut attempt: u32 = 0;

    loop {
        let mut request = client.get(url);
        if downloaded > 0 {
            request = request.header(RANGE, format!("bytes={}-", downloaded));
        }

        let response = match request.send().await {
            Ok(resp) => resp,
            Err(err) => {
                attempt += 1;
                if attempt > MAX_RETRIES {
                    return Err(format!("Failed after {} retries: {}", MAX_RETRIES, err).into());
                }
                let delay = Duration::from_secs(INITIAL_BACKOFF_SECS * (1 << (attempt - 1)));
                print!("\r\x1b[2K");
                eprintln!(
                    "Connection error ({}). Retrying in {}s ({}/{})...",
                    err,
                    delay.as_secs(),
                    attempt,
                    MAX_RETRIES
                );
                sleep(delay).await;
                continue;
            }
        };

        let status = response.status();

        if status == StatusCode::RANGE_NOT_SATISFIABLE && downloaded > 0 {
            println!(
                "Server reports file is already completely downloaded ({}).",
                format_bytes_compact(downloaded)
            );
            return Ok(());
        }

        if !status.is_success() {
            if is_retryable_status(status) {
                attempt += 1;
                if attempt > MAX_RETRIES {
                    return Err(format!(
                        "Server returned HTTP {} after {} retries",
                        status, MAX_RETRIES
                    )
                    .into());
                }
                let delay = Duration::from_secs(INITIAL_BACKOFF_SECS * (1 << (attempt - 1)));
                print!("\r\x1b[2K");
                eprintln!(
                    "Server returned HTTP {}. Retrying in {}s ({}/{})...",
                    status,
                    delay.as_secs(),
                    attempt,
                    MAX_RETRIES
                );
                sleep(delay).await;
                continue;
            }
            return Err(format!("Server returned HTTP {}", status).into());
        }

        let mut should_truncate = false;
        if downloaded > 0 && status == StatusCode::OK {
            println!("Server does not support resume (HTTP 200); restarting from byte 0.");
            downloaded = 0;
            should_truncate = true;
        }

        let content_length = response
            .headers()
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok());

        if let Some(len) = content_length {
            total_size = Some(downloaded + len);
        }

        let mut open_opts = OpenOptions::new();
        open_opts.create(true).write(true);
        if should_truncate || downloaded == 0 {
            open_opts.truncate(true);
        } else {
            open_opts.append(true);
        }

        let file = open_opts.open(path_obj).await?;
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
                    if let Err(io_err) = writer.write_all(&chunk).await {
                        return Err(io_err.into());
                    }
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

        writer.flush().await?;

        match stream_result {
            Ok(()) => {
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
                attempt += 1;
                if attempt > MAX_RETRIES {
                    return Err(format!(
                        "Stream interrupted after {} retries: {}",
                        MAX_RETRIES, err
                    )
                    .into());
                }
                let delay = Duration::from_secs(INITIAL_BACKOFF_SECS * (1 << (attempt - 1)));
                print!("\r\x1b[2K");
                eprintln!(
                    "Stream dropped at {} ({}). Resuming in {}s ({}/{})...",
                    format_bytes_compact(downloaded),
                    err,
                    delay.as_secs(),
                    attempt,
                    MAX_RETRIES
                );
                sleep(delay).await;
            }
        }
    }
}
