//! Resumable download manager with retry logic and progress tracking.
//!
//! Key features:
//! - HTTP Range requests for resumable downloads
//! - Exponential backoff retry on failures
//! - Progress tracking and persistence
//! - File integrity verification via Content-Length
//!
//! TODO need to test retry logic?

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{anyhow, Context, Result};

use chrono::{DateTime, Utc};
use futures::StreamExt;
use reqwest::{header, Client, Response, StatusCode};
use tokio::fs::{self, OpenOptions};
use tokio::io::AsyncWriteExt;
use tracing::{debug, info, instrument, warn};

use crate::grib_index::{ByteRange, GribIndex, ParamFilter};
use crate::state::{DownloadState, DownloadStatus};

/// Configuration for the download manager.
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct DownloadConfig {
    /// Maximum number of retry attempts
    pub max_retries: u32,
    /// Initial retry delay (doubles each retry)
    pub initial_retry_delay: Duration,
    /// Maximum retry delay
    pub max_retry_delay: Duration,
    /// HTTP request timeout
    pub request_timeout: Duration,
    /// Chunk size for streaming downloads (64KB default)
    pub chunk_size: usize,
    /// Directory for temporary download files
    pub temp_dir: PathBuf,
    /// Directory for completed downloads
    pub output_dir: PathBuf,
}

impl Default for DownloadConfig {
    fn default() -> Self {
        Self {
            max_retries: 5,
            initial_retry_delay: Duration::from_secs(2),
            max_retry_delay: Duration::from_secs(120),
            request_timeout: Duration::from_secs(600), // 10 minutes
            chunk_size: 64 * 1024,                     // 64KB
            temp_dir: PathBuf::from("/tmp/weather-downloads"),
            output_dir: PathBuf::from("/data/downloads"),
        }
    }
}

/// Download progress information.
#[derive(Debug, Clone)]
pub struct DownloadProgress {
    pub url: String,
    pub total_bytes: Option<u64>,
    pub downloaded_bytes: u64,
    pub started_at: DateTime<Utc>,
    pub last_update: DateTime<Utc>,
    pub retry_count: u32,
}

impl DownloadProgress {
    pub fn percent_complete(&self) -> Option<f64> {
        self.total_bytes
            .map(|total| (self.downloaded_bytes as f64 / total as f64) * 100.0)
    }

    pub fn bytes_per_second(&self) -> f64 {
        let elapsed = (self.last_update - self.started_at).num_seconds() as f64;
        if elapsed > 0.0 {
            self.downloaded_bytes as f64 / elapsed
        } else {
            0.0
        }
    }
}

/// Manages downloads with resumption and retry support.
pub struct DownloadManager {
    client: Client,
    config: DownloadConfig,
}

impl DownloadManager {
    /// Create a new download manager with the given configuration.
    pub fn new(config: DownloadConfig) -> Result<Self> {
        let client = Client::builder()
            .timeout(config.request_timeout)
            .connect_timeout(Duration::from_secs(30))
            .pool_max_idle_per_host(4)
            .tcp_nodelay(true)
            .build()
            .context("Failed to create HTTP client")?;

        Ok(Self { client, config })
    }

    /// Download a file with automatic retry and resumption.
    ///
    /// Returns the path to the completed download.
    ///
    /// # Arguments
    /// * `skip_size_validation` - If true, skip Content-Length validation after download.
    ///   Useful for sources like NDFD where files are updated in-place during download.
    #[instrument(skip(self, state), fields(url = %url))]
    pub async fn download(
        &self,
        url: &str,
        filename: &str,
        state: &DownloadState,
        skip_size_validation: bool,
    ) -> Result<PathBuf> {
        // Ensure directories exist
        fs::create_dir_all(&self.config.temp_dir).await?;
        fs::create_dir_all(&self.config.output_dir).await?;

        let temp_path = self.config.temp_dir.join(format!("{}.partial", filename));
        let final_path = self.config.output_dir.join(filename);

        // Check if already completed
        if final_path.exists() {
            info!(path = %final_path.display(), "File already exists, skipping download");
            // If not already in completed_downloads, add it
            if !state.is_already_downloaded(url).await? {
                // Get or create download state
                state.get_or_create(url, filename).await?;
                // Mark as completed in database so it gets ingested
                state.update_status(url, DownloadStatus::Completed).await?;
            }
            return Ok(final_path);
        }

        // Get or create download state
        let mut progress = state.get_or_create(url, filename).await?;

        // Check for partial download
        let resume_from = if temp_path.exists() {
            let metadata = fs::metadata(&temp_path).await?;
            metadata.len()
        } else {
            0
        };

        progress.downloaded_bytes = resume_from;
        progress.started_at = Utc::now();

        info!(
            url = %url,
            filename = %filename,
            resume_from = resume_from,
            "Starting download"
        );

        let mut retry_count = 0;
        let mut delay = self.config.initial_retry_delay;

        loop {
            match self
                .download_with_resume(url, &temp_path, &mut progress, state)
                .await
            {
                Ok(()) => {
                    // Verify and move to final location
                    if let Some(expected) = progress.total_bytes {
                        let actual = fs::metadata(&temp_path).await?.len();
                        if !skip_size_validation && actual != expected {
                            return Err(anyhow!(
                                "Download size mismatch: expected {} bytes, got {}",
                                expected,
                                actual
                            ));
                        }
                        // Log if sizes don't match but we're skipping validation
                        if skip_size_validation && actual != expected {
                            info!(
                                expected = expected,
                                actual = actual,
                                "Size mismatch ignored (skip_size_validation enabled)"
                            );
                        }
                    }

                    // Move to final location (use copy+delete for cross-filesystem support)
                    if let Err(_) = fs::rename(&temp_path, &final_path).await {
                        // rename failed (likely cross-device), fall back to copy+delete
                        fs::copy(&temp_path, &final_path).await?;
                        fs::remove_file(&temp_path).await?;
                    }

                    // Update state
                    state.update_status(url, DownloadStatus::Completed).await?;

                    info!(
                        path = %final_path.display(),
                        bytes = progress.downloaded_bytes,
                        "Download completed"
                    );

                    return Ok(final_path);
                }
                Err(e) => {
                    retry_count += 1;
                    progress.retry_count = retry_count;

                    if retry_count > self.config.max_retries {
                        state.update_status(url, DownloadStatus::Failed).await?;
                        return Err(anyhow!(
                            "Download failed after {} retries: {}",
                            retry_count,
                            e
                        ));
                    }

                    warn!(
                        error = %e,
                        retry = retry_count,
                        max_retries = self.config.max_retries,
                        delay_secs = delay.as_secs(),
                        "Download failed, retrying"
                    );

                    // Update state
                    state.update_status(url, DownloadStatus::Retrying).await?;
                    state.update_progress(url, &progress).await?;

                    // Wait before retry
                    tokio::time::sleep(delay).await;

                    // Exponential backoff
                    delay = std::cmp::min(delay * 2, self.config.max_retry_delay);
                }
            }
        }
    }

    /// Download with HTTP Range support for resumption.
    async fn download_with_resume(
        &self,
        url: &str,
        temp_path: &Path,
        progress: &mut DownloadProgress,
        state: &DownloadState,
    ) -> Result<()> {
        // First, get file size with HEAD request (if we don't have it)
        if progress.total_bytes.is_none() {
            progress.total_bytes = self.get_content_length(url).await?;
        }

        // Check if server supports range requests
        let supports_range = self.check_range_support(url).await.unwrap_or(false);

        // Loop to handle RANGE_NOT_SATISFIABLE retry without recursion
        loop {
            let resume_from = if temp_path.exists() {
                fs::metadata(temp_path).await?.len()
            } else {
                0
            };

            // If we already have all the bytes, we're done
            if let Some(total) = progress.total_bytes {
                if resume_from >= total {
                    progress.downloaded_bytes = total;
                    return Ok(());
                }
            }

            // Build request
            let mut request = self.client.get(url);

            if resume_from > 0 && supports_range {
                info!(
                    resume_from = resume_from,
                    total = ?progress.total_bytes,
                    "Resuming download"
                );
                request = request.header(header::RANGE, format!("bytes={}-", resume_from));
                progress.downloaded_bytes = resume_from;
            } else if resume_from > 0 {
                warn!("Server does not support range requests, restarting download");
                fs::remove_file(temp_path).await.ok();
                progress.downloaded_bytes = 0;
            }

            let response = request.send().await.context("HTTP request failed")?;

            // Check status
            match response.status() {
                StatusCode::OK => {
                    // Full content, start from scratch
                    if resume_from > 0 {
                        fs::remove_file(temp_path).await.ok();
                        progress.downloaded_bytes = 0;
                    }
                }
                StatusCode::PARTIAL_CONTENT => {
                    // Partial content, resuming
                    debug!("Received partial content, resuming download");
                }
                StatusCode::RANGE_NOT_SATISFIABLE => {
                    // We have more than what's available (possibly complete)
                    if let Some(total) = progress.total_bytes {
                        if resume_from >= total {
                            return Ok(());
                        }
                    }
                    // Otherwise, start over and retry
                    fs::remove_file(temp_path).await.ok();
                    progress.downloaded_bytes = 0;
                    continue; // Retry the loop
                }
                status => {
                    return Err(anyhow!("HTTP error: {}", status));
                }
            }

            // Update total size if not set
            if progress.total_bytes.is_none() {
                progress.total_bytes = response
                    .headers()
                    .get(header::CONTENT_LENGTH)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.parse().ok());
            }

            // Stream to file
            return self
                .stream_to_file(response, temp_path, progress, state)
                .await;
        }
    }

    /// Stream response body to file with progress updates.
    async fn stream_to_file(
        &self,
        response: Response,
        path: &Path,
        progress: &mut DownloadProgress,
        state: &DownloadState,
    ) -> Result<()> {
        // Open file for appending
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .await
            .context("Failed to open output file")?;

        let mut stream = response.bytes_stream();
        let mut bytes_since_update = 0u64;
        let update_interval = 1_000_000; // Update state every 1MB

        while let Some(chunk) = stream.next().await {
            let chunk = chunk.context("Error reading response chunk")?;

            file.write_all(&chunk)
                .await
                .context("Error writing to file")?;

            progress.downloaded_bytes += chunk.len() as u64;
            progress.last_update = Utc::now();
            bytes_since_update += chunk.len() as u64;

            // Periodic state update
            if bytes_since_update >= update_interval {
                state.update_progress(&progress.url, progress).await?;
                bytes_since_update = 0;

                if let Some(percent) = progress.percent_complete() {
                    debug!(
                        downloaded = progress.downloaded_bytes,
                        total = ?progress.total_bytes,
                        percent = format!("{:.1}%", percent),
                        speed = format!("{:.1} KB/s", progress.bytes_per_second() / 1024.0),
                        "Download progress"
                    );
                }
            }
        }

        // Flush and sync
        file.flush().await?;
        file.sync_all().await?;

        Ok(())
    }

    /// Get content length with HEAD request.
    async fn get_content_length(&self, url: &str) -> Result<Option<u64>> {
        let response = self
            .client
            .head(url)
            .send()
            .await
            .context("HEAD request failed")?;

        if !response.status().is_success() {
            return Ok(None);
        }

        Ok(response
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse().ok()))
    }

    /// Check if server supports HTTP Range requests.
    async fn check_range_support(&self, url: &str) -> Result<bool> {
        let response = self
            .client
            .head(url)
            .send()
            .await
            .context("HEAD request failed")?;

        if !response.status().is_success() {
            return Ok(false);
        }

        // Check Accept-Ranges header
        if let Some(accept_ranges) = response.headers().get(header::ACCEPT_RANGES) {
            if let Ok(value) = accept_ranges.to_str() {
                return Ok(value != "none");
            }
        }

        // Assume support if header is missing (many servers don't send it)
        Ok(true)
    }

    // =========================================================================
    // Selective Download Methods (using .idx files)
    // =========================================================================

    /// Download only specific GRIB messages using an index file.
    ///
    /// This method:
    /// 1. Fetches the .idx index file
    /// 2. Parses it to find byte offsets for requested parameters
    /// 3. Downloads only those byte ranges
    /// 4. Concatenates them into a valid GRIB file
    ///
    /// Falls back to full download on any error.
    ///
    /// # Arguments
    /// * `url` - URL of the GRIB file
    /// * `filename` - Output filename
    /// * `index_suffix` - Suffix for index file (usually ".idx")
    /// * `filters` - Parameter/level filters to match
    /// * `state` - Download state tracker
    ///
    /// # Returns
    /// * `Ok(SelectiveDownloadResult::Success(path))` - Selective download succeeded
    /// * `Ok(SelectiveDownloadResult::Fallback(reason))` - Should fall back to full download
    /// * `Err(e)` - Fatal error (should not fall back)
    #[instrument(skip(self, state, filters), fields(url = %url))]
    pub async fn download_selective(
        &self,
        url: &str,
        filename: &str,
        index_suffix: &str,
        filters: &[ParamFilter],
        state: &DownloadState,
    ) -> Result<SelectiveDownloadResult> {
        // Ensure directories exist
        fs::create_dir_all(&self.config.temp_dir).await?;
        fs::create_dir_all(&self.config.output_dir).await?;

        let final_path = self.config.output_dir.join(filename);

        // Check if already completed
        if final_path.exists() {
            info!(path = %final_path.display(), "File already exists, skipping download");
            if !state.is_already_downloaded(url).await? {
                state.get_or_create(url, filename).await?;
                state.update_status(url, DownloadStatus::Completed).await?;
            }
            return Ok(SelectiveDownloadResult::Success(final_path));
        }

        // Build index URL
        let index_url = format!("{}{}", url, index_suffix);

        // Fetch index file
        let index_content = match self.fetch_index_file(&index_url).await {
            Ok(content) => content,
            Err(e) => {
                warn!(
                    index_url = %index_url,
                    error = %e,
                    "Failed to fetch index file, falling back to full download"
                );
                return Ok(SelectiveDownloadResult::Fallback(format!(
                    "Index fetch failed: {}",
                    e
                )));
            }
        };

        // Get file size for calculating last message range
        let file_size = self.get_content_length(url).await.unwrap_or(None);

        // Parse index
        let index = match GribIndex::parse(&index_content, file_size) {
            Ok(idx) => idx,
            Err(e) => {
                warn!(
                    error = %e,
                    "Failed to parse index file, falling back to full download"
                );
                return Ok(SelectiveDownloadResult::Fallback(format!(
                    "Index parse failed: {}",
                    e
                )));
            }
        };

        info!(
            index_entries = index.len(),
            filter_count = filters.len(),
            "Parsed index file"
        );

        // Find matching entries
        let matching = index.find_matching_entries(filters);

        if matching.is_empty() {
            warn!(
                filters = ?filters.iter().map(|f| format!("{}:{}", f.parameter, f.level)).collect::<Vec<_>>(),
                "No matching parameters found in index, falling back to full download"
            );
            return Ok(SelectiveDownloadResult::Fallback(
                "No matching parameters in index".to_string(),
            ));
        }

        // Check for missing filters and warn
        let mut found_filters = std::collections::HashSet::new();
        for entry in &matching {
            for filter in filters {
                if filter.matches(entry) {
                    found_filters.insert(format!("{}:{}", filter.parameter, filter.level));
                }
            }
        }

        let requested: std::collections::HashSet<_> = filters
            .iter()
            .map(|f| format!("{}:{}", f.parameter, f.level))
            .collect();

        let missing: Vec<_> = requested.difference(&found_filters).collect();
        // NBM and friends publish different fields per forecast hour, so a
        // partial match is normal; debug keeps it out of production logs.
        if !missing.is_empty() {
            debug!(
                missing_params = ?missing,
                "Some requested parameters not found in index"
            );
        }

        // Calculate byte ranges
        let ranges = index.get_byte_ranges(filters);

        // Optionally merge nearby ranges to reduce HTTP requests
        // Using 0 threshold means only truly adjacent ranges are merged
        let merged_ranges = GribIndex::merge_ranges(ranges, 0);

        let total_selective_bytes: u64 = merged_ranges.iter().map(|r| r.size()).sum();

        info!(
            matched_messages = matching.len(),
            byte_ranges = merged_ranges.len(),
            selective_bytes = total_selective_bytes,
            full_file_bytes = ?file_size,
            savings_percent = file_size.map(|fs| format!("{:.1}%", (1.0 - total_selective_bytes as f64 / fs as f64) * 100.0)),
            "Calculated selective download ranges"
        );

        // Download byte ranges. Not the `.partial` name of a full download: if this process is
        // killed part-way and the next attempt falls back to a full download, that download
        // would otherwise resume "the rest of the file" onto these slices and produce a file
        // of the right length with the wrong contents. (Still ends in `.partial`, so the
        // cleanup task sweeps a stale one.)
        let temp_path = self
            .config
            .temp_dir
            .join(format!("{}.selective.partial", filename));

        // Only the last message's range is ever a guess, and only when the file size is unknown.
        let last_range_is_a_guess = file_size.is_none();

        let downloaded = match self
            .download_byte_ranges(url, &merged_ranges, &temp_path, last_range_is_a_guess)
            .await
        {
            // Nothing so far has looked at the bytes themselves. The ranges come from an index
            // that may not belong to this version of the file, and the last one may have been
            // a guess: accept the result only if it is a whole number of GRIB messages.
            Ok(bytes_downloaded) => match validate_grib_file(&temp_path).await {
                Ok(messages) => Ok((bytes_downloaded, messages)),
                Err(e) => Err(e.context("assembled file is not a sequence of whole GRIB messages")),
            },
            Err(e) => Err(e),
        };

        match downloaded {
            Ok((bytes_downloaded, messages)) => {
                // Move to final location (use copy+delete for cross-filesystem support)
                if let Err(rename_err) = fs::rename(&temp_path, &final_path).await {
                    debug!(
                        error = %rename_err,
                        "rename failed (likely cross-device), falling back to copy"
                    );
                    fs::copy(&temp_path, &final_path).await?;
                    fs::remove_file(&temp_path).await?;
                }

                // Update state
                state.get_or_create(url, filename).await?;
                state.update_status(url, DownloadStatus::Completed).await?;

                info!(
                    path = %final_path.display(),
                    bytes = bytes_downloaded,
                    ranges = merged_ranges.len(),
                    messages,
                    "Selective download completed"
                );

                Ok(SelectiveDownloadResult::Success(final_path))
            }
            Err(e) => {
                // Clean up partial file
                fs::remove_file(&temp_path).await.ok();

                warn!(
                    error = format!("{e:#}"),
                    "Selective download failed, falling back to full download"
                );
                Ok(SelectiveDownloadResult::Fallback(format!(
                    "Range download failed: {:#}",
                    e
                )))
            }
        }
    }

    /// Fetch an index file (small text file, no resume needed).
    async fn fetch_index_file(&self, url: &str) -> Result<String> {
        let response = self
            .client
            .get(url)
            .timeout(Duration::from_secs(30))
            .send()
            .await
            .context("Index file request failed")?;

        if !response.status().is_success() {
            return Err(anyhow!("Index file not found: HTTP {}", response.status()));
        }

        let content = response.text().await.context("Failed to read index file")?;

        if content.is_empty() {
            return Err(anyhow!("Index file is empty"));
        }

        debug!(
            url = %url,
            size = content.len(),
            "Fetched index file"
        );

        Ok(content)
    }

    /// Download multiple byte ranges and concatenate them.
    ///
    /// Downloads each range sequentially (S3 doesn't support multi-range requests). Every range
    /// must come back with exactly the bytes asked for. The one exception is the last range when
    /// `last_range_is_a_guess` (the file size was unknown, so its end is an estimate): the server
    /// then answers up to the end of the file, which may be less.
    async fn download_byte_ranges(
        &self,
        url: &str,
        ranges: &[ByteRange],
        output_path: &Path,
        last_range_is_a_guess: bool,
    ) -> Result<u64> {
        // Create/truncate output file
        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(output_path)
            .await
            .context("Failed to create output file")?;

        let mut total_bytes = 0u64;

        for (i, range) in ranges.iter().enumerate() {
            debug!(
                range_index = i,
                start = range.start,
                end = range.end,
                size = range.size(),
                "Downloading byte range"
            );

            let response = self
                .client
                .get(url)
                .header(header::RANGE, range.to_http_range())
                .send()
                .await
                .with_context(|| format!("Range request failed for range {}", i))?;

            match response.status() {
                StatusCode::PARTIAL_CONTENT => {
                    // Expected for range requests
                }
                StatusCode::OK => {
                    // Server ignored Range header, returned full content
                    // This is unexpected but we'll handle it
                    warn!(
                        range_index = i,
                        "Server returned full content instead of range, aborting selective download"
                    );
                    return Err(anyhow!("Server does not support range requests"));
                }
                status => {
                    return Err(anyhow!("HTTP error for range {}: {}", i, status));
                }
            }

            // Stream this range to file
            let bytes = response
                .bytes()
                .await
                .context("Failed to read range data")?;

            // A 206 for `bytes=a-b` carries exactly b-a+1 bytes unless the file ends first. Less
            // is a cut transfer or a file that does not match its index; either way the slice is
            // not the messages that were asked for. (This used to pass anything between half and
            // double the expected size with a warning.)
            let expected = range.size();
            let actual = bytes.len() as u64;
            let may_end_early = last_range_is_a_guess && i + 1 == ranges.len();
            let acceptable = if may_end_early {
                actual > 0 && actual <= expected
            } else {
                actual == expected
            };
            if !acceptable {
                return Err(anyhow!(
                    "Range {} size mismatch: expected {} bytes, got {}",
                    i,
                    expected,
                    actual
                ));
            }

            file.write_all(&bytes)
                .await
                .context("Failed to write range data")?;

            total_bytes += actual;
        }

        // Flush and sync
        file.flush().await?;
        file.sync_all().await?;

        Ok(total_bytes)
    }
}

/// Check that the file at `path` is a whole number of GRIB messages; returns how many.
async fn validate_grib_file(path: &Path) -> Result<usize> {
    let mut file = fs::File::open(path)
        .await
        .context("Failed to open the assembled file")?;
    let len = file.metadata().await?.len();
    validate_grib_framing(&mut file, len).await
}

/// Walk `data` (of `len` bytes) message by message: each must start with `GRIB`, carry its own
/// length in section 0 and end with `7777` exactly that many bytes later, and the last one must
/// end at `len`. Reads 20 bytes per message, whatever its size.
///
/// This is what catches a selective download that is not what its index promised: a last
/// message cut short or run past, slices from a file that was replaced upstream, or leftovers
/// of another download.
async fn validate_grib_framing<R>(data: &mut R, len: u64) -> Result<usize>
where
    R: tokio::io::AsyncRead + tokio::io::AsyncSeek + Unpin,
{
    use tokio::io::{AsyncReadExt, AsyncSeekExt};

    /// Section 0 of a GRIB2 message; a GRIB1 message's length is within the first 8 bytes.
    const HEADER: u64 = 16;
    const END_MARKER: &[u8; 4] = b"7777";

    if len == 0 {
        return Err(anyhow!("file is empty"));
    }

    let mut offset = 0u64;
    let mut messages = 0usize;
    while offset < len {
        if len - offset < HEADER {
            return Err(anyhow!(
                "{} stray bytes after message {} (at byte {})",
                len - offset,
                messages,
                offset
            ));
        }
        let mut header = [0u8; HEADER as usize];
        data.seek(std::io::SeekFrom::Start(offset)).await?;
        data.read_exact(&mut header).await?;
        if &header[0..4] != b"GRIB" {
            return Err(anyhow!(
                "no GRIB marker at byte {} (message {})",
                offset,
                messages + 1
            ));
        }
        let message_len = match header[7] {
            2 => u64::from_be_bytes(header[8..16].try_into().expect("8 bytes")),
            1 => u64::from(header[4]) << 16 | u64::from(header[5]) << 8 | u64::from(header[6]),
            edition => {
                return Err(anyhow!(
                    "GRIB edition {} at byte {} is not supported",
                    edition,
                    offset
                ))
            }
        };
        if message_len < HEADER + END_MARKER.len() as u64 || message_len > len - offset {
            return Err(anyhow!(
                "message {} at byte {} says it is {} bytes long, but {} remain",
                messages + 1,
                offset,
                message_len,
                len - offset
            ));
        }
        let mut end = [0u8; 4];
        data.seek(std::io::SeekFrom::Start(
            offset + message_len - END_MARKER.len() as u64,
        ))
        .await?;
        data.read_exact(&mut end).await?;
        if &end != END_MARKER {
            return Err(anyhow!(
                "message {} at byte {} does not end with 7777",
                messages + 1,
                offset
            ));
        }
        offset += message_len;
        messages += 1;
    }

    Ok(messages)
}

/// Result of a selective download attempt.
#[derive(Debug)]
#[must_use = "SelectiveDownloadResult must be handled - check for Fallback case"]
pub enum SelectiveDownloadResult {
    /// Download succeeded, contains path to downloaded file
    Success(PathBuf),
    /// Should fall back to full download, contains reason
    Fallback(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_progress_percent() {
        let progress = DownloadProgress {
            url: "http://example.com/file".to_string(),
            total_bytes: Some(1000),
            downloaded_bytes: 500,
            started_at: Utc::now(),
            last_update: Utc::now(),
            retry_count: 0,
        };

        assert_eq!(progress.percent_complete(), Some(50.0));
    }

    #[test]
    fn test_progress_no_total() {
        let progress = DownloadProgress {
            url: "http://example.com/file".to_string(),
            total_bytes: None,
            downloaded_bytes: 500,
            started_at: Utc::now(),
            last_update: Utc::now(),
            retry_count: 0,
        };

        assert_eq!(progress.percent_complete(), None);
    }

    // ---------------------------------------------------------------------------------------
    // GRIB framing check and selective downloads
    // ---------------------------------------------------------------------------------------

    /// A GRIB2 message of `len` bytes: section 0 with its length, filler, `7777`.
    fn grib2(len: usize, fill: u8) -> Vec<u8> {
        assert!(len >= 20);
        let mut m = Vec::with_capacity(len);
        m.extend_from_slice(b"GRIB");
        m.extend_from_slice(&[0, 0, 0, 2]); // reserved, discipline, edition 2
        m.extend_from_slice(&(len as u64).to_be_bytes());
        m.resize(len - 4, fill);
        m.extend_from_slice(b"7777");
        m
    }

    async fn framing(bytes: &[u8]) -> Result<usize> {
        let mut cursor = std::io::Cursor::new(bytes.to_vec());
        validate_grib_framing(&mut cursor, bytes.len() as u64).await
    }

    #[tokio::test]
    async fn framing_accepts_whole_messages_only() {
        let whole = [grib2(100, 1), grib2(20, 2), grib2(333, 3)].concat();
        assert_eq!(framing(&whole).await.unwrap(), 3);

        // GRIB edition 1: a 3-byte length right after the marker
        let mut grib1 = b"GRIB".to_vec();
        grib1.extend_from_slice(&[0, 0, 40, 1]);
        grib1.resize(36, 9);
        grib1.extend_from_slice(b"7777");
        assert_eq!(framing(&grib1).await.unwrap(), 1);

        let err = |r: Result<usize>| format!("{:#}", r.unwrap_err());

        assert!(err(framing(&[]).await).contains("empty"));
        // the last message is cut short (a guessed range that was too small)
        let cut = &whole[..whole.len() - 50];
        assert!(err(framing(cut).await).contains("remain"), "cut");
        // slices followed by the tail of another download
        let mut tail = whole.clone();
        tail.extend_from_slice(&[0xAB; 500]);
        assert!(err(framing(&tail).await).contains("no GRIB marker"));
        let mut few = whole.clone();
        few.extend_from_slice(b"xyz");
        assert!(err(framing(&few).await).contains("stray bytes"));
        // a range that starts inside a message
        assert!(err(framing(&whole[10..]).await).contains("no GRIB marker"));
        // the length is right but the message does not end where it says
        let mut no_end = grib2(64, 5);
        let n = no_end.len();
        no_end[n - 1] = b'8';
        assert!(err(framing(&no_end).await).contains("7777"));
        // a zero or absurd length must be an error, not an endless loop
        let mut zero = grib2(64, 5);
        zero[8..16].copy_from_slice(&0u64.to_be_bytes());
        assert!(err(framing(&zero).await).contains("remain"));
        let mut huge = grib2(64, 5);
        huge[8..16].copy_from_slice(&u64::MAX.to_be_bytes());
        assert!(err(framing(&huge).await).contains("remain"));
        // an edition nobody publishes
        let mut odd = grib2(64, 5);
        odd[7] = 3;
        assert!(err(framing(&odd).await).contains("edition 3"));
    }

    /// The upstream file and its index: four messages TMP, UGRD, VGRD, APCP, all at `surface`.
    struct Upstream {
        messages: Vec<Vec<u8>>,
    }

    impl Upstream {
        fn new() -> Self {
            Self {
                messages: vec![grib2(100, 1), grib2(200, 2), grib2(150, 3), grib2(120, 4)],
            }
        }

        fn file(&self) -> Vec<u8> {
            self.messages.concat()
        }

        /// The index, with every offset moved by `shift` bytes (0: correct).
        fn index(&self, shift: u64) -> String {
            let mut offset = 0u64;
            let mut out = String::new();
            for (i, (name, message)) in ["TMP", "UGRD", "VGRD", "APCP"]
                .iter()
                .zip(&self.messages)
                .enumerate()
            {
                let at = if i == 0 { 0 } else { offset + shift };
                out.push_str(&format!(
                    "{}:{}:d=2026122600:{}:surface:6 hour fcst:\n",
                    i + 1,
                    at,
                    name
                ));
                offset += message.len() as u64;
            }
            out
        }
    }

    /// Answer a GET like S3 does: the requested range (clamped to the file), or everything.
    /// `drop_tail` bytes are withheld from each ranged answer (a cut transfer).
    fn serve(
        file: Vec<u8>,
        drop_tail: usize,
    ) -> impl Fn(&wiremock::Request) -> wiremock::ResponseTemplate + Send + Sync + 'static {
        move |request: &wiremock::Request| {
            let range = request
                .headers
                .get("range")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.strip_prefix("bytes="))
                .and_then(|v| v.split_once('-'));
            let Some((start, end)) = range else {
                return wiremock::ResponseTemplate::new(200).set_body_bytes(file.clone());
            };
            let start: usize = start.parse().unwrap();
            let end: usize = end
                .parse::<usize>()
                .map_or(file.len() - 1, |e| e.min(file.len() - 1));
            if start >= file.len() {
                return wiremock::ResponseTemplate::new(416);
            }
            let slice = &file[start..=end];
            let slice = &slice[..slice.len() - drop_tail.min(slice.len())];
            wiremock::ResponseTemplate::new(206).set_body_bytes(slice.to_vec())
        }
    }

    struct Rig {
        server: wiremock::MockServer,
        manager: DownloadManager,
        state: DownloadState,
        dir: tempfile::TempDir,
    }

    impl Rig {
        /// `index`: the body of `/f.grib2.idx`. `size_known`: whether HEAD reports the length.
        async fn new(file: Vec<u8>, index: String, size_known: bool, drop_tail: usize) -> Self {
            use wiremock::matchers::{method, path};
            use wiremock::{Mock, ResponseTemplate};

            let server = wiremock::MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/f.grib2.idx"))
                .respond_with(ResponseTemplate::new(200).set_body_string(index))
                .mount(&server)
                .await;
            let head = if size_known {
                ResponseTemplate::new(200).set_body_bytes(file.clone())
            } else {
                ResponseTemplate::new(403)
            };
            Mock::given(method("HEAD"))
                .and(path("/f.grib2"))
                .respond_with(head)
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path("/f.grib2"))
                .respond_with(serve(file, drop_tail))
                .mount(&server)
                .await;

            let dir = tempfile::tempdir().unwrap();
            let manager = DownloadManager::new(DownloadConfig {
                temp_dir: dir.path().join("tmp"),
                output_dir: dir.path().join("out"),
                max_retries: 0,
                ..Default::default()
            })
            .unwrap();
            Self {
                server,
                manager,
                state: DownloadState::open_memory().await.unwrap(),
                dir,
            }
        }

        fn url(&self) -> String {
            format!("{}/f.grib2", self.server.uri())
        }

        async fn selective(&self, parameters: &[&str]) -> SelectiveDownloadResult {
            let filters: Vec<ParamFilter> = parameters
                .iter()
                .map(|p| ParamFilter::new(*p, "surface"))
                .collect();
            self.manager
                .download_selective(&self.url(), "f.grib2", ".idx", &filters, &self.state)
                .await
                .unwrap()
        }

        fn out(&self) -> PathBuf {
            self.dir.path().join("out/f.grib2")
        }

        /// The `Range` headers the server was sent, in order.
        async fn ranges_asked(&self) -> Vec<String> {
            self.server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .filter_map(|r| r.headers.get("range")?.to_str().ok().map(String::from))
                .collect()
        }

        fn leftovers(&self) -> Vec<String> {
            std::fs::read_dir(self.dir.path().join("tmp"))
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect()
        }
    }

    #[tokio::test]
    async fn a_selective_download_keeps_exactly_the_messages_asked_for() {
        let upstream = Upstream::new();
        let rig = Rig::new(upstream.file(), upstream.index(0), true, 0).await;

        let result = rig.selective(&["UGRD", "APCP"]).await;

        assert!(
            matches!(result, SelectiveDownloadResult::Success(_)),
            "{result:?}"
        );
        let expected = [upstream.messages[1].clone(), upstream.messages[3].clone()].concat();
        assert_eq!(std::fs::read(rig.out()).unwrap(), expected);
        assert!(rig.leftovers().is_empty(), "{:?}", rig.leftovers());
        // the file size was known, so the last message's range is exact
        assert_eq!(rig.ranges_asked().await, ["bytes=100-299", "bytes=450-569"]);
    }

    /// Without a HEAD answer the last message's end is a 10 MB guess; the server answers up to
    /// the end of the file, and the framing check confirms that this was one whole message.
    #[tokio::test]
    async fn the_last_message_is_accepted_without_a_known_file_size_if_it_is_whole() {
        let upstream = Upstream::new();
        let rig = Rig::new(upstream.file(), upstream.index(0), false, 0).await;

        let result = rig.selective(&["TMP", "APCP"]).await;

        assert!(
            matches!(result, SelectiveDownloadResult::Success(_)),
            "{result:?}"
        );
        let expected = [upstream.messages[0].clone(), upstream.messages[3].clone()].concat();
        assert_eq!(std::fs::read(rig.out()).unwrap(), expected);
        // the guess: 10 MB from the last message's start
        assert_eq!(
            rig.ranges_asked().await,
            ["bytes=0-99", "bytes=450-10000450"]
        );
    }

    /// An index that belongs to another version of the file: every range has the expected
    /// length, so only looking at the bytes can tell.
    #[tokio::test]
    async fn slices_that_are_not_whole_messages_fall_back_to_a_full_download() {
        let upstream = Upstream::new();
        let rig = Rig::new(upstream.file(), upstream.index(7), true, 0).await;

        let result = rig.selective(&["UGRD"]).await;

        match result {
            SelectiveDownloadResult::Fallback(reason) => {
                assert!(reason.contains("whole GRIB messages"), "{reason}")
            }
            other => panic!("accepted a misaligned slice: {other:?}"),
        }
        assert!(!rig.out().exists(), "nothing may be handed to the ingester");
        assert!(rig.leftovers().is_empty(), "{:?}", rig.leftovers());
    }

    /// A range answered 10% short used to pass with a warning.
    #[tokio::test]
    async fn a_range_that_comes_back_short_falls_back_to_a_full_download() {
        let upstream = Upstream::new();
        let rig = Rig::new(upstream.file(), upstream.index(0), true, 20).await;

        let result = rig.selective(&["UGRD"]).await;

        match result {
            SelectiveDownloadResult::Fallback(reason) => {
                assert!(reason.contains("expected 200 bytes, got 180"), "{reason}")
            }
            other => panic!("accepted a short range: {other:?}"),
        }
        assert!(!rig.out().exists());
    }

    /// The process was killed during a selective download; the next attempt goes the full
    /// route. It must fetch the whole file, not append "the rest" to the leftover slices.
    #[tokio::test]
    async fn a_full_download_does_not_resume_onto_leftover_selective_slices() {
        let upstream = Upstream::new();
        let rig = Rig::new(upstream.file(), upstream.index(0), true, 0).await;
        let tmp = rig.dir.path().join("tmp");
        std::fs::create_dir_all(&tmp).unwrap();
        // what a killed selective download of UGRD leaves behind
        std::fs::write(tmp.join("f.grib2.selective.partial"), &upstream.messages[1]).unwrap();

        let path = rig
            .manager
            .download(&rig.url(), "f.grib2", &rig.state, false)
            .await
            .unwrap();

        assert_eq!(std::fs::read(path).unwrap(), upstream.file());
    }
}
