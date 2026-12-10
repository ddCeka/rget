use std::env;
use std::io::{self, Write};
use std::path::Path;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use reqwest::header::{CONTENT_LENGTH, RANGE};
use reqwest::{Client, StatusCode};
use tokio::fs::{self, OpenOptions};
use tokio::io::{AsyncWriteExt, BufWriter};

fn to_mb(bytes: u64) -> f64 {
    bytes as f64 / 1024.0 / 1024.0
}

fn to_kb(bytes: u64) -> f64 {
    bytes as f64 / 1024.0
}

fn format_eta(seconds: f64) -> String {
    if !seconds.is_finite() || seconds < 0.0 {
        return "--:--".to_string();
    }
    let secs = seconds.round() as u64;
    let hours = secs / 3600;
    let minutes = (secs % 3600) / 60;
    let seconds = secs % 60;

    if hours > 0 {
        format!("{:02}h:{:02}m:{:02}s", hours, minutes, seconds)
    } else if minutes > 0 {
        format!("{:02}m:{:02}s", minutes, seconds)
    } else {
        format!("{:02}s", seconds)
    }
}

fn format_speed(bytes_per_sec: f64) -> String {
    if bytes_per_sec <= 0.0 || !bytes_per_sec.is_finite() {
        "…".to_string()
    } else if bytes_per_sec >= 1024.0 * 1024.0 {
        format!("{:.2} MB/s", bytes_per_sec / (1024.0 * 1024.0))
    } else {
        format!("{:.0} KB/s", to_kb(bytes_per_sec as u64))
    }
}

fn extract_filename(url: &str) -> Option<&str> {
    let without_query = url.split(['?', '#']).next()?;
    without_query
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
}

fn print_usage() {
    eprintln!("{} v{}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
    eprintln!("  {}", env!("CARGO_PKG_DESCRIPTION"));
    eprintln!();
    eprintln!("Usage:");
    eprintln!("  rget <url> [output_path]");
    eprintln!();
    eprintln!("Examples:");
    eprintln!("  rget https://example.com");
    eprintln!("  rget https://example.com ./downloads/file");
    eprintln!();
}

fn render_progress(downloaded: u64, total_size: Option<u64>, speed: f64) {
    let speed_str = format_speed(speed);
    print!("\r\x1b[2K");

    match total_size {
        Some(total) if total > 0 => {
            let percent = (downloaded as f64 / total as f64 * 100.0).min(100.0);
            let remaining = total.saturating_sub(downloaded);
            let eta = if speed > 0.0 {
                remaining as f64 / speed
            } else {
                f64::INFINITY
            };
            print!(
                "{:.2}% ({:.2}/{:.2} MB) {} | ETA: {}",
                percent,
                to_mb(downloaded),
                to_mb(total),
                speed_str,
                format_eta(eta)
            );
        }
        _ => {
            print!("{:.2} MB downloaded | {}", to_mb(downloaded), speed_str);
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
    let args: Vec<String> = env::args().collect();

    if args.len() < 2 || args[1] == "--help" || args[1] == "-h" {
        print_usage();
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
    let mut start = fs::metadata(path_obj).await.map(|m| m.len()).unwrap_or(0);

    println!("Starting download from: {}", url);
    if start > 0 {
        println!("Found existing file ({} bytes), attempting resume...", start);
    }

    let client = Client::builder()
        .tcp_keepalive(Duration::from_secs(30))
        .connect_timeout(Duration::from_secs(15))
        .build()?;

    let mut request = client.get(url);
    if start > 0 {
        request = request.header(RANGE, format!("bytes={}-", start));
    }

    let mut response = request.send().await?;
    let status = response.status();

    if status == StatusCode::RANGE_NOT_SATISFIABLE && start > 0 {
        println!("Server reports file is already completely downloaded ({} bytes).", start);
        return Ok(());
    }

    if !status.is_success() {
        return Err(format!("Server returned HTTP {}", status).into());
    }

    let mut should_truncate = false;
    if start > 0 && status == StatusCode::OK {
        println!("Server does not support resume (HTTP 200); restarting from byte 0.");
        start = 0;
        should_truncate = true;
    } else if status == StatusCode::PARTIAL_CONTENT {
        println!("Resuming from byte {}", start);
    }

    let content_length = response
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());

    let total_size = content_length.map(|len| start + len);

    let mut open_opts = OpenOptions::new();
    open_opts.create(true).write(true);
    if should_truncate || start == 0 {
        open_opts.truncate(true);
    } else {
        open_opts.append(true);
    }

    let file = open_opts.open(path_obj).await?;
    let mut writer = BufWriter::with_capacity(64 * 1024, file);

    println!("Saving to: {}", path_obj.display());

    let mut downloaded = start;
    let start_time = Instant::now();
    let mut last_ui_update = Instant::now();
    let mut last_speed_check = Instant::now();
    let mut last_downloaded = downloaded;
    let mut current_speed = 0.0;

    while let Some(chunk) = response.chunk().await? {
        writer.write_all(&chunk).await?;
        downloaded += chunk.len() as u64;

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

    writer.flush().await?;

    let elapsed = start_time.elapsed().as_secs_f64();
    let avg_speed = if elapsed > 0.0 {
        (downloaded - start) as f64 / elapsed
    } else {
        0.0
    };
    render_progress(downloaded, total_size.or(Some(downloaded)), avg_speed);

    println!("\nDownload complete in {:.2}s!", elapsed);

    Ok(())
}
