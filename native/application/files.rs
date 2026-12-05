//! The upload and opaque file reference contracts used by inference.

use super::failure::{Failure, Outcome};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const MAX_UPLOAD_FILE_BYTES: usize = 512_000_000;
pub const MAX_BATCH_FILE_BYTES: usize = 200_000_000;
pub const MAX_REQUEST_FILE_BYTES: usize = 50_000_000;
pub const MAX_IMAGE_REQUEST_BYTES: usize = 512_000_000;
pub const MIN_EXPIRY_SECONDS: u64 = 3600;
pub const MAX_EXPIRY_SECONDS: u64 = 30 * 24 * 3600;
pub const FILE_NOT_FOUND: &str = "FILE_NOT_FOUND";

pub struct Upload {
    pub filename: String,
    pub bytes: Vec<u8>,
    pub purpose: Purpose,
    pub expires_after_seconds: Option<u64>,
}

#[derive(Clone, Copy, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Purpose {
    Assistants,
    Batch,
    #[serde(rename = "fine-tune")]
    FineTune,
    Vision,
    #[default]
    UserData,
    Evals,
}

impl Purpose {
    pub fn file_limit(self) -> usize {
        if self == Self::Batch {
            MAX_BATCH_FILE_BYTES
        } else {
            MAX_UPLOAD_FILE_BYTES
        }
    }
}

#[derive(Serialize)]
pub struct FileObject {
    pub id: String,
    pub object: &'static str,
    pub bytes: usize,
    pub created_at: u64,
    pub filename: String,
    pub purpose: Purpose,
    pub expires_at: Option<u64>,
    pub status: &'static str,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FileOrder {
    Asc,
    Desc,
}

#[derive(Deserialize)]
pub struct FileListQuery {
    pub after: Option<String>,
    pub limit: Option<usize>,
    pub order: Option<FileOrder>,
    pub purpose: Option<Purpose>,
}

#[derive(Serialize)]
pub struct FileList {
    pub object: &'static str,
    pub data: Vec<FileObject>,
    pub first_id: Option<String>,
    pub last_id: Option<String>,
    pub has_more: bool,
}

pub fn file_uuid(id: &str) -> Outcome<Uuid> {
    let id = id.strip_prefix("file-").ok_or_else(file_not_found)?;
    Uuid::parse_str(id)
        .ok()
        .filter(|uuid| uuid.get_version_num() == 7 && uuid.to_string() == id)
        .ok_or_else(file_not_found)
}

pub fn file_not_found() -> Failure {
    Failure::missing(FILE_NOT_FOUND, "No active file was found for this client.")
}

pub fn file_key_required() -> Failure {
    Failure::new(
        401,
        "CLIENT_UNAUTHORIZED",
        "Stored files require a registered Provider Router client key.",
    )
}

pub fn file_too_large() -> Failure {
    Failure::new(
        413,
        "file_too_large",
        "The file exceeds the limit for its upload purpose.",
    )
}

pub fn body_too_large() -> Failure {
    Failure::new(
        413,
        "request_too_large",
        "The request exceeds the supported payload size.",
    )
}

pub fn input_file_too_large() -> Failure {
    Failure::new(
        413,
        "file_too_large",
        "Each input file must be under 50 MB and input files may total at most 50 MB.",
    )
}
