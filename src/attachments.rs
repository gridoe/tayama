//! Discord attachments, copied into the data directory before they are queued.
//!
//! Discord deletes a message's CDN files shortly after the message is deleted,
//! and the managed channel deletes every message. Downloading first means a
//! queued file still plays an hour later, and seeking works because it is a
//! local file by then.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, SystemTime};

use tokio::io::AsyncWriteExt;

/// Discord's own upload limit is 25 MB on most servers; this is a safety net.
const MAX_BYTES: u64 = 50 * 1024 * 1024;
/// Files older than this are swept; the queue never holds one that long.
const MAX_AGE: Duration = Duration::from_secs(6 * 60 * 60);
/// Keep the folder from growing without bound on the Pi's SD card.
const MAX_DIR_BYTES: u64 = 100 * 1024 * 1024;

/// A large upload over a slow phone connection may take longer than a lookup.
static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(120))
        .build()
        .expect("cannot build the attachment HTTP client")
});

fn dir() -> PathBuf {
    let root = std::env::var("TAYAMA_DATA_DIR").unwrap_or_else(|_| "/opt/tayama/data".to_owned());
    PathBuf::from(root).join("attachments")
}

/// Remove files left behind by a previous run: the queue is in memory, so any
/// attachment on disk at startup belongs to a track nobody can play any more.
pub fn clean_on_start() {
    let dir = dir();
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    for entry in entries.flatten() {
        let _ = std::fs::remove_file(entry.path());
    }
}

/// Download one attachment and return the local path.
///
/// The body is streamed to a `.part` file in small chunks: a large upload must
/// not sit in memory on the Pi, and a failed transfer must not leave a
/// half-written file behind for the queue to pick up.
pub async fn download(id: u64, url: &str, filename: &str) -> Result<PathBuf, String> {
    let dir = dir();
    std::fs::create_dir_all(&dir)
        .map_err(|err| crate::actions::failure("create the attachment directory", err))?;
    sweep(&dir);

    let mut response = CLIENT
        .get(url)
        .send()
        .await
        .map_err(|err| crate::actions::failure("download the file", err))?;
    if !response.status().is_success() {
        return Err(format!(
            "Discord refused the file (HTTP {}).",
            response.status()
        ));
    }
    if response
        .content_length()
        .is_some_and(|length| length > MAX_BYTES)
    {
        return Err("That file is too large to play.".to_owned());
    }

    let name = safe_name(filename);
    let part = dir.join(format!("{id}-{name}.part"));
    let path = dir.join(format!("{id}-{name}"));
    let mut file = tokio::fs::File::create(&part)
        .await
        .map_err(|err| crate::actions::failure("save the file", err))?;
    let mut written = 0_u64;
    loop {
        let chunk = match response.chunk().await {
            Ok(chunk) => chunk,
            Err(err) => {
                drop(file);
                let _ = tokio::fs::remove_file(&part).await;
                return Err(crate::actions::failure("read the file", err));
            }
        };
        let Some(chunk) = chunk else { break };
        written += chunk.len() as u64;
        if written > MAX_BYTES {
            drop(file);
            let _ = tokio::fs::remove_file(&part).await;
            return Err("That file is too large to play.".to_owned());
        }
        if let Err(err) = file.write_all(&chunk).await {
            drop(file);
            let _ = tokio::fs::remove_file(&part).await;
            return Err(crate::actions::failure("save the file", err));
        }
    }
    if let Err(err) = file.flush().await {
        drop(file);
        let _ = tokio::fs::remove_file(&part).await;
        return Err(crate::actions::failure("save the file", err));
    }
    drop(file);

    if written == 0 {
        let _ = tokio::fs::remove_file(&part).await;
        return Err("That file was empty.".to_owned());
    }
    if let Err(err) = tokio::fs::rename(&part, &path).await {
        let _ = tokio::fs::remove_file(&part).await;
        return Err(crate::actions::failure("save the file", err));
    }
    Ok(path)
}

/// Keep the name readable but never let it escape the folder.
fn safe_name(filename: &str) -> String {
    let name: String = filename
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_') {
                character
            } else {
                '_'
            }
        })
        .collect();
    let name = name.trim_matches('.');
    if name.is_empty() {
        "audio".to_owned()
    } else {
        name.to_owned()
    }
}

fn sweep(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let now = SystemTime::now();
    let mut files: Vec<(PathBuf, Option<SystemTime>, u64)> = Vec::new();
    for entry in entries.flatten() {
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if metadata.is_file() {
            files.push((entry.path(), metadata.modified().ok(), metadata.len()));
        }
    }

    files.sort_by_key(|(_, modified, _)| *modified);
    let mut total: u64 = files.iter().map(|(_, _, length)| *length).sum();
    for (path, modified, length) in files {
        let expired = modified
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age > MAX_AGE);
        if expired || total > MAX_DIR_BYTES {
            let _ = std::fs::remove_file(&path);
            total = total.saturating_sub(length);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::safe_name;

    #[test]
    fn names_are_kept_readable_and_safe() {
        assert_eq!(safe_name("song.mp3"), "song.mp3");
        assert_eq!(safe_name("a b.mp3"), "a_b.mp3");
        assert_eq!(safe_name(""), "audio");
        assert_eq!(safe_name("..."), "audio");
        let traversal = safe_name("../../etc/passwd");
        assert!(!traversal.contains('/'));
        assert!(!traversal.starts_with('.'));
    }
}
