use anyhow::{Context, Result};
use futures::stream::{self, StreamExt};
use indicatif::{ProgressBar, ProgressStyle};
use reqwest::header::{HeaderMap, HeaderValue, ACCEPT, ACCEPT_LANGUAGE, REFERER, UPGRADE_INSECURE_REQUESTS};
use reqwest::Client;
use scraper::{Html, Selector};
use std::collections::HashMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::fs::File;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use url::Url;

const BASE_URL: &str = "https://downloads.khinsider.com";
const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

fn sanitize_filename(name: &str) -> String {
    name.chars()
        .map(|c| match c {
            '\\' | '/' | '*' | '?' | '"' | '<' | '>' | '|' | ':' => '_',
            _ => c,
        })
        .collect::<String>()
        .trim()
        .to_string()
}

fn read_input(prompt: &str) -> String {
    print!("{}", prompt);
    let _ = io::stdout().flush();
    let mut input = String::new();
    let _ = io::stdin().read_line(&mut input);
    input.trim().trim_matches('"').trim_matches('\'').to_string()
}

fn build_client() -> Result<Client> {
    let mut headers = HeaderMap::new();
    headers.insert(
        ACCEPT,
        HeaderValue::from_static("text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,*/*;q=0.8"),
    );
    headers.insert(ACCEPT_LANGUAGE, HeaderValue::from_static("en-US,en;q=0.9"));
    headers.insert(REFERER, HeaderValue::from_static("https://downloads.khinsider.com/"));
    headers.insert(UPGRADE_INSECURE_REQUESTS, HeaderValue::from_static("1"));
    headers.insert("Sec-Fetch-Dest", HeaderValue::from_static("document"));
    headers.insert("Sec-Fetch-Mode", HeaderValue::from_static("navigate"));
    headers.insert("Sec-Fetch-Site", HeaderValue::from_static("same-origin"));

    let client = Client::builder()
        .user_agent(USER_AGENT)
        .default_headers(headers)
        .cookie_store(true)
        .build()?;

    Ok(client)
}

/// Lấy nội dung HTML bằng curl hệ thống (dự phòng khi reqwest bị 403)
async fn fetch_html_via_curl(url: &str) -> Result<String> {
    let curl_bin = if cfg!(windows) { "curl.exe" } else { "curl" };
    let output = Command::new(curl_bin)
        .args([
            "-sS",
            "-L",
            "--compressed",
            "-A",
            USER_AGENT,
            "-H",
            "Accept: text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
            "-H",
            "Accept-Language: en-US,en;q=0.9",
            "-H",
            "Referer: https://downloads.khinsider.com/",
            url,
        ])
        .output()
        .await
        .context("Không thể chạy lệnh curl hệ thống")?;

    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("curl thất bại: {}", err.trim());
    }

    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

/// Tải file âm thanh bằng curl hệ thống (dự phòng khi reqwest bị 403)
async fn download_file_via_curl(url: &str, filepath: &Path) -> Result<()> {
    let curl_bin = if cfg!(windows) { "curl.exe" } else { "curl" };
    let status = Command::new(curl_bin)
        .args([
            "-sS",
            "-L",
            "-A",
            USER_AGENT,
            "-H",
            "Referer: https://downloads.khinsider.com/",
            "-o",
            filepath.to_str().unwrap_or("track.mp3"),
            url,
        ])
        .status()
        .await
        .context("Không thể chạy curl để tải file")?;

    if !status.success() {
        anyhow::bail!("curl tải file thất bại (mã thoát: {:?})", status.code());
    }
    Ok(())
}

/// Lấy HTML thông minh: ưu tiên reqwest, tự động chuyển sang curl nếu gặp 403
async fn fetch_html(client: &Client, url: &str, use_curl: &AtomicBool) -> Result<String> {
    if !use_curl.load(Ordering::Relaxed) {
        if let Ok(resp) = client.get(url).send().await {
            if resp.status().is_success() {
                return Ok(resp.text().await?);
            }
            if resp.status().as_u16() == 403 {
                use_curl.store(true, Ordering::Relaxed);
                println!("-> Phát hiện chặn 403, tự động chuyển sang chế độ tải tương thích (curl)...");
            } else {
                anyhow::bail!("Máy chủ trả về mã lỗi HTTP: {}", resp.status());
            }
        }
    }

    fetch_html_via_curl(url).await
}

async fn get_album_info(
    client: &Client,
    album_url: &str,
    use_curl: &AtomicBool,
) -> Result<(String, Vec<String>)> {
    let res = fetch_html(client, album_url, use_curl)
        .await
        .context("Không thể tải trang album")?;

    let document = Html::parse_document(&res);

    let h2_selector = Selector::parse("h2").unwrap();
    let album_title = document
        .select(&h2_selector)
        .next()
        .map(|el| sanitize_filename(&el.text().collect::<String>()))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Unknown_Album".to_string());

    let row_selector = Selector::parse("table#songlist tr").unwrap();
    let a_selector = Selector::parse("a[href]").unwrap();
    let base = Url::parse(BASE_URL)?;

    let mut track_pages = Vec::new();
    for row in document.select(&row_selector) {
        if let Some(id) = row.value().attr("id") {
            if id == "songlist_header" || id == "songlist_footer" {
                continue;
            }
        }

        for a in row.select(&a_selector) {
            if let Some(href) = a.value().attr("href") {
                if href.contains("/album/") && !href.starts_with("javascript") && !href.starts_with('#') {
                    if let Ok(full_url) = base.join(href) {
                        let url_str = full_url.to_string();
                        if !track_pages.contains(&url_str) {
                            track_pages.push(url_str);
                        }
                        break;
                    }
                }
            }
        }
    }

    if track_pages.is_empty() {
        anyhow::bail!(
            "Không tìm thấy bài hát nào. Trang web có thể đang yêu cầu xác minh Cloudflare hoặc sai link Album."
        );
    }

    Ok((album_title, track_pages))
}

async fn get_direct_audio_url(
    client: &Client,
    track_url: &str,
    preferred_format: &str,
    use_curl: &AtomicBool,
) -> Result<Option<String>> {
    let res = fetch_html(client, track_url, use_curl).await?;
    let document = Html::parse_document(&res);

    let a_selector = Selector::parse("a[href]").unwrap();
    let span_selector = Selector::parse("span.songDownloadLink").unwrap();
    let base = Url::parse(BASE_URL)?;

    let mut links: HashMap<String, String> = HashMap::new();

    for a in document.select(&a_selector) {
        if let Some(href) = a.value().attr("href") {
            let is_download_btn = a.select(&span_selector).next().is_some();
            let lower = href.to_lowercase();
            let is_audio_file = lower.ends_with(".mp3")
                || lower.ends_with(".flac")
                || lower.ends_with(".ogg")
                || lower.ends_with(".m4a")
                || lower.ends_with(".wav");

            if is_download_btn || (is_audio_file && href.starts_with("http")) {
                if let Ok(full_url) = base.join(href) {
                    if let Some(ext) = Path::new(full_url.path())
                        .extension()
                        .and_then(|s| s.to_str())
                    {
                        links.insert(ext.to_lowercase(), full_url.to_string());
                    }
                }
            }
        }
    }

    if let Some(url) = links.get(preferred_format) {
        Ok(Some(url.clone()))
    } else {
        Ok(links.values().next().cloned())
    }
}

async fn download_track(
    client: Arc<Client>,
    track_url: String,
    save_dir: Arc<PathBuf>,
    preferred_format: Arc<String>,
    use_curl: Arc<AtomicBool>,
    pb: ProgressBar,
) -> Result<()> {
    if let Some(audio_url) =
        get_direct_audio_url(&client, &track_url, &preferred_format, &use_curl).await?
    {
        let parsed_url = Url::parse(&audio_url)?;
        let raw_filename = parsed_url
            .path_segments()
            .and_then(|segments| segments.last())
            .unwrap_or("unknown_track.mp3");

        let decoded_name = urlencoding::decode(raw_filename)
            .unwrap_or_else(|_| raw_filename.into())
            .to_string();
        let filename = sanitize_filename(&decoded_name);
        let filepath = save_dir.join(&filename);

        if filepath.exists() && fs::metadata(&filepath)?.len() > 0 {
            pb.inc(1);
            return Ok(());
        }

        if use_curl.load(Ordering::Relaxed) {
            download_file_via_curl(&audio_url, &filepath).await?;
        } else {
            let resp = client.get(&audio_url).send().await?;
            if resp.status().as_u16() == 403 {
                use_curl.store(true, Ordering::Relaxed);
                download_file_via_curl(&audio_url, &filepath).await?;
            } else {
                let mut response = resp.error_for_status()?;
                let mut file = File::create(&filepath).await?;
                while let Some(chunk) = response.chunk().await? {
                    file.write_all(&chunk).await?;
                }
                file.flush().await?;
            }
        }
    }

    pb.inc(1);
    Ok(())
}

async fn run() -> Result<()> {
    println!("=== KHINSIDER DOWNLOADER v0.2 (RUST EDITION) ===");

    let album_url = read_input("Nhập URL Album: ");
    if !album_url.starts_with("http") {
        anyhow::bail!("URL không hợp lệ! Link phải bắt đầu bằng https://");
    }

    let fmt_input =
        read_input("Chọn định dạng ưu tiên (mp3 / flac) [Mặc định: mp3]: ").to_lowercase();
    let preferred_format = if fmt_input == "flac" {
        "flac".to_string()
    } else {
        "mp3".to_string()
    };

    let client = Arc::new(build_client()?);
    let use_curl = Arc::new(AtomicBool::new(false));

    println!("\nĐang phân tích thông tin album...");
    let (album_title, track_pages) = get_album_info(&client, &album_url, &use_curl)
        .await
        .context("Lỗi khi lấy thông tin album")?;

    println!("Album: {}", album_title);
    println!("Tổng số bài: {}", track_pages.len());

    let save_dir = std::env::current_dir()?.join("Downloads").join(&album_title);
    fs::create_dir_all(&save_dir)?;
    println!("Thư mục lưu: {:?}\n", save_dir);

    let pb = ProgressBar::new(track_pages.len() as u64);
    pb.set_style(
        ProgressStyle::default_bar()
            .template(
                "{spinner:.green} [{elapsed_precise}] [{bar:40.cyan/blue}] {pos}/{len} bài ({eta})",
            )?
            .progress_chars("#>-"),
    );

    let save_dir_arc = Arc::new(save_dir.clone());
    let fmt_arc = Arc::new(preferred_format);

    // Tải 3 luồng song song để tránh bị Khinsider giới hạn tốc độ / chặn 403
    let concurrency = 3;
    stream::iter(track_pages)
        .map(|url| {
            let client = Arc::clone(&client);
            let dir = Arc::clone(&save_dir_arc);
            let fmt = Arc::clone(&fmt_arc);
            let use_curl = Arc::clone(&use_curl);
            let pb = pb.clone();
            async move {
                if let Err(e) =
                    download_track(client, url.clone(), dir, fmt, use_curl, pb.clone()).await
                {
                    pb.println(format!("Lỗi tải {}: {:#}", url, e));
                }
            }
        })
        .buffer_unordered(concurrency)
        .collect::<Vec<()>>()
        .await;

    pb.finish_with_message("Hoàn tất!");
    println!("\nTải xong! Nhạc được lưu tại: {:?}", save_dir);

    Ok(())
}

#[tokio::main]
async fn main() {
    if let Err(e) = run().await {
        eprintln!("\n[LỖI]: {:#}", e);
    }
    read_input("\nNhấn Enter để thoát...");
}
