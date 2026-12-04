//! Update check against the GitHub Releases API, and the installer hand-off.
//!
//! Two commands, both driven by the renderer:
//!
//! * [`check_update`] asks `/releases/latest` for the newest published tag and
//!   compares it with the version compiled into the binary. It is called once at
//!   startup and again when the version label is clicked. Every failure path
//!   returns `Ok(None)` rather than an error: a machine that is offline, behind a
//!   proxy that blocks api.github.com, or rate-limited must not put a notice in
//!   front of someone who never asked for an update.
//! * [`install_update`] downloads the setup executable into the app cache and
//!   starts it, then exits so the installer can replace the running binary. The
//!   NSIS script already handles "the app is still open" through the Restart
//!   Manager, but closing first is the difference between a silent upgrade and a
//!   dialog that asks the user to close a window they cannot see behind the
//!   installer.
//!
//! HTTP is WinHTTP, not a bundled TLS stack. The app only ships for Windows and
//! `windows` is already a dependency of the webview, so this adds no new crate,
//! no `aws-lc-sys` CMake build, and inherits the system proxy configuration —
//! which matters more than it sounds, because the users most likely to need an
//! update are the ones behind a corporate proxy.

use std::io::Write;
use std::path::PathBuf;

use serde::Serialize;
use tauri::Manager;
use windows::Win32::Networking::WinHttp::{
    WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_ACCESS_TYPE_NAMED_PROXY, WINHTTP_ADDREQ_FLAG_ADD,
    WINHTTP_FLAG_SECURE, WINHTTP_OPTION_PROXY, WINHTTP_PROXY_INFO, WINHTTP_QUERY_FLAG_NUMBER,
    WINHTTP_QUERY_STATUS_CODE, WinHttpAddRequestHeaders, WinHttpCloseHandle, WinHttpConnect,
    WinHttpOpen, WinHttpOpenRequest, WinHttpQueryDataAvailable, WinHttpQueryHeaders, WinHttpReadData,
    WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetOption, WinHttpSetTimeouts,
};
use windows::core::{PCWSTR, PWSTR};

use crate::error::{AppError, AppResult};

const HOST: &str = "api.github.com";
const LATEST_PATH: &str = "/repos/NaimioChan/mio-sound-manager/releases/latest";
/// GitHub rejects a request with no User-Agent, and the docs ask for the app's
/// name so a rate-limit block can be attributed to something.
const AGENT: &str = "Mio-Sound-Manager";

/// What the renderer needs to offer an update.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct UpdateInfo {
    /// The tag without its leading `v`, so the label reads `v0.3.3`.
    pub version: String,
    /// Where the release page lives, for a user who wants the notes.
    pub page_url: String,
    /// The `_x64-setup.exe` asset, if the release carries one.
    pub asset_url: Option<String>,
    pub asset_name: Option<String>,
}

#[derive(Debug, serde::Deserialize)]
struct Release {
    tag_name: String,
    html_url: String,
    #[serde(default)]
    assets: Vec<Asset>,
}

#[derive(Debug, serde::Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
}

/// A wide, NUL-terminated string for the WinHTTP entry points.
fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

/// One HTTP GET, whole body in memory. Used for the release JSON and the asset.
///
/// `WinHttpOpen` with `WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY` picks up the WinHTTP
/// machine proxy, which on a stock Windows box is "direct". A user behind a local
/// proxy client (Clash, v2ray, …) usually sets `HTTPS_PROXY` in the environment
/// instead — that is the only place the setting exists for a GUI app — and
/// WinHTTP ignores it. So the env var is honoured explicitly, and only when it is
/// present: a machine with no proxy keeps the automatic path.
fn get(url_host: &str, path: &str, accept: &str) -> AppResult<Vec<u8>> {
    let proxy = std::env::var("HTTPS_PROXY")
        .or_else(|_| std::env::var("https_proxy"))
        .ok()
        .filter(|value| !value.trim().is_empty());
    unsafe {
        let agent = wide(AGENT);
        let host = wide(url_host);
        let object = wide(path);
        let verb = wide("GET");
        let accept_header: Vec<u16> = format!(
            "Accept: {accept}\r\nUser-Agent: {AGENT}\r\nAccept-Encoding: identity"
        )
        .encode_utf16()
        .collect();

        let (access_type, proxy_wide) = match &proxy {
            Some(proxy) => {
                // WinHTTP wants `host:port`, without the scheme.
                let bare = proxy
                    .trim()
                    .trim_start_matches("http://")
                    .trim_start_matches("https://")
                    .trim_end_matches('/')
                    .to_string();
                (WINHTTP_ACCESS_TYPE_NAMED_PROXY, Some(wide(&bare)))
            }
            None => (WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, None),
        };

        let session = WinHttpOpen(
            PCWSTR(agent.as_ptr()),
            access_type,
            proxy_wide
                .as_ref()
                .map_or(PCWSTR::null(), |p| PCWSTR(p.as_ptr())),
            PCWSTR::null(),
            0,
        );
        if session.is_null() {
            return Err(AppError::internal("could not open a WinHTTP session"));
        }
        // Drop the session on every path below. A leaked session handle is not
        // fatal, but a check that runs on every launch would leak one per start.
        let _session = Handle(session);

        // `WinHttpOpen` alone is not enough for a named proxy: the access type
        // is what the connection uses, and this confirms it for the session.
        if let Some(proxy) = &proxy_wide {
            let info = WINHTTP_PROXY_INFO {
                dwAccessType: WINHTTP_ACCESS_TYPE_NAMED_PROXY,
                lpszProxy: PWSTR(proxy.as_ptr() as *mut u16),
                lpszProxyBypass: PWSTR::null(),
            };
            let bytes = std::slice::from_raw_parts(
                &info as *const WINHTTP_PROXY_INFO as *const u8,
                size_of::<WINHTTP_PROXY_INFO>(),
            );
            WinHttpSetOption(Some(session as *const _), WINHTTP_OPTION_PROXY, Some(bytes))?;
        }

        // Short enough that a hanging network never keeps the silent startup
        // check alive; the check is not on any critical path.
        let _ = WinHttpSetTimeouts(session, 5_000, 5_000, 10_000, 15_000);

        let connect = WinHttpConnect(session, PCWSTR(host.as_ptr()), 443, 0);
        if connect.is_null() {
            return Err(AppError::internal("could not reach the update host"));
        }
        let _connect = Handle(connect);

        let request = WinHttpOpenRequest(
            connect,
            PCWSTR(verb.as_ptr()),
            PCWSTR(object.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        );
        if request.is_null() {
            return Err(AppError::internal("could not build the update request"));
        }
        let _request = Handle(request);

        // The slice must not include the trailing NUL: this API takes a length.
        WinHttpAddRequestHeaders(request, &accept_header, WINHTTP_ADDREQ_FLAG_ADD)?;
        WinHttpSendRequest(request, None, None, 0, 0, 0)?;
        WinHttpReceiveResponse(request, std::ptr::null_mut())?;

        let status = query_status(request)?;
        if status != 200 {
            return Err(AppError::internal(format!(
                "the update server answered {status}"
            )));
        }
        read_body(request)
    }
}

/// The response body, in chunks, until WinHTTP reports zero bytes available.
unsafe fn read_body(request: *mut std::ffi::c_void) -> AppResult<Vec<u8>> {
    let mut body = Vec::new();
    let mut buffer = vec![0u8; 16 * 1024];
    loop {
        let mut available = 0u32;
        unsafe { WinHttpQueryDataAvailable(request, &mut available)? };
        if available == 0 {
            return Ok(body);
        }
        let mut read = 0u32;
        unsafe {
            WinHttpReadData(
                request,
                buffer.as_mut_ptr() as *mut _,
                buffer.len() as u32,
                &mut read,
            )?
        };
        if read == 0 {
            return Ok(body);
        }
        body.extend_from_slice(&buffer[..read as usize]);
    }
}

unsafe fn query_status(request: *mut std::ffi::c_void) -> AppResult<u32> {
    let mut status = 0u32;
    let mut length = size_of::<u32>() as u32;
    unsafe {
        WinHttpQueryHeaders(
            request,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some(&mut status as *mut u32 as *mut _),
            &mut length,
            std::ptr::null_mut(),
        )?
    };
    Ok(status)
}

/// Closes a WinHTTP handle when it goes out of scope, including on `?`.
struct Handle(*mut std::ffi::c_void);

impl Drop for Handle {
    fn drop(&mut self) {
        let _ = unsafe { WinHttpCloseHandle(self.0) };
    }
}

/// The newest published release, or `None` when this build is current.
pub fn check() -> AppResult<Option<UpdateInfo>> {
    let body = match get(HOST, LATEST_PATH, "application/vnd.github+json") {
        Ok(body) => body,
        Err(e) => {
            // A failed check is not an error the user can act on. Log it for the
            // next person debugging "why did it never offer the update".
            log::info!("update check failed: {e}");
            return Ok(None);
        }
    };
    let release: Release = match serde_json::from_slice(&body) {
        Ok(release) => release,
        Err(e) => {
            log::warn!("update check returned unreadable JSON: {e}");
            return Ok(None);
        }
    };

    let version = release.tag_name.trim_start_matches('v').to_string();
    if !is_newer(&version, env!("CARGO_PKG_VERSION")) {
        return Ok(None);
    }

    let asset = release
        .assets
        .into_iter()
        .find(|asset| asset.name.ends_with("_x64-setup.exe"));

    Ok(Some(UpdateInfo {
        version,
        page_url: release.html_url,
        asset_url: asset.as_ref().map(|a| a.browser_download_url.clone()),
        asset_name: asset.map(|a| a.name),
    }))
}

/// `candidate > current`, both as `major.minor.patch` with an optional `-pre`.
///
/// A plain string comparison puts `0.10.0` before `0.9.0`; the numeric compare
/// is the whole reason this is not one line. Anything unparsable is treated as
/// "not newer" so a malformed tag never offers an update that cannot install.
fn is_newer(candidate: &str, current: &str) -> bool {
    let parse = |text: &str| -> Option<(u64, u64, u64)> {
        let core = text.split(['-', '+']).next()?;
        let mut parts = core.split('.');
        let major = parts.next()?.parse().ok()?;
        let minor = parts.next()?.parse().ok()?;
        let patch = parts.next()?.parse().ok()?;
        Some((major, minor, patch))
    };
    match (parse(candidate), parse(current)) {
        (Some(next), Some(now)) => next > now,
        _ => false,
    }
}

/// The setup executable's location in the cache.
fn download_path(app: &tauri::AppHandle, asset_name: &str) -> AppResult<PathBuf> {
    let dir = app
        .path()
        .app_cache_dir()
        .map_err(|e| AppError::internal(format!("no cache directory: {e}")))?
        .join("updates");
    std::fs::create_dir_all(&dir)
        .map_err(|e| AppError::internal(format!("could not create {}: {e}", dir.display())))?;
    // The asset name comes from the API response, so it is not trusted as a path:
    // take the last segment only, so a crafted name cannot escape the directory.
    let safe = asset_name
        .rsplit(['/', '\\'])
        .next()
        .filter(|name| !name.is_empty())
        .unwrap_or("mio-update-setup.exe");
    Ok(dir.join(safe))
}

/// Download `asset_url` and start it.
///
/// When the download fails — a proxy that only allows the API host, a firewall
/// that blocks the asset CDN — the release page is opened in the browser instead,
/// so a click on the version label is never a dead end. Returns an error either
/// way so the renderer can stop showing "downloading"; on success the process
/// exits and nothing is observed.
pub fn install(
    app: &tauri::AppHandle,
    asset_url: &str,
    asset_name: &str,
    page_url: &str,
) -> AppResult<()> {
    let path = download_path(app, asset_name)?;
    let downloaded = download(asset_url, &path);
    match downloaded {
        Ok(()) => {}
        Err(e) => {
            log::warn!("update download failed, opening the release page: {e}");
            open_page(app, page_url);
            return Err(AppError::internal(format!("{e}; opened the release page")));
        }
    }

    std::process::Command::new(&path)
        .spawn()
        .map_err(|e| AppError::internal(format!("could not start {}: {e}", path.display())))?;

    // The window goes away after the command returns; the installer takes over.
    app.exit(0);
    Ok(())
}

fn download(asset_url: &str, path: &std::path::Path) -> AppResult<()> {
    let url = asset_url
        .strip_prefix("https://")
        .ok_or_else(|| AppError::internal("the update asset is not an https URL"))?;
    let (host, object) = url
        .split_once('/')
        .ok_or_else(|| AppError::internal("the update asset URL has no path"))?;

    let bytes = get(host, &format!("/{object}"), "application/octet-stream")?;
    // A 404 page is not a 200, so `get` has already rejected the obvious case;
    // this catches a truncated body that still looked like a successful response.
    if bytes.len() < 1024 * 1024 {
        return Err(AppError::internal(format!(
            "the downloaded installer is only {} bytes",
            bytes.len()
        )));
    }
    let mut file = std::fs::File::create(path)
        .map_err(|e| AppError::internal(format!("could not write {}: {e}", path.display())))?;
    file.write_all(&bytes)
        .map_err(|e| AppError::internal(format!("could not write {}: {e}", path.display())))?;
    Ok(())
}

fn open_page(app: &tauri::AppHandle, page_url: &str) {
    use tauri_plugin_opener::OpenerExt;
    if let Err(e) = app.opener().open_url(page_url, None::<&str>) {
        log::warn!("could not open {page_url}: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn newer_versions_compare_numerically() {
        assert!(is_newer("0.10.0", "0.9.0"));
        assert!(is_newer("0.3.3", "0.3.2"));
        assert!(!is_newer("0.3.2", "0.3.2"));
        assert!(!is_newer("0.2.9", "0.3.0"));
        // A pre-release tag is still a tag: the point is to offer it.
        assert!(is_newer("0.4.0-beta.1", "0.3.2"));
        // Garbage never offers an update.
        assert!(!is_newer("nightly", "0.3.2"));
        assert!(!is_newer("", "0.3.2"));
    }
}
