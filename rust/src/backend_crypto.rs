//! RAM-only, read-only SQLCipher page handling for the KakaoTalk v2 backend.
//!
//! The implementation accepts only a caller-supplied 32-byte key, validates
//! the decrypted SQLite header, applies the last committed WAL transaction,
//! and hands SQLite a read-only in-memory database. It never writes plaintext
//! pages or keys to disk.

use std::fs::File;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, SystemTime};

use aes::Aes256;
use cbc::cipher::{BlockDecryptMut, KeyIvInit, block_padding::NoPadding};
use rusqlite::{Connection, MAIN_DB};
use zeroize::{Zeroize, Zeroizing};

use crate::errors::{Error, Result};

pub const PAGE_SIZE: usize = 4096;
pub const RESERVE_BYTES: usize = 80;
pub const SQLITE_MAGIC: &[u8; 16] = b"SQLite format 3\0";
pub const MAX_DATABASE_BYTES: usize = 256 << 20;
pub const MAX_WAL_BYTES: usize = 64 << 20;
const WAL_MAGIC: [u32; 2] = [0x377f_0682, 0x377f_0683];
const SNAPSHOT_ATTEMPTS: usize = 5;

type Ciphertext = Zeroizing<Vec<u8>>;
type Aes256CbcDecryptor = cbc::Decryptor<Aes256>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalFrame {
    pub page_number: u32,
    pub database_pages: u32,
    pub encrypted_page: Vec<u8>,
}

#[derive(Debug)]
pub struct EncryptedSnapshot {
    pub database: Ciphertext,
    pub wal: Ciphertext,
}

impl EncryptedSnapshot {
    pub fn wipe(&mut self) {
        self.database.zeroize();
        self.wal.zeroize();
    }
}

fn format_error(message: &'static str) -> Error {
    Error::new("backend_format_invalid", message)
}

fn aes_cbc_decrypt(key: &[u8], iv: &[u8], data: &[u8]) -> Result<Ciphertext> {
    if key.len() != 32 || iv.len() != 16 || data.is_empty() || !data.len().is_multiple_of(16) {
        return Err(format_error("encrypted page has invalid dimensions"));
    }
    let mut output = Zeroizing::new(data.to_vec());
    let decrypted = Aes256CbcDecryptor::new_from_slices(key, iv)
        .map_err(|_| format_error("encrypted page could not be opened"))?
        .decrypt_padded_mut::<NoPadding>(&mut output)
        .map_err(|_| format_error("encrypted page could not be opened"))?;
    if decrypted.len() != data.len() {
        return Err(format_error("encrypted page has invalid dimensions"));
    }
    Ok(output)
}

pub fn sqlite_header_oracle(first_page: &[u8], key: &[u8]) -> bool {
    if first_page.len() < PAGE_SIZE || key.len() != 32 {
        return false;
    }
    let usable = PAGE_SIZE - RESERVE_BYTES;
    let Some(iv) = first_page.get(usable..usable + 16) else {
        return false;
    };
    let Some(encrypted) = first_page.get(16..usable) else {
        return false;
    };
    let Ok(tail) = aes_cbc_decrypt(key, iv, &encrypted[..96]) else {
        return false;
    };
    let page_size = u16::from_be_bytes([tail[0], tail[1]]) as usize;
    let schema_format = u32::from_be_bytes(tail[28..32].try_into().unwrap());
    page_size == PAGE_SIZE
        && matches!(tail[2], 1 | 2)
        && matches!(tail[3], 1 | 2)
        && tail[4] as usize == RESERVE_BYTES
        && schema_format <= 4
}

pub fn decrypt_database_page(
    encrypted_page: &[u8],
    key: &[u8],
    page_number: u32,
) -> Result<Ciphertext> {
    if encrypted_page.len() != PAGE_SIZE || page_number == 0 {
        return Err(format_error("invalid encrypted database page"));
    }
    let usable = PAGE_SIZE - RESERVE_BYTES;
    let iv = &encrypted_page[usable..usable + 16];
    let start = if page_number == 1 { 16 } else { 0 };
    let decrypted = aes_cbc_decrypt(key, iv, &encrypted_page[start..usable])?;
    let mut page = Zeroizing::new(Vec::with_capacity(PAGE_SIZE));
    if page_number == 1 {
        page.extend_from_slice(SQLITE_MAGIC);
    }
    page.extend_from_slice(&decrypted);
    page.resize(PAGE_SIZE, 0);
    Ok(page)
}

pub fn decrypt_wal_page(encrypted_page: &[u8], key: &[u8], page_number: u32) -> Result<Ciphertext> {
    if encrypted_page.len() != PAGE_SIZE || page_number == 0 {
        return Err(format_error("invalid encrypted WAL page"));
    }
    let usable = PAGE_SIZE - RESERVE_BYTES;
    let iv = &encrypted_page[usable..usable + 16];
    if page_number != 1 {
        let decrypted = aes_cbc_decrypt(key, iv, &encrypted_page[..usable])?;
        let mut page = Zeroizing::new(Vec::with_capacity(PAGE_SIZE));
        page.extend_from_slice(&decrypted);
        page.resize(PAGE_SIZE, 0);
        return Ok(page);
    }

    let full = aes_cbc_decrypt(key, iv, &encrypted_page[..usable])?;
    if full.starts_with(SQLITE_MAGIC) {
        let mut page = Zeroizing::new(Vec::with_capacity(PAGE_SIZE));
        page.extend_from_slice(&full);
        page.resize(PAGE_SIZE, 0);
        return Ok(page);
    }
    let legacy = aes_cbc_decrypt(key, iv, &encrypted_page[16..usable])?;
    let mut page = Zeroizing::new(Vec::with_capacity(PAGE_SIZE));
    page.extend_from_slice(SQLITE_MAGIC);
    page.extend_from_slice(&legacy);
    page.resize(PAGE_SIZE, 0);
    Ok(page)
}

fn wal_checksum(data: &[u8], little_endian: bool, mut checksum: (u32, u32)) -> Result<(u32, u32)> {
    if !data.len().is_multiple_of(8) {
        return Err(format_error("WAL checksum input is not 8-byte aligned"));
    }
    for words in data.as_chunks::<8>().0 {
        let first = if little_endian {
            u32::from_le_bytes(words[..4].try_into().unwrap())
        } else {
            u32::from_be_bytes(words[..4].try_into().unwrap())
        };
        let second = if little_endian {
            u32::from_le_bytes(words[4..].try_into().unwrap())
        } else {
            u32::from_be_bytes(words[4..].try_into().unwrap())
        };
        checksum.0 = checksum.0.wrapping_add(first).wrapping_add(checksum.1);
        checksum.1 = checksum.1.wrapping_add(second).wrapping_add(checksum.0);
    }
    Ok(checksum)
}

fn read_u32_be(data: &[u8]) -> u32 {
    u32::from_be_bytes(data.try_into().unwrap())
}

pub fn parse_committed_wal(wal: &[u8]) -> Result<(Vec<WalFrame>, Option<u32>)> {
    if wal.is_empty() {
        return Ok((Vec::new(), None));
    }
    if wal.len() < 32 {
        return Err(format_error("truncated WAL header"));
    }
    if !WAL_MAGIC.contains(&read_u32_be(&wal[..4])) {
        return Err(format_error("unsupported WAL magic"));
    }
    let mut page_size = read_u32_be(&wal[8..12]);
    if page_size == 1 {
        page_size = 65_536;
    }
    if page_size as usize != PAGE_SIZE {
        return Err(format_error("unexpected WAL page size"));
    }
    let frame_size = 24 + PAGE_SIZE;
    let complete_end = 32 + ((wal.len() - 32) / frame_size) * frame_size;
    let stored_header_checksum = (read_u32_be(&wal[24..28]), read_u32_be(&wal[28..32]));
    let little_endian = [true, false]
        .into_iter()
        .find(|&little| {
            wal_checksum(&wal[..24], little, (0, 0)).ok() == Some(stored_header_checksum)
        })
        .ok_or_else(|| format_error("WAL header checksum mismatch"))?;
    let salt = &wal[16..24];
    let mut checksum = stored_header_checksum;
    let mut frames = Vec::new();
    let mut last_commit_index = None;
    let mut committed_database_pages = None;
    for offset in (32..complete_end).step_by(frame_size) {
        let header = &wal[offset..offset + 24];
        let encrypted_page = &wal[offset + 24..offset + frame_size];
        if &header[8..16] != salt {
            break;
        }
        let expected = (read_u32_be(&header[16..20]), read_u32_be(&header[20..24]));
        checksum = wal_checksum(&header[..8], little_endian, checksum)?;
        checksum = wal_checksum(encrypted_page, little_endian, checksum)?;
        if checksum != expected {
            break;
        }
        let page_number = read_u32_be(&header[..4]);
        let database_pages = read_u32_be(&header[4..8]);
        if page_number == 0 {
            break;
        }
        frames.push(WalFrame {
            page_number,
            database_pages,
            encrypted_page: encrypted_page.to_vec(),
        });
        if database_pages != 0 {
            last_commit_index = Some(frames.len() - 1);
            committed_database_pages = Some(database_pages);
        }
    }
    let Some(last_commit_index) = last_commit_index else {
        return Ok((Vec::new(), None));
    };
    frames.truncate(last_commit_index + 1);
    Ok((frames, committed_database_pages))
}

pub fn decrypt_snapshot(database: &[u8], wal: &[u8], key: &[u8]) -> Result<Ciphertext> {
    if database.is_empty()
        || !database.len().is_multiple_of(PAGE_SIZE)
        || database.len() > MAX_DATABASE_BYTES
    {
        return Err(format_error("database size is out of bounds"));
    }
    if key.len() != 32 || !sqlite_header_oracle(&database[..PAGE_SIZE], key) {
        return Err(format_error("database key oracle failed"));
    }
    let mut plain = Zeroizing::new(Vec::with_capacity(database.len()));
    for (index, encrypted_page) in database.as_chunks::<PAGE_SIZE>().0.iter().enumerate() {
        let page = decrypt_database_page(encrypted_page, key, (index + 1) as u32)?;
        plain.extend_from_slice(&page);
    }
    let (frames, committed_database_pages) = parse_committed_wal(wal)?;
    for frame in frames {
        let end = frame.page_number as usize * PAGE_SIZE;
        if end > MAX_DATABASE_BYTES {
            return Err(format_error("WAL database size is out of bounds"));
        }
        let page = decrypt_wal_page(&frame.encrypted_page, key, frame.page_number)?;
        if end > plain.len() {
            plain.resize(end, 0);
        }
        plain[end - PAGE_SIZE..end].copy_from_slice(&page);
    }
    if let Some(database_pages) = committed_database_pages {
        let final_size = database_pages as usize * PAGE_SIZE;
        if final_size == 0 || final_size > MAX_DATABASE_BYTES {
            return Err(format_error("committed WAL database size is out of bounds"));
        }
        if final_size < plain.len() {
            plain[final_size..].zeroize();
            plain.truncate(final_size);
        } else {
            plain.resize(final_size, 0);
        }
        plain[28..32].copy_from_slice(&database_pages.to_be_bytes());
    }
    plain[18] = 1;
    plain[19] = 1;
    Ok(plain)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileSignature {
    present: bool,
    length: u64,
    modified: Option<SystemTime>,
}

fn signature(path: &Path) -> Result<FileSignature> {
    match std::fs::metadata(path) {
        Ok(metadata) => Ok(FileSignature {
            present: true,
            length: metadata.len(),
            modified: metadata.modified().ok(),
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(FileSignature {
            present: false,
            length: 0,
            modified: None,
        }),
        Err(error) => Err(error.into()),
    }
}

fn read_into_mutable(path: &Path, expected_size: usize) -> Result<Ciphertext> {
    let mut buffer = Zeroizing::new(vec![0; expected_size]);
    if expected_size == 0 {
        return Ok(buffer);
    }
    let mut file = File::open(path)?;
    file.read_exact(&mut buffer)
        .map_err(|_| format_error("short encrypted snapshot read"))?;
    Ok(buffer)
}

pub fn read_stable_snapshot(path: &Path) -> Result<EncryptedSnapshot> {
    let file_name = path
        .file_name()
        .ok_or_else(|| format_error("database path is invalid"))?;
    let wal_path: PathBuf = path.with_file_name(format!("{}-wal", file_name.to_string_lossy()));
    for attempt in 0..SNAPSHOT_ATTEMPTS {
        let before_database = signature(path)?;
        let before_wal = signature(&wal_path)?;
        if !before_database.present
            || before_database.length == 0
            || before_database.length > MAX_DATABASE_BYTES as u64
            || !(before_database.length as usize).is_multiple_of(PAGE_SIZE)
        {
            return Err(format_error("database size is out of bounds"));
        }
        if before_wal.length > MAX_WAL_BYTES as u64 {
            return Err(format_error("WAL size is out of bounds"));
        }
        let database = read_into_mutable(path, before_database.length as usize)?;
        let wal = if before_wal.present {
            read_into_mutable(&wal_path, before_wal.length as usize)?
        } else {
            Zeroizing::new(Vec::new())
        };
        if before_database == signature(path)? && before_wal == signature(&wal_path)? {
            return Ok(EncryptedSnapshot { database, wal });
        }
        if attempt + 1 < SNAPSHOT_ATTEMPTS {
            thread::sleep(Duration::from_millis(50));
        }
    }
    Err(format_error("encrypted snapshot did not stabilize"))
}

pub fn deserialize_read_only(plain: &mut [u8]) -> Result<Connection> {
    let mut connection = match Connection::open_in_memory() {
        Ok(connection) => connection,
        Err(error) => {
            plain.zeroize();
            return Err(Error::from(error));
        }
    };
    let plain_len = plain.len();
    let result = connection
        .deserialize_read_exact(MAIN_DB, Cursor::new(&mut *plain), plain_len, true)
        .and_then(|()| connection.pragma_update(None, "query_only", "ON"))
        .and_then(|()| {
            let check: String =
                connection.query_row("PRAGMA quick_check(1)", [], |row| row.get(0))?;
            if check == "ok" {
                Ok(())
            } else {
                Err(rusqlite::Error::InvalidQuery)
            }
        });
    plain.zeroize();
    if let Err(error) = result {
        connection
            .close()
            .map_err(|(_, close_error)| Error::from(close_error))?;
        return Err(match error {
            rusqlite::Error::InvalidQuery => format_error("SQLite quick_check failed"),
            other => Error::from(other),
        });
    }
    Ok(connection)
}

pub fn open_encrypted_snapshot(path: &Path, key: &[u8]) -> Result<Connection> {
    let mut snapshot = read_stable_snapshot(path)?;
    let mut plain = decrypt_snapshot(&snapshot.database, &snapshot.wal, key)?;
    snapshot.wipe();
    deserialize_read_only(&mut plain)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cbc::cipher::{BlockEncryptMut, block_padding::NoPadding};
    use rusqlite::serialize::Data;

    type Aes256CbcEncryptor = cbc::Encryptor<Aes256>;
    const KEY: [u8; 32] = [
        0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24,
        25, 26, 27, 28, 29, 30, 31,
    ];
    const WAL_SALT: [u8; 8] = [0, 1, 2, 3, 4, 5, 6, 7];

    fn encrypt_page(plain: &[u8], page_number: u32, wal: bool) -> Vec<u8> {
        let usable = PAGE_SIZE - RESERVE_BYTES;
        let start = usize::from(!wal && page_number == 1) * 16;
        let iv = [page_number as u8 + 20; 16];
        let mut encrypted = plain[start..usable].to_vec();
        Aes256CbcEncryptor::new_from_slices(&KEY, &iv)
            .unwrap()
            .encrypt_padded_mut::<NoPadding>(&mut encrypted, usable - start)
            .unwrap();
        let mut page = Vec::with_capacity(PAGE_SIZE);
        if start != 0 {
            page.extend(16u8..32u8);
        }
        page.extend_from_slice(&encrypted);
        page.extend_from_slice(&iv);
        page.resize(PAGE_SIZE, 0);
        page
    }

    fn plain_page(page_number: u32, fill: u8) -> Vec<u8> {
        let mut page = vec![fill; PAGE_SIZE];
        if page_number == 1 {
            page[..16].copy_from_slice(SQLITE_MAGIC);
            page[16..18].copy_from_slice(&(PAGE_SIZE as u16).to_be_bytes());
            page[18] = 2;
            page[19] = 2;
            page[20] = RESERVE_BYTES as u8;
            page[21..24].copy_from_slice(&[64, 32, 32]);
            page[28..32].copy_from_slice(&2u32.to_be_bytes());
            page[44..48].copy_from_slice(&4u32.to_be_bytes());
        }
        page[PAGE_SIZE - RESERVE_BYTES..].fill(0);
        page
    }

    fn build_wal(encrypted_page: &[u8], page_number: u32, database_pages: u32) -> Vec<u8> {
        let mut header = vec![0; 32];
        header[..4].copy_from_slice(&0x377f_0682u32.to_be_bytes());
        header[4..8].copy_from_slice(&3_007_000u32.to_be_bytes());
        header[8..12].copy_from_slice(&(PAGE_SIZE as u32).to_be_bytes());
        header[12..16].copy_from_slice(&1u32.to_be_bytes());
        header[16..24].copy_from_slice(&WAL_SALT);
        let checksum = wal_checksum(&header[..24], true, (0, 0)).unwrap();
        header[24..28].copy_from_slice(&checksum.0.to_be_bytes());
        header[28..32].copy_from_slice(&checksum.1.to_be_bytes());

        let mut frame_header = vec![0; 24];
        frame_header[..4].copy_from_slice(&page_number.to_be_bytes());
        frame_header[4..8].copy_from_slice(&database_pages.to_be_bytes());
        frame_header[8..16].copy_from_slice(&WAL_SALT);
        let checksum = wal_checksum(&frame_header[..8], true, checksum).unwrap();
        let checksum = wal_checksum(encrypted_page, true, checksum).unwrap();
        frame_header[16..20].copy_from_slice(&checksum.0.to_be_bytes());
        frame_header[20..24].copy_from_slice(&checksum.1.to_be_bytes());
        header.extend(frame_header);
        header.extend_from_slice(encrypted_page);
        header
    }

    #[test]
    fn database_header_oracle_and_page_decryption_match_sqlcipher_layout() {
        let first = encrypt_page(&plain_page(1, 0), 1, false);
        let second = encrypt_page(&plain_page(2, 7), 2, false);
        assert!(sqlite_header_oracle(&first, &KEY));
        assert!(!sqlite_header_oracle(&first, &[0; 31]));
        let plain = decrypt_snapshot(&[first, second].concat(), &[], &KEY).unwrap();
        assert_eq!(&plain[..16], SQLITE_MAGIC);
        assert_eq!(&plain[18..20], &[1, 1]);
        assert!(
            plain[PAGE_SIZE..PAGE_SIZE * 2 - RESERVE_BYTES]
                .iter()
                .all(|&byte| byte == 7)
        );
    }

    #[test]
    fn committed_wal_frame_is_validated_decrypted_and_applied() {
        let first = encrypt_page(&plain_page(1, 0), 1, false);
        let second = encrypt_page(&plain_page(2, 3), 2, false);
        let replacement = plain_page(2, 9);
        let encrypted = encrypt_page(&replacement, 2, true);
        let wal = build_wal(&encrypted, 2, 2);
        let (frames, database_pages) = parse_committed_wal(&wal).unwrap();
        let plain = decrypt_snapshot(&[first, second].concat(), &wal, &KEY).unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(database_pages, Some(2));
        assert_eq!(&plain[PAGE_SIZE..PAGE_SIZE * 2], replacement.as_slice());
        assert_eq!(u32::from_be_bytes(plain[28..32].try_into().unwrap()), 2);
    }

    #[test]
    fn legacy_wal_page_one_restores_sqlite_header_after_database_salt() {
        let original = plain_page(1, 0);
        let encrypted = encrypt_page(&original, 1, false);

        let decrypted = decrypt_wal_page(&encrypted, &KEY, 1).unwrap();

        assert_eq!(&decrypted[..16], SQLITE_MAGIC);
        assert_eq!(
            &decrypted[16..PAGE_SIZE - RESERVE_BYTES],
            &original[16..PAGE_SIZE - RESERVE_BYTES]
        );
        assert!(
            decrypted[PAGE_SIZE - RESERVE_BYTES..]
                .iter()
                .all(|&byte| byte == 0)
        );
    }

    #[test]
    fn bad_wal_frame_ends_the_valid_chain_without_applying_it() {
        let encrypted = encrypt_page(&plain_page(2, 9), 2, true);
        let mut wal = build_wal(&encrypted, 2, 2);
        *wal.last_mut().unwrap() ^= 1;
        assert_eq!(parse_committed_wal(&wal).unwrap(), (Vec::new(), None));
    }

    #[test]
    fn sqlite_database_is_deserialized_read_only_and_input_is_wiped() {
        let mut source = Connection::open_in_memory().unwrap();
        source
            .execute_batch("CREATE TABLE test(value TEXT); INSERT INTO test VALUES ('ok');")
            .unwrap();
        let mut plain = match source.serialize(MAIN_DB).unwrap() {
            Data::Owned(data) => data.to_vec(),
            Data::Shared(data) => data.to_vec(),
        };
        let connection = deserialize_read_only(&mut plain).unwrap();
        assert!(plain.iter().all(|&byte| byte == 0));
        let value: String = connection
            .query_row("SELECT value FROM test", [], |row| row.get(0))
            .unwrap();
        assert_eq!(value, "ok");
        assert!(
            connection
                .execute("INSERT INTO test VALUES ('no')", [])
                .is_err()
        );
    }

    #[test]
    fn stable_snapshot_reads_the_database_and_optional_wal_into_wipeable_buffers() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("chat.edb");
        std::fs::write(&database, vec![b'a'; PAGE_SIZE]).unwrap();
        std::fs::write(directory.path().join("chat.edb-wal"), vec![b'b'; 32]).unwrap();
        let mut snapshot = read_stable_snapshot(&database).unwrap();
        assert_eq!(snapshot.database.len(), PAGE_SIZE);
        assert_eq!(snapshot.wal.len(), 32);
        snapshot.wipe();
        assert!(snapshot.database.iter().all(|&byte| byte == 0));
        assert!(snapshot.wal.iter().all(|&byte| byte == 0));
    }
}
