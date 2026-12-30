# Rget

A simple downloader written in Rust. `rget` allows you to download files from the internet with automatic resume support, custom HTTP headers, retry backoff, and an adaptive real-time terminal progress display.

---

## Features

* Automatic resume support for interrupted downloads
* Custom HTTP header support (`-H` / `--header`) across initial and resumed requests
* Exponential backoff retries on network errors and transient HTTP failures
* Adaptive terminal progress bar with compact size, speed, and ETA display
* Supports saving to a specific file path or directly into a target directory
* Lightweight single-threaded async runtime

---

## Installation

### From Source

Make sure you have [Rust](https://www.rust-lang.org/tools/install) installed.

```bash
git clone https://github.com/ddCeka/rget.git
cd rget
cargo build --release
```

To build with vendored OpenSSL (useful for cross-compilation or environments without system TLS libraries):

```bash
cargo build --release --features vendored-tls
```

The compiled binary will be located in `target/release/rget`.

---

## Usage

```bash
rget [options] <url> [output_path]
```

### Options

* `-H, --header <header>` — Add custom HTTP header (can be used multiple times)
* `-h, --help` — Show help message
* `-V, --version` — Show version information

### Examples

Download a file to the current directory:

```bash
rget https://example.com/file.zip
```

Download a file to a specific file path:

```bash
rget https://example.com/file.zip ./downloads/archive.zip
```

Download a file into an existing directory (infers filename from the URL):

```bash
rget https://example.com/file.zip ./downloads/
```

Download a file with custom HTTP headers:

```bash
rget -H "Authorization: Bearer TOKEN" -H "X-Custom-Header: value" https://example.com/file.zip
```

---

## Output

While downloading, `rget` displays:

* Visual progress bar (automatically adapts to terminal width)
* Completion percentage
* Downloaded size / Total size
* Smoothed download speed
* Estimated time remaining (ETA)

Example:

```text
From: https://example.com/file.zip
Saving to: file.zip
 4.5M/10.0M 500K/s 11s [###########-------------]  45%
```

---

## License

[MIT License © 2026](LICENSE)
