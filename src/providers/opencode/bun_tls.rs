use std::sync::LazyLock;
use std::time::Duration;

use boring::ssl::{
    SslConnector, SslConnectorBuilder, SslMethod, SslSignatureAlgorithm, SslVerifyMode,
};
use boring::x509::X509;
use boring::x509::store::{X509Store, X509StoreBuilder};
use bytes::Bytes;
use futures_util::StreamExt;
use http::{HeaderMap, Method, Uri};
use http_body_util::{BodyExt, Full};
use hyper_boring::HttpsConnector;
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::{TokioExecutor, TokioTimer};

use super::client::OpenCodeResponse;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

type BunClient = Client<HttpsConnector<HttpConnector>, Full<Bytes>>;

static CLIENT: LazyLock<Result<BunClient, String>> = LazyLock::new(build_client);

fn build_client() -> Result<BunClient, String> {
    let ssl = bun_ssl_connector()?;
    let mut http = HttpConnector::new();
    http.enforce_http(false);
    http.set_nodelay(true);
    http.set_connect_timeout(Some(CONNECT_TIMEOUT));
    let connector = HttpsConnector::with_connector(http, ssl)
        .map_err(|error| format!("Bun TLS connector failed: {error}"))?;
    let mut builder = Client::builder(TokioExecutor::new());
    builder.pool_timer(TokioTimer::new());
    Ok(builder.build(connector))
}

/// Sends one HTTPS request with the client hello Bun's fetch produces.
///
/// OpenCode Zen's free tier rejects other TLS fingerprints with a 429 before
/// the request body is read. The cipher order comes from BoringSSL's
/// `SslConnector` defaults; the extension order comes from this builder, which
/// matches Bun 1.4's HTTP/1.1 client hello field for field.
pub(super) async fn post(
    url: &reqwest::Url,
    headers: HeaderMap,
    body: Vec<u8>,
) -> Result<OpenCodeResponse, String> {
    let client = CLIENT.as_ref().map_err(Clone::clone)?;
    let uri: Uri = url
        .as_str()
        .parse()
        .map_err(|error| format!("Bun TLS request URI failed: {error}"))?;
    let mut request = http::Request::builder()
        .method(Method::POST)
        .uri(uri)
        .body(Full::new(Bytes::from(body)))
        .map_err(|error| format!("Bun TLS request failed: {error}"))?;
    *request.headers_mut() = headers;
    let response = client
        .request(request)
        .await
        .map_err(|error| format!("Bun TLS request failed: {error}"))?;
    let status = response.status();
    let headers = response.headers().clone();
    let stream = Box::pin(
        response
            .into_body()
            .into_data_stream()
            .map(|chunk| chunk.map_err(|_| ())),
    );
    Ok(OpenCodeResponse::from_parts(status, headers, stream))
}

fn bun_ssl_connector() -> Result<SslConnectorBuilder, String> {
    let mut ssl = SslConnector::builder(SslMethod::tls())
        .map_err(|error| format!("Bun TLS setup failed: {error}"))?;
    ssl.set_verify(SslVerifyMode::PEER);
    ssl.set_cert_store(root_store()?);
    ssl.set_alpn_protos(b"\x08http/1.1")
        .map_err(|error| format!("Bun TLS ALPN setup failed: {error}"))?;
    ssl.enable_ocsp_stapling();
    ssl.enable_signed_cert_timestamps();
    ssl.set_curves_list("X25519MLKEM768:X25519:P-256:P-384")
        .map_err(|error| format!("Bun TLS curve setup failed: {error}"))?;
    ssl.set_verify_algorithm_prefs(&[
        SslSignatureAlgorithm::ECDSA_SECP256R1_SHA256,
        SslSignatureAlgorithm::RSA_PSS_RSAE_SHA256,
        SslSignatureAlgorithm::RSA_PKCS1_SHA256,
        SslSignatureAlgorithm::ECDSA_SECP384R1_SHA384,
        SslSignatureAlgorithm::RSA_PSS_RSAE_SHA384,
        SslSignatureAlgorithm::RSA_PKCS1_SHA384,
        SslSignatureAlgorithm::RSA_PSS_RSAE_SHA512,
        SslSignatureAlgorithm::RSA_PKCS1_SHA512,
        SslSignatureAlgorithm::ED25519,
        SslSignatureAlgorithm::ECDSA_SECP521R1_SHA512,
        SslSignatureAlgorithm::RSA_PKCS1_SHA1,
    ])
    .map_err(|error| format!("Bun TLS signature setup failed: {error}"))?;
    Ok(ssl)
}

fn root_store() -> Result<X509Store, String> {
    let mut store =
        X509StoreBuilder::new().map_err(|error| format!("Bun TLS root store failed: {error}"))?;
    let native = rustls_native_certs::load_native_certs();
    let mut added = 0usize;
    for cert in native.certs {
        let Ok(cert) = X509::from_der(cert.as_ref()) else {
            continue;
        };
        if store.add_cert(&cert).is_ok() {
            added += 1;
        }
    }
    if added == 0 {
        return Err("Bun TLS root store has no trusted certificates".to_string());
    }
    Ok(store.build())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bun_tls_connector_builds() {
        bun_ssl_connector().expect("Bun-compatible TLS connector");
    }
}
