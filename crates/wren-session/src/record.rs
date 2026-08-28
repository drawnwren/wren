use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::Mutex;
use serde::Serialize;
use serde::de::DeserializeOwned;
use thiserror::Error;

use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};

const CHECKSUM_LEN: usize = 32;
const LENGTH_LEN: usize = size_of::<u64>();

#[derive(Debug, Error)]
pub enum DurableRecordError {
    #[error("{store} operation for {path} failed: {source}")]
    Io {
        store: &'static str,
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("{store} record in {path} has an invalid checksum at byte {offset}")]
    Checksum { store: &'static str, path: PathBuf, offset: usize },
    #[error("{store} record in {path} is malformed at byte {offset}: {reason}")]
    Malformed { store: &'static str, path: PathBuf, offset: usize, reason: Box<str> },
    #[error("{store} record serialization failed: {source}")]
    Serialization {
        store: &'static str,
        #[source]
        source: serde_json::Error,
    },
}

#[derive(Debug, Clone)]
pub(crate) struct RecordStore {
    store: &'static str,
    path: PathBuf,
    magic: &'static [u8; 8],
    writer: Arc<Mutex<Option<File>>>,
    buffers: Arc<Mutex<RecordBuffers>>,
}

#[derive(Debug, Default)]
struct RecordBuffers {
    records: Vec<u8>,
    payload: Vec<u8>,
}

impl RecordStore {
    pub(crate) fn new(store: &'static str, path: impl Into<PathBuf>, magic: &'static [u8; 8]) -> Self {
        Self { store, path: path.into(), magic, writer: Arc::new(Mutex::new(None)), buffers: Arc::new(Mutex::new(RecordBuffers::default())) }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn error(&self, source: io::Error) -> DurableRecordError {
        DurableRecordError::Io { store: self.store, path: self.path.clone(), source }
    }

    pub(crate) fn malformed(&self, reason: impl Into<Box<str>>) -> DurableRecordError {
        self.malformed_at(0, reason)
    }

    pub(crate) fn append<T: Serialize>(&self, value: &T) -> Result<(), DurableRecordError> {
        self.append_many(std::slice::from_ref(value))
    }

    pub(crate) fn append_many<T: Serialize>(&self, values: &[T]) -> Result<(), DurableRecordError> {
        if values.is_empty() {
            return Ok(());
        }
        let mut writer = self.writer.lock();
        if writer.is_none() {
            self.create_private_parent()?;
            let mut options = OpenOptions::new();
            options.create(true).append(true).mode(0o600).custom_flags(nix::fcntl::OFlag::O_DSYNC.bits());
            let file = options.open(&self.path).map_err(|error| self.error(error))?;
            file.set_permissions(fs::Permissions::from_mode(0o600)).map_err(|error| self.error(error))?;
            *writer = Some(file);
        }
        let mut buffers = self.buffers.lock();
        let RecordBuffers { records, payload } = &mut *buffers;
        let records = self.encode_many(records, payload, values)?;
        writer.as_mut().ok_or_else(|| self.error(io::Error::other("record writer unavailable")))?.write_all(records).map_err(|error| self.error(error))
    }

    pub(crate) fn replace<T: Serialize>(&self, value: &T) -> Result<(), DurableRecordError> {
        let mut writer = self.writer.lock();
        writer.take();
        self.create_private_parent()?;
        let parent = self.path.parent().filter(|parent| !parent.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
        let mut temporary = tempfile::NamedTempFile::new_in(parent).map_err(|error| self.error(error))?;
        self.write_many(temporary.as_file_mut(), std::slice::from_ref(value))?;
        temporary.as_file().sync_all().map_err(|error| self.error(error))?;
        temporary.persist(&self.path).map_err(|error| self.error(error.error))?;
        File::open(parent).and_then(|directory| directory.sync_all()).map_err(|error| self.error(error))
    }

    fn create_private_parent(&self) -> Result<(), DurableRecordError> {
        let Some(parent) = self.path.parent().filter(|parent| !parent.as_os_str().is_empty()) else {
            return Ok(());
        };
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder.create(parent).map_err(|error| self.error(error))?;
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700)).map_err(|error| self.error(error))
    }

    /// Serializes independently recoverable records into one write. The caller
    /// chooses the durability frontier after this returns.
    pub(crate) fn write_many<T: Serialize>(&self, writer: &mut impl Write, values: &[T]) -> Result<(), DurableRecordError> {
        let mut records = Vec::new();
        let mut payload = Vec::new();
        let records = self.encode_many(&mut records, &mut payload, values)?;
        writer.write_all(records).map_err(|error| self.error(error))
    }

    fn encode_many<'a, T: Serialize>(&self, records: &'a mut Vec<u8>, payload: &mut Vec<u8>, values: &[T]) -> Result<&'a [u8], DurableRecordError> {
        records.clear();
        for value in values {
            payload.clear();
            serde_json::to_writer(&mut *payload, value).map_err(|source| DurableRecordError::Serialization { store: self.store, source })?;
            let length = u64::try_from(payload.len()).map_err(|_| self.malformed("record length exceeds u64"))?;
            records.reserve(self.magic.len() + LENGTH_LEN + CHECKSUM_LEN + payload.len());
            records.extend_from_slice(self.magic);
            records.extend_from_slice(&length.to_le_bytes());
            records.extend_from_slice(blake3::hash(payload).as_bytes());
            records.extend_from_slice(payload);
        }
        Ok(records)
    }

    pub(crate) fn recover<T: DeserializeOwned>(&self) -> Result<Vec<T>, DurableRecordError> {
        let _writer = self.writer.lock();
        let mut bytes = Vec::new();
        match File::open(&self.path) {
            Ok(mut file) => file.read_to_end(&mut bytes).map_err(|error| self.error(error))?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(self.error(error)),
        };
        self.decode(&bytes)
    }

    pub(crate) fn recover_latest<T: DeserializeOwned>(&self) -> Result<Option<T>, DurableRecordError> {
        let _writer = self.writer.lock();
        let mut file = match File::open(&self.path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(self.error(error)),
        };
        let file_len = file.metadata().map_err(|error| self.error(error))?.len();
        let header_len = u64::try_from(self.magic.len() + LENGTH_LEN + CHECKSUM_LEN).map_err(|_| self.malformed("record header length exceeds u64"))?;
        let mut header = [0_u8; 8 + LENGTH_LEN + CHECKSUM_LEN];
        let mut cursor = 0_u64;
        let mut latest = None;
        while file_len.saturating_sub(cursor) >= header_len {
            file.seek(SeekFrom::Start(cursor)).map_err(|error| self.error(error))?;
            file.read_exact(&mut header).map_err(|error| self.error(error))?;
            if header.get(..self.magic.len()) != Some(self.magic) {
                return Err(self.malformed_at(usize::try_from(cursor).unwrap_or(usize::MAX), "bad record magic"));
            }
            let length_start = self.magic.len();
            let length_end = length_start + LENGTH_LEN;
            let length_bytes: [u8; LENGTH_LEN] = header[length_start..length_end]
                .try_into()
                .map_err(|_| self.malformed_at(usize::try_from(cursor).unwrap_or(usize::MAX), "invalid length field"))?;
            let length = u64::from_le_bytes(length_bytes);
            let payload_start = cursor.checked_add(header_len).ok_or_else(|| self.malformed("record offset overflow"))?;
            let payload_end = payload_start.checked_add(length).ok_or_else(|| self.malformed("record length overflow"))?;
            if payload_end > file_len {
                break;
            }
            let mut hasher = blake3::Hasher::new();
            let copied = io::copy(&mut Read::by_ref(&mut file).take(length), &mut hasher).map_err(|error| self.error(error))?;
            if copied != length {
                break;
            }
            if hasher.finalize().as_bytes() != &header[length_end..] {
                return Err(DurableRecordError::Checksum {
                    store: self.store,
                    path: self.path.to_path_buf(),
                    offset: usize::try_from(cursor).unwrap_or(usize::MAX),
                });
            }
            latest = Some((payload_start, length));
            cursor = payload_end;
        }
        let Some((payload_start, length)) = latest else {
            return Ok(None);
        };
        file.seek(SeekFrom::Start(payload_start)).map_err(|error| self.error(error))?;
        serde_json::from_reader(file.take(length)).map(Some).map_err(|source| DurableRecordError::Serialization { store: self.store, source })
    }

    pub(crate) fn reset_writer(&self) {
        self.writer.lock().take();
    }

    pub(crate) fn remove(&self) -> Result<(), DurableRecordError> {
        self.reset_writer();
        match fs::remove_file(&self.path) {
            Ok(()) => {
                let parent = self.path.parent().filter(|parent| !parent.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
                File::open(parent).and_then(|directory| directory.sync_all()).map_err(|error| self.error(error))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(self.error(error)),
        }
    }

    fn decode<T: DeserializeOwned>(&self, bytes: &[u8]) -> Result<Vec<T>, DurableRecordError> {
        let header_len = self.magic.len() + LENGTH_LEN + CHECKSUM_LEN;
        let mut cursor = 0;
        let mut records = Vec::new();
        while bytes.len().saturating_sub(cursor) >= header_len {
            if bytes.get(cursor..cursor + self.magic.len()) != Some(self.magic) {
                return Err(self.malformed_at(cursor, "bad record magic"));
            }
            let length_start = cursor + self.magic.len();
            let length_end = length_start + LENGTH_LEN;
            let length_bytes: [u8; LENGTH_LEN] = bytes[length_start..length_end].try_into().map_err(|_| self.malformed_at(cursor, "invalid length field"))?;
            let length =
                usize::try_from(u64::from_le_bytes(length_bytes)).map_err(|_| self.malformed_at(cursor, "record length does not fit this address space"))?;
            let checksum_start = length_end;
            let payload_start = checksum_start + CHECKSUM_LEN;
            let payload_end = payload_start.checked_add(length).ok_or_else(|| self.malformed_at(cursor, "record length overflow"))?;
            if payload_end > bytes.len() {
                break;
            }
            let payload = &bytes[payload_start..payload_end];
            if blake3::hash(payload).as_bytes() != &bytes[checksum_start..payload_start] {
                return Err(DurableRecordError::Checksum { store: self.store, path: self.path.to_path_buf(), offset: cursor });
            }
            records.push(serde_json::from_slice(payload).map_err(|source| DurableRecordError::Serialization { store: self.store, source })?);
            cursor = payload_end;
        }
        Ok(records)
    }

    fn malformed_at(&self, offset: usize, reason: impl Into<Box<str>>) -> DurableRecordError {
        DurableRecordError::Malformed { store: self.store, path: self.path.clone(), offset, reason: reason.into() }
    }
}
