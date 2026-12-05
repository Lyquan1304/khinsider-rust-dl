use anyhow::{Context, Result};
use futures::stream::{self, StreamExt};
use indicatif::{ProgressBar, ProgressStyle};
use reqwest::Client;
use scraper::{Html, Selector};
use std::collections::HashMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::fs::File;
use tokio::io::AsyncWriteExt;
use url::Url;

const BASE_URL: &str = "https://downloads.khinsider.com";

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
    io::stdout().flush().unwrap();
    let mut input = String::new();
    io::stdin().read_line(&mut input).unwrap();
    input.trim().to_string()
}

async fn get_album_info(client: &Client, album_url: &str) -> Result<(String, Vec<String>)> {
    let res = client.get(album_url).send().await?.text().await?;
    let document = Html::parse_document(&res);

    // Lấy tên Album
    let h2_selector = Selector::parse("h2").unwrap();
    let album_title = document
        .select(&h2_selector)
        .next()
        .map(|el| sanitize_filename(&el.text().collect::<String>()))
        .unwrap_or_else(|| "Unknown_Album".to_string());

    // Lấy danh sách link các bài hát trong bảng #songlist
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

        if let Some(a) = row.select(&a_selector).next() {
            if let Some(href) = a.value().attr("href") {
                if href.contains("/game-soundtracks/album/") {
                    let full_url = base.join(href)?.to_string();
                    if !track_pages.contains(&full_url) {
                        track_pages.push(full_url);
                    }
                }
            }
        }
    }

    if track_pages.is_empty() {
        anyhow::bail!("Không tìm thấy bài hát nào. Hãy kiểm tra lại đường dẫn Album!");
    }

    Ok((album_title, track_pages))
}

async fn get_direct_audio_url(
    client: &Client,
    track_url: &str,
    preferred_format: &str,
) -> Result<Option<String>> {
    let res = client.get(track_url).send().await?.text().await?;
    let document = Html::parse_document(&res);

    let a_selector = Selector::parse("a[href]").unwrap();
    let span_selector = Selector::parse("span.songDownloadLink").unwrap();

    let mut links: HashMap<String, String> = HashMap::new();

    for a in document.select(&a_selector) {
        if a.select(&span_selector).next().is_some() {
            if let Some(href) = a.value().attr("href") {
                if let Some(ext) = Path::new(href).extension().and_then(|s| s.to_str()) {
                    links.insert(ext.to_lowercase(), href.to_string());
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
    pb: ProgressBar,
) -> Result<()> {
    if let Some(audio_url) = get_direct_audio_url(&client, &track_url, &preferred_format).await? {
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

        // Bỏ qua nếu file đã tải trước đó
        if filepath.exists() && fs::metadata(&filepath)?.len() > 0 {
            pb.inc(1);
            return Ok(());
        }

        let mut response = client.get(&audio_url).send().await?.error_for_status()?;
        let mut file = File::create(&filepath).await?;

        while let Some(chunk) = response.chunk().await? {
            file.write_all(&chunk).await?;
        }
        file.flush().await?;
    }

    pb.inc(1);
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    println!("=== KHINSIDER DOWNLOADER (RUST EDITION) ===");

    let album_url = read_input("Nhập URL Album: ");
    if !album_url.starts_with("http") {
        println!("URL không hợp lệ!");
        return Ok(());
    }

    let fmt_input = read_input("Chọn định dạng ưu tiên (mp3 / flac) [Mặc định: mp3]: ").to_lowercase();
    let preferred_format = if fmt_input == "flac" {
        "flac".to_string()
    } else {
        "mp3".to_string()
    };

    let client = Arc::new(
        Client::builder()
            .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36")
            .build()?,
    );

    println!("\nĐang phân tích thông tin album...");
    let (album_title, track_pages) = get_album_info(&client, &album_url)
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
            .template("{spinner:.green} [{elapsed_precise}] [{bar:40.cyan/blue}] {pos}/{len} bài ({eta})")?
            .progress_chars("#>-"),
    );

    let save_dir_arc = Arc::new(save_dir.clone());
    let fmt_arc = Arc::new(preferred_format);

    // Tải bất đồng bộ tối đa 6 luồng cùng lúc
    let concurrency = 6;
    stream::iter(track_pages)
        .map(|url| {
            let client = Arc::clone(&client);
            let dir = Arc::clone(&save_dir_arc);
            let fmt = Arc::clone(&fmt_arc);
            let pb = pb.clone();
            async move {
                if let Err(e) = download_track(client, url.clone(), dir, fmt, pb).await {
                    eprintln!("\nLỗi tải {}: {}", url, e);
                }
            }
        })
        .buffer_unordered(concurrency)
        .collect::<Vec<()>>()
        .await;

    pb.finish_with_message("Hoàn tất!");
    println!("\nTải xong! Nhạc được lưu tại: {:?}", save_dir);
    read_input("\nNhấn Enter để thoát...");

    Ok(())
}
