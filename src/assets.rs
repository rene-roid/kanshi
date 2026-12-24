//! Serves the frontend.
//!
//! build.rs prepares every file: hashed, compressed, and baked into the
//! executable. index.html refers to the others as /static/<name>?v=<hash>, so
//! those can be cached forever and a returning phone downloads nothing but the
//! page itself, which it only revalidates.

use std::fs;
use std::io::Read;
use std::path::Path;

use crate::http::{Request, Response};

pub struct Asset {
    name: &'static str,
    etag: &'static str,
    gzipped: bool,
    body: &'static [u8],
}

include!(concat!(env!("OUT_DIR"), "/assets.rs"));

/// Everything the page needs comes from kanshi itself, so nothing else is
/// allowed to load, whatever a container or a file on the disk is called.
/// Styles are set from script, which counts as inline.
const POLICY: &str = "default-src 'self'; img-src 'self' data:; style-src 'self' 'unsafe-inline'; \
                      object-src 'none'; base-uri 'none'; form-action 'none'";

pub fn serve(req: &Request, dev: Option<&Path>, name: &str) -> Response {
    let mut r = match dev {
        Some(dir) => from_disk(dir, name),
        None => match ASSETS.iter().find(|a| a.name == name) {
            Some(a) => embedded(req, a),
            None => Response::error(404, "404 page not found"),
        },
    };
    if name == "index.html" {
        r.set("Content-Security-Policy", POLICY);
        r.set("Referrer-Policy", "no-referrer");
    }
    r
}

fn embedded(req: &Request, a: &Asset) -> Response {
    let not_modified = req.header("if-none-match").contains(&format!("\"{}\"", a.etag));
    let mut r = Response::new(if not_modified { 304 } else { 200 }, content_type(a.name), &[][..]);
    if !not_modified {
        if !a.gzipped {
            r.body = a.body.into();
        } else if req.accepts_gzip() {
            r.body = a.body.into();
            r.set("Content-Encoding", "gzip");
        } else {
            // Hardly any client lacks gzip, so the plain text is not carried
            // around for them but unpacked on request.
            let mut plain = Vec::new();
            let _ = flate2::read::GzDecoder::new(a.body).read_to_end(&mut plain);
            r.body = plain.into();
        }
    }
    let forever = req.param("v") == a.etag;
    r.set("Cache-Control", if forever { "public, max-age=31536000, immutable" } else { "no-cache" });
    r.set("Vary", "Accept-Encoding");
    // Weak, because the compressed and plain bodies share it.
    r.set("ETag", format!("W/\"{}\"", a.etag));
    r
}

/// Reads from KANSHI_WEB_DIR on every request, so an edit shows up on the next
/// reload.
fn from_disk(dir: &Path, name: &str) -> Response {
    let plain_name = !name.is_empty() && !name.contains(['/', '\\', ':']) && name != "..";
    match plain_name.then(|| fs::read(dir.join(name))) {
        Some(Ok(body)) => {
            let mut r = Response::new(200, content_type(name), body);
            r.set("Cache-Control", "no-store");
            r
        }
        _ => Response::error(404, "404 page not found"),
    }
}

fn content_type(name: &str) -> &'static str {
    match name.rsplit('.').next().unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" => "text/javascript; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn get(url: &str, name: &str, headers: &[(&str, &str)]) -> Response {
        serve(&Request::new("GET", url, headers, ""), None, name)
    }
    fn header<'a>(r: &'a Response, name: &str) -> &'a str {
        r.headers.iter().find(|(n, _)| *n == name).map_or("", |(_, v)| v)
    }

    #[test]
    fn the_page_links_to_files_that_can_be_cached_forever() {
        let page = get("/", "index.html", &[]);
        let html = String::from_utf8(page.body.into_owned()).unwrap();
        let links: Vec<&str> = html.split("\"/static/").skip(1).map(|l| l.split('"').next().unwrap()).collect();
        assert!(links.len() >= 4, "{links:?}");
        for link in links {
            let (name, _) = link.split_once("?v=").expect(link);
            let r = get(&format!("/static/{link}"), name, &[("Accept-Encoding", "gzip")]);
            assert_eq!(r.status, 200, "{link}");
            assert!(header(&r, "Cache-Control").contains("immutable"), "{link}");
            assert_ne!(header(&r, "Content-Type"), "application/octet-stream", "{link}");
        }
    }

    #[test]
    fn an_unchanged_page_is_not_sent_again() {
        let etag = header(&get("/", "index.html", &[]), "ETag").to_string();
        let r = get("/", "index.html", &[("If-None-Match", &etag)]);
        assert_eq!((r.status, r.body.len()), (304, 0));
        assert_eq!(header(&r, "Cache-Control"), "no-cache");
    }

    #[test]
    fn nothing_but_the_frontend_is_served() {
        assert_eq!(get("/static/x", "../Cargo.toml", &[]).status, 404);
        let r = serve(&Request::new("GET", "/", &[], ""), Some(Path::new("web")), "../Cargo.toml");
        assert_eq!(r.status, 404);
        let r = serve(&Request::new("GET", "/", &[], ""), Some(Path::new("web")), "app.js");
        assert_eq!((r.status, header(&r, "Cache-Control")), (200, "no-store"));
    }
}
