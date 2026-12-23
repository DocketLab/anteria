//! The Anteria logo and favicon, served from the binary so the pages still load nothing from
//! elsewhere. The files are in `assets/brand/` (the DocketLab website keeps a copy of the logo).
//!
//! Both the full app and the startup app (unlock and setup pages) serve them, so the logo
//! shows on every page, the locked server's included.

use axum::{
    extract::Path,
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Router,
};
use maud::{html, Html as Markup};

/// The logo, blue on transparent, for light backgrounds.
const LOGO: &[u8] = include_bytes!("../../assets/brand/logo.png");
/// The logo in a lighter blue, for dark backgrounds.
const LOGO_DARK: &[u8] = include_bytes!("../../assets/brand/logo-dark.png");
/// The browser tab icon (16, 32 and 48 px).
const FAVICON: &[u8] = include_bytes!("../../assets/brand/favicon.ico");

/// The logo's width and height in CSS pixels where it sits next to the name (the files are
/// 152 × 144, for sharp rendering on high-density screens).
pub(super) const SIZE: (u32, u32) = (21, 20);

/// The link to `file` (`logo.png`, `logo-dark.png` or `favicon.ico`) with a tag of its content
/// (`?v=` and the first 8 hex digits of its SHA-256). Browsers keep the files for a day; a new
/// logo gets a new link, so they fetch it at once. The tags are computed once, on first use.
pub(super) fn url(file: &str) -> String {
    static VERSIONS: std::sync::LazyLock<[(&str, String); 3]> = std::sync::LazyLock::new(|| {
        use sha2::Digest;
        let tag = |b: &[u8]| hex::encode(&sha2::Sha256::digest(b)[..4]);
        [("logo.png", tag(LOGO)), ("logo-dark.png", tag(LOGO_DARK)), ("favicon.ico", tag(FAVICON))]
    });
    let dir = if file == "favicon.ico" { "/" } else { "/brand/" };
    match VERSIONS.iter().find(|(n, _)| *n == file) {
        Some((_, v)) => format!("{dir}{file}?v={v}"),
        None => format!("{dir}{file}"),
    }
}

/// The routes of the logo files and the favicon, for any router's state.
pub(super) fn routes<S: Clone + Send + Sync + 'static>() -> Router<S> {
    Router::new().route("/brand/{file}", get(file)).route("/favicon.ico", get(favicon))
}

/// `GET /brand/{file}`: `logo.png` or `logo-dark.png` (any `?v=` tag is ignored).
async fn file(Path(file): Path<String>) -> Response {
    let bytes = match file.as_str() {
        "logo.png" => LOGO,
        "logo-dark.png" => LOGO_DARK,
        _ => return (StatusCode::NOT_FOUND, "No such file.").into_response(),
    };
    ([(header::CONTENT_TYPE, "image/png"), (header::CACHE_CONTROL, "public, max-age=86400")], bytes)
        .into_response()
}

/// `GET /favicon.ico`.
async fn favicon() -> Response {
    (
        [(header::CONTENT_TYPE, "image/x-icon"), (header::CACHE_CONTROL, "public, max-age=86400")],
        FAVICON,
    )
        .into_response()
}

/// The logo for the admin pages, which are always dark. Decorative: the name follows it.
pub(super) fn admin_logo() -> Markup {
    html! { img src=(url("logo-dark.png")) alt="" width=(SIZE.0) height=(SIZE.1); }
}
