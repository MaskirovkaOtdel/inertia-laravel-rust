//! Server-side rendering.

use std::future::Future;
#[cfg(feature = "ssr")]
use std::path::PathBuf;
#[cfg(feature = "ssr")]
use std::sync::OnceLock;
#[cfg(feature = "ssr")]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(feature = "ssr")]
use std::time::Duration;

use futures_util::future::BoxFuture;

#[cfg(feature = "ssr")]
use crate::files;
use crate::page::Page;
use crate::request::Request;

/// Server-side rendered HTML for a page.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Rendered {
    /// The `<head>` elements, one per entry, such as the `<title>` set with `<Head>`.
    pub head: Vec<String>,
    /// The app element with its rendered HTML, and the page data `<script>`.
    pub body: String,
}

/// Renders pages on the server.
///
/// Returning `None` falls back to client-side rendering, so a gateway that
/// can't reach its renderer should log and return `None` rather than fail.
pub trait Gateway: Send + Sync + 'static {
    /// Render a page.
    fn dispatch(&self, page: &Page, request: &Request) -> impl Future<Output = Option<Rendered>> + Send;
}

/// An object-safe [`Gateway`].
pub(crate) trait DynGateway: Send + Sync {
    fn dispatch<'a>(&'a self, page: &'a Page, request: &'a Request) -> BoxFuture<'a, Option<Rendered>>;
}

impl<G: Gateway> DynGateway for G {
    fn dispatch<'a>(&'a self, page: &'a Page, request: &'a Request) -> BoxFuture<'a, Option<Rendered>> {
        Box::pin(Gateway::dispatch(self, page, request))
    }
}

/// Renders pages through an Inertia SSR server over HTTP.
///
/// While the Vite dev server is running (its hot file exists), pages are
/// rendered by the `@inertiajs/vite` plugin's `/__inertia_ssr` endpoint.
/// Otherwise they're sent to the production SSR server's `/render` endpoint,
/// started with `node bootstrap/ssr/app.js`.
#[cfg(feature = "ssr")]
#[derive(Debug, Clone)]
pub struct HttpGateway {
    url: String,
    hot_file: Option<PathBuf>,
    bundle: Option<PathBuf>,
    watch: bool,
    except: Vec<String>,
    enabled: bool,
    client: reqwest::Client,
}

#[cfg(feature = "ssr")]
impl Default for HttpGateway {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(feature = "ssr")]
impl HttpGateway {
    /// A gateway for the SSR server at `http://127.0.0.1:13714`.
    pub fn new() -> Self {
        Self {
            url: "http://127.0.0.1:13714".to_owned(),
            hot_file: None,
            bundle: None,
            watch: true,
            except: Vec::new(),
            enabled: true,
            client: default_client(),
        }
    }

    /// Set the production SSR server URL.
    pub fn url(mut self, url: impl Into<String>) -> Self {
        self.url = url.into().trim_end_matches('/').to_owned();
        self
    }

    /// Render through the Vite dev server while this hot file exists. The
    /// file holds the dev server's URL.
    pub fn hot_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.hot_file = Some(path.into());
        self
    }

    /// Only use the production SSR server when this bundle has been built.
    pub fn bundle(mut self, path: impl Into<PathBuf>) -> Self {
        self.bundle = Some(path.into());
        self
    }

    /// Set whether the hot file and the bundle are checked on every render.
    ///
    /// On by default, so starting the dev server or building the bundle takes
    /// effect without a restart. Turn it off in production, where neither
    /// changes without a deploy, to check each once.
    pub fn watch(mut self, watch: bool) -> Self {
        self.watch = watch;
        self
    }

    /// Never server-side render these paths. A trailing `*` matches any suffix.
    pub fn except<I, P>(mut self, paths: I) -> Self
    where
        I: IntoIterator<Item = P>,
        P: Into<String>,
    {
        self.except.extend(paths.into_iter().map(Into::into));
        self
    }

    /// Enable or disable server-side rendering.
    pub fn enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    /// Set the request timeout.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.client = client(timeout);
        self
    }

    /// Whether the production SSR server is up.
    pub async fn is_healthy(&self) -> bool {
        self.client
            .get(format!("{}/health", self.url))
            .send()
            .await
            .is_ok_and(|response| response.status().is_success())
    }

    /// The URL to render with, or `None` when SSR is unavailable.
    fn endpoint(&self, request: &Request) -> Option<String> {
        if !self.enabled || self.is_excluded(request.path()) {
            return None;
        }

        if let Some(hot) = self.hot_file.as_ref().and_then(|path| files::read(path, self.watch)) {
            return Some(format!("{}/__inertia_ssr", hot.trim().trim_end_matches('/')));
        }

        if self
            .bundle
            .as_ref()
            .is_some_and(|bundle| !files::exists(bundle, self.watch))
        {
            return None;
        }

        Some(format!("{}/render", self.url))
    }

    fn is_excluded(&self, path: &str) -> bool {
        let path = path.trim_start_matches('/');

        self.except.iter().any(|pattern| {
            let pattern = pattern.trim_start_matches('/');

            match pattern.strip_suffix('*') {
                Some(prefix) => path.starts_with(prefix),
                None => path == pattern,
            }
        })
    }
}

#[cfg(feature = "ssr")]
impl Gateway for HttpGateway {
    async fn dispatch(&self, page: &Page, request: &Request) -> Option<Rendered> {
        #[derive(serde::Deserialize)]
        struct Response {
            #[serde(default)]
            head: Vec<String>,
            #[serde(default)]
            body: String,
        }

        let url = self.endpoint(request)?;

        let response = match self.client.post(&url).json(page).send().await {
            Ok(response) => response,
            Err(error) => {
                // Warn once to avoid flooding logs while the SSR server is unavailable...
                if !WARNED_UNREACHABLE.swap(true, Ordering::Relaxed) {
                    tracing::warn!(%url, %error, "the Inertia SSR server is unreachable; rendering on the client");
                } else {
                    tracing::debug!(%url, %error, "the Inertia SSR server is unreachable");
                }
                return None;
            }
        };

        if !response.status().is_success() {
            let status = response.status();
            let error = read_body(response)
                .await
                .map(|body| String::from_utf8_lossy(&body).into_owned())
                .unwrap_or_default();
            tracing::error!(%url, %status, %error, "Inertia SSR failed; rendering on the client");
            return None;
        }

        let body = match read_body(response).await {
            Ok(body) => body,
            Err(BodyError::TooLarge) => {
                tracing::error!(%url, limit = MAX_RESPONSE_SIZE, "Inertia SSR response too large; rendering on the client");
                return None;
            }
            Err(BodyError::Read(error)) => {
                tracing::error!(%url, %error, "invalid Inertia SSR response; rendering on the client");
                return None;
            }
        };

        // The Vite plugin responds with `null` while it warms up...
        match serde_json::from_slice::<Option<Response>>(&body) {
            Ok(rendered) => rendered.map(|Response { head, body }| Rendered { head, body }),
            Err(error) => {
                tracing::error!(%url, %error, "invalid Inertia SSR response; rendering on the client");
                None
            }
        }
    }
}

/// The largest SSR response body buffered in memory, in bytes.
///
/// A rendered page is a JSON object holding head tags and an HTML body, so
/// anything larger is a broken or hostile SSR server rather than a page.
/// Buffering an unbounded body could exhaust the app server's memory, so
/// dispatch gives up at this size and renders on the client, like it does
/// for any other SSR failure.
#[cfg(feature = "ssr")]
const MAX_RESPONSE_SIZE: usize = 8 * 1024 * 1024;

/// Why reading an SSR response body gave up.
#[cfg(feature = "ssr")]
enum BodyError {
    /// The body grew past [`MAX_RESPONSE_SIZE`] while it was being read.
    TooLarge,
    /// Reading the body failed.
    Read(reqwest::Error),
}

#[cfg(feature = "ssr")]
impl From<reqwest::Error> for BodyError {
    fn from(error: reqwest::Error) -> Self {
        Self::Read(error)
    }
}

/// Read an SSR response body into memory, giving up once it grows past
/// [`MAX_RESPONSE_SIZE`] instead of buffering it whole.
#[cfg(feature = "ssr")]
async fn read_body(mut response: reqwest::Response) -> Result<Vec<u8>, BodyError> {
    if response
        .content_length()
        .is_some_and(|length| length > MAX_RESPONSE_SIZE as u64)
    {
        return Err(BodyError::TooLarge);
    }

    let mut body = Vec::new();

    while let Some(chunk) = response.chunk().await? {
        if body.len() + chunk.len() > MAX_RESPONSE_SIZE {
            return Err(BodyError::TooLarge);
        }

        body.extend_from_slice(&chunk);
    }

    Ok(body)
}

#[cfg(feature = "ssr")]
static WARNED_UNREACHABLE: AtomicBool = AtomicBool::new(false);

/// The client shared by gateways with the default timeout. Clients pool
/// connections, so building one per gateway would waste them.
#[cfg(feature = "ssr")]
fn default_client() -> reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();

    CLIENT.get_or_init(|| client(Duration::from_secs(5))).clone()
}

#[cfg(feature = "ssr")]
fn client(timeout: Duration) -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(timeout)
        .build()
        .expect("the SSR HTTP client should build")
}

#[cfg(all(test, feature = "ssr"))]
mod tests {
    use super::*;

    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::thread;

    use http::{HeaderMap, Method, Uri};

    fn page() -> Page {
        Page {
            component: "Home".to_owned(),
            url: "/".to_owned(),
            ..Default::default()
        }
    }

    fn request() -> Request {
        Request::new(Method::GET, &"/".parse::<Uri>().unwrap(), HeaderMap::new())
    }

    /// Serve one canned HTTP response on an ephemeral port, and return the
    /// URL a gateway should point at.
    fn serve(response: Vec<u8>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            read_request(&mut stream);
            stream.write_all(&response).unwrap();
        });

        format!("http://127.0.0.1:{port}")
    }

    /// Read a request's headers and body, so the client has finished
    /// sending by the time the response goes out.
    fn read_request(stream: &mut TcpStream) {
        let mut received = Vec::new();
        let mut buffer = [0; 4096];

        let header_end = loop {
            let read = stream.read(&mut buffer).unwrap();
            assert!(read > 0, "the client closed the connection mid-request");
            received.extend_from_slice(&buffer[..read]);

            if let Some(end) = received.windows(4).position(|window| window == b"\r\n\r\n") {
                break end + 4;
            }
        };

        let headers = String::from_utf8_lossy(&received[..header_end]).into_owned();
        let length = headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);

        let mut body = received.len() - header_end;

        while body < length {
            let read = stream.read(&mut buffer).unwrap();

            if read == 0 {
                break;
            }

            body += read;
        }
    }

    fn http_response(status: &str, body: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    }

    /// A chunked response holding `body`, so it arrives with no
    /// content-length for the gateway to check up front.
    fn chunked_response(body: &[u8]) -> Vec<u8> {
        let mut response = b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n".to_vec();

        for chunk in body.chunks(64 * 1024) {
            response.extend_from_slice(format!("{:x}\r\n", chunk.len()).as_bytes());
            response.extend_from_slice(chunk);
            response.extend_from_slice(b"\r\n");
        }

        response.extend_from_slice(b"0\r\n\r\n");
        response
    }

    #[tokio::test]
    async fn dispatch_renders_the_ssr_servers_response() {
        let url = serve(http_response(
            "200 OK",
            r#"{"head":["<title>Home</title>"],"body":"<div id=\"app\">Home</div>"}"#,
        ));
        let gateway = HttpGateway::new().url(url);

        let rendered = Gateway::dispatch(&gateway, &page(), &request()).await;

        assert_eq!(
            rendered,
            Some(Rendered {
                head: vec!["<title>Home</title>".to_owned()],
                body: "<div id=\"app\">Home</div>".to_owned(),
            })
        );
    }

    #[tokio::test]
    async fn dispatch_falls_back_when_the_ssr_server_errors() {
        let url = serve(http_response("500 Internal Server Error", "render blew up"));
        let gateway = HttpGateway::new().url(url);

        let rendered = Gateway::dispatch(&gateway, &page(), &request()).await;

        assert_eq!(rendered, None);
    }

    #[tokio::test]
    async fn dispatch_falls_back_when_the_response_is_too_large() {
        // A valid page whose body alone passes the cap: without the cap
        // this renders, with it the gateway falls back to the client.
        let body = format!("{{\"head\":[],\"body\":\"{}\"}}", "x".repeat(MAX_RESPONSE_SIZE));
        let url = serve(chunked_response(body.as_bytes()));
        let gateway = HttpGateway::new().url(url);

        let rendered = Gateway::dispatch(&gateway, &page(), &request()).await;

        assert_eq!(rendered, None);
    }
}
