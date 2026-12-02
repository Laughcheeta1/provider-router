//! Fetch externally hosted files without granting access to private networks.

use crate::application::{
    failure::{Failure, Outcome},
    files::file_too_large,
};
use reqwest::{Client, Response, Url, dns};
use sha2::{Digest, Sha256};
use std::{
    io,
    net::{IpAddr, SocketAddr},
    sync::Arc,
};

pub(super) struct SignedDownloads(Client);

impl SignedDownloads {
    pub(super) fn new() -> Self {
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .dns_resolver(Arc::new(PublicFileDns))
            .build()
            .expect("signed object HTTP client can be configured");
        Self(client)
    }

    pub(super) async fn download(
        &self,
        url: &str,
        sha256: [u8; 32],
        limit: usize,
    ) -> Outcome<Vec<u8>> {
        let response = self.fetch(url).await?;
        read_object(response, Some(sha256), limit).await
    }

    pub(super) async fn fetch(&self, url: &str) -> Outcome<Response> {
        self.0
            .get(public_url(url)?)
            .send()
            .await
            .map_err(|_| import_failed())
    }
}

fn public_url(raw: &str) -> Outcome<Url> {
    let url = Url::parse(raw).map_err(|_| invalid_url())?;
    let public_host = match url.host() {
        Some(url::Host::Domain(_)) => true,
        Some(url::Host::Ipv4(ip)) => is_public(ip.into()),
        Some(url::Host::Ipv6(ip)) => is_public(ip.into()),
        None => false,
    };
    if !matches!(url.scheme(), "http" | "https")
        || !public_host
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(invalid_url());
    }
    Ok(url)
}

struct PublicFileDns;

impl dns::Resolve for PublicFileDns {
    fn resolve(&self, name: dns::Name) -> dns::Resolving {
        Box::pin(async move {
            // The connector uses these validated addresses without resolving the host again.
            let addresses =
                public_destinations(tokio::net::lookup_host((name.as_str(), 0)).await?)?;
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

pub(super) async fn read_object(
    mut response: Response,
    sha256: Option<[u8; 32]>,
    limit: usize,
) -> Outcome<Vec<u8>> {
    if !response.status().is_success() {
        return Err(import_failed());
    }
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        return Err(file_too_large());
    }
    let mut bytes = Vec::new();
    let mut digest = Sha256::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| import_failed())? {
        if chunk.len() > limit - bytes.len() {
            return Err(file_too_large());
        }
        digest.update(&chunk);
        bytes.extend_from_slice(&chunk);
    }
    if bytes.is_empty() {
        return Err(import_failed());
    }
    if sha256.is_some_and(|expected| <[u8; 32]>::from(digest.finalize()) != expected) {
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
        "Supply a public HTTP or HTTPS file URL.",
    )
}

fn import_failed() -> Failure {
    Failure::provider(
        "FILE_IMPORT_FAILED",
        "The file could not be downloaded from its URL.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Bytes, http};
    use reqwest::Body;

    #[test]
    fn permits_public_storage_hosts_without_provider_specific_signatures() {
        for url in [
            "https://files.example.org/a.txt?signature=opaque",
            "https://other.example.net:8443/a.txt",
            "http://files.example.org/a.txt",
        ] {
            assert_eq!(public_url(url).unwrap().as_str(), url);
        }
        for url in [
            "file:///tmp/file",
            "http://127.0.0.1/a",
            "https://[::1]/a",
            "https://user:secret@example.org/a",
        ] {
            assert_eq!(public_url(url).unwrap_err().code, "FILE_URL_INVALID");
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
            read_object(response(200), Some(expected), 100)
                .await
                .unwrap(),
            contents
        );
        assert_eq!(
            read_object(response(200), Some([0; 32]), 100)
                .await
                .unwrap_err()
                .code,
            "FILE_CHECKSUM_MISMATCH"
        );
        assert_eq!(
            read_object(response(302), Some(expected), 100)
                .await
                .unwrap_err()
                .code,
            "FILE_IMPORT_FAILED"
        );

        let chunk = Bytes::from(vec![0; 10]);
        let stream = futures_util::stream::iter(
            (0..11)
                .map(|_| Ok::<_, io::Error>(chunk.clone()))
                .collect::<Vec<_>>(),
        );
        let oversized = Response::from(http::Response::new(Body::wrap_stream(stream)));
        assert_eq!(
            read_object(oversized, Some(expected), 100)
                .await
                .unwrap_err()
                .code,
            "file_too_large"
        );
    }
}
