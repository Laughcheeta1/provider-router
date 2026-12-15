//! Store temporary attachments under the local Router profile.

use crate::application::{
    contracts::{Attachment, Content, Image, Message, Part},
    failure::{Failure, Outcome},
    files::{
        FileList, FileListQuery, FileObject, FileOrder, MAX_EXPIRY_SECONDS, MAX_REQUEST_FILE_BYTES,
        MAX_UPLOAD_FILE_BYTES, MIN_EXPIRY_SECONDS, Purpose, body_too_large, file_key_required,
        file_not_found, file_too_large, file_uuid, input_file_too_large,
    },
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::{self, BufRead, BufReader, Read, Seek, Write},
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[derive(Clone)]
pub(super) struct FileStore(PathBuf);

#[derive(Deserialize, Serialize)]
struct StoredFile {
    owner: Uuid,
    filename: String,
    bytes: usize,
    created_at: u64,
    expires_at: Option<u64>,
    #[serde(default)]
    purpose: Purpose,
}

impl FileStore {
    pub(super) fn remove_uploads(profile: &Path, owner: Option<Uuid>) -> io::Result<usize> {
        let directory = profile.join("files");
        let entries = match fs::symlink_metadata(&directory) {
            Ok(metadata) if metadata.is_dir() => fs::read_dir(directory)?,
            Ok(_) => return Ok(0),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(error) => return Err(error),
        };
        let mut removed = 0;
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            if path
                .extension()
                .is_none_or(|extension| extension != "upload")
                || !Uuid::parse_str(stem)
                    .is_ok_and(|id| id.get_version_num() == 7 && id.to_string() == stem)
                || !entry.file_type()?.is_file()
            {
                continue;
            }
            let file = match File::open(&path) {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            let file_bytes = file.metadata()?.len();
            let mut reader = BufReader::new(file);
            let Ok(record) = read_metadata(&mut reader) else {
                continue;
            };
            if record.owner.get_version_num() != 7
                || !(1..=MAX_UPLOAD_FILE_BYTES).contains(&record.bytes)
                || reader
                    .stream_position()?
                    .saturating_add(record.bytes as u64)
                    != file_bytes
                || owner.is_some_and(|owner| owner != record.owner)
            {
                continue;
            }
            drop(reader);
            match fs::remove_file(path) {
                Ok(()) => removed += 1,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        Ok(removed)
    }

    pub(super) fn new(profile: &Path, shutdown: CancellationToken) -> Self {
        let store = Self(profile.join("files"));
        let cleanup = store.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(60));
            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    _ = interval.tick() => {
                        let cleanup = cleanup.clone();
                        let _ = tokio::task::spawn_blocking(move || cleanup.sweep(now())).await;
                    }
                }
            }
        });
        store
    }

    pub(super) fn upload(
        &self,
        owner: Uuid,
        filename: String,
        bytes: Vec<u8>,
        purpose: Purpose,
        expires_after_seconds: Option<u64>,
    ) -> Outcome<FileObject> {
        if bytes.is_empty() {
            return Err(Failure::invalid());
        }
        if bytes.len() > purpose.file_limit() {
            return Err(file_too_large());
        }
        validate_upload(&filename, purpose, expires_after_seconds)?;
        let mut dir = fs::DirBuilder::new();
        dir.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            dir.mode(0o700);
        }
        dir.create(&self.0).map_err(|_| storage_unavailable())?;
        let id = Uuid::now_v7();
        let created_at = id.get_timestamp().expect("UUIDv7 timestamp").to_unix().0;
        let record = StoredFile {
            owner,
            filename,
            bytes: bytes.len(),
            created_at,
            expires_at: expires_after_seconds
                .or((purpose == Purpose::Batch).then_some(MAX_EXPIRY_SECONDS))
                .map(|seconds| created_at + seconds),
            purpose,
        };
        let mut temp =
            tempfile::NamedTempFile::new_in(&self.0).map_err(|_| storage_unavailable())?;
        serde_json::to_writer(&mut temp, &record).map_err(|_| storage_unavailable())?;
        temp.write_all(b"\n").map_err(|_| storage_unavailable())?;
        temp.write_all(&bytes).map_err(|_| storage_unavailable())?;
        temp.as_file()
            .sync_all()
            .map_err(|_| storage_unavailable())?;
        temp.persist_noclobber(self.path(id))
            .map_err(|_| storage_unavailable())?;
        Ok(record.into_object(id))
    }

    pub(super) fn list(&self, owner: Uuid, query: FileListQuery) -> Outcome<FileList> {
        let limit = query.limit.unwrap_or(10_000);
        if !(1..=10_000).contains(&limit) {
            return Err(Failure::invalid());
        }
        let cursor = query.after.as_deref().map(file_uuid).transpose()?;
        let ascending = matches!(query.order, Some(FileOrder::Asc));
        let matches_purpose =
            |record: &StoredFile| query.purpose.is_none_or(|p| p == record.purpose);
        if let Some(id) = cursor {
            let (record, _) = self.open_owned(owner, id)?;
            if !matches_purpose(&record) {
                return Err(file_not_found());
            }
        }

        // UUIDv7 names already order uploads by creation time with the ID as tie-breaker.
        // Only read headers until one additional visible file establishes has_more.
        let mut ids = Vec::new();
        match fs::read_dir(&self.0) {
            Ok(entries) => {
                for entry in entries {
                    let name = entry.map_err(file_io)?.file_name();
                    if let Some(stem) = name.to_str().and_then(|name| name.strip_suffix(".upload"))
                        && let Ok(id) = Uuid::parse_str(stem)
                        && id.get_version_num() == 7
                        && id.to_string() == stem
                        && cursor
                            .is_none_or(|after| if ascending { id > after } else { id < after })
                    {
                        ids.push(id);
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(file_io(error)),
        }
        ids.sort_unstable();
        if !ascending {
            ids.reverse();
        }
        let mut data = Vec::new();
        let mut has_more = false;
        for id in ids {
            match self.open_owned(owner, id) {
                Ok((record, _)) if matches_purpose(&record) => {
                    if data.len() == limit {
                        has_more = true;
                        break;
                    }
                    data.push(record.into_object(id));
                }
                Ok(_) => {}
                Err(error) if error.status == 404 => {}
                Err(error) => return Err(error),
            }
        }
        Ok(FileList {
            object: "list",
            first_id: data.first().map(|file| file.id.clone()),
            last_id: data.last().map(|file| file.id.clone()),
            data,
            has_more,
        })
    }

    pub(super) fn retrieve(&self, owner: Uuid, id: Uuid) -> Outcome<FileObject> {
        Ok(self.open_owned(owner, id)?.0.into_object(id))
    }

    pub(super) fn content(&self, owner: Uuid, id: Uuid) -> Outcome<Vec<u8>> {
        let (record, reader) = self.open_owned(owner, id)?;
        read_content(&record, reader)
    }

    pub(super) fn delete(&self, owner: Uuid, id: Uuid) -> Outcome<()> {
        let (_, reader) = self.open_owned(owner, id)?;
        drop(reader);
        fs::remove_file(self.path(id)).map_err(file_io)
    }

    pub(super) fn resolve(
        &self,
        owner: Option<Uuid>,
        mut messages: Vec<Message>,
        pdf_only: bool,
        mut image_budget: usize,
    ) -> Outcome<Vec<Message>> {
        // Charge each occurrence before reading any image body.
        let mut images = Vec::new();
        for part in messages.iter().flat_map(|message| message.content.parts()) {
            let Part::StoredImage { file_id, .. } = part else {
                continue;
            };
            let owner = owner.ok_or_else(file_key_required)?;
            let (record, _) = self.open_owned(owner, file_uuid(file_id)?)?;
            let prefix = match super::documents::extension(&record.filename).as_str() {
                "jpg" | "jpeg" => "data:image/jpeg;base64,",
                "png" => "data:image/png;base64,",
                "gif" => "data:image/gif;base64,",
                "webp" => "data:image/webp;base64,",
                _ => return Err(super::documents::unsupported_file_type()),
            };
            let url_bytes = prefix.len() + record.bytes.div_ceil(3) * 4;
            image_budget = image_budget
                .checked_sub(url_bytes)
                .ok_or_else(body_too_large)?;
            images.push((record.bytes, prefix, url_bytes));
        }

        let mut images = images.into_iter();
        let mut bytes_total = 0;
        for message in &mut messages {
            let Content::Parts(parts) = &mut message.content else {
                continue;
            };
            for part in parts {
                if let Part::StoredImage {
                    file_id,
                    detail,
                    prompt_cache_breakpoint,
                } = part
                {
                    let owner = owner.ok_or_else(file_key_required)?;
                    let (record, reader) = self.open_owned(owner, file_uuid(file_id)?)?;
                    let (bytes, prefix, url_bytes) =
                        images.next().expect("each stored image was checked");
                    if bytes != record.bytes {
                        return Err(storage_unavailable());
                    }
                    let bytes = read_content(&record, reader)?;
                    let mut url = String::with_capacity(url_bytes);
                    url.push_str(prefix);
                    STANDARD.encode_string(bytes, &mut url);
                    *part = Part::ImageUrl {
                        prompt_cache_breakpoint: prompt_cache_breakpoint.take(),
                        image_url: Image {
                            url,
                            detail: detail.take(),
                        },
                    };
                    continue;
                }
                let Part::File { file, .. } = part else {
                    continue;
                };
                let (file_id, detail) = match file {
                    Attachment::Reference { file_id, detail } => (file_id, *detail),
                    Attachment::Inline { filename, .. } if pdf_only => {
                        require_pdf(filename)?;
                        continue;
                    }
                    _ => continue,
                };
                let owner = owner.ok_or_else(file_key_required)?;
                let (record, reader) = self.open_owned(owner, file_uuid(file_id)?)?;
                if pdf_only {
                    require_pdf(&record.filename)?;
                }
                bytes_total += record.bytes;
                if record.bytes >= MAX_REQUEST_FILE_BYTES || bytes_total > MAX_REQUEST_FILE_BYTES {
                    return Err(input_file_too_large());
                }
                let bytes = read_content(&record, reader)?;
                *file = Attachment::Inline {
                    filename: record.filename,
                    file_data: STANDARD.encode(bytes),
                    detail,
                };
            }
        }
        Ok(messages)
    }

    fn path(&self, id: Uuid) -> PathBuf {
        self.0.join(format!("{id}.upload"))
    }

    fn open_owned(&self, owner: Uuid, id: Uuid) -> Outcome<(StoredFile, BufReader<File>)> {
        let mut reader = BufReader::new(File::open(self.path(id)).map_err(file_io)?);
        let record = read_metadata(&mut reader).map_err(file_io)?;
        if record.owner != owner || record.expires_at.is_some_and(|expiry| expiry <= now()) {
            return Err(file_not_found());
        }
        if record.bytes == 0 || record.bytes > MAX_UPLOAD_FILE_BYTES {
            return Err(storage_unavailable());
        }
        Ok((record, reader))
    }

    fn sweep(&self, timestamp: u64) {
        let Ok(entries) = fs::read_dir(&self.0) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path
                .extension()
                .is_some_and(|extension| extension == "upload")
            {
                if let Ok(file) = File::open(&path)
                    && read_metadata(&mut BufReader::new(file)).is_ok_and(|record| {
                        record.expires_at.is_some_and(|expiry| expiry <= timestamp)
                    })
                {
                    let _ = fs::remove_file(path);
                }
            } else if entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with(".tmp"))
                && entry
                    .metadata()
                    .and_then(|info| info.modified())
                    .is_ok_and(|modified| {
                        modified
                            .duration_since(UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_secs()
                            .saturating_add(MIN_EXPIRY_SECONDS)
                            <= timestamp
                    })
            {
                let _ = fs::remove_file(path);
            }
        }
    }
}

impl StoredFile {
    fn into_object(self, id: Uuid) -> FileObject {
        FileObject {
            id: format!("file-{id}"),
            object: "file",
            bytes: self.bytes,
            created_at: self.created_at,
            filename: self.filename,
            purpose: self.purpose,
            expires_at: self.expires_at,
            status: "processed",
        }
    }
}

fn read_content(record: &StoredFile, reader: BufReader<File>) -> Outcome<Vec<u8>> {
    let mut bytes = Vec::with_capacity(record.bytes);
    reader
        .take((record.bytes + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(file_io)?;
    if bytes.len() != record.bytes {
        return Err(storage_unavailable());
    }
    Ok(bytes)
}

fn require_pdf(filename: &str) -> Outcome<()> {
    if super::documents::extension(filename) == "pdf" {
        Ok(())
    } else {
        Err(super::documents::unsupported_file_type())
    }
}

fn validate_upload(
    filename: &str,
    purpose: Purpose,
    expires_after_seconds: Option<u64>,
) -> Outcome<()> {
    if filename.trim().is_empty()
        || expires_after_seconds
            .is_some_and(|seconds| !(MIN_EXPIRY_SECONDS..=MAX_EXPIRY_SECONDS).contains(&seconds))
    {
        return Err(Failure::invalid());
    }
    super::documents::reject_zip(filename)?;
    if matches!(purpose, Purpose::Batch | Purpose::FineTune)
        && !super::documents::extension(filename).eq("jsonl")
    {
        return Err(Failure::bad(
            "invalid_file_format",
            "Upload a JSONL file for this purpose.",
        ));
    }
    Ok(())
}

fn read_metadata(reader: &mut BufReader<File>) -> io::Result<StoredFile> {
    // The file body follows the single-line JSON metadata.
    let mut header = Vec::new();
    reader.read_until(b'\n', &mut header)?;
    if !header.ends_with(b"\n") {
        return Err(io::Error::from(io::ErrorKind::InvalidData));
    }
    serde_json::from_slice(&header).map_err(io::Error::other)
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn file_io(error: io::Error) -> Failure {
    if error.kind() == io::ErrorKind::NotFound {
        file_not_found()
    } else {
        storage_unavailable()
    }
}

fn storage_unavailable() -> Failure {
    Failure::new(
        500,
        "FILE_STORAGE_UNAVAILABLE",
        "Router file storage is unavailable.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::contracts::Role;
    use crate::domain::Model;

    #[test]
    fn file_pages_skip_foreign_and_filtered_uploads_and_validate_the_cursor() -> anyhow::Result<()>
    {
        let profile = tempfile::tempdir()?;
        let files = FileStore(profile.path().join("files"));
        let owner = Uuid::now_v7();
        let upload = |client, purpose| {
            files
                .upload(
                    client,
                    "sample.jsonl".into(),
                    b"{}\n".to_vec(),
                    purpose,
                    None,
                )
                .unwrap()
                .id
        };
        let first = upload(owner, Purpose::UserData);
        let foreign = upload(Uuid::now_v7(), Purpose::UserData);
        let other = upload(owner, Purpose::Batch);
        let last = upload(owner, Purpose::UserData);
        let page = |after, order| {
            files.list(
                owner,
                FileListQuery {
                    after,
                    order,
                    limit: Some(1),
                    purpose: Some(Purpose::UserData),
                },
            )
        };
        let newest = page(None, None).unwrap();
        assert_eq!(newest.first_id.as_ref(), Some(&last));
        assert!(newest.has_more);
        let older = page(newest.last_id, None).unwrap();
        assert_eq!(older.last_id.as_ref(), Some(&first));
        assert!(!older.has_more);
        let ascending = page(Some(first.clone()), Some(FileOrder::Asc)).unwrap();
        assert_eq!(ascending.first_id, Some(last));
        assert!(!ascending.has_more);
        files.delete(owner, file_uuid(&first).unwrap()).unwrap();
        for invalid in [first, foreign, other] {
            assert_eq!(page(Some(invalid), None).err().unwrap().status, 404);
        }
        Ok(())
    }

    #[test]
    fn retained_file_references_keep_their_content_and_expire() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let first = FileStore(dir.path().join("files"));
        let reopened = FileStore(dir.path().join("files"));
        let owner = Uuid::now_v7();
        let foreign = Uuid::now_v7();
        let created = first
            .upload(
                owner,
                "note.txt".to_owned(),
                b"Read this from the retained file.".to_vec(),
                Purpose::UserData,
                Some(3600),
            )
            .unwrap();
        let request = || {
            let mut message = Message::text(Role::User, String::new());
            message.content = Content::Parts(vec![
                Part::Text {
                    text: "What is in it?".into(),
                    prompt_cache_breakpoint: None,
                },
                Part::File {
                    prompt_cache_breakpoint: Some(
                        serde_json::from_str(r#"{"mode":"explicit","ttl":"12h"}"#).unwrap(),
                    ),
                    file: Attachment::Reference {
                        file_id: created.id.clone(),
                        detail: None,
                    },
                },
            ]);
            vec![message]
        };
        for client in [None, Some(foreign)] {
            let error = reopened.resolve(client, request(), false, 0).err().unwrap();
            assert_eq!(error.status, if client.is_some() { 404 } else { 401 });
        }
        let model = Model {
            id: "test-model".into(),
            name: "Test model".into(),
            reasoning_efforts: vec![],
            default_reasoning_effort: None,
            context_window: 128_000,
            tools: false,
            structured_output: false,
            input_modalities: vec!["text".into()],
        };
        let prepare = || {
            let history = (0..6).flat_map(|_| request()).collect();
            let hydrated = reopened.resolve(Some(owner), history, false, 0).unwrap();
            super::super::documents::prepare(hydrated, &model).unwrap()
        };
        let first_result = serde_json::to_value(prepare())?;
        assert_eq!(first_result, serde_json::to_value(prepare())?);
        assert_eq!(first_result.as_array().unwrap().len(), 6);
        assert_eq!(
            first_result[0]["content"][2]["text"],
            "Read this from the retained file."
        );
        assert_eq!(first_result[0]["content"][0]["text"], "What is in it?");
        assert!(
            first_result[0]["content"][1]
                .get("prompt_cache_breakpoint")
                .is_none()
        );
        assert_eq!(
            first_result[0]["content"][2]["prompt_cache_breakpoint"],
            serde_json::json!({"mode":"explicit","ttl":"12h"})
        );
        reopened.sweep(created.expires_at.unwrap());
        assert_eq!(
            reopened
                .resolve(Some(owner), request(), false, 0)
                .err()
                .unwrap()
                .status,
            404
        );
        Ok(())
    }

    #[test]
    fn stored_image_budget_is_checked_before_reading_payloads() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let files = FileStore(directory.path().join("files"));
        let owner = Uuid::now_v7();
        let image = files
            .upload(owner, "image.png".into(), vec![1, 2], Purpose::Vision, None)
            .unwrap();
        let mut message = Message::text(Role::User, String::new());
        message.content = Content::Parts(vec![
            Part::StoredImage {
                file_id: image.id.clone(),
                prompt_cache_breakpoint: Some(serde_json::from_str(r#"{"mode":"explicit"}"#)?),
                detail: Some("low".into()),
            },
            Part::StoredImage {
                file_id: image.id.clone(),
                prompt_cache_breakpoint: None,
                detail: None,
            },
        ]);
        let url = "data:image/png;base64,AQI=";
        let budget = 2 * url.len();
        let accepted = files
            .resolve(Some(owner), vec![message.clone()], false, budget)
            .unwrap();
        let wire = serde_json::to_value(&accepted[0])?;
        assert_eq!(
            wire["content"][0]["image_url"],
            serde_json::json!({"url":url, "detail":"low"})
        );
        assert_eq!(
            wire["content"][0]["prompt_cache_breakpoint"],
            serde_json::json!({"mode":"explicit"})
        );
        assert!(wire["content"][1].get("prompt_cache_breakpoint").is_none());
        assert_eq!(wire["content"][1]["image_url"]["url"], url);

        // An attempt to load the first image body would fail because it is truncated.
        let stored = fs::OpenOptions::new()
            .write(true)
            .open(files.path(file_uuid(&image.id).unwrap()))?;
        stored.set_len(stored.metadata()?.len() - 1)?;
        let rejected = files
            .resolve(Some(owner), vec![message], false, budget - 1)
            .err()
            .unwrap();
        assert_eq!((rejected.status, rejected.code), (413, "request_too_large"));
        Ok(())
    }
}
