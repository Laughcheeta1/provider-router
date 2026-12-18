//! Wire the inference use case to the local profile, document worker, and providers.

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ring::hmac;
use serde_json::Value;
use std::{collections::BTreeMap, time::Duration};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    application::{
        contracts::{Completion, Continuation, ContinuationState, Message, Request},
        failure::{Failure, Outcome},
        files::{FileList, FileListQuery, FileObject, Upload, file_key_required},
        inference::InferenceBackend,
        management::SettingsRepository,
    },
    domain::{Connection, Method, Model, State},
};

pub(super) const CONTINUATION_SIGNATURE: &str = "provider_router_signature";

use super::{
    documents,
    files::FileStore,
    profile::Profile,
    provider::{self, ProviderError},
};

pub struct LocalInference {
    profile: Profile,
    http: reqwest::Client,
    catalog_http: reqwest::Client,
    files: FileStore,
}

impl LocalInference {
    pub fn new(profile: Profile, shutdown: CancellationToken) -> Self {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("HTTP client can be configured");
        let catalog_http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .build()
            .expect("Catalog HTTP client can be configured");
        let files = FileStore::new(&profile.dir, shutdown);
        Self {
            profile,
            http,
            catalog_http,
            files,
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
        image_budget: usize,
    ) -> Outcome<Vec<Message>> {
        let files = self.files.clone();
        let messages = tokio::task::spawn_blocking(move || {
            files.resolve(file_owner, messages, pdf_only, image_budget)
        })
        .await
        .map_err(|_| Failure::document())??;
        documents::extract(messages, model).await
    }

    fn file_references_supported(&self) -> bool {
        true
    }

    async fn upload_file(&self, owner: Uuid, upload: Upload) -> Outcome<FileObject> {
        let Upload {
            filename,
            bytes,
            purpose,
            expires_after_seconds,
        } = upload;
        let files = self.files.clone();
        let profile = self.profile.clone();
        tokio::task::spawn_blocking(move || {
            profile.inspect_settings(|state| {
                if !state.clients.iter().any(|client| client.id == owner) {
                    return Ok(Err(file_key_required()));
                }
                Ok(files.upload(owner, filename, bytes, purpose, expires_after_seconds))
            })
        })
        .await
        .map_err(|_| Failure::settings())?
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
        let continuation_key = (connection.method == Method::Openrouter && key.is_some())
            .then(|| self.profile.continuation_key())
            .transpose()
            .map_err(|_| Failure::settings())?;
        if let Some(signing_key) = &continuation_key {
            for continuation in request
                .messages
                .iter()
                .filter_map(|message| message.continuation.as_ref())
            {
                verify_continuation(signing_key, continuation)?;
            }
        }
        let mut completion = provider::infer(&self.http, connection, key.as_deref(), request)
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
        if let Some(signing_key) = &continuation_key
            && let Some(continuation) = &mut completion.continuation
        {
            sign_continuation(signing_key, continuation)?;
        }
        Ok(completion)
    }

    async fn catalog(&self, connection: &Connection) -> anyhow::Result<Vec<Model>> {
        let key = self.profile.secret(connection.id)?;
        provider::models(&self.catalog_http, connection, key.as_deref()).await
    }
}

fn continuation_payload(continuation: &Continuation) -> Outcome<Option<Vec<u8>>> {
    let ContinuationState::OpenrouterChat {
        message,
        upstream,
        resolved_model,
    } = &continuation.state
    else {
        return Ok(None);
    };
    let fields: BTreeMap<_, _> = message
        .iter()
        .filter(|(name, _)| name.as_str() != CONTINUATION_SIGNATURE)
        .collect();
    serde_json::to_vec(&(
        continuation.connection_id,
        &continuation.model,
        upstream,
        resolved_model,
        fields,
    ))
    .map(Some)
    .map_err(|_| Failure::settings())
}

fn verify_continuation(key: &hmac::Key, continuation: &Continuation) -> Outcome<()> {
    if let ContinuationState::OpenrouterChat { message, .. } = &continuation.state
        && let Some(payload) = continuation_payload(continuation)?
    {
        let signature = message.get(CONTINUATION_SIGNATURE).and_then(Value::as_str);
        if !signature
            .and_then(|signature| URL_SAFE_NO_PAD.decode(signature).ok())
            .is_some_and(|signature| hmac::verify(key, &payload, &signature).is_ok())
        {
            return Err(Failure::bad(
                "INVALID_HISTORY",
                "The assistant continuation could not be verified.",
            ));
        }
    }
    Ok(())
}

fn sign_continuation(key: &hmac::Key, continuation: &mut Continuation) -> Outcome<()> {
    if let Some(payload) = continuation_payload(continuation)?
        && let ContinuationState::OpenrouterChat { message, .. } = &mut continuation.state
    {
        let signature = URL_SAFE_NO_PAD.encode(hmac::sign(key, &payload).as_ref());
        message.insert(CONTINUATION_SIGNATURE.into(), Value::String(signature));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn openrouter_continuation_is_valid_only_with_its_signed_state() -> anyhow::Result<()> {
        let key = hmac::Key::new(hmac::HMAC_SHA256, b"synthetic test key");
        let input = json!({
            "connection_id": Uuid::now_v7(), "model": "test/exposed",
            "state": {
                "format": "openrouter_chat", "message": {"role": "assistant", "content": "Hello"},
                "upstream": "test", "resolved_model": "test/canonical"
            }
        });
        let mut continuation = serde_json::from_value::<Continuation>(input)?;
        assert!(
            matches!(verify_continuation(&key, &continuation), Err(error) if error.code == "INVALID_HISTORY")
        );
        assert!(sign_continuation(&key, &mut continuation).is_ok());
        let serialized = serde_json::to_string(&continuation)?;
        let round_trip = serde_json::from_str::<Continuation>(&serialized)?;
        assert!(verify_continuation(&key, &round_trip).is_ok());
        let wrong_key = hmac::Key::new(hmac::HMAC_SHA256, b"different test key");
        assert!(verify_continuation(&wrong_key, &round_trip).is_err());
        continuation.model = "test/different".into();
        assert!(verify_continuation(&key, &continuation).is_err());
        Ok(())
    }
}
