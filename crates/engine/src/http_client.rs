//! The shared https client: platform roots, redirects (https never downgraded), `Range` resume
//! of a `.part` and sha256 helpers. Used by the worker, the karaoke model fetch and the nodes.
use bytes::Bytes;
use http_body_util::Full;
use hyper::{Request, StatusCode, Uri};
use hyper_rustls::HttpsConnector;
use hyper_util::client::legacy::{Client as HyperClient, connect::HttpConnector};
use hyper_util::rt::TokioExecutor;
use std::path::Path;
use std::time::Duration;
use tokio::io::AsyncReadExt;

pub type Client = HyperClient<HttpsConnector<HttpConnector>, Full<Bytes>>;

const MAX_REDIRECTS: usize = 5;
/// A download that moves no byte for this long is given up.
pub(crate) const STALL: Duration = Duration::from_secs(60);

/// Why a file's transfer failed: `Broken` keeps the part file for a resume.
pub(crate) enum Fetch {
    Broken(String),
    Bad(String),
}

/// The hash and length of what an earlier transfer left in `part`, to continue from.
pub(crate) async fn resume(part: &Path, size: u64) -> (ring::digest::Context, u64) {
    let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
    let Ok(mut file) = tokio::fs::File::open(part).await else {
        return (hash, 0);
    };
    let (mut buf, mut got) = (vec![0u8; 1 << 20], 0u64);
    loop {
        match file.read(&mut buf).await {
            Ok(0) if got < size => return (hash, got),
            Ok(n) if n > 0 && got + (n as u64) < size => {
                hash.update(&buf[..n]);
                got += n as u64;
            }
            _ => return (ring::digest::Context::new(&ring::digest::SHA256), 0),
        }
    }
}

pub(crate) fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// http and https with the platform's roots: a worker outside the LAN reaches its host over https.
pub fn client() -> Client {
    client_with_connect_timeout(None)
}

/// [`client`] whose connection attempts give up after `connect`.
pub fn client_with_connect_timeout(connect: Option<Duration>) -> Client {
    let mut http = HttpConnector::new();
    http.enforce_http(false);
    http.set_connect_timeout(connect);
    let tls = crate::tls_builder().https_or_http().enable_http1();
    HyperClient::builder(TokioExecutor::new()).build(tls.wrap_connector(http))
}

/// The body of `url` after its redirects (the same scheme rules for every hop).
/// From `from` when the server honours the range (`true`); a network or server failure is
/// `Broken`, a refusal of the file `Bad`.
pub(crate) async fn open(
    client: &Client,
    url: &str,
    from: u64,
) -> Result<(hyper::body::Incoming, bool), Fetch> {
    let mut url = url.to_string();
    for _ in 0..=MAX_REDIRECTS {
        let uri: Uri = url
            .parse()
            .map_err(|e| Fetch::Bad(format!("bad url {url}: {e}")))?;
        let mut req = Request::get(uri.clone()).header(
            "user-agent",
            concat!("fliks-engine/", env!("CARGO_PKG_VERSION")),
        );
        if from > 0 {
            req = req.header(hyper::header::RANGE, format!("bytes={from}-"));
        }
        let req = req
            .body(Full::new(Bytes::new()))
            .map_err(|e| Fetch::Bad(e.to_string()))?;
        let res = tokio::time::timeout(STALL, client.request(req))
            .await
            .map_err(|_| Fetch::Broken(format!("{url} did not answer")))?
            .map_err(|e| Fetch::Broken(format!("{url}: {e}")))?;
        let status = res.status();
        if status.is_redirection() {
            let to = res
                .headers()
                .get(hyper::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| Fetch::Bad(format!("{url}: redirect without a location")))?;
            let next = absolute(&uri, to).map_err(Fetch::Bad)?;
            if uri.scheme_str() == Some("https") && next.starts_with("http://") {
                return Err(Fetch::Bad(format!("{url}: redirect to http refused")));
            }
            url = next;
            continue;
        }
        let partial = from > 0 && status == StatusCode::PARTIAL_CONTENT;
        if status != StatusCode::OK && !partial {
            let why = format!("{url}: HTTP {status}");
            return Err(
                if status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS {
                    Fetch::Broken(why)
                } else {
                    Fetch::Bad(why)
                },
            );
        }
        return Ok((res.into_body(), partial));
    }
    Err(Fetch::Bad("too many redirects".into()))
}

/// `location` resolved against the request it answers.
fn absolute(base: &Uri, location: &str) -> Result<String, String> {
    if location.starts_with("http://") || location.starts_with("https://") {
        return Ok(location.into());
    }
    let (scheme, auth) = base
        .scheme_str()
        .zip(base.authority())
        .ok_or("redirect from a relative url")?;
    if location.starts_with('/') {
        return Ok(format!("{scheme}://{auth}{location}"));
    }
    let dir = base.path().rsplit_once('/').map_or("", |(d, _)| d);
    Ok(format!("{scheme}://{auth}{dir}/{location}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_redirect_resolves_against_its_request() {
        let base: Uri = "https://a.test/x/y.bin?q=1".parse().unwrap();
        assert_eq!(absolute(&base, "/z").unwrap(), "https://a.test/z");
        assert_eq!(absolute(&base, "z.bin").unwrap(), "https://a.test/x/z.bin");
        assert_eq!(
            absolute(&base, "http://b.test/c").unwrap(),
            "http://b.test/c"
        );
    }
}
