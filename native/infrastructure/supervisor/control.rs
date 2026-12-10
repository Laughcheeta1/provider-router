//! Authenticated supervisor control channel and terminal session leases.
use super::worker::{Proxy, WORKER_AUTH};
use crate::infrastructure::{installation::VERSION, profile::Profile};
use anyhow::{Context, Result, bail};
use axum::{
    body::Body,
    extract::{Request, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;
use tokio::{sync::RwLock, time};
use tokio_util::{sync::CancellationToken, task::AbortOnDropHandle};
pub(super) const CONTROL_FILE: &str = "control.json";
#[derive(Clone, Default, Debug, Deserialize, Serialize)]
pub struct Status {
    pub endpoint: Option<String>,
    #[serde(default)]
    pub container_bridge_endpoint: Option<String>,
    pub error: Option<String>,
    #[serde(default)]
    pub generation: Option<uuid::Uuid>,
    #[serde(default)]
    pub worker_version: Option<String>,
    #[serde(default)]
    pub supervisor_version: Option<String>,
}
#[derive(Deserialize, PartialEq, Serialize)]
pub(super) struct Descriptor {
    pub(super) port: u16,
    pub(super) token: String,
}
#[derive(Clone)]
pub(super) struct Control {
    pub(super) token: Arc<str>,
    pub(super) status: Arc<RwLock<Status>>,
    pub(super) shutdown: CancellationToken,
    pub(super) views: Arc<AtomicUsize>,
    pub(super) viewed: Arc<AtomicBool>,
    pub(super) proxy: Proxy,
    pub(super) generation: uuid::Uuid,
}
struct View(Arc<AtomicUsize>);
impl Drop for View {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}
pub struct SessionLease {
    _keeper: AbortOnDropHandle<()>,
}
pub async fn attach(profile: &Profile) -> Result<SessionLease> {
    let mut descriptor = read_descriptor(profile)?.context("The local router is not running.")?;
    let mut _response = request(&descriptor, "view", false)
        .await?
        .context("The local router is not running.")?;
    let profile = profile.clone();
    let keeper = tokio::spawn(async move {
        let mut refresh = time::interval(Duration::from_secs(1));
        refresh.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
        loop {
            refresh.tick().await;
            // Hold the old response until the successor has accepted a lease.
            if let Ok(Some(next)) = read_descriptor(&profile)
                && next != descriptor
                && let Ok(Some(response)) = request(&next, "view", false).await
            {
                descriptor = next;
                _response = response;
            }
        }
    });
    Ok(SessionLease {
        _keeper: AbortOnDropHandle::new(keeper),
    })
}
pub async fn status(profile: &Profile) -> Result<Status> {
    match control_request(profile, "status", false).await? {
        Some(response) => Ok(response.json().await?),
        None => Ok(Status::default()),
    }
}
pub async fn stop(profile: &Profile) -> Result<()> {
    if control_request(profile, "stop", true).await?.is_none() {
        return Ok(());
    }
    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline {
        if control_request(profile, "status", false).await?.is_none() {
            return Ok(());
        }
        time::sleep(Duration::from_millis(70)).await;
    }
    bail!("The local router is still shutting down.")
}
fn authorized(control: &Control, headers: &HeaderMap) -> bool {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|token| token.as_bytes().ct_eq(control.token.as_bytes()).into())
}
pub(super) async fn get_status(State(control): State<Control>, headers: HeaderMap) -> Response {
    if !authorized(&control, &headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let mut status = control.status.read().await.clone();
    status.worker_version = Some(control.proxy.active().version.clone());
    status.supervisor_version = Some(VERSION.into());
    axum::Json(status).into_response()
}
pub(super) async fn stop_route(State(control): State<Control>, headers: HeaderMap) -> Response {
    if !authorized(&control, &headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    control.shutdown.cancel();
    StatusCode::NO_CONTENT.into_response()
}
pub(super) async fn cancel_from_successor(
    State(control): State<Control>,
    mut request: Request,
) -> Response {
    let authorized = request
        .headers_mut()
        .remove(WORKER_AUTH)
        .is_some_and(|token| token.as_bytes().ct_eq(control.token.as_bytes()).into());
    if !authorized {
        return StatusCode::FORBIDDEN.into_response();
    }
    control.proxy.forward(request).await
}
pub(super) async fn view(State(control): State<Control>, headers: HeaderMap) -> Response {
    if !authorized(&control, &headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    control.views.fetch_add(1, Ordering::SeqCst);
    control.viewed.store(true, Ordering::SeqCst);
    let view = View(control.views);
    let only_until_close = async_stream::stream! {
        let _lease = view;
        yield Ok::<_, io::Error>(axum::body::Bytes::from_static(b"ready\n"));
        control.shutdown.cancelled().await;
    };
    (
        [
            (header::CONTENT_TYPE, "application/octet-stream".to_owned()),
            (
                axum::http::HeaderName::from_static("x-router-generation"),
                control.generation.to_string(),
            ),
        ],
        Body::from_stream(only_until_close),
    )
        .into_response()
}
pub(super) async fn control_request(
    profile: &Profile,
    path: &str,
    post: bool,
) -> Result<Option<reqwest::Response>> {
    match read_descriptor(profile)? {
        Some(descriptor) => request(&descriptor, path, post).await,
        None => Ok(None),
    }
}
fn read_descriptor(profile: &Profile) -> Result<Option<Descriptor>> {
    let file = match File::open(profile.dir.join(CONTROL_FILE)) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    serde_json::from_reader(file)
        .map(Some)
        .context("The local router control descriptor is invalid.")
}
async fn request(
    descriptor: &Descriptor,
    path: &str,
    post: bool,
) -> Result<Option<reqwest::Response>> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(1))
        .build()?;
    let url = format!("http://127.0.0.1:{}/{path}", descriptor.port);
    let method = if post {
        reqwest::Method::POST
    } else {
        reqwest::Method::GET
    };
    let request = client
        .request(method, url)
        .header(header::AUTHORIZATION, descriptor.token.as_str());
    match time::timeout(Duration::from_secs(2), request.send()).await {
        Ok(Ok(response)) if response.status().is_success() => Ok(Some(response)),
        Ok(Ok(response)) if response.status() == StatusCode::FORBIDDEN => Ok(None),
        Ok(Err(error)) if error.is_connect() || error.is_timeout() => Ok(None),
        Ok(Err(error)) if path == "status" && closed_socket(&error) => Ok(None),
        Ok(Err(error)) => Err(error).context("Could not contact the local router."),
        Err(_) => Ok(None),
        Ok(Ok(_)) => bail!("The local router rejected the control request."),
    }
}
fn closed_socket(error: &reqwest::Error) -> bool {
    std::iter::successors(std::error::Error::source(error), |source| source.source()).any(
        |source| {
            source
                .downcast_ref::<hyper::Error>()
                .is_some_and(hyper::Error::is_incomplete_message)
                || source.downcast_ref::<io::Error>().is_some_and(|error| {
                    matches!(
                        error.kind(),
                        io::ErrorKind::ConnectionReset
                            | io::ErrorKind::ConnectionAborted
                            | io::ErrorKind::BrokenPipe
                    )
                })
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infrastructure::profile::{random_token, write_private};
    use axum::{Router, routing::get};
    use tokio::io::{AsyncBufReadExt, BufReader};

    async fn control_endpoint() -> Result<(
        Descriptor,
        Arc<AtomicUsize>,
        AbortOnDropHandle<io::Result<()>>,
    )> {
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
        let descriptor = Descriptor {
            port: listener.local_addr()?.port(),
            token: random_token(),
        };
        let views = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route(
                "/view",
                get(async |State(views): State<Arc<AtomicUsize>>| {
                    views.fetch_add(1, Ordering::SeqCst);
                    let view = View(views);
                    let body = async_stream::stream! {
                        let _lease = view;
                        yield Ok::<_, io::Error>(axum::body::Bytes::from_static(b"ready\n"));
                        std::future::pending::<()>().await;
                    };
                    Body::from_stream(body)
                }),
            )
            .with_state(views.clone());
        let task = tokio::spawn(async move { axum::serve(listener, app).await });
        Ok((descriptor, views, AbortOnDropHandle::new(task)))
    }

    async fn wait_for_views(views: &AtomicUsize, count: usize) -> Result<()> {
        time::timeout(Duration::from_secs(5), async {
            while views.load(Ordering::SeqCst) != count {
                time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .context("The control endpoint did not reach the expected number of sessions.")
    }

    #[tokio::test]
    async fn status_reports_no_endpoint_when_the_supervisor_closes_before_replying() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let profile = Profile::open(Some(temp.path().join("profile")))?;
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
        let descriptor = Descriptor {
            port: listener.local_addr()?.port(),
            token: random_token(),
        };
        write_private(
            &profile.dir.join(CONTROL_FILE),
            &serde_json::to_vec(&descriptor)?,
        )?;

        let close_connection = async {
            let (stream, _) = listener.accept().await?;
            let mut lines = BufReader::new(stream).lines();
            while let Some(header) = lines.next_line().await? {
                if header.is_empty() {
                    return Ok(());
                }
            }
            bail!("The status request ended before its headers were complete.");
        };

        let (status, ()) = time::timeout(Duration::from_secs(5), async {
            tokio::try_join!(status(&profile), close_connection)
        })
        .await??;
        assert!(status.endpoint.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn an_open_terminal_session_follows_the_replacement_control_endpoint() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let profile = Profile::open(Some(temp.path().join("profile")))?;
        let path = profile.dir.join(CONTROL_FILE);
        let (first, first_views, _first_task) = control_endpoint().await?;
        write_private(&path, &serde_json::to_vec(&first)?)?;
        let session = attach(&profile).await?;
        assert_eq!(first_views.load(Ordering::SeqCst), 1);

        let (replacement, replacement_views, _replacement_task) = control_endpoint().await?;
        write_private(&path, &serde_json::to_vec(&replacement)?)?;
        wait_for_views(&replacement_views, 1).await?;
        wait_for_views(&first_views, 0).await?;

        drop(session);
        wait_for_views(&replacement_views, 0).await
    }
}
