//! Decode the OpenAI multipart file upload contract.

use crate::application::{
    failure::{Failure, Outcome},
    files::{MAX_UPLOAD_FILE_BYTES, Purpose, Upload, UploadSource, file_too_large},
};
use axum::extract::{
    FromRequest, Multipart, Request,
    multipart::{Field, MultipartError},
};
pub(super) async fn upload(request: Request) -> Outcome<Upload> {
    let mut multipart = Multipart::from_request(request, &()).await.map_err(|_| {
        Failure::bad(
            "INVALID_UPLOAD",
            "Use multipart/form-data to upload a file.",
        )
    })?;
    let mut file = None;
    let mut url = None;
    let mut filename = None;
    let mut sha256 = None;
    let mut purpose = None;
    let mut anchor = false;
    let mut expires_after = None;
    while let Some(field) = multipart.next_field().await.map_err(multipart_failure)? {
        match field.name() {
            Some("file") if file.is_none() => {
                let filename = field.file_name().ok_or_else(Failure::invalid)?.to_owned();
                let mut field = field;
                let mut bytes = Vec::new();
                while let Some(chunk) = field.chunk().await.map_err(multipart_failure)? {
                    if chunk.len() > MAX_UPLOAD_FILE_BYTES - bytes.len() {
                        return Err(file_too_large());
                    }
                    bytes.extend_from_slice(&chunk);
                }
                file = Some((filename, bytes));
            }
            Some("file_url") if url.is_none() => {
                url = Some(text_field(field).await?);
            }
            Some("filename") if filename.is_none() => {
                filename = Some(text_field(field).await?);
            }
            Some("sha256") if sha256.is_none() => {
                let mut digest = [0; 32];
                hex::decode_to_slice(text_field(field).await?, &mut digest)
                    .map_err(|_| Failure::invalid())?;
                sha256 = Some(digest);
            }
            Some("purpose") if purpose.is_none() => {
                let value = text_field(field).await?;
                purpose = Some(
                    serde_json::from_value::<Purpose>(serde_json::Value::String(value))
                        .map_err(|_| Failure::invalid())?,
                );
            }
            Some("expires_after[anchor]") if !anchor => {
                if field.text().await.map_err(multipart_failure)? != "created_at" {
                    return Err(Failure::invalid());
                }
                anchor = true;
            }
            Some("expires_after[seconds]") if expires_after.is_none() => {
                expires_after = Some(
                    field
                        .text()
                        .await
                        .map_err(multipart_failure)?
                        .parse::<u64>()
                        .map_err(|_| Failure::invalid())?,
                );
            }
            _ => return Err(Failure::invalid()),
        }
    }
    let purpose = purpose.ok_or_else(Failure::invalid)?;
    if anchor != expires_after.is_some() {
        return Err(Failure::invalid());
    }
    let (filename, source) = match (file, url, filename, sha256) {
        (Some((filename, bytes)), None, None, None) => (filename, UploadSource::Bytes(bytes)),
        (None, Some(url), Some(filename), Some(sha256)) => {
            (filename, UploadSource::SignedUrl { url, sha256 })
        }
        _ => return Err(Failure::invalid()),
    };
    Ok(Upload {
        filename,
        source,
        purpose,
        expires_after_seconds: expires_after,
    })
}

async fn text_field(field: Field<'_>) -> Outcome<String> {
    if field.file_name().is_some() {
        return Err(Failure::invalid());
    }
    let bytes = field.bytes().await.map_err(multipart_failure)?;
    String::from_utf8(bytes.to_vec()).map_err(|_| Failure::invalid())
}

fn multipart_failure(error: MultipartError) -> Failure {
    if error.status().as_u16() == 413 {
        file_too_large()
    } else {
        Failure::bad("INVALID_UPLOAD", "The multipart upload could not be read.")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;

    fn multipart(fields: &[(&str, &str)], with_file: bool) -> Request {
        let mut body = String::new();
        for (field, value) in fields {
            body.push_str(&format!(
                "--boundary\r\nContent-Disposition: form-data; name=\"{field}\"\r\n\r\n{value}\r\n"
            ));
        }
        if with_file {
            body.push_str(concat!(
                "--boundary\r\nContent-Disposition: form-data; name=\"file\"; filename=\"note.txt\"\r\n",
                "\r\nhello\r\n"
            ));
        }
        body.push_str("--boundary--\r\n");
        Request::post("/v1/files")
            .header("Content-Type", "multipart/form-data; boundary=boundary")
            .body(Body::from(body))
            .unwrap()
    }

    #[tokio::test]
    async fn signed_fields_accept_expiry_and_reject_incomplete_or_mixed_parts() {
        let url = "https://storage.attalid.ai/bucket/object";
        let digest = "AB".repeat(32);
        let fields = [
            ("purpose", "user_data"),
            ("file_url", url),
            ("filename", "note.txt"),
            ("sha256", &digest),
            ("expires_after[anchor]", "created_at"),
            ("expires_after[seconds]", "864000"),
        ];
        let result = upload(multipart(&fields, false)).await.unwrap();
        assert_eq!(result.filename, "note.txt");
        assert_eq!(result.expires_after_seconds, Some(864000));
        assert!(
            matches!(result.source, UploadSource::SignedUrl { url: actual, sha256 } if actual == url && sha256 == [0xab; 32])
        );

        let invalid_digest = [
            ("purpose", "user_data"),
            ("file_url", url),
            ("filename", "note.txt"),
            ("sha256", "abc"),
        ];
        for request in [
            multipart(&fields, true),
            multipart(&fields[..3], false),
            multipart(&fields[..5], false),
            multipart(&invalid_digest, false),
        ] {
            assert!(matches!(upload(request).await, Err(error) if error.code == "INVALID_REQUEST"));
        }
    }
}
