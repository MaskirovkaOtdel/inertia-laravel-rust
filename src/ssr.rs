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
    client: Option<reqwest::Client>,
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
    ///
    /// This probes the production SSR server only, not the Vite dev server
    /// endpoint used while a hot file is present, and returns `false` when
    /// SSR is disabled or the HTTP client could not be built.
    pub async fn is_healthy(&self) -> bool {
        if !self.enabled {
            return false;
        }

        let Some(client) = self.client.as_ref() else {
            return false;
        };

        client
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

        // A client that failed to build was already logged at construction;
        // degrade to client-side rendering like any other SSR failure.
        let client = self.client.as_ref()?;

        let response = match client.post(&url).json(page).send().await {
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
            let error = response.text().await.unwrap_or_default();
            tracing::error!(%url, %status, %error, "Inertia SSR failed; rendering on the client");
            return None;
        }

        // The Vite plugin responds with `null` while it warms up...
        match response.json::<Option<Response>>().await {
            Ok(rendered) => rendered.map(|Response { head, body }| Rendered { head, body }),
            Err(error) => {
                tracing::error!(%url, %error, "invalid Inertia SSR response; rendering on the client");
                None
            }
        }
    }
}

#[cfg(feature = "ssr")]
static WARNED_UNREACHABLE: AtomicBool = AtomicBool::new(false);

/// The client shared by gateways with the default timeout. Clients pool
/// connections, so building one per gateway would waste them.
///
/// Only a successful build is cached: if building fails, `None` is returned
/// without poisoning the cache, so a later gateway can retry once the
/// underlying initialisation problem is gone.
#[cfg(feature = "ssr")]
fn default_client() -> Option<reqwest::Client> {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();

    if let Some(client) = CLIENT.get() {
        return Some(client.clone());
    }

    let built = client(Duration::from_secs(5))?;

    match CLIENT.set(built.clone()) {
        Ok(()) => Some(built),
        Err(_) => CLIENT.get().cloned(),
    }
}

#[cfg(feature = "ssr")]
fn client(timeout: Duration) -> Option<reqwest::Client> {
    match reqwest::Client::builder().timeout(timeout).build() {
        Ok(client) => Some(client),
        Err(error) => {
            tracing::error!(%error, "failed to build the Inertia SSR HTTP client; rendering on the client");
            None
        }
    }
}

#[cfg(all(test, feature = "ssr"))]
mod tests {
    use http::{HeaderMap, Method};

    use super::*;

    fn gateway(client: Option<reqwest::Client>) -> HttpGateway {
        HttpGateway {
            url: "http://127.0.0.1:13714".to_owned(),
            hot_file: None,
            bundle: None,
            watch: true,
            except: Vec::new(),
            enabled: true,
            client,
        }
    }

    fn request() -> Request {
        Request::new(Method::GET, &"/".parse().unwrap(), HeaderMap::new())
    }

    #[tokio::test]
    async fn a_gateway_without_a_client_degrades_to_client_rendering() {
        let gateway = gateway(None);

        assert!(
            Gateway::dispatch(&gateway, &Page::default(), &request())
                .await
                .is_none()
        );
        assert!(!gateway.is_healthy().await);
    }

    #[tokio::test]
    async fn a_disabled_gateway_is_not_healthy() {
        let gateway = gateway(client(Duration::from_secs(5))).enabled(false);

        assert!(!gateway.is_healthy().await);
    }
}
