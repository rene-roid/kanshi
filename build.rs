//! Prepares the frontend at compile time: every file is hashed for its ETag
//! and cache-busting URL and gzipped at the highest level, so a request costs
//! a copy out of the executable and startup costs nothing.

use std::fmt::Write as _;
use std::io::Write as _;
use std::path::Path;
use std::{env, fs};

fn main() {
    println!("cargo:rerun-if-changed=web");
    println!("cargo:rerun-if-env-changed=KANSHI_VERSION");
    let out = env::var("OUT_DIR").unwrap();
    let out = Path::new(&out);

    let mut files: Vec<(String, Vec<u8>)> = fs::read_dir("web")
        .expect("web/ is missing")
        .map(|e| e.unwrap())
        .filter(|e| e.file_type().unwrap().is_file())
        .map(|e| (e.file_name().into_string().unwrap(), fs::read(e.path()).unwrap()))
        .collect();
    files.sort();

    let index = files.iter().position(|f| f.0 == "index.html").expect("web/index.html is missing");
    let mut page = String::from_utf8(files[index].1.clone()).unwrap();
    for (name, body) in &files {
        page = page.replace(&format!("\"/static/{name}\""), &format!("\"/static/{name}?v={}\"", hash(body)));
    }
    files[index].1 = page.into_bytes();

    let mut code = String::from("pub static ASSETS: &[Asset] = &[\n");
    for (name, body) in &files {
        let gz = gzip(body);
        // A PNG does not get smaller, so it is kept and sent as it is.
        let small = gz.len() < body.len() * 9 / 10;
        fs::write(out.join(name), if small { &gz } else { body }).unwrap();
        writeln!(
            code,
            "    Asset {{ name: {name:?}, etag: {:?}, gzipped: {small}, body: include_bytes!(concat!(env!(\"OUT_DIR\"), \"/\", {name:?})) }},",
            hash(body)
        )
        .unwrap();
    }
    code.push_str("];\n");
    fs::write(out.join("assets.rs"), code).unwrap();

    #[cfg(windows)]
    windows_resources(out);
}

/// FNV-1a: this only has to change when the file does.
fn hash(body: &[u8]) -> String {
    let h = body.iter().fold(0xcbf29ce484222325u64, |h, b| (h ^ *b as u64).wrapping_mul(0x100000001b3));
    format!("{h:016x}")
}

fn gzip(body: &[u8]) -> Vec<u8> {
    let mut w = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    w.write_all(body).unwrap();
    w.finish().unwrap()
}

/// The icon and version details Explorer shows for kanshi.exe. An .ico file
/// may hold a PNG as it is, behind a 22-byte header.
#[cfg(windows)]
fn windows_resources(out: &Path) {
    let png = fs::read("web/apple-touch-icon.png").unwrap();
    let (w, h) = (png[19], png[23]); // the low bytes of the IHDR width and height
    let mut ico = vec![0, 0, 1, 0, 1, 0, w, h, 0, 0, 1, 0, 32, 0];
    ico.extend_from_slice(&(png.len() as u32).to_le_bytes());
    ico.extend_from_slice(&22u32.to_le_bytes());
    ico.extend_from_slice(&png);
    let path = out.join("kanshi.ico");
    fs::write(&path, ico).unwrap();

    let mut res = winresource::WindowsResource::new();
    // v1.2.3 of a release; the package's own version is the default.
    if let Ok(version) = env::var("KANSHI_VERSION") {
        let version = version.trim_start_matches('v');
        let mut parts = version.split(['.', '-']).map(|p| p.parse().unwrap_or(0));
        let packed = (0..3).fold(0, |v: u64, _| v << 16 | parts.next().unwrap_or(0)) << 16;
        res.set("FileVersion", version).set("ProductVersion", version);
        res.set_version_info(winresource::VersionInfo::FILEVERSION, packed);
        res.set_version_info(winresource::VersionInfo::PRODUCTVERSION, packed);
    }
    res.set_icon(path.to_str().unwrap())
        .set("ProductName", "kanshi")
        .set("FileDescription", "kanshi dashboard")
        .set("OriginalFilename", "kanshi.exe")
        .set("LegalCopyright", "Copyright (c) rene-roid. AGPL-3.0 License.");
    if let Err(e) = res.compile() {
        println!("cargo:warning=no icon or version details in the executable: {e}");
    }
}
