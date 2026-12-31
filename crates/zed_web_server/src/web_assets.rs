use std::{
    borrow::Cow,
    io::ErrorKind,
    path::{Component, Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context as _, Result};
use axum::{
    body::{Body, boxed},
    extract::State,
    http::{HeaderMap, HeaderValue, StatusCode, Uri, header},
    response::{IntoResponse as _, Response},
};

const INDEX: &str = "index.html";
const DEFAULT_DIRECTORY: &str = "web/dist";
const IMMUTABLE: HeaderValue = HeaderValue::from_static("public, max-age=31536000, immutable");
/// Otherwise, browsers may reuse an `index.html` that refers to files of an earlier build.
const REVALIDATE: HeaderValue = HeaderValue::from_static("no-cache");
/// The length of the hashes that Trunk adds to file names.
const HASH_LENGTH: usize = 16;

#[cfg(feature = "embed-web")]
#[derive(rust_embed::RustEmbed)]
#[folder = "../../web/dist"]
#[exclude = ".*"]
#[allow_missing = true]
struct EmbeddedClient;

#[cfg(feature = "embed-web")]
type GetEmbeddedFile = fn(&str) -> Option<rust_embed::EmbeddedFile>;

/// The output of `trunk build`, optionally with `.br` and `.gz` siblings.
pub enum WebAssets {
    Directory(PathBuf),
    #[cfg(feature = "embed-web")]
    Embedded(GetEmbeddedFile),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Encoding {
    Brotli,
    Gzip,
}

impl Encoding {
    const BY_PREFERENCE: [Self; 2] = [Self::Brotli, Self::Gzip];

    fn name(self) -> &'static str {
        match self {
            Self::Brotli => "br",
            Self::Gzip => "gzip",
        }
    }

    fn file_suffix(self) -> &'static str {
        match self {
            Self::Brotli => ".br",
            Self::Gzip => ".gz",
        }
    }
}

impl WebAssets {
    /// Without a directory, this prefers the files that are part of this binary.
    pub fn new(directory: Option<PathBuf>) -> Self {
        match directory {
            Some(directory) => Self::Directory(directory),
            #[cfg(feature = "embed-web")]
            None => Self::Embedded(EmbeddedClient::get),
            #[cfg(not(feature = "embed-web"))]
            None => Self::Directory(DEFAULT_DIRECTORY.into()),
        }
    }

    pub async fn warn_if_missing(&self) {
        let problem = match self.read(INDEX).await {
            Ok(Some(_)) => return,
            Ok(None) => "it has no index.html".to_string(),
            Err(error) => format!("{error:#}"),
        };
        match self {
            Self::Directory(directory) => log::warn!(
                "cannot serve the client from {}, because {problem}; run `trunk build` in `web/` \
                 first",
                directory.display()
            ),
            #[cfg(feature = "embed-web")]
            Self::Embedded(_) => log::warn!(
                "cannot serve the embedded client, because {problem}; run `trunk build` in `web/` \
                 before building this binary, or pass --dist-dir {DEFAULT_DIRECTORY}"
            ),
        }
    }

    async fn read(&self, name: &str) -> Result<Option<Cow<'static, [u8]>>> {
        let is_plain = Path::new(name)
            .components()
            .all(|component| matches!(component, Component::Normal(_)));
        if !is_plain {
            return Ok(None);
        }
        match self {
            Self::Directory(directory) => {
                let path = directory.join(name);
                match tokio::fs::read(&path).await {
                    Ok(content) => Ok(Some(content.into())),
                    Err(error)
                        if matches!(
                            error.kind(),
                            ErrorKind::NotFound
                                | ErrorKind::IsADirectory
                                | ErrorKind::NotADirectory
                                | ErrorKind::InvalidFilename
                                | ErrorKind::InvalidInput
                        ) =>
                    {
                        Ok(None)
                    }
                    Err(error) => {
                        Err(error).with_context(|| format!("could not read {}", path.display()))
                    }
                }
            }
            #[cfg(feature = "embed-web")]
            Self::Embedded(get) => Ok(get(name).map(|file| file.data)),
        }
    }

    async fn respond(&self, path: &str, request_headers: &HeaderMap) -> Result<Response> {
        let name = match path.trim_start_matches('/') {
            "" => INDEX,
            name => name,
        };
        let mut encoded = None;
        for encoding in Encoding::BY_PREFERENCE {
            if accepts(request_headers, encoding)
                && let Some(content) = self
                    .read(&format!("{name}{}", encoding.file_suffix()))
                    .await?
            {
                encoded = Some((encoding, content));
                break;
            }
        }
        let (encoding, content) = match encoded {
            Some((encoding, content)) => (Some(encoding), content),
            None => match self.read(name).await? {
                Some(content) => (None, content),
                None => return Ok(StatusCode::NOT_FOUND.into_response()),
            },
        };

        let mut response = Response::new(boxed(Body::from(content)));
        let headers = response.headers_mut();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static(content_type(name)),
        );
        headers.insert(
            header::CACHE_CONTROL,
            if is_hashed(name) {
                IMMUTABLE
            } else {
                REVALIDATE
            },
        );
        headers.insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
        headers.insert(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        );
        if let Some(encoding) = encoding {
            headers.insert(
                header::CONTENT_ENCODING,
                HeaderValue::from_static(encoding.name()),
            );
        }
        Ok(response)
    }
}

/// There are no routes in the client, so every path other than `/` has to be a file.
pub async fn serve(State(assets): State<Arc<WebAssets>>, uri: Uri, headers: HeaderMap) -> Response {
    match assets.respond(uri.path(), &headers).await {
        Ok(response) => response,
        Err(error) => {
            log::error!("could not serve {}: {error:#}", uri.path());
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

fn accepts(headers: &HeaderMap, encoding: Encoding) -> bool {
    headers
        .get_all(header::ACCEPT_ENCODING)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|entry| {
            let mut parts = entry.split(';').map(str::trim);
            parts
                .next()
                .is_some_and(|name| name.eq_ignore_ascii_case(encoding.name()))
                && !parts
                    .filter_map(|parameter| parameter.split_once('='))
                    .filter(|(name, _)| name.trim().eq_ignore_ascii_case("q"))
                    .any(|(_, quality)| quality.trim().parse() == Ok(0.0))
        })
}

fn content_type(name: &str) -> &'static str {
    let extension = Path::new(name)
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default();
    match extension {
        "css" => "text/css; charset=utf-8",
        "html" => "text/html; charset=utf-8",
        "ico" => "image/x-icon",
        "js" => "application/javascript",
        "json" | "map" => "application/json",
        "png" => "image/png",
        "svg" => "image/svg+xml",
        "txt" => "text/plain; charset=utf-8",
        "wasm" => "application/wasm",
        "webmanifest" => "application/manifest+json",
        "woff2" => "font/woff2",
        _ => "application/octet-stream",
    }
}

/// Whether the name changes with the content, as in `zed_web-0123456789abcdef_bg.wasm`.
fn is_hashed(name: &str) -> bool {
    Path::new(name)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .and_then(|stem| stem.rsplit_once('-'))
        .map(|(_, suffix)| suffix.strip_suffix("_bg").unwrap_or(suffix))
        .is_some_and(|hash| {
            hash.len() == HASH_LENGTH && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::HttpBody as _;

    const WASM: &str = "zed_web-0123456789abcdef_bg.wasm";
    const SCRIPT: &str = "zed_web-fedcba9876543210.js";
    const FILES: &[(&str, &str)] = &[
        ("index.html", "index"),
        ("index.html.br", "index as brotli"),
        ("manifest.webmanifest", "{}"),
        ("sw.js", "worker"),
        ("zed_web-0123456789abcdef_bg.wasm", "wasm"),
        ("zed_web-0123456789abcdef_bg.wasm.br", "wasm as brotli"),
        ("zed_web-0123456789abcdef_bg.wasm.gz", "wasm as gzip"),
        ("zed_web-fedcba9876543210.js", "script"),
        ("zed_web-fedcba9876543210.js.gz", "script as gzip"),
        ("icons/icon-192.png", "icon"),
    ];

    struct Reply {
        status: StatusCode,
        headers: HeaderMap,
        body: String,
    }

    impl Reply {
        fn header(&self, name: header::HeaderName) -> Option<&str> {
            self.headers.get(name)?.to_str().ok()
        }
    }

    async fn request(assets: &WebAssets, path: &str, accept_encoding: &str) -> Reply {
        let mut request_headers = HeaderMap::new();
        request_headers.insert(
            header::ACCEPT_ENCODING,
            HeaderValue::from_str(accept_encoding).expect("header value"),
        );
        let response = assets
            .respond(path, &request_headers)
            .await
            .expect("response");
        let (parts, mut body) = response.into_parts();
        let mut content = Vec::new();
        while let Some(chunk) = body.data().await {
            content.extend_from_slice(&chunk.expect("chunk"));
        }
        Reply {
            status: parts.status,
            headers: parts.headers,
            body: String::from_utf8(content).expect("text"),
        }
    }

    async fn check_assets(assets: &WebAssets) {
        for (path, accept_encoding, body, encoding, content_type) in [
            (
                WASM,
                "gzip, deflate, br",
                "wasm as brotli",
                Some("br"),
                "application/wasm",
            ),
            (
                WASM,
                "gzip",
                "wasm as gzip",
                Some("gzip"),
                "application/wasm",
            ),
            (
                WASM,
                "br;q=0, gzip;q=0.5",
                "wasm as gzip",
                Some("gzip"),
                "application/wasm",
            ),
            (WASM, "", "wasm", None, "application/wasm"),
            (WASM, "zstd", "wasm", None, "application/wasm"),
            (
                SCRIPT,
                "br, gzip",
                "script as gzip",
                Some("gzip"),
                "application/javascript",
            ),
            (SCRIPT, "br", "script", None, "application/javascript"),
        ] {
            let reply = request(assets, &format!("/{path}"), accept_encoding).await;
            let description = format!("{path} with {accept_encoding:?}");
            assert_eq!(reply.status, StatusCode::OK, "{description}");
            assert_eq!(reply.body, body, "{description}");
            assert_eq!(
                reply.header(header::CONTENT_ENCODING),
                encoding,
                "{description}"
            );
            assert_eq!(reply.header(header::CONTENT_TYPE), Some(content_type));
            assert_eq!(reply.header(header::VARY), Some("Accept-Encoding"));
            assert_eq!(
                reply.header(header::CACHE_CONTROL),
                Some("public, max-age=31536000, immutable")
            );
        }

        for (path, body, content_type) in [
            ("/", "index as brotli", "text/html; charset=utf-8"),
            ("/index.html", "index as brotli", "text/html; charset=utf-8"),
            ("/manifest.webmanifest", "{}", "application/manifest+json"),
            ("/sw.js", "worker", "application/javascript"),
            ("/icons/icon-192.png", "icon", "image/png"),
        ] {
            let reply = request(assets, path, "br").await;
            assert_eq!(reply.status, StatusCode::OK, "{path}");
            assert_eq!(reply.body, body, "{path}");
            assert_eq!(reply.header(header::CONTENT_TYPE), Some(content_type));
            assert_eq!(reply.header(header::CACHE_CONTROL), Some("no-cache"));
        }

        for path in [
            "/does-not-exist.wasm",
            "/zed_web-0000000000000000.js",
            "/some/route",
            "/icons",
            "/icons/",
            "/../Cargo.toml",
            "/%2e%2e/Cargo.toml",
            "/icons/../../Cargo.toml",
        ] {
            let reply = request(assets, path, "br, gzip").await;
            assert_eq!(reply.status, StatusCode::NOT_FOUND, "{path}");
            assert_eq!(reply.header(header::CONTENT_ENCODING), None, "{path}");
        }
    }

    #[tokio::test]
    async fn test_assets_from_directory() {
        let directory = tempfile::tempdir().expect("directory");
        for (name, content) in FILES {
            let path = directory.path().join(name);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("parent directory");
            std::fs::write(path, content).expect("file");
        }
        check_assets(&WebAssets::new(Some(directory.path().to_path_buf()))).await;
    }

    #[cfg(feature = "embed-web")]
    #[tokio::test]
    async fn test_embedded_assets() {
        fn get(name: &str) -> Option<rust_embed::EmbeddedFile> {
            FILES
                .iter()
                .find(|(file_name, _)| *file_name == name)
                .map(|(_, content)| rust_embed::EmbeddedFile {
                    data: content.as_bytes().into(),
                    metadata: rust_embed::Metadata::__rust_embed_new([0; 32], None, None),
                })
        }
        check_assets(&WebAssets::Embedded(get)).await;
        assert!(matches!(WebAssets::new(None), WebAssets::Embedded(_)));
        assert!(matches!(
            WebAssets::new(Some("dist".into())),
            WebAssets::Directory(_)
        ));
    }

    #[test]
    fn test_hashed_names() {
        assert!(is_hashed(WASM));
        assert!(is_hashed(SCRIPT));
        assert!(is_hashed("style-0123456789abcdef.css"));
        for name in [
            "sw.js",
            "index.html",
            "icons/icon-192.png",
            "snippets/crate-0123456789abcdef/inline0.js",
            "service-worker.js",
        ] {
            assert!(!is_hashed(name), "{name}");
        }
    }
}
