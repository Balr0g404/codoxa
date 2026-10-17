//! The extension registry's HTTP client, on Codoxa's own.

use std::future::Future;
use std::io::Write;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::AsyncReadExt as _;
use futures::future::{Either, select};
use gpui::BackgroundExecutor;
use http_client::http::header::LOCATION;
use http_client::{AsyncBody, HttpClient};
use native_osscode_registry::{HttpError, HttpGet};
use url::{Host, Url};

/// Redirects followed for one request.
const MAX_REDIRECTS: usize = 5;
/// A server that says nothing for this long is given up on.
const STALL: Duration = Duration::from_secs(30);
/// No download takes longer than this.
const TOTAL: Duration = Duration::from_secs(15 * 60);

/// `HttpGet` over [`HttpClient`]: blocking, so it runs on a background
/// thread (see `install_extension`).
///
/// The URLs come from a registry's answers, which a hostile registry
/// controls, and redirects come from wherever those lead. Every hop, the
/// first request and each redirect, is checked here: `https` only, and not
/// to this machine or its private network. (A host name that resolves to
/// such an address is not caught.) The one exception is the registry the
/// person configured themselves: its own host.
pub struct EditorHttp {
    client: Arc<dyn HttpClient>,
    executor: BackgroundExecutor,
    /// The host of a registry the person configured; it may be local, and
    /// is the only local host that may be reached.
    configured_host: Option<String>,
}

impl EditorHttp {
    pub fn new(
        client: Arc<dyn HttpClient>,
        executor: BackgroundExecutor,
        configured_host: Option<String>,
    ) -> Self {
        Self {
            client,
            executor,
            configured_host: configured_host.map(|host| normalized(&host)),
        }
    }

    /// Whether `url` may be fetched.
    fn check(&self, url: &Url) -> Result<(), HttpError> {
        let host = url
            .host()
            .ok_or_else(|| HttpError::Other(format!("no host in {url}")))?;
        let name = match &host {
            Host::Domain(name) => normalized(name),
            other => other.to_string().trim_matches(['[', ']']).to_string(),
        };
        let configured = self.configured_host.as_deref() == Some(name.as_str());
        let scheme_ok = url.scheme() == "https" || (url.scheme() == "http" && configured);
        if !scheme_ok {
            return Err(HttpError::Other(format!("refusing {url}: not https")));
        }
        if !configured && is_local(&host) {
            return Err(HttpError::Other(format!(
                "refusing {name}: a local address (set CODOXA_OPENVSX_ENDPOINT to use a registry on this network)"
            )));
        }
        Ok(())
    }
}

impl HttpGet for EditorHttp {
    fn get(&self, url: &str, max_bytes: u64, sink: &mut dyn Write) -> Result<(), HttpError> {
        let mut current =
            Url::parse(url).map_err(|error| HttpError::Other(format!("{url:.80?}: {error}")))?;
        let deadline = Instant::now() + TOTAL;
        futures::executor::block_on(async {
            for _ in 0..=MAX_REDIRECTS {
                self.check(&current)?;
                // Redirects are followed here, not by the client, so that
                // each hop is checked.
                let request = self
                    .client
                    .get(current.as_str(), AsyncBody::default(), false);
                let mut response = within(&self.executor, STALL, request)
                    .await?
                    .map_err(|error| HttpError::Other(format!("{error:#}")))?;
                let status = response.status();
                if status.is_redirection() {
                    let location = response
                        .headers()
                        .get(LOCATION)
                        .and_then(|value| value.to_str().ok())
                        .ok_or_else(|| HttpError::Other("a redirect with no Location".into()))?;
                    current = current
                        .join(location)
                        .map_err(|error| HttpError::Other(format!("bad redirect: {error}")))?;
                    continue;
                }
                if !status.is_success() {
                    return Err(HttpError::Status(status.as_u16()));
                }
                let mut buffer = vec![0u8; 64 * 1024];
                let mut total = 0u64;
                loop {
                    if Instant::now() > deadline {
                        return Err(HttpError::Other("the download took too long".into()));
                    }
                    let count =
                        within(&self.executor, STALL, response.body_mut().read(&mut buffer))
                            .await?
                            .map_err(HttpError::Io)?;
                    if count == 0 {
                        return Ok(());
                    }
                    total += count as u64;
                    if total > max_bytes {
                        return Err(HttpError::TooLarge { limit: max_bytes });
                    }
                    sink.write_all(&buffer[..count]).map_err(HttpError::Io)?;
                }
            }
            Err(HttpError::Other("too many redirects".into()))
        })
    }
}

/// `future`'s output, or an error once `duration` passes.
async fn within<T>(
    executor: &BackgroundExecutor,
    duration: Duration,
    future: impl Future<Output = T>,
) -> Result<T, HttpError> {
    futures::pin_mut!(future);
    match select(future, executor.timer(duration)).await {
        Either::Left((output, _)) => Ok(output),
        Either::Right(_) => Err(HttpError::Other("the server stopped answering".into())),
    }
}

/// A host name as it is compared: lower case, without a trailing dot.
fn normalized(host: &str) -> String {
    host.trim_end_matches('.').to_ascii_lowercase()
}

fn is_local(host: &Host<&str>) -> bool {
    match host {
        Host::Domain(name) => {
            let name = normalized(name);
            name == "localhost" || name.ends_with(".localhost")
        }
        Host::Ipv4(address) => is_local_v4(address),
        Host::Ipv6(address) => is_local_v6(address),
    }
}

fn is_local_v4(address: &Ipv4Addr) -> bool {
    let [first, second, ..] = address.octets();
    address.is_loopback()
        || address.is_private()
        || address.is_link_local()
        || address.is_unspecified()
        || address.is_broadcast()
        // 0.0.0.0/8, "this network".
        || first == 0
        // 100.64.0.0/10, carrier-grade NAT.
        || (first == 100 && (64..128).contains(&second))
}

fn is_local_v6(address: &Ipv6Addr) -> bool {
    let segments = address.segments();
    let first = segments[0];
    // The IPv4 address an IPv6 one carries: `::ffff:a.b.c.d`, `::a.b.c.d` and
    // NAT64's `64:ff9b::a.b.c.d`.
    let embedded = address
        .to_ipv4_mapped()
        .or_else(|| address.to_ipv4())
        .or_else(|| {
            (segments[..6] == [0x64, 0xff9b, 0, 0, 0, 0]).then(|| {
                Ipv4Addr::new(
                    (segments[6] >> 8) as u8,
                    segments[6] as u8,
                    (segments[7] >> 8) as u8,
                    segments[7] as u8,
                )
            })
        });
    address.is_loopback()
        || address.is_unspecified()
        || (first & 0xfe00) == 0xfc00 // unique local
        || (first & 0xffc0) == 0xfe80 // link-local
        || embedded.is_some_and(|embedded| is_local_v4(&embedded))
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_client::{FakeHttpClient, Response};
    use std::sync::Mutex;

    fn refused(url: &str, cx: &gpui::TestAppContext) -> bool {
        let client: Arc<dyn HttpClient> = FakeHttpClient::with_200_response();
        EditorHttp::new(client, cx.executor(), None)
            .check(&Url::parse(url).unwrap())
            .is_err()
    }

    #[gpui::test]
    fn addresses_on_this_machine_or_its_network_are_refused_in_every_notation(
        cx: &mut gpui::TestAppContext,
    ) {
        for url in [
            "https://localhost/x",
            "https://localhost./x",
            "https://LOCALHOST./x",
            "https://app.localhost/x",
            "https://a.localhost./x",
            "https://127.0.0.1/x",
            "https://127.0.0.1./x",
            "https://127.1/x",
            "https://2130706433/x",
            "https://0x7f.0.0.1/x",
            "https://017700000001/x",
            "https://127.1.2.3:8443/x",
            "https://10.0.0.5/x",
            "https://10.1/x",
            "https://192.168.1.1/x",
            "https://172.16.0.1/x",
            "https://169.254.169.254/latest/meta-data",
            "https://100.64.0.1/x",
            "https://0.0.0.0/x",
            "https://0/x",
            "https://0.1.2.3/x",
            "https://[::1]/x",
            "https://[fe80::1]/x",
            "https://[fd00::1]/x",
            "https://[::ffff:10.0.0.1]/x",
            "https://[::ffff:7f00:1]/x",
            "https://[::127.0.0.1]/x",
            "https://[64:ff9b::7f00:1]/x",
            "https://[64:ff9b::a9fe:a9fe]/x",
            "http://example.com/x",
        ] {
            assert!(refused(url, cx), "{url}");
        }
    }

    #[gpui::test]
    fn public_addresses_and_names_pass(cx: &mut gpui::TestAppContext) {
        for url in [
            "https://open-vsx.org/api/a/b",
            "https://openvsx.eclipsecontent.org/x",
            "https://8.8.8.8/x",
            "https://[2606:4700::1111]/x",
            "https://100.63.0.1/x",
            "https://172.32.0.1/x",
            "https://127.0.0.1.evil.com/x",
            "https://[64:ff9b::808:808]/x",
        ] {
            assert!(!refused(url, cx), "{url}");
        }
    }

    #[gpui::test]
    fn the_registry_the_person_configured_may_be_local_but_nothing_else_is(
        cx: &mut gpui::TestAppContext,
    ) {
        let client: Arc<dyn HttpClient> = FakeHttpClient::with_200_response();
        let editor = EditorHttp::new(client, cx.executor(), Some("Registry.Lan.".into()));
        assert!(
            editor
                .check(&Url::parse("http://registry.lan/api").unwrap())
                .is_ok()
        );
        assert!(
            editor
                .check(&Url::parse("https://registry.lan/api").unwrap())
                .is_ok()
        );
        // Its host only, and plain http only for it.
        assert!(
            editor
                .check(&Url::parse("https://other.localhost/api").unwrap())
                .is_err()
        );
        assert!(
            editor
                .check(&Url::parse("https://10.0.0.5/api").unwrap())
                .is_err()
        );
        assert!(
            editor
                .check(&Url::parse("http://open-vsx.org/api").unwrap())
                .is_err()
        );
    }

    /// A client that answers from a table: url -> (status, location, body).
    fn serving(
        table: Vec<(&'static str, u16, Option<&'static str>, &'static str)>,
    ) -> (Arc<dyn HttpClient>, Arc<Mutex<Vec<String>>>) {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let log = asked.clone();
        let client = FakeHttpClient::create(move |request| {
            let url = request.uri().to_string();
            // This client does not follow redirects itself, so a request that
            // lets the client do it is the one to catch: the hops would go
            // unchecked.
            let leaves_redirects_to_us = matches!(
                request.extensions().get::<http_client::RedirectPolicy>(),
                Some(http_client::RedirectPolicy::NoFollow)
            );
            log.lock().unwrap().push(if leaves_redirects_to_us {
                url.clone()
            } else {
                format!("{url} (client follows redirects)")
            });
            let found = table.iter().find(|(known, ..)| *known == url).cloned();
            async move {
                let (status, location, body) = found
                    .map_or((404, None, ""), |(_, status, location, body)| {
                        (status, location, body)
                    });
                let mut response = Response::builder().status(status);
                if let Some(location) = location {
                    response = response.header("Location", location);
                }
                Ok(response.body(body.into()).unwrap())
            }
        });
        (client, asked)
    }

    fn fetch(
        client: Arc<dyn HttpClient>,
        url: &str,
        cx: &gpui::TestAppContext,
    ) -> Result<String, HttpError> {
        let mut out = Vec::new();
        EditorHttp::new(client, cx.executor(), None).get(url, 1000, &mut out)?;
        Ok(String::from_utf8(out).unwrap())
    }

    #[gpui::test]
    fn redirects_are_followed_and_each_hop_is_checked(cx: &mut gpui::TestAppContext) {
        // To another public host, with a relative Location too.
        let (client, asked) = serving(vec![
            (
                "https://a.example/start",
                302,
                Some("https://cdn.example/file"),
                "",
            ),
            ("https://cdn.example/file", 301, Some("/final"), ""),
            ("https://cdn.example/final", 200, None, "the file"),
        ]);
        assert_eq!(
            fetch(client, "https://a.example/start", cx).unwrap(),
            "the file"
        );
        let asked = asked.lock().unwrap();
        assert_eq!(asked.len(), 3);
        assert!(
            asked.iter().all(|url| !url.contains("client follows")),
            "{asked:?}"
        );

        // To the metadata service, or to plain http: refused before it is asked.
        for target in [
            "http://169.254.169.254/latest",
            "https://169.254.169.254/latest",
            "https://127.1/x",
            "http://cdn.example/file",
        ] {
            let (client, asked) = serving(vec![("https://a.example/start", 302, Some(target), "")]);
            assert!(
                fetch(client, "https://a.example/start", cx).is_err(),
                "{target}"
            );
            assert_eq!(asked.lock().unwrap().len(), 1, "{target} was not asked for");
        }
    }

    #[gpui::test]
    fn a_loop_of_redirects_ends(cx: &mut gpui::TestAppContext) {
        let (client, asked) = serving(vec![
            ("https://a.example/a", 302, Some("https://a.example/b"), ""),
            ("https://a.example/b", 302, Some("https://a.example/a"), ""),
        ]);
        assert!(fetch(client, "https://a.example/a", cx).is_err());
        assert_eq!(asked.lock().unwrap().len(), MAX_REDIRECTS + 1);
    }

    #[gpui::test]
    fn statuses_and_oversize_bodies_are_reported(cx: &mut gpui::TestAppContext) {
        let (client, _) = serving(vec![("https://a.example/gone", 404, None, "")]);
        assert!(matches!(
            fetch(client, "https://a.example/gone", cx),
            Err(HttpError::Status(404))
        ));
        let big: &'static str = Box::leak("x".repeat(2000).into_boxed_str());
        let (client, _) = serving(vec![("https://a.example/big", 200, None, big)]);
        assert!(matches!(
            fetch(client, "https://a.example/big", cx),
            Err(HttpError::TooLarge { .. })
        ));
    }
}
