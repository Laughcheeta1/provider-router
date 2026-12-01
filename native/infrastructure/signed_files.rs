//! Download signed objects directly from the approved application storage origins.

use crate::application::{
    failure::{Failure, Outcome},
    files::{MAX_FILE_BYTES, file_too_large},
};
use chrono::{DateTime, NaiveDateTime, TimeDelta, Utc};
use reqwest::{Client, Response, StatusCode, Url, dns};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    io,
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};

const ATTALID_STORAGE: &str = "storage.attalid.ai";
const GOOGLE_STORAGE: &str = "storage.googleapis.com";
const MAX_URL_LIFETIME_SECONDS: i64 = 3600;

pub(super) struct SignedDownloads(Client);

impl SignedDownloads {
    pub(super) fn new() -> Self {
        let client = Client::builder()
            .https_only(true)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .dns_resolver(Arc::new(PublicStorageDns))
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(30))
            .build()
            .expect("signed object HTTP client can be configured");
        Self(client)
    }

    pub(super) async fn download(&self, url: &str, sha256: [u8; 32]) -> Outcome<Vec<u8>> {
        let url = signed_url(url, Utc::now())?;
        let response = self.0.get(url).send().await.map_err(download_failure)?;
        read_object(response, sha256).await
    }
}

fn signed_url(raw: &str, now: DateTime<Utc>) -> Outcome<Url> {
    let authority = raw
        .strip_prefix("https://")
        .and_then(|rest| rest.split(['/', '?', '#']).next())
        .ok_or_else(invalid_url)?;
    if authority.is_empty()
        || authority.contains('@')
        || raw
            .bytes()
            .any(|byte| byte.is_ascii_control() || byte == b' ' || byte == b'\\')
    {
        return Err(invalid_url());
    }
    let url = Url::parse(raw).map_err(|_| invalid_url())?;
    let (prefix, algorithm) = match url.host_str() {
        Some(ATTALID_STORAGE) => ("X-Amz", "AWS4-HMAC-SHA256"),
        Some(GOOGLE_STORAGE) => ("X-Goog", "GOOG4-RSA-SHA256"),
        _ => return Err(invalid_url()),
    };
    let object_path = url.path().trim_start_matches('/').split_once('/');
    if url.port_or_known_default() != Some(443)
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
        || !object_path.is_some_and(|(bucket, key)| !bucket.is_empty() && !key.is_empty())
    {
        return Err(invalid_url());
    }

    let mut parameters = HashMap::new();
    for (name, value) in url.query_pairs() {
        if parameters.insert(name, value).is_some() {
            return Err(invalid_url());
        }
    }
    let value = |name| {
        parameters
            .get(format!("{prefix}-{name}").as_str())
            .map(|value| value.as_ref())
            .ok_or_else(invalid_url)
    };
    let signature = value("Signature")?;
    let signature_length_valid = match url.host_str() {
        Some(ATTALID_STORAGE) => signature.len() == 64,
        _ => signature.len() >= 512 && signature.len().is_multiple_of(2),
    };
    if value("Algorithm")? != algorithm
        || value("Credential")?.is_empty()
        || value("SignedHeaders")? != "host"
        || !signature_length_valid
        || !signature.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(invalid_url());
    }
    let lifetime = value("Expires")?
        .parse::<i64>()
        .ok()
        .filter(|seconds| (1..=MAX_URL_LIFETIME_SECONDS).contains(seconds))
        .ok_or_else(invalid_url)?;
    let date = value("Date")?;
    let signed_at = NaiveDateTime::parse_from_str(date, "%Y%m%dT%H%M%SZ")
        .map_err(|_| invalid_url())?
        .and_utc();
    // The provider verifies the signature, request method and exact object path.
    if date.len() != 16 || now < signed_at || now - signed_at >= TimeDelta::seconds(lifetime) {
        return Err(invalid_url());
    }
    Ok(url)
}

struct PublicStorageDns;

impl dns::Resolve for PublicStorageDns {
    fn resolve(&self, name: dns::Name) -> dns::Resolving {
        Box::pin(async move {
            let host = name.as_str();
            if !matches!(host, ATTALID_STORAGE | GOOGLE_STORAGE) {
                return Err(io::Error::from(io::ErrorKind::PermissionDenied).into());
            }
            // Return the validated addresses to the connector for this lookup. TLS still uses
            // the approved hostname, and the connector never resolves it again for this connection.
            let addresses = public_destinations(tokio::net::lookup_host((host, 443)).await?)?;
            Ok(Box::new(addresses.into_iter()) as dns::Addrs)
        })
    }
}

fn public_destinations(addresses: impl Iterator<Item = SocketAddr>) -> io::Result<Vec<SocketAddr>> {
    let addresses: Vec<_> = addresses.collect();
    if addresses.is_empty() || !addresses.iter().all(|address| is_public(address.ip())) {
        return Err(io::Error::from(io::ErrorKind::PermissionDenied));
    }
    Ok(addresses)
}

fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => !matches!(
            ip.octets(),
            [0 | 10 | 127 | 224..=255, ..]
                | [100, 64..=127, ..]
                | [169, 254, ..]
                | [172, 16..=31, ..]
                | [192, 0, 0 | 2, _]
                | [192, 88, 99, _]
                | [192, 168, ..]
                | [198, 18 | 19, ..]
                | [198, 51, 100, _]
                | [203, 0, 113, _]
        ),
        IpAddr::V6(ip) => {
            matches!(ip.segments(), [0x2000..=0x3fff, ..])
                && !matches!(
                    ip.segments(),
                    [0x2001, 0..=0x1ff | 0xdb8, ..] | [0x2002, ..] | [0x3fff, 0..=0xfff, ..]
                )
        }
    }
}

async fn read_object(mut response: Response, sha256: [u8; 32]) -> Outcome<Vec<u8>> {
    if response.status() != StatusCode::OK {
        return Err(import_failed());
    }
    if response
        .content_length()
        .is_some_and(|length| length > MAX_FILE_BYTES as u64)
    {
        return Err(file_too_large());
    }
    let mut bytes = Vec::new();
    let mut digest = Sha256::new();
    while let Some(chunk) = response.chunk().await.map_err(download_failure)? {
        if chunk.len() > MAX_FILE_BYTES - bytes.len() {
            return Err(file_too_large());
        }
        digest.update(&chunk);
        bytes.extend_from_slice(&chunk);
    }
    if bytes.is_empty() {
        return Err(import_failed());
    }
    if <[u8; 32]>::from(digest.finalize()) != sha256 {
        return Err(Failure::bad(
            "FILE_CHECKSUM_MISMATCH",
            "The downloaded file does not match the supplied SHA-256 checksum.",
        ));
    }
    Ok(bytes)
}

fn invalid_url() -> Failure {
    Failure::bad(
        "FILE_URL_INVALID",
        "Supply a current signed HTTPS URL from approved file storage.",
    )
}

fn import_failed() -> Failure {
    Failure::provider(
        "FILE_IMPORT_FAILED",
        "The signed file could not be downloaded from storage.",
    )
}

fn download_failure(error: reqwest::Error) -> Failure {
    if error.is_timeout() {
        Failure::new(
            504,
            "FILE_IMPORT_TIMEOUT",
            "The signed file download exceeded the Router's deadline.",
        )
    } else {
        import_failed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Bytes, http};
    use reqwest::Body;

    #[test]
    fn accepts_current_storage_urls_and_rejects_other_destinations_and_signatures() {
        let now = "2026-11-30T12:00:01Z".parse().unwrap();
        let s3 = format!(
            "https://{ATTALID_STORAGE}/bucket/a%20b.txt?X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential=service%2Fscope&X-Amz-Date=20261130T120000Z&X-Amz-Expires=120&X-Amz-SignedHeaders=host&X-Amz-Signature={}",
            "ab".repeat(32),
        );
        let gcs = s3
            .replace(ATTALID_STORAGE, GOOGLE_STORAGE)
            .replace("X-Amz", "X-Goog")
            .replace("AWS4-HMAC-SHA256", "GOOG4-RSA-SHA256")
            .replace(&"ab".repeat(32), &"ab".repeat(256));
        for url in [&s3, &gcs] {
            assert_eq!(signed_url(url, now).unwrap().as_str(), url);
        }
        for url in [
            s3.replace("https:", "http:"),
            s3.replace(ATTALID_STORAGE, "storage.attalid.ai.example.com"),
            s3.replace(ATTALID_STORAGE, "127.0.0.1"),
            s3.replace(ATTALID_STORAGE, "storage.attalid.ai:8443"),
            s3.replace(ATTALID_STORAGE, "user:secret@storage.attalid.ai"),
            s3.replace("X-Amz-Signature", "Other-Signature"),
            s3.replace("Expires=120", "Expires=3601"),
            s3.replace("Date=20261130", "Date=20261129"),
            s3.replace("T120000Z", "T120002Z"),
            format!("{s3}&X-Amz-Expires=120"),
            format!("{s3}#fragment"),
        ] {
            assert_eq!(signed_url(&url, now).unwrap_err().code, "FILE_URL_INVALID");
        }
    }

    #[test]
    fn dns_requires_every_dialed_address_to_be_public() {
        let public_addresses: Vec<SocketAddr> = ["1.1.1.1:443", "[2606:4700::1111]:443"]
            .map(|address| address.parse().unwrap())
            .into();
        assert_eq!(
            public_destinations(public_addresses.iter().copied()).unwrap(),
            public_addresses,
        );
        assert!(public_destinations(std::iter::empty()).is_err());
        for address in [
            "127.0.0.1:443",
            "10.1.2.3:443",
            "100.116.45.112:443",
            "169.254.169.254:443",
            "[::1]:443",
            "[::ffff:127.0.0.1]:443",
            "[fc00::1]:443",
            "[fe80::1]:443",
        ] {
            let address = address.parse().unwrap();
            let mixed = public_addresses.iter().copied().chain([address]);
            assert!(public_destinations(mixed).is_err(), "{address}");
        }
    }

    #[tokio::test]
    async fn verifies_the_entire_object_and_rejects_a_redirect_or_an_oversized_stream() {
        let contents = b"first chunk, second chunk";
        let expected = Sha256::digest(contents).into();
        let response = |status| {
            let chunks = [
                Bytes::from_static(b"first chunk, "),
                Bytes::from_static(b"second chunk"),
            ];
            let stream = futures_util::stream::iter(chunks.map(Ok::<_, io::Error>));
            Response::from(
                http::Response::builder()
                    .status(status)
                    .body(Body::wrap_stream(stream))
                    .unwrap(),
            )
        };
        assert_eq!(
            read_object(response(200), expected).await.unwrap(),
            contents
        );
        assert_eq!(
            read_object(response(200), [0; 32]).await.unwrap_err().code,
            "FILE_CHECKSUM_MISMATCH"
        );
        assert_eq!(
            read_object(response(302), expected).await.unwrap_err().code,
            "FILE_IMPORT_FAILED"
        );

        let chunk = Bytes::from(vec![0; MAX_FILE_BYTES / 10]);
        let stream = futures_util::stream::iter(
            (0..11)
                .map(|_| Ok::<_, io::Error>(chunk.clone()))
                .collect::<Vec<_>>(),
        );
        let oversized = Response::from(http::Response::new(Body::wrap_stream(stream)));
        assert_eq!(
            read_object(oversized, expected).await.unwrap_err().code,
            "FILE_REQUEST_LIMIT"
        );
    }
}
