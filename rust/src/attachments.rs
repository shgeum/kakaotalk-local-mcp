//! Finds the text in photos and files that were sent to a chosen room.
//!
//! An attachment is downloaded from KakaoTalk's own server into memory only and read by a
//! helper process on this computer. Neither the file nor its text goes anywhere else, and
//! the file is never written to disk.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};

use crate::errors::{Error, Result};
use crate::extract;
use crate::state::{PendingAttachment, StateStore};
use crate::watcher::Stop;

const HOSTS: [&str; 3] = [
    "talk.kakaocdn.net",
    "dn.talk.kakao.com",
    "dn-m.talk.kakao.com",
];
const MAX_BYTES: u64 = 50 * 1024 * 1024;
const LONG_TEXT_MAX_BYTES: u64 = 2 * 1024 * 1024;
const MEDIA_MAX_BYTES: u64 = 256 * 1024 * 1024;
const DOWNLOAD_LIMIT: Duration = Duration::from_secs(90);
/// Recognizing the text of a long scan takes about a second for each page.
const READ_LIMIT: Duration = Duration::from_secs(120);
const IDLE: Duration = Duration::from_secs(3);
/// Minutes to wait after each failed download. After the last one it is given up.
const RETRY_MINUTES: [f64; 5] = [1.0, 5.0, 30.0, 120.0, 720.0];
/// Recognition finds a few stray characters in photos that hold no text.
const MIN_PHOTO_LETTERS: usize = 6;

#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Download {
    /// Worth another try: no connection, or trouble on the server.
    Later,
    /// Expired, too large, or not on KakaoTalk's server.
    Never,
}

/// Reads attachments beside the watcher, so that a slow file does not hold up messages.
pub struct Reader(Arc<Stop>);

impl Reader {
    pub fn start(state_path: PathBuf) -> Self {
        let stop = Arc::new(Stop::default());
        let signal = Arc::clone(&stop);
        std::thread::spawn(move || {
            while !signal.requested() {
                // A locked or missing database is tried again like an empty queue.
                let _ = StateStore::open(&state_path)
                    .and_then(|mut state| read_while_running(&mut state, &signal));
                signal.wait(IDLE);
            }
        });
        Self(stop)
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.0.request();
    }
}

fn read_while_running(state: &mut StateStore, stop: &Stop) -> Result<()> {
    loop {
        read_due(state, stop)?;
        if stop.wait(IDLE) {
            return Ok(());
        }
    }
}

/// Reads every attachment whose time has come.
pub fn read_due(state: &mut StateStore, stop: &Stop) -> Result<()> {
    let program = std::env::current_exe()?;
    while !stop.requested()
        && step(state, now(), &download, &|name, bytes| {
            read_in_helper(&program, name, bytes, stop)
        })?
    {}
    Ok(())
}

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
}

/// Handles one attachment. False when none is due.
fn step(
    state: &mut StateStore,
    now: f64,
    download: &dyn Fn(&str) -> std::result::Result<Vec<u8>, Download>,
    read: &dyn Fn(&str, &[u8]) -> Result<String>,
) -> Result<bool> {
    let Some(attachment) = state.due_attachment(now)? else {
        return Ok(false);
    };
    let name = attachment.name.as_deref().unwrap_or("photo.jpg");
    if !extract::supported(name) {
        state.finish_attachment(&attachment, None)?;
        return Ok(true);
    }
    let mut texts = Vec::new();
    for url in &attachment.urls {
        match download(url) {
            Ok(bytes) => texts.push(read(name, &bytes).ok()),
            Err(Download::Never) => texts.push(None),
            Err(Download::Later) => {
                match RETRY_MINUTES.get(attachment.tries as usize) {
                    Some(minutes) => {
                        state.postpone_attachment(&attachment, now + minutes * 60.0)?;
                    }
                    None => state.finish_attachment(&attachment, unread(&attachment).as_deref())?,
                }
                return Ok(true);
            }
        }
    }
    state.finish_attachment(&attachment, message(&attachment, &texts).as_deref())?;
    Ok(true)
}

/// What to hand over. A file that could not be read says so. A photo without text says nothing.
fn message(attachment: &PendingAttachment, texts: &[Option<String>]) -> Option<String> {
    if let Some(name) = &attachment.name {
        return match texts {
            [Some(text)] if !text.trim().is_empty() => Some(format!("[파일 내용] {name}\n{text}")),
            _ => unread(attachment),
        };
    }
    let parts = texts
        .iter()
        .enumerate()
        .filter_map(|(index, text)| {
            let text = text.as_deref()?.trim();
            let letters = text.chars().filter(|c| c.is_alphanumeric()).count();
            (letters >= MIN_PHOTO_LETTERS).then(|| match texts.len() {
                1 => text.to_owned(),
                _ => format!("({}번째 사진)\n{text}", index + 1),
            })
        })
        .collect::<Vec<_>>();
    (!parts.is_empty()).then(|| format!("[사진 속 글]\n{}", parts.join("\n\n")))
}

fn unread(attachment: &PendingAttachment) -> Option<String> {
    let name = attachment.name.as_ref()?;
    Some(format!(
        "[파일 내용] {name}\n(내용을 읽지 못했습니다. 카카오톡에서 직접 확인해야 합니다)"
    ))
}

/// The address comes with the message, so it could point anywhere.
fn on_kakao_server(url: &str) -> bool {
    url.strip_prefix("https://")
        .and_then(|rest| rest.split_once('/'))
        .is_some_and(|(host, _)| HOSTS.contains(&host))
}

fn long_text_url(reference: &str) -> Result<String> {
    if on_kakao_server(reference) {
        return Ok(reference.to_owned());
    }
    // KakaoTalk stores long text as a path such as /talkm/<room>/<message>/<file>.txt.
    // Bind relative references to the one observed KakaoTalk media host. Restrict every
    // segment so an attachment value cannot escape the host or address another endpoint.
    let Some(path) = reference.strip_prefix("/talkm/") else {
        return Err(Error::new(
            "long_message_reference_unsupported",
            "The cached long-message reference is not a supported KakaoTalk text path",
        ));
    };
    if path.is_empty()
        || path.bytes().any(|byte| b"?#\\%".contains(&byte))
        || path
            .split('/')
            .any(|segment| segment.is_empty() || segment == "." || segment == "..")
        || !path
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"/-_.".contains(&byte))
        || !path.ends_with(".txt")
    {
        return Err(Error::new(
            "long_message_reference_unsupported",
            "The cached long-message reference is not a supported KakaoTalk text path",
        ));
    }
    Ok(format!("https://dn-m.talk.kakao.com{reference}"))
}

/// Fetch one long-message body from a KakaoTalk media URL or stored text path.
pub fn read_long_text(reference: &str) -> Result<String> {
    let url = long_text_url(reference)?;
    let bytes = download_long_text(&url).map_err(|failure| match failure {
        Download::Later => Error::new(
            "long_message_fetch_failed",
            "The KakaoTalk long-message content could not be fetched right now",
        ),
        Download::Never => Error::new(
            "long_message_unavailable",
            "The KakaoTalk server did not provide the text or it exceeded the local size limit",
        ),
    })?;
    String::from_utf8(bytes).map_err(|_| {
        Error::new(
            "long_message_encoding_unsupported",
            "The fetched long-message content is not UTF-8 text",
        )
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadedMedia {
    pub mime_type: String,
    pub byte_size: u64,
    pub sha256: String,
}

fn copy_media_stream(
    reader: &mut impl Read,
    writer: &mut impl Write,
    max_bytes: u64,
) -> Result<(u64, String)> {
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    let mut byte_size = 0u64;
    loop {
        let count = reader.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        byte_size += count as u64;
        if byte_size > max_bytes {
            return Err(Error::new(
                "media_too_large",
                "The attachment exceeds the 256 MiB local download limit",
            ));
        }
        writer.write_all(&buffer[..count])?;
        hasher.update(&buffer[..count]);
    }
    let digest = hasher.finalize();
    Ok((
        byte_size,
        digest.iter().map(|byte| format!("{byte:02x}")).collect(),
    ))
}

/// Stream one allowlisted KakaoTalk media URL to a temporary local file.
pub fn download_media_to_file(url: &str, destination: &Path) -> Result<DownloadedMedia> {
    if !on_kakao_server(url) {
        return Err(Error::new(
            "media_reference_unsupported",
            "The attachment is not hosted on an approved KakaoTalk file server",
        ));
    }
    #[cfg(windows)]
    {
        download_media_windows(url, destination)
    }
    #[cfg(not(windows))]
    {
        let _ = destination;
        Err(Error::new(
            "windows_required",
            "Saving KakaoTalk media requires Windows",
        ))
    }
}

#[cfg(windows)]
fn download_media_windows(url: &str, destination: &Path) -> Result<DownloadedMedia> {
    use ureq::tls::{TlsConfig, TlsProvider};

    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(DOWNLOAD_LIMIT))
        .http_status_as_error(false)
        .max_redirects(0)
        .max_redirects_will_error(false)
        .proxy(None)
        .tls_config(
            TlsConfig::builder()
                .provider(TlsProvider::NativeTls)
                .build(),
        )
        .build()
        .into();
    let response = agent.get(url).call().map_err(|_| {
        Error::new(
            "media_fetch_failed",
            "The KakaoTalk attachment could not be fetched right now",
        )
    })?;
    match response.status().as_u16() {
        200 => {}
        408 | 429 | 500.. => {
            return Err(Error::new(
                "media_fetch_failed",
                "The KakaoTalk attachment could not be fetched right now",
            ));
        }
        _ => {
            return Err(Error::new(
                "media_unavailable",
                "The KakaoTalk attachment is unavailable or its download link expired",
            ));
        }
    }
    if response.body().content_length() > Some(MEDIA_MAX_BYTES) {
        return Err(Error::new(
            "media_too_large",
            "The attachment exceeds the 256 MiB local download limit",
        ));
    }
    let mime_type = response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("application/octet-stream")
        .split(';')
        .next()
        .unwrap_or("application/octet-stream")
        .trim()
        .to_ascii_lowercase();
    let (_, body) = response.into_parts();
    let mut reader = body.into_reader().take(MEDIA_MAX_BYTES + 1);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination)?;
    let result = (|| -> Result<(u64, String)> {
        let copied = copy_media_stream(&mut reader, &mut file, MEDIA_MAX_BYTES)?;
        file.sync_all()?;
        Ok(copied)
    })();
    drop(file);
    if let Err(error) = result {
        let _ = std::fs::remove_file(destination);
        return Err(error);
    }
    let (byte_size, sha256) = result?;
    Ok(DownloadedMedia {
        mime_type,
        byte_size,
        sha256,
    })
}

#[cfg(windows)]
fn download(url: &str) -> std::result::Result<Vec<u8>, Download> {
    download_with_limit(url, MAX_BYTES)
}

#[cfg(windows)]
fn download_long_text(url: &str) -> std::result::Result<Vec<u8>, Download> {
    download_with_limit(url, LONG_TEXT_MAX_BYTES)
}

#[cfg(windows)]
fn download_with_limit(url: &str, max_bytes: u64) -> std::result::Result<Vec<u8>, Download> {
    use ureq::tls::{TlsConfig, TlsProvider};

    if !on_kakao_server(url) {
        return Err(Download::Never);
    }
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(DOWNLOAD_LIMIT))
        .http_status_as_error(false)
        .max_redirects(0)
        .max_redirects_will_error(false)
        .proxy(None)
        .tls_config(
            TlsConfig::builder()
                .provider(TlsProvider::NativeTls)
                .build(),
        )
        .build()
        .into();
    let mut response = agent.get(url).call().map_err(|_| Download::Later)?;
    match response.status().as_u16() {
        200 => {}
        408 | 429 | 500.. => return Err(Download::Later),
        _ => return Err(Download::Never),
    }
    if response.body().content_length() > Some(max_bytes) {
        return Err(Download::Never);
    }
    match response
        .body_mut()
        .with_config()
        .limit(max_bytes)
        .read_to_vec()
    {
        Ok(bytes) => Ok(bytes),
        Err(ureq::Error::BodyExceedsLimit(_)) => Err(Download::Never),
        Err(_) => Err(Download::Later),
    }
}

#[cfg(not(windows))]
fn download(_: &str) -> std::result::Result<Vec<u8>, Download> {
    let _ = (on_kakao_server, MAX_BYTES, DOWNLOAD_LIMIT);
    Err(Download::Never)
}

#[cfg(not(windows))]
fn download_long_text(_: &str) -> std::result::Result<Vec<u8>, Download> {
    let _ = LONG_TEXT_MAX_BYTES;
    Err(Download::Never)
}

/// Runs `program extract-text <extension>` with the file as its input.
pub fn read_in_helper(program: &Path, name: &str, bytes: &[u8], stop: &Stop) -> Result<String> {
    let failed = |message: &str| Error::new("attachment_unreadable", message);
    let extension = name.rsplit('.').next().unwrap_or_default();
    let mut command = Command::new(program);
    command
        .args(["extract-text", extension])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
        command.creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS);
    }
    let mut child = command.spawn()?;
    let (mut input, mut output) = (
        child.stdin.take().expect("piped"),
        child.stdout.take().expect("piped"),
    );
    std::thread::scope(|scope| {
        // Both ends close when the helper is gone, so neither thread outlives it.
        scope.spawn(move || {
            let _ = input.write_all(bytes);
        });
        let text = scope.spawn(move || {
            let mut text = String::new();
            output.read_to_string(&mut text).map(|_| text)
        });
        let deadline = Instant::now() + READ_LIMIT;
        let finished = loop {
            if let Some(status) = child.try_wait()? {
                break status.success();
            }
            if Instant::now() >= deadline || stop.wait(Duration::from_millis(50)) {
                let _ = child.kill();
                let _ = child.wait();
                break false;
            }
        };
        match text.join() {
            Ok(Ok(text)) if finished => Ok(text),
            _ => Err(failed("The helper could not read the file")),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend_v2::{Attachment, BackendRecord};

    fn queued(name: Option<&str>, urls: &[&str]) -> (tempfile::TempDir, StateStore) {
        let directory = tempfile::tempdir().unwrap();
        let mut state = StateStore::open(&directory.path().join("state.sqlite3")).unwrap();
        let hash = "a".repeat(64);
        state.ensure_backend_cursor("room", &hash, 1).unwrap();
        let record = BackendRecord {
            log_id: 5,
            sender: "other",
            sent_at: 1_700_000_000,
            text: "[파일]".to_owned(),
            is_text: false,
            is_cut: false,
            long_text_ref: None,
            attachment: Some(Attachment {
                kind: crate::backend_v2::AttachmentKind::File,
                name: name.map(str::to_owned),
                count: urls.len(),
                urls: urls.iter().map(|url| (*url).to_owned()).collect(),
            }),
        };
        state
            .commit_backend_batch("room", &hash, 1, 5, &[], &[record])
            .unwrap();
        (directory, state)
    }

    fn texts(state: &StateStore) -> Vec<(i64, String)> {
        state.backend_message_texts().unwrap()
    }

    #[test]
    fn text_from_a_file_follows_its_message() {
        let (_directory, mut state) = queued(Some("견적서.docx"), &["u"]);
        let read = |name: &str, bytes: &[u8]| {
            assert_eq!((name, bytes), ("견적서.docx", b"file".as_slice()));
            Ok("합계 100원".to_owned())
        };
        assert!(step(&mut state, now(), &|_| Ok(b"file".to_vec()), &read).unwrap());
        assert_eq!(
            texts(&state),
            [
                (5, "[파일]".to_owned()),
                (-5, "[파일 내용] 견적서.docx\n합계 100원".to_owned())
            ]
        );
        assert!(!step(&mut state, now(), &|_| unreachable!(), &read).unwrap());
    }

    #[test]
    fn only_photos_with_text_are_handed_over() {
        let (_directory, mut state) = queued(None, &["1", "2", "3"]);
        let read = |_: &str, bytes: &[u8]| {
            Ok(match bytes {
                b"1" => "금요일까지 회신 부탁드립니다",
                b"2" => "- ㅇ",
                _ => "두 번째로 글이 있는 사진",
            }
            .to_owned())
        };
        step(&mut state, now(), &|url| Ok(url.into()), &read).unwrap();
        assert_eq!(
            texts(&state)[1].1,
            "[사진 속 글]\n(1번째 사진)\n금요일까지 회신 부탁드립니다\n\n(3번째 사진)\n두 번째로 글이 있는 사진"
        );

        let (_directory, mut state) = queued(None, &["2"]);
        step(&mut state, now(), &|url| Ok(url.into()), &read).unwrap();
        assert_eq!(texts(&state).len(), 1);
    }

    #[test]
    fn a_failed_download_is_tried_again_and_then_given_up() {
        let (_directory, mut state) = queued(Some("a.pdf"), &["u"]);
        let read = |_: &str, _: &[u8]| -> Result<String> { unreachable!() };
        let mut at = now();
        for minutes in RETRY_MINUTES {
            assert!(step(&mut state, at, &|_| Err(Download::Later), &read).unwrap());
            assert!(!step(&mut state, at, &|_| unreachable!(), &read).unwrap());
            assert_eq!(texts(&state).len(), 1);
            at += minutes * 60.0;
        }
        step(&mut state, at, &|_| Err(Download::Later), &read).unwrap();
        assert!(texts(&state)[1].1.contains("읽지 못했습니다"));
        assert!(!step(&mut state, at * 2.0, &|_| unreachable!(), &read).unwrap());
    }

    #[test]
    fn a_file_that_cannot_be_read_says_so_and_a_design_file_is_not_downloaded() {
        let (_directory, mut state) = queued(Some("a.pdf"), &["u"]);
        let broken = |_: &str, _: &[u8]| Err(Error::new("attachment_unreadable", ""));
        step(&mut state, now(), &|_| Ok(Vec::new()), &broken).unwrap();
        assert!(texts(&state)[1].1.starts_with("[파일 내용] a.pdf\n(내용을"));

        let (_directory, mut state) = queued(Some("시안.psd"), &["u"]);
        assert!(step(&mut state, now(), &|_| unreachable!(), &broken).unwrap());
        assert_eq!(texts(&state).len(), 1);
    }

    #[test]
    fn attachments_of_a_room_that_is_no_longer_chosen_are_forgotten() {
        let (_directory, state) = queued(Some("a.pdf"), &["u"]);
        assert_eq!(state.purge_attachments(&["room".into()], 60).unwrap(), 0);
        assert_eq!(state.purge_attachments(&[], 60).unwrap(), 1);
        assert!(state.due_attachment(now()).unwrap().is_none());
    }

    #[test]
    fn only_kakaotalk_addresses_are_downloaded() {
        assert!(on_kakao_server("https://talk.kakaocdn.net/dna/a/b.jpg?x=1"));
        assert!(on_kakao_server(
            "https://dn-m.talk.kakao.com/talkm/a/b/c.txt"
        ));
        for url in [
            "http://talk.kakaocdn.net/a",
            "https://talk.kakaocdn.net.example.com/a",
            "https://talk.kakaocdn.net@example.com/a",
            "https://talk.kakaocdn.net:8443/a",
            "https://127.0.0.1/a",
            "file:///c:/a",
        ] {
            assert!(!on_kakao_server(url), "{url}");
        }
    }

    #[test]
    fn long_text_paths_are_bound_to_the_kakao_media_host() {
        assert_eq!(
            long_text_url("/talkm/room/message/text.txt").unwrap(),
            "https://dn-m.talk.kakao.com/talkm/room/message/text.txt"
        );
        for path in [
            "//example.com/talkm/file.txt",
            "/talkf/room/message/file.txt",
            "/talkm/../secret.txt",
            "/talkm/room/message/file.txt?redirect=https://example.com",
            "/talkm/room/message\\file.txt",
            "/talkm/room/message/file.pdf",
        ] {
            assert!(long_text_url(path).is_err(), "{path}");
        }
    }

    #[test]
    fn media_stream_is_hashed_and_stops_at_its_size_limit() {
        let mut bytes = Vec::new();
        let (size, digest) =
            copy_media_stream(&mut std::io::Cursor::new(b"photo"), &mut bytes, 5).unwrap();
        assert_eq!(size, 5);
        assert_eq!(bytes, b"photo");
        assert_eq!(
            digest,
            "55c64d0fcd6f9d5f7c828093857e3fdfda68478bb4e9bd24d481ef391c7804e8"
        );
        let error =
            copy_media_stream(&mut std::io::Cursor::new(b"large"), &mut Vec::new(), 4).unwrap_err();
        assert_eq!(error.code(), "media_too_large");
    }
}
