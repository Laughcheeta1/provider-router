//! Wire the inference use case to the local profile, document worker, and providers.

use base64::{Engine, engine::general_purpose::STANDARD};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    application::{
        contracts::{Attachment, Completion, Content, Message, Part, Request},
        failure::{Failure, Outcome},
        files::{
            FileList, FileListQuery, FileObject, MAX_REQUEST_FILE_BYTES, Upload, UploadSource,
        },
        inference::InferenceBackend,
    },
    domain::{Connection, Model, State},
};

use super::{
    documents,
    files::{FileStore, validate_upload},
    profile::Profile,
    provider::{self, ProviderError},
    signed_files::{SignedDownloads, read_object},
};

pub struct LocalInference {
    profile: Profile,
    http: reqwest::Client,
    files: FileStore,
    signed_downloads: SignedDownloads,
}

impl LocalInference {
    pub fn new(profile: Profile, shutdown: CancellationToken) -> Self {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("HTTP client can be configured");
        let files = FileStore::new(&profile.dir, shutdown);
        Self {
            profile,
            http,
            files,
            signed_downloads: SignedDownloads::new(),
        }
    }
}

impl InferenceBackend for LocalInference {
    fn settings(&self) -> anyhow::Result<State> {
        self.profile.read()
    }

    async fn prepare_documents(
        &self,
        messages: Vec<Message>,
        model: &Model,
        file_owner: Option<Uuid>,
        pdf_only: bool,
    ) -> Outcome<Vec<Message>> {
        let files = self.files.clone();
        let mut messages =
            tokio::task::spawn_blocking(move || files.resolve(file_owner, messages, pdf_only))
                .await
                .map_err(|_| Failure::document())??;
        for message in &mut messages {
            let Content::Parts(parts) = &mut message.content else {
                continue;
            };
            for part in parts {
                let Part::File { file } = part else {
                    continue;
                };
                let Attachment::Remote {
                    file_url,
                    filename,
                    detail,
                } = file
                else {
                    continue;
                };
                let response = self.signed_downloads.fetch(file_url).await?;
                let filename = filename
                    .take()
                    .or_else(|| {
                        response
                            .url()
                            .path_segments()?
                            .next_back()
                            .map(str::to_owned)
                    })
                    .unwrap_or_default();
                documents::reject_zip(&filename)?;
                let filename = if documents::supported_extension(&filename).is_some() {
                    filename
                } else {
                    let extension = response
                        .headers()
                        .get(reqwest::header::CONTENT_TYPE)
                        .and_then(|mime| mime.to_str().ok())
                        .and_then(documents::mime_extension)
                        .ok_or_else(documents::unsupported_file_type)?;
                    format!("attachment.{extension}")
                };
                let bytes = read_object(response, None, MAX_REQUEST_FILE_BYTES - 1).await?;
                *file = Attachment::Inline {
                    filename,
                    file_data: STANDARD.encode(bytes),
                    detail: *detail,
                };
            }
        }
        documents::extract(messages, model).await
    }

    fn file_references_supported(&self) -> bool {
        true
    }

    async fn upload_file(&self, owner: Uuid, upload: Upload) -> Outcome<FileObject> {
        let Upload {
            filename,
            source,
            purpose,
            expires_after_seconds,
        } = upload;
        let bytes = match source {
            UploadSource::Bytes(bytes) => bytes,
            UploadSource::SignedUrl { url, sha256 } => {
                validate_upload(&filename, purpose, expires_after_seconds)?;
                self.signed_downloads
                    .download(&url, sha256, purpose.file_limit())
                    .await?
            }
        };
        let files = self.files.clone();
        tokio::task::spawn_blocking(move || {
            files.upload(owner, filename, bytes, purpose, expires_after_seconds)
        })
        .await
        .map_err(|_| Failure::settings())?
    }

    async fn delete_file(&self, owner: Uuid, id: Uuid) -> Outcome<()> {
        let files = self.files.clone();
        tokio::task::spawn_blocking(move || files.delete(owner, id))
            .await
            .map_err(|_| Failure::settings())?
    }

    async fn list_files(&self, owner: Uuid, query: FileListQuery) -> Outcome<FileList> {
        let files = self.files.clone();
        tokio::task::spawn_blocking(move || files.list(owner, query))
            .await
            .map_err(|_| Failure::settings())?
    }

    async fn retrieve_file(&self, owner: Uuid, id: Uuid) -> Outcome<FileObject> {
        let files = self.files.clone();
        tokio::task::spawn_blocking(move || files.retrieve(owner, id))
            .await
            .map_err(|_| Failure::settings())?
    }

    async fn file_content(&self, owner: Uuid, id: Uuid) -> Outcome<Vec<u8>> {
        let files = self.files.clone();
        tokio::task::spawn_blocking(move || files.content(owner, id))
            .await
            .map_err(|_| Failure::settings())?
    }

    async fn complete(&self, connection: &Connection, request: &Request) -> Outcome<Completion> {
        let key = self
            .profile
            .secret(connection.id)
            .map_err(|_| Failure::settings())?;
        let upstream = serde_json::to_value(request).map_err(|_| Failure::invalid())?;
        let value = provider::infer(&self.http, connection, key.as_deref(), &upstream)
            .await
            .map_err(|error| {
                if let Some(error) = error.downcast_ref::<ProviderError>() {
                    Failure::new(error.status, error.code, error.message)
                } else {
                    Failure::provider(
                        "PROVIDER_FAILED",
                        "The provider could not complete this request.",
                    )
                }
            })?;
        serde_json::from_value(value).map_err(|_| {
            Failure::provider(
                "INVALID_COMPLETION",
                "The provider returned an invalid inference response.",
            )
        })
    }
}
